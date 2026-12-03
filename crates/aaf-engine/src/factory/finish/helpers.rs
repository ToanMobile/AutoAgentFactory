//! Receipt, proof, and event helper predicates shared by `finish` and
//! `finish_land`.

use std::path::Path;

use aaf_domain::event::EventKind;
use aaf_domain::gate::{GateStatus, LockStatus, Receipt, Severity, StoreStatus};
use aaf_domain::ports::PortResult;
use serde_json::json;

use super::super::{Deps, post_audit, unblock};
use super::Resolution;
use crate::cross_audit::compute_mechanical_score;
use crate::gate::{
    GIT_TIMEOUT, REASON_TREE_CHANGED, docs_fast::DOCS_FAST_PATH_NOTE, runner::THROTTLE_NOTE,
};
use crate::unblocker::FailureSignal;

pub(in crate::factory) fn receipt_duration_ms(receipt: &Receipt) -> u64 {
    receipt
        .commands
        .iter()
        .fold(0u64, |acc, c| acc.saturating_add(c.duration_ms))
}

pub(in crate::factory) fn gate_payload(
    deps: &Deps,
    worktree: &Path,
    receipt: &Receipt,
    batch_group: Option<u32>,
) -> serde_json::Value {
    let sev = |s: Severity| {
        receipt
            .static_findings
            .iter()
            .filter(|f| f.severity == s)
            .count()
    };
    let passed = receipt.commands.iter().filter(|c| c.passed()).count();
    let duration_ms = receipt_duration_ms(receipt);
    let proof_ok = post_audit::proof_verified(deps, worktree, receipt);
    let score = compute_mechanical_score(receipt, proof_ok, false, false).score;
    let proof_env_block = is_proof_only_block(receipt)
        .then(|| crate::proof::classify_proof_env_block(&receipt.reasons))
        .flatten()
        .map(aaf_domain::proof::ProofBlockKind::as_str);
    json!({
        "status": receipt.status, "reasons": receipt.reasons, "tree_fp": receipt.tree_fp,
        "config_hash": receipt.config_hash, "gated_tree": receipt.repo_root,
        "batched": batch_group.is_some(), "batch_group": batch_group,
        "static_warnings": sev(Severity::Warn), "static_critical": sev(Severity::Critical),
        "store_status": receipt.store_compliance.status,
        "store_warnings": receipt.store_compliance.warnings,
        "store_critical": receipt.store_compliance.critical,
        "store_unresolved": receipt.store_compliance.unresolved.len(),
        "head_lock_status": receipt.head_lock.status, "suppressions": receipt.suppressions,
        "commands_passed": passed, "commands_total": receipt.commands.len(),
        "duration_ms": duration_ms,
        "mechanical_score": score,
        "proof_env_block": proof_env_block,
        // A starved gate is retried; when one is recorded anyway (retries
        // used up) the report counts it as infrastructure, not the change.
        "transient": if super::transient::is_transient_slot_starvation(receipt) {
            Some("slot_starvation")
        } else {
            (super::transient::is_disk_full_red(receipt) && super::super::disk_pause::host_disk_low(deps))
                .then_some("disk_full")
        },
    })
}

pub(in crate::factory) fn is_tree_changed_unverified(receipt: &Receipt) -> bool {
    receipt.status == GateStatus::Unverified
        && receipt
            .reasons
            .iter()
            .any(|r| r.contains(REASON_TREE_CHANGED))
}

pub(in crate::factory) fn tree_changed_failure(
    deps: &Deps,
    task_id: &str,
    worktree: &Path,
    receipt: Receipt,
) -> PortResult<Resolution> {
    // Route `tree changed during gate` to retryable T3 with a dirty-file
    // diagnostic; never auto-commit unsandboxed gate side effects.
    if worktree.join(".git").exists()
        && let Ok(status) = aaf_fp::git(worktree, &["status", "--porcelain"], &[], GIT_TIMEOUT)
    {
        let dirty: Vec<&str> = status
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(10)
            .collect();
        if !dirty.is_empty() {
            let note = format!(
                "tree changed during gate; dirty files: {}",
                dirty.join(", ")
            );
            deps.store
                .append_context_note(task_id, &unblock::one_line(&note, 300), deps.now())?;
        }
    }
    let mut signal = FailureSignal::empty();
    signal.gate = Some(receipt);
    Ok(Resolution::Failed(Box::new(signal)))
}

