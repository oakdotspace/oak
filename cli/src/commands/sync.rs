use std::path::Path;

use oak_core::{Hash, Manifest, OakError, Repository, Result, SqliteRepository};

use super::merge_tree::{self, MergedTree};
use crate::output;
use crate::workdir_lock::WorkdirLock;

mod commit_meta;
mod conflicts;
mod history_repair;
mod parent_fetch;
mod reparent;
#[cfg(test)]
mod tests;

pub(crate) use commit_meta::{
    fetch_verified_commit, files_for_remote_commit, store_verified_commit,
};
pub(crate) use conflicts::write_sync_conflict_state;
pub use conflicts::{sync_abort, sync_continue, sync_continue_with, SyncContinued};
pub(crate) use history_repair::{
    fetch_merge_base, link_branch_history, repair_current_branch, BaseFiles, HistoryRemote,
};
pub(crate) use parent_fetch::{
    ask_remote_head_ahead, entries_from_trees, fetch_parent_from_server,
    fetch_parent_from_server_with_remote, fetch_parent_from_server_with_remote_quiet,
    fetch_parent_with_bounds, forget_remote_head, parent_fetch_integrity_error,
    record_parent_integrity_failure_if_any, AncestryNeed, FetchBounds,
};
#[cfg(test)]
use parent_fetch::{
    backfill_parent_ancestor_chain, changed_since_hydrated_head, parent_snapshot_is_hydrated,
    record_hydrated_head, trees_complete,
};
pub(crate) use reparent::{
    complete_reparent, local_history_contains, prepare_reparent, ReparentCheck,
};

/// Sync the current branch with changes from its parent branch.
///
/// Async because parents that live only on the server (notably `main`) are
/// fetched on demand: the local DB doesn't carry a `main` branch row, so a
/// sync from `main` first downloads its head commit + manifest + any
/// missing blobs from the server, then runs the regular local 3-way merge.
///
/// This is the second half of `oak pull` (the first half fetches the
/// current branch from the server). Standalone `oak sync` was removed —
/// the orchestrator in `pull::run` is the only caller.
///
/// Returns `Some` when refreshing `main` proves the current branch was already
/// squash-merged remotely and local branch rotation completed instead of
/// creating a sync commit on the old branch.
pub async fn sync_from_parent(path: &Path) -> Result<()> {
    sync_from_parent_for_pull(path, None, None)
        .await
        .map(|_| ())
}

