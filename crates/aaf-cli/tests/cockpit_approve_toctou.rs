#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]
//! Head-lock approve TOCTOU: the head-lock approval is bound to the locked
//! diff the reviewer was shown (`eval_task_head_lock` preview -> `approve_and_regate`).

#[path = "../src/ctx.rs"]
mod ctx;
#[path = "../src/output.rs"]
mod output;

#[path = "../src/cmd"]
mod cmd {
    pub mod task_ops;
}

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use aaf_domain::config::RepoConfig;
use aaf_domain::gate::LockStatus;
use aaf_domain::ports::TaskStore;
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::db::{Db, RoDbCache};
use aaf_engine::gate::{GIT_TIMEOUT, GateError, base, head_lock};
use aaf_engine::git::worktree;
use tempfile::TempDir;

use crate::cmd::task_ops::{ApproveOpError, approve_and_regate, eval_task_head_lock};
use crate::ctx::Ctx;

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=f@example.invalid",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn fixture_ctx() -> (TempDir, Ctx) {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "toctou fixture\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let ctx = Ctx {
        cwd: repo,
        home: root.join("home"),
        data_dir: root.join("data"),
        config_dir: root.join("config"),
        worktrees_dir: root.join("worktrees"),
        path_var: std::env::var_os("PATH").unwrap_or_default(),
        run_id: None,
        stdin_is_tty: true,
        aaf_env: Vec::new(),
    };
    fs::create_dir_all(&ctx.data_dir).unwrap();
    (tmp, ctx)
}

fn spec(desc: &str) -> ImmutableSpec {
    ImmutableSpec {
        description: desc.to_string(),
        acceptance: vec!["passes verification".to_string()],
    }
}

#[test]
fn approve_refuses_when_locked_file_changes_after_preview() {
    let (_tmp, ctx) = fixture_ctx();
    let repo = ctx.cwd.clone();
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("tests/it.rs"), "// v1\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add test"]);
    fs::write(repo.join("tests/it.rs"), "// v2\n").unwrap();
    {
        let db = Db::open(&ctx.data_dir.join("aaf.db")).unwrap();
        let mut task = Task::new_root(
            "t-toctou",
            repo.to_string_lossy(),
            "Approve locked change",
            spec("toctou"),
            Priority::P1,
            1_700_000_000,
        );
        task.state = TaskState::Blocked;
        db.insert_task(&task).unwrap();
    }

    let ro = RoDbCache::new(ctx.data_dir.join("aaf.db"));
    let ro_db = ro.open().unwrap().unwrap();
    let (_, preview) = eval_task_head_lock(ro_db, "t-toctou", &ctx).unwrap();
    assert!(!preview.locked_changes.is_empty());
    assert!(!preview.lock_fp.is_empty());

    // Mutate the locked file between preview/confirm and signing.
    fs::write(repo.join("tests/it.rs"), "// v3\n").unwrap();

    let db = Db::open(&ctx.data_dir.join("aaf.db")).unwrap();
    let err = approve_and_regate(
        &db,
        &ctx,
        "t-toctou",
        "alice",
        Some(&preview.lock_fp),
        "approve",
        "human",
        1_700_000_001,
    )
    .err()
    .unwrap();
    assert!(
        matches!(err, ApproveOpError::Gate(GateError::LockFpChanged)),
        "expected LockFpChanged, got {err:?}"
    );
    assert!(!ctx.data_dir.join("approvals").exists());
    assert_eq!(db.get_task("t-toctou").unwrap().state, TaskState::Blocked);

    let cfg = RepoConfig::default();
    let b = base::resolve(&repo, &cfg.gate.base_ref, GIT_TIMEOUT).unwrap();
    let eval = head_lock::evaluate(&ctx.data_dir, &repo, &cfg, &b.diff_target);
    assert_eq!(eval.status, LockStatus::Blocked);
}

