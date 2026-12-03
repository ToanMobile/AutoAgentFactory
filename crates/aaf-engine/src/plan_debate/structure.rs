//! Deterministic checks of a [`PlanContract`] that need no challenger:
//! head-locked paths, RED->GREEN coverage of every AC, executable tests.
//! b178: run right after the author's plan parses, and again on every
//! challenger round.

use std::collections::BTreeSet;

use aaf_domain::config::RepoConfig;
use aaf_domain::gate::ChangeKind;
use aaf_domain::pipeline::PlanContract;
use aaf_domain::task::{Priority, Task};

use super::schema::normalize_repo_path;
use crate::gate::changes::Change;
use crate::gate::docs_fast;
use crate::gate::head_lock::{is_locked_control_plane_path, is_locked_path_authorized_by_scope};

/// Words every head-lock failure line carries, so a stored `failed_checks`
/// list still tells head-lock failures from the others.
pub const HEAD_LOCK_CHECK_MARKER: &str = "is head-locked agent/control-plane config";

const MAX_REASON_CHECKS_CHARS: usize = 600;

/// The deterministic failures of `plan`; empty when it passes.
pub fn plan_structure_failures(task: &Task, cfg: &RepoConfig, plan: &PlanContract) -> Vec<String> {
    let mut failed = Vec::new();
    check_plan_structure(task, cfg, plan, &mut failed);
    failed
}

/// Head-locked control-plane paths `plan` would edit that no exact
/// `scope_paths` entry of `task` authorizes, with the plan field naming them.
fn unauthorized_locked_plan_entries(
    task: &Task,
    cfg: &RepoConfig,
    plan: &PlanContract,
) -> Vec<(&'static str, String)> {
    let explicit_scope: Vec<String> = task
        .scope_paths
        .iter()
        .filter_map(|p| normalize_repo_path(p).ok())
        .collect();
    plan.files_to_change
        .iter()
        .map(|c| ("files_to_change", c.path.as_str()))
        .chain(
            plan.red_green_tests
                .iter()
                .filter(|t| !t.existing_unchanged)
                .map(|t| ("red_green_tests", t.test_path.as_str())),
        )
        .filter_map(|(field, raw)| {
            let norm = normalize_repo_path(raw).ok()?;
            (!is_locked_path_authorized_by_scope(&norm, &explicit_scope, &cfg.gate.head_lock_globs)
                && is_locked_control_plane_path(&norm, &cfg.gate.head_lock_globs))
            .then_some((field, norm))
        })
        .collect()
}

