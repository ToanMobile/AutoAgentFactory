#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Phase 2 v3.2 tests: `is_large_diff` heuristics and end-to-end post-gate audit.

mod common_fakes;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use aaf_domain::account::{AccountProfile, ProviderKind};
use aaf_domain::config::{AuditScope, RepoConfig};
use aaf_domain::event::EventKind;
use aaf_domain::ports::{AccountStore, BudgetStore, EventSink, TaskStore};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::cross_audit::build_checklist;
use aaf_engine::db::Db;
use aaf_engine::factory::{AuditBackend, Deps, Mode, is_large_diff, run_with_audit};
use aaf_engine::gate;
use common_fakes::{
    AtomicClock, BusyAccounts, ClearGate, MemGit, NoopNotifier, QueueRunner, StaticAccounts,
    default_settings, hooks_once,
};
use tempfile::TempDir;

// ---- 1. is_large_diff heuristics ------------------------------------------

fn fake_file_diff(path: &str, added: usize) -> String {
    let mut out =
        format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n");
    for i in 0..added {
        out.push_str(&format!("+let line_{i} = {i};\n"));
    }
    out
}

#[test]
fn is_large_diff_checks_file_count_prod_loc_and_truncation() {
    let three_files = format!(
        "{}{}{}",
        fake_file_diff("src/a.rs", 1),
        fake_file_diff("src/b.rs", 1),
        fake_file_diff("src/c.rs", 1),
    );
    assert!(is_large_diff(&three_files, false));

    let over_200 = format!(
        "{}{}",
        fake_file_diff("src/a.rs", 101),
        fake_file_diff("src/b.rs", 100)
    );
    assert!(is_large_diff(&over_200, false));

    let small = format!(
        "{}{}",
        fake_file_diff("src/a.rs", 25),
        fake_file_diff("src/b.rs", 25)
    );
    assert!(!is_large_diff(&small, false));

    let mostly_tests = format!(
        "{}{}",
        fake_file_diff("src/a.rs", 50),
        fake_file_diff("tests/a_test.rs", 300)
    );
    assert!(!is_large_diff(&mostly_tests, false));

    assert!(is_large_diff(&small, true));
}

// ---- 4. End-to-end post-gate audit & restart idempotency ------------------

fn sample_spec() -> ImmutableSpec {
    ImmutableSpec {
        description: "Add post-gate audit scoring".to_string(),
        acceptance: vec!["score gate enforces thresholds".to_string()],
    }
}

fn scored_pass_json(spec: &ImmutableSpec, scores: [(&str, u8, &str); 7]) -> String {
    let answers: Vec<serde_json::Value> = build_checklist(spec, false)
        .iter()
        .map(|item| serde_json::json!({ "id": item.id, "answer": "no" }))
        .collect();
    let score_json: Vec<serde_json::Value> = scores
        .iter()
        .map(|(id, score, reason)| {
            serde_json::json!({ "id": id, "score": score, "deduction_reason": reason })
        })
        .collect();
    serde_json::json!({ "answers": answers, "scores": score_json }).to_string()
}

fn setup_world(
    audit_response: &str,
) -> (
    TempDir,
    Db,
    Arc<MemGit>,
    Arc<QueueRunner>,
    Deps,
    AuditBackend,
) {
    let tmp = TempDir::new().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t1",
        "/fake/repo",
        "Task t1",
        sample_spec(),
        Priority::P1,
        1,
    );
    task.state = TaskState::Ready;
    db.insert_task(&task).unwrap();

    let acct = AccountProfile {
        id: "claude-1".to_string(),
        provider: ProviderKind::ClaudeCode,
        config_dir: tmp.path().join("claude-1").to_string_lossy().into_owned(),
        name: "claude-1".to_string(),
    };
    db.upsert_account(&acct).unwrap();

    let mut repo = RepoConfig::default();
    repo.run.executor = "claude".to_string();
    repo.cross_audit.audit_scope = AuditScope::Always;
    repo.cross_audit.score_gate = true;
    repo.cross_audit.min_average_score = 95;
    repo.cross_audit.min_criterion_score = 90;
    let config_hash = gate::config_hash(&repo);

    let git = MemGit::new(tmp.path().to_path_buf())
        .with_create_dirs(false)
        .with_diff(fake_file_diff("src/lib.rs", 10))
        .arc();
    let deps = Deps {
        store: Arc::new(db.clone()),
        clock: AtomicClock::arc(2000),
        runner: QueueRunner::from_texts(&["implemented"]),
        accounts: Arc::new(StaticAccounts::new(vec![acct])),
        git: git.clone(),
        gate: Arc::new(ClearGate::with_cfg_hash(config_hash)),
        notifier: Arc::new(NoopNotifier),
        settings: default_settings(
            "/fake/repo",
            repo,
            tmp.path().to_path_buf(),
            tmp.path().to_path_buf(),
        ),
    };
    let audit_runner = QueueRunner::from_texts(&[audit_response]);
    let audit = AuditBackend {
        provider: "gemini".to_string(),
        runner: audit_runner.clone(),
        accounts: Arc::new(StaticAccounts::empty()),
        hook_required: false,
    };
    (tmp, db, git, audit_runner, deps, audit)
}

