//! Proactive macOS Claude OAuth TTL ranking for account routing: prefers
//! launching a long sandboxed coding run on an account whose access token will
//! outlive the run (or is already inside Claude CLI's own refresh window),
//! without mutating shared DB cooldowns so short Cross-Audit / Plan turns and
//! solo/pinned pools are never starved.

use aaf_domain::account::{AccountProfile, ProviderKind};

/// Safely inside Claude Code CLI's own ~5m auto-refresh window; inside this
/// window `preflight_claude` refreshes the token cleanly on the host before launch.
pub const CLAUDE_CLI_REFRESH_WINDOW_SECS: i64 = 4 * 60;
/// Safety buffer above `run_timeout_secs` required to consider a token durable.
pub const CLAUDE_TTL_BUFFER_SECS: u64 = 10 * 60;
/// Cap required TTL at 4h so huge `run_timeout_secs` values never deadlock an
/// 8h OAuth token.
pub const MAX_REQUIRED_TTL_SECS: u64 = 4 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthTtlStatus {
    /// Remaining lifetime covers the full run + buffer (or non-OAuth / unknown).
    Durable,
    /// Already within Claude CLI's own refresh window; host preflight will refresh.
    RefreshableNow,
    /// Would expire mid-run outside Claude CLI's refresh window.
    DangerZone { remaining_secs: i64 },
}

pub fn required_ttl_secs(run_timeout_secs: u64) -> u64 {
    run_timeout_secs
        .saturating_add(CLAUDE_TTL_BUFFER_SECS)
        .min(MAX_REQUIRED_TTL_SECS)
}

pub fn classify_claude_ttl(
    now_secs: i64,
    min_ttl_secs: u64,
    expires_at_ms: Option<i64>,
) -> OAuthTtlStatus {
    let Some(exp_ms) = expires_at_ms.filter(|&ms| ms > 0) else {
        return OAuthTtlStatus::Durable;
    };
    let exp_secs = exp_ms / 1000;
    let remaining_secs = exp_secs.saturating_sub(now_secs);
    let min_ttl = i64::try_from(min_ttl_secs).unwrap_or(i64::MAX);
    if remaining_secs >= min_ttl {
        OAuthTtlStatus::Durable
    } else if remaining_secs <= CLAUDE_CLI_REFRESH_WINDOW_SECS {
        OAuthTtlStatus::RefreshableNow
    } else {
        OAuthTtlStatus::DangerZone { remaining_secs }
    }
}

