//! RED -> GREEN regression tests for Round 3 Tri-Audit findings:
//! - Gemini + Claude P1-1: all-cached parallel challengers finalize cleanly without
//!   illegal `Ready -> Ready` state transition
//! - Grok P1-1 + Gemini P2-3 + Claude P2-4: parallel challenger finalization validates
//!   locations against the clean integration tree when `repo_root` diverges
//! - Claude P2-2 + Grok P2-1: broad scope ancestor cannot authorize nested control-plane
//!   files; locked-path check covers mutable `red_green_tests`; `existing_unchanged` test
//!   paths do not suppress `SCOPE-HARD`
//! - Claude P2-3: multi-challenger panel does not shrink while another challenger's issues
//!   remain open
//! - Grok P2-6: `merge_critiques` never reintroduces dropped/invalid P0/P1 issues
//! - Gemini P2-2 + Grok P2-3: adjudication format-repair rejects `CONCUR` -> `REBUT` flip
//! - Claude P2-1: `by: "factory"` transitions with error text containing `" unblock "`
//!   never trigger human-unblock epoch reset or human-intervention telemetry
//! - Gemini P2-1: 100%-infra-blocked gate window marks `first_pass_gate` inactive without
//!   emitting a false `low_first_pass_gate` code bottleneck
//! - Claude Minor: `Db::audit_fails_since_reset` skips auto-replan and `reused_from`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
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
    AdjudicationResult, analyze_plan_conformance, deterministic_scope_violations,
    repair_downgraded_prior_concur,
};
use aaf_engine::db::{Db, is_ladder_reset_payload};
use aaf_engine::factory::adapters::WebhookNotifier;
use aaf_engine::factory::{
    AccountPool, Deps, GateRunner, GitOps, Grant, Hooks, Integration, Mode, Settings, StageRouter,
    StageTarget, run_with_router,
};
use aaf_engine::git::{MergeOutcome, PrOutcome, TaskWorktree};
use aaf_engine::plan_debate::schema::canonical_plan_hash;
use aaf_engine::plan_debate::state::{evaluate_critiques, is_human_unblock_event, merge_critiques};
use aaf_engine::telemetry::{
    CostBasis, DurationStats, FactoryReport, ReportWindow, TaskCounts, compute_autonomy_metrics,
    compute_factory_score,
};
use serde_json::json;
use tempfile::TempDir;

type RegateFn<'a> = &'a dyn Fn(&Path) -> Result<bool, String>;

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
            tokens_in: 100,
            tokens_out: 50,
            final_text: reply,
            log_tail: String::new(),
        })
    }

    fn reports_tokens(&self) -> bool {
        true
    }
}

struct StubPool;

impl AccountPool for StubPool {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        Ok(Some(Grant::new(None, None)))
    }
    fn report_limit(&self, _account_id: &str, _hit: &LimitHit) -> PortResult<()> {
        Ok(())
    }
    fn provider_account_count(&self) -> PortResult<usize> {
        Ok(1)
    }
    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        Ok(Vec::new())
    }
}

struct DivergentInfra {
    clean_root: PathBuf,
    diff: String,
    cfg_hash: String,
}

impl Clock for DivergentInfra {
    fn now(&self) -> i64 {
        2_000
    }
}

