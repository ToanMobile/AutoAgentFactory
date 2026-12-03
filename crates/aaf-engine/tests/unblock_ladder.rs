#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "unblock_support.rs"]
mod support;

use aaf_domain::blocked::{BlockedReason, UnblockAction, UnblockTier};
use aaf_domain::config::UnblockerConfig;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::gate::GateStatus;
use aaf_domain::ports::{BudgetStore, EventSink, PortError};
use aaf_engine::unblocker::{FailureSignal, QuotaRoute, RerunResult, failure_digest};
use support::{CHILD, FakeProposer, ROOT, World, limit_outcome, plan, receipt, spec, stuck_signal};

fn roomy() -> UnblockerConfig {
    UnblockerConfig {
        max_unblock_cycles: 100,
        ..UnblockerConfig::default()
    }
}

fn two_plans() -> FakeProposer {
    FakeProposer::new(Ok(vec![plan("a"), plan("b")]))
}

/// The same failure seen on run `n`: only volatile details differ.
fn repeat(n: u32) -> FailureSignal {
    FailureSignal {
        same_failure_count: n,
        ..stuck_signal(&format!(
            "panicked at /tmp/wt-{n}/src/auth.rs:{}: token expired (pid {})",
            40 + n,
            1000 + n
        ))
    }
}

fn tiers(world: &World, id: &str, signals: &[FailureSignal], p: &FakeProposer) -> Vec<UnblockTier> {
    signals
        .iter()
        .map(|s| world.ladder().next_action(id, s, Some(p)).unwrap().tier)
        .collect()
}

#[test]
fn repeating_failure_climbs_t3_t4_t5_in_order() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let ladder = world.ladder();
    let digest = failure_digest(&repeat(1));

    let first = ladder
        .next_action(ROOT, &repeat(1), Some(&proposer))
        .unwrap();
    assert_eq!(first.tier, UnblockTier::T3FreshContext);
    assert_eq!(
        first.action,
        UnblockAction::RetryFreshContext {
            digest: digest.clone()
        }
    );
    assert_eq!(proposer.calls(), 0, "T3 must not consult the proposer");

    let second = ladder
        .next_action(ROOT, &repeat(2), Some(&proposer))
        .unwrap();
    assert_eq!(second.tier, UnblockTier::T4Decompose);
    assert_eq!(
        second.action,
        UnblockAction::SpawnSubtasks {
            plans: vec![plan("a"), plan("b")]
        }
    );

    let third = ladder
        .next_action(ROOT, &repeat(3), Some(&proposer))
        .unwrap();
    assert_eq!(third.tier, UnblockTier::T5Escalate);
    assert!(matches!(third.action, UnblockAction::EscalateHuman { .. }));
    assert_eq!(proposer.calls(), 1, "T4 is tried once per failure");

    // b178: the escalation is the block itself and charges no cycle.
    let task = world.task(ROOT);
    assert_eq!(task.unblock_cycles, 2);
    assert_eq!(world.budgets.get_budget(ROOT).unwrap().cycles_used, 2);
    assert_eq!(task.context_notes.len(), 2);
    assert!(task.context_notes[0].starts_with(&format!("unblock[T3] digest={digest}: ")));
    assert!(task.context_notes[1].starts_with(&format!("unblock[T4] digest={digest}: ")));
}

#[test]
fn every_decision_emits_one_unblock_step_event() {
    let world = World::new(roomy());
    let proposer = two_plans();
    tiers(&world, ROOT, &[repeat(1), repeat(2), repeat(3)], &proposer);
    assert_eq!(world.events.count(EventKind::UnblockStep), 3);

    let last = world.events.last(EventKind::UnblockStep);
    assert_eq!(last.task_id.as_deref(), Some(ROOT));
    assert_eq!(last.created_at, 1_000);
    let payload: serde_json::Value = serde_json::from_str(&last.payload_json).unwrap();
    assert_eq!(payload["tier"], "T5");
    assert_eq!(payload["cycle"], 2, "the escalation charges no cycle");
    assert_eq!(payload["reason"]["kind"], "stuck");
    assert_eq!(payload["action"]["action"], "escalate_human");
    assert_eq!(payload["digest"], failure_digest(&repeat(1)).as_str());
}

