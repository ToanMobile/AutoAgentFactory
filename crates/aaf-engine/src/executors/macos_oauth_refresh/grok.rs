//! Host-side macOS Grok OIDC pre-flight & reactive refresh under minimal Seatbelt.

use std::fs;
use std::path::Path;
use std::time::Duration;

use aaf_domain::ports::{InfraFailure, InfraKind};
use sha2::{Digest, Sha256};

use super::host::{
    CrossProcessLock, EmptyTempDir, FAILED_ATTEMPT_BACKOFF_SECS, REACTIVE_LOCK_TIMEOUT, Stamp,
    matches_real_host_home, now_secs,
};
use super::{ExecEnv, sha256_prefix_hex};
use crate::process::run_with_timeout;

const GROK_REFRESH_SKEW_SECS: i64 = 900;
const GROK_REFRESH_TIMEOUT: Duration = Duration::from_secs(25);
/// Short backoff after transient network/timeout failures so scheduler quick
/// retries (15s -> 30s -> 60s) actually retry once connectivity recovers, while
/// `Stamp::ErrAuth` keeps the full 5-minute `FAILED_ATTEMPT_BACKOFF_SECS`.
pub(super) const GROK_NET_BACKOFF_SECS: i64 = 15;

/// Classifies the result of running host-side `grok models` for OIDC refresh.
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

fn run_grok_models_host(
    grok_bin: &str,
    env: &ExecEnv,
    home: &Path,
    task_cwd: &str,
    grok_config_dir: &Path,
) -> Result<(), InfraKind> {
    let Some(validated_bin) =
        super::seatbelt::validate_grok_host_bin(grok_bin, env, home, task_cwd)
    else {
        return Err(InfraKind::Network);
    };
    let Some(tmp) = EmptyTempDir::new(env) else {
        return Err(InfraKind::Network);
    };
    let Some(cmd) = super::seatbelt::build_grok_refresh_cmd(
        &validated_bin,
        env,
        home,
        task_cwd,
        tmp.path(),
        grok_config_dir,
    ) else {
        return Err(InfraKind::Network);
    };
    let Ok(fin) = run_with_timeout(cmd, GROK_REFRESH_TIMEOUT, true) else {
        return Err(InfraKind::Network);
    };
    classify_grok_refresh_output(fin.status.and_then(|s| s.code()), &fin.stdout, &fin.stderr)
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
    let auth_path = grok_config_dir.join("auth.json");
    let now = now_fn();
    if !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, GROK_REFRESH_SKEW_SECS)
    {
        return Ok(());
    }
    let lock_name = format!(
        "grok-{}.lock",
        sha256_prefix_hex(&grok_config_dir.to_string_lossy(), 8)
    );
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, &lock_name, REACTIVE_LOCK_TIMEOUT)
    else {
        return if crate::executors::generic::grok_auth_needs_refresh(&auth_path, now_fn(), 0) {
            Err(InfraFailure {
                kind: InfraKind::Network,
                raw: "grok OIDC refresh lock timed out while token expired".to_string(),
            })
        } else {
            Ok(())
        };
    };
    let now = now_fn();
    if !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, GROK_REFRESH_SKEW_SECS)
    {
        return Ok(());
    }
    let already_expired = crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0);
    if let Some(kind) = active_backoff(lock.read_stamp(), now) {
        return if already_expired {
            Err(InfraFailure {
                kind,
                raw: "grok OIDC token expired (recent pre-flight refresh failed; in backoff)"
                    .to_string(),
            })
        } else {
            Ok(())
        };
    }
    let before_fp = auth_file_fingerprint(&auth_path);
    let res = run_refresh();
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
        return Ok(());
    }
    let expired_after =
        crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0);
    if res.is_ok() && !expired_after {
        // Avoid poisoning future preflights when the refresh ping succeeded on a
        // near-expiry token whose own refresh threshold had not been crossed.
        return Ok(());
    }
    let fail_kind = match res {
        Err(InfraKind::Auth) => InfraKind::Auth,
        _ => InfraKind::Network,
    };
    lock.write_stamp(match fail_kind {
        InfraKind::Auth => Stamp::ErrAuth(after_now),
        _ => Stamp::ErrNet(after_now),
    });
    if expired_after {
        let msg = match (&res, fail_kind) {
            (Ok(()), _) => {
                "grok OIDC token expired and host refresh ping succeeded without refreshing auth.json"
            }
            (_, InfraKind::Auth) => {
                "grok OIDC token expired and pre-flight refresh returned auth failure; run `grok login`"
            }
            _ => {
                "grok OIDC token expired and pre-flight refresh hit transient network/timeout error"
            }
        };
        return Err(InfraFailure {
            kind: fail_kind,
            raw: msg.to_string(),
        });
    }
    Ok(())
}

pub(super) fn preflight_grok_impl(
    grok_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    grok_config_dir: &Path,
) -> Result<(), InfraFailure> {
    let auth_path = grok_config_dir.join("auth.json");
    let now = now_secs();
    if !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, GROK_REFRESH_SKEW_SECS)
    {
        return Ok(());
    }
    let Some(home) = matches_real_host_home(env) else {
        return if crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0) {
            Err(InfraFailure {
                kind: InfraKind::Network,
                raw: "grok OIDC token expired and host home validation skipped refresh".to_string(),
            })
        } else {
            Ok(())
        };
    };
    preflight_grok_with(grok_config_dir, env, &now_secs, || {
        run_grok_models_host(grok_bin, env, &home, task_cwd, grok_config_dir)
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
    let Some(before_fp) = pre_run_fp else {
        return false;
    };
    let auth_path = grok_config_dir.join("auth.json");
    let lock_name = format!(
        "grok-{}.lock",
        sha256_prefix_hex(&grok_config_dir.to_string_lossy(), 8)
    );
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, &lock_name, REACTIVE_LOCK_TIMEOUT)
    else {
        return false;
    };
    let now = now_fn();
    let cur_fp = auth_file_fingerprint(&auth_path);
    if cur_fp.as_deref().is_some_and(|fp| fp != before_fp)
        && !crate::executors::generic::grok_auth_needs_refresh(&auth_path, now, 0)
    {
        return true;
    }
    if active_backoff(lock.read_stamp(), now).is_some() {
        return false;
    }
    let res = run_refresh();
    let after_now = now_fn();
    let after_fp = auth_file_fingerprint(&auth_path);
    let recovered = !matches!(res, Err(InfraKind::Auth))
        && after_fp.as_deref().is_some_and(|fp| fp != before_fp)
        && !crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0);
    if recovered {
        lock.write_stamp(Stamp::Ok(after_now));
        return true;
    }
    let expired_after =
        crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0);
    if res.is_ok() && !expired_after {
        // Avoid writing a transient backoff stamp when `grok models` succeeded
        // without mutating an already-valid auth file.
        return false;
    }
    let stamp = match res {
        Err(InfraKind::Auth) => Stamp::ErrAuth(after_now),
        _ => Stamp::ErrNet(after_now),
    };
    lock.write_stamp(stamp);
    false
}

pub(super) fn refresh_grok_now_impl(
    grok_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    grok_config_dir: &Path,
    pre_run_fp: Option<&str>,
) -> bool {
    let Some(home) = matches_real_host_home(env) else {
        return false;
    };
    refresh_grok_now_with(grok_config_dir, env, pre_run_fp, &now_secs, || {
        run_grok_models_host(grok_bin, env, &home, task_cwd, grok_config_dir)
    })
}
