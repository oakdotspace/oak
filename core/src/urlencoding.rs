//! Percent-encoding for URL path segments and query values.
//!
//! `encode` keeps only the RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`)
//! and writes every other byte as uppercase `%XX`, so `/` in a branch name or
//! path becomes `%2F` and stays one segment. `decode` reverses it; it does not
//! turn `+` into a space.

use std::borrow::Cow;
use std::string::FromUtf8Error;

pub fn encode(input: &str) -> Cow<'_, str> {
    let unreserved = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
    if input.bytes().all(unreserved) {
        return Cow::Borrowed(input);
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() * 3);
    for b in input.bytes() {
        if unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
    Cow::Owned(out)
}

/// Decodes `%XX` escapes. A `%` not followed by two hex digits is kept as is.
pub fn decode(input: &str) -> Result<Cow<'_, str>, FromUtf8Error> {
    if !input.contains('%') {
        return Ok(Cow::Borrowed(input));
    }
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_everything_but_unreserved() {
        assert_eq!(encode("feature/x y"), "feature%2Fx%20y");
        assert_eq!(encode("a-b.c_d~e"), "a-b.c_d~e");
        assert_eq!(encode("é&="), "%C3%A9%26%3D");
        assert!(matches!(encode("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn decodes_escapes_and_keeps_bad_ones() {
        assert_eq!(decode("feature%2fx%20y").unwrap(), "feature/x y");
        assert_eq!(decode("a+b").unwrap(), "a+b");
        assert_eq!(decode("100%").unwrap(), "100%");
        assert_eq!(decode("%zz%4").unwrap(), "%zz%4");
        assert_eq!(decode("%C3%A9").unwrap(), "é");
        assert!(decode("%FF").is_err());
        assert_eq!(decode(&encode("a/b c?d")).unwrap(), "a/b c?d");
    }
}
