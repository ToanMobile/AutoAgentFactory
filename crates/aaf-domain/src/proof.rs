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
    /// The visual UI check's model was rejected as retired or unknown: a
    /// configuration fault that no wait or retry fixes, and not the device's.
    VisualModelRejected,
}

impl ProofBlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeviceUnavailable => "device_unavailable",
            Self::PolicyDenied => "policy_denied",
            Self::VisualModelRejected => "visual_model_rejected",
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

/// Written by the host right after `proof flow <name> failed: ` when it saw
/// the flow's nested `aaf slot` still waiting at the kill, or giving up
/// (exit 75/76) after a wait the host measured. A flow never writes there:
/// its own output only follows the host's text.
pub const PROOF_SLOT_NEVER_GRANTED: &str = "heavy slot never granted (host-observed)";

/// True when a `proof required:` reason says the flow's build never got a
/// heavy slot, as the host saw it (b168, blind review P2-3). Slot lines or
/// exit codes the flow printed prove nothing: the repository writes those.
pub fn is_proof_slot_starvation_reason(reason: &str) -> bool {
    let Some(rest) = reason.strip_prefix("proof required: proof verification failed: proof flow ")
    else {
        return false;
    };
    // The host writes `<flow name> failed: <marker>`; a flow name is
    // `[a-z0-9_-]{1,40}`, so any other text before the marker is the flow's.
    rest.split_once(" failed: ").is_some_and(|(name, after)| {
        crate::proof_flow_config::is_valid_flow_name(name)
            && after.starts_with(PROOF_SLOT_NEVER_GRANTED)
    })
}

/// `proof flow <name> failed: timed out after <N>s` (flows) or
/// `proof capture_cmd timed out after <N>s` (capture), before any `: <tail>`.
const TIMED_OUT_NEEDLE: &str = " timed out after ";

fn is_timed_out_proof_reason(reason: &str) -> bool {
    reason
        .find(TIMED_OUT_NEEDLE)
        .is_some_and(|pos| !reason[..pos].contains('\n'))
}

/// The command's own output inside a proof reason: what follows
/// `failed (exit ...): ` or `timed out after <N>s: `.
fn proof_detail_lines(reason: &str) -> &str {
    if let Some(pos) = reason.find(" failed (exit ")
        && let Some(after_paren) = reason[pos..].find("): ")
    {
        return &reason[pos + after_paren + 3..];
    }
    if is_timed_out_proof_reason(reason)
        && let Some(pos) = reason.find(TIMED_OUT_NEEDLE)
        && let Some(after_secs) = reason[pos..].find("s: ")
    {
        return &reason[pos + after_secs + 3..];
    }
    reason.strip_prefix(PROOF_PREFIX).unwrap_or(reason).trim()
}

fn is_anchored_policy_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    (lower.starts_with("proof: serial ") && lower.ends_with(" is in .adb-denylist"))
        || lower.starts_with("device denied:")
}

fn is_anchored_visual_model_rejection_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower.starts_with("proof: visual ui check failed:")
        && (lower.contains("invalid model selection")
            || lower.contains("is not recognized as a known model"))
}

fn is_anchored_device_unavailable_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    if lower.contains("install_failed_shared_user_incompatible")
        || lower.starts_with("proof: avd mismatch on ")
        || lower.starts_with("proof: emulator binary not found")
        || lower.starts_with("proof: timed out waiting for ")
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
            if is_anchored_visual_model_rejection_line(line) {
                return Some(ProofBlockKind::VisualModelRejected);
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
        Some(ProofBlockKind::VisualModelRejected) => Some(format!(
            "proof visual-check model rejected as retired or unknown (operator must set \
             AAF_VISUAL_MODEL or the flow's model to a current one, then unblock): {joined}"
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
        // A retired model is a configuration fault: blocked for the operator
        // at once, never a device pause with retries that cannot succeed.
        assert_eq!(
            classify_proof_env_block(&retired),
            Some(ProofBlockKind::VisualModelRejected)
        );
        let msg = proof_only_block_message(&retired, true).unwrap();
        assert!(msg.contains("AAF_VISUAL_MODEL"), "{msg}");
        assert!(!is_device_unavailable_message(&retired[0]));
        let ui_bug = vec![
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: visual UI check failed: blank white screen on MainActivity".to_string(),
        ];
        assert_eq!(classify_proof_env_block(&ui_bug), None);
    }

    /// b168 (blind review P2-3): proof starvation comes only from what the
    /// host observed, written right after `proof flow <name> failed: `; a
    /// flow that prints slot lines (or the marker itself) proves nothing.
    #[test]
    fn proof_starvation_is_only_the_hosts_marker() {
        let host = format!(
            "proof required: proof verification failed: proof flow smoke failed: {PROOF_SLOT_NEVER_GRANTED}: timed out after 600s: aaf slot: ./gradlew: waiting"
        );
        assert!(is_proof_slot_starvation_reason(&host));
        for spoof in [
            "proof required: proof verification failed: proof flow smoke failed: timed out after 600s: aaf slot: ./gradlew: waiting for a heavy slot, 590s".to_string(),
            "proof required: proof verification failed: proof flow smoke failed (exit Some(76)): proof: aaf slot busy".to_string(),
            format!("proof required: proof verification failed: proof flow smoke failed (exit Some(1)): {PROOF_SLOT_NEVER_GRANTED}"),
            format!("proof required: proof verification failed: proof flow smoke failed: timed out after 9s: x failed: {PROOF_SLOT_NEVER_GRANTED}"),
            // R22 (claude): the exit path has no ` failed: ` of its own, so
            // the flow's first output line could supply one.
            format!("proof required: proof verification failed: proof flow smoke failed (exit Some(1)): x failed: {PROOF_SLOT_NEVER_GRANTED}"),
        ] {
            assert!(!is_proof_slot_starvation_reason(&spoof), "{spoof}");
        }
    }
}
