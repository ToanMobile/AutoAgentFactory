//! Safe reaping of stale `Running` runs and zombie `Running` tasks on idle
//! repositories during `aaf gc --reap-stale`.
//!
//! Callers MUST hold the repository's `.run.lock` set before invoking
//! [`reap_repo_stale_runs`] so no active `aaf run` process can be disturbed.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::ports::{BudgetStore, EventSink, RunStore, TaskStore};
use aaf_domain::run::{RunFinish, RunStatus};
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::task_clean::canonical_main_repo;
use super::{
    GcError, GcOptions, GcReport, collect_db_state, collect_repo_lock_ids, try_lock_repo_set,
};
use crate::db::Db;

/// Result of [`reap_stale_runs_all`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleReapSummary {
    pub reaped_runs: Vec<String>,
    pub recovered_tasks: Vec<String>,
    pub skipped_busy_repos: usize,
    pub warnings: Vec<String>,
}

/// Reaps stale `Running` runs and zombie `Running` tasks across all idle
/// repositories recorded in `aaf.db`, without deleting worktrees or files.
///
/// Uses non-blocking `.run.lock` acquisition (`try_lock`) so active `aaf run`
/// repositories are skipped immediately. Runs younger than `min_age_secs` or
/// listed in `skip_run_ids` are left untouched.
pub fn reap_stale_runs_all(
    data_dir: &Path,
    dry_run: bool,
    skip_run_ids: &HashSet<String>,
    min_age_secs: i64,
    now: SystemTime,
) -> Result<StaleReapSummary, GcError> {
    reap_stale_runs_all_with(data_dir, dry_run, skip_run_ids, min_age_secs, now, &|_| {
        Ok(())
    })
}

/// Like [`reap_stale_runs_all`], invoking `reap_proc(run_id)` to terminate
/// surviving subprocess groups before transitioning `Running` runs/tasks back
/// to `Ready` and recovering stream usage into root budgets.
pub fn reap_stale_runs_all_with(
    data_dir: &Path,
    dry_run: bool,
    skip_run_ids: &HashSet<String>,
    min_age_secs: i64,
    now: SystemTime,
    reap_proc: &dyn Fn(&str) -> Result<(), String>,
) -> Result<StaleReapSummary, GcError> {
    let mut summary = StaleReapSummary::default();
    let db_path = data_dir.join("aaf.db");
    if !db_path.is_file() {
        return Ok(summary);
    }
    let (all_tasks, _, _) = collect_db_state(data_dir)?;
    let mut repos = BTreeSet::new();
    for task in &all_tasks {
        if !task.repo_root.trim().is_empty() {
            repos.insert(canonical_main_repo(Path::new(&task.repo_root)));
        }
    }
    let mut report = GcReport {
        dry_run,
        ..GcReport::default()
    };
    for repo in repos {
        let lock_ids = collect_repo_lock_ids(&repo, &all_tasks);
        let Some(_locks) = try_lock_repo_set(data_dir, &lock_ids, dry_run)? else {
            summary.skipped_busy_repos += 1;
            continue;
        };
        let fresh_tasks = match collect_db_state(data_dir) {
            Ok((tasks, _, _)) => tasks,
            Err(err) => {
                summary
                    .warnings
                    .push(format!("{}: db re-read failed: {err}", repo.display()));
                continue;
            }
        };
        reap_repo_stale_runs_filtered_with(
            &repo,
            data_dir,
            &fresh_tasks,
            dry_run,
            now,
            skip_run_ids,
            min_age_secs,
            "aaf watchdog",
            reap_proc,
            &mut report,
        );
    }
    summary.reaped_runs = report.reaped_stale_runs;
    summary.recovered_tasks = report.recovered_running_tasks;
    summary.warnings.extend(report.warnings);
    Ok(summary)
}

/// Reaps stale runs for an already-locked repo when `opts.reap_stale` is enabled,
/// removing reaped run IDs from `running_runs`.
pub(super) fn reap_repo_if_enabled(
    repo: &Path,
    data_dir: &Path,
    fresh_tasks: &[Task],
    opts: &GcOptions,
    now: SystemTime,
    running_runs: &mut HashSet<String>,
    report: &mut GcReport,
) {
    if !opts.reap_stale {
        return;
    }
    for id in reap_repo_stale_runs(repo, data_dir, fresh_tasks, opts.dry_run, now, report) {
        running_runs.remove(&id);
    }
}