/// Sorted, unique head-locked paths `plan` would edit without authorization.
pub fn unauthorized_locked_plan_paths(
    task: &Task,
    cfg: &RepoConfig,
    plan: &PlanContract,
) -> Vec<String> {
    unauthorized_locked_plan_entries(task, cfg, plan)
        .into_iter()
        .map(|(_, p)| p)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// b178 G3: head-locked control-plane files the task's title, description or
/// acceptance criteria name exactly (a whole repo-relative file path, never a
/// directory, glob or URL) that no `scope_paths` entry authorizes.
pub fn spec_unauthorized_locked_paths(task: &Task, cfg: &RepoConfig) -> Vec<String> {
    let explicit_scope: Vec<String> = task
        .scope_paths
        .iter()
        .filter_map(|p| normalize_repo_path(p).ok())
        .collect();
    let globs = &cfg.gate.head_lock_globs;
    std::iter::once(task.title.as_str())
        .chain(std::iter::once(task.spec.description.as_str()))
        .chain(task.spec.acceptance.iter().map(String::as_str))
        .flat_map(str::split_whitespace)
        .filter_map(|token| {
            let raw = token
                .trim_start_matches(['`', '\'', '"', '(', '[', '<'])
                .trim_end_matches(['`', '\'', '"', ',', ';', ':', ')', ']', '>', '.', '!', '?']);
            if !raw.contains('/')
                || raw.ends_with('/')
                || raw.starts_with('/')
                || raw.contains("://")
                || raw.contains(['*', '?', '{', '['])
            {
                return None;
            }
            let norm = normalize_repo_path(raw).ok()?;
            (is_locked_control_plane_path(&norm, globs)
                && !is_locked_path_authorized_by_scope(&norm, &explicit_scope, globs))
            .then_some(norm)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The owner's decision about head-locked `paths` a plan needs. An agent
/// never edits them on its own; the owner allows them or has them dropped.
pub fn head_lock_owner_question(task_id: &str, paths: &[String]) -> String {
    let list = paths.join(", ");
    format!(
        "the plan needs head-locked path(s) {list} that task {task_id}'s scope does not \
         authorize, and no agent edits them without the owner: (1) allow them: \
         `aaf board approve-plan {task_id}`, then sign the change at the gate with \
         `aaf approve --task {task_id} --reviewer <you>`; or (2) drop them: \
         {}",
        drop_paths_steps(task_id, &list)
    )
}

/// b178 G3: the owner's decision about head-locked files a task's spec
/// names before any plan exists.
pub fn spec_lock_owner_question(task_id: &str, paths: &[String]) -> String {
    let list = paths.join(", ");
    format!(
        "{SPEC_LOCK_MARKER} file(s) {list} that task {task_id}'s scope does not authorize, \
         and no agent edits them without the owner: (1) allow them: \
         `aaf board unblock {task_id}`; a plan that keeps them then waits for \
         `aaf board approve-plan {task_id}` and the change for \
         `aaf approve --task {task_id} --reviewer <you>`; or (2) leave them out: {}",
        drop_paths_steps(task_id, &list)
    )
}

/// Words of the G3 question, so it is asked only once per task.
pub const SPEC_LOCK_MARKER: &str = "the task spec names head-locked";

fn drop_paths_steps(task_id: &str, list: &str) -> String {
    format!(
        "`aaf board steer {task_id} \"do not edit {list}\"`, then `aaf board unblock {task_id}`"
    )
}

/// The block reason of a debate whose plan still fails only deterministic
/// `failed_checks`: the owner's question when every failure is a head-locked
/// path, else the failed checks themselves.
pub fn deterministic_block_reason(
    task: &Task,
    cfg: &RepoConfig,
    plan: &PlanContract,
    failed_checks: &[String],
) -> String {
    let locked = unauthorized_locked_plan_paths(task, cfg, plan);
    let others: Vec<&str> = failed_checks
        .iter()
        .map(String::as_str)
        .filter(|c| !c.contains(HEAD_LOCK_CHECK_MARKER))
        .collect();
    let mut parts = Vec::new();
    if !locked.is_empty() {
        parts.push(head_lock_owner_question(&task.id, &locked));
    }
    if !others.is_empty() {
        let joined = others.join("; ");
        let mut clipped: String = joined.chars().take(MAX_REASON_CHECKS_CHARS).collect();
        if joined.chars().count() > MAX_REASON_CHECKS_CHARS {
            clipped.push('…');
        }
        parts.push(format!("failed deterministic checks: {clipped}"));
    }
    parts.join("; ")
}

pub fn is_deterministic_docs_only_plan(task: &Task, cfg: &RepoConfig, plan: &PlanContract) -> bool {
    if task.priority == Priority::P0 || plan.files_to_change.is_empty() {
        return false;
    }
    let Some(changes): Option<Vec<Change>> = plan
        .files_to_change
        .iter()
        .map(|f| {
            normalize_repo_path(&f.path).ok().map(|path| Change {
                kind: ChangeKind::Modified,
                path,
                old_path: None,
            })
        })
        .collect()
    else {
        return false;
    };
    matches!(
        docs_fast::is_docs_only(
            &changes,
            &cfg.gate.head_lock_globs,
            &cfg.gate.docs_fast_path_exclude_globs,
        ),
        Ok(true)
    )
}

fn is_doc_only_test_path(path: &str, cfg: &RepoConfig) -> bool {
    normalize_repo_path(path).ok().is_some_and(|norm| {
        matches!(
            docs_fast::is_docs_only(
                &[Change {
                    kind: ChangeKind::Modified,
                    path: norm,
                    old_path: None,
                }],
                &cfg.gate.head_lock_globs,
                &cfg.gate.docs_fast_path_exclude_globs,
            ),
            Ok(true)
        )
    })
}

fn ac_ref_mentions(ac_ref: &str, idx: usize) -> bool {
    let lower = ac_ref.to_ascii_lowercase();
    let needle = format!("ac-{idx}");
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(&needle) {
        let abs = start + pos;
        let before_ok =
            abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_';
        let after_idx = abs + needle.len();
        let after_ok = after_idx >= bytes.len() || !bytes[after_idx].is_ascii_digit();
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

pub(crate) fn check_plan_structure(
    task: &Task,
    cfg: &RepoConfig,
    plan: &PlanContract,
    failed: &mut Vec<String>,
) {
    if plan.files_to_change.is_empty() {
        failed.push("plan.files_to_change must not be empty".to_string());
    }
    for (field, norm) in unauthorized_locked_plan_entries(task, cfg, plan) {
        failed.push(format!(
            "{field} path {norm:?} {HEAD_LOCK_CHECK_MARKER} and cannot be edited by the implementer; remove it from {field}"
        ));
    }
    let docs_only = is_deterministic_docs_only_plan(task, cfg, plan);
    if !task.spec.acceptance.is_empty() {
        for idx in 1..=task.spec.acceptance.len() {
            let expected = format!("AC-{idx}");
            if !plan
                .red_green_tests
                .iter()
                .any(|t| ac_ref_mentions(&t.ac_ref, idx))
            {
                failed.push(format!("missing red_green_tests coverage for {expected}"));
            }
        }
    } else if plan.red_green_tests.is_empty() && !docs_only {
        failed.push(
            "plan.red_green_tests requires at least 1 test for non-docs or P0 task".to_string(),
        );
    }
    for test in &plan.red_green_tests {
        if test.red_condition.trim().len() < 3 || test.green_condition.trim().len() < 3 {
            failed.push(format!(
                "red_green_tests {:?} requires non-trivial red_condition and green_condition",
                test.test_path
            ));
        }
        if !docs_only && !test.existing_unchanged && is_doc_only_test_path(&test.test_path, cfg) {
            failed.push(format!(
                "red_green_tests test_path {:?} is documentation, not an executable test",
                test.test_path
            ));
        }
    }
}
