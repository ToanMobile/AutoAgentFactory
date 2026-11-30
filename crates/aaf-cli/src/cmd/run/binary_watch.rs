//! Detects when the on-disk `aaf` binary is replaced while a supervised
//! `aaf run` is running (both `Mode::Drain` under `ui-supervisor` and
//! `Mode::Auto`) so it drains in-flight work cleanly and lets `ui-supervisor`
//! respawn on the newly installed build without ever interrupting active jobs
//! or manual terminal runs.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use aaf_engine::factory::RunSummary;
use serde_json::json;

use crate::output::{CmdOutput, Exit};

pub const ENV_SUPERVISED: &str = "AAF_SUPERVISED";
/// Minimum plausible binary size (1 MiB) to reject truncated/partial copies.
const MIN_BINARY_BYTES: u64 = 1024 * 1024;
const STABILITY_WAIT: Duration = Duration::from_secs(1);
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

pub(crate) fn binary_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// True when `path` exists as a regular file of at least `MIN_BINARY_BYTES`
/// (guarding `ui-supervisor` against spawning a mid-copy/truncated binary).
pub(crate) fn is_valid_binary(path: &Path) -> bool {
    binary_stamp(path).is_some_and(|s| s.len >= MIN_BINARY_BYTES)
}

pub(crate) struct BinaryWatch {
    path: PathBuf,
    initial: FileStamp,
    detected: AtomicBool,
    last_check: Mutex<Option<Instant>>,
}

impl BinaryWatch {
    /// Captures the current executable's identity ONLY when launched under
    /// `ui-supervisor` (`AAF_SUPERVISED=1`). Returns `None` for manual runs.
    pub(crate) fn capture_if_supervised() -> Option<Self> {
        if std::env::var(ENV_SUPERVISED).ok().as_deref() != Some("1") {
            return None;
        }
        let path = std::env::current_exe().ok()?;
        Self::at_path(path)
    }

    pub(crate) fn at_path(path: PathBuf) -> Option<Self> {
        let initial = binary_stamp(&path)?;
        Some(Self {
            path,
            initial,
            detected: AtomicBool::new(false),
            last_check: Mutex::new(None),
        })
    }

    /// Throttled + latched predicate safe to call on every scheduler tick
    /// (works in both `Mode::Drain` and `Mode::Auto`): checks disk at most
    /// once per `CHECK_INTERVAL` and latches `true` once a stable replacement
    /// is observed so active jobs drain cleanly and no new jobs start.
    pub(crate) fn should_recycle(&self) -> bool {
        self.should_recycle_with(CHECK_INTERVAL, STABILITY_WAIT, MIN_BINARY_BYTES)
    }

    fn should_recycle_with(&self, interval: Duration, wait: Duration, min_bytes: u64) -> bool {
        if self.detected.load(Ordering::Acquire) {
            return true;
        }
        {
            let mut last = match self.last_check.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if last.is_some_and(|t| t.elapsed() < interval) {
                return false;
            }
            *last = Some(Instant::now());
        }
        if self.changed_and_stable_with(wait, min_bytes) {
            self.detected.store(true, Ordering::Release);
            eprintln!("aaf: binary updated on disk; draining active work for supervisor respawn");
            return true;
        }
        false
    }

    pub(super) fn was_triggered(&self) -> bool {
        self.detected.load(Ordering::Acquire)
    }

    fn changed_and_stable_with(&self, wait: Duration, min_bytes: u64) -> bool {
        let Some(first) = binary_stamp(&self.path) else {
            return false;
        };
        if first == self.initial || first.len < min_bytes {
            return false;
        }
        if !wait.is_zero() {
            thread::sleep(wait);
        }
        let Some(second) = binary_stamp(&self.path) else {
            return false;
        };
        second == first && second != self.initial && second.len >= min_bytes
    }
}

/// Ensures a clean supervised binary-update recycle exits `0` (even if an
/// earlier task in the same run ended `Blocked`) so `ui-supervisor` respawns
/// immediately on the new binary without applying failure backoff.
pub(super) fn apply_recycled_report(
    mut out: CmdOutput,
    recycled: bool,
    summary: &RunSummary,
) -> CmdOutput {
    if recycled && !summary.frozen && summary.halted.is_none() {
        out.exit = Exit::Ok;
        out.status = "recycled".to_string();
        out = out
            .field("binary_recycled", json!(true))
            .field("drain_stop_reason", json!("binary_updated"));
        out.text
            .push_str("\nrecycled: binary updated on disk; exiting for supervisor respawn");
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn binary_watch_detects_replacement_latches_and_ignores_truncated_file() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("aaf");
        fs::write(&bin, vec![b'x'; 2048]).unwrap();
        let watch = BinaryWatch::at_path(bin.clone()).unwrap();

        assert!(!watch.should_recycle_with(Duration::ZERO, Duration::ZERO, 1024));
        assert!(!watch.was_triggered());

        // Truncated replacement -> false (fail-closed).
        let tmp = dir.path().join("aaf.new");
        fs::write(&tmp, vec![b'y'; 100]).unwrap();
        fs::rename(&tmp, &bin).unwrap();
        assert!(!watch.should_recycle_with(Duration::ZERO, Duration::ZERO, 1024));
        assert!(!watch.was_triggered());

        // Valid full replacement -> true and latches across subsequent calls.
        fs::write(&tmp, vec![b'z'; 4096]).unwrap();
        fs::rename(&tmp, &bin).unwrap();
        assert!(watch.should_recycle_with(Duration::ZERO, Duration::ZERO, 1024));
        assert!(watch.was_triggered());
        assert!(watch.should_recycle_with(Duration::from_secs(3600), Duration::ZERO, 1024));
    }
}
