use std::io::IsTerminal;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use dialoguer::{Confirm, Select};
use oak_core::{Hash, IgnorePatterns, Manifest, MetadataKey, OakError, Result};
use oak_core::{Repository, SqliteRepository};

use crate::commands::commit::get_status;
use crate::output;
use crate::resolve::Backend;
use crate::workdir_lock::WorkdirLock;

const MAIN_REFRESH_CACHE_TTL_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreePolicy {
    Carry,
    Discard,
}

impl WorktreePolicy {
    pub fn from_discard_flag(discard: bool) -> Self {
        if discard {
            Self::Discard
        } else {
            Self::Carry
        }
    }
}

/// Switch to a branch or detach HEAD at a specific commit. When `name` is
/// `None` (no argument supplied), prompt the user to pick a branch
/// interactively.
pub fn run(path: &Path, name: Option<&str>, detach: bool) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let root = &ctx.work_tree;
    let repo = ctx.open()?;

    if name.is_none() && detach {
        return Err(OakError::Io(std::io::Error::other(
            "--detach requires a commit hash",
        )));
    }

    if name.is_none() && !is_interactive() {
        return Err(OakError::Io(std::io::Error::other(
            "oak switch needs a branch name in non-interactive mode. Use `oak switch -c` to create a generated branch from latest available main, `oak switch -c --discard` to start clean, or `oak switch NAME` to switch to an existing branch.",
        )));
    }

    // Check for uncommitted changes first
    let (changes, _, _) = get_status(path)?;
    if !changes.is_empty() {
        return Err(OakError::UncommittedChanges);
    }

    // Every path below that touches the working tree materializes a
    // manifest; hold the workdir lock for all of them.
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;

    let name = match name {
        Some(n) => n.to_string(),
        None => select_branch_interactive(repo.as_ref())?,
    };

    let name = name.as_str();

    // `main` only exists on the server. Locally users always work on a
    // feature/personal branch, so reject any attempt to switch to it.
    if !detach && name == "main" {
        return Err(OakError::Io(std::io::Error::other(
            "`main` only exists on the server — work on a personal/feature branch and let the server squash-merge your branch description onto main",
        )));
    }

    if detach {
        // --detach: treat name as a commit hash
        let hash = Hash::from_hex(name)?;
        let commit = repo
            .get_commit(&hash)?
            .ok_or_else(|| OakError::CommitNotFound(hash.to_string()))?;
        let manifest = repo
            .get_manifest(&commit.manifest_hash)?
            .unwrap_or_else(oak_core::Manifest::empty);

        update_working_dir(&lock, root, repo.as_ref(), &manifest)?;

        repo.set_current_branch("")?;
        repo.set_head(&hash)?;

        output::success(&format!("HEAD is now at {} (detached)", hash.short()));
        if let Some(msg) = commit.message.as_deref() {
            output::info(&format!("  {msg}"));
        }
        return Ok(());
    }

    // Try to find as a branch
    if let Some(branch) = repo.get_branch(name)? {
        let head_hash = repo.get_branch_head(&branch.name)?;
        let manifest = if let Some(ref h) = head_hash {
            let commit = repo
                .get_commit(h)?
                .ok_or_else(|| OakError::CommitNotFound(h.to_string()))?;
            repo.get_manifest(&commit.manifest_hash)?
                .unwrap_or_else(oak_core::Manifest::empty)
        } else {
            oak_core::Manifest::empty()
        };

        update_working_dir(&lock, root, repo.as_ref(), &manifest)?;

        repo.set_current_branch(&branch.name)?;
        if let Some(ref h) = head_hash {
            repo.set_head(h)?;
        }

        output::success(&format!("Switched to branch '{}'", branch.name));
        return Ok(());
    }

    // Try to treat as a commit hash (detach automatically)
    let looks_like_hash = Hash::from_hex(name).is_ok();
    if let Ok(hash) = Hash::from_hex(name) {
        if let Some(commit) = repo.get_commit(&hash)? {
            let manifest = repo
                .get_manifest(&commit.manifest_hash)?
                .unwrap_or_else(oak_core::Manifest::empty);

            update_working_dir(&lock, root, repo.as_ref(), &manifest)?;

            repo.set_current_branch("")?;
            repo.set_head(&hash)?;

            output::success(&format!("HEAD is now at {} (detached)", hash.short()));
            if let Some(msg) = commit.message.as_deref() {
                output::info(&format!("  {msg}"));
            }
            return Ok(());
        }
    }

    // Branch doesn't exist. If we're attached to a TTY, offer to create it
    // off either the current branch or the server's main branch. A
    // hash-shaped name is almost certainly a typo'd commit ref, not a new
    // branch — skip the prompt in that case.
    if !looks_like_hash && is_interactive() {
        // Drop the borrow on `repo` before re-opening through `branch::new_branch`,
        // and release the workdir lock — `new_branch` acquires its own.
        drop(repo);
        drop(lock);
        return prompt_create_and_switch(path, &ctx, name);
    }

    Err(OakError::BranchNotFound(format!(
        "'{name}' is not a branch or commit hash"
    )))
}

