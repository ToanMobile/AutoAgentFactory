//! Pure progressive skill frontmatter parser, deterministic relevance scorer,
//! and 2-tier prompt renderer (catalog + fenced top-K excerpts).
//!
//! Hand-rolled strict frontmatter subset — zero YAML crate, zero I/O.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::memory::glob::{glob_matches, validate_scope_glob};
use crate::prompt_fence::{MEMORY_BEGIN, MEMORY_END, neutralise};

pub const MAX_FRONTMATTER_BYTES: usize = 1024;
pub const MAX_DESC_CHARS: usize = 160;
pub const MAX_CATALOG_SKILLS: usize = 24;
pub const INLINE_MIN_SCORE: u32 = 12;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
    pub triggers: Vec<String>,
    pub paths: Vec<String>,
    pub profiles: Vec<String>,
    /// True only when closed-set frontmatter parsed cleanly without unknown keys
    /// or nesting; fallback files stay catalog-only and are never inlined.
    pub valid_frontmatter: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredSkill {
    pub dir_name: String,
    pub source_dir: String,
    pub frontmatter: SkillFrontmatter,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMatch {
    pub name: String,
    pub description: String,
    pub source_dir: String,
    pub score: u32,
    pub path_hit: bool,
    pub trigger_hits: u32,
    pub inline_eligible: bool,
    #[serde(skip_serializing)]
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMatchPlan {
    pub catalog: Vec<SkillMatch>,
    pub inlined: Vec<SkillMatch>,
}

/// Parses a `SKILL.md` file into closed-set [`SkillFrontmatter`] + body text.
/// Accepts comma-separated lists (`triggers: a, b`) and single-level YAML bullet
/// lists (`- a`). Unknown keys, nested structures, or oversized frontmatter
/// fall back to directory name + first non-heading line (`valid_frontmatter = false`).
pub fn parse_skill_document(dir_name: &str, raw: &str) -> (SkillFrontmatter, String) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    if let Some((fm_text, body)) = split_frontmatter(trimmed)
        && fm_text.len() <= MAX_FRONTMATTER_BYTES
        && let Some(mut fm) = parse_closed_frontmatter(fm_text)
    {
        if fm.name.is_empty() {
            fm.name = dir_name.to_string();
        }
        if fm.description.is_empty() {
            fm.description = fallback_description(body);
        }
        fm.valid_frontmatter = true;
        return (fm, body.trim().to_string());
    }
    let body = split_frontmatter(trimmed).map_or(trimmed, |(_, b)| b);
    let fm = SkillFrontmatter {
        name: dir_name.to_string(),
        description: fallback_description(body),
        triggers: Vec::new(),
        paths: Vec::new(),
        profiles: Vec::new(),
        valid_frontmatter: false,
    };
    (fm, body.trim().to_string())
}

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim() != "---" {
        return None;
    }
    let mut offset = first.len();
    for line in lines {
        if line.trim() == "---" {
            let fm = &text[first.len()..offset];
            let body = &text[offset + line.len()..];
            return Some((fm, body));
        }
        offset += line.len();
    }
    None
}

fn parse_closed_frontmatter(fm: &str) -> Option<SkillFrontmatter> {
    let mut out = SkillFrontmatter::default();
    let mut active_list: Option<&str> = None;

    for raw_line in fm.lines() {
        if raw_line.trim().is_empty() || raw_line.trim_start().starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        if raw_line.starts_with('\t') {
            return None;
        }
        let trimmed = raw_line.trim();
        if let Some(item) = trimmed.strip_prefix("- ") {
            let key = active_list?;
            let val = clean_scalar(item);
            if val.contains(": ") {
                return None; // Reject nested mappings.
            }
            push_list_item(&mut out, key, &val)?;
            continue;
        }
        if indent > 0 {
            return None; // Reject multi-line continuations / nested blocks.
        }
        let (k_raw, v_raw) = trimmed.split_once(':')?;
        let key = k_raw.trim();
        let val = v_raw.trim();
        if val.starts_with('|') || val.starts_with('>') {
            return None; // Reject YAML block scalars.
        }
        match key {
            "name" => {
                active_list = None;
                out.name = sanitize_single_line(&clean_scalar(val), 64);
            }
            "description" => {
                active_list = None;
                out.description = sanitize_single_line(&clean_scalar(val), MAX_DESC_CHARS);
            }
            "triggers" | "paths" | "profiles" => {
                if val.is_empty() {
                    active_list = Some(key);
                } else {
                    active_list = None;
                    let stripped = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    for part in stripped.split(',') {
                        let item = clean_scalar(part);
                        if !item.is_empty() {
                            push_list_item(&mut out, key, &item)?;
                        }
                    }
                }
            }
            _ => return None, // Closed key set.
        }
    }
    Some(out)
}

