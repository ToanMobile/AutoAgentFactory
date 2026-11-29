//! Host (DNS rebinding), Origin (CSRF), Bearer auth, and read-only policy checks.

use super::{
    APPROVE_DISABLED_MSG, MIN_LAN_TOKEN_LEN, RequestSecurityContext, SecurityRejection, UiConfig,
    UiError,
};

/// Returns `true` strictly for loopback hosts (`127.0.0.1`, `localhost`, `::1`).
pub fn is_loopback_host(host: &str) -> bool {
    let clean = strip_ipv6_brackets(host.trim());
    matches!(
        clean.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// Validates bind host, LAN authentication policy, and bearer token hygiene.
pub fn validate_ui_config(cfg: &UiConfig) -> Result<(), UiError> {
    let host = cfg.host.trim();
    if host.is_empty()
        || host
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'/' | b'@'))
    {
        return Err(UiError::InvalidHost {
            host: cfg.host.clone(),
        });
    }
    let loopback = is_loopback_host(host);
    let token = cfg.token.trim();
    let token_clean = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b.is_ascii_control());
    if !loopback || cfg.lan_mode {
        if !token_clean || token.len() < MIN_LAN_TOKEN_LEN {
            return Err(UiError::InsecureLanBind {
                host: host.to_string(),
                min_len: MIN_LAN_TOKEN_LEN,
            });
        }
    } else if !token_clean {
        return Err(UiError::InvalidToken);
    }
    Ok(())
}

/// Constant-time byte slice equality whose loop iterations depend only on `b`.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (idx, &expected) in b.iter().enumerate() {
        let actual = a.get(idx).copied().unwrap_or(0);
        diff |= usize::from(actual ^ expected);
    }
    diff == 0
}

/// Enforces Host (DNS rebinding), Origin (CSRF), Bearer auth, and read-only policy.
pub fn verify_request_security(
    cfg: &UiConfig,
    bound_port: u16,
    req: &RequestSecurityContext<'_>,
) -> Result<(), SecurityRejection> {
    let parsed_host = match req.host_header {
        Some(raw) => Some(verify_host_header(cfg, bound_port, raw)?),
        None => None,
    };
    if let Some(origin) = req.origin_header {
        verify_origin_header(cfg, bound_port, origin, parsed_host.as_ref())?;
    }

    if req.require_auth {
        let header_token = req.auth_header.and_then(extract_bearer_token);
        let sse_query_allowed = req.allow_query_token
            && !req.is_mutating
            && req.method.eq_ignore_ascii_case("GET")
            && req.path == "/api/events";
        let candidate = header_token.or(if sse_query_allowed {
            req.query_token.filter(|t| !t.is_empty())
        } else {
            None
        });
        let Some(token) = candidate else {
            return Err(SecurityRejection::Unauthorized(
                "missing bearer authorization token".to_string(),
            ));
        };
        if !constant_time_eq(token.as_bytes(), cfg.token.as_bytes()) {
            return Err(SecurityRejection::Unauthorized(
                "invalid bearer authorization token".to_string(),
            ));
        }
    }

    if req.is_mutating && !cfg.allow_mutating {
        return Err(SecurityRejection::Forbidden(
            "server is running in read-only mode".to_string(),
        ));
    }
    if req.method.eq_ignore_ascii_case("POST")
        && req.path == "/api/approve"
        && !cfg.effective_allow_approve()
    {
        return Err(SecurityRejection::Forbidden(
            APPROVE_DISABLED_MSG.to_string(),
        ));
    }
    Ok(())
}

fn extract_bearer_token(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    let (scheme, rest) = trimmed.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    Some(token)
}

struct VerifiedHost {
    host: String,
    via_trusted_origin_only: bool,
}

