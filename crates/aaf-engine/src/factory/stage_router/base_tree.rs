//! Git base-tree existence checks for plan risk classification.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;

struct BaseTreeIndex {
    keys: HashSet<String>,
    has_unmapped_non_ascii: bool,
}

/// Per-plan cache of canonicalized base-tree path keys so plans referencing
/// multiple test paths invoke `git ls-tree -r -z` and hash keys at most once.
#[derive(Default)]
pub(super) struct BaseTreeCache {
    listing: RefCell<Option<Option<BaseTreeIndex>>>,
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
        // Fail closed immediately if `rel_path` contains a non-ASCII char not
        // covered by our exact NFD table (e.g. Japanese kana dakuten).
        let Some(rel_key) = canonical_icase_key(rel_path) else {
            return false;
        };
        let mut slot = self.listing.borrow_mut();
        let cached = slot.get_or_insert_with(|| {
            let raw = crate::git::cmd::git(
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
            .ok()?;
            let mut set = HashSet::new();
            let mut has_unmapped_non_ascii = false;
            for entry in raw.split('\0').filter(|s| !s.is_empty()) {
                match canonical_icase_key(entry) {
                    Some(k) => {
                        set.insert(k);
                    }
                    None => has_unmapped_non_ascii = true,
                }
            }
            Some(BaseTreeIndex {
                keys: set,
                has_unmapped_non_ascii,
            })
        });
        let Some(index) = cached.as_ref() else {
            return false;
        };
        if index.keys.contains(&rel_key) {
            return false;
        }
        // If `rel_path` is non-ASCII and the base tree also has an unmapped
        // non-ASCII entry, fail closed rather than risking a missed NFC/NFD hit.
        if !rel_path.is_ascii() && index.has_unmapped_non_ascii {
            return false;
        }
        true
    }
}

/// Canonical NFD + Unicode lowercase key for full relative paths (covering
/// directory components and file names alike) with canonical combining-class
/// ordering. Returns `None` (fail closed) on any non-ASCII code point outside
/// the exact decomposition table so APFS NFC/NFD variants can never fail open.
fn canonical_icase_key(path: &str) -> Option<String> {
    let mut out = String::with_capacity(path.len());
    let mut marks: Vec<(u8, char)> = Vec::new();
    for ch in path.chars() {
        for lower in ch.to_lowercase() {
            if lower.is_ascii() {
                flush_marks(&mut marks, &mut out);
                out.push(lower);
                continue;
            }
            if let Some(ccc) = combining_class(lower) {
                marks.push((ccc, lower));
                continue;
            }
            flush_marks(&mut marks, &mut out);
            if let Some(nfd) = covered_nfd_lower(lower) {
                for dc in nfd.chars() {
                    if let Some(ccc) = combining_class(dc) {
                        marks.push((ccc, dc));
                    } else {
                        flush_marks(&mut marks, &mut out);
                        out.push(dc);
                    }
                }
                continue;
            }
            let cp = lower as u32;
            if (0xAC00..=0xD7A3).contains(&cp) {
                // Algorithmic Hangul Syllable NFD (Unicode §3.12).
                let s = cp - 0xAC00;
                out.push(char::from_u32(0x1100 + s / 588)?);
                out.push(char::from_u32(0x1161 + (s % 588) / 28)?);
                let t = s % 28;
                if t > 0 {
                    out.push(char::from_u32(0x11A7 + t)?);
                }
                continue;
            }
            if is_non_decomposable_non_ascii(lower) {
                out.push(lower);
                continue;
            }
            return None;
        }
    }
    flush_marks(&mut marks, &mut out);
    Some(out)
}

fn flush_marks(marks: &mut Vec<(u8, char)>, out: &mut String) {
    if marks.is_empty() {
        return;
    }
    marks.sort_by_key(|&(ccc, _)| ccc);
    for (_, ch) in marks.drain(..) {
        out.push(ch);
    }
}

/// Canonical Combining Class (Unicode UAX #15) for combining marks produced by
/// Latin/Vietnamese/Cyrillic NFD decompositions.
fn combining_class(c: char) -> Option<u8> {
    Some(match c {
        '\u{031B}' => 216,              // horn (attached above right)
        '\u{0323}' | '\u{0326}' => 220, // dot/comma below
        '\u{0327}' | '\u{0328}' => 202, // cedilla / ogonek
        '\u{0300}'..='\u{0304}' | '\u{0306}'..='\u{030C}' | '\u{030F}' | '\u{0311}' => 230, // marks above
        _ => return None,
    })
}

