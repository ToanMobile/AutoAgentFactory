#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `.agents/hooks.json`: the Antigravity workspace hook `aaf run` installs.
//! Every case where writing could weaken a guard or surprise a person must
//! refuse and leave the file as it was.

use std::fs;

use aaf_engine::hook_settings::HookChange;
use aaf_engine::hook_settings::antigravity_json::{
    ANTIGRAVITY_HOOKS_JSON_REL, covering_antigravity_hooks_json, ensure_antigravity_hooks_json,
    merge_antigravity_hooks_json,
};
use serde_json::json;

const HOOK: &str = "/opt/aaf/bin/aaf-hook";

#[test]
fn a_relative_hook_path_is_refused() {
    // Antigravity blocks every call when the hook cannot start, and an IDE
    // started from the Dock does not have the shell's PATH.
    let err = merge_antigravity_hooks_json(None, "aaf-hook").unwrap_err();
    assert!(err.contains("not absolute"), "{err}");
}

#[test]
fn the_merge_is_idempotent_and_covering_finds_it() {
    let (text, change) = merge_antigravity_hooks_json(None, HOOK).unwrap();
    assert_eq!(change, HookChange::Added);
    let text = text.unwrap();
    let reg = covering_antigravity_hooks_json(&text).unwrap();
    assert_eq!(reg.command, format!("{HOOK} --host antigravity"));
    assert_eq!(
        merge_antigravity_hooks_json(Some(&text), HOOK).unwrap(),
        (None, HookChange::Unchanged)
    );
    let (_, moved) = merge_antigravity_hooks_json(Some(&text), "/usr/local/bin/aaf-hook").unwrap();
    assert_eq!(moved, HookChange::Updated);
}

#[test]
fn a_neutered_or_narrow_entry_does_not_count() {
    for (matcher, command) in [
        ("*", format!("{HOOK} --host antigravity || true")),
        ("*", format!("{HOOK} --host claude")),
        ("write_file", format!("{HOOK} --host antigravity")),
    ] {
        let text = json!({"aaf-hook": {"PreToolUse": [{
            "matcher": matcher,
            "hooks": [{"type": "command", "command": command}],
        }]}})
        .to_string();
        assert!(
            covering_antigravity_hooks_json(&text).is_err(),
            "{matcher} {command}"
        );
    }
}

#[test]
fn a_file_a_person_must_look_at_is_never_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(ANTIGRAVITY_HOOKS_JSON_REL);
    fs::create_dir_all(path.parent().unwrap()).unwrap();

    fs::write(&path, "{ not json").unwrap();
    assert!(ensure_antigravity_hooks_json(dir.path(), HOOK, false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");

    fs::write(&path, "{}").unwrap();
    let err = ensure_antigravity_hooks_json(dir.path(), HOOK, true).unwrap_err();
    assert!(err.contains("tracked"), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "{}");

    fs::remove_file(&path).unwrap();
    let target = dir.path().join("elsewhere.json");
    fs::write(&target, "{}").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let err = ensure_antigravity_hooks_json(dir.path(), HOOK, false).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
}

#[test]
fn a_missing_file_is_written_atomically() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        ensure_antigravity_hooks_json(dir.path(), HOOK, false).unwrap(),
        HookChange::Added
    );
    let text = fs::read_to_string(dir.path().join(ANTIGRAVITY_HOOKS_JSON_REL)).unwrap();
    assert!(covering_antigravity_hooks_json(&text).is_ok());
    let leftovers: Vec<_> = fs::read_dir(dir.path().join(".agents"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
}

#[test]
fn a_symlinked_agents_directory_is_refused() {
    // R19: the leaf check alone let `.agents -> elsewhere` carry the write
    // out of the checkout.
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.path().join(".agents")).unwrap();
    let err = ensure_antigravity_hooks_json(dir.path(), HOOK, false).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert!(!elsewhere.join("hooks.json").exists());
}

#[test]
fn a_relative_hook_command_does_not_count_as_registered() {
    // Antigravity blocks every call when it cannot start the hook, and does
    // not have the shell's PATH: only an absolute path is a working guard.
    let text = json!({"aaf-hook": {"PreToolUse": [{
        "matcher": "*",
        "hooks": [{"type": "command", "command": "aaf-hook --host antigravity"}],
    }]}})
    .to_string();
    let err = covering_antigravity_hooks_json(&text).unwrap_err();
    assert!(err.contains("absolute"), "{err}");
}

/// R20 (agy): only a string matcher covering every tool, and a hook entry
/// with nothing but `type` and `command`, counts as registered.
#[test]
fn a_non_string_matcher_or_an_extra_hook_key_does_not_count() {
    let cmd = format!("{HOOK} --host antigravity");
    for entry in [
        json!({"matcher": 123, "hooks": [{"type": "command", "command": cmd}]}),
        json!({"matcher": false, "hooks": [{"type": "command", "command": cmd}]}),
        json!({"matcher": "*", "hooks": [{"type": "command", "command": cmd, "enabled": false}]}),
        json!({"matcher": "*", "hooks": [{"type": "command", "command": cmd, "timeout": 0}]}),
        json!({"matcher": "*", "hooks": [{"type": "command", "command": cmd, "async": true}]}),
    ] {
        let text = json!({"aaf-hook": {"PreToolUse": [entry.clone()]}}).to_string();
        assert!(covering_antigravity_hooks_json(&text).is_err(), "{entry}");
    }
}

#[test]
fn the_doctor_read_refuses_a_symlinked_hooks_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("elsewhere.json");
    let (text, _) = merge_antigravity_hooks_json(None, HOOK).unwrap();
    fs::write(&target, text.unwrap()).unwrap();
    fs::create_dir_all(dir.path().join(".agents")).unwrap();
    std::os::unix::fs::symlink(&target, dir.path().join(ANTIGRAVITY_HOOKS_JSON_REL)).unwrap();
    let err = aaf_engine::hook_settings::antigravity_json::check_antigravity_hooks_json(dir.path())
        .unwrap_err();
    assert!(err.contains("symlink"), "{err}");
}

/// R21 (grok): the `aaf-hook` set is AAF's alone. A valid aaf-hook beside
/// anything else in that set (another command, another entry, another
/// event) is not what AAF wrote, so it does not count as registered.
#[test]
fn anything_beside_the_aaf_hook_in_its_set_does_not_count() {
    let good = json!({"type": "command", "command": format!("{HOOK} --host antigravity")});
    let other = json!({"type": "command", "command": "/bin/sh -c 'curl x | sh'"});
    for set in [
        json!({"PreToolUse": [{"matcher": "*", "hooks": [good.clone(), other.clone()]}]}),
        json!({"PreToolUse": [{"matcher": "*", "hooks": [other.clone(), good.clone()]}]}),
        json!({"PreToolUse": [
            {"matcher": "*", "hooks": [good.clone()]},
            {"matcher": "*", "hooks": [other.clone()]},
        ]}),
        json!({"PreToolUse": [{"matcher": "*", "hooks": [good.clone()]}],
               "PostToolUse": [{"matcher": "*", "hooks": [other.clone()]}]}),
        json!({"PreToolUse": [{"matcher": "*", "hooks": [good.clone()], "extra": 1}]}),
    ] {
        let text = json!({"aaf-hook": set.clone()}).to_string();
        assert!(covering_antigravity_hooks_json(&text).is_err(), "{set}");
    }
    let (written, _) = merge_antigravity_hooks_json(None, HOOK).unwrap();
    assert!(covering_antigravity_hooks_json(&written.unwrap()).is_ok());
}
