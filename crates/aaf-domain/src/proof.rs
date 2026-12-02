//! Signed device-verification proof artifact bound to a repository tree fingerprint.

use serde::{Deserialize, Serialize};

pub const PROOF_SCHEMA_VERSION: u32 = 1;
pub const PROOF_SCHEMA_VERSION_V2: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    pub name: String,
    pub passed: bool,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowResult {
    pub name: String,
    pub passed: bool,
    #[serde(default)]
    pub needs_human: bool,
    #[serde(default)]
    pub assertions: Vec<AssertionResult>,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub schema_version: u32,
    pub repo_root: String,
    pub tree_fp: String,
    pub image_path: String,
    pub image_sha256: String,
    pub width: u32,
    pub height: u32,
    pub byte_len: u64,
    pub source_tool: String,
    pub device_serial: String,
    pub task_id: Option<String>,
    pub recorded_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flows: Vec<FlowResult>,
}

/// Standard BSD `EX_TEMPFAIL` exit code that trusted host proof scripts may
/// return to signal a temporary host device/emulator/simulator unavailability.
pub const PROOF_ENV_EXIT_CODE: i32 = 75;
/// Distinct exit code used by host proof scripts to report `aaf slot` starvation
/// without colliding with [`PROOF_ENV_EXIT_CODE`] (`DeviceUnavailable`).
pub const PROOF_SLOT_BUSY_EXIT_CODE: i32 = 76;

const PROOF_PREFIX: &str = "proof required:";
const DEVICE_DENIED_PREFIX: &str = "proof required: device denied:";

/// Operator-actionable proof-only block classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofBlockKind {
    /// Host proof device, emulator, or simulator is offline, unauthorized, or missing.
    DeviceUnavailable,
    /// Proof was rejected by device allowlist/denylist policy (not an offline device).
    PolicyDenied,
}

impl ProofBlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeviceUnavailable => "device_unavailable",
            Self::PolicyDenied => "policy_denied",
        }
    }
}

fn has_structured_tempfail_exit(reason: &str) -> bool {
    if is_proof_slot_starvation_reason(reason) {
        return false;
    }
    let needle = format!(" failed (exit Some({PROOF_ENV_EXIT_CODE}))");
    let Some(pos) = reason.find(&needle) else {
        return false;
    };
    let head = &reason[..pos];
    (head.starts_with("proof required: proof verification failed: proof flow ")
        || head == "proof required: proof verification failed: proof capture_cmd")
        && !head.contains('\n')
}

/// True when a `proof required:` reason indicates nested `aaf slot` contention
/// (exit 76 or anchored `aaf slot:` wait/timeout diagnostics), rather than code
/// or device failure.
pub fn is_proof_slot_starvation_reason(reason: &str) -> bool {
    if !reason.starts_with(PROOF_PREFIX) {
        return false;
    }
    let slot_busy_needle = format!(" failed (exit Some({PROOF_SLOT_BUSY_EXIT_CODE}))");
    if reason.contains(&slot_busy_needle) {
        return true;
    }
    proof_detail_lines(reason).lines().any(|line| {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        lower.starts_with("proof: aaf slot busy")
            || trimmed.strip_prefix("aaf slot: ").is_some_and(|rest| {
                rest.contains(": no heavy slot within ")
                    || rest.contains(": waiting for a heavy slot (")
                    || rest.contains(": waiting for memory pressure to ease (")
                    || rest.contains(": waiting for CPU load ")
                    || rest.contains(": waiting for CPU busy ")
            })
    })
}

fn proof_detail_lines(reason: &str) -> &str {
    if let Some(pos) = reason.find(" failed (exit ")
        && let Some(after_paren) = reason[pos..].find("): ")
    {
        return &reason[pos + after_paren + 3..];
    }
    reason.strip_prefix(PROOF_PREFIX).unwrap_or(reason).trim()
}

fn is_anchored_policy_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    (lower.starts_with("proof: serial ") && lower.ends_with(" is in .adb-denylist"))
        || lower.starts_with("device denied:")
}

