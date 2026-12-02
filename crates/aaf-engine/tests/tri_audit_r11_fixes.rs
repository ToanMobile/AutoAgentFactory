//! Regression tests for Round 11 (Tri-Audit R9 verified P1/P2 fixes + Grok
//! streaming-json token metering):
//! 1. `adjudicate.rs`: non-ASCII UTF-8 paths (`ứng/a.rs.`) never panic in
//!    `contains_path_bounded`; trailing sentence-ending `.` accepts valid
//!    rebuttals (`src/b/helper.rs.`), while `.bak`, `mysrc/...`, and
//!    `crates/foo/src/...` collisions remain rejected.
//! 2. `plan_debate/schema.rs`: malformed earlier `REVISE` object
//!    (`{"verdict":"REVISE",}`) fails closed (both bare and outside fence),
//!    while triple backticks inside JSON strings (`proposed_fix`) parse cleanly
//!    for both fenced and preamble+bare JSON replies.
//! 3. `macos_oauth_refresh/grok.rs`: table-driven `classify_grok_refresh_output`
//!    tests; exit-0 on a still-valid near-expiry token does NOT write an `ErrNet`
//!    stamp; `ErrNet` backoff expires in 15s (shorter than quick retries) while
//!    `ErrAuth` keeps 300s backoff; reactive `refresh_grok_now_with_runner`
//!    recovers mid-turn expiry once `auth.json` changes and becomes valid.
//! 4. Live macOS `sandbox-exec` verification proving the generated Grok refresh
//!    profile actually denies reading `~/.ssh/id_test` and denies executing
//!    `/bin/echo` (`EPERM`) while allowing the validated binary.
//! 5. `GenericRunner`: built-in `grok` uses `--output-format streaming-json`,
//!    `reports_tokens() == true`, extracts real `tokens_in`/`tokens_out` and
//!    strips multi-turn tool preamble from `final_text`.

use std::cell::Cell;
use std::fs;
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt as _;
#[cfg(target_os = "macos")]
use std::process::Command;

