//! Strict JSON schemas, repo-relative path normalization, canonical hashing,
//! and downstream stripping for Plan Debate artifacts.

use aaf_domain::pipeline::{MAX_PLAN_CONTRACT_BYTES, PlanContract, PlanCritique};
use aaf_domain::prompt_fence::PLAN_APPROVED_PREFIX;
pub use aaf_domain::prompt_fence::{normalize_repo_path, strip_for_downstream};

use super::PLAN_CONTRACT_HASH_TAG;

const MAX_APPROVED_SUMMARY_CHARS: usize = 240;
const MAX_OPEN_QUESTION_CHARS: usize = 1200;
const SHA256_HEX_LEN: usize = 64;
const MAX_JSON_SCAN_BYTES: usize = MAX_PLAN_CONTRACT_BYTES * 8;

/// Strict JSON Schema for [`PlanContract`] passed to `--json-schema`.
pub fn plan_contract_json_schema() -> &'static str {
    concat!(
        r#"{"type":"object","additionalProperties":false,"#,
        r#""required":["summary","tier_assessment","tier_reasons","files_to_change","invariants_and_edge_cases","red_green_tests","dispositions","open_questions"],"#,
        r#""properties":{"#,
        r#""summary":{"type":"string","minLength":1},"#,
        r#""tier_assessment":{"type":"string","enum":["S","M","L"]},"#,
        r#""tier_reasons":{"type":"array","items":{"type":"string"}},"#,
        r#""files_to_change":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"required":["path","responsibility","risk"],"properties":{"path":{"type":"string","minLength":1},"responsibility":{"type":"string","minLength":1},"risk":{"type":"string"},"optional":{"type":"boolean"}}}},"#,
        r#""invariants_and_edge_cases":{"type":"array","items":{"type":"string"}},"#,
        r#""red_green_tests":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["ac_ref","test_path","red_condition","green_condition"],"properties":{"ac_ref":{"type":"string","minLength":1},"test_path":{"type":"string","minLength":1},"red_condition":{"type":"string","minLength":1},"green_condition":{"type":"string","minLength":1},"existing_unchanged":{"type":"boolean"}}}},"#,
        r#""dispositions":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["issue_id","action","response","evidence"],"properties":{"issue_id":{"type":"string","minLength":1},"action":{"type":"string","enum":["ACCEPTED","DISPUTED"]},"response":{"type":"string","minLength":1},"evidence":{"type":"string"}}}},"#,
        r#""open_questions":{"type":"array","items":{"type":"string"}}"#,
        r#"}}"#
    )
}

/// Strict JSON Schema for [`PlanCritique`] passed to `--json-schema`.
pub fn plan_critique_json_schema() -> &'static str {
    concat!(
        r#"{"type":"object","additionalProperties":false,"#,
        r#""required":["checklist","resolved_from_previous","issues","verdict"],"#,
        r#""properties":{"#,
        r#""checklist":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"required":["id","pass","evidence"],"properties":{"id":{"type":"string","minLength":1},"pass":{"type":"boolean"},"evidence":{"type":"string","minLength":1}}}},"#,
        r#""resolved_from_previous":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["issue_id","status","reason"],"properties":{"issue_id":{"type":"string","minLength":1},"status":{"type":"string","enum":["VERIFIED_FIXED","WITHDRAWN","UPHELD"]},"reason":{"type":"string"}}}},"#,
        r#""issues":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","severity","category","location","description","proposed_fix"],"properties":{"id":{"type":"string","minLength":1},"severity":{"type":"string","enum":["P0","P1","P2"]},"category":{"type":"string","minLength":1},"location":{"type":"string","minLength":1},"description":{"type":"string","minLength":1},"proposed_fix":{"type":"string"}}}},"#,
        r#""verdict":{"type":"string","enum":["CONVERGED","REVISE","NEEDS_HUMAN"]},"#,
        r#""needs_human_question":{"type":"string"}"#,
        r#"}}"#
    )
}

