//! `aaf board add|list|show|unblock|unfreeze|rework|cancel|split|dep|graph|approve-plan`
//! (docs/PLAN.md C.10): the task board in the SQLite store, used through the port traits.

mod adopt;
mod adopt_view;
mod approve_plan;
mod cancel;
mod dag;
mod done;
pub(crate) mod github;
mod rework;
pub(crate) mod split;
pub(crate) mod store;
mod trace;
mod undo_steer;

use std::collections::HashSet;

use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::ports::{BudgetStore, Clock, EventSink, PortError, RunStore, TaskStore};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::detector::repro::DEFAULT_RUNS;
use aaf_engine::factory::adapters::SystemClock;
use aaf_engine::factory::schedule_order::normalize_scope;
use aaf_engine::factory::{is_frozen, is_repo_frozen, unfreeze, unfreeze_repo};
use serde_json::{Value, json};

use self::store::{err, open_db, open_db_read_only, refuse_inside_agent_run, repo_root};
use crate::cmd::task_ops::{TaskOpError, unblock_task};
use crate::ctx::Ctx;
use crate::output::{CmdError, CmdOutput, CmdResult};

const SHOWN_EVENTS: u32 = 20;
const MAX_TITLE_CHARS: usize = 200;

#[derive(Debug, clap::Args)]
pub struct BoardArgs {
    #[command(subcommand)]
    pub command: BoardCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum BoardCommand {
    /// Add a Ready task for the repository of the current directory.
    Add(AddArgs),
    /// Hand an open pull request to the factory's adopt lane (it runs under `aaf run --auto`).
    #[command(long_about = adopt::LONG_ABOUT)]
    Adopt(adopt::AdoptArgs),
    /// List tasks, most urgent first.
    List(ListArgs),
    /// Show one task with its dependencies, runs and latest events.
    Show { id: String },
    /// Move Backlog task(s) to Ready.
    Ready(ReadyArgs),
    /// Put Blocked task(s) back to Ready with a fresh budget (human action).
    Unblock(UnblockArgs),
    /// Clear the factory freeze and the consecutive-failure counter.
    Unfreeze,
    /// Send a task in `review` back for rework (to `gating`, or `ready` with --rerun).
    Rework(rework::ReworkArgs),
    /// Cancel a non-active task (optionally cascading to unfinished subtasks).
    Cancel(cancel::CancelArgs),
    /// Mark a non-active task Done manually (e.g. PR merged outside `aaf merge`).
    Done(done::DoneArgs),
    /// Show chronological runs, events, tokens, wall-clock and estimated cost for a task.
    Trace(trace::TraceArgs),
    /// Import open GitHub issues from allowlisted logins with 72h dedup.
    ImportIssues(github::ImportIssuesArgs),
    /// Map board tasks to GitHub Projects v2 status columns (with issue label fallback).
    SyncGithub(github::SyncGithubArgs),
    /// Proactively decompose a Ready or Backlog root task into disjoint parallel subtasks.
    Split(split::SplitArgs),
    /// Add or remove task dependency edges (`add` / `rm`).
    Dep(dag::DepArgs),
    /// Show the task dependency DAG, critical path and cascade-blocked tasks.
    Graph(dag::GraphArgs),
    /// Approve generated plan(s) and move them back to Ready (optionally running `aaf run`).
    ApprovePlan(approve_plan::ApprovePlanArgs),
    /// Roll back a task's worktree to its latest pre-turn snapshot (human action).
    Undo(undo_steer::UndoArgs),
    /// Append a human steering note to a task's context without altering its spec.
    Steer { id: String, note: String },
}

#[derive(Debug, clap::Args)]
pub struct ReadyArgs {
    /// Backlog task id to move to Ready (required unless `--all` is set).
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub id: Option<String>,
    /// Move every Backlog task in the current repository to Ready.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, clap::Args)]
pub struct UnblockArgs {
    /// Blocked task id to move back to Ready (required unless `--all` is set).
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub id: Option<String>,
    /// Unblock every Blocked task in the current repository.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, clap::Args)]
pub struct AddArgs {
    #[arg(long)]
    pub title: String,
    /// What has to be done. Never edited after the task exists.
    #[arg(long)]
    pub spec: String,
    /// One acceptance criterion; repeat the flag for more.
    #[arg(long = "accept", required = true)]
    pub accept: Vec<String>,
    /// P0 (most urgent) to P3.
    #[arg(long, default_value = "P2")]
    pub priority: String,
    /// Id of a task that must be Done first; repeat the flag for more.
    #[arg(long = "blocked-by")]
    pub blocked_by: Vec<String>,
    /// Relative path prefix owned by this task; repeat the flag for more.
    #[arg(long = "scope")]
    pub scope: Vec<String>,
    /// Optional repro pre-flight: program to run via argv (must fail every run
    /// before the task is created).
    #[arg(long = "repro-cmd")]
    pub repro_cmd: Option<String>,
    /// Argument passed to `--repro-cmd` without shell expansion; repeat for more.
    #[arg(long = "repro-arg", requires = "repro_cmd")]
    pub repro_arg: Vec<String>,
    /// Number of repro runs that must all fail (default 2).
    #[arg(long = "repro-runs", default_value_t = DEFAULT_RUNS)]
    pub repro_runs: u32,
}

#[derive(Debug, clap::Args)]
pub struct ListArgs {
    /// backlog, ready, running, gating, review, blocked, done or cancelled.
    #[arg(long)]
    pub state: Option<String>,
    /// Every repository, not only the current one.
    #[arg(long)]
    pub all: bool,
}

pub fn run(args: &BoardArgs, ctx: &Ctx) -> CmdResult {
    match &args.command {
        BoardCommand::Add(add_args) => add(add_args, ctx),
        BoardCommand::Adopt(adopt_args) => adopt::run(adopt_args, ctx),
        BoardCommand::List(list_args) => list(list_args, ctx),
        BoardCommand::Show { id } => show(id, ctx),
        BoardCommand::Ready(ready_args) => ready(ready_args, ctx),
        BoardCommand::Unblock(unblock_args) => unblock(unblock_args, ctx),
        BoardCommand::Unfreeze => unfreeze_factory(ctx),
        BoardCommand::Rework(rework_args) => rework::run(rework_args, ctx),
        BoardCommand::Cancel(cancel_args) => cancel::run(cancel_args, ctx),
        BoardCommand::Done(done_args) => done::run(done_args, ctx),
        BoardCommand::Trace(trace_args) => trace::run(trace_args, ctx),
        BoardCommand::ImportIssues(import_args) => github::run_import_issues(import_args, ctx),
        BoardCommand::SyncGithub(sync_args) => github::run_sync_github(sync_args, ctx),
        BoardCommand::Split(split_args) => split::run_split(split_args, ctx),
        BoardCommand::Dep(dep_args) => dag::run_dep(dep_args, ctx),
        BoardCommand::Graph(graph_args) => dag::graph(graph_args, ctx),
        BoardCommand::ApprovePlan(ap_args) => approve_plan::run_args(ctx, ap_args),
        BoardCommand::Undo(undo_args) => undo_steer::undo_args(ctx, undo_args),
        BoardCommand::Steer { id, note } => undo_steer::steer(ctx, id, note),
    }
}

fn port(error: PortError) -> CmdError {
    CmdError::new(error.to_string())
}

fn task_json(task: &Task) -> Result<Value, CmdError> {
    serde_json::to_value(task).map_err(|e| err("task", e))
}

fn task_line(task: &Task) -> String {
    format!(
        "{}  {}  {:<8}  {}",
        task.id,
        task.priority.as_str(),
        task.state.as_str(),
        task.title
    )
}

fn clean(label: &str, text: &str) -> Result<String, CmdError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(CmdError::new(format!("{label} is empty")));
    }
    Ok(text.to_string())
}

/// `t-` plus 8 hex characters; unique in the store.
fn new_task_id(
    store: &dyn TaskStore,
    repo: &str,
    title: &str,
    now: i64,
) -> Result<String, CmdError> {
    for attempt in 0_u32..100 {
        let seed = format!("{repo}\n{title}\n{now}\n{}\n{attempt}", std::process::id());
        let id = format!("t-{}", &aaf_fp::sha256_hex(seed.as_bytes())[..8]);
        match store.get_task(&id) {
            Err(PortError::NotFound(_)) => return Ok(id),
            Ok(_) => {}
            Err(other) => return Err(port(other)),
        }
    }
    Err(CmdError::new("could not find a free task id"))
}

fn add(args: &AddArgs, ctx: &Ctx) -> CmdResult {
    let title = clean("--title", &args.title)?;
    if title.chars().count() > MAX_TITLE_CHARS || title.chars().any(char::is_control) {
        return Err(CmdError::new(format!(
            "--title must be one line of at most {MAX_TITLE_CHARS} characters"
        )));
    }
    let spec = ImmutableSpec {
        description: clean("--spec", &args.spec)?,
        acceptance: args
            .accept
            .iter()
            .map(|a| clean("--accept", a))
            .collect::<Result<_, _>>()?,
    };
    let priority = Priority::parse(&args.priority)
        .ok_or_else(|| CmdError::new(format!("--priority {}: use P0..P3", args.priority)))?;
    let mut scope_paths = Vec::with_capacity(args.scope.len());
    let mut seen_scopes: HashSet<String> = HashSet::with_capacity(args.scope.len());
    for raw in &args.scope {
        let norm =
            normalize_scope(raw).map_err(|msg| CmdError::new(format!("--scope {raw}: {msg}")))?;
        if seen_scopes.insert(norm.to_ascii_lowercase()) {
            scope_paths.push(norm);
        }
    }

    let repo = repo_root(ctx)?.to_string_lossy().into_owned();
    let db = open_db(ctx)?;
    // Checked before anything is written, so a bad id leaves no task behind.
    for blocker in &args.blocked_by {
        let other = db.get_task(blocker).map_err(port)?;
        if other.repo_root != repo {
            return Err(CmdError::new(format!(
                "--blocked-by {blocker}: that task belongs to {}",
                other.repo_root
            )));
        }
        if other.state == TaskState::Adopting {
            return Err(CmdError::new(format!(
                "--blocked-by {blocker}: that task is adopting; an adopted PR cannot be a blocker"
            )));
        }
    }

    // The repro command is the slow, side-effecting step: it runs only once
    // every cheap argument above has been validated.
    if let Some(program) = &args.repro_cmd
        && let Some(rejected) = crate::cmd::repro::preflight_for_board_add(
            program,
            &args.repro_arg,
            args.repro_runs,
            ctx,
        )
    {
        return Ok(rejected);
    }

    let now = SystemClock.now();
    let id = new_task_id(&db, &repo, &title, now)?;
    let mut task = Task::new_root(id, repo, title, spec, priority, now);
    // `board add` is the human saying "do this": no separate triage step.
    task.state = TaskState::Ready;
    task.scope_paths = scope_paths;
    db.insert_task(&task).map_err(port)?;
    for blocker in &args.blocked_by {
        db.add_dep(&task.id, blocker).map_err(port)?;
    }
    let payload = json!({
        "title": task.title,
        "blocked_by": args.blocked_by,
        "scope_paths": task.scope_paths,
    });
    let event = FactoryEvent::new(EventKind::TaskCreated, payload.to_string(), now);
    db.emit(&event.for_task(&task.id)).map_err(port)?;

    Ok(CmdOutput::ok("ok", format!("added {}", task_line(&task)))
        .field("task", task_json(&task)?)
        .field("blocked_by", json!(args.blocked_by))
        .field("scope_paths", json!(task.scope_paths)))
}

fn list(args: &ListArgs, ctx: &Ctx) -> CmdResult {
    let state = match &args.state {
        None => None,
        Some(name) => Some(
            TaskState::parse(&name.to_ascii_lowercase())
                .ok_or_else(|| CmdError::new(format!("--state {name}: unknown state")))?,
        ),
    };
    let repo = if args.all {
        None
    } else {
        Some(repo_root(ctx)?.to_string_lossy().into_owned())
    };
    let (tasks, frozen, mut adopted) = match open_db_read_only(ctx)? {
        Some(db) => {
            let tasks = db.list_tasks(repo.as_deref(), state).map_err(port)?;
            let adopted = adopt_view::for_tasks(&db, &tasks)?;
            let frozen = match repo.as_deref() {
                Some(r) => is_repo_frozen(&db, r, SystemClock.now()).map_err(port)?,
                None => is_frozen(&db).map_err(port)?,
            };
            (tasks, frozen, adopted)
        }
        None => (Vec::new(), false, Default::default()),
    };

    let mut text = Vec::with_capacity(tasks.len());
    let mut rows = Vec::with_capacity(tasks.len());
    for task in &tasks {
        text.push(task_line(task));
        let mut row = task_json(task)?;
        if let Some(info) = adopted.remove(&task.id) {
            text.push(info.short);
            row["adopt"] = info.json;
        }
        rows.push(row);
    }
    if text.is_empty() {
        text.push("no tasks".to_string());
    }
    if frozen {
        text.push("factory is FROZEN: aaf board unfreeze".to_string());
    }
    Ok(CmdOutput::ok("ok", text.join("\n"))
        .field("count", json!(rows.len()))
        .field("tasks", Value::Array(rows))
        .field("frozen", json!(frozen)))
}

fn event_json(event: &FactoryEvent) -> Value {
    // Payloads are JSON written by aaf; one that is not is shown as text.
    let payload = serde_json::from_str::<Value>(&event.payload_json)
        .unwrap_or_else(|_| Value::String(event.payload_json.clone()));
    json!({
        "id": event.id,
        "kind": event.kind,
        "run_id": event.run_id,
        "payload": payload,
        "created_at": event.created_at,
    })
}

fn show(id: &str, ctx: &Ctx) -> CmdResult {
    let Some(db) = open_db_read_only(ctx)? else {
        return Err(port(PortError::NotFound(format!("task {id}"))));
    };
    let task = db.get_task(id).map_err(port)?;
    let mut deps = Vec::new();
    for dep in db.deps_of(id).map_err(port)? {
        // A dependency deleted by hand still shows, as unknown.
        let state = db.get_task(&dep).map_or("unknown", |t| t.state.as_str());
        deps.push(json!({ "id": dep, "state": state }));
    }
    let runs = db.runs_for_task(id).map_err(port)?;
    let events = db.events_for_task(id, SHOWN_EVENTS).map_err(port)?;
    let budget = match db.get_budget(&task.root_id) {
        Ok(budget) => Some(budget),
        Err(PortError::NotFound(_)) => None,
        Err(other) => return Err(port(other)),
    };

    let mut text = vec![task_line(&task), task.spec.description.clone()];
    text.extend(
        task.spec
            .acceptance
            .iter()
            .map(|a| format!("  accept: {a}")),
    );
    if !task.scope_paths.is_empty() {
        text.push(format!("  scope: {}", task.scope_paths.join(", ")));
    }
    if let Some(reason) = &task.blocked_reason {
        text.push(format!("  blocked: {}", json!(reason)));
    }
    text.extend(
        deps.iter()
            .map(|d| format!("  blocked by: {} ({})", d["id"], d["state"])),
    );
    text.extend(task.context_notes.iter().map(|n| format!("  note: {n}")));
    for run in &runs {
        text.push(format!(
            "  run {} {} {} tokens {}+{}",
            run.id,
            run.executor,
            run.status.as_str(),
            run.tokens_in,
            run.tokens_out
        ));
    }
    let adopt = adopt_view::for_tasks(&db, std::slice::from_ref(&task))?.remove(&task.id);
    if let Some(info) = &adopt {
        text.extend(info.detail.iter().cloned());
    }
    for event in &events {
        text.push(format!(
            "  event {}",
            aaf_engine::telemetry::summarize_event_one_line(event.kind, &event.payload_json)
        ));
    }

    let runs = serde_json::to_value(&runs).map_err(|e| err("runs", e))?;
    let budget = serde_json::to_value(&budget).map_err(|e| err("budget", e))?;
    Ok(CmdOutput::ok("ok", text.join("\n"))
        .field("task", task_json(&task)?)
        .field("adopt", adopt.map_or(Value::Null, |info| info.json))
        .field("deps", Value::Array(deps))
        .field("runs", runs)
        .field("budget", budget)
        .field(
            "events",
            Value::Array(events.iter().map(event_json).collect()),
        ))
}

fn ready(args: &ReadyArgs, ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf board ready") {
        return Ok(refused);
    }
    let db = open_db(ctx)?;
    let now = SystemClock.now();
    if let Some(id) = args.id.as_deref() {
        let task = db.get_task(id).map_err(port)?;
        if task.state != TaskState::Backlog {
            let text = format!("{id} is {}, not backlog", task.state.as_str());
            return Ok(CmdOutput::policy("refused", text)
                .field("task_id", json!(id))
                .field("state", json!(task.state)));
        }
        db.set_state(id, TaskState::Ready, None, now)
            .map_err(port)?;
        let payload = json!({
            "from": TaskState::Backlog.as_str(),
            "to": TaskState::Ready.as_str(),
            "why": "aaf board ready",
            "by": "human",
        });
        db.emit(
            &FactoryEvent::new(EventKind::TaskStateChanged, payload.to_string(), now).for_task(id),
        )
        .map_err(port)?;
        return Ok(CmdOutput::ok("ok", format!("{id} is ready"))
            .field("task_id", json!(id))
            .field("state", json!(TaskState::Ready))
            .field("moved", json!([id]))
            .field("count", json!(1)));
    }

