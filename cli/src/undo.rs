//! Saves of the working folder's uncommitted work, for `oak undo`.
//!
//! A command about to throw uncommitted work away (`oak reset`, `oak restore`,
//! `oak switch --clean`, `oak pull --abort`, `oak conflict take`) first calls
//! [`before_discard`]. Commands that never overwrite uncommitted work don't,
//! so they cost what they always did. `oak undo --save` saves on request, for
//! an agent's hooks.
//!
//! A save is `.oak/undo/<id>.json`: where the checkout was, and each file that
//! differed from its commit. The files themselves are in `.oak/undo/files`,
//! named by content hash and cloned where the file system can. None of it
//! goes into the object store, so nothing here can be pushed. Ignored files
//! are not saved, unless the commit has them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use oak_core::{
    ChangeType, FileChange, FileMode, Hash, IgnorePatterns, MetadataKey, OakError, Repository,
    Result,
};
use serde::{Deserialize, Serialize};

use crate::commands::commit;
use crate::workdir_lock::WorkdirLock;

const KEEP_DAYS: i64 = 14;
const KEEP_SAVES: usize = 200;
const KEEP_BYTES: u64 = 5 << 30;
/// Without file clones a save is a real copy: larger files are left out.
const LARGEST_COPY: u64 = 100 << 20;
/// A save that copies this much looks at the total right away.
const LARGE_SAVE: u64 = 64 << 20;

/// A pull paused on conflicts is part of the state the files are in.
const PULL_FILES: [&str; 3] = ["SYNC_HEAD", "SYNC_MSG", "SYNC_STATE"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Save {
    pub(crate) id: u64,
    pub(crate) at: DateTime<Utc>,
    /// The command it was made for.
    pub(crate) before: String,
    #[serde(flatten)]
    pub(crate) state: State,
    /// Made by an `oak undo` that went back to this save: the next one looks
    /// further back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) undo_to: Option<u64>,
}

/// The state of a checkout, as far as it isn't committed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) branch: Option<String>,
    pub(crate) head: Option<Hash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sparse: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) paused_pull: BTreeMap<String, String>,
    /// By path: what differs from `head`.
    pub(crate) files: BTreeMap<String, SavedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedFile {
    Deleted,
    File {
        hash: Hash,
        mode: FileMode,
        #[serde(default)]
        perm: u32,
        /// Its name in `files/`. Empty until it is stored.
        stored: String,
    },
    Link {
        hash: Hash,
        target: String,
    },
    /// Not saved, for this reason. Undo doesn't touch the path.
    LeftOut(String),
}

impl SavedFile {
    fn content(&self) -> Option<(&Hash, FileMode)> {
        match self {
            Self::File { hash, mode, .. } => Some((hash, *mode)),
            Self::Link { hash, .. } => Some((hash, FileMode::Symlink)),
            Self::Deleted | Self::LeftOut(_) => None,
        }
    }
}

impl State {
    pub(crate) fn is_clean(&self) -> bool {
        let left_out = |file| matches!(file, &SavedFile::LeftOut(_));
        self.files.values().all(left_out) && self.paused_pull.is_empty()
    }

    pub(crate) fn left_out(&self) -> impl Iterator<Item = (&str, &str)> {
        self.files.iter().filter_map(|(path, file)| match file {
            SavedFile::LeftOut(why) => Some((path.as_str(), why.as_str())),
            _ => None,
        })
    }

    /// The same branch, or the same commit with none checked out.
    pub(crate) fn same_place(&self, other: &State) -> bool {
        self.branch == other.branch && (self.branch.is_some() || self.head == other.head)
    }

    /// Whether saving `now` would add nothing to this save.
    fn holds(&self, now: &State) -> bool {
        self.branch == now.branch
            && self.head == now.head
            && self.sparse == now.sparse
            && self.paused_pull == now.paused_pull
            && self.files.len() == now.files.len()
            && self.files.iter().all(|(path, saved)| {
                now.files.get(path).is_some_and(|now| match (saved, now) {
                    (_, SavedFile::LeftOut(_)) => true,
                    (SavedFile::LeftOut(_), _) => false,
                    _ => saved.content() == now.content(),
                })
            })
    }
}

