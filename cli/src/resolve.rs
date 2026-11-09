use std::fs;
use std::path::{Path, PathBuf};

use oak_core::{GitRepository, Repository, SqliteRepository};
use oak_core::{OakError, Result};

/// Which storage backend `RepoContext` is wired to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// Native Oak repo: state lives in `.oak/oak.db`.
    Sqlite,
    /// Git-backed repo: state lives in `<git_dir>` (refs, objects), with Oak-only
    /// sidecar files in `<git_dir>/oak/`.
    Git {
        /// The `.git` directory (or bare repo path).
        git_dir: PathBuf,
    },
}

/// Context for repo operations.
///
/// `oak_dir` is the path reserved for Oak-internal sidecar files (workdir lock,
/// MERGE_HEAD, etc.). For the SQLite backend it's `.oak/`; for the git backend
/// it's `<git_dir>/oak/` and may not exist until a write path needs it.
#[derive(Debug, Clone)]
pub struct RepoContext {
    pub oak_dir: PathBuf,
    pub work_tree: PathBuf,
    pub backend: Backend,
}

impl RepoContext {
    /// Path to the SQLite database. Errors if the backend isn't SQLite — this
    /// guards against commands that bypass `open()` and accidentally create an
    /// empty `oak.db` inside a git-backed repo's sidecar dir.
    pub fn db_path(&self) -> Result<PathBuf> {
        crate::commands::switch::ensure_no_pending(&self.oak_dir)?;
        match &self.backend {
            Backend::Sqlite => Ok(self.oak_dir.join("oak.db")),
            Backend::Git { .. } => Err(OakError::Unsupported {
                backend: "git",
                op: "db_path",
            }),
        }
    }

    /// Open the underlying `Repository` for this context.
    ///
    /// Returns a `Box<dyn Repository>` so callers don't need to branch on backend.
    /// Commands that depend on a feature unique to one backend should check
    /// `repo.capabilities()` and fail with a clear message.
    pub fn open(&self) -> Result<Box<dyn Repository>> {
        crate::commands::switch::ensure_no_pending(&self.oak_dir)?;
        self.open_for_switch()
    }

    pub(crate) fn open_for_switch(&self) -> Result<Box<dyn Repository>> {
        match &self.backend {
            Backend::Sqlite => Ok(Box::new(SqliteRepository::open(
                &self.oak_dir.join("oak.db"),
            )?)),
            Backend::Git { git_dir } => Ok(Box::new(GitRepository::open(git_dir, &self.oak_dir)?)),
        }
    }
}

/// Resolve the repository context from the given path.
///
/// Walks up the directory tree from `path`, returning the first ancestor that
/// contains a repository marker. At each ancestor, resolution prefers a
/// native Oak repo over a git-backed one:
/// 1. `<ancestor>/.oak/` — native Oak repo.
/// 2. `<ancestor>/.git/` — git-backed repo; Oak sidecar dir is `<ancestor>/.git/oak/`.
///
/// This lets users invoke oak commands from any subdirectory of a repo, the
/// same way `git` does. Git-backed resolution returns the sidecar path without
/// creating it, so read-only commands stay filesystem-pure. Returns
/// `RepoNotFound` if no ancestor has either marker.
pub fn resolve(path: &Path) -> Result<RepoContext> {
    // Canonicalize so `..` and symlinks don't confuse the walk. If the exact
    // path doesn't exist, anchor resolution at the nearest existing ancestor
    // rather than walking a raw path chain.
    let start = canonical_resolution_start(path)?;
    // `$HOME/.oak` is Oak's *global* state directory (credentials, mounts,
    // server-data, a shared oak.db) — not a repository. If we let the walk
    // treat it as a repo root, running an oak command from `$HOME` (or any
    // dir that has no repo of its own) would resolve to home and then try to
    // scan the entire home tree, blowing up on the first TCC-protected
    // subdirectory with "Operation not permitted". Skip it explicitly.
    let home = dirs::home_dir().and_then(|h| fs::canonicalize(h).ok());
    let mut current: &Path = &start;
    loop {
        let oak_dir = current.join(".oak");
        if oak_dir.is_dir() && home.as_deref() != Some(current) {
            if oak_dir.join("CLONE_IN_PROGRESS").exists() {
                return Err(OakError::Server(format!(
                    "Oak clone at {} was interrupted before it finished publishing a usable repository. \
                     Remove this directory and re-run `oak clone`.",
                    current.display()
                )));
            }
            // A `.oak/` directory without its database is an empty or partial
            // marker, not a repository. Opening it would *create* `oak.db`,
            // so even read-only commands like `oak status` would mutate the
            // directory and then report a healthy-looking empty repo. Treat it
            // as not-a-repo here (a sibling `.git` still resolves as a
            // git-backed repo below) and never walk past it to a parent repo.
            if !oak_dir.join("oak.db").is_file() {
                if current.join(".git").exists() {
                    let git_dir = current.join(".git");
                    return Ok(RepoContext {
                        oak_dir: git_dir.join("oak"),
                        work_tree: current.to_path_buf(),
                        backend: Backend::Git { git_dir },
                    });
                }
                return Err(OakError::RepoNotFound);
            }
            return Ok(RepoContext {
                oak_dir,
                work_tree: current.to_path_buf(),
                backend: Backend::Sqlite,
            });
        }

        let git_dir = current.join(".git");
        if git_dir.exists() {
            let sidecar = git_dir.join("oak");
            return Ok(RepoContext {
                oak_dir: sidecar,
                work_tree: current.to_path_buf(),
                backend: Backend::Git { git_dir },
            });
        }

        match current.parent() {
            Some(p) if p != current => current = p,
            _ => return Err(OakError::RepoNotFound),
        }
    }
}

