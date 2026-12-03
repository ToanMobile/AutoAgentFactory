//! Gives disk space back from the worktrees of tasks that are not running.
//!
//! Every task worktree builds on its own, and its build output (Gradle
//! `build/` and `.gradle/`, cargo `target/`) dwarfs the checkout: a parked
//! task keeps gigabytes it needs only if it runs again, and a finished one
//! keeps them for good. Two steps, both fail-closed:
//! - a parked task loses only build-output directories that git ignores and
//!   tracks nothing in; its source, commits and dependencies stay;
//! - a done or cancelled task loses its clean worktree but keeps its branch,
//!   so its commits stay reachable and the worktree can be attached again.
//!
//! A worktree that is locked, mid git operation, holds `cwd`, is not checked
//! out on its task branch, or whose index changed within `min_idle` is left
//! alone. Choosing which tasks are idle is the caller's job: it alone knows
//! which ones are running.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::task_clean::check_cwd_blocks;
use crate::git::GitError;
use crate::git::cmd::{git, git_raw};
use crate::git::worktree::{self, TaskWorktree};

/// Directory names that only ever hold regenerable build output.
pub const BUILD_OUTPUT_DIRS: [&str; 5] = ["build", ".gradle", "target", ".kotlin", ".cxx"];
/// How deep under the worktree root build output is looked for: Gradle
/// modules nest like `feature/reader/build`.
const MAX_DEPTH: usize = 4;
/// A worktree whose git index changed more recently than this is in use.
pub const RECLAIM_MIN_IDLE: Duration = Duration::from_secs(15 * 60);
/// Most worktrees changed by one call, so a call stays short.
pub const RECLAIM_MAX_TREES: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReclaimReport {
    pub stripped: Vec<PathBuf>,
    pub removed_worktrees: Vec<String>,
    pub warnings: Vec<String>,
}

pub struct ReclaimInput<'a> {
    pub repo_root: &'a Path,
    pub worktrees_dir: &'a Path,
    /// Tasks that are not running and have been idle long enough.
    pub parked: &'a [String],
    /// Done or cancelled tasks that have been idle long enough.
    pub finished: &'a [String],
    pub cwd: Option<&'a Path>,
    pub now: SystemTime,
    pub min_idle: Duration,
    pub max_trees: usize,
}

/// Strips build output from `parked` worktrees and removes clean `finished`
/// worktrees (branch kept); a finished worktree that cannot be removed has
/// its build output stripped instead.
pub fn reclaim_idle_worktrees(input: &ReclaimInput<'_>) -> ReclaimReport {
    let mut report = ReclaimReport::default();
    let mut changed = 0;
    let finished = input.finished.iter().map(|id| (id, true));
    let parked = input.parked.iter().map(|id| (id, false));
    for (task_id, is_finished) in finished.chain(parked) {
        if changed >= input.max_trees {
            break;
        }
        // A parked tree already stripped costs one directory walk, not git calls.
        if !is_finished
            && worktree::worktree_path(input.repo_root, input.worktrees_dir, task_id)
                .is_ok_and(|path| build_output_candidates(&path).is_empty())
        {
            continue;
        }
        let tree = match idle_task_tree(input, task_id) {
            Ok(Some(tree)) => tree,
            Ok(None) => continue,
            Err(reason) => {
                report.warnings.push(format!("{task_id}: {reason}: kept"));
                continue;
            }
        };
        if is_finished {
            match worktree::remove(input.repo_root, &tree, false, false) {
                Ok(()) => {
                    report.removed_worktrees.push(task_id.clone());
                    changed += 1;
                    continue;
                }
                Err(err) => report.warnings.push(format!(
                    "{task_id}: worktree kept ({err}); stripping build output"
                )),
            }
        }
        if strip_build_outputs(&tree.path, &mut report) > 0 {
            changed += 1;
        }
    }
    report
}

/// The task's worktree when it exists, is safe to touch and is idle;
/// `Ok(None)` when there is none or it is in use.
fn idle_task_tree(input: &ReclaimInput<'_>, task_id: &str) -> Result<Option<TaskWorktree>, String> {
    let expected = worktree::worktree_path(input.repo_root, input.worktrees_dir, task_id)
        .map_err(|err| err.to_string())?;
    if !worktree::is_non_symlink_dir(&expected) {
        return Ok(None);
    }
    let Some((tree, _head)) =
        worktree::existing_registered(input.repo_root, input.worktrees_dir, task_id)
            .map_err(|err| err.to_string())?
    else {
        return Err("not checked out on its task branch".to_string());
    };
    if let Some(reason) = check_cwd_blocks(input.cwd, &tree.path) {
        return Err(reason);
    }
    let git_dir = PathBuf::from(
        git(&tree.path, &["rev-parse", "--absolute-git-dir"]).map_err(|err| err.to_string())?,
    );
    if git_dir.join("locked").exists() {
        return Err("worktree is locked".to_string());
    }
    if worktree::is_operation_in_progress(&tree.path).map_err(|err| err.to_string())? {
        return Err("git operation in progress".to_string());
    }
    let touched = fs::metadata(git_dir.join("index"))
        .and_then(|meta| meta.modified())
        .map_err(|err| format!("index time: {err}"))?;
    // A time in the future is as good as now: in use.
    let idle = input.now.duration_since(touched).unwrap_or(Duration::ZERO);
    Ok((idle >= input.min_idle).then_some(tree))
}

/// Removes the build-output directories under `wt` that git ignores and
/// tracks nothing in. Returns how many were removed.
pub fn strip_build_outputs(wt: &Path, report: &mut ReclaimReport) -> usize {
    let mut removed = 0;
    for rel in build_output_candidates(wt) {
        let path = wt.join(&rel);
        match is_disposable(wt, &rel) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => {
                report
                    .warnings
                    .push(format!("{}: {err}: kept", path.display()));
                continue;
            }
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => {
                removed += 1;
                report.stripped.push(path);
            }
            // What is left is still only build output: the next build
            // rebuilds it, and the next sweep tries again.
            Err(err) => report
                .warnings
                .push(format!("{}: remove: {err}", path.display())),
        }
    }
    removed
}

/// Relative paths of real (non-symlink) directories named like build output,
/// not descending into them, hidden directories or `node_modules`.
fn build_output_candidates(wt: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![(String::new(), 0usize)];
    while let Some((rel, depth)) = stack.pop() {
        // An unreadable directory holds nothing this sweep may remove.
        let Ok(entries) = fs::read_dir(wt.join(&rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            // `DirEntry::file_type` does not follow symlinks.
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if BUILD_OUTPUT_DIRS.contains(&name.as_str()) {
                found.push(child);
            } else if depth + 1 < MAX_DEPTH && !name.starts_with('.') && name != "node_modules" {
                stack.push((child, depth + 1));
            }
        }
    }
    found.sort();
    found
}

/// True when git tracks nothing under `rel` and ignores it.
fn is_disposable(wt: &Path, rel: &str) -> Result<bool, GitError> {
    let literal = format!(":(literal){rel}");
    let tracked = git_raw(wt, &["ls-files", "-z", "--", &literal])?;
    if !tracked.success() {
        return Err(GitError::Invalid(format!(
            "git ls-files {rel}: {}",
            tracked.stderr.trim()
        )));
    }
    if !tracked.stdout.is_empty() {
        return Ok(false);
    }
    let ignored = git_raw(wt, &["check-ignore", "-q", "--", &format!("{rel}/")])?;
    match ignored.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(GitError::Invalid(format!(
            "git check-ignore {rel}: {}",
            ignored.stderr.trim()
        ))),
    }
}
