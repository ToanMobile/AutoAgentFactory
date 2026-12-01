//! Pure composable prompt-section compaction and hard execution guardrail
//! contracts (`aaf 0.7.0`). Zero I/O, zero `tokio`.

use serde::{Deserialize, Serialize};

/// Ordered prompt sections assembled by the middleware pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionId {
    Preamble,
    Spec,
    ApprovedPlan,
    Steering,
    FailureNotes,
    PriorAttempt,
    RepoEnv,
    StaticMemory,
    StructuredMemory,
    SkillCatalog,
    SkillExcerpts,
    AuditDiff,
}

impl SectionId {
    pub fn as_str(self) -> &'static str {
        match self {
            SectionId::Preamble => "preamble",
            SectionId::Spec => "spec",
            SectionId::ApprovedPlan => "approved_plan",
            SectionId::Steering => "steering",
            SectionId::FailureNotes => "failure_notes",
            SectionId::PriorAttempt => "prior_attempt",
            SectionId::RepoEnv => "repo_env",
            SectionId::StaticMemory => "static_memory",
            SectionId::StructuredMemory => "structured_memory",
            SectionId::SkillCatalog => "skill_catalog",
            SectionId::SkillExcerpts => "skill_excerpts",
            SectionId::AuditDiff => "audit_diff",
        }
    }
}

/// How [`compact_sections`] may shrink a section when total prompt bytes exceed `max_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropPolicy {
    /// Never dropped or truncated (safety preamble, auditor diff/checklist).
    Never,
    /// Dropped as a whole unit so untrusted fences (`<<<AAF_UNTRUSTED_*>>>`) are never cut mid-block.
    DropWhole,
    /// Tail-truncated in clean UTF-8 steps with an explicit marker (for unfenced plain text only).
    TruncateTail { marker: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSection {
    pub id: SectionId,
    pub body: String,
    pub drop: DropPolicy,
    /// Lower number is dropped FIRST under byte pressure.
    pub drop_priority: u8,
}

/// Result of a `before_run` pre-flight guardrail check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunDecision {
    Allow { timeout_secs: u64 },
    Block { reason: String },
}

/// Pure, deterministic priority-ordered prompt compaction.
///
/// Drops whole fenced sections before truncating plain-text tails, and NEVER
/// modifies [`DropPolicy::Never`] sections. Returns the list of section IDs
/// dropped or truncated.
pub fn compact_sections(sections: &mut [PromptSection], max_bytes: usize) -> Vec<SectionId> {
    let total_len = |secs: &[PromptSection]| -> usize { secs.iter().map(|s| s.body.len()).sum() };
    if total_len(sections) <= max_bytes {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..sections.len())
        .filter(|&i| sections[i].drop != DropPolicy::Never && !sections[i].body.is_empty())
        .collect();
    order.sort_by_key(|&i| (sections[i].drop_priority, i));

    let mut dropped = Vec::new();
    for idx in order {
        let cur = total_len(sections);
        if cur <= max_bytes {
            break;
        }
        let excess = cur - max_bytes;
        match sections[idx].drop {
            DropPolicy::Never => {}
            DropPolicy::DropWhole => {
                sections[idx].body.clear();
                dropped.push(sections[idx].id);
            }
            DropPolicy::TruncateTail { marker } => {
                let len = sections[idx].body.len();
                let keep = len.saturating_sub(excess + marker.len());
                if keep < 64 {
                    sections[idx].body.clear();
                } else {
                    let mut end = keep;
                    while end > 0 && !sections[idx].body.is_char_boundary(end) {
                        end -= 1;
                    }
                    sections[idx].body.truncate(end);
                    sections[idx].body.push_str(marker);
                }
                dropped.push(sections[idx].id);
            }
        }
    }
    dropped
}

/// Joins all non-empty sections in original declaration order.
pub fn assemble_sections(sections: &[PromptSection]) -> String {
    let cap: usize = sections.iter().map(|s| s.body.len()).sum();
    let mut out = String::with_capacity(cap);
    for s in sections {
        if !s.body.is_empty() {
            out.push_str(&s.body);
        }
    }
    out
}

