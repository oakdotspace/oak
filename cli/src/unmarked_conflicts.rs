//! Conflicts of a paused pull that leave no markers in a file: a binary, a
//! symlink, a file deleted on one side and changed on the other, and so on.
//!
//! `oak pull` writes one side of each and can't tell from the disk whether
//! that is what the user wants, so each needs a decision, recorded in
//! `.oak/SYNC_STATE`: `oak conflict take` (either side), `oak conflict
//! resolved` (what is on disk now), or `oak restore` of that path. Until then
//! `oak pull --continue` refuses ([`undecided`]).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use oak_core::{
    Hash, Manifest, ManifestEntry, OakError, Repository, Result, SqliteRepository, TreeEntryKind,
};
use serde::{Deserialize, Serialize};

use crate::commands::conflict::TakeSide;
use crate::materialize::{apply_manifest, ApplyOpts, DeleteScope};
use crate::output::shell_quote;
use crate::workdir_lock::WorkdirLock;

/// Why a conflict has no markers, or needs a decision besides them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Unmarked {
    Binary,
    Symlink,
    /// Deleted on the branch, changed on the parent.
    DeletedByOurs,
    /// Changed on the branch, deleted on the parent.
    DeletedByTheirs,
    /// Both sides changed the file's mode, differently.
    Mode,
    /// A file on one side, a folder on the other. The conflict is everything
    /// at and under the path.
    FileOrFolder,
    /// Recorded by a version that did not say why, or a merge without one
    /// clear starting point.
    #[serde(other)]
    Other,
}

impl Unmarked {
    /// The file can have conflict markers besides needing this decision.
    pub(crate) fn has_markers(self) -> bool {
        self == Unmarked::Mode
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Unmarked::Binary => "binary",
            Unmarked::Symlink => "symlink",
            Unmarked::DeletedByOurs => "deleted_by_ours",
            Unmarked::DeletedByTheirs => "deleted_by_theirs",
            Unmarked::Mode => "mode",
            Unmarked::FileOrFolder => "file_or_folder",
            Unmarked::Other => "other",
        }
    }

    /// What happened, and what `oak pull` left on disk.
    pub(crate) fn describe(self, branch: &str, parent: &str) -> String {
        match self {
            Unmarked::Binary => format!("binary, changed on both; '{branch}' version on disk"),
            Unmarked::Symlink => {
                format!("symlink, changed on both; '{branch}' version on disk")
            }
            Unmarked::DeletedByOurs => {
                format!("deleted on '{branch}', changed on '{parent}'; changed file on disk")
            }
            Unmarked::DeletedByTheirs => {
                format!("changed on '{branch}', deleted on '{parent}'; changed file on disk")
            }
            Unmarked::Mode => format!("file mode changed on both; '{branch}' mode on disk"),
            Unmarked::FileOrFolder => {
                format!("a file on one side, a folder on the other; '{branch}' version on disk")
            }
            Unmarked::Other => "both sides changed it; one version on disk".to_string(),
        }
    }
}

/// The part of `.oak/SYNC_STATE` this module reads.
#[derive(Default, Deserialize)]
struct Recorded {
    merged_manifest_hash: String,
    conflict_paths: Vec<String>,
    unmarked: Option<BTreeMap<String, Unmarked>>,
    #[serde(default)]
    decided: Vec<String>,
}

