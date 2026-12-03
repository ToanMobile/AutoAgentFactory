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
    /// Host proof device, emulator, or simulator is offline, unauthorized, or
    /// missing, refused the install for its own state, or the flow's visual
    /// judge gave no verdict (b178): the host's proof environment, retried.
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

/// b178: written by the host after a failed flow's own output, one line per
/// failed assertion it read back from the flow's assertions file, as
/// `<prefix><name>: <detail>`, so a failure the flow only names (the
/// detail kept in the file) can still be classified.
pub const PROOF_FAILED_ASSERTION_PREFIX: &str = "proof assertion failed (host-read): ";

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

/// Install refusals that come from the device's own state (a shared uid
/// left by another build, a full device), not from the APK the change
/// built: `INSTALL_FAILED_OLDER_SDK`, `INVALID_APK`, `NO_MATCHING_ABIS`,
/// `MISSING_SHARED_LIBRARY`, `INSTALL_PARSE_FAILED_*`, and (review P1-2)
/// `VERSION_DOWNGRADE` and `UPDATE_INCOMPATIBLE`, which a change that lowers
/// versionCode or alters signing causes itself, stay the change's.
const DEVICE_STATE_INSTALL_FAILURES: [&str; 2] = [
    "install_failed_shared_user_incompatible",
    "install_failed_insufficient_storage",
];

/// The assertion a flow's visual judge reports under.
const VISUAL_JUDGE_ASSERTION: &str = "visual_ui_check";

#[derive(Clone, Copy, PartialEq, Eq)]
enum JudgeError {
    /// The judge's model was rejected as retired or unknown.
    ModelRejected,
    /// The judge ran but gave no verdict (crashed, exited non-zero, empty).
    NoVerdict,
}

/// A visual judge's detail (`[<backend>] <text>`) that says the judge itself
/// failed rather than judged. Only the start of the text counts: a FAIL
/// verdict's summary describes the screen and may quote any of these.
fn visual_judge_error(detail: &str) -> Option<JudgeError> {
    let lower = detail.trim().to_ascii_lowercase();
    let text = lower
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .map_or(lower.as_str(), |(_, text)| text);
    let text = text.strip_prefix("error: ").unwrap_or(text);
    if text.starts_with("invalid model selection")
        || (text.starts_with("model ") && text.contains(" is not recognized as a known model"))
    {
        return Some(JudgeError::ModelRejected);
    }
    if text.starts_with("unparsed response (exit=")
        || text.starts_with("judge produced empty response")
        || text.starts_with("client deprecated/unsupported")
    {
        return Some(JudgeError::NoVerdict);
    }
    // `verdict=FAIL exit=<rc>` is written when the judge's JSON had no
    // summary: a non-zero exit is the judge's failure, exit 0 a verdict.
    text.strip_prefix("verdict=fail exit=")
        .and_then(|rc| rc.trim().parse::<i64>().ok())
        .filter(|rc| *rc != 0)
        .map(|_| JudgeError::NoVerdict)
}

/// `proof: visual UI check failed: <detail>` printed by a flow whose judge
/// gave no verdict.
fn is_anchored_visual_judge_no_verdict_line(line: &str) -> bool {
    let trimmed = line.trim();
    let prefix = "proof: visual ui check failed: ";
    trimmed.len() > prefix.len()
        && trimmed.is_char_boundary(prefix.len())
        && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
        && visual_judge_error(&trimmed[prefix.len()..]) == Some(JudgeError::NoVerdict)
}

/// The judge error shared by every host-read failed assertion, or `None`
/// when any of them is not a judge error (a real failure is never excused
/// by a judge that also failed). A retired model outranks a missing verdict.
fn host_assertions_judge_error(failed: &[&str]) -> Option<JudgeError> {
    let mut worst = None;
    for line in failed {
        let (name, detail) = line.split_once(": ")?;
        if name != VISUAL_JUDGE_ASSERTION {
            return None;
        }
        match visual_judge_error(detail)? {
            JudgeError::ModelRejected => worst = Some(JudgeError::ModelRejected),
            JudgeError::NoVerdict => {
                worst.get_or_insert(JudgeError::NoVerdict);
            }
        }
    }
    worst
}

