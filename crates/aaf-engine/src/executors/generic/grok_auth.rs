//! Grok `auth.json` OIDC expiry inspection.

use std::path::Path;

use serde_json::Value;

/// Parses an RFC 3339 UTC/offset timestamp (`YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`)
/// into Unix epoch seconds without external dependencies.
fn parse_rfc3339_utc_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let parse_u = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = s.get(range)?;
        if !slice.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        slice.parse::<i64>().ok()
    };
    let year = parse_u(0..4)?;
    let month = parse_u(5..7)?;
    let day = parse_u(8..10)?;
    let hour = parse_u(11..13)?;
    let min = parse_u(14..16)?;
    let sec = parse_u(17..19)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        rest = after_dot.get(frac_len..)?;
    }
    let tz_offset_secs = if rest == "Z" || rest == "z" {
        0i64
    } else if rest.len() == 6
        && matches!(rest.as_bytes()[0], b'+' | b'-')
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.as_bytes()[0] == b'+' {
            1i64
        } else {
            -1i64
        };
        let th = rest.get(1..3)?.parse::<i64>().ok()?;
        let tm = rest.get(4..6)?.parse::<i64>().ok()?;
        if !(0..=23).contains(&th) || !(0..=59).contains(&tm) {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)?
        .checked_sub(tz_offset_secs)?;
    Some(secs)
}

/// Returns `true` when a Grok `auth.json` file's active OIDC entry (the one
/// with the latest `create_time`, or all OIDC entries when `create_time` is
/// absent) has a `refresh_token` and `expires_at <= now + skew_secs`.
pub fn grok_auth_needs_refresh(auth_json_path: &Path, now_epoch_secs: i64, skew_secs: i64) -> bool {
    let Ok(raw) = std::fs::read_to_string(auth_json_path) else {
        return false;
    };
    let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let threshold = now_epoch_secs.saturating_add(skew_secs);
    let mut oidc: Vec<(Option<i64>, i64)> = Vec::new();
    for entry in entries.values() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let is_oidc = obj
            .get("auth_mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("oidc"));
        let has_refresh = obj
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty());
        let Some(exp) = obj
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_utc_secs)
        else {
            continue;
        };
        if is_oidc && has_refresh {
            let created = obj
                .get("create_time")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_utc_secs);
            oidc.push((created, exp));
        }
    }
    if oidc.is_empty() {
        return false;
    }
    if let Some(&(_, active_exp)) = oidc
        .iter()
        .filter(|(c, _)| c.is_some())
        .max_by_key(|(c, exp)| (*c, *exp))
    {
        return active_exp <= threshold;
    }
    oidc.iter().all(|&(_, exp)| exp <= threshold)
}
