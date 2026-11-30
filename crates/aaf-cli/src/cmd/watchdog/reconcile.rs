//! Zero-LLM watchdog reconciliation pass and safe unit-testable hooks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::io::{Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use aaf_domain::ports::{Clock, RunStore};
use aaf_domain::run::{RunRecord, RunStatus};
use aaf_engine::db::{Db, DbError, private};
use aaf_engine::executors::reaper::{RunMarks, reap_in, validate_run_id};
use aaf_engine::gc::reap_stale_runs_all_with;
use aaf_engine::throttle::slots::reap_dead_system_slots;
use aaf_engine::web_ui::DEFAULT_PORT;
use serde_json::{Value, json};

use super::service::{kickstart_ui_service, ui_service_installed};
use super::state::{
    MAX_WATCHDOG_KILLS_PER_TASK, WatchdogState, WorkerSuspect, load_state, save_state, state_path,
};
use crate::cmd::board::store::DB_FILE;
use crate::cmd::ui::service::log_path as ui_log_path;
use crate::cmd::ui::studio_ops::probes::{detect_worker_issues, inspect_slots_and_orphans};
use crate::ctx::{Ctx, SystemClock};
use crate::output::{CmdError, CmdOutput, CmdResult};

const HEAVY_SLOT_CEILING: usize = 16;
const STALE_RUN_MIN_AGE_SECS: i64 = 120;
const WAL_BLOAT_BYTES: u64 = 64 * 1024 * 1024;
const STREAM_TAIL_HASH_BYTES: u64 = 16_384;
const UI_LOG_MAX_SCAN_BYTES: u64 = 65_536;
const UI_PROBE_COUNT: usize = 3;
const UI_PROBE_GAP: Duration = Duration::from_secs(3);
const UI_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

struct LockGuard(#[allow(dead_code)] File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) struct ReconcileEnv<'a> {
    pub now: i64,
    pub dry_run: bool,
    pub ui_installed: &'a dyn Fn(&Path) -> bool,
    pub probe_ui: &'a dyn Fn() -> bool,
    pub probe_gap: Duration,
    pub any_run_active: &'a dyn Fn(&Path) -> bool,
    pub kickstart_ui: &'a dyn Fn(&Path) -> Result<bool, String>,
    pub kill_worker: &'a dyn Fn(&Path, &str) -> Result<(), String>,
    pub notify_fn: &'a dyn Fn(&Ctx, &str) -> Result<bool, String>,
}

fn try_acquire_watchdog_lock(
    data_dir: &Path,
    dry_run: bool,
) -> Result<Option<LockGuard>, CmdError> {
    let lock_path = data_dir.join("locks").join("watchdog.lock");
    if dry_run {
        if !lock_path.exists() {
            return Ok(Some(LockGuard(
                File::open("/dev/null").map_err(|e| CmdError::new(e.to_string()))?,
            )));
        }
        let f = File::open(&lock_path).map_err(|e| CmdError::new(format!("watchdog.lock: {e}")))?;
        return match f.try_lock_shared() {
            Ok(()) => Ok(Some(LockGuard(f))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(CmdError::new(format!("watchdog.lock: {e}"))),
        };
    }
    let locks_dir = data_dir.join("locks");
    private::create_dir(&locks_dir).map_err(|e| CmdError::new(format!("locks dir: {e}")))?;
    let f =
        private::open_file(&lock_path).map_err(|e| CmdError::new(format!("watchdog.lock: {e}")))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(LockGuard(f))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(CmdError::new(format!("watchdog.lock: {e}"))),
    }
}

fn probe_ui_http() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, UI_PROBE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(UI_PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(UI_PROBE_TIMEOUT));
    let req = b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if std::io::Write::write_all(&mut stream, req).is_err() {
        return false;
    }
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    let first_line = head.lines().next().unwrap_or("");
    first_line.starts_with("HTTP/1.1 200")
        || first_line.starts_with("HTTP/1.0 200")
        || first_line.starts_with("HTTP/1.1 503")
        || first_line.starts_with("HTTP/1.0 503")
}

pub(super) fn any_repo_run_active(data_dir: &Path) -> bool {
    let locks_dir = data_dir.join("locks");
    if let Ok(entries) = fs::read_dir(&locks_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !name.ends_with(".run.lock") {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_file()
                && let Ok(f) = File::open(&path)
                && matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock))
            {
                return true;
            }
        }
    }
    has_live_aaf_run_process()
}

