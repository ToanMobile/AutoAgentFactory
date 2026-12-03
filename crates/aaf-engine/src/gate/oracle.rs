//! Opt-in Red->Green & Vacuity Oracle (G6).
//!
//! Partitions production vs test changes (G6a), prepares a throwaway detached
//! worktree with production files reverted to `base` (G6b+G6c), runs the gate's
//! test command through the machine throttle, and maps the classified outcome
//! to a gate verdict.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aaf_domain::config::{OracleMode, RepoConfig};
use aaf_domain::gate::{ChangeKind, GateMode, GateStatus};
use aaf_domain::oracle_config::OracleCompileRedPolicy;

use super::changes::{AddedLines, Change};
use super::oracle_classify::{OracleOutcome, classify, has_anchored_runner_failure};
use super::oracle_control::{ControlContext, verify_proven};
use super::oracle_worktree::{
    ScratchWorktree, inline_cfg_test_spans, overlay_live_changes, revert_prod_files,
};
use super::runner::HeavyContext;
use super::{GIT_TIMEOUT, GateError, static_checks};
use crate::throttle::HeavyJob;

/// Capture up to 64 KiB of combined test output for oracle classification.
pub const ORACLE_OUTPUT_CAP_BYTES: usize = 64 * 1024;

static ORACLE_ENV_SEQ: AtomicU64 = AtomicU64::new(0);

const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "npm-shrinkwrap.json",
    "go.sum",
    "gradle.lockfile",
    "Package.resolved",
];

const ROOT_GENERATED_DIRS: &[&str] = &["target", "node_modules", ".gradle", "Pods"];

const RUNTIME_DATA_DIRS: &[&str] = &[
    "assets",
    "res",
    "resources",
    "raw",
    "testdata",
    "fixtures",
    "golden",
    "snapshots",
    "schemas",
];

/// Directories whose files are test data (Go `testdata`, golden files, Jest
/// `__snapshots__`, ...): an updated golden goes with the test that reads it,
/// so the oracle never reverts these and counts them as test changes.
const FIXTURE_DIRS: &[&str] = &[
    "testdata",
    "fixtures",
    "golden",
    "snapshots",
    "__snapshots__",
];

/// Result of running the opt-in red->green oracle after a `Clear` gate run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleVerdict {
    Skipped(Option<String>),
    Applied {
        status: Option<GateStatus>,
        reason: String,
    },
}

/// Applies an [`OracleVerdict`] to the gate's verdict before signing the receipt.
pub fn apply_verdict(
    status: GateStatus,
    mut reasons: Vec<String>,
    verdict: OracleVerdict,
) -> (GateStatus, Vec<String>) {
    match verdict {
        OracleVerdict::Skipped(note) => {
            if let Some(note) = note {
                reasons.push(note);
            }
            (status, reasons)
        }
        OracleVerdict::Applied {
            status: next,
            reason,
        } => {
            reasons.push(reason);
            (next.unwrap_or(status), reasons)
        }
    }
}

