//! Encrypted notes: the part of a branch description only key holders can
//! read. A note is one line of the description's text, so the server stores
//! and squash-merges it like any other line.

/// How a note's line starts. The rest is base64url of the sealed note.
pub const NOTE_PREFIX: &str = "oak-encrypted-note: ";

/// One note as it is stored: base64url of a sealed blob, whose header names
/// the folder and key version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedNote(pub Vec<u8>);

impl SealedNote {
    pub fn to_line(&self) -> String {
        format!(
            "{NOTE_PREFIX}{}",
            data_encoding::BASE64URL_NOPAD.encode(&self.0)
        )
    }

    pub fn header(&self) -> Option<super::BlobHeader> {
        super::BlobHeader::parse(&self.0)
    }

    fn parse_line(line: &str) -> Option<SealedNote> {
        let text = line.trim().strip_prefix(NOTE_PREFIX.trim_end())?.trim();
        let bytes = data_encoding::BASE64URL_NOPAD
            .decode(text.as_bytes())
            .ok()?;
        super::BlobHeader::parse(&bytes)?;
        Some(SealedNote(bytes))
    }
}

/// Split a stored description into its public text and its notes.
pub fn split(message: &str) -> (String, Vec<SealedNote>) {
    if !message.contains(NOTE_PREFIX.trim_end()) {
        return (message.to_string(), Vec::new());
    }
    let mut notes = Vec::new();
    let mut lines = Vec::new();
    for line in message.lines() {
        match SealedNote::parse_line(line) {
            Some(note) => notes.push(note),
            None => lines.push(line),
        }
    }
    let public = lines.join("\n").trim_end().to_string();
    (public, notes)
}

/// The stored form of a public text and its notes.
pub fn join(public: &str, notes: &[SealedNote]) -> String {
    let mut out = public.trim_end().to_string();
    for (index, note) in notes.iter().enumerate() {
        if !out.is_empty() {
            out.push_str(if index == 0 { "\n\n" } else { "\n" });
        }
        out.push_str(&note.to_line());
    }
    out
}

/// The public text of a description whose whole text is one path's note.
pub fn generated_public_text(path: &str, is_file: bool) -> String {
    if is_file {
        format!("{GENERATED_FILE}{path}")
    } else {
        format!("{GENERATED_FOLDER}{path}/")
    }
}

const GENERATED_FOLDER: &str = "Changes encrypted folder ";
const GENERATED_FILE: &str = "Changes encrypted file ";

/// Whether `text` is one [`generated_public_text`] makes.
pub fn is_generated_public_text(text: &str) -> bool {
    !text.contains('\n') && (text.starts_with(GENERATED_FOLDER) || text.starts_with(GENERATED_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypt::{BlobHeader, FolderId, BLOB_FORMAT_V1};

    fn note(byte: u8) -> SealedNote {
        let mut bytes = BlobHeader {
            format: BLOB_FORMAT_V1,
            folder: FolderId([byte; 16]),
            key_version: 1,
            file_id: [byte; 32],
        }
        .to_bytes()
        .to_vec();
        bytes.extend_from_slice(&[byte; 40]);
        SealedNote(bytes)
    }

    #[test]
    fn split_and_join() {
        let text = join("Fix the thing\n\nMore.", &[note(1), note(2)]);
        assert_eq!(
            split(&text),
            ("Fix the thing\n\nMore.".to_string(), vec![note(1), note(2)])
        );
        assert_eq!(split("plain\n"), ("plain\n".to_string(), vec![]));
        assert_eq!(split(&join("", &[note(1)])), (String::new(), vec![note(1)]));
        // Text that only looks like a note is text.
        let fake = "oak-encrypted-note: not-a-note";
        assert_eq!(split(fake), (fake.to_string(), vec![]));
    }
}
