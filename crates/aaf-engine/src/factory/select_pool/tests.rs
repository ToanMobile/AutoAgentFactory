#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use aaf_domain::account::{AccountProfile, ProviderKind};
use aaf_domain::config::AccountSelection;
use aaf_domain::ports::{AccountStore, Clock, RunStore, TaskStore};
use aaf_domain::run::{RunRecord, RunStatus};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};

use super::{AccountPool, Purpose, RouterPool, SelectingPool};
use crate::db::Db;

struct TestClock(AtomicI64);

impl Clock for TestClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[test]
fn sticky_honors_settings_local_account_and_fails_over_when_busy_or_limited() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = Db::open(&root.join("aaf.db")).unwrap();
    for (id, name) in [("claude-home", "home"), ("claude-work", "work")] {
        let dir = root.join(format!("home/.claude-{name}"));
        fs::create_dir_all(&dir).unwrap();
        db.upsert_account(&AccountProfile {
            id: id.to_string(),
            provider: ProviderKind::ClaudeCode,
            config_dir: dir.to_string_lossy().into_owned(),
            name: name.to_string(),
        })
        .unwrap();
    }

    let repo = root.join("repo");
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::write(
        repo.join(".claude/settings.local.json"),
        r#"{ "account": "work" }"#,
    )
    .unwrap();

    let store = Arc::new(db.clone());
    let clock = Arc::new(TestClock(AtomicI64::new(1_000)));
    let pool = SelectingPool::new(
        RouterPool {
            accounts: store.clone(),
            runs: store.clone(),
            clock,
            leases_dir: root.join("leases"),
            max_concurrent_per_account: 1,
            provider: Some(ProviderKind::ClaudeCode),
        },
        AccountSelection::Sticky,
        &repo,
        store,
    );

    // First run with no history honors `.claude/settings.local.json` ("work" -> "claude-work").
    let first = pool.acquire_for("t1", Purpose::Work).unwrap().unwrap();
    assert_eq!(first.account_id(), Some("claude-work"));

    // While "claude-work" is busy (leased), another work job fails over to "claude-home".
    let while_busy = pool.acquire_for("t2", Purpose::Work).unwrap().unwrap();
    assert_eq!(while_busy.account_id(), Some("claude-home"));
    drop(while_busy);
    drop(first);

    // When "claude-work" is cooling down (rate-limited), sticky still fails over to "claude-home".
    db.set_cooldown("claude-work", Some(9_000)).unwrap();
    let while_limited = pool.acquire_for("t3", Purpose::Work).unwrap().unwrap();
    assert_eq!(while_limited.account_id(), Some("claude-home"));
    drop(while_limited);

    // Once "claude-work" recovers:
    // - a task with its own history (`t3` on `claude-home`) keeps its task account (`of_task`),
    // - a fresh task (`t4`) prefers `.claude/settings.local.json` (`claude-work`) over repo history (`of_repo`).
    db.set_cooldown("claude-work", None).unwrap();
    let spec = ImmutableSpec {
        description: "test".to_string(),
        acceptance: vec!["ok".to_string()],
    };
    let repo_str = repo.to_string_lossy().into_owned();
    let mut t3 = Task::new_root("t3", &repo_str, "t3", spec, Priority::P2, 1);
    t3.state = TaskState::Ready;
    db.insert_task(&t3).unwrap();
    db.insert_run(&RunRecord {
        id: "run-t3-1".to_string(),
        task_id: "t3".to_string(),
        account_id: Some("claude-home".to_string()),
        executor: "claude".to_string(),
        worktree_path: String::new(),
        branch: String::new(),
        status: RunStatus::Succeeded,
        exit_code: Some(0),
        tokens_in: 0,
        tokens_out: 0,
        started_at: 1_000,
        ended_at: Some(1_001),
    })
    .unwrap();

    let t3_next = pool.acquire_for("t3", Purpose::Work).unwrap().unwrap();
    assert_eq!(t3_next.account_id(), Some("claude-home"));
    drop(t3_next);

    let t4_next = pool.acquire_for("t4", Purpose::Work).unwrap().unwrap();
    assert_eq!(t4_next.account_id(), Some("claude-work"));
    drop(t4_next);
}