/// The nearest ancestor of `path` (inclusive) whose `.oak/` exists but has
/// no `oak.db`, i.e. the incomplete marker that made [`resolve`] stop with
/// `RepoNotFound`. `$HOME/.oak` (global state) is never reported.
pub fn incomplete_oak_root(path: &Path) -> Option<PathBuf> {
    let start = canonical_resolution_start(path).ok()?;
    let home = dirs::home_dir().and_then(|h| fs::canonicalize(h).ok());
    for current in start.ancestors() {
        let oak_dir = current.join(".oak");
        if oak_dir.is_dir() && home.as_deref() != Some(current) {
            return (!oak_dir.join("oak.db").is_file()).then(|| current.to_path_buf());
        }
        if current.join(".git").exists() {
            return None;
        }
    }
    None
}

/// Whether `path` is the user's home directory, whose `.oak/` is Oak's
/// global state directory and must never become a repository root.
pub fn is_home_dir(path: &Path) -> bool {
    let Some(home) = dirs::home_dir().and_then(|h| fs::canonicalize(h).ok()) else {
        return false;
    };
    fs::canonicalize(path).is_ok_and(|path| path == home)
}

fn canonical_resolution_start(path: &Path) -> Result<PathBuf> {
    if let Ok(path) = fs::canonicalize(path) {
        return Ok(path);
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(OakError::Io)?.join(path)
    };

    for ancestor in absolute.ancestors().skip(1) {
        if ancestor.exists() {
            return fs::canonicalize(ancestor).map_err(OakError::Io);
        }
    }

    std::env::current_dir()
        .map_err(OakError::Io)
        .and_then(|cwd| fs::canonicalize(cwd).map_err(OakError::Io))
}

#[cfg(test)]
mod tests {
    use super::{canonical_resolution_start, resolve};
    use oak_core::OakError;

    #[test]
    fn interrupted_clone_marker_refuses_repo_resolution() {
        let temp = tempfile::TempDir::new().unwrap();
        let oak_dir = temp.path().join(".oak");
        std::fs::create_dir(&oak_dir).unwrap();
        std::fs::write(oak_dir.join("CLONE_IN_PROGRESS"), "still cloning\n").unwrap();

        let err = resolve(temp.path()).unwrap_err();

        assert!(
            err.to_string().contains("clone")
                && err.to_string().contains("interrupted")
                && err.to_string().contains("re-run `oak clone`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn regular_oak_file_is_not_a_repo_marker() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join(".oak"), "not a repository\n").unwrap();

        let err = resolve(temp.path()).unwrap_err();

        assert!(
            matches!(err, OakError::RepoNotFound),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn empty_oak_dir_is_not_a_repo_and_is_not_mutated() {
        let temp = tempfile::TempDir::new().unwrap();
        let oak_dir = temp.path().join(".oak");
        std::fs::create_dir(&oak_dir).unwrap();

        let err = resolve(temp.path()).unwrap_err();

        assert!(
            matches!(err, OakError::RepoNotFound),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read_dir(&oak_dir).unwrap().count(), 0);
    }

    #[test]
    fn empty_oak_dir_beside_git_resolves_git_backend() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(temp.path().join(".oak")).unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();

        let ctx = resolve(temp.path()).unwrap();

        assert!(matches!(ctx.backend, super::Backend::Git { .. }));
    }

    #[test]
    fn nonexistent_path_resolution_starts_at_canonical_existing_ancestor() {
        let temp = tempfile::TempDir::new().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let start = canonical_resolution_start(&real.join("missing/child")).unwrap();

        assert_eq!(start, std::fs::canonicalize(&real).unwrap());
    }
}
