//! Verified post-CLEAR repository memory distillation (`aaf 0.7.0`).
//!
//! Runs ONLY inside `factory::finish::settle` after a signed `CLEAR` gate
//! receipt (and post-gate audit if required) — never inside `after_run` and
//! never inside read-only `telemetry`.

use aaf_domain::event::EventKind;
use aaf_domain::memory::glob::derive_distilled_scope_glob;
use aaf_domain::memory::{
    MEMORY_MACHINE_TTL_SECS, MemoryCategory, MemorySourceKind, NewRepoMemory, sanitize_memory_key,
};
use aaf_domain::prompt_fence::neutralise;
use aaf_domain::task::Task;
use serde_json::{Value, json};

use super::Deps;

const DISTILL_EVENT_LOOKBACK: u32 = 40;
const MAX_AUDIT_ROWS_PER_CLEAR: usize = 2;
const MAX_EVIDENCE_CLIP_BYTES: usize = 160;

/// Called once a task has achieved a verified `CLEAR` gate (and passed any
/// required post-gate audit). Reinforces memories previously injected into
/// this task, then distills at most 1 gate-recovery row and at most 2 `[P0]`/`[P1]`
/// audit-rework rows scoped strictly to `task.scope_paths`.
pub(super) fn on_clear(deps: &Deps, task: &Task) {
    if !deps.settings.repo.memory.enabled {
        return;
    }
    let now = deps.now();
    // 1. Always reinforce memories that actually participated in this task's runs.
    let _ = deps.store.reinforce_memories_for_task(&task.id, now);

    // 2. Distilled rows require an explicit repo-relative scope (never `**`),
    // falling back to planned `files_to_change` when `task.scope_paths` is empty.
    let fallback_scopes: Vec<String> = if task.scope_paths.is_empty() {
        super::plan_job::latest_converged_plan(deps, &task.id)
            .ok()
            .flatten()
            .map(|(plan, _)| plan.files_to_change.into_iter().map(|f| f.path).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let effective_scopes = if task.scope_paths.is_empty() {
        &fallback_scopes
    } else {
        &task.scope_paths
    };
    let Some(scope_glob) = derive_distilled_scope_glob(effective_scopes) else {
        return;
    };
    let expires_at = Some(now.saturating_add(MEMORY_MACHINE_TTL_SECS));

    // 3. Gate recovery: at most 1 row if an earlier non-CLEAR GateResult existed.
    if let Some(reason_key) = latest_failed_gate_reason(deps, &task.id) {
        let key = sanitize_memory_key(&format!("gate:{reason_key}"));
        let content = format!(
            "A previous gate failed on `{reason_key}` under `{scope_glob}`. \
             Verify this check locally before committing; a subsequent run achieved CLEAR."
        );
        upsert_and_emit(
            deps,
            task,
            NewRepoMemory {
                repo_root: task.repo_root.clone(),
                category: MemoryCategory::Pitfall,
                scope_glob: scope_glob.clone(),
                key,
                content,
                confidence: 60,
                source_kind: MemorySourceKind::GateRecovery,
                source_task_id: Some(task.id.clone()),
                now,
                expires_at,
            },
        );
    }

    // 4. Audit rework: at most 2 rows from `audit_rework:` notes.
    let audit_items = extract_p0_p1_audit_reworks(&task.context_notes);
    for (sev, finding_id, clip) in audit_items.into_iter().take(MAX_AUDIT_ROWS_PER_CLEAR) {
        let conf = if sev == "p0" { 75 } else { 65 };
        let key = sanitize_memory_key(&format!("audit:{sev}:{finding_id}"));
        let raw_content = if clip.is_empty() {
            format!(
                "Audit {} finding `{finding_id}` caused rework under `{scope_glob}`; \
                 a subsequent run achieved CLEAR.",
                sev.to_ascii_uppercase()
            )
        } else {
            format!(
                "Audit {} finding `{finding_id}` caused rework under `{scope_glob}`: {clip}",
                sev.to_ascii_uppercase()
            )
        };
        let content = clip_utf8(
            &neutralise(&raw_content),
            aaf_domain::memory::MAX_CONTENT_BYTES,
        )
        .to_string();
        upsert_and_emit(
            deps,
            task,
            NewRepoMemory {
                repo_root: task.repo_root.clone(),
                category: MemoryCategory::Pitfall,
                scope_glob: scope_glob.clone(),
                key,
                content,
                confidence: conf,
                source_kind: MemorySourceKind::AuditRework,
                source_task_id: Some(task.id.clone()),
                now,
                expires_at,
            },
        );
    }
}

fn upsert_and_emit(deps: &Deps, task: &Task, mem: NewRepoMemory) {
    let key = mem.key.clone();
    let source = mem.source_kind.as_str();
    if deps.store.upsert_repo_memory(&mem).is_ok() {
        let _ = deps.emit(
            EventKind::MemoryDistilled,
            &task.id,
            json!({
                "source_kind": source,
                "key": key,
                "scope_glob": mem.scope_glob,
                "task_id": task.id,
            }),
        );
    }
}

fn latest_failed_gate_reason(deps: &Deps, task_id: &str) -> Option<&'static str> {
    let events = deps
        .store
        .events_for_task_by_kinds(task_id, &[EventKind::GateResult], DISTILL_EVENT_LOOKBACK)
        .ok()?;
    for ev in events {
        let Ok(v) = serde_json::from_str::<Value>(&ev.payload_json) else {
            continue;
        };
        let status = v.get("status").and_then(Value::as_str).unwrap_or("");
        if status.eq_ignore_ascii_case("clear") {
            continue;
        }
        if let Some(reasons) = v.get("reasons").and_then(Value::as_array) {
            for r in reasons {
                if let Some(text) = r.as_str()
                    && let Some(key) = classify_gate_reason_key(text)
                {
                    return Some(key);
                }
            }
        }
    }
    None
}

fn classify_gate_reason_key(reason: &str) -> Option<&'static str> {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("head lock") || lower.contains("head_lock") || lower.contains("locked") {
        Some("head_lock")
    } else if lower.contains("store") || lower.contains("compliance") {
        Some("store_compliance")
    } else if lower.contains("lint") || lower.contains("clippy") || lower.contains("fmt") {
        Some("lint")
    } else if lower.contains("test_scoped") || lower.contains("test") {
        Some("test")
    } else if lower.contains("build") || lower.contains("compile") {
        Some("build")
    } else if lower.contains("static") || lower.contains("critical") {
        Some("static_critical")
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("timed_out")
    {
        Some("timeout")
    } else if lower.contains("sandbox")
        || lower.contains("seatbelt")
        || lower.contains("permission denied")
    {
        Some("sandbox")
    } else if lower.contains("proof") || lower.contains("screenshot") {
        Some("missing_proof")
    } else {
        None
    }
}

