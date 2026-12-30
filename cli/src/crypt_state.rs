//! What this machine and this checkout know about encrypted paths: the device
//! identity, the paths and key lists the server lists, and the notes in
//! descriptions. The encryption itself is `oak_core::crypt`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oak_core::crypt::device::DeviceIdentity;
use oak_core::crypt::identity::KeyFile;
use oak_core::crypt::keylist::{KeyList, SignedEntry};
use oak_core::crypt::keyring::Keyring;
use oak_core::crypt::notes::{self, SealedNote};
use oak_core::crypt::{EncryptedPath, EncryptedPaths, PathState, WorktreeCodec};
use oak_core::{FileChange, Hash, MetadataKey, OakError, Repository, Result, Tree, TreeEntryKind};
use serde::{Deserialize, Serialize};

use crate::commands::access::RepoTarget;
use crate::output;

/// Let repositories opened from here on use this machine's keys.
pub fn install() {
    oak_core::crypt::set_codec_provider(codec);
    oak_core::crypt::identity::set_prompts(oak_core::crypt::identity::Prompts {
        show: output::diagnostic,
        secret: |description| {
            if !output::can_prompt() {
                return None;
            }
            dialoguer::Password::new()
                .with_prompt(description)
                .interact()
                .ok()
        },
    });
}

fn codec(state: &EncryptedPaths) -> Result<Option<Arc<dyn WorktreeCodec>>> {
    let device = device()?;
    let codec: Arc<dyn WorktreeCodec> =
        Arc::new(Keyring::open(state, device.as_ref(), &key_files()?)?);
    *SHOWN.write().unwrap_or_else(|p| p.into_inner()) = Some(codec.clone());
    Ok(Some(codec))
}

/// The codec of the repository this process works in, for marking paths
/// where output is made. A command works in one repository.
static SHOWN: std::sync::RwLock<Option<Arc<dyn WorktreeCodec>>> = std::sync::RwLock::new(None);

/// Whether `path` is in an encrypted path, for output.
pub fn is_encrypted(path: &str) -> bool {
    SHOWN
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .is_some_and(|codec| codec.covering(path).is_some())
}

/// ` (encrypted)` after a path that is, for human output.
pub fn mark(path: &str) -> &'static str {
    if is_encrypted(path) {
        " (encrypted)"
    } else {
        ""
    }
}

/// Where the device identity is kept: `~/.config/oak/device/`.
pub fn device_dir() -> Result<PathBuf> {
    crate::config_dir::path("device")
        .ok_or_else(|| OakError::Config("the home directory can't be found".to_string()))
}

/// The identity an agent is given, as [`DeviceIdentity::to_token`] writes it.
pub const DEVICE_KEY_ENV: &str = "OAK_DEVICE_KEY";
/// A file holding one.
pub const DEVICE_KEY_FILE_ENV: &str = "OAK_DEVICE_KEY_FILE";

/// This machine's device identity, if it has one: the environment's before
/// the stored one.
pub fn device() -> Result<Option<DeviceIdentity>> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    if let Some(token) = set(DEVICE_KEY_ENV) {
        return DeviceIdentity::from_token(&token).map(Some);
    }
    if let Some(file) = set(DEVICE_KEY_FILE_ENV) {
        return read_device_file(Path::new(&file)).map(Some);
    }
    match device_dir() {
        Ok(dir) => DeviceIdentity::load(&dir),
        Err(_) => Ok(None),
    }
}

/// Whether [`device`] comes from the environment rather than the stored one.
pub fn device_from_env() -> bool {
    [DEVICE_KEY_ENV, DEVICE_KEY_FILE_ENV]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|v| !v.trim().is_empty()))
}

/// The identity in a file `oak device new` wrote.
pub fn read_device_file(file: &Path) -> Result<DeviceIdentity> {
    let token = std::fs::read_to_string(file)
        .map(zeroize::Zeroizing::new)
        .map_err(|e| OakError::Config(format!("{}: {e}", file.display())))?;
    DeviceIdentity::from_token(&token)
}

