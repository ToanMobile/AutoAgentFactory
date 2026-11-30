use super::*;
use aaf_domain::task::{ImmutableSpec, Priority};

#[test]
fn unblock_task_appends_unblocked_note_and_transitions_to_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-blk",
        "/repo",
        "Blocked task",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P2,
        10,
    );
    task.state = TaskState::Blocked;
    task.blocked_reason = Some(BlockedReason::Stuck {
        detail: "two fails".into(),
    });
    db.insert_task(&task).unwrap();

    let out = unblock_task(&db, "t-blk", "aaf board unblock", "human", 20).unwrap();
    assert!(!out.budget_reset);
    assert!(!out.plan_approved);

    let updated = db.get_task("t-blk").unwrap();
    assert_eq!(updated.state, TaskState::Ready);
    assert!(
        updated
            .context_notes
            .iter()
            .any(|n| n == "unblocked: aaf board unblock"),
        "missing unblocked note: {:?}",
        updated.context_notes
    );
}

#[test]
fn unblock_budget_exceeded_preserves_already_approved_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-bud",
        "/repo",
        "Budget blocked task",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P1,
        10,
    );
    task.state = TaskState::Blocked;
    task.blocked_reason = Some(BlockedReason::BudgetExceeded {
        detail: "root token budget exceeded".into(),
    });
    task.context_notes
        .push("plan_approved: approved plan [plan_contract_hash=abc]".into());
    db.insert_task(&task).unwrap();
    let out = unblock_task(&db, "t-bud", "aaf board unblock", "human", 20).unwrap();
    assert!(
        out.plan_approved,
        "unblocking a budget_exceeded task with plan_approved note must preserve the plan"
    );
    let events = db.events_for_task("t-bud", 10).unwrap();
    assert!(
        !aaf_engine::plan_debate::state::is_human_unblock_event(&events[0]),
        "preserved plan unblock must not wipe the converged plan epoch"
    );
}

#[test]
fn clear_stale_receipts_preserves_sibling_main_approvals() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let worktrees = tmp.path().join("worktrees");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    let db = Db::open(&data.join("aaf.db")).unwrap();
    let task = Task::new_root(
        "t1",
        repo.to_string_lossy().into_owned(),
        "Task 1",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec![],
        },
        Priority::P2,
        1,
    );
    let wt = worktree_path(&repo, &worktrees, &task.id).unwrap();
    fs::create_dir_all(&wt).unwrap();
    let main_dir = data.join("approvals").join(aaf_fp::repo_id(&repo));
    let wt_dir = data.join("approvals").join(aaf_fp::repo_id(&wt));
    fs::create_dir_all(&main_dir).unwrap();
    fs::create_dir_all(&wt_dir).unwrap();
    fs::write(wt_dir.join("fp-task.json"), "{}").unwrap();
    fs::write(main_dir.join("fp-task.json"), "{}").unwrap();
    fs::write(main_dir.join("fp-sibling.json"), "{}").unwrap();

    let ctx = Ctx {
        cwd: repo.clone(),
        home: tmp.path().join("home"),
        data_dir: data,
        config_dir: tmp.path().join("config"),
        worktrees_dir: worktrees,
        path_var: std::ffi::OsString::new(),
        run_id: None,
        stdin_is_tty: false,
        aaf_env: Vec::new(),
    };
    clear_stale_receipts(&db, &task, &ctx);

    assert!(!wt_dir.exists());
    assert!(!main_dir.join("fp-task.json").exists());
    assert!(main_dir.join("fp-sibling.json").exists());
}

#[test]
fn approve_if_unchanged_refuses_a_locked_diff_edited_after_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("tests")).unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("tests/it.rs"), "// v1\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);
    fs::write(repo.join("tests/it.rs"), "// v2\n").unwrap();
    let ctx = Ctx {
        cwd: repo.clone(),
        home: root.join("home"),
        data_dir: root.join("data"),
        config_dir: root.join("config"),
        worktrees_dir: root.join("worktrees"),
        path_var: std::env::var_os("PATH").unwrap_or_default(),
        run_id: None,
        stdin_is_tty: false,
        aaf_env: Vec::new(),
    };

    let (_, preview) = eval_tree_head_lock(&ctx, &repo).unwrap();
    assert!(!preview.locked_changes.is_empty() && !preview.lock_fp.is_empty());
    fs::write(repo.join("tests/it.rs"), "// v3 after preview\n").unwrap();

    let refused = approve_if_unchanged(&ctx, &repo, &preview.lock_fp, "alice");
    assert!(
        matches!(refused, Err(ApproveRefusal::FpChanged)),
        "{refused:?}"
    );
    assert!(
        !ctx.data_dir.join("approvals").exists(),
        "an approval was written for a diff the reviewer never saw"
    );

    // The diff the reviewer did see is signed.
    let (_, now) = eval_tree_head_lock(&ctx, &repo).unwrap();
    let signed = approve_if_unchanged(&ctx, &repo, &now.lock_fp, "alice").unwrap();
    assert_eq!(signed.lock_fp, now.lock_fp);
    assert!(ctx.data_dir.join("approvals").exists());
}

fn adopting_task(db: &Db, repo: &Path) {
    let mut task = Task::new_root(
        "t-ad",
        repo.to_string_lossy(),
        "adopted",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P1,
        10,
    );
    task.state = TaskState::Adopting;
    db.insert_task(&task).unwrap();
}

