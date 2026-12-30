use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use oak_core::{
    Hash, IgnorePatterns, Manifest, MetadataKey, OakError, Repository, Result, SparseCone,
    SqliteRepository,
};

use crate::materialize::{apply_manifest_to_discard, ApplyOpts, DeleteScope};
use crate::output;
use crate::workdir_lock::WorkdirLock;

/// Restore working directory files to their HEAD state (or a specified source)
/// What a reset/restore actually did to the working tree: the tracked paths
/// it wrote back to their committed content and the untracked paths it
/// deleted. Both empty when there was nothing to do (or the user declined).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DiscardOutcome {
    pub reverted: Vec<String>,
    pub deleted: Vec<String>,
}

impl DiscardOutcome {
    /// From the plan the materializer just applied successfully. Planned
    /// tracked entries are display rows (`  revert:  PATH`); the path follows
    /// the label.
    pub(crate) fn from_plan(tracked_rows: &[String], deleted: &[String]) -> Self {
        Self {
            reverted: tracked_rows
                .iter()
                .map(|row| {
                    let row = row.trim_start();
                    row.split_once(": ")
                        .map(|(_, path)| path.trim_start())
                        .unwrap_or(row)
                        .to_string()
                })
                .collect(),
            deleted: deleted.to_vec(),
        }
    }
}

pub fn run(
    cwd: &Path,
    paths: &[std::path::PathBuf],
    source: Option<&str>,
    force: bool,
) -> Result<()> {
    run_reporting(cwd, paths, source, force).map(|_| ())
}

