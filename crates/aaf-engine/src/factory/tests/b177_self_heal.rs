//! b177: blocks the machine or the base causes come back on their own,
//! driven through the scheduler (blind review of b177).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use aaf_domain::blocked::{BlockedReason, CONFLICT_WAITS_FOR_BASE, REGATE_ON_WAKE};
use aaf_domain::gate::{GateStatus, HeadLockReport, Receipt};
use aaf_domain::ports::PortResult;
use aaf_domain::task::TaskState;

use super::fakes::{RunKind, receipt};
use super::world::World;
use crate::factory::ports::GateRunner;
use crate::factory::{Hooks, Mode, run};

struct Scripted {
    inner: Arc<super::fakes::FakeGate>,
    script: Mutex<VecDeque<(GateStatus, Vec<String>)>>,
}

impl GateRunner for Scripted {
    fn run(&self, tree: &Path) -> PortResult<Receipt> {
        let next = self.script.lock().unwrap().pop_front();
        match next {
            None => self.inner.run(tree),
            Some((status, reasons)) => Ok(receipt(tree, status, reasons)),
        }
    }

    fn head_lock(&self, tree: &Path) -> PortResult<HeadLockReport> {
        self.inner.head_lock(tree)
    }
}

/// Review P1-1 / test gap: in `--drain`, a proof device still offline after
/// the gate's waits is an infra block that wakes back to Gating, not a
/// person's block (this fails with the gate_retry.rs change reverted).
#[test]
fn a_device_offline_past_the_waits_is_an_infra_block_back_to_gating() {
    let mut world = World::new();
    world.repo.proof.capture_cmd = "scripts/proof.sh".to_string();
    world.add("t1");
    let offline = (
        GateStatus::Blocked,
        vec![
            "proof required: proof verification failed: proof flow smoke failed (exit Some(1)): \
             adb: no devices/emulators found"
                .to_string(),
        ],
    );
    let mut deps = world.deps();
    deps.gate = Arc::new(Scripted {
        inner: world.gate.clone(),
        script: Mutex::new(vec![offline.clone(), offline.clone(), offline].into()),
    });
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };
    let summary = run(&deps, Mode::Drain, &hooks).unwrap();

    assert_eq!(summary.blocked, vec!["t1"], "{summary:?}");
    let task = world.task("t1");
    match &task.blocked_reason {
        Some(BlockedReason::Infra { detail }) => {
            assert!(detail.starts_with(REGATE_ON_WAKE), "{detail}");
        }
        other => panic!("expected an infra block, got {other:?}"),
    }
    assert!(task.retry_after.is_some(), "scheduled to come back");
}

fn agent_runs(world: &World) -> usize {
    let state = world.runner.0.lock().unwrap();
    state
        .log
        .iter()
        .filter(|(kind, _, _)| *kind == RunKind::Agent)
        .count()
}

/// Review P2-2 (a, b): a conflict a rebase and a fresh attempt did not fix
/// waits for the base; while the base stays put the wait is put off without
/// spending a retry, and once it moves the task comes back through Gating
/// (rebase, gate, merge) with no implementer turn.
#[test]
fn a_persistent_conflict_waits_for_the_base_and_lands_without_an_agent_turn() {
    let mut world = World::new();
    world.auto_merge = true;
    world.add("t1");
    let files = vec!["src/lib.rs".to_string()];
    {
        let mut git = world.git.0.lock().unwrap();
        git.rebase_conflicts.insert("t1".to_string(), files.clone());
    }

    world.once(); // the pre-gate rebase and T2's conflict; T3: the agent
    world.once(); // the fresh attempt's rebase conflicts again: wait
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Blocked);
    match &task.blocked_reason {
        Some(BlockedReason::Infra { detail }) => {
            assert!(detail.starts_with(CONFLICT_WAITS_FOR_BASE), "{detail}");
            assert!(detail.contains("base=base0"), "{detail}");
        }
        other => panic!("expected a conflict wait, got {other:?}"),
    }
    let runs_before = agent_runs(&world);

    // Due, but the base has not moved: put off, no retry spent, no wake.
    world.clock.0.fetch_add(4_000, Ordering::SeqCst);
    world.once();
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Blocked);
    assert_eq!(
        task.auto_recover_count, 0,
        "an unmoved base spends no retry"
    );
    assert!(
        task.retry_after
            .is_some_and(|at| at > world.clock.0.load(Ordering::SeqCst))
    );

    // The base moves and the conflict is gone: back through Gating only.
    {
        let mut git = world.git.0.lock().unwrap();
        git.base += 1;
        git.rebase_conflicts.clear();
    }
    world.clock.0.fetch_add(4_000, Ordering::SeqCst);
    // Gating is polled by the long-running modes, as the live factory runs.
    world.run(Mode::Drain, &|| false);
    assert_eq!(world.state("t1"), TaskState::Done);
    assert_eq!(agent_runs(&world), runs_before, "no implementer turn");
}

