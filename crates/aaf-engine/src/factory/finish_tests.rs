#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;

use aaf_domain::account::AccountProfile;
use aaf_domain::config::RepoConfig;
use aaf_domain::gate::{
    CommandResult, GateMode, GateStatus, HeadLockReport, LockStatus, RECEIPT_SCHEMA_VERSION,
    Receipt, StoreComplianceReport,
};
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, Clock, EventSink, LimitHit,
    META_CONSECUTIVE_ROOT_FAILS, PortResult, TaskStore,
};
use aaf_domain::proof_flow_config::ProofFlow;
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};

use super::{
    GateRetryKind, GateStats, Judged, Resolution, Round, Verdict, is_proof_only_block,
    receipt_duration_ms, settle,
};
use crate::db::Db;
use crate::factory::ports::{AccountPool, Grant};
use crate::factory::worker::GateJob;
use crate::factory::{Deps, GateRunner, GitOps, Integration, Notifier, Settings};
use crate::git::{MergeOutcome, PrOutcome, TaskWorktree};
use crate::proof::{PROOF_ENV_EXIT_CODE, ProofBlockKind, classify_proof_env_block};
use crate::unblocker::QuotaRoute;

fn receipt_with_durations(durations: &[u64]) -> Receipt {
    Receipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        repo_root: "/repo".to_string(),
        tree_fp: "fp".to_string(),
        head_sha: None,
        base_sha: None,
        mode: GateMode::Scoped,
        status: GateStatus::Clear,
        reasons: Vec::new(),
        config_hash: "cfg".to_string(),
        commands: durations
            .iter()
            .enumerate()
            .map(|(i, &duration_ms)| CommandResult {
                name: format!("c{i}"),
                command: "true".to_string(),
                exit_code: Some(0),
                timed_out: false,
                duration_ms,
                log_tail: String::new(),
                slot_wait_ms: 0,
                slot_waiting_at_kill: false,
            })
            .collect(),
        static_findings: Vec::new(),
        suppressions: 0,
        head_lock: HeadLockReport {
            status: LockStatus::Clear,
            lock_fp: String::new(),
            locked_changes: Vec::new(),
            approval: None,
        },
        store_compliance: StoreComplianceReport::not_applicable(),
        strip_compiler_wrappers: false,
        created_at: 0,
    }
}

struct DummyClock;
impl Clock for DummyClock {
    fn now(&self) -> i64 {
        1_000
    }
}
struct DummyRunner;
impl AgentRunner for DummyRunner {
    fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
        unreachable!()
    }
}
struct DummyPool;
impl AccountPool for DummyPool {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        Ok(None)
    }
    fn after_limit(&self) -> PortResult<Option<QuotaRoute>> {
        Ok(None)
    }
    fn report_limit(&self, _: &str, _: &LimitHit) -> PortResult<()> {
        Ok(())
    }
    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        Ok(Vec::new())
    }
}
struct DummyGit;
impl GitOps for DummyGit {
    fn task_worktree(&self, id: &str) -> PortResult<TaskWorktree> {
        Ok(TaskWorktree {
            path: std::path::PathBuf::from(format!("/tmp/{id}")),
            branch: format!("aaf/{id}"),
        })
    }
    fn commit_all(&self, _: &TaskWorktree, _: &str) -> PortResult<()> {
        Ok(())
    }
    fn has_changes(&self, _: &TaskWorktree) -> PortResult<bool> {
        Ok(false)
    }
    fn diff(&self, _: &TaskWorktree) -> PortResult<String> {
        Ok(String::new())
    }
    fn integrate(&self, _: &[String]) -> PortResult<Integration> {
        unreachable!()
    }
    fn discard(&self, _: &Integration) -> PortResult<()> {
        Ok(())
    }
    fn rebase(&self, _: &TaskWorktree) -> PortResult<Vec<String>> {
        Ok(Vec::new())
    }
    fn base_sha(&self) -> PortResult<String> {
        Ok("base".into())
    }
    fn merge(
        &self,
        _: &TaskWorktree,
        _: &dyn Fn(&Path) -> Result<bool, String>,
    ) -> PortResult<MergeOutcome> {
        unreachable!()
    }
    fn open_pr(
        &self,
        _: &TaskWorktree,
        _: &str,
        _: &Receipt,
        _: Option<&str>,
    ) -> PortResult<PrOutcome> {
        unreachable!()
    }
    fn fetch_base(&self) -> PortResult<()> {
        Ok(())
    }
    fn is_merged(&self, _: &str) -> PortResult<bool> {
        Ok(false)
    }
    fn cleanup(&self, _: &str) -> PortResult<()> {
        Ok(())
    }
}
struct DummyGate;
impl GateRunner for DummyGate {
    fn run(&self, _: &Path) -> PortResult<Receipt> {
        unreachable!()
    }
    fn head_lock(&self, _: &Path) -> PortResult<HeadLockReport> {
        unreachable!()
    }
}
struct DummyNotifier;
impl Notifier for DummyNotifier {
    fn notify(&self, _: &crate::webhook::WebhookEvent) -> Result<bool, String> {
        Ok(true)
    }
}

