//! Software stand-ins for every supported key, signing the way `ssh-keygen`
//! and a security key do, so tests need neither.

use ed25519_dalek::Signer as _;
use p256::ecdsa::signature::Signer as _;

use super::*;

enum Secret {
    Ed25519(ed25519_dalek::SigningKey),
    P256(p256::ecdsa::SigningKey),
}

pub(crate) struct FakeKey {
    secret: Secret,
    sk: bool,
}

const APPLICATION: &[u8] = b"ssh:oak";

impl FakeKey {
    pub(crate) fn ed25519(seed: u8) -> Self {
        Self {
            secret: Secret::Ed25519(ed25519_dalek::SigningKey::from_bytes(&[seed; 32])),
            sk: false,
        }
    }

    pub(crate) fn sk_ed25519(seed: u8) -> Self {
        Self {
            sk: true,
            ..Self::ed25519(seed)
        }
    }

    pub(crate) fn p256(seed: u8, sk: bool) -> Self {
        Self {
            secret: Secret::P256(p256::ecdsa::SigningKey::from_slice(&[seed; 32]).unwrap()),
            sk,
        }
    }

    pub(crate) fn all() -> Vec<Self> {
        vec![
            Self::ed25519(1),
            Self::sk_ed25519(2),
            Self::p256(3, false),
            Self::p256(4, true),
        ]
    }

    fn key_type(&self) -> &'static str {
        match (&self.secret, self.sk) {
            (Secret::Ed25519(_), false) => KEY_ED25519,
            (Secret::Ed25519(_), true) => KEY_SK_ED25519,
            (Secret::P256(_), false) => KEY_ECDSA_P256,
            (Secret::P256(_), true) => KEY_SK_ECDSA_P256,
        }
    }

    pub(crate) fn public(&self) -> SshPublicKey {
        let mut blob = Vec::new();
        put_string(&mut blob, self.key_type().as_bytes());
        match &self.secret {
            Secret::Ed25519(key) => put_string(&mut blob, key.verifying_key().as_bytes()),
            Secret::P256(key) => {
                put_string(&mut blob, CURVE_P256);
                put_string(
                    &mut blob,
                    key.verifying_key().to_sec1_point(false).as_bytes(),
                );
            }
        }
        if self.sk {
            put_string(&mut blob, APPLICATION);
        }
        SshPublicKey::from_blob(&blob).unwrap()
    }

    /// `flags` are what a security key asserts; plain keys ignore them.
    pub(crate) fn sign(&self, message: &[u8], namespace: &str, flags: u8) -> String {
        let mut data = Vec::new();
        data.extend_from_slice(MAGIC);
        put_string(&mut data, namespace.as_bytes());
        put_string(&mut data, b"");
        put_string(&mut data, b"sha512");
        put_string(&mut data, &Sha512::digest(message));
        let mut tail = Vec::new();
        if self.sk {
            tail.push(flags);
            tail.extend_from_slice(&7u32.to_be_bytes());
            data = [
                Sha256::digest(APPLICATION).as_slice(),
                &tail,
                &Sha256::digest(&data),
            ]
            .concat();
        }
        let raw = match &self.secret {
            Secret::Ed25519(key) => key.sign(&data).to_bytes().to_vec(),
            Secret::P256(key) => {
                let signature: p256::ecdsa::Signature = key.sign(&data);
                let bytes = signature.to_bytes();
                let mut out = Vec::new();
                for half in [&bytes[..32], &bytes[32..]] {
                    let mut mpint = half.to_vec();
                    if mpint[0] & 0x80 != 0 {
                        mpint.insert(0, 0);
                    }
                    put_string(&mut out, &mpint);
                }
                out
            }
        };
        let mut sig = Vec::new();
        put_string(&mut sig, self.key_type().as_bytes());
        put_string(&mut sig, &raw);
        sig.extend_from_slice(&tail);

        let mut blob = MAGIC.to_vec();
        blob.extend_from_slice(&1u32.to_be_bytes());
        put_string(&mut blob, self.public().blob());
        put_string(&mut blob, namespace.as_bytes());
        put_string(&mut blob, b"");
        put_string(&mut blob, b"sha512");
        put_string(&mut blob, &sig);
        format!("{ARMOR_BEGIN}\n{}\n{ARMOR_END}\n", base64_encode(&blob))
    }
}
