//! Plan Debate turn execution (`Job::PlanTurn`) for Adversarial Dual-Frontier
//! planning (`docs/PLAN_DUAL_FRONTIER.md` §D.2, R3-CONC-2, R3-CONC-4).

use std::path::Path;

use aaf_domain::budget::BudgetCheck;
use aaf_domain::event::EventKind;
use aaf_domain::pipeline::{PlanContract, PlanCritique};
use aaf_domain::ports::{AgentOutcome, PortResult};
use aaf_domain::run::RunStatus;
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::audit_backend::{self, handle_audit_limit};
use super::audit_turn::{outcome_failure_text, reviewer_infra_next_with, try_max_turns_wrap_up};
use super::ports::{Grant, IntegrationGuard};
use super::prompt::{PLAN_EXECUTOR, PromptContext, STEER_PREFIX};
use super::stage_router::{StageTarget, hook_host_executors, is_tier_s_skip_debate};
use super::worker::{self, Next, PlanChallengerPartialOutcome};
use super::{Deps, unblock};
use crate::git::TaskWorktree;
use crate::plan_debate::prompt::{
    build_author_prompt_with_failed_checks, build_challenger_prompt_with_failed_checks,
    build_plan_format_repair_prompt_with_prior,
};
use crate::plan_debate::schema::{
    canonical_plan_hash, format_plan_approved_note, plan_contract_json_schema,
    plan_critique_json_schema, validate_and_normalize_plan, validate_plan_critique,
};
use crate::plan_debate::state::{
    DebateNext, DebateRole, DebateSnapshot, collect_off_plan_paths, evaluate_critique,
    evaluate_critiques, merge_critiques, next_step, replay_debate_state,
};
use crate::plan_debate::{MAX_CONSECUTIVE_TURN_FAILS, PLAN_DEBATE_STALLED_PREFIX};

/// Prefix used when a converged plan awaits explicit human approval.
pub const PLAN_APPROVAL_PREFIX: &str = "plan approval required:";
const PLAN_AUTHOR_R1_MAX_TURNS: u32 = 22;
const PLAN_AUTHOR_DELTA_MAX_TURNS: u32 = 12;
const PLAN_CHALLENGER_R1_MAX_TURNS: u32 = 24;
const PLAN_CHALLENGER_DELTA_MAX_TURNS: u32 = 14;
const PLAN_REPAIR_WITH_PRIOR_MAX_TURNS: u32 = 2;
const DEBATE_KINDS: &[EventKind] = &[
    EventKind::PlanDebateTurn,
    EventKind::PlanConverged,
    EventKind::TaskStateChanged,
    EventKind::ReworkRequested,
];

pub(super) struct TurnCtx<'a> {
    pub(super) deps: &'a Deps,
    pub(super) target: &'a StageTarget,
    pub(super) task: &'a Task,
    pub(super) tree: &'a TaskWorktree,
    pub(super) grant: &'a Grant,
    pub(super) round: u32,
    pub(super) role: &'static str,
    pub(super) prior_fails: u32,
    pub(super) fallback_plan: Option<(&'a PlanContract, &'a str)>,
}

enum Parsed<T> {
    Ok(String, T),
    Exit(Next),
}