use aaf_domain::config::RunConfig;
use aaf_domain::pipeline::{IssueSeverity, ReviewIssue};
use aaf_domain::ports::{AgentRequest, InfraKind, SandboxPolicy};
use aaf_engine::cross_audit::dual_verdict::evaluate_adjudication;
use aaf_engine::executors::{ExecEnv, build_runner_with};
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
fn adjudication_handles_non_ascii_paths_trailing_period_and_rejects_collisions() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("ứng")).unwrap();
    fs::create_dir_all(tmp.path().join("src/b")).unwrap();
    fs::create_dir_all(tmp.path().join("mysrc/b")).unwrap();
    fs::create_dir_all(tmp.path().join("crates/foo/src/b")).unwrap();
    fs::write(tmp.path().join("ứng/a.rs"), "pub fn non_ascii() {}\n").unwrap();
    fs::write(tmp.path().join("src/b/helper.rs"), "pub fn helper() {}\n").unwrap();
    fs::write(tmp.path().join("src/b/helper.rs.bak"), "backup\n").unwrap();
    fs::write(tmp.path().join("mysrc/b/helper.rs"), "other\n").unwrap();
    fs::write(tmp.path().join("crates/foo/src/b/helper.rs"), "nested\n").unwrap();
    fs::write(tmp.path().join("src/other.rs"), "pub fn other() {}\n").unwrap();

    // 1. Claude R9 P1: non-ASCII path with trailing punctuation MUST NOT panic
    // even when file doesn't exist, and MUST accept valid rebuttal when it does.
    let missing_non_ascii = sample_issue(
        "I1",
        "src/other.rs:1",
        "Missing guard in ứng/missing.rs. Please verify.",
    );
    let rebut_missing =
        r#"{"verdicts":[{"issue_id":"I1","decision":"REBUT","evidence":"ứng/missing.rs:1"}]}"#;
    let res_missing = evaluate_adjudication(rebut_missing, &[missing_non_ascii], "", tmp.path());
    assert_eq!(res_missing.surviving_issues.len(), 1);
    assert!(res_missing.dropped_p1_issues.is_empty());

    let real_non_ascii = sample_issue("I1", "src/other.rs:1", "Missing guard in ứng/a.rs.");
    let rebut_non_ascii =
        r#"{"verdicts":[{"issue_id":"I1","decision":"REBUT","evidence":"ứng/a.rs:1"}]}"#;
    let res_non_ascii = evaluate_adjudication(rebut_non_ascii, &[real_non_ascii], "", tmp.path());
    assert!(res_non_ascii.surviving_issues.is_empty());
    assert_eq!(res_non_ascii.dropped_p1_issues.len(), 1);

    // 2. Claude R9 P2: sentence-ending period accepts valid rebuttal (`src/b/helper.rs.`).
    let trailing_dot = sample_issue(
        "I2",
        "src/other.rs:1",
        "Guard is checked in src/b/helper.rs.",
    );
    let rebut_helper =
        r#"{"verdicts":[{"issue_id":"I2","decision":"REBUT","evidence":"src/b/helper.rs:1"}]}"#;
    let res_dot = evaluate_adjudication(rebut_helper, &[trailing_dot], "", tmp.path());
    assert!(res_dot.surviving_issues.is_empty());
    assert_eq!(res_dot.dropped_p1_issues.len(), 1);

    // 3. `.bak`, `mysrc/...`, `crates/foo/...`, and non-ASCII prefix/suffix/combining-mark
    // collisions remain rejected (fixes Claude & Grok R10 P2).
    fs::create_dir_all(tmp.path().join("ng")).unwrap();
    fs::write(tmp.path().join("ng/a.rs"), "pub fn suffix() {}\n").unwrap();
    let non_ascii_suffix_iss = sample_issue("I3a", "src/other.rs:1", "Missing guard in ứng/a.rs.");
    let rebut_suffix =
        r#"{"verdicts":[{"issue_id":"I3a","decision":"REBUT","evidence":"ng/a.rs:1"}]}"#;
    let res_suffix = evaluate_adjudication(rebut_suffix, &[non_ascii_suffix_iss], "", tmp.path());
    assert_eq!(res_suffix.surviving_issues.len(), 1);

    for desc in [
        "Guard lives in src/b/helper.rs.bak only",
        "Guard lives in mysrc/b/helper.rs only",
        "Guard lives in crates/foo/src/b/helper.rs only",
        "Guard lives in ơsrc/b/helper.rs only",
        "Guard lives in src/b/helper.rsư only",
        "Guard lives in src/b/helper.rs\u{0301} only",
        "Guard lives in src/b/helper.rs\u{3099} only",
        "Guard lives in src/b/helper.rs\u{0483} only",
        "Guard lives in src/b/helper.rs\u{FE0F} only",
        "Guard lives in src/b/helper.rs\u{00AD} only",
        "Guard lives in src/b/helper.rs\u{200B} only",
        "Guard lives in src/b/helper.rs\u{09CD} only",
        "Guard lives in src/b/helper.rs\u{0A4D} only",
        "Guard lives in src/b/helper.rs\u{0BCD} only",
        "Guard lives in src/b/helper.rs\u{0D4D} only",
        "Guard lives in src/b/helper.rs\u{2066} only",
        "Guard lives in src/b/helper.rs\u{2067} only",
        "Guard lives in src/b/helper.rs\u{2068} only",
        "Guard lives in src/b/helper.rs\u{2069} only",
    ] {
        let iss = sample_issue("I3", "src/other.rs:1", desc);
        let rebut =
            r#"{"verdicts":[{"issue_id":"I3","decision":"REBUT","evidence":"src/b/helper.rs:1"}]}"#;
        let res = evaluate_adjudication(rebut, &[iss], "", tmp.path());
        assert_eq!(
            res.surviving_issues.len(),
            1,
            "collision must fail closed for desc={desc:?}"
        );
        assert!(res.dropped_p1_issues.is_empty());
    }

    // Valid prose delimiters around the exact path still allow grounded rebuttals.
    for valid_desc in [
        "Guard lives in (src/b/helper.rs) already",
        "Guard lives in `src/b/helper.rs` already",
        "Guard lives in “src/b/helper.rs” already",
        "Guard lives in src/b/helper.rs — verified",
    ] {
        let iss = sample_issue("I4", "src/other.rs:1", valid_desc);
        let rebut =
            r#"{"verdicts":[{"issue_id":"I4","decision":"REBUT","evidence":"src/b/helper.rs:1"}]}"#;
        let res = evaluate_adjudication(rebut, &[iss], "", tmp.path());
        assert!(
            res.surviving_issues.is_empty(),
            "valid delimiter must allow rebuttal for {valid_desc:?}"
        );
        assert_eq!(res.dropped_p1_issues.len(), 1);
    }
}

