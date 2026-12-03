//! Jobs that need an account: the agent run of a task, the cross-audit of
//! its locked changes, and the unblocker ladder after a gate failure. Each
//! runs on its own thread and ends by saying where the task goes next.

mod guards;
mod types;
pub(crate) use types::{GateJob, Job, Next, Outcome, PlanChallengerPartialOutcome, PreGateAudit};

use std::path::Path;

use aaf_domain::account::ProviderKind;
use aaf_domain::budget::{BudgetCheck, RootBudget};
use aaf_domain::event::EventKind;
use aaf_domain::ports::{AgentOutcome, AgentRequest, AgentRunner, PortError, PortResult};
use aaf_domain::run::{RunFinish, RunRecord, RunStatus};
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::adapters::provider_for;
use super::audit_backend::{self, AuditBackend};
use super::audit_turn::{after_commit_failure, commit_earlier_attempt, note_no_change_reason};
pub(super) use super::audit_turn::{halt_on_infra_with, infra_words};
use super::ports::{AccountPool, Grant};
pub(crate) use super::prompt::PLAN_EXECUTOR;
use super::prompt::sandbox_policy_for;
use super::scheduler::{dual_coord, plan_coord};
use super::stage_router::{
    ProviderKey, StageRouter, StageTarget, hook_host_executors, rework_count,
};
use super::{Deps, middleware, plan_job, plan_legacy, post_audit, unblock};
use crate::cross_audit::AUDIT_EXECUTOR;
use crate::git::TaskWorktree;
use crate::hook_settings;
use crate::plan_debate::state::DebateRole;
use crate::unblocker::{FailureSignal, NO_CHANGE_LOG_TAIL as NO_CHANGE, PROPOSER_EXECUTOR};

pub(crate) fn run_job(
    deps: &Deps,
    audit_backend: Option<&AuditBackend>,
    router: Option<&StageRouter>,
    provider: ProviderKey,
    job: Job,
    grant: Option<&Grant>,
    provider_cooling: bool,
) -> Outcome {
    let task_id = job.task_id().to_string();
    let missing_grant = || PortError::Invalid("worker job requires an account grant".to_string());
    let result = match job {
        Job::Agent { task_id } => grant
            .ok_or_else(missing_grant)
            .and_then(|g| agent(deps, router, &task_id, g)),
        Job::PlanTurn {
            task_id,
            role,
            round,
            challenger_id,
        } => {
            let target = match router {
                Some(r) => match role {
                    DebateRole::Author => r.resolve_plan_author(&deps.settings.repo),
                    DebateRole::Challenger => match challenger_id.as_deref() {
                        Some(cid) => r.plan_challenger_by_id(cid).ok_or_else(|| {
                            PortError::Invalid(format!(
                                "plan challenger {cid:?} is not configured in StageRouter"
                            ))
                        }),
                        None => r.resolve_plan_challenger(&deps.settings.repo),
                    },
                },
                None => Err(PortError::Invalid(
                    "plan debate turn requires a configured StageRouter".to_string(),
                )),
            };
            grant.ok_or_else(missing_grant).and_then(|g| {
                target.and_then(|t| plan_job::run_plan_turn(deps, t, &task_id, role, round, g))
            })
        }
        Job::PlanChallengerTurn { .. } => grant
            .ok_or_else(missing_grant)
            .and_then(|g| plan_coord::run_plan_challenger_job(deps, router, job, g)),
        Job::Audit { job, lock_fp } => grant
            .ok_or_else(missing_grant)
            .and_then(|g| audit_backend::execute_audit(deps, audit_backend, job, &lock_fp, g)),
        Job::PostAudit {
            job,
            receipt,
            pre_audit,
        } => {
            let Some(g) = grant else {
                return block_infra(deps, &task_id, "post-audit job requires an account grant");
            };
            let mut outcome =
                post_audit::run_post_gate_audit(deps, audit_backend, job, *receipt, pre_audit, g);
            outcome.provider = provider;
            return outcome;
        }
        Job::DualReviewTurn { .. } | Job::AdjudicateTurn { .. } => grant
            .ok_or_else(missing_grant)
            .and_then(|g| dual_coord::run_dual_job(deps, router, job, g)),
        Job::Unblock { job, signal, .. } => unblock::handle_with_opt(
            deps,
            &job.task_id,
            Some(&job.worktree),
            *signal,
            grant,
            router.map(|r| &r.default_implementer),
            provider_cooling,
        ),
    };
    let mut outcome = match result {
        Ok(next) => Outcome {
            task_id,
            provider: provider.clone(),
            next,
            error: None,
        },
        Err(err) => block_infra(deps, &task_id, &err.to_string()),
    };
    outcome.provider = provider;
    outcome
}