fn push_list_item(out: &mut SkillFrontmatter, key: &str, item: &str) -> Option<()> {
    match key {
        "triggers" => {
            let tok = sanitize_single_line(item, 48).to_ascii_lowercase();
            if !tok.is_empty() {
                out.triggers.push(tok);
            }
        }
        "paths" => {
            let glob = sanitize_single_line(item, 128);
            if validate_scope_glob(&glob, true).is_ok() {
                out.paths.push(glob);
            }
        }
        "profiles" => {
            let prof = sanitize_single_line(item, 32).to_ascii_lowercase();
            if !prof.is_empty() {
                out.profiles.push(prof);
            }
        }
        _ => return None,
    }
    Some(())
}

fn clean_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].trim().to_string()
    } else {
        t.to_string()
    }
}

pub fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let safe = neutralise(&collapsed);
    safe.chars().take(max_chars).collect()
}

fn fallback_description(body: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("```") {
            continue;
        }
        return sanitize_single_line(t, MAX_DESC_CHARS);
    }
    String::new()
}

/// Scores discovered skills deterministically against task metadata and active profile.
pub fn match_skills(
    skills: &[DiscoveredSkill],
    title: &str,
    spec_text: &str,
    scope_paths: &[String],
    profile: &str,
    inline_top_k: usize,
    catalog_limit: usize,
) -> SkillMatchPlan {
    let norm_profile = profile.trim().to_ascii_lowercase();
    let title_lower = title.to_ascii_lowercase();
    let combined_lower = format!("{title_lower}\n{}", spec_text.to_ascii_lowercase());
    let combined_tokens = extract_tokens(&combined_lower);

    let mut matched: Vec<SkillMatch> = Vec::new();
    for s in skills {
        let fm = &s.frontmatter;
        if !fm.profiles.is_empty()
            && !norm_profile.is_empty()
            && norm_profile != "auto"
            && !fm.profiles.iter().any(|p| p == &norm_profile)
        {
            continue;
        }
        let path_hit = fm
            .paths
            .iter()
            .any(|g| scope_paths.iter().any(|p| glob_matches(g, p)));
        let path_score: u32 = if path_hit { 8 } else { 0 };
        let trigger_hits: u32 = fm
            .triggers
            .iter()
            .filter(|t| contains_word_boundary(&combined_lower, t.as_str()))
            .count() as u32;
        let trigger_score = (trigger_hits * 2).min(6);
        let name_hit = extract_tokens(&fm.name)
            .iter()
            .any(|t| contains_word_boundary(&title_lower, t.as_str()));
        let name_score: u32 = if name_hit { 3 } else { 0 };
        let desc_hits: u32 = extract_tokens(&fm.description)
            .iter()
            .filter(|t| combined_tokens.contains(*t))
            .count() as u32;
        let desc_score = desc_hits.min(3);
        let score = path_score + trigger_score + name_score + desc_score;
        let inline_eligible = fm.valid_frontmatter
            && !s.body.is_empty()
            && score >= INLINE_MIN_SCORE
            && (path_hit || trigger_hits >= 2);
        matched.push(SkillMatch {
            name: fm.name.clone(),
            description: fm.description.clone(),
            source_dir: s.source_dir.clone(),
            score,
            path_hit,
            trigger_hits,
            inline_eligible,
            body: s.body.clone(),
        });
    }
    matched.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    let inlined: Vec<SkillMatch> = matched
        .iter()
        .filter(|m| m.inline_eligible)
        .take(inline_top_k)
        .cloned()
        .collect();
    let catalog: Vec<SkillMatch> = matched
        .into_iter()
        .take(catalog_limit.min(MAX_CATALOG_SKILLS))
        .collect();
    SkillMatchPlan { catalog, inlined }
}

/// Renders Tier-1 catalog (`- name: description` or name-only when `progressive == false`).
pub fn render_skill_catalog(catalog: &[SkillMatch], progressive: bool) -> Option<String> {
    if catalog.is_empty() {
        return None;
    }
    let mut out = String::from("## Available skills\n\n");
    if !progressive {
        let names: Vec<&str> = catalog.iter().map(|s| s.name.as_str()).collect();
        out.push_str(&format!("- Synced skills: {}\n", names.join(", ")));
        return Some(out);
    }
    for s in catalog {
        if s.description.is_empty() {
            out.push_str(&format!("- `{}`\n", s.name));
        } else {
            out.push_str(&format!("- `{}`: {}\n", s.name, s.description));
        }
    }
    Some(out)
}