/// Where a sync takes the parent's head from.
#[derive(Clone, Copy)]
enum SyncParent<'a> {
    /// The branch's parent (`main`), fetched from the remote.
    Remote { remote_override: Option<&'a str> },
    /// A local branch's head, used as-is (the tree-merge test seam).
    LocalBranch(&'a str),
}

pub(crate) async fn sync_from_parent_for_pull(
    path: &Path,
    branch_open_at_pull_start: Option<&str>,
    remote_override: Option<&str>,
) -> Result<Option<super::merge::RemoteMergeReconcile>> {
    sync_from(
        path,
        branch_open_at_pull_start,
        SyncParent::Remote { remote_override },
    )
    .await
}

/// Sync the current branch from the local head of branch `parent`, with no
/// network request. Not a user-facing operation (every branch syncs from
/// `main` on the remote): it lets tests drive the sync's tree merge,
/// conflict write-out and `oak pull --continue` against local fixtures.
#[doc(hidden)]
pub async fn sync_from_local_branch(path: &Path, parent: &str) -> Result<()> {
    sync_from(path, None, SyncParent::LocalBranch(parent))
        .await
        .map(|_| ())
}

/// Take what `undone` changed since `before`, its parent, out of the checked
/// out branch: a merge from `undone` with `before` as the other side. Returns
/// the new commit, or `None` when nothing of it is left. Conflicts pause like
/// a pull's, for `oak pull --continue`.
pub(crate) fn take_out(
    path: &Path,
    undone: &oak_core::Commit,
    before: &oak_core::Commit,
) -> Result<Option<Hash>> {
    let ctx = crate::resolve::resolve(path)?;
    crate::paused_pull::refuse(&ctx.oak_dir)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let root = &ctx.work_tree;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let branch = repo
        .get_current_branch_name()?
        .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?;
    let head = super::commit::resolve_effective_head(&repo, &branch)?.ok_or(OakError::NoCommits)?;
    let ours = repo
        .get_commit(&head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?
        .manifest_hash;
    let other = format!("before {}", undone.hash.short());
    let merge = merge_tree::merge_roots(
        &repo,
        &undone.manifest_hash,
        &ours,
        &before.manifest_hash,
        &branch,
        &other,
        (None, None),
    )?;
    super::merge::refuse_conflicts_outside_cone(
        &repo,
        merge
            .conflict_paths
            .iter()
            .chain(merge.binary_conflict_paths.iter()),
    )?;
    let conflicts = merge.conflict_count();
    if conflicts > 0 {
        write_sync_conflict_state(
            &lock, &repo, root, &branch, &other, None, None, &ours, &merge,
        )?;
        return Err(OakError::MergeConflict(conflicts));
    }
    if merge.merged.root == ours {
        return Ok(None);
    }
    output::begin_capture();
    let done = complete_sync(
        &lock,
        &repo,
        root,
        &branch,
        &other,
        Some(head),
        None,
        &merge.merged,
        SyncWorktree::Diff(&ours),
    );
    let _ = output::end_capture();
    done?;
    repo.get_branch_head(&branch)
}

async fn sync_from(
    path: &Path,
    branch_open_at_pull_start: Option<&str>,
    source: SyncParent<'_>,
) -> Result<Option<super::merge::RemoteMergeReconcile>> {
    let ctx = crate::resolve::resolve(path)?;
    let root = &ctx.work_tree;

    crate::paused_pull::refuse(&ctx.oak_dir)?;

    let db_path = ctx.db_path()?;
    let repo = SqliteRepository::open(&db_path)?;

    // Everything below — remote-merge reconciliation, the conflict
    // write-out, and `complete_sync`'s reset — may rewrite the working
    // tree. Hold the workdir lock for the whole phase; it was previously
    // only held for the reconcile path, leaving the other mutations racing
    // any concurrent `oak commit`.
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;

    // Get current branch name
    let branch_name = repo
        .get_current_branch_name()?
        .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?;

    // Get the branch and verify it has a parent
    let branch = repo
        .get_branch(&branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.clone()))?;

    // Branches are flat, so the parent is `main`.
    let parent_name = match source {
        SyncParent::Remote { .. } => branch.parent_branch.ok_or_else(|| {
            OakError::BranchNotFound(format!("branch '{branch_name}' has no parent to sync from"))
        })?,
        SyncParent::LocalBranch(parent) => parent.to_string(),
    };

    // Get the current branch's head commit. A zero-commit branch may be
    // genuinely headless; if its parent exists and the worktree is clean, the
    // empty-branch reseed path below can initialize it from the parent without
    // requiring a stale local head row first.
    let branch_head = repo.get_branch_head(&branch_name)?;

    // Parent's head. The local DB doesn't carry a `main` branch row by
    // design (schema comment in branches table), and earlier versions of
    // this code also left stale `branch_heads` rows behind when the
    // remote moved on. Always re-fetch the parent's HEAD from the
    // server when it lives there — local state for `main` is unreliable
    // and using a stale head silently produces a sync commit pointing at
    // the wrong LCA, which later merges then 409 on.
    let parent_head = match source {
        SyncParent::Remote { remote_override } => match fetch_parent_from_server_with_remote(
            &repo,
            &parent_name,
            remote_override,
            AncestryNeed::Complete,
        )
        .await
        {
            Ok(head) => head,
            Err(err) => {
                record_parent_integrity_failure_if_any(&repo, &parent_name, &err);
                return Err(err);
            }
        },
        SyncParent::LocalBranch(parent) => repo.get_branch_head(parent)?,
    };

    // If the parent branch has no commits yet (e.g. `main` hasn't been
    // bootstrapped by any squash-merge), there's nothing to sync into this
    // branch. Leave it untouched — treating the parent as an empty manifest
    // would look like "the parent deleted every file" and spuriously rewrite
    // the working tree.
    if parent_head.is_none() {
        output::info("Parent branch has no commits yet; nothing to sync.");
        return Ok(None);
    }

    // The branch's own history can have gaps too: main's refresh above only
    // fills in main's.
    let history_remote = match source {
        SyncParent::Remote { remote_override } => Some(HistoryRemote::of(&repo, remote_override)?),
        SyncParent::LocalBranch(_) => None,
    };
    if let (Some(from), Some(branch_head)) = (&history_remote, &branch_head) {
        link_branch_history(&repo, from, std::slice::from_ref(branch_head)).await?;
    }

    let parent_commit = if let Some(ref ph) = parent_head {
        Some(
            repo.get_commit(ph)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("parent head for '{parent_name}'"),
                    missing: ph.short().to_string(),
                })?,
        )
    } else {
        None
    };

    let parent_root = parent_commit
        .as_ref()
        .map(|c| c.manifest_hash.clone())
        .unwrap_or_else(oak_core::Tree::empty_hash);
    merge_tree::require_root(&repo, &parent_root, &branch_name, &parent_name)?;

    if repo.count_commits_for_branch(&branch_name)? == 0
        && parent_head.as_ref() != branch_head.as_ref()
    {
        let parent_head = parent_head.as_ref().expect("checked as Some above");
        let branch_seed_root = if let Some(branch_head) = &branch_head {
            let branch_commit = repo.get_commit(branch_head)?.ok_or_else(|| {
                missing_branch_head_error(&branch_name, &parent_name, branch_head)
            })?;
            if !branch_head_is_empty_parent_seed(&repo, branch_head, parent_head)? {
                return Err(OakError::IncompleteAncestry {
                    left: branch_name.clone(),
                    right: parent_name.clone(),
                    missing: branch_head.short().to_string(),
                });
            }
            merge_tree::require_root(
                &repo,
                &branch_commit.manifest_hash,
                &branch_name,
                &parent_name,
            )?;
            Some(branch_commit.manifest_hash)
        } else {
            None
        };
        reseed_empty_branch_from_parent(
            &lock,
            &repo,
            root,
            &branch_name,
            &parent_name,
            branch_head.as_ref(),
            branch_seed_root.as_ref(),
            parent_head,
            &parent_root,
        )?;
        return Ok(None);
    }

    if parent_name == "main" {
        if let Some(plan) = super::merge::plan_remote_merge_reconcile(
            &repo,
            super::merge::RemoteMergeReconcileScope::Pull {
                branch_open_at_start: branch_open_at_pull_start,
            },
        )? {
            let worktree_clean =
                super::commit::worktree_is_clean_without_storing_blobs(&repo, root)?;
            if let Some(reconciled) = super::merge::apply_remote_merge_reconcile(
                &lock,
                &repo,
                root,
                worktree_clean,
                plan,
            )? {
                return Ok(Some(reconciled));
            }
        }
    }

    let branch_head = branch_head.ok_or(OakError::NoCommits)?;
    let branch_commit = repo
        .get_commit(&branch_head)?
        .ok_or_else(|| missing_branch_head_error(&branch_name, &parent_name, &branch_head))?;

    let branch_root = branch_commit.manifest_hash.clone();
    merge_tree::require_root(&repo, &branch_root, &branch_name, &parent_name)?;

    // Tree-level 3-way merge with the same per-path rules as `oak merge` and
    // the server, so a file's merge identity is `(content, mode)` everywhere
    // (comparing blob hashes alone once reset executable bits on every pull
    // after a squash to main). An unchanged parent or a one-sided change
    // costs nothing beyond comparing root hashes. Conflict policy (markers,
    // binary keeps branch, modify/delete keeps the survivor) is the shared
    // CLI resolver. Sparse checkouts keep complete tree identities but only
    // in-cone bytes: the merge reads blobs only for real content conflicts,
    // and the working-tree update below only for in-cone files it writes.
    //
    // The merge base's root is resolved with the parent head just fetched from
    // the server: `main` has no local branch row, so the LCA walk needs it.
    let merge_with_parent = || {
        let base_root = super::merge::find_lca_root_with_parent(
            &repo,
            &branch_name,
            &parent_name,
            parent_head.as_ref(),
        )?;
        merge_tree::merge_roots(
            &repo,
            &base_root,
            &branch_root,
            &parent_root,
            &branch_name,
            &parent_name,
            (Some(&branch_head), parent_head.as_ref()),
        )
    };
    let merge = match (&history_remote, &parent_head) {
        (Some(from), Some(parent_head)) => {
            history_repair::with_merge_base(
                &repo,
                from,
                &branch_head,
                parent_head,
                merge_with_parent,
            )
            .await?
        }
        _ => merge_with_parent()?,
    };
    merge.report_kept_both();
    let conflict_paths = &merge.conflict_paths;
    let binary_conflict_paths = &merge.binary_conflict_paths;
    let total_conflicts = merge.conflict_count();

    super::merge::refuse_conflicts_outside_cone(
        &repo,
        conflict_paths.iter().chain(binary_conflict_paths.iter()),
    )?;

    if total_conflicts > 0 {
        write_sync_conflict_state(
            &lock,
            &repo,
            root,
            &branch_name,
            &parent_name,
            parent_head.as_ref(),
            None,
            &branch_root,
            &merge,
        )?;
        return Err(OakError::MergeConflict(total_conflicts));
    }

    // If the merge result is byte-for-byte the current branch tip, the parent
    // had nothing to contribute — don't manufacture an empty sync commit.
    // Doing so would advance this branch's head past a peer's identical head
    // and break idempotency (`oak pull` twice should be a no-op the second
    // time).
    if merge.merged.root == branch_root {
        // The branch still starts from an older main, whose files comparing
        // the branch with main reads.
        if let (Some(from), Some(parent_head)) = (&history_remote, &parent_head) {
            fetch_merge_base(&repo, from, &branch_head, parent_head, BaseFiles::All).await?;
        }
        output::info("Already up to date with parent.");
        return Ok(None);
    }

    complete_sync(
        &lock,
        &repo,
        root,
        &branch_name,
        &parent_name,
        Some(branch_head),
        parent_head.clone(),
        &merge.merged,
        SyncWorktree::Diff(&branch_root),
    )?;

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn reseed_empty_branch_from_parent(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    root: &Path,
    branch_name: &str,
    parent_name: &str,
    branch_head: Option<&Hash>,
    branch_seed_root: Option<&Hash>,
    parent_head: &Hash,
    parent_root: &Hash,
) -> Result<()> {
    if !empty_branch_worktree_is_clean(repo, root, branch_head)? {
        return Err(OakError::DirtyWorkingTree(format!(
            "Branch '{branch_name}' has no commits, but the working tree has uncommitted changes; commit or reset before updating from parent '{parent_name}'."
        )));
    }

    // The clean tree holds the seed (or nothing, for a headless branch), so
    // it moves to the parent by the tree diff: only the files the parent
    // changed since the seed are written or removed.
    let empty = oak_core::Tree::empty_hash();
    let worktree_update = merge_tree::apply_tree_diff(
        lock,
        root,
        repo,
        &[],
        branch_seed_root.unwrap_or(&empty),
        parent_root,
        merge_tree::Removed::Delete,
        branch_name,
        parent_name,
    )?;
    repo.set_branch_head(branch_name, parent_head)?;
    repo.set_head(parent_head)?;
    worktree_update.finish();
    output::success(&format!(
        "Updated empty branch '{branch_name}' to parent '{parent_name}' at {}",
        parent_head.short()
    ));
    Ok(())
}