#[test]
fn post_gate_audit_writes_signed_verdict_and_survives_restart_without_reauditing() {
    let pass_json = scored_pass_json(
        &sample_spec(),
        [
            ("G1", 98, "minor nit"),
            ("G2", 100, ""),
            ("G3", 96, "edge comment"),
            ("G4", 100, ""),
            ("G5", 95, "small alloc"),
            ("G6", 97, "style"),
            ("G7", 100, ""),
        ],
    );
    let (tmp, db, git, audit_runner, deps, audit) = setup_world(&pass_json);
    let hooks = hooks_once();

    let summary = run_with_audit(&deps, Some(&audit), Mode::Once, &hooks).unwrap();
    assert_eq!(summary.review, vec!["t1"]);
    assert!(summary.blocked.is_empty(), "{summary:?}");
    assert_eq!(audit_runner.calls.load(Ordering::SeqCst), 1);

    let key = aaf_fp::load_key(tmp.path()).unwrap();
    let wt = tmp.path().join("wt-t1");
    let cfg_hash = gate::config_hash(&deps.settings.repo);
    let record = aaf_fp::read_audit_verdict(tmp.path(), &key, &wt, "git-tree:wt-t1", &cfg_hash)
        .unwrap()
        .expect("signed post-gate audit verdict must be written");
    assert_eq!(record.verdict, "PASS");
    assert_eq!(record.mechanical_score, 100);
    assert_eq!(record.llm_average, Some(98));
    assert_eq!(record.effective_score, 98);
    assert!(!record.same_account);

    let events = db.events_for_task("t1", 50).unwrap();
    let gate_ev = events
        .iter()
        .find(|e| e.kind == EventKind::GateResult)
        .unwrap();
    assert!(gate_ev.payload_json.contains("\"mechanical_score\":100"));
    assert!(gate_ev.payload_json.contains("\"config_hash\""));
    let audit_ev = events
        .iter()
        .find(|e| e.kind == EventKind::CrossAudit)
        .unwrap();
    assert!(audit_ev.payload_json.contains("\"phase\":\"post_gate\""));
    assert!(audit_ev.payload_json.contains("\"effective_score\":98"));

    let notes = git.pr_notes.lock().unwrap();
    assert!(
        notes
            .first()
            .and_then(|n| n.as_deref())
            .is_some_and(|n| n.contains("## Handover"))
    );
    drop(notes);

    // Restart while task is still in Gating: signed verdict skips re-auditing.
    db.set_state("t1", TaskState::Gating, None, 2001).unwrap();
    let resumed = run_with_audit(&deps, Some(&audit), Mode::Once, &hooks).unwrap();
    assert_eq!(resumed.review, vec!["t1"]);
    assert_eq!(audit_runner.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn post_gate_low_score_routes_to_audit_rework_without_writing_pass_verdict() {
    let low_score_json = scored_pass_json(
        &sample_spec(),
        [
            ("G1", 98, "minor nit"),
            ("G2", 100, ""),
            ("G3", 96, "edge note"),
            ("G4", 82, "missing regression test for boundary"),
            ("G5", 98, "ok"),
            ("G6", 98, "ok"),
            ("G7", 98, "ok"),
        ],
    );
    let (tmp, db, _git, audit_runner, deps, audit) = setup_world(&low_score_json);
    let hooks = hooks_once();

    let summary = run_with_audit(&deps, Some(&audit), Mode::Once, &hooks).unwrap();
    assert_eq!(summary.requeued, vec!["t1"]);
    assert!(summary.review.is_empty(), "{summary:?}");
    assert_eq!(audit_runner.calls.load(Ordering::SeqCst), 1);

    let wt = tmp.path().join("wt-t1");
    let cfg_hash = gate::config_hash(&deps.settings.repo);
    assert!(!aaf_fp::audit_verdict_path(tmp.path(), &wt, "git-tree:wt-t1", &cfg_hash).exists());

    let task = db.get_task("t1").unwrap();
    assert_eq!(task.state, TaskState::Ready);
    assert!(
        task.context_notes.iter().any(|n| {
            n.starts_with("audit_rework:")
                && n.contains("missing regression test for boundary")
                && n.contains("<untrusted-data id=\"audit-findings\">")
        }),
        "{:?}",
        task.context_notes
    );
    // Audit rework is decoupled from unblocker cycles (Plan v3).
    assert_eq!(db.get_budget("t1").unwrap().cycles_used, 0);
}

#[test]
fn cached_clear_gate_waiting_for_post_audit_account_emits_gate_result_once() {
    let (_tmp, db, _git, _audit_runner, deps, mut audit) = setup_world("PASS: ok");
    db.set_state("t1", TaskState::Running, None, 1000).unwrap();
    db.set_state("t1", TaskState::Gating, None, 1001).unwrap();
    audit.accounts = Arc::new(BusyAccounts);
    let hooks = hooks_once();

    // Two consecutive ticks while PostAudit cannot acquire an account.
    let _ = run_with_audit(&deps, Some(&audit), Mode::Once, &hooks).unwrap();
    let _ = run_with_audit(&deps, Some(&audit), Mode::Once, &hooks).unwrap();

    let gate_events = db
        .events_for_task_by_kinds("t1", &[EventKind::GateResult], 10)
        .unwrap();
    assert_eq!(
        gate_events.len(),
        1,
        "repeated cached CLEAR checks waiting for PostAudit must not spam GateResult"
    );
}
