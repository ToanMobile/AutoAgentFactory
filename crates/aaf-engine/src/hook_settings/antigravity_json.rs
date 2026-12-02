//! The Antigravity (IDE, 2.0 and `agy`) workspace hook in `.agents/hooks.json`.
//!
//! Antigravity does not read the `BeforeTool` entry of `.gemini/settings.json`
//! (the [`super::multi_host`] `antigravity` registration): it loads
//! `hooks.json` files keyed by a hook-set name, each holding `PreToolUse`
//! entries. Live on GeelyEx2 an Antigravity IDE session edited the primary
//! checkout on `main` because nothing guarded it, so `aaf run` installs this
//! file into the primary checkout of the repository it runs on.
//!
//! Captured from `agy` 2026-12-02 and relied on here:
//! - a hook that cannot start blocks the call, so the command must be an
//!   absolute path that survives reinstalls;
//! - a `.agents/hooks.json` in the primary checkout does not reach a linked
//!   task worktree below it, so AAF's own agents are untouched;
//! - `aaf-hook` answers an allowed call with `{"decision":"ask"}`, which
//!   leaves it to the session's own permissions.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use super::multi_host::{format_host_command, parse_host_command, write_atomic};
use super::{HookChange, Registered};

/// Repo-relative path of the Antigravity workspace hooks file.
pub const ANTIGRAVITY_HOOKS_JSON_REL: &str = ".agents/hooks.json";
/// Hook-set name AAF owns inside that file; other names are left alone.
pub const ANTIGRAVITY_HOOK_SET: &str = "aaf-hook";
const EVENT: &str = "PreToolUse";
const HOST_FLAG: &str = "antigravity";

fn parse_root(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    let root: Value = serde_json::from_str(text)
        .map_err(|err| format!("{ANTIGRAVITY_HOOKS_JSON_REL} is not valid JSON ({err})"))?;
    if root.is_object() {
        Ok(root)
    } else {
        Err(format!(
            "{ANTIGRAVITY_HOOKS_JSON_REL}: the top level is not a JSON object"
        ))
    }
}

fn wanted_set(command: &str) -> Value {
    json!({ EVENT: [{
        "matcher": "*",
        "hooks": [{"type": "command", "command": command}],
    }] })
}

/// Pure merge: puts AAF's hook set into `existing` and keeps every other set.
/// `hook_path` must be absolute: a hook Antigravity cannot start blocks every
/// call of the session.
pub fn merge_antigravity_hooks_json(
    existing: Option<&str>,
    hook_path: &str,
) -> Result<(Option<String>, HookChange), String> {
    if !Path::new(hook_path.trim()).is_absolute() {
        return Err(format!(
            "the aaf-hook path {hook_path:?} is not absolute; Antigravity blocks every \
             call when its hook cannot start"
        ));
    }
    let mut root = parse_root(existing.unwrap_or(""))?;
    let command = format_host_command(hook_path, HOST_FLAG)?;
    let wanted = wanted_set(&command);
    let map = root
        .as_object_mut()
        .ok_or("the top level is not a JSON object")?;
    let change = match map.get(ANTIGRAVITY_HOOK_SET) {
        Some(current) if existing.is_some() && *current == wanted => {
            return Ok((None, HookChange::Unchanged));
        }
        Some(_) => HookChange::Updated,
        None => HookChange::Added,
    };
    map.insert(ANTIGRAVITY_HOOK_SET.to_string(), wanted);
    let mut text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok((Some(text), change))
}

