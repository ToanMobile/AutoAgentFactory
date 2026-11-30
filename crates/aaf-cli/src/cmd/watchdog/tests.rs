use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use aaf_domain::ports::{RunStore, TaskStore};
use aaf_domain::run::{RunRecord, RunStatus};
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};
use aaf_engine::db::Db;
use clap::Parser;
use serde_json::json;

use super::reconcile::{
    ReconcileEnv, collect_worker_suspects, is_aaf_run_ps_line, run_once_with, scan_ui_log_panics,
};
use super::service::{plist_xml, read_plist_interval, validate_install_exe, validate_interval};
use super::state::{NOTIFY_COOLDOWN_SECS, WatchdogState, load_state, save_state, state_path};
use super::{WatchdogArgs, run};
use crate::ctx::Ctx;

#[derive(Debug, Parser)]
struct TestCli {
    #[command(flatten)]
    args: WatchdogArgs,
}

fn test_ctx(tmp: &Path) -> Ctx {
    Ctx {
        cwd: tmp.to_path_buf(),
        home: tmp.join("home"),
        data_dir: tmp.join("data"),
        config_dir: tmp.join("config"),
        worktrees_dir: tmp.join("worktrees"),
        path_var: std::ffi::OsString::from("/usr/bin:/bin"),
        run_id: None,
        stdin_is_tty: false,
        aaf_env: Vec::new(),
    }
}

fn seed_running_task(data_dir: &Path, task_id: &str, run_id: &str, started_at: i64) {
    fs::create_dir_all(data_dir).unwrap();
    let db = Db::open(&data_dir.join("aaf.db")).unwrap();
    let mut task = Task::new_root(
        task_id,
        "/tmp/repo-watchdog-test",
        "Test task",
        ImmutableSpec {
            description: "desc".into(),
            acceptance: vec!["ok".into()],
        },
        Priority::P1,
        started_at,
    );
    task.state = TaskState::Running;
    db.insert_task(&task).unwrap();
    db.insert_run(&RunRecord {
        id: run_id.to_string(),
        task_id: task_id.to_string(),
        account_id: None,
        executor: "claude".to_string(),
        worktree_path: "/tmp/wt".to_string(),
        branch: "aaf/t1".to_string(),
        status: RunStatus::Running,
        exit_code: None,
        tokens_in: 0,
        tokens_out: 0,
        started_at,
        ended_at: None,
    })
    .unwrap();
}

fn write_looping_stream(data_dir: &Path, run_id: &str, ts: i64, extra: Option<&str>) {
    let streams = data_dir.join("streams");
    fs::create_dir_all(&streams).unwrap();
    let path = streams.join(format!("{run_id}.jsonl"));
    let mut out = String::new();
    for _ in 0..5 {
        out.push_str(&format!(
            "{{\"type\":\"tool_use\",\"ts\":{ts},\"tool\":\"Bash\",\"target\":\"cargo test\"}}\n"
        ));
    }
    if let Some(line) = extra {
        out.push_str(line);
        out.push('\n');
    }
    fs::write(path, out).unwrap();
}

#[test]
fn plist_xml_uses_start_interval_without_keep_alive_and_escapes_xml() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home&user");
    let exe = Path::new("/Users/alex/.cargo/bin/aaf");
    let xml = plist_xml(
        exe,
        &home,
        "/usr/bin:/bin",
        &[("AAF_DATA_DIR", "/tmp/d&1".into())],
        3600,
    );
    assert!(xml.contains("<key>StartInterval</key>\n\t<integer>3600</integer>"));
    assert!(xml.contains("<key>RunAtLoad</key>\n\t<true/>"));
    assert!(!xml.contains("KeepAlive"));
    assert!(xml.contains("<string>watchdog</string>\n\t\t<string>--once</string>"));
    assert!(xml.contains("home&amp;user"));
    assert!(xml.contains("/tmp/d&amp;1"));
    let plist_file = tmp.path().join("wd.plist");
    fs::write(&plist_file, &xml).unwrap();
    assert_eq!(read_plist_interval(&plist_file), Some(3600));
}

#[test]
fn interval_and_cli_mode_validation_enforce_bounds_and_exclusivity() {
    assert!(validate_interval(299).is_err());
    assert!(validate_interval(300).is_ok());
    assert!(validate_interval(1800).is_ok());
    assert!(validate_interval(3600).is_ok());
    assert!(validate_interval(86_401).is_err());

    assert!(TestCli::try_parse_from(["aaf", "--install-service", "--status"]).is_err());
    assert!(TestCli::try_parse_from(["aaf", "--interval", "3600"]).is_err());
    assert!(TestCli::try_parse_from(["aaf", "--install-service", "--interval", "3600"]).is_ok());
    assert!(TestCli::try_parse_from(["aaf", "--once", "--dry-run"]).is_ok());
}

