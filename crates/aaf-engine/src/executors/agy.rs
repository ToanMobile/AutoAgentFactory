//! Native headless executor for Antigravity CLI (`agy` / `antigravity`) with
//! JSON output, token accounting, and least-privilege `~/.gemini` confinement.
//!
//! Flags and JSON output shape were verified against `agy` v1.5.15.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use aaf_domain::account::ProviderKind;
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, InfraKind, PortError, PortResult,
};

use super::macos_oauth_refresh;
use super::pty::{CommandSpec, GENERIC_TAIL_BYTES};
use super::sandbox;
use super::{AccountPaths, ExecEnv, find_on_path, open_stream_log, run_confined_with_tail};

const RAW_LIMIT_CHARS: usize = 500;
mod budget;
mod classify;
mod parse;
use classify::classify_text_failure;
pub(crate) use parse::strip_ansi_and_json_object;
pub use parse::{AgyParsed, parse_agy_output};

/// Session-only `agy --settings` policy for read-only runs: allows `read_file(*)`
/// without prompting in headless print mode while explicitly denying shell
/// commands, file writes, MCP tools, and outbound URL reads (no
/// `--dangerously-skip-permissions` required).
pub const AGY_READ_ONLY_SETTINGS: &str = r#"{"permissions":{"allow":["read_file(*)"],"deny":["command(*)","write_file(*)","mcp(*)","read_url(*)"]}}"#;

/// Safe upper bound on a single argv element on Linux (`MAX_ARG_STRLEN` = 128 KiB).
pub const LINUX_MAX_PROMPT_BYTES: usize = 100_000;
const VALID_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Entries under `~/.gemini` that stay closed for writing in every sandboxed
/// Antigravity or Gemini CLI run (shared with [`super::generic::GenericRunner`]).
pub const GEMINI_CONFIG_CLOSED: &[&str] = &[
    "settings.json",
    "trusted_hooks.json",
    "trustedFolders.json",
    "GEMINI.md",
    "oauth_creds.json",
    "google_accounts.json",
    "projects.json",
    "config",
    "skills",
    "agents",
    "antigravity-cli/antigravity-oauth-token",
    "antigravity-cli/bin",
    "antigravity-cli/builtin",
    "antigravity-cli/mcp",
    "antigravity-cli/plugin_data",
    "antigravity-cli/settings.json",
    "antigravity-cli/updater",
    "antigravity-ide",
    "antigravity/mcp",
    "antigravity/builtin",
    "antigravity/bin",
    "antigravity/lib",
    "antigravity/daemon",
    "antigravity/plugin_data",
    "antigravity/knowledge",
];

/// Explicit runtime subdirs under `~/.gemini` that `agy` writes to (no glob `*`).
pub const AGY_RUNTIME_WRITABLE_SUBDIRS: &[&str] = &[
    "antigravity/conversations",
    "antigravity/brain",
    "antigravity/presence",
    "antigravity/annotations",
    "antigravity/cache",
    "antigravity/tmp",
    "antigravity-cli/log",
    "antigravity-cli/presence",
    "antigravity-cli/annotations",
    "antigravity-cli/brain",
    "antigravity-cli/cache",
    "antigravity-cli/conversations",
    "antigravity-cli/crashes",
    "antigravity-cli/implicit",
    "antigravity-cli/knowledge",
    "antigravity-cli/persistent_terminals",
    "antigravity-cli/scratch",
];

/// Returns absolute write-denied paths for every entry in [`GEMINI_CONFIG_CLOSED`].
pub fn closed_entries(gemini_root: &str) -> Vec<String> {
    let root = gemini_root.trim_end_matches('/');
    GEMINI_CONFIG_CLOSED
        .iter()
        .map(|entry| format!("{root}/{entry}"))
        .collect()
}

/// Native executor for Antigravity CLI (`agy` / `antigravity`).
#[derive(Debug, Clone)]
pub struct AgyRunner {
    bin: String,
    env: ExecEnv,
    model: Option<String>,
    effort: Option<String>,
}

