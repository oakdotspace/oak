//! Paused sync conflict state, `--continue`, and `--abort`.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use oak_core::{
    Hash, IgnorePatterns, Manifest, ManifestEntry, OakError, Repository, Result, SqliteRepository,
};
use serde::{Deserialize, Serialize};

use super::{complete_sync, SyncWorktree};
use crate::atomic_file;
use crate::commands::conflict::TakeSide;
use crate::commands::merge;
use crate::commands::merge_tree::{self, MergedTree, TreeMerge};
use crate::output;
use crate::unmarked_conflicts::Unmarked;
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
pub(super) struct SyncState {
    pub(super) merged_manifest_hash: String,
    pub(super) conflict_paths: Vec<String>,
    /// The branch's head when the pull paused; absent in a record from an
    /// older version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) branch_head: Option<String>,
    /// Conflicts that need a decision markers can't show, and the ones the
    /// user decided: see [`crate::unmarked_conflicts`]. `None` in a record
    /// from an older version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unmarked: Option<BTreeMap<String, Unmarked>>,
    #[serde(default)]
    pub(super) decided: Vec<String>,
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
    merge: &TreeMerge,
) -> Result<()> {
    let TreeMerge {
        merged,
        conflict_paths,
        binary_conflict_paths,
        unmarked,
        kept_both: _,
    } = merge;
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
        branch_head: repo.get_branch_head(branch_name)?.map(|head| head.0),
        unmarked: Some(unmarked.clone()),
        decided: Vec::new(),
    };
    let state_json =
        serde_json::to_string_pretty(&state).map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    atomic_file::write_atomic(&root.join(".oak/SYNC_STATE"), state_json)?;

    crate::paused_pull::forget_abort(&root.join(".oak"))?;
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
    for p in conflict_paths.iter().chain(binary_conflict_paths) {
        match unmarked.get(p) {
            Some(why) => output::info(&format!(
                "  CONFLICT: {p} ({})",
                why.describe(branch_name, parent_name)
            )),
            None => output::info(&format!("  CONFLICT (content): {p}")),
        }
    }
    output::info("");
    if !unmarked.is_empty() {
        output::info(
            "Pick a side for the files without conflict markers: 'oak conflict show' lists how",
        );
    }
    output::info("Fix the conflicts and then run 'oak pull --continue'");
    output::info("To abort the sync, run 'oak pull --abort'");

    Ok(())
}

/// What a completed `oak pull --continue` did: the branch the paused sync
/// belonged to, the parent it was synced from, and that branch's head after the sync commit — read back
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
    sync_continue_with(path, false)
}

