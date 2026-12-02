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
