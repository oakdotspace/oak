use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use futures_util::StreamExt;
use oak_core::{
    Blob, Commit, FileChange, Hash, IgnorePatterns, Manifest, ManifestEntry, MetadataKey, OakError,
    Result,
};
use oak_core::{Repository, SqliteRepository};
use serde::{Deserialize, Serialize};

use super::merge_tree::{self, MergedTree};
use crate::atomic_file;
use crate::output;
use crate::workdir_lock::WorkdirLock;

/// On-disk record (`.oak/SYNC_STATE`, JSON) of a conflicted parent-sync,
/// written next to SYNC_HEAD when the 3-way merge pauses for manual
/// resolution. It pins the merge result (`merged_manifest_hash`, stored in
/// the DB) and which paths actually conflicted, so `oak pull --continue`
/// can commit exactly those — instead of snapshotting the whole working
/// tree and sweeping unrelated dirty files into the sync commit. A sync
/// paused by an older binary has no SYNC_STATE; `sync_continue` falls back
/// to the legacy whole-tree scan for it.
#[derive(Serialize, Deserialize)]
struct SyncState {
    merged_manifest_hash: String,
    conflict_paths: Vec<String>,
}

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

async fn sync_from(
    path: &Path,
    branch_open_at_pull_start: Option<&str>,
    source: SyncParent<'_>,
) -> Result<Option<super::merge::RemoteMergeReconcile>> {
    let ctx = crate::resolve::resolve(path)?;
    let root = &ctx.work_tree;

    // Check if a sync or merge is already in progress
    if root.join(".oak/SYNC_HEAD").exists() {
        return Err(OakError::MergeFailed(
            "A sync is already in progress. Use 'oak pull --continue' or 'oak pull --abort'."
                .to_string(),
        ));
    }
    if root.join(".oak/MERGE_HEAD").exists() {
        return Err(OakError::MergeInProgress);
    }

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
        output::info("Parent branch has no commits yet — nothing to sync.");
        return Ok(None);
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

    // The merge base's root, resolved with the parent head just fetched from
    // the server: `main` has no local branch row, so the LCA walk needs it.
    let base_root = super::merge::find_lca_root_with_parent(
        &repo,
        &branch_name,
        &parent_name,
        parent_head.as_ref(),
    )?;

    // Tree-level 3-way merge with the same per-path rules as `oak merge` and
    // the server, so a file's merge identity is `(content, mode)` everywhere
    // (comparing blob hashes alone once reset executable bits on every pull
    // after a squash to main). An unchanged parent or a one-sided change
    // costs nothing beyond comparing root hashes. Conflict policy (markers,
    // binary keeps branch, modify/delete keeps the survivor) is the shared
    // CLI resolver. Sparse checkouts keep complete tree identities but only
    // in-cone bytes: the merge reads blobs only for real content conflicts,
    // and the working-tree update below only for in-cone files it writes.
    let merge = merge_tree::merge_roots(
        &repo,
        &base_root,
        &branch_root,
        &parent_root,
        &branch_name,
        &parent_name,
        (Some(&branch_head), parent_head.as_ref()),
    )?;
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
            &merge.merged,
            conflict_paths,
            binary_conflict_paths,
        )?;
        return Err(OakError::MergeConflict(total_conflicts));
    }

    // If the merge result is byte-for-byte the current branch tip, the parent
    // had nothing to contribute — don't manufacture an empty sync commit.
    // Doing so would advance this branch's head past a peer's identical head
    // and break idempotency (`oak pull` twice should be a no-op the second
    // time).
    if merge.merged.root == branch_root {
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

    let author = super::authorship::new_commit_author();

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

/// Persist a paused (conflicted) sync: write the conflicted tree to the
/// working directory, record the merge result (manifest + SYNC_STATE) so
/// `oak pull --continue` commits exactly "merge result + the user's
/// resolutions", and write SYNC_HEAD/SYNC_MSG. Shared by the parent-sync
/// phase of `oak pull` and the snapshot re-parent path.
///
/// SYNC_HEAD lines: parent branch name, branch name, the parent's HEAD at
/// sync time (stamped as `merge_parent_hash` on the resolved commit), and —
/// only for a re-parent — a fourth line holding the branch's old tip. The
/// fourth line tells `sync_continue` to parent the resolved commit on the
/// recorded parent head (re-seeding the branch there) and to stamp the old
/// tip as `merge_parent_hash` instead, so the pre-re-parent history stays
/// reachable. Older SYNC_HEAD files (two or three lines) keep their existing
/// behavior.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_sync_conflict_state(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    root: &Path,
    branch_name: &str,
    parent_name: &str,
    parent_head: Option<&Hash>,
    reseed_old_tip: Option<&Hash>,
    worktree_root: &Hash,
    merged: &MergedTree,
    conflict_paths: &[String],
    binary_conflict_paths: &[String],
) -> Result<()> {
    // Persist the merge result itself (its trees plus a SYNC_STATE record
    // of its root and the conflicted paths). That's what lets
    // `sync_continue` commit exactly "3-way merge result + the user's
    // conflict resolutions" instead of snapshotting the whole working tree
    // — which used to silently sweep every unrelated dirty file into the
    // sync commit. Written before SYNC_HEAD so a crash between the two
    // leaves no SYNC_STATE-less half-state behind (SYNC_HEAD is what
    // `--continue` keys off).
    merged.store(repo)?;

    // Write the files the merge changed relative to the tree on disk
    // (`worktree_root`) and remove the ones it dropped — the parent's
    // deletions and the old side of its renames — as a clean sync would.
    // Leaving them would keep files on disk that match the branch HEAD, so
    // `oak status` can't show them, while builds and tests still see them.
    // A path the write-out changes that holds uncommitted work (an edit, an
    // untracked file, a local deletion) refuses the sync before anything is
    // written: see `worktree_update::classify`.
    let diff = merge_tree::WorktreeDiff::plan(
        repo,
        &[],
        worktree_root,
        &merged.root,
        merge_tree::Removed::Delete,
        branch_name,
        parent_name,
    )?;
    let worktree_update = diff.apply(lock, root, repo)?;

    let state = SyncState {
        merged_manifest_hash: merged.root.0.clone(),
        conflict_paths: conflict_paths
            .iter()
            .chain(binary_conflict_paths.iter())
            .cloned()
            .collect(),
    };
    let state_json =
        serde_json::to_string_pretty(&state).map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    atomic_file::write_atomic(&root.join(".oak/SYNC_STATE"), state_json)?;

    let sync_head_path = root.join(".oak/SYNC_HEAD");
    let sync_msg_path = root.join(".oak/SYNC_MSG");
    let parent_head_line = parent_head.map(|h| h.0.as_str()).unwrap_or_default();
    let mut sync_head = format!("{parent_name}\n{branch_name}\n{parent_head_line}");
    if let Some(old_tip) = reseed_old_tip {
        sync_head.push('\n');
        sync_head.push_str(old_tip.as_str());
    }
    atomic_file::write_atomic(&sync_head_path, sync_head)?;
    atomic_file::write_atomic(
        &sync_msg_path,
        format!("Sync branch '{branch_name}' from '{parent_name}'"),
    )?;
    // SYNC_HEAD now explains the conflicted tree.
    worktree_update.finish();

    let total_conflicts = conflict_paths.len() + binary_conflict_paths.len();
    output::warning(&format!(
        "Sync conflict: {total_conflicts} file(s) need manual resolution"
    ));
    for p in conflict_paths {
        output::info(&format!("  CONFLICT (content): {p}"));
    }
    for p in binary_conflict_paths {
        output::info(&format!("  CONFLICT (binary): {p} - kept branch version"));
    }
    output::info("");
    output::info("Fix the conflicts and then run 'oak pull --continue'");
    output::info("To abort the sync, run 'oak pull --abort'");

    Ok(())
}

/// What a completed `oak pull --continue` did: the branch the paused sync
/// belonged to (not necessarily the one checked out now), the parent it was
/// synced from, and that branch's head after the sync commit — read back
/// under the same working-directory lock that wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncContinued {
    pub branch: String,
    pub parent: String,
    pub head: Option<String>,
}

/// Continue a sync after conflicts have been resolved.
/// Called by `oak pull --continue`.
pub fn sync_continue(path: &Path) -> Result<SyncContinued> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let db_path = ctx.db_path()?;
    let repo = SqliteRepository::open(&db_path)?;

    let sync_head_path = root.join(".oak/SYNC_HEAD");
    let sync_msg_path = root.join(".oak/SYNC_MSG");

    if !sync_head_path.exists() {
        return Err(OakError::NoSyncInProgress);
    }

    // Read sync state. Line 3 (`parent_head`) is optional — older SYNC_HEAD
    // files written before this field existed only have two lines; we
    // tolerate that and fall back to `merge_parent_hash = None` for the
    // resolved commit (preserving prior behavior).
    let sync_head_content = fs::read_to_string(&sync_head_path)?;
    let mut lines = sync_head_content.lines();
    let parent_name = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt SYNC_HEAD".to_string()))?
        .to_string();
    let branch_name = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt SYNC_HEAD".to_string()))?
        .to_string();
    let merge_parent = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Hash(s.to_string()));
    // Line 4 (only written by the re-parent path): the branch's pre-re-parent
    // tip. Its presence means the resolved commit must be parented on the
    // recorded parent head (line 3) — re-seeding the branch there — with the
    // old tip stamped as merge_parent so prior history stays reachable.
    let reseed_old_tip = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Hash(s.to_string()));

    // Read the scoped sync state before scanning for conflict delimiters so
    // current syncs only inspect the paths that actually conflicted. Older
    // paused syncs have no SYNC_STATE, so they keep the legacy whole-tree
    // fallback.
    let sync_state_path = root.join(".oak/SYNC_STATE");
    let state: Option<SyncState> = load_sync_state(&sync_state_path)?;

    // Scan working directory for remaining conflict marker delimiters. This
    // intentionally rejects stray column-zero marker lines, not just balanced
    // conflict blocks.
    let ignore = IgnorePatterns::new(root)?;
    let conflicted = match &state {
        Some(state) => {
            super::merge::find_conflict_marker_delimiters_in_paths(root, &state.conflict_paths)?
        }
        None => super::merge::find_conflict_marker_delimiters(root, root, &ignore)?,
    };

    if !conflicted.is_empty() {
        output::error(&format!(
            "{} file(s) still have conflict markers:",
            conflicted.len()
        ));
        for p in &conflicted {
            output::info(&format!("  {p}"));
        }
        output::info("Edit these files to resolve conflicts, then run 'oak pull --continue'");
        return Err(OakError::MergeConflict(conflicted.len()));
    }

    // Re-hash the working tree from disk (no-cache scan): the recorded sync
    // commit must reflect on-disk content and can never echo a stale
    // path-keyed stat-cache row from another branch's version of a file
    // (the foreign-blob bug). This path runs once per conflicted pull, so
    // the extra hashing is cheap.
    let entries = crate::commands::commit::scan_working_dir_no_cache(root, root, &repo, &ignore)?;
    let scanned = repo.manifest_of(entries)?;

    let branch_head = repo.get_branch_head(&branch_name)?;

    // Scope the sync commit to the recorded merge result plus the user's
    // conflict resolutions. Without SYNC_STATE (sync paused by an older
    // binary) fall back to the legacy whole-tree snapshot — which sweeps
    // unrelated dirty files into the sync commit, the behavior SYNC_STATE
    // exists to prevent.
    let (final_manifest, reset_workdir) = match &state {
        Some(state) => {
            let merged_manifest_hash = Hash(state.merged_manifest_hash.clone());
            let Some(merged) = repo.get_manifest(&merged_manifest_hash)? else {
                return Err(super::merge::incomplete_manifest_error(
                    &branch_name,
                    &parent_name,
                    std::slice::from_ref(&merged_manifest_hash),
                ));
            };
            let scoped = scope_sync_commit_to_merge(
                &lock,
                &repo,
                root,
                &ignore,
                &merged,
                &scanned,
                &state.conflict_paths,
                &branch_name,
                &parent_name,
                branch_head.as_ref(),
            )?;
            // The tree already holds the merge write-out, the user's
            // resolutions, and their unrelated dirty files — don't reset it.
            (scoped, false)
        }
        None => (scanned, true),
    };

    // A re-parent sync parents the resolved commit on the recorded parent
    // head (line 3) and keeps the old tip reachable via merge_parent_hash;
    // a regular sync parents on the branch's tip as before.
    let (commit_parent, commit_merge_parent) = match reseed_old_tip {
        Some(old_tip) => (merge_parent, Some(old_tip)),
        None => (branch_head, merge_parent),
    };

    complete_sync(
        &lock,
        &repo,
        root,
        &branch_name,
        &parent_name,
        commit_parent,
        commit_merge_parent,
        &MergedTree::from_entries(&repo, &final_manifest.entries)?,
        if reset_workdir {
            SyncWorktree::Reset(&final_manifest)
        } else {
            SyncWorktree::Keep
        },
    )?;

    let head = repo
        .get_branch_head(&branch_name)?
        .map(|hash| hash.to_string());

    // Clean up sync state files
    fs::remove_file(&sync_head_path).ok();
    fs::remove_file(&sync_msg_path).ok();
    fs::remove_file(&sync_state_path).ok();

    Ok(SyncContinued {
        branch: branch_name,
        parent: parent_name,
        head,
    })
}

fn load_sync_state(path: &Path) -> Result<Option<SyncState>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let state = serde_json::from_str(&raw).map_err(|e| {
        OakError::MergeFailed(format!("invalid sync state '{}': {e}", path.display()))
    })?;
    Ok(Some(state))
}

/// Build the manifest a conflicted sync should actually commit: the recorded
/// 3-way merge result with each conflicted path replaced by the user's
/// on-disk resolution (a conflict path missing from disk was resolved by
/// deleting the file).
///
/// Everything else the whole-tree scan found is deliberately NOT committed:
/// a parent-sync is a merge, not a snapshot, and unrelated dirty files —
/// edits in flight, untracked scratch files, or working-tree corruption left
/// behind by a buggy clone — must stay uncommitted local changes. They're
/// reported loudly so a later plain `oak commit` (which IS a whole-tree
/// snapshot) doesn't pick them up unnoticed.
///
/// Files the merge dropped (parent deleted them) that sit on disk untouched
/// are removed here, the same way a fast-forward pull applies upstream
/// deletions — otherwise they'd linger as untracked files and resurrect on
/// the next commit. A dropped path with local modifications is kept on disk
/// and reported instead.
#[allow(clippy::too_many_arguments)]
fn scope_sync_commit_to_merge(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    root: &Path,
    ignore: &IgnorePatterns,
    merged: &Manifest,
    scanned: &Manifest,
    conflict_paths: &[String],
    branch_name: &str,
    parent_name: &str,
    branch_head: Option<&Hash>,
) -> Result<Manifest> {
    use std::collections::{HashMap, HashSet};

    let conflicts: HashSet<&str> = conflict_paths.iter().map(|s| s.as_str()).collect();
    let mut disk: HashMap<&str, &ManifestEntry> = scanned
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let merged_by_path: HashMap<&str, &ManifestEntry> = merged
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();

    let mut entries: Vec<ManifestEntry> = Vec::with_capacity(merged.entries.len());
    for entry in &merged.entries {
        if conflicts.contains(entry.path.as_str()) {
            if let Some(resolved) = disk.get(entry.path.as_str()) {
                entries.push((*resolved).clone());
            }
            // else: resolved by deletion — drop the entry.
        } else {
            entries.push(entry.clone());
        }
    }
    let final_manifest = repo.manifest_of(entries)?;
    let final_paths: HashSet<&str> = final_manifest
        .entries
        .iter()
        .map(|e| e.path.as_str())
        .collect();

    // Apply the merge's deletions to disk first: tracked at the branch tip,
    // dropped from the merge result, and on disk unmodified. These are the
    // parent's deletions landing, not local changes — they must not show up
    // in the dirty-files report below. A dropped path with local
    // modifications is left on disk and reported instead. A dropped path
    // that is a final file under another case spelling (a case-insensitive
    // filesystem keeps the branch's spelling through the conflict write-out)
    // is renamed to the final spelling, whatever its content.
    let mut deleted: HashSet<String> = HashSet::new();
    let mut case_renames = crate::materialize::CaseRenames::new(&final_manifest)
        .within_cone(super::merge::active_cone(repo)?.as_ref());
    if let Some(bh) = branch_head {
        let branch_commit = repo
            .get_commit(bh)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: bh.short().to_string(),
            })?;
        // Hash comparison only: out-of-cone bytes needn't be local.
        let branch_manifest = super::merge::manifest_for_commit_or_unavailable_in_cone(
            repo,
            &branch_commit,
            branch_name,
            parent_name,
            super::merge::active_cone(repo)?.as_ref(),
        )?;
        for entry in &branch_manifest.entries {
            if final_paths.contains(entry.path.as_str()) {
                continue;
            }
            let Some(on_disk) = disk.get(entry.path.as_str()) else {
                continue; // already gone from disk
            };
            let file_path = root.join(&entry.path);
            match fs::symlink_metadata(&file_path) {
                // lstat: delete the file or symlink itself, never what a
                // symlink points at; a directory here means the path was
                // replaced — leave it for the next scan to report.
                Ok(md) if !md.is_dir() => {}
                _ => continue,
            }
            if case_renames.claims(root, &entry.path) {
                continue; // a final file spelled differently — renamed below
            }
            if on_disk.blob_hash != entry.blob_hash || on_disk.mode != entry.mode {
                continue; // locally modified — reported as dirty, kept
            }
            fs::remove_file(&file_path)?;
            deleted.insert(entry.path.clone());
        }
    }
    let (respelled, cache_upserts) =
        super::merge::respell_dropped_paths(root, lock.oak_dir(), case_renames, &mut disk);
    if !deleted.is_empty() || !respelled.is_empty() {
        // The no-cache scan above seeded rows for these paths; drop them
        // along with the files, and re-stat the renamed ones.
        let deleted_list: Vec<String> = deleted.iter().cloned().collect();
        let pruned = [deleted_list.as_slice(), &respelled].concat();
        repo.update_stat_cache(&cache_upserts, &pruned)?;
        crate::materialize::prune_emptied_dirs(root, ignore, &deleted_list)?;
    }

    // Dirty files outside the conflict set: on disk but diverging from the
    // merge result (modified or brand new), or in the merge result but gone
    // from disk. All stay uncommitted.
    let mut dirty: Vec<String> = Vec::new();
    for (&path, entry) in &disk {
        if conflicts.contains(path) || deleted.contains(path) {
            continue;
        }
        match merged_by_path.get(path) {
            Some(m) if m.blob_hash == entry.blob_hash && m.mode == entry.mode => {}
            _ => dirty.push(path.to_string()),
        }
    }
    for entry in &merged.entries {
        if !conflicts.contains(entry.path.as_str()) && !disk.contains_key(entry.path.as_str()) {
            dirty.push(format!("{} (locally deleted)", entry.path));
        }
    }

    if !dirty.is_empty() {
        dirty.sort();
        output::warning(&format!(
            "{} file(s) with local changes unrelated to this sync were NOT \
             included in the sync commit and remain uncommitted:",
            dirty.len()
        ));
        const LIST_LIMIT: usize = 10;
        for path in dirty.iter().take(LIST_LIMIT) {
            output::info(&format!("  {path}"));
        }
        if dirty.len() > LIST_LIMIT {
            output::info(&format!("  … and {} more", dirty.len() - LIST_LIMIT));
        }
        output::info("Review them with 'oak status'; a plain 'oak commit' will include them.");
    }

    Ok(final_manifest)
}

