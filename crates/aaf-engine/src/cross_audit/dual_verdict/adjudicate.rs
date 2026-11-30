//! Cross-Adjudication evaluation (Branch 4): fail-closed `CONCUR`, conservative
//! `P0`, non-rebuttable deterministic `SCOPE-HARD-*` violations, and verified
//! `file:line` citations for `P1` rebuttals.

use std::collections::HashMap;
use std::{fs, path::Path};

use aaf_domain::pipeline::{AdjudicateDecision, AdjudicateVerdict, IssueSeverity, ReviewIssue};
use aaf_domain::prompt_fence::normalize_repo_path;
use serde::Deserialize;

use super::{AdjudicationResult, SCOPE_HARD_PREFIX, extract_json};
use crate::cross_audit::diff_hunks::{
    DiffHunks, evidence_in_diff, extract_citations, parse_diff_hunks_with_truncation,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdjudicate {
    verdicts: Vec<AdjudicateVerdict>,
}

fn verify_rebut_citation(evidence: &str, hunks: &DiffHunks, repo_root: &Path) -> bool {
    if evidence_in_diff(evidence, hunks) {
        return true;
    }
    let Ok(root) = fs::canonicalize(repo_root) else {
        return false;
    };
    extract_citations(evidence).iter().any(|c| {
        let p = c.path.as_str();
        [
            Some(p),
            p.strip_prefix("./"),
            p.strip_prefix("a/"),
            p.strip_prefix("b/"),
        ]
        .into_iter()
        .flatten()
        .any(|cand| {
            let Ok(norm) = normalize_repo_path(cand) else {
                return false;
            };
            let Ok(file) = fs::canonicalize(repo_root.join(norm)) else {
                return false;
            };
            file.starts_with(&root)
                && file.is_file()
                && fs::read_to_string(file).is_ok_and(|s| {
                    c.start >= 1 && c.end >= c.start && (c.end as usize) <= s.lines().count()
                })
        })
    })
}

/// Evaluates one Cross-Adjudication turn (fail-closed `CONCUR`, conservative `P0`,
/// non-rebuttable deterministic `SCOPE-HARD-*`).
pub fn evaluate_adjudication(
    raw: &str,
    original_issues: &[ReviewIssue],
    diff: &str,
    repo_root: &Path,
) -> AdjudicationResult {
    let parsed: RawAdjudicate = match extract_json(raw, "adjudication") {
        Ok(v) => v,
        Err(e) => {
            return AdjudicationResult {
                surviving_issues: original_issues.to_vec(),
                dropped_p1_issues: vec![],
                upheld_reasons: vec![format!("adjudication invalid (fail-closed CONCUR): {e}")],
            };
        }
    };
    let hunks = parse_diff_hunks_with_truncation(diff, false);
    let mut by_id: HashMap<&str, Option<&AdjudicateVerdict>> = HashMap::new();
    for v in &parsed.verdicts {
        by_id
            .entry(v.issue_id.as_str())
            .and_modify(|s| *s = None)
            .or_insert(Some(v));
    }
    let (mut surviving, mut dropped, mut upheld) = (vec![], vec![], vec![]);
    for iss in original_issues {
        let v = by_id.get(iss.id.as_str()).and_then(|x| *x);
        let rebut = v.is_some_and(|x| x.decision == AdjudicateDecision::Rebut);
        let hard_scope = iss.id.starts_with(SCOPE_HARD_PREFIX);
        if iss.severity != IssueSeverity::P0
            && !hard_scope
            && rebut
            && let Some(x) = v
            && verify_rebut_citation(&x.evidence, &hunks, repo_root)
        {
            dropped.push((
                iss.clone(),
                format!("REBUT ({}): {}", x.evidence.trim(), x.reason.trim()),
            ));
            continue;
        }
        surviving.push(iss.clone());
        let why = match (iss.severity, hard_scope, v) {
            (IssueSeverity::P0, _, Some(x)) if rebut => {
                format!("P0 kept despite REBUT ({})", x.reason.trim())
            }
            (IssueSeverity::P0, _, Some(x)) => format!("P0 CONCUR ({})", x.reason.trim()),
            (IssueSeverity::P0, _, None) => "P0 kept (missing/duplicate verdict)".into(),
            (_, true, _) => "deterministic hard scope violation cannot be rebutted".into(),
            (_, false, Some(x)) if rebut => {
                format!("REBUT citation {:?} unverified (CONCUR)", x.evidence)
            }
            (_, false, Some(x)) => format!("CONCUR ({})", x.reason.trim()),
            (_, false, None) => "missing/duplicate verdict (CONCUR)".into(),
        };
        upheld.push(format!("{}: {why}", iss.id));
    }
    AdjudicationResult {
        surviving_issues: surviving,
        dropped_p1_issues: dropped,
        upheld_reasons: upheld,
    }
}

fn text_has_concur_decision(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    for key in ["\"decision\"", "decision:", "\"verdict\"", "verdict:"] {
        let mut pos = 0;
        while let Some(idx) = lower[pos..].find(key) {
            let after = &lower[pos + idx + key.len()..];
            let trimmed = after.trim_start_matches(|c: char| {
                c.is_ascii_whitespace() || matches!(c, ':' | '=' | '"' | '\'')
            });
            if trimmed.starts_with("concur")
                && trimmed
                    .as_bytes()
                    .get(6)
                    .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
            {
                return true;
            }
            pos += idx + key.len();
        }
    }
    false
}

/// Extracts top-level leaf `{ ... }` object spans from malformed JSON/text without
/// allowing sibling objects in compact JSON to bleed into each other.
fn extract_object_spans(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut spans = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => stack.push(i),
            b'}' => {
                if let Some(start) = stack.pop() {
                    let slice = &raw[start..=i];
                    if !slice[1..slice.len() - 1].contains('{') {
                        spans.push(slice);
                    }
                }
            }
            _ => {}
        }
    }
    // Unclosed trailing object (truncated JSON) — include from the last unmatched `{`.
    if let Some(&start) = stack.last() {
        let slice = &raw[start..];
        if !slice[1..].contains('{') {
            spans.push(slice);
        }
    }
    spans
}

