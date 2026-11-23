//! SSH signatures: OpenSSH's SSHSIG format (`PROTOCOL.sshsig`), what
//! `ssh-keygen -Y sign` writes and `ssh-keygen -Y verify` accepts.
//!
//! Accepted keys: Ed25519 and ECDSA P-256, plain or on a security key
//! (`sk-…`). Who a key belongs to is the caller's question: verifying here
//! says only that the key inside the signature made it.

use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};
use p256::ecdsa::signature::Verifier as _;
use sha2::{Digest, Sha256, Sha512};

pub(crate) const MAGIC: &[u8] = b"SSHSIG";
pub(crate) const ARMOR_BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
pub(crate) const ARMOR_END: &str = "-----END SSH SIGNATURE-----";
pub const KEY_ED25519: &str = "ssh-ed25519";
pub const KEY_SK_ED25519: &str = "sk-ssh-ed25519@openssh.com";
pub const KEY_ECDSA_P256: &str = "ecdsa-sha2-nistp256";
pub const KEY_SK_ECDSA_P256: &str = "sk-ecdsa-sha2-nistp256@openssh.com";
const CURVE_P256: &[u8] = b"nistp256";
/// Security-key flags: user present (touch) and user verified (PIN).
pub(crate) const SK_USER_PRESENT: u8 = 0x01;
pub(crate) const SK_USER_VERIFIED: u8 = 0x04;

/// Why a signature or key was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshSignatureError(String);

impl fmt::Display for SshSignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SshSignatureError {}

pub(crate) fn err(message: impl Into<String>) -> SshSignatureError {
    SshSignatureError(message.into())
}

type Result<T> = std::result::Result<T, SshSignatureError>;

/// What a security-key signature must assert. Plain keys aren't affected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPolicy {
    /// A touch.
    Touch,
    /// A touch and a PIN.
    TouchAndPin,
}

enum Verifier {
    Ed25519(VerifyingKey),
    P256(p256::ecdsa::VerifyingKey),
}

/// A public key in OpenSSH's format.
pub struct SshPublicKey {
    key_type: &'static str,
    blob: Vec<u8>,
    comment: String,
    verifier: Verifier,
    /// The application a security key made the key for.
    application: Option<Vec<u8>>,
}

impl fmt::Debug for SshPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_line())
    }
}

impl SshPublicKey {
    /// Parse a public key line (`type base64 [comment]`), as in a `.pub` file.
    pub fn parse(line: &str) -> Result<Self> {
        let mut parts = line.split_whitespace();
        let key_type = parts.next().ok_or_else(|| err("empty key line"))?;
        let b64 = parts.next().ok_or_else(|| err("key line has no key"))?;
        let comment = parts.collect::<Vec<_>>().join(" ");
        if known_type(key_type.as_bytes()).is_none() {
            return Err(unsupported_key(key_type));
        }
        let mut key = Self::from_blob(&base64_decode(b64)?)?;
        if key.key_type != key_type {
            return Err(err("key line's type doesn't match its key"));
        }
        key.comment = comment;
        Ok(key)
    }

    /// The SSH form of a raw Ed25519 public key.
    pub fn from_ed25519(bytes: &[u8; 32]) -> Result<Self> {
        let mut blob = Vec::new();
        put_string(&mut blob, KEY_ED25519.as_bytes());
        put_string(&mut blob, bytes);
        Self::from_blob(&blob)
    }

