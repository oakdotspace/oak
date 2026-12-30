//! Snapshot re-parenting when local branch history diverges from the server seed.

use std::path::Path;

use oak_core::{Commit, Hash, OakError, Repository, Result, SqliteRepository};

use super::commit_meta::fetch_commit_metadata;
use super::history_repair::{link_branch_history, with_merge_base, HistoryRemote};
use super::parent_fetch::{
    ensure_branch_row, fetch_parent_from_server, reconcile_synthetic_main, AncestryNeed,
};
use crate::commands::merge_tree;
use crate::commands::{blob_fetch, merge, push};
use crate::workdir_lock::WorkdirLock;

// ---------------------------------------------------------------------------
// Snapshot re-parenting (Invariants 2 + 3).
//
// A branch becomes "diverged" when its locally recorded history isn't
// anchored on the server's branch head — most commonly because the branch's
// server-side seed moved when `main` advanced under it (no real remote
// work), or because local `main` once held a synthetic (non-canonical)
// commit identity. Both `oak pull` (on the server's 409) and `oak push` (on
// a remote head missing locally) converge through the same move: a per-path
// 3-way overlay of the branch's changes onto the server's snapshot, recorded
// as ONE new commit parented on the server's head. Cost is O(changed paths);
// no commit-graph surgery, and no commit is ever discarded — the old tip
// stays reachable via the new commit's merge_parent_hash.
// ---------------------------------------------------------------------------

/// What `prepare_reparent` found out about the diverged branch.
pub(crate) enum ReparentCheck {
    /// The server's branch head is already in local history — local is
    /// simply ahead (unpushed commits). Nothing to re-parent.
    AlreadyAnchored,
    /// Re-parenting is possible; apply with [`complete_reparent`] (or route
    /// the conflicts into the existing `--continue` flow).
    Ready(Box<ReparentPlan>),
    /// The server's branch head already contains the local tip (e.g. only
    /// through a merge parent, which the server's first-parent `since` walk
    /// does not follow): nothing to re-parent — fast-forward to `seed`, whose
    /// commit, tree, and blobs are now local. Proven with hash-verified
    /// ancestor rows, never with unverified metadata.
    RemoteContainsTip { seed: Hash },
}

pub(crate) struct ReparentPlan {
    /// The server's branch head — the commit the re-seeded branch extends.
    pub seed: Hash,
    /// `seed`'s root tree ("theirs" in the 3-way).
    pub seed_root: Hash,
    /// Branch name of the `seed` commit as recorded on the server. `"main"`
    /// for a moved seed (the dominant case); the pushed branch's own name
    /// when the remote branch holds real foreign commits.
    pub seed_branch_name: String,
    /// The branch's local tip before re-parenting (kept reachable).
    pub old_tip: Hash,
    /// `old_tip`'s root tree — what a clean working tree holds.
    pub old_tip_root: Hash,
    /// Overlay result: ours applied onto the seed snapshot, with conflicts
    /// resolved by the CLI policy.
    pub merge: merge_tree::TreeMerge,
}

impl ReparentPlan {
    pub(crate) fn conflict_count(&self) -> usize {
        self.merge.conflict_count()
    }
}

/// Whether `from`'s local ancestry (parent + merge-parent edges) holds
/// `target`. Missing rows just end their chain.
pub(crate) fn local_history_contains(
    repo: &dyn Repository,
    from: &Hash,
    target: &Hash,
) -> Result<bool> {
    // An ancestor is its own merge base with `from`.
    if let Some(base) = merge::single_merge_base(repo, from, target)? {
        return Ok(base == *target);
    }
    let mut queue = std::collections::VecDeque::from([from.clone()]);
    let mut seen = std::collections::HashSet::new();
    while let Some(hash) = queue.pop_front() {
        if !seen.insert(hash.0.clone()) {
            continue;
        }
        if &hash == target {
            return Ok(true);
        }
        if let Some(commit) = repo.get_commit_links(&hash)? {
            if let Some(p) = commit.parent_hash {
                queue.push_back(p);
            }
            if let Some(mp) = commit.merge_parent_hash {
                queue.push_back(mp);
            }
        }
    }
    Ok(false)
}