/// Returns the byte offset just past the matching `}` for the `{` at `start`.
fn balanced_json_object_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escape = false;
    for (idx, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(idx + 1);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Extracts a single JSON object from raw text or a markdown ```` ```json ```` fence.
fn extract_json_object(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty JSON response".to_string());
    }
    if trimmed.len() > MAX_JSON_SCAN_BYTES {
        return Err(format!(
            "response length {} exceeds scan limit {MAX_JSON_SCAN_BYTES}",
            trimmed.len()
        ));
    }
    if trimmed.starts_with('{') {
        let Some(end) = balanced_json_object_end(trimmed.as_bytes(), 0) else {
            return Err("unterminated JSON object".to_string());
        };
        let tail = trimmed[end..].trim();
        if !tail.is_empty() {
            return Err("unexpected trailing content after JSON object".to_string());
        }
        return Ok(&trimmed[..end]);
    }
    // Check fenced ```json ... ``` or ``` ... ``` block at start-of-line ONLY
    // when no top-level JSON object began before the fence (so triple backticks
    // inside JSON string values like `proposed_fix` never hijack parsing).
    if let Some(fence_start) = find_line_start_fence_before_json(trimmed) {
        let before_fence = &trimmed[..fence_start];
        let after_open = &trimmed[fence_start + 3..];
        let body = match after_open.find('\n') {
            Some(nl) => &after_open[nl + 1..],
            None => return Err("malformed markdown code fence".to_string()),
        };
        let obj_offset = body.len() - body.trim_start().len();
        let obj_slice = &body[obj_offset..];
        if !obj_slice.starts_with('{') {
            return Err("code fence does not contain a JSON object".to_string());
        }
        let Some(obj_end) = balanced_json_object_end(obj_slice.as_bytes(), 0) else {
            return Err("unterminated JSON object inside code fence".to_string());
        };
        let after_obj = &obj_slice[obj_end..];
        let after_obj_trimmed = after_obj.trim_start();
        if !after_obj_trimmed.starts_with("```") {
            let err = if find_line_start_fence(after_obj).is_some() {
                "unexpected trailing content inside JSON code fence"
            } else {
                "unclosed markdown code fence"
            };
            return Err(err.to_string());
        }
        let close_rest = &after_obj_trimmed[3..];
        let after_fence = match close_rest.find('\n') {
            Some(nl) => {
                if !close_rest[..nl].trim().is_empty() {
                    return Err("unexpected trailing content after closing code fence".to_string());
                }
                &close_rest[nl + 1..]
            }
            None => {
                if !close_rest.trim().is_empty() {
                    return Err("unexpected trailing content after closing code fence".to_string());
                }
                ""
            }
        };
        if has_ambiguous_plan_or_critique_outside(before_fence)
            || has_ambiguous_plan_or_critique_outside(after_fence)
        {
            return Err(
                "multiple plan/critique JSON objects found outside code fence; refusing ambiguous reply"
                    .to_string(),
            );
        }
        return Ok(&obj_slice[..obj_end]);
    }
    // Multi-turn headless CLIs (e.g. Grok `--single`) may concatenate an earlier
    // turn's preamble line directly ahead of the final JSON object. Scan once in
    // O(n) for balanced depth-0 `{...}` spans, fail closed if any `{` remains
    // unclosed at EOF (preventing an unclosed outer REVISE wrapper from leaking
    // a nested CONVERGED object), accept the final span ONLY when it runs cleanly
    // to EOF, and fail closed if an earlier preamble object looks like a plan
    // contract or critique verdict.
    let (top_spans, unclosed_depth) = collect_depth0_json_objects(trimmed);
    if unclosed_depth > 0 {
        return Err("unterminated JSON object in response".to_string());
    }
    let Some(&(last_start, last_end)) = top_spans.last() else {
        return Err("response does not contain a JSON object".to_string());
    };
    if !trimmed[last_end..].trim().is_empty() {
        return Err("response does not contain a JSON object".to_string());
    }
    for &(start, end) in &top_spans[..top_spans.len() - 1] {
        if looks_like_plan_or_critique_json(&trimmed[start..end]) {
            return Err(
                "multiple plan/critique JSON objects found in response; refusing ambiguous tail"
                    .to_string(),
            );
        }
    }
    Ok(&trimmed[last_start..last_end])
}

/// Collects balanced depth-0 `{...}` byte spans `(start, end)` in a single
/// O(n) pass, returning `(spans, remaining_unclosed_depth)`. String state is
/// tracked ONLY while inside `{...}` (`!stack.is_empty()`), so stray quotes in
/// English preamble prose (e.g. `Checked the 5" layout.`) never invert parity.
fn collect_depth0_json_objects(text: &str) -> (Vec<(usize, usize)>, usize) {
    let bytes = text.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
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
            b'"' if !stack.is_empty() => in_str = true,
            b'{' => stack.push(i),
            b'}' => {
                if let Some(start) = stack.pop()
                    && stack.is_empty()
                {
                    spans.push((start, i + 1));
                }
            }
            _ => {}
        }
    }
    (spans, stack.len())
}

