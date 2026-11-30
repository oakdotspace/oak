//! Encrypted contents.
//!
//! One file becomes one blob:
//!
//! 1. `payload` is the file, zstd-compressed when that makes it smaller.
//! 2. `body` is a codec byte, the payload's length and the payload, padded
//!    with zeros to a Padmé size.
//! 3. `file_id = BLAKE3(mac key, header without file id || body)`.
//! 4. The file key is `BLAKE3(enc key, file_id)`, and `body` is encrypted
//!    with ChaCha20-Poly1305 in 64 KB segments (the STREAM construction: a
//!    big-endian segment counter and a last-segment flag as the nonce, the
//!    header as associated data).
//!
//! `file_id` covers the exact bytes that are encrypted, not only the file.
//! Two zstd versions can compress one file differently; hashing the file
//! alone would encrypt two bodies under one key and nonce. This way a
//! different body always has a different key.
//!
//! Opening recomputes `file_id` over the decrypted body, which also commits
//! the blob to its key.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use zeroize::Zeroizing;

use super::{tampered, BlobHeader, FolderId, BLOB_FORMAT_V1, BLOB_HEADER_LEN};
use crate::{OakError, Result};

const SEGMENT: usize = 64 * 1024;
const TAG: usize = 16;
const CODEC_RAW: u8 = 0;
const CODEC_ZSTD: u8 = 1;
/// Codec byte and payload length.
const PREFIX: usize = 1 + 8;
/// Fixed, so every client compresses a file the same way.
const ZSTD_LEVEL: i32 = 3;
/// Maximum decompressed size accepted for a single format-1 sealed blob (256 MiB).
/// Files >= `CHUNKED_MIN` (2 MiB) use format 2; this generous cap accommodates
/// legacy format-1 blobs while blocking multi-GB zstd decompression bombs.
const MAX_SEALED_DECODED_BYTES: usize = 256 * 1024 * 1024;

/// What a [`ContentKey`] is for. Each use has its own keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    File,
    Note,
}

/// The content key of one encrypted path at one key version.
pub struct ContentKey {
    mac: Zeroizing<[u8; 32]>,
    enc: Zeroizing<[u8; 32]>,
    folder: FolderId,
    version: u32,
}

