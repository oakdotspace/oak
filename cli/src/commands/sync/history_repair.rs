//! Fetching what a merge base needs and this clone doesn't have: the commits
//! between a branch's head and `main`, and the base's own snapshot.
//!
//! A pull stores the commits the server sends, which may not be all of a
//! branch's history: a server can leave out the merge parent of a commit, and
//! a clone that was behind `main` holds the older `main` commits as rows
//! without their trees. Both repairs read local rows first and ask the server
//! only for what is missing, so a complete clone makes no request here.

use std::collections::HashSet;

use oak_core::{Hash, MetadataKey, OakError, Repository, Result, SqliteRepository};

use super::parent_fetch::{backfill_ancestors, BackfillScope};
use crate::commands::{self, blob_fetch, credentials, merge, merge_tree};
use crate::output;

/// The remote repository history is fetched from.
pub(crate) struct HistoryRemote {
    remote: String,
    owner: String,
    repo_name: String,
    api_key: Option<String>,
}

impl HistoryRemote {
    pub(crate) fn new(remote: &str, owner: &str, repo_name: &str, api_key: Option<&str>) -> Self {
        Self {
            remote: remote.trim_end_matches('/').to_string(),
            owner: owner.to_string(),
            repo_name: repo_name.to_string(),
            api_key: api_key.map(str::to_string),
        }
    }

    /// The remote `repo` is linked to, or `remote_override` in its place.
    pub(crate) fn of(repo: &SqliteRepository, remote_override: Option<&str>) -> Result<Self> {
        let remote = match remote_override {
            Some(remote) => remote.to_string(),
            None => repo
                .get_metadata(MetadataKey::RemoteUrl)?
                .ok_or(OakError::RemoteNotConfigured)?,
        };
        let remote = remote.trim_end_matches('/');
        let (owner, repo_name) = commands::read_repo_identity(repo)?;
        let api_key = credentials::effective_token_for_repository(remote, repo);
        Ok(Self::new(remote, &owner, &repo_name, api_key.as_deref()))
    }
}

/// Fetch the commits missing between `heads` and `main`, following both
/// parents of every commit. `main`'s own history is left to its own refresh.
///
/// A commit the server doesn't return stays missing, and whatever needs it
/// reports incomplete ancestry. A request that fails is an error.
pub(crate) async fn link_branch_history(
    repo: &dyn Repository,
    from: &HistoryRemote,
    heads: &[Hash],
) -> Result<()> {
    let missing = missing_branch_commits(repo, heads)?;
    if missing.is_empty() {
        return Ok(());
    }
    let report = backfill_ancestors(
        repo,
        &crate::http::api_client(),
        &from.remote,
        &from.owner,
        &from.repo_name,
        missing.into_iter().map(Some).collect(),
        from.api_key.as_deref(),
        BackfillScope::Branch,
    )
    .await?;
    if report.linked > 0 {
        output::vlog(&format!("linked {} earlier commit(s)", report.linked));
    }
    Ok(())
}

/// [`link_branch_history`] for the checked-out branch, then its merge base
/// with `main_head` in full, so comparing the branch with `main` works
/// offline. A head stored without its snapshot, which every command that looks
/// at the files needs, is fetched too. What `oak fetch` runs to repair a clone.
pub(crate) async fn repair_current_branch(
    repo: &SqliteRepository,
    remote_override: Option<&str>,
    main_head: &Hash,
) -> Result<()> {
    let Some(branch) = repo.get_current_branch_name()? else {
        return Ok(());
    };
    let Some(head) = repo.get_branch_head(&branch)? else {
        return Ok(());
    };
    let from = HistoryRemote::of(repo, remote_override)?;
    link_branch_history(repo, &from, std::slice::from_ref(&head)).await?;
    if let Some(root) = fetch_snapshot_if_missing(repo, &from, &head).await? {
        let entries = repo.get_manifest(&root)?.map_or(Vec::new(), |m| m.entries);
        let cone = merge::active_cone(repo)?;
        let wanted = merge::missing_blobs(repo, &entries, cone.as_ref())?;
        fetch_files(repo, &from, &wanted, "in the branch's last commit").await?;
    }
    fetch_merge_base(repo, &from, &head, main_head, BaseFiles::All).await
}

/// Fetch the trees of `commit`, which is stored, when its root isn't. Returns
/// the root if it had to.
async fn fetch_snapshot_if_missing(
    repo: &SqliteRepository,
    from: &HistoryRemote,
    commit: &Hash,
) -> Result<Option<Hash>> {
    let Some(links) = repo.get_commit_links(commit)? else {
        return Ok(None);
    };
    if repo.has_tree(&links.manifest_hash)? {
        return Ok(None);
    }
    blob_fetch::ensure_commits_local(
        repo,
        &from.remote,
        &from.owner,
        &from.repo_name,
        from.api_key.as_deref(),
        std::slice::from_ref(commit),
    )
    .await?;
    Ok(Some(links.manifest_hash))
}

