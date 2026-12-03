//! RED -> GREEN regression tests for Tiered Tri-Party Plan Debate (Cách B):
//! - `[[pipeline.plan_challengers]]` Tier-1/Tier-2/Tier-3 merge & backward compat
//! - Tiered challenger selection (Tier S = 1 challenger; Tier M/L & P0/P1 = all parallel)
//! - Multi-challenger P0/P1 deduplication, ID collision safety, unanimous convergence
//! - Head-lock / agent-config rejection in `files_to_change` (including `optional = true`)
//! - End-to-end parallel scheduler coordination (Round 1 split -> Round 2 unanimous converge)

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aaf_domain::account::AccountProfile;
use aaf_domain::config::RepoConfig;
use aaf_domain::event::EventKind;
use aaf_domain::gate::{
    GateMode, GateStatus, HeadLockReport, LockStatus, RECEIPT_SCHEMA_VERSION, Receipt,
    StoreComplianceReport,
};
use aaf_domain::pipeline::{
    IssueSeverity, PlanChecklistItem, PlanContract, PlanCritique, PlanCritiqueVerdict,
    PlanFileChange, RedGreenTestPlan, ResolvedIssue, ResolvedStatus, ReviewIssue,
};
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, Clock, EventSink, LimitHit, PortResult, TaskStore,
};
use aaf_domain::prompt_fence::PromptContext;
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::config::{self, ConfigInputs, ConfigOverlay};
use aaf_engine::db::Db;
use aaf_engine::factory::adapters::WebhookNotifier;
use aaf_engine::factory::stage_router::{
    classify_tier_for_repo, is_tier_s_lightweight_plan, is_tier_s_lightweight_plan_for_repo,
};
use aaf_engine::factory::{
    AccountPool, Deps, GateRunner, GitOps, Grant, Hooks, Integration, Mode, Settings, StageRouter,
    StageTarget, run_with_router,
};
use aaf_engine::git::{MergeOutcome, PrOutcome, TaskWorktree};
use aaf_engine::plan_debate::prompt::{
    build_author_prompt_with_failed_checks, build_challenger_prompt_with_failed_checks,
};
use aaf_engine::plan_debate::state::{evaluate_critiques, merge_critiques};
use serde_json::json;
use tempfile::TempDir;

fn mk_task(id: &str, repo: &str, priority: Priority, scope: &[&str], acs: &[&str]) -> Task {
    let mut t = Task::new_root(
        id,
        repo,
        "tri-party debate task",
        ImmutableSpec {
            description: "Implement verified module behavior".to_string(),
            acceptance: acs.iter().map(|s| (*s).to_string()).collect(),
        },
        priority,
        1_000,
    );
    t.scope_paths = scope.iter().map(|s| (*s).to_string()).collect();
    t
}

fn mk_plan(tier: &str, files: &[(&str, bool)], test_path: &str) -> PlanContract {
    PlanContract {
        summary: "Update engine module with unit tests".to_string(),
        tier_assessment: tier.to_string(),
        tier_reasons: vec!["scoped change".to_string()],
        files_to_change: files
            .iter()
            .map(|(p, opt)| PlanFileChange {
                path: (*p).to_string(),
                responsibility: "update logic".to_string(),
                risk: "low".to_string(),
                optional: *opt,
            })
            .collect(),
        invariants_and_edge_cases: vec!["fail closed on invalid input".to_string()],
        red_green_tests: vec![RedGreenTestPlan {
            ac_ref: "AC-1".to_string(),
            test_path: test_path.to_string(),
            red_condition: "fails before fix".to_string(),
            green_condition: "passes after fix".to_string(),
            existing_unchanged: false,
        }],
        dispositions: Vec::new(),
        open_questions: Vec::new(),
    }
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
            tokens_in: 120,
            tokens_out: 80,
            log_tail: String::new(),
            final_text: reply,
        })
    }
}

type RegateFn<'a> = &'a dyn Fn(&Path) -> Result<bool, String>;

struct StubPool;

