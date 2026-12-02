#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `RealGit::landed_claims_with` on a real repository: an `AAF-Task:` line
//! in a commit on the fetched base, and a merged `aaf/<id>` PR whose merge
//! commit is on that base, are found; a fork PR, an unreachable merge commit
//! and a task that is not open are not.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use aaf_engine::factory::landed::LandedSource;
use aaf_engine::factory::{BaseRef, RealGit};
use aaf_engine::process::{CommandOutput, CommandRunner};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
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

struct Gh(String);

impl CommandRunner for Gh {
    fn run(&self, program: &str, args: &[&str], _cwd: &Path) -> io::Result<CommandOutput> {
        assert_eq!(program, "gh");
        assert_eq!(&args[..4], ["pr", "list", "--state", "merged"]);
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: self.0.clone(),
            stderr: String::new(),
        })
    }
}

/// `repo` with `origin/main` fetched; returns (repo, sha on main, sha off main).
fn setup(tmp: &Path) -> (PathBuf, String, String) {
    // Named like a GitHub remote: merged PRs are only looked up there.
    let remote = tmp.join("github.com-acme-app.git");
    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(
        tmp,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            "github.com-acme-app.git",
        ],
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    fs::write(repo.join("a"), "a\n").unwrap();
    git(&repo, &["add", "a"]);
    git(&repo, &["commit", "-qm", "init"]);
    fs::write(repo.join("b"), "b\n").unwrap();
    git(&repo, &["add", "b"]);
    let msg = "fix: two subtasks (#593)\n\n* E03\n\nAAF-Task: t-7956db8a-s2, t-7956db8a-s3\n";
    git(&repo, &["commit", "-qm", msg]);
    let on_main = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["checkout", "-q", "-b", "side"]);
    fs::write(repo.join("c"), "c\n").unwrap();
    git(&repo, &["add", "c"]);
    git(
        &repo,
        &["commit", "-qm", "unmerged\n\nAAF-Task: t-unmerged\n"],
    );
    let off_main = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["fetch", "-q", "origin"]);
    (repo, on_main, off_main)
}

#[test]
fn landed_work_is_found_only_from_evidence_on_the_base() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp = fs::canonicalize(tmp.path()).unwrap();
    let (repo, on_main, off_main) = setup(&tmp);
    let gh = Gh(serde_json::json!([
        {"number": 594, "headRefName": "aaf/t-cc905273", "isCrossRepository": false,
         "mergeCommit": {"oid": on_main}},
        {"number": 600, "headRefName": "aaf/t-fork", "isCrossRepository": true,
         "mergeCommit": {"oid": on_main}},
        {"number": 601, "headRefName": "aaf/t-unreachable", "isCrossRepository": false,
         "mergeCommit": {"oid": off_main}},
        {"number": 602, "headRefName": "aaf/t-notopen", "isCrossRepository": false,
         "mergeCommit": {"oid": on_main}},
        {"number": 603, "headRefName": "feature/x", "isCrossRepository": false,
         "mergeCommit": {"oid": on_main}},
    ])
    .to_string());
    let real = RealGit::new(
        repo.clone(),
        tmp.join("wt"),
        tmp.join("locks"),
        BaseRef {
            remote: Some("origin".to_string()),
            branch: "main".to_string(),
        },
    );
    let open: HashSet<String> = [
        "t-cc905273",
        "t-7956db8a-s2",
        "t-7956db8a-s3",
        "t-fork",
        "t-unreachable",
        "t-unmerged",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let found = real.landed_claims_with(&open, &gh);

    assert!(found.warnings.is_empty(), "{:?}", found.warnings);
    let mut got: Vec<(String, LandedSource, Option<u64>)> = found
        .claims
        .iter()
        .map(|c| (c.task_id.clone(), c.source, c.pr_number))
        .collect();
    got.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        got,
        vec![
            ("t-7956db8a-s2".to_string(), LandedSource::Trailer, None),
            ("t-7956db8a-s3".to_string(), LandedSource::Trailer, None),
            ("t-cc905273".to_string(), LandedSource::Branch, Some(594)),
        ]
    );
    assert!(found.claims.iter().all(|c| c.commit == on_main));
}

#[test]
fn nothing_open_costs_nothing() {
    struct NoGh;
    impl CommandRunner for NoGh {
        fn run(&self, _: &str, _: &[&str], _: &Path) -> io::Result<CommandOutput> {
            panic!("gh must not run when no task is open");
        }
    }
    let real = RealGit::new(
        PathBuf::from("/nonexistent"),
        PathBuf::from("/nonexistent/wt"),
        PathBuf::from("/nonexistent/locks"),
        BaseRef {
            remote: Some("origin".to_string()),
            branch: "main".to_string(),
        },
    );
    let found = real.landed_claims_with(&HashSet::new(), &NoGh);
    assert!(found.claims.is_empty() && found.warnings.is_empty());
}

#[test]
fn a_task_branch_naming_another_task_is_found() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp = fs::canonicalize(tmp.path()).unwrap();
    let (repo, _, _) = setup(&tmp);
    git(&repo, &["checkout", "-q", "-b", "aaf/t-a", "origin/main"]);
    fs::write(repo.join("d"), "d\n").unwrap();
    git(&repo, &["add", "d"]);
    git(
        &repo,
        &[
            "commit",
            "-qm",
            "feat: a\n\nAAF-Task: t-a, t-b\naaf-task: t-c\n",
        ],
    );
    let real = RealGit::new(
        repo.clone(),
        tmp.join("wt"),
        tmp.join("locks"),
        BaseRef {
            remote: Some("origin".to_string()),
            branch: "main".to_string(),
        },
    );
    let wt = aaf_engine::git::TaskWorktree {
        path: repo.clone(),
        branch: "aaf/t-a".to_string(),
    };
    // Commits already on the base (the setup's AAF-Task lines) do not count.
    assert_eq!(
        real.foreign_task_trailers_impl(&wt, "t-a").unwrap(),
        vec!["t-b".to_string(), "t-c".to_string()]
    );
}

#[test]
fn a_remote_that_is_not_github_is_not_asked_for_pull_requests() {
    struct NoGh;
    impl CommandRunner for NoGh {
        fn run(&self, _: &str, _: &[&str], _: &Path) -> io::Result<CommandOutput> {
            panic!("gh must not run for a non-GitHub remote");
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let tmp = fs::canonicalize(tmp.path()).unwrap();
    let (repo, _, _) = setup(&tmp);
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            tmp.join("plain.git").to_str().unwrap(),
        ],
    );
    let real = RealGit::new(
        repo.clone(),
        tmp.join("wt"),
        tmp.join("locks"),
        BaseRef {
            remote: Some("origin".to_string()),
            branch: "main".to_string(),
        },
    );
    let open: HashSet<String> = ["t-7956db8a-s2".to_string()].into_iter().collect();
    let found = real.landed_claims_with(&open, &NoGh);
    assert!(found.warnings.is_empty(), "{:?}", found.warnings);
    assert_eq!(found.claims.len(), 1, "the trailer still counts");
}
