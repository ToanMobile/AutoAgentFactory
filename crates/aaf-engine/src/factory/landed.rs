//! Work that reached the base outside the factory's own landing.
//!
//! Live on OfficeReader 2026-12-02: chat sessions finished board tasks in
//! PRs #592–#594 (head `aaf/<id>`, merged by the owner), the factory never
//! saw a `PrOpened` for them, so the tasks stayed `ready` and the owner was
//! asked to close each one with `aaf board done`, while `aaf run` would have
//! started the same work again.
//!
//! Only evidence that cannot change after the merge counts:
//! - an `AAF-Task: <id>` line in a commit reachable from the base, and
//! - a merged pull request whose head branch is `aaf/<id>`, verified merged
//!   into the base on GitHub with its merge commit reachable from the base.
//!
//! PR titles, bodies and comments stay editable after the merge, so a task
//! id named there never closes anything.

use crate::git::worktree::validate_task_id;

/// Trailer key an agent writes in a commit to say it finishes a task.
pub const TASK_TRAILER: &str = "AAF-Task";

/// Where a [`LandedClaim`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandedSource {
    /// An `AAF-Task:` line in a commit on the base.
    Trailer,
    /// A merged PR whose head branch is `aaf/<id>`.
    Branch,
    /// A commit on the base whose subject tags the task as `(<id>)`, as a
    /// chat session's squash title does (`fix(search): … (t-dbfeb5f8) (#604)`).
    Subject,
}

impl LandedSource {
    pub fn as_str(self) -> &'static str {
        match self {
            LandedSource::Trailer => "trailer",
            LandedSource::Branch => "branch",
            LandedSource::Subject => "subject",
        }
    }
}

/// A task whose work is on the base, with the commit that carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedClaim {
    pub task_id: String,
    pub commit: String,
    /// The PR's head commit (branch claims): what the task's own branch must
    /// point at for its worktree and branch to be removed as merged.
    pub head_oid: Option<String>,
    pub pr_number: Option<u64>,
    pub source: LandedSource,
}

/// Claims plus what could not be checked (e.g. `gh` unavailable).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LandedClaims {
    pub claims: Vec<LandedClaim>,
    pub warnings: Vec<String>,
}

/// Separator between commits in the `git log` output [`parse_trailer_log`] reads.
pub const LOG_RECORD_SEP: char = '\u{1e}';
/// Separator between a commit's hash and its message.
pub const LOG_FIELD_SEP: char = '\u{1f}';

/// Task ids named by `AAF-Task:` lines, from `git log --format=%H%x1f%B%x1e`.
/// A line counts only when it starts with the key (any case); ids are
/// separated by commas or spaces and each must be a valid task id.
pub fn parse_trailer_log(log: &str) -> Vec<LandedClaim> {
    let mut out = Vec::new();
    for record in log.split(LOG_RECORD_SEP) {
        let Some((sha, body)) = record.trim_start().split_once(LOG_FIELD_SEP) else {
            continue;
        };
        let sha = sha.trim();
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        for line in body.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if !key.eq_ignore_ascii_case(TASK_TRAILER) {
                continue;
            }
            for id in value.split([',', ' ', '\t']).filter(|id| !id.is_empty()) {
                if validate_task_id(id).is_ok() {
                    out.push(LandedClaim {
                        task_id: id.to_string(),
                        commit: sha.to_string(),
                        head_oid: None,
                        pr_number: None,
                        source: LandedSource::Trailer,
                    });
                }
            }
        }
    }
    out
}

/// Fixed string a `git log --grep` narrows subject-tagged commits by.
pub const SUBJECT_TAG_GREP: &str = "(t-";

/// The task id a commit subject ends with as ` (<id>)`, before an optional
/// ` (#N)` (a squash title): `fix(search): x (t-dbfeb5f8) (#604)`. A tag
/// anywhere else (`feat(t-abc): part 1`, `follow-up to (t-abc) review`)
/// does not count.
pub fn subject_task_tag(subject: &str) -> Option<&str> {
    let mut rest = subject.trim_end();
    if let Some(head) = rest.strip_suffix(')')
        && let Some(open) = head.rfind(" (#")
        && !head[open + 3..].is_empty()
        && head[open + 3..].bytes().all(|b| b.is_ascii_digit())
    {
        rest = head[..open].trim_end();
    }
    let head = rest.strip_suffix(')')?;
    let open = head.rfind(" (")?;
    let id = &head[open + 2..];
    (id.starts_with("t-") && validate_task_id(id).is_ok()).then_some(id)
}

