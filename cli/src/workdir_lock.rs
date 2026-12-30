use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use oak_core::{OakError, Result};

use crate::late_edits::LateEdits;

/// A process-level lock on the working directory to prevent concurrent
/// CLI write operations (commit, reset, restore, merge, pull) from
/// corrupting repository state.
///
/// The lock is released automatically when the guard is dropped, and by the
/// operating system when the process dies, however it dies.
///
/// It is two locks, taken in this order and released in the other:
///
/// 1. An OS advisory lock (`File::try_lock`: flock on Unix, LockFileEx on
///    Windows) on `wdlock.held`, a file that is never deleted. This is what
///    clients with this code exclude each other by.
/// 2. `wdlock`, a file created exclusively that holds the owner's pid. It is
///    all that clients up to 0.139 know, and what excludes them and is
///    excluded by them: whoever creates the file has the lock, and they take
///    it over only once that pid is gone.
///
/// A killed owner leaves `wdlock` behind. Whoever gets the OS lock next knows
/// that the client that held it last is gone, whatever its pid names now, so
/// before creating `wdlock` each client notes in `wdlock.held` which file it
/// is about to create (see [`HeldLock`]), and the next one deletes exactly
/// that file. A `wdlock` that isn't the noted one is an older client's, and is
/// judged by its pid as those clients judge it ([`reap_if_owner_dead`]).
///
/// Where the file system has no advisory locks, the second lock works alone.
pub struct WorkdirLock {
    lock_path: PathBuf,
    late: LateEdits,
    /// Let go of after [`Drop`] has removed the lock file.
    _held: Option<HeldLock>,
}

impl WorkdirLock {
    /// Acquire an exclusive lock on the working directory.
    /// Returns an error if another process holds the lock.
    pub fn acquire(oak_dir: &Path) -> Result<Self> {
        Self::acquire_inner(oak_dir, false)
    }

    pub(crate) fn acquire_for_switch(oak_dir: &Path) -> Result<Self> {
        let lock = Self::acquire_inner(oak_dir, true)?;
        // Recovers its own journal, not another operation's interrupted
        // update: switching would carry that torn tree to another branch.
        crate::worktree_update::ensure_none(oak_dir)?;
        crate::paused_pull::refuse_if_here(oak_dir)?;
        Ok(lock)
    }

    /// Acquire for a command that may run while a pull is paused on
    /// conflicts: one that finishes it, or that neither moves its branch nor
    /// touches files other than its conflicts.
    pub(crate) fn acquire_during_paused_pull(oak_dir: &Path) -> Result<Self> {
        let lock = Self::acquire_for_update_recovery(oak_dir)?;
        crate::worktree_update::ensure_none(oak_dir)?;
        Ok(lock)
    }

    /// Acquire for recovering an interrupted working-tree update: the one
    /// acquisition its record does not refuse. An interrupted switch still
    /// does; its journal has its own recovery.
    pub(crate) fn acquire_for_update_recovery(oak_dir: &Path) -> Result<Self> {
        let lock = Self::acquire_inner(oak_dir, true)?;
        crate::commands::switch::ensure_no_pending(oak_dir)?;
        Ok(lock)
    }

    /// Acquire for a command that reads and writes repository data but
    /// leaves the working tree alone (`oak fetch`): an interrupted update of
    /// the tree is no reason to refuse it.
    pub(crate) fn acquire_leaving_worktree(oak_dir: &Path) -> Result<Self> {
        Self::acquire_for_update_recovery(oak_dir)
    }

    /// The Oak state directory this lock guards.
    pub(crate) fn oak_dir(&self) -> &Path {
        self.lock_path.parent().unwrap_or(Path::new("."))
    }

    /// Whether the file at `path` was saved, by another program, after this
    /// lock was taken (see [`crate::late_edits`]).
    pub(crate) fn is_late(&self, path: &Path) -> bool {
        self.late.is_late(self.oak_dir(), path)
    }

    /// Tell [`Self::is_late`] that this process has just written `path`.
    pub(crate) fn wrote(&self, path: &Path) {
        self.late.wrote(path);
    }