#[test]
fn receipt_duration_ms_sums_and_saturates() {
    assert_eq!(receipt_duration_ms(&receipt_with_durations(&[])), 0);
    assert_eq!(
        receipt_duration_ms(&receipt_with_durations(&[450, 750, 600])),
        1800
    );
    assert_eq!(
        receipt_duration_ms(&receipt_with_durations(&[u64::MAX, 10])),
        u64::MAX
    );
}

#[test]
fn classify_proof_env_block_is_strict_and_rejects_app_prose_spoofing() {
    // Structured EX_TEMPFAIL (75) exit code always classifies as DeviceUnavailable.
    assert_eq!(
        classify_proof_env_block(&[format!(
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some({PROOF_ENV_EXIT_CODE})): transient host fault"
        )]),
        Some(ProofBlockKind::DeviceUnavailable)
    );
    // Anchored trusted host proof script line.
    assert_eq!(
        classify_proof_env_block(&[
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: emulator emulator-5556 is not online (state=offline)".to_string(),
        ]),
        Some(ProofBlockKind::DeviceUnavailable)
    );
    // Exact ADB / simctl lines.
    assert_eq!(
        classify_proof_env_block(&[
            "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): adb: no devices/emulators found".to_string(),
        ]),
        Some(ProofBlockKind::DeviceUnavailable)
    );
    assert_eq!(
        classify_proof_env_block(&[
            "proof required: proof verification failed: proof flow ios failed (exit Some(1)): No devices are booted.".to_string(),
        ]),
        Some(ProofBlockKind::DeviceUnavailable)
    );
    // Policy denylist is PolicyDenied, NOT DeviceUnavailable.
    assert_eq!(
        classify_proof_env_block(&[
            "proof required: device denied: serial \"emulator-5556\" is listed in global adb-denylist".to_string(),
        ]),
        Some(ProofBlockKind::PolicyDenied)
    );
    assert_eq!(
        classify_proof_env_block(&[
            "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): proof: serial emulator-5556 is in .adb-denylist".to_string(),
        ]),
        Some(ProofBlockKind::PolicyDenied)
    );
    // App prose, UI assertions, and logcat MUST NOT spoof DeviceUnavailable.
    for spoof in [
        "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): Server is not online",
        "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): AssertionError: expected label \"device offline\"",
        "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): WifiState: device offline during assert",
        "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): test_no_emulator_fallback failed",
        "command failed: proof: emulator emulator-5556 is not online (state=offline)",
    ] {
        assert_eq!(
            classify_proof_env_block(&[spoof.to_string()]),
            None,
            "must not match app/non-proof text: {spoof}"
        );
    }
}

