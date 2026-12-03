//! [`super::RealGit`] side of [`crate::factory::landed`]: reads the evidence
//! that a task's work is on the base.

use std::collections::HashSet;

use serde::Deserialize;

use super::{GH_LIST_TIMEOUT, RealGit};
use crate::factory::landed::{
    LOG_FORMAT, LandedClaim, LandedClaims, LandedSource, REVERT_GREPS, Reverts, SUBJECT_TAG_GREP,
    TASK_TRAILER, parse_subject_log, parse_trailer_log, task_id_from_head,
};
use crate::git::cmd::{git, git_raw};
use crate::process::{CommandRunner, SystemRunner};

/// Merged PRs looked at per sweep (newest first).
const MERGED_PR_LIMIT: &str = "100";
/// Commits with an `AAF-Task:` line looked at per sweep (newest first).
const TRAILER_COMMIT_LIMIT: &str = "200";

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct MergedPr {
    number: u64,
    head_ref_name: String,
    head_ref_oid: String,
    is_cross_repository: bool,
    merge_commit: Option<MergeCommit>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MergeCommit {
    oid: String,
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl RealGit {
    /// Ids other than `own` named by `AAF-Task:` lines or `(t-<id>)`
    /// subject tags in `worktree`'s commits since the base, sorted and
    /// deduplicated.
    pub fn foreign_task_trailers_impl(
        &self,
        worktree: &crate::git::TaskWorktree,
        own: &str,
    ) -> Result<Vec<String>, crate::git::GitError> {
        let range = format!("{}..HEAD", self.start());
        let log = git(&worktree.path, &["log", &range, LOG_FORMAT])?;
        // b177 review P1-2: a `(t-<id>)` subject tag closes a task as well.
        let mut ids: Vec<String> = parse_trailer_log(&log)
            .into_iter()
            .chain(parse_subject_log(&log))
            .map(|c| c.task_id)
            .filter(|id| id != own)
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    pub(super) fn landed_claims_impl(&self, open: &HashSet<String>) -> LandedClaims {
        let runner = SystemRunner {
            timeout: GH_LIST_TIMEOUT,
        };
        self.landed_claims_with(open, &runner)
    }

    /// Claims for the tasks in `open` only, so a sweep costs one `git log`
    /// and at most one `gh pr list`. Nothing found is never an error; what
    /// could not be read is a warning.
    pub fn landed_claims_with(
        &self,
        open: &HashSet<String>,
        runner: &dyn CommandRunner,
    ) -> LandedClaims {
        let mut out = LandedClaims::default();
        if open.is_empty() {
            return out;
        }
        let base = self.start();
        // Every revert on the base first (b177 review 2, P2-2): a reverted
        // commit closes nothing, whether it carries a trailer or a tag.
        let revert_greps: Vec<String> =
            REVERT_GREPS.iter().map(|g| format!("--grep={g}")).collect();
        let mut args = vec!["log", &base, "-n", TRAILER_COMMIT_LIMIT, "--fixed-strings"];
        args.extend(revert_greps.iter().map(String::as_str));
        args.push(LOG_FORMAT);
        // Fail closed (b177 review 3, P3-4): without the reverts, no commit
        // claim closes anything this sweep.
        let reverts = match git(&self.repo_root, &args) {
            Ok(log) => Reverts::from_log(&log),
            Err(err) => {
                out.warnings.push(format!(
                    "reverts on {base} not read, so no commit closes a task this sweep: {err}"
                ));
                return out;
            }
        };
        let grep = format!("--grep=^{TASK_TRAILER}:");
        match git(
            &self.repo_root,
            &[
                "log",
                &base,
                "-n",
                TRAILER_COMMIT_LIMIT,
                "--regexp-ignore-case",
                &grep,
                LOG_FORMAT,
            ],
        ) {
            Ok(log) => out.claims.extend(
                reverts
                    .drop_reverted(parse_trailer_log(&log), &log)
                    .into_iter()
                    .filter(|c| open.contains(&c.task_id)),
            ),
            Err(err) => out
                .warnings
                .push(format!("{TASK_TRAILER} trailers on {base} not read: {err}")),
        }
        let subject_grep = format!("--grep={SUBJECT_TAG_GREP}");
        match git(
            &self.repo_root,
            &[
                "log",
                &base,
                "-n",
                TRAILER_COMMIT_LIMIT,
                "--fixed-strings",
                &subject_grep,
                LOG_FORMAT,
            ],
        ) {
            Ok(log) => out.claims.extend(
                reverts
                    .drop_reverted(parse_subject_log(&log), &log)
                    .into_iter()
                    .filter(|c| open.contains(&c.task_id)),
            ),
            Err(err) => out
                .warnings
                .push(format!("subject task tags on {base} not read: {err}")),
        }
        // Pull requests exist only behind a GitHub remote; any other remote
        // (a bare repository, another host) is not a failure to report.
        let on_github = self.base.remote.as_deref().is_some_and(|remote| {
            git(&self.repo_root, &["remote", "get-url", remote])
                .is_ok_and(|url| url.to_ascii_lowercase().contains("github"))
        });
        if on_github {
            let before = out.claims.len();
            self.merged_branch_claims(open, runner, &base, &mut out);
            // A merged PR whose merge commit or number a revert names
            // closes nothing either (review 3, P3-5).
            let branch = out.claims.split_off(before);
            out.claims.extend(reverts.drop_reverted(branch, ""));
        }
        out
    }

    fn merged_branch_claims(
        &self,
        open: &HashSet<String>,
        runner: &dyn CommandRunner,
        base: &str,
        out: &mut LandedClaims,
    ) {
        let args = [
            "pr",
            "list",
            "--state",
            "merged",
            "--base",
            &self.base.branch,
            "--limit",
            MERGED_PR_LIMIT,
            "--json",
            "number,headRefName,headRefOid,isCrossRepository,mergeCommit",
        ];
        let listed = match runner.run("gh", &args, &self.repo_root) {
            Ok(o) if o.success() => o.stdout,
            Ok(o) => {
                out.warnings
                    .push(format!("merged PRs not listed: {}", o.stderr.trim()));
                return;
            }
            Err(err) => {
                out.warnings.push(format!("merged PRs not listed: {err}"));
                return;
            }
        };
        let prs: Vec<MergedPr> = match serde_json::from_str(listed.trim()) {
            Ok(prs) => prs,
            Err(err) => {
                out.warnings
                    .push(format!("merged PR list is not JSON: {err}"));
                return;
            }
        };
        for pr in prs {
            let Some(task_id) = task_id_from_head(&pr.head_ref_name) else {
                continue;
            };
            let Some(commit) = pr.merge_commit.map(|c| c.oid) else {
                continue;
            };
            // A fork's branch name is the fork owner's choice; and the merge
            // must already be part of the base this repository builds on.
            if pr.is_cross_repository || !open.contains(task_id) || !is_sha40(&commit) {
                continue;
            }
            let reachable = git_raw(
                &self.repo_root,
                &["merge-base", "--is-ancestor", &commit, base],
            )
            .is_ok_and(|o| o.code == Some(0));
            if reachable {
                out.claims.push(LandedClaim {
                    task_id: task_id.to_string(),
                    commit,
                    head_oid: is_sha40(&pr.head_ref_oid).then(|| pr.head_ref_oid.clone()),
                    pr_number: Some(pr.number),
                    source: LandedSource::Branch,
                });
            }
        }
    }
}
