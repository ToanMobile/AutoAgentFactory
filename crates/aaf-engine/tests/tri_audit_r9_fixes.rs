//! Regression tests for Round 9 (Tri-Audit R7 verified P1/P2 fixes):
//! 1. `adjudicate.rs` UTF-8 safe escape handling (`\ỗ`, `\é`) without panicking.
//! 2. `adjudicate.rs` strict `path_matches_issue_context` (rejects unrelated
//!    same-directory sibling `src/lib.rs:1` and basename-only `mod.rs` wildcard).
//! 3. `adjudicate.rs` catches `'decision': 'CONCUR'`, `**Decision:** CONCUR`,
//!    and punctuated `"CONCUR."`.
//! 4. `plan_debate/schema.rs` linear O(n) brace scan + rejects ambiguous prior
//!    plan/critique JSON object before trailing `{CONVERGED}`.
//! 5. Confined macOS Grok OIDC pre-flight refresh: rejects spoofed binaries,
//!    clears env, uses private `empty_cwd`/`TMPDIR`, enforces Seatbelt denies,
//!    and skips refresh when an active fresh OIDC scope coexists with a stale one.

use std::fs;
use std::time::Instant;

use aaf_domain::pipeline::{IssueSeverity, ReviewIssue};
use aaf_engine::cross_audit::dual_verdict::{
    evaluate_adjudication, repair_downgraded_prior_concur,
};
use aaf_engine::executors::ExecEnv;
use aaf_engine::executors::generic::grok_auth_needs_refresh;
use aaf_engine::plan_debate::schema::validate_plan_critique;
use tempfile::TempDir;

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
fn adjudication_repair_guard_handles_escaped_non_ascii_and_non_json_concur_formats() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("src/auth.rs"), "pub fn check() {}\n").unwrap();

    let issue = sample_issue("I1", "src/auth.rs:1", "missing check");
    let diff = "diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,1 +1,1 @@\n+pub fn check() {}\n";
    let repaired = evaluate_adjudication(
        r#"{"verdicts":[{"issue_id":"I1","decision":"REBUT","reason":"ok","evidence":"src/auth.rs:1"}]}"#,
        std::slice::from_ref(&issue),
        diff,
        tmp.path(),
    );
    assert_eq!(repaired.dropped_p1_issues.len(), 1);

    // 1. Escaped non-ASCII UTF-8 characters (`\ỗ`, `\é`) must NOT panic!
    let utf8_escaped = r#"{"verdicts":[{"issue_id":"I1","decision":"CONCUR","reason":"lỗi \ỗ và \é bị thiếu"}] trailing"#;
    assert!(repair_downgraded_prior_concur(
        utf8_escaped,
        std::slice::from_ref(&issue),
        &repaired
    ));

    // 2. Single-quoted and Markdown bold CONCUR formats must trigger fail-closed guard.
    let single_quoted = "{'issue_id': 'I1', 'decision': 'CONCUR'}";
    assert!(repair_downgraded_prior_concur(
        single_quoted,
        std::slice::from_ref(&issue),
        &repaired
    ));

    let markdown_bold = "Issue I1\n**Decision:** CONCUR\n";
    assert!(repair_downgraded_prior_concur(
        markdown_bold,
        std::slice::from_ref(&issue),
        &repaired
    ));

    // 3. Punctuated `"CONCUR."` next to a sibling `REBUT` for the same ID must still fail closed.
    let punctuated_sibling = r#"{"verdicts":[{"issue_id":"I1","decision":"CONCUR."},{"issue_id":"I1","decision":"REBUT"}]}"#;
    assert!(repair_downgraded_prior_concur(
        punctuated_sibling,
        std::slice::from_ref(&issue),
        &repaired
    ));
}

