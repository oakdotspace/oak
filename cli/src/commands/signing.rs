//! Signing the commits a push sends.
//!
//! Commits are signed when they're published, by `ssh-keygen -Y sign`, so
//! a key file, a key in ssh-agent and a key on a security key all work the
//! way they do for SSH. Signing at the push covers every command that makes
//! commits (`commit`, `pull`, `split`, …) and asks for one touch per commit
//! that actually goes out. The signature travels beside the commit
//! ([`oak_core::commit_signature`]); nothing local changes.
//!
//! Only commits whose author is this user are signed: a push can carry
//! commits someone else made.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use oak_core::protocol::CommitData;
use oak_core::{commit_signature, Commit, OakError, Result};
use serde::{Deserialize, Serialize};

use crate::output;

/// The setting's file in the config directory.
const SETTING_FILE: &str = "signing.json";
/// Files given to one `ssh-keygen` run.
const SIGN_BATCH: usize = 200;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Setting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<PathBuf>,
}

/// Where the key to sign with comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Environment,
    Setting,
}

fn setting_path() -> Result<PathBuf> {
    crate::config_dir::file(SETTING_FILE)
        .ok_or_else(|| OakError::Config("could not find the home directory".to_string()))
}

/// The key `oak key use` picked.
fn saved_key() -> Result<Option<PathBuf>> {
    let path = setting_path()?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(OakError::Config(format!(
                "could not read {}: {error}",
                path.display()
            )))
        }
    };
    serde_json::from_str::<Setting>(&text)
        .map(|setting| setting.key)
        .map_err(|error| {
            OakError::Config(format!(
                "{} is unreadable ({error}); run `oak key use PATH` or `oak key use --off`",
                path.display()
            ))
        })
}

/// Sign with `key` from now on, or with nothing.
pub fn save_key(key: Option<&Path>) -> Result<()> {
    let path = setting_path()?;
    if key.is_none() && !path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let setting = Setting {
        key: key.map(Path::to_path_buf),
    };
    let text =
        serde_json::to_string_pretty(&setting).map_err(|e| OakError::Config(e.to_string()))?;
    crate::atomic_file::write_atomic_private(&path, text + "\n")
}

/// The key pushes are signed with: `OAK_SIGNING_KEY`, then `oak key use`.
pub fn signing_key() -> Result<Option<(PathBuf, KeySource)>> {
    if let Some(value) = std::env::var_os("OAK_SIGNING_KEY").filter(|value| !value.is_empty()) {
        if value == "off" {
            return Ok(None);
        }
        return Ok(Some((expand(Path::new(&value))?, KeySource::Environment)));
    }
    Ok(saved_key()?.map(|key| (key, KeySource::Setting)))
}

/// `path` made absolute, with a leading `~/` expanded.
pub fn expand(path: &Path) -> Result<PathBuf> {
    let path = match path.strip_prefix("~") {
        Ok(rest) => dirs::home_dir()
            .ok_or_else(|| OakError::Config("could not find the home directory".to_string()))?
            .join(rest),
        Err(_) => path.to_path_buf(),
    };
    Ok(std::path::absolute(path)?)
}

/// The public half of the key at `path`: the file itself when it is a `.pub`
/// file, else the `.pub` file beside it.
pub fn read_public_key(path: &Path) -> Result<oak_core::ssh_signature::SshPublicKey> {
    let public = if path.extension().is_some_and(|ext| ext == "pub") {
        path.to_path_buf()
    } else {
        let mut name = path.as_os_str().to_owned();
        name.push(".pub");
        PathBuf::from(name)
    };
    let text = std::fs::read_to_string(&public).map_err(|error| {
        OakError::InvalidArgument(format!(
            "could not read the public key {}: {error}",
            public.display()
        ))
    })?;
    oak_core::ssh_signature::SshPublicKey::parse(text.trim())
        .map_err(|error| OakError::InvalidArgument(format!("{}: {error}", public.display())))
}