    fn from_blob(blob: &[u8]) -> Result<Self> {
        let mut r = Reader(blob);
        let name = r.string()?;
        let key_type =
            known_type(name).ok_or_else(|| unsupported_key(&String::from_utf8_lossy(name)))?;
        let verifier = match key_type {
            KEY_ED25519 | KEY_SK_ED25519 => Verifier::Ed25519(
                VerifyingKey::from_bytes(
                    r.string()?
                        .try_into()
                        .map_err(|_| err("malformed Ed25519 public key"))?,
                )
                .map_err(|_| err("malformed Ed25519 public key"))?,
            ),
            _ => {
                if r.string()? != CURVE_P256 {
                    return Err(err("malformed ECDSA public key"));
                }
                Verifier::P256(
                    p256::ecdsa::VerifyingKey::from_sec1_bytes(r.string()?)
                        .map_err(|_| err("malformed ECDSA public key"))?,
                )
            }
        };
        let application = match key_type {
            KEY_SK_ED25519 | KEY_SK_ECDSA_P256 => Some(r.string()?.to_vec()),
            _ => None,
        };
        if !r.0.is_empty() {
            return Err(err("trailing bytes in a public key"));
        }
        Ok(Self {
            key_type,
            blob: blob.to_vec(),
            comment: String::new(),
            verifier,
            application,
        })
    }

    pub fn key_type(&self) -> &'static str {
        self.key_type
    }

    pub fn blob(&self) -> &[u8] {
        &self.blob
    }

    pub fn comment(&self) -> &str {
        &self.comment
    }

    /// `type base64`, without the comment.
    pub fn to_line(&self) -> String {
        format!("{} {}", self.key_type, base64_encode(&self.blob))
    }

    /// `SHA256:…`, as `ssh-keygen -l` prints it.
    pub fn fingerprint(&self) -> String {
        let digest = base64_encode(&Sha256::digest(&self.blob));
        format!("SHA256:{}", digest.trim_end_matches('='))
    }
}

/// A parsed, not yet verified, SSH signature.
#[derive(Debug)]
pub struct SshSignature {
    public_key: SshPublicKey,
    namespace: Vec<u8>,
    reserved: Vec<u8>,
    hash_alg: Vec<u8>,
    signature: Vec<u8>,
}

impl SshSignature {
    /// Parse an armored signature (`-----BEGIN SSH SIGNATURE-----`).
    pub fn parse(armored: &str) -> Result<Self> {
        let blob = dearmor(armored)?;
        let mut r = Reader(&blob);
        if r.take(MAGIC.len())? != MAGIC {
            return Err(err("not an SSH signature (bad magic)"));
        }
        if r.u32()? != 1 {
            return Err(err("unsupported SSH signature version"));
        }
        let public_key = SshPublicKey::from_blob(r.string()?)?;
        let namespace = r.string()?.to_vec();
        let reserved = r.string()?.to_vec();
        let hash_alg = r.string()?.to_vec();
        let signature = r.string()?.to_vec();
        if !r.0.is_empty() {
            return Err(err("trailing bytes after the SSH signature"));
        }
        Ok(Self {
            public_key,
            namespace,
            reserved,
            hash_alg,
            signature,
        })
    }

    /// The key the signature says made it.
    pub fn public_key(&self) -> &SshPublicKey {
        &self.public_key
    }

    pub fn into_public_key(self) -> SshPublicKey {
        self.public_key
    }

    pub(crate) fn check_namespace(&self, namespace: &str) -> Result<()> {
        if self.namespace != namespace.as_bytes() {
            return Err(err(format!(
                "signature is for namespace {:?}, not {namespace:?}",
                String::from_utf8_lossy(&self.namespace)
            )));
        }
        Ok(())
    }

