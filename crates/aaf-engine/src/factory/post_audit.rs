//! Post-gate adversarial cross-audit with optional 7 Golden Standards score
//! gate and HMAC-signed `"audit\0"` verdicts bound to `(repo_root, tree_fp, config_hash)`.

use std::path::Path;

use aaf_domain::config::{AuditScope, CrossAuditConfig};
use aaf_domain::event::EventKind;
use aaf_domain::gate::{PostGateAuditRecord, Receipt};
use aaf_domain::ports::{InfraKind, PortError, PortResult};
use serde_json::json;

mod helpers;

pub use helpers::is_large_diff;
pub(crate) use helpers::{
    MAX_AUTH_WAITS, audit_infra_next, collect_rework_findings, count_auth_waits,
    find_interrupted_post_gate_fail, has_behavioral_red_unproven, is_large_worktree_diff,
    load_verified_audit_verdict, proof_verified,
};
use helpers::{collect_mechanical_findings, reject_post_audit, reject_post_audit_with_findings};

use super::audit_backend::{self, AuditBackend};
use super::audit_turn;
use super::ports::{AccountPool, Grant, Purpose};
use super::rework_filter;
use super::stage_router::ProviderKey;
use super::worker::{self, GateJob, Job, Next, Outcome, PreGateAudit};
use super::{Deps, unblock};
use crate::cross_audit::{
    AuditInput, AuditVerdict, GOLDEN_IDS, MechanicalScoreReport, compute_mechanical_score,
    evaluate_score_gate,
};

/// Runs the post-gate cross-audit worker job and maps any infrastructure error
/// to [`worker::block_infra`].
pub(crate) fn run_post_gate_audit(
    deps: &Deps,
    audit_backend: Option<&AuditBackend>,
    job: GateJob,
    receipt: Receipt,
    pre_audit: Option<Box<PreGateAudit>>,
    grant: &Grant,
) -> Outcome {
    let task_id = job.task_id.clone();
    match execute_post_gate_audit(deps, audit_backend, job, receipt, pre_audit, grant) {
        Ok(next) => Outcome {
            task_id,
            provider: ProviderKey::from_executor("default"),
            next,
            error: None,
        },
        Err(err) => worker::block_infra(deps, &task_id, &err.to_string()),
    }
}

fn mech_score(deps: &Deps, tree: &Path, receipt: &Receipt, same: bool) -> MechanicalScoreReport {
    let cfg = &deps.settings.repo.cross_audit;
    compute_mechanical_score(
        receipt,
        proof_verified(deps, tree, receipt),
        cfg.require_different_provider,
        same,
    )
}

fn acquire_primary_fallback_grant(deps: &Deps, task_id: &str) -> PortResult<Option<Grant>> {
    if let Some(grant) = deps.accounts.acquire_for(task_id, Purpose::Audit)? {
        return Ok(Some(grant));
    }
    Ok(deps
        .accounts
        .profiles()?
        .is_empty()
        .then(|| Grant::new(None, None)))
}

fn audit_satisfies_policy(record: &PostGateAuditRecord, cfg: &CrossAuditConfig) -> bool {
    if cfg.dual_review {
        return super::dual_audit::dual_audit_satisfies_policy(record, cfg);
    }
    if record.verdict != "PASS" {
        return false;
    }
    if !cfg.score_gate {
        return true;
    }
    let mech = MechanicalScoreReport {
        score: record.mechanical_score,
        reasons: Vec::new(),
        same_account_warning: false,
    };
    let eval = evaluate_score_gate(
        &mech,
        &record.scores,
        cfg.min_average_score,
        cfg.min_criterion_score,
    );
    eval.passed
        && record.effective_score >= cfg.min_average_score
        && record.llm_average == eval.llm_average
}

/// True when a `Verdict::Clear` task still requires a post-gate cross-audit
/// under `[cross_audit]` policy (or forced by oracle `behavioral_red_unproven`)
/// and does not yet have a signed `"PASS"` verdict covering
/// `(repo_root, tree_fp, config_hash)`.
pub(crate) fn needs_post_gate_audit(deps: &Deps, job: &GateJob, receipt: &Receipt) -> bool {
    let forced_behavioral = has_behavioral_red_unproven(receipt);
    let cfg = &deps.settings.repo.cross_audit;
    if !forced_behavioral
        && !cfg.dual_review
        && cfg.audit_scope == AuditScope::HeadLock
        && !cfg.score_gate
    {
        return false;
    }
    if let Some(record) = load_verified_audit_verdict(deps, &job.worktree.path, receipt)
        && audit_satisfies_policy(&record, cfg)
    {
        return false;
    }
    forced_behavioral
        || cfg.dual_review
        || cfg.audit_scope == AuditScope::Always
        || cfg.score_gate
        || is_large_worktree_diff(deps, &job.worktree)
}

