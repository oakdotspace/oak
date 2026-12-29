use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::content::Content;
use oak_core::{OakError, Result};

/// Atomically replace `path` with `contents`.
///
/// The temp file is created in the destination directory, fully written and
/// synced, then renamed into place. On Unix we also sync the parent directory
/// so the rename itself is durable across a crash.
pub fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_impl(path, contents, false)
}

/// Atomically replace `path` with `contents`, creating the replacement file
/// with owner-only permissions before any contents are written on Unix.
pub fn write_atomic_private(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_impl(path, contents, true)
}

/// Atomically replace a working-tree file with `contents` and exact unix
/// permissions `perm` (e.g. `0o644`/`0o755`), without syncing.
///
/// Working-tree files are a projection of content already durable in Oak's
/// store, so, like `git checkout`, they are not flushed: a temp sibling is
/// written and renamed into place, so readers see the old or the new file and
/// never a torn one, but a power loss may lose the new bytes. The stat cache
/// then sees a size/mtime mismatch and the next scan rehashes the path. On
/// macOS `sync_all` is `F_FULLFSYNC` (a drive-cache flush), and two of them per
/// file made a 200-file clone take ~2 s.
pub(crate) fn write_worktree_file(path: &Path, contents: &Content<'_>, perm: u32) -> Result<()> {
    write_then_rename(&temp_sibling(path)?, path, contents, perm, None)
}

/// [`write_worktree_file`] for a recorded materialization: the bytes are
/// written where `staging` says (a directory under `.oak/`) before the
/// rename, so a process killed mid-file leaves nothing in the working tree.
/// Where that rename is not possible, a sibling that `staging` names after
/// the update is used instead.
pub(crate) fn write_worktree_file_staged(
    staging: &crate::worktree_update::Staging<'_>,
    path: &Path,
    contents: &Content<'_>,
    perm: u32,
) -> Result<()> {
    if let Some(staged) = staging.staged() {
        match write_then_rename(&staged, path, contents, perm, Some(staging)) {
            Ok(()) => return Ok(()),
            Err(error) if crate::worktree_update::is_late(&error) => return Err(error),
            Err(_) => {}
        }
    }
    write_then_rename(&staging.sibling(path)?, path, contents, perm, Some(staging))
}

fn write_then_rename(
    tmp_path: &Path,
    path: &Path,
    contents: &Content<'_>,
    perm: u32,
    staging: Option<&crate::worktree_update::Staging<'_>>,
) -> Result<()> {
    let write_result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(perm);
        }
        let mut file = options.open(tmp_path)?;
        // fchmod: the create mode is filtered by the umask; the tracked mode
        // must land exactly.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o7777 != perm {
                file.set_permissions(fs::Permissions::from_mode(perm))?;
            }
        }
        #[cfg(not(unix))]
        let _ = perm;
        contents.write_to(&mut file)?;
        drop(file);
        crate::worktree_update::CrashPoint::from_env().reached("write:staged");
        if let Some(staging) = staging {
            staging.refuse_late(path)?;
        }
        fs::rename(tmp_path, path)?;
        if let Some(staging) = staging {
            staging.wrote(path);
        }
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(tmp_path);
    }
    write_result
}

/// Stream an owner-only file into place without replacing an existing path.
///
/// The destination parent must already exist. The callback writes to a private
/// temporary file in that parent; successful persistence is atomic. If syncing
/// the parent fails after persistence, the returned error explicitly says the
/// destination exists and its crash durability is unconfirmed.
pub fn write_atomic_private_noclobber<T>(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<T>,
) -> Result<T> {
    write_atomic_private_noclobber_with_sync(path, write, sync_parent_dir)
}

fn write_atomic_private_noclobber_with_sync<T>(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<T>,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<T> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(OakError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("output parent {} does not exist", parent.display()),
        )));
    }
    if path.file_name().is_none() {
        return Err(OakError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no file name",
        )));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".oak.tmp-")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }

    let value = write(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)
        .map_err(|error| OakError::Io(error.error))?;
    sync_parent(parent).map_err(|error| {
        OakError::Io(io::Error::new(
            error.kind(),
            format!(
                "output {} was published, but parent-directory sync failed; durability is unconfirmed: {error}",
                path.display()
            ),
        ))
    })?;
    Ok(value)
}

/// [`write_atomic_private`] for a record that must be on disk before the
/// writes that follow it, but not by any particular time: the old or the new
/// file survives a power loss, and never without it any later write.
pub(crate) fn write_atomic_private_ordered(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_synced(path, contents, true, sync_ordered)
}

/// Sync `file` so that it reaches the disk before anything written later.
///
/// macOS separates that from making it durable now: `sync_all` there is
/// `F_FULLFSYNC`, which waits for the drive to empty its cache, while
/// `F_BARRIERFSYNC` only keeps the drive from reordering across this point.
/// Elsewhere (and where the filesystem has no barrier) this is `sync_all`.
pub(crate) fn sync_ordered(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: a valid descriptor and a command without an argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
    }
    file.sync_all()
}

