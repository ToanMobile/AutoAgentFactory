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
/// How long one wait may be put off in all (b177 review 2, P2-1): past it
/// the wake goes ahead and spends a retry, so a base that never moves (a
/// quiet repo, a fetch that keeps failing) ends in a person's block, with
/// its notification, after the RFC-033 retries.
pub(crate) const MAX_HOLD_SECS: i64 = 6 * 3600;

/// Context note that keeps when a task's conflict waits began, so the
/// hold cap counts per task, not per wait (b177 review 3, P3-2).
const SINCE_NOTE: &str = "conflict_wait_since=";

/// When this task's conflict waits began: the note written by its first
/// wait since the last human rework or unblock, else now (noted).
fn waits_began(deps: &Deps, task: &Task) -> PortResult<i64> {
    let start = task
        .context_notes
        .iter()
        .rposition(|n| n.starts_with("rework:") || n.starts_with("unblocked:"))
        .map_or(0, |idx| idx + 1);
    let noted = task.context_notes[start..]
        .iter()
        .rev()
        .find_map(|n| n.strip_prefix(SINCE_NOTE)?.parse::<i64>().ok());
    if let Some(since) = noted {
        return Ok(since);
    }
    let now = deps.now();
    deps.store
        .append_context_note(&task.id, &format!("{SINCE_NOTE}{now}"), now)?;
    Ok(now)
}

/// Blocks `task` to wait for the base to move past the current tip.
pub(crate) fn block_conflict_wait(deps: &Deps, task: &Task, detail: &str) -> PortResult<()> {
    // The base the rebase met: the auto-mode pre-gate rebase uses the local
    // ref without a fetch, so record that ref, not a newer remote one
    // (review 3, P3-1). The hold check fetches before it compares.
    let base = deps.git.base_sha().unwrap_or_default();
    let since = waits_began(deps, task)?;
    let reason = BlockedReason::Infra {
        detail: super::unblock::one_line(
            &format!("{CONFLICT_WAITS_FOR_BASE} base={base} since={since}: {detail}"),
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

/// The base sha and start time a conflict wait recorded, if `detail` is one.
fn waiting_base(detail: &str) -> Option<(&str, i64)> {
    let rest = detail
        .strip_prefix(CONFLICT_WAITS_FOR_BASE)?
        .strip_prefix(" base=")?;
    let (head, _) = rest.split_once(':')?;
    let (base, since) = head.split_once(" since=")?;
    Some((base, since.parse().ok()?))
}

/// Puts off, without spending a retry, every due conflict wait whose base
/// has not moved, for at most [`MAX_HOLD_SECS`] since the wait began. Runs
/// right before `wake_due_blocked_tasks`.
pub(crate) fn hold_unmoved_conflicts(deps: &Deps) -> PortResult<()> {
    let now = deps.now();
    let due: Vec<(Task, String)> = deps
        .store
        .list_tasks(Some(&deps.settings.repo_root), Some(TaskState::Blocked))?
        .into_iter()
        .filter(|t| t.retry_after.is_some_and(|at| at <= now))
        .filter_map(|t| {
            let (base, since) = match &t.blocked_reason {
                Some(BlockedReason::Infra { detail }) => waiting_base(detail)?,
                _ => return None,
            };
            let base = base.to_string();
            (now.saturating_sub(since) < MAX_HOLD_SECS).then_some((t, base))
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