#[test]
fn adjudication_rebut_rejects_same_dir_sibling_and_basename_wildcard() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/a")).unwrap();
    fs::create_dir_all(tmp.path().join("src/b")).unwrap();
    fs::write(tmp.path().join("src/auth.rs"), "pub fn auth() {}\n").unwrap();
    fs::write(tmp.path().join("src/lib.rs"), "pub mod auth;\n").unwrap();
    fs::write(tmp.path().join("src/a/mod.rs"), "pub fn a() {}\n").unwrap();
    fs::write(tmp.path().join("src/b/mod.rs"), "pub fn b() {}\n").unwrap();
    fs::write(tmp.path().join("src/b/helper.rs"), "pub fn h() {}\n").unwrap();

    // Unrelated same-dir sibling `src/lib.rs:1` cannot rebut `src/auth.rs:1`.
    let iss1 = sample_issue("I1", "src/auth.rs:1", "broken auth validation");
    let res1 = evaluate_adjudication(
        r#"{"verdicts":[{"issue_id":"I1","decision":"REBUT","reason":"unrelated","evidence":"src/lib.rs:1"}]}"#,
        &[iss1],
        "",
        tmp.path(),
    );
    assert!(res1.dropped_p1_issues.is_empty());
    assert_eq!(res1.surviving_issues.len(), 1);

    // Basename-only `mod.rs` in description cannot allow `src/b/mod.rs:1` to rebut `src/a/mod.rs:1`.
    let iss2 = sample_issue("I2", "src/a/mod.rs:1", "mod.rs omits validation");
    let res2 = evaluate_adjudication(
        r#"{"verdicts":[{"issue_id":"I2","decision":"REBUT","reason":"other mod","evidence":"src/b/mod.rs:1"}]}"#,
        &[iss2],
        "",
        tmp.path(),
    );
    assert!(res2.dropped_p1_issues.is_empty());
    assert_eq!(res2.surviving_issues.len(), 1);

    // Explicit full repo-relative path named in description IS allowed.
    let iss3 = sample_issue(
        "I3",
        "src/a/mod.rs:1",
        "expects guard in src/b/helper.rs to run",
    );
    let res3 = evaluate_adjudication(
        r#"{"verdicts":[{"issue_id":"I3","decision":"REBUT","reason":"guard exists","evidence":"src/b/helper.rs:1"}]}"#,
        &[iss3],
        "",
        tmp.path(),
    );
    assert_eq!(res3.dropped_p1_issues.len(), 1);
    assert!(res3.surviving_issues.is_empty());
}

#[test]
fn plan_critique_rejects_ambiguous_prior_verdict_and_scans_linearly() {
    let ambiguous = concat!(
        "Draft: ",
        r#"{"checklist":[{"id":"PLAN-AC-1","pass":false,"evidence":"src/lib.rs:1"}],"resolved_from_previous":[],"issues":[{"id":"P0-1","severity":"P0","category":"sec","location":"src/lib.rs:1","description":"bug","proposed_fix":"fix"}],"verdict":"REVISE"}"#,
        " Actually: ",
        r#"{"checklist":[{"id":"PLAN-AC-1","pass":true,"evidence":"src/lib.rs:1"}],"resolved_from_previous":[],"issues":[],"verdict":"CONVERGED"}"#
    );
    let err = validate_plan_critique(ambiguous).unwrap_err();
    assert!(err.contains("multiple plan/critique JSON objects"), "{err}");

    // Adversarial 200 KiB of unmatched `{` braces AFTER non-`{` preamble prose
    // (guaranteed to enter `collect_depth0_json_objects`) must finish in linear time.
    let adversarial = format!("preamble: {}", "{".repeat(200_000));
    let started = Instant::now();
    assert!(validate_plan_critique(&adversarial).is_err());
    assert!(
        started.elapsed().as_millis() < 200,
        "JSON brace scan took {:?} on 200 KiB input",
        started.elapsed()
    );
}

#[test]
fn grok_auth_needs_refresh_skips_when_fresh_active_oidc_coexists_with_stale_scope() {
    let tmp = TempDir::new().unwrap();
    let now = 1_796_085_000i64; // 2026-12-01T00:30:00Z
    let mixed = tmp.path().join("mixed.json");
    fs::write(
        &mixed,
        r#"{
          "https://auth.x.ai::old-stale": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_old",
            "expires_at": "2020-01-01T00:00:00Z"
          },
          "https://auth.x.ai::active-fresh": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_new",
            "expires_at": "2026-12-01T05:30:00Z"
          }
        }"#,
    )
    .unwrap();
    assert!(!grok_auth_needs_refresh(&mixed, now, 900));
}