    fn acquire_inner(oak_dir: &Path, recovery: bool) -> Result<Self> {
        fs::create_dir_all(oak_dir)?;
        let lock_path = oak_dir.join("wdlock");
        let mut held = HeldLock::try_acquire(&lock_path)?;
        if let Some(held) = &mut held {
            held.remove_leftover(&lock_path)?;
        }

        loop {
            match create_lock_file(&lock_path, held.as_mut()) {
                Ok(()) => {
                    let late = LateEdits::since(&lock_path);
                    let lock = WorkdirLock {
                        lock_path,
                        late,
                        _held: held,
                    };
                    if !recovery {
                        crate::commands::switch::ensure_no_pending(oak_dir)?;
                        // Nothing may read or rewrite a tree an interrupted
                        // update left half-written until it is recovered.
                        crate::worktree_update::ensure_none(oak_dir)?;
                        crate::paused_pull::refuse_if_here(oak_dir)?;
                    }
                    return Ok(lock);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if reap_if_owner_dead(&lock_path)? {
                        continue;
                    }
                    return Err(OakError::RepoLocked);
                }
                Err(e) => return Err(OakError::Io(e)),
            }
        }
    }

    /// Acquire an exclusive lock, waiting briefly if another live process owns
    /// it. This keeps short concurrent write operations from forcing callers
    /// into expensive process-level retry loops.
    ///
    /// Retries use jittered exponential backoff (see [`LockBackoff`]) so many
    /// waiters neither poll in lockstep nor burn CPU the owner needs. The
    /// wait never exceeds `timeout`; on expiry the typed
    /// [`OakError::RepoLocked`] is returned.
    pub fn acquire_wait(oak_dir: &Path, timeout: Duration) -> Result<Self> {
        Self::wait_for(Self::acquire, oak_dir, timeout)
    }

    /// [`Self::acquire_during_paused_pull`], waiting like
    /// [`Self::acquire_wait`].
    pub(crate) fn acquire_during_paused_pull_wait(
        oak_dir: &Path,
        timeout: Duration,
    ) -> Result<Self> {
        Self::wait_for(Self::acquire_during_paused_pull, oak_dir, timeout)
    }