/// Finds the first line-start markdown fence (` ``` `) while outside any
/// `{...}` JSON object (`depth == 0`). That lets preamble prose like `{a}`
/// precede a fenced reply while ensuring fences embedded inside JSON string
/// values (e.g. `proposed_fix`) are never mistaken for outer code fences.
fn find_line_start_fence_before_json(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut line_ws_only = true;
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
        if depth == 0 && line_ws_only && bytes[i..].starts_with(b"```") {
            return Some(i);
        }
        match b {
            b'"' if depth > 0 => {
                in_str = true;
                line_ws_only = false;
            }
            b'{' => {
                depth += 1;
                line_ws_only = false;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                line_ws_only = false;
            }
            b'\n' => line_ws_only = true,
            b' ' | b'\t' | b'\r' => {}
            _ => line_ws_only = false,
        }
    }
    None
}

fn find_line_start_fence(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut line_ws_only = true;
    for (i, &b) in bytes.iter().enumerate() {
        if line_ws_only && bytes[i..].starts_with(b"```") {
            return Some(i);
        }
        match b {
            b'\n' => line_ws_only = true,
            b' ' | b'\t' | b'\r' => {}
            _ => line_ws_only = false,
        }
    }
    None
}

const PLAN_OR_CRITIQUE_SCHEMA_KEYS: [&str; 7] = [
    "checklist",
    "verdict",
    "issues",
    "resolved_from_previous",
    "files_to_change",
    "red_green_tests",
    "summary",
];

fn contains_quoted_schema_key_pair(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for key in PLAN_OR_CRITIQUE_SCHEMA_KEYS {
        let quoted = format!("\"{key}\"");
        let mut pos = 0usize;
        while let Some(rel) = lower[pos..].find(&quoted) {
            let after = pos + rel + quoted.len();
            let rest = &bytes[after..];
            let next_non_ws = rest.iter().copied().find(|b| !b.is_ascii_whitespace());
            if next_non_ws == Some(b':') {
                return true;
            }
            pos = after;
        }
    }
    false
}

fn has_ambiguous_plan_or_critique_outside(segment: &str) -> bool {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return false;
    }
    let (spans, unclosed) = collect_depth0_json_objects(trimmed);
    if spans
        .iter()
        .any(|&(s, e)| looks_like_plan_or_critique_json(&trimmed[s..e]))
    {
        return true;
    }
    if (unclosed > 0 || find_line_start_fence(trimmed).is_some())
        && contains_quoted_schema_key_pair(trimmed)
    {
        return true;
    }
    false
}

fn looks_like_plan_or_critique_json(slice: &str) -> bool {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(slice) {
        return PLAN_OR_CRITIQUE_SCHEMA_KEYS
            .iter()
            .any(|k| map.contains_key(*k));
    }
    // Fail closed on malformed/trailing-comma earlier schema objects (e.g.
    // `{"verdict":"REVISE",}`), while still allowing harmless prose `{a}`.
    contains_quoted_schema_key_pair(slice)
}

/// Computes the deterministic SHA-256 hex digest of a canonical [`PlanContract`].
pub fn canonical_plan_hash(plan: &PlanContract) -> String {
    let json = serde_json::to_string(plan).unwrap_or_default();
    aaf_fp::sha256_hex(json.as_bytes())
}

