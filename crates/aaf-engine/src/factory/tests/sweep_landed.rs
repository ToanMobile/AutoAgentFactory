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

fn claim(id: &str, pr: Option<u64>, source: LandedSource) -> LandedClaim {
    LandedClaim {
        task_id: id.to_string(),
        commit: MERGE.to_string(),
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
    assert_eq!(payload["commit_sha"], MERGE);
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
