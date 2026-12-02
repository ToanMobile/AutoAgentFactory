//! Runs Claude Code headless and reads its `stream-json` output.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use aaf_domain::account::ProviderKind;
use aaf_domain::ports::{AgentOutcome, AgentRequest, AgentRunner, PortError, PortResult};

use super::macos_oauth_refresh;
use super::pty::CommandSpec;
use super::stream_log::StreamLog;
use super::{AccountPaths, ExecEnv, open_stream_log, run_confined};

mod stream;

use stream::auth_wording_infra;
pub use stream::{StreamParser, StreamSummary, parse_stream, resolve_context_window};

pub struct ClaudeCodeRunner {
    bin: String,
    env: ExecEnv,
    model: String,
    effort: String,
    allow_unsandboxed_bypass: bool,
    error_tokens: Mutex<VecDeque<(String, (u64, u64))>>,
}

impl ClaudeCodeRunner {
    pub fn new(bin: impl Into<String>, env: ExecEnv) -> Self {
        Self {
            bin: bin.into(),
            env,
            model: String::new(),
            effort: String::new(),
            allow_unsandboxed_bypass: false,
            error_tokens: Mutex::new(VecDeque::new()),
        }
    }

    fn record_error_tokens(&self, run_id: &str, tokens: (u64, u64)) {
        if tokens.0 == 0 && tokens.1 == 0 {
            return;
        }
        let mut queue = self
            .error_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, existing)) = queue.iter_mut().find(|(id, _)| id == run_id) {
            existing.0 = existing.0.saturating_add(tokens.0);
            existing.1 = existing.1.saturating_add(tokens.1);
            return;
        }
        while queue.len() >= 64 {
            queue.pop_front();
        }
        queue.push_back((run_id.to_string(), tokens));
    }

    #[must_use]
    pub fn with_model_and_effort(mut self, model: &str, effort: &str) -> Self {
        self.model = model.to_string();
        self.effort = effort.to_string();
        self
    }

    /// Explicit non-persistent opt-in allowing `--permission-mode bypassPermissions`
    /// on unsandboxed write runs. Defaults to `false`.
    #[must_use]
    pub fn with_allow_unsandboxed_bypass(mut self, allow: bool) -> Self {
        self.allow_unsandboxed_bypass = allow;
        self
    }

    /// The exact command a run of `request` executes (before sandboxing).
    pub fn command(&self, request: &AgentRequest) -> PortResult<CommandSpec> {
        let args = super::claude_flags::build_claude_args(
            request,
            &self.model,
            &self.effort,
            self.allow_unsandboxed_bypass,
        )?;

        let mut env = Vec::new();
        if let Some(account) = &request.account {
            if account.provider != ProviderKind::ClaudeCode {
                return Err(PortError::Invalid(format!(
                    "account {} is not a Claude Code account",
                    account.id
                )));
            }
            env.push(("CLAUDE_CONFIG_DIR".to_string(), account.config_dir.clone()));
        }
        Ok(CommandSpec {
            program: self.bin.clone(),
            args,
            cwd: None,
            env,
            env_clear: false,
        })
    }
}

/// What Claude Code writes below its config dir while it runs a session.
const SESSION_STATE: [&str; 8] = [
    "projects",
    "sessions",
    "session-env",
    "file-history",
    "history.jsonl",
    "paste-cache",
    "shell-snapshots",
    "todos",
];

/// Entries of a Claude config dir that every later session of that account
/// runs (hooks) or obeys (settings: hooks, permissions, env), also outside
/// the sandbox. Closed as directory entries too, so a link into a shared
/// `~/.claude` cannot be swapped for a file of the agent's own.
/// `.claude.json` (it holds MCP server commands) is NOT here: Claude Code
/// rewrites it in every session, and whether a run survives it being
/// read-only has not been tried with a real session.
const CONFIG_CLOSED: [&str; 3] = ["settings.json", "settings.local.json", "hooks"];

fn closed_entries(config_dir: &str) -> Vec<String> {
    CONFIG_CLOSED
        .iter()
        .map(|name| format!("{config_dir}/{name}"))
        .collect()
}