/// Pure guardrail helper: counts consecutive trailing `NO_CHANGE` runs.
///
/// Each `NO_CHANGE` run in `worker.rs` writes one canonical note equal to
/// `no_change_needle`, optionally followed by a `no_change_reason:` note and an
/// `unblock[...]` ladder marker (whose own text embeds the tail string).
/// Matching exact trimmed lines per cycle ensures:
/// - a single silent run (`[NO_CHANGE, "unblock[t3] ..."]`) counts as **1**, not 2;
/// - non-empty `final_text` (`no_change_reason:`) does not hide repeated runs;
/// - any intervening gate failure, human `unblocked:`, or `steer:` note resets to 0.
pub fn trailing_no_change_count(context_notes: &[String], no_change_needle: &str) -> u32 {
    let needle = no_change_needle.trim();
    if needle.is_empty() {
        return 0;
    }
    let mut i = context_notes.len();
    let mut count = 0u32;
    while i > 0 {
        let mut cursor = i;
        if cursor > 0 && context_notes[cursor - 1].starts_with("unblock[") {
            cursor -= 1;
        }
        if cursor > 0 && context_notes[cursor - 1].starts_with("no_change_reason:") {
            cursor -= 1;
        }
        if cursor > 0 && context_notes[cursor - 1].trim() == needle {
            count = count.saturating_add(1);
            i = cursor - 1;
        } else {
            break;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_drops_excerpts_before_memory_and_never_touches_preamble() {
        let mut secs = vec![
            PromptSection {
                id: SectionId::Preamble,
                body: "P".repeat(100),
                drop: DropPolicy::Never,
                drop_priority: 255,
            },
            PromptSection {
                id: SectionId::StaticMemory,
                body: "M".repeat(100),
                drop: DropPolicy::DropWhole,
                drop_priority: 30,
            },
            PromptSection {
                id: SectionId::StructuredMemory,
                body: "S".repeat(100),
                drop: DropPolicy::DropWhole,
                drop_priority: 20,
            },
            PromptSection {
                id: SectionId::SkillExcerpts,
                body: "E".repeat(100),
                drop: DropPolicy::DropWhole,
                drop_priority: 10,
            },
        ];
        let dropped = compact_sections(&mut secs, 210);
        assert_eq!(
            dropped,
            vec![SectionId::SkillExcerpts, SectionId::StructuredMemory]
        );
        assert_eq!(secs[0].body.len(), 100);
        assert_eq!(secs[1].body.len(), 100);
        assert!(secs[2].body.is_empty());
        assert!(secs[3].body.is_empty());
        assert!(assemble_sections(&secs).len() <= 210);
    }

    #[test]
    fn trailing_no_change_counts_real_worker_cycles_without_double_counting() {
        let needle = "the agent run ended without changing anything on the branch";
        let t3_embedded =
            format!("unblock[t3] digest=abc123: stuck: {needle}; inspect the task spec and retry");

        // Single silent run (NO_CHANGE + T3 ladder note embedding the tail) MUST count as 1, not 2!
        let single_silent = vec![needle.to_string(), t3_embedded.clone()];
        assert_eq!(trailing_no_change_count(&single_silent, needle), 1);

        // Two silent runs count as 2.
        let two_silent = vec![
            needle.to_string(),
            t3_embedded.clone(),
            needle.to_string(),
            t3_embedded.clone(),
        ];
        assert_eq!(trailing_no_change_count(&two_silent, needle), 2);

        // Two runs with non-empty final_text (`no_change_reason:`) + ladder notes count as 2.
        let two_with_reason = vec![
            "gate failed".to_string(),
            needle.to_string(),
            "no_change_reason: <untrusted-data>nothing to edit</untrusted-data>".to_string(),
            t3_embedded.clone(),
            needle.to_string(),
            "no_change_reason: <untrusted-data>still nothing</untrusted-data>".to_string(),
            "unblock[t4] digest=abc123: split".to_string(),
        ];
        assert_eq!(trailing_no_change_count(&two_with_reason, needle), 2);

        // Human unblock or intervening gate failure resets the trailing streak to 0.
        let mut after_human = two_with_reason.clone();
        after_human.push("unblocked: human unblock".to_string());
        assert_eq!(trailing_no_change_count(&after_human, needle), 0);

        let gate_after = vec![
            needle.to_string(),
            t3_embedded,
            "gate failed: clippy error".to_string(),
            "unblock[t1] digest=def456: retry".to_string(),
        ];
        assert_eq!(trailing_no_change_count(&gate_after, needle), 0);
    }
}
