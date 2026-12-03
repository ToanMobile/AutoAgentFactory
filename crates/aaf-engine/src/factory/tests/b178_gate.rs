//! b178: gate failures the machine causes (a full disk, a test command that
//! idles out under host load on a tree that already passed it) are not the
//! change's, so they spend no implementer turn; a real red still does.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use aaf_domain::blocked::{BlockedReason, REGATE_ON_WAKE};
use aaf_domain::gate::{CommandResult, GateStatus, HeadLockReport, Receipt};
use aaf_domain::ports::{EventSink, PortResult};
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
                reasons.extend(extra);
                let mut rec = receipt(tree, status, reasons);
                rec.commands = commands;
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
