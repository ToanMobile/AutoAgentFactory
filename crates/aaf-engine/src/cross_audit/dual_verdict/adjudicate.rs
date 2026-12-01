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

fn strip_line_suffix(loc: &str) -> &str {
    let trimmed = loc.trim();
    match trimmed.rsplit_once(':') {
        Some((path, rest))
            if !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b',' | b'L' | b'l')) =>
        {
            path.trim()
        }
        _ => trimmed,
    }
}

/// Fail-closed boundary check for cited repo paths in review prose.
///
/// Only whitespace and explicit ASCII / prose delimiter punctuation count as
/// valid boundaries around a cited path. Every other character — including
/// ASCII alphanumerics, `_`, `.`, `/`, `-`, and ALL non-ASCII letters,
/// combining marks (`Mn`/`Mc`/`Me` across every Unicode script such as Bengali
/// `U+09CD`, Tamil `U+0BCD`, Japanese `U+3099`, Cyrillic `U+0483`, variation
/// selectors `U+FE00..=U+FE0F`, `U+E0100..=U+E01EF`), and format/bidi controls
/// (`Cf` such as `U+00AD`, `U+200B..=U+200F`, `U+202A..=U+202E`,
/// `U+2060..=U+2069`, `U+FEFF`) — is treated as path-continuing so a substring
/// of a longer filename can never falsely satisfy a P1 rebuttal.
fn is_path_boundary_char(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '|'
                | '='
                | '+'
                | '*'
                | '&'
                | '^'
                | '%'
                | '$'
                | '#'
                | '@'
                | '~'
                | '\\'
                | '—'
                | '–'
                | '…'
                | '‘'
                | '’'
                | '“'
                | '”'
                | '«'
                | '»'
                | '、'
                | '。'
                | '，'
                | '：'
                | '；'
                | '（'
                | '）'
                | '【'
                | '】'
                | '「'
                | '」'
                | '『'
                | '』'
        )
}

fn is_before_path_boundary(haystack: &str, start: usize) -> bool {
    haystack[..start]
        .chars()
        .next_back()
        .is_none_or(is_path_boundary_char)
}

fn is_after_path_boundary(haystack: &str, end: usize) -> bool {
    let mut chars = haystack[end..].chars();
    match chars.next() {
        None => true,
        Some('.') => chars.next().is_none_or(is_path_boundary_char),
        Some(ch) => is_path_boundary_char(ch),
    }
}

fn contains_path_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find(needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let before_ok = is_before_path_boundary(haystack, start);
        let after_ok = is_after_path_boundary(haystack, end);
        if before_ok && after_ok {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        pos = start + step;
    }
    false
}

fn path_matches_issue_context(norm: &str, iss: &ReviewIssue, hunks: &DiffHunks) -> bool {
    if hunks.keys().any(|k| {
        normalize_repo_path(k)
            .ok()
            .is_some_and(|kn| kn.eq_ignore_ascii_case(norm))
    }) {
        return true;
    }
    let iss_loc_path = strip_line_suffix(&iss.location);
    if let Ok(iss_norm) = normalize_repo_path(iss_loc_path)
        && iss_norm.eq_ignore_ascii_case(norm)
    {
        return true;
    }
    // Outside the diff and issue file itself, only allow a full repo-relative
    // path (containing `/`) explicitly named with path boundaries in `description`.
    if norm.contains('/') {
        let norm_lower = norm.to_ascii_lowercase();
        let desc_lower = iss.description.to_ascii_lowercase();
        return contains_path_bounded(&desc_lower, &norm_lower);
    }
    false
}

