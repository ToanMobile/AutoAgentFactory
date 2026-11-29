#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

use aaf_domain::account::{AccountProfile, AccountState, ProviderKind};
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::run::{RunRecord, RunStatus};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::telemetry::ReportWindow;
use serde_json::json;

use super::{OpsInput, collect_ops_diagnostics};
use crate::cmd::report::empty_report;

fn gating_task(id: &str, updated_at: i64) -> Task {
    let mut t = Task::new_root(
        id,
        "/repo",
        "gating task",
        ImmutableSpec {
            description: "d".into(),
            acceptance: vec!["a".into()],
        },
        Priority::P2,
        updated_at,
    );
    t.state = TaskState::Gating;
    t.updated_at = updated_at;
    t
}

fn eval_ops(
    tasks: &[Task],
    runs_by_task: &HashMap<String, Vec<RunRecord>>,
    diag: &serde_json::Value,
    now: i64,
) -> serde_json::Value {
    let report = empty_report(ReportWindow {
        since: Some(now - 86_400),
        now,
    });
    collect_ops_diagnostics(&OpsInput {
        data_dir: None,
        tasks,
        runs_by_task,
        events: &[],
        reset_events: &[],
        accounts: &[],
        blocked_upstream: &[],
        report: &report,
        token_diagnostics: diag,
        breakdown: &[],
        since: Some(now - 86_400),
        now,
    })
}

fn burn_diag(
    paused: Option<i64>,
    cap: u64,
    tok: u64,
    frozen: bool,
    global: bool,
    probing: bool,
) -> serde_json::Value {
    json!({"burn_rate": {
        "cost_paused_until": paused, "daily_token_cap": cap, "tokens_last_24h": tok,
        "factory_frozen": frozen, "global_frozen": global, "repo_probing": probing
    }})
}