/// Create a branch and switch to it. This is the implementation behind
/// `oak switch -c <name>`.
pub fn create(path: &Path, name: &str, policy: WorktreePolicy) -> Result<()> {
    create_from_main(path, Some(name), policy)
}

/// Create a generated branch from latest available `main` and switch to it.
///
/// This is the agent-fast path behind `oak switch -c` with no name. If `main`
/// was refreshed recently, use the local head immediately; otherwise try a
/// best-effort remote refresh and fall back to local `main` when offline.
pub fn fresh(path: &Path, policy: WorktreePolicy) -> Result<()> {
    create_from_main(path, None, policy)
}

fn create_from_main(path: &Path, name: Option<&str>, policy: WorktreePolicy) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let root = ctx.work_tree.clone();
    let discard = policy == WorktreePolicy::Discard;

    let (changes, _, _) = get_status(path)?;
    let dirty = !changes.is_empty();

    let main_head = latest_main_head(&ctx)?;

    let repo = ctx.open()?;
    let manifest = manifest_for_head(repo.as_ref(), main_head.as_ref())?;
    let branch_name = match name {
        Some(name) => {
            if name == oak_core::DEFAULT_BRANCH {
                return Err(OakError::Io(std::io::Error::other(
                    "`main` only exists on the server — create a personal/feature branch instead",
                )));
            }
            if repo.get_branch(name)?.is_some() {
                return Err(OakError::BranchAlreadyExists(name.to_string()));
            }
            name.to_string()
        }
        None => super::merge::next_open_personal_branch_name(repo.as_ref())?,
    };
    let branch = oak_core::Branch::new(
        branch_name.clone(),
        None,
        Some(oak_core::DEFAULT_BRANCH.to_string()),
    );

    let materialize_main = discard || (!dirty && main_head.is_some());
    if materialize_main {
        let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
        update_working_dir(&lock, &root, repo.as_ref(), &manifest)?;
    }

    repo.store_branch(&branch)?;
    if let Some(ref head) = main_head {
        repo.set_branch_head(&branch_name, head)?;
        repo.set_head(head)?;
    }
    repo.set_current_branch(&branch_name)?;

    let preserved_worktree = !materialize_main;
    if preserved_worktree {
        // Branch metadata changed without rewriting files. Refresh the shared
        // path-keyed stat cache so carried files hash against the new branch.
        let ignore = IgnorePatterns::new(&root)?;
        crate::commands::commit::scan_working_dir_no_cache(&root, &root, repo.as_ref(), &ignore)?;
    }

    output::success(&format!(
        "Switched to branch '{}{}{}' (parent: main)",
        output::colors::BOLD,
        branch_name,
        output::colors::RESET
    ));
    if let Some(ref head) = main_head {
        output::item(&format!("Starting from main at {}", head.short()));
    } else {
        output::item("Starting from empty main");
    }
    if dirty {
        if discard {
            output::item(&format!(
                "Discarded {} working-tree change(s)",
                changes.len()
            ));
        } else {
            output::item("Preserved current working tree on the new branch");
        }
    } else if preserved_worktree {
        output::item("Preserved current working tree because main has no commits yet");
    }

    Ok(())
}

