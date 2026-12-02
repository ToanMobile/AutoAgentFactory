//! A run that failed for the account or the network (an expired login, no
//! connection) is not an attempt at the task: the task goes back to Ready
//! untouched, and the run stops instead of failing every task it would
//! start next for the same reason.

use aaf_domain::ports::{
    AgentOutcome, InfraFailure, InfraKind, KvStore, META_CONSECUTIVE_ROOT_FAILS, RunStore,
};
use aaf_domain::task::TaskState;

use super::fakes::{RunKind, failed_outcome};
use super::world::World;

/// What the Claude Code runner reports for the real not-logged-in run.
fn not_logged_in() -> AgentOutcome {
    AgentOutcome {
        infra: Some(InfraFailure {
            kind: InfraKind::Auth,
            raw: "Not logged in · Please run /login".to_string(),
        }),
        tokens_in: 0,
        tokens_out: 0,
        ..failed_outcome("Not logged in · Please run /login")
    }
}

#[test]
fn an_auth_failure_puts_the_task_back_untried_and_stops_the_run() {
    let world = World::new();
    for id in ["t1", "t2", "t3"] {
        world.add(id);
    }
    world.runner.script("t1", vec![not_logged_in()]);

    let summary = world.once();

    // Nothing else was started on a login that does not work.
    assert_eq!(summary.agent_runs, 1, "{summary:?}");
    assert_eq!(world.runner.count(&RunKind::Agent), 1);
    let halted = summary.halted.clone().expect("the run says why it stopped");
    assert!(halted.contains("t1"), "{halted}");
    assert!(halted.contains("Not logged in"), "{halted}");
    assert!(halted.contains("login"), "{halted}");

    // Not a failure of the task: no ladder step, no note, no cycle, no
    // failed root, nobody notified, not Blocked.
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Ready);
    assert_eq!(task.blocked_reason, None);
    assert_eq!(task.unblock_cycles, 0);
    assert!(task.context_notes.is_empty(), "{:?}", task.context_notes);
    assert!(summary.blocked.is_empty());
    assert_eq!(summary.requeued, vec!["t1"]);
    assert!(world.notifier.0.lock().unwrap().is_empty());
    assert_eq!(
        world.db.get_meta(META_CONSECUTIVE_ROOT_FAILS).unwrap(),
        None
    );
    assert_eq!(world.runner.count(&RunKind::Proposer), 0);
    // The run itself is on record, as it happened.
    assert_eq!(world.db.runs_for_task("t1").unwrap().len(), 1);
    for id in ["t2", "t3"] {
        assert_eq!(world.state(id), TaskState::Ready, "{id}");
        assert!(world.db.runs_for_task(id).unwrap().is_empty(), "{id}");
    }

    // Once the login works again, the next run takes the tasks as new.
    let summary = world.once();
    assert_eq!(summary.halted, None);
    assert_eq!(summary.review, vec!["t1", "t2", "t3"]);
    assert_eq!(world.task("t1").unblock_cycles, 0);
}

#[test]
fn a_network_failure_stops_the_run_the_same_way() {
    let world = World::new();
    world.add("t1");
    world.add("t2");
    let offline = AgentOutcome {
        infra: Some(InfraFailure {
            kind: InfraKind::Network,
            raw: "Unable to connect to API (ENOTFOUND)".to_string(),
        }),
        ..failed_outcome("Unable to connect to API (ENOTFOUND)")
    };
    world.runner.script("t1", vec![offline]);

    let summary = world.once();

    assert_eq!(summary.agent_runs, 1);
    let halted = summary.halted.expect("the run says why it stopped");
    assert!(halted.contains("network"), "{halted}");
    assert_eq!(world.state("t1"), TaskState::Ready);
    assert!(world.task("t1").context_notes.is_empty());
}

/// The cross-audit's agent fails on its login: no verdict, so nothing is
/// held against the task. It stays in Gating for the next run's gate.
#[test]
fn an_auth_failure_of_the_auditor_leaves_the_task_gating_and_stops_the_run() {
    let world = World::new();
    world.add("t1");
    world
        .gate
        .state
        .lock()
        .unwrap()
        .locked
        .insert("t1".to_string(), "lockfp1".to_string());
    world.runner.0.lock().unwrap().audit_outcome = Some(not_logged_in());

    let summary = world.once();

    let halted = summary.halted.clone().expect("the run says why it stopped");
    assert!(halted.contains("Not logged in"), "{halted}");
    assert_eq!(world.runner.count(&RunKind::Audit), 1);
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Gating);
    assert!(task.context_notes.is_empty(), "{:?}", task.context_notes);
    assert_eq!(task.unblock_cycles, 0);
    assert!(summary.requeued.is_empty() && summary.blocked.is_empty());

    // With the login back, the audit runs again and passes.
    let summary = world.once();
    assert_eq!(summary.halted, None);
    assert_eq!(summary.review, vec!["t1"]);
    assert_eq!(world.runner.count(&RunKind::Audit), 2);
}

