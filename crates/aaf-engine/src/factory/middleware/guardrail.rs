//! Hard `before_run` pre-flight guardrails — always runs BEFORE `begin_run_with`
//! so blocked tasks never leave an orphan `Running` row in SQLite.

use aaf_domain::budget::BudgetCheck;
use aaf_domain::event::EventKind;
use aaf_domain::middleware::trailing_no_change_count;
use aaf_domain::task::Task;
use serde_json::json;

use super::super::Deps;
use crate::unblocker::NO_CHANGE_LOG_TAIL;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GuardrailOutcome {
    Allow { timeout_secs: u64 },
    BudgetExhausted(BudgetCheck),
    Block { reason: String },
}

/// Evaluates all hard pre-flight guardrails before starting an implementer run:
/// 1. Root budget check (`ensure_budget().check()`).
/// 2. Hard prompt byte ceiling after compaction (never truncates safety preamble).
/// 3. Consecutive trailing `NO_CHANGE` notes ceiling.
/// 4. Run timeout clamp against `repo.run.run_timeout_secs`.
pub(crate) fn preflight(
    deps: &Deps,
    task: &Task,
    budget_check: BudgetCheck,
    prompt_bytes: usize,
    requested_timeout_secs: u64,
) -> GuardrailOutcome {
    if budget_check != BudgetCheck::Ok {
        return GuardrailOutcome::BudgetExhausted(budget_check);
    }
    let max_bytes = deps.settings.repo.prompt.effective_max_bytes();
    if prompt_bytes > max_bytes {
        let reason = format!(
            "prompt hard ceiling exceeded after compaction ({prompt_bytes} bytes > {max_bytes} bytes)"
        );
        emit_blocked(deps, task, "prompt_max_bytes", &reason);
        return GuardrailOutcome::Block { reason };
    }
    let max_nc = deps.settings.repo.prompt.max_identical_no_change;
    if max_nc > 0 {
        let trailing = trailing_no_change_count(&task.context_notes, NO_CHANGE_LOG_TAIL);
        if trailing >= max_nc {
            let reason = format!(
                "blocked by run guardrail: {trailing} consecutive identical NO_CHANGE runs (limit {max_nc})"
            );
            emit_blocked(deps, task, "consecutive_no_change", &reason);
            return GuardrailOutcome::Block { reason };
        }
    }
    let cfg_cap = deps.settings.repo.run.run_timeout_secs;
    let clamped =
        if cfg_cap > 0 && (requested_timeout_secs == 0 || requested_timeout_secs > cfg_cap) {
            cfg_cap
        } else {
            requested_timeout_secs
        };
    GuardrailOutcome::Allow {
        timeout_secs: clamped,
    }
}

fn emit_blocked(deps: &Deps, task: &Task, rule: &str, reason: &str) {
    let _ = deps.emit(
        EventKind::RunGuardBlocked,
        &task.id,
        json!({ "rule": rule, "reason": reason }),
    );
}
