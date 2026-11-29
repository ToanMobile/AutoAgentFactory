//! Symlink-safe repository skill scanner (`aaf 0.7.0`).
//!
//! Scans `.autofactory/skills`, `.claude/skills`, `.agents/skills`, and
//! `.agent/skills` strictly inside `repo_root` (first match wins per skill name;
//! never scans `$HOME`). Rejects symlinked directories, symlinked `SKILL.md`
//! files, canonical path escapes outside `repo_root`, and files exceeding 64 KiB.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use aaf_domain::skill_match::{DiscoveredSkill, parse_skill_document};

/// Ordered repo-local skill directories (highest priority first).
pub const SKILL_SCAN_ROOTS: [&str; 4] = [
    ".autofactory/skills",
    ".claude/skills",
    ".agents/skills",
    ".agent/skills",
];

/// Hard ceiling on `SKILL.md` size read from disk (prevents oversized/FIFO reads).
pub const MAX_SKILL_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillScanReport {
    pub skills: Vec<DiscoveredSkill>,
    pub skipped_symlinks: usize,
    pub skipped_oversized: usize,
}

/// Scans repo-local skill directories without ever following symlinks or
/// escaping `repo_root`.
pub fn scan_repo_skills(repo_root: &Path) -> SkillScanReport {
    let mut report = SkillScanReport::default();
    let Ok(root_canon) = fs::canonicalize(repo_root) else {
        return report;
    };
    let mut seen_names: BTreeSet<String> = BTreeSet::new();

    for rel in SKILL_SCAN_ROOTS {
        let Some(base_dir) = open_contained_dir(repo_root, &root_canon, rel, &mut report) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&base_dir) else {
            continue;
        };
        let mut children: Vec<_> = entries.flatten().collect();
        children.sort_by_key(|e| e.file_name());

        for entry in children {
            let Some(dir_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if dir_name.starts_with('.') {
                continue;
            }
            let dir_path = entry.path();
            let Ok(dir_meta) = fs::symlink_metadata(&dir_path) else {
                continue;
            };
            if dir_meta.file_type().is_symlink() {
                report.skipped_symlinks += 1;
                continue;
            }
            if !dir_meta.is_dir() {
                continue;
            }
            let skill_path = dir_path.join("SKILL.md");
            let Ok(file_meta) = fs::symlink_metadata(&skill_path) else {
                continue;
            };
            if file_meta.file_type().is_symlink() {
                report.skipped_symlinks += 1;
                continue;
            }
            if !file_meta.is_file() {
                continue;
            }
            if file_meta.len() > MAX_SKILL_FILE_BYTES {
                report.skipped_oversized += 1;
                continue;
            }
            let Ok(canon_file) = fs::canonicalize(&skill_path) else {
                continue;
            };
            if !canon_file.starts_with(&root_canon) {
                report.skipped_symlinks += 1;
                continue;
            }
            let Ok(raw) = fs::read_to_string(&canon_file) else {
                continue;
            };
            let (frontmatter, body) = parse_skill_document(&dir_name, &raw);
            let dedup_key = frontmatter.name.to_ascii_lowercase();
            if !seen_names.insert(dedup_key) {
                continue;
            }
            report.skills.push(DiscoveredSkill {
                dir_name,
                source_dir: rel.to_string(),
                frontmatter,
                body,
            });
        }
    }
    report
}

/// Validates every path component of `rel` under `repo_root` with `symlink_metadata`
/// and verifies canonical containment inside `root_canon`.
fn open_contained_dir(
    repo_root: &Path,
    root_canon: &Path,
    rel: &str,
    report: &mut SkillScanReport,
) -> Option<std::path::PathBuf> {
    let mut cur = repo_root.to_path_buf();
    for seg in rel.split('/') {
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            report.skipped_symlinks += 1;
            return None;
        }
        if !meta.is_dir() {
            return None;
        }
    }
    let canon = fs::canonicalize(&cur).ok()?;
    if !canon.starts_with(root_canon) {
        report.skipped_symlinks += 1;
        return None;
    }
    Some(canon)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn scanner_rejects_symlinks_oversized_and_prioritizes_autofactory_skills() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "TOP SECRET KEY").unwrap();

        // 1. Same skill name in both `.autofactory/skills` and `.claude/skills` -> `.autofactory` wins.
        let auto_s = dir.path().join(".autofactory/skills/db-rules");
        let claude_s = dir.path().join(".claude/skills/db-rules");
        fs::create_dir_all(&auto_s).unwrap();
        fs::create_dir_all(&claude_s).unwrap();
        fs::write(
            auto_s.join("SKILL.md"),
            "---\nname: db-rules\ndescription: From autofactory\n---\nBody A\n",
        )
        .unwrap();
        fs::write(
            claude_s.join("SKILL.md"),
            "---\nname: db-rules\ndescription: From claude\n---\nBody B\n",
        )
        .unwrap();

        // 2. Oversized skill (> 64 KiB) must be skipped.
        let big = dir.path().join(".claude/skills/huge-skill");
        fs::create_dir_all(&big).unwrap();
        fs::write(big.join("SKILL.md"), "x".repeat(70_000)).unwrap();

        // 3. Symlinked SKILL.md pointing outside repo must be skipped.
        #[cfg(unix)]
        {
            let evil = dir.path().join(".claude/skills/evil-link");
            fs::create_dir_all(&evil).unwrap();
            std::os::unix::fs::symlink(&secret, evil.join("SKILL.md")).unwrap();
        }

        let report = scan_repo_skills(dir.path());
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.skills[0].source_dir, ".autofactory/skills");
        assert_eq!(report.skills[0].frontmatter.description, "From autofactory");
        assert_eq!(report.skipped_oversized, 1);
        #[cfg(unix)]
        assert_eq!(report.skipped_symlinks, 1);
    }
}
