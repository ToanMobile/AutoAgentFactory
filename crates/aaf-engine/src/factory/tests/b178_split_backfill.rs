//! b178 G5: subtasks split before the chaining rules (a918d90) have no edge
//! between siblings; a startup backfill applies the same rules to them once.

use aaf_domain::blocked::BlockedReason;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::pipeline::{PlanContract, PlanFileChange};
use aaf_domain::ports::{EventSink, RunStore, TaskStore};
use aaf_domain::task::{ImmutableSpec, Task, TaskState};

use super::world::World;
use crate::factory::unblock::backfill_split_edges;
use crate::plan_debate::canonical_plan_hash;

fn child(world: &World, parent: &Task, n: u32, description: &str, state: TaskState) -> String {
    let spec = ImmutableSpec {
        description: description.to_string(),
        acceptance: vec!["works".to_string()],
    };
    let id = format!("{}-s{n}", parent.id);
    let mut task = Task::new_subtask(id.clone(), parent, format!("part {n}"), spec, 1).unwrap();
    task.state = state;
    if state == TaskState::Blocked {
        task.blocked_reason = Some(BlockedReason::NeedsHuman {
            why: "waiting for the owner".to_string(),
        });
    }
    world.db.insert_task(&task).unwrap();
    // The parent waits on each child, as a split leaves it.
    world.db.add_dep(&parent.id, &id).unwrap();
    id
}

fn converge(world: &World, task_id: &str, files: &[&str]) {
    let plan = PlanContract {
        summary: "plan".to_string(),
        tier_assessment: "M".to_string(),
        tier_reasons: vec![],
        invariants_and_edge_cases: vec![],
        red_green_tests: vec![],
        dispositions: vec![],
        open_questions: vec![],
        files_to_change: files
            .iter()
            .map(|p| PlanFileChange {
                path: (*p).to_string(),
                responsibility: "impl".to_string(),
                risk: "low".to_string(),
                ..Default::default()
            })
            .collect(),
    };
    let payload = serde_json::json!({
        "plan_contract": plan, "plan_contract_hash": canonical_plan_hash(&plan),
    });
    world
        .db
        .emit(
            &FactoryEvent::new(EventKind::PlanConverged, payload.to_string(), 5).for_task(task_id),
        )
        .unwrap();
}

/// Live GeelyEx2 t-505acc09-s2 says "Depends on subtask 1 being merged
/// first" yet had `blocked_by []`, so it could run before s1 landed.
#[test]
fn a_split_from_before_chaining_waits_for_its_earlier_sibling_after_startup() {
    let world = World::new();
    let parent = world.add("t-505acc09");
    let s1 = child(
        &world,
        &parent,
        1,
        "Add the routing seam in app/voice/VoiceRoutingLogic.kt",
        TaskState::Blocked,
    );
    let s2 = child(
        &world,
        &parent,
        2,
        "Wire the seam into the UI. Depends on subtask 1 being merged first.",
        TaskState::Ready,
    );

    world.once();

    assert_eq!(world.db.deps_of(&s2).unwrap(), vec![s1.clone()]);
    assert!(world.db.runs_for_task(&s2).unwrap().is_empty());
    assert_eq!(world.state(&s2), TaskState::Ready);

    let edges = world.db.all_deps().unwrap().len();
    world.once();
    assert_eq!(world.db.deps_of(&s2).unwrap(), vec![s1]);
    assert_eq!(world.db.all_deps().unwrap().len(), edges);
}

/// Specs without paths use the approved plans' files; an explicit
/// "Depends on subtask N" is an edge; independent siblings stay free. Sets
/// that already have an edge, or that the split engine made, are left as
/// they are; nothing waits on a cancelled sibling; it runs once per repo.
#[test]
fn the_backfill_uses_approved_plans_and_named_subtasks_once() {
    let world = World::new();
    let parent = world.add("t-q");
    let s1 = child(&world, &parent, 1, "Part one", TaskState::Ready);
    let s2 = child(&world, &parent, 2, "Part two", TaskState::Ready);
    let s3 = child(
        &world,
        &parent,
        3,
        "Part three. Depends on subtask 1 being merged first.",
        TaskState::Ready,
    );
    converge(&world, &s1, &["src/a.rs"]);
    converge(&world, &s2, &["src/b.rs"]);
    converge(&world, &s3, &["src/c.rs"]);

    // Already has a sibling edge.
    let p2 = world.add("t-r");
    let r1 = child(&world, &p2, 1, "One", TaskState::Ready);
    let r2 = child(&world, &p2, 2, "Two", TaskState::Ready);
    let r3 = child(&world, &p2, 3, "Three", TaskState::Ready);
    world.db.add_dep(&r3, &r1).unwrap();

    // A cancelled middle sibling is stepped over.
    let p3 = world.add("t-c");
    let c1 = child(&world, &p3, 1, "One", TaskState::Ready);
    child(&world, &p3, 2, "Two", TaskState::Cancelled);
    let c3 = child(&world, &p3, 3, "Three", TaskState::Ready);

    // Made by the proactive split engine, which wires its own DAG.
    let p4 = world.add("t-k");
    child(&world, &p4, 1, "One", TaskState::Ready);
    let k2 = child(&world, &p4, 2, "Two", TaskState::Ready);
    let created = serde_json::json!({"parent": "t-k", "key": "a", "title": "part 2"});
    world
        .db
        .emit(&FactoryEvent::new(EventKind::TaskCreated, created.to_string(), 2).for_task(&k2))
        .unwrap();

    let warnings = backfill_split_edges(&world.deps());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(world.db.deps_of(&s1).unwrap().is_empty());
    assert!(world.db.deps_of(&s2).unwrap().is_empty());
    assert_eq!(world.db.deps_of(&s3).unwrap(), vec![s1]);
    assert!(world.db.deps_of(&r2).unwrap().is_empty());
    assert_eq!(world.db.deps_of(&r3).unwrap(), vec![r1]);
    assert_eq!(world.db.deps_of(&c3).unwrap(), vec![c1.clone()]);
    assert!(world.db.deps_of(&k2).unwrap().is_empty());

    // Once per repository: an edge the owner removes is not put back.
    assert!(world.db.remove_dep(&c3, &c1).unwrap());
    assert!(backfill_split_edges(&world.deps()).is_empty());
    assert!(world.db.deps_of(&c3).unwrap().is_empty());
}

/// b178 review P2-4: only an earlier sibling counts, and a negated mention
/// adds no edge, so a forward reference cannot invert the order.
#[test]
fn the_backfill_ignores_forward_and_negated_subtask_mentions() {
    let world = World::new();
    let parent = world.add("t-fwd");
    let s1 = child(
        &world,
        &parent,
        1,
        "Add the seam in app/src/A.kt. Subtask 3 depends on subtask 1; also depends on subtask 3 later.",
        TaskState::Ready,
    );
    let s2 = child(
        &world,
        &parent,
        2,
        "Touch app/src/B.kt. This no longer depends on subtask 1.",
        TaskState::Ready,
    );
    let _s3 = child(&world, &parent, 3, "Touch app/src/C.kt.", TaskState::Ready);
    // Disjoint files: no chain rule applies, only the mentions could.
    let _ = backfill_split_edges(&world.deps());
    assert!(world.db.deps_of(&s1).unwrap().is_empty(), "no forward edge");
    assert!(world.db.deps_of(&s2).unwrap().is_empty(), "negated mention");
}