fn segment_mentions_issue_id(segment: &str, id: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    let id_lower = id.to_ascii_lowercase();
    if id_lower.is_empty() {
        return false;
    }
    let quoted = format!("\"{id_lower}\"");
    if lower.contains(&quoted) {
        return true;
    }
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find(&id_lower) {
        let abs = pos + idx;
        let before_ok =
            abs == 0 || (!bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_');
        let after_idx = abs + id_lower.len();
        let after_ok = after_idx >= bytes.len()
            || (!bytes[after_idx].is_ascii_alphanumeric() && bytes[after_idx] != b'_');
        if before_ok && after_ok {
            return true;
        }
        pos = abs + 1;
    }
    false
}

/// Returns `true` when malformed prior adjudication text `raw` already named an
/// explicit `CONCUR` decision (quoted JSON or unquoted `decision: CONCUR`) for
/// any issue that a subsequent format-repair result `repaired` dropped via `REBUT`.
pub fn repair_downgraded_prior_concur(
    raw: &str,
    original_issues: &[ReviewIssue],
    repaired: &AdjudicationResult,
) -> bool {
    if repaired.dropped_p1_issues.is_empty() || !text_has_concur_decision(raw) {
        return false;
    }
    let dropped_ids: std::collections::HashSet<&str> = repaired
        .dropped_p1_issues
        .iter()
        .map(|(iss, _)| iss.id.as_str())
        .collect();
    let objects = extract_object_spans(raw);
    if !objects.is_empty() {
        let mut matched_any_object = false;
        for obj in &objects {
            for iss in original_issues {
                if segment_mentions_issue_id(obj, &iss.id) {
                    matched_any_object = true;
                    if dropped_ids.contains(iss.id.as_str()) && text_has_concur_decision(obj) {
                        return true;
                    }
                }
            }
        }
        if matched_any_object {
            return false;
        }
    }
    // Non-JSON / prose fallback: check per-line decisions, then fail-closed if all dropped.
    for line in raw.lines() {
        for iss in original_issues {
            if dropped_ids.contains(iss.id.as_str())
                && segment_mentions_issue_id(line, &iss.id)
                && text_has_concur_decision(line)
            {
                return true;
            }
        }
    }
    repaired.surviving_issues.is_empty()
}
