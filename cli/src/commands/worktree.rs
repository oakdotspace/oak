//! `oak worktree add|list|remove|prune` — parallel checkouts of one repository.
//!
//! A worktree is an ordinary, independent checkout made from one you already
//! have. Its `.oak/oak.db` is a copy of the source's, reflinked where the
//! file system can (APFS, btrfs, XFS), so making one is instant and costs
//! almost no disk. The ordinary branch creation then runs inside it.
//!
//! Two alternatives were considered and rejected:
//!
//! - **One object store shared between checkouts**, as git does. That means
//!   splitting per-checkout state out of `oak.db` and teaching every command
//!   which half it reads. A reflinked copy saves almost as much disk, and a
//!   worktree can never corrupt its source.
//! - **One build folder shared by all worktrees** (`CARGO_TARGET_DIR`).
//!   Parallel builds queue on cargo's lock and evict each other's artifacts
//!   as branches diverge. A reflinked copy per worktree costs disk only for
//!   what each one rebuilds.
//!
//! Checkouts are recorded in `~/.config/oak/worktrees.json`. That registry
//! is what lets `add --branch` and `oak switch` refuse a branch another
//! checkout of the same repository has checked out, and what `list`,
//! `remove` and `prune` read.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use oak_core::{Hash, MetadataKey, OakError, Repository, Result, StatCacheEntry};
use serde::{Deserialize, Serialize};

use crate::output;
use crate::remote_head::RemoteHeadSource;
use crate::resolve::RepoContext;
use crate::workdir_lock::WorkdirLock;

use super::switch::{BranchBase, WorktreePolicy};
use super::unpushed;

pub const SCHEMA_VERSION: u32 = 1;
const REGISTRY_FILE: &str = "worktrees.json";
const REGISTRY_LOCK: &str = "worktrees.lock";

// ---------------------------------------------------------------------------
// Registry

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    checkouts: Vec<Entry>,
    /// Kept apart from `checkouts`, so nothing takes one for a checkout that
    /// can be used or counted on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unfinished: Vec<Unfinished>,
    /// What a newer oak wrote, kept for it. So in each record.
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
    /// The file this was recovered from, when it was damaged. Kept under
    /// another name before it is replaced.
    #[serde(skip)]
    damaged: Option<Vec<u8>>,
}

/// A worktree some command is making, or was when it was killed. Recorded
/// before its folder is created: the record is what keeps two commands from
/// picking the same folder or branch, and what finds the folder later.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Unfinished {
    path: PathBuf,
    repo: String,
    branch: String,
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

/// In an unfinished worktree's `.oak`: locked by the command making it for as
/// long as that runs, so the operating system lets go of it if the command is
/// killed.
const MAKING_FILE: &str = "making";

/// The checkout is a worktree that is still being filled.
pub(crate) fn is_being_made(oak_dir: &Path) -> bool {
    oak_dir.join(MAKING_FILE).exists()
}

impl Unfinished {
    /// Its folder is there: neither about to be made nor deleted since.
    fn exists(&self) -> bool {
        self.path.join(".oak").is_dir()
    }

    /// The command making it is still running.
    fn being_made(&self) -> bool {
        // Shared, so two commands looking at once don't see each other.
        fs::File::open(self.path.join(".oak").join(MAKING_FILE))
            .is_ok_and(|file| matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock)))
    }

    fn remove_command(&self) -> String {
        format!(
            "oak worktree remove --force {}",
            output::shell_quote(&self.path.display().to_string())
        )
    }

    /// Why its folder and branch can't be had.
    fn in_the_way(&self) -> OakError {
        let path = self.path.display();
        OakError::InvalidArgument(if self.being_made() {
            format!(
                "another oak command is making a worktree at {path} for branch '{}'",
                self.branch
            )
        } else {
            format!(
                "{path} is an unfinished worktree for branch '{}': the command making it was interrupted. Delete it with `{}`",
                self.branch,
                self.remove_command()
            )
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    /// Which repository the checkout belongs to: see [`repo_identity`].
    repo: String,
    /// Made by `oak worktree add`, so `oak worktree remove` may delete it.
    #[serde(default)]
    worktree: bool,
    /// For a worktree: the ordinary checkout it was made from, followed
    /// through worktrees made from worktrees. New worktrees go beside it,
    /// and `oak finish` sends the agent back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home: Option<PathBuf>,
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

pub(crate) struct RegistryLock {
    _file: fs::File,
}

fn registry_path() -> Option<PathBuf> {
    crate::config_dir::path(REGISTRY_FILE)
}

pub(crate) fn lock_registry() -> Result<RegistryLock> {
    let dir = crate::config_dir::dir()
        .ok_or_else(|| OakError::Io(std::io::Error::other("no config directory")))?;
    crate::config_dir::ensure_dir(&dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(REGISTRY_LOCK))?;
    file.lock()?;
    Ok(RegistryLock { _file: file })
}

/// The registry, or an error when it is there but can't be read. Whoever is
/// going to save it starts here: saving what couldn't be read as empty would
/// forget every worktree, and with that the one-branch rule and how to remove
/// them.
fn read_registry() -> Result<Registry> {
    let Some(path) = registry_path() else {
        return Ok(Registry::default());
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Registry::default())
        }
        Err(error) => {
            return Err(OakError::Io(std::io::Error::new(
                error.kind(),
                format!(
                    "can't read the list of worktrees, {}: {error}",
                    path.display()
                ),
            )))
        }
    };
    if let Ok(registry) = serde_json::from_slice(&bytes) {
        return Ok(registry);
    }
    let registry = recover_registry(bytes);
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        output::warning(&format!(
            "the list of worktrees, {}, is damaged. Checkouts still readable in it: {}. Delete a worktree that `oak worktree list` no longer shows by hand",
            path.display(),
            registry.checkouts.len(),
        ))
    });
    Ok(registry)
}

/// The registry for a check that must not stop anyone from working: one that
/// can't be read counts as empty, with a warning. Never save this one.
fn load_registry() -> Registry {
    read_registry().unwrap_or_else(|error| {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            output::warning(&format!(
                "{error}. Branches checked out in other worktrees are not checked"
            ))
        });
        Registry::default()
    })
}

/// Every whole record in a damaged registry, such as one cut short.
fn recover_registry(bytes: Vec<u8>) -> Registry {
    let mut registry = Registry::default();
    let text = String::from_utf8_lossy(&bytes);
    let mut rest = &text[..];
    while let Some(start) = rest.find('{') {
        rest = &rest[start..];
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
        let value = values.next().and_then(|value| value.ok());
        let end = values.byte_offset();
        // Every version writes `worktree` for a checkout.
        let found = match value {
            Some(value) if value.get("worktree").is_some() => serde_json::from_value(value)
                .map(|entry: Entry| {
                    if !registry.checkouts.iter().any(|e| e.path == entry.path) {
                        registry.checkouts.push(entry);
                    }
                })
                .is_ok(),
            Some(value) => serde_json::from_value(value)
                .map(|entry| registry.unfinished.push(entry))
                .is_ok(),
            None => false,
        };
        rest = &rest[if found { end } else { 1 }..];
    }
    drop(text);
    registry.damaged = Some(bytes);
    registry
}

