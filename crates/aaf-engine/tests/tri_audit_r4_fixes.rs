//! RED -> GREEN regression tests for Round 4 & Round 5 Tri-Audit findings:
//! - Claude P1-1: reusing an issue ID across rounds or within a single reply never
//!   erases an unresolved prior P0/P1 blocker
//! - Claude P2-5 + Grok P2-4: `DebateSnapshot.had_multi_challenger` persists multi-panel
//!   selection even on checklist-only failures and ignores `:` inside single-challenger IDs
//! - Claude P2-6 + Grok P2-2 + Grok R5 P1-1: object-scoped `repair_downgraded_prior_concur`
//!   handles compact mixed-verdict JSON, braces inside quoted strings (`"use {x}"`),
//!   nested sub-objects, cross-referenced issue IDs in reasons, long fields, and unquoted
//!   `decision: CONCUR`
//! - Grok R5 P2-1: multi-segment `path:10:20:30` location suffix stripping

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;

use aaf_domain::config::RepoConfig;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::pipeline::{
    IssueSeverity, PlanChecklistItem, PlanContract, PlanCritique, PlanCritiqueVerdict,
    PlanFileChange, RedGreenTestPlan, ResolvedIssue, ResolvedStatus, ReviewIssue,
};
use aaf_domain::task::{ImmutableSpec, Priority, Task};
use aaf_engine::cross_audit::dual_verdict::{AdjudicationResult, repair_downgraded_prior_concur};
use aaf_engine::plan_debate::state::{evaluate_critique, evaluate_critiques, replay_debate_state};
use serde_json::json;
use tempfile::TempDir;

fn full_passing_checklist(ac_count: usize) -> Vec<PlanChecklistItem> {
    let mut items: Vec<PlanChecklistItem> = (1..=ac_count)
        .map(|i| PlanChecklistItem {
            id: format!("PLAN-AC-{i}"),
            pass: true,
            evidence: "verified".to_string(),
        })
        .collect();
    for id in [
        "PLAN-SCOPE",
        "PLAN-SEC",
        "PLAN-TEST",
        "PLAN-ROLLBACK",
        "PLAN-FEASIBILITY",
        "PLAN-COMPLETENESS",
    ] {
        items.push(PlanChecklistItem {
            id: id.to_string(),
            pass: true,
            evidence: "verified".to_string(),
        });
    }
    items
}

fn sample_plan(paths: &[&str]) -> PlanContract {
    PlanContract {
        summary: "Plan".to_string(),
        tier_assessment: "M".to_string(),
        tier_reasons: vec!["core".to_string()],
        files_to_change: paths
            .iter()
            .map(|p| PlanFileChange {
                path: (*p).to_string(),
                responsibility: "impl".to_string(),
                risk: "low".to_string(),
                optional: false,
            })
            .collect(),
        invariants_and_edge_cases: vec!["safe".to_string()],
        red_green_tests: vec![RedGreenTestPlan {
            ac_ref: "AC-1".to_string(),
            test_path: "tests/lib.rs".to_string(),
            red_condition: "fails before".to_string(),
            green_condition: "passes after".to_string(),
            existing_unchanged: false,
        }],
        dispositions: Vec::new(),
        open_questions: Vec::new(),
    }
}