/// Key files this machine also opens keys with (`oak device use`).
pub fn key_files() -> Result<Vec<KeyFile>> {
    let Ok(dir) = device_dir() else {
        return Ok(Vec::new());
    };
    match std::fs::read_to_string(dir.join(KEY_FILES)) {
        Ok(text) => Ok(serde_json::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

const KEY_FILES: &str = "keys.json";

pub fn store_key_files(files: &[KeyFile]) -> Result<()> {
    let dir = device_dir()?;
    crate::config_dir::ensure_dir(&dir)?;
    std::fs::write(dir.join(KEY_FILES), serde_json::to_string_pretty(files)?)?;
    Ok(())
}

/// The checkout's encrypted paths, sorted. Empty for a repository without
/// any.
pub fn paths(repo: &dyn Repository) -> Result<Vec<PathState>> {
    Ok(repo.codec()?.map(|c| c.paths()).unwrap_or_default())
}

/// What the checkout has stored, with key lists.
pub fn stored(repo: &dyn Repository) -> Result<EncryptedPaths> {
    match repo.get_metadata(MetadataKey::EncryptedPaths)? {
        Some(text) if !text.is_empty() => EncryptedPaths::parse(&text),
        _ => Ok(EncryptedPaths::default()),
    }
}

/// One encrypted path as `--json` output carries it, beside a path or in a
/// list.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EncryptedPathJson {
    pub path: String,
    pub encrypted: bool,
    pub unlocked: bool,
    pub key_version: u32,
    pub key_holders: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_group: Option<String>,
}

impl From<&PathState> for EncryptedPathJson {
    fn from(state: &PathState) -> Self {
        EncryptedPathJson {
            path: state.path.clone(),
            encrypted: true,
            unlocked: state.unlocked,
            key_version: state.key_version,
            key_holders: state.key_holders,
            owner_group: state.owner_group.clone(),
        }
    }
}

pub fn paths_json(repo: &dyn Repository) -> Vec<EncryptedPathJson> {
    paths(repo)
        .unwrap_or_default()
        .iter()
        .map(EncryptedPathJson::from)
        .collect()
}

/// `secrets (encrypted, unlocked, key 2)`.
pub fn describe_path(state: &PathState) -> String {
    let mut text = format!(
        "{} (encrypted, {}, key {})",
        state.path,
        if state.unlocked { "unlocked" } else { "locked" },
        state.key_version
    );
    if !state.unlocked {
        text.push_str(&format!(
            ". Ask someone who holds its key to run `oak crypt grant {}`",
            output::shell_quote(&state.path)
        ));
    } else if state.key_holders == 1 {
        text.push_str(
            ". You are its only key holder: if this key is lost, so are the files. \
             Grant a second person, or add a recovery key",
        );
    }
    text
}

/// How many of `changes` leave an encrypted blob behind.
pub fn encrypted_count(repo: &dyn Repository, changes: &[FileChange]) -> usize {
    match repo.codec() {
        Ok(Some(codec)) => changes
            .iter()
            .filter(|c| c.new_blob_hash.is_some() && codec.covering(&c.path).is_some())
            .count(),
        _ => 0,
    }
}

/// How many files `commits` leave encrypted, counting each path once.
pub fn encrypted_files(repo: &dyn Repository, commits: &[oak_core::Commit]) -> usize {
    let Ok(Some(codec)) = repo.codec() else {
        return 0;
    };
    commits
        .iter()
        .flat_map(|commit| &commit.files)
        .filter(|c| c.new_blob_hash.is_some() && codec.covering(&c.path).is_some())
        .map(|c| c.path.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len()
}

// ---------------------------------------------------------------------------
// What the server lists
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ListResponse {
    paths: Vec<Listed>,
}

/// One encrypted path as the server lists it.
#[derive(Debug, Clone, Deserialize)]
pub struct Listed {
    /// Its rule.
    pub id: i64,
    #[serde(flatten)]
    pub path: EncryptedPath,
    /// Devices of people who may read the path and don't hold its key.
    #[serde(default)]
    pub waiting: Vec<Waiting>,
    /// Holders of the key who should not: their device was removed, or they
    /// may no longer read the path.
    #[serde(default)]
    pub stale: Vec<Stale>,
    /// Key holders grant waiting readers without asking.
    #[serde(default)]
    pub automatic_grants: bool,
    /// The organization's recovery key, when the path's list lacks it.
    #[serde(default)]
    pub missing_recovery: Option<Recovery>,
    /// Key holders whose device has a post-quantum key the list lacks.
    #[serde(default)]
    pub upgrades: Vec<Upgrade>,
}

/// A key holder's newer, post-quantum key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Upgrade {
    pub fingerprint: String,
    pub pq: String,
    pub pq_signature: String,
}

/// An organization's recovery key: a device key kept offline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Recovery {
    pub name: String,
    pub ed25519: String,
    pub x25519: String,
    /// Its post-quantum age recipient and the device's signature over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq_signature: Option<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Waiting {
    pub user: String,
    pub name: String,
    pub ed25519: String,
    pub x25519: String,
    /// Its post-quantum age recipient and the device's signature over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq_signature: Option<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stale {
    pub fingerprint: String,
    #[serde(default)]
    pub user: Option<String>,
    pub name: String,
    /// `device_removed` or `cannot_read`.
    pub reason: String,
}

impl Stale {
    pub fn describe(&self) -> &'static str {
        match self.reason.as_str() {
            "device_removed" => "its device was removed",
            _ => "may no longer read it",
        }
    }
}

