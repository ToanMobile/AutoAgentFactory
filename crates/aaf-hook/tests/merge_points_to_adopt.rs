#![allow(clippy::unwrap_used, clippy::expect_used)]
//! A chat agent that wants a PR merged is pointed at the factory's own merge
//! path, `aaf board adopt <PR>` (two independent reviewers, the lane's own
//! signature, a re-gated merge), never at a human-only command.
//!
//! Live on OfficeReader 2026-12-02 (PR #600): `gh pr merge` was refused with
//! "use `aaf merge …`", `aaf merge` was refused as a human action, and the
//! agent asked the owner to sign head-locked test files by hand
//! (`aaf approve`) although the adopt lane signs them itself.

use aaf_hook::{Decision, HookEnv, decide};
use serde_json::json;

fn env(in_factory_run: bool) -> HookEnv<'static> {
    HookEnv {
        repo_root: &|_| None,
        git_config: &|_| None,
        data_dir: None,
        config_dir: None,
        home: None,
        cwd: None,
        in_factory_run,
        trusted_aaf_bins: Vec::new(),
    }
}

fn fix_for(command: &str, in_factory_run: bool) -> String {
    let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}});
    match decide(payload.to_string().as_bytes(), &env(in_factory_run)) {
        Decision::Deny(d) => d.fix,
        Decision::Allow => panic!("expected `{command}` to be refused"),
    }
}

#[test]
fn a_chat_agent_merging_a_pr_is_sent_to_aaf_board_adopt() {
    for command in [
        "gh pr merge 600 --squash",
        "gh api -X PUT repos/o/r/pulls/600/merge",
        "aaf merge 600 --expect-head 32e07a75fd89d5378bc96f87b70536628740aba6",
        "aaf approve --reviewer someone",
    ] {
        let fix = fix_for(command, false);
        assert!(
            fix.contains("aaf board adopt <PR>"),
            "`{command}` must point at the adopt lane, got: {fix}"
        );
    }
}

#[test]
fn a_factory_worker_is_not_sent_to_adopt() {
    // Inside a factory run `aaf board adopt` is refused too; a worker skips
    // the merge and names the step instead.
    let fix = fix_for(
        "aaf merge 600 --expect-head 32e07a75fd89d5378bc96f87b70536628740aba6",
        true,
    );
    assert!(!fix.contains("aaf board adopt"), "{fix}");
}