fn latest_main_head(ctx: &crate::resolve::RepoContext) -> Result<Option<Hash>> {
    let repo = ctx.open()?;
    let has_remote = repo
        .get_metadata(MetadataKey::RemoteUrl)?
        .map(|remote| !remote.trim().is_empty())
        .unwrap_or(false);

    if !has_remote {
        return repo.get_branch_head(oak_core::DEFAULT_BRANCH);
    }

    if main_refresh_is_recent(repo.as_ref())? {
        return repo.get_branch_head(oak_core::DEFAULT_BRANCH);
    }
    drop(repo);

    match &ctx.backend {
        Backend::Sqlite => {
            let db_path = ctx.db_path()?;
            let sqlite_repo = SqliteRepository::open(&db_path)?;
            let rt = tokio::runtime::Runtime::new().map_err(|e| OakError::Http(e.to_string()))?;
            match rt.block_on(super::sync::fetch_parent_from_server(
                &sqlite_repo,
                oak_core::DEFAULT_BRANCH,
            )) {
                Ok(head) => Ok(head),
                Err(err) => {
                    output::warning(&format!(
                        "Could not refresh main from remote ({err}); using local main"
                    ));
                    sqlite_repo.get_branch_head(oak_core::DEFAULT_BRANCH)
                }
            }
        }
        Backend::Git { .. } => {
            output::warning("Remote refresh for git-backed repos is unsupported; using local main");
            let repo = ctx.open()?;
            repo.get_branch_head(oak_core::DEFAULT_BRANCH)
        }
    }
}

