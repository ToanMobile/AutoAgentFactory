//! Blind reviewer turn (`run_reviewer_turn`) and Cross-Adjudication turn
//! (`run_adjudicate_turn`) execution helpers for [`super`].

use aaf_domain::budget::BudgetCheck;
use aaf_domain::event::EventKind;
use aaf_domain::gate::Receipt;
use aaf_domain::pipeline::{IssueSeverity, ReviewIssue, ReviewerConfig, canonical_provider};
use aaf_domain::ports::{AgentOutcome, PortResult};
use aaf_domain::task::Task;
use aaf_fp::PartialAuditRecord;
use serde_json::json;

use super::matrix::{collect_score_issues, summarize_issues, to_verdict_rec};
use super::review_inputs::ReviewInputs;
use super::{
    PartialTurnResult, build_adjudicated_record, canon_root, dual_audit_satisfies_policy,
    dual_mech_score, dual_mech_score_with, emit_adjudicate_fail, fp_io, sign_and_emit_pass,
};
use crate::cross_audit::AUDIT_EXECUTOR;
use crate::cross_audit::dual_verdict::{
    ChecklistItem, DualReviewerOutcome, adjudicate_json_schema, analyze_plan_conformance,
    build_adjudicate_prompt_with_limit, build_dual_checklist_with_oracle_red,
    build_dual_review_prompt_with_conformance, can_use_compact_format_repair,
    dual_review_json_schema, evaluate_adjudication, names_dual_blocker,
    parse_and_validate_dual_review_with_spec, repair_downgraded_prior_concur,
};
use crate::cross_audit::prompt::{
    PRIOR_BEGIN, PRIOR_END, clip_repair_prior, neutralise, summarize_diff_for_audit,
};
use crate::factory::audit_backend::handle_audit_limit;
use crate::factory::audit_turn::{
    is_max_turns_exhausted, max_turns_wrap_up_prompt, reviewer_infra_next_with,
    short_circuit_audit_reason_with_limit, with_clean_tree,
};
use crate::factory::plan_job;
use crate::factory::ports::Grant;
use crate::factory::post_audit;
use crate::factory::stage_router::StageTarget;
use crate::factory::worker::{self, GateJob, Next};
use crate::factory::{Deps, unblock};
use crate::git::TaskWorktree;

const DUAL_REVIEW_MAX_TURNS: u32 = 24;
const DUAL_REVIEW_TIER_S_MAX_TURNS: u32 = 12;
const DUAL_REPAIR_MAX_TURNS: u32 = 8;
const DUAL_COMPACT_REPAIR_MAX_TURNS: u32 = 3;
const DUAL_ADJUDICATE_MAX_TURNS: u32 = 12;
const DUAL_REPAIR_PRIOR_CHARS: usize = 12_000;