/// Fetch the files `wanted`. One the server can't provide is left for the
/// command that reads it to report. `what` says which version of them it is.
async fn fetch_files(
    repo: &SqliteRepository,
    from: &HistoryRemote,
    wanted: &[Hash],
    what: &str,
) -> Result<()> {
    match blob_fetch::ensure_blobs_local_allowing_restricted(
        repo,
        &from.remote,
        &from.owner,
        &from.repo_name,
        from.api_key.as_deref(),
        wanted,
    )
    .await
    {
        Err(OakError::Server(reason)) => {
            output::warning(&format!(
                "Could not fetch every file as it was {what}: {reason}"
            ));
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

/// The first commits missing on each path from `heads` back to `main`.
fn missing_branch_commits(repo: &dyn Repository, heads: &[Hash]) -> Result<Vec<Hash>> {
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = heads.to_vec();
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash.clone()) {
            continue;
        }
        match repo.get_commit_links(&hash)? {
            Some(commit) if commit.branch_name == oak_core::DEFAULT_BRANCH => {}
            Some(commit) => stack.extend(
                [commit.merge_parent_hash, commit.parent_hash]
                    .into_iter()
                    .flatten(),
            ),
            None => missing.push(hash),
        }
    }
    Ok(missing)
}

/// Which of the merge base's files to fetch along with its trees.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseFiles {
    /// The base's version of the files the branch changed: what a merge or a
    /// diff of the branch reads.
    Changed,
    /// Every file, as `oak merge --dry-run` requires.
    All,
}

/// Fetch the snapshot of the merge base of `branch` and `main`, where it isn't
/// already here. Does nothing while the base can't be told from local commits.
/// A file the server can't provide is left for the command that reads it to
/// report.
pub(crate) async fn fetch_merge_base(
    repo: &SqliteRepository,
    from: &HistoryRemote,
    branch: &Hash,
    main: &Hash,
    files: BaseFiles,
) -> Result<()> {
    let bases = merge::merge_base_commits(repo, branch, main)?;
    // A base that is `main`'s refreshed head came with all its content.
    let bases: Vec<Hash> = match repo.get_metadata(MetadataKey::MainHydratedHead)? {
        Some(hydrated) => bases
            .into_iter()
            .filter(|base| base.as_str() != hydrated)
            .collect(),
        None => bases,
    };
    if bases.is_empty() {
        return Ok(());
    }
    blob_fetch::ensure_commits_local(
        repo,
        &from.remote,
        &from.owner,
        &from.repo_name,
        from.api_key.as_deref(),
        &bases,
    )
    .await?;

    let root_of = |hash: &Hash| -> Result<Hash> {
        repo.get_commit_links(hash)?
            .map(|commit| commit.manifest_hash)
            .ok_or_else(|| OakError::CommitNotFound(hash.to_string()))
    };
    let cone = merge::active_cone(repo)?;
    let mut wanted = Vec::new();
    for base in &bases {
        let root = root_of(base)?;
        let entries = match files {
            BaseFiles::All => match repo.get_manifest(&root)? {
                Some(manifest) => manifest.entries,
                None => return Err(OakError::ManifestNotFound(root.to_string())),
            },
            BaseFiles::Changed => {
                let mut fetch = |hash: &Hash| {
                    merge_tree::fetch_tree(repo, hash, "merge base", oak_core::DEFAULT_BRANCH)
                };
                let mut entries = Vec::new();
                // Several bases are first merged with each other, which reads
                // the files they differ in.
                for other in std::iter::once(branch).chain(bases.iter().filter(|b| *b != base)) {
                    let (base_side, _) = oak_core::diff_tree_entries(
                        Some(&root),
                        Some(&root_of(other)?),
                        &mut fetch,
                    )?;
                    entries.extend(base_side);
                }
                repo.decode_entries(entries)?
            }
        };
        wanted.extend(merge::missing_blobs(repo, &entries, cone.as_ref())?);
    }
    fetch_files(repo, from, &wanted, "where the branch and main meet").await
}

/// Run `merge`, a merge of `branch` with `main`. When it needs a snapshot or a
/// file of the merge base that isn't here, fetch those and run it once more.
pub(crate) async fn with_merge_base<T>(
    repo: &SqliteRepository,
    from: &HistoryRemote,
    branch: &Hash,
    main: &Hash,
    merge: impl Fn() -> Result<T>,
) -> Result<T> {
    match merge() {
        Err(OakError::IncompleteManifestData { .. } | OakError::IncompleteBlobData { .. }) => {
            fetch_merge_base(repo, from, branch, main, BaseFiles::Changed).await?;
            merge()
        }
        result => result,
    }
}
