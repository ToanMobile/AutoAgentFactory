//! Epoch-aware Plan Debate replay, mechanical critique verification,
//! UPHELD issue carry-forward, and convergence/stagnation transitions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use aaf_domain::config::RepoConfig;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::gate::ChangeKind;
use aaf_domain::pipeline::{
    IssueSeverity, PlanContract, PlanCritique, PlanCritiqueVerdict, ResolvedStatus, ReviewIssue,
};
use aaf_domain::task::{Priority, Task};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::MAX_CONSECUTIVE_TURN_FAILS;
pub use super::merge::merge_critiques;
use super::merge::{merge_duplicate_issue, namespaced_issue_id};
use super::schema::{canonical_plan_hash, normalize_repo_path};
use crate::gate::changes::Change;
use crate::gate::docs_fast;

/// Active role executing one Plan Debate turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebateRole {
    Author,
    Challenger,
}

/// Next deterministic step computed from a replayed [`DebateSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebateNext {
    RunAuthor {
        round: u32,
    },
    RunChallenger {
        round: u32,
    },
    Converged {
        plan: Box<PlanContract>,
        plan_hash: String,
    },
    Stalled {
        reason: String,
    },
}

/// Replayed state of the current Plan Debate epoch for one task.
#[derive(Debug, Clone, Default)]
pub struct DebateSnapshot {
    pub round: u32,
    pub latest_plan: Option<PlanContract>,
    pub latest_plan_hash: Option<String>,
    pub latest_critique: Option<PlanCritique>,
    pub open_issues: Vec<ReviewIssue>,
    pub failed_checks: Vec<String>,
    pub round_issue_sets: Vec<(BTreeSet<(String, String)>, usize)>,
    pub consecutive_fails: u32,
    pub converged: Option<(PlanContract, String)>,
    pub stalled_reason: Option<String>,
    pub pending_challenger: bool,
    pub had_multi_challenger: bool,
    pub round_partial_critiques: BTreeMap<String, (String, PlanCritique)>,
}

/// Result of mechanically checking a Challenger's [`PlanCritique`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CritiqueEvaluation {
    pub converged: bool,
    pub stalled: bool,
    pub stall_reason: Option<String>,
    pub needs_human: bool,
    pub needs_human_reason: Option<String>,
    pub open_issues: Vec<ReviewIssue>,
    pub issue_set: BTreeSet<(String, String)>,
    pub dropped_locations: Vec<String>,
    pub failed_checks: Vec<String>,
}

/// Returns `true` when `event` is a human unblock transition (`Blocked -> Ready`)
/// that starts a fresh Plan Debate epoch (R3-CONC-3).
///
/// Single source of truth shared by Plan Debate replay, unblocker ladder, and CLI
/// plan lookup: excludes `why == "plan_approved"` and `plan_approved == true` so
/// human plan approval never hides its companion `PlanConverged` event.
pub fn is_human_unblock_event(event: &FactoryEvent) -> bool {
    if event.kind != EventKind::TaskStateChanged {
        return false;
    }
    let Ok(p) = serde_json::from_str::<Value>(&event.payload_json) else {
        return false;
    };
    if p["to"].as_str() != Some("ready")
        || p["why"].as_str() == Some("plan_approved")
        || p["plan_approved"].as_bool() == Some(true)
    {
        return false;
    }
    if p["from"].as_str().is_some_and(|from| from != "blocked")
        || p["by"].as_str().is_some_and(|b| {
            b.eq_ignore_ascii_case("factory")
                || b.eq_ignore_ascii_case("system")
                || b.eq_ignore_ascii_case("auto")
        })
    {
        return false;
    }
    let why_is_unblock = p["why"].as_str().is_some_and(|w| {
        w == "unblocked"
            || w.ends_with(" unblock")
            || w.contains(" unblock ")
            || w.ends_with(" unblock-all")
    });
    let blocked_by_human = (p["from"].as_str() == Some("blocked") || p.get("was").is_some())
        && p["by"].as_str() == Some("human");
    why_is_unblock || blocked_by_human
}

