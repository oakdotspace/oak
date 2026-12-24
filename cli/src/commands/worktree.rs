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

fn load_registry() -> Registry {
    registry_path()
        .and_then(|path| fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_registry(_lock: &RegistryLock, registry: &Registry) -> Result<()> {
    let path = registry_path()
        .ok_or_else(|| OakError::Io(std::io::Error::other("no config directory")))?;
    let bytes =
        serde_json::to_vec_pretty(registry).map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    crate::atomic_file::write_atomic_private(&path, bytes)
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
    let mut registry = load_registry();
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
    save_registry(&lock, &registry)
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
    if registry.checkouts.is_empty() {
        return None;
    }
    let here = canonical(here);
    let identity = identity_for(&registry, repo, &here);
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

fn branch_in_use(branch: &str, path: &Path) -> OakError {
    OakError::InvalidArgument(format!(
        "branch '{branch}' is checked out in {}. One branch, one checkout: work there, or pick another branch",
        path.display()
    ))
}

fn register(source: &Path, worktree: &Path, identity: &str) -> Result<()> {
    let lock = lock_registry()?;
    let mut registry = load_registry();
    let source = canonical(source);
    let worktree = canonical(worktree);
    registry
        .checkouts
        .retain(|entry| entry.path != worktree && entry.path.join(".oak").is_dir());
    if !registry.checkouts.iter().any(|entry| entry.path == source) {
        registry.checkouts.push(Entry {
            path: source.clone(),
            repo: identity.to_string(),
            worktree: false,
            home: None,
        });
    }
    let home = home_in(&registry, &source).unwrap_or(source);
    registry.checkouts.push(Entry {
        path: worktree,
        repo: identity.to_string(),
        worktree: true,
        home: Some(home),
    });
    save_registry(&lock, &registry)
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
    /// What to delete if the checkout is abandoned: the folder, or only its
    /// `.oak` when the folder was there (empty) already.
    cleanup: Option<PathBuf>,
    source_oak: PathBuf,
    /// The source's stat cache when its database was copied: which of its
    /// files match which blobs.
    source_rows: HashMap<String, StatCacheEntry>,
    /// Files were cloned in from the source (perhaps only some of them).
    seeded: bool,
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

    /// Delete everything in the folder, which held nothing before.
    fn remove_files(&mut self) {
        self.seeded = false;
        for entry in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let path = entry.path();
            let _ = match entry.file_type() {
                Ok(kind) if kind.is_dir() => fs::remove_dir_all(path),
                _ => fs::remove_file(path),
            };
        }
    }

    pub(crate) fn keep(mut self) -> Result<PathBuf> {
        register(&self.source, &self.root, &self.identity)?;
        self.cleanup = None;
        Ok(self.root.clone())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(path) = self.cleanup.take() {
            if self.seeded {
                self.remove_files();
            }
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Where a new checkout goes: `dir` relative to the current directory. It
/// must not exist (an empty folder is fine) and must not sit inside the
/// source checkout.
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
    if target.exists() {
        let empty = target.is_dir() && fs::read_dir(&target)?.next().is_none();
        if !empty {
            return Err(OakError::InvalidArgument(format!(
                "{} already exists",
                target.display()
            )));
        }
    }
    Ok(target)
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

/// Copy the source's database into a new checkout at `dir`.
pub(crate) fn prepare(ctx: &RepoContext, cwd: &Path, dir: &Path) -> Result<Prepared> {
    crate::removed_worktrees::sweep_in_background();
    let target = target_dir(cwd, dir, &ctx.work_tree)?;
    let identity = {
        let repo = ctx.open()?;
        identity_for(&load_registry(), repo.as_ref(), &ctx.work_tree)
    };
    let created_dir = !target.exists();
    fs::create_dir_all(target.join(".oak"))?;
    let mut prepared = Prepared {
        root: target.clone(),
        copy: "full",
        identity,
        source: canonical(&ctx.work_tree),
        cleanup: Some(if created_dir {
            target.clone()
        } else {
            target.join(".oak")
        }),
        source_oak: ctx.oak_dir.clone(),
        source_rows: HashMap::new(),
        seeded: false,
    };
    prepared.copy = copy_database(&ctx.oak_dir, &target.join(".oak"))?;
    prepared.source_rows = clear_checkout_state(&target.join(".oak"))?;
    copy_hooks(&ctx.oak_dir, &target.join(".oak"))?;
    Ok(prepared)
}

/// Copy `oak.db` (and its WAL) while nothing can write it: the source's
/// working-directory lock keeps cooperating CLI writers out, and a SQLite
/// write transaction keeps out everything else. Returns how it was copied.
fn copy_database(source_oak: &Path, target_oak: &Path) -> Result<&'static str> {
    // Only the source's database is read, so a paused pull there is no
    // reason to refuse a new checkout.
    let _lock = WorkdirLock::acquire_during_paused_pull(source_oak)?;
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
fn reflink(from: &Path, to: &Path) -> bool {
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
fn reflink(from: &Path, to: &Path) -> bool {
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
fn reflink(_from: &Path, _to: &Path) -> bool {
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

fn copy_hooks(source_oak: &Path, target_oak: &Path) -> Result<()> {
    fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                copy_dir(&entry.path(), &to.join(entry.file_name()))?;
            } else if kind.is_file() {
                fs::copy(entry.path(), to.join(entry.file_name()))?;
            }
        }
        Ok(())
    }
    let hooks = source_oak.join("hooks");
    if hooks.is_dir() {
        copy_dir(&hooks, &target_oak.join("hooks"))?;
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
    let (name, existing) = match branch {
        Some(name) => {
            super::branch::validate_branch_name(name)?;
            let local = repo.get_branch(name)?.is_some();
            if repo.get_current_branch_name()?.as_deref() == Some(name) {
                return Err(branch_in_use(name, &ctx.work_tree));
            }
            ensure_branch_free(repo.as_ref(), &ctx.work_tree, name)?;
            let existing = local || super::start::remote_branch_exists(repo.as_ref(), name).await;
            (name.to_string(), existing)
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
            (
                super::start::dedupe(repo.as_ref(), &ctx.work_tree, &slug).await?,
                false,
            )
        }
    };
    drop(repo);

    let prepared = prepare(&ctx, cwd, dir)?;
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
}

/// `oak worktree list`.
pub fn list(cwd: &Path, json: bool) -> Result<()> {
    crate::removed_worktrees::sweep_in_background();
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = ctx.open()?;
    let here = canonical(&ctx.work_tree);
    let registry = load_registry();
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
            }
        })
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
            checkout
                .branch
                .clone()
                .unwrap_or_else(|| "(no branch)".to_string())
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
    let registry = load_registry();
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

fn forget(lock: &RegistryLock, target: &Path) -> Result<()> {
    let mut registry = load_registry();
    registry.checkouts.retain(|entry| entry.path != target);
    save_registry(lock, &registry)
}

/// What `oak finish` did with the worktree it ran in.
#[derive(Debug, Serialize)]
pub struct FinishedWorktreeJson {
    pub path: String,
    pub removed: bool,
    /// Why it was kept, when it was: `"keep_worktree"` (asked to),
    /// `"merge_conflicts"` (the branch needs `oak pull` there), or the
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
    let work = unpushed::not_held_in(
        unpushed::local_work(repo.as_ref())?,
        &other_checkouts(repo.as_ref(), root),
    );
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
        return Ok(work.into_iter().map(|work| work.head).collect());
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
    let mut registry = load_registry();
    let (gone, kept): (Vec<Entry>, Vec<Entry>) = registry
        .checkouts
        .drain(..)
        .partition(|entry| !entry.path.join(".oak").is_dir());
    registry.checkouts = kept;
    save_registry(&lock, &registry)?;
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
