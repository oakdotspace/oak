//! `oak worktree add|list|remove|prune` — parallel checkouts of one repository.
//!
//! A worktree is an ordinary, independent checkout made from one you already
//! have. Its `.oak/oak.db` is a copy of the source's, reflinked where the
//! file system can (APFS, btrfs, XFS), so making one is instant and costs
//! almost no disk. The ordinary branch creation then runs inside it. See
//! `docs/worktrees-design.md`.
//!
//! Checkouts are recorded in `~/.config/oak/worktrees.json`. That registry
//! is what lets `add --branch` and `oak switch` refuse a branch another
//! checkout of the same repository has checked out, and what `list`,
//! `remove` and `prune` read.

use std::fs;
use std::path::{Path, PathBuf};

use oak_core::{MetadataKey, OakError, Repository, Result};
use serde::{Deserialize, Serialize};

use crate::output;
use crate::remote_head::RemoteHeadSource;
use crate::resolve::RepoContext;
use crate::workdir_lock::WorkdirLock;

use super::switch::{BranchBase, WorktreePolicy};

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
}

struct RegistryLock {
    _file: fs::File,
}

fn registry_path() -> Option<PathBuf> {
    crate::config_dir::path(REGISTRY_FILE)
}

fn lock_registry() -> Result<RegistryLock> {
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
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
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
            path: source,
            repo: identity.to_string(),
            worktree: false,
        });
    }
    registry.checkouts.push(Entry {
        path: worktree,
        repo: identity.to_string(),
        worktree: true,
    });
    save_registry(&lock, &registry)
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
}

impl Prepared {
    pub(crate) fn keep(mut self) -> Result<PathBuf> {
        register(&self.source, &self.root, &self.identity)?;
        self.cleanup = None;
        Ok(self.root.clone())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(path) = self.cleanup.take() {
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
    };
    prepared.copy = copy_database(&ctx.oak_dir, &target.join(".oak"))?;
    clear_checkout_state(&target.join(".oak"))?;
    copy_hooks(&ctx.oak_dir, &target.join(".oak"))?;
    Ok(prepared)
}

/// Copy `oak.db` (and its WAL) while nothing can write it: the source's
/// working-directory lock keeps cooperating CLI writers out, and a SQLite
/// write transaction keeps out everything else. Returns how it was copied.
fn copy_database(source_oak: &Path, target_oak: &Path) -> Result<&'static str> {
    let _lock = WorkdirLock::acquire(source_oak)?;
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
/// which files on disk match which blobs, and none of them are here.
fn clear_checkout_state(target_oak: &Path) -> Result<()> {
    let conn = rusqlite::Connection::open(target_oak.join("oak.db"))
        .map_err(|e| OakError::Database(e.to_string()))?;
    conn.execute("DELETE FROM stat_cache", [])
        .map_err(|e| OakError::Database(e.to_string()))?;
    Ok(())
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
    recommended_next_commands: Vec<String>,
}

/// `oak worktree add DIR [--branch NAME]`.
pub async fn add(cwd: &Path, dir: &Path, branch: Option<&str>, json: bool) -> Result<()> {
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
    let root = prepared.root.clone();
    let base = {
        let (root, name) = (root.clone(), name.clone());
        tokio::task::spawn_blocking(move || -> Result<Option<BranchBase>> {
            if existing {
                super::switch::run_with_policy(&root, Some(&name), false, WorktreePolicy::Discard)?;
                Ok(None)
            } else {
                Ok(Some(
                    super::switch::create(&root, &name, WorktreePolicy::Discard)?.base,
                ))
            }
        })
        .await
        .map_err(|e| OakError::Io(std::io::Error::other(e)))??
    };
    let copy = prepared.copy;
    let source = prepared.source.clone();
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
    if target.join(".oak").is_dir() {
        if !force {
            check_nothing_to_lose(&target).await?;
        }
        let _lock = WorkdirLock::acquire(&target.join(".oak"))?;
        fs::remove_dir_all(&target)?;
    }
    let lock = lock_registry()?;
    let mut registry = load_registry();
    registry.checkouts.retain(|entry| entry.path != target);
    save_registry(&lock, &registry)?;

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

/// Refuse when the worktree holds uncommitted changes, or its branch has
/// commits the server can't be shown to have.
async fn check_nothing_to_lose(root: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(root)?;
    let repo = ctx.open()?;
    let force = format!(
        "oak worktree remove --force {}",
        output::shell_quote(&root.display().to_string())
    );
    if !super::commit::worktree_is_clean_without_storing_blobs(repo.as_ref(), &ctx.work_tree)? {
        return Err(OakError::DirtyWorkingTree(format!(
            "{} has uncommitted changes. Commit and push them there, or discard them with `{force}`",
            root.display()
        )));
    }
    let Some(branch) = repo.get_current_branch_name()? else {
        return Ok(());
    };
    let Some(local) = repo.get_branch_head(&branch)? else {
        return Ok(());
    };
    // A branch with no commits of its own has nothing to lose.
    if repo.get_branch_head(oak_core::DEFAULT_BRANCH)?.as_ref() == Some(&local) {
        return Ok(());
    }
    let remote = match (
        repo.get_metadata(MetadataKey::RemoteUrl)?
            .and_then(|url| super::push::normalize_remote_url(&url)),
        super::read_repo_identity(repo.as_ref()),
    ) {
        (Some(remote), Ok((owner, name))) => {
            let token = super::credentials::effective_token_for_repository(&remote, repo.as_ref());
            super::push::fetch_remote_branch_head(
                &crate::http::api_client(),
                &remote,
                &format!("{owner}/{name}"),
                &branch,
                token.as_deref(),
            )
            .await
            .ok()
        }
        _ => None,
    };
    match remote {
        Some(Some(head)) if head == local => Ok(()),
        Some(_) => Err(OakError::DirtyWorkingTree(format!(
            "branch '{branch}' in {} has commits the server doesn't. Push them there with `oak push`, or drop them with `{force}`",
            root.display()
        ))),
        None => Err(OakError::DirtyWorkingTree(format!(
            "couldn't ask the server whether branch '{branch}' in {} is pushed. Try again online, or remove it anyway with `{force}`",
            root.display()
        ))),
    }
}

/// `oak worktree prune`: forget checkouts whose folder is gone.
pub fn prune(json: bool) -> Result<()> {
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
