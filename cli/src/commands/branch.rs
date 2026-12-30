use std::path::{Path, PathBuf};

use oak_core::{
    Branch, BranchStatus, CloseReason, Hash, MetadataKey, OakError, Repository, Result,
    SqliteRepository,
};
use serde::{Deserialize, Serialize};

use crate::output;

/// Create a new branch.
///
/// Default behavior: parent is the trunk (`main`); the branch is seeded at
/// no specific commit.
///
/// With `from`: seed the branch at the given commit (full hash or short
/// prefix), update the working tree to that commit's manifest, and set
/// HEAD. This is the recovery path for "I need a new branch pinned to a
/// specific commit" — e.g. when local state has drifted from the server
/// and a closed branch is in the way.
pub fn new_branch(
    path: &Path,
    name: &str,
    description: Option<&str>,
    from: Option<&str>,
) -> Result<()> {
    validate_branch_name(name)?;
    let ctx = crate::resolve::resolve(path)?;
    let root = &ctx.work_tree;
    let repo = ctx.open()?;

    if repo.get_branch(name)?.is_some() {
        return Err(OakError::BranchAlreadyExists(name.to_string()));
    }

    // Resolve the seed commit (if any) up front so we fail before mutating
    // state.
    let seed_hash = match from {
        Some(reference) => Some(super::switch::resolve_commit_ref(repo.as_ref(), reference)?),
        None => None,
    };

    // Refuse to clobber uncommitted work when we'd be rewriting the tree. The
    // clean check proves a clean tree by tree hash, without flattening HEAD.
    // The workdir lock is held from the check through the move, so no other
    // Oak writer moves the tree in between.
    let lock = match seed_hash {
        Some(_) => {
            let lock = crate::workdir_lock::WorkdirLock::acquire(&ctx.oak_dir)?;
            if !super::commit::worktree_is_clean_without_storing_blobs(repo.as_ref(), root)? {
                return Err(OakError::UncommittedChanges);
            }
            Some(lock)
        }
        None => None,
    };

    // Every branch parents onto the trunk.
    let parent = Some(oak_core::DEFAULT_BRANCH.to_string());

    // Plan the move to the seed's snapshot and check its blobs before the
    // branch row is stored, so a missing blob leaves no half-created branch
    // behind. The clean tree holds HEAD's snapshot, so the move writes only
    // what differs from it.
    let seed_move = match &seed_hash {
        Some(hash) => {
            let commit = repo
                .get_commit_links(hash)?
                .ok_or_else(|| OakError::CommitNotFound(hash.to_string()))?;
            // A seed whose snapshot isn't stored locally materializes as
            // empty, as it always has.
            let seed_root = if repo.has_tree(&commit.manifest_hash)? {
                commit.manifest_hash
            } else {
                oak_core::Tree::empty_hash()
            };
            let holds = super::switch::WorktreeHolds::after_clean_guard(repo.as_ref())?;
            let move_plan = super::switch::WorkingDirMove::plan(repo.as_ref(), &holds, &seed_root)?;
            move_plan.require_blobs(repo.as_ref())?;
            Some(move_plan)
        }
        None => None,
    };

    let branch = Branch::new(
        name.to_string(),
        description.map(|d| d.to_string()),
        parent.clone(),
    );
    repo.store_branch(&branch)?;
    if let Some(description) = description {
        repo.edit_branch_description(name, description)?;
    }

    if let (Some(hash), Some(move_plan), Some(lock)) = (&seed_hash, &seed_move, &lock) {
        let worktree_update = move_plan.apply(lock, root, repo.as_ref())?;
        repo.set_branch_head(name, hash)?;
        repo.set_head(hash)?;
        repo.set_current_branch(name)?;
        worktree_update.finish();
    }

    repo.set_current_branch(name)?;

    let parent_msg = match parent {
        Some(ref p) => format!(" (parent: '{p}')"),
        None => String::new(),
    };
    match seed_hash {
        Some(h) => output::success(&format!(
            "Created branch '{name}'{parent_msg} at {}",
            h.short()
        )),
        None => output::success(&format!("Created branch '{name}'{parent_msg}")),
    }

    Ok(())
}

pub(crate) fn validate_branch_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        return Err(OakError::InvalidArgument(
            "branch name cannot be empty or have leading/trailing whitespace".to_string(),
        ));
    }
    if name == oak_core::DEFAULT_BRANCH {
        return Err(OakError::InvalidArgument(
            "`main` only exists on the server; create a personal/feature branch instead"
                .to_string(),
        ));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
    {
        return Err(OakError::InvalidArgument(
            "branch name cannot contain whitespace, control characters, or path separators"
                .to_string(),
        ));
    }
    Ok(())
}

/// List all branches in the repository
pub fn list_branches(path: &Path, status: Option<&str>) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;

    let mut branches = repo.list_branches()?;
    if let Some(status) = status.filter(|status| *status != "all") {
        branches.retain(|branch| branch.status.to_string() == status);
    }
    let current = repo.get_current_branch_name()?;

    if branches.is_empty() {
        output::info("No branches");
        return Ok(());
    }

    for br in &branches {
        let is_current = current.as_deref() == Some(&br.name);
        let marker = if is_current { "* " } else { "  " };

        let status_color = match br.status {
            BranchStatus::Open => output::colors::GREEN,
            BranchStatus::Closed => output::colors::DIM,
        };
        let status_str = format!("{}{}{}", status_color, br.status, output::colors::RESET);

        let name_display = if is_current {
            format!(
                "{}{}{}{}",
                output::colors::GREEN,
                output::colors::BOLD,
                br.name,
                output::colors::RESET
            )
        } else {
            br.name.clone()
        };

        let mut line = format!("{marker}{name_display} [{status_str}]");

        if let Some(ref desc) = crate::crypt_state::readable(repo.as_ref(), br.description.clone())
        {
            line.push_str(&format!(" - {desc}"));
        }

        if let Some(ref parent) = br.parent_branch {
            line.push_str(&format!(
                " {}(parent: {}){}",
                output::colors::DIM,
                parent,
                output::colors::RESET
            ));
        }

        // Show head hash if present
        if let Ok(Some(head)) = repo.get_branch_head(&br.name) {
            line.push_str(&format!(
                " {}[head: {}]{}",
                output::colors::CYAN,
                head.short(),
                output::colors::RESET
            ));
        }

        output::print_line(&line);
    }

    Ok(())
}

pub fn show_current_branch(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    output::print_line(repo.get_current_branch_name()?.as_deref().unwrap_or(""));
    Ok(())
}

/// List all branches as one JSON document on stdout.
pub fn list_branches_json(path: &Path, status: Option<&str>) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let mut branches = branch_json_rows(repo.as_ref())?;
    if let Some(status) = status.filter(|status| *status != "all") {
        branches.retain(|branch| branch.status == status);
    }
    for branch in &mut branches {
        branch.schema_version = None;
    }
    output::print_json(&output::BranchListJson {
        next_cursor: None,
        recommended_next_commands: Vec::new(),
        schema_version: output::BRANCH_LIST_SCHEMA_VERSION,
        kind: "branch_list",
        remote: false,
        branches,
    })
}

/// Which part of the remote's branch list `oak branch list --remote` reads.
pub struct RemoteListPage {
    /// At most this many branches, or every one when `None` (`--all`).
    pub limit: Option<usize>,
    /// The `next_cursor` of an earlier list.
    pub after: Option<String>,
}

