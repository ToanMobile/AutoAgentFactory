//! Runs any agent CLI from the command template in `run.executor_cmd`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, InfraFailure, InfraKind, LimitHit, PortError,
    PortResult,
};
use serde_json::Value;

mod grok_stream;
mod paths;
pub(crate) use grok_stream::extract_grok_stream_tokens;
pub use paths::{account_paths, account_paths_for};

use super::pty::{CommandSpec, GENERIC_TAIL_BYTES};
use super::stream_log::StreamLog;
use super::{AccountPaths, ExecEnv, open_stream_log, run_confined_with_tail};

const PROMPT_PLACEHOLDER: &str = "{prompt}";
const RAW_ERROR_CHARS: usize = 500;

#[derive(Debug)]
pub struct GenericRunner {
    template: Vec<String>,
    env: ExecEnv,
    error_tokens: Mutex<HashMap<String, (u64, u64)>>,
}

impl GenericRunner {
    /// `template[0]` is the program; `{prompt}` in any later element is
    /// replaced by the prompt.
    pub fn new(template: Vec<String>, env: ExecEnv) -> PortResult<Self> {
        let Some(program) = template.first() else {
            return Err(PortError::Invalid("run.executor_cmd is empty".to_string()));
        };
        if program.is_empty() || program.contains(PROMPT_PLACEHOLDER) {
            return Err(PortError::Invalid(
                "run.executor_cmd must start with a fixed program".to_string(),
            ));
        }
        // An agent that never receives its task would only burn a run.
        if !template[1..]
            .iter()
            .any(|arg| arg.contains(PROMPT_PLACEHOLDER))
        {
            return Err(PortError::Invalid(format!(
                "run.executor_cmd has no {PROMPT_PLACEHOLDER} argument"
            )));
        }
        Ok(GenericRunner {
            template,
            env,
            error_tokens: Mutex::new(HashMap::new()),
        })
    }