/// A factory error the machine causes and time (or `aaf gc`) clears.
pub(crate) fn is_transient_machine_error(error: &str) -> bool {
    const MARKERS: [&str; 7] = [
        "no space left on device",
        "disk quota exceeded",
        "too many open files",
        "resource temporarily unavailable",
        "index.lock': file exists",
        ".lock': file exists",
        "cannot allocate memory",
    ];
    let lower = error.to_ascii_lowercase();
    MARKERS.iter().any(|m| lower.contains(m))
}

pub(crate) fn block_infra(deps: &Deps, task_id: &str, error: &str) -> Outcome {
    let why = format!("factory error: {error}");
    let mut message = format!("{task_id}: {error}");
    // b177: an error of the machine (full disk, a held git lock, too many
    // open files) is not the task's and needs no person: an infra block that
    // comes back on its own with backoff (RFC-033).
    let blocked = if is_transient_machine_error(error) {
        deps.store.get_task(task_id).and_then(|task| {
            let reason = aaf_domain::blocked::BlockedReason::Infra {
                detail: unblock::one_line(&why, 300),
            };
            super::infra_retry::block_infra(deps, &task, &reason, &why)
        })
    } else {
        unblock::block_untried(deps, task_id, &why)
    };
    if let Err(second) = blocked {
        message.push_str(&format!(" (and the task could not be blocked: {second})"));
    }
    Outcome {
        task_id: task_id.to_string(),
        provider: ProviderKey::from_executor("default"),
        next: Next::Blocked,
        error: Some(message),
    }
}

pub(crate) fn ensure_budget(deps: &Deps, root_id: &str) -> PortResult<RootBudget> {
    let active_subtasks = deps
        .store
        .children_of(root_id)
        .map(|kids| {
            kids.into_iter()
                .filter(|t| t.state != TaskState::Cancelled)
                .count()
        })
        .unwrap_or(0);
    let initial = RootBudget::new_scaled(root_id, &deps.settings.repo.unblocker, active_subtasks);
    deps.store.ensure_budget_if_missing(&initial)
}

pub(super) fn request_with(
    deps: &Deps,
    cwd: &str,
    grant: &Grant,
    provider: Option<ProviderKind>,
    hook_required: bool,
    accounts: &dyn AccountPool,
) -> PortResult<AgentRequest> {
    let settings = &deps.settings;
    // Every agent the factory starts (task run, cross-audit, subtask
    // proposal) gets its request here: none starts where the hook is not
    // registered (for executors that require `aaf-hook`).
    let exec = executor_for_provider(provider, &settings.repo.run.executor);
    let hooks = if provider.is_none() || provider == provider_for(&settings.repo.run.executor) {
        hook_host_executors(exec, &settings.repo.run.executor_cmd.join(" "))
    } else {
        vec![exec.to_string()]
    };
    if let Some(problem) = hook_problem_any(deps, Path::new(cwd), hook_required, &hooks) {
        return Err(PortError::Invalid(problem));
    }
    Ok(AgentRequest {
        run_id: unblock::unique_id(),
        prompt: String::new(),
        cwd: cwd.to_string(),
        account: grant.account.clone(),
        timeout_secs: settings.repo.run.run_timeout_secs,
        sandbox: sandbox_policy_for(
            settings.sandboxed,
            &settings.data_dir,
            &settings.home,
            provider,
            grant.account.as_ref(),
            &accounts.profiles()?,
        ),
        json_schema: None,
        max_turns: None,
    })
}

fn executor_for_provider(provider: Option<ProviderKind>, fallback: &str) -> &str {
    match provider {
        Some(ProviderKind::ClaudeCode) => "claude",
        Some(ProviderKind::Codex) => "codex",
        Some(ProviderKind::Antigravity) => "antigravity",
        Some(ProviderKind::OpenCode) => "opencode",
        Some(ProviderKind::Grok) => "grok",
        None => fallback,
    }
}

