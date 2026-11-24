//! Keys other than this machine's device that can open a folder key: an SSH
//! key, a hardware key through an age plugin (`age-plugin-yubikey`), or a
//! plain age key. They can read. They can't sign changes to a key list; a
//! device does that.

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
            if let Ok(identity) = age::x25519::Identity::from_str(line) {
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
pub(super) fn recipient(text: &str) -> Result<Box<dyn age::Recipient + Send>> {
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
        "{text:?} is not an age recipient (age1…, ssh-ed25519 … or ssh-rsa …)"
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
