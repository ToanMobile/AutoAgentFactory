//! Base-infra drift rebase check and cross-branch ancestry guard for worker turns.

use aaf_domain::config::RepoConfig;
use aaf_domain::engine_contracts::REPO_CONFIG_REL;
use aaf_domain::ports::PortResult;
use aaf_domain::task::Task;

use super::super::ports::Grant;
use super::super::stage_router::StageTarget;
use super::super::{Deps, unblock};
use super::Next;
use crate::git::TaskWorktree;
use crate::unblocker::FailureSignal;

fn is_build_or_ci_infra_path(path: &str) -> bool {
    if path == REPO_CONFIG_REL
        || path.starts_with(".autofactory/")
        || path.starts_with(".github/workflows/")
        || path.starts_with(".claude/")
        || path.starts_with(".gemini/")
        || path.starts_with(".codex/")
        || path.starts_with(".opencode/")
        || path.starts_with(".agents/")
        || path.starts_with(".grok/")
        || path.starts_with(".cursor/")
        || path.starts_with(".githooks/")
        || path.starts_with(".husky/")
    {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "build.rs"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "gradle.properties"
            | "libs.versions.toml"
            | "gradlew"
            | "Makefile"
            | "GNUmakefile"
            | "go.mod"
            | "go.work"
            | "pyproject.toml"
            | "pubspec.yaml"
    )
}

/// True when any path modified on the base branch since the worktree's
/// merge-base affects gate infrastructure (config, hook/CI/build manifests,
/// or scripts referenced by `[commands]` / `[proof.flows]`). Ordinary source
/// and unit test files are excluded so unrelated test commits on `main` do not
/// trigger spurious pre-turn rebases.
pub(super) fn base_touched_gate_infra(changed: &[String], repo: &RepoConfig) -> bool {
    if changed.is_empty() {
        return false;
    }
    let commands = [
        repo.commands.build.as_str(),
        repo.commands.test_scoped.as_str(),
        repo.commands.test_full.as_str(),
        repo.commands.lint.as_str(),
        repo.commands.lint_full.as_str(),
        repo.commands.repro.as_str(),
    ];
    changed.iter().any(|path| {
        is_build_or_ci_infra_path(path)
            || commands
                .iter()
                .any(|cmd| !cmd.is_empty() && cmd.contains(path.as_str()))
            || repo
                .proof
                .flows
                .iter()
                .any(|flow| !flow.script.is_empty() && flow.script.contains(path.as_str()))
    })
}

/// True when the task is on a `T3` retry specifically handed to the agent after
/// a mechanical `T2` rebase hit a merge conflict (since the latest human
/// unblock/rework/plan reset). Skipping pre-turn mechanical rebase lets the
/// agent actually run and resolve the conflict instead of looping `T2 -> T3 -> T5`.
pub(super) fn has_pending_merge_conflict_retry(task: &Task) -> bool {
    let start = task
        .context_notes
        .iter()
        // A human reset ends it; a plan that converged after the T3 retry
        // does not resolve the conflict (b168, live t-505acc09-s1).
        .rposition(|n| n.starts_with("rework:") || n.starts_with("unblocked:"))
        .map_or(0, |idx| idx + 1);
    task.context_notes[start..]
        .iter()
        .any(|n| n.starts_with("unblock[T3]") && n.contains("(merge_conflict)"))
}

/// Re-bases `worktree` onto current base tip when base modified gate
/// infrastructure since `merge-base(base, HEAD)`. Returns `Some(Next)` if the
/// rebase hit merge conflicts and was handed to the unblocker ladder.
pub(super) fn rebase_if_gate_infra_drifted(
    deps: &Deps,
    task_id: &str,
    worktree: &TaskWorktree,
    grant: &Grant,
    routed: Option<&StageTarget>,
) -> PortResult<Option<Next>> {
    let changed = deps.git.base_changed_paths_since_merge_base(worktree)?;
    if !base_touched_gate_infra(&changed, &deps.settings.repo) {
        return Ok(None);
    }
    let conflicts = deps.git.rebase(worktree)?;
    if conflicts.is_empty() {
        return Ok(None);
    }
    let mut signal = FailureSignal::empty();
    signal.merge_conflict_files = conflicts;
    unblock::handle_with(deps, task_id, Some(worktree), signal, grant, routed).map(Some)
}

/// Blocks the task before gating when its branch HEAD pulled in unmerged
/// commits from another `aaf/*` task branch (e.g. a subtask running
/// `git merge aaf/<parent>` or `git merge aaf/<sibling>`).
pub(super) fn block_if_cross_branch_contaminated(
    deps: &Deps,
    task: &Task,
    worktree: &TaskWorktree,
) -> PortResult<bool> {
    let foreign = deps.git.foreign_aaf_branch_ancestors(worktree)?;
    if foreign.is_empty() {
        return Ok(false);
    }
    let why = format!(
        "cross-branch contamination: {} contains unmerged commits from {}; \
         each task branch must stay isolated on the clean base branch",
        worktree.branch,
        foreign.join(", ")
    );
    unblock::block_untried(deps, &task.id, &why)?;
    Ok(true)
}