fn save_registry(_lock: &RegistryLock, registry: &mut Registry) -> Result<()> {
    let path = registry_path()
        .ok_or_else(|| OakError::Io(std::io::Error::other("no config directory")))?;
    if let Some(damaged) = &registry.damaged {
        let aside = (1u32..)
            .map(|n| path.with_file_name(format!("worktrees.damaged-{n}.json")))
            .find(|aside| aside.symlink_metadata().is_err())
            .expect("a free name");
        crate::atomic_file::write_atomic_private(&aside, damaged)?;
        registry.damaged = None;
        output::warning(&format!(
            "kept the damaged list of worktrees as {}",
            aside.display()
        ));
    }
    let bytes =
        serde_json::to_vec_pretty(registry).map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    // Every command that makes or removes a worktree waits here, one at a
    // time. Ordered is enough: a power loss leaves the old list or the new
    // one, and never a worktree's folder without its record, since the folder
    // is made after it. The databases the records are about aren't flushed
    // through the drive's cache either.
    crate::atomic_file::write_atomic_private_ordered(&path, bytes)
}

fn canonical(path: &Path) -> PathBuf {
    crate::pathutil::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Which repository a checkout belongs to: its remote, owner and name, or —
/// for a repository not linked to a server — the path of the checkout it
/// was first registered from.
fn repo_identity(repo: &dyn Repository, root: &Path) -> String {
    let remote = repo
        .get_metadata(MetadataKey::RemoteUrl)
        .ok()
        .flatten()
        .and_then(|url| super::push::normalize_remote_url(&url));
    let owner = repo.get_metadata(MetadataKey::RepoOwner).ok().flatten();
    let name = repo.get_metadata(MetadataKey::RepoName).ok().flatten();
    match (remote, owner, name) {
        (Some(remote), Some(owner), Some(name)) => format!("{remote}/{owner}/{name}"),
        _ => format!("local:{}", canonical(root).display()),
    }
}

/// The registered identity of the checkout at `root`, else the computed one.
fn identity_for(registry: &Registry, repo: &dyn Repository, root: &Path) -> String {
    let root = canonical(root);
    registry
        .checkouts
        .iter()
        .find(|entry| entry.path == root)
        .map(|entry| entry.repo.clone())
        .unwrap_or_else(|| repo_identity(repo, &root))
}

/// After the unlinked checkout at `root` is linked by its first push, link the
/// repository's other registered checkouts to the same place, so `oak pull`
/// works in the checkout a worktree was made from (and in its other
/// worktrees). One already linked anywhere is left as it is. Best-effort: the
/// push has succeeded, and a checkout missed here is linked by its own push.
pub(crate) fn link_other_checkouts(repo: &dyn Repository, root: &Path) {
    if let Err(error) = try_link_other_checkouts(repo, root) {
        tracing::debug!("couldn't link the other checkouts: {error}");
    }
}

fn try_link_other_checkouts(repo: &dyn Repository, root: &Path) -> Result<()> {
    let root = canonical(root);
    let lock = lock_registry()?;
    let mut registry = read_registry()?;
    let Some(before) = registry
        .checkouts
        .iter()
        .find(|entry| entry.path == root)
        .map(|entry| entry.repo.clone())
    else {
        return Ok(());
    };
    let linked = repo_identity(repo, &root);
    for entry in &mut registry.checkouts {
        if entry.repo != before {
            continue;
        }
        if entry.path != root {
            match link_checkout(repo, &entry.path) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::debug!("couldn't link {}: {error}", entry.path.display());
                    continue;
                }
            }
        }
        entry.repo = linked.clone();
    }
    save_registry(&lock, &mut registry)
}

/// Copy `from`'s link to the checkout at `path`. False when it has a link of
/// its own, or when it is another repository that took over the path an
/// earlier one was registered under: copies share their branches' creation
/// times.
fn link_checkout(from: &dyn Repository, path: &Path) -> Result<bool> {
    let db = path.join(".oak").join("oak.db");
    if !db.is_file() {
        return Ok(false);
    }
    let to = oak_core::SqliteRepository::open(&db)?;
    if to.get_metadata(MetadataKey::RepoOwner)?.is_some() {
        return Ok(false);
    }
    let ours = from.list_branches()?;
    let same_repository = to.list_branches()?.iter().any(|branch| {
        ours.iter()
            .any(|own| own.name == branch.name && own.created_at == branch.created_at)
    });
    if !same_repository {
        return Ok(false);
    }
    let (Some(remote), Some(owner), Some(name)) = (
        from.get_metadata(MetadataKey::RemoteUrl)?,
        from.get_metadata(MetadataKey::RepoOwner)?,
        from.get_metadata(MetadataKey::RepoName)?,
    ) else {
        return Ok(false);
    };
    // `oak pull` in an unlinked checkout saves the server it would have used.
    if to
        .get_metadata(MetadataKey::RemoteUrl)?
        .is_some_and(|theirs| theirs != remote)
    {
        return Ok(false);
    }
    super::credentials::set_repository_remote(&to, &remote)?;
    if let Some(server) = from.get_metadata(MetadataKey::UnchosenServer)? {
        to.set_metadata(MetadataKey::UnchosenServer, &server)?;
    }
    to.set_metadata(MetadataKey::RepoOwner, &owner)?;
    to.set_metadata(MetadataKey::RepoName, &name)?;
    Ok(true)
}

/// The branch checked out at `root`, read straight from its database so a
/// later `oak switch` there is seen. `None` when it can't be read.
fn checked_out_branch(root: &Path) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        root.join(".oak").join("oak.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    conn.query_row(
        "SELECT value FROM metadata WHERE key = 'current_branch'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .filter(|branch| !branch.is_empty())
}

/// The checkout (other than `here`) of the same repository that has
/// `branch` checked out, if any.
pub(crate) fn checked_out_elsewhere(
    repo: &dyn Repository,
    here: &Path,
    branch: &str,
) -> Option<PathBuf> {
    let registry = load_registry();
    if registry.checkouts.is_empty() && registry.unfinished.is_empty() {
        return None;
    }
    let here = canonical(here);
    let identity = identity_for(&registry, repo, &here);
    holder_of(&registry, &identity, &here, branch)
}

/// Every branch [`checked_out_elsewhere`] would find, for a caller with many
/// to ask about: each checkout is opened once.
pub(crate) fn branches_checked_out_elsewhere(
    repo: &dyn Repository,
    here: &Path,
) -> std::collections::HashSet<String> {
    let registry = load_registry();
    if registry.checkouts.is_empty() && registry.unfinished.is_empty() {
        return Default::default();
    }
    let here = canonical(here);
    let identity = identity_for(&registry, repo, &here);
    let unfinished = registry
        .unfinished
        .iter()
        .filter(|entry| entry.repo == identity && entry.path != here && entry.exists())
        .map(|entry| entry.branch.clone());
    let checked_out = registry
        .checkouts
        .iter()
        .filter(|entry| entry.repo == identity && entry.path != here)
        .filter_map(|entry| checked_out_branch(&entry.path));
    unfinished.chain(checked_out).collect()
}

