//! Text for a terminal, with everything in it that could do more than be read
//! made visible.
//!
//! Most of what Oak prints is other people's: file contents, branch names and
//! descriptions, mark logs, a server's error messages. On a terminal an escape
//! sequence in it can rewrite what is already on screen, retitle the window,
//! put text on the clipboard or hide a line, and a bidirectional control can
//! make code read differently from what it does. So on its way to a terminal
//! (and only there: a pipe gets the exact bytes) every control character is
//! shown instead of sent, except newlines, tabs, and the plain colors Oak
//! itself prints.

use std::borrow::Cow;
use std::fmt::Write as _;

/// `text` as a terminal may have it. Control characters are written the way
/// `less` and `cat -v` write them (`^[`), the rest as `<U+202E>`.
pub(crate) fn visible(text: &str) -> Cow<'_, str> {
    if !text.chars().any(suspicious) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let len = match color(rest) {
            Some(len) => {
                out.push_str(&rest[..len]);
                len
            }
            None => {
                push(&mut out, c, &rest[c.len_utf8()..]);
                c.len_utf8()
            }
        };
        rest = &rest[len..];
    }
    Cow::Owned(out)
}

/// A JSON document for a terminal: still JSON, and still the same values.
/// serde escapes the C0 controls itself; the ones it leaves can only be inside
/// strings, where `\u` escapes mean the same.
pub(crate) fn visible_json(document: &str) -> Cow<'_, str> {
    let hidden = |c: char| suspicious(c) && c >= '\u{7f}';
    if !document.chars().any(hidden) {
        return Cow::Borrowed(document);
    }
    let mut out = String::with_capacity(document.len() + 16);
    for c in document.chars() {
        if hidden(c) {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn suspicious(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t')) || is_bidi_control(c)
}

/// The characters that reorder the text around them (CVE-2021-42574). The
/// marks that only hint at a direction (U+200E, U+200F, U+061C) can't.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn push(out: &mut String, c: char, after: &str) {
    match c {
        // A CRLF file's line end; alone it would go back over the line.
        '\r' if ends_line(after) => out.push(c),
        c if !suspicious(c) => out.push(c),
        '\0'..='\u{1f}' => {
            out.push('^');
            out.push(char::from(c as u8 + b'@'));
        }
        '\u{7f}' => out.push_str("^?"),
        c => {
            let _ = write!(out, "<U+{:04X}>", u32::from(c));
        }
    }
}

/// Whether nothing but colors comes before the end of the line.
fn ends_line(mut after: &str) -> bool {
    while let Some(len) = color(after) {
        after = &after[len..];
    }
    after.is_empty() || after.starts_with('\n')
}

/// The length of the color sequence `text` starts with: one of those Oak
/// prints, which change how the text after them looks and nothing else. Black,
/// concealed and background colors, which can hide text, are not among them.
fn color(text: &str) -> Option<usize> {
    let codes = text.strip_prefix("\x1b[")?;
    let end = codes.find('m').filter(|end| *end <= 16)?;
    codes[..end]
        .split(';')
        .all(|code| {
            matches!(
                code,
                "" | "0" | "1" | "2" | "3" | "4" | "22" | "23" | "24" | "39"
            ) || matches!(code.as_bytes(), [b'3' | b'9', b'1'..=b'7'])
        })
        .then_some(2 + end + 1)
}

#[cfg(test)]
mod tests {
    use super::{visible, visible_json};
    use std::borrow::Cow;

    #[test]
    fn ordinary_text_is_untouched() {
        for text in [
            "",
            "plain\ttabbed\nnext line\n",
            "crlf\r\nlines\r\n",
            "a line of a CRLF file\r",
            "\x1b[32m+a colored one\r\x1b[0m\nnext",
            "\u{e9}\u{4e2d}\u{1f468}\u{200d}\u{1f469} \u{5d0}\u{200f}!",
        ] {
            assert_eq!(visible(text), text);
        }
        assert!(matches!(visible("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn oaks_own_colors_pass() {
        for text in [
            "\x1b[0m\x1b[1m\x1b[32mok\x1b[0m",
            "\x1b[1;31mbold red\x1b[m",
            "\x1b[92m\x1b[4mx\x1b[24;39m",
        ] {
            assert_eq!(visible(text), text);
        }
    }

    #[test]
    fn whatever_else_a_terminal_would_act_on_is_shown() {
        for (raw, shown) in [
            // Clear the screen, move up and erase the line.
            ("\x1b[2J\x1b[1A\x1b[2K", "^[[2J^[[1A^[[2K"),
            // Set the title, write the clipboard, start a link.
            ("\x1b]0;title\x07", "^[]0;title^G"),
            ("\x1b]52;c;ZXZpbA==\x1b\\", "^[]52;c;ZXZpbA==^[\\"),
            (
                "\x1b]8;;https://evil.example\x07",
                "^[]8;;https://evil.example^G",
            ),
            // The one-character forms of the same.
            ("\u{9b}2J\u{9d}0;t\u{9c}", "<U+009B>2J<U+009D>0;t<U+009C>"),
            // Go back over what was printed.
            ("safe\rEVIL", "safe^MEVIL"),
            ("safe\x08\x08", "safe^H^H"),
            ("\x7f\0", "^?^@"),
            // Hidden: concealed, black, a background, more than a color.
            ("\x1b[8mx", "^[[8mx"),
            ("\x1b[30mx", "^[[30mx"),
            ("\x1b[41mx", "^[[41mx"),
            ("\x1b[38;5;0mx", "^[[38;5;0mx"),
            ("\x1b[1", "^[[1"),
            // Code that reads differently from what it does.
            ("a\u{202e}b\u{2066}c", "a<U+202E>b<U+2066>c"),
        ] {
            assert_eq!(visible(raw), shown);
        }
    }

    #[test]
    fn json_keeps_its_values() {
        let value = serde_json::json!({"a": "\x1b[2J\u{9b}2J\u{7f}\u{202e}\u{e9}\n"});
        let raw = value.to_string();
        let shown = visible_json(&raw);
        assert!(!shown.chars().any(|c| c.is_control() || c == '\u{202e}'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shown).unwrap(),
            value
        );
        assert!(matches!(visible_json("{\"a\":1}"), Cow::Borrowed(_)));
    }
}