/// Abort a sync in progress.
/// Called by `oak pull --abort`.
pub fn sync_abort(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let db_path = ctx.db_path()?;
    let repo = SqliteRepository::open(&db_path)?;

    let sync_head_path = root.join(".oak/SYNC_HEAD");
    let sync_msg_path = root.join(".oak/SYNC_MSG");

    if !sync_head_path.exists() {
        return Err(OakError::NoSyncInProgress);
    }

    let sync_state_path = root.join(".oak/SYNC_STATE");
    let restore_status = super::merge::abort_recorded_merge_state(
        &lock,
        root,
        &repo,
        &sync_head_path,
        &sync_msg_path,
        &sync_state_path,
    );

    if restore_status == super::merge::AbortRestoreStatus::Restored {
        output::success("Sync aborted, working directory restored");
    } else if restore_status == super::merge::AbortRestoreStatus::PartiallyRestored {
        output::success(
            "Sync aborted; working directory partially restored and untracked files preserved",
        );
    } else {
        output::success("Sync aborted; working directory left unchanged");
    }

    Ok(())
}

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

/// Walk `from`'s local ancestry (parent + merge-parent edges) looking for
/// `target`. Bounded; missing rows just end their chain.
pub(crate) fn local_history_contains(
    repo: &dyn Repository,
    from: &Hash,
    target: &Hash,
) -> Result<bool> {
    const MAX_WALK: usize = 100_000;
    let mut queue = std::collections::VecDeque::from([from.clone()]);
    let mut seen = std::collections::HashSet::new();
    let mut walked = 0usize;
    while let Some(hash) = queue.pop_front() {
        if walked >= MAX_WALK || !seen.insert(hash.0.clone()) {
            continue;
        }
        walked += 1;
        if &hash == target {
            return Ok(true);
        }
        if let Some(commit) = repo.get_commit(&hash)? {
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
    let seed = match super::push::fetch_remote_branch_head(
        &client,
        remote,
        &endpoint,
        branch_name,
        api_key,
    )
    .await?
    {
        Some(seed) => seed,
        None => {
            match fetch_parent_from_server(repo, oak_core::DEFAULT_BRANCH, AncestryNeed::Complete)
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
        super::blob_fetch::ensure_commits_local(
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
    super::blob_fetch::ensure_blobs_local(repo, remote, owner, repo_name, api_key, &seed_blobs)
        .await?;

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
    let base_root = super::merge::find_lca_root_with_parent(
        repo,
        branch_name,
        oak_core::DEFAULT_BRANCH,
        Some(&seed),
    )?;
    let merge = merge_tree::merge_roots(
        repo,
        &base_root,
        &old_tip_root,
        &seed_root,
        branch_name,
        &seed_commit.branch_name,
        (Some(&old_tip), Some(&seed)),
    )?;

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

/// Apply a conflict-free [`ReparentPlan`]: record the overlay as one new
/// commit parented on the seed (old tip kept reachable via
/// `merge_parent_hash`), move the branch there, and — when the working tree
/// was clean and a workdir lock is held — reset the tree to the overlay.
/// A dirty tree is left untouched, exactly like `oak switch -c` carrying
/// dirty files onto a new branch.
/// Does `seed`'s history contain `tip`? Walks parent and merge-parent
/// edges, using local rows where present and fetching missing ones from
/// `/commits/info`. Every fetched row must reproduce its hash
/// (`Commit::rehydrate_verified`) before its edges are trusted; verified rows
/// are stored (content-addressed, inert). Bounded; running out of budget or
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
        if let Some(commit) = repo.get_commit(&hash)? {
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
        .await
        .unwrap_or_default();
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
        super::authorship::new_commit_author(),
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

// ---------------------------------------------------------------------------
// Server fetch path (used when the parent branch isn't materialized locally,
// or its local head is stale — both are true for `main` in practice).
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RepoInfoResponse {
    #[serde(default)]
    head: Option<String>,
    #[serde(default)]
    encrypted_paths: Option<String>,
}

/// Fetch the parent branch's HEAD commit + manifest + missing blobs from
/// the remote, materialize them in local storage, and return the head
/// hash. Always re-reads from the server — local state for `main` is
/// unreliable (no branch row by design; the `branch_heads` row, if
/// present at all, may be from a prior orphaned pull and lag the real
/// remote HEAD).
///
/// The synthesized local commit copies `parent_hash` and
/// `merge_parent_hash` from the server's commit (via `/commits/info`) so
/// the LCA finder can walk back through the chain on later merges/syncs
/// — without that linkage, every multi-merge cycle drops the LCA to an
/// empty manifest and surfaces a full-file conflict on every changed
/// path.
///
/// Cost: one HTTP call to resolve the head, one to fetch commit
/// metadata, plus one tree-listing call per directory under it, plus
/// one raw-blob fetch for every file whose hash isn't already in our
/// blobs table. Repos that have been clone / pull'd recently will hit
/// the blob fast-path for most files.
pub(crate) async fn fetch_parent_from_server(
    repo: &dyn Repository,
    parent_name: &str,
    need: AncestryNeed,
) -> Result<Option<Hash>> {
    match fetch_parent_from_server_with_remote(repo, parent_name, None, need).await {
        Ok(head) => Ok(head),
        Err(err) => {
            record_parent_integrity_failure_if_any(repo, parent_name, &err);
            Err(err)
        }
    }
}

pub(crate) async fn fetch_parent_from_server_with_remote(
    repo: &dyn Repository,
    parent_name: &str,
    remote_override: Option<&str>,
    need: AncestryNeed,
) -> Result<Option<Hash>> {
    fetch_parent_from_server_with_remote_quiet(repo, parent_name, remote_override, false, need)
        .await
}

/// How much of the parent's commit graph a `fetch_parent_*` caller needs.
///
/// Either way the parent's head commit row is stored only after
/// `Commit::rehydrate_verified` reproduces the server's hash, its snapshot is
/// hydrated, and the branch/head pointers end up identical. The variants
/// differ only in how much *ancestry* is linked below that head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AncestryNeed {
    /// The caller only uses the parent's head (`oak switch -c`,
    /// `oak agent state --refresh`, remote-branch seed lookup). The only
    /// difference from `Complete`: when the server's head is *already* the
    /// local, hydrated parent head, pre-existing gaps below it (a shallow
    /// clone's boundary, partial state from older binaries) are not walked
    /// and repaired here — the local graph is untouched, so every reader sees
    /// exactly what it saw before the call, and the next `Complete` caller
    /// repairs before any merge-base use. A *moved* head always links the
    /// complete ancestry, exactly like `Complete`: advancing the shared local
    /// ref must never leave other local branches' fork points less resolvable
    /// than a complete refresh would. The legacy parentless-head repair also
    /// still runs.
    HeadOnly,
    /// The caller computes a merge base, re-parents, or decides containment
    /// (sync/pull, push re-parent, merge finish/recovery, `oak fetch` as the
    /// advertised history repair): link the complete ancestry closure and
    /// repair gaps left by shallow clones or older binaries.
    Complete,
}

pub(crate) async fn fetch_parent_from_server_with_remote_quiet(
    repo: &dyn Repository,
    parent_name: &str,
    remote_override: Option<&str>,
    quiet: bool,
    need: AncestryNeed,
) -> Result<Option<Hash>> {
    fetch_parent_with_bounds(
        repo,
        parent_name,
        remote_override,
        quiet,
        need,
        FetchBounds::Unbounded,
    )
    .await
}

/// How long a parent fetch may wait on the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchBounds {
    /// The transfer commands (`oak fetch`, `oak pull`, merge): no deadline,
    /// so a slow link never cuts a long transfer off.
    Unbounded,
    /// A head verification made on the way to something else (branch
    /// creation, `oak merge --dry-run`, `agent state --refresh`): the head
    /// request has a short total deadline, and every later request fails
    /// when the server stalls (connect and per-read idle deadlines) instead
    /// of hanging the command. A transfer that keeps making progress is
    /// never cut off.
    HeadProbe,
}

pub(crate) async fn fetch_parent_with_bounds(
    repo: &dyn Repository,
    parent_name: &str,
    remote_override: Option<&str>,
    quiet: bool,
    need: AncestryNeed,
    bounds: FetchBounds,
) -> Result<Option<Hash>> {
    // This path resolves `main`'s head through the repo info endpoint;
    // refuse rather than silently fetching main's head under another name.
    if parent_name != "main" {
        return Err(OakError::BranchNotFound(format!(
            "Parent branch '{parent_name}' is not 'main'; branches parent onto 'main'."
        )));
    }

    let remote = if let Some(remote) = remote_override {
        remote.trim_end_matches('/').to_string()
    } else {
        repo.get_metadata(MetadataKey::RemoteUrl)?.ok_or_else(|| {
            OakError::Server("Repository has no remote configured. Run `oak push` first.".into())
        })?
    };
    let remote = remote.trim_end_matches('/').to_string();
    let (owner, repo_name) = super::read_repo_identity(repo)?;
    let api_key = super::credentials::effective_token_for_repository(&remote, repo);

    let client = match bounds {
        FetchBounds::Unbounded => crate::http::api_client(),
        FetchBounds::HeadProbe => crate::http::stall_bounded_api_client(),
    };

    if quiet {
        output::vlog(&format!("Updating '{parent_name}' from {remote}…"));
    } else {
        output::info(&format!("Updating '{parent_name}' from {remote}…"));
    }

    // 1. Resolve parent's HEAD via the repo info endpoint. Non-success goes
    // through `server_error` rather than `error_for_status`: the latter
    // passes 3xx through (redirects are disabled on `api_client`), so a
    // moved host would surface as a JSON decode error instead of the
    // structured `RemoteMoved` that `oak fetch` / `oak pull` know how to
    // follow.
    let info_url = format!("{remote}/api/{owner}/{repo_name}");
    let head_request = with_auth(client.get(&info_url), api_key.as_deref());
    let resp =
        match bounds {
            FetchBounds::Unbounded => head_request
                .send()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?,
            FetchBounds::HeadProbe => {
                let timeout = crate::http::head_probe_timeout();
                head_request.timeout(timeout).send().await.map_err(|e| {
                    OakError::Http(crate::http::transport_failure_reason(&e, timeout))
                })?
            }
        };
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let info: RepoInfoResponse = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if let Some(target) = super::access::RepoTarget::for_endpoint(
        &remote,
        &format!("{owner}/{repo_name}"),
        api_key.as_deref(),
    ) {
        crate::crypt_state::refresh(
            repo,
            &target,
            info.encrypted_paths.as_deref(),
            crate::crypt_state::WhenLocked::Refuse,
        )
        .await?;
    }
    // No HEAD means the parent branch (`main`) hasn't been bootstrapped by
    // any squash-merge yet. That's a legitimate state — a repo where peers
    // have only pushed feature branches — not an error. Report "no parent
    // head" so the caller can treat the sync as a no-op.
    let Some(head_str) = info.head else {
        record_parent_checked(repo, parent_name, None);
        return Ok(None);
    };
    let head_hash = Hash(head_str.clone());

    // If we already have this commit, the local branch_heads row already
    // points at it, AND the manifest's blobs are all present, nothing to
    // fetch. The hydration check matters because older binaries could publish
    // `main`'s commit/manifest before every blob was local; trusting only the
    // commit row leaves the next sync/reset to fail with a bare "Blob not
    // found" during materialization.
    let local_head = repo.get_branch_head(parent_name)?;
    if local_head.as_ref() == Some(&head_hash) && parent_snapshot_is_hydrated(repo, &head_hash)? {
        let local_commit =
            repo.get_commit(&head_hash)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("parent head for '{parent_name}'"),
                    missing: head_hash.short().to_string(),
                })?;
        // Older `oak merge` binaries stored the server's squash commit under
        // its hash with a placeholder author and the client's clock, so the
        // row can't reproduce that hash (`oak doctor file` reports it
        // corrupt). Re-derive it from the server; the repair never touches
        // edges, so the reads below are unaffected.
        if local_commit.verify_fields().is_err() {
            if let Some(verified) = fetch_verified_commit(
                &client,
                &remote,
                &owner,
                &repo_name,
                &head_hash,
                api_key.as_deref(),
            )
            .await
            {
                store_verified_commit(repo, &verified)?;
            }
        }
        let local_parent = local_commit.parent_hash.clone();
        let local_merge_parent = local_commit.merge_parent_hash.clone();
        let parentless_head_with_other_main_commits = local_parent.is_none()
            && local_merge_parent.is_none()
            && repo
                .get_commits_for_branch(parent_name)?
                .into_iter()
                .any(|commit| commit.hash != head_hash);
        // The head didn't move, so the local graph readers see is unchanged.
        // A head-only caller therefore skips the (history-sized) walk for
        // gaps below it — a shallow clone's boundary or older binaries'
        // partial state — which the next `Complete` caller repairs before any
        // merge-base use. A parentless legacy head row is repaired either way:
        // it would read as a root, not as a gap.
        if parentless_head_with_other_main_commits
            || (need == AncestryNeed::Complete
                && local_ancestry_has_missing_edges(
                    repo,
                    [local_parent.clone(), local_merge_parent.clone()],
                )?)
        {
            // Only the head's parent edges are read here, never its trees.
            let head_meta = fetch_commit_metadata(
                &client,
                &remote,
                &owner,
                &repo_name,
                &head_hash,
                api_key.as_deref(),
                true,
                None,
            )
            .await
            // Best effort: the local edges below still seed the repair.
            .unwrap_or_default();
            let report = backfill_parent_ancestor_chain(
                repo,
                &client,
                &remote,
                &owner,
                &repo_name,
                vec![
                    local_parent,
                    local_merge_parent,
                    head_meta.parent_hash,
                    head_meta.merge_parent_hash,
                ],
                api_key.as_deref(),
            )
            .await?;
            report_parent_backfill(parent_name, &report);
        }
        reconcile_synthetic_main(repo, &head_hash)?;
        ensure_branch_row(repo, parent_name)?;
        record_parent_checked(repo, parent_name, Some(&head_hash));
        return Ok(Some(head_hash));
    }

    // 2. Fetch the head commit's metadata first. Current servers ship the
    //    commit's manifest hash plus its tree objects with `/commits/info`,
    //    which lets us reconstruct the manifest with file modes intact and —
    //    critically for Invariant 1 — store it under the server's manifest
    //    hash verbatim instead of a locally recomputed one.
    //    The directories of the last head verified hydrated are local, so
    //    only the ones that differ are asked for: a small change to a large
    //    repository is a small answer.
    let base = hydrated_base(repo)?.filter(|(commit, _)| *commit != head_hash);
    let fetch_meta = |base: Option<Hash>| {
        let (client, remote) = (&client, &remote);
        let (owner, repo_name, head_hash) = (&owner, &repo_name, &head_hash);
        let api_key = api_key.as_deref();
        async move {
            fetch_commit_metadata(
                client,
                remote,
                owner,
                repo_name,
                head_hash,
                api_key,
                false,
                base.as_ref(),
            )
            .await
        }
    };
    let mut meta = fetch_meta(base.as_ref().map(|(commit, _)| commit.clone())).await?;

    // 3. Check the server shipped the head's canonical tree objects. Older
    //    servers that omit `/commits/info` trees cannot provide enough data
    //    to preserve file modes or the server's manifest hash, so fail
    //    instead of publishing a guessed local main.
    //
    //    The files whose blobs must be local: those that changed since the
    //    last head verified hydrated (its other blobs are local, and blobs are
    //    never deleted), or every file when there is none.
    let base_root = base.as_ref().map(|(_, root)| root);
    let mut snapshot = head_snapshot(repo, &meta, base_root)?;
    if snapshot.is_none() && base_root.is_some() {
        // What was left out could not be read here after all.
        meta = fetch_meta(None).await?;
        snapshot = head_snapshot(repo, &meta, None)?;
    }
    let Some((head_manifest_hash, entries)) = snapshot else {
        return Err(OakError::Server(
            "remote commit metadata did not include canonical tree objects; update the server before syncing this parent branch".to_string(),
        ));
    };

    // 4. Fetch any blob we don't already have, and the commits below the head
    //    (6b), which wait on nothing the blobs do.
    let mut wanted: Vec<&ManifestEntry> = Vec::new();
    let mut unique = std::collections::HashSet::new();
    for entry in &entries {
        if unique.insert(&entry.blob_hash)
            && !repo.has_blob(&entry.blob_hash)?
            && !oak_core::ensure_empty_blob(repo, &entry.blob_hash)?
        {
            wanted.push(entry);
        }
    }
    let ancestors = backfill_parent_ancestor_chain(
        repo,
        &client,
        &remote,
        &owner,
        &repo_name,
        vec![meta.parent_hash.clone(), meta.merge_parent_hash.clone()],
        api_key.as_deref(),
    );
    let batched = repo
        .as_sqlite()
        .filter(|_| wanted.len() > RAW_FETCH_MAX_FILES);
    let report = if let Some(repo) = batched {
        let hashes: Vec<Hash> = wanted.iter().map(|entry| entry.blob_hash.clone()).collect();
        for page in hashes.chunks(BATCH_FETCH_PAGE_FILES) {
            super::blob_fetch::ensure_blobs_local(
                repo,
                &remote,
                &owner,
                &repo_name,
                api_key.as_deref(),
                page,
            )
            .await?;
        }
        ancestors.await?
    } else {
        let files = fetch_raw_files(
            &client,
            format!("{remote}/api/{owner}/{repo_name}/raw/{head_str}"),
            &wanted,
            api_key.as_deref(),
        );
        let (files, report) = tokio::join!(files, ancestors);
        for blob in files? {
            repo.store_blob(&blob)?;
        }
        report?
    };
    if !wanted.is_empty() {
        output::info(&format!("  downloaded {} new file(s)", wanted.len()));
    }

    // 5. Store the server's own tree objects so `get_manifest(head_manifest_hash)`
    //    resolves the exact tree the server has, including file modes.
    for tree in &meta.trees {
        repo.store_tree(tree)?;
    }

    // 6. Synthesize a local commit row for the parent's HEAD only after the
    //    server provides every field needed to recompute its content address.
    //    Storing a row under the server's hash with placeholder metadata breaks
    //    the content-addressed invariant and corrupts later ancestry walks.
    let head_parent = meta.parent_hash.clone();
    let files = if let Some(files) = meta.files {
        files
    } else {
        // Best effort only: fetch paths prefer server-provided file rows.
        // The manifest diff can only succeed when both sides are already
        // local; otherwise it returns empty rather than inventing changes.
        files_for_remote_commit(repo, head_parent.as_ref(), &head_manifest_hash)?
    };
    let author = meta.author.ok_or_else(|| {
        OakError::Server("remote commit metadata omitted author for parent head".to_string())
    })?;
    let timestamp = meta.timestamp.ok_or_else(|| {
        OakError::Server("remote commit metadata omitted timestamp for parent head".to_string())
    })?;
    // The head of the parent branch was committed *on* the parent branch, so
    // its own branch name and `parent_name` agree; still prefer the server's
    // field when present since branch_name is part of the hash preimage.
    let head_branch_name = meta.branch_name.unwrap_or_else(|| parent_name.to_string());
    // `rehydrate_verified` proves the metadata reproduces the server's hash,
    // tolerating the microsecond truncation Postgres applied to commits that
    // hashed nanosecond timestamps (every pre-truncation squash merge).
    let commit = Commit::rehydrate_verified(
        &head_hash,
        head_branch_name,
        meta.parent_hash,
        meta.merge_parent_hash,
        head_manifest_hash,
        author,
        meta.message,
        files,
        timestamp,
    )
    .map_err(|e| {
        OakError::InvalidHash(format!(
            "remote commit metadata for parent head does not reproduce its hash: {e}"
        ))
    })?;
    store_verified_commit(repo, &commit)?;

    // 6b. The parent commit chain, backfilled above. That runs for every caller,
    //     `HeadOnly` included: the head moved, and the local `main` ref is
    //     shared by every local branch whose fork point lies below the new
    //     segment (squash-merge parents included).
    report_parent_backfill(parent_name, &report);

    // 6c. Reconcile swap (Invariant 1): a local synthetic `main` commit
    //     whose manifest equals this canonical head's is the same snapshot
    //     under a non-canonical identity. Repoint anything still anchored
    //     on it (branch heads, HEAD) to the canonical hash. The synthetic
    //     rows themselves are kept — commits are never deleted.
    reconcile_synthetic_main(repo, &head_hash)?;

    // 7. Branch row + head pointer.
    ensure_branch_row(repo, parent_name)?;
    repo.set_branch_head(parent_name, &head_hash)?;
    record_parent_checked(repo, parent_name, Some(&head_hash));
    record_hydrated_head(repo, &head_hash);

    Ok(Some(head_hash))
}

/// Up to this many files come one request each, all at once: one wait on the
/// server, against the three it takes to ask where a batch's content is and
/// fetch it. More than this are fetched as a batch, so that a large change
/// upstream costs its size and not its number of files.
const RAW_FETCH_MAX_FILES: usize = 16;

/// Files per batch, so an interrupted fetch keeps the ones before.
const BATCH_FETCH_PAGE_FILES: usize = 4096;

/// The files of `entries`, read from a commit's raw endpoint and checked
/// against the hashes the server named.
async fn fetch_raw_files(
    client: &reqwest::Client,
    raw_url: String,
    entries: &[&ManifestEntry],
    api_key: Option<&str>,
) -> Result<Vec<Blob>> {
    use futures_util::stream::{StreamExt, TryStreamExt};

    futures_util::stream::iter(entries.iter().map(|entry| {
        let request = with_auth(client.get(format!("{raw_url}/{}", entry.path)), api_key);
        async move {
            let resp = request
                .send()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            if !resp.status().is_success() {
                // Same rationale as the info GET above: `server_error` (not
                // `error_for_status`) so a moved host is reported as such.
                return Err(crate::http::server_error(resp).await);
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            let blob = Blob::new(bytes.to_vec());
            // Sanity check: the hash we computed locally has to match the
            // hash the server told us about. Mismatch implies content
            // corruption in flight or a server bug — bail rather than
            // silently storing garbage under the wrong key.
            if blob.hash != entry.blob_hash {
                return Err(OakError::Server(format!(
                    "Blob hash mismatch for {}: server said {}, local computed {}",
                    entry.path, entry.blob_hash, blob.hash
                )));
            }
            Ok(blob)
        }
    }))
    .buffer_unordered(RAW_FETCH_MAX_FILES)
    .try_collect()
    .await
}

/// Backfill missing ancestor rows for a server-only parent branch.
///
/// Fetching a parent head without its ancestors leaves the LCA walk unable to
/// connect that head back to a local fork point. This helper stores faithful
/// content-addressed rows for any missing parent or merge-parent edge the
/// server can describe. It intentionally does not invent placeholder rows: if
/// the server omits fields required by the commit hash, the remaining gap stays
/// missing and the merge path reports `IncompleteAncestry` instead of
/// fabricating a base.
async fn backfill_parent_ancestor_chain(
    repo: &dyn Repository,
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    roots: Vec<Option<Hash>>,
    api_key: Option<&str>,
) -> Result<BackfillReport> {
    const MAX_CHAIN_BACKFILL: usize = 100_000;
    // The server's per-request caps: `hashes` per `commits/info`, and
    // commits per `first_parent` walk.
    const MAX_HASHES_PER_REQUEST: usize = 256;
    const MAX_SPINE_WALK: usize = 200;
    // Batches sent at once in one round.
    const MAX_BATCHES_IN_FLIGHT: usize = 4;

    // The walk goes in rounds, and each round is one wait on the server
    // however many commits it fetches. Every missing commit at the frontier
    // is asked for in batches, all at once, and the first one is instead
    // asked for as a first-parent walk, which brings back a stretch of the
    // main line in one answer. The walk starts short and doubles, so an
    // incremental pull that is only a few commits behind fetches little it
    // already has, and a fresh shallow clone reaches its whole history in a
    // handful of rounds instead of one request per commit.
    let mut seen = std::collections::HashSet::new();
    // The first root is the first parent: the main line to walk.
    let mut next_spine: Option<Hash> = roots.first().cloned().flatten();
    let mut frontier: Vec<Hash> = roots.into_iter().flatten().collect();
    let mut report = BackfillReport::default();
    let mut spine_walk = 8usize;
    // A server can refuse the walk (a view of the repo answers only for the
    // hashes asked); then every commit is asked for by hash.
    let mut walk_refused = false;

    loop {
        // Follow everything already stored locally without asking the server.
        let mut wanted: Vec<Hash> = Vec::new();
        let mut budget_hit = false;
        while let Some(ancestor_hash) = frontier.pop() {
            if seen.contains(ancestor_hash.as_str()) {
                continue;
            }
            // Bound all unique visited rows, including locally cached history.
            // Duplicate edges must not exhaust the budget at the boundary.
            if seen.len() >= MAX_CHAIN_BACKFILL {
                budget_hit = true;
                break;
            }
            seen.insert(ancestor_hash.to_string());
            // A cached commit may itself be the boundary of a shallow clone.
            // Its presence proves this row, not the closure of either parent edge.
            if let Some(commit) = repo.get_commit(&ancestor_hash)? {
                frontier.extend(
                    [commit.parent_hash, commit.merge_parent_hash]
                        .into_iter()
                        .flatten(),
                );
                continue;
            }
            wanted.push(ancestor_hash);
        }
        if budget_hit {
            report.incomplete = true;
            break;
        }
        if wanted.is_empty() {
            break;
        }

        // Ancestor rows never store trees, so don't ask the server to walk
        // them (servers that predate `metadata_only` ignore the field).
        let spine_at = next_spine
            .take()
            .and_then(|next| wanted.iter().position(|hash| *hash == next))
            .unwrap_or(0);
        let spine = wanted.remove(spine_at);
        let spine_request = fetch_ancestor_metadata(
            client,
            remote,
            owner,
            repo_name,
            vec![spine.clone()],
            (!walk_refused).then_some(spine_walk),
            api_key,
        );
        let batch_requests = futures_util::stream::iter(
            wanted
                .chunks(MAX_HASHES_PER_REQUEST)
                .map(|batch| {
                    fetch_ancestor_metadata(
                        client,
                        remote,
                        owner,
                        repo_name,
                        batch.to_vec(),
                        None,
                        api_key,
                    )
                })
                .collect::<Vec<_>>(),
        )
        .buffer_unordered(MAX_BATCHES_IN_FLIGHT)
        .collect::<Vec<_>>();
        let (mut spine_answer, batch_answers) = tokio::join!(spine_request, batch_requests);
        if spine_answer.is_err() && !walk_refused {
            walk_refused = true;
            spine_answer = fetch_ancestor_metadata(
                client,
                remote,
                owner,
                repo_name,
                vec![spine.clone()],
                None,
                api_key,
            )
            .await;
        }
        spine_walk = (spine_walk * 4).min(MAX_SPINE_WALK);
        // Where the main line continues: the first parent of the oldest
        // commit the walk returned (answers are newest first).
        if let Ok(walked) = &spine_answer {
            next_spine = walked
                .last()
                .and_then(|oldest| oldest.parent_hash.clone())
                .map(Hash);
        }

        let mut returned = std::collections::HashSet::new();
        for entry in std::iter::once(spine_answer)
            .chain(batch_answers)
            // A failed request leaves its commits missing, as an omitted
            // commit does, and the report says the ancestry is incomplete.
            .filter_map(|answer| answer.ok())
            .flatten()
        {
            let ancestor_hash = Hash(entry.hash.clone());
            if !returned.insert(entry.hash.clone()) {
                continue;
            }
            // A first-parent walk can run on into commits this repository
            // already has; they were stored with their edges, so skip them.
            if repo.get_commit(&ancestor_hash)?.is_some() {
                continue;
            }
            seen.insert(entry.hash.clone());
            match rehydrate_ancestor(&ancestor_hash, entry)? {
                Some(ancestor_commit) => {
                    let parents = [
                        ancestor_commit.parent_hash.clone(),
                        ancestor_commit.merge_parent_hash.clone(),
                    ];
                    repo.store_commit(&ancestor_commit)?;
                    report.linked += 1;
                    frontier.extend(parents.into_iter().flatten());
                }
                // Without every field of the hash preimage the row can't be
                // stored faithfully; leave this edge missing rather than
                // corrupt the chain with a placeholder.
                None => report.incomplete = true,
            }
        }
        // A commit asked for and not returned (unknown, hidden, or a failed
        // request) stays missing.
        if std::iter::once(&spine)
            .chain(wanted.iter())
            .any(|hash| !returned.contains(hash.as_str()))
        {
            report.incomplete = true;
        }
    }

    Ok(report)
}

/// One `commits/info` round for the ancestor backfill: metadata only for
/// `hashes`, or with `first_parent` a walk of up to that many commits back
/// from the one hash. A server that predates `first_parent` ignores it and
/// answers for the one hash.
async fn fetch_ancestor_metadata(
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    hashes: Vec<Hash>,
    first_parent: Option<usize>,
    api_key: Option<&str>,
) -> Result<Vec<CommitInfoEntry>> {
    #[derive(Serialize)]
    struct AncestorInfoReq<'a> {
        hashes: Vec<&'a str>,
        metadata_only: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        first_parent: Option<usize>,
    }
    let url = format!("{remote}/api/{owner}/{repo_name}/commits/info");
    let body = AncestorInfoReq {
        hashes: hashes.iter().map(|hash| hash.as_str()).collect(),
        metadata_only: true,
        first_parent,
    };
    let resp = with_auth(client.post(&url).json(&body), api_key)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let parsed: CommitInfoResp = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    Ok(parsed.commits)
}

/// A backfilled ancestor row from its `commits/info` entry: `None` when the
/// server left out a field of the hash preimage, an error when the fields
/// don't reproduce the hash.
fn rehydrate_ancestor(ancestor_hash: &Hash, entry: CommitInfoEntry) -> Result<Option<Commit>> {
    let (Some(manifest_hash), Some(files), Some(author), Some(timestamp)) = (
        entry.manifest_hash,
        entry.files,
        entry.author,
        entry
            .timestamp
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
    ) else {
        return Ok(None);
    };
    // The ancestor's own branch name is required: branch_name is part of
    // the commit hash preimage, and merge-parent edges reach tips of
    // *other* branches. Stamping the parent branch's name here would make
    // every merged feature-branch tip fail verification, so when the server
    // omits the field the gap is left instead of guessed at.
    let Some(branch_name) = entry.branch_name else {
        return Ok(None);
    };
    Commit::rehydrate_verified(
        ancestor_hash,
        branch_name,
        entry.parent_hash.map(Hash),
        entry.merge_parent_hash.map(Hash),
        Hash(manifest_hash),
        author,
        entry.message,
        files.into_iter().map(file_change_from_wire).collect(),
        timestamp,
    )
    .map(Some)
    .map_err(|e| {
        OakError::InvalidHash(format!(
            "remote ancestor commit metadata does not reproduce its hash: {e}"
        ))
    })
}

#[derive(Default)]
struct BackfillReport {
    linked: usize,
    incomplete: bool,
}

fn report_parent_backfill(parent_name: &str, report: &BackfillReport) {
    if report.linked > 0 {
        output::info(&format!(
            "  linked {} ancestor commit(s) of '{parent_name}'",
            report.linked
        ));
    }
    if report.incomplete {
        output::warning(&format!(
            "Parent ancestry for '{parent_name}' is still incomplete; run 'oak pull --force' if a merge reports incomplete ancestry."
        ));
    }
}

/// Whether every blob of `head`'s snapshot is local. The head last verified
/// ([`MetadataKey::MainHydratedHead`]) is answered without reading its
/// snapshot — so a pull whose parent didn't move stays O(1) — and any other
/// head is checked in full once, recording a pass.
fn parent_snapshot_is_hydrated(repo: &dyn Repository, head: &Hash) -> Result<bool> {
    if repo.get_metadata(MetadataKey::MainHydratedHead)?.as_deref() == Some(head.as_str()) {
        return Ok(true);
    }
    let Some(commit) = repo.get_commit(head)? else {
        return Ok(false);
    };
    let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? else {
        return Ok(false);
    };
    for entry in &manifest.entries {
        if !repo.has_blob(&entry.blob_hash)? {
            return Ok(false);
        }
    }
    record_hydrated_head(repo, head);
    Ok(true)
}

/// Record that every blob of `head`'s snapshot is local. Best effort: a
/// missing record only costs the next pull a full check.
fn record_hydrated_head(repo: &dyn Repository, head: &Hash) {
    let _ = repo.set_metadata(MetadataKey::MainHydratedHead, head.as_str());
}

/// The files of the snapshot `root` that differ from the last snapshot
/// verified hydrated, read from the server's `trees` and local trees. `None`
/// when there is no such snapshot or the diff can't be read locally — the
/// caller then checks every file.
fn changed_since_hydrated_head(
    repo: &dyn Repository,
    root: &Hash,
    trees: &[oak_core::Tree],
) -> Result<Option<Vec<ManifestEntry>>> {
    let Some(hydrated) = repo.get_metadata(MetadataKey::MainHydratedHead)? else {
        return Ok(None);
    };
    let Some(commit) = repo.get_commit(&Hash(hydrated))? else {
        return Ok(None);
    };
    let by_hash: std::collections::HashMap<&Hash, &oak_core::Tree> =
        trees.iter().map(|t| (&t.hash, t)).collect();
    let mut fetch = |hash: &Hash| match by_hash.get(hash) {
        Some(tree) => Ok((*tree).clone()),
        None => repo
            .get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string())),
    };
    Ok(
        oak_core::diff_tree_entries(Some(&commit.manifest_hash), Some(root), &mut fetch)
            .ok()
            .map(|(_, changed)| changed),
    )
}

/// The last head whose snapshot was verified hydrated, and its root tree.
fn hydrated_base(repo: &dyn Repository) -> Result<Option<(Hash, Hash)>> {
    let Some(hydrated) = repo.get_metadata(MetadataKey::MainHydratedHead)? else {
        return Ok(None);
    };
    Ok(repo
        .get_commit(&Hash(hydrated))?
        .map(|commit| (commit.hash, commit.manifest_hash)))
}

/// The root of the fetched head and the files of it to look for, or `None`
/// when its directories don't all come from the answer or from the local
/// tree `base`.
fn head_snapshot(
    repo: &dyn Repository,
    meta: &RemoteCommitMeta,
    base: Option<&Hash>,
) -> Result<Option<(Hash, Vec<ManifestEntry>)>> {
    let Some(root) = meta.manifest_hash.clone() else {
        return Ok(None);
    };
    let held = match base {
        Some(base) => same_directories(repo, &root, base, &meta.trees)?,
        None => Default::default(),
    };
    if !trees_complete(&root, &meta.trees, &held) {
        return Ok(None);
    }
    let entries = match changed_since_hydrated_head(repo, &root, &meta.trees)? {
        Some(changed) => Some(changed),
        None => entries_from_trees(&root, &meta.trees),
    };
    Ok(entries.map(|entries| (root, entries)))
}

/// The directories of the tree `root` (in `trees`) that are the same, at the
/// same path, in the local tree `base`. Reads only the ones that differ.
fn same_directories(
    repo: &dyn Repository,
    root: &Hash,
    base: &Hash,
    trees: &[oak_core::Tree],
) -> Result<std::collections::HashSet<Hash>> {
    let by_hash: std::collections::HashMap<&Hash, &oak_core::Tree> =
        trees.iter().map(|t| (&t.hash, t)).collect();
    let mut same = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    let mut pairs = vec![(root.clone(), base.clone())];
    while let Some((new, old)) = pairs.pop() {
        if new == old {
            same.insert(new);
            continue;
        }
        if !seen.insert((new.clone(), old.clone())) {
            continue;
        }
        let (Some(new), Some(old)) = (by_hash.get(&new), repo.get_tree(&old)?) else {
            continue;
        };
        for entry in &new.entries {
            if entry.kind != oak_core::TreeEntryKind::Tree {
                continue;
            }
            if let Some(old) = old
                .get(&entry.name)
                .filter(|old| old.kind == oak_core::TreeEntryKind::Tree)
            {
                pairs.push((entry.hash.clone(), old.hash.clone()));
            }
        }
    }
    Ok(same)
}

/// Whether `trees` holds the tree `root` and every tree beneath it, other
/// than the ones `held` elsewhere.
fn trees_complete(
    root: &Hash,
    trees: &[oak_core::Tree],
    held: &std::collections::HashSet<Hash>,
) -> bool {
    if *root == oak_core::Tree::empty_hash() {
        return true;
    }
    let by_hash: std::collections::HashMap<&Hash, &oak_core::Tree> =
        trees.iter().map(|t| (&t.hash, t)).collect();
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![root];
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) || held.contains(hash) {
            continue;
        }
        let Some(tree) = by_hash.get(hash) else {
            return false;
        };
        stack.extend(
            tree.entries
                .iter()
                .filter(|e| e.kind == oak_core::TreeEntryKind::Tree)
                .map(|e| &e.hash),
        );
    }
    true
}