impl GitOps for DivergentInfra {
    fn task_worktree(&self, task_id: &str) -> PortResult<TaskWorktree> {
        Ok(TaskWorktree {
            branch: format!("aaf/{task_id}"),
            path: self.clean_root.clone(),
        })
    }
    fn has_changes(&self, _tree: &TaskWorktree) -> PortResult<bool> {
        Ok(true)
    }
    fn commit_all(&self, _tree: &TaskWorktree, _message: &str) -> PortResult<()> {
        Ok(())
    }
    fn rebase(&self, _tree: &TaskWorktree) -> PortResult<Vec<String>> {
        Ok(Vec::new())
    }
    fn integrate(&self, ids: &[String]) -> PortResult<Integration> {
        Ok(Integration {
            tree: TaskWorktree {
                branch: "aaf/int".to_string(),
                path: self.clean_root.clone(),
            },
            merged: ids.to_vec(),
            conflicted: Vec::new(),
        })
    }
    fn discard(&self, _integration: &Integration) -> PortResult<()> {
        Ok(())
    }
    fn base_sha(&self) -> PortResult<String> {
        Ok("base123".to_string())
    }
    fn merge(&self, _tree: &TaskWorktree, _regate: RegateFn<'_>) -> PortResult<MergeOutcome> {
        Ok(MergeOutcome::Merged {
            new_base_sha: "land123".to_string(),
        })
    }
    fn open_pr(
        &self,
        _tree: &TaskWorktree,
        _title: &str,
        _receipt: &Receipt,
        _body: Option<&str>,
    ) -> PortResult<PrOutcome> {
        Ok(PrOutcome::Opened {
            url: "https://example.invalid/pr/1".to_string(),
        })
    }
    fn fetch_base(&self) -> PortResult<()> {
        Ok(())
    }
    fn is_merged(&self, _branch: &str) -> PortResult<bool> {
        Ok(false)
    }
    fn cleanup(&self, _task_id: &str) -> PortResult<()> {
        Ok(())
    }
    fn diff(&self, _tree: &TaskWorktree) -> PortResult<String> {
        Ok(self.diff.clone())
    }
}

impl GateRunner for DivergentInfra {
    fn run(&self, tree: &Path) -> PortResult<Receipt> {
        Ok(Receipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            repo_root: tree.to_string_lossy().into_owned(),
            tree_fp: "fp-r3".to_string(),
            head_sha: Some("head123".to_string()),
            base_sha: Some("base123".to_string()),
            config_hash: self.cfg_hash.clone(),
            mode: GateMode::Scoped,
            status: GateStatus::Clear,
            commands: Vec::new(),
            static_findings: Vec::new(),
            suppressions: 0,
            head_lock: self.head_lock(tree)?,
            store_compliance: StoreComplianceReport::not_applicable(),
            strip_compiler_wrappers: false,
            created_at: 2_000,
            reasons: Vec::new(),
        })
    }
    fn head_lock(&self, _tree: &Path) -> PortResult<HeadLockReport> {
        Ok(HeadLockReport {
            status: LockStatus::Clear,
            lock_fp: String::new(),
            locked_changes: Vec::new(),
            approval: None,
        })
    }
}

fn no_hook_target(executor: &str, runner: Arc<dyn AgentRunner>) -> StageTarget {
    let mut t = StageTarget::new(executor, "", "", "", runner, Arc::new(StubPool));
    t.hook_required = false;
    t
}

