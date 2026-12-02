//! Host-side macOS Grok OIDC pre-flight & reactive refresh under minimal Seatbelt.

use std::fs;
use std::path::Path;
use std::time::Duration;

use aaf_domain::ports::{InfraFailure, InfraKind};
use sha2::{Digest, Sha256};

use super::host::{
    CrossProcessLock, EmptyTempDir, FAILED_ATTEMPT_BACKOFF_SECS, REACTIVE_LOCK_TIMEOUT, Stamp,
    in_noop_cooldown, matches_real_host_home, now_secs,
};
use super::{ExecEnv, sha256_prefix_hex};
use crate::process::run_with_timeout;

const GROK_REFRESH_SKEW_SECS: i64 = 180;
const GROK_REFRESH_TIMEOUT: Duration = Duration::from_secs(25);
/// Short backoff after transient network/timeout failures so scheduler quick
/// retries (15s -> 30s -> 60s) actually retry once connectivity recovers, while
/// `Stamp::ErrAuth` keeps the full 5-minute `FAILED_ATTEMPT_BACKOFF_SECS`.
pub(super) const GROK_NET_BACKOFF_SECS: i64 = 15;

/// Classifies the result of running the confined host-side `grok` zero-tools
/// 1-turn OIDC refresh ping.
///
/// - Exit 0 -> `Ok(())`
/// - Timeout / signal (`status_code == None`) -> `Err(InfraKind::Network)`
/// - Non-zero with explicit auth failure evidence (`401`/`403`/`token expired`/
///   `invalid_grant`/etc.) -> `Err(InfraKind::Auth)`
/// - Any other non-zero exit (5xx, DNS, rate-limit, empty stderr) -> `Err(InfraKind::Network)`
pub fn classify_grok_refresh_output(
    status_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(), InfraKind> {
    let Some(code) = status_code else {
        return Err(InfraKind::Network);
    };
    if code == 0 {
        return Ok(());
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&stderr[stderr.len().saturating_sub(2048)..]),
        String::from_utf8_lossy(&stdout[stdout.len().saturating_sub(2048)..]),
    );
    let (_limit, infra) =
        crate::executors::generic::classify_generic_failure(Some(code), false, &combined);
    match infra.map(|i| i.kind) {
        Some(InfraKind::Auth) => Err(InfraKind::Auth),
        _ => Err(InfraKind::Network),
    }
}

pub(super) fn auth_file_fingerprint(auth_path: &Path) -> Option<String> {
    let bytes = fs::read(auth_path).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Some(hex)
}

fn active_backoff(stamp: Option<Stamp>, now: i64) -> Option<InfraKind> {
    match stamp {
        Some(Stamp::ErrAuth(ts)) if now.saturating_sub(ts) < FAILED_ATTEMPT_BACKOFF_SECS => {
            Some(InfraKind::Auth)
        }
        Some(Stamp::ErrNet(ts) | Stamp::Err(ts))
            if now.saturating_sub(ts) < GROK_NET_BACKOFF_SECS =>
        {
            Some(InfraKind::Network)
        }
        _ => None,
    }
}

fn run_grok_refresh_ping(
    grok_bin: &str,
    env: &ExecEnv,
    home: &Path,
    task_cwd: &str,
    grok_config_dir: &Path,
) -> (Result<(), InfraKind>, (u64, u64)) {
    let Some(validated_bin) =
        super::seatbelt::validate_grok_host_bin(grok_bin, env, home, task_cwd)
    else {
        return (Err(InfraKind::Network), (0, 0));
    };
    let Some(tmp) = EmptyTempDir::new(env) else {
        return (Err(InfraKind::Network), (0, 0));
    };
    let Some(cmd) = super::seatbelt::build_grok_refresh_cmd(
        &validated_bin,
        env,
        home,
        task_cwd,
        tmp.path(),
        grok_config_dir,
    ) else {
        return (Err(InfraKind::Network), (0, 0));
    };
    let Ok(fin) = run_with_timeout(cmd, GROK_REFRESH_TIMEOUT, true) else {
        return (Err(InfraKind::Network), (0, 0));
    };
    let tokens = crate::executors::generic::extract_grok_stream_tokens(&fin.stdout);
    let res =
        classify_grok_refresh_output(fin.status.and_then(|s| s.code()), &fin.stdout, &fin.stderr);
    (res, tokens)
}