fn build_compact_format_repair_prompt(
    checklist: &[ChecklistItem],
    score_gate: bool,
    schema: &str,
    reason: &str,
    clipped: &str,
) -> String {
    let ids = checklist
        .iter()
        .map(|it| it.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let score_hint = if score_gate {
        " Include all 7 golden scores G1..G7 (integer 0..=100; any score <100 requires non-empty `deduction_reason`)."
    } else {
        ""
    };
    format!(
        "READ-ONLY JSON FORMAT REPAIR ONLY. Do NOT call any tools (no Read/Grep/Glob/Bash) and \
         do NOT change your substantive findings or downgrade any prior blocking finding to PASS. \
         Re-emit your previous reply as ONE strict JSON object matching the schema below.\n\
         Required checklist ids (answer each exactly once with \"yes\" or \"no\"): {ids}.{score_hint}\n\
         Schema:\n{schema}\n\
         {PRIOR_BEGIN}\n\
         Parse error: {}\n{}\n{PRIOR_END}\n",
        neutralise(reason),
        neutralise(clipped)
    )
}

#[allow(clippy::too_many_arguments)]
fn run_clean_turn(
    deps: &Deps,
    target: &StageTarget,
    task: &Task,
    clean_tree: &TaskWorktree,
    prompt: String,
    schema: String,
    max_turns: u32,
    grant: &Grant,
) -> PortResult<Result<(String, AgentOutcome), Next>> {
    let mut run = worker::begin_run_with(
        deps,
        task,
        clean_tree,
        AUDIT_EXECUTOR,
        target.provider_kind,
        grant,
        target.hook_required,
        &*target.accounts,
    )?;
    run.request.sandbox.read_only = true;
    run.request.prompt = prompt;
    run.request.json_schema = (!schema.trim().is_empty()).then_some(schema);
    run.request.max_turns = Some(max_turns);
    let out = worker::invoke_runner_with(deps, &*target.runner, task, &run)?;
    if let Some(hit) = out.limit_hit {
        return Ok(Err(handle_audit_limit(
            deps,
            &*target.accounts,
            &task.id,
            grant,
            &hit,
        )?));
    }
    if let Some(infra) = out.infra {
        return Ok(Err(reviewer_infra_next_with(
            deps,
            &task.id,
            grant,
            &*target.accounts,
            &infra,
        )?));
    }
    Ok(Ok((run.request.run_id, out)))
}

fn make_partial_record(
    job: &GateJob,
    receipt: &Receipt,
    plan_hash: &str,
    rev: &ReviewerConfig,
    mech: u8,
    outcome: DualReviewerOutcome,
    now: i64,
) -> (PartialAuditRecord, Vec<String>, bool) {
    let (verdict, scores, llm_average, issues, score_fails, persist) = match outcome {
        DualReviewerOutcome::Pass {
            scores,
            llm_average,
            p2_issues,
        } => (
            "PASS".to_string(),
            scores,
            llm_average,
            p2_issues,
            Vec::new(),
            true,
        ),
        DualReviewerOutcome::Fail {
            mut issues,
            p2_issues,
            scores,
            llm_average,
            score_fail_reasons,
        } => {
            issues.extend(p2_issues);
            (
                "FAIL".to_string(),
                scores,
                llm_average,
                issues,
                score_fail_reasons,
                true,
            )
        }
        DualReviewerOutcome::Inconclusive { reason } => (
            format!("INCONCLUSIVE: {}", unblock::one_line(&reason, 200)),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        ),
    };
    let cnt = |sev| {
        u32::try_from(issues.iter().filter(|i| i.severity == sev).count()).unwrap_or(u32::MAX)
    };
    let rec = PartialAuditRecord {
        repo_root: canon_root(job),
        tree_fp: receipt.tree_fp.clone(),
        base_sha: receipt.base_sha.clone().unwrap_or_default(),
        config_hash: receipt.config_hash.clone(),
        plan_contract_hash: plan_hash.to_string(),
        reviewer_id: rev.id.clone(),
        executor: rev.executor.clone(),
        canonical_provider: canonical_provider(&rev.executor),
        model: rev.model.clone(),
        effort: rev.effort.clone(),
        verdict,
        p0: cnt(IssueSeverity::P0),
        p1: cnt(IssueSeverity::P1),
        p2: cnt(IssueSeverity::P2),
        mechanical_score: mech,
        llm_average,
        effective_score: if persist {
            llm_average.map_or(mech, |a| mech.min(a))
        } else {
            0
        },
        scores,
        issues,
        created_at: now,
    };
    (rec, score_fails, persist)
}

/// Runs one blind reviewer turn in a clean base tree with 1 format-repair retry,
/// signs `audit_partial\0` on PASS/FAIL, and emits `EventKind::DualReviewTurn`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_reviewer_turn(
    deps: &Deps,
    target: &StageTarget,
    reviewer: &ReviewerConfig,
    job: &GateJob,
    receipt: &Receipt,
    plan_hash: &str,
    grant: &Grant,
    inputs: &ReviewInputs,
) -> PortResult<PartialTurnResult> {
    let task = deps.store.get_task(&job.task_id)?;
    let cfg = &inputs.policy;
    let mech = dual_mech_score_with(deps, job, receipt, inputs.proof_ok);
    let raw_diff = match inputs.diff_base.as_deref() {
        None => deps.git.diff(&job.worktree)?,
        Some(base) => deps.git.diff_from(&job.worktree, base)?,
    };
    if let Some(reason) = short_circuit_audit_reason_with_limit(&raw_diff, cfg.max_diff_bytes) {
        let out = DualReviewerOutcome::Inconclusive { reason };
        let (rec, _, _) =
            make_partial_record(job, receipt, plan_hash, reviewer, mech, out, deps.now());
        deps.emit(
            EventKind::DualReviewTurn,
            &task.id,
            json!({
                "reviewer_id": reviewer.id, "executor": reviewer.executor, "verdict": rec.verdict,
                "short_circuited": true, "tree_fp": receipt.tree_fp,
                "config_hash": receipt.config_hash,
            }),
        )?;
        return Ok(PartialTurnResult::Completed(Box::new(rec)));
    }
    let diff = summarize_diff_for_audit(&raw_diff);
    let plan = plan_job::latest_converged_plan(deps, &task.id)?.map(|(p, _)| p);
    let forced_behavioral = post_audit::has_behavioral_red_unproven(receipt);
    let checklist = build_dual_checklist_with_oracle_red(
        &task.spec,
        deps.settings.mobile,
        plan.is_some(),
        forced_behavioral,
    );
    let conformance = plan.as_ref().map(|p| {
        analyze_plan_conformance(
            &diff,
            p,
            &task.scope_paths,
            &deps.settings.repo.gate.head_lock_globs,
        )
    });
    let base_prompt = build_dual_review_prompt_with_conformance(
        &task,
        &diff,
        plan.as_ref(),
        &checklist,
        cfg.score_gate,
        cfg.max_diff_bytes,
        conformance.as_ref(),
    );
    let schema = dual_review_json_schema(cfg.score_gate);
    let (parsed, last_run_id) = match with_clean_tree(deps, |tree| {
        let (mut prompt, mut run_id) = (base_prompt.clone(), String::new());
        let mut active_schema = schema.clone();
        let tier_s_lightweight = crate::factory::stage_router::is_tier_s_lightweight_plan_for_repo(
            &task,
            plan.as_ref(),
            &deps.settings.repo,
            Some(&job.worktree.path),
        );
        let mut max_turns = if tier_s_lightweight {
            DUAL_REVIEW_TIER_S_MAX_TURNS
        } else {
            DUAL_REVIEW_MAX_TURNS
        };
        let mut res = DualReviewerOutcome::Inconclusive {
            reason: "reviewer did not run".to_string(),
        };
        let (mut saw_named_blocker, mut prior_inconclusive) = (false, String::new());
        for attempt in 0..2u8 {
            let (rid, out) = match run_clean_turn(
                deps,
                target,
                &task,
                tree,
                prompt,
                active_schema.clone(),
                max_turns,
                grant,
            )? {
                Ok(pair) => pair,
                Err(next) => return Ok(Err(next)),
            };
            run_id = rid;
            if !out.succeeded() {
                if attempt == 0
                    && is_max_turns_exhausted(&out)
                    && worker::ensure_budget(deps, &task.root_id)?.check() == BudgetCheck::Ok
                {
                    prompt = max_turns_wrap_up_prompt("DUAL-REVIEW", &base_prompt);
                    active_schema = schema.clone();
                    max_turns = DUAL_COMPACT_REPAIR_MAX_TURNS;
                    continue;
                }
                let detail = unblock::one_line(&out.log_tail, 120);
                let reason = if detail.is_empty() {
                    format!(
                        "reviewer failed (code {:?}, timed_out={})",
                        out.exit_code, out.timed_out
                    )
                } else {
                    format!(
                        "reviewer failed (code {:?}, timed_out={}): {detail}",
                        out.exit_code, out.timed_out
                    )
                };
                res = DualReviewerOutcome::Inconclusive { reason };
                break;
            }
            res = parse_and_validate_dual_review_with_spec(
                &out.final_text,
                &checklist,
                &diff,
                plan.as_ref(),
                cfg.score_gate,
                cfg.min_average_score,
                cfg.min_criterion_score,
                mech,
                &task.spec.acceptance,
                cfg.max_diff_bytes,
            );
            if attempt == 1 && saw_named_blocker && matches!(res, DualReviewerOutcome::Pass { .. })
            {
                res = DualReviewerOutcome::Inconclusive {
                    reason: format!(
                        "repair turn attempted to downgrade prior blocking finding to PASS ({prior_inconclusive})"
                    ),
                };
                break;
            }
            if let DualReviewerOutcome::Inconclusive { reason } = &res
                && attempt == 0
                && worker::ensure_budget(deps, &task.root_id)?.check() == BudgetCheck::Ok
            {
                let prior_empty = out.final_text.trim().is_empty();
                let is_citation_err =
                    reason.starts_with("all reported blocking issues failed citation verification");
                if names_dual_blocker(&out.final_text, &checklist) || is_citation_err {
                    saw_named_blocker = true;
                    prior_inconclusive = reason.clone();
                }
                let clipped = clip_repair_prior(&out.final_text, DUAL_REPAIR_PRIOR_CHARS);
                let is_pure_json_syntax_err = (reason
                    .starts_with("no valid dual-review JSON object found")
                    || reason.starts_with("dual-review has multiple JSON objects"))
                    && (!saw_named_blocker || names_dual_blocker(&clipped, &checklist))
                    && can_use_compact_format_repair(&clipped, &checklist, cfg.score_gate);
                if prior_empty {
                    active_schema.clear();
                    max_turns = DUAL_REVIEW_MAX_TURNS;
                    prompt = format!(
                        "{base_prompt}\n\nYour previous reply was empty. Re-check the supplied \
                         DIFF and reply with ONE strict JSON object matching the schema.\n\
                         {PRIOR_BEGIN}\nParse error: {}\n{PRIOR_END}\n",
                        neutralise(reason)
                    );
                } else if is_pure_json_syntax_err {
                    max_turns = DUAL_COMPACT_REPAIR_MAX_TURNS;
                    prompt = build_compact_format_repair_prompt(
                        &checklist,
                        cfg.score_gate,
                        &active_schema,
                        reason,
                        &clipped,
                    );
                } else {
                    max_turns = DUAL_REPAIR_MAX_TURNS;
                    let extra = if is_citation_err {
                        " Put ONLY the exact repo-relative `path:line` inside `location` (wrap \
                         paths containing commas or spaces in backticks) and put explanations in \
                         `description`."
                    } else {
                        ""
                    };
                    prompt = format!(
                        "{base_prompt}\n\nYour previous reply failed validation. Fix the \
                         JSON/checklist/citation error directly using the supplied DIFF without \
                         re-scanning the repository.{extra} Reply with ONE strict JSON object \
                         matching the schema.\n{PRIOR_BEGIN}\nParse error: {}\n{}\n{PRIOR_END}\n",
                        neutralise(reason),
                        neutralise(&clipped)
                    );
                }
            } else {
                break;
            }
        }
        Ok(Ok((res, run_id)))
    })? {
        Ok(pair) => pair,
        Err(next) => return Ok(PartialTurnResult::Deferred(next)),
    };
    let (rec, score_fails, persist) =
        make_partial_record(job, receipt, plan_hash, reviewer, mech, parsed, deps.now());
    if persist {
        let key = aaf_fp::load_or_create_key(&deps.settings.data_dir).map_err(fp_io)?;
        aaf_fp::write_partial_audit(&deps.settings.data_dir, &key, &job.worktree.path, &rec)
            .map_err(fp_io)?;
    }
    deps.emit(
        EventKind::DualReviewTurn,
        &task.id,
        json!({
            "reviewer_id": rec.reviewer_id, "executor": rec.executor,
            "canonical_provider": rec.canonical_provider, "model": rec.model,
            "effort": rec.effort, "verdict": rec.verdict, "p0": rec.p0, "p1": rec.p1, "p2": rec.p2,
            "mechanical_score": rec.mechanical_score, "llm_average": rec.llm_average,
            "effective_score": rec.effective_score, "score_fail_reasons": score_fails,
            "tree_fp": receipt.tree_fp, "config_hash": receipt.config_hash,
            "plan_contract_hash": plan_hash, "run_id": last_run_id,
        }),
    )?;
    Ok(PartialTurnResult::Completed(Box::new(rec)))
}