    let repo = repo_root(ctx)?.to_string_lossy().into_owned();
    let backlog = db
        .list_tasks(Some(&repo), Some(TaskState::Backlog))
        .map_err(port)?;
    let mut moved = Vec::with_capacity(backlog.len());
    for task in backlog {
        db.set_state(&task.id, TaskState::Ready, None, now)
            .map_err(port)?;
        let payload = json!({
            "from": TaskState::Backlog.as_str(),
            "to": TaskState::Ready.as_str(),
            "why": "aaf board ready --all",
            "by": "human",
        });
        db.emit(
            &FactoryEvent::new(EventKind::TaskStateChanged, payload.to_string(), now)
                .for_task(&task.id),
        )
        .map_err(port)?;
        moved.push(task.id);
    }
    let text = if moved.is_empty() {
        "no backlog tasks to move to ready".to_string()
    } else {
        format!(
            "moved {} task(s) to ready: {}",
            moved.len(),
            moved.join(", ")
        )
    };
    Ok(CmdOutput::ok("ok", text)
        .field("all", json!(true))
        .field("count", json!(moved.len()))
        .field("moved", json!(moved))
        .field("task_ids", json!(moved)))
}

fn unblock(args: &UnblockArgs, ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf board unblock") {
        return Ok(refused);
    }
    let db = open_db(ctx)?;
    let now = SystemClock.now();
    if let Some(id) = args.id.as_deref() {
        let out = match unblock_task(&db, id, "aaf board unblock", "human", now) {
            Ok(out) => out,
            Err(TaskOpError::WrongState { actual, .. }) => {
                let text = format!("{id} is {}, not blocked", actual.as_str());
                return Ok(CmdOutput::policy("refused", text).field("state", json!(actual)));
            }
            Err(TaskOpError::Port(other)) => return Err(port(other)),
        };
        return Ok(CmdOutput::ok("ok", format!("{id} is ready"))
            .field("task_id", json!(id))
            .field("state", json!(TaskState::Ready))
            .field("budget_reset", json!(out.budget_reset))
            .field("plan_approved", json!(out.plan_approved)));
    }

    let repo = repo_root(ctx)?.to_string_lossy().into_owned();
    let blocked = db
        .list_tasks(Some(&repo), Some(TaskState::Blocked))
        .map_err(port)?;
    let mut unblocked = Vec::with_capacity(blocked.len());
    let mut budget_resets = 0_u32;
    let mut plans_approved = 0_u32;
    for task in blocked {
        match unblock_task(&db, &task.id, "aaf board unblock --all", "human", now) {
            Ok(out) => {
                if out.budget_reset {
                    budget_resets += 1;
                }
                if out.plan_approved {
                    plans_approved += 1;
                }
                unblocked.push(task.id);
            }
            Err(TaskOpError::WrongState { .. }) => {}
            Err(TaskOpError::Port(other)) => return Err(port(other)),
        }
    }
    let text = if unblocked.is_empty() {
        "no blocked tasks to unblock".to_string()
    } else {
        format!(
            "unblocked {} task(s): {}",
            unblocked.len(),
            unblocked.join(", ")
        )
    };
    Ok(CmdOutput::ok("ok", text)
        .field("all", json!(true))
        .field("count", json!(unblocked.len()))
        .field("unblocked", json!(unblocked))
        .field("task_ids", json!(unblocked))
        .field("budget_resets", json!(budget_resets))
        .field("plans_approved", json!(plans_approved)))
}

fn unfreeze_factory(ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf board unfreeze") {
        return Ok(refused);
    }
    let db = open_db(ctx)?;
    let now = SystemClock.now();
    let (was_frozen, repo) = match repo_root(ctx) {
        Ok(root) => {
            let s = root.to_string_lossy().into_owned();
            let was_repo = is_repo_frozen(&db, &s, now).map_err(port)?;
            let was_global = is_frozen(&db).map_err(port)?;
            unfreeze_repo(&db, &s, &SystemClock).map_err(port)?;
            if was_global {
                unfreeze(&db, &SystemClock).map_err(port)?;
            }
            (was_repo || was_global, Some(s))
        }
        Err(_) => {
            let was = is_frozen(&db).map_err(port)?;
            unfreeze(&db, &SystemClock).map_err(port)?;
            (was, None)
        }
    };
    let mut out = CmdOutput::ok("ok", "factory is not frozen")
        .field("frozen", json!(false))
        .field("was_frozen", json!(was_frozen));
    if let Some(r) = repo {
        out = out.field("repo_root", json!(r));
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
