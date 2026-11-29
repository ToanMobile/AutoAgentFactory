#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

use aaf_domain::budget::RootBudget;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::pipeline::CostGuardConfig;
use aaf_domain::ports::{
    BudgetStore, EventSink, KvStore, META_COST_PAUSED_UNTIL, RunStore, TaskStore,
};
use aaf_domain::run::{RunRecord, RunStatus};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::db::Db;
use serde_json::json;
use tempfile::tempdir;

use super::{DiagnosticsCtx, collect_token_diagnostics};

fn mk_task(id: &str, now: i64) -> Task {
    Task::new_root(
        id,
        "/repo/demo",
        format!("Task {id}"),
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ac".into()],
        },
        Priority::P1,
        now,
    )
}

fn mk_run(
    id: &str,
    task_id: &str,
    exec: &str,
    status: RunStatus,
    tin: u64,
    tout: u64,
    started: i64,
) -> RunRecord {
    RunRecord {
        id: id.into(),
        task_id: task_id.into(),
        account_id: Some("acct-1".into()),
        executor: exec.into(),
        worktree_path: "/tmp/wt".into(),
        branch: format!("aaf/{task_id}"),
        status,
        exit_code: Some(if status == RunStatus::Succeeded { 0 } else { 1 }),
        tokens_in: tin,
        tokens_out: tout,
        started_at: started,
        ended_at: (status != RunStatus::Running).then_some(started + 60),
    }
}

fn group_runs(runs: Vec<RunRecord>, since: Option<i64>) -> HashMap<String, Vec<RunRecord>> {
    let mut map: HashMap<String, Vec<RunRecord>> = HashMap::new();
    for r in runs {
        if since.is_none_or(|c| r.started_at >= c) {
            map.entry(r.task_id.clone()).or_default().push(r);
        }
    }
    map
}

#[test]
fn rejected_audit_is_not_wasted_and_window_and_alerts_are_accurate() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let now = 2_000_000;
    let t1 = mk_task("t-1", now - 1000);
    db.insert_task(&t1).unwrap();
    let all_runs = vec![
        // Outside 24h window -> excluded
        mk_run(
            "r-old",
            "t-1",
            "claude",
            RunStatus::Succeeded,
            900_000,
            100_000,
            now - 200_000,
        ),
        mk_run(
            "r-ok",
            "t-1",
            "claude",
            RunStatus::Succeeded,
            90_000,
            10_000,
            now - 600,
        ),
        mk_run(
            "r-to",
            "t-1",
            "claude",
            RunStatus::TimedOut,
            350_000,
            10_000,
            now - 500,
        ),
        mk_run(
            "r-au1",
            "t-1",
            "cross-audit",
            RunStatus::Succeeded,
            130_000,
            10_000,
            now - 400,
        ),
        // P1-1: cross-audit returning FAIL must NOT count as wasted!
        mk_run(
            "r-au2",
            "t-1",
            "cross-audit",
            RunStatus::Failed,
            130_000,
            10_000,
            now - 300,
        ),
        mk_run(
            "r-au3",
            "t-1",
            "cross-audit",
            RunStatus::Succeeded,
            130_000,
            10_000,
            now - 200,
        ),
        mk_run(
            "r-au4",
            "t-1",
            "cross-audit",
            RunStatus::Succeeded,
            130_000,
            10_000,
            now - 100,
        ),
    ];
    for r in &all_runs {
        db.insert_run(r).unwrap();
    }
    for ts in [now - 350, now - 250] {
        let ev = FactoryEvent::new(
            EventKind::CrossAudit,
            json!({
                "phase": "post_gate",
                "verdict": "fail: score 85 < 95",
                "tree_fp": "git-tree:abc123",
                "config_hash": "cfg-1",
                "retry": false
            })
            .to_string(),
            ts,
        )
        .for_task("t-1");
        db.emit(&ev).unwrap();
    }
    db.put_budget(&RootBudget {
        root_id: "t-1".into(),
        tokens_used: 850_000,
        token_limit: 1_000_000,
        wall_secs_used: 1200,
        wall_secs_limit: 3600,
        cycles_used: 1,
        cycles_limit: 5,
        frozen: false,
    })
    .unwrap();

    let runs_map = group_runs(all_runs, Some(now - 86_400));
    let (diag, extras) = collect_token_diagnostics(
        &db,
        &[t1],
        &runs_map,
        Some(now - 86_400),
        now,
        DiagnosticsCtx {
            data_dir: Some(dir.path()),
            cost_guard: CostGuardConfig {
                daily_token_cap: 1_100_000,
                spike_factor: 2,
            },
            run_timeout_secs: 1800,
            ..DiagnosticsCtx::default()
        },
    );
    assert_eq!(diag["summary"]["total_tokens"], 1_020_000);
    // P1-1: only r-to (360k) is wasted; r-au2 (140k) is audit_rejected_tokens
    assert_eq!(diag["summary"]["wasted_tokens"], 360_000);
    assert_eq!(diag["summary"]["audit_rejected_tokens"], 140_000);
    assert_eq!(diag["summary"]["audit_rejected_runs"], 1);
    assert_eq!(diag["summary"]["timed_out_tokens"], 360_000);
    assert_eq!(diag["summary"]["audit_tokens"], 560_000);
    assert_eq!(diag["summary"]["duplicate_audit_groups"], 1);

    let codes: Vec<&str> = diag["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["code"].as_str())
        .collect();
    for expected in [
        "cost_guard_24h_near",
        "cost_guard_1h_spike",
        "high_wasted_tokens",
        "high_audit_overhead",
        "duplicate_post_gate_audit",
        "root_budget_near_limit",
        "single_run_spike",
    ] {
        assert!(codes.contains(&expected), "missing {expected} in {codes:?}");
    }
    // P3-4: timeout_token_burn suppressed when timeouts are 100% of already-alerted waste
    assert!(!codes.contains(&"timeout_token_burn"));

    let te = extras.get("t-1").unwrap();
    assert_eq!(te.wasted_tokens, 360_000);
    assert_eq!(te.audit_rejected_tokens, 140_000);
    assert_eq!(te.duplicate_audits, 1);
}

