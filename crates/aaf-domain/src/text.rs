//! Pure text sanitization, single-line collapsing, and ANSI escape stripping.
//!
//! Zero I/O and zero external dependencies.

use std::borrow::Cow;

fn collapse_one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(256));
    let mut need_space = false;
    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                need_space = true;
            }
        } else {
            if need_space {
                out.push(' ');
                need_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn truncate_in_place(s: &mut String, max_chars: usize) -> bool {
    if let Some((byte_idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(byte_idx);
        true
    } else {
        false
    }
}

/// Collapses control characters and whitespace runs into single spaces and
/// truncates cleanly on a UTF-8 boundary to at most `max_chars` characters.
pub fn one_line(text: &str, max_chars: usize) -> String {
    let mut flat = collapse_one_line(text);
    truncate_in_place(&mut flat, max_chars);
    flat
}

/// Collapses control characters and whitespace runs into single spaces,
/// truncates cleanly on a UTF-8 boundary to `max_chars` characters, and appends
/// `"..."` when characters were omitted.
pub fn one_line_ellipsis(text: &str, max_chars: usize) -> String {
    let mut flat = collapse_one_line(text);
    if truncate_in_place(&mut flat, max_chars) {
        flat.push_str("...");
    }
    flat
}

/// Strips ANSI CSI (`\x1b\[[0-?]*[ -/]*[@-~]`) and OSC
/// (`\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)`) escape sequences from PTY/CLI output.
///
/// Unrecognized or unterminated `\x1b` bytes are removed without swallowing
/// following payload text. Returns [`Cow::Borrowed`] when `input` contains no
/// `\x1b` byte.
pub fn strip_ansi_escapes(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut seg_start = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        out.push_str(&input[seg_start..i]);
        if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                j += 1;
            }
            while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                i = j + 1;
                seg_start = i;
                continue;
            }
        } else if i + 1 < bytes.len() && bytes[i + 1] == b']' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j] != 0x07 && bytes[j] != 0x1b {
                j += 1;
            }
            let end = if j < bytes.len() && bytes[j] == 0x07 {
                Some(j + 1)
            } else if j + 1 < bytes.len() && bytes[j] == 0x1b && bytes[j + 1] == b'\\' {
                Some(j + 2)
            } else {
                None
            };
            if let Some(next_i) = end {
                i = next_i;
                seg_start = i;
                continue;
            }
        }
        // Drop bare or unterminated ESC without swallowing subsequent payload bytes.
        i += 1;
        seg_start = i;
    }
    out.push_str(&input[seg_start..]);
    Cow::Owned(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn one_line_collapses_whitespace_and_control_chars_with_utf8_bounds() {
        assert_eq!(one_line("  \n\t\u{7}\r  ", 10), "");
        assert_eq!(
            one_line("  line one\n\tline two\u{7}   end  ", 100),
            "line one line two end"
        );
        assert_eq!(one_line("abcdef", 4), "abcd");
        assert_eq!(one_line("abcdef", 0), "");
        assert_eq!(one_line("Tiếng Việt", 5), "Tiếng");
        assert_eq!(one_line("Tiếng Việt", 10), "Tiếng Việt");
    }

    #[test]
    fn one_line_ellipsis_appends_dots_only_when_truncated() {
        assert_eq!(one_line_ellipsis("  a \n b  ", 5), "a b");
        assert_eq!(one_line_ellipsis("abc", 3), "abc");
        assert_eq!(one_line_ellipsis("abcd", 3), "abc...");
        assert_eq!(one_line_ellipsis("Tiếng Việt", 5), "Tiếng...");
        assert_eq!(one_line_ellipsis("", 0), "");
        assert_eq!(one_line_ellipsis("x", 0), "...");
    }

    #[test]
    fn strip_ansi_escapes_borrows_clean_text_and_strips_csi_osc_safely() {
        let plain = "plain text\nno escapes";
        assert!(matches!(strip_ansi_escapes(plain), Cow::Borrowed(_)));
        assert_eq!(strip_ansi_escapes(plain), plain);

        let pty = "\x1b]0;gemini-cli\x07\x1b[?25l\x1b[32m{\"answers\":\x1b[0m\
                   \x1b[38:2:255:0:0m[]}\x1b[0m\x1b]8;;https://example.com\x1b\\done\x1b]8;;\x1b\\";
        assert_eq!(strip_ansi_escapes(pty), "{\"answers\":[]}done");

        // Multi-byte UTF-8 surrounding escapes never splits codepoints.
        let utf8 = "Tiếng \x1b[31mViệt\x1b[0m \x1b]8;;https://x\x07ok\x1b]8;;\x07!";
        assert_eq!(strip_ansi_escapes(utf8), "Tiếng Việt ok!");

        // Unterminated OSC/CSI or bare ESC drops ESC without swallowing payload.
        assert_eq!(
            strip_ansi_escapes("\x1b]unterminated\x1b[32mok\x1b[0m\x1b"),
            "]unterminatedok"
        );
        assert_eq!(strip_ansi_escapes("\x1b\x1b[31mhi\x1b[0m"), "hi");
    }
}
