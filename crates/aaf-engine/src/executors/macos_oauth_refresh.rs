//! Host-side macOS OAuth pre-flight & reactive refresh for sandboxed `claude`
//! and `agy` runs.
//!
//! Seatbelt intentionally denies all writes to `~/Library/Keychains/` and
//! `~/.gemini/antigravity-cli/antigravity-oauth-token` so a confined agent can
//! never modify Keychain items or auth files. When a short-lived OAuth access
//! token expires (~8h for Claude, ~1h for Antigravity), the CLI inside
//! `sandbox-exec` cannot save the refreshed token back to Keychain and fails.
//!
//! This module refreshes expired/near-expiry tokens **on the host** inside a
//! minimal Seatbelt profile that denies `AAF_DATA_DIR`, `~/.ssh`, `~/.aws`,
//! `~/.gnupg`, and `task_cwd` BEFORE reopening ONLY the host-private empty
//! `cwd` (`0700`, exclusive `mkdir`) and `~/Library/Keychains`, with zero tools,
//! zero MCP servers, `CLAUDE_CODE_SAFE_MODE=1` / `AGY_CLI_DISABLE_AUTO_UPDATE=1`,
//! cross-process file locks with failure backoff under `<data_dir>/oauth-refresh/`,
//! and full process-group timeout cleanup via [`crate::process::run_with_timeout`].

use aaf_domain::ports::{AgentRequest, InfraFailure, InfraKind};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{ExecEnv, agent_env, should_deny_macos_keychain};

#[cfg(target_os = "macos")]
mod grok;
#[cfg(target_os = "macos")]
mod host;
#[cfg(target_os = "macos")]
mod seatbelt;

/// Threshold at which a 64 KiB PTY tail is considered byte-truncated so its
/// leading partial line (which may be a mid-JSON fragment) is discarded.
const TRUNCATED_TAIL_THRESHOLD_BYTES: usize = 60 * 1024;

/// Computes the macOS Keychain service name Claude Code uses for `config_dir`.
///
/// Matches Claude Code's `Claude Code-credentials-<sha256(config_dir)[..8]>`
/// convention when `CLAUDE_CONFIG_DIR` is set, or `Claude Code-credentials`
/// for the default profile.
#[must_use]
pub fn claude_keychain_service(config_dir: Option<&str>) -> String {
    match config_dir.filter(|s| !s.trim().is_empty()) {
        Some(dir) => format!("Claude Code-credentials-{}", sha256_prefix_hex(dir, 4)),
        None => "Claude Code-credentials".to_string(),
    }
}