/// [`run`], returning what was actually discarded (for the `--json` receipt).
pub fn run_reporting(
    cwd: &Path,
    paths: &[std::path::PathBuf],
    source: Option<&str>,
    force: bool,
) -> Result<DiscardOutcome> {
    // Literal HEAD has all the default-source semantics, including current
    // branch selection, unborn repositories, output, and ignored-path warnings.
    let source = source.filter(|src| *src != "HEAD");
    let ctx = crate::resolve::resolve(cwd)?;
    let lock = WorkdirLock::acquire_during_paused_pull(&ctx.oak_dir)?;
    let root = ctx.work_tree.clone();
    let root = root.as_path();
    let repo = ctx.open()?;

    // Resolve the source commit
    let (commit_hash, commit) = if let Some(src) = source {
        // A full hash may be a commit only the server has so far.
        let hash = match Hash::from_hex(src) {
            Ok(hash) => hash,
            Err(_) => {
                super::switch::resolve_commit_ref(repo.as_ref(), src).map_err(|e| match e {
                    OakError::InvalidHash(why) => OakError::CommitNotFound(why),
                    e => e,
                })?
            }
        };
        let have_tree = match repo.get_commit_links(&hash)? {
            Some(c) => repo.has_tree(&c.manifest_hash)?,
            None => false,
        };
        if !have_tree {
            fetch_source_commit(&ctx, &hash)?;
        }
        let c = repo
            .get_commit_links(&hash)?
            .ok_or_else(|| OakError::CommitNotFound(src.to_string()))?;
        (hash, c)
    } else {
        // Default to HEAD
        let branch_name = repo.get_current_branch_name().ok().flatten();
        let head = if let Some(ref name) = branch_name {
            repo.get_branch_head(name)?
        } else {
            repo.get_head()?
        };

        let head = match head {
            Some(h) => h,
            None => {
                output::info("No commits yet, nothing to restore from");
                return Ok(DiscardOutcome::default());
            }
        };

        let c = repo
            .get_commit_links(&head)?
            .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
        (head, c)
    };

    // Against HEAD, one scan says what to look at and what to save.
    let mut scan = match source {
        None => HeadScan::new(&ctx.oak_dir, root, repo.as_ref(), &commit_hash),
        Some(_) => None,
    };
    let manifest = match scan.as_mut() {
        Some(scan) => scan.take_manifest(),
        None => repo
            .get_manifest(&commit.manifest_hash)?
            .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))?,
    };
    let may_differ = |path: &str| scan.as_ref().is_none_or(|scan| scan.may_differ(path));

    let ignore = IgnorePatterns::new(root)?;

    // If no paths given, restore everything (like git restore .)
    let restore_all = paths.is_empty();

    // Normalize target paths to be repo-root-relative. User-supplied
    // relative paths are interpreted as cwd-relative (matching git's
    // behavior when invoked from a subdirectory of the repo).
    let target_relatives: Vec<String> = paths
        .iter()
        .map(|p| crate::pathutil::repo_relative_str(cwd, root, &p.to_string_lossy()))
        .collect::<Result<_>>()?;

    // While a pull is paused, putting a conflicted file at one side's version
    // resolves it. Any other file holds main's changes, and restoring it
    // would drop them from the merge.
    let conflicts = crate::work_state::sync_conflict_paths(root);
    if restore_all || !target_relatives.iter().all(|path| conflicts.contains(path)) {
        crate::paused_pull::refuse_if_here(&ctx.oak_dir)?;
    }
    // Any other caller was refused above, or the pull is not this branch's.
    let settles_conflicts = !conflicts.is_empty() && !restore_all;

    let matches_target = |file_path: &str| -> bool {
        if restore_all {
            return true;
        }

        for target in &target_relatives {
            if super::diff::path_matches(file_path, std::slice::from_ref(target)) {
                return true;
            }
        }
        false
    };

    let scope = RestoreScope::new(repo.as_ref(), &manifest)?;
    scope.refuse_outside_cone(&target_relatives, "restore")?;
    for (typed, target) in paths.iter().zip(&target_relatives) {
        if !names_a_path(root, &manifest, target) {
            let typed = typed.to_string_lossy();
            return Err(OakError::InvalidArgument(
                if super::switch::resolve_commit_ref(repo.as_ref(), &typed).is_ok() {
                    format!("`oak restore` takes paths; name the commit with -s: `oak restore -s {typed} PATH`")
                } else if source.is_some() {
                    format!(
                        "no file or folder '{typed}' here or in commit {}",
                        commit_hash.short()
                    )
                } else {
                    format!("no file or folder '{typed}' here or in HEAD")
                },
            ));
        }
    }
    // Only paths the materializer will actually write: in the sparse cone.
    let in_scope = |file_path: &str| matches_target(file_path) && scope.in_cone(file_path);

    // Find all changes that would be discarded
    let head_files: HashSet<&str> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
    let mut files_to_restore: Vec<String> = Vec::new();
    let mut files_to_delete: Vec<String> = Vec::new();
    let mut withheld_skipped: Vec<String> = Vec::new();

    // Check for modified/deleted tracked files
    let mut to_check: Vec<&oak_core::ManifestEntry> = Vec::new();
    for entry in &manifest.entries {
        if !in_scope(&entry.path) {
            continue;
        }
        if scope.is_withheld(&entry.path) {
            // Report it whenever restore would have changed it: the file is
            // missing, or (restoring from another commit) it holds other
            // content than the source version, which can't be fetched. A
            // silent skip there claimed "already at source state".
            let on_disk = root.join(&entry.path);
            let differs = source.is_some()
                && on_disk.is_file()
                && crate::content::hash_file(&*repo, &entry.path, &on_disk)? != entry.blob_hash;
            if !on_disk.exists() || differs {
                withheld_skipped.push(entry.path.clone());
            }
            continue;
        }

        if may_differ(&entry.path) {
            to_check.push(entry);
        }
    }
    let mut paths_to_restore: HashSet<&str> = HashSet::new();
    for (entry, difference) in to_check
        .iter()
        .zip(differences(root, repo.as_ref(), &to_check)?)
    {
        if let Some(difference) = difference {
            files_to_restore.push(difference.line(&entry.path));
            paths_to_restore.insert(&entry.path);
        }
    }

    // Check for untracked files to delete
    if restore_all {
        find_new_files(
            root,
            root,
            &ignore,
            &head_files,
            &mut files_to_delete,
            &in_scope,
        )?;
    } else {
        for target in &target_relatives {
            let full_target = root.join(Path::new(target));
            if full_target.is_dir() {
                find_new_files(
                    &full_target,
                    root,
                    &ignore,
                    &head_files,
                    &mut files_to_delete,
                    &in_scope,
                )?;
            } else if full_target.is_file()
                && !head_files.contains(target.as_str())
                && scope.in_cone(target)
            {
                files_to_delete.push(target.clone());
            }
        }
    }

    // Tracked paths that ignore rules now cover are in a state restore cannot
    // clear: they're on disk, but the status scan skips them, so `oak status`
    // reports them as pending deletions no matter what restore writes. Detect
    // them through the same predicate status's warning uses, and explain —
    // never claim "already at source state" while status disagrees (fb-25).
    // Only meaningful against HEAD: with an explicit `--source`, status isn't
    // diffing against that commit, so there's no report to reconcile.
    let now_ignored: Vec<String> = if source.is_none() {
        use rayon::prelude::*;
        let now_ignored = |e: &&oak_core::ManifestEntry| {
            may_differ(&e.path)
                && super::commit::is_tracked_path_now_ignored(&e.path, root, &ignore)
        };
        if scan.is_some() || manifest.entries.len() < LIST_FOLDERS_FROM {
            manifest
                .entries
                .iter()
                .filter(|e| matches_target(&e.path))
                .filter(now_ignored)
                .map(|e| e.path.clone())
                .collect()
        } else {
            manifest
                .entries
                .par_iter()
                .filter(|e| matches_target(&e.path))
                .filter(now_ignored)
                .map(|e| e.path.clone())
                .collect()
        }
    } else {
        Vec::new()
    };

    if files_to_restore.is_empty() && files_to_delete.is_empty() {
        scope.report_withheld(&withheld_skipped, !restore_all)?;
        if !now_ignored.is_empty() {
            super::commit::explain_now_ignored_unclearable(&now_ignored, "restore");
        } else if restore_all {
            output::info("Working directory is clean, nothing to restore");
        } else {
            output::info("Specified paths are already at source state, nothing to restore");
        }
        if settles_conflicts {
            crate::unmarked_conflicts::decide(root, &target_relatives)?;
        }
        return Ok(DiscardOutcome::default());
    }

    // Both streams, not just stdin: the confirmation below prints the question
    // on stdout and reads the answer from stdin, so a TTY stdin with a
    // redirected or dead stdout would show nothing and still accept a "y" —
    // a blind confirmation of a destructive restore. `can_prompt` refuses that
    // shape, same as it refuses a scripted stdin.
    if !force && !output::can_prompt() {
        let count = files_to_restore.len() + files_to_delete.len();
        return Err(OakError::DirtyWorkingTree(format!(
            "refusing to discard {count} change(s) without --force when not running interactively"
        )));
    }

    output::print_line("The following changes will be discarded:\n");

    if !files_to_restore.is_empty() {
        output::print_line("Tracked files:");
        for file in &files_to_restore {
            output::print_line(file);
        }
        output::print_line("");
    }

    if !files_to_delete.is_empty() {
        output::print_line("Untracked files to delete:");
        for file in &files_to_delete {
            output::print_line(&format!("  delete:  {file}"));
        }
        output::print_line("");
    }

    if !force {
        output::print_raw("Are you sure you want to discard these changes? [y/N] ");

        let mut input = String::new();
        io::stdin().read_line(&mut input)?;

        let input = input.trim().to_lowercase();
        if input != "y" && input != "yes" {
            output::info("Restore cancelled");
            return Ok(DiscardOutcome::default());
        }
    }

    // An explicit source can be any commit the server has (a mark's commit
    // behind main, say), whose blobs a clone or `oak fetch` never brought
    // down: fetch the ones this restore writes.
    if source.is_some() {
        let wanted = Manifest {
            hash: manifest.hash.clone(),
            entries: manifest
                .entries
                .iter()
                .filter(|e| matches_target(&e.path))
                .cloned()
                .collect(),
        };
        super::switch::ensure_manifest_blobs_available(
            &ctx,
            &wanted,
            &format!("commit {}", commit_hash.short()),
        )?;
    }

    // Files may have changed while the question above waited for its answer.
    let scanned = scan.filter(|_| force).map(HeadScan::into_state);
    crate::undo::before_discard(&lock, root, repo.as_ref(), "oak restore", scanned);

    let planned = PlannedPaths::new(&paths_to_restore, &files_to_delete);
    let is_planned = |path: &str| {
        matches_target(path)
            && (planned.contains(path) || (scope.in_cone(path) && scope.is_withheld(path)))
    };
    // Materialize through the shared materializer: writes every matching
    // entry, deletes untracked files (matching the path filter), prunes
    // empty dirs on a whole-tree restore, refreshes the stat cache. Withheld
    // content is skipped with the access note (switch's policy), never
    // reported as incomplete local data.
    let mut kept = Vec::new();
    super::switch::apply_skipping_withheld(repo.as_ref(), &manifest, |missing_blobs, _| {
        let mut report = apply_manifest_to_discard(
            &lock,
            root,
            repo.as_ref(),
            &manifest,
            ApplyOpts {
                filter: if planned.covers_everything() {
                    Some(&is_planned as &dyn Fn(&str) -> bool)
                } else if restore_all {
                    None
                } else {
                    Some(&matches_target as &dyn Fn(&str) -> bool)
                },
                // With no untracked file to delete, the filter keeps the
                // materializer to tracked paths, so its walk for untracked
                // files (and the empty folders their deletion leaves) could
                // find nothing to do. Two walks of the whole tree, skipped.
                delete: if files_to_delete.is_empty() {
                    DeleteScope::Nothing
                } else if planned.covers_everything() {
                    DeleteScope::Listed(&files_to_delete)
                } else {
                    DeleteScope::Untracked
                },
                clean_empty_dirs: restore_all && !files_to_delete.is_empty(),
                missing_blobs,
                ..ApplyOpts::default()
            },
        )?;
        kept = std::mem::take(&mut report.kept);
        Ok(report)
    })?;
    crate::late_edits::kept_by_discard(&kept)?;

    if source.is_some() {
        output::success(&format!("Restored to {}", &commit_hash.to_string()[..12]));
    } else if restore_all {
        output::success(&format!(
            "Restored to HEAD ({})",
            &commit_hash.to_string()[..12]
        ));
    } else {
        let path_list: Vec<String> = paths.iter().map(|p| format!("'{}'", p.display())).collect();
        output::success(&format!("Restored {}", path_list.join(", ")));
    }

    // Even after a successful restore, now-ignored tracked paths keep showing
    // as pending deletions in `oak status` — say why, so the lingering report
    // is never a surprise. Re-evaluate with fresh ignore rules: the restore
    // may have deleted an untracked .oakignore/.gitignore, un-ignoring the
    // paths.
    if !now_ignored.is_empty() {
        let ignore_after = IgnorePatterns::new(root)?;
        let still_ignored: Vec<String> = now_ignored
            .into_iter()
            .filter(|p| super::commit::is_tracked_path_now_ignored(p, root, &ignore_after))
            .collect();
        super::commit::explain_now_ignored_unclearable(&still_ignored, "restore");
    }

    if settles_conflicts {
        crate::unmarked_conflicts::decide(root, &target_relatives)?;
    }

    Ok(DiscardOutcome::from_plan(
        &files_to_restore,
        &files_to_delete,
    ))
}