fn too_large() -> String {
    format!(
        "over {} MB, and this file system can't clone files",
        LARGEST_COPY >> 20
    )
}

/// Whether a new save would leave `on_disk` out too, as an earlier one did
/// because of `why`.
fn left_out_again(on_disk: &Path, why: &str) -> bool {
    match fs::symlink_metadata(on_disk) {
        Ok(md) if md.is_file() => md.len() > LARGEST_COPY && why == too_large(),
        Ok(md) if md.file_type().is_symlink() => {
            fs::read_link(on_disk).is_ok_and(|target| target.to_str().is_none())
        }
        _ => true,
    }
}

pub(crate) fn dir(oak_dir: &Path) -> PathBuf {
    oak_dir.join("undo")
}

fn files_dir(oak_dir: &Path) -> PathBuf {
    dir(oak_dir).join("files")
}

pub(crate) fn stored_path(oak_dir: &Path, stored: &str) -> PathBuf {
    files_dir(oak_dir).join(stored)
}

fn record_path(oak_dir: &Path, id: u64) -> PathBuf {
    dir(oak_dir).join(format!("{id}.json"))
}

/// The ids of the saves, newest first.
pub(crate) fn ids(oak_dir: &Path) -> Result<Vec<u64>> {
    let entries = match fs::read_dir(dir(oak_dir)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) {
            ids.extend(id.parse::<u64>());
        }
    }
    ids.sort_unstable_by(|a, b| b.cmp(a));
    Ok(ids)
}

pub(crate) fn load(oak_dir: &Path, id: u64) -> Result<Save> {
    let raw = match fs::read(record_path(oak_dir, id)) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(OakError::InvalidArgument(format!(
                "there is no save {id}. `oak undo --list` shows them"
            )))
        }
        raw => raw?,
    };
    serde_json::from_slice(&raw)
        .map_err(|e| OakError::InvalidArgument(format!("save {id} can't be read: {e}")))
}

