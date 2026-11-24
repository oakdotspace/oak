//! This machine's device identity: an Ed25519 key that signs and an X25519
//! key folder keys are wrapped to. One identity per machine or agent.
//!
//! The private halves are two files in the device directory
//! (`~/.config/oak/device/`), readable only by their owner:
//! `ed25519.key` (the 32-byte seed as hex) and `x25519.key` (an age identity,
//! so the `age` tool can use it too). `device.json` holds what is public.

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
const INFO_FILE: &str = "device.json";

/// The public half of a device identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePublic {
    pub name: String,
    #[serde(with = "hex32")]
    pub ed25519: [u8; 32],
    #[serde(with = "hex32")]
    pub x25519: [u8; 32],
}

impl DevicePublic {
    pub fn fingerprint(&self) -> String {
        device_fingerprint(&self.ed25519, &self.x25519)
    }

    pub fn holder(&self, user: Option<&str>) -> Holder {
        Holder::device(&self.ed25519, &self.x25519, user, &self.name)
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
        Self::from_parts(name, &seed, age::x25519::Identity::generate())
    }

    fn from_parts(name: &str, seed: &[u8; 32], age: age::x25519::Identity) -> Result<Self> {
        let signing = SigningKey::from_bytes(seed);
        let public = DevicePublic {
            name: name.to_string(),
            ed25519: signing.verifying_key().to_bytes(),
            x25519: recipient_bytes(&age.to_public().to_string())
                .ok_or_else(|| OakError::Config("the device key can't be read".into()))?,
        };
        Ok(DeviceIdentity {
            signing,
            age,
            public,
        })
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
        let name = read_optional(&dir.join(INFO_FILE))?
            .and_then(|text| serde_json::from_str::<DevicePublic>(&text).ok())
            .map(|info| info.name)
            .unwrap_or_else(|| "device".to_string());
        Self::from_parts(&name, &seed, age).map(Some)
    }

    /// Store this identity in `dir`. Refuses to replace one that is there.
    pub fn save(&self, dir: &Path) -> Result<()> {
        create_private_dir(dir)?;
        if dir.join(ED25519_FILE).exists() || dir.join(X25519_FILE).exists() {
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
        write_private(
            &dir.join(INFO_FILE),
            serde_json::to_string_pretty(&self.public)?.as_bytes(),
        )?;
        write_private(&dir.join(ED25519_FILE), seed.as_bytes())
    }

    /// The identity as one line, for an environment variable or a secrets
    /// manager: what [`Self::from_token`] reads.
    pub fn to_token(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            "OAK-DEVICE-1:{}:{}:{}",
            data_encoding::BASE64URL_NOPAD.encode(self.public.name.as_bytes()),
            data_encoding::HEXLOWER.encode(&self.signing.to_bytes()),
            self.age.to_string().expose_secret()
        ))
    }

    /// Write [`Self::to_token`] to a new file only its owner can read.
    pub fn save_token(&self, file: &Path) -> Result<()> {
        write_private(file, self.to_token().as_bytes())
    }

    pub fn from_token(token: &str) -> Result<Self> {
        let invalid = || OakError::Config("the device key is not in a form Oak knows".into());
        let mut parts = token.trim().splitn(4, ':');
        if parts.next() != Some("OAK-DEVICE-1") {
            return Err(invalid());
        }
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
        Self::from_parts(&name, &seed, age)
    }

    pub fn public(&self) -> &DevicePublic {
        &self.public
    }

    pub fn fingerprint(&self) -> String {
        self.public.fingerprint()
    }

    /// The age identity folder keys are unwrapped with.
    pub fn age_identity(&self) -> &age::x25519::Identity {
        &self.age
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
pub fn files(dir: &Path) -> [PathBuf; 3] {
    [ED25519_FILE, X25519_FILE, INFO_FILE].map(|name| dir.join(name))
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
}
