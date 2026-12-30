//! Helpers for translating user-supplied paths into repo-root-relative paths.
//!
//! Oak commands accept paths from the CLI that may be:
//! - absolute, or
//! - relative to the current working directory (which may be a subdirectory
//!   of the repo, since `resolve()` walks up to find the repo root).
//!
//! Internally, almost everything wants the path as repo-root-relative. These
//! helpers do that translation while also handling the macOS `/tmp` →
//! `/private/tmp` symlink (resolved via `canonicalize`) and paths that don't
//! exist yet (canonicalize the parent and re-attach the leaf).

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// [`std::fs::canonicalize`], in the spelling people and other programs use.
///
/// On Windows the standard library answers `\\?\C:\work`, which `cmd` can't
/// `cd` to, git and most editors don't take, and never starts with a path the
/// user typed. This gives `C:\work` (and `\\server\share` for a network
/// share). The standard library puts the prefix back itself for a path that
/// is too long without it. Every canonical path in the CLI comes from here, so
/// they compare with each other.
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let path = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    let path = without_verbatim_prefix(path);
    Ok(path)
}

#[cfg(windows)]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    // Only the prefix makes a name like `nul` or `dir.` mean itself.
    let needs_prefix = components.clone().any(|component| match component {
        Component::Normal(name) => name
            .to_str()
            .is_none_or(|name| oak_core::windows_name_problem(name).is_some()),
        _ => false,
    });
    if needs_prefix {
        return path;
    }
    let mut plain = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut root = std::ffi::OsString::from(r"\\");
            root.push(server);
            root.push(r"\");
            root.push(share);
            PathBuf::from(root)
        }
        _ => return path,
    };
    plain.push(components.as_path());
    plain
}

/// A path relative to the work tree, spelled as trees store it: with `/`,
/// where Windows joins with `\`. Comparing the two spellings makes every
/// tracked file in a folder look untracked. `None` for a name that isn't
/// UTF-8, which is never a tracked path.
pub fn tree_path(relative: &Path) -> Option<Cow<'_, str>> {
    relative.to_str().map(|path| slashed(path.into()))
}

/// [`tree_path`] for showing: a name that isn't UTF-8 comes out approximate.
pub fn tree_path_lossy(relative: &Path) -> Cow<'_, str> {
    slashed(relative.to_string_lossy())
}

