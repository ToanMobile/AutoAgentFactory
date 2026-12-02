//! Regression tests for P0-P3 consensus fixes (Goi 1, 2, 3).

use aaf_domain::blocked::BlockedReason;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::gate::{
    GateMode, GateStatus, GoldenScore, HeadLockReport, LockStatus, Receipt, StoreComplianceReport,
};
use aaf_domain::pipeline::{
    IssueSeverity, PlanContract, PlanFileChange, ReviewIssue, ReviewerConfig, canonical_provider,
};
use aaf_domain::ports::EventSink;
use aaf_fp::PartialAuditRecord;
use serde_json::json;

use super::world::World;
use crate::cross_audit::GOLDEN_IDS;
use crate::cross_audit::dual_verdict::{
    DualReviewerOutcome, PLAN_OMISSION_ID, build_dual_checklist, parse_and_validate_dual_review,
    parse_and_validate_dual_review_with_spec,
};
use crate::db::is_ladder_reset_event;
use crate::factory::dual_audit::finalize_dual_review_round;
use crate::factory::finish::is_transient_slot_starvation;
use crate::factory::prompt::build_prompt;
use crate::factory::unblock::{audit_fails_since_reset, ladder};
use crate::factory::worker::{GateJob, Next};
use crate::factory::{Deps, is_repo_frozen};
use crate::git::TaskWorktree;
use crate::plan_debate::state::is_human_unblock_event;
use crate::proof::{ProofBlockKind, classify_proof_env_block};
use crate::unblocker::classify;

fn sample_receipt(tree_fp: &str, config_hash: &str) -> Receipt {
    Receipt {
        schema_version: 2,
        repo_root: "/repo".to_string(),
        tree_fp: tree_fp.to_string(),
        base_sha: Some("abc123".to_string()),
        head_sha: Some("def456".to_string()),
        config_hash: config_hash.to_string(),
        mode: GateMode::Scoped,
        status: GateStatus::Clear,
        commands: Vec::new(),
        head_lock: HeadLockReport {
            status: LockStatus::Clear,
            lock_fp: String::new(),
            locked_changes: Vec::new(),
            approval: None,
        },
        static_findings: Vec::new(),
        suppressions: 0,
        store_compliance: StoreComplianceReport::not_applicable(),
        reasons: Vec::new(),
        strip_compiler_wrappers: false,
        created_at: 10,
    }
}

fn partial_fail(id: &str, exec: &str, crit_scores: [u8; 7], issue_id: &str) -> PartialAuditRecord {
    let scores: Vec<GoldenScore> = GOLDEN_IDS
        .iter()
        .zip(crit_scores)
        .map(|(gid, score)| GoldenScore {
            id: (*gid).into(),
            score,
            deduction_reason: if score < 100 {
                "gap".into()
            } else {
                String::new()
            },
        })
        .collect();
    let avg = u8::try_from(crit_scores.iter().map(|&v| u32::from(v)).sum::<u32>() / 7).unwrap();
    PartialAuditRecord {
        repo_root: "/fake/wt/t1".into(),
        tree_fp: "fp1".into(),
        base_sha: "abc123".into(),
        config_hash: "cfg1".into(),
        plan_contract_hash: String::new(),
        reviewer_id: id.into(),
        executor: exec.into(),
        canonical_provider: canonical_provider(exec),
        model: "m".into(),
        effort: "high".into(),
        verdict: "FAIL".into(),
        p0: 0,
        p1: 1,
        p2: 0,
        mechanical_score: 100,
        llm_average: Some(avg),
        effective_score: avg,
        scores,
        issues: vec![ReviewIssue {
            id: issue_id.into(),
            severity: IssueSeverity::P1,
            category: issue_id.into(),
            location: "src/lib.rs:1".into(),
            description: format!("{issue_id} defect"),
            proposed_fix: "fix".into(),
        }],
        created_at: 100,
    }
}