/// Ranks candidates purely in memory (never mutating shared DB cooldowns) by
/// `(tier, tie_key, id)`:
/// - Tier 0: `Durable` (non-Claude, unknown/API-key, or `remaining >= min_ttl_secs`),
///   ordered by least `used_5h`.
/// - Tier 1: `RefreshableNow` (`remaining <= CLAUDE_CLI_REFRESH_WINDOW_SECS`),
///   ordered by least `used_5h`.
/// - Tier 2: `DangerZone` (`CLAUDE_CLI_REFRESH_WINDOW_SECS < remaining < min_ttl_secs`),
///   ordered by **longest remaining TTL first** so solo/pinned/all-danger pools
///   gracefully pick the safest available account instead of deadlocking.
///
/// When `strict_ttl` is `true`, Tier 2 (`DangerZone`) candidates are omitted so
/// `Sticky` preference passes fail over to a durable/refreshable peer instead
/// of sticking to an expiring preferred account.
pub fn filter_and_sort_candidates(
    candidates: &mut Vec<(u64, AccountProfile)>,
    now_secs: i64,
    min_ttl_secs: u64,
    strict_ttl: bool,
    expiry_probe: &dyn Fn(&AccountProfile) -> Option<i64>,
) {
    if min_ttl_secs == 0 {
        candidates.sort_by(|a, b| (a.0, &a.1.id).cmp(&(b.0, &b.1.id)));
        return;
    }
    let mut ranked: Vec<(u8, u64, u64, AccountProfile)> = Vec::with_capacity(candidates.len());
    for (used, profile) in candidates.drain(..) {
        if profile.provider != ProviderKind::ClaudeCode {
            ranked.push((0, used, used, profile));
            continue;
        }
        match classify_claude_ttl(now_secs, min_ttl_secs, expiry_probe(&profile)) {
            OAuthTtlStatus::Durable => ranked.push((0, used, used, profile)),
            OAuthTtlStatus::RefreshableNow => ranked.push((1, used, used, profile)),
            OAuthTtlStatus::DangerZone { remaining_secs } => {
                if !strict_ttl {
                    let longest_first =
                        u64::MAX.saturating_sub(u64::try_from(remaining_secs).unwrap_or(0));
                    ranked.push((2, longest_first, used, profile));
                }
            }
        }
    }
    ranked.sort_by(|a, b| (a.0, a.1, &a.3.id).cmp(&(b.0, b.1, &b.3.id)));
    candidates.extend(
        ranked
            .into_iter()
            .map(|(_, _, used, profile)| (used, profile)),
    );
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn classify_claude_ttl_distinguishes_durable_danger_and_refreshable() {
        let now = 1_700_000_000_i64;
        let min_ttl = required_ttl_secs(3600); // 4200s = 70m
        assert_eq!(min_ttl, 4200);

        // API key / unknown -> Durable (never breaks non-OAuth accounts).
        assert_eq!(
            classify_claude_ttl(now, min_ttl, None),
            OAuthTtlStatus::Durable
        );
        // 2h remaining -> Durable.
        assert_eq!(
            classify_claude_ttl(now, min_ttl, Some((now + 7200) * 1000)),
            OAuthTtlStatus::Durable
        );
        // 30m remaining (4m < 30m < 70m) -> DangerZone.
        assert_eq!(
            classify_claude_ttl(now, min_ttl, Some((now + 1800) * 1000)),
            OAuthTtlStatus::DangerZone {
                remaining_secs: 1800
            }
        );
        // 6m remaining -> still DangerZone (Claude CLI only refreshes inside ~5m).
        assert_eq!(
            classify_claude_ttl(now, min_ttl, Some((now + 360) * 1000)),
            OAuthTtlStatus::DangerZone {
                remaining_secs: 360
            }
        );
        // 3m remaining -> RefreshableNow (safely inside Claude CLI's ~5m refresh window).
        assert_eq!(
            classify_claude_ttl(now, min_ttl, Some((now + 180) * 1000)),
            OAuthTtlStatus::RefreshableNow
        );
        // Off-by-1000 seconds vs ms -> RefreshableNow, not Durable.
        assert_eq!(
            classify_claude_ttl(now, min_ttl, Some(now + 7200)),
            OAuthTtlStatus::RefreshableNow
        );
        // Huge run_timeout_secs is capped at 4h.
        assert_eq!(required_ttl_secs(36_000), MAX_REQUIRED_TTL_SECS);
    }

    #[test]
    fn filter_and_sort_ranks_tiers_and_falls_back_to_longest_danger_without_db_mutation() {
        let now = 1_700_000_000_i64;
        let mk = |id: &str| AccountProfile {
            id: id.into(),
            provider: ProviderKind::ClaudeCode,
            config_dir: format!("/tmp/{id}"),
            name: id.into(),
        };
        let d_short = mk("claude-danger-short");
        let d_long = mk("claude-danger-long");
        let durable = mk("claude-durable");
        let refresh = mk("claude-refreshable");
        let probe = |p: &AccountProfile| match p.id.as_str() {
            "claude-danger-short" => Some((now + 900) * 1000), // 15m left
            "claude-danger-long" => Some((now + 3000) * 1000), // 50m left
            "claude-durable" => Some((now + 10_000) * 1000),   // ~2.8h left
            "claude-refreshable" => Some((now + 180) * 1000),  // 3m left
            _ => None,
        };

        // Non-strict fallback keeps Tier 2 sorted by longest remaining TTL first.
        let mut all = vec![
            (0, d_short.clone()),
            (999, d_long.clone()),
            (500, durable.clone()),
            (100, refresh.clone()),
        ];
        filter_and_sort_candidates(&mut all, now, 4200, false, &probe);
        let ids: Vec<&str> = all.iter().map(|(_, p)| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "claude-durable",
                "claude-refreshable",
                "claude-danger-long",
                "claude-danger-short",
            ]
        );

        // Strict pass (used by Sticky preferred check) omits Tier 2 so Sticky fails over.
        let mut strict = vec![(0, d_long.clone())];
        filter_and_sort_candidates(&mut strict, now, 4200, true, &probe);
        assert!(strict.is_empty());
    }
}
