//! `aaf run` closes tasks whose work is already on the base (OfficeReader
//! PRs #592–#594, 2026-12-02), and never one that is being worked on or
//! still has open subtasks.

use aaf_domain::event::EventKind;
use aaf_domain::ports::{EventSink, TaskStore};
use aaf_domain::task::{Task, TaskState};

use super::fakes::spec;
use super::world::World;
use crate::factory::landed::{LandedClaim, LandedSource};

const MERGE: &str = "65bd23ff0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "1111111111111111111111111111111111111111";

fn claim(id: &str, pr: Option<u64>, source: LandedSource) -> LandedClaim {
    LandedClaim {
        task_id: id.to_string(),
        commit: MERGE.to_string(),
        head_oid: pr.map(|_| HEAD.to_string()),
        pr_number: pr,
        source,
    }
}

fn land(world: &World, claims: Vec<LandedClaim>) {
    world.git.0.lock().unwrap().landed.claims = claims;
}

#[test]
fn a_ready_task_whose_branch_pr_merged_is_done_without_running_again() {
    let world = World::new();
    world.add("t-cc905273");
    land(
        &world,
        vec![claim("t-cc905273", Some(594), LandedSource::Branch)],
    );

    let summary = world.once();

    assert_eq!(world.state("t-cc905273"), TaskState::Done);
    assert!(summary.done.iter().any(|id| id == "t-cc905273"));
    assert_eq!(summary.agent_runs, 0, "the landed work must not run again");
    let events = world
        .db
        .events_for_task_by_kinds("t-cc905273", &[EventKind::TaskStateChanged], 10)
        .unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(&events.last().unwrap().payload_json).unwrap();
    assert_eq!(payload["by"], "factory");
    assert_eq!(payload["source"], "landed_on_base");
    assert_eq!(payload["pr_number"], 594);
    // R20: the base commit is the landing, the PR head is what the task's
    // branch is removed at.
    assert_eq!(payload["landed_commit"], MERGE);
    assert_eq!(payload["commit_sha"], HEAD);
    let merge = world
        .db
        .events_for_task_by_kinds("t-cc905273", &[EventKind::MergeResult], 10)
        .unwrap();
    let merge: serde_json::Value = serde_json::from_str(&merge[0].payload_json).unwrap();
    assert_eq!(merge["head_sha"], HEAD);
    assert_eq!(merge["landed_commit"], MERGE);
}

#[test]
fn a_parent_with_an_open_subtask_stays_open() {
    // PR #593 came from `aaf/t-7956db8a` but finished only two of its
    // subtasks: the parent must not close while `-s4` is open.
    let world = World::new();
    let parent = world.add("t-7956db8a");
    for n in [2, 3, 4] {
        let mut child =
            Task::new_subtask(format!("t-7956db8a-s{n}"), &parent, "sub", spec(), 1).unwrap();
        child.state = TaskState::Ready;
        world.db.insert_task(&child).unwrap();
    }
    land(
        &world,
        vec![
            claim("t-7956db8a", Some(593), LandedSource::Branch),
            claim("t-7956db8a-s2", None, LandedSource::Trailer),
            claim("t-7956db8a-s3", None, LandedSource::Trailer),
        ],
    );

    world.once();

    assert_eq!(world.state("t-7956db8a-s2"), TaskState::Done);
    assert_eq!(world.state("t-7956db8a-s3"), TaskState::Done);
    assert_ne!(world.state("t-7956db8a"), TaskState::Done);
}

#[test]
fn only_tasks_nobody_is_working_on_are_looked_for() {
    let world = World::new();
    world.add("t-ready");
    // A task the adopt lane owns (a `Running` one is reaped back to `Ready`
    // when `aaf run` starts, before the sweep).
    let mut adopting = Task::new_root(
        "t-adopting",
        super::fakes::REPO,
        "adopt",
        spec(),
        aaf_domain::task::Priority::P2,
        1,
    );
    adopting.state = TaskState::Adopting;
    world.db.insert_task(&adopting).unwrap();
    world.add("t-cancelled");
    world
        .db
        .set_state("t-cancelled", TaskState::Cancelled, None, 5)
        .unwrap();

    world.once();

    let calls = world.git.0.lock().unwrap().landed_calls.clone();
    let first = calls.first().expect("the sweep asked for landed work");
    assert!(first.contains(&"t-ready".to_string()), "{first:?}");
    assert!(!first.contains(&"t-adopting".to_string()), "{first:?}");
    assert!(!first.contains(&"t-cancelled".to_string()), "{first:?}");
}

/// R20 (agy, Claude): a parent closes in the same sweep once its last open
/// subtasks closed there, whatever order the claims came in.
#[test]
fn a_parent_closes_after_its_subtasks_in_one_sweep() {
    let world = World::new();
    let parent = world.add("t-p");
    let mut child = Task::new_subtask("t-p-s1", &parent, "sub", spec(), 1).unwrap();
    child.state = TaskState::Ready;
    world.db.insert_task(&child).unwrap();
    land(
        &world,
        vec![
            claim("t-p", Some(7), LandedSource::Branch),
            claim("t-p-s1", None, LandedSource::Trailer),
        ],
    );

    world.once();

    assert_eq!(world.state("t-p-s1"), TaskState::Done);
    assert_eq!(world.state("t-p"), TaskState::Done);
}