#[test]
fn p0_1_1_and_1_3_dual_reject_sets_audit_rejected_and_effective_score() {
    let mut world = World::new();
    world.repo.cross_audit.dual_review = true;
    world.repo.pipeline.max_audit_reworks = 0;
    world.repo.cross_audit.reviewers = vec![
        ReviewerConfig {
            id: "r1".into(),
            executor: "claude".into(),
            executor_cmd: String::new(),
            model: String::new(),
            effort: String::new(),
        },
        ReviewerConfig {
            id: "r2".into(),
            executor: "antigravity".into(),
            executor_cmd: String::new(),
            model: String::new(),
            effort: String::new(),
        },
    ];
    world.add("t1");
    let deps: Deps = world.deps();
    let job = GateJob {
        task_id: "t1".into(),
        worktree: TaskWorktree {
            path: world.tmp.path().join("wt1"),
            branch: "aaf/t1".into(),
        },
        audited: false,
        cached_receipt: None,
    };
    let receipt = sample_receipt("fp1", "cfg1");
    let p1 = partial_fail("r1", "claude", [84; 7], "MISSING-CHECK");
    let p2 = partial_fail("r2", "antigravity", [90; 7], "ERROR-PATH");

    let out = finalize_dual_review_round(&deps, &job, &receipt, &[p1, p2], true).unwrap();
    let signal = match out {
        crate::factory::dual_audit::DualFinalizeResult::Done(Next::Unblock { signal, .. }) => {
            signal
        }
        _ => panic!("expected Next::Unblock on exhausted audit rework"),
    };
    assert!(signal.audit_rejected.is_some());
    assert!(matches!(
        classify(&signal),
        BlockedReason::AuditRejected { .. }
    ));

    let evs = world
        .db
        .events_for_task_by_kinds("t1", &[EventKind::CrossAudit], 5)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&evs[0].payload_json).unwrap();
    assert_eq!(payload["effective_score"].as_u64(), Some(84));
}

#[test]
fn p0_1_2_ladder_reset_handles_plan_approved_and_head_lock_without_breaking_debate() {
    let plan_ev = FactoryEvent::new(
        EventKind::TaskStateChanged,
        json!({ "from": "blocked", "to": "ready", "why": "aaf board unblock", "by": "human", "plan_approved": true }).to_string(),
        20,
    ).for_task("t1");
    assert!(!is_human_unblock_event(&plan_ev));
    assert!(is_ladder_reset_event(&plan_ev));

    let approve_ev = FactoryEvent::new(
        EventKind::TaskStateChanged,
        json!({ "from": "blocked", "to": "gating", "why": "approved", "by": "human", "lock_fp": "abc" }).to_string(),
        30,
    ).for_task("t1");
    assert!(!is_human_unblock_event(&approve_ev));
    assert!(is_ladder_reset_event(&approve_ev));

    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    deps.emit(
        EventKind::CrossAudit,
        "t1",
        json!({ "phase": "post_gate", "verdict": "fail: one" }),
    )
    .unwrap();
    deps.emit(
        EventKind::CrossAudit,
        "t1",
        json!({ "phase": "post_gate", "verdict": "fail: two" }),
    )
    .unwrap();
    assert_eq!(audit_fails_since_reset(&deps, "t1").unwrap(), 2);

    world.db.emit(&plan_ev).unwrap();
    assert_eq!(audit_fails_since_reset(&deps, "t1").unwrap(), 0);
    assert_eq!(world.db.audit_fails_since_reset("t1").unwrap(), 0);
}

#[test]
fn p0_1_4_same_root_dedups_and_repo_freeze_is_isolated() {
    let mut world = World::new();
    world.repo.unblocker.global_freeze_consecutive_fails = 3;
    let deps = world.deps();
    let repo_a = "/repos/alpha";
    let repo_b = "/repos/beta";
    let l = ladder(&deps);
    for _ in 0..5 {
        assert!(
            !l.record_distinct_repo_root_result(repo_a, "root-same", false)
                .unwrap()
        );
    }
    assert!(!is_repo_frozen(&world.db, repo_a, deps.now()).unwrap());

    assert!(
        !l.record_distinct_repo_root_result(repo_a, "r2", false)
            .unwrap()
    );
    assert!(
        l.record_distinct_repo_root_result(repo_a, "r3", false)
            .unwrap()
    );
    assert!(is_repo_frozen(&world.db, repo_a, deps.now()).unwrap());
    assert!(!is_repo_frozen(&world.db, repo_b, deps.now()).unwrap());
}

