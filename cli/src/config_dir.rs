//! Oak's per-user directory: `$XDG_CONFIG_HOME/oak`, or `~/.config/oak` when
//! `XDG_CONFIG_HOME` is unset, empty or not an absolute path (the XDG rule).
//!
//! It holds everything the CLI keeps for the user rather than for one
//! repository: saved logins (`credentials`), the update-check state
//! (`version_check`) and the contact email `oak feedback` remembers
//! (`feedback.json`). Older versions also kept an update channel
//! (`update.json`) and an auto-update log and lock here; nothing reads them
//! now.
//!
//! Versions before 0.118 kept these files in `~/.oak`. [`file()`] moves a file
//! from there the first time it is asked for, so an existing login keeps
//! working after an upgrade, and removes `~/.oak` once it is empty. Anything
//! else in `~/.oak` is left alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Set by the repository's `.cargo/config.toml` for everything cargo runs.
/// Tests isolate the CLI by pointing `HOME` (or `XDG_CONFIG_HOME`) at a temp
/// dir; one that doesn't, or that calls into the CLI in-process, would
/// otherwise read, write and migrate the developer's real login.
const TEST_ISOLATION_VAR: &str = "OAK_TEST_ISOLATE_REAL_HOME";

/// `$XDG_CONFIG_HOME/oak`, else `~/.config/oak`. `None` only when the home
/// directory can't be determined and `XDG_CONFIG_HOME` isn't usable.
pub fn dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let base = match xdg {
        Some(path) => path,
        None => {
            let home = dirs::home_dir()?;
            if real_home_isolated(&home) {
                return Some(
                    std::env::temp_dir().join(format!("oak-test-config-{}", std::process::id())),
                );
            }
            home.join(".config")
        }
    };
    Some(base.join("oak"))
}

/// Under the test guard, whether `home` is the developer's real home (or,
/// off unix, where `HOME` can't redirect it, any home): such a process gets a
/// throwaway directory and never touches `~/.oak`.
fn real_home_isolated(home: &Path) -> bool {
    std::env::var_os(TEST_ISOLATION_VAR).is_some()
        && (!cfg!(unix) || crate::resolve::is_account_home(home))
}

/// `<dir>/<name>`, moving the file from the old `~/.oak/<name>` first if it
/// is only there. If the move fails the old path is returned, so the command
/// still reads and writes the user's real file, and a warning says why.
pub fn file(name: &str) -> Option<PathBuf> {
    let new = dir()?.join(name);
    if exists(&new) {
        return Some(new);
    }
    let Some(legacy) = legacy_dir() else {
        return Some(new);
    };
    let old = legacy.join(name);
    if !exists(&old) {
        return Some(new);
    }
    match move_file(&old, &new) {
        Ok(()) => {
            // Only succeeds once nothing else is left in ~/.oak.
            let _ = fs::remove_dir(&legacy);
            Some(new)
        }
        // Another process moved it first.
        Err(_) if exists(&new) => Some(new),
        Err(err) => {
            crate::output::warning(&format!(
                "could not move {} to {}: {err}. Using the old location for now.",
                old.display(),
                new.display()
            ));
            Some(old)
        }
    }
}

/// `<dir>/<name>` with no migration, for files that are recreated as needed
/// (locks).
pub fn path(name: &str) -> Option<PathBuf> {
    Some(dir()?.join(name))
}

/// Create the directory (owner-only on unix) if it doesn't exist yet.
pub fn ensure_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// The pre-0.118 `~/.oak`, unless it is a repository's metadata directory
/// (`HOME` pointed at a work tree): a repository's `.oak/credentials` holds
/// repo-scoped tokens and must never be moved out of it.
fn legacy_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    if real_home_isolated(&home) {
        return None;
    }
    let dir = home.join(".oak");
    if !dir.is_dir() || dir.join("oak.db").exists() {
        return None;
    }
    Some(dir)
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn move_file(old: &Path, new: &Path) -> io::Result<()> {
    if let Some(parent) = new.parent() {
        ensure_dir(parent)?;
    }
    match fs::rename(old, new) {
        Ok(()) => Ok(()),
        Err(_) if !exists(new) => {
            // Different filesystems (XDG_CONFIG_HOME on another volume):
            // copy, keeping permissions, then drop the original.
            fs::copy(old, new)?;
            fs::remove_file(old)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::dir;
    use super::move_file;

    // `cargo test` sets OAK_TEST_ISOLATE_REAL_HOME, so a unit test running
    // with the developer's real HOME never resolves their real config dir.
    #[cfg(unix)]
    #[test]
    fn tests_never_resolve_the_real_config_dir() {
        let home = dirs::home_dir().unwrap();
        if !crate::resolve::is_account_home(&home)
            || std::env::var_os("XDG_CONFIG_HOME").is_some_and(|v| !v.is_empty())
        {
            return;
        }
        assert!(std::env::var_os(super::TEST_ISOLATION_VAR).is_some());
        let dir = dir().unwrap();
        assert!(!dir.starts_with(&home), "{}", dir.display());
    }

    #[test]
    fn move_file_creates_parent_and_keeps_contents() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join(".oak").join("credentials");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "[]").unwrap();
        let new = temp.path().join(".config").join("oak").join("credentials");

        move_file(&old, &new).unwrap();

        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "[]");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(new.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }
}
