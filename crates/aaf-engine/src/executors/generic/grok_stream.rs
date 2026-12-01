//! Line-by-line accumulator for `grok --output-format streaming-json`.
//!
//! Parsing each JSONL event in the PTY `on_line` callback avoids buffering
//! verbose `"thought"` / `"tool_call_update"` frames into the bounded tail,
//! strips earlier-turn tool preamble from `final_text`, preserves error/stderr
//! lines for failure classification, and extracts real billed token counts
//! (`input_tokens + cache_creation_input_tokens`, `output_tokens`).

use serde_json::Value;

use super::extract_target_hint;
use crate::executors::pty::GENERIC_TAIL_BYTES;
use crate::executors::stream_log::StreamLog;

const MAX_ERROR_TAIL_BYTES: usize = 16 * 1024;

#[derive(Debug, Default)]
pub(crate) struct GrokStreamAccum {
    current_turn_text: String,
    last_non_empty_text: String,
    saw_structured_event: bool,
    end_tokens: Option<(u64, u64)>,
    sum_tokens: (u64, u64),
    error_lines: Vec<String>,
    error_bytes: usize,
}

impl GrokStreamAccum {
    pub(crate) fn feed(&mut self, line: &str, log: &mut StreamLog) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            self.push_error_line(trimmed);
            return;
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            if let Some(summary) = extract_structured_error_summary(&obj) {
                self.push_error_line(&summary);
            }
            return;
        };
        match kind {
            "text" => {
                self.saw_structured_event = true;
                if let Some(chunk) = obj
                    .get("data")
                    .or_else(|| obj.get("text"))
                    .and_then(Value::as_str)
                {
                    append_bounded(&mut self.current_turn_text, chunk, GENERIC_TAIL_BYTES);
                }
            }
            "tool_call" => {
                self.saw_structured_event = true;
                if !self.current_turn_text.trim().is_empty() {
                    self.last_non_empty_text = std::mem::take(&mut self.current_turn_text);
                } else {
                    self.current_turn_text.clear();
                }
                let name = obj
                    .get("toolName")
                    .or_else(|| obj.get("title"))
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let target = obj
                    .get("rawInput")
                    .or_else(|| obj.get("input"))
                    .and_then(extract_target_hint);
                log.write_event("tool_use", Some(name), target.as_deref());
            }
            "usage" => {
                self.saw_structured_event = true;
                if let Some(u) = obj.get("usage") {
                    let (t_in, t_out) = grok_usage_tokens(u);
                    self.sum_tokens.0 = self.sum_tokens.0.saturating_add(t_in);
                    self.sum_tokens.1 = self.sum_tokens.1.saturating_add(t_out);
                }
            }
            "end" => {
                self.saw_structured_event = true;
                if let Some(u) = obj.get("usage") {
                    self.end_tokens = Some(grok_usage_tokens(u));
                }
                if let Some(msg) = extract_error_message(&obj) {
                    self.push_error_line(msg);
                    log.write_event("error", None, Some(msg));
                }
            }
            "error" => {
                self.saw_structured_event = true;
                let msg = extract_error_message(&obj).unwrap_or(trimmed);
                self.push_error_line(msg);
                log.write_event("error", None, Some(msg));
            }
            "max_turns_reached" => {
                self.saw_structured_event = true;
                self.push_error_line("Error: max turns reached");
            }
            "thought" | "available_commands" | "tool_call_update" => {
                self.saw_structured_event = true;
            }
            _ => {
                self.saw_structured_event = true;
                if let Some(summary) = extract_structured_error_summary(&obj) {
                    self.push_error_line(&summary);
                }
            }
        }
    }

    pub(crate) fn tokens(&self) -> (u64, u64) {
        self.end_tokens.unwrap_or(self.sum_tokens)
    }

    pub(crate) fn final_text(&self, fallback_tail: &str) -> String {
        if !self.current_turn_text.trim().is_empty() {
            return self.current_turn_text.clone();
        }
        if !self.last_non_empty_text.trim().is_empty() {
            return self.last_non_empty_text.clone();
        }
        if self.saw_structured_event {
            return self.error_lines.join("\n");
        }
        fallback_tail.to_string()
    }

    pub(crate) fn failure_context(&self, fallback_tail: &str) -> String {
        if !self.saw_structured_event {
            return fallback_tail.to_string();
        }
        if !self.error_lines.is_empty() {
            return self.error_lines.join("\n");
        }
        // Never leak assistant prose (`current_turn_text`/`last_non_empty_text`)
        // or raw JSONL `thought`/`tool_call_update` frames into failure classifiers
        // or `log_tail`, preventing false `Auth`/`LimitHit` triggers on `max_turns`.
        "grok streaming-json exited without structured error".to_string()
    }

    fn push_error_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let clipped = if trimmed.len() > MAX_ERROR_TAIL_BYTES {
            let mut end = MAX_ERROR_TAIL_BYTES;
            while end > 0 && !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            &trimmed[..end]
        } else {
            trimmed
        };
        if self.error_lines.last().map(String::as_str) == Some(clipped) {
            return;
        }
        let added = clipped.len() + 1;
        while self.error_bytes.saturating_add(added) > MAX_ERROR_TAIL_BYTES
            && !self.error_lines.is_empty()
        {
            let dropped = self.error_lines.remove(0);
            self.error_bytes = self.error_bytes.saturating_sub(dropped.len() + 1);
        }
        self.error_bytes = self.error_bytes.saturating_add(added);
        self.error_lines.push(clipped.to_string());
    }
}

