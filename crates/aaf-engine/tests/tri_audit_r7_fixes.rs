//! RED -> GREEN regression tests for Round 6/7 Tri-Audit findings:
//! - Grok R6 P1-1 + Claude R6 P2-1,P2-2: depth-0 string-aware `repair_downgraded_prior_concur`
//!   catches nested `issue_id`, duplicate sibling verdicts, multi-line prose, and ignores
//!   quoted `"issue_id"` inside reason strings
//! - Grok R6 P2-2: `evaluate_adjudication` rejects unrelated out-of-diff citations (e.g. Cargo.toml:1)
//! - Grok R6 P1-2 + Claude R6 P2-6: real-git `git -c core.quotePath=false ls-tree -z` fast path
//!   handles matching paths (0 checkouts), quoted spaced paths deleted in checkout, and untracked files
//! - Claude R6 P2-3: `proof_device_paused` allows read-only Plan Debate while pausing coding turns
//!   and sets `RunSummary.proof_device_paused = true`
//! - Grok R6 P2-3: `compute_lessons` records non-device reasons alongside `proof_env_block`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use aaf_domain::account::AccountProfile;
use aaf_domain::config::RepoConfig;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::gate::{
    GateMode, GateStatus, HeadLockReport, LockStatus, RECEIPT_SCHEMA_VERSION, Receipt,
    StoreComplianceReport,
};
use aaf_domain::pipeline::{
    IssueSeverity, PlanChecklistItem, PlanContract, PlanCritique, PlanCritiqueVerdict,
    PlanFileChange, RedGreenTestPlan, ReviewIssue,
};
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, Clock, EventSink, LimitHit, PortResult, TaskStore,
};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::cross_audit::dual_verdict::{
    AdjudicationResult, evaluate_adjudication, repair_downgraded_prior_concur,
};
use aaf_engine::db::Db;
use aaf_engine::factory::adapters::WebhookNotifier;
use aaf_engine::factory::{
    AccountPool, Deps, GateRunner, GitOps, Grant, Hooks, Integration, Mode, Settings, StageRouter,
    StageTarget, run_with_router,
};
use aaf_engine::git::{MergeOutcome, PrOutcome, TaskWorktree};
use aaf_engine::plan_debate::schema::canonical_plan_hash;
use aaf_engine::telemetry::compute_lessons;
use serde_json::json;
use tempfile::TempDir;

type RegateFn<'a> = &'a dyn Fn(&Path) -> Result<bool, String>;

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct ScriptedRunner {
    replies: Mutex<Vec<String>>,
    calls: Mutex<usize>,
}

impl ScriptedRunner {
    fn new(replies: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies),
            calls: Mutex::new(0),
        })
    }

    fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl AgentRunner for ScriptedRunner {
    fn run(&self, _req: &AgentRequest) -> PortResult<AgentOutcome> {
        *self.calls.lock().unwrap() += 1;
        let mut q = self.replies.lock().unwrap();
        let reply = if q.is_empty() {
            String::new()
        } else {
            q.remove(0)
        };
        Ok(AgentOutcome {
            exit_code: Some(0),
            timed_out: false,
            limit_hit: None,
            infra: None,
            tokens_in: 50,
            tokens_out: 25,
            final_text: reply,
            log_tail: String::new(),
        })
    }
}

struct StubPool;
impl AccountPool for StubPool {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        Ok(Some(Grant::new(None, None)))
    }
    fn report_limit(&self, _: &str, _: &LimitHit) -> PortResult<()> {
        Ok(())
    }
    fn provider_account_count(&self) -> PortResult<usize> {
        Ok(1)
    }
    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        Ok(Vec::new())
    }
}

struct CountingGit {
    base_sha: String,
    clean_root: PathBuf,
    integrate_calls: Mutex<usize>,
    cfg_hash: String,
}

impl CountingGit {
    fn integrates(&self) -> usize {
        *self.integrate_calls.lock().unwrap()
    }
}

impl Clock for CountingGit {
    fn now(&self) -> i64 {
        2_000
    }
}

