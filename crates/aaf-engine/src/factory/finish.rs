//! What happens to a task once the gate has judged it: a pull request (the
//! default), the merge queue (`--auto-merge`), or the way back through the
//! unblocker. Runs on the gate thread, so merges of one repository are
//! naturally one at a time.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use aaf_domain::blocked::UnblockTier;
use aaf_domain::config::{AuditScope, LandMode};
use aaf_domain::event::EventKind;
use aaf_domain::gate::{GateStatus, LockStatus, Receipt};
use aaf_domain::ports::PortResult;
use aaf_domain::task::TaskState;
use serde_json::json;

use super::batch::{Group, Judged, Member, Verdict, gate_batch, gate_one};
pub(crate) use super::finish_land::close;
use super::finish_land::{land_branch, land_pr_merge, merge, open_pr};
use super::post_audit;
use super::worker::GateJob;
use super::{Deps, unblock};
use crate::unblocker::ladder;
use crate::unblocker::{FailureSignal, failure_digest, is_pure_test_failure};

mod helpers;
mod test_timeout;
mod transient;
#[cfg(test)]
pub(super) use helpers::receipt_duration_ms;
use helpers::{
    already_emitted_clear_gate, emit_verified_proof_event_if_present, has_host_proof_automation,
    is_proof_only_block,
};
pub(super) use helpers::{
    gate_payload, is_head_lock_only_block, is_tree_changed_unverified, tree_changed_failure,
};
use transient::{is_config_error, is_disk_full_red, is_transient_oracle};
pub(super) use transient::{
    is_fast_slot_exit, is_transient_slot_starvation, proof_device_backoff, slot_starvation_backoff,
    transient_gate_backoff,
};

/// Written by the gate thread before it reports a task, read by the
/// scheduler when the loop ends.
#[derive(Default)]
pub(super) struct GateStats {
    pub(super) runs: AtomicU32,
    pub(super) warnings: Mutex<Vec<String>>,
}

