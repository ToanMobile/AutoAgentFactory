//! Runs the unblocker ladder for a failed step and executes its decision.
//! The ladder (`crate::unblocker`) only decides; everything it decides is
//! carried out here.

use aaf_domain::blocked::{BlockedReason, SubtaskPlan, UnblockAction};
use aaf_domain::budget::BudgetCheck;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::ports::{AgentRunner, LimitHit, PortResult};
use aaf_domain::task::{ImmutableSpec, Task, TaskState};
use serde_json::json;

use super::adapters::provider_for;
use super::audit_turn::InfraWatch;
use super::ports::{AccountPool, Grant};
use super::stage_router::StageTarget;
use super::worker::{GateJob, Job, Next, ensure_budget, halt_on_infra_with, hook_problem_any};
use super::{Deps, Store};
use crate::git::TaskWorktree;
use crate::git::worktree::validate_task_id;
use crate::unblocker::{FailureSignal, Ladder, QuotaRoute, failure_digest};
use crate::webhook::WebhookEvent;

mod audit_rework;
mod chain_backfill;
pub(crate) use chain_backfill::backfill_split_edges;
pub(super) mod proposer;
#[cfg(test)]
pub(crate) use audit_rework::{audit_fails_since_reset, is_auto_replan_event};
pub(crate) use audit_rework::{
    format_sanitized_audit_findings, handle_audit_failure, sanitize_untrusted_close_tag,
};
use proposer::LazyProposer;

/// Records an account rate-limit cooldown on `accounts` and emits `AccountCooldown`.
pub(super) fn report_limit_on(
    deps: &Deps,
    task_id: &str,
    grant: &Grant,
    accounts: &dyn AccountPool,
    hit: &LimitHit,
) -> PortResult<()> {
    if let Some(account) = grant.account_id() {
        accounts.report_limit(account, hit)?;
        deps.emit(
            EventKind::AccountCooldown,
            task_id,
            json!({
                "account": account,
                "reset_at": hit.reset_at,
                "raw": one_line(&hit.raw, 300),
            }),
        )?;
    }
    Ok(())
}

/// Decides whether another account on `accounts` may take over after a limit
/// hit or whether the task must wait for cooldown.
pub(super) fn route_limit_hit_on(
    grant: &Grant,
    accounts: &dyn AccountPool,
    hit: &LimitHit,
) -> PortResult<Next> {
    let wait = Ok(Next::Wait {
        until: hit.reset_at,
    });
    if grant.account_id().is_none() {
        return wait;
    }
    match accounts.after_limit()? {
        Some(QuotaRoute::Switch) => Ok(Next::Switch),
        None if accounts.provider_account_count()? > 1 => Ok(Next::Switch),
        Some(QuotaRoute::Wait) | None => wait,
    }
}

/// A rebase that conflicts sends the failure through the ladder again; the
/// second pass finds T2 already tried, so this bound is never the stop.
const MAX_LADDER_PASSES: usize = 3;
const SUMMARY_MAX_CHARS: usize = 500;

/// 32 hex characters, unique per call: run ids, webhook event ids and
/// integration-tree names. Not a secret; it only has to never repeat, across
/// processes too, which the pid, the time and the counter give. The
/// OS-seeded hasher adds spread without a random-number dependency.
pub(crate) fn unique_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seed = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let material = format!("{}:{nanos}:{count}:{seed}", std::process::id());
    let mut id = aaf_fp::sha256_hex(material.as_bytes());
    id.truncate(32);
    id
}

pub(crate) fn one_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(max_chars).collect()
}

pub(crate) fn ladder(deps: &Deps) -> Ladder<'_> {
    let s: &dyn Store = &*deps.store;
    Ladder::new(s, s, s, s, &*deps.clock, &deps.settings.repo.unblocker)
}

pub(crate) fn is_ladder_reset_event(event: &FactoryEvent) -> bool {
    crate::db::is_ladder_reset_event(event)
}

