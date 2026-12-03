//! RED -> GREEN regression tests for Round 2 Tri-Audit findings:
//! - Claude P1-1: single-auditor empty-reply retry rebuilds full prompt (not blank)
//! - Claude P1-2 / P2-4: `is_locked_control_plane_path` allows runner configs,
//!   supports directory-prefix `scope_paths`, and conformance keeps explicit scope
//! - Claude P1-4 / Gemini P2-3 / Grok P2-2: parallel challenger partial critiques
//!   persist and are reused across sibling failures without re-running healthy sibling
//! - Grok P2-3 / Claude P2-5: Tier-S lightweight debate requires deterministic AC/scope bounds
//! - Gemini P1-3 / Claude P2-7,8,9 / Grok P2-1: first non-infra code gate, auto-replan
//!   autonomy exclusion, score pillar & `proof_device_offline` hint, lessons `blocked` fix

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
    PlanChecklistItem, PlanContract, PlanCritique, PlanCritiqueVerdict, PlanFileChange,
    RedGreenTestPlan,
};
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, Clock, EventSink, LimitHit, PortResult, TaskStore,
};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::cross_audit::dual_verdict::analyze_plan_conformance;
use aaf_engine::db::Db;
use aaf_engine::factory::adapters::WebhookNotifier;
use aaf_engine::factory::stage_router::is_tier_s_lightweight_plan;
use aaf_engine::factory::{
    AccountPool, AuditBackend, Deps, GateRunner, GitOps, Grant, Hooks, Integration, Mode, Settings,
    StageRouter, StageTarget, run_with_audit, run_with_router,
};
use aaf_engine::gate::head_lock::is_locked_control_plane_path;
use aaf_engine::git::{MergeOutcome, PrOutcome, TaskWorktree};
use aaf_engine::plan_debate::state::evaluate_critiques;
use aaf_engine::telemetry::{
    CostBasis, DurationStats, FactoryReport, ReportWindow, TaskCounts, compute_autonomy_metrics,
    compute_factory_score, compute_lessons,
};
use serde_json::json;
use tempfile::TempDir;

type RegateFn<'a> = &'a dyn Fn(&Path) -> Result<bool, String>;

struct ScriptedRunner {
    replies: Mutex<Vec<String>>,
    prompts: Mutex<Vec<String>>,
}

impl ScriptedRunner {
    fn new(replies: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies),
            prompts: Mutex::new(Vec::new()),
        })
    }

    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }

    fn call_count(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }
}

impl AgentRunner for ScriptedRunner {
    fn run(&self, req: &AgentRequest) -> PortResult<AgentOutcome> {
        self.prompts.lock().unwrap().push(req.prompt.clone());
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
            log_tail: String::new(),
            final_text: reply,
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
    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        Ok(Vec::new())
    }
    fn provider_account_count(&self) -> PortResult<usize> {
        Ok(1)
    }
}

struct StubInfra {
    root: PathBuf,
    diff: String,
    cfg_hash: String,
}

impl Clock for StubInfra {
    fn now(&self) -> i64 {
        2_000
    }
}