/// The neighbour: a failure of the task itself still climbs the ladder and
/// does not stop the run.
#[test]
fn an_ordinary_failure_still_counts_and_the_run_goes_on() {
    let world = World::new();
    world.add("t1");
    world.add("t2");
    world
        .runner
        .script("t1", vec![failed_outcome("compile error")]);

    let summary = world.once();

    assert_eq!(summary.halted, None);
    assert!(summary.agent_runs >= 2, "{summary:?}");
    assert_eq!(world.task("t1").unblock_cycles, 1);
    assert!(!world.task("t1").context_notes.is_empty());
}

/// O12-2: a 429 the auditor only printed (no structured reset time) cools
/// its account down for the default rate-limit pause, not the router's
/// 5-hour fallback for an unknown reset.
#[test]
fn a_heuristic_auditor_429_cools_the_account_for_the_default_pause() {
    let world = World::new();
    world.add("t1");
    world
        .gate
        .state
        .lock()
        .unwrap()
        .locked
        .insert("t1".to_string(), "lockfp1".to_string());
    world.runner.0.lock().unwrap().audit_outcome =
        Some(failed_outcome("API error: HTTP 429 Too Many Requests"));

    world.once();

    assert_eq!(world.runner.count(&RunKind::Audit), 1);
    let cooldown = world.pool.state.lock().unwrap().cooldown.get("a").copied();
    assert_eq!(
        cooldown,
        Some(1_000 + crate::factory::scheduler::DEFAULT_RATE_LIMIT_COOLDOWN_SECS)
    );
}

#[test]
fn invoke_runner_persists_error_tokens_without_reclassifying_port_error() {
    use aaf_domain::ports::{AgentRequest, AgentRunner, BudgetStore, PortError, PortResult};
    use aaf_domain::run::RunStatus;

    struct FailingTokenRunner;
    impl AgentRunner for FailingTokenRunner {
        fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
            Err(PortError::NotFound("missing cwd".to_string()))
        }

        fn take_error_tokens(&self, _run_id: &str) -> (u64, u64) {
            (23, 7)
        }

        fn reports_tokens(&self) -> bool {
            true
        }
    }

    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let task = world.task("t1");
    let wt = deps.git.task_worktree(&task.id).unwrap();
    let grant = crate::factory::Grant::new(None, None);
    let open = crate::factory::worker::begin_run_with(
        &deps,
        &task,
        &wt,
        "claude_code",
        None,
        &grant,
        false,
        &*deps.accounts,
    )
    .unwrap();
    let err = crate::factory::worker::invoke_runner_with(&deps, &FailingTokenRunner, &task, &open)
        .unwrap_err();
    assert!(
        matches!(err, PortError::NotFound(ref m) if m == "missing cwd"),
        "deterministic PortError must propagate unchanged, got {err:?}"
    );
    let runs = world.db.runs_for_task("t1").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert_eq!(runs[0].tokens_in, 23);
    assert_eq!(runs[0].tokens_out, 7);
    let budget = world.db.get_budget(&task.root_id).unwrap();
    assert_eq!(budget.tokens_used, 30);
}

