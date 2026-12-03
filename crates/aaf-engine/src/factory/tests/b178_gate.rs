//! b178: gate failures the machine causes (a full disk, a test command that
//! idles out under host load on a tree that already passed it) are not the
//! change's, so they spend no implementer turn; a real red still does.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use aaf_domain::blocked::{BlockedReason, REGATE_ON_WAKE};
use aaf_domain::gate::{CommandResult, GateStatus, HeadLockReport, Receipt};
use aaf_domain::ports::{EventSink, PortResult, TaskStore};
use aaf_domain::task::TaskState;

use super::fakes::{RunKind, receipt};
use super::world::World;
use crate::factory::ports::GateRunner;
use crate::factory::{Hooks, Mode, RunSummary, run};

/// One scripted gate answer: its status and commands; reasons follow the
/// gate's own wording for each failed command.
type Step = (GateStatus, Vec<CommandResult>, Vec<String>);

struct Scripted {
    inner: Arc<super::fakes::FakeGate>,
    script: Mutex<VecDeque<Step>>,
}

impl GateRunner for Scripted {
    fn run(&self, tree: &Path) -> PortResult<Receipt> {
        let next = self.script.lock().unwrap().pop_front();
        match next {
            None => self.inner.run(tree),
            Some((status, commands, extra)) => {
                let mut reasons: Vec<String> = commands
                    .iter()
                    .filter(|c| !c.passed())
                    .map(|c| {
                        if c.timed_out {
                            format!("command {} timed out", c.name)
                        } else {
                            format!(
                                "command {} failed (exit {})",
                                c.name,
                                c.exit_code.unwrap_or(1)
                            )
                        }
                    })
                    .collect();
                // `@tree=<fp>` stands for a changed tree, not a reason.
                let fp = extra
                    .iter()
                    .find_map(|r| r.strip_prefix("@tree="))
                    .map(String::from);
                reasons.extend(extra.into_iter().filter(|r| !r.starts_with("@tree=")));
                let mut rec = receipt(tree, status, reasons);
                rec.commands = commands;
                if let Some(fp) = fp {
                    rec.tree_fp = fp;
                }
                Ok(rec)
            }
        }
    }

    fn head_lock(&self, tree: &Path) -> PortResult<HeadLockReport> {
        self.inner.head_lock(tree)
    }
}

fn cmd(name: &str, exit_code: Option<i32>, timed_out: bool, log_tail: &str) -> CommandResult {
    CommandResult {
        name: name.to_string(),
        command: format!("run {name}"),
        exit_code,
        timed_out,
        duration_ms: if timed_out { 600_000 } else { 1_000 },
        log_tail: log_tail.to_string(),
        slot_wait_ms: 0,
        slot_waiting_at_kill: false,
    }
}

fn run_with(world: &World, mode: Mode, script: Vec<Step>) -> RunSummary {
    let mut deps = world.deps();
    deps.gate = Arc::new(Scripted {
        inner: world.gate.clone(),
        script: Mutex::new(script.into()),
    });
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };
    run(&deps, mode, &hooks).unwrap()
}

fn agent_runs(world: &World) -> usize {
    let state = world.runner.0.lock().unwrap();
    state
        .log
        .iter()
        .filter(|(kind, _, _)| *kind == RunKind::Agent)
        .count()
}

fn disk_full_build() -> Step {
    (
        GateStatus::Blocked,
        vec![cmd(
            "build",
            Some(101),
            false,
            "error: failed to write target/debug/deps/libfoo.rlib: No space left on device (os error 28)\n",
        )],
        Vec::new(),
    )
}

/// Fix 3: a build that failed because the disk is full is the machine's: an
/// infra block that wakes back to Gating, with no implementer turn.
#[test]
fn a_red_gate_on_a_full_disk_is_a_machine_block_with_no_agent_turn() {
    let world = World::new();
    world.add("t1");
    // The host disk is low too (under the soft guard, over the hard one).
    world.git.0.lock().unwrap().free_bytes = Some(10 * 1024 * 1024 * 1024);
    run_with(&world, Mode::Once, vec![disk_full_build()]);

    let task = world.task("t1");
    match &task.blocked_reason {
        Some(BlockedReason::Infra { detail }) => {
            assert!(detail.starts_with(REGATE_ON_WAKE), "{detail}");
            assert!(detail.contains("No space left on device"), "{detail}");
        }
        other => panic!("expected a machine infra block, got {other:?}"),
    }
    assert!(task.retry_after.is_some(), "scheduled to come back");
    assert_eq!(agent_runs(&world), 1, "only the first coding run");
    let gate = world
        .db
        .events_for_task_by_kinds("t1", &[aaf_domain::event::EventKind::GateResult], 1)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&gate[0].payload_json).unwrap();
    assert_eq!(payload["transient"], "disk_full", "{payload}");
}

