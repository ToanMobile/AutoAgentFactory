#![allow(clippy::unwrap_used)]

//! Round 15 regression tests:
//! 1. Claude & Grok reactive OAuth refresh honor `Stamp::Noop` cooldown while
//!    still valid and bypass it immediately upon expiry.
//! 2. `is_absent_from_base_tree` / `classify_tier_for_repo` /
//!    `is_tier_s_lightweight_plan_for_repo` fail closed on case-only variants of
//!    tracked tests on case-insensitive filesystems (including locally deleted
//!    tracked tests and case-differing parent dirs).

use std::fs;
use std::path::Path;
use std::process::Command;

use aaf_domain::config::RepoConfig;
use aaf_domain::pipeline::{PlanContract, PlanFileChange, TaskTier};
use aaf_domain::task::{ImmutableSpec, Priority, Task};
use aaf_engine::factory::stage_router::{
    classify_tier_for_repo, is_tier_s_lightweight_plan_for_repo,
};

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn p2_plan(path: &str) -> PlanContract {
    PlanContract {
        summary: "Add option".to_string(),
        tier_assessment: "S".to_string(),
        tier_reasons: vec![],
        files_to_change: vec![
            PlanFileChange {
                path: "src/foo.js".to_string(),
                responsibility: "implement option".to_string(),
                risk: "low".to_string(),
                optional: false,
            },
            PlanFileChange {
                path: path.to_string(),
                responsibility: "add test".to_string(),
                risk: "low".to_string(),
                optional: false,
            },
        ],
        invariants_and_edge_cases: vec![],
        red_green_tests: vec![],
        open_questions: vec![],
        dispositions: vec![],
    }
}

#[test]
fn case_variant_tracked_test_stays_high_risk_even_when_deleted_locally() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    run_git(repo, &["init", "-b", "main"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    run_git(repo, &["config", "user.name", "Test"]);
    run_git(repo, &["config", "core.ignorecase", "true"]);

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("test")).unwrap();
    fs::create_dir_all(repo.join("Tests")).unwrap();
    fs::write(repo.join("src/foo.js"), "export const x = 1;\n").unwrap();
    fs::write(repo.join("test/tracked.test.js"), "// tracked\n").unwrap();
    fs::write(repo.join("Tests/nested.test.js"), "// nested\n").unwrap();
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "init"]);

    let cfg = RepoConfig::default();
    let spec = ImmutableSpec {
        description: "Add small option".to_string(),
        acceptance: vec!["unit test passes".to_string()],
    };
    let task = Task::new_root(
        "t-r15-case",
        repo.to_string_lossy(),
        "Add flag",
        spec,
        Priority::P2,
        1,
    );

    // 1. While tracked test exists on disk, a case-only variant MUST stay high-risk.
    let plan_variant = p2_plan("test/Tracked.test.js");
    assert!(
        !is_tier_s_lightweight_plan_for_repo(&task, Some(&plan_variant), &cfg, Some(repo)),
        "case variant of existing tracked test must NOT route to Tier-S lightweight"
    );
    assert_eq!(
        classify_tier_for_repo(&task, Some(&plan_variant), &cfg, Some(repo)),
        TaskTier::L
    );

    // 2. Even after local deletion of the tracked tests, base-tree check MUST still
    // catch both filename-case and parent-dir-case collisions.
    fs::remove_file(repo.join("test/tracked.test.js")).unwrap();
    fs::remove_file(repo.join("Tests/nested.test.js")).unwrap();

    assert!(
        !is_tier_s_lightweight_plan_for_repo(&task, Some(&plan_variant), &cfg, Some(repo)),
        "deleted tracked test case variant must stay high-risk"
    );
    assert_eq!(
        classify_tier_for_repo(&task, Some(&plan_variant), &cfg, Some(repo)),
        TaskTier::L
    );

    let plan_dir_case = p2_plan("tests/Nested.test.js");
    assert!(
        !is_tier_s_lightweight_plan_for_repo(&task, Some(&plan_dir_case), &cfg, Some(repo)),
        "parent-directory case variant of deleted tracked test must stay high-risk"
    );
    assert_eq!(
        classify_tier_for_repo(&task, Some(&plan_dir_case), &cfg, Some(repo)),
        TaskTier::L
    );

    // 3. A genuinely brand-new test file remains Tier-S lightweight / TaskTier::M.
    let plan_new = p2_plan("test/brand_new.test.js");
    assert!(is_tier_s_lightweight_plan_for_repo(
        &task,
        Some(&plan_new),
        &cfg,
        Some(repo)
    ));
    assert_eq!(
        classify_tier_for_repo(&task, Some(&plan_new), &cfg, Some(repo)),
        TaskTier::M
    );
}

