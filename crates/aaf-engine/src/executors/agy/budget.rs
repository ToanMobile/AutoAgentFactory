//! Host-enforced tool budget for read-only `agy` runs (R22, grok P2).
//!
//! `agy` has no `--max-turns`. A read-only run with a turn cap streams
//! (`--output-format stream-json`); the host counts its tool steps and, past
//! the cap, kills the run and resumes the same conversation with every tool
//! denied, so the model still answers from what it has read (verified live:
//! a run killed at its third tool call answered from the first two).

use std::collections::HashSet;

use serde_json::Value;

/// `--settings` for the wrap-up turn: no tool at all.
pub(crate) const AGY_NO_TOOLS_SETTINGS: &str = r#"{"permissions":{"deny":["read_file(*)","command(*)","write_file(*)","mcp(*)","read_url(*)"]}}"#;

/// The wrap-up turn's prompt; the output format is the original request's.
pub(crate) fn wrap_up_prompt(cap: u32) -> String {
    format!(
        "Your tool budget ({cap} tool calls) is spent and every tool is now denied; subagents \
         cannot report back in this run. Do not call any tool or subagent. Give your final \
         answer now from what you have already read, in exactly the output format the task \
         asked for."
    )
}

/// Tool attempts the wrap-up turn may make before it is stopped. Every tool
/// is denied there; a denied attempt streams as a tool step (ACTIVE, then
/// ERROR) and the model then answers (verified live), so one or two are let
/// through and only a model that keeps trying is stopped.
pub(crate) const WRAP_UP_DENIED_TOOLS: u32 = 2;

/// The least time a wrap-up turn gets, even when the stopped run used up
/// (nearly) all of the request's time.
pub(crate) const WRAP_UP_FLOOR_SECS: u64 = 60;

/// The wrap-up turn's timeout: what is left of the request's, so the run
/// never takes about twice its timeout, but at least the floor (never more
/// than the whole timeout) so the model can still answer.
pub(crate) fn wrap_up_secs(total: u64, elapsed: u64) -> u64 {
    total
        .saturating_sub(elapsed)
        .max(WRAP_UP_FLOOR_SECS.min(total))
}

/// What the host reads from a `stream-json` run, line by line.
#[derive(Debug, Default)]
pub(crate) struct StreamWatch {
    cap: u32,
    tool_steps: HashSet<u64>,
    /// Tool steps that ended (`DONE` or `ERROR`).
    finished_tools: HashSet<u64>,
    /// Steps whose `DONE` usage is already counted.
    counted_steps: HashSet<u64>,
    pub conversation_id: Option<String>,
    /// The `result` object of the final line, as JSON text.
    pub result: Option<String>,
    pub over_budget: bool,
    /// Usage of the finished steps (input excludes cache reads, as `agy`
    /// reports it), for a run that never reached its result.
    pub tokens_in: u64,
    pub tokens_out: u64,
}

impl StreamWatch {
    pub(crate) fn new(cap: u32) -> Self {
        Self {
            cap,
            ..Self::default()
        }
    }

    /// Feeds one output line. True only on the line that first takes the
    /// run past its tool budget: the caller stops the run then. The run is
    /// past its budget once it starts more tool steps than the cap and the
    /// first `cap` of them have ended, so parallel calls inside the budget
    /// return their results before the stop.
    pub(crate) fn feed(&mut self, line: &str) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return false;
        };
        match v["event"].as_str() {
            Some("init") => {
                self.conversation_id = v["conversation_id"].as_str().map(str::to_string);
            }
            Some("result") => {
                // R24 (agy, grok P2): after the stop, a result is the
                // non-answer the run wrote before it died (in print mode the
                // "waiting for the subagent" line often shares the stop's
                // read), never an answer to keep.
                if v["result"].is_object() && !self.over_budget {
                    self.result = Some(v["result"].to_string());
                }
            }
            Some("step_update") => return self.step(&v["step_update"]),
            _ => {}
        }
        false
    }

    fn step(&mut self, step: &Value) -> bool {
        if step["state"].as_str() == Some("DONE")
            && let Some(usage) = step["usage"].as_object()
            && step["step_index"]
                .as_u64()
                .is_none_or(|i| self.counted_steps.insert(i))
        {
            let n = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.tokens_in = self.tokens_in.saturating_add(n("input_tokens"));
            self.tokens_out = self.tokens_out.saturating_add(n("output_tokens"));
        }
        if self.over_budget {
            return false;
        }
        // A subagent's own steps never reach this stream, and in print mode
        // the run returns right after launching it with a "waiting for the
        // subagent" non-answer (verified live): stop at the launch.
        if step["step_type"].as_str() == Some("subagent") {
            self.over_budget = true;
            return true;
        }
        if step["step_type"].as_str() != Some("tool") {
            return false;
        }
        let Some(index) = step["step_index"].as_u64() else {
            return false;
        };
        self.tool_steps.insert(index);
        if matches!(step["state"].as_str(), Some("DONE" | "ERROR")) {
            self.finished_tools.insert(index);
        }
        let cap = usize::try_from(self.cap).unwrap_or(usize::MAX);
        if self.tool_steps.len() <= cap {
            return false;
        }
        let mut started: Vec<u64> = self.tool_steps.iter().copied().collect();
        started.sort_unstable();
        if started
            .iter()
            .take(cap)
            .all(|i| self.finished_tools.contains(i))
        {
            self.over_budget = true;
            return true;
        }
        false
    }
}