fn sha256_prefix_hex(input: &str, bytes: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(bytes * 2);
    for byte in digest.iter().take(bytes) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

struct NonEmptySecret(bool);

impl<'de> Deserialize<'de> for NonEmptySecret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = NonEmptySecret;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("optional string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(NonEmptySecret(!v.trim().is_empty()))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(NonEmptySecret(false))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(NonEmptySecret(false))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Deserialize)]
struct ClaudeOAuthMeta {
    #[serde(rename = "expiresAt")]
    expires_at: i64,
    #[serde(rename = "refreshToken", default)]
    refresh_token: Option<NonEmptySecret>,
}

#[derive(Deserialize)]
struct ClaudeKeychainPayload {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: ClaudeOAuthMeta,
}

/// Parses `(expires_at_ms, has_refresh_token)` from Claude Keychain JSON
/// without allocating or retaining any `accessToken`/`refreshToken` strings.
#[must_use]
pub fn parse_claude_oauth_expiry_ms(raw_json: &str) -> Option<(i64, bool)> {
    let payload: ClaudeKeychainPayload = serde_json::from_str(raw_json.trim()).ok()?;
    let has_refresh = payload.claude_ai_oauth.refresh_token.is_some_and(|s| s.0);
    Some((payload.claude_ai_oauth.expires_at, has_refresh))
}

/// Filters out structured JSON object lines from a raw PTY tail so error
/// classifiers only inspect raw CLI stderr / crash lines, never assistant
/// prose, diffs, or tool results. When the tail reached the 64 KiB byte cap,
/// drops the potentially mid-line first fragment up to the first newline.
#[must_use]
pub fn non_json_lines(raw: &str) -> String {
    let body = if raw.len() >= TRUNCATED_TAIL_THRESHOLD_BYTES {
        raw.find('\n').map_or("", |i| &raw[i + 1..])
    } else {
        raw
    };
    body.lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !matches!(
                    serde_json::from_str::<serde_json::Value>(trimmed),
                    Ok(serde_json::Value::Object(_))
                )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// True when a single CLI error line indicates a Claude OAuth refresh failed
/// specifically because writing to the macOS Keychain was blocked.
///
/// Matches line-by-line so unrelated prose or diff hunks hundreds of lines
/// apart can never trigger a false positive.
#[must_use]
pub fn is_claude_keychain_save_error(text: &str) -> bool {
    text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("can't save to the keychain")
            || lower.contains("cannot save to the keychain")
            || (lower.contains("failed to refresh oauth token") && lower.contains("keychain"))
            || (lower.contains("could not refresh your login") && lower.contains("keychain"))
            || (lower.contains("oauth token") && lower.contains("save to the keychain"))
    })
}

/// True when a Claude run failed with a Keychain-save error OR a structured
/// `InfraKind::Auth` reporting an expired OAuth access token (which occurs when
/// the confined worker could not acquire Claude's credential-store lock to
/// refresh inline).
#[must_use]
pub fn is_claude_auth_retryable(infra: Option<&InfraFailure>, non_json_tail: &str) -> bool {
    if let Some(failure) = infra {
        if failure.kind != InfraKind::Auth {
            return false;
        }
        let lower = failure.raw.to_ascii_lowercase();
        if is_claude_keychain_save_error(&failure.raw)
            || lower.contains("oauth access token has expired")
            || lower.contains("oauth token has expired")
        {
            return true;
        }
    }
    is_claude_keychain_save_error(non_json_tail)
}

fn line_is_agy_keyring_or_login_error(line: &str) -> bool {
    const PERMANENT: &[&str] = &[
        "invalid_api_key",
        "invalid api key",
        "invalid_grant",
        "permission_denied",
    ];
    let lower = line.to_ascii_lowercase();
    !PERMANENT.iter().any(|p| lower.contains(p))
        && (lower.contains("not logged into antigravity")
            || lower.contains("failed keyring savetoken")
            || lower.contains("failed to save refreshed token")
            || lower.contains("keyring savetoken failed"))
}

/// True when an `agy` failure explicitly reports an Antigravity keyring/token-
/// save or login failure (rejecting generic `not logged in`, HTTP 401/403 from
/// unrelated test output, and permanent non-refreshable auth errors).
#[must_use]
pub fn is_agy_auth_retryable(infra: Option<&InfraFailure>, non_json_text: &str) -> bool {
    if let Some(failure) = infra {
        if failure.kind != InfraKind::Auth {
            return false;
        }
        if failure.raw.lines().any(line_is_agy_keyring_or_login_error) {
            return true;
        }
    }
    non_json_text
        .lines()
        .any(line_is_agy_keyring_or_login_error)
}

/// Converts a mid-run Keychain-save failure into a typed
/// [`InfraKind::OAuthRefreshed`] once host-side refresh succeeded and was
/// verified in Keychain, so the account is not quarantined for 1h and
/// `Mode::Drain`/`Mode::Once` can retry once cleanly without string matching.
#[must_use]
pub fn reclassify_refreshed_keychain_failure(
    original: Option<InfraFailure>,
) -> Option<InfraFailure> {
    let raw = original
        .map(|f| f.raw)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "mid-run OAuth expiry inside Seatbelt".to_string());
    Some(InfraFailure {
        kind: InfraKind::OAuthRefreshed,
        raw: format!("oauth refreshed on host after sandbox keychain write denial ({raw})"),
    })
}

fn oauth_refresh_disabled() -> bool {
    std::env::var_os("AAF_DISABLE_OAUTH_REFRESH").is_some()
}

