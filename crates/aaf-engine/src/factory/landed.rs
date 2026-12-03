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
    for c in commits(log) {
        for line in c.body.lines() {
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
                        commit: c.sha.to_string(),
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

/// `title` without any ` (<task id>)` tag (b177 review 2, P2-3): the
/// factory's own commit subject and pull request title come from a task's
/// title, and a tag there would close that other task once it landed.
pub fn without_task_tags(title: &str) -> String {
    // A removed tag leaves a space, never a join, and the pass repeats until
    // nothing changes, so pieces cannot rebuild a tag (b177 review 3, P2-2:
    // `a (t-(t-aaaaaaaa)bbbbbbbb)`).
    let mut current = title.to_string();
    loop {
        let next = strip_task_tags_once(&current);
        if next == current {
            break;
        }
        current = next;
    }
    while let Some(id) = subject_task_tag(&current) {
        let tag = format!("({id})");
        let Some(at) = current.rfind(&tag) else { break };
        current.replace_range(at..at + tag.len(), " ");
    }
    current.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_task_tags_once(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut rest = title;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        match after.find(')') {
            Some(close)
                if after[..close].starts_with("t-")
                    && validate_task_id(&after[..close]).is_ok() =>
            {
                out.push_str(&rest[..open]);
                out.push(' ');
                rest = &after[close + 1..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `subject` without a trailing ` (#N)` (a squash title's PR number).
fn without_pr_number(subject: &str) -> &str {
    let subject = subject.trim();
    if let Some(head) = subject.strip_suffix(')')
        && let Some(open) = head.rfind(" (#")
        && !head[open + 3..].is_empty()
        && head[open + 3..].bytes().all(|b| b.is_ascii_digit())
    {
        return head[..open].trim_end();
    }
    subject
}

/// `git log` format every reader here takes: hash, commit time, message.
/// A log without the time (`%H%x1f%B%x1e`) still parses, with no times.
pub const LOG_FORMAT: &str = "--format=%H%x1f%ct%x1f%B%x1e";

struct Commit<'a> {
    sha: &'a str,
    time: Option<i64>,
    subject: &'a str,
    body: &'a str,
}

fn commits(log: &str) -> impl Iterator<Item = Commit<'_>> {
    log.split(LOG_RECORD_SEP).filter_map(|record| {
        let (sha, rest) = record.trim_start().split_once(LOG_FIELD_SEP)?;
        let sha = sha.trim();
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let (time, body) = match rest.split_once(LOG_FIELD_SEP) {
            Some((t, b)) if !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit()) => {
                (t.parse().ok(), b)
            }
            _ => (None, rest),
        };
        let subject = body.lines().next().unwrap_or("").trim();
        Some(Commit {
            sha,
            time,
            subject,
            body,
        })
    })
}

/// The PR number a squash subject ends with (` (#N)`).
fn pr_number(subject: &str) -> Option<u64> {
    let head = subject.trim().strip_suffix(')')?;
    let open = head.rfind(" (#")?;
    head[open + 3..].parse().ok()
}

/// The commits a body's `This reverts commit <sha>` lines name (7+ hex).
fn reverted_shas(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.trim().strip_prefix("This reverts commit "))
        .map(|rest| {
            rest.chars()
                .take_while(char::is_ascii_hexdigit)
                .collect::<String>()
        })
        .filter(|rev| rev.len() >= 7)
        .map(|rev| rev.to_ascii_lowercase())
        .collect()
}

/// The PRs a GitHub revert body names (`Reverts owner/repo#N`).
fn reverted_prs(body: &str) -> Vec<u64> {
    body.lines()
        .filter_map(|line| line.trim().strip_prefix("Reverts "))
        .filter_map(|rest| rest.rsplit_once('#')?.1.trim().parse().ok())
        .collect()
}

/// Fixed strings a `git log --grep` finds revert commits by.
pub const REVERT_GREPS: [&str; 2] = ["This reverts commit ", "Revert \""];

/// What the reverts on the base undo, most exact evidence first (b177
/// review 3, P2-1): a `This reverts commit <sha>` line covers that commit
/// only; a GitHub revert (`Reverts o/r#N`, no sha line) covers the commit
/// whose subject ends in `(#N)` only; a bare `Revert "<title>"` covers
/// commits with that title (PR numbers ignored) made no later than the
/// revert. So a task landed again after a revert closes.
#[derive(Debug, Default, Clone)]
pub struct Reverts {
    shas: Vec<String>,
    prs: Vec<u64>,
    titles: Vec<(String, Option<i64>)>,
}

impl Reverts {
    pub fn from_log(log: &str) -> Reverts {
        let mut out = Reverts::default();
        for c in commits(log) {
            let shas = reverted_shas(c.body);
            if !shas.is_empty() {
                out.shas.extend(shas);
                continue;
            }
            let prs = reverted_prs(c.body);
            if !prs.is_empty() {
                out.prs.extend(prs);
                continue;
            }
            if let Some(inner) = without_pr_number(c.subject)
                .strip_prefix("Revert \"")
                .and_then(|r| r.strip_suffix('"'))
            {
                out.titles
                    .push((without_pr_number(inner).to_string(), c.time));
            }
        }
        out
    }

    fn covers(&self, claim: &LandedClaim, subject: &str, time: Option<i64>) -> bool {
        let sha = claim.commit.to_ascii_lowercase();
        let title = without_pr_number(subject);
        self.shas.iter().any(|r| sha.starts_with(r.as_str()))
            || claim
                .pr_number
                .or_else(|| pr_number(subject))
                .is_some_and(|n| self.prs.contains(&n))
            || (!title.is_empty()
                && self.titles.iter().any(|(t, at)| {
                    t == title
                        && match (at, time) {
                            (Some(revert), Some(commit)) => commit <= *revert,
                            // Without times, fail closed: the task stays open.
                            _ => true,
                        }
                }))
    }

    /// `claims` read from `log` (or branch claims, by merge commit and PR
    /// number), without those whose commit was reverted.
    pub fn drop_reverted(&self, claims: Vec<LandedClaim>, log: &str) -> Vec<LandedClaim> {
        let known: std::collections::HashMap<&str, (&str, Option<i64>)> =
            commits(log).map(|c| (c.sha, (c.subject, c.time))).collect();
        claims
            .into_iter()
            .filter(|c| {
                let (subject, time) = known.get(c.commit.as_str()).copied().unwrap_or(("", None));
                !self.covers(c, subject, time)
            })
            .collect()
    }
}

/// True for a commit that undoes another: it never closes a task itself.
fn is_revert(subject: &str, body: &str) -> bool {
    subject.to_ascii_lowercase().starts_with("revert") || !reverted_shas(body).is_empty()
}

/// Task ids commit subjects tag (see [`subject_task_tag`]), from a log in
/// [`LOG_FORMAT`]. A revert never closes a task, and a commit a revert in
/// the same log undoes closes nothing either (see [`Reverts`]). An undo
/// that names neither the sha, the PR nor the title (`Undo …` with no
/// `This reverts commit` line) is not recognised: its original still
/// closes the task.
pub fn parse_subject_log(log: &str) -> Vec<LandedClaim> {
    let claims = commits(log)
        .filter(|c| !is_revert(c.subject, c.body))
        .filter_map(|c| {
            subject_task_tag(c.subject).map(|id| LandedClaim {
                task_id: id.to_string(),
                commit: c.sha.to_string(),
                head_oid: None,
                pr_number: None,
                source: LandedSource::Subject,
            })
        })
        .collect();
    Reverts::from_log(log).drop_reverted(claims, log)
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
        const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
        let log = format!(
            "{B}\u{1f}Revert \"fix: x (t-22222222) (#604)\"\n\nThis reverts commit {A}.\n\u{1e}\n\
             {A}\u{1f}fix: x (t-22222222) (#604)\n\u{1e}\n\
             {C}\u{1f}Revert \"fix: y (t-33333333)\" (#606)\n\u{1e}\n\
             {D}\u{1f}fix: y (t-33333333)\n\u{1e}\n"
        );
        assert!(parse_subject_log(&log).is_empty());
    }

    /// Review 2 (P2-2 a, b): GitHub's Revert button (`Revert "<title>" (#N)`,
    /// body `Reverts o/r#604`) and a title with a quote in it.
    #[test]
    fn a_github_revert_and_a_quoted_title_close_nothing() {
        const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
        const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
        let log = format!(
            "{B}\u{1f}Revert \"fix: x (t-22222222)\" (#605)\n\nReverts o/r#604\n\u{1e}\n\
             {A}\u{1f}fix: x (t-22222222) (#604)\n\u{1e}\n\
             {C}\u{1f}Revert \"fix: say \"hi\" (t-33333333)\"\n\u{1e}\n\
             {D}\u{1f}fix: say \"hi\" (t-33333333) (#7)\n\u{1e}\n"
        );
        assert!(
            parse_subject_log(&log).is_empty(),
            "{:?}",
            parse_subject_log(&log)
        );
    }

    /// Review 2 (P2-2 c): a reverted commit's `AAF-Task:` line closes nothing.
    #[test]
    fn a_reverted_trailer_closes_nothing() {
        let trailers = format!("{A}\u{1f}fix: two (#593)\n\nAAF-Task: t-7956db8a-s2\n\u{1e}\n");
        let reverts = format!("{B}\u{1f}Revert \"fix: two\" (#594)\n\nReverts o/r#593\n\u{1e}\n");
        let claims = parse_trailer_log(&trailers);
        assert_eq!(claims.len(), 1);
        assert!(
            Reverts::from_log(&reverts)
                .drop_reverted(claims, &trailers)
                .is_empty()
        );
    }

    #[test]
    fn task_tags_are_stripped_from_a_title() {
        assert_eq!(
            without_task_tags("follow-up to the review (t-other001)"),
            "follow-up to the review"
        );
        assert_eq!(
            without_task_tags("fix(search): x (t-abcdef12) more (t-abcdef13-s2)"),
            "fix(search): x more"
        );
        assert_eq!(
            without_task_tags("voice #457 (3/4): undo"),
            "voice #457 (3/4): undo"
        );
        assert!(subject_task_tag(&without_task_tags("a (t-abcdef12)")).is_none());
    }

    /// b177 review 3 (P2-1): a task landed again after a revert closes,
    /// whether the revert named a sha, a PR, or only (earlier) a title; an
    /// old revert of a generic title does not hide a later commit.
    #[test]
    fn a_relanded_task_closes_after_its_revert() {
        const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
        const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
        const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let log = format!(
            "{E}\u{1f}300\u{1f}fix: x (t-22222222) (#650)\n\u{1e}\n\
             {D}\u{1f}200\u{1f}Revert \"fix: x (t-22222222)\" (#605)\n\nReverts o/r#604\n\u{1e}\n\
             {A}\u{1f}100\u{1f}fix: x (t-22222222) (#604)\n\u{1e}\n\
             {C}\u{1f}250\u{1f}fix: tidy (t-33333333)\n\u{1e}\n\
             {B}\u{1f}50\u{1f}Revert \"fix: tidy\"\n\u{1e}\n"
        );
        assert_eq!(
            ids(&parse_subject_log(&log)),
            vec![("t-22222222", E), ("t-33333333", C)]
        );
    }

    /// Review 3 (P3-3): "This reverts commit message format" is no revert.
    #[test]
    fn a_reverts_line_without_a_sha_is_no_revert() {
        let log = format!(
            "{A}\u{1f}fix: x (t-22222222)\n\nThis reverts commit message format to v1\n\u{1e}\n"
        );
        assert_eq!(ids(&parse_subject_log(&log)), vec![("t-22222222", A)]);
    }

    /// Review 3 (P2-2): removed pieces never rebuild a tag.
    #[test]
    fn stripping_tags_cannot_rebuild_one() {
        let out = without_task_tags("a (t-(t-aaaaaaaa)bbbbbbbb)");
        assert!(subject_task_tag(&out).is_none(), "{out}");
        assert!(!out.contains("(t-bbbbbbbb)"), "{out}");
        assert_eq!(without_task_tags("x (t-aaaaaaaa)(t-bbbbbbbb)"), "x");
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