#[test]
fn audit_waits_for_non_author_when_multi_account_pool_and_falls_back_when_single() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = Db::open(&root.join("aaf.db")).unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let spec = ImmutableSpec {
        description: "audit test".to_string(),
        acceptance: vec!["ok".to_string()],
    };
    let repo_str = repo.to_string_lossy().into_owned();
    let mut t1 = Task::new_root("t1", &repo_str, "t1", spec, Priority::P2, 1);
    t1.state = TaskState::Gating;
    db.insert_task(&t1).unwrap();
    db.insert_run(&RunRecord {
        id: "run-t1".to_string(),
        task_id: "t1".to_string(),
        account_id: Some("claude-a".to_string()),
        executor: "claude".to_string(),
        worktree_path: String::new(),
        branch: String::new(),
        status: RunStatus::Succeeded,
        exit_code: Some(0),
        tokens_in: 0,
        tokens_out: 0,
        started_at: 1_000,
        ended_at: Some(1_001),
    })
    .unwrap();

    let dir_a = root.join("home/.claude-a");
    fs::create_dir_all(&dir_a).unwrap();
    let prof = |id: &str, name: &str, dir: &std::path::Path| AccountProfile {
        id: id.into(),
        provider: ProviderKind::ClaudeCode,
        config_dir: dir.to_string_lossy().into_owned(),
        name: name.into(),
    };
    db.upsert_account(&prof("claude-a", "a", &dir_a)).unwrap();

    let store = Arc::new(db.clone());
    let clock = Arc::new(TestClock(AtomicI64::new(1_000)));
    let make_pool = || {
        let rp = RouterPool {
            accounts: store.clone(),
            runs: store.clone(),
            clock: clock.clone(),
            leases_dir: root.join("leases"),
            max_concurrent_per_account: 1,
            provider: Some(ProviderKind::ClaudeCode),
        };
        SelectingPool::new(rp, AccountSelection::Sticky, &repo, store.clone())
    };

    let solo_grant = make_pool()
        .acquire_for("t1", Purpose::Audit)
        .unwrap()
        .unwrap();
    assert_eq!(solo_grant.account_id(), Some("claude-a"));
    drop(solo_grant);

    let dir_b = root.join("home/.claude-b");
    fs::create_dir_all(&dir_b).unwrap();
    db.upsert_account(&prof("claude-b", "b", &dir_b)).unwrap();
    db.set_cooldown("claude-b", Some(9_000)).unwrap();

    let multi_pool = make_pool();
    assert!(
        multi_pool
            .acquire_for("t1", Purpose::Audit)
            .unwrap()
            .is_none()
    );

    db.set_cooldown("claude-b", None).unwrap();
    let ind_grant = multi_pool
        .acquire_for("t1", Purpose::Audit)
        .unwrap()
        .unwrap();
    assert_eq!(ind_grant.account_id(), Some("claude-b"));
}

#[test]
fn audit_reserve_keeps_one_slot_for_post_audit_and_never_deadlocks_solo() {
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let db = Db::open(&root.join("aaf.db")).unwrap();
    for (id, name) in [("claude-a", "a"), ("claude-b", "b")] {
        let cfg = root.join(format!("home/.{id}"));
        fs::create_dir_all(&cfg).unwrap();
        let p = AccountProfile {
            id: id.into(),
            provider: ProviderKind::ClaudeCode,
            config_dir: cfg.to_string_lossy().into_owned(),
            name: name.into(),
        };
        db.upsert_account(&p).unwrap();
    }
    let store = Arc::new(db.clone());
    let gating_pending = Arc::new(AtomicBool::new(true));
    let flag = gating_pending.clone();
    let rp = RouterPool {
        accounts: store.clone(),
        runs: store.clone(),
        clock: Arc::new(TestClock(AtomicI64::new(1_000))),
        leases_dir: root.join("leases"),
        max_concurrent_per_account: 1,
        provider: Some(ProviderKind::ClaudeCode),
    };
    let pool = SelectingPool::new(rp, AccountSelection::Sticky, &repo, store)
        .with_audit_reserve(Arc::new(move || flag.load(Ordering::Relaxed)));

    let g1 = pool.acquire_for("t-work-1", Purpose::Work).unwrap();
    assert!(g1.is_some());
    assert!(
        pool.acquire_for("t-work-2", Purpose::Work)
            .unwrap()
            .is_none()
    );
    let g_audit = pool.acquire_for("t-gate-1", Purpose::Audit).unwrap();
    assert!(g_audit.is_some());
    drop(g_audit);

    gating_pending.store(false, Ordering::Relaxed);
    let g2 = pool.acquire_for("t-work-2", Purpose::Work).unwrap();
    assert!(g2.is_some());
    drop((g1, g2));

    gating_pending.store(true, Ordering::Relaxed);
    db.set_cooldown("claude-b", Some(9_000)).unwrap();
    let solo = pool.acquire_for("t-work-3", Purpose::Work).unwrap();
    assert_eq!(
        solo.as_ref().and_then(super::Grant::account_id),
        Some("claude-a")
    );
}