impl GitOps for CountingGit {
    fn task_worktree(&self, id: &str) -> PortResult<TaskWorktree> {
        Ok(TaskWorktree {
            path: self.clean_root.clone(),
            branch: format!("aaf/{id}"),
        })
    }
    fn commit_all(&self, _: &TaskWorktree, _: &str) -> PortResult<()> {
        Ok(())
    }
    fn has_changes(&self, _: &TaskWorktree) -> PortResult<bool> {
        Ok(true)
    }
    fn diff(&self, _: &TaskWorktree) -> PortResult<String> {
        Ok(String::new())
    }
    fn integrate(&self, ids: &[String]) -> PortResult<Integration> {
        *self.integrate_calls.lock().unwrap() += 1;
        Ok(Integration {
            tree: TaskWorktree {
                path: self.clean_root.clone(),
                branch: "aaf/int".to_string(),
            },
            merged: ids.to_vec(),
            conflicted: Vec::new(),
        })
    }
    fn discard(&self, _: &Integration) -> PortResult<()> {
        Ok(())
    }
    fn rebase(&self, _: &TaskWorktree) -> PortResult<Vec<String>> {
        Ok(Vec::new())
    }
    fn base_sha(&self) -> PortResult<String> {
        Ok(self.base_sha.clone())
    }
    fn merge(&self, _: &TaskWorktree, _: RegateFn<'_>) -> PortResult<MergeOutcome> {
        Ok(MergeOutcome::Merged {
            new_base_sha: "land".to_string(),
        })
    }
    fn open_pr(
        &self,
        _: &TaskWorktree,
        _: &str,
        _: &Receipt,
        _: Option<&str>,
    ) -> PortResult<PrOutcome> {
        Ok(PrOutcome::Opened {
            url: "https://example.invalid/pr/1".to_string(),
        })
    }
    fn fetch_base(&self) -> PortResult<()> {
        Ok(())
    }
    fn is_merged(&self, _: &str) -> PortResult<bool> {
        Ok(false)
    }
    fn cleanup(&self, _: &str) -> PortResult<()> {
        Ok(())
    }
}

impl GateRunner for CountingGit {
    fn run(&self, tree: &Path) -> PortResult<Receipt> {
        Ok(Receipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            repo_root: tree.to_string_lossy().into_owned(),
            tree_fp: "fp".to_string(),
            head_sha: Some("head".to_string()),
            base_sha: Some(self.base_sha.clone()),
            mode: GateMode::Scoped,
            status: GateStatus::Clear,
            reasons: Vec::new(),
            config_hash: self.cfg_hash.clone(),
            commands: Vec::new(),
            static_findings: Vec::new(),
            suppressions: 0,
            head_lock: self.head_lock(tree)?,
            store_compliance: StoreComplianceReport::not_applicable(),
            strip_compiler_wrappers: false,
            created_at: 2_000,
        })
    }
    fn head_lock(&self, _: &Path) -> PortResult<HeadLockReport> {
        Ok(HeadLockReport {
            status: LockStatus::Clear,
            lock_fp: String::new(),
            locked_changes: Vec::new(),
            approval: None,
        })
    }
}

fn no_hook_target(exec: &str, runner: Arc<dyn AgentRunner>) -> StageTarget {
    let mut t = StageTarget::new(exec, "", "", "", runner, Arc::new(StubPool));
    t.hook_required = false;
    t
}

fn full_passing_checklist(ac_count: usize) -> Vec<PlanChecklistItem> {
    let mut items: Vec<PlanChecklistItem> = (1..=ac_count)
        .map(|i| PlanChecklistItem {
            id: format!("PLAN-AC-{i}"),
            pass: true,
            evidence: "verified".to_string(),
        })
        .collect();
    for id in [
        "PLAN-SCOPE",
        "PLAN-SEC",
        "PLAN-TEST",
        "PLAN-ROLLBACK",
        "PLAN-FEASIBILITY",
        "PLAN-COMPLETENESS",
    ] {
        items.push(PlanChecklistItem {
            id: id.to_string(),
            pass: true,
            evidence: "verified".to_string(),
        });
    }
    items
}

fn sample_plan(path: &str) -> PlanContract {
    PlanContract {
        summary: "Plan".to_string(),
        tier_assessment: "M".to_string(),
        tier_reasons: vec!["core".to_string()],
        files_to_change: vec![PlanFileChange {
            path: path.to_string(),
            responsibility: "impl".to_string(),
            risk: "low".to_string(),
            optional: false,
        }],
        invariants_and_edge_cases: vec!["safe".to_string()],
        red_green_tests: vec![RedGreenTestPlan {
            ac_ref: "AC-1".to_string(),
            test_path: "tests/lib.rs".to_string(),
            red_condition: "fails before".to_string(),
            green_condition: "passes after".to_string(),
            existing_unchanged: false,
        }],
        dispositions: Vec::new(),
        open_questions: Vec::new(),
    }
}

