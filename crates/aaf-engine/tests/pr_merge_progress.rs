#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The factory's pr-merge landing reports what the merge of an opened PR
//! waits for.
//!
//! Live on GeelyEx2 2026-12-02 (t-e609177c-s1, PR #510): after the PR opened
//! the run printed nothing for ~40 min while it held the merge lock and
//! waited for the machine-wide Gradle pool, because the factory handed the
//! pr-merge path a progress sink that dropped every event (`&|_| {}`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aaf_engine::factory::{BaseRef, RealGit};
use aaf_engine::throttle::Progress;

#[test]
fn the_pr_merge_path_forwards_its_waits_to_the_run() {
    let seen: Arc<Mutex<Vec<(PathBuf, String)>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let git = RealGit::new(
        PathBuf::from("/repo"),
        PathBuf::from("/wt"),
        PathBuf::from("/data/locks"),
        BaseRef {
            remote: None,
            branch: "main".to_string(),
        },
    )
    .with_merge_progress(Box::new(move |tree: &Path, event: &Progress<'_>| {
        sink.lock()
            .unwrap()
            .push((tree.to_path_buf(), format!("{event:?}")));
    }));

    git.report_merge_progress(
        Path::new("/wt/t-1"),
        &Progress::WaitingForMergeLock {
            pr_number: 510,
            waited_secs: 30,
            timeout_secs: 1800,
        },
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the wait was dropped");
    assert_eq!(seen[0].0, PathBuf::from("/wt/t-1"));
    assert!(seen[0].1.contains("510"), "{}", seen[0].1);
}

/// R19: the adopt lane (`aaf board adopt`, where agents are sent since b157)
/// dropped its dry-run and merge waits the same way.
#[test]
fn the_adopt_lane_forwards_its_waits_to_the_run() {
    use aaf_engine::factory::AdoptEnv;
    use aaf_engine::git::SystemGh;

    let seen: Arc<Mutex<Vec<(PathBuf, String)>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let template = AdoptEnv::request_template(
        PathBuf::from("/repo"),
        PathBuf::from("/data"),
        "origin",
        None,
        true,
    );
    let env = AdoptEnv::new(Arc::new(SystemGh), template).with_progress(Box::new(
        move |tree: &Path, event: &Progress<'_>| {
            sink.lock()
                .unwrap()
                .push((tree.to_path_buf(), format!("{event:?}")));
        },
    ));

    env.report(
        "t-adopt",
        &Progress::WaitingForMergeLock {
            pr_number: 600,
            waited_secs: 10,
            timeout_secs: 60,
        },
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the wait was dropped");
    assert_eq!(seen[0].0, PathBuf::from("t-adopt"));
    assert!(seen[0].1.contains("600"), "{}", seen[0].1);
}
