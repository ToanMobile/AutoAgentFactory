//! Closes tasks whose work reached the base outside the factory's own
//! landing (see [`super::landed`]), once per `aaf run`, after the base is
//! fetched. A closed task releases its dependents like any other `Done`.

use std::collections::HashSet;

use aaf_domain::ports::PortResult;
use aaf_domain::task::TaskState;

use super::scheduler::Scheduler;

/// States a task can be in and still be closed from the base: never one an
/// agent or the adopt lane is working on.
const CLOSABLE: [TaskState; 4] = [
    TaskState::Backlog,
    TaskState::Ready,
    TaskState::Blocked,
    TaskState::Review,
];

impl Scheduler<'_> {
    pub(super) fn sweep_landed(&mut self) -> PortResult<()> {
        let deps = self.deps;
        let repo = deps.settings.repo_root.as_str();
        let open: HashSet<String> = deps
            .store
            .list_tasks(Some(repo), None)?
            .into_iter()
            .filter(|t| CLOSABLE.contains(&t.state))
            .map(|t| t.id)
            .collect();
        let found = deps.git.landed_claims(&open);
        for warning in found.warnings {
            self.summary.errors.push(format!("landed sweep: {warning}"));
        }
        let mut closed = HashSet::new();
        for claim in found.claims {
            if closed.contains(&claim.task_id) || !open.contains(&claim.task_id) {
                continue;
            }
            let reason = match claim.pr_number {
                Some(pr) => format!(
                    "landed on the base in {} (PR #{pr}, {})",
                    &claim.commit[..claim.commit.len().min(12)],
                    claim.source.as_str()
                ),
                None => format!(
                    "landed on the base in {} ({})",
                    &claim.commit[..claim.commit.len().min(12)],
                    claim.source.as_str()
                ),
            };
            // Refusals (unfinished subtasks, a run that started meanwhile)
            // leave the task as it is; the next sweep looks again.
            if let Some(Ok(outcome)) = deps.store.complete_landed_task(
                &claim.task_id,
                &reason,
                &claim.commit,
                claim.pr_number,
                deps.now(),
            )? {
                self.clear_restarts_for_task(&outcome.task_id);
                closed.insert(outcome.task_id.clone());
                self.summary.done.push(outcome.task_id);
            }
        }
        Ok(())
    }
}
