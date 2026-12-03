//! Independent per-kind gate retry budgets (`MergeRace`, `Transient`,
//! `SlotStarvation`, `TestTimeout`) and non-blocking delayed re-queueing for [`Scheduler`].

use std::time::Instant;

use aaf_domain::event::EventKind;
use aaf_domain::ports::PortResult;

use super::{MAX_GATE_RETRIES, Scheduler};
use crate::factory::Mode;
use crate::factory::finish::{
    GateRetryKind, gate_payload, proof_device_backoff, slot_starvation_backoff,
    transient_gate_backoff,
};
use crate::factory::unblock;
use crate::factory::worker::GateJob;

const MAX_PROOF_DEVICE_RETRIES: u32 = 2;

impl Scheduler<'_> {
    pub(super) fn dispatch_due_gate_retries(&mut self, stopping: bool) -> PortResult<()> {
        if self.state.gate_retry_after.is_empty() {
            return Ok(());
        }
        if stopping {
            let ids: Vec<String> = self.state.gate_retry_after.keys().cloned().collect();
            for id in ids {
                self.clear_gating(&id);
            }
            return Ok(());
        }
        let now = Instant::now();
        let due_ids: Vec<String> = self
            .state
            .gate_retry_after
            .iter()
            .filter(|(_, (at, _))| *at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        let mut due_jobs = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            if let Some((_, job)) = self.state.gate_retry_after.remove(&id) {
                due_jobs.push(job);
            }
        }
        self.queue_gates(due_jobs)
    }

    pub(super) fn handle_gate_retry(
        &mut self,
        job: GateJob,
        kind: GateRetryKind,
    ) -> PortResult<()> {
        match kind {
            GateRetryKind::MergeRace => {
                let count = self
                    .state
                    .gate_retries
                    .entry(job.task_id.clone())
                    .or_default();
                *count += 1;
                if *count > MAX_GATE_RETRIES {
                    self.clear_gating(&job.task_id);
                    let why =
                        format!("gate/merge retried {MAX_GATE_RETRIES} times without landing");
                    unblock::block_untried(self.deps, &job.task_id, &why)?;
                    self.summary.blocked.push(job.task_id);
                } else {
                    self.queue_gate(job)?;
                }
            }
            GateRetryKind::Transient {
                why,
                receipt,
                batch_group,
            } => {
                let count = self
                    .state
                    .gate_transient_retries
                    .entry(job.task_id.clone())
                    .or_default();
                *count += 1;
                let attempt = *count;
                if attempt > MAX_GATE_RETRIES {
                    if let Some(rec) = receipt {
                        self.deps.emit(
                            EventKind::GateResult,
                            &job.task_id,
                            gate_payload(self.deps, &job.worktree.path, &rec, batch_group),
                        )?;
                    }
                    self.clear_gating(&job.task_id);
                    unblock::block_untried(self.deps, &job.task_id, &why)?;
                    self.summary.blocked.push(job.task_id);
                } else {
                    self.summary.errors.push(format!(
                        "gate retried after a transient failure for {}: {} (retry {attempt} of {MAX_GATE_RETRIES})",
                        job.task_id,
                        unblock::one_line(&why, 300)
                    ));
                    let auto_mode = matches!(self.mode, Mode::Auto | Mode::Drain);
                    let at = Instant::now() + transient_gate_backoff(attempt, auto_mode);
                    self.state
                        .gate_retry_after
                        .insert(job.task_id.clone(), (at, job));
                }
            }
            GateRetryKind::TestTimeout { why } => {
                // Bounded to one per tree by `finish::test_timeout`; the
                // transient budget stays for git and oracle errors.
                self.summary.errors.push(format!(
                    "gate retried after a test idled out for {}: {}",
                    job.task_id,
                    unblock::one_line(&why, 300)
                ));
                let auto_mode = matches!(self.mode, Mode::Auto | Mode::Drain);
                let at = Instant::now() + transient_gate_backoff(1, auto_mode);
                self.state
                    .gate_retry_after
                    .insert(job.task_id.clone(), (at, job));
            }
            GateRetryKind::SlotStarvation {
                why,
                fast_exit,
                receipt,
                batch_group,
            } => {
                let count = self
                    .state
                    .gate_slot_retries
                    .entry(job.task_id.clone())
                    .or_default();
                *count += 1;
                let attempt = *count;
                if attempt > MAX_GATE_RETRIES {
                    self.deps.emit(
                        EventKind::GateResult,
                        &job.task_id,
                        gate_payload(self.deps, &job.worktree.path, &receipt, batch_group),
                    )?;
                    self.clear_gating(&job.task_id);
                    let msg = format!("gate could not acquire a heavy slot after retries: {why}");
                    unblock::block_untried(self.deps, &job.task_id, &msg)?;
                    self.summary.blocked.push(job.task_id);
                } else {
                    self.summary.errors.push(format!(
                        "gate retried after heavy-slot starvation for {}: {} (retry {attempt} of {MAX_GATE_RETRIES})",
                        job.task_id,
                        unblock::one_line(&why, 300)
                    ));
                    if fast_exit {
                        let at = Instant::now() + slot_starvation_backoff(attempt);
                        self.state
                            .gate_retry_after
                            .insert(job.task_id.clone(), (at, job));
                    } else {
                        self.queue_gate(job)?;
                    }
                }
            }
            GateRetryKind::ProofDeviceUnavailable {
                why,
                receipt,
                batch_group,
            } => {
                crate::unblocker::ladder::pause_proof_device(
                    &*self.deps.store,
                    &self.deps.settings.repo_root,
                    self.deps.now(),
                )?;
                let auto_mode = matches!(self.mode, Mode::Auto | Mode::Drain);
                let count = self
                    .state
                    .gate_proof_device_retries
                    .entry(job.task_id.clone())
                    .or_default();
                *count += 1;
                let attempt = *count;
                if !auto_mode || attempt > MAX_PROOF_DEVICE_RETRIES {
                    self.deps.emit(
                        EventKind::GateResult,
                        &job.task_id,
                        gate_payload(self.deps, &job.worktree.path, &receipt, batch_group),
                    )?;
                    self.clear_gating(&job.task_id);
                    if auto_mode {
                        crate::factory::infra_retry::block_machine_failure(
                            self.deps,
                            &job.task_id,
                            &why,
                        )?;
                    } else {
                        unblock::block_untried(self.deps, &job.task_id, &why)?;
                    }
                    self.summary.blocked.push(job.task_id);
                } else {
                    self.summary.errors.push(format!(
                        "gate waiting for proof device/emulator recovery on {}: {} (retry {attempt} of {MAX_PROOF_DEVICE_RETRIES})",
                        job.task_id,
                        unblock::one_line(&why, 300)
                    ));
                    let at = Instant::now() + proof_device_backoff(attempt);
                    self.state
                        .gate_retry_after
                        .insert(job.task_id.clone(), (at, job));
                }
            }
        }
        Ok(())
    }
}
