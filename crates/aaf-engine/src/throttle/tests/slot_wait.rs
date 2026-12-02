//! Plan v2 item 1: which `aaf slot` processes below a light gate command
//! count as waiting for a heavy slot (and pause the command's clock).

use crate::throttle::slot_wait::waiting_slot_pids;

const LISTING: &str = "\
  100     1   100 S    /bin/sh -c bash scripts/aaf_scoped_test.sh
  101   100   100 S    bash scripts/aaf_scoped_test.sh
  102   101   100 S    aaf slot -- ./gradlew test
  200     1   200 S    aaf slot -- ./gradlew other-repo
";

#[test]
fn a_childless_aaf_slot_in_the_tree_is_waiting() {
    assert_eq!(
        waiting_slot_pids(LISTING, 100, &|_| true, &|_| false),
        vec![102]
    );
}

#[test]
fn another_groups_waiter_does_not_count() {
    assert!(waiting_slot_pids(LISTING, 300, &|_| true, &|_| false).is_empty());
    assert_eq!(
        waiting_slot_pids(LISTING, 200, &|_| true, &|_| false),
        vec![200]
    );
}

#[test]
fn an_admitted_slot_with_its_command_running_is_not_waiting() {
    let listing = format!("{LISTING}  103   102   100 S    ./gradlew test\n");
    assert!(waiting_slot_pids(&listing, 100, &|_| true, &|_| false).is_empty());
}

#[test]
fn a_stopped_or_zombie_slot_process_is_not_waiting() {
    for stat in ["T", "Z+", "T+"] {
        let listing = format!("  100     1   100 {stat}    aaf slot -- x\n");
        assert!(
            waiting_slot_pids(&listing, 100, &|_| true, &|_| false).is_empty(),
            "{stat}"
        );
    }
}

/// A script's own program named `aaf` (or `exec -a aaf`) is not this binary.
#[test]
fn a_process_that_is_not_this_aaf_binary_is_not_waiting() {
    assert!(waiting_slot_pids(LISTING, 100, &|_| false, &|_| false).is_empty());
}

#[test]
fn a_helper_that_left_the_group_is_still_in_the_tree() {
    let listing = "\
  100     1   100 S    /bin/sh -c x
  101   100   555 S    /opt/aaf/bin/aaf slot -- y
";
    assert_eq!(
        waiting_slot_pids(listing, 100, &|_| true, &|_| false),
        vec![101]
    );
}

/// The pause holds while a waiter is seen and ends at the cap, so a queue
/// that never admits still lets the command's own clock run out.
#[test]
fn the_pause_lasts_while_waiting_and_stops_at_the_cap() {
    use crate::confine_core::proc::Supervise;
    use crate::throttle::slot_wait::SlotWaitSupervisor;
    use std::time::Duration;

    let mut sup =
        SlotWaitSupervisor::with_probe(Duration::from_secs(10), Box::new(|pgid| pgid == 7));
    let mut paused = Vec::new();
    for s in [0u64, 3, 6, 9, 12, 15] {
        paused.push(sup.tick(7, Duration::from_secs(s)));
    }
    assert_eq!(paused, vec![true, true, true, true, false, false]);
    assert!(sup.finish().waited >= Duration::from_secs(10));

    // Nothing waiting: never paused.
    let mut idle = SlotWaitSupervisor::with_probe(Duration::from_secs(10), Box::new(|_| false));
    assert!(!idle.tick(7, Duration::ZERO));
    assert!(!idle.tick(7, Duration::from_secs(5)));
    assert_eq!(idle.finish().waited, Duration::ZERO);
}

/// b168 (blind review P2-2): a waiter started in the background beside real
/// work must not stop the clock of that work.
#[test]
fn a_waiter_beside_running_work_does_not_count() {
    let listing = "\
  100     1   100 S    /bin/sh -c x
  101   100   100 S    aaf slot --estimate-mb 999999 -- true
  102   100   100 R    ./gradlew test
";
    assert!(waiting_slot_pids(listing, 100, &|_| true, &|_| false).is_empty());
}