    fn wait_for(
        acquire: impl Fn(&Path) -> Result<Self>,
        oak_dir: &Path,
        timeout: Duration,
    ) -> Result<Self> {
        let timeout = crate::test_waits::scaled_in_child(timeout);
        let deadline = Instant::now() + timeout;
        let mut backoff = LockBackoff::new();
        loop {
            match acquire(oak_dir) {
                Ok(lock) => return Ok(lock),
                Err(OakError::RepoLocked) => {
                    if !backoff.sleep_before(deadline) {
                        let lock_path = oak_dir.join("wdlock");
                        eprintln!(
                            "oak: gave up after {:.1}s waiting for lock {} ({})",
                            timeout.as_secs_f64(),
                            lock_path.display(),
                            describe_lock_owner(&lock_path)
                        );
                        return Err(OakError::RepoLocked);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Create `lock_path` holding this process's pid, or fail with
/// `AlreadyExists`.
///
/// With the OS lock held, the file appears with the pid already in it: written
/// under another name first, then hard-linked into place. A process killed at
/// any point then leaves either no lock file or one naming it, never an empty
/// one that says nothing about its owner.
fn create_lock_file(lock_path: &Path, held: Option<&mut HeldLock>) -> std::io::Result<()> {
    if let Some(held) = held {
        match held.link_lock_file(lock_path) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {}
            done => return done,
        }
        // No hard links here (exFAT, some network shares).
    }
    let mut file = while_being_deleted(|| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
    })?;
    // Not synced: the owner's pid means nothing after a power loss, and a
    // lock file that survives one with or without it is reaped (see
    // `stale_lock_snapshot`).
    if let Err(e) = write!(file, "{}", std::process::id()) {
        let _ = fs::remove_file(lock_path);
        return Err(e);
    }
    Ok(())
}

/// The OS lock on `<lock>.held`, released when dropped or when the process
/// dies.
///
/// The file holds a note naming the lock file its last holder created:
/// `<pid> <modification time in ns>`. The note is written before the lock file
/// appears, so there is no moment to be killed in that leaves a lock file
/// without it.
struct HeldLock {
    file: fs::File,
}

impl HeldLock {
    /// `None` where it can't be used: no advisory locks on this file system,
    /// or a file this user can't open. An error is another holder.
    fn try_acquire(lock_path: &Path) -> Result<Option<Self>> {
        let path = sibling(lock_path, ".held");
        // Another user's file can still be locked, only not written to.
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .or_else(|_| fs::File::open(&path))
        else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(fs::TryLockError::WouldBlock) => Err(OakError::RepoLocked),
            Err(fs::TryLockError::Error(_)) => Ok(None),
        }
    }

    /// Whether `snapshot` is the lock file the last holder created.
    fn noted(&mut self, snapshot: &LockSnapshot) -> bool {
        let mut note = String::new();
        let read = self
            .file
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.file.read_to_string(&mut note));
        read.is_ok()
            && snapshot
                .modified
                .is_some_and(|modified| note == lock_file_note(snapshot.contents.trim(), modified))
    }

    /// Delete the lock file the last holder left. This process has the OS
    /// lock now, so that holder is gone.
    fn remove_leftover(&mut self, lock_path: &Path) -> Result<()> {
        let leftover = match lock_snapshot(lock_path)? {
            Some(snapshot) if self.noted(&snapshot) => snapshot,
            _ => return Ok(()),
        };
        // An older client may be taking it over at this moment.
        if let Some(_reaper) = ReaperMutex::try_acquire(lock_path) {
            remove_if_unchanged(lock_path, &leftover)?;
        }
        Ok(())
    }

    fn link_lock_file(&mut self, lock_path: &Path) -> std::io::Result<()> {
        let pid = std::process::id().to_string();
        // Only the holder of the OS lock uses this name.
        let staged = sibling(lock_path, ".new");
        let _ = fs::remove_file(&staged);
        fs::write(&staged, &pid)?;
        let note = lock_file_note(&pid, fs::metadata(&staged)?.modified()?);
        // A note that can't be written costs only certainty: the lock file is
        // then judged by its pid.
        let _ = self
            .file
            .set_len(0)
            .and_then(|()| self.file.seek(SeekFrom::Start(0)))
            .and_then(|_| self.file.write_all(note.as_bytes()));
        let linked = while_being_deleted(|| fs::hard_link(&staged, lock_path));
        let _ = fs::remove_file(&staged);
        linked
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        // Closing would do, but not while a process being started still has a
        // copy of the handle.
        let _ = self.file.unlock();
    }
}

fn lock_file_note(pid: &str, modified: SystemTime) -> String {
    let nanos = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{pid} {nanos}")
}

/// `<lock><suffix>`, beside the lock file.
fn sibling(lock_path: &Path, suffix: &str) -> PathBuf {
    let mut name = lock_path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    lock_path.with_file_name(name)
}

/// Run `open` on a lock file, waiting out its deletion. Windows answers
/// "access denied" for a name whose file is being deleted, for the moment
/// until the last handle closes, which is what a waiter sees when the owner
/// lets go. One that stays denied is a real refusal and is returned.
pub(crate) fn while_being_deleted<T>(
    mut open: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut backoff = LockBackoff::new();
    loop {
        match open() {
            Err(e)
                if cfg!(windows)
                    && e.kind() == ErrorKind::PermissionDenied
                    && backoff.sleep_before(deadline) => {}
            result => return result,
        }
    }
}

/// Jittered exponential backoff for polling a file lock until a deadline.
pub(crate) struct LockBackoff {
    next: Duration,
}

impl LockBackoff {
    const INITIAL: Duration = Duration::from_millis(2);
    const MAX: Duration = Duration::from_millis(25);

    pub(crate) fn new() -> Self {
        Self {
            next: Self::INITIAL,
        }
    }

    /// Sleep for the next jittered interval, clipped to `deadline`. Returns
    /// false (without sleeping) once the deadline has passed, so the caller
    /// makes exactly one attempt at or after the deadline before giving up.
    pub(crate) fn sleep_before(&mut self, deadline: Instant) -> bool {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        // "Equal jitter": uniformly in [next/2, next].
        let half = self.next / 2;
        let jitter_nanos = u64::try_from(half.as_nanos()).unwrap_or(u64::MAX).max(1);
        let pause = half + Duration::from_nanos(random_u64() % jitter_nanos);
        thread::sleep(pause.min(deadline - now));
        self.next = (self.next * 2).min(Self::MAX);
        true
    }
}

fn random_u64() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    RandomState::new().hash_one(std::process::id())
}

/// Remove a lock file only when its recorded owner is provably gone, going by
/// its pid: all there is to go by for an older client's working-directory
/// lock, and for the credentials lock.
///
/// Returns `Ok(true)` when the caller should retry creating the lock (the
/// stale file was removed, or had already vanished) and `Ok(false)` when it
/// must treat the lock as held: a live owner, an owner whose liveness cannot
/// be determined (never treated as dead), or another reaper working on it
/// right now.
///
/// The lock itself stays a create-exclusive file holding the owner's pid, so
/// released clients that only know that protocol still exclude new ones.
/// What makes reaping safe is a companion reaper mutex: an OS advisory lock
/// (`File::try_lock`: flock on Unix, LockFileEx on Windows) on a stable
/// sibling file `<lock>.reap` that is never deleted. The kernel drops it if
/// a reaper dies, so it can never go stale itself. Under that mutex the
/// owner is judged again and the file is removed only if it is still the
/// same file (same contents and, on Unix, the same device/inode) that was
/// judged dead. Among clients with this code, check-then-remove is therefore
/// atomic: a lock another contender has just taken over is never deleted.
///
/// Known limits: a released client that predates the reaper mutex still
/// reaps without it, so a mixed old/new population retains the old race
/// between the two; and liveness is pid-based, so an owner in another pid
/// namespace (a container sharing the directory) or on another host (NFS)
/// reads as dead. If the filesystem refuses advisory locks, nothing is
/// reaped and the lock is reported as held.
pub(crate) fn reap_if_owner_dead(lock_path: &Path) -> Result<bool> {
    // Cheap unlocked pre-check: the common case is a live owner.
    if stale_lock_snapshot(lock_path)?.is_none() {
        return Ok(false);
    }
    let Some(_reaper) = ReaperMutex::try_acquire(lock_path) else {
        return Ok(false);
    };
    match stale_lock_snapshot(lock_path)? {
        Some(snapshot) => remove_if_unchanged(lock_path, &snapshot),
        None => Ok(false),
    }
}

/// Short-lived OS advisory lock serializing reapers of one lock file.
struct ReaperMutex {
    _file: fs::File,
}

impl ReaperMutex {
    const WAIT: Duration = Duration::from_millis(200);