#[test]
fn cost_paused_suppresses_idle_stuck_gating_but_keeps_active_stale_and_probe() {
    let now = 200_000_i64;
    let tasks = vec![gating_task("t-idle", now - 4_000)];
    let empty_runs = HashMap::new();

    // 1. Live cost_paused (usage >= cap > 0) suppresses idle gating alert.
    let paused_diag = burn_diag(Some(now + 3_600), 1_000, 1_200, false, false, false);
    let out = eval_ops(&tasks, &empty_runs, &paused_diag, now);
    assert!(
        out["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !out["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["code"] == "stuck_gating_tasks")
    );

    // 2. If a run is still actively running inside gating, keep reporting stuck_gating.
    let mut active_runs = HashMap::new();
    active_runs.insert(
        "t-idle".to_string(),
        vec![running_run(
            "r1",
            "t-idle",
            "cross-audit",
            None,
            now - 3_000,
        )],
    );
    assert_eq!(
        eval_ops(&tasks, &active_runs, &paused_diag, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 3. Stale cost_paused (user raised cap above 24h usage) MUST NOT suppress.
    let cap_raised = burn_diag(Some(now + 3_600), 5_000, 1_200, false, false, false);
    assert_eq!(
        eval_ops(&tasks, &empty_runs, &cap_raised, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 4. Repo in `probe` mode is actively running 1 probe task -> MUST NOT suppress.
    let probing = burn_diag(None, 1_000, 0, true, false, true);
    assert_eq!(
        eval_ops(&tasks, &empty_runs, &probing, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5. Global freeze suppresses idle gating alert.
    let global_frozen = burn_diag(None, 0, 0, true, true, false);
    assert!(
        eval_ops(&tasks, &empty_runs, &global_frozen, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn active_gate_heartbeat_suppresses_false_idle_gating_only_for_that_repo() {
    let dir = tempfile::tempdir().unwrap();
    let now = 200_000_i64;
    let empty_runs = HashMap::new();
    let active_diag = json!({
        "burn_rate": {
            "cost_paused_until": null,
            "daily_token_cap": 0,
            "tokens_last_24h": 0,
            "factory_frozen": false,
            "global_frozen": false,
            "repo_probing": false
        }
    });
    let mut t1 = gating_task("t-repo-a-1", now - 2_000);
    t1.repo_root = "/repo-a".into();
    let mut t2 = gating_task("t-repo-a-2", now - 2_500);
    t2.repo_root = "/repo-a".into();
    let mut t3 = gating_task("t-repo-b-1", now - 2_500);
    t3.repo_root = "/repo-b".into();
    let tasks = vec![t1, t2, t3];

    let _guard = aaf_engine::throttle::GateActiveGuard::enter(dir.path(), "/repo-a", "t-repo-a-1");
    let report = empty_report(ReportWindow {
        since: Some(now - 86_400),
        now,
    });
    let out = collect_ops_diagnostics(&OpsInput {
        data_dir: Some(dir.path()),
        tasks: &tasks,
        runs_by_task: &empty_runs,
        events: &[],
        reset_events: &[],
        accounts: &[],
        report: &report,
        token_diagnostics: &active_diag,
        breakdown: &[],
        blocked_upstream: &[],
        since: Some(now - 86_400),
        now,
    });
    let stuck = out["speed"]["stuck_gating_tasks"].as_array().unwrap();
    // Both repo-a tasks (running + queued behind sibling) are healthy -> 0 anomalies for repo-a.
    // Only repo-b (no active gate marker) reports idle_post_gate_no_run.
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    assert_eq!(stuck[0]["task_id"], "t-repo-b-1");
    assert_eq!(stuck[0]["cause"], "idle_post_gate_no_run");
}

fn acct(id: &str, provider: ProviderKind, cooldown_until: Option<i64>) -> AccountState {
    AccountState {
        profile: AccountProfile {
            id: id.into(),
            name: id.into(),
            provider,
            config_dir: "/tmp/cfg".into(),
        },
        cooldown_until,
    }
}

fn running_run(
    id: &str,
    task_id: &str,
    exec: &str,
    acct_id: Option<&str>,
    started_at: i64,
) -> RunRecord {
    RunRecord {
        id: id.into(),
        task_id: task_id.into(),
        account_id: acct_id.map(str::to_string),
        executor: exec.into(),
        worktree_path: "/tmp/wt".into(),
        branch: format!("aaf/{task_id}"),
        status: RunStatus::Running,
        exit_code: None,
        tokens_in: 0,
        tokens_out: 0,
        started_at,
        ended_at: None,
    }
}

#[test]
fn prod_snapshot_2026_11_29_no_false_alerts() {
    let dir = tempfile::tempdir().unwrap();
    let streams = dir.path().join("streams");
    let sup_logs = dir.path().join("supervisor-logs");
    std::fs::create_dir_all(&streams).unwrap();
    std::fs::create_dir_all(&sup_logs).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    // 1. Saturated healthy pool: 3/3 claude + 1/1 antigravity leased, 0 cooling,
    // plus supervisor log showing 9 ready tasks waiting behind active workers.
    let accounts = vec![
        acct("cc-1", ProviderKind::ClaudeCode, None),
        acct("cc-2", ProviderKind::ClaudeCode, None),
        acct("cc-3", ProviderKind::ClaudeCode, None),
        acct("gk-1", ProviderKind::Grok, None),
        acct("ag-1", ProviderKind::Antigravity, None),
    ];
    std::fs::write(
        sup_logs.join("GeelyEx2-511a5bd6.log"),
        "0 agent run(s), 0 gate run(s): 0 done, 9 waiting for an account\n",
    )
    .unwrap();

    // 2. t-b673085d: in Gating 23m total, GateResult arrived 41s ago.
    let t_gate = gating_task("t-b673085d", now - 23 * 60);
    // 3. t-336cbb71-s1: legacy pre-#105 unblock (no `unblock_cycles` in event) + 1 coding run.
    let mut t_unblocked = gating_task("t-336cbb71-s1", now - 60);
    t_unblocked.state = TaskState::Running;
    t_unblocked.unblock_cycles = 6;
    // 4. t-ce9d5634: real Claude stream with `tool_use` COVERED BY `assistant` + `usage` lines!
    let mut t_slot = gating_task("t-ce9d5634", now - 26 * 60);
    t_slot.state = TaskState::Running;
    let slot_stream = [
        json!({"ts": now, "type": "tool_use", "tool": "Bash", "target": "cd /wt && aaf slot --timeout 330 -- ./gradlew :app:testDebugUnitTest"}),
        json!({"ts": now + 1, "type": "assistant", "target": "Running scoped Gradle tests"}),
        json!({"ts": now + 1, "type": "usage", "target": "tokens_in=135530 tokens_out=261"}),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(streams.join("run-slot.jsonl"), format!("{slot_stream}\n")).unwrap();
    // 5. t-done: 1 done task costing 310K while total_tokens across WIP tasks is 1.22M.
    let mut t_done = gating_task("t-done", now - 300);
    t_done.state = TaskState::Done;
    let mut done_run = running_run("r-done", "t-done", "claude", None, now - 900);
    done_run.status = RunStatus::Succeeded;
    done_run.tokens_in = 280_000;
    done_run.tokens_out = 30_000;
    done_run.ended_at = Some(now - 300);

    let mut runs_by_task: HashMap<String, Vec<RunRecord>> = HashMap::new();
    runs_by_task.insert("t-done".into(), vec![done_run]);
    runs_by_task.insert(
        "t-ce9d5634".into(),
        vec![running_run(
            "run-slot",
            "t-ce9d5634",
            "claude",
            Some("cc-1"),
            now - 1_500,
        )],
    );
    runs_by_task.insert(
        "t-336cbb71-s1".into(),
        vec![
            running_run("run-u1", "t-336cbb71-s1", "claude", Some("cc-2"), now - 60),
            running_run("run-c3", "t-other-c", "claude", Some("cc-3"), now - 60),
            // Non-streaming antigravity run WITHOUT stream file yet (missing-stream uses 900s).
            running_run(
                "run-ag-nostream",
                "t-other-a",
                "antigravity",
                Some("ag-1"),
                now,
            ),
        ],
    );
    let eval_now = now + 443;
    let fresh_mtime =
        std::time::UNIX_EPOCH + std::time::Duration::from_secs((eval_now - 10) as u64);
    for name in ["run-u1.jsonl", "run-c3.jsonl"] {
        let p = streams.join(name);
        std::fs::write(&p, "{}\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(fresh_mtime)
            .unwrap();
    }
    // 3 FAILED gates in 30m must NOT trigger `gating_spin_loop`.
    let mut events = vec![
        FactoryEvent::new(
            EventKind::GateResult,
            json!({"status": "CLEAR", "mechanical_score": 100, "duration_ms": 502_000}).to_string(),
            eval_now - 41,
        )
        .for_task("t-b673085d"),
    ];
    for off in [600, 400, 200] {
        events.push(
            FactoryEvent::new(
                EventKind::GateResult,
                json!({"status": "FAILED", "mechanical_score": 0}).to_string(),
                eval_now - off,
            )
            .for_task("t-b673085d"),
        );
    }
    // Historical pre-#105 reset outside 24h passed via `reset_events` (no `unblock_cycles` field).
    let reset_events = vec![
        FactoryEvent::new(
            EventKind::TaskStateChanged,
            json!({"to": "ready", "was": "blocked", "budget_reset": true}).to_string(),
            eval_now - 100_000,
        )
        .for_task("t-336cbb71-s1"),
    ];

    let mut report = empty_report(ReportWindow {
        since: Some(eval_now - 86_400),
        now: eval_now,
    });
    report.autonomy.gate_tasks_evaluated = 5;
    report.autonomy.gate_avg_duration_ms = Some(502_000);
    let out = collect_ops_diagnostics(&OpsInput {
        data_dir: Some(dir.path()),
        tasks: &[t_gate, t_unblocked, t_slot, t_done],
        runs_by_task: &runs_by_task,
        events: &events,
        reset_events: &reset_events,
        accounts: &accounts,
        blocked_upstream: &[],
        report: &report,
        token_diagnostics: &json!({"summary": {"total_tokens": 1_215_116, "tokens_in": 927_414, "tokens_out": 287_702}}),
        breakdown: &[],
        since: Some(eval_now - 86_400),
        now: eval_now,
    });
    assert_eq!(out["efficiency"]["tokens_per_done"], 310_000);
    let codes: Vec<&str> = out["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["code"].as_str())
        .collect();
    for forbidden in [
        "account_pool_exhausted",
        "stuck_gating_tasks",
        "stalled_worker",
        "long_running_worker",
        "high_rework_churn",
        "gating_spin_loop",
        "slow_gate_avg",
        "high_tokens_per_done",
    ] {
        assert!(
            !codes.contains(&forbidden),
            "false positive {forbidden} in snapshot: {out}"
        );
    }
}

#[test]
fn anti_blind_spot_real_pool_exhaustion_gating_stuck_and_rework_churn_still_fire() {
    let dir = tempfile::tempdir().unwrap();
    let streams = dir.path().join("streams");
    std::fs::create_dir_all(&streams).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // 1. Primary provider all-cooling with open gating task -> HIGH account_pool_exhausted.
    let accounts = vec![
        acct("cc-1", ProviderKind::ClaudeCode, Some(now + 600)),
        acct("cc-2", ProviderKind::ClaudeCode, Some(now + 600)),
        acct("gk-1", ProviderKind::Grok, None),
    ];
    // 2. t-post-idle: GateResult 11m ago (> 600s POST_GATE_IDLE_WARN_SECS) -> stuck_gating medium.
    let t_post_idle = gating_task("t-post-idle", now - 25 * 60);
    // 3. t-3h: 3.1h in gating even with recent GateResult -> stuck_gating high (gating_too_long).
    let t_3h = gating_task("t-3h", now - 3 * 3600 - 600);
    // 4. t-churn-post-reset: reset at cyc=6, now cyc=10 (delta=4) with 2 coding runs -> high_rework_churn.
    let mut t_churn = gating_task("t-churn-post-reset", now - 120);
    t_churn.state = TaskState::Ready;
    t_churn.unblock_cycles = 10;

    // 5. Older `aaf slot` call followed by a NEW non-slot hung Bash command must NOT leak slot grace!
    let leaked_stream = [
        json!({"ts": now - 30, "type": "tool_use", "tool": "Bash", "target": "aaf slot -- echo done"}),
        json!({"ts": now - 10, "type": "usage", "target": "tokens_in=100 tokens_out=10"}),
        json!({"ts": now, "type": "tool_use", "tool": "Bash", "target": "./gradlew hungTask"}),
        json!({"ts": now, "type": "usage", "target": "tokens_in=200 tokens_out=20"}),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(streams.join("r-hung.jsonl"), format!("{leaked_stream}\n")).unwrap();

    let eval_now = now + 400;
    let mut runs_by_task: HashMap<String, Vec<RunRecord>> = HashMap::new();
    runs_by_task.insert(
        "t-churn-post-reset".into(),
        vec![
            running_run("r-hung", "t-churn-post-reset", "claude", None, now - 300),
            running_run("r-c2", "t-churn-post-reset", "claude", None, now - 100),
        ],
    );
    std::fs::write(streams.join("r-c2.jsonl"), "{}\n").unwrap();
    let events = vec![
        FactoryEvent::new(
            EventKind::GateResult,
            json!({"status": "CLEAR", "mechanical_score": 100}).to_string(),
            eval_now - 660,
        )
        .for_task("t-post-idle"),
        FactoryEvent::new(
            EventKind::GateResult,
            json!({"status": "CLEAR", "mechanical_score": 100}).to_string(),
            eval_now - 30,
        )
        .for_task("t-3h"),
        FactoryEvent::new(
            EventKind::TaskStateChanged,
            json!({"to": "ready", "was": "blocked", "budget_reset": true, "unblock_cycles": 6})
                .to_string(),
            now - 1000,
        )
        .for_task("t-churn-post-reset"),
    ];
    let report = empty_report(ReportWindow {
        since: Some(eval_now - 86_400),
        now: eval_now,
    });
    let out = collect_ops_diagnostics(&OpsInput {
        data_dir: Some(dir.path()),
        tasks: &[t_post_idle, t_3h, t_churn],
        runs_by_task: &runs_by_task,
        events: &events,
        reset_events: &[],
        accounts: &accounts,
        blocked_upstream: &[],
        report: &report,
        token_diagnostics: &json!({"summary": {}}),
        breakdown: &[],
        since: Some(eval_now - 86_400),
        now: eval_now,
    });
    let alerts = out["alerts"].as_array().unwrap();
    let pool = alerts
        .iter()
        .find(|a| a["code"] == "account_pool_exhausted")
        .unwrap();
    assert_eq!(pool["severity"], "high");

    let stalled = out["speed"]["stalled_workers"].as_array().unwrap();
    let hung = stalled
        .iter()
        .find(|w| w["run_id"] == "r-hung")
        .expect("non-slot Bash after earlier aaf slot must still stall at 400s");
    assert_eq!(hung["waiting_on_slot"], false);

    let stuck = out["speed"]["stuck_gating_tasks"].as_array().unwrap();
    assert_eq!(stuck.len(), 2, "{stuck:?}");
    assert_eq!(
        stuck
            .iter()
            .find(|s| s["task_id"] == "t-post-idle")
            .unwrap()["severity"],
        "medium"
    );
    let s_3h = stuck.iter().find(|s| s["task_id"] == "t-3h").unwrap();
    assert_eq!(s_3h["severity"], "high");
    assert_eq!(s_3h["cause"], "gating_too_long");

    let churn = alerts
        .iter()
        .find(|a| a["code"] == "high_rework_churn")
        .unwrap();
    assert!(
        churn["detail"]
            .as_str()
            .unwrap()
            .contains("cyc=4 [lifetime=10]"),
        "expected delta churn label: {churn}"
    );
}

#[test]
fn partial_cooldown_live_streaming_gating_and_gating_burn_do_not_false_alert() {
    let dir = tempfile::tempdir().unwrap();
    let (streams, sup) = (
        dir.path().join("streams"),
        dir.path().join("supervisor-logs"),
    );
    std::fs::create_dir_all(&streams).unwrap();
    std::fs::create_dir_all(&sup).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // 1/3 Claude cooling while 2/3 leased + 9 queued -> NOT exhausted.
    let accounts = vec![
        acct("cc-1", ProviderKind::ClaudeCode, None),
        acct("cc-2", ProviderKind::ClaudeCode, None),
        acct("cc-3", ProviderKind::ClaudeCode, Some(now + 300)),
        acct("gk-1", ProviderKind::Grok, None),
    ];
    std::fs::write(sup.join("repo.log"), "0 done, 9 waiting for an account\n").unwrap();
    // 46-min live streaming cross-audit inside Gating + 2.5M burn with 0 done.
    let t_live_rev = gating_task("t-live-rev", now - 46 * 60);
    std::fs::write(streams.join("r-rev.jsonl"), "{}\n").unwrap();
    std::fs::write(streams.join("r-c2.jsonl"), "{}\n").unwrap();
    let mut runs = HashMap::new();
    runs.insert(
        "t-live-rev".into(),
        vec![
            running_run(
                "r-rev",
                "t-live-rev",
                "cross-audit",
                Some("cc-1"),
                now - 46 * 60,
            ),
            running_run("r-c2", "t-other", "claude", Some("cc-2"), now - 300),
        ],
    );
    let report = empty_report(ReportWindow {
        since: Some(now - 86_400),
        now,
    });
    let out = collect_ops_diagnostics(&OpsInput {
        data_dir: Some(dir.path()),
        tasks: &[t_live_rev],
        runs_by_task: &runs,
        events: &[],
        reset_events: &[],
        accounts: &accounts,
        blocked_upstream: &[],
        report: &report,
        token_diagnostics: &json!({"summary": {"total_tokens": 2_500_000}}),
        breakdown: &[],
        since: Some(now - 86_400),
        now,
    });
    let codes: Vec<&str> = out["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["code"].as_str())
        .collect();
    for c in [
        "account_pool_exhausted",
        "stuck_gating_tasks",
        "high_burn_zero_done",
    ] {
        assert!(!codes.contains(&c), "unexpected {c} in {out}");
    }
}