/// Task ids commit subjects tag (see [`subject_task_tag`]), from
/// `git log --format=%H%x1f%B%x1e`. A revert never closes a task, and a
/// commit it reverts (named by its `This reverts commit <sha>` line or its
/// `Revert "<subject>"` title) closes nothing either.
pub fn parse_subject_log(log: &str) -> Vec<LandedClaim> {
    let mut commits = Vec::new();
    let mut reverted_shas = Vec::new();
    let mut reverted_subjects = Vec::new();
    for record in log.split(LOG_RECORD_SEP) {
        let Some((sha, body)) = record.trim_start().split_once(LOG_FIELD_SEP) else {
            continue;
        };
        let sha = sha.trim();
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let subject = body.lines().next().unwrap_or("").trim();
        let mut reverting = subject.to_ascii_lowercase().starts_with("revert");
        if let Some(inner) = subject
            .strip_prefix("Revert \"")
            .and_then(|r| r.split_once('"'))
        {
            reverted_subjects.push(inner.0.to_string());
        }
        for line in body.lines() {
            if let Some(rest) = line.trim().strip_prefix("This reverts commit ") {
                let rev: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
                if rev.len() >= 7 {
                    reverted_shas.push(rev.to_ascii_lowercase());
                    reverting = true;
                }
            }
        }
        if reverting {
            continue;
        }
        if let Some(id) = subject_task_tag(subject) {
            commits.push((sha.to_string(), subject.to_string(), id.to_string()));
        }
    }
    commits
        .into_iter()
        .filter(|(sha, subject, _)| {
            let sha = sha.to_ascii_lowercase();
            !reverted_shas.iter().any(|r| sha.starts_with(r.as_str()))
                && !reverted_subjects.iter().any(|r| r == subject)
        })
        .map(|(sha, _, id)| LandedClaim {
            task_id: id,
            commit: sha,
            head_oid: None,
            pr_number: None,
            source: LandedSource::Subject,
        })
        .collect()
}

/// The task id of a factory branch name (`aaf/<id>`), if it is one.
pub fn task_id_from_head(head: &str) -> Option<&str> {
    let id = head.strip_prefix(crate::git::worktree::BRANCH_PREFIX)?;
    validate_task_id(id).ok().map(|()| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn ids(claims: &[LandedClaim]) -> Vec<(&str, &str)> {
        claims
            .iter()
            .map(|c| (c.task_id.as_str(), c.commit.as_str()))
            .collect()
    }

    #[test]
    fn a_subject_tag_names_the_task_a_squash_finishes() {
        let log = format!(
            "{A}\u{1f}fix(search): diacritics (t-dbfeb5f8) (#604)\n\nbody (t-11111111)\n\u{1e}\n\
             {B}\u{1f}fix: about t-33333333 (see t-44444444 docs) (#9)\n\u{1e}\n"
        );
        let claims = parse_subject_log(&log);
        assert_eq!(ids(&claims), vec![("t-dbfeb5f8", A)]);
        assert_eq!(claims[0].source, LandedSource::Subject);
    }

    /// b177 review P1-2: only the trailing tag counts.
    #[test]
    fn a_tag_that_is_not_the_subject_end_does_not_count() {
        for subject in [
            "feat(t-abcdef12): part 1",
            "Follow-up to (t-abcdef12) review",
            "aaf: follow-up to (t-abcdef12) review (#12)",
            "fix: x (t-abcdef12) more",
        ] {
            assert_eq!(subject_task_tag(subject), None, "{subject}");
        }
        assert_eq!(subject_task_tag("fix: x (t-abcdef12)"), Some("t-abcdef12"));
        assert_eq!(
            subject_task_tag("fix: x (t-abcdef12-s2) (#604)"),
            Some("t-abcdef12-s2")
        );
    }

    /// b177 review P2-1: a reverted change closes nothing, whether the
    /// revert names it by sha or by title.
    #[test]
    fn a_reverted_change_and_its_revert_close_nothing() {
        const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
        let log = format!(
            "{B}\u{1f}Revert \"fix: x (t-22222222) (#604)\"\n\nThis reverts commit {A}.\n\u{1e}\n\
             {A}\u{1f}fix: x (t-22222222) (#604)\n\u{1e}\n\
             {C}\u{1f}Revert \"fix: y (t-33333333)\" (#606)\n\u{1e}\n\
             {C}\u{1f}fix: y (t-33333333)\n\u{1e}\n"
        );
        assert!(parse_subject_log(&log).is_empty());
    }

    #[test]
    fn trailer_lines_name_the_tasks_a_commit_finishes() {
        let log = format!(
            "{A}\u{1f}fix: two tasks\n\nAAF-Task: t-7956db8a-s2, t-7956db8a-s3\n\u{1e}\n\
             {B}\u{1f}fix(x): one\n\n* squashed\n\naaf-task: t-cc905273\n\u{1e}\n"
        );
        assert_eq!(
            ids(&parse_trailer_log(&log)),
            vec![
                ("t-7956db8a-s2", A),
                ("t-7956db8a-s3", A),
                ("t-cc905273", B)
            ]
        );
    }

    #[test]
    fn a_mention_that_is_not_a_trailer_line_does_not_count() {
        let log = format!(
            "{A}\u{1f}fix: see task `t-31edaea0` and AAF-Task t-34090ca5\n\
             part of AAF-Task: ../../etc\n  AAF-Task: t-a5702af6\n\u{1e}"
        );
        // Indented, keyless or invalid ids are ignored.
        assert!(parse_trailer_log(&log).is_empty());
    }

    #[test]
    fn a_malformed_hash_is_skipped() {
        let log = "not-a-sha\u{1f}AAF-Task: t-cc905273\n\u{1e}";
        assert!(parse_trailer_log(log).is_empty());
    }

    #[test]
    fn only_factory_branches_name_a_task() {
        assert_eq!(task_id_from_head("aaf/t-cc905273"), Some("t-cc905273"));
        assert_eq!(
            task_id_from_head("aaf/t-7956db8a-s2"),
            Some("t-7956db8a-s2")
        );
        assert_eq!(task_id_from_head("perf/gd3-203"), None);
        assert_eq!(task_id_from_head("aaf/../main"), None);
    }
}