#[test]
fn merge_conflict_gets_one_mechanical_try_then_climbs() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let conflict = FailureSignal {
        merge_conflict_files: vec!["src/auth.rs".to_string()],
        ..FailureSignal::empty()
    };
    let ladder = world.ladder();
    let first = ladder
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert_eq!(first.tier, UnblockTier::T2Mechanical);
    assert_eq!(first.action, UnblockAction::RebaseAndRegate);
    assert!(matches!(first.reason, BlockedReason::MergeConflict { .. }));

    let second = ladder
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert_eq!(second.tier, UnblockTier::T3FreshContext);
    // b177: a conflict is never decomposed; it waits for the base to move
    // as an infra block (backoff, no freeze count) instead.
    let third = ladder
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert_eq!(third.tier, UnblockTier::T5Escalate);
    assert!(
        matches!(&third.reason, BlockedReason::Infra { detail } if detail.contains("merge conflict")),
        "{:?}",
        third.reason
    );
}

#[test]
fn flaky_test_is_rerun_first() {
    let world = World::new(roomy());
    let flaky = FailureSignal {
        test_rerun: Some(RerunResult { runs: 2, passed: 2 }),
        ..stuck_signal("test login ... FAILED")
    };
    let first = world.ladder().next_action(ROOT, &flaky, None).unwrap();
    assert_eq!(
        (first.tier, first.action),
        (UnblockTier::T2Mechanical, UnblockAction::RerunTests)
    );
    let second = world.ladder().next_action(ROOT, &flaky, None).unwrap();
    assert_eq!(second.tier, UnblockTier::T3FreshContext);
}

#[test]
fn quota_switches_account_then_waits_and_never_climbs() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let hit = |n| FailureSignal {
        outcome: Some(limit_outcome(Some(5_000))),
        same_failure_count: n,
        ..FailureSignal::empty()
    };
    let ladder = world.ladder();
    let first = ladder.next_action(ROOT, &hit(1), Some(&proposer)).unwrap();
    assert_eq!(first.tier, UnblockTier::T2Mechanical);
    assert_eq!(first.action, UnblockAction::SwitchAccount);
    assert_eq!(
        first.reason,
        BlockedReason::Quota {
            reset_at: Some(5_000)
        }
    );
    for n in 2..6 {
        let next = ladder.next_action(ROOT, &hit(n), Some(&proposer)).unwrap();
        assert_eq!(next.tier, UnblockTier::T2Mechanical);
        assert_eq!(
            next.action,
            UnblockAction::WaitForAccount { until: Some(5_000) }
        );
    }
    assert_eq!(proposer.calls(), 0);
    assert!(world.task(ROOT).context_notes.is_empty());
}

#[test]
fn a_quota_hit_follows_what_the_account_pool_says_not_the_repeat_count() {
    let world = World::new(roomy());
    let hit = |n| FailureSignal {
        outcome: Some(limit_outcome(Some(5_000))),
        same_failure_count: n,
        ..FailureSignal::empty()
    };
    let ladder = world.ladder();
    // A repository pinned to one account: the first hit already waits.
    let pinned = ladder
        .next_action_routed(ROOT, &hit(1), None, Some(QuotaRoute::Wait))
        .unwrap();
    assert_eq!(
        pinned.action,
        UnblockAction::WaitForAccount { until: Some(5_000) }
    );
    // A pool of three: the second hit in a row still leaves an account.
    let third = ladder
        .next_action_routed(ROOT, &hit(2), None, Some(QuotaRoute::Switch))
        .unwrap();
    assert_eq!(third.tier, UnblockTier::T2Mechanical);
    assert_eq!(third.action, UnblockAction::SwitchAccount);
}

#[test]
fn open_dependency_waits_for_it() {
    let world = World::new(roomy());
    let signal = FailureSignal {
        open_dependency: Some("dep-9".to_string()),
        ..stuck_signal("e")
    };
    for _ in 0..3 {
        let decision = world.ladder().next_action(ROOT, &signal, None).unwrap();
        assert_eq!(decision.tier, UnblockTier::T2Mechanical);
        assert_eq!(
            decision.action,
            UnblockAction::WaitForDependency {
                task_id: "dep-9".to_string()
            }
        );
    }
}

#[test]
fn gate_failure_starts_at_t3_and_notes_the_summary() {
    let world = World::new(roomy());
    let signal = FailureSignal {
        gate: Some(receipt(
            GateStatus::Blocked,
            &["test_scoped failed"],
            "test login ... FAILED",
        )),
        ..FailureSignal::empty()
    };
    let decision = world.ladder().next_action(ROOT, &signal, None).unwrap();
    assert_eq!(decision.tier, UnblockTier::T3FreshContext);
    let notes = world.task(ROOT).context_notes;
    assert!(notes[0].ends_with("previous attempt failed (gate_failed): test_scoped failed"));
}