/// Non-ASCII letters in Latin-1 / Latin Extended-A / Hangul Jamo that have NO
/// canonical NFD decomposition in Unicode (e.g. `ß`, `æ`, `ø`, `đ`, `ł`, `œ`).
fn is_non_decomposable_non_ascii(c: char) -> bool {
    matches!(
        c,
        '\u{00DF}'
            | '\u{00E6}'
            | '\u{00F0}'
            | '\u{00F8}'
            | '\u{00FE}'
            | '\u{0111}'
            | '\u{0127}'
            | '\u{0131}'
            | '\u{0138}'
            | '\u{0142}'
            | '\u{014B}'
            | '\u{0153}'
            | '\u{0167}'
            | '\u{1100}'..='\u{11FF}'
    )
}

/// Complete lowercase canonical NFD table for ALL canonically decomposable
/// Latin-1 (`U+00E0..=U+00FF`), ALL Latin Extended-A (`U+0100..=U+017F`),
/// Romanian `ș`/`ț`, Vietnamese (`U+01A1`/`U+01B0`/`U+1EA1..=U+1EF9`), and
/// Cyrillic decomposable letters (`ё`/`й`/`ѓ`/`ќ`/`ї`/`ў`).
fn covered_nfd_lower(c: char) -> Option<&'static str> {
    Some(match c {
        // Latin-1 (U+00E0..=U+00FF)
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
        // Full Latin Extended-A lowercase (U+0101..=U+017E)
        '\u{0101}' => "a\u{0304}",
        '\u{0103}' => "a\u{0306}",
        '\u{0105}' => "a\u{0328}",
        '\u{0107}' => "c\u{0301}",
        '\u{0109}' => "c\u{0302}",
        '\u{010B}' => "c\u{0307}",
        '\u{010D}' => "c\u{030C}",
        '\u{010F}' => "d\u{030C}",
        '\u{0113}' => "e\u{0304}",
        '\u{0115}' => "e\u{0306}",
        '\u{0117}' => "e\u{0307}",
        '\u{0119}' => "e\u{0328}",
        '\u{011B}' => "e\u{030C}",
        '\u{011D}' => "g\u{0302}",
        '\u{011F}' => "g\u{0306}",
        '\u{0121}' => "g\u{0307}",
        '\u{0123}' => "g\u{0327}",
        '\u{0125}' => "h\u{0302}",
        '\u{0129}' => "i\u{0303}",
        '\u{012B}' => "i\u{0304}",
        '\u{012D}' => "i\u{0306}",
        '\u{012F}' => "i\u{0328}",
        '\u{0135}' => "j\u{0302}",
        '\u{0137}' => "k\u{0327}",
        '\u{013A}' => "l\u{0301}",
        '\u{013C}' => "l\u{0327}",
        '\u{013E}' => "l\u{030C}",
        '\u{0144}' => "n\u{0301}",
        '\u{0146}' => "n\u{0327}",
        '\u{0148}' => "n\u{030C}",
        '\u{014D}' => "o\u{0304}",
        '\u{014F}' => "o\u{0306}",
        '\u{0151}' => "o\u{030B}",
        '\u{0155}' => "r\u{0301}",
        '\u{0157}' => "r\u{0327}",
        '\u{0159}' => "r\u{030C}",
        '\u{015B}' => "s\u{0301}",
        '\u{015D}' => "s\u{0302}",
        '\u{015F}' => "s\u{0327}",
        '\u{0161}' => "s\u{030C}",
        '\u{0163}' => "t\u{0327}",
        '\u{0165}' => "t\u{030C}",
        '\u{0169}' => "u\u{0303}",
        '\u{016B}' => "u\u{0304}",
        '\u{016D}' => "u\u{0306}",
        '\u{016F}' => "u\u{030A}",
        '\u{0171}' => "u\u{030B}",
        '\u{0173}' => "u\u{0328}",
        '\u{0175}' => "w\u{0302}",
        '\u{0177}' => "y\u{0302}",
        '\u{017A}' => "z\u{0301}",
        '\u{017C}' => "z\u{0307}",
        '\u{017E}' => "z\u{030C}",
        // Romanian & Vietnamese
        '\u{01A1}' => "o\u{031B}",
        '\u{01B0}' => "u\u{031B}",
        '\u{0219}' => "s\u{0326}",
        '\u{021B}' => "t\u{0326}",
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
        // Cyrillic decomposable lowercase
        '\u{0439}' => "\u{0438}\u{0306}",
        '\u{0451}' => "\u{0435}\u{0308}",
        '\u{0453}' => "\u{0433}\u{0301}",
        '\u{0457}' => "\u{0456}\u{0308}",
        '\u{045C}' => "\u{043A}\u{0301}",
        '\u{045E}' => "\u{0443}\u{0306}",
        _ => return None,
    })
}