fn full_passing_checklist(ac_count: usize) -> Vec<PlanChecklistItem> {
    let mut items = Vec::new();
    for i in 1..=ac_count {
        items.push(PlanChecklistItem {
            id: format!("PLAN-AC-{i}"),
            pass: true,
            evidence: format!("covered AC-{i}"),
        });
    }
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
        summary: "Tight plan".to_string(),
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
fn all_cached_parallel_challengers_finalize_without_ready_to_ready_error() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(repo_dir.join("src/lib.rs"), "pub fn run() {}\n").unwrap();

    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-all-cached",
        repo_dir.to_str().unwrap(),
        "resume after stop with all partials cached",
        ImmutableSpec {
            description: "Finalize cached partials without illegal Ready->Ready".to_string(),
            acceptance: vec!["works".to_string()],
        },
        Priority::P1,
        1_000,
    );
    task.state = TaskState::Ready;
    task.scope_paths = vec!["src/lib.rs".to_string()];
    db.insert_task(&task).unwrap();

    let plan = sample_plan("src/lib.rs");
    let hash = canonical_plan_hash(&plan);
    let critique = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: Vec::new(),
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };

    // Simulate Author R1 + BOTH parallel challengers persisting partials before SIGTERM/crash.
    db.emit(
        &FactoryEvent::new(
            EventKind::PlanDebateTurn,
            json!({
                "round": 1, "role": "author", "ok": true, "summary": plan.summary,
                "plan_contract_hash": hash, "plan_contract": plan, "run_id": "r-auth",
            })
            .to_string(),
            1_010,
        )
        .for_task(&task.id),
    )
    .unwrap();
    for cid in ["antigravity", "grok"] {
        db.emit(
            &FactoryEvent::new(
                EventKind::PlanDebateTurn,
                json!({
                    "round": 1, "role": "challenger_partial", "ok": true,
                    "challenger_id": cid, "plan_contract_hash": hash,
                    "run_id": format!("r-{cid}"), "critique": critique,
                })
                .to_string(),
                1_020,
            )
            .for_task(&task.id),
        )
        .unwrap();
    }

    let author_runner = ScriptedRunner::new(vec![]);
    let agy_runner = ScriptedRunner::new(vec![]);
    let grok_runner = ScriptedRunner::new(vec![]);
    let impl_runner = ScriptedRunner::new(vec!["done".to_string()]);

    let mut repo_cfg = RepoConfig::default();
    repo_cfg.pipeline.plan_stage = true;
    repo_cfg.pipeline.plan_debate = true;
    repo_cfg.pipeline.max_plan_rounds = 3;
    repo_cfg.cross_audit.dual_review = false;
    repo_cfg.cross_audit.require_different_provider = true;
    repo_cfg.cross_audit.audit_scope = aaf_domain::config::AuditScope::HeadLock;
    repo_cfg.run.auto_merge = true;

    let router = StageRouter::new(no_hook_target("claude", impl_runner.clone()))
        .with_plan_author(no_hook_target("claude", author_runner.clone()))
        .with_plan_challengers(vec![
            (
                "antigravity".to_string(),
                no_hook_target("antigravity", agy_runner.clone()),
            ),
            (
                "grok".to_string(),
                no_hook_target("grok", grok_runner.clone()),
            ),
        ]);
    let infra = Arc::new(DivergentInfra {
        clean_root: repo_dir.clone(),
        diff: "diff --git a/src/lib.rs b/src/lib.rs\n+pub fn ok() {}\n".to_string(),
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
            max_parallel: 2,
            auto_merge: true,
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

    let sum = run_with_router(&deps, None, Some(&router), Mode::Once, &hooks).unwrap();
    assert!(
        sum.blocked.is_empty(),
        "all-cached finalization must not block on Ready->Ready: errors={:?}",
        sum.errors
    );
    assert_eq!(sum.done, vec!["t-all-cached"]);
    assert_eq!(author_runner.call_count(), 0);
    assert_eq!(agy_runner.call_count(), 0);
    assert_eq!(grok_runner.call_count(), 0);
    assert_eq!(impl_runner.call_count(), 1);
}

#[test]
fn finalize_parallel_challengers_validates_against_clean_tree_not_divergent_repo_root() {
    let dir = TempDir::new().unwrap();
    let divergent_repo_root = dir.path().join("live_checkout");
    let clean_base_tree = dir.path().join("clean_base");
    fs::create_dir_all(divergent_repo_root.join("src")).unwrap();
    fs::write(divergent_repo_root.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    // `src/only_on_base.rs` exists on the clean base tree read by challengers,
    // NOT in `divergent_repo_root`.
    fs::create_dir_all(clean_base_tree.join("src")).unwrap();
    fs::write(clean_base_tree.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    fs::write(
        clean_base_tree.join("src/only_on_base.rs"),
        "pub fn caller() {}\n",
    )
    .unwrap();

    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-clean-tree",
        divergent_repo_root.to_str().unwrap(),
        "verify clean tree validation",
        ImmutableSpec {
            description: "Check location on clean base tree".to_string(),
            acceptance: vec!["works".to_string()],
        },
        Priority::P1,
        1_000,
    );
    task.state = TaskState::Ready;
    task.scope_paths = vec!["src/lib.rs".to_string()];
    db.insert_task(&task).unwrap();

    let plan = sample_plan("src/lib.rs");
    let hash = canonical_plan_hash(&plan);
    let critique_with_p1 = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![ReviewIssue {
            id: "I1".to_string(),
            severity: IssueSeverity::P1,
            category: "COMPLETENESS".to_string(),
            location: "src/only_on_base.rs:1".to_string(),
            description: "Unplanned caller on base_ref must be updated".to_string(),
            proposed_fix: "Add src/only_on_base.rs to files_to_change".to_string(),
        }],
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };
    let clean_critique = PlanCritique {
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
                "plan_contract_hash": hash, "plan_contract": plan, "run_id": "r-auth",
            })
            .to_string(),
            1_010,
        )
        .for_task(&task.id),
    )
    .unwrap();
    db.emit(
        &FactoryEvent::new(
            EventKind::PlanDebateTurn,
            json!({
                "round": 1, "role": "challenger_partial", "ok": true,
                "challenger_id": "antigravity", "plan_contract_hash": hash,
                "run_id": "r-agy", "critique": critique_with_p1,
            })
            .to_string(),
            1_020,
        )
        .for_task(&task.id),
    )
    .unwrap();
    db.emit(
        &FactoryEvent::new(
            EventKind::PlanDebateTurn,
            json!({
                "round": 1, "role": "challenger_partial", "ok": true,
                "challenger_id": "grok", "plan_contract_hash": hash,
                "run_id": "r-grok", "critique": clean_critique,
            })
            .to_string(),
            1_021,
        )
        .for_task(&task.id),
    )
    .unwrap();

    // Author R2 returns empty/stalls only after R1 fails to converge; we stop after R1 finalize
    // by inspecting `PlanConverged` events (must be 0!) and open_issues on R1 challenger event.
    let author_runner = ScriptedRunner::new(vec!["not json".to_string(), "still bad".to_string()]);
    let agy_runner = ScriptedRunner::new(vec![]);
    let grok_runner = ScriptedRunner::new(vec![]);
    let impl_runner = ScriptedRunner::new(vec![]);

    let mut repo_cfg = RepoConfig::default();
    repo_cfg.pipeline.plan_stage = true;
    repo_cfg.pipeline.plan_debate = true;
    repo_cfg.pipeline.max_plan_rounds = 3;
    repo_cfg.cross_audit.dual_review = false;
    repo_cfg.cross_audit.require_different_provider = true;

    let router = StageRouter::new(no_hook_target("claude", impl_runner.clone()))
        .with_plan_author(no_hook_target("claude", author_runner.clone()))
        .with_plan_challengers(vec![
            (
                "antigravity".to_string(),
                no_hook_target("antigravity", agy_runner),
            ),
            ("grok".to_string(), no_hook_target("grok", grok_runner)),
        ]);
    let infra = Arc::new(DivergentInfra {
        clean_root: clean_base_tree,
        diff: String::new(),
        cfg_hash: aaf_engine::gate::config_hash(&repo_cfg),
    });
    let deps = Deps {
        store: Arc::new(db.clone()),
        git: Arc::clone(&infra) as Arc<dyn GitOps>,
        runner: impl_runner,
        gate: Arc::clone(&infra) as Arc<dyn GateRunner>,
        accounts: Arc::new(StubPool),
        clock: Arc::clone(&infra) as Arc<dyn Clock>,
        notifier: Arc::new(WebhookNotifier { url: String::new() }),
        settings: Settings {
            repo_root: divergent_repo_root.to_string_lossy().into_owned(),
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
    let converged = db
        .events_for_task_by_kinds(&task.id, &[EventKind::PlanConverged], 10)
        .unwrap();
    assert!(
        converged.is_empty(),
        "P1 on clean base tree must NOT be dropped and falsely converged"
    );
    let turns = db
        .events_for_task_by_kinds(&task.id, &[EventKind::PlanDebateTurn], 20)
        .unwrap();
    let r1_join = turns
        .iter()
        .find_map(|ev| {
            let v: serde_json::Value = serde_json::from_str(&ev.payload_json).ok()?;
            (v["role"] == "challenger" && v["ok"] == true).then_some(v)
        })
        .expect("expected finalized R1 challenger event");
    assert_eq!(r1_join["converged"], json!(false));
    assert_eq!(r1_join["open_count"], json!(1));
}

#[test]
fn broad_scope_dir_blocks_nested_control_plane_and_test_paths_are_checked() {
    let dir = TempDir::new().unwrap();
    let cfg = RepoConfig::default();

    // Broad ancestor `crates/foo` must NOT authorize nested `crates/foo/.claude/settings.json`
    // or `crates/foo/CLAUDE.md`.
    let mut task = Task::new_root(
        "t-scope-tight",
        dir.path().to_str().unwrap(),
        "tight scope check",
        ImmutableSpec {
            description: "Edit crate code".to_string(),
            acceptance: vec!["works".to_string()],
        },
        Priority::P2,
        1_000,
    );
    task.scope_paths = vec!["crates/foo".to_string()];

    let mut plan = sample_plan("crates/foo/.claude/settings.json");
    plan.red_green_tests[0].test_path = ".github/workflows/ci.yml".to_string();
    let critique = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: Vec::new(),
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };
    let eval = evaluate_critiques(
        &task,
        dir.path(),
        &cfg,
        1,
        &plan,
        &[("a", &critique)],
        &[],
        &[],
    );
    assert!(!eval.converged);
    assert!(
        eval.failed_checks
            .iter()
            .any(|c| c.contains("crates/foo/.claude/settings.json")),
        "broad scope ancestor must not authorize nested .claude file: {:?}",
        eval.failed_checks
    );
    assert!(
        eval.failed_checks
            .iter()
            .any(|c| c.contains("red_green_tests") && c.contains(".github/workflows/ci.yml")),
        "locked control-plane path in mutable red_green_tests must be rejected: {:?}",
        eval.failed_checks
    );

    // `existing_unchanged: true` test path edited in diff must NOT be treated as planned.
    let mut unchanged_plan = sample_plan("crates/foo/src/lib.rs");
    unchanged_plan.red_green_tests[0].test_path = ".github/workflows/ci.yml".to_string();
    unchanged_plan.red_green_tests[0].existing_unchanged = true;
    let diff = "diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n\
                --- a/.github/workflows/ci.yml\n\
                +++ b/.github/workflows/ci.yml\n\
                @@ -1,1 +1,2 @@\n\
                 name: ci\n\
                +# sneaky\n";
    let conf = analyze_plan_conformance(
        diff,
        &unchanged_plan,
        &task.scope_paths,
        &cfg.gate.head_lock_globs,
    );
    let hard = deterministic_scope_violations(&conf);
    assert!(
        !hard.is_empty(),
        "editing an existing_unchanged test path must trigger SCOPE-HARD: {conf:?}"
    );
}