#[test]
fn non_ascii_tracked_test_deleted_locally_stays_high_risk() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    run_git(repo, &["init", "-b", "main"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    run_git(repo, &["config", "user.name", "Test"]);
    run_git(repo, &["config", "core.ignorecase", "true"]);

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("Tests")).unwrap();
    fs::create_dir_all(repo.join("T\u{00eb}st")).unwrap();
    fs::write(repo.join("src/foo.js"), "export const x = 1;\n").unwrap();
    // NFC tracked non-ASCII files (Latin-1, Latin Extended-A, NFC dir, unmapped kana).
    fs::write(repo.join("Tests/caf\u{00e9}_test.rs"), "// tracked\n").unwrap();
    fs::write(repo.join("T\u{00eb}st/a_test.rs"), "// tracked dir\n").unwrap();
    fs::write(
        repo.join("Tests/\u{0119}_test.rs"),
        "// Latin Ext-A e-ogonek\n",
    )
    .unwrap();
    fs::write(
        repo.join("Tests/\u{015f}_test.rs"),
        "// Latin Ext-A s-cedilla\n",
    )
    .unwrap();
    fs::write(repo.join("Tests/\u{304c}_test.rs"), "// Japanese kana ga\n").unwrap();
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "init"]);

    // Delete locally so only the git base tree holds the tracked non-ASCII files.
    fs::remove_file(repo.join("Tests/caf\u{00e9}_test.rs")).unwrap();
    fs::remove_file(repo.join("T\u{00eb}st/a_test.rs")).unwrap();
    fs::remove_file(repo.join("Tests/\u{0119}_test.rs")).unwrap();
    fs::remove_file(repo.join("Tests/\u{015f}_test.rs")).unwrap();
    fs::remove_file(repo.join("Tests/\u{304c}_test.rs")).unwrap();

    let cfg = RepoConfig::default();
    let spec = ImmutableSpec {
        description: "Update feature".to_string(),
        acceptance: vec!["unit test passes".to_string()],
    };
    let task = Task::new_root(
        "t-r16-unicode",
        repo.to_string_lossy(),
        "Add flag",
        spec,
        Priority::P2,
        1,
    );

    for candidate in [
        "Tests/caf\u{00e9}_test.rs",
        "tests/CAF\u{00c9}_test.rs",
        "tests/cafe\u{0301}_test.rs",
        // NFD & uppercase parent directory variants must ALSO fail closed!
        "Te\u{0308}st/a_test.rs",
        "T\u{00cb}ST/A_test.rs",
        "t\u{00eb}st/a_test.rs",
        // Latin Extended-A NFC/NFD variants (ę, ş) must match canonically!
        "tests/\u{0119}_test.rs",
        "tests/e\u{0328}_test.rs",
        "tests/\u{015f}_test.rs",
        "tests/s\u{0327}_test.rs",
        // Unmapped scripts (Japanese kana dakuten) must fail closed!
        "tests/\u{304c}_test.rs",
        "tests/\u{304b}\u{3099}_test.rs",
    ] {
        let plan = p2_plan(candidate);
        assert!(
            !is_tier_s_lightweight_plan_for_repo(&task, Some(&plan), &cfg, Some(repo)),
            "deleted tracked non-ASCII test candidate `{candidate}` must stay high-risk"
        );
        assert_eq!(
            classify_tier_for_repo(&task, Some(&plan), &cfg, Some(repo)),
            TaskTier::L,
            "candidate `{candidate}` must classify as TaskTier::L"
        );
    }

    // A genuinely brand-new ASCII test stays Tier-S lightweight even when the
    // base tree contains unmapped non-ASCII files.
    let brand_new = p2_plan("tests/brand_new_test.rs");
    assert!(
        is_tier_s_lightweight_plan_for_repo(&task, Some(&brand_new), &cfg, Some(repo)),
        "unrelated new ASCII test must stay Tier-S lightweight"
    );
    assert_eq!(
        classify_tier_for_repo(&task, Some(&brand_new), &cfg, Some(repo)),
        TaskTier::M
    );

    // And in a repo with only covered Latin non-ASCII files, an unrelated
    // non-ASCII sibling in the same directory stays Tier-S lightweight (no false Tier-L).
    let tmp2 = tempfile::tempdir().unwrap();
    let repo2 = tmp2.path();
    run_git(repo2, &["init", "-b", "main"]);
    run_git(repo2, &["config", "user.email", "test@example.com"]);
    run_git(repo2, &["config", "user.name", "Test"]);
    run_git(repo2, &["config", "core.ignorecase", "true"]);
    fs::create_dir_all(repo2.join("Tests")).unwrap();
    fs::write(repo2.join("Tests/caf\u{00e9}_test.rs"), "// tracked\n").unwrap();
    run_git(repo2, &["add", "."]);
    run_git(repo2, &["commit", "-m", "init"]);
    let naive_sibling = p2_plan("Tests/na\u{00ef}ve_test.rs");
    assert!(
        is_tier_s_lightweight_plan_for_repo(&task, Some(&naive_sibling), &cfg, Some(repo2)),
        "unrelated covered non-ASCII sibling must stay Tier-S lightweight"
    );
    assert_eq!(
        classify_tier_for_repo(&task, Some(&naive_sibling), &cfg, Some(repo2)),
        TaskTier::M
    );
}