#[test]
fn auditor_primary_error_drains_error_tokens_through_infra_watch() {
    use std::sync::Arc;

    use aaf_domain::ports::{
        AgentRequest, AgentRunner, BudgetStore, EventSink, PortError, PortResult,
    };
    use aaf_domain::run::RunStatus;

    struct FailingAuditTokenRunner;
    impl AgentRunner for FailingAuditTokenRunner {
        fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
            Err(PortError::NotFound("missing audit cwd".to_string()))
        }

        fn take_error_tokens(&self, _run_id: &str) -> (u64, u64) {
            (29, 8)
        }

        fn reports_tokens(&self) -> bool {
            true
        }
    }

    let world = World::new();
    world.add("t-aud");
    let deps = world.deps();
    let task = world.task("t-aud");
    let wt = deps.git.task_worktree(&task.id).unwrap();
    let grant = crate::factory::Grant::new(None, None);
    let backend = crate::factory::audit_backend::AuditBackend {
        runner: Arc::new(FailingAuditTokenRunner),
        accounts: Arc::clone(&deps.accounts),
        provider: "grok".to_string(),
        hook_required: false,
    };
    let input = crate::cross_audit::AuditInput {
        spec: task.spec.clone(),
        diff: "diff --git a/a.rs b/a.rs\n+fn f() {}\n".to_string(),
        mobile: false,
    };

    let err = crate::factory::audit_turn::run_auditor_turn_with_oracle_red(
        &deps,
        Some(&backend),
        &task,
        &input,
        &wt,
        &grant,
        true,
        false,
    )
    .unwrap_err();
    assert!(
        matches!(err, PortError::NotFound(ref m) if m == "missing audit cwd"),
        "expected NotFound, got {err:?}"
    );
    let runs = world.db.runs_for_task("t-aud").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert_eq!(runs[0].tokens_in, 29);
    assert_eq!(runs[0].tokens_out, 8);
    let budget = world.db.get_budget(&task.root_id).unwrap();
    assert_eq!(budget.tokens_used, 37);
    let evs = world.db.events_for_task("t-aud", 20).unwrap();
    assert!(
        evs.iter()
            .any(|e| e.kind == aaf_domain::event::EventKind::RunFinished
                && e.payload_json.contains("\"tokens_measured\":true")),
        "RunFinished must mark tokens_measured=true when error tokens were billed: {evs:?}"
    );
}

#[test]
fn auditor_repair_error_drains_error_tokens_into_report() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use aaf_domain::ports::{AgentRequest, AgentRunner, BudgetStore, PortError, PortResult};

    struct RepairErrRunner(AtomicU32);
    impl AgentRunner for RepairErrRunner {
        fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(AgentOutcome {
                    exit_code: Some(0),
                    timed_out: false,
                    final_text: "not valid json verdict".to_string(),
                    tokens_in: 100,
                    tokens_out: 20,
                    limit_hit: None,
                    infra: None,
                    log_tail: String::new(),
                })
            } else {
                Err(PortError::Invalid("repair failed".to_string()))
            }
        }

        fn take_error_tokens(&self, _run_id: &str) -> (u64, u64) {
            (11, 4)
        }

        fn reports_tokens(&self) -> bool {
            true
        }
    }

    let world = World::new();
    world.add("t-rep");
    let deps = world.deps();
    let task = world.task("t-rep");
    let wt = deps.git.task_worktree(&task.id).unwrap();
    let grant = crate::factory::Grant::new(None, None);
    let backend = crate::factory::audit_backend::AuditBackend {
        runner: Arc::new(RepairErrRunner(AtomicU32::new(0))),
        accounts: Arc::clone(&deps.accounts),
        provider: "grok".to_string(),
        hook_required: false,
    };
    let input = crate::cross_audit::AuditInput {
        spec: task.spec.clone(),
        diff: "diff --git a/a.rs b/a.rs\n+fn f() {}\n".to_string(),
        mobile: false,
    };

    let (report, _, _) = crate::factory::audit_turn::run_auditor_turn_with_oracle_red(
        &deps,
        Some(&backend),
        &task,
        &input,
        &wt,
        &grant,
        true,
        false,
    )
    .unwrap();
    assert_eq!(report.tokens_in, 111);
    assert_eq!(report.tokens_out, 24);
    let runs = world.db.runs_for_task("t-rep").unwrap();
    assert_eq!(runs[0].tokens_in, 111);
    assert_eq!(runs[0].tokens_out, 24);
    let budget = world.db.get_budget(&task.root_id).unwrap();
    assert_eq!(budget.tokens_used, 135);
}