#[test]
fn multi_challenger_panel_stays_full_while_open_issues_exist_and_merge_drops_invalid_p1() {
    let mut cfg = RepoConfig::default();
    cfg.cross_audit.require_different_provider = true;
    let mut task = Task::new_root(
        "t-panel",
        "/tmp",
        "small title",
        ImmutableSpec {
            description: "short".to_string(),
            acceptance: vec!["one".to_string()],
        },
        Priority::P2,
        1_000,
    );
    task.scope_paths = vec!["src/lib.rs".to_string()];

    let mut small_plan = sample_plan("src/lib.rs");
    small_plan.tier_assessment = "S".to_string();
    let dummy = ScriptedRunner::new(vec![]);
    let router = StageRouter::new(no_hook_target("claude", dummy.clone()))
        .with_plan_author(no_hook_target("claude", dummy.clone()))
        .with_plan_challengers(vec![
            (
                "antigravity".to_string(),
                no_hook_target("antigravity", dummy.clone()),
            ),
            ("grok".to_string(), no_hook_target("grok", dummy)),
        ]);

    let r1 = router
        .resolve_plan_challengers_with_open(&task, Some(&small_plan), &cfg, false)
        .unwrap();
    assert_eq!(r1.len(), 1, "Round 1 Tier S uses 1 challenger");

    let r2 = router
        .resolve_plan_challengers_with_open(&task, Some(&small_plan), &cfg, true)
        .unwrap();
    assert_eq!(
        r2.len(),
        2,
        "when open issues from another challenger exist, panel must not shrink to 1"
    );

    // merge_critiques with empty dedup_issues must keep P2 advisory notes, never dropped P1s.
    let c1 = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![
            ReviewIssue {
                id: "BAD-P1".to_string(),
                severity: IssueSeverity::P1,
                category: "LOGIC".to_string(),
                location: "src/nonexistent.rs:9".to_string(),
                description: "invalid path p1".to_string(),
                proposed_fix: "fix".to_string(),
            },
            ReviewIssue {
                id: "ADV-P2".to_string(),
                severity: IssueSeverity::P2,
                category: "STYLE".to_string(),
                location: "src/lib.rs:1".to_string(),
                description: "minor nit".to_string(),
                proposed_fix: "tidy".to_string(),
            },
        ],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let c2 = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: Vec::new(),
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };
    let merged = merge_critiques(&[("antigravity", &c1), ("grok", &c2)], &[]);
    assert_eq!(merged.issues.len(), 1);
    assert_eq!(merged.issues[0].severity, IssueSeverity::P2);
    assert_eq!(merged.issues[0].id, "ADV-P2");
}

