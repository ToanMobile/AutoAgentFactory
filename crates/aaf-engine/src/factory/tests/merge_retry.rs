//! Review tasks whose unattended merge was blocked by `ci_pending` or
//! `merge_in_progress` are retried by the review sweep with backoff and a cap.

use std::sync::atomic::Ordering;

use aaf_domain::config::LandMode;
use aaf_domain::event::EventKind;
use aaf_domain::ports::{EventSink, TaskStore};
use aaf_domain::task::TaskState;
use serde_json::json;

use super::world::World;
use crate::factory::merge_retry::{MERGE_RETRY_MAX, backoff_secs, retry_task};
use crate::git::PrOutcome;
use crate::pr_ops::PrMergeOutcome;

const URL: &str = "https://github.com/acme/app/pull/9";

fn set_clock(world: &World, ts: i64) {
    world.clock.0.store(ts, Ordering::SeqCst);
}

fn blocked(code: &str) -> PrMergeOutcome {
    PrMergeOutcome::Blocked {
        code: code.into(),
        reason: format!("{code} for test"),
        receipt: None,
    }
}

fn merged() -> PrMergeOutcome {
    PrMergeOutcome::AlreadyMerged {
        pr_number: 9,
        url: URL.into(),
    }
}

/// A task that reached Review with its PR open and the merge blocked by
/// `code` at `ts`, as `land = "pr-merge"` records it.
fn review_task_blocked(world: &World, id: &str, code: &str, ts: i64) {
    world.add(id);
    for state in [TaskState::Running, TaskState::Gating, TaskState::Review] {
        world.db.set_state(id, state, None, ts - 5).unwrap();
    }
    for (kind, payload) in [
        (EventKind::PrOpened, json!({ "url": URL })),
        (
            EventKind::MergeResult,
            json!({"merged": false, "kind": "pr_merge", "code": code, "url": URL, "head_sha": "abc123"}),
        ),
    ] {
        let ev = aaf_domain::event::FactoryEvent::new(kind, payload.to_string(), ts).for_task(id);
        world.db.emit(&ev).unwrap();
    }
}

fn merge_calls(world: &World) -> usize {
    world.git.0.lock().unwrap().merge_pr_calls.len()
}

fn script(world: &World, outcomes: Vec<PrMergeOutcome>) {
    world.git.0.lock().unwrap().merge_pr_script = outcomes.into();
}

#[test]
fn backoff_doubles_from_a_minute_and_caps_at_thirty_minutes() {
    assert_eq!(backoff_secs(1), 60);
    assert_eq!(backoff_secs(2), 120);
    assert_eq!(backoff_secs(3), 240);
    assert_eq!(backoff_secs(6), 1_800);
    assert_eq!(backoff_secs(20), 1_800);
}

#[test]
fn ci_pending_merge_is_retried_after_backoff_and_lands() {
    let world = World::new();
    review_task_blocked(&world, "t1", "ci_pending", 1_000);
    script(&world, vec![merged()]);
    let deps = world.deps();

    set_clock(&world, 1_030);
    assert!(!retry_task(&deps, &world.task("t1")).unwrap());
    assert_eq!(merge_calls(&world), 0, "backoff not elapsed");

    set_clock(&world, 1_061);
    assert!(retry_task(&deps, &world.task("t1")).unwrap());
    assert_eq!(world.state("t1"), TaskState::Done);
    let calls = world.git.0.lock().unwrap().merge_pr_calls.clone();
    assert_eq!(calls, vec![(URL.to_string(), "abc123".to_string())]);
}

#[test]
fn a_still_pending_retry_waits_longer_and_stays_in_review() {
    let world = World::new();
    review_task_blocked(&world, "t1", "merge_in_progress", 1_000);
    script(&world, vec![blocked("ci_pending"), merged()]);
    let deps = world.deps();

    set_clock(&world, 1_061);
    assert!(!retry_task(&deps, &world.task("t1")).unwrap());
    assert_eq!(world.state("t1"), TaskState::Review);
    // Second attempt waits backoff(2) from the last block.
    set_clock(&world, 1_061 + 119);
    assert!(!retry_task(&deps, &world.task("t1")).unwrap());
    assert_eq!(merge_calls(&world), 1);
    set_clock(&world, 1_061 + 120);
    assert!(retry_task(&deps, &world.task("t1")).unwrap());
    assert_eq!(world.state("t1"), TaskState::Done);
}

