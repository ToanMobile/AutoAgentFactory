//! b178: the in-run disk reclaim on real git worktrees.

use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use aaf_domain::task::TaskState;

use super::reclaim_idle_task_trees;
use crate::git::worktree;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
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
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

struct Fixture {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    worktrees: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        write(&repo.join(".gitignore"), "build/\n.gradle/\n.cxx/\n*.o\n");
        write(&repo.join("app/src/Main.kt"), "fun main() {}\n");
        // A tracked `build/` directory: sources, not a cache.
        write(&repo.join("tools/build/keep.sh"), "echo keep\n");
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["add", "-f", "tools/build/keep.sh"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        Fixture {
            repo,
            worktrees: root.join("wt"),
            data: root.join("data"),
            _tmp: tmp,
        }
    }

    fn tree(&self, task_id: &str) -> PathBuf {
        worktree::create(&self.repo, &self.worktrees, task_id, "main")
            .unwrap()
            .path
    }

    fn branch_exists(&self, task_id: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/aaf/{task_id}"),
            ])
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Holds the repository's `.run.lock` the way a live `aaf run` does.
    fn hold_run_lock(&self) -> File {
        let locks = self.data.join("locks");
        fs::create_dir_all(&locks).unwrap();
        let path = locks.join(format!("{}.run.lock", aaf_fp::repo_id(&self.repo)));
        let file = File::create(path).unwrap();
        file.try_lock().unwrap();
        file
    }
}

fn tasks(list: &[(&str, TaskState)]) -> Vec<(String, TaskState)> {
    list.iter().map(|(id, s)| ((*id).to_string(), *s)).collect()
}

#[test]
fn b178_reclaim_removes_idle_trees_and_caches_while_the_run_lock_is_held() {
    let fx = Fixture::new();
    let cancelled = fx.tree("tc");
    // Done, squash-merged: its tip is not an ancestor of the base.
    let done = fx.tree("td");
    write(&done.join("app/src/Done.kt"), "// squashed\n");
    run_git(&done, &["add", "-A"]);
    run_git(&done, &["commit", "-q", "-m", "work"]);
    write(&done.join("app/build/out.bin"), "cache");
    let dirty = fx.tree("tx");
    write(&dirty.join("app/src/Wip.kt"), "// not committed\n");
    let blocked = fx.tree("tb");
    for cache in [
        "app/build/out.bin",
        "build/root.bin",
        ".gradle/8.7/x.lock",
        "app/.cxx/cmake/y.o",
    ] {
        write(&blocked.join(cache), "cache");
    }
    write(
        &blocked.join("tools/build/gen.o"),
        "ignored file in a tracked dir",
    );
    let locked = fx.tree("tl");
    run_git(&fx.repo, &["worktree", "lock", locked.to_str().unwrap()]);
    let busy = fx.tree("tr");
    let ready = fx.tree("ty");

    let _run_lock = fx.hold_run_lock();
    let report = reclaim_idle_task_trees(
        &fx.repo,
        &fx.worktrees,
        &tasks(&[
            ("tc", TaskState::Cancelled),
            ("td", TaskState::Done),
            ("tx", TaskState::Cancelled),
            ("tb", TaskState::Blocked),
            ("tl", TaskState::Cancelled),
            ("tr", TaskState::Cancelled),
            ("ty", TaskState::Ready),
        ]),
        &HashSet::from(["tr".to_string()]),
    );

    assert!(!cancelled.exists(), "{report:?}");
    assert!(
        !done.exists(),
        "a clean Done tree goes, merged or not: {report:?}"
    );
    assert!(
        fx.branch_exists("tc") && fx.branch_exists("td"),
        "branches stay"
    );
    assert!(dirty.join("app/src/Wip.kt").is_file(), "{report:?}");
    assert_eq!(report.skipped_dirty, vec!["tx".to_string()]);
    assert!(locked.is_dir(), "{report:?}");
    assert!(busy.is_dir(), "an in-flight task is never touched");
    assert!(ready.is_dir());

    assert!(blocked.join("app/src/Main.kt").is_file(), "sources stay");
    for cache in ["app/build", "build", ".gradle", "app/.cxx"] {
        assert!(!blocked.join(cache).exists(), "{cache}: {report:?}");
    }
    assert!(
        blocked.join("tools/build/keep.sh").is_file(),
        "tracked build/"
    );
    assert!(
        blocked.join("tools/build/gen.o").is_file(),
        "a tracked dir stays whole"
    );
    assert!(
        report.warnings.iter().any(|w| w.starts_with("tl:")),
        "{report:?}"
    );
}