/// Resolves writable session-state symlink targets under `config_dir`.
///
/// A profile directory often links `SESSION_STATE` entries (`projects`,
/// `history.jsonl`, …) into the user's shared `~/.claude`. To prevent a
/// compromised sandboxed run from planting a symlink (e.g. `projects ->
/// ~/Library/Keychains`, `~/.ssh`, or `~/Desktop/projects`, or chaining
/// `<config_dir>/todos -> ~/.claude/todos -> ~/Library/Keychains`), a symlink
/// at `<config_dir>/<name>` is followed **strictly** when:
/// 1. `<home>/.claude` canonicalizes cleanly to `shared_canon`,
/// 2. `shared_canon/<name>` exists and is **not itself a symlink**, and
/// 3. `canonicalize(<config_dir>/<name>) == shared_canon/<name>`.
fn account_state_paths(config_dir: &str, env: &ExecEnv) -> Vec<String> {
    let mut paths = vec![config_dir.to_string()];
    let Some(home) = env.home.as_deref().filter(|h| !h.trim().is_empty()) else {
        return paths;
    };
    let Ok(shared_canon) = fs::canonicalize(Path::new(home).join(".claude")) else {
        return paths;
    };
    for name in SESSION_STATE {
        let entry = Path::new(config_dir).join(name);
        let is_link = fs::symlink_metadata(&entry).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link {
            continue;
        }
        let expected = shared_canon.join(name);
        let expected_is_real =
            fs::symlink_metadata(&expected).is_ok_and(|m| !m.file_type().is_symlink());
        if !expected_is_real {
            continue;
        }
        let Ok(target) = fs::canonicalize(&entry) else {
            continue;
        };
        if target == expected {
            paths.push(target.to_string_lossy().into_owned());
        }
    }
    paths
}

struct ClaudeFinishMeta {
    peak_context_tokens: u64,
    cache_read_tokens: u64,
    effective_model: Option<String>,
    ctx_pct: Option<u8>,
}

impl AgentRunner for ClaudeCodeRunner {
    fn run(&self, request: &AgentRequest) -> PortResult<AgentOutcome> {
        let spec = self.command(request)?;
        self.run_with_hooks(
            request,
            &spec,
            || macos_oauth_refresh::preflight_claude(&self.bin, &self.env, request, &spec.env),
            |pre_run_expiry| {
                macos_oauth_refresh::refresh_claude_now(
                    &self.bin,
                    &self.env,
                    request,
                    &spec.env,
                    pre_run_expiry,
                )
            },
            |log| self.run_once(request, &spec, log),
        )
    }

    fn take_error_tokens(&self, run_id: &str) -> (u64, u64) {
        let mut queue = self
            .error_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        queue
            .iter()
            .position(|(id, _)| id == run_id)
            .and_then(|idx| queue.remove(idx))
            .map_or((0, 0), |(_, tok)| tok)
    }

    fn reports_tokens(&self) -> bool {
        true
    }
}