/// Consecutive earlier unblock steps of the task with this digest.
fn prior_same(deps: &Deps, task_id: &str, digest: &str) -> PortResult<u32> {
    let mut count = 0;
    let kinds = [
        EventKind::UnblockStep,
        EventKind::TaskStateChanged,
        EventKind::ReworkRequested,
    ];
    for event in deps
        .store
        .events_for_task_by_kinds(task_id, &kinds, u32::MAX)?
    {
        if (event.kind == EventKind::ReworkRequested && !audit_rework::is_auto_replan_event(&event))
            || is_ladder_reset_event(&event)
        {
            break;
        }
        if event.kind != EventKind::UnblockStep {
            continue;
        }
        let same = serde_json::from_str::<serde_json::Value>(&event.payload_json)
            .ok()
            .is_some_and(|p| p["digest"].as_str() == Some(digest));
        if !same {
            break;
        }
        count += 1;
    }
    Ok(count)
}

/// True when a human unblock event is newer than any `UnblockStep` or
/// `ReworkRequested` event while stale `unblock[` markers remain after the
/// latest `rework:`/`unblocked:` note.
fn has_unrecorded_human_unblock(deps: &Deps, task: &Task) -> PortResult<bool> {
    let notes = &task.context_notes;
    let start = notes
        .iter()
        .rposition(|n| n.starts_with("rework:") || n.starts_with("unblocked:"))
        .map_or(0, |idx| idx + 1);
    if !notes[start..].iter().any(|n| n.starts_with("unblock[")) {
        return Ok(false);
    }
    let kinds = [
        EventKind::UnblockStep,
        EventKind::TaskStateChanged,
        EventKind::ReworkRequested,
    ];
    for event in deps
        .store
        .events_for_task_by_kinds(&task.id, &kinds, u32::MAX)?
    {
        if is_ladder_reset_event(&event) {
            return Ok(true);
        }
        if event.kind == EventKind::UnblockStep
            || (event.kind == EventKind::ReworkRequested
                && !audit_rework::is_auto_replan_event(&event))
        {
            return Ok(false);
        }
    }
    Ok(false)
}

/// Classifies the failure, asks the ladder and carries out its decision.
#[allow(dead_code)]
pub(crate) fn handle(
    deps: &Deps,
    task_id: &str,
    worktree: Option<&TaskWorktree>,
    signal: FailureSignal,
    grant: &Grant,
) -> PortResult<Next> {
    handle_with(deps, task_id, worktree, signal, grant, None)
}

/// Classifies the failure, asks the ladder and carries out its decision using
/// `stage`'s provider target (runner, account pool, hook policy) when present.
pub(crate) fn handle_with(
    deps: &Deps,
    task_id: &str,
    worktree: Option<&TaskWorktree>,
    signal: FailureSignal,
    grant: &Grant,
    stage: Option<&StageTarget>,
) -> PortResult<Next> {
    handle_with_opt(deps, task_id, worktree, signal, Some(grant), stage, false)
}

