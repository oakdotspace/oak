//! Conflict resolution, conflict markers, and local merge continuation/abort.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use oak_core::{
    BranchStatus, FileMode, Hash, IgnorePatterns, Manifest, ManifestEntry, MergeConflict, OakError,
    Repository, Result,
};
use serde::{Deserialize, Serialize};

use super::merge_base::{
    active_cone, find_lca_root_with_parent, incomplete_blob_error, incomplete_manifest_error,
    manifest_for_commit_or_unavailable_in_cone,
};
use crate::commands::merge_tree::{self, MergedTree};
use crate::commands::{commit, known_loss, restricted};
use crate::materialize::{apply_manifest, ApplyOpts, CaseRenames, DeleteScope};
use crate::output;
use crate::workdir_lock::WorkdirLock;

/// Resolution of the per-path conflicts a manifest-level 3-way merge emitted,
/// using the CLI's policy: text conflicts get conflict markers (and only count
/// as conflicts when the line-level merge actually conflicts — non-overlapping
/// edits merge clean), binary conflicts keep the branch version, modify/delete
/// keeps the surviving side. Shared by `oak merge` and `oak pull`'s sync phase
/// so the two can't drift.
pub(crate) struct ConflictResolution {
    pub entries: Vec<ManifestEntry>,
    pub conflict_paths: Vec<String>,
    pub binary_conflict_paths: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct MergeState {
    pub(super) merged_manifest_hash: String,
    pub(super) conflict_paths: Vec<String>,
}

/// `base_entry` looks up a conflicting path's entry in the merge base.
pub(crate) fn resolve_conflicts_with_markers(
    repo: &dyn Repository,
    base_entry: &mut dyn FnMut(&str) -> Result<Option<ManifestEntry>>,
    conflicts: Vec<MergeConflict>,
    branch_name: &str,
    parent_name: &str,
) -> Result<ConflictResolution> {
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut conflict_paths: Vec<String> = Vec::new();
    let mut binary_conflict_paths: Vec<String> = Vec::new();

    for MergeConflict {
        path,
        branch_entry,
        parent_entry,
    } in conflicts
    {
        match (branch_entry, parent_entry) {
            (Some(be), Some(pe)) => {
                // A symlink's bytes name one target. Never feed them into a
                // line merge (including regular-file/symlink type conflicts).
                // Keep the branch object intact until the user picks a side.
                if be.mode == oak_core::FileMode::Symlink || pe.mode == oak_core::FileMode::Symlink
                {
                    entries.push(be);
                    conflict_paths.push(path);
                    continue;
                }
                // Both modified differently
                let bb = conflict_blob(repo, &path, &be.blob_hash)?;
                let pb = conflict_blob(repo, &path, &pe.blob_hash)?;
                // The base (LCA) version is what makes diffy's 3-way merge
                // pinpoint just the diverging hunks. If the path didn't
                // exist in the LCA — added on both sides with different
                // content — there's no base to diff against, so feed an
                // empty string and let diffy treat the whole file as the
                // conflict.
                let base = base_entry(&path)?;
                // Content and mode are independent three-way values. A
                // branch content edit must not discard the parent's chmod.
                // A symlink is a different object type, not a permission bit.
                let regular = |mode| {
                    matches!(
                        mode,
                        oak_core::FileMode::Regular | oak_core::FileMode::Executable
                    )
                };
                let chmod_only = regular(be.mode)
                    && regular(pe.mode)
                    && base.as_ref().is_some_and(|e| regular(e.mode));
                let mode = if be.mode == pe.mode {
                    Some(be.mode)
                } else if chmod_only && base.as_ref().is_some_and(|e| e.mode == be.mode) {
                    Some(pe.mode)
                } else if chmod_only && base.as_ref().is_some_and(|e| e.mode == pe.mode) {
                    Some(be.mode)
                } else {
                    None
                };
                let base_bytes = match base {
                    Some(entry) => {
                        let blob = conflict_blob(repo, &path, &entry.blob_hash)?;
                        blob.content
                    }
                    None => Vec::new(),
                };

                // NUL-containing bytes are binary even when valid UTF-8.
                // The merge base is also an input: invalid base bytes must
                // not silently become an empty text ancestor.
                if [&base_bytes, &bb.content, &pb.content]
                    .iter()
                    .any(|bytes| oak_core::diff::is_binary(bytes))
                {
                    entries.push(be);
                    binary_conflict_paths.push(path);
                    continue;
                }

                let base_text = String::from_utf8(base_bytes);
                let branch_text = String::from_utf8(bb.content.clone());
                let parent_text = String::from_utf8(pb.content.clone());

                match (base_text, branch_text, parent_text) {
                    (Ok(base_text), Ok(bt), Ok(pt)) => {
                        let merged =
                            create_conflict_content(&base_text, &bt, &pt, branch_name, parent_name);
                        // Both sides editing the same file only means the
                        // manifest hashes diverge — NOT that the edits collide.
                        // Non-overlapping hunks merge cleanly; only the merge's
                        // own conflict verdict makes this a conflict. (Scanning
                        // the output for markers instead once missed markers
                        // glued onto an unterminated last line, and the sync
                        // committed the markered file as clean.)
                        let blob_hash =
                            repo.put_worktree_blob(&path, merged.content.into_bytes())?;
                        entries.push(ManifestEntry {
                            path: path.clone(),
                            blob_hash,
                            mode: mode.unwrap_or(be.mode),
                        });
                        if merged.conflicted || mode.is_none() {
                            conflict_paths.push(path);
                        }
                    }
                    _ => {
                        // Binary: keep branch version
                        entries.push(be);
                        binary_conflict_paths.push(path);
                    }
                }
            }
            (Some(be), None) => {
                // Parent deleted, branch modified
                entries.push(be);
                conflict_paths.push(path);
            }
            (None, Some(pe)) => {
                // Branch deleted, parent modified
                entries.push(pe);
                conflict_paths.push(path);
            }
            (None, None) => {
                // Both deleted — nothing to add (shouldn't appear in conflicts)
            }
        }
    }

    Ok(ConflictResolution {
        entries,
        conflict_paths,
        binary_conflict_paths,
    })
}

/// A blob a conflict resolution reads. The empty blob is implied by its hash,
/// so it is materialized rather than reported missing (a server once shipped
/// manifests without it).
fn conflict_blob(repo: &dyn Repository, path: &str, hash: &Hash) -> Result<oak_core::Blob> {
    oak_core::ensure_empty_blob(repo, hash)?;
    if let Some(content) = repo.worktree_content(path, hash)? {
        return Ok(oak_core::Blob {
            hash: hash.clone(),
            size: content.len() as u64,
            content,
        });
    }
    Err(unreadable_conflict_error(repo, path, hash)?)
}

/// Why a conflicting file's content is absent, as the error the user can act
/// on: content withheld under path permissions needs an access grant, and a
/// conflict outside the sparse cone needs the cone widened (so the content is
/// downloaded and the conflict can be written and resolved). Anything else is
/// genuinely incomplete local data.
fn unreadable_conflict_error(repo: &dyn Repository, path: &str, hash: &Hash) -> Result<OakError> {
    if restricted::load_restricted_blobs(repo).contains(hash.as_str()) {
        return Ok(OakError::RestrictedContent(format!(
            "merge conflict on '{path}', whose content is under a restricted path and withheld by the server; it can't be merged locally ({})",
            restricted::ACCESS_HINT
        )));
    }
    if active_cone(repo)?.is_some_and(|cone| !cone.covers(path)) {
        return Ok(sparse_conflict_error(&[path]));
    }
    Ok(incomplete_blob_error(
        &format!("conflict resolution for '{path}'"),
        std::slice::from_ref(hash),
    ))
}

/// Conflicts outside the sparse cone can't be written to the working tree.
pub(crate) fn sparse_conflict_error(paths: &[&str]) -> OakError {
    let first = paths.first().copied().unwrap_or_default();
    OakError::MergeFailed(format!(
        "merge conflict outside the active sparse cone: {}. Widen the cone with `oak sparse add {first}` and retry so the conflict can be materialized and resolved",
        paths.join(", ")
    ))
}

/// Refuse a conflicted merge whose conflicts lie outside the sparse cone:
/// the conflict write-out skips them, so they could never be resolved.
pub(crate) fn refuse_conflicts_outside_cone<'a>(
    repo: &dyn Repository,
    conflicts: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    let Some(cone) = active_cone(repo)? else {
        return Ok(());
    };
    let mut hidden: Vec<&str> = conflicts
        .into_iter()
        .map(String::as_str)
        .filter(|path| !cone.covers(path))
        .collect();
    if hidden.is_empty() {
        return Ok(());
    }
    hidden.sort_unstable();
    hidden.dedup();
    Err(sparse_conflict_error(&hidden))
}

