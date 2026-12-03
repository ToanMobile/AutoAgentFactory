#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `gc::reclaim`: idle task worktrees give disk space back without losing
//! source, commits, untracked work or anything outside the worktree.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use aaf_engine::gc::reclaim::{ReclaimInput, ReclaimReport, reclaim_idle_worktrees};
use aaf_engine::git::worktree;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

struct World {
    _tmp: TempDir,
    root: PathBuf,
    repo: PathBuf,
    worktrees: PathBuf,
}

impl World {
    fn new() -> World {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        write(
            &repo.join(".gitignore"),
            "build/\n.gradle/\nnode_modules/\n",
        );
        write(&repo.join("app/src/Main.kt"), "fun main() {}\n");
        write(
            &repo.join("docs/build/keep.md"),
            "tracked in an ignored dir\n",
        );
        git(&repo, &["add", "-A"]);
        git(&repo, &["add", "-f", "docs/build/keep.md"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let worktrees = root.join("worktrees");
        World {
            _tmp: tmp,
            root,
            repo,
            worktrees,
        }
    }

    fn tree(&self, task_id: &str) -> PathBuf {
        worktree::create(&self.repo, &self.worktrees, task_id, "main")
            .unwrap()
            .path
    }

    fn reclaim(&self, parked: &[&str], finished: &[&str], idle: Duration) -> ReclaimReport {
        self.reclaim_with(parked, finished, idle, 8, None)
    }

    fn reclaim_with(
        &self,
        parked: &[&str],
        finished: &[&str],
        min_idle: Duration,
        max_trees: usize,
        cwd: Option<&Path>,
    ) -> ReclaimReport {
        let parked: Vec<String> = parked.iter().map(|s| (*s).to_string()).collect();
        let finished: Vec<String> = finished.iter().map(|s| (*s).to_string()).collect();
        reclaim_idle_worktrees(&ReclaimInput {
            repo_root: &self.repo,
            worktrees_dir: &self.worktrees,
            parked: &parked,
            finished: &finished,
            cwd,
            now: SystemTime::now(),
            min_idle,
            max_trees,
        })
    }
}

fn add_build_output(wt: &Path) {
    write(&wt.join("build/out.bin"), "x");
    write(&wt.join(".gradle/8.9/cache.bin"), "x");
    write(&wt.join("feature/reader/build/r.class"), "x");
}

#[test]
fn parked_worktree_loses_only_ignored_untracked_build_output() {
    let w = World::new();
    let wt = w.tree("t-park");
    add_build_output(&wt);
    write(&wt.join("docs/build/gen.txt"), "beside a tracked file");
    write(&wt.join("node_modules/pkg/build/z.js"), "dependency");
    write(
        &wt.join("lib/target/not-ignored.txt"),
        "untracked, not ignored",
    );
    write(&wt.join("a/b/c/d/build/deep.bin"), "too deep to look at");
    let outside = w.root.join("outside");
    write(&outside.join("precious.txt"), "outside the worktree");
    fs::create_dir_all(wt.join("sym")).unwrap();
    std::os::unix::fs::symlink(&outside, wt.join("sym/build")).unwrap();

    let report = w.reclaim(&["t-park"], &[], Duration::ZERO);

    for gone in ["build", ".gradle", "feature/reader/build"] {
        assert!(!wt.join(gone).exists(), "{gone} kept: {report:?}");
    }
    assert_eq!(report.stripped.len(), 3, "{report:?}");
    for kept in [
        "app/src/Main.kt",
        "docs/build/keep.md",
        "docs/build/gen.txt",
        "node_modules/pkg/build/z.js",
        "lib/target/not-ignored.txt",
        "a/b/c/d/build/deep.bin",
    ] {
        assert!(wt.join(kept).exists(), "{kept} removed: {report:?}");
    }
    assert!(outside.join("precious.txt").exists());
    assert!(fs::symlink_metadata(wt.join("sym/build")).is_ok());
    // The symlink is never even looked at: no "beyond a symbolic link" refusal.
    assert!(report.warnings.is_empty(), "{report:?}");
    assert!(report.removed_worktrees.is_empty());
}

#[test]
fn recently_touched_worktree_is_kept() {
    let w = World::new();
    let wt = w.tree("t-fresh");
    add_build_output(&wt);

    let report = w.reclaim(&["t-fresh"], &["t-fresh"], Duration::from_secs(3600));

    assert!(wt.join("build/out.bin").exists(), "{report:?}");
    assert!(report.stripped.is_empty() && report.removed_worktrees.is_empty());
}

#[test]
fn locked_worktree_is_kept() {
    let w = World::new();
    let wt = w.tree("t-lock");
    add_build_output(&wt);
    git(&w.repo, &["worktree", "lock", wt.to_str().unwrap()]);

    let report = w.reclaim(&["t-lock"], &[], Duration::ZERO);

    assert!(wt.join("build/out.bin").exists(), "{report:?}");
    assert!(
        report.warnings.iter().any(|w| w.contains("locked")),
        "{report:?}"
    );
}

#[test]
fn worktree_holding_cwd_is_kept() {
    let w = World::new();
    let wt = w.tree("t-cwd");
    add_build_output(&wt);

    let report = w.reclaim_with(&["t-cwd"], &[], Duration::ZERO, 8, Some(&wt.join("app")));

    assert!(wt.join("build/out.bin").exists(), "{report:?}");
    assert!(report.stripped.is_empty());
}

#[test]
fn detached_worktree_is_kept() {
    let w = World::new();
    let wt = w.tree("t-detached");
    add_build_output(&wt);
    git(&wt, &["checkout", "-q", "--detach"]);

    let report = w.reclaim(&["t-detached"], &["t-detached"], Duration::ZERO);

    assert!(wt.join("build/out.bin").exists(), "{report:?}");
    assert!(report.removed_worktrees.is_empty() && report.stripped.is_empty());
}

#[test]
fn finished_clean_worktree_is_removed_and_its_branch_and_commits_kept() {
    let w = World::new();
    let wt = w.tree("t-done");
    write(&wt.join("app/src/Feature.kt"), "fun feature() {}\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "feature"]);
    let head = git(&wt, &["rev-parse", "HEAD"]);
    add_build_output(&wt);

    let report = w.reclaim(&[], &["t-done"], Duration::ZERO);

    assert_eq!(report.removed_worktrees, ["t-done"], "{report:?}");
    assert!(!wt.exists());
    assert_eq!(git(&w.repo, &["rev-parse", "refs/heads/aaf/t-done"]), head);
    let again = worktree::attach_existing_branch(&w.repo, &w.worktrees, "t-done", None)
        .unwrap()
        .unwrap();
    assert!(again.path.join("app/src/Feature.kt").exists());
}

#[test]
fn finished_worktree_with_untracked_work_is_kept_but_stripped() {
    let w = World::new();
    let wt = w.tree("t-dirty");
    add_build_output(&wt);
    write(&wt.join("notes.txt"), "untracked work");

    let report = w.reclaim(&[], &["t-dirty"], Duration::ZERO);

    assert!(report.removed_worktrees.is_empty(), "{report:?}");
    assert!(wt.join("notes.txt").exists());
    assert!(!wt.join("build").exists(), "{report:?}");
}

#[test]
fn one_call_changes_at_most_max_trees_worktrees() {
    let w = World::new();
    let first = w.tree("t-a");
    let second = w.tree("t-b");
    let empty = w.tree("t-empty");
    add_build_output(&first);
    add_build_output(&second);

    let report = w.reclaim_with(&["t-empty", "t-a", "t-b"], &[], Duration::ZERO, 1, None);

    assert!(empty.exists());
    assert!(!first.join("build").exists(), "{report:?}");
    assert!(second.join("build/out.bin").exists(), "{report:?}");
}

#[test]
fn task_without_a_worktree_is_skipped_quietly() {
    let w = World::new();
    let report = w.reclaim(&["t-none"], &["t-none2"], Duration::ZERO);
    assert_eq!(report, ReclaimReport::default());
}
