use super::*;
use crate::ssh_signature::{
    put_string, ARMOR_BEGIN, ARMOR_END, MAGIC, SK_USER_PRESENT, SK_USER_VERIFIED,
};
use ed25519_dalek::{Signer as _, SigningKey};
use sha2::Sha512;

const MANIFEST: &str = "oak-release v0.0.1\n\
commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  oak-darwin-arm64\n";

/// Made with OpenSSH: `ssh-keygen -t ed25519`, then
/// `ssh-keygen -Y sign -n oak-cli-release -f k` over [`MANIFEST`].
const OPENSSH_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIO6Etk+ma3NgzvtFBWOpSM+WG/Z0Hsm6gJbfcQwMk77P test-signer";
const OPENSSH_SIG: &str = "-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg7oS2T6Zrc2DO+0UFY6lIz5Yb9n
QeybqAlt9xDAyTvs8AAAAPb2FrLWNsaS1yZWxlYXNlAAAAAAAAAAZzaGE1MTIAAABTAAAA
C3NzaC1lZDI1NTE5AAAAQL3/WT7l5cXQXfgukcbC+77X+z5vuT7r2q3nD28AJUnI1KynAn
Z5xjbLKcNUmu8Ob/YPdk9Nb3MMCVuJp4YuaQ8=
-----END SSH SIGNATURE-----
";