/// Recognizes test paths via `static_checks::is_test_path`, `test.*`/`tests.*`
/// stems, and files under a [`FIXTURE_DIRS`] directory.
pub fn is_oracle_test_path(path: &str) -> bool {
    if static_checks::is_test_path(path) {
        return true;
    }
    let mut dirs: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    dirs.pop();
    // Data files only: source code that lives in a module named like a
    // fixture dir (`src/snapshots/mod.rs`) stays production (fail closed).
    if !is_source_file(path)
        && dirs
            .iter()
            .any(|d| FIXTURE_DIRS.contains(&d.to_ascii_lowercase().as_str()))
    {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.split('.').next().unwrap_or(name);
    matches!(stem, "test" | "tests")
}

/// Source-code extensions that are never treated as fixture data.
const SOURCE_EXTS: &[&str] = &[
    "rs", "go", "py", "js", "jsx", "mjs", "cjs", "ts", "tsx", "java", "kt", "kts", "swift", "c",
    "cc", "cpp", "cxx", "h", "hh", "hpp", "m", "mm", "rb", "php", "cs", "dart", "scala", "sh",
    "bash", "zsh", "ex", "exs", "erl", "hs", "lua", "pl", "pm", "r", "jl", "zig", "vue", "svelte",
];

fn is_source_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| SOURCE_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn is_lockfile_name(name: &str) -> bool {
    name.ends_with(".lock") || LOCKFILES.contains(&name)
}

fn is_ignored_non_prod(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let Some((&name, dirs)) = parts.split_last() else {
        return false;
    };
    if dirs
        .first()
        .is_some_and(|root| ROOT_GENERATED_DIRS.contains(root))
    {
        return true;
    }
    if is_lockfile_name(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "license"
            | "license.txt"
            | "copying"
            | "changelog"
            | ".gitignore"
            | ".gitattributes"
            | ".editorconfig"
    ) {
        return true;
    }
    let is_doc_ext = matches!(
        lower.rsplit_once('.').map(|(_, ext)| ext),
        Some("md" | "markdown" | "rst" | "adoc")
    );
    is_doc_ext
        && !dirs
            .iter()
            .any(|d| RUNTIME_DATA_DIRS.contains(&d.to_ascii_lowercase().as_str()))
}

fn inline_rust_test_files(repo_root: &Path, added: &[AddedLines]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for file in added {
        if !file.path.ends_with(".rs") || is_oracle_test_path(&file.path) {
            continue;
        }
        let full = repo_root.join(&file.path);
        // Symlinks are not followed: their target may be outside the repo.
        if !fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let Ok(src) = fs::read_to_string(&full) else {
            continue;
        };
        let spans = inline_cfg_test_spans(&src);
        if spans.is_empty() {
            continue;
        }
        let hits_test = file.lines.iter().any(|(line_no, _)| {
            let line = *line_no as usize;
            spans
                .iter()
                .any(|&(start, end)| line >= start && line <= end)
        });
        if hits_test {
            out.insert(file.path.clone());
        }
    }
    out
}

/// G6b+G6c: the scratch worktree with the live changes overlaid and the
/// production files reverted to `base_sha`.
fn prepare_reverted_tree(
    repo_root: &Path,
    head_sha: &str,
    base_sha: &str,
    prod_changes: &[&Change],
    inline_rust_tests: &BTreeSet<String>,
    heavy: &HeavyContext<'_>,
) -> Result<ScratchWorktree, GateError> {
    let scratch = ScratchWorktree::create(
        repo_root,
        heavy.data_dir,
        heavy.stats_repo_id,
        head_sha,
        base_sha,
    )?;
    overlay_live_changes(repo_root, scratch.path())?;
    revert_prod_files(
        repo_root,
        scratch.path(),
        base_sha,
        prod_changes,
        inline_rust_tests,
    )?;
    Ok(scratch)
}

pub(super) struct TestFilesEnv(PathBuf);

impl TestFilesEnv {
    pub(super) fn write(files: &BTreeSet<String>) -> Result<Self, GateError> {
        let seq = ORACLE_ENV_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("aaf-oracle-tests-{}-{seq}.txt", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        for entry in files {
            writeln!(file, "{entry}")?;
        }
        Ok(Self(path))
    }

    pub(super) fn path_string(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TestFilesEnv {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn select_test_command(cfg: &RepoConfig, mode: GateMode) -> Option<(&'static str, &str)> {
    let scoped = cfg.commands.test_scoped.trim();
    let full = cfg.commands.test_full.trim();
    match mode {
        GateMode::Full | GateMode::Release => {
            if !full.is_empty() {
                Some(("test_full", full))
            } else if !scoped.is_empty() {
                Some(("test_scoped", scoped))
            } else {
                None
            }
        }
        GateMode::Scoped => {
            if !scoped.is_empty() {
                Some(("test_scoped", scoped))
            } else if !full.is_empty() {
                Some(("test_full", full))
            } else {
                None
            }
        }
    }
}

/// Prefix of the line a vacuous verdict adds to name the production files it
/// reverted (R24, claude P2: the retry and a person could not see what the
/// oracle had treated as production). Left out of the failure digest.
pub const ORACLE_REVERTED_NOTE: &str = "oracle reverted: ";

/// Most reverted paths a vacuous verdict names; the rest are counted.
const MAX_REVERTED_NAMED: usize = 5;

/// The line naming the reverted production files, sorted, at most
/// [`MAX_REVERTED_NAMED`] of them.
pub(crate) fn reverted_note(paths: &[String]) -> String {
    let mut sorted: Vec<&str> = paths.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let more = sorted.len().saturating_sub(MAX_REVERTED_NAMED);
    sorted.truncate(MAX_REVERTED_NAMED);
    let mut note = format!("{ORACLE_REVERTED_NOTE}{}", sorted.join(", "));
    if more > 0 {
        note.push_str(&format!(" (+{more} more)"));
    }
    note
}

pub(super) fn map_outcome(
    mode: OracleMode,
    compile_red_policy: OracleCompileRedPolicy,
    outcome: OracleOutcome,
) -> OracleVerdict {
    let applied = |status, reason| OracleVerdict::Applied { status, reason };
    match (mode, outcome) {
        (OracleMode::Off, _) => OracleVerdict::Skipped(None),
        (_, OracleOutcome::Proven) => applied(None, "oracle: red_green=proven".to_string()),
        (OracleMode::Block, OracleOutcome::Vacuous) => applied(
            Some(GateStatus::Blocked),
            "oracle: vacuous test — tests still pass after reverting production changes"
                .to_string(),
        ),
        (OracleMode::Warn, OracleOutcome::Vacuous) => applied(
            None,
            "warning: oracle: vacuous test — tests still pass after reverting production changes"
                .to_string(),
        ),
        (OracleMode::Block, OracleOutcome::CompileRed(msg)) => match compile_red_policy {
            OracleCompileRedPolicy::Warn => applied(
                None,
                format!("warning: oracle: compile_red ({msg}); behavioral_red_unproven"),
            ),
            OracleCompileRedPolicy::Blocked => applied(
                Some(GateStatus::Blocked),
                format!(
                    "oracle: compile_red ({msg}): the changed tests do not build against the \
                     base version, so they cannot show the change fixes anything. Add a test \
                     that compiles against the base API (call only code that exists before \
                     your change) and fails there, then passes with your change. For a new \
                     module, wire it into an existing entry point on base (CLI, public \
                     function, route, etc.) and test through that entry point so the test \
                     builds on base and fails there"
                ),
            ),
            OracleCompileRedPolicy::Unverified => applied(
                Some(GateStatus::Unverified),
                format!("oracle: inconclusive (compile_red: {msg})"),
            ),
        },
        (OracleMode::Warn, OracleOutcome::CompileRed(msg)) => applied(
            None,
            format!("warning: oracle: compile_red ({msg}); behavioral_red_unproven"),
        ),
        (OracleMode::Block, OracleOutcome::Inconclusive(msg)) => applied(
            Some(GateStatus::Unverified),
            format!("oracle: inconclusive ({msg})"),
        ),
        (OracleMode::Warn, OracleOutcome::Inconclusive(msg)) => {
            applied(None, format!("warning: oracle: inconclusive ({msg})"))
        }
    }
}

/// Runs G6a (test-change detection) and G6b+G6c (scratch worktree prod revert + test run).
pub fn evaluate(
    repo_root: &Path,
    base_sha: &str,
    cfg: &RepoConfig,
    mode: GateMode,
    changes: &[Change],
    added: &[AddedLines],
    heavy: &HeavyContext<'_>,
) -> Result<OracleVerdict, GateError> {
    evaluate_with_options(repo_root, base_sha, cfg, mode, changes, added, heavy, false)
}

/// [`evaluate`] with explicit compiler-wrapper neutralization for trusted verification.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_with_options(
    repo_root: &Path,
    base_sha: &str,
    cfg: &RepoConfig,
    mode: GateMode,
    changes: &[Change],
    added: &[AddedLines],
    heavy: &HeavyContext<'_>,
    strip_compiler_wrappers: bool,
) -> Result<OracleVerdict, GateError> {
    let oracle_mode = cfg.gate.red_green_oracle;
    if oracle_mode == OracleMode::Off {
        return Ok(OracleVerdict::Skipped(None));
    }
    let mut prod_changes = Vec::new();
    let mut lockfile_changes = Vec::new();
    let mut test_files = BTreeSet::new();
    for ch in changes {
        let dest_is_test = is_oracle_test_path(&ch.path);
        if dest_is_test && ch.kind != ChangeKind::Deleted {
            test_files.insert(ch.path.clone());
        }
        let dest_is_prod = !dest_is_test && !is_ignored_non_prod(&ch.path);
        let old_is_prod = ch.kind == ChangeKind::Renamed
            && ch
                .old_path
                .as_deref()
                .is_some_and(|old| !is_oracle_test_path(old) && !is_ignored_non_prod(old));
        if dest_is_prod || old_is_prod {
            prod_changes.push(ch);
        } else if !dest_is_test && is_lockfile_name(ch.path.rsplit('/').next().unwrap_or(&ch.path))
        {
            lockfile_changes.push(ch);
        }
    }
    if prod_changes.is_empty() {
        return Ok(OracleVerdict::Skipped(Some(
            "note: oracle skipped (no production changes)".to_string(),
        )));
    }
    let inline_rust_tests = inline_rust_test_files(repo_root, added);
    if test_files.is_empty() && inline_rust_tests.is_empty() {
        let msg = "oracle: no test changes detected for production diff";
        return Ok(match oracle_mode {
            OracleMode::Block => OracleVerdict::Applied {
                status: Some(GateStatus::Blocked),
                reason: msg.to_string(),
            },
            OracleMode::Warn => OracleVerdict::Applied {
                status: None,
                reason: format!("warning: {msg}"),
            },
            OracleMode::Off => OracleVerdict::Skipped(None),
        });
    }
    let Some((cmd_label, cmd_str)) = select_test_command(cfg, mode) else {
        return Ok(OracleVerdict::Skipped(Some(
            "note: oracle skipped (no test_scoped/test_full command configured)".to_string(),
        )));
    };

    // No committed HEAD is a broken repository, not an unbuildable tree.
    let head_sha = super::base::head(repo_root, GIT_TIMEOUT)?.ok_or_else(|| {
        GateError::Git("oracle requires a committed HEAD in repository".to_string())
    })?;
    let reverted: Vec<String> = prod_changes.iter().map(|c| c.path.clone()).collect();
    prod_changes.extend(lockfile_changes);
    // A tree the oracle cannot build proves nothing either way: block mode
    // reports Unverified, warn mode a warning, never a gate error with no
    // receipt.
    let scratch = match prepare_reverted_tree(
        repo_root,
        &head_sha,
        base_sha,
        &prod_changes,
        &inline_rust_tests,
        heavy,
    ) {
        Ok(scratch) => scratch,
        Err(err) => {
            return Ok(map_outcome(
                oracle_mode,
                cfg.gate.oracle_compile_red_policy,
                OracleOutcome::Inconclusive(format!("could not prepare reverted tree: {err}")),
            ));
        }
    };

    let mut env_files = test_files;
    env_files.extend(inline_rust_tests.iter().cloned());
    let test_files_env = TestFilesEnv::write(&env_files)?;
    let test_files_path = test_files_env.path_string();
    // Mirror the normal gate's `AAF_CHANGED_FILES_FILE` / `AAF_DELETED_FILES_FILE`
    // so diff-aware `test_scoped` scripts select the exact same subproject and
    // newly-added test scripts during the reverted-prod oracle check instead of
    // falling back to an unrelated passing suite (false-positive vacuous test).
    let diff_env = super::runner::DiffEnvFiles::write(mode, Some(base_sha), changes)?;
    let changed_files_path = diff_env.changed_path.to_string_lossy().into_owned();
    let deleted_files_path = diff_env.deleted_path.to_string_lossy().into_owned();
    let mode_str = match mode {
        GateMode::Scoped => "scoped",
        GateMode::Full => "full",
        GateMode::Release => "release",
    };
    let mut extra_env = vec![
        ("AAF_GATE_MODE", mode_str),
        ("AAF_BASE_SHA", base_sha),
        ("AAF_CHANGED_FILES_FILE", changed_files_path.as_str()),
        ("AAF_DELETED_FILES_FILE", deleted_files_path.as_str()),
        ("AAF_TEST_FILES_FILE", test_files_path.as_str()),
    ];
    let env_remove: Vec<&str> = if strip_compiler_wrappers {
        extra_env.extend_from_slice(super::runner::COMPILER_WRAPPER_DISABLE_ENV);
        super::runner::COMPILER_WRAPPER_ENV_VARS
            .iter()
            .copied()
            .filter(|var| !extra_env.iter().any(|(k, _)| k == var))
            .collect()
    } else {
        Vec::new()
    };
    let job = HeavyJob {
        repo_id: heavy.stats_repo_id,
        label: cmd_label,
        command: cmd_str,
        cwd: scratch.path(),
        timeout: Duration::from_secs(cfg.gate.command_timeout_secs),
        log_tail_bytes: ORACLE_OUTPUT_CAP_BYTES,
    };
    let idle_timeout =
        (cfg.gate.idle_timeout_secs > 0).then(|| Duration::from_secs(cfg.gate.idle_timeout_secs));
    let (run, _mode) = heavy
        .throttle
        .run_heavy_confined_with_idle(
            heavy.data_dir,
            heavy.clock,
            &job,
            idle_timeout,
            &extra_env,
            &env_remove,
        )
        .map_err(super::runner::map_throttle_err)?;
    let output = String::from_utf8_lossy(&run.output);
    let initial = classify(run.exit_code, run.timed_out, &output);
    if initial == OracleOutcome::Proven {
        let skip_flake_rerun =
            oracle_mode == OracleMode::Warn && has_anchored_runner_failure(&output);
        return verify_proven(&ControlContext {
            repo_root,
            scratch_path: scratch.path(),
            base_sha,
            oracle_mode,
            compile_red_policy: cfg.gate.oracle_compile_red_policy,
            idle_timeout,
            skip_flake_rerun,
            changes,
            inline_rust_tests: &inline_rust_tests,
            heavy,
            job: &job,
            extra_env: &extra_env,
            env_remove: &env_remove,
        });
    }
    let vacuous = initial == OracleOutcome::Vacuous;
    let mut verdict = map_outcome(oracle_mode, cfg.gate.oracle_compile_red_policy, initial);
    if vacuous && let OracleVerdict::Applied { reason, .. } = &mut verdict {
        reason.push('\n');
        reason.push_str(&reverted_note(&reverted));
    }
    Ok(verdict)
}