fn verify_rebut_citation(
    evidence: &str,
    iss: &ReviewIssue,
    hunks: &DiffHunks,
    repo_root: &Path,
) -> bool {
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
            if !path_matches_issue_context(&norm, iss, hunks) {
                return false;
            }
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
            && verify_rebut_citation(&x.evidence, iss, &hunks, repo_root)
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

fn normalize_decision_word(raw: &str) -> String {
    raw.trim_matches(|c: char| {
        c.is_ascii_whitespace() || matches!(c, '.' | '!' | ',' | ';' | ':' | '"' | '\'' | '*' | '`')
    })
    .to_ascii_lowercase()
}

fn is_word_boundary(bytes: &[u8], idx: usize) -> bool {
    bytes
        .get(idx)
        .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
}

fn text_has_concur_decision(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for key in ["decision", "verdict"] {
        let mut pos = 0;
        while let Some(rel) = lower[pos..].find(key) {
            let start = pos + rel;
            let key_end = start + key.len();
            let before_ok = start == 0 || is_word_boundary(bytes, start - 1);
            let after_ok = is_word_boundary(bytes, key_end);
            if before_ok && after_ok {
                let after = &lower[key_end..];
                // Skip closing quotes/markdown emphasis, separator (`:` or `=`),
                // then opening quotes/markdown emphasis before the value token.
                let after_key_decor = after.trim_start_matches(|c: char| {
                    c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '*' | '_' | '`')
                });
                if let Some(after_sep) = after_key_decor
                    .strip_prefix(':')
                    .or_else(|| after_key_decor.strip_prefix('='))
                {
                    let val = after_sep.trim_start_matches(|c: char| {
                        c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '*' | '_' | '`')
                    });
                    if val.starts_with("concur") && is_word_boundary(val.as_bytes(), 6) {
                        return true;
                    }
                }
            }
            pos = key_end;
        }
    }
    false
}

/// Extracts string-aware `{ ... }` object spans from malformed JSON/text in
/// innermost-first order (sorted by ascending span length) so braces inside
/// quoted string values (e.g. `"use {x}"`) or nested `evidence` sub-objects
/// never discard the enclosing verdict object.
fn extract_object_spans(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut spans: Vec<&str> = Vec::new();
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
                    spans.push(&raw[start..=i]);
                }
            }
            _ => {}
        }
    }
    // Unclosed trailing object(s) from truncated JSON.
    for &start in stack.iter().rev() {
        spans.push(&raw[start..]);
    }
    spans.sort_by_key(|s| s.len());
    spans
}