/// Replays debate events (supplied newest-first) for the current epoch.
///
/// Stops scanning immediately upon hitting [`EventKind::ReworkRequested`] or
/// [`is_human_unblock_event`] so `steer + unblock` starts Round 1 cleanly
/// (R3-CONC-3). A rework that only re-gates the same tree (`rerun: false`)
/// does not run the agent again, so it keeps the epoch (R22).
pub fn replay_debate_state(events_newest_first: &[FactoryEvent]) -> DebateSnapshot {
    let epoch: Vec<&FactoryEvent> = events_newest_first
        .iter()
        .take_while(|ev| !ends_epoch(ev))
        .collect();
    let mut snap = DebateSnapshot::default();
    for ev in epoch.into_iter().rev() {
        match ev.kind {
            EventKind::PlanConverged => apply_plan_converged(&mut snap, &ev.payload_json),
            EventKind::PlanDebateTurn => apply_plan_debate_turn(&mut snap, &ev.payload_json),
            _ => {}
        }
    }
    snap
}

fn ends_epoch(ev: &FactoryEvent) -> bool {
    if ev.kind == EventKind::ReworkRequested {
        return !serde_json::from_str::<Value>(&ev.payload_json)
            .is_ok_and(|p| p["rerun"].as_bool() == Some(false));
    }
    is_human_unblock_event(ev)
}

fn parse_plan_and_hash(payload: &Value) -> Option<(PlanContract, String)> {
    let plan: PlanContract = serde_json::from_value(payload.get("plan_contract")?.clone()).ok()?;
    let hash = payload["plan_contract_hash"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| canonical_plan_hash(&plan));
    Some((plan, hash))
}

fn apply_plan_converged(snap: &mut DebateSnapshot, payload_json: &str) {
    let Ok(payload) = serde_json::from_str::<Value>(payload_json) else {
        return;
    };
    let Some((plan, hash)) = parse_plan_and_hash(&payload) else {
        return;
    };
    snap.latest_plan = Some(plan.clone());
    snap.latest_plan_hash = Some(hash.clone());
    snap.converged = Some((plan, hash));
    snap.stalled_reason = None;
    snap.pending_challenger = false;
    snap.consecutive_fails = 0;
    snap.failed_checks.clear();
    snap.round_partial_critiques.clear();
}

fn apply_plan_debate_turn(snap: &mut DebateSnapshot, payload_json: &str) {
    let Ok(payload) = serde_json::from_str::<Value>(payload_json) else {
        return;
    };
    if !payload["ok"].as_bool().unwrap_or(false) {
        snap.consecutive_fails = snap.consecutive_fails.saturating_add(1);
        return;
    }
    let Some(role) = payload["role"].as_str() else {
        return;
    };
    let round = payload["round"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok());
    if matches!(role, "author" | "challenger") {
        snap.consecutive_fails = 0;
        if let Some(r) = round {
            snap.round = r;
        }
    }
    match role {
        "author" => {
            if let Some((plan, hash)) = parse_plan_and_hash(&payload) {
                snap.latest_plan = Some(plan);
                snap.latest_plan_hash = Some(hash);
                snap.converged = None;
                snap.pending_challenger = true;
                snap.stalled_reason = None;
                snap.failed_checks.clear();
                snap.round_partial_critiques.clear();
            }
        }
        "challenger_partial" => {
            snap.had_multi_challenger = true;
            let same_round = round == Some(snap.round);
            let same_hash =
                snap.latest_plan_hash.as_deref() == payload["plan_contract_hash"].as_str();
            if same_round
                && same_hash
                && let Some(cid) = payload["challenger_id"].as_str().filter(|s| !s.is_empty())
                && let Ok(critique) =
                    serde_json::from_value::<PlanCritique>(payload["critique"].clone())
            {
                let rid = payload["run_id"].as_str().unwrap_or("").to_string();
                snap.round_partial_critiques
                    .insert(cid.to_string(), (rid, critique));
            }
        }
        "challenger" => {
            snap.round_partial_critiques.clear();
            if payload["challengers"]
                .as_array()
                .is_some_and(|arr| arr.len() > 1)
            {
                snap.had_multi_challenger = true;
            }
            if payload["converged"].as_bool() != Some(true) {
                snap.converged = None;
            }
            if let Ok(critique) =
                serde_json::from_value::<PlanCritique>(payload["critique"].clone())
            {
                snap.latest_critique = Some(critique);
            }
            if let Ok(issues) =
                serde_json::from_value::<Vec<ReviewIssue>>(payload["open_issues"].clone())
            {
                snap.open_issues = issues;
            }
            snap.failed_checks =
                serde_json::from_value::<Vec<String>>(payload["failed_checks"].clone())
                    .unwrap_or_default();
            let issue_set =
                serde_json::from_value::<Vec<(String, String)>>(payload["issue_set"].clone())
                    .map(|pairs| pairs.into_iter().collect::<BTreeSet<_>>())
                    .unwrap_or_else(|_| compute_issue_set(&snap.open_issues));
            let open_count = payload["open_count"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(snap.open_issues.len());
            snap.round_issue_sets.push((issue_set, open_count));
            snap.pending_challenger = false;
            snap.stalled_reason = if payload["stalled"].as_bool() == Some(true) {
                Some(
                    payload["stall_reason"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("round {} stalled without convergence", snap.round)
                        }),
                )
            } else {
                None
            };
        }
        _ => {}
    }
}