#[test]
fn install_exe_guard_rejects_target_build_binaries() {
    assert!(validate_install_exe(Path::new("/tmp/wt/target/debug/aaf")).is_err());
    assert!(validate_install_exe(Path::new("/tmp/wt/target/release/aaf")).is_err());
    assert!(validate_install_exe(Path::new("/Volumes/Data/Toan/aaf-wt/x/aaf")).is_err());
    assert!(validate_install_exe(Path::new("/Users/alex/.cargo/bin/aaf")).is_ok());
}

#[test]
fn state_persists_with_0600_resets_corrupt_json_and_tracks_cooldown() {
    let tmp = tempfile::tempdir().unwrap();
    let p = state_path(tmp.path());
    let mut st = WatchdogState::default();
    st.update_issue_counts(&["ui_unreachable".into()]);
    assert_eq!(st.consecutive_counts.get("ui_unreachable"), Some(&1));
    assert!(!st.should_notify("ui_unreachable", false, 1000));
    st.update_issue_counts(&["ui_unreachable".into()]);
    assert_eq!(st.consecutive_counts.get("ui_unreachable"), Some(&2));
    assert!(st.should_notify("ui_unreachable", false, 1000));
    st.mark_notified("ui_unreachable", 1000);
    assert!(!st.should_notify("ui_unreachable", false, 1000 + NOTIFY_COOLDOWN_SECS - 1));
    assert!(st.should_notify("ui_unreachable", false, 1000 + NOTIFY_COOLDOWN_SECS));

    save_state(&p, &st).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let (loaded, warn) = load_state(&p);
    assert!(warn.is_none());
    assert_eq!(loaded, st);

    fs::write(&p, "{corrupt json").unwrap();
    let (reset, warn2) = load_state(&p);
    assert!(warn2.is_some());
    assert_eq!(reset, WatchdogState::default());
}

#[test]
fn worker_kill_requires_two_unchanged_ticks_and_enforces_task_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = test_ctx(tmp.path());
    seed_running_task(&ctx.data_dir, "t-1", "run-1", 100);
    // Simulate an active `aaf run` holding the repo's `.run.lock` so stale-run
    // reaping skips this live repository while worker loop detection runs.
    let locks_dir = ctx.data_dir.join("locks");
    fs::create_dir_all(&locks_dir).unwrap();
    let repo_lock_path = locks_dir.join(format!(
        "{}.run.lock",
        aaf_fp::repo_id(Path::new("/tmp/repo-watchdog-test"))
    ));
    let repo_lock = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&repo_lock_path)
        .unwrap();
    repo_lock.try_lock().unwrap();
    write_looping_stream(&ctx.data_dir, "run-1", 1000, None);

    let kills = Mutex::new(Vec::<String>::new());
    let env = ReconcileEnv {
        now: 1000,
        dry_run: false,
        ui_installed: &|_| false,
        probe_ui: &|| true,
        probe_gap: Duration::ZERO,
        any_run_active: &|_| true,
        kickstart_ui: &|_| Ok(false),
        kill_worker: &|_, rid| {
            kills.lock().unwrap().push(rid.to_string());
            Ok(())
        },
        notify_fn: &|_, _| Ok(false),
    };

    // Tick 1: suspect recorded, not killed yet.
    run_once_with(&ctx, &env).unwrap();
    assert!(kills.lock().unwrap().is_empty());

    // Stream grew -> progress made -> reset suspect, still no kill.
    write_looping_stream(
        &ctx.data_dir,
        "run-1",
        1005,
        Some("{\"type\":\"assistant\",\"ts\":1006,\"text\":\"working\"}"),
    );
    run_once_with(&ctx, &env).unwrap();
    assert!(kills.lock().unwrap().is_empty());

    // Next tick unchanged -> killed once.
    run_once_with(&ctx, &env).unwrap();
    assert_eq!(kills.lock().unwrap().as_slice(), ["run-1"]);

    // Cap enforcement: pre-seed task kill count = 2 -> must NOT kill again.
    let mut st = load_state(&state_path(&ctx.data_dir)).0;
    st.task_kill_counts.insert("t-1".into(), 2);
    st.pending_worker_suspects.clear();
    save_state(&state_path(&ctx.data_dir), &st).unwrap();
    run_once_with(&ctx, &env).unwrap();
    run_once_with(&ctx, &env).unwrap();
    assert_eq!(kills.lock().unwrap().len(), 1);
}

