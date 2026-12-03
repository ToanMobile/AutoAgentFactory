//! b178: a repository-level dispatch pause while the disk is (nearly) full.
//!
//! Modelled on the proof-device pause: a monotonic `until` timestamp in the
//! KV store per repository. While it holds, the scheduler starts nothing that
//! cuts a worktree (coding turns, plan turns, gate rounds); the tasks keep
//! their state. It is set by a free-space reading under
//! [`HARD_DISK_GUARD_BYTES`] before dispatch, or by the first machine error
//! that says the disk is full. It is never cleared early on a `df` reading
//! alone (a full inode table or quota can look like headroom): it runs out
//! and the next preflight reads the disk again.

use std::path::Path;
use std::time::{Duration, Instant};

use aaf_domain::ports::{KvStore, PortResult};

use super::Deps;
use super::scheduler::Scheduler;
use crate::gc::HARD_DISK_GUARD_BYTES;

/// How long one low-disk reading or full-disk error pauses dispatch: about
/// one in-run disk sweep (`active_disk_guard_sweep` every 300s).
pub const DISK_PAUSE_SECS: i64 = 300;
/// How often the scheduler reads free space while not paused.
const PROBE_EVERY: Duration = Duration::from_secs(30);
/// How long `--auto` holds a gate round before it looks at the pause again.
pub(super) const GATE_RECHECK: Duration = Duration::from_secs(30);

fn key(repo_root: &str) -> String {
    format!(
        "repo_disk_paused_until:{}",
        aaf_fp::repo_id(Path::new(repo_root))
    )
}

fn until(store: &dyn KvStore, repo_root: &str) -> PortResult<Option<i64>> {
    Ok(store
        .get_meta(&key(repo_root))?
        .and_then(|v| v.trim().parse::<i64>().ok()))
}

/// True while `repo_root` is in a low-disk dispatch pause.
pub fn is_disk_paused(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<bool> {
    Ok(until(store, repo_root)?.is_some_and(|u| u > now))
}

/// Pauses dispatch for `repo_root` until `now + DISK_PAUSE_SECS` (never
/// shortens a longer pause). Returns the end of the pause.
pub fn pause_for_disk(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<i64> {
    let candidate = now.saturating_add(DISK_PAUSE_SECS);
    let next = until(store, repo_root)?.map_or(candidate, |cur| cur.max(candidate));
    store.set_meta(&key(repo_root), &next.to_string())?;
    Ok(next)
}

/// Clears a low-disk pause of `repo_root`.
pub fn clear_disk_pause(store: &dyn KvStore, repo_root: &str) -> PortResult<()> {
    store.set_meta(&key(repo_root), "")
}

/// An error that says the disk (or the quota on it) is full; narrower than
/// `worker::is_transient_machine_error`, whose lock markers are no reason to
/// stop dispatch.
pub(crate) fn is_disk_full_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("no space left on device") || lower.contains("disk quota exceeded")
}

/// Called where a machine failure blocks a task: a full disk pauses the
/// repository, so the next ready tasks are not sent into the same wall.
pub(crate) fn pause_on_disk_full(deps: &Deps, error: &str) -> PortResult<()> {
    if is_disk_full_error(error) {
        pause_for_disk(&*deps.store, &deps.settings.repo_root, deps.now())?;
    }
    Ok(())
}

impl Scheduler<'_> {
    /// Preflight before anything that cuts a worktree: `true` while the
    /// repository is paused for disk space, setting the pause when a fresh
    /// reading is under [`HARD_DISK_GUARD_BYTES`]. Reads the disk at most
    /// every [`PROBE_EVERY`]; an unknown reading never pauses.
    pub(super) fn disk_paused(&mut self, now: i64) -> PortResult<bool> {
        let repo = self.deps.settings.repo_root.as_str();
        let store = &*self.deps.store;
        if is_disk_paused(store, repo, now)? {
            return Ok(true);
        }
        if self
            .state
            .last_disk_probe
            .is_some_and(|t| t.elapsed() < PROBE_EVERY)
        {
            return Ok(false);
        }
        self.state.last_disk_probe = Some(Instant::now());
        let Some(free) = self.deps.git.free_disk_bytes() else {
            return Ok(false);
        };
        if free >= HARD_DISK_GUARD_BYTES {
            return Ok(false);
        }
        let until = pause_for_disk(store, repo, now)?;
        self.summary.errors.push(format!(
            "disk-guard: only {} MiB free (< {} MiB): no new worktree until {until}; \
             tasks keep their state",
            free / (1024 * 1024),
            HARD_DISK_GUARD_BYTES / (1024 * 1024)
        ));
        // Reclaim space on the next idle tick instead of in five minutes.
        self.state.last_disk_sweep = None;
        Ok(true)
    }
}