/// List branch metadata directly from the configured remote without switching
/// or materializing any worktree files.
pub async fn list_remote_branches_json(
    path: &Path,
    status: Option<&str>,
    page: RemoteListPage,
    ready: bool,
) -> Result<()> {
    let remote = RemoteWorkspace::open(path)?.remote;
    let status = status.unwrap_or("open");
    let (mut branches, next_cursor) = match page.limit {
        None => (
            fetch_remote_branches_filtered(&remote, status, ready).await?,
            None,
        ),
        Some(limit) => {
            fetch_remote_branches_page(&remote, status, limit, page.after, ready).await?
        }
    };
    // An older server ignores `ready` and lists every branch.
    if ready {
        branches.retain(|branch| branch.ready);
    }
    let recommended_next_commands = next_cursor
        .iter()
        .map(|cursor| {
            let mut command = String::from("oak branch list --remote");
            if ready {
                command.push_str(" --ready");
            }
            if status != "open" {
                command.push_str(&format!(" --status {status}"));
            }
            if let Some(limit) = page.limit.filter(|limit| *limit != 1000) {
                command.push_str(&format!(" --limit {limit}"));
            }
            command.push_str(&format!(" --after {}", crate::output::shell_quote(cursor)));
            command
        })
        .collect();
    output::print_json(&output::BranchListJson {
        schema_version: output::BRANCH_LIST_SCHEMA_VERSION,
        kind: "branch_list",
        remote: true,
        branches: branches
            .into_iter()
            .map(|branch| RemoteBranchJson {
                schema_version: None,
                ..RemoteBranchJson::from(branch)
            })
            .collect(),
        next_cursor,
        recommended_next_commands,
    })
}

/// Close a branch, preventing further commits.
///
/// If the repo is linked to a remote, best-effort sync the branch row so the
/// server sees the status-only change even when there are no commits to push.
pub async fn close_branch(
    path: &Path,
    name: &str,
    close_reason: Option<CloseReason>,
) -> Result<()> {
    close_branch_inner(path, name, close_reason, false).await
}

/// Close a local branch and emit machine-readable JSON.
pub async fn close_branch_json(
    path: &Path,
    name: &str,
    close_reason: Option<CloseReason>,
) -> Result<()> {
    close_branch_inner(path, name, close_reason, true).await
}

async fn close_branch_inner(
    path: &Path,
    name: &str,
    close_reason: Option<CloseReason>,
    json: bool,
) -> Result<()> {
    super::branch_close::refuse_closing_main(name)?;
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;

    let _br = repo
        .get_branch(name)?
        .ok_or_else(|| OakError::BranchNotFound(name.to_string()))?;

    repo.close_branch(name, close_reason.clone())?;

    if json {
        output::print_json(&close_branch_json_payload(
            name,
            close_reason.clone(),
            false,
            repo.get_current_branch_name()?,
        ))?;
    } else {
        output::success(&format!("Closed branch '{name}'"));
    }
    let was_current = repo.get_current_branch_name()?.as_deref() == Some(name);

    let close_retry = format!(
        "Run `oak close --remote --json -- {}` to retry",
        crate::output::shell_quote(name)
    );
    sync_branch_metadata_to_server(
        repo.as_ref(),
        name,
        "Branch status synced to server",
        "couldn't sync branch status to server",
        &close_retry,
        !json,
    )
    .await;
    if was_current && !json {
        output::item("Next: oak switch -c");
    }

    Ok(())
}

/// Close a branch on the configured remote without switching to it.
///
/// This mirrors the remote branch row into local metadata so the existing
/// metadata-only push path can sync the closed status. It intentionally does
/// not set the current branch, HEAD, or materialize files.
pub async fn close_remote_branch_json(
    path: &Path,
    name: &str,
    close_reason: Option<CloseReason>,
) -> Result<()> {
    super::branch_close::refuse_closing_main(name)?;
    let workspace = RemoteWorkspace::open(path)?;
    let repo = workspace.repo;
    let remote = workspace.remote;
    let observed_generation = repo.description_generation()?;
    let mut branches =
        fetch_remote_branches_named(&remote, &[name, oak_core::DEFAULT_BRANCH]).await?;
    let relation = store_remote_branch_metadata(
        &repo,
        &mut branches,
        name,
        Some(BranchStatus::Closed),
        close_reason.clone(),
        observed_generation,
    )?;

    push_branch_metadata(&repo, &remote, name, "couldn't close remote branch").await?;

    let mut payload = close_branch_json_payload(
        name,
        close_reason.clone(),
        true,
        repo.get_current_branch_name()?,
    );
    annotate_local_head(&mut payload, name, &relation);
    output::print_json(&payload)
}

/// Report (never repair) local-only commits kept on a remotely closed branch.
pub(crate) fn annotate_local_head(
    payload: &mut serde_json::Value,
    name: &str,
    relation: &LocalHeadRelation,
) {
    payload["local_head"] = serde_json::to_value(relation).unwrap_or_default();
    if let LocalHeadRelation::LocalAhead { local_ahead } = relation {
        payload["local_ahead"] = (*local_ahead).into();
    }
    if relation.has_local_only_commits() {
        payload["local_only_commits"] = true.into();
        if let Some(commands) = payload["recommended_next_commands"].as_array_mut() {
            commands.insert(
                0,
                serde_json::Value::String(format!(
                    "oak branch show {} --json",
                    crate::output::shell_quote(name)
                )),
            );
        }
    }
}

/// Show detailed information about a branch
/// The branch checked out here.
pub fn current_name(path: &Path) -> Result<String> {
    crate::resolve::resolve(path)?
        .open()?
        .get_current_branch_name()?
        .ok_or_else(|| OakError::InvalidArgument("no branch is checked out here".to_string()))
}

pub fn show_branch(path: &Path, name: &str) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;

    let br = repo
        .get_branch(name)?
        .ok_or_else(|| OakError::BranchNotFound(name.to_string()))?;

    let current = repo.get_current_branch_name()?;
    let is_current = current.as_deref() == Some(name);

    output::header(&br.name);

    let status_color = match br.status {
        BranchStatus::Open => output::colors::GREEN,
        BranchStatus::Closed => output::colors::DIM,
    };
    let status_display = format!(
        "{}{}{}{}",
        status_color,
        output::colors::BOLD,
        br.status,
        output::colors::RESET
    );
    output::detail("status:", &status_display);

    if let Some(ref desc) = crate::crypt_state::readable(repo.as_ref(), br.description.clone()) {
        output::detail("description:", desc);
    }

    if let Some(ref parent) = br.parent_branch {
        output::detail("parent:", parent);
    }

    if br.status == BranchStatus::Closed {
        if let Some(reason) = br.close_reason {
            output::detail("close reason:", reason.as_str());
        }
    }

    output::detail(
        "created:",
        &br.created_at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
    );

    if is_current {
        output::detail(
            "",
            &format!(
                "{}{}current branch{}",
                output::colors::GREEN,
                output::colors::BOLD,
                output::colors::RESET,
            ),
        );
    }

    // Show head info
    if let Some(head_hash) = repo.get_branch_head(name)? {
        output::detail(
            "head:",
            &format!(
                "{}{}{}",
                output::colors::CYAN,
                head_hash.short(),
                output::colors::RESET,
            ),
        );
    } else {
        output::detail(
            "head:",
            &format!("{}(none){}", output::colors::DIM, output::colors::RESET,),
        );
    }

    // Show commits
    let commits = repo.get_commits_for_branch(name)?;
    if commits.is_empty() {
        output::blank();
        output::print_line(&format!(
            "{}No commits in this branch{}",
            output::colors::DIM,
            output::colors::RESET,
        ));
    } else {
        output::blank();
        output::header(&format!("Commits ({})", commits.len()));
        for commit in &commits {
            let mut commit = commit.clone();
            crate::crypt_state::readable_commit(repo.as_ref(), &mut commit)?;
            output::item(&format!(
                "{}{}{} {} {}{}{}",
                output::colors::CYAN,
                commit.hash.short(),
                output::colors::RESET,
                commit.timestamp.format("%Y-%m-%d %H:%M"),
                output::colors::DIM,
                commit.message.as_deref().unwrap_or(""),
                output::colors::RESET,
            ));
            for file in &commit.files {
                output::print_line(&format!(
                    "    {}",
                    output::format_change_type(file.change_type, &file.path)
                ));
            }
        }
    }

    Ok(())
}