fn is_anchored_device_unavailable_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    if DEVICE_STATE_INSTALL_FAILURES
        .iter()
        .any(|code| lower.contains(code))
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
        let mut host_read: Vec<&str> = Vec::new();
        let mut printed_no_verdict = false;
        for line in proof_detail_lines(reason).lines() {
            // b178: the host's lines carry the flow's own assertion text, so
            // only the judge's error signatures are read from them.
            if let Some(failed) = line.trim().strip_prefix(PROOF_FAILED_ASSERTION_PREFIX) {
                host_read.push(failed);
                continue;
            }
            if is_anchored_policy_line(line) {
                return Some(ProofBlockKind::PolicyDenied);
            }
            if is_anchored_visual_model_rejection_line(line) {
                return Some(ProofBlockKind::VisualModelRejected);
            }
            if is_anchored_device_unavailable_line(line) {
                saw_unavailable = true;
            }
            if is_anchored_visual_judge_no_verdict_line(line) {
                printed_no_verdict = true;
            }
        }
        match host_assertions_judge_error(&host_read) {
            Some(JudgeError::ModelRejected) => return Some(ProofBlockKind::VisualModelRejected),
            Some(JudgeError::NoVerdict) => saw_unavailable = true,
            // Another assertion failed for real: the judge's missing verdict
            // excuses nothing.
            None if !host_read.is_empty() => {}
            None => saw_unavailable |= printed_no_verdict,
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

    fn flow_failed(tail: &str, failed: &[(&str, &str)]) -> Vec<String> {
        let host: String = failed
            .iter()
            .map(|(name, detail)| format!("\n{PROOF_FAILED_ASSERTION_PREFIX}{name}: {detail}"))
            .collect();
        vec![format!(
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): {tail}{host}"
        )]
    }

    /// b178: OfficeReader's flow prints only the failed names; the judge's
    /// own error lives in the assertion the host read back. A judge that
    /// gave no verdict (a retired model, a crash, no output) is the proof
    /// environment's, never a verdict on the app.
    #[test]
    fn a_visual_judge_error_in_a_failed_assertion_is_a_proof_environment_block() {
        let tail = "proof: failed assertion(s): visual_ui_check (see /tmp/x/assertions.json)";
        let retired = flow_failed(
            tail,
            &[(
                "visual_ui_check",
                "[agy/gemini-3.8-flash-medium] invalid model selection: model is not available",
            )],
        );
        assert_eq!(
            classify_proof_env_block(&retired),
            Some(ProofBlockKind::VisualModelRejected)
        );
        let unknown = flow_failed(
            tail,
            &[(
                "visual_ui_check",
                "[agy/gemini-9] Model gemini-9 is not recognized as a known model",
            )],
        );
        assert_eq!(
            classify_proof_env_block(&unknown),
            Some(ProofBlockKind::VisualModelRejected)
        );
        for no_verdict in [
            "[agy/gemini-3.8-flash] unparsed response (exit=1)",
            "[agy/gemini-3.8-flash] judge produced empty response (tool denied)",
            "[agy/gemini-3.8-flash] judge produced empty response",
            "[agy/gemini-3.8-flash] verdict=FAIL exit=124",
            "[gemini-cli] client deprecated/unsupported; use agy CLI",
        ] {
            let reasons = flow_failed(tail, &[("visual_ui_check", no_verdict)]);
            assert_eq!(
                classify_proof_env_block(&reasons),
                Some(ProofBlockKind::DeviceUnavailable),
                "{no_verdict}"
            );
        }
        // GeelyEx2's flow prints the judge's detail on its own line.
        let printed = vec![
            "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): proof: visual UI check failed: [agy/gemini-3.8-flash] unparsed response (exit=1)".to_string(),
        ];
        assert_eq!(
            classify_proof_env_block(&printed),
            Some(ProofBlockKind::DeviceUnavailable)
        );
    }

    /// The guard: a judge that gave a FAIL verdict judged the app; quoting
    /// an error signature mid-summary, or a failed assertion of another
    /// kind next to a judge error, stays a real failure.
    #[test]
    fn a_visual_judge_fail_verdict_stays_a_real_failure() {
        let tail = "proof: failed assertion(s): visual_ui_check (see /tmp/x/assertions.json)";
        for verdict in [
            "[agy/gemini-3.8-flash] Error dialog shown: Cannot open file: dialog says connection timed out",
            "[agy/gemini-3.8-flash] screen shows text 'unparsed response (exit=1)' instead of the document",
            "[agy/gemini-3.8-flash] verdict=FAIL exit=0",
            "[agy/gemini-3.8-flash] blank screen; INSTALL_FAILED_UPDATE_INCOMPATIBLE shown in a toast",
            "[agy/gemini-3.8-flash] app says adb: no devices/emulators found",
        ] {
            let reasons = flow_failed(tail, &[("visual_ui_check", verdict)]);
            assert_eq!(classify_proof_env_block(&reasons), None, "{verdict}");
        }
        let mixed = flow_failed(
            "proof: failed assertion(s): file_opened visual_ui_check",
            &[
                ("file_opened", "FILE_OPEN_ERR marker in logcat"),
                (
                    "visual_ui_check",
                    "[agy/gemini-3.8-flash] unparsed response (exit=1)",
                ),
            ],
        );
        assert_eq!(classify_proof_env_block(&mixed), None);
        // A judge line the flow printed excuses nothing either when the host
        // read another assertion that failed for real.
        let printed = flow_failed(
            "proof: visual UI check failed: [agy/gemini-3.8-flash] unparsed response (exit=1)",
            &[("file_opened", "FILE_OPEN_ERR marker in logcat")],
        );
        assert_eq!(classify_proof_env_block(&printed), None);
        // The judge's signatures count only under the judge's assertion.
        let other = flow_failed(tail, &[("file_opened", "[x] unparsed response (exit=1)")]);
        assert_eq!(classify_proof_env_block(&other), None);
    }

    /// b178: a device that refuses the install for its own state (a
    /// signature or shared uid left by another build, a full device) is
    /// the environment's; an APK the change broke is not.
    #[test]
    fn install_failed_device_state_codes_are_the_environment_but_a_broken_apk_is_not() {
        for code in [
            "INSTALL_FAILED_SHARED_USER_INCOMPATIBLE",
            "INSTALL_FAILED_INSUFFICIENT_STORAGE",
        ] {
            let reasons = vec![format!(
                "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): adb: failed to install app-debug.apk: Failure [{code}: Package com.x signatures do not match]"
            )];
            assert_eq!(
                classify_proof_env_block(&reasons),
                Some(ProofBlockKind::DeviceUnavailable),
                "{code}"
            );
        }
        for code in [
            "INSTALL_FAILED_OLDER_SDK",
            "INSTALL_FAILED_INVALID_APK",
            "INSTALL_FAILED_NO_MATCHING_ABIS",
            "INSTALL_FAILED_MISSING_SHARED_LIBRARY",
            "INSTALL_PARSE_FAILED_MANIFEST_MALFORMED",
            "INSTALL_FAILED_DUPLICATE_PERMISSION",
            // b178 review P1-2: a change that lowers versionCode or alters
            // the signing config causes these itself.
            "INSTALL_FAILED_VERSION_DOWNGRADE",
            "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
        ] {
            let reasons = vec![format!(
                "proof required: proof verification failed: proof flow emulator-smoke failed (exit Some(1)): adb: failed to install app-debug.apk: Failure [{code}: x]"
            )];
            assert_eq!(classify_proof_env_block(&reasons), None, "{code}");
        }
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