/// The lines of a stream that are not JSON events: what is left to classify
/// a failure from (the events quote the model's own text). A JSON line
/// without an `event` key, such as an error body, is kept.
pub(crate) fn non_event_lines(tail: &str) -> String {
    tail.lines()
        .filter(|l| {
            serde_json::from_str::<Value>(l.trim()).map_or(true, |v| v.get("event").is_none())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn tool(i: u64, state: &str) -> String {
        format!(
            r#"{{"event":"step_update","step_update":{{"step_index":{i},"state":"{state}","step_type":"tool","tool_name":"read_file"}}}}"#
        )
    }

    #[test]
    fn the_watch_stops_the_run_on_the_first_tool_step_past_the_cap() {
        let mut w = StreamWatch::new(2);
        assert!(!w.feed(r#"{"event":"init","conversation_id":"c-1"}"#));
        assert!(!w.feed(&tool(2, "ACTIVE")));
        assert!(!w.feed(&tool(2, "DONE")));
        assert!(!w.feed(&tool(3, "ACTIVE")));
        assert!(!w.feed(&tool(3, "ERROR")));
        assert!(w.feed(&tool(5, "ACTIVE")));
        assert!(!w.feed(&tool(6, "ACTIVE")), "stopped once");
        assert!(w.over_budget);
        assert_eq!(w.conversation_id.as_deref(), Some("c-1"));
    }

    #[test]
    fn the_watch_keeps_the_result_and_the_finished_steps_usage() {
        let mut w = StreamWatch::new(5);
        w.feed(r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":7,"cache_read_tokens":900}}}"#);
        w.feed(r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","usage":{"input_tokens":100,"output_tokens":7}}}"#);
        assert_eq!((w.tokens_in, w.tokens_out), (100, 7));
        let result: Value = serde_json::from_str(w.result.as_deref().unwrap()).unwrap();
        assert_eq!(result["response"], "ok");
        assert!(!w.over_budget);
    }

    /// Blind review of b173: parallel tool calls past the cap were stopped
    /// before the calls inside the budget had returned anything.
    #[test]
    fn the_watch_waits_for_the_calls_inside_the_budget_to_finish() {
        let mut w = StreamWatch::new(2);
        assert!(!w.feed(&tool(1, "ACTIVE")));
        assert!(!w.feed(&tool(2, "ACTIVE")));
        assert!(!w.feed(&tool(3, "ACTIVE")), "1 and 2 still running");
        assert!(!w.feed(&tool(1, "DONE")));
        assert!(w.feed(&tool(2, "DONE")), "budget spent and read");
        assert!(w.over_budget);
    }

    #[test]
    fn a_subagent_launch_stops_the_run_at_once() {
        let mut w = StreamWatch::new(10);
        assert!(w.feed(
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent"}}"#
        ));
        assert!(w.over_budget);
    }

    /// R24 (agy, grok P2): print mode writes the "waiting for the subagent"
    /// result right after the launch, often in the same PTY read, so the
    /// watch sees it after it asked to stop. That result is not an answer.
    #[test]
    fn a_result_after_the_stop_is_not_kept() {
        let mut w = StreamWatch::new(10);
        assert!(w.feed(
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent"}}"#
        ));
        w.feed(r#"{"event":"result","result":{"status":"SUCCESS","response":"Waiting for the subagent.","usage":{"input_tokens":40,"output_tokens":1}}}"#);
        assert!(w.result.is_none(), "{:?}", w.result);
    }

    /// R24 (agy): a step that streams DONE twice is one step's usage.
    #[test]
    fn a_step_reported_done_twice_counts_its_usage_once() {
        let mut w = StreamWatch::new(10);
        let done = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":7}}}"#;
        w.feed(done);
        w.feed(done);
        assert_eq!((w.tokens_in, w.tokens_out), (100, 7));
    }

    #[test]
    fn a_zero_budget_stops_on_the_first_tool_step() {
        let mut w = StreamWatch::new(0);
        assert!(w.feed(&tool(4, "ACTIVE")));
    }

    /// The wrap-up gets what is left of the run's time, not a fresh timeout.
    #[test]
    fn the_wrap_up_gets_the_time_left_with_a_floor() {
        assert_eq!(wrap_up_secs(1800, 600), 1200);
        assert_eq!(wrap_up_secs(1800, 1790), WRAP_UP_FLOOR_SECS);
        assert_eq!(wrap_up_secs(1800, 4000), WRAP_UP_FLOOR_SECS);
        assert_eq!(
            wrap_up_secs(30, 29),
            30,
            "never more than the whole timeout"
        );
    }

    /// A JSON error that is not a stream event is kept to classify from.
    #[test]
    fn a_json_error_that_is_not_an_event_is_kept() {
        let tail = "{\"error\":{\"code\":429,\"message\":\"quota\"}}\n";
        assert_eq!(
            non_event_lines(tail),
            "{\"error\":{\"code\":429,\"message\":\"quota\"}}"
        );
    }

    #[test]
    fn only_non_event_lines_are_left_to_classify() {
        let tail = "{\"event\":\"step_update\",\"step_update\":{\"text_delta\":\"rate limit\"}}\nError: quota exceeded\n";
        assert_eq!(non_event_lines(tail), "Error: quota exceeded");
    }
}