fn empty_branch_worktree_is_clean(
    repo: &dyn Repository,
    root: &Path,
    branch_head: Option<&Hash>,
) -> Result<bool> {
    if branch_head.is_some() {
        return super::commit::worktree_is_clean_without_storing_blobs(repo, root);
    }

    super::commit::worktree_has_no_unignored_files_without_storing_blobs(repo, root)
}

fn branch_head_is_empty_parent_seed(
    repo: &dyn Repository,
    branch_head: &Hash,
    parent_head: &Hash,
) -> Result<bool> {
    if local_history_contains(repo, parent_head, branch_head)? {
        return Ok(true);
    }
    Ok(false)
}

fn missing_branch_head_error(branch_name: &str, parent_name: &str, branch_head: &Hash) -> OakError {
    OakError::IncompleteAncestry {
        left: branch_name.to_string(),
        right: parent_name.to_string(),
        missing: branch_head.short().to_string(),
    }
}

/// How [`complete_sync`] updates the working tree.
pub(crate) enum SyncWorktree<'a> {
    /// Move a tree that holds this root to the sync result by tree diff —
    /// the no-conflict path, whose tree still shows pre-merge content.
    Diff(&'a Hash),
    /// Reset the whole tree to this manifest (a sync paused by an older
    /// binary, resolved from a whole-tree snapshot).
    Reset(&'a Manifest),
    /// Leave it: after conflict resolution the tree already holds the merge
    /// write-out plus the user's resolutions, and touching it would clobber
    /// the unrelated dirty files the scoped commit deliberately left out.
    Keep,
}

/// Complete the sync: create commit on the current branch, update head.
///
/// `merge_parent` is the parent branch's HEAD at sync time. Stamping it on
/// the sync commit's `merge_parent_hash` lets the LCA finder walk *through*
/// the sync commit into the parent's history when computing future merges,
/// turning a "both branches modified file X" conflict into a clean
/// fast-forward of the branch's resolution.
#[allow(clippy::too_many_arguments)]
fn complete_sync(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    root: &Path,
    branch_name: &str,
    parent_name: &str,
    branch_head: Option<Hash>,
    merge_parent: Option<Hash>,
    merged: &MergedTree,
    worktree: SyncWorktree<'_>,
) -> Result<()> {
    // Diff against the current branch's snapshot to get file changes
    let current_root = match &branch_head {
        Some(bh) => {
            repo.get_commit(bh)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("branch head for '{branch_name}'"),
                    missing: bh.short().to_string(),
                })?
                .manifest_hash
        }
        None => oak_core::Tree::empty_hash(),
    };
    let file_changes = merge_tree::commit_file_changes(
        repo,
        &merged.trees,
        &current_root,
        &merged.root,
        branch_name,
        parent_name,
    )?;
    // Plan the working-tree update, and check its blobs, before the head
    // moves: a head past the tree on disk would let the next commit revert
    // the sync.
    let diff = match worktree {
        SyncWorktree::Diff(from) => Some(merge_tree::WorktreeDiff::plan(
            repo,
            &merged.trees,
            from,
            &merged.root,
            merge_tree::Removed::Delete,
            branch_name,
            parent_name,
        )?),
        _ => None,
    };

    // Publish refs only after the working tree accepted the planned update.
    // In particular, an untracked obstruction must not advance HEAD and make
    // a later pull claim that a failed materialization is already applied.
    let worktree_update = match (worktree, diff) {
        (_, Some(diff)) => diff.apply(lock, root, repo)?,
        (SyncWorktree::Reset(manifest), _) => {
            crate::commands::reset::reset_to_manifest(lock, root, repo, manifest)?;
            crate::worktree_update::WorktreeUpdate::none()
        }
        _ => crate::worktree_update::WorktreeUpdate::none(),
    };

    let author = String::new();

    // Create sync commit on the CURRENT branch (not the parent). Sync
    // commits don't carry a message — feature-branch commits never do.
    // `merge_parent_hash = parent's HEAD at sync time` is what makes a
    // later merge of this branch into the parent find a recent LCA
    // (otherwise the LCA finder falls back to the original fork point
    // and any file modified on both sides since then becomes a conflict).
    let sync_commit_hash = repo.put_tree_commit_and_advance_refs(
        branch_name.to_string(),
        branch_head,
        merge_parent,
        merged.root.clone(),
        &merged.trees,
        author,
        None,
        chrono::Utc::now(),
        file_changes,
    )?;
    // The sync commit is the branch head: the tree on disk is committed.
    worktree_update.finish();

    output::success(&format!(
        "Synced branch '{branch_name}' from '{parent_name}'"
    ));
    output::info(&format!("  commit {}", sync_commit_hash.short()));

    Ok(())
}