/// Show one branch as JSON.
pub fn show_branch_json(path: &Path, name: &str) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let branch = repo
        .get_branch(name)?
        .ok_or_else(|| OakError::BranchNotFound(name.to_string()))?;
    let current = repo.get_current_branch_name()?;
    let identity =
        super::RepoIdentityJson::from_repo(repo.as_ref(), Some(&ctx.work_tree), Some(name))?;
    let branch = branch_json_row(repo.as_ref(), branch, current.as_deref())?;
    output::print_json(&output::BranchShowJson { branch, identity })
}

/// Show one branch from the configured remote without switching to it.
pub async fn show_remote_branch_json(path: &Path, name: &str) -> Result<()> {
    let workspace = RemoteWorkspace::open(path)?;
    let remote = workspace.remote;
    let branch = fetch_remote_branch(&remote, name)
        .await?
        .ok_or_else(|| OakError::BranchNotFound(name.to_string()))?;
    let identity = super::RepoIdentityJson::from_parts(
        Some(remote.remote_url.clone()),
        Some(remote.owner.clone()),
        Some(remote.repo_name.clone()),
        Some(&workspace.work_tree),
        Some(name),
    );
    output::print_json(&RemoteBranchShowJson {
        branch: RemoteBranchJson::from(branch),
        identity,
    })
}

#[derive(Debug, Serialize)]
struct RemoteBranchShowJson {
    #[serde(flatten)]
    branch: RemoteBranchJson,
    #[serde(flatten)]
    identity: super::RepoIdentityJson,
}

fn branch_json_rows(repo: &dyn oak_core::Repository) -> Result<Vec<output::BranchJson>> {
    let branches = repo.list_branches()?;
    let current = repo.get_current_branch_name()?;

    branches
        .into_iter()
        .map(|br| branch_json_row(repo, br, current.as_deref()))
        .collect()
}

fn branch_json_row(
    repo: &dyn oak_core::Repository,
    branch: Branch,
    current: Option<&str>,
) -> Result<output::BranchJson> {
    let head = repo.get_branch_head(&branch.name)?.map(|h| h.to_string());
    Ok(output::BranchJson {
        schema_version: Some(crate::work_state::SCHEMA_VERSION),
        current: current == Some(branch.name.as_str()),
        name: branch.name,
        head,
        description: crate::crypt_state::readable(repo, branch.description),
        status: branch.status.as_str().to_string(),
        close_reason: branch.close_reason.as_ref().map(|r| r.as_str().to_string()),
        created_at: branch.created_at.to_rfc3339(),
    })
}

fn close_branch_json_payload(
    name: &str,
    close_reason: Option<CloseReason>,
    remote: bool,
    current_branch: Option<String>,
) -> serde_json::Value {
    let mut next = vec![if remote {
        "oak branch list --remote --status open --json"
    } else {
        "oak branch list --status closed --json"
    }];
    // Nothing can be committed on the closed branch.
    if current_branch.as_deref() == Some(name) {
        next.push("oak switch -c");
    }
    serde_json::json!({
        "schema_version": crate::work_state::SCHEMA_VERSION,
        "branch": name,
        "status": "closed",
        "close_reason": close_reason.as_ref().map(|r| r.as_str()),
        "remote": remote,
        "current_branch": current_branch,
        "recommended_next_commands": next
    })
}

#[derive(Clone)]
pub(crate) struct RemoteIdentity {
    pub remote_url: String,
    pub owner: String,
    pub repo_name: String,
    pub token: Option<String>,
}

impl std::fmt::Debug for RemoteIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteIdentity")
            .field("remote_url", &self.remote_url)
            .field("owner", &self.owner)
            .field("repo_name", &self.repo_name)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

pub(crate) struct RemoteWorkspace {
    pub repo: SqliteRepository,
    pub remote: RemoteIdentity,
    pub work_tree: PathBuf,
}

impl RemoteWorkspace {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let ctx = crate::resolve::resolve(path)?;
        let repo = SqliteRepository::open(&ctx.db_path()?)?;
        let remote = RemoteIdentity::from_repo(&repo)?;
        Ok(Self {
            repo,
            remote,
            work_tree: ctx.work_tree,
        })
    }
}

