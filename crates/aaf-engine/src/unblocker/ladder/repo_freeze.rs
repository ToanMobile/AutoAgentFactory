//! Per-repository freeze state with cooldown and capped half-open probing.

use std::path::Path;

use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::ports::{
    EventSink, KvStore, META_CONSECUTIVE_NO_CHANGE_ROOTS, META_CONSECUTIVE_ROOT_FAILS,
    META_FACTORY_FROZEN, META_FACTORY_UNFROZEN_AT, PortError, PortResult,
};

/// Cooldown before a frozen repository allows one half-open probe task.
pub const REPO_FREEZE_COOLDOWN_SECS: i64 = 1800;
/// Maximum automatic half-open probe attempts before requiring human unfreeze.
pub const MAX_REPO_PROBE_COUNT: u32 = 3;
/// Default consecutive root failures before freezing a repository.
pub const DEFAULT_REPO_FREEZE_THRESHOLD: u32 = 3;
/// Cooldown window during which new coding tasks are paused on a proof-required
/// repo after host proof device/emulator unavailability (`DeviceUnavailable`).
pub const PROOF_DEVICE_PAUSE_SECS: i64 = 900;

pub use aaf_fp::fs_private::repo_frozen_key;

pub fn repo_proof_paused_until_key(repo_root: &str) -> String {
    format!(
        "repo_proof_paused_until:{}",
        aaf_fp::repo_id(Path::new(repo_root))
    )
}