/// One scan of the working tree for a discard against HEAD: what `oak undo`
/// saves, and so also which paths the discard has to look at. Everything else
/// is a file that is the one HEAD has.
pub(super) struct HeadScan {
    manifest: Manifest,
    state: crate::undo::State,
    /// Every path status shows. `state` has no tracked file that is ignored
    /// now but still HEAD's, and a discard has to mention those.
    changed: HashSet<String>,
}

impl HeadScan {
    /// `None` where the scan leaves out something a discard would change or
    /// report (withheld and unreadable files, a sparse checkout), or fails:
    /// the discard then looks for itself.
    pub(super) fn new(
        oak_dir: &Path,
        root: &Path,
        repo: &dyn Repository,
        head: &Hash,
    ) -> Option<Self> {
        if repo.get_metadata(MetadataKey::SparsePaths).ok()?.is_some() {
            return None;
        }
        let mut scan = super::commit::scan_status_noting_unreadable(repo, root).ok()?;
        if scan.head.as_ref() != Some(head)
            || !scan.unreadable.is_empty()
            || !super::restricted::restricted_paths_in_manifest(repo, &scan.head_manifest)
                .is_empty()
            || !super::known_loss::known_lost_paths_in_manifest(repo, &scan.head_manifest)
                .is_empty()
        {
            return None;
        }
        let state = crate::undo::from_scan(oak_dir, root, repo, &scan).ok()?;
        let manifest = std::mem::replace(&mut scan.head_manifest, Manifest::empty());
        let changed = scan
            .changes
            .into_iter()
            .flat_map(|change| [Some(change.path), change.old_path])
            .flatten()
            .collect();
        Some(HeadScan {
            manifest,
            state,
            changed,
        })
    }