#[test]
fn settle_blocks_offline_emulator_without_rework_or_strike_but_reworks_app_prose() {
    use aaf_domain::ports::KvStore;

    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let mut repo = RepoConfig::default();
    repo.proof.flows.push(ProofFlow {
        name: "emulator-smoke".into(),
        script: "scripts/proof.sh".into(),
        ..ProofFlow::default()
    });
    let deps = Deps {
        store: Arc::new(db.clone()),
        clock: Arc::new(DummyClock),
        runner: Arc::new(DummyRunner),
        accounts: Arc::new(DummyPool),
        git: Arc::new(DummyGit),
        gate: Arc::new(DummyGate),
        notifier: Arc::new(DummyNotifier),
        settings: Settings {
            repo_root: "/repo".into(),
            repo,
            max_parallel: 1,
            auto_merge: true,
            sandboxed: false,
            hook_required: false,
            agent_path: Default::default(),
            mobile: false,
            data_dir: tmp.path().to_path_buf(),
            worktrees_dir: std::path::PathBuf::new(),
            home: tmp.path().to_path_buf(),
            owner_github_allowlist: Vec::new(),
        },
    };
    let mk_task = |id: &str| {
        let mut t = Task::new_root(
            id,
            "/repo",
            "t",
            ImmutableSpec {
                description: "d".into(),
                acceptance: vec!["a".into()],
            },
            Priority::P1,
            10,
        );
        t.state = TaskState::Gating;
        db.insert_task(&t).unwrap();
    };
    let mk_job = |id: &str| GateJob {
        task_id: id.into(),
        worktree: TaskWorktree {
            path: tmp.path().join(id),
            branch: format!("aaf/{id}"),
        },
        audited: false,
        cached_receipt: None,
    };

    // 1. Offline emulator -> Retry(ProofDeviceUnavailable) + repo proof-device pause, 0 strike.
    mk_task("t-offline");
    let mut rec_offline = receipt_with_durations(&[100]);
    rec_offline.status = GateStatus::Blocked;
    rec_offline.reasons = vec![
        "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: emulator emulator-5556 is not online (state=offline)".into(),
    ];
    assert!(is_proof_only_block(&rec_offline));
    let stats = GateStats::default();
    let mut round = Round::solo(&stats);
    let res = settle(
        &deps,
        &mk_job("t-offline"),
        Judged {
            task_id: "t-offline".into(),
            verdict: Verdict::Red(rec_offline),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(matches!(
        res,
        Resolution::Retry(GateRetryKind::ProofDeviceUnavailable { .. })
    ));
    assert!(
        crate::unblocker::ladder::is_proof_device_paused(&db, "/repo", 0).unwrap(),
        "offline emulator must pause new coding dispatch on proof-required repo"
    );
    assert_eq!(db.get_meta(META_CONSECUTIVE_ROOT_FAILS).unwrap(), None);

    // 2. App error prose ("Server is not online") -> Resolution::Failed (rework allowed).
    mk_task("t-app");
    let mut rec_app = receipt_with_durations(&[100]);
    rec_app.status = GateStatus::Blocked;
    rec_app.reasons = vec![
        "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): Server is not online".into(),
    ];
    let res_app = settle(
        &deps,
        &mk_job("t-app"),
        Judged {
            task_id: "t-app".into(),
            verdict: Verdict::Red(rec_app),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(matches!(res_app, Resolution::Failed(_)));
}

#[test]
fn settle_retries_transient_slot_starvation_without_rework_or_strike() {
    use aaf_domain::ports::KvStore;

    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let deps = Deps {
        store: Arc::new(db.clone()),
        clock: Arc::new(DummyClock),
        runner: Arc::new(DummyRunner),
        accounts: Arc::new(DummyPool),
        git: Arc::new(DummyGit),
        gate: Arc::new(DummyGate),
        notifier: Arc::new(DummyNotifier),
        settings: Settings {
            repo_root: "/repo".into(),
            repo: RepoConfig::default(),
            max_parallel: 1,
            auto_merge: true,
            sandboxed: false,
            hook_required: false,
            agent_path: Default::default(),
            mobile: false,
            data_dir: tmp.path().to_path_buf(),
            worktrees_dir: std::path::PathBuf::new(),
            home: tmp.path().to_path_buf(),
            owner_github_allowlist: Vec::new(),
        },
    };
    let stats = GateStats::default();
    let mut round = Round::solo(&stats);
    let mk_task = |id: &str| {
        let mut t = Task::new_root(
            id,
            "/repo",
            id,
            ImmutableSpec {
                description: "d".into(),
                acceptance: vec!["a".into()],
            },
            Priority::P2,
            1_000,
        );
        t.state = TaskState::Gating;
        db.insert_task(&t).unwrap();
    };
    let mk_job = |id: &str| GateJob {
        task_id: id.into(),
        worktree: TaskWorktree {
            path: tmp.path().join(id),
            branch: format!("aaf/{id}"),
        },
        audited: true,
        cached_receipt: None,
    };

    // 1. Timed out while waiting on `aaf slot` -> Retry 3x, then block_untried (0 strikes).
    mk_task("t-slot-wait");
    let slot_wait_receipt = || {
        let mut rec = receipt_with_durations(&[1_800_000]);
        rec.status = GateStatus::Blocked;
        rec.reasons = vec!["command test_scoped timed out".into()];
        rec.commands = vec![CommandResult {
            name: "test_scoped".into(),
            command: "bash scripts/aaf_scoped_test.sh".into(),
            exit_code: None,
            timed_out: true,
            duration_ms: 1_800_000,
            log_tail:
                "aaf slot: ./gradlew: waiting for a heavy slot (every heavy slot is taken), 1787s\n"
                    .into(),
            // Plan v2 item 1: the wait the host measured, not the line.
            slot_wait_ms: 1_800_000,
            slot_waiting_at_kill: true,
        }];
        rec
    };
    let res = settle(
        &deps,
        &mk_job("t-slot-wait"),
        Judged {
            task_id: "t-slot-wait".into(),
            verdict: Verdict::Red(slot_wait_receipt()),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(
        matches!(
            res,
            Resolution::Retry(super::GateRetryKind::SlotStarvation {
                fast_exit: false,
                ..
            })
        ),
        "slot starvation must return typed SlotStarvation retry, not rework"
    );
    // Retried slot starvation MUST NOT emit a GateResult event (protects first_pass_gate).
    let gate_events = db
        .events_for_task_by_kinds(
            "t-slot-wait",
            &[aaf_domain::event::EventKind::GateResult],
            10,
        )
        .unwrap();
    assert!(
        gate_events.is_empty(),
        "retried slot starvation must not poison GateResult telemetry"
    );
    assert_eq!(db.get_meta(META_CONSECUTIVE_ROOT_FAILS).unwrap(), None);

    // 1b. Timed out while queued behind a Layer-1 correctness lock (Gradle
    // pool held by another build) -> the same typed slot-starvation retry.
    // Live on GeelyEx2 (b151): the wait was reported but read as a real
    // failure, so `gate_failed` sent good code back to a T3 agent run.
    mk_task("t-layer1-wait");
    let mut rec_l1 = slot_wait_receipt();
    rec_l1.commands[0].log_tail =
        "aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 1781s\n\
         aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 1797s\n"
            .into();
    let res_l1 = settle(
        &deps,
        &mk_job("t-layer1-wait"),
        Judged {
            task_id: "t-layer1-wait".into(),
            verdict: Verdict::Red(rec_l1),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(
        matches!(
            res_l1,
            Resolution::Retry(super::GateRetryKind::SlotStarvation { .. })
        ),
        "a Layer-1 lock wait that timed out is slot starvation, not a code failure"
    );

    // 1c. The same wait, with the process-group killer's note appended after
    // it: the note is not what the command was doing, so it cannot hide the wait.
    mk_task("t-layer1-note");
    let mut rec_note = slot_wait_receipt();
    rec_note.commands[0].log_tail =
        "aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 1797s\n\
         \n[aaf] process group 4242 still had members after 5s of SIGKILL; \
         they may still be running\n"
            .into();
    let res_note = settle(
        &deps,
        &mk_job("t-layer1-note"),
        Judged {
            task_id: "t-layer1-note".into(),
            verdict: Verdict::Red(rec_note),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(
        matches!(
            res_note,
            Resolution::Retry(super::GateRetryKind::SlotStarvation { .. })
        ),
        "a trailing [aaf] kill note must not turn a slot wait into gate_failed"
    );

    // 2. Explicit EX_TEMPFAIL (75) from `aaf slot --timeout` -> Retry (using real runner reason format!).
    mk_task("t-slot-75");
    let mut rec75 = receipt_with_durations(&[300_000]);
    rec75.status = GateStatus::Blocked;
    rec75.reasons = vec!["command test_scoped failed (exit 75)".into()];
    rec75.commands = vec![CommandResult {
        name: "test_scoped".into(),
        command: "bash scripts/aaf_scoped_test.sh".into(),
        exit_code: Some(75),
        timed_out: false,
        duration_ms: 300_000,
        log_tail: "aaf slot: ./gradlew: no heavy slot within 300s; the command was not started\n"
            .into(),
        slot_wait_ms: 300_000,
        slot_waiting_at_kill: true,
    }];
    // Plan v2 item 1: the same line with no wait the host saw is the
    // repository's own exit 75, not starvation.
    let mut spoofed75 = rec75.clone();
    spoofed75.commands[0].slot_wait_ms = 0;
    assert!(!crate::factory::finish::is_transient_slot_starvation(
        &spoofed75
    ));
    // R22 (grok): a wait, then the admitted command printing the give-up
    // line and exiting 75: the host's last look saw no waiter any more.
    let mut admitted75 = rec75.clone();
    admitted75.commands[0].slot_waiting_at_kill = false;
    assert!(!crate::factory::finish::is_transient_slot_starvation(
        &admitted75
    ));
    let res75 = settle(
        &deps,
        &mk_job("t-slot-75"),
        Judged {
            task_id: "t-slot-75".into(),
            verdict: Verdict::Red(rec75),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(matches!(
        res75,
        Resolution::Retry(super::GateRetryKind::SlotStarvation {
            fast_exit: false,
            ..
        })
    ));

    // 2b. Silent hang AFTER `aaf slot` admitted the command -> real failure, NOT starvation!
    mk_task("t-admitted-hang");
    let mut rec_adm = receipt_with_durations(&[1_800_000]);
    rec_adm.status = GateStatus::Blocked;
    rec_adm.reasons = vec!["command test_scoped timed out".into()];
    rec_adm.commands = vec![CommandResult {
        name: "test_scoped".into(),
        command: "bash scripts/aaf_scoped_test.sh".into(),
        exit_code: None,
        timed_out: true,
        duration_ms: 1_800_000,
        log_tail: "aaf slot: ./gradlew: waiting for a heavy slot (every heavy slot is taken), 10s\naaf slot: ./gradlew: admitted to heavy slot 0 after 12s\n".into(),
        slot_wait_ms: 0,
        slot_waiting_at_kill: false,
    }];
    let res_adm = settle(
        &deps,
        &mk_job("t-admitted-hang"),
        Judged {
            task_id: "t-admitted-hang".into(),
            verdict: Verdict::Red(rec_adm),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(matches!(res_adm, Resolution::Failed(_)));

    // 2c. Mixed receipt with `commands skipped:` MUST NOT be treated as pure starvation.
    mk_task("t-mixed-skip");
    let mut rec_skip = slot_wait_receipt();
    rec_skip
        .reasons
        .push("commands skipped: an earlier stage already blocks".into());
    let res_skip = settle(
        &deps,
        &mk_job("t-mixed-skip"),
        Judged {
            task_id: "t-mixed-skip".into(),
            verdict: Verdict::Red(rec_skip),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(matches!(res_skip, Resolution::Failed(_)));

    // 3. Real hung test timeout (not waiting on `aaf slot`) -> Resolution::Failed.
    mk_task("t-real-timeout");
    let mut rec_real = receipt_with_durations(&[1_800_000]);
    rec_real.status = GateStatus::Blocked;
    rec_real.reasons = vec!["command test_scoped timed out".into()];
    rec_real.commands = vec![CommandResult {
        name: "test_scoped".into(),
        command: "bash scripts/aaf_scoped_test.sh".into(),
        exit_code: None,
        timed_out: true,
        duration_ms: 1_800_000,
        log_tail: "> Task :app:testDebugUnitTest\nDeadlockTest > hangsForever() STARTED\n".into(),
        slot_wait_ms: 0,
        slot_waiting_at_kill: false,
    }];
    let res_real = settle(
        &deps,
        &mk_job("t-real-timeout"),
        Judged {
            task_id: "t-real-timeout".into(),
            verdict: Verdict::Red(rec_real),
            batch_group: None,
        },
        None,
        &mut round,
    )
    .unwrap();
    assert!(matches!(res_real, Resolution::Failed(_)));
}

#[test]
fn should_charge_wall_exempts_oauth_refreshed_only_when_not_timed_out() {
    use aaf_domain::ports::{InfraFailure, InfraKind};

    let base = AgentOutcome {
        exit_code: Some(1),
        timed_out: false,
        tokens_in: 200_000,
        tokens_out: 15_000,
        log_tail: String::new(),
        final_text: String::new(),
        limit_hit: None,
        infra: Some(InfraFailure {
            kind: InfraKind::OAuthRefreshed,
            raw: "oauth refreshed".into(),
        }),
    };
    assert!(!crate::factory::worker::should_charge_wall(&base));

    let timed_out_oauth = AgentOutcome {
        timed_out: true,
        ..base.clone()
    };
    assert!(crate::factory::worker::should_charge_wall(&timed_out_oauth));

    let network_infra = AgentOutcome {
        infra: Some(InfraFailure {
            kind: InfraKind::Network,
            raw: "503".into(),
        }),
        ..base
    };
    assert!(crate::factory::worker::should_charge_wall(&network_infra));
}
