//! Picks the tasks whose worktrees can give disk space back
//! ([`crate::gc::reclaim`]): only this scheduler knows which ones it runs.

use std::collections::HashSet;
use std::path::Path;

use aaf_domain::task::{Task, TaskState};

use super::Scheduler;

/// A parked task keeps its build output this long after its last state
/// change: a task that runs again soon would only rebuild it.
const PARKED_IDLE_SECS: i64 = 2 * 3600;
/// With little disk left, a rebuild later costs less than a full disk now.
const PARKED_IDLE_LOW_DISK_SECS: i64 = 15 * 60;
/// A done or cancelled task keeps its worktree this long, for a look or a reopen.
const FINISHED_IDLE_SECS: i64 = 3600;

/// `(parked, finished)` task ids: idle long enough and not in `busy`.
/// Review, gating, running and adopting tasks are never picked: their
/// worktree may be read or built in at any moment.
pub(super) fn select_idle(
    tasks: &[Task],
    busy: &HashSet<&str>,
    now: i64,
    low_disk: bool,
) -> (Vec<String>, Vec<String>) {
    let parked_idle = if low_disk {
        PARKED_IDLE_LOW_DISK_SECS
    } else {
        PARKED_IDLE_SECS
    };
    let (mut parked, mut finished) = (Vec::new(), Vec::new());
    for task in tasks {
        if busy.contains(task.id.as_str()) {
            continue;
        }
        let idle = now.saturating_sub(task.updated_at);
        match task.state {
            TaskState::Backlog | TaskState::Ready | TaskState::Blocked if idle >= parked_idle => {
                parked.push(task.id.clone());
            }
            TaskState::Done | TaskState::Cancelled if idle >= FINISHED_IDLE_SECS => {
                finished.push(task.id.clone());
            }
            _ => {}
        }
    }
    (parked, finished)
}

impl Scheduler<'_> {
    /// Runs on the scheduler thread, which alone starts tasks: no task picked
    /// here can start until this returns.
    pub(in crate::factory) fn reclaim_idle_worktrees(&self, worktrees_dir: &Path) {
        let repo = Some(self.deps.settings.repo_root.as_str());
        // A store read that fails now is retried by the next disk sweep.
        let Ok(tasks) = self.deps.store.list_tasks(repo, None) else {
            return;
        };
        let state = &self.state;
        // b178: also parked, queued and merge-retry tasks (`busy_task_ids`).
        let held = self.busy_task_ids();
        let busy: HashSet<&str> = state
            .in_flight_tasks
            .keys()
            .chain(state.gate_retry_after.keys())
            .chain(state.pre_audits.keys())
            .chain(state.dual_review_in_flight.keys())
            .chain(state.plan_debate_in_flight.keys())
            .chain(self.gating_in_flight.iter())
            .chain(held.iter())
            .map(String::as_str)
            .collect();
        let low_disk = crate::gc::available_disk_bytes(worktrees_dir)
            .is_some_and(|free| free < crate::gc::SOFT_DISK_GUARD_BYTES);
        let (parked, finished) = select_idle(&tasks, &busy, self.deps.now(), low_disk);
        if parked.is_empty() && finished.is_empty() {
            return;
        }
        // Warnings name worktrees kept on purpose; nothing here is fatal.
        let _warnings = self.deps.git.reclaim_idle_worktrees(&parked, &finished);
    }
}

#[cfg(test)]
mod tests {
    use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};

    use super::*;

    fn task(id: &str, state: TaskState, updated_at: i64) -> Task {
        let spec = ImmutableSpec {
            description: "d".to_string(),
            acceptance: vec!["a".to_string()],
        };
        let mut t = Task::new_root(id, "/r", id, spec, Priority::P1, 0);
        t.state = state;
        t.updated_at = updated_at;
        t
    }

    #[test]
    fn idle_parked_and_finished_tasks_are_picked_and_busy_or_live_ones_are_not() {
        let now = 100_000;
        let old = now - PARKED_IDLE_SECS;
        let tasks = vec![
            task("ready", TaskState::Ready, old),
            task("blocked", TaskState::Blocked, old),
            task("backlog", TaskState::Backlog, old),
            task("done", TaskState::Done, now - FINISHED_IDLE_SECS),
            task("cancelled", TaskState::Cancelled, now - FINISHED_IDLE_SECS),
            task("busy", TaskState::Ready, old),
            task("fresh", TaskState::Blocked, now - 60),
            task("fresh-done", TaskState::Done, now - 60),
            task("running", TaskState::Running, old),
            task("gating", TaskState::Gating, old),
            task("review", TaskState::Review, old),
            task("adopting", TaskState::Adopting, old),
        ];
        let busy = HashSet::from(["busy"]);
        let (parked, finished) = select_idle(&tasks, &busy, now, false);
        assert_eq!(parked, ["ready", "blocked", "backlog"]);
        assert_eq!(finished, ["done", "cancelled"]);
    }

    #[test]
    fn low_disk_picks_parked_tasks_sooner() {
        let now = 100_000;
        let tasks = vec![task("t", TaskState::Ready, now - PARKED_IDLE_LOW_DISK_SECS)];
        let none = HashSet::new();
        assert!(select_idle(&tasks, &none, now, false).0.is_empty());
        assert_eq!(select_idle(&tasks, &none, now, true).0, ["t"]);
    }
}
