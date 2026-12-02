//! How a plan debate turn ends when its agent could not answer: a usage
//! limit, an infrastructure failure, or a failed turn (split from
//! `plan_job.rs` to keep it under the repository's file-length rule).

#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) fn handle_limit_or_infra(
    ctx: &TurnCtx<'_>,
    outcome: &AgentOutcome,
) -> PortResult<Option<Next>> {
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

pub(super) fn record_failure(
    ctx: &TurnCtx<'_>,
    run_id: Option<&str>,
    error: &str,
) -> PortResult<Next> {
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
