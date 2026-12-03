//! Gate failures of the moment (a git timeout under host load, an oracle run
//! timed out or killed, or an inner `aaf slot` waiting for a heavy slot) that
//! `settle` retries via the scheduler instead of blocking or re-coding the task.

use std::time::Duration;

use aaf_domain::gate::{CommandResult, GateStatus, LockStatus, Receipt, Severity, StoreStatus};
use aaf_domain::slot_log;

use crate::gate::helpers::{command_failed_exit_reason, command_timed_out_reason};
use crate::gate::runner::THROTTLE_NOTE;

/// Exit code returned by `aaf slot --timeout` when no heavy slot became free.
const EXIT_NO_SLOT: i32 = 75;
/// Fast slot exits (shorter than this) wait via non-blocking scheduler delay so
/// short `--timeout` wrappers do not burn all retries in a few seconds.
const FAST_SLOT_EXIT_MS: u64 = 60_000;
const SLOT_BACKOFF_SECS: [u64; 3] = [15, 30, 60];
const TRANSIENT_ONCE_BACKOFF_SECS: [u64; 3] = [1, 2, 4];
const TRANSIENT_AUTO_BACKOFF_SECS: [u64; 3] = [10, 20, 40];
const PROOF_DEVICE_BACKOFF_SECS: [u64; 2] = [60, 180];

/// True when the failed commands in a slot-starvation receipt exited quickly
/// (`< 60s`), meaning the scheduler should apply a short backoff before re-gating.
pub(in crate::factory) fn is_fast_slot_exit(receipt: &Receipt) -> bool {
    let max_failed_ms = receipt
        .commands
        .iter()
        .filter(|c| !c.passed())
        .map(|c| c.duration_ms)
        .max()
        .unwrap_or(0);
    max_failed_ms < FAST_SLOT_EXIT_MS
}

/// Non-blocking scheduler backoff duration for fast slot-starvation retry
/// `attempt` (1-based: 1 -> 15s, 2 -> 30s, 3+ -> 60s).
pub(in crate::factory) fn slot_starvation_backoff(attempt: u32) -> Duration {
    let idx = usize::try_from(attempt.saturating_sub(1)).unwrap_or(SLOT_BACKOFF_SECS.len() - 1);
    let secs = SLOT_BACKOFF_SECS
        .get(idx)
        .copied()
        .unwrap_or(*SLOT_BACKOFF_SECS.last().unwrap_or(&60));
    Duration::from_secs(secs)
}

/// Non-blocking backoff for transient gate errors (`auto_mode`: 10/20/40s; once: 1/2/4s).
pub(in crate::factory) fn transient_gate_backoff(attempt: u32, auto_mode: bool) -> Duration {
    let table = if auto_mode {
        &TRANSIENT_AUTO_BACKOFF_SECS
    } else {
        &TRANSIENT_ONCE_BACKOFF_SECS
    };
    let idx = usize::try_from(attempt.saturating_sub(1)).unwrap_or(table.len() - 1);
    let secs = table.get(idx).copied().unwrap_or(table[table.len() - 1]);
    Duration::from_secs(secs)
}

/// Non-blocking backoff while waiting in `Gating` for an offline proof device/emulator.
pub(in crate::factory) fn proof_device_backoff(attempt: u32) -> Duration {
    // Tests drive the device waits through the scheduler without sleeping;
    // the table itself is asserted in `production_device_backoff_is_1_then_3_minutes`.
    if cfg!(test) {
        return Duration::ZERO;
    }
    let idx =
        usize::try_from(attempt.saturating_sub(1)).unwrap_or(PROOF_DEVICE_BACKOFF_SECS.len() - 1);
    let secs = PROOF_DEVICE_BACKOFF_SECS
        .get(idx)
        .copied()
        .unwrap_or(*PROOF_DEVICE_BACKOFF_SECS.last().unwrap_or(&180));
    Duration::from_secs(secs)
}

/// A broken repository config fails the same way every time.
pub(super) fn is_config_error(error: &str) -> bool {
    error
        .strip_prefix("io: ")
        .unwrap_or(error)
        .starts_with("config:")
}

/// The oracle runs only on a clear gate and adds its reason last: a timed
/// out or killed oracle run says nothing about the change.
pub(super) fn is_transient_oracle(receipt: &Receipt) -> bool {
    receipt.reasons.last().is_some_and(|reason| {
        matches!(
            reason.as_str(),
            "oracle: inconclusive (timed out)" | "oracle: inconclusive (killed by signal)"
        )
    })
}

pub(super) fn command_starved_for_slot(cmd: &CommandResult) -> bool {
    if cmd.passed() {
        return false;
    }
    // Plan v2 item 1: only the wait the host measured counts; the output is
    // the repository's to print, so slot lines alone prove nothing.
    if cmd.timed_out {
        // The clock stops while `aaf slot` waits, so a timeout can only fall
        // during a wait once the pause reached its cap. The host looks once
        // more right before the kill: only a slot still awaited then means
        // the command never ran (b168, blind review P2-1). A long wait
        // followed by a command that hung is the command's own timeout.
        return cmd.slot_waiting_at_kill && cmd.slot_wait_ms > 0;
    }
    let Some(last_line) = slot_log::last_command_line(&cmd.log_tail) else {
        return false;
    };
    // R22 (grok): the host's last look before the exit still saw the slot
    // awaited; a command admitted after a wait that then exits 75 is not
    // starvation.
    cmd.exit_code == Some(EXIT_NO_SLOT)
        && cmd.slot_waiting_at_kill
        && slot_log::is_slot_no_slot_line(last_line)
        && cmd.slot_wait_ms >= MIN_MEASURED_SLOT_WAIT_MS
}