/// One gate round: judges `jobs` with as few gate runs as possible and hands
/// every job's resolution to `answer` as soon as it is ready.
pub(super) fn judge_round(
    deps: &Deps,
    jobs: Vec<GateJob>,
    stats: &GateStats,
    answer: &dyn Fn(GateJob, Result<Resolution, String>),
) {
    let always_solo = deps.settings.repo.proof.required
        || deps.settings.repo.cross_audit.score_gate
        || deps.settings.repo.cross_audit.dual_review
        || deps.settings.repo.cross_audit.audit_scope == AuditScope::Always;
    let large_scope =
        !always_solo && deps.settings.repo.cross_audit.audit_scope == AuditScope::Large;
    let mut cached_ready: Vec<(GateJob, Receipt)> = Vec::new();
    let mut batch: Vec<GateJob> = Vec::new();
    let mut alone: Vec<GateJob> = Vec::new();
    for mut job in jobs {
        if let Some(receipt) = job.cached_receipt.take()
            && receipt.status == GateStatus::Clear
            && deps
                .gate
                .verify_cached_receipt(&job.worktree.path, &receipt)
        {
            cached_ready.push((job, *receipt));
            continue;
        }
        // A task back from a conflicting merge retry rebases first, which
        // only the solo path does (`pre_gate_rebase`); its head lock is
        // judged there, on the rebased tree (R23).
        if super::merge_retry::retry_conflict_pending(deps, &job.task_id).unwrap_or(false) {
            alone.push(job);
            continue;
        }
        match deps.gate.head_lock(&job.worktree.path) {
            Ok(lock) if lock.status == LockStatus::Clear => {
                // Proof artifacts and post-gate audit verdicts are bound to
                // each task worktree's own tree_fp; never share a batch receipt.
                let needs_solo = always_solo
                    || (large_scope && post_audit::is_large_worktree_diff(deps, &job.worktree));
                if needs_solo {
                    alone.push(job);
                } else {
                    batch.push(job);
                }
            }
            Ok(lock)
                if lock.status == LockStatus::Blocked
                    && !job.audited
                    && !lock.lock_fp.is_empty() =>
            {
                let lock_fp = lock.lock_fp;
                answer(job, Ok(Resolution::NeedsAudit { lock_fp }));
            }
            // Approved, still blocked after its audit, or unreadable: the
            // approval lives with the task's own worktree, so that is where
            // the gate has to run, and its receipt says what is wrong.
            _ => alone.push(job),
        }
    }

    if !cached_ready.is_empty() {
        let mut round = Round::solo(stats);
        let land = deps.settings.effective_land();
        for (job, receipt) in cached_ready {
            let covered = (land == LandMode::Auto && !deps.settings.repo.proof.required)
                .then(|| receipt.base_sha.clone())
                .flatten();
            let judged = Judged {
                task_id: job.task_id.clone(),
                verdict: Verdict::Clear(receipt),
                batch_group: None,
            };
            let res = settle(deps, &job, judged, covered, &mut round).map_err(|e| e.to_string());
            answer(job, res);
        }
    }
    if batch.len() == 1 {
        alone.insert(0, batch.remove(0));
    }
    if !batch.is_empty() {
        let batch_ids: Vec<String> = batch.iter().map(|j| j.task_id.clone()).collect();
        let _gl = crate::throttle::GateActiveGuard::enter_batch(
            &deps.settings.data_dir,
            &deps.settings.repo_root,
            &batch_ids,
        );
        let members: Vec<Member> = batch
            .iter()
            .map(|j| Member {
                task_id: j.task_id.clone(),
                worktree: j.worktree.clone(),
            })
            .collect();
        let mut outcome = gate_batch(&*deps.git, &*deps.gate, &members);
        stats.runs.fetch_add(outcome.gate_runs, Ordering::Relaxed);
        if let Ok(mut warnings) = stats.warnings.lock() {
            warnings.append(&mut outcome.warnings);
        }
        let mut round = Round {
            groups: std::mem::take(&mut outcome.groups),
            gate_runs: &stats.runs,
            warnings: &stats.warnings,
        };
        for job in batch {
            let Some(at) = outcome
                .verdicts
                .iter()
                .position(|j| j.task_id == job.task_id)
            else {
                answer(job, Err("the gate returned no verdict".to_string()));
                continue;
            };
            let judged = outcome.verdicts.swap_remove(at);
            let res = settle(deps, &job, judged, None, &mut round).map_err(|e| e.to_string());
            answer(job, res);
        }
    }
    if !deps.settings.effective_land().auto_lands() && alone.len() > 1 {
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            for job in alone {
                let tx = tx.clone();
                scope.spawn(move || {
                    let res = run_solo_job(deps, &job, stats);
                    let _ = tx.send((job, res));
                });
            }
            drop(tx);
            for (job, res) in rx {
                answer(job, res);
            }
        });
    } else {
        for job in alone {
            let res = run_solo_job(deps, &job, stats);
            answer(job, res);
        }
    }
}

enum PreRebase {
    Ready(Option<String>),
    Done(Result<Resolution, String>),
}

pub(super) fn push_warning(warnings: &Mutex<Vec<String>>, msg: String) {
    if let Ok(mut list) = warnings.lock() {
        list.push(msg);
    }
}

pub(super) fn conflict_resolution(
    deps: &Deps,
    task_id: &str,
    files: Vec<String>,
) -> PortResult<Resolution> {
    deps.emit(
        EventKind::MergeResult,
        task_id,
        json!({ "merged": false, "conflict": files }),
    )?;
    let mut signal = FailureSignal::empty();
    signal.merge_conflict_files = files;
    Ok(Resolution::Failed(Box::new(signal)))
}