/// The encrypted paths the server lists for us, with their rule ids dropped.
pub async fn fetch(target: &RepoTarget) -> Result<Vec<EncryptedPath>> {
    Ok(fetch_listed(target)
        .await?
        .into_iter()
        .map(|listed| listed.path)
        .collect())
}

/// The encrypted paths the server lists for us. Empty from a server without
/// them.
pub async fn fetch_listed(target: &RepoTarget) -> Result<Vec<Listed>> {
    let response = target
        .request(
            reqwest::Method::GET,
            target.url("encrypted-paths"),
            std::time::Duration::from_secs(60),
        )
        .send()
        .await
        .map_err(|e| OakError::Http(format!("reading encrypted paths: {e}")))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    response
        .json::<ListResponse>()
        .await
        .map(|list| list.paths)
        .map_err(|_| OakError::Server("invalid encrypted paths response".to_string()))
}

/// The paths in `listed` whose key this machine doesn't hold. Their lists are
/// verified, not stored.
pub fn locked(listed: &[EncryptedPath]) -> Result<Vec<String>> {
    let mut ids: Vec<String> = key_files()?.iter().map(KeyFile::id).collect();
    ids.extend(device()?.map(|d| d.fingerprint()));
    let mut out = Vec::new();
    for path in listed {
        let list = KeyList::verify(&path.key_list)?;
        if !ids.iter().any(|id| list.holders.contains_key(id)) {
            out.push(path.path.clone());
        }
    }
    Ok(out)
}

/// Bring the checkout up to what the server says, when its `version` (from a
/// pull or repository answer) differs from what is stored. Returns whether
/// anything changed.
///
/// A path the server stops listing stays encrypted here: otherwise a server
/// could turn encryption off by leaving a path out.
pub async fn refresh(
    repo: &dyn Repository,
    target: &RepoTarget,
    version: Option<&str>,
    when_locked: WhenLocked,
) -> Result<bool> {
    let held = stored(repo)?;
    if version.is_none() || held.version().as_deref() == version {
        return Ok(false);
    }
    let listed = fetch(target).await?;
    if when_locked != WhenLocked::Store {
        // A path this machine can't open has to leave the checkout before the
        // checkout knows it as encrypted: nothing here could name its files.
        if let Some(path) = locked_here(repo, &listed)?.into_iter().next() {
            return match when_locked {
                WhenLocked::Skip => Ok(false),
                _ => Err(OakError::EncryptedPathLocked { path }),
            };
        }
    }
    store(repo, listed)
}