fn local_ancestry_has_missing_edges(
    repo: &dyn Repository,
    roots: impl IntoIterator<Item = Option<Hash>>,
) -> Result<bool> {
    const MAX_LOCAL_ANCESTRY_WALK: usize = 100_000;
    let mut queue = std::collections::VecDeque::new();
    for root in roots.into_iter().flatten() {
        queue.push_back(root);
    }
    let mut seen = std::collections::HashSet::new();
    let mut walked = 0usize;
    while let Some(hash) = queue.pop_front() {
        if !seen.insert(hash.to_string()) {
            continue;
        }
        if walked >= MAX_LOCAL_ANCESTRY_WALK {
            return Ok(true);
        }
        walked += 1;
        let Some(commit) = repo.get_commit(&hash)? else {
            return Ok(true);
        };
        if let Some(parent) = commit.parent_hash {
            queue.push_back(parent);
        }
        if let Some(merge_parent) = commit.merge_parent_hash {
            queue.push_back(merge_parent);
        }
    }
    Ok(false)
}

/// Flatten a commit's tree objects (as shipped by `/commits/info`) into flat
/// manifest entries. Returns `None` when the root or any referenced subtree
/// is missing from `trees` — the caller then falls back to walking the remote
/// `tree` endpoint.
pub(crate) fn entries_from_trees(
    root: &Hash,
    trees: &[oak_core::Tree],
) -> Option<Vec<ManifestEntry>> {
    use std::collections::HashMap;
    if *root == oak_core::Tree::empty_hash() {
        return Some(Vec::new());
    }
    let by_hash: HashMap<&str, &oak_core::Tree> =
        trees.iter().map(|t| (t.hash.as_str(), t)).collect();
    let mut out = Vec::new();
    let mut stack: Vec<(String, &oak_core::Tree)> =
        vec![(String::new(), by_hash.get(root.as_str()).copied()?)];
    while let Some((prefix, tree)) = stack.pop() {
        for e in &tree.entries {
            let path = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            match e.kind {
                oak_core::TreeEntryKind::Tree => {
                    stack.push((path, by_hash.get(e.hash.as_str()).copied()?))
                }
                oak_core::TreeEntryKind::Blob => out.push(ManifestEntry {
                    path,
                    blob_hash: e.hash.clone(),
                    mode: e.mode,
                }),
            }
        }
    }
    Some(out)
}

