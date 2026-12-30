//! Encrypted contents of large files: format 2.
//!
//! Format 1 ([`super::seal`]) encrypts a file as one stream under a key of
//! the whole file, so an edit changes every byte of the blob. Here the
//! plaintext is split where its content says to, and each chunk is encrypted
//! under a key of that chunk alone, wherever it is in the file:
//!
//! ```text
//! blob   = header || record*
//! record = length of body (4) || chunk_id (32) || ciphertext || tag (16)
//! body   = codec byte || payload length (8) || payload || zeros, to a Padmé size
//! chunk_id = BLAKE3(chunk mac key, body)
//! key      = BLAKE3(chunk enc key, chunk_id)      one body only, so nonce 0
//! file_id  = BLAKE3(list mac key, header without file id || content length || chunk_id*)
//! ```
//!
//! An unedited chunk's record is the same bytes as before, so the transport,
//! which splits blobs where their bytes say to, sends only what is around the
//! edit. Nothing about storing or sending blobs changes.
//!
//! - **Order and length** are in `file_id`: records can't be dropped, moved,
//!   repeated or taken from another file.
//! - **Boundaries** are keyed: the table the rolling hash uses comes from the
//!   folder key. Without it, chunk lengths would be a fingerprint of known
//!   content.
//! - **What it costs** over format 1: which chunks a file has in common with
//!   its other versions, and with other files of the path, can be seen, and
//!   roughly how large each is.
//!
//! The constants below are part of the format.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use zeroize::Zeroizing;

use super::seal::{build_body, read_body};
use super::{tampered, BlobHeader, FolderId, BLOB_FORMAT_V2, BLOB_HEADER_LEN};
use crate::{OakError, Result};

/// Files at least this large use this format.
pub const CHUNKED_MIN: usize = 2 * 1024 * 1024;

const MIN_CHUNK: usize = 64 * 1024;
const MAX_CHUNK: usize = 1024 * 1024;
/// Maximum cumulative decoded bytes accepted by `ChunkKeys::open` (1 GiB), and
/// so the largest content `ChunkKeys::seal` takes, so a
/// crafted blob repeating many valid compressed chunks cannot OOM the client
/// before `file_id` verification runs.
const MAX_CHUNKED_DECODED_BYTES: usize = 1024 * 1024 * 1024;
/// Bits of the rolling hash that are zero at a boundary: chunks average
/// [`MIN_CHUNK`] + 256 KB.
const BOUNDARY_BITS: u32 = 18;
const TAG: usize = 16;
const RECORD_HEADER: usize = 4 + 32;
const CHUNK_DOMAIN: &[u8] = b"oak crypt v2 chunk";

/// The chunk keys of one encrypted path at one key version.
pub struct ChunkKeys {
    mac: Zeroizing<[u8; 32]>,
    enc: Zeroizing<[u8; 32]>,
    list: Zeroizing<[u8; 32]>,
    gear: Zeroizing<Vec<u64>>,
    folder: FolderId,
    version: u32,
}

