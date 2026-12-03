//! b177: a merge conflict that a rebase and a fresh attempt did not fix.
//!
//! Splitting the task cannot resolve it and rebasing again at once meets the
//! same base. The task waits as an infra block (RFC-033 backoff, no freeze
//! count) that records the base it conflicted with; it wakes to Gating,
//! whose pre-gate rebase runs with no agent turn, and only after the base
//! moved: a due wait on an unmoved base is put off without spending a retry.

use aaf_domain::blocked::{BlockedReason, CONFLICT_WAITS_FOR_BASE};
use aaf_domain::event::EventKind;
use aaf_domain::ports::PortResult;
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::Deps;

/// How long a due wait on an unmoved base is put off.
pub(crate) const UNMOVED_RECHECK_SECS: i64 = 300;

/// Blocks `task` to wait for the base to move past the current tip.
pub(crate) fn block_conflict_wait(deps: &Deps, task: &Task, detail: &str) -> PortResult<()> {
    let base = deps.git.base_sha().unwrap_or_default();
    let reason = BlockedReason::Infra {
        detail: super::unblock::one_line(
            &format!("{CONFLICT_WAITS_FOR_BASE} base={base}: {detail}"),
            300,
        ),
    };
    // The refused-merge record makes the woken gate rebase first in every
    // land mode (`merge_retry::retry_conflict_pending`).
    deps.emit(
        EventKind::MergeResult,
        &task.id,
        json!({ "merged": false, "code": "merge_conflict", "conflict_wait": true }),
    )?;
    super::infra_retry::block_infra_marked(deps, task, &reason, detail)
}

/// The base sha a conflict wait recorded, if `detail` is one.
fn waiting_base(detail: &str) -> Option<&str> {
    detail
        .strip_prefix(CONFLICT_WAITS_FOR_BASE)?
        .strip_prefix(" base=")?
        .split(':')
        .next()
}

/// Puts off, without spending a retry, every due conflict wait whose base
/// has not moved. Runs right before `wake_due_blocked_tasks`.
pub(crate) fn hold_unmoved_conflicts(deps: &Deps) -> PortResult<()> {
    let now = deps.now();
    let due: Vec<(Task, String)> = deps
        .store
        .list_tasks(Some(&deps.settings.repo_root), Some(TaskState::Blocked))?
        .into_iter()
        .filter(|t| t.retry_after.is_some_and(|at| at <= now))
        .filter_map(|t| {
            let base = match &t.blocked_reason {
                Some(BlockedReason::Infra { detail }) => waiting_base(detail)?.to_string(),
                _ => return None,
            };
            Some((t, base))
        })
        .collect();
    if due.is_empty() {
        return Ok(());
    }
    if let Err(err) = deps.git.fetch_base() {
        eprintln!("aaf: fetch before checking conflict waits: {err}");
    }
    let Ok(current) = deps.git.base_sha() else {
        return Ok(());
    };
    for (task, base) in due {
        if base == current {
            deps.store.set_retry_schedule(
                &task.id,
                Some(now + UNMOVED_RECHECK_SECS),
                task.auto_recover_count,
                now,
            )?;
        }
    }
    Ok(())
}