    fn try_acquire(lock_path: &Path) -> Option<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let path = sibling(lock_path, ".reap");
        // An advisory lock needs no write access, so a companion file this
        // user cannot write (e.g. left by a one-off `sudo oak`) is opened
        // read-only rather than disabling reaping.
        let file = options
            .open(&path)
            .or_else(|_| fs::File::open(&path))
            .ok()?;
        let deadline = Instant::now() + Self::WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(Self { _file: file }),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return None,
            }
        }
    }
}

/// Describe a lock file's recorded owner for error messages.
pub(crate) fn describe_lock_owner(lock_path: &Path) -> String {
    match fs::read_to_string(lock_path) {
        Ok(contents) => match contents.trim().parse::<u32>() {
            Ok(pid) => match process_liveness(pid) {
                ProcessLiveness::Alive => format!("held by pid {pid}"),
                ProcessLiveness::Unknown => {
                    format!("held by pid {pid}, whose liveness cannot be determined")
                }
                ProcessLiveness::Dead => {
                    format!("recorded owner pid {pid} has exited; the lock is being reaped")
                }
            },
            Err(_) => "owner pid not yet recorded".to_string(),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => "now released".to_string(),
        Err(e) => format!("owner unreadable: {e}"),
    }
}

impl Drop for WorkdirLock {
    fn drop(&mut self) {
        // Only remove if we still own it (check PID)
        if let Ok(contents) = fs::read_to_string(&self.lock_path) {
            if contents.trim() == std::process::id().to_string() {
                let _ = fs::remove_file(&self.lock_path);
            }
        }
    }
}

#[derive(Debug)]
struct LockSnapshot {
    contents: String,
    len: u64,
    modified: Option<SystemTime>,
    identity: Option<FileIdentity>,
}

type FileIdentity = (u64, u64);

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_meta: &fs::Metadata) -> Option<FileIdentity> {
    None
}

/// `Some` when the lock at `lock_path` may be reaped: it vanished (empty
/// snapshot), its owner is provably dead, or it is malformed and old enough
/// to be a crashed partial acquisition.
fn stale_lock_snapshot(lock_path: &Path) -> Result<Option<LockSnapshot>> {
    let Some(snapshot) = lock_snapshot(lock_path)? else {
        return Ok(Some(LockSnapshot {
            contents: String::new(),
            len: 0,
            modified: None,
            identity: None,
        }));
    };
    let Ok(pid) = snapshot.contents.trim().parse::<u32>() else {
        // Another process may have atomically created the lockfile but not
        // written its PID yet. Treat malformed contents as locked rather than
        // deleting a live contender's lock; only reclaim it after it is old
        // enough to be a crashed partial acquisition.
        return Ok(lock_age(lock_path)
            .is_some_and(|age| age > Duration::from_secs(30))
            .then_some(snapshot));
    };
    Ok(matches!(process_liveness(pid), ProcessLiveness::Dead).then_some(snapshot))
}

/// The lock file as it is now, `None` when there is none.
fn lock_snapshot(lock_path: &Path) -> Result<Option<LockSnapshot>> {
    let meta = match while_being_deleted(|| fs::metadata(lock_path)) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(OakError::Io(e)),
    };
    let contents = match while_being_deleted(|| fs::read_to_string(lock_path)) {
        Ok(contents) => contents,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(OakError::Io(e)),
    };
    Ok(Some(LockSnapshot {
        len: meta.len(),
        modified: meta.modified().ok(),
        identity: file_identity(&meta),
        contents,
    }))
}