    /// HEAD's files, which the scan has read.
    pub(super) fn take_manifest(&mut self) -> Manifest {
        std::mem::replace(&mut self.manifest, Manifest::empty())
    }

    /// Whether the tracked file `path` can be anything but HEAD's.
    pub(super) fn may_differ(&self, path: &str) -> bool {
        self.changed.contains(path)
    }

    pub(super) fn into_state(self) -> crate::undo::State {
        self.state
    }
}

/// The paths a discard has to look at again when it writes: the files found to
/// differ and the untracked ones to delete, instead of the whole tree.
///
/// An untracked name can be a tracked file under another spelling, on a file
/// system that folds case or Unicode forms. The materializer keeps such a
/// file, but only when it visits the tracked path too, so any tracked path
/// that could be one is in here as well.
pub(super) struct PlannedPaths<'a> {
    write: &'a HashSet<&'a str>,
    delete: HashSet<&'a str>,
    /// The paths to delete, in lower case.
    delete_folded: HashSet<String>,
    covers_everything: bool,
}

impl<'a> PlannedPaths<'a> {
    pub(super) fn new(write: &'a HashSet<&'a str>, delete: &'a [String]) -> Self {
        PlannedPaths {
            write,
            delete: delete.iter().map(String::as_str).collect(),
            delete_folded: delete.iter().map(|p| p.to_ascii_lowercase()).collect(),
            // Which names a non-ASCII one is the same as is the file
            // system's business: only a pass over every file tells.
            covers_everything: delete.iter().all(|path| path.is_ascii()),
        }
    }

    /// Whether nothing outside [`Self::contains`] needs a visit.
    pub(super) fn covers_everything(&self) -> bool {
        self.covers_everything
    }

    pub(super) fn contains(&self, path: &str) -> bool {
        self.write.contains(path)
            || !self.delete.is_empty()
                && (!path.is_ascii()
                    || self.delete.contains(path)
                    || self.delete_folded.contains(&path.to_ascii_lowercase()))
    }
}

/// How a tracked file on disk differs from the version being restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Difference {
    Missing,
    Changed,
}

impl Difference {
    /// The line the discard list shows for `path`.
    pub(super) fn line(self, path: &str) -> String {
        match self {
            Self::Missing => format!("  restore: {path}"),
            Self::Changed => format!("  revert:  {path}"),
        }
    }
}

/// Compare each entry with what is on disk, the way `oak status` does: a file
/// whose size and times match its stat-cache row is the content recorded
/// there, and only the others are read. A symlink is compared as itself.
pub(super) fn differences(
    root: &Path,
    repo: &dyn Repository,
    entries: &[&oak_core::ManifestEntry],
) -> Result<Vec<Option<Difference>>> {
    use rayon::prelude::*;

    // A few files are quicker to stat one by one than to list their folders.
    if entries.len() < LIST_FOLDERS_FROM {
        let cache = repo.load_stat_cache()?;
        return entries
            .par_iter()
            .map(|entry| lstat_difference(root, repo, &cache, entry))
            .collect();
    }
    differences_by_folder(root, repo, entries)
}

/// [`differences`] for many paths.
fn differences_by_folder(
    root: &Path,
    repo: &dyn Repository,
    entries: &[&oak_core::ManifestEntry],
) -> Result<Vec<Option<Difference>>> {
    use rayon::prelude::*;
    use std::collections::HashMap;

    // One listing per folder instead of one lstat per file: on macOS a
    // listing carries every file's size, times and mode (see `dir_listing`),
    // the way the status scan reads the tree. Anything the listing doesn't
    // settle (a name it doesn't show as spelled, a symlink, a listing without
    // metadata) is looked at on its own, as before.
    let mut by_dir: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let dir = entry.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        by_dir.entry(dir).or_default().push(index);
    }
    let by_dir: Vec<(&str, Vec<usize>)> = by_dir.into_iter().collect();
    // The folders are read while the stat cache loads.
    let (listings, cache) = std::thread::scope(|scope| {
        let cache = scope.spawn(|| repo.load_stat_cache());
        let listings: Vec<Option<Vec<crate::dir_listing::Entry>>> = by_dir
            .par_iter()
            .map(|(dir, _)| crate::dir_listing::list(&root.join(dir)).ok())
            .collect();
        let cache = cache
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (listings, cache)
    });
    let cache = cache?;
    let found: Vec<Vec<(usize, Option<Difference>)>> = by_dir
        .par_iter()
        .zip(listings)
        .map(|((_, indices), listing)| {
            let listed: HashMap<&std::ffi::OsStr, &crate::dir_listing::Entry> = listing
                .iter()
                .flatten()
                .map(|item| (item.name.as_os_str(), item))
                .collect();
            indices
                .par_iter()
                .with_min_len(64)
                .map(|&index| {
                    let entry = entries[index];
                    let name = entry.path.rsplit('/').next().unwrap_or(&entry.path);
                    let listed = listed.get(std::ffi::OsStr::new(name)).copied();
                    let difference = match listed {
                        Some(item) if item.kind == crate::dir_listing::EntryKind::Directory => {
                            Some(Difference::Changed)
                        }
                        Some(crate::dir_listing::Entry {
                            kind: crate::dir_listing::EntryKind::File,
                            stat: Some(stat),
                            ..
                        }) => listed_difference(root, repo, &cache, entry, stat)?,
                        _ => lstat_difference(root, repo, &cache, entry)?,
                    };
                    Ok((index, difference))
                })
                .collect::<Result<Vec<_>>>()
        })
        .collect::<Result<_>>()?;
    let mut out = vec![None; entries.len()];
    for (index, difference) in found.into_iter().flatten() {
        out[index] = difference;
    }
    Ok(out)
}