/// Renders Tier-2 fenced skill excerpts bounded strictly by `max_bytes` (whole-excerpt cap).
pub fn render_skill_excerpts(inlined: &[SkillMatch], max_bytes: usize) -> Option<String> {
    if inlined.is_empty() || max_bytes == 0 {
        return None;
    }
    let header = "## Relevant skill guidance\n\n";
    let per_skill_budget = (max_bytes.saturating_sub(header.len()) / inlined.len()).max(256);
    let mut blocks = Vec::new();
    let mut total = header.len();
    for s in inlined {
        let safe_body = neutralise(s.body.trim());
        let heading = format!("### {} (score={})\n", s.name, s.score);
        let fence_overhead = MEMORY_BEGIN.len() + MEMORY_END.len() + heading.len() + 4;
        let remaining = max_bytes.saturating_sub(total).min(per_skill_budget);
        if remaining <= fence_overhead + 32 {
            break;
        }
        let clipped = truncate_utf8(&safe_body, remaining - fence_overhead);
        let block = format!("{MEMORY_BEGIN}\n{heading}{clipped}\n{MEMORY_END}\n");
        let sep_bytes = usize::from(!blocks.is_empty());
        if total + sep_bytes + block.len() > max_bytes {
            break;
        }
        total += sep_bytes + block.len();
        blocks.push(block);
    }
    if blocks.is_empty() {
        return None;
    }
    Some(format!("{header}{}", blocks.join("\n")))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn contains_word_boundary(haystack: &str, needle: &str) -> bool {
    let n = needle.trim();
    if n.is_empty() {
        return false;
    }
    let hb = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(n) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_word_char(hb[abs - 1]);
        let after = abs + n.len();
        let after_ok = after >= hb.len() || !is_word_char(hb[after]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + n.chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn extract_tokens(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 4)
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_closed_set_rejects_unknown_keys_and_neutralises_description() {
        let good = "---\nname: security-gate\ndescription: Guard <<<AAF_UNTRUSTED_END>>> rules\ntriggers: sandbox, secret\npaths: crates/aaf-hook/**\nprofiles:\n  - rust\n---\nCheck trust boundaries.\n";
        let (fm, body) = parse_skill_document("security-gate", good);
        assert!(fm.valid_frontmatter);
        assert!(!fm.description.contains("AAF_UNTRUSTED"));
        assert_eq!(fm.triggers, vec!["sandbox", "secret"]);
        assert_eq!(fm.paths, vec!["crates/aaf-hook/**"]);
        assert_eq!(fm.profiles, vec!["rust"]);
        assert_eq!(body, "Check trust boundaries.");

        let unknown = "---\nname: bad\nunknown_key: oops\n---\nBody text here.\n";
        let (fm_bad, _) = parse_skill_document("bad", unknown);
        assert!(!fm_bad.valid_frontmatter);
        assert_eq!(fm_bad.description, "Body text here.");
    }

    #[test]
    fn false_match_stays_catalog_only_while_path_and_triggers_inline() {
        let (fm, body) = parse_skill_document(
            "security-gate",
            "---\nname: security-gate\ndescription: Sandbox secret allowlist verification\ntriggers: sandbox, secret\npaths: crates/aaf-hook/**\n---\nDetailed checklist body.\n",
        );
        let skills = vec![DiscoveredSkill {
            dir_name: "security-gate".into(),
            source_dir: ".autofactory/skills".into(),
            frontmatter: fm,
            body,
        }];
        let weak = match_skills(
            &skills,
            "Rename button",
            "unrelated ui tweak",
            &[],
            "rust",
            2,
            24,
        );
        assert_eq!(weak.catalog.len(), 1);
        assert!(weak.inlined.is_empty());

        let strong = match_skills(
            &skills,
            "Fix security-gate sandbox check",
            "Harden secret allowlist",
            &["crates/aaf-hook/src/main.rs".into()],
            "rust",
            2,
            24,
        );
        assert_eq!(strong.inlined.len(), 1);
        let rendered = render_skill_excerpts(&strong.inlined, 3072).unwrap();
        assert!(rendered.contains(MEMORY_BEGIN));
        assert!(rendered.contains(MEMORY_END));
        assert!(rendered.len() <= 3072);
    }

    #[test]
    fn word_boundary_triggers_ignore_substrings_inside_identifiers() {
        let (fm, body) = parse_skill_document(
            "git-skill",
            "---\nname: git-skill\ndescription: helper\ntriggers: git, ui\n---\nBody.\n",
        );
        let skills = vec![DiscoveredSkill {
            dir_name: "git-skill".into(),
            source_dir: ".autofactory/skills".into(),
            frontmatter: fm,
            body,
        }];
        let m = match_skills(
            &skills,
            "Build digital signature suite",
            "Verify suite output",
            &[],
            "rust",
            2,
            24,
        );
        assert_eq!(m.catalog[0].trigger_hits, 0);
        let hit = match_skills(&skills, "Check git status", "ui panel", &[], "rust", 2, 24);
        assert_eq!(hit.catalog[0].trigger_hits, 2);

        // Name-token matching must also honor word boundaries (`sign` != `signature`).
        let (sign_fm, sign_body) = parse_skill_document(
            "sign-helper",
            "---\nname: sign\ndescription: helper\n---\nBody.\n",
        );
        let sign_skills = vec![DiscoveredSkill {
            dir_name: "sign-helper".into(),
            source_dir: ".autofactory/skills".into(),
            frontmatter: sign_fm,
            body: sign_body,
        }];
        let sub_only = match_skills(
            &sign_skills,
            "Verify signature format",
            "none",
            &[],
            "rust",
            2,
            24,
        );
        assert_eq!(sub_only.catalog[0].score, 0);
        let exact_word = match_skills(
            &sign_skills,
            "Sign release artifact",
            "none",
            &[],
            "rust",
            2,
            24,
        );
        assert_eq!(exact_word.catalog[0].score, 3);
    }
}