#[test]
fn adjudication_repair_guard_catches_nested_id_duplicate_siblings_and_multiline_prose() {
    let i1 = ReviewIssue {
        id: "P1-1".to_string(),
        severity: IssueSeverity::P1,
        category: "LOGIC".to_string(),
        location: "src/a.rs:1".to_string(),
        description: "bug 1".to_string(),
        proposed_fix: "fix 1".to_string(),
    };
    let i2 = ReviewIssue {
        id: "P1-2".to_string(),
        severity: IssueSeverity::P1,
        category: "LOGIC".to_string(),
        location: "src/b.rs:1".to_string(),
        description: "bug 2".to_string(),
        proposed_fix: "fix 2".to_string(),
    };
    let issues = vec![i1.clone(), i2.clone()];
    let drop_i1 = AdjudicationResult {
        surviving_issues: vec![i2.clone()],
        dropped_p1_issues: vec![(i1.clone(), "REBUT".to_string())],
        upheld_reasons: vec!["P1-2: CONCUR".to_string()],
    };

    // 1. Nested object repeating `issue_id` inside a CONCUR parent (Grok R6 P1-1).
    let nested_repeat = r#"{"verdicts":[{"issue_id":"P1-1","decision":"CONCUR","evidence":{"issue_id":"P1-1","file":"src/a.rs"},},{"issue_id":"P1-2","decision":"CONCUR"}]}"#;
    assert!(
        repair_downgraded_prior_concur(nested_repeat, &issues, &drop_i1),
        "nested evidence repeating issue_id must not mask parent CONCUR"
    );

    // 2. Two sibling objects for P1-1: short REBUT + longer CONCUR (Claude R6 P2-2).
    let dup_siblings = r#"{"verdicts":[{"issue_id":"P1-1","decision":"REBUT"},{"issue_id":"P1-1","decision":"CONCUR","reason":"actually broken on edge case",},{"issue_id":"P1-2","decision":"CONCUR"}]}"#;
    assert!(
        repair_downgraded_prior_concur(dup_siblings, &issues, &drop_i1),
        "duplicate sibling CONCUR must override shorter REBUT"
    );

    // 3. Multi-line prose with another surviving issue (Claude R6 P2-1).
    let multiline_prose = "P1-1:\ndecision: CONCUR\nP1-2:\ndecision: CONCUR\n";
    assert!(
        repair_downgraded_prior_concur(multiline_prose, &issues, &drop_i1),
        "multi-line prose CONCUR must fail closed even when another issue survives"
    );

    // 4. Reason string quoting `"issue_id": "P1-1"` inside P1-2's CONCUR while P1-1 is REBUT.
    let quoted_key_in_reason = r#"{"verdicts":[{"issue_id":"P1-1","decision":"REBUT","evidence":"src/a.rs:1"},{"issue_id":"P1-2","decision":"CONCUR","reason":"unlike \"issue_id\": \"P1-1\" this fails",}]}"#;
    assert!(
        !repair_downgraded_prior_concur(quoted_key_in_reason, &issues, &drop_i1),
        "quoted issue_id text inside another verdict reason must not reject faithful repair"
    );
}