/// True when `repo_root` is currently in a proof-device-unavailable pause window.
pub fn is_proof_device_paused(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<bool> {
    Ok(
        parse_i64_meta(store, &repo_proof_paused_until_key(repo_root))?
            .is_some_and(|until| until > now),
    )
}

/// Pauses new coding dispatch for `repo_root` until `now + PROOF_DEVICE_PAUSE_SECS`
/// (monotonic: never shortens an existing longer pause).
pub fn pause_proof_device(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<i64> {
    let key = repo_proof_paused_until_key(repo_root);
    let candidate = now.saturating_add(PROOF_DEVICE_PAUSE_SECS);
    let next = parse_i64_meta(store, &key)?.map_or(candidate, |cur| cur.max(candidate));
    store.set_meta(&key, &next.to_string())?;
    Ok(next)
}

/// Clears any active proof-device-unavailable pause for `repo_root`.
pub fn clear_proof_device_pause(store: &dyn KvStore, repo_root: &str) -> PortResult<()> {
    store.set_meta(&repo_proof_paused_until_key(repo_root), "")
}

pub fn repo_frozen_until_key(repo_root: &str) -> String {
    format!(
        "repo_frozen_until:{}",
        aaf_fp::repo_id(Path::new(repo_root))
    )
}

pub fn repo_consecutive_fails_key(repo_root: &str) -> String {
    format!(
        "repo_consecutive_fails:{}",
        aaf_fp::repo_id(Path::new(repo_root))
    )
}

pub fn repo_probe_count_key(repo_root: &str) -> String {
    format!("repo_probe_count:{}", aaf_fp::repo_id(Path::new(repo_root)))
}

pub fn repo_failed_roots_key(repo_root: &str) -> String {
    format!(
        "repo_failed_roots:{}",
        aaf_fp::repo_id(Path::new(repo_root))
    )
}

pub fn repo_no_change_roots_key(repo_root: &str) -> String {
    format!(
        "repo_no_change_roots:{}",
        aaf_fp::repo_id(Path::new(repo_root))
    )
}

/// Records `root_id` in `ids_key` and increments `count_key` only if `root_id`
/// has not already been recorded in the current consecutive failure streak.
pub(super) fn record_distinct_root_fail(
    store: &dyn KvStore,
    ids_key: &str,
    count_key: &str,
    root_id: &str,
) -> PortResult<(u32, bool)> {
    let cur_count = parse_u32_meta(store, count_key)?;
    let mut ids: Vec<String> = store
        .get_meta(ids_key)?
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let needle = root_id.trim();
    if !needle.is_empty() && ids.iter().any(|existing| existing == needle) {
        return Ok((cur_count, false));
    }
    if !needle.is_empty() {
        ids.push(needle.to_string());
        store.set_meta(ids_key, &ids.join(","))?;
    }
    let next = cur_count.saturating_add(1);
    store.set_meta(count_key, &next.to_string())?;
    Ok((next, true))
}

pub(super) fn parse_u32_meta(store: &dyn KvStore, key: &str) -> PortResult<u32> {
    match store.get_meta(key)? {
        None => Ok(0),
        Some(raw) if raw.trim().is_empty() => Ok(0),
        Some(raw) => raw
            .trim()
            .parse()
            .map_err(|_| PortError::Invalid(format!("{key} is not a number: {raw}"))),
    }
}

fn parse_i64_meta(store: &dyn KvStore, key: &str) -> PortResult<Option<i64>> {
    match store.get_meta(key)? {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => Ok(raw.trim().parse().ok()),
    }
}

fn probe_ready(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<bool> {
    let until = parse_i64_meta(store, &repo_frozen_until_key(repo_root))?;
    let probes = parse_u32_meta(store, &repo_probe_count_key(repo_root)).unwrap_or(0);
    Ok(until.is_some_and(|u| u <= now) && probes < MAX_REPO_PROBE_COUNT)
}

/// Read-only check for whether `repo_root` is frozen at `now` (safe on read-only DBs).
/// Allows a half-open probe once cooldown expires while `repo_probe_count < MAX_REPO_PROBE_COUNT`,
/// and falls back to legacy `META_FACTORY_FROZEN` when no repo-scoped state is active.
pub fn is_repo_frozen(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<bool> {
    match store.get_meta(&repo_frozen_key(repo_root))?.as_deref() {
        Some("probe") => Ok(false),
        Some("1") => Ok(!probe_ready(store, repo_root, now)?),
        _ => Ok(store.get_meta(META_FACTORY_FROZEN)?.as_deref() == Some("1")),
    }
}

/// Transitions a cooled-down frozen repo into `"probe"` state (concurrency cap = 1).
pub fn try_begin_repo_probe(store: &dyn KvStore, repo_root: &str, now: i64) -> PortResult<bool> {
    let key = repo_frozen_key(repo_root);
    match store.get_meta(&key)?.as_deref() {
        Some("probe") => Ok(true),
        Some("1") if probe_ready(store, repo_root, now)? => {
            store.set_meta(&key, "probe")?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Records a root task outcome for `repo_root`, freezing only that repo after
/// consecutive failures and handling half-open probe success/failure with a probe cap.
pub fn record_repo_root_result(
    store: &dyn KvStore,
    repo_root: &str,
    root_id: &str,
    success: bool,
    now: i64,
) -> PortResult<bool> {
    record_repo_root_result_with_threshold(
        store,
        repo_root,
        root_id,
        success,
        DEFAULT_REPO_FREEZE_THRESHOLD,
        now,
    )
}

pub(super) fn record_repo_root_result_with_threshold(
    store: &dyn KvStore,
    repo_root: &str,
    _root_id: &str,
    success: bool,
    threshold: u32,
    now: i64,
) -> PortResult<bool> {
    let frozen_key = repo_frozen_key(repo_root);
    let until_key = repo_frozen_until_key(repo_root);
    let fails_key = repo_consecutive_fails_key(repo_root);
    let probe_key = repo_probe_count_key(repo_root);
    let state = store.get_meta(&frozen_key)?;
    let in_probe = state.as_deref() == Some("probe")
        || (state.as_deref() == Some("1") && probe_ready(store, repo_root, now)?);

    if success {
        store.set_meta(&fails_key, "0")?;
        if in_probe {
            store.set_meta(&frozen_key, "0")?;
            store.set_meta(&until_key, "")?;
            store.set_meta(&probe_key, "0")?;
        }
        return is_repo_frozen(store, repo_root, now);
    }

    if in_probe {
        let probes = parse_u32_meta(store, &probe_key)?.saturating_add(1);
        store.set_meta(&probe_key, &probes.to_string())?;
        store.set_meta(&frozen_key, "1")?;
        if probes < MAX_REPO_PROBE_COUNT {
            store.set_meta(
                &until_key,
                &(now.saturating_add(REPO_FREEZE_COOLDOWN_SECS)).to_string(),
            )?;
        } else {
            store.set_meta(&until_key, "")?;
        }
        return Ok(true);
    }

    let fails = parse_u32_meta(store, &fails_key)?.saturating_add(1);
    store.set_meta(&fails_key, &fails.to_string())?;
    if fails >= threshold.max(1) && state.as_deref() != Some("1") {
        store.set_meta(&frozen_key, "1")?;
        store.set_meta(
            &until_key,
            &(now.saturating_add(REPO_FREEZE_COOLDOWN_SECS)).to_string(),
        )?;
        store.set_meta(&probe_key, "0")?;
    }
    is_repo_frozen(store, repo_root, now)
}

pub(super) fn record_distinct_repo_root_result_with_threshold(
    store: &dyn KvStore,
    repo_root: &str,
    root_id: &str,
    success: bool,
    threshold: u32,
    now: i64,
) -> PortResult<bool> {
    if success {
        store.set_meta(&repo_failed_roots_key(repo_root), "")?;
        store.set_meta(&repo_no_change_roots_key(repo_root), "")?;
        return record_repo_root_result_with_threshold(
            store, repo_root, root_id, true, threshold, now,
        );
    }
    let frozen_key = repo_frozen_key(repo_root);
    let state = store.get_meta(&frozen_key)?;
    let in_probe = state.as_deref() == Some("probe")
        || (state.as_deref() == Some("1") && probe_ready(store, repo_root, now)?);
    if in_probe {
        return record_repo_root_result_with_threshold(
            store, repo_root, root_id, false, threshold, now,
        );
    }
    let fails_key = repo_consecutive_fails_key(repo_root);
    let ids_key = repo_failed_roots_key(repo_root);
    let (fails, added) = record_distinct_root_fail(store, &ids_key, &fails_key, root_id)?;
    if !added {
        return is_repo_frozen(store, repo_root, now);
    }
    if fails >= threshold.max(1) && state.as_deref() != Some("1") {
        store.set_meta(&frozen_key, "1")?;
        store.set_meta(
            &repo_frozen_until_key(repo_root),
            &(now.saturating_add(REPO_FREEZE_COOLDOWN_SECS)).to_string(),
        )?;
        store.set_meta(&repo_probe_count_key(repo_root), "0")?;
    }
    is_repo_frozen(store, repo_root, now)
}

/// Clears only repo-scoped freeze keys for `repo_root`, never affecting other
/// repositories or global freeze state.
pub fn unfreeze_repo(store: &dyn KvStore, repo_root: &str) -> PortResult<()> {
    store.set_meta(&repo_frozen_key(repo_root), "0")?;
    store.set_meta(&repo_frozen_until_key(repo_root), "")?;
    store.set_meta(&repo_consecutive_fails_key(repo_root), "0")?;
    store.set_meta(&repo_probe_count_key(repo_root), "0")?;
    store.set_meta(&repo_failed_roots_key(repo_root), "")?;
    store.set_meta(&repo_no_change_roots_key(repo_root), "")?;
    clear_proof_device_pause(store, repo_root)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_repo_root_with_event(
    store: &dyn KvStore,
    events: &dyn EventSink,
    repo_root: &str,
    root_id: &str,
    success: bool,
    dedup_root: bool,
    threshold: u32,
    now: i64,
) -> PortResult<bool> {
    let was_frozen = is_repo_frozen(store, repo_root, now)?;
    let threshold = threshold.max(1);
    let frozen = if dedup_root {
        record_distinct_repo_root_result_with_threshold(
            store, repo_root, root_id, success, threshold, now,
        )?
    } else {
        record_repo_root_result_with_threshold(store, repo_root, root_id, success, threshold, now)?
    };
    if frozen && !was_frozen {
        let fails = parse_u32_meta(store, &repo_consecutive_fails_key(repo_root))?;
        let payload = serde_json::json!({
            "root_id": root_id,
            "consecutive_fails": fails,
            "threshold": threshold,
        })
        .to_string();
        events
            .emit(&FactoryEvent::new(EventKind::FactoryFrozen, payload, now).for_task(root_id))?;
    }
    Ok(frozen)
}

pub(super) fn record_global_root_result(
    store: &dyn KvStore,
    events: &dyn EventSink,
    root_id: &str,
    success: bool,
    threshold: u32,
    now: i64,
) -> PortResult<bool> {
    let is_global_frozen =
        || -> PortResult<bool> { Ok(store.get_meta(META_FACTORY_FROZEN)?.as_deref() == Some("1")) };
    if success {
        store.set_meta(META_CONSECUTIVE_ROOT_FAILS, "0")?;
        store.set_meta(META_CONSECUTIVE_NO_CHANGE_ROOTS, "")?;
        return is_global_frozen();
    }
    let fails = match store.get_meta(META_CONSECUTIVE_ROOT_FAILS)? {
        None => 0,
        Some(raw) => raw.trim().parse::<u32>().map_err(|_| {
            PortError::Invalid(format!(
                "{META_CONSECUTIVE_ROOT_FAILS} is not a number: {raw}"
            ))
        })?,
    }
    .saturating_add(1);
    store.set_meta(META_CONSECUTIVE_ROOT_FAILS, &fails.to_string())?;
    let threshold = threshold.max(1);
    if fails >= threshold && !is_global_frozen()? {
        store.set_meta(META_FACTORY_FROZEN, "1")?;
        let payload = serde_json::json!({
            "root_id": root_id,
            "consecutive_fails": fails,
            "threshold": threshold,
        })
        .to_string();
        events
            .emit(&FactoryEvent::new(EventKind::FactoryFrozen, payload, now).for_task(root_id))?;
    }
    is_global_frozen()
}

pub(super) fn unfreeze_global(
    store: &dyn KvStore,
    events: &dyn EventSink,
    now: i64,
) -> PortResult<()> {
    store.set_meta(META_FACTORY_FROZEN, "0")?;
    store.set_meta(META_CONSECUTIVE_ROOT_FAILS, "0")?;
    store.set_meta(META_CONSECUTIVE_NO_CHANGE_ROOTS, "")?;
    store.set_meta(META_FACTORY_UNFROZEN_AT, &now.to_string())?;
    events
        .emit(&FactoryEvent::new(EventKind::FactoryUnfrozen, "{}", now))
        .map(|_| ())
}
