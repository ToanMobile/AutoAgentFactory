//! Pure repo-relative scope glob validator and matcher (no regex crate).
//!
//! Grammar:
//! - Repo-relative POSIX paths (no leading `/`, no `\`, no `..`, no control bytes)
//! - `*` matches any characters inside one path segment
//! - `**` matches zero or more whole path segments

use crate::prompt_fence::normalize_repo_path;

/// Validates a memory or skill scope glob. Bare `**` / `*` is allowed only when
/// `allow_wildcard_all` is true (CLI `convention` rules or explicit skill globs).
pub fn validate_scope_glob(glob: &str, allow_wildcard_all: bool) -> Result<(), String> {
    if glob.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("glob must not contain control characters".to_string());
    }
    let trimmed = glob.trim();
    if trimmed.is_empty() {
        return Err("glob must not be empty".to_string());
    }
    if trimmed.starts_with('/') {
        return Err("glob must be repo-relative (leading '/' forbidden)".to_string());
    }
    if trimmed.contains('\\') {
        return Err("glob must not contain backslashes".to_string());
    }
    if trimmed.contains('<') || trimmed.contains('>') {
        return Err("glob must not contain angle brackets ('<' or '>')".to_string());
    }
    if matches!(trimmed, "*" | "**") && !allow_wildcard_all {
        return Err("bare wildcard glob ('*'/'**') is forbidden for this memory kind".to_string());
    }
    let mut seg_count = 0usize;
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            return Err("glob must not contain empty or '.' segments".to_string());
        }
        if seg == ".." {
            return Err("glob must not contain '..' segments".to_string());
        }
        if seg.contains("**") && seg != "**" {
            return Err("'**' must occupy an entire path segment".to_string());
        }
        if !seg.contains('*') {
            normalize_repo_path(seg)?;
        }
        seg_count += 1;
    }
    if seg_count == 0 {
        return Err("glob has no segments".to_string());
    }
    Ok(())
}

/// Computes the longest common directory prefix (`dir/**`) across normalized
/// `scope_paths` for verified memory distillation. Returns `None` when empty or
/// when paths share no top-level directory (prevents universal `**` pollution).
pub fn derive_distilled_scope_glob(scope_paths: &[String]) -> Option<String> {
    let mut normalized: Vec<String> = Vec::new();
    for raw in scope_paths {
        if let Ok(norm) = normalize_repo_path(raw) {
            normalized.push(norm);
        }
    }
    if normalized.is_empty() {
        return None;
    }
    if normalized.len() == 1 {
        let single = &normalized[0];
        if let Some((dir, _)) = single.rsplit_once('/') {
            let candidate = format!("{dir}/**");
            return validate_scope_glob(&candidate, false)
                .ok()
                .map(|()| candidate);
        }
        // Single top-level file path (e.g. `Cargo.toml`) — scope to that exact path.
        return validate_scope_glob(single, false)
            .ok()
            .map(|()| single.clone());
    }
    let first_segs: Vec<&str> = normalized[0].split('/').collect();
    let mut common_len = first_segs.len().saturating_sub(1);
    for path in &normalized[1..] {
        let segs: Vec<&str> = path.split('/').collect();
        let mut shared = 0usize;
        while shared < common_len && shared < segs.len() && first_segs[shared] == segs[shared] {
            shared += 1;
        }
        common_len = shared;
        if common_len == 0 {
            return None;
        }
    }
    if common_len == 0 {
        return None;
    }
    let candidate = format!("{}/**", first_segs[..common_len].join("/"));
    validate_scope_glob(&candidate, false)
        .ok()
        .map(|()| candidate)
}

/// Returns `true` when `path` matches repo-relative `glob`.
pub fn glob_matches(glob: &str, path: &str) -> bool {
    let Ok(norm_path) = normalize_repo_path(path) else {
        return false;
    };
    let g_segs: Vec<&str> = glob.trim().split('/').collect();
    let p_segs: Vec<&str> = norm_path.split('/').collect();
    match_segments(&g_segs, &p_segs)
}

fn match_segments(g: &[&str], p: &[&str]) -> bool {
    match (g.first(), p.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            // `**` consumes zero segments OR one segment and repeats.
            match_segments(&g[1..], p) || (!p.is_empty() && match_segments(g, &p[1..]))
        }
        (Some(gs), Some(ps)) => segment_matches(gs, ps) && match_segments(&g[1..], &p[1..]),
        _ => false,
    }
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = text;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            let Some(after) = rest.strip_prefix(part) else {
                return false;
            };
            rest = after;
        } else if idx + 1 == parts.len() {
            return rest.ends_with(part);
        } else {
            let Some(pos) = rest.find(part) else {
                return false;
            };
            rest = &rest[pos + part.len()..];
        }
    }
    true
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn glob_rejects_escape_and_distilled_universal_wildcard() {
        assert!(validate_scope_glob("../etc/passwd", true).is_err());
        assert!(validate_scope_glob("/abs/path", true).is_err());
        assert!(validate_scope_glob("src\\db", true).is_err());
        assert!(validate_scope_glob("src/a**b", true).is_err());
        assert!(validate_scope_glob("**", false).is_err());
        assert!(validate_scope_glob("*", false).is_err());
        assert!(validate_scope_glob("**", true).is_ok());
        assert!(validate_scope_glob("crates/aaf-engine/**", false).is_ok());
    }

    #[test]
    fn glob_matches_segments_and_prefix_derivation() {
        assert!(glob_matches(
            "crates/aaf-engine/**",
            "crates/aaf-engine/src/db.rs"
        ));
        assert!(glob_matches(
            "crates/*/src/*.rs",
            "crates/aaf-cli/src/main.rs"
        ));
        assert!(!glob_matches(
            "crates/aaf-engine/**",
            "crates/aaf-cli/src/main.rs"
        ));
        assert!(glob_matches("**", "any/nested/file.kt"));
        assert_eq!(
            derive_distilled_scope_glob(&[
                "crates/aaf-cli/src/cmd/ui/a.rs".into(),
                "crates/aaf-cli/src/cmd/ui/b.rs".into(),
            ]),
            Some("crates/aaf-cli/src/cmd/ui/**".into())
        );
        assert_eq!(
            derive_distilled_scope_glob(&["app/a.kt".into(), "core/b.kt".into()]),
            None
        );
    }
}