#[test]
fn adjudication_repair_blocks_concur_to_rebut_downgrade() {
    let issue = ReviewIssue {
        id: "P1-1".to_string(),
        severity: IssueSeverity::P1,
        category: "LOGIC".to_string(),
        location: "src/lib.rs:5".to_string(),
        description: "missing check".to_string(),
        proposed_fix: "add check".to_string(),
    };
    let repaired_dropped = AdjudicationResult {
        surviving_issues: Vec::new(),
        dropped_p1_issues: vec![(
            issue.clone(),
            "REBUT (src/lib.rs:5): actually fine".to_string(),
        )],
        upheld_reasons: Vec::new(),
    };
    let malformed_concur = r#"{"verdicts": [{"issue_id": "P1-1", "decision": "CONCUR", "reason": "real bug",}], trailing}"#;
    assert!(
        repair_downgraded_prior_concur(
            malformed_concur,
            std::slice::from_ref(&issue),
            &repaired_dropped
        ),
        "flipping prior CONCUR to REBUT during format repair must be rejected"
    );
    let malformed_rebut = r#"{"verdicts": [{"issue_id": "P1-1", "decision": "REBUT", "evidence": "src/lib.rs:5",}], trailing}"#;
    assert!(
        !repair_downgraded_prior_concur(malformed_rebut, &[issue], &repaired_dropped),
        "fixing JSON syntax on a genuine prior REBUT must be allowed"
    );
}