#[test]
fn collect_suspects_excludes_waiting_on_slot_and_medium_stalls() {
    let probe = json!({
        "stalled_workers": [
            {"task_id": "t1", "run_id": "r1", "severity": "medium", "waiting_on_slot": false},
            {"task_id": "t2", "run_id": "r2", "severity": "high", "waiting_on_slot": true},
            {"task_id": "t3", "run_id": "r3", "severity": "high", "waiting_on_slot": false}
        ],
        "looping_workers": [
            {"task_id": "t4", "run_id": "r4", "repeat_count": 5}
        ]
    });
    let suspects = collect_worker_suspects(&probe);
    let keys: Vec<&str> = suspects.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["r3", "r4"]);
}

#[test]
fn ui_kickstart_blocked_when_active_run_exists_and_allowed_when_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = test_ctx(tmp.path());
    let kicks = Mutex::new(0u32);

    let busy_env = ReconcileEnv {
        now: 2000,
        dry_run: false,
        ui_installed: &|_| true,
        probe_ui: &|| false,
        probe_gap: Duration::ZERO,
        any_run_active: &|_| true,
        kickstart_ui: &|_| {
            *kicks.lock().unwrap() += 1;
            Ok(true)
        },
        kill_worker: &|_, _| Ok(()),
        notify_fn: &|_, _| Ok(false),
    };
    let out = run_once_with(&ctx, &busy_env).unwrap();
    assert_eq!(*kicks.lock().unwrap(), 0);
    assert_eq!(
        out.fields.get("issues_detected").unwrap(),
        &json!(["ui_unreachable_busy"])
    );

    let idle_env = ReconcileEnv {
        now: 2000,
        dry_run: false,
        ui_installed: &|_| true,
        probe_ui: &|| false,
        probe_gap: Duration::ZERO,
        any_run_active: &|_| false,
        kickstart_ui: &|_| {
            *kicks.lock().unwrap() += 1;
            Ok(true)
        },
        kill_worker: &|_, _| Ok(()),
        notify_fn: &|_, _| Ok(false),
    };
    run_once_with(&ctx, &idle_env).unwrap();
    assert_eq!(*kicks.lock().unwrap(), 1);
}

#[test]
fn log_scanner_starts_at_eof_handles_rotation_and_never_leaks_raw_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = test_ctx(tmp.path());
    let log = crate::cmd::ui::service::log_path(&ctx.home);
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, "thread 'old' panicked at secret=sk-123\nFATAL old\n").unwrap();

    let mut st = WatchdogState::default();
    assert_eq!(scan_ui_log_panics(&log, &mut st), 0);

    // Mid-line FATAL is ignored; line-start panic is detected.
    let mut f = File::options().append(true).open(&log).unwrap();
    writeln!(f, "INFO worker printed FATAL token=secret-xyz").unwrap();
    writeln!(f, "thread 'main' panicked at secret-token-abc").unwrap();
    drop(f);

    let sent = Mutex::new(Vec::<String>::new());
    let env = ReconcileEnv {
        now: 5000,
        dry_run: false,
        ui_installed: &|_| false,
        probe_ui: &|| true,
        probe_gap: Duration::ZERO,
        any_run_active: &|_| false,
        kickstart_ui: &|_| Ok(false),
        kill_worker: &|_, _| Ok(()),
        notify_fn: &|_, msg| {
            sent.lock().unwrap().push(msg.to_string());
            Ok(true)
        },
    };
    // First real pass initializes EOF; append panic after first pass.
    run_once_with(&ctx, &env).unwrap();
    assert!(sent.lock().unwrap().is_empty());

    let mut f2 = File::options().append(true).open(&log).unwrap();
    writeln!(f2, "thread 'ui' panicked at SUPER_SECRET_TOKEN_999").unwrap();
    drop(f2);
    run_once_with(&ctx, &env).unwrap();
    let msgs = sent.lock().unwrap();
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].contains("ui_log_panic"));
    assert!(!msgs[0].contains("SUPER_SECRET_TOKEN_999"));
}

