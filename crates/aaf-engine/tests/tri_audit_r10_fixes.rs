//! Regression tests for Round 10 (Tri-Audit R8 verified P1/P2 fixes):
//! 1. `plan_debate/schema.rs`: unclosed outer REVISE wrapper cannot leak nested
//!    CONVERGED object; stray quote in English preamble (`5"`) still parses final
//!    JSON; code fence rejects ambiguous schema objects before/after fence;
//!    linear scan with 200 KiB preamble + valid final JSON object finishes fast.
//! 2. `adjudicate.rs`: path-boundary suffix/prefix collision tests
//!    (`crates/foo/src/lib.rs`, `src/lib.rs.bak`, `mysrc/lib.rs`) + plain-prose
//!    `I1: CONCUR` fail-closed guard.
//! 3. `generic.rs`: multi-scope `auth.json` selects active OIDC entry by latest
//!    `create_time`.
//! 4. `macos_oauth_refresh`: injectable `preflight_grok_with_runner` tests
//!    network vs auth error classification, backoff kind preservation, lock
//!    recheck skipping duplicate refresh, and hardened Seatbelt denies
//!    (`Keychains`, `.codex`, `hooks`, `marketplace-cache`, `deny process-exec`).

use std::cell::Cell;
use std::fs;
use std::time::Instant;

use aaf_domain::pipeline::{IssueSeverity, ReviewIssue};
use aaf_domain::ports::InfraKind;
use aaf_engine::cross_audit::dual_verdict::{
    evaluate_adjudication, repair_downgraded_prior_concur,
};
use aaf_engine::executors::ExecEnv;
use aaf_engine::executors::generic::grok_auth_needs_refresh;
use aaf_engine::plan_debate::schema::validate_plan_critique;
use tempfile::TempDir;

const VALID_CONVERGED_CRITIQUE: &str = r#"{"checklist":[{"id":"PLAN-AC-1","pass":true,"evidence":"src/lib.rs:1"}],"resolved_from_previous":[],"issues":[],"verdict":"CONVERGED"}"#;

fn sample_issue(id: &str, location: &str, description: &str) -> ReviewIssue {
    ReviewIssue {
        id: id.to_string(),
        severity: IssueSeverity::P1,
        category: "correctness".to_string(),
        location: location.to_string(),
        description: description.to_string(),
        proposed_fix: "fix it".to_string(),
    }
}

#[test]
fn plan_critique_blocks_unclosed_outer_revise_allows_preamble_quote_and_checks_outside_fence() {
    // 1. Grok R8 P1: unclosed outer `{ "verdict": "REVISE", "hidden": { ...CONVERGED } }`
    // must fail closed instead of accepting the nested inner object.
    let unclosed_wrapper = format!(
        r#"Note {{ "verdict": "REVISE", "issues": [], "hidden": {VALID_CONVERGED_CRITIQUE}"#
    );
    assert!(validate_plan_critique(&unclosed_wrapper).is_err());

    // 2. Claude R8 P2-2: stray quote in English preamble (`Checked the 5" layout.`)
    // must NOT invert JSON string parity and must parse cleanly without repair.
    let stray_quote_preamble = format!("Checked the 5\" layout.\n{VALID_CONVERGED_CRITIQUE}");
    let ok = validate_plan_critique(&stray_quote_preamble).unwrap();
    assert_eq!(ok.checklist[0].id, "PLAN-AC-1");

    // 3. Claude R8 P2-3: unfenced REVISE before fenced CONVERGED (or after fence) is rejected.
    let prior_revise = r#"{"checklist":[{"id":"PLAN-AC-1","pass":false,"evidence":"src/lib.rs:1"}],"resolved_from_previous":[],"issues":[],"verdict":"REVISE"}"#;
    let fenced_bypass = format!("{prior_revise}\n```json\n{VALID_CONVERGED_CRITIQUE}\n```");
    assert!(validate_plan_critique(&fenced_bypass).is_err());
    let trailing_revise = format!("```json\n{VALID_CONVERGED_CRITIQUE}\n```\n{prior_revise}");
    assert!(validate_plan_critique(&trailing_revise).is_err());

    // 4. Claude R8 P2-1: 200 KiB preamble (many closed prose `{a}` pairs) + valid final JSON
    // exercises `collect_depth0_json_objects` in linear time and succeeds.
    let big_preamble = format!("Notes: {}{VALID_CONVERGED_CRITIQUE}", "{a}".repeat(60_000));
    let started = Instant::now();
    assert!(validate_plan_critique(&big_preamble).is_ok());
    assert!(started.elapsed().as_secs() < 5);
}

