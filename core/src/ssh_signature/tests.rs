use super::test_keys::FakeKey;
use super::*;

/// The key and its fingerprint as OpenSSH's `ssh-keygen -l` prints it.
const LINE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIO6Etk+ma3NgzvtFBWOpSM+WG/Z0Hsm6gJbfcQwMk77P me@host";
const FINGERPRINT: &str = "SHA256:v/139D6B5N6xXU7qIfInfa+8oETSMAK9sudQi3eEsXk";

#[test]
fn fingerprints_match_openssh() {
    let key = SshPublicKey::parse(LINE).unwrap();
    assert_eq!(key.fingerprint(), FINGERPRINT);
    assert_eq!(key.comment(), "me@host");
    assert_eq!(format!("{} me@host", key.to_line()), LINE);
}

#[test]
fn public_keys_round_trip_and_bad_ones_are_refused() {
    for key in FakeKey::all() {
        let line = key.public().to_line();
        assert_eq!(SshPublicKey::parse(&line).unwrap().to_line(), line);
    }
    let raw = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .verifying_key()
        .to_bytes();
    assert_eq!(
        SshPublicKey::from_ed25519(&raw).unwrap().to_line(),
        FakeKey::ed25519(1).public().to_line()
    );
    let body = LINE.split(' ').nth(1).unwrap();
    for bad in [
        "",
        "ssh-ed25519",
        "ssh-ed25519 !!!!",
        "ssh-rsa AAAAB3NzaC1yc2E=",
        &format!("{KEY_SK_ED25519} {body}"),
    ] {
        assert!(SshPublicKey::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn wrong_message_namespace_or_bytes_fail() {
    for key in FakeKey::all() {
        let armored = key.sign(b"hello", "ns", 0x05);
        let parsed = SshSignature::parse(&armored).unwrap();
        let touch = TouchPolicy::TouchAndPin;
        assert!(parsed.verify(b"hello", "ns", touch).is_ok());
        assert!(parsed.verify(b"hellO", "ns", touch).is_err());
        assert!(parsed.verify(b"hello", "other", touch).is_err());
    }
    for bad in [
        "",
        "-----BEGIN SSH SIGNATURE-----",
        "-----BEGIN SSH SIGNATURE-----\nAAAA\n-----END SSH SIGNATURE-----",
    ] {
        assert!(SshSignature::parse(bad).is_err());
    }
}

#[test]
fn security_keys_must_assert_what_is_asked() {
    for key in [FakeKey::sk_ed25519(1), FakeKey::p256(1, true)] {
        let check = |flags, policy| {
            SshSignature::parse(&key.sign(b"m", "ns", flags))
                .unwrap()
                .verify(b"m", "ns", policy)
                .is_ok()
        };
        assert!(!check(0, TouchPolicy::Touch));
        assert!(check(1, TouchPolicy::Touch));
        assert!(!check(1, TouchPolicy::TouchAndPin));
        assert!(check(5, TouchPolicy::TouchAndPin));
    }
}
