//! RFC-033: transient infra blocks come back on their own with backoff.

use aaf_domain::blocked::BlockedReason;
use aaf_domain::budget::BudgetCheck;
use aaf_domain::event::EventKind;
use aaf_domain::ports::PortResult;
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::Deps;
use super::unblock::block;

/// Automatic comebacks from an infra block (RFC-033); the store's
/// `wake_due_blocked_tasks` uses the same cap.
pub(crate) use aaf_domain::engine_contracts::INFRA_RETRY_MAX;

/// Wait before infra comeback `attempt + 1`: 60 s doubling, capped at 30 min.
pub(crate) fn infra_backoff_secs(attempt: u32) -> i64 {
    (60_i64 << attempt.min(10)).min(1_800)
}

/// Blocks on upstream infra (RFC-033). While comebacks are left the task is
/// scheduled to return to Ready on its own: no webhook for these
/// intermediate blocks (the event carries `auto_retry_at` so `aaf notify`
/// stays quiet too), no `"unblocked:"` note, no freeze count. The last one
/// is a normal block that tells a person.
pub(crate) fn block_infra(
    deps: &Deps,
    task: &Task,
    reason: &BlockedReason,
    why: &str,
) -> PortResult<()> {
    // Only [`block_inconclusive_audit`] and [`block_machine_failure`] may
    // mark a block that wakes to gating; the same words from an agent's output do not (b168, blind
    // review P2-7).
    if let BlockedReason::Infra { detail } = reason
        && aaf_domain::blocked::wakes_to_gating(detail)
    {
        let reason = BlockedReason::Infra {
            detail: format!("infra: {detail}"),
        };
        return block_infra_marked(deps, task, &reason, why);
    }
    block_infra_marked(deps, task, reason, why)
}

pub(crate) fn block_infra_marked(
    deps: &Deps,
    task: &Task,
    reason: &BlockedReason,
    why: &str,
) -> PortResult<()> {
    let attempt = task.auto_recover_count;
    if attempt >= INFRA_RETRY_MAX {
        let why = format!("{why}; {INFRA_RETRY_MAX} automatic retries used");
        return block(deps, task, reason, "infra", &why, false);
    }
    let now = deps.now();
    let at = now + infra_backoff_secs(attempt);
    deps.store
        .set_state(&task.id, TaskState::Blocked, Some(reason), now)?;
    deps.store
        .set_retry_schedule(&task.id, Some(at), attempt, now)?;
    deps.emit(
        EventKind::TaskStateChanged,
        &task.id,
        json!({
            "to": TaskState::Blocked.as_str(),
            "why": why,
            "auto_retry_at": at,
            "auto_retry": attempt + 1,
        }),
    )
}

/// b177: an error of the machine (a full disk, a held lock, a proof device
/// that stays offline) is the host's, not the task's: an infra block that
/// comes back on its own (a person only after [`INFRA_RETRY_MAX`]). A task
/// stopped while its finished tree was in Gating wakes to Gating, so a
/// comeback never spends an implementer turn on reviewed work. Any other
/// state wakes to Ready (b177 review 2, P3, left as is): in Running the
/// agent turn may not have finished, and a Review task has a PR whose
/// re-gate path is not this one.
pub(crate) fn block_machine_failure(deps: &Deps, task_id: &str, why: &str) -> PortResult<()> {
    // b178: the first full disk pauses the repository, so the next ready
    // tasks are not sent into the same wall one after another.
    let paused = super::disk_pause::pause_on_disk_full(deps, why);
    let task = deps.store.get_task(task_id)?;
    let detail = if task.state == TaskState::Gating {
        format!("{}: {why}", aaf_domain::blocked::REGATE_ON_WAKE)
    } else {
        why.to_string()
    };
    let reason = BlockedReason::Infra {
        detail: super::unblock::one_line(&detail, 300),
    };
    block_infra_marked(deps, &task, &reason, why)?;
    paused
}

/// RFC-032: a cross-audit that still has no verdict after its one retry,
/// on a complete diff, is the auditor's failure, not the implementer's.
/// With budget left, it becomes an infra block that comes back on its own
/// instead of a rework round (which would climb to T3/T4) or a freeze count.
/// When the root budget is already spent, it freezes only that root and blocks
/// for a human without incrementing the global factory freeze counter.
/// Returns `false` (caller keeps its old path) for anything else.
pub(crate) fn block_inconclusive_audit(
    deps: &Deps,
    task: &Task,
    inconclusive: bool,
    diff_truncated: bool,
    detail: &str,
) -> PortResult<bool> {
    if !inconclusive || diff_truncated {
        return Ok(false);
    }
    let mut budget = super::worker::ensure_budget(deps, &task.root_id)?;
    let exceeded_kind = match budget.check() {
        BudgetCheck::Ok => None,
        BudgetCheck::Frozen => Some("root budget already frozen"),
        BudgetCheck::TokensExceeded => Some("root token budget exceeded"),
        BudgetCheck::WallClockExceeded => Some("root wall-clock budget exceeded"),
        BudgetCheck::CyclesExceeded => Some("root unblock cycle budget exceeded"),
    };
    if let Some(kind) = exceeded_kind {
        let why = format!(
            "{kind} (tokens {}/{}, wall {}s/{}s, cycles {}/{}) after inconclusive cross-audit: {detail}",
            budget.tokens_used,
            budget.token_limit,
            budget.wall_secs_used,
            budget.wall_secs_limit,
            budget.cycles_used,
            budget.cycles_limit,
        );
        let reason = BlockedReason::BudgetExceeded {
            detail: super::unblock::one_line(&why, 300),
        };
        if !budget.frozen {
            budget.frozen = true;
            deps.store.put_budget(&budget)?;
            deps.emit(
                EventKind::BudgetFrozen,
                &task.root_id,
                json!({ "root_id": task.root_id, "why": &why }),
            )?;
        }
        block(deps, task, &reason, "budget_frozen", &why, false)?;
        return Ok(true);
    }
    let detail = format!("{}: {detail}", aaf_domain::blocked::AUDIT_NO_VERDICT);
    let reason = BlockedReason::Infra {
        detail: super::unblock::one_line(&detail, 300),
    };
    block_infra_marked(deps, task, &reason, &detail)?;
    Ok(true)
}