fn has_live_aaf_run_process() -> bool {
    let Ok(out) = Command::new("/bin/ps").args(["-xo", "pid=,args="]).output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let self_pid = std::process::id();
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().any(|line| is_aaf_run_ps_line(line, self_pid))
}

pub(super) fn is_aaf_run_ps_line(line: &str, self_pid: u32) -> bool {
    let trimmed = line.trim_start();
    let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
        return false;
    };
    let Ok(pid) = pid_str.parse::<u32>() else {
        return false;
    };
    if pid == self_pid {
        return false;
    }
    let mut parts = rest.split_whitespace();
    let Some(bin) = parts.next() else {
        return false;
    };
    let base = Path::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base != "aaf" {
        return false;
    }
    parts.find(|arg| !arg.starts_with('-')) == Some("run")
}

fn kill_worker_via_reaper(data_dir: &Path, run_id: &str) -> Result<(), String> {
    validate_run_id(run_id).map_err(|e| e.to_string())?;
    let marks_dir = data_dir.join("marks");
    let marks = RunMarks::at(&marks_dir, run_id)
        .ok()
        .filter(|m| Path::new(&m.mark).is_file() && Path::new(&m.control).is_file());
    reap_in(run_id, marks.as_ref())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn stream_fingerprint(data_dir: &Path, run_id: &str) -> (u64, String) {
    if validate_run_id(run_id).is_err() {
        return (0, String::new());
    }
    let path = data_dir.join("streams").join(format!("{run_id}.jsonl"));
    let Ok(mut file) = File::open(&path) else {
        return (0, String::new());
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (0, String::new());
    };
    let start = len.saturating_sub(STREAM_TAIL_HASH_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (len, String::new());
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return (len, String::new());
    }
    (len, aaf_fp::sha256_hex(&buf))
}

pub(super) fn collect_worker_suspects(probe: &Value) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    if let Some(arr) = probe["stalled_workers"].as_array() {
        for item in arr {
            let sev = item["severity"].as_str().unwrap_or("");
            let waiting = item["waiting_on_slot"].as_bool().unwrap_or(false);
            if sev == "high"
                && !waiting
                && let (Some(rid), Some(tid)) = (item["run_id"].as_str(), item["task_id"].as_str())
            {
                out.insert(
                    rid.to_string(),
                    (tid.to_string(), "stalled_high".to_string()),
                );
            }
        }
    }
    if let Some(arr) = probe["looping_workers"].as_array() {
        for item in arr {
            if let (Some(rid), Some(tid)) = (item["run_id"].as_str(), item["task_id"].as_str()) {
                out.insert(rid.to_string(), (tid.to_string(), "looping".to_string()));
            }
        }
    }
    out
}

pub(super) fn scan_ui_log_panics(log_path: &Path, state: &mut WatchdogState) -> usize {
    let Ok(meta) = fs::symlink_metadata(log_path) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return 0;
    }
    let len = meta.len();
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        Some(meta.ino())
    };
    #[cfg(not(unix))]
    let inode: Option<u64> = None;

    if !state.ui_log_initialized {
        state.ui_log_initialized = true;
        state.ui_log_inode = inode;
        state.ui_log_offset = len;
        state.ui_log_partial.clear();
        return 0;
    }
    if state.ui_log_inode != inode || len < state.ui_log_offset {
        state.ui_log_inode = inode;
        state.ui_log_offset = 0;
        state.ui_log_partial.clear();
    }
    if len == state.ui_log_offset {
        return 0;
    }
    if len.saturating_sub(state.ui_log_offset) > UI_LOG_MAX_SCAN_BYTES {
        state.ui_log_offset = len.saturating_sub(UI_LOG_MAX_SCAN_BYTES);
        state.ui_log_partial.clear();
    }
    let Ok(mut file) = File::open(log_path) else {
        return 0;
    };
    if file.seek(SeekFrom::Start(state.ui_log_offset)).is_err() {
        return 0;
    }
    let mut bytes = Vec::new();
    if file
        .take(UI_LOG_MAX_SCAN_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return 0;
    }
    state.ui_log_offset = state.ui_log_offset.saturating_add(bytes.len() as u64);

    let chunk = String::from_utf8_lossy(&bytes);
    let mut combined = String::with_capacity(state.ui_log_partial.len() + chunk.len());
    combined.push_str(&state.ui_log_partial);
    combined.push_str(&chunk);
    state.ui_log_partial.clear();

    let mut panics = 0usize;
    let ends_nl = combined.ends_with('\n');
    let mut parts: Vec<&str> = combined.split('\n').collect();
    if !ends_nl && let Some(last) = parts.pop() {
        state.ui_log_partial = last.chars().take(1024).collect();
    }
    for raw_line in parts {
        let line = raw_line.trim_end_matches('\r');
        let is_panic = (line.starts_with("thread '") && line.contains("panicked at"))
            || line.starts_with("FATAL");
        if is_panic {
            panics += 1;
        }
    }
    panics
}

