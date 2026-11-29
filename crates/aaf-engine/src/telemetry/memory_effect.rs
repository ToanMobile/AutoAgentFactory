//! Observational per-repository memory effectiveness telemetry (`aaf 0.8.0`).
//!
//! Anti-vanity-metric invariants:
//! - Computed strictly per single repository (never pooled across repos to avoid
//!   Simpson's paradox).
//! - Cohort epoch starts at `MIN(injection_ts)` for that repo; tasks whose first
//!   gate predates the epoch are excluded from both arms.
//! - Uses the same first-`gate_result` definition as `telemetry::autonomy`.
//! - A task belongs to `with_memory` iff it received a memory injection at or
//!   before its first gate timestamp (`injection_ts <= first_gate_ts`).
//! - Combines immutable `EventKind::MemoryInjected` events with surviving
//!   `repo_memory_injections` rows so pruning cannot erase historical arms.
//! - Suppresses percentage rates (`rate_pct: None`) whenever either arm has
//!   fewer than `MIN_COHORT_ARM_SIZE` (10) tasks.

use std::collections::{HashMap, HashSet};

use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::memory::{MEMORY_EVICT_BELOW_CONFIDENCE, RepoMemory, effective_confidence};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::autonomy::is_gate_clear;

/// Minimum tasks required in BOTH arms before reporting observational percentages.
pub const MIN_COHORT_ARM_SIZE: u64 = 10;
/// Maximum lookback window (90 days) for bounded telemetry scans.
pub const MAX_KNOWLEDGE_WINDOW_HOURS: u64 = 90 * 24;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CohortArm {
    pub tasks: u64,
    pub first_pass_clear: u64,
    pub rate_pct: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryEffectivenessCohort {
    pub observational: bool,
    pub epoch_ts: Option<i64>,
    pub pre_epoch_excluded: u64,
    pub min_arm_size: u64,
    pub sufficient_data: bool,
    pub insufficient_reason: Option<String>,
    pub with_memory: CohortArm,
    pub without_memory: CohortArm,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RepoKnowledgeSummary {
    pub available: bool,
    pub schema_version: i64,
    pub repo_root: String,
    pub stored_count: u64,
    pub effective_count: u64,
    pub expired_or_decayed_count: u64,
    pub distilled_events: u64,
    pub reinforcements_count: u64,
    pub injections_lower_bound: u64,
    pub run_guard_blocked_count: u64,
    pub cohort: MemoryEffectivenessCohort,
}

/// Computes observational memory counts & first-pass gate cohort for one repo.
///
/// `events` must already be scoped to `repo_root`; `ledger_injections` contains
/// `(run_id, task_id, created_at)` triples from `repo_memory_injections` for that repo.
#[allow(clippy::too_many_arguments)]
pub fn compute_repo_knowledge_summary(
    repo_root: &str,
    schema_version: i64,
    memories: &[RepoMemory],
    events: &[FactoryEvent],
    ledger_injections: &[(String, String, i64)],
    reinforcements_count: u64,
    since_ts: Option<i64>,
    now: i64,
) -> RepoKnowledgeSummary {
    let mut effective_count = 0u64;
    let mut expired_or_decayed_count = 0u64;
    for m in memories {
        let is_expired = m.expires_at.is_some_and(|exp| exp <= now);
        let eff = effective_confidence(m.confidence, m.updated_at, now);
        if is_expired || eff < MEMORY_EVICT_BELOW_CONFIDENCE {
            expired_or_decayed_count += 1;
        } else {
            effective_count += 1;
        }
    }

    let mut earliest_inj_by_task: HashMap<String, i64> = HashMap::new();
    let mut epoch_ts: Option<i64> = None;
    // Deduplicate injected runs by `(run_id, task_id)` so `k` ledger rows + 1
    // `MemoryInjected` event for the same run count once (never `k + 1`).
    let mut unique_injected_runs_in_window: HashSet<(String, String)> = HashSet::new();

    let mut record_inj = |run_id: Option<&str>, tid: &str, ts: i64| {
        epoch_ts = Some(epoch_ts.map_or(ts, |cur| cur.min(ts)));
        earliest_inj_by_task
            .entry(tid.to_string())
            .and_modify(|cur| *cur = (*cur).min(ts))
            .or_insert(ts);
        if since_ts.is_none_or(|s| ts >= s) {
            let rid = run_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("ts:{ts}"));
            unique_injected_runs_in_window.insert((rid, tid.to_string()));
        }
    };

    for (run_id, tid, ts) in ledger_injections {
        record_inj(Some(run_id.as_str()), tid.as_str(), *ts);
    }

    let mut distilled_events = 0u64;
    let mut run_guard_blocked_count = 0u64;
    type FirstGateEntry = ((bool, i64, usize), i64, bool);
    // Matches `telemetry::autonomy`: (id_missing, id_or_ts, idx) -> (first_gate_ts, is_clear)
    let mut first_gate: HashMap<&str, FirstGateEntry> = HashMap::new();

    for (idx, ev) in events.iter().enumerate() {
        let in_window = since_ts.is_none_or(|s| ev.created_at >= s);
        match ev.kind {
            EventKind::MemoryDistilled if in_window => {
                distilled_events = distilled_events.saturating_add(1);
            }
            EventKind::RunGuardBlocked if in_window => {
                run_guard_blocked_count = run_guard_blocked_count.saturating_add(1);
            }
            EventKind::MemoryInjected => {
                if let Some(tid) = ev.task_id.as_deref() {
                    let payload_run_id = serde_json::from_str::<Value>(&ev.payload_json)
                        .ok()
                        .and_then(|v| v["run_id"].as_str().map(str::to_string));
                    let rid = ev.run_id.as_deref().or(payload_run_id.as_deref());
                    record_inj(rid, tid, ev.created_at);
                }
            }
            EventKind::GateResult => {
                if let Some(tid) = ev.task_id.as_deref() {
                    let key = (ev.id.is_none(), ev.id.unwrap_or(ev.created_at), idx);
                    let clear = is_gate_clear(&ev.payload_json);
                    first_gate
                        .entry(tid)
                        .and_modify(|(best_key, best_ts, best_clear)| {
                            if key < *best_key {
                                *best_key = key;
                                *best_ts = ev.created_at;
                                *best_clear = clear;
                            }
                        })
                        .or_insert((key, ev.created_at, clear));
                }
            }
            _ => {}
        }
    }

    let mut pre_epoch_excluded = 0u64;
    let mut with_tasks = 0u64;
    let mut with_clear = 0u64;
    let mut without_tasks = 0u64;
    let mut without_clear = 0u64;

    if let Some(epoch) = epoch_ts {
        for (tid, (_, gate_ts, clear)) in &first_gate {
            if *gate_ts < epoch {
                pre_epoch_excluded += 1;
                continue;
            }
            if since_ts.is_some_and(|s| *gate_ts < s) {
                continue;
            }
            let injected_before_gate = earliest_inj_by_task
                .get(*tid)
                .is_some_and(|inj_ts| *inj_ts <= *gate_ts);
            if injected_before_gate {
                with_tasks += 1;
                if *clear {
                    with_clear += 1;
                }
            } else {
                without_tasks += 1;
                if *clear {
                    without_clear += 1;
                }
            }
        }
    } else {
        pre_epoch_excluded = u64::try_from(first_gate.len()).unwrap_or(u64::MAX);
    }

    let sufficient = with_tasks >= MIN_COHORT_ARM_SIZE && without_tasks >= MIN_COHORT_ARM_SIZE;
    let insufficient_reason = if epoch_ts.is_none() {
        Some("no_memory_injections_yet".to_string())
    } else if !sufficient {
        Some(format!("min_arm_size_{MIN_COHORT_ARM_SIZE}"))
    } else {
        None
    };

    RepoKnowledgeSummary {
        available: schema_version >= 8,
        schema_version,
        repo_root: repo_root.to_string(),
        stored_count: u64::try_from(memories.len()).unwrap_or(u64::MAX),
        effective_count,
        expired_or_decayed_count,
        distilled_events,
        reinforcements_count,
        injections_lower_bound: u64::try_from(unique_injected_runs_in_window.len())
            .unwrap_or(u64::MAX),
        run_guard_blocked_count,
        cohort: MemoryEffectivenessCohort {
            observational: true,
            epoch_ts,
            pre_epoch_excluded,
            min_arm_size: MIN_COHORT_ARM_SIZE,
            sufficient_data: sufficient,
            insufficient_reason,
            with_memory: CohortArm {
                tasks: with_tasks,
                first_pass_clear: with_clear,
                rate_pct: sufficient.then(|| round_pct(with_clear, with_tasks)),
            },
            without_memory: CohortArm {
                tasks: without_tasks,
                first_pass_clear: without_clear,
                rate_pct: sufficient.then(|| round_pct(without_clear, without_tasks)),
            },
        },
    }
}

fn round_pct(num: u64, den: u64) -> f64 {
    if den == 0 {
        return 0.0;
    }
    let raw = (num as f64 * 100.0) / den as f64;
    (raw * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate_ev(id: i64, tid: &str, status: &str, ts: i64) -> FactoryEvent {
        FactoryEvent {
            id: Some(id),
            task_id: Some(tid.to_string()),
            run_id: None,
            kind: EventKind::GateResult,
            payload_json: format!(r#"{{"status":"{status}"}}"#),
            created_at: ts,
        }
    }

    #[test]
    fn excludes_pre_epoch_tasks_and_hides_rates_below_min_arm_size() {
        let events = vec![
            // Pre-epoch task before first injection at t=1000: must NOT pollute without_memory!
            gate_ev(1, "old-1", "BLOCKED", 500),
            FactoryEvent {
                id: Some(2),
                task_id: Some("t-with-1".into()),
                run_id: Some("r1".into()),
                kind: EventKind::MemoryInjected,
                payload_json: r#"{"memory_ids":[1]}"#.into(),
                created_at: 1000,
            },
            gate_ev(3, "t-with-1", "CLEAR", 1050),
            gate_ev(4, "t-without-1", "BLOCKED", 1100),
        ];
        let ledger = vec![
            ("r1".to_string(), "t-with-1".to_string(), 1000),
            ("r1".to_string(), "t-with-1".to_string(), 1000),
        ];
        let summary =
            compute_repo_knowledge_summary("/repo", 8, &[], &events, &ledger, 0, None, 2000);
        // 2 ledger rows + 1 MemoryInjected event for same run `r1` must deduplicate to 1!
        assert_eq!(summary.injections_lower_bound, 1);
        assert_eq!(summary.cohort.epoch_ts, Some(1000));
        assert_eq!(summary.cohort.pre_epoch_excluded, 1);
        assert_eq!(summary.cohort.with_memory.tasks, 1);
        assert_eq!(summary.cohort.without_memory.tasks, 1);
        assert!(!summary.cohort.sufficient_data);
        assert_eq!(summary.cohort.with_memory.rate_pct, None);
        assert_eq!(summary.cohort.without_memory.rate_pct, None);
    }

    #[test]
    fn reports_rates_once_both_arms_reach_min_size_and_keeps_guardrail_separate() {
        let mut events = Vec::new();
        let mut id = 1i64;
        for i in 0..10 {
            let ts = 1000 + i * 100;
            let tid = format!("with-{i}");
            events.push(FactoryEvent {
                id: Some(id),
                task_id: Some(tid.clone()),
                run_id: None,
                kind: EventKind::MemoryInjected,
                payload_json: r#"{"memory_ids":[1]}"#.into(),
                created_at: ts,
            });
            id += 1;
            let s = if i < 8 { "CLEAR" } else { "BLOCKED" };
            events.push(gate_ev(id, &tid, s, ts + 10));
            id += 1;
        }
        for i in 0..10 {
            let ts = 3000 + i * 100;
            let tid = format!("without-{i}");
            let s = if i < 5 { "CLEAR" } else { "BLOCKED" };
            events.push(gate_ev(id, &tid, s, ts + 10));
            id += 1;
        }
        events.push(FactoryEvent {
            id: Some(id),
            task_id: Some("x".into()),
            run_id: None,
            kind: EventKind::RunGuardBlocked,
            payload_json: r#"{"rule":"consecutive_no_change"}"#.into(),
            created_at: 3500,
        });

        let summary = compute_repo_knowledge_summary("/repo", 8, &[], &events, &[], 4, None, 5000);
        assert!(summary.cohort.sufficient_data);
        assert_eq!(summary.cohort.with_memory.rate_pct, Some(80.0));
        assert_eq!(summary.cohort.without_memory.rate_pct, Some(50.0));
        assert_eq!(summary.run_guard_blocked_count, 1);
        assert_eq!(summary.reinforcements_count, 4);
    }
}
