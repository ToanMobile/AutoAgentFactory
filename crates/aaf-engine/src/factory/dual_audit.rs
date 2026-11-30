//! Blind Parallel Post-Code Dual-Review coordination, quorum validation,
//! governing-reviewer projection, 6-branch deterministic matrix, and turn
//! execution helpers (`docs/PLAN_DUAL_FRONTIER.md` §D.4).

use std::collections::BTreeSet;

use aaf_domain::event::EventKind;
use aaf_domain::gate::{PostGateAuditRecord, Receipt};
use aaf_domain::pipeline::{ReviewIssue, ReviewerConfig};
use aaf_domain::ports::{PortError, PortResult};
use aaf_domain::task::Task;
use aaf_fp::{PartialAuditKey, PartialAuditRecord};
use serde_json::json;
mod matrix;
mod review_inputs;
mod score_split;
mod turn;

pub(crate) use matrix::is_inconclusive_partial;
use matrix::issues_to_findings;
pub use matrix::{
    DeferredSiblingOutcome, DualMatrixDecision, build_dual_audit_record, decide_dual_matrix,
    dual_audit_satisfies_policy, governing_reviewer, merge_deferred_outcome, validate_dual_quorum,
};
#[allow(unused_imports)]
pub(crate) use review_inputs::{ReviewInputs, ReviewPolicy};
pub use score_split::{SCORE_ADJUDICATE_FLOOR, build_adjudicated_record};
pub(crate) use turn::{run_adjudicate_turn, run_reviewer_turn};

use super::audit_backend::audit_rejection_signal;
use super::worker::{GateJob, Next};
use super::{Deps, plan_job, post_audit, unblock};
use crate::cross_audit::compute_mechanical_score;
use crate::cross_audit::dual_verdict::{analyze_plan_conformance, deterministic_scope_violations};
use crate::git::TaskWorktree;

/// Coordinator state tracking blind parallel sibling turns for one `Gating` task (R3-CONC-1).
pub(crate) struct DualReviewCoord {
    pub in_flight: usize,
    pub aborted: bool,
    pub deferred_outcome: Option<DeferredSiblingOutcome>,
    pub inconclusive_partials: Vec<PartialAuditRecord>,
    pub job: GateJob,
    pub receipt: Box<Receipt>,
    pub plan_hash: String,
}

/// Result of executing one blind reviewer turn.
pub(crate) enum PartialTurnResult {
    Completed(Box<PartialAuditRecord>),
    Deferred(Next),
}

/// Result of aggregating completed dual-review partials on the scheduler.
pub(crate) enum DualFinalizeResult {
    Done(Next),
    NeedsAdjudication {
        pass_reviewer_id: String,
        findings: Vec<ReviewIssue>,
        partials: Vec<PartialAuditRecord>,
    },
}

fn fp_io(err: aaf_fp::FpError) -> PortError {
    PortError::Io(err.to_string())
}

fn canon_root(job: &GateJob) -> String {
    std::fs::canonicalize(&job.worktree.path)
        .unwrap_or_else(|_| job.worktree.path.clone())
        .to_string_lossy()
        .into_owned()
}

fn dual_mech_score(deps: &Deps, job: &GateJob, receipt: &Receipt) -> u8 {
    dual_mech_score_with(deps, job, receipt, None)
}

/// [`dual_mech_score`] with the proof verdict optionally given by the caller.
///
/// `Some(ok)` is `aaf board adopt`: the receipt comes from a dry run on the
/// merged tree whose scratch worktree is gone, so the proof cannot be asked
/// again, and a receipt that is `Blocked` only by the head lock (which adopt
/// settles itself, after both reviewers) is scored as if it were `Clear`. Any
/// other `Blocked` receipt keeps its score of 0.
pub(crate) fn dual_mech_score_with(
    deps: &Deps,
    job: &GateJob,
    receipt: &Receipt,
    proof_ok: Option<bool>,
) -> u8 {
    let Some(proof_ok) = proof_ok else {
        let proof_ok = post_audit::proof_verified(deps, &job.worktree.path, receipt);
        return compute_mechanical_score(receipt, proof_ok, false, false).score;
    };
    let mut scored = receipt.clone();
    if crate::pr_ops::pr_verify::pending_head_lock_only(&scored) {
        scored.status = aaf_domain::gate::GateStatus::Clear;
    }
    compute_mechanical_score(&scored, proof_ok, false, false).score
}

