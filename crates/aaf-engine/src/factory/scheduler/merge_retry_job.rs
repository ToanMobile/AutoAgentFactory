//! b168 (blind review P2-8): due PR merge retries run on their own thread
//! while other tasks work. A retry can wait for CI and gate the merged tree
//! in a scratch worktree; on the scheduler thread that held back every
//! finished result, new job and stop request for as long.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::Scope;
use std::time::{Duration, Instant};

use aaf_domain::task::TaskState;

use super::{Msg, Scheduler};
use crate::factory::Mode;
use crate::factory::merge_retry::retry_task;

/// How often the busy loop looks for due merge retries.
const EVERY: Duration = Duration::from_secs(30);

/// One task's retry: merged (`Ok(true)`), still waiting, or an error.
pub(super) type MergeRetryDone = Vec<(String, Result<bool, String>)>;

impl<'a> Scheduler<'a> {
    pub(super) fn start_merge_retry_job<'scope>(&mut self, scope: &'scope Scope<'scope, '_>)
    where
        'a: 'scope,
    {
        if self.mode != Mode::Auto || self.state.merge_retry_active {
            return;
        }
        let now = self.deps.now();
        let wall_due = self
            .state
            .last_merge_retry
            .is_none_or(|t| t.elapsed() >= EVERY);
        let clock_due = self
            .state
            .last_merge_retry_now
            .is_none_or(|t| now.saturating_sub(t) >= EVERY.as_secs() as i64);
        if !(wall_due || clock_due) {
            return;
        }
        self.state.last_merge_retry = Some(Instant::now());
        self.state.last_merge_retry_now = Some(now);
        let repo = Some(self.deps.settings.repo_root.as_str());
        let Ok(review) = self.deps.store.list_tasks(repo, Some(TaskState::Review)) else {
            return;
        };
        if review.is_empty() {
            return;
        }
        self.state.merge_retry_active = true;
        self.state.aux_active += 1;
        let (deps, tx) = (self.deps, self.msg_tx.clone());
        scope.spawn(move || {
            let done: MergeRetryDone = review
                .iter()
                .map(|task| {
                    let res = catch_unwind(AssertUnwindSafe(|| retry_task(deps, task)))
                        .unwrap_or_else(|_| {
                            Err(aaf_domain::ports::PortError::Io(
                                "merge retry panicked".to_string(),
                            ))
                        });
                    (task.id.clone(), res.map_err(|e| e.to_string()))
                })
                .collect();
            let _ = tx.send(Msg::MergeRetry(done));
        });
    }

    pub(super) fn finish_merge_retry_job(&mut self, done: MergeRetryDone) {
        self.state.merge_retry_active = false;
        self.state.aux_active = self.state.aux_active.saturating_sub(1);
        for (task_id, res) in done {
            match res {
                Ok(true) => {
                    self.clear_restarts_for_task(&task_id);
                    self.summary.done.push(task_id);
                }
                Ok(false) => {}
                Err(err) => self
                    .summary
                    .errors
                    .push(format!("{task_id}: merge retry: {err}")),
            }
        }
    }
}