/// Rebases a solo job onto the current base before gating in `LandMode::Auto`
/// (skipped when `proof.required`, which binds commit SHAs to the signed proof).
/// R22: in any land mode, a task a merge retry sent back for a conflict is
/// rebased first (after a base fetch), so its stale tree is never gated and
/// reviewed only for the land to find the same conflict; a conflict here goes
/// straight to the ladder.
fn pre_gate_rebase(deps: &Deps, job: &GateJob) -> PreRebase {
    let auto =
        deps.settings.effective_land() == LandMode::Auto && !deps.settings.repo.proof.required;
    if !auto {
        match super::merge_retry::retry_conflict_pending(deps, &job.task_id) {
            Ok(true) => {}
            Ok(false) => return PreRebase::Ready(None),
            Err(err) => return PreRebase::Done(Err(err.to_string())),
        }
        // As the ladder does: a failed fetch is not the task's fault; rebase
        // onto the local base ref instead of blocking the task.
        if let Err(err) = deps.git.fetch_base() {
            eprintln!("aaf: fetch before rebasing {}: {err}", job.task_id);
        }
        return match deps.git.rebase(&job.worktree) {
            Ok(files) if files.is_empty() => PreRebase::Ready(None),
            Ok(files) => PreRebase::Done(
                conflict_resolution(deps, &job.task_id, files).map_err(|e| e.to_string()),
            ),
            Err(err) => PreRebase::Done(Err(err.to_string())),
        };
    }
    let base_before = deps.git.base_sha().ok();
    match deps.git.rebase(&job.worktree) {
        Ok(files) if files.is_empty() => PreRebase::Ready(
            base_before.filter(|before| deps.git.base_sha().ok().as_ref() == Some(before)),
        ),
        Ok(files) => PreRebase::Done(
            conflict_resolution(deps, &job.task_id, files).map_err(|e| e.to_string()),
        ),
        Err(err) => PreRebase::Done(Err(err.to_string())),
    }
}

fn run_solo_job(deps: &Deps, job: &GateJob, stats: &GateStats) -> Result<Resolution, String> {
    let _gl = crate::throttle::GateActiveGuard::enter(
        &deps.settings.data_dir,
        &deps.settings.repo_root,
        &job.task_id,
    );
    let retried_conflict = !job.audited
        && super::merge_retry::retry_conflict_pending(deps, &job.task_id).unwrap_or(false);
    let covered = match pre_gate_rebase(deps, job) {
        PreRebase::Ready(covered) => covered,
        PreRebase::Done(res) => return res,
    };
    // `judge_round` left this task's head lock to be judged after the
    // rebase: an unaudited lock goes to its audit now, on the rebased tree.
    if retried_conflict
        && let Ok(lock) = deps.gate.head_lock(&job.worktree.path)
        && lock.status == LockStatus::Blocked
        && !lock.lock_fp.is_empty()
    {
        return Ok(Resolution::NeedsAudit {
            lock_fp: lock.lock_fp,
        });
    }
    stats.runs.fetch_add(1, Ordering::Relaxed);
    let judged = Judged {
        task_id: job.task_id.clone(),
        verdict: gate_one(&*deps.gate, &job.worktree.path),
        batch_group: None,
    };
    let mut round = Round::solo(stats);
    settle(deps, job, judged, covered, &mut round).map_err(|e| e.to_string())
}

pub(crate) enum GateRetryKind {
    MergeRace,
    Transient {
        why: String,
        receipt: Option<Box<Receipt>>,
        batch_group: Option<u32>,
    },
    SlotStarvation {
        why: String,
        fast_exit: bool,
        receipt: Box<Receipt>,
        batch_group: Option<u32>,
    },
    ProofDeviceUnavailable {
        why: String,
        receipt: Box<Receipt>,
        batch_group: Option<u32>,
    },
    /// b178: a test idled out on a tree that already passed it. One retry
    /// per tree, bounded in the store, so it spends no shared budget.
    TestTimeout {
        why: String,
    },
}

pub(crate) enum Resolution {
    Settled(TaskState),
    NeedsAudit { lock_fp: String },
    NeedsPostAudit { receipt: Box<Receipt> },
    Failed(Box<FailureSignal>),
    Retry(GateRetryKind),
}

/// State shared by the tasks of one gate round.
pub(crate) struct Round<'a> {
    /// Gated integration trees of this round. `Group::base` tracks the covered
    /// base along a group's merge chain and clears once the chain breaks.
    pub groups: HashMap<u32, Group>,
    pub gate_runs: &'a AtomicU32,
    /// Non-blocking warnings reported to `aaf run`.
    pub warnings: &'a Mutex<Vec<String>>,
}