#[test]
fn reusing_issue_id_across_rounds_or_within_reply_never_erases_unresolved_blocker() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(dir.path().join("src/b.rs"), "pub fn b() {}\n").unwrap();
    let cfg = RepoConfig::default();
    let task = Task::new_root(
        "t-id-reuse",
        dir.path().to_str().unwrap(),
        "id collision regression",
        ImmutableSpec {
            description: "Check issue ID reuse".to_string(),
            acceptance: vec!["works".to_string()],
        },
        Priority::P1,
        1_000,
    );
    let plan = sample_plan(&["src/a.rs", "src/b.rs"]);

    // Round 1: raises P1-1 on src/a.rs (SECURITY).
    let r1_critique = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![ReviewIssue {
            id: "P1-1".to_string(),
            severity: IssueSeverity::P1,
            category: "SECURITY".to_string(),
            location: "src/a.rs:1".to_string(),
            description: "missing auth check".to_string(),
            proposed_fix: "enforce auth".to_string(),
        }],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let e1 = evaluate_critique(&task, dir.path(), &cfg, 1, &plan, &r1_critique, &[], &[]);
    assert_eq!(e1.open_issues.len(), 1);
    assert_eq!(e1.open_issues[0].id, "P1-1");

    // Round 2: marks P1-1 as UPHELD, AND raises a brand-new bug in src/b.rs ALSO numbered P1-1!
    let r2_critique = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: vec![ResolvedIssue {
            issue_id: "P1-1".to_string(),
            status: ResolvedStatus::Upheld,
            reason: "auth check still missing".to_string(),
        }],
        issues: vec![ReviewIssue {
            id: "P1-1".to_string(),
            severity: IssueSeverity::P1,
            category: "LOGIC".to_string(),
            location: "src/b.rs:1".to_string(),
            description: "off by one".to_string(),
            proposed_fix: "fix bound".to_string(),
        }],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let e2 = evaluate_critique(
        &task,
        dir.path(),
        &cfg,
        2,
        &plan,
        &r2_critique,
        &e1.open_issues,
        &[(e1.issue_set.clone(), e1.open_issues.len())],
    );
    assert_eq!(
        e2.open_issues.len(),
        2,
        "reusing P1-1 for src/b.rs must NOT erase unresolved src/a.rs blocker: {:?}",
        e2.open_issues
    );
    assert!(
        e2.open_issues
            .iter()
            .any(|i| i.id == "P1-1" && i.location == "src/a.rs:1"),
        "original UPHELD issue must keep id P1-1: {:?}",
        e2.open_issues
    );
    assert!(
        e2.open_issues
            .iter()
            .any(|i| i.id == "P1-1#r2" && i.location == "src/b.rs:1"),
        "distinct new issue with colliding id must be disambiguated: {:?}",
        e2.open_issues
    );

    // Round 3: clears only P1-1#r2, leaving P1-1 (src/a.rs) unaddressed -> MUST NOT converge!
    let r3_critique = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: vec![ResolvedIssue {
            issue_id: "P1-1#r2".to_string(),
            status: ResolvedStatus::VerifiedFixed,
            reason: "bound fixed".to_string(),
        }],
        issues: Vec::new(),
        verdict: PlanCritiqueVerdict::Converged,
        needs_human_question: None,
    };
    let e3 = evaluate_critique(
        &task,
        dir.path(),
        &cfg,
        3,
        &plan,
        &r3_critique,
        &e2.open_issues,
        &[(e1.issue_set, 1), (e2.issue_set, 2)],
    );
    assert!(
        !e3.converged,
        "must not converge while unresolved src/a.rs P1-1 remains open"
    );
    assert_eq!(e3.open_issues.len(), 1);
    assert_eq!(e3.open_issues[0].location, "src/a.rs:1");

    // Same-reply duplicate ID collision: P1 followed by distinct P0 both numbered P1-1 -> keep BOTH.
    let dup_reply = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![
            ReviewIssue {
                id: "DUP".to_string(),
                severity: IssueSeverity::P1,
                category: "LOGIC".to_string(),
                location: "src/a.rs:1".to_string(),
                description: "first".to_string(),
                proposed_fix: "fix1".to_string(),
            },
            ReviewIssue {
                id: "DUP".to_string(),
                severity: IssueSeverity::P0,
                category: "SECURITY".to_string(),
                location: "src/b.rs:1".to_string(),
                description: "critical p0".to_string(),
                proposed_fix: "fix2".to_string(),
            },
        ],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let e_dup = evaluate_critiques(
        &task,
        dir.path(),
        &cfg,
        1,
        &plan,
        &[("a", &dup_reply)],
        &[],
        &[],
    );
    assert_eq!(e_dup.open_issues.len(), 2);
    assert!(
        e_dup
            .open_issues
            .iter()
            .any(|i| i.severity == IssueSeverity::P0 && i.location == "src/b.rs:1"),
        "duplicate ID in one reply must never drop P0: {:?}",
        e_dup.open_issues
    );
}