pub(in crate::factory) fn is_head_lock_only_block(receipt: &Receipt) -> bool {
    if receipt.status != GateStatus::Blocked
        || receipt.head_lock.status != LockStatus::Blocked
        || receipt.head_lock.lock_fp.is_empty()
        || receipt.store_compliance.status == StoreStatus::Blocked
        || receipt
            .static_findings
            .iter()
            .any(|f| f.severity == Severity::Critical)
        || receipt.commands.iter().any(|c| !c.passed())
    {
        return false;
    }
    !receipt.reasons.iter().any(|r| {
        !(r.starts_with("head lock:")
            || r.starts_with("commands skipped:")
            || r.starts_with("warning:")
            || r.starts_with(THROTTLE_NOTE)
            || r.starts_with(DOCS_FAST_PATH_NOTE)
            || r.starts_with("work tree: removed "))
    })
}

pub(super) fn is_proof_only_block(receipt: &Receipt) -> bool {
    if receipt.status != GateStatus::Blocked
        || receipt.head_lock.status == LockStatus::Blocked
        || receipt.store_compliance.status == StoreStatus::Blocked
        || receipt
            .static_findings
            .iter()
            .any(|f| f.severity == Severity::Critical)
        || receipt.commands.iter().any(|c| !c.passed())
        || !receipt
            .reasons
            .iter()
            .any(|r| r.starts_with("proof required:"))
    {
        return false;
    }
    !receipt.reasons.iter().any(|r| {
        !(r.starts_with("proof required:")
            || r.starts_with("commands skipped:")
            || r.starts_with("warning:")
            || r.starts_with(THROTTLE_NOTE)
            || r.starts_with(DOCS_FAST_PATH_NOTE)
            || r.starts_with("work tree: removed "))
    })
}

pub(super) fn has_host_proof_automation(cfg: &aaf_domain::config::ProofConfig) -> bool {
    !cfg.capture_cmd.trim().is_empty() || !cfg.flows.is_empty()
}

pub(super) fn already_emitted_clear_gate(deps: &Deps, task_id: &str, receipt: &Receipt) -> bool {
    if receipt.tree_fp.is_empty() {
        return false;
    }
    let Ok(events) = deps
        .store
        .events_for_task_by_kinds(task_id, &[EventKind::GateResult], 1)
    else {
        return false;
    };
    let Some(last) = events.first() else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&last.payload_json) else {
        return false;
    };
    val.get("status").and_then(|v| v.as_str()) == Some("CLEAR")
        && val.get("tree_fp").and_then(|v| v.as_str()) == Some(receipt.tree_fp.as_str())
        && val.get("config_hash").and_then(|v| v.as_str()) == Some(receipt.config_hash.as_str())
}

fn already_emitted_proof_recorded(deps: &Deps, task_id: &str, tree_fp: &str) -> bool {
    if tree_fp.is_empty() {
        return false;
    }
    let Ok(events) = deps
        .store
        .events_for_task_by_kinds(task_id, &[EventKind::ProofRecorded], 1)
    else {
        return false;
    };
    let Some(last) = events.first() else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&last.payload_json) else {
        return false;
    };
    val.get("tree_fp").and_then(|v| v.as_str()) == Some(tree_fp)
}

pub(super) fn emit_verified_proof_event_if_present(
    deps: &Deps,
    task_id: &str,
    worktree_path: &Path,
    receipt: &Receipt,
) -> PortResult<()> {
    if receipt.tree_fp.is_empty() || already_emitted_proof_recorded(deps, task_id, &receipt.tree_fp)
    {
        return Ok(());
    }
    let Ok(rec) = crate::proof::show_proof(
        worktree_path,
        &deps.settings.data_dir,
        Some(&receipt.tree_fp),
    ) else {
        return Ok(());
    };
    let flow_names: Vec<&str> = rec.flows.iter().map(|f| f.name.as_str()).collect();
    let payload = json!({
        "ok": true,
        "tree_fp": rec.tree_fp,
        "source_tool": rec.source_tool,
        "device_serial": rec.device_serial,
        "width": rec.width,
        "height": rec.height,
        "flows": flow_names,
        "summary": format!("verified proof ({}x{})", rec.width, rec.height),
    });
    deps.emit(EventKind::ProofRecorded, task_id, payload)
}