#[test]
fn plan_critique_rejects_malformed_earlier_revise_and_allows_backticks_in_strings() {
    // 1. Claude R9 P2: malformed trailing-comma REVISE before valid CONVERGED
    // must fail closed (both bare and before a fenced JSON block).
    let malformed_bare = format!(r#"{{"verdict":"REVISE",}} {VALID_CONVERGED_CRITIQUE}"#);
    assert!(validate_plan_critique(&malformed_bare).is_err());

    let malformed_before_fence =
        format!("{{\"verdict\":\"REVISE\",}}\n```json\n{VALID_CONVERGED_CRITIQUE}\n```");
    assert!(validate_plan_critique(&malformed_before_fence).is_err());

    // Harmless prose `{a}` before a fence still parses cleanly.
    let harmless_before_fence = format!("Note {{a}}:\n```json\n{VALID_CONVERGED_CRITIQUE}\n```");
    assert!(validate_plan_critique(&harmless_before_fence).is_ok());

    // 2. Claude R9 P2: triple backticks inside `proposed_fix` JSON string must
    // parse cleanly for BOTH fenced replies and preamble+bare JSON replies.
    let critique_with_fence = r#"{"checklist":[{"id":"PLAN-AC-1","pass":false,"evidence":"src/lib.rs:1"}],"resolved_from_previous":[],"issues":[{"id":"P1-1","severity":"P1","category":"design","location":"src/lib.rs:1","description":"use guard","proposed_fix":"Replace with:\n```rust\nfn guard() {}\n```"}],"verdict":"REVISE"}"#;
    let fenced_reply = format!("```json\n{critique_with_fence}\n```");
    let parsed_fenced = validate_plan_critique(&fenced_reply).unwrap();
    assert_eq!(parsed_fenced.issues.len(), 1);
    assert!(parsed_fenced.issues[0].proposed_fix.contains("```rust"));

    let preamble_reply = format!("Checked src/lib.rs.\n{critique_with_fence}");
    let parsed_preamble = validate_plan_critique(&preamble_reply).unwrap();
    assert_eq!(parsed_preamble.issues.len(), 1);
    assert!(parsed_preamble.issues[0].proposed_fix.contains("```rust"));
}

#[cfg(target_os = "macos")]
#[test]
fn grok_refresh_classifier_table_and_backoff_and_reactive_recovery() {
    use aaf_engine::executors::macos_oauth_refresh::{
        classify_grok_refresh_output, preflight_grok_with_runner, preflight_grok_with_usage_runner,
        refresh_grok_now_with_runner,
    };

    // 1. Table-driven classification tests calling the real production classifier.
    assert_eq!(classify_grok_refresh_output(Some(0), b"ok", b""), Ok(()));
    assert_eq!(
        classify_grok_refresh_output(None, b"", b""),
        Err(InfraKind::Network)
    );
    for auth_msg in [
        "HTTP 401 Unauthorized",
        "status 403 forbidden",
        "invalid or expired credentials",
        "token expired; run grok login",
        "oauth error: invalid_grant",
    ] {
        assert_eq!(
            classify_grok_refresh_output(Some(1), b"", auth_msg.as_bytes()),
            Err(InfraKind::Auth),
            "expected Auth for {auth_msg:?}"
        );
    }
    for net_msg in [
        "HTTP 503 Service Unavailable",
        "could not resolve host api.x.ai",
        "headless retry deadline exceeded",
        "",
    ] {
        assert_eq!(
            classify_grok_refresh_output(Some(1), b"", net_msg.as_bytes()),
            Err(InfraKind::Network),
            "expected Network for {net_msg:?}"
        );
    }

    // 2. Exit 0 on a still-valid near-expiry token writes a short Stamp::Noop
    // cooldown (skipping redundant pings while unexpired) WITHOUT writing ErrNet
    // and is bypassed immediately once the token actually expires (Claude R11 F2/F3).
    let tmp = TempDir::new().unwrap();
    let grok_dir = tmp.path().join("grok");
    fs::create_dir_all(&grok_dir).unwrap();
    let data_dir = tmp.path().join("data");
    let env = ExecEnv {
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let auth_path = grok_dir.join("auth.json");
    // Expires at 2026-12-01T00:05:00Z = 1_796_083_500; now = 1_796_083_400 (100s left, within 180s skew).
    let near_expiry_auth = r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-1","expires_at":"2026-12-01T00:05:00Z","create_time":"2026-11-30T18:00:00Z"}}"#;
    fs::write(&auth_path, near_expiry_auth).unwrap();

    let now_cell = Cell::new(1_796_083_400_i64);
    let calls = Cell::new(0usize);
    let r1 = preflight_grok_with_usage_runner(&grok_dir, &env, &|| now_cell.get(), || {
        calls.set(calls.get() + 1);
        (Ok(()), (320, 45)) // CLI exited 0 without rotating still-valid token; usage returned.
    });
    assert_eq!(r1.unwrap(), (320, 45));
    assert_eq!(calls.get(), 1);

    // 30s later (token still valid, inside 120s Stamp::Noop cooldown): skips redundant ping!
    now_cell.set(1_796_083_430_i64);
    let r_cooled = preflight_grok_with_usage_runner(&grok_dir, &env, &|| now_cell.get(), || {
        calls.set(calls.get() + 1);
        (Ok(()), (320, 45))
    });
    assert_eq!(r_cooled.unwrap(), (0, 0));
    assert_eq!(calls.get(), 1);

    // At +105s (still inside 120s Stamp::Noop window, BUT token is now expired!):
    // Stamp::Noop MUST be bypassed immediately so refresh runs and returns its usage.
    now_cell.set(1_796_083_505_i64);
    let r2 = preflight_grok_with_usage_runner(&grok_dir, &env, &|| now_cell.get(), || {
        calls.set(calls.get() + 1);
        fs::write(
            &auth_path,
            r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-2","expires_at":"2026-12-02T00:00:00Z","create_time":"2026-12-01T00:06:00Z"}}"#,
        )
        .unwrap();
        (Ok(()), (410, 60))
    });
    assert_eq!(r2.unwrap(), (410, 60));
    assert_eq!(calls.get(), 2);

    // 3. ErrNet backoff expires in 15s (allowing quick retries), while ErrAuth stays 300s.
    let expired_auth = r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-old","expires_at":"2020-01-01T00:00:00Z"}}"#;
    fs::write(&auth_path, expired_auth).unwrap();
    let t_net = Cell::new(1_800_000_000_i64);
    let net_calls = Cell::new(0usize);
    let e1 = preflight_grok_with_runner(&grok_dir, &env, &|| t_net.get(), || {
        net_calls.set(net_calls.get() + 1);
        Err(InfraKind::Network)
    })
    .unwrap_err();
    assert_eq!(e1.kind, InfraKind::Network);
    assert_eq!(net_calls.get(), 1);
    // At +10s: still in 15s net backoff (runner not called).
    t_net.set(1_800_000_010);
    let e2 = preflight_grok_with_runner(&grok_dir, &env, &|| t_net.get(), || {
        net_calls.set(net_calls.get() + 1);
        Ok(())
    })
    .unwrap_err();
    assert_eq!(e2.kind, InfraKind::Network);
    assert_eq!(net_calls.get(), 1);
    // At +20s: net backoff elapsed -> retries and succeeds!
    t_net.set(1_800_000_020);
    let ok_retry = preflight_grok_with_runner(&grok_dir, &env, &|| t_net.get(), || {
        net_calls.set(net_calls.get() + 1);
        fs::write(
            &auth_path,
            r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-fresh","expires_at":"2030-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        Ok(())
    });
    assert!(ok_retry.is_ok());
    assert_eq!(net_calls.get(), 2);

    // 4. Grok R9 P2: reactive `refresh_grok_now_with_runner` returns true ONLY
    // when `auth.json` fingerprint changes AND token is valid.
    fs::write(&auth_path, expired_auth).unwrap();
    let old_fp = "old-fp-placeholder";
    // Same unchanged expired file -> false.
    let no_change =
        refresh_grok_now_with_runner(&grok_dir, &env, Some(old_fp), &|| 1_800_000_100, || Ok(()));
    assert!(!no_change);
    // That clean ping left the token expired: a dead refresh token (Auth, 5 min
    // backoff, as the preflight since b155), not a network blip (15 s). Within
    // the Auth backoff no new ping is sent.
    let in_backoff =
        refresh_grok_now_with_runner(&grok_dir, &env, Some(old_fp), &|| 1_800_000_120, || {
            panic!("no refresh ping inside the Auth backoff")
        });
    assert!(!in_backoff);
    // Past the Auth backoff, rotate auth.json to a valid future token -> true!
    let recovered = refresh_grok_now_with_runner(
        &grok_dir,
        &env,
        Some(old_fp),
        &|| 1_800_000_100 + 5 * 60 + 1,
        || {
            fs::write(
                &auth_path,
                r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-reactive","expires_at":"2030-01-01T00:00:00Z"}}"#,
            )
            .unwrap();
            Ok(())
        },
    );
    assert!(recovered);

    // Reactive Ok(()) with unchanged still-valid token MUST NOT write an ErrNet backoff stamp.
    let valid_auth = r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-valid","expires_at":"2026-12-01T00:05:00Z","create_time":"2026-11-30T18:00:00Z"}}"#;
    fs::write(&auth_path, valid_auth).unwrap();
    let noop_still_valid = refresh_grok_now_with_runner(
        &grok_dir,
        &env,
        Some("different-fp"),
        &|| 1_796_083_200,
        || Ok(()),
    );
    // Peer fingerprint differed and token is still valid -> true immediately without runner.
    assert!(noop_still_valid);
    // Same fingerprint, still-valid token, Ok(()) no-op -> false and NO ErrNet stamp written.
    let current_fp = {
        use sha2::{Digest, Sha256};
        let bytes = fs::read(&auth_path).unwrap();
        let d = Sha256::digest(&bytes);
        d.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let noop_same = refresh_grok_now_with_runner(
        &grok_dir,
        &env,
        Some(&current_fp),
        &|| 1_796_083_200,
        || Ok(()),
    );
    assert!(!noop_same);
    // 5s later token is replaced with expired -> preflight MUST run immediately (not blocked by 15s ErrNet).
    fs::write(&auth_path, expired_auth).unwrap();
    let immediate_calls = Cell::new(0usize);
    let _ = preflight_grok_with_runner(&grok_dir, &env, &|| 1_796_083_205, || {
        immediate_calls.set(immediate_calls.get() + 1);
        Err(InfraKind::Network)
    });
    assert_eq!(immediate_calls.get(), 1);

    // Non-auth exit (e.g. max_turns_reached) AFTER auth.json actually rotated
    // to a fresh valid token MUST still count as refreshed (Ok).
    fs::write(&auth_path, expired_auth).unwrap();
    let rotated_despite_nonzero = preflight_grok_with_runner(
        &grok_dir,
        &env,
        &|| 1_796_083_300,
        || {
            fs::write(
            &auth_path,
            r#"{"xai":{"auth_mode":"oidc","refresh_token":"rt-rotated","expires_at":"2030-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
            Err(InfraKind::Network)
        },
    );
    assert!(rotated_despite_nonzero.is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn grok_refresh_seatbelt_enforces_real_read_and_exec_denials() {
    use aaf_engine::executors::macos_oauth_refresh::host_grok_refresh_profile_for_bin;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ssh_dir = home.join(".ssh");
    let grok_dir = home.join(".grok");
    let data_dir = tmp.path().join("data");
    let empty_cwd = data_dir.join("oauth-refresh-tmp/run1");
    let task_cwd = tmp.path().join("task-wt");
    for d in [&ssh_dir, &grok_dir, &empty_cwd, &task_cwd] {
        fs::create_dir_all(d).unwrap();
    }
    let secret = ssh_dir.join("id_test");
    fs::write(&secret, "TOP_SECRET_KEY\n").unwrap();

    let env = ExecEnv {
        home: Some(home.to_string_lossy().into_owned()),
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };

    // Profile pinned to `/bin/cat`: running `/bin/cat <secret>` MUST fail reading `~/.ssh/id_test`!
    let cat_profile = host_grok_refresh_profile_for_bin(
        std::path::Path::new("/bin/cat"),
        &env,
        &home,
        &task_cwd.to_string_lossy(),
        &empty_cwd,
        &grok_dir,
    )
    .expect("profile should build");
    let denied_read = Command::new("/usr/bin/sandbox-exec")
        .current_dir(&empty_cwd)
        .args(["-p", &cat_profile, "--", "/bin/cat"])
        .arg(&secret)
        .output()
        .expect("sandbox-exec cat");
    assert!(
        !denied_read.status.success(),
        "Seatbelt must deny reading ~/.ssh/id_test"
    );
    assert!(
        !String::from_utf8_lossy(&denied_read.stdout).contains("TOP_SECRET_KEY"),
        "secret contents must never leak"
    );

    // Same profile pinned to `/bin/cat` MUST deny executing `/bin/echo`!
    let denied_exec = Command::new("/usr/bin/sandbox-exec")
        .current_dir(&empty_cwd)
        .args(["-p", &cat_profile, "--", "/bin/echo", "should-not-run"])
        .output()
        .expect("sandbox-exec echo");
    assert!(
        !denied_exec.status.success(),
        "Seatbelt must deny process-exec for binaries other than the validated target"
    );
}

#[cfg(unix)]
#[test]
fn generic_runner_grok_streaming_json_reports_real_tokens_and_strips_preamble() {
    let tmp = TempDir::new().unwrap();
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_grok = bin_dir.join("grok");
    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"thought","data":"thinking..."}'
echo '{"type":"text","data":"Let me read src/lib.rs first."}'
echo '{"type":"tool_call","toolName":"read_file","rawInput":{"file_path":"src/lib.rs"}}'
echo '{"type":"usage","usage":{"input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":20}}'
echo '{"type":"text","data":"{\"ok\":"}'
echo '{"type":"text","data":"true}"}'
echo '{"type":"end","stopReason":"end_turn","usage":{"input_tokens":1200,"cache_creation_input_tokens":300,"cache_read_input_tokens":5000,"output_tokens":85}}'
"#,
    )
    .unwrap();
    #[cfg(target_os = "macos")]
    fs::set_permissions(&fake_grok, fs::Permissions::from_mode(0o755)).unwrap();
    #[cfg(not(target_os = "macos"))]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&fake_grok, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let env = ExecEnv {
        home: Some(tmp.path().to_string_lossy().into_owned()),
        parent_env: vec![(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", bin_dir.display()),
        )],
        ..ExecEnv::default()
    };
    let cfg = RunConfig {
        executor: "grok".to_string(),
        ..RunConfig::default()
    };
    let runner = build_runner_with(&cfg, env).expect("build grok runner");
    assert!(
        runner.reports_tokens(),
        "Grok streaming-json runner must report tokens"
    );

    let req = AgentRequest {
        run_id: "grok-stream-test-1".to_string(),
        cwd: tmp.path().to_string_lossy().into_owned(),
        prompt: "ping".to_string(),
        timeout_secs: 15,
        sandbox: SandboxPolicy {
            enabled: false,
            read_only: false,
            writable_paths: vec![],
            read_denied_paths: vec![],
        },
        account: None,
        max_turns: Some(4),
        json_schema: None,
    };
    let outcome = runner.run(&req).unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.final_text.trim(), r#"{"ok":true}"#);
    assert_eq!(outcome.tokens_in, 1500);
    assert_eq!(outcome.tokens_out, 85);

    // Failing streaming-json Grok run must report clean `Error: max turns reached`
    // in `log_tail` instead of raw chopped JSONL `thought` / `tool_call_update` frames.
    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"thought","data":"very noisy thought chunk with source snippet"}'
echo '{"type":"tool_call_update","content":"fn secret_internal_code() {}"}'
echo '{"type":"max_turns_reached"}'
echo '{"type":"end","stopReason":"max_turn_requests","usage":{"input_tokens":500,"output_tokens":40}}'
echo 'Error: max turns reached'
exit 1
"#,
    )
    .unwrap();
    let fail_outcome = runner.run(&req).unwrap();
    assert_eq!(fail_outcome.exit_code, Some(1));
    assert_eq!(fail_outcome.tokens_in, 500);
    assert_eq!(fail_outcome.tokens_out, 40);
    assert!(
        fail_outcome.log_tail.contains("Error: max turns reached"),
        "expected clean error in log_tail, got: {:?}",
        fail_outcome.log_tail
    );
    assert!(
        !fail_outcome.log_tail.contains("\"type\":\"thought\"")
            && !fail_outcome.log_tail.contains("secret_internal_code"),
        "raw JSONL thought/tool frames must not leak into log_tail: {:?}",
        fail_outcome.log_tail
    );

    // Claude & Grok R10 P1: assistant prose quoting "401 unauthorized" / "rate limit" / "quota"
    // followed by `max_turns_reached` MUST NOT classify as Auth or LimitHit, and MUST NOT
    // leak prose into `log_tail`.
    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"text","data":"Checking that the handler returns 401 unauthorized, rate limit, and quota errors."}'
echo '{"type":"tool_call","toolName":"read_file","rawInput":{"file_path":"src/auth.rs"}}'
echo '{"type":"max_turns_reached"}'
echo '{"type":"end","stopReason":"max_turn_requests","usage":{"input_tokens":600,"output_tokens":50}}'
exit 1
"#,
    )
    .unwrap();
    let prose_fail = runner.run(&req).unwrap();
    assert_eq!(prose_fail.exit_code, Some(1));
    assert!(
        prose_fail.infra.is_none(),
        "assistant prose must not trigger Auth/Network: {:?}",
        prose_fail.infra
    );
    assert!(
        prose_fail.limit_hit.is_none(),
        "assistant prose must not trigger LimitHit: {:?}",
        prose_fail.limit_hit
    );
    assert!(!prose_fail.log_tail.contains("401 unauthorized"));
    assert!(prose_fail.log_tail.contains("Error: max turns reached"));

    // Claude R10 P2-1: structured `thought` + `tool_call_update` only (no error line) MUST NOT
    // fall back to raw PTY tail containing "429 Too Many Requests".
    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"thought","data":"reading test fixture"}'