/// The checkout of `identity` (other than `here`) that has `branch`, or is
/// being made for it.
fn holder_of(registry: &Registry, identity: &str, here: &Path, branch: &str) -> Option<PathBuf> {
    let unfinished = registry
        .unfinished
        .iter()
        .find(|entry| {
            entry.repo == identity && entry.path != here && entry.branch == branch && entry.exists()
        })
        .map(|entry| entry.path.clone());
    if unfinished.is_some() {
        return unfinished;
    }
    registry
        .checkouts
        .iter()
        .filter(|entry| entry.repo == identity && entry.path != here)
        .filter(|entry| entry.path.join(".oak").is_dir())
        .find(|entry| checked_out_branch(&entry.path).as_deref() == Some(branch))
        .map(|entry| entry.path.clone())
}

/// Refuse `branch` when another registered checkout of the same repository
/// (not `here`) has it checked out. Best-effort: an unreadable registry or
/// checkout never blocks.
pub(crate) fn ensure_branch_free(repo: &dyn Repository, here: &Path, branch: &str) -> Result<()> {
    match checked_out_elsewhere(repo, here, branch) {
        Some(path) => Err(branch_in_use(branch, &path)),
        None => Ok(()),
    }
}

pub(crate) fn branch_in_use(branch: &str, path: &Path) -> OakError {
    if let Some(entry) = load_registry()
        .unfinished
        .iter()
        .find(|entry| entry.path == path)
    {
        return entry.in_the_way();
    }
    OakError::InvalidArgument(format!(
        "branch '{branch}' is checked out in {}. One branch, one checkout: work there, or pick another branch",
        path.display()
    ))
}

fn register(source: &Path, worktree: &Path, identity: &str) -> Result<()> {
    let lock = lock_registry()?;
    let mut registry = read_registry()?;
    let source = canonical(source);
    let worktree = canonical(worktree);
    registry
        .checkouts
        .retain(|entry| entry.path != worktree && entry.path.join(".oak").is_dir());
    registry
        .unfinished
        .retain(|entry| entry.path != worktree && entry.exists());
    if !registry.checkouts.iter().any(|entry| entry.path == source) {
        registry.checkouts.push(Entry {
            path: source.clone(),
            repo: identity.to_string(),
            worktree: false,
            home: None,
            other: Default::default(),
        });
    }
    let home = home_in(&registry, &source).unwrap_or(source);
    registry.checkouts.push(Entry {
        path: worktree,
        repo: identity.to_string(),
        worktree: true,
        home: Some(home),
        other: Default::default(),
    });
    save_registry(&lock, &mut registry)
}

/// The ordinary checkout the worktree at `root` was made from, when `root`
/// is a registered worktree that recorded it.
fn home_in(registry: &Registry, root: &Path) -> Option<PathBuf> {
    registry
        .checkouts
        .iter()
        .find(|entry| entry.path == root && entry.worktree)
        .and_then(|entry| entry.home.clone())
}

/// The checkout new worktrees of `root` go beside: `root` itself, or, when
/// `root` is a worktree, the ordinary checkout it came from (if still
/// there). Keeps `oak start` run inside a worktree from nesting names.
pub(crate) fn home_checkout(root: &Path) -> PathBuf {
    let root = canonical(root);
    home_in(&load_registry(), &root)
        .filter(|home| home.join(".oak").is_dir())
        .unwrap_or(root)
}

/// Human output after the work in `root` has landed: how to delete the folder,
/// when it is a worktree.
pub(crate) fn suggest_removal(root: &Path) {
    let root = canonical(root);
    if !is_worktree(&root) {
        return;
    }
    if let Some(home) = home_in(&load_registry(), &root).filter(|home| home.join(".oak").is_dir()) {
        output::item(&format!(
            "Done with this worktree? {} && oak worktree remove {}",
            cd_command(&home),
            output::shell_quote(&root.display().to_string())
        ));
    }
}

/// Whether `root` is a worktree made by `oak start` or `oak worktree add`.
pub(crate) fn is_worktree(root: &Path) -> bool {
    let root = canonical(root);
    load_registry()
        .checkouts
        .iter()
        .any(|entry| entry.path == root && entry.worktree)
}

// ---------------------------------------------------------------------------
// Making the checkout

/// A new checkout whose database is a copy of its source's, with no files
/// written yet. Dropped without [`Prepared::keep`], it removes what it made.
pub(crate) struct Prepared {
    pub root: PathBuf,
    pub copy: &'static str,
    pub identity: String,
    pub source: PathBuf,
    /// Set until [`Prepared::keep`]: what an abandoned checkout undoes.
    claim: Option<Claim>,
    source_oak: PathBuf,
    /// The source's stat cache when its database was copied: which of its
    /// files match which blobs.
    source_rows: HashMap<String, StatCacheEntry>,
    /// Files were cloned in from the source (perhaps only some of them).
    seeded: bool,
}

/// This command's hold on a new worktree's folder and branch.
struct Claim {
    /// The folder was made here, rather than there (empty) already.
    created_dir: bool,
    /// Locked for as long as this is held; see [`MAKING_FILE`].
    _making: fs::File,
}

/// What [`prepare`] got.
pub(crate) enum Prepare {
    Ready(Box<Prepared>),
    /// Another checkout, at this path, has the branch or is being made for it.
    BranchTaken(PathBuf),
}

