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
    let step = |i: u32| {
        format!(
            r#"{{"event":"step_update","step_update":{{"step_index":{i},"state":"ACTIVE","step_type":"tool","tool_name":"read_file"}}}}"#
        )
    };
    let mut body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in *--conversation*)\n  printf '%s\\n' '{{\"status\":\"SUCCESS\",\"response\":\"wrapped\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":20}}}}'\n  exit 0;;\nesac\n",
        calls.display()
    );
    body.push_str("printf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"c-42\"}'\n");
    body.push_str("printf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"step_index\":1,\"state\":\"DONE\",\"step_type\":\"agent_response\",\"usage\":{\"input_tokens\":100,\"output_tokens\":5}}}'\n");
    for i in 2..7 {
        body.push_str(&format!("printf '%s\\n' '{}'\n", step(i)));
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
    assert!(runs[1].starts_with("json"), "{calls}");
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