#[test]
fn p0_1_5_proof_slot_starvation_retries_and_device_errors_classify_unavailable() {
    let mut slot_rec = sample_receipt("fp1", "cfg1");
    slot_rec.status = GateStatus::Blocked;
    // b168 (blind review P2-3): the host's marker, written when it saw the
    // flow's `aaf slot` give up after a measured wait.
    slot_rec.reasons = vec![format!(
        "proof required: proof verification failed: proof flow emulator-smoke failed: {}: exit Some(76): proof: aaf slot busy (no heavy slot within 240s)",
        aaf_domain::proof::PROOF_SLOT_NEVER_GRANTED
    )];
    assert!(is_transient_slot_starvation(&slot_rec));
    assert_eq!(classify_proof_env_block(&slot_rec.reasons), None);
    // The same exit and line from the flow alone prove nothing.
    let mut printed = slot_rec.clone();
    printed.reasons = vec![
        "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(76)): proof: aaf slot busy (no heavy slot within 240s)".into(),
    ];
    assert!(!is_transient_slot_starvation(&printed));

    let shared_uid = vec![
        "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(75)): proof: INSTALL_FAILED_SHARED_USER_INCOMPATIBLE on emulator-5554".into(),
    ];
    assert_eq!(
        classify_proof_env_block(&shared_uid),
        Some(ProofBlockKind::DeviceUnavailable)
    );
}

#[test]
fn p1_3_2_doc_plan_omission_downgrades_to_p2_unless_in_ac_or_code() {
    let world = World::new();
    world.add("t1");
    let task = world.task("t1");
    let checklist = build_dual_checklist(&task.spec, false, true);
    let plan = PlanContract {
        summary: "s".into(),
        tier_assessment: "S".into(),
        tier_reasons: vec!["small".into()],
        files_to_change: vec![
            PlanFileChange {
                path: "src/lib.rs".into(),
                responsibility: "code".into(),
                risk: "low".into(),
                ..Default::default()
            },
            PlanFileChange {
                path: ".agents/memory.md".into(),
                responsibility: "doc note".into(),
                risk: "low".into(),
                ..Default::default()
            },
        ],
        invariants_and_edge_cases: vec![],
        red_green_tests: vec![],
        dispositions: vec![],
        open_questions: vec![],
    };
    let answers: Vec<_> = checklist
        .iter()
        .map(|it| {
            json!({
                "id": it.id,
                "answer": if it.id == PLAN_OMISSION_ID { "yes" } else { "no" },
                "evidence": if it.id == PLAN_OMISSION_ID { ".agents/memory.md" } else { "" },
            })
        })
        .collect();
    let scores: Vec<_> = GOLDEN_IDS
        .iter()
        .map(|id| json!({ "id": id, "score": 95, "deduction_reason": "minor doc gap" }))
        .collect();
    let raw = json!({
        "answers": answers,
        "issues": [{
            "id": "PLAN-OMISSION",
            "severity": "P1",
            "category": "PLAN-OMISSION",
            "location": ".agents/memory.md:1",
            "description": "missing .agents/memory.md",
            "proposed_fix": "update memory"
        }],
        "scores": scores
    })
    .to_string();
    let diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-fn a() {}\n+fn a() { 1; }\n";
    let outcome =
        parse_and_validate_dual_review(&raw, &checklist, diff, Some(&plan), true, 90, 85, 100);
    match outcome {
        DualReviewerOutcome::Pass { p2_issues, .. } => {
            assert_eq!(p2_issues.len(), 1);
            assert_eq!(p2_issues[0].severity, IssueSeverity::P2);
        }
        other => panic!("expected Pass with downgraded P2 doc omission, got {other:?}"),
    }

    // Doc explicitly named in AC must remain blocking Fail.
    let mut ac_task = world.task("t1");
    ac_task.spec.acceptance.push("Update docs/spec.md".into());
    let ac_checklist = build_dual_checklist(&ac_task.spec, false, true);
    let mut ac_plan = plan.clone();
    ac_plan.files_to_change.push(PlanFileChange {
        path: "docs/spec.md".into(),
        responsibility: "spec".into(),
        risk: "low".into(),
        ..Default::default()
    });
    let ac_answers: Vec<_> = ac_checklist
        .iter()
        .map(|it| {
            json!({
                "id": it.id,
                "answer": if it.id == PLAN_OMISSION_ID { "yes" } else { "no" },
                "evidence": if it.id == PLAN_OMISSION_ID { "docs/spec.md" } else { "" },
            })
        })
        .collect();
    let ac_raw = json!({
        "answers": ac_answers,
        "issues": [{
            "id": "PLAN-OMISSION",
            "severity": "P1",
            "category": "PLAN-OMISSION",
            "location": "docs/spec.md:1",
            "description": "missing docs/spec.md",
            "proposed_fix": "update spec"
        }],
        "scores": scores
    })
    .to_string();
    let ac_out = parse_and_validate_dual_review_with_spec(
        &ac_raw,
        &ac_checklist,
        diff,
        Some(&ac_plan),
        true,
        90,
        85,
        100,
        &ac_task.spec.acceptance,
        crate::cross_audit::prompt::MAX_DIFF_BYTES,
    );
    assert!(
        matches!(ac_out, DualReviewerOutcome::Fail { .. }),
        "{ac_out:?}"
    );

    // Code file omission stays blocking Fail even when not in AC.
    let mut code_plan = plan;
    code_plan.files_to_change.push(PlanFileChange {
        path: "src/missing.rs".into(),
        responsibility: "missing code".into(),
        risk: "med".into(),
        ..Default::default()
    });
    let code_answers: Vec<_> = checklist
        .iter()
        .map(|it| {
            json!({
                "id": it.id,
                "answer": if it.id == PLAN_OMISSION_ID { "yes" } else { "no" },
                "evidence": if it.id == PLAN_OMISSION_ID { "src/missing.rs" } else { "" },
            })
        })
        .collect();
    let code_raw = json!({
        "answers": code_answers,
        "issues": [{
            "id": "PLAN-OMISSION",
            "severity": "P1",
            "category": "PLAN-OMISSION",
            "location": "src/missing.rs:1",
            "description": "missing src/missing.rs",
            "proposed_fix": "add missing.rs"
        }],
        "scores": scores
    })
    .to_string();
    let code_out = parse_and_validate_dual_review(
        &code_raw,
        &checklist,
        diff,
        Some(&code_plan),
        true,
        90,
        85,
        100,
    );
    assert!(
        matches!(code_out, DualReviewerOutcome::Fail { .. }),
        "{code_out:?}"
    );
}

