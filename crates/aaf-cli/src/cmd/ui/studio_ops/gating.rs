//! Two-clock `stuck_gating` classification (idle since last progress + total
//! ceiling), episode-scoped `high_rework_churn`, and capacity-degradation
//! `account_pool_exhausted` evaluation so healthy Android/Dual-Review load
//! never triggers false positives while real stalls/cooldowns still alert.

use std::collections::HashMap;

use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::run::{RunRecord, RunStatus};
use aaf_domain::task::Task;
use aaf_engine::throttle::GateActiveInfo;
use serde_json::{Value, json};

use super::probes::{AccountPoolSummary, SlotProbe};
use super::{
    GATING_SPIN_MIN_GATES, REWORK_CHURN_MIN_CYCLES, STUCK_GATING_HIGH_SECS, STUCK_GATING_WARN_SECS,
    classify_gating_cause,
};
use crate::cmd::ui::studio_tokens::is_audit_executor;

/// Faster idle threshold when the latest gating progress was a `GateResult` and
/// no run or active gate has picked up the post-gate handoff.
const POST_GATE_IDLE_WARN_SECS: u64 = 600;
/// Hard ceiling in `Gating` regardless of intermediate progress events.
const GATING_MAX_TOTAL_SECS: u64 = 3 * 3600;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TaskProgress {
    pub latest_ts: i64,
    pub last_was_gate_result: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ReworkBaseline {
    pub episode_start: i64,
    pub baseline_cycles: Option<u32>,
}

pub(super) fn is_gate_clear_payload(payload_json: &str) -> bool {
    serde_json::from_str::<Value>(payload_json)
        .ok()
        .and_then(|p| {
            p.get("status")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("clear"))
        })
        .unwrap_or(false)
}

pub(super) fn build_task_progress_map(
    events: &[FactoryEvent],
    runs_by_task: &HashMap<String, Vec<RunRecord>>,
) -> HashMap<String, TaskProgress> {
    let mut map: HashMap<String, TaskProgress> = HashMap::new();
    for ev in events {
        let Some(tid) = &ev.task_id else { continue };
        let is_progress = matches!(
            ev.kind,
            EventKind::GateResult
                | EventKind::CrossAudit
                | EventKind::DualReviewTurn
                | EventKind::TaskStateChanged
        );
        if !is_progress {
            continue;
        }
        let entry = map.entry(tid.clone()).or_default();
        if ev.created_at > entry.latest_ts {
            entry.latest_ts = ev.created_at;
            entry.last_was_gate_result = ev.kind == EventKind::GateResult;
        } else if ev.created_at == entry.latest_ts && ev.kind != EventKind::GateResult {
            entry.last_was_gate_result = false;
        }
    }
    for (tid, runs) in runs_by_task {
        for r in runs {
            let ts = r.ended_at.unwrap_or(r.started_at).max(r.started_at);
            let entry = map.entry(tid.clone()).or_default();
            if ts > entry.latest_ts {
                entry.latest_ts = ts;
                entry.last_was_gate_result = false;
            }
        }
    }
    map
}

/// Counts only `CLEAR` `GateResult` events in the spin window so normal compile
/// or test failures never trigger a false `gating_spin_loop` alert.
pub(super) fn build_recent_clear_gate_counts(
    events: &[FactoryEvent],
    since_spin: i64,
) -> HashMap<String, u64> {
    let mut counts: HashMap<String, u64> = HashMap::new();
    for ev in events {
        if ev.kind == EventKind::GateResult
            && ev.created_at >= since_spin
            && is_gate_clear_payload(&ev.payload_json)
            && let Some(tid) = &ev.task_id
        {
            *counts.entry(tid.clone()).or_insert(0) += 1;
        }
    }
    counts
}

