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

use sha2::{Digest, Sha256};

use crate::ssh_signature::{
    err, SshPublicKey, SshSignature, SshSignatureError, TouchPolicy, KEY_ED25519, KEY_SK_ED25519,
};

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

/// Why a signature or manifest was refused.
pub type ReleaseSignatureError = SshSignatureError;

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
    let signature = SshSignature::parse(armored)?;
    signature.check_namespace(namespace)?;
    let signer = allowed
        .iter()
        .filter_map(|line| SshPublicKey::parse(line).ok())
        .find(|key| key.blob() == signature.public_key().blob())
        .ok_or_else(|| err("signed by a key that isn't an allowed release signer"))?;
    if !matches!(
        signature.public_key().key_type(),
        KEY_ED25519 | KEY_SK_ED25519
    ) {
        return Err(err("only Ed25519 keys are accepted"));
    }
    signature.verify(message, namespace, TouchPolicy::TouchAndPin)?;
    Ok(Signer {
        key_type: signer.key_type().to_string(),
        comment: signer.comment().to_string(),
    })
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