#[test]
fn adjudication_enforces_path_boundaries_and_plain_prose_issue_concur() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::create_dir_all(tmp.path().join("crates/foo/src")).unwrap();
    fs::write(tmp.path().join("src/lib.rs"), "pub fn root() {}\n").unwrap();
    fs::write(
        tmp.path().join("crates/foo/src/lib.rs"),
        "pub fn foo() {}\n",
    )
    .unwrap();
    fs::write(tmp.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();

    // Description names `crates/foo/src/lib.rs`: citing root `src/lib.rs:1` must NOT match!
    let iss = sample_issue(
        "I1",
        "src/other.rs:1",
        "must match guard in crates/foo/src/lib.rs",
    );
    let res_bad = evaluate_adjudication(
        r#"{"verdicts":[{"issue_id":"I1","decision":"REBUT","reason":"wrong file","evidence":"src/lib.rs:1"}]}"#,
        std::slice::from_ref(&iss),
        "",
        tmp.path(),
    );
    assert!(res_bad.dropped_p1_issues.is_empty());

    // Exact bounded path `crates/foo/src/lib.rs:1` DOES match.
    let res_good = evaluate_adjudication(
        r#"{"verdicts":[{"issue_id":"I1","decision":"REBUT","reason":"checked","evidence":"crates/foo/src/lib.rs:1"}]}"#,
        std::slice::from_ref(&iss),
        "",
        tmp.path(),
    );
    assert_eq!(res_good.dropped_p1_issues.len(), 1);

    // Claude R8 P2-5: plain prose `I1: CONCUR` triggers fail-closed guard.
    assert!(repair_downgraded_prior_concur(
        "I1: CONCUR - genuine bug",
        std::slice::from_ref(&iss),
        &res_good
    ));
}

#[test]
fn grok_auth_needs_refresh_selects_active_scope_by_latest_create_time() {
    let tmp = TempDir::new().unwrap();
    let now = 1_796_085_000i64; // 2026-12-01T00:30:00Z
    let active_expired = tmp.path().join("active_expired.json");
    fs::write(
        &active_expired,
        r#"{
          "https://auth.x.ai::older-fresh": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_old",
            "create_time": "2026-11-01T00:00:00Z",
            "expires_at": "2026-12-02T00:00:00Z"
          },
          "https://auth.x.ai::newer-active-expired": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_new",
            "create_time": "2026-11-30T18:00:00Z",
            "expires_at": "2026-12-01T00:00:00Z"
          }
        }"#,
    )
    .unwrap();
    assert!(grok_auth_needs_refresh(&active_expired, now, 900));
}