pub(super) fn build_rework_baselines(
    events: &[FactoryEvent],
    extra_reset_events: &[FactoryEvent],
) -> HashMap<String, ReworkBaseline> {
    let mut map: HashMap<String, ReworkBaseline> = HashMap::new();
    for ev in events.iter().chain(extra_reset_events.iter()) {
        let Some(tid) = &ev.task_id else { continue };
        if !matches!(
            ev.kind,
            EventKind::TaskStateChanged | EventKind::ReworkRequested
        ) {
            continue;
        }
        let Ok(p) = serde_json::from_str::<Value>(&ev.payload_json) else {
            continue;
        };
        let to_ready_or_gating = matches!(
            p.get("to").and_then(Value::as_str),
            Some("ready" | "gating")
        );
        let from_blocked = p.get("was").is_some_and(|v| !v.is_null())
            || p.get("from").and_then(Value::as_str) == Some("blocked");
        let is_reset = p.get("budget_reset").and_then(Value::as_bool) == Some(true)
            || (ev.kind == EventKind::TaskStateChanged && to_ready_or_gating && from_blocked);
        if !is_reset {
            continue;
        }
        let cyc = p
            .get("unblock_cycles")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let entry = map.entry(tid.clone()).or_default();
        if ev.created_at > entry.episode_start
            || (ev.created_at == entry.episode_start && entry.baseline_cycles.is_none())
        {
            entry.episode_start = ev.created_at;
            entry.baseline_cycles = cyc;
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_stuck_gating(
    task: &Task,
    now: i64,
    has_run: bool,
    has_live_stream: bool,
    has_stalled_run: bool,
    factory_paused: bool,
    gate_active: Option<&GateActiveInfo>,
    progress: Option<TaskProgress>,
    recent_clear_gates: u64,
    acct_pool: &AccountPoolSummary,
    slot_probe: &SlotProbe,
) -> Option<Value> {
    let total_age = u64::try_from(now.saturating_sub(task.updated_at).max(0)).unwrap_or(0);
    let last_ts = progress
        .map(|p| p.latest_ts.max(task.updated_at))
        .unwrap_or(task.updated_at);
    let idle_age = u64::try_from(now.saturating_sub(last_ts).max(0)).unwrap_or(0);
    // Only treat `GateResult` as the latest post-gate handoff if it happened
    // during THIS Gating stay (`latest_ts >= task.updated_at`).
    let last_was_gate =
        progress.is_some_and(|p| p.last_was_gate_result && p.latest_ts >= task.updated_at);

    // Hard ceiling regardless of intermediate events (catches endless gating loops).
    if total_age >= GATING_MAX_TOTAL_SECS && !factory_paused {
        return Some(json!({
            "task_id": task.id,
            "age_secs": total_age,
            "idle_secs": idle_age,
            "severity": "high",
            "cause": "gating_too_long",
        }));
    }

    if let Some(info) = gate_active {
        if info.alive {
            if info.contains_task(&task.id) {
                let gate_age =
                    u64::try_from(now.saturating_sub(info.started_at).max(0)).unwrap_or(0);
                if gate_age >= STUCK_GATING_HIGH_SECS.saturating_mul(2) {
                    return Some(json!({
                        "task_id": task.id,
                        "age_secs": gate_age,
                        "idle_secs": idle_age,
                        "severity": "high",
                        "cause": "gating_running",
                    }));
                }
                return None;
            }
            // If this sibling already finished its own gate (`last_was_gate`),
            // fall through to evaluate its post-gate handoff idle clock rather
            // than silencing it behind another task's Gradle run.
            if !last_was_gate {
                if total_age >= STUCK_GATING_HIGH_SECS.saturating_mul(2) {
                    return Some(json!({
                        "task_id": task.id,
                        "age_secs": total_age,
                        "idle_secs": idle_age,
                        "severity": "high",
                        "cause": "gating_queued_stale",
                    }));
                }
                return None;
            }
        } else {
            if idle_age < STUCK_GATING_WARN_SECS && total_age < STUCK_GATING_WARN_SECS {
                return None;
            }
            if has_run {
                if !has_stalled_run && (has_live_stream || idle_age < STUCK_GATING_HIGH_SECS) {
                    return None;
                }
                if idle_age < STUCK_GATING_WARN_SECS {
                    return None;
                }
                return Some(json!({
                    "task_id": task.id,
                    "age_secs": total_age,
                    "idle_secs": idle_age,
                    "severity": if idle_age >= STUCK_GATING_HIGH_SECS { "high" } else { "medium" },
                    "cause": "audit_or_worker_running",
                }));
            }
            if !factory_paused && idle_age >= STUCK_GATING_WARN_SECS {
                return Some(json!({
                    "task_id": task.id,
                    "age_secs": total_age,
                    "idle_secs": idle_age,
                    "severity": "high",
                    "cause": "orphaned_no_runner",
                }));
            }
            return None;
        }
    }

    if factory_paused && !has_run {
        return None;
    }

    // Active live audit/worker run inside Gating whose stream is actively moving
    // is not stuck (the 3h `gating_too_long` ceiling and `stalled_workers` still guard it).
    if has_run && !has_stalled_run && (has_live_stream || idle_age < STUCK_GATING_HIGH_SECS) {
        return None;
    }

    // Use total_age when spinning (`>=3` CLEAR gates) or when the entire pool is
    // dead/cooling (0 available AND 0 leased); normal all-leased peak uses idle_age.
    let spinning_or_starved = recent_clear_gates >= GATING_SPIN_MIN_GATES
        || (acct_pool.total_accounts > 0
            && acct_pool.total_available == 0
            && acct_pool.total_leased == 0);
    let eff_age = if spinning_or_starved {
        total_age
    } else {
        idle_age
    };
    let warn_floor = if !spinning_or_starved && !has_run && last_was_gate {
        POST_GATE_IDLE_WARN_SECS
    } else {
        STUCK_GATING_WARN_SECS
    };
    if eff_age < warn_floor {
        return None;
    }
    let sev = if eff_age >= STUCK_GATING_HIGH_SECS {
        "high"
    } else {
        "medium"
    };
    let cause = classify_gating_cause(acct_pool, slot_probe, has_run);
    Some(json!({
        "task_id": task.id,
        "age_secs": total_age,
        "idle_secs": idle_age,
        "severity": sev,
        "cause": cause,
    }))
}

fn is_cross_audit_fail_verdict(p: &Value) -> bool {
    p.get("verdict").and_then(Value::as_str).is_some_and(|v| {
        let l = v.trim().to_ascii_lowercase();
        l == "fail" || l == "failed" || l.starts_with("fail:") || l.starts_with("fail ")
    })
}

pub(super) fn eval_rework_churn(
    task: &Task,
    runs: &[RunRecord],
    events: &[FactoryEvent],
    baseline: Option<ReworkBaseline>,
) -> Option<(String, bool)> {
    let ep_start = baseline.map_or(0, |b| b.episode_start);
    // Count only non-audit (coding) runs toward churn so multi-reviewer
    // Dual-Review turns never inflate the run counter.
    let coding_runs_ep = runs
        .iter()
        .filter(|r| r.started_at >= ep_start && !is_audit_executor(&r.executor))
        .count() as u64;
    let mut afails_ep = 0u64;
    for ev in events {
        if ev.kind == EventKind::CrossAudit
            && ev.task_id.as_deref() == Some(task.id.as_str())
            && ev.created_at >= ep_start
            && let Ok(p) = serde_json::from_str::<Value>(&ev.payload_json)
        {
            let skip = p.get("short_circuited").and_then(Value::as_bool) == Some(true)
                || p.get("retry").and_then(Value::as_bool) == Some(true)
                || p.get("reused_from").is_some_and(|v| !v.is_null());
            if !skip && is_cross_audit_fail_verdict(&p) {
                afails_ep += 1;
            }
        }
    }
    // For legacy reset events written before `#105` (no `unblock_cycles` field),
    // anchor `base_cyc` to `task.unblock_cycles` (`delta_cyc = 0`) and judge
    // churn strictly by in-episode coding runs and audit failures.
    let base_cyc = match baseline {
        Some(ReworkBaseline {
            baseline_cycles: Some(c),
            ..
        }) => c,
        Some(_) => task.unblock_cycles,
        None => 0,
    };
    let delta_cyc = task.unblock_cycles.saturating_sub(base_cyc);
    let no_activity_after_reset = baseline.is_some() && coding_runs_ep == 0 && afails_ep == 0;
    if no_activity_after_reset
        || (delta_cyc < REWORK_CHURN_MIN_CYCLES && afails_ep < 3 && coding_runs_ep < 8)
    {
        return None;
    }
    let severe = afails_ep >= 3 || coding_runs_ep >= 10;
    let label = if base_cyc > 0 {
        format!(
            "{} (cyc={} [lifetime={}], runs={}, audit_fail={})",
            task.id, delta_cyc, task.unblock_cycles, coding_runs_ep, afails_ep
        )
    } else {
        format!(
            "{} (cyc={}, runs={}, audit_fail={})",
            task.id, delta_cyc, coding_runs_ep, afails_ep
        )
    };
    Some((label, severe))
}

/// Counts live running runs for `task_id`.
pub(super) fn has_live_run(runs_by_task: &HashMap<String, Vec<RunRecord>>, task_id: &str) -> bool {
    runs_by_task
        .get(task_id)
        .is_some_and(|rs| rs.iter().any(|r| r.status == RunStatus::Running))
}

/// Evaluates whether the account pool is genuinely degraded/exhausted.
/// Normal full saturation (`leased > 0, cooling == 0`) is productive work and
/// must not page even when queued tasks log `waiting_for_account`.
pub(super) fn account_pool_exhaustion_severity(
    ap: &AccountPoolSummary,
    open_ready_or_gating: usize,
    open_gating_count: usize,
) -> Option<&'static str> {
    fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
        v.get(k).and_then(Value::as_str).unwrap_or("?")
    }
    let u64_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let is_aux = |prov: &str| {
        matches!(
            aaf_domain::pipeline::normalize_executor_id(prov).as_str(),
            "antigravity"
        )
    };
    let has_primary = ap
        .by_provider
        .iter()
        .any(|p| !is_aux(str_of(p, "provider")));
    // Primary provider with zero free seats AND at least half its seats cooling
    // (avoids paging when 2/3 Claude seats are productively leased and 1 is cooling).
    let primary_majority_cooling = ap.by_provider.iter().any(|p| {
        let tot = u64_of(p, "total");
        let cool = u64_of(p, "cooling");
        !is_aux(str_of(p, "provider"))
            && tot > 0
            && u64_of(p, "available") == 0
            && cool > 0
            && cool.saturating_mul(2) >= tot
    });
    let primary_all_cooling = ap.by_provider.iter().any(|p| {
        !is_aux(str_of(p, "provider"))
            && u64_of(p, "total") > 0
            && u64_of(p, "available") == 0
            && u64_of(p, "leased") == 0
    });
    let aux_all_cooling = ap.by_provider.iter().any(|p| {
        is_aux(str_of(p, "provider"))
            && u64_of(p, "total") > 0
            && u64_of(p, "available") == 0
            && u64_of(p, "leased") == 0
            && u64_of(p, "cooling") == u64_of(p, "total")
    });
    let all_pool_dead = ap.total_accounts > 0 && ap.total_available == 0 && ap.total_leased == 0;
    let severely_degraded = all_pool_dead || primary_all_cooling || primary_majority_cooling;
    let waiting_while_degraded = ap.waiting_for_account > 0 && severely_degraded;

    let emit = waiting_while_degraded
        || (open_ready_or_gating > 0 && severely_degraded)
        || (open_gating_count > 0 && aux_all_cooling);
    if !emit {
        return None;
    }
    let high = (open_ready_or_gating > 0 && (all_pool_dead || primary_all_cooling))
        || (ap.waiting_for_account >= 3 && (all_pool_dead || primary_all_cooling))
        || (open_gating_count > 0 && !has_primary && aux_all_cooling);
    Some(if high { "high" } else { "medium" })
}