impl ContentKey {
    pub fn derive(folder_key: &[u8; 32], folder: FolderId, version: u32, purpose: Purpose) -> Self {
        let derive = |context: &'static str| {
            let mut hasher = blake3::Hasher::new_derive_key(context);
            hasher.update(folder_key);
            hasher.update(&folder.0);
            hasher.update(&version.to_be_bytes());
            Zeroizing::new(*hasher.finalize().as_bytes())
        };
        let (mac, enc) = match purpose {
            Purpose::File => (
                derive("oak.space crypt v1 content mac key"),
                derive("oak.space crypt v1 content encryption key"),
            ),
            Purpose::Note => (
                derive("oak.space crypt v1 note mac key"),
                derive("oak.space crypt v1 note encryption key"),
            ),
        };
        ContentKey {
            mac,
            enc,
            folder,
            version,
        }
    }

    fn file_id(&self, body: &[u8]) -> [u8; 32] {
        let header = BlobHeader {
            format: BLOB_FORMAT_V1,
            folder: self.folder,
            key_version: self.version,
            file_id: [0; 32],
        }
        .to_bytes();
        let mut hasher = blake3::Hasher::new_keyed(&self.mac);
        hasher.update(&header[..BLOB_HEADER_LEN - 32]);
        hasher.update(body);
        *hasher.finalize().as_bytes()
    }

    fn cipher(&self, file_id: &[u8; 32]) -> ChaCha20Poly1305 {
        let key = Zeroizing::new(*blake3::keyed_hash(&self.enc, file_id).as_bytes());
        ChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
    }

    /// Encrypt `content`. Deterministic.
    pub fn seal(&self, content: &[u8]) -> Result<Vec<u8>> {
        let body = build_body(content)?;
        let file_id = self.file_id(&body);
        let header = BlobHeader {
            format: BLOB_FORMAT_V1,
            folder: self.folder,
            key_version: self.version,
            file_id,
        }
        .to_bytes();
        let cipher = self.cipher(&file_id);
        let segments = body.len().div_ceil(SEGMENT);
        let mut out = Vec::with_capacity(BLOB_HEADER_LEN + body.len() + segments * TAG);
        out.extend_from_slice(&header);
        for (index, chunk) in body.chunks(SEGMENT).enumerate() {
            let start = out.len();
            out.extend_from_slice(chunk);
            let tag = cipher
                .encrypt_in_place_detached(
                    &nonce(index as u64, index + 1 == segments),
                    &header,
                    &mut out[start..],
                )
                .map_err(|_| OakError::EncryptedPath("could not encrypt a file".into()))?;
            out.extend_from_slice(&tag);
        }
        Ok(out)
    }

    /// Decrypt a blob sealed under this key.
    pub fn open(&self, blob: &[u8]) -> Result<Vec<u8>> {
        let what = "an encrypted file";
        let header = BlobHeader::parse(blob).ok_or_else(|| tampered(what))?;
        if header.format != BLOB_FORMAT_V1
            || header.folder != self.folder
            || header.key_version != self.version
        {
            return Err(tampered(what));
        }
        let header_bytes = &blob[..BLOB_HEADER_LEN];
        let cipher = self.cipher(&header.file_id);
        let sealed = &blob[BLOB_HEADER_LEN..];
        let segments = sealed.len().div_ceil(SEGMENT + TAG);
        if segments == 0 {
            return Err(tampered(what));
        }
        let mut body = Zeroizing::new(Vec::with_capacity(sealed.len()));
        for (index, chunk) in sealed.chunks(SEGMENT + TAG).enumerate() {
            let split = chunk.len().checked_sub(TAG).ok_or_else(|| tampered(what))?;
            let (data, tag) = chunk.split_at(split);
            let start = body.len();
            body.extend_from_slice(data);
            cipher
                .decrypt_in_place_detached(
                    &nonce(index as u64, index + 1 == segments),
                    header_bytes,
                    &mut body[start..],
                    chacha20poly1305::Tag::from_slice(tag),
                )
                .map_err(|_| tampered(what))?;
        }
        if self.file_id(&body) != header.file_id {
            return Err(tampered(what));
        }
        read_body(&body, MAX_SEALED_DECODED_BYTES).ok_or_else(|| tampered(what))
    }
}

fn nonce(index: u64, last: bool) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[3..11].copy_from_slice(&index.to_be_bytes());
    bytes[11] = last as u8;
    *Nonce::from_slice(&bytes)
}

pub(super) fn build_body(content: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let compressed = zstd::bulk::compress(content, ZSTD_LEVEL)
        .map_err(|e| OakError::EncryptedPath(format!("could not compress a file: {e}")))?;
    let (codec, payload) = if compressed.len() < content.len() {
        (CODEC_ZSTD, compressed.as_slice())
    } else {
        (CODEC_RAW, content)
    };
    let len = PREFIX + payload.len();
    let mut body = Zeroizing::new(Vec::with_capacity(padme(len as u64) as usize));
    body.push(codec);
    body.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    body.extend_from_slice(payload);
    body.resize(padme(len as u64) as usize, 0);
    Ok(body)
}

pub(super) fn read_body(body: &[u8], max_decoded: usize) -> Option<Vec<u8>> {
    use std::io::Read;

    let codec = *body.first()?;
    let len = u64::from_be_bytes(body.get(1..PREFIX)?.try_into().ok()?);
    let end = PREFIX.checked_add(usize::try_from(len).ok()?)?;
    let payload = body.get(PREFIX..end)?;
    match codec {
        CODEC_RAW => {
            if payload.len() > max_decoded {
                return None;
            }
            Some(payload.to_vec())
        }
        CODEC_ZSTD => {
            let decoder = zstd::stream::read::Decoder::new(payload).ok()?;
            let mut out = Vec::new();
            decoder
                .take((max_decoded as u64).saturating_add(1))
                .read_to_end(&mut out)
                .ok()?;
            if out.len() > max_decoded {
                return None;
            }
            Some(out)
        }
        _ => None,
    }
}

