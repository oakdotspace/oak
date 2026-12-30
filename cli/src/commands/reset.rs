use std::collections::HashSet;
use std::io;
use std::path::Path;

use super::restore::DiscardOutcome;
use oak_core::Repository;
use oak_core::{IgnorePatterns, OakError, Result};

use crate::materialize::{apply_manifest, apply_manifest_to_discard, ApplyOpts, DeleteScope};
use crate::output;
use crate::workdir_lock::WorkdirLock;

/// Reset working directory (or a specific path) to HEAD
pub fn run(cwd: &Path, target_path: Option<&Path>, force: bool) -> Result<()> {
    run_reporting(cwd, target_path, force).map(|_| ())
}

/// [`run`], returning what was actually discarded (for the `--json` receipt).
pub fn run_reporting(
    cwd: &Path,
    target_path: Option<&Path>,
    force: bool,
) -> Result<DiscardOutcome> {
    let ctx = crate::resolve::resolve(cwd)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = ctx.work_tree.clone();
    let root = root.as_path();
    let repo = ctx.open()?;

    // Get current HEAD: prefer DB branch, fallback to legacy head
    let branch_name = repo.get_current_branch_name().ok().flatten();
    let head = if let Some(ref name) = branch_name {
        repo.get_branch_head(name)?
    } else {
        repo.get_head()?
    };

    let head = match head {
        Some(h) => h,
        None => {
            output::info("No commits yet, nothing to reset to");
            return Ok(DiscardOutcome::default());
        }
    };

    // Get the manifest for HEAD commit
    let commit = repo
        .get_commit_links(&head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;

    // One scan says what to look at and what to save.
    let mut scan = super::restore::HeadScan::new(&ctx.oak_dir, root, repo.as_ref(), &head);
    let manifest = match scan.as_mut() {
        Some(scan) => scan.take_manifest(),
        None => repo
            .get_manifest(&commit.manifest_hash)?
            .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))?,
    };
    let may_differ = |path: &str| scan.as_ref().is_none_or(|scan| scan.may_differ(path));

    let ignore = IgnorePatterns::new(root)?;

    // Normalize target path to be relative to repo root. User-supplied
    // relative paths are interpreted as cwd-relative (matching git's
    // behavior when the user is inside a subdirectory).
    let target_relative = target_path
        .map(|p| crate::pathutil::repo_relative_str(cwd, root, &p.to_string_lossy()))
        .transpose()?;

    // Find all changes that would be discarded
    let mut files_to_reset: Vec<String> = Vec::new();
    let mut files_to_delete: Vec<String> = Vec::new();

    // Build set of files in HEAD
    let head_files: HashSet<&str> = manifest.entries.iter().map(|e| e.path.as_str()).collect();

    // Helper to check if a path matches the target
    let matches_target = |file_path: &str| -> bool {
        match &target_relative {
            None => true,
            Some(target) => super::diff::path_matches(file_path, std::slice::from_ref(target)),
        }
    };

    let scope = super::restore::RestoreScope::new(repo.as_ref(), &manifest)?;
    scope.refuse_outside_cone(target_relative.as_slice(), "reset")?;
    if let (Some(typed), Some(target)) = (target_path, &target_relative) {
        if !super::restore::names_a_path(root, &manifest, target) {
            let typed = typed.to_string_lossy();
            return Err(OakError::InvalidArgument(
                if super::switch::resolve_commit_ref(repo.as_ref(), &typed).is_ok() {
                    format!("`oak reset` takes a path, not a commit: it discards uncommitted changes and never moves the branch. To get files from a commit: `oak restore -s {typed} PATH`")
                } else {
                    format!("no file or folder '{typed}' here or in HEAD")
                },
            ));
        }
    }
    // Only paths the materializer will actually write: in the sparse cone.
    let in_scope = |file_path: &str| matches_target(file_path) && scope.in_cone(file_path);
    let mut withheld_skipped: Vec<String> = Vec::new();

    // Check for modified/deleted tracked files
    let mut to_check: Vec<&oak_core::ManifestEntry> = Vec::new();
    for entry in &manifest.entries {
        if !in_scope(&entry.path) {
            continue;
        }
        if scope.is_withheld(&entry.path) {
            if !root.join(&entry.path).exists() {
                withheld_skipped.push(entry.path.clone());
            }
            continue;
        }

        if may_differ(&entry.path) {
            to_check.push(entry);
        }
    }
    let found = super::restore::differences(root, repo.as_ref(), &to_check)?;
    let mut paths_to_reset: HashSet<&str> = HashSet::new();
    for (entry, difference) in to_check.iter().zip(found) {
        if let Some(difference) = difference {
            files_to_reset.push(difference.line(&entry.path));
            paths_to_reset.insert(&entry.path);
        }
    }

    // Check for untracked files
    use super::restore::find_new_files;

    let search_dir = match &target_relative {
        Some(target) => {
            let full_target = root.join(Path::new(target));
            if full_target.is_dir() {
                full_target
            } else if full_target.is_file() {
                if !head_files.contains(target.as_str()) && scope.in_cone(target) {
                    files_to_delete.push(target.clone());
                }
                root.to_path_buf()
            } else {
                root.to_path_buf()
            }
        }
        None => root.to_path_buf(),
    };

    if target_relative.is_none()
        || search_dir != *root
        || target_relative
            .as_ref()
            .map(|t| root.join(Path::new(t)).is_dir())
            .unwrap_or(false)
    {
        let search_start = if target_relative.is_some() && search_dir != *root {
            &search_dir
        } else {
            root
        };
        find_new_files(
            search_start,
            root,
            &ignore,
            &head_files,
            &mut files_to_delete,
            &in_scope,
        )?;
    }

    // Tracked paths that ignore rules now cover are in a state reset cannot
    // clear: they're on disk, but the status scan skips them, so `oak status`
    // reports them as pending deletions no matter what reset writes. Detect
    // them through the same predicate status's warning uses, and explain —
    // never claim "already at HEAD state" while status disagrees (fb-25).
    let now_ignored: Vec<String> = manifest
        .entries
        .iter()
        .filter(|e| matches_target(&e.path) && may_differ(&e.path))
        .filter(|e| super::commit::is_tracked_path_now_ignored(&e.path, root, &ignore))
        .map(|e| e.path.clone())
        .collect();

    if files_to_reset.is_empty() && files_to_delete.is_empty() {
        scope.report_withheld(&withheld_skipped, target_relative.is_some())?;
        if !now_ignored.is_empty() {
            super::commit::explain_now_ignored_unclearable(&now_ignored, "reset");
        } else if target_relative.is_some() {
            output::info("Path is already at HEAD state, nothing to reset");
        } else {
            output::info("Working directory is clean, nothing to reset");
        }
        return Ok(DiscardOutcome::default());
    }

    // Both streams, not just stdin: the confirmation below prints the question
    // on stdout and reads the answer from stdin, so a TTY stdin with a
    // redirected or dead stdout would show nothing and still accept a "y" —
    // a blind confirmation of a destructive reset. `can_prompt` refuses that
    // shape, same as it refuses a scripted stdin.
    if !force && !output::can_prompt() {
        let count = files_to_reset.len() + files_to_delete.len();
        return Err(OakError::DirtyWorkingTree(format!(
            "refusing to discard {count} change(s) without --force when not running interactively"
        )));
    }

    output::print_line("The following changes will be discarded:\n");

    if !files_to_reset.is_empty() {
        output::print_line("Tracked files:");
        for file in &files_to_reset {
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
            output::info("Reset cancelled");
            return Ok(DiscardOutcome::default());
        }
    }

    // Files may have changed while the question above waited for its answer.
    let scanned = scan
        .filter(|_| force)
        .map(super::restore::HeadScan::into_state);
    crate::undo::before_discard(&lock, root, repo.as_ref(), "oak reset", scanned);

    // Materialize through the shared materializer, as `oak restore` does:
    // the files found to differ, and the untracked ones to delete.
    let planned = super::restore::PlannedPaths::new(&paths_to_reset, &files_to_delete);
    let is_planned = |path: &str| {
        matches_target(path)
            && (planned.contains(path) || (scope.in_cone(path) && scope.is_withheld(path)))
    };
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
                } else if target_relative.is_none() {
                    None
                } else {
                    Some(&matches_target as &dyn Fn(&str) -> bool)
                },
                delete: if files_to_delete.is_empty() {
                    DeleteScope::Nothing
                } else if planned.covers_everything() {
                    DeleteScope::Listed(&files_to_delete)
                } else {
                    DeleteScope::Untracked
                },
                clean_empty_dirs: target_relative.is_none() && !files_to_delete.is_empty(),
                missing_blobs,
                ..ApplyOpts::default()
            },
        )?;
        kept = std::mem::take(&mut report.kept);
        Ok(report)
    })?;
    crate::late_edits::kept_by_discard(&kept)?;

    if let Some(target) = target_path {
        output::success(&format!("Reset '{}'", target.display()));
    } else {
        output::success(&format!("Reset to {}", &head.to_string()[..12]));
    }

    // Even after a successful reset, now-ignored tracked paths keep showing
    // as pending deletions in `oak status` — say why, so the lingering report
    // is never a surprise. Re-evaluate with fresh ignore rules: the reset may
    // have deleted an untracked .oakignore/.gitignore, un-ignoring the paths.
    if !now_ignored.is_empty() {
        let ignore_after = IgnorePatterns::new(root)?;
        let still_ignored: Vec<String> = now_ignored
            .into_iter()
            .filter(|p| super::commit::is_tracked_path_now_ignored(p, root, &ignore_after))
            .collect();
        super::commit::explain_now_ignored_unclearable(&still_ignored, "reset");
    }

    Ok(DiscardOutcome::from_plan(&files_to_reset, &files_to_delete))
}

/// Reset working directory to fully match a specific manifest: write every
/// entry, delete untracked files, prune empty dirs, refresh the stat cache.
/// Thin wrapper over [`crate::materialize::apply_manifest`] — the single
/// shared materializer.
pub fn reset_to_manifest(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    manifest: &oak_core::Manifest,
) -> Result<()> {
    apply_manifest(lock, root, repo, manifest, ApplyOpts::default()).map(|_| ())
}
