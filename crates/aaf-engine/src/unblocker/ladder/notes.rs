//! Reading the ladder's own marker notes back from a task's `context_notes`
//! (split out of `ladder.rs` for the file-size rule, b178).

use aaf_domain::blocked::UnblockTier;
use aaf_domain::task::Task;

const TREE_NOTE_CHARS: usize = 16;

pub(super) fn marker(tier: UnblockTier, digest: &str) -> String {
    format!("unblock[{}] digest={digest}", tier.as_str())
}

/// Noted when a CLEAR gate came after the task's last unblock step: the
/// failures its markers were made for are fixed, so the ladder starts over.
pub(super) const LADDER_RESET_NOTE: &str =
    "ladder reset: a gate cleared after the last unblock step";

/// Where the current ladder episode starts in `context_notes`: after the
/// most recent human `rework:` / `unblocked:` note or CLEAR-gate reset.
pub(super) fn episode_start(task: &Task) -> usize {
    task.context_notes
        .iter()
        .rposition(|n| {
            n.starts_with("rework:") || n.starts_with("unblocked:") || n == LADDER_RESET_NOTE
        })
        .map_or(0, |idx| idx + 1)
}

pub(crate) fn tried(task: &Task, tier: UnblockTier, digest: &str) -> bool {
    let marker = marker(tier, digest);
    task.context_notes[episode_start(task)..]
        .iter()
        .any(|n| n.starts_with(&marker))
}

/// What the unblocker notes when it rebases a merge conflict.
pub(super) const REBASE_NOTE: &str = "rebase and re-gate";

/// True when an audit rework came after the ladder's last step: its findings
/// are still for the agent (b177 review 2, P2-4; review 3, P3-7), and an
/// audit rework writes no `rework:` note to reset the ladder with.
pub(super) fn rework_pending(task: &Task) -> bool {
    let last_step = task
        .context_notes
        .iter()
        .rposition(|n| n.starts_with("unblock["));
    let last_rework = task
        .context_notes
        .iter()
        .rposition(|n| n.starts_with("audit_rework:"));
    match (last_step, last_rework) {
        (Some(step), Some(rework)) => rework > step,
        (None, Some(_)) => true,
        _ => false,
    }
}

pub(super) fn parse_note_errors(note: &str) -> Option<u32> {
    let rest = note.split("errors=").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

/// Where the ladder's own tags end in a T3 note and the (untrusted) failure
/// text begins.
pub(super) const T3_TEXT_START: &str = "previous attempt failed";

/// The gated tree a T3 note was made on (`tree=<fp>`), if it had one. Only
/// the ladder's tags are read, never the failure text after them.
pub(super) fn parse_note_tree(note: &str) -> Option<&str> {
    let tags = note.split(T3_TEXT_START).next()?;
    let rest = tags.split(" tree=").nth(1)?;
    let fp = rest.split_whitespace().next()?;
    (!fp.is_empty()).then_some(fp)
}

/// How the tree fingerprint is kept in a T3 note: the hash without its
/// `git-tree:` scheme, short but plenty to tell two trees apart.
pub(super) fn short_tree(tree_fp: &str) -> String {
    let hash = tree_fp.strip_prefix("git-tree:").unwrap_or(tree_fp);
    hash.chars().take(TREE_NOTE_CHARS).collect()
}

pub(super) struct T3State {
    pub(super) attempts: usize,
    pub(super) last_errors: Option<u32>,
    /// Tree the latest T3 retry for this digest was decided on.
    pub(super) last_tree: Option<String>,
}

pub(super) fn t3_progress_state(task: &Task, digest: &str) -> T3State {
    let prefix = marker(UnblockTier::T3FreshContext, digest);
    let mut state = T3State {
        attempts: 0,
        last_errors: None,
        last_tree: None,
    };
    for note in &task.context_notes[episode_start(task)..] {
        if note.starts_with(&prefix) {
            state.attempts += 1;
            state.last_errors = parse_note_errors(note);
            state.last_tree = parse_note_tree(note).map(str::to_owned);
        }
    }
    state
}