echo '{"type":"tool_call_update","content":"const ERR = \"429 Too Many Requests\";"}'
exit 1
"#,
    )
    .unwrap();
    let thought_only = runner.run(&req).unwrap();
    assert_eq!(thought_only.exit_code, Some(1));
    assert!(thought_only.limit_hit.is_none());
    assert!(thought_only.infra.is_none());
    assert!(!thought_only.log_tail.contains("429 Too Many Requests"));
    assert!(!thought_only.log_tail.contains("\"type\":\"thought\""));

    // Claude R10 P2-2: untyped JSON object with top-level `error` is preserved for classification.
    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"text","data":"working"}'
echo '{"error":{"code":429,"message":"rate limit exceeded"}}'
exit 1
"#,
    )
    .unwrap();
    let untyped_err = runner.run(&req).unwrap();
    assert_eq!(untyped_err.exit_code, Some(1));
    assert!(
        untyped_err.limit_hit.is_some(),
        "untyped JSON 429 error must classify as LimitHit"
    );

    // Claude R11 F4: benign `"status":"completed"` / `"error":null` frames carrying
    // quoted 401/429 prose MUST NOT trigger Auth/LimitHit, whereas a failing numeric
    // `status_code: 401` frame still classifies cleanly as Auth.
    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"custom_done","status":"completed","content":"mock returns 401 unauthorized"}'