fn steering_notes(task: &Task) -> Vec<String> {
    task.context_notes
        .iter()
        .filter_map(|n| n.strip_prefix(STEER_PREFIX).map(str::trim))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn partial_turn_failed(challenger_id: &str, run_id: Option<String>, error: String) -> Next {
    Next::PlanChallengerPartial {
        challenger_id: challenger_id.to_string(),
        outcome: PlanChallengerPartialOutcome::TurnFailed { run_id, error },
    }
}

pub(crate) fn load_snapshot(deps: &Deps, task_id: &str) -> PortResult<DebateSnapshot> {
    let events = deps
        .store
        .events_for_task_by_kinds(task_id, DEBATE_KINDS, u32::MAX)?;
    Ok(replay_debate_state(&events))
}

/// Returns the latest converged `(PlanContract, hash)` in the active epoch.
pub(crate) fn latest_converged_plan(
    deps: &Deps,
    task_id: &str,
) -> PortResult<Option<(PlanContract, String)>> {
    Ok(load_snapshot(deps, task_id)?.converged)
}

/// Computes the next Plan Debate step for a `Ready` task, or `Ok(None)` when
/// debate is disabled or Tier-S skipped.
pub(crate) fn next_debate_step_for_task(
    deps: &Deps,
    task: &Task,
) -> PortResult<Option<DebateNext>> {
    if !deps.settings.repo.pipeline.plan_debate || is_tier_s_skip_debate(task, &deps.settings.repo)
    {
        return Ok(None);
    }
    let snap = load_snapshot(deps, &task.id)?;
    if let Some((plan, plan_hash)) = snap.converged {
        return Ok(Some(DebateNext::Converged {
            plan: Box::new(plan),
            plan_hash,
        }));
    }
    Ok(Some(next_step(
        &snap,
        deps.settings.repo.pipeline.max_plan_rounds,
    )))
}

/// Runs one Plan Debate turn on an isolated clean base worktree in read-only mode.
/// Upholds R3-CONC-2 (`Ready -> Running -> Ready`) and R3-CONC-4 (uses only
/// `target.accounts` and `block_untried`, never `deps.accounts` or `unblock::handle`).
pub(crate) fn run_plan_turn(
    deps: &Deps,
    target: &StageTarget,
    task_id: &str,
    role: DebateRole,
    round: u32,
    grant: &Grant,
) -> PortResult<Next> {
    let clean = IntegrationGuard::acquire(&*deps.git, &[])?;
    run_plan_turn_in(
        deps,
        target,
        task_id,
        role,
        round,
        grant,
        &clean.integration().tree,
    )
}

fn run_plan_turn_in(
    deps: &Deps,
    target: &StageTarget,
    task_id: &str,
    role: DebateRole,
    round: u32,
    grant: &Grant,
    tree: &TaskWorktree,
) -> PortResult<Next> {
    let task = deps.store.get_task(task_id)?;
    let snap = load_snapshot(deps, task_id)?;
    let root = &tree.path;
    let hook_execs = hook_host_executors(&target.executor, &target.executor_cmd);
    if let Some(problem) = worker::hook_problem_any(deps, root, target.hook_required, &hook_execs) {
        unblock::block_untried(deps, task_id, &problem)?;
        return Ok(Next::Blocked);
    }
    let profile = crate::config::effective_profile(&deps.settings.repo, root);
    let repo_memory = super::prompt::load_repo_memory(root);
    let repo_ctx = PromptContext {
        repo_root: root,
        profile: &profile,
        proof_required: deps.settings.repo.proof.required,
        repo_memory: repo_memory.as_ref().map(|(body, _)| body.as_str()),
    };
    let steering = steering_notes(&task);
    let prev_pair = snap.latest_plan.as_ref().map(|p| {
        let h = snap
            .latest_plan_hash
            .clone()
            .unwrap_or_else(|| canonical_plan_hash(p));
        (p, h)
    });
    let ctx = TurnCtx {
        deps,
        target,
        task: &task,
        tree,
        grant,
        round,
        role: match role {
            DebateRole::Author => "author",
            DebateRole::Challenger => "challenger",
        },
        prior_fails: snap.consecutive_fails,
        fallback_plan: prev_pair.as_ref().map(|(p, h)| (*p, h.as_str())),
    };
    match role {
        DebateRole::Author => {
            let prompt = build_author_prompt_with_failed_checks(
                &task,
                round,
                snap.latest_plan.as_ref(),
                snap.latest_critique.as_ref(),
                &snap.open_issues,
                &snap.failed_checks,
                &steering,
                &repo_ctx,
            );
            let max_turns = if round >= 2 && snap.latest_plan.is_some() {
                PLAN_AUTHOR_DELTA_MAX_TURNS
            } else {
                PLAN_AUTHOR_R1_MAX_TURNS
            };
            let (run_id, (plan, hash)) = match run_and_parse(
                &ctx,
                &prompt,
                plan_contract_json_schema(),
                max_turns,
                validate_and_normalize_plan,
            )? {
                Parsed::Ok(id, val) => (id, val),
                Parsed::Exit(next) => return Ok(next),
            };
            let payload = json!({
                "round": round, "role": "author", "ok": true, "summary": plan.summary,
                "plan_contract_hash": hash, "plan_contract": plan, "run_id": run_id,
            });
            deps.emit(EventKind::PlanDebateTurn, task_id, payload)?;
            deps.move_to(
                task_id,
                TaskState::Ready,
                None,
                &format!("plan debate author round {round} finished"),
            )?;
            Ok(Next::Ready)
        }
        DebateRole::Challenger => {
            let Some((plan, hash)) = prev_pair.as_ref() else {
                return record_failure(&ctx, None, "challenger requires a prior author plan");
            };
            let prompt = build_challenger_prompt_with_failed_checks(
                &task,
                round,
                plan,
                &snap.open_issues,
                &snap.failed_checks,
                &steering,
                &repo_ctx,
            );
            let max_turns = if round >= 2 {
                PLAN_CHALLENGER_DELTA_MAX_TURNS
            } else {
                PLAN_CHALLENGER_R1_MAX_TURNS
            };
            let (run_id, critique) = match run_and_parse(
                &ctx,
                &prompt,
                plan_critique_json_schema(),
                max_turns,
                validate_plan_critique,
            )? {
                Parsed::Ok(id, val) => (id, val),
                Parsed::Exit(next) => return Ok(next),
            };
            finish_challenger(&ctx, root, &run_id, plan, hash, &critique, &snap)
        }
    }
}

fn next_repair_attempt<'s>(
    role: &str,
    base_prompt: &str,
    schema: &'s str,
    initial_max_turns: u32,
    err: &str,
    final_text: &str,
) -> (String, &'s str, u32) {
    if final_text.trim().is_empty() {
        let repair = build_plan_format_repair_prompt_with_prior(role, err, final_text, "");
        (format!("{base_prompt}\n\n{repair}"), "", initial_max_turns)
    } else {
        let prompt = build_plan_format_repair_prompt_with_prior(role, err, final_text, schema);
        (prompt, schema, PLAN_REPAIR_WITH_PRIOR_MAX_TURNS)
    }
}

