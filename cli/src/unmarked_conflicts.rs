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

/// `path` as it is on one side of the paused pull; `None` when that side
/// deleted it.
pub(crate) fn side_entry(
    root: &Path,
    repo: &dyn Repository,
    side: TakeSide,
    path: &str,
) -> Result<Option<ManifestEntry>> {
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
    let encoded = repo.encode_path(path)?;
    let mut fetch = |hash: &Hash| {
        repo.get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };
    let entry = oak_core::resolve_path(&commit.manifest_hash, &encoded, &mut fetch)?;
    Ok(entry
        .filter(|entry| entry.kind == TreeEntryKind::Blob)
        .map(|entry| ManifestEntry {
            path: path.to_string(),
            blob_hash: entry.hash,
            mode: entry.mode,
        }))
}

/// Make `path` on disk what `entry` says, or remove it.
pub(crate) fn write_side(
    lock: &WorkdirLock,
    root: &Path,
    repo: &SqliteRepository,
    path: &str,
    entry: Option<ManifestEntry>,
) -> Result<()> {
    let on_disk = root.join(path);
    match entry {
        Some(entry) => {
            let only = |candidate: &str| candidate == path;
            apply_manifest(
                lock,
                root,
                repo,
                &Manifest::new(vec![entry]),
                ApplyOpts {
                    delete: DeleteScope::Nothing,
                    filter: Some(&only),
                    clean_empty_dirs: false,
                    ..ApplyOpts::default()
                },
            )?;
        }
        None => {
            match fs::remove_file(&on_disk) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!("cannot delete '{path}': {e}"),
                    )
                    .into())
                }
                _ => {}
            }
            let removed = [path.to_string()];
            repo.update_stat_cache(&[], &removed)?;
            let ignore = oak_core::IgnorePatterns::new(root)?;
            crate::materialize::prune_emptied_dirs(root, &ignore, &removed)?;
        }
    }
    Ok(())
}