#[test]
fn approve_refuses_when_base_ref_moves_after_preview() {
    let (_tmp, ctx) = fixture_ctx();
    let repo = ctx.cwd.clone();
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("tests/a.rs"), "// a0\n").unwrap();
    fs::write(repo.join("tests/b.rs"), "// b0\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add locked tests"]);

    let wt = worktree::create(&repo, &ctx.worktrees_dir, "t-base", "main").unwrap();
    fs::write(wt.path.join("tests/b.rs"), "// b1\n").unwrap();
    git(&wt.path, &["add", "-A"]);
    git(&wt.path, &["commit", "-q", "-m", "edit b"]);
    let c1 = git(&wt.path, &["rev-parse", "HEAD"]);
    fs::write(wt.path.join("tests/a.rs"), "// a1\n").unwrap();
    git(&wt.path, &["add", "-A"]);
    git(&wt.path, &["commit", "-q", "-m", "edit a"]);

    {
        let db = Db::open(&ctx.data_dir.join("aaf.db")).unwrap();
        let mut task = Task::new_root(
            "t-base",
            repo.to_string_lossy(),
            "Approve with moving base",
            spec("base move toctou"),
            Priority::P1,
            1_700_000_000,
        );
        task.state = TaskState::Blocked;
        db.insert_task(&task).unwrap();
    }

    let ro = RoDbCache::new(ctx.data_dir.join("aaf.db"));
    let ro_db = ro.open().unwrap().unwrap();
    let (tree, preview) = eval_task_head_lock(ro_db, "t-base", &ctx).unwrap();
    assert_eq!(tree, wt.path);
    assert!(!preview.locked_changes.is_empty());

    // Advance base ref between preview/confirm and signing.
    git(&repo, &["merge", "--ff-only", &c1]);

    let db = Db::open(&ctx.data_dir.join("aaf.db")).unwrap();
    let err = approve_and_regate(
        &db,
        &ctx,
        "t-base",
        "alice",
        Some(&preview.lock_fp),
        "approve",
        "human",
        1_700_000_001,
    )
    .err()
    .unwrap();
    assert!(
        matches!(err, ApproveOpError::Gate(GateError::LockFpChanged)),
        "expected LockFpChanged, got {err:?}"
    );
    assert!(!ctx.data_dir.join("approvals").exists());
    assert_eq!(db.get_task("t-base").unwrap().state, TaskState::Blocked);

    let cfg = RepoConfig::default();
    let b = base::resolve(&wt.path, &cfg.gate.base_ref, GIT_TIMEOUT).unwrap();
    let eval = head_lock::evaluate(&ctx.data_dir, &wt.path, &cfg, &b.diff_target);
    assert_eq!(eval.status, LockStatus::Blocked);
}

#[test]
fn a13_approve_refuses_when_locked_diff_changes_after_preview() {
    let (_tmp, ctx) = fixture_ctx();
    let repo = ctx.cwd.clone();
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("tests/it.rs"), "// v1\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add locked test"]);
    fs::write(repo.join("tests/it.rs"), "// v2\n").unwrap();
    {
        let db = Db::open(&ctx.data_dir.join("aaf.db")).unwrap();
        let task = Task::new_root(
            "t-toctou",
            repo.to_string_lossy(),
            "Approve locked change",
            spec("Approve test edit"),
            Priority::P1,
            1_700_000_000,
        );
        db.insert_task(&task).unwrap();
    }

    let ro = RoDbCache::new(ctx.data_dir.join("aaf.db"));
    let ro_db = ro.open().unwrap().unwrap();
    let (_, preview) = eval_task_head_lock(ro_db, "t-toctou", &ctx).unwrap();
    assert!(!preview.locked_changes.is_empty());

    let it = repo.join("tests/it.rs");
    fs::write(&it, "// v3 sneaked in after preview\n").unwrap();

    let db = Db::open(&ctx.data_dir.join("aaf.db")).unwrap();
    let err = approve_and_regate(
        &db,
        &ctx,
        "t-toctou",
        "bob",
        Some(&preview.lock_fp),
        "approve",
        "human",
        1_700_000_001,
    )
    .err()
    .unwrap();
    assert!(
        matches!(err, ApproveOpError::Gate(GateError::LockFpChanged)),
        "expected LockFpChanged, got {err:?}"
    );
    assert!(!ctx.data_dir.join("approvals").exists());

    let cfg = RepoConfig::default();
    let base_info = base::resolve(&repo, &cfg.gate.base_ref, GIT_TIMEOUT).unwrap();
    assert_eq!(
        head_lock::evaluate(&ctx.data_dir, &repo, &cfg, &base_info.diff_target).status,
        LockStatus::Blocked,
        "approval signed a locked diff the reviewer never saw"
    );
}
