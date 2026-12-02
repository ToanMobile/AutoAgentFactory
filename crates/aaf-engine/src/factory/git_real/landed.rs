//! [`super::RealGit`] side of [`crate::factory::landed`]: reads the evidence
//! that a task's work is on the base.

use std::collections::HashSet;

use serde::Deserialize;

use super::{GH_LIST_TIMEOUT, RealGit};
use crate::factory::landed::{
    LandedClaim, LandedClaims, LandedSource, TASK_TRAILER, parse_trailer_log, task_id_from_head,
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
                "--format=%H%x1f%B%x1e",
            ],
        ) {
            Ok(log) => out.claims.extend(
                parse_trailer_log(&log)
                    .into_iter()
                    .filter(|c| open.contains(&c.task_id)),
            ),
            Err(err) => out
                .warnings
                .push(format!("{TASK_TRAILER} trailers on {base} not read: {err}")),
        }
        // A repository without a remote has no pull requests.
        if self.base.remote.is_some() {
            self.merged_branch_claims(open, runner, &base, &mut out);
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
            "number,headRefName,isCrossRepository,mergeCommit",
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
                    pr_number: Some(pr.number),
                    source: LandedSource::Branch,
                });
            }
        }
    }
}
