//! A push body that carries file bytes as bytes.
//!
//! A push as JSON spells every content byte as a number, about 3.3 bytes each
//! that both sides format and parse. A framed body is the same JSON with the
//! files' *stored* bytes (zstd when that is smaller, what the server keeps)
//! after it:
//!
//! ```text
//!   "OAKPUSH1" | u32 LE json length | json | stored bytes, end to end
//! ```
//!
//! The JSON is the ordinary push plus `framed`: one `[index, length]` per
//! framed file, in the order its bytes follow, where `index` names an entry
//! of `blobs` whose `content` is empty. Files are listed in path order, so
//! the server can keep them together in that order.
//!
//! A server says it reads these with `push_body: "framed_v1"` on the repo.

use serde::{Deserialize, Serialize};

use crate::protocol::PushRequest;
use crate::{OakError, Result};

/// The content type of a framed body.
pub const CONTENT_TYPE: &str = "application/x-oak-push";
/// What a server advertises as `push_body`.
pub const PROTOCOL: &str = "framed_v1";
/// The most files one framed body carries.
pub const MAX_FILES: usize = 4096;
/// The most stored bytes one framed body carries.
pub const MAX_STORED_BYTES: usize = 32 * 1024 * 1024;
/// The most its files may come to once decoded.
pub const MAX_CONTENT_BYTES: usize = 64 * 1024 * 1024;

const MAGIC: &[u8; 8] = b"OAKPUSH1";

#[derive(Serialize)]
struct Framed<'a> {
    #[serde(flatten)]
    request: &'a PushRequest,
    framed: &'a [(u32, u32)],
}

/// Just the field [`split`] needs.
#[derive(Deserialize)]
pub struct FramedFiles {
    #[serde(default)]
    pub framed: Vec<(u32, u32)>,
}

/// Lay out `request` with `files` (`(index into blobs, stored bytes)`), whose
/// blobs must have empty `content`.
pub fn encode(request: &PushRequest, files: &[(usize, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut framed = Vec::with_capacity(files.len());
    let mut stored = 0usize;
    for (index, bytes) in files {
        debug_assert!(request.blobs[*index].content.is_empty());
        stored += bytes.len();
        framed.push((
            u32::try_from(*index).map_err(|_| too_large())?,
            u32::try_from(bytes.len()).map_err(|_| too_large())?,
        ));
    }
    let json = serde_json::to_vec(&Framed {
        request,
        framed: &framed,
    })
    .map_err(|e| OakError::InvalidArgument(format!("could not encode the push: {e}")))?;
    let json_len = u32::try_from(json.len()).map_err(|_| too_large())?;
    let mut body = Vec::with_capacity(MAGIC.len() + 4 + json.len() + stored);
    body.extend_from_slice(MAGIC);
    body.extend_from_slice(&json_len.to_le_bytes());
    body.extend_from_slice(&json);
    for (_, bytes) in files {
        body.extend_from_slice(bytes);
    }
    Ok(body)
}

fn too_large() -> OakError {
    OakError::InvalidArgument("the push is too large for one request".to_string())
}

/// One framed file: its place in `blobs`, and its stored bytes as a range of
/// the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramedFile {
    pub index: usize,
    pub range: std::ops::Range<usize>,
}

/// The JSON of a framed body, and what follows it.
pub fn split(body: &[u8]) -> std::result::Result<(&[u8], usize), &'static str> {
    let rest = body.strip_prefix(MAGIC).ok_or("not a framed push body")?;
    let (len, rest) = rest
        .split_first_chunk::<4>()
        .ok_or("framed push body is cut short")?;
    let len = u32::from_le_bytes(*len) as usize;
    if rest.len() < len {
        return Err("framed push body is cut short");
    }
    let start = MAGIC.len() + 4;
    Ok((&body[start..start + len], start + len))
}

