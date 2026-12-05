//! This machine's device identity: an Ed25519 key that signs, and the keys
//! folder keys are wrapped to: a hybrid post-quantum age key (ML-KEM-768 +
//! X25519) and, for devices made before it, a plain X25519 one. One identity
//! per machine or agent.
//!
//! The private halves are files in the device directory
//! (`~/.config/oak/device/`), readable only by their owner:
//! `ed25519.key` (the 32-byte seed as hex), `x25519.key` and `pq.key` (age
//! identities, so the `age` tool can use them too). `device.json` holds what
//! is public. The X25519 key stays part of every identity because the
//! device's fingerprint, its id in key lists, covers it.
//!
//! The post-quantum key is not in the fingerprint, so a device made before it
//! keeps its id when it gets one. It is bound to the device by an Ed25519
//! signature instead ([`super::keylist::pq_key_signed_bytes`]), which whoever
//! wraps a key to the device checks.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use age::secrecy::ExposeSecret;
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::keylist::{device_fingerprint, signed_bytes, Holder, SignedEntry};
use crate::{OakError, Result};

const ED25519_FILE: &str = "ed25519.key";
const X25519_FILE: &str = "x25519.key";
const PQ_FILE: &str = "pq.key";
const INFO_FILE: &str = "device.json";

/// The public half of a device identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePublic {
    pub name: String,
    #[serde(with = "hex32")]
    pub ed25519: [u8; 32],
    #[serde(with = "hex32")]
    pub x25519: [u8; 32],
    /// The hybrid post-quantum age recipient (`age1pq1…`), when the device
    /// has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq: Option<String>,
    /// The device's Ed25519 signature over [`Self::pq`], lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq_signature: Option<String>,
}

impl DevicePublic {
    pub fn fingerprint(&self) -> String {
        device_fingerprint(&self.ed25519, &self.x25519)
    }

    pub fn holder(&self, user: Option<&str>) -> Holder {
        let holder = Holder::device(&self.ed25519, &self.x25519, user, &self.name);
        match (&self.pq, &self.pq_signature) {
            (Some(pq), Some(signature)) => holder.with_pq(pq, signature),
            _ => holder,
        }
    }

    /// Whether [`Self::pq`] is signed by this device. False without one.
    pub fn pq_is_signed(&self) -> bool {
        match (&self.pq, &self.pq_signature) {
            (Some(pq), Some(signature)) => super::keylist::verify_pq_key(
                &super::keylist::encode32(&self.ed25519),
                pq,
                signature,
            ),
            _ => false,
        }
    }
}

mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&data_encoding::HEXLOWER.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let text = String::deserialize(d)?;
        super::super::keylist::decode32(&text)
            .ok_or_else(|| serde::de::Error::custom("not 32 bytes of hex"))
    }
}

/// A device identity with its private halves.
#[derive(Clone)]
pub struct DeviceIdentity {
    signing: SigningKey,
    age: age::x25519::Identity,
    pq: Option<age::pq::Identity>,
    public: DevicePublic,
}

impl std::fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl DeviceIdentity {
    /// A new identity, not stored.
    pub fn generate(name: &str) -> Result<Self> {
        let mut seed = Zeroizing::new([0u8; 32]);
        random(seed.as_mut())?;
        // The X25519 key is still made: the fingerprint covers it, and
        // older Oak wraps to it.
        #[allow(deprecated)]
        let age = age::x25519::Identity::generate();
        Self::from_parts(name, &seed, age, Some(age::pq::Identity::generate()))
    }

    fn from_parts(
        name: &str,
        seed: &[u8; 32],
        age: age::x25519::Identity,
        pq: Option<age::pq::Identity>,
    ) -> Result<Self> {
        let signing = SigningKey::from_bytes(seed);
        let pq_public = pq.as_ref().map(|pq| pq.to_public().to_string());
        let pq_signature = pq_public.as_ref().map(|pq| {
            let signature = signing.sign(&super::keylist::pq_key_signed_bytes(pq));
            data_encoding::HEXLOWER.encode(&signature.to_bytes())
        });
        let public = DevicePublic {
            name: name.to_string(),
            ed25519: signing.verifying_key().to_bytes(),
            x25519: recipient_bytes(&age.to_public().to_string())
                .ok_or_else(|| OakError::Config("the device key can't be read".into()))?,
            pq: pq_public,
            pq_signature,
        };
        Ok(DeviceIdentity {
            signing,
            age,
            pq,
            public,
        })
    }

    /// Whether this device has a post-quantum key.
    pub fn has_pq(&self) -> bool {
        self.pq.is_some()
    }

