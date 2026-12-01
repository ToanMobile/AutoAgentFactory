//! macOS host-side OAuth refresh execution under minimal Seatbelt + file locks.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::seatbelt::{build_host_sandbox_cmd, lookup_env, validate_host_bin};
use super::{ExecEnv, claude_keychain_service, parse_claude_oauth_expiry_ms, sha256_prefix_hex};
use crate::process::run_with_timeout;
use aaf_domain::ports::{InfraFailure, InfraKind};

/// Refresh Claude OAuth proactively when the Keychain access token expires
/// within 4 minutes (safely inside Claude Code CLI's ~5m auto-refresh window).
const CLAUDE_REFRESH_LEAD_MS: i64 = 4 * 60 * 1000;

/// Process-local TTL for read-only Keychain expiry probes so the scheduler
/// loop does not spawn `/usr/bin/security` on every poll tick.
const EXPIRY_CACHE_TTL: Duration = Duration::from_secs(30);

type ExpiryCache = Mutex<HashMap<String, (Instant, Option<i64>)>>;
static CLAUDE_EXPIRY_CACHE: OnceLock<ExpiryCache> = OnceLock::new();

fn expiry_cache() -> &'static ExpiryCache {
    CLAUDE_EXPIRY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn update_expiry_cache(service: &str, value: Option<i64>) {
    let mut guard = match expiry_cache().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.insert(service.to_string(), (Instant::now(), value));
}

fn invalidate_expiry_cache(service: &str) {
    let mut guard = match expiry_cache().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.remove(service);
}

/// Minimum remaining lifetime required after a host refresh to treat it as valid.
const CLAUDE_REFRESH_MIN_VALID_MS: i64 = 60 * 1000;

/// Refresh Antigravity (`agy`) OAuth proactively at most once every 40 minutes
/// across processes (Google OAuth access tokens expire every 60 minutes).
const AGY_REFRESH_INTERVAL_SECS: i64 = 40 * 60;

/// Backoff after a failed preflight attempt so outages / revoked tokens never
/// stall every worker run.
const FAILED_ATTEMPT_BACKOFF_SECS: i64 = 5 * 60;

/// Shorter backoff on reactive refresh after a failed host attempt so N
/// concurrent workers never stampede on a revoked token or outage.
const REACTIVE_ERR_BACKOFF_SECS: i64 = 60;

/// Maximum wait time when acquiring the reactive cross-process refresh lock.
const REACTIVE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

const SECURITY_BIN: &str = "/usr/bin/security";
const SECURITY_TIMEOUT: Duration = Duration::from_secs(5);
const CLAUDE_REFRESH_TIMEOUT: Duration = Duration::from_secs(25);
const AGY_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct EmptyTempDir(PathBuf);