fn is_anchored_device_unavailable_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    if lower.contains("install_failed_shared_user_incompatible")
        || lower.starts_with("proof: avd mismatch on ")
        || lower.starts_with("proof: emulator binary not found")
        || lower.starts_with("proof: timed out waiting for ")
        || (lower.starts_with("proof: visual ui check failed:")
            && (lower.contains("invalid model selection")
                || lower.contains("is not recognized as a known model")))
    {
        return true;
    }
    if lower.starts_with("proof: emulator ")
        && (lower.ends_with(" is not online (state=offline)")
            || lower.ends_with(" is not online (state=unauthorized)")
            || lower.ends_with(" is not online (state=unknown)")
            || lower.contains(" exited early")
            || lower.contains(" failed to finish booting within "))
    {
        return true;
    }
    if matches!(
        lower.as_str(),
        "adb: no devices/emulators found"
            | "error: no devices/emulators found"
            | "error: device offline"
            | "error: device unauthorized."
            | "error: device unauthorized"
            | "error: more than one device/emulator"
            | "no devices are booted."
            | "no devices are booted"
    ) {
        return true;
    }
    if (lower.starts_with("adb: device '") || lower.starts_with("error: device '"))
        && lower.ends_with("' not found")
    {
        return true;
    }
    false
}

/// Inspects `proof required:` receipt reasons and classifies operator-owned
/// device unavailability or policy refusals. Deliberately ignores arbitrary
/// app stdout/logcat/UI strings so real application failures still get rework.
pub fn classify_proof_env_block(reasons: &[String]) -> Option<ProofBlockKind> {
    let mut saw_unavailable = false;
    for reason in reasons {
        if !reason.starts_with(PROOF_PREFIX) {
            continue;
        }
        if reason.starts_with(DEVICE_DENIED_PREFIX) {
            return Some(ProofBlockKind::PolicyDenied);
        }
        if has_structured_tempfail_exit(reason) {
            saw_unavailable = true;
            continue;
        }
        for line in proof_detail_lines(reason).lines() {
            if is_anchored_policy_line(line) {
                return Some(ProofBlockKind::PolicyDenied);
            }
            if is_anchored_device_unavailable_line(line) {
                saw_unavailable = true;
            }
        }
    }
    saw_unavailable.then_some(ProofBlockKind::DeviceUnavailable)
}

/// Prefix emitted by [`proof_only_block_message`] when host device/emulator is offline.
pub const PROOF_DEVICE_UNAVAILABLE_PREFIX: &str = "proof device/emulator unavailable";

/// True when `msg` is either a raw `proof required:` reason classified as
/// [`ProofBlockKind::DeviceUnavailable`] or the wrapped `NeedsHuman` block
/// message emitted by [`proof_only_block_message`].
pub fn is_device_unavailable_message(msg: &str) -> bool {
    let trimmed = msg.trim();
    if trimmed
        .to_ascii_lowercase()
        .starts_with(PROOF_DEVICE_UNAVAILABLE_PREFIX)
    {
        return true;
    }
    classify_proof_env_block(&[trimmed.to_string()]) == Some(ProofBlockKind::DeviceUnavailable)
}

/// Builds the immediate `NeedsHuman` block reason for a proof-only gate block
/// when host proof automation is absent or the failure is an operator-owned
/// policy/device-environment issue. Returns `None` for normal app/test proof
/// failures that should proceed to coding rework.
pub fn proof_only_block_message(reasons: &[String], has_host_automation: bool) -> Option<String> {
    let joined = reasons.join("; ");
    match classify_proof_env_block(reasons) {
        Some(ProofBlockKind::PolicyDenied) => Some(format!(
            "proof blocked by device allowlist/denylist policy (operator must approve or update \
             device policy): {joined}"
        )),
        Some(ProofBlockKind::DeviceUnavailable) if has_host_automation => Some(format!(
            "{PROOF_DEVICE_UNAVAILABLE_PREFIX} on host (operator must bring device online and \
             unblock): {joined}"
        )),
        _ if !has_host_automation => Some(format!(
            "missing signed device proof (host/operator must run `aaf proof` or configure \
             `[proof].capture_cmd` / `[[proof.flows]]`): {joined}"
        )),
        _ => None,
    }
}

#[cfg(test)]
mod proof_env_tests {
    use super::*;

    #[test]
    fn classify_proof_env_block_flags_anchored_visual_model_rejection_without_spoofing() {
        let retired = vec![
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: visual UI check failed: [agy/gemini-3.8-flash-medium] invalid model selection".to_string(),
        ];
        assert_eq!(
            classify_proof_env_block(&retired),
            Some(ProofBlockKind::DeviceUnavailable)
        );
        let ui_bug = vec![
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: visual UI check failed: blank white screen on MainActivity".to_string(),
        ];
        assert_eq!(classify_proof_env_block(&ui_bug), None);
    }
}