/// From how many paths [`differences`] reads whole folders.
const LIST_FOLDERS_FROM: usize = 2048;

type StatCacheRows = std::collections::HashMap<String, oak_core::StatCacheEntry>;

/// [`differences`] for a regular file whose folder listing gave its
/// metadata.
fn listed_difference(
    root: &Path,
    repo: &dyn Repository,
    cache: &StatCacheRows,
    entry: &oak_core::ManifestEntry,
    stat: &crate::dir_listing::FileStat,
) -> Result<Option<Difference>> {
    #[cfg(unix)]
    let mode = Some(if stat.executable {
        oak_core::FileMode::Executable
    } else {
        oak_core::FileMode::Regular
    });
    #[cfg(not(unix))]
    let mode: Option<oak_core::FileMode> = None;
    if mode.is_some_and(|mode| mode != entry.mode) {
        return Ok(Some(Difference::Changed));
    }
    let hash = match cache.get(&entry.path) {
        Some(row)
            if stat.mtime_ns == Some(row.mtime_ns)
                && stat.ctime_ns == row.ctime_ns
                && stat.size == row.size =>
        {
            row.blob_hash.clone()
        }
        _ => crate::content::hash_file(repo, &entry.path, &root.join(&entry.path))?,
    };
    Ok((hash != entry.blob_hash).then_some(Difference::Changed))
}

/// [`differences`] for one file, from its own lstat.
fn lstat_difference(
    root: &Path,
    repo: &dyn Repository,
    cache: &StatCacheRows,
    entry: &oak_core::ManifestEntry,
) -> Result<Option<Difference>> {
    let path = root.join(&entry.path);
    let md = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Some(Difference::Missing));
        }
        Err(e) => return Err(e.into()),
    };
    // Compare mode too, not just content: a chmod-only change leaves the blob
    // hash identical but still differs from the source. Mirror `oak status`
    // (Manifest::diff compares mode) so restore can undo a mode-only change
    // instead of reporting the tree clean. The mode comes from the lstat
    // above.
    if md.is_dir() || mode_of(&md).is_some_and(|mode| mode != entry.mode) {
        return Ok(Some(Difference::Changed));
    }
    let hash = if md.file_type().is_symlink() {
        repo.worktree_hash(&entry.path, &super::commit::symlink_target_bytes(&path)?)?
    } else {
        let (size, mtime_ns, ctime_ns) = super::commit::file_stat_for_cache(&md);
        match cache.get(&entry.path) {
            Some(row)
                if mtime_ns == Some(row.mtime_ns)
                    && ctime_ns == row.ctime_ns
                    && size == row.size =>
            {
                row.blob_hash.clone()
            }
            _ => crate::content::hash_file(repo, &entry.path, &path)?,
        }
    };
    Ok((hash != entry.blob_hash).then_some(Difference::Changed))
}

/// Bring `hash` and its tree down from the remote when `--source` names a
/// commit that isn't fully local. `oak fetch` stores main's history but only
/// the head's tree, so a commit behind main (what `oak mark follow` restores
/// when main has moved past the mark) has no manifest until this runs. With
/// no remote configured there is nothing to ask, and the caller reports the
/// commit or manifest as missing.
fn fetch_source_commit(ctx: &crate::resolve::RepoContext, hash: &Hash) -> Result<()> {
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let Some(remote) = repo
        .get_metadata(MetadataKey::RemoteUrl)?
        .map(|r| r.trim_end_matches('/').to_string())
        .filter(|r| !r.is_empty())
    else {
        return Ok(());
    };
    let (owner, repo_name) = super::read_repo_identity(&repo)?;
    let api_key = super::credentials::effective_token_for_repository(&remote, &repo);
    output::info(&format!("Fetching commit {} from {remote}…", hash.short()));
    let rt = tokio::runtime::Runtime::new().map_err(|e| OakError::Http(e.to_string()))?;
    rt.block_on(super::blob_fetch::ensure_commits_local(
        &repo,
        &remote,
        &owner,
        &repo_name,
        api_key.as_deref(),
        std::slice::from_ref(hash),
    ))
    .map_err(|e| match e {
        OakError::CommitNotFound(_) | OakError::ManifestNotFound(_) => e,
        e => OakError::Server(format!(
            "commit {} isn't local and could not be fetched from {remote}: {e}",
            hash.short()
        )),
    })
}

/// Whether `target`, relative to the repository root, is on disk or in
/// `manifest`. A tracked file deleted from disk still counts.
pub(super) fn names_a_path(root: &Path, manifest: &Manifest, target: &str) -> bool {
    let target = [target.to_string()];
    root.join(&target[0]).symlink_metadata().is_ok()
        || manifest
            .entries
            .iter()
            .any(|entry| super::diff::path_matches(&entry.path, &target))
}

