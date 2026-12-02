//! After a PR merge the checked-out local base is fast-forwarded unless it
//! has tracked changes. R19: an untracked file in the primary checkout (the
//! `.agents/hooks.json` guard `aaf run` installs since b156) made every
//! repository look dirty, so the local base was never fast-forwarded.

use std::fs;
use std::path::Path;
use std::process::Command;

use super::pr_merge_support::sync_checked_out_local_base;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_untracked_file_does_not_stop_the_local_fast_forward() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    let other = tmp.path().join("other");
    fs::create_dir_all(&repo).unwrap();
    git(
        tmp.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "a"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    git(
        tmp.path(),
        &["clone", "-q", remote.to_str().unwrap(), "other"],
    );
    fs::write(other.join("b.txt"), "b\n").unwrap();
    git(&other, &["add", "b.txt"]);
    git(&other, &["commit", "-qm", "b"]);
    git(&other, &["push", "-q", "origin", "main"]);
    // The guard AAF installs, untracked.
    fs::create_dir_all(repo.join(".agents")).unwrap();
    fs::write(repo.join(".agents/hooks.json"), "{}\n").unwrap();

    let note = sync_checked_out_local_base(&repo, "origin", "main");

    assert!(note.starts_with("fast-forwarded"), "{note}");
    assert!(repo.join("b.txt").is_file(), "{note}");
}

#[test]
fn a_tracked_change_still_stops_it() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(
        tmp.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "a"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    fs::write(repo.join("a.txt"), "edited\n").unwrap();

    let note = sync_checked_out_local_base(&repo, "origin", "main");

    assert!(note.contains("uncommitted changes"), "{note}");
}