/// [`sync_continue`]; `allow_markers` commits conflicted files even where a
/// line looks like a conflict marker (`oak pull --continue --allow-markers`).
pub fn sync_continue_with(path: &Path, allow_markers: bool) -> Result<SyncContinued> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire_during_paused_pull(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let db_path = ctx.db_path()?;
    let repo = SqliteRepository::open(&db_path)?;

    let sync_head_path = root.join(".oak/SYNC_HEAD");
    let sync_msg_path = root.join(".oak/SYNC_MSG");

    if !sync_head_path.exists() {
        return Err(OakError::NoSyncInProgress);
    }
    crate::paused_pull::ensure_can_continue(&ctx.oak_dir, root, &repo)?;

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
        _ if allow_markers => Vec::new(),
        Some(state) => {
            // Oak wrote no markers into these: such a line is the file's own.
            let unmarked = crate::unmarked_conflicts::all(root, &repo)?;
            let marked: Vec<String> = state
                .conflict_paths
                .iter()
                .filter(|path| unmarked.get(*path).is_none_or(|why| why.has_markers()))
                .cloned()
                .collect();
            merge::find_conflict_marker_delimiters_in_paths(root, &marked)?
        }
        None => merge::find_conflict_marker_delimiters(root, root, &ignore)?,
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
        output::info(
            "If those lines belong in the files, run 'oak pull --continue --allow-markers'",
        );
        return Err(OakError::MergeConflict(conflicted.len()));
    }
    crate::unmarked_conflicts::refuse_undecided(root, &repo, &branch_name, &parent_name)?;

    // Re-hash the working tree from disk (no-cache scan): the recorded sync
    // commit must reflect on-disk content and can never echo a stale
    // path-keyed stat-cache row from another branch's version of a file
    // (the foreign-blob bug). This path runs once per conflicted pull, so
    // the extra hashing is cheap.
    let mut entries =
        crate::commands::commit::scan_working_dir_no_cache(root, root, &repo, &ignore)?;
    if !cfg!(unix) {
        // The files on disk are the merge's, modes included.
        let merged = state
            .as_ref()
            .map(|state| repo.get_manifest(&Hash(state.merged_manifest_hash.clone())))
            .transpose()?
            .flatten();
        if let Some(merged) = merged {
            crate::commands::commit::carry_tracked_modes(root, &mut entries, &merged);
        }
    }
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
                return Err(merge::incomplete_manifest_error(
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
                &ConflictScope::new(root, &repo, &state.conflict_paths)?,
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

/// The paths a paused sync's conflicts cover.
struct ConflictScope<'a> {
    paths: std::collections::HashSet<&'a str>,
    /// Conflicts between a file and a folder: everything at and under these.
    folders: Vec<String>,
}

impl<'a> ConflictScope<'a> {
    fn new(root: &Path, repo: &dyn Repository, paths: &'a [String]) -> Result<Self> {
        let unmarked = crate::unmarked_conflicts::all(root, repo)?;
        Ok(ConflictScope {
            paths: paths.iter().map(String::as_str).collect(),
            folders: unmarked
                .into_iter()
                .filter(|(_, why)| *why == Unmarked::FileOrFolder)
                .map(|(path, _)| path)
                .collect(),
        })
    }

    fn in_folder(&self, path: &str) -> bool {
        self.folders
            .iter()
            .any(|at| crate::unmarked_conflicts::at_or_under(path, at))
    }

    fn contains(&self, path: &str) -> bool {
        self.paths.contains(path) || self.in_folder(path)
    }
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
    conflicts: &ConflictScope<'_>,
    branch_name: &str,
    parent_name: &str,
    branch_head: Option<&Hash>,
) -> Result<Manifest> {
    use std::collections::{HashMap, HashSet};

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
        if conflicts.in_folder(&entry.path) {
            // Added from disk below.
        } else if conflicts.contains(&entry.path) {
            if let Some(resolved) = disk.get(entry.path.as_str()) {
                entries.push((*resolved).clone());
            }
            // else: resolved by deletion — drop the entry.
        } else {
            entries.push(entry.clone());
        }
    }
    // All of a file-or-folder conflict is as it is on disk, new files too.
    entries.extend(
        scanned
            .entries
            .iter()
            .filter(|entry| conflicts.in_folder(&entry.path))
            .cloned(),
    );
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
        .within_cone(merge::active_cone(repo)?.as_ref());
    if let Some(bh) = branch_head {
        let branch_commit = repo
            .get_commit(bh)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: bh.short().to_string(),
            })?;
        // Hash comparison only: out-of-cone bytes needn't be local.
        let branch_manifest = merge::manifest_for_commit_or_unavailable_in_cone(
            repo,
            &branch_commit,
            branch_name,
            parent_name,
            merge::active_cone(repo)?.as_ref(),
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
            if on_disk.blob_hash != entry.blob_hash
                || on_disk.mode != entry.mode
                || lock.is_late(&file_path)
            {
                continue; // locally modified — reported as dirty, kept
            }
            fs::remove_file(&file_path)?;
            deleted.insert(entry.path.clone());
        }
    }
    let (respelled, cache_upserts) =
        merge::respell_dropped_paths(root, lock.oak_dir(), case_renames, &mut disk);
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
        if !conflicts.contains(&entry.path) && !disk.contains_key(entry.path.as_str()) {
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
    let lock = WorkdirLock::acquire_during_paused_pull(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let db_path = ctx.db_path()?;
    let repo = SqliteRepository::open(&db_path)?;

    let sync_head_path = root.join(".oak/SYNC_HEAD");

    if !sync_head_path.exists() {
        return Err(OakError::NoSyncInProgress);
    }
    match crate::paused_pull::how_to_abort(&ctx.oak_dir, root, &repo)? {
        crate::paused_pull::Abort::Restore => {}
        crate::paused_pull::Abort::Forget => {
            crate::paused_pull::clear(&ctx.oak_dir)?;
            output::success("Ended the paused pull; no file or commit was changed");
            return Ok(());
        }
    }

    // Not again when an abort that was stopped part-way is finished.
    if !crate::paused_pull::aborting(&ctx.oak_dir)? {
        crate::undo::before_discard(&lock, root, &repo, "oak pull --abort", None);
    }

    // The restore below undoes what the pull wrote. A side the user has taken
    // since is a change of its own where the pull had left the branch's file.
    let unmarked = crate::unmarked_conflicts::all(root, &repo).unwrap_or_default();
    let side = |side, path: &str| crate::unmarked_conflicts::side_entries(root, &repo, side, path);
    let taken: Vec<_> = unmarked
        .into_keys()
        .filter_map(|path| {
            let ours = side(TakeSide::Ours, &path).ok()?;
            let theirs = side(TakeSide::Theirs, &path).unwrap_or_default();
            Some((path, ours, theirs))
        })
        .collect();

    let sync_state_path = root.join(".oak/SYNC_STATE");
    let restore_status =
        merge::abort_recorded_merge_state(&lock, root, &repo, &sync_head_path, &sync_state_path)?;

    if restore_status != merge::AbortRestoreStatus::LeftUnchanged {
        for (path, ours, theirs) in taken {
            crate::unmarked_conflicts::write_side(&lock, root, &repo, &path, ours, &theirs)
                .map_err(|err| {
                    crate::paused_pull::abort_again(format!(
                        "`oak pull --abort` could not put back '{path}': {err}. The pull is still \
                         paused. Fix that, then run `oak pull --abort` again"
                    ))
                })?;
        }
    }

    // Last: until every file is back, the record is what lets this run again.
    crate::paused_pull::clear(&ctx.oak_dir)?;

    if restore_status == merge::AbortRestoreStatus::Restored {
        output::success("Sync aborted, working directory restored");
    } else if restore_status == merge::AbortRestoreStatus::PartiallyRestored {
        output::success(
            "Sync aborted; working directory partially restored and untracked files preserved",
        );
    } else {
        output::success("Sync aborted; working directory left unchanged");
    }

    Ok(())
}
