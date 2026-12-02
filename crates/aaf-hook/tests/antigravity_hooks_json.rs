#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Antigravity (IDE, 2.0 and CLI) runs hooks from `hooks.json` with the
//! `PreToolUse` contract: the call is nested under `toolCall.{name,args}`
//! and the answer must carry a `decision`. Captured live from `agy` 2026-12-02:
//! an answer of `{}` is read as a deny, `{"decision":"ask"}` leaves the call
//! to the session's own permissions, and a deny JSON with exit 2 blocks it.
//! Live on GeelyEx2: an Antigravity IDE session edited the primary checkout
//! on `main` because no guard ran for it.

mod common;

use std::path::Path;

use aaf_hook::HookEnv;
use aaf_hook::host::{HookHost, run_for_host};
use common::Fixture;
use serde_json::{Value, json};

fn with_env<T>(fx: &Fixture, work: impl FnOnce(&HookEnv) -> T) -> T {
    let root = fx.root.clone();
    let lookup = move |_: &Path| Some(root.clone());
    let config = |_: &Path| fx.git_config.borrow().clone();
    let env = HookEnv {
        repo_root: &lookup,
        git_config: &config,
        data_dir: Some(fx.data.clone()),
        config_dir: Some(fx.config.clone()),
        home: Some(fx.home.clone()),
        cwd: None,
        in_factory_run: fx.in_factory_run,
        trusted_aaf_bins: fx.trusted_aaf_bins.clone(),
    };
    work(&env)
}

/// The payload shape `agy` sent for each tool (only the paths differ).
fn payload(fx: &Fixture, name: &str, args: Value) -> Value {
    json!({
        "artifactDirectoryPath": "/home/u/.gemini/antigravity-cli/brain/c1",
        "conversationId": "c1",
        "cwd": fx.root,
        "hookEventName": "PreToolUse",
        "lastUserInput": "edit the file",
        "modelName": "gemini-4-neon-high",
        "stepIdx": 2,
        "toolCall": {"args": args, "id": "call_1", "name": name},
        "transcriptPath": "/home/u/.gemini/antigravity-cli/brain/c1/transcript_full.jsonl",
        "workspacePaths": [fx.root],
    })
}

fn run(fx: &Fixture, body: &Value, host: HookHost) -> (i32, Value) {
    let out = with_env(fx, |env| {
        run_for_host(body.to_string().as_bytes(), env, host)
    });
    (out.code, serde_json::from_str(&out.stdout).unwrap())
}

fn aaf_main_checkout() -> Fixture {
    let fx = Fixture::new().interactive();
    fx.checkout("main");
    fx.write(".autofactory/config.toml", "[project]\nname = \"demo\"\n");
    fx.write("src/app.kt", "fun main() {}\n");
    fx
}

#[test]
fn writes_to_an_aaf_main_checkout_are_denied() {
    let fx = aaf_main_checkout();
    let file = fx.root.join("src/app.kt").to_string_lossy().into_owned();
    for (name, args) in [
        (
            "write_file",
            json!({"Content": "x\n", "Overwrite": true, "Path": file}),
        ),
        (
            "edit_file",
            json!({"Path": file, "Replacement": "y", "Target": "x"}),
        ),
        (
            "run_command",
            json!({"CommandLine": "git commit -m direct", "WaitMsBeforeAsync": 0}),
        ),
        // The IDE's own edit tools name the file `TargetFile` (not captured
        // from a live IDE hook yet; the names match the IDE's tool list).
        (
            "write_to_file",
            json!({"TargetFile": file, "CodeContent": "x\n", "Overwrite": true}),
        ),
        (
            "replace_file_content",
            json!({"TargetFile": file, "TargetContent": "x", "ReplacementContent": "y"}),
        ),
        (
            "multi_replace_file_content",
            json!({"TargetFile": file, "ReplacementChunks": []}),
        ),
    ] {
        for host in [HookHost::Antigravity, HookHost::Auto] {
            let (code, body) = run(&fx, &payload(&fx, name, args.clone()), host);
            assert_eq!(code, 2, "{name} {host:?}: {body}");
            assert_eq!(body["decision"], "deny", "{name} {host:?}: {body}");
            assert!(
                body["reason"]
                    .as_str()
                    .unwrap()
                    .contains("main_branch_guard"),
                "{name}: {body}"
            );
        }
    }
}

#[test]
fn an_allowed_call_leaves_the_decision_to_the_session() {
    let fx = aaf_main_checkout();
    let file = fx.root.join("src/app.kt").to_string_lossy().into_owned();
    for (name, args) in [
        (
            "run_command",
            json!({"CommandLine": "git status", "WaitMsBeforeAsync": 0}),
        ),
        ("view_file", json!({"AbsolutePath": file})),
    ] {
        let (code, body) = run(&fx, &payload(&fx, name, args), HookHost::Antigravity);
        assert_eq!(code, 0, "{name}: {body}");
        // `{}` would be read as a deny; `allow` would skip the user's prompt.
        assert_eq!(body, json!({"decision": "ask"}), "{name}");
    }
    let outside = Fixture::new().interactive();
    outside.checkout("main");
    let path = outside
        .root
        .join("notes.txt")
        .to_string_lossy()
        .into_owned();
    let (code, body) = run(
        &outside,
        &payload(
            &outside,
            "write_file",
            json!({"Content": "x", "Path": path}),
        ),
        HookHost::Antigravity,
    );
    assert_eq!(
        (code, body),
        (0, json!({"decision": "ask"})),
        "non-aaf repo"
    );
}

#[test]
fn a_tool_call_without_a_name_fails_closed() {
    let fx = aaf_main_checkout();
    let mut body = payload(&fx, "x", json!({}));
    body["toolCall"].as_object_mut().unwrap().remove("name");
    let (code, out) = run(&fx, &body, HookHost::Antigravity);
    assert_eq!(code, 2, "{out}");
    assert_eq!(out["decision"], "deny");
}
