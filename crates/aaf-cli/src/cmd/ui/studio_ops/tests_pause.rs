#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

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
        accounts: &[],
        blocked_upstream: &[],
        report: &report,
        token_diagnostics: diag,
        breakdown: &[],
        since: Some(now - 86_400),
        now,
    })
}

#[test]
fn cost_paused_suppresses_idle_stuck_gating_but_keeps_active_stale_and_probe() {
    let now = 200_000_i64;
    let tasks = vec![gating_task("t-idle", now - 4_000)];
    let empty_runs = HashMap::new();

    // 1. Live cost_paused (usage >= cap > 0) suppresses idle gating alert.
    let paused_diag = json!({
        "burn_rate": {
            "cost_paused_until": now + 3_600,
            "daily_token_cap": 1_000,
            "tokens_last_24h": 1_200,
            "factory_frozen": false,
            "global_frozen": false,
            "repo_probing": false
        }
    });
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
        vec![RunRecord {
            id: "r1".into(),
            task_id: "t-idle".into(),
            account_id: None,
            executor: "cross-audit".into(),
            worktree_path: String::new(),
            branch: "aaf/t-idle".into(),
            status: RunStatus::Running,
            exit_code: None,
            tokens_in: 0,
            tokens_out: 0,
            started_at: now - 3_000,
            ended_at: None,
        }],
    );
    let out_active = eval_ops(&tasks, &active_runs, &paused_diag, now);
    assert_eq!(
        out_active["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 3. Stale cost_paused (user raised cap above 24h usage) MUST NOT suppress.
    let cap_raised = json!({
        "burn_rate": {
            "cost_paused_until": now + 3_600,
            "daily_token_cap": 5_000,
            "tokens_last_24h": 1_200,
            "factory_frozen": false,
            "global_frozen": false,
            "repo_probing": false
        }
    });
    assert_eq!(
        eval_ops(&tasks, &empty_runs, &cap_raised, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 4. Repo in `probe` mode is actively running 1 probe task -> MUST NOT suppress.
    let probing = json!({
        "burn_rate": {
            "cost_paused_until": null,
            "daily_token_cap": 1_000,
            "tokens_last_24h": 0,
            "factory_frozen": true,
            "global_frozen": false,
            "repo_probing": true
        }
    });
    assert_eq!(
        eval_ops(&tasks, &empty_runs, &probing, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5. Global freeze suppresses idle gating alert.
    let global_frozen = json!({
        "burn_rate": {
            "cost_paused_until": null,
            "daily_token_cap": 0,
            "tokens_last_24h": 0,
            "factory_frozen": true,
            "global_frozen": true,
            "repo_probing": false
        }
    });
    assert!(
        eval_ops(&tasks, &empty_runs, &global_frozen, now)["speed"]["stuck_gating_tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}
