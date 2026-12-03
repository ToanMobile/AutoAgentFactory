//! b178: a full disk pauses dispatch instead of blocking task after task
//! (six OfficeReader tasks went to needs_human on `No space left on device`).

use std::sync::atomic::Ordering;

use aaf_domain::task::{Task, TaskState};

use super::fakes::REPO;
use super::world::World;
use crate::factory::disk_pause::{DISK_PAUSE_SECS, is_disk_paused};

const GIB: u64 = 1024 * 1024 * 1024;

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
