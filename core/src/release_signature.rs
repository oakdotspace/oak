//! Release signatures: SSH signatures (`ssh-keygen -Y sign`) over a release
//! manifest, made with a hardware security key.
//!
//! A release is described by one manifest, a text file naming the version,
//! the commit it was built from, and the SHA-256 of every binary. The person
//! releasing signs the manifest once with an `sk-ssh-ed25519@openssh.com` key
//! held on a security key (a touch and a PIN). Whoever installs or upgrades
//! checks the signature against [`RELEASE_SIGNERS`], then checks the binary it
//! downloaded against its line in the manifest.
//!
//! The signature format is OpenSSH's SSHSIG (`PROTOCOL.sshsig`): the same bytes
//! `ssh-keygen -Y verify` accepts. Only Ed25519 keys are accepted, plain
//! (`ssh-ed25519`, used by tests) or on a security key; a security-key
//! signature must assert both user presence and user verification.

use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};

/// The namespace release manifests are signed under (`ssh-keygen -Y sign -n`).
/// A signature made for anything else (a server deploy, a git commit) never
/// verifies as a release.
pub const RELEASE_NAMESPACE: &str = "oak-cli-release";

/// The keys a release manifest may be signed with, as OpenSSH public key
/// lines. Each is an `sk-ssh-ed25519@openssh.com` key on one of the release
/// security keys (a primary and a backup). To rotate: ship a release signed
/// by a key in this list whose binary lists the new key.
pub const RELEASE_SIGNERS: &[&str] = &[
    "sk-ssh-ed25519@openssh.com AAAAGnNrLXNzaC1lZDI1NTE5QG9wZW5zc2guY29tAAAAILMLrjh4V2ubnJTTmbTQx6smi36iU53yNQlkkyGswaDJAAAAD3NzaDpvYWstcmVsZWFzZQ== oak-release-primary",
    "sk-ssh-ed25519@openssh.com AAAAGnNrLXNzaC1lZDI1NTE5QG9wZW5zc2guY29tAAAAIHbPHgtz3SJ+WM4xBGTGFmpOK9nO7iC+Qij1Tml1XhZ8AAAAD3NzaDpvYWstcmVsZWFzZQ== oak-release-backup",
];

const MAGIC: &[u8] = b"SSHSIG";
const ARMOR_BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const ARMOR_END: &str = "-----END SSH SIGNATURE-----";
const KEY_ED25519: &str = "ssh-ed25519";
const KEY_SK_ED25519: &str = "sk-ssh-ed25519@openssh.com";
/// Security-key flags: user present (touch) and user verified (PIN).
const SK_USER_PRESENT: u8 = 0x01;
const SK_USER_VERIFIED: u8 = 0x04;

/// Why a signature or manifest was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseSignatureError(String);

impl fmt::Display for ReleaseSignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReleaseSignatureError {}

fn err(message: impl Into<String>) -> ReleaseSignatureError {
    ReleaseSignatureError(message.into())
}

type Result<T> = std::result::Result<T, ReleaseSignatureError>;

/// Who signed: the comment of the allowed key that verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signer {
    pub key_type: String,
    pub comment: String,
}

/// Verify an armored SSH signature over `message` in `namespace`, made by one
/// of `allowed` (OpenSSH public key lines).
pub fn verify(armored: &str, message: &[u8], namespace: &str, allowed: &[&str]) -> Result<Signer> {
    let blob = dearmor(armored)?;
    let mut r = Reader(&blob);
    if r.take(MAGIC.len())? != MAGIC {
        return Err(err("not an SSH signature (bad magic)"));
    }
    if r.u32()? != 1 {
        return Err(err("unsupported SSH signature version"));
    }
    let public_key = r.string()?;
    let sig_namespace = r.string()?;
    let reserved = r.string()?;
    let hash_alg = r.string()?;
    let signature = r.string()?;
    if !r.0.is_empty() {
        return Err(err("trailing bytes after the SSH signature"));
    }
    if sig_namespace != namespace.as_bytes() {
        return Err(err(format!(
            "signature is for namespace {:?}, not {namespace:?}",
            String::from_utf8_lossy(sig_namespace)
        )));
    }

    let signer = allowed
        .iter()
        .filter_map(|line| parse_public_key_line(line).ok())
        .find(|(_, blob, _)| blob.as_slice() == public_key)
        .map(|(key_type, _, comment)| Signer { key_type, comment })
        .ok_or_else(|| err("signed by a key that isn't an allowed release signer"))?;

    let digest = match hash_alg {
        b"sha512" => Sha512::digest(message).to_vec(),
        b"sha256" => Sha256::digest(message).to_vec(),
        other => {
            return Err(err(format!(
                "unsupported hash {:?}",
                String::from_utf8_lossy(other)
            )));
        }
    };
    let mut signed = Vec::with_capacity(64 + digest.len());
    signed.extend_from_slice(MAGIC);
    put_string(&mut signed, namespace.as_bytes());
    put_string(&mut signed, reserved);
    put_string(&mut signed, hash_alg);
    put_string(&mut signed, &digest);

    verify_key_signature(public_key, signature, &signed)?;
    Ok(signer)
}