impl RemoteIdentity {
    pub(crate) fn from_repo(repo: &dyn Repository) -> Result<Self> {
        let remote_url = repo
            .get_metadata(MetadataKey::RemoteUrl)?
            .ok_or_else(|| {
                OakError::Refused(
                    "This repository isn't on a server yet. Run `oak push --repo ORG/REPO` to put it there."
                        .to_string(),
                )
            })?;
        let owner = repo.get_metadata(MetadataKey::RepoOwner)?.ok_or_else(|| {
            OakError::Server("This checkout doesn't record which organization its repository is in. Run `oak push --repo ORG/REPO` to link it.".to_string())
        })?;
        let repo_name = repo.get_metadata(MetadataKey::RepoName)?.ok_or_else(|| {
            OakError::Server("This checkout doesn't record its repository's name. Run `oak push --repo ORG/REPO` to link it.".to_string())
        })?;
        let token = super::credentials::effective_token_for_repository(&remote_url, repo);
        Ok(Self {
            remote_url: remote_url.trim_end_matches('/').to_string(),
            owner,
            repo_name,
            token,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RemoteBranchData {
    pub name: String,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parent_branch: Option<String>,
    #[serde(default = "default_branch_status")]
    pub status: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub close_reason: Option<String>,
    /// Marked ready at its current head. Absent from older servers.
    #[serde(default)]
    pub ready: bool,
}

fn default_branch_status() -> String {
    "open".to_string()
}

#[derive(Deserialize)]
struct RemoteBranchList {
    branches: Vec<RemoteBranchData>,
    /// Set by servers that page the list while more branches follow.
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Serialize)]
struct RemoteBranchJson {
    /// Set on `branch show --remote`; list rows leave it to the list document.
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_version: Option<u32>,
    name: String,
    head: Option<String>,
    description: Option<String>,
    parent_branch: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    close_reason: Option<String>,
    created_at: Option<String>,
    /// Marked ready to merge at its current head (`oak ready`, `oak finish`).
    ready: bool,
    current: bool,
    remote: bool,
}

impl From<RemoteBranchData> for RemoteBranchJson {
    fn from(branch: RemoteBranchData) -> Self {
        Self {
            schema_version: Some(crate::work_state::SCHEMA_VERSION),
            name: branch.name,
            head: branch.head,
            description: branch.description,
            parent_branch: branch.parent_branch,
            status: branch.status,
            close_reason: branch.close_reason,
            created_at: branch.created_at,
            ready: branch.ready,
            current: false,
            remote: true,
        }
    }
}

/// Every branch on the remote, open and closed. Servers that page the list
/// are read page by page; older ones answer everything at once.
pub(crate) async fn fetch_remote_branches(
    remote: &RemoteIdentity,
) -> Result<Vec<RemoteBranchData>> {
    fetch_remote_branches_with_status(remote, "all").await
}

/// The remote's branches with this status (`open`, `closed` or `all`).
pub(crate) async fn fetch_remote_branches_with_status(
    remote: &RemoteIdentity,
    status: &str,
) -> Result<Vec<RemoteBranchData>> {
    fetch_remote_branches_filtered(remote, status, false).await
}

/// The remote's branches with this status, only ready ones when `ready`
/// (an older server ignores that and answers them all).
async fn fetch_remote_branches_filtered(
    remote: &RemoteIdentity,
    status: &str,
    ready: bool,
) -> Result<Vec<RemoteBranchData>> {
    let mut branches = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut params = vec![("status", status.to_string())];
        if ready {
            params.push(("ready", "true".to_string()));
        }
        if let Some(cursor) = after.take() {
            params.push(("after", cursor));
        }
        let page = fetch_remote_branch_page(remote, &params).await?;
        branches.extend(page.branches);
        match page.next_cursor {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    // An older server ignores `status` and answers every branch.
    if status != "all" {
        branches.retain(|branch| branch.status == status);
    }
    Ok(branches)
}

/// Up to `limit` branches with this status, most recently active first,
/// from `after`, and the cursor of what follows them, if anything does.
/// Only ready ones when `ready`.
async fn fetch_remote_branches_page(
    remote: &RemoteIdentity,
    status: &str,
    limit: usize,
    mut after: Option<String>,
    ready: bool,
) -> Result<(Vec<RemoteBranchData>, Option<String>)> {
    let mut branches = Vec::new();
    loop {
        let want = limit.saturating_sub(branches.len()).clamp(1, 1000);
        let mut params = vec![("status", status.to_string()), ("limit", want.to_string())];
        if ready {
            params.push(("ready", "true".to_string()));
        }
        if let Some(cursor) = after.take() {
            params.push(("after", cursor));
        }
        let page = fetch_remote_branch_page(remote, &params).await?;
        let mut rows = page.branches;
        // An older server ignores `status` and `limit` and answers every
        // branch on one page.
        if status != "all" {
            rows.retain(|branch| branch.status == status);
        }
        branches.extend(rows);
        match page.next_cursor {
            Some(cursor) if branches.len() < limit => after = Some(cursor),
            Some(cursor) => return Ok((branches, Some(cursor))),
            None => {
                branches.truncate(limit);
                return Ok((branches, None));
            }
        }
    }
}

/// One branch on the remote, whatever its status, or `None` when it isn't
/// there.
pub(crate) async fn fetch_remote_branch(
    remote: &RemoteIdentity,
    name: &str,
) -> Result<Option<RemoteBranchData>> {
    let page = fetch_remote_branch_page(remote, &[("name", name.to_string())]).await?;
    // An older server ignores `name` and answers every branch.
    Ok(page.branches.into_iter().find(|branch| branch.name == name))
}

/// These branches on the remote, each looked up by name; missing ones are
/// left out.
pub(crate) async fn fetch_remote_branches_named(
    remote: &RemoteIdentity,
    names: &[&str],
) -> Result<Vec<RemoteBranchData>> {
    let mut branches = Vec::new();
    for name in names {
        if let Some(branch) = fetch_remote_branch(remote, name).await? {
            branches.push(branch);
        }
    }
    Ok(branches)
}

async fn fetch_remote_branch_page(
    remote: &RemoteIdentity,
    params: &[(&str, String)],
) -> Result<RemoteBranchList> {
    let client = crate::http::api_client();
    let url = format!(
        "{}/api/{}/{}/branches",
        remote.remote_url, remote.owner, remote.repo_name
    );
    let mut req = client.get(&url).query(params);
    if let Some(token) = remote.token.as_deref() {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    resp.json().await.map_err(|e| OakError::Http(e.to_string()))
}

/// How the local head of a branch relates to the remote head observed while
/// mirroring remote metadata. Mirroring only ever fast-forwards a local head;
/// it never moves one that is ahead of or diverged from the remote, because
/// that would orphan local-only commits (their files would then read as
/// uncommitted changes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "relation")]
pub(crate) enum LocalHeadRelation {
    /// No local head, or the remote head is not stored locally: nothing moved.
    Untracked,
    Same,
    /// The local head was an ancestor of the remote head and was advanced.
    FastForwarded,
    /// The local head is ahead by `local_ahead` commits; it was kept.
    LocalAhead {
        local_ahead: usize,
    },
    /// Neither head contains the other (or ancestry could not be proven
    /// within the walk bound); the local head was kept.
    Diverged,
}

impl LocalHeadRelation {
    /// Local commits the remote does not have, when that is known.
    pub(crate) fn has_local_only_commits(&self) -> bool {
        matches!(
            self,
            LocalHeadRelation::LocalAhead { .. } | LocalHeadRelation::Diverged
        )
    }
}

/// Bound on commits walked when proving ancestry between two heads.
const HEAD_ANCESTRY_WALK_LIMIT: usize = 100_000;

/// Distance from `descendant` back to `ancestor` along any parent edge, or
/// `None` when `ancestor` is not reachable within the walk bound.
pub(crate) fn ancestry_distance(
    repo: &SqliteRepository,
    descendant: &Hash,
    ancestor: &Hash,
) -> Option<usize> {
    let mut seen = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::from([(descendant.clone(), 0usize)]);
    while let Some((hash, depth)) = queue.pop_front() {
        if &hash == ancestor {
            return Some(depth);
        }
        if !seen.insert(hash.clone()) || seen.len() > HEAD_ANCESTRY_WALK_LIMIT {
            if seen.len() > HEAD_ANCESTRY_WALK_LIMIT {
                return None;
            }
            continue;
        }
        let Ok(Some(commit)) = repo.get_commit(&hash) else {
            continue;
        };
        for parent in [commit.parent_hash, commit.merge_parent_hash]
            .into_iter()
            .flatten()
        {
            queue.push_back((parent, depth + 1));
        }
    }
    None
}

/// Advance `branch`'s local head to `remote_head` only when that is a
/// fast-forward; report the relation either way.
fn reconcile_local_head(
    repo: &SqliteRepository,
    branch: &str,
    remote_head: Option<&str>,
) -> Result<LocalHeadRelation> {
    let Some(remote) = remote_head.and_then(|head| Hash::from_hex(head).ok()) else {
        return Ok(LocalHeadRelation::Untracked);
    };
    if repo.get_commit(&remote)?.is_none() {
        return Ok(LocalHeadRelation::Untracked);
    }
    let Some(local) = repo.get_branch_head(branch)? else {
        repo.set_branch_head(branch, &remote)?;
        return Ok(LocalHeadRelation::Untracked);
    };
    if local == remote {
        return Ok(LocalHeadRelation::Same);
    }
    if ancestry_distance(repo, &remote, &local).is_some() {
        repo.set_branch_head(branch, &remote)?;
        return Ok(LocalHeadRelation::FastForwarded);
    }
    Ok(match ancestry_distance(repo, &local, &remote) {
        Some(local_ahead) => LocalHeadRelation::LocalAhead { local_ahead },
        None => LocalHeadRelation::Diverged,
    })
}

/// Mirror the remote rows for `branch_name` (and `main`) into local metadata.
/// Returns how `branch_name`'s local head relates to the remote head; local
/// heads are only ever fast-forwarded, never moved backwards or sideways.
pub(crate) fn store_remote_branch_metadata(
    repo: &SqliteRepository,
    branches: &mut [RemoteBranchData],
    branch_name: &str,
    status_override: Option<BranchStatus>,
    close_reason_override: Option<CloseReason>,
    observed_generation: i64,
) -> Result<LocalHeadRelation> {
    let mut target_relation = LocalHeadRelation::Untracked;
    branches.sort_by_key(|branch| {
        if branch.name == branch_name {
            1
        } else if branch.name == oak_core::DEFAULT_BRANCH {
            0
        } else {
            2
        }
    });

    for branch in branches {
        if branch.name != branch_name && branch.name != oak_core::DEFAULT_BRANCH {
            continue;
        }
        let status = if branch.name == branch_name {
            status_override.unwrap_or_else(|| BranchStatus::from_db_str(&branch.status))
        } else {
            BranchStatus::from_db_str(&branch.status)
        };
        let created_at = branch
            .created_at
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now);
        let parent_branch = if branch.parent_branch.as_deref() == Some(&branch.name) {
            None
        } else {
            branch.parent_branch.clone()
        };
        let close_reason = if branch.name == branch_name {
            close_reason_override.clone().or_else(|| {
                branch
                    .close_reason
                    .as_deref()
                    .map(CloseReason::parse)
                    .transpose()
                    .ok()
                    .flatten()
            })
        } else {
            branch
                .close_reason
                .as_deref()
                .map(CloseReason::parse)
                .transpose()
                .ok()
                .flatten()
        };
        repo.upsert_branch_metadata_at_generation(
            &Branch {
                name: branch.name.clone(),
                description: branch.description.clone(),
                parent_branch,
                status,
                close_reason,
                created_at,
            },
            observed_generation,
        )?;
        let relation = reconcile_local_head(repo, &branch.name, branch.head.as_deref())?;
        if branch.name == branch_name {
            target_relation = relation;
        }
    }

    if repo.get_branch(branch_name)?.is_none() {
        return Err(OakError::BranchNotFound(branch_name.to_string()));
    }
    if status_override == Some(BranchStatus::Closed) {
        repo.close_branch(branch_name, close_reason_override)?;
    }
    Ok(target_relation)
}

async fn push_branch_metadata(
    repo: &dyn Repository,
    remote: &RemoteIdentity,
    branch_name: &str,
    error_action: &str,
) -> Result<()> {
    super::push::push_branch_metadata(
        repo,
        &remote.remote_url,
        &remote.owner,
        &remote.repo_name,
        branch_name,
        remote.token.as_deref(),
    )
    .await
    .map_err(|e| OakError::Server(format!("{error_action}: {e}")))?;
    Ok(())
}

/// Edit the current branch's description.
pub async fn edit_current_branch(path: &Path, description: &str) -> Result<()> {
    edit_current_branch_with_outcome(path, description, true)
        .await
        .map(|_| ())
}

/// `oak desc --json`: save the description locally, attempt the remote sync,
/// and return a receipt that keeps local and remote truth separate (fb-434).
/// A local save failure is an error; a remote sync failure is not (the local
/// save stuck), but it is reported as `remote_synced: false` or `"unknown"`
/// and never as synced.
pub async fn edit_current_branch_json(
    path: &Path,
    description: &str,
    retry_command: Option<String>,
) -> Result<DescReceiptJson> {
    let (branch, outcome) = edit_current_branch_with_outcome(path, description, false).await?;
    Ok(DescReceiptJson::new(
        branch,
        description,
        &outcome,
        retry_command,
    ))
}

async fn edit_current_branch_with_outcome(
    path: &Path,
    description: &str,
    human: bool,
) -> Result<(String, MetadataSyncOutcome)> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let name = current_branch_for_description(repo.as_ref())?;

    repo.get_branch(&name)?
        .ok_or_else(|| OakError::BranchNotFound(name.clone()))?;

    let stored =
        crate::crypt_state::seal_description(repo.as_ref(), &ctx.work_tree, &name, description)?;
    repo.edit_branch_description(&name, &stored)?;

    if human {
        output::success(&format!("Updated description for branch '{name}'"));
    }

    let outcome = sync_branch_metadata_to_server(
        repo.as_ref(),
        &name,
        "Description synced to server",
        "couldn't sync to server",
        DESC_RETRY_HINT,
        human,
    )
    .await;

    Ok((name, outcome))
}

/// `oak desc --private PATH`: the note of one encrypted path.
pub async fn set_note_current_branch(
    path: &Path,
    encrypted: &str,
    text: &str,
    json: bool,
) -> Result<()> {
    let receipt = set_note_with(path, encrypted, text, !json).await?;
    if json {
        output::print_json(&receipt)?;
    }
    Ok(())
}

/// [`set_note_current_branch`] as a receipt, printing nothing.
pub async fn set_note_receipt(path: &Path, encrypted: &str, text: &str) -> Result<DescReceiptJson> {
    set_note_with(path, encrypted, text, false).await
}

async fn set_note_with(
    path: &Path,
    encrypted: &str,
    text: &str,
    human: bool,
) -> Result<DescReceiptJson> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let name = current_branch_for_description(repo.as_ref())?;
    let stored = crate::crypt_state::set_note(repo.as_ref(), &name, encrypted, text)?;
    repo.edit_branch_description(&name, &stored)?;
    if human {
        output::success(&format!(
            "Set the encrypted note for {encrypted} on '{name}'"
        ));
    }
    let outcome = sync_branch_metadata_to_server(
        repo.as_ref(),
        &name,
        "Description synced to server",
        "couldn't sync to server",
        DESC_RETRY_HINT,
        human,
    )
    .await;
    let shown = crate::crypt_state::readable_message(repo.as_ref(), &stored);
    Ok(DescReceiptJson::new(name, &shown, &outcome, None))
}

fn current_branch_for_description(repo: &dyn Repository) -> Result<String> {
    let name = repo.get_current_branch_name()?.ok_or_else(|| {
        OakError::Io(std::io::Error::other(
            "No current branch set; switch to a branch before setting a description",
        ))
    })?;
    if name.is_empty() {
        return Err(OakError::Io(std::io::Error::other(
            "HEAD is detached; switch to a branch before setting a description",
        )));
    }
    Ok(name)
}

/// Where `oak desc --append` got the description it appended to (fb-388).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DescAppendBase {
    /// The remote branch row carried exactly the local description.
    RemoteMatch,
    /// The remote has no row for this branch yet; nothing to overwrite.
    NoRemoteBranch,
    /// The checkout has no remote; the append is local only.
    NotLinked,
}

/// `append` block of the `oak desc --append --json` receipt.
#[derive(Debug, Serialize)]
pub struct DescAppendJson {
    /// How the base description was verified before appending.
    pub base: DescAppendBase,
    /// The description the text was appended to (null when there was none).
    pub previous_description: Option<String>,
    /// The appended text, verbatim.
    pub appended: String,
}

/// What a read-only probe learned about the remote row for one branch.
enum RemoteDescriptionProbe {
    /// The branch exists remotely with this description.
    Found(Option<String>),
    /// The server answered and has no row for the branch.
    Absent,
}

fn normalize_description(description: Option<String>) -> Option<String> {
    description.filter(|text| !text.is_empty())
}

/// Read-only lookup of a branch's remote description. Uses the branch list;
/// servers without that route (older `oak serve` releases) answer the same
/// question through the pull endpoint's branch row, scoped by `since` to the
/// local branch head so the response stays small. Never writes locally.
async fn probe_remote_description(
    remote: &RemoteIdentity,
    branch: &str,
    local_head: Option<&oak_core::Hash>,
) -> Result<RemoteDescriptionProbe> {
    let client = crate::http::api_client();
    let with_token = |req: reqwest::RequestBuilder| match remote.token.as_deref() {
        Some(token) => req.header("authorization", format!("Bearer {token}")),
        None => req,
    };
    let list_url = format!(
        "{}/api/{}/{}/branches",
        remote.remote_url, remote.owner, remote.repo_name
    );
    let resp = with_token(client.get(&list_url).query(&[("name", branch)]))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if resp.status().is_success() {
        let list: RemoteBranchList = resp
            .json()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        return Ok(
            match list.branches.into_iter().find(|row| row.name == branch) {
                Some(row) => RemoteDescriptionProbe::Found(normalize_description(row.description)),
                None => RemoteDescriptionProbe::Absent,
            },
        );
    }
    if !matches!(resp.status().as_u16(), 404 | 405) {
        return Err(crate::http::server_error(resp).await);
    }

    let mut pull_url = format!(
        "{}/api/{}/{}/pull?branch_name={}",
        remote.remote_url,
        remote.owner,
        remote.repo_name,
        oak_core::urlencoding::encode(branch)
    );
    match local_head {
        Some(head) => pull_url.push_str(&format!("&since={head}")),
        None => pull_url.push_str("&depth=1"),
    }
    let resp = with_token(client.get(&pull_url))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    let row = body
        .get("branch")
        .filter(|row| row.get("name").and_then(|name| name.as_str()) == Some(branch));
    Ok(match row {
        Some(row) => RemoteDescriptionProbe::Found(normalize_description(
            row.get("description")
                .and_then(|value| value.as_str())
                .map(str::to_string),
        )),
        None => RemoteDescriptionProbe::Absent,
    })
}

fn description_stale(
    branch: &str,
    state: oak_core::DescriptionStaleState,
    message: String,
) -> OakError {
    let quoted = crate::output::shell_quote(branch);
    use oak_core::DescriptionStaleState as State;
    let refresh_commands = match state {
        State::RemoteChanged => vec![
            "oak pull --branch-only --json".to_string(),
            format!("oak branch show --remote --json -- {quoted}"),
        ],
        State::PendingLocalEdit | State::RemoteUnverified | State::LocalChanged => vec![
            format!("oak branch show --remote --json -- {quoted}"),
            "oak status --json".to_string(),
        ],
    };
    OakError::DescriptionStale {
        branch: branch.to_string(),
        state,
        message,
        refresh_commands,
    }
}

/// `oak desc --append`: append `addition` (after a blank line) to the current
/// branch description, refusing instead of clobbering when the local copy is
/// not a verified image of the remote one (fb-388).
pub async fn append_current_branch(path: &Path, addition: &str) -> Result<()> {
    append_current_branch_with_outcome(path, addition, true)
        .await
        .map(|_| ())
}

/// `oak desc --append --json`: the L1 description receipt plus an `append`
/// block naming how the base was verified.
pub async fn append_current_branch_json(path: &Path, addition: &str) -> Result<DescReceiptJson> {
    let (branch, description, outcome, append) =
        append_current_branch_with_outcome(path, addition, false).await?;
    // No verbatim retry: re-running the append would append twice. A failed
    // sync leaves the full text pending locally, and a later `--append`
    // refuses until it is published, so the generic guidance (re-send the
    // receipt's full `description`) is the safe retry.
    let mut receipt = DescReceiptJson::new(branch, &description, &outcome, None);
    receipt.append = Some(append);
    Ok(receipt)
}

async fn append_current_branch_with_outcome(
    path: &Path,
    addition: &str,
    human: bool,
) -> Result<(String, String, MetadataSyncOutcome, DescAppendJson)> {
    if addition.trim().is_empty() {
        return Err(OakError::InvalidArgument(
            "oak desc --append needs non-empty text to append".to_string(),
        ));
    }
    let (repo, name, remote) = open_append_target(path)?;
    let row = repo
        .get_branch(&name)?
        .ok_or_else(|| OakError::BranchNotFound(name.clone()))?;
    let local = normalize_description(row.description.clone());
    let pending = repo.branch_description_pending(&name)?;

    let base = match remote {
        Err(_) => DescAppendBase::NotLinked,
        Ok(remote) => {
            let head = repo.get_branch_head(&name)?;
            let probe = probe_remote_description(&remote, &name, head.as_ref())
                .await
                .map_err(|error| {
                    description_stale(
                        &name,
                        oak_core::DescriptionStaleState::RemoteUnverified,
                        format!(
                            "Refusing to append to the description of branch '{name}': the remote description could not be read ({error}), so the local copy cannot be verified as current. Nothing was changed."
                        ),
                    )
                })?;
            match probe {
                RemoteDescriptionProbe::Absent => DescAppendBase::NoRemoteBranch,
                RemoteDescriptionProbe::Found(remote_description)
                    if remote_description == local =>
                {
                    DescAppendBase::RemoteMatch
                }
                RemoteDescriptionProbe::Found(_) if pending => {
                    return Err(description_stale(
                        &name,
                        oak_core::DescriptionStaleState::PendingLocalEdit,
                        format!(
                            "Refusing to append to the description of branch '{name}': the local description has unpublished edits that differ from the remote one, so appending would overwrite the remote text. Inspect both (`oak branch show --remote --json -- {}`), then publish the full text you want with `oak desc --file <file>`. Nothing was changed.",
                            crate::output::shell_quote(&name)
                        ),
                    ));
                }
                RemoteDescriptionProbe::Found(_) => {
                    return Err(description_stale(
                        &name,
                        oak_core::DescriptionStaleState::RemoteChanged,
                        format!(
                            "Refusing to append to the description of branch '{name}': the remote description changed since this checkout last synced it. Refresh with `oak pull --branch-only`, review it, then re-run the append. Nothing was changed."
                        ),
                    ));
                }
            }
        }
    };

    // The probe awaited the network; refuse if a concurrent local writer
    // changed the description meanwhile rather than appending to stale text.
    let current = normalize_description(
        repo.get_branch(&name)?
            .and_then(|branch| branch.description),
    );
    if current != local {
        return Err(description_stale(
            &name,
            oak_core::DescriptionStaleState::LocalChanged,
            format!(
                "Refusing to append to the description of branch '{name}': it changed locally while the remote copy was being checked. Re-run the append. Nothing was changed."
            ),
        ));
    }

    let description = match local.as_deref() {
        // The previous text is kept byte for byte; only the blank-line
        // separator is inserted.
        Some(previous) if repo.codec()?.is_some() => {
            crate::crypt_state::append_description(&repo, previous, addition)?
        }
        Some(previous) => format!("{previous}\n\n{addition}"),
        None => addition.to_string(),
    };
    repo.edit_branch_description(&name, &description)?;
    if human {
        output::success(&format!("Appended to description for branch '{name}'"));
    }
    let outcome = sync_branch_metadata_to_server(
        &repo,
        &name,
        "Description synced to server",
        "couldn't sync to server",
        DESC_RETRY_HINT,
        human,
    )
    .await;
    Ok((
        name,
        description,
        outcome,
        DescAppendJson {
            base,
            previous_description: local,
            appended: addition.to_string(),
        },
    ))
}

/// The store, branch and remote identity `oak desc --append` works on: the
/// checkout's repository and current branch. Native repositories only: the pending-edit
/// flag the refusal relies on lives in the SQLite store.
fn open_append_target(path: &Path) -> Result<(SqliteRepository, String, Result<RemoteIdentity>)> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let name = current_branch_for_description(&repo)?;
    let remote = RemoteIdentity::from_repo(&repo);
    Ok((repo, name, remote))
}