fn resolved_claude_config_dir(
    request: &AgentRequest,
    effective_env: &[(String, String)],
) -> Option<String> {
    if let Some(acc) = &request.account
        && !acc.config_dir.trim().is_empty()
    {
        return Some(acc.config_dir.clone());
    }
    effective_env
        .iter()
        .rev()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| v.clone())
        .filter(|v| !v.trim().is_empty())
}

fn should_manage_keychain_oauth(
    env: &ExecEnv,
    request: &AgentRequest,
    executor: &str,
    effective_env: &[(String, String)],
) -> bool {
    cfg!(target_os = "macos")
        && request.sandbox.enabled
        && !oauth_refresh_disabled()
        && !should_deny_macos_keychain(env.keychain_policy, executor, effective_env)
}

/// Read-only host check of Claude OAuth `expiresAt` (ms) in macOS Keychain for
/// `config_dir` (returns `None` on non-macOS, when `AAF_DISABLE_OAUTH_REFRESH`
/// is set, for API-key accounts, or if unreadable/no refresh token so non-OAuth
/// setups are never blocked).
pub fn claude_oauth_expiry_ms(config_dir: Option<&str>) -> Option<i64> {
    if oauth_refresh_disabled() {
        return None;
    }
    macos_impl::read_claude_oauth_expiry_for_dir(config_dir)
}

/// Proactively refreshes a Claude OAuth token on the host if its Keychain entry
/// exists, has a refresh token, and is expired or expiring within 4 minutes.
/// Returns `(observed_expires_at_ms, (ping_tokens_in, ping_tokens_out))`.
pub(crate) fn preflight_claude(
    claude_bin: &str,
    env: &ExecEnv,
    request: &AgentRequest,
    passed_env: &[(String, String)],
) -> (Option<i64>, (u64, u64)) {
    let effective_env = agent_env(env, passed_env);
    if !should_manage_keychain_oauth(env, request, "claude", &effective_env) {
        return (None, (0, 0));
    }
    let config_dir = resolved_claude_config_dir(request, &effective_env);
    macos_impl::preflight_claude_impl(claude_bin, env, &request.cwd, config_dir.as_deref())
}

/// Runs a single host-side Claude OAuth refresh after a sandboxed run hit a
/// Keychain write denial. Returns `(true, ping_tokens)` ONLY when Keychain
/// `expiresAt` is verified to have strictly advanced into the future.
pub(crate) fn refresh_claude_now(
    claude_bin: &str,
    env: &ExecEnv,
    request: &AgentRequest,
    passed_env: &[(String, String)],
    pre_run_expiry_ms: Option<i64>,
) -> (bool, (u64, u64)) {
    let effective_env = agent_env(env, passed_env);
    if !should_manage_keychain_oauth(env, request, "claude", &effective_env) {
        return (false, (0, 0));
    }
    let config_dir = resolved_claude_config_dir(request, &effective_env);
    macos_impl::refresh_claude_now_impl(
        claude_bin,
        env,
        &request.cwd,
        config_dir.as_deref(),
        pre_run_expiry_ms,
    )
}

/// Proactively refreshes Antigravity's OAuth token via minimal-Seatbelt host
/// `agy models` at most once every 40 minutes across processes (non-blocking).
/// Returns the observed Keychain `mdat` metadata baseline before the run so a
/// concurrent worker can detect a peer refresh.
pub(crate) fn preflight_agy(
    agy_bin: &str,
    env: &ExecEnv,
    request: &AgentRequest,
) -> Option<String> {
    let effective_env = agent_env(env, &[]);
    if !should_manage_keychain_oauth(env, request, "antigravity", &effective_env) {
        return None;
    }
    macos_impl::preflight_agy_impl(agy_bin, env, &request.cwd)
}

/// Runs host-side `agy models` once after a confirmed keyring/Antigravity auth
/// failure inside Seatbelt. Returns `true` ONLY when the Keychain item's
/// modification timestamp (`mdat`) actually changed (either by a peer since
/// `pre_run_mdat` or by this host refresh).
pub(crate) fn refresh_agy_now(
    agy_bin: &str,
    env: &ExecEnv,
    request: &AgentRequest,
    pre_run_mdat: Option<&str>,
) -> bool {
    let effective_env = agent_env(env, &[]);
    if !should_manage_keychain_oauth(env, request, "antigravity", &effective_env) {
        return false;
    }
    macos_impl::refresh_agy_now_impl(agy_bin, env, &request.cwd, pre_run_mdat)
}