/// Like [`handle_with`], but accepts `grant: None` for deterministic unblocks
/// so T2/T3/Freeze/Escalate run without holding an account lease and T4 acquires lazily.
pub(crate) fn handle_with_opt(
    deps: &Deps,
    task_id: &str,
    worktree: Option<&TaskWorktree>,
    mut signal: FailureSignal,
    grant: Option<&Grant>,
    stage: Option<&StageTarget>,
    provider_cooling: bool,
) -> PortResult<Next> {
    let (runner, accounts, provider_kind, hook_req): (&dyn AgentRunner, &dyn AccountPool, _, bool) =
        match stage {
            Some(t) => (&*t.runner, &*t.accounts, t.provider_kind, t.hook_required),
            None => (
                &*deps.runner,
                &*deps.accounts,
                provider_for(&deps.settings.repo.run.executor),
                deps.settings.hook_required,
            ),
        };
    let cwd = worktree.map_or_else(
        || deps.settings.repo_root.clone(),
        |w| w.path.to_string_lossy().into_owned(),
    );
    let branch = worktree.map_or_else(String::new, |w| w.branch.clone());
    let exec = super::worker::stage_hook_executor(deps, stage);
    if let Some(problem) = worktree.and_then(|w| hook_problem_any(deps, &w.path, hook_req, &exec)) {
        // The run that just failed changed its own guard (or the base lost
        // it): no further agent starts in this worktree, neither a retry
        // nor the subtask proposer. A person looks at it; what failed is
        // told by the run, and the block itself is not a failed root.
        block_untried(deps, task_id, &problem)?;
        return Ok(Next::Blocked);
    }
    for _ in 0..MAX_LADDER_PASSES {
        let mut task = deps.store.get_task(task_id)?;
        if has_unrecorded_human_unblock(deps, &task)? {
            deps.store
                .append_context_note(&task.id, "unblocked: human unblock", deps.now())?;
            task = deps.store.get_task(task_id)?;
        }
        signal.budget = ensure_budget(deps, &task.root_id)?.check();
        let was_frozen = signal.budget == BudgetCheck::Frozen;
        signal.same_failure_count = prior_same(deps, task_id, &failure_digest(&signal))? + 1;
        let watch = InfraWatch::new(runner);
        let proposer = LazyProposer::new(
            deps,
            &task,
            &cwd,
            &branch,
            provider_kind,
            hook_req,
            accounts,
            &watch,
            grant,
            provider_cooling,
        );
        // Asked after the limit was reported, so the account that hit it
        // already counts as cooling down.
        let route = accounts.after_limit()?;
        let decision = ladder(deps).next_action_routed(task_id, &signal, Some(&proposer), route)?;
        let account_busy = proposer.was_account_busy();
        let lazy_grant = proposer.take_grant();
        drop(proposer);
        let effective_grant = grant.or(lazy_grant.as_ref());
        let (proposer_infra, proposer_limit) = watch.take();
        if let Some(hit) = proposer_limit
            && let Some(active_grant) = effective_grant
        {
            report_limit_on(deps, task_id, active_grant, accounts, &hit)?;
            deps.move_to(
                task_id,
                TaskState::Ready,
                None,
                "subtask proposer hit usage limit; waiting for account",
            )?;
            return route_limit_hit_on(active_grant, accounts, &hit);
        }
        if let Some(infra) = proposer_infra
            && let Some(active_grant) = effective_grant
        {
            return halt_on_infra_with(deps, task_id, active_grant, accounts, &infra);
        }
        if account_busy && let Some(wt) = worktree {
            return Ok(Next::RetryAudit(Box::new(Job::Unblock {
                job: GateJob {
                    task_id: task_id.to_string(),
                    worktree: wt.clone(),
                    audited: false,
                    cached_receipt: None,
                },
                signal: Box::new(signal),
                needs_account: true,
            })));
        }
        let why = format!(
            "unblock {}: {}",
            decision.tier.as_str(),
            decision.reason.kind()
        );
        match decision.action {
            // The account is already cooling down (reported when the limit
            // was hit). Back in Ready the task starts on another account.
            UnblockAction::SwitchAccount => {
                deps.move_to(task_id, TaskState::Ready, None, &why)?;
                if effective_grant.and_then(Grant::account_id).is_none() {
                    let until = match decision.reason {
                        BlockedReason::Quota { reset_at } => reset_at,
                        _ => None,
                    };
                    return Ok(Next::Wait { until });
                }
                return Ok(Next::Switch);
            }
            // No other account may take it (a pinned repository, or all of
            // them limited): Ready, and waiting for the cooldown. Waiting is
            // not a failure.
            UnblockAction::WaitForAccount { until } => {
                let why = match until {
                    Some(until) => format!("{why}; waiting for the account until {until}"),
                    None => format!("{why}; waiting for the account's cooldown"),
                };
                deps.move_to(task_id, TaskState::Ready, None, &why)?;
                return Ok(Next::Wait { until });
            }
            UnblockAction::WaitForDependency { .. } | UnblockAction::RetryFreshContext { .. } => {
                deps.move_to(task_id, TaskState::Ready, None, &why)?;
                return Ok(Next::Ready);
            }
            UnblockAction::RetryInfra { .. } => {
                deps.move_to(task_id, TaskState::Ready, None, &why)?;
                return Ok(Next::Wait {
                    until: Some(deps.now() + 15),
                });
            }
            UnblockAction::RerunTests => {
                // Plan v2 item 5: the flaky test gets a task of its own; a
                // failure to file it never stops the rerun.
                if let (Some(receipt), Some(rerun), Some(wt)) =
                    (signal.gate.as_ref(), signal.test_rerun, worktree)
                    && rerun.passed > 0
                {
                    let diff = deps.git.diff(wt).unwrap_or_default();
                    if let Err(err) =
                        super::full_gate::note_task_flake(deps, task_id, receipt, &diff)
                    {
                        eprintln!("aaf: {task_id}: could not file the flaky-test task: {err}");
                    }
                }
                return regate(deps, &task, worktree, &why);
            }
            UnblockAction::RebaseAndRegate => {
                let Some(worktree) = worktree else {
                    deps.move_to(task_id, TaskState::Ready, None, &why)?;
                    return Ok(Next::Ready);
                };
                // A stale remote ref would make the rebase a no-op and waste
                // a gate and review on the same refusal (b168, P2-10).
                if let Err(err) = deps.git.fetch_base() {
                    eprintln!("aaf: {task_id}: fetch before rebase: {err}");
                }
                let files = deps.git.rebase(worktree)?;
                if files.is_empty() {
                    return regate(deps, &task, Some(worktree), &why);
                }
                signal = FailureSignal::empty();
                signal.merge_conflict_files = files;
            }
            UnblockAction::SpawnSubtasks { plans } => {
                spawn_subtasks(deps, &task, plans, &why)?;
                return Ok(Next::Ready);
            }
            UnblockAction::EscalateHuman { why } => {
                if matches!(decision.reason, BlockedReason::Infra { .. })
                    && !signal.merge_conflict_files.is_empty()
                {
                    // b177: the ladder's wait for a conflict to meet a moved base.
                    super::conflict_wait::block_conflict_wait(deps, &task, &why)?;
                } else if matches!(decision.reason, BlockedReason::Infra { .. }) {
                    // Upstream infra failures must never count toward the global freeze.
                    super::infra_retry::block_infra(deps, &task, &decision.reason, &why)?;
                } else if matches!(decision.reason, BlockedReason::AuditRejected { .. }) {
                    // Audit/score-gate exhaustion hands over to human review without freezing the factory.
                    block(deps, &task, &decision.reason, "audit_rejected", &why, false)?;
                } else if crate::unblocker::is_clean_no_change_reason(&decision.reason) {
                    let reason = BlockedReason::NeedsHuman { why: why.clone() };
                    block_clean_no_change(deps, &task, &reason, &why)?;
                } else {
                    let reason = BlockedReason::NeedsHuman { why: why.clone() };
                    block(deps, &task, &reason, "needs_human", &why, true)?;
                }
                return Ok(Next::Blocked);
            }
            UnblockAction::FreezeRoot { why } => {
                let reason = BlockedReason::BudgetExceeded {
                    detail: why.clone(),
                };
                block(deps, &task, &reason, "budget_frozen", &why, !was_frozen)?;
                return Ok(Next::Blocked);
            }
        }
    }
    deps.move_to(task_id, TaskState::Ready, None, "rebase keeps conflicting")?;
    Ok(Next::Ready)
}