#[test]
fn p1_3_3_cross_audit_rework_prompt_includes_directive() {
    let world = World::new();
    world.add("t1");
    let mut t = world.task("t1");
    assert!(!build_prompt(&t, "aaf/t1").contains("Cross-Audit Rework Required"));
    t.context_notes
        .push("post_audit_findings: MISSING-CHECK".into());
    let rework_prompt = build_prompt(&t, "aaf/t1");
    assert!(rework_prompt.contains("Cross-Audit Rework Required"));
    assert!(rework_prompt.contains("working tree is clean only because"));
}

/// R20 (live GeelyEx2 t-e609177c-s3): `test_scoped` waited for a heavy slot,
/// was admitted late, printed build output and then hit its timeout. Most
/// of its time went to waiting: starvation, retried, not the change.
#[test]
fn a_timeout_after_a_late_slot_admission_is_slot_starvation() {
    use aaf_domain::gate::{CommandResult, GateStatus};

    let tree = std::path::Path::new("/wt/t-late");
    let mut starved = super::fakes::receipt(
        tree,
        GateStatus::Blocked,
        vec!["command test_scoped timed out".into()],
    );
    // Plan v2 item 1: the clock stopped while `aaf slot` waited; a command
    // that still timed out spent its whole budget waiting, as the host saw.
    starved.commands.push(CommandResult {
        name: "test_scoped".into(),
        command: "bash scripts/aaf_scoped_test.sh".into(),
        exit_code: None,
        timed_out: true,
        duration_ms: 1_800_509,
        log_tail: "aaf slot: ./gradlew: waiting for a heavy slot, 1800s\n".into(),
        slot_wait_ms: 1_800_000,
        slot_waiting_at_kill: true,
    });
    assert!(is_transient_slot_starvation(&starved));

    // b168 (blind review P2-1): a long wait, then the slot was granted and
    // the command hung for its whole budget: its own timeout, not the queue.
    let mut admitted = starved.clone();
    admitted.commands[0].slot_wait_ms = 1_620_000;
    admitted.commands[0].slot_waiting_at_kill = false;
    assert!(!is_transient_slot_starvation(&admitted));

    // A command that got its budget after a short wait is the change's own
    // timeout.
    let mut slow = starved.clone();
    slow.commands[0].slot_wait_ms = 30_000;
    slow.commands[0].slot_waiting_at_kill = false;
    assert!(!is_transient_slot_starvation(&slow));

    // Reviewers (R21 plan): what the command printed is the repository's to
    // choose; slot lines with no wait the host measured prove nothing.
    let mut spoofed = starved.clone();
    spoofed.commands[0].slot_wait_ms = 0;
    spoofed.commands[0].log_tail =
        "aaf slot: ./gradlew: waiting for the Gradle pool lock another build holds, 900s\n\
         aaf slot: ./gradlew: admitted to heavy slot 0 after 1400s\n"
            .into();
    assert!(!is_transient_slot_starvation(&spoofed));
}