pub(super) fn run_once(ctx: &Ctx, dry_run: bool) -> CmdResult {
    let env = ReconcileEnv {
        now: SystemClock.now(),
        dry_run,
        ui_installed: &ui_service_installed,
        probe_ui: &probe_ui_http,
        probe_gap: UI_PROBE_GAP,
        any_run_active: &any_repo_run_active,
        kickstart_ui: &kickstart_ui_service,
        kill_worker: &kill_worker_via_reaper,
        notify_fn: &crate::cmd::notify::send_watchdog_alert,
    };
    run_once_with(ctx, &env)
}

pub(super) fn run_once_with(ctx: &Ctx, env: &ReconcileEnv<'_>) -> CmdResult {
    let Some(_lock) = try_acquire_watchdog_lock(&ctx.data_dir, env.dry_run)? else {
        return Ok(CmdOutput::ok(
            "skipped_busy",
            "watchdog pass skipped: another watchdog instance holds watchdog.lock",
        ));
    };

    let db_path = ctx.data_dir.join(DB_FILE);
    let ro_db = if db_path.is_file() {
        match Db::open_read_only(&db_path) {
            Ok(db) => Some(db),
            Err(DbError::UnsupportedSchema { found, supported }) => {
                return Ok(CmdOutput::ok(
                    "skipped_unsupported_schema",
                    format!(
                        "watchdog skipped: database schema v{found} is newer than v{supported}"
                    ),
                ));
            }
            Err(e) => return Err(CmdError::new(format!("database: {e}"))),
        }
    } else {
        None
    };

    let st_path = state_path(&ctx.data_dir);
    let (mut state, mut warnings) = {
        let (st, w) = load_state(&st_path);
        (st, w.into_iter().collect::<Vec<_>>())
    };
    let mut actions = Vec::new();
    let mut issues = BTreeSet::new();
    let mut ui_healthy: Option<bool> = None;

    // 1. Web UI health check & idle-only kickstart
    if (env.ui_installed)(&ctx.home) {
        let mut ok = false;
        for attempt in 0..UI_PROBE_COUNT {
            if (env.probe_ui)() {
                ok = true;
                break;
            }
            if attempt + 1 < UI_PROBE_COUNT && !env.probe_gap.is_zero() {
                std::thread::sleep(env.probe_gap);
            }
        }
        ui_healthy = Some(ok);
        if !ok {
            if (env.any_run_active)(&ctx.data_dir) {
                issues.insert("ui_unreachable_busy".to_string());
            } else {
                issues.insert("ui_unreachable".to_string());
                if state.can_kickstart_ui(env.now) {
                    if env.dry_run {
                        actions.push("would_kickstart_ui".to_string());
                    } else {
                        match (env.kickstart_ui)(&ctx.home) {
                            Ok(true) => {
                                state.last_ui_kickstart_at = Some(env.now);
                                actions.push("kickstart_ui".to_string());
                            }
                            Ok(false) => {}
                            Err(e) => warnings.push(format!("kickstart_ui: {e}")),
                        }
                    }
                }
            }
        }
    }

    // 2. Looping / Stalled-HIGH workers (2 consecutive unchanged ticks, cap 2 per task)
    let mut killed_this_tick = HashSet::new();
    if let Some(db) = ro_db.as_ref() {
        let running = db
            .running_runs(None)
            .map_err(|e| CmdError::new(format!("running_runs: {e}")))?;
        let mut by_task: HashMap<String, Vec<RunRecord>> = HashMap::new();
        for r in running {
            by_task.entry(r.task_id.clone()).or_default().push(r);
        }
        const MIN_STALL_SUSPECT_CONFIRM_SECS: i64 = 300;
        let probe = detect_worker_issues(Some(&ctx.data_dir), &by_task, env.now);
        let probe_json = json!({
            "stalled_workers": probe.stalled_workers,
            "looping_workers": probe.looping_workers,
        });
        let loop_repeats_by_run: BTreeMap<String, u64> = probe
            .looping_workers
            .iter()
            .filter_map(|item| {
                Some((
                    item.get("run_id")?.as_str()?.to_string(),
                    item.get("repeat_count")?.as_u64()?,
                ))
            })
            .collect();
        let suspects = collect_worker_suspects(&probe_json);
        let mut next_suspects = BTreeMap::new();

        for (run_id, (task_id, reason)) in suspects {
            let (stream_len, tail_hash) = stream_fingerprint(&ctx.data_dir, &run_id);
            let loop_repeats = loop_repeats_by_run.get(&run_id).copied().unwrap_or(0);
            let confirmed = state.pending_worker_suspects.get(&run_id).is_some_and(|p| {
                if p.task_id != task_id {
                    return false;
                }
                if reason == "looping" {
                    (p.stream_len == stream_len && p.tail_hash == tail_hash)
                        || (p.reason == "looping" && loop_repeats > p.loop_repeats)
                } else {
                    p.stream_len == stream_len
                        && p.tail_hash == tail_hash
                        && env.now.saturating_sub(p.first_seen_at) >= MIN_STALL_SUSPECT_CONFIRM_SECS
                }
            });
            if !confirmed {
                next_suspects.insert(
                    run_id,
                    WorkerSuspect {
                        task_id,
                        stream_len,
                        tail_hash,
                        reason,
                        first_seen_at: env.now,
                        loop_repeats,
                    },
                );
                continue;
            }
            let still_running = db
                .runs_for_task(&task_id)
                .ok()
                .and_then(|rs| rs.into_iter().find(|r| r.id == run_id))
                .is_some_and(|r| r.status == RunStatus::Running);
            if !still_running {
                continue;
            }
            let kills = state.task_kill_counts.get(&task_id).copied().unwrap_or(0);
            if kills >= MAX_WATCHDOG_KILLS_PER_TASK {
                issues.insert("worker_kill_cap_reached".to_string());
                continue;
            }
            killed_this_tick.insert(run_id.clone());
            if env.dry_run {
                actions.push(format!("would_kill_worker:{task_id}:{run_id}:{reason}"));
            } else {
                match (env.kill_worker)(&ctx.data_dir, &run_id) {
                    Ok(()) => {
                        state.task_kill_counts.insert(task_id.clone(), kills + 1);
                        actions.push(format!("kill_worker:{task_id}:{run_id}:{reason}"));
                    }
                    Err(e) => warnings.push(format!("kill_worker {run_id}: {e}")),
                }
            }
        }
        if !env.dry_run {
            state.pending_worker_suspects = next_suspects;
        }
    }

    // 3. Dead orphan heavy slots & stale runs on idle repos (excluding killed_this_tick)
    let slot_probe = inspect_slots_and_orphans(Some(&ctx.data_dir));
    if !slot_probe.dead_orphan_slots.is_empty() {
        if env.dry_run {
            actions.push(format!(
                "would_reap_dead_slots:{}",
                slot_probe.dead_orphan_slots.len()
            ));
        } else {
            let reaped = reap_dead_system_slots(&ctx.data_dir, HEAVY_SLOT_CEILING);
            if reaped > 0 {
                actions.push(format!("reap_dead_slots:{reaped}"));
            }
        }
    }
    if slot_probe.draining
        && slot_probe.active_slots == 0
        && slot_probe.waiters > 0
        && slot_probe.oldest_wait_secs >= 30
    {
        issues.insert("heavy_slot_drain_deadlock".to_string());
    }
    let now_sys = UNIX_EPOCH + Duration::from_secs(u64::try_from(env.now.max(0)).unwrap_or(0));
    if let Ok(stale) = reap_stale_runs_all_with(
        &ctx.data_dir,
        env.dry_run,
        &killed_this_tick,
        STALE_RUN_MIN_AGE_SECS,
        now_sys,
        &|run_id| (env.kill_worker)(&ctx.data_dir, run_id),
    ) {
        if !stale.reaped_runs.is_empty() || !stale.recovered_tasks.is_empty() {
            let tag = if env.dry_run {
                "would_reap_stale"
            } else {
                "reap_stale"
            };
            actions.push(format!(
                "{tag}:runs={},tasks={}",
                stale.reaped_runs.len(),
                stale.recovered_tasks.len()
            ));
        }
        warnings.extend(stale.warnings);
    }

    // 4. SQLite WAL bloat (> 64 MiB)
    let wal_path = ctx.data_dir.join(format!("{DB_FILE}-wal"));
    let wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    if wal_bytes > WAL_BLOAT_BYTES {
        if env.dry_run || ro_db.is_none() {
            actions.push(format!("would_wal_checkpoint:{wal_bytes}"));
            issues.insert("sqlite_wal_bloat".to_string());
        } else {
            let busy_runs = (env.any_run_active)(&ctx.data_dir);
            drop(ro_db);
            match Db::open(&db_path)
                .map_err(|e| e.to_string())
                .and_then(|db| {
                    if busy_runs {
                        db.wal_checkpoint_passive().map_err(|e| e.to_string())
                    } else {
                        db.wal_checkpoint_truncate().map_err(|e| e.to_string())
                    }
                }) {
                Ok((busy, _, _)) => {
                    let after = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
                    actions.push(format!("wal_checkpoint:{wal_bytes}->{after}"));
                    if busy != 0 || after > WAL_BLOAT_BYTES {
                        issues.insert("sqlite_wal_bloat".to_string());
                    }
                }
                Err(e) => {
                    warnings.push(format!("wal_checkpoint: {e}"));
                    issues.insert("sqlite_wal_bloat".to_string());
                }
            }
        }
    }

    // 5. UI log panic/FATAL scan + persistent escalation notifications (no raw log lines!)
    let mut state_for_eval = if env.dry_run { state.clone() } else { state };
    let panics = scan_ui_log_panics(&ui_log_path(&ctx.home), &mut state_for_eval);
    if panics > 0 {
        issues.insert("ui_log_panic".to_string());
    }
    let issue_list: Vec<String> = issues.into_iter().collect();
    state_for_eval.update_issue_counts(&issue_list);

    let mut notify_keys = Vec::new();
    for key in &issue_list {
        let immediate = key == "ui_log_panic";
        if state_for_eval.should_notify(key, immediate, env.now) {
            let count = state_for_eval
                .consecutive_counts
                .get(key)
                .copied()
                .unwrap_or(1);
            notify_keys.push((key.clone(), count));
        }
    }
    let mut notified = false;
    if !notify_keys.is_empty() && !env.dry_run {
        let summary_parts: Vec<String> = notify_keys
            .iter()
            .map(|(k, c)| format!("{k}(x{c})"))
            .collect();
        let msg = format!(
            "aaf watchdog alert: issues=[{}]. Inspect /health or run /aaf_heath once.",
            summary_parts.join(", ")
        );
        match (env.notify_fn)(ctx, &msg) {
            Ok(true) => {
                notified = true;
                for (k, _) in &notify_keys {
                    state_for_eval.mark_notified(k, env.now);
                }
            }
            Ok(false) => {}
            Err(e) => warnings.push(format!("notify: {e}")),
        }
    }

    if !env.dry_run {
        state_for_eval.last_run_at = Some(env.now);
        save_state(&st_path, &state_for_eval)
            .map_err(|e| CmdError::new(format!("save watchdog state: {e}")))?;
    }

    let summary = format!(
        "watchdog: dry_run={}, actions={}, issues={}, notified={notified}",
        env.dry_run,
        actions.len(),
        issue_list.len()
    );
    Ok(CmdOutput::ok("ok", summary)
        .field("dry_run", json!(env.dry_run))
        .field("ui_healthy", json!(ui_healthy))
        .field("wal_bytes", json!(wal_bytes))
        .field("actions_taken", json!(actions))
        .field("issues_detected", json!(issue_list))
        .field("notified", json!(notified))
        .field("warnings", json!(warnings)))
}