/// Runs the single Cross-Adjudication turn (Branch 4) in a clean base tree.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_adjudicate_turn(
    deps: &Deps,
    target: &StageTarget,
    job: &GateJob,
    receipt: &Receipt,
    plan_hash: &str,
    findings: &[ReviewIssue],
    partials: &[PartialAuditRecord],
    grant: &Grant,
) -> PortResult<Next> {
    let task = deps.store.get_task(&job.task_id)?;
    let diff = summarize_diff_for_audit(&deps.git.diff(&job.worktree)?);
    let plan = plan_job::latest_converged_plan(deps, &task.id)?.map(|(p, _)| p);
    let prompt = build_adjudicate_prompt_with_limit(
        &task,
        &diff,
        plan.as_ref(),
        findings,
        deps.settings.repo.cross_audit.max_diff_bytes,
    );
    let schema = adjudicate_json_schema().to_string();
    let (run_id, adj) = match with_clean_tree(deps, |tree| {
        let first = run_clean_turn(
            deps,
            target,
            &task,
            tree,
            prompt.clone(),
            schema.clone(),
            DUAL_ADJUDICATE_MAX_TURNS,
            grant,
        )?;
        // Out of `--max-turns` while exploring: one 0-tool wrap-up turn, as
        // the reviewer turn gets, before every finding is upheld fail-closed.
        let turn = match first {
            Ok((_, out))
                if !out.succeeded()
                    && is_max_turns_exhausted(&out)
                    && worker::ensure_budget(deps, &task.root_id)?.check() == BudgetCheck::Ok =>
            {
                run_clean_turn(
                    deps,
                    target,
                    &task,
                    tree,
                    max_turns_wrap_up_prompt("ADJUDICATION", &prompt),
                    schema.clone(),
                    DUAL_COMPACT_REPAIR_MAX_TURNS,
                    grant,
                )?
            }
            other => other,
        };
        match turn {
            Ok((rid, out)) => {
                let raw = if out.succeeded() { &out.final_text } else { "" };
                let mut res = evaluate_adjudication(raw, findings, &diff, &job.worktree.path);
                let invalid_json = res
                    .upheld_reasons
                    .first()
                    .is_some_and(|r| r.starts_with("adjudication invalid (fail-closed CONCUR):"));
                if out.succeeded()
                    && !raw.trim().is_empty()
                    && invalid_json
                    && worker::ensure_budget(deps, &task.root_id)?.check() == BudgetCheck::Ok
                {
                    let reason = res
                        .upheld_reasons
                        .first()
                        .map(String::as_str)
                        .unwrap_or("invalid JSON");
                    let repair_prompt = format!(
                        "READ-ONLY ADJUDICATION JSON FORMAT REPAIR ONLY. Do NOT call any tools \
                         and do NOT flip or downgrade any prior CONCUR decision to REBUT. \
                         Re-emit your previous reply as ONE strict JSON object matching:\n{schema}\n\
                         {PRIOR_BEGIN}\nParse error: {}\n{}\n{PRIOR_END}\n",
                        neutralise(reason),
                        neutralise(&clip_repair_prior(raw, DUAL_REPAIR_PRIOR_CHARS)),
                    );
                    match run_clean_turn(
                        deps,
                        target,
                        &task,
                        tree,
                        repair_prompt,
                        schema.clone(),
                        DUAL_COMPACT_REPAIR_MAX_TURNS,
                        grant,
                    )? {
                        Ok((rid2, repair_out)) => {
                            let raw2 = if repair_out.succeeded() {
                                &repair_out.final_text
                            } else {
                                ""
                            };
                            let res2 =
                                evaluate_adjudication(raw2, findings, &diff, &job.worktree.path);
                            let still_invalid = res2.upheld_reasons.first().is_some_and(|r| {
                                r.starts_with("adjudication invalid (fail-closed CONCUR):")
                            });
                            if !still_invalid
                                && !repair_downgraded_prior_concur(raw, findings, &res2)
                            {
                                res = res2;
                                return Ok(Ok((rid2, res)));
                            }
                        }
                        Err(next) => return Ok(Err(next)),
                    }
                }
                Ok(Ok((rid, res)))
            }
            Err(next) => Ok(Err(next)),
        }
    })? {
        Ok(pair) => pair,
        Err(next) => return Ok(next),
    };
    deps.emit(
        EventKind::DualReviewTurn,
        &task.id,
        json!({
            "phase": "adjudicate", "run_id": run_id, "plan_contract_hash": plan_hash,
            "surviving": adj.surviving_issues.len(), "dropped_p1": adj.dropped_p1_issues.len(),
            "upheld_reasons": adj.upheld_reasons,
        }),
    )?;
    let mech = dual_mech_score(deps, job, receipt);
    let cfg = &deps.settings.repo.cross_audit;
    if adj.surviving_issues.is_empty() {
        let recs = partials.iter().map(|p| to_verdict_rec(p, true)).collect();
        let rec = build_adjudicated_record(
            &canon_root(job),
            &receipt.tree_fp,
            &receipt.config_hash,
            mech,
            recs,
            cfg,
            deps.now(),
        );
        if dual_audit_satisfies_policy(&rec, cfg) {
            return sign_and_emit_pass(deps, &task.id, job, receipt, &rec);
        }
        let partial_refs: Vec<&PartialAuditRecord> = partials.iter().collect();
        let score_issues = collect_score_issues(&partial_refs, cfg, mech);
        let rework_issues = if score_issues.is_empty() {
            vec![ReviewIssue {
                id: "score_gate".to_string(),
                severity: IssueSeverity::P1,
                category: "score_gate".to_string(),
                location: String::new(),
                description:
                    "adjudicated dual-review record failed score-gate or policy verification"
                        .to_string(),
                proposed_fix: String::new(),
            }]
        } else {
            score_issues
        };
        let summary = format!(
            "dual-review score gate failed after adjudication: {}",
            summarize_issues(&rework_issues, "dual-review score gate failed")
        );
        return emit_adjudicate_fail(
            deps,
            &task,
            job,
            receipt,
            mech,
            partials,
            &rework_issues,
            &summary,
        );
    }
    let summary = summarize_issues(
        &adj.surviving_issues,
        "adjudication upheld blocking findings",
    );
    emit_adjudicate_fail(
        deps,
        &task,
        job,
        receipt,
        mech,
        partials,
        &adj.surviving_issues,
        &summary,
    )
}
