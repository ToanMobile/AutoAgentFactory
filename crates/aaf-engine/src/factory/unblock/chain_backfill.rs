//! b178 G5: subtasks split before the chaining rules (a918d90) carry no
//! edge between siblings, so a subtask that builds on an earlier one could
//! run first (live GeelyEx2 t-505acc09-s2: "Depends on subtask 1 being
//! merged first", `blocked_by []`). On the first start after the upgrade
//! the rules `spawn_subtasks` applies are applied to such sets, once per
//! repository (a meta marker): a set that already has a sibling edge, or
//! that the proactive split engine made with its own DAG, is left alone,
//! and an edge the owner later removes is not put back.

use std::collections::{BTreeMap, HashSet};

use aaf_domain::blocked::SubtaskPlan;
use aaf_domain::event::EventKind;
use aaf_domain::ports::PortError;
use aaf_domain::task::{Task, TaskState};

use super::{Deps, earlier_plans_named, extract_plan_paths, plans_share_files};
use crate::factory::plan_job::latest_converged_plan;
use crate::plan_debate::normalize_repo_path;

/// Adds the missing sibling edges of every edge-less split in this repo;
/// returns warnings and never fails the start.
pub(crate) fn backfill_split_edges(deps: &Deps) -> Vec<String> {
    let marker = format!("{BACKFILL_DONE_PREFIX}{}", deps.settings.repo_root);
    match deps.store.get_meta(&marker) {
        Ok(Some(_)) => return Vec::new(),
        Ok(None) => {}
        Err(err) => return vec![format!("split edge backfill: {err}")],
    }
    let mut warnings = backfill_once(deps);
    // Review P2-4: a failed edge write leaves the marker unset, so the next
    // start tries again (existing edges make that idempotent).
    if warnings
        .iter()
        .all(|w| !w.starts_with(LIST_FAILED) && !w.starts_with(EDGE_FAILED))
        && let Err(err) = deps.store.set_meta(&marker, "1")
    {
        warnings.push(format!("split edge backfill marker: {err}"));
    }
    warnings
}

/// Meta key prefix (plus the repo root) set once the backfill has run.
const BACKFILL_DONE_PREFIX: &str = "b178_split_edge_backfill:";
const LIST_FAILED: &str = "split edge backfill could not read the board: ";
const EDGE_FAILED: &str = "split edge backfill failed to add ";

fn backfill_once(deps: &Deps) -> Vec<String> {
    let mut warnings = Vec::new();
    let repo = Some(deps.settings.repo_root.as_str());
    let (tasks, edges) = match (deps.store.list_tasks(repo, None), deps.store.all_deps()) {
        (Ok(tasks), Ok(edges)) => (tasks, edges),
        (Err(err), _) | (_, Err(err)) => return vec![format!("{LIST_FAILED}{err}")],
    };
    let by_id: BTreeMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut siblings: BTreeMap<&str, Vec<(u32, &Task)>> = BTreeMap::new();
    for task in &tasks {
        let Some(parent) = task.parent_id.as_deref() else {
            continue;
        };
        if let Some(n) = subtask_number(parent, &task.id) {
            siblings.entry(parent).or_default().push((n, task));
        }
    }
    for (parent, mut set) in siblings {
        // A cancelled sibling never lands, so nothing may wait on it.
        set.retain(|(_, t)| t.state != TaskState::Cancelled);
        let parent_open = by_id
            .get(parent)
            .is_some_and(|p| !matches!(p.state, TaskState::Done | TaskState::Cancelled));
        if set.len() < 2 || !parent_open || !set.iter().any(|(_, t)| waits(t)) {
            continue;
        }
        let ids: HashSet<&str> = set.iter().map(|(_, t)| t.id.as_str()).collect();
        if edges
            .iter()
            .any(|(a, b)| ids.contains(a.as_str()) && ids.contains(b.as_str()))
        {
            continue;
        }
        if made_by_split_engine(deps, &set) {
            continue;
        }
        set.sort_by_key(|(n, _)| *n);
        for (task_id, blocked_by) in sibling_edges(deps, &set) {
            match deps.store.add_dep(&task_id, &blocked_by) {
                Ok(()) => {}
                Err(PortError::Conflict(msg)) => {
                    warnings.push(format!("split edge backfill skipped: {msg}"));
                }
                Err(err) => warnings.push(format!("{EDGE_FAILED}{task_id} -> {blocked_by}: {err}")),
            }
        }
    }
    warnings
}

