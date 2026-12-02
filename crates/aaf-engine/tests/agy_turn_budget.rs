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