impl ClaudeCodeRunner {
    fn run_with_hooks<P, R, F>(
        &self,
        request: &AgentRequest,
        _spec: &CommandSpec,
        preflight: P,
        reactive_refresh: R,
        mut exec_once: F,
    ) -> PortResult<AgentOutcome>
    where
        P: FnOnce() -> (Option<i64>, (u64, u64)),
        R: FnOnce(Option<i64>) -> (bool, (u64, u64)),
        F: FnMut(&Arc<Mutex<StreamLog>>) -> PortResult<(AgentOutcome, ClaudeFinishMeta)>,
    {
        // Refresh expired/near-expiry macOS Keychain OAuth tokens on the host
        // before entering Seatbelt (which keeps ~/Library/Keychains read-only).
        let (pre_run_expiry, (mut extra_tokens_in, mut extra_tokens_out)) = preflight();
        let log = Arc::new(Mutex::new(open_stream_log(&self.env, request)));
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_start("claude", Some(&self.model));

        let (mut outcome, mut meta) = match exec_once(&log) {
            Ok(pair) => pair,
            Err(err) => {
                log.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .write_claude_finish(
                        None,
                        false,
                        extra_tokens_in,
                        extra_tokens_out,
                        0,
                        0,
                        None,
                        None,
                    );
                if extra_tokens_in > 0 || extra_tokens_out > 0 {
                    self.record_error_tokens(&request.run_id, (extra_tokens_in, extra_tokens_out));
                }
                return Err(err);
            }
        };
        let non_json_tail = macos_oauth_refresh::non_json_lines(&outcome.log_tail);
        let keychain_err = outcome.exit_code != Some(0)
            && !outcome.timed_out
            && outcome.limit_hit.is_none()
            && macos_oauth_refresh::is_claude_auth_retryable(
                outcome.infra.as_ref(),
                &non_json_tail,
            );
        if keychain_err {
            let (refreshed, (r_in, r_out)) = reactive_refresh(pre_run_expiry);
            extra_tokens_in = extra_tokens_in.saturating_add(r_in);
            extra_tokens_out = extra_tokens_out.saturating_add(r_out);
            if refreshed {
                if outcome.tokens_in == 0 && outcome.tokens_out == 0 {
                    log.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .write_event("retry", Some("claude"), Some("oauth_refreshed_on_host"));
                    match exec_once(&log) {
                        Ok(pair) => (outcome, meta) = pair,
                        Err(err) => {
                            let total_in = outcome.tokens_in.saturating_add(extra_tokens_in);
                            let total_out = outcome.tokens_out.saturating_add(extra_tokens_out);
                            log.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .write_claude_finish(
                                    None,
                                    false,
                                    total_in,
                                    total_out,
                                    meta.peak_context_tokens,
                                    meta.cache_read_tokens,
                                    meta.effective_model.as_deref(),
                                    meta.ctx_pct,
                                );
                            self.record_error_tokens(&request.run_id, (total_in, total_out));
                            return Err(err);
                        }
                    }
                } else {
                    outcome.infra =
                        macos_oauth_refresh::reclassify_refreshed_keychain_failure(outcome.infra);
                }
            }
        }
        outcome.tokens_in = outcome.tokens_in.saturating_add(extra_tokens_in);
        outcome.tokens_out = outcome.tokens_out.saturating_add(extra_tokens_out);
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_claude_finish(
                outcome.exit_code,
                outcome.timed_out,
                outcome.tokens_in,
                outcome.tokens_out,
                meta.peak_context_tokens,
                meta.cache_read_tokens,
                meta.effective_model.as_deref(),
                meta.ctx_pct,
            );
        Ok(outcome)
    }