impl ChunkKeys {
    pub fn derive(folder_key: &[u8; 32], folder: FolderId, version: u32) -> Self {
        let derive = |context: &'static str| {
            let mut hasher = blake3::Hasher::new_derive_key(context);
            hasher.update(folder_key);
            hasher.update(&folder.0);
            hasher.update(&version.to_be_bytes());
            hasher
        };
        let key = |context| Zeroizing::new(*derive(context).finalize().as_bytes());
        let mut table = Zeroizing::new([0u8; 256 * 8]);
        derive("oak.space crypt v2 boundary table")
            .finalize_xof()
            .fill(table.as_mut());
        ChunkKeys {
            mac: key("oak.space crypt v2 chunk mac key"),
            enc: key("oak.space crypt v2 chunk encryption key"),
            list: key("oak.space crypt v2 chunk list key"),
            gear: Zeroizing::new(
                table
                    .chunks_exact(8)
                    .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
                    .collect(),
            ),
            folder,
            version,
        }
    }

    /// Where the next chunk of `data` ends.
    fn boundary(&self, data: &[u8]) -> usize {
        if data.len() <= MIN_CHUNK {
            return data.len();
        }
        let mut hash = 0u64;
        // The last 64 bytes before the minimum fill the hash, so a boundary
        // depends on nothing further back.
        for byte in &data[MIN_CHUNK - 64..MIN_CHUNK] {
            hash = (hash << 1).wrapping_add(self.gear[*byte as usize]);
        }
        let end = data.len().min(MAX_CHUNK);
        for (at, byte) in data.iter().enumerate().take(end).skip(MIN_CHUNK) {
            hash = (hash << 1).wrapping_add(self.gear[*byte as usize]);
            // The top bits mix in the most bytes.
            if hash >> (64 - BOUNDARY_BITS) == 0 {
                return at + 1;
            }
        }
        end
    }

    fn chunk_id(&self, body: &[u8]) -> [u8; 32] {
        *blake3::keyed_hash(&self.mac, body).as_bytes()
    }

    fn cipher(&self, chunk_id: &[u8; 32]) -> ChaCha20Poly1305 {
        let key = Zeroizing::new(*blake3::keyed_hash(&self.enc, chunk_id).as_bytes());
        ChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
    }

    /// What a record is bound to: the path and key version, not its place.
    fn associated(&self) -> Vec<u8> {
        let mut out = CHUNK_DOMAIN.to_vec();
        out.extend_from_slice(&self.folder.0);
        out.extend_from_slice(&self.version.to_be_bytes());
        out
    }

    fn header(&self, file_id: [u8; 32]) -> [u8; BLOB_HEADER_LEN] {
        BlobHeader {
            format: BLOB_FORMAT_V2,
            folder: self.folder,
            key_version: self.version,
            file_id,
        }
        .to_bytes()
    }

    fn file_id(&self, content_len: usize, chunk_ids: &[[u8; 32]]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(&self.list);
        hasher.update(&self.header([0; 32])[..BLOB_HEADER_LEN - 32]);
        hasher.update(&(content_len as u64).to_be_bytes());
        for id in chunk_ids {
            hasher.update(id);
        }
        *hasher.finalize().as_bytes()
    }

    /// Encrypt `content`. Deterministic.
    pub fn seal(&self, content: &[u8]) -> Result<Vec<u8>> {
        check_size(content.len())?;
        let associated = self.associated();
        let mut out = vec![0u8; BLOB_HEADER_LEN];
        let mut ids = Vec::new();
        let mut rest = content;
        while !rest.is_empty() {
            let (chunk, after) = rest.split_at(self.boundary(rest));
            rest = after;
            let body = build_body(chunk)?;
            let id = self.chunk_id(&body);
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            out.extend_from_slice(&id);
            let start = out.len();
            out.extend_from_slice(&body);
            let tag = self
                .cipher(&id)
                .encrypt_in_place_detached(&Nonce::default(), &associated, &mut out[start..])
                .map_err(|_| OakError::EncryptedPath("could not encrypt a file".into()))?;
            out.extend_from_slice(&tag);
            ids.push(id);
        }
        let header = self.header(self.file_id(content.len(), &ids));
        out[..BLOB_HEADER_LEN].copy_from_slice(&header);
        Ok(out)
    }

    /// Decrypt a blob sealed under these keys.
    pub fn open(&self, blob: &[u8]) -> Result<Vec<u8>> {
        let refuse = || tampered("an encrypted file");
        let header = BlobHeader::parse(blob).ok_or_else(refuse)?;
        if header.format != BLOB_FORMAT_V2
            || header.folder != self.folder
            || header.key_version != self.version
        {
            return Err(refuse());
        }
        let associated = self.associated();
        let mut rest = &blob[BLOB_HEADER_LEN..];
        let mut content = Vec::new();
        let mut ids = Vec::new();
        while !rest.is_empty() {
            let (record, after) = rest.split_at_checked(RECORD_HEADER).ok_or_else(refuse)?;
            let len = u32::from_be_bytes(record[..4].try_into().expect("4 bytes")) as usize;
            let id: [u8; 32] = record[4..].try_into().expect("32 bytes");
            let (sealed, after) = after.split_at_checked(len).ok_or_else(refuse)?;
            let (tag, after) = after.split_at_checked(TAG).ok_or_else(refuse)?;
            rest = after;
            let mut body = Zeroizing::new(sealed.to_vec());
            self.cipher(&id)
                .decrypt_in_place_detached(
                    &Nonce::default(),
                    &associated,
                    &mut body,
                    Tag::from_slice(tag),
                )
                .map_err(|_| refuse())?;
            if self.chunk_id(&body) != id {
                return Err(refuse());
            }
            let remaining = MAX_CHUNKED_DECODED_BYTES.saturating_sub(content.len());
            let decoded = read_body(&body, MAX_CHUNK.min(remaining)).ok_or_else(refuse)?;
            content.extend_from_slice(&decoded);
            ids.push(id);
        }
        if self.file_id(content.len(), &ids) != header.file_id {
            return Err(refuse());
        }
        Ok(content)
    }
}

