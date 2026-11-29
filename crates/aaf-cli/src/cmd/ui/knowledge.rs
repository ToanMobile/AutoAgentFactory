//! Cockpit UI Knowledge (Memory & Skills) backend handlers (`aaf 0.8.0`).
//!
//! Security invariants:
//! - Every `?repo=` / `repo_root` is validated strictly by exact string match
//!   against the allowlist (`tasks.repo_root ∪ repo_memories.repo_root ∪ --repo`).
//! - Never accepts arbitrary filesystem paths or symlinked repo roots before
//!   scanning skills.
//! - Operator mutations ALWAYS force `source_kind = Cli`, `source_task_id = None`,
//!   `confidence in 1..=100`, refuse `--read-only`, and refuse inside `AAF_RUN_ID`.
//! - Read-only schema v7 DBs return `{ "available": false, "schema_version": 7 }`
//!   and never auto-migrate.

mod skills;
pub(super) use skills::{skills_list_json, skills_match_json};

use std::fs;
use std::path::Path;

use aaf_domain::memory::{
    MEMORY_EVICT_BELOW_CONFIDENCE, MemoryCategory, MemorySourceKind, MemoryStore, NewRepoMemory,
    effective_confidence, sanitize_memory_key,
};
use aaf_engine::db::Db;
use aaf_engine::telemetry::memory_effect::{
    MAX_KNOWLEDGE_WINDOW_HOURS, compute_repo_knowledge_summary,
};
use serde_json::{Value, json};

use crate::cmd::board::store::{open_db, refuse_inside_agent_run};
use crate::ctx::Ctx;

const MEMORY_SCHEMA_VERSION: i64 = 8;