/// The Padmé size bucket for `len`: at most about 12% larger, and only
/// `O(log log)` bits of the length are left to see.
pub fn padme(len: u64) -> u64 {
    if len < 2 {
        return len;
    }
    let e = 63 - len.leading_zeros() as u64;
    let s = 64 - e.leading_zeros() as u64;
    let mask = (1u64 << e.saturating_sub(s)) - 1;
    (len + mask) & !mask
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn key(version: u32) -> ContentKey {
        ContentKey::derive(&[5; 32], FolderId([6; 16]), version, Purpose::File)
    }

    #[test]
    fn round_trip_at_every_interesting_size() {
        let key = key(1);
        let mut noise = Vec::new();
        let mut state = 1u64;
        while noise.len() < 3 * SEGMENT {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            noise.extend_from_slice(&state.to_be_bytes());
        }
        for len in [
            0,
            1,
            15,
            16,
            SEGMENT - PREFIX - 1,
            SEGMENT - PREFIX,
            SEGMENT - PREFIX + 1,
            2 * SEGMENT,
            3 * SEGMENT,
        ] {
            for content in [&noise[..len], &vec![b'a'; len][..]] {
                let blob = key.seal(content).unwrap();
                assert_eq!(key.open(&blob).unwrap(), content);
                assert_eq!(key.seal(content).unwrap(), blob, "deterministic");
            }
        }
    }

    #[test]
    fn every_change_is_refused() {
        let key = key(1);
        let blob = key.seal(&b"password=hunter2".repeat(10_000)).unwrap();
        for at in [0, 8, 9, 25, 30, 60, 61, blob.len() - 1] {
            let mut bad = blob.clone();
            bad[at] ^= 1;
            assert!(key.open(&bad).is_err(), "byte {at}");
        }
        assert!(key.open(&blob[..blob.len() - 1]).is_err());
        assert!(key.open(&blob[..BLOB_HEADER_LEN]).is_err());
        let mut longer = blob.clone();
        longer.push(0);
        assert!(key.open(&longer).is_err());
    }

    #[test]
    fn dropping_whole_segments_is_refused() {
        let key = key(1);
        let mut noise = vec![0u8; 3 * SEGMENT];
        blake3::Hasher::new().finalize_xof().fill(&mut noise);
        let blob = key.seal(&noise).unwrap();
        let cut = BLOB_HEADER_LEN + 2 * (SEGMENT + TAG);
        assert!(key.open(&blob[..cut]).is_err());
    }

    #[test]
    fn keys_do_not_mix() {
        let blob = key(1).seal(b"x").unwrap();
        assert!(key(2).open(&blob).is_err());
        assert_ne!(key(2).seal(b"x").unwrap(), blob);
        let note = ContentKey::derive(&[5; 32], FolderId([6; 16]), 1, Purpose::Note);
        assert!(note.open(&blob).is_err());
        let other = ContentKey::derive(&[5; 32], FolderId([7; 16]), 1, Purpose::File);
        assert!(other.open(&blob).is_err());
    }

    #[test]
    fn padme_buckets() {
        for len in 0..100_000u64 {
            let padded = padme(len);
            assert!(padded >= len);
            assert!(
                padded as f64 <= len as f64 * 1.12 + 1.0,
                "{len} -> {padded}"
            );
            assert_eq!(padme(padded), padded);
        }
        assert_eq!(padme(9), 10);
        assert_eq!(padme(1000), 1024);
        // Files close in size share a bucket.
        let key = key(1);
        let len = |n: usize| {
            key.seal(
                &vec![0u8; 0]
                    .into_iter()
                    .chain((0..n).map(|i| (i * 31 % 251) as u8))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
            .len()
        };
        assert_eq!(len(100), len(101));
    }

    /// A deterministic stand-in for random numbers, so a failure reproduces.
    pub(crate) struct Rng(pub u64);

    impl Rng {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        pub fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// One random change to a blob: flip bits, cut, grow, splice in another
    /// blob's bytes, or swap two spans.
    pub(crate) fn mutate(rng: &mut Rng, blob: &[u8], other: &[u8]) -> Vec<u8> {
        let mut out = blob.to_vec();
        match rng.below(5) {
            0 => {
                for _ in 0..=rng.below(3) {
                    let at = rng.below(out.len());
                    out[at] ^= 1 << rng.below(8);
                }
            }
            1 => out.truncate(rng.below(out.len())),
            2 => out.extend((0..=rng.below(64)).map(|_| rng.next() as u8)),
            3 => {
                let at = rng.below(out.len().min(other.len()));
                let len = rng.below(other.len() - at).max(1);
                let end = (at + len).min(out.len());
                out.splice(at..end, other[at..at + len].iter().copied());
            }
            _ => {
                let a = rng.below(out.len());
                let b = rng.below(out.len());
                out.swap(a, b);
            }
        }
        out
    }

    /// Thousands of random changes to sealed files of several sizes: every one
    /// that changes a byte is refused, none panics, and none opens to other
    /// content. Splicing from a blob of another key or another file must
    /// fail the same way.
    #[test]
    fn random_changes_never_open() {
        let key = key(1);
        let other_key = ContentKey::derive(&[8; 32], FolderId([6; 16]), 1, Purpose::File);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for len in [
            0usize,
            1,
            100,
            SEGMENT - PREFIX,
            SEGMENT + 7,
            2 * SEGMENT + 3,
        ] {
            let mut content = vec![0u8; len];
            blake3::Hasher::new()
                .update(&(len as u64).to_le_bytes())
                .finalize_xof()
                .fill(&mut content);
            let blob = key.seal(&content).unwrap();
            let others = [
                other_key.seal(&content).unwrap(),
                key.seal(&[content.as_slice(), b"x"].concat()).unwrap(),
            ];
            for round in 0..400 {
                let bad = mutate(&mut rng, &blob, &others[round % 2]);
                if bad == blob {
                    continue;
                }
                match key.open(&bad) {
                    Err(_) => {}
                    Ok(opened) => panic!(
                        "a changed blob opened (len {len}, round {round}): {} bytes",
                        opened.len()
                    ),
                }
            }
        }
    }

    /// The format is frozen: these bytes must never change. Regenerating them
    /// would change the hash of every encrypted file.
    #[test]
    fn known_answer() {
        let blob = key(1).seal(b"OAK=1\n").unwrap();
        let hash = blake3::hash(&blob).to_hex().to_string();
        assert_eq!(
            hash,
            "86e9f419c32cbfdbe204dc8a7a0279a3713fb56d251a85597d8fce636b87cd98"
        );
    }

    #[test]
    fn read_body_rejects_oversized_payloads() {
        let zeros = vec![0u8; 64 * 1024];
        let body = build_body(&zeros).unwrap();
        assert_eq!(body[0], CODEC_ZSTD);
        assert_eq!(read_body(&body, zeros.len()).unwrap(), zeros);
        assert!(read_body(&body, zeros.len() - 1).is_none());

        // Incompressible raw payload is also bounded.
        let mut noise = vec![0u8; 1024];
        blake3::Hasher::new().finalize_xof().fill(&mut noise);
        let raw_body = build_body(&noise).unwrap();
        assert_eq!(raw_body[0], CODEC_RAW);
        assert_eq!(read_body(&raw_body, noise.len()).unwrap(), noise);
        assert!(read_body(&raw_body, noise.len() - 1).is_none());
    }
}
