//! Plan v2 item 2 (live GeelyEx2 run11): a reviewer or plan challenger whose
//! provider cannot log in parks its own task and never halts the factory.

use aaf_domain::ports::{InfraFailure, InfraKind};
use aaf_domain::task::TaskState;

use super::world::World;
use crate::factory::audit_turn::reviewer_infra_next_with;
use crate::factory::ports::Grant;
use crate::factory::worker::Next;

#[test]
fn a_reviewer_that_cannot_log_in_parks_its_task_then_blocks_it() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let infra = InfraFailure {
        kind: InfraKind::Auth,
        raw: "grok OIDC token expired; the refresh token is no longer valid".into(),
    };
    let grant = Grant::new(None, None);
    for _ in 0..crate::factory::post_audit::MAX_AUTH_WAITS {
        let next = reviewer_infra_next_with(&deps, "t1", &grant, &*world.pool, &infra).unwrap();
        assert!(matches!(next, Next::Wait { until: Some(_) }));
    }
    assert_ne!(world.state("t1"), TaskState::Blocked);
    let next = reviewer_infra_next_with(&deps, "t1", &grant, &*world.pool, &infra).unwrap();
    assert!(matches!(next, Next::Blocked));
    assert_eq!(world.state("t1"), TaskState::Blocked);
}

#[test]
fn a_reviewer_network_failure_still_retries_as_before() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let infra = InfraFailure {
        kind: InfraKind::Network,
        raw: "connection reset".into(),
    };
    let next = reviewer_infra_next_with(&deps, "t1", &Grant::new(None, None), &*world.pool, &infra)
        .unwrap();
    assert!(matches!(next, Next::RetryAfter { .. }));
}

/// b168 (blind review P2-5): an adopted PR's task cannot move to Blocked
/// (`Adopting -> Blocked` is refused); past the cap it keeps waiting and the
/// adopt lane's own retry cap ends it, instead of failing every turn.
#[test]
fn an_adopting_task_past_the_cap_waits_instead_of_failing_to_block() {
    use aaf_domain::ports::TaskStore;
    let world = World::new();
    // `Adopting` is entered only by inserting the task that way.
    let mut task = aaf_domain::task::Task::new_root(
        "t1",
        super::fakes::REPO,
        "adopt PR #9",
        super::fakes::spec(),
        aaf_domain::task::Priority::P2,
        1,
    );
    task.state = TaskState::Adopting;
    world.db.insert_task(&task).unwrap();
    let deps = world.deps();
    let infra = InfraFailure {
        kind: InfraKind::Auth,
        raw: "grok OIDC token expired".into(),
    };
    let grant = Grant::new(None, None);
    for _ in 0..=crate::factory::post_audit::MAX_AUTH_WAITS {
        let next = reviewer_infra_next_with(&deps, "t1", &grant, &*world.pool, &infra).unwrap();
        assert!(matches!(next, Next::Wait { until: Some(_) }));
    }
    assert_eq!(world.state("t1"), TaskState::Adopting);
}

/// R22 (agy P2): two sibling reviewers (dual review, parallel challengers)
/// can both pass the cap; the second finds the task already Blocked and
/// must not fail on the illegal `Blocked -> Blocked` move.
#[test]
fn a_second_sibling_past_the_cap_finds_the_task_blocked_and_does_not_fail() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let infra = InfraFailure {
        kind: InfraKind::Auth,
        raw: "grok OIDC token expired".into(),
    };
    let grant = Grant::new(None, None);
    for _ in 0..=crate::factory::post_audit::MAX_AUTH_WAITS {
        let _ = reviewer_infra_next_with(&deps, "t1", &grant, &*world.pool, &infra).unwrap();
    }
    assert_eq!(world.state("t1"), TaskState::Blocked);
    let next = reviewer_infra_next_with(&deps, "t1", &grant, &*world.pool, &infra).unwrap();
    assert!(matches!(next, Next::Blocked));
    assert_eq!(world.state("t1"), TaskState::Blocked);
}