/// b168 (blind review P2-1): a timeout is slot starvation only when the
/// host still saw the command waiting for its slot when it was killed, not
/// when a long wait was followed by a command that then hung.
#[test]
fn the_report_says_whether_the_slot_was_still_awaited_at_the_kill() {
    use crate::confine_core::proc::Supervise;
    use crate::throttle::slot_wait::SlotWaitSupervisor;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    for still_waiting in [true, false] {
        let waiting = Arc::new(AtomicBool::new(true));
        let probe_flag = waiting.clone();
        let mut sup = SlotWaitSupervisor::with_probe(
            Duration::from_secs(60),
            Box::new(move |_| probe_flag.load(Ordering::SeqCst)),
        );
        sup.tick(7, Duration::ZERO);
        sup.tick(7, Duration::from_secs(30));
        // Admitted (or not) before the kill.
        waiting.store(still_waiting, Ordering::SeqCst);
        sup.before_kill(7);
        let report = sup.finish();
        assert!(report.waited >= Duration::from_secs(30));
        assert_eq!(report.waiting_at_kill, still_waiting);
    }
}

/// b168 (blind review P2-4): global flags before the subcommand
/// (`aaf --json slot`) still name a slot waiter.
#[test]
fn global_flags_before_slot_still_name_a_waiter() {
    let listing = "\
  100     1   100 S    /bin/sh -c x
  101   100   100 S    /opt/aaf/bin/aaf --json slot -- ./gradlew test
";
    assert_eq!(
        waiting_slot_pids(listing, 100, &|_| true, &|_| false),
        vec![101]
    );
}

/// R22 (agy P2): while it waits, `aaf slot` runs the host load probes
/// (`sysctl`, `vm_stat`, `iostat` on macOS). A waiter with only those
/// children, verified by file identity, is still waiting.
#[test]
fn a_waiter_running_a_host_load_probe_is_still_waiting() {
    let listing = format!("{LISTING}  103   102   100 S    /usr/sbin/iostat -C -n 0 -c 2 -w 1\n");
    assert_eq!(
        waiting_slot_pids(&listing, 100, &|_| true, &|pid| pid == 103),
        vec![102]
    );
}

/// A child that only looks like a probe (a gate command named `iostat`, or
/// `exec -a`) is the admitted command: the slot is no longer awaited.
#[test]
fn a_child_named_like_a_probe_but_not_the_host_tool_is_real_work() {
    let listing = format!("{LISTING}  103   102   100 S    /usr/sbin/iostat -C -n 0 -c 2 -w 1\n");
    assert!(waiting_slot_pids(&listing, 100, &|_| true, &|_| false).is_empty());
}

/// R22 (b170 follow-up): only the exact bounded probe commands count. A
/// wrapped command that runs a probe tool for good (`vm_stat 1` prints
/// forever) is the admitted command, even when it is the real tool.
#[test]
fn a_wrapped_command_that_uses_a_probe_tool_is_real_work() {
    for cmd in [
        "/usr/bin/vm_stat 1",
        "/usr/sbin/iostat -w 1",
        "/usr/sbin/sysctl -a",
    ] {
        let listing = format!("{LISTING}  103   102   100 S    {cmd}\n");
        assert!(
            waiting_slot_pids(&listing, 100, &|_| true, &|_| true).is_empty(),
            "{cmd}"
        );
    }
}

/// Blind review (b171): the admission loop of a waiting `aaf slot` reads the
/// held slots' groups with `ps`; that exact bounded `ps` keeps it a waiter.
#[test]
fn a_waiter_reading_held_slot_groups_with_ps_is_still_waiting() {
    let cmd = format!("/bin/ps -A -o {}", crate::throttle::probe::PS_GROUP_COLUMNS);
    let listing = format!("{LISTING}  103   102   100 S    {cmd}\n");
    assert_eq!(
        waiting_slot_pids(&listing, 100, &|_| true, &|pid| pid == 103),
        vec![102]
    );
    let other = format!("{LISTING}  103   102   100 S    /bin/ps -A -ww -o pid=,command=\n");
    assert!(waiting_slot_pids(&other, 100, &|_| true, &|_| true).is_empty());
}