pub(super) fn find_new_files(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
    head_files: &HashSet<&str>,
    new_files: &mut Vec<String>,
    matches_target: &(dyn Fn(&str) -> bool + Sync),
) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut found = new_files_below(dir, root, ignore, head_files, matches_target)?;
    // Sibling folders are listed in parallel; report in path order.
    found.sort_unstable();
    new_files.extend(found);
    Ok(())
}

/// The untracked files under `dir`, in no particular order. Sibling folders
/// are read in parallel: on a large tree this walk was most of a restore.
fn new_files_below(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
    head_files: &HashSet<&str>,
    matches_target: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Vec<String>> {
    use rayon::prelude::*;

    let mut new_files = Vec::new();
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        let relative = entry_path.strip_prefix(root).unwrap();

        // Classify without following symlinks: a symlink to a directory
        // (even one outside the repo) is a single untracked entry, never a
        // directory to recurse into — descending through it would list (and
        // later delete) the *target's* contents.
        let file_type = entry.file_type()?;
        let is_real_dir = file_type.is_dir();
        if ignore.is_ignored(relative, is_real_dir) {
            continue;
        }

        if is_real_dir {
            subdirs.push(entry_path);
        } else {
            let relative_str = crate::pathutil::tree_path_lossy(relative);
            if !head_files.contains(relative_str.as_ref()) && matches_target(&relative_str) {
                new_files.push(relative_str.into_owned());
            }
        }
    }
    let nested: Vec<Vec<String>> = subdirs
        .par_iter()
        .map(|subdir| new_files_below(subdir, root, ignore, head_files, matches_target))
        .collect::<Result<_>>()?;
    new_files.extend(nested.into_iter().flatten());
    Ok(new_files)
}

/// A file's mode from its lstat, as the working-dir walk (and thus `oak
/// status`) sees it: a symlink is a symlink, otherwise the execute bits decide.
#[cfg(unix)]
pub(crate) fn mode_of(md: &fs::Metadata) -> Option<oak_core::FileMode> {
    use std::os::unix::fs::PermissionsExt;
    Some(if md.file_type().is_symlink() {
        oak_core::FileMode::Symlink
    } else if md.permissions().mode() & 0o111 != 0 {
        oak_core::FileMode::Executable
    } else {
        oak_core::FileMode::Regular
    })
}

/// Mode isn't represented in non-Unix working trees, so nothing is ever
/// reported as a mode change there.
#[cfg(not(unix))]
pub(crate) fn mode_of(_md: &fs::Metadata) -> Option<oak_core::FileMode> {
    None
}

/// What `oak restore` / `oak reset` may touch: the active sparse cone (the
/// materializer never writes outside it, so listing out-of-cone paths would
/// promise changes that never happen) minus withheld content — paths whose
/// bytes the server withholds under path permissions, or that were declared
/// lost, and that aren't stored locally. Those can't be restored; they are
/// skipped with the access note instead of failing as "incomplete data".
pub(crate) struct RestoreScope {
    cone: Option<SparseCone>,
    withheld: HashSet<String>,
    restricted: bool,
}

impl RestoreScope {
    pub(crate) fn new(repo: &dyn Repository, manifest: &Manifest) -> Result<Self> {
        let cone =
            SparseCone::from_metadata(repo.get_metadata(MetadataKey::SparsePaths)?.as_deref());
        let restricted_paths: HashSet<String> =
            super::restricted::restricted_paths_in_manifest(repo, manifest)
                .into_iter()
                .collect();
        let lost_paths: HashSet<String> =
            super::known_loss::known_lost_paths_in_manifest(repo, manifest)
                .into_iter()
                .collect();
        let mut withheld = HashSet::new();
        let mut restricted = false;
        for entry in &manifest.entries {
            let is_restricted = restricted_paths.contains(&entry.path);
            if !(is_restricted || lost_paths.contains(&entry.path))
                || repo.has_blob(&entry.blob_hash)?
            {
                continue;
            }
            restricted |= is_restricted;
            withheld.insert(entry.path.clone());
        }
        Ok(RestoreScope {
            cone,
            withheld,
            restricted,
        })
    }

    /// Inside the sparse cone (always true for a full checkout).
    pub(crate) fn in_cone(&self, path: &str) -> bool {
        self.cone.as_ref().is_none_or(|c| c.covers(path))
    }

    /// Content for `path` is withheld and can't be restored.
    pub(crate) fn is_withheld(&self, path: &str) -> bool {
        self.withheld.contains(path)
    }

    /// Refuse an explicit target that lies wholly outside the sparse cone:
    /// nothing there is checked out, so there is nothing to restore.
    pub(crate) fn refuse_outside_cone(&self, targets: &[String], command: &str) -> Result<()> {
        let Some(cone) = &self.cone else {
            return Ok(());
        };
        match targets.iter().find(|t| !cone.intersects(t)) {
            Some(target) => Err(OakError::InvalidArgument(format!(
                "'{target}' is outside the sparse cone ({}), so it isn't checked out and there is nothing to {command}. Widen the cone with `oak sparse add {}` first",
                cone.prefixes().join(", "),
                crate::output::shell_quote(target)
            ))),
            None => Ok(()),
        }
    }