/// Blocks a task whose own commits carry an `AAF-Task:` line or a trailing
/// `(t-<id>)` subject tag for another task: once merged it would close that task with none of its work done
/// (R20). The line belongs only to commits that finish their own task.
pub(super) fn block_if_foreign_task_trailer(
    deps: &Deps,
    task: &Task,
    worktree: &TaskWorktree,
) -> PortResult<bool> {
    let foreign = deps.git.foreign_task_trailers(worktree, &task.id)?;
    if foreign.is_empty() {
        return Ok(false);
    }
    let why = format!(
        "{} has `AAF-Task:` lines or `(t-…)` subject tags for other tasks ({}): merged, they \
         would close those tasks without their work — reword the commits so only `AAF-Task: {}` \
         remains, then `aaf board unblock {}`",
        worktree.branch,
        foreign.join(", "),
        task.id,
        task.id
    );
    unblock::block_untried(deps, &task.id, &why)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aaf_domain::proof_flow_config::ProofFlow;
    use aaf_domain::task::{ImmutableSpec, Priority};

    fn sample_task(notes: &[&str]) -> Task {
        let mut t = Task::new_root(
            "t-guard",
            "/repo",
            "title",
            ImmutableSpec {
                description: "desc".to_string(),
                acceptance: vec![],
            },
            Priority::P2,
            10,
        );
        t.context_notes = notes.iter().map(|s| (*s).to_string()).collect();
        t
    }

    #[test]
    fn base_touched_gate_infra_ignores_ordinary_tests_and_matches_real_infra() {
        let mut repo = RepoConfig::default();
        repo.commands.test_scoped = "bash scripts/aaf_scoped_test.sh".to_string();
        repo.proof.flows.push(ProofFlow {
            name: "smoke".to_string(),
            script: "scripts/aaf_proof_emulator.sh".to_string(),
            timeout_secs: 300,
            needs_human: false,
            secrets: Vec::new(),
        });
        assert!(!base_touched_gate_infra(
            &[
                "CarConnect/app/src/test/java/VoiceServiceTest.kt".to_string(),
                "crates/aaf-engine/tests/foo_test.rs".to_string(),
                "CarConnect/app/src/main/java/VoiceService.kt".to_string(),
            ],
            &repo
        ));
        assert!(base_touched_gate_infra(
            &[".autofactory/config.toml".to_string()],
            &repo
        ));
        assert!(base_touched_gate_infra(
            &["scripts/aaf_scoped_test.sh".to_string()],
            &repo
        ));
        assert!(base_touched_gate_infra(
            &["scripts/aaf_proof_emulator.sh".to_string()],
            &repo
        ));
        assert!(base_touched_gate_infra(
            &["CarConnect/app/build.gradle.kts".to_string()],
            &repo
        ));
    }

    /// R21 (agy): a guard registration landing on the base (Antigravity's
    /// `.agents/hooks.json`, Grok's and Cursor's hooks) must rebase a task
    /// that already ran, like `.claude/` and `.gemini/` do.
    #[test]
    fn base_touched_gate_infra_covers_every_host_hook_dir() {
        let repo = RepoConfig::default();
        for path in [
            ".agents/hooks.json",
            ".grok/hooks/pre.sh",
            ".cursor/hooks.json",
        ] {
            assert!(
                base_touched_gate_infra(&[path.to_string()], &repo),
                "{path}"
            );
        }
    }

    #[test]
    fn has_pending_merge_conflict_retry_tracks_t3_and_resets_on_human_unblock() {
        let active = sample_task(&[
            "unblock[T2] digest=abc: rebase and re-gate",
            "unblock[T3] digest=abc: errors=2 previous attempt failed (merge_conflict): 2 conflicted file(s)",
        ]);
        assert!(has_pending_merge_conflict_retry(&active));

        let reset = sample_task(&[
            "unblock[T3] digest=abc: errors=2 previous attempt failed (merge_conflict): 2 conflicted file(s)",
            "unblocked: aaf board unblock",
        ]);
        assert!(!has_pending_merge_conflict_retry(&reset));

        let other = sample_task(&[
            "unblock[T3] digest=def: previous attempt failed (gate_failed): test red",
        ]);
        assert!(!has_pending_merge_conflict_retry(&other));

        // Live GeelyEx2 t-505acc09-s1 (b168): the T3 retry re-ran the plan
        // debate; its converged plan does not resolve the conflict, so the
        // agent must still get the turn instead of a pre-run rebase that
        // conflicts again and climbs to T5.
        let replanned = sample_task(&[
            "unblock[T3] digest=abc: errors=2 previous attempt failed (merge_conflict): 1 conflicted file(s)",
            "plan_approved: Thêm hàm thuần ...",
        ]);
        assert!(has_pending_merge_conflict_retry(&replanned));
    }
}