impl AccountPool for StubPool {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        Ok(Some(Grant::new(None, None)))
    }
    fn report_limit(&self, _account_id: &str, _hit: &LimitHit) -> PortResult<()> {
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
}

impl Clock for StubInfra {
    fn now(&self) -> i64 {
        1_000
    }
}

impl GitOps for StubInfra {
    fn task_worktree(&self, id: &str) -> PortResult<TaskWorktree> {
        Ok(TaskWorktree {
            path: self.root.clone(),
            branch: format!("aaf/{id}"),
        })
    }
    fn commit_all(&self, _wt: &TaskWorktree, _msg: &str) -> PortResult<()> {
        Ok(())
    }
    fn has_changes(&self, _wt: &TaskWorktree) -> PortResult<bool> {
        Ok(true)
    }
    fn diff(&self, _wt: &TaskWorktree) -> PortResult<String> {
        Ok("diff --git a/src/lib.rs b/src/lib.rs\n+pub fn ok() {}\n".to_string())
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
    fn discard(&self, _int: &Integration) -> PortResult<()> {
        Ok(())
    }
    fn rebase(&self, _wt: &TaskWorktree) -> PortResult<Vec<String>> {
        Ok(Vec::new())
    }
    fn base_sha(&self) -> PortResult<String> {
        Ok("base123".to_string())
    }
    fn merge(&self, _wt: &TaskWorktree, _regate: RegateFn<'_>) -> PortResult<MergeOutcome> {
        Ok(MergeOutcome::Merged {
            new_base_sha: "land123".to_string(),
        })
    }
    fn open_pr(
        &self,
        _wt: &TaskWorktree,
        _title: &str,
        _receipt: &Receipt,
        _body: Option<&str>,
    ) -> PortResult<PrOutcome> {
        Ok(PrOutcome::Opened {
            url: "https://example.test/pr/1".to_string(),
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
            config_hash: "cfg123".to_string(),
            commands: Vec::new(),
            static_findings: Vec::new(),
            suppressions: 0,
            head_lock: self.head_lock(tree)?,
            store_compliance: StoreComplianceReport::not_applicable(),
            strip_compiler_wrappers: false,
            created_at: 2_000,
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

fn no_hook_target(exec: &str, runner: Arc<dyn AgentRunner>) -> StageTarget {
    let mut t = StageTarget::new(exec, "", "", "", runner, Arc::new(StubPool));
    t.hook_required = false;
    t
}

#[test]
fn config_merge_inherits_global_plan_challengers_and_blocks_tier3_override() {
    let dir = TempDir::new().unwrap();
    let global_path = dir.path().join("global.toml");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join(".autofactory")).unwrap();

    fs::write(
        &global_path,
        r#"
[pipeline]
plan_stage = true
plan_debate = true
allow_tier_s_skip_debate = true

[pipeline.plan_author]
executor = "claude"
model = "opus"
effort = "high"

[[pipeline.plan_challengers]]
id = "antigravity"
executor = "antigravity"

[[pipeline.plan_challengers]]
id = "grok"
executor = "grok"

[cross_audit]
dual_review = true

[[cross_audit.reviewers]]
id = "antigravity"
executor = "antigravity"

[[cross_audit.reviewers]]
id = "grok"
executor = "grok"
"#,
    )
    .unwrap();
    fs::write(repo.join(".autofactory/config.toml"), "").unwrap();
    // Tier-3 local override attempting to replace plan_challengers must be ignored.
    fs::write(
        repo.join(".autofactory/config.local.toml"),
        r#"
[[pipeline.plan_challengers]]
id = "spoof"
executor = "claude"
"#,
    )
    .unwrap();

    let eff = config::load(&ConfigInputs {
        global_config: Some(global_path.clone()),
        repo_root: repo.clone(),
        env: &|_| None,
        cli: ConfigOverlay::default(),
    })
    .unwrap();

    assert!(eff.repo.pipeline.plan_debate);
    assert!(eff.repo.pipeline.allow_tier_s_skip_debate);
    assert_eq!(eff.repo.pipeline.plan_author.executor, "claude");
    assert_eq!(eff.repo.pipeline.plan_author.model, "opus");
    assert_eq!(eff.repo.pipeline.plan_author.effort, "high");
    assert_eq!(eff.repo.pipeline.plan_challengers.len(), 2);
    assert_eq!(eff.repo.pipeline.plan_challengers[0].id, "antigravity");
    assert_eq!(eff.repo.pipeline.plan_challengers[1].id, "grok");
    assert!(
        eff.warnings
            .iter()
            .any(|w| w.contains("pipeline.plan_challengers ignored")),
        "expected Tier-3 warning, got: {:?}",
        eff.warnings
    );

    // Backward compatibility: explicit legacy Tier-2 [pipeline.plan_challenger] wins over global list.
    fs::write(
        repo.join(".autofactory/config.toml"),
        r#"
[pipeline.plan_challenger]
executor = "codex"
"#,
    )
    .unwrap();
    let eff_legacy = config::load(&ConfigInputs {
        global_config: Some(global_path),
        repo_root: repo,
        env: &|_| None,
        cli: ConfigOverlay::default(),
    })
    .unwrap();
    assert_eq!(eff_legacy.repo.pipeline.plan_challenger.executor, "codex");
    assert!(eff_legacy.repo.pipeline.plan_challengers.is_empty());
}

#[test]
fn tiered_challenger_resolution_uses_1_for_tier_s_and_all_for_tier_m_l_and_p0_p1() {
    let dummy: Arc<dyn AgentRunner> = ScriptedRunner::new(Vec::new());
    let router = StageRouter::new(no_hook_target("claude", Arc::clone(&dummy)))
        .with_plan_author(no_hook_target("claude", Arc::clone(&dummy)))
        .with_plan_challengers(vec![
            (
                "antigravity".to_string(),
                no_hook_target("antigravity", Arc::clone(&dummy)),
            ),
            (
                "grok".to_string(),
                no_hook_target("grok", Arc::clone(&dummy)),
            ),
        ]);
    let mut cfg = RepoConfig::default();
    cfg.cross_audit.require_different_provider = true;

    // P2 small Tier-S non-high-risk plan -> lightweight 1 challenger.
    let p2_small = mk_task("t-s", "/tmp/r", Priority::P2, &["src/util.rs"], &["AC-1"]);
    let plan_s = mk_plan("S", &[("src/util.rs", false)], "tests/util.rs");
    assert!(is_tier_s_lightweight_plan(&p2_small, Some(&plan_s), &cfg));
    let resolved_s = router
        .resolve_plan_challengers(&p2_small, Some(&plan_s), &cfg)
        .unwrap();
    assert_eq!(resolved_s.len(), 1);
    assert_eq!(resolved_s[0].0, "antigravity");

    // P2 Tier-M plan -> full parallel challengers (antigravity + grok).
    let plan_m = mk_plan("M", &[("src/util.rs", false)], "tests/util.rs");
    let resolved_m = router
        .resolve_plan_challengers(&p2_small, Some(&plan_m), &cfg)
        .unwrap();
    assert_eq!(resolved_m.len(), 2);

    // P1 and P0 ALWAYS use full parallel challengers even if plan claims Tier S.
    for prio in [Priority::P0, Priority::P1] {
        let hi = mk_task("t-hi", "/tmp/r", prio, &["src/util.rs"], &["AC-1"]);
        assert!(!is_tier_s_lightweight_plan(&hi, Some(&plan_s), &cfg));
        let resolved = router
            .resolve_plan_challengers(&hi, Some(&plan_s), &cfg)
            .unwrap();
        assert_eq!(resolved.len(), 2);
    }

    // P2 Tier-S plan adding 1 prod file + 1 BRAND-NEW test file (absent on disk)
    // qualifies for lightweight 1-challenger debate against repo_root, whereas
    // modifying an EXISTING test file or touching security/config paths keeps 2 challengers.
    let repo_dir = TempDir::new().unwrap();
    fs::create_dir_all(repo_dir.path().join("src")).unwrap();
    fs::create_dir_all(repo_dir.path().join("test")).unwrap();
    fs::write(
        repo_dir.path().join("src/slug.js"),
        "export function slugify() {}\n",
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("test/existing.test.js"),
        "// existing\n",
    )
    .unwrap();

    let p2_new_test = mk_task(
        "t-new-test",
        repo_dir.path().to_str().unwrap(),
        Priority::P2,
        &["src/slug.js", "test/slug-options.test.js"],
        &["AC-1"],
    );
    let plan_new_test = mk_plan(
        "S",
        &[("src/slug.js", false), ("test/slug-options.test.js", false)],
        "test/slug-options.test.js",
    );
    assert!(is_tier_s_lightweight_plan_for_repo(
        &p2_new_test,
        Some(&plan_new_test),
        &cfg,
        Some(repo_dir.path()),
    ));
    let resolved_new_test = router
        .resolve_plan_challengers_for_repo(
            &p2_new_test,
            Some(&plan_new_test),
            &cfg,
            false,
            Some(repo_dir.path()),
        )
        .unwrap();
    assert_eq!(resolved_new_test.len(), 1);
    assert_eq!(resolved_new_test[0].0, "antigravity");

    // Existing test file on disk -> fail closed (2 challengers).
    let p2_existing_test = mk_task(
        "t-existing-test",
        repo_dir.path().to_str().unwrap(),
        Priority::P2,
        &["src/slug.js", "test/existing.test.js"],
        &["AC-1"],
    );
    let plan_existing_test = mk_plan(
        "S",
        &[("src/slug.js", false), ("test/existing.test.js", false)],
        "test/existing.test.js",
    );
    assert!(!is_tier_s_lightweight_plan_for_repo(
        &p2_existing_test,
        Some(&plan_existing_test),
        &cfg,
        Some(repo_dir.path()),
    ));
    assert_eq!(
        router
            .resolve_plan_challengers_for_repo(
                &p2_existing_test,
                Some(&plan_existing_test),
                &cfg,
                false,
                Some(repo_dir.path()),
            )
            .unwrap()
            .len(),
        2
    );

    // Brand-new test file with high-risk security keyword (`auth`) -> still 2 challengers!
    let plan_auth_test = mk_plan(
        "S",
        &[("src/slug.js", false), ("test/auth.test.js", false)],
        "test/auth.test.js",
    );
    assert!(!is_tier_s_lightweight_plan_for_repo(
        &p2_new_test,
        Some(&plan_auth_test),
        &cfg,
        Some(repo_dir.path()),
    ));

    // Claude R13 P2-1 & P2-2: classify_tier_for_repo agrees with lightweight debate
    // (does NOT escalate a Tier-S new-test plan to TaskTier::L), AND in a real git
    // repo a tracked base test file deleted locally is STILL treated as existing!
    assert_eq!(
        classify_tier_for_repo(
            &p2_new_test,
            Some(&plan_new_test),
            &cfg,
            Some(repo_dir.path())
        ),
        aaf_domain::pipeline::TaskTier::M
    );
    assert_eq!(
        classify_tier_for_repo(
            &p2_existing_test,
            Some(&plan_existing_test),
            &cfg,
            Some(repo_dir.path())
        ),
        aaf_domain::pipeline::TaskTier::L
    );

    let git_dir = TempDir::new().unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(git_dir.path())
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    };
    fs::create_dir_all(git_dir.path().join("src")).unwrap();
    fs::create_dir_all(git_dir.path().join("test")).unwrap();
    fs::write(git_dir.path().join("src/a.js"), "export const a = 1;\n").unwrap();
    fs::write(git_dir.path().join("test/tracked.test.js"), "// base\n").unwrap();
    run_git(&["init", "--quiet", "-b", "main"]);
    run_git(&["config", "user.name", "aaf"]);
    run_git(&["config", "user.email", "aaf@example.invalid"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    run_git(&["add", "-A"]);
    run_git(&["commit", "--quiet", "-m", "init"]);
    // Delete tracked test locally in working tree — still present in base tree!
    fs::remove_file(git_dir.path().join("test/tracked.test.js")).unwrap();

    let p2_tracked_deleted = mk_task(
        "t-tracked-del",
        git_dir.path().to_str().unwrap(),
        Priority::P2,
        &["src/a.js", "test/tracked.test.js"],
        &["AC-1"],
    );
    let plan_tracked_del = mk_plan(
        "S",
        &[("src/a.js", false), ("test/tracked.test.js", false)],
        "test/tracked.test.js",
    );
    assert!(!is_tier_s_lightweight_plan_for_repo(
        &p2_tracked_deleted,
        Some(&plan_tracked_del),
        &cfg,
        Some(git_dir.path()),
    ));
    assert_eq!(
        classify_tier_for_repo(
            &p2_tracked_deleted,
            Some(&plan_tracked_del),
            &cfg,
            Some(git_dir.path())
        ),
        aaf_domain::pipeline::TaskTier::L
    );

    // Genuinely untracked brand-new test absent from base tree -> lightweight & non-L!
    let p2_git_new = mk_task(
        "t-git-new",
        git_dir.path().to_str().unwrap(),
        Priority::P2,
        &["src/a.js", "test/brand_new.test.js"],
        &["AC-1"],
    );
    let plan_git_new = mk_plan(
        "S",
        &[("src/a.js", false), ("test/brand_new.test.js", false)],
        "test/brand_new.test.js",
    );
    assert!(is_tier_s_lightweight_plan_for_repo(
        &p2_git_new,
        Some(&plan_git_new),
        &cfg,
        Some(git_dir.path()),
    ));
    assert_eq!(
        classify_tier_for_repo(&p2_git_new, Some(&plan_git_new), &cfg, Some(git_dir.path())),
        aaf_domain::pipeline::TaskTier::M
    );
}

#[test]
fn evaluate_critiques_deduplicates_p0_p1_requires_unanimous_and_blocks_head_lock() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    fs::write(dir.path().join("src/b.rs"), "pub fn b() {}\n").unwrap();

    let cfg = RepoConfig::default();
    let task = mk_task(
        "t-1",
        dir.path().to_str().unwrap(),
        Priority::P1,
        &["src/lib.rs"],
        &["AC-1"],
    );
    let plan = mk_plan("M", &[("src/lib.rs", false)], "tests/a.rs");

    // 1. Split verdict: antigravity CONVERGED, grok REVISE with 1 P1 -> NOT converged.
    let c_agy_ok = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: Vec::new(),
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };
    let c_grok_revise = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![ReviewIssue {
            id: "ISSUE-1".to_string(),
            severity: IssueSeverity::P1,
            category: "completeness".to_string(),
            location: "src/lib.rs:1".to_string(),
            description: "missing caller update".to_string(),
            proposed_fix: "update caller".to_string(),
        }],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let eval_split = evaluate_critiques(
        &task,
        dir.path(),
        &cfg,
        1,
        &plan,
        &[("antigravity", &c_agy_ok), ("grok", &c_grok_revise)],
        &[],
        &[],
    );
    assert!(!eval_split.converged);
    assert_eq!(eval_split.open_issues.len(), 1);
    assert_eq!(eval_split.open_issues[0].id, "grok:ISSUE-1");

    // 2. Duplicate (category, location) across both challengers merges cleanly keeping P0,
    //    while colliding raw IDs on different locations stay distinct via namespacing.
    let c_agy_dup = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![
            ReviewIssue {
                id: "ISSUE-1".to_string(),
                severity: IssueSeverity::P1,
                category: "completeness".to_string(),
                location: "src/lib.rs:1".to_string(),
                description: "caller A missing".to_string(),
                proposed_fix: "fix caller A".to_string(),
            },
            ReviewIssue {
                id: "ISSUE-2".to_string(),
                severity: IssueSeverity::P1,
                category: "edge_case".to_string(),
                location: "src/b.rs:1".to_string(),
                description: "b edge case".to_string(),
                proposed_fix: "handle b".to_string(),
            },
        ],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let c_grok_dup = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![
            ReviewIssue {
                id: "ISSUE-1".to_string(),
                severity: IssueSeverity::P0,
                category: "COMPLETENESS".to_string(),
                location: "src/lib.rs:1".to_string(),
                description: "critical caller break".to_string(),
                proposed_fix: "migrate all callers".to_string(),
            },
            ReviewIssue {
                id: "ISSUE-2".to_string(),
                severity: IssueSeverity::P1,
                category: "security".to_string(),
                location: "src/lib.rs:1".to_string(),
                description: "unescaped input".to_string(),
                proposed_fix: "sanitize".to_string(),
            },
        ],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let eval_dedup = evaluate_critiques(
        &task,
        dir.path(),
        &cfg,
        1,
        &plan,
        &[("antigravity", &c_agy_dup), ("grok", &c_grok_dup)],
        &[],
        &[],
    );
    assert_eq!(eval_dedup.open_issues.len(), 3);
    assert_eq!(eval_dedup.open_issues[0].severity, IssueSeverity::P0);
    assert!(eval_dedup.open_issues[0].description.contains("[grok]"));
    let ids: BTreeSet<&str> = eval_dedup
        .open_issues
        .iter()
        .map(|i| i.id.as_str())
        .collect();
    assert!(ids.contains("antigravity:ISSUE-2"));
    assert!(ids.contains("grok:ISSUE-2"));

    // 3. Unanimous CONVERGED with all checklist items passing -> converged!
    let eval_ok = evaluate_critiques(
        &task,
        dir.path(),
        &cfg,
        1,
        &plan,
        &[("antigravity", &c_agy_ok), ("grok", &c_agy_ok)],
        &[],
        &[],
    );
    assert!(
        eval_ok.converged,
        "failed_checks={:?}",
        eval_ok.failed_checks
    );
    let merged = merge_critiques(
        &[("antigravity", &c_agy_ok), ("grok", &c_agy_ok)],
        &eval_ok.open_issues,
    );
    assert_eq!(merged.verdict, PlanCritiqueVerdict::Converged);

    // 4. Head-locked agent-config path in files_to_change (even optional: true) is rejected.
    let bad_plan = mk_plan(
        "M",
        &[("src/lib.rs", false), (".claude/settings.json", true)],
        "tests/a.rs",
    );
    let eval_locked = evaluate_critiques(
        &task,
        dir.path(),
        &cfg,
        1,
        &bad_plan,
        &[("antigravity", &c_agy_ok), ("grok", &c_agy_ok)],
        &[],
        &[],
    );
    assert!(!eval_locked.converged);
    assert!(
        eval_locked
            .failed_checks
            .iter()
            .any(|c| c.contains(".claude/settings.json")),
        "expected head-lock failure, got: {:?}",
        eval_locked.failed_checks
    );
}

#[test]
fn parallel_tri_party_plan_debate_revises_then_converges_end_to_end() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(repo_dir.join("src/lib.rs"), "pub fn run() {}\n").unwrap();

    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let mut task = mk_task(
        "t-tri",
        repo_dir.to_str().unwrap(),
        Priority::P1,
        &["src/lib.rs"],
        &["AC-1"],
    );
    task.state = TaskState::Ready;
    db.insert_task(&task).unwrap();

    let plan_r1 = json!({
        "summary": "Initial plan",
        "tier_assessment": "M",
        "tier_reasons": ["core change"],
        "files_to_change": [{"path": "src/lib.rs", "responsibility": "implement", "risk": "low"}],
        "invariants_and_edge_cases": ["no panics"],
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
    let plan_r2 = json!({
        "summary": "Revised plan addressing grok finding",
        "tier_assessment": "M",
        "tier_reasons": ["core change"],
        "files_to_change": [{"path": "src/lib.rs", "responsibility": "implement with edge check", "risk": "low"}],
        "invariants_and_edge_cases": ["no panics", "handle empty input"],
        "red_green_tests": [{
            "ac_ref": "AC-1",
            "test_path": "tests/lib.rs",
            "red_condition": "fails on empty input",
            "green_condition": "returns Err on empty input"
        }],
        "dispositions": [{
            "issue_id": "grok:P1-EMPTY",
            "action": "ACCEPTED",
            "response": "added empty input invariant and test",
            "evidence": "src/lib.rs"
        }],
        "open_questions": []
    })
    .to_string();

    let checklist_json = serde_json::to_value(full_passing_checklist(1)).unwrap();
    let agy_r1 = json!({
        "checklist": checklist_json,
        "resolved_from_previous": [],
        "issues": [],
        "verdict": "CONVERGED"
    })
    .to_string();
    let grok_r1 = json!({
        "checklist": checklist_json,
        "resolved_from_previous": [],
        "issues": [{
            "id": "P1-EMPTY",
            "severity": "P1",
            "category": "edge_case",
            "location": "src/lib.rs:1",
            "description": "missing empty input handling",
            "proposed_fix": "add empty input guard and test"
        }],
        "verdict": "REVISE"
    })
    .to_string();
    let resolved_r2 = serde_json::to_value(vec![ResolvedIssue {
        issue_id: "grok:P1-EMPTY".to_string(),
        status: ResolvedStatus::VerifiedFixed,
        reason: "added invariant and red-green test".to_string(),
    }])
    .unwrap();
    let both_r2 = json!({
        "checklist": checklist_json,
        "resolved_from_previous": resolved_r2,
        "issues": [],
        "verdict": "CONVERGED"
    })
    .to_string();

    let author_runner = ScriptedRunner::new(vec![plan_r1, plan_r2]);
    let agy_runner = ScriptedRunner::new(vec![agy_r1, both_r2.clone()]);
    let grok_runner = ScriptedRunner::new(vec![grok_r1, both_r2]);
    let impl_runner = ScriptedRunner::new(vec!["implemented cleanly".to_string()]);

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

    let summary = run_with_router(&deps, None, Some(&router), Mode::Once, &hooks).unwrap();
    assert_eq!(summary.done, vec!["t-tri"]);
    assert_eq!(author_runner.call_count(), 2);
    assert_eq!(agy_runner.call_count(), 2);
    assert_eq!(grok_runner.call_count(), 2);
    assert_eq!(impl_runner.call_count(), 1);

    let events = db
        .events_for_task_by_kinds(
            "t-tri",
            &[EventKind::PlanDebateTurn, EventKind::PlanConverged],
            50,
        )
        .unwrap();
    assert!(
        events.iter().any(|e| e.kind == EventKind::PlanConverged),
        "expected PlanConverged event"
    );
    let challenger_turns: Vec<_> = events
        .iter()
        .filter(|e| {
            e.kind == EventKind::PlanDebateTurn
                && e.payload_json.contains("\"role\":\"challenger\"")
        })
        .collect();
    assert_eq!(challenger_turns.len(), 2);
    assert!(
        challenger_turns
            .iter()
            .all(|e| e.payload_json.contains("\"challengers\"")),
        "expected multi-challenger metadata in PlanDebateTurn events"
    );
}

#[test]
fn prompts_enforce_disk_symbol_verification_and_early_hardware_open_questions() {
    let dir = TempDir::new().unwrap();
    let task = mk_task(
        "t-hw",
        dir.path().to_str().unwrap(),
        Priority::P1,
        &["src/can.rs"],
        &["Verify live vehicle CAN bus frame timing"],
    );
    let plan = mk_plan("M", &[("src/can.rs", false)], "tests/can.rs");
    let ctx = PromptContext {
        repo_root: dir.path(),
        profile: "rust",
        proof_required: false,
        repo_memory: None,
    };

    let author = build_author_prompt_with_failed_checks(&task, 1, None, None, &[], &[], &[], &ctx);
    assert!(author.contains("physical hardware"));
    assert!(author.contains("open_questions"));
    assert!(author.contains("symbol"));

    let challenger =
        build_challenger_prompt_with_failed_checks(&task, 1, &plan, &[], &[], &[], &ctx);
    assert!(challenger.contains("physical hardware"));
    assert!(challenger.contains("NEEDS_HUMAN"));
    assert!(challenger.contains("hallucinated or omitted caller/symbol"));
}