/// What happened to a best-effort branch-metadata sync. Callers that print
/// receipts must keep these distinct: only `Synced` means the server
/// acknowledged the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataSyncOutcome {
    /// The server acknowledged the branch row.
    Synced,
    /// No remote (or no owner/name) is configured; nothing was sent.
    NotLinked,
    /// The sync conclusively failed (explicit rejection, or an error that
    /// was not an unconfirmed publication). Safe to retry. `login_command`
    /// is set when the server rejected the credential (HTTP 401/403): a
    /// retry cannot succeed until the caller logs in.
    Failed {
        reason: String,
        login_command: Option<String>,
    },
    /// The request may have committed but no acknowledgement arrived. Inspect
    /// remote state read-only before retrying.
    Unconfirmed {
        reason: String,
        reconciliation_commands: Vec<String>,
    },
}

/// Receipt for `oak desc --json`.
#[derive(Debug, Serialize)]
pub struct DescReceiptJson {
    pub schema_version: u32,
    pub branch: String,
    pub description: String,
    /// The description was saved in the local repository.
    pub local_saved: bool,
    /// `true`, `false`, `"unknown"` (sent, outcome unconfirmed), or
    /// `"not_linked"` (no remote configured; nothing sent).
    pub remote_synced: serde_json::Value,
    /// `synced`, `failed`, `unknown`, or `not_linked`.
    pub remote_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_error: Option<String>,
    /// Exact command that safely re-attempts the sync; only when the failure
    /// was conclusive. Absent for an unconfirmed outcome: inspect first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_guidance: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recommended_next_commands: Vec<String>,
    /// Present for `oak desc --append`: how the base was verified and what
    /// was appended. `description` above is the full resulting text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append: Option<DescAppendJson>,
}