/// b178 review P1-1: the disk-full text alone is not enough. A red test may
/// print it (one that exercises ENOSPC handling, say); while the host disk
/// has room the red is the change's and goes to rework, with no repo pause.
#[test]
fn a_disk_full_line_on_a_roomy_host_still_goes_to_rework() {
    let world = World::new();
    world.add("t1");
    world.git.0.lock().unwrap().free_bytes = Some(100 * 1024 * 1024 * 1024);
    run_with(&world, Mode::Once, vec![disk_full_build()]);
    assert!(
        !matches!(
            world.task("t1").blocked_reason,
            Some(BlockedReason::Infra { .. })
        ),
        "{:?}",
        world.task("t1").blocked_reason
    );
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );
    let gate = world
        .db
        .events_for_task_by_kinds("t1", &[aaf_domain::event::EventKind::GateResult], 1)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&gate[0].payload_json).unwrap();
    assert!(
        payload["transient"].is_null(),
        "not counted as infra: {payload}"
    );
}

/// An unknown host reading does not corroborate the text either.
#[test]
fn a_disk_full_line_with_an_unknown_host_reading_goes_to_rework() {
    let world = World::new();
    world.add("t1");
    run_with(&world, Mode::Once, vec![disk_full_build()]);
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );
}

/// The guard: the same red build without the disk-full signature is the
/// change's and goes to rework as before.
#[test]
fn a_red_build_without_the_disk_signature_still_goes_to_rework() {
    let world = World::new();
    world.add("t1");
    let red = (
        GateStatus::Blocked,
        vec![cmd(
            "build",
            Some(101),
            false,
            "error[E0425]: cannot find value `x` in this scope\n",
        )],
        Vec::new(),
    );
    run_with(&world, Mode::Once, vec![red]);
    assert!(
        !matches!(
            world.task("t1").blocked_reason,
            Some(BlockedReason::Infra { .. })
        ),
        "{:?}",
        world.task("t1").blocked_reason
    );
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );
}

/// The guard: a disk-full line in one failed command does not excuse
/// another command that failed for its own reason.
#[test]
fn a_disk_full_line_does_not_excuse_another_failed_command() {
    let world = World::new();
    world.add("t1");
    let mixed = (
        GateStatus::Blocked,
        vec![
            cmd(
                "lint",
                Some(1),
                false,
                "warning: unused variable `x`\nerror: aborting due to 1 previous error\n",
            ),
            cmd(
                "build",
                Some(101),
                false,
                "No space left on device (os error 28)\n",
            ),
        ],
        Vec::new(),
    );
    run_with(&world, Mode::Once, vec![mixed]);
    assert!(
        !matches!(
            world.task("t1").blocked_reason,
            Some(BlockedReason::Infra { .. })
        ),
        "{:?}",
        world.task("t1").blocked_reason
    );
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );
}

/// A gate run that proved `test_scoped` passes on this tree, but whose
/// oracle could not say (retried as transient).
fn passed_but_oracle_timed_out(extra: &[&str]) -> Step {
    let mut reasons = vec!["oracle: inconclusive (timed out)".to_string()];
    reasons.extend(extra.iter().map(|r| r.to_string()));
    (
        GateStatus::Unverified,
        vec![
            cmd("build", Some(0), false, ""),
            cmd("test_scoped", Some(0), false, "ok\n"),
        ],
        reasons,
    )
}

fn test_idled_out() -> Step {
    (
        GateStatus::Blocked,
        vec![
            cmd("build", Some(0), false, ""),
            cmd("test_scoped", None, true, "> Task :app:testDebugUnitTest\n"),
        ],
        Vec::new(),
    )
}

/// Fix 2: GeelyEx2 t-0ef5b03b-s1. The same tree passed `test_scoped`, then
/// idled out under host load: the gate is run once more before the ladder
/// sees it, and a second timeout is a flaky test (T2: rerun), never a
/// GateFailed that pays a fresh implementer turn.
#[test]
fn a_test_timeout_on_a_tree_that_passed_it_is_retried_then_flaky_with_no_agent_turn() {
    let world = World::new();
    world.add("t1");
    let summary = run_with(
        &world,
        Mode::Once,
        vec![
            passed_but_oracle_timed_out(&[]),
            test_idled_out(),
            test_idled_out(),
        ],
    );

    assert_eq!(world.state("t1"), TaskState::Review, "{summary:?}");
    assert_eq!(agent_runs(&world), 1, "only the first coding run");
    assert_eq!(
        summary.gate_runs, 4,
        "oracle retry, the one timeout retry, then T2's rerun"
    );
    let notes = format!("{:?}", world.task("t1"));
    assert!(notes.contains("rerun tests"), "T2 flaky rerun: {notes}");
    assert_eq!(
        world.db.list_tasks(None, None).unwrap().len(),
        1,
        "no flaky-test task is filed for a timeout"
    );
}