    fn run_once(
        &self,
        request: &AgentRequest,
        spec: &CommandSpec,
        log: &Arc<Mutex<StreamLog>>,
    ) -> PortResult<(AgentOutcome, ClaudeFinishMeta)> {
        // Where Claude Code keeps its own state: the account's directory, or
        // the default location when no account was assigned.
        let account = match (&request.account, &self.env.home) {
            (Some(account), _) => AccountPaths {
                writable: account_state_paths(&account.config_dir, &self.env),
                write_denied: closed_entries(&account.config_dir),
                writable_regex: Vec::new(),
            },
            (None, Some(home)) => {
                let mut writable = Vec::with_capacity(2);
                for candidate in [format!("{home}/.claude"), format!("{home}/.claude.json")] {
                    if !std::fs::symlink_metadata(&candidate)
                        .is_ok_and(|m| m.file_type().is_symlink())
                    {
                        writable.push(candidate);
                    }
                }
                AccountPaths {
                    writable,
                    write_denied: closed_entries(&format!("{home}/.claude")),
                    writable_regex: Vec::new(),
                }
            }
            (None, None) => AccountPaths::default(),
        };
        let state = Arc::new(Mutex::new((
            StreamParser::default(),
            Arc::clone(log),
            (0u64, 0u64),
        )));
        let feed = Arc::clone(&state);
        let output = run_confined(
            spec.clone(),
            request,
            &self.env,
            account,
            "claude",
            Some(Box::new(move |line| {
                let mut guard = feed.lock().unwrap_or_else(PoisonError::into_inner);
                guard.0.feed_line(line);
                let snap = guard.0.summary();
                let cur = (snap.tokens_in, snap.tokens_out);
                let mut log_guard = guard.1.lock().unwrap_or_else(PoisonError::into_inner);
                log_guard.record_claude_line(line);
                if cur != guard.2 && (cur.0 > 0 || cur.1 > 0) {
                    log_guard.write_usage(cur.0, cur.1);
                    drop(log_guard);
                    guard.2 = cur;
                }
                super::pty::LineAction::Continue
            })),
        )?;
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        let summary = guard.0.summary();
        let exit_code =
            if (summary.is_error || summary.infra.is_some()) && output.exit_code == Some(0) {
                Some(1)
            } else {
                output.exit_code
            };
        let effective_model = summary
            .observed_model
            .clone()
            .or_else(|| (!self.model.trim().is_empty()).then(|| self.model.clone()));
        let ctx_pct = resolve_context_window(effective_model.as_deref())
            .filter(|&(win, _)| win > 0 && summary.peak_context_tokens > 0)
            .map(|(win, _)| {
                let pct = summary
                    .peak_context_tokens
                    .saturating_mul(100)
                    .checked_div(win)
                    .unwrap_or(0);
                u8::try_from(pct.min(100)).unwrap_or(100)
            });
        let meta = ClaudeFinishMeta {
            peak_context_tokens: summary.peak_context_tokens,
            cache_read_tokens: summary.cache_read_tokens,
            effective_model,
            ctx_pct,
        };
        let mut limit_hit = summary.limit_hit.filter(|_| !output.timed_out);
        let mut infra = summary.infra.filter(|_| !output.timed_out);
        if exit_code != Some(0)
            && !output.timed_out
            && summary.tokens_in == 0
            && summary.tokens_out == 0
            && limit_hit.is_none()
            && infra.is_none()
        {
            infra = auth_wording_infra(&summary.final_text)
                .or_else(|| auth_wording_infra(&output.tail));
        }
        if exit_code != Some(0)
            && !output.timed_out
            && !summary.saw_result
            && limit_hit.is_none()
            && infra.is_none()
        {
            // Scan only non-JSON stderr/crash lines so structured stream-json
            // telemetry (e.g. benign `rate_limit_event` `"status":"allowed"`)
            // or assistant prose cannot trigger false cooldowns, while real
            // mid-run HTTP 429/401/503/network crashes are still classified.
            let non_json = macos_oauth_refresh::non_json_lines(&output.tail);
            if !non_json.is_empty() {
                (limit_hit, infra) =
                    super::generic::classify_generic_failure(exit_code, false, &non_json);
            }
        }
        Ok((
            AgentOutcome {
                exit_code,
                timed_out: output.timed_out,
                final_text: summary.final_text,
                tokens_in: summary.tokens_in,
                tokens_out: summary.tokens_out,
                limit_hit,
                infra,
                log_tail: output.tail,
            },
            meta,
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use aaf_domain::ports::{InfraFailure, InfraKind, SandboxPolicy};

    fn test_request(run_id: &str, cwd: &Path) -> AgentRequest {
        AgentRequest {
            run_id: run_id.to_string(),
            prompt: "hi".to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            account: None,
            timeout_secs: 30,
            sandbox: SandboxPolicy::default(),
            json_schema: None,
            max_turns: None,
        }
    }

    #[test]
    fn first_run_once_error_preserves_port_error_and_records_ping_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let env = ExecEnv {
            data_dir: Some(data.to_string_lossy().into_owned()),
            ..ExecEnv::default()
        };
        let runner = ClaudeCodeRunner::new("claude", env);
        let req = test_request("run-r15-err-1", tmp.path());
        let spec = runner.command(&req).unwrap();

        let res = runner.run_with_hooks(
            &req,
            &spec,
            || (Some(1_000), (17, 5)),
            |_| unreachable!("reactive refresh must not run on run_once Err"),
            |_| Err(PortError::NotFound("missing cwd".to_string())),
        );
        assert!(matches!(res, Err(PortError::NotFound(ref m)) if m == "missing cwd"));
        assert_eq!(runner.take_error_tokens(&req.run_id), (17, 5));
        assert_eq!(runner.take_error_tokens(&req.run_id), (0, 0));

        let raw = fs::read_to_string(data.join("streams/run-r15-err-1.jsonl")).unwrap();
        assert!(raw.contains("tokens_in=17"), "{raw}");
        assert!(raw.contains("tokens_out=5"), "{raw}");
    }

    #[test]
    fn retry_run_once_error_preserves_port_error_and_records_combined_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let env = ExecEnv {
            data_dir: Some(data.to_string_lossy().into_owned()),
            ..ExecEnv::default()
        };
        let runner = ClaudeCodeRunner::new("claude", env);
        let req = test_request("run-r15-err-2", tmp.path());
        let spec = runner.command(&req).unwrap();
        let mut calls = 0u32;

        let res = runner.run_with_hooks(
            &req,
            &spec,
            || (Some(1_000), (10, 3)),
            |_| (true, (8, 2)),
            |_| {
                calls += 1;
                if calls == 1 {
                    Ok((
                        AgentOutcome {
                            exit_code: Some(1),
                            timed_out: false,
                            final_text: String::new(),
                            tokens_in: 0,
                            tokens_out: 0,
                            limit_hit: None,
                            infra: Some(InfraFailure {
                                kind: InfraKind::Auth,
                                raw: "OAuth token has expired".to_string(),
                            }),
                            log_tail: "OAuth token has expired".to_string(),
                        },
                        ClaudeFinishMeta {
                            peak_context_tokens: 0,
                            cache_read_tokens: 0,
                            effective_model: None,
                            ctx_pct: None,
                        },
                    ))
                } else {
                    Err(PortError::Invalid("bad run_id".to_string()))
                }
            },
        );
        assert_eq!(calls, 2);
        assert!(matches!(res, Err(PortError::Invalid(ref m)) if m == "bad run_id"));
        assert_eq!(runner.take_error_tokens(&req.run_id), (18, 5));
        assert_eq!(runner.take_error_tokens(&req.run_id), (0, 0));

        let raw = fs::read_to_string(data.join("streams/run-r15-err-2.jsonl")).unwrap();
        assert!(raw.contains("tokens_in=18"), "{raw}");
        assert!(raw.contains("tokens_out=5"), "{raw}");
    }

    #[test]
    fn claude_error_tokens_evicts_oldest_fifo_without_clearing_active() {
        let runner = ClaudeCodeRunner::new("claude", ExecEnv::default());
        for i in 0..65u64 {
            runner.record_error_tokens(&format!("run-{i}"), (i + 1, 2));
        }
        assert_eq!(runner.take_error_tokens("run-0"), (0, 0));
        assert_eq!(runner.take_error_tokens("run-1"), (2, 2));
        assert_eq!(runner.take_error_tokens("run-64"), (65, 2));
    }

    #[test]
    fn claude_zero_token_run_once_error_still_writes_stream_log_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let env = ExecEnv {
            data_dir: Some(data.to_string_lossy().into_owned()),
            ..ExecEnv::default()
        };
        let runner = ClaudeCodeRunner::new("claude", env);
        let req = test_request("run-r18-claude-zero-err", tmp.path());
        let spec = runner.command(&req).unwrap();

        let res = runner.run_with_hooks(
            &req,
            &spec,
            || (None, (0, 0)),
            |_| unreachable!(),
            |_| Err(PortError::NotFound("missing cwd".to_string())),
        );
        assert!(matches!(res, Err(PortError::NotFound(_))));
        assert_eq!(runner.take_error_tokens(&req.run_id), (0, 0));
        let raw = fs::read_to_string(data.join("streams/run-r18-claude-zero-err.jsonl")).unwrap();
        assert!(raw.contains("\"type\":\"start\""), "{raw}");
        assert!(raw.contains("\"type\":\"finish\""), "{raw}");
    }
}