echo '{"error":null,"content":"rate limit 429 Too Many Requests"}'
exit 1
"#,
    )
    .unwrap();
    let benign_status = runner.run(&req).unwrap();
    assert_eq!(benign_status.exit_code, Some(1));
    assert!(benign_status.infra.is_none());
    assert!(benign_status.limit_hit.is_none());
    assert!(!benign_status.log_tail.contains("401 unauthorized"));
    assert!(!benign_status.log_tail.contains("429 Too Many Requests"));

    fs::write(
        &fake_grok,
        r#"#!/bin/sh
echo '{"type":"text","data":"working"}'
echo '{"status_code":401,"message":"token expired"}'
exit 1
"#,
    )
    .unwrap();
    let auth_status = runner.run(&req).unwrap();
    assert_eq!(auth_status.exit_code, Some(1));
    assert_eq!(
        auth_status.infra.as_ref().map(|i| i.kind),
        Some(InfraKind::Auth)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn claude_host_refresh_meters_usage_and_applies_noop_cooldown_bypassed_on_expiry() {
    use aaf_engine::executors::macos_oauth_refresh::{
        parse_claude_ping_usage, preflight_claude_with_usage_runner,
        refresh_claude_now_with_usage_runner,
    };

    // 1. Live `claude -p --model haiku ... --output-format json "Reply OK"` usage shape.
    let ping_stdout = br#"{"type":"result","subtype":"success","is_error":false,"result":"OK","usage":{"input_tokens":2,"cache_creation_input_tokens":5876,"cache_read_input_tokens":649,"output_tokens":203}}"#;
    assert_eq!(parse_claude_ping_usage(ping_stdout), (5878, 203));

    // 2. Near-expiry still-valid token runs ping once, returns usage, and writes Stamp::Noop
    // (skipping redundant pings for 120s while unexpired, bypassed immediately on expiry).
    let tmp = TempDir::new().unwrap();
    let env = ExecEnv {
        data_dir: Some(tmp.path().join("data").to_string_lossy().into_owned()),
        ..ExecEnv::default()
    };
    let expiry_cell = Cell::new(1_800_000_200_000_i64); // 200s ahead of base (within 4m lead)
    let now_cell = Cell::new(1_800_000_000_000_i64);
    let calls = Cell::new(0usize);

    let (exp1, tok1) = preflight_claude_with_usage_runner(
        "Claude Code-credentials-test",
        &env,
        &|| now_cell.get(),
        || Some((expiry_cell.get(), true)),
        || {
            calls.set(calls.get() + 1);
            (true, (5878, 203))
        },
    );
    assert_eq!(exp1, Some(1_800_000_200_000));
    assert_eq!(tok1, (5878, 203));
    assert_eq!(calls.get(), 1);

    // 30s later (still unexpired, inside 120s Stamp::Noop cooldown): skips paid ping!
    now_cell.set(1_800_000_030_000);
    let (exp2, tok2) = preflight_claude_with_usage_runner(
        "Claude Code-credentials-test",
        &env,
        &|| now_cell.get(),
        || Some((expiry_cell.get(), true)),
        || {
            calls.set(calls.get() + 1);
            (true, (5878, 203))
        },
    );
    assert_eq!(exp2, Some(1_800_000_200_000));
    assert_eq!(tok2, (0, 0));
    assert_eq!(calls.get(), 1);

    // Token now expired (`expiry <= now`, even though only 90s elapsed since Stamp::Noop!):
    // Stamp::Noop MUST be bypassed immediately, rotating expiry and returning ping tokens.
    expiry_cell.set(1_800_000_080_000);
    now_cell.set(1_800_000_090_000);
    let (exp3, tok3) = preflight_claude_with_usage_runner(
        "Claude Code-credentials-test",
        &env,
        &|| now_cell.get(),
        || Some((expiry_cell.get(), true)),
        || {
            calls.set(calls.get() + 1);
            expiry_cell.set(1_800_028_800_000); // rotated +8h
            (true, (6100, 180))
        },
    );
    assert_eq!(exp3, Some(1_800_028_800_000));
    assert_eq!(tok3, (6100, 180));
    assert_eq!(calls.get(), 2);

    // 3. Grok R13 P2-1: reactive ping succeeding on a still-valid token without
    // advancing expiry writes Stamp::Noop (not Stamp::Err), and an already-expired
    // token bypasses prior preflight Stamp::Err backoff immediately.
    let reactive_exp = Cell::new(1_800_000_200_000_i64);
    let reactive_now = Cell::new(1_800_000_000_000_i64);
    let (rec, rtok) = refresh_claude_now_with_usage_runner(
        "Claude Code-credentials-reactive-noop",
        &env,
        Some(1_800_000_200_000),
        &|| reactive_now.get(),
        || Some((reactive_exp.get(), true)),
        || (true, (1000, 50)),
    );
    assert!(!rec);
    assert_eq!(rtok, (1000, 50));
    // 10s later token actually expires: preflight MUST run immediately (not blocked by Err).
    reactive_exp.set(1_800_000_005_000);
    reactive_now.set(1_800_000_010_000);
    let exp_calls = Cell::new(0usize);
    let (exp_after, _) = preflight_claude_with_usage_runner(
        "Claude Code-credentials-reactive-noop",
        &env,
        &|| reactive_now.get(),
        || Some((reactive_exp.get(), true)),
        || {
            exp_calls.set(exp_calls.get() + 1);
            reactive_exp.set(1_800_028_800_000);
            (true, (2000, 60))
        },
    );
    assert_eq!(exp_calls.get(), 1);
    assert_eq!(exp_after, Some(1_800_028_800_000));
}