/// Fetch the server's branch head, materialize its snapshot locally
/// (commit row verbatim, tree objects, missing blobs), and compute the
/// 3-way overlay of the branch's changes onto it.
///
/// base = the branch's fork-point snapshot (via the LCA finder, falling back
/// to the parent of the branch's first own commit), ours = the branch tip's
/// manifest, theirs = the server head's manifest.
///
/// Read-mostly: the only local mutations are content-addressed object
/// ingestion (commit/trees/blobs of the server head) and — when the head is
/// a `main` commit — the Invariant-1 reconcile swap. Branch pointers move
/// only in [`complete_reparent`].
pub(crate) async fn prepare_reparent(
    repo: &SqliteRepository,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch_name: &str,
    api_key: Option<&str>,
) -> Result<ReparentCheck> {
    let old_tip = repo
        .get_branch_head(branch_name)?
        .ok_or(OakError::NoCommits)?;

    // The commit the next push must extend: the server's branch head. A
    // branch the server doesn't know yet anchors on main's head instead.
    let client = crate::http::api_client();
    let endpoint = format!("{owner}/{repo_name}");
    let seed =
        match push::fetch_remote_branch_head(&client, remote, &endpoint, branch_name, api_key)
            .await?
        {
            Some(seed) => seed,
            None => {
                match fetch_parent_from_server(
                    repo,
                    oak_core::DEFAULT_BRANCH,
                    AncestryNeed::Complete,
                )
                .await?
                {
                    Some(head) => head,
                    // Neither the branch nor main exists remotely — there is no
                    // remote history to diverge from.
                    None => return Ok(ReparentCheck::AlreadyAnchored),
                }
            }
        };

    if seed == old_tip || local_history_contains(repo, &old_tip, &seed)? {
        return Ok(ReparentCheck::AlreadyAnchored);
    }

    // Materialize the seed commit: server-verbatim row + tree objects via
    // /commits/info, then any blobs its manifest references.
    if repo.get_commit(&seed)?.is_none() {
        blob_fetch::ensure_commits_local(
            repo,
            remote,
            owner,
            repo_name,
            api_key,
            std::slice::from_ref(&seed),
        )
        .await?;
    }
    let seed_commit = repo.get_commit(&seed)?.ok_or_else(|| {
        OakError::Server(format!(
            "remote branch head {} could not be fetched from the server",
            seed.short()
        ))
    })?;
    let seed_root = seed_commit.manifest_hash.clone();
    if !repo.has_tree(&seed_root)? {
        return Err(OakError::ManifestNotFound(seed_root.to_string()));
    }
    let ours_commit = repo
        .get_commit(&old_tip)?
        .ok_or_else(|| OakError::IncompleteCommitData {
            context: format!("branch tip for '{branch_name}' before reparenting"),
            missing: old_tip.short().to_string(),
        })?;
    let old_tip_root = ours_commit.manifest_hash;
    merge_tree::require_root(repo, &old_tip_root, branch_name, oak_core::DEFAULT_BRANCH)?;

    // Fetch the blobs converging can write: the files the seed has that
    // differ from the local tip. Files both sides share are already local,
    // and conflict triples on the seed side are among these.
    let seed_blobs: Vec<Hash> = {
        let mut fetch =
            |hash: &Hash| merge_tree::fetch_tree(repo, hash, branch_name, oak_core::DEFAULT_BRANCH);
        let (_, seed_side) =
            oak_core::diff_tree_entries(Some(&old_tip_root), Some(&seed_root), &mut fetch)?;
        seed_side.into_iter().map(|e| e.blob_hash).collect()
    };
    blob_fetch::ensure_blobs_local(repo, remote, owner, repo_name, api_key, &seed_blobs).await?;

    // A clean fast-forward, not a divergence: the server head already has
    // the local tip in its (merge-parent) ancestry. Re-parenting here would
    // mint a spurious empty commit and leave the checkout "ahead".
    if remote_head_contains_tip(repo, remote, owner, repo_name, &seed, &old_tip, api_key).await? {
        return Ok(ReparentCheck::RemoteContainsTip { seed });
    }

    // Canonical-main bookkeeping: a moved seed IS a main commit. Record it
    // as local main's head (when main has none yet) and repoint anything
    // still anchored on a synthetic duplicate of it.
    if seed_commit.branch_name == oak_core::DEFAULT_BRANCH {
        ensure_branch_row(repo, oak_core::DEFAULT_BRANCH)?;
        if repo.get_branch_head(oak_core::DEFAULT_BRANCH)?.is_none() {
            repo.set_branch_head(oak_core::DEFAULT_BRANCH, &seed)?;
        }
        reconcile_synthetic_main(repo, &seed)?;
    }

    // 3-way overlay: base = fork-point snapshot, ours = branch tip, theirs
    // = the seed snapshot. Same tree merge + conflict policy as `oak merge`
    // and the parent-sync phase, so a file's merge identity can't drift.
    let from = HistoryRemote::new(remote, owner, repo_name, api_key);
    link_branch_history(repo, &from, &[old_tip.clone(), seed.clone()]).await?;
    let merge = with_merge_base(repo, &from, &old_tip, &seed, || {
        let base_root = merge::find_lca_root_with_parent(
            repo,
            branch_name,
            oak_core::DEFAULT_BRANCH,
            Some(&seed),
        )?;
        merge_tree::merge_roots(
            repo,
            &base_root,
            &old_tip_root,
            &seed_root,
            branch_name,
            &seed_commit.branch_name,
            (Some(&old_tip), Some(&seed)),
        )
    })
    .await?;
    merge.report_kept_both();

    Ok(ReparentCheck::Ready(Box::new(ReparentPlan {
        seed,
        seed_root,
        seed_branch_name: seed_commit.branch_name,
        old_tip,
        old_tip_root,
        merge,
    })))
}