impl DescReceiptJson {
    pub(crate) fn new(
        branch: String,
        description: &str,
        outcome: &MetadataSyncOutcome,
        retry_command: Option<String>,
    ) -> Self {
        let inspect = format!(
            "oak branch show --remote --json -- {}",
            crate::output::shell_quote(&branch)
        );
        // Re-running `oak desc` is the only retry that sends the description:
        // a push without new commits returns before sending branch metadata.
        let retry_text = retry_command.clone().unwrap_or_else(|| {
            "`oak desc` with the same description (inline text or --file)".to_string()
        });
        let (remote_synced, remote_state, remote_error, retry, guidance, next) = match outcome {
            MetadataSyncOutcome::Synced => (
                serde_json::Value::Bool(true),
                "synced",
                None,
                None,
                None,
                vec![inspect],
            ),
            MetadataSyncOutcome::NotLinked => (
                serde_json::Value::String("not_linked".to_string()),
                "not_linked",
                None,
                None,
                Some(
                    "No remote is configured; the description is local only and is sent by the first `oak push --repo <org>/<repo>`."
                        .to_string(),
                ),
                Vec::new(),
            ),
            MetadataSyncOutcome::Failed {
                reason,
                login_command,
            } => {
                let mut next = Vec::new();
                if let Some(login) = login_command {
                    next.push(login.clone());
                }
                if let Some(retry) = &retry_command {
                    next.push(retry.clone());
                }
                next.push(inspect);
                let guidance = match login_command {
                    Some(login) => format!(
                        "The server rejected the credential; the description is saved locally. Run `{login}`, then re-run {retry_text} to sync it. A push without new commits does not send the description."
                    ),
                    None => format!(
                        "The server did not accept the description; it is saved locally. Re-run {retry_text} to sync it. A push without new commits does not send the description."
                    ),
                };
                (
                    serde_json::Value::Bool(false),
                    "failed",
                    Some(reason.clone()),
                    retry_command.clone(),
                    Some(guidance),
                    next,
                )
            }
            MetadataSyncOutcome::Unconfirmed {
                reason,
                reconciliation_commands,
            } => {
                // The publication layer already names read-only inspect
                // commands; add ours only when it named none.
                let mut next = reconciliation_commands.clone();
                if next.is_empty() {
                    next.push(inspect);
                }
                (
                    serde_json::Value::String("unknown".to_string()),
                    "unknown",
                    Some(reason.clone()),
                    None,
                    Some(format!(
                        "The sync outcome is unconfirmed; it may have been applied. Inspect remote state with the read-only commands before re-running {retry_text}."
                    )),
                    next,
                )
            }
        };
        Self {
            schema_version: crate::work_state::SCHEMA_VERSION,
            branch,
            description: description.to_string(),
            local_saved: true,
            remote_synced,
            remote_state,
            remote_error,
            retry_command: retry,
            retry_guidance: guidance,
            recommended_next_commands: next,
            append: None,
        }
    }
}