#[test]
fn retries_stop_at_the_cap_and_report_exhausted_once() {
    let world = World::new();
    review_task_blocked(&world, "t1", "ci_pending", 1_000);
    script(
        &world,
        (0..MERGE_RETRY_MAX + 3)
            .map(|_| blocked("ci_pending"))
            .collect(),
    );
    let deps = world.deps();
    let mut now = 1_000;
    for _ in 0..(MERGE_RETRY_MAX + 4) {
        now += 1_801;
        set_clock(&world, now);
        assert!(!retry_task(&deps, &world.task("t1")).unwrap());
    }
    // The land attempt counts as the first try.
    assert_eq!(merge_calls(&world), (MERGE_RETRY_MAX - 1) as usize);
    let exhausted = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::MergeResult], 100)
        .unwrap()
        .into_iter()
        .filter(|e| e.payload_json.contains("merge_retry_exhausted"))
        .count();
    assert_eq!(exhausted, 1);
    assert_eq!(world.state("t1"), TaskState::Review);
}

#[test]
fn failed_ci_or_a_review_block_is_never_retried() {
    for code in ["ci_failed", "cross_approval_required", "head_mismatch"] {
        let world = World::new();
        review_task_blocked(&world, "t1", code, 1_000);
        script(&world, vec![merged()]);
        set_clock(&world, 9_000);
        assert!(!retry_task(&world.deps(), &world.task("t1")).unwrap());
        assert_eq!(merge_calls(&world), 0, "{code}");
    }
}

#[test]
fn a_pr_merge_land_blocked_by_pending_ci_records_a_retryable_merge_result() {
    let mut world = World::new();
    world.repo.run.land = LandMode::PrMerge;
    world.add("t1");
    {
        let mut git = world.git.0.lock().unwrap();
        git.pr = Some(PrOutcome::Opened { url: URL.into() });
        git.merge_pr_script = vec![blocked("ci_pending")].into();
    }
    world.once();
    assert_eq!(world.state("t1"), TaskState::Review);
    let last = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::MergeResult], 10)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&last[0].payload_json).unwrap();
    assert_eq!(payload["code"], "ci_pending");
    assert_eq!(payload["merged"], false);
    assert_eq!(payload["url"], URL);
    // Why the merge was refused stays on the record (live PR #514 had only
    // `gate_blocked`).
    assert_eq!(payload["reason"], "ci_pending for test");
}

#[test]
fn a_retry_refused_by_the_merge_gate_records_why() {
    let world = World::new();
    review_task_blocked(&world, "t1", "ci_pending", 1_000);
    script(
        &world,
        vec![PrMergeOutcome::Blocked {
            code: "gate_blocked".into(),
            reason: "command test_scoped failed (exit 1)".into(),
            receipt: None,
        }],
    );
    set_clock(&world, 5_000);
    assert!(!retry_task(&world.deps(), &world.task("t1")).unwrap());
    let last = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::MergeResult], 10)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&last[0].payload_json).unwrap();
    assert_eq!(payload["code"], "gate_blocked");
    assert_eq!(payload["reason"], "command test_scoped failed (exit 1)");
}

#[test]
fn the_review_sweep_of_a_factory_run_performs_the_retry() {
    let world = World::new();
    review_task_blocked(&world, "t1", "ci_pending", 1_000);
    script(&world, vec![merged()]);
    set_clock(&world, 5_000);
    let summary = world.once();
    assert_eq!(world.state("t1"), TaskState::Done, "{summary:?}");
    assert_eq!(merge_calls(&world), 1);
}

/// R20 (live GeelyEx2 PR #510): other sessions pushed the base through every
/// optimistic re-verification; once the base is quiet the PR merges.
#[test]
fn a_merge_refused_because_the_base_kept_moving_is_retried() {
    let world = World::new();
    review_task_blocked(&world, "t1", "base_moved", 1_000);
    script(&world, vec![merged()]);
    let deps = world.deps();

    set_clock(&world, 1_061);
    assert!(retry_task(&deps, &world.task("t1")).unwrap());
    assert_eq!(world.state("t1"), TaskState::Done);
}