fn main_refresh_is_recent(repo: &dyn Repository) -> Result<bool> {
    let Some(raw) = repo.get_metadata(MetadataKey::MainLastCheckedAt)? else {
        return Ok(false);
    };
    let Ok(checked_at) = raw.parse::<u64>() else {
        return Ok(false);
    };
    Ok(unix_now_secs().saturating_sub(checked_at) <= MAIN_REFRESH_CACHE_TTL_SECS)
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn manifest_for_head(repo: &dyn Repository, head: Option<&Hash>) -> Result<Manifest> {
    let Some(head) = head else {
        return Ok(Manifest::empty());
    };

    let commit = repo
        .get_commit(head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    Ok(repo
        .get_manifest(&commit.manifest_hash)?
        .unwrap_or_else(Manifest::empty))
}

fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Prompt the user to pick a branch with `dialoguer::Select`. Used when
/// `oak switch` is invoked without a name argument in an interactive terminal.
fn select_branch_interactive(repo: &dyn Repository) -> Result<String> {
    let branches = repo.list_branches()?;
    if branches.is_empty() {
        return Err(OakError::Io(std::io::Error::other(
            "no branches in this repository",
        )));
    }
    let current = repo.get_current_branch_name().ok().flatten();

    let mut items = Vec::with_capacity(branches.len());
    let mut default_idx = 0;
    for (i, br) in branches.iter().enumerate() {
        let is_current = current.as_deref() == Some(&br.name);
        if is_current {
            default_idx = i;
        }
        let marker = if is_current { "* " } else { "  " };
        let status = br.status.as_str();
        let head_short = repo
            .get_branch_head(&br.name)
            .ok()
            .flatten()
            .map(|h| h.short().to_string())
            .unwrap_or_else(|| "-".to_string());
        let mut line = format!("{}{}  [{}]  {}", marker, br.name, status, head_short);
        if let Some(ref desc) = br.description {
            line.push_str(&format!(" - {desc}"));
        }
        items.push(line);
    }

    let idx = Select::new()
        .with_prompt("Switch to which branch?")
        .items(&items)
        .default(default_idx)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;

    Ok(branches[idx].name.clone())
}

/// Prompt the user to create the missing branch and pick its parent
/// (current branch vs server's `main`). Used by `oak switch <name>` when
/// `<name>` doesn't exist yet.
fn prompt_create_and_switch(
    path: &Path,
    ctx: &crate::resolve::RepoContext,
    name: &str,
) -> Result<()> {
    let create = Confirm::new()
        .with_prompt(format!("Branch '{name}' doesn't exist. Create it?"))
        .default(true)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;

    if !create {
        return Err(OakError::BranchNotFound(format!(
            "'{name}' is not a branch or commit hash"
        )));
    }

    // Re-open the repo to read current branch + remote metadata. Cheap; the
    // db handle is just an in-process file lock.
    let repo = ctx.open()?;
    let current = repo.get_current_branch_name().ok().flatten();
    let has_remote = repo
        .get_metadata(MetadataKey::RemoteUrl)
        .ok()
        .flatten()
        .is_some();
    // Only the SQLite backend can materialize main from the server today —
    // that path needs a `SqliteRepository` to write commit/manifest/blob rows.
    let can_fetch_main = has_remote && matches!(ctx.backend, Backend::Sqlite);
    drop(repo);

    enum ParentKind {
        Current,
        ServerMain,
    }

    let mut options: Vec<String> = Vec::new();
    let mut kinds: Vec<ParentKind> = Vec::new();
    if let Some(ref c) = current {
        options.push(format!("Current branch ('{c}')"));
        kinds.push(ParentKind::Current);
    }
    if can_fetch_main {
        options.push("Server's main branch".to_string());
        kinds.push(ParentKind::ServerMain);
    }

    if options.is_empty() {
        return Err(OakError::Io(std::io::Error::other(
            "no parent available — not on a branch and no remote configured",
        )));
    }

    let idx = if options.len() == 1 {
        0
    } else {
        Select::new()
            .with_prompt("Branch off of?")
            .items(&options)
            .default(0)
            .interact()
            .map_err(|e| OakError::Io(std::io::Error::other(e)))?
    };

    match kinds[idx] {
        ParentKind::Current => super::branch::new_branch(path, name, None, None, None),
        ParentKind::ServerMain => {
            // Fetch main's head + manifest + missing blobs into local
            // storage, then create the branch parented onto `main` and
            // seeded at that head — `branch::new_branch` will rewrite the
            // working tree to match.
            let db_path = ctx.db_path()?;
            let sqlite_repo = SqliteRepository::open(&db_path)?;
            let rt = tokio::runtime::Runtime::new().map_err(|e| OakError::Http(e.to_string()))?;
            let head = rt
                .block_on(super::sync::fetch_parent_from_server(&sqlite_repo, "main"))?
                .ok_or_else(|| OakError::Server("Server has no commits on main yet".to_string()))?;
            drop(sqlite_repo);
            super::branch::new_branch(path, name, None, Some(head.as_str()), Some("main"))
        }
    }
}

/// Update the working directory to fully match a manifest: write every entry,
/// delete untracked leftovers, prune empty dirs, refresh the stat cache.
/// Thin wrapper over [`crate::materialize::apply_manifest`] — the single
/// shared materializer. Errors on a missing blob rather than silently
/// skipping it (a skip leaves a partial tree that the next unattended
/// `oak commit` would record).
pub fn update_working_dir(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    manifest: &oak_core::Manifest,
) -> Result<()> {
    crate::materialize::apply_manifest(
        lock,
        root,
        repo,
        manifest,
        crate::materialize::ApplyOpts::default(),
    )
    .map(|_| ())
}