/// Output of [`create_conflict_content`].
pub(crate) struct MergedText {
    /// The whole merged file: clean, or with conflict markers around the
    /// diverging hunks.
    pub content: String,
    /// Whether the 3-way merge conflicted. This is the merge's own verdict —
    /// never re-derive it by scanning `content` for markers: a clean merge of
    /// a file that legitimately contains marker lines is still clean.
    pub conflicted: bool,
}

/// 3-way line merge of `branch_text` and `parent_text` against the common
/// ancestor `base_text`. Non-conflicting hunks come through clean; only the
/// diverging regions get wrapped in standard conflict markers (each on a
/// line of its own) labelled with the branch names.
///
/// Callers must NOT assume the result is conflicted just because both sides
/// touched the file: diverging manifest hashes only mean both edited it, and
/// non-overlapping edits merge into clean, marker-free output. Use
/// [`MergedText::conflicted`] to decide whether the path is a conflict.
pub(crate) fn create_conflict_content(
    base_text: &str,
    branch_text: &str,
    parent_text: &str,
    branch_name: &str,
    parent_name: &str,
) -> MergedText {
    let conflicted = match oak_core::three_way_merge_text(base_text, branch_text, parent_text) {
        oak_core::TextMerge::Clean(content) => {
            return MergedText {
                content,
                conflicted: false,
            }
        }
        oak_core::TextMerge::Conflicted(content) => content,
    };
    // diffy hardcodes the marker labels "ours" / "theirs" (and "original"
    // for the base section of its default diff3 conflict style). Rewrite the
    // side labels to the actual branch names so the user can tell which
    // side is which.
    let ours_line = format!("{OURS_MARKER} ours");
    let theirs_line = format!("{THEIRS_MARKER} theirs");
    let mut content = String::with_capacity(conflicted.len());
    for line in conflicted.split_inclusive('\n') {
        match line.strip_suffix('\n') {
            Some(marker) if marker == ours_line => {
                content.push_str(&format!("{OURS_MARKER} {branch_name}\n"));
            }
            Some(marker) if marker == theirs_line => {
                content.push_str(&format!("{THEIRS_MARKER} {parent_name}\n"));
            }
            _ => content.push_str(line),
        }
    }
    MergedText {
        content,
        conflicted: true,
    }
}

