//! b168 (blind review P2-8): due PR merge retries run on their own thread
//! while other tasks work. A retry can wait for CI and gate the merged tree
//! in a scratch worktree; on the scheduler thread that held back every
//! finished result, new job and stop request for as long.

use super::{Msg, Scheduler};
use crate::factory::Mode;
use crate::factory::merge_retry::retry_task;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::Scope;

/// One task's retry: merged (`Ok(true)`), still waiting, or an error.
pub(super) type MergeRetryDone = Vec<(String, Result<bool, String>)>;

impl<'a> Scheduler<'a> {
    /// The review sweep of the busy loop: merged PRs and the rest as
    /// before, while due merge retries are only collected and then run on
    /// their own thread.
    pub(super) fn busy_sweep_review<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
    ) -> aaf_domain::ports::PortResult<()>
    where
        'a: 'scope,
    {
        if self.mode != Mode::Auto {
            return Ok(());
        }
        self.state.defer_merge_retry = true;
        let swept = self.maybe_sweep_review(&mut false);
        self.state.defer_merge_retry = false;
        swept?;
        let review = std::mem::take(&mut self.state.pending_merge_retry);
        if review.is_empty() || self.state.merge_retry_active {
            return Ok(());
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
        Ok(())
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
