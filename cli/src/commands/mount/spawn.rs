//! Spawning a mount as a detached background daemon.
//!
//! The mount's virtual filesystem is served by an in-process daemon (the FUSE
//! event loop on Linux, the FSKit IPC server on macOS, the ProjFS callbacks on
//! Windows). That server lives for the life of the `oak mount __serve` process,
//! so to hand the terminal back we spawn it *detached* — in its own session, so
//! it survives the launching shell — then poll until the kernel reports the
//! path as a live mountpoint before returning.
//!
//! Both the user-facing `oak mount` driver and the Claude Code `WorktreeCreate`
//! hook use [`spawn_detached`].

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use oak_core::{OakError, Result};

use super::state::lookup_id_for;

/// How long to wait for a freshly spawned mount to become a live mountpoint
/// before giving up. Fetching the manifest + blob sizes on first mount can
/// take a few seconds on a large repo, so this is generous.
const READY_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Spawn `oak mount __serve … <spec> <dest>` as a detached background daemon
/// and block until it serves a live mountpoint at `dest`.
///
/// Idempotent: if a mount is already registered at `dest`, this is a no-op.
/// On failure (the server exits early or never comes up) the half-created
/// mount is cleaned up and the server's log is surfaced in the error.
pub fn spawn_detached(
    remote: &str,
    spec: &str,
    dest: &Path,
    team: Option<&str>,
    project: Option<&str>,
) -> Result<()> {
    // Idempotent: if a mount is already registered here, we're done.
    if lookup_id_for(dest)?.is_some() {
        return Ok(());
    }

    // Tee the detached server's chatter to a log so a failed mount leaves a
    // diagnosable trail (its stdout/stderr would otherwise be lost).
    let log_path = log_path_for(dest);
    let log = fs::File::create(&log_path)?;
    let log_err = log.try_clone()?;

    let exe = std::env::current_exe().map_err(OakError::Io)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("mount")
        .arg("__serve")
        .arg("--remote")
        .arg(remote);
    if let Some(t) = team {
        cmd.arg("--team").arg(t);
    }
    if let Some(p) = project {
        cmd.arg("--project").arg(p);
    }
    cmd.arg(spec)
        .arg(dest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(log_err));
    detach(&mut cmd);

    let mut child = cmd.spawn().map_err(OakError::Io)?;

    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if is_ready(dest)? {
            return Ok(());
        }
        // If the server died before becoming ready, surface its log rather
        // than spinning until the timeout.
        if let Some(status) = child.try_wait().map_err(OakError::Io)? {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            cleanup_failed(dest);
            return Err(OakError::Server(format!(
                "mounting {spec} at {} exited ({status}) before it came up:\n{}",
                dest.display(),
                log.trim()
            )));
        }
        if Instant::now() >= deadline {
            // Stop the still-spawning mount and leave nothing half-created.
            let _ = child.kill();
            cleanup_failed(dest);
            return Err(OakError::Server(format!(
                "timed out after {}s waiting for the mount at {} to come up",
                READY_TIMEOUT.as_secs(),
                dest.display()
            )));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Best-effort cleanup after a failed spawn, so a failed mount leaves nothing
/// behind. If the mount got far enough to register, tear it down; otherwise
/// just remove the empty dest dir `__serve` created before erroring.
fn cleanup_failed(dest: &Path) {
    match lookup_id_for(dest) {
        Ok(Some(_)) => {
            let _ = super::end(dest, true);
        }
        _ => {
            // Only remove if empty — never clobber a dir with user content.
            if let Ok(mut entries) = fs::read_dir(dest) {
                if entries.next().is_none() {
                    let _ = fs::remove_dir(dest);
                }
            }
        }
    }
}

/// Readiness signal for a spawned mount. `serve()` registers the mount in the
/// index *before* the blocking event loop, so registration alone doesn't mean
/// files are being served — confirm the path is an actual mountpoint too.
fn is_ready(dest: &Path) -> Result<bool> {
    if lookup_id_for(dest)?.is_none() {
        return Ok(false);
    }
    Ok(is_mountpoint(dest))
}

/// True once `dest` is a mountpoint distinct from its parent filesystem.
#[cfg(unix)]
fn is_mountpoint(dest: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(here), Some(parent)) = (fs::metadata(dest), dest.parent()) else {
        return false;
    };
    let Ok(up) = fs::metadata(parent) else {
        return false;
    };
    // After FUSE mounts, the mountpoint lives on a different device than the
    // directory it was mounted onto.
    here.dev() != up.dev()
}

/// ProjFS mounts onto a directory on the same NTFS volume, so the device-id
/// trick doesn't apply. Fall back to "registered and the root is readable".
#[cfg(not(unix))]
fn is_mountpoint(dest: &Path) -> bool {
    fs::read_dir(dest).is_ok()
}

/// Detach the spawned mount into its own session so it outlives the launching
/// process and doesn't catch a SIGHUP when that process group goes away.
#[cfg(unix)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `setsid` is async-signal-safe and the only thing we run in the
    // forked child before exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn detach(_cmd: &mut std::process::Command) {}

/// A per-destination log file in the system temp dir for the detached mount.
fn log_path_for(dest: &Path) -> PathBuf {
    let slug: String = dest
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    std::env::temp_dir().join(format!("oak-mount-{slug}.log"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_path_is_sanitized_and_under_temp() {
        let p = log_path_for(Path::new("/work/oaktree/oak/oak"));
        assert!(p.starts_with(std::env::temp_dir()));
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let stem = name.strip_suffix(".log").unwrap();
        assert!(stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert!(stem.contains("oak"));
    }

    #[cfg(unix)]
    #[test]
    fn plain_directory_is_not_a_mountpoint() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("sub");
        std::fs::create_dir(&dir).unwrap();
        // A freshly created dir shares its parent's device, so it must not
        // read as a live mountpoint.
        assert!(!is_mountpoint(&dir));
    }
}