fn validate_model(value: &str) -> PortResult<()> {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(PortError::Invalid(format!(
            "agy model = {value:?} must be a single non-empty token not starting with '-'"
        )));
    }
    Ok(())
}

fn validate_effort(value: &str) -> PortResult<String> {
    let lower = value.to_ascii_lowercase();
    if value.chars().any(|c| c.is_whitespace() || c.is_control())
        || !VALID_EFFORTS.contains(&lower.as_str())
    {
        return Err(PortError::Invalid(format!(
            "agy effort = {value:?} must be one of: low, medium, high, xhigh, max"
        )));
    }
    Ok(lower)
}

fn verified_runtime_subdir(
    root: &Path,
    root_canon: &Path,
    rel: &str,
    create: bool,
) -> PortResult<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(PortError::Invalid(format!(
                "agy runtime dir must not be a symlink: {}",
                cur.display()
            )));
        }
    }
    if create {
        std::fs::create_dir_all(&cur).map_err(|err| {
            PortError::Io(format!("create agy runtime dir {}: {err}", cur.display()))
        })?;
        let canon = std::fs::canonicalize(&cur).map_err(|err| {
            PortError::Io(format!(
                "canonicalize agy runtime dir {}: {err}",
                cur.display()
            ))
        })?;
        let expected = root_canon.join(rel);
        if canon != expected {
            return Err(PortError::Invalid(format!(
                "agy runtime dir escaped gemini root: {} -> {}",
                cur.display(),
                canon.display()
            )));
        }
    }
    Ok(cur)
}

/// The tool-call cap of a read-only request (plan challenger, reviewer).
/// Write runs are left alone: stopping early there could strand
/// uncommitted work.
fn tool_cap(request: &AgentRequest) -> Option<u32> {
    request
        .max_turns
        .filter(|&n| n > 0 && request.sandbox.read_only)
}

/// `agy` has no `--max-turns` flag, so a turn cap on a read-only request is
/// stated in the prompt (one uncapped run read 571k input tokens) and
/// enforced by the host (R22): the run streams, and past the cap it is
/// stopped and resumed with every tool denied (see `budget`).
fn budgeted_prompt(request: &AgentRequest) -> String {
    match tool_cap(request) {
        Some(n) => format!(
            "Tool budget: at most {n} tool calls in this run. Read only what the task needs; \
             when the budget is spent, stop exploring and give your final answer from what you have. \
             Do not launch subagents: their results never reach this run.\n\n{}",
            request.prompt
        ),
        None => request.prompt.clone(),
    }
}

fn validate_account(request: &AgentRequest) -> PortResult<()> {
    if let Some(acc) = &request.account
        && acc.provider != ProviderKind::Antigravity
    {
        return Err(PortError::Invalid(format!(
            "account {} is not an Antigravity account",
            acc.id
        )));
    }
    Ok(())
}

impl AgyRunner {
    /// `bin` is the path to the `agy` (or `antigravity`) binary.
    pub fn new(bin: impl Into<String>, env: ExecEnv) -> Self {
        Self {
            bin: bin.into(),
            env,
            model: None,
            effort: None,
        }
    }

    /// Sets optional `--model` and `--effort` flags. Empty strings leave the flag out.
    #[must_use]
    pub fn with_model_and_effort(mut self, model: &str, effort: &str) -> Self {
        self.model = (!model.is_empty()).then(|| model.to_string());
        self.effort = (!effort.is_empty()).then(|| effort.to_string());
        self
    }

    /// Resolves `agy` on `path_var`, falling back to `antigravity`.
    pub fn resolve_binary(path_var: &OsStr) -> Option<PathBuf> {
        find_on_path(path_var, "agy").or_else(|| find_on_path(path_var, "antigravity"))
    }

