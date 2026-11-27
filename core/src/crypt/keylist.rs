//! The key list of an encrypted path: who holds its key, and the folder key
//! wrapped to each of them, as a signed, hash-chained log.
//!
//! Each entry's `body` is a JSON text ([`EntryBody`]) signed exactly as it is
//! stored, so no canonical form is needed. An entry names the hash of the one
//! before it and is signed by a device that held the key at that point; the
//! first entry is signed by the device that made the folder key. A server
//! stores the list and can check it, but can't write to it.
//!
//! What verifying a list does not prove is that the first entry is the right
//! one. A checkout remembers the folder id and the last entry it saw for a
//! path, and refuses a list that doesn't extend it.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::FolderId;
use crate::{OakError, Result};

pub const VERSION: u32 = 1;
const SIGNING_DOMAIN: &str = "oak crypt key list v1\n";
/// More than any real list needs; a bound on what a client will verify.
pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// One entry as it is stored and sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedEntry {
    /// The signed text: an [`EntryBody`] as JSON.
    pub body: String,
    /// Ed25519 signature, lowercase hex.
    pub signature: String,
}

impl SignedEntry {
    /// The hash the next entry's `prev` names.
    pub fn hash(&self) -> String {
        let mut hasher = blake3::Hasher::new_derive_key("oak.space crypt v1 key list entry");
        hasher.update(self.body.as_bytes());
        hasher.update(b"\n");
        hasher.update(self.signature.as_bytes());
        hasher.finalize().to_hex().to_string()
    }

    pub fn parse(&self) -> Result<EntryBody> {
        if self.body.len() > MAX_BODY_BYTES {
            return Err(bad("an entry is too large"));
        }
        serde_json::from_str(&self.body).map_err(|e| bad(format!("an entry can't be read: {e}")))
    }
}

/// The bytes an entry's signature covers.
pub fn signed_bytes(body: &str) -> Vec<u8> {
    format!("{SIGNING_DOMAIN}{body}").into_bytes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// Make the folder key. Always, and only, the first entry.
    Create,
    /// Wrap every key version for new holders.
    Grant,
    /// Remove holders and make a new key version for the rest.
    Revoke,
    /// A new key version for the same holders.
    Rotate,
}

impl Op {
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Create => "create",
            Op::Grant => "grant",
            Op::Revoke => "revoke",
            Op::Rotate => "rotate",
        }
    }
}

/// What one entry says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryBody {
    pub version: u32,
    /// The encrypted path, as its rule names it.
    pub path: String,
    pub folder: String,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    pub op: Op,
    /// The signing holder's id.
    pub by: String,
    /// RFC 3339, the signer's clock; informational.
    pub at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<Holder>,
    /// Holder ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<String>,
    /// The key version this entry makes (`create`, `revoke`, `rotate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_key: Option<NewKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wraps: Vec<Wrap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewKey {
    pub version: u32,
    /// A one-way value of the key, so every holder can tell they were given
    /// the same one.
    pub check: String,
}

/// The folder key of `version`, encrypted to one holder as an age file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wrap {
    pub to: String,
    pub version: u32,
    /// What the key is encrypted to. Recorded so a list can move to a
    /// stronger recipient type entry by entry.
    #[serde(rename = "type")]
    pub kind: String,
    /// Base64.
    pub data: String,
}

/// How this code wraps to a device. The Rust `age` has no hybrid
/// post-quantum (ML-KEM-768 + X25519) identity yet; when it does, devices get
/// one and this changes.
pub const DEVICE_WRAP_TYPE: &str = "x25519";

/// Someone a folder key is wrapped to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// A device's fingerprint, or the hash of a bare recipient.
    pub id: String,
    /// The account it belongs to, as the granting device saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub name: String,
    #[serde(flatten)]
    pub key: HolderKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HolderKey {
    /// A device identity: it can read, and sign changes to the list.
    Device { ed25519: String, x25519: String },
    /// An age recipient (an offline or organization recovery key, an SSH key,
    /// a hardware key). It can read, and can't sign.
    Recipient { recipient: String },
}

/// The public fingerprint of a device: BLAKE3 of its two public keys.
pub fn device_fingerprint(ed25519: &[u8; 32], x25519: &[u8; 32]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ed25519);
    hasher.update(x25519);
    hasher.finalize().to_hex().to_string()
}

/// A recipient as key lists hold it: an SSH public key without its comment,
/// and anything else trimmed.
pub fn normalize_recipient(recipient: &str) -> String {
    let recipient = recipient.trim();
    if recipient.starts_with("ssh-") {
        return recipient
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
    }
    recipient.to_string()
}

/// The holder id of a bare age recipient.
pub fn recipient_id(recipient: &str) -> String {
    blake3::hash(normalize_recipient(recipient).as_bytes())
        .to_hex()
        .to_string()
}

