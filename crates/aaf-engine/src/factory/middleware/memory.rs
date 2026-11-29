//! Stage 1 (`before_prompt`): relevance-ranked structured repo memory injection.

use aaf_domain::memory::rank::{MemoryRankInput, rank_memories, render_structured_memories};
use aaf_domain::middleware::{DropPolicy, PromptSection, SectionId};
use aaf_domain::task::Task;

use super::super::Deps;

/// Queries structured repo memories (read-only), ranks by scope specificity and
/// keyword overlap, and appends a fenced `StructuredMemory` section capped at
/// `repo.memory.effective_inject_bytes()`. Returns the injected memory IDs.
pub(super) fn inject(deps: &Deps, task: &Task, sections: &mut Vec<PromptSection>) -> Vec<i64> {
    let cfg = &deps.settings.repo.memory;
    if !cfg.enabled {
        return Vec::new();
    }
    let Ok(all) = deps.store.list_repo_memories(&task.repo_root) else {
        return Vec::new();
    };
    if all.is_empty() {
        return Vec::new();
    }
    let task_text = format!(
        "{}\n{}\n{}",
        task.title,
        task.spec.description,
        task.spec.acceptance.join("\n")
    );
    let ranked = rank_memories(
        &all,
        &MemoryRankInput {
            scope_paths: &task.scope_paths,
            task_text: &task_text,
            min_confidence: cfg.min_confidence,
            top_n: cfg.inject_top_n,
            max_bytes: cfg.effective_inject_bytes(),
            now: deps.now(),
        },
    );
    let Some(rendered) = render_structured_memories(&ranked) else {
        return Vec::new();
    };
    let ids: Vec<i64> = ranked.iter().map(|r| r.memory.id).collect();
    sections.push(PromptSection {
        id: SectionId::StructuredMemory,
        body: format!("\n{rendered}"),
        drop: DropPolicy::DropWhole,
        drop_priority: 20,
    });
    ids
}