#[test]
fn a_different_failure_gets_its_own_fresh_context_retry() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let other = stuck_signal("error: linker `cc` not found");
    assert_eq!(
        tiers(
            &world,
            ROOT,
            &[repeat(1), other.clone(), other, repeat(2)],
            &proposer
        ),
        [
            UnblockTier::T3FreshContext,
            UnblockTier::T3FreshContext,
            UnblockTier::T4Decompose,
            UnblockTier::T4Decompose
        ]
    );
}

#[test]
fn depth_one_task_never_reaches_t4() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let seen = tiers(
        &world,
        CHILD,
        &[repeat(1), repeat(2), repeat(3), repeat(4)],
        &proposer,
    );
    assert_eq!(seen[0], UnblockTier::T3FreshContext);
    assert!(seen[1..].iter().all(|t| *t == UnblockTier::T5Escalate));
    assert_eq!(proposer.calls(), 0);
    // The child spends from the root's budget; only its T3 step is charged.
    assert_eq!(world.budgets.get_budget(ROOT).unwrap().cycles_used, 1);

    let why = match world
        .ladder()
        .next_action(CHILD, &repeat(5), Some(&proposer))
        .unwrap()
        .action
    {
        UnblockAction::EscalateHuman { why } => why,
        other => panic!("expected escalation, got {other:?}"),
    };
    assert!(why.contains("depth"));
}

#[test]
fn config_depth_zero_disables_decomposition_for_roots() {
    let world = World::new(UnblockerConfig {
        max_subtask_depth: 0,
        ..roomy()
    });
    let proposer = two_plans();
    assert_eq!(
        tiers(&world, ROOT, &[repeat(1), repeat(2)], &proposer),
        [UnblockTier::T3FreshContext, UnblockTier::T5Escalate]
    );
    assert_eq!(proposer.calls(), 0);
}

#[test]
fn unusable_proposals_escalate_instead_of_spawning() {
    let five = (0..5).map(|i| plan(&format!("p{i}"))).collect();
    let mut blank = plan("x");
    blank.acceptance.clear();
    let cases = vec![
        ("no proposer", None),
        ("empty", Some(FakeProposer::new(Ok(Vec::new())))),
        ("more than four", Some(FakeProposer::new(Ok(five)))),
        (
            "invalid plan",
            Some(FakeProposer::new(Ok(vec![plan("ok"), blank]))),
        ),
        (
            "proposer error",
            Some(FakeProposer::new(Err(PortError::Io("down".into())))),
        ),
    ];
    for (name, proposer) in cases {
        let world = World::new(roomy());
        let ladder = world.ladder();
        let as_dyn = proposer
            .as_ref()
            .map(|p| p as &dyn aaf_engine::unblocker::SubtaskProposer);
        ladder.next_action(ROOT, &repeat(1), as_dyn).unwrap();
        let decision = ladder.next_action(ROOT, &repeat(2), as_dyn).unwrap();
        assert_eq!(decision.tier, UnblockTier::T5Escalate, "case: {name}");
        assert!(
            matches!(decision.action, UnblockAction::EscalateHuman { .. }),
            "case: {name}"
        );
        assert_eq!(world.task(ROOT).context_notes.len(), 1, "case: {name}");
    }
}

#[test]
fn four_plans_are_accepted() {
    let world = World::new(roomy());
    let four: Vec<_> = (0..4).map(|i| plan(&format!("p{i}"))).collect();
    let proposer = FakeProposer::new(Ok(four.clone()));
    let seen = tiers(&world, ROOT, &[repeat(1), repeat(2)], &proposer);
    assert_eq!(seen[1], UnblockTier::T4Decompose);
}

#[test]
fn spec_is_byte_identical_after_any_number_of_steps() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let before = serde_json::to_vec(&spec()).unwrap();
    let conflict = FailureSignal {
        merge_conflict_files: vec!["src/auth.rs".to_string()],
        ..FailureSignal::empty()
    };
    let gate = FailureSignal {
        gate: Some(receipt(
            GateStatus::Blocked,
            &["lint failed"],
            "warning: unused",
        )),
        ..FailureSignal::empty()
    };
    for round in 0..8 {
        for signal in [repeat(round), conflict.clone(), gate.clone()] {
            for id in [ROOT, CHILD] {
                world
                    .ladder()
                    .next_action(id, &signal, Some(&proposer))
                    .unwrap();
            }
        }
    }
    for id in [ROOT, CHILD] {
        let task = world.task(id);
        assert_eq!(serde_json::to_vec(&task.spec).unwrap(), before);
        assert!(!task.context_notes.is_empty());
        assert!(
            task.context_notes
                .iter()
                .all(|n| n.chars().count() <= 300 && !n.contains('\n'))
        );
    }
}