/// Refuse content that [`ChunkKeys::open`] would refuse to give back.
fn check_size(len: usize) -> Result<()> {
    if len > MAX_CHUNKED_DECODED_BYTES {
        return Err(OakError::EncryptedPath(format!(
            "a file in an encrypted path can be at most {} MB, and one here is {} MB",
            MAX_CHUNKED_DECODED_BYTES >> 20,
            len.div_ceil(1 << 20)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn keys(version: u32) -> ChunkKeys {
        ChunkKeys::derive(&[5; 32], FolderId([6; 16]), version)
    }

    fn noise(seed: u8, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut hasher = blake3::Hasher::new();
        hasher.update(&[seed]);
        hasher.finalize_xof().fill(&mut out);
        out
    }

    #[test]
    fn round_trip() {
        let keys = keys(1);
        for content in [
            noise(1, 5 * 1024 * 1024),
            vec![0u8; 3 * 1024 * 1024],
            b"a line of text\n".repeat(400_000),
            noise(2, MIN_CHUNK),
            noise(2, MIN_CHUNK + 1),
            Vec::new(),
        ] {
            let blob = keys.seal(&content).unwrap();
            assert_eq!(keys.open(&blob).unwrap(), content);
            assert_eq!(keys.seal(&content).unwrap(), blob, "deterministic");
        }
    }

    /// A larger one used to be stored and could then never be read.
    #[test]
    fn content_too_large_to_open_is_not_sealed() {
        assert!(check_size(MAX_CHUNKED_DECODED_BYTES).is_ok());
        let error = check_size(MAX_CHUNKED_DECODED_BYTES + 1).unwrap_err();
        assert!(error.to_string().contains("at most 1024 MB"), "{error}");
    }

    /// The records of a blob, header left out.
    fn records(blob: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut at = BLOB_HEADER_LEN;
        while at < blob.len() {
            let len = u32::from_be_bytes(blob[at..at + 4].try_into().unwrap()) as usize;
            let end = at + RECORD_HEADER + len + TAG;
            out.push(&blob[at..end]);
            at = end;
        }
        out
    }

    #[test]
    fn an_edit_changes_little() {
        let keys = keys(1);
        let content = noise(1, 24 * 1024 * 1024);
        let mut edited = content.clone();
        edited.splice(9_000_000..9_000_010, *b"an insertion, longer");
        let (before, after) = (keys.seal(&content).unwrap(), keys.seal(&edited).unwrap());
        let held: HashSet<&[u8]> = records(&before).into_iter().collect();
        let after = records(&after);
        assert!(held.len() > 30, "{}", held.len());
        let new = after
            .iter()
            .filter(|record| !held.contains(*record))
            .count();
        assert!(
            (1..=3).contains(&new),
            "{new} of {} records changed",
            after.len()
        );
    }

    #[test]
    fn boundaries_are_keyed_and_bounded() {
        let content = noise(3, 8 * 1024 * 1024);
        let lengths = |keys: &ChunkKeys| {
            let mut rest = &content[..];
            let mut out = Vec::new();
            while !rest.is_empty() {
                let end = keys.boundary(rest);
                out.push(end);
                rest = &rest[end..];
            }
            out
        };
        let a = lengths(&keys(1));
        assert_ne!(a, lengths(&keys(2)));
        assert!(a[..a.len() - 1]
            .iter()
            .all(|len| (MIN_CHUNK..=MAX_CHUNK).contains(len)));
        assert!((10..60).contains(&a.len()), "{}", a.len());
    }

    #[test]
    fn records_cannot_be_changed_dropped_moved_or_repeated() {
        let keys = keys(1);
        let content = noise(1, 3 * 1024 * 1024);
        let blob = keys.seal(&content).unwrap();
        let records = records(&blob);
        assert!(records.len() >= 3);
        let with = |records: &[&[u8]]| {
            let mut out = blob[..BLOB_HEADER_LEN].to_vec();
            out.extend(records.concat());
            out
        };
        assert_eq!(with(&records), blob);
        assert!(keys.open(&with(&records[1..])).is_err());
        assert!(keys.open(&with(&records[..records.len() - 1])).is_err());
        let mut moved = records.clone();
        moved.swap(0, 1);
        assert!(keys.open(&with(&moved)).is_err());
        let mut repeated = records.clone();
        repeated.push(records[0]);
        assert!(keys.open(&with(&repeated)).is_err());
        // From another file of the same path.
        let other = keys.seal(&noise(9, 3 * 1024 * 1024)).unwrap();
        let mut swapped = other[..BLOB_HEADER_LEN].to_vec();
        swapped.extend(records.concat());
        assert!(keys.open(&swapped).is_err());
        for at in [0, 8, 9, 25, 29, 60, 61, 64, 65, 100, blob.len() - 1] {
            let mut bad = blob.clone();
            bad[at] ^= 1;
            assert!(keys.open(&bad).is_err(), "byte {at}");
        }
        assert!(keys.open(&blob[..blob.len() - 1]).is_err());
        assert!(keys_other_path().open(&blob).is_err());
    }

    fn keys_other_path() -> ChunkKeys {
        ChunkKeys::derive(&[5; 32], FolderId([7; 16]), 1)
    }

    /// Random changes to a chunked blob, including records spliced in from
    /// another file of the same path, never open.
    #[test]
    fn random_changes_never_open() {
        use crate::crypt::seal::tests::{mutate, Rng};
        let keys = keys(1);
        let content = noise(4, 3 * 1024 * 1024 + 17);
        let blob = keys.seal(&content).unwrap();
        let other = keys.seal(&noise(5, 3 * 1024 * 1024 + 17)).unwrap();
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for round in 0..300 {
            let bad = mutate(&mut rng, &blob, &other);
            if bad == blob {
                continue;
            }
            assert!(keys.open(&bad).is_err(), "round {round} opened");
        }
    }

    /// The format is frozen: these bytes must never change.
    #[test]
    fn known_answer() {
        let blob = keys(1).seal(&noise(1, 3 * 1024 * 1024)).unwrap();
        assert_eq!(
            blake3::hash(&blob).to_hex().to_string(),
            "ff296aa59aee5881d7a1e992c7e1f8accb373352cbb9d2f0c0e0df5794c831d0"
        );
    }
}