#[cfg(target_os = "macos")]
#[test]
fn grok_preflight_preserves_network_vs_auth_kind_across_backoff_and_hardens_seatbelt() {
    use aaf_engine::executors::macos_oauth_refresh::{
        host_grok_refresh_profile_for_bin, preflight_grok_with_runner,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let empty_cwd = data_dir.join("oauth-refresh-tmp/r-10");
    let grok_dir = home.join(".grok");
    fs::create_dir_all(&empty_cwd).unwrap();
    fs::create_dir_all(&grok_dir).unwrap();
    fs::create_dir_all(home.join(".claude-work")).unwrap();

    let auth_path = grok_dir.join("auth.json");
    let expired_json = r#"{
      "https://auth.x.ai::s1": {
        "auth_mode": "Oidc",
        "refresh_token": "rt",
        "create_time": "2026-11-30T18:00:00Z",
        "expires_at": "2026-12-01T00:00:00Z"
      }
    }"#;
    fs::write(&auth_path, expired_json).unwrap();

    let env = ExecEnv {
        home: Some(home.to_string_lossy().into_owned()),
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let now = Cell::new(1_796_085_000i64); // 2026-12-01T00:30:00Z (expired by 30m)
    let calls = Cell::new(0u32);

    // 1. Transient network error returns InfraKind::Network (NOT Auth) and caches ErrNet backoff.
    let err1 = preflight_grok_with_runner(&grok_dir, &env, &|| now.get(), || {
        calls.set(calls.get() + 1);
        Err(InfraKind::Network)
    })
    .unwrap_err();
    assert_eq!(err1.kind, InfraKind::Network);
    assert_eq!(calls.get(), 1);

    // 2. Second call within backoff window skips runner and preserves InfraKind::Network.
    now.set(now.get() + 10);
    let err2 = preflight_grok_with_runner(&grok_dir, &env, &|| now.get(), || {
        calls.set(calls.get() + 1);
        Err(InfraKind::Auth)
    })
    .unwrap_err();
    assert_eq!(err2.kind, InfraKind::Network);
    assert_eq!(calls.get(), 1);

    // 3. After backoff expires, a real Auth failure returns InfraKind::Auth and caches ErrAuth.
    now.set(now.get() + 400);
    let err3 = preflight_grok_with_runner(&grok_dir, &env, &|| now.get(), || {
        calls.set(calls.get() + 1);
        Err(InfraKind::Auth)
    })
    .unwrap_err();
    assert_eq!(err3.kind, InfraKind::Auth);
    assert_eq!(calls.get(), 2);

    // 4. Subsequent call during Auth backoff preserves InfraKind::Auth without re-running.
    now.set(now.get() + 10);
    let err4 = preflight_grok_with_runner(&grok_dir, &env, &|| now.get(), || {
        calls.set(calls.get() + 1);
        Ok(())
    })
    .unwrap_err();
    assert_eq!(err4.kind, InfraKind::Auth);
    assert_eq!(calls.get(), 2);

    // 5. After backoff, when refresh updates auth.json to fresh expiry, preflight succeeds.
    now.set(now.get() + 400);
    preflight_grok_with_runner(&grok_dir, &env, &|| now.get(), || {
        calls.set(calls.get() + 1);
        fs::write(
            &auth_path,
            r#"{
              "https://auth.x.ai::s1": {
                "auth_mode": "Oidc",
                "refresh_token": "rt",
                "create_time": "2026-12-01T00:40:00Z",
                "expires_at": "2026-12-01T06:40:00Z"
              }
            }"#,
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(calls.get(), 3);

    // 6. Hardened Seatbelt profile denies Keychains, .codex, .claude-work, hooks,
    // marketplace-cache, and process-exec except the validated binary.
    let fake_bin = tmp.path().join("bin_grok");
    fs::write(&fake_bin, "#!/bin/sh\n").unwrap();
    let profile = host_grok_refresh_profile_for_bin(
        &fake_bin,
        &env,
        &home,
        "/tmp/task",
        &empty_cwd,
        &grok_dir,
    )
    .unwrap();
    assert!(profile.contains("(deny process-exec)"));
    assert!(profile.contains("(allow process-exec (literal "));
    assert!(profile.contains("Library/Keychains"));
    assert!(profile.contains(".codex"));
    assert!(profile.contains(".claude-work"));
    assert!(profile.contains("marketplace-cache"));
    assert!(profile.contains("/hooks\")"));
}

/// Live on GeelyEx2 (b153): the refresh ping exited 0 but left auth.json
/// expired, which means the refresh token itself no longer works. That was
/// reported as a network failure ("fix the network, proxy or DNS"); it is a
/// login failure, so the account can be switched or `grok login` asked for.
#[cfg(target_os = "macos")]
#[test]
fn grok_refresh_ping_that_leaves_the_token_expired_is_an_auth_failure() {
    use aaf_engine::executors::macos_oauth_refresh::preflight_grok_with_runner;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let grok_dir = home.join(".grok");
    fs::create_dir_all(&grok_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(
        grok_dir.join("auth.json"),
        r#"{"https://auth.x.ai::s1":{"auth_mode":"Oidc","refresh_token":"rt",
            "create_time":"2026-11-30T18:00:00Z","expires_at":"2026-12-01T00:00:00Z"}}"#,
    )
    .unwrap();
    let env = ExecEnv {
        home: Some(home.to_string_lossy().into_owned()),
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let now = 1_796_085_000i64; // 30 minutes after expiry
    let err = preflight_grok_with_runner(&grok_dir, &env, &|| now, || Ok(()))
        .expect_err("an expired token after a clean ping cannot run");
    assert_eq!(err.kind, InfraKind::Auth, "{}", err.raw);
    assert!(err.raw.contains("grok login"), "{}", err.raw);
}

/// R19: the reactive post-run refresh had the same hole b155 closed in the
/// preflight: a clean ping that leaves the token expired was stamped as a
/// network failure, so the next preflight retried it as one.
#[cfg(target_os = "macos")]
#[test]
fn reactive_grok_refresh_that_leaves_the_token_expired_is_an_auth_failure() {
    use aaf_engine::executors::macos_oauth_refresh::{
        preflight_grok_with_runner, refresh_grok_now_with_runner,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let grok_dir = home.join(".grok");
    fs::create_dir_all(&grok_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(
        grok_dir.join("auth.json"),
        r#"{"https://auth.x.ai::s1":{"auth_mode":"Oidc","refresh_token":"rt",
            "create_time":"2026-11-30T18:00:00Z","expires_at":"2026-12-01T00:00:00Z"}}"#,
    )
    .unwrap();
    let env = ExecEnv {
        home: Some(home.to_string_lossy().into_owned()),
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let now = 1_796_085_000i64; // 30 minutes after expiry
    let recovered =
        refresh_grok_now_with_runner(&grok_dir, &env, Some("before-run"), &|| now, || Ok(()));
    assert!(!recovered);

    let err = preflight_grok_with_runner(&grok_dir, &env, &|| now + 1, || {
        panic!("the backoff of the failed refresh must hold")
    })
    .expect_err("an expired token cannot run");
    assert_eq!(err.kind, InfraKind::Auth, "{}", err.raw);
}