/// b178: what a command prints when the disk under it is full. Narrower
/// than `worker::is_transient_machine_error` on purpose: a gate command's
/// output is the repository's, and a red test may well print "too many open
/// files" or "cannot allocate memory" of its own (a leak is a real bug).
const DISK_FULL_MARKERS: [&str; 2] = ["no space left on device", "disk quota exceeded"];

fn command_ran_out_of_disk(cmd: &CommandResult) -> bool {
    if cmd.passed() {
        return false;
    }
    let lower = cmd.log_tail.to_ascii_lowercase();
    DISK_FULL_MARKERS.iter().any(|m| lower.contains(m))
}

/// True when a `BLOCKED` receipt failed only on its commands, with nothing
/// else (head lock, store compliance, a critical finding) blocking it.
pub(super) fn blocked_by_commands_alone(receipt: &Receipt) -> bool {
    receipt.status == GateStatus::Blocked
        && !receipt.reasons.is_empty()
        && matches!(
            receipt.head_lock.status,
            LockStatus::Clear | LockStatus::Approved
        )
        && receipt.store_compliance.status != StoreStatus::Blocked
        && !receipt
            .static_findings
            .iter()
            .any(|f| f.severity == Severity::Critical)
}

/// True when every reason is the gate's own wording for one of `failed`,
/// or a note that never blocks.
pub(super) fn only_failed_command_reasons(receipt: &Receipt, failed: &[&CommandResult]) -> bool {
    receipt.reasons.iter().all(|r| {
        failed.iter().any(|c| {
            r == &command_timed_out_reason(&c.name)
                || c.exit_code
                    .is_some_and(|code| r == &command_failed_exit_reason(&c.name, code))
                || r == &format!("command {} was killed by a signal", c.name)
        }) || r.starts_with("warning:")
            || r.starts_with(THROTTLE_NOTE)
            || r.starts_with("work tree: removed ")
    })
}

/// b178: a `BLOCKED` receipt whose every failed command ran out of disk
/// ("No space left on device"), with nothing else blocking it. The machine's
/// failure, not the change's: an infra block that comes back on its own.
pub(in crate::factory) fn is_disk_full_red(receipt: &Receipt) -> bool {
    if !blocked_by_commands_alone(receipt) {
        return false;
    }
    let failed: Vec<&CommandResult> = receipt.commands.iter().filter(|c| !c.passed()).collect();
    !failed.is_empty()
        && failed.iter().all(|c| command_ran_out_of_disk(c))
        && only_failed_command_reasons(receipt, &failed)
}

/// An `aaf slot` that gave up waiting (exit 75) was seen waiting by the host
/// for at least this long.
const MIN_MEASURED_SLOT_WAIT_MS: u64 = 1_000;

/// True when a `BLOCKED` gate receipt failed solely because a light wrapper
/// command (e.g. `test_scoped` calling `aaf slot -- ...`) could not acquire
/// a heavy slot before its timeout expired. Retrying the gate avoids
/// discarding good code and burning coding tokens on an unrelated stall.
pub(in crate::factory) fn is_transient_slot_starvation(receipt: &Receipt) -> bool {
    if receipt.status != GateStatus::Blocked
        || receipt.reasons.is_empty()
        || !matches!(
            receipt.head_lock.status,
            LockStatus::Clear | LockStatus::Approved
        )
        || receipt.store_compliance.status == StoreStatus::Blocked
        || receipt
            .static_findings
            .iter()
            .any(|f| f.severity == Severity::Critical)
    {
        return false;
    }
    let failed: Vec<&CommandResult> = receipt.commands.iter().filter(|c| !c.passed()).collect();
    if failed.is_empty() {
        let mut saw_proof = false;
        return receipt.reasons.iter().all(|r| {
            if r.starts_with("proof required:") {
                saw_proof = true;
                crate::proof::is_proof_slot_starvation_reason(r)
            } else {
                r.starts_with("commands skipped:")
                    || r.starts_with("warning:")
                    || r.starts_with(THROTTLE_NOTE)
                    || r.starts_with("work tree: removed ")
            }
        }) && saw_proof;
    }
    if !failed.iter().all(|c| command_starved_for_slot(c)) {
        return false;
    }
    !receipt.reasons.iter().any(|r| {
        let is_failed_cmd_reason = failed.iter().any(|c| {
            r == &command_timed_out_reason(&c.name)
                || r == &command_failed_exit_reason(&c.name, EXIT_NO_SLOT)
        });
        !(is_failed_cmd_reason
            || r.starts_with("warning:")
            || r.starts_with(THROTTLE_NOTE)
            || r.starts_with("work tree: removed "))
    })
}

#[cfg(test)]
mod device_backoff_tests {
    #[test]
    fn production_device_backoff_is_1_then_3_minutes() {
        assert_eq!(super::PROOF_DEVICE_BACKOFF_SECS, [60, 180]);
    }
}