/// Plan v2 item 7: the periodic review sweep ran only when the factory was
/// idle, so a PR whose merge retry fell due stayed open for as long as any
/// other task worked.
#[test]
fn a_due_merge_retry_runs_while_another_task_is_still_working() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use aaf_domain::ports::{AgentOutcome, AgentRequest, AgentRunner, PortResult};

    use super::fakes::{FakeClock, FakeGit, ok_outcome};
    use crate::factory::{Hooks, Mode, run};

    struct SlowRunner {
        clock: Arc<FakeClock>,
        git: Arc<FakeGit>,
        merged_while_busy: Arc<AtomicBool>,
    }
    impl AgentRunner for SlowRunner {
        fn run(&self, req: &AgentRequest) -> PortResult<AgentOutcome> {
            if req.prompt.contains("task t2") {
                // The retry of t1 falls due while t2 is still running.
                self.clock.0.fetch_add(600, Ordering::SeqCst);
                let until = Instant::now() + Duration::from_secs(12);
                while Instant::now() < until {
                    if !self.git.0.lock().unwrap().merge_pr_calls.is_empty() {
                        self.merged_while_busy.store(true, Ordering::SeqCst);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Ok(ok_outcome())
        }
    }

    let world = World::new();
    review_task_blocked(&world, "t1", "base_moved", 1_000);
    script(&world, vec![merged()]);
    // Not due yet when the run starts: the start-up sweep leaves t1 alone.
    set_clock(&world, 1_010);
    world.add("t2");
    let merged_while_busy = Arc::new(AtomicBool::new(false));
    let mut deps = world.deps();
    deps.runner = Arc::new(SlowRunner {
        clock: world.clock.clone(),
        git: world.git.clone(),
        merged_while_busy: merged_while_busy.clone(),
    });
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };
    let summary = run(&deps, Mode::Auto, &hooks).unwrap();
    assert!(
        merged_while_busy.load(Ordering::SeqCst),
        "the due merge retry waited for t2 to finish: {summary:?}"
    );
    assert_eq!(world.state("t1"), TaskState::Done);
}

/// Live GeelyEx2 PR #515 (t-505acc09-s1): the base moved under an open
/// factory PR and its merge was refused `merge_conflict`. The task sat in
/// review for a human. A conflict is the factory's own work: the task goes
/// to the unblock ladder (rebase onto the base, gate and review again).
#[test]
fn a_pr_merge_land_refused_for_a_conflict_goes_to_the_unblock_ladder() {
    let mut world = World::new();
    world.repo.run.land = LandMode::PrMerge;
    world.add("t1");
    {
        let mut git = world.git.0.lock().unwrap();
        git.pr = Some(PrOutcome::Opened { url: URL.into() });
        git.merge_pr_script = vec![
            PrMergeOutcome::Blocked {
                code: "merge_conflict".into(),
                reason: "merge conflict with base abc: src/a.rs, src/b.rs".into(),
                receipt: None,
            },
            merged(),
        ]
        .into();
    }
    world.once();
    // Rebased, gated and reviewed again, then the same PR merged.
    assert_eq!(world.state("t1"), TaskState::Done);
    assert_eq!(merge_calls(&world), 2);
    // b168 (blind review P2-10): the base is fetched before the rebase, or
    // a stale remote ref makes the rebase a no-op.
    let ops = world.git.0.lock().unwrap().ops.clone();
    let refused = ops.iter().position(|o| *o == "merge_pr").unwrap();
    let rebase = refused + ops[refused..].iter().position(|o| *o == "rebase").unwrap();
    assert!(ops[refused..rebase].contains(&"fetch"), "{ops:?}");
    let steps = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::UnblockStep], 10)
        .unwrap();
    assert!(!steps.is_empty(), "no unblock step");
    let step: serde_json::Value = serde_json::from_str(&steps[0].payload_json).unwrap();
    assert_eq!(step["reason"]["kind"], "merge_conflict", "{step}");
    assert!(step.to_string().contains("src/a.rs"), "{step}");
}

/// b168 (blind review P2-9): a retry after `base_moved` that finds the PR
/// now conflicts with the base must not wait in review for a human: the
/// task goes back to gating, whose land routes the conflict to the ladder.
#[test]
fn a_retry_that_finds_a_conflict_sends_the_task_back_to_gating() {
    let world = World::new();
    review_task_blocked(&world, "t1", "base_moved", 1_000);
    script(
        &world,
        vec![PrMergeOutcome::Blocked {
            code: "merge_conflict".into(),
            reason: "merge conflict with base abc: src/a.rs".into(),
            receipt: None,
        }],
    );
    set_clock(&world, 5_000);
    assert!(!retry_task(&world.deps(), &world.task("t1")).unwrap());
    assert_eq!(world.state("t1"), TaskState::Gating);
}

/// R22 (agy P1): the retry runs off the scheduler thread on a snapshot. A
/// task that moved on meanwhile (an operator rework put it back to work)
/// must not be pulled into gating by a stale retry.
#[test]
fn a_conflicting_retry_leaves_a_task_that_already_left_review_alone() {
    let world = World::new();
    review_task_blocked(&world, "t1", "base_moved", 1_000);
    let snapshot = world.task("t1");
    world
        .db
        .set_state("t1", TaskState::Ready, None, 1_001)
        .unwrap();
    world
        .db
        .set_state("t1", TaskState::Running, None, 1_002)
        .unwrap();
    script(
        &world,
        vec![PrMergeOutcome::Blocked {
            code: "merge_conflict".into(),
            reason: "merge conflict with base abc: src/a.rs".into(),
            receipt: None,
        }],
    );
    set_clock(&world, 5_000);
    assert!(!retry_task(&world.deps(), &snapshot).unwrap());
    assert_eq!(world.state("t1"), TaskState::Running);
}

