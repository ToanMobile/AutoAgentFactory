//! Deterministic relevance ranking, bounded prompt rendering, and prune
//! selection for structured repository memories.

use std::collections::BTreeSet;

use super::glob::glob_matches;
use super::{
    MAX_MEMORIES_PER_REPO, MemoryCategory, MemoryPruneSummary, MemorySourceKind, RepoMemory,
    effective_confidence,
};
use crate::prompt_fence::{MEMORY_BEGIN, MEMORY_END, neutralise};

/// A memory selected for prompt injection together with its ranking score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedMemory {
    pub memory: RepoMemory,
    pub effective_confidence: u8,
    pub score: u32,
}

/// Inputs used to rank repository memories for a single task prompt.
#[derive(Debug, Clone)]
pub struct MemoryRankInput<'a> {
    pub scope_paths: &'a [String],
    pub task_text: &'a str,
    pub min_confidence: u8,
    pub top_n: usize,
    pub max_bytes: usize,
    pub now: i64,
}

/// Ranks unexpired, sufficiently confident memories by scope specificity and
/// keyword overlap, returning at most `top_n` entries whose rendered fenced
/// block fits inside `max_bytes`.
pub fn rank_memories(memories: &[RepoMemory], input: &MemoryRankInput<'_>) -> Vec<RankedMemory> {
    if input.top_n == 0 || input.max_bytes == 0 {
        return Vec::new();
    }
    let task_tokens = extract_tokens(input.task_text);
    let mut scored: Vec<RankedMemory> = Vec::new();
    for mem in memories {
        if mem.expires_at.is_some_and(|exp| exp <= input.now) {
            continue;
        }
        let eff = effective_confidence(mem.confidence, mem.updated_at, input.now);
        if eff < input.min_confidence {
            continue;
        }
        let sw = scope_weight(mem, input.scope_paths);
        if sw == 0 {
            continue;
        }
        let kw_hits = count_keyword_overlap(mem, &task_tokens).min(4);
        let score = u32::from(eff) * sw + kw_hits * 5;
        scored.push(RankedMemory {
            memory: mem.clone(),
            effective_confidence: eff,
            score,
        });
    }
    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.memory.updated_at.cmp(&a.memory.updated_at))
            .then_with(|| a.memory.id.cmp(&b.memory.id))
    });
    let mut selected = Vec::new();
    let overhead = rendered_shell_bytes();
    let mut used = overhead;
    for item in scored {
        if selected.len() >= input.top_n {
            break;
        }
        let line = format_memory_line(&item);
        if used + line.len() > input.max_bytes {
            continue;
        }
        used += line.len();
        selected.push(item);
    }
    selected
}

/// Renders ranked memories inside `MEMORY_BEGIN` / `MEMORY_END` fences.
/// Returns `None` when `items` is empty.
pub fn render_structured_memories(items: &[RankedMemory]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut out = String::from(
        "## Repo memory (verified cross-task observations)\n\n\
         Historical observations from prior verified runs and operator rules. \
         The task spec and safety rules always take precedence.\n",
    );
    out.push_str(MEMORY_BEGIN);
    out.push('\n');
    for item in items {
        out.push_str(&format_memory_line(item));
    }
    out.push_str(MEMORY_END);
    out.push('\n');
    Some(out)
}

fn rendered_shell_bytes() -> usize {
    "## Repo memory (verified cross-task observations)\n\n\
     Historical observations from prior verified runs and operator rules. \
     The task spec and safety rules always take precedence.\n"
        .len()
        + MEMORY_BEGIN.len()
        + MEMORY_END.len()
        + 2
}

pub fn format_memory_line(item: &RankedMemory) -> String {
    let safe_content = neutralise(item.memory.content.trim()).replace(['\r', '\n'], " ");
    let safe_key = neutralise(&item.memory.key).replace(['\r', '\n'], " ");
    let safe_scope = neutralise(&item.memory.scope_glob).replace(['\r', '\n'], " ");
    format!(
        "- [{}:{} | scope={} | conf={}] {safe_content}\n",
        item.memory.category.as_str(),
        safe_key,
        safe_scope,
        item.effective_confidence
    )
}

fn scope_weight(mem: &RepoMemory, scope_paths: &[String]) -> u32 {
    if mem.scope_glob == "**" {
        return if mem.source_kind == MemorySourceKind::Cli
            && mem.category == MemoryCategory::Convention
        {
            1
        } else {
            0
        };
    }
    if scope_paths.is_empty() {
        return 0;
    }
    let prefix = mem.scope_glob.strip_suffix("/**");
    let mut best = 0u32;
    for path in scope_paths {
        if path == &mem.scope_glob
            || prefix.is_some_and(|p| path == p || path.starts_with(&format!("{p}/")))
        {
            return 3;
        }
        if glob_matches(&mem.scope_glob, path) {
            best = best.max(2);
        }
    }
    best
}

