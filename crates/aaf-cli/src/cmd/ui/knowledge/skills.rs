//! Symlink-safe repo skill discovery and progressive match preview handlers
//! for the Cockpit UI Knowledge tab (`aaf 0.8.0`).

use std::path::Path;

use aaf_domain::ports::TaskStore;
use aaf_domain::skill_match::{MAX_CATALOG_SKILLS, match_skills};
use aaf_engine::config::effective_profile;
use aaf_engine::db::Db;
use aaf_engine::skills::{is_valid_profile, scan::scan_repo_skills};
use serde_json::{Value, json};

use super::{ensure_non_symlink_repo_root, resolve_knowledge_repo};
use crate::ctx::Ctx;

const MAX_MATCH_EXCERPT_CHARS: usize = 1500;

pub(in crate::cmd::ui) fn skills_list_json(
    db: Option<&Db>,
    scoped_repo: Option<&Path>,
    req_repo: Option<&str>,
) -> Result<Value, String> {
    let (_, selected) = resolve_knowledge_repo(db, scoped_repo, req_repo, false)?;
    let Some(repo_root) = selected else {
        return Ok(json!({
            "repo_root": null,
            "skills": [],
            "skipped_symlinks": 0,
            "skipped_oversized": 0,
        }));
    };
    let path = ensure_non_symlink_repo_root(&repo_root)?;
    let scan = scan_repo_skills(path);
    let items: Vec<Value> = scan
        .skills
        .iter()
        .map(|s| {
            json!({
                "name": s.frontmatter.name,
                "description": s.frontmatter.description,
                "source_dir": s.source_dir,
                "valid_frontmatter": s.frontmatter.valid_frontmatter,
                "triggers": s.frontmatter.triggers,
                "paths": s.frontmatter.paths,
                "profiles": s.frontmatter.profiles,
            })
        })
        .collect();
    Ok(json!({
        "repo_root": repo_root,
        "skills": items,
        "skipped_symlinks": scan.skipped_symlinks,
        "skipped_oversized": scan.skipped_oversized,
    }))
}

pub(in crate::cmd::ui) fn skills_match_json(
    ctx: &Ctx,
    db: Option<&Db>,
    scoped_repo: Option<&Path>,
    body: &Value,
) -> Result<Value, String> {
    let req_repo = body["repo_root"].as_str();
    let (_, selected) = resolve_knowledge_repo(db, scoped_repo, req_repo, false)?;
    let repo_root = selected.ok_or_else(|| "invalid: repo_root is required".to_string())?;
    let path = ensure_non_symlink_repo_root(&repo_root)?;
    let eff = ctx.load_config(path).ok();
    let profile = match body["profile"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => {
            if !is_valid_profile(p) {
                return Err(format!("invalid: unknown profile {p:?}"));
            }
            p.to_string()
        }
        None => eff
            .as_ref()
            .map(|c| effective_profile(&c.repo, path))
            .unwrap_or_else(|| "auto".to_string()),
    };

    let (title, spec_text, scope_paths) = if let Some(tid) = body["task_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let db = db.ok_or_else(|| format!("not found: task {tid}"))?;
        let task = db
            .get_task(tid)
            .map_err(|_| format!("not found: task {tid}"))?;
        if task.repo_root != repo_root {
            return Err(format!("not found: task {tid}"));
        }
        let combined = format!(
            "{}\n{}",
            task.spec.description,
            task.spec.acceptance.join("\n")
        );
        (task.title, combined, task.scope_paths)
    } else {
        let title = body["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid: pass either task_id or title".to_string())?
            .to_string();
        let spec = body["spec"].as_str().unwrap_or("").to_string();
        let scopes: Vec<String> = body["scope"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        (title, spec, scopes)
    };

    let scan = scan_repo_skills(path);
    let top_k = eff.as_ref().map_or(2, |c| {
        if c.repo.skills.progressive {
            c.repo.skills.effective_top_k()
        } else {
            0
        }
    });
    let plan = match_skills(
        &scan.skills,
        &title,
        &spec_text,
        &scope_paths,
        &profile,
        top_k,
        MAX_CATALOG_SKILLS,
    );
    let inlined_json: Vec<Value> = plan
        .inlined
        .iter()
        .map(|m| {
            let excerpt: String = m.body.chars().take(MAX_MATCH_EXCERPT_CHARS).collect();
            json!({
                "name": m.name,
                "description": m.description,
                "source_dir": m.source_dir,
                "score": m.score,
                "path_hit": m.path_hit,
                "trigger_hits": m.trigger_hits,
                "excerpt": excerpt,
            })
        })
        .collect();
    Ok(json!({
        "repo_root": repo_root,
        "profile": profile,
        "skipped_symlinks": scan.skipped_symlinks,
        "skipped_oversized": scan.skipped_oversized,
        "catalog": plan.catalog,
        "inlined": inlined_json,
    }))
}