/// R22 (agy P1, claude axis 3): a PR whose retry found a conflict is rebased
/// onto the base before its gate runs again, so the stale tree is never
/// gated and reviewed only for the land to rediscover the conflict.
#[test]
fn a_conflicting_retry_rebases_before_the_task_is_gated_again() {
    let mut world = World::new();
    world.repo.run.land = LandMode::PrMerge;
    world.add("t1");
    {
        let mut git = world.git.0.lock().unwrap();
        git.pr = Some(PrOutcome::Opened { url: URL.into() });
        git.merge_pr_script = vec![blocked("base_moved")].into();
    }
    world.once();
    assert_eq!(world.state("t1"), TaskState::Review);
    script(
        &world,
        vec![
            PrMergeOutcome::Blocked {
                code: "merge_conflict".into(),
                reason: "merge conflict with base abc: src/a.rs".into(),
                receipt: None,
            },
            merged(),
        ],
    );
    let now = world.clock.0.load(Ordering::SeqCst);
    // The gated head the retry pins its merge to (the fake land has none).
    let pinned = aaf_domain::event::FactoryEvent::new(
        EventKind::MergeResult,
        json!({"merged": false, "kind": "pr_merge", "code": "base_moved", "url": URL, "head_sha": "abc123"})
            .to_string(),
        now,
    )
    .for_task("t1");
    world.db.emit(&pinned).unwrap();
    set_clock(&world, now + 10_000);
    assert!(!retry_task(&world.deps(), &world.task("t1")).unwrap());
    assert_eq!(world.state("t1"), TaskState::Gating);
    world.once();
    assert_eq!(world.state("t1"), TaskState::Done);
    let ops = world.git.0.lock().unwrap().ops.clone();
    let merges: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, o)| **o == "merge_pr")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(merges.len(), 3, "{ops:?}");
    let between = &ops[merges[1]..merges[2]];
    let fetch = between.iter().position(|o| *o == "fetch");
    let rebase = between.iter().position(|o| *o == "rebase");
    assert!(
        matches!((fetch, rebase), (Some(f), Some(r)) if f < r),
        "{ops:?}"
    );
}

/// R22 follow-up: when that rebase itself conflicts, the conflict goes
/// straight to the unblock ladder with no gate run on the stale tree.
#[test]
fn a_conflicting_retry_whose_rebase_conflicts_goes_to_the_ladder_ungated() {
    let mut world = World::new();
    world.repo.run.land = LandMode::PrMerge;
    world.add("t1");
    {
        let mut git = world.git.0.lock().unwrap();
        git.pr = Some(PrOutcome::Opened { url: URL.into() });
        git.merge_pr_script = vec![blocked("base_moved")].into();
    }
    world.once();
    assert_eq!(world.state("t1"), TaskState::Review);
    let now = world.clock.0.load(Ordering::SeqCst);
    let pinned = aaf_domain::event::FactoryEvent::new(
        EventKind::MergeResult,
        json!({"merged": false, "kind": "pr_merge", "code": "base_moved", "url": URL, "head_sha": "abc123"})
            .to_string(),
        now,
    )
    .for_task("t1");
    world.db.emit(&pinned).unwrap();
    script(
        &world,
        vec![PrMergeOutcome::Blocked {
            code: "merge_conflict".into(),
            reason: "merge conflict with base abc: src/a.rs".into(),
            receipt: None,
        }],
    );
    set_clock(&world, now + 10_000);
    assert!(!retry_task(&world.deps(), &world.task("t1")).unwrap());
    world
        .git
        .0
        .lock()
        .unwrap()
        .rebase_conflicts
        .insert("t1".into(), vec!["src/a.rs".into()]);
    let mark = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::TaskStateChanged], 1)
        .unwrap()[0]
        .id
        .unwrap();
    world.once();
    let after = |kind: EventKind| -> Vec<(i64, String)> {
        let mut evs: Vec<(i64, String)> = world
            .db
            .events_for_task_by_kinds("t1", &[kind], 100)
            .unwrap()
            .into_iter()
            .filter_map(|e| Some((e.id?, e.payload_json)))
            .filter(|(id, _)| *id > mark)
            .collect();
        evs.sort();
        evs
    };
    let steps = after(EventKind::UnblockStep);
    let (first_step, payload) = steps.first().expect("no unblock step");
    let step: serde_json::Value = serde_json::from_str(payload).unwrap();
    assert_eq!(step["reason"]["kind"], "merge_conflict", "{step}");
    // The stale tree is never gated: the first gate after the retry (if the
    // ladder's own rebase-and-regate runs one) comes after the ladder step.
    if let Some((first_gate, _)) = after(EventKind::GateResult).first() {
        assert!(first_step < first_gate, "gated before the ladder");
    }
    let ops = world.git.0.lock().unwrap().ops.clone();
    let retry = ops
        .iter()
        .enumerate()
        .filter(|(_, o)| **o == "merge_pr")
        .nth(1)
        .unwrap()
        .0;
    let rebase = retry + ops[retry..].iter().position(|o| *o == "rebase").unwrap();
    assert!(ops[retry..rebase].contains(&"fetch"), "{ops:?}");
}

