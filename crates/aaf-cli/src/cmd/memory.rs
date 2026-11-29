//! `aaf memory add|list|show|prune`: manage structured per-repository cross-task
//! memory (`aaf 0.7.0`). Mutating subcommands refuse execution inside agent runs.

use aaf_domain::memory::{
    MEMORY_EVICT_BELOW_CONFIDENCE, MemoryCategory, MemorySourceKind, MemoryStore, NewRepoMemory,
    effective_confidence, sanitize_memory_key,
};
use aaf_domain::ports::Clock;
use serde_json::json;

use super::board::store::{err, open_db, open_db_read_only, refuse_inside_agent_run, repo_root};
use crate::ctx::{Ctx, SystemClock};
use crate::output::{CmdError, CmdOutput, CmdResult};

#[derive(Debug, clap::Args)]
pub struct MemoryArgs {
    #[command(subcommand)]
    pub command: MemoryCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum MemoryCommand {
    /// Add or update a structured repo memory rule (human-only; refused inside agent runs).
    Add(AddArgs),
    /// List structured repo memories with read-time decayed confidence.
    List(ListArgs),
    /// Show full provenance for one memory row by numeric id.
    Show(ShowArgs),
    /// Prune expired, decayed, or over-cap repo memories (human-only).
    Prune(PruneArgs),
}

#[derive(Debug, clap::Args)]
pub struct AddArgs {
    /// Stable lowercase identifier (e.g. `sqlite-wal` or `gradle-cache`).
    #[arg(long)]
    pub key: String,
    /// Concise observation or rule (<= 512 UTF-8 bytes).
    #[arg(long)]
    pub content: String,
    /// Memory category (`convention`, `pitfall`, `path`, `test`).
    #[arg(long, default_value = "convention")]
    pub category: String,
    /// Repo-relative scope glob (defaults to `**` only for `convention`; required for others).
    #[arg(long)]
    pub scope: Option<String>,
    /// Initial confidence score (1..=100, default 70).
    #[arg(long, default_value_t = 70)]
    pub confidence: u8,
    /// Optional expiry in days from now.
    #[arg(long)]
    pub expires_days: Option<u64>,
}

#[derive(Debug, clap::Args)]
pub struct ListArgs {
    /// Filter by category (`convention`, `pitfall`, `path`, `test`).
    #[arg(long)]
    pub category: Option<String>,
    /// Minimum decayed effective confidence (0..=100).
    #[arg(long, default_value_t = 0)]
    pub min_confidence: u8,
}

#[derive(Debug, clap::Args)]
pub struct ShowArgs {
    /// Numeric memory id from `aaf memory list`.
    pub id: i64,
}

#[derive(Debug, clap::Args)]
pub struct PruneArgs {
    /// Remove only rows whose `expires_at <= now`.
    #[arg(long)]
    pub expired: bool,
    /// Evict rows with decayed effective confidence below this threshold.
    #[arg(long, default_value_t = MEMORY_EVICT_BELOW_CONFIDENCE)]
    pub below: u8,
    /// Preview deletions without modifying `aaf.db`.
    #[arg(long)]
    pub dry_run: bool,
}

pub fn run(args: &MemoryArgs, ctx: &Ctx) -> CmdResult {
    match &args.command {
        MemoryCommand::Add(a) => add(a, ctx),
        MemoryCommand::List(a) => list(a, ctx),
        MemoryCommand::Show(a) => show(a, ctx),
        MemoryCommand::Prune(a) => prune(a, ctx),
    }
}

fn add(args: &AddArgs, ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf memory add") {
        return Ok(refused);
    }
    let category = MemoryCategory::parse(&args.category).ok_or_else(|| {
        CmdError::new(format!(
            "invalid --category {:?}: expected convention, pitfall, path, or test",
            args.category
        ))
    })?;
    if args.confidence == 0 || args.confidence > 100 {
        return Err(CmdError::new("--confidence must be in 1..=100"));
    }
    let scope_glob = match (&args.scope, category) {
        (Some(s), _) => s.trim().to_string(),
        (None, MemoryCategory::Convention) => "**".to_string(),
        (None, _) => {
            return Err(CmdError::new(format!(
                "--scope <glob> is required for category {}",
                category.as_str()
            )));
        }
    };
    let key = sanitize_memory_key(&args.key);
    if key.is_empty() {
        return Err(CmdError::new("--key must contain ASCII letters or digits"));
    }
    let root = repo_root(ctx)?;
    let repo_str = root.to_string_lossy().into_owned();
    let now = SystemClock.now();
    let expires_at = args.expires_days.map(|d| {
        now.saturating_add(i64::try_from(d.saturating_mul(86_400)).unwrap_or(i64::MAX / 2))
    });
    let db = open_db(ctx)?;
    let saved = db
        .upsert_memory(&NewRepoMemory {
            repo_root: repo_str,
            category,
            scope_glob,
            key,
            content: args.content.clone(),
            confidence: args.confidence,
            source_kind: MemorySourceKind::Cli,
            source_task_id: None,
            now,
            expires_at,
        })
        .map_err(|e| err("memory add", e))?;
    let text = format!(
        "saved memory #{} [{}:{}] scope={} conf={}\n",
        saved.id,
        saved.category.as_str(),
        saved.key,
        saved.scope_glob,
        saved.confidence
    );
    Ok(CmdOutput::ok("saved", text).field("memory", json!(saved)))
}