/// Where each framed file's bytes are, for a body of `body_len` bytes whose
/// files start at `start`, checked: every file is in `blobs` once, and
/// together they are exactly the rest of the body.
pub fn place(
    framed: &[(u32, u32)],
    blobs: usize,
    start: usize,
    body_len: usize,
) -> std::result::Result<Vec<FramedFile>, &'static str> {
    if framed.len() > MAX_FILES {
        return Err("too many files in one framed push body");
    }
    if body_len.saturating_sub(start) > MAX_STORED_BYTES {
        return Err("framed push body carries too many bytes of files");
    }
    let mut seen = std::collections::HashSet::new();
    let mut files = Vec::with_capacity(framed.len());
    let mut at = start;
    for (index, len) in framed {
        let index = *index as usize;
        if index >= blobs || !seen.insert(index) {
            return Err("framed push body names a file twice, or one it doesn't list");
        }
        let end = at
            .checked_add(*len as usize)
            .filter(|end| *end <= body_len)
            .ok_or("framed push body is cut short")?;
        files.push(FramedFile {
            index,
            range: at..end,
        });
        at = end;
    }
    if at != body_len {
        return Err("framed push body has bytes no file claims");
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::BlobData;

    fn request(files: usize) -> PushRequest {
        PushRequest {
            expected_head: None,
            expected_branch_head: None,
            force: false,
            branch: None,
            commits: Vec::new(),
            blobs: (0..files)
                .map(|i| BlobData {
                    hash: format!("{i:064x}"),
                    content: Vec::new(),
                    size: i as u64,
                    chunks: Vec::new(),
                })
                .collect(),
            trees: Vec::new(),
            hash_format: None,
        }
    }

    #[test]
    fn a_framed_body_reads_back() {
        let files = vec![(2, b"two".to_vec()), (0, b"zero".to_vec())];
        let body = encode(&request(3), &files).unwrap();
        let (json, start) = split(&body).unwrap();
        let parsed: PushRequest = serde_json::from_slice(json).unwrap();
        assert_eq!(parsed.blobs.len(), 3);
        let framed: FramedFiles = serde_json::from_slice(json).unwrap();
        let placed = place(&framed.framed, 3, start, body.len()).unwrap();
        let got: Vec<(usize, &[u8])> = placed
            .iter()
            .map(|f| (f.index, &body[f.range.clone()]))
            .collect();
        assert_eq!(got, vec![(2, &b"two"[..]), (0, &b"zero"[..])]);
    }

    /// A connection cut anywhere in the body, or one that runs on, must not
    /// pass for a smaller push.
    #[test]
    fn a_body_cut_anywhere_is_refused() {
        let read = |body: &[u8]| -> std::result::Result<usize, String> {
            let (json, start) = split(body)?;
            let push: PushRequest = serde_json::from_slice(json).map_err(|e| e.to_string())?;
            let framed: FramedFiles = serde_json::from_slice(json).map_err(|e| e.to_string())?;
            let files = place(&framed.framed, push.blobs.len(), start, body.len())?;
            Ok(files.len())
        };
        let files = vec![(1, b"one".to_vec()), (0, Vec::new()), (2, vec![0; 9])];
        let mut body = encode(&request(3), &files).unwrap();
        assert_eq!(read(&body), Ok(3));
        for cut in 0..body.len() {
            assert!(read(&body[..cut]).is_err(), "cut at {cut}");
        }
        body.push(0);
        assert!(read(&body).is_err());
    }

    #[test]
    fn a_body_that_does_not_add_up_is_refused() {
        assert!(split(b"{}").is_err());
        assert!(split(b"OAKPUSH1\x08\0\0\0{}").is_err());
        for (framed, blobs, len) in [
            (vec![(0, 3)], 1, 2),         // cut short
            (vec![(0, 1)], 1, 2),         // bytes left over
            (vec![(1, 2)], 1, 2),         // not listed
            (vec![(0, 1), (0, 1)], 1, 2), // twice
            (vec![(0, u32::MAX)], 1, 2),
        ] {
            assert!(place(&framed, blobs, 0, len).is_err(), "{framed:?}");
        }
    }

    #[test]
    fn size_limits_are_enforced_by_place_not_trusted_from_the_header() {
        let too_many = vec![(0u32, 0u32); MAX_FILES + 1];
        assert!(place(&too_many, 1, 0, 0).is_err());
        // Exactly at the file limit with distinct empty files is fine.
        let at_limit: Vec<(u32, u32)> = (0..MAX_FILES as u32).map(|i| (i, 0)).collect();
        assert_eq!(place(&at_limit, MAX_FILES, 0, 0).unwrap().len(), MAX_FILES);
        // The byte limit counts only the bytes after the JSON header.
        let over = MAX_STORED_BYTES + 1;
        assert!(place(&[(0, over as u32)], 1, 10, 10 + over).is_err());
        assert!(place(
            &[(0, MAX_STORED_BYTES as u32)],
            1,
            10,
            10 + MAX_STORED_BYTES
        )
        .is_ok());
        // No files and no bytes is a valid body; a start past the end is not.
        assert!(place(&[], 0, 0, 0).unwrap().is_empty());
        assert!(place(&[(0, 1)], 1, 5, 4).is_err());
    }
}