#[test]
fn had_multi_challenger_tracks_panel_even_on_checklist_only_failure() {
    let plan = sample_plan(&["src/a.rs"]);
    let author_ev = FactoryEvent::new(
        EventKind::PlanDebateTurn,
        json!({
            "round": 1, "role": "author", "ok": true,
            "plan_contract_hash": "h1", "plan_contract": plan, "run_id": "r1"
        })
        .to_string(),
        10,
    )
    .for_task("t1");
    let multi_checklist_fail = FactoryEvent::new(
        EventKind::PlanDebateTurn,
        json!({
            "round": 1, "role": "challenger", "ok": true,
            "verdict": "REVISE", "converged": false, "stalled": false,
            "open_count": 0, "open_issues": [],
            "failed_checks": ["[grok] checklist item PLAN-TEST failed"],
            "challengers": [
                {"id": "antigravity", "verdict": "CONVERGED", "issues_count": 0},
                {"id": "grok", "verdict": "REVISE", "issues_count": 0}
            ]
        })
        .to_string(),
        20,
    )
    .for_task("t1");
    // Events supplied newest-first.
    let snap = replay_debate_state(&[multi_checklist_fail, author_ev.clone()]);
    assert!(
        snap.had_multi_challenger,
        "multi-challenger round with checklist-only failure must keep full panel"
    );

    let single_with_colon = FactoryEvent::new(
        EventKind::PlanDebateTurn,
        json!({
            "round": 1, "role": "challenger", "ok": true,
            "verdict": "REVISE", "converged": false, "stalled": false,
            "open_count": 1,
            "open_issues": [{
                "id": "AC:1", "severity": "P1", "category": "LOGIC",
                "location": "src/a.rs:1", "description": "d", "proposed_fix": "f"
            }]
        })
        .to_string(),
        20,
    )
    .for_task("t1");
    let snap_single = replay_debate_state(&[single_with_colon, author_ev]);
    assert!(
        !snap_single.had_multi_challenger,
        "single challenger using ':' in issue id must not flip had_multi_challenger"
    );
}