/// The proactive split engine (`crate::split`) wires its own DAG and marks
/// each child's `TaskCreated` with the planner's `key`.
fn made_by_split_engine(deps: &Deps, set: &[(u32, &Task)]) -> bool {
    set.iter().any(|(_, t)| {
        deps.store
            .events_for_task_by_kinds(&t.id, &[EventKind::TaskCreated], 4)
            .is_ok_and(|evs| {
                evs.iter().any(|ev| {
                    serde_json::from_str::<serde_json::Value>(&ev.payload_json)
                        .is_ok_and(|p| p.get("key").is_some())
                })
            })
    })
}

/// `N` of a `{parent}-sN` subtask id; `None` for any other id.
fn subtask_number(parent: &str, id: &str) -> Option<u32> {
    let n = id.strip_prefix(parent)?.strip_prefix("-s")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// A subtask that has not started yet may still be held back by an edge.
fn waits(task: &Task) -> bool {
    matches!(
        task.state,
        TaskState::Backlog | TaskState::Ready | TaskState::Blocked
    )
}

/// The `(task, blocked_by)` edges the split rules give `set` (sorted by `N`).
fn sibling_edges(deps: &Deps, set: &[(u32, &Task)]) -> Vec<(String, String)> {
    let plans: Vec<SubtaskPlan> = set
        .iter()
        .map(|(_, t)| SubtaskPlan {
            title: t.title.clone(),
            description: t.spec.description.clone(),
            acceptance: t.spec.acceptance.clone(),
            depends_on_previous: false,
        })
        .collect();
    // A spec that names no file falls back to its approved plan's files.
    let per_plan_paths: Vec<Vec<String>> = plans
        .iter()
        .zip(set)
        .map(|(plan, (_, task))| {
            let paths = extract_plan_paths(plan);
            if paths.is_empty() {
                approved_plan_paths(deps, &task.id)
            } else {
                paths
            }
        })
        .collect();
    let chain = plans_share_files(&per_plan_paths);
    let mut out: Vec<(String, String)> = Vec::new();
    for (i, (plan, (_, task))) in plans.iter().zip(set).enumerate() {
        if !waits(task) {
            continue;
        }
        let mut blockers: Vec<&str> = Vec::new();
        if chain && i > 0 {
            blockers.push(&set[i - 1].1.id);
        }
        for j in earlier_plans_named(plan, &per_plan_paths[..i]) {
            blockers.push(&set[j].1.id);
        }
        // Review P2-4: only an earlier sibling, so a forward mention cannot
        // invert the order.
        let own = set[i].0;
        for n in named_subtask_numbers(&plan.description) {
            if let Some((_, dep)) = set.iter().find(|(m, _)| *m == n && n < own) {
                blockers.push(&dep.id);
            }
        }
        for dep in blockers {
            let edge = (task.id.clone(), dep.to_string());
            if dep != task.id && !out.contains(&edge) {
                out.push(edge);
            }
        }
    }
    out
}

/// Files of the task's converged plan, when it has one.
fn approved_plan_paths(deps: &Deps, task_id: &str) -> Vec<String> {
    latest_converged_plan(deps, task_id)
        .ok()
        .flatten()
        .map(|(plan, _)| {
            plan.files_to_change
                .iter()
                .filter_map(|f| normalize_repo_path(&f.path).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `N` of every "depends on subtask N" in `text` (any case).
fn named_subtask_numbers(text: &str) -> Vec<u32> {
    const NEEDLE: &str = "depends on subtask";
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find(NEEDLE) {
        // Review P2-4: "no longer / does not / doesn't depend on subtask N".
        let before = &rest[..pos];
        let negated = ["no longer ", "not ", "n't ", "never "]
            .iter()
            .any(|neg| before.trim_end_matches(' ').ends_with(neg.trim_end()));
        rest = &rest[pos + NEEDLE.len()..];
        if negated {
            continue;
        }
        let digits: String = rest
            .trim_start_matches([' ', '#'])
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n) = digits.parse() {
            out.push(n);
        }
    }
    out
}
