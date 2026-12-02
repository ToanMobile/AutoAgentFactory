//! The `aaf slot:` lines a gate command or proof flow log ends with, read by
//! every classifier that retries slot starvation instead of re-coding a task
//! (`aaf-engine` gate settle and the proof reasons here), so the renderer in
//! `aaf-cli` and its readers cannot drift apart again.

/// Prefix of every line a nested `aaf slot` prints to stderr.
pub const SLOT_LINE_PREFIX: &str = "aaf slot: ";

/// Middle of a Layer-1 correctness-lock wait line, e.g.
/// `aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 40s`.
pub const CORRECTNESS_LOCK_WAIT_MARKER: &str = " lock another build holds, ";

/// True for an `aaf slot:` line printed while a command waits to start
/// (heavy slot, memory, CPU, or a Layer-1 correctness lock).
pub fn is_slot_wait_line(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix(SLOT_LINE_PREFIX) else {
        return false;
    };
    rest.contains(": waiting for a heavy slot (")
        || (rest.contains(": waiting for the ") && rest.contains(CORRECTNESS_LOCK_WAIT_MARKER))
        || rest.contains(": waiting for memory pressure to ease (")
        || rest.contains(": waiting for CPU load ")
        || rest.contains(": waiting for CPU busy ")
}

/// True for the line `aaf slot --timeout` prints when it gave up waiting and
/// never started the command.
pub fn is_slot_no_slot_line(line: &str) -> bool {
    line.trim()
        .strip_prefix(SLOT_LINE_PREFIX)
        .is_some_and(|rest| rest.contains(": no heavy slot within "))
}

/// The seconds in `…, <N>s` or `… after <N>s` at the end of a slot line.
fn trailing_secs(rest: &str) -> Option<u64> {
    let head = rest
        .split(" (runs anyway")
        .next()
        .unwrap_or(rest)
        .trim_end();
    let digits = head.strip_suffix('s')?;
    let start = digits
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |i| i + 1);
    digits[start..].parse().ok()
}

/// Seconds a command spent waiting for `aaf slot` admission, from its log:
/// every `admitted to heavy slot <n> after <N>s` line, plus the last wait
/// line when the log ends still waiting. Only what is in `log` counts, so a
/// truncated tail can under-count but never over-count.
pub fn slot_wait_secs(log: &str) -> u64 {
    let mut total = 0u64;
    let mut trailing_wait = 0u64;
    for line in log.lines() {
        let Some(rest) = line.trim().strip_prefix(SLOT_LINE_PREFIX) else {
            continue;
        };
        if rest.contains(": admitted to heavy slot ") {
            total = total.saturating_add(trailing_secs(rest).unwrap_or(0));
            trailing_wait = 0;
        } else if is_slot_wait_line(line) {
            trailing_wait = trailing_secs(rest).unwrap_or(trailing_wait);
        }
    }
    total.saturating_add(trailing_wait)
}

/// The note the process-group killer appends when a group outlived SIGKILL.
fn is_unkilled_group_note(line: &str) -> bool {
    line.trim()
        .strip_prefix("[aaf] process group ")
        .is_some_and(|rest| rest.contains(" still had members after "))
}

/// The last line the command itself wrote: blank lines and the killer's
/// trailing "process group still had members" notes are skipped, since they
/// follow whatever the command was doing when it was killed.
pub fn last_command_line(log: &str) -> Option<&str> {
    log.lines()
        .rev()
        .find(|l| !l.trim().is_empty() && !is_unkilled_group_note(l))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_waits_are_summed_from_admissions_and_a_trailing_wait() {
        let log = "aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 600s\n\
                   aaf slot: ./gradlew: admitted to heavy slot 0 after 1100s\n\
                   > Task :app:testDebugUnitTest\n\
                   aaf slot: ./gradlew: waiting for CPU load 400% to drop to 300%, 50s (runs anyway after 120s)\n";
        assert_eq!(slot_wait_secs(log), 1150);
        assert_eq!(slot_wait_secs("> Task :app:compile\nBUILD FAILED\n"), 0);
    }

    #[test]
    fn layer1_and_layer2_waits_are_wait_lines() {
        assert!(is_slot_wait_line(
            "aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 1797s"
        ));
        assert!(is_slot_wait_line(
            "aaf slot: ./gradlew: waiting for a heavy slot (every heavy slot is taken), 10s"
        ));
        assert!(!is_slot_wait_line(
            "app: waiting for the Gradle pool lock another build holds, 3s"
        ));
        assert!(!is_slot_wait_line(
            "aaf slot: ./gradlew: admitted to heavy slot 0 after 12s"
        ));
    }

    #[test]
    fn the_last_command_line_skips_the_killers_trailing_note() {
        let log = "aaf slot: g: waiting for the Gradle pool lock another build holds, 1790s\n\
                   \n[aaf] process group 42 still had members after 5s of SIGKILL; \
                   they may still be running\n";
        assert_eq!(
            last_command_line(log),
            Some("aaf slot: g: waiting for the Gradle pool lock another build holds, 1790s")
        );
        let idle = "aaf slot: g: waiting for a heavy slot (x), 10s\n\
                    [aaf] command produced no output for 600s (idle_timeout_secs) and was terminated";
        assert!(!is_slot_wait_line(last_command_line(idle).unwrap()));
    }
}
