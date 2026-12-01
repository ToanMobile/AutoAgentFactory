//! Git base-tree existence checks for plan risk classification.

use std::cell::RefCell;
use std::path::Path;

/// Per-plan cache of the base-tree NUL-delimited file listing so plans
/// referencing multiple test paths invoke `git ls-tree -r -z` at most once.
#[derive(Default)]
pub(super) struct BaseTreeCache {
    listing: RefCell<Option<Option<Vec<String>>>>,
}

impl BaseTreeCache {
    pub(super) fn is_absent(&self, root: &Path, base_ref: &str, rel_path: &str) -> bool {
        if std::fs::symlink_metadata(root.join(rel_path)).is_ok() {
            return false;
        }
        if !root.join(".git").exists() {
            return true;
        }
        let Ok(base) = crate::factory::resolve_base(root, base_ref) else {
            return false;
        };
        let sp = base.start_point();
        // O(1) exact pathspec check first so existing exact-case files fail
        // closed without listing the whole base tree.
        let Ok(exact) = crate::git::cmd::git(
            root,
            &[
                "-c",
                "core.quotePath=false",
                "ls-tree",
                "-z",
                "--name-only",
                sp.as_str(),
                "--",
                rel_path,
            ],
        ) else {
            return false;
        };
        if !exact.is_empty() {
            return false;
        }
        let ignore_case = cfg!(any(target_os = "macos", target_os = "windows"))
            || crate::git::cmd::git(root, &["config", "--bool", "core.ignorecase"])
                .is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"));
        if !ignore_case {
            return true;
        }
        let mut slot = self.listing.borrow_mut();
        let entries = slot.get_or_insert_with(|| {
            crate::git::cmd::git(
                root,
                &[
                    "-c",
                    "core.quotePath=false",
                    "ls-tree",
                    "-r",
                    "-z",
                    "--name-only",
                    sp.as_str(),
                ],
            )
            .ok()
            .map(|raw| {
                raw.split('\0')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
        });
        let Some(entries) = entries.as_ref() else {
            return false;
        };
        let rel_key = canonical_icase_key(rel_path);
        !entries
            .iter()
            .any(|entry| canonical_icase_key(entry) == rel_key)
    }
}

/// Canonical NFD + Unicode lowercase key for full relative paths (covering
/// directory components and file names alike), so APFS NFC/NFD equivalents
/// (e.g. `Tëst/café_test.rs` vs `Te\u{0308}st/cafe\u{0301}_test.rs`) compare
/// equal without false-positiving on unrelated non-ASCII siblings.
fn canonical_icase_key(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        for lower in ch.to_lowercase() {
            decompose_char(lower, &mut out);
        }
    }
    out
}

/// Canonical NFD decomposition for lowercase Latin-1 (`U+00E0..=U+00FF`),
/// Latin Extended-A/Vietnamese common precomposed letters, and algorithmic
/// Hangul syllables (`U+AC00..=U+D7A3`) without external crates.
fn decompose_char(c: char, out: &mut String) {
    let cp = c as u32;
    // Algorithmic Hangul Syllable NFD (Unicode §3.12).
    if (0xAC00..=0xD7A3).contains(&cp) {
        let s = cp - 0xAC00;
        let l = 0x1100 + s / 588;
        let v = 0x1161 + (s % 588) / 28;
        let t = s % 28;
        if let Some(lc) = char::from_u32(l) {
            out.push(lc);
        }
        if let Some(vc) = char::from_u32(v) {
            out.push(vc);
        }
        if t > 0
            && let Some(tc) = char::from_u32(0x11A7 + t)
        {
            out.push(tc);
        }
        return;
    }
    if let Some(nfd) = latin_nfd_lower(c) {
        out.push_str(nfd);
        return;
    }
    out.push(c);
}

fn latin_nfd_lower(c: char) -> Option<&'static str> {
    Some(match c {
        // Latin-1 lowercase precomposed vowels/consonants (U+00E0..=U+00FF)
        '\u{00E0}' => "a\u{0300}",
        '\u{00E1}' => "a\u{0301}",
        '\u{00E2}' => "a\u{0302}",
        '\u{00E3}' => "a\u{0303}",
        '\u{00E4}' => "a\u{0308}",
        '\u{00E5}' => "a\u{030A}",
        '\u{00E7}' => "c\u{0327}",
        '\u{00E8}' => "e\u{0300}",
        '\u{00E9}' => "e\u{0301}",
        '\u{00EA}' => "e\u{0302}",
        '\u{00EB}' => "e\u{0308}",
        '\u{00EC}' => "i\u{0300}",
        '\u{00ED}' => "i\u{0301}",
        '\u{00EE}' => "i\u{0302}",
        '\u{00EF}' => "i\u{0308}",
        '\u{00F1}' => "n\u{0303}",
        '\u{00F2}' => "o\u{0300}",
        '\u{00F3}' => "o\u{0301}",
        '\u{00F4}' => "o\u{0302}",
        '\u{00F5}' => "o\u{0303}",
        '\u{00F6}' => "o\u{0308}",
        '\u{00F9}' => "u\u{0300}",
        '\u{00FA}' => "u\u{0301}",
        '\u{00FB}' => "u\u{0302}",
        '\u{00FC}' => "u\u{0308}",
        '\u{00FD}' => "y\u{0301}",
        '\u{00FF}' => "y\u{0308}",
        // Common Latin Extended-A / Vietnamese lowercase precomposed letters
        '\u{0101}' => "a\u{0304}",
        '\u{0103}' => "a\u{0306}",
        '\u{0105}' => "a\u{0328}",
        '\u{0107}' => "c\u{0301}",
        '\u{010D}' => "c\u{030C}",
        '\u{0113}' => "e\u{0304}",
        '\u{011B}' => "e\u{030C}",
        '\u{0129}' => "i\u{0303}",
        '\u{012B}' => "i\u{0304}",
        '\u{0144}' => "n\u{0301}",
        '\u{0148}' => "n\u{030C}",
        '\u{014D}' => "o\u{0304}",
        '\u{0159}' => "r\u{030C}",
        '\u{015B}' => "s\u{0301}",
        '\u{0161}' => "s\u{030C}",
        '\u{0169}' => "u\u{0303}",
        '\u{016B}' => "u\u{0304}",
        '\u{016F}' => "u\u{030A}",
        '\u{017A}' => "z\u{0301}",
        '\u{017C}' => "z\u{0307}",
        '\u{017E}' => "z\u{030C}",
        '\u{01A1}' => "o\u{031B}",
        '\u{01B0}' => "u\u{031B}",
        '\u{1EA1}' => "a\u{0323}",
        '\u{1EA3}' => "a\u{0309}",
        '\u{1EA5}' => "a\u{0302}\u{0301}",
        '\u{1EA7}' => "a\u{0302}\u{0300}",
        '\u{1EA9}' => "a\u{0302}\u{0309}",
        '\u{1EAB}' => "a\u{0302}\u{0303}",
        '\u{1EAD}' => "a\u{0323}\u{0302}",
        '\u{1EAF}' => "a\u{0306}\u{0301}",
        '\u{1EB1}' => "a\u{0306}\u{0300}",
        '\u{1EB3}' => "a\u{0306}\u{0309}",
        '\u{1EB5}' => "a\u{0306}\u{0303}",
        '\u{1EB7}' => "a\u{0323}\u{0306}",
        '\u{1EB9}' => "e\u{0323}",
        '\u{1EBB}' => "e\u{0309}",
        '\u{1EBD}' => "e\u{0303}",
        '\u{1EBF}' => "e\u{0302}\u{0301}",
        '\u{1EC1}' => "e\u{0302}\u{0300}",
        '\u{1EC3}' => "e\u{0302}\u{0309}",
        '\u{1EC5}' => "e\u{0302}\u{0303}",
        '\u{1EC7}' => "e\u{0323}\u{0302}",
        '\u{1EC9}' => "i\u{0309}",
        '\u{1ECB}' => "i\u{0323}",
        '\u{1ECD}' => "o\u{0323}",
        '\u{1ECF}' => "o\u{0309}",
        '\u{1ED1}' => "o\u{0302}\u{0301}",
        '\u{1ED3}' => "o\u{0302}\u{0300}",
        '\u{1ED5}' => "o\u{0302}\u{0309}",
        '\u{1ED7}' => "o\u{0302}\u{0303}",
        '\u{1ED9}' => "o\u{0323}\u{0302}",
        '\u{1EDB}' => "o\u{031B}\u{0301}",
        '\u{1EDD}' => "o\u{031B}\u{0300}",
        '\u{1EDF}' => "o\u{031B}\u{0309}",
        '\u{1EE1}' => "o\u{031B}\u{0303}",
        '\u{1EE3}' => "o\u{031B}\u{0323}",
        '\u{1EE5}' => "u\u{0323}",
        '\u{1EE7}' => "u\u{0309}",
        '\u{1EE9}' => "u\u{031B}\u{0301}",
        '\u{1EEB}' => "u\u{031B}\u{0300}",
        '\u{1EED}' => "u\u{031B}\u{0309}",
        '\u{1EEF}' => "u\u{031B}\u{0303}",
        '\u{1EF1}' => "u\u{031B}\u{0323}",
        '\u{1EF3}' => "y\u{0300}",
        '\u{1EF5}' => "y\u{0323}",
        '\u{1EF7}' => "y\u{0309}",
        '\u{1EF9}' => "y\u{0303}",
        _ => return None,
    })
}
