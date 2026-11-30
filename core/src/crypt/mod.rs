//! Encrypted paths: files and folders whose contents and names are encrypted
//! on the client before they are hashed, so a server stores and moves only
//! ciphertext.
//!
//! An encrypted path is a path rule with the `encrypted` setting. The path the
//! rule names stays readable; everything below it is encrypted:
//!
//! - **Contents** ([`seal`]): a file becomes one blob, a [`BlobHeader`]
//!   followed by the compressed, padded plaintext in authenticated 64 KB
//!   segments. The same plaintext under the same key always gives the same
//!   blob, so hash comparisons (status, merges, reverts) keep working.
//! - **Names** ([`names`]): each path segment below the encrypted path is
//!   padded and encrypted deterministically, tied to its parent.
//! - **Descriptions** ([`notes`]): a branch description can carry an
//!   encrypted note per encrypted path, as one opaque line of its text.
//! - **Keys** ([`keylist`]): the folder key is wrapped to each reader's
//!   device ([`device`]) in a signed, hash-chained list kept beside the rule.
//!
//! The parts that need no key (recognising encrypted blobs, names and notes,
//! verifying a key list) are always compiled. Encrypting and decrypting is
//! behind the `crypt` feature.

use std::borrow::Cow;

use crate::{OakError, Result};

pub mod keylist;
pub mod notes;

#[cfg(feature = "crypt")]
pub mod chunked;
#[cfg(feature = "crypt")]
pub mod device;
#[cfg(feature = "crypt")]
pub mod identity;
#[cfg(feature = "crypt")]
pub mod keyring;
#[cfg(feature = "crypt")]
pub mod names;
#[cfg(feature = "crypt")]
pub mod seal;

/// First bytes of every encrypted blob. It starts with a NUL so anything that
/// sniffs content sees a binary file.
pub const BLOB_MAGIC: [u8; 8] = *b"\0OAKENC\n";
/// One ciphertext stream for the whole file.
pub const BLOB_FORMAT_V1: u8 = 1;
/// A large file, one ciphertext per chunk of its plaintext.
pub const BLOB_FORMAT_V2: u8 = 2;
/// [`BLOB_MAGIC`], format, folder id, key version, file id.
pub const BLOB_HEADER_LEN: usize = 8 + 1 + 16 + 4 + 32;

/// Query parameter and header a client sends to say it understands encrypted
/// paths. A push that changes one without it is refused.
pub const CLIENT_SUPPORT_HEADER: &str = "oak-encrypted-paths";
pub const CLIENT_SUPPORT_VALUE: &str = "1";

/// The id of an encrypted path's folder key, random at creation. It is in
/// every blob's header and bound into every derived key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FolderId(pub [u8; 16]);

impl FolderId {
    pub fn to_hex(&self) -> String {
        data_encoding::HEXLOWER.encode(&self.0)
    }

    pub fn from_hex(text: &str) -> Result<Self> {
        data_encoding::HEXLOWER
            .decode(text.as_bytes())
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .map(FolderId)
            .ok_or_else(|| OakError::InvalidArgument(format!("{text:?} is not a folder id")))
    }
}

impl std::fmt::Debug for FolderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FolderId({})", self.to_hex())
    }
}

/// The readable start of an encrypted blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobHeader {
    pub format: u8,
    pub folder: FolderId,
    pub key_version: u32,
    /// A keyed hash of the padded plaintext: the per-file value the file's
    /// encryption key is derived from.
    pub file_id: [u8; 32],
}

impl BlobHeader {
    /// Read the header at the start of `bytes`, or `None` when they aren't an
    /// encrypted blob this code understands. Needs only
    /// [`BLOB_HEADER_LEN`] bytes.
    pub fn parse(bytes: &[u8]) -> Option<BlobHeader> {
        let bytes = bytes.get(..BLOB_HEADER_LEN)?;
        let (magic, rest) = bytes.split_at(8);
        if magic != BLOB_MAGIC {
            return None;
        }
        let format = rest[0];
        if !matches!(format, BLOB_FORMAT_V1 | BLOB_FORMAT_V2) {
            return None;
        }
        let header = BlobHeader {
            format,
            folder: FolderId(rest[1..17].try_into().ok()?),
            key_version: u32::from_be_bytes(rest[17..21].try_into().ok()?),
            file_id: rest[21..53].try_into().ok()?,
        };
        (header.key_version > 0).then_some(header)
    }

