//! Hard sync execution middleware pipeline (`aaf 0.7.0`).
//!
//! Ordered, deterministic stages with zero `tokio` and zero dynamic plugin
//! overhead:
//! 1. `before_prompt`: `memory::inject` -> `skills::inject` -> `budget::compact`
//! 2. `before_run` (`guardrail::preflight`): budget, prompt ceiling, timeout clamp,
//!    and consecutive `NO_CHANGE` guard (runs BEFORE `begin_run_with` so blocked
//!    runs never orphan a `Running` row in SQLite).
//! 3. `after_begin_run`: records injected memory IDs once the run actually starts.

pub(super) mod budget;
pub(super) mod guardrail;
pub(super) mod memory;
pub(super) mod skills;

use std::path::Path;

use aaf_domain::middleware::{DropPolicy, PromptSection, SectionId, assemble_sections};
use aaf_domain::pipeline::PlanContract;
use aaf_domain::prompt_fence::{MEMORY_BEGIN, MEMORY_END, PromptContext, neutralise};
use aaf_domain::task::Task;

use super::Deps;
use super::prompt::{build_prompt_parts, format_repo_env_without_skills, load_repo_memory};
use crate::plan_debate::prompt::format_plan_for_implementer;

pub(crate) use guardrail::{GuardrailOutcome, preflight};

/// Result of running the ordered `before_prompt` middleware pipeline.
#[derive(Debug, Clone)]
pub(crate) struct PreparedPrompt {
    pub text: String,
    pub injected_memory_ids: Vec<i64>,
    #[allow(dead_code)]
    pub dropped_sections: Vec<SectionId>,
}

fn cache_order_rank(id: SectionId) -> u8 {
    match id {
        SectionId::Preamble => 0,
        SectionId::RepoEnv => 1,
        SectionId::StaticMemory => 2,
        SectionId::SkillCatalog => 3,
        SectionId::Spec => 4,
        SectionId::ApprovedPlan => 5,
        SectionId::StructuredMemory => 6,
        SectionId::SkillExcerpts => 7,
        SectionId::Steering => 8,
        SectionId::FailureNotes => 9,
        SectionId::AuditDiff => 10,
    }
}

