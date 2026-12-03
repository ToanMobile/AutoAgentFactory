#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Plan v2 item 6: `agy` has no `--max-turns` flag, so a turn cap set on the
//! request never reached Antigravity and one plan challenger read 571k input
//! tokens. The runner states the cap in the prompt itself.

use aaf_domain::ports::{AgentRequest, SandboxPolicy};
use aaf_engine::executors::ExecEnv;
use aaf_engine::executors::agy::AgyRunner;

fn request(max_turns: Option<u32>, read_only: bool) -> AgentRequest {
    AgentRequest {
        run_id: "agy-turn-budget".into(),
        prompt: "Review the plan.".into(),
        cwd: "/tmp".into(),
        account: None,
        timeout_secs: 30,
        max_turns,
        sandbox: SandboxPolicy {
            enabled: true,
            read_only,
            ..SandboxPolicy::default()
        },
        json_schema: None,
    }
}

fn prompt_arg(max_turns: Option<u32>) -> String {
    prompt_arg_in(max_turns, true)
}

fn prompt_arg_in(max_turns: Option<u32>, read_only: bool) -> String {
    let runner = AgyRunner::new("/bin/agy", ExecEnv::default());
    let spec = runner
        .command(&request(max_turns, read_only))
        .expect("command");
    spec.args
        .iter()
        .find_map(|a| a.strip_prefix("-p=").map(str::to_string))
        .expect("prompt arg")
}

#[test]
fn a_turn_cap_on_the_request_reaches_the_agy_prompt() {
    let prompt = prompt_arg(Some(14));
    assert!(prompt.contains("at most 14 tool calls"), "{prompt}");
    assert!(
        prompt.ends_with("Review the plan."),
        "task text stays last: {prompt}"
    );
}

#[test]
fn no_turn_cap_leaves_the_agy_prompt_unchanged() {
    assert_eq!(prompt_arg(None), "Review the plan.");
    assert_eq!(prompt_arg(Some(0)), "Review the plan.");
}

#[test]
fn a_write_run_is_never_told_to_stop_early() {
    assert_eq!(prompt_arg_in(Some(14), false), "Review the plan.");
}