/// Invariant 1's reconcile pass. Local `main` may only ever point at
/// server-minted commit hashes — but older binaries (and ingestion paths that
/// fell back to tree walks) sometimes synthesized a local `main` commit row
/// for the same snapshot under a different hash. Those duplicates are
/// detected by content: a local `main` commit whose manifest hash equals the
/// canonical head's. Every branch head (and HEAD) still pointing at such a
/// duplicate is repointed to the canonical hash — content-addressed equality
/// makes the swap safe and silent. The duplicate rows are kept: commits are
/// never deleted.
///
/// Returns the names of the branches whose heads were repointed.
pub(crate) fn reconcile_synthetic_main(
    repo: &dyn Repository,
    canonical: &Hash,
) -> Result<Vec<String>> {
    let Some(canon) = repo.get_commit(canonical)? else {
        return Ok(Vec::new());
    };
    let synthetic: std::collections::HashSet<String> = repo
        .get_commits_for_branch(oak_core::DEFAULT_BRANCH)?
        .into_iter()
        .filter(|c| c.hash != *canonical && c.manifest_hash == canon.manifest_hash)
        .map(|c| c.hash.0)
        .collect();
    if synthetic.is_empty() {
        return Ok(Vec::new());
    }
    let mut repointed = Vec::new();
    for br in repo.list_branches()? {
        if let Some(head) = repo.get_branch_head(&br.name)? {
            if synthetic.contains(head.as_str()) {
                repo.set_branch_head(&br.name, canonical)?;
                repointed.push(br.name);
            }
        }
    }
    if let Some(h) = repo.get_head()? {
        if synthetic.contains(h.as_str()) {
            repo.set_head(canonical)?;
        }
    }
    if !repointed.is_empty() {
        output::vlog(&format!(
            "reconciled {} branch head(s) from synthetic main commit(s) onto {}",
            repointed.len(),
            canonical.short()
        ));
    }
    Ok(repointed)
}

/// Record a verified read of the parent's remote head. Only `main` has a
/// persisted observation; it goes through [`crate::remote_head`] so the head
/// is stored with its timestamp.
fn record_parent_checked(repo: &dyn Repository, parent_name: &str, head: Option<&Hash>) {
    if parent_name != oak_core::DEFAULT_BRANCH {
        return;
    }
    crate::remote_head::record_verified(repo, head);
    let _ = repo.set_metadata(MetadataKey::MainLastFetchIntegrityError, "");
}

pub(crate) fn record_parent_integrity_failure_if_any(
    repo: &dyn Repository,
    parent_name: &str,
    err: &OakError,
) {
    if parent_name != oak_core::DEFAULT_BRANCH || !is_parent_fetch_integrity_failure(err) {
        return;
    }
    let _ = repo.set_metadata(
        MetadataKey::MainLastFetchIntegrityError,
        &format!("{err}; local main may be stale or unsafe until a verified fetch succeeds"),
    );
}

fn is_parent_fetch_integrity_failure(err: &OakError) -> bool {
    if matches!(err, OakError::InvalidHash(_)) {
        return true;
    }
    let message = err.to_string().to_ascii_lowercase();
    message.contains("hash mismatch")
        || message.contains("does not reproduce its hash")
        || message.contains("canonical tree objects")
}

pub(crate) fn parent_fetch_integrity_error(
    repo: &dyn Repository,
    parent_name: &str,
) -> Result<Option<String>> {
    if parent_name != oak_core::DEFAULT_BRANCH {
        return Ok(None);
    }
    Ok(repo
        .get_metadata(MetadataKey::MainLastFetchIntegrityError)?
        .filter(|message| !message.trim().is_empty()))
}

fn ensure_branch_row(repo: &dyn Repository, name: &str) -> Result<()> {
    if repo.get_branch(name)?.is_none() {
        let branch = oak_core::Branch::new(name.to_string(), None, None);
        repo.store_branch(&branch)?;
    }
    Ok(())
}

/// Rebuild display-only file-change metadata for a commit whose authoritative
/// row came from the server.
///
/// The server hash is already fixed; these file rows are not part of the
/// current v1 hash preimage. They keep `oak log`, branch review, and agents'
/// history inspection honest when a remote commit can be compared against
/// local manifests, such as a just-landed merge.
///
/// This is a conservative best-effort fallback. Fetch/backfill paths should
/// prefer server-provided file rows because ancestor manifests are often not
/// hydrated locally. If either side is missing, return an empty list rather
/// than pretending the whole tree changed.
pub(crate) fn files_for_remote_commit(
    repo: &dyn Repository,
    parent_hash: Option<&Hash>,
    manifest_hash: &Hash,
) -> Result<Vec<FileChange>> {
    let Some(new_manifest) = repo.get_manifest(manifest_hash)? else {
        return Ok(Vec::new());
    };
    let old_manifest = match parent_hash {
        Some(parent_hash) => {
            let Some(parent_commit) = repo.get_commit(parent_hash)? else {
                return Ok(Vec::new());
            };
            let Some(parent_manifest) = repo.get_manifest(&parent_commit.manifest_hash)? else {
                return Ok(Vec::new());
            };
            parent_manifest
        }
        None => Manifest::empty(),
    };
    // A commit's file list is in repository paths.
    repo.encode_changes(old_manifest.diff(&new_manifest))
}

#[derive(Serialize)]
struct CommitInfoReq<'a> {
    hashes: Vec<&'a str>,
    /// Existing `CommitInfoRequest` field: skip the tree walk. Omitted when
    /// false so the request body is byte-identical to earlier clients.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    metadata_only: bool,
    /// A commit whose whole tree is local: the server may leave out the
    /// directories that are the same in it. Older servers ignore this and
    /// send every directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<&'a str>,
}

#[derive(Deserialize)]
struct CommitInfoResp {
    #[serde(default)]
    commits: Vec<CommitInfoEntry>,
    /// Tree objects reachable from the returned commits' root trees.
    /// Present on current servers; older servers omit the field.
    #[serde(default)]
    trees: Vec<oak_core::protocol::TreeData>,
}

#[derive(Deserialize)]
struct CommitInfoEntry {
    hash: String,
    /// The branch the commit was created on. Part of the commit hash
    /// preimage, so a backfilled ancestor can only verify under this exact
    /// name — a merge-parent ancestor from a feature branch never verifies
    /// under the parent branch's name.
    #[serde(default)]
    branch_name: Option<String>,
    #[serde(default)]
    parent_hash: Option<String>,
    #[serde(default)]
    merge_parent_hash: Option<String>,
    #[serde(default)]
    manifest_hash: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    files: Option<Vec<oak_core::protocol::FileChangeData>>,
}

/// Subset of a commit's server-side metadata used to synthesize a
/// faithful local row for a `main` commit we fetched but didn't author.
/// Every field is optional so a metadata-fetch failure degrades at the call
/// site (no row is synthesized) rather than erroring.
#[derive(Default)]
struct RemoteCommitMeta {
    /// The branch the commit was created on — part of the commit hash
    /// preimage (see `Commit::rehydrate_verified`), so synthesized rows must
    /// carry this exact name for verification to succeed. `None` if the
    /// server didn't return it or the fetch failed.
    branch_name: Option<String>,
    parent_hash: Option<Hash>,
    merge_parent_hash: Option<Hash>,
    /// The commit's manifest hash. Needed to synthesize a faithful local row
    /// for an ancestor we backfill (the commit's content hash derives from
    /// it). `None` if the server didn't return it or the fetch failed.
    manifest_hash: Option<Hash>,
    author: Option<String>,
    message: Option<String>,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
    files: Option<Vec<FileChange>>,
    /// Tree objects for the commit, when the server shipped them with
    /// `/commits/info`. Storing these (instead of re-walking the `tree`
    /// endpoint) preserves file modes and — critically — makes the local
    /// manifest hash equal the server's verbatim, so commit identity stays
    /// canonical (Invariant 1).
    trees: Vec<oak_core::Tree>,
}

/// Fetch `hash`'s metadata (no trees) from `/commits/info` and return it as a
/// commit only when its fields reproduce `hash`
/// (`Commit::rehydrate_verified`). `None` when the server can't describe the
/// commit or its fields don't verify. `files` is empty when the server sent
/// no file rows.
pub(crate) async fn fetch_verified_commit(
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    hash: &Hash,
    api_key: Option<&str>,
) -> Option<Commit> {
    let meta = fetch_commit_metadata(client, remote, owner, repo_name, hash, api_key, true, None)
        .await
        .ok()?;
    let verified = Commit::rehydrate_verified(
        hash,
        meta.branch_name?,
        meta.parent_hash,
        meta.merge_parent_hash,
        meta.manifest_hash?,
        meta.author?,
        meta.message,
        meta.files.unwrap_or_default(),
        meta.timestamp?,
    );
    verified
        .map_err(|e| output::vlog(&format!("remote metadata for {}: {e}", hash.short())))
        .ok()
}

/// Store a commit `rehydrate_verified` just proved, and repair a row an older
/// binary already stored under the same hash with fields that can't
/// reproduce it (`store_commit` keeps the first row it sees). A refused
/// repair is logged and leaves the stored row as it was.
pub(crate) fn store_verified_commit(repo: &dyn Repository, commit: &Commit) -> Result<()> {
    repo.store_commit(commit)?;
    match repo.repair_commit_fields(commit) {
        Ok(_) | Err(OakError::Unsupported { .. }) => {}
        Err(e) => output::vlog(&format!(
            "left local commit {} unrepaired: {e}",
            commit.hash.short()
        )),
    }
    Ok(())
}

/// Best-effort fetch of a single commit's metadata from the server.
/// Returns `parent_hash` / `merge_parent_hash` (needed by the LCA finder)
/// plus `branch_name` / `author` / `message` / `timestamp` — all of which are
/// inputs to the commit content hash (see `Commit::with_timestamp`), so the caller
/// needs them to synthesize a local row that matches the commit it claims
/// to be. Returns `RemoteCommitMeta::default()` (all `None`) on any
/// failure; the caller then stores nothing for that commit, never a
/// placeholder row. Transport failures and non-success statuses are `Err`
/// (an HTTP failure, never an integrity failure); best-effort callers
/// degrade with `unwrap_or_default()`.
#[allow(clippy::too_many_arguments)]
async fn fetch_commit_metadata(
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    head: &Hash,
    api_key: Option<&str>,
    metadata_only: bool,
    base: Option<&Hash>,
) -> Result<RemoteCommitMeta> {
    let url = format!("{remote}/api/{owner}/{repo_name}/commits/info");
    let body = CommitInfoReq {
        hashes: vec![head.0.as_str()],
        metadata_only,
        base: base.map(Hash::as_str),
    };
    // A transport failure or a non-success status is an HTTP failure, not
    // "the server shipped a commit without trees": callers must be able to
    // tell an unreachable or refusing server from bad data (fb-648).
    let resp = with_auth(client.post(&url).json(&body), api_key)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        // A server that predates `/commits/info`.
        return Err(OakError::Server(
            "the remote does not serve commit metadata (/commits/info returned 404); update \
             the server before syncing this parent branch"
                .to_string(),
        ));
    }
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let parsed: CommitInfoResp = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    let trees: Vec<oak_core::Tree> = parsed
        .trees
        .iter()
        .filter_map(|td| oak_core::protocol::tree_data_to_core(td).ok())
        .collect();
    let entry = match parsed.commits.into_iter().find(|c| c.hash == head.0) {
        Some(e) => e,
        None => return Ok(RemoteCommitMeta::default()),
    };
    let files = entry
        .files
        .map(|files| files.into_iter().map(file_change_from_wire).collect());
    Ok(RemoteCommitMeta {
        branch_name: entry.branch_name,
        parent_hash: entry.parent_hash.map(Hash),
        merge_parent_hash: entry.merge_parent_hash.map(Hash),
        manifest_hash: entry.manifest_hash.map(Hash),
        author: entry.author,
        message: entry.message,
        timestamp: entry
            .timestamp
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
        files,
        trees,
    })
}

fn file_change_from_wire(file: oak_core::protocol::FileChangeData) -> FileChange {
    FileChange {
        path: file.path,
        change_type: match file.change_type.as_str() {
            "deleted" => oak_core::ChangeType::Deleted,
            "renamed" => oak_core::ChangeType::Renamed,
            "modified" => oak_core::ChangeType::Modified,
            _ => oak_core::ChangeType::Added,
        },
        old_blob_hash: file.old_blob_hash.map(Hash),
        new_blob_hash: file.new_blob_hash.map(Hash),
        old_path: file.old_path,
        old_mode: None,
        new_mode: None,
    }
}

fn with_auth(builder: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    if let Some(key) = api_key {
        builder.header("authorization", format!("Bearer {key}"))
    } else {
        builder
    }
}

#[cfg(test)]
mod canonical_main_tests {
    use super::*;
    use oak_core::{FileMode, Repository, SqliteRepository};
    use tempfile::TempDir;
    use wiremock::matchers::{method, path as urlpath};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn open_linked_repo(temp: &TempDir, remote: &str) -> SqliteRepository {
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
        repo
    }

    fn open_linked_worktree_repo(temp: &TempDir, remote: &str) -> SqliteRepository {
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
        repo
    }

    /// Real content-addressed tree fixture: root hash + wire-shaped trees.
    fn tree_fixture(
        repo: &SqliteRepository,
        entries: Vec<ManifestEntry>,
    ) -> (Hash, Vec<serde_json::Value>) {
        let root = repo.put_manifest(entries).unwrap();
        let mut fetch = |h: &Hash| -> Result<oak_core::Tree> {
            repo.get_tree(h)?
                .ok_or_else(|| OakError::ManifestNotFound(h.to_string()))
        };
        let trees = oak_core::collect_tree_objects(&root, &mut fetch).unwrap();
        let wire = trees
            .iter()
            .map(|t| serde_json::to_value(oak_core::protocol::tree_to_wire(t)).unwrap())
            .collect();
        (root, wire)
    }

