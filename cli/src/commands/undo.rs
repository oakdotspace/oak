//! `oak undo`: put the files back to how they were at a save (see
//! [`crate::undo`]). Commits stay: files from before one come back as
//! uncommitted changes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use oak_core::{Hash, IgnorePatterns, Manifest, OakError, Repository, Result};

use super::switch::{self, WorktreePolicy};
use crate::materialize::{self, ApplyOpts, DeleteScope};
use crate::output;
use crate::resolve::RepoContext;
use crate::undo::{self, Becomes, Compare, Save, SavedFile, State};
use crate::workdir_lock::WorkdirLock;

/// A hook runs beside whatever else the agent does.
const SAVE_WAIT: Duration = Duration::from_secs(5);

/// [`SaveSummary::before`] of a save no command made for itself.
const BY_REQUEST: &str = "oak undo --save";

/// What an undo did.
#[derive(Debug, Default)]
pub struct Undone {
    /// The save it went back to. `None`: there was nothing to go back to.
    pub to: Option<SaveSummary>,
    /// The save that holds how things were before it.
    pub from: Option<u64>,
    pub branch: Option<String>,
    pub restored: Vec<String>,
    pub deleted: Vec<String>,
    /// Paths the save couldn't hold, left as they are.
    pub left_alone: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SaveSummary {
    pub id: u64,
    pub at: chrono::DateTime<chrono::Utc>,
    pub before: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub changed_files: usize,
}

impl From<&Save> for SaveSummary {
    fn from(save: &Save) -> Self {
        SaveSummary {
            id: save.id,
            at: save.at,
            before: save.before.clone(),
            branch: save.state.branch.clone(),
            head: save.state.head.as_ref().map(Hash::to_string),
            changed_files: save.state.files.len(),
        }
    }
}

impl SaveSummary {
    /// "before `oak reset`".
    pub fn made(&self) -> String {
        let word = if self.before == BY_REQUEST {
            "by"
        } else {
            "before"
        };
        format!("{word} `{}`", self.before)
    }
}

/// `oak undo --list`, newest first.
pub fn list(cwd: &Path) -> Result<Vec<SaveSummary>> {
    let ctx = crate::resolve::resolve(cwd)?;
    // One deleted while this reads is no longer a save.
    Ok(undo::ids(&ctx.oak_dir)?
        .into_iter()
        .filter_map(|id| undo::load(&ctx.oak_dir, id).ok())
        .map(|save| SaveSummary::from(&save))
        .collect())
}

pub fn print_list(saves: &[SaveSummary]) {
    if saves.is_empty() {
        output::info("Nothing saved");
        return;
    }
    for save in saves {
        let place = match (&save.branch, &save.head) {
            (Some(branch), _) => branch.clone(),
            (None, Some(head)) => head[..12.min(head.len())].to_string(),
            (None, None) => String::new(),
        };
        let files = match save.changed_files {
            0 => "no changes".to_string(),
            1 => "1 changed file".to_string(),
            n => format!("{n} changed files"),
        };
        output::print_line(&format!(
            "{:>4}  {:<18} {}, on {place}, {files}",
            save.id,
            super::repo::format_time_ago(save.at),
            save.made(),
        ));
    }
}

/// `oak undo --save`. The new save's id, or `None` when the newest one
/// already holds this state.
pub fn save(cwd: &Path) -> Result<Option<u64>> {
    let ctx = crate::resolve::resolve(cwd)?;
    let lock = WorkdirLock::acquire_during_paused_pull_wait(&ctx.oak_dir, SAVE_WAIT)?;
    let repo = ctx.open()?;
    let state = undo::current(&ctx.oak_dir, &ctx.work_tree, repo.as_ref())?;
    let saved = undo::store(&lock, &ctx.work_tree, state, BY_REQUEST, None)?;
    if let Some(save) = &saved {
        undo::warn_left_out(&save.state);
    }
    Ok(saved.map(|save| save.id))
}

/// `oak undo --clear`: delete every save. Returns how many there were.
pub fn clear(cwd: &Path) -> Result<usize> {
    let ctx = crate::resolve::resolve(cwd)?;
    let lock = WorkdirLock::acquire_during_paused_pull(&ctx.oak_dir)?;
    undo::clear(&lock)
}

/// `oak undo [PATHS] [--to SAVE]`.
pub fn run(cwd: &Path, paths: &[PathBuf], to: Option<u64>) -> Result<Undone> {
    let ctx = crate::resolve::resolve(cwd)?;
    let root = ctx.work_tree.as_path();
    let oak_dir = ctx.oak_dir.as_path();
    let targets: Vec<String> = paths
        .iter()
        .map(|p| crate::pathutil::repo_relative_str(cwd, root, &p.to_string_lossy()))
        .collect::<Result<_>>()?;
    let matches = |path: &str| targets.is_empty() || super::diff::path_matches(path, &targets);
    let whole = targets.is_empty();

    let mut lock = WorkdirLock::acquire_during_paused_pull(oak_dir)?;
    if crate::paused_pull::aborting(oak_dir)? {
        crate::paused_pull::refuse_if_here(oak_dir)?;
    }
    let mut repo = ctx.open()?;
    let mut now = undo::current(oak_dir, root, repo.as_ref())?;
    let Some(save) = pick(oak_dir, repo.as_ref(), &now, to, whole, &matches)? else {
        output::info(match (to, whole) {
            (Some(_), _) => "Already as they were in that save",
            (None, true) => "Nothing to undo",
            (None, false) => "No save has these paths any different",
        });
        return Ok(Undone::default());
    };
    let target = &save.state;
    let elsewhere = whole && !now.same_place(target);
    refuse_what_cannot_be_undone(oak_dir, repo.as_ref(), &now, &save, whole, elsewhere)?;

    // Everything an undo changes is saved first, so it can be undone too.
    let from = undo::store(&lock, root, now.clone(), "oak undo", Some(save.id))?;
    let from_id = from.as_ref().map(|from| from.id);
    if elsewhere {
        if let Some((path, why)) = from.iter().flat_map(|f| f.state.left_out()).next() {
            return Err(OakError::InvalidArgument(format!(
                "undo would leave this branch, and '{path}' can't be saved first ({why}). Commit \
                 it or move it away, then try again"
            )));
        }
        // The switch takes the lock itself, and saves again if anything
        // changed in between.
        drop(repo);
        drop(lock);
        let detached = target.head.as_ref().map(Hash::to_string);
        let name = target.branch.clone().or_else(|| detached.clone());
        switch::run_with_policy(
            root,
            name.as_deref(),
            target.branch.is_none(),
            WorktreePolicy::Discard,
        )?;
        lock = WorkdirLock::acquire_during_paused_pull(oak_dir)?;
        repo = ctx.open()?;
        now = undo::current(oak_dir, root, repo.as_ref())?;
        if !now.same_place(target) {
            return Err(OakError::RepoLocked);
        }
    } else if let Some(from) = from {
        // What that save had to leave out, this may not touch.
        now = from.state;
    }

    let mut compare = Compare::new(repo.as_ref());
    let changes = compare.changes(&now, target, &matches)?;
    refuse_unsaved_in_the_way(root, &now, &compare, &changes)?;
    let kept = put_back(&ctx, &lock, repo.as_ref(), &save, &changes)?;
    if whole && now.paused_pull != target.paused_pull {
        undo::restore_paused_pull(oak_dir, target)?;
    }
    crate::late_edits::warn_kept(&kept);

    let (deleted, restored) = changes
        .into_iter()
        .filter(|(path, _)| !kept.contains(path))
        .partition::<Vec<_>, _>(|(_, becomes)| *becomes == Becomes::Absent);
    let left_alone: BTreeSet<String> = target
        .left_out()
        .chain(now.left_out())
        .filter(|(path, _)| matches(path))
        .map(|(path, _)| path.to_string())
        .collect();
    Ok(Undone {
        to: Some(SaveSummary::from(&save)),
        from: from_id,
        branch: now.branch,
        restored: restored.into_iter().map(|(path, _)| path).collect(),
        deleted: deleted.into_iter().map(|(path, _)| path).collect(),
        left_alone: left_alone.into_iter().collect(),
    })
}

/// The save to go back to: the one asked for, or the newest that differs from
/// how things are now. After an undo, the search goes on from the save that
/// one went back to.
fn pick(
    oak_dir: &Path,
    repo: &dyn Repository,
    now: &State,
    to: Option<u64>,
    whole: bool,
    matches: &dyn Fn(&str) -> bool,
) -> Result<Option<Save>> {
    let mut compare = Compare::new(repo);
    let mut differs = |save: &Save| -> Result<bool> {
        if whole && (!now.same_place(&save.state) || now.paused_pull != save.state.paused_pull) {
            return Ok(true);
        }
        Ok(!compare.changes(now, &save.state, matches)?.is_empty())
    };
    if let Some(id) = to {
        let save = undo::load(oak_dir, id)?;
        return Ok(differs(&save)?.then_some(save));
    }
    let mut start = u64::MAX;
    for id in undo::ids(oak_dir)? {
        if id > start {
            continue;
        }
        let save = undo::load(oak_dir, id)?;
        if start == u64::MAX {
            start = save.undo_to.unwrap_or(id);
            if start < id {
                continue;
            }
        }
        if differs(&save)? {
            return Ok(Some(save));
        }
    }
    Ok(None)
}

fn refuse_what_cannot_be_undone(
    oak_dir: &Path,
    repo: &dyn Repository,
    now: &State,
    save: &Save,
    whole: bool,
    elsewhere: bool,
) -> Result<()> {
    let target = &save.state;
    let id = save.id;
    let files_only = format!("`oak undo --to {id} PATH` takes files from it");
    if !now.paused_pull.is_empty() && (elsewhere || (!whole && target.paused_pull.is_empty())) {
        // The files on disk are a merge's; half of another state would be
        // committed as part of it.
        crate::paused_pull::refuse_if_here(oak_dir)?;
    }
    if !whole {
        return Ok(());
    }
    if let (true, Some(branch)) = (elsewhere, &target.branch) {
        if repo.get_branch(branch)?.is_none() {
            return Err(OakError::InvalidArgument(format!(
                "save {id} was made on branch '{branch}', which is gone. {files_only}"
            )));
        }
    }
    if now.sparse != target.sparse {
        return Err(OakError::InvalidArgument(format!(
            "save {id} was made when this checkout held other folders (`oak sparse`). {files_only}"
        )));
    }
    if !target.paused_pull.is_empty() {
        let head = match &target.branch {
            Some(branch) => repo.get_branch_head(branch)?,
            None => target.head.clone(),
        };
        if head != target.head {
            return Err(OakError::InvalidArgument(format!(
                "save {id} was made during a pull, and the branch has other commits since. \
                 {files_only}"
            )));
        }
    }
    Ok(())
}

/// Make the changes on disk. Returns the paths left alone because another
/// program saved them while this ran.
fn put_back(
    ctx: &RepoContext,
    lock: &WorkdirLock,
    repo: &dyn Repository,
    save: &Save,
    changes: &BTreeMap<String, Becomes>,
) -> Result<Vec<String>> {
    let root = ctx.work_tree.as_path();
    let ignore = IgnorePatterns::new(root)?;

    // Everything that could stop this comes before the first write.
    for (path, becomes) in changes {
        if let Becomes::Saved(SavedFile::File { stored, .. }) = becomes {
            if !undo::stored_path(lock.oak_dir(), stored).is_file() {
                return Err(OakError::InvalidArgument(format!(
                    "save {} is missing its copy of '{path}'",
                    save.id
                )));
            }
        }
    }
    let committed: HashSet<&str> = changes
        .iter()
        .filter(|(_, becomes)| **becomes == Becomes::Committed)
        .map(|(path, _)| path.as_str())
        .collect();
    let manifest = committed_files(ctx, repo, save, &committed)?;

    let mut kept = Vec::new();
    let mut deleted = Vec::new();
    for (path, _) in changes.iter().filter(|(_, b)| **b == Becomes::Absent) {
        let on_disk = root.join(path);
        let parent = Path::new(path).parent().unwrap_or(Path::new(""));
        if !materialize::real_directory_chain(root, parent)? {
            continue;
        }
        if lock.is_late(&on_disk) {
            kept.push(path.clone());
            continue;
        }
        match fs::remove_file(&on_disk) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => deleted.push(path.clone()),
        }
    }
    materialize::prune_emptied_dirs(root, &ignore, &deleted)?;

