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
        "Your tool budget ({cap} tool calls) is spent and every tool is now denied. Do not call \
         any tool. Give your final answer now from what you have already read, in exactly the \
         output format the task asked for."
    )
}

/// What the host reads from a `stream-json` run, line by line.
#[derive(Debug, Default)]
pub(crate) struct StreamWatch {
    cap: u32,
    tool_steps: HashSet<u64>,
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
    /// run past its tool budget: the caller stops the run then.
    pub(crate) fn feed(&mut self, line: &str) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return false;
        };
        match v["event"].as_str() {
            Some("init") => {
                self.conversation_id = v["conversation_id"].as_str().map(str::to_string);
            }
            Some("result") => {
                if v["result"].is_object() {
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
        {
            let n = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.tokens_in = self.tokens_in.saturating_add(n("input_tokens"));
            self.tokens_out = self.tokens_out.saturating_add(n("output_tokens"));
        }
        if step["step_type"].as_str() != Some("tool") || self.over_budget {
            return false;
        }
        let Some(index) = step["step_index"].as_u64() else {
            return false;
        };
        self.tool_steps.insert(index);
        let spent = u32::try_from(self.tool_steps.len()).unwrap_or(u32::MAX);
        if spent > self.cap {
            self.over_budget = true;
            return true;
        }
        false
    }
}

/// The lines of a stream that are not JSON events: what is left to classify
/// a failure from (the events quote the model's own text).
pub(crate) fn non_event_lines(tail: &str) -> String {
    tail.lines()
        .filter(|l| serde_json::from_str::<Value>(l.trim()).map_or(true, |v| !v.is_object()))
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

    #[test]
    fn only_non_event_lines_are_left_to_classify() {
        let tail = "{\"event\":\"step_update\",\"step_update\":{\"text_delta\":\"rate limit\"}}\nError: quota exceeded\n";
        assert_eq!(non_event_lines(tail), "Error: quota exceeded");
    }
}
