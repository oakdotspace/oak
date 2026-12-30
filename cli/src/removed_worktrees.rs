//! Deleting worktrees without making the command wait.
//!
//! Deleting a large folder takes seconds; renaming it takes none. So a
//! removed worktree is renamed to a hidden `.oak-removed-<uuid>` beside where
//! it was, and a detached process deletes it. Before the rename a record is
//! written to `~/.config/oak/removed-worktrees/<uuid>.json`, so whatever a
//! killed process leaves behind is found and deleted by a later `oak start`
//! or `oak worktree` command.
//!
//! Only a folder that a record names, under the name made up for it, and that
//! is still the same folder (by inode) is ever deleted.
#![cfg_attr(not(unix), allow(dead_code))]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const RECORDS_DIR: &str = "removed-worktrees";
const PREFIX: &str = ".oak-removed-";

/// `oak` run with this one argument deletes what is recorded, then exits.
pub const SWEEP_ARG: &str = "__sweep-removed-worktrees";

/// The `oak` executable, when this process is one. Without it (tests calling
/// into the library) nothing is deleted in the background.
static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Record {
    path: PathBuf,
    ino: u64,
}

/// For `main`: run the sweep when asked to (then the process is done), else
/// note which executable to run it with.
pub fn sweep_requested(args: &[String]) -> bool {
    if args.len() == 2 && args[1] == SWEEP_ARG {
        sweep();
        return true;
    }
    if let Ok(path) = std::env::current_exe() {
        let _ = EXECUTABLE.set(path);
    }
    false
}

fn records_dir() -> Option<PathBuf> {
    crate::config_dir::path(RECORDS_DIR)
}

fn records() -> Vec<PathBuf> {
    let Some(entries) = records_dir().and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension() == Some(OsStr::new("json")))
        .collect()
}

/// Move the folder at `target` out of the way, recorded for deletion. `None`
/// when it can't be moved: it is still where it was, and the caller deletes
/// it there. The caller holds the registry lock, which is also what makes a
/// sweep tell a record about to be used from a finished one.
#[cfg(unix)]
pub(crate) fn set_aside(target: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::symlink_metadata(target).ok()?;
    if !md.is_dir() {
        return None;
    }
    let dir = records_dir()?;
    crate::config_dir::ensure_dir(&dir).ok()?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let aside = target.with_file_name(format!("{PREFIX}{id}"));
    let record = dir.join(format!("{id}.json"));
    let bytes = serde_json::to_vec(&Record {
        path: aside.clone(),
        ino: md.ino(),
    })
    .ok()?;
    // On disk before the rename below is; when is up to the drive.
    crate::atomic_file::write_atomic_private_ordered(&record, bytes).ok()?;
    if std::fs::rename(target, &aside).is_err() {
        let _ = std::fs::remove_file(&record);
        return None;
    }
    // A shell still standing in the folder must not find a checkout there.
    let oak_dir = aside.join(".oak");
    if std::fs::rename(&oak_dir, aside.join(".oak-removed")).is_err() {
        let _ = std::fs::remove_dir_all(&oak_dir);
    }
    Some(aside)
}

/// An open folder can't be renamed everywhere else: delete it in place.
#[cfg(not(unix))]
pub(crate) fn set_aside(_target: &Path) -> Option<PathBuf> {
    None
}

/// Delete what is recorded without waiting for it, when anything is.
pub(crate) fn sweep_in_background() {
    if EXECUTABLE.get().is_some() && !records().is_empty() {
        let _ = spawn_sweep();
    }
}

/// Delete what is recorded: in the background where possible, else here.
pub(crate) fn sweep_or_spawn() {
    if !spawn_sweep() {
        sweep();
    }
}

#[cfg(unix)]
fn spawn_sweep() -> bool {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let Some(executable) = EXECUTABLE.get() else {
        return false;
    };
    let mut command = Command::new(executable);
    command
        .arg(SWEEP_ARG)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. Its own session, so closing the
    // terminal or interrupting the command doesn't stop it.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().is_ok()
}

#[cfg(not(unix))]
fn spawn_sweep() -> bool {
    false
}

/// Delete every recorded folder no other process is deleting. Returns those
/// that could not be deleted.
pub(crate) fn sweep() -> Vec<PathBuf> {
    records()
        .into_iter()
        .filter_map(|record| sweep_one(&record))
        .collect()
}