/// Acquires `.run.lock` for a missing/non-git repo and reaps its stale DB runs
/// when `opts.reap_stale` is enabled.
pub(super) fn reap_missing_repo_stale_runs(
    repo: &Path,
    data_dir: &Path,
    lock_ids: &BTreeSet<String>,
    opts: &GcOptions,
    now: SystemTime,
    running_runs: &mut HashSet<String>,
    report: &mut GcReport,
) -> Result<(), GcError> {
    if !opts.reap_stale {
        return Ok(());
    }
    if let Some(_locks) = try_lock_repo_set(data_dir, lock_ids, opts.dry_run)?
        && let Ok((fresh_tasks, _, _)) = collect_db_state(data_dir)
    {
        for id in reap_repo_stale_runs(repo, data_dir, &fresh_tasks, opts.dry_run, now, report) {
            running_runs.remove(&id);
        }
    }
    Ok(())
}

/// Reaps `RunStatus::Running` runs (marking them `Killed`) and returns
/// `TaskState::Running` tasks to `Ready` for `repo` (caller holds `.run.lock`).
///
/// Respects `dry_run`: scans read-only and reports what would be reaped without
/// opening the DB read-write. Returns the IDs of runs that were reaped.
pub(super) fn reap_repo_stale_runs(
    repo: &Path,
    data_dir: &Path,
    all_tasks: &[Task],
    dry_run: bool,
    now: SystemTime,
    report: &mut GcReport,
) -> HashSet<String> {
    reap_repo_stale_runs_filtered(
        repo,
        data_dir,
        all_tasks,
        dry_run,
        now,
        &HashSet::new(),
        0,
        "aaf gc --reap-stale",
        report,
    )
}

#[allow(clippy::too_many_arguments)]
fn reap_repo_stale_runs_filtered(
    repo: &Path,
    data_dir: &Path,
    all_tasks: &[Task],
    dry_run: bool,
    now: SystemTime,
    skip_run_ids: &HashSet<String>,
    min_age_secs: i64,
    reaped_by: &str,
    report: &mut GcReport,
) -> HashSet<String> {
    reap_repo_stale_runs_filtered_with(
        repo,
        data_dir,
        all_tasks,
        dry_run,
        now,
        skip_run_ids,
        min_age_secs,
        reaped_by,
        &|_| Ok(()),
        report,
    )
}

fn recover_stream_usage(data_dir: &Path, run_id: &str) -> (u64, u64) {
    let path = data_dir.join("streams").join(format!("{run_id}.jsonl"));
    let Ok(text) = std::fs::read_to_string(path) else {
        return (0, 0);
    };
    for line in text.lines().rev() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if matches!(v["type"].as_str(), Some("usage" | "finish")) {
            let target = v["target"].as_str().unwrap_or("");
            let parse_kv = |key: &str| {
                target.split_whitespace().find_map(|tok| {
                    tok.strip_prefix(key)?
                        .trim_end_matches(',')
                        .parse::<u64>()
                        .ok()
                })
            };
            let tin = v["tokens_in"]
                .as_u64()
                .or_else(|| parse_kv("tokens_in="))
                .unwrap_or(0);
            let tout = v["tokens_out"]
                .as_u64()
                .or_else(|| parse_kv("tokens_out="))
                .unwrap_or(0);
            if tin > 0 || tout > 0 {
                return (tin, tout);
            }
        }
    }
    (0, 0)
}