/// What [`refresh`] does about a path whose key isn't held and which the
/// checkout holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenLocked {
    /// Record it: the checkout is being made without it.
    Store,
    /// Stop.
    Refuse,
    /// Leave everything as it was.
    Skip,
}

/// The locked paths in `listed` that this checkout's view doesn't leave out.
pub fn locked_here(repo: &dyn Repository, listed: &[EncryptedPath]) -> Result<Vec<String>> {
    let view = crate::http::view_of_checkout(repo)
        .and_then(|view| oak_core::ViewSpec::parse(&view.spec).ok());
    Ok(locked(listed)?
        .into_iter()
        .filter(|path| view.as_ref().is_none_or(|view| view.includes_file(path)))
        .collect())
}

/// Store a listing after checking it only ever moves forward.
pub fn store(repo: &dyn Repository, listed: Vec<EncryptedPath>) -> Result<bool> {
    let held = stored(repo)?;
    let mut seen = Seen::load();
    let mut next: BTreeMap<String, EncryptedPath> = BTreeMap::new();
    for path in listed {
        oak_core::validate_tree_path(&path.path)?;
        let list = KeyList::verify(&path.key_list)?;
        if list.path != path.path || list.folder.to_hex() != path.folder_id {
            return Err(refused(&path.path, "its key list is for another path"));
        }
        if let Some(old) = held.paths.iter().find(|p| p.path == path.path) {
            if old.folder_id != path.folder_id {
                return Err(refused(
                    &path.path,
                    "the server lists another key for it than this checkout knows",
                ));
            }
            if !path.key_list.starts_with(&old.key_list) {
                return Err(refused(
                    &path.path,
                    "the server's key list is older than, or differs from, the one seen here",
                ));
            }
        }
        seen.check(&path.path, &list)?;
        next.insert(path.path.clone(), path);
    }
    for old in &held.paths {
        if !next.contains_key(&old.path) {
            next.insert(old.path.clone(), old.clone());
        }
    }
    check_apart(next.keys().map(String::as_str))?;
    let next = EncryptedPaths {
        paths: next.into_values().collect(),
    };
    if next == held {
        return Ok(false);
    }
    // Opens it before it is stored, so a checkout never holds a state that
    // fails every command.
    Keyring::open(&next, device()?.as_ref(), &key_files()?)?;
    seen.save();
    repo.set_metadata(MetadataKey::EncryptedPaths, &serde_json::to_string(&next)?)?;
    Ok(true)
}

/// No encrypted path holds another: a file is encrypted with the key of the
/// deepest one, so a server that could list one inside a path you use would
/// choose the key its files are encrypted with.
fn check_apart<'a>(paths: impl Iterator<Item = &'a str>) -> Result<()> {
    let paths: Vec<&str> = paths.collect();
    for path in &paths {
        let outer = paths
            .iter()
            .find(|outer| *outer != path && oak_core::crypt::covers(outer, path));
        if let Some(outer) = outer {
            return Err(refused(
                path,
                &format!(
                    "the server lists it as encrypted with a key of its own, but it is inside \
                     {outer}, which this checkout knows as encrypted. If {outer} stopped being \
                     one encrypted path, clone the repository again"
                ),
            ));
        }
    }
    Ok(())
}

/// Check that the server lists the encrypted path just made here with the key
/// made here. One it put in its place would open to the server too.
pub fn check_created(
    listed: &[Listed],
    path: &str,
    folder: &str,
    first: &SignedEntry,
) -> Result<()> {
    let same = listed.iter().any(|l| {
        l.path.path == path && l.path.folder_id == folder && l.path.key_list.first() == Some(first)
    });
    if same {
        Ok(())
    } else {
        Err(refused(
            path,
            "the server does not list it with the key this machine just made",
        ))
    }
}