#[cfg(target_os = "macos")]
#[test]
fn reactive_claude_refresh_honors_noop_cooldown_and_bypasses_on_expiry() {
    use aaf_engine::executors::ExecEnv;
    use aaf_engine::executors::macos_oauth_refresh::refresh_claude_now_with_usage_runner;
    use std::cell::Cell;

    let tmp = tempfile::tempdir().unwrap();
    let env = ExecEnv {
        data_dir: Some(tmp.path().join("data").to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let now_ms = Cell::new(1_000_000_000_i64);
    let exp_ms = now_ms.get() + 60_000; // still valid, inside 4-min lead window
    let pings = Cell::new(0u32);

    // Call 1: runs ping, token stays valid without advancing -> writes Stamp::Noop
    let (r1, tok1) = refresh_claude_now_with_usage_runner(
        "svc-r15-noop",
        &env,
        Some(exp_ms),
        &|| now_ms.get(),
        || Some((exp_ms, true)),
        || {
            pings.set(pings.get() + 1);
            (true, (21, 6))
        },
    );
    assert!(!r1);
    assert_eq!(tok1, (21, 6));
    assert_eq!(pings.get(), 1);

    // Call 2 (10s later, still valid): Stamp::Noop cooldown suppresses duplicate billed ping
    now_ms.set(now_ms.get() + 10_000);
    let (r2, tok2) = refresh_claude_now_with_usage_runner(
        "svc-r15-noop",
        &env,
        Some(exp_ms),
        &|| now_ms.get(),
        || Some((exp_ms, true)),
        || {
            pings.set(pings.get() + 1);
            (true, (99, 99))
        },
    );
    assert!(!r2);
    assert_eq!(tok2, (0, 0));
    assert_eq!(
        pings.get(),
        1,
        "reactive call must honor Stamp::Noop cooldown"
    );

    // Call 3 (token now expired, still inside 120s window): bypasses Stamp::Noop immediately
    now_ms.set(exp_ms + 1_000);
    let refreshed_exp = exp_ms + 3_600_000;
    let first_read = Cell::new(true);
    let (r3, tok3) = refresh_claude_now_with_usage_runner(
        "svc-r15-noop",
        &env,
        Some(exp_ms),
        &|| now_ms.get(),
        || {
            if first_read.replace(false) {
                Some((exp_ms, true))
            } else {
                Some((refreshed_exp, true))
            }
        },
        || {
            pings.set(pings.get() + 1);
            (true, (15, 4))
        },
    );
    assert!(r3);
    assert_eq!(tok3, (15, 4));
    assert_eq!(
        pings.get(),
        2,
        "expired token must bypass Stamp::Noop cooldown"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn reactive_grok_refresh_honors_noop_cooldown_and_bypasses_on_expiry() {
    use aaf_engine::executors::ExecEnv;
    use aaf_engine::executors::macos_oauth_refresh::refresh_grok_now_with_runner;
    use sha2::{Digest, Sha256};
    use std::cell::Cell;
    use std::fmt::Write as _;

    let tmp = tempfile::tempdir().unwrap();
    let grok_dir = tmp.path().join(".grok");
    fs::create_dir_all(&grok_dir).unwrap();
    // 2026-12-02T00:00:00Z == 1_796_169_600
    let now = Cell::new(1_796_169_600_i64);
    let auth_path = grok_dir.join("auth.json");
    fs::write(
        &auth_path,
        r#"{"default":{"auth_mode":"oidc","refresh_token":"rt1","expires_at":"2026-12-02T00:01:00Z"}}"#,
    )
    .unwrap();
    let env = ExecEnv {
        data_dir: Some(tmp.path().join("data").to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let pings = Cell::new(0u32);
    let digest = Sha256::digest(fs::read(&auth_path).unwrap());
    let mut fp = String::with_capacity(64);
    for b in digest {
        let _ = write!(fp, "{b:02x}");
    }

    // Call 1: ping succeeds without changing still-valid auth.json -> Stamp::Noop
    let r1 = refresh_grok_now_with_runner(&grok_dir, &env, Some(&fp), &|| now.get(), || {
        pings.set(pings.get() + 1);
        Ok(())
    });
    assert!(!r1);
    assert_eq!(pings.get(), 1);

    // Call 2 (10s later, still valid): Stamp::Noop suppresses duplicate ping
    now.set(now.get() + 10);
    let r2 = refresh_grok_now_with_runner(&grok_dir, &env, Some(&fp), &|| now.get(), || {
        pings.set(pings.get() + 1);
        Ok(())
    });
    assert!(!r2);
    assert_eq!(
        pings.get(),
        1,
        "grok reactive must honor Stamp::Noop cooldown"
    );

    // Call 3 (expired, 65s past t0, still inside 120s Noop window): bypasses Stamp::Noop and refreshes
    now.set(1_796_169_665_i64);
    let r3 = refresh_grok_now_with_runner(&grok_dir, &env, Some(&fp), &|| now.get(), || {
        pings.set(pings.get() + 1);
        fs::write(
            &auth_path,
            r#"{"default":{"auth_mode":"oidc","refresh_token":"rt2","expires_at":"2026-12-02T06:00:00Z"}}"#,
        )
        .unwrap();
        Ok(())
    });
    assert!(r3);
    assert_eq!(pings.get(), 2, "expired grok auth must bypass Stamp::Noop");
}