#[allow(clippy::too_many_arguments)]
fn reap_repo_stale_runs_filtered_with(
    repo: &Path,
    data_dir: &Path,
    all_tasks: &[Task],
    dry_run: bool,
    now: SystemTime,
    skip_run_ids: &HashSet<String>,
    min_age_secs: i64,
    reaped_by: &str,
    reap_proc: &dyn Fn(&str) -> Result<(), String>,
    report: &mut GcReport,
) -> HashSet<String> {
    let db_path = data_dir.join("aaf.db");
    if !db_path.is_file() {
        return HashSet::new();
    }
    let repo_tasks: Vec<&Task> = all_tasks
        .iter()
        .filter(|t| {
            !t.repo_root.trim().is_empty() && canonical_main_repo(Path::new(&t.repo_root)) == repo
        })
        .collect();
    if repo_tasks.is_empty() {
        return HashSet::new();
    }

    let ro_db = match Db::open_read_only(&db_path) {
        Ok(db) => db,
        Err(err) => {
            report
                .warnings
                .push(format!("{}: stale-run scan failed: {err}", repo.display()));
            return HashSet::new();
        }
    };

    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let cutoff = now_secs.saturating_sub(min_age_secs.max(0));

    let mut stale_runs = Vec::new();
    let mut stale_tasks = Vec::new();
    for task in &repo_tasks {
        let mut has_protected_running_run = false;
        if let Ok(runs) = ro_db.runs_for_task(&task.id) {
            for run in runs {
                if run.status == RunStatus::Running {
                    let too_new = min_age_secs > 0 && run.started_at > cutoff;
                    if skip_run_ids.contains(&run.id) || too_new {
                        has_protected_running_run = true;
                    } else {
                        stale_runs.push((task.id.clone(), run));
                    }
                }
            }
        }
        if task.state == TaskState::Running && !has_protected_running_run {
            stale_tasks.push(task.id.clone());
        }
    }
    drop(ro_db);

    if stale_runs.is_empty() && stale_tasks.is_empty() {
        return HashSet::new();
    }

    if dry_run {
        let mut ids = HashSet::new();
        for (_, run) in stale_runs {
            ids.insert(run.id.clone());
            report.reaped_stale_runs.push(run.id);
        }
        report.recovered_running_tasks.extend(stale_tasks);
        return ids;
    }

    let db = match Db::open(&db_path) {
        Ok(db) => db,
        Err(err) => {
            report.warnings.push(format!(
                "{}: stale-run reap open failed: {err}",
                repo.display()
            ));
            return HashSet::new();
        }
    };

    let mut reaped_ids = HashSet::new();
    let mut blocked_task_recovery = HashSet::new();
    for (task_id, run) in stale_runs {
        let still_running = db
            .runs_for_task(&task_id)
            .ok()
            .and_then(|runs| runs.into_iter().find(|r| r.id == run.id))
            .is_some_and(|r| r.status == RunStatus::Running);
        if !still_running {
            continue;
        }
        if let Err(err) = reap_proc(&run.id) {
            report
                .warnings
                .push(format!("reap process {}: {err}", run.id));
            blocked_task_recovery.insert(task_id.clone());
            continue;
        }
        let (tin, tout) = if run.tokens_in == 0 && run.tokens_out == 0 {
            recover_stream_usage(data_dir, &run.id)
        } else {
            (run.tokens_in, run.tokens_out)
        };
        let finish = RunFinish {
            status: RunStatus::Killed,
            exit_code: None,
            tokens_in: tin,
            tokens_out: tout,
            ended_at: now_secs,
        };
        if let Err(err) = db.finish_run(&run.id, &finish) {
            report.warnings.push(format!("reap run {}: {err}", run.id));
            blocked_task_recovery.insert(task_id.clone());
            continue;
        }
        let total_tokens = tin.saturating_add(tout);
        if total_tokens > 0
            && let Ok(task) = db.get_task(&task_id)
        {
            let _ = db.add_usage(&task.root_id, total_tokens, 0, 0);
        }
        let payload = json!({
            "run_id": run.id,
            "status": "killed",
            "tokens_in": tin,
            "tokens_out": tout,
            "reaped_by": reaped_by,
        });
        let _ = db.emit(
            &FactoryEvent::new(EventKind::RunFinished, payload.to_string(), now_secs)
                .for_task(&task_id),
        );
        reaped_ids.insert(run.id.clone());
        report.reaped_stale_runs.push(run.id);
    }

    let why_msg = format!("reaped stale running task by {reaped_by}");
    for task_id in stale_tasks {
        if blocked_task_recovery.contains(&task_id) {
            continue;
        }
        let still_running = db
            .get_task(&task_id)
            .is_ok_and(|t| t.state == TaskState::Running);
        if !still_running {
            continue;
        }
        if let Err(err) = db.set_state(&task_id, TaskState::Ready, None, now_secs) {
            report
                .warnings
                .push(format!("recover running task {task_id}: {err}"));
            continue;
        }
        let payload = json!({
            "to": "ready",
            "why": why_msg,
        });
        let _ = db.emit(
            &FactoryEvent::new(EventKind::TaskStateChanged, payload.to_string(), now_secs)
                .for_task(&task_id),
        );
        report.recovered_running_tasks.push(task_id);
    }

    reaped_ids
}
