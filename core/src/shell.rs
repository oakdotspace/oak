//! Quoting for the shell commands Oak suggests. Branch names, paths and
//! search terms are other people's text, so they never go into a command as
//! they are.

/// Quote one argument for POSIX shells: plain-safe strings pass through
/// untouched, anything else is single-quoted (with embedded single quotes
/// spliced as `'\''`).
pub fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@'));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn quotes_only_what_needs_it() {
        for plain in ["main", "feat/a-b_c.1", "org/repo", "a:b@c"] {
            assert_eq!(shell_quote(plain), plain);
        }
        for (raw, quoted) in [
            ("", "''"),
            ("two words", "'two words'"),
            ("a;b", "'a;b'"),
            ("$(x)", "'$(x)'"),
            ("it's", r"'it'\''s'"),
        ] {
            assert_eq!(shell_quote(raw), quoted);
        }
    }
}