/// Check `signature` (an SSH signature blob) by `public_key` (an SSH public
/// key blob) over `data`.
fn verify_key_signature(public_key: &[u8], signature: &[u8], data: &[u8]) -> Result<()> {
    let mut key = Reader(public_key);
    let key_type = key.string()?;
    let point = key.string()?;
    let mut sig = Reader(signature);
    let sig_type = sig.string()?;
    let sig_bytes = sig.string()?;
    if sig_type != key_type {
        return Err(err("signature type doesn't match its key"));
    }
    let verifying_key = VerifyingKey::from_bytes(
        point
            .try_into()
            .map_err(|_| err("malformed Ed25519 public key"))?,
    )
    .map_err(|_| err("malformed Ed25519 public key"))?;
    let signature = Signature::from_slice(sig_bytes).map_err(|_| err("malformed signature"))?;

    match key_type {
        b"ssh-ed25519" => {
            if !key.0.is_empty() || !sig.0.is_empty() {
                return Err(err("trailing bytes in an Ed25519 key or signature"));
            }
            verifying_key
                .verify_strict(data, &signature)
                .map_err(|_| err("signature doesn't verify"))
        }
        b"sk-ssh-ed25519@openssh.com" => {
            let application = key.string()?;
            let flags = sig.u8()?;
            let counter = sig.u32()?;
            if !key.0.is_empty() || !sig.0.is_empty() {
                return Err(err("trailing bytes in a security-key key or signature"));
            }
            if flags & SK_USER_PRESENT == 0 {
                return Err(err(
                    "security-key signature without a touch (user presence)",
                ));
            }
            if flags & SK_USER_VERIFIED == 0 {
                return Err(err(
                    "security-key signature without a PIN (user verification)",
                ));
            }
            let mut signed = Vec::with_capacity(32 + 1 + 4 + 32);
            signed.extend_from_slice(&Sha256::digest(application));
            signed.push(flags);
            signed.extend_from_slice(&counter.to_be_bytes());
            signed.extend_from_slice(&Sha256::digest(data));
            verifying_key
                .verify_strict(&signed, &signature)
                .map_err(|_| err("signature doesn't verify"))
        }
        _ => Err(err("only Ed25519 keys are accepted")),
    }
}

/// `type base64 [comment]` to (type, key blob, comment).
fn parse_public_key_line(line: &str) -> Result<(String, Vec<u8>, String)> {
    let mut parts = line.split_whitespace();
    let key_type = parts.next().ok_or_else(|| err("empty key line"))?;
    let b64 = parts.next().ok_or_else(|| err("key line has no key"))?;
    let comment = parts.collect::<Vec<_>>().join(" ");
    if key_type != KEY_ED25519 && key_type != KEY_SK_ED25519 {
        return Err(err("only Ed25519 keys are accepted"));
    }
    let blob = base64_decode(b64)?;
    let mut r = Reader(&blob);
    if r.string()? != key_type.as_bytes() {
        return Err(err("key line's type doesn't match its key"));
    }
    Ok((key_type.to_string(), blob, comment))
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

fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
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

/// A release manifest:
///
/// ```text
/// oak-release v0.124.0
/// commit <64 hex>
/// <sha256>  oak-darwin-arm64
/// <sha256>  oak-darwin-x86_64
/// ...
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub version: String,
    pub commit: String,
    /// `(file name, sha256 hex)`, in the manifest's order.
    pub files: Vec<(String, String)>,
}

impl ReleaseManifest {
    /// The file name of a platform's binary (`oak-<platform>`, `.exe` on
    /// Windows).
    pub fn binary_name(platform: &str) -> String {
        if platform.starts_with("windows-") {
            format!("oak-{platform}.exe")
        } else {
            format!("oak-{platform}")
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        let version = lines
            .next()
            .and_then(|l| l.strip_prefix("oak-release "))
            .filter(|v| v.starts_with('v') && !v.contains(char::is_whitespace))
            .ok_or_else(|| err("manifest doesn't start with `oak-release vX.Y.Z`"))?
            .to_string();
        let commit = lines
            .next()
            .and_then(|l| l.strip_prefix("commit "))
            .filter(|c| c.len() == 64 && c.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| err("manifest's second line isn't `commit <hash>`"))?
            .to_string();
        let mut files = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (hash, name) = line
                .split_once("  ")
                .ok_or_else(|| err(format!("malformed manifest line {line:?}")))?;
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || name.is_empty() {
                return Err(err(format!("malformed manifest line {line:?}")));
            }
            if files.iter().any(|(n, _): &(String, String)| n == name) {
                return Err(err(format!("manifest names {name} twice")));
            }
            files.push((name.to_string(), hash.to_ascii_lowercase()));
        }
        if files.is_empty() {
            return Err(err("manifest lists no files"));
        }
        Ok(Self {
            version,
            commit,
            files,
        })
    }

    /// The SHA-256 the manifest gives `name`.
    pub fn sha256_of(&self, name: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, h)| h.as_str())
    }

    /// Check `bytes` are the manifest's `platform` binary.
    pub fn check_binary(&self, platform: &str, bytes: &[u8]) -> Result<()> {
        let name = Self::binary_name(platform);
        let want = self
            .sha256_of(&name)
            .ok_or_else(|| err(format!("the release manifest doesn't list {name}")))?;
        let got = hex(&Sha256::digest(bytes));
        if got != want {
            return Err(err(format!(
                "{name} has sha256 {got}, but the signed manifest says {want}"
            )));
        }
        Ok(())
    }
}

/// Verify a signed manifest for `version` against [`RELEASE_SIGNERS`] (or
/// `allowed`) and parse it.
pub fn verify_manifest(
    manifest: &str,
    signature: &str,
    version: &str,
    allowed: &[&str],
) -> Result<(ReleaseManifest, Signer)> {
    let signer = verify(signature, manifest.as_bytes(), RELEASE_NAMESPACE, allowed)?;
    let parsed = ReleaseManifest::parse(manifest)?;
    if parsed.version != version {
        return Err(err(format!(
            "the signed manifest is for {}, not {version}",
            parsed.version
        )));
    }
    Ok((parsed, signer))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests;