#[test]
fn adjudication_rebut_rejects_unrelated_file_citation() {
    let repo = TempDir::new().unwrap();
    fs::create_dir_all(repo.path().join("src")).unwrap();
    fs::write(repo.path().join("src/auth.rs"), "pub fn check() {}\n").unwrap();
    fs::write(repo.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

    let diff = "diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,1 +1,1 @@\n-pub fn check() {}\n+pub fn check() { /* noop */ }\n";
    let issue = ReviewIssue {
        id: "P1-AUTH".to_string(),
        severity: IssueSeverity::P1,
        category: "SECURITY".to_string(),
        location: "src/auth.rs:1".to_string(),
        description: "auth check is a noop".to_string(),
        proposed_fix: "restore check".to_string(),
    };
    let raw = json!({
        "verdicts": [{
            "issue_id": "P1-AUTH",
            "decision": "REBUT",
            "evidence": "Cargo.toml:1",
            "reason": "unrelated manifest line"
        }]
    })
    .to_string();
    let res = evaluate_adjudication(&raw, &[issue], diff, repo.path());
    assert_eq!(
        res.surviving_issues.len(),
        1,
        "unrelated Cargo.toml:1 citation must not dismiss P1 in src/auth.rs: {res:?}"
    );
    assert!(res.dropped_p1_issues.is_empty());
}

#[test]
fn real_git_ls_tree_fast_path_handles_matching_quoted_deleted_and_untracked_paths() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo");
    let clean_dir = dir.path().join("clean");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::create_dir_all(repo_dir.join("docs")).unwrap();
    fs::write(repo_dir.join("src/lib.rs"), "pub fn run() {}\n").unwrap();
    fs::write(repo_dir.join("src/existing.rs"), "pub fn helper() {}\n").unwrap();
    fs::write(repo_dir.join("docs/my file.md"), "spec note\n").unwrap();

    git_ok(&repo_dir, &["init", "-b", "main"]);
    git_ok(&repo_dir, &["config", "user.email", "test@example.invalid"]);
    git_ok(&repo_dir, &["config", "user.name", "Test"]);
    git_ok(&repo_dir, &["add", "."]);
    git_ok(&repo_dir, &["commit", "-m", "init"]);
    let base_sha = git_ok(&repo_dir, &["rev-parse", "HEAD"]);

    // Prepare clean base snapshot directory for `CountingGit::integrate`.
    fs::create_dir_all(clean_dir.join("src")).unwrap();
    fs::create_dir_all(clean_dir.join("docs")).unwrap();
    fs::write(clean_dir.join("src/lib.rs"), "pub fn run() {}\n").unwrap();
    fs::write(clean_dir.join("src/existing.rs"), "pub fn helper() {}\n").unwrap();
    fs::write(clean_dir.join("docs/my file.md"), "spec note\n").unwrap();

    let run_case = |task_id: &str, cited_loc: &str| -> (usize, serde_json::Value) {
        let db = Db::open(&dir.path().join(format!("{task_id}.db"))).unwrap();
        let mut task = Task::new_root(
            task_id,
            repo_dir.to_str().unwrap(),
            "ls-tree check",
            ImmutableSpec {
                description: "desc".to_string(),
                acceptance: vec!["ok".to_string()],
            },
            Priority::P1,
            1_000,
        );
        task.state = TaskState::Ready;
        db.insert_task(&task).unwrap();
        let plan = sample_plan("src/lib.rs");
        let hash = canonical_plan_hash(&plan);
        let c1 = PlanCritique {
            checklist: full_passing_checklist(1),
            resolved_from_previous: Vec::new(),
            issues: vec![ReviewIssue {
                id: "I1".to_string(),
                severity: IssueSeverity::P1,
                category: "COMPLETENESS".to_string(),
                location: cited_loc.to_string(),
                description: "check file".to_string(),
                proposed_fix: "update".to_string(),
            }],
            verdict: PlanCritiqueVerdict::Converged,
            needs_human_question: None,
        };
        let c2 = PlanCritique {
            checklist: full_passing_checklist(1),
            resolved_from_previous: Vec::new(),
            issues: Vec::new(),
            verdict: PlanCritiqueVerdict::Converged,
            needs_human_question: None,
        };
        db.emit(
            &FactoryEvent::new(
                EventKind::PlanDebateTurn,
                json!({
                    "round": 1, "role": "author", "ok": true, "summary": plan.summary,
                    "plan_contract_hash": hash, "plan_contract": plan, "run_id": "r0"
                })
                .to_string(),
                1_010,
            )
            .for_task(task_id),
        )
        .unwrap();
        for (cid, crit) in [("antigravity", c1), ("grok", c2)] {
            db.emit(
                &FactoryEvent::new(
                    EventKind::PlanDebateTurn,
                    json!({
                        "round": 1, "role": "challenger_partial", "ok": true,
                        "challenger_id": cid, "plan_contract_hash": hash,
                        "run_id": format!("r-{cid}"), "critique": crit
                    })
                    .to_string(),
                    1_020,
                )
                .for_task(task_id),
            )
            .unwrap();
        }
        let mut repo_cfg = RepoConfig::default();
        repo_cfg.pipeline.plan_stage = true;
        repo_cfg.pipeline.plan_debate = true;
        repo_cfg.pipeline.max_plan_rounds = 1;
        repo_cfg.cross_audit.dual_review = false;
        repo_cfg.cross_audit.require_different_provider = true;
        let infra = Arc::new(CountingGit {
            base_sha: base_sha.clone(),
            clean_root: clean_dir.clone(),
            integrate_calls: Mutex::new(0),
            cfg_hash: aaf_engine::gate::config_hash(&repo_cfg),
        });
        let dummy = ScriptedRunner::new(vec![]);
        let router = StageRouter::new(no_hook_target("claude", dummy.clone()))
            .with_plan_author(no_hook_target("claude", dummy.clone()))
            .with_plan_challengers(vec![
                (
                    "antigravity".to_string(),
                    no_hook_target("antigravity", dummy.clone()),
                ),
                ("grok".to_string(), no_hook_target("grok", dummy.clone())),
            ]);
        let deps = Deps {
            store: Arc::new(db.clone()),
            git: Arc::clone(&infra) as Arc<dyn GitOps>,
            runner: dummy,
            gate: Arc::clone(&infra) as Arc<dyn GateRunner>,
            accounts: Arc::new(StubPool),
            clock: Arc::clone(&infra) as Arc<dyn Clock>,
            notifier: Arc::new(WebhookNotifier { url: String::new() }),
            settings: Settings {
                repo_root: repo_dir.to_string_lossy().into_owned(),
                repo: repo_cfg,
                max_parallel: 1,
                auto_merge: false,
                sandboxed: false,
                hook_required: false,
                agent_path: Default::default(),
                mobile: false,
                data_dir: dir.path().to_path_buf(),
                worktrees_dir: dir.path().join("wt"),
                home: dir.path().to_path_buf(),
                owner_github_allowlist: Vec::new(),
            },
        };
        let hooks = Hooks {
            idle: &|| false,
            reap: &|_| Ok(()),
        };
        let _ = run_with_router(&deps, None, Some(&router), Mode::Once, &hooks).unwrap();
        let turns = db
            .events_for_task_by_kinds(task_id, &[EventKind::PlanDebateTurn], 20)
            .unwrap();
        let join = turns
            .iter()
            .find_map(|ev| {
                let v: serde_json::Value = serde_json::from_str(&ev.payload_json).ok()?;
                (v["role"] == "challenger" && v["ok"] == true).then_some(v)
            })
            .expect("expected joined challenger event");
        (infra.integrates(), join)
    };

    // Case A: Path matches on base_sha and repo_root -> fast path uses 0 IntegrationGuards.
    let (int_a, join_a) = run_case("t-match", "src/existing.rs:1");
    assert_eq!(
        int_a, 0,
        "matching off-plan path must use ls-tree fast path"
    );
    assert_eq!(join_a["open_count"], json!(1));

    // Case B: Spaced path `docs/my file.md` deleted in live checkout but present on base_sha ->
    // `-c core.quotePath=false ls-tree -z` detects mismatch, takes IntegrationGuard, keeps P1!
    fs::remove_file(repo_dir.join("docs/my file.md")).unwrap();
    let (int_b, join_b) = run_case("t-quoted-del", "docs/my file.md:1");
    assert_eq!(
        int_b, 1,
        "deleted spaced path present on base_sha must trigger IntegrationGuard"
    );
    assert_eq!(join_b["open_count"], json!(1));

    // Case C: Untracked file in live checkout absent on base_sha -> takes IntegrationGuard and drops!
    fs::write(repo_dir.join("src/untracked_only.rs"), "pub fn x() {}\n").unwrap();
    let (int_c, join_c) = run_case("t-untracked", "src/untracked_only.rs:1");
    assert_eq!(
        int_c, 1,
        "untracked file absent from base_sha must trigger IntegrationGuard"
    );
    assert_eq!(join_c["open_count"], json!(0));
}