/// Blind review (b170): the rebase-first rule must not hang on the retry's
/// state-change event (written after the move), and a failed fetch must not
/// block the task: it rebases onto the local base as the ladder does.
#[test]
fn a_gate_after_a_refused_conflicting_merge_rebases_even_without_the_move_event_and_a_fetch() {
    let mut world = World::new();
    world.repo.run.land = LandMode::PrMerge;
    world.add("t1");
    {
        let mut git = world.git.0.lock().unwrap();
        git.pr = Some(PrOutcome::Opened { url: URL.into() });
        git.merge_pr_script = vec![blocked("base_moved")].into();
    }
    world.once();
    assert_eq!(world.state("t1"), TaskState::Review);
    let now = world.clock.0.load(Ordering::SeqCst);
    let refused = aaf_domain::event::FactoryEvent::new(
        EventKind::MergeResult,
        json!({"merged": false, "kind": "pr_merge", "code": "merge_conflict", "url": URL, "head_sha": "abc123"})
            .to_string(),
        now,
    )
    .for_task("t1");
    world.db.emit(&refused).unwrap();
    // Moved without the retry's own TaskStateChanged event.
    world
        .db
        .set_state("t1", TaskState::Gating, None, now)
        .unwrap();
    script(&world, vec![merged()]);
    world.git.0.lock().unwrap().fail_fetch = true;
    let before = world.git.0.lock().unwrap().ops.len();
    world.once();
    let ops = world.git.0.lock().unwrap().ops.clone();
    let after = &ops[before..];
    let rebase = after.iter().position(|o| *o == "rebase");
    let merge = after.iter().position(|o| *o == "merge_pr");
    assert!(
        matches!((rebase, merge), (Some(r), Some(m)) if r < m),
        "{ops:?}"
    );
    assert_eq!(world.state("t1"), TaskState::Done);
}

/// R23 (agy P2): a head-locked task sent back by a conflicting retry was
/// checked for its head lock (and sent to a head-lock audit) on its stale
/// tree before the rebase the retry asked for; the rebase comes first.
#[test]
fn a_head_locked_conflicting_retry_is_rebased_before_its_head_lock_is_judged() {
    let mut world = World::new();
    world.repo.run.land = LandMode::PrMerge;
    world.add("t1");
    {
        let mut git = world.git.0.lock().unwrap();
        git.pr = Some(PrOutcome::Opened { url: URL.into() });
        git.merge_pr_script = vec![blocked("base_moved")].into();
    }
    world.once();
    assert_eq!(world.state("t1"), TaskState::Review);
    let now = world.clock.0.load(Ordering::SeqCst);
    let refused = aaf_domain::event::FactoryEvent::new(
        EventKind::MergeResult,
        json!({"merged": false, "kind": "pr_merge", "code": "merge_conflict", "url": URL, "head_sha": "abc123"})
            .to_string(),
        now,
    )
    .for_task("t1");
    world.db.emit(&refused).unwrap();
    world
        .db
        .set_state("t1", TaskState::Gating, None, now)
        .unwrap();
    {
        let mut gate = world.gate.state.lock().unwrap();
        gate.locked.insert("t1".to_string(), "lockfp1".to_string());
        gate.head_lock_seen_ops.clear();
    }
    script(&world, vec![merged()]);
    let before = world.git.0.lock().unwrap().ops.len();
    world.once();
    let seen = world.gate.state.lock().unwrap().head_lock_seen_ops.clone();
    let first = seen.first().expect("the head lock was judged");
    assert!(
        first[before..].contains(&"rebase"),
        "head lock judged before the rebase: {seen:?}"
    );
}