pub(super) fn stage_hook_executor(deps: &Deps, stage: Option<&StageTarget>) -> Vec<String> {
    let run = &deps.settings.repo.run;
    match stage {
        Some(t) => hook_host_executors(&t.executor, &t.executor_cmd),
        None => hook_host_executors(&run.executor, &run.executor_cmd.join(" ")),
    }
}

pub(super) fn hook_problem_any(d: &Deps, p: &Path, req: bool, hosts: &[String]) -> Option<String> {
    hosts.iter().find_map(|h| hook_problem_if(d, p, req, h))
}

/// Why an agent started in `cwd` would run without `aaf-hook`; `None` when
/// it is registered there or the executor has no such hook.
pub(super) fn hook_problem_if(
    deps: &Deps,
    cwd: &Path,
    required: bool,
    executor: &str,
) -> Option<String> {
    let settings = &deps.settings;
    if !required {
        return None;
    }
    // The main checkout is the owner's and no agent writes there; every
    // other directory is a worktree cut from the base, and its settings
    // file must still be the base's.
    let base = if cwd == Path::new(&settings.repo_root) {
        None
    } else {
        match deps.git.base_sha() {
            Ok(base) => Some(base),
            Err(err) => return Some(format!("the base branch could not be read ({err})")),
        }
    };
    // SEC-099: `writer_requires_hook` only sets `required` for custom/unknown
    // executors when `executor_cmd` invokes Claude, so check them under Claude rules.
    let normalized = aaf_domain::pipeline::normalize_executor_id(executor);
    let effective = match normalized.as_str() {
        "claude" | "codex" | "gemini" | "antigravity" | "opencode" => normalized.as_str(),
        _ => "claude",
    };
    hook_settings::check_worktree_for_executor(
        cwd,
        &settings.agent_path,
        base.as_deref(),
        effective,
    )
    .err()
}