impl Prepared {
    /// Write the new checkout's files with `switch`: `oak switch -c` or `oak
    /// switch`, given the checkout and how to treat its working tree.
    ///
    /// Where the file system clones files, the checkout is first filled from
    /// the source's unchanged files (see [`crate::worktree_seed`]) and
    /// `switch` writes only what differs from that. If any of it fails, the
    /// checkout is emptied and `switch` writes everything.
    pub(crate) async fn check_out<T: Send + 'static>(
        mut self,
        switch: impl Fn(&Path, WorktreePolicy) -> Result<T> + Send + 'static,
    ) -> Result<(Self, T)> {
        // `oak switch -c` runs its own runtime for the main refresh, so it
        // must run off this one's worker threads.
        tokio::task::spawn_blocking(move || {
            match self.seed() {
                Ok(true) => match switch(&self.root, WorktreePolicy::HoldsHead) {
                    Ok(done) => return Ok((self, done)),
                    Err(error) => tracing::debug!("seeded worktree: {error}"),
                },
                Ok(false) => {}
                Err(error) => tracing::debug!("couldn't seed the worktree: {error}"),
            }
            if self.seeded {
                self.start_over()?;
            }
            let done = switch(&self.root, WorktreePolicy::Discard)?;
            Ok((self, done))
        })
        .await
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?
    }

    fn seed(&mut self) -> Result<bool> {
        if self.copy != "reflink" {
            return Ok(false);
        }
        self.seeded = true;
        let ctx = crate::resolve::resolve(&self.root)?;
        let repo = ctx.open()?;
        let rows = std::mem::take(&mut self.source_rows);
        crate::worktree_seed::seed(&self.source, &self.root, repo.as_ref(), &rows)
    }

    /// Empty the checkout and copy the source's database again.
    fn start_over(&mut self) -> Result<()> {
        self.remove_files();
        let oak_dir = self.root.join(".oak");
        fs::create_dir_all(&oak_dir)?;
        self.copy = copy_database(&self.source_oak, &oak_dir)?;
        clear_checkout_state(&oak_dir)?;
        copy_hooks(&self.source_oak, &oak_dir)
    }

    /// Delete everything in the folder, which held nothing before, but the
    /// sign that it is being made.
    fn remove_files(&mut self) {
        fn empty(dir: &Path, keep: &str) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_name() == keep {
                    continue;
                }
                let path = entry.path();
                let _ = match entry.file_type() {
                    Ok(kind) if kind.is_dir() => fs::remove_dir_all(path),
                    _ => fs::remove_file(path),
                };
            }
        }
        self.seeded = false;
        empty(&self.root, ".oak");
        empty(&self.root.join(".oak"), MAKING_FILE);
    }

    pub(crate) fn keep(mut self) -> Result<PathBuf> {
        crate::worktree_update::CrashPoint::from_env().reached("worktree:filled");
        register(&self.source, &self.root, &self.identity)?;
        self.claim = None;
        let _ = fs::remove_file(self.root.join(".oak").join(MAKING_FILE));
        Ok(self.root.clone())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let Some(claim) = self.claim.take() else {
            return;
        };
        // The folder was empty when it was claimed, so what is in it came
        // from here. `.oak` goes last: until then it can still be found. With
        // the registry locked, as the folder is free for another command the
        // moment `.oak` is gone.
        self.remove_files();
        let lock = lock_registry();
        let _ = fs::remove_dir_all(self.root.join(".oak"));
        if claim.created_dir {
            let _ = fs::remove_dir(&self.root);
        }
        if let Ok(lock) = lock {
            let _ = forget(&lock, &self.root);
        }
    }
}

/// Where a new checkout goes: `dir` relative to the current directory. It
/// must not sit inside the source checkout.
fn target_dir(cwd: &Path, dir: &Path, source_root: &Path) -> Result<PathBuf> {
    let target = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        cwd.join(dir)
    };
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            OakError::InvalidArgument(format!("{} has no parent folder", dir.display()))
        })?;
    let file_name = target
        .file_name()
        .ok_or_else(|| OakError::InvalidArgument(format!("{} names no folder", dir.display())))?
        .to_owned();
    fs::create_dir_all(parent)?;
    let target = canonical(parent).join(file_name);
    if target.starts_with(canonical(source_root)) {
        return Err(OakError::InvalidArgument(format!(
            "{} is inside the checkout at {}; put the worktree beside it, e.g. ../{}",
            target.display(),
            source_root.display(),
            target.file_name().unwrap_or_default().to_string_lossy()
        )));
    }
    Ok(target)
}

/// Take `target` and `branch` for a new worktree of `identity` made from
/// `source`: exactly one of any number of commands gets them. The folder must
/// not exist (an empty one is fine). The error is the checkout that has the
/// branch.
fn claim(
    target: &Path,
    identity: &str,
    source: &Path,
    branch: &str,
) -> Result<std::result::Result<Claim, PathBuf>> {
    let lock = lock_registry()?;
    let mut registry = read_registry()?;
    if let Some(path) = holder_of(&registry, identity, source, branch) {
        return Ok(Err(path));
    }
    let already_exists =
        || OakError::InvalidArgument(format!("{} already exists", target.display()));
    let created_dir = match fs::symlink_metadata(target) {
        Ok(_) => {
            if let Some(entry) = registry
                .unfinished
                .iter()
                .find(|entry| entry.path == target && entry.exists())
            {
                return Err(entry.in_the_way());
            }
            if !target.is_dir() || fs::read_dir(target)?.next().is_some() {
                return Err(already_exists());
            }
            false
        }
        Err(_) => true,
    };
    registry.unfinished.retain(|entry| entry.path != target);
    registry.unfinished.push(Unfinished {
        path: target.to_path_buf(),
        repo: identity.to_string(),
        branch: branch.to_string(),
        other: Default::default(),
    });
    save_registry(&lock, &mut registry)?;

    // An older oak doesn't look at the record. Creating each folder, rather
    // than accepting one that is there, still tells who was first.
    let oak_dir = target.join(".oak");
    let mut created: Vec<&Path> = Vec::new();
    let made = (|| -> std::io::Result<fs::File> {
        if created_dir {
            fs::create_dir(target)?;
            created.push(target);
        }
        fs::create_dir(&oak_dir)?;
        created.push(&oak_dir);
        let making = fs::File::create(oak_dir.join(MAKING_FILE))?;
        // Where locks don't work it reads as interrupted, which `--force` is
        // still needed for.
        let _ = making.try_lock();
        Ok(making)
    })();
    match made {
        Ok(making) => Ok(Ok(Claim {
            created_dir,
            _making: making,
        })),
        Err(error) => {
            for dir in created.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
            registry.unfinished.retain(|entry| entry.path != target);
            save_registry(&lock, &mut registry)?;
            Err(match error.kind() {
                std::io::ErrorKind::AlreadyExists => already_exists(),
                _ => OakError::Io(error),
            })
        }
    }
}

pub(crate) fn default_dir(source_root: &Path, branch: &str) -> PathBuf {
    let base = source_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "oak".to_string());
    source_root
        .parent()
        .unwrap_or(source_root)
        .join(format!("{base}-{branch}"))
}

/// Copy the source's database into a new checkout at `dir`, for `branch`.
pub(crate) fn prepare(ctx: &RepoContext, cwd: &Path, dir: &Path, branch: &str) -> Result<Prepare> {
    crate::removed_worktrees::sweep_in_background();
    let target = target_dir(cwd, dir, &ctx.work_tree)?;
    let identity = {
        let repo = ctx.open()?;
        identity_for(&read_registry()?, repo.as_ref(), &ctx.work_tree)
    };
    let source = canonical(&ctx.work_tree);
    let claim = match claim(&target, &identity, &source, branch)? {
        Ok(claim) => claim,
        Err(path) => return Ok(Prepare::BranchTaken(path)),
    };
    crate::worktree_update::CrashPoint::from_env().reached("worktree:claimed");
    let mut prepared = Prepared {
        root: target.clone(),
        copy: "full",
        identity,
        source,
        claim: Some(claim),
        source_oak: ctx.oak_dir.clone(),
        source_rows: HashMap::new(),
        seeded: false,
    };
    prepared.copy = copy_database(&ctx.oak_dir, &target.join(".oak"))?;
    prepared.source_rows = clear_checkout_state(&target.join(".oak"))?;
    copy_hooks(&ctx.oak_dir, &target.join(".oak"))?;
    super::git_remote::share(ctx, &target.join(".oak"))?;
    Ok(Prepare::Ready(Box::new(prepared)))
}