/// Runs a confined, lock-coordinated host-side `grok` zero-tools 1-turn refresh
/// ping when `<grok_config_dir>/auth.json` has expired/near-expiry OIDC tokens.
/// Honors `oauth_refresh_disabled()`. Returns `Ok((tokens_in, tokens_out))` on
/// success/skip, or `Err((InfraFailure, (tokens_in, tokens_out)))` with
/// `InfraKind::Auth` only on real auth failures and `InfraKind::Network` on
/// transient/timeout/setup failures when tokens are already expired.
pub(crate) fn preflight_grok(
    grok_bin: &str,
    env: &ExecEnv,
    request: &AgentRequest,
) -> Result<(u64, u64), (InfraFailure, (u64, u64))> {
    if !request.sandbox.enabled || oauth_refresh_disabled() {
        return Ok((0, 0));
    }
    let Some(grok_dir) = grok_config_dir_for(request, env) else {
        return Ok((0, 0));
    };
    grok_impl::preflight_grok_impl(grok_bin, env, &request.cwd, &grok_dir)
}

/// Captures the SHA-256 fingerprint of `<grok_config_dir>/auth.json` before a
/// sandboxed `grok` run so reactive recovery can verify a genuine refresh.
pub(crate) fn grok_auth_fingerprint(env: &ExecEnv, request: &AgentRequest) -> Option<String> {
    if !request.sandbox.enabled || oauth_refresh_disabled() {
        return None;
    }
    let grok_dir = grok_config_dir_for(request, env)?;
    grok_impl::auth_file_fingerprint(&grok_dir.join("auth.json"))
}

/// Runs the confined host-side `grok` refresh ping once after a confirmed Grok
/// auth/expiry failure inside Seatbelt. Returns `(true, tokens)` ONLY when
/// `auth.json` actually changed since `pre_run_fp` AND is no longer expired.
pub(crate) fn refresh_grok_now(
    grok_bin: &str,
    env: &ExecEnv,
    request: &AgentRequest,
    pre_run_fp: Option<&str>,
) -> (bool, (u64, u64)) {
    if !request.sandbox.enabled || oauth_refresh_disabled() {
        return (false, (0, 0));
    }
    let Some(grok_dir) = grok_config_dir_for(request, env) else {
        return (false, (0, 0));
    };
    grok_impl::refresh_grok_now_impl(grok_bin, env, &request.cwd, &grok_dir, pre_run_fp)
}

fn grok_config_dir_for(request: &AgentRequest, env: &ExecEnv) -> Option<std::path::PathBuf> {
    if let Some(acc) = &request.account
        && acc.provider == aaf_domain::account::ProviderKind::Grok
        && !acc.config_dir.trim().is_empty()
    {
        return Some(std::path::PathBuf::from(&acc.config_dir));
    }
    env.home
        .as_deref()
        .filter(|h| !h.trim().is_empty())
        .map(|h| std::path::Path::new(h).join(".grok"))
}

/// Builds the confined Seatbelt profile for host-side `grok` OIDC refresh ping.
#[cfg(target_os = "macos")]
pub fn host_grok_refresh_profile(
    env: &ExecEnv,
    home: &std::path::Path,
    task_cwd: &str,
    empty_cwd: &std::path::Path,
    grok_config_dir: &std::path::Path,
) -> Option<String> {
    seatbelt::build_grok_refresh_profile(None, env, home, task_cwd, empty_cwd, grok_config_dir)
}

/// Builds the confined Seatbelt profile for a specific canonical `grok` binary
/// (denying all `process-exec` except `bin`).
#[cfg(target_os = "macos")]
pub fn host_grok_refresh_profile_for_bin(
    bin: &std::path::Path,
    env: &ExecEnv,
    home: &std::path::Path,
    task_cwd: &str,
    empty_cwd: &std::path::Path,
    grok_config_dir: &std::path::Path,
) -> Option<String> {
    seatbelt::build_grok_refresh_profile(Some(bin), env, home, task_cwd, empty_cwd, grok_config_dir)
}