/// Exact-match repository allowlist: `tasks.repo_root ∪ repo_memories.repo_root ∪ scoped_repo`.
pub(super) fn allowed_knowledge_repos(db: Option<&Db>, scoped_repo: Option<&Path>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(root) = scoped_repo.and_then(Path::to_str)
        && !root.trim().is_empty()
    {
        out.push(root.to_string());
        return out;
    }
    if let Some(db) = db {
        if let Ok(summary) = db.repo_task_summary(None) {
            for (root, _, _) in summary {
                if !root.trim().is_empty() {
                    out.push(root);
                }
            }
        }
        if let Ok(mem_repos) = db.list_memory_repos() {
            for root in mem_repos {
                if !root.trim().is_empty() {
                    out.push(root);
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Resolves an optional requested repo strictly against [`allowed_knowledge_repos`].
fn resolve_knowledge_repo(
    db: Option<&Db>,
    scoped_repo: Option<&Path>,
    requested: Option<&str>,
    require_explicit_if_unscoped: bool,
) -> Result<(Vec<String>, Option<String>), String> {
    let repos = allowed_knowledge_repos(db, scoped_repo);
    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if req.contains('\0') || req.split(['/', '\\']).any(|seg| seg == "..") {
            return Err("invalid: malformed repository path".into());
        }
        if repos.iter().any(|r| r == req) {
            return Ok((repos, Some(req.to_string())));
        }
        return Err("invalid: unknown repository scope".into());
    }
    if let Some(fixed) = scoped_repo.and_then(Path::to_str) {
        return Ok((repos, Some(fixed.to_string())));
    }
    if require_explicit_if_unscoped {
        return Err("invalid: repo_root is required".into());
    }
    let first = repos.first().cloned();
    Ok((repos, first))
}

fn ensure_non_symlink_repo_root(repo_root: &str) -> Result<&Path, String> {
    let p = Path::new(repo_root);
    let meta = fs::symlink_metadata(p)
        .map_err(|_| "invalid: repository directory is not accessible".to_string())?;
    if meta.file_type().is_symlink() {
        return Err("invalid: symlinked repository root is not allowed".into());
    }
    if !meta.is_dir() {
        return Err("invalid: repository root is not a directory".into());
    }
    Ok(p)
}

fn check_mutation_policy(ctx: &Ctx, read_only: bool, op: &str) -> Result<(), String> {
    if read_only {
        return Err("refused: server is running in read-only mode".into());
    }
    if refuse_inside_agent_run(ctx, op).is_some() {
        return Err(format!("refused: {op} is forbidden inside an agent run"));
    }
    Ok(())
}

pub(super) fn list_memories_json(
    db: Option<&Db>,
    scoped_repo: Option<&Path>,
    req_repo: Option<&str>,
    category: Option<&str>,
    status: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let (repos, selected) = resolve_knowledge_repo(db, scoped_repo, req_repo, false)?;
    let Some(db) = db else {
        return Ok(json!({
            "available": false,
            "schema_version": 0,
            "repos": repos,
            "repo_root": selected,
            "memories": [],
        }));
    };
    let schema = db.schema_version();
    if schema < MEMORY_SCHEMA_VERSION {
        return Ok(json!({
            "available": false,
            "schema_version": schema,
            "repos": repos,
            "repo_root": selected,
            "memories": [],
        }));
    }
    let Some(repo_root) = selected else {
        return Ok(json!({
            "available": true,
            "schema_version": schema,
            "repos": repos,
            "repo_root": null,
            "memories": [],
        }));
    };
    let cat_filter = match category.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(
            MemoryCategory::parse(raw)
                .ok_or_else(|| format!("invalid: unknown category {raw:?}"))?,
        ),
        None => None,
    };
    let status_filter = status.map(str::trim).unwrap_or("all");
    if !matches!(status_filter, "" | "all" | "active" | "expired") {
        return Err(format!("invalid: unknown status filter {status_filter:?}"));
    }

    let rows = db.list_memories(&repo_root).map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    for m in rows {
        if cat_filter.is_some_and(|c| m.category != c) {
            continue;
        }
        let eff = effective_confidence(m.confidence, m.updated_at, now);
        let is_stale =
            m.expires_at.is_some_and(|exp| exp <= now) || eff < MEMORY_EVICT_BELOW_CONFIDENCE;
        if status_filter == "active" && is_stale {
            continue;
        }
        if status_filter == "expired" && !is_stale {
            continue;
        }
        items.push(json!({
            "id": m.id,
            "repo_root": m.repo_root,
            "category": m.category.as_str(),
            "scope_glob": m.scope_glob,
            "key": m.key,
            "content": m.content,
            "confidence": m.confidence,
            "effective_confidence": eff,
            "hits": m.hits,
            "source_kind": m.source_kind.as_str(),
            "source_task_id": m.source_task_id,
            "created_at": m.created_at,
            "updated_at": m.updated_at,
            "last_used_at": m.last_used_at,
            "expires_at": m.expires_at,
            "stale": is_stale,
        }));
    }
    Ok(json!({
        "available": true,
        "schema_version": schema,
        "repos": repos,
        "repo_root": repo_root,
        "count": items.len(),
        "memories": items,
    }))
}

pub(super) fn create_memory_json(
    ctx: &Ctx,
    scoped_repo: Option<&Path>,
    read_only: bool,
    body: &Value,
    now: i64,
) -> Result<Value, String> {
    check_mutation_policy(ctx, read_only, "ui memory add")?;
    let db = open_db(ctx).map_err(|e| e.message)?;
    let req_repo = body["repo_root"].as_str();
    let (_, selected) = resolve_knowledge_repo(Some(&db), scoped_repo, req_repo, true)?;
    let repo_root = selected.ok_or_else(|| "invalid: repo_root is required".to_string())?;

    let raw_cat = body["category"].as_str().unwrap_or("convention");
    let category = MemoryCategory::parse(raw_cat)
        .ok_or_else(|| format!("invalid: unknown category {raw_cat:?}"))?;
    let key = sanitize_memory_key(body["key"].as_str().unwrap_or(""));
    if key.is_empty() {
        return Err("invalid: key is required".into());
    }
    let content = body["content"].as_str().unwrap_or("").trim().to_string();
    let scope_glob = body["scope_glob"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if category == MemoryCategory::Convention {
                "**".to_string()
            } else {
                String::new()
            }
        });
    let conf_u64 = body["confidence"].as_u64().unwrap_or(80);
    if !(1..=100).contains(&conf_u64) {
        return Err("invalid: confidence must be in 1..=100".into());
    }
    let confidence = u8::try_from(conf_u64).unwrap_or(80);
    let expires_at = body["expires_days"]
        .as_u64()
        .filter(|&d| d > 0)
        .map(|d| now.saturating_add(i64::try_from(d.min(3650)).unwrap_or(3650) * 86_400));

    // Anti-poisoning: ALWAYS force operator provenance (`Cli`, `source_task_id = None`),
    // ignoring any client-supplied `source_kind` or `source_task_id`.
    let outcome = db
        .upsert_memory_with_evictions(&NewRepoMemory {
            repo_root,
            category,
            scope_glob,
            key,
            content,
            confidence,
            source_kind: MemorySourceKind::Cli,
            source_task_id: None,
            now,
            expires_at,
        })
        .map_err(|e| format!("invalid: {e}"))?;
    let eff = effective_confidence(outcome.memory.confidence, outcome.memory.updated_at, now);
    Ok(json!({
        "memory": outcome.memory,
        "effective_confidence": eff,
        "evicted_ids": outcome.evicted_ids,
    }))
}

pub(super) fn update_memory_json(
    ctx: &Ctx,
    scoped_repo: Option<&Path>,
    read_only: bool,
    id: i64,
    body: &Value,
    now: i64,
) -> Result<Value, String> {
    check_mutation_policy(ctx, read_only, "ui memory update")?;
    let db = open_db(ctx).map_err(|e| e.message)?;
    let req_repo = body["repo_root"].as_str();
    let (_, selected) = resolve_knowledge_repo(Some(&db), scoped_repo, req_repo, true)?;
    let repo_root = selected.ok_or_else(|| "invalid: repo_root is required".to_string())?;

    let content = body["content"].as_str().unwrap_or("");
    let conf_u64 = body["confidence"]
        .as_u64()
        .ok_or_else(|| "invalid: confidence is required (1..=100)".to_string())?;
    if !(1..=100).contains(&conf_u64) {
        return Err("invalid: confidence must be in 1..=100".into());
    }
    let confidence = u8::try_from(conf_u64).unwrap_or(80);
    let expires_at = if body.get("expires_days").is_some_and(Value::is_null) {
        None
    } else if let Some(d) = body["expires_days"].as_u64().filter(|&d| d > 0) {
        Some(now.saturating_add(i64::try_from(d.min(3650)).unwrap_or(3650) * 86_400))
    } else {
        db.get_memory(id)
            .ok()
            .filter(|m| m.repo_root == repo_root)
            .and_then(|m| m.expires_at)
    };

    let updated = db
        .update_memory_by_id(&repo_root, id, content, confidence, expires_at, now)
        .map_err(|e| format!("invalid: {e}"))?
        .ok_or_else(|| format!("not found: memory #{id}"))?;
    let eff = effective_confidence(updated.confidence, updated.updated_at, now);
    Ok(json!({
        "memory": updated,
        "effective_confidence": eff,
    }))
}

pub(super) fn delete_memory_json(
    ctx: &Ctx,
    scoped_repo: Option<&Path>,
    read_only: bool,
    id: i64,
    req_repo: Option<&str>,
) -> Result<Value, String> {
    check_mutation_policy(ctx, read_only, "ui memory delete")?;
    let db = open_db(ctx).map_err(|e| e.message)?;
    let (_, selected) = resolve_knowledge_repo(Some(&db), scoped_repo, req_repo, true)?;
    let repo_root = selected.ok_or_else(|| "invalid: repo_root is required".to_string())?;
    let deleted = db
        .delete_memory(&repo_root, id)
        .map_err(|e| e.to_string())?;
    if !deleted {
        return Err(format!("not found: memory #{id}"));
    }
    Ok(json!({ "deleted_id": id, "repo_root": repo_root }))
}

pub(super) fn prune_preview_json(
    db: Option<&Db>,
    scoped_repo: Option<&Path>,
    req_repo: Option<&str>,
    below: Option<u8>,
    expired_only: bool,
    now: i64,
) -> Result<Value, String> {
    let (_, selected) = resolve_knowledge_repo(db, scoped_repo, req_repo, false)?;
    let Some(db) = db else {
        return Ok(json!({ "available": false, "schema_version": 0, "dry_run": true }));
    };
    let schema = db.schema_version();
    if schema < MEMORY_SCHEMA_VERSION {
        return Ok(json!({ "available": false, "schema_version": schema, "dry_run": true }));
    }
    let Some(repo_root) = selected else {
        return Err("invalid: no repository selected".into());
    };
    let threshold = below.unwrap_or(MEMORY_EVICT_BELOW_CONFIDENCE);
    let summary = db
        .prune_memories(&repo_root, now, threshold, expired_only, true)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "available": true,
        "schema_version": schema,
        "repo_root": repo_root,
        "dry_run": true,
        "summary": summary,
    }))
}