/// Open a file that is already in place, to flush it to the disk.
///
/// Unix flushes through any descriptor; Windows only through one that can
/// write. There, `None` for a file that won't open that way because it is
/// marked read-only or another program holds it: the flush only guards
/// against a power loss, which is no reason to fail what is otherwise done.
pub(crate) fn open_to_sync(path: &Path) -> io::Result<Option<File>> {
    #[cfg(not(windows))]
    return File::open(path).map(Some);
    #[cfg(windows)]
    {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        match fs::OpenOptions::new().write(true).open(path) {
            Ok(file) => Ok(Some(file)),
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

fn write_atomic_impl(path: &Path, contents: impl AsRef<[u8]>, private: bool) -> Result<()> {
    write_atomic_synced(path, contents, private, File::sync_all)
}

fn write_atomic_synced(
    path: &Path,
    contents: impl AsRef<[u8]>,
    private: bool,
    sync: fn(&File) -> io::Result<()>,
) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        OakError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no parent",
        ))
    })?;
    fs::create_dir_all(parent)?;

    let tmp_path = temp_sibling(path)?;

    let write_result = (|| -> Result<()> {
        let mut file = create_temp_file(&tmp_path, private)?;
        file.write_all(contents.as_ref())?;
        sync(&file)?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        #[cfg(unix)]
        sync(&File::open(parent)?)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Keep the sibling component bounded even when the destination uses NAME_MAX.
/// A random name also separates simultaneous writes to different destinations.
pub(crate) fn temp_sibling(path: &Path) -> Result<PathBuf> {
    if path.file_name().is_none() {
        return Err(OakError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no file name",
        )));
    }
    Ok(path.with_file_name(format!(".oak.tmp-{}", uuid::Uuid::new_v4())))
}

fn create_temp_file(path: &Path, private: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let file = options.open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        return Ok(file);
    }
    let _ = private;
    options.open(path)
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn ordered_writes_replace_the_file_privately() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        write_atomic_private_ordered(&path, "one").unwrap();
        write_atomic_private_ordered(&path, "two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_writers_accept_maximum_length_filename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x".repeat(255));
        write_atomic(&path, "public").unwrap();
        write_atomic_private(&path, "private").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"private");
        fs::remove_file(&path).unwrap();
        write_atomic_private_noclobber(&path, |file| {
            file.write_all(b"no clobber")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"no clobber");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_atomic_creates_and_replaces_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.txt");

        write_atomic(&path, "first").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");

        write_atomic(&path, "second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic write should not leave temp files behind: {leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_private_creates_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");

        write_atomic_private(&path, "secret").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_private_replaces_world_readable_file_with_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write_atomic_private(&path, "new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn private_noclobber_streams_and_refuses_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.oakchange");
        write_atomic_private_noclobber(&path, |file| {
            file.write_all(b"archive")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"archive");

        let error = write_atomic_private_noclobber(&path, |file| {
            file.write_all(b"replacement")?;
            Ok(())
        });
        assert!(error.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"archive");
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-")));
    }

    #[test]
    fn private_noclobber_writer_failure_removes_temp_without_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.oakchange");
        let result = write_atomic_private_noclobber(&path, |file| {
            file.write_all(b"partial")?;
            Err::<(), _>(OakError::Io(io::Error::other("injected writer failure")))
        });
        assert!(result.is_err());
        assert!(!path.exists());
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-")));
    }

    #[test]
    fn private_noclobber_sync_failure_reports_published_file_without_deleting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.oakchange");
        let error = write_atomic_private_noclobber_with_sync(
            &path,
            |file| {
                file.write_all(b"complete")?;
                Ok(())
            },
            |_| Err(io::Error::other("injected directory sync failure")),
        )
        .unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"complete");
        let message = error.to_string();
        assert!(message.contains("was published"));
        assert!(message.contains("durability is unconfirmed"));
    }

    #[test]
    fn private_noclobber_rejects_missing_parent_and_directory_destination() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing/archive.oakchange");
        assert!(write_atomic_private_noclobber(&missing, |_| Ok(())).is_err());
        assert!(!dir.path().join("missing").exists());

        let directory = dir.path().join("destination");
        fs::create_dir(&directory).unwrap();
        assert!(write_atomic_private_noclobber(&directory, |_| Ok(())).is_err());
        assert!(directory.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn private_noclobber_does_not_follow_a_destination_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("archive.oakchange");
        fs::write(&target, b"private").unwrap();
        symlink(&target, &link).unwrap();

        assert!(write_atomic_private_noclobber(&link, |file| {
            file.write_all(b"replacement")?;
            Ok(())
        })
        .is_err());
        assert_eq!(fs::read(&target).unwrap(), b"private");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn private_noclobber_has_one_winner_under_concurrent_creation() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("archive.oakchange"));
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for contents in [b"first".as_slice(), b"second".as_slice()] {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                write_atomic_private_noclobber(&path, |file| {
                    file.write_all(contents)?;
                    Ok(())
                })
            }));
        }
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let persisted = fs::read(&*path).unwrap();
        assert!(persisted == b"first" || persisted == b"second");
    }
}
