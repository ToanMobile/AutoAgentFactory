//! Per-repo gate liveness marker under `<data_dir>/throttle/` so `studio_ops`
//! can distinguish an actively running or queued gate from an orphaned/idle
//! `Gating` task without confusing heavy slots held by other repositories.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::paths::throttle_dir;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GateActiveFile {
    repo_root: String,
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    task_ids: Vec<String>,
    pid: u32,
    started_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateActiveInfo {
    pub repo_root: String,
    pub task_id: String,
    pub task_ids: Vec<String>,
    pub pid: u32,
    pub started_at: i64,
    pub alive: bool,
}

impl GateActiveInfo {
    pub fn contains_task(&self, id: &str) -> bool {
        self.task_id == id || self.task_ids.iter().any(|t| t == id)
    }
}

type GuardEntry = (u64, String, Vec<String>, i64);
static NEXT_GUARD_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_GUARDS: OnceLock<Mutex<HashMap<PathBuf, Vec<GuardEntry>>>> = OnceLock::new();

fn active_guards() -> &'static Mutex<HashMap<PathBuf, Vec<GuardEntry>>> {
    ACTIVE_GUARDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalized_repo_hash(repo_root: &str) -> String {
    let trimmed = repo_root.trim_end_matches('/');
    let path = if trimmed.is_empty() {
        Path::new("/")
    } else {
        Path::new(trimmed)
    };
    aaf_fp::repo_id(path)
}

pub fn gate_active_path(data_dir: &Path, repo_root: &str) -> PathBuf {
    let key = normalized_repo_hash(repo_root);
    let prefix = &key[..16.min(key.len())];
    throttle_dir(data_dir).join(format!("gate-active-{prefix}.json"))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn write_marker(dir: &Path, path: &Path, entries: &[GuardEntry], pid: u32) {
    let Some((_, repo_root, _, _)) = entries.first() else {
        return;
    };
    let mut task_ids: Vec<String> = Vec::new();
    let mut earliest = i64::MAX;
    for (_, _, ids, started) in entries {
        earliest = earliest.min(*started);
        for id in ids {
            if !task_ids.contains(id) {
                task_ids.push(id.clone());
            }
        }
    }
    let rec = GateActiveFile {
        repo_root: repo_root.clone(),
        task_id: task_ids.first().cloned().unwrap_or_default(),
        task_ids,
        pid,
        started_at: if earliest == i64::MAX {
            now_secs()
        } else {
            earliest
        },
    };
    let Ok(body) = serde_json::to_vec(&rec) else {
        return;
    };
    let seq = NEXT_GUARD_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".gate-active-{pid}-{seq}.tmp"));
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&tmp)
        && f.write_all(&body).is_ok()
    {
        drop(f);
        let _ = fs::rename(&tmp, path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

/// RAII marker held while one or more gate threads are actively running gates
/// for `repo_root`. Refcounted per-process so parallel solo jobs never delete
/// a live sibling's marker on drop.
pub struct GateActiveGuard {
    dir: PathBuf,
    path: PathBuf,
    guard_id: u64,
    pid: u32,
}

impl GateActiveGuard {
    pub fn enter(data_dir: &Path, repo_root: &str, task_id: &str) -> Self {
        Self::enter_batch(data_dir, repo_root, &[task_id.to_string()])
    }

    pub fn enter_batch(data_dir: &Path, repo_root: &str, task_ids: &[String]) -> Self {
        let dir = throttle_dir(data_dir);
        let _ = aaf_fp::fs_private::create_dir(&dir);
        let path = gate_active_path(data_dir, repo_root);
        let pid = std::process::id();
        let guard_id = NEXT_GUARD_ID.fetch_add(1, Ordering::Relaxed);
        let mut map = match active_guards().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let entries = map.entry(path.clone()).or_default();
        entries.push((
            guard_id,
            repo_root.to_string(),
            task_ids.to_vec(),
            now_secs(),
        ));
        write_marker(&dir, &path, entries, pid);
        Self {
            dir,
            path,
            guard_id,
            pid,
        }
    }
}

impl Drop for GateActiveGuard {
    fn drop(&mut self) {
        let mut map = match active_guards().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut remove_file = false;
        if let Some(entries) = map.get_mut(&self.path) {
            entries.retain(|(id, _, _, _)| *id != self.guard_id);
            if entries.is_empty() {
                map.remove(&self.path);
                remove_file = true;
            } else {
                write_marker(&self.dir, &self.path, entries, self.pid);
            }
        } else {
            remove_file = true;
        }
        if remove_file {
            let owns = fs::read(&self.path)
                .ok()
                .and_then(|b| serde_json::from_slice::<GateActiveFile>(&b).ok())
                .is_some_and(|r| r.pid == self.pid);
            if owns {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Inspects the per-repo gate-liveness marker, if any, and verifies whether
/// its owning runner pid is still alive.
pub fn inspect_repo_gate_active(data_dir: &Path, repo_root: &str) -> Option<GateActiveInfo> {
    let path = gate_active_path(data_dir, repo_root);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 16_384 {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let rec: GateActiveFile = serde_json::from_slice(&bytes).ok()?;
    let mut task_ids = rec.task_ids;
    if task_ids.is_empty() && !rec.task_id.is_empty() {
        task_ids.push(rec.task_id.clone());
    }
    Some(GateActiveInfo {
        alive: is_pid_alive(rec.pid),
        repo_root: rec.repo_root,
        task_id: rec.task_id,
        task_ids,
        pid: rec.pid,
        started_at: rec.started_at,
    })
}

/// Removes stale `gate-active-*.json` markers whose owning PID is no longer alive.
pub fn prune_stale_markers(data_dir: &Path) -> usize {
    let dir = throttle_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("gate-active-") || !name.ends_with(".json") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 16_384 {
            continue;
        }
        let dead = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<GateActiveFile>(&b).ok())
            .is_some_and(|rec| !is_pid_alive(rec.pid));
        if dead && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn guard_refcounts_parallel_siblings_and_normalizes_paths() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo-a");
        fs::create_dir_all(&repo).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        let repo_slash = format!("{repo_str}/");

        let g1 = GateActiveGuard::enter(dir.path(), &repo_str, "t-1");
        let g2 = GateActiveGuard::enter(dir.path(), &repo_slash, "t-2");

        let info = inspect_repo_gate_active(dir.path(), &repo_str).unwrap();
        assert!(info.alive);
        assert!(info.contains_task("t-1"));
        assert!(info.contains_task("t-2"));
        assert!(inspect_repo_gate_active(dir.path(), "/repo/other").is_none());

        // Dropping g1 MUST keep g2's marker alive.
        drop(g1);
        let after_g1 = inspect_repo_gate_active(dir.path(), &repo_str).unwrap();
        assert!(after_g1.alive);
        assert!(!after_g1.contains_task("t-1"));
        assert!(after_g1.contains_task("t-2"));

        // Dropping the last guard clears the marker cleanly.
        drop(g2);
        assert!(inspect_repo_gate_active(dir.path(), &repo_str).is_none());
    }

    #[test]
    fn prune_stale_markers_removes_dead_pid_files() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = throttle_dir(dir.path());
        fs::create_dir_all(&tdir).unwrap();
        let stale = gate_active_path(dir.path(), "/repo/dead");
        fs::write(
            &stale,
            serde_json::to_vec(&GateActiveFile {
                repo_root: "/repo/dead".into(),
                task_id: "t-dead".into(),
                task_ids: vec!["t-dead".into()],
                pid: 999_999,
                started_at: 100,
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(prune_stale_markers(dir.path()), 1);
        assert!(!stale.exists());
    }
}