pub(super) fn prune_apply_json(
    ctx: &Ctx,
    scoped_repo: Option<&Path>,
    read_only: bool,
    body: &Value,
    now: i64,
) -> Result<Value, String> {
    check_mutation_policy(ctx, read_only, "ui memory prune")?;
    let db = open_db(ctx).map_err(|e| e.message)?;
    let schema = db.schema_version();
    if schema < MEMORY_SCHEMA_VERSION {
        return Err(format!(
            "invalid: memory store unavailable on schema v{schema}"
        ));
    }
    let req_repo = body["repo_root"].as_str();
    let (_, selected) = resolve_knowledge_repo(Some(&db), scoped_repo, req_repo, true)?;
    let repo_root = selected.ok_or_else(|| "invalid: repo_root is required".to_string())?;
    let threshold = body["below"]
        .as_u64()
        .and_then(|v| u8::try_from(v.min(100)).ok())
        .unwrap_or(MEMORY_EVICT_BELOW_CONFIDENCE);
    let expired_only = body["expired_only"].as_bool().unwrap_or(false);
    let summary = db
        .prune_memories(&repo_root, now, threshold, expired_only, false)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "available": true,
        "schema_version": schema,
        "repo_root": repo_root,
        "dry_run": false,
        "summary": summary,
    }))
}