    /// Give a device made before post-quantum keys one, stored in `dir`
    /// beside the rest. Its fingerprint doesn't change.
    pub fn add_pq(self, dir: &Path) -> Result<Self> {
        if self.pq.is_some() {
            return Ok(self);
        }
        let pq = age::pq::Identity::generate();
        write_private(
            &dir.join(PQ_FILE),
            pq.to_string().expose_secret().as_bytes(),
        )?;
        Self::from_parts(
            &self.public.name,
            &self.signing.to_bytes(),
            self.age,
            Some(pq),
        )
    }

    /// Load the identity in `dir`, or `None` when there isn't one.
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        let Some(seed) = read_optional(&dir.join(ED25519_FILE))? else {
            return Ok(None);
        };
        let unreadable =
            || OakError::Config(format!("the device key in {} can't be read", dir.display()));
        let seed = Zeroizing::new(super::keylist::decode32(seed.trim()).ok_or_else(unreadable)?);
        let age = read_optional(&dir.join(X25519_FILE))?.ok_or_else(unreadable)?;
        let age = age::x25519::Identity::from_str(age.trim()).map_err(|_| unreadable())?;
        let pq = match read_optional(&dir.join(PQ_FILE))? {
            Some(text) => Some(age::pq::Identity::from_str(text.trim()).map_err(|_| unreadable())?),
            None => None,
        };
        let name = read_optional(&dir.join(INFO_FILE))?
            .and_then(|text| serde_json::from_str::<DevicePublic>(&text).ok())
            .map(|info| info.name)
            .unwrap_or_else(|| "device".to_string());
        Self::from_parts(&name, &seed, age, pq).map(Some)
    }

    /// Store this identity in `dir`. Refuses to replace one that is there.
    pub fn save(&self, dir: &Path) -> Result<()> {
        create_private_dir(dir)?;
        if dir.join(ED25519_FILE).exists()
            || dir.join(X25519_FILE).exists()
            || dir.join(PQ_FILE).exists()
        {
            return Err(OakError::Config(format!(
                "{} already holds a device key",
                dir.display()
            )));
        }
        let seed = Zeroizing::new(data_encoding::HEXLOWER.encode(&self.signing.to_bytes()));
        // The Ed25519 file last: `load` takes its presence for a whole
        // identity.
        write_private(
            &dir.join(X25519_FILE),
            self.age.to_string().expose_secret().as_bytes(),
        )?;
        if let Some(pq) = &self.pq {
            write_private(
                &dir.join(PQ_FILE),
                pq.to_string().expose_secret().as_bytes(),
            )?;
        }
        write_private(
            &dir.join(INFO_FILE),
            serde_json::to_string_pretty(&self.public)?.as_bytes(),
        )?;
        write_private(&dir.join(ED25519_FILE), seed.as_bytes())
    }

    /// The identity as one line, for an environment variable or a secrets
    /// manager: what [`Self::from_token`] reads.
    pub fn to_token(&self) -> Zeroizing<String> {
        let name = data_encoding::BASE64URL_NOPAD.encode(self.public.name.as_bytes());
        let seed = Zeroizing::new(data_encoding::HEXLOWER.encode(&self.signing.to_bytes()));
        let age = self.age.to_string();
        Zeroizing::new(match &self.pq {
            Some(pq) => format!(
                "OAK-DEVICE-2:{name}:{}:{}:{}",
                seed.as_str(),
                age.expose_secret(),
                pq.to_string().expose_secret()
            ),
            None => format!(
                "OAK-DEVICE-1:{name}:{}:{}",
                seed.as_str(),
                age.expose_secret()
            ),
        })
    }

    /// Write [`Self::to_token`] to a new file only its owner can read.
    pub fn save_token(&self, file: &Path) -> Result<()> {
        write_private(file, self.to_token().as_bytes())
    }

    pub fn from_token(token: &str) -> Result<Self> {
        let invalid = || OakError::Config("the device key is not in a form Oak knows".into());
        let mut parts = token.trim().splitn(5, ':');
        let with_pq = match parts.next() {
            Some("OAK-DEVICE-1") => false,
            Some("OAK-DEVICE-2") => true,
            _ => return Err(invalid()),
        };
        let name = parts
            .next()
            .and_then(|n| data_encoding::BASE64URL_NOPAD.decode(n.as_bytes()).ok())
            .and_then(|n| String::from_utf8(n).ok())
            .ok_or_else(invalid)?;
        let seed = Zeroizing::new(
            parts
                .next()
                .and_then(super::keylist::decode32)
                .ok_or_else(invalid)?,
        );
        let age = parts
            .next()
            .and_then(|k| age::x25519::Identity::from_str(k).ok())
            .ok_or_else(invalid)?;
        let pq = match (with_pq, parts.next()) {
            (true, Some(k)) => Some(age::pq::Identity::from_str(k).map_err(|_| invalid())?),
            (false, None) => None,
            _ => return Err(invalid()),
        };
        Self::from_parts(&name, &seed, age, pq)
    }

    pub fn public(&self) -> &DevicePublic {
        &self.public
    }

    pub fn fingerprint(&self) -> String {
        self.public.fingerprint()
    }

    /// The age identities folder keys are unwrapped with: the post-quantum
    /// one, when there is one, and the X25519 one for older wraps.
    pub fn age_identities(&self) -> Vec<&dyn age::Identity> {
        let mut out: Vec<&dyn age::Identity> = Vec::new();
        if let Some(pq) = &self.pq {
            out.push(pq);
        }
        out.push(&self.age);
        out
    }

    /// Sign a key list entry.
    pub fn sign_entry(&self, body: String) -> SignedEntry {
        let signature = self.signing.sign(&signed_bytes(&body));
        SignedEntry {
            body,
            signature: data_encoding::HEXLOWER.encode(&signature.to_bytes()),
        }
    }
}