    /// Report the targeted withheld paths that were skipped. With
    /// `nothing_else` (explicit paths that are all withheld) this is the
    /// command's error rather than a warning.
    pub(crate) fn report_withheld(&self, skipped: &[String], nothing_else: bool) -> Result<()> {
        if skipped.is_empty() {
            return Ok(());
        }
        let summary = if self.restricted {
            super::restricted::withheld_summary(skipped.len())
        } else {
            super::known_loss::warning(skipped.len())
        };
        if nothing_else {
            let detail = format!("{summary}: {}", skipped.join(", "));
            return Err(if self.restricted {
                OakError::RestrictedContent(detail)
            } else {
                OakError::InvalidArgument(detail)
            });
        }
        output::warning(&summary);
        for path in skipped {
            output::warning(&format!("  - {path}"));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A discard looks again at what differs, what it deletes, and any tracked
    /// file an untracked name could be another spelling of.
    #[test]
    fn planned_paths_hold_every_path_a_discard_can_touch() {
        let write = HashSet::from(["edited.txt"]);
        let nothing = PlannedPaths::new(&write, &[]);
        assert!(nothing.covers_everything());
        assert!(nothing.contains("edited.txt"));
        assert!(!nothing.contains("same.txt"));
        assert!(!nothing.contains("caf\u{e9}.txt"));

        let delete = ["Dir/Case.txt".to_string()];
        let some = PlannedPaths::new(&write, &delete);
        assert!(some.covers_everything());
        for path in [
            "edited.txt",
            "Dir/Case.txt",
            "dir/case.txt",
            "caf\u{e9}.txt",
        ] {
            assert!(some.contains(path), "{path}");
        }
        assert!(!some.contains("same.txt"));

        let delete = ["caf\u{e9}.txt".to_string()];
        assert!(!PlannedPaths::new(&write, &delete).covers_everything());
    }

    /// A tracked file whose name on disk is spelled otherwise survives a
    /// discard that has something else to write and something to delete.
    #[test]
    fn a_discard_keeps_a_tracked_file_under_another_spelling() {
        for reset in [false, true] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path();
            crate::commands::init::run(root, false).unwrap();
            fs::write(root.join("case.txt"), "tracked").unwrap();
            fs::write(root.join("edited.txt"), "before").unwrap();
            crate::commands::commit::run(root).unwrap();
            fs::rename(root.join("case.txt"), root.join("Case.txt")).unwrap();
            fs::write(root.join("edited.txt"), "after").unwrap();
            fs::write(root.join("new.txt"), "new").unwrap();
            if reset {
                crate::commands::reset::run(root, None, true).unwrap();
            } else {
                run(root, &[], None, true).unwrap();
            }
            assert_eq!(
                fs::read_to_string(root.join("case.txt")).unwrap(),
                "tracked"
            );
            assert_eq!(
                fs::read_to_string(root.join("edited.txt")).unwrap(),
                "before"
            );
            assert!(!root.join("new.txt").exists());
        }
    }

    /// A discard against HEAD reads the working tree once, for what it
    /// overwrites and for what `oak undo` saves, and still finds every kind of
    /// change.
    #[test]
    fn a_forced_discard_scans_the_working_tree_once() {
        for reset in [false, true] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path();
            let write = |path: &str, text: &str| {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            };
            crate::commands::init::run(root, false).unwrap();
            for path in [
                "same.txt",
                "edited.txt",
                "gone/a.txt",
                "script.sh",
                "ignored.log",
            ] {
                write(path, path);
            }
            std::os::unix::fs::symlink("same.txt", root.join("link")).unwrap();
            crate::commands::commit::run(root).unwrap();

            write("edited.txt", "after");
            fs::remove_dir_all(root.join("gone")).unwrap();
            fs::set_permissions(root.join("script.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::remove_file(root.join("link")).unwrap();
            std::os::unix::fs::symlink("edited.txt", root.join("link")).unwrap();
            write("new/deep/a.txt", "new");
            write("new/kept.tmp", "mine");
            write(".oakignore", "*.log\n*.tmp\n");
            write("ignored.log", "edited and ignored");

            crate::undo::OWN_SCANS.with(|scans| scans.set(0));
            if reset {
                crate::commands::reset::run(root, None, true).unwrap();
            } else {
                run(root, &[], None, true).unwrap();
            }
            assert_eq!(crate::undo::OWN_SCANS.with(|scans| scans.get()), 0);

            for path in ["same.txt", "edited.txt", "gone/a.txt", "script.sh"] {
                assert_eq!(fs::read_to_string(root.join(path)).unwrap(), path);
            }
            let mode = fs::metadata(root.join("script.sh")).unwrap().permissions();
            assert_eq!(mode.mode() & 0o111, 0);
            assert_eq!(
                fs::read_link(root.join("link")).unwrap(),
                Path::new("same.txt")
            );
            assert!(!root.join("new/deep").exists());
            assert_eq!(
                fs::read_to_string(root.join("new/kept.tmp")).unwrap(),
                "mine"
            );
        }
    }

    /// A tracked file replaced by a folder with something in it: neither
    /// command writes over the folder, and nothing is lost.
    #[test]
    fn a_discard_refuses_to_replace_a_folder_that_holds_files() {
        for reset in [false, true] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path();
            crate::commands::init::run(root, false).unwrap();
            fs::write(root.join("folder"), "tracked").unwrap();
            fs::write(root.join("other.txt"), "before").unwrap();
            crate::commands::commit::run(root).unwrap();
            fs::remove_file(root.join("folder")).unwrap();
            fs::create_dir(root.join("folder")).unwrap();
            fs::write(root.join("folder/new.txt"), "new").unwrap();
            fs::write(root.join("other.txt"), "after").unwrap();
            let refused = if reset {
                crate::commands::reset::run(root, None, true).err()
            } else {
                run(root, &[], None, true).err()
            };
            assert!(
                matches!(refused, Some(OakError::DirtyWorkingTree(_))),
                "{refused:?}"
            );
            let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
            assert_eq!(read("folder/new.txt"), "new");
            assert_eq!(read("other.txt"), "after");
        }
    }

    /// Status shows a moved file as one change with two paths; a discard has
    /// to put the old one back and delete the new one.
    #[test]
    fn a_discard_undoes_an_uncommitted_move() {
        for reset in [false, true] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path();
            crate::commands::init::run(root, false).unwrap();
            let text = "a line of text\n".repeat(20);
            fs::create_dir(root.join("old")).unwrap();
            fs::write(root.join("old/file.txt"), &text).unwrap();
            fs::write(root.join("other.txt"), "other").unwrap();
            crate::commands::commit::run(root).unwrap();
            fs::create_dir(root.join("new")).unwrap();
            fs::rename(root.join("old/file.txt"), root.join("new/name.txt")).unwrap();
            if reset {
                crate::commands::reset::run(root, None, true).unwrap();
            } else {
                run(root, &[], None, true).unwrap();
            }
            assert_eq!(fs::read_to_string(root.join("old/file.txt")).unwrap(), text);
            assert!(!root.join("new").exists());
            let repo = crate::resolve::resolve(root).unwrap().open().unwrap();
            let left = super::super::commit::scan_status(repo.as_ref(), root).unwrap();
            assert!(left.changes.is_empty());
        }
    }