    fn record_error_tokens(&self, run_id: &str, tokens: (u64, u64)) {
        if tokens.0 == 0 && tokens.1 == 0 {
            return;
        }
        let mut map = self
            .error_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.len() >= 64 {
            map.clear();
        }
        let entry = map.entry(run_id.to_string()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(tokens.0);
        entry.1 = entry.1.saturating_add(tokens.1);
    }

    /// The exact command a run of `request` executes (before sandboxing).
    /// The prompt is substituted inside one argv element and no shell is
    /// involved, so nothing in it can add arguments or run commands.
    pub fn command(&self, request: &AgentRequest) -> CommandSpec {
        let program_name = Path::new(&self.template[0])
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(&self.template[0]);
        let mut env = Vec::new();
        if program_name == "gemini" {
            // Headless Gemini CLI exits 55 in fresh worktrees under
            // ~/.cache/autofactory/worktrees unless workspace trust is enabled.
            env.push(("GEMINI_CLI_TRUST_WORKSPACE".to_string(), "true".to_string()));
        }
        let mut args: Vec<String> = self.template[1..]
            .iter()
            .map(|arg| arg.replace(PROMPT_PLACEHOLDER, &request.prompt))
            .collect();
        apply_sandbox_cli_flags(program_name, &self.template[1..], &mut args, request);
        CommandSpec {
            program: self.template[0].clone(),
            args,
            cwd: None,
            env,
            env_clear: false,
        }
    }

    /// Builds confined account/state paths for this runner (including default
    /// `~/.codex`, `~/.gemini`, or `~/.local/share/opencode` fallback when
    /// `request.account` is `None`).
    pub fn account_paths(&self, request: &AgentRequest) -> AccountPaths {
        let program_name = Path::new(&self.template[0])
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(&self.template[0]);
        account_paths_for(request, program_name, self.env.home.as_deref())
    }

    /// Returns `true` when this runner invokes `grok` with `--output-format streaming-json`.
    fn is_grok_streaming(&self) -> bool {
        let program_name = Path::new(&self.template[0])
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(&self.template[0]);
        grok_stream::is_grok_streaming_args(program_name, &self.template[1..])
    }
}

fn apply_sandbox_cli_flags(
    program_name: &str,
    template_args: &[String],
    args: &mut Vec<String>,
    request: &AgentRequest,
) {
    match program_name {
        "codex" => {
            let has_sandbox = template_args
                .iter()
                .any(|a| a == "--sandbox" || a == "-s" || a.starts_with("--sandbox="));
            let has_auto = template_args
                .iter()
                .any(|a| a == "--full-auto" || a == "--dangerously-bypass-approvals-and-sandbox");
            let idx = if args.first().map(String::as_str) == Some("exec") {
                1
            } else {
                args.iter().position(|a| a == "--").unwrap_or(0)
            };
            if request.sandbox.read_only && !has_sandbox {
                args.splice(idx..idx, ["--sandbox".to_string(), "read-only".to_string()]);
            } else if !request.sandbox.read_only
                && request.sandbox.enabled
                && !has_sandbox
                && !has_auto
            {
                args.insert(idx, "--full-auto".to_string());
            }
        }
        "gemini" => {
            let has_approval = template_args.iter().any(|a| {
                a == "--approval-mode"
                    || a.starts_with("--approval-mode=")
                    || a == "--yolo"
                    || a == "-y"
            });
            if !has_approval {
                if request.sandbox.read_only {
                    args.splice(0..0, ["--approval-mode".to_string(), "plan".to_string()]);
                } else if request.sandbox.enabled {
                    args.splice(0..0, ["--approval-mode".to_string(), "yolo".to_string()]);
                }
            }
        }
        "grok" => {
            if request.sandbox.read_only {
                let has_no_sub = template_args.iter().any(|a| a == "--no-subagents");
                let mut stripped = Vec::with_capacity(args.len() + 3);
                stripped.push("--permission-mode".to_string());
                stripped.push("plan".to_string());
                if !has_no_sub {
                    stripped.push("--no-subagents".to_string());
                }
                let drained: Vec<String> = std::mem::take(args);
                let mut i = 0usize;
                let mut after_sep = false;
                while i < drained.len() {
                    let tpl = template_args.get(i).map(String::as_str).unwrap_or("");
                    if after_sep || tpl.contains(PROMPT_PLACEHOLDER) {
                        stripped.push(drained[i].clone());
                        i += 1;
                        continue;
                    }
                    if tpl == "--" {
                        after_sep = true;
                        stripped.push(drained[i].clone());
                        i += 1;
                        continue;
                    }
                    if tpl == "--permission-mode" {
                        i += 1;
                        if let Some(next_tpl) = template_args.get(i)
                            && !next_tpl.contains(PROMPT_PLACEHOLDER)
                            && !next_tpl.starts_with('-')
                        {
                            i += 1;
                        }
                        continue;
                    }
                    if tpl.starts_with("--permission-mode=")
                        || tpl == "--always-approve"
                        || tpl == "--no-plan"
                    {
                        i += 1;
                        continue;
                    }
                    stripped.push(drained[i].clone());
                    i += 1;
                }
                *args = stripped;
            } else {
                let has_perm = template_args.iter().any(|a| {
                    a == "--permission-mode"
                        || a.starts_with("--permission-mode=")
                        || a == "--always-approve"
                });
                if !has_perm {
                    let mode = if request.sandbox.enabled {
                        "bypassPermissions"
                    } else {
                        "acceptEdits"
                    };
                    args.splice(0..0, ["--permission-mode".to_string(), mode.to_string()]);
                }
            }
            let has_max_turns = template_args
                .iter()
                .any(|a| a == "--max-turns" || a.starts_with("--max-turns="));
            if !has_max_turns && let Some(max_turns) = request.max_turns.filter(|&n| n > 0) {
                args.splice(0..0, ["--max-turns".to_string(), max_turns.to_string()]);
            }
        }
        _ => {}
    }
}

fn extract_target_hint(val: &Value) -> Option<String> {
    const KEYS: [&str; 6] = ["command", "file_path", "path", "pattern", "url", "query"];
    let obj = val.as_object()?;
    for key in KEYS {
        if let Some(text) = obj.get(key).and_then(Value::as_str).map(str::trim)
            && !text.is_empty()
        {
            return Some(text.to_string());
        }
    }
    None
}

/// Projects structured JSONL events emitted by non-Claude executors (Codex
/// `--json`, Gemini `--output-format stream-json`, or Claude-compatible
/// streams) into bounded, secret-scrubbed [`StreamLog`] entries.
///
/// Plain non-JSON lines are ignored so raw terminal output is never dumped to
/// the live stream projection.
fn record_generic_line(log: &mut StreamLog, line: &str) {
    let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line.trim()) else {
        return;
    };
    match event.get("type").and_then(Value::as_str) {
        Some("assistant" | "result" | "error" | "rate_limit_event") => {
            log.record_claude_line(line);
        }
        Some("tool_use") => {
            let name = event
                .get("tool_name")
                .or_else(|| event.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let target = event
                .get("parameters")
                .or_else(|| event.get("input"))
                .and_then(extract_target_hint);
            log.write_event("tool_use", Some(name), target.as_deref());
        }
        Some("message") => {
            let role = event.get("role").and_then(Value::as_str);
            if role == Some("assistant")
                && let Some(text) = event.get("content").and_then(Value::as_str).map(str::trim)
                && !text.is_empty()
            {
                log.write_event("assistant", None, Some(text));
            }
        }
        Some(kind @ ("item.started" | "item.completed")) => {
            let Some(item) = event.get("item").and_then(Value::as_object) else {
                return;
            };
            match (kind, item.get("type").and_then(Value::as_str)) {
                ("item.started", Some("command_execution")) => {
                    let cmd = item.get("command").and_then(Value::as_str);
                    log.write_event("tool_use", Some("shell"), cmd);
                }
                ("item.started", Some("mcp_tool_call")) => {
                    let tool = item
                        .get("tool")
                        .or_else(|| item.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("mcp");
                    let target = item.get("arguments").and_then(extract_target_hint);
                    log.write_event("tool_use", Some(tool), target.as_deref());
                }
                ("item.completed", Some("agent_message")) => {
                    if let Some(text) = item.get("text").and_then(Value::as_str).map(str::trim)
                        && !text.is_empty()
                    {
                        log.write_event("assistant", None, Some(text));
                    }
                }
                ("item.completed", Some("file_change")) => {
                    let path = item.get("path").and_then(Value::as_str);
                    log.write_event("tool_use", Some("file_change"), path);
                }
                _ => {}
            }
        }
        Some("turn.failed") => {
            let msg = event
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .unwrap_or("turn failed");
            log.write_event("error", None, Some(msg));
        }
        _ => {}
    }
}

impl AgentRunner for GenericRunner {
    fn run(&self, request: &AgentRequest) -> PortResult<AgentOutcome> {
        let account = self.account_paths(request);
        let spec = self.command(request);
        let program = Path::new(&spec.program)
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(&spec.program)
            .to_string();
        let preflight_tokens = if program == "grok" && request.sandbox.enabled {
            match super::macos_oauth_refresh::preflight_grok(&spec.program, &self.env, request) {
                Ok(tokens) => tokens,
                Err((infra, (p_in, p_out))) => {
                    let mut log = open_stream_log(&self.env, request);
                    log.write_start(&program, None);
                    if p_in > 0 || p_out > 0 {
                        log.write_usage(p_in, p_out);
                    }
                    log.write_generic_finish(&program, Some(1), false, &infra.raw);
                    return Ok(AgentOutcome {
                        exit_code: Some(1),
                        timed_out: false,
                        final_text: String::new(),
                        tokens_in: p_in,
                        tokens_out: p_out,
                        limit_hit: None,
                        log_tail: infra.raw.clone(),
                        infra: Some(infra),
                    });
                }
            }
        } else {
            (0, 0)
        };
        let pre_run_grok_fp = if program == "grok" && request.sandbox.enabled {
            super::macos_oauth_refresh::grok_auth_fingerprint(&self.env, request)
        } else {
            None
        };
        let streaming_grok = grok_stream::is_grok_streaming_args(&program, &spec.args);
        let mut log = open_stream_log(&self.env, request);
        log.write_start(&program, None);
        let log = Arc::new(Mutex::new(log));
        let feed = Arc::clone(&log);
        let grok_accum = Arc::new(Mutex::new(grok_stream::GrokStreamAccum::default()));
        let accum_feed = Arc::clone(&grok_accum);
        let output = match run_confined_with_tail(
            spec.clone(),
            request,
            &self.env,
            account,
            &program,
            Some(Box::new(move |line| {
                let mut guard = feed.lock().unwrap_or_else(PoisonError::into_inner);
                if streaming_grok {
                    let mut accum = accum_feed.lock().unwrap_or_else(PoisonError::into_inner);
                    accum.feed(line, &mut guard);
                } else {
                    record_generic_line(&mut guard, line);
                }
            })),
            GENERIC_TAIL_BYTES,
        ) {
            Ok(out) => out,
            Err(err) => {
                if preflight_tokens.0 > 0 || preflight_tokens.1 > 0 {
                    let mut guard = log.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.write_usage(preflight_tokens.0, preflight_tokens.1);
                    guard.write_generic_finish(&program, None, false, &err.to_string());
                    self.record_error_tokens(&request.run_id, preflight_tokens);
                }
                return Err(err);
            }
        };
        let stripped_tail = strip_aaf_notices(&output.tail);
        let (final_text, base_tokens_in, base_tokens_out, classify_input, log_tail) =
            if streaming_grok {
                let accum = grok_accum.lock().unwrap_or_else(PoisonError::into_inner);
                let (t_in, t_out) = accum.tokens();
                let text = strip_aaf_notices(&accum.final_text(&stripped_tail));
                let ctx = accum.failure_context(&output.tail);
                let clean_tail = if ctx.trim().is_empty() {
                    output.tail.clone()
                } else {
                    ctx.clone()
                };
                (text, t_in, t_out, ctx, clean_tail)
            } else {
                (
                    stripped_tail,
                    0,
                    0,
                    output.tail.clone(),
                    output.tail.clone(),
                )
            };
        let mut tokens_in = base_tokens_in.saturating_add(preflight_tokens.0);
        let mut tokens_out = base_tokens_out.saturating_add(preflight_tokens.1);
        let (limit_hit, mut infra) =
            classify_generic_failure(output.exit_code, output.timed_out, &classify_input);
        if program == "grok"
            && request.sandbox.enabled
            && infra.as_ref().is_some_and(|i| i.kind == InfraKind::Auth)
        {
            let (refreshed, (r_in, r_out)) = super::macos_oauth_refresh::refresh_grok_now(
                &spec.program,
                &self.env,
                request,
                pre_run_grok_fp.as_deref(),
            );
            tokens_in = tokens_in.saturating_add(r_in);
            tokens_out = tokens_out.saturating_add(r_out);
            if refreshed {
                infra = Some(InfraFailure {
                    kind: InfraKind::OAuthRefreshed,
                    raw: "grok OIDC token refreshed on host after mid-turn expiry".to_string(),
                });
            }
        }
        let mut guard = log.lock().unwrap_or_else(PoisonError::into_inner);
        if streaming_grok || tokens_in > 0 || tokens_out > 0 {
            guard.write_usage(tokens_in, tokens_out);
        }
        guard.write_generic_finish(&program, output.exit_code, output.timed_out, &log_tail);
        Ok(AgentOutcome {
            exit_code: output.exit_code,
            timed_out: output.timed_out,
            final_text,
            tokens_in,
            tokens_out,
            limit_hit,
            infra,
            log_tail,
        })
    }

    fn take_error_tokens(&self, run_id: &str) -> (u64, u64) {
        self.error_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(run_id)
            .unwrap_or((0, 0))
    }

    fn reports_tokens(&self) -> bool {
        self.is_grok_streaming()
    }
}

const LIMIT_NEEDLES: [&str; 15] = [
    "http 429",
    "status 429",
    "status: 429",
    "error 429",
    "429 too many requests",
    "too many requests",
    "rate_limit_exceeded",
    "rate limit exceeded",
    "rate_limit",
    "rate limit",
    "resource_exhausted",
    "quota exceeded",
    "insufficient_quota",
    "usage limit reached",
    "exceeded your current quota",
];

const AUTH_NEEDLES: [&str; 21] = [
    "http 401",
    "status 401",
    "status: 401",
    "error 401",
    "401 unauthorized",
    "http 403",
    "status 403",
    "status: 403",
    "403 forbidden",
    "unauthenticated",
    "unauthorized",
    "authentication_error",
    "authentication failed",
    "invalid_api_key",
    "invalid api key",
    "invalid credentials",
    "invalid or expired credentials",
    "token expired",
    "invalid_grant",
    "not logged in",
    "login required",
];

#[rustfmt::skip]
const NET_NEEDLES: [&str; 33] = [
    "http 500", "http 502", "http 503", "http 504",
    "status 500", "status 502", "status 503", "status 504",
    "502 bad gateway", "503 service unavailable", "504 gateway timeout",
    "bad gateway", "service unavailable", "gateway timeout",
    "overloaded_error", "server_error",
    "headless retry deadline", "retry_deadline",
    "connection refused", "connection reset", "connection timed out",
    "econnrefused", "econnreset", "enotfound", "eai_again", "etimedout", "ehostunreach",
    "can't reach the api server", "unable to connect to api",
    "could not resolve host", "dns lookup failed",
    "temporary failure in name resolution", "network unreachable",
];

/// Classifies a failed generic CLI run's output tail into a quota/rate-limit
/// hit or an auth/network infrastructure failure. Returns `(None, None)` for
/// successful or timed-out runs.
pub fn classify_generic_failure(
    exit_code: Option<i32>,
    timed_out: bool,
    tail: &str,
) -> (Option<LimitHit>, Option<InfraFailure>) {
    if timed_out || exit_code == Some(0) {
        return (None, None);
    }
    let ansi_clean = aaf_domain::text::strip_ansi_escapes(tail);
    let cleaned = if ansi_clean.contains('\r') {
        strip_aaf_notices(&ansi_clean.replace('\r', ""))
    } else {
        strip_aaf_notices(&ansi_clean)
    };
    let raw: String = cleaned.chars().take(RAW_ERROR_CHARS).collect();
    let json_status = extract_json_error_status(&cleaned);
    let lower = cleaned
        .to_ascii_lowercase()
        .replace("rate_limit_event", " ")
        .replace("rate_limit_info", " ");
    if json_status == Some(429) || LIMIT_NEEDLES.iter().any(|n| lower.contains(n)) {
        return (
            Some(LimitHit {
                reset_at: None,
                raw,
            }),
            None,
        );
    }
    if matches!(json_status, Some(401 | 403)) || AUTH_NEEDLES.iter().any(|n| lower.contains(n)) {
        return (
            None,
            Some(InfraFailure {
                kind: InfraKind::Auth,
                raw,
            }),
        );
    }
    if matches!(json_status, Some(500..=599)) || NET_NEEDLES.iter().any(|n| lower.contains(n)) {
        return (
            None,
            Some(InfraFailure {
                kind: InfraKind::Network,
                raw,
            }),
        );
    }
    (None, None)
}

fn extract_json_error_status(text: &str) -> Option<i64> {
    for line in text.lines().rev() {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let status = obj
            .get("status_code")
            .or_else(|| obj.get("status"))
            .or_else(|| obj.get("code"))
            .and_then(Value::as_i64)
            .or_else(|| {
                obj.get("error")
                    .and_then(Value::as_object)
                    .and_then(|e| {
                        e.get("status_code")
                            .or_else(|| e.get("status"))
                            .or_else(|| e.get("code"))
                    })
                    .and_then(Value::as_i64)
            });
        if status.is_some() {
            return status;
        }
    }
    None
}

/// Drops trailing `[aaf] ...` diagnostic lines appended after the child exited.
fn strip_aaf_notices(tail: &str) -> String {
    let mut lines: Vec<&str> = tail.lines().collect();
    while let Some(&last) = lines.last() {
        let trimmed = last.trim();
        if trimmed.is_empty() || trimmed.starts_with("[aaf] ") {
            lines.pop();
        } else {
            break;
        }
    }
    lines.join("\n").trim().to_string()
}

/// Parses an RFC 3339 UTC/offset timestamp (`YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`)
/// into Unix epoch seconds without external dependencies.
fn parse_rfc3339_utc_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let parse_u = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = s.get(range)?;
        if !slice.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        slice.parse::<i64>().ok()
    };
    let year = parse_u(0..4)?;
    let month = parse_u(5..7)?;
    let day = parse_u(8..10)?;
    let hour = parse_u(11..13)?;
    let min = parse_u(14..16)?;
    let sec = parse_u(17..19)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        rest = after_dot.get(frac_len..)?;
    }
    let tz_offset_secs = if rest == "Z" || rest == "z" {
        0i64
    } else if rest.len() == 6
        && matches!(rest.as_bytes()[0], b'+' | b'-')
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.as_bytes()[0] == b'+' {
            1i64
        } else {
            -1i64
        };
        let th = rest.get(1..3)?.parse::<i64>().ok()?;
        let tm = rest.get(4..6)?.parse::<i64>().ok()?;
        if !(0..=23).contains(&th) || !(0..=59).contains(&tm) {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)?
        .checked_sub(tz_offset_secs)?;
    Some(secs)
}

