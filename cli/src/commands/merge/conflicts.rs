//! Conflict resolution, conflict markers, and undoing a paused sync.

use crate::content::Content;
use oak_core::diff::MAX_MERGE_BYTES;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use oak_core::{
    FileMode, Hash, IgnorePatterns, Manifest, ManifestEntry, MergeConflict, OakError, Repository,
    Result,
};
use serde::Deserialize;

use super::merge_base::{
    active_cone, incomplete_blob_error, manifest_for_commit_or_unavailable_in_cone,
};
use crate::commands::merge_tree;
use crate::commands::{commit, known_loss, restricted};
use crate::materialize::{apply_manifest, ApplyOpts, CaseRenames, DeleteScope};
use crate::output;
use crate::unmarked_conflicts::Unmarked;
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
    /// The conflicts above that markers don't show, or don't show fully.
    pub unmarked: BTreeMap<String, Unmarked>,
    /// Files that would conflict, merged by keeping both sides' added lines
    /// because `.oak/attributes` says so.
    pub kept_both: Vec<String>,
}

/// `keeps_both` answers whether a path is one `.oak/attributes` marks
/// `merge=union`; it is asked only about files whose lines conflict.
/// `base_entry` looks up a conflicting path's entry in the merge base.
pub(crate) fn resolve_conflicts_with_markers(
    repo: &dyn Repository,
    base_entry: &mut dyn FnMut(&str) -> Result<Option<ManifestEntry>>,
    conflicts: Vec<MergeConflict>,
    keeps_both: &mut dyn FnMut(&str) -> Result<bool>,
    branch_name: &str,
    parent_name: &str,
) -> Result<ConflictResolution> {
    let mut kept_both: Vec<String> = Vec::new();
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut conflict_paths: Vec<String> = Vec::new();
    let mut binary_conflict_paths: Vec<String> = Vec::new();
    let mut unmarked: BTreeMap<String, Unmarked> = BTreeMap::new();

    for MergeConflict {
        path,
        branch_entry,
        parent_entry,
        file_or_folder,
    } in conflicts
    {
        if file_or_folder {
            // The branch's side stays: its file here, its folder added by
            // the caller, who has the branch's tree.
            entries.extend(branch_entry);
            unmarked.insert(path.clone(), Unmarked::FileOrFolder);
            conflict_paths.push(path);
            continue;
        }
        match (branch_entry, parent_entry) {
            (Some(be), Some(pe)) => {
                // A symlink's bytes name one target. Never feed them into a
                // line merge (including regular-file/symlink type conflicts).
                // Keep the branch object intact until the user picks a side.
                if be.mode == oak_core::FileMode::Symlink || pe.mode == oak_core::FileMode::Symlink
                {
                    entries.push(be);
                    unmarked.insert(path.clone(), Unmarked::Symlink);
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

                // A file too large to merge by line is kept whole, as a binary
                // one is. NUL-containing bytes are binary even when valid UTF-8.
                // The merge base is also an input: invalid base bytes must
                // not silently become an empty text ancestor.
                if [&base_bytes, &bb.content, &pb.content]
                    .iter()
                    .any(|bytes| bytes.len() > MAX_MERGE_BYTES || oak_core::diff::is_binary(bytes))
                {
                    entries.push(be);
                    unmarked.insert(path.clone(), Unmarked::Binary);
                    binary_conflict_paths.push(path);
                    continue;
                }

                let base_text = String::from_utf8(base_bytes);
                let branch_text = String::from_utf8(bb.content.clone());
                let parent_text = String::from_utf8(pb.content.clone());

                match (base_text, branch_text, parent_text) {
                    (Ok(base_text), Ok(bt), Ok(pt)) => {
                        let mut merged =
                            create_conflict_content(&base_text, &bt, &pt, branch_name, parent_name);
                        if merged.conflicted && keeps_both(&path)? {
                            if let Some(content) = oak_core::keep_both_sides(&base_text, &bt, &pt) {
                                merged = MergedText {
                                    content,
                                    conflicted: false,
                                };
                                kept_both.push(path.clone());
                            }
                        }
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
                        if mode.is_none() {
                            unmarked.insert(path.clone(), Unmarked::Mode);
                        }
                        if merged.conflicted || mode.is_none() {
                            conflict_paths.push(path);
                        }
                    }
                    _ => {
                        // Binary: keep branch version
                        entries.push(be);
                        unmarked.insert(path.clone(), Unmarked::Binary);
                        binary_conflict_paths.push(path);
                    }
                }
            }
            (Some(be), None) => {
                // Parent deleted, branch modified
                entries.push(be);
                unmarked.insert(path.clone(), Unmarked::DeletedByTheirs);
                conflict_paths.push(path);
            }
            (None, Some(pe)) => {
                // Branch deleted, parent modified
                entries.push(pe);
                unmarked.insert(path.clone(), Unmarked::DeletedByOurs);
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
        unmarked,
        kept_both,
    })
}

/// A blob a conflict resolution reads, or the start of one too large to merge
/// by line. The empty blob is implied by its hash,
/// so it is materialized rather than reported missing (a server once shipped
/// manifests without it).
fn conflict_blob(repo: &dyn Repository, path: &str, hash: &Hash) -> Result<oak_core::Blob> {
    oak_core::ensure_empty_blob(repo, hash)?;
    let content = if repo.encrypts(path)? {
        repo.worktree_content(path, hash)?
    } else {
        repo.readable_start(hash, MAX_MERGE_BYTES)?
    };
    if let Some(content) = content {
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
        "merge conflict outside the active sparse cone: {}. Widen the cone with `oak sparse add {}` and retry so the conflict can be materialized and resolved",
        paths.join(", "),
        crate::output::shell_quote(first)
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

/// How far `oak pull --abort` could go back. An error instead means that
/// running it again can still get further, so its record must stay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbortRestoreStatus {
    Restored,
    /// The branch's files are back, but nothing says any more which files the
    /// pull added.
    PartiallyRestored,
    /// The record names no branch, or the branch has no commit: there is
    /// nothing to go back to.
    LeftUnchanged,
}

pub(crate) fn abort_recorded_merge_state(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    head_path: &Path,
    state_path: &Path,
) -> Result<AbortRestoreStatus> {
    let head_content = fs::read_to_string(head_path)?;
    let mut lines = head_content.lines();
    let parent_name = lines.next().unwrap_or("_abort").to_string();
    let Some(branch_name) = lines.next().map(str::to_string) else {
        output::warning(
            "In-progress state is corrupt; state files will be cleared and the working tree left unchanged.",
        );
        return Ok(AbortRestoreStatus::LeftUnchanged);
    };
    let recorded_manifest = abort_recorded_manifest(repo, state_path);
    restore_abort_worktree(
        lock,
        root,
        repo,
        &branch_name,
        &parent_name,
        recorded_manifest,
    )
}

fn restore_abort_worktree(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    branch_name: &str,
    parent_name: &str,
    recorded_manifest: Option<Manifest>,
) -> Result<AbortRestoreStatus> {
    let Some(head_hash) = repo.get_branch_head(branch_name)? else {
        output::warning(
            "Current branch has no HEAD; state was cleared, but the working tree was left unchanged.",
        );
        return Ok(AbortRestoreStatus::LeftUnchanged);
    };
    let commit = repo
        .get_commit(&head_hash)?
        .ok_or_else(|| missing(branch_name))?;
    let cone = active_cone(repo)?;
    let manifest = manifest_for_commit_or_unavailable_in_cone(
        repo,
        &commit,
        branch_name,
        parent_name,
        cone.as_ref(),
    )
    .map_err(|_| missing(branch_name))?;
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
    let (target, dropped) = match &undo {
        Some(undo) => (undo.target(), Some(undo.dropped())),
        None => (&manifest, recorded_manifest.as_ref()),
    };
    let delete = dropped
        .map(|old| DeleteScope::TrackedRemoved { old })
        .unwrap_or(DeleteScope::Nothing);
    // Every non-withheld in-cone blob was proved local above; withheld
    // (restricted, declared lost) files are the only ones that may skip.
    let withheld = !restricted::restricted_paths_in_manifest(repo, &manifest).is_empty()
        || !known_loss::known_lost_paths_in_manifest(repo, &manifest).is_empty();
    crate::paused_pull::begin_abort(lock.oak_dir())?;
    apply_manifest(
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
    )
    .map_err(|err| abort_incomplete(root, repo, target, dropped, &err))?;
    if recorded_manifest.is_some() {
        return Ok(AbortRestoreStatus::Restored);
    }
    output::warning(
        "Recorded merge result was unavailable; merge-added paths may remain in the working tree.",
    );
    Ok(AbortRestoreStatus::PartiallyRestored)
}

/// `oak pull --abort` has already tried to download what is not here.
fn missing(branch: &str) -> OakError {
    crate::paused_pull::abort_again(format!(
        "`oak pull --abort` changed nothing: part of the last commit of '{branch}' is not stored \
         here and could not be downloaded. The pull is still paused. Run `oak pull --abort` again \
         when the remote can be reached"
    ))
}

/// The restore stopped at `err`: name the files that are not back yet.
/// `dropped` holds the files the pull had added; `target` wins over it.
fn abort_incomplete(
    root: &Path,
    repo: &dyn Repository,
    target: &Manifest,
    dropped: Option<&Manifest>,
    err: &OakError,
) -> OakError {
    let is_back = |entry: &ManifestEntry| {
        let path = root.join(&entry.path);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return false;
        };
        let holds = |content: Content<'_>| {
            if metadata.is_symlink() {
                let link = fs::read_link(&path)?;
                return Ok(*content.bytes()? == *link.to_string_lossy().as_bytes());
            }
            content.matches(&mut fs::File::open(&path)?)
        };
        let mode = crate::commands::restore::mode_of(&metadata);
        mode.is_none_or(|mode| mode == entry.mode)
            && Content::of_entry(repo, &entry.path, &entry.blob_hash)
                .is_ok_and(|content| content.is_some_and(|content| holds(content).unwrap_or(false)))
    };
    let mut left: Vec<&str> = target
        .entries
        .iter()
        .filter(|entry| !is_back(entry))
        .map(|entry| entry.path.as_str())
        .collect();
    let added = dropped.map_or(&[][..], |dropped| &dropped.entries);
    left.extend(
        added
            .iter()
            .map(|entry| entry.path.as_str())
            .filter(|path| {
                target.get(path).is_none() && fs::symlink_metadata(root.join(path)).is_ok()
            }),
    );
    left.sort_unstable();
    let shown = 20;
    let mut message = format!(
        "`oak pull --abort` stopped part-way: {err}. The pull is still paused. Fix that, then run \
         `oak pull --abort` again"
    );
    if !left.is_empty() {
        message.push_str(". Not restored yet:");
        for path in left.iter().take(shown) {
            message.push_str(&format!("\n  {path}"));
        }
        if left.len() > shown {
            message.push_str(&format!("\n  and {} more", left.len() - shown));
        }
    }
    crate::paused_pull::abort_again(message)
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
            || line == "======="
            || line.starts_with(THEIRS_MARKER)
    })
}