pub(super) struct OpenRun {
    pub(super) request: AgentRequest,
    started: i64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn begin_run_with(
    deps: &Deps,
    task: &Task,
    worktree: &TaskWorktree,
    executor: &str,
    provider: Option<ProviderKind>,
    grant: &Grant,
    hook_required: bool,
    accounts: &dyn AccountPool,
) -> PortResult<OpenRun> {
    let cwd = worktree.path.to_string_lossy();
    let request = request_with(deps, &cwd, grant, provider, hook_required, accounts)?;
    let started = deps.now();
    deps.store.insert_run(&RunRecord {
        id: request.run_id.clone(),
        task_id: task.id.clone(),
        account_id: grant.account_id().map(str::to_string),
        executor: executor.to_string(),
        worktree_path: request.cwd.clone(),
        branch: worktree.branch.clone(),
        status: RunStatus::Running,
        exit_code: None,
        tokens_in: 0,
        tokens_out: 0,
        started_at: started,
        ended_at: None,
    })?;
    deps.emit(
        EventKind::RunStarted,
        &task.id,
        json!({ "run_id": request.run_id, "executor": executor, "account": grant.account_id() }),
    )?;
    Ok(OpenRun { request, started })
}

pub(super) fn should_charge_wall(outcome: &AgentOutcome) -> bool {
    // Host-side macOS Keychain OAuth refresh recovery is an infrastructure
    // event outside the agent's control: record its tokens, but never burn the
    // task's wall-clock budget for it unless the run also timed out.
    if !outcome.timed_out
        && outcome
            .infra
            .as_ref()
            .is_some_and(|i| i.kind == aaf_domain::ports::InfraKind::OAuthRefreshed)
    {
        return false;
    }
    outcome.timed_out
        || (outcome.infra.is_none() && outcome.limit_hit.is_none())
        || outcome.tokens_in > 0
        || outcome.tokens_out > 0
}

#[allow(clippy::too_many_arguments)]
pub(super) fn end_run(
    deps: &Deps,
    task: &Task,
    run: &OpenRun,
    status: RunStatus,
    exit_code: Option<i32>,
    tokens: (u64, u64),
    tokens_measured: bool,
    charge_wall: bool,
) -> PortResult<()> {
    let ended = deps.now();
    deps.store.finish_run(
        &run.request.run_id,
        &RunFinish {
            status,
            exit_code,
            tokens_in: tokens.0,
            tokens_out: tokens.1,
            ended_at: ended,
        },
    )?;
    let wall = if charge_wall {
        u64::try_from(ended - run.started).unwrap_or(0)
    } else {
        0
    };
    let tok_total = tokens.0.saturating_add(tokens.1);
    ensure_budget(deps, &task.root_id)?;
    if tok_total > 0 || wall > 0 {
        deps.store.add_usage(&task.root_id, tok_total, wall, 0)?;
    }
    let payload = json!({ "run_id": run.request.run_id, "status": status.as_str(), "tokens_in": tokens.0, "tokens_out": tokens.1, "tokens_measured": tokens_measured });
    deps.emit(EventKind::RunFinished, &task.id, payload)
}

pub(super) fn status_of(outcome: &AgentOutcome) -> RunStatus {
    if outcome.limit_hit.is_some() {
        RunStatus::LimitHit
    } else if outcome.timed_out {
        RunStatus::TimedOut
    } else if outcome.exit_code == Some(0) {
        RunStatus::Succeeded
    } else {
        RunStatus::Failed
    }
}

fn agent(
    deps: &Deps,
    router: Option<&StageRouter>,
    task_id: &str,
    grant: &Grant,
) -> PortResult<Next> {
    let task = deps.store.get_task(task_id)?;
    let converged_plan = plan_job::latest_converged_plan(deps, &task.id)?.map(|(p, _)| p);
    let resolved = router.map(|r| {
        r.resolve_implementer_for_repo(
            &task,
            converged_plan.as_ref(),
            &deps.settings.repo,
            Some(std::path::Path::new(&deps.settings.repo_root)),
        )
    });
    let routed = resolved.map(|(t, _, _)| t);
    let budget = ensure_budget(deps, &task.root_id)?.check();
    if budget != BudgetCheck::Ok {
        // No run on an exhausted budget; the ladder freezes the root.
        let mut signal = FailureSignal::empty();
        signal.budget = budget;
        return unblock::handle_with(deps, task_id, None, signal, grant, routed);
    }
    if !deps.settings.repo.pipeline.plan_debate && plan_legacy::needs_plan_stage(deps, &task)? {
        return plan_legacy::run_plan_stage(deps, &task, grant, routed);
    }
    let hook_req = routed.map_or(deps.settings.hook_required, |t| t.hook_required);
    let exec = routed.map_or(deps.settings.repo.run.executor.as_str(), |t| {
        t.executor.as_str()
    });
    let hook = stage_hook_executor(deps, routed);
    let worktree = deps.git.task_worktree(task_id)?;
    let has_impl_runs = deps.store.runs_for_task(task_id)?.iter().any(|r| {
        !matches!(
            r.executor.as_str(),
            PLAN_EXECUTOR | AUDIT_EXECUTOR | PROPOSER_EXECUTOR
        )
    });
    let mut skip_rebase = guards::has_pending_merge_conflict_retry(&task);
    if has_impl_runs || deps.git.is_dirty(&worktree)? {
        match commit_earlier_attempt(deps, &task, &worktree)? {
            super::audit_turn::EarlierAttempt::Proceed => {}
            super::audit_turn::EarlierAttempt::SkipRebase => skip_rebase = true,
            super::audit_turn::EarlierAttempt::Stop(next) => return Ok(next),
        }
    } else if hook_problem_any(deps, &worktree.path, hook_req, &hook).is_some() {
        deps.git.rebase(&worktree)?;
    }
    if !skip_rebase
        && !deps.git.is_dirty(&worktree)?
        && let Some(next) =
            guards::rebase_if_gate_infra_drifted(deps, task_id, &worktree, grant, routed)?
    {
        return Ok(next);
    }
    if let Some(problem) = hook_problem_any(deps, &worktree.path, hook_req, &hook) {
        unblock::block_untried(deps, task_id, &problem)?;
        return Ok(Next::Blocked);
    }
    if let Some((target, tier, true)) = resolved {
        let payload = json!({ "tier": tier.as_str(), "reworks": rework_count(&task), "executor": target.executor, "model": target.model, "effort": target.effort });
        deps.emit(EventKind::ImplementerEscalated, task_id, payload)?;
    }

    let provider_kind = routed.map_or_else(|| provider_for(exec), |t| t.provider_kind);
    let accounts: &dyn AccountPool = routed.map_or(&*deps.accounts, |t| &*t.accounts);
    let runner: &dyn AgentRunner = routed.map_or(&*deps.runner, |t| &*t.runner);

    let profile = crate::config::effective_profile(&deps.settings.repo, &worktree.path);
    let prior_diff_stat = if has_impl_runs {
        deps.git.diff_stat(&worktree).ok().flatten()
    } else {
        None
    };
    let prepared = middleware::prepare_prompt(
        deps,
        &task,
        &worktree.branch,
        &worktree.path,
        &profile,
        converged_plan.as_ref(),
        prior_diff_stat.as_deref(),
    );
    let clamped_timeout = match middleware::preflight(
        deps,
        &task,
        budget,
        prepared.text.len(),
        deps.settings.repo.run.run_timeout_secs,
    ) {
        middleware::GuardrailOutcome::Allow { timeout_secs } => timeout_secs,
        middleware::GuardrailOutcome::BudgetExhausted(b) => {
            let mut signal = FailureSignal::empty();
            signal.budget = b;
            return unblock::handle_with(deps, task_id, None, signal, grant, routed);
        }
        middleware::GuardrailOutcome::Block { reason } => {
            unblock::block_untried(deps, task_id, &reason)?;
            return Ok(Next::Blocked);
        }
    };
    let mut run = begin_run_with(
        deps,
        &task,
        &worktree,
        exec,
        provider_kind,
        grant,
        hook_req,
        accounts,
    )?;
    if clamped_timeout > 0 {
        run.request.timeout_secs = clamped_timeout;
    }
    run.request.max_turns = deps.settings.repo.run.max_turns.filter(|&n| n > 0);
    if let Err(err) = snapshot_turn(deps, &task.id, &worktree, &run.request.run_id) {
        let _ = fail_run(deps, &task, &run);
        return Err(err);
    }
    middleware::after_begin_run(deps, &run.request.run_id, &task.id, &prepared);
    let pre_clean_tree = if is_pending_audit_rework(&task)
        && deps.git.has_changes(&worktree)?
        && !deps.git.is_dirty(&worktree)?
    {
        deps.git.worktree_tree_oid(&worktree)?
    } else {
        None
    };
    run.request.prompt = prepared.text;
    let mut outcome = invoke_runner_with(deps, runner, &task, &run)?;
    if let Some(hit) = &outcome.limit_hit {
        // On the pool the grant came from: the routed target's, else `deps.accounts`.
        unblock::report_limit_on(deps, task_id, grant, accounts, hit)?;
    }
    // Before any early return: a run that tampered with its guard is blocked
    // whether it succeeded, failed, or ran into a limit or an infra error.
    if let Some(problem) = hook_problem_any(deps, &worktree.path, hook_req, &hook) {
        unblock::block_untried(deps, task_id, &problem)?;
        return Ok(Next::Blocked);
    }
    if let Some(hit) = &outcome.limit_hit
        && routed.is_some()
    {
        deps.move_to(
            task_id,
            TaskState::Ready,
            None,
            "implementer run hit usage limit",
        )?;
        return unblock::route_limit_hit_on(grant, accounts, hit);
    }
    if let Some(infra) = &outcome.infra {
        return halt_on_infra_with(deps, task_id, grant, accounts, infra);
    }

    if outcome.succeeded() {
        if let Err(error) = deps
            .git
            .commit_all(&worktree, &format!("aaf: {}", task.title))
        {
            return after_commit_failure(deps, task_id, &worktree, outcome, error, grant, routed);
        }
        if let Some(problem) = hook_problem_any(deps, &worktree.path, hook_req, &hook) {
            unblock::block_untried(deps, task_id, &problem)?;
            return Ok(Next::Blocked);
        }
        if guards::block_if_cross_branch_contaminated(deps, &task, &worktree)? {
            return Ok(Next::Blocked);
        }
        if guards::block_if_foreign_task_trailer(deps, &task, &worktree)? {
            return Ok(Next::Blocked);
        }
        let rework_unchanged = pre_clean_tree.as_deref().is_some_and(|pre| {
            deps.git
                .worktree_tree_oid(&worktree)
                .ok()
                .flatten()
                .as_deref()
                == Some(pre)
        });
        if deps.git.has_changes(&worktree)? && !rework_unchanged {
            match deps.gate.run_autofix(&worktree.path) {
                Ok(crate::gate::autofix::AutofixOutcome::Formatted { .. }) => {
                    if let Some(problem) = hook_problem_any(deps, &worktree.path, hook_req, &hook) {
                        unblock::block_untried(deps, task_id, &problem)?;
                        return Ok(Next::Blocked);
                    }
                    if let Err(error) = deps
                        .git
                        .commit_all(&worktree, crate::gate::autofix::AUTOFIX_COMMIT_MSG)
                    {
                        return after_commit_failure(
                            deps, task_id, &worktree, outcome, error, grant, routed,
                        );
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    unblock::block_untried(
                        deps,
                        task_id,
                        &format!("autofix left the worktree in an unknown state: {error}"),
                    )?;
                    return Ok(Next::Blocked);
                }
            }
            deps.move_to(task_id, TaskState::Gating, None, "agent run finished")?;
            return Ok(Next::Gate(GateJob {
                task_id: task_id.to_string(),
                worktree,
                audited: false,
                cached_receipt: None,
            }));
        }
        // A fixed text, so repeated empty runs share one failure digest.
        outcome.log_tail = NO_CHANGE.to_string();
        deps.store
            .append_context_note(task_id, NO_CHANGE, deps.now())?;
        note_no_change_reason(deps, task_id, &outcome.final_text)?;
    }
    let mut signal = FailureSignal::empty();
    signal.outcome = Some(outcome);
    unblock::handle_with(deps, task_id, Some(&worktree), signal, grant, routed)
}

fn is_pending_audit_rework(task: &Task) -> bool {
    task.context_notes
        .iter()
        .rev()
        .find(|n| {
            n.starts_with("post_audit_findings:")
                || n.starts_with("post-gate rejected")
                || n.starts_with("post-gate cross-audit rejected")
                || n.starts_with("audit_rework:")
                || n.starts_with("rework:")
                || n.starts_with("dual-review")
                || n.starts_with("unblock[")
                || n.starts_with("gate_diagnostic:")
        })
        .is_some_and(|n| {
            n.starts_with("post_audit_findings:")
                || n.starts_with("post-gate rejected")
                || n.starts_with("post-gate cross-audit rejected")
                || n.starts_with("audit_rework:")
                || n.starts_with("rework:")
                || n.starts_with("dual-review")
        })
}

fn snapshot_turn(deps: &Deps, task_id: &str, wt: &TaskWorktree, run_id: &str) -> PortResult<()> {
    let now = deps.now();
    let created = deps.git.create_turn_snapshot(wt, run_id, now);
    if let Some((r, oid)) = created.map_err(|e| PortError::Io(e.to_string()))? {
        deps.store
            .record_turn_snapshot(task_id, run_id, &r, &oid, now)?;
    }
    Ok(())
}

fn fail_run(deps: &Deps, task: &Task, run: &OpenRun) -> PortResult<()> {
    end_run(
        deps,
        task,
        run,
        RunStatus::Failed,
        None,
        (0, 0),
        false,
        false,
    )
}

pub(super) fn invoke_runner_with(
    deps: &Deps,
    runner: &dyn AgentRunner,
    task: &Task,
    run: &OpenRun,
) -> PortResult<AgentOutcome> {
    let outcome = match runner.run(&run.request) {
        Ok(outcome) => outcome,
        Err(err) => {
            let tok = runner.take_error_tokens(&run.request.run_id);
            let measured = (tok.0 > 0 || tok.1 > 0) && runner.reports_tokens();
            end_run(
                deps,
                task,
                run,
                RunStatus::Failed,
                None,
                tok,
                measured,
                false,
            )?;
            return Err(err);
        }
    };
    let tok = (outcome.tokens_in, outcome.tokens_out);
    let charge_wall = should_charge_wall(&outcome);
    end_run(
        deps,
        task,
        run,
        status_of(&outcome),
        outcome.exit_code,
        tok,
        runner.reports_tokens(),
        charge_wall,
    )?;
    Ok(outcome)
}