fn regate(
    deps: &Deps,
    task: &Task,
    worktree: Option<&TaskWorktree>,
    why: &str,
) -> PortResult<Next> {
    let Some(worktree) = worktree else {
        deps.move_to(&task.id, TaskState::Ready, None, why)?;
        return Ok(Next::Ready);
    };
    if task.state != TaskState::Gating {
        deps.move_to(&task.id, TaskState::Gating, None, why)?;
    }
    Ok(Next::Gate(GateJob {
        task_id: task.id.clone(),
        worktree: worktree.clone(),
        audited: false,
        cached_receipt: None,
    }))
}

fn strip_line_col_suffix(mut token: &str) -> &str {
    for _ in 0..2 {
        if let Some((head, tail)) = token.rsplit_once(':')
            && !head.is_empty()
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            token = head;
        } else {
            break;
        }
    }
    token
}

fn extract_plan_paths(plan: &SubtaskPlan) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for token in plan
        .title
        .split_whitespace()
        .chain(plan.description.split_whitespace())
        .chain(plan.acceptance.iter().flat_map(|s| s.split_whitespace()))
    {
        let trimmed = strip_line_col_suffix(token.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '.'
            )
        }));
        if trimmed.contains('/')
            && trimmed.contains('.')
            && !trimmed.starts_with("http")
            && !trimmed.starts_with('/')
            && let Ok(norm) = super::schedule_order::normalize_scope(trimmed)
            && seen.insert(norm.clone())
        {
            paths.push(norm);
        }
    }
    paths
}

fn plans_share_files(per_plan_paths: &[Vec<String>]) -> bool {
    if per_plan_paths.len() < 2 {
        return false;
    }
    // Plan v2 item 4: a subtask that names no file of its own cannot be
    // shown independent of its siblings (live GeelyEx2 t-505acc09-s2 named
    // only a directory, under an unscoped parent, and ran before the
    // subtask it builds on), so the split runs in order.
    if per_plan_paths.iter().any(Vec::is_empty) {
        return true;
    }
    for i in 0..per_plan_paths.len() {
        for j in (i + 1)..per_plan_paths.len() {
            if super::schedule_order::scopes_overlap(&per_plan_paths[i], &per_plan_paths[j]) {
                return true;
            }
        }
    }
    false
}

