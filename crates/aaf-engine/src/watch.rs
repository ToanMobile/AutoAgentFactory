//! Read-only overlay collectors for `aaf ui` and display sanitization (`sanitize_display`).
//!
//! Opens zero network ports, acquires zero exclusive locks, never mutates the
//! database, and never creates `receipt.key` or any file in `AAF_DATA_DIR`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use aaf_domain::account::{AccountProfile, ProviderKind};
use aaf_domain::config::AccountSelection;
use aaf_domain::gate::{GateMode, GateStatus, Severity};
use aaf_domain::ports::{AccountStore, PortResult};
use serde::Serialize;

use crate::accounts::selection;
use crate::db::Db;
use crate::factory::adapters::provider_for;
use crate::telemetry::{AccountSummary, HeavySlotEntry};
use crate::throttle::Pressure;
use crate::throttle::paths::guest_record_path;
use crate::throttle::probe::{self, GroupState};
use crate::throttle::stats::stats_path;

const FIVE_HOURS_SECS: i64 = 5 * 3600;
const SEVEN_DAYS_SECS: i64 = 7 * 24 * 3600;
const MAX_READ_BYTES: u64 = 1 << 20;
const BYTES_PER_MB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WatchHeavySlots {
    pub drain_active: bool,
    pub memory_pressure: String,
    pub measured_commands: usize,
    pub slots: Vec<WatchSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchSlot {
    pub slot: usize,
    pub state: String,
    pub pgid: Option<u32>,
    pub label: Option<String>,
    pub reserved_ram_mb: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WatchAccounts {
    pub selection_mode: String,
    pub pinned_account: Option<String>,
    pub entries: Vec<WatchAccount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchAccount {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub state: String,
    pub cooldown_until: Option<i64>,
    pub tokens_5h: u64,
    pub tokens_7d: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchReceipt {
    pub status: GateStatus,
    pub mode: GateMode,
    pub tree_fp_short: String,
    pub warnings: usize,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct WatchQuery<'a> {
    pub scope: &'a str,
    pub repo_root: Option<&'a Path>,
    pub data_dir: &'a Path,
    pub selection: AccountSelection,
    pub executor: &'a str,
    pub now: i64,
}

/// Watch-only fields attached to `aaf ui`'s `/api/status` response without
/// re-querying `list_tasks`, `list_accounts`, or `meta` keys already loaded by
/// [`crate::telemetry::collect_status_from_db`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchOverlay {
    pub heavy_slots: WatchHeavySlots,
    pub accounts: WatchAccounts,
    pub receipt: Option<WatchReceipt>,
}

/// Collects `heavy_slots`, `accounts`, and `receipt` reusing a pre-probed
/// `pressure` reading and a pre-scanned `<data_dir>/throttle` pass.
pub fn collect_watch_overlay_with_scan(
    query: &WatchQuery<'_>,
    db: Option<&Db>,
    accounts: &[AccountSummary],
    pressure: Option<Pressure>,
    drain_active: bool,
    slot_entries: &[HeavySlotEntry],
) -> PortResult<WatchOverlay> {
    Ok(WatchOverlay {
        heavy_slots: inspect_heavy_slots_from_scan(
            query.data_dir,
            pressure,
            drain_active,
            slot_entries,
        ),
        accounts: build_accounts_inner(query, db, accounts)?,
        receipt: query
            .repo_root
            .and_then(|r| read_receipt(query.data_dir, r)),
    })
}

fn build_accounts_inner(
    q: &WatchQuery<'_>,
    db: Option<&Db>,
    summaries: &[AccountSummary],
) -> PortResult<WatchAccounts> {
    let pinned_account = if q.selection != AccountSelection::LeastUsed
        && let (Some(db), Some(root), Some(prov)) = (db, q.repo_root, provider_for(q.executor))
    {
        let profs: Vec<AccountProfile> = if selection::settings_account(root).is_some() {
            db.list_accounts()?
                .into_iter()
                .filter(|s| s.profile.provider == prov)
                .map(|s| s.profile)
                .collect()
        } else {
            summaries
                .iter()
                .filter(|a| ProviderKind::parse(&a.provider) == Some(prov))
                .map(|a| AccountProfile {
                    id: a.id.clone(),
                    provider: prov,
                    config_dir: String::new(),
                    name: a.name.clone(),
                })
                .collect()
        };
        selection::resolve(root, prov, &profs, db)?.map(|b| b.account.id)
    } else {
        None
    };
    let (tokens_5h, tokens_7d) = match db {
        Some(db) => (
            db.tokens_since_all(q.now.saturating_sub(FIVE_HOURS_SECS))?,
            db.tokens_since_all(q.now.saturating_sub(SEVEN_DAYS_SECS))?,
        ),
        None => (HashMap::new(), HashMap::new()),
    };
    let entries = summaries
        .iter()
        .map(|a| WatchAccount {
            id: a.id.clone(),
            name: a.name.clone(),
            provider: a.provider.clone(),
            state: a.status.clone(),
            cooldown_until: (a.status == "cooldown")
                .then_some(a.cooldown_until)
                .flatten(),
            tokens_5h: tokens_5h.get(&a.id).copied().unwrap_or(0),
            tokens_7d: tokens_7d.get(&a.id).copied().unwrap_or(0),
        })
        .collect();
    Ok(WatchAccounts {
        selection_mode: q.selection.as_str().to_string(),
        pinned_account,
        entries,
    })
}

fn inspect_heavy_slots_from_scan(
    data_dir: &Path,
    pressure: Option<Pressure>,
    drain_active: bool,
    entries: &[HeavySlotEntry],
) -> WatchHeavySlots {
    let mp = match pressure {
        Some(Pressure::Normal) => "normal",
        Some(Pressure::Warn) => "warn",
        Some(Pressure::Critical) => "critical",
        None => "unknown",
    };
    let stats = read_plain(&stats_path(data_dir));
    let val = serde_json::from_str::<serde_json::Value>(&stats).ok();
    let measured_commands = val
        .as_ref()
        .and_then(|v| v.get("entries")?.as_object())
        .map_or(0, |m| {
            m.values()
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                .count()
        });
    let mut slots = Vec::with_capacity(entries.len());
    let mut ps_groups: Option<Option<String>> = None;
    for e in entries {
        let mut text = read_plain(&e.path);
        if e.locked && text.trim().is_empty() {
            text = read_plain(&guest_record_path(data_dir, e.slot));
        }
        let rec = parse_slot_record(&text);
        let (st, keep) = match (e.locked, rec.pgid) {
            (true, _) => ("busy", true),
            (false, Some(pgid)) => {
                let ps_out = ps_groups.get_or_insert_with(|| {
                    probe::tool_output(probe::PS, &["-A", "-o", probe::PS_GROUP_COLUMNS])
                });
                let alive = ps_out
                    .as_deref()
                    .and_then(|out| probe::group_state(out, pgid))
                    .is_some_and(|gs| is_live_recorded_group(rec.lstart.as_deref(), &gs));
                (if alive { "orphan" } else { "stale" }, true)
            }
            (false, None) => ("free", false),
        };
        slots.push(WatchSlot {
            slot: e.slot,
            state: st.to_string(),
            pgid: keep.then_some(rec.pgid).flatten(),
            label: keep.then_some(rec.label).flatten(),
            reserved_ram_mb: keep.then_some(rec.ram_mb).flatten(),
        });
    }
    slots.sort_by_key(|s| s.slot);
    WatchHeavySlots {
        drain_active,
        memory_pressure: mp.to_string(),
        measured_commands,
        slots,
    }
}

struct SlotRecord {
    pgid: Option<u32>,
    label: Option<String>,
    ram_mb: Option<u64>,
    lstart: Option<String>,
}

fn is_live_recorded_group(recorded_start: Option<&str>, state: &GroupState) -> bool {
    match state.leader_started.as_deref() {
        Some(now) => recorded_start.is_none_or(|recorded| recorded == now),
        None => true,
    }
}

fn parse_slot_record(text: &str) -> SlotRecord {
    let (mut pgid, mut label, mut reserved, mut ram_mb, mut lstart) =
        (None, None, None, None, None);
    for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
        let v = v.trim();
        match k.trim() {
            "pgid" => pgid = v.parse::<u32>().ok().filter(|p| *p > 1),
            "label" if !v.is_empty() => label = Some(v.to_string()),
            "reserved" => reserved = v.parse::<u64>().ok(),
            "ram_mb" => ram_mb = v.parse::<u64>().ok(),
            "lstart" if !v.is_empty() => lstart = Some(v.to_string()),
            _ => {}
        }
    }
    SlotRecord {
        pgid,
        label,
        ram_mb: reserved.map(|b| b.div_ceil(BYTES_PER_MB)).or(ram_mb),
        lstart,
    }
}

fn read_receipt(data_dir: &Path, repo_root: &Path) -> Option<WatchReceipt> {
    let key = aaf_fp::load_key(data_dir).ok()?;
    let r = aaf_fp::read_receipt(data_dir, &key, repo_root).ok()?;
    let raw = r.tree_fp.strip_prefix("git-tree:").unwrap_or(&r.tree_fp);
    let sw = r
        .static_findings
        .iter()
        .filter(|f| f.severity == Severity::Warn)
        .count();
    let rw = r
        .reasons
        .iter()
        .filter(|s| s.starts_with("warning: "))
        .count();
    let cw = usize::try_from(r.store_compliance.warnings).unwrap_or(usize::MAX);
    Some(WatchReceipt {
        status: r.status,
        mode: r.mode,
        tree_fp_short: raw.chars().take(12).collect(),
        warnings: sw.saturating_add(rw).saturating_add(cw),
        created_at: r.created_at,
    })
}

fn read_plain(path: &Path) -> String {
    let ok = fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file() && m.len() <= MAX_READ_BYTES);
    if ok {
        fs::read_to_string(path).unwrap_or_default()
    } else {
        String::new()
    }
}

/// Strips ANSI CSI/OSC/DCS/APC/PM/SOS escape sequences, standalone ESC
/// sequences, and C0/C1 control characters from untrusted text before
/// rendering to a terminal.
pub fn sanitize_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek().copied() {
                // Do not swallow a consecutive ESC or C1 introducer so the
                // next loop iteration strips the following sequence intact.
                Some('\x1b' | '\u{0080}'..='\u{009F}') | None => {}
                Some('[') => {
                    let _ = chars.next();
                    let _ = chars.by_ref().any(|c| ('@'..='~').contains(&c));
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    let _ = chars.next();
                    skip_st(&mut chars);
                }
                Some(c) if (' '..='/').contains(&c) => {
                    let _ = chars.next();
                    let _ = chars.by_ref().any(|c| ('0'..='~').contains(&c));
                }
                Some(_) => {
                    let _ = chars.next();
                }
            },
            '\u{009B}' => {
                let _ = chars.by_ref().any(|c| ('@'..='~').contains(&c));
            }
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}' => skip_st(&mut chars),
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn skip_st(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(ch) = chars.next() {
        if ch == '\x07' || ch == '\u{009C}' {
            break;
        }
        if ch == '\x1b' && chars.peek() == Some(&'\\') {
            let _ = chars.next();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_display_strips_ansi_osc_c1_and_control_chars() {
        assert_eq!(sanitize_display("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(sanitize_display("\x1b]0;evil-title\x07safe"), "safe");
        assert_eq!(
            sanitize_display("\x1b\u{009B}2J\x1b]8;;https://x\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(sanitize_display("a\nb\rc\td\x00e"), "a b c de");
    }
}