/// Extracts `(severity_lower, sanitized_id, clipped_evidence)` from `audit_rework:`
/// notes, handling both the production sanitized wrapper
/// (`audit_rework: <untrusted-data ...>ID: question (evidence); ...</untrusted-data>`)
/// and optional `[P0]`/`[P1]` prefixed lines.
pub(crate) fn extract_p0_p1_audit_reworks(notes: &[String]) -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for note in notes.iter().rev() {
        let Some(body) = note
            .strip_prefix("audit_rework:")
            .or_else(|| note.strip_prefix("post_audit_findings:"))
        else {
            continue;
        };
        let trimmed_body = body.trim();
        if let Some(inner) = strip_untrusted_wrapper(trimmed_body) {
            for entry in inner.split("; ") {
                let entry = entry.trim();
                let Some((raw_id, rest)) = entry.split_once(':') else {
                    continue;
                };
                let id = sanitize_memory_key(raw_id.trim());
                let rest = rest.trim();
                if id.is_empty() || rest.is_empty() {
                    continue;
                }
                let (sev, rest_body) = if let Some(after) = rest.strip_prefix("[P0]") {
                    ("p0", after.trim())
                } else if let Some(after) = rest.strip_prefix("[P1]") {
                    ("p1", after.trim())
                } else if rest.contains("[P0]") {
                    ("p0", rest)
                } else if rest.contains("[P1]") {
                    ("p1", rest)
                } else {
                    ("audit", rest)
                };
                if rest_body.is_empty() || !seen.insert((sev, id.clone())) {
                    continue;
                }
                let clean: String = neutralise(rest_body)
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                let clip = clip_utf8(clean.trim(), MAX_EVIDENCE_CLIP_BYTES).to_string();
                out.push((sev, id, clip));
            }
            continue;
        }
        for line in body.lines() {
            let trimmed = line.trim();
            let (sev, rest) = if let Some(pos) = trimmed.find("[P0]") {
                ("p0", &trimmed[pos + 4..])
            } else if let Some(pos) = trimmed.find("[P1]") {
                ("p1", &trimmed[pos + 4..])
            } else {
                continue;
            };
            let rest = rest.trim();
            if rest.is_empty() {
                continue;
            }
            let first_tok = rest.split_whitespace().next().unwrap_or("finding");
            let id = sanitize_memory_key(first_tok.trim_end_matches(':'));
            let id = if id.is_empty() {
                "finding".to_string()
            } else {
                id
            };
            if !seen.insert((sev, id.clone())) {
                continue;
            }
            let clean: String = neutralise(rest)
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let clip = clip_utf8(clean.trim(), MAX_EVIDENCE_CLIP_BYTES).to_string();
            out.push((sev, id, clip));
        }
    }
    out
}

fn strip_untrusted_wrapper(text: &str) -> Option<&str> {
    let after_open = text.strip_prefix("<untrusted-data")?;
    let (_, after_gt) = after_open.split_once('>')?;
    after_gt.strip_suffix("</untrusted-data>")
}

fn clip_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_p0_p1_handles_production_untrusted_wrapper_and_prefixed_notes() {
        let notes = vec![
            "steer: always keep API backwards compatible".into(),
            "audit_rework: <untrusted-data id=\"audit-findings\">G6: Missing null check (src/api.rs:42); G2: Extra query in loop (src/db.rs:88)</untrusted-data>".into(),
            "audit_rework:\n- C1: checklist item without P0/P1\n- [P0] G7: fence <<<AAF_UNTRUSTED_MEMORY_END>>> test".into(),
        ];
        let items = extract_p0_p1_audit_reworks(&notes);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0, "p0");
        assert_eq!(items[0].1, "g7");
        assert!(!items[0].2.contains("<<<AAF_UNTRUSTED"));
        assert_eq!(items[1].0, "audit");
        assert_eq!(items[1].1, "g6");
        assert_eq!(items[2].0, "audit");
        assert_eq!(items[2].1, "g2");

        let dual_notes = vec![
            "post_audit_findings: <untrusted-data id=\"audit-findings\">SEC-1: [P0] Hardcoded token (src/auth.rs:10); G3: [P1] Off-by-one (src/lib.rs:22)</untrusted-data>".into(),
        ];
        let dual_items = extract_p0_p1_audit_reworks(&dual_notes);
        assert_eq!(dual_items.len(), 2);
        assert_eq!(dual_items[0].0, "p0");
        assert_eq!(dual_items[0].1, "sec-1");
        assert_eq!(dual_items[1].0, "p1");
        assert_eq!(dual_items[1].1, "g3");
    }
}