/// File stems too common to say which file a plan means.
const GENERIC_STEMS: [&str; 8] = [
    "README", "config", "common", "helpers", "module", "models", "Readme", "readme",
];

/// Plan v2 item 4: `plan` names a file an earlier plan of the same split
/// edits, by its stem as a whole word (`VoiceRoutingLogic.ngheBoMaSapMo`
/// names `app/voice/VoiceRoutingLogic.kt`): it builds on that subtask.
fn earlier_plans_named(plan: &SubtaskPlan, earlier: &[Vec<String>]) -> Vec<usize> {
    let text = format!(
        "{} {} {}",
        plan.title,
        plan.description,
        plan.acceptance.join(" ")
    );
    let words: std::collections::HashSet<&str> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    earlier
        .iter()
        .enumerate()
        .filter(|(_, paths)| {
            paths
                .iter()
                .filter_map(|p| std::path::Path::new(p).file_stem()?.to_str())
                .filter(|stem| stem.len() >= 6 && !GENERIC_STEMS.contains(stem))
                .any(|stem| words.contains(stem))
        })
        .map(|(i, _)| i)
        .collect()
}

fn can_narrow_subtask_scopes(
    parent: &Task,
    per_plan_paths: &[Vec<String>],
    chain_sequentially: bool,
) -> bool {
    let all_within_parent = parent.scope_paths.is_empty()
        || per_plan_paths.iter().all(|paths| {
            paths.iter().all(|child_path| {
                let cp = child_path.trim_end_matches('/').to_ascii_lowercase();
                parent.scope_paths.iter().any(|par| {
                    let pp = par.trim_end_matches('/').to_ascii_lowercase();
                    cp == pp || cp.starts_with(&format!("{pp}/"))
                })
            })
        });
    per_plan_paths.len() >= 2
        && !chain_sequentially
        && all_within_parent
        && per_plan_paths.iter().all(|p| !p.is_empty())
}

fn spawn_subtasks(
    deps: &Deps,
    parent: &Task,
    plans: Vec<SubtaskPlan>,
    parent_why: &str,
) -> PortResult<()> {
    let existing = deps.store.children_of(&parent.id)?.len();
    let per_plan_paths: Vec<Vec<String>> = plans.iter().map(extract_plan_paths).collect();
    let chain_sequentially = plans_share_files(&per_plan_paths);
    let can_narrow_scopes = can_narrow_subtask_scopes(parent, &per_plan_paths, chain_sequentially);
    let mut children = Vec::with_capacity(plans.len());
    let mut dep_edges = Vec::new();
    let mut events = Vec::with_capacity(plans.len());
    let mut prev_id: Option<String> = None;
    let now = deps.now();
    for (index, plan) in plans.into_iter().enumerate() {
        let mut id = format!("{}-s{}", parent.id, existing + index + 1);
        if validate_task_id(&id).is_err() {
            // The parent id left no room for a suffix.
            id = format!("s-{}", unique_id());
        }
        let after_previous = chain_sequentially || plan.depends_on_previous;
        // b168: an edge to each earlier subtask whose file this plan names.
        let named = earlier_plans_named(&plan, &per_plan_paths[..index]);
        let spec = ImmutableSpec {
            description: plan.description,
            acceptance: plan.acceptance,
        };
        let mut child = Task::new_subtask(id, parent, plan.title, spec, now)
            .map_err(|e| aaf_domain::ports::PortError::Invalid(e.to_string()))?;
        if can_narrow_scopes {
            child.scope_paths = per_plan_paths[index].clone();
        }
        dep_edges.push((parent.id.clone(), child.id.clone()));
        if after_previous && let Some(ref prev) = prev_id {
            dep_edges.push((child.id.clone(), prev.clone()));
        }
        for earlier in named {
            let Some(dep) = children.get(earlier).map(|c: &Task| c.id.clone()) else {
                continue;
            };
            if !dep_edges.contains(&(child.id.clone(), dep.clone())) {
                dep_edges.push((child.id.clone(), dep));
            }
        }
        prev_id = Some(child.id.clone());
        events.push(
            FactoryEvent::new(
                EventKind::TaskCreated,
                json!({ "parent": parent.id, "title": child.title }).to_string(),
                now,
            )
            .for_task(&child.id),
        );
        children.push(child);
    }
    deps.store
        .spawn_subtasks_atomic(&parent.id, &children, &dep_edges, &events, parent_why, now)?;
    let _ = ensure_budget(deps, &parent.root_id)?;
    Ok(())
}