    if let Some(manifest) = manifest {
        let filter = |path: &str| committed.contains(path);
        switch::apply_skipping_withheld(repo, &manifest, |missing_blobs, _| {
            let mut report = materialize::apply_manifest_to_discard(
                lock,
                root,
                repo,
                &manifest,
                ApplyOpts {
                    filter: Some(&filter),
                    delete: DeleteScope::Nothing,
                    clean_empty_dirs: false,
                    missing_blobs,
                    ..ApplyOpts::default()
                },
            )?;
            kept.append(&mut report.kept);
            Ok(report)
        })?;
    }

    for (path, becomes) in changes {
        let Becomes::Saved(file) = becomes else {
            continue;
        };
        let on_disk = root.join(path);
        if lock.is_late(&on_disk) {
            kept.push(path.clone());
            continue;
        }
        materialize::create_parent_dirs(root, path)?;
        remove_empty_folder(&on_disk);
        write_saved(lock, file, &on_disk).map_err(|e| {
            OakError::Io(std::io::Error::other(format!(
                "could not write '{path}': {e}. Nothing is lost: fix that, then run `oak undo` again"
            )))
        })?;
        lock.wrote(&on_disk);
    }
    Ok(kept)
}

/// The save's commit with only `wanted`, its content fetched if need be.
fn committed_files(
    ctx: &RepoContext,
    repo: &dyn Repository,
    save: &Save,
    wanted: &HashSet<&str>,
) -> Result<Option<Manifest>> {
    let Some(head) = save.state.head.as_ref().filter(|_| !wanted.is_empty()) else {
        return Ok(None);
    };
    let commit = repo
        .get_commit_links(head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    let mut manifest = repo
        .get_manifest(&commit.manifest_hash)?
        .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))?;
    manifest
        .entries
        .retain(|entry| wanted.contains(entry.path.as_str()));
    switch::ensure_manifest_blobs_available(ctx, &manifest, &format!("commit {}", head.short()))?;
    Ok(Some(manifest))
}