/// Returns `true` when a Grok `auth.json` file's active OIDC entry (the one
/// with the latest `create_time`, or all OIDC entries when `create_time` is
/// absent) has a `refresh_token` and `expires_at <= now + skew_secs`.
pub fn grok_auth_needs_refresh(auth_json_path: &Path, now_epoch_secs: i64, skew_secs: i64) -> bool {
    let Ok(raw) = std::fs::read_to_string(auth_json_path) else {
        return false;
    };
    let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let threshold = now_epoch_secs.saturating_add(skew_secs);
    let mut oidc: Vec<(Option<i64>, i64)> = Vec::new();
    for entry in entries.values() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let is_oidc = obj
            .get("auth_mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("oidc"));
        let has_refresh = obj
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty());
        let Some(exp) = obj
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_utc_secs)
        else {
            continue;
        };
        if is_oidc && has_refresh {
            let created = obj
                .get("create_time")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_utc_secs);
            oidc.push((created, exp));
        }
    }
    if oidc.is_empty() {
        return false;
    }
    if let Some(&(_, active_exp)) = oidc
        .iter()
        .filter(|(c, _)| c.is_some())
        .max_by_key(|(c, exp)| (*c, *exp))
    {
        return active_exp <= threshold;
    }
    oidc.iter().all(|&(_, exp)| exp <= threshold)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