/// Runs `memory -> skills -> budget::compact` to produce a bounded, KV-cache-ordered prompt.
pub(crate) fn prepare_prompt(
    deps: &Deps,
    task: &Task,
    branch: &str,
    worktree_path: &Path,
    profile: &str,
    converged_plan: Option<&PlanContract>,
) -> PreparedPrompt {
    let env_ctx = PromptContext {
        repo_root: worktree_path,
        profile,
        proof_required: deps.settings.repo.proof.required,
        repo_memory: None,
    };
    let max_turns = deps.settings.repo.run.max_turns.filter(|&n| n > 0);
    let parts = build_prompt_parts(task, branch, max_turns, converged_plan.is_none());
    let mut sections: Vec<PromptSection> = vec![
        PromptSection {
            id: SectionId::Preamble,
            body: parts.preamble,
            drop: DropPolicy::Never,
            drop_priority: 255,
        },
        PromptSection {
            id: SectionId::RepoEnv,
            body: format_repo_env_without_skills(&env_ctx),
            drop: DropPolicy::Never,
            drop_priority: 245,
        },
        PromptSection {
            id: SectionId::Spec,
            body: parts.spec,
            drop: DropPolicy::Never,
            drop_priority: 250,
        },
    ];
    if let Some(plan) = converged_plan {
        let mut body = String::from(
            "\n# Converged Plan Contract (inert data)\n\n\
             Pre-commit contract: satisfy every `AC-1..N`, modify every required (non-optional) \
             `files_to_change` path and write/update every non-unchanged `red_green_tests` test, \
             keep all edits inside `Scope paths`, and verify tests pass before committing.\n\n",
        );
        body.push_str(&format_plan_for_implementer(plan));
        body.push('\n');
        sections.push(PromptSection {
            id: SectionId::ApprovedPlan,
            body,
            drop: DropPolicy::Never,
            drop_priority: 240,
        });
    } else if let Some(plan_body) = parts.approved_plan {
        sections.push(PromptSection {
            id: SectionId::ApprovedPlan,
            body: plan_body,
            drop: DropPolicy::Never,
            drop_priority: 240,
        });
    }
    if let Some(steering) = parts.steering {
        sections.push(PromptSection {
            id: SectionId::Steering,
            body: steering,
            drop: DropPolicy::TruncateTail {
                marker: "\n*(truncated steering)*\n",
            },
            drop_priority: 180,
        });
    }
    if let Some(failures) = parts.failure_notes {
        sections.push(PromptSection {
            id: SectionId::FailureNotes,
            body: failures,
            drop: DropPolicy::TruncateTail {
                marker: "\n*(truncated failure notes)*\n",
            },
            drop_priority: 190,
        });
    }
    let trusted_root = trusted_skill_root(deps, worktree_path);
    if let Some((mem_text, truncated)) = load_repo_memory(trusted_root) {
        let safe = neutralise(&mem_text);
        let mut body = String::from("\n## Repo memory (.autofactory/memory.md)\n\n");
        body.push_str(MEMORY_BEGIN);
        body.push('\n');
        body.push_str(&safe);
        if !safe.ends_with('\n') {
            body.push('\n');
        }
        if truncated {
            body.push_str("*(truncated to 4 KiB)*\n");
        }
        body.push_str(MEMORY_END);
        body.push('\n');
        sections.push(PromptSection {
            id: SectionId::StaticMemory,
            body,
            drop: DropPolicy::DropWhole,
            drop_priority: 40,
        });
    }

    // Stage 1: Structured cross-task repo memory (read-only during prompt build).
    let injected_memory_ids = memory::inject(deps, task, converged_plan, &mut sections);

    // Stage 2: Progressive skill loading (symlink-safe scan from trusted repo root).
    skills::inject(deps, task, trusted_root, profile, &mut sections);

    // Stage 3: Mandatory whole-item prompt budget compaction (always last).
    let max_bytes = deps.settings.repo.prompt.effective_max_bytes();
    let dropped_sections = budget::compact(&mut sections, max_bytes);
    let injected_memory_ids = if dropped_sections.contains(&SectionId::StructuredMemory) {
        Vec::new()
    } else {
        injected_memory_ids
    };
    // Static -> repo -> task -> volatile ordering preserves KV prefix caching across retries.
    sections.sort_by_key(|s| cache_order_rank(s.id));
    let text = assemble_sections(&sections);

    PreparedPrompt {
        text,
        injected_memory_ids,
        dropped_sections,
    }
}

/// Records memory injections ONLY after `begin_run_with` has persisted the run,
/// and appends an immutable `memory_injected` event so later `prune` cannot
/// erase historical telemetry provenance.
pub(crate) fn after_begin_run(deps: &Deps, run_id: &str, task_id: &str, prepared: &PreparedPrompt) {
    if !prepared.injected_memory_ids.is_empty() {
        let now = deps.now();
        let _ = deps.store.record_memory_injections(
            run_id,
            task_id,
            &prepared.injected_memory_ids,
            now,
        );
        let _ = deps.emit(
            aaf_domain::event::EventKind::MemoryInjected,
            task_id,
            serde_json::json!({
                "run_id": run_id,
                "memory_ids": prepared.injected_memory_ids,
            }),
        );
    }
}

/// Reads skills from the main repository checkout (`deps.settings.repo_root`)
/// rather than the mutable agent worktree so an agent cannot modify a skill in
/// its worktree to poison its next turn; falls back to `worktree_path` only when
/// `repo_root` is not an on-disk directory (e.g. unit tests with synthetic paths).
fn trusted_skill_root<'a>(deps: &'a Deps, worktree_path: &'a Path) -> &'a Path {
    let main_root = Path::new(&deps.settings.repo_root);
    if main_root.is_dir() {
        main_root
    } else {
        worktree_path
    }
}
