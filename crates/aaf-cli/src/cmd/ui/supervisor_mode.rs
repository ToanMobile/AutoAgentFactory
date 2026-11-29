//! Runner-mode decision for the UI supervisor: which `aaf run` flavour (drain or
//! `--auto`) a repo needs, when its own worker must be stopped gracefully, and the
//! stop-sentinel writer. The decision is a pure function so it is unit-testable.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use aaf_domain::ports::TaskStore;
use aaf_domain::task::TaskState;
use aaf_engine::db::{Db, private};

use super::supervisor_ops::is_repo_lock_held;
use crate::cmd::board::store::SharedRoDb;
use crate::cmd::run::stop::stop_file_path;

/// How the supervisor starts `aaf run` for a repo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunnerMode {
    /// `aaf run`: drains Ready/Running/Gating work and exits.
    Drain,
    /// `aaf run --auto`: also runs the adopt lane; never exits by itself.
    Auto,
}

/// Arguments passed to the `aaf` binary for `mode`.
pub(super) fn runner_args(mode: RunnerMode) -> Vec<&'static str> {
    match mode {
        RunnerMode::Drain => vec!["run"],
        RunnerMode::Auto => vec!["run", "--auto"],
    }
}

/// What the supervisor does for one repo on one tick.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RepoAction {
    Nothing,
    Spawn(RunnerMode),
    /// Write the graceful-stop sentinel for the supervisor's own worker.
    RequestStop,
}

/// Pure decision. `owned` is the mode of the supervisor's OWN worker for the repo.
/// `external_lock_held` means the run lock is held by a runner the supervisor does
/// not own (a human's `aaf run`); it only matters when `owned` is `None`.
pub(super) fn decide(
    has_adopting: bool,
    has_other_work: bool,
    owned: Option<RunnerMode>,
    external_lock_held: bool,
) -> RepoAction {
    match owned {
        Some(RunnerMode::Drain) if has_adopting => RepoAction::RequestStop,
        Some(RunnerMode::Auto) if !has_adopting => RepoAction::RequestStop,
        Some(_) => RepoAction::Nothing,
        None if external_lock_held => RepoAction::Nothing,
        None if has_adopting => RepoAction::Spawn(RunnerMode::Auto),
        None if has_other_work => RepoAction::Spawn(RunnerMode::Drain),
        None => RepoAction::Nothing,
    }
}

/// Writes the same `<locks>/<repo_id>.stop` sentinel `aaf run --stop` writes, but
/// only while the repo run lock is held and no sentinel exists yet. Returns `true`
/// when a file was written. Idempotent: callers repeat it every tick while the
/// stop condition holds, because `aaf run` deletes a stop file that predates its
/// `StopFileGuard::arm`.
pub(super) fn request_graceful_stop(data_dir: &Path, repo: &str) -> std::io::Result<bool> {
    if !is_repo_lock_held(data_dir, repo) {
        return Ok(false);
    }
    let stop = stop_file_path(data_dir, Path::new(repo));
    if fs::symlink_metadata(&stop).is_ok() {
        return Ok(false);
    }
    private::create_dir(&data_dir.join("locks"))?;
    let mut file = private::open_file(&stop)?;
    writeln!(file, "{}", std::process::id())?;
    file.flush()?;
    Ok(true)
}

/// Per-repo task presence the supervisor cares about.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct RepoWork {
    pub(super) adopting: bool,
    /// Ready, Running or Gating tasks.
    pub(super) other: bool,
}