/// Human retry hint for a failed description sync. Only re-running `oak desc`
/// resends the description; a push without new commits does not.
pub(crate) const DESC_RETRY_HINT: &str =
    "Re-run `oak desc` to retry (a push without new commits does not send the description)";

/// Best-effort sync of a branch's row to the server. Without this, metadata
/// set after the last push never leaves the machine: a commit-less `oak push`
/// returns "Already up to date" before sending branch metadata. No-op when
/// the repo has no remote configured; warns (never errors) on network/auth
/// failure so the local update always sticks. Returns the outcome so receipt
/// callers never report a failed or unconfirmed sync as synced.
async fn sync_branch_metadata_to_server(
    repo: &dyn oak_core::Repository,
    branch_name: &str,
    success_message: &str,
    warning_action: &str,
    retry_hint: &str,
    emit_success: bool,
) -> MetadataSyncOutcome {
    let Ok(Some(remote)) = repo.get_metadata(MetadataKey::RemoteUrl) else {
        return MetadataSyncOutcome::NotLinked;
    };
    let Ok(Some(owner)) = repo.get_metadata(MetadataKey::RepoOwner) else {
        return MetadataSyncOutcome::NotLinked;
    };
    let Ok(Some(repo_name)) = repo.get_metadata(MetadataKey::RepoName) else {
        return MetadataSyncOutcome::NotLinked;
    };
    let token = super::credentials::effective_token_for_repository(&remote, repo);

    match super::push::push_branch_metadata(
        repo,
        &remote,
        &owner,
        &repo_name,
        branch_name,
        token.as_deref(),
    )
    .await
    {
        Ok(()) => {
            if emit_success {
                output::success(success_message);
            }
            MetadataSyncOutcome::Synced
        }
        Err(e) => metadata_sync_failure(e, &remote, warning_action, retry_hint),
    }
}

/// Classify a failed metadata publication and print the matching warning.
/// Unconfirmed outcomes get read-only inspect commands, never a retry; an
/// auth rejection names `oak login` before the retry.
pub(crate) fn metadata_sync_failure(
    error: OakError,
    remote: &str,
    warning_action: &str,
    retry_hint: &str,
) -> MetadataSyncOutcome {
    if let OakError::PublicationUnconfirmed {
        reconciliation_commands,
        ..
    } = &error
    {
        output::warning(&format!("Saved locally but {warning_action}: {error}"));
        for command in reconciliation_commands {
            output::warning(&format!("Inspect remote state: {command}"));
        }
        return MetadataSyncOutcome::Unconfirmed {
            reason: error.to_string(),
            reconciliation_commands: reconciliation_commands.clone(),
        };
    }
    let login_command = metadata_rejection_is_auth(&error).then(|| {
        format!(
            "oak login --server={}",
            crate::output::shell_quote(&crate::http::redact_url_userinfo(
                remote.trim_end_matches('/')
            ))
        )
    });
    match &login_command {
        Some(login) => output::warning(&format!(
            "Saved locally but {warning_action}: {error}. Run `{login}`, then: {retry_hint}."
        )),
        None => output::warning(&format!(
            "Saved locally but {warning_action}: {error}. {retry_hint}."
        )),
    }
    MetadataSyncOutcome::Failed {
        reason: error.to_string(),
        login_command,
    }
}

/// Whether `push_branch_metadata` failed because the server refused the
/// credential. That function reports any other conclusive HTTP rejection as
/// "... rejected with HTTP <status> ..." (body omitted).
fn metadata_rejection_is_auth(error: &OakError) -> bool {
    match error {
        OakError::AuthRequired { .. } => true,
        // A 403 that says why isn't about the credential.
        OakError::Server(message) => {
            message.contains("rejected with HTTP 403")
                && !message.contains("rejected with HTTP 403 Forbidden: ")
        }
        _ => false,
    }
}

#[derive(Deserialize)]
struct RenameBranchResponse {
    id: i64,
}