#[cfg(target_os = "macos")]
#[test]
fn grok_host_refresh_validates_binary_clears_env_and_confines_writes() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use aaf_engine::executors::macos_oauth_refresh::{
        host_grok_refresh_command, host_grok_refresh_profile, validate_grok_refresh_bin,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let empty_cwd = data_dir.join("oauth-refresh-tmp/r-test1");
    let task_cwd = tmp.path().join("repo");
    let grok_dir = home.join(".grok");
    let trusted_bin_dir = tmp.path().join("opt_bin");
    fs::create_dir_all(&empty_cwd).unwrap();
    fs::create_dir_all(&task_cwd).unwrap();
    fs::create_dir_all(grok_dir.join("logs")).unwrap();
    fs::create_dir_all(grok_dir.join("sessions")).unwrap();
    fs::create_dir_all(grok_dir.join("hooks")).unwrap();
    fs::create_dir_all(&trusted_bin_dir).unwrap();
    fs::write(data_dir.join("receipt.key"), "secret-key").unwrap();
    fs::write(grok_dir.join("config.toml"), "model = \"grok\"\n").unwrap();

    let trusted_grok = trusted_bin_dir.join("grok");
    fs::write(&trusted_grok, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&trusted_grok, fs::Permissions::from_mode(0o755)).unwrap();

    let spoofed_grok = task_cwd.join("grok");
    fs::write(&spoofed_grok, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&spoofed_grok, fs::Permissions::from_mode(0o755)).unwrap();

    let env = ExecEnv {
        home: Some(home.to_string_lossy().into_owned()),
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        parent_env: vec![
            (
                "PATH".to_string(),
                trusted_bin_dir.to_string_lossy().into_owned(),
            ),
            (
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "must-be-cleared".to_string(),
            ),
        ],
        ..ExecEnv::default()
    };

    // Temp-dir and spoofed Tier-2 repo binaries are both rejected.
    assert!(
        validate_grok_refresh_bin(
            &trusted_grok.to_string_lossy(),
            &env,
            &home,
            &task_cwd.to_string_lossy(),
        )
        .is_none()
    );
    assert!(
        validate_grok_refresh_bin(
            &spoofed_grok.to_string_lossy(),
            &env,
            &home,
            &task_cwd.to_string_lossy(),
        )
        .is_none()
    );
    // When a real host `grok` binary exists outside forbidden dirs, it is accepted
    // while a spoofed `task_cwd/grok` is still rejected against that host PATH.
    if let Ok(real_home) = std::env::var("HOME") {
        let real_home_path = std::path::PathBuf::from(&real_home);
        let real_path = std::env::var("PATH").unwrap_or_default();
        let host_env = ExecEnv {
            home: Some(real_home),
            data_dir: Some(data_dir.to_string_lossy().into_owned()),
            parent_env: vec![("PATH".to_string(), real_path.clone())],
            ..ExecEnv::default()
        };
        if let Some(desc) = aaf_engine::executors::registry::find_descriptor("grok")
            && let Some(real_grok) = aaf_engine::executors::registry::resolve_binary_with_home(
                desc,
                std::ffi::OsStr::new(&real_path),
                Some(&real_home_path),
            )
        {
            assert!(
                validate_grok_refresh_bin(
                    &real_grok.to_string_lossy(),
                    &host_env,
                    &real_home_path,
                    &task_cwd.to_string_lossy(),
                )
                .is_some()
            );
            assert!(
                validate_grok_refresh_bin(
                    &spoofed_grok.to_string_lossy(),
                    &host_env,
                    &real_home_path,
                    &task_cwd.to_string_lossy(),
                )
                .is_none()
            );
        }
    }

    // Launch command clears inherited env, sets private TMPDIR/cwd, and wraps in sandbox-exec.
    let cmd = host_grok_refresh_command(
        &trusted_grok,
        &env,
        &home,
        &task_cwd.to_string_lossy(),
        &empty_cwd,
        &grok_dir,
    )
    .unwrap();
    assert_eq!(cmd.get_program(), "/usr/bin/sandbox-exec");
    assert_eq!(cmd.get_current_dir(), Some(empty_cwd.as_path()));
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tools" && w[1].is_empty()),
        "host grok refresh must disable tools: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--max-turns" && w[1] == "1"),
        "host grok refresh must cap to 1 turn: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--reasoning-effort" && w[1] == "low"),
        "host grok refresh must use --reasoning-effort low: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--output-format" && w[1] == "streaming-json"),
        "host grok refresh must emit streaming-json for usage accounting: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "models"),
        "host grok refresh must use a real zero-tools 1-turn ping, not `grok models`: {args:?}"
    );
    let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = cmd.get_envs().collect();
    assert!(
        envs.iter()
            .any(|(k, v)| *k == "TMPDIR" && *v == Some(empty_cwd.as_os_str()))
    );
    assert!(
        envs.iter()
            .any(|(k, v)| *k == "GROK_HOME" && *v == Some(grok_dir.as_os_str()))
    );
    assert!(!envs.iter().any(|(k, _)| *k == "AWS_SECRET_ACCESS_KEY"));

    // Live Seatbelt probe: auth.json.lock is writable; config.toml and receipt.key are denied!
    let profile = host_grok_refresh_profile(
        &env,
        &home,
        &task_cwd.to_string_lossy(),
        &empty_cwd,
        &grok_dir,
    )
    .unwrap();
    let grok_canon = fs::canonicalize(&grok_dir).unwrap();
    let data_canon = fs::canonicalize(&data_dir).unwrap();
    let probe = format!(
        "touch \"{0}/auth.json.lock\" && \
         printf '{{}}' > \"{0}/.tmpAbCd12\" && \
         mv \"{0}/.tmpAbCd12\" \"{0}/auth.json\" && \
         printf 'bad' > \"{0}/.tmpBad123\" && \
         (! mv \"{0}/.tmpBad123\" \"{0}/config.toml\" 2>/dev/null) && \
         (! echo bad >> \"{0}/config.toml\" 2>/dev/null) && \
         (! cat \"{1}/receipt.key\" 2>/dev/null)",
        grok_canon.display(),
        data_canon.display()
    );
    let out = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &profile, "--", "/bin/sh", "-c", &probe])
        .current_dir(&empty_cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "grok refresh Seatbelt probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
