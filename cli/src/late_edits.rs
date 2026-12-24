//! Files saved while a command is already moving the working tree.
//!
//! A command that rewrites files checks first what the user would lose. An
//! editor, a formatter or an agent can save a file after that check and
//! before the command reaches it. The workdir lock keeps other Oak commands
//! out, not other programs, so every file is looked at once more right before
//! it is replaced or removed: one the file system says changed since the lock
//! was taken, by anyone but this process, is the user's newer work.
//!
//! What is left is the moment between that look and the rename or removal
//! after it, and a program that keeps writing to the old file through a
//! handle it already had open.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::path::Path;
use std::sync::Mutex;

use oak_core::{OakError, Result};

/// Nanoseconds since the epoch, by the clock of the file system.
type Moment = i128;

#[cfg(unix)]
type Key = (u64, u64);
#[cfg(not(unix))]
type Key = String;

/// Belongs to a [`WorkdirLock`](crate::workdir_lock::WorkdirLock): the checks
/// a command makes all come after it took the lock.
pub(crate) struct LateEdits {
    /// When the lock was taken. The lock file's own time, so it compares with
    /// the times of other files whatever clock the file system uses.
    since: Option<Moment>,
    /// Files this process wrote since, as they were right after. `None`: a
    /// file with several names, one of which this process replaced (which
    /// alone changes the time of the others).
    ours: Mutex<HashMap<Key, Option<Moment>>>,
}

impl LateEdits {
    pub(crate) fn since(lock_file: &Path) -> Self {
        Self {
            since: fs::symlink_metadata(lock_file)
                .ok()
                .as_ref()
                .and_then(changed_at),
            ours: Mutex::default(),
        }
    }

    /// Whether the file at `path` was saved after the lock was taken. Call it
    /// right before replacing or removing the file.
    pub(crate) fn is_late(&self, oak_dir: &Path, path: &Path) -> bool {
        let Ok(md) = fs::symlink_metadata(path) else {
            return false;
        };
        let (Some(since), Some(at)) = (self.since, changed_at(&md)) else {
            return false;
        };
        if md.is_dir() {
            return false;
        }
        let mut ours = self.ours.lock().expect("late edits poisoned");
        let key = key(path, &md);
        if at > since && !matches!(ours.get(&key), Some(was) if was.is_none_or(|was| was == at)) {
            drop(ours);
            // A time still to come says nothing: the clock was wrong when the
            // file was written, however long ago.
            return now(oak_dir).is_none_or(|now| at <= now);
        }
        if has_other_names(&md) {
            ours.insert(key, None);
        }
        false
    }

    /// This process has just written `path`.
    pub(crate) fn wrote(&self, path: &Path) {
        if let Ok(md) = fs::symlink_metadata(path) {
            self.ours
                .lock()
                .expect("late edits poisoned")
                .insert(key(path, &md), changed_at(&md));
        }
    }
}

/// When the file last changed. On unix the change time, which a program can't
/// set: one that keeps the old modification time still moves it.
#[cfg(unix)]
fn changed_at(md: &Metadata) -> Option<Moment> {
    use std::os::unix::fs::MetadataExt;
    Some(Moment::from(md.ctime()) * 1_000_000_000 + Moment::from(md.ctime_nsec()))
}

#[cfg(not(unix))]
fn changed_at(md: &Metadata) -> Option<Moment> {
    let since_epoch = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH);
    Moment::try_from(since_epoch.ok()?.as_nanos()).ok()
}

#[cfg(unix)]
fn key(_path: &Path, md: &Metadata) -> Key {
    use std::os::unix::fs::MetadataExt;
    (md.dev(), md.ino())
}

#[cfg(not(unix))]
fn key(path: &Path, _md: &Metadata) -> Key {
    path.to_string_lossy().to_lowercase()
}

#[cfg(unix)]
fn has_other_names(md: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    md.nlink() > 1
}

#[cfg(not(unix))]
fn has_other_names(_md: &Metadata) -> bool {
    false
}

/// The file system's time now.
fn now(oak_dir: &Path) -> Option<Moment> {
    let probe = oak_dir.join(format!(".oak.tmp-{}", uuid::Uuid::new_v4()));
    let md = fs::File::create_new(&probe).and_then(|file| file.metadata());
    let _ = fs::remove_file(&probe);
    changed_at(&md.ok()?)
}

/// What a discard (`oak reset`, `oak restore`) says about files it left alone
/// because they were saved while it ran.
pub(crate) fn kept_by_discard(kept: &[String]) -> Result<()> {
    if kept.is_empty() {
        return Ok(());
    }
    let command = crate::output::invoked_command().unwrap_or_else(|| "the command".to_string());
    Err(OakError::DirtyWorkingTree(format!(
        "Kept {}, saved while `{command}` was running. The other changes were discarded. To \
         discard {} too, run it again",
        names(kept),
        if kept.len() == 1 { "this one" } else { "these" },
    )))
}

/// The same for an update that has to be finished: said, not refused.
pub(crate) fn warn_kept(kept: &[String]) {
    if kept.is_empty() {
        return;
    }
    crate::output::warning(&format!(
        "Kept {}, saved while this command was running, instead of the version it was writing. \
         Compare with `oak diff` before you commit",
        names(kept)
    ));
}

fn names(paths: &[String]) -> String {
    const SHOWN: usize = 20;
    let mut names: Vec<String> = paths
        .iter()
        .take(SHOWN)
        .map(|path| format!("'{path}'"))
        .collect();
    if paths.len() > SHOWN {
        names.push(format!("and {} more", paths.len() - SHOWN));
    }
    names.join(", ")
}