#[test]
fn stale_cost_pause_inconclusive_retry_and_stale_running_are_handled_accurately() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let now = 2_000_000;
    let mut t_done = mk_task("t-done", now - 5000);
    t_done.state = TaskState::Done;
    let t_open = mk_task("t-open", now - 5000);
    db.insert_task(&t_done).unwrap();
    db.insert_task(&t_open).unwrap();

    // P1-3: past META_COST_PAUSED_UNTIL must NOT trigger cost_paused alert
    db.set_meta(META_COST_PAUSED_UNTIL, &(now - 300).to_string())
        .unwrap();

    // P2-1: automatic inconclusive retry (`retry: true`) followed by `pass` must NOT flag duplicate
    for (verdict, retry, ts) in [
        ("inconclusive: timeout", true, now - 400),
        ("pass", false, now - 300),
    ] {
        let ev = FactoryEvent::new(
            EventKind::CrossAudit,
            json!({
                "phase": "post_gate",
                "verdict": verdict,
                "tree_fp": "git-tree:same",
                "config_hash": "cfg-1",
                "retry": retry
            })
            .to_string(),
            ts,
        )
        .for_task("t-open");
        db.emit(&ev).unwrap();
    }

    // P2-2: run stuck in `running` for 2 hours triggers `stale_running_runs`
    let runs = vec![
        mk_run(
            "r-au",
            "t-open",
            "cross-audit",
            RunStatus::Succeeded,
            10_000,
            1_000,
            now - 300,
        ),
        mk_run(
            "r-stuck",
            "t-open",
            "claude",
            RunStatus::Running,
            0,
            0,
            now - 7200,
        ),
    ];
    for r in &runs {
        db.insert_run(r).unwrap();
    }
    // P3-5: done root budget near 100% must NOT raise root_budget_near_limit alert
    db.put_budget(&RootBudget {
        root_id: "t-done".into(),
        tokens_used: 980_000,
        token_limit: 1_000_000,
        wall_secs_used: 100,
        wall_secs_limit: 3600,
        cycles_used: 1,
        cycles_limit: 5,
        frozen: false,
    })
    .unwrap();

    let runs_map = group_runs(runs, None);
    let (diag, _) = collect_token_diagnostics(
        &db,
        &[t_done, t_open],
        &runs_map,
        None,
        now,
        DiagnosticsCtx {
            data_dir: Some(dir.path()),
            cost_guard: CostGuardConfig {
                daily_token_cap: 1_000_000,
                spike_factor: 3,
            },
            run_timeout_secs: 1800,
            ..DiagnosticsCtx::default()
        },
    );
    assert!(diag["burn_rate"]["cost_paused_until"].is_null());
    assert_eq!(diag["burn_rate"]["cost_paused_stale"], true);
    assert_eq!(diag["summary"]["duplicate_audit_groups"], 0);
    assert_eq!(diag["summary"]["stale_running_runs"], 1);
    let codes: Vec<&str> = diag["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["code"].as_str())
        .collect();
    assert!(
        !codes.contains(&"cost_paused"),
        "stale pause fired: {codes:?}"
    );
    assert!(
        !codes.contains(&"duplicate_post_gate_audit"),
        "retry flagged: {codes:?}"
    );
    assert!(
        !codes.contains(&"root_budget_near_limit"),
        "done root flagged: {codes:?}"
    );
    assert!(
        codes.contains(&"stale_running_runs"),
        "missing stale_running_runs: {codes:?}"
    );
}

