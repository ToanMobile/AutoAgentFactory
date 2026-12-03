//! b178 G1: the author's plan meets the deterministic checks before any
//! challenger is paid for. A failing plan goes back to its author once, in
//! the same round, with the failed checks; a plan that still names a
//! head-locked path asks the owner about that path instead.

#[allow(clippy::wildcard_imports)]
use super::*;
use crate::plan_debate::structure::{
    SPEC_LOCK_MARKER, deterministic_block_reason, plan_structure_failures,
    spec_lock_owner_question, spec_unauthorized_locked_paths, unauthorized_locked_plan_paths,
};

/// b178 G3: before the first paid author turn, a task whose spec names a
/// head-locked control-plane file its scope does not authorize asks the
/// owner. Asked once: after the owner unblocks it, planning goes ahead (and
/// the plan checks still keep the file out of an unauthorized plan).
pub(super) fn spec_lock_block(deps: &Deps, task: &Task) -> PortResult<Option<Next>> {
    // b179: only a path that is a file in the repo. A directory the spec
    // names for reading (no trailing slash) or a path that does not exist
    // is no locked file to edit; the plan checks and the gate still keep
    // locked files out of the change.
    let root = std::path::Path::new(&deps.settings.repo_root);
    let paths: Vec<String> = spec_unauthorized_locked_paths(task, &deps.settings.repo)
        .into_iter()
        .filter(|p| root.join(p).is_file())
        .collect();
    if paths.is_empty() {
        return Ok(None);
    }
    let asked = deps
        .store
        .events_for_task_by_kinds(&task.id, &[EventKind::TaskStateChanged], u32::MAX)?
        .iter()
        .any(|ev| ev.payload_json.contains(SPEC_LOCK_MARKER));
    if asked {
        return Ok(None);
    }
    let question = spec_lock_owner_question(&task.id, &paths);
    unblock::block_untried(
        deps,
        &task.id,
        &format!("{PLAN_DEBATE_STALLED_PREFIX} {question}"),
    )?;
    Ok(Some(Next::Blocked))
}

/// Re-checks the author's parsed plan; `reprompt` builds the retry prompt
/// from that plan and its failed checks. `Parsed::Ok` carries the plan the
/// challengers should see.
pub(super) fn checked_author_plan(
    ctx: &TurnCtx<'_>,
    run_id: String,
    plan: PlanContract,
    hash: String,
    reprompt: &dyn Fn(&PlanContract, &[String]) -> String,
) -> PortResult<Parsed<(PlanContract, String)>> {
    let cfg = &ctx.deps.settings.repo;
    let (mut run_id, mut plan, mut hash) = (run_id, plan, hash);
    let failed = plan_structure_failures(ctx.task, cfg, &plan);
    if failed.is_empty() {
        return Ok(Parsed::Ok(run_id, (plan, hash)));
    }
    if worker::ensure_budget(ctx.deps, &ctx.task.root_id)?.check() == BudgetCheck::Ok {
        let prompt = format!(
            "Your PlanContract for round {} failed the deterministic checks listed below. \
             Re-emit the complete PlanContract with every one of them fixed.\n\n{}",
            ctx.round,
            reprompt(&plan, &failed)
        );
        match run_and_parse(
            ctx,
            &prompt,
            plan_contract_json_schema(),
            PLAN_AUTHOR_DELTA_MAX_TURNS,
            validate_and_normalize_plan,
        )? {
            Parsed::Ok(id, (p, h)) => (run_id, plan, hash) = (id, p, h),
            Parsed::Exit(next) => return Ok(Parsed::Exit(next)),
        }
    }
    if unauthorized_locked_plan_paths(ctx.task, cfg, &plan).is_empty() {
        return Ok(Parsed::Ok(run_id, (plan, hash)));
    }
    // Only the owner can let an agent edit a head-locked path; a challenger
    // round cannot change that, so none is started.
    let failed = plan_structure_failures(ctx.task, cfg, &plan);
    let reason = deterministic_block_reason(ctx.task, cfg, &plan, &failed);
    emit_plan_generated(ctx.deps, &ctx.task.id, &plan, &hash, Some(&run_id))?;
    unblock::block_untried(
        ctx.deps,
        &ctx.task.id,
        &format!("{PLAN_DEBATE_STALLED_PREFIX} round {}: {reason}", ctx.round),
    )?;
    Ok(Parsed::Exit(Next::Blocked))
}