const SOURCE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Copy `oak.db` (and its WAL) while nothing can write it: the source's
/// working-directory lock keeps cooperating CLI writers out, and a SQLite
/// write transaction keeps out everything else. Returns how it was copied.
/// Waits its turn: several worktrees made from one checkout at once, or a
/// commit there, is ordinary.
fn copy_database(source_oak: &Path, target_oak: &Path) -> Result<&'static str> {
    // Only the source's database is read, so a paused pull there is no
    // reason to refuse a new checkout.
    let _lock = WorkdirLock::acquire_during_paused_pull_wait(source_oak, SOURCE_LOCK_WAIT)?;
    let db = source_oak.join("oak.db");
    let conn = rusqlite::Connection::open(&db).map_err(|e| OakError::Database(e.to_string()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| OakError::Database(e.to_string()))?;
    // Fold the WAL in first so there is usually nothing beside the main file.
    let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let result = (|| {
        let kind = clone_file(&db, &target_oak.join("oak.db"))?;
        let wal = source_oak.join("oak.db-wal");
        if wal.metadata().is_ok_and(|meta| meta.len() > 0) {
            clone_file(&wal, &target_oak.join("oak.db-wal"))?;
        }
        Ok(kind)
    })();
    let _ = conn.execute_batch("ROLLBACK");
    result
}

/// Reflink `from` to `to` where the file system supports it, else copy.
fn clone_file(from: &Path, to: &Path) -> Result<&'static str> {
    if reflink(from, to) {
        return Ok("reflink");
    }
    let _ = fs::remove_file(to);
    fs::copy(from, to)?;
    Ok("full")
}

#[cfg(target_vendor = "apple")]
pub(crate) fn reflink(from: &Path, to: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(src), Ok(dst)) = (
        CString::new(from.as_os_str().as_bytes()),
        CString::new(to.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    // SAFETY: both arguments are valid NUL-terminated paths.
    unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) == 0 }
}

#[cfg(target_os = "linux")]
pub(crate) fn reflink(from: &Path, to: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(src) = fs::File::open(from) else {
        return false;
    };
    let Ok(dst) = fs::OpenOptions::new().write(true).create_new(true).open(to) else {
        return false;
    };
    // SAFETY: both descriptors are open for the duration of the call.
    let ok = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } == 0;
    if !ok {
        drop(dst);
        let _ = fs::remove_file(to);
    }
    ok
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
pub(crate) fn reflink(_from: &Path, _to: &Path) -> bool {
    false
}

/// Forget what the copy knew about the source's files: the stat cache says
/// which files on disk match which blobs, and none of them are here. Returns
/// what it knew.
fn clear_checkout_state(target_oak: &Path) -> Result<HashMap<String, StatCacheEntry>> {
    let rows = oak_core::SqliteRepository::open(&target_oak.join("oak.db"))?.load_stat_cache()?;
    let conn = rusqlite::Connection::open(target_oak.join("oak.db"))
        .map_err(|e| OakError::Database(e.to_string()))?;
    conn.execute("DELETE FROM stat_cache", [])
        .map_err(|e| OakError::Database(e.to_string()))?;
    Ok(rows)
}