/// Repos (existing directories only) that have adopting or other schedulable work.
/// `None` when any read fails: the caller then skips the tick instead of taking a
/// failed read for "no adopting task" and stopping an `--auto` runner mid-adopt.
pub(super) fn scan_repo_work(
    db: &Db,
    scoped_repo: Option<&str>,
) -> Option<BTreeMap<String, RepoWork>> {
    let mut out: BTreeMap<String, RepoWork> = BTreeMap::new();
    let states = [
        TaskState::Ready,
        TaskState::Running,
        TaskState::Gating,
        TaskState::Adopting,
    ];
    for state in states {
        for t in db.list_tasks(scoped_repo, Some(state)).ok()? {
            if Path::new(&t.repo_root).is_dir() {
                let work = out.entry(t.repo_root).or_default();
                if state == TaskState::Adopting {
                    work.adopting = true;
                } else {
                    work.other = true;
                }
            }
        }
    }
    Some(out)
}

/// [`pending_flags`] through the supervisor's shared read-only DB handle.
pub(super) fn repo_pending_flags(ro_db: &SharedRoDb, repo_root: &str) -> (bool, bool) {
    match ro_db.get() {
        Ok(Some(db)) => pending_flags(&db, repo_root),
        _ => (false, false),
    }
}

/// `(pending, gating)` for a repo whose runner just exited quickly with status 0.
pub(super) fn pending_flags(db: &Db, repo_root: &str) -> (bool, bool) {
    let gating = db
        .list_tasks(Some(repo_root), Some(TaskState::Gating))
        .is_ok_and(|t| !t.is_empty());
    // `Adopting` counts: otherwise a rapid exit 0 clears the backoff and the
    // supervisor would respawn a runner every poll while the adopt lane waits.
    let pending = gating
        || [TaskState::Ready, TaskState::Running, TaskState::Adopting]
            .into_iter()
            .any(|s| {
                db.list_tasks(Some(repo_root), Some(s))
                    .is_ok_and(|t| !t.is_empty())
            });
    (pending, gating)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs::{self, File};

    use aaf_domain::task::{ImmutableSpec, Priority, Task};

    use super::RepoAction::{Nothing, RequestStop, Spawn};
    use super::RunnerMode::{Auto, Drain};
    use super::*;

    #[test]
    fn decide_without_owned_worker_prefers_auto_for_adopting() {
        assert_eq!(decide(true, true, None, false), Spawn(Auto));
        assert_eq!(decide(true, false, None, false), Spawn(Auto));
        assert_eq!(decide(false, true, None, false), Spawn(Drain));
        assert_eq!(decide(false, false, None, false), Nothing);
    }

    #[test]
    fn decide_owned_drain_stops_only_when_adopting_appears() {
        assert_eq!(decide(true, true, Some(Drain), false), RequestStop);
        assert_eq!(decide(true, false, Some(Drain), false), RequestStop);
        assert_eq!(decide(false, true, Some(Drain), false), Nothing);
        assert_eq!(decide(false, false, Some(Drain), false), Nothing);
    }

    #[test]
    fn decide_owned_auto_stops_only_when_no_adopting_remains() {
        assert_eq!(decide(false, true, Some(Auto), false), RequestStop);
        assert_eq!(decide(false, false, Some(Auto), false), RequestStop);
        assert_eq!(decide(true, true, Some(Auto), false), Nothing);
        assert_eq!(decide(true, false, Some(Auto), false), Nothing);
    }

    #[test]
    fn decide_never_touches_external_runner() {
        for adopting in [true, false] {
            for other in [true, false] {
                assert_eq!(decide(adopting, other, None, true), Nothing);
            }
        }
    }

    #[test]
    fn runner_args_match_mode() {
        assert_eq!(runner_args(Drain), vec!["run"]);
        assert_eq!(runner_args(Auto), vec!["run", "--auto"]);
    }

    fn hold_run_lock(data_dir: &Path, repo: &Path) -> File {
        let lock_path = crate::cmd::run::detach::run_lock_path(data_dir, repo);
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let holder = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().unwrap();
        holder
    }

    #[test]
    fn request_graceful_stop_writes_sentinel_once_while_lock_held() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        let stop = crate::cmd::run::stop::stop_file_path(&data_dir, &repo);

        // Lock not held (no runner): nothing is written, not even the locks dir.
        assert!(!request_graceful_stop(&data_dir, &repo_str).unwrap());
        assert!(!stop.exists());

        let holder = hold_run_lock(&data_dir, &repo);
        assert!(request_graceful_stop(&data_dir, &repo_str).unwrap());
        assert!(stop.is_file());
        let body = fs::read_to_string(&stop).unwrap();
        assert_eq!(body.trim(), std::process::id().to_string());

        // Idempotent: a second call neither rewrites nor reports a write.
        assert!(!request_graceful_stop(&data_dir, &repo_str).unwrap());
        assert_eq!(fs::read_to_string(&stop).unwrap(), body);

        // `aaf run` deleting the file in its arm window means the next tick rewrites it.
        fs::remove_file(&stop).unwrap();
        assert!(request_graceful_stop(&data_dir, &repo_str).unwrap());
        assert!(stop.is_file());

        // Runner gone (lock released): the helper stops writing.
        fs::remove_file(&stop).unwrap();
        holder.unlock().unwrap();
        drop(holder);
        assert!(!request_graceful_stop(&data_dir, &repo_str).unwrap());
        assert!(!stop.exists());
    }

    #[cfg(unix)]
    #[test]
    fn request_graceful_stop_sentinel_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let _holder = hold_run_lock(&data_dir, &repo);
        assert!(request_graceful_stop(&data_dir, &repo.to_string_lossy()).unwrap());
        let stop = crate::cmd::run::stop::stop_file_path(&data_dir, &repo);
        let mode = fs::metadata(&stop).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    fn insert(db: &Db, id: &str, repo: &str, state: TaskState) {
        let mut t = Task::new_root(
            id,
            repo,
            id,
            ImmutableSpec {
                description: "d".into(),
                acceptance: vec!["a".into()],
            },
            Priority::P2,
            1,
        );
        t.state = state;
        db.insert_task(&t).unwrap();
    }

    #[test]
    fn adopting_counts_as_work_and_as_pending_for_backoff() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let repo_c = tmp.path().join("repo-c");
        for r in [&repo_a, &repo_b, &repo_c] {
            fs::create_dir_all(r).unwrap();
        }
        let (a, b, c) = (
            repo_a.to_string_lossy().into_owned(),
            repo_b.to_string_lossy().into_owned(),
            repo_c.to_string_lossy().into_owned(),
        );
        let db = Db::open(&tmp.path().join("aaf.db")).unwrap();
        insert(&db, "ta", &a, TaskState::Adopting);
        insert(&db, "tb", &b, TaskState::Ready);
        insert(&db, "tc", &c, TaskState::Done);

        // Adopting alone keeps the repo "pending" so a rapid exit 0 still backs off.
        assert_eq!(pending_flags(&db, &a), (true, false));
        assert_eq!(pending_flags(&db, &b), (true, false));
        assert_eq!(pending_flags(&db, &c), (false, false));

        let work = scan_repo_work(&db, None).unwrap();
        assert_eq!(
            work.get(&a),
            Some(&RepoWork {
                adopting: true,
                other: false
            })
        );
        assert_eq!(
            work.get(&b),
            Some(&RepoWork {
                adopting: false,
                other: true
            })
        );
        assert!(!work.contains_key(&c));
    }

    #[test]
    fn scan_repo_work_reports_a_failed_read_instead_of_no_adopting_task() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let path = tmp.path().join("aaf.db");
        let db = Db::open(&path).unwrap();
        insert(&db, "ta", &repo.to_string_lossy(), TaskState::Adopting);
        assert!(scan_repo_work(&db, None).unwrap()[&*repo.to_string_lossy()].adopting);

        // A broken read must not look like "no adopting task" (that would stop an
        // `--auto` runner mid-adopt): the scan reports it as `None`.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE tasks RENAME TO tasks_gone;")
            .unwrap();
        assert_eq!(scan_repo_work(&db, None), None);
    }
}