#[test]
fn proposer_recorder_drains_error_tokens_through_infra_watch() {
    use aaf_domain::ports::{
        AgentRequest, AgentRunner, BudgetStore, EventSink, PortError, PortResult, SandboxPolicy,
    };
    use aaf_domain::run::RunStatus;

    struct FailingPropRunner;
    impl AgentRunner for FailingPropRunner {
        fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
            Err(PortError::NotFound("missing prop cwd".to_string()))
        }

        fn take_error_tokens(&self, _run_id: &str) -> (u64, u64) {
            (23, 7)
        }

        fn reports_tokens(&self) -> bool {
            true
        }
    }

    let world = World::new();
    world.add("t-prop");
    let deps = world.deps();
    let task = world.task("t-prop");
    let inner = FailingPropRunner;
    let watch = crate::factory::audit_turn::InfraWatch::new(&inner);
    let recorder = crate::factory::unblock::proposer::ProposerRecorder {
        deps: &deps,
        task: &task,
        branch: "aaf/t-prop".to_string(),
        account_id: None,
        inner: &watch,
    };
    let req = AgentRequest {
        run_id: "prop-run-1".to_string(),
        prompt: "decompose".to_string(),
        cwd: "/tmp".to_string(),
        account: None,
        timeout_secs: 30,
        sandbox: SandboxPolicy::default(),
        json_schema: None,
        max_turns: None,
    };

    let err = recorder.run(&req).unwrap_err();
    assert!(matches!(err, PortError::NotFound(ref m) if m == "missing prop cwd"));
    let runs = world.db.runs_for_task("t-prop").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert_eq!(runs[0].tokens_in, 23);
    assert_eq!(runs[0].tokens_out, 7);
    let budget = world.db.get_budget(&task.root_id).unwrap();
    assert_eq!(budget.tokens_used, 30);
    let evs = world.db.events_for_task("t-prop", 20).unwrap();
    assert!(
        evs.iter()
            .any(|e| e.kind == aaf_domain::event::EventKind::RunFinished
                && e.payload_json.contains("\"tokens_measured\":true")),
        "{evs:?}"
    );
}

#[test]
fn plan_job_execute_runner_drains_error_tokens_without_reclassifying() {
    use std::sync::Arc;

    use aaf_domain::ports::{AgentRequest, AgentRunner, BudgetStore, PortError, PortResult};
    use aaf_domain::run::RunStatus;

    struct FailingPlanRunner;
    impl AgentRunner for FailingPlanRunner {
        fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
            Err(PortError::Invalid("bad plan env".to_string()))
        }

        fn take_error_tokens(&self, _run_id: &str) -> (u64, u64) {
            (31, 9)
        }

        fn reports_tokens(&self) -> bool {
            true
        }
    }

    let world = World::new();
    world.add("t-plan");
    let deps = world.deps();
    let task = world.task("t-plan");
    let wt = deps.git.task_worktree(&task.id).unwrap();
    let grant = crate::factory::Grant::new(None, None);
    let target = crate::factory::stage_router::StageTarget {
        provider_key: crate::factory::stage_router::ProviderKey("claude".to_string()),
        executor: "claude".to_string(),
        executor_cmd: String::new(),
        model: String::new(),
        effort: String::new(),
        runner: Arc::new(FailingPlanRunner),
        accounts: Arc::clone(&deps.accounts),
        provider_kind: None,
        hook_required: false,
    };
    let ctx = crate::factory::plan_job::TurnCtx {
        deps: &deps,
        target: &target,
        task: &task,
        tree: &wt,
        grant: &grant,
        round: 1,
        role: "author",
        prior_fails: 0,
        fallback_plan: None,
    };
    let err =
        crate::factory::plan_job::execute_runner(&ctx, "plan".to_string(), "", 6).unwrap_err();
    assert!(matches!(err, PortError::Invalid(ref m) if m == "bad plan env"));
    let runs = world.db.runs_for_task("t-plan").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert_eq!(runs[0].tokens_in, 31);
    assert_eq!(runs[0].tokens_out, 9);
    let budget = world.db.get_budget(&task.root_id).unwrap();
    assert_eq!(budget.tokens_used, 40);
}

/// R18: the single cross-auditor hit `--max-turns` while exploring and
/// returned no verdict. Like the dual reviewer, it gets one 0-tool wrap-up
/// turn instead of leaving an INCONCLUSIVE audit behind.
#[test]
fn a_single_auditor_that_hits_max_turns_gets_one_zero_tool_wrap_up_turn() {
    let world = World::new();
    world.add("t1");
    world
        .gate
        .state
        .lock()
        .unwrap()
        .locked
        .insert("t1".to_string(), "lockfp1".to_string());
    world.runner.0.lock().unwrap().audit_outcome = Some(failed_outcome("Error: max turns reached"));

    let summary = world.once();

    let reqs = world.runner.0.lock().unwrap().requests.clone();
    assert_eq!(world.runner.count(&RunKind::Audit), 2);
    let wrap = reqs.last().unwrap();
    assert!(
        wrap.prompt.contains("0 Read/Grep/Glob/Bash calls"),
        "{}",
        wrap.prompt
    );
    assert_eq!(wrap.max_turns, Some(3));
    assert_eq!(summary.review, vec!["t1"]);
}