    pub fn to_bytes(&self) -> [u8; BLOB_HEADER_LEN] {
        let mut out = [0u8; BLOB_HEADER_LEN];
        out[..8].copy_from_slice(&BLOB_MAGIC);
        out[8] = self.format;
        out[9..25].copy_from_slice(&self.folder.0);
        out[25..29].copy_from_slice(&self.key_version.to_be_bytes());
        out[29..61].copy_from_slice(&self.file_id);
        out
    }
}

/// Whether `bytes` start an encrypted blob of any format, including one this
/// code doesn't know.
pub fn is_encrypted_blob(bytes: &[u8]) -> bool {
    bytes.starts_with(&BLOB_MAGIC)
}

/// Whether `name` is in the form every name below an encrypted path has:
/// lowercase base32, without padding, of a 16-byte tag and at least one
/// 16-byte block.
pub fn is_encrypted_name(name: &str) -> bool {
    decode_name_form(name).is_some()
}

/// The bytes of a name in encrypted form.
pub(crate) fn decode_name_form(name: &str) -> Option<Vec<u8>> {
    if name
        .bytes()
        .any(|b| !(b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b)))
    {
        return None;
    }
    let bytes = data_encoding::BASE32_NOPAD
        .decode(name.to_ascii_uppercase().as_bytes())
        .ok()?;
    (bytes.len() >= 32 && bytes.len() % 16 == 0).then_some(bytes)
}

#[cfg(feature = "crypt")]
pub(crate) fn encode_name_form(bytes: &[u8]) -> String {
    data_encoding::BASE32_NOPAD
        .encode(bytes)
        .to_ascii_lowercase()
}

/// Does `prefix` cover `path` (equal, or above it on a `/` boundary)? The
/// empty prefix is the repository root.
pub fn covers(prefix: &str, path: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || (path.len() > prefix.len()
            && path.as_bytes()[prefix.len()] == b'/'
            && path.starts_with(prefix))
}

/// What translates between the working tree (plaintext files and names) and
/// the repository (ciphertext blobs and encrypted names). Paths the codec
/// doesn't cover pass through untouched.
///
/// Path translation is idempotent in both directions: a path that is already
/// encrypted encodes to itself, and one that can't be decrypted (it isn't
/// encrypted, or the key isn't held) decodes to itself.
pub trait WorktreeCodec: Send + Sync {
    /// The encrypted paths, as their rules name them.
    fn paths(&self) -> Vec<PathState>;

    /// The encrypted path that covers `path`, if any.
    fn covering(&self, path: &str) -> Option<PathState>;

    /// The repository form of a working-tree path. Errors when the path is
    /// below an encrypted path whose key isn't held.
    fn encode_path<'a>(&self, path: &'a str) -> Result<Cow<'a, str>>;

    /// The working-tree form of a repository path.
    fn decode_path<'a>(&self, path: &'a str) -> Cow<'a, str>;

    /// The blob for a file at the working-tree path `path`, encrypted under
    /// `key_version` (the current one when `None`). `None` when the path isn't
    /// encrypted.
    fn seal(&self, path: &str, content: &[u8], key_version: Option<u32>)
        -> Result<Option<Vec<u8>>>;

    /// The key versions held for `path`, newest first.
    fn key_versions(&self, path: &str) -> Vec<u32>;

    /// Decrypt a blob of any encrypted path whose key is held. `None` when
    /// the bytes aren't an encrypted blob of one of them.
    fn open(&self, blob: &[u8]) -> Result<Option<Vec<u8>>>;

    /// For callers that know the concrete type.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// One encrypted path as this checkout sees it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PathState {
    pub path: String,
    pub folder_id: String,
    /// Whether this machine holds the key.
    pub unlocked: bool,
    /// The current key version.
    pub key_version: u32,
    /// How many people or devices hold the key.
    pub key_holders: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_group: Option<String>,
}

/// The state a checkout stores ([`crate::MetadataKey::EncryptedPaths`]): what
/// the server says about the encrypted paths this reader can see.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EncryptedPaths {
    pub paths: Vec<EncryptedPath>,
}

/// One encrypted path and its key list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EncryptedPath {
    pub path: String,
    pub folder_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_group: Option<String>,
    pub key_list: Vec<keylist::SignedEntry>,
}

impl EncryptedPaths {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    /// A short value that changes when the set, or any key list in it, does.
    /// `None` when there are no paths.
    pub fn version(&self) -> Option<String> {
        if self.paths.is_empty() {
            return None;
        }
        let mut lines: Vec<String> = self
            .paths
            .iter()
            .map(|p| {
                let head = p.key_list.last().map(|e| e.hash()).unwrap_or_default();
                let group = p.owner_group.as_deref().unwrap_or_default();
                format!("{}\t{}\t{group}\t{head}", p.path, p.folder_id)
            })
            .collect();
        lines.sort();
        Some(
            blake3::hash(lines.join("\n").as_bytes())
                .to_hex()
                .to_string(),
        )
    }
}

