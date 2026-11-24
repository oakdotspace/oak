use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use oak_core::{
    Hash, IgnorePatterns, Manifest, MetadataKey, OakError, Repository, Result, SparseCone,
    SqliteRepository,
};

use crate::materialize::{apply_manifest, ApplyOpts};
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
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = ctx.work_tree.clone();
    let root = root.as_path();
    let repo = ctx.open()?;

    // Resolve the source commit
    let (commit_hash, commit) = if let Some(src) = source {
        let hash = Hash::from_hex(src).map_err(|_| OakError::CommitNotFound(src.to_string()))?;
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

    let manifest = repo
        .get_manifest(&commit.manifest_hash)?
        .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))?;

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
                && repo.worktree_hash(&entry.path, &fs::read(&on_disk)?)? != entry.blob_hash;
            if !on_disk.exists() || differs {
                withheld_skipped.push(entry.path.clone());
            }
            continue;
        }

        to_check.push(entry);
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
        manifest
            .entries
            .iter()
            .filter(|e| matches_target(&e.path))
            .filter(|e| super::commit::is_tracked_path_now_ignored(&e.path, root, &ignore))
            .map(|e| e.path.clone())
            .collect()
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

    let is_planned =
        |path: &str| paths_to_restore.contains(path) || (in_scope(path) && scope.is_withheld(path));
    // Materialize through the shared materializer: writes every matching
    // entry, deletes untracked files (matching the path filter), prunes
    // empty dirs on a whole-tree restore, refreshes the stat cache. Withheld
    // content is skipped with the access note (switch's policy), never
    // reported as incomplete local data.
    super::switch::apply_skipping_withheld(repo.as_ref(), &manifest, |missing_blobs, _| {
        apply_manifest(
            &lock,
            root,
            repo.as_ref(),
            &manifest,
            ApplyOpts {
                filter: if files_to_delete.is_empty() {
                    // The files found to differ are the whole change.
                    // Deleting is different: an untracked name can be a
                    // tracked file under another spelling, which only a pass
                    // over every file can tell.
                    Some(&is_planned as &dyn Fn(&str) -> bool)
                } else if restore_all {
                    None
                } else {
                    Some(&matches_target as &dyn Fn(&str) -> bool)
                },
                clean_empty_dirs: restore_all,
                missing_blobs,
                ..ApplyOpts::default()
            },
        )
    })?;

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

    Ok(DiscardOutcome::from_plan(
        &files_to_restore,
        &files_to_delete,
    ))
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

    let cache = repo.load_stat_cache()?;
    entries
        .par_iter()
        .map(|entry| {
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
            // Compare mode too, not just content: a chmod-only change leaves
            // the blob hash identical but still differs from the source.
            // Mirror `oak status` (Manifest::diff compares mode) so restore
            // can undo a mode-only change instead of reporting the tree clean.
            if md.is_dir()
                || crate::file_permissions::current_file_mode(&path)
                    .is_some_and(|mode| mode != entry.mode)
            {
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
                    _ => repo.worktree_hash(&entry.path, &fs::read(&path)?)?,
                }
            };
            Ok((hash != entry.blob_hash).then_some(Difference::Changed))
        })
        .collect()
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

fn find_new_files(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
    head_files: &HashSet<&str>,
    new_files: &mut Vec<String>,
    matches_target: &dyn Fn(&str) -> bool,
) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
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
            find_new_files(
                &entry_path,
                root,
                ignore,
                head_files,
                new_files,
                matches_target,
            )?;
        } else {
            let relative_str = relative.to_string_lossy();
            if !head_files.contains(relative_str.as_ref()) && matches_target(&relative_str) {
                new_files.push(relative_str.into_owned());
            }
        }
    }
    Ok(())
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
                "'{target}' is outside the sparse cone ({}), so it isn't checked out and there is nothing to {command}. Widen the cone with `oak sparse add {target}` first",
                cone.prefixes().join(", ")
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