/// Sign this user's commits among the outgoing `wire` (the same commits, in
/// the same order), when a signing key is set.
pub fn sign_outgoing(commits: &[Commit], wire: &mut [CommitData]) -> Result<()> {
    let Some((key, _)) = signing_key()? else {
        return Ok(());
    };
    let author = super::commit::get_author();
    let own: Vec<usize> = (0..commits.len())
        .filter(|index| commits[*index].author == author)
        .collect();
    if own.is_empty() {
        return Ok(());
    }
    output::vlog(&format!(
        "push: signing {} commit(s) with {}",
        own.len(),
        key.display()
    ));
    for batch in own.chunks(SIGN_BATCH) {
        let signatures = sign(
            &key,
            &batch.iter().map(|i| &commits[*i]).collect::<Vec<_>>(),
        )?;
        for (index, signature) in batch.iter().zip(signatures) {
            wire[*index].signature = Some(signature);
        }
    }
    Ok(())
}

/// Sign each commit with `ssh-keygen`, and check what it wrote before
/// sending it.
fn sign(key: &Path, commits: &[&Commit]) -> Result<Vec<String>> {
    let failed = |why: String| {
        OakError::Config(format!(
            "could not sign with {}: {why}. Nothing was pushed. Change the key with `oak key use`, \
             or push unsigned with OAK_SIGNING_KEY=off",
            key.display()
        ))
    };
    let dir = tempfile::tempdir()?;
    let mut files = Vec::with_capacity(commits.len());
    for (index, commit) in commits.iter().enumerate() {
        let file = dir.path().join(format!("{index}"));
        std::fs::write(&file, commit_signature::statement(commit))?;
        files.push(file);
    }
    // ssh-keygen asks for a passphrase or a touch on the terminal itself.
    let status = Command::new("ssh-keygen")
        .args(["-q", "-Y", "sign", "-n", commit_signature::COMMIT_NAMESPACE])
        .arg("-f")
        .arg(key)
        .args(&files)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .map_err(|error| failed(format!("could not run ssh-keygen: {error}")))?;
    if !status.success() {
        return Err(failed(format!("ssh-keygen failed ({status})")));
    }
    commits
        .iter()
        .zip(&files)
        .map(|(commit, file)| {
            let signature = std::fs::read_to_string(file.with_extension("sig"))
                .map_err(|error| failed(format!("ssh-keygen wrote no signature: {error}")))?;
            commit_signature::verify(commit, &signature)
                .map_err(|error| failed(error.to_string()))?;
            Ok(signature)
        })
        .collect()
}

/// The error for a push refused because the repo requires signatures.
pub fn required() -> OakError {
    OakError::InvalidArgument(
        "this repository only takes signed commits: every pushed commit needs a signature by a \
         key registered to its author, or to whoever is pushing. Register a key with `oak key add \
         PATH`, sign with it (`oak key use PATH`), and push again"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn ssh_keygen_signatures_verify() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("id");
        for (kind, extra) in [("ed25519", None), ("ecdsa", Some("256"))] {
            let key = key.with_extension(kind);
            let mut keygen = Command::new("ssh-keygen");
            keygen.args(["-q", "-t", kind, "-N", "", "-f"]).arg(&key);
            if let Some(bits) = extra {
                keygen.args(["-b", bits]);
            }
            assert!(keygen.status().unwrap().success());
            let commits: Vec<Commit> = ["one", "two"]
                .map(|branch| {
                    Commit::new(
                        branch.to_string(),
                        None,
                        None,
                        oak_core::hash::hash_string("tree"),
                        "ana".to_string(),
                        None,
                        Vec::new(),
                    )
                    .unwrap()
                })
                .to_vec();
            let signatures = sign(&key, &commits.iter().collect::<Vec<_>>()).unwrap();
            let public = read_public_key(&key).unwrap();
            for (commit, signature) in commits.iter().zip(&signatures) {
                let signer = commit_signature::verify(commit, signature).unwrap();
                assert_eq!(signer.fingerprint(), public.fingerprint());
            }
            assert!(commit_signature::verify(&commits[0], &signatures[1]).is_err());
        }
        let missing = sign(&dir.path().join("none"), &[]);
        assert!(missing.is_err());
    }
}