fn verify_host_header(
    cfg: &UiConfig,
    bound_port: u16,
    raw: &str,
) -> Result<VerifiedHost, SecurityRejection> {
    let (host, port) = parse_authority(raw)
        .ok_or_else(|| SecurityRejection::Forbidden("malformed Host header".to_string()))?;
    if cfg
        .trusted_origin
        .as_ref()
        .is_some_and(|o| o.matches_host(&host, port))
    {
        let also_loopback = is_loopback_host(&host) && port.is_none_or(|p| p == bound_port);
        return Ok(VerifiedHost {
            host,
            via_trusted_origin_only: !also_loopback,
        });
    }
    if let Some(p) = port
        && p != bound_port
    {
        return Err(SecurityRejection::Forbidden(
            "Host header port does not match listener port".to_string(),
        ));
    }
    if !cfg.lan_mode && !is_loopback_host(&host) {
        return Err(SecurityRejection::Forbidden(
            "foreign Host header rejected on loopback bind".to_string(),
        ));
    }
    Ok(VerifiedHost {
        host,
        via_trusted_origin_only: false,
    })
}

fn verify_origin_header(
    cfg: &UiConfig,
    bound_port: u16,
    raw: &str,
    verified_host: Option<&VerifiedHost>,
) -> Result<(), SecurityRejection> {
    let trimmed = raw.trim();
    if verified_host.is_some_and(|h| h.via_trusted_origin_only) {
        let matched = cfg
            .trusted_origin
            .as_ref()
            .is_some_and(|o| trimmed.eq_ignore_ascii_case(o.origin_header()));
        return if matched {
            Ok(())
        } else {
            Err(SecurityRejection::Forbidden(
                "cross-origin request rejected".to_string(),
            ))
        };
    }
    let request_host = verified_host.map(|h| h.host.as_str());
    let (scheme_is_https, default_port, authority) =
        if let Some(rest) = trimmed.strip_prefix("http://") {
            (false, 80u16, rest)
        } else if let Some(rest) = trimmed.strip_prefix("https://") {
            (true, 443u16, rest)
        } else {
            return Err(SecurityRejection::Forbidden(
                "cross-origin request rejected".to_string(),
            ));
        };
    if authority.contains('/') || authority.contains('?') || authority.contains('#') {
        return Err(SecurityRejection::Forbidden(
            "malformed Origin header".to_string(),
        ));
    }
    let (origin_host, origin_port) = parse_authority(authority)
        .ok_or_else(|| SecurityRejection::Forbidden("malformed Origin header".to_string()))?;
    let effective_port = origin_port.unwrap_or(default_port);
    if cfg
        .trusted_origin
        .as_ref()
        .is_some_and(|o| o.matches_origin(scheme_is_https, &origin_host, effective_port))
    {
        return Ok(());
    }
    if effective_port != bound_port {
        return Err(SecurityRejection::Forbidden(
            "Origin port does not match server port".to_string(),
        ));
    }
    let allowed = if !cfg.lan_mode {
        is_loopback_host(&origin_host)
    } else {
        let cfg_host = strip_ipv6_brackets(cfg.host.trim());
        let is_wildcard = matches!(cfg_host, "0.0.0.0" | "::");
        if is_wildcard {
            request_host.is_some_and(|h| h.eq_ignore_ascii_case(&origin_host))
        } else {
            origin_host.eq_ignore_ascii_case(cfg_host)
                || request_host.is_some_and(|h| h.eq_ignore_ascii_case(&origin_host))
        }
    };
    if !allowed {
        return Err(SecurityRejection::Forbidden(
            "cross-origin request rejected".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn parse_authority(raw: &str) -> Option<(String, Option<u16>)> {
    let s = raw.trim();
    if s.is_empty()
        || s.bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'/' | b'@'))
    {
        return None;
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?.parse::<u16>().ok()?)
        };
        return Some((addr.to_ascii_lowercase(), port));
    }
    if let Some((h, p)) = s.rsplit_once(':')
        && !h.contains(':')
    {
        if h.is_empty() {
            return None;
        }
        let port = p.parse::<u16>().ok()?;
        return Some((h.to_ascii_lowercase(), Some(port)));
    }
    Some((s.to_ascii_lowercase(), None))
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}