/// Copy the source's hooks, without those git tracks there: they are the
/// repository's content, which Oak doesn't run, and in a worktree no `.git`
/// would say so.
fn copy_hooks(source_oak: &Path, target_oak: &Path) -> Result<()> {
    fn copy_dir(source: &Path, from: &Path, to: &Path) -> std::io::Result<()> {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                copy_dir(source, &entry.path(), &to.join(entry.file_name()))?;
            } else if kind.is_file() && !super::hooks::tracked_by_git(source, &entry.path()) {
                fs::copy(entry.path(), to.join(entry.file_name()))?;
            }
        }
        Ok(())
    }
    let hooks = source_oak.join("hooks");
    if hooks.is_dir() {
        let source = source_oak.parent().unwrap_or(source_oak);
        copy_dir(source, &hooks, &target_oak.join("hooks"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Build caches

/// Folder names that hold build output or installed dependencies. A fresh
/// checkout without them rebuilds everything from scratch.
const BUILD_CACHE_DIRS: [&str; 2] = ["target", "node_modules"];

/// How deep below the checkout root to look for them (`server/target` is
/// depth 2, `apps/web/node_modules` depth 3).
const BUILD_CACHE_DEPTH: usize = 3;

/// A build cache copied into a new worktree.
#[derive(Debug, Clone, Serialize)]
pub struct BuildCacheJson {
    /// Relative to the checkout root, with `/` separators.
    pub path: String,
    /// Always `"reflink"`: caches are only copied where the copy shares
    /// blocks with the source, so it costs no disk until written.
    pub copy: &'static str,
}

/// Copy the source checkout's build caches (`target/`, `node_modules/`)
/// into the new worktree, so its first build reuses compiled dependencies
/// instead of starting cold. Only ignored folders are copied, and only as
/// reflinks (APFS clonefile, Linux FICLONE): where the file system can't
/// share blocks, nothing is copied, because a full copy of a build cache
/// costs more disk than it saves time. Best-effort: a folder that fails is
/// left out and the worktree is still usable.
pub(crate) fn seed_build_caches(source: &Path, target: &Path) -> Vec<BuildCacheJson> {
    let Ok(ignore) = oak_core::IgnorePatterns::new(target) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    find_build_caches(source, Path::new(""), 1, &mut found);
    let mut seeded = Vec::new();
    for rel in found {
        let to = target.join(&rel);
        // The folder holding the cache must be part of the new checkout, the
        // cache itself must not be, and nothing may be there yet.
        let parent_present = to.parent().is_some_and(Path::is_dir);
        if !parent_present || to.symlink_metadata().is_ok() || !ignore.is_ignored(&rel, true) {
            continue;
        }
        if reflink_tree(&source.join(&rel), &to) {
            seeded.push(BuildCacheJson {
                path: rel
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/"),
                copy: "reflink",
            });
        }
    }
    seeded
}

fn find_build_caches(root: &Path, rel: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root.join(rel)) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        // `file_type` does not follow symlinks: a linked folder is skipped.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let child = rel.join(&*name);
        if BUILD_CACHE_DIRS.contains(&&*name) {
            found.push(child);
        } else if depth < BUILD_CACHE_DEPTH {
            find_build_caches(root, &child, depth + 1, found);
        }
    }
}

/// Reflink the folder `from` to `to` (which must not exist). On failure
/// nothing is left at `to`.
#[cfg(target_vendor = "apple")]
fn reflink_tree(from: &Path, to: &Path) -> bool {
    // clonefile(2) clones a whole directory hierarchy in one call.
    let ok = reflink(from, to);
    if !ok {
        let _ = fs::remove_dir_all(to);
    }
    ok
}

#[cfg(target_os = "linux")]
fn reflink_tree(from: &Path, to: &Path) -> bool {
    fn walk(from: &Path, to: &Path) -> bool {
        if fs::create_dir(to).is_err() {
            return false;
        }
        let Ok(entries) = fs::read_dir(from) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            let (src, dst) = (entry.path(), to.join(entry.file_name()));
            let ok = if kind.is_dir() {
                walk(&src, &dst)
            } else if kind.is_file() {
                reflink(&src, &dst) && copy_file_metadata(&src, &dst).is_ok()
            } else if kind.is_symlink() {
                fs::read_link(&src)
                    .and_then(|link| std::os::unix::fs::symlink(link, &dst))
                    .is_ok()
            } else {
                true
            };
            if !ok {
                return false;
            }
        }
        true
    }
    // Build tools compare modification times (cargo calls a unit stale
    // when a dependency's output is newer than it), so the copies keep the
    // originals' times and permissions.
    fn copy_file_metadata(src: &Path, dst: &Path) -> std::io::Result<()> {
        let meta = fs::metadata(src)?;
        let times = fs::FileTimes::new()
            .set_accessed(meta.accessed()?)
            .set_modified(meta.modified()?);
        fs::File::options()
            .write(true)
            .open(dst)?
            .set_times(times)?;
        // Last, so a read-only original doesn't stop the write above.
        fs::set_permissions(dst, meta.permissions())
    }
    let ok = walk(from, to);
    if !ok {
        let _ = fs::remove_dir_all(to);
    }
    ok
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn reflink_tree(_from: &Path, _to: &Path) -> bool {
    false
}

/// Human output: which build caches came along.
pub(crate) fn report_build_caches(caches: &[BuildCacheJson]) {
    if !caches.is_empty() {
        let paths: Vec<&str> = caches.iter().map(|cache| cache.path.as_str()).collect();
        output::item(&format!("Build caches copied: {}", paths.join(", ")));
    }
}

fn cd_command(path: &Path) -> String {
    format!("cd {}", output::shell_quote(&path.display().to_string()))
}

// ---------------------------------------------------------------------------
// add

#[derive(Serialize)]
struct AddJson {
    schema_version: u32,
    kind: &'static str,
    path: String,
    branch: String,
    created_branch: bool,
    /// `"reflink"` (blocks shared with the source until written) or `"full"`.
    copy: &'static str,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_head_source: Option<&'static str>,
    /// Build caches copied from the source checkout.
    build_caches: Vec<BuildCacheJson>,
    recommended_next_commands: Vec<String>,
}

/// `oak worktree add DIR [--branch NAME] [--no-build-cache]`.
pub async fn add(
    cwd: &Path,
    dir: &Path,
    branch: Option<&str>,
    build_cache: bool,
    json: bool,
) -> Result<()> {
    if json {
        output::route_narration_to_stderr();
    }
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = ctx.open()?;
    let (name, existing, prepared) = match branch {
        Some(name) => {
            super::branch::validate_branch_name(name)?;
            let local = repo.get_branch(name)?.is_some();
            if repo.get_current_branch_name()?.as_deref() == Some(name) {
                return Err(branch_in_use(name, &ctx.work_tree));
            }
            ensure_branch_free(repo.as_ref(), &ctx.work_tree, name)?;
            let existing = local || super::start::remote_branch_exists(repo.as_ref(), name).await;
            match prepare(&ctx, cwd, dir, name)? {
                Prepare::Ready(prepared) => (name.to_string(), existing, prepared),
                Prepare::BranchTaken(path) => return Err(branch_in_use(name, &path)),
            }
        }
        None => {
            let folder = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let slug = super::start::slugify(&folder);
            if slug.is_empty() || slug == oak_core::DEFAULT_BRANCH {
                return Err(OakError::InvalidArgument(format!(
                    "can't name a branch after '{folder}'; pass --branch NAME"
                )));
            }
            super::branch::validate_branch_name(&slug)?;
            let (name, prepared) =
                super::start::prepare_named(&ctx, repo.as_ref(), &slug, |name| {
                    prepare(&ctx, cwd, dir, name)
                })
                .await?;
            (name, false, prepared)
        }
    };
    drop(repo);

    let (prepared, base) = {
        let name = name.clone();
        prepared
            .check_out(move |root, policy| -> Result<Option<BranchBase>> {
                if existing {
                    super::switch::run_with_policy(root, Some(&name), false, policy)?;
                    Ok(None)
                } else {
                    Ok(Some(super::switch::create(root, &name, policy)?.base))
                }
            })
            .await?
    };
    let copy = prepared.copy;
    let source = prepared.source.clone();
    let build_caches = if build_cache {
        seed_build_caches(&source, &prepared.root)
    } else {
        Vec::new()
    };
    let root = prepared.keep()?;

    let (base_head, base_head_source) = match &base {
        Some(BranchBase::Main(main)) => (
            main.head.as_ref().map(ToString::to_string),
            Some(main.source.as_str()),
        ),
        Some(BranchBase::CurrentBranch { head, .. }) => (
            Some(head.to_string()),
            Some(RemoteHeadSource::LocalOnly.as_str()),
        ),
        None => (None, None),
    };
    let receipt = AddJson {
        schema_version: SCHEMA_VERSION,
        kind: "worktree_add",
        path: root.display().to_string(),
        branch: name.clone(),
        created_branch: !existing,
        copy,
        source: source.display().to_string(),
        base_head,
        base_head_source,
        build_caches,
        recommended_next_commands: vec![
            cd_command(&root),
            "oak status --json --compact".to_string(),
        ],
    };
    if json {
        return output::print_json(&receipt);
    }
    output::success(&format!(
        "Made a worktree at {} on branch '{name}'",
        root.display()
    ));
    if let Some(head) = &receipt.base_head {
        output::item(&format!("Based on main {}", &head[..head.len().min(8)]));
    }
    report_build_caches(&receipt.build_caches);
    output::item(&format!("Next: {}", cd_command(&root)));
    Ok(())
}

// ---------------------------------------------------------------------------
// list

#[derive(Serialize)]
struct ListJson {
    schema_version: u32,
    kind: &'static str,
    checkouts: Vec<CheckoutJson>,
    recommended_next_commands: Vec<String>,
}

#[derive(Serialize)]
struct CheckoutJson {
    path: String,
    branch: Option<String>,
    /// The checkout this command ran in.
    current: bool,
    /// Made by `oak worktree add` (so `oak worktree remove` may delete it).
    worktree: bool,
    /// The folder is gone; `oak worktree prune` forgets it.
    missing: bool,
    /// A command is still making it, or was interrupted while it did. Left
    /// out when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unfinished: bool,
    /// For an unfinished one, that no command is making it any more.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    interrupted: bool,
}

/// `oak worktree list`.
pub fn list(cwd: &Path, json: bool) -> Result<()> {
    crate::removed_worktrees::sweep_in_background();
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = ctx.open()?;
    let here = canonical(&ctx.work_tree);
    let registry = read_registry()?;
    let identity = identity_for(&registry, repo.as_ref(), &here);
    let mut checkouts: Vec<CheckoutJson> = registry
        .checkouts
        .iter()
        .filter(|entry| entry.repo == identity)
        .map(|entry| {
            let missing = !entry.path.join(".oak").is_dir();
            CheckoutJson {
                path: entry.path.display().to_string(),
                branch: if missing {
                    None
                } else {
                    checked_out_branch(&entry.path)
                },
                current: entry.path == here,
                worktree: entry.worktree,
                missing,
                unfinished: false,
                interrupted: false,
            }
        })
        .chain(
            registry
                .unfinished
                .iter()
                .filter(|entry| entry.repo == identity && entry.exists())
                .map(|entry| CheckoutJson {
                    path: entry.path.display().to_string(),
                    branch: Some(entry.branch.clone()),
                    current: entry.path == here,
                    worktree: true,
                    missing: false,
                    unfinished: true,
                    interrupted: !entry.being_made(),
                }),
        )
        .collect();
    if !checkouts.iter().any(|checkout| checkout.current) {
        checkouts.insert(
            0,
            CheckoutJson {
                path: here.display().to_string(),
                branch: repo.get_current_branch_name()?,
                current: true,
                worktree: false,
                missing: false,
                unfinished: false,
                interrupted: false,
            },
        );
    }
    let mut next = Vec::new();
    if checkouts.iter().any(|checkout| checkout.missing) {
        next.push("oak worktree prune --json".to_string());
    }
    if json {
        return output::print_json(&ListJson {
            schema_version: SCHEMA_VERSION,
            kind: "worktree_list",
            checkouts,
            recommended_next_commands: next,
        });
    }
    for checkout in &checkouts {
        let marker = if checkout.current { "*" } else { " " };
        let state = if checkout.missing {
            "(missing)".to_string()
        } else {
            let branch = checkout
                .branch
                .clone()
                .unwrap_or_else(|| "(no branch)".to_string());
            match (checkout.unfinished, checkout.interrupted) {
                (true, true) => format!("{branch} (unfinished; its command was interrupted)"),
                (true, false) => format!("{branch} (being made)"),
                _ => branch,
            }
        };
        output::print_line(&format!("{marker} {}  {state}", checkout.path));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// remove / prune

#[derive(Serialize)]
struct RemoveJson {
    schema_version: u32,
    kind: &'static str,
    removed: Vec<String>,
    recommended_next_commands: Vec<String>,
}

/// `oak worktree remove DIR [--force]`.
pub async fn remove(cwd: &Path, dir: &Path, force: bool, json: bool) -> Result<()> {
    let target = canonical(&if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        cwd.join(dir)
    });
    let registry = read_registry()?;
    if let Some(entry) = registry
        .unfinished
        .iter()
        .find(|entry| entry.path == target && entry.exists())
    {
        if !force || entry.being_made() {
            return Err(entry.in_the_way());
        }
        delete_unfinished(entry)?;
        return report_removed(&target, json);
    }
    let Some(entry) = registry
        .checkouts
        .iter()
        .find(|entry| entry.path == target)
        .cloned()
    else {
        return Err(OakError::InvalidArgument(format!(
            "{} is not a worktree made by `oak worktree add`",
            target.display()
        )));
    };
    if !entry.worktree {
        return Err(OakError::InvalidArgument(format!(
            "{} is the checkout worktrees were made from, not a worktree; delete it yourself if you mean to",
            target.display()
        )));
    }
    if canonical(cwd).starts_with(&target) {
        return Err(OakError::InvalidArgument(format!(
            "you are inside {}; run this from another folder",
            target.display()
        )));
    }
    delete_worktree(&target, force).await?;
    report_removed(&target, json)
}

fn report_removed(target: &Path, json: bool) -> Result<()> {
    let removed = vec![target.display().to_string()];
    if json {
        return output::print_json(&RemoveJson {
            schema_version: SCHEMA_VERSION,
            kind: "worktree_remove",
            removed,
            recommended_next_commands: vec!["oak worktree list --json".to_string()],
        });
    }
    output::success(&format!("Removed {}", target.display()));
    Ok(())
}

/// Delete the registered worktree at `target` (canonical) and forget it. The
/// folder is gone when this returns; its contents are deleted in the
/// background.
/// Without `force`, refuses when work would be lost: the server is asked
/// first, then everything local is checked again under the locks that stop
/// another command from committing here or deleting another checkout.
async fn delete_worktree(target: &Path, force: bool) -> Result<()> {
    let oak_dir = target.join(".oak");
    if oak_dir.is_dir() {
        let pushed = if force {
            None
        } else {
            Some(check_nothing_to_lose(target).await?)
        };
        let lock = if force {
            WorkdirLock::acquire_during_paused_pull(&oak_dir)?
        } else {
            WorkdirLock::acquire(&oak_dir)?
        };
        if pushed.is_some() {
            check_clean(target)?;
        }
        let registry = lock_registry()?;
        if let Some(pushed) = &pushed {
            check_no_new_work(target, pushed)?;
        }
        if crate::removed_worktrees::set_aside(target).is_some() {
            forget(&registry, target)?;
            drop((lock, registry));
            crate::removed_worktrees::sweep_or_spawn();
            return Ok(());
        }
        // Its store goes under the registry lock, so another removal can't
        // count on commits that are about to be deleted here.
        fs::remove_dir_all(&oak_dir)?;
        drop(registry);
        fs::remove_dir_all(target)?;
    }
    forget(&lock_registry()?, target)
}

/// Delete a worktree whose command was interrupted. Its lock and the update
/// it left half-done are that command's, so neither is waited for or
/// recovered.
fn delete_unfinished(entry: &Unfinished) -> Result<()> {
    let registry = lock_registry()?;
    if entry.being_made() {
        return Err(entry.in_the_way());
    }
    if crate::removed_worktrees::set_aside(&entry.path).is_none() {
        fs::remove_dir_all(&entry.path)?;
    }
    forget(&registry, &entry.path)?;
    drop(registry);
    crate::removed_worktrees::sweep_or_spawn();
    Ok(())
}

fn forget(lock: &RegistryLock, target: &Path) -> Result<()> {
    let mut registry = read_registry()?;
    registry.checkouts.retain(|entry| entry.path != target);
    registry.unfinished.retain(|entry| entry.path != target);
    save_registry(lock, &mut registry)
}

/// What `oak finish` did with the worktree it ran in.
#[derive(Debug, Serialize)]
pub struct FinishedWorktreeJson {
    pub path: String,
    pub removed: bool,
    /// Why it was kept, when it was: `"keep_worktree"` (asked to),
    /// `"merge_conflicts"` (the branch needs `oak pull` there),
    /// `"pull_request_open"` or `"pushed_to_git"` (a git host has it), or the
    /// error that stopped the removal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_reason: Option<String>,
    /// The checkout it was made from, where the agent goes next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// Makes the worktree again, on the same branch, to keep working.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reopen_command: Option<String>,
}

/// After a successful `oak finish` in `root`: delete it when it is a
/// worktree and nothing would be lost, else say why it stays. `None` when
/// `root` is an ordinary checkout. `keep` is the reason to keep it, when
/// the caller already has one.
pub(crate) async fn finish_cleanup(
    root: &Path,
    branch: &str,
    keep: Option<&str>,
) -> Option<FinishedWorktreeJson> {
    let root = canonical(root);
    if !is_worktree(&root) {
        return None;
    }
    let home = home_in(&load_registry(), &root).filter(|home| home.join(".oak").is_dir());
    let reopen_command = home.as_ref().map(|_| {
        format!(
            "oak worktree add {} --branch {} --json",
            output::shell_quote(&root.display().to_string()),
            output::shell_quote(branch)
        )
    });
    let kept_reason = match keep {
        Some(reason) => Some(reason.to_string()),
        None => delete_worktree(&root, false)
            .await
            .err()
            .map(|error| error.to_string()),
    };
    Some(FinishedWorktreeJson {
        path: root.display().to_string(),
        removed: kept_reason.is_none(),
        kept_reason,
        home: home.map(|home| home.display().to_string()),
        reopen_command,
    })
}

fn force_command(root: &Path) -> String {
    format!(
        "oak worktree remove --force {}",
        output::shell_quote(&root.display().to_string())
    )
}

/// Refuse when the worktree holds uncommitted changes, or commits on any
/// branch that neither the server nor another checkout is known to have.
/// Returns the branch heads the server has.
async fn check_nothing_to_lose(root: &Path) -> Result<HashSet<Hash>> {
    check_clean(root)?;
    let repo = crate::resolve::resolve(root)?.open()?;
    let mut work = unpushed::not_held_in(
        unpushed::local_work(repo.as_ref())?,
        &other_checkouts(repo.as_ref(), root),
    );
    let mut pushed = HashSet::new();
    if let Some(remote) = super::git_remote::of(root) {
        work.retain(|work| {
            let there = work
                .branch
                .as_ref()
                .is_some_and(|branch| remote.has_pushed(branch, &work.head));
            if there {
                pushed.insert(work.head.clone());
            }
            !there
        });
    }
    let force = force_command(root);
    let mut lost = unpushed::not_on_server(repo.as_ref(), &work)
        .await
        .map_err(|error| {
            let names: Vec<String> = work
                .iter()
                .map(|work| match &work.branch {
                    Some(branch) => format!("'{branch}'"),
                    None => work.head.short().to_string(),
                })
                .collect();
            OakError::DirtyWorkingTree(format!(
                "couldn't ask the server whether the commits in {} are pushed ({}): {error}. Try again online, or remove it anyway with `{force}`",
                root.display(),
                names.join(", ")
            ))
        })?;
    if lost.is_empty() {
        pushed.extend(work.into_iter().map(|work| work.head));
        return Ok(pushed);
    }
    // The branch checked out goes first: pushing the others leaves it.
    let current = repo.get_current_branch_name()?;
    lost.sort_by_key(|work| work.branch != current);
    let push: Vec<String> = lost
        .iter()
        .map(|work| match &work.branch {
            Some(branch) if Some(branch) == current.as_ref() => "oak push".to_string(),
            Some(branch) => format!("oak switch {} && oak push", output::shell_quote(branch)),
            None => format!(
                "oak switch -c NAME && oak restore --source {} --force && oak commit && oak push",
                work.head
            ),
        })
        .collect();
    Err(OakError::DirtyWorkingTree(format!(
        "{} has commits the server doesn't: {}. Push them with `{} && {}`, or drop them with `{force}`",
        root.display(),
        unpushed::describe(&lost),
        cd_command(root),
        push.join(" && ")
    )))
}

fn check_clean(root: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(root)?;
    let repo = ctx.open()?;
    if super::commit::worktree_is_clean_without_storing_blobs(repo.as_ref(), &ctx.work_tree)? {
        return Ok(());
    }
    Err(OakError::DirtyWorkingTree(format!(
        "{} has uncommitted changes. Commit and push them there, or discard them with `{}`",
        root.display(),
        force_command(root)
    )))
}

/// The last look before deleting, with the registry locked: every branch is
/// still at a commit in `pushed`, or in another checkout.
fn check_no_new_work(root: &Path, pushed: &HashSet<Hash>) -> Result<()> {
    let repo = crate::resolve::resolve(root)?.open()?;
    let mut work = unpushed::local_work(repo.as_ref())?;
    work.retain(|work| !pushed.contains(&work.head));
    if unpushed::not_held_in(work, &other_checkouts(repo.as_ref(), root)).is_empty() {
        return Ok(());
    }
    Err(OakError::DirtyWorkingTree(format!(
        "{} got new commits while it was being removed. Run the command again to check them",
        root.display()
    )))
}

/// The other checkouts of the repository at `root` that are still there.
pub(crate) fn other_checkouts(repo: &dyn Repository, root: &Path) -> Vec<PathBuf> {
    let registry = load_registry();
    let root = canonical(root);
    let identity = identity_for(&registry, repo, &root);
    registry
        .checkouts
        .into_iter()
        .filter(|entry| entry.repo == identity && entry.path != root)
        .map(|entry| entry.path)
        .collect()
}

/// `oak worktree prune`: forget checkouts whose folder is gone, and finish
/// deleting removed worktrees.
pub fn prune(json: bool) -> Result<()> {
    for left in crate::removed_worktrees::sweep() {
        output::warning(&format!(
            "couldn't delete {}, left over from a removed worktree",
            left.display()
        ));
    }
    let lock = lock_registry()?;
    let mut registry = read_registry()?;
    let (gone, kept): (Vec<Entry>, Vec<Entry>) = registry
        .checkouts
        .drain(..)
        .partition(|entry| !entry.path.join(".oak").is_dir());
    registry.checkouts = kept;
    registry.unfinished.retain(Unfinished::exists);
    save_registry(&lock, &mut registry)?;
    for entry in &registry.unfinished {
        if !entry.being_made() {
            output::warning(&entry.in_the_way().to_string());
        }
    }
    let removed: Vec<String> = gone
        .iter()
        .map(|entry| entry.path.display().to_string())
        .collect();
    if json {
        return output::print_json(&RemoveJson {
            schema_version: SCHEMA_VERSION,
            kind: "worktree_prune",
            removed,
            recommended_next_commands: Vec::new(),
        });
    }
    if removed.is_empty() {
        output::info("Nothing to prune.");
    }
    for path in removed {
        output::item(&format!("Forgot {path}"));
    }
    Ok(())
}