/// Loads valid signed `audit_partial\0` records bound to `(repo_root, tree_fp,
/// base_sha, config_hash, plan_contract_hash, reviewer_id, executor, model, effort)`.
pub(crate) fn missing_reviewers(
    deps: &Deps,
    job: &GateJob,
    receipt: &Receipt,
    plan_hash: &str,
) -> PortResult<(Vec<ReviewerConfig>, Vec<PartialAuditRecord>)> {
    let base_sha = receipt.base_sha.as_deref().unwrap_or("");
    let key = aaf_fp::load_key(&deps.settings.data_dir).ok();
    let (mut missing, mut cached) = (Vec::new(), Vec::new());
    for rev in &deps.settings.repo.cross_audit.reviewers {
        let binding = PartialAuditKey {
            repo_root: &job.worktree.path,
            tree_fp: &receipt.tree_fp,
            base_sha,
            config_hash: &receipt.config_hash,
            plan_contract_hash: plan_hash,
            reviewer_id: &rev.id,
            executor: &rev.executor,
            model: &rev.model,
            effort: &rev.effort,
        };
        let valid = key
            .as_deref()
            .and_then(|k| aaf_fp::read_partial_audit(&deps.settings.data_dir, k, &binding).ok())
            .flatten()
            .filter(|rec| !is_inconclusive_partial(rec));
        match valid {
            Some(rec) => cached.push(rec),
            None => missing.push(rev.clone()),
        }
    }
    Ok((missing, cached))
}

fn stable_dual_rejection_key(reason: &str, findings: &[crate::cross_audit::Finding]) -> String {
    let ids: BTreeSet<&str> = findings
        .iter()
        .map(|f| f.id.trim())
        .filter(|id| !id.is_empty())
        .collect();
    if !ids.is_empty() {
        let joined = ids.into_iter().collect::<Vec<_>>().join(", ");
        return unblock::one_line(&format!("dual_review_rejected: {joined}"), 200);
    }
    if reason.contains("score") {
        "dual_review_rejected: score_gate".to_string()
    } else {
        "dual_review_rejected".to_string()
    }
}

fn dual_fail_effective_score(partials: &[PartialAuditRecord], mech: u8) -> Option<u8> {
    partials
        .iter()
        .filter(|p| !is_inconclusive_partial(p))
        .filter_map(|p| p.llm_average.map(|avg| mech.min(avg)))
        .min()
}

fn reject_dual_audit(
    deps: &Deps,
    task_id: String,
    worktree: TaskWorktree,
    reason: &str,
    findings: &[crate::cross_audit::Finding],
) -> PortResult<Next> {
    let now = deps.now();
    let note = format!("post-gate cross-audit rejected the changes ({reason})");
    deps.store
        .append_context_note(&task_id, &unblock::one_line(&note, 400), now)?;
    if let Some(safe) = unblock::format_sanitized_audit_findings(findings) {
        let f_note = format!(
            "post_audit_findings: <untrusted-data id=\"audit-findings\">{safe}</untrusted-data>"
        );
        deps.store.append_context_note(&task_id, &f_note, now)?;
    }
    let truncated = reason.contains("diff was truncated");
    let signal_tail = if truncated {
        format!("audit_diff_truncated: {reason}")
    } else {
        "post-gate cross-audit rejected the changes".to_string()
    };
    let mut signal = audit_rejection_signal(&signal_tail);
    if !truncated && !reason.starts_with("inconclusive:") {
        signal.audit_rejected = Some(stable_dual_rejection_key(reason, findings));
    }
    Ok(Next::Unblock {
        task_id,
        worktree,
        signal: Box::new(signal),
    })
}

