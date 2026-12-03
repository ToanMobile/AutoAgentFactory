//! b178: a full disk pauses dispatch instead of blocking task after task
//! (six OfficeReader tasks went to needs_human on `No space left on device`).

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use aaf_domain::blocked::BlockedReason;
use aaf_domain::ports::TaskStore;
use aaf_domain::task::{Task, TaskState};

use super::fakes::REPO;
use super::world::World;
use crate::factory::disk_pause::{DISK_PAUSE_SECS, is_disk_paused, pause_for_disk};
use crate::factory::ports::GitOps;
use crate::factory::{Hooks, Mode, run_with_audit_and_stop};

const GIB: u64 = 1024 * 1024 * 1024;

const ENOSPC: &str = "git error: `git worktree add -b aaf/t1 /wt/t1 main` failed: \
                      fatal: could not create work tree dir '/wt/t1': No space left on device";

fn untouched(task: &Task) {
    assert_eq!(task.state, TaskState::Ready, "{task:?}");
    assert!(task.blocked_reason.is_none(), "{task:?}");
    assert!(task.retry_after.is_none(), "{task:?}");
    assert_eq!(task.auto_recover_count, 0, "{task:?}");
}

/// Below the hard threshold nothing that cuts a worktree starts: no task
/// tree, no plan base tree, and the task keeps its state (no block, no
/// retry, no attempt charged).
#[test]
fn b178_low_disk_cuts_no_worktree_and_the_task_stays_ready() {
    let world = World::new();
    world.add("t1");
    world.git.0.lock().unwrap().free_bytes = Some(GIB);

    let summary = world.once();

    {
        let git = world.git.0.lock().unwrap();
        assert_eq!(git.task_worktree_calls, 0, "no `worktree add`");
        assert_eq!(git.integrations, 0, "no plan/batch tree either");
    }
    assert_eq!(summary.agent_runs, 0, "{summary:?}");
    assert!(summary.blocked.is_empty(), "{summary:?}");
    assert!(summary.disk_paused, "{summary:?}");
    untouched(&world.task("t1"));
    assert!(is_disk_paused(&world.db, REPO, world.clock.0.load(Ordering::SeqCst)).unwrap());

    // Space is back: the pause is not cut short by one reading; once it has
    // run out the next preflight reads the disk again and dispatches.
    world.git.0.lock().unwrap().free_bytes = Some(100 * GIB);
    assert_eq!(world.once().agent_runs, 0, "still paused");
    world
        .clock
        .0
        .fetch_add(DISK_PAUSE_SECS + 1, Ordering::SeqCst);
    let summary = world.once();
    assert!(!summary.disk_paused, "{summary:?}");
    assert_eq!(world.git.0.lock().unwrap().task_worktree_calls, 1);
}

/// The first `No space left on device` pauses the repository: with three
/// ready tasks, only one worktree is attempted (one coding slot), and the
/// other two are left exactly as they were.
#[test]
fn b178_first_enospc_pauses_dispatch_after_one_worktree_attempt() {
    let world = World::new();
    assert_eq!(world.max_parallel, 1, "N slots would mean up to N attempts");
    for id in ["t1", "t2", "t3"] {
        world.add(id);
    }
    world.git.0.lock().unwrap().fail_task_worktree = Some(ENOSPC.to_string());
    // The host reading corroborates the error (review P1-1): low, but over
    // the hard guard so the preflight alone does not pause first.
    world.git.0.lock().unwrap().free_bytes = Some(10 * GIB);

    let summary = world.once();

    assert_eq!(
        world.git.0.lock().unwrap().task_worktree_calls,
        1,
        "{summary:?}"
    );
    assert_eq!(summary.blocked.len(), 1, "{summary:?}");
    let hit = world.task(&summary.blocked[0]);
    assert!(
        matches!(hit.blocked_reason, Some(BlockedReason::Infra { .. })),
        "the task that hit it is an infra block that comes back (b177): {hit:?}"
    );
    for id in ["t1", "t2", "t3"] {
        if id != summary.blocked[0] {
            untouched(&world.task(id));
        }
    }
}

/// While the repository is paused for disk space, a gate round (which cuts
/// a batch tree) is held in `--auto` instead of run; the task stays Gating
/// and no retry is spent.
#[test]
fn b178_disk_pause_holds_gate_rounds_in_auto() {
    let world = World::new();
    world.add("t1");
    for state in [TaskState::Running, TaskState::Gating] {
        world.db.set_state("t1", state, None, 1_000).unwrap();
    }
    pause_for_disk(&world.db, REPO, 1_000).unwrap();
    let deps = world.deps();
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };
    // The resumed gate is queued after the first check; stop right after.
    let checks = AtomicUsize::new(0);
    let stop = || checks.fetch_add(1, Ordering::SeqCst) >= 1;
    let summary = run_with_audit_and_stop(&deps, None, Mode::Auto, &hooks, &stop).unwrap();

    assert_eq!(summary.gate_runs, 0, "{summary:?}");
    assert_eq!(world.git.0.lock().unwrap().integrations, 0);
    let task = world.task("t1");
    assert_eq!(task.state, TaskState::Gating, "{task:?}");
    assert!(task.blocked_reason.is_none(), "{task:?}");
}

/// Under the soft threshold `--auto` reclaims idle task trees in-run (not
/// only at startup): Cancelled and Blocked trees are offered to the reclaim,
/// live work is not.
#[test]
fn b178_auto_reclaims_idle_task_trees_under_the_soft_threshold() {
    let world = World::new();
    for (id, state) in [("tc", TaskState::Cancelled), ("tb", TaskState::Blocked)] {
        world.add(id);
        world.db.set_state(id, state, None, 1_000).unwrap();
    }
    // Between the hard and soft thresholds: no pause, but reclaim.
    world.git.0.lock().unwrap().free_bytes = Some(10 * GIB);
    let deps = world.deps();
    let hooks = Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    };
    let checks = AtomicUsize::new(0);
    let stop = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
    let summary = run_with_audit_and_stop(&deps, None, Mode::Auto, &hooks, &stop).unwrap();

    assert!(!summary.disk_paused, "{summary:?}");
    let git = world.git.0.lock().unwrap();
    assert_eq!(git.reclaim_calls.len(), 1, "{summary:?}");
    let mut ids = git.reclaim_calls[0].clone();
    ids.sort_unstable();
    assert_eq!(ids, ["tb", "tc"]);
}

/// The production adapter: `RealGit` reads free space and reclaims the tree
/// it cut itself (an uncanonicalized temp path, as `aaf run` passes one),
/// leaving a protected one alone.
#[test]
fn b178_real_git_reads_free_space_and_reclaims_its_own_idle_tree() {
    let fx = super::git_real::Fixture::new();
    assert!(fx.ops.free_disk_bytes().is_some());
    let idle = fx.ops.task_worktree("tc").unwrap();
    let busy = fx.ops.task_worktree("tr").unwrap();

    let report = fx.ops.reclaim_idle_trees(
        &[
            ("tc".to_string(), TaskState::Cancelled),
            ("tr".to_string(), TaskState::Cancelled),
        ],
        &HashSet::from(["tr".to_string()]),
    );

    assert!(!idle.path.exists(), "{report:?}");
    assert_eq!(report.removed_worktrees.len(), 1, "{report:?}");
    assert!(busy.path.is_dir());
}
