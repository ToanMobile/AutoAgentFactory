//! Multi-challenger issue namespacing, deduplication merging, and critique
//! combination helpers for Tri-Party Plan Debate.

use aaf_domain::pipeline::{
    IssueSeverity, PlanCritique, PlanCritiqueVerdict, ResolvedStatus, ReviewIssue,
};

pub(super) fn namespaced_issue_id(cid: &str, raw_id: &str, multi: bool) -> String {
    let trimmed = raw_id.trim();
    if !multi || trimmed.is_empty() {
        return trimmed.to_string();
    }
    let prefix = format!("{cid}:");
    if trimmed.starts_with(&prefix) {
        trimmed.to_string()
    } else {
        format!("{prefix}{trimmed}")
    }
}

pub(super) fn merge_duplicate_issue(existing: &mut ReviewIssue, incoming: &ReviewIssue, cid: &str) {
    if incoming.severity < existing.severity {
        existing.severity = incoming.severity;
    }
    let inc_desc = incoming.description.trim();
    if !inc_desc.is_empty() && !existing.description.contains(inc_desc) {
        if existing.description.trim().is_empty() {
            existing.description = format!("[{cid}] {inc_desc}");
        } else {
            existing.description = format!("{} | [{cid}] {inc_desc}", existing.description.trim());
        }
    }
    let inc_fix = incoming.proposed_fix.trim();
    if !inc_fix.is_empty() && !existing.proposed_fix.contains(inc_fix) {
        if existing.proposed_fix.trim().is_empty() {
            existing.proposed_fix = inc_fix.to_string();
        } else {
            existing.proposed_fix = format!("{} | {inc_fix}", existing.proposed_fix.trim());
        }
    }
}

/// Combines multiple parallel Challengers' critiques into one compact
/// [`PlanCritique`] for persistence and Author delta revision.
pub fn merge_critiques(
    critiques: &[(&str, &PlanCritique)],
    dedup_issues: &[ReviewIssue],
) -> PlanCritique {
    if let [(_, single)] = critiques {
        return (*single).clone();
    }
    let mut checklist = Vec::new();
    let mut resolved = Vec::new();
    for (cid, critique) in critiques {
        for item in &critique.checklist {
            let mut c = item.clone();
            if !c.pass {
                c.evidence = format!("[{cid}] {}", c.evidence.trim());
            }
            checklist.push(c);
        }
        for res in &critique.resolved_from_previous {
            let mut r = res.clone();
            if r.status == ResolvedStatus::Upheld {
                r.reason = format!("[{cid}] {}", r.reason.trim());
            }
            resolved.push(r);
        }
    }
    let verdict = if critiques
        .iter()
        .any(|(_, c)| c.verdict == PlanCritiqueVerdict::NeedsHuman)
    {
        PlanCritiqueVerdict::NeedsHuman
    } else if !critiques.is_empty()
        && critiques
            .iter()
            .all(|(_, c)| c.verdict == PlanCritiqueVerdict::Converged)
    {
        PlanCritiqueVerdict::Converged
    } else {
        PlanCritiqueVerdict::Revise
    };
    // When no verified P0/P1 issues remain, carry only P2 advisory notes so
    // dropped/invalid P0/P1 locations are never reintroduced to the Author.
    let issues = if dedup_issues.is_empty() {
        critiques
            .iter()
            .flat_map(|(_, c)| c.issues.iter())
            .filter(|i| i.severity == IssueSeverity::P2)
            .take(5)
            .cloned()
            .collect()
    } else {
        dedup_issues.to_vec()
    };
    let needs_human_question = critiques
        .iter()
        .filter(|(_, c)| c.verdict == PlanCritiqueVerdict::NeedsHuman)
        .find_map(|(_, c)| {
            c.needs_human_question
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_string)
        });
    PlanCritique {
        checklist,
        resolved_from_previous: resolved,
        issues,
        verdict,
        needs_human_question,
    }
}