fn slashed(path: Cow<'_, str>) -> Cow<'_, str> {
    if cfg!(windows) && path.contains('\\') {
        path.replace('\\', "/").into()
    } else {
        path
    }
}

/// Resolve `input` against `cwd`, then strip `work_tree` to yield a
/// repo-root-relative path. Falls back to a best-effort `PathBuf` if the
/// input lies outside the repo — callers that need to reject out-of-repo
/// inputs should use [`repo_relative_str`] instead.
pub fn repo_relative(cwd: &Path, work_tree: &Path, input: &Path) -> PathBuf {
    let canonical = canonicalize_in(work_tree, &absolutize(cwd, input));
    canonical
        .strip_prefix(work_tree)
        .map(|r| r.to_path_buf())
        .unwrap_or(canonical)
}

/// Like [`repo_relative`] but returns the path as a forward-slash string,
/// erroring if the path is not inside `work_tree`. Use this for callers that
/// send the path off-machine (e.g., the file-locks API) where an out-of-repo
/// path is meaningless.
pub fn repo_relative_str(cwd: &Path, work_tree: &Path, input: &str) -> oak_core::Result<String> {
    let abs = absolutize(cwd, Path::new(input));
    let canonical = canonicalize_in(work_tree, &abs);
    let stripped = canonical.strip_prefix(work_tree).map_err(|_| {
        oak_core::OakError::Config(format!("path '{input}' is not inside the repository"))
    })?;
    Ok(stripped.to_string_lossy().replace('\\', "/"))
}

fn absolutize(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// [`canonicalize_lenient`], except that a symlink in `work_tree` is itself,
/// not what it points at: it is a tracked file of its own, and `oak restore
/// LINK` must not discard edits to another file.
fn canonicalize_in(work_tree: &Path, p: &Path) -> PathBuf {
    if std::fs::symlink_metadata(p).is_ok_and(|md| md.file_type().is_symlink()) {
        if let (Some(parent), Some(leaf)) = (p.parent(), p.file_name()) {
            if let Ok(parent) = canonicalize(parent) {
                if parent.starts_with(work_tree) {
                    return parent.join(leaf);
                }
            }
        }
    }
    canonicalize_lenient(p)
}

/// Canonicalize `p` if it exists; otherwise canonicalize its parent and
/// re-attach the file name. This lets us resolve symlinks (notably macOS's
/// `/tmp` → `/private/tmp`) for paths that point at not-yet-created files
/// (e.g., a file about to be created).
fn canonicalize_lenient(p: &Path) -> PathBuf {
    if let Ok(c) = canonicalize(p) {
        return c;
    }
    if let (Some(parent), Some(leaf)) = (p.parent(), p.file_name()) {
        if let Ok(c) = canonicalize(parent) {
            return c.join(leaf);
        }
    }
    normalize_lexically(p)
}

fn normalize_lexically(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in p.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{canonicalize, repo_relative, repo_relative_str};

    #[test]
    fn repo_relative_str_rejects_escape_through_missing_parent() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = canonicalize(temp.path()).unwrap();

        let err = repo_relative_str(&root, &root, "missing-parent/../../outside-the-repo.txt")
            .unwrap_err();

        assert!(
            err.to_string().contains("not inside the repository"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_relative_str_rejects_escape_through_symlink_parent() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let outside_dir = temp.path().join("outside-dir");
        std::fs::create_dir(&outside_dir).unwrap();
        symlink(&outside_dir, root.join("link")).unwrap();
        let root = canonicalize(root).unwrap();

        let err = repo_relative_str(&root, &root, "link/../outside-the-repo.txt").unwrap_err();

        assert!(
            err.to_string().contains("not inside the repository"),
            "unexpected error: {err}"
        );
    }

    /// A link that dangles, points out of the repository, or at a tracked
    /// folder is the link; what lies beyond one is where it leads.
    #[cfg(unix)]
    #[test]
    fn a_symlink_in_the_repo_is_named_as_itself() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::TempDir::new().unwrap();
        let base = canonicalize(temp.path()).unwrap();
        let root = base.join("repo");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file"), "").unwrap();
        for (link, to) in [("gone", "nowhere"), ("out", ".."), ("in", "dir")] {
            symlink(to, root.join(link)).unwrap();
            assert_eq!(repo_relative_str(&root, &root, link).unwrap(), link);
        }
        let through = repo_relative_str(&root, &root, "in/file").unwrap();
        assert_eq!(through, "dir/file");
        // A way into the repository from outside is still followed.
        symlink(root.join("dir"), base.join("way-in")).unwrap();
        let way_in = repo_relative_str(&base, &root, "way-in").unwrap();
        assert_eq!(way_in, "dir");
    }

    #[test]
    fn repo_relative_str_resolves_relative_and_absolute_inputs_from_a_subdirectory() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let cwd = root.join("a/b");

        // Not-yet-created leaf, relative with `..`, and absolute inside the repo.
        let relative = repo_relative_str(&cwd, &root, "../new.txt").unwrap();
        assert_eq!(relative, "a/new.txt");
        let absolute = root.join("top.txt");
        let absolute = repo_relative_str(&cwd, &root, absolute.to_str().unwrap()).unwrap();
        assert_eq!(absolute, "top.txt");
    }

    #[test]
    fn repo_relative_str_rejects_a_sibling_directory_sharing_the_root_prefix() {
        let temp = tempfile::TempDir::new().unwrap();
        let base = canonicalize(temp.path()).unwrap();
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(base.join("repo-evil")).unwrap();

        let err = repo_relative_str(&root, &root, "../repo-evil/file.txt").unwrap_err();

        assert!(
            err.to_string().contains("not inside the repository"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn repo_relative_falls_back_to_the_resolved_path_outside_the_repo() {
        let temp = tempfile::TempDir::new().unwrap();
        let base = canonicalize(temp.path()).unwrap();
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();

        let outside = repo_relative(&root, &root, std::path::Path::new("../elsewhere.txt"));

        assert_eq!(outside, base.join("elsewhere.txt"));
    }
}
