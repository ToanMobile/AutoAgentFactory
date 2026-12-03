#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Regression tests for Round 1 Tri-Model Blind Audit root-cause fixes:
//! - Oracle default blocks vacuous tests (`red_green_oracle = "block"`, `oracle_compile_red_policy = "warn"`).
//! - Plan Debate rejects head-locked agent/control-plane files & conformance excludes them from missing_planned.
//! - Rubric bands align with score_gate thresholds and score-only Dual-Review preserves concrete P2 fixes.
//! - Dedicated `ORACLE-RED` checklist item replaces synthetic `AC-(N+1)`.
//! - Proof `DeviceUnavailable` repo pause/clear & fail-closed proof device lock.
//! - Honest telemetry (`cross_audit_inconclusive`, replay skip, `gate_infra_blocked` / `gate_code_*`)
//!   and lessons (`[P1]` prefix stripping, `device_unavailable` classification).

use std::collections::HashSet;

use aaf_domain::config::{CrossAuditConfig, RepoConfig};
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::gate::GoldenScore;
use aaf_domain::oracle_config::{OracleCompileRedPolicy, OracleMode};
use aaf_domain::pipeline::{
    IssueSeverity, PlanChecklistItem, PlanContract, PlanCritique, PlanCritiqueVerdict,
    PlanFileChange, RedGreenTestPlan, ReviewIssue,
};
use aaf_domain::task::{ImmutableSpec, Priority, Task};
use aaf_engine::cross_audit::dual_verdict::{
    DualReviewerOutcome, analyze_plan_conformance, build_dual_checklist_with_oracle_red,
    build_dual_review_prompt, parse_and_validate_dual_review,
};
use aaf_engine::cross_audit::{
    AuditInput, ID_ORACLE_RED, build_checklist_with_oracle_red, build_scored_prompt,
};
use aaf_engine::db::Db;
use aaf_engine::factory::dual_audit::{DualMatrixDecision, decide_dual_matrix};
use aaf_engine::plan_debate::state::evaluate_critique;
use aaf_engine::telemetry::{compute_autonomy_metrics, compute_lessons};
use aaf_engine::unblocker::ladder::{
    clear_proof_device_pause, is_proof_device_paused, pause_proof_device, unfreeze_repo,
};
use aaf_fp::PartialAuditRecord;
use serde_json::json;

fn sample_task() -> Task {
    Task::new_root(
        "t-r1",
        "/repo",
        "Fix parser",
        ImmutableSpec {
            description: "Fix parser edge case".into(),
            acceptance: vec!["handles empty input cleanly".into()],
        },
        Priority::P1,
        100,
    )
}

#[test]
fn builtin_defaults_block_vacuous_oracle_with_warn_compile_red() {
    let d = aaf_domain::builtin_defaults::builtin();
    assert_eq!(d.gate.red_green_oracle, OracleMode::Block);
    assert_eq!(
        d.gate.oracle_compile_red_policy,
        OracleCompileRedPolicy::Warn
    );
}

#[test]
fn plan_debate_rejects_locked_agent_config_and_conformance_skips_it() {
    let tmp = tempfile::tempdir().unwrap();
    let task = sample_task();
    let cfg = RepoConfig::default();
    let plan = PlanContract {
        summary: "Fix parser".into(),
        tier_assessment: "M".into(),
        tier_reasons: vec!["2 files".into()],
        files_to_change: vec![
            PlanFileChange {
                path: "src/parser.rs".into(),
                responsibility: "handle empty input".into(),
                risk: "low".into(),
                optional: false,
            },
            PlanFileChange {
                path: ".agents/local/memory/bugs/BUG-LOG.md".into(),
                responsibility: "record bug note".into(),
                risk: "low".into(),
                optional: false,
            },
        ],
        invariants_and_edge_cases: vec!["empty input returns Ok(None)".into()],
        red_green_tests: vec![RedGreenTestPlan {
            ac_ref: "AC-1".into(),
            test_path: "tests/parser_test.rs".into(),
            red_condition: "panics on empty input".into(),
            green_condition: "returns Ok(None)".into(),
            existing_unchanged: false,
        }],
        dispositions: vec![],
        open_questions: vec![],
    };
    let critique = PlanCritique {
        checklist: [
            "PLAN-AC-1",
            "PLAN-SCOPE",
            "PLAN-SEC",
            "PLAN-TEST",
            "PLAN-ROLLBACK",
            "PLAN-FEASIBILITY",
            "PLAN-COMPLETENESS",
        ]
        .into_iter()
        .map(|id| PlanChecklistItem {
            id: id.into(),
            pass: true,
            evidence: "checked".into(),
        })
        .collect(),
        resolved_from_previous: vec![],
        issues: vec![],
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };

    let eval = evaluate_critique(&task, tmp.path(), &cfg, 1, &plan, &critique, &[], &[]);
    assert!(
        !eval.converged,
        "plan requiring edits to head-locked .agents/** must not converge"
    );
    assert!(
        eval.failed_checks
            .iter()
            .any(|c| c.contains(".agents/local/memory/bugs/BUG-LOG.md")),
        "failed_checks={:?}",
        eval.failed_checks
    );

    let diff = "diff --git a/src/parser.rs b/src/parser.rs\n\
                --- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -1,1 +1,2 @@\n+fn parse() {}\n\
                diff --git a/tests/parser_test.rs b/tests/parser_test.rs\n\
                --- a/tests/parser_test.rs\n+++ b/tests/parser_test.rs\n@@ -1,1 +1,2 @@\n+#[test] fn t() {}\n";
    let conf = analyze_plan_conformance(diff, &plan, &[], &cfg.gate.head_lock_globs);
    assert!(
        conf.missing_planned.is_empty(),
        "locked control-plane path must not cause PLAN-OMISSION: {:?}",
        conf.missing_planned
    );
}