#[test]
fn detects_zero_token_failure_rate_without_false_positive_when_healthy() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let now = 2_000_000;
    let t1 = mk_task("t-z", now - 500);
    db.insert_task(&t1).unwrap();
    let mut runs = Vec::new();
    for idx in 0..6 {
        runs.push(mk_run(
            &format!("rk-{idx}"),
            "t-z",
            "claude",
            RunStatus::Killed,
            0,
            0,
            now - 100 - idx,
        ));
    }
    for idx in 0..4 {
        runs.push(mk_run(
            &format!("ro-{idx}"),
            "t-z",
            "claude",
            RunStatus::Succeeded,
            10_000,
            2_000,
            now - 50 - idx,
        ));
    }
    for r in &runs {
        db.insert_run(r).unwrap();
    }
    let runs_map = group_runs(runs, None);
    let (diag, _) =
        collect_token_diagnostics(&db, &[t1], &runs_map, None, now, DiagnosticsCtx::default());
    let codes: Vec<&str> = diag["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["code"].as_str())
        .collect();
    assert!(codes.contains(&"zero_token_failures"), "got {codes:?}");
    assert!(!codes.contains(&"high_wasted_tokens"));
}

#[test]
fn reused_from_replay_unmeasured_leak_wall_budget_and_paused_stale_are_accurate() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let now = 2_000_000;
    let t1 = mk_task("t-b2", now - 7200);
    db.insert_task(&t1).unwrap();

    // Gói B2 crash-replay event (`reused_from`) must NOT trigger duplicate_post_gate_audit.
    for (extra, ts) in [
        (json!({}), now - 500),
        (json!({ "reused_from": 1 }), now - 400),
    ] {
        let mut payload = json!({
            "phase": "post_gate",
            "verdict": "fail: score 60",
            "tree_fp": "git-tree:b2",
            "config_hash": "cfg-b2"
        });
        if let (Some(dst), Some(src)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        db.emit(
            &FactoryEvent::new(EventKind::CrossAudit, payload.to_string(), ts).for_task("t-b2"),
        )
        .unwrap();
    }

    // Two long (>=30s) 0/0-token killed runs trigger `unmeasured_token_leak`.
    let mut r1 = mk_run("r-u1", "t-b2", "claude", RunStatus::Killed, 0, 0, now - 600);
    r1.ended_at = Some(now - 300);
    let mut r2 = mk_run(
        "r-u2",
        "t-b2",
        "claude",
        RunStatus::TimedOut,
        0,
        0,
        now - 400,
    );
    r2.ended_at = Some(now - 100);
    let r_stuck = mk_run(
        "r-st",
        "t-b2",
        "claude",
        RunStatus::Running,
        0,
        0,
        now - 7200,
    );
    let runs = vec![r1, r2, r_stuck];
    for r in &runs {
        db.insert_run(r).unwrap();
    }
    // Root budget with token_limit == 0 but wall_secs near limit must still alert!
    db.put_budget(&RootBudget {
        root_id: "t-b2".into(),
        tokens_used: 0,
        token_limit: 0,
        wall_secs_used: 3300,
        wall_secs_limit: 3600,
        cycles_used: 1,
        cycles_limit: 5,
        frozen: false,
    })
    .unwrap();

    let runs_map = group_runs(runs, None);
    let (diag, _) = collect_token_diagnostics(
        &db,
        &[t1],
        &runs_map,
        None,
        now,
        DiagnosticsCtx {
            supervisor_paused: true,
            ..DiagnosticsCtx::default()
        },
    );
    assert_eq!(diag["summary"]["duplicate_audit_groups"], 0);
    assert_eq!(diag["summary"]["unmeasured_long_runs"], 2);
    let alerts = diag["alerts"].as_array().unwrap();
    let codes: Vec<&str> = alerts.iter().filter_map(|a| a["code"].as_str()).collect();
    assert!(
        !codes.contains(&"duplicate_post_gate_audit"),
        "got {codes:?}"
    );
    assert!(codes.contains(&"unmeasured_token_leak"), "got {codes:?}");
    assert!(codes.contains(&"root_budget_near_limit"), "got {codes:?}");
    let stale = alerts
        .iter()
        .find(|a| a["code"] == "stale_running_runs")
        .unwrap();
    assert_eq!(stale["severity"], "medium");
    assert_eq!(stale["active_recent"], false);
}