/// The live process holding the working-directory lock in `oak_dir`, if any.
pub(crate) fn live_holder(oak_dir: &Path) -> Option<u32> {
    let lock_path = oak_dir.join("wdlock");
    // Looked for first: trying the OS lock can get in the way of a command
    // that is about to take it.
    let snapshot = lock_snapshot(&lock_path).ok()??;
    if let Ok(Some(mut free)) = HeldLock::try_acquire(&lock_path) {
        // Left by a killed holder, whatever its pid names now.
        if free.noted(&snapshot) {
            return None;
        }
    }
    let pid = fs::read_to_string(&lock_path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    (!matches!(process_liveness(pid), ProcessLiveness::Dead)).then_some(pid)
}

/// Remove `lock_path` if it is still exactly the file `snapshot` judged
/// stale. Only called with the [`ReaperMutex`] held, which is what makes
/// the compare and the removal atomic with respect to other reapers.
fn remove_if_unchanged(lock_path: &Path, snapshot: &LockSnapshot) -> Result<bool> {
    if snapshot.modified.is_none() && snapshot.contents.is_empty() {
        return Ok(true);
    }
    let meta = match fs::metadata(lock_path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(OakError::Io(e)),
    };
    let contents = match fs::read_to_string(lock_path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(OakError::Io(e)),
    };
    if contents != snapshot.contents
        || meta.len() != snapshot.len
        || meta.modified().ok() != snapshot.modified
        || file_identity(&meta) != snapshot.identity
    {
        return Ok(false);
    }
    match fs::remove_file(lock_path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(OakError::Io(e)),
    }
}

fn lock_age(lock_path: &Path) -> Option<Duration> {
    fs::metadata(lock_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessLiveness {
    Alive,
    Dead,
    Unknown,
}

pub(crate) fn process_liveness(pid: u32) -> ProcessLiveness {
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return ProcessLiveness::Alive;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => ProcessLiveness::Dead,
            Some(libc::EPERM) => ProcessLiveness::Unknown,
            _ => ProcessLiveness::Unknown,
        }
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER};
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        unsafe {
            let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(handle) => handle,
                Err(error) => {
                    // ERROR_INVALID_PARAMETER is Windows' documented result
                    // for a PID that no longer names a process. Access denied
                    // and every unclassified failure are conservative unknowns.
                    return if error.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                        ProcessLiveness::Dead
                    } else {
                        ProcessLiveness::Unknown
                    };
                }
            };
            let mut code = 0u32;
            let result = GetExitCodeProcess(handle, &mut code);
            let _ = CloseHandle(handle);
            match result {
                Ok(()) if code == STILL_ACTIVE => ProcessLiveness::Alive,
                Ok(()) => ProcessLiveness::Dead,
                Err(_) => ProcessLiveness::Unknown,
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        ProcessLiveness::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::process::Command;

    const CHILD_ENV: &str = "OAK_WDLOCK_CONTENTION_CHILD";
    const LOCK_DIR_ENV: &str = "OAK_WDLOCK_CONTENTION_DIR";
    const READY_DIR_ENV: &str = "OAK_WDLOCK_CONTENTION_READY_DIR";
    const START_ENV: &str = "OAK_WDLOCK_CONTENTION_START";
    const STOP_ENV: &str = "OAK_WDLOCK_CONTENTION_STOP";
    const WINNERS_ENV: &str = "OAK_WDLOCK_CONTENTION_WINNERS";

    #[test]
    fn acquire_excludes_concurrent_processes() {
        if env::var_os(CHILD_ENV).is_some() {
            run_contention_child();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        fs::create_dir(&oak_dir).unwrap();
        let ready_dir = temp.path().join("ready");
        fs::create_dir(&ready_dir).unwrap();
        let start_path = temp.path().join("start");
        let stop_path = temp.path().join("stop");
        let winners_path = temp.path().join("winners");
        let child_count = 8;

        let mut children = Vec::new();
        for _ in 0..child_count {
            children.push(
                Command::new(env::current_exe().unwrap())
                    .arg("--exact")
                    .arg("workdir_lock::tests::acquire_excludes_concurrent_processes")
                    .arg("--nocapture")
                    .env(CHILD_ENV, "1")
                    .env(LOCK_DIR_ENV, &oak_dir)
                    .env(READY_DIR_ENV, &ready_dir)
                    .env(START_ENV, &start_path)
                    .env(STOP_ENV, &stop_path)
                    .env(WINNERS_ENV, &winners_path)
                    .spawn()
                    .unwrap(),
            );
        }

        let ready_deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let ready_count = fs::read_dir(&ready_dir).unwrap().count();
            if ready_count == child_count {
                break;
            }
            assert!(
                Instant::now() < ready_deadline,
                "timed out waiting for children to reach the lock barrier"
            );
            thread::sleep(Duration::from_millis(2));
        }

        fs::write(&start_path, b"go").unwrap();

        let count_deadline = Instant::now() + Duration::from_secs(60);
        while !winners_path.exists() {
            assert!(
                Instant::now() < count_deadline,
                "timed out waiting for a lock winner"
            );
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(Duration::from_millis(100));

        let winners = fs::read_to_string(&winners_path).unwrap_or_default();
        let winner_count = winners.lines().count();
        assert_eq!(
            winner_count, 1,
            "exactly one process should acquire the lock, got {winner_count}: {winners:?}"
        );

        fs::write(&stop_path, b"stop").unwrap();
        for mut child in children {
            let status = child.wait().unwrap();
            assert!(status.success(), "contention child failed: {status}");
        }
    }

    #[test]
    fn acquire_wait_on_live_owner_is_bounded_and_typed() {
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        let held = WorkdirLock::acquire(&oak_dir).unwrap();

        let started = Instant::now();
        let result = WorkdirLock::acquire_wait(&oak_dir, Duration::from_millis(200));
        let waited = started.elapsed();

        assert!(matches!(result, Err(OakError::RepoLocked)));
        assert!(waited >= Duration::from_millis(200), "{waited:?}");
        assert!(waited < Duration::from_secs(30), "{waited:?}");
        drop(held);
        WorkdirLock::acquire_wait(&oak_dir, Duration::from_millis(200)).unwrap();
    }

    fn exited_pid() -> u32 {
        let mut child = Command::new(env::current_exe().unwrap())
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        pid
    }

    /// Adopted from independent QA (QA-L8 F1, qa_l8_toctou): contenders that
    /// race to reap the same dead-owner lock must never both end up holding
    /// it. `OAK_TEST_REAP_ROUNDS` raises the round count for stress runs.
    #[test]
    fn concurrent_reapers_of_a_dead_owner_lock_never_double_acquire() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let rounds: usize = env::var("OAK_TEST_REAP_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100);
        let threads = 8;
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        fs::create_dir_all(&oak_dir).unwrap();
        let lock_path = oak_dir.join("wdlock");
        let dead = exited_pid();
        let mut double_rounds = 0;
        let mut acquisitions = 0;
        for _ in 0..rounds {
            let _ = fs::remove_file(&lock_path);
            fs::write(&lock_path, dead.to_string()).unwrap();
            let barrier = Arc::new(Barrier::new(threads));
            let holders = Arc::new(AtomicUsize::new(0));
            let max_holders = Arc::new(AtomicUsize::new(0));
            let acquired = Arc::new(AtomicUsize::new(0));
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let barrier = Arc::clone(&barrier);
                    let holders = Arc::clone(&holders);
                    let max_holders = Arc::clone(&max_holders);
                    let acquired = Arc::clone(&acquired);
                    let oak_dir = oak_dir.clone();
                    thread::spawn(move || {
                        barrier.wait();
                        if let Ok(lock) = WorkdirLock::acquire(&oak_dir) {
                            let now = holders.fetch_add(1, Ordering::SeqCst) + 1;
                            max_holders.fetch_max(now, Ordering::SeqCst);
                            acquired.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(3));
                            holders.fetch_sub(1, Ordering::SeqCst);
                            drop(lock);
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
            acquisitions += acquired.load(Ordering::SeqCst);
            if max_holders.load(Ordering::SeqCst) > 1 {
                double_rounds += 1;
            }
        }
        eprintln!(
            "reap stress: rounds={rounds} threads={threads} acquisitions={acquisitions} double_acquire_rounds={double_rounds}"
        );
        assert!(acquisitions >= rounds, "every round must reap and acquire");
        assert_eq!(
            double_rounds, 0,
            "stale-lock reaping let two holders acquire concurrently"
        );
    }

    #[test]
    fn lock_owner_description_names_the_recorded_pid() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("wdlock");
        assert_eq!(describe_lock_owner(&lock_path), "now released");
        let me = std::process::id();
        fs::write(&lock_path, format!("{me}\n")).unwrap();
        assert_eq!(describe_lock_owner(&lock_path), format!("held by pid {me}"));
        let dead = exited_pid();
        fs::write(&lock_path, dead.to_string()).unwrap();
        assert_eq!(
            describe_lock_owner(&lock_path),
            format!("recorded owner pid {dead} has exited; the lock is being reaped")
        );
        fs::write(&lock_path, "").unwrap();
        assert_eq!(
            describe_lock_owner(&lock_path),
            "owner pid not yet recorded"
        );
    }

    #[test]
    fn live_owner_is_never_reaped_and_reaper_mutex_file_is_stable() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("wdlock");
        fs::write(&lock_path, std::process::id().to_string()).unwrap();
        assert!(!reap_if_owner_dead(&lock_path).unwrap());
        assert!(lock_path.exists());

        fs::write(&lock_path, exited_pid().to_string()).unwrap();
        assert!(reap_if_owner_dead(&lock_path).unwrap());
        assert!(!lock_path.exists());
        // The advisory-lock companion is never deleted, so it cannot race.
        let reap_path = temp.path().join("wdlock.reap");
        assert!(reap_path.exists());

        // A companion this user cannot write still serves as the mutex.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&reap_path, fs::Permissions::from_mode(0o400)).unwrap();
            fs::write(&lock_path, exited_pid().to_string()).unwrap();
            assert!(reap_if_owner_dead(&lock_path).unwrap());
            assert!(!lock_path.exists());
        }
    }

    #[test]
    fn backoff_never_sleeps_past_the_deadline() {
        // At its longest a pause is 12.5 to 25 ms, so one not cut to a deadline
        // 3 ms away ends more than 9 ms late. A loaded machine wakes a thread
        // that late now and then, never every time.
        let mut backoff = LockBackoff {
            next: LockBackoff::MAX,
        };
        let least_overshoot = (0..100)
            .map(|_| {
                let deadline = Instant::now() + Duration::from_millis(3);
                backoff.sleep_before(deadline);
                Instant::now().saturating_duration_since(deadline)
            })
            .min()
            .unwrap();
        assert!(
            least_overshoot < Duration::from_millis(9),
            "{least_overshoot:?}"
        );
        assert_eq!(backoff.next, LockBackoff::MAX, "pauses stop growing");
        assert!(!backoff.sleep_before(Instant::now()));
    }

    #[test]
    fn acquire_creates_missing_lock_directory() {
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join("nested/.oak");
        assert!(!oak_dir.exists());

        let lock = WorkdirLock::acquire(&oak_dir).unwrap();

        assert!(oak_dir.is_dir());
        assert!(oak_dir.join("wdlock").is_file());
        drop(lock);
        assert!(!oak_dir.join("wdlock").exists());
    }

    #[test]
    fn exited_process_lock_is_recoverable_without_treating_unknown_as_dead() {
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        fs::create_dir(&oak_dir).unwrap();
        let mut child = Command::new(env::current_exe().unwrap())
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        fs::write(oak_dir.join("wdlock"), pid.to_string()).unwrap();

        let lock = WorkdirLock::acquire(&oak_dir).unwrap();
        drop(lock);
        assert!(!oak_dir.join("wdlock").exists());
    }

    /// Take the lock in another process and return once that process, still
    /// holding it, has been killed.
    fn kill_a_holder(oak_dir: &Path) -> u32 {
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "workdir_lock::tests::a_killed_holder_lets_go_at_once",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(LOCK_DIR_ENV, oak_dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(30);
        while fs::read_to_string(oak_dir.join("wdlock")).ok() != Some(pid.to_string()) {
            assert!(Instant::now() < deadline, "the child never took the lock");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(matches!(
            WorkdirLock::acquire(oak_dir),
            Err(OakError::RepoLocked)
        ));
        child.kill().unwrap();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn a_killed_holder_lets_go_at_once() {
        if env::var_os(CHILD_ENV).is_some() {
            let oak_dir = PathBuf::from(env::var_os(LOCK_DIR_ENV).unwrap());
            let _lock = WorkdirLock::acquire(&oak_dir).unwrap();
            thread::sleep(Duration::from_secs(60));
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        kill_a_holder(&oak_dir);
        assert!(oak_dir.join("wdlock").exists());
        drop(WorkdirLock::acquire(&oak_dir).unwrap());
        assert!(!oak_dir.join("wdlock").exists());
        assert!(!oak_dir.join("wdlock.new").exists());
    }

    /// The pid a killed holder recorded may name something else by now. Its
    /// lock file is told by the note, not by the pid.
    #[test]
    fn a_lock_left_by_a_killed_holder_is_taken_over_even_when_its_pid_is_alive() {
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        let lock_path = oak_dir.join("wdlock");
        // What a killed holder with a pid now in use (this process's) leaves:
        // its lock file, its note, and no OS lock.
        let leave_behind = || {
            let mut lock = WorkdirLock::acquire(&oak_dir).unwrap();
            lock.lock_path = temp.path().join("not removed");
        };
        leave_behind();
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            std::process::id().to_string()
        );
        assert_eq!(live_holder(&oak_dir), None);
        drop(WorkdirLock::acquire(&oak_dir).unwrap());
        assert!(!lock_path.exists());

        // The same, but the file there is one an older client made since.
        leave_behind();
        fs::remove_file(&lock_path).unwrap();
        next_tick();
        fs::write(&lock_path, std::process::id().to_string()).unwrap();
        next_tick();
        assert!(matches!(
            WorkdirLock::acquire(&oak_dir),
            Err(OakError::RepoLocked)
        ));
        assert_eq!(live_holder(&oak_dir), Some(std::process::id()));
        assert!(lock_path.exists());
    }

    /// Where a test's older and newer clients are both this process, only the
    /// time tells the older one's file from the one the newer one noted, also
    /// when the newer one was refused. Windows' clock moves in steps of up to
    /// 16 ms.
    fn next_tick() {
        thread::sleep(Duration::from_millis(20));
    }

    /// The protocol of clients up to 0.139: create `wdlock` exclusively, then
    /// write the pid.
    fn older_client_acquires(lock_path: &Path) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)?;
        write!(file, "{}", std::process::id())
    }

    #[test]
    fn older_and_newer_clients_exclude_each_other() {
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        let lock_path = oak_dir.join("wdlock");

        // Held by a newer client: the older one finds the file, its owner's
        // bare pid in it from the start, and that owner alive.
        let newer = WorkdirLock::acquire(&oak_dir).unwrap();
        assert_eq!(
            older_client_acquires(&lock_path).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        let pid: u32 = fs::read_to_string(&lock_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(process_liveness(pid), ProcessLiveness::Alive);
        drop(newer);

        // Held by an older client: the newer one is refused, also in the
        // moment before the pid is written, and leaves the file alone.
        fs::write(&lock_path, "").unwrap();
        assert!(matches!(
            WorkdirLock::acquire(&oak_dir),
            Err(OakError::RepoLocked)
        ));
        fs::remove_file(&lock_path).unwrap();
        next_tick();
        older_client_acquires(&lock_path).unwrap();
        for _ in 0..2 {
            next_tick();
            assert!(matches!(
                WorkdirLock::acquire(&oak_dir),
                Err(OakError::RepoLocked)
            ));
        }
        assert!(lock_path.exists());
        fs::remove_file(&lock_path).unwrap();
        drop(WorkdirLock::acquire(&oak_dir).unwrap());

        // A newer client that was killed: the older one goes by the pid.
        kill_a_holder(&oak_dir);
        assert!(reap_if_owner_dead(&lock_path).unwrap());
        older_client_acquires(&lock_path).unwrap();
    }

    /// Where hard links don't work the lock file is written in place, as
    /// before.
    #[test]
    fn locks_without_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let oak_dir = temp.path().join(".oak");
        // Nothing can be staged under this name.
        fs::create_dir_all(oak_dir.join("wdlock.new/in the way")).unwrap();
        let lock = WorkdirLock::acquire(&oak_dir).unwrap();
        assert_eq!(
            fs::read_to_string(oak_dir.join("wdlock")).unwrap(),
            std::process::id().to_string()
        );
        assert!(matches!(
            WorkdirLock::acquire(&oak_dir),
            Err(OakError::RepoLocked)
        ));
        drop(lock);
        assert!(!oak_dir.join("wdlock").exists());
    }

    fn run_contention_child() {
        let oak_dir = PathBuf::from(env::var_os(LOCK_DIR_ENV).unwrap());
        let ready_dir = PathBuf::from(env::var_os(READY_DIR_ENV).unwrap());
        let start_path = PathBuf::from(env::var_os(START_ENV).unwrap());
        let stop_path = PathBuf::from(env::var_os(STOP_ENV).unwrap());
        let winners_path = PathBuf::from(env::var_os(WINNERS_ENV).unwrap());
        fs::write(
            ready_dir.join(std::process::id().to_string()),
            std::process::id().to_string(),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(60);
        while !start_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for start file"
            );
            thread::sleep(Duration::from_millis(2));
        }

        match WorkdirLock::acquire(&oak_dir) {
            Ok(_lock) => {
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&winners_path)
                    .unwrap();
                writeln!(file, "{}", std::process::id()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(60);
                while !stop_path.exists() {
                    assert!(Instant::now() < deadline, "timed out waiting for stop file");
                    thread::sleep(Duration::from_millis(2));
                }
            }
            Err(OakError::RepoLocked) => {}
            Err(e) => panic!("unexpected lock error: {e}"),
        }
    }
}
