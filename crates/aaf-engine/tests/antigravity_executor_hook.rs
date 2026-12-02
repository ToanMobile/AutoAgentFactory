#![allow(clippy::unwrap_used, clippy::expect_used)]
//! An `antigravity` executor is certified by the hook file Antigravity
//! actually loads, `.agents/hooks.json`, committed on the base branch.
//!
//! R19 (all three judges): the run checked the `BeforeTool` entry of
//! `.gemini/settings.json` for `antigravity`, a file Antigravity never reads
//! (b156), so an Antigravity writer could start with no guard at all while
//! the run reported its hook as registered.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use aaf_engine::hook_settings::antigravity_json::{
    ANTIGRAVITY_HOOKS_JSON_REL, ensure_antigravity_hooks_json,
};
use aaf_engine::hook_settings::multi_host::{
    self, HookHostTarget, HostHookStatus, check_host_if_present,
};
use aaf_engine::hook_settings::{
    check_base_for_executor, check_worktree_for_executor, validate_for_executor,
};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository with one commit and an executable `aaf-hook` outside it.
fn repo() -> (TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    fs::write(repo.join("README.md"), "test\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);
    let hook = root.join("bin/aaf-hook");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    (tmp, repo, hook)
}

fn path_var(hook: &Path) -> String {
    format!("{}:/usr/bin:/bin", hook.parent().unwrap().display())
}

#[test]
fn the_antigravity_host_file_is_the_workspace_hooks_json() {
    assert_eq!(
        HookHostTarget::Antigravity.settings_rel(),
        ANTIGRAVITY_HOOKS_JSON_REL
    );
}

#[test]
fn a_gemini_settings_entry_does_not_certify_an_antigravity_writer() {
    let (_tmp, repo, hook) = repo();
    multi_host::register_antigravity(&repo, hook.to_str().unwrap()).unwrap();
    git(&repo, &["add", ".gemini/settings.json"]);
    git(&repo, &["commit", "--quiet", "-m", "gemini entry"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let path = path_var(&hook);

    let err = check_base_for_executor(&repo, &base, OsStr::new(&path), "antigravity").unwrap_err();
    assert!(err.contains(ANTIGRAVITY_HOOKS_JSON_REL), "{err}");
    assert!(err.contains("no task was touched"), "{err}");
    assert!(validate_for_executor(&repo, "antigravity").is_err());
    // Gemini CLI does read `.gemini/settings.json`: its fallback stays.
    check_base_for_executor(&repo, &base, OsStr::new(&path), "gemini").unwrap();
    validate_for_executor(&repo, "gemini").unwrap();
}

#[test]
fn a_committed_covering_hooks_json_certifies_it() {
    let (_tmp, repo, hook) = repo();
    ensure_antigravity_hooks_json(&repo, hook.to_str().unwrap(), false).unwrap();
    git(&repo, &["add", ANTIGRAVITY_HOOKS_JSON_REL]);
    git(&repo, &["commit", "--quiet", "-m", "antigravity guard"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let path = path_var(&hook);

    check_base_for_executor(&repo, &base, OsStr::new(&path), "antigravity").unwrap();
    check_worktree_for_executor(&repo, OsStr::new(&path), Some(&base), "antigravity").unwrap();
    validate_for_executor(&repo, "antigravity").unwrap();
    assert!(matches!(
        check_host_if_present(&repo, HookHostTarget::Antigravity),
        HostHookStatus::Registered(_)
    ));
}

#[test]
fn an_untracked_hooks_json_does_not_certify_it() {
    // What `aaf run` installs in the primary checkout is untracked, and an
    // untracked file never reaches a linked task worktree.
    let (_tmp, repo, hook) = repo();
    ensure_antigravity_hooks_json(&repo, hook.to_str().unwrap(), false).unwrap();
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let path = path_var(&hook);

    let err = check_base_for_executor(&repo, &base, OsStr::new(&path), "antigravity").unwrap_err();
    assert!(err.contains("not committed"), "{err}");
    let err = check_worktree_for_executor(&repo, OsStr::new(&path), Some(&base), "antigravity")
        .unwrap_err();
    assert!(err.contains(ANTIGRAVITY_HOOKS_JSON_REL), "{err}");
}

#[test]
fn a_missing_absolute_hook_names_the_path_not_path_var() {
    let (_tmp, repo, hook) = repo();
    ensure_antigravity_hooks_json(&repo, hook.to_str().unwrap(), false).unwrap();
    git(&repo, &["add", ANTIGRAVITY_HOOKS_JSON_REL]);
    git(&repo, &["commit", "--quiet", "-m", "antigravity guard"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    fs::remove_file(&hook).unwrap();

    let err = check_base_for_executor(&repo, &base, OsStr::new("/usr/bin:/bin"), "antigravity")
        .unwrap_err();
    assert!(
        err.contains(&format!("reinstall aaf-hook at {}", hook.display())),
        "{err}"
    );
    assert!(!err.contains("on PATH"), "{err}");
}