    /// The exact command executed for `request` (before sandboxing).
    pub fn command(&self, request: &AgentRequest) -> PortResult<CommandSpec> {
        if request.prompt.is_empty() {
            return Err(PortError::Invalid("empty prompt".to_string()));
        }
        validate_account(request)?;
        let prompt = budgeted_prompt(request);
        if cfg!(target_os = "linux") && prompt.len() > LINUX_MAX_PROMPT_BYTES {
            return Err(PortError::Invalid(
                "prompt exceeds Linux MAX_ARG_STRLEN safe limit for agy -p=".to_string(),
            ));
        }

        let format = if tool_cap(request).is_some() {
            "stream-json"
        } else {
            "json"
        };
        let mut args = vec![
            "--output-format".to_string(),
            format.to_string(),
            "--disable-slash-commands".to_string(),
        ];
        if request.sandbox.read_only {
            // Allow `read_file(*)` in headless print mode via session-only
            // `--settings` while explicitly denying `command(*)`, `write_file(*)`,
            // `mcp(*)`, and `read_url(*)` — never pass `--dangerously-skip-permissions`
            // in read-only mode.
            args.extend(["--mode", "plan", "--settings", AGY_READ_ONLY_SETTINGS].map(String::from));
        } else if request.sandbox.enabled {
            args.extend(["--mode", "auto", "--dangerously-skip-permissions"].map(String::from));
        } else {
            args.extend(["--mode", "accept-edits"].map(String::from));
        }
        if let Some(model) = &self.model {
            validate_model(model)?;
            args.extend(["--model".to_string(), model.clone()]);
        }
        if let Some(effort) = &self.effort {
            let norm = validate_effort(effort)?;
            args.extend(["--effort".to_string(), norm]);
        }
        if let Some(schema) = request
            .json_schema
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            args.extend(["--json-schema".to_string(), schema.to_string()]);
        }
        args.push(format!("-p={prompt}"));
        Ok(CommandSpec {
            program: self.bin.clone(),
            args,
            cwd: None,
            env: vec![
                ("AGY_CLI_DISABLE_AUTO_UPDATE".to_string(), "1".to_string()),
                ("BROWSER".to_string(), "false".to_string()),
            ],
            env_clear: false,
        })
    }

    /// The wrap-up turn of a read-only run stopped at its tool budget: the
    /// same conversation, every tool denied, the request's output format.
    fn resume_command(
        &self,
        request: &AgentRequest,
        conversation_id: &str,
        cap: u32,
    ) -> PortResult<CommandSpec> {
        if conversation_id.is_empty()
            || !conversation_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(PortError::Invalid(format!(
                "agy conversation id {conversation_id:?}"
            )));
        }
        let mut spec = self.command(request)?;
        // Streamed so the host stops the wrap-up too if it tries a tool.
        let mut args = vec![
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--disable-slash-commands".to_string(),
            "--mode".to_string(),
            "plan".to_string(),
            "--settings".to_string(),
            budget::AGY_NO_TOOLS_SETTINGS.to_string(),
            "--conversation".to_string(),
            conversation_id.to_string(),
        ];
        let mut rest = spec.args.iter();
        while let Some(arg) = rest.next() {
            if matches!(arg.as_str(), "--model" | "--effort" | "--json-schema") {
                args.push(arg.clone());
                if let Some(value) = rest.next() {
                    args.push(value.clone());
                }
            }
        }
        args.push(format!("-p={}", budget::wrap_up_prompt(cap)));
        spec.args = args;
        Ok(spec)
    }

    /// Builds least-privilege sandbox paths for `~/.gemini`, pre-creating the 6
    /// runtime subdirectories on both macOS and Linux when sandboxed.
    pub fn account_paths(&self, request: &AgentRequest) -> PortResult<AccountPaths> {
        validate_account(request)?;
        let gemini_root = request
            .account
            .as_ref()
            .map(|a| PathBuf::from(&a.config_dir))
            .or_else(|| {
                self.env
                    .home
                    .as_deref()
                    .filter(|h| !h.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".gemini"))
            });
        let Some(root) = gemini_root else {
            return Ok(AccountPaths::default());
        };
        let root_str = root.to_string_lossy().into_owned();
        let root_canon = sandbox::canonical(&root_str)?;
        let ag_dir = root.join("antigravity");
        let mut writable = Vec::with_capacity(AGY_RUNTIME_WRITABLE_SUBDIRS.len() + 8);
        for rel in AGY_RUNTIME_WRITABLE_SUBDIRS {
            let dir = verified_runtime_subdir(&root, &root_canon, rel, request.sandbox.enabled)?;
            writable.push(dir.to_string_lossy().into_owned());
        }
        #[cfg(target_os = "linux")]
        let writable_regex = {
            const AG_DB_FILES: [&str; 4] = [
                "conversation_summaries.db",
                "conversation_summaries.db-wal",
                "conversation_summaries.db-shm",
                "conversation_summaries.db-journal",
            ];
            const CLI_STATE_FILES: [&str; 7] = [
                "conversation_summaries.db",
                "conversation_summaries.db-wal",
                "conversation_summaries.db-shm",
                "conversation_summaries.db-journal",
                "cli.log",
                "jetski_state.pbtxt",
                "last_check.timestamp",
            ];
            let cli_dir = root.join("antigravity-cli");
            for (parent, rel_parent, seed_file, files) in [
                (
                    &ag_dir,
                    "antigravity",
                    Some(AG_DB_FILES[0]),
                    AG_DB_FILES.as_slice(),
                ),
                (
                    &cli_dir,
                    "antigravity-cli",
                    Some(CLI_STATE_FILES[0]),
                    CLI_STATE_FILES.as_slice(),
                ),
            ] {
                let _ = verified_runtime_subdir(
                    &root,
                    &root_canon,
                    rel_parent,
                    request.sandbox.enabled,
                )?;
                if request.sandbox.enabled
                    && let Some(seed) = seed_file
                {
                    let seed_path = parent.join(seed);
                    if std::fs::symlink_metadata(&seed_path)
                        .is_ok_and(|m| m.file_type().is_symlink())
                    {
                        return Err(PortError::Invalid(format!(
                            "agy runtime file must not be a symlink: {}",
                            seed_path.display()
                        )));
                    }
                    match std::fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&seed_path)
                    {
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(err) => {
                            return Err(PortError::Io(format!(
                                "create agy runtime file {}: {err}",
                                seed_path.display()
                            )));
                        }
                    }
                }
                for name in files {
                    let path = parent.join(name);
                    if std::fs::symlink_metadata(&path)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                    {
                        writable.push(path.to_string_lossy().into_owned());
                    }
                }
            }
            Vec::new()
        };
        #[cfg(not(target_os = "linux"))]
        let writable_regex = {
            let ag_str = ag_dir.to_string_lossy();
            let canon_ag = sandbox::canonical(&ag_str)?;
            let canon_ag_str = canon_ag.to_str().ok_or_else(|| {
                PortError::Invalid(format!("gemini path is not UTF-8: {}", canon_ag.display()))
            })?;
            let cli_dir = verified_runtime_subdir(
                &root,
                &root_canon,
                "antigravity-cli",
                request.sandbox.enabled,
            )?;
            let cli_str = cli_dir.to_string_lossy();
            let canon_cli = sandbox::canonical(&cli_str)?;
            let canon_cli_str = canon_cli.to_str().ok_or_else(|| {
                PortError::Invalid(format!(
                    "gemini cli path is not UTF-8: {}",
                    canon_cli.display()
                ))
            })?;
            vec![
                format!(
                    "^{}/conversation_summaries\\.db(-wal|-shm|-journal)?$",
                    sandbox::regex_escape(canon_ag_str)
                ),
                format!(
                    "^{}/(conversation_summaries\\.db(-wal|-shm|-journal)?|cli\\.log|jetbox_summaries_proto\\.pb(\\.[0-9a-fA-F-]+\\.tmp)?|jetski_state\\.pbtxt|last_check\\.timestamp)$",
                    sandbox::regex_escape(canon_cli_str)
                ),
            ]
        };
        Ok(AccountPaths {
            writable,
            write_denied: closed_entries(&root_str),
            writable_regex,
        })
    }
}