impl GitOps for StubInfra {
    fn task_worktree(&self, id: &str) -> PortResult<TaskWorktree> {
        Ok(TaskWorktree {
            path: self.root.clone(),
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
        Ok(self.diff.clone())
    }
    fn integrate(&self, ids: &[String]) -> PortResult<Integration> {
        Ok(Integration {
            tree: TaskWorktree {
                path: self.root.clone(),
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
        Ok("base123".to_string())
    }
    fn merge(&self, _: &TaskWorktree, _: RegateFn<'_>) -> PortResult<MergeOutcome> {
        Ok(MergeOutcome::Merged {
            new_base_sha: "land123".to_string(),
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
            url: "https://example.test/pr/1".to_string(),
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

impl GateRunner for StubInfra {
    fn run(&self, tree: &Path) -> PortResult<Receipt> {
        Ok(Receipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            repo_root: tree.to_string_lossy().into_owned(),
            tree_fp: "git-tree:fp123".to_string(),
            head_sha: Some("head123".to_string()),
            base_sha: Some("base123".to_string()),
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
            evidence: "verified on disk".to_string(),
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
            evidence: "verified on disk".to_string(),
        });
    }
    items
}

#[test]
fn single_auditor_empty_reply_retry_sends_full_prompt_not_blank() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();

    let mut task = Task::new_root(
        "t-empty-retry",
        repo_dir.to_str().unwrap(),
        "Audit empty reply retry",
        ImmutableSpec {
            description: "Check empty reply rebuilds prompt".to_string(),
            acceptance: vec!["parser returns Ok".to_string()],
        },
        Priority::P1,
        1_000,
    );
    task.state = TaskState::Gating;
    db.insert_task(&task).unwrap();

    let mut repo_cfg = RepoConfig::default();
    repo_cfg.cross_audit.audit_scope = aaf_domain::config::AuditScope::Always;
    repo_cfg.cross_audit.dual_review = false;
    repo_cfg.cross_audit.score_gate = false;
    repo_cfg.run.auto_merge = true;

    let checklist = aaf_engine::cross_audit::build_checklist(&task.spec, false);
    let answers: Vec<_> = checklist
        .iter()
        .map(|it| json!({"id": it.id, "answer": "no", "evidence": ""}))
        .collect();
    let pass_json = json!({ "answers": answers }).to_string();
    // 1st call returns empty text; 2nd call returns valid PASS JSON.
    let audit_runner = ScriptedRunner::new(vec![String::new(), pass_json]);
    let impl_runner = ScriptedRunner::new(Vec::new());

    let diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-fn a() {}\n+fn a() -> i32 { 1 }\n".to_string();
    let infra = Arc::new(StubInfra {
        root: repo_dir.clone(),
        diff,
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
            repo_root: repo_dir.to_string_lossy().into_owned(),
            repo: repo_cfg,
            max_parallel: 1,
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
    let audit = AuditBackend {
        provider: "antigravity".to_string(),
        runner: audit_runner.clone(),
        accounts: Arc::new(StubPool),
        hook_required: false,
    };
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };

    let sum = run_with_audit(&deps, Some(&audit), Mode::Once, &hooks).unwrap();
    assert_eq!(sum.done, vec!["t-empty-retry"]);
    let prompts = audit_runner.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(
        !prompts[1].trim().is_empty()
            && prompts[1].contains("Your previous reply was empty")
            && prompts[1].contains("src/lib.rs"),
        "empty-reply retry must send full audit prompt, got: {:?}",
        prompts[1]
    );
}

#[test]
fn control_plane_lock_allows_runner_configs_and_scope_dir_prefix() {
    // Normal project build/runner configs are NOT forbidden control-plane paths.
    for allowed in [
        "Makefile",
        "pyproject.toml",
        "gradle.properties",
        "gradle/libs.versions.toml",
        "settings.gradle.kts",
    ] {
        assert!(
            !is_locked_control_plane_path(allowed, &[]),
            "normal runner config {allowed} must not be blocked as control-plane"
        );
    }
    // Agent & CI control-plane files ARE locked.
    for locked in [
        ".claude/settings.json",
        "CLAUDE.md",
        ".agents/memory.md",
        ".autofactory/config.toml",
        ".github/workflows/ci.yml",
    ] {
        assert!(
            is_locked_control_plane_path(locked, &[]),
            "{locked} must be classified as locked control-plane"
        );
    }

    // Directory-prefix scope_paths authorizes matching locked path in BOTH
    // plan structure check and conformance missing_planned.
    let dir = TempDir::new().unwrap();
    let cfg = RepoConfig::default();
    let mut task = Task::new_root(
        "t-ci",
        dir.path().to_str().unwrap(),
        "update ci workflow",
        ImmutableSpec {
            description: "Update CI".to_string(),
            acceptance: vec!["CI workflow updated".to_string()],
        },
        Priority::P1,
        1_000,
    );
    task.scope_paths = vec![".github/workflows".to_string()];
    let plan = PlanContract {
        summary: "Update CI workflow".to_string(),
        tier_assessment: "M".to_string(),
        tier_reasons: vec!["ci".to_string()],
        files_to_change: vec![PlanFileChange {
            path: ".github/workflows/ci.yml".to_string(),
            responsibility: "update workflow".to_string(),
            risk: "medium".to_string(),
            optional: false,
        }],
        invariants_and_edge_cases: vec!["keep jobs passing".to_string()],
        red_green_tests: vec![RedGreenTestPlan {
            ac_ref: "AC-1".to_string(),
            test_path: "tests/ci_test.rs".to_string(),
            red_condition: "fails before".to_string(),
            green_condition: "passes after".to_string(),
            existing_unchanged: false,
        }],
        dispositions: Vec::new(),
        open_questions: Vec::new(),
    };
    let ok_critique = PlanCritique {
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
        &[("antigravity", &ok_critique)],
        &[],
        &[],
    );
    assert!(
        eval.converged,
        "dir-prefix scope_paths should allow .github/workflows/ci.yml, failed={:?}",
        eval.failed_checks
    );
    let conf = analyze_plan_conformance("", &plan, &task.scope_paths, &cfg.gate.head_lock_globs);
    assert!(
        conf.missing_planned
            .contains(&".github/workflows/ci.yml".to_string()),
        "explicitly scoped locked path must stay in missing_planned: {:?}",
        conf.missing_planned
    );
}

#[test]
fn parallel_challenger_partial_critique_persists_and_reuses_across_sibling_failure() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(repo_dir.join("src/lib.rs"), "pub fn run() {}\n").unwrap();

    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        "t-reuse",
        repo_dir.to_str().unwrap(),
        "reuse partial critique",
        ImmutableSpec {
            description: "Test partial persistence".to_string(),
            acceptance: vec!["works".to_string()],
        },
        Priority::P1,
        1_000,
    );
    task.state = TaskState::Ready;
    task.scope_paths = vec!["src/lib.rs".to_string()];
    db.insert_task(&task).unwrap();

    let plan_r1 = json!({
        "summary": "Solid plan",
        "tier_assessment": "M",
        "tier_reasons": ["core"],
        "files_to_change": [{"path": "src/lib.rs", "responsibility": "impl", "risk": "low"}],
        "invariants_and_edge_cases": ["safe"],
        "red_green_tests": [{
            "ac_ref": "AC-1",
            "test_path": "tests/lib.rs",
            "red_condition": "fails before",
            "green_condition": "passes after"
        }],
        "dispositions": [],
        "open_questions": []
    })
    .to_string();
    let converged_json = json!({
        "checklist": serde_json::to_value(full_passing_checklist(1)).unwrap(),
        "resolved_from_previous": [],
        "issues": [],
        "verdict": "CONVERGED"
    })
    .to_string();

    // Antigravity succeeds once; Grok fails initial + 1 repair on attempt 1, then succeeds on retry.
    let author_runner = ScriptedRunner::new(vec![plan_r1]);
    let agy_runner = ScriptedRunner::new(vec![converged_json.clone()]);
    let grok_runner = ScriptedRunner::new(vec![
        "not json".to_string(),
        "still not json".to_string(),
        converged_json,
    ]);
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
    let infra = Arc::new(StubInfra {
        root: repo_dir.clone(),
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
    assert_eq!(sum.done, vec!["t-reuse"]);
    assert_eq!(author_runner.call_count(), 1);
    assert_eq!(
        agy_runner.call_count(),
        1,
        "healthy antigravity challenger must NOT be re-run after grok TurnFailed"
    );
    assert_eq!(grok_runner.call_count(), 3);
    assert_eq!(impl_runner.call_count(), 1);

    let events = db
        .events_for_task_by_kinds("t-reuse", &[EventKind::PlanDebateTurn], 50)
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.payload_json.contains("\"role\":\"challenger_partial\"")),
        "expected persisted challenger_partial event"
    );
}

#[test]
fn tier_s_lightweight_requires_deterministic_bounds_not_author_label_alone() {
    let cfg = RepoConfig::default();
    let mut task = Task::new_root(
        "t-many-ac",
        "/tmp/r",
        "many ACs",
        ImmutableSpec {
            description: "Multi AC".to_string(),
            acceptance: vec!["AC1".into(), "AC2".into(), "AC3".into()],
        },
        Priority::P2,
        1_000,
    );
    task.scope_paths = vec!["src/a.rs".into()];
    let self_labeled_s = PlanContract {
        summary: "claims S".to_string(),
        tier_assessment: "S".to_string(),
        tier_reasons: vec!["small".to_string()],
        files_to_change: vec![PlanFileChange {
            path: "src/a.rs".to_string(),
            responsibility: "edit".to_string(),
            risk: "low".to_string(),
            optional: false,
        }],
        invariants_and_edge_cases: vec![],
        red_green_tests: vec![],
        dispositions: vec![],
        open_questions: vec![],
    };
    assert!(
        !is_tier_s_lightweight_plan(&task, Some(&self_labeled_s), &cfg),
        "3+ ACs must NOT drop second challenger even if Author self-labels tier_assessment = S"
    );
}

#[test]
fn telemetry_first_code_gate_auto_replan_score_and_lessons_blocked_fix() {
    let done: HashSet<String> = ["t1".to_string()].into_iter().collect();
    let events = vec![
        // 1st gate blocked by offline emulator, 2nd gate passes code check cleanly.
        FactoryEvent {
            id: Some(1),
            task_id: Some("t1".into()),
            run_id: None,
            kind: EventKind::GateResult,
            payload_json: json!({
                "status": "blocked",
                "proof_env_block": "device_unavailable",
                "commands_passed": 1,
                "commands_total": 1,
                "reasons": ["no connected android emulator"]
            })
            .to_string(),
            created_at: 100,
        },
        FactoryEvent {
            id: Some(2),
            task_id: Some("t1".into()),
            run_id: None,
            kind: EventKind::GateResult,
            payload_json: json!({
                "status": "clear",
                "commands_passed": 1,
                "commands_total": 1
            })
            .to_string(),
            created_at: 200,
        },
        // Factory auto-replan must NOT count as human intervention.
        FactoryEvent {
            id: Some(3),
            task_id: Some("t1".into()),
            run_id: None,
            kind: EventKind::ReworkRequested,
            payload_json: json!({
                "why": "repeated_plan_or_scope_audit_defect",
                "findings": ["PLAN-SCOPE"]
            })
            .to_string(),
            created_at: 250,
        },
        // "policy blocked proof" contains substring "locked" but is NOT head_lock.
        FactoryEvent {
            id: Some(4),
            task_id: Some("t2".into()),
            run_id: None,
            kind: EventKind::GateResult,
            payload_json: json!({
                "status": "blocked",
                "reasons": ["proof policy blocked screenshot capture"]
            })
            .to_string(),
            created_at: 300,
        },
    ];

    let metrics = compute_autonomy_metrics(&done, &events);
    assert_eq!(metrics.done_tasks, 1);
    assert_eq!(metrics.done_without_human, 1);
    assert_eq!(metrics.gate_infra_blocked, 1);
    assert_eq!(metrics.gate_code_tasks_evaluated, 2);
    assert_eq!(metrics.gate_code_first_pass_clear, 1);
    assert_eq!(metrics.gate_code_first_pass_rate_pct, Some(50.0));

    let report = FactoryReport {
        window: ReportWindow {
            since: None,
            now: 1_000,
        },
        counts: TaskCounts {
            done: 1,
            ..TaskCounts::default()
        },
        tasks_done: 1,
        lead_time: DurationStats::default(),
        stages: Vec::new(),
        executors: Vec::new(),
        total_tokens_in: 0,
        total_tokens_out: 0,
        estimated_cost_usd: None,
        cost_basis: CostBasis::None,
        top_blocked: Vec::new(),
        autonomy: metrics,
    };
    let score = compute_factory_score(&report);
    let gate_pillar = score
        .pillars
        .iter()
        .find(|p| p.key == "first_pass_gate")
        .unwrap();
    assert!(
        gate_pillar.detail.contains("code clear on first pass")
            && gate_pillar.detail.contains("1 infra-blocked"),
        "pillar detail must reflect code rate + infra split: {}",
        gate_pillar.detail
    );
    assert!(
        score
            .bottlenecks
            .iter()
            .any(|b| b.key == "proof_device_offline"),
        "expected dedicated proof_device_offline bottleneck: {:?}",
        score.bottlenecks
    );

    let mut lesson_events = events.clone();
    lesson_events.push(events[0].clone());
    lesson_events.push(events[3].clone());
    let lessons = compute_lessons(&[], &lesson_events);
    assert!(
        !lessons.iter().any(|l| l.key == "head_lock"),
        "substring 'blocked' must NOT classify as head_lock: {:?}",
        lessons
    );
    assert!(
        lessons.iter().any(|l| l.key == "device_unavailable"),
        "expected device_unavailable lesson: {:?}",
        lessons
    );
}