/// R20: a task in review has a factory PR of its own; a trailer in someone
/// else's commit does not close it (that PR could still merge again).
#[test]
fn a_trailer_does_not_close_a_task_in_review() {
    let world = World::new();
    world.add("t-rev");
    for (state, at) in [
        (TaskState::Running, 2),
        (TaskState::Gating, 3),
        (TaskState::Review, 4),
    ] {
        world.db.set_state("t-rev", state, None, at).unwrap();
    }
    land(&world, vec![claim("t-rev", None, LandedSource::Trailer)]);

    world.once();

    assert_eq!(world.state("t-rev"), TaskState::Review);
}

/// b177: a subject tag in someone else's commit does not close a task in
/// review either; only its own PR does.
#[test]
fn a_subject_tag_does_not_close_a_task_in_review() {
    let world = World::new();
    world.add("t-rev");
    for (state, at) in [
        (TaskState::Running, 2),
        (TaskState::Gating, 3),
        (TaskState::Review, 4),
    ] {
        world.db.set_state("t-rev", state, None, at).unwrap();
    }
    land(&world, vec![claim("t-rev", None, LandedSource::Subject)]);

    world.once();

    assert_eq!(world.state("t-rev"), TaskState::Review);
}

/// R20 (agy, Claude): a long-running `aaf run --auto` sweeps again, so work
/// merged after it started is not picked up a second time.
#[test]
fn a_running_auto_loop_closes_work_that_lands_later() {
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::factory::Mode;

    let world = World::new();
    let calls = AtomicU32::new(0);
    let idle = || match calls.fetch_add(1, Ordering::SeqCst) {
        0 => {
            world.add("t-late");
            land(&world, vec![claim("t-late", Some(9), LandedSource::Branch)]);
            world.clock.0.fetch_add(
                crate::factory::sweep_landed::LANDED_SWEEP_EVERY_SECS + 1,
                Ordering::SeqCst,
            );
            true
        }
        _ => false,
    };

    let summary = world.run(Mode::Auto, &idle);

    assert_eq!(world.state("t-late"), TaskState::Done);
    assert_eq!(summary.agent_runs, 0, "the landed work must not run again");
}

/// R20 (Claude): a factory agent's commit naming another task in
/// `AAF-Task:` would close that task when merged; the task is stopped first.
#[test]
fn a_factory_commit_claiming_another_task_is_blocked() {
    let world = World::new();
    world.add("t-a");
    world.add("t-b");
    world.git.0.lock().unwrap().trailer_ids = vec!["t-a".to_string(), "t-b".to_string()];
    world.runner.script("t-a", vec![super::fakes::ok_outcome()]);
    world.runner.script("t-b", vec![super::fakes::ok_outcome()]);

    world.once();

    assert_eq!(world.state("t-a"), TaskState::Blocked);
    let why = world
        .task("t-a")
        .blocked_reason
        .map(|r| format!("{r:?}"))
        .unwrap_or_default();
    assert!(why.contains("AAF-Task") && why.contains("t-b"), "{why}");
}

/// R21 (claude): the sweep now runs every five minutes inside `--auto`; a
/// store error closing one task must not end the whole loop.
#[test]
fn a_store_error_closing_one_task_does_not_stop_the_run() {
    let world = World::new();
    world.add("t-broken");
    world.add("t-fine");
    land(
        &world,
        vec![
            claim("t-broken", Some(7), LandedSource::Branch),
            claim("t-fine", Some(8), LandedSource::Branch),
        ],
    );
    let db_path = world.tmp.path().join("aaf.db");
    world.git.0.lock().unwrap().on_landed = Some(Box::new(move || {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM tasks WHERE id = 't-broken';")
            .unwrap();
    }));

    let summary = world.once();

    assert_eq!(world.state("t-fine"), TaskState::Done);
    assert!(
        summary.errors.iter().any(|e| e.contains("t-broken")),
        "{:?}",
        summary.errors
    );
}

/// R21 (agy): a merged `aaf/<id>` PR whose commits also carry the trailer
/// closes from the PR (its number and head), not from the trailer claim
/// that happens to be listed first.
#[test]
fn the_branch_claim_wins_over_a_trailer_for_the_same_task() {
    let world = World::new();
    world.add("t-both");
    land(
        &world,
        vec![
            claim("t-both", None, LandedSource::Trailer),
            claim("t-both", Some(42), LandedSource::Branch),
        ],
    );

    world.once();

    assert_eq!(world.state("t-both"), TaskState::Done);
    let events = world
        .db
        .events_for_task_by_kinds("t-both", &[EventKind::TaskStateChanged], 10)
        .unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(&events.last().unwrap().payload_json).unwrap();
    assert_eq!(payload["pr_number"], 42, "{payload}");
    assert_eq!(payload["commit_sha"], HEAD, "{payload}");
}