impl AgentRunner for AgyRunner {
    fn run(&self, request: &AgentRequest) -> PortResult<AgentOutcome> {
        let spec = self.command(request)?;
        // Refresh Antigravity OAuth on the host every 40m before entering Seatbelt.
        let pre_run_mdat = macos_oauth_refresh::preflight_agy(&self.bin, &self.env, request);
        let mut log = open_stream_log(&self.env, request);
        log.write_start("antigravity", self.model.as_deref());

        let started = std::time::Instant::now();
        // Every exit closes the stream log with a `finish` line, an error
        // before the CLI started included (as the Claude and generic runners do).
        let run_once = |log: &mut super::stream_log::StreamLog| {
            self.run_once(request, &spec).inspect_err(|err| {
                log.write_event(
                    "finish",
                    Some("antigravity"),
                    Some(&format!("error: {err}")),
                );
            })
        };
        let mut outcome = run_once(&mut log)?;
        let elapsed = started.elapsed();
        let non_json_tail = strip_ansi_and_json_object(&outcome.log_tail);
        let auth_or_none = outcome
            .infra
            .as_ref()
            .is_none_or(|i| i.kind == InfraKind::Auth);
        if outcome.exit_code != Some(0)
            && !outcome.timed_out
            && outcome.limit_hit.is_none()
            && auth_or_none
            && macos_oauth_refresh::is_agy_auth_retryable(outcome.infra.as_ref(), &non_json_tail)
            && macos_oauth_refresh::refresh_agy_now(
                &self.bin,
                &self.env,
                request,
                pre_run_mdat.as_deref(),
            )
        {
            let safe_to_rerun = outcome.tokens_in == 0
                && outcome.tokens_out == 0
                && (request.sandbox.read_only || elapsed < std::time::Duration::from_secs(20));
            if safe_to_rerun {
                log.write_event(
                    "retry",
                    Some("antigravity"),
                    Some("oauth_refreshed_on_host"),
                );
                outcome = run_once(&mut log)?;
            } else {
                outcome.infra =
                    macos_oauth_refresh::reclassify_refreshed_keychain_failure(outcome.infra);
            }
        }
        let exit = outcome
            .exit_code
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        let finish = format!(
            "exit={exit} timed_out={} tokens_in={} tokens_out={}",
            outcome.timed_out, outcome.tokens_in, outcome.tokens_out
        );
        log.write_event("finish", Some("antigravity"), Some(&finish));
        Ok(outcome)
    }