fn refused(path: &str, why: &str) -> OakError {
    OakError::EncryptedPath(format!("{path}: {why}. Nothing was changed"))
}

/// The last entry of each key list this machine saw, across checkouts, so a
/// fresh clone can't be handed an old list either.
#[derive(Default, Serialize, Deserialize)]
struct Seen {
    #[serde(default)]
    lists: BTreeMap<String, SeenList>,
}

#[derive(Serialize, Deserialize)]
struct SeenList {
    seq: u64,
    head: String,
}

impl Seen {
    fn file() -> Option<PathBuf> {
        crate::config_dir::path("encrypted-paths.json")
    }

    fn load() -> Seen {
        Self::file()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn check(&mut self, path: &str, list: &KeyList) -> Result<()> {
        let folder = list.folder.to_hex();
        if let Some(seen) = self.lists.get(&folder) {
            let same = usize::try_from(seen.seq)
                .ok()
                .and_then(|seq| list.history.get(seq))
                == Some(&seen.head);
            if !same {
                return Err(refused(
                    path,
                    "the server's key list is older than, or differs from, one seen on this \
                     machine",
                ));
            }
        }
        self.lists.insert(
            folder,
            SeenList {
                seq: list.seq,
                head: list.head.clone(),
            },
        );
        Ok(())
    }

    /// Best effort: without it the checkout's own copy still holds the line.
    fn save(&self) {
        let Some(file) = Self::file() else { return };
        if let Some(dir) = file.parent() {
            if crate::config_dir::ensure_dir(dir).is_err() {
                return;
            }
        }
        if let Ok(text) = serde_json::to_string(self) {
            let _ = crate::atomic_file::write_atomic_private(&file, text);
        }
    }
}

/// One line per encrypted path, after a clone or a pull that learned of it.
pub fn announce(repo: &dyn Repository) {
    for state in paths(repo).unwrap_or_default() {
        if state.unlocked {
            output::info(&format!(
                "{} is encrypted; its files were decrypted here",
                state.path
            ));
        } else {
            output::warning(&format!(
                "{} is encrypted and locked, so it was left out. Ask someone who holds its key \
                 to run `oak crypt grant {}`",
                state.path,
                output::shell_quote(&state.path)
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Commits and pushes
// ---------------------------------------------------------------------------

/// Files `changes` would take out of an encrypted path and store in
/// plaintext: renames across its edge, and new files with the content of one
/// that was deleted inside.
pub fn leaving(repo: &dyn Repository, changes: &[FileChange]) -> Result<Vec<String>> {
    let Some(codec) = repo.codec()? else {
        return Ok(Vec::new());
    };
    let mut out = BTreeSet::new();
    let mut removed: BTreeSet<String> = BTreeSet::new();
    for change in changes {
        let from = change.old_path.as_deref().unwrap_or(&change.path);
        if codec.covering(from).is_none() || codec.covering(&change.path).is_some() {
            if change.change_type == oak_core::ChangeType::Deleted
                && codec.covering(&change.path).is_some()
            {
                if let Some(hash) = &change.old_blob_hash {
                    if let Some((size, mut content)) =
                        repo.worktree_content_reader(&change.path, hash)?
                    {
                        if size > 0 {
                            removed.insert(oak_core::hash_reader(&mut content)?.0 .0);
                        }
                    }
                }
            }
            continue;
        }
        out.insert(change.path.clone());
    }
    if !removed.is_empty() {
        for change in changes {
            if codec.covering(&change.path).is_some() {
                continue;
            }
            if let Some(hash) = &change.new_blob_hash {
                if let Some((_, mut content)) = repo.worktree_content_reader(&change.path, hash)? {
                    if removed.contains(&oak_core::hash_reader(&mut content)?.0 .0) {
                        out.insert(change.path.clone());
                    }
                }
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// Stop before plaintext is sent: a commit made before this checkout knew its
/// path was encrypted holds plain names and contents there. A commit imported
/// from Git lists no files, so its trees are read instead.
pub fn refuse_plain_commits<'a>(
    repo: &dyn Repository,
    commits: impl Iterator<Item = &'a oak_core::Commit>,
) -> Result<()> {
    let Some(codec) = repo.codec()? else {
        return Ok(());
    };
    let encrypted: Vec<String> = paths(repo)?.into_iter().map(|state| state.path).collect();
    for commit in commits {
        if commit.files.is_empty() {
            refuse_plain_trees(repo, std::iter::once(commit), &encrypted)?;
        }
        for change in &commit.files {
            let (Some(state), Some(hash)) = (codec.covering(&change.path), &change.new_blob_hash)
            else {
                continue;
            };
            if is_plain(repo, &state.path, &change.path, hash)? {
                return Err(OakError::EncryptedPath(format!(
                    "commit {} holds {} in plaintext, from before this checkout knew {} is \
                     encrypted. Nothing was sent. Move the file aside, start a new branch with \
                     `oak switch -c --clean`, move it back and commit again",
                    commit.hash.short(),
                    change.path,
                    state.path
                )));
            }
        }
    }
    Ok(())
}

/// Refuse `commits` that put a plaintext file under one of the `encrypted`
/// paths, by what their trees hold there that their first parent's don't.
///
/// A tree that isn't stored here is taken as empty: an object that isn't
/// local can't be sent from here, and the server checks what it holds.
pub fn refuse_plain_trees<'a>(
    repo: &dyn Repository,
    commits: impl Iterator<Item = &'a oak_core::Commit>,
    encrypted: &[String],
) -> Result<()> {
    if encrypted.is_empty() {
        return Ok(());
    }
    let mut fetch = |hash: &Hash| -> Result<Tree> {
        Ok(repo.get_tree(hash)?.unwrap_or_else(|| Tree {
            hash: hash.clone(),
            entries: Vec::new(),
        }))
    };
    for commit in commits {
        let parent = match &commit.parent_hash {
            Some(hash) => repo.get_commit_links(hash)?.map(|c| c.manifest_hash),
            None => None,
        };
        for path in encrypted {
            let Some(new) = oak_core::resolve_path(&commit.manifest_hash, path, &mut fetch)? else {
                continue;
            };
            let old = match &parent {
                Some(root) => oak_core::resolve_path(root, path, &mut fetch)?,
                None => None,
            };
            if old.as_ref().is_some_and(|old| old.hash == new.hash) {
                continue;
            }
            let files = if new.kind == TreeEntryKind::Tree {
                let old = old.filter(|old| old.kind == TreeEntryKind::Tree);
                oak_core::diff_tree_entries(
                    old.as_ref().map(|old| &old.hash),
                    Some(&new.hash),
                    &mut fetch,
                )?
                .1
                .into_iter()
                .map(|file| (format!("{path}/{}", file.path), file.blob_hash))
                .collect()
            } else {
                vec![(path.clone(), new.hash)]
            };
            for (file, hash) in files {
                if is_plain(repo, path, &file, &hash)? {
                    return Err(OakError::EncryptedPath(format!(
                        "commit {} holds {file} in plaintext, and {path} is an encrypted path. \
                         Nothing of it was sent. Leave {path} out of the imported history, or \
                         import into a repository where it isn't encrypted",
                        commit.hash.short()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Whether `file`, at or under the encrypted path `encrypted`, has a plain
/// name or plain content.
fn is_plain(repo: &dyn Repository, encrypted: &str, file: &str, hash: &Hash) -> Result<bool> {
    let below = file[encrypted.len()..].trim_start_matches('/');
    let plain_name = !below.is_empty() && !below.split('/').all(oak_core::crypt::is_encrypted_name);
    Ok(plain_name
        || repo
            .get_blob(hash)?
            .is_some_and(|blob| oak_core::crypt::BlobHeader::parse(&blob.content).is_none()))
}

// ---------------------------------------------------------------------------
// Descriptions
// ---------------------------------------------------------------------------

/// What a branch changes, from its own commits and the working tree.
#[derive(Debug, Default)]
pub struct Touched {
    /// Encrypted path → whether it is a single file.
    pub encrypted: BTreeMap<String, bool>,
    pub plain: bool,
}

pub fn touched(repo: &dyn Repository, work_tree: &Path, branch: &str) -> Result<Touched> {
    let mut out = Touched::default();
    let Some(codec) = repo.codec()? else {
        return Ok(out);
    };
    let mut count = |path: &str| match codec.covering(path) {
        Some(state) => {
            *out.encrypted.entry(state.path.clone()).or_default() |= state.path == path;
        }
        None => out.plain = true,
    };
    for commit in repo.get_commits_for_branch(branch)? {
        // A merge of main brings main's changes, not the branch's.
        if commit.merge_parent_hash.is_some() {
            continue;
        }
        for change in &commit.files {
            count(&change.path);
            change.old_path.as_deref().into_iter().for_each(&mut count);
        }
    }
    let (changes, _, _) = crate::commands::commit::compute_changes(repo, work_tree)?;
    for change in &changes {
        count(&change.path);
        change.old_path.as_deref().into_iter().for_each(&mut count);
    }
    Ok(out)
}

fn keyring(repo: &dyn Repository) -> Result<Arc<dyn WorktreeCodec>> {
    repo.codec()?.ok_or_else(|| {
        OakError::InvalidArgument("this repository has no encrypted paths".to_string())
    })
}

fn as_keyring(codec: &Arc<dyn WorktreeCodec>) -> Result<&Keyring> {
    codec
        .as_any()
        .downcast_ref::<Keyring>()
        .ok_or_else(|| OakError::EncryptedPath("no keys are available".to_string()))
}

/// The stored form of a description `text` for `branch`. A branch that
/// changes only one encrypted path keeps the whole text as that path's note;
/// otherwise `text` is public and the notes set before stay.
pub fn seal_description(
    repo: &dyn Repository,
    work_tree: &Path,
    branch: &str,
    text: &str,
) -> Result<String> {
    if repo.codec()?.is_none() {
        return Ok(text.to_string());
    }
    let current = repo
        .get_branch(branch)?
        .and_then(|b| b.description)
        .unwrap_or_default();
    let (_, held) = notes::split(&current);
    let touched = touched(repo, work_tree, branch)?;
    match (touched.encrypted.len(), touched.plain) {
        (0, _) => Ok(notes::join(text, &held)),
        (1, false) => {
            let (path, is_file) = touched.encrypted.iter().next().expect("one path");
            let codec = keyring(repo)?;
            let note = as_keyring(&codec)?.seal_note(path, text)?;
            Ok(notes::join(
                &notes::generated_public_text(path, *is_file),
                &replace_note(held, note),
            ))
        }
        _ => {
            output::warning(
                "This description is readable on the server. Put what only key holders should \
                 read in a note: `oak desc --private PATH \"...\"`",
            );
            Ok(notes::join(text, &held))
        }
    }
}

/// The stored form of `branch`'s description with the note for `path` set to
/// `text`. The public text stays.
pub fn set_note(repo: &dyn Repository, branch: &str, path: &str, text: &str) -> Result<String> {
    let path = path.trim_matches('/');
    let codec = keyring(repo)?;
    let state = codec
        .covering(path)
        .ok_or_else(|| OakError::InvalidArgument(format!("{path} is not in an encrypted path")))?;
    let note = as_keyring(&codec)?.seal_note(&state.path, text)?;
    let current = repo
        .get_branch(branch)?
        .and_then(|b| b.description)
        .unwrap_or_default();
    let (public, held) = notes::split(&current);
    let public = if public.trim().is_empty() {
        notes::generated_public_text(&state.path, false)
    } else {
        public
    };
    Ok(notes::join(&public, &replace_note(held, note)))
}

fn replace_note(mut held: Vec<SealedNote>, note: SealedNote) -> Vec<SealedNote> {
    let folder = note.header().map(|h| h.folder);
    held.retain(|n| n.header().map(|h| h.folder) != folder);
    held.push(note);
    held
}

/// `addition` appended to a stored description: to its only note when the
/// whole text is one, and to the public text otherwise.
pub fn append_description(repo: &dyn Repository, stored: &str, addition: &str) -> Result<String> {
    let (public, held) = notes::split(stored);
    if let ([note], Some(codec)) = (held.as_slice(), repo.codec()?) {
        if notes::is_generated_public_text(&public) {
            if let (Some(path), Some(text)) = as_keyring(&codec)?.open_note(note)? {
                let sealed =
                    as_keyring(&codec)?.seal_note(&path, &format!("{text}\n\n{addition}"))?;
                return Ok(notes::join(&public, &[sealed]));
            }
        }
    }
    Ok(notes::join(&format!("{public}\n\n{addition}"), &held))
}

/// A stored description or commit message as its reader sees it: the public
/// text, then each note decrypted, or a line saying there is one.
pub fn readable_message(repo: &dyn Repository, stored: &str) -> String {
    let (public, held) = notes::split(stored);
    if held.is_empty() {
        return stored.to_string();
    }
    let codec = repo.codec().ok().flatten();
    if let ([note], true) = (held.as_slice(), notes::is_generated_public_text(&public)) {
        let opened = codec
            .as_ref()
            .and_then(|c| as_keyring(c).ok())
            .and_then(|ring| ring.open_note(note).ok());
        if let Some((_, Some(text))) = opened {
            return format!("{text}\n\n{public}");
        }
    }
    let mut out = public;
    for note in &held {
        let opened = codec
            .as_ref()
            .and_then(|c| as_keyring(c).ok())
            .and_then(|ring| ring.open_note(note).ok());
        let text = match opened {
            Some((Some(path), Some(text))) => format!("Encrypted note ({path}):\n{text}"),
            Some((Some(path), None)) => format!("Encrypted note ({path}), locked"),
            _ => "Encrypted note".to_string(),
        };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&text);
    }
    out
}

/// A commit as its reader sees it: plaintext paths and a decrypted message.
pub fn readable_commit(repo: &dyn Repository, commit: &mut oak_core::Commit) -> Result<()> {
    if repo.codec()?.is_some() {
        commit.files = repo.decode_changes(std::mem::take(&mut commit.files))?;
    }
    commit.message = readable(repo, commit.message.take());
    Ok(())
}

/// [`readable_message`] for an optional text.
pub fn readable(repo: &dyn Repository, stored: Option<String>) -> Option<String> {
    stored.map(|text| readable_message(repo, &text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oak_core::crypt::keyring;

    #[test]
    fn an_encrypted_path_inside_another_is_refused() {
        assert!(check_apart(["secrets", "secrets2", "app/keys"].into_iter()).is_ok());
        let error = check_apart(["app/keys", "secrets", "secrets/prod"].into_iter()).unwrap_err();
        assert!(error.to_string().contains("secrets/prod"), "{error}");
    }

    #[test]
    fn a_new_path_must_be_listed_with_the_key_made_here() {
        let mine = DeviceIdentity::generate("mine").unwrap();
        let theirs = DeviceIdentity::generate("server").unwrap();
        let (folder, entry) = keyring::create("secrets", &mine, None).unwrap();
        let (other_folder, other) = keyring::create("secrets", &theirs, None).unwrap();
        let listed = |folder: &str, entry: &SignedEntry| -> Vec<Listed> {
            vec![serde_json::from_value(serde_json::json!({
                "id": 1, "path": "secrets", "folder_id": folder, "key_list": [entry],
            }))
            .unwrap()]
        };
        let (folder, other_folder) = (folder.to_hex(), other_folder.to_hex());
        let check = |listed: &[Listed]| check_created(listed, "secrets", &folder, &entry);
        check(&listed(&folder, &entry)).unwrap();
        assert!(check(&listed(&other_folder, &other)).is_err());
        assert!(check(&listed(&folder, &other)).is_err());
        assert!(check(&[]).is_err());
    }
}
