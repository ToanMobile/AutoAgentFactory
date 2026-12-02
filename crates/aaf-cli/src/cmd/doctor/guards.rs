//! `aaf doctor --install-guards`: installs the Antigravity main guard
//! (`.agents/hooks.json`, see `cmd::run::antigravity_guard`) in this
//! repository, or outside one in every repository aaf has tasks for, so a
//! reinstall (`/aaf-update`) covers repositories no `aaf run` has touched
//! since. Install-only: a repository it cannot install in is reported, never
//! changed.

use std::path::{Path, PathBuf};

use aaf_engine::hook_settings::HookChange;
use aaf_engine::hook_settings::antigravity_json::ANTIGRAVITY_HOOKS_JSON_REL;

use super::RepoState;
use crate::cmd::run::antigravity_guard::install;
use crate::ctx::Ctx;

const NAME: &str = "antigravity_guard";

/// One advisory check per repository.
pub(super) fn checks(
    wanted: bool,
    ctx: &Ctx,
    repo_state: &RepoState,
    current_exe: Option<&Path>,
) -> Vec<super::Check> {
    if !wanted {
        return Vec::new();
    }
    let repos: Vec<PathBuf> = match repo_state {
        RepoState::Root(root) => vec![root.clone()],
        _ => super::stale_defaults::known_repo_roots(ctx),
    };
    if repos.is_empty() {
        return vec![super::advisory(NAME, Ok("no known repository".to_string()))];
    }
    repos
        .iter()
        .map(|repo| {
            let shown = repo.display();
            let result = match install(repo, &ctx.home, &ctx.path_var, current_exe) {
                Ok(None) => Ok(format!(
                    "{shown}: Antigravity is not installed on this machine"
                )),
                Ok(Some(HookChange::Added)) => {
                    Ok(format!("{shown}: installed {ANTIGRAVITY_HOOKS_JSON_REL}"))
                }
                Ok(Some(HookChange::Updated)) => {
                    Ok(format!("{shown}: refreshed {ANTIGRAVITY_HOOKS_JSON_REL}"))
                }
                Ok(Some(HookChange::Unchanged)) => Ok(format!(
                    "{shown}: {ANTIGRAVITY_HOOKS_JSON_REL} already current"
                )),
                Err(why) => Err(format!("{shown}: not installed ({why})")),
            };
            super::advisory(NAME, result)
        })
        .collect()
}