    fn reports_tokens(&self) -> bool {
        true
    }
}

impl AgyRunner {
    fn run_once(&self, request: &AgentRequest, spec: &CommandSpec) -> PortResult<AgentOutcome> {
        let account = self.account_paths(request)?;
        let expect_structured = request
            .json_schema
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let Some(cap) = tool_cap(request) else {
            let out = run_confined_with_tail(
                spec.clone(),
                request,
                &self.env,
                account,
                "antigravity",
                None,
                GENERIC_TAIL_BYTES,
            )?;
            return Ok(outcome_from(out, None, expect_structured));
        };
        let started = std::time::Instant::now();
        let (out, seen) = self.run_streamed(spec.clone(), request, account.clone(), cap)?;
        if !seen.over_budget {
            return Ok(streamed_outcome(out, &seen, expect_structured));
        }
        // Past the budget no result is kept (`StreamWatch::feed`), so only a
        // wrap-up answer can succeed; a run that never named its
        // conversation cannot be resumed and fails.
        let Some(conversation) = seen.conversation_id.clone() else {
            return Ok(failed_unless_answered(streamed_outcome(
                out,
                &seen,
                expect_structured,
            )));
        };
        // The wrap-up gets what is left of the request's time (and its run
        // deadline); its tools are all denied, and a model that keeps trying
        // them is stopped.
        let mut wrap_request = request.clone();
        wrap_request.timeout_secs =
            budget::wrap_up_secs(request.timeout_secs, started.elapsed().as_secs());
        let resume = self.resume_command(request, &conversation, cap)?;
        let (wrap, wrap_seen) =
            self.run_streamed(resume, &wrap_request, account, budget::WRAP_UP_DENIED_TOOLS)?;
        let wrap_has_result = wrap_seen.result.is_some();
        let mut outcome = streamed_outcome(wrap, &wrap_seen, expect_structured);
        if !wrap_has_result {
            outcome = failed_unless_answered(outcome);
        }
        if wrap_has_result {
            // The resumed result's usage covers the whole conversation
            // (verified live); never report less than the stopped run's
            // finished steps.
            outcome.tokens_in = outcome.tokens_in.max(seen.tokens_in);
            outcome.tokens_out = outcome.tokens_out.max(seen.tokens_out);
        } else {
            // R23 (agy P2): a resumed turn does not replay earlier steps, so
            // its finished steps without a result are new usage.
            outcome.tokens_in = outcome.tokens_in.saturating_add(seen.tokens_in);
            outcome.tokens_out = outcome.tokens_out.saturating_add(seen.tokens_out);
        }
        Ok(outcome)
    }