pub(super) fn summary_json(
    db: Option<&Db>,
    scoped_repo: Option<&Path>,
    req_repo: Option<&str>,
    since_hours: Option<u64>,
    now: i64,
) -> Result<Value, String> {
    let (_, selected) = resolve_knowledge_repo(db, scoped_repo, req_repo, false)?;
    let Some(db) = db else {
        return Ok(json!({ "available": false, "schema_version": 0 }));
    };
    let schema = db.schema_version();
    let Some(repo_root) = selected else {
        return Ok(
            json!({ "available": schema >= MEMORY_SCHEMA_VERSION, "schema_version": schema }),
        );
    };
    if schema < MEMORY_SCHEMA_VERSION {
        return Ok(json!({
            "available": false,
            "schema_version": schema,
            "repo_root": repo_root,
        }));
    }
    let hours = since_hours
        .unwrap_or(MAX_KNOWLEDGE_WINDOW_HOURS)
        .min(MAX_KNOWLEDGE_WINDOW_HOURS);
    let since_ts = Some(now.saturating_sub(i64::try_from(hours).unwrap_or(2160) * 3600));
    let memories = db.list_memories(&repo_root).map_err(|e| e.to_string())?;
    let events = db
        .recent_events(Some(&repo_root), u32::MAX)
        .map_err(|e| e.to_string())?;
    let ledger = db
        .memory_injection_pairs_for_repo(&repo_root)
        .map_err(|e| e.to_string())?;
    let reinforcements = db
        .memory_reinforcement_count_for_repo(&repo_root, since_ts)
        .map_err(|e| e.to_string())?;
    let summary = compute_repo_knowledge_summary(
        &repo_root,
        schema,
        &memories,
        &events,
        &ledger,
        reinforcements,
        since_ts,
        now,
    );
    serde_json::to_value(summary).map_err(|e| e.to_string())
}