/// Review 2 (P2-1): a base that never moves, or a fetch that keeps failing,
/// holds a conflict wait only for `MAX_HOLD_SECS`; then the wake spends a
/// retry, so the RFC-033 cap ends in a person's block.
#[test]
fn a_conflict_wait_on_a_base_that_never_moves_is_held_only_so_long() {
    use crate::factory::conflict_wait::MAX_HOLD_SECS;
    let mut world = World::new();
    world.auto_merge = true;
    world.add("t1");
    world
        .git
        .0
        .lock()
        .unwrap()
        .rebase_conflicts
        .insert("t1".to_string(), vec!["src/lib.rs".to_string()]);
    world.once();
    world.once();
    assert_eq!(world.state("t1"), TaskState::Blocked);
    world.git.0.lock().unwrap().fail_fetch = true;

    world.clock.0.fetch_add(4_000, Ordering::SeqCst);
    world.once();
    assert_eq!(world.state("t1"), TaskState::Blocked, "held while young");
    assert_eq!(world.task("t1").auto_recover_count, 0);

    world.clock.0.fetch_add(MAX_HOLD_SECS, Ordering::SeqCst);
    world.once();
    let task = world.task("t1");
    assert_eq!(task.auto_recover_count, 1, "past the cap a retry is spent");
    assert_ne!(task.state, TaskState::Blocked);
}

/// Review 2 (P2-3): a task titled with another task's tag neither blocks on
/// its own factory commit nor carries the tag into its commit or PR title.
#[test]
fn a_task_title_tag_reaches_neither_the_commit_nor_the_pull_request() {
    use aaf_domain::ports::TaskStore;
    use aaf_domain::task::{Priority, Task};
    let world = World::new();
    let mut task = Task::new_root(
        "t1",
        super::fakes::REPO,
        "follow-up to the review (t-other001)".to_string(),
        super::fakes::spec(),
        Priority::P2,
        1,
    );
    task.state = TaskState::Ready;
    world.db.insert_task(&task).unwrap();
    world.git.0.lock().unwrap().pr = Some(crate::git::PrOutcome::Opened {
        url: "https://example.invalid/pr/7".to_string(),
    });

    world.once();

    assert_eq!(
        world.state("t1"),
        TaskState::Review,
        "the guard reads the commit subjects"
    );
    let messages = world.git.0.lock().unwrap().messages.clone();
    assert!(!messages.is_empty());
    assert!(
        messages.iter().all(|m| !m.contains("(t-other001)")),
        "{messages:?}"
    );
}

/// Review 3 (P3-6): the hold compares against a fetched base, so a push the
/// local ref has not seen yet ends the wait.
#[test]
fn the_hold_fetches_so_a_remote_push_ends_the_wait() {
    let mut world = World::new();
    world.auto_merge = true;
    world.add("t1");
    world
        .git
        .0
        .lock()
        .unwrap()
        .rebase_conflicts
        .insert("t1".to_string(), vec!["src/lib.rs".to_string()]);
    world.once();
    world.once();
    assert_eq!(world.state("t1"), TaskState::Blocked);
    world.git.0.lock().unwrap().base_on_fetch = Some(1);
    world.clock.0.fetch_add(4_000, Ordering::SeqCst);
    world.once();
    let task = world.task("t1");
    assert_ne!(task.state, TaskState::Blocked, "the fetched base moved");
    assert_eq!(task.auto_recover_count, 1);
}

/// Review 3 (P3-2): the hold cap counts from the task's first wait, so a
/// base that never moves reaches a person after the cap and the RFC-033
/// backoffs, not after a cap per wait.
#[test]
fn a_base_that_never_moves_reaches_a_person() {
    use crate::factory::conflict_wait::MAX_HOLD_SECS;
    let mut world = World::new();
    world.auto_merge = true;
    world.add("t1");
    world
        .git
        .0
        .lock()
        .unwrap()
        .rebase_conflicts
        .insert("t1".to_string(), vec!["src/lib.rs".to_string()]);
    world.once();
    world.once();
    world.clock.0.fetch_add(MAX_HOLD_SECS, Ordering::SeqCst);
    let mut reached = false;
    for _ in 0..12 {
        world.clock.0.fetch_add(1_800, Ordering::SeqCst);
        world.run(Mode::Drain, &|| false);
        let task = world.task("t1");
        if task.state == TaskState::Blocked && task.retry_after.is_none() {
            reached = true;
            break;
        }
    }
    assert!(reached, "{:?}", world.task("t1"));
}