#[test]
fn calibrated_audit_overhead_and_single_run_spike_avoid_false_positives() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("aaf.db")).unwrap();
    let now = 4_000_000;
    let t1 = mk_task("t-ok", now - 3600);
    db.insert_task(&t1).unwrap();
    let mk = |spec: &[(&str, &str, u64, u64, i64)]| -> Vec<RunRecord> {
        spec.iter()
            .map(|(id, ex, ti, to, off)| {
                mk_run(id, "t-ok", ex, RunStatus::Succeeded, *ti, *to, now - off)
            })
            .collect()
    };

    // Live 11:14 Dual-Review snapshot: 10 audits avg 58.1K (47.8% of 1.22M) and
    // a normal succeeded Android coding run of 218.8K must emit ZERO alerts.
    let normal = mk(&[
        ("r-c1", "claude", 200_000, 18_800, 900),
        ("r-c2", "claude", 200_000, 15_000, 850),
        ("r-c3", "claude", 185_000, 15_200, 800),
        ("r-a1", "cross-audit", 50_000, 8_100, 700),
        ("r-a2", "cross-audit", 50_000, 8_100, 680),
        ("r-a3", "cross-audit", 50_000, 8_100, 660),
        ("r-a4", "cross-audit", 50_000, 8_100, 640),
        ("r-a5", "cross-audit", 50_000, 8_100, 620),
        ("r-a6", "cross-audit", 50_000, 8_100, 600),
        ("r-a7", "cross-audit", 50_000, 8_100, 580),
        ("r-a8", "cross-audit", 50_000, 8_100, 560),
        ("r-a9", "cross-audit", 50_000, 8_100, 540),
        ("r-a10", "cross-audit", 50_000, 8_100, 520),
    ]);
    for r in &normal {
        db.insert_run(r).unwrap();
    }
    let map1 = group_runs(normal, Some(now - 86_400));
    let (d1, _) = collect_token_diagnostics(
        &db,
        std::slice::from_ref(&t1),
        &map1,
        Some(now - 86_400),
        now,
        DiagnosticsCtx::default(),
    );
    let codes: Vec<&str> = d1["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["code"].as_str())
        .collect();
    assert!(!codes.contains(&"high_audit_overhead"), "got {codes:?}");
    assert!(!codes.contains(&"single_run_spike"), "got {codes:?}");

    // Positive anti-blind-spot: 3 bloated audits avg 200K (>= 180K) -> HIGH
    // `high_audit_overhead`, and 650K single run -> HIGH `single_run_spike`.
    let bloated = mk(&[
        ("r-big", "claude", 600_000, 50_000, 300),
        ("r-ba1", "cross-audit", 190_000, 10_000, 200),
        ("r-ba2", "cross-audit", 190_000, 10_000, 150),
        ("r-ba3", "cross-audit", 190_000, 10_000, 100),
    ]);
    for r in &bloated {
        db.insert_run(r).unwrap();
    }
    let map2 = group_runs(bloated, Some(now - 86_400));
    let (d2, _) = collect_token_diagnostics(
        &db,
        &[t1],
        &map2,
        Some(now - 86_400),
        now,
        DiagnosticsCtx::default(),
    );
    let a2 = d2["alerts"].as_array().unwrap();
    assert_eq!(
        a2.iter()
            .find(|a| a["code"] == "high_audit_overhead")
            .unwrap()["severity"],
        "high"
    );
    assert_eq!(
        a2.iter().find(|a| a["code"] == "single_run_spike").unwrap()["severity"],
        "high"
    );
}
