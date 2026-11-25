//! Writing a clone's files while they download.
//!
//! A clone into an empty directory knows every path and hash of the tree it
//! will check out before the first file arrives. Each file is written as soon
//! as its bytes are verified, on the thread that verified them, so the
//! checkout overlaps the download instead of reading everything back from the
//! store afterwards. Whatever isn't written here (files that came another
//! way, symlinks, encrypted paths, names a file system could confuse) is left to the ordinary
//! checkout that follows, which also checks what this one wrote against the
//! tree it lands on.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use oak_core::{FileMode, Hash, ManifestEntry, Result, SparseCone, StatCacheEntry};

/// A file this wrote: what it is, and its stat-cache row.
pub(crate) struct Written {
    pub(crate) mode: FileMode,
    pub(crate) row: StatCacheEntry,
}

/// How many threads write at once. File systems serialize most of creating a
/// file, so more than a few only wait on each other, and every one of them
/// is a thread not decoding.
const WRITERS: usize = 4;

pub(crate) struct EarlyFiles {
    root: PathBuf,
    /// Free writers.
    slots: (Mutex<usize>, std::sync::Condvar),
    by_blob: HashMap<Hash, Vec<(String, FileMode)>>,
    written: Mutex<HashMap<String, Written>>,
}

impl EarlyFiles {
    /// Plan the files of `entries` under `root`, making their directories.
    /// `None` when `root` already holds anything but `.oak`. Paths that
    /// `encrypted` names are left out, with their folders: what is on disk
    /// there, names included, isn't what is stored.
    pub(crate) fn plan(
        root: &Path,
        entries: Vec<ManifestEntry>,
        cone: Option<&SparseCone>,
        encrypted: &dyn Fn(&str) -> bool,
    ) -> Result<Option<Self>> {
        for entry in fs::read_dir(root)? {
            if entry?.file_name() != ".oak" {
                return Ok(None);
            }
        }
        let mut spellings = crate::materialize::Spellings::default();
        let mut by_blob: HashMap<Hash, Vec<(String, FileMode)>> = HashMap::new();
        let mut dirs = std::collections::BTreeSet::new();
        for entry in &entries {
            // Every path counts towards telling them apart, written or not.
            if !spellings.tells_apart(&entry.path)
                || entry.mode == FileMode::Symlink
                || cone.is_some_and(|cone| !cone.covers(&entry.path))
                || encrypted(&entry.path)
                || oak_core::validate_worktree_path(&entry.path).is_err()
            {
                continue;
            }
            if let Some((dir, _)) = entry.path.rsplit_once('/') {
                dirs.insert(dir);
            }
            by_blob
                .entry(entry.blob_hash.clone())
                .or_default()
                .push((entry.path.clone(), entry.mode));
        }
        for dir in dirs {
            fs::create_dir_all(root.join(dir))?;
        }
        Ok(Some(Self {
            root: root.to_path_buf(),
            slots: (Mutex::new(WRITERS), std::sync::Condvar::new()),
            by_blob,
            written: Mutex::new(HashMap::new()),
        }))
    }

    /// Write every file that is `content`, whose hash the caller has checked.
    /// One that can't be written here is left to the checkout.
    pub(crate) fn write(&self, hash: &Hash, content: &[u8]) {
        let Some(files) = self.by_blob.get(hash) else {
            return;
        };
        let _slot = self.slot();
        for (path, mode) in files {
            if let Ok(Some(row)) = write_new(&self.root.join(path), *mode, content, hash) {
                self.written
                    .lock()
                    .expect("early files poisoned")
                    .insert(path.clone(), Written { mode: *mode, row });
            }
        }
    }

    /// Wait for a free writer.
    fn slot(&self) -> impl Drop + '_ {
        struct Slot<'a>(&'a EarlyFiles);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                *self.0.slots.0.lock().expect("writer slots poisoned") += 1;
                self.0.slots.1.notify_one();
            }
        }
        let mut free = self.slots.0.lock().expect("writer slots poisoned");
        while *free == 0 {
            free = self.slots.1.wait(free).expect("writer slots poisoned");
        }
        *free -= 1;
        Slot(self)
    }

    /// What was written, by path.
    pub(crate) fn finish(&self) -> HashMap<String, Written> {
        std::mem::take(&mut *self.written.lock().expect("early files poisoned"))
    }
}