pub(crate) fn is_grok_streaming_args(program: &str, args: &[String]) -> bool {
    program == "grok"
        && (args
            .windows(2)
            .any(|w| w[0] == "--output-format" && w[1] == "streaming-json")
            || args.iter().any(|a| a == "--output-format=streaming-json"))
}

fn grok_usage_tokens(usage: &Value) -> (u64, u64) {
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    (
        field("input_tokens").saturating_add(field("cache_creation_input_tokens")),
        field("output_tokens"),
    )
}

/// Extracts billed `(tokens_in, tokens_out)` from `grok --output-format streaming-json`
/// stdout bytes (preferring the final `"type":"end"` usage over summed `"type":"usage"`
/// chunks, matching [`GrokStreamAccum::tokens`]).
pub(crate) fn extract_grok_stream_tokens(stdout: &[u8]) -> (u64, u64) {
    let text = String::from_utf8_lossy(stdout);
    let mut end_tokens: Option<(u64, u64)> = None;
    let mut sum_tokens: (u64, u64) = (0, 0);
    for line in text.lines() {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("usage") => {
                if let Some(u) = obj.get("usage") {
                    let (t_in, t_out) = grok_usage_tokens(u);
                    sum_tokens.0 = sum_tokens.0.saturating_add(t_in);
                    sum_tokens.1 = sum_tokens.1.saturating_add(t_out);
                }
            }
            Some("end") => {
                if let Some(u) = obj.get("usage") {
                    end_tokens = Some(grok_usage_tokens(u));
                }
            }
            _ => {}
        }
    }
    end_tokens.unwrap_or(sum_tokens)
}

/// Extracts a concise error summary from an untyped or unknown-type JSON object
/// ONLY when it carries a non-null/non-empty `error` value or a failing numeric
/// HTTP `status`/`status_code` (`>= 400`). Benign frames such as
/// `{"status":"completed"}` or `{"error":null,"content":"401 unauthorized"}`
/// are ignored so arbitrary payloads never enter the failure classifier.
fn extract_structured_error_summary(obj: &serde_json::Map<String, Value>) -> Option<String> {
    let failing_code = obj
        .get("status_code")
        .or_else(|| obj.get("status"))
        .and_then(Value::as_u64)
        .filter(|&code| code >= 400)
        .or_else(|| {
            obj.get("error")
                .and_then(Value::as_object)
                .and_then(|e| e.get("code").or_else(|| e.get("status")))
                .and_then(Value::as_u64)
                .filter(|&code| code >= 400)
        });
    let err_msg = match obj.get("error") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        Some(Value::Object(e)) => e
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        _ => None,
    }
    .or_else(|| {
        failing_code.and_then(|_| {
            obj.get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
    });
    match (failing_code, err_msg) {
        (Some(code), Some(msg)) => Some(format!("HTTP {code}: {msg}")),
        (Some(code), None) => Some(format!("HTTP {code}")),
        (None, Some(msg)) => Some(msg.to_string()),
        (None, None) => None,
    }
}

fn extract_error_message(obj: &serde_json::Map<String, Value>) -> Option<&str> {
    obj.get("message")
        .and_then(Value::as_str)
        .or_else(|| obj.get("data").and_then(Value::as_str))
        .or_else(|| {
            obj.get("error").and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("message").and_then(Value::as_str))
            })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn append_bounded(buf: &mut String, chunk: &str, max_bytes: usize) {
    if chunk.is_empty() || max_bytes == 0 {
        return;
    }
    buf.push_str(chunk);
    if buf.len() > max_bytes {
        let mut cut = buf.len() - max_bytes;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}