#[test]
fn adjudication_object_guard_handles_compact_mixed_long_and_unquoted_verdicts() {
    let i1 = ReviewIssue {
        id: "P1-1".to_string(),
        severity: IssueSeverity::P1,
        category: "LOGIC".to_string(),
        location: "src/a.rs:1".to_string(),
        description: "bug 1".to_string(),
        proposed_fix: "fix 1".to_string(),
    };
    let i2 = ReviewIssue {
        id: "P1-2".to_string(),
        severity: IssueSeverity::P1,
        category: "LOGIC".to_string(),
        location: "src/b.rs:1".to_string(),
        description: "bug 2".to_string(),
        proposed_fix: "fix 2".to_string(),
    };
    let issues = vec![i1.clone(), i2.clone()];

    // Case 1: Compact mixed JSON where P1-1 was REBUT and P1-2 was CONCUR.
    // Faithful repair keeping P1-2 and dropping P1-1 must be ALLOWED (no neighbor bleed).
    let compact_mixed = r#"{"verdicts":[{"issue_id":"P1-1","decision":"REBUT","evidence":"src/a.rs:1","reason":"false"},{"issue_id":"P1-2","decision":"CONCUR","reason":"real",}]}"#;
    let faithful_repair = AdjudicationResult {
        surviving_issues: vec![i2.clone()],
        dropped_p1_issues: vec![(i1.clone(), "REBUT".to_string())],
        upheld_reasons: vec!["P1-2: CONCUR".to_string()],
    };
    assert!(
        !repair_downgraded_prior_concur(compact_mixed, &issues, &faithful_repair),
        "compact mixed JSON faithful repair must not falsely trip on neighbor CONCUR"
    );

    // Case 2: Long (>300 chars) reason between issue_id and CONCUR on P1-1; repair tries to REBUT P1-1
    // while keeping P1-2 -> MUST be REJECTED.
    let pad = "a".repeat(400);
    let long_concur = format!(
        r#"{{"verdicts":[{{"issue_id":"P1-1","reason":"{pad}","decision":"CONCUR",}},{{"issue_id":"P1-2","decision":"CONCUR","reason":"real"}}]}}"#
    );
    assert!(
        repair_downgraded_prior_concur(&long_concur, &issues, &faithful_repair),
        "long field between issue_id and CONCUR must still catch downgrade"
    );

    // Case 3: Unquoted prose `P1-1 decision: CONCUR` -> repair drops P1-1 -> MUST be REJECTED.
    let unquoted = "P1-1 decision: CONCUR (missing validation)\nP1-2 decision: CONCUR (real)\n";
    assert!(
        repair_downgraded_prior_concur(unquoted, &issues, &faithful_repair),
        "unquoted decision: CONCUR must catch downgrade"
    );

    // Case 4 (Grok R5 P1-1): Braces inside a quoted reason string (`"use {x}"`) next to a flat
    // sibling MUST NOT exclude the verdict object from CONCUR detection.
    let braced_reason = r#"{"verdicts":[{"issue_id":"P1-1","decision":"CONCUR","reason":"if x { return y; } is unguarded",},{"issue_id":"P1-2","decision":"CONCUR","reason":"real"}]}"#;
    assert!(
        repair_downgraded_prior_concur(braced_reason, &issues, &faithful_repair),
        "braces inside quoted reason string must still catch CONCUR -> REBUT downgrade"
    );

    // Case 5 (Claude R5 P2-2): Cross-referencing P1-1 inside P1-2's CONCUR reason while P1-1
    // itself was originally REBUT must NOT falsely reject a faithful repair that drops P1-1.
    let cross_ref = r#"{"verdicts":[{"issue_id":"P1-1","decision":"REBUT","evidence":"src/a.rs:1","reason":"safe"},{"issue_id":"P1-2","decision":"CONCUR","reason":"unlike P1-1 this really fails",}]}"#;
    assert!(
        !repair_downgraded_prior_concur(cross_ref, &issues, &faithful_repair),
        "cross-reference to P1-1 inside P1-2 CONCUR reason must not falsely reject dropping P1-1"
    );

    // Case 6 (Grok R5 P1-1): Nested sub-object inside verdict (`"meta": {"line": 1}`) must
    // still catch CONCUR on the enclosing verdict object.
    let nested_obj = r#"{"verdicts":[{"issue_id":"P1-1","decision":"CONCUR","meta":{"line":1},"reason":"bug",},{"issue_id":"P1-2","decision":"CONCUR","reason":"real"}]}"#;
    assert!(
        repair_downgraded_prior_concur(nested_obj, &issues, &faithful_repair),
        "nested sub-object inside CONCUR verdict must still catch downgrade"
    );
}

#[test]
fn multi_segment_numeric_location_suffix_is_preserved_in_evaluation() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/a.rs"), "pub fn a() {}\n").unwrap();
    let cfg = RepoConfig::default();
    let task = Task::new_root(
        "t-loc3",
        dir.path().to_str().unwrap(),
        "3-segment line suffix",
        ImmutableSpec {
            description: "Check path:10:20:30".to_string(),
            acceptance: vec!["works".to_string()],
        },
        Priority::P1,
        1_000,
    );
    let plan = sample_plan(&["src/a.rs"]);
    let critique = PlanCritique {
        checklist: full_passing_checklist(1),
        resolved_from_previous: Vec::new(),
        issues: vec![ReviewIssue {
            id: "P1-1".to_string(),
            severity: IssueSeverity::P1,
            category: "LOGIC".to_string(),
            location: "src/a.rs:10:20:30".to_string(),
            description: "bug".to_string(),
            proposed_fix: "fix".to_string(),
        }],
        verdict: PlanCritiqueVerdict::Revise,
        needs_human_question: None,
    };
    let eval = evaluate_critique(&task, dir.path(), &cfg, 1, &plan, &critique, &[], &[]);
    assert_eq!(eval.open_issues.len(), 1);
    assert!(eval.dropped_locations.is_empty());
}