/// T5: the task stops, a human is told, and with `counts` the failed root
/// counts towards the global freeze.
pub(super) fn block(
    deps: &Deps,
    task: &Task,
    reason: &BlockedReason,
    status: &str,
    why: &str,
    counts: bool,
) -> PortResult<()> {
    deps.move_to(&task.id, TaskState::Blocked, Some(reason), why)?;
    let event = WebhookEvent {
        event_id: unique_id(),
        kind: EventKind::UnblockStep,
        task_id: Some(task.id.clone()),
        status: status.to_string(),
        summary: one_line(&format!("{}: {why}", task.title), SUMMARY_MAX_CHARS),
        created_at: deps.now(),
    };
    // A failed notification must not undo the block: it is recorded and the
    // task stays where the board shows it.
    match deps.notifier.notify(&event) {
        Ok(true) => deps.emit(EventKind::WebhookSent, &task.id, json!({ "ok": true }))?,
        Ok(false) => {}
        Err(e) => deps.emit(
            EventKind::WebhookSent,
            &task.id,
            json!({ "ok": false, "error": e }),
        )?,
    }
    if counts {
        let _ = deps
            .store
            .set_meta(aaf_domain::ports::META_CONSECUTIVE_NO_CHANGE_ROOTS, "");
        ladder(deps).record_distinct_repo_root_result(
            &deps.settings.repo_root,
            &task.root_id,
            false,
        )?;
    }
    Ok(())
}

/// Blocks a task that was never tried because its worktree is not fit to
/// start an agent in (the hook registration) or because the gate could not
/// verify/run. A human is told, but it does not count towards the global
/// freeze, which would stop every repository for one repo's configuration.
pub(crate) fn block_untried(deps: &Deps, task_id: &str, why: &str) -> PortResult<()> {
    let task = deps.store.get_task(task_id)?;
    let reason = BlockedReason::NeedsHuman {
        why: why.to_string(),
    };
    block(deps, &task, &reason, "needs_human", why, false)
}

/// Tracks distinct clean 0-diff root escalations separately from coding
/// failures so neither a single already-fixed root (even split across multiple
/// subtasks or manually unblocked repeatedly) nor one unrelated failure can
/// freeze the factory, while `global_freeze_consecutive_fails.max(3)` distinct
/// consecutive clean 0-diff roots still trip the global freeze breaker.
fn block_clean_no_change(
    deps: &Deps,
    task: &Task,
    reason: &BlockedReason,
    why: &str,
) -> PortResult<()> {
    let key = crate::unblocker::repo_no_change_roots_key(&deps.settings.repo_root);
    let mut roots: Vec<String> = deps
        .store
        .get_meta(&key)?
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(ToString::to_string)
        .collect();
    let threshold = deps
        .settings
        .repo
        .unblocker
        .global_freeze_consecutive_fails
        .max(3);
    let threshold_usize = usize::try_from(threshold).unwrap_or(3);
    let is_new_root = !roots.iter().any(|r| r == &task.root_id);
    if is_new_root {
        roots.push(task.root_id.clone());
        if roots.len() > threshold_usize {
            roots.drain(0..roots.len() - threshold_usize);
        }
        deps.store.set_meta(&key, &roots.join(","))?;
    }
    let already_frozen = ladder(deps).is_repo_frozen(&deps.settings.repo_root)?;
    let trips_freeze = !already_frozen && roots.len() >= threshold_usize;
    block(deps, task, reason, "needs_human", why, false)?;
    if trips_freeze {
        for root in &roots {
            if ladder(deps).record_distinct_repo_root_result(
                &deps.settings.repo_root,
                root,
                false,
            )? {
                break;
            }
        }
        deps.store.set_meta(&key, "")?;
    }
    Ok(())
}