    /// Runs one streamed `agy` process under a tool budget: past it, the
    /// run's process group is killed, as on a timeout.
    fn run_streamed(
        &self,
        spec: CommandSpec,
        request: &AgentRequest,
        account: AccountPaths,
        cap: u32,
    ) -> PortResult<(super::pty::PtyOutput, budget::StreamWatch)> {
        let watch = Arc::new(Mutex::new(budget::StreamWatch::new(cap)));
        let feed = Arc::clone(&watch);
        let out = run_confined_with_tail(
            spec,
            request,
            &self.env,
            account,
            "antigravity",
            Some(Box::new(move |line: &str| {
                if feed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .feed(line)
                {
                    super::pty::LineAction::Stop
                } else {
                    super::pty::LineAction::Continue
                }
            })),
            GENERIC_TAIL_BYTES,
        )?;
        let seen = std::mem::take(&mut *watch.lock().unwrap_or_else(PoisonError::into_inner));
        Ok((out, seen))
    }
}

/// The outcome of a streamed run: its `result` event when it has one, else
/// a failure classified from what is not an event (events quote the
/// model's text), with the usage of the steps that finished.
fn streamed_outcome(
    mut out: super::pty::PtyOutput,
    seen: &budget::StreamWatch,
    expect_structured: bool,
) -> AgentOutcome {
    out.tail = budget::non_event_lines(&out.tail);
    let mut outcome = outcome_from(out, seen.result.as_deref(), expect_structured);
    outcome.tokens_in = outcome.tokens_in.max(seen.tokens_in);
    outcome.tokens_out = outcome.tokens_out.max(seen.tokens_out);
    outcome
}

/// A stopped run with no answer to show is a failure even when the process
/// exited 0 (it may exit before the host's stop lands).
fn failed_unless_answered(mut outcome: AgentOutcome) -> AgentOutcome {
    if outcome.exit_code == Some(0) {
        outcome.exit_code = Some(1);
    }
    outcome
}

/// The outcome of one `agy` process: `result` is the final `result` object
/// of a streamed run, else the output tail is parsed as `--output-format json`.
fn outcome_from(
    out: super::pty::PtyOutput,
    result: Option<&str>,
    expect_structured: bool,
) -> AgentOutcome {
    let mut parsed = parse_agy_output(result.unwrap_or(&out.tail), expect_structured);
    let exit_code = if parsed.is_error && out.exit_code == Some(0) {
        Some(1)
    } else {
        out.exit_code
    };
    let should_scan_tail = !parsed.is_local_cap_error
        && (!parsed.usage_present || parsed.is_error || parsed.final_text.is_empty());
    if exit_code != Some(0)
        && parsed.limit_hit.is_none()
        && parsed.infra.is_none()
        && should_scan_tail
    {
        let non_json = strip_ansi_and_json_object(&out.tail);
        if !non_json.trim().is_empty() {
            let (limit, infra) = classify_text_failure(None, &non_json);
            parsed.limit_hit = limit;
            parsed.infra = infra;
        }
    }
    AgentOutcome {
        exit_code,
        timed_out: out.timed_out,
        final_text: parsed.final_text,
        tokens_in: parsed.tokens_in,
        tokens_out: parsed.tokens_out,
        limit_hit: parsed.limit_hit.filter(|_| !out.timed_out),
        infra: parsed.infra.filter(|_| !out.timed_out),
        log_tail: out.tail,
    }
}
