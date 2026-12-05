//! Keys other than this machine's device that can open a folder key: an SSH
//! key, a hardware key through an age plugin (`age-plugin-yubikey`), or a
//! plain age key (hybrid post-quantum `age1pq1…`, or X25519). They can read.
//! They can't sign changes to a key list; a device does that.
//!
//! SSH keys, X25519 age keys and most plugin keys are classical: a folder key
//! wrapped to one could be opened by a future quantum computer from a copy of
//! the key list. `age1pq1…` keys, and plugins with post-quantum recipients
//! (`age1tagpq1…`), are not.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use age::secrecy::SecretString;

use super::keylist::{normalize_recipient, recipient_id};
use crate::{OakError, Result};

/// A file holding a private key, and the recipient it belongs to. Knowing the
/// recipient means nothing is read, and no hardware is asked, for a path that
/// isn't wrapped to it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeyFile {
    pub path: PathBuf,
    pub recipient: String,
}

impl KeyFile {
    /// Look at the key in `path` and work out its recipient.
    pub fn open(path: &Path) -> Result<KeyFile> {
        let text = read(path)?;
        let recipient = if is_ssh(&text) {
            let public = PathBuf::from(format!("{}.pub", path.display()));
            let line = std::fs::read_to_string(&public).map_err(|e| {
                unusable(
                    path,
                    format!("its public half {} can't be read: {e}", public.display()),
                )
            })?;
            normalize_recipient(&line)
        } else {
            age_recipient(path, &text)?
        };
        Ok(KeyFile {
            path: path.to_path_buf(),
            recipient,
        })
    }

    /// The id the recipient has in key lists.
    pub fn id(&self) -> String {
        recipient_id(&self.recipient)
    }

    /// The private key, ready to unwrap with. A hardware key is asked when it
    /// is used, and a passphrase then too.
    pub fn identities(&self) -> Result<Vec<Box<dyn age::Identity>>> {
        let text = read(&self.path)?;
        if is_ssh(&text) {
            let name = self.path.display().to_string();
            let identity = age::ssh::Identity::from_buffer(text.as_bytes(), Some(name))
                .map_err(|e| unusable(&self.path, e))?;
            return match identity {
                age::ssh::Identity::Unsupported(_) => {
                    Err(unusable(&self.path, "this kind of SSH key can't be used"))
                }
                identity => Ok(vec![Box::new(identity.with_callbacks(Ask))]),
            };
        }
        let mut out: Vec<Box<dyn age::Identity>> = Vec::new();
        for line in lines(&text) {
            if let Ok(identity) = age::pq::Identity::from_str(line) {
                out.push(Box::new(identity));
            } else if let Ok(identity) = age::x25519::Identity::from_str(line) {
                out.push(Box::new(identity));
            } else if let Ok(identity) = age::plugin::Identity::from_str(line) {
                let plugin = identity.plugin().to_string();
                out.push(Box::new(
                    age::plugin::IdentityPluginV1::new(&plugin, &[identity], Ask)
                        .map_err(|_| missing_plugin(&plugin))?,
                ));
            } else {
                return Err(unusable(&self.path, "it isn't an age or SSH private key"));
            }
        }
        Ok(out)
    }
}

/// The age recipient for a holder's recipient text.
#[allow(deprecated)] // classical recipients stay usable; see the module docs
pub(super) fn recipient(text: &str) -> Result<Box<dyn age::Recipient + Send>> {
    if let Ok(recipient) = age::pq::Recipient::from_str(text) {
        return Ok(Box::new(recipient));
    }
    if let Ok(recipient) = age::x25519::Recipient::from_str(text) {
        return Ok(Box::new(recipient));
    }
    if let Ok(recipient) = age::ssh::Recipient::from_str(text) {
        return Ok(Box::new(recipient));
    }
    if let Ok(recipient) = age::plugin::Recipient::from_str(text) {
        let plugin = recipient.plugin().to_string();
        return Ok(Box::new(
            age::plugin::RecipientPluginV1::new(&plugin, &[recipient], &[], Ask)
                .map_err(|_| missing_plugin(&plugin))?,
        ));
    }
    Err(OakError::InvalidArgument(format!(
        "{text:?} is not an age recipient (age1pq1…, age1…, ssh-ed25519 … or ssh-rsa …)"
    )))
}