// Conflict markers — kept as concat!() of two halves so that this very file
// (which contains the find_conflict_markers scanner below) doesn't trip its
// own naive substring check. The compiler still folds these to constants.
pub(crate) const OURS_MARKER: &str = concat!("<<<<", "<<<");
/// Opens the base section of a diff3-style block (diffy's default style):
/// `<<<<<<< ours` / `||||||| original` / `=======` / `>>>>>>> theirs`.
pub(crate) const BASE_MARKER: &str = concat!("||||", "|||");
pub(crate) const THEIRS_MARKER: &str = concat!(">>>>", ">>>");

/// Complete the merge: create commit, update heads, close branch, switch.
///
/// `worktree_from` is the root the working tree holds when it must move to
/// the merge result (by tree diff); `None` leaves it alone — after a
/// conflict resolution it already holds the result.
#[allow(clippy::too_many_arguments)]
pub(super) fn complete_merge(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    parent_name: &str,
    parent_head: Option<Hash>,
    branch_head: Option<Hash>,
    merged: &MergedTree,
    worktree_from: Option<&Hash>,
) -> Result<()> {
    let parent_root = match &parent_head {
        Some(ph) => {
            repo.get_commit(ph)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("parent head for '{parent_name}'"),
                    missing: ph.short().to_string(),
                })?
                .manifest_hash
        }
        None => oak_core::Tree::empty_hash(),
    };
    let file_changes = merge_tree::commit_file_changes(
        repo,
        &merged.trees,
        &parent_root,
        &merged.root,
        branch_name,
        parent_name,
    )?;
    // Plan the working-tree update, and check its blobs, before any ref
    // moves: a head past the tree on disk would let the next commit revert
    // the merge.
    let worktree = match worktree_from {
        Some(from) => Some(merge_tree::WorktreeDiff::plan(
            repo,
            &merged.trees,
            from,
            &merged.root,
            merge_tree::Removed::Delete,
            branch_name,
            parent_name,
        )?),
        None => None,
    };

    let author = String::new();

    // Local merge commits don't carry messages: a real message only gets
    // attached when the server squash-merges a feature branch onto main,
    // and that path uses the source branch's description.
    let commit_hash = repo.put_tree_commit_and_advance_refs(
        parent_name.to_string(),
        parent_head,
        branch_head,
        merged.root.clone(),
        &merged.trees,
        author,
        None,
        chrono::Utc::now(),
        file_changes,
    )?;

    if let Some(worktree) = worktree {
        // Update before removing or closing the source branch. If the worktree
        // update fails, the checkout still points at the branch being resolved.
        // The merge commit is already the parent's head, so an interrupted
        // update is finished, not rolled back.
        worktree.after_refs().apply(lock, root, repo)?.finish();
    }

    repo.set_current_branch(parent_name)?;
    // The merged-from branch's work now lives on the parent — drop its row
    // so it stops showing up in `oak switch` / `oak branch list`. Backends
    // without delete support (git sidecar) fall back to closing it; both
    // calls are metadata-only and tolerated as best-effort.
    let _ = repo.update_branch_status(branch_name, BranchStatus::Closed);
    let removed = repo.delete_branch(branch_name).is_ok();

    output::success(&format!(
        "Merged '{}{}{}' into '{}{}{}'",
        output::colors::BOLD,
        branch_name,
        output::colors::RESET,
        output::colors::BOLD,
        parent_name,
        output::colors::RESET,
    ));
    output::item(&format!(
        "commit {}{}{}",
        output::colors::CYAN,
        commit_hash.short(),
        output::colors::RESET,
    ));
    output::item(&format!(
        "branch '{}' {}, switched to '{}{}{}'",
        branch_name,
        if removed { "removed" } else { "closed" },
        output::colors::BOLD,
        parent_name,
        output::colors::RESET,
    ));

    Ok(())
}