/// The guard: a timeout with no pass of that command on this tree may be a
/// hang the change introduced; it goes to rework as before.
#[test]
fn a_test_timeout_with_no_earlier_pass_on_this_tree_still_goes_to_rework() {
    let world = World::new();
    world.add("t1");
    let summary = run_with(&world, Mode::Once, vec![test_idled_out()]);
    assert_eq!(summary.gate_runs, 1, "{summary:?}");
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );

    // A pass on another tree proves nothing about this one.
    let world = World::new();
    world.add("t1");
    let summary = run_with(
        &world,
        Mode::Once,
        vec![
            passed_but_oracle_timed_out(&["@tree=git-tree:older"]),
            test_idled_out(),
        ],
    );
    assert_eq!(summary.gate_runs, 2, "{summary:?}");
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );
}

/// The timeout's one retry has a budget of its own: transient gate errors
/// of the same load (an oracle run timed out three times) do not turn it
/// into a block for a person.
#[test]
fn the_timeout_retry_does_not_share_the_transient_budget() {
    let world = World::new();
    world.add("t1");
    let summary = run_with(
        &world,
        Mode::Once,
        vec![
            passed_but_oracle_timed_out(&[]),
            passed_but_oracle_timed_out(&[]),
            passed_but_oracle_timed_out(&[]),
            test_idled_out(),
        ],
    );
    assert_eq!(world.state("t1"), TaskState::Review, "{summary:?}");
    assert_eq!(agent_runs(&world), 1, "only the first coding run");
    assert_eq!(
        summary.gate_runs, 5,
        "three oracle retries, one timeout retry"
    );
}

fn judge_failed(detail: &str) -> Step {
    (
        GateStatus::Blocked,
        Vec::new(),
        vec![format!(
            "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): \
             proof: failed assertion(s): visual_ui_check\n{}visual_ui_check: {detail}",
            aaf_domain::proof::PROOF_FAILED_ASSERTION_PREFIX
        )],
    )
}

/// Fix 1, end to end: a visual judge that gave no verdict waits as the
/// proof environment (an infra block back to Gating), and a retired judge
/// model blocks for the operator; neither pays an implementer turn.
#[test]
fn a_visual_judge_error_pays_no_agent_turn() {
    let mut world = World::new();
    world.repo.proof.capture_cmd = "scripts/proof.sh".to_string();
    world.add("t1");
    let crashed = judge_failed("[agy/gemini-3.8-flash] unparsed response (exit=1)");
    run_with(
        &world,
        Mode::Drain,
        vec![crashed.clone(), crashed.clone(), crashed],
    );
    let task = world.task("t1");
    match &task.blocked_reason {
        Some(BlockedReason::Infra { detail }) => {
            assert!(detail.starts_with(REGATE_ON_WAKE), "{detail}");
        }
        other => panic!("expected a proof environment wait, got {other:?}"),
    }
    assert_eq!(agent_runs(&world), 1, "only the first coding run");

    let mut world = World::new();
    world.repo.proof.capture_cmd = "scripts/proof.sh".to_string();
    world.add("t1");
    run_with(
        &world,
        Mode::Once,
        vec![judge_failed(
            "[agy/gemini-3.8-flash-medium] invalid model selection",
        )],
    );
    let why = format!("{:?}", world.task("t1").blocked_reason);
    assert!(why.contains("AAF_VISUAL_MODEL"), "{why}");
    assert_eq!(agent_runs(&world), 1, "only the first coding run");

    // The guard: the judge's FAIL verdict is the app's and gets rework.
    let mut world = World::new();
    world.repo.proof.capture_cmd = "scripts/proof.sh".to_string();
    world.add("t1");
    run_with(
        &world,
        Mode::Once,
        vec![judge_failed(
            "[agy/gemini-3.8-flash] Cannot open file dialog instead of the document",
        )],
    );
    assert_eq!(
        world.state("t1"),
        TaskState::Ready,
        "a real red goes to rework"
    );
}