fn b64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let v = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= n {
                out.push(A[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A software stand-in for a security key: signs the way an authenticator
/// does, so tests cover `sk-ssh-ed25519@openssh.com` without hardware.
struct FakeKey {
    signing: SigningKey,
    application: &'static [u8],
    sk: bool,
}

impl FakeKey {
    fn new(seed: u8, sk: bool) -> Self {
        Self {
            signing: SigningKey::from_bytes(&[seed; 32]),
            application: b"ssh:oak-release",
            sk,
        }
    }

    fn key_type(&self) -> &'static str {
        if self.sk {
            KEY_SK_ED25519
        } else {
            KEY_ED25519
        }
    }

    fn public_blob(&self) -> Vec<u8> {
        let mut blob = Vec::new();
        put_string(&mut blob, self.key_type().as_bytes());
        put_string(&mut blob, self.signing.verifying_key().as_bytes());
        if self.sk {
            put_string(&mut blob, self.application);
        }
        blob
    }

    fn public_line(&self, comment: &str) -> String {
        format!("{} {} {comment}", self.key_type(), b64(&self.public_blob()))
    }

    fn sign(&self, message: &[u8], namespace: &str, flags: u8) -> String {
        let digest = Sha512::digest(message);
        let mut signed = Vec::new();
        signed.extend_from_slice(MAGIC);
        put_string(&mut signed, namespace.as_bytes());
        put_string(&mut signed, b"");
        put_string(&mut signed, b"sha512");
        put_string(&mut signed, &digest);

        let mut sig = Vec::new();
        put_string(&mut sig, self.key_type().as_bytes());
        if self.sk {
            let counter = 7u32;
            let mut data = Vec::new();
            data.extend_from_slice(&Sha256::digest(self.application));
            data.push(flags);
            data.extend_from_slice(&counter.to_be_bytes());
            data.extend_from_slice(&Sha256::digest(&signed));
            put_string(&mut sig, &self.signing.sign(&data).to_bytes());
            sig.push(flags);
            sig.extend_from_slice(&counter.to_be_bytes());
        } else {
            put_string(&mut sig, &self.signing.sign(&signed).to_bytes());
        }

        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&1u32.to_be_bytes());
        put_string(&mut blob, &self.public_blob());
        put_string(&mut blob, namespace.as_bytes());
        put_string(&mut blob, b"");
        put_string(&mut blob, b"sha512");
        put_string(&mut blob, &sig);
        format!("{ARMOR_BEGIN}\n{}\n{ARMOR_END}\n", b64(&blob))
    }
}

const UP_UV: u8 = SK_USER_PRESENT | SK_USER_VERIFIED;

#[test]
fn verifies_a_signature_made_by_openssh() {
    let signer = verify(
        OPENSSH_SIG,
        MANIFEST.as_bytes(),
        RELEASE_NAMESPACE,
        &[OPENSSH_KEY],
    )
    .unwrap();
    assert_eq!(signer.comment, "test-signer");
}

#[test]
fn openssh_signature_fails_on_other_bytes_namespace_or_keys() {
    let mut other = MANIFEST.to_string();
    other.push('\n');
    assert!(verify(
        OPENSSH_SIG,
        other.as_bytes(),
        RELEASE_NAMESPACE,
        &[OPENSSH_KEY]
    )
    .is_err());
    assert!(verify(
        OPENSSH_SIG,
        MANIFEST.as_bytes(),
        "oak-server-deploy",
        &[OPENSSH_KEY]
    )
    .is_err());
    let stranger = FakeKey::new(9, true).public_line("stranger");
    assert!(verify(
        OPENSSH_SIG,
        MANIFEST.as_bytes(),
        RELEASE_NAMESPACE,
        &[&stranger]
    )
    .is_err());
    assert!(verify(OPENSSH_SIG, MANIFEST.as_bytes(), RELEASE_NAMESPACE, &[]).is_err());
}

#[test]
fn verifies_a_security_key_signature_with_touch_and_pin() {
    let primary = FakeKey::new(1, true);
    let backup = FakeKey::new(2, true);
    let allowed = [primary.public_line("primary"), backup.public_line("backup")];
    let allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
    for (key, name) in [(&primary, "primary"), (&backup, "backup")] {
        let sig = key.sign(MANIFEST.as_bytes(), RELEASE_NAMESPACE, UP_UV);
        let signer = verify(&sig, MANIFEST.as_bytes(), RELEASE_NAMESPACE, &allowed).unwrap();
        assert_eq!(signer.comment, name);
        assert_eq!(signer.key_type, KEY_SK_ED25519);
    }
}

#[test]
fn security_key_signature_needs_touch_and_pin() {
    let key = FakeKey::new(1, true);
    let allowed = key.public_line("primary");
    for flags in [0, SK_USER_PRESENT, SK_USER_VERIFIED] {
        let sig = key.sign(MANIFEST.as_bytes(), RELEASE_NAMESPACE, flags);
        assert!(
            verify(&sig, MANIFEST.as_bytes(), RELEASE_NAMESPACE, &[&allowed]).is_err(),
            "flags {flags:#x} accepted"
        );
    }
}

#[test]
fn security_key_signature_is_bound_to_its_application() {
    let key = FakeKey::new(1, true);
    let sig = key.sign(MANIFEST.as_bytes(), RELEASE_NAMESPACE, UP_UV);
    // The same point under another application is another key.
    let mut other = FakeKey::new(1, true);
    other.application = b"ssh:other";
    let allowed = other.public_line("other");
    assert!(verify(&sig, MANIFEST.as_bytes(), RELEASE_NAMESPACE, &[&allowed]).is_err());
}

#[test]
fn refuses_tampered_or_malformed_signatures() {
    let key = FakeKey::new(1, true);
    let allowed = key.public_line("primary");
    let sig = key.sign(MANIFEST.as_bytes(), RELEASE_NAMESPACE, UP_UV);
    assert!(verify(&sig, b"something else", RELEASE_NAMESPACE, &[&allowed]).is_err());
    assert!(verify("", MANIFEST.as_bytes(), RELEASE_NAMESPACE, &[&allowed]).is_err());
    assert!(verify(
        &sig.replace('A', "B"),
        MANIFEST.as_bytes(),
        RELEASE_NAMESPACE,
        &[&allowed]
    )
    .is_err());
    let truncated = format!("{ARMOR_BEGIN}\nU1NIU0lH\n{ARMOR_END}");
    assert!(verify(
        &truncated,
        MANIFEST.as_bytes(),
        RELEASE_NAMESPACE,
        &[&allowed]
    )
    .is_err());
}

#[test]
fn manifest_parses_and_checks_binaries() {
    let bytes = b"binary";
    let hash = hex(&Sha256::digest(bytes));
    let text = format!(
        "oak-release v1.2.3\ncommit {}\n{hash}  oak-linux-x86_64\n{hash}  oak-windows-x86_64.exe\n",
        "c".repeat(64)
    );
    let manifest = ReleaseManifest::parse(&text).unwrap();
    assert_eq!(manifest.version, "v1.2.3");
    manifest.check_binary("linux-x86_64", bytes).unwrap();
    manifest.check_binary("windows-x86_64", bytes).unwrap();
    assert!(manifest.check_binary("linux-x86_64", b"other").is_err());
    assert!(manifest.check_binary("darwin-arm64", bytes).is_err());
}

#[test]
fn manifest_refuses_malformed_text() {
    let commit = "c".repeat(64);
    let hash = "d".repeat(64);
    for bad in [
        String::new(),
        format!("oak-release 1.2.3\ncommit {commit}\n{hash}  oak-x\n"),
        format!("oak-release v1.2.3\ncommit abc\n{hash}  oak-x\n"),
        format!("oak-release v1.2.3\ncommit {commit}\n"),
        format!("oak-release v1.2.3\ncommit {commit}\n{hash} oak-x\n"),
        format!("oak-release v1.2.3\ncommit {commit}\n{hash}  oak-x\n{hash}  oak-x\n"),
    ] {
        assert!(ReleaseManifest::parse(&bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn verify_manifest_checks_the_version() {
    let key = FakeKey::new(1, true);
    let allowed = key.public_line("primary");
    let sig = key.sign(MANIFEST.as_bytes(), RELEASE_NAMESPACE, UP_UV);
    let (manifest, _) = verify_manifest(MANIFEST, &sig, "v0.0.1", &[&allowed]).unwrap();
    assert_eq!(manifest.files.len(), 1);
    assert!(verify_manifest(MANIFEST, &sig, "v0.0.2", &[&allowed]).is_err());
}

#[test]
fn release_signers_are_well_formed_security_keys() {
    // A primary and a backup: with fewer, one lost key ends upgrades.
    let blobs: std::collections::HashSet<_> = RELEASE_SIGNERS
        .iter()
        .map(|line| SshPublicKey::parse(line).unwrap().blob().to_vec())
        .collect();
    assert!(blobs.len() >= 2, "{RELEASE_SIGNERS:?}");
    for line in RELEASE_SIGNERS {
        let key = SshPublicKey::parse(line).unwrap();
        let (key_type, comment) = (key.key_type(), key.comment());
        assert_eq!(key_type, KEY_SK_ED25519, "{line}");
        assert!(!comment.is_empty(), "{line}");
    }
}

/// Writes a security-key signature for `ssh-keygen -Y verify` to check by
/// hand: `OAK_SSHSIG_FIXTURE_DIR=dir cargo test -p oakvcs-core
/// write_openssh_cross_check -- --ignored`.
#[test]
#[ignore]
fn write_openssh_cross_check() {
    let dir = std::path::PathBuf::from(std::env::var("OAK_SSHSIG_FIXTURE_DIR").unwrap());
    let key = FakeKey::new(3, true);
    std::fs::write(dir.join("m.txt"), MANIFEST).unwrap();
    std::fs::write(
        dir.join("m.txt.sig"),
        key.sign(MANIFEST.as_bytes(), RELEASE_NAMESPACE, UP_UV),
    )
    .unwrap();
    std::fs::write(
        dir.join("allowed_signers"),
        format!("release@oak {}\n", key.public_line("fake-sk")),
    )
    .unwrap();
}