impl EmptyTempDir {
    fn new(env: &ExecEnv) -> Option<Self> {
        let base = host_state_dir(env, "oauth-refresh-tmp")?;
        for _ in 0..8 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let token = sha256_prefix_hex(&format!("{}:{seq}:{nanos}", std::process::id()), 12);
            let dir = base.join(format!("r-{token}"));
            match DirBuilder::new().recursive(false).mode(0o700).create(&dir) {
                Ok(()) => return Some(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for EmptyTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy)]
enum Stamp {
    Ok(i64),
    Err(i64),
    ErrAuth(i64),
    ErrNet(i64),
}

struct CrossProcessLock(File);

impl CrossProcessLock {
    fn open_file(env: &ExecEnv, name: &str) -> Option<File> {
        use std::os::unix::fs::MetadataExt as _;

        let dir = host_state_dir(env, "oauth-refresh")?;
        let dir_uid = fs::symlink_metadata(&dir).ok()?.uid();
        let path = dir.join(name);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.uid() != dir_uid {
            return None;
        }
        Some(file)
    }

    fn acquire_with_timeout(env: &ExecEnv, name: &str, timeout: Duration) -> Option<Self> {
        let file = Self::open_file(env, name)?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(Self(file)),
                Err(TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(TryLockError::Error(_)) => return None,
            }
        }
    }

    fn try_acquire(env: &ExecEnv, name: &str) -> Option<Self> {
        let file = Self::open_file(env, name)?;
        match file.try_lock() {
            Ok(()) => Some(Self(file)),
            Err(TryLockError::WouldBlock | TryLockError::Error(_)) => None,
        }
    }

    fn read_stamp(&mut self) -> Option<Stamp> {
        self.0.seek(SeekFrom::Start(0)).ok()?;
        let mut s = String::new();
        std::io::Read::by_ref(&mut self.0)
            .take(64)
            .read_to_string(&mut s)
            .ok()?;
        let trimmed = s.trim();
        if let Some(rest) = trimmed.strip_prefix("ok:") {
            rest.parse::<i64>().ok().map(Stamp::Ok)
        } else if let Some(rest) = trimmed.strip_prefix("err-auth:") {
            rest.parse::<i64>().ok().map(Stamp::ErrAuth)
        } else if let Some(rest) = trimmed.strip_prefix("err-net:") {
            rest.parse::<i64>().ok().map(Stamp::ErrNet)
        } else if let Some(rest) = trimmed.strip_prefix("err:") {
            rest.parse::<i64>().ok().map(Stamp::Err)
        } else {
            trimmed.parse::<i64>().ok().map(Stamp::Ok)
        }
    }

    fn write_stamp(&mut self, stamp: Stamp) {
        let line = match stamp {
            Stamp::Ok(ts) => format!("ok:{ts}"),
            Stamp::Err(ts) => format!("err:{ts}"),
            Stamp::ErrAuth(ts) => format!("err-auth:{ts}"),
            Stamp::ErrNet(ts) => format!("err-net:{ts}"),
        };
        if self.0.set_len(0).is_ok() && self.0.seek(SeekFrom::Start(0)).is_ok() {
            let _ = writeln!(self.0, "{line}");
            let _ = self.0.flush();
        }
    }
}

fn host_state_dir(env: &ExecEnv, subdir: &str) -> Option<PathBuf> {
    let root: PathBuf = env
        .data_dir
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .map(|d| Path::new(d).components().collect())?;
    if fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let dir = root.join(subdir);
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    aaf_fp::fs_private::create_dir(&dir).ok()?;
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    Some(dir)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn matches_real_host_home(env: &ExecEnv) -> Option<PathBuf> {
    let env_home = env.home.as_deref().filter(|h| !h.trim().is_empty())?;
    let proc_home = std::env::var_os("HOME")?;
    let c_env = fs::canonicalize(env_home).ok()?;
    let c_proc = fs::canonicalize(&proc_home).ok()?;
    (c_env == c_proc).then_some(c_env)
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        *b = 0;
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
    std::hint::black_box(bytes);
}

fn keychain_account_name(env: &ExecEnv) -> Option<String> {
    let user = lookup_env(env, "USER")?;
    if !user.is_empty()
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        Some(user)
    } else {
        Some("claude-code-user".to_string())
    }
}

fn read_claude_expiry_ms(env: &ExecEnv, service: &str) -> Option<(i64, bool)> {
    let query = |with_acct: Option<&str>| -> Option<(i64, bool)> {
        let mut cmd = Command::new(SECURITY_BIN);
        cmd.arg("find-generic-password");
        if let Some(acct) = with_acct {
            cmd.args(["-a", acct]);
        }
        cmd.args(["-s", service, "-w"]);
        let mut fin = run_with_timeout(cmd, SECURITY_TIMEOUT, true).ok()?;
        let ok = fin.status.is_some_and(|st| st.success());
        let parsed = if ok {
            std::str::from_utf8(&fin.stdout)
                .ok()
                .and_then(parse_claude_oauth_expiry_ms)
        } else {
            None
        };
        zeroize_bytes(&mut fin.stdout);
        zeroize_bytes(&mut fin.stderr);
        parsed
    };
    if let Some(acct) = keychain_account_name(env)
        && let Some(hit) = query(Some(&acct))
    {
        return Some(hit);
    }
    query(None)
}

/// Reads ONLY the metadata modification timestamp (`mdat`) of the Antigravity
/// Keychain item (`svce="gemini"`, `acct="antigravity"`) without `-w` (no secret
/// bytes are ever read).
fn read_agy_keychain_mdat() -> Option<String> {
    let mut cmd = Command::new(SECURITY_BIN);
    cmd.args(["find-generic-password", "-s", "gemini", "-a", "antigravity"]);
    let fin = run_with_timeout(cmd, SECURITY_TIMEOUT, true).ok()?;
    if !fin.status.is_some_and(|st| st.success()) {
        return None;
    }
    let text = String::from_utf8_lossy(&fin.stdout);
    text.lines()
        .find(|line| line.contains("\"mdat\""))
        .map(|line| line.trim().to_string())
}

fn run_claude_host_ping(
    claude_bin: &str,
    env: &ExecEnv,
    home: &Path,
    task_cwd: &str,
    config_dir: Option<&str>,
) -> bool {
    if !validate_host_bin(claude_bin, env, home, task_cwd, config_dir) {
        return false;
    }
    let Some(tmp) = EmptyTempDir::new(env) else {
        return false;
    };
    let cfg_path = config_dir
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let Some(mut cmd) = build_host_sandbox_cmd(
        claude_bin,
        &[
            "-p",
            "--model",
            "haiku",
            "--max-turns",
            "1",
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--settings",
            r#"{"disableAllHooks":true}"#,
            "--disable-slash-commands",
            "--permission-mode",
            "plan",
            "--no-session-persistence",
            "Reply OK",
        ],
        env,
        home,
        task_cwd,
        tmp.path(),
        Some(&cfg_path),
    ) else {
        return false;
    };
    cmd.env("CLAUDE_CODE_SAFE_MODE", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
    if let Some(dir) = config_dir.filter(|s| !s.trim().is_empty()) {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    run_with_timeout(cmd, CLAUDE_REFRESH_TIMEOUT, false)
        .ok()
        .is_some_and(|fin| fin.status.is_some_and(|st| st.success()))
}

pub(super) fn read_claude_oauth_expiry_for_dir(config_dir: Option<&str>) -> Option<i64> {
    let env = ExecEnv::from_process();
    let home = matches_real_host_home(&env)?;
    if config_dir.is_none() && !home.join(".claude").is_dir() {
        return None;
    }
    let service = claude_keychain_service(config_dir);
    {
        let guard = match expiry_cache().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(&(at, cached)) = guard.get(&service)
            && at.elapsed() < EXPIRY_CACHE_TTL
        {
            return cached;
        }
    }
    let fresh =
        read_claude_expiry_ms(&env, &service).and_then(|(exp, has_ref)| has_ref.then_some(exp));
    update_expiry_cache(&service, fresh);
    fresh
}

pub(super) fn preflight_claude_impl(
    claude_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    config_dir: Option<&str>,
) -> Option<i64> {
    let home = matches_real_host_home(env)?;
    if config_dir.is_none() && !home.join(".claude").is_dir() {
        return None;
    }
    let service = claude_keychain_service(config_dir);
    let (expires_at, has_refresh) = read_claude_expiry_ms(env, &service)?;
    update_expiry_cache(&service, has_refresh.then_some(expires_at));
    if !has_refresh || expires_at > now_ms().saturating_add(CLAUDE_REFRESH_LEAD_MS) {
        return Some(expires_at);
    }
    let lock_name = format!("claude-{}.lock", sha256_prefix_hex(&service, 8));
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, &lock_name, REACTIVE_LOCK_TIMEOUT)
    else {
        return Some(expires_at);
    };
    if let Some(Stamp::Err(ts)) = lock.read_stamp()
        && now_secs().saturating_sub(ts) < FAILED_ATTEMPT_BACKOFF_SECS
    {
        return Some(expires_at);
    }
    let before_pair = read_claude_expiry_ms(env, &service);
    let before = before_pair.map(|(e, _)| e);
    if before.is_some_and(|e| e > now_ms().saturating_add(CLAUDE_REFRESH_LEAD_MS)) {
        update_expiry_cache(&service, before_pair.and_then(|(e, r)| r.then_some(e)));
        return before;
    }
    let ping_ok = run_claude_host_ping(claude_bin, env, &home, task_cwd, config_dir);
    invalidate_expiry_cache(&service);
    let after_pair = read_claude_expiry_ms(env, &service);
    let after = after_pair.map(|(e, _)| e);
    update_expiry_cache(&service, after_pair.and_then(|(e, r)| r.then_some(e)));
    let now = now_ms();
    let still_valid = after.is_some_and(|e| e > now.saturating_add(CLAUDE_REFRESH_MIN_VALID_MS));
    let refreshed = still_valid && before.is_none_or(|b| after.is_some_and(|e| e > b));
    if refreshed {
        lock.write_stamp(Stamp::Ok(now_secs()));
    } else if !(ping_ok && still_valid) {
        // Avoid poisoning preflight with a 5m Err backoff when Claude CLI exited 0
        // on a still-valid token whose own refresh threshold had not been crossed yet.
        lock.write_stamp(Stamp::Err(now_secs()));
    }
    after
}

pub(super) fn refresh_claude_now_impl(
    claude_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    config_dir: Option<&str>,
    pre_run_expiry_ms: Option<i64>,
) -> bool {
    let Some(home) = matches_real_host_home(env) else {
        return false;
    };
    let service = claude_keychain_service(config_dir);
    let lock_name = format!("claude-{}.lock", sha256_prefix_hex(&service, 8));
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, &lock_name, REACTIVE_LOCK_TIMEOUT)
    else {
        return false;
    };
    let current = read_claude_expiry_ms(env, &service);
    let lead_cut = now_ms().saturating_add(CLAUDE_REFRESH_LEAD_MS);
    if let Some((exp, _)) = current
        && exp > lead_cut
    {
        update_expiry_cache(&service, Some(exp));
        // Only treat as recovered if a peer strictly advanced expiry since pre-run.
        return pre_run_expiry_ms.is_some_and(|before| exp > before);
    }
    if let Some(Stamp::Err(ts)) = lock.read_stamp()
        && now_secs().saturating_sub(ts) < REACTIVE_ERR_BACKOFF_SECS
    {
        return false;
    }
    let baseline = pre_run_expiry_ms.or_else(|| current.map(|(e, _)| e));
    // Re-read Keychain regardless of ping exit code: Claude may have saved the
    // refreshed token before a subsequent inference call failed.
    let _ = run_claude_host_ping(claude_bin, env, &home, task_cwd, config_dir);
    invalidate_expiry_cache(&service);
    let after = read_claude_expiry_ms(env, &service);
    update_expiry_cache(&service, after.and_then(|(e, r)| r.then_some(e)));
    let min_valid = now_ms().saturating_add(CLAUDE_REFRESH_MIN_VALID_MS);
    let refreshed = after.is_some_and(|(after_ms, _)| {
        after_ms > min_valid && baseline.map_or(current.is_none(), |b| after_ms > b)
    });
    lock.write_stamp(if refreshed {
        Stamp::Ok(now_secs())
    } else {
        Stamp::Err(now_secs())
    });
    refreshed
}

fn is_real_agy_keychain_env(env: &ExecEnv) -> Option<(PathBuf, String)> {
    let home = matches_real_host_home(env)?;
    if !home
        .join(".gemini/antigravity-cli/installation_id")
        .is_file()
    {
        return None;
    }
    let mdat = read_agy_keychain_mdat()?;
    Some((home, mdat))
}

fn run_agy_models_host(agy_bin: &str, env: &ExecEnv, home: &Path, task_cwd: &str) -> bool {
    if !validate_host_bin(agy_bin, env, home, task_cwd, None) {
        return false;
    }
    let Some(tmp) = EmptyTempDir::new(env) else {
        return false;
    };
    let Some(mut cmd) =
        build_host_sandbox_cmd(agy_bin, &["models"], env, home, task_cwd, tmp.path(), None)
    else {
        return false;
    };
    cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
    run_with_timeout(cmd, AGY_REFRESH_TIMEOUT, false)
        .ok()
        .is_some_and(|fin| fin.status.is_some_and(|st| st.success()))
}

pub(super) fn preflight_agy_impl(agy_bin: &str, env: &ExecEnv, task_cwd: &str) -> Option<String> {
    let (home, mdat) = is_real_agy_keychain_env(env)?;
    let Some(mut lock) = CrossProcessLock::try_acquire(env, "agy.lock") else {
        return Some(mdat);
    };
    let now = now_secs();
    match lock.read_stamp() {
        Some(Stamp::Ok(ts)) if now.saturating_sub(ts) < AGY_REFRESH_INTERVAL_SECS => {
            return Some(mdat);
        }
        Some(Stamp::Err(ts)) if now.saturating_sub(ts) < FAILED_ATTEMPT_BACKOFF_SECS => {
            return Some(mdat);
        }
        _ => {}
    }
    if run_agy_models_host(agy_bin, env, &home, task_cwd) {
        lock.write_stamp(Stamp::Ok(now_secs()));
    } else {
        lock.write_stamp(Stamp::Err(now_secs()));
    }
    read_agy_keychain_mdat().or(Some(mdat))
}

pub(super) fn refresh_agy_now_impl(
    agy_bin: &str,
    env: &ExecEnv,
    task_cwd: &str,
    pre_run_mdat: Option<&str>,
) -> bool {
    let Some(mut lock) =
        CrossProcessLock::acquire_with_timeout(env, "agy.lock", REACTIVE_LOCK_TIMEOUT)
    else {
        return false;
    };
    let Some((home, before_mdat)) = is_real_agy_keychain_env(env) else {
        return false;
    };
    if pre_run_mdat.is_some_and(|pre| pre != before_mdat) {
        return true;
    }
    if let Some(Stamp::Err(ts)) = lock.read_stamp()
        && now_secs().saturating_sub(ts) < REACTIVE_ERR_BACKOFF_SECS
    {
        return false;
    }
    let ok = run_agy_models_host(agy_bin, env, &home, task_cwd);
    let after_mdat = read_agy_keychain_mdat();
    let changed = ok && after_mdat.as_deref().is_some_and(|a| a != before_mdat);
    lock.write_stamp(if changed {
        Stamp::Ok(now_secs())
    } else {
        Stamp::Err(now_secs())
    });
    changed
}

const GROK_REFRESH_SKEW_SECS: i64 = 900;
const GROK_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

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
    let Some(status) = fin.status else {
        return Err(InfraKind::Network);
    };
    if status.success() {
        return Ok(());
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&fin.stderr[fin.stderr.len().saturating_sub(2048)..]),
        String::from_utf8_lossy(&fin.stdout[fin.stdout.len().saturating_sub(2048)..]),
    );
    let (_limit, infra) =
        crate::executors::generic::classify_generic_failure(status.code(), false, &combined);
    match infra.map(|i| i.kind) {
        Some(InfraKind::Auth) => Err(InfraKind::Auth),
        _ => Err(InfraKind::Network),
    }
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
    if let Some((ts, kind)) = match lock.read_stamp() {
        Some(Stamp::ErrAuth(ts)) => Some((ts, InfraKind::Auth)),
        Some(Stamp::ErrNet(ts) | Stamp::Err(ts)) => Some((ts, InfraKind::Network)),
        _ => None,
    } && now.saturating_sub(ts) < FAILED_ATTEMPT_BACKOFF_SECS
    {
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
    let res = run_refresh();
    let after_now = now_fn();
    let refreshed = res.is_ok()
        && !crate::executors::generic::grok_auth_needs_refresh(
            &auth_path,
            after_now,
            GROK_REFRESH_SKEW_SECS,
        );
    if refreshed {
        lock.write_stamp(Stamp::Ok(after_now));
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
    if crate::executors::generic::grok_auth_needs_refresh(&auth_path, after_now, 0) {
        let msg = match fail_kind {
            InfraKind::Auth => {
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
