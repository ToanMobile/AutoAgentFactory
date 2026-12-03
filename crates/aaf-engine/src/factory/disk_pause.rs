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

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use aaf_domain::ports::{KvStore, PortResult};
use aaf_domain::task::TaskState;

use super::scheduler::Scheduler;
use super::{Deps, Mode};
use crate::gc::{HARD_DISK_GUARD_BYTES, SOFT_DISK_GUARD_BYTES};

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

/// b178 review P1-1: the host disk is known to be low (under
/// [`SOFT_DISK_GUARD_BYTES`]). Disk-full text from a gate command or a proof
/// device is only believed with this reading: a red test may print the
/// phrase itself, and a device's own full storage is not the host's. An
/// unknown reading corroborates nothing.
pub(crate) fn host_disk_low(deps: &Deps) -> bool {
    deps.git
        .free_disk_bytes()
        .is_some_and(|free| free < SOFT_DISK_GUARD_BYTES)
}

/// Called where a machine failure blocks a task: a full disk pauses the
/// repository, so the next ready tasks are not sent into the same wall.
/// Only when the host disk is low too (`host_disk_low`).
pub(crate) fn pause_on_disk_full(deps: &Deps, error: &str) -> PortResult<()> {
    if is_disk_full_error(error) && host_disk_low(deps) {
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

/// How often `--auto` runs the disk-guard sweep.
const SWEEP_EVERY: Duration = Duration::from_secs(300);

impl Scheduler<'_> {
    /// Task ids the scheduler holds in any form: in flight, gating, parked,
    /// queued, mid-debate or mid-review. The reclaim never touches them.
    fn busy_task_ids(&self) -> HashSet<String> {
        let state = &self.state;
        let mut ids: HashSet<String> = state
            .in_flight_tasks
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(id, _)| id.clone())
            .collect();
        ids.extend(self.gating_in_flight.iter().cloned());
        ids.extend(self.parked.keys().cloned());
        ids.extend(state.jobs.iter().map(|j| j.task_id().to_string()));
        ids.extend(state.gate_retry_after.keys().cloned());
        ids.extend(state.plan_debate_in_flight.keys().cloned());
        ids.extend(state.dual_review_in_flight.keys().cloned());
        ids.extend(state.pending_merge_retry.iter().map(|t| t.id.clone()));
        ids
    }

    /// `--auto` disk guard, every [`SWEEP_EVERY`] whether or not anything is
    /// running (a busy run used to skip it): under [`SOFT_DISK_GUARD_BYTES`]
    /// the lightweight sweep (orphan batches, expired files, warm slots),
    /// then the reclaim of idle task trees (b178).
    pub(super) fn disk_guard_sweep(&mut self) -> PortResult<()> {
        if self.mode != Mode::Auto
            || self
                .state
                .last_disk_sweep
                .is_some_and(|t| t.elapsed() < SWEEP_EVERY)
        {
            return Ok(());
        }
        self.state.last_disk_sweep = Some(Instant::now());
        let Some(free) = self.deps.git.free_disk_bytes() else {
            return Ok(());
        };
        if free >= SOFT_DISK_GUARD_BYTES {
            return Ok(());
        }
        let settings = &self.deps.settings;
        if !settings.data_dir.as_os_str().is_empty() && settings.data_dir.join("aaf.db").is_file() {
            let worktrees_dir = if settings.worktrees_dir.as_os_str().is_empty() {
                settings.data_dir.join("worktrees")
            } else {
                settings.worktrees_dir.clone()
            };
            let _ = crate::gc::active_disk_guard_sweep(
                Path::new(&settings.repo_root),
                &settings.data_dir,
                &worktrees_dir,
                self.deps.now(),
            );
        }
        let tasks: Vec<(String, TaskState)> = self
            .deps
            .store
            .list_tasks(Some(settings.repo_root.as_str()), None)?
            .into_iter()
            .filter(|t| {
                matches!(
                    t.state,
                    TaskState::Cancelled | TaskState::Done | TaskState::Blocked
                )
            })
            .map(|t| (t.id, t.state))
            .collect();
        if tasks.is_empty() {
            return Ok(());
        }
        let protected = self.busy_task_ids();
        let report = self.deps.git.reclaim_idle_trees(&tasks, &protected);
        if !report.removed_worktrees.is_empty() || !report.removed_files.is_empty() {
            self.summary.errors.push(format!(
                "disk-guard: {} MiB free: removed {} idle task tree(s) and {} build cache(s)",
                free / (1024 * 1024),
                report.removed_worktrees.len(),
                report.removed_files.len()
            ));
        }
        Ok(())
    }
}