#[test]
fn score_gate_prompts_align_rubric_and_dual_fail_preserves_p2_fixes() {
    let task = sample_task();
    let diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,3 @@\n+pub fn f() -> i32 { 1 }\n";
    let checklist = build_dual_checklist_with_oracle_red(&task.spec, false, false, false);
    let dual_prompt = build_dual_review_prompt(&task, diff, None, &checklist, true);
    assert!(
        dual_prompt.contains("90-94: minor P2") && !dual_prompt.contains("70-84: P2"),
        "dual prompt must align P2/hygiene band with score_gate thresholds"
    );
    let single_prompt = build_scored_prompt(
        &AuditInput {
            spec: task.spec.clone(),
            diff: diff.into(),
            mobile: false,
        },
        true,
    );
    assert!(
        single_prompt.contains("90-94: minor P2/hygiene") && !single_prompt.contains("70-84: P2"),
        "single prompt must align P2/hygiene band with score_gate thresholds"
    );

    let answers: Vec<_> = checklist
        .iter()
        .map(|it| json!({ "id": it.id, "answer": "no", "evidence": "" }))
        .collect();
    let scores: Vec<_> = ["G1", "G2", "G3", "G4", "G5", "G6", "G7"]
        .into_iter()
        .map(|id| {
            let s = if id == "G3" { 82 } else { 98 };
            let r = if s < 100 {
                "edge case at src/lib.rs:1"
            } else {
                ""
            };
            json!({ "id": id, "score": s, "deduction_reason": r })
        })
        .collect();
    let raw = json!({
        "answers": answers,
        "issues": [{
            "id": "P2-1",
            "severity": "P2",
            "category": "G3",
            "location": "src/lib.rs:1",
            "description": "handle negative input",
            "proposed_fix": "clamp input at src/lib.rs:1"
        }],
        "scores": scores,
    })
    .to_string();

    let out = parse_and_validate_dual_review(&raw, &checklist, diff, None, true, 95, 90, 100);
    let DualReviewerOutcome::Fail {
        issues,
        p2_issues,
        scores,
        ..
    } = out
    else {
        panic!("expected score-only Fail, got {out:?}");
    };
    assert!(issues.is_empty());
    assert_eq!(p2_issues.len(), 1);
    assert_eq!(p2_issues[0].location, "src/lib.rs:1");

    // Dual matrix carries validated P2 concrete file:line into rework findings.
    let mk_partial =
        |id: &str, exec: &str, p2s: Vec<ReviewIssue>, sc: Vec<GoldenScore>| PartialAuditRecord {
            repo_root: "/repo".into(),
            tree_fp: "fp1".into(),
            base_sha: "abc".into(),
            config_hash: "cfg1".into(),
            plan_contract_hash: String::new(),
            reviewer_id: id.into(),
            executor: exec.into(),
            canonical_provider: exec.into(),
            model: String::new(),
            effort: String::new(),
            verdict: "FAIL".into(),
            p0: 0,
            p1: 0,
            p2: p2s.len() as u32,
            mechanical_score: 100,
            llm_average: Some(95),
            effective_score: 95,
            scores: sc,
            issues: p2s,
            created_at: 100,
        };
    let cfg = CrossAuditConfig {
        score_gate: true,
        cross_adjudicate: false,
        ..CrossAuditConfig::default()
    };
    let partials = vec![
        mk_partial("r1", "claude", p2_issues.clone(), scores.clone()),
        mk_partial("r2", "grok", p2_issues, scores),
    ];
    let decision = decide_dual_matrix(&partials, &cfg, "/repo", "fp1", "cfg1", 100, 100);
    let DualMatrixDecision::Rework { findings, .. } = decision else {
        panic!("expected Rework, got {decision:?}");
    };
    assert!(
        findings
            .iter()
            .any(|f| f.location == "src/lib.rs:1" && f.severity == IssueSeverity::P2),
        "rework findings must preserve concrete P2 file:line: {findings:?}"
    );
}

#[test]
fn oracle_red_uses_dedicated_blocking_item_not_phantom_ac() {
    let task = sample_task();
    let single = build_checklist_with_oracle_red(&task.spec, false, true);
    assert!(single.iter().any(|i| i.id == ID_ORACLE_RED && i.blocking));
    assert!(!single.iter().any(|i| i.id == "AC-2"));

    let dual = build_dual_checklist_with_oracle_red(&task.spec, false, true, true);
    assert!(dual.iter().any(|i| i.id == ID_ORACLE_RED && i.blocking));
    assert!(!dual.iter().any(|i| i.id == "AC-2"));
}