/// Injectable entry point exposing Grok OIDC pre-flight lock/recheck/backoff/error-kind
/// control flow for deterministic testing without network or real Keychain/Grok state.
#[cfg(target_os = "macos")]
pub fn preflight_grok_with_runner<F>(
    grok_config_dir: &std::path::Path,
    env: &ExecEnv,
    now_fn: &dyn Fn() -> i64,
    run_refresh: F,
) -> Result<(), InfraFailure>
where
    F: FnMut() -> Result<(), InfraKind>,
{
    grok::preflight_grok_with(grok_config_dir, env, now_fn, run_refresh)
}

/// Injectable entry point exposing Grok OIDC pre-flight control flow together
/// with billed refresh-ping `(tokens_in, tokens_out)` accounting.
#[cfg(target_os = "macos")]
pub fn preflight_grok_with_usage_runner<F>(
    grok_config_dir: &std::path::Path,
    env: &ExecEnv,
    now_fn: &dyn Fn() -> i64,
    run_refresh: F,
) -> Result<(u64, u64), (InfraFailure, (u64, u64))>
where
    F: FnMut() -> (Result<(), InfraKind>, (u64, u64)),
{
    grok::preflight_grok_with_usage(grok_config_dir, env, now_fn, run_refresh)
}

/// Injectable entry point exposing reactive Grok OIDC post-run recovery for
/// deterministic testing without network or real Grok state.
#[cfg(target_os = "macos")]
pub fn refresh_grok_now_with_runner<F>(
    grok_config_dir: &std::path::Path,
    env: &ExecEnv,
    pre_run_fp: Option<&str>,
    now_fn: &dyn Fn() -> i64,
    run_refresh: F,
) -> bool
where
    F: FnMut() -> Result<(), InfraKind>,
{
    grok::refresh_grok_now_with(grok_config_dir, env, pre_run_fp, now_fn, run_refresh)
}

/// Exposes Claude `--output-format json` refresh ping usage extraction for tests.
#[cfg(target_os = "macos")]
pub use host::parse_claude_ping_usage;

/// Injectable entry point exposing Claude OAuth pre-flight `Stamp::Noop`
/// cooldown, expiry bypass, and billed ping token accounting for deterministic tests.
#[cfg(target_os = "macos")]
pub fn preflight_claude_with_usage_runner<R, P>(
    service: &str,
    env: &ExecEnv,
    now_ms_fn: &dyn Fn() -> i64,
    read_expiry: R,
    run_ping: P,
) -> (Option<i64>, (u64, u64))
where
    R: FnMut() -> Option<(i64, bool)>,
    P: FnMut() -> (bool, (u64, u64)),
{
    host::preflight_claude_with_usage(service, env, now_ms_fn, read_expiry, run_ping)
}

/// Injectable entry point exposing Claude reactive OAuth recovery together with
/// `Stamp::Noop` preservation and billed ping token accounting.
#[cfg(target_os = "macos")]
pub fn refresh_claude_now_with_usage_runner<R, P>(
    service: &str,
    env: &ExecEnv,
    pre_run_expiry_ms: Option<i64>,
    now_ms_fn: &dyn Fn() -> i64,
    read_expiry: R,
    run_ping: P,
) -> (bool, (u64, u64))
where
    R: FnMut() -> Option<(i64, bool)>,
    P: FnMut() -> (bool, (u64, u64)),
{
    host::refresh_claude_now_with_usage(
        service,
        env,
        pre_run_expiry_ms,
        now_ms_fn,
        read_expiry,
        run_ping,
    )
}

/// Exposes the production exit-status/output classifier used by host-side
/// `grok` OIDC refresh pings for table-driven testing.
#[cfg(target_os = "macos")]
pub use grok::classify_grok_refresh_output;

/// Validates that a candidate `grok` binary matches the trusted host binary
/// resolved via `PATH`/`~/.grok/bin/grok` and does not live in a forbidden dir.
#[cfg(target_os = "macos")]
pub fn validate_grok_refresh_bin(
    bin: &str,
    env: &ExecEnv,
    home: &std::path::Path,
    task_cwd: &str,
) -> Option<std::path::PathBuf> {
    seatbelt::validate_grok_host_bin(bin, env, home, task_cwd)
}

