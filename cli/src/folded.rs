//! Tracked names this filesystem can't tell apart (`README` and `readme`, on
//! macOS and Windows). Only one of them can be on disk, so a tree nobody
//! touched never holds all the files its commit names. These functions tell
//! that apart from work somebody did.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use oak_core::{Hash, Manifest, ManifestEntry, Repository, Result, Tree, TreeEntryKind};

use crate::entry_identity::same_entry;
use crate::worktree_update::{entry_hash, entry_mode, is_entry};

fn parent_and_name(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Of `suspects` (tracked paths that look changed or missing), the ones that
/// are as committed: what stands at the path, under a name that is tracked
/// too, is exactly one of the files that share it.
pub(crate) fn as_committed(
    root: &Path,
    repo: &dyn Repository,
    tracked: &Manifest,
    suspects: &[&str],
) -> Result<HashSet<String>> {
    let present: Vec<&str> = suspects
        .iter()
        .copied()
        .filter(|path| std::fs::symlink_metadata(root.join(path)).is_ok())
        .collect();
    if present.is_empty() {
        return Ok(HashSet::new());
    }
    let wanted: HashSet<String> = present.iter().map(|path| path.to_lowercase()).collect();
    let mut sharing: HashMap<String, Vec<&ManifestEntry>> = HashMap::new();
    // Every tracked file and folder name, by its folder without case.
    let mut names: HashMap<String, HashSet<&str>> = HashMap::new();
    let mut seen_folders: HashSet<&str> = HashSet::new();
    for entry in &tracked.entries {
        let folded = entry.path.to_lowercase();
        if wanted.contains(&folded) {
            sharing.entry(folded).or_default().push(entry);
        }
        let mut path = entry.path.as_str();
        loop {
            let (folder, name) = parent_and_name(path);
            names.entry(folder.to_lowercase()).or_default().insert(name);
            if folder.is_empty() || !seen_folders.insert(folder) {
                break;
            }
            path = folder;
        }
    }
    let disk = crate::worktree_update::Disk::new(root, repo);
    let mut found = HashSet::new();
    for path in present {
        let sharing: Vec<&ManifestEntry> = sharing[&path.to_lowercase()]
            .iter()
            .copied()
            .filter(|entry| {
                entry.path == path || same_entry(&root.join(path), &root.join(&entry.path))
            })
            .collect();
        let spelled = disk.actual_spelling(path);
        if sharing.len() < 2 && spelled.is_none() {
            continue;
        }
        // A name nobody tracks is a rename somebody made.
        let mut at = Some(spelled.as_deref().unwrap_or(path));
        let mut known = true;
        while let Some(prefix) = at.filter(|prefix| !prefix.is_empty()) {
            let (folder, name) = parent_and_name(prefix);
            known &= names
                .get(&folder.to_lowercase())
                .is_some_and(|names| names.contains(name));
            at = Some(folder);
        }
        if known && holds_one_of(root, repo, path, sharing.iter().copied())? {
            found.insert(path.to_string());
        }
    }
    Ok(found)
}

fn holds_one_of<'a>(
    root: &Path,
    repo: &dyn Repository,
    path: &str,
    entries: impl Iterator<Item = &'a ManifestEntry>,
) -> Result<bool> {
    let full = root.join(path);
    let Some(mode) = std::fs::symlink_metadata(&full)
        .ok()
        .and_then(|md| entry_mode(&md))
    else {
        return Ok(false);
    };
    let hash = entry_hash(repo, path, &full, mode)?;
    Ok(entries
        .into_iter()
        .any(|entry| is_entry(&hash, mode, entry)))
}

/// Whether what is on disk at `path` is one of HEAD's files that share the
/// name there, so writing over it loses nothing.
pub(crate) fn holds_head_twin(root: &Path, repo: &dyn Repository, path: &str) -> Result<bool> {
    let Some(head) = repo.get_head()? else {
        return Ok(false);
    };
    let Some(commit) = repo.get_commit_links(&head)? else {
        return Ok(false);
    };
    let mut fetch = |hash: &Hash| {
        repo.get_tree(hash)?
            .ok_or_else(|| oak_core::OakError::ManifestNotFound(hash.to_string()))
    };
    let mut twins = Twins::new(&commit.manifest_hash);
    let mut sharing = Vec::new();
    for mut entry in twins.of(&repo.encode_path(path)?, &mut fetch)? {
        entry.path = repo.decode_path(&entry.path)?;
        if entry.path == path || same_entry(&root.join(path), &root.join(&entry.path)) {
            sharing.push(entry);
        }
    }
    holds_one_of(root, repo, path, sharing.iter())
}

/// Finds the files of a stored snapshot by name without regard to case.
pub(crate) struct Twins {
    /// The directories seen, by path without case: each spelling with its tree.
    folders: HashMap<String, Vec<(String, Tree)>>,
    root: Hash,
}

impl Twins {
    pub(crate) fn new(root: &Hash) -> Self {
        Self {
            folders: HashMap::new(),
            root: root.clone(),
        }
    }

