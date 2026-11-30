//! Adjudication routing and policy validation for single-reviewer score-only
//! Dual-Review splits (both reviewers 0 P0 / 0 P1, one PASS, one fails only
//! `score_gate` with every criterion >= [`SCORE_ADJUDICATE_FLOOR`]).

use aaf_domain::config::CrossAuditConfig;
use aaf_domain::gate::PostGateAuditRecord;
use aaf_domain::pipeline::ReviewerVerdictRecord;
use aaf_fp::PartialAuditRecord;

use super::matrix::{
    DualMatrixDecision, build_dual_audit_record, collect_score_issues, mech_report,
};
use crate::cross_audit::evaluate_score_gate;

/// Minimum per-criterion score a score-failing reviewer must have for a
/// 0-P0/P1 split to qualify for Cross-Adjudication instead of immediate Rework.
pub const SCORE_ADJUDICATE_FLOOR: u8 = 70;

pub(super) fn all_criteria_above_floor(scores: &[aaf_domain::gate::GoldenScore]) -> bool {
    scores.len() == 7 && scores.iter().all(|s| s.score >= SCORE_ADJUDICATE_FLOOR)
}

/// Routes a single-reviewer 0-P0/P1 score-only split to `NeedsAdjudication`
/// when `cross_adjudicate` is enabled, `mechanical_score` clears `min_average_score`,
/// and every criterion on the failing side is at least [`SCORE_ADJUDICATE_FLOOR`].
pub(super) fn try_score_split_adjudication(
    pass: &[&PartialAuditRecord],
    score_fail: &[&PartialAuditRecord],
    cfg: &CrossAuditConfig,
    mechanical_score: u8,
    partials: &[PartialAuditRecord],
) -> Option<DualMatrixDecision> {
    if !cfg.cross_adjudicate
        || pass.is_empty()
        || score_fail.len() != 1
        || mechanical_score < cfg.min_average_score
        || !all_criteria_above_floor(&score_fail[0].scores)
    {
        return None;
    }
    let findings = collect_score_issues(score_fail, cfg, mechanical_score);
    (!findings.is_empty()).then(|| DualMatrixDecision::NeedsAdjudication {
        pass_reviewer_id: pass[0].reviewer_id.clone(),
        findings,
        partials: partials.to_vec(),
    })
}

/// Builds an adjudicated consensus [`PostGateAuditRecord`], keeping min-reviewer
/// projection unless the min reviewer failed `score_gate` on a rebutted score split
/// while another passing reviewer clears `score_gate` and all scores meet [`SCORE_ADJUDICATE_FLOOR`].
pub fn build_adjudicated_record(
    repo_root: &str,
    tree_fp: &str,
    config_hash: &str,
    mechanical_score: u8,
    reviewers: Vec<ReviewerVerdictRecord>,
    cfg: &CrossAuditConfig,
    now: i64,
) -> PostGateAuditRecord {
    let mut rec = build_dual_audit_record(
        repo_root,
        tree_fp,
        config_hash,
        mechanical_score,
        reviewers,
        true,
        now,
    );
    if !cfg.score_gate || rec.mechanical_score < cfg.min_average_score {
        return rec;
    }
    let mech = mech_report(rec.mechanical_score);
    let gov_ok = rec.effective_score >= cfg.min_average_score
        && evaluate_score_gate(
            &mech,
            &rec.scores,
            cfg.min_average_score,
            cfg.min_criterion_score,
        )
        .passed;
    if gov_ok {
        return rec;
    }
    let all_floor = rec.reviewers.iter().all(|r| {
        all_criteria_above_floor(&r.scores)
            && evaluate_score_gate(&mech, &r.scores, 0, 0).llm_average == r.llm_average
    });
    if !all_floor {
        return rec;
    }
    let passing = rec
        .reviewers
        .iter()
        .filter(|r| {
            let ev = evaluate_score_gate(
                &mech,
                &r.scores,
                cfg.min_average_score,
                cfg.min_criterion_score,
            );
            ev.passed && r.llm_average == ev.llm_average
        })
        .max_by_key(|r| {
            (
                r.llm_average.unwrap_or(0),
                r.scores.iter().map(|s| s.score).min().unwrap_or(0),
                r.id.as_str(),
            )
        });
    if let Some(winner) = passing {
        rec.scores = winner.scores.clone();
        rec.llm_average = winner.llm_average;
        rec.effective_score = winner
            .llm_average
            .map_or(rec.mechanical_score, |a| rec.mechanical_score.min(a));
    }
    rec
}

/// Validates `score_gate` on an adjudicated consensus [`PostGateAuditRecord`]:
/// requires `mechanical_score` and `effective_score` >= `min_average_score`,
/// every reviewer's scores valid and >= [`SCORE_ADJUDICATE_FLOOR`], and at least
/// one reviewer passing `score_gate` in full.
pub(super) fn adjudicated_scores_satisfy_policy(
    record: &PostGateAuditRecord,
    cfg: &CrossAuditConfig,
) -> bool {
    if record.mechanical_score < cfg.min_average_score
        || record.effective_score < cfg.min_average_score
    {
        return false;
    }
    let mech = mech_report(record.mechanical_score);
    let mut any_full_pass = false;
    let all_valid_floor = record.reviewers.iter().all(|r| {
        if !all_criteria_above_floor(&r.scores) {
            return false;
        }
        let full = evaluate_score_gate(
            &mech,
            &r.scores,
            cfg.min_average_score,
            cfg.min_criterion_score,
        );
        if r.llm_average != full.llm_average {
            return false;
        }
        if full.passed {
            any_full_pass = true;
        }
        true
    });
    all_valid_floor && any_full_pass
}