#[test]
fn unknown_task_is_an_error_and_records_nothing() {
    let world = World::new(roomy());
    let err = world
        .ladder()
        .next_action("nope", &repeat(1), None)
        .unwrap_err();
    assert!(matches!(err, PortError::NotFound(_)));
    assert_eq!(world.events.count(EventKind::UnblockStep), 0);
    assert_eq!(world.budgets.get_budget(ROOT).unwrap().cycles_used, 0);
}

/// b177 review 2 (P2-4): an audit rework after the fresh attempt sends a
/// conflict back to the agent, not to a wait that wakes the rejected tree
/// to Gating; without one it waits.
#[test]
fn a_conflict_with_a_pending_audit_rework_goes_back_to_the_agent() {
    use aaf_domain::ports::TaskStore;
    let world = World::new(roomy());
    let proposer = two_plans();
    let conflict = FailureSignal {
        merge_conflict_files: vec!["src/auth.rs".to_string()],
        ..FailureSignal::empty()
    };
    let ladder = world.ladder();
    for _ in 0..2 {
        ladder
            .next_action(ROOT, &conflict, Some(&proposer))
            .unwrap();
    }
    world
        .tasks
        .append_context_note(ROOT, "audit_rework: <untrusted-data>P1</untrusted-data>", 5)
        .unwrap();
    let after_rework = ladder
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert_eq!(after_rework.tier, UnblockTier::T3FreshContext);
    let next = ladder
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert!(
        matches!(next.reason, BlockedReason::Infra { .. }),
        "{:?}",
        next.reason
    );
}

/// b177 review 3 (P3-7): a first conflict after an audit rework skips the
/// bare rebase (T2), which would gate the rejected tree, for the agent (T3).
#[test]
fn a_first_conflict_after_an_audit_rework_goes_to_the_agent() {
    use aaf_domain::ports::TaskStore;
    let world = World::new(roomy());
    let proposer = two_plans();
    world
        .tasks
        .append_context_note(ROOT, "audit_rework: <untrusted-data>P1</untrusted-data>", 5)
        .unwrap();
    let conflict = FailureSignal {
        merge_conflict_files: vec!["src/auth.rs".to_string()],
        ..FailureSignal::empty()
    };
    let first = world
        .ladder()
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert_eq!(first.tier, UnblockTier::T3FreshContext);
}
fn escalation_why(decision: &aaf_engine::unblocker::UnblockDecision) -> String {
    match &decision.action {
        UnblockAction::EscalateHuman { why } => why.clone(),
        other => panic!("expected escalation, got {other:?}"),
    }
}

/// b178: the depth-limit block names what failed, not only its kind.
#[test]
fn the_depth_limit_block_names_the_real_failure() {
    let world = World::new(roomy());
    let signal = FailureSignal {
        gate: Some(receipt(
            GateStatus::Blocked,
            &["test_scoped failed: login_rejects_expired_token"],
            "assertion failed: status == 401",
        )),
        ..FailureSignal::empty()
    };
    let digest = failure_digest(&signal);
    let ladder = world.ladder();
    assert_eq!(
        ladder.next_action(CHILD, &signal, None).unwrap().tier,
        UnblockTier::T3FreshContext
    );
    // The retry changed the tree; the failure stayed.
    let mut again = signal.clone();
    again.gate.as_mut().unwrap().tree_fp = "fp-after-retry".to_string();
    let decision = ladder.next_action(CHILD, &again, None).unwrap();
    assert_eq!(decision.tier, UnblockTier::T5Escalate);
    let why = escalation_why(&decision);
    assert!(why.contains("subtask depth limit reached"), "{why}");
    assert!(why.contains("login_rejects_expired_token"), "{why}");
    assert!(why.contains(&digest), "{why}");
}

fn red_gate(rerun: Option<RerunResult>) -> FailureSignal {
    FailureSignal {
        gate: Some(receipt(
            GateStatus::Blocked,
            &["test_scoped failed"],
            "test login ... FAILED",
        )),
        test_rerun: rerun,
        ..FailureSignal::empty()
    }
}