/// Rename a branch. If a remote is configured and the branch exists there,
/// perform the server-side rename first (so other clones discover it on
/// their next pull); only then mirror the rename locally and advance the
/// LastRenameId watermark so we don't replay our own rename. A fresh
/// clone's generated personal branch may be local-only until first push:
/// when the server specifically says that old name is absent, keep the
/// rename local and let a later `oak push` publish it.
pub fn rename_branch(path: &Path, old_name: &str, new_name: &str) -> Result<()> {
    if old_name == oak_core::DEFAULT_BRANCH {
        return Err(OakError::InvalidArgument(format!(
            "cannot rename the `{}` branch",
            oak_core::DEFAULT_BRANCH
        )));
    }
    validate_rename_target_name(new_name)?;
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;

    if old_name == new_name {
        output::info(&format!("Branch '{old_name}' already has that name"));
        return Ok(());
    }

    repo.get_branch(old_name)?
        .ok_or_else(|| OakError::BranchNotFound(old_name.to_string()))?;

    if repo.get_branch(new_name)?.is_some() {
        return Err(OakError::BranchAlreadyExists(new_name.to_string()));
    }

    // A paused pull names its branch; renaming it would strand the pull.
    if repo.get_current_branch_name()?.as_deref() == Some(old_name) {
        crate::paused_pull::refuse_if_here(&ctx.oak_dir)?;
    }

    let remote_url = repo.get_metadata(MetadataKey::RemoteUrl).ok().flatten();

    let mut remote_branch_missing = false;
    let server_event_id = if let Some(ref remote) = remote_url {
        let (owner, repo_name) = super::read_repo_identity(repo.as_ref())?;
        let api_key = super::credentials::effective_token_for_repository(remote, repo.as_ref());

        let rt = tokio::runtime::Runtime::new().map_err(|e| OakError::Http(e.to_string()))?;
        match rt.block_on(rename_remote(
            remote,
            &owner,
            &repo_name,
            old_name,
            new_name,
            api_key.as_deref(),
        )) {
            Ok(event) => Some(event.id),
            Err(OakError::BranchNotFound(_)) => {
                remote_branch_missing = true;
                None
            }
            Err(err) => return Err(err),
        }
    } else {
        None
    };

    repo.rename_branch(old_name, new_name)?;

    if let Some(id) = server_event_id {
        repo.set_metadata(MetadataKey::LastRenameId, &id.to_string())?;
    }

    match (remote_url, remote_branch_missing) {
        (Some(_), true) => output::success(&format!(
            "Renamed branch '{old_name}' to '{new_name}' locally (remote branch was not found; run `oak push` to publish)"
        )),
        (Some(_), false) => output::success(&format!(
            "Renamed branch '{old_name}' to '{new_name}' (synced to remote)"
        )),
        (None, _) => output::success(&format!("Renamed branch '{old_name}' to '{new_name}'")),
    }

    Ok(())
}

fn validate_rename_target_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        return Err(OakError::InvalidArgument(
            "branch name cannot be empty or have leading/trailing whitespace".to_string(),
        ));
    }
    if name == oak_core::DEFAULT_BRANCH {
        return Err(OakError::InvalidArgument(
            "`main` only exists on the server; rename to a personal/feature branch instead"
                .to_string(),
        ));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
    {
        return Err(OakError::InvalidArgument(
            "branch name cannot contain whitespace, control characters, or path separators"
                .to_string(),
        ));
    }
    Ok(())
}

async fn rename_remote(
    remote: &str,
    owner: &str,
    repo_name: &str,
    old_name: &str,
    new_name: &str,
    api_key: Option<&str>,
) -> Result<RenameBranchResponse> {
    let url = format!(
        "{}/api/{}/{}/branches/{}/rename",
        remote.trim_end_matches('/'),
        owner,
        repo_name,
        super::branch_api_segment(old_name)
    );

    let client = crate::http::api_client();
    let mut req = client
        .post(&url)
        .json(&serde_json::json!({ "new_name": new_name }));
    if let Some(key) = api_key {
        req = req.header("authorization", format!("Bearer {key}"));
    }

    let resp = req
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    let status = resp.status();
    if status.as_u16() == 404 {
        return Err(OakError::BranchNotFound(old_name.to_string()));
    }
    if status.as_u16() == 409 {
        return Err(OakError::BranchAlreadyExists(new_name.to_string()));
    }
    if !status.is_success() {
        return Err(OakError::Server(format!(
            "rename failed: {}",
            crate::http::error_text(resp).await
        )));
    }

    resp.json::<RenameBranchResponse>()
        .await
        .map_err(|e| OakError::Http(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oak_core::{Branch, BranchStatus, CloseReason, Repository, SqliteRepository};
    use tempfile::TempDir;

    #[test]
    fn validate_branch_name_accepts_safe_names() {
        for name in ["mrmrs-a1b2c3", "feature_fix", "release.1"] {
            validate_branch_name(name).unwrap();
        }
    }

    #[test]
    fn validate_branch_name_rejects_names_that_break_remote_paths() {
        for name in [
            "",
            " main",
            "main ",
            "main",
            "feature branch",
            "feature/branch",
            "feature\\branch",
            "feature\nbranch",
            "feature\u{1b}branch",
            "feature\u{7f}branch",
            "feature\0branch",
        ] {
            let err = validate_branch_name(name).unwrap_err();
            assert!(
                matches!(err, OakError::InvalidArgument(_)),
                "{name:?} should be InvalidArgument, got {err:?}"
            );
        }
    }

    #[test]
    fn validate_rename_target_name_accepts_safe_names() {
        for name in ["mrmrs-a1b2c3", "feature_fix", "release.1"] {
            validate_rename_target_name(name).unwrap();
        }
    }

    #[test]
    fn validate_rename_target_name_rejects_remote_unsafe_names() {
        for name in [
            "",
            " renamed",
            "renamed ",
            "main",
            "feature branch",
            "feature/branch",
            "feature\\branch",
            "feature\nbranch",
            "feature\u{1b}branch",
            "feature\u{7f}branch",
            "feature\0branch",
        ] {
            let err = validate_rename_target_name(name).unwrap_err();
            assert!(
                matches!(err, OakError::InvalidArgument(_)),
                "{name:?} should be InvalidArgument, got {err:?}"
            );
        }
    }

    #[test]
    fn remote_metadata_refresh_replaces_stale_local_row_before_close() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        repo.store_branch(&Branch {
            name: "remote-feature".to_string(),
            description: Some("stale local description".to_string()),
            parent_branch: Some("old-parent".to_string()),
            status: BranchStatus::Open,
            close_reason: Some(CloseReason::parse("stale reason").unwrap()),
            created_at: chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        })
        .unwrap();

        let mut branches = vec![
            RemoteBranchData {
                name: "main".to_string(),
                head: None,
                description: Some("fresh main".to_string()),
                parent_branch: None,
                status: "open".to_string(),
                created_at: Some("2026-01-01T00:00:00Z".to_string()),
                close_reason: None,
                ready: false,
            },
            RemoteBranchData {
                name: "remote-feature".to_string(),
                head: None,
                description: Some("fresh remote description".to_string()),
                parent_branch: Some("main".to_string()),
                status: "open".to_string(),
                created_at: Some("2026-01-02T00:00:00Z".to_string()),
                close_reason: None,
                ready: false,
            },
        ];

        store_remote_branch_metadata(
            &repo,
            &mut branches,
            "remote-feature",
            Some(BranchStatus::Closed),
            Some(CloseReason::parse("superseded remotely").unwrap()),
            repo.description_generation().unwrap(),
        )
        .unwrap();

        let refreshed = repo
            .get_branch("remote-feature")
            .unwrap()
            .expect("branch exists");
        assert_eq!(
            refreshed.description.as_deref(),
            Some("fresh remote description")
        );
        assert_eq!(refreshed.parent_branch.as_deref(), Some("main"));
        assert_eq!(refreshed.status, BranchStatus::Closed);
        assert_eq!(
            refreshed.close_reason.as_ref().map(|r| r.as_str()),
            Some("superseded remotely")
        );
        assert_eq!(
            refreshed.created_at.to_rfc3339(),
            "2026-01-02T00:00:00+00:00"
        );
    }
}