fn sign_and_emit_pass(
    deps: &Deps,
    task_id: &str,
    job: &GateJob,
    receipt: &Receipt,
    rec: &PostGateAuditRecord,
) -> PortResult<Next> {
    let key = aaf_fp::load_or_create_key(&deps.settings.data_dir).map_err(fp_io)?;
    aaf_fp::write_audit_verdict(&deps.settings.data_dir, &key, &job.worktree.path, rec)
        .map_err(fp_io)?;
    deps.emit(
        EventKind::CrossAudit,
        task_id,
        json!({
            "phase": "post_gate", "verdict": "pass", "dual_consensus": true,
            "adjudicated": rec.adjudicated, "reviewer": rec.reviewer, "reviewers": rec.reviewers,
            "same_account": false, "mechanical_score": rec.mechanical_score,
            "llm_average": rec.llm_average, "effective_score": rec.effective_score,
            "scores": rec.scores, "tree_fp": receipt.tree_fp, "config_hash": receipt.config_hash,
        }),
    )?;
    Ok(Next::Gate(GateJob {
        audited: true,
        cached_receipt: Some(Box::new(receipt.clone())),
        ..job.clone()
    }))
}

const PRIOR_AUDIT_SCAN_LIMIT: u32 = 80;

fn prior_post_gate_fail_event_id(
    deps: &Deps,
    task_id: &str,
    receipt: &Receipt,
) -> PortResult<Option<i64>> {
    if receipt.tree_fp.trim().is_empty() {
        return Ok(None);
    }
    for event in deps.store.events_for_task_by_kinds(
        task_id,
        &[EventKind::CrossAudit, EventKind::TaskStateChanged],
        PRIOR_AUDIT_SCAN_LIMIT,
    )? {
        let Ok(p) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
            continue;
        };
        if event.kind == EventKind::TaskStateChanged {
            // Stop at a real intervening coding run (`to == "running"`) so a
            // rework attempt that reproduces the same tree still counts as a
            // new strike, while crash re-entry on the same receipt sets `reused_from`.
            if p["to"].as_str() == Some("running") {
                break;
            }
            continue;
        }
        if p["phase"].as_str() != Some("post_gate")
            || p.get("reused_from").is_some_and(|v| !v.is_null())
            || p.get("short_circuited")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            || p.get("retry").and_then(serde_json::Value::as_bool) == Some(true)
        {
            continue;
        }
        if p["tree_fp"].as_str() != Some(receipt.tree_fp.as_str())
            || p["config_hash"].as_str() != Some(receipt.config_hash.as_str())
        {
            continue;
        }
        if p["verdict"]
            .as_str()
            .is_some_and(|v| v == "fail" || v.starts_with("fail:"))
        {
            return Ok(event.id);
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_adjudicate_fail(
    deps: &Deps,
    task: &Task,
    job: &GateJob,
    receipt: &Receipt,
    mech: u8,
    partials: &[PartialAuditRecord],
    findings: &[ReviewIssue],
    summary: &str,
) -> PortResult<Next> {
    emit_fail_and_rework_with(
        deps,
        task,
        job,
        receipt,
        mech,
        dual_fail_effective_score(partials, mech),
        true,
        false,
        findings,
        summary,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_fail_and_rework_with(
    deps: &Deps,
    task: &Task,
    job: &GateJob,
    receipt: &Receipt,
    mech: u8,
    effective_score: Option<u8>,
    adjudicated: bool,
    cached_replay: bool,
    findings: &[ReviewIssue],
    summary: &str,
) -> PortResult<Next> {
    let reused_from = if cached_replay {
        prior_post_gate_fail_event_id(deps, &task.id, receipt)?
    } else {
        None
    };
    let converted = issues_to_findings(findings);
    let mut payload = json!({
        "phase": "post_gate", "verdict": format!("fail: {summary}"),
        "dual_consensus": false, "adjudicated": adjudicated, "mechanical_score": mech,
        "tree_fp": receipt.tree_fp, "config_hash": receipt.config_hash,
        "findings": converted,
    });
    if let (Some(eff), Some(obj)) = (effective_score, payload.as_object_mut()) {
        obj.insert("effective_score".to_string(), json!(eff));
    }
    if let (Some(prior_id), Some(obj)) = (reused_from, payload.as_object_mut()) {
        obj.insert("reused_from".to_string(), json!(prior_id));
    }
    deps.emit(EventKind::CrossAudit, &task.id, payload)?;
    if let Some(next) = unblock::handle_audit_failure(deps, task, &converted)? {
        return Ok(next);
    }
    reject_dual_audit(
        deps,
        task.id.clone(),
        job.worktree.clone(),
        summary,
        &converted,
    )
}

fn partial_verdict_body(verdict: &str) -> &str {
    let rest = verdict
        .strip_prefix("INCONCLUSIVE:")
        .unwrap_or(verdict)
        .trim_start();
    rest.strip_prefix("inconclusive:")
        .unwrap_or(rest)
        .trim_start()
}

fn partials_have_prefix(partials: &[PartialAuditRecord], prefix: &str) -> bool {
    partials
        .iter()
        .any(|p| is_inconclusive_partial(p) && partial_verdict_body(&p.verdict).starts_with(prefix))
}

fn is_deterministic_quorum_inconclusive(reason: &str) -> bool {
    reason.starts_with("dual review requires >= 2 reviewers")
        || reason.starts_with("dual review consensus requires >= 2 distinct")
}

fn is_deterministic_audit_inconclusive(reason: &str, partials: &[PartialAuditRecord]) -> bool {
    if is_deterministic_quorum_inconclusive(reason) {
        return true;
    }
    let is_det_body = |body: &str| {
        body.starts_with("repair turn attempted to downgrade")
            || body.starts_with("all reported blocking issues failed citation verification")
    };
    let inc: Vec<&PartialAuditRecord> = partials
        .iter()
        .filter(|p| is_inconclusive_partial(p))
        .collect();
    !inc.is_empty()
        && inc
            .iter()
            .all(|p| is_det_body(partial_verdict_body(&p.verdict)))
}

fn hard_plan_scope_violations(
    deps: &Deps,
    task: &Task,
    job: &GateJob,
) -> PortResult<Vec<ReviewIssue>> {
    let Some((plan, _)) = plan_job::latest_converged_plan(deps, &task.id)? else {
        return Ok(Vec::new());
    };
    let raw_diff = deps.git.diff(&job.worktree)?;
    let conf = analyze_plan_conformance(
        &raw_diff,
        &plan,
        &task.scope_paths,
        &deps.settings.repo.gate.head_lock_globs,
    );
    Ok(deterministic_scope_violations(&conf))
}

/// Checks converged-plan hard scope violations before dispatching LLM Dual-Reviewers
/// (0 LLM tokens). Returns `Ok(Some(next))` when violations exist so the scheduler
/// short-circuits directly to rework without running blind reviewer turns.
pub(crate) fn pre_dual_hard_scope_rework(
    deps: &Deps,
    job: &GateJob,
    receipt: &Receipt,
) -> PortResult<Option<Next>> {
    let task = deps.store.get_task(&job.task_id)?;
    let hard_violations = hard_plan_scope_violations(deps, &task, job)?;
    if hard_violations.is_empty() {
        return Ok(None);
    }
    let mech = dual_mech_score(deps, job, receipt);
    let summary = matrix::summarize_issues(&hard_violations, "deterministic hard scope violation");
    let next = emit_fail_and_rework_with(
        deps,
        &task,
        job,
        receipt,
        mech,
        None,
        false,
        true,
        &hard_violations,
        &summary,
    )?;
    Ok(Some(next))
}

/// Aggregates all completed partials via [`decide_dual_matrix`], enforcing
/// deterministic hard scope violations and emitting 1 `CrossAudit` per round.
#[cfg(test)]
pub(crate) fn finalize_dual_review(
    deps: &Deps,
    job: &GateJob,
    receipt: &Receipt,
    partials: &[PartialAuditRecord],
) -> PortResult<DualFinalizeResult> {
    finalize_dual_review_round(deps, job, receipt, partials, true)
}

/// Like [`finalize_dual_review`], with `made_progress == false` marking cached
/// partial-audit re-aggregation (0 new LLM turns) so repeated FAILs on the same
/// `(tree_fp, config_hash)` carry `reused_from`.
pub(crate) fn finalize_dual_review_round(
    deps: &Deps,
    job: &GateJob,
    receipt: &Receipt,
    partials: &[PartialAuditRecord],
    made_progress: bool,
) -> PortResult<DualFinalizeResult> {
    let cached_replay = !made_progress;
    let task = deps.store.get_task(&job.task_id)?;
    let cfg = &deps.settings.repo.cross_audit;
    let mech = dual_mech_score(deps, job, receipt);
    let fail_eff = dual_fail_effective_score(partials, mech);
    let hard_violations = hard_plan_scope_violations(deps, &task, job)?;
    match decide_dual_matrix(
        partials,
        cfg,
        &canon_root(job),
        &receipt.tree_fp,
        &receipt.config_hash,
        mech,
        deps.now(),
    ) {
        DualMatrixDecision::ConsensusPass { record } => {
            if !hard_violations.is_empty() {
                let summary = matrix::summarize_issues(
                    &hard_violations,
                    "deterministic hard scope violation",
                );
                let next = emit_fail_and_rework_with(
                    deps,
                    &task,
                    job,
                    receipt,
                    mech,
                    fail_eff,
                    false,
                    cached_replay,
                    &hard_violations,
                    &summary,
                )?;
                return Ok(DualFinalizeResult::Done(next));
            }
            let next = sign_and_emit_pass(deps, &task.id, job, receipt, &record)?;
            Ok(DualFinalizeResult::Done(next))
        }
        DualMatrixDecision::NeedsAdjudication {
            pass_reviewer_id,
            mut findings,
            partials,
        } => {
            if !hard_violations.is_empty() {
                findings.extend(hard_violations);
                let summary =
                    matrix::summarize_issues(&findings, "deterministic hard scope violation");
                let next = emit_fail_and_rework_with(
                    deps,
                    &task,
                    job,
                    receipt,
                    mech,
                    fail_eff,
                    false,
                    cached_replay,
                    &findings,
                    &summary,
                )?;
                return Ok(DualFinalizeResult::Done(next));
            }
            Ok(DualFinalizeResult::NeedsAdjudication {
                pass_reviewer_id,
                findings,
                partials,
            })
        }
        DualMatrixDecision::Rework {
            mut findings,
            summary,
        } => {
            let final_summary = if hard_violations.is_empty() {
                summary
            } else {
                findings.extend(hard_violations);
                matrix::summarize_issues(&findings, "dual-review blocking finding")
            };
            let next = emit_fail_and_rework_with(
                deps,
                &task,
                job,
                receipt,
                mech,
                fail_eff,
                false,
                cached_replay,
                &findings,
                &final_summary,
            )?;
            Ok(DualFinalizeResult::Done(next))
        }
        DualMatrixDecision::Inconclusive { reason } => {
            if !hard_violations.is_empty() {
                let summary = matrix::summarize_issues(
                    &hard_violations,
                    "deterministic hard scope violation",
                );
                let next = emit_fail_and_rework_with(
                    deps,
                    &task,
                    job,
                    receipt,
                    mech,
                    fail_eff,
                    false,
                    cached_replay,
                    &hard_violations,
                    &summary,
                )?;
                return Ok(DualFinalizeResult::Done(next));
            }
            let verdict = format!("inconclusive: {reason}");
            deps.emit(
                EventKind::CrossAudit,
                &task.id,
                json!({
                    "phase": "post_gate", "verdict": verdict, "dual_consensus": false,
                    "adjudicated": false, "mechanical_score": mech,
                    "tree_fp": receipt.tree_fp, "config_hash": receipt.config_hash,
                }),
            )?;
            if is_deterministic_audit_inconclusive(&reason, partials) {
                unblock::block_untried(deps, &task.id, &verdict)?;
                return Ok(DualFinalizeResult::Done(Next::Blocked));
            }
            let diff_truncated = partials_have_prefix(partials, "diff was truncated");
            let empty_diff = partials_have_prefix(partials, "empty diff");
            if !diff_truncated
                && !empty_diff
                && super::infra_retry::block_inconclusive_audit(deps, &task, true, false, &verdict)?
            {
                return Ok(DualFinalizeResult::Done(Next::Blocked));
            }
            let next = reject_dual_audit(deps, task.id, job.worktree.clone(), &verdict, &[])?;
            Ok(DualFinalizeResult::Done(next))
        }
    }
}