#[test]
fn factory_transitions_with_unblock_text_never_reset_epoch_and_all_infra_score_is_inactive() {
    let factory_ev = FactoryEvent::new(
        EventKind::TaskStateChanged,
        json!({
            "to": "ready",
            "by": "factory",
            "why": "agent CLI failed (hint: run aaf board unblock t-1); not counted"
        })
        .to_string(),
        1_000,
    )
    .for_task("t-1");
    assert!(!is_human_unblock_event(&factory_ev));
    assert!(!is_ladder_reset_payload(&factory_ev.payload_json));
    let metrics = compute_autonomy_metrics(&HashSet::from(["t-1".to_string()]), &[factory_ev]);
    assert_eq!(metrics.done_without_human, 1);

    // All-infra-blocked gate window: first_pass_gate must be inactive, no false low_first_pass_gate.
    let autonomy = aaf_engine::telemetry::AutonomyMetrics {
        done_tasks: 2,
        done_without_human: 2,
        autonomy_rate_pct: Some(100.0),
        gate_tasks_evaluated: 5,
        gate_first_pass_clear: 0,
        gate_first_pass_rate_pct: Some(0.0),
        gate_infra_blocked: 5,
        gate_code_tasks_evaluated: 0,
        gate_code_first_pass_clear: 0,
        gate_code_first_pass_rate_pct: None,
        ..Default::default()
    };
    let report = FactoryReport {
        window: ReportWindow {
            since: None,
            now: 2_000,
        },
        counts: TaskCounts {
            done: 2,
            ..TaskCounts::default()
        },
        tasks_done: 2,
        total_tokens_in: 0,
        total_tokens_out: 0,
        estimated_cost_usd: Some(0.0),
        cost_basis: CostBasis::default(),
        lead_time: DurationStats::default(),
        stages: Vec::new(),
        executors: Vec::new(),
        top_blocked: Vec::new(),
        autonomy,
    };
    let score = compute_factory_score(&report);
    let gate_pillar = score
        .pillars
        .iter()
        .find(|p| p.key == "first_pass_gate")
        .unwrap();
    assert!(!gate_pillar.active);
    assert!(gate_pillar.detail.contains("0 code gates evaluated"));
    assert!(
        score
            .bottlenecks
            .iter()
            .any(|b| b.key == "proof_device_offline")
    );
    assert!(
        !score
            .bottlenecks
            .iter()
            .any(|b| b.key == "low_first_pass_gate"),
        "100% infra-blocked window must not emit misleading low_first_pass_gate: {:?}",
        score.bottlenecks
    );
}