pub(crate) fn strip_line_suffix(location: &str) -> &str {
    let is_digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    let mut path = location.trim();
    while let Some((head, tail)) = path.rsplit_once(':') {
        let is_spec = is_digits(tail)
            || tail
                .split_once('-')
                .is_some_and(|(a, b)| is_digits(a) && is_digits(b));
        if is_spec && !head.is_empty() {
            path = head;
        } else {
            break;
        }
    }
    path
}

fn canonical_issue_location(location: &str) -> String {
    normalize_repo_path(strip_line_suffix(location)).unwrap_or_else(|_| location.trim().to_string())
}

fn compute_issue_set(open_issues: &[ReviewIssue]) -> BTreeSet<(String, String)> {
    open_issues
        .iter()
        .filter(|i| matches!(i.severity, IssueSeverity::P0 | IssueSeverity::P1))
        .map(|i| {
            (
                i.category.trim().to_ascii_lowercase(),
                canonical_issue_location(&i.location),
            )
        })
        .collect()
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

fn check_required_checklist(
    task: &Task,
    critique: &PlanCritique,
    prefix: &str,
    failed: &mut Vec<String>,
) {
    let required = (1..=task.spec.acceptance.len())
        .map(|i| format!("PLAN-AC-{i}"))
        .chain(
            [
                "PLAN-SCOPE",
                "PLAN-SEC",
                "PLAN-TEST",
                "PLAN-ROLLBACK",
                "PLAN-FEASIBILITY",
                "PLAN-COMPLETENESS",
            ]
            .map(str::to_string),
        );
    for req in required {
        let mut found = false;
        let mut all_pass = true;
        let mut all_ev = true;
        for item in &critique.checklist {
            if item.id.trim().eq_ignore_ascii_case(&req) {
                found = true;
                all_pass &= item.pass;
                all_ev &= !item.evidence.trim().is_empty();
            }
        }
        if !found {
            failed.push(format!("{prefix}missing required checklist item {req}"));
        } else {
            if !all_pass {
                failed.push(format!("{prefix}checklist item {req} failed"));
            }
            if !all_ev {
                failed.push(format!("{prefix}checklist item {req} missing evidence"));
            }
        }
    }
}

fn check_plan_structure(
    task: &Task,
    cfg: &RepoConfig,
    plan: &PlanContract,
    failed: &mut Vec<String>,
) {
    if plan.files_to_change.is_empty() {
        failed.push("plan.files_to_change must not be empty".to_string());
    }
    let explicit_scope: Vec<String> = task
        .scope_paths
        .iter()
        .filter_map(|p| normalize_repo_path(p).ok())
        .collect();
    let planned_mutable = plan
        .files_to_change
        .iter()
        .map(|c| ("files_to_change", c.path.as_str()))
        .chain(
            plan.red_green_tests
                .iter()
                .filter(|t| !t.existing_unchanged)
                .map(|t| ("red_green_tests", t.test_path.as_str())),
        );
    for (field, raw_path) in planned_mutable {
        if let Ok(norm) = normalize_repo_path(raw_path)
            && !crate::gate::head_lock::is_locked_path_authorized_by_scope(
                &norm,
                &explicit_scope,
                &cfg.gate.head_lock_globs,
            )
            && crate::gate::head_lock::is_locked_control_plane_path(
                &norm,
                &cfg.gate.head_lock_globs,
            )
        {
            failed.push(format!(
                "{field} path {norm:?} is head-locked agent/control-plane config and cannot be edited by the implementer; remove it from {field}"
            ));
        }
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

const MAX_NEEDS_HUMAN_QUESTION_CHARS: usize = 600;

/// b178 G2: the question a NEEDS_HUMAN challenger leaves the owner: its own
/// `needs_human_question`, else the plan's first open question, else its
/// first P0/P1 finding with the proposed fix.
fn needs_human_question(critique: &PlanCritique, plan: &PlanContract) -> Option<String> {
    let non_empty = |s: &str| Some(s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let text = critique
        .needs_human_question
        .as_deref()
        .and_then(non_empty)
        .or_else(|| plan.open_questions.first().and_then(|q| non_empty(q)))
        .or_else(|| {
            let issue = critique
                .issues
                .iter()
                .find(|i| matches!(i.severity, IssueSeverity::P0 | IssueSeverity::P1))?;
            let desc = issue.description.trim();
            Some(match non_empty(&issue.proposed_fix) {
                Some(fix) => format!("{desc} — {fix}"),
                None => desc.to_string(),
            })
            .filter(|s| !s.is_empty())
        })?;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut clipped: String = flat.chars().take(MAX_NEEDS_HUMAN_QUESTION_CHARS).collect();
    if flat.chars().count() > MAX_NEEDS_HUMAN_QUESTION_CHARS {
        clipped.push('…');
    }
    Some(clipped)
}

/// Mechanically verifies a single Challenger's [`PlanCritique`] against all 6
/// Plan Debate checks (§D.2.3 & R3-PROTO-4), checking convergence BEFORE
/// stagnation and round cap.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_critique(
    task: &Task,
    repo_root: &Path,
    cfg: &RepoConfig,
    round: u32,
    plan: &PlanContract,
    critique: &PlanCritique,
    prior_open_issues: &[ReviewIssue],
    prior_round_sets: &[(BTreeSet<(String, String)>, usize)],
) -> CritiqueEvaluation {
    evaluate_critiques(
        task,
        repo_root,
        cfg,
        round,
        plan,
        &[("default", critique)],
        prior_open_issues,
        prior_round_sets,
    )
}

/// Mechanically verifies 1..N parallel Challengers' [`PlanCritique`]s for a
/// round, deduplicating P0/P1 issues across challengers and requiring unanimous
/// checklist pass + `CONVERGED` + 0 open P0/P1 for convergence.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_critiques(
    task: &Task,
    repo_root: &Path,
    cfg: &RepoConfig,
    round: u32,
    plan: &PlanContract,
    critiques: &[(&str, &PlanCritique)],
    prior_open_issues: &[ReviewIssue],
    prior_round_sets: &[(BTreeSet<(String, String)>, usize)],
) -> CritiqueEvaluation {
    let multi = critiques.len() > 1;
    let (mut failed_checks, mut dropped_locations) = (Vec::new(), Vec::new());
    if critiques.is_empty() {
        failed_checks.push("no challenger critiques recorded".to_string());
    }
    for (cid, critique) in critiques {
        let prefix = if multi {
            format!("[{cid}] ")
        } else {
            String::new()
        };
        check_required_checklist(task, critique, &prefix, &mut failed_checks);
    }

    let planned: BTreeSet<String> = plan
        .files_to_change
        .iter()
        .filter_map(|f| normalize_repo_path(&f.path).ok())
        .chain(
            plan.red_green_tests
                .iter()
                .filter_map(|t| normalize_repo_path(&t.test_path).ok()),
        )
        .collect();
    let mut open_issues: Vec<ReviewIssue> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut dedup_idx: BTreeMap<(String, String), usize> = BTreeMap::new();

    let per_challenger_resolved: Vec<BTreeMap<&str, ResolvedStatus>> = critiques
        .iter()
        .map(|(_, critique)| {
            let mut map: BTreeMap<&str, ResolvedStatus> = BTreeMap::new();
            for res in &critique.resolved_from_previous {
                map.entry(res.issue_id.trim())
                    .and_modify(|cur| {
                        if res.status == ResolvedStatus::Upheld {
                            *cur = ResolvedStatus::Upheld;
                        }
                    })
                    .or_insert(res.status);
            }
            map
        })
        .collect();
    // Carry forward unresolved prior P0/P1 blockers FIRST with their original IDs
    // so a new issue in a later round that reuses an old ID can never erase them.
    for prior in prior_open_issues {
        let blocking = matches!(prior.severity, IssueSeverity::P0 | IssueSeverity::P1);
        let cleared = !per_challenger_resolved.is_empty()
            && per_challenger_resolved.iter().all(|resolved| {
                matches!(
                    resolved.get(prior.id.trim()),
                    Some(ResolvedStatus::VerifiedFixed | ResolvedStatus::Withdrawn)
                )
            });
        if blocking && !cleared {
            let dedup_key = (
                prior.category.trim().to_ascii_lowercase(),
                canonical_issue_location(&prior.location),
            );
            let idx = open_issues.len();
            dedup_idx.entry(dedup_key).or_insert(idx);
            if !prior.id.is_empty() {
                seen_ids.insert(prior.id.clone());
            }
            open_issues.push(prior.clone());
        }
    }

    for (cid, critique) in critiques {
        for issue in &critique.issues {
            let valid = normalize_repo_path(strip_line_suffix(&issue.location))
                .is_ok_and(|norm| repo_root.join(&norm).exists() || planned.contains(&norm));
            if !valid {
                dropped_locations.push(issue.location.clone());
                continue;
            }
            if !matches!(issue.severity, IssueSeverity::P0 | IssueSeverity::P1) {
                continue;
            }
            let dedup_key = (
                issue.category.trim().to_ascii_lowercase(),
                canonical_issue_location(&issue.location),
            );
            if let Some(&idx) = dedup_idx.get(&dedup_key) {
                merge_duplicate_issue(&mut open_issues[idx], issue, cid);
                continue;
            }
            let mut cloned = issue.clone();
            let base_id = namespaced_issue_id(cid, &issue.id, multi);
            cloned.id = if base_id.is_empty() || seen_ids.insert(base_id.clone()) {
                base_id
            } else {
                let mut cand = format!("{base_id}#r{round}");
                let mut seq = 2u32;
                while !seen_ids.insert(cand.clone()) {
                    cand = format!("{base_id}#r{round}.{seq}");
                    seq = seq.saturating_add(1);
                }
                cand
            };
            let idx = open_issues.len();
            dedup_idx.entry(dedup_key).or_insert(idx);
            open_issues.push(cloned);
        }
    }

    check_plan_structure(task, cfg, plan, &mut failed_checks);
    let issue_set = compute_issue_set(&open_issues);
    let open_count = open_issues.len();

    let all_converged = !critiques.is_empty()
        && critiques
            .iter()
            .all(|(_, c)| c.verdict == PlanCritiqueVerdict::Converged);
    let needs_human_challenger = critiques
        .iter()
        .find(|(_, c)| c.verdict == PlanCritiqueVerdict::NeedsHuman);

    let needs_human_reason = if let Some((cid, critique)) = needs_human_challenger {
        let who = if multi {
            format!("challenger {cid}")
        } else {
            "challenger".to_string()
        };
        let question = needs_human_question(critique, plan)
            .unwrap_or_else(|| "blocking ambiguity or infeasible assumption".to_string());
        Some(format!("{who} flagged NEEDS_HUMAN ({question})"))
    } else if !plan.open_questions.is_empty()
        && failed_checks.is_empty()
        && all_converged
        && open_issues.is_empty()
    {
        Some(format!(
            "plan has {} open question(s) requiring human decision: {}",
            plan.open_questions.len(),
            plan.open_questions[0]
        ))
    } else {
        None
    };
    let needs_human = needs_human_reason.is_some();

    // Check convergence FIRST before stagnation or round cap (§D.2.4).
    let converged =
        !needs_human && failed_checks.is_empty() && open_issues.is_empty() && all_converged;

    let stall_reason = if converged {
        None
    } else if let Some(ref reason) = needs_human_reason {
        Some(reason.clone())
    } else if !issue_set.is_empty()
        && prior_round_sets
            .iter()
            .any(|(prev_set, prev_count)| *prev_set == issue_set && open_count >= *prev_count)
    {
        Some(format!(
            "round {round}: repeated open issue set without reduction ({open_count} open P0/P1)"
        ))
    } else if let [.., (_, p2), (_, p1)] = prior_round_sets
        && open_count > 0
        && open_count >= *p1
        && *p1 >= *p2
    {
        Some(format!(
            "round {round}: non-decreasing open issue count across 3 rounds ({p2} -> {p1} -> {open_count})"
        ))
    } else if round >= cfg.pipeline.max_plan_rounds {
        Some(format!(
            "round {round} reached max_plan_rounds ({}) without convergence",
            cfg.pipeline.max_plan_rounds
        ))
    } else {
        None
    };

    CritiqueEvaluation {
        converged,
        stalled: stall_reason.is_some(),
        stall_reason,
        needs_human,
        needs_human_reason,
        open_issues,
        issue_set,
        dropped_locations,
        failed_checks,
    }
}

/// Computes the next deterministic action from a replayed [`DebateSnapshot`].
pub fn next_step(snapshot: &DebateSnapshot, max_rounds: u32) -> DebateNext {
    if let Some((plan, hash)) = &snapshot.converged {
        return DebateNext::Converged {
            plan: Box::new(plan.clone()),
            plan_hash: hash.clone(),
        };
    }
    if let Some(reason) = &snapshot.stalled_reason {
        return DebateNext::Stalled {
            reason: reason.clone(),
        };
    }
    if snapshot.consecutive_fails >= MAX_CONSECUTIVE_TURN_FAILS {
        return DebateNext::Stalled {
            reason: format!(
                "{} consecutive plan debate turn failures",
                snapshot.consecutive_fails
            ),
        };
    }
    if snapshot.pending_challenger && snapshot.latest_plan.is_some() {
        return DebateNext::RunChallenger {
            round: snapshot.round,
        };
    }
    let next_round = snapshot.round.saturating_add(1);
    if next_round > max_rounds {
        return DebateNext::Stalled {
            reason: format!("reached max_plan_rounds ({max_rounds}) without convergence"),
        };
    }
    DebateNext::RunAuthor { round: next_round }
}

/// Returns sorted, unique normalized issue paths cited by `critiques` that are
/// not already listed in `plan.files_to_change` or `plan.red_green_tests`.
pub fn collect_off_plan_paths(
    plan: &PlanContract,
    critiques: &[(&str, &PlanCritique)],
) -> Vec<String> {
    let planned: BTreeSet<String> = plan
        .files_to_change
        .iter()
        .filter_map(|f| normalize_repo_path(&f.path).ok())
        .chain(
            plan.red_green_tests
                .iter()
                .filter_map(|t| normalize_repo_path(&t.test_path).ok()),
        )
        .collect();
    let off: BTreeSet<String> = critiques
        .iter()
        .flat_map(|(_, c)| c.issues.iter())
        .filter_map(|issue| {
            let p = normalize_repo_path(strip_line_suffix(&issue.location)).ok()?;
            (!planned.contains(&p)).then_some(p)
        })
        .collect();
    off.into_iter().collect()
}