/// Scans a single JSON-like `{ ... }` object's own depth-0 key/value pairs
/// (skipping nested `{...}` / `[...]` children and string contents) and extracts
/// `(issue_id, decision)` if present as real keys on that object.
fn parse_own_object_verdict_fields(obj: &str) -> (Option<String>, Option<String>) {
    let bytes = obj.as_bytes();
    let mut i = if bytes.first() == Some(&b'{') { 1 } else { 0 };
    let end = if bytes.last() == Some(&b'}') && bytes.len() > 1 {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    let mut issue_id: Option<String> = None;
    let mut decision: Option<String> = None;
    let mut depth: usize = 0;

    let parse_quoted = |start: usize| -> Option<(String, usize)> {
        let mut out = String::new();
        let mut idx = start + 1;
        let mut esc = false;
        while idx < end {
            let b = bytes[idx];
            if esc {
                let ch = obj[idx..end].chars().next()?;
                out.push(ch);
                idx += ch.len_utf8();
                esc = false;
                continue;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                return Some((out, idx + 1));
            } else {
                let ch = obj[idx..end].chars().next()?;
                out.push(ch);
                idx += ch.len_utf8();
                continue;
            }
            idx += 1;
        }
        None
    };

    let parse_token = |start: usize| -> (String, usize) {
        let mut idx = start;
        while idx < end
            && !matches!(
                bytes[idx],
                b',' | b'}' | b']' | b'\n' | b'\r' | b' ' | b'\t'
            )
        {
            idx += 1;
        }
        (obj[start..idx].trim_matches('\'').to_string(), idx)
    };

    while i < end {
        let b = bytes[i];
        if depth > 0 {
            if b == b'"' {
                if let Some((_, next)) = parse_quoted(i) {
                    i = next;
                    continue;
                }
                break;
            }
            match b {
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if matches!(b, b'{' | b'[') {
            depth += 1;
            i += 1;
            continue;
        }
        // Parse key at depth 0 (quoted `"key"` or bare `key:`).
        let (key, after_key) = if b == b'"' {
            let Some((k, next)) = parse_quoted(i) else {
                break;
            };
            (k, next)
        } else {
            let mut k_end = i;
            while k_end < end && (bytes[k_end].is_ascii_alphanumeric() || bytes[k_end] == b'_') {
                k_end += 1;
            }
            if k_end == i {
                i += 1;
                continue;
            }
            (obj[i..k_end].to_string(), k_end)
        };
        let mut j = after_key;
        while j < end && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= end || bytes[j] != b':' {
            i = j.max(i + 1);
            continue;
        }
        j += 1;
        while j < end && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= end {
            break;
        }
        let key_lower = key.to_ascii_lowercase();
        let (val_opt, next_i) = if bytes[j] == b'"' {
            match parse_quoted(j) {
                Some((v, next)) => (Some(v), next),
                None => break,
            }
        } else if matches!(bytes[j], b'{' | b'[') {
            depth += 1;
            (None, j + 1)
        } else {
            let (v, next) = parse_token(j);
            (Some(v), next)
        };
        if let Some(val) = val_opt {
            if key_lower == "issue_id" && !val.trim().is_empty() {
                issue_id = Some(val.trim().to_string());
            } else if matches!(key_lower.as_str(), "decision" | "verdict") && !val.trim().is_empty()
            {
                let v = normalize_decision_word(&val);
                if !v.is_empty() && decision.as_deref() != Some("concur") {
                    decision = Some(v);
                }
            }
        }
        i = next_i.max(i + 1);
    }
    (issue_id, decision)
}

fn text_has_issue_id_concur(segment: &str, issue_id: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    let needle = issue_id.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(&needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || is_word_boundary(bytes, start - 1);
        let after_ok = is_word_boundary(bytes, end);
        if before_ok && after_ok {
            let after = &lower[end..];
            let trimmed = after.trim_start_matches(|c: char| {
                c.is_ascii_whitespace()
                    || matches!(
                        c,
                        ':' | '=' | '-' | '>' | '"' | '\'' | '*' | '_' | '`' | ')' | ']'
                    )
            });
            if trimmed.starts_with("concur") && is_word_boundary(trimmed.as_bytes(), 6) {
                return true;
            }
        }
        pos = end;
    }
    false
}

/// Returns `true` when malformed prior adjudication text `raw` already named an
/// explicit `CONCUR` decision (quoted JSON, unquoted `decision: CONCUR`, or
/// plain prose `<issue_id>: CONCUR`) and a subsequent format-repair result
/// `repaired` dropped a finding that cannot be conclusively verified as
/// `REBUT`-only in its own depth-0 verdict object.
pub fn repair_downgraded_prior_concur(
    raw: &str,
    _original_issues: &[ReviewIssue],
    repaired: &AdjudicationResult,
) -> bool {
    if repaired.dropped_p1_issues.is_empty() {
        return false;
    }
    let dropped_ids: Vec<&str> = repaired
        .dropped_p1_issues
        .iter()
        .map(|(iss, _)| iss.id.as_str())
        .collect();
    let has_direct_prose_concur = dropped_ids
        .iter()
        .any(|id| text_has_issue_id_concur(raw, id));
    if !text_has_concur_decision(raw) && !has_direct_prose_concur {
        return false;
    }
    let parsed_objects: Vec<(String, String)> = extract_object_spans(raw)
        .into_iter()
        .filter_map(|obj| {
            let (id, dec) = parse_own_object_verdict_fields(obj);
            Some((id?, dec?))
        })
        .collect();
    for dropped_id in &dropped_ids {
        let mut saw_rebut = false;
        for (oid, dec) in &parsed_objects {
            if oid.eq_ignore_ascii_case(dropped_id) {
                if dec == "concur" {
                    return true;
                }
                if dec == "rebut" {
                    saw_rebut = true;
                }
            }
        }
        // Fail closed: prior text contained an explicit CONCUR and this dropped ID
        // has no conclusive own-object REBUT verdict (e.g. multi-line prose,
        // nested wrapper, or unmatched quote).
        if !saw_rebut {
            return true;
        }
    }
    false
}
