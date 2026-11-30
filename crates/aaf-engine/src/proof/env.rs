//! Classifies host proof-environment and device-policy failures without
//! matching arbitrary app stdout/stderr substrings.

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

/// Extracts the scrubbed output tail emitted after `failed (exit Some(N)): `
/// by `proof/flows.rs` (or the reason body after `proof required: `).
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
    // Trusted host proof scripts (`proof: emulator ...`, `proof: avd mismatch ...`,
    // `INSTALL_FAILED_SHARED_USER_INCOMPATIBLE`)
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
    // Exact ADB transport/device errors emitted by `adb` CLI itself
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
            "proof device/emulator unavailable on host (operator must bring device online and \
             unblock): {joined}"
        )),
        _ if !has_host_automation => Some(format!(
            "missing signed device proof (host/operator must run `aaf proof` or configure \
             `[proof].capture_cmd` / `[[proof.flows]]`): {joined}"
        )),
        _ => None,
    }
}