/// Create `path` with `content`, and read its stat-cache row from the open
/// file. Refuses a path where anything is.
fn write_new(
    path: &Path,
    mode: FileMode,
    content: &[u8],
    hash: &Hash,
) -> Result<Option<StatCacheEntry>> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    let bits = if mode == FileMode::Executable {
        0o755
    } else {
        0o644
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(bits);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(path)?;
    let written = (|| -> Result<Option<StatCacheEntry>> {
        file.write_all(content)?;
        // The create mode is filtered by the umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o7777 != bits {
                file.set_permissions(fs::Permissions::from_mode(bits))?;
            }
        }
        let (size, mtime_ns, ctime_ns) =
            crate::commands::commit::file_stat_for_cache(&file.metadata()?);
        Ok(mtime_ns.map(|mtime_ns| StatCacheEntry {
            size,
            mtime_ns,
            ctime_ns,
            blob_hash: hash.clone(),
        }))
    })();
    if !matches!(written, Ok(Some(_))) {
        let _ = fs::remove_file(path);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, content: &[u8], mode: FileMode) -> ManifestEntry {
        ManifestEntry {
            path: path.into(),
            blob_hash: oak_core::hash_bytes(content),
            mode,
        }
    }

    #[test]
    fn only_files_that_can_be_told_apart_are_written() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(".oak")).unwrap();
        let entries = vec![
            entry("a/one", b"same", FileMode::Regular),
            entry("a/two", b"same", FileMode::Executable),
            entry("A/three", b"x", FileMode::Regular),
            entry("caf\u{e9}", b"y", FileMode::Regular),
            entry("link", b"a", FileMode::Symlink),
            entry("out/file", b"z", FileMode::Regular),
            entry("a/secret/sealed", b"s", FileMode::Regular),
        ];
        let cone = SparseCone::from_metadata(Some("a\nA"));
        let encrypted = |path: &str| path.starts_with("a/secret/");
        let early = EarlyFiles::plan(temp.path(), entries, cone.as_ref(), &encrypted)
            .unwrap()
            .unwrap();
        for content in [&b"same"[..], b"x", b"y", b"a", b"z", b"s"] {
            early.write(&oak_core::hash_bytes(content), content);
        }
        let mut written: Vec<String> = early.finish().into_keys().collect();
        written.sort();
        assert_eq!(written, ["a/one", "a/two"]);
        assert!(!temp.path().join("a/secret").exists());
        assert_eq!(fs::read(temp.path().join("a/one")).unwrap(), b"same");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| {
                fs::metadata(temp.path().join(p))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777
            };
            assert_eq!((mode("a/one"), mode("a/two")), (0o644, 0o755));
        }
        // A directory with files in it is the checkout's business.
        assert!(EarlyFiles::plan(temp.path(), Vec::new(), None, &|_| false)
            .unwrap()
            .is_none());
    }

    #[test]
    fn unsafe_paths_are_never_planned_or_written() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("clone");
        fs::create_dir_all(root.join(".oak")).unwrap();
        let entries = vec![
            entry("ok/file", b"fine", FileMode::Regular),
            entry("../escape", b"esc", FileMode::Regular),
            entry(".oak/planted", b"meta", FileMode::Regular),
        ];
        let early = EarlyFiles::plan(&root, entries, None, &|_| false)
            .unwrap()
            .unwrap();
        for content in [&b"fine"[..], b"esc", b"meta"] {
            early.write(&oak_core::hash_bytes(content), content);
        }
        let written: Vec<String> = early.finish().into_keys().collect();
        assert_eq!(written, ["ok/file"]);
        assert!(!temp.path().join("escape").exists());
        assert!(!root.join(".oak/planted").exists());
    }

    #[test]
    fn a_file_that_appeared_after_planning_is_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(".oak")).unwrap();
        let early = EarlyFiles::plan(
            temp.path(),
            vec![entry("note.txt", b"from the tree", FileMode::Regular)],
            None,
            &|_| false,
        )
        .unwrap()
        .unwrap();
        fs::write(temp.path().join("note.txt"), b"user bytes").unwrap();
        early.write(&oak_core::hash_bytes(b"from the tree"), b"from the tree");
        assert!(early.finish().is_empty());
        assert_eq!(
            fs::read(temp.path().join("note.txt")).unwrap(),
            b"user bytes"
        );
    }
}