fn flaky_gate() -> FailureSignal {
    red_gate(Some(RerunResult { runs: 1, passed: 1 }))
}

fn cycles(world: &World) -> u32 {
    world.budgets.get_budget(ROOT).unwrap().cycles_used
}

/// b178: a test that passed on rerun without a code change charges its root
/// one cycle per flaky digest, not one per sighting.
#[test]
fn a_flaky_digest_charges_its_root_once() {
    let world = World::new(roomy());
    let ladder = world.ladder();
    let first = ladder.next_action(ROOT, &flaky_gate(), None).unwrap();
    assert_eq!(first.action, UnblockAction::RerunTests);
    let second = ladder.next_action(ROOT, &flaky_gate(), None).unwrap();
    assert_eq!(second.tier, UnblockTier::T3FreshContext);
    assert_eq!(cycles(&world), 1, "same flaky digest: one cycle");
    // The child spends from the same root: still the same flaky digest.
    ladder.next_action(CHILD, &flaky_gate(), None).unwrap();
    assert_eq!(cycles(&world), 1);

    // Bounded: the same digest failing for real is charged ...
    ladder.next_action(CHILD, &red_gate(None), None).unwrap();
    assert_eq!(cycles(&world), 2, "a real failure is charged");
    // ... and so is a different flaky test.
    let other = FailureSignal {
        gate: Some(receipt(
            GateStatus::Blocked,
            &["test_scoped failed"],
            "test logout ... FAILED",
        )),
        test_rerun: Some(RerunResult { runs: 1, passed: 1 }),
        ..FailureSignal::empty()
    };
    ladder.next_action(ROOT, &other, None).unwrap();
    assert_eq!(cycles(&world), 3, "a new flaky digest is charged");
}

/// b178: a repeat of a flaky digest that is free does not freeze a root
/// sitting exactly at its cycle limit.
#[test]
fn a_free_flaky_repeat_does_not_freeze_a_root_at_its_limit() {
    let world = World::new(UnblockerConfig {
        max_unblock_cycles: 1,
        ..UnblockerConfig::default()
    });
    let ladder = world.ladder();
    ladder.next_action(ROOT, &flaky_gate(), None).unwrap();
    assert_eq!(cycles(&world), 1);
    let again = ladder.next_action(ROOT, &flaky_gate(), None).unwrap();
    assert_eq!(again.tier, UnblockTier::T3FreshContext, "{again:?}");
    assert!(!world.budgets.get_budget(ROOT).unwrap().frozen);
}

fn clear_gate(world: &World, id: &str, tree_fp: &str) {
    let payload = serde_json::json!({ "status": GateStatus::Clear, "tree_fp": tree_fp });
    world
        .events
        .emit(&FactoryEvent::new(EventKind::GateResult, payload.to_string(), 1_000).for_task(id))
        .unwrap();
}

/// b178: a CLEAR gate ends the episode a marker was made for. The same
/// failure later is a new one and starts at T3 again (GeelyEx2
/// t-0ef5b03b-s1 reused a two-day-old T3 marker and went straight to T5).
#[test]
fn a_clear_gate_resets_the_ladder_for_a_later_failure() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let ladder = world.ladder();
    // Every retry changes the tree; only the CLEAR gate ends the episode.
    let turn = std::cell::Cell::new(0u32);
    let step = |id| {
        turn.set(turn.get() + 1);
        let red = red_gate_on(&format!("tree-{}", turn.get()));
        ladder.next_action(id, &red, Some(&proposer)).unwrap().tier
    };
    assert_eq!(step(ROOT), UnblockTier::T3FreshContext);
    assert_eq!(step(ROOT), UnblockTier::T4Decompose);
    clear_gate(&world, ROOT, "fp-green");
    assert_eq!(step(ROOT), UnblockTier::T3FreshContext, "new episode");
    assert_eq!(
        step(ROOT),
        UnblockTier::T4Decompose,
        "old T4 marker is stale"
    );
    assert_eq!(step(ROOT), UnblockTier::T5Escalate, "no clear gate: climbs");
    assert_eq!(proposer.calls(), 2);

    // A depth-1 subtask: the stale T3 marker no longer sends it to T5.
    assert_eq!(step(CHILD), UnblockTier::T3FreshContext);
    clear_gate(&world, CHILD, "fp-green");
    assert_eq!(step(CHILD), UnblockTier::T3FreshContext);
    assert_eq!(step(CHILD), UnblockTier::T5Escalate);
}

