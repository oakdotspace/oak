//! Encrypted names: AES-SIV over each path segment.
//!
//! A segment's UTF-8 bytes are zero-padded to a multiple of 16 (a name can't
//! hold a NUL) and encrypted with AES-256-SIV. The associated data is a
//! domain string, the folder id and the parent's plaintext path below the
//! encrypted path, so the same name in two folders gives two ciphertexts and
//! a name can't be moved to another folder. Names always use the folder's
//! first key version.

use aes_siv::siv::Aes256Siv;
use aes_siv::KeyInit;
use zeroize::Zeroizing;

use super::{decode_name_form, encode_name_form, FolderId};
use crate::{OakError, Result};

const DOMAIN: &[u8] = b"oak crypt v1 name";
const BLOCK: usize = 16;

/// The name key of one encrypted path.
pub struct NameKey {
    key: Zeroizing<[u8; 64]>,
    folder: FolderId,
}

impl NameKey {
    /// `folder_key` is the folder key's first version.
    pub fn derive(folder_key: &[u8; 32], folder: FolderId) -> Self {
        let mut key = Zeroizing::new([0u8; 64]);
        let mut hasher = blake3::Hasher::new_derive_key("oak.space crypt v1 name key");
        hasher.update(folder_key);
        hasher.update(&folder.0);
        hasher.finalize_xof().fill(key.as_mut());
        NameKey { key, folder }
    }

    fn cipher(&self) -> Aes256Siv {
        Aes256Siv::new(aes_siv::Key::<aes_siv::Aes256SivAead>::from_slice(
            self.key.as_ref(),
        ))
    }

    /// Encrypt one segment below the plaintext parent `parent` (`""` directly
    /// under the encrypted path).
    pub fn encrypt(&self, parent: &str, name: &str) -> Result<String> {
        let mut padded = name.as_bytes().to_vec();
        padded.resize(name.len().div_ceil(BLOCK).max(1) * BLOCK, 0);
        let sealed = self
            .cipher()
            .encrypt([DOMAIN, &self.folder.0[..], parent.as_bytes()], &padded)
            .map_err(|_| OakError::EncryptedPath("could not encrypt a file name".into()))?;
        Ok(encode_name_form(&sealed))
    }

    /// Decrypt one segment, or `None` when it isn't a name of this folder
    /// below `parent`.
    pub fn decrypt(&self, parent: &str, name: &str) -> Option<String> {
        let sealed = decode_name_form(name)?;
        let padded = self
            .cipher()
            .decrypt([DOMAIN, &self.folder.0[..], parent.as_bytes()], &sealed)
            .ok()?;
        let end = padded.iter().rposition(|b| *b != 0)? + 1;
        // Exactly the padding `encrypt` adds, so a name has one encoding.
        if padded.len() != end.div_ceil(BLOCK) * BLOCK {
            return None;
        }
        let plain = String::from_utf8(padded[..end].to_vec()).ok()?;
        crate::validate_entry_name(&plain).ok()?;
        Some(plain)
    }

    /// Encrypt a path below the encrypted path, segment by segment. A segment
    /// that is already encrypted for its place stays as it is.
    pub fn encrypt_path(&self, relative: &str) -> Result<String> {
        let mut parent = String::new();
        let mut out = String::new();
        for segment in relative.split('/').filter(|s| !s.is_empty()) {
            if !out.is_empty() {
                out.push('/');
            }
            let plain = match self.decrypt(&parent, segment) {
                Some(plain) => {
                    out.push_str(segment);
                    plain
                }
                None => {
                    out.push_str(&self.encrypt(&parent, segment)?);
                    segment.to_string()
                }
            };
            push_segment(&mut parent, &plain);
        }
        Ok(out)
    }

    /// Decrypt a path below the encrypted path. Segments from the first that
    /// doesn't decrypt on are left as they are.
    pub fn decrypt_path(&self, relative: &str) -> String {
        let mut parent = String::new();
        let mut readable = true;
        for segment in relative.split('/').filter(|s| !s.is_empty()) {
            let plain = if readable {
                self.decrypt(&parent, segment)
            } else {
                None
            };
            readable &= plain.is_some();
            push_segment(&mut parent, plain.as_deref().unwrap_or(segment));
        }
        parent
    }
}

fn push_segment(path: &mut String, segment: &str) {
    if !path.is_empty() {
        path.push('/');
    }
    path.push_str(segment);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> NameKey {
        NameKey::derive(&[1; 32], FolderId([2; 16]))
    }

    #[test]
    fn round_trip_and_length() {
        let key = key();
        let name = "a-20-character-name!";
        assert_eq!(name.len(), 20);
        let enc = key.encrypt("", name).unwrap();
        assert_eq!(enc.len(), 77);
        assert!(super::super::is_encrypted_name(&enc));
        assert_eq!(key.decrypt("", &enc).as_deref(), Some(name));
        assert_eq!(key.encrypt("", name).unwrap(), enc);
        for n in ["a", "0123456789abcdef", "été", &"x".repeat(255)] {
            let enc = key.encrypt("p", n).unwrap();
            assert_eq!(key.decrypt("p", &enc).as_deref(), Some(n));
        }
    }

    #[test]
    fn tied_to_parent_folder_and_key() {
        let key = key();
        let enc = key.encrypt("prod", "README.md").unwrap();
        assert_ne!(enc, key.encrypt("dev", "README.md").unwrap());
        assert_eq!(key.decrypt("dev", &enc), None);
        assert_eq!(
            NameKey::derive(&[1; 32], FolderId([3; 16])).decrypt("prod", &enc),
            None
        );
        assert_eq!(
            NameKey::derive(&[9; 32], FolderId([2; 16])).decrypt("prod", &enc),
            None
        );
    }

    #[test]
    fn paths_are_idempotent_both_ways() {
        let key = key();
        let enc = key.encrypt_path("prod/db.env").unwrap();
        assert_eq!(enc.split('/').count(), 2);
        assert_eq!(key.encrypt_path(&enc).unwrap(), enc);
        assert_eq!(key.decrypt_path(&enc), "prod/db.env");
        assert_eq!(key.decrypt_path("prod/db.env"), "prod/db.env");
        // Encrypted parent, plaintext child.
        let parent = enc.split('/').next().unwrap();
        assert_eq!(key.encrypt_path(&format!("{parent}/db.env")).unwrap(), enc);
    }
}