#[test]
fn db_audit_fails_since_reset_skips_auto_replan_and_reused_from() {
    let dir = TempDir::new().unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let task = Task::new_root(
        "t-db-audit",
        "/tmp",
        "check db query alignment",
        ImmutableSpec {
            description: "desc".to_string(),
            acceptance: vec!["ac".to_string()],
        },
        Priority::P2,
        1_000,
    );
    db.insert_task(&task).unwrap();
    db.emit(
        &FactoryEvent::new(
            EventKind::CrossAudit,
            json!({"verdict": "fail: AC-1 (src/a.rs:1)"}).to_string(),
            1_010,
        )
        .for_task(&task.id),
    )
    .unwrap();
    db.emit(
        &FactoryEvent::new(
            EventKind::CrossAudit,
            json!({"verdict": "fail: AC-1 (src/a.rs:1)", "reused_from": 1}).to_string(),
            1_015,
        )
        .for_task(&task.id),
    )
    .unwrap();
    db.emit(
        &FactoryEvent::new(
            EventKind::ReworkRequested,
            json!({"why": "repeated_plan_or_scope_audit_defect"}).to_string(),
            1_020,
        )
        .for_task(&task.id),
    )
    .unwrap();
    db.emit(
        &FactoryEvent::new(
            EventKind::CrossAudit,
            json!({"verdict": "fail: AC-1 (src/a.rs:1)"}).to_string(),
            1_030,
        )
        .for_task(&task.id),
    )
    .unwrap();
    assert_eq!(db.audit_fails_since_reset(&task.id).unwrap(), 2);
}