    /// Reading a folder listing gives the same answer as one lstat per file,
    /// for every state a tracked path can be in.
    #[test]
    fn listed_differences_match_per_file_lstat() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir(root.join(".oak")).unwrap();
        let repo = SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
        let entry = |path: &str, bytes: &[u8], mode: oak_core::FileMode| oak_core::ManifestEntry {
            path: path.to_string(),
            blob_hash: repo.worktree_hash(path, bytes).unwrap(),
            mode,
        };
        let regular = oak_core::FileMode::Regular;
        fs::create_dir_all(root.join("dir/deeper")).unwrap();
        fs::create_dir(root.join("replaced")).unwrap();
        fs::write(root.join("same.txt"), "same").unwrap();
        fs::write(root.join("dir/edited.txt"), "edited").unwrap();
        fs::write(root.join("dir/deeper/same.txt"), "deep").unwrap();
        fs::write(root.join("dir/chmod.sh"), "run").unwrap();
        fs::set_permissions(root.join("dir/chmod.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("dir/exec.sh"), "run").unwrap();
        fs::set_permissions(root.join("dir/exec.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("lower.txt"), "case").unwrap();
        std::os::unix::fs::symlink("same.txt", root.join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", root.join("moved-link")).unwrap();
        fs::write(root.join("not-a-dir"), "file").unwrap();

        let entries = vec![
            entry("same.txt", b"same", regular),
            entry("dir/edited.txt", b"original", regular),
            entry("dir/deeper/same.txt", b"deep", regular),
            entry("dir/chmod.sh", b"run", regular),
            entry("dir/exec.sh", b"run", oak_core::FileMode::Executable),
            entry("dir/missing.txt", b"gone", regular),
            entry("gone/inside.txt", b"gone", regular),
            entry("not-a-dir/inside.txt", b"x", regular),
            entry("replaced", b"was a file", regular),
            // Another spelling of a file that is on disk: the listing doesn't
            // show it, so it is looked up on its own.
            entry("LOWER.txt", b"case", regular),
            entry("link", b"same.txt", oak_core::FileMode::Symlink),
            entry("moved-link", b"there", oak_core::FileMode::Symlink),
        ];
        let refs: Vec<&oak_core::ManifestEntry> = entries.iter().collect();
        let listed = differences_by_folder(root, &repo, &refs).unwrap();
        assert_eq!(differences(root, &repo, &refs).unwrap(), listed);
        let cache = repo.load_stat_cache().unwrap();
        let one_by_one: Vec<Option<Difference>> = refs
            .iter()
            .map(|entry| lstat_difference(root, &repo, &cache, entry).unwrap())
            .collect();
        assert_eq!(listed, one_by_one);
        let changed = Some(Difference::Changed);
        let missing = Some(Difference::Missing);
        assert_eq!(
            listed[..9],
            [None, changed, None, changed, None, missing, missing, missing, changed]
        );
        assert_eq!(listed[10..], [None, changed]);

        // A stat-cache row whose size and times match is trusted the same
        // way by both: here it names other content, so the file differs.
        let md = fs::symlink_metadata(root.join("same.txt")).unwrap();
        let (size, mtime_ns, ctime_ns) = super::super::commit::file_stat_for_cache(&md);
        let row = oak_core::StatCacheEntry {
            mtime_ns: mtime_ns.unwrap(),
            ctime_ns,
            size,
            blob_hash: repo.worktree_hash("same.txt", b"other").unwrap(),
        };
        // A row is only trusted once the file system's clock is past the file.
        while repo.stat_cache_clock().unwrap() <= row.mtime_ns.max(ctime_ns) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        repo.update_stat_cache(&[("same.txt".to_string(), row)], &[])
            .unwrap();
        let cache = repo.load_stat_cache().unwrap();
        assert_eq!(
            differences_by_folder(root, &repo, &refs[..1]).unwrap(),
            [changed]
        );
        assert_eq!(
            lstat_difference(root, &repo, &cache, refs[0]).unwrap(),
            changed
        );
    }
}
