#![allow(clippy::unwrap_used, clippy::expect_used)]
//! R20 (agy): under Seatbelt the task worktree was writable down to its hook
//! registrations (`.claude/settings.json`, `.agents/hooks.json`, …) while
//! bwrap kept them read-only. Both now close the same list.

use aaf_domain::ports::SandboxPolicy;
use aaf_engine::executors::sandbox::{SandboxPaths, WORKTREE_READ_ONLY, seatbelt_profile};

#[test]
fn the_worktree_hook_files_are_read_only_after_every_allow() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().canonicalize().unwrap().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let wt_s = wt.to_string_lossy().into_owned();
    let extra = SandboxPaths {
        writable: vec![wt_s.clone()],
        worktree: Some(wt_s),
        ..SandboxPaths::default()
    };
    let profile = seatbelt_profile(&SandboxPolicy::default(), &extra).unwrap();

    for rel in [
        ".claude/settings.json",
        ".agents/hooks.json",
        ".codex/hooks.json",
    ] {
        assert!(WORKTREE_READ_ONLY.contains(&rel), "{rel}");
        let rule = format!(
            "(deny file-write* (subpath \"{}\"))",
            wt.join(rel).display()
        );
        let at = profile
            .find(&rule)
            .unwrap_or_else(|| panic!("no rule for {rel} in:\n{profile}"));
        // SBPL applies the last matching rule: no allow covering the file
        // may follow (`file-write-data` on the worktree directory entry
        // itself does not reach below it).
        for later in profile[at..].lines().filter(|l| l.starts_with("(allow ")) {
            assert!(
                later.starts_with("(allow file-write-data (literal "),
                "{later}\n{profile}"
            );
        }
    }
}