/// Refuse to write over something the save made just now doesn't hold: an
/// ignored file, or a folder with one in it. Also where a file that stays has
/// the name of a folder this needs.
fn refuse_unsaved_in_the_way(
    root: &Path,
    now: &State,
    compare: &Compare<'_>,
    changes: &BTreeMap<String, Becomes>,
) -> Result<()> {
    fn first_unsaved(
        root: &Path,
        dir: &str,
        changes: &BTreeMap<String, Becomes>,
    ) -> Result<Option<String>> {
        for entry in fs::read_dir(root.join(dir))? {
            let entry = entry?;
            let path = format!("{dir}/{}", entry.file_name().to_string_lossy());
            if entry.file_type()?.is_dir() {
                if let Some(found) = first_unsaved(root, &path, changes)? {
                    return Ok(Some(found));
                }
            } else if changes.get(&path) != Some(&Becomes::Absent) {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }
    let ignore = IgnorePatterns::new(root)?;
    let mut folders: HashSet<&str> = HashSet::new();
    for (path, _) in changes.iter().filter(|(_, b)| **b != Becomes::Absent) {
        for (end, _) in path.match_indices('/') {
            let folder = &path[..end];
            if !folders.insert(folder) || changes.get(folder) == Some(&Becomes::Absent) {
                continue;
            }
            if fs::symlink_metadata(root.join(folder)).is_ok_and(|md| !md.is_dir()) {
                return Err(OakError::InvalidArgument(format!(
                    "'{folder}' is in the way of '{path}'. Move it away, then try again"
                )));
            }
        }
        let Ok(md) = fs::symlink_metadata(root.join(path)) else {
            continue;
        };
        let in_the_way = if md.is_dir() {
            first_unsaved(root, path, changes)?
        } else {
            // A change is saved, and an unchanged tracked file is in its
            // commit: what is left is what a scan doesn't see.
            let saved = match now.files.get(path) {
                Some(file) => matches!(file, SavedFile::File { .. } | SavedFile::Link { .. }),
                None => compare.is_committed(now, path),
            };
            (!saved && ignore.is_path_or_ancestors_ignored(path)).then(|| path.clone())
        };
        if let Some(found) = in_the_way {
            return Err(OakError::InvalidArgument(format!(
                "'{found}' is in the way of '{path}', and Oak doesn't save it (it is ignored). \
                 Move it away, then try again"
            )));
        }
    }
    Ok(())
}

/// Remove `dir` if it holds nothing but empty folders.
fn remove_empty_folder(dir: &Path) {
    if !fs::symlink_metadata(dir).is_ok_and(|md| md.is_dir()) {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            remove_empty_folder(&entry.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

fn write_saved(lock: &WorkdirLock, file: &SavedFile, to: &Path) -> Result<()> {
    let temp = undo::dir(lock.oak_dir()).join(format!("tmp-{}", uuid::Uuid::new_v4()));
    let result = write_temp(lock, file, &temp).and_then(|()| Ok(fs::rename(&temp, to)?));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_temp(lock: &WorkdirLock, file: &SavedFile, temp: &Path) -> Result<()> {
    match file {
        SavedFile::File { perm, stored, .. } => {
            let from = undo::stored_path(lock.oak_dir(), stored);
            if !undo::clone_file(&from, temp) {
                fs::copy(&from, temp)?;
            }
            // Written now, whatever the copy says: build tools go by it.
            fs::OpenOptions::new()
                .write(true)
                .open(temp)?
                .set_modified(std::time::SystemTime::now())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(temp, fs::Permissions::from_mode(*perm))?;
            }
            #[cfg(not(unix))]
            let _ = perm;
        }
        SavedFile::Link { target, .. } => {
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, temp)?;
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(target, temp)?;
        }
        SavedFile::Deleted | SavedFile::LeftOut(_) => {}
    }
    Ok(())
}
