//! Closes tasks whose work reached the base outside the factory's own
//! landing (see [`super::landed`]): when `aaf run` starts, and every
//! [`LANDED_SWEEP_EVERY_SECS`] while it keeps running (`--auto`), each time
//! after fetching the base. A closed task releases its dependents like any
//! other `Done`.

use std::collections::{HashMap, HashSet};

use aaf_domain::ports::PortResult;
use aaf_domain::task::TaskState;

use super::landed::{LandedClaim, LandedSource};
use super::scheduler::Scheduler;

/// How often a long-running `aaf run` looks for work landed elsewhere (one
/// `git log --grep` and at most one `gh pr list` each time).
pub(super) const LANDED_SWEEP_EVERY_SECS: i64 = 300;

/// States a task can be in and still be closed from the base: never one an
/// agent or the adopt lane is working on.
const CLOSABLE: [TaskState; 4] = [
    TaskState::Backlog,
    TaskState::Ready,
    TaskState::Blocked,
    TaskState::Review,
];

/// A task in `review` has a factory PR of its own: only that PR merging
/// (a branch claim) closes it, never a trailer or subject tag in someone
/// else's commit.
fn claim_applies(claim: &LandedClaim, state: TaskState) -> bool {
    CLOSABLE.contains(&state)
        && !(state == TaskState::Review && claim.source != LandedSource::Branch)
}

/// Subtasks (`<id>-s<N>`) first, deepest first, so a parent whose last open
/// subtasks land in the same sweep can close after them.
fn depth(task_id: &str) -> usize {
    task_id.matches("-s").count()
}

impl Scheduler<'_> {
    /// The periodic sweep of a running loop: fetches the base and sweeps at
    /// most every [`LANDED_SWEEP_EVERY_SECS`].
    pub(super) fn maybe_sweep_landed(&mut self) -> PortResult<()> {
        let now = self.deps.now();
        if self
            .state
            .last_landed_sweep_now
            .is_some_and(|at| now.saturating_sub(at) < LANDED_SWEEP_EVERY_SECS)
        {
            return Ok(());
        }
        self.state.last_landed_sweep_now = Some(now);
        if self.fetch_base() {
            self.sweep_landed()?;
        }
        Ok(())
    }

    pub(super) fn sweep_landed(&mut self) -> PortResult<()> {
        let deps = self.deps;
        self.state.last_landed_sweep_now = Some(deps.now());
        let repo = deps.settings.repo_root.as_str();
        let states: HashMap<String, TaskState> = deps
            .store
            .list_tasks(Some(repo), None)?
            .into_iter()
            .filter(|t| CLOSABLE.contains(&t.state))
            .map(|t| (t.id, t.state))
            .collect();
        let open: HashSet<String> = states.keys().cloned().collect();
        let found = deps.git.landed_claims(&open);
        for warning in found.warnings {
            self.summary.errors.push(format!("landed sweep: {warning}"));
        }
        let mut claims: Vec<LandedClaim> = found
            .claims
            .into_iter()
            .filter(|c| {
                states
                    .get(&c.task_id)
                    .is_some_and(|&state| claim_applies(c, state))
            })
            .collect();
        // R21: for one task, its own merged PR (number and head) before a
        // trailer naming it.
        claims.sort_by_key(|c| {
            (
                std::cmp::Reverse(depth(&c.task_id)),
                c.source != LandedSource::Branch,
            )
        });
        let mut closed = HashSet::new();
        // A parent refused for an open subtask may close once that subtask
        // closed earlier in the same sweep: repeat while anything closes.
        loop {
            let before = closed.len();
            for claim in &claims {
                if closed.contains(&claim.task_id) {
                    continue;
                }
                let short = &claim.commit[..claim.commit.len().min(12)];
                let reason = match claim.pr_number {
                    Some(pr) => format!(
                        "landed on the base in {short} (PR #{pr}, {})",
                        claim.source.as_str()
                    ),
                    None => format!("landed on the base in {short} ({})", claim.source.as_str()),
                };
                // Refusals (unfinished subtasks, a run that started
                // meanwhile) leave the task as it is; a store error is
                // reported and the sweep goes on (R21: it runs inside the
                // `--auto` loop, which it must never end).
                match deps.store.complete_landed_task(
                    &claim.task_id,
                    &reason,
                    &claim.commit,
                    claim.head_oid.as_deref(),
                    claim.pr_number,
                    deps.now(),
                ) {
                    Ok(Some(Ok(outcome))) => {
                        self.clear_restarts_for_task(&outcome.task_id);
                        closed.insert(outcome.task_id.clone());
                        self.summary.done.push(outcome.task_id);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        closed.insert(claim.task_id.clone());
                        self.summary
                            .errors
                            .push(format!("landed sweep: {}: {err}", claim.task_id));
                    }
                }
            }
            if closed.len() == before {
                break;
            }
        }
        Ok(())
    }
}