/// R22 (grok P2): the cap is enforced by the host, not only stated. A
/// read-only run streams; past the cap the host stops it and resumes the
/// same conversation with every tool denied, so the answer still comes.
#[cfg(unix)]
#[test]
fn a_read_only_run_past_its_tool_budget_is_stopped_and_wrapped_up() {
    use aaf_domain::ports::AgentRunner;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let calls = tmp.path().join("calls.txt");
    let script = tmp.path().join("agy.sh");
    let step = |i: u32, state: &str| {
        format!(
            r#"{{"event":"step_update","step_update":{{"step_index":{i},"state":"{state}","step_type":"tool","tool_name":"read_file"}}}}"#
        )
    };
    let mut body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in *--conversation*)\n  printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"response\":\"wrapped\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":20}}}}}}'\n  exit 0;;\nesac\n",
        calls.display()
    );
    body.push_str("printf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"c-42\"}'\n");
    body.push_str("printf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"step_index\":1,\"state\":\"DONE\",\"step_type\":\"agent_response\",\"usage\":{\"input_tokens\":100,\"output_tokens\":5}}}'\n");
    for i in 2..7 {
        body.push_str(&format!("printf '%s\\n' '{}'\n", step(i, "ACTIVE")));
        body.push_str(&format!("printf '%s\\n' '{}'\n", step(i, "DONE")));
    }
    body.push_str("sleep 30\n");
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut req = request(Some(2), true);
    req.run_id = "agy-budget-e2e".into();
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let started = std::time::Instant::now();
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "not stopped"
    );
    assert_eq!(out.final_text, "wrapped", "{out:?}");
    assert!(out.succeeded(), "{out:?}");
    assert_eq!(out.tokens_in, 500);
    let calls = std::fs::read_to_string(&calls).unwrap();
    // Each call starts with its `--output-format` (the prompt spans lines).
    let runs: Vec<&str> = calls.split("--output-format ").skip(1).collect();
    assert_eq!(runs.len(), 2, "{calls}");
    assert!(runs[0].starts_with("stream-json"), "{calls}");
    // The wrap-up streams too, so its own tool attempts are watched.
    assert!(runs[1].starts_with("stream-json"), "{calls}");
    assert!(runs[1].contains("--conversation c-42"), "{calls}");
    assert!(runs[1].contains(r#""deny":["read_file(*)""#), "{calls}");
}

/// A run within its budget streams, and its result is read as before.
#[cfg(unix)]
#[test]
fn a_read_only_run_within_its_budget_answers_from_its_stream_result() {
    use aaf_domain::ports::AgentRunner;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("agy.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"c-1\"}'\nprintf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"step_index\":1,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"quota exceeded rate limit\"}}'\nprintf '%s\\n' '{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"done\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut req = request(Some(5), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(out.succeeded(), "{out:?}");
    assert_eq!(out.final_text, "done");
    assert_eq!((out.tokens_in, out.tokens_out), (7, 3));
    assert!(out.limit_hit.is_none() && out.infra.is_none());
}

fn script_in(tmp: &std::path::Path, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = tmp.join("agy.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

const INIT: &str = r#"printf '%s\n' '{"event":"init","conversation_id":"c-9"}'
"#;

fn tool_line(i: u32, state: &str) -> String {
    format!(
        "printf '%s\\n' '{{\"event\":\"step_update\",\"step_update\":{{\"step_index\":{i},\"state\":\"{state}\",\"step_type\":\"tool\"}}}}'\n"
    )
}

/// Blind review of b173 (P2): the wrap-up turn had no watch, so a model that
/// kept trying denied tools ran until the full timeout, re-reading the
/// whole conversation each turn.
#[cfg(unix)]
#[test]
fn a_wrap_up_turn_that_tries_a_tool_is_stopped_too() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let mut body = String::from("case \"$*\" in *--conversation*)\n");
    for i in 9..13 {
        body.push_str(&tool_line(i, "ACTIVE"));
        body.push_str(&tool_line(i, "ERROR"));
    }
    body.push_str("  sleep 30; exit 0;;\nesac\n");
    body.push_str(INIT);
    for i in 1..4 {
        body.push_str(&tool_line(i, "ACTIVE"));
        body.push_str(&tool_line(i, "DONE"));
    }
    body.push_str("sleep 30\n");
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(1), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let started = std::time::Instant::now();
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "wrap-up ran to its timeout: {out:?}"
    );
    assert!(!out.succeeded(), "{out:?}");
}

/// Blind review of b173 (P3): a capped run that ended without a `result`
/// reported 0 tokens although its finished steps had used some, which also
/// made the OAuth rerun think nothing had been spent.
#[cfg(unix)]
#[test]
fn a_capped_run_without_a_result_keeps_the_usage_of_its_finished_steps() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let mut body = String::from(INIT);
    body.push_str(r#"printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":5}}}'
"#);
    body.push_str("sleep 30\n");
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(5), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    req.timeout_secs = 2;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(out.timed_out, "{out:?}");
    assert_eq!((out.tokens_in, out.tokens_out), (100, 5), "{out:?}");
}

/// Live probe of b174 (real `agy`): a tool the wrap-up tries is denied, it
/// streams as a tool step ACTIVE then ERROR, and the model then answers.
/// A zero-tool watch killed that wrap-up on the attempt, turning an answer
/// into a timeout; a denied attempt or two is let through.
#[cfg(unix)]
#[test]
fn a_wrap_up_that_tries_a_denied_tool_once_still_answers() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let mut body = String::from("case \"$*\" in *--conversation*)\n");
    body.push_str(&tool_line(11, "ACTIVE"));
    body.push_str("  sleep 1\n");
    body.push_str(&tool_line(11, "ERROR"));
    body.push_str(r#"  printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"from what I read","usage":{"input_tokens":900,"output_tokens":9}}}'
"#);
    body.push_str("  exit 0;;\nesac\n");
    body.push_str(INIT);
    for i in 1..4 {
        body.push_str(&tool_line(i, "ACTIVE"));
        body.push_str(&tool_line(i, "DONE"));
    }
    body.push_str("sleep 30\n");
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(1), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(out.succeeded(), "{out:?}");
    assert_eq!(out.final_text, "from what I read");
    assert_eq!(out.tokens_in, 900);
}

/// R23 (agy P2): a resumed turn does not replay earlier steps, so when the
/// wrap-up ends without a `result` its finished steps are new usage on top
/// of the stopped run's, not an alternative to it.
#[cfg(unix)]
#[test]
fn a_wrap_up_without_a_result_adds_its_usage_to_the_stopped_run() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let mut body = String::from("case \"$*\" in *--conversation*)\n");
    body.push_str(r#"  printf '%s\n' '{"event":"step_update","step_update":{"step_index":7,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":300,"output_tokens":4}}}'
"#);
    body.push_str("  exit 1;;\nesac\n");
    body.push_str(INIT);
    body.push_str(r#"printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":5}}}'
"#);
    for i in 2..5 {
        body.push_str(&tool_line(i, "ACTIVE"));
        body.push_str(&tool_line(i, "DONE"));
    }
    body.push_str("sleep 30\n");
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(1), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(!out.succeeded(), "{out:?}");
    assert_eq!((out.tokens_in, out.tokens_out), (400, 9), "{out:?}");
}

/// Live probe (b175 follow-up): `invoke_subagent` streams as a `subagent`
/// step, not a `tool` step, and in print mode the run returns right after
/// launching it with a "waiting for the subagent" non-answer. A read-only
/// capped run is stopped at the launch and wrapped up instead.
#[cfg(unix)]
#[test]
fn a_read_only_run_that_launches_a_subagent_is_stopped_and_wrapped_up() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let mut body = String::from("case \"$*\" in *--conversation*)\n");
    body.push_str(r#"  printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"answered myself","usage":{"input_tokens":50,"output_tokens":2}}}'
"#);
    body.push_str("  exit 0;;\nesac\n");
    body.push_str(INIT);
    body.push_str(r#"printf '%s\n' '{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent"}}'
"#);
    body.push_str("sleep 1\n");
    body.push_str(r#"printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"Launched a subagent. Waiting for it.","usage":{"input_tokens":40,"output_tokens":1}}}'
"#);
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(10), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(out.succeeded(), "{out:?}");
    assert_eq!(out.final_text, "answered myself", "{out:?}");
}

/// R24 (agy, grok P2): the launch and the "waiting" result arrive in one
/// write, so both reach the watch in the same PTY read, before any stop.
/// The wrap-up's answer is still the outcome.
#[cfg(unix)]
#[test]
fn a_subagent_launch_and_its_non_answer_in_one_read_still_wrap_up() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let mut body = String::from("case \"$*\" in *--conversation*)\n");
    body.push_str(r#"  printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"answered myself","usage":{"input_tokens":50,"output_tokens":2}}}'
"#);
    body.push_str("  exit 0;;\nesac\n");
    body.push_str(r#"printf '%s\n%s\n%s\n' '{"event":"init","conversation_id":"c-9"}' '{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent"}}' '{"event":"result","result":{"status":"SUCCESS","response":"Launched a subagent. Waiting for it.","usage":{"input_tokens":40,"output_tokens":1}}}'
"#);
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(10), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(out.succeeded(), "{out:?}");
    assert_eq!(out.final_text, "answered myself", "{out:?}");
}

/// R24 (grok): a stopped run that never named its conversation cannot be
/// wrapped up; its non-answer must not pass as a success.
#[cfg(unix)]
#[test]
fn a_stopped_run_without_a_conversation_fails() {
    use aaf_domain::ports::AgentRunner;
    let tmp = tempfile::tempdir().unwrap();
    let body = String::from(
        r#"printf '%s\n%s\n' '{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent"}}' '{"event":"result","result":{"status":"SUCCESS","response":"Waiting for the subagent.","usage":{"input_tokens":40,"output_tokens":1}}}'
"#,
    );
    let script = script_in(tmp.path(), &body);
    let mut req = request(Some(10), true);
    req.cwd = tmp.path().to_string_lossy().into_owned();
    req.sandbox.enabled = false;
    let out = AgyRunner::new(script.to_string_lossy(), ExecEnv::default())
        .run(&req)
        .unwrap();
    assert!(!out.succeeded(), "{out:?}");
}

#[test]
fn the_read_only_prompt_says_subagents_never_report_back() {
    let prompt = prompt_arg(Some(14));
    assert!(prompt.contains("subagent"), "{prompt}");
}
