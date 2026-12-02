#![allow(clippy::unwrap_used, clippy::expect_used)]
//! R21 (claude): bwrap protected a worktree host file only when it existed at
//! start, so `.codex/hooks.json` or `.claude/settings.local.json` could be
//! created during the run while Seatbelt denies creating them.

use aaf_engine::executors::linux_sandbox::build_bwrap_args;
use aaf_engine::executors::sandbox::SandboxPaths;

fn argv_for(wt: &std::path::Path) -> Vec<String> {
    let wt_s = wt.to_string_lossy().into_owned();
    let paths = SandboxPaths {
        writable: vec![wt_s.clone()],
        worktree: Some(wt_s),
        ..SandboxPaths::default()
    };
    build_bwrap_args(&paths, "/bin/true", &[]).unwrap()
}

fn has(argv: &[String], window: &[&str]) -> bool {
    argv.windows(window.len())
        .any(|w| w.iter().zip(window).all(|(a, b)| a == b))
}

#[test]
fn a_missing_host_dir_is_sealed_as_an_empty_read_only_mount() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().canonicalize().unwrap().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let argv = argv_for(&wt);
    let codex = wt.join(".codex").to_string_lossy().into_owned();
    assert!(
        has(&argv, &["--tmpfs", &codex, "--remount-ro", &codex]),
        "{argv:?}"
    );
}

#[test]
fn an_existing_host_dir_with_a_missing_file_is_bound_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().canonicalize().unwrap().join("wt");
    std::fs::create_dir_all(wt.join(".claude")).unwrap();
    let argv = argv_for(&wt);
    let claude = wt.join(".claude").to_string_lossy().into_owned();
    assert!(has(&argv, &["--ro-bind", &claude, &claude]), "{argv:?}");
}

#[test]
fn the_autofactory_dir_stays_writable_when_its_files_are_missing() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().canonicalize().unwrap().join("wt");
    std::fs::create_dir_all(wt.join(".autofactory")).unwrap();
    let argv = argv_for(&wt);
    let af = wt.join(".autofactory").to_string_lossy().into_owned();
    assert!(!has(&argv, &["--ro-bind", &af, &af]), "{argv:?}");
    assert!(!has(&argv, &["--tmpfs", &af]), "{argv:?}");
}

/// R22 (agy P1): a dangling symlink at a host file path was taken as
/// existing and then skipped because it does not resolve, leaving its host
/// dir writable (the link can be replaced, or its target created).
#[cfg(unix)]
#[test]
fn a_dangling_symlink_at_a_host_file_binds_its_dir_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().canonicalize().unwrap().join("wt");
    std::fs::create_dir_all(wt.join(".codex")).unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("nowhere.json"),
        wt.join(".codex/hooks.json"),
    )
    .unwrap();
    let argv = argv_for(&wt);
    let codex = wt.join(".codex").to_string_lossy().into_owned();
    assert!(has(&argv, &["--ro-bind", &codex, &codex]), "{argv:?}");
}
