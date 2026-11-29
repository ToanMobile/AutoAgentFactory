//! Per-run stall threshold resolution: widens idle thresholds ONLY when an
//! active open `tool_use` call is genuinely waiting on or executing inside
//! `aaf slot` (or when the executor is non-streaming like `antigravity` / `grok`).

use super::probes::{
    STALL_HIGH_SECS, STALL_NON_STREAM_HIGH_SECS, STALL_NON_STREAM_WARN_SECS, STALL_WARN_SECS,
    StreamTailInfo,
};

const SLOT_ACQUIRE_DEFAULT_SECS: u64 = 570;
const SLOT_ACQUIRE_MAX_SECS: u64 = 1800;
const SLOT_EXEC_DEFAULT_SECS: u64 = 1500;
const SLOT_EXEC_MAX_SECS: u64 = 3600;
const SLOT_STALL_GRACE_SECS: u64 = 120;
const SLOT_WAIT_HIGH_SECS: u64 = 1200;
const SLOT_EXEC_HIGH_EXTRA_SECS: u64 = 480;

fn parse_flag_secs(cmd: &str, flag: &str) -> Option<u64> {
    let mut iter = cmd.split_whitespace();
    while let Some(tok) = iter.next() {
        if tok == flag {
            let val = iter.next()?.parse::<u64>().ok()?;
            return (val > 0).then_some(val);
        }
        if let Some(rest) = tok.strip_prefix(&format!("{flag}=")) {
            let val = rest.parse::<u64>().ok()?;
            return (val > 0).then_some(val);
        }
    }
    None
}

fn is_shell_tool(tool: Option<&str>) -> bool {
    tool.is_some_and(|t| {
        t.eq_ignore_ascii_case("bash")
            || t.eq_ignore_ascii_case("run_command")
            || t.eq_ignore_ascii_case("shell")
            || t.eq_ignore_ascii_case("terminal")
    })
}

fn target_invokes_aaf_slot(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.contains("aaf slot ") || lower.ends_with("aaf slot")
}

/// Computes `(warn_secs, high_secs)` for stream-mtime and missing-stream stall detection.
pub(super) fn stall_thresholds(executor: &str, tail: Option<&StreamTailInfo>) -> (u64, u64) {
    let is_non_stream = |s: &str| {
        matches!(
            aaf_domain::pipeline::normalize_executor_id(s).as_str(),
            "antigravity" | "grok"
        )
    };
    let non_streaming = is_non_stream(executor)
        || tail
            .and_then(|t| t.last_tool.as_deref())
            .is_some_and(is_non_stream);

    if let Some(info) = tail
        && let Some(target) = info.open_tool_target.as_deref()
    {
        let is_shell_slot =
            is_shell_tool(info.open_tool_name.as_deref()) && target_invokes_aaf_slot(target);
        if is_shell_slot {
            if let Some(exec) = parse_flag_secs(target, "--exec-timeout") {
                let bounded = exec.clamp(300, SLOT_EXEC_MAX_SECS);
                let warn = bounded.saturating_add(SLOT_STALL_GRACE_SECS);
                let high = warn.saturating_add(SLOT_EXEC_HIGH_EXTRA_SECS);
                return (warn, high);
            }
            let acquire = parse_flag_secs(target, "--timeout")
                .unwrap_or(SLOT_ACQUIRE_DEFAULT_SECS)
                .clamp(60, SLOT_ACQUIRE_MAX_SECS);
            if target.contains(" -- ") {
                let warn = acquire
                    .max(SLOT_EXEC_DEFAULT_SECS)
                    .saturating_add(SLOT_STALL_GRACE_SECS);
                let high = warn.saturating_add(SLOT_EXEC_HIGH_EXTRA_SECS);
                return (warn, high);
            }
            let warn = acquire.saturating_add(SLOT_STALL_GRACE_SECS);
            let high = warn.max(SLOT_WAIT_HIGH_SECS);
            return (warn, high);
        }
        if info.waiting_on_slot {
            let acquire = parse_flag_secs(target, "--timeout")
                .unwrap_or(SLOT_ACQUIRE_DEFAULT_SECS)
                .clamp(60, SLOT_ACQUIRE_MAX_SECS);
            let warn = acquire.saturating_add(SLOT_STALL_GRACE_SECS);
            let high = warn.max(SLOT_WAIT_HIGH_SECS);
            return (warn, high);
        }
    }

    if non_streaming {
        (STALL_NON_STREAM_WARN_SECS, STALL_NON_STREAM_HIGH_SECS)
    } else {
        (STALL_WARN_SECS, STALL_HIGH_SECS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_tail(tool: &str, target: &str, waiting: bool) -> StreamTailInfo {
        StreamTailInfo {
            last_type: Some("usage".into()),
            last_tool: None,
            last_target: Some("tokens_in=100 tokens_out=10".into()),
            open_tool_name: Some(tool.into()),
            open_tool_target: Some(target.into()),
            waiting_on_slot: waiting,
            repeat_count: 0,
            repeated_sig: None,
        }
    }

    fn closed_tail(last_type: &str) -> StreamTailInfo {
        StreamTailInfo {
            last_type: Some(last_type.into()),
            last_tool: None,
            last_target: None,
            open_tool_name: None,
            open_tool_target: None,
            waiting_on_slot: false,
            repeat_count: 0,
            repeated_sig: None,
        }
    }

    #[test]
    fn open_aaf_slot_tool_call_uses_parsed_bounded_timeouts_and_closed_call_stays_strict() {
        let cmd = "chmod +x /tmp/s.sh; aaf slot --timeout 570 --exec-timeout 1800 -- /tmp/s.sh";
        // Explicit --exec-timeout inside Bash aaf slot (even when last line is `usage`): 1920s/2400s.
        assert_eq!(
            stall_thresholds("claude", Some(&open_tail("Bash", cmd, true))),
            (1920, 2400)
        );
        // Default `aaf slot -- ./gradlew test` (Shell or Bash) covers 25m Gradle builds: 1620s/2100s.
        assert_eq!(
            stall_thresholds(
                "claude",
                Some(&open_tail("Shell", "aaf slot -- ./gradlew test", true))
            ),
            (1620, 2100)
        );
        // Huge --exec-timeout is clamped to 3600s so detector cannot be muted.
        assert_eq!(
            stall_thresholds(
                "claude",
                Some(&open_tail(
                    "Bash",
                    "aaf slot --exec-timeout 99999 -- cmd",
                    true
                ))
            ),
            (3720, 4200)
        );
        // Closed call (result/finish) uses strict default thresholds.
        assert_eq!(
            stall_thresholds("claude", Some(&closed_tail("result"))),
            (STALL_WARN_SECS, STALL_HIGH_SECS)
        );
        // Non-slot Bash keeps strict default thresholds.
        assert_eq!(
            stall_thresholds("claude", Some(&open_tail("Bash", "./gradlew test", false))),
            (STALL_WARN_SECS, STALL_HIGH_SECS)
        );
    }
}
