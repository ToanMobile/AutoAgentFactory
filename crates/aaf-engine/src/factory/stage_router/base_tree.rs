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
        let rel_lower = rel_path.to_lowercase();
        let rel_parent_lower = parent_lower(rel_path);
        let rel_non_ascii = !rel_path.is_ascii();
        for entry in entries {
            if entry.to_lowercase() == rel_lower {
                return false;
            }
            // Fail closed on APFS NFC vs NFD normalization variants (e.g. `é` vs
            // `e\u{0301}`) in the same case-folded directory without external crates.
            if rel_non_ascii && !entry.is_ascii() && parent_lower(entry) == rel_parent_lower {
                return false;
            }
        }
        true
    }
}

fn parent_lower(path: &str) -> String {
    Path::new(path)
        .parent()
        .and_then(Path::to_str)
        .unwrap_or("")
        .to_lowercase()
}