/// Parses, size-caps, validates, and normalizes a [`PlanContract`], returning
/// `(normalized_plan, canonical_plan_hash)`.
pub fn validate_and_normalize_plan(raw_json: &str) -> Result<(PlanContract, String), String> {
    let extracted = extract_json_object(raw_json)?;
    if extracted.len() > MAX_PLAN_CONTRACT_BYTES {
        return Err(format!(
            "plan contract size {} bytes exceeds maximum of {MAX_PLAN_CONTRACT_BYTES} bytes",
            extracted.len()
        ));
    }
    let mut plan: PlanContract =
        serde_json::from_str(extracted).map_err(|e| format!("invalid PlanContract JSON: {e}"))?;
    let summary = plan.summary.trim().to_string();
    if summary.is_empty() {
        return Err("plan summary must not be empty".to_string());
    }
    plan.summary = summary;
    let tier = plan.tier_assessment.trim().to_ascii_uppercase();
    if !matches!(tier.as_str(), "S" | "M" | "L") {
        return Err(format!(
            "invalid tier_assessment {:?}: expected one of S, M, L",
            plan.tier_assessment
        ));
    }
    plan.tier_assessment = tier;
    if plan.files_to_change.is_empty() {
        return Err("plan files_to_change must not be empty".to_string());
    }
    for change in &mut plan.files_to_change {
        change.path = normalize_repo_path(&change.path)
            .map_err(|e| format!("files_to_change path {:?}: {e}", change.path))?;
    }
    for test in &mut plan.red_green_tests {
        test.test_path = normalize_repo_path(&test.test_path)
            .map_err(|e| format!("red_green_tests test_path {:?}: {e}", test.test_path))?;
    }
    let mut cleaned_qs = Vec::with_capacity(plan.open_questions.len());
    let mut seen_qs = std::collections::HashSet::new();
    for raw_q in &plan.open_questions {
        if raw_q
            .chars()
            .any(|c| c == '\0' || (c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
        {
            return Err("open_questions contains forbidden control characters".to_string());
        }
        let q = raw_q.trim();
        if q.is_empty() {
            continue;
        }
        let capped: String = q.chars().take(MAX_OPEN_QUESTION_CHARS).collect();
        if seen_qs.insert(capped.clone()) {
            cleaned_qs.push(capped);
        }
    }
    plan.open_questions = cleaned_qs;
    let canonical_json = serde_json::to_string(&plan)
        .map_err(|e| format!("failed to serialize normalized PlanContract: {e}"))?;
    if canonical_json.len() > MAX_PLAN_CONTRACT_BYTES {
        return Err(format!(
            "canonical plan contract size {} bytes exceeds maximum of {MAX_PLAN_CONTRACT_BYTES} bytes",
            canonical_json.len()
        ));
    }
    let hash = aaf_fp::sha256_hex(canonical_json.as_bytes());
    Ok((plan, hash))
}

/// Parses, size-caps, and validates a [`PlanCritique`] JSON payload.
pub fn validate_plan_critique(raw_json: &str) -> Result<PlanCritique, String> {
    let extracted = extract_json_object(raw_json)?;
    if extracted.len() > MAX_PLAN_CONTRACT_BYTES {
        return Err(format!(
            "plan critique size {} bytes exceeds maximum of {MAX_PLAN_CONTRACT_BYTES} bytes",
            extracted.len()
        ));
    }
    let critique: PlanCritique =
        serde_json::from_str(extracted).map_err(|e| format!("invalid PlanCritique JSON: {e}"))?;
    if critique.checklist.is_empty() {
        return Err("plan critique checklist must not be empty".to_string());
    }
    if critique
        .checklist
        .iter()
        .any(|c| c.evidence.trim().is_empty())
    {
        return Err("plan critique checklist items require non-empty evidence".to_string());
    }
    Ok(critique)
}

/// Formats a compact single-line `plan_approved:` context note binding the
/// approved plan summary to its canonical hash.
pub fn format_plan_approved_note(summary: &str, hash: &str) -> String {
    let flat = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary_one_line: String = flat.chars().take(MAX_APPROVED_SUMMARY_CHARS).collect();
    format!("{PLAN_APPROVED_PREFIX} {summary_one_line} [{PLAN_CONTRACT_HASH_TAG}{hash}]")
}

/// Extracts the latest valid 64-hex-char `[plan_contract_hash=<64hex>]` tag
/// from a task's `context_notes`.
pub fn extract_plan_contract_hash(notes: &[String]) -> Option<String> {
    let prefix = format!("[{PLAN_CONTRACT_HASH_TAG}");
    for note in notes.iter().rev() {
        let mut search_end = note.len();
        while let Some(pos) = note[..search_end].rfind(&prefix) {
            let after = &note[pos + prefix.len()..];
            if let Some(close) = after.find(']') {
                let candidate = &after[..close];
                if candidate.len() == SHA256_HEX_LEN
                    && candidate.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Some(candidate.to_ascii_lowercase());
                }
            }
            search_end = pos;
        }
    }
    None
}