/// The paths a device identity is stored in.
pub fn files(dir: &Path) -> [PathBuf; 4] {
    [ED25519_FILE, X25519_FILE, PQ_FILE, INFO_FILE].map(|name| dir.join(name))
}

/// Fill `out` with random bytes from the operating system.
pub fn random(out: &mut [u8]) -> Result<()> {
    getrandom::fill(out)
        .map_err(|e| OakError::Io(std::io::Error::other(format!("no random bytes: {e}"))))
}

/// The raw key of an `age1...` X25519 recipient.
pub fn recipient_bytes(recipient: &str) -> Option<[u8; 32]> {
    let (hrp, data) = bech32::decode(recipient).ok()?;
    (hrp.as_str() == "age").then_some(())?;
    data.try_into().ok()
}

/// The `age1...` recipient of a raw X25519 key.
pub fn recipient_string(x25519: &[u8; 32]) -> Option<String> {
    bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("age").ok()?, x25519).ok()
}

fn read_optional(path: &Path) -> Result<Option<Zeroizing<String>>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(Zeroizing::new(text))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("device");
        assert!(DeviceIdentity::load(&dir).unwrap().is_none());
        let device = DeviceIdentity::generate("laptop").unwrap();
        device.save(&dir).unwrap();
        let loaded = DeviceIdentity::load(&dir).unwrap().unwrap();
        assert_eq!(loaded.public(), device.public());
        assert_eq!(*loaded.to_token(), *device.to_token());
        assert!(device.save(&dir).is_err(), "never replaces a key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in files(&dir) {
                let mode = std::fs::metadata(&file).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{}", file.display());
            }
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn token_round_trip() {
        let device = DeviceIdentity::generate("agent: ci").unwrap();
        let again = DeviceIdentity::from_token(&device.to_token()).unwrap();
        assert_eq!(again.public(), device.public());
        assert!(DeviceIdentity::from_token("nope").is_err());
    }

    #[test]
    fn recipient_forms_agree() {
        let device = DeviceIdentity::generate("d").unwrap();
        let text = device.age.to_public().to_string();
        assert_eq!(
            recipient_string(&device.public.x25519).as_deref(),
            Some(text.as_str())
        );
    }

    #[test]
    fn new_devices_have_a_signed_post_quantum_key() {
        let device = DeviceIdentity::generate("d").unwrap();
        let public = device.public();
        assert!(public.pq.as_deref().unwrap().starts_with("age1pq1"));
        assert!(public.pq_is_signed());
        let mut forged = public.clone();
        forged.pq = DeviceIdentity::generate("other")
            .unwrap()
            .public()
            .pq
            .clone();
        assert!(!forged.pq_is_signed(), "a key the device didn't sign");
    }

    /// A device made before post-quantum keys loads without one, gets one
    /// without its fingerprint changing, and keeps it.
    #[test]
    fn an_older_device_gets_a_post_quantum_key() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("device");
        let full = DeviceIdentity::generate("old").unwrap();
        let old = DeviceIdentity {
            pq: None,
            public: DevicePublic {
                pq: None,
                pq_signature: None,
                ..full.public.clone()
            },
            ..full
        };
        old.save(&dir).unwrap();
        assert!(!dir.join(PQ_FILE).exists());
        let loaded = DeviceIdentity::load(&dir).unwrap().unwrap();
        assert!(!loaded.has_pq());
        assert!(loaded.to_token().starts_with("OAK-DEVICE-1:"));
        let fingerprint = loaded.fingerprint();

        let upgraded = loaded.add_pq(&dir).unwrap();
        assert!(upgraded.has_pq());
        assert_eq!(upgraded.fingerprint(), fingerprint);
        let again = DeviceIdentity::load(&dir).unwrap().unwrap();
        assert_eq!(again.public(), upgraded.public());
        assert!(again.public().pq_is_signed());
        let from_token = DeviceIdentity::from_token(&again.to_token()).unwrap();
        assert_eq!(from_token.public(), again.public());
    }
}