fn recorded(root: &Path) -> Result<Option<Recorded>> {
    match fs::read_to_string(root.join(".oak/SYNC_STATE")) {
        Ok(raw) => serde_json::from_str(&raw).map(Some).map_err(|e| {
            OakError::MergeFailed(format!("invalid sync state '.oak/SYNC_STATE': {e}"))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Every conflict of the paused pull that has no markers, decided or not.
pub(crate) fn all(root: &Path, repo: &dyn Repository) -> Result<BTreeMap<String, Unmarked>> {
    let Some(state) = recorded(root)? else {
        return Ok(BTreeMap::new());
    };
    if let Some(unmarked) = state.unmarked {
        return Ok(unmarked);
    }
    // Paused by an older version: the merge result it wrote says which of
    // the conflicts got markers.
    let Some(merged) = repo.get_manifest(&Hash(state.merged_manifest_hash))? else {
        return Ok(BTreeMap::new());
    };
    let mut unmarked = BTreeMap::new();
    for path in state.conflict_paths {
        let Some(entry) = merged.get(&path) else {
            continue;
        };
        let content = repo.worktree_content(&path, &entry.blob_hash)?;
        let marked = content.is_none_or(|bytes| {
            String::from_utf8(bytes)
                .is_ok_and(|text| crate::commands::merge::content_has_conflict_markers(&text))
        });
        if !marked {
            unmarked.insert(path, Unmarked::Other);
        }
    }
    Ok(unmarked)
}

/// The conflicts without markers the user has not decided yet.
pub(crate) fn undecided(root: &Path, repo: &dyn Repository) -> Result<BTreeMap<String, Unmarked>> {
    let mut unmarked = all(root, repo)?;
    if let Some(state) = recorded(root)? {
        for path in &state.decided {
            unmarked.remove(path);
        }
    }
    Ok(unmarked)
}

/// Record that the user decided `paths`.
pub(crate) fn decide(root: &Path, paths: &[String]) -> Result<()> {
    let state_path = root.join(".oak/SYNC_STATE");
    let Some(mut state) = recorded(root)? else {
        return Ok(());
    };
    state.decided.extend(paths.iter().cloned());
    state.decided.sort();
    state.decided.dedup();
    let invalid = |e: serde_json::Error| OakError::Io(std::io::Error::other(e));
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path)?).map_err(invalid)?;
    raw["decided"] = serde_json::json!(state.decided);
    let text = serde_json::to_string_pretty(&raw).map_err(invalid)?;
    crate::atomic_file::write_atomic(&state_path, text)?;
    Ok(())
}

/// The commands that settle `path`, one of which has to be run.
pub(crate) fn choices(path: &str) -> [String; 3] {
    let path = shell_quote(path);
    [
        format!("oak conflict take {path} --ours"),
        format!("oak conflict take {path} --theirs"),
        format!("oak conflict resolved {path}"),
    ]
}

/// Refuse to finish a pull that still has undecided conflicts.
pub(crate) fn refuse_undecided(
    root: &Path,
    repo: &dyn Repository,
    branch: &str,
    parent: &str,
) -> Result<()> {
    const LISTED: usize = 10;
    let undecided = undecided(root, repo)?;
    if undecided.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "{} conflicted file(s) have no conflict markers and still need a decision. For each, keep \
         '{branch}' (--ours), take '{parent}' (--theirs), or keep what is on disk now (resolved):",
        undecided.len()
    );
    for (path, why) in undecided.iter().take(LISTED) {
        message.push_str(&format!("\n  {path} ({})", why.describe(branch, parent)));
        for command in choices(path) {
            message.push_str(&format!("\n    {command}"));
        }
    }
    if undecided.len() > LISTED {
        message.push_str(&format!(
            "\n  … and {} more: `oak conflict show`",
            undecided.len() - LISTED
        ));
    }
    // Not the choices themselves: running a list of them in order would
    // settle every file on the last one.
    Err(OakError::ConflictUndecided {
        message,
        next_commands: vec!["oak conflict show --json".to_string()],
    })
}

/// What one side of the paused pull has at `path`: the file, the files of a
/// folder, or nothing when that side deleted it.
pub(crate) fn side_entries(
    root: &Path,
    repo: &dyn Repository,
    side: TakeSide,
    path: &str,
) -> Result<Vec<ManifestEntry>> {
    let raw = fs::read_to_string(root.join(".oak/SYNC_HEAD"))?;
    let line = |n: usize| raw.lines().nth(n).map(str::trim).filter(|l| !l.is_empty());
    let head = match side {
        TakeSide::Ours => match line(1) {
            Some(branch) => repo.get_branch_head(branch)?,
            None => None,
        },
        TakeSide::Theirs => line(2).map(|hash| Hash(hash.to_string())),
    };
    let Some(head) = head else {
        return Err(OakError::MergeFailed(format!(
            "the paused pull does not say which commit has the {} side of '{path}'. Edit the file, \
             then run `oak conflict resolved {}`",
            side.as_str(),
            shell_quote(path)
        )));
    };
    let commit = repo
        .get_commit_links(&head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    let mut entries = entries_at(repo, &commit.manifest_hash, &repo.encode_path(path)?)?;
    for entry in &mut entries {
        entry.path = repo.decode_path(&entry.path)?;
    }
    Ok(entries)
}

/// The file at `path` in a tree, or every file of the folder there. Paths are
/// the repository's.
pub(crate) fn entries_at(
    repo: &dyn Repository,
    tree: &Hash,
    path: &str,
) -> Result<Vec<ManifestEntry>> {
    let mut fetch = |hash: &Hash| {
        repo.get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };
    let Some(entry) = oak_core::resolve_path(tree, path, &mut fetch)? else {
        return Ok(Vec::new());
    };
    if entry.kind == TreeEntryKind::Blob {
        return Ok(vec![ManifestEntry {
            path: path.to_string(),
            blob_hash: entry.hash,
            mode: entry.mode,
        }]);
    }
    let mut entries = oak_core::flatten_tree(&entry.hash, &mut fetch)?;
    for entry in &mut entries {
        entry.path = format!("{path}/{}", entry.path);
    }
    Ok(entries)
}

/// Whether `path` is `at`, or inside the folder `at`.
pub(crate) fn at_or_under(path: &str, at: &str) -> bool {
    path.strip_prefix(at)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Make what is at `path` on disk `side`, one side of the conflict there.
/// `other` is what else the pull may have put there.
pub(crate) fn write_side(
    lock: &WorkdirLock,
    root: &Path,
    repo: &SqliteRepository,
    path: &str,
    side: Vec<ManifestEntry>,
    other: &[ManifestEntry],
) -> Result<()> {
    let wanted = |file: &str| side.iter().any(|entry| entry.path == file);
    let removed: Vec<String> = other
        .iter()
        .map(|entry| entry.path.clone())
        // What else stands there now, when `other` is a folder.
        .chain((!other.iter().any(|entry| entry.path == path)).then(|| path.to_string()))
        .filter(|file| !wanted(file))
        .filter(|file| {
            // Not through a symlink that replaced a folder: that is not ours
            // to follow.
            let parents_are_folders = Path::new(file)
                .ancestors()
                .skip(1)
                .filter(|folder| at_or_under(&folder.to_string_lossy(), path))
                .all(|folder| {
                    root.join(folder)
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_dir())
                });
            parents_are_folders && fs::symlink_metadata(root.join(file)).is_ok_and(|m| !m.is_dir())
        })
        .collect();
    if side.iter().any(|entry| entry.path == path) {
        refuse_other_files(root, path, &removed)?;
    }
    for file in &removed {
        fs::remove_file(root.join(file))
            .map_err(|e| std::io::Error::new(e.kind(), format!("cannot delete '{file}': {e}")))?;
    }
    if !removed.is_empty() {
        repo.update_stat_cache(&[], &removed)?;
        let ignore = oak_core::IgnorePatterns::new(root)?;
        crate::materialize::prune_emptied_dirs(root, &ignore, &removed)?;
    }
    if side.is_empty() {
        return Ok(());
    }
    let in_conflict = |candidate: &str| at_or_under(candidate, path);
    apply_manifest(
        lock,
        root,
        repo,
        &Manifest::new(side),
        ApplyOpts {
            delete: DeleteScope::Nothing,
            filter: Some(&in_conflict),
            clean_empty_dirs: false,
            ..ApplyOpts::default()
        },
    )?;
    Ok(())
}

/// A file can only replace the folder at `path` if nothing else is in there:
/// refuse before anything changes when there are files the pull knows nothing
/// about.
fn refuse_other_files(root: &Path, path: &str, known: &[String]) -> Result<()> {
    let mut folders = vec![path.to_string()];
    while let Some(folder) = folders.pop() {
        let on_disk = root.join(&folder);
        if !on_disk.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        for entry in fs::read_dir(&on_disk)? {
            let entry = entry?;
            let file = format!("{folder}/{}", entry.file_name().to_string_lossy());
            if entry.file_type()?.is_dir() {
                folders.push(file);
            } else if !known.contains(&file) {
                return Err(OakError::MergeFailed(format!(
                    "the folder '{path}' would be replaced by a file, but it has '{file}', which \
                     is not part of the conflict. Move it, then try again"
                )));
            }
        }
    }
    Ok(())
}
