//! Persistent state, cooldown tracking, 2-tick worker suspect cache,
//! task kill caps, and inode-aware `aaf-ui.log` cursor for `aaf watchdog`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

pub(super) const STATE_FILE: &str = "watchdog-state.json";
pub(super) const NOTIFY_COOLDOWN_SECS: i64 = 21_600;
pub(super) const UI_KICKSTART_COOLDOWN_SECS: i64 = 600;
pub(super) const MAX_WATCHDOG_KILLS_PER_TASK: u32 = 2;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WorkerSuspect {
    pub task_id: String,
    pub stream_len: u64,
    pub tail_hash: String,
    pub reason: String,
    pub first_seen_at: i64,
    #[serde(default)]
    pub loop_repeats: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct WatchdogState {
    pub consecutive_counts: BTreeMap<String, u32>,
    pub last_notified_at: BTreeMap<String, i64>,
    pub last_ui_kickstart_at: Option<i64>,
    pub ui_log_initialized: bool,
    pub ui_log_inode: Option<u64>,
    pub ui_log_offset: u64,
    pub ui_log_partial: String,
    pub pending_worker_suspects: BTreeMap<String, WorkerSuspect>,
    pub task_kill_counts: BTreeMap<String, u32>,
    pub last_run_at: Option<i64>,
}

pub(super) fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE_FILE)
}

pub(super) fn load_state(path: &Path) -> (WatchdogState, Option<String>) {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return (WatchdogState::default(), None);
        }
        Err(e) => {
            return (
                WatchdogState::default(),
                Some(format!("watchdog state stat failed: {e}")),
            );
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return (
            WatchdogState::default(),
            Some("watchdog state path is not a regular file; using defaults".into()),
        );
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return (
                WatchdogState::default(),
                Some(format!("watchdog state read failed: {e}")),
            );
        }
    };
    match serde_json::from_str::<WatchdogState>(&text) {
        Ok(st) => (st, None),
        Err(_) => (
            WatchdogState::default(),
            Some("watchdog state JSON corrupt; reset to defaults".into()),
        ),
    }
}

pub(super) fn save_state(path: &Path, state: &WatchdogState) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing non-regular watchdog state path: {}",
                path.display()
            ),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid state path"))?;
    aaf_engine::db::private::create_dir(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{STATE_FILE}.tmp-{}-{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut file = opts.open(&tmp)?;
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

impl WatchdogState {
    pub(super) fn update_issue_counts(&mut self, active_keys: &[String]) {
        let active: std::collections::BTreeSet<&str> =
            active_keys.iter().map(String::as_str).collect();
        self.consecutive_counts
            .retain(|k, _| active.contains(k.as_str()));
        for key in active {
            let entry = self.consecutive_counts.entry(key.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    pub(super) fn should_notify(&self, key: &str, immediate: bool, now: i64) -> bool {
        let count = self.consecutive_counts.get(key).copied().unwrap_or(0);
        let threshold_met = if immediate { count >= 1 } else { count >= 2 };
        if !threshold_met {
            return false;
        }
        self.last_notified_at
            .get(key)
            .is_none_or(|&prev| now.saturating_sub(prev) >= NOTIFY_COOLDOWN_SECS)
    }

    pub(super) fn mark_notified(&mut self, key: &str, now: i64) {
        self.last_notified_at.insert(key.to_string(), now);
    }

    pub(super) fn can_kickstart_ui(&self, now: i64) -> bool {
        self.last_ui_kickstart_at
            .is_none_or(|prev| now.saturating_sub(prev) >= UI_KICKSTART_COOLDOWN_SECS)
    }
}
