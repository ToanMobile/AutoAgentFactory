//! Stage 2 (`before_prompt`): symlink-safe 2-tier progressive skill injection.

use std::path::Path;

use aaf_domain::middleware::{DropPolicy, PromptSection, SectionId};
use aaf_domain::skill_match::{
    MAX_CATALOG_SKILLS, match_skills, render_skill_catalog, render_skill_excerpts,
};
use aaf_domain::task::Task;

use super::super::Deps;
use crate::skills::scan::scan_repo_skills;

/// Scans skills from `skill_root`, ranks them against task spec/scope/profile,
/// and appends:
/// - Tier 1: compact catalog (`SkillCatalog`, drop_priority 25)
/// - Tier 2: fenced excerpts for top-K high-signal skills (`SkillExcerpts`, drop_priority 10)
pub(super) fn inject(
    deps: &Deps,
    task: &Task,
    skill_root: &Path,
    profile: &str,
    sections: &mut Vec<PromptSection>,
) {
    let scan = scan_repo_skills(skill_root);
    if scan.skills.is_empty() {
        return;
    }
    let cfg = &deps.settings.repo.skills;
    let spec_text = format!(
        "{}\n{}",
        task.spec.description,
        task.spec.acceptance.join("\n")
    );
    let fallback_scopes: Vec<String> = if task.scope_paths.is_empty() {
        super::super::plan_job::latest_converged_plan(deps, &task.id)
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
    let plan = match_skills(
        &scan.skills,
        &task.title,
        &spec_text,
        effective_scopes,
        profile,
        if cfg.progressive {
            cfg.effective_top_k()
        } else {
            0
        },
        MAX_CATALOG_SKILLS,
    );
    if let Some(catalog) = render_skill_catalog(&plan.catalog, cfg.progressive) {
        sections.push(PromptSection {
            id: SectionId::SkillCatalog,
            body: format!("\n{catalog}"),
            drop: DropPolicy::DropWhole,
            drop_priority: 25,
        });
    }
    if cfg.progressive
        && let Some(excerpts) = render_skill_excerpts(&plan.inlined, cfg.effective_inline_bytes())
    {
        sections.push(PromptSection {
            id: SectionId::SkillExcerpts,
            body: format!("\n{excerpts}"),
            drop: DropPolicy::DropWhole,
            drop_priority: 10,
        });
    }
}
