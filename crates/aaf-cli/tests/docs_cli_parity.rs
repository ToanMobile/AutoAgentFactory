//! Ensures user-facing documentation and bundled `aaf-workflow` skill match
//! the live `aaf` CLI subcommands, board subcommands, and flags.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGET_DOCS: [&str; 5] = [
    "README.md",
    "docs/QUICKSTART.md",
    "docs/GUIDE.md",
    "docs/README.vi.md",
    "templates/skills/aaf-workflow/SKILL.md",
];

const FORBIDDEN_SNIPPETS: [&str; 6] = [
    "aaf watch",
    "aaf cockpit",
    "aaf sop",
    "aaf upgrade",
    "completions powershell",
    "board steer",
];

fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    match manifest.join("../..").canonicalize() {
        Ok(root) => root,
        Err(err) => panic!("failed to resolve workspace root: {err}"),
    }
}

fn help_subcommands(args: &[&str]) -> BTreeSet<String> {
    let mut full_args = args.to_vec();
    full_args.push("--help");
    let output = match Command::new(env!("CARGO_BIN_EXE_aaf"))
        .args(&full_args)
        .output()
    {
        Ok(out) => out,
        Err(err) => panic!("failed to run aaf {full_args:?}: {err}"),
    };
    assert!(
        output.status.success(),
        "aaf {full_args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let mut cmds = BTreeSet::new();
    let mut in_commands = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "Commands:" {
            in_commands = true;
            continue;
        }
        if !in_commands {
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if !line.starts_with(' ') && !line.starts_with('\t') {
            break;
        }
        if let Some(name) = trimmed.split_whitespace().next()
            && !name.is_empty()
        {
            cmds.insert(name.to_string());
        }
    }
    assert!(
        !cmds.is_empty(),
        "parsed 0 commands from `aaf {full_args:?}`:\n{text}"
    );
    cmds
}

fn is_placeholder_or_flag(tok: &str) -> bool {
    tok.is_empty()
        || tok.starts_with('-')
        || tok.starts_with('<')
        || tok.starts_with('[')
        || tok.starts_with('"')
        || tok.starts_with('\'')
}

fn contains_cmd_phrase(line: &str, phrase: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(phrase) {
        let before_ok = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        let after = &rest[pos + phrase.len()..];
        let after_ok = after
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'));
        if before_ok && after_ok {
            return true;
        }
        rest = &rest[pos + phrase.len()..];
    }
    false
}

fn clean_token(raw: &str) -> &str {
    raw.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | ')' | '(' | '`' | '*' | '\\'))
}

fn check_command_tokens(
    file: &str,
    line_no: usize,
    tokens: &[&str],
    top_cmds: &BTreeSet<String>,
    sub_cmds: &[(&str, &BTreeSet<String>)],
) {
    let Some(first_raw) = tokens.first().copied() else {
        return;
    };
    let first = clean_token(first_raw);
    if is_placeholder_or_flag(first) {
        return;
    }
    let mut resolved_tops = Vec::new();
    for part in first.split(['|', '/']) {
        let part = clean_token(part);
        if is_placeholder_or_flag(part) {
            continue;
        }
        assert!(
            top_cmds.contains(part),
            "{file}:{line_no}: unknown top-level command `aaf {part}` (in `{first}`)"
        );
        resolved_tops.push(part);
    }
    if resolved_tops.len() != 1 {
        return;
    }
    let top = resolved_tops[0];
    let Some((_, valid_subs)) = sub_cmds.iter().find(|(name, _)| *name == top) else {
        return;
    };
    let Some(second_raw) = tokens.get(1).copied() else {
        return;
    };
    let second = clean_token(second_raw);
    if is_placeholder_or_flag(second) {
        return;
    }
    for part in second.split(['|', '/']) {
        let part = clean_token(part);
        if is_placeholder_or_flag(part) {
            continue;
        }
        assert!(
            valid_subs.contains(part),
            "{file}:{line_no}: unknown subcommand `aaf {top} {part}` (in `{second}`)"
        );
    }
}

fn backtick_spans(line: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        spans.push(&after[..end]);
        rest = &after[end + 1..];
    }
    spans
}

#[test]
fn docs_and_aaf_workflow_match_live_cli_commands() {
    let root = workspace_root();
    let top_cmds = help_subcommands(&[]);
    let board_cmds = help_subcommands(&["board"]);
    let accounts_cmds = help_subcommands(&["accounts"]);
    let proof_cmds = help_subcommands(&["proof"]);
    let skills_cmds = help_subcommands(&["skills"]);
    let memory_cmds = help_subcommands(&["memory"]);
    let executors_cmds = help_subcommands(&["executors"]);
    let sub_cmds = [
        ("board", &board_cmds),
        ("accounts", &accounts_cmds),
        ("proof", &proof_cmds),
        ("skills", &skills_cmds),
        ("memory", &memory_cmds),
        ("executors", &executors_cmds),
    ];

    for rel in TARGET_DOCS {
        let path = root.join(rel);
        let text = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => panic!("failed to read {}: {err}", path.display()),
        };

        for (idx, line) in text.lines().enumerate() {
            let line_no = idx + 1;

            for forbidden in FORBIDDEN_SNIPPETS {
                if forbidden == "board steer" {
                    if contains_cmd_phrase(line, "board steer") && line.contains("--note") {
                        panic!(
                            "{rel}:{line_no}: `aaf board steer` takes a positional <NOTE>, not `--note`"
                        );
                    }
                } else if contains_cmd_phrase(line, forbidden) {
                    panic!("{rel}:{line_no}: stale CLI reference `{forbidden}` found");
                }
            }

            for span in backtick_spans(line) {
                if let Some(after) = span.trim().strip_prefix("aaf ") {
                    let tokens: Vec<&str> = after.split_whitespace().collect();
                    check_command_tokens(rel, line_no, &tokens, &top_cmds, &sub_cmds);
                }
            }

            let trimmed = line.trim();
            if let Some(after) = trimmed.strip_prefix("aaf ") {
                let tokens: Vec<&str> = after.split_whitespace().collect();
                check_command_tokens(rel, line_no, &tokens, &top_cmds, &sub_cmds);
            }
        }
    }
}