    /// Check that [`Self::public_key`] signed `message` in `namespace`.
    pub fn verify(&self, message: &[u8], namespace: &str, touch: TouchPolicy) -> Result<()> {
        self.check_namespace(namespace)?;
        let digest = match self.hash_alg.as_slice() {
            b"sha512" => Sha512::digest(message).to_vec(),
            b"sha256" => Sha256::digest(message).to_vec(),
            other => {
                return Err(err(format!(
                    "unsupported hash {:?}",
                    String::from_utf8_lossy(other)
                )));
            }
        };
        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(MAGIC);
        put_string(&mut data, namespace.as_bytes());
        put_string(&mut data, &self.reserved);
        put_string(&mut data, &self.hash_alg);
        put_string(&mut data, &digest);

        let key = &self.public_key;
        let mut sig = Reader(&self.signature);
        if sig.string()? != key.key_type.as_bytes() {
            return Err(err("signature type doesn't match its key"));
        }
        let sig_bytes = sig.string()?;
        if let Some(application) = &key.application {
            let flags = sig.u8()?;
            let counter = sig.u32()?;
            if flags & SK_USER_PRESENT == 0 {
                return Err(err(
                    "security-key signature without a touch (user presence)",
                ));
            }
            if touch == TouchPolicy::TouchAndPin && flags & SK_USER_VERIFIED == 0 {
                return Err(err(
                    "security-key signature without a PIN (user verification)",
                ));
            }
            let mut signed = Vec::with_capacity(32 + 1 + 4 + 32);
            signed.extend_from_slice(&Sha256::digest(application));
            signed.push(flags);
            signed.extend_from_slice(&counter.to_be_bytes());
            signed.extend_from_slice(&Sha256::digest(&data));
            data = signed;
        }
        if !sig.0.is_empty() {
            return Err(err("trailing bytes in a signature"));
        }
        let doesnt_verify = || err("signature doesn't verify");
        match &key.verifier {
            Verifier::Ed25519(verifier) => {
                let signature =
                    Signature::from_slice(sig_bytes).map_err(|_| err("malformed signature"))?;
                verifier
                    .verify_strict(&data, &signature)
                    .map_err(|_| doesnt_verify())
            }
            Verifier::P256(verifier) => {
                let mut rs = Reader(sig_bytes);
                let mut bytes = [0u8; 64];
                put_mpint(&mut bytes[..32], rs.string()?)?;
                put_mpint(&mut bytes[32..], rs.string()?)?;
                if !rs.0.is_empty() {
                    return Err(err("malformed signature"));
                }
                let signature = p256::ecdsa::Signature::from_slice(&bytes)
                    .map_err(|_| err("malformed signature"))?;
                verifier
                    .verify(&data, &signature)
                    .map_err(|_| doesnt_verify())
            }
        }
    }
}

fn known_type(name: &[u8]) -> Option<&'static str> {
    [
        KEY_ED25519,
        KEY_SK_ED25519,
        KEY_ECDSA_P256,
        KEY_SK_ECDSA_P256,
    ]
    .into_iter()
    .find(|known| known.as_bytes() == name)
}

fn unsupported_key(name: &str) -> SshSignatureError {
    err(format!(
        "unsupported key type {name:?}: only Ed25519 and ECDSA P-256 keys (plain or on a \
         security key) are accepted"
    ))
}

fn dearmor(armored: &str) -> Result<Vec<u8>> {
    let text = armored.trim();
    let inner = text
        .strip_prefix(ARMOR_BEGIN)
        .and_then(|rest| rest.strip_suffix(ARMOR_END))
        .ok_or_else(|| err("not an armored SSH signature"))?;
    let b64: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
    base64_decode(&b64)
}

pub(crate) fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Write an SSH mpint (big-endian, maybe with a leading zero) right-aligned.
fn put_mpint(out: &mut [u8], mpint: &[u8]) -> Result<()> {
    let digits = match mpint {
        [0, rest @ ..] => rest,
        _ => mpint,
    };
    if digits.len() > out.len() {
        return Err(err("malformed signature"));
    }
    let start = out.len() - digits.len();
    out[start..].copy_from_slice(digits);
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(err("truncated SSH signature"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let v = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.trim_end_matches('=').as_bytes();
    if !input.len().is_multiple_of(4) && input.contains('=') {
        return Err(err("malformed base64"));
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for &c in bytes {
        acc = (acc << 6) | value(c).ok_or_else(|| err("malformed base64"))?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if bits >= 6 {
        return Err(err("malformed base64"));
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod test_keys;
#[cfg(test)]
mod tests;