#[test]
fn refuses_inside_agent_run_and_dry_run_writes_no_state() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = test_ctx(tmp.path());
    ctx.run_id = Some("run-agent-1".into());
    let args = WatchdogArgs {
        once: true,
        dry_run: false,
        interval: 1800,
        install_service: false,
        uninstall_service: false,
        status: false,
    };
    let out = run(&args, &ctx).unwrap();
    assert_eq!(out.status, "refused");

    ctx.run_id = None;
    let dry_args = WatchdogArgs {
        once: true,
        dry_run: true,
        interval: 1800,
        install_service: false,
        uninstall_service: false,
        status: false,
    };
    let out2 = run(&dry_args, &ctx).unwrap();
    assert_eq!(out2.status, "ok");
    assert!(!state_path(&ctx.data_dir).exists());
    assert!(!ctx.data_dir.join("locks").exists());
    assert!(is_aaf_run_ps_line(
        "1234 /Users/alex/.cargo/bin/aaf run --auto",
        9999
    ));
    assert!(!is_aaf_run_ps_line(
        "9999 /Users/alex/.cargo/bin/aaf run --auto",
        9999
    ));
    assert!(!is_aaf_run_ps_line(
        "1234 /Users/alex/.cargo/bin/aaf status",
        9999
    ));
    assert!(!is_aaf_run_ps_line(
        "1234 /Users/alex/.cargo/bin/aaf slot --label x -- cargo run --bin app",
        9999
    ));
    let _ = BTreeMap::<String, u32>::new();
}

#[test]
fn looping_worker_with_growing_repeats_is_killed_and_stale_reap_kills_orphan() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = test_ctx(tmp.path());
    seed_running_task(&ctx.data_dir, "t-loop", "run-loop", 100);
    let locks_dir = ctx.data_dir.join("locks");
    fs::create_dir_all(&locks_dir).unwrap();
    let repo_lock_path = locks_dir.join(format!(
        "{}.run.lock",
        aaf_fp::repo_id(Path::new("/tmp/repo-watchdog-test"))
    ));
    let repo_lock = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&repo_lock_path)
        .unwrap();
    repo_lock.try_lock().unwrap();
    write_looping_stream(&ctx.data_dir, "run-loop", 1000, None);

    let kills = Mutex::new(Vec::<String>::new());
    let env = ReconcileEnv {
        now: 1000,
        dry_run: false,
        ui_installed: &|_| false,
        probe_ui: &|| true,
        probe_gap: Duration::ZERO,
        any_run_active: &|_| true,
        kickstart_ui: &|_| Ok(false),
        kill_worker: &|_, rid| {
            kills.lock().unwrap().push(rid.to_string());
            Ok(())
        },
        notify_fn: &|_, _| Ok(false),
    };
    run_once_with(&ctx, &env).unwrap();
    assert!(kills.lock().unwrap().is_empty());

    // Stream grows with MORE identical looping calls -> killed on Tick 2.
    write_looping_stream(
        &ctx.data_dir,
        "run-loop",
        1005,
        Some(
            "{\"type\":\"tool_use\",\"ts\":1005,\"tool\":\"Bash\",\"target\":\"cargo test\"}\n{\"type\":\"tool_use\",\"ts\":1005,\"tool\":\"Bash\",\"target\":\"cargo test\"}",
        ),
    );
    run_once_with(&ctx, &env).unwrap();
    assert_eq!(kills.lock().unwrap().as_slice(), ["run-loop"]);

    // Now drop the repo lock and verify stale-run reaping invokes kill_worker + recovers usage.
    drop(repo_lock);
    seed_running_task(&ctx.data_dir, "t-stale", "run-stale", 100);
    fs::write(
        ctx.data_dir.join("streams").join("run-stale.jsonl"),
        "{\"type\":\"usage\",\"ts\":200,\"target\":\"tokens_in=150 tokens_out=50\"}\n",
    )
    .unwrap();
    let stale_env = ReconcileEnv {
        now: 10_000,
        any_run_active: &|_| false,
        ..env
    };
    let out = run_once_with(&ctx, &stale_env).unwrap();
    assert!(kills.lock().unwrap().iter().any(|id| id == "run-stale"));
    assert!(out.fields.contains_key("actions_taken"));
    let db = Db::open_read_only(&ctx.data_dir.join("aaf.db")).unwrap();
    let run = db
        .runs_for_task("t-stale")
        .unwrap()
        .into_iter()
        .find(|r| r.id == "run-stale")
        .unwrap();
    assert_eq!(run.status, RunStatus::Killed);
    assert_eq!((run.tokens_in, run.tokens_out), (150, 50));
}