fn run_and_parse<T>(
    ctx: &TurnCtx<'_>,
    base_prompt: &str,
    schema: &str,
    initial_max_turns: u32,
    parse: fn(&str) -> Result<T, String>,
) -> PortResult<Parsed<T>> {
    let mut prompt = base_prompt.to_string();
    let mut active_schema = schema;
    let mut max_turns = initial_max_turns;
    for attempt in 0..2u8 {
        let (run_id, outcome) = execute_runner(ctx, prompt, active_schema, max_turns)?;
        if let Some(next) = handle_limit_or_infra(ctx, &outcome)? {
            return Ok(Parsed::Exit(next));
        }
        if !outcome.succeeded() {
            if let Some(wrap) = try_max_turns_wrap_up(
                ctx.deps,
                &ctx.task.root_id,
                attempt,
                &outcome,
                ctx.role,
                base_prompt,
            )? {
                (prompt, active_schema, max_turns) =
                    (wrap, schema, PLAN_REPAIR_WITH_PRIOR_MAX_TURNS);
                continue;
            }
            let err = outcome_failure_text(&outcome, "plan debate turn");
            return Ok(Parsed::Exit(record_failure(ctx, Some(&run_id), &err)?));
        }
        match parse(&outcome.final_text) {
            Ok(val) => return Ok(Parsed::Ok(run_id, val)),
            Err(err)
                if attempt == 0
                    && worker::ensure_budget(ctx.deps, &ctx.task.root_id)?.check()
                        == BudgetCheck::Ok =>
            {
                (prompt, active_schema, max_turns) = next_repair_attempt(
                    ctx.role,
                    base_prompt,
                    schema,
                    initial_max_turns,
                    &err,
                    &outcome.final_text,
                );
            }
            Err(err) => return Ok(Parsed::Exit(record_failure(ctx, Some(&run_id), &err)?)),
        }
    }
    Ok(Parsed::Exit(record_failure(ctx, None, "repair exhausted")?))
}