fn read(path: &Path) -> Result<zeroize::Zeroizing<String>> {
    std::fs::read_to_string(path)
        .map(zeroize::Zeroizing::new)
        .map_err(|e| unusable(path, e))
}

fn unusable(path: &Path, why: impl std::fmt::Display) -> OakError {
    OakError::EncryptedPath(format!("the key in {}: {why}", path.display()))
}

fn missing_plugin(name: &str) -> OakError {
    OakError::EncryptedPath(format!(
        "this key needs age-plugin-{name}, which isn't installed (or not on PATH)"
    ))
}

fn is_ssh(text: &str) -> bool {
    text.trim_start().starts_with("-----BEGIN")
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// The recipient of an age identity file: from the key itself, or, for a
/// plugin's key, from the comment its tool writes.
fn age_recipient(path: &Path, text: &str) -> Result<String> {
    for line in lines(text) {
        if let Ok(identity) = age::pq::Identity::from_str(line) {
            return Ok(identity.to_public().to_string());
        }
        if let Ok(identity) = age::x25519::Identity::from_str(line) {
            return Ok(identity.to_public().to_string());
        }
    }
    text.lines()
        .filter_map(|line| line.trim().strip_prefix('#'))
        .find_map(|comment| {
            let (label, value) = comment.split_once(':')?;
            let label = label.trim().to_ascii_lowercase();
            (label == "recipient" || label == "public key").then(|| value.trim().to_string())
        })
        .filter(|recipient| recipient.starts_with("age1"))
        .ok_or_else(|| unusable(path, "it doesn't say which recipient it belongs to"))
}

// ---------------------------------------------------------------------------
// Asking a person
// ---------------------------------------------------------------------------

/// How a program asks the person at it for a passphrase or a touch.
pub struct Prompts {
    pub show: fn(&str),
    /// `None` when there is nobody to ask.
    pub secret: fn(&str) -> Option<String>,
}

static PROMPTS: std::sync::OnceLock<Prompts> = std::sync::OnceLock::new();

/// Install the program's [`Prompts`]. Without them a key that needs a person
/// can't be used.
pub fn set_prompts(prompts: Prompts) {
    let _ = PROMPTS.set(prompts);
}

#[derive(Clone)]
struct Ask;

impl age::Callbacks for Ask {
    fn display_message(&self, message: &str) {
        if let Some(prompts) = PROMPTS.get() {
            (prompts.show)(message);
        }
    }

    fn confirm(&self, _: &str, _: &str, _: Option<&str>) -> Option<bool> {
        None
    }

    fn request_public_string(&self, _: &str) -> Option<String> {
        None
    }

    fn request_passphrase(&self, description: &str) -> Option<SecretString> {
        (PROMPTS.get()?.secret)(description).map(SecretString::from)
    }
}

#[cfg(test)]
#[allow(deprecated)] // the tests make classical keys on purpose
mod tests {
    use std::io::{Read as _, Write as _};

    use age::secrecy::ExposeSecret as _;

    use super::*;

    fn write_x25519_key(dir: &Path, name: &str) -> (PathBuf, String) {
        let identity = age::x25519::Identity::generate();
        let pub_str = identity.to_public().to_string();
        let secret = identity.to_string();
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!(
                "# created: 2026-11-28\n# public key: {pub_str}\n{}\n",
                secret.expose_secret()
            ),
        )
        .unwrap();
        (path, pub_str)
    }

    #[test]
    fn key_file_open_x25519_extracts_recipient_and_roundtrips_age_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let (path, expected_pub) = write_x25519_key(dir.path(), "key.txt");

        let kf = KeyFile::open(&path).unwrap();
        assert_eq!(kf.path, path);
        assert_eq!(kf.recipient, expected_pub);
        assert_eq!(kf.id(), recipient_id(&expected_pub));

        // Encrypt to the parsed recipient and decrypt with KeyFile::identities()
        let rec = recipient(&kf.recipient).unwrap();
        let encryptor =
            age::Encryptor::with_recipients(std::iter::once(rec.as_ref() as &dyn age::Recipient))
                .unwrap();
        let mut ciphertext = Vec::new();
        let mut writer = encryptor.wrap_output(&mut ciphertext).unwrap();
        writer.write_all(b"top secret folder key").unwrap();
        writer.finish().unwrap();

        let ids = kf.identities().unwrap();
        assert_eq!(ids.len(), 1);
        let decryptor = age::Decryptor::new(ciphertext.as_slice()).unwrap();
        let mut plaintext = Vec::new();
        decryptor
            .decrypt(ids.iter().map(|id| id.as_ref()))
            .unwrap()
            .read_to_end(&mut plaintext)
            .unwrap();
        assert_eq!(plaintext, b"top secret folder key");
    }

    #[test]
    fn key_file_open_reads_plugin_recipient_comment_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        let identity = age::x25519::Identity::generate();
        let pub_str = identity.to_public().to_string();

        for label in ["Recipient", "public key", "PUBLIC KEY"] {
            let path = dir.path().join(format!("{}.txt", label.replace(' ', "_")));
            std::fs::write(
                &path,
                format!("# {label}: {pub_str}\nAGE-PLUGIN-YUBIKEY-1FAKEPLUGINKEY\n"),
            )
            .unwrap();
            let kf = KeyFile::open(&path).unwrap();
            assert_eq!(kf.recipient, pub_str);
        }
    }

    #[test]
    fn key_file_open_rejects_missing_recipient_or_missing_file() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("does-not-exist.txt");
        assert!(matches!(
            KeyFile::open(&missing),
            Err(OakError::EncryptedPath(_))
        ));

        let no_recipient = dir.path().join("no-recipient.txt");
        std::fs::write(&no_recipient, "# just a comment\nnot-a-key\n").unwrap();
        assert!(matches!(
            KeyFile::open(&no_recipient),
            Err(OakError::EncryptedPath(_))
        ));

        // Non-age1 recipient comment must also be refused
        let wrong_prefix = dir.path().join("wrong-prefix.txt");
        std::fs::write(&wrong_prefix, "# recipient: ssh-ed25519 AAAA\n").unwrap();
        assert!(matches!(
            KeyFile::open(&wrong_prefix),
            Err(OakError::EncryptedPath(_))
        ));
    }

    #[test]
    fn key_file_open_ssh_uses_normalized_pub_and_fails_when_pub_missing() {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_ed25519");
        std::fs::write(
            &priv_path,
            "-----BEGIN OPENSSH PRIVATE KEY-----\nfake\n-----END OPENSSH PRIVATE KEY-----\n",
        )
        .unwrap();

        // Missing .pub companion file fails clearly
        let err = KeyFile::open(&priv_path).unwrap_err();
        assert!(matches!(err, OakError::EncryptedPath(_)));
        assert!(err.to_string().contains(".pub"));

        // With .pub companion, SSH comment is stripped by normalize_recipient
        let pub_path = dir.path().join("id_ed25519.pub");
        std::fs::write(
            &pub_path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKeyData user@laptop\n",
        )
        .unwrap();
        let kf = KeyFile::open(&priv_path).unwrap();
        assert_eq!(
            kf.recipient,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKeyData"
        );
    }

    #[test]
    fn key_file_identities_rejects_garbage_lines() {
        let dir = tempfile::tempdir().unwrap();
        let identity = age::x25519::Identity::generate();
        let pub_str = identity.to_public().to_string();
        let path = dir.path().join("bad-body.txt");
        std::fs::write(&path, format!("# recipient: {pub_str}\nnot-an-age-key\n")).unwrap();

        let kf = KeyFile::open(&path).unwrap();
        let err = kf.identities().err().expect("garbage line must fail");
        assert!(matches!(err, OakError::EncryptedPath(_)));
        assert!(err.to_string().contains("isn't an age or SSH private key"));
    }

    #[test]
    fn recipient_rejects_invalid_strings() {
        for bad in ["", "not-a-recipient", "age1invalid", "ssh-ed25519 bad"] {
            let err = recipient(bad).err().expect("invalid recipient must fail");
            assert!(
                matches!(err, OakError::InvalidArgument(_)),
                "unexpected error for {bad:?}: {err:?}"
            );
        }
    }
}