#[test]
fn proof_device_pause_allows_plan_debate_while_pausing_coding_and_sets_summary() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(repo_dir.join("src/lib.rs"), "pub fn run() {}\n").unwrap();

    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-paused-plan",
        repo_dir.to_str().unwrap(),
        "plan while emulator offline",
        ImmutableSpec {
            description: "desc".to_string(),
            acceptance: vec!["ok".to_string()],
        },
        Priority::P1,
        1_000,
    );
    task.state = TaskState::Ready;
    db.insert_task(&task).unwrap();
    aaf_engine::unblocker::ladder::pause_proof_device(&db, repo_dir.to_str().unwrap(), 1_900)
        .unwrap();

    let plan_json = serde_json::to_string(&sample_plan("src/lib.rs")).unwrap();
    let converged = json!({
        "checklist": serde_json::to_value(full_passing_checklist(1)).unwrap(),
        "resolved_from_previous": [],
        "issues": [],
        "verdict": "CONVERGED"
    })
    .to_string();
    let author = ScriptedRunner::new(vec![plan_json]);
    let challenger = ScriptedRunner::new(vec![converged]);
    let impl_runner = ScriptedRunner::new(vec!["should not run".to_string()]);

    let mut repo_cfg = RepoConfig::default();
    repo_cfg.proof.required = true;
    repo_cfg.pipeline.plan_stage = true;
    repo_cfg.pipeline.plan_debate = true;
    repo_cfg.cross_audit.require_different_provider = true;

    let router = StageRouter::new(no_hook_target("claude", impl_runner.clone()))
        .with_plan_author(no_hook_target("claude", author.clone()))
        .with_plan_challenger(no_hook_target("grok", challenger.clone()));
    let infra = Arc::new(CountingGit {
        base_sha: "base".to_string(),
        clean_root: repo_dir.clone(),
        integrate_calls: Mutex::new(0),
        cfg_hash: aaf_engine::gate::config_hash(&repo_cfg),
    });
    let deps = Deps {
        store: Arc::new(db.clone()),
        git: Arc::clone(&infra) as Arc<dyn GitOps>,
        runner: impl_runner.clone(),
        gate: Arc::clone(&infra) as Arc<dyn GateRunner>,
        accounts: Arc::new(StubPool),
        clock: Arc::clone(&infra) as Arc<dyn Clock>,
        notifier: Arc::new(WebhookNotifier { url: String::new() }),
        settings: Settings {
            repo_root: repo_dir.to_string_lossy().into_owned(),
            repo: repo_cfg,
            max_parallel: 1,
            auto_merge: false,
            sandboxed: false,
            hook_required: false,
            agent_path: Default::default(),
            mobile: true,
            data_dir: dir.path().to_path_buf(),
            worktrees_dir: dir.path().join("wt"),
            home: dir.path().to_path_buf(),
            owner_github_allowlist: Vec::new(),
        },
    };
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };
    let sum = run_with_router(&deps, None, Some(&router), Mode::Once, &hooks).unwrap();
    assert!(sum.proof_device_paused);
    assert_eq!(sum.waiting_for_account, 0);
    assert_eq!(author.call_count(), 1, "Plan Author must run during pause");
    assert_eq!(
        challenger.call_count(),
        1,
        "Plan Challenger must run during pause"
    );
    assert_eq!(
        impl_runner.call_count(),
        0,
        "Coding implementer must stay paused while proof device is offline"
    );
    let converged_events = db
        .events_for_task_by_kinds("t-paused-plan", &[EventKind::PlanConverged], 5)
        .unwrap();
    assert_eq!(converged_events.len(), 1);
}

#[test]
fn lessons_records_non_device_reasons_alongside_proof_env_block() {
    let ev = |ts: i64| {
        FactoryEvent::new(
            EventKind::GateResult,
            json!({
                "status": "blocked",
                "proof_env_block": "device_unavailable",
                "reasons": [
                    "lint failed (exit 1)",
                    "proof required: adb: no devices/emulators found"
                ]
            })
            .to_string(),
            ts,
        )
        .for_task("t1")
    };
    let lessons = compute_lessons(&[], &[ev(10), ev(20)]);
    assert!(
        lessons
            .iter()
            .any(|l| l.category == "gate" && l.key == "device_unavailable" && l.occurrences == 2),
        "device_unavailable must be counted once per gate (deduped): {lessons:?}"
    );
    assert!(
        lessons
            .iter()
            .any(|l| l.category == "gate" && l.key == "lint" && l.occurrences == 2),
        "co-occurring lint failure must still be recorded: {lessons:?}"
    );
}
