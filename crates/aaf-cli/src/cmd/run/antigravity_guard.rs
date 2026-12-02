//! `aaf run` installs the Antigravity workspace hook (`.agents/hooks.json`)
//! in the primary checkout, so an Antigravity IDE / `agy` session opened on
//! it meets the same `aaf-hook` guards as Claude does (Zero-Touch main first).
//! Install-only: a problem is a warning in the run report, never a refusal.

use std::ffi::OsStr;
use std::path::Path;

use aaf_engine::git::cmd::git_raw;
use aaf_engine::hook_settings::HookChange;
use aaf_engine::hook_settings::antigravity_json::{
    ANTIGRAVITY_HOOKS_JSON_REL, ensure_antigravity_hooks_json,
};

use crate::cmd::init::resolve_hook;

/// Antigravity keeps its state under `~/.gemini/antigravity*`.
pub(crate) fn antigravity_installed(home: &Path) -> bool {
    ["antigravity", "antigravity-ide", "antigravity-cli"]
        .iter()
        .any(|dir| home.join(".gemini").join(dir).is_dir())
}

/// What the install did; `Ok(None)` when Antigravity is not on this machine.
pub(crate) fn install(
    repo: &Path,
    home: &Path,
    path_var: &OsStr,
    current_exe: Option<&Path>,
) -> Result<Option<HookChange>, String> {
    if !antigravity_installed(home) {
        return Ok(None);
    }
    let (hook, _) = resolve_hook(current_exe, path_var)
        .ok_or("aaf-hook was not found next to the aaf binary or on PATH")?;
    let hook = hook
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", hook.display()))?;
    // `--error-unmatch` exits 1 for an untracked path; anything else is a
    // git failure, and then nothing is written.
    let tracked = match git_raw(
        repo,
        &[
            "ls-files",
            "--error-unmatch",
            "--",
            ANTIGRAVITY_HOOKS_JSON_REL,
        ],
    ) {
        Ok(out) if out.code == Some(0) => true,
        Ok(out) if out.code == Some(1) => false,
        Ok(out) => return Err(format!("git ls-files failed: {}", out.stderr.trim())),
        Err(err) => return Err(format!("git ls-files failed: {err}")),
    };
    ensure_antigravity_hooks_json(repo, hook, tracked).map(Some)
}

/// Run-report warning for a failed install, `None` otherwise.
pub(crate) fn install_warning(
    repo: &Path,
    home: &Path,
    path_var: &OsStr,
    current_exe: Option<&Path>,
) -> Option<String> {
    match install(repo, home, path_var, current_exe) {
        Ok(Some(HookChange::Added | HookChange::Updated)) => {
            eprintln!("aaf: installed the Antigravity main guard in {ANTIGRAVITY_HOOKS_JSON_REL}");
            None
        }
        Ok(_) => None,
        Err(why) => Some(format!(
            "Antigravity main guard not installed ({ANTIGRAVITY_HOOKS_JSON_REL}): {why}"
        )),
    }
}