    /// The hydration check reads a head's snapshot once: a verified head is
    /// trusted afterwards (blobs are never deleted), any other head is still
    /// checked in full, and a missing blob fails that check.
    #[test]
    fn parent_hydration_is_verified_once_per_head() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_repo(&temp, "http://127.0.0.1:9");
        let a = repo.put_blob(b"a\n".to_vec()).unwrap();
        let entry = |path: &str, hash: &Hash| ManifestEntry {
            path: path.to_string(),
            blob_hash: hash.clone(),
            mode: FileMode::Regular,
        };
        let root = repo.put_manifest(vec![entry("a.txt", &a)]).unwrap();
        let head = main_commit_with_manifest(root, None, "one");
        repo.store_commit(&head).unwrap();

        assert!(parent_snapshot_is_hydrated(&repo, &head.hash).unwrap());
        assert_eq!(
            repo.get_metadata(MetadataKey::MainHydratedHead).unwrap(),
            Some(head.hash.to_string())
        );

        let absent = oak_core::hash_bytes(b"absent\n");
        let other_root = repo
            .put_manifest(vec![entry("a.txt", &a), entry("b.txt", &absent)])
            .unwrap();
        let other = main_commit_with_manifest(other_root, Some(head.hash.clone()), "two");
        repo.store_commit(&other).unwrap();
        assert!(!parent_snapshot_is_hydrated(&repo, &other.hash).unwrap());
        assert_eq!(
            repo.get_metadata(MetadataKey::MainHydratedHead).unwrap(),
            Some(head.hash.to_string()),
            "a failed check records nothing"
        );
        assert!(parent_snapshot_is_hydrated(&repo, &head.hash).unwrap());
    }

    /// A moved head checks only the files that changed since the last
    /// verified head, reading the new trees from the server's response.
    #[test]
    fn moved_parent_head_checks_only_files_changed_since_hydrated_head() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_repo(&temp, "http://127.0.0.1:9");
        let entry = |path: &str, content: &str| ManifestEntry {
            path: path.to_string(),
            blob_hash: oak_core::hash_bytes(content.as_bytes()),
            mode: FileMode::Regular,
        };
        let mut entries = Vec::new();
        for d in 0..4 {
            for f in 0..4 {
                entries.push(entry(&format!("d{d}/f{f}.txt"), &format!("{d}{f}")));
            }
        }
        let old_root = repo.put_manifest(entries.clone()).unwrap();
        let old = main_commit_with_manifest(old_root, None, "old");
        repo.store_commit(&old).unwrap();

        entries[5] = entry("d1/f1.txt", "changed");
        entries.push(entry("d4/new.txt", "new"));
        let built = oak_core::build_tree(&entries).unwrap();
        assert!(trees_complete(
            &built.root_hash,
            &built.trees,
            &Default::default()
        ));
        assert!(!trees_complete(
            &built.root_hash,
            &built.trees[1..],
            &Default::default()
        ));

        assert!(
            changed_since_hydrated_head(&repo, &built.root_hash, &built.trees)
                .unwrap()
                .is_none(),
            "no verified head yet: every file is checked"
        );
        record_hydrated_head(&repo, &old.hash);
        let changed = changed_since_hydrated_head(&repo, &built.root_hash, &built.trees)
            .unwrap()
            .unwrap();
        let mut paths: Vec<&str> = changed.iter().map(|e| e.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["d1/f1.txt", "d4/new.txt"]);
    }

    fn main_commit_with_manifest(
        manifest_hash: Hash,
        parent_hash: Option<Hash>,
        message: &str,
    ) -> Commit {
        Commit::with_timestamp(
            "main".to_string(),
            parent_hash,
            None,
            manifest_hash,
            "<remote>".to_string(),
            Some(message.to_string()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
        )
        .unwrap()
    }

    fn commit_info_json(commit: &Commit) -> serde_json::Value {
        serde_json::json!({
            "hash": commit.hash.to_string(),
            "branch_name": commit.branch_name.clone(),
            "parent_hash": commit.parent_hash.as_ref().map(|h| h.to_string()),
            "merge_parent_hash": commit.merge_parent_hash.as_ref().map(|h| h.to_string()),
            "manifest_hash": commit.manifest_hash.to_string(),
            "author": commit.author.clone(),
            "message": commit.message.clone(),
            "timestamp": commit.timestamp.to_rfc3339(),
            "files": []
        })
    }

    async fn mount_main_head(
        server: &MockServer,
        head_commit: &Commit,
        wire_trees: Vec<serde_json::Value>,
    ) {
        mount_main_head_with_commits(server, head_commit, vec![head_commit], wire_trees).await;
    }

    async fn mount_main_head_with_commits(
        server: &MockServer,
        head_commit: &Commit,
        commits: Vec<&Commit>,
        wire_trees: Vec<serde_json::Value>,
    ) {
        let commit_entries: Vec<serde_json::Value> =
            commits.into_iter().map(commit_info_json).collect();
        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head_commit.hash.to_string()
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": commit_entries,
                "trees": wire_trees
            })))
            .mount(server)
            .await;
    }

    fn seed_empty_topic_at_old_main(repo: &SqliteRepository, worktree: &std::path::Path) -> Hash {
        let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
        let old_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: old_blob.clone(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        let old_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                old_manifest,
                "tester".to_string(),
                Some("old main".to_string()),
                chrono::Utc::now(),
                vec![FileChange {
                    path: "tracked.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(old_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &old_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_branch_head("topic", &old_head).unwrap();
        repo.set_head(&old_head).unwrap();
        std::fs::write(worktree.join("tracked.txt"), "old\n").unwrap();
        old_head
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_reseeds_clean_empty_branch_to_latest_parent_without_conflict() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let old_head = seed_empty_topic_at_old_main(&repo, temp.path());

        let new_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
        let (new_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: new_blob,
                mode: FileMode::Regular,
            }],
        );
        let parent_commit =
            main_commit_with_manifest(new_manifest, Some(old_head.clone()), "new main");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
            .expect("empty branch should reseed to latest parent");
        let captured = output::end_capture();

        assert!(
            captured.contains("Updated empty branch 'topic' to parent 'main'"),
            "expected reseed message, got {captured:?}"
        );
        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(parent_commit.hash.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(parent_commit.hash.clone()));
        assert_eq!(repo.count_commits_for_branch("topic").unwrap(), 0);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "new\n"
        );
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_STATE").exists());
        assert_ne!(repo.get_branch_head("topic").unwrap(), Some(old_head));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_empty_branch_with_untracked_file_fails_without_deleting_it() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let old_head = seed_empty_topic_at_old_main(&repo, temp.path());
        std::fs::write(temp.path().join("untracked.txt"), "keep me\n").unwrap();

        let new_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
        let (new_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: new_blob,
                mode: FileMode::Regular,
            }],
        );
        let parent_commit =
            main_commit_with_manifest(new_manifest, Some(old_head.clone()), "new main");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        let err = match sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
        {
            Ok(_) => panic!("untracked file must block empty branch reseed"),
            Err(err) => err,
        };
        let _ = output::end_capture();

        assert!(
            matches!(err, OakError::DirtyWorkingTree(ref msg) if msg.contains("has no commits")),
            "expected dirty empty-branch error, got {err:?}"
        );
        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(old_head.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(old_head));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("untracked.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_empty_branch_reseed_preserves_ignored_untracked_files() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let old_head = seed_empty_topic_at_old_main(&repo, temp.path());
        std::fs::write(temp.path().join(".DS_Store"), "ignore me\n").unwrap();

        let (parent_manifest, wire_trees) = tree_fixture(&repo, Vec::new());
        let parent_commit =
            main_commit_with_manifest(parent_manifest, Some(old_head.clone()), "empty parent");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
            .expect("ignored untracked files must not block or be deleted by reseed");
        let _ = output::end_capture();

        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(parent_commit.hash.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(parent_commit.hash));
        assert!(
            !temp.path().join("tracked.txt").exists(),
            "tracked file removed by parent should be deleted"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join(".DS_Store")).unwrap(),
            "ignore me\n",
            "ignored untracked file should be structurally preserved"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_reseeds_headless_empty_branch_to_latest_parent() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();

        let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
        let (parent_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: parent_blob,
                mode: FileMode::Regular,
            }],
        );
        let parent_commit = main_commit_with_manifest(parent_manifest, None, "parent");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
            .expect("headless empty branch should seed from parent");
        let _ = output::end_capture();

        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(parent_commit.hash.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(parent_commit.hash));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "parent\n"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_zero_count_branch_does_not_reseed_foreign_branch_work() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());

        let foreign_blob = repo.put_blob(b"foreign\n".to_vec()).unwrap();
        let foreign_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: foreign_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let foreign_head = repo
            .put_commit(
                "other".to_string(),
                None,
                None,
                foreign_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_branch_head("topic", &foreign_head).unwrap();
        repo.set_head(&foreign_head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "foreign\n").unwrap();

        let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
        let (parent_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: parent_blob,
                mode: FileMode::Regular,
            }],
        );
        let parent_commit = main_commit_with_manifest(parent_manifest, None, "parent");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        let err = match sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
        {
            Ok(_) => panic!("foreign branch work must not be silently reseeded away"),
            Err(err) => err,
        };
        let _ = output::end_capture();

        assert!(
            matches!(err, OakError::IncompleteAncestry { .. }),
            "expected fail-closed ancestry error, got {err:?}"
        );
        assert_eq!(repo.get_branch_head("topic").unwrap(), Some(foreign_head));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "foreign\n"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_zero_count_branch_with_missing_head_fails_without_reseed() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());

        let missing_head = Hash("56".repeat(32));
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_foreign_keys(false).unwrap();
        repo.set_branch_head("topic", &missing_head).unwrap();
        repo.set_foreign_keys(true).unwrap();
        repo.set_head(&missing_head).unwrap();

        let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
        let (parent_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: parent_blob,
                mode: FileMode::Regular,
            }],
        );
        let parent_commit = main_commit_with_manifest(parent_manifest, None, "parent");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        let err = match sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
        {
            Ok(_) => panic!("missing branch head row must fail closed"),
            Err(err) => err,
        };
        let _ = output::end_capture();

        assert!(
            matches!(
                err,
                OakError::IncompleteAncestry {
                    ref left,
                    ref right,
                    ref missing
                } if left == "topic" && right == "main" && missing.contains(missing_head.short())
            ),
            "expected typed missing-head ancestry error, got {err:?}"
        );
        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(missing_head.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(missing_head));
        assert!(!temp.path().join("tracked.txt").exists());
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_real_branch_work_fails_closed_on_incomplete_parent_ancestry() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let old_head = seed_empty_topic_at_old_main(&repo, temp.path());

        let work_blob = repo.put_blob(b"work\n".to_vec()).unwrap();
        let work_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: work_blob.clone(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        let topic_head = repo
            .put_commit(
                "topic".to_string(),
                Some(old_head),
                None,
                work_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "tracked.txt".to_string(),
                    change_type: oak_core::ChangeType::Modified,
                    old_blob_hash: None,
                    new_blob_hash: Some(work_blob.clone()),
                    old_path: None,
                    old_mode: Some(FileMode::Regular),
                    new_mode: Some(FileMode::Regular),
                }],
            )
            .unwrap();
        repo.set_branch_head("topic", &topic_head).unwrap();
        repo.set_head(&topic_head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

        let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
        let (parent_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: parent_blob,
                mode: FileMode::Regular,
            }],
        );
        let missing_parent = Hash("34".repeat(32));
        let parent_commit =
            main_commit_with_manifest(parent_manifest, Some(missing_parent), "parent moved");
        mount_main_head(&server, &parent_commit, wire_trees).await;

        output::begin_capture();
        let err = match sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri()))
            .await
        {
            Ok(_) => panic!("real branch work must fail closed when parent ancestry is incomplete"),
            Err(err) => err,
        };
        let _ = output::end_capture();

        assert!(
            matches!(err, OakError::IncompleteAncestry { .. }),
            "expected incomplete ancestry error, got {err:?}"
        );
        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(topic_head.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(topic_head));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "work\n"
        );
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_real_branch_work_fails_closed_when_parent_manifest_is_missing() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://unused.example");

        let missing_parent_manifest = Hash("78".repeat(32));
        let parent_commit = Commit::with_timestamp(
            "parent".to_string(),
            None,
            None,
            missing_parent_manifest.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let parent_head = parent_commit.hash.clone();
        repo.store_commit(&parent_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("parent".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("parent", &parent_head).unwrap();

        let work_blob = repo.put_blob(b"work\n".to_vec()).unwrap();
        let work_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: work_blob.clone(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        let topic_head = repo
            .put_commit(
                "topic".to_string(),
                None,
                None,
                work_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "tracked.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(work_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("parent".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_branch_head("topic", &topic_head).unwrap();
        repo.set_head(&topic_head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

        output::begin_capture();
        let err = match sync_from(
            temp.path(),
            Some("topic"),
            SyncParent::LocalBranch("parent"),
        )
        .await
        {
            Ok(_) => panic!("missing parent manifest must fail closed"),
            Err(err) => err,
        };
        let _ = output::end_capture();

        assert!(
            matches!(
                err,
                OakError::IncompleteManifestData {
                    ref left,
                    ref right,
                    ref missing
                } if left == "topic" && right == "parent" && missing.contains(missing_parent_manifest.short())
            ),
            "expected typed missing-manifest error, got {err:?}"
        );
        assert_eq!(repo.get_branch_head("topic").unwrap(), Some(topic_head));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "work\n"
        );
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[test]
    fn sync_continue_fails_closed_when_recorded_merge_manifest_is_missing() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://unused.example");

        let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
        let manifest_hash = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let topic_head = repo
            .put_commit(
                "topic".to_string(),
                None,
                None,
                manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("parent".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_branch_head("topic", &topic_head).unwrap();
        repo.set_head(&topic_head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

        let missing_merged_manifest = Hash("91".repeat(32));
        std::fs::write(
            temp.path().join(".oak/SYNC_HEAD"),
            format!("parent\ntopic\n{}\n", topic_head),
        )
        .unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
        std::fs::write(
            temp.path().join(".oak/SYNC_STATE"),
            serde_json::to_string(&SyncState {
                merged_manifest_hash: missing_merged_manifest.to_string(),
                conflict_paths: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();

        output::begin_capture();
        let err = sync_continue(temp.path()).expect_err("missing recorded manifest must abort");
        let _ = output::end_capture();

        assert!(
            matches!(
                err,
                OakError::IncompleteManifestData {
                    ref left,
                    ref right,
                    ref missing
                } if left == "topic" && right == "parent" && missing.contains(missing_merged_manifest.short())
            ),
            "expected typed missing-manifest error, got {err:?}"
        );
        assert_eq!(repo.get_branch_head("topic").unwrap(), Some(topic_head));
        assert!(temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[test]
    fn sync_continue_fails_closed_when_sync_state_is_corrupt() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://unused.example");

        let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
        let manifest_hash = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let topic_head = repo
            .put_commit(
                "topic".to_string(),
                None,
                None,
                manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("parent".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_branch_head("topic", &topic_head).unwrap();
        repo.set_head(&topic_head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();
        std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();

        std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "parent\ntopic\n").unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_STATE"), "{not json").unwrap();

        output::begin_capture();
        let err = sync_continue(temp.path()).expect_err("corrupt sync state must fail closed");
        let _ = output::end_capture();

        assert!(
            matches!(err, OakError::MergeFailed(ref msg) if msg.contains("invalid sync state")),
            "expected invalid sync state error, got {err:?}"
        );
        assert_eq!(repo.get_branch_head("topic").unwrap(), Some(topic_head));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
            "keep me\n"
        );
        assert!(temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[test]
    fn sync_abort_preserves_untracked_files_and_removes_recorded_merge_additions() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://unused.example");

        let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let topic_head = repo
            .put_commit(
                "topic".to_string(),
                None,
                None,
                head_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("parent".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_branch_head("topic", &topic_head).unwrap();
        repo.set_head(&topic_head).unwrap();

        let merged_blob = repo.put_blob(b"merged\n".to_vec()).unwrap();
        let parent_added_blob = repo.put_blob(b"from parent\n".to_vec()).unwrap();
        let merged_manifest = repo
            .put_manifest(vec![
                ManifestEntry {
                    path: "tracked.txt".to_string(),
                    blob_hash: merged_blob,
                    mode: FileMode::Regular,
                },
                ManifestEntry {
                    path: "parent-added.txt".to_string(),
                    blob_hash: parent_added_blob,
                    mode: FileMode::Regular,
                },
            ])
            .unwrap();

        std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
        std::fs::write(temp.path().join("parent-added.txt"), "from parent\n").unwrap();
        std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "parent\ntopic\n").unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
        std::fs::write(
            temp.path().join(".oak/SYNC_STATE"),
            serde_json::to_string(&SyncState {
                merged_manifest_hash: merged_manifest.to_string(),
                conflict_paths: vec!["tracked.txt".to_string()],
            })
            .unwrap(),
        )
        .unwrap();

        output::begin_capture();
        sync_abort(temp.path()).expect("sync abort should restore without deleting scratch files");
        let _ = output::end_capture();

        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "head\n"
        );
        assert!(
            !temp.path().join("parent-added.txt").exists(),
            "tracked sync addition should be removed"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_STATE").exists());
    }

    #[test]
    fn sync_abort_without_head_reports_worktree_left_unchanged() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://unused.example");
        repo.store_branch(&oak_core::Branch::new(
            "topic".to_string(),
            None,
            Some("parent".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("topic").unwrap();
        std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "parent\ntopic\n").unwrap();
        std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();

        output::begin_capture();
        sync_abort(temp.path()).expect("headless sync abort should still clear state");
        let captured = output::end_capture();

        assert!(
            captured.contains("working directory left unchanged"),
            "expected honest unchanged-worktree message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
        assert!(!temp.path().join(".oak/SYNC_MSG").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_repairs_history_beyond_a_cached_shallow_boundary() {
        check_fetch_repairs_cached_boundary(false, false, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_repairs_merge_parent_history_beyond_a_cached_shallow_boundary() {
        check_fetch_repairs_cached_boundary(true, false, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_repairs_cached_boundary_when_main_head_is_already_hydrated() {
        check_fetch_repairs_cached_boundary(false, true, true).await;
        check_fetch_repairs_cached_boundary(true, true, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_keeps_missing_remote_ancestry_beyond_cached_boundary_incomplete() {
        check_fetch_repairs_cached_boundary(false, true, false).await;
    }

    async fn check_fetch_repairs_cached_boundary(
        merge_parent: bool,
        head_cached: bool,
        remote_has_ancestor: bool,
    ) {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let (manifest, trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".into(),
                blob_hash: repo.put_blob(b"new main\n".to_vec()).unwrap(),
                mode: FileMode::Regular,
            }],
        );
        let boundary_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".into(),
                blob_hash: repo.put_blob(b"shallow boundary\n".to_vec()).unwrap(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        let ancestor = main_commit_with_manifest(Manifest::empty().hash, None, "ancestor");
        let boundary = Commit::with_timestamp(
            "main".into(),
            (!merge_parent).then(|| ancestor.hash.clone()),
            merge_parent.then(|| ancestor.hash.clone()),
            boundary_manifest,
            "<remote>".into(),
            Some("shallow boundary".into()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
        )
        .unwrap();
        let head = main_commit_with_manifest(manifest, Some(boundary.hash.clone()), "new main");
        repo.store_commit(&boundary).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
        if head_cached {
            repo.store_commit(&head).unwrap();
        }
        repo.set_branch_head(
            "main",
            if head_cached {
                &head.hash
            } else {
                &boundary.hash
            },
        )
        .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".into(),
            None,
            Some("main".into()),
        ))
        .unwrap();
        repo.set_branch_head("topic", &boundary.hash).unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_head(&boundary.hash).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "shallow boundary\n").unwrap();
        std::fs::write(temp.path().join("scratch.txt"), "keep local work\n").unwrap();
        let remote_commits = if remote_has_ancestor {
            vec![&head, &ancestor]
        } else {
            vec![&head]
        };
        mount_main_head_with_commits(&server, &head, remote_commits, trees).await;

        output::begin_capture();
        super::super::fetch::run(temp.path(), Some(&server.uri()))
            .await
            .unwrap();
        let captured = output::end_capture();

        assert_eq!(
            repo.get_commit(&ancestor.hash).unwrap().is_some(),
            remote_has_ancestor,
            "fetch must repair a cached boundary only with verified remote evidence"
        );
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(head.hash));
        assert_eq!(repo.get_head().unwrap(), Some(boundary.hash.clone()));
        assert_eq!(repo.get_branch_head("topic").unwrap(), Some(boundary.hash));
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some("topic")
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
            "keep local work\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "shallow boundary\n"
        );
        if !remote_has_ancestor {
            assert!(
                captured.contains("still incomplete"),
                "a remote omission must remain explicit: {captured}"
            );
            return;
        }

        let metadata_requests = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path().ends_with("/commits/info"))
            .count();
        super::super::fetch::run(temp.path(), Some(&server.uri()))
            .await
            .unwrap();
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|request| request.url.path().ends_with("/commits/info"))
                .count(),
            metadata_requests,
            "a fully repaired cached graph must need no additional commit metadata request"
        );
    }

    /// A change to a few files is one request per file; a change to many is
    /// a batch, whatever its number of files.
    #[tokio::test(flavor = "current_thread")]
    async fn fetching_main_asks_for_many_changed_files_in_one_batch() {
        for (files, raw, batches) in [
            (RAW_FETCH_MAX_FILES, RAW_FETCH_MAX_FILES, 0),
            (RAW_FETCH_MAX_FILES + 1, 0, 1),
            (500, 0, 1),
        ] {
            let temp = TempDir::new().unwrap();
            let server = MockServer::start().await;
            let repo = open_linked_repo(&temp, &server.uri());
            // The server's copy of the snapshot: its blobs aren't local.
            let upstream = SqliteRepository::open(&temp.path().join("upstream.db")).unwrap();
            let contents: Vec<Vec<u8>> =
                (0..files).map(|i| format!("{i}\n").into_bytes()).collect();
            let manifest = Manifest::new(
                contents
                    .iter()
                    .enumerate()
                    .map(|(i, content)| ManifestEntry {
                        path: format!("f{i}.txt"),
                        blob_hash: upstream.put_blob(content.clone()).unwrap(),
                        mode: FileMode::Regular,
                    })
                    .collect(),
            );
            let root = upstream.put_manifest(manifest.entries.clone()).unwrap();
            let trees = vec![serde_json::to_value(oak_core::protocol::tree_to_wire(
                &upstream.get_tree(&root).unwrap().unwrap(),
            ))
            .unwrap()];
            let head = main_commit_with_manifest(root.clone(), None, "new main");
            mount_main_head_with_commits(&server, &head, vec![&head], trees).await;
            for (i, content) in contents.iter().enumerate() {
                Mock::given(method("GET"))
                    .and(urlpath(format!("/api/oak/oak/raw/{}/f{i}.txt", head.hash)))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
                    .mount(&server)
                    .await;
            }
            let blobs: Vec<serde_json::Value> = contents
                .iter()
                .map(|content| {
                    serde_json::json!({
                        "hash": oak_core::hash_bytes(content).to_string(),
                        "content": content,
                        "size": content.len(),
                        "chunks": [],
                    })
                })
                .collect();
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/blobs/info"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"blobs": blobs})),
                )
                .mount(&server)
                .await;

            let fetched = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
                .await
                .unwrap();

            assert_eq!(fetched, Some(head.hash.clone()));
            for content in &contents {
                assert!(repo.has_blob(&oak_core::hash_bytes(content)).unwrap());
            }
            let requests = server.received_requests().await.unwrap();
            let count = |part: &str| {
                requests
                    .iter()
                    .filter(|request| request.url.path().contains(part))
                    .count()
            };
            assert_eq!((count("/raw/"), count("/blobs/info")), (raw, batches));
        }
    }

    /// Fetching main names the last head verified local, and takes an answer
    /// that leaves out what is the same in it. An answer that leaves out
    /// anything else is asked for again, whole.
    #[tokio::test(flavor = "current_thread")]
    async fn fetching_main_takes_only_the_directories_that_changed() {
        for leaves_out_too_much in [false, true] {
            let temp = TempDir::new().unwrap();
            let server = MockServer::start().await;
            let repo = open_linked_repo(&temp, &server.uri());
            let entries = |changed: &[u8]| -> Vec<ManifestEntry> {
                (0..40)
                    .map(|i| ManifestEntry {
                        path: format!("d{}/s{}/f{i}", i % 5, i % 2),
                        blob_hash: repo
                            .put_blob(if i == 7 { changed.to_vec() } else { vec![i] })
                            .unwrap(),
                        mode: FileMode::Regular,
                    })
                    .collect()
            };
            let old_root = repo.put_manifest(entries(b"old")).unwrap();
            let old = main_commit_with_manifest(old_root, None, "old main");
            repo.store_commit(&old).unwrap();
            repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
                .unwrap();
            repo.set_branch_head("main", &old.hash).unwrap();
            assert!(parent_snapshot_is_hydrated(&repo, &old.hash).unwrap());

            let upstream = SqliteRepository::open(&temp.path().join("upstream.db")).unwrap();
            let root = upstream.put_manifest(entries(b"new")).unwrap();
            let head = main_commit_with_manifest(root.clone(), Some(old.hash.clone()), "new main");
            let all = oak_core::build_tree(&entries(b"new")).unwrap().trees;
            let changed: Vec<_> = all
                .iter()
                .filter(|tree| repo.get_tree(&tree.hash).unwrap().is_none())
                .cloned()
                .collect();
            assert_eq!(changed.len(), 3, "the root, d2 and d2/s1");
            let wire = |trees: &[oak_core::Tree]| -> Vec<serde_json::Value> {
                trees
                    .iter()
                    .map(|tree| {
                        serde_json::to_value(oak_core::protocol::tree_to_wire(tree)).unwrap()
                    })
                    .collect()
            };
            let partial = if leaves_out_too_much {
                let without: Vec<_> = changed.iter().filter(|t| t.hash == root).cloned().collect();
                wire(&without)
            } else {
                wire(&changed)
            };
            let whole = wire(&all);
            Mock::given(method("GET"))
                .and(urlpath("/api/oak/oak"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"head": head.hash.to_string()})),
                )
                .mount(&server)
                .await;
            let (info, base) = (commit_info_json(&head), old.hash.to_string());
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/commits/info"))
                .respond_with(move |request: &wiremock::Request| {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    let trees = if body["base"] == base.as_str() {
                        &partial
                    } else {
                        &whole
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "commits": [info.clone()], "trees": trees
                    }))
                })
                .mount(&server)
                .await;

            let fetched = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
                .await
                .unwrap();

            assert_eq!(fetched, Some(head.hash.clone()));
            let manifest = repo.get_manifest(&root).unwrap().unwrap();
            assert_eq!(manifest.entries.len(), 40);
            let infos = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path().ends_with("/commits/info"))
                .count();
            assert_eq!(infos, if leaves_out_too_much { 2 } else { 1 });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_backfills_ancestors_when_head_snapshot_already_hydrated() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
        let old_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: old_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let old_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                old_manifest,
                "tester".to_string(),
                Some("old main".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();

        let ancestor_blob = repo.put_blob(b"ancestor\n".to_vec()).unwrap();
        let ancestor_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: ancestor_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let ancestor_commit =
            main_commit_with_manifest(ancestor_manifest, Some(old_head), "ancestor main");

        let head_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
        let (head_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: FileMode::Regular,
            }],
        );
        let head_commit = main_commit_with_manifest(
            head_manifest,
            Some(ancestor_commit.hash.clone()),
            "new main",
        );
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head_commit.hash).unwrap();
        assert!(
            repo.get_commit(&ancestor_commit.hash).unwrap().is_none(),
            "test setup should leave the parent chain incomplete"
        );

        mount_main_head_with_commits(
            &server,
            &head_commit,
            vec![&head_commit, &ancestor_commit],
            wire_trees,
        )
        .await;

        // A head-only caller gets the verified hydrated head as-is: no
        // metadata request, and the gap is left for the next merge-base
        // caller to repair.
        output::begin_capture();
        let head_only = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::HeadOnly,
        )
        .await
        .expect("head-only refresh of a hydrated head");
        let _ = output::end_capture();
        assert_eq!(head_only, Some(head_commit.hash.clone()));
        assert_eq!(commit_info_request_count(&server).await, 0);
        assert!(repo.get_commit(&ancestor_commit.hash).unwrap().is_none());

        output::begin_capture();
        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect("hydrated fast path should still repair missing ancestry");
        let captured = output::end_capture();

        assert_eq!(fetched, Some(head_commit.hash));
        assert!(
            repo.get_commit(&ancestor_commit.hash).unwrap().is_some(),
            "fetch should backfill the missing ancestor row"
        );
        assert!(
            captured.contains("linked 1 ancestor commit(s) of 'main'"),
            "expected backfill message, got {captured:?}"
        );
    }

    async fn commit_info_request_count(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path().ends_with("/commits/info"))
            .count()
    }

    /// `count` remote-only first-parent `main` commits on top of `base`, all
    /// sharing `manifest` (oldest first).
    fn main_chain(base: Option<Hash>, manifest: &Hash, count: usize, tag: &str) -> Vec<Commit> {
        let mut parent = base;
        (0..count)
            .map(|i| {
                let commit = main_commit_with_manifest(
                    manifest.clone(),
                    parent.clone(),
                    &format!("{tag} {i}"),
                );
                parent = Some(commit.hash.clone());
                commit
            })
            .collect()
    }

    /// A `commits/info` server that answers what it is asked: the requested
    /// hashes, or a first-parent walk of at most 200 commits.
    struct HonestCommitInfo {
        commits: std::collections::HashMap<String, Commit>,
        /// Refuse first-parent walks, as a view of the repo does.
        refuse_walk: bool,
    }

    impl wiremock::Respond for HonestCommitInfo {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let hashes: Vec<String> = body["hashes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|hash| hash.as_str().unwrap().to_string())
                .collect();
            assert!(hashes.len() <= 256, "over the server's per-request cap");
            let mut out = Vec::new();
            if let Some(limit) = body["first_parent"].as_u64() {
                if self.refuse_walk {
                    return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                        "error": "first_parent isn't available in a view"
                    }));
                }
                assert_eq!(hashes.len(), 1);
                let mut cursor = Some(hashes[0].clone());
                while let Some(hash) = cursor {
                    if out.len() >= (limit as usize).min(200) {
                        break;
                    }
                    let Some(commit) = self.commits.get(&hash) else {
                        break;
                    };
                    out.push(commit_info_json(commit));
                    cursor = commit.parent_hash.as_ref().map(|h| h.to_string());
                }
            } else {
                for hash in &hashes {
                    if let Some(commit) = self.commits.get(hash) {
                        out.push(commit_info_json(commit));
                    }
                }
            }
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "commits": out }))
        }
    }

    /// A deep squash-merged history backfills in a few rounds, not one
    /// request per commit, and links every commit.
    #[tokio::test(flavor = "current_thread")]
    async fn backfill_fetches_deep_history_in_a_few_rounds() {
        let requests = backfill_deep_history(500, false).await;
        assert!(requests <= 16, "{requests} requests");
    }

    /// A server that refuses the first-parent walk still gets the whole
    /// history, asked for by hash.
    #[tokio::test(flavor = "current_thread")]
    async fn backfill_without_first_parent_walks_still_links_everything() {
        backfill_deep_history(20, true).await;
    }

    /// Backfills `main_commits` squash merges of two-commit branches and
    /// returns how many `commits/info` requests it took.
    async fn backfill_deep_history(main_commits: i64, refuse_walk: bool) -> usize {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());
        let manifest = Manifest::empty().hash;
        // 500 main commits, each squash-merging a two-commit branch that
        // started from the main commit before it.
        let mut all = Vec::new();
        let mut main_parent: Option<Hash> = None;
        for i in 0..main_commits {
            let mut branch_parent = main_parent.clone();
            for j in 0..2 {
                let branch_commit = Commit::with_timestamp(
                    format!("topic-{i}"),
                    branch_parent.clone(),
                    None,
                    manifest.clone(),
                    "tester".into(),
                    Some(format!("work {i}.{j}")),
                    Vec::new(),
                    chrono::DateTime::from_timestamp(1_700_000_000 + i, 0).unwrap(),
                )
                .unwrap();
                branch_parent = Some(branch_commit.hash.clone());
                all.push(branch_commit);
            }
            let squash = Commit::with_timestamp(
                "main".into(),
                main_parent.clone(),
                branch_parent,
                manifest.clone(),
                "<remote>".into(),
                Some(format!("merge {i}")),
                Vec::new(),
                chrono::DateTime::from_timestamp(1_700_000_000 + i, 0).unwrap(),
            )
            .unwrap();
            main_parent = Some(squash.hash.clone());
            all.push(squash);
        }
        let head = all.last().unwrap().clone();
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(HonestCommitInfo {
                commits: all
                    .iter()
                    .map(|commit| (commit.hash.to_string(), commit.clone()))
                    .collect(),
                refuse_walk,
            })
            .mount(&server)
            .await;
        repo.store_commit(&head).unwrap();

        let report = backfill_parent_ancestor_chain(
            &repo,
            &crate::http::api_client(),
            &server.uri(),
            "oak",
            "oak",
            vec![head.parent_hash.clone(), head.merge_parent_hash.clone()],
            None,
        )
        .await
        .unwrap();

        assert!(!report.incomplete);
        assert_eq!(report.linked, all.len() - 1);
        for commit in &all {
            assert!(repo.get_commit(&commit.hash).unwrap().is_some());
        }
        commit_info_request_count(&server).await
    }

    /// Shallow-clone state with a deep remote main: a head-only refresh of a
    /// local, hydrated head makes no metadata request and stores nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn head_only_refresh_of_hydrated_shallow_head_skips_ancestry() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());
        let blob = repo.put_blob(b"main\n".to_vec()).unwrap();
        let (manifest, trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".into(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }],
        );
        let ancestors = main_chain(None, &manifest, 60, "ancestor");
        let head = main_commit_with_manifest(
            manifest,
            Some(ancestors.last().unwrap().hash.clone()),
            "head",
        );
        repo.store_commit(&head).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head.hash).unwrap();
        let mut remote: Vec<&Commit> = ancestors.iter().collect();
        remote.push(&head);
        mount_main_head_with_commits(&server, &head, remote, trees).await;

        output::begin_capture();
        let got = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::HeadOnly,
        )
        .await
        .unwrap();
        let _ = output::end_capture();

        assert_eq!(got, Some(head.hash.clone()));
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(head.hash));
        assert_eq!(commit_info_request_count(&server).await, 0);
        assert!(ancestors
            .iter()
            .all(|c| repo.get_commit(&c.hash).unwrap().is_none()));
        assert!(
            crate::remote_head::on_record(&repo)
                .unwrap()
                .observed_at
                .is_some(),
            "a verified head refresh is still recorded"
        );
    }

    /// QA-1 Low #1: a parentless legacy row stored by an older binary under
    /// main's head hash reads as a root, not as a gap, so even a head-only
    /// refresh still repairs it from the server's verified parent edges.
    #[tokio::test(flavor = "current_thread")]
    async fn head_only_refresh_still_repairs_parentless_legacy_head_row() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());
        let blob = repo.put_blob(b"main\n".to_vec()).unwrap();
        let (manifest, trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".into(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }],
        );
        let ancestors = main_chain(None, &manifest, 3, "ancestor");
        let head = main_commit_with_manifest(
            manifest.clone(),
            Some(ancestors.last().unwrap().hash.clone()),
            "head",
        );
        let older_local_main = main_commit_with_manifest(manifest, None, "older local main");
        let mut legacy = head.clone();
        legacy.parent_hash = None;
        legacy.merge_parent_hash = None;
        repo.store_commit(&older_local_main).unwrap();
        repo.store_commit(&legacy).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head.hash).unwrap();
        let mut remote: Vec<&Commit> = ancestors.iter().collect();
        remote.push(&head);
        mount_main_head_with_commits(&server, &head, remote, trees).await;

        output::begin_capture();
        let got = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::HeadOnly,
        )
        .await
        .unwrap();
        let _ = output::end_capture();

        assert_eq!(got, Some(head.hash));
        assert!(
            ancestors
                .iter()
                .all(|c| repo.get_commit(&c.hash).unwrap().is_some()),
            "the verified ancestry behind a parentless legacy head is linked"
        );
    }

    /// A moved head in a shallow worker behaves exactly as 0.103.0's complete
    /// refresh, even for a head-only caller: the new segment, the squash
    /// merge parents it names and the history below the shallow boundary are
    /// all linked (QA-1 High on 6fa4a09b), so no local branch's fork point
    /// becomes less resolvable. Every stored row passes `rehydrate_verified`;
    /// ancestor requests skip trees.
    #[tokio::test(flavor = "current_thread")]
    async fn head_only_refresh_of_moved_head_links_complete_ancestry() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let blob = repo.put_blob(b"main\n".to_vec()).unwrap();
        let (manifest, trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".into(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }],
        );
        // Below the shallow boundary: remote only.
        let below = main_chain(None, &manifest, 40, "below");
        let boundary = main_commit_with_manifest(
            manifest.clone(),
            Some(below.last().unwrap().hash.clone()),
            "boundary",
        );
        repo.store_commit(&boundary).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
        repo.set_branch_head("main", &boundary.hash).unwrap();

        // The current branch, since squash-merged on the server.
        let topic_tip = Commit::with_timestamp(
            "topic".into(),
            Some(boundary.hash.clone()),
            None,
            manifest.clone(),
            "tester".into(),
            Some("topic work".into()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_400, 0).unwrap(),
        )
        .unwrap();
        repo.store_commit(&topic_tip).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".into(),
            None,
            Some("main".into()),
        ))
        .unwrap();
        repo.set_branch_head("topic", &topic_tip.hash).unwrap();
        repo.set_current_branch("topic").unwrap();

        // Remote-only feature tip merged by another squash commit: its own
        // ancestry reaches below the boundary.
        let foreign_tip = Commit::with_timestamp(
            "foreign".into(),
            Some(below[3].hash.clone()),
            None,
            manifest.clone(),
            "other".into(),
            None,
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_500, 0).unwrap(),
        )
        .unwrap();
        let squash = Commit::with_timestamp(
            "main".into(),
            Some(boundary.hash.clone()),
            Some(topic_tip.hash.clone()),
            manifest.clone(),
            "<remote>".into(),
            Some("merge topic".into()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_600, 0).unwrap(),
        )
        .unwrap();
        let foreign_squash = Commit::with_timestamp(
            "main".into(),
            Some(squash.hash.clone()),
            Some(foreign_tip.hash.clone()),
            manifest.clone(),
            "<remote>".into(),
            Some("merge foreign".into()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_700, 0).unwrap(),
        )
        .unwrap();
        let head =
            main_commit_with_manifest(manifest, Some(foreign_squash.hash.clone()), "new head");
        let mut remote: Vec<&Commit> = below.iter().collect();
        remote.extend([&boundary, &foreign_tip, &squash, &foreign_squash, &head]);
        mount_main_head_with_commits(&server, &head, remote, trees).await;

        output::begin_capture();
        let got = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::HeadOnly,
        )
        .await
        .unwrap();
        let _ = output::end_capture();

        assert_eq!(got, Some(head.hash.clone()));
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(head.hash));
        // Head (with trees), then the backfill in rounds rather than one
        // request per ancestor: this mock answers every request with the
        // whole history, so the first round links all of it.
        assert_eq!(commit_info_request_count(&server).await, 2);
        for linked in [&squash, &foreign_squash, &foreign_tip]
            .into_iter()
            .chain(below.iter())
        {
            assert_eq!(
                repo.get_commit(&linked.hash).unwrap().map(|c| c.hash),
                Some(linked.hash.clone()),
                "linked row must be the verified server commit"
            );
        }
        // Merged-branch detection reads main's first-parent squash record.
        assert!(super::super::merge::plan_remote_merge_reconcile(
            &repo,
            super::super::merge::RemoteMergeReconcileScope::CurrentBranch,
        )
        .unwrap()
        .is_some());
        let bodies: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/commits/info"))
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(
            bodies[0].get("metadata_only"),
            None,
            "the head request needs trees"
        );
        assert!(bodies[1..].iter().all(|b| b["metadata_only"] == true));
    }

    /// Invariant: a gap a head-only refresh leaves between an old fork point
    /// and main's head (plus the shallow history below it) is repaired by the
    /// merge-base caller before it computes the base, exactly as before.
    #[tokio::test(flavor = "current_thread")]
    async fn sync_backfills_gap_left_by_head_only_refresh_before_merge_base_use() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_worktree_repo(&temp, &server.uri());
        let base_blob = repo.put_blob(b"base\n".to_vec()).unwrap();
        let tracked = ManifestEntry {
            path: "tracked.txt".into(),
            blob_hash: base_blob,
            mode: FileMode::Regular,
        };
        let base_manifest = repo.put_manifest(vec![tracked.clone()]).unwrap();

        let below = main_chain(None, &base_manifest, 10, "below");
        let fork = main_commit_with_manifest(
            base_manifest.clone(),
            Some(below.last().unwrap().hash.clone()),
            "fork point",
        );
        let gap = main_chain(Some(fork.hash.clone()), &base_manifest, 49, "gap");
        let head = main_commit_with_manifest(
            base_manifest.clone(),
            Some(gap.last().unwrap().hash.clone()),
            "head-only refreshed head",
        );
        repo.store_commit(&fork).unwrap();
        repo.store_commit(&head).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head.hash).unwrap();

        let topic_blob = repo.put_blob(b"topic\n".to_vec()).unwrap();
        let topic_entry = ManifestEntry {
            path: "topic.txt".into(),
            blob_hash: topic_blob.clone(),
            mode: FileMode::Regular,
        };
        let topic_manifest = repo
            .put_manifest(vec![tracked.clone(), topic_entry])
            .unwrap();
        let topic_head = repo
            .put_commit(
                "topic".into(),
                Some(fork.hash.clone()),
                None,
                topic_manifest,
                "tester".into(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "topic.txt".into(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(topic_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "topic".into(),
            None,
            Some("main".into()),
        ))
        .unwrap();
        repo.set_branch_head("topic", &topic_head).unwrap();
        repo.set_current_branch("topic").unwrap();
        repo.set_head(&topic_head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "base\n").unwrap();
        std::fs::write(temp.path().join("topic.txt"), "topic\n").unwrap();

        let main_blob = repo.put_blob(b"main\n".to_vec()).unwrap();
        let (new_manifest, trees) = tree_fixture(
            &repo,
            vec![
                tracked,
                ManifestEntry {
                    path: "main.txt".into(),
                    blob_hash: main_blob,
                    mode: FileMode::Regular,
                },
            ],
        );
        let new_head = main_commit_with_manifest(new_manifest, Some(head.hash.clone()), "moved");
        let mut remote: Vec<&Commit> = below.iter().chain(gap.iter()).collect();
        remote.extend([&fork, &head, &new_head]);
        mount_main_head_with_commits(&server, &new_head, remote, trees).await;

        output::begin_capture();
        let result =
            sync_from_parent_for_pull(temp.path(), Some("topic"), Some(&server.uri())).await;
        let captured = output::end_capture();
        result.unwrap_or_else(|e| panic!("sync must repair the gap and merge: {e:?}\n{captured}"));

        assert!(
            below
                .iter()
                .chain(gap.iter())
                .all(|c| repo.get_commit(&c.hash).unwrap().is_some()),
            "the merge-base caller links the complete ancestry"
        );
        // The head, then one backfill round: the mock answers every
        // request with the whole history.
        assert_eq!(commit_info_request_count(&server).await, 2);
        let synced = repo.get_branch_head("topic").unwrap().unwrap();
        assert_ne!(synced, topic_head);
        assert_eq!(
            repo.get_commit(&synced).unwrap().unwrap().merge_parent_hash,
            Some(new_head.hash)
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("main.txt")).unwrap(),
            "main\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("topic.txt")).unwrap(),
            "topic\n"
        );
    }

    /// Regression: backfilled merge-parent ancestors live on *other*
    /// branches, and branch_name is part of the commit hash preimage.
    /// Stamping the parent branch's name on them (the old behavior) made
    /// every merged feature-branch tip fail verification with "commit
    /// metadata does not reproduce its hash", aborting the whole fetch.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_backfills_merge_parent_ancestor_under_its_own_branch_name() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        // Local history: the old main head both sides fork from.
        let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
        let old_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: old_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let old_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                old_manifest,
                "tester".to_string(),
                Some("old main".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();

        // Server-only: a feature-branch tip whose hash was sealed under its
        // own branch name, reachable from main's head via merge_parent.
        let feature_blob = repo.put_blob(b"feature\n".to_vec()).unwrap();
        let feature_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: feature_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let feature_tip = Commit::with_timestamp(
            "feature-x".to_string(),
            Some(old_head.clone()),
            None,
            feature_manifest,
            "<remote>".to_string(),
            None,
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_200, 0).unwrap(),
        )
        .unwrap();

        // The squash-merge head on main carrying the merge_parent edge.
        let head_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
        let (head_manifest, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: FileMode::Regular,
            }],
        );
        let head_commit = Commit::with_timestamp(
            "main".to_string(),
            Some(old_head),
            Some(feature_tip.hash.clone()),
            head_manifest,
            "<remote>".to_string(),
            Some("merge feature-x".to_string()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
        )
        .unwrap();
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head_commit.hash).unwrap();
        assert!(
            repo.get_commit(&feature_tip.hash).unwrap().is_none(),
            "test setup should leave the merge-parent edge dangling"
        );

        mount_main_head_with_commits(
            &server,
            &head_commit,
            vec![&head_commit, &feature_tip],
            wire_trees,
        )
        .await;

        output::begin_capture();
        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect("merged feature tip must verify under its own branch name");
        let captured = output::end_capture();

        assert_eq!(fetched, Some(head_commit.hash));
        let stored = repo
            .get_commit(&feature_tip.hash)
            .unwrap()
            .expect("fetch should backfill the merged feature-branch tip");
        assert_eq!(
            stored.branch_name, "feature-x",
            "backfilled ancestor must keep the branch name its hash was sealed under"
        );
        assert_eq!(stored.hash, feature_tip.hash);
        assert!(
            captured.contains("linked 1 ancestor commit(s) of 'main'"),
            "expected backfill message, got {captured:?}"
        );
    }

    /// Local history plus a squash-merge head whose `merge_parent_hash` edge
    /// dangles at a server-only feature-branch tip — the exact shape every
    /// remote squash-merge leaves an existing clone in. The tip's timestamp
    /// is parameterized so tests can seal its hash on a nanosecond clock.
    struct MergeParentFixture {
        feature_tip: Commit,
        head_commit: Commit,
    }

    fn seed_dangling_merge_parent(
        repo: &SqliteRepository,
        feature_tip_timestamp: chrono::DateTime<chrono::Utc>,
    ) -> MergeParentFixture {
        // Local history: the old main head both sides fork from.
        let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
        let old_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: old_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let old_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                old_manifest,
                "tester".to_string(),
                Some("old main".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();

        // Server-only: a feature-branch tip whose hash was sealed under its
        // own branch name, reachable from main's head via merge_parent.
        let feature_blob = repo.put_blob(b"feature\n".to_vec()).unwrap();
        let feature_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: feature_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let feature_tip = Commit::with_timestamp(
            "feature-x".to_string(),
            Some(old_head.clone()),
            None,
            feature_manifest,
            "<remote>".to_string(),
            None,
            Vec::new(),
            feature_tip_timestamp,
        )
        .unwrap();

        // The squash-merge head on main carrying the merge_parent edge.
        let head_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let head_commit = Commit::with_timestamp(
            "main".to_string(),
            Some(old_head),
            Some(feature_tip.hash.clone()),
            head_manifest,
            "<remote>".to_string(),
            Some("merge feature-x".to_string()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
        )
        .unwrap();
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head_commit.hash).unwrap();
        assert!(
            repo.get_commit(&feature_tip.hash).unwrap().is_none(),
            "test setup should leave the merge-parent edge dangling"
        );

        MergeParentFixture {
            feature_tip,
            head_commit,
        }
    }

    async fn mount_main_head_with_commit_entries(
        server: &MockServer,
        head_commit: &Commit,
        commit_entries: Vec<serde_json::Value>,
    ) {
        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head_commit.hash.to_string()
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": commit_entries,
                "trees": []
            })))
            .mount(server)
            .await;
    }

    /// Regression for the fb-84 / fb-103 family, second acceptance rule: a
    /// merge-parent ancestor whose hash was sealed on a nanosecond clock but
    /// whose served timestamp round-tripped through Postgres `TIMESTAMPTZ`
    /// (microseconds) must verify via nanosecond-tail recovery — under its
    /// own branch name — and the stored row must carry the *recovered*
    /// nanosecond timestamp so it is exactly self-verifying when re-read.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_backfills_ns_truncated_merge_parent_ancestor() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        // Sealed with a nanosecond tail (…228) that a microsecond store drops.
        let nano_ts = chrono::DateTime::from_timestamp(1_700_000_200, 778_307_228).unwrap();
        let fixture = seed_dangling_merge_parent(&repo, nano_ts);

        // Serve the tip the way Postgres stores it: microsecond-truncated.
        let truncated = oak_core::truncate_to_micros(nano_ts);
        assert_ne!(truncated, nano_ts, "fixture must actually lose precision");
        let mut tip_entry = commit_info_json(&fixture.feature_tip);
        tip_entry["timestamp"] = serde_json::json!(truncated.to_rfc3339());
        mount_main_head_with_commit_entries(
            &server,
            &fixture.head_commit,
            vec![commit_info_json(&fixture.head_commit), tip_entry],
        )
        .await;

        output::begin_capture();
        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect("µs-truncated merged tip must verify via ns-tail recovery");
        let captured = output::end_capture();

        assert_eq!(fetched, Some(fixture.head_commit.hash));
        let stored = repo
            .get_commit(&fixture.feature_tip.hash)
            .unwrap()
            .expect("fetch should backfill the merged feature-branch tip");
        assert_eq!(stored.hash, fixture.feature_tip.hash);
        assert_eq!(stored.branch_name, "feature-x");
        assert_eq!(
            stored.timestamp, nano_ts,
            "stored row must carry the recovered nanosecond timestamp, not the truncated one"
        );
        assert!(
            captured.contains("linked 1 ancestor commit(s) of 'main'"),
            "expected backfill message, got {captured:?}"
        );
    }

    /// Truncation tolerance must not swallow genuine corruption: a served
    /// ancestor whose non-timestamp fields were tampered with still hard-fails
    /// the fetch with the "does not reproduce its hash" integrity error.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_rejects_tampered_merge_parent_ancestor() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let nano_ts = chrono::DateTime::from_timestamp(1_700_000_200, 778_307_228).unwrap();
        let fixture = seed_dangling_merge_parent(&repo, nano_ts);

        let truncated = oak_core::truncate_to_micros(nano_ts);
        let mut tip_entry = commit_info_json(&fixture.feature_tip);
        tip_entry["timestamp"] = serde_json::json!(truncated.to_rfc3339());
        tip_entry["author"] = serde_json::json!("someone-else");
        mount_main_head_with_commit_entries(
            &server,
            &fixture.head_commit,
            vec![commit_info_json(&fixture.head_commit), tip_entry],
        )
        .await;

        output::begin_capture();
        let err = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect_err("tampered ancestor fields must abort the fetch");
        let _ = output::end_capture();

        assert!(
            err.to_string()
                .contains("remote ancestor commit metadata does not reproduce its hash"),
            "expected the ancestor integrity error, got: {err}"
        );
        assert!(
            repo.get_commit(&fixture.feature_tip.hash)
                .unwrap()
                .is_none(),
            "a tampered ancestor must never be stored"
        );
    }

    /// A server that omits `branch_name` can't prove which name the ancestor
    /// hash was sealed under; the backfill must leave the gap (reported as
    /// incomplete) rather than guess a name and hard-fail verification.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_leaves_gap_when_ancestor_branch_name_is_missing() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let ancestor_manifest = repo.put_manifest(Vec::new()).unwrap();
        let ancestor_commit =
            main_commit_with_manifest(ancestor_manifest, None, "ancestor without branch_name");
        let head_manifest = repo.put_manifest(Vec::new()).unwrap();
        let head_commit =
            main_commit_with_manifest(head_manifest, Some(ancestor_commit.hash.clone()), "head");
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head_commit.hash).unwrap();

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head_commit.hash.to_string()
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [
                    commit_info_json(&head_commit),
                    {
                        "hash": ancestor_commit.hash.to_string(),
                        "parent_hash": null,
                        "merge_parent_hash": null,
                        "manifest_hash": ancestor_commit.manifest_hash.to_string(),
                        "author": ancestor_commit.author.clone(),
                        "message": ancestor_commit.message.clone(),
                        "timestamp": ancestor_commit.timestamp.to_rfc3339(),
                        "files": []
                    }
                ],
                "trees": []
            })))
            .mount(&server)
            .await;

        output::begin_capture();
        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect("missing branch_name should leave the gap, not abort fetch");
        let captured = output::end_capture();

        assert_eq!(fetched, Some(head_commit.hash));
        assert!(
            repo.get_commit(&ancestor_commit.hash).unwrap().is_none(),
            "ancestor without a provable branch name must not be stored"
        );
        assert!(
            captured.contains("Parent ancestry for 'main' is still incomplete"),
            "should report the remaining ancestry gap: {captured:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_skips_unverifiable_ancestor_without_failing() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let ancestor_manifest = repo.put_manifest(Vec::new()).unwrap();
        let ancestor_commit =
            main_commit_with_manifest(ancestor_manifest, None, "ancestor without files field");
        let head_manifest = repo.put_manifest(Vec::new()).unwrap();
        let head_commit =
            main_commit_with_manifest(head_manifest, Some(ancestor_commit.hash.clone()), "head");
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head_commit.hash).unwrap();

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head_commit.hash.to_string()
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [
                    commit_info_json(&head_commit),
                    {
                        "hash": ancestor_commit.hash.to_string(),
                        "branch_name": "main",
                        "parent_hash": null,
                        "merge_parent_hash": null,
                        "manifest_hash": ancestor_commit.manifest_hash.to_string(),
                        "author": ancestor_commit.author.clone(),
                        "message": ancestor_commit.message.clone(),
                        "timestamp": ancestor_commit.timestamp.to_rfc3339()
                    }
                ],
                "trees": []
            })))
            .mount(&server)
            .await;

        output::begin_capture();
        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect("unverifiable ancestor should leave the gap, not abort fetch");
        let captured = output::end_capture();

        assert_eq!(fetched, Some(head_commit.hash));
        assert!(
            repo.get_commit(&ancestor_commit.hash).unwrap().is_none(),
            "ancestor without file rows must not be stored as canonical"
        );
        assert!(
            !captured.contains("linked"),
            "should not claim a backfill when no ancestor was stored: {captured:?}"
        );
        assert!(
            captured.contains("Parent ancestry for 'main' is still incomplete"),
            "should report the remaining ancestry gap: {captured:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_hydrated_complete_chain_skips_commit_info_request() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let root_blob = repo.put_blob(b"root\n".to_vec()).unwrap();
        let root_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: root_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let root_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                root_manifest,
                "tester".to_string(),
                Some("root main".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();

        let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let head = repo
            .put_commit(
                "main".to_string(),
                Some(root_head),
                None,
                head_manifest,
                "tester".to_string(),
                Some("head main".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &head).unwrap();

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head.to_string()
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .expect("complete local chain should not need commit metadata");

        assert_eq!(fetched, Some(head));
    }

    /// Older `oak merge` binaries stored the server's squash commit with a
    /// placeholder author and the client's clock (zach/nas-monitoring
    /// 0b40b5ee). With main already at that head, a refresh re-derives the
    /// row from `/commits/info` and repairs it in place.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_repairs_a_placeholder_head_row_without_moving_main() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let root_blob = repo.put_blob(b"root\n".to_vec()).unwrap();
        let root_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: root_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let root_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                root_manifest,
                "tester".to_string(),
                Some("root main".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let squash = Commit::with_timestamp(
            "main".to_string(),
            Some(root_head),
            None,
            head_manifest,
            "zach".to_string(),
            Some("land feature".to_string()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_300, 185_316_000).unwrap(),
        )
        .unwrap();
        repo.store_commit(&Commit {
            author: "<remote>".to_string(),
            timestamp: chrono::Utc::now(),
            ..squash.clone()
        })
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &squash.hash).unwrap();
        assert!(repo
            .get_commit(&squash.hash)
            .unwrap()
            .unwrap()
            .verify_fields()
            .is_err());

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": squash.hash.to_string()
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [commit_info_json(&squash)],
                "trees": [],
            })))
            .expect(1)
            .mount(&server)
            .await;

        let fetched = fetch_parent_from_server_with_remote(
            &repo,
            "main",
            Some(&server.uri()),
            AncestryNeed::Complete,
        )
        .await
        .unwrap();

        assert_eq!(fetched.as_ref(), Some(&squash.hash));
        let repaired = repo.get_commit(&squash.hash).unwrap().unwrap();
        repaired.verify_fields().unwrap();
        assert_eq!(repaired.author, "zach");
        assert_eq!(repaired.timestamp, squash.timestamp);
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(squash.hash));
    }

    /// Invariant 1, canonical path: with `/commits/info` shipping trees, the
    /// synthesized main row carries the server's commit AND manifest hashes
    /// verbatim, and file modes survive.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_stores_server_hashes_verbatim_via_commit_info_trees() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let content = b"#!/bin/sh\necho hi\n";
        let blob_hash = oak_core::hash_bytes(content);
        // Build the fixture in a scratch repo so the local repo starts
        // without the blob/trees (forcing the full fetch path).
        let scratch_dir = TempDir::new().unwrap();
        let scratch = SqliteRepository::open(&scratch_dir.path().join("s.db")).unwrap();
        let (root, wire_trees) = tree_fixture(
            &scratch,
            vec![ManifestEntry {
                path: "tool.sh".to_string(),
                blob_hash: blob_hash.clone(),
                mode: FileMode::Executable,
            }],
        );
        let parent = Hash("cd".repeat(32));
        let timestamp = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let files = vec![FileChange {
            path: "tool.sh".to_string(),
            change_type: oak_core::ChangeType::Added,
            old_blob_hash: None,
            new_blob_hash: Some(blob_hash.clone()),
            old_path: None,
            old_mode: None,
            new_mode: None,
        }];
        let head_commit = Commit::with_timestamp(
            "main".to_string(),
            Some(parent.clone()),
            None,
            root.clone(),
            "alice".to_string(),
            Some("squash".to_string()),
            files,
            timestamp,
        )
        .unwrap();
        let head = head_commit.hash.to_string();

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [{
                    "hash": head,
                    "branch_name": "main",
                    "parent_hash": parent.to_string(),
                    "manifest_hash": root.to_string(),
                    "author": "alice",
                    "message": "squash",
                    "timestamp": timestamp.to_rfc3339(),
                    "files": [{
                        "path": "tool.sh",
                        "change_type": "added",
                        "old_blob_hash": null,
                        "new_blob_hash": blob_hash.to_string()
                    }]
                }],
                "trees": wire_trees
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(urlpath(format!("/api/oak/oak/raw/{head}/tool.sh")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.to_vec()))
            .mount(&server)
            .await;

        let got = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .unwrap();
        assert_eq!(got.as_ref().map(|h| h.to_string()), Some(head.clone()));

        let commit = repo.get_commit(&Hash(head.clone())).unwrap().unwrap();
        assert_eq!(
            commit.manifest_hash, root,
            "manifest hash must be the server's, verbatim"
        );
        assert_eq!(commit.author, "alice");
        assert_eq!(commit.message.as_deref(), Some("squash"));
        assert_eq!(
            commit.parent_hash.as_ref().map(|h| h.to_string()),
            Some(parent.to_string())
        );
        assert_eq!(commit.files.len(), 1);
        assert_eq!(commit.files[0].path, "tool.sh");
        assert_eq!(commit.files[0].change_type, oak_core::ChangeType::Added);
        let manifest = repo.get_manifest(&root).unwrap().unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(
            manifest.entries[0].mode,
            FileMode::Executable,
            "modes must survive the canonical ingestion path"
        );
        assert_eq!(
            repo.get_branch_head("main").unwrap().map(|h| h.to_string()),
            Some(head)
        );
    }

    /// A previously interrupted parent refresh can leave `main` with the head
    /// commit and manifest present but some manifest blobs absent. Do not
    /// trust that as "already fetched"; hydrate the missing blobs before sync
    /// tries to merge/materialize from `main`.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_repairs_existing_head_with_missing_manifest_blobs() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let content = b"tree module\n";
        let blob_hash = oak_core::hash_bytes(content);
        let (root, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "core/src/tree.rs".to_string(),
                blob_hash: blob_hash.clone(),
                mode: FileMode::Regular,
            }],
        );
        let timestamp = chrono::DateTime::from_timestamp(1_700_000_100, 0).unwrap();
        let head_commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            root.clone(),
            "<remote>".to_string(),
            Some("main head".to_string()),
            Vec::new(),
            timestamp,
        )
        .unwrap();
        let head = head_commit.hash.to_string();
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &Hash(head.clone())).unwrap();
        assert!(
            !repo.has_blob(&blob_hash).unwrap(),
            "fixture must start with a torn local main snapshot"
        );

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [{
                    "hash": head,
                    "branch_name": "main",
                    "parent_hash": null,
                    "manifest_hash": root.to_string(),
                    "author": "<remote>",
                    "message": "main head",
                    "timestamp": timestamp.to_rfc3339(),
                    "files": []
                }],
                "trees": wire_trees
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(urlpath(format!("/api/oak/oak/raw/{head}/core/src/tree.rs")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content.to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let got = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .unwrap();

        assert_eq!(got.map(|h| h.to_string()), Some(head.clone()));
        assert!(
            repo.has_blob(&blob_hash).unwrap(),
            "missing parent blob must be repaired from the remote"
        );
        assert_eq!(
            repo.get_branch_head("main").unwrap().map(|h| h.to_string()),
            Some(head)
        );
    }

    /// Invariant 1: older servers without canonical tree objects cannot safely
    /// hydrate `main`, because the legacy tree listing omits file modes and
    /// would force a locally recomputed manifest hash.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_without_commit_info_trees_fails_closed() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let head: String = "cd".repeat(32);

        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": head
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [{
                    "hash": head,
                    "branch_name": "main",
                    "parent_hash": null,
                    "manifest_hash": "ab".repeat(32),
                    "author": "<remote>",
                    "message": "main head",
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                    "files": []
                }],
                "trees": []
            })))
            .mount(&server)
            .await;

        let err = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .expect_err("missing canonical tree objects must fail closed");
        assert!(
            err.to_string().contains("canonical tree objects"),
            "unexpected error: {err}"
        );
        let marker = repo
            .get_metadata(MetadataKey::MainLastFetchIntegrityError)
            .unwrap()
            .unwrap();
        assert!(
            marker.contains("canonical tree objects"),
            "integrity marker should preserve the fetch failure, got {marker:?}"
        );
        assert!(repo.get_commit(&Hash(head)).unwrap().is_none());
        assert!(repo.get_branch_head("main").unwrap().is_none());
    }

    #[test]
    fn files_for_remote_commit_diffs_when_parent_and_child_manifests_are_local() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let readme_blob = repo.put_blob(b"base\n".to_vec()).unwrap();
        let readme_entry = ManifestEntry {
            path: "README.md".to_string(),
            blob_hash: readme_blob,
            mode: FileMode::Regular,
        };
        let parent_manifest = repo.put_manifest(vec![readme_entry.clone()]).unwrap();
        let parent = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                parent_manifest,
                "tester".to_string(),
                Some("base".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();

        let feature_blob = repo.put_blob(b"feature\n".to_vec()).unwrap();
        let feature_entry = ManifestEntry {
            path: "feature.txt".to_string(),
            blob_hash: feature_blob.clone(),
            mode: FileMode::Regular,
        };
        let child_manifest = repo
            .put_manifest(vec![readme_entry, feature_entry])
            .unwrap();

        let files = files_for_remote_commit(&repo, Some(&parent), &child_manifest).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "feature.txt");
        assert_eq!(files[0].change_type, oak_core::ChangeType::Added);
        assert_eq!(files[0].old_blob_hash, None);
        assert_eq!(files[0].new_blob_hash, Some(feature_blob));
    }

    #[test]
    fn files_for_remote_commit_returns_empty_when_parent_is_not_local() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let blob = repo.put_blob(b"content\n".to_vec()).unwrap();
        let manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "file.txt".to_string(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let missing_parent = Hash("12".repeat(32));

        let files = files_for_remote_commit(&repo, Some(&missing_parent), &manifest).unwrap();
        assert!(
            files.is_empty(),
            "without the parent manifest, do not invent a whole-tree diff"
        );
    }

    /// The reconcile swap, pure-local: branch heads sitting on a synthetic
    /// main commit (same manifest, different hash) are repointed to the
    /// canonical hash; the synthetic row itself is kept.
    #[test]
    fn reconcile_synthetic_main_repoints_content_equal_heads() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let blob = repo.put_blob(b"hello\n".to_vec()).unwrap();
        let manifest_hash = repo
            .put_manifest(vec![ManifestEntry {
                path: "hello.txt".to_string(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        // Synthetic: locally minted hash for main's snapshot.
        let synthetic = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                manifest_hash.clone(),
                "local".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        // Canonical: the server's row for the same snapshot.
        let canonical = Hash("ef".repeat(32));
        repo.store_commit(&Commit {
            hash: canonical.clone(),
            branch_name: "main".to_string(),
            parent_hash: None,
            merge_parent_hash: None,
            manifest_hash,
            author: "<remote>".to_string(),
            message: None,
            timestamp: chrono::Utc::now(),
            files: Vec::new(),
        })
        .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &synthetic).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &synthetic).unwrap();
        repo.set_head(&synthetic).unwrap();

        let mut repointed = reconcile_synthetic_main(&repo, &canonical).unwrap();
        repointed.sort();
        assert_eq!(repointed, vec!["feature".to_string(), "main".to_string()]);
        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(canonical.clone())
        );
        assert_eq!(
            repo.get_branch_head("feature").unwrap(),
            Some(canonical.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(canonical));
        assert!(
            repo.get_commit(&synthetic).unwrap().is_some(),
            "synthetic rows are kept — commits are never deleted"
        );
    }

    /// A branch with its own (different-manifest) head is never touched by
    /// the swap.
    #[test]
    fn reconcile_synthetic_main_leaves_real_branch_work_alone() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
        let work_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "work.txt".to_string(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }])
            .unwrap();
        let work_tip = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                work_manifest,
                "dev".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &work_tip).unwrap();

        let canonical = Hash("ef".repeat(32));
        let empty_manifest = repo.put_manifest(Vec::new()).unwrap();
        repo.store_commit(&Commit {
            hash: canonical.clone(),
            branch_name: "main".to_string(),
            parent_hash: None,
            merge_parent_hash: None,
            manifest_hash: empty_manifest,
            author: "<remote>".to_string(),
            message: None,
            timestamp: chrono::Utc::now(),
            files: Vec::new(),
        })
        .unwrap();

        let repointed = reconcile_synthetic_main(&repo, &canonical).unwrap();
        assert!(repointed.is_empty());
        assert_eq!(repo.get_branch_head("feature").unwrap(), Some(work_tip));
    }

    /// End-to-end swap through `fetch_parent_from_server`: a branch seeded
    /// at a synthetic local main lands on the canonical hash once the
    /// server's head (same content) is fetched.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_parent_repoints_branches_off_synthetic_main() {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());

        let blob_content = b"shared\n";
        let blob = repo.put_blob(blob_content.to_vec()).unwrap();
        let (root, wire_trees) = tree_fixture(
            &repo,
            vec![ManifestEntry {
                path: "shared.txt".to_string(),
                blob_hash: blob,
                mode: FileMode::Regular,
            }],
        );
        // Synthetic local identity for main's snapshot, with a branch on it.
        let synthetic = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                root.clone(),
                "local".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &synthetic).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "fresh".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("fresh", &synthetic).unwrap();

        let timestamp = chrono::DateTime::from_timestamp(1_700_000_200, 0).unwrap();
        let canonical_commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            root.clone(),
            "<remote>".to_string(),
            None,
            Vec::new(),
            timestamp,
        )
        .unwrap();
        let canonical = canonical_commit.hash.to_string();
        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "head": canonical
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [{
                    "hash": canonical,
                    "branch_name": "main",
                    "parent_hash": null,
                    "manifest_hash": root.to_string(),
                    "author": "<remote>",
                    "timestamp": timestamp.to_rfc3339(),
                    "files": []
                }],
                "trees": wire_trees
            })))
            .mount(&server)
            .await;

        let got = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .unwrap();
        assert_eq!(got.map(|h| h.to_string()), Some(canonical.clone()));
        assert_eq!(
            repo.get_branch_head("main").unwrap().map(|h| h.to_string()),
            Some(canonical.clone()),
            "main repointed to the canonical hash"
        );
        assert_eq!(
            repo.get_branch_head("fresh")
                .unwrap()
                .map(|h| h.to_string()),
            Some(canonical),
            "branch seeded at the synthetic main follows the swap"
        );
        assert!(
            repo.get_commit(&synthetic).unwrap().is_some(),
            "synthetic row kept"
        );
    }

    /// QA-L9-A F3: `complete_reparent` materializes before it publishes the
    /// ref. When materialization fails (standing in for a crash mid-write),
    /// the branch still points at the old tip — never at a re-parent commit
    /// the worktree did not reach.
    #[test]
    fn complete_sync_keeps_head_and_worktree_when_materialization_is_blocked() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://127.0.0.1:9");
        let old_tip = seed_empty_topic_at_old_main(&repo, temp.path());
        let old_root = repo.get_commit(&old_tip).unwrap().unwrap().manifest_hash;
        let mut entries = repo.get_manifest(&old_root).unwrap().unwrap().entries;
        let blob = repo.put_blob(b"new".to_vec()).unwrap();
        entries.extend([
            ManifestEntry {
                path: "a-new".into(),
                blob_hash: blob.clone(),
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "z-obstruction".into(),
                blob_hash: blob,
                mode: FileMode::Regular,
            },
        ]);
        fs::create_dir(temp.path().join("z-obstruction")).unwrap();
        fs::write(temp.path().join("z-obstruction/scratch"), b"keep").unwrap();
        let merged = MergedTree::from_entries(&repo, &entries).unwrap();
        let lock = WorkdirLock::acquire(&temp.path().join(".oak")).unwrap();
        assert!(complete_sync(
            &lock,
            &repo,
            temp.path(),
            "topic",
            "main",
            Some(old_tip.clone()),
            Some(old_tip.clone()),
            &merged,
            SyncWorktree::Diff(&old_root)
        )
        .is_err());
        assert_eq!(repo.get_head().unwrap(), Some(old_tip.clone()));
        assert_eq!(repo.get_branch_head("topic").unwrap(), Some(old_tip));
        assert!(!temp.path().join("a-new").exists());
        assert_eq!(fs::read(temp.path().join("tracked.txt")).unwrap(), b"old\n");
        assert_eq!(
            fs::read(temp.path().join("z-obstruction/scratch")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn complete_reparent_publishes_ref_only_after_materialization() {
        let temp = TempDir::new().unwrap();
        let repo = open_linked_worktree_repo(&temp, "http://127.0.0.1:9");
        let old_tip = seed_empty_topic_at_old_main(&repo, temp.path());
        let seed_root = repo.get_commit(&old_tip).unwrap().unwrap().manifest_hash;
        // A merged entry whose blob is not local: materialization errors.
        let absent = Hash("cd".repeat(32));
        let merged = MergedTree::from_entries(
            &repo,
            &[ManifestEntry {
                path: "remote.txt".to_string(),
                blob_hash: absent,
                mode: FileMode::Regular,
            }],
        )
        .unwrap();
        let plan = ReparentPlan {
            seed: old_tip.clone(),
            seed_root: seed_root.clone(),
            seed_branch_name: "main".to_string(),
            old_tip: old_tip.clone(),
            old_tip_root: seed_root,
            merge: merge_tree::TreeMerge {
                merged,
                conflict_paths: Vec::new(),
                binary_conflict_paths: Vec::new(),
            },
        };
        let lock = WorkdirLock::acquire(&temp.path().join(".oak")).unwrap();
        crate::output::begin_capture();
        let result = complete_reparent(Some(&lock), &repo, temp.path(), "topic", &plan, true);
        crate::output::end_capture();
        assert!(result.is_err(), "missing content must fail the reparent");
        assert_eq!(
            repo.get_branch_head("topic").unwrap(),
            Some(old_tip.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(old_tip));
    }
}