fn extract_tokens(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 4)
        .collect()
}

fn count_keyword_overlap(mem: &RepoMemory, task_tokens: &BTreeSet<String>) -> u32 {
    let mut mem_tokens = extract_tokens(&mem.key);
    mem_tokens.extend(extract_tokens(&mem.content));
    mem_tokens
        .into_iter()
        .filter(|t| task_tokens.contains(t))
        .count() as u32
}

/// Pure prune selection: identifies expired rows, rows below `below_confidence`,
/// and lowest-ranked overflow past [`MAX_MEMORIES_PER_REPO`].
pub fn select_prune_candidates(
    memories: &[RepoMemory],
    now: i64,
    below_confidence: u8,
    expired_only: bool,
) -> MemoryPruneSummary {
    let mut summary = MemoryPruneSummary::default();
    let mut survivors: Vec<(&RepoMemory, u8)> = Vec::new();
    for mem in memories {
        if mem.expires_at.is_some_and(|exp| exp <= now) {
            summary.expired += 1;
            summary.deleted_ids.push(mem.id);
            continue;
        }
        let eff = effective_confidence(mem.confidence, mem.updated_at, now);
        if !expired_only && eff < below_confidence {
            summary.low_confidence += 1;
            summary.deleted_ids.push(mem.id);
            continue;
        }
        survivors.push((mem, eff));
    }
    if !expired_only && survivors.len() > MAX_MEMORIES_PER_REPO {
        // Evict lowest `(effective_confidence, updated_at, id)` first.
        survivors.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.updated_at.cmp(&b.0.updated_at))
                .then_with(|| a.0.id.cmp(&b.0.id))
        });
        let excess = survivors.len() - MAX_MEMORIES_PER_REPO;
        for (mem, _) in survivors.into_iter().take(excess) {
            summary.over_cap += 1;
            summary.deleted_ids.push(mem.id);
        }
    }
    summary.deleted_ids.sort_unstable();
    summary
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn mk_mem(
        id: i64,
        cat: MemoryCategory,
        glob: &str,
        key: &str,
        conf: u8,
        upd: i64,
    ) -> RepoMemory {
        RepoMemory {
            id,
            repo_root: "/repo".into(),
            category: cat,
            scope_glob: glob.into(),
            key: key.into(),
            content: format!("Observation about {key} in {glob}"),
            confidence: conf,
            hits: 0,
            source_kind: if glob == "**" {
                MemorySourceKind::Cli
            } else {
                MemorySourceKind::GateRecovery
            },
            source_task_id: (glob != "**").then(|| format!("t-{id}")),
            created_at: upd,
            updated_at: upd,
            last_used_at: None,
            expires_at: None,
        }
    }

    #[test]
    fn decay_and_prune_evict_expired_and_low_confidence() {
        let now = 100 * 86_400;
        // 42 days old -> 3 steps * 3 = -9 confidence (25 -> 16 < 20).
        let stale = mk_mem(
            1,
            MemoryCategory::Pitfall,
            "src/**",
            "gate:lint",
            25,
            now - 42 * 86_400,
        );
        let mut expired = mk_mem(
            2,
            MemoryCategory::Pitfall,
            "src/**",
            "gate:test",
            90,
            now - 86_400,
        );
        expired.expires_at = Some(now - 1);
        let fresh = mk_mem(
            3,
            MemoryCategory::Convention,
            "**",
            "style",
            80,
            now - 86_400,
        );
        let summary = select_prune_candidates(&[stale, expired, fresh], now, 20, false);
        assert_eq!(summary.expired, 1);
        assert_eq!(summary.low_confidence, 1);
        assert_eq!(summary.deleted_ids, vec![1, 2]);
    }

    #[test]
    fn rank_prefers_scope_match_over_wildcard_and_respects_byte_cap() {
        let now = 10_000;
        let global = mk_mem(1, MemoryCategory::Convention, "**", "global_rule", 90, now);
        let scoped = mk_mem(
            2,
            MemoryCategory::Pitfall,
            "crates/db/**",
            "sqlite_wal",
            60,
            now,
        );
        let unrelated = mk_mem(3, MemoryCategory::Pitfall, "ios/**", "pods", 95, now);
        let ranked = rank_memories(
            &[global, scoped, unrelated],
            &MemoryRankInput {
                scope_paths: &["crates/db/src/schema.rs".into()],
                task_text: "update sqlite_wal migration",
                min_confidence: 40,
                top_n: 6,
                max_bytes: 2048,
                now,
            },
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].memory.id, 2);
        assert_eq!(ranked[1].memory.id, 1);
        let rendered = render_structured_memories(&ranked).unwrap();
        assert!(rendered.contains(MEMORY_BEGIN));
        assert!(rendered.contains(MEMORY_END));
        assert!(rendered.len() <= 2048);
    }
}
