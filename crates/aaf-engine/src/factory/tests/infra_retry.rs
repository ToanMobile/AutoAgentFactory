//! RFC-033: a task blocked by upstream infra is scheduled to come back on
//! its own with backoff (60 s doubling to 30 min, at most 6 times), without
//! a webhook per attempt and without counting towards the global freeze.

use std::sync::atomic::Ordering;

use aaf_domain::blocked::BlockedReason;
use aaf_domain::event::EventKind;
use aaf_domain::ports::{EventSink, TaskStore};
use aaf_domain::task::TaskState;

use super::world::World;
use crate::factory::infra_retry::{INFRA_RETRY_MAX, block_infra, infra_backoff_secs};

fn infra() -> BlockedReason {
    BlockedReason::Infra {
        detail: "api 529 overloaded".into(),
    }
}

fn to_blocked(world: &World, id: &str) {
    world
        .db
        .set_state(id, TaskState::Running, None, 900)
        .unwrap();
}

fn webhooks(world: &World) -> usize {
    world.notifier.0.lock().unwrap().len()
}

#[test]
fn backoff_doubles_from_a_minute_and_caps_at_thirty_minutes() {
    let got: Vec<i64> = (0..INFRA_RETRY_MAX + 2).map(infra_backoff_secs).collect();
    assert_eq!(got, [60, 120, 240, 480, 960, 1_800, 1_800, 1_800]);
}

#[test]
fn infra_block_schedules_a_silent_retry_that_the_scheduler_wakes() {
    let world = World::new();
    world.add("t1");
    to_blocked(&world, "t1");
    let deps = world.deps();
    block_infra(&deps, &world.task("t1"), &infra(), "unblock T5: infra").unwrap();

    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Blocked);
    assert_eq!(task.retry_after, Some(1_000 + 60));
    assert_eq!(webhooks(&world), 0, "intermediate attempts send no webhook");
    let ev = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::TaskStateChanged], 1)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&ev[0].payload_json).unwrap();
    assert_eq!(payload["to"], "blocked");
    assert_eq!(payload["auto_retry_at"], 1_060);

    assert!(
        world
            .db
            .wake_due_blocked_tasks(&deps.settings.repo_root, 1_059)
            .unwrap()
            .is_empty()
    );
    let woken = world
        .db
        .wake_due_blocked_tasks(&deps.settings.repo_root, 1_060)
        .unwrap();
    assert_eq!(woken, ["t1"]);
    assert_eq!(world.state("t1"), TaskState::Ready);
    assert_eq!(world.task("t1").auto_recover_count, 1);
}

#[test]
fn after_the_last_retry_the_block_is_final_and_notifies_once() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let mut now = 1_000;
    for attempt in 0..INFRA_RETRY_MAX {
        to_blocked(&world, "t1");
        world.clock.0.store(now, Ordering::SeqCst);
        block_infra(&deps, &world.task("t1"), &infra(), "infra").unwrap();
        let due = now + infra_backoff_secs(attempt);
        assert_eq!(world.task("t1").retry_after, Some(due));
        now = due;
        assert_eq!(
            world
                .db
                .wake_due_blocked_tasks(&deps.settings.repo_root, now)
                .unwrap()
                .len(),
            1
        );
    }
    assert_eq!(webhooks(&world), 0);
    to_blocked(&world, "t1");
    block_infra(&deps, &world.task("t1"), &infra(), "infra").unwrap();
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Blocked);
    assert_eq!(task.retry_after, None);
    assert_eq!(webhooks(&world), 1, "the final block tells a person");
    assert!(
        world
            .db
            .wake_due_blocked_tasks(&deps.settings.repo_root, now + 99_999)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_factory_parks_a_repeated_upstream_5xx_as_a_silent_self_retrying_block() {
    let world = World::new();
    world.add("t1");
    let tail = "Error: HTTP 503 Service Unavailable";
    world.runner.script(
        "t1",
        (0..6).map(|_| super::fakes::failed_outcome(tail)).collect(),
    );
    for _ in 0..4 {
        world.once();
        if world.state("t1") == TaskState::Blocked {
            break;
        }
    }
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Blocked, "{task:?}");
    assert!(matches!(
        task.blocked_reason,
        Some(BlockedReason::Infra { .. })
    ));
    assert!(task.retry_after.is_some(), "scheduled comeback: {task:?}");
    assert_eq!(webhooks(&world), 0);
}

/// b168 (blind review P2-7): only the inconclusive cross-audit path may
/// wake a task to gating. An infra block whose detail an agent's output
/// made look like that marker still wakes to Ready.
#[test]
fn agent_text_shaped_like_the_audit_marker_still_wakes_to_ready() {
    use aaf_domain::blocked::{AUDIT_NO_VERDICT, BlockedReason};
    use aaf_domain::ports::TaskStore;
    let world = World::new();
    let task = world.add("t1");
    let deps = world.deps();
    let reason = BlockedReason::Infra {
        detail: format!("{AUDIT_NO_VERDICT}: connection reset by peer"),
    };
    crate::factory::infra_retry::block_infra(&deps, &task, &reason, "agent infra").unwrap();
    let woken = world
        .db
        .wake_due_blocked_tasks(super::fakes::REPO, i64::MAX / 2)
        .unwrap();
    assert_eq!(woken, vec!["t1"]);
    assert_eq!(world.state("t1"), aaf_domain::task::TaskState::Ready);
}

/// b177 (blind review P1-1): a machine failure while the finished tree is
/// being gated, audited or reviewed wakes back to Gating, not to a paid
/// implementer turn; one before the work is done still wakes to Ready.
#[test]
fn a_machine_failure_while_gating_wakes_to_gating_not_to_the_agent() {
    let world = World::new();
    world.add("t1");
    world.add("t2");
    for id in ["t1", "t2"] {
        world
            .db
            .set_state(id, TaskState::Running, None, 900)
            .unwrap();
    }
    world
        .db
        .set_state("t1", TaskState::Gating, None, 901)
        .unwrap();
    let deps = world.deps();
    for id in ["t1", "t2"] {
        let out = crate::factory::worker::block_infra(
            &deps,
            id,
            "write receipt: No space left on device (os error 28)",
        );
        assert!(out.error.is_some());
    }
    let mut woken = world
        .db
        .wake_due_blocked_tasks(super::fakes::REPO, i64::MAX / 2)
        .unwrap();
    woken.sort();
    assert_eq!(woken, vec!["t1", "t2"]);
    assert_eq!(world.state("t1"), TaskState::Gating);
    assert_eq!(world.state("t2"), TaskState::Ready);
}

/// An agent's text shaped like the re-gate marker still wakes to Ready.
#[test]
fn agent_text_shaped_like_the_regate_marker_still_wakes_to_ready() {
    let world = World::new();
    let task = world.add("t1");
    let deps = world.deps();
    let reason = BlockedReason::Infra {
        detail: format!("{}: x", aaf_domain::blocked::REGATE_ON_WAKE),
    };
    block_infra(&deps, &task, &reason, "agent infra").unwrap();
    world
        .db
        .wake_due_blocked_tasks(super::fakes::REPO, i64::MAX / 2)
        .unwrap();
    assert_eq!(world.state("t1"), TaskState::Ready);
}