/// Whether [`crate::Repository::worktree_blob`] re-encrypts files that did not
/// change. Off except while a whole path is moved to its newest key.
static REWRITE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Encrypt every file under its path's newest key version, changed or not.
pub fn set_rewrite(on: bool) {
    REWRITE.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "local-repo")]
pub(crate) fn rewriting() -> bool {
    REWRITE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Builds the codec for a checkout's stored state. Installed once by the
/// program (the CLI); a program that never installs one sees ciphertext.
pub type CodecProvider = fn(&EncryptedPaths) -> Result<Option<std::sync::Arc<dyn WorktreeCodec>>>;

static PROVIDER: std::sync::OnceLock<CodecProvider> = std::sync::OnceLock::new();

/// Install the [`CodecProvider`]. Later calls are ignored.
pub fn set_codec_provider(provider: CodecProvider) {
    let _ = PROVIDER.set(provider);
}

#[cfg(feature = "local-repo")]
pub(crate) fn codec_for(
    state: &EncryptedPaths,
) -> Result<Option<std::sync::Arc<dyn WorktreeCodec>>> {
    match PROVIDER.get() {
        Some(provider) if !state.paths.is_empty() => provider(state),
        _ => Ok(None),
    }
}

/// Refuse an encrypted blob of another encrypted path found at `path`, which
/// `state` covers. Only a blob of the path's own key may be decrypted into its
/// working tree: one of another path would land readable to this path's
/// readers, and be sealed under this path's key on the next commit. An honest
/// server refuses such a push; this holds the line when the server doesn't.
pub fn require_own_folder(state: &PathState, path: &str, blob: &[u8]) -> Result<()> {
    match BlobHeader::parse(blob) {
        Some(header) if header.folder.to_hex() != state.folder_id => {
            Err(tampered(format!("the file at {path}")))
        }
        _ => Ok(()),
    }
}

/// A blob or message that should have decrypted and didn't.
pub fn tampered(what: impl std::fmt::Display) -> OakError {
    OakError::EncryptedPath(format!(
        "{what} could not be decrypted: it was changed, or it belongs to another encrypted path"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_form() {
        let good = data_encoding::BASE32_NOPAD
            .encode(&[7u8; 32])
            .to_ascii_lowercase();
        assert!(is_encrypted_name(&good));
        assert!(!is_encrypted_name(&good.to_ascii_uppercase()));
        assert!(!is_encrypted_name("README.md"));
        assert!(!is_encrypted_name("abcdefgh"));
        // 17 bytes: not a tag plus whole blocks.
        let odd = data_encoding::BASE32_NOPAD
            .encode(&[7u8; 33])
            .to_ascii_lowercase();
        assert!(!is_encrypted_name(&odd));
    }

    #[test]
    fn a_blob_of_another_path_is_refused_at_this_one() {
        let state = |folder: [u8; 16]| PathState {
            path: "secrets".into(),
            folder_id: FolderId(folder).to_hex(),
            unlocked: true,
            key_version: 1,
            key_holders: 1,
            owner_group: None,
        };
        let blob = |folder: [u8; 16]| {
            let mut bytes = BlobHeader {
                format: BLOB_FORMAT_V1,
                folder: FolderId(folder),
                key_version: 1,
                file_id: [1; 32],
            }
            .to_bytes()
            .to_vec();
            bytes.extend_from_slice(&[0; 32]);
            bytes
        };
        assert!(require_own_folder(&state([1; 16]), "secrets/a", &blob([1; 16])).is_ok());
        let refused = require_own_folder(&state([1; 16]), "secrets/a", &blob([2; 16]));
        assert!(
            matches!(refused, Err(OakError::EncryptedPath(_))),
            "{refused:?}"
        );
        // Not an encrypted blob at all: left to the caller, as before.
        assert!(require_own_folder(&state([1; 16]), "secrets/a", b"plain").is_ok());
    }

    #[test]
    fn header_round_trip() {
        let header = BlobHeader {
            format: BLOB_FORMAT_V1,
            folder: FolderId([3; 16]),
            key_version: 2,
            file_id: [9; 32],
        };
        let bytes = header.to_bytes();
        assert_eq!(BlobHeader::parse(&bytes), Some(header));
        assert_eq!(BlobHeader::parse(&bytes[..60]), None);
        assert_eq!(BlobHeader::parse(b"hello"), None);
        let mut other = bytes;
        other[8] = 9;
        assert_eq!(BlobHeader::parse(&other), None);
    }
}