pub(crate) struct ReparentResult {
    pub commit: Hash,
    pub reset_worktree: bool,
}

/// Does `seed`'s history contain `tip`? Walks parent and merge-parent
/// edges, using local rows where present and fetching missing ones from
/// `/commits/info`. Every fetched row must reproduce its hash
/// (`Commit::rehydrate_verified`) before its edges are trusted; verified rows
/// are stored (content-addressed, inert). A failed request is an error: taking
/// it for "no" would re-parent a branch that only had to move forward.
/// Bounded; running out of budget or
/// hitting an unverifiable row answers `false`, which keeps the caller on the
/// safe re-parent path.
async fn remote_head_contains_tip(
    repo: &SqliteRepository,
    remote: &str,
    owner: &str,
    repo_name: &str,
    seed: &Hash,
    tip: &Hash,
    api_key: Option<&str>,
) -> Result<bool> {
    const MAX_VISITS: usize = 20_000;
    const MAX_REMOTE_FETCHES: usize = 256;
    let client = crate::http::api_client();
    let mut queue = std::collections::VecDeque::from([seed.clone()]);
    let mut seen = std::collections::HashSet::new();
    let mut fetched = 0usize;
    while let Some(hash) = queue.pop_front() {
        if &hash == tip {
            return Ok(true);
        }
        if seen.len() >= MAX_VISITS {
            return Ok(false);
        }
        if !seen.insert(hash.0.clone()) {
            continue;
        }
        if let Some(commit) = repo.get_commit_links(&hash)? {
            queue.extend(
                [commit.parent_hash, commit.merge_parent_hash]
                    .into_iter()
                    .flatten(),
            );
            continue;
        }
        if fetched >= MAX_REMOTE_FETCHES {
            return Ok(false);
        }
        fetched += 1;
        let meta = fetch_commit_metadata(
            &client, remote, owner, repo_name, &hash, api_key, true, None,
        )
        .await?;
        let (Some(manifest_hash), Some(files), Some(author), Some(timestamp), Some(branch)) = (
            meta.manifest_hash,
            meta.files,
            meta.author,
            meta.timestamp,
            meta.branch_name,
        ) else {
            continue;
        };
        let Ok(commit) = Commit::rehydrate_verified(
            &hash,
            branch,
            meta.parent_hash,
            meta.merge_parent_hash,
            manifest_hash,
            author,
            meta.message,
            files,
            timestamp,
        ) else {
            return Ok(false);
        };
        queue.extend(
            [commit.parent_hash.clone(), commit.merge_parent_hash.clone()]
                .into_iter()
                .flatten(),
        );
        repo.store_commit(&commit)?;
    }
    Ok(false)
}

/// Apply a conflict-free [`ReparentPlan`]: record the overlay as one new
/// commit parented on the seed (old tip kept reachable via
/// `merge_parent_hash`), move the branch there, and — when the working tree
/// was clean and a workdir lock is held — reset the tree to the overlay.
/// A dirty tree is left untouched, exactly like `oak switch -c` carrying
/// dirty files onto a new branch.
pub(crate) fn complete_reparent(
    lock: Option<&WorkdirLock>,
    repo: &SqliteRepository,
    root: &Path,
    branch_name: &str,
    plan: &ReparentPlan,
    worktree_clean: bool,
) -> Result<ReparentResult> {
    let merged = &plan.merge.merged;
    let file_changes = merge_tree::commit_file_changes(
        repo,
        &merged.trees,
        &plan.seed_root,
        &merged.root,
        branch_name,
        &plan.seed_branch_name,
    )?;

    // Materialize BEFORE publishing the ref. A crash in between leaves the
    // branch at the old tip with the converged snapshot on disk: `status`
    // shows it as uncommitted changes and the next pull refuses as dirty, so
    // nothing reverts the remote side silently. The reverse order (ref
    // first) left a half-written tree under a head that already claims the
    // re-parent, and a re-pull reported "up to date" over it.
    let reset_worktree = worktree_clean && lock.is_some();
    let mut worktree_update = crate::worktree_update::WorktreeUpdate::none();
    if reset_worktree {
        if let Some(lock) = lock {
            worktree_update = merge_tree::apply_tree_diff(
                lock,
                root,
                repo,
                &merged.trees,
                &plan.old_tip_root,
                &merged.root,
                merge_tree::Removed::Delete,
                branch_name,
                &plan.seed_branch_name,
            )?;
        }
    }

    let commit_hash = repo.put_tree_commit_and_advance_refs(
        branch_name.to_string(),
        Some(plan.seed.clone()),
        Some(plan.old_tip.clone()),
        merged.root.clone(),
        &merged.trees,
        String::new(),
        None,
        chrono::Utc::now(),
        file_changes,
    )?;
    worktree_update.finish();

    Ok(ReparentResult {
        commit: commit_hash,
        reset_worktree,
    })
}
