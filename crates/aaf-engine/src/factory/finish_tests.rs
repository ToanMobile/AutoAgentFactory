#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;

use aaf_domain::account::AccountProfile;
use aaf_domain::blocked::BlockedReason;
use aaf_domain::config::RepoConfig;
use aaf_domain::gate::{
    CommandResult, GateMode, GateStatus, HeadLockReport, LockStatus, RECEIPT_SCHEMA_VERSION,
    Receipt, StoreComplianceReport,
};
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, Clock, LimitHit, META_CONSECUTIVE_ROOT_FAILS,
    PortResult, TaskStore,
};
use aaf_domain::proof_flow_config::ProofFlow;
use aaf_domain::task::{ImmutableSpec, Priority, Task, TaskState};

use super::{
    GateStats, Judged, Resolution, Round, Verdict, is_proof_only_block, receipt_duration_ms, settle,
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

    // 1. Offline emulator -> immediate Blocked(NeedsHuman), 0 consecutive_root_fails strike.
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
    assert!(matches!(res, Resolution::Settled(TaskState::Blocked)));
    let stored = db.get_task("t-offline").unwrap();
    assert!(matches!(
        stored.blocked_reason,
        Some(BlockedReason::NeedsHuman { .. })
    ));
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