#[test]
fn proof_device_pause_blocks_until_expiry_or_clear_or_unfreeze() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
    let repo = "/repo/mobile";

    assert!(!is_proof_device_paused(&db, repo, 1000).unwrap());
    let until = pause_proof_device(&db, repo, 1000).unwrap();
    assert!(until > 1000);
    assert!(is_proof_device_paused(&db, repo, 1001).unwrap());
    assert!(!is_proof_device_paused(&db, repo, until).unwrap());

    clear_proof_device_pause(&db, repo).unwrap();
    assert!(!is_proof_device_paused(&db, repo, 1001).unwrap());

    pause_proof_device(&db, repo, 2000).unwrap();
    assert!(is_proof_device_paused(&db, repo, 2001).unwrap());
    unfreeze_repo(&db, repo).unwrap();
    assert!(!is_proof_device_paused(&db, repo, 2001).unwrap());
}

#[test]
fn telemetry_separates_inconclusive_replays_and_device_unavailable() {
    let events = vec![
        FactoryEvent {
            id: Some(1),
            task_id: Some("t-code-ok".into()),
            run_id: None,
            kind: EventKind::GateResult,
            payload_json: json!({
                "status": "CLEAR",
                "commands_passed": 2,
                "commands_total": 2,
                "duration_ms": 1000,
                "reasons": [],
            })
            .to_string(),
            created_at: 10,
        },
        FactoryEvent {
            id: Some(2),
            task_id: Some("t-emu-off".into()),
            run_id: None,
            kind: EventKind::GateResult,
            payload_json: json!({
                "status": "BLOCKED",
                "commands_passed": 2,
                "commands_total": 2,
                "duration_ms": 500,
                "proof_env_block": "device_unavailable",
                "reasons": [
                    "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: emulator emulator-5556 is not online (state=offline)"
                ],
            })
            .to_string(),
            created_at: 20,
        },
        FactoryEvent {
            id: Some(3),
            task_id: Some("t-code-ok".into()),
            run_id: None,
            kind: EventKind::CrossAudit,
            payload_json: json!({"verdict": "pass"}).to_string(),
            created_at: 30,
        },
        FactoryEvent {
            id: Some(4),
            task_id: Some("t-code-ok".into()),
            run_id: None,
            kind: EventKind::CrossAudit,
            payload_json: json!({"verdict": "inconclusive: timeout"}).to_string(),
            created_at: 31,
        },
        FactoryEvent {
            id: Some(5),
            task_id: Some("t-code-ok".into()),
            run_id: None,
            kind: EventKind::CrossAudit,
            payload_json: json!({"verdict": "fail: [P1] G3 (80/100)", "reused_from": 3}).to_string(),
            created_at: 32,
        },
        FactoryEvent {
            id: Some(6),
            task_id: Some("t-code-ok".into()),
            run_id: None,
            kind: EventKind::CrossAudit,
            payload_json: json!({"verdict": "fail: [P1] G3 (80/100 (min avg 95, crit 90))"}).to_string(),
            created_at: 33,
        },
    ];

    let metrics = compute_autonomy_metrics(&HashSet::new(), &events);
    assert_eq!(metrics.gate_tasks_evaluated, 2);
    assert_eq!(metrics.gate_first_pass_clear, 1);
    assert_eq!(metrics.gate_first_pass_rate_pct, Some(50.0));
    assert_eq!(metrics.gate_infra_blocked, 1);
    assert_eq!(metrics.gate_code_tasks_evaluated, 1);
    assert_eq!(metrics.gate_code_first_pass_clear, 1);
    assert_eq!(metrics.gate_code_first_pass_rate_pct, Some(100.0));
    // Inconclusive & replay excluded from pass/fail denominator!
    assert_eq!(metrics.cross_audit_total, 2);
    assert_eq!(metrics.cross_audit_failed, 1);
    assert_eq!(metrics.cross_audit_inconclusive, 1);
    assert_eq!(metrics.cross_audit_fail_rate_pct, Some(50.0));

    // Lessons strip `[P1]` prefix -> `cross_audit:g3`, and classify offline emulator -> `device_unavailable`.
    // Duplicate events so occurrences >= MIN_LESSON_OCCURRENCES (2).
    let mut lesson_events = events.clone();
    lesson_events.push(events[1].clone());
    lesson_events.push(events[5].clone());
    let lessons = compute_lessons(&[], &lesson_events);
    assert!(
        lessons
            .iter()
            .any(|l| l.category == "cross_audit" && l.key == "g3"),
        "expected cross_audit:g3, got {lessons:?}"
    );
    assert!(
        !lessons
            .iter()
            .any(|l| l.category == "cross_audit" && l.key == "p1"),
        "must not emit bogus cross_audit:p1: {lessons:?}"
    );
    assert!(
        lessons
            .iter()
            .any(|l| l.category == "gate" && l.key == "device_unavailable"),
        "expected gate:device_unavailable, got {lessons:?}"
    );
}