#[cfg(test)]
thread_local! {
    /// How often a save had to scan the working tree itself.
    pub(crate) static OWN_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The checkout as it is now, with nothing stored yet.
pub(crate) fn current(oak_dir: &Path, root: &Path, repo: &dyn Repository) -> Result<State> {
    #[cfg(test)]
    OWN_SCANS.with(|scans| scans.set(scans.get() + 1));
    let scan = commit::scan_status_noting_unreadable(repo, root)?;
    from_scan(oak_dir, root, repo, &scan)
}

/// [`current`], from a scan the caller has just made.
pub(crate) fn from_scan(
    oak_dir: &Path,
    root: &Path,
    repo: &dyn Repository,
    scan: &commit::StatusScan,
) -> Result<State> {
    let ignore = IgnorePatterns::new(root)?;
    let mut files = BTreeMap::new();
    for change in &scan.changes {
        if let Some(old) = &change.old_path {
            files.insert(old.clone(), SavedFile::Deleted);
        }
    }
    for change in &scan.changes {
        let path = &change.path;
        let file = match (&change.change_type, &change.new_blob_hash) {
            (ChangeType::Deleted, _) | (_, None) => {
                // Status calls a tracked file deleted when it is there but
                // ignored now.
                if commit::is_tracked_path_now_ignored(path, root, &ignore) {
                    match tracked_but_ignored(repo, root, change) {
                        Some(file) => file,
                        None => continue,
                    }
                } else {
                    SavedFile::Deleted
                }
            }
            (_, Some(hash)) => SavedFile::File {
                hash: hash.clone(),
                mode: change.new_mode.unwrap_or_default(),
                perm: 0,
                stored: String::new(),
            },
        };
        files.insert(path.clone(), file);
    }
    for unreadable in &scan.unreadable {
        files.insert(
            unreadable.path.clone(),
            SavedFile::LeftOut("can't be read".to_string()),
        );
    }
    // Whether a file can be cloned shows only when a save tries.
    if let Some(newest) = ids(oak_dir)?.first().and_then(|id| load(oak_dir, *id).ok()) {
        for (path, why) in newest.state.left_out() {
            if let Some(file @ SavedFile::File { .. }) = files.get_mut(path) {
                if left_out_again(&root.join(path), why) {
                    *file = SavedFile::LeftOut(why.to_string());
                }
            }
        }
    }
    let mut paused_pull = BTreeMap::new();
    if crate::paused_pull::is_here(oak_dir)? {
        for name in PULL_FILES {
            match fs::read_to_string(oak_dir.join(name)) {
                Ok(text) => {
                    paused_pull.insert(name.to_string(), text);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(State {
        branch: scan.branch_name.clone(),
        head: scan.head.clone(),
        sparse: repo.get_metadata(MetadataKey::SparsePaths)?,
        paused_pull,
        files,
    })
}

/// A file the commit has and the ignore rules cover now. `None` when it is as
/// it was committed.
fn tracked_but_ignored(
    repo: &dyn Repository,
    root: &Path,
    change: &FileChange,
) -> Option<SavedFile> {
    let on_disk = root.join(&change.path);
    let left_out = |why: &str| Some(SavedFile::LeftOut(why.to_string()));
    let Ok(md) = fs::symlink_metadata(&on_disk) else {
        return left_out("can't be read");
    };
    let committed_mode = change.old_mode.unwrap_or_default();
    let (hash, mode) = if md.file_type().is_symlink() {
        let target = fs::read_link(&on_disk).map(|t| t.into_os_string().into_encoded_bytes());
        let hash = target
            .map_err(OakError::from)
            .and_then(|t| repo.worktree_reader_hash(&change.path, &mut t.as_slice()));
        (hash, FileMode::Symlink)
    } else if md.is_file() {
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            if md.permissions().mode() & 0o111 != 0 {
                FileMode::Executable
            } else {
                FileMode::Regular
            }
        };
        #[cfg(not(unix))]
        let mode = committed_mode;
        let hash = crate::content::hash_file(repo, &change.path, &on_disk);
        (hash, mode)
    } else {
        return left_out("an ignored folder has its name now");
    };
    let Ok(hash) = hash else {
        return left_out("can't be read");
    };
    let as_committed = change.old_blob_hash.as_ref() == Some(&hash) && mode == committed_mode;
    (!as_committed).then(|| SavedFile::File {
        hash,
        mode,
        perm: 0,
        stored: String::new(),
    })
}

/// Put the checkout's paused pull (or the lack of one) back to `state`'s.
pub(crate) fn restore_paused_pull(oak_dir: &Path, state: &State) -> Result<()> {
    if state.paused_pull.is_empty() {
        return crate::paused_pull::clear(oak_dir);
    }
    // `SYNC_HEAD` is what makes a pull count as paused: it goes last.
    for name in PULL_FILES.iter().rev() {
        match state.paused_pull.get(*name) {
            Some(text) => crate::atomic_file::write_atomic(&oak_dir.join(name), text)?,
            None => match fs::remove_file(oak_dir.join(name)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            },
        }
    }
    Ok(())
}

/// Save uncommitted work that `command` is about to throw away. Call it under
/// the command's lock, once the user has agreed. A save that can't be made is
/// a warning: the user asked for the command, not for the save. `scanned` is
/// the checkout's state when the command has just read it.
pub(crate) fn before_discard(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    command: &str,
    scanned: Option<State>,
) {
    let oak_dir = lock.oak_dir();
    // A worktree being made holds nobody's work.
    if crate::commands::worktree::is_being_made(oak_dir) {
        return;
    }
    let scanned = scanned.map_or_else(|| current(oak_dir, root, repo), Ok);
    let saved = scanned.and_then(|state| {
        if state.is_clean() || already_saved(oak_dir, &state).is_some() {
            warn_left_out(&state);
            return Ok(None);
        }
        store(lock, root, state, command, None)
    });
    match saved {
        Ok(Some(save)) => {
            warn_left_out(&save.state);
            crate::output::info("Saved your changes first. `oak undo` brings them back");
        }
        Ok(None) => {}
        Err(e) => crate::output::warning(&format!(
            "Could not save your changes for `oak undo`: {}",
            crate::output::plain_error_message(&e)
        )),
    }
}

pub(crate) fn warn_left_out(state: &State) {
    let left_out: Vec<_> = state.left_out().collect();
    for (path, why) in left_out.iter().take(10) {
        crate::output::warning(&format!("Not saved for `oak undo`: {path} ({why})"));
    }
    if left_out.len() > 10 {
        crate::output::warning(&format!("…and {} more", left_out.len() - 10));
    }
}

/// Whether the newest save already holds `state`.
fn already_saved(oak_dir: &Path, state: &State) -> Option<Save> {
    let newest = load(oak_dir, *ids(oak_dir).ok()?.first()?).ok()?;
    if newest.state.holds(state) {
        return Some(newest);
    }
    // Right after an undo the checkout is the save it went back to.
    let back = load(oak_dir, newest.undo_to?).ok()?;
    back.state.holds(state).then_some(back)
}

/// Write `state` down as the newest save, storing its files. `None` when the
/// newest one already holds it (unless this is an undo's own save, whose
/// `undo_to` has to be recorded).
pub(crate) fn store(
    lock: &WorkdirLock,
    root: &Path,
    mut state: State,
    before: &str,
    undo_to: Option<u64>,
) -> Result<Option<Save>> {
    use rayon::prelude::*;

    let oak_dir = lock.oak_dir();
    if undo_to.is_none() && already_saved(oak_dir, &state).is_some() {
        return Ok(None);
    }
    create_private_dir(&dir(oak_dir))?;
    create_private_dir(&files_dir(oak_dir))?;
    let ids = ids(oak_dir)?;
    let id = ids.first().map_or(1, |newest| newest + 1);

    let mut files: Vec<(&String, &mut SavedFile)> = state.files.iter_mut().collect();
    let copied = files
        .par_iter_mut()
        .map(|(path, file)| store_file(lock, root, path, file))
        .try_reduce(|| 0, |a, b| Ok(a + b))?;

    let save = Save {
        id,
        at: Utc::now(),
        before: before.to_string(),
        state,
        undo_to,
    };
    let json = serde_json::to_vec(&save).map_err(|e| OakError::Io(e.into()))?;
    let added = copied + json.len() as u64;
    crate::atomic_file::write_atomic_private_ordered(&record_path(oak_dir, id), json)?;

    // Cleaning up reads every record, so not after each save.
    if added >= LARGE_SAVE || id % 16 == 0 {
        // Only disk space is at stake.
        let _ = clean_up(lock);
    }
    Ok(Some(save))
}

/// Store one file's content. Returns how many bytes that added.
fn store_file(lock: &WorkdirLock, root: &Path, path: &str, file: &mut SavedFile) -> Result<u64> {
    let SavedFile::File {
        hash, perm, stored, ..
    } = file
    else {
        return Ok(0);
    };
    let on_disk = root.join(path);
    let md = match fs::symlink_metadata(&on_disk) {
        Ok(md) => md,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            *file = SavedFile::Deleted;
            return Ok(0);
        }
        Err(e) => return Err(e.into()),
    };
    if md.file_type().is_symlink() {
        *file = match fs::read_link(&on_disk)?.into_os_string().into_string() {
            Ok(target) => SavedFile::Link {
                hash: hash.clone(),
                target,
            },
            Err(_) => SavedFile::LeftOut("its link target isn't UTF-8".to_string()),
        };
        return Ok(0);
    }
    if !md.is_file() {
        *file = SavedFile::LeftOut("not a regular file".to_string());
        return Ok(0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        *perm = md.permissions().mode() & 0o777;
    }
    #[cfg(not(unix))]
    let _ = perm;

    let files = files_dir(lock.oak_dir());
    let named = files.join(hash.as_str());
    // A file saved since the lock was taken may not be what was hashed.
    if !lock.is_late(&on_disk) && named.exists() {
        *stored = hash.to_string();
        return Ok(0);
    }
    let temp = files.join(format!("tmp-{}", uuid::Uuid::new_v4()));
    if !clone_file(&on_disk, &temp) {
        if md.len() > LARGEST_COPY {
            *file = SavedFile::LeftOut(too_large());
            return Ok(0);
        }
        if let Err(e) = fs::copy(&on_disk, &temp) {
            let _ = fs::remove_file(&temp);
            return Err(e.into());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
    }
    *stored = if lock.is_late(&on_disk) {
        uuid::Uuid::new_v4().to_string()
    } else {
        hash.to_string()
    };
    fs::rename(&temp, files.join(&stored))?;
    Ok(md.len())
}

/// Clone a file, where the file system can. Leaves nothing at `to` otherwise.
pub(crate) fn clone_file(from: &Path, to: &Path) -> bool {
    let disabled = cfg!(debug_assertions) && std::env::var_os("OAK_TEST_NO_FILE_CLONES").is_some();
    !disabled && crate::commands::worktree::reflink(from, to)
}

fn create_private_dir(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Drop the saves that are too old, too many or too large together, oldest
/// first, and every stored file no save names. The newest save stays, and so
/// does the one an undo is about to go back to.
pub(crate) fn clean_up(lock: &WorkdirLock) -> Result<()> {
    clean_up_to(lock, Utc::now(), KEEP_SAVES, KEEP_BYTES)
}

fn clean_up_to(
    lock: &WorkdirLock,
    now: DateTime<Utc>,
    keep_saves: usize,
    keep_bytes: u64,
) -> Result<()> {
    let oak_dir = lock.oak_dir();
    let mut kept: HashSet<String> = HashSet::new();
    let mut bytes = 0u64;
    let mut full = false;
    let mut going_back_to = None;
    for (n, id) in ids(oak_dir)?.into_iter().enumerate() {
        let save = match load(oak_dir, id) {
            Ok(save) => save,
            Err(e @ OakError::Io(_)) => return Err(e),
            // A damaged record is of no use to anyone. The others are.
            Err(_) => {
                fs::remove_file(record_path(oak_dir, id))?;
                continue;
            }
        };
        if n == 0 {
            going_back_to = save.undo_to;
        }
        let needed = n == 0 || going_back_to == Some(id);
        let old = n >= keep_saves || now - save.at >= Duration::days(KEEP_DAYS);
        let new: HashSet<String> = save
            .state
            .files
            .values()
            .filter_map(|file| match file {
                SavedFile::File { stored, .. } if !kept.contains(stored) => Some(stored.clone()),
                _ => None,
            })
            .collect();
        // The record too: it lists every changed file.
        let size = new
            .iter()
            .map(|name| stored_path(oak_dir, name))
            .chain([record_path(oak_dir, id)])
            .filter_map(|path| fs::metadata(path).ok())
            .map(|md| md.len())
            .sum::<u64>();
        // Older saves than the first one dropped go too.
        full |= !needed && (old || bytes + size > keep_bytes);
        if full && !needed {
            fs::remove_file(record_path(oak_dir, id))?;
            continue;
        }
        bytes += size;
        kept.extend(new);
    }
    let entries = match fs::read_dir(files_dir(oak_dir)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(|n| kept.contains(n)) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Delete every save. Returns how many there were.
pub(crate) fn clear(lock: &WorkdirLock) -> Result<usize> {
    let count = ids(lock.oak_dir())?.len();
    match fs::remove_dir_all(dir(lock.oak_dir())) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(count),
    }
}

/// What a path has to become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Becomes {
    Absent,
    /// The file in the save's commit.
    Committed,
    /// The file in the save.
    Saved(SavedFile),
}

/// Compares states, reading each commit's files once.
pub(crate) struct Compare<'a> {
    repo: &'a dyn Repository,
    commits: HashMap<Option<Hash>, HashMap<String, (Hash, FileMode)>>,
}

impl<'a> Compare<'a> {
    pub(crate) fn new(repo: &'a dyn Repository) -> Self {
        Self {
            repo,
            commits: HashMap::new(),
        }
    }

    /// Whether the commit of `state`, one [`Self::changes`] compared, has
    /// `path`.
    pub(crate) fn is_committed(&self, state: &State, path: &str) -> bool {
        self.commits
            .get(&state.head)
            .is_some_and(|files| files.contains_key(path))
    }

    fn read(&mut self, state: &State) -> Result<()> {
        if !self.commits.contains_key(&state.head) {
            let manifest = commit::manifest_for_head_or_empty(
                self.repo,
                state.head.as_ref(),
                state.branch.as_deref().unwrap_or("HEAD"),
            )?;
            // Content this checkout may not have is not a difference: it is
            // on disk in neither state.
            let scope = crate::commands::restore::RestoreScope::new(self.repo, &manifest)?;
            let files = manifest
                .entries
                .into_iter()
                .filter(|e| !scope.is_withheld(&e.path))
                .map(|e| (e.path, (e.blob_hash, e.mode)))
                .collect();
            self.commits.insert(state.head.clone(), files);
        }
        Ok(())
    }

    /// The paths `matches` takes that differ between two states, and what each
    /// has to become to go from the first to the second.
    pub(crate) fn changes(
        &mut self,
        from: &State,
        to: &State,
        matches: &dyn Fn(&str) -> bool,
    ) -> Result<BTreeMap<String, Becomes>> {
        self.read(from)?;
        self.read(to)?;
        let (from_commit, to_commit) = (&self.commits[&from.head], &self.commits[&to.head]);
        let mut paths: HashSet<&String> = from.files.keys().chain(to.files.keys()).collect();
        if from.head != to.head {
            paths.extend(from_commit.keys());
            paths.extend(to_commit.keys());
        }
        // An unreadable folder leaves out everything under it.
        let left_out: Vec<&str> = from.left_out().chain(to.left_out()).map(|l| l.0).collect();
        let mut changes = BTreeMap::new();
        for path in paths {
            let is_left_out = |out: &&str| {
                path.strip_prefix(*out)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            if !matches(path) || left_out.iter().any(is_left_out) {
                continue;
            }
            let (was, is) = (from.files.get(path), to.files.get(path));
            let content = |file: Option<&'_ SavedFile>,
                           commit: &HashMap<String, (Hash, FileMode)>| {
                match file {
                    Some(file) => file.content().map(|(hash, mode)| (hash.clone(), mode)),
                    None => commit.get(path).cloned(),
                }
            };
            let target = content(is, to_commit);
            if content(was, from_commit) == target {
                continue;
            }
            let becomes = match (is, target) {
                (_, None) => Becomes::Absent,
                (Some(file), _) => Becomes::Saved(file.clone()),
                (None, _) => Becomes::Committed,
            };
            changes.insert(path.clone(), becomes);
        }
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, WorkdirLock, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(root.join(".oak")).unwrap();
        oak_core::SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
        let lock = WorkdirLock::acquire(&root.join(".oak")).unwrap();
        (dir, lock, root)
    }

    fn state(root: &Path, path: &str, content: &str) -> State {
        fs::write(root.join(path), content).unwrap();
        State {
            branch: Some("topic".into()),
            head: None,
            sparse: None,
            paused_pull: BTreeMap::new(),
            files: BTreeMap::from([(
                path.to_string(),
                SavedFile::File {
                    hash: oak_core::hash_bytes(content.as_bytes()),
                    mode: FileMode::Regular,
                    perm: 0,
                    stored: String::new(),
                },
            )]),
        }
    }

    fn stored_files(oak_dir: &Path) -> usize {
        fs::read_dir(files_dir(oak_dir)).unwrap().count()
    }

    #[test]
    fn cleaning_up_drops_old_saves_and_the_files_only_they_had() {
        let (_dir, lock, root) = fixture();
        let oak_dir = lock.oak_dir().to_path_buf();
        for n in 0..4 {
            let state = state(&root, "a.txt", &format!("version {n}"));
            store(&lock, &root, state, "test", None).unwrap().unwrap();
        }
        assert_eq!(ids(&oak_dir).unwrap(), [4, 3, 2, 1]);
        assert_eq!(stored_files(&oak_dir), 4);

        clean_up_to(&lock, Utc::now(), 3, KEEP_BYTES).unwrap();
        assert_eq!(ids(&oak_dir).unwrap(), [4, 3, 2]);
        assert_eq!(stored_files(&oak_dir), 3);

        // A save is its file and its record: two fit.
        let size = 9 + fs::metadata(record_path(&oak_dir, 4)).unwrap().len();
        clean_up_to(&lock, Utc::now(), KEEP_SAVES, 2 * size + size / 2).unwrap();
        assert_eq!(ids(&oak_dir).unwrap(), [4, 3]);

        // However old or large, the newest stays.
        let later = Utc::now() + Duration::days(KEEP_DAYS + 1);
        clean_up_to(&lock, later, KEEP_SAVES, 1).unwrap();
        assert_eq!(ids(&oak_dir).unwrap(), [4]);
        assert_eq!(stored_files(&oak_dir), 1);
    }

    #[test]
    fn the_same_state_is_saved_once() {
        let (_dir, lock, root) = fixture();
        let first = state(&root, "a.txt", "one");
        assert!(store(&lock, &root, first.clone(), "test", None)
            .unwrap()
            .is_some());
        assert!(store(&lock, &root, first, "test", None).unwrap().is_none());
    }

    #[test]
    fn cleaning_up_waits_for_a_round_of_saves_however_many_there_are() {
        let (_dir, lock, root) = fixture();
        let oak_dir = lock.oak_dir().to_path_buf();
        fs::create_dir_all(dir(&oak_dir)).unwrap();
        for id in 1..=KEEP_SAVES as u64 {
            fs::write(record_path(&oak_dir, id), "not a record").unwrap();
        }
        let first = state(&root, "a.txt", "one");
        store(&lock, &root, first, "test", None).unwrap().unwrap();
        assert_eq!(ids(&oak_dir).unwrap().len(), KEEP_SAVES + 1);
        for n in KEEP_SAVES + 2..=KEEP_SAVES + 8 {
            let next = state(&root, "a.txt", &format!("version {n}"));
            store(&lock, &root, next, "test", None).unwrap().unwrap();
        }
        assert_eq!(ids(&oak_dir).unwrap().len(), 8, "save 208 cleaned up");
    }

    #[test]
    fn the_save_an_undo_goes_back_to_outlives_the_cleanup_it_starts() {
        let (_dir, lock, root) = fixture();
        let oak_dir = lock.oak_dir().to_path_buf();
        for n in 0..4 {
            let state = state(&root, "a.txt", &format!("version {n}"));
            store(&lock, &root, state, "test", None).unwrap().unwrap();
        }
        let now = state(&root, "a.txt", "now");
        store(&lock, &root, now, "oak undo", Some(1)).unwrap();
        let later = Utc::now() + Duration::days(KEEP_DAYS + 1);
        clean_up_to(&lock, later, 2, 1).unwrap();
        assert_eq!(ids(&oak_dir).unwrap(), [5, 1]);
        assert_eq!(stored_files(&oak_dir), 2);
    }

    #[test]
    fn a_damaged_save_does_not_take_the_older_ones_with_it() {
        let (_dir, lock, root) = fixture();
        let oak_dir = lock.oak_dir().to_path_buf();
        for n in 0..4 {
            let state = state(&root, "a.txt", &format!("version {n}"));
            store(&lock, &root, state, "test", None).unwrap().unwrap();
        }
        fs::write(record_path(&oak_dir, 3), "").unwrap();
        clean_up(&lock).unwrap();
        assert_eq!(ids(&oak_dir).unwrap(), [4, 2, 1]);
        assert_eq!(stored_files(&oak_dir), 3);
    }
}