impl<'a> Round<'a> {
    fn solo(stats: &'a GateStats) -> Self {
        Self {
            groups: HashMap::new(),
            gate_runs: &stats.runs,
            warnings: &stats.warnings,
        }
    }
}

pub(crate) fn settle(
    deps: &Deps,
    job: &GateJob,
    judged: Judged,
    covered_base: Option<String>,
    round: &mut Round<'_>,
) -> PortResult<Resolution> {
    let task = deps.store.get_task(&job.task_id)?;
    let blocked = |why: String| -> PortResult<Resolution> {
        unblock::block_untried(deps, &task.id, &why)?;
        Ok(Resolution::Settled(TaskState::Blocked))
    };
    let emit_gate = |receipt: &Receipt| {
        deps.emit(
            EventKind::GateResult,
            &task.id,
            gate_payload(deps, &job.worktree.path, receipt, judged.batch_group),
        )
    };
    if let Verdict::Clear(receipt) | Verdict::Red(receipt) | Verdict::Unverified(receipt) =
        &judged.verdict
    {
        test_timeout::record_passes(&*deps.store, &task.id, receipt)?;
    }
    match judged.verdict {
        Verdict::Clear(receipt) => {
            if deps.settings.repo.proof.required {
                ladder::clear_proof_device_pause(&*deps.store, &deps.settings.repo_root)?;
            }
            let needs_audit = post_audit::needs_post_gate_audit(deps, job, &receipt);
            if !(needs_audit && already_emitted_clear_gate(deps, &task.id, &receipt)) {
                emit_gate(&receipt)?;
            }
            emit_verified_proof_event_if_present(deps, &task.id, &job.worktree.path, &receipt)?;
            if needs_audit {
                return Ok(Resolution::NeedsPostAudit {
                    receipt: Box::new(receipt),
                });
            }
            super::memory_distill::on_clear(deps, &task);
            let gated_in = judged.batch_group.and_then(|id| round.groups.get(&id));
            if let Some(why) = crate::proof::verified_proof_needs_human_reason(
                &job.worktree.path,
                &deps.settings.data_dir,
                &deps.settings.repo.proof,
                &receipt.tree_fp,
            ) {
                deps.store.append_context_note(&task.id, &why, deps.now())?;
                return match super::full_gate::land_for(deps, &task) {
                    LandMode::Pr | LandMode::PrMerge => {
                        open_pr(deps, job, &task, &receipt, gated_in, round.warnings)
                    }
                    LandMode::Auto | LandMode::Branch => {
                        deps.move_to(&task.id, TaskState::Review, None, &why)?;
                        unblock::root_succeeded(deps, &task)?;
                        Ok(Resolution::Settled(TaskState::Review))
                    }
                };
            }
            match super::full_gate::land_for(deps, &task) {
                LandMode::Branch => land_branch(deps, job, &task),
                LandMode::Pr => open_pr(deps, job, &task, &receipt, gated_in, round.warnings),
                LandMode::PrMerge => {
                    land_pr_merge(deps, job, &task, &receipt, gated_in, round.warnings)
                }
                LandMode::Auto => merge(
                    deps,
                    job,
                    &task,
                    &receipt,
                    judged.batch_group,
                    covered_base,
                    round,
                ),
            }
        }
        Verdict::Red(receipt) => {
            if is_transient_slot_starvation(&receipt) {
                let why = receipt.reasons.join("; ");
                let fast_exit = is_fast_slot_exit(&receipt);
                return Ok(Resolution::Retry(GateRetryKind::SlotStarvation {
                    why,
                    fast_exit,
                    receipt: Box::new(receipt),
                    batch_group: judged.batch_group,
                }));
            }
            if is_disk_full_red(&receipt) && super::disk_pause::host_disk_low(deps) {
                // b178: the machine's failure, not the change's: no rework
                // turn; an infra block that wakes back to Gating. The text
                // alone is not enough (review P1-1): the host disk must be
                // low too, or a red test printing the phrase would skip
                // rework.
                emit_gate(&receipt)?;
                let why = format!(
                    "the gate ran out of disk (No space left on device): {}",
                    receipt.reasons.join("; ")
                );
                super::infra_retry::block_machine_failure(deps, &task.id, &why)?;
                return Ok(Resolution::Settled(TaskState::Blocked));
            }
            // b178: a test that idled out on a tree that already passed it
            // gets one more gate run before the ladder sees it (solo only:
            // a batch's tree is not the task's).
            let mut flaky_timeout = None;
            if judged.batch_group.is_none() {
                match test_timeout::judge(&*deps.store, &task.id, &receipt)? {
                    Some(test_timeout::TestTimeout::Retry) => {
                        let why = format!(
                            "a test idled out on a tree that already passed it: {}",
                            receipt.reasons.join("; ")
                        );
                        return Ok(Resolution::Retry(GateRetryKind::TestTimeout { why }));
                    }
                    Some(test_timeout::TestTimeout::Flaky { passes }) => {
                        flaky_timeout = Some(passes);
                    }
                    None => {}
                }
            }
            let has_host_auto = has_host_proof_automation(&deps.settings.repo.proof);
            if is_proof_only_block(&receipt)
                && has_host_auto
                && crate::proof::classify_proof_env_block(&receipt.reasons)
                    == Some(crate::proof::ProofBlockKind::DeviceUnavailable)
            {
                ladder::pause_proof_device(&*deps.store, &deps.settings.repo_root, deps.now())?;
                let why = crate::proof::proof_only_block_message(&receipt.reasons, true)
                    .unwrap_or_else(|| receipt.reasons.join("; "));
                return Ok(Resolution::Retry(GateRetryKind::ProofDeviceUnavailable {
                    why,
                    receipt: Box::new(receipt),
                    batch_group: judged.batch_group,
                }));
            }
            emit_gate(&receipt)?;
            if is_proof_only_block(&receipt)
                && let Some(msg) =
                    crate::proof::proof_only_block_message(&receipt.reasons, has_host_auto)
            {
                return blocked(msg);
            }
            let mut signal = FailureSignal::empty();
            signal.timed_out_after_passes = flaky_timeout;
            signal.gate = Some(receipt);
            let digest = failure_digest(&signal);
            let rerun_eligible = judged.batch_group.is_none()
                && signal.gate.as_ref().is_some_and(is_pure_test_failure)
                && !ladder::tried(&task, UnblockTier::T2Mechanical, &digest);
            if rerun_eligible && let Some(receipt) = signal.gate.as_ref() {
                match deps.gate.rerun_failed_test(&job.worktree.path, receipt) {
                    Ok(rerun) => signal.test_rerun = rerun,
                    Err(err) => push_warning(
                        round.warnings,
                        format!("flaky test rerun skipped for {}: {err}", task.id),
                    ),
                }
            }
            Ok(Resolution::Failed(Box::new(signal)))
        }
        Verdict::Unverified(receipt) => {
            if is_tree_changed_unverified(&receipt) {
                emit_gate(&receipt)?;
                return tree_changed_failure(deps, &task.id, &job.worktree.path, receipt);
            }
            if is_transient_oracle(&receipt) {
                let why = format!("the gate could not verify: {}", receipt.reasons.join("; "));
                return Ok(Resolution::Retry(GateRetryKind::Transient {
                    why,
                    receipt: Some(Box::new(receipt)),
                    batch_group: judged.batch_group,
                }));
            }
            emit_gate(&receipt)?;
            blocked(format!(
                "the gate could not verify: {}",
                receipt.reasons.join("; ")
            ))
        }
        Verdict::Error(error) => {
            if !is_config_error(&error) {
                return Ok(Resolution::Retry(GateRetryKind::Transient {
                    why: format!("the gate could not run: {error}"),
                    receipt: None,
                    batch_group: judged.batch_group,
                }));
            }
            blocked(format!("the gate could not run: {error}"))
        }
    }
}

#[cfg(test)]
#[path = "finish_tests.rs"]
mod tests;