fn can_reuse_pre_audit(
    pre: &PreGateAudit,
    receipt: &Receipt,
    cfg: &CrossAuditConfig,
    forced_behavioral: bool,
) -> bool {
    // §D.4.1: PreGateAudit MUST NEVER bypass Dual-Review.
    if forced_behavioral || cfg.dual_review {
        return false;
    }
    !pre.tree_fp.is_empty()
        && pre.tree_fp == receipt.tree_fp
        && pre.base_sha == receipt.base_sha
        && (!cfg.score_gate || pre.scores.len() == GOLDEN_IDS.len())
}

fn execute_post_gate_audit(
    deps: &Deps,
    audit_backend: Option<&AuditBackend>,
    job: GateJob,
    receipt: Receipt,
    pre_audit: Option<Box<PreGateAudit>>,
    grant: &Grant,
) -> PortResult<Next> {
    let task = deps.store.get_task(&job.task_id)?;
    let cfg = &deps.settings.repo.cross_audit;
    let forced_behavioral = has_behavioral_red_unproven(&receipt);
    let reusable =
        pre_audit.filter(|pre| can_reuse_pre_audit(pre, &receipt, cfg, forced_behavioral));

    let (audit_provider, reviewer, same_account, pre_mech, verdict, diff_truncated, scores) =
        if let Some(pre) = reusable {
            (
                pre.audit_provider,
                pre.reviewer,
                pre.same_account,
                None,
                AuditVerdict::Pass { warnings: vec![] },
                false,
                pre.scores,
            )
        } else {
            if let Some(reused) = find_interrupted_post_gate_fail(deps, &task.id, &receipt, cfg)? {
                deps.emit(
                    EventKind::CrossAudit,
                    &task.id,
                    json!({
                        "phase": "post_gate",
                        "verdict": reused.verdict,
                        "tree_fp": receipt.tree_fp,
                        "config_hash": receipt.config_hash,
                        "reused_from": reused.event_id,
                        "findings": reused.findings,
                    }),
                )?;
                if let Some(next) = unblock::handle_audit_failure(deps, &task, &reused.findings)? {
                    return Ok(next);
                }
                return reject_post_audit_with_findings(
                    deps,
                    task.id,
                    job.worktree,
                    &reused.verdict,
                    &reused.findings,
                );
            }
            let (mut audit_provider, mut reviewer, mut same_account) =
                match audit_backend::resolve_task_audit_context(
                    deps,
                    audit_backend,
                    &task.id,
                    grant,
                )? {
                    Ok(ctx) => ctx,
                    Err(why) => {
                        unblock::block_untried(deps, &task.id, &why)?;
                        return Ok(Next::Blocked);
                    }
                };
            let input = AuditInput {
                spec: task.spec.clone(),
                diff: deps.git.diff(&job.worktree)?,
                mobile: deps.settings.mobile,
            };
            if let Some(reason) =
                audit_turn::short_circuit_audit_reason_with_limit(&input.diff, cfg.max_diff_bytes)
            {
                deps.emit(EventKind::CrossAudit, &task.id, json!({
                    "phase": "post_gate", "verdict": reason, "provider": audit_provider,
                    "reviewer": reviewer, "same_account": same_account,
                    "tree_fp": receipt.tree_fp, "config_hash": receipt.config_hash, "short_circuited": true,
                }))?;
                return reject_post_audit(deps, task.id, job.worktree, &reason);
            }
            let mut pre_mech = cfg
                .score_gate
                .then(|| mech_score(deps, &job.worktree.path, &receipt, same_account));
            if let Some(ref mech) = pre_mech
                && mech.score < cfg.min_average_score
            {
                let mut reasons = mech.reasons.clone();
                reasons.push(format!(
                    "mechanical score {} is below minimum {}",
                    mech.score, cfg.min_average_score
                ));
                let event_verdict = format!("fail: {}", reasons.join("; "));
                deps.emit(EventKind::CrossAudit, &task.id, json!({
                    "phase": "post_gate", "verdict": event_verdict, "provider": audit_provider,
                    "reviewer": reviewer, "same_account": same_account, "mechanical_score": mech.score,
                    "llm_average": Option::<u8>::None, "effective_score": mech.score,
                    "scores": serde_json::Value::Array(Vec::new()), "reasons": reasons,
                    "tree_fp": receipt.tree_fp, "config_hash": receipt.config_hash, "short_circuited": true,
                }))?;
                let findings = collect_mechanical_findings(&receipt, mech, cfg.min_average_score);
                if let Some(next) = unblock::handle_audit_failure(deps, &task, &findings)? {
                    return Ok(next);
                }
                return reject_post_audit_with_findings(
                    deps,
                    task.id,
                    job.worktree,
                    &event_verdict,
                    &findings,
                );
            }
            let mut active_accounts: &dyn AccountPool =
                audit_backend::audit_accounts(deps, audit_backend);
            let mut fallback_grant_slot: Option<Grant> = None;
            // R24 (claude P2): a fallback refused for the hard head-lock will be
            // refused again, so the wait must not assume it can run next time.
            let mut fallback_refused = false;
            let (report, infra, limit_hit) = audit_turn::with_clean_tree(deps, |clean_tree| {
                let (mut report, mut infra, mut limit_hit) =
                    audit_backend::run_auditor_turn_with_oracle_red(
                        deps,
                        audit_backend,
                        &task,
                        &input,
                        clean_tree,
                        grant,
                        cfg.score_gate,
                        forced_behavioral,
                    )?;
                if audit_backend.is_some()
                    && !cfg.require_different_provider
                    && infra.as_ref().is_some_and(|i| i.kind == InfraKind::Auth)
                    && let Some(fb_grant) = acquire_primary_fallback_grant(deps, &task.id)?
                {
                    let fb_ctx =
                        audit_backend::resolve_task_audit_context(deps, None, &task.id, &fb_grant)?;
                    if let Ok((fb_provider, fb_reviewer, fb_same)) = fb_ctx {
                        // A hard head-lock needs an independent auditor: the
                        // fallback is refused when it shares the implementer's
                        // account, and the auditor's own failure stands.
                        if !(receipt.head_lock.has_hard_lock() && fb_same) {
                            let prev_provider = audit_provider.clone();
                            (audit_provider, reviewer, same_account) =
                                (fb_provider, fb_reviewer, fb_same);
                            pre_mech = cfg.score_gate.then(|| {
                                mech_score(deps, &job.worktree.path, &receipt, same_account)
                            });
                            deps.emit(
                                EventKind::CrossAudit,
                                &task.id,
                                json!({
                                    "phase": "post_gate", "verdict": "auth_fallback",
                                    "fallback_from": prev_provider, "provider": audit_provider,
                                    "reviewer": reviewer, "same_account": same_account,
                                }),
                            )?;
                            (report, infra, limit_hit) =
                                audit_backend::run_auditor_turn_with_oracle_red(
                                    deps,
                                    None,
                                    &task,
                                    &input,
                                    clean_tree,
                                    &fb_grant,
                                    cfg.score_gate,
                                    forced_behavioral,
                                )?;
                            active_accounts = &*deps.accounts;
                            fallback_grant_slot = Some(fb_grant);
                        } else {
                            fallback_refused = true;
                        }
                    }
                }
                Ok((report, infra, limit_hit))
            })?;
            let active_grant = fallback_grant_slot.as_ref().unwrap_or(grant);
            if let Some(hit) = limit_hit {
                return audit_backend::handle_audit_limit_for(
                    deps,
                    active_accounts,
                    &task.id,
                    active_grant,
                    &hit,
                    || Job::fresh_post_audit(job, receipt),
                );
            }
            // R23 (agy P2): a refused fallback leaves the other-provider
            // auditor's own failure, which parks the task; only a failure of
            // the fallback run itself is the primary provider's.
            if let Some(infra) = infra {
                return if fallback_grant_slot.is_some() {
                    Ok(audit_turn::non_auth_infra_next(
                        deps,
                        &task.id,
                        active_grant,
                        &infra,
                    ))
                } else {
                    audit_infra_next(deps, &task.id, grant, &infra, fallback_refused)
                };
            }
            (
                audit_provider,
                reviewer,
                same_account,
                pre_mech,
                report.verdict,
                report.diff_truncated,
                report.scores,
            )
        };

    let mech =
        pre_mech.unwrap_or_else(|| mech_score(deps, &job.worktree.path, &receipt, same_account));
    let eval = cfg.score_gate.then(|| {
        evaluate_score_gate(
            &mech,
            &scores,
            cfg.min_average_score,
            cfg.min_criterion_score,
        )
    });
    let llm_average = eval.as_ref().and_then(|e| e.llm_average).or_else(|| {
        let n = u32::try_from(GOLDEN_IDS.len()).unwrap_or(7);
        (scores.len() == GOLDEN_IDS.len()).then(|| {
            let sum: u32 = scores.iter().map(|s| u32::from(s.score)).sum();
            u8::try_from(sum / n).unwrap_or(100)
        })
    });
    let effective_score = eval.as_ref().map_or_else(
        || llm_average.map_or(mech.score, |avg| mech.score.min(avg)),
        |e| e.effective_score,
    );
    let mut reasons = mech.reasons.clone();
    if let Some(ref e) = eval {
        reasons.extend(e.reasons.iter().cloned());
    }
    let passed = verdict.is_pass() && !diff_truncated && eval.as_ref().is_none_or(|e| e.passed);
    let score_gate_failed = verdict.is_pass()
        && !diff_truncated
        && eval
            .as_ref()
            .is_some_and(|e| !e.passed && e.llm_average.is_some());
    let event_verdict = if passed {
        "pass".to_string()
    } else if score_gate_failed {
        format!("fail: {}", reasons.join("; "))
    } else {
        audit_backend::verdict_text(&verdict)
    };
    let tree_fp = receipt.tree_fp.as_str();
    let audited = (&verdict, diff_truncated);
    let retry =
        !passed && audit_backend::retry_inconclusive(deps, &task, audited, "tree_fp", tree_fp)?;
    let explicit_fail =
        !diff_truncated && (matches!(verdict, AuditVerdict::Fail { .. }) || score_gate_failed);
    let mut explicit_findings = Vec::new();
    if explicit_fail {
        explicit_findings =
            collect_rework_findings(&verdict, &scores, &reasons, effective_score, cfg);
        if cfg.score_gate && mech.score < cfg.min_average_score {
            explicit_findings.extend(collect_mechanical_findings(
                &receipt,
                &mech,
                cfg.min_average_score,
            ));
        }
    }

    deps.emit(
        EventKind::CrossAudit,
        &task.id,
        json!({
            "phase": "post_gate",
            "verdict": event_verdict,
            "provider": audit_provider,
            "reviewer": reviewer,
            "same_account": same_account,
            "mechanical_score": mech.score,
            "llm_average": llm_average,
            "effective_score": effective_score,
            "scores": scores,
            "reasons": reasons,
            "findings": explicit_findings,
            "tree_fp": receipt.tree_fp,
            "config_hash": receipt.config_hash,
            "retry": retry,
        }),
    )?;
    if retry {
        return Ok(Next::RetryAudit(Job::fresh_post_audit(job, receipt)));
    }

    if passed {
        let canon =
            std::fs::canonicalize(&job.worktree.path).unwrap_or_else(|_| job.worktree.path.clone());
        let record = PostGateAuditRecord {
            repo_root: canon.to_string_lossy().into_owned(),
            tree_fp: receipt.tree_fp.clone(),
            config_hash: receipt.config_hash.clone(),
            verdict: "PASS".to_string(),
            reviewer,
            same_account,
            mechanical_score: mech.score,
            llm_average,
            effective_score,
            scores,
            adjudicated: false,
            dual_consensus: false,
            reviewers: Vec::new(),
            created_at: deps.now(),
        };
        let io = |err: aaf_fp::FpError| PortError::Io(err.to_string());
        let key = aaf_fp::load_or_create_key(&deps.settings.data_dir).map_err(io)?;
        aaf_fp::write_audit_verdict(&deps.settings.data_dir, &key, &job.worktree.path, &record)
            .map_err(io)?;
        return Ok(Next::Gate(GateJob {
            audited: true,
            cached_receipt: Some(Box::new(receipt)),
            ..job
        }));
    }

    let mut reject_findings = Vec::new();
    if explicit_fail {
        if let Some(next) = unblock::handle_audit_failure(deps, &task, &explicit_findings)? {
            return Ok(next);
        }
        reject_findings = explicit_findings;
    }
    let inconclusive = matches!(verdict, AuditVerdict::Inconclusive { .. });
    if super::infra_retry::block_inconclusive_audit(
        deps,
        &task,
        inconclusive,
        diff_truncated,
        &event_verdict,
    )? {
        return Ok(Next::Blocked);
    }
    let summary = rework_filter::fallback_verdict_summary(&verdict, &event_verdict);
    reject_post_audit_with_findings(deps, task.id, job.worktree, &summary, &reject_findings)
}