pub(super) fn preflight_grok_with<F>(
    grok_config_dir: &Path,
    env: &ExecEnv,
    now_fn: &dyn Fn() -> i64,
    mut run_refresh: F,
) -> Result<(), InfraFailure>
where
    F: FnMut() -> Result<(), InfraKind>,
{
    preflight_grok_with_usage(grok_config_dir, env, now_fn, || (run_refresh(), (0, 0)))
        .map(|_| ())
        .map_err(|(err, _)| err)
}

pub(super) fn preflight_grok_with_usage<F>(
    grok_config_dir: &Path,
    env: &ExecEnv,
    now_fn: &dyn Fn() -> i64,
    mut run_refresh: F,
) -> Result<(u64, u64), (InfraFailure, (u64, u64))>
where
    F: FnMut() -> (Result<(), InfraKind>, (u64, u64)),
{
    let auth_path = grok_config_dir.join("auth.json");
    let now = now_fn();
    if !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, GROK_REFRESH_SKEW_SECS)
    {
        return Ok((0, 0));
    }
    let lock_name = format!(
        "grok-{}.lock",
        sha256_prefix_hex(&grok_config_dir.to_string_lossy(), 8)
    );
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, &lock_name, REACTIVE_LOCK_TIMEOUT)
    else {
        return if crate::executors::generic::grok_auth_needs_refresh(&auth_path, now_fn(), 0) {
            Err((
                InfraFailure {
                    kind: InfraKind::Network,
                    raw: "grok OIDC refresh lock timed out while token expired".to_string(),
                },
                (0, 0),
            ))
        } else {
            Ok((0, 0))
        };
    };
    let now = now_fn();
    if !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, GROK_REFRESH_SKEW_SECS)
    {
        return Ok((0, 0));
    }
    let already_expired = crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0);
    let stamp = lock.read_stamp();
    if !already_expired && in_noop_cooldown(stamp, now) {
        return Ok((0, 0));
    }
    if let Some(kind) = active_backoff(stamp, now) {
        return if already_expired {
            Err((
                InfraFailure {
                    kind,
                    raw: "grok OIDC token expired (recent pre-flight refresh failed; in backoff)"
                        .to_string(),
                },
                (0, 0),
            ))
        } else {
            Ok((0, 0))
        };
    }
    let before_fp = auth_file_fingerprint(&auth_path);
    let (res, tokens) = run_refresh();
    let after_now = now_fn();
    let after_fp = auth_file_fingerprint(&auth_path);
    let refreshed = !matches!(res, Err(InfraKind::Auth))
        && (res.is_ok() || after_fp != before_fp)
        && !crate::executors::generic::grok_auth_needs_refresh(
            &auth_path,
            after_now,
            GROK_REFRESH_SKEW_SECS,
        );
    if refreshed {
        lock.write_stamp(Stamp::Ok(after_now));
        return Ok(tokens);
    }
    let expired_after =
        crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0);
    if res.is_ok() && !expired_after {
        // Record a short no-op cooldown so consecutive runs while still valid
        // do not repeat redundant LLM pings; bypassed immediately upon expiry.
        lock.write_stamp(Stamp::Noop(after_now));
        return Ok(tokens);
    }
    // A ping that exited cleanly yet left the token expired means the
    // refresh token itself no longer works: a login failure, not the network.
    let fail_kind = match res {
        Err(InfraKind::Auth) => InfraKind::Auth,
        Ok(()) if expired_after => InfraKind::Auth,
        _ => InfraKind::Network,
    };
    lock.write_stamp(match fail_kind {
        InfraKind::Auth => Stamp::ErrAuth(after_now),
        _ => Stamp::ErrNet(after_now),
    });
    if expired_after {
        let msg = match (&res, fail_kind) {
            (Ok(()), _) => {
                "grok OIDC token expired and host refresh ping succeeded without refreshing auth.json; \
                 the refresh token no longer works, run `grok login`"
            }
            (_, InfraKind::Auth) => {
                "grok OIDC token expired and pre-flight refresh returned auth failure; run `grok login`"
            }
            _ => {
                "grok OIDC token expired and pre-flight refresh hit transient network/timeout error"
            }
        };
        return Err((
            InfraFailure {
                kind: fail_kind,
                raw: msg.to_string(),
            },
            tokens,
        ));
    }
    Ok(tokens)
}