/// A root task that reached its merge point resets the consecutive-failure
/// counter; subtasks do not count on their own.
pub(crate) fn root_succeeded(deps: &Deps, task: &Task) -> PortResult<()> {
    if task.id == task.root_id {
        ladder(deps).record_distinct_repo_root_result(
            &deps.settings.repo_root,
            &task.root_id,
            true,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use aaf_domain::task::{ImmutableSpec, Priority};

    use super::*;

    fn sub(title: &str, desc: &str) -> SubtaskPlan {
        SubtaskPlan {
            title: title.to_string(),
            description: desc.to_string(),
            acceptance: vec!["ok".to_string()],
            depends_on_previous: false,
        }
    }

    #[test]
    fn plans_share_files_allows_disjoint_subtasks_even_when_parent_has_scope() {
        let mut parent = Task::new_root(
            "p-1",
            "/repo",
            "split",
            ImmutableSpec {
                description: "d".to_string(),
                acceptance: vec!["a".to_string()],
            },
            Priority::P1,
            1,
        );
        parent.scope_paths = vec!["src".to_string()];

        let disjoint = [
            sub("Fix alpha", "Edit `src/alpha.rs` cleanly"),
            sub("Fix beta", "Update `src/beta.rs` tests"),
        ];
        let disjoint_paths: Vec<Vec<String>> = disjoint.iter().map(extract_plan_paths).collect();
        assert!(!plans_share_files(&disjoint_paths));

        let overlapping = [
            sub("Fix alpha", "Edit `src/shared/a.rs` cleanly"),
            sub("Fix dir", "Update `src/shared/a.rs` tests"),
        ];
        let overlap_paths: Vec<Vec<String>> = overlapping.iter().map(extract_plan_paths).collect();
        assert!(plans_share_files(&overlap_paths));

        let unscoped_child = [
            sub("Fix alpha", "Edit `src/alpha.rs` cleanly"),
            sub("General cleanup", "Clean things up"),
        ];
        let unscoped_paths: Vec<Vec<String>> =
            unscoped_child.iter().map(extract_plan_paths).collect();
        assert!(plans_share_files(&unscoped_paths));
    }

    /// Plan v2 item 4 (live GeelyEx2 t-505acc09-s2): a subtask that names no
    /// file of its own cannot be shown independent, scoped parent or not, so
    /// it runs after the one before it.
    #[test]
    fn a_split_with_a_pathless_subtask_runs_in_order_under_an_unscoped_parent() {
        let paths: Vec<Vec<String>> = [
            sub("Fix alpha", "Edit `src/alpha.rs` cleanly"),
            sub("Wire it", "Wire the rule into the session in src/voice/"),
        ]
        .iter()
        .map(extract_plan_paths)
        .collect();
        assert!(plans_share_files(&paths));
    }

    /// A later subtask that names a file an earlier one edits (by its stem,
    /// as `VoiceRoutingLogic.ngheBoMaSapMo` names `VoiceRoutingLogic.kt`)
    /// builds on it, even with disjoint files.
    #[test]
    fn a_subtask_naming_an_earlier_subtasks_file_depends_on_it() {
        let plans = [
            sub(
                "Rule",
                "Add `ngheBoMaSapMo` to `app/voice/VoiceRoutingLogic.kt`",
            ),
            sub(
                "Wire",
                "Call `VoiceRoutingLogic.ngheBoMaSapMo` from `app/voice/VoiceSession.kt`",
            ),
            sub("Docs", "Write `docs/audits/477.md`"),
        ];
        let paths: Vec<Vec<String>> = plans.iter().map(extract_plan_paths).collect();
        assert!(!plans_share_files(&paths));
        assert!(earlier_plans_named(&plans[0], &paths[..0]).is_empty());
        assert_eq!(earlier_plans_named(&plans[1], &paths[..1]), vec![0]);
        assert!(earlier_plans_named(&plans[2], &paths[..2]).is_empty());
    }

    /// b168 (blind review P2-6): the edge goes to the plan whose file is
    /// named, not to whichever plan came just before.
    #[test]
    fn a_subtask_naming_a_non_adjacent_earlier_file_depends_on_that_one() {
        let plans = [
            sub(
                "Rule",
                "Add `ngheBoMaSapMo` to `app/voice/VoiceRoutingLogic.kt`",
            ),
            sub("Docs", "Write `docs/audits/477.md`"),
            sub(
                "Wire",
                "Call `VoiceRoutingLogic.ngheBoMaSapMo` from `app/voice/VoiceSession.kt`",
            ),
        ];
        let paths: Vec<Vec<String>> = plans.iter().map(extract_plan_paths).collect();
        assert_eq!(earlier_plans_named(&plans[2], &paths[..2]), vec![0]);
    }

    #[test]
    fn narrow_subtask_scopes_never_widens_parent_scope_paths() {
        let mut parent = Task::new_root(
            "t-scope-parent",
            "/repo",
            "Scoped parent",
            ImmutableSpec {
                description: "Parent work".to_string(),
                acceptance: vec!["ok".to_string()],
            },
            Priority::P1,
            1,
        );
        parent.scope_paths = vec!["src".to_string()];

        let sub = |title: &str, desc: &str| SubtaskPlan {
            title: title.to_string(),
            description: desc.to_string(),
            acceptance: vec!["ok".to_string()],
            depends_on_previous: false,
        };

        // Any child referencing a file outside parent's `src` disables narrowing.
        let outside_paths: Vec<Vec<String>> = [
            sub("Child A", "Update `src/a.rs` and `crates/other/lib.rs`"),
            sub("Child B", "Update `src/b.rs` cleanly"),
        ]
        .iter()
        .map(extract_plan_paths)
        .collect();
        assert!(!plans_share_files(&outside_paths));
        assert!(!can_narrow_subtask_scopes(&parent, &outside_paths, false));

        // Strictly inside `src`: narrowing is permitted.
        let inside_paths: Vec<Vec<String>> = [
            sub("Child A", "Update `src/a.rs` cleanly"),
            sub("Child B", "Update `src/b.rs` cleanly"),
        ]
        .iter()
        .map(extract_plan_paths)
        .collect();
        assert!(!plans_share_files(&inside_paths));
        assert!(can_narrow_subtask_scopes(&parent, &inside_paths, false));
    }

    #[test]
    fn extract_plan_paths_scans_acceptance_and_strips_line_col_suffixes() {
        let plan = SubtaskPlan {
            title: "Fix src/parser.rs:12:4 error".to_string(),
            description: "Refactor crates/core/lib.rs:88 and keep clean".to_string(),
            acceptance: vec!["Add regression test in tests/parser_tests.rs:42".to_string()],
            depends_on_previous: false,
        };
        assert_eq!(
            extract_plan_paths(&plan),
            vec![
                "src/parser.rs".to_string(),
                "crates/core/lib.rs".to_string(),
                "tests/parser_tests.rs".to_string(),
            ]
        );
    }

    #[test]
    fn spawn_subtasks_atomic_rolls_back_on_cycle_and_commits_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&tmp.path().join("aaf.db")).unwrap();
        let mut parent = Task::new_root(
            "p1",
            "/repo",
            "Parent",
            ImmutableSpec {
                description: "p".into(),
                acceptance: vec!["ok".into()],
            },
            Priority::P1,
            1,
        );
        parent.state = TaskState::Gating;
        aaf_domain::ports::TaskStore::insert_task(&db, &parent).unwrap();
        let child = Task::new_subtask(
            "p1-s1",
            &parent,
            "Child 1",
            ImmutableSpec {
                description: "c".into(),
                acceptance: vec!["ok".into()],
            },
            2,
        )
        .unwrap();
        let cyclic_deps = vec![
            ("p1".to_string(), "p1-s1".to_string()),
            ("p1-s1".to_string(), "p1".to_string()),
        ];
        let err = aaf_domain::ports::TaskStore::get_task(&db, "p1").unwrap();
        assert_eq!(err.state, TaskState::Gating);
        assert!(
            db.spawn_subtasks_atomic(
                "p1",
                std::slice::from_ref(&child),
                &cyclic_deps,
                &[],
                "t4",
                3
            )
            .is_err()
        );
        assert!(
            aaf_domain::ports::TaskStore::children_of(&db, "p1")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            aaf_domain::ports::TaskStore::get_task(&db, "p1")
                .unwrap()
                .state,
            TaskState::Gating
        );

        let ok_deps = vec![("p1".to_string(), "p1-s1".to_string())];
        db.spawn_subtasks_atomic("p1", &[child], &ok_deps, &[], "t4 split", 4)
            .unwrap();
        assert_eq!(
            aaf_domain::ports::TaskStore::children_of(&db, "p1")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            aaf_domain::ports::TaskStore::get_task(&db, "p1")
                .unwrap()
                .state,
            TaskState::Ready
        );
    }
}