    fn load<F>(&mut self, folder: &str, fetch: &mut F) -> Result<()>
    where
        F: FnMut(&Hash) -> Result<Tree>,
    {
        let key = folder.to_lowercase();
        if self.folders.contains_key(&key) {
            return Ok(());
        }
        let mut trees = Vec::new();
        if folder.is_empty() {
            if self.root != Tree::empty_hash() {
                trees.push((String::new(), fetch(&self.root)?));
            }
        } else {
            let (parent, name) = parent_and_name(folder);
            self.load(parent, fetch)?;
            let name = name.to_lowercase();
            let mut children = Vec::new();
            for (at, tree) in &self.folders[&parent.to_lowercase()] {
                for entry in &tree.entries {
                    if entry.kind == TreeEntryKind::Tree && entry.name.to_lowercase() == name {
                        children.push((format!("{at}{}/", entry.name), entry.hash.clone()));
                    }
                }
            }
            for (at, hash) in children {
                trees.push((at, fetch(&hash)?));
            }
        }
        self.folders.insert(key, trees);
        Ok(())
    }

    /// A file to write so the folder `folder`, whose spelling the snapshot
    /// dropped, gets the one it has there. `None` when `folder` is spelled
    /// that way in the snapshot, or isn't in it at all.
    pub(crate) fn respelling<F>(
        &mut self,
        folder: &str,
        fetch: &mut F,
    ) -> Result<Option<ManifestEntry>>
    where
        F: FnMut(&Hash) -> Result<Tree>,
    {
        self.load(folder, fetch)?;
        let folders = &self.folders[&folder.to_lowercase()];
        if folders
            .iter()
            .any(|(at, _)| at.trim_end_matches('/') == folder)
        {
            return Ok(None);
        }
        let Some((at, tree)) = folders.first() else {
            return Ok(None);
        };
        let (mut at, mut tree) = (at.clone(), tree.clone());
        while let Some(entry) = tree.entries.first() {
            let path = format!("{at}{}", entry.name);
            if entry.kind == TreeEntryKind::Blob {
                return Ok(Some(ManifestEntry {
                    path,
                    blob_hash: entry.hash.clone(),
                    mode: entry.mode,
                }));
            }
            at = format!("{path}/");
            tree = fetch(&entry.hash.clone())?;
        }
        Ok(None)
    }

    /// The snapshot's files whose path is `path` but for case, `path` itself
    /// included.
    pub(crate) fn of<F>(&mut self, path: &str, fetch: &mut F) -> Result<Vec<ManifestEntry>>
    where
        F: FnMut(&Hash) -> Result<Tree>,
    {
        let (folder, name) = parent_and_name(path);
        self.load(folder, fetch)?;
        let name = name.to_lowercase();
        let mut found = Vec::new();
        for (at, tree) in &self.folders[&folder.to_lowercase()] {
            for entry in &tree.entries {
                if entry.kind == TreeEntryKind::Blob && entry.name.to_lowercase() == name {
                    found.push(ManifestEntry {
                        path: format!("{at}{}", entry.name),
                        blob_hash: entry.hash.clone(),
                        mode: entry.mode,
                    });
                }
            }
        }
        Ok(found)
    }
}

/// The tracked files of the tree just written that share a name here, as
/// pairs. `unclear` are the paths some filesystem could take for an earlier
/// one.
pub(crate) fn sharing_a_name<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a str>,
    unclear: &HashSet<&str>,
) -> Vec<(&'a str, &'a str)> {
    if unclear.is_empty() {
        return Vec::new();
    }
    let unclear: HashSet<String> = unclear.iter().map(|path| path.to_lowercase()).collect();
    let mut by_name: HashMap<String, Vec<&str>> = HashMap::new();
    for path in paths {
        let folded = path.to_lowercase();
        if unclear.contains(&folded) {
            by_name.entry(folded).or_default().push(path);
        }
    }
    let mut pairs: Vec<(&str, &str)> = by_name
        .into_values()
        .flat_map(|mut paths| {
            paths.sort_unstable();
            let first = paths[0];
            paths.into_iter().skip(1).map(move |path| (first, path))
        })
        .filter(|(a, b)| same_entry(&root.join(a), &root.join(b)))
        .collect();
    pairs.sort_unstable();
    pairs
}

pub(crate) fn warn_sharing_a_name(pairs: &[(&str, &str)]) {
    if pairs.is_empty() {
        return;
    }
    crate::output::warning(&format!(
        "{} tracked file(s) have a name this filesystem can't tell from another's, so only one \
         of each pair is on disk:",
        pairs.len()
    ));
    const SHOWN: usize = 10;
    for (a, b) in pairs.iter().take(SHOWN) {
        crate::output::warning(&format!("  - {a} and {b}"));
    }
    if pairs.len() > SHOWN {
        crate::output::warning(&format!("  - and {} more", pairs.len() - SHOWN));
    }
}