/// Finds AAF's hook set and checks it would block: a `PreToolUse` entry whose
/// matcher covers every tool and whose command runs only
/// `aaf-hook --host antigravity`.
pub fn covering_antigravity_hooks_json(text: &str) -> Result<Registered, String> {
    let root = parse_root(text)?;
    let set = root
        .get(ANTIGRAVITY_HOOK_SET)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("no \"{ANTIGRAVITY_HOOK_SET}\" hook set"))?;
    // R21: the set is AAF's alone and holds exactly what AAF writes; a
    // command beside the aaf-hook (another hook, entry or event) runs on
    // every tool call without being AAF's guard.
    if let Some(other) = set.keys().find(|k| k.as_str() != EVENT) {
        return Err(format!(
            "the \"{ANTIGRAVITY_HOOK_SET}\" set has an unexpected {other:?} event"
        ));
    }
    let entries = set
        .get(EVENT)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("no \"{ANTIGRAVITY_HOOK_SET}\".{EVENT} entry"))?;
    let [entry] = entries.as_slice() else {
        return Err(format!(
            "the \"{ANTIGRAVITY_HOOK_SET}\".{EVENT} list must hold one entry, not {}",
            entries.len()
        ));
    };
    if let Some(extra) = entry.as_object().and_then(|o| {
        o.keys()
            .find(|k| !matches!(k.as_str(), "matcher" | "hooks"))
    }) {
        return Err(format!(
            "the aaf-hook entry has an unexpected key {extra:?}"
        ));
    }
    // R20: a matcher that is not a string is not "every tool".
    let matcher = match entry.get("matcher") {
        None => "",
        Some(Value::String(m)) => m.as_str(),
        Some(other) => return Err(format!("matcher {other} is not a string")),
    };
    if !matches!(matcher, "" | "*" | ".*") {
        return Err(format!("matcher {matcher:?} does not cover every tool"));
    }
    let hooks = entry
        .get("hooks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let [hook] = hooks else {
        return Err(format!(
            "the aaf-hook entry must hold one hook, not {}",
            hooks.len()
        ));
    };
    // Only what AAF writes: any other key (`timeout`, `async`, `enabled`, …)
    // may change whether or how the hook blocks.
    if let Some(extra) = hook
        .as_object()
        .and_then(|o| o.keys().find(|k| !matches!(k.as_str(), "type" | "command")))
    {
        return Err(format!(
            "the aaf-hook entry has an unexpected key {extra:?}"
        ));
    }
    if hook.get("type").and_then(Value::as_str) != Some("command") {
        return Err("the aaf-hook entry is missing \"type\": \"command\"".into());
    }
    let command = hook.get("command").and_then(Value::as_str).unwrap_or("");
    let program = parse_host_command(command, HOST_FLAG)?;
    if !Path::new(&program).is_absolute() {
        return Err(format!(
            "the aaf-hook path {program:?} is not absolute; Antigravity blocks every \
             call when its hook cannot start"
        ));
    }
    Ok(Registered {
        matcher: matcher.to_string(),
        command: command.to_string(),
    })
}

/// Refuses when `.agents` or `.agents/hooks.json` is a symlink: a write
/// through it would land outside the checkout. Every writer of the file
/// (`aaf run`, `aaf doctor --install-guards`, `aaf init`) calls this first.
pub fn refuse_symlinked_hooks_json(repo_root: &Path) -> Result<(), String> {
    let path = repo_root.join(ANTIGRAVITY_HOOKS_JSON_REL);
    for candidate in path.parent().into_iter().chain([path.as_path()]) {
        if fs::symlink_metadata(candidate).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(format!(
                "{} is a symlink",
                candidate
                    .strip_prefix(repo_root)
                    .unwrap_or(candidate)
                    .display()
            ));
        }
    }
    Ok(())
}

/// Installs (or refreshes) AAF's hook set in `<repo_root>/.agents/hooks.json`.
///
/// Refuses, and writes nothing, when the file is tracked by git (changing it
/// would dirty the checkout AAF fast-forwards), is a symlink, or is not a
/// JSON object: those need a person to decide.
pub fn ensure_antigravity_hooks_json(
    repo_root: &Path,
    hook_path: &str,
    tracked: bool,
) -> Result<HookChange, String> {
    refuse_symlinked_hooks_json(repo_root)?;
    let path = repo_root.join(ANTIGRAVITY_HOOKS_JSON_REL);
    let existing = match fs::symlink_metadata(&path) {
        Ok(_) => Some(
            fs::read_to_string(&path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?,
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    let (updated, change) = merge_antigravity_hooks_json(existing.as_deref(), hook_path)?;
    let Some(text) = updated else {
        return Ok(change);
    };
    if tracked {
        return Err(format!(
            "{ANTIGRAVITY_HOOKS_JSON_REL} is tracked by git; commit the \
             \"{ANTIGRAVITY_HOOK_SET}\" hook set on a branch instead"
        ));
    }
    write_atomic(&path, &text)?;
    Ok(change)
}

/// Doctor view: `Ok(None)` when the file does not exist.
pub fn check_antigravity_hooks_json(repo_root: &Path) -> Result<Option<Registered>, String> {
    refuse_symlinked_hooks_json(repo_root)?;
    let path = repo_root.join(ANTIGRAVITY_HOOKS_JSON_REL);
    match fs::read_to_string(&path) {
        Ok(text) => covering_antigravity_hooks_json(&text).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!(
            "{ANTIGRAVITY_HOOKS_JSON_REL} cannot be read ({err})"
        )),
    }
}