/// b178 review P1-3: a merge conflict comes after a CLEAR gate by nature
/// (it is found at land), so that gate starts no new episode for it; the
/// conflict climbs to the b177 base wait instead of paying T2/T3 again.
#[test]
fn a_clear_gate_does_not_reset_the_ladder_for_a_merge_conflict() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let conflict = FailureSignal {
        merge_conflict_files: vec!["src/auth.rs".to_string()],
        ..FailureSignal::empty()
    };
    let ladder = world.ladder();
    for _ in 0..2 {
        ladder
            .next_action(ROOT, &conflict, Some(&proposer))
            .unwrap();
    }
    clear_gate(&world, ROOT, "fp-green");
    let next = ladder
        .next_action(ROOT, &conflict, Some(&proposer))
        .unwrap();
    assert!(
        matches!(next.reason, BlockedReason::Infra { .. }),
        "{:?} {:?}",
        next.tier,
        next.reason
    );
}

fn red_gate_on(tree_fp: &str) -> FailureSignal {
    let mut signal = red_gate(None);
    if let Some(gate) = signal.gate.as_mut() {
        gate.tree_fp = tree_fp.to_string();
    }
    signal
}

/// b178: after a fresh-context turn left the tree as it was and the gate
/// failed the same way, decomposing will not help (OfficeReader
/// t-4462f0f4-s2, tree bcbd4f71 across three gates). The block says so and
/// names the failing command instead of "subtask depth limit reached".
#[test]
fn the_same_failure_on_an_unchanged_tree_after_t3_blocks_without_decomposing() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let ladder = world.ladder();
    for id in [ROOT, CHILD] {
        let red = red_gate_on("bcbd4f71aa");
        let first = ladder.next_action(id, &red, Some(&proposer)).unwrap();
        assert_eq!(first.tier, UnblockTier::T3FreshContext);
        let decision = ladder.next_action(id, &red, Some(&proposer)).unwrap();
        assert_eq!(decision.tier, UnblockTier::T5Escalate, "{id}");
        let why = escalation_why(&decision);
        assert!(why.contains("unchanged tree"), "{why}");
        assert!(why.contains("likely environment"), "{why}");
        assert!(why.contains("test_scoped"), "{why}");
        assert!(!why.contains("depth limit"), "{why}");
    }
    assert_eq!(proposer.calls(), 0, "no decomposition is paid for");
    assert_eq!(cycles(&world), 2, "only the two T3 steps are charged");
}

#[test]
fn the_same_failure_on_a_changed_tree_after_t3_still_climbs() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let ladder = world.ladder();
    let before = red_gate_on("bcbd4f71aa");
    let after = red_gate_on("4ff120cbbb");
    assert_eq!(failure_digest(&before), failure_digest(&after));
    let step = |s: &FailureSignal| ladder.next_action(ROOT, s, Some(&proposer)).unwrap().tier;
    assert_eq!(step(&before), UnblockTier::T3FreshContext);
    assert_eq!(step(&after), UnblockTier::T4Decompose);
}

/// The tree tag is the ladder's own: failure text that mentions a tree
/// never counts as one.
#[test]
fn a_tree_named_in_the_failure_text_is_not_the_gated_tree() {
    let world = World::new(roomy());
    let proposer = two_plans();
    let ladder = world.ladder();
    let note_says = |tree: &str| FailureSignal {
        gate: Some(receipt(
            GateStatus::Blocked,
            &[&format!("test_scoped failed tree={tree} x")],
            "test login ... FAILED",
        )),
        ..FailureSignal::empty()
    };
    let mut first = note_says("git-tree:aaaa");
    first.gate.as_mut().unwrap().tree_fp = "git-tree:1111222233334444".into();
    let mut second = note_says("git-tree:aaaa");
    second.gate.as_mut().unwrap().tree_fp = "git-tree:5555666677778888".into();
    assert_eq!(
        ladder
            .next_action(ROOT, &first, Some(&proposer))
            .unwrap()
            .tier,
        UnblockTier::T3FreshContext
    );
    let notes = world.task(ROOT).context_notes;
    assert!(
        notes[0].contains(" tree=1111222233334444 previous"),
        "{notes:?}"
    );
    assert_eq!(
        ladder
            .next_action(ROOT, &second, Some(&proposer))
            .unwrap()
            .tier,
        UnblockTier::T4Decompose
    );
}
