//! Regression tests for Round 8 live-cohort P0/P1 fixes:
//! 1. Grok OIDC pre-flight expiry check (`grok_auth_needs_refresh`) + failure
//!    classification for `headless retry deadline` / `retry_deadline` / expired
//!    credentials + `--max-turns` forwarding in `GenericRunner`.
//! 2. `validate_plan_critique` extracts a trailing balanced JSON object after
//!    multi-turn CLI preamble text while staying fail-closed on trailing junk.

use std::fs;

use aaf_domain::account::{AccountProfile, ProviderKind};
use aaf_domain::ports::{AgentRequest, InfraKind, SandboxPolicy};
use aaf_engine::executors::ExecEnv;
use aaf_engine::executors::generic::{
    GenericRunner, classify_generic_failure, grok_auth_needs_refresh,
};
use aaf_engine::plan_debate::schema::validate_plan_critique;
use tempfile::TempDir;

#[test]
fn grok_auth_needs_refresh_detects_expired_and_skips_fresh_or_apikey() {
    let tmp = TempDir::new().unwrap();
    let now = 1_796_085_000i64; // 2026-12-01T00:30:00Z

    let expired = tmp.path().join("expired.json");
    fs::write(
        &expired,
        r#"{
          "https://auth.x.ai::scope1": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_abc",
            "expires_at": "2026-12-01T00:10:00.123456Z"
          }
        }"#,
    )
    .unwrap();
    assert!(grok_auth_needs_refresh(&expired, now, 900));

    // Expiring within 10 minutes (< 900s skew) triggers proactive refresh.
    let near_expiry = tmp.path().join("near.json");
    fs::write(
        &near_expiry,
        r#"{
          "https://auth.x.ai::scope1": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_abc",
            "expires_at": "2026-12-01T00:40:00Z"
          }
        }"#,
    )
    .unwrap();
    assert!(grok_auth_needs_refresh(&near_expiry, now, 900));

    // Fresh token (valid for 5 hours) does NOT trigger refresh.
    let fresh = tmp.path().join("fresh.json");
    fs::write(
        &fresh,
        r#"{
          "https://auth.x.ai::scope1": {
            "auth_mode": "Oidc",
            "refresh_token": "rt_abc",
            "expires_at": "2026-12-01T05:30:00Z"
          }
        }"#,
    )
    .unwrap();
    assert!(!grok_auth_needs_refresh(&fresh, now, 900));

    // Non-OIDC API key entry does NOT trigger refresh.
    let api_key = tmp.path().join("apikey.json");
    fs::write(
        &api_key,
        r#"{
          "https://auth.x.ai::scope1": {
            "auth_mode": "ApiKey",
            "expires_at": "2020-01-01T00:00:00Z"
          }
        }"#,
    )
    .unwrap();
    assert!(!grok_auth_needs_refresh(&api_key, now, 900));

    assert!(!grok_auth_needs_refresh(
        &tmp.path().join("missing.json"),
        now,
        900
    ));
}

#[test]
fn classify_generic_failure_recognizes_grok_retry_deadline_and_expired_creds() {
    let deadline_tail = r#"Error: Internal error: { "message": "The model did not answer within 300s, the headless retry deadline.", "error_kind": "retry_deadline" }"#;
    let (limit, infra) = classify_generic_failure(Some(1), false, deadline_tail);
    assert!(limit.is_none());
    assert_eq!(infra.as_ref().map(|i| i.kind), Some(InfraKind::Network));

    let creds_tail =
        "Unauthorized from https://cli-chat-proxy.grok.com: Invalid or expired credentials";
    let (limit2, infra2) = classify_generic_failure(Some(1), false, creds_tail);
    assert!(limit2.is_none());
    assert_eq!(infra2.as_ref().map(|i| i.kind), Some(InfraKind::Auth));
}

#[test]
fn grok_runner_forwards_max_turns_without_duplicating_template_flag() {
    let runner = GenericRunner::new(
        vec![
            "grok".to_string(),
            "--no-memory".to_string(),
            "--single={prompt}".to_string(),
        ],
        ExecEnv::default(),
    )
    .unwrap();
    let req = AgentRequest {
        run_id: "r1".to_string(),
        prompt: "check".to_string(),
        cwd: "/tmp".to_string(),
        account: Some(AccountProfile {
            id: "grok-1".to_string(),
            provider: ProviderKind::Grok,
            config_dir: "/tmp/.grok".to_string(),
            name: "grok".to_string(),
        }),
        timeout_secs: 60,
        sandbox: SandboxPolicy {
            enabled: true,
            read_only: true,
            writable_paths: vec![],
            read_denied_paths: vec![],
        },
        max_turns: Some(16),
        json_schema: None,
    };
    let spec = runner.command(&req);
    let pos = spec.args.iter().position(|a| a == "--max-turns").unwrap();
    assert_eq!(spec.args.get(pos + 1).map(String::as_str), Some("16"));

    // Explicit template `--max-turns` is preserved without duplication.
    let explicit = GenericRunner::new(
        vec![
            "grok".to_string(),
            "--max-turns".to_string(),
            "8".to_string(),
            "--single={prompt}".to_string(),
        ],
        ExecEnv::default(),
    )
    .unwrap();
    let spec2 = explicit.command(&req);
    assert_eq!(
        spec2
            .args
            .iter()
            .filter(|a| a.as_str() == "--max-turns")
            .count(),
        1
    );
}

#[test]
fn validate_plan_critique_extracts_json_after_preamble_and_rejects_trailing_junk() {
    let with_preamble = concat!(
        "I'll verify Entry {date, description} on disk first and score each item.",
        r#"{"checklist":[{"id":"PLAN-AC-1","pass":true,"evidence":"src/ledger.rs:2"}],"resolved_from_previous":[],"issues":[],"verdict":"CONVERGED"}"#
    );
    let parsed = validate_plan_critique(with_preamble).unwrap();
    assert_eq!(parsed.checklist.len(), 1);
    assert_eq!(parsed.checklist[0].id, "PLAN-AC-1");

    let with_trailing_junk = format!("{with_preamble}\nextra trailing commentary");
    assert!(validate_plan_critique(&with_trailing_junk).is_err());
}