fn finish_challenger(
    ctx: &TurnCtx<'_>,
    root: &Path,
    run_id: &str,
    plan: &PlanContract,
    hash: &str,
    critique: &PlanCritique,
    snap: &DebateSnapshot,
) -> PortResult<Next> {
    let eval = evaluate_critique(
        ctx.task,
        root,
        &ctx.deps.settings.repo,
        ctx.round,
        plan,
        critique,
        &snap.open_issues,
        &snap.round_issue_sets,
    );
    finish_challenger_eval(
        ctx.deps,
        &ctx.task.id,
        ctx.round,
        run_id,
        plan,
        hash,
        critique,
        &eval,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_challenger_eval(
    deps: &Deps,
    task_id: &str,
    round: u32,
    run_id: &str,
    plan: &PlanContract,
    hash: &str,
    critique: &PlanCritique,
    eval: &crate::plan_debate::state::CritiqueEvaluation,
    challenger_meta: Option<serde_json::Value>,
) -> PortResult<Next> {
    let issue_set: Vec<(String, String)> = eval.issue_set.iter().cloned().collect();
    let mut turn_payload = json!({
        "round": round, "role": "challenger", "ok": true, "verdict": critique.verdict,
        "converged": eval.converged, "stalled": eval.stalled,
        "stall_reason": eval.stall_reason,
        "open_count": eval.open_issues.len(), "open_issues": eval.open_issues,
        "issue_set": issue_set, "dropped_locations": eval.dropped_locations,
        "failed_checks": eval.failed_checks, "critique": critique, "run_id": run_id,
    });
    if let (Some(meta), Some(obj)) = (challenger_meta, turn_payload.as_object_mut()) {
        obj.insert("challengers".to_string(), meta);
    }
    deps.emit(EventKind::PlanDebateTurn, task_id, turn_payload)?;
    if eval.converged {
        let conv = json!({
            "summary": plan.summary, "plan_contract_hash": hash, "plan_contract": plan,
            "run_id": run_id, "round": round,
        });
        deps.emit(EventKind::PlanConverged, task_id, conv)?;
        if deps.settings.repo.pipeline.require_plan_approval {
            emit_plan_generated(deps, task_id, plan, hash, Some(run_id))?;
            let why = format!(
                "{PLAN_APPROVAL_PREFIX} {}",
                unblock::one_line(&plan.summary, 200)
            );
            unblock::block_untried(deps, task_id, &why)?;
            return Ok(Next::Blocked);
        }
        let note = format_plan_approved_note(&plan.summary, hash);
        deps.store.append_context_note(task_id, &note, deps.now())?;
        deps.move_to(
            task_id,
            TaskState::Ready,
            None,
            &format!("plan debate converged at round {round}"),
        )?;
        return Ok(Next::Ready);
    }
    if eval.needs_human || eval.stalled {
        emit_plan_generated(deps, task_id, plan, hash, Some(run_id))?;
        let reason = eval
            .needs_human_reason
            .as_deref()
            .or(eval.stall_reason.as_deref())
            .unwrap_or("stalled without convergence");
        unblock::block_untried(
            deps,
            task_id,
            &format!("{PLAN_DEBATE_STALLED_PREFIX} {reason}"),
        )?;
        return Ok(Next::Blocked);
    }
    deps.move_to(
        task_id,
        TaskState::Ready,
        None,
        &format!("plan debate challenger round {round} requested revisions"),
    )?;
    Ok(Next::Ready)
}

/// Runs one sibling Challenger turn in parallel Tri-Party Plan Debate without
/// mutating `TaskState` (the scheduler coordinator owns state transitions once
/// all parallel siblings join).
pub(crate) fn run_parallel_challenger_turn(
    deps: &Deps,
    target: &StageTarget,
    task_id: &str,
    challenger_id: &str,
    round: u32,
    grant: &Grant,
) -> PortResult<Next> {
    let clean = IntegrationGuard::acquire(&*deps.git, &[])?;
    let tree = &clean.integration().tree;
    let task = deps.store.get_task(task_id)?;
    let snap = load_snapshot(deps, task_id)?;
    let root = &tree.path;
    let hook_execs = hook_host_executors(&target.executor, &target.executor_cmd);
    if let Some(problem) = worker::hook_problem_any(deps, root, target.hook_required, &hook_execs) {
        unblock::block_untried(deps, task_id, &problem)?;
        return Ok(Next::Blocked);
    }
    let Some(plan) = snap.latest_plan.as_ref() else {
        return Ok(partial_turn_failed(
            challenger_id,
            None,
            "challenger requires a prior author plan".to_string(),
        ));
    };
    let profile = crate::config::effective_profile(&deps.settings.repo, root);
    let repo_memory = super::prompt::load_repo_memory(root);
    let repo_ctx = PromptContext {
        repo_root: root,
        profile: &profile,
        proof_required: deps.settings.repo.proof.required,
        repo_memory: repo_memory.as_ref().map(|(body, _)| body.as_str()),
    };
    let steering = steering_notes(&task);
    let base_prompt = build_challenger_prompt_with_failed_checks(
        &task,
        round,
        plan,
        &snap.open_issues,
        &snap.failed_checks,
        &steering,
        &repo_ctx,
    );
    let initial_max_turns = if round >= 2 {
        PLAN_CHALLENGER_DELTA_MAX_TURNS
    } else {
        PLAN_CHALLENGER_R1_MAX_TURNS
    };
    let schema = plan_critique_json_schema();
    let ctx = TurnCtx {
        deps,
        target,
        task: &task,
        tree,
        grant,
        round,
        role: "challenger",
        prior_fails: snap.consecutive_fails,
        fallback_plan: None,
    };
    let mut prompt = base_prompt.clone();
    let mut active_schema = schema;
    let mut max_turns = initial_max_turns;
    for attempt in 0..2u8 {
        let (run_id, outcome) = execute_runner(&ctx, prompt, active_schema, max_turns)?;
        if let Some(hit) = &outcome.limit_hit {
            return handle_audit_limit(deps, &*target.accounts, task_id, grant, hit);
        }
        if let Some(infra) = &outcome.infra {
            return reviewer_infra_next_with(deps, task_id, grant, &*target.accounts, infra);
        }
        if !outcome.succeeded() {
            if let Some(wrap) = try_max_turns_wrap_up(
                deps,
                &task.root_id,
                attempt,
                &outcome,
                "CHALLENGER",
                &base_prompt,
            )? {
                (prompt, active_schema, max_turns) =
                    (wrap, schema, PLAN_REPAIR_WITH_PRIOR_MAX_TURNS);
                continue;
            }
            return Ok(partial_turn_failed(
                challenger_id,
                Some(run_id),
                outcome_failure_text(&outcome, "plan debate turn"),
            ));
        }
        match validate_plan_critique(&outcome.final_text) {
            Ok(critique) => {
                return Ok(Next::PlanChallengerPartial {
                    challenger_id: challenger_id.to_string(),
                    outcome: PlanChallengerPartialOutcome::Critique {
                        run_id,
                        critique: Box::new(critique),
                    },
                });
            }
            Err(err)
                if attempt == 0
                    && worker::ensure_budget(deps, &task.root_id)?.check() == BudgetCheck::Ok =>
            {
                (prompt, active_schema, max_turns) = next_repair_attempt(
                    "challenger",
                    &base_prompt,
                    schema,
                    initial_max_turns,
                    &err,
                    &outcome.final_text,
                );
            }
            Err(err) => return Ok(partial_turn_failed(challenger_id, Some(run_id), err)),
        }
    }
    Ok(partial_turn_failed(
        challenger_id,
        None,
        "repair exhausted".to_string(),
    ))
}

/// Aggregates all parallel Challenger outcomes for `round` on the scheduler
/// thread, deduplicating P0/P1 findings and requiring unanimous convergence.
pub(crate) fn finalize_parallel_challengers(
    deps: &Deps,
    task_id: &str,
    round: u32,
    plan: &PlanContract,
    hash: &str,
    critiques: &[(String, String, PlanCritique)],
    failed_errors: &[(String, Option<String>, String)],
) -> PortResult<Next> {
    let task = deps.store.get_task(task_id)?;
    let snap = load_snapshot(deps, task_id)?;
    if let Some((cid, run_id, error)) = failed_errors.first() {
        let combined = failed_errors
            .iter()
            .map(|(id, _, e)| format!("[{id}] {}", unblock::one_line(e, 140)))
            .collect::<Vec<_>>()
            .join("; ");
        let clean = unblock::one_line(&combined, 300);
        deps.emit(
            EventKind::PlanDebateTurn,
            task_id,
            json!({
                "round": round, "role": "challenger", "challenger_id": cid,
                "ok": false, "error": clean, "run_id": run_id,
            }),
        )?;
        let fails = snap.consecutive_fails.saturating_add(1);
        if fails >= MAX_CONSECUTIVE_TURN_FAILS {
            emit_plan_generated(deps, task_id, plan, hash, run_id.as_deref())?;
            let why = format!(
                "{PLAN_DEBATE_STALLED_PREFIX} {fails} consecutive plan debate turn failures (challenger round {round}: {clean})"
            );
            unblock::block_untried(deps, task_id, &why)?;
            return Ok(Next::Blocked);
        }
        let why = format!(
            "plan debate challenger {cid} round {round} failed ({}); retrying",
            unblock::one_line(error, 120)
        );
        deps.move_to(task_id, TaskState::Ready, None, &why)?;
        return Ok(Next::Ready);
    }
    let pairs: Vec<(&str, &PlanCritique)> = critiques
        .iter()
        .map(|(cid, _, c)| (cid.as_str(), c))
        .collect();
    let off_plan_paths = collect_off_plan_paths(plan, &pairs);
    let repo_root_path = Path::new(&deps.settings.repo_root);
    let clean_guard = if off_plan_paths.is_empty()
        || (repo_root_path.join(".git").exists()
            && deps.git.base_sha().is_ok_and(|base_sha| {
                let mut args = vec![
                    "-c",
                    "core.quotePath=false",
                    "ls-tree",
                    "-z",
                    "--name-only",
                    base_sha.as_str(),
                    "--",
                ];
                args.extend(off_plan_paths.iter().map(String::as_str));
                aaf_fp::git(repo_root_path, &args, &[], crate::gate::GIT_TIMEOUT).is_ok_and(|out| {
                    let in_base: std::collections::HashSet<&str> =
                        out.split('\0').filter(|s| !s.is_empty()).collect();
                    off_plan_paths
                        .iter()
                        .all(|p| in_base.contains(p.as_str()) == repo_root_path.join(p).exists())
                })
            })) {
        None
    } else {
        Some(IntegrationGuard::acquire(&*deps.git, &[])?)
    };
    let root = clean_guard
        .as_ref()
        .map_or(repo_root_path, |g| &g.integration().tree.path);
    let eval = evaluate_critiques(
        &task,
        root,
        &deps.settings.repo,
        round,
        plan,
        &pairs,
        &snap.open_issues,
        &snap.round_issue_sets,
    );
    let merged = merge_critiques(&pairs, &eval.open_issues);
    let primary_run_id = critiques
        .first()
        .map(|(_, rid, _)| rid.as_str())
        .unwrap_or("");
    let meta = json!(
        critiques
            .iter()
            .map(|(cid, rid, c)| json!({
                "id": cid, "run_id": rid, "verdict": c.verdict,
                "issues_count": c.issues.len(),
            }))
            .collect::<Vec<_>>()
    );
    finish_challenger_eval(
        deps,
        task_id,
        round,
        primary_run_id,
        plan,
        hash,
        &merged,
        &eval,
        Some(meta),
    )
}

fn emit_plan_generated(
    deps: &Deps,
    task_id: &str,
    plan: &PlanContract,
    hash: &str,
    run_id: Option<&str>,
) -> PortResult<()> {
    deps.emit(
        EventKind::PlanGenerated,
        task_id,
        json!({ "summary": plan.summary, "plan_contract_hash": hash, "plan_contract": plan, "run_id": run_id }),
    )
}

pub(super) fn execute_runner(
    ctx: &TurnCtx<'_>,
    prompt: String,
    schema: &str,
    max_turns: u32,
) -> PortResult<(String, AgentOutcome)> {
    let mut run = worker::begin_run_with(
        ctx.deps,
        ctx.task,
        ctx.tree,
        PLAN_EXECUTOR,
        ctx.target.provider_kind,
        ctx.grant,
        ctx.target.hook_required,
        &*ctx.target.accounts,
    )?;
    run.request.sandbox.read_only = true;
    run.request.prompt = prompt;
    run.request.json_schema = (!schema.trim().is_empty()).then(|| schema.to_string());
    run.request.max_turns = Some(max_turns);
    let outcome = match ctx.target.runner.run(&run.request) {
        Ok(o) => o,
        Err(err) => {
            let tok = ctx.target.runner.take_error_tokens(&run.request.run_id);
            let measured = (tok.0 > 0 || tok.1 > 0) && ctx.target.runner.reports_tokens();
            worker::end_run(
                ctx.deps,
                ctx.task,
                &run,
                RunStatus::Failed,
                None,
                tok,
                measured,
                false,
            )?;
            return Err(err);
        }
    };
    let charge_wall = worker::should_charge_wall(&outcome);
    worker::end_run(
        ctx.deps,
        ctx.task,
        &run,
        worker::status_of(&outcome),
        outcome.exit_code,
        (outcome.tokens_in, outcome.tokens_out),
        ctx.target.runner.reports_tokens(),
        charge_wall,
    )?;
    Ok((run.request.run_id, outcome))
}

fn handle_limit_or_infra(ctx: &TurnCtx<'_>, outcome: &AgentOutcome) -> PortResult<Option<Next>> {
    if let Some(hit) = &outcome.limit_hit {
        let pool = &*ctx.target.accounts;
        audit_backend::report_audit_limit(ctx.deps, pool, &ctx.task.id, ctx.grant, hit)?;
        ctx.deps.move_to(
            &ctx.task.id,
            TaskState::Ready,
            None,
            "plan debate turn hit usage limit",
        )?;
        return Ok(Some(audit_backend::route_audit_limit(
            pool, ctx.grant, hit,
        )?));
    }
    if let Some(infra) = &outcome.infra {
        if ctx.role == "challenger" {
            // R22 (agy P2): a lone challenger that cannot work parks its own
            // task, as parallel challengers and reviewers do (plan v2 item 2).
            ctx.deps.move_to(
                &ctx.task.id,
                TaskState::Ready,
                None,
                "plan challenger CLI failed; not counted as an attempt",
            )?;
            return Ok(Some(reviewer_infra_next_with(
                ctx.deps,
                &ctx.task.id,
                ctx.grant,
                &*ctx.target.accounts,
                infra,
            )?));
        }
        return Ok(Some(worker::halt_on_infra_with(
            ctx.deps,
            &ctx.task.id,
            ctx.grant,
            &*ctx.target.accounts,
            infra,
        )?));
    }
    Ok(None)
}

fn record_failure(ctx: &TurnCtx<'_>, run_id: Option<&str>, error: &str) -> PortResult<Next> {
    let clean = unblock::one_line(error, 300);
    ctx.deps.emit(
        EventKind::PlanDebateTurn,
        &ctx.task.id,
        json!({ "round": ctx.round, "role": ctx.role, "ok": false, "error": clean, "run_id": run_id }),
    )?;
    let fails = ctx.prior_fails.saturating_add(1);
    if fails >= MAX_CONSECUTIVE_TURN_FAILS {
        if let Some((plan, hash)) = ctx.fallback_plan {
            emit_plan_generated(ctx.deps, &ctx.task.id, plan, hash, run_id)?;
        }
        let why = format!(
            "{PLAN_DEBATE_STALLED_PREFIX} {fails} consecutive plan debate turn failures ({} round {}: {clean})",
            ctx.role, ctx.round
        );
        unblock::block_untried(ctx.deps, &ctx.task.id, &why)?;
        return Ok(Next::Blocked);
    }
    let why = format!(
        "plan debate {} round {} failed; retrying",
        ctx.role, ctx.round
    );
    ctx.deps
        .move_to(&ctx.task.id, TaskState::Ready, None, &why)?;
    Ok(Next::Ready)
}
