//! HMAC-signed cache of positive (`exit_code == 0`) pure-base oracle control
//! runs keyed strictly by repository, `base_sha`, command, env policy, changed
//! base files, and control test files. Only the control pass is cached; the
//! reverted-tree red verification always executes fresh.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const CACHE_DOMAIN: &str = "oracle_control_pass\0";
const CACHE_TTL_SECS: i64 = 6 * 3600;
static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct ControlCacheEntry {
    cache_key: String,
    recorded_at: i64,
}

fn cache_path(data_dir: &Path, key_hex: &str) -> PathBuf {
    data_dir
        .join("oracle_control_cache")
        .join(format!("{key_hex}.json"))
}

fn feed_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Computes a deterministic SHA-256 cache key for a pure-base control pass.
pub(super) fn compute_key(
    repo_id: &str,
    base_sha: &str,
    gate_mode: &str,
    command: &str,
    env_remove: &[&str],
    control_changed: &BTreeSet<String>,
    control_files: &BTreeSet<String>,
) -> String {
    let mut hasher = Sha256::new();
    feed_field(&mut hasher, b"oracle_control_v2");
    feed_field(&mut hasher, repo_id.as_bytes());
    feed_field(&mut hasher, base_sha.as_bytes());
    feed_field(&mut hasher, gate_mode.as_bytes());
    feed_field(&mut hasher, command.as_bytes());
    let mut sorted_env: Vec<&str> = env_remove.to_vec();
    sorted_env.sort_unstable();
    hasher.update((sorted_env.len() as u64).to_le_bytes());
    for var in sorted_env {
        feed_field(&mut hasher, var.as_bytes());
    }
    hasher.update((control_changed.len() as u64).to_le_bytes());
    for path in control_changed {
        feed_field(&mut hasher, path.as_bytes());
    }
    hasher.update((control_files.len() as u64).to_le_bytes());
    for path in control_files {
        feed_field(&mut hasher, path.as_bytes());
    }
    aaf_fp::hex(&hasher.finalize())
}

/// Returns `true` when `data_dir` contains a valid, unexpired HMAC-signed
/// positive control-pass record for `key_hex`.
pub(super) fn is_fresh_pass(data_dir: &Path, key_hex: &str, now: i64) -> bool {
    let Ok(hmac_key) = aaf_fp::load_key(data_dir) else {
        return false;
    };
    let Ok(raw) = fs::read_to_string(cache_path(data_dir, key_hex)) else {
        return false;
    };
    let Ok(signed) = serde_json::from_str::<aaf_fp::Signed>(&raw) else {
        return false;
    };
    if !aaf_fp::verify_tagged(&hmac_key, CACHE_DOMAIN, &signed) {
        return false;
    }
    let Ok(entry) = serde_json::from_str::<ControlCacheEntry>(&signed.payload) else {
        return false;
    };
    entry.cache_key == key_hex
        && entry.recorded_at <= now
        && now.saturating_sub(entry.recorded_at) <= CACHE_TTL_SECS
}

/// Persists an HMAC-signed positive control-pass entry on a best-effort basis.
pub(super) fn write_pass(data_dir: &Path, key_hex: &str, now: i64) {
    let Ok(hmac_key) = aaf_fp::load_or_create_key(data_dir) else {
        return;
    };
    let Ok(payload) = serde_json::to_string(&ControlCacheEntry {
        cache_key: key_hex.to_string(),
        recorded_at: now,
    }) else {
        return;
    };
    let Ok(signed) = aaf_fp::sign_tagged(&hmac_key, CACHE_DOMAIN, payload) else {
        return;
    };
    let Ok(body) = serde_json::to_string(&signed) else {
        return;
    };
    let dest = cache_path(data_dir, key_hex);
    if let Some(parent) = dest.parent()
        && aaf_fp::fs_private::create_dir(parent).is_err()
    {
        return;
    }
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let Ok(mut file) = aaf_fp::fs_private::open_file(&tmp) else {
        return;
    };
    if file.write_all(body.as_bytes()).is_err() || file.flush().is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    drop(file);
    if fs::rename(&tmp, &dest).is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    let _ = aaf_fp::fs_private::restrict_file_if_present(&dest);
    let _ = prune_expired(data_dir, now);
}

/// Removes expired (or corrupt/unreadable) entries under `oracle_control_cache`,
/// scanning at most `MAX_PRUNE_SCAN` files per call so writes stay fast.
pub(super) fn prune_expired(data_dir: &Path, now: i64) -> usize {
    const MAX_PRUNE_SCAN: usize = 64;
    let dir = data_dir.join("oracle_control_cache");
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let hmac_key = aaf_fp::load_key(data_dir).ok();
    let mut removed = 0usize;
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let expired = fs::read_to_string(&path).ok().is_none_or(|raw| {
            let Some(ref key) = hmac_key else {
                return false;
            };
            let Ok(signed) = serde_json::from_str::<aaf_fp::Signed>(&raw) else {
                return true;
            };
            if !aaf_fp::verify_tagged(key, CACHE_DOMAIN, &signed) {
                return true;
            }
            let Ok(entry) = serde_json::from_str::<ControlCacheEntry>(&signed.payload) else {
                return true;
            };
            entry.recorded_at > now || now.saturating_sub(entry.recorded_at) > CACHE_TTL_SECS
        });
        if expired && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn control_pass_cache_validates_hmac_ttl_and_key_inputs() {
        let dir = tempdir().unwrap();
        let changed = BTreeSet::from(["src/lib.rs".to_string()]);
        let files = BTreeSet::from(["tests/t.sh".to_string()]);
        let k1 = compute_key("r1", "sha1", "scoped", "cargo test", &[], &changed, &files);
        let k2 = compute_key("r1", "sha2", "scoped", "cargo test", &[], &changed, &files);
        let k3 = compute_key("r1", "sha1", "full", "cargo test", &[], &changed, &files);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert!(!is_fresh_pass(dir.path(), &k1, 1_000));

        write_pass(dir.path(), &k1, 1_000);
        assert!(is_fresh_pass(dir.path(), &k1, 1_000));
        assert!(is_fresh_pass(dir.path(), &k1, 1_000 + CACHE_TTL_SECS));
        assert!(!is_fresh_pass(dir.path(), &k1, 1_000 + CACHE_TTL_SECS + 1));
        assert!(!is_fresh_pass(dir.path(), &k2, 1_000));

        // Writing after TTL expires prunes stale cache entries on disk.
        write_pass(dir.path(), &k2, 1_000 + CACHE_TTL_SECS + 10);
        assert!(!cache_path(dir.path(), &k1).exists());
        assert!(cache_path(dir.path(), &k2).exists());
    }
}
