//! b178: in-run disk reclaim of task trees nobody is using (ZERO `unsafe`).
//!
//! Until now only `startup_sweep` removed task trees, and only Done ones
//! verified merged (a squash-merged Done tree never qualified); Cancelled
//! trees and Gradle caches (`build/`, `.gradle`, `.cxx`, 17 GB on
//! OfficeReader) stayed while a run was live, until `git worktree add` hit
//! `No space left on device`.
//!
//! Called from the factory loop under the soft disk threshold, holding no
//! `.run.lock` (the running factory owns it):
//! - a `Cancelled` or `Done` task's tree is removed when it is clean (no
//!   staged, unstaged or untracked change), unlocked, has no git operation in
//!   progress and is not the process's cwd. Only the tree goes: the branch and
//!   snapshot refs stay, so no commit is lost and a reopened task reattaches.
//! - a `Blocked` task keeps its tree and sources; only build-cache
//!   directories git reports as ignored are deleted.
//! - a task in `protected` (anything the scheduler has in flight) is never
//!   touched, whatever its stored state.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path};

use aaf_domain::task::TaskState;

use crate::git::cmd::{git, git_raw};
use crate::git::worktree::{self, WorktreeEntry};

use super::GcReport;
use super::task_clean::{canonical_main_repo, check_cwd_blocks, resolved_path};

/// Directory names of build caches that are rebuilt on demand.
const CACHE_DIRS: [&str; 3] = ["build", ".gradle", ".cxx"];

/// Reclaims disk from idle task trees of `repo_root` (see the module doc).
pub fn reclaim_idle_task_trees(
    repo_root: &Path,
    worktrees_dir: &Path,
    tasks: &[(String, TaskState)],
    protected: &HashSet<String>,
) -> GcReport {
    let mut report = GcReport::default();
    let repo = canonical_main_repo(repo_root);
    let registered = match worktree::list(&repo) {
        Ok(entries) => entries,
        Err(err) => {
            report
                .warnings
                .push(format!("{}: worktree list: {err}", repo.display()));
            return report;
        }
    };
    let cwd = std::env::current_dir().ok();
    for (task_id, state) in tasks {
        if protected.contains(task_id) {
            continue;
        }
        let remove_tree = match state {
            TaskState::Cancelled | TaskState::Done => true,
            TaskState::Blocked => false,
            _ => continue,
        };
        let Some(entry) = task_tree(&repo, worktrees_dir, task_id, &registered) else {
            continue;
        };
        if entry.locked {
            report
                .warnings
                .push(format!("{task_id}: worktree is locked: kept"));
            continue;
        }
        if let Some(reason) = check_cwd_blocks(cwd.as_deref(), &entry.path) {
            report.warnings.push(format!("{task_id}: {reason}: kept"));
            continue;
        }
        if !matches!(worktree::is_operation_in_progress(&entry.path), Ok(false)) {
            report
                .warnings
                .push(format!("{task_id}: git operation in progress: kept"));
            continue;
        }
        if remove_tree {
            remove_clean_tree(&repo, task_id, &entry.path, &mut report);
        } else {
            purge_build_caches(task_id, &entry.path, &mut report);
        }
    }
    report
}

/// The registered tree at the factory's own `<repo_id>/<task_id>` path with
/// the task's branch checked out; anything else (a foreign checkout, a gone
/// directory) is not ours to touch.
fn task_tree<'a>(
    repo: &Path,
    worktrees_dir: &Path,
    task_id: &str,
    registered: &'a [WorktreeEntry],
) -> Option<&'a WorktreeEntry> {
    let expected = resolved_path(&worktree::worktree_path(repo, worktrees_dir, task_id).ok()?);
    let branch = format!("{}{task_id}", worktree::BRANCH_PREFIX);
    registered.iter().skip(1).find(|e| {
        e.branch.as_deref() == Some(branch.as_str())
            && is_real_dir(&e.path)
            && resolved_path(&e.path) == expected
    })
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn remove_clean_tree(repo: &Path, task_id: &str, tree: &Path, report: &mut GcReport) {
    let dirty = git_raw(tree, &["status", "--porcelain"])
        .map(|o| !o.success() || !o.stdout.trim().is_empty())
        .unwrap_or(true);
    if dirty {
        report.skipped_dirty.push(task_id.to_string());
        return;
    }
    let Some(path) = tree.to_str() else {
        report
            .warnings
            .push(format!("{task_id}: worktree path is not UTF-8: kept"));
        return;
    };
    // Never `--force`: git refuses a tree it would lose anything from.
    match git_raw(repo, &["worktree", "remove", path]) {
        Ok(out) if out.success() => {
            report.removed_worktrees.push(tree.display().to_string());
        }
        Ok(out) => report
            .warnings
            .push(format!("{task_id}: worktree remove: {}", out.stderr.trim())),
        Err(err) => report
            .warnings
            .push(format!("{task_id}: worktree remove: {err}")),
    }
}

/// Deletes only directories that git itself lists as ignored and whose name
/// is a build cache; a tracked `build/` (or one holding a tracked file) is
/// never listed as ignored, so it survives.
fn purge_build_caches(task_id: &str, tree: &Path, report: &mut GcReport) {
    let listing = match git(
        tree,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=traditional",
            "--untracked-files=normal",
        ],
    ) {
        Ok(text) => text,
        Err(err) => {
            report
                .warnings
                .push(format!("{task_id}: status --ignored: {err}"));
            return;
        }
    };
    for record in listing.split('\0') {
        let Some(rel) = record.strip_prefix("!! ") else {
            continue;
        };
        let Some(dir) = rel.strip_suffix('/') else {
            continue;
        };
        let rel_path = Path::new(dir);
        let plain = rel_path
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        let is_cache = rel_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| CACHE_DIRS.contains(&n));
        if !plain || !is_cache {
            continue;
        }
        let path = tree.join(rel_path);
        if !is_real_dir(&path) {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => report.removed_files.push(path.display().to_string()),
            Err(err) => report
                .warnings
                .push(format!("{task_id}: remove {}: {err}", path.display())),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "disk_reclaim_tests.rs"]
mod tests;