/// A fingerprint as people compare it: its first 128 bits in groups of four.
pub fn display_fingerprint(id: &str) -> String {
    let short: Vec<char> = id.chars().take(32).collect();
    short
        .chunks(4)
        .map(|chunk| chunk.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// 32 bytes as lowercase hex.
pub fn encode32(bytes: &[u8; 32]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}

pub fn decode32(hex: &str) -> Option<[u8; 32]> {
    data_encoding::HEXLOWER
        .decode(hex.as_bytes())
        .ok()?
        .try_into()
        .ok()
}

impl Holder {
    pub fn device(ed25519: &[u8; 32], x25519: &[u8; 32], user: Option<&str>, name: &str) -> Holder {
        Holder {
            id: device_fingerprint(ed25519, x25519),
            user: user.map(str::to_string),
            name: name.to_string(),
            key: HolderKey::Device {
                ed25519: data_encoding::HEXLOWER.encode(ed25519),
                x25519: data_encoding::HEXLOWER.encode(x25519),
            },
        }
    }

    pub fn recipient(recipient: &str, name: &str) -> Holder {
        Holder {
            id: recipient_id(recipient),
            user: None,
            name: name.to_string(),
            key: HolderKey::Recipient {
                recipient: normalize_recipient(recipient),
            },
        }
    }

    pub fn is_device(&self) -> bool {
        matches!(self.key, HolderKey::Device { .. })
    }

    /// The id must be the one its keys give.
    fn id_matches(&self) -> bool {
        match &self.key {
            HolderKey::Device { ed25519, x25519 } => match (decode32(ed25519), decode32(x25519)) {
                (Some(e), Some(x)) => device_fingerprint(&e, &x) == self.id,
                _ => false,
            },
            HolderKey::Recipient { recipient } => recipient_id(recipient) == self.id,
        }
    }
}

/// What a verified list says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyList {
    pub path: String,
    pub folder: FolderId,
    /// The last entry's sequence number and hash.
    pub seq: u64,
    pub head: String,
    /// The current key version.
    pub key_version: u32,
    pub holders: BTreeMap<String, Holder>,
    /// `version` → the key's check value.
    pub checks: BTreeMap<u32, String>,
    /// `(holder, version)` → the wrapped key.
    pub wraps: BTreeMap<(String, u32), String>,
    /// Each entry's hash, oldest first.
    pub history: Vec<String>,
}

fn bad(why: impl std::fmt::Display) -> OakError {
    OakError::EncryptedPath(format!("the key list was refused: {why}"))
}

/// How many distinct people a set of holders stands for: devices of one
/// account count once, and each bare recipient counts as someone else.
fn people(holders: &BTreeMap<String, Holder>) -> usize {
    let mut seen = BTreeSet::new();
    for holder in holders.values() {
        seen.insert(match (&holder.key, &holder.user) {
            (HolderKey::Device { .. }, Some(user)) => format!("@{user}"),
            _ => holder.id.clone(),
        });
    }
    seen.len()
}

impl KeyList {
    /// Verify a whole list: every signature, the hash chain, and that each
    /// change was made by a device that held the key.
    pub fn verify(entries: &[SignedEntry]) -> Result<KeyList> {
        if entries.is_empty() {
            return Err(bad("it is empty"));
        }
        if entries.len() > MAX_ENTRIES {
            return Err(bad("it is too long"));
        }
        let mut state: Option<KeyList> = None;
        for entry in entries {
            state = Some(Self::step(state, entry)?);
        }
        Ok(state.expect("at least one entry"))
    }

    /// Verify `entry` as the next one after `self`.
    pub fn extended(&self, entry: &SignedEntry) -> Result<KeyList> {
        Self::step(Some(self.clone()), entry)
    }

    /// Distinct people (or offline keys) holding the key.
    pub fn people(&self) -> usize {
        people(&self.holders)
    }

    fn step(state: Option<KeyList>, entry: &SignedEntry) -> Result<KeyList> {
        let body = entry.parse()?;
        if body.version != VERSION {
            return Err(bad(format!(
                "entry {} is in a newer format; upgrade Oak",
                body.seq
            )));
        }
        let fail = |why: &str| bad(format!("entry {}: {why}", body.seq));
        for holder in &body.add {
            if !holder.id_matches() {
                return Err(fail("a holder's id does not match its keys"));
            }
        }
        let mut next = match state {
            None => {
                if body.op != Op::Create || body.seq != 0 || body.prev.is_some() {
                    return Err(fail("the first entry must create the key"));
                }
                let [creator] = &body.add[..] else {
                    return Err(fail("the first entry must add exactly its signer"));
                };
                if creator.id != body.by {
                    return Err(fail("the first entry must add exactly its signer"));
                }
                KeyList {
                    path: body.path.clone(),
                    folder: FolderId::from_hex(&body.folder)?,
                    seq: 0,
                    head: String::new(),
                    key_version: 0,
                    holders: BTreeMap::from([(creator.id.clone(), creator.clone())]),
                    checks: BTreeMap::new(),
                    wraps: BTreeMap::new(),
                    history: Vec::new(),
                }
            }
            Some(state) => {
                if body.op == Op::Create {
                    return Err(fail("only the first entry creates the key"));
                }
                if body.seq != state.seq + 1 || body.prev.as_deref() != Some(&state.head) {
                    return Err(fail("it does not follow the entry before it"));
                }
                if body.path != state.path || body.folder != state.folder.to_hex() {
                    return Err(fail("it is for another encrypted path"));
                }
                state
            }
        };

        // Signed by a device that held the key before this entry.
        let signer = next
            .holders
            .get(&body.by)
            .ok_or_else(|| fail("its signer did not hold the key"))?;
        let HolderKey::Device { ed25519, .. } = &signer.key else {
            return Err(fail("its signer is not a device"));
        };
        if !verify_signature(ed25519, &entry.body, &entry.signature) {
            return Err(fail("its signature is wrong"));
        }

        if body.op != Op::Create {
            for holder in &body.add {
                if body.op != Op::Grant {
                    return Err(fail("only a grant adds holders"));
                }
                if next
                    .holders
                    .insert(holder.id.clone(), holder.clone())
                    .is_some()
                {
                    return Err(fail("it adds someone who already holds the key"));
                }
            }
        }
        if body.op == Op::Grant && body.add.is_empty() {
            return Err(fail("a grant must add someone"));
        }
        if !body.remove.is_empty() && body.op != Op::Revoke {
            return Err(fail("only a revoke removes holders"));
        }
        if body.op == Op::Revoke && body.remove.is_empty() {
            return Err(fail("a revoke must remove someone"));
        }
        for id in &body.remove {
            if next.holders.remove(id).is_none() {
                return Err(fail("it removes someone who does not hold the key"));
            }
            next.wraps.retain(|(to, _), _| to != id);
        }
        if next.holders.is_empty() {
            return Err(fail("it leaves nobody holding the key"));
        }

        match (&body.new_key, body.op) {
            (Some(_), Op::Grant) => return Err(fail("a grant does not make a key")),
            (None, Op::Create | Op::Revoke | Op::Rotate) => {
                return Err(fail("it must make a new key version"))
            }
            (Some(key), _) => {
                if key.version != next.key_version + 1 {
                    return Err(fail("its key version is out of order"));
                }
                next.key_version = key.version;
                next.checks.insert(key.version, key.check.clone());
            }
            (None, Op::Grant) => {}
        }

        for wrap in &body.wraps {
            let expected = match body.op {
                Op::Grant => {
                    body.add.iter().any(|h| h.id == wrap.to)
                        && next.checks.contains_key(&wrap.version)
                }
                _ => next.holders.contains_key(&wrap.to) && wrap.version == next.key_version,
            };
            if !expected {
                return Err(fail("it wraps a key it should not"));
            }
            if next
                .wraps
                .insert((wrap.to.clone(), wrap.version), wrap.data.clone())
                .is_some()
            {
                return Err(fail("it wraps one key twice"));
            }
        }
        // Everyone who holds the key holds every version, so names (always
        // under the first) and old files stay readable.
        for id in next.holders.keys() {
            for version in 1..=next.key_version {
                if !next.wraps.contains_key(&(id.clone(), version)) {
                    return Err(fail("a holder is left without a key version"));
                }
            }
        }

        next.seq = body.seq;
        next.head = entry.hash();
        next.history.push(next.head.clone());
        Ok(next)
    }
}

#[cfg(feature = "ssh-signature")]
fn verify_signature(ed25519: &str, body: &str, signature: &str) -> bool {
    let Some(key) = decode32(ed25519) else {
        return false;
    };
    let Some(signature) = data_encoding::HEXLOWER
        .decode(signature.as_bytes())
        .ok()
        .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
    else {
        return false;
    };
    ed25519_dalek::VerifyingKey::from_bytes(&key).is_ok_and(|key| {
        key.verify_strict(
            &signed_bytes(body),
            &ed25519_dalek::Signature::from_bytes(&signature),
        )
        .is_ok()
    })
}

/// Without a signature implementation nothing verifies.
#[cfg(not(feature = "ssh-signature"))]
fn verify_signature(_: &str, _: &str, _: &str) -> bool {
    false
}

#[cfg(all(test, feature = "ssh-signature"))]
mod tests;