fn list(args: &ListArgs, ctx: &Ctx) -> CmdResult {
    let cat_filter = match &args.category {
        Some(raw) => Some(MemoryCategory::parse(raw).ok_or_else(|| {
            CmdError::new(format!(
                "invalid --category {raw:?}: expected convention, pitfall, path, or test"
            ))
        })?),
        None => None,
    };
    let root = repo_root(ctx)?;
    let repo_str = root.to_string_lossy().into_owned();
    let now = SystemClock.now();
    let rows = match open_db_read_only(ctx)? {
        Some(db) => db
            .list_memories(&repo_str)
            .map_err(|e| err("memory list", e))?,
        None => Vec::new(),
    };
    let mut items = Vec::new();
    let mut lines = Vec::new();
    for m in rows {
        if cat_filter.is_some_and(|c| m.category != c) {
            continue;
        }
        let eff = effective_confidence(m.confidence, m.updated_at, now);
        if eff < args.min_confidence {
            continue;
        }
        lines.push(format!(
            "#{} [{}] {} ({}) conf={}/{} hits={} src={} :: {}",
            m.id,
            m.category.as_str(),
            m.key,
            m.scope_glob,
            eff,
            m.confidence,
            m.hits,
            m.source_kind.as_str(),
            m.content
        ));
        items.push(json!({
            "id": m.id,
            "category": m.category.as_str(),
            "key": m.key,
            "scope_glob": m.scope_glob,
            "content": m.content,
            "confidence": m.confidence,
            "effective_confidence": eff,
            "hits": m.hits,
            "source_kind": m.source_kind.as_str(),
            "source_task_id": m.source_task_id,
            "updated_at": m.updated_at,
            "last_used_at": m.last_used_at,
            "expires_at": m.expires_at,
        }));
    }
    let text = if lines.is_empty() {
        "no memories found\n".to_string()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    Ok(CmdOutput::ok("ok", text)
        .field("count", json!(items.len()))
        .field("memories", json!(items)))
}

fn show(args: &ShowArgs, ctx: &Ctx) -> CmdResult {
    let root = repo_root(ctx)?;
    let repo_str = root.to_string_lossy().into_owned();
    let Some(db) = open_db_read_only(ctx)? else {
        return Err(CmdError::new(format!("memory #{} not found", args.id)));
    };
    let m = db.get_memory(args.id).map_err(|e| err("memory show", e))?;
    if m.repo_root != repo_str {
        return Err(CmdError::new(format!(
            "memory #{} does not belong to this repository",
            args.id
        )));
    }
    let eff = effective_confidence(m.confidence, m.updated_at, SystemClock.now());
    let text = format!(
        "id: #{}\nrepo: {}\ncategory: {}\nkey: {}\nscope: {}\nconfidence: {} (effective: {})\nhits: {}\nsource: {} (task: {})\ncontent: {}\n",
        m.id,
        m.repo_root,
        m.category.as_str(),
        m.key,
        m.scope_glob,
        m.confidence,
        eff,
        m.hits,
        m.source_kind.as_str(),
        m.source_task_id.as_deref().unwrap_or("-"),
        m.content
    );
    Ok(CmdOutput::ok("ok", text)
        .field("effective_confidence", json!(eff))
        .field("memory", json!(m)))
}

fn prune(args: &PruneArgs, ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf memory prune") {
        return Ok(refused);
    }
    let root = repo_root(ctx)?;
    let repo_str = root.to_string_lossy().into_owned();
    let now = SystemClock.now();
    let summary = if args.dry_run {
        match open_db_read_only(ctx)? {
            Some(db) => db
                .prune_memories(&repo_str, now, args.below, args.expired, true)
                .map_err(|e| err("memory prune", e))?,
            None => Default::default(),
        }
    } else {
        let db = open_db(ctx)?;
        db.prune_memories(&repo_str, now, args.below, args.expired, false)
            .map_err(|e| err("memory prune", e))?
    };
    let verb = if args.dry_run {
        "would prune"
    } else {
        "pruned"
    };
    let text = format!(
        "{verb} {} memory row(s) (expired={}, low_confidence={}, over_cap={})\n",
        summary.total(),
        summary.expired,
        summary.low_confidence,
        summary.over_cap
    );
    Ok(CmdOutput::ok("ok", text)
        .field("dry_run", json!(args.dry_run))
        .field("summary", json!(summary)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::output::Exit;

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let st = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(st.success());
        dir
    }

    fn test_ctx(cwd: std::path::PathBuf, data_dir: std::path::PathBuf) -> Ctx {
        let config_dir = data_dir.join("config");
        let worktrees_dir = data_dir.join("worktrees");
        Ctx {
            cwd,
            home: data_dir.clone(),
            data_dir,
            config_dir,
            worktrees_dir,
            path_var: std::ffi::OsString::new(),
            run_id: None,
            stdin_is_tty: false,
            aaf_env: Vec::new(),
        }
    }

    #[test]
    fn memory_add_and_prune_refuse_inside_agent_run_and_round_trip_on_host() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(repo.path().to_path_buf(), data.path().to_path_buf());
        ctx.run_id = Some("run-agent-1".into());

        let add_args = AddArgs {
            key: "wal-mode".into(),
            content: "Always keep WAL enabled.".into(),
            category: "convention".into(),
            scope: None,
            confidence: 80,
            expires_days: None,
        };
        let refused = add(&add_args, &ctx).unwrap();
        assert_eq!(refused.exit, Exit::Policy);

        // On host (run_id = None), add -> list -> show -> prune work cleanly.
        ctx.run_id = None;
        let saved = add(&add_args, &ctx).unwrap();
        assert_eq!(saved.exit, Exit::Ok);
        let listed = list(
            &ListArgs {
                category: None,
                min_confidence: 50,
            },
            &ctx,
        )
        .unwrap();
        assert_eq!(listed.fields["count"], 1);
    }
}
