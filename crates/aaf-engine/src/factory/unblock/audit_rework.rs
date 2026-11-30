//! Automatic audit-rework routing, score-plateau stop, and finding formatting.

use std::collections::BTreeSet;

use aaf_domain::budget::BudgetCheck;
use aaf_domain::config::MAX_AUDIT_REWORKS_CAP;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::ports::PortResult;
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::super::Deps;
use super::super::rework_filter::{has_file_line_ref, is_score_finding, is_valid_rework_finding};
use super::super::worker::{Next, ensure_budget};
use super::{is_ladder_reset_event, one_line};
use crate::cross_audit::{Finding, extract_citations};

const AUDIT_FINDINGS_MAX_CHARS: usize = 4800;
const PER_FINDING_MAX_CHARS: usize = 600;

/// Neutralises any closing `</untrusted-data` tag (ASCII case-insensitive) so
/// untrusted audit findings cannot escape their wrapper block.
pub(crate) fn sanitize_untrusted_close_tag(text: &str) -> String {
    const NEEDLE: &[u8] = b"</untrusted-data";
    let (bytes, mut out, mut copied, mut at) =
        (text.as_bytes(), String::with_capacity(text.len()), 0, 0);
    while at + NEEDLE.len() <= bytes.len() {
        if bytes[at..at + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE) {
            out.push_str(&text[copied..at]);
            out.push_str("&lt;/untrusted-data");
            at += NEEDLE.len();
            copied = at;
        } else {
            at += 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

pub(crate) fn is_auto_replan_event(event: &FactoryEvent) -> bool {
    event.kind == EventKind::ReworkRequested
        && serde_json::from_str::<serde_json::Value>(&event.payload_json)
            .ok()
            .and_then(|p| p["why"].as_str().map(str::to_string))
            .as_deref()
            == Some("repeated_plan_or_scope_audit_defect")
}

fn stops_audit_epoch(event: &FactoryEvent) -> bool {
    (event.kind == EventKind::ReworkRequested && !is_auto_replan_event(event))
        || is_ladder_reset_event(event)
}

/// Counts explicit failing `CrossAudit` events for `task_id` since the latest
/// explicit `ReworkRequested` or human unblock (`Blocked -> Ready`) using a
/// filtered reverse scan so counts are never dropped past 50 events.
/// Synthetic `repeated_plan_or_scope_audit_defect` replan events do not reset it.
pub(crate) fn audit_fails_since_reset(deps: &Deps, task_id: &str) -> PortResult<u32> {
    let mut count: u32 = 0;
    let kinds = [
        EventKind::CrossAudit,
        EventKind::TaskStateChanged,
        EventKind::ReworkRequested,
    ];
    for event in deps
        .store
        .events_for_task_by_kinds(task_id, &kinds, u32::MAX)?
    {
        if stops_audit_epoch(&event) {
            break;
        }
        if event.kind == EventKind::CrossAudit
            && serde_json::from_str::<serde_json::Value>(&event.payload_json)
                .ok()
                .is_some_and(|p| {
                    p.get("reused_from").is_none_or(serde_json::Value::is_null)
                        && p["verdict"]
                            .as_str()
                            .is_some_and(|v| v == "fail" || v.starts_with("fail:"))
                })
        {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

/// True when the latest three scored post-gate audit failures since reset show
/// no score improvement across two consecutive reworks (`s_{n-2} >= s_{n-1} >= s_n`).
pub(crate) fn has_audit_score_plateau(deps: &Deps, task_id: &str) -> PortResult<bool> {
    let mut scores_rev: Vec<u64> = Vec::new();
    let kinds = [
        EventKind::CrossAudit,
        EventKind::TaskStateChanged,
        EventKind::ReworkRequested,
    ];
    for event in deps
        .store
        .events_for_task_by_kinds(task_id, &kinds, u32::MAX)?
    {
        if stops_audit_epoch(&event) {
            break;
        }
        if event.kind != EventKind::CrossAudit {
            continue;
        }
        let Ok(p) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
            continue;
        };
        if p["phase"].as_str() != Some("post_gate")
            || p.get("reused_from").is_some_and(|v| !v.is_null())
        {
            continue;
        }
        let is_fail = p["verdict"]
            .as_str()
            .is_some_and(|v| v == "fail" || v.starts_with("fail:"));
        if is_fail && let Some(score) = p["effective_score"].as_u64() {
            scores_rev.push(score);
            if scores_rev.len() >= 3 {
                break;
            }
        }
    }
    // `scores_rev` is newest-first: [s_n, s_{n-1}, s_{n-2}].
    Ok(scores_rev.len() >= 3 && scores_rev[0] <= scores_rev[1] && scores_rev[1] <= scores_rev[2])
}

pub(crate) fn format_sanitized_audit_findings(findings: &[Finding]) -> Option<String> {
    let raw = findings
        .iter()
        .filter(|f| is_valid_rework_finding(f))
        .map(|f| {
            let ev = f.evidence.trim();
            let entry = if ev.is_empty() || super::super::rework_filter::is_score_finding(&f.id) {
                format!("{}: {} ({ev})", f.id, f.question)
            } else {
                format!("{}: {ev} — {}", f.id, f.question)
            };
            one_line(&entry, PER_FINDING_MAX_CHARS)
        })
        .collect::<Vec<_>>()
        .join("; ");
    (!raw.is_empty())
        .then(|| sanitize_untrusted_close_tag(&one_line(&raw, AUDIT_FINDINGS_MAX_CHARS)))
}

fn is_plan_or_scope_defect(id: &str) -> bool {
    let u = id.trim().to_ascii_uppercase();
    u == "PLAN-SCOPE" || u == "PLAN-OMISSION" || u.starts_with("SCOPE-HARD-")
}

fn has_repeated_ac_finding(deps: &Deps, task_id: &str, findings: &[&Finding]) -> PortResult<bool> {
    let current_acs: BTreeSet<String> = findings
        .iter()
        .map(|f| f.id.trim().to_ascii_uppercase())
        .filter(|id| id.starts_with("AC-"))
        .collect();
    if current_acs.is_empty() {
        return Ok(false);
    }
    let kinds = [
        EventKind::CrossAudit,
        EventKind::TaskStateChanged,
        EventKind::ReworkRequested,
    ];
    let mut skipped_latest = false;
    for event in deps
        .store
        .events_for_task_by_kinds(task_id, &kinds, u32::MAX)?
    {
        if stops_audit_epoch(&event) {
            break;
        }
        if event.kind != EventKind::CrossAudit {
            continue;
        }
        let Ok(p) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
            continue;
        };
        if p["phase"].as_str() != Some("post_gate")
            || p.get("reused_from").is_some_and(|v| !v.is_null())
        {
            continue;
        }
        let is_fail = p["verdict"]
            .as_str()
            .is_some_and(|v| v == "fail" || v.starts_with("fail:") || v.starts_with("FAIL:"));
        if !is_fail {
            continue;
        }
        if !skipped_latest {
            skipped_latest = true;
            continue;
        }
        let prev_ids: BTreeSet<String> = event_binary_finding_keys(&p)
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        if current_acs.iter().any(|ac| prev_ids.contains(ac)) {
            return Ok(true);
        }
    }
    if let Ok(fresh) = deps.store.get_task(task_id) {
        let start = fresh
            .context_notes
            .iter()
            .rposition(|n| n.starts_with("rework:") || n.starts_with("unblocked:"))
            .map_or(0, |idx| idx + 1);
        for note in &fresh.context_notes[start..] {
            if note.starts_with("audit_rework:") {
                let upper = note.to_ascii_uppercase();
                let bytes = upper.as_bytes();
                if current_acs.iter().any(|ac| {
                    let needle = format!("{ac}:");
                    let mut pos = 0;
                    while let Some(idx) = upper[pos..].find(&needle) {
                        let abs = pos + idx;
                        let before_ok = abs == 0
                            || (!bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_');
                        if before_ok {
                            return true;
                        }
                        pos = abs + 1;
                    }
                    false
                }) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn has_auto_replan_since_reset(deps: &Deps, task_id: &str) -> PortResult<bool> {
    let kinds = [EventKind::ReworkRequested, EventKind::TaskStateChanged];
    for event in deps
        .store
        .events_for_task_by_kinds(task_id, &kinds, u32::MAX)?
    {
        if stops_audit_epoch(&event) {
            return Ok(false);
        }
        if is_auto_replan_event(&event) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn should_trigger_replan(deps: &Deps, task: &Task, findings: &[&Finding]) -> PortResult<bool> {
    if !deps.settings.repo.pipeline.plan_debate {
        return Ok(false);
    }
    if audit_fails_since_reset(deps, &task.id)? < 2 {
        return Ok(false);
    }
    let has_plan_scope = findings.iter().any(|f| is_plan_or_scope_defect(&f.id));
    if !has_plan_scope && !has_repeated_ac_finding(deps, &task.id, findings)? {
        return Ok(false);
    }
    if has_auto_replan_since_reset(deps, &task.id)? {
        return Ok(false);
    }
    Ok(super::super::plan_job::latest_converged_plan(deps, &task.id)?.is_some())
}

fn canonical_binary_finding_keys(findings: &[&Finding]) -> BTreeSet<(String, String, u32)> {
    let mut out = BTreeSet::new();
    for f in findings {
        let id = f.id.trim().to_ascii_uppercase();
        if id.is_empty() || is_score_finding(&f.id) {
            continue;
        }
        let mut cited = false;
        for c in extract_citations(&f.evidence)
            .into_iter()
            .chain(extract_citations(&f.question))
        {
            out.insert((id.clone(), c.path.to_ascii_lowercase(), c.start));
            cited = true;
        }
        if !cited {
            let loc = f
                .evidence
                .split([':', ' ', '(', ')'])
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !loc.is_empty() {
                out.insert((id, loc, 0));
            }
        }
    }
    out
}

fn event_binary_finding_keys(payload: &serde_json::Value) -> BTreeSet<(String, String, u32)> {
    if let Some(arr) = payload
        .get("findings")
        .and_then(serde_json::Value::as_array)
    {
        let parsed: Vec<Finding> = arr
            .iter()
            .filter_map(|v| serde_json::from_value::<Finding>(v.clone()).ok())
            .collect();
        if !parsed.is_empty() {
            let refs: Vec<&Finding> = parsed.iter().collect();
            return canonical_binary_finding_keys(&refs);
        }
    }
    let mut out = BTreeSet::new();
    let verdict = payload["verdict"].as_str().unwrap_or("").trim();
    let Some(rest) = verdict
        .strip_prefix("fail:")
        .or_else(|| verdict.strip_prefix("FAIL:"))
    else {
        return out;
    };
    for part in rest.split(';') {
        let mut s = part.trim();
        if s.starts_with('[')
            && let Some((_, tail)) = s.split_once(']')
        {
            s = tail.trim();
        }
        let id = s
            .split(['(', ':', ' '])
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        if id.is_empty() || is_score_finding(&id) {
            continue;
        }
        for c in extract_citations(s) {
            out.insert((id.clone(), c.path.to_ascii_lowercase(), c.start));
        }
    }
    out
}

/// True when the latest three failing `CrossAudit` events in this epoch repeat
/// the exact same non-empty set of binary `(id, file, line)` defects across
/// two consecutive rework runs (giving `implementer_escalated` one full attempt
/// before stopping early, matching [`has_audit_score_plateau`]).
pub(crate) fn has_repeated_binary_findings(
    deps: &Deps,
    task_id: &str,
    current_valid: &[&Finding],
) -> PortResult<bool> {
    let current = canonical_binary_finding_keys(current_valid);
    if current.is_empty() {
        return Ok(false);
    }
    let kinds = [
        EventKind::CrossAudit,
        EventKind::TaskStateChanged,
        EventKind::ReworkRequested,
    ];
    let mut skipped_latest = false;
    let mut saw_intervening_run = false;
    let mut identical_prior_runs: u32 = 0;
    for event in deps
        .store
        .events_for_task_by_kinds(task_id, &kinds, u32::MAX)?
    {
        if stops_audit_epoch(&event) {
            break;
        }
        if event.kind == EventKind::TaskStateChanged {
            if skipped_latest
                && serde_json::from_str::<serde_json::Value>(&event.payload_json)
                    .ok()
                    .and_then(|p| p["to"].as_str().map(str::to_string))
                    .as_deref()
                    == Some("running")
            {
                saw_intervening_run = true;
            }
            continue;
        }
        if event.kind != EventKind::CrossAudit {
            continue;
        }
        let Ok(p) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
            continue;
        };
        if p.get("reused_from").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let is_fail = p["verdict"]
            .as_str()
            .is_some_and(|v| v == "fail" || v.starts_with("fail:") || v.starts_with("FAIL:"));
        if !is_fail {
            continue;
        }
        if !skipped_latest {
            skipped_latest = true;
            continue;
        }
        if !saw_intervening_run {
            continue;
        }
        let prev = event_binary_finding_keys(&p);
        if !prev.is_empty() && prev == current {
            identical_prior_runs = identical_prior_runs.saturating_add(1);
            saw_intervening_run = false;
            if identical_prior_runs >= 2 {
                return Ok(true);
            }
        } else {
            return Ok(false);
        }
    }
    Ok(false)
}

fn is_actionless_score_only(valid: &[&Finding]) -> bool {
    !valid.is_empty()
        && valid.iter().all(|f| is_score_finding(&f.id))
        && !valid
            .iter()
            .any(|f| has_file_line_ref(&f.evidence) || has_file_line_ref(&f.question))
}

/// Automatic audit-rework routing on explicit `AuditVerdict::Fail`.
pub(crate) fn handle_audit_failure(
    deps: &Deps,
    task: &Task,
    findings: &[Finding],
) -> PortResult<Option<Next>> {
    let cap = deps
        .settings
        .repo
        .pipeline
        .max_audit_reworks
        .min(MAX_AUDIT_REWORKS_CAP);
    let fails_since_reset = audit_fails_since_reset(deps, &task.id)?;
    if cap == 0
        || fails_since_reset.saturating_sub(1) >= cap
        || has_audit_score_plateau(deps, &task.id)?
    {
        return Ok(None);
    }
    let (valid, dropped): (Vec<_>, Vec<_>) =
        findings.iter().partition(|f| is_valid_rework_finding(f));
    if !dropped.is_empty() {
        let items: Vec<_> = dropped
            .iter()
            .map(|f| {
                let reason = if f.evidence.trim().is_empty() {
                    "empty_evidence"
                } else {
                    "missing_file_line"
                };
                json!({ "id": f.id, "reason": reason })
            })
            .collect();
        deps.emit(
            EventKind::DetectorHit,
            &task.id,
            json!({ "source": "audit_rework_filter", "dropped_count": items.len(), "dropped": items }),
        )?;
    }
    // Allow 1 initial rework on score-only findings with a deduction_reason,
    // then stop early if a second consecutive failure still has zero file:line citations.
    if fails_since_reset >= 2 && is_actionless_score_only(&valid) {
        return Ok(None);
    }
    let trigger_replan = should_trigger_replan(deps, task, &valid)?;
    if !trigger_replan && has_repeated_binary_findings(deps, &task.id, &valid)? {
        return Ok(None);
    }
    let Some(safe) = (!valid.is_empty())
        .then(|| format_sanitized_audit_findings(findings))
        .flatten()
    else {
        return Ok(None);
    };
    let budget = ensure_budget(deps, &task.root_id)?;
    if matches!(
        budget.check(),
        BudgetCheck::Frozen | BudgetCheck::TokensExceeded | BudgetCheck::WallClockExceeded
    ) {
        return Ok(None);
    }
    let note =
        format!("audit_rework: <untrusted-data id=\"audit-findings\">{safe}</untrusted-data>");
    deps.store
        .append_context_note(&task.id, &note, deps.now())?;
    if trigger_replan {
        let ids: Vec<&str> = valid
            .iter()
            .filter(|f| {
                is_plan_or_scope_defect(&f.id)
                    || f.id.trim().to_ascii_uppercase().starts_with("AC-")
            })
            .map(|f| f.id.as_str())
            .take(5)
            .collect();
        let summary = one_line(&safe, 800);
        let steer_note = format!(
            "{} revise plan after repeated audit failure on {}: <untrusted-data id=\"audit-findings\">{}</untrusted-data>",
            super::super::prompt::STEER_PREFIX,
            ids.join(", "),
            summary
        );
        deps.store
            .append_context_note(&task.id, &steer_note, deps.now())?;
        deps.emit(
            EventKind::ReworkRequested,
            &task.id,
            json!({
                "why": "repeated_plan_or_scope_audit_defect",
                "findings": ids,
            }),
        )?;
    }
    deps.move_to(&task.id, TaskState::Ready, None, "audit_rework")?;
    Ok(Some(Next::Ready))
}