pub(super) fn load_merge_state(repo: &dyn Repository, path: &Path) -> Result<Option<MergeState>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    let state: MergeState = serde_json::from_str(&raw).map_err(|e| {
        OakError::Io(std::io::Error::other(format!(
            "invalid merge state '{}': {e}",
            path.display()
        )))
    })?;
    if !repo.has_tree(&Hash(state.merged_manifest_hash.clone()))? {
        return Err(incomplete_manifest_error(
            "merge state",
            "recorded merge",
            std::slice::from_ref(&Hash(state.merged_manifest_hash)),
        ));
    }
    Ok(Some(state))
}

pub(super) fn recompute_merge_state(
    repo: &dyn Repository,
    branch_name: &str,
    parent_name: &str,
) -> Result<MergeState> {
    let branch_head = repo
        .get_branch_head(branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.to_string()))?;
    let parent_head = repo
        .get_branch_head(parent_name)?
        .ok_or_else(|| OakError::BranchNotFound(parent_name.to_string()))?;
    let branch_commit =
        repo.get_commit(&branch_head)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: branch_head.short().to_string(),
            })?;
    let parent_commit =
        repo.get_commit(&parent_head)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("parent head for '{parent_name}'"),
                missing: parent_head.short().to_string(),
            })?;
    let branch_root = branch_commit.manifest_hash;
    let parent_root = parent_commit.manifest_hash;
    merge_tree::require_root(repo, &branch_root, branch_name, parent_name)?;
    merge_tree::require_root(repo, &parent_root, branch_name, parent_name)?;
    let base_root = find_lca_root_with_parent(repo, branch_name, parent_name, Some(&parent_head))?;

    let merge = merge_tree::merge_roots(
        repo,
        &base_root,
        &branch_root,
        &parent_root,
        branch_name,
        parent_name,
        (Some(&branch_head), Some(&parent_head)),
    )?;
    merge.merged.store(repo)?;

    Ok(MergeState {
        merged_manifest_hash: merge.merged.root.0,
        conflict_paths: merge
            .conflict_paths
            .into_iter()
            .chain(merge.binary_conflict_paths)
            .collect(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scope_merge_commit_to_recorded_merge(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    ignore: &IgnorePatterns,
    merged: &Manifest,
    scanned: &Manifest,
    conflict_paths: &[String],
    branch_name: &str,
    parent_name: &str,
    branch_head: Option<&Hash>,
) -> Result<Manifest> {
    use std::collections::HashMap;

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

    let mut entries = Vec::with_capacity(merged.entries.len());
    for entry in &merged.entries {
        if conflicts.contains(entry.path.as_str()) {
            if let Some(resolved) = disk.get(entry.path.as_str()) {
                entries.push((*resolved).clone());
            }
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

    let mut deleted: HashSet<String> = HashSet::new();
    let mut case_renames =
        CaseRenames::new(&final_manifest).within_cone(active_cone(repo)?.as_ref());
    if let Some(bh) = branch_head {
        let branch_commit = repo
            .get_commit(bh)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: bh.short().to_string(),
            })?;
        // Sparse checkouts hold bytes only for the cone; this pass only
        // compares hashes, so out-of-cone content needn't be local.
        let branch_manifest = manifest_for_commit_or_unavailable_in_cone(
            repo,
            &branch_commit,
            branch_name,
            parent_name,
            active_cone(repo)?.as_ref(),
        )?;
        for entry in &branch_manifest.entries {
            if final_paths.contains(entry.path.as_str()) {
                continue;
            }
            let Some(on_disk) = disk.get(entry.path.as_str()) else {
                continue;
            };
            let file_path = root.join(&entry.path);
            match fs::symlink_metadata(&file_path) {
                Ok(md) if !md.is_dir() => {}
                _ => continue,
            }
            // A final file under another case spelling, whatever its
            // content: renamed below instead.
            if case_renames.claims(root, &entry.path) {
                continue;
            }
            if on_disk.blob_hash != entry.blob_hash || on_disk.mode != entry.mode {
                continue;
            }
            fs::remove_file(&file_path)?;
            deleted.insert(entry.path.clone());
        }
    }
    let (respelled, cache_upserts) =
        respell_dropped_paths(root, lock.oak_dir(), case_renames, &mut disk);
    if !deleted.is_empty() || !respelled.is_empty() {
        let deleted_list: Vec<String> = deleted.iter().cloned().collect();
        let pruned = [deleted_list.as_slice(), &respelled].concat();
        repo.update_stat_cache(&cache_upserts, &pruned)?;
        crate::materialize::prune_emptied_dirs(root, ignore, &deleted_list)?;
    }

    let mut dirty = Vec::new();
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
            "{} file(s) with local changes unrelated to this merge were NOT included in the merge commit and remain uncommitted:",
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

/// The conflict write-out deletes nothing, so on a case-insensitive
/// filesystem a file the merge renamed by case alone is still on disk under
/// the branch's spelling at `--continue`. Rename the dropped paths
/// `case_renames` claimed to the final spelling, and re-key `disk` (the scan)
/// to match so the dirty report compares each file with the merge result
/// under its final path. Returns the old spellings, whose stat-cache rows are
/// stale, and fresh rows for the renamed files with their scanned content (a
/// rename changes ctime; symlinks are never cached).
pub(crate) fn respell_dropped_paths<'a>(
    root: &Path,
    oak_dir: &Path,
    case_renames: CaseRenames<'a>,
    disk: &mut HashMap<&'a str, &ManifestEntry>,
) -> (Vec<String>, Vec<(String, oak_core::StatCacheEntry)>) {
    let mut respelled = Vec::new();
    let mut cache_upserts = Vec::new();
    for (from, to) in case_renames.rename_kept(root, oak_dir) {
        if let Some(scanned) = disk.remove(from.as_str()) {
            if scanned.mode != FileMode::Symlink {
                cache_upserts.extend(commit::stat_cache_upsert(
                    to,
                    &root.join(to),
                    &scanned.blob_hash,
                ));
            }
            disk.insert(to, scanned);
        }
        respelled.push(from);
    }
    (respelled, cache_upserts)
}

/// Continue a merge after conflicts have been resolved
pub(super) fn merge_continue(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let repo = ctx.open()?;

    let merge_head_path = ctx.oak_dir.join("MERGE_HEAD");
    let merge_msg_path = ctx.oak_dir.join("MERGE_MSG");
    let merge_state_path = ctx.oak_dir.join("MERGE_STATE");

    if !merge_head_path.exists() {
        return Err(OakError::NoMergeInProgress);
    }

    // Read merge state
    let merge_head_content = fs::read_to_string(&merge_head_path)?;
    let mut lines = merge_head_content.lines();
    let parent_name = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt MERGE_HEAD".to_string()))?
        .to_string();
    let branch_name = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt MERGE_HEAD".to_string()))?
        .to_string();

    let ignore = IgnorePatterns::new(root)?;
    let merge_state = match load_merge_state(repo.as_ref(), &merge_state_path)? {
        Some(state) => state,
        None => match recompute_merge_state(repo.as_ref(), &branch_name, &parent_name) {
            Ok(state) => state,
            Err(
                e @ (OakError::IncompleteAncestry { .. }
                | OakError::IncompleteManifestData { .. }
                | OakError::IncompleteCommitData { .. }
                | OakError::IncompleteBlobData { .. }
                | OakError::NoVerifiedCommonAncestor { .. }),
            ) => return Err(e),
            Err(OakError::MergeFailed(msg)) if msg.contains("no verified common ancestor") => {
                return Err(OakError::MergeFailed(msg));
            }
            Err(e) => {
                return Err(OakError::MergeFailed(format!(
                    "merge state is missing and the merge result could not be reconstructed: {e}"
                )));
            }
        },
    };

    let conflicted = find_conflict_marker_delimiters_in_paths(root, &merge_state.conflict_paths)?;

    if !conflicted.is_empty() {
        output::error(&format!(
            "{} file(s) still have conflict markers:",
            conflicted.len()
        ));
        for p in &conflicted {
            output::info(&format!("  {p}"));
        }
        output::info("Edit these files to resolve conflicts, then run 'oak merge --continue'");
        return Err(OakError::MergeConflict(conflicted.len()));
    }

    // Re-hash the working tree from disk, then scope the merge commit to the
    // recorded merge result plus the user's conflict resolutions.
    let mut entries =
        crate::commands::commit::scan_working_dir_no_cache(root, root, repo.as_ref(), &ignore)?;

    let parent_head = repo.get_branch_head(&parent_name)?;
    let branch_head = repo.get_branch_head(&branch_name)?;
    let recorded = repo
        .get_manifest(&Hash(merge_state.merged_manifest_hash.clone()))?
        .ok_or_else(|| {
            OakError::MergeFailed(format!(
                "merge state references missing manifest {}",
                merge_state.merged_manifest_hash
            ))
        })?;
    if !cfg!(unix) {
        // The files on disk are the merge's, modes included.
        crate::commands::commit::carry_tracked_modes(root, &mut entries, &recorded);
    }
    let scanned = repo.manifest_of(entries)?;
    let merged_manifest = scope_merge_commit_to_recorded_merge(
        &lock,
        repo.as_ref(),
        root,
        &ignore,
        &recorded,
        &scanned,
        &merge_state.conflict_paths,
        &branch_name,
        &parent_name,
        branch_head.as_ref(),
    )?;

    complete_merge(
        &lock,
        repo.as_ref(),
        root,
        &branch_name,
        &parent_name,
        parent_head,
        branch_head,
        &MergedTree::from_entries(repo.as_ref(), &merged_manifest.entries)?,
        None,
    )?;

    // Clean up merge state files
    fs::remove_file(&merge_head_path)?;
    fs::remove_file(&merge_msg_path)?;
    fs::remove_file(&merge_state_path).ok();

    Ok(())
}

/// Abort a merge in progress
pub(super) fn merge_abort(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let repo = ctx.open()?;

    let merge_head_path = ctx.oak_dir.join("MERGE_HEAD");
    let merge_msg_path = ctx.oak_dir.join("MERGE_MSG");
    let merge_state_path = ctx.oak_dir.join("MERGE_STATE");

    if !merge_head_path.exists() {
        return Err(OakError::NoMergeInProgress);
    }

    let restore_status = abort_recorded_merge_state(
        &lock,
        root,
        repo.as_ref(),
        &merge_head_path,
        &merge_msg_path,
        &merge_state_path,
    );

    if restore_status == AbortRestoreStatus::Restored {
        output::success("Merge aborted, working directory restored");
    } else if restore_status == AbortRestoreStatus::PartiallyRestored {
        output::success(
            "Merge aborted; working directory partially restored and untracked files preserved",
        );
    } else {
        output::success("Merge aborted; working directory left unchanged");
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbortRestoreStatus {
    Restored,
    PartiallyRestored,
    LeftUnchanged,
}

pub(crate) fn abort_recorded_merge_state(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    head_path: &Path,
    msg_path: &Path,
    state_path: &Path,
) -> AbortRestoreStatus {
    let head_content = match fs::read_to_string(head_path) {
        Ok(content) => content,
        Err(err) => {
            output::warning(&format!(
                "Could not read in-progress state '{}': {err}; state files will be cleared and the working tree left unchanged.",
                head_path.display()
            ));
            clear_in_progress_state(head_path, msg_path, state_path);
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let mut lines = head_content.lines();
    let parent_name = lines.next().unwrap_or("_abort").to_string();
    let Some(branch_name) = lines.next().map(str::to_string) else {
        output::warning(
            "In-progress state is corrupt; state files will be cleared and the working tree left unchanged.",
        );
        clear_in_progress_state(head_path, msg_path, state_path);
        return AbortRestoreStatus::LeftUnchanged;
    };

    let recorded_manifest = abort_recorded_manifest(repo, state_path);
    let restore_status = restore_abort_worktree(
        lock,
        root,
        repo,
        &branch_name,
        &parent_name,
        recorded_manifest,
    );
    clear_in_progress_state(head_path, msg_path, state_path);
    restore_status
}

pub(super) fn restore_abort_worktree(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    branch_name: &str,
    parent_name: &str,
    recorded_manifest: Option<Manifest>,
) -> AbortRestoreStatus {
    let head_hash = match repo.get_branch_head(branch_name) {
        Ok(head) => head,
        Err(err) => {
            output::warning(&format!(
                "Could not read current branch HEAD; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let Some(head_hash) = head_hash else {
        output::warning(
            "Current branch has no HEAD; state was cleared, but the working tree was left unchanged.",
        );
        return AbortRestoreStatus::LeftUnchanged;
    };
    let commit = match repo.get_commit(&head_hash) {
        Ok(Some(commit)) => commit,
        Ok(None) => {
            output::warning(&format!(
                "Current branch HEAD commit {} is missing locally; state was cleared, but the working tree was left unchanged.",
                head_hash.short()
            ));
            output::warning(
                "Run `oak fetch` or `oak pull --force` to repair local history before committing.",
            );
            return AbortRestoreStatus::LeftUnchanged;
        }
        Err(err) => {
            output::warning(&format!(
                "Could not load current branch HEAD commit; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let cone = match active_cone(repo) {
        Ok(cone) => cone,
        Err(err) => {
            output::warning(&format!(
                "Could not read the sparse cone; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let manifest = match manifest_for_commit_or_unavailable_in_cone(
        repo,
        &commit,
        branch_name,
        parent_name,
        cone.as_ref(),
    ) {
        Ok(manifest) => manifest,
        Err(
            err @ (OakError::IncompleteManifestData { .. }
            | OakError::IncompleteCommitData { .. }
            | OakError::IncompleteBlobData { .. }),
        ) => {
            output::warning(&format!(
                "Current branch snapshot is incomplete locally; state was cleared, but the working tree was left unchanged: {err}"
            ));
            output::warning(
                "Run `oak fetch` or `oak pull --force` to repair local history before committing.",
            );
            return AbortRestoreStatus::LeftUnchanged;
        }
        Err(err) => {
            output::warning(&format!(
                "Could not load current branch snapshot; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    // The conflict write-out changed exactly the paths on which the recorded
    // merge result and the branch snapshot disagree, so undoing it rewrites
    // exactly those: every other file — the user's unrelated uncommitted
    // work, which the paused sync carried — is not this abort's to touch.
    // (On those paths the abort overwrites whatever is there: discarding the
    // conflict content and its partial resolutions is what `--abort` asks.)
    // Without the recorded result, or its trees, every tracked file is
    // restored as before.
    let undo = recorded_manifest.as_ref().and_then(|recorded| {
        let mut fetch = |hash: &Hash| {
            repo.get_tree(hash)?
                .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
        };
        merge_tree::WorktreeDiff::between(
            repo,
            &recorded.hash,
            &commit.manifest_hash,
            merge_tree::Removed::Delete,
            &mut fetch,
        )
        .ok()
    });
    let (target, delete) = match &undo {
        Some(undo) => (
            undo.target(),
            DeleteScope::TrackedRemoved {
                old: undo.dropped(),
            },
        ),
        None => (
            &manifest,
            recorded_manifest
                .as_ref()
                .map(|old| DeleteScope::TrackedRemoved { old })
                .unwrap_or(DeleteScope::Nothing),
        ),
    };
    // Every non-withheld in-cone blob was proved local above; withheld
    // (restricted, declared lost) files are the only ones that may skip.
    let withheld = !restricted::restricted_paths_in_manifest(repo, &manifest).is_empty()
        || !known_loss::known_lost_paths_in_manifest(repo, &manifest).is_empty();
    match apply_manifest(
        lock,
        root,
        repo,
        target,
        ApplyOpts {
            delete,
            missing_blobs: if withheld {
                crate::materialize::MissingBlobs::Skip
            } else {
                crate::materialize::MissingBlobs::Error
            },
            ..ApplyOpts::default()
        },
    ) {
        Ok(_) if recorded_manifest.is_some() => AbortRestoreStatus::Restored,
        Ok(_) => {
            output::warning(
                "Recorded merge result was unavailable; merge-added paths may remain in the working tree.",
            );
            AbortRestoreStatus::PartiallyRestored
        }
        Err(err) => {
            output::warning(&format!(
                "Could not restore the working tree while aborting; state was cleared, but files may still contain conflict content: {err}"
            ));
            AbortRestoreStatus::PartiallyRestored
        }
    }
}

fn clear_in_progress_state(head_path: &Path, msg_path: &Path, state_path: &Path) {
    fs::remove_file(head_path).ok();
    fs::remove_file(msg_path).ok();
    fs::remove_file(state_path).ok();
}

fn abort_recorded_manifest(repo: &dyn Repository, state_path: &Path) -> Option<Manifest> {
    if !state_path.exists() {
        return None;
    }
    let raw = match fs::read_to_string(state_path) {
        Ok(raw) => raw,
        Err(err) => {
            output::warning(&format!(
                "Could not read merge state for tracked cleanup: {err}"
            ));
            return None;
        }
    };
    #[derive(Deserialize)]
    struct RecordedState {
        merged_manifest_hash: String,
    }
    let state: RecordedState = match serde_json::from_str(&raw) {
        Ok(state) => state,
        Err(err) => {
            output::warning(&format!(
                "Could not parse merge state for tracked cleanup: {err}"
            ));
            return None;
        }
    };
    let manifest_hash = Hash(state.merged_manifest_hash);
    match repo.get_manifest(&manifest_hash) {
        Ok(Some(manifest)) => Some(manifest),
        Ok(None) => {
            output::warning(&format!(
                "Recorded merge manifest {} is missing; preserving untracked and merge-added paths.",
                manifest_hash.short()
            ));
            None
        }
        Err(err) => {
            output::warning(&format!(
                "Could not load merge manifest for tracked cleanup: {err}"
            ));
            None
        }
    }
}

/// Recursively scan for files containing conflict markers
pub(crate) fn find_conflict_markers(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
) -> Result<Vec<String>> {
    let mut conflicted = Vec::new();

    if !dir.exists() {
        return Ok(conflicted);
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();

        if ignore.is_ignored(relative, file_type.is_dir()) {
            continue;
        }

        if file_type.is_dir() {
            conflicted.extend(find_conflict_markers(&path, root, ignore)?);
        } else if file_type.is_file() {
            if let Ok(content) = fs::read_to_string(&path) {
                if content_has_conflict_markers(&content) {
                    conflicted.push(crate::pathutil::tree_path_lossy(relative).into_owned());
                }
            }
        }
    }

    Ok(conflicted)
}

pub(crate) fn find_conflict_marker_delimiters(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
) -> Result<Vec<String>> {
    let mut conflicted = Vec::new();

    if !dir.exists() {
        return Ok(conflicted);
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();

        if ignore.is_ignored(relative, file_type.is_dir()) {
            continue;
        }

        if file_type.is_dir() {
            conflicted.extend(find_conflict_marker_delimiters(&path, root, ignore)?);
        } else if file_type.is_file() {
            if let Ok(content) = fs::read_to_string(&path) {
                if content_has_conflict_marker_delimiter(&content) {
                    conflicted.push(crate::pathutil::tree_path_lossy(relative).into_owned());
                }
            }
        }
    }

    Ok(conflicted)
}

pub(crate) fn find_conflict_marker_delimiters_in_paths(
    root: &Path,
    paths: &[String],
) -> Result<Vec<String>> {
    let mut conflicted = Vec::new();
    for rel in paths {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(OakError::InvalidPath(format!(
                "merge state path '{rel}' is not inside this checkout"
            )));
        }
        let path = root.join(rel_path);
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.file_type().is_file() {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&path) {
            if content_has_conflict_marker_delimiter(&content) {
                conflicted.push(rel.clone());
            }
        }
    }
    Ok(conflicted)
}

/// True if `content` still contains unresolved 3-way conflict markers.
///
/// Real markers are written at column 0 (see `create_conflict_content`), so we
/// anchor the check to line starts. A plain `contains` would false-positive on
/// source that merely mentions the marker strings in doc comments, test
/// fixtures, or user-facing error messages — none of which are at column 0 —
/// and would refuse to complete an otherwise-resolved merge.
pub(crate) fn content_has_conflict_markers(content: &str) -> bool {
    let has_ours = content.lines().any(|l| l.starts_with(OURS_MARKER));
    let has_theirs = content.lines().any(|l| l.starts_with(THEIRS_MARKER));
    has_ours && has_theirs
}

/// True if `content` contains any conflict marker delimiter at column 0.
///
/// Continue paths use this stricter predicate so a hand-edited file with a
/// stray `<<<<<<<`, `|||||||` (diff3 base), `=======`, or `>>>>>>>` line
/// cannot be committed as a supposedly resolved conflict.
pub(crate) fn content_has_conflict_marker_delimiter(content: &str) -> bool {
    content.lines().any(|line| {
        line.starts_with(OURS_MARKER)
            || line.starts_with(BASE_MARKER)
            || line.starts_with("=======")
            || line.starts_with(THEIRS_MARKER)
    })
}