/// Builds the full confined Seatbelt command (`sandbox-exec -p ... -- <grok> ...`)
/// used for host-side Grok OIDC refresh pings, exposed for launch-setup testing.
#[cfg(target_os = "macos")]
pub fn host_grok_refresh_command(
    bin: &std::path::Path,
    env: &ExecEnv,
    home: &std::path::Path,
    task_cwd: &str,
    empty_cwd: &std::path::Path,
    grok_config_dir: &std::path::Path,
) -> Option<std::process::Command> {
    seatbelt::build_grok_refresh_cmd(bin, env, home, task_cwd, empty_cwd, grok_config_dir)
}

/// Builds the minimal Seatbelt profile used by host-side OAuth refresh:
/// denies `data_dir`, `~/.ssh`, `~/.aws`, `~/.gnupg`, and `task_cwd` FIRST
/// (failing closed if any path cannot be quoted), then reopens ONLY `empty_cwd`
/// (with its directory entry write-denied), `keychain_dir`, and (for Claude)
/// the 3 OAuth refresh lock paths under `claude_config_dir`.
#[cfg(target_os = "macos")]
pub fn host_refresh_seatbelt_profile(
    empty_cwd: &std::path::Path,
    keychain_dir: &std::path::Path,
    claude_config_dir: Option<&std::path::Path>,
    denied_dirs: &[&std::path::Path],
) -> Option<String> {
    seatbelt::build_seatbelt_profile(empty_cwd, keychain_dir, claude_config_dir, denied_dirs)
}

/// Builds the full production host-refresh Seatbelt profile (including default
/// denied dirs such as `~/.ssh`, `~/.gemini`, `data_dir`, and `task_cwd`).
#[cfg(target_os = "macos")]
pub fn host_refresh_command_profile(
    env: &ExecEnv,
    home: &std::path::Path,
    task_cwd: &str,
    empty_cwd: &std::path::Path,
    claude_config_dir: Option<&std::path::Path>,
) -> Option<String> {
    seatbelt::build_host_sandbox_profile(env, home, task_cwd, empty_cwd, claude_config_dir)
}

#[cfg(target_os = "macos")]
use grok as grok_impl;
#[cfg(target_os = "macos")]
use host as macos_impl;

#[cfg(not(target_os = "macos"))]
use macos_impl as grok_impl;

#[cfg(not(target_os = "macos"))]
mod macos_impl {
    use super::*;

    pub(super) fn read_claude_oauth_expiry_for_dir(_: Option<&str>) -> Option<i64> {
        None
    }
    pub(super) fn preflight_claude_impl(
        _: &str,
        _: &ExecEnv,
        _: &str,
        _: Option<&str>,
    ) -> (Option<i64>, (u64, u64)) {
        (None, (0, 0))
    }
    pub(super) fn refresh_claude_now_impl(
        _: &str,
        _: &ExecEnv,
        _: &str,
        _: Option<&str>,
        _: Option<i64>,
    ) -> (bool, (u64, u64)) {
        (false, (0, 0))
    }
    pub(super) fn preflight_agy_impl(_: &str, _: &ExecEnv, _: &str) -> Option<String> {
        None
    }
    pub(super) fn refresh_agy_now_impl(_: &str, _: &ExecEnv, _: &str, _: Option<&str>) -> bool {
        false
    }
    pub(super) fn preflight_grok_impl(
        _: &str,
        _: &ExecEnv,
        _: &str,
        _: &std::path::Path,
    ) -> Result<(u64, u64), (InfraFailure, (u64, u64))> {
        Ok((0, 0))
    }
    pub(super) fn auth_file_fingerprint(_: &std::path::Path) -> Option<String> {
        None
    }
    pub(super) fn refresh_grok_now_impl(
        _: &str,
        _: &ExecEnv,
        _: &str,
        _: &std::path::Path,
        _: Option<&str>,
    ) -> (bool, (u64, u64)) {
        (false, (0, 0))
    }
}