#[cfg(unix)]
fn sweep_one(record: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let id = record.file_stem()?.to_str()?.to_string();
    let file = std::fs::File::open(record).ok()?;
    if file.try_lock().is_err() {
        return None; // being deleted
    }
    // Not read before the lock: another sweep may just have finished it.
    let bytes = std::fs::read(record).ok()?;
    let Ok(Record { path, ino }) = serde_json::from_slice::<Record>(&bytes) else {
        return None;
    };
    let ours = path.is_absolute()
        && uuid::Uuid::try_parse(&id).is_ok()
        && path.file_name() == Some(OsStr::new(&format!("{PREFIX}{id}")));
    let is_it = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|md| md.is_dir() && md.ino() == ino)
    };
    if !ours || !is_it(&path) {
        // Nothing (of ours) there: forget it, unless its rename is still to
        // come, which the registry lock tells.
        let _registry = crate::commands::worktree::lock_registry().ok()?;
        if !ours || !is_it(&path) {
            let _ = std::fs::remove_file(record);
            return None;
        }
    }
    if std::fs::remove_dir_all(&path).is_err() {
        // A read-only folder keeps its children (a module cache, say).
        make_folders_writable(&path);
        if std::fs::remove_dir_all(&path).is_err() && path.symlink_metadata().is_ok() {
            return Some(path);
        }
    }
    let _ = std::fs::remove_file(record);
    None
}

#[cfg(not(unix))]
fn sweep_one(_record: &Path) -> Option<PathBuf> {
    None
}

/// Give the owner full access to the real folders at and under `dir`. Files
/// are left alone: one may be a hard link to a file kept elsewhere.
#[cfg(unix)]
fn make_folders_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(md) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !md.is_dir() {
        return;
    }
    if md.permissions().mode() & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_folders_writable(&entry.path());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn remaining() -> usize {
        records().len()
    }

    // One test: the records folder is shared by the whole process.
    #[test]
    fn a_sweep_deletes_what_was_set_aside_and_nothing_else() {
        let dir = tempfile::TempDir::new().unwrap();
        let make = |name: &str| {
            let path = dir.path().join(name);
            fs::create_dir_all(path.join(".oak")).unwrap();
            fs::create_dir_all(path.join("sub")).unwrap();
            fs::write(path.join("sub/file"), "x").unwrap();
            path
        };
        let before = remaining();

        // Set aside, then (as if that process was killed) swept later. A
        // symlink in it is removed, not followed; read-only folders too.
        let outside = make("outside");
        let wt = make("wt");
        std::os::unix::fs::symlink(&outside, wt.join("link")).unwrap();
        fs::set_permissions(wt.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
        let aside = set_aside(&wt).unwrap();
        assert!(!wt.exists());
        assert!(!aside.join(".oak").exists());
        assert_eq!(remaining(), before + 1);
        // The name is free for a new worktree meanwhile.
        let again = make("wt");
        assert!(sweep().is_empty());
        assert!(!aside.exists());
        assert!(again.join("sub/file").exists());
        assert!(outside.join("sub/file").exists());
        assert_eq!(remaining(), before);

        // A different folder under the recorded name is left alone.
        let aside = set_aside(&again).unwrap();
        fs::rename(&aside, dir.path().join("moved")).unwrap();
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("mine"), "x").unwrap();
        sweep();
        assert!(aside.join("mine").exists());
        assert!(dir.path().join("moved/sub/file").exists());
        assert_eq!(remaining(), before);

        // So is a symlink to one, and a record naming any other folder.
        let third = make("third");
        let aside = set_aside(&third).unwrap();
        fs::rename(&aside, dir.path().join("kept")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("kept"), &aside).unwrap();
        sweep();
        assert!(dir.path().join("kept/sub/file").exists());
        let ino = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&outside).unwrap());
        let record = records_dir()
            .unwrap()
            .join(format!("{}.json", uuid::Uuid::new_v4().simple()));
        fs::write(
            &record,
            serde_json::to_vec(&Record {
                path: outside.clone(),
                ino,
            })
            .unwrap(),
        )
        .unwrap();
        sweep();
        assert!(outside.join("sub/file").exists());

        // Killed part-way through deleting: the next sweep finishes.
        let fourth = make("fourth");
        let aside = set_aside(&fourth).unwrap();
        fs::remove_dir_all(aside.join("sub")).unwrap();
        // While another process deletes it, it is left to that process.
        let held = fs::File::open(&records()[0]).unwrap();
        held.lock().unwrap();
        sweep();
        assert!(aside.exists());
        drop(held);
        sweep();
        assert!(!aside.exists());
        assert_eq!(remaining(), before);
    }
}