#[test]
fn approve_and_regate_refuses_adopting_before_signing_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let db = Db::open(&root.join("aaf.db")).unwrap();
    adopting_task(&db, &repo);
    let ctx = Ctx {
        cwd: repo.clone(),
        home: root.join("home"),
        data_dir: root.join("data"),
        config_dir: root.join("config"),
        worktrees_dir: root.join("worktrees"),
        path_var: std::env::var_os("PATH").unwrap_or_default(),
        run_id: None,
        stdin_is_tty: false,
        aaf_env: Vec::new(),
    };
    let before = db.get_task("t-ad").unwrap();

    for expected in [None, Some("deadbeef")] {
        let err = approve_and_regate(&db, &ctx, "t-ad", "alice", expected, "test", "alice", 99)
            .err()
            .unwrap();
        assert!(
            matches!(&err, ApproveOpError::Port(PortError::Conflict(m)) if m.contains("adopting")),
            "{err:?}"
        );
    }
    assert_eq!(db.get_task("t-ad").unwrap(), before);
    assert!(
        !ctx.data_dir.join("approvals").exists(),
        "an approval was signed for an adopted PR"
    );
    assert!(db.events_for_task("t-ad", 10).unwrap().is_empty());
}

#[test]
fn unblock_and_rework_do_not_touch_an_adopting_task() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = Db::open(&root.join("aaf.db")).unwrap();
    adopting_task(&db, &root);
    let ctx = Ctx {
        cwd: root.clone(),
        home: root.join("home"),
        data_dir: root.join("data"),
        config_dir: root.join("config"),
        worktrees_dir: root.join("worktrees"),
        path_var: std::ffi::OsString::new(),
        run_id: None,
        stdin_is_tty: false,
        aaf_env: Vec::new(),
    };
    let before = db.get_task("t-ad").unwrap();

    let err = unblock_task(&db, "t-ad", "aaf board unblock", "human", 99)
        .err()
        .unwrap();
    assert!(
        matches!(
            err,
            TaskOpError::WrongState {
                actual: TaskState::Adopting,
                ..
            }
        ),
        "{err:?}"
    );
    for rerun in [false, true] {
        let err = rework_task(&db, &ctx, "t-ad", "again", rerun, "why", "human", 99)
            .err()
            .unwrap();
        assert!(
            matches!(
                err,
                TaskOpError::WrongState {
                    actual: TaskState::Adopting,
                    ..
                }
            ),
            "{err:?}"
        );
    }
    assert_eq!(db.get_task("t-ad").unwrap(), before);
    assert!(db.events_for_task("t-ad", 10).unwrap().is_empty());
}

#[test]
fn unblock_with_steer_after_plan_approval_refuses_auto_approve() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-steer-plan",
        "/repo",
        "Task needing replan after steer",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P1,
        10,
    );
    task.state = TaskState::Blocked;
    task.blocked_reason = Some(BlockedReason::NeedsHuman {
        why: format!("{PLAN_APPROVAL_PREFIX} old plan summary"),
    });
    task.context_notes = vec![
        "plan_approved: old plan summary [plan_contract_hash=abc]".into(),
        "steer: change architecture to module B".into(),
    ];
    db.insert_task(&task).unwrap();

    let out = unblock_task(&db, "t-steer-plan", "aaf board unblock", "human", 20).unwrap();
    assert!(
        !out.plan_approved,
        "unblocking after human steer must force re-planning instead of reusing stale plan"
    );
}

#[test]
fn unblock_clears_proof_device_pause_only_for_device_unavailable_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let repo = "/repo-proof";

    // Pause repo due to offline proof device.
    aaf_engine::unblocker::ladder::pause_proof_device(&db, repo, 1_000).unwrap();
    assert!(aaf_engine::unblocker::ladder::is_proof_device_paused(&db, repo, 1_010).unwrap());

    // Case 1: Unblocking an unrelated task whose error text casually mentions "emulator"
    // must NOT clear the repo-wide proof device pause.
    let mut unrelated = Task::new_root(
        "t-unrelated",
        repo,
        "unrelated app bug mentioning emulator",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P1,
        1_000,
    );
    unrelated.state = TaskState::Blocked;
    unrelated.blocked_reason = Some(BlockedReason::NeedsHuman {
        why: "unit test EmulatorViewModelTest failed on assertion".into(),
    });
    db.insert_task(&unrelated).unwrap();
    unblock_task(&db, "t-unrelated", "aaf board unblock", "human", 1_020).unwrap();
    assert!(
        aaf_engine::unblocker::ladder::is_proof_device_paused(&db, repo, 1_025).unwrap(),
        "unblocking unrelated task must preserve repo-wide proof device pause"
    );

    // Case 2: Unblocking a real device-unavailable block built by `proof_only_block_message`
    // MUST clear the repo-wide proof device pause immediately.
    let wrapped = aaf_domain::proof::proof_only_block_message(
        &["proof required: adb: no devices/emulators found".to_string()],
        true,
    )
    .expect("expected wrapped DeviceUnavailable block message");
    let mut device_task = Task::new_root(
        "t-device-offline",
        repo,
        "blocked by offline emulator",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P1,
        1_000,
    );
    device_task.state = TaskState::Blocked;
    device_task.blocked_reason = Some(BlockedReason::NeedsHuman { why: wrapped });
    db.insert_task(&device_task).unwrap();
    unblock_task(&db, "t-device-offline", "aaf board unblock", "human", 1_030).unwrap();
    assert!(
        !aaf_engine::unblocker::ladder::is_proof_device_paused(&db, repo, 1_035).unwrap(),
        "unblocking wrapped proof_only_block_message must clear proof_device_pause"
    );
}