pub(super) fn preflight_grok_impl(
    grok_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    grok_config_dir: &Path,
) -> Result<(u64, u64), (InfraFailure, (u64, u64))> {
    let auth_path = grok_config_dir.join("auth.json");
    let now = now_secs();
    if !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, GROK_REFRESH_SKEW_SECS)
    {
        return Ok((0, 0));
    }
    let Some(home) = matches_real_host_home(env) else {
        return if crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0) {
            Err((
                InfraFailure {
                    kind: InfraKind::Network,
                    raw: "grok OIDC token expired and host home validation skipped refresh"
                        .to_string(),
                },
                (0, 0),
            ))
        } else {
            Ok((0, 0))
        };
    };
    preflight_grok_with_usage(grok_config_dir, env, &now_secs, || {
        run_grok_refresh_ping(grok_bin, env, &home, task_cwd, grok_config_dir)
    })
}

/// Reactive post-run Grok OIDC recovery when a sandboxed turn hits `token expired`
/// or `invalid or expired credentials`. Returns `true` ONLY when `auth.json`
/// actually changed relative to `pre_run_fp` (either via a peer or this refresh)
/// AND is no longer expired.
pub(super) fn refresh_grok_now_with<F>(
    grok_config_dir: &Path,
    env: &ExecEnv,
    pre_run_fp: Option<&str>,
    now_fn: &dyn Fn() -> i64,
    mut run_refresh: F,
) -> bool
where
    F: FnMut() -> Result<(), InfraKind>,
{
    refresh_grok_now_with_usage(grok_config_dir, env, pre_run_fp, now_fn, || {
        (run_refresh(), (0, 0))
    })
    .0
}

pub(super) fn refresh_grok_now_with_usage<F>(
    grok_config_dir: &Path,
    env: &ExecEnv,
    pre_run_fp: Option<&str>,
    now_fn: &dyn Fn() -> i64,
    mut run_refresh: F,
) -> (bool, (u64, u64))
where
    F: FnMut() -> (Result<(), InfraKind>, (u64, u64)),
{
    let Some(before_fp) = pre_run_fp else {
        return (false, (0, 0));
    };
    let auth_path = grok_config_dir.join("auth.json");
    let lock_name = format!(
        "grok-{}.lock",
        sha256_prefix_hex(&grok_config_dir.to_string_lossy(), 8)
    );
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, &lock_name, REACTIVE_LOCK_TIMEOUT)
    else {
        return (false, (0, 0));
    };
    let now = now_fn();
    let cur_fp = auth_file_fingerprint(&auth_path);
    if cur_fp.as_deref().is_some_and(|fp| fp != before_fp)
        && !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0)
    {
        return (true, (0, 0));
    }
    let stamp = lock.read_stamp();
    if active_backoff(stamp, now).is_some() {
        return (false, (0, 0));
    }
    let already_expired = crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0);
    if !already_expired && in_noop_cooldown(stamp, now) {
        return (false, (0, 0));
    }
    let (res, tokens) = run_refresh();
    let after_now = now_fn();
    let after_fp = auth_file_fingerprint(&auth_path);
    let recovered = !matches!(res, Err(InfraKind::Auth))
        && after_fp.as_deref().is_some_and(|fp| fp != before_fp)
        && !crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0);
    if recovered {
        lock.write_stamp(Stamp::Ok(after_now));
        return (true, tokens);
    }
    let expired_after =
        crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0);
    if res.is_ok() && !expired_after {
        // Record a short no-op cooldown instead of an error backoff stamp when
        // the refresh ping succeeded without mutating an already-valid auth file.
        lock.write_stamp(Stamp::Noop(after_now));
        return (false, tokens);
    }
    // As in the preflight (b155): a clean ping that leaves the token expired
    // means the refresh token no longer works, not that the network failed.
    let stamp = match res {
        Err(InfraKind::Auth) => Stamp::ErrAuth(after_now),
        Ok(()) if expired_after => Stamp::ErrAuth(after_now),
        _ => Stamp::ErrNet(after_now),
    };
    lock.write_stamp(stamp);
    (false, tokens)
}

pub(super) fn refresh_grok_now_impl(
    grok_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    grok_config_dir: &Path,
    pre_run_fp: Option<&str>,
) -> (bool, (u64, u64)) {
    let Some(home) = matches_real_host_home(env) else {
        return (false, (0, 0));
    };
    refresh_grok_now_with_usage(grok_config_dir, env, pre_run_fp, &now_secs, || {
        run_grok_refresh_ping(grok_bin, env, &home, task_cwd, grok_config_dir)
    })
}
