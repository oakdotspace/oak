use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dialoguer::Confirm;
use oak_core::{
    BlobContent, BlobSource, BranchStatus, ChangeType, CommitPhaseError, FileChange, FileMode,
    Hash, IgnorePatterns, Manifest, ManifestEntry, MetadataKey, OakError, RenameConfig, Result,
};
use oak_core::{Repository, StatCacheEntry, StatCacheRow, StatCacheRows};
use rayon::prelude::*;
use serde::Serialize;

use super::hooks;
use super::push;

use crate::dir_listing::{self, EntryKind, FileStat};
use crate::output;

/// Scan the working directory and create manifest entries.
///
/// Each file's content is hashed and stored via `repo.put_blob`, so the resulting
/// `ManifestEntry::blob_hash` is whatever the backend considers canonical (BLAKE3
/// for sqlite).
///
/// Scan the working tree, trusting the working-tree stat cache for files whose
/// `(mtime, ctime, size)` are unchanged. This is the fast path used by
/// ordinary `oak commit` and `oak diff`; status uses a non-persisting scan
/// below.
pub fn scan_working_dir(
    root: &Path,
    repo: &dyn Repository,
    ignore: &IgnorePatterns,
) -> Result<Vec<ManifestEntry>> {
    Ok(scan_working_dir_inner(root, repo, ignore, ScanPolicy::commit(), None, None)?.entries)
}

/// Scan WITHOUT trusting the stat cache: every file is re-read and re-hashed,
/// and the cache is rebuilt from what's actually on disk. Used by the
/// conflict-resolution scans (`oak pull --continue`),
/// which run rarely but at high stakes. Re-hashing there guarantees the
/// recorded manifest reflects on-disk content and can never echo a stale
/// cache row left behind by a branch-switch/sync that materialized another
/// branch's version of a path — the foreign-blob data-integrity bug that the
/// materializer cache-refresh (`refresh_stat_cache_after_materialize`) also
/// guards against from the other direction.
pub fn scan_working_dir_no_cache(
    root: &Path,
    repo: &dyn Repository,
    ignore: &IgnorePatterns,
) -> Result<Vec<ManifestEntry>> {
    Ok(scan_working_dir_inner(
        root,
        repo,
        ignore,
        ScanPolicy::no_cache_commit(),
        None,
        None,
    )?
    .entries)
}

/// Store selected logical working-tree bytes (what a switch replaces) without consulting or
/// modifying the stat cache. Selection happens from the metadata-only
/// inventory before any file body is read. Stability checks reject a selected
/// file or inventory that changes while it is read; external writers are not
/// excluded, so success is intentionally evidence of a checked, non-atomic
/// capture rather than a claim that the filesystem had one point-in-time
/// state. File bodies are currently read whole, so this is not a strict
/// bounded-memory interface.
pub(crate) fn scan_working_dir_for_capture(
    root: &Path,
    repo: &dyn Repository,
    ignore: &IgnorePatterns,
    selected: &dyn Fn(&str) -> bool,
) -> Result<Vec<ManifestEntry>> {
    Ok(scan_working_dir_inner(
        root,
        repo,
        ignore,
        ScanPolicy::capture(),
        None,
        Some(selected),
    )?
    .entries)
}

#[cfg(test)]
fn scan_working_dir_for_capture_after_inventory(
    root: &Path,
    repo: &dyn Repository,
    ignore: &IgnorePatterns,
    after_inventory: &dyn Fn(),
) -> Result<Vec<ManifestEntry>> {
    Ok(scan_working_dir_inner(
        root,
        repo,
        ignore,
        ScanPolicy::capture(),
        Some(after_inventory),
        Some(&|_| true),
    )?
    .entries)
}

#[derive(Clone, Copy)]
struct ScanPolicy {
    /// List the paths that can't be read in [`WorkingDirScan::unreadable`]
    /// instead of failing over them.
    note_unreadable: bool,
    use_cache: bool,
    /// Store the blobs of cache misses. A scan that doesn't keeps their bytes
    /// (status needs them for rename scoring).
    store_misses: bool,
    update_cache: bool,
    verify_stable: bool,
}

impl ScanPolicy {
    const fn commit() -> Self {
        Self {
            note_unreadable: false,
            use_cache: true,
            store_misses: true,
            update_cache: true,
            verify_stable: false,
        }
    }

    const fn no_cache_commit() -> Self {
        Self {
            note_unreadable: false,
            use_cache: false,
            store_misses: true,
            update_cache: true,
            verify_stable: false,
        }
    }

    const fn status() -> Self {
        Self {
            note_unreadable: false,
            use_cache: true,
            store_misses: false,
            update_cache: true,
            verify_stable: false,
        }
    }

    const fn capture() -> Self {
        Self {
            note_unreadable: false,
            use_cache: false,
            store_misses: true,
            update_cache: false,
            verify_stable: true,
        }
    }

    const fn noting_unreadable(self) -> Self {
        Self {
            note_unreadable: true,
            ..self
        }
    }
}

/// Where in a list the entry of each path is.
type PathIndex<'a> = HashMap<&'a str, usize, crate::path_hash::BuildPathHasher>;

fn index_paths<'a>(paths: impl ExactSizeIterator<Item = &'a str>) -> PathIndex<'a> {
    let mut index = PathIndex::with_capacity_and_hasher(paths.len(), Default::default());
    index.extend(paths.enumerate().map(|(number, path)| (path, number)));
    index
}

fn index_manifest(manifest: &Manifest) -> PathIndex<'_> {
    index_paths(manifest.entries.iter().map(|entry| entry.path.as_str()))
}

/// Free a list of a tree's entries without waiting for it. On a large tree
/// that is a noticeable part of a status, which has its answer by then and is
/// about to exit.
pub(crate) fn free_entries(entries: Vec<ManifestEntry>) {
    if entries.len() > 10_000 {
        // If no thread can be started, the entries are dropped right here.
        let _ = std::thread::Builder::new().spawn(move || drop(entries));
    }
}

struct WorkingDirScan {
    entries: Vec<ManifestEntry>,
    /// Content read for cache misses when the scan intentionally did not store
    /// those blobs. Status needs this only for rename-with-edit detection.
    ephemeral_blobs: HashMap<Hash, Vec<u8>>,
    /// Files and directories that are there but can't be read, by path. None
    /// of them, or of the files under them, is in `entries`. Always empty
    /// unless the policy asked for them.
    unreadable: Vec<output::UnreadablePathJson>,
}

/// What a scan found it couldn't read, from all of its threads.
#[derive(Default)]
struct ReadFailures {
    unreadable: std::sync::Mutex<Vec<output::UnreadablePathJson>>,
    /// Every path that gave no content, gone or unreadable.
    without_content: std::sync::Mutex<HashSet<String>>,
}

impl ReadFailures {
    /// A path that is gone since its directory was listed is simply not in
    /// the working tree. Any other failure says nothing about the file, so it
    /// must not pass for a deletion.
    fn note(&self, path: &str, error: &std::io::Error) {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        if !matches!(error.kind(), NotFound | NotADirectory) {
            self.unreadable
                .lock()
                .unwrap()
                .push(output::UnreadablePathJson {
                    path: path.to_string(),
                    reason: error.to_string(),
                });
        }
        self.without_content
            .lock()
            .unwrap()
            .insert(path.to_string());
    }
}

/// Whether `path` is, or is under, one of the `unreadable` paths.
fn is_unreadable(path: &str, unreadable: &[output::UnreadablePathJson]) -> bool {
    unreadable
        .iter()
        .any(|u| super::diff::path_matches(path, std::slice::from_ref(&u.path)))
}

/// Refuse to go on without the content of `unreadable`, naming all of it.
fn unreadable_error(unreadable: &[output::UnreadablePathJson], hint: &str) -> OakError {
    let mut message = format!("cannot read {} path(s) here:", unreadable.len());
    for output::UnreadablePathJson { path, reason } in unreadable {
        message.push_str(&format!("\n  {path}: {reason}"));
    }
    message.push_str(&format!(
        "\nMake them readable, or list untracked ones in .oakignore, then try again{hint}"
    ));
    std::io::Error::other(message).into()
}

/// Give `entries` what `tracked` has at the `unreadable` paths, so that they
/// compare as unchanged: what they hold now isn't known.
fn carry_unreadable(
    entries: &mut Vec<ManifestEntry>,
    unreadable: &[output::UnreadablePathJson],
    tracked: &Manifest,
) {
    if !unreadable.is_empty() {
        entries.extend(
            tracked
                .entries
                .iter()
                .filter(|entry| is_unreadable(&entry.path, unreadable))
                .cloned(),
        );
    }
}

fn scan_working_dir_for_changes(
    root: &Path,
    repo: &dyn Repository,
    ignore: &IgnorePatterns,
) -> Result<WorkingDirScan> {
    scan_working_dir_inner(root, repo, ignore, ScanPolicy::status(), None, None)
}

/// Shared implementation. The explicit policy keeps ordinary commit/status
/// behavior stable while allowing capture to bypass the cache entirely and
/// avoid even pruning vanished cache rows.
fn scan_working_dir_inner(
    root: &Path,
    repo: &dyn Repository,
    ignore: &IgnorePatterns,
    policy: ScanPolicy,
    after_inventory: Option<&dyn Fn()>,
    capture_selection: Option<&dyn Fn(&str) -> bool>,
) -> Result<WorkingDirScan> {
    let activity = output::activity("Scanning working tree...");

    // One file the walk found: enough metadata to consult the stat cache
    // without touching contents. `mtime_ns` is `None` when the platform can't
    // report a modification time, in which case the file is always re-hashed
    // and never cached. `ctime_ns` (inode change time) is the forgery guard on
    // top of `(mtime, size)` — see `StatCacheEntry`; it's 0 where the platform
    // has no POSIX ctime.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct WalkedFile {
        rel_path: String,
        /// Where the file is, when that isn't `root` joined with `rel_path`
        /// (a name that isn't UTF-8).
        odd_path: Option<PathBuf>,
        size: i64,
        mtime_ns: Option<i64>,
        ctime_ns: i64,
        mode: FileMode,
        /// What a capture compares before and after it reads the file.
        stable_size: u64,
        stable_mtime: Option<std::time::SystemTime>,
        stable_ctime_ns: i64,
    }

    impl WalkedFile {
        fn abs_path(&self, root: &Path) -> PathBuf {
            match &self.odd_path {
                Some(path) => path.clone(),
                None => root.join(&self.rel_path),
            }
        }
    }

    // Phase 1: walk the directory tree (no file reads — it only stats
    // entries). Sibling directories are independent, so the recursion fans
    // out over rayon: on wide trees the per-entry stat + ignore-match cost is
    // spread across cores instead of paid serially. Results are concatenated
    // in task-completion order, which is fine — every consumer of the file
    // list is order-insensitive (`Manifest::new` sorts by path, and the diff
    // sorts its changes before printing).
    // `dir` is `root` joined with `rel_dir`.
    fn walk_dir(
        dir: &Path,
        rel_dir: &Path,
        root: &Path,
        ignore: &IgnorePatterns,
        strict_paths: bool,
        failures: &ReadFailures,
    ) -> Result<Vec<WalkedFile>> {
        fn walked_file(
            path: &Path,
            rel_path: String,
            kind: EntryKind,
            stat: Option<FileStat>,
        ) -> std::io::Result<Option<WalkedFile>> {
            let odd_path = (path.to_str().is_none() || cfg!(windows)).then(|| path.to_path_buf());
            match (kind, stat) {
                (EntryKind::Symlink, _) => {
                    // Record the symlink itself; its content is the target path,
                    // read in phase 2 via `readlink` rather than by following it.
                    // mtime is left unset so symlinks are never served from / written
                    // to the stat cache — the materializer doesn't cache them either,
                    // so the two stay consistent and symlinks are always re-read.
                    let md = fs::symlink_metadata(path)?;
                    let (_, _, ctime_ns) = file_stat_for_cache(&md);
                    Ok(Some(WalkedFile {
                        rel_path,
                        odd_path,
                        size: 0,
                        mtime_ns: None,
                        ctime_ns: 0,
                        mode: FileMode::Symlink,
                        stable_size: md.len(),
                        stable_mtime: md.modified().ok(),
                        stable_ctime_ns: ctime_ns,
                    }))
                }
                (EntryKind::File, Some(stat)) => Ok(Some(WalkedFile {
                    rel_path,
                    odd_path,
                    size: stat.size,
                    mtime_ns: stat.mtime_ns,
                    ctime_ns: stat.ctime_ns,
                    mode: if stat.executable {
                        FileMode::Executable
                    } else {
                        FileMode::Regular
                    },
                    // A capture lists directories without metadata, so it
                    // never gets here.
                    stable_size: stat.size as u64,
                    stable_mtime: None,
                    stable_ctime_ns: stat.ctime_ns,
                })),
                (EntryKind::File, None) => {
                    let md = fs::metadata(path)?;
                    // Stat for the cache: size + mtime + ctime. ctime is the
                    // forgery guard (bumps on any content write or mtime reset and
                    // can't be moved backwards from userspace, so it catches an
                    // edit that forges a matching `(mtime, size)`). Shared with the
                    // materializer cache-refresh path via `file_stat_for_cache` so
                    // the two can't drift.
                    let (size, mtime_ns, ctime_ns) = file_stat_for_cache(&md);

                    // Determine file mode
                    #[cfg(unix)]
                    let mode = {
                        use std::os::unix::fs::PermissionsExt;
                        if md.permissions().mode() & 0o111 != 0 {
                            FileMode::Executable
                        } else {
                            FileMode::Regular
                        }
                    };

                    #[cfg(not(unix))]
                    let mode = FileMode::Regular;

                    Ok(Some(WalkedFile {
                        // Forward-slashes are oak's canonical manifest separator.
                        // On Windows `to_string_lossy()` produces `\`, which would
                        // make `oak status` after a fresh clone report every file
                        // as renamed (`foo/bar` -> `foo\bar`) and break Linux ↔
                        // Windows interop on commits authored from Windows.
                        rel_path,
                        odd_path,
                        size,
                        mtime_ns,
                        ctime_ns,
                        mode,
                        stable_size: md.len(),
                        stable_mtime: md.modified().ok(),
                        stable_ctime_ns: ctime_ns,
                    }))
                }
                (EntryKind::Directory | EntryKind::Other, _) => Ok(None),
            }
        }

        let mut files = Vec::new();
        let mut subdirs = Vec::new();
        let listed = if strict_paths {
            dir_listing::list_names(dir)
        } else {
            dir_listing::list(dir)
        };
        let entries = match listed {
            Ok(entries) => entries,
            Err(error) if dir == root => {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("cannot read {}: {error}", root.display()),
                )
                .into());
            }
            Err(error) => {
                failures.note(&scan_relative_path(rel_dir, strict_paths)?, &error);
                return Ok(files);
            }
        };
        files.reserve(entries.len());
        for entry in entries {
            let path = dir.join(&entry.name);
            let relative_path = rel_dir.join(&entry.name);
            let relative_path = relative_path.as_path();

            // Entries are classified without following symlinks: a symlink is
            // a symlink even when it points at a directory. `is_real_dir` is
            // the only thing we descend into; symlinks are recorded as entries
            // in their own right.
            let is_real_dir = entry.kind == EntryKind::Directory;

            if is_real_dir && entry.name == ".oak" && rel_dir.as_os_str().is_empty() {
                // Individually tracked files directly under `.oak/`
                // (`.oak/attributes`, `.oak/PERMISSIONS`).
                for tracked in oak_core::TRACKED_OAK_FILES {
                    let rel = Path::new(tracked);
                    let abs = root.join(rel);
                    match fs::symlink_metadata(&abs) {
                        Ok(md) => {
                            if !ignore.is_ignored(rel, false) {
                                oak_core::validate_tree_path(tracked)?;
                                let kind = if md.file_type().is_symlink() {
                                    EntryKind::Symlink
                                } else if md.is_file() {
                                    EntryKind::File
                                } else {
                                    EntryKind::Other
                                };
                                let rel_path = scan_relative_path(rel, strict_paths)?;
                                match walked_file(&abs, rel_path, kind, None) {
                                    Ok(file) => files.extend(file),
                                    Err(error) => failures.note(tracked, &error),
                                }
                            }
                        }
                        Err(error) => failures.note(tracked, &error),
                    }
                }
                // The rest of the metadata dir is never walked.
                continue;
            }

            if is_real_dir && entry.name == ".oak" {
                // A nested `.oak/` is metadata too, and never walked.
                continue;
            }

            // Skip ignored files (a symlink is never the directory it targets).
            if ignore.is_ignored(relative_path, is_real_dir) {
                continue;
            }

            // Reject names oak's canonical tree format can't represent (tab,
            // newline, NUL — all legal POSIX filename bytes) before anything
            // is hashed or stored, so the user gets one clear error naming
            // the file instead of corruption deep in tree serialization.
            // Checked per directory entry, so a hostile directory name is
            // caught here too, before descending into it.
            let rel_path = scan_relative_path(relative_path, strict_paths)?;
            oak_core::validate_tree_path(&rel_path)?;

            if is_real_dir {
                subdirs.push((path, relative_path.to_path_buf()));
            } else {
                match walked_file(&path, rel_path.clone(), entry.kind, entry.stat) {
                    Ok(file) => files.extend(file),
                    Err(error) => failures.note(&rel_path, &error),
                }
            }
        }
        let nested: Vec<Vec<WalkedFile>> = subdirs
            .par_iter()
            .map(|(dir, rel_dir)| walk_dir(dir, rel_dir, root, ignore, strict_paths, failures))
            .collect::<Result<_>>()?;
        files.reserve(nested.iter().map(Vec::len).sum());
        files.extend(nested.into_iter().flatten());
        Ok(files)
    }

    // The walk only touches the filesystem and the stat cache only the
    // store, so load the cache meanwhile.
    let cache_rows = OnceLock::new();
    let load_cache = || -> Result<PathIndex<'_>> {
        let rows = if policy.use_cache || policy.update_cache {
            repo.stat_cache_rows()?
        } else {
            StatCacheRows::default()
        };
        let rows = cache_rows.get_or_init(|| rows);
        Ok(index_paths(rows.iter().map(|row| row.path)))
    };
    let failures = Arc::new(ReadFailures::default());
    let (inventory, cache) = std::thread::scope(|scope| {
        let cache = scope.spawn(load_cache);
        let inventory = walk_dir(
            root,
            Path::new(""),
            root,
            ignore,
            policy.verify_stable,
            &failures,
        );
        (inventory, cache.join())
    });
    let inventory = inventory?;
    if let Some(after_inventory) = after_inventory {
        after_inventory();
    }
    // Only a capture looks at the inventory again.
    let before_capture = policy.verify_stable.then(|| inventory.clone());
    let mut files = inventory;
    if let Some(selected) = capture_selection {
        files.retain(|file| selected(&file.rel_path));
    }

    // The working-tree stat cache. A file whose (mtime, ctime, size) all match
    // a cached row reuses that row's blob hash — no read, no re-hash. This is
    // what makes `oak status` cheap on huge trees where almost nothing
    // changed; ctime is what keeps it from being fooled by a forged (mtime,
    // size) (see `StatCacheEntry`).
    activity.set_message("Checking stat cache...");
    let mut cache = cache.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    let cached_row = |cache: &PathIndex<'_>, path: &str| {
        let index = *cache.get(path)?;
        cache_rows.get().and_then(|rows| rows.get(index))
    };

    // Phase 2: resolve each file to a manifest entry. Cache hits are pure
    // lookups; misses read + hash + store the blob, all through one
    // `put_blob_sources` batch: the backend reads, hashes, and encodes the
    // files fused per file in parallel and streams them into a single
    // transaction — instead of one autocommit (WAL append + sync) per changed
    // file — while bounding in-flight content by the size hints. Each miss
    // also emits a fresh cache row to persist.
    let cached_hash = |f: &WalkedFile, row: Option<StatCacheRow<'_>>| -> Option<Hash> {
        // Trust a cached hash only in cache mode, and only when mtime,
        // ctime, AND size all match. ctime is the forgery guard: an edit
        // that reuses an old mtime at the same size still bumps ctime, so
        // it misses here and gets re-hashed below (see `StatCacheEntry`).
        // `oak pull --continue` passes `use_cache = false` to force a
        // re-hash regardless (see `scan_working_dir_no_cache`).
        if !policy.use_cache {
            return None;
        }
        let mtime_ns = f.mtime_ns?;
        let row = row?;
        (row.mtime_ns == mtime_ns && row.ctime_ns == f.ctime_ns && row.size == f.size)
            .then(|| Hash(row.blob_hash.to_string()))
    };
    // Every row a file still has. When that is all of them, no cached path can
    // have vanished, which lets a steady-state `oak status` skip looking for
    // rows to prune.
    let (hashes, rows_found): (Vec<Option<Hash>>, Vec<bool>) = files
        .par_iter()
        .with_min_len(1024)
        .map(|f| {
            let row = cached_row(&cache, &f.rel_path);
            (cached_hash(f, row), row.is_some())
        })
        .unzip();
    let may_have_removed_paths = rows_found.iter().filter(|found| **found).count() != cache.len();
    let mut entries: Vec<ManifestEntry> = Vec::with_capacity(files.len());
    let mut misses: Vec<WalkedFile> = Vec::new();
    for (f, hash) in files.into_iter().zip(hashes) {
        match hash {
            Some(blob_hash) => entries.push(ManifestEntry {
                path: f.rel_path,
                blob_hash,
                mode: f.mode,
            }),
            None => misses.push(f),
        }
    }

    // Before any of them is read: an edit after its file was read can only
    // hide behind times from this moment on.
    let clock = (policy.update_cache && !misses.is_empty())
        .then(|| repo.stat_cache_clock())
        .flatten();

    // Hand the backend deferred readers, not pre-read contents: the backend
    // fuses read + hash + encode per file and streams the results straight
    // into its store, so one file's read overlaps another's hashing AND the
    // already-finished files' inserts (pre-partitioned batches had barriers at
    // every boundary, which serialized snapshots of a few large files). The
    // size hint — the walk's stat size — is what lets the backend bound its
    // in-flight content without those batches. A symlink's content is its
    // target path (read via `readlink`), never the bytes it points at — that's
    // what makes it round-trip with the symlink entry the git import / commit
    // recorded.
    let mut sources: Vec<BlobSource> = misses
        .iter()
        .map(|f| {
            let abs_path = f.abs_path(root);
            let is_symlink = f.mode == FileMode::Symlink;
            let rel_path = f.rel_path.clone();
            let expected_size = f.stable_size;
            let expected_mtime = f.stable_mtime;
            let expected_ctime_ns = f.stable_ctime_ns;
            let verify_stable = policy.verify_stable;
            let failures = failures.clone();
            let size = f.size.max(0) as u64;
            // A scan that stores nothing keeps what a diff could show.
            let large = if policy.store_misses {
                oak_core::LARGE_FILE_THRESHOLD
            } else {
                oak_core::MAX_TEXT_DIFF_BYTES as u64 + 1
            };
            if size >= large && !is_symlink {
                return BlobSource::from_reader(size, move || {
                    let verify = move |abs_path: &Path, rel_path: &str| {
                        if !verify_stable {
                            return Ok(());
                        }
                        verify_capture_file_metadata(
                            abs_path,
                            rel_path,
                            false,
                            expected_size,
                            expected_mtime,
                            expected_ctime_ns,
                        )
                    };
                    verify(&abs_path, &rel_path)?;
                    let file = match fs::File::open(&abs_path) {
                        Ok(file) => file,
                        Err(error)
                            if verify_stable && error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            return Err(OakError::WorktreeCaptureRaced {
                                detail: format!(
                                    "{rel_path:?} could not be read consistently: IO error: {error}"
                                ),
                            });
                        }
                        Err(error) => {
                            failures.note(&rel_path, &error);
                            return Ok(Box::new(std::io::empty()));
                        }
                    };
                    Ok(Box::new(ScannedFile {
                        file,
                        at_end: Some(Box::new(move || verify(&abs_path, &rel_path))),
                    }))
                });
            }
            BlobSource::new(Some(size), move || {
                if verify_stable {
                    verify_capture_file_metadata(
                        &abs_path,
                        &rel_path,
                        is_symlink,
                        expected_size,
                        expected_mtime,
                        expected_ctime_ns,
                    )?;
                }
                let content = if is_symlink {
                    symlink_target_bytes(&abs_path)
                } else {
                    fs::read(&abs_path).map_err(OakError::from)
                };
                let content = match content {
                    Err(OakError::Io(error))
                        if verify_stable && error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        return Err(OakError::WorktreeCaptureRaced {
                            detail: format!(
                                "{rel_path:?} could not be read consistently: IO error: {error}"
                            ),
                        });
                    }
                    // Go on without it, so that one scan finds every such
                    // file. The empty content standing in for it is dropped
                    // with its entry below.
                    Err(OakError::Io(error)) => {
                        failures.note(&rel_path, &error);
                        return Ok(Vec::new());
                    }
                    content => content?,
                };
                if verify_stable {
                    verify_capture_file_metadata(
                        &abs_path,
                        &rel_path,
                        is_symlink,
                        expected_size,
                        expected_mtime,
                        expected_ctime_ns,
                    )?;
                }
                Ok(content)
            })
        })
        .collect();
    // Commit stores misses through the backend so it gets canonical OIDs and
    // durable blobs. Status only needs hashes for classification, so it hashes
    // the read bytes in memory and keeps them available for rename scoring.
    if !misses.is_empty() {
        activity.set_message(format!("Hashing {} changed file(s)...", misses.len()));
    }
    let mut ephemeral_blobs = HashMap::new();
    seal_encrypted_sources(
        repo,
        misses.iter().map(|f| f.rel_path.as_str()),
        &mut sources,
        (!policy.store_misses).then_some(&mut ephemeral_blobs),
    )?;
    let hashes: Vec<Hash> = if policy.store_misses {
        repo.put_blob_sources(sources)?
    } else {
        sources
            .into_par_iter()
            .map(|source| -> Result<(Hash, Option<Vec<u8>>)> {
                let content = match source.content {
                    BlobContent::Bytes(read) => read()?,
                    // Nothing shows a file this large, so only its hash is
                    // kept.
                    BlobContent::Reader(open) => {
                        return Ok((oak_core::hash_reader(&mut *open()?)?.0, None));
                    }
                };
                let hash = repo.hash_blob_content(&content);
                Ok((hash, Some(content)))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .map(|(hash, content)| {
                if let Some(content) = content {
                    ephemeral_blobs.entry(hash.clone()).or_insert(content);
                }
                hash
            })
            .collect()
    };
    let without_content = std::mem::take(&mut *failures.without_content.lock().unwrap());
    let mut unreadable = std::mem::take(&mut *failures.unreadable.lock().unwrap());
    unreadable.sort_by(|a, b| a.path.cmp(&b.path));
    if !unreadable.is_empty() && !policy.note_unreadable {
        return Err(unreadable_error(&unreadable, ""));
    }
    let mut upserts = Vec::new();
    for (f, blob_hash) in misses.into_iter().zip(hashes) {
        if without_content.contains(&f.rel_path) {
            continue;
        }
        // A scan that stores nothing can only vouch for bytes the store has:
        // those the file's old row named. They are what a copied or touched
        // file holds, which every status would otherwise read again.
        let old = cached_row(&cache, &f.rel_path);
        let stored =
            policy.store_misses || old.is_some_and(|row| row.blob_hash == blob_hash.as_str());
        if let (Some(mtime_ns), true) = (f.mtime_ns, stored && policy.update_cache) {
            let mut row = StatCacheEntry {
                mtime_ns,
                ctime_ns: f.ctime_ns,
                size: f.size,
                blob_hash: blob_hash.clone(),
            };
            if let Some(clock) = clock {
                row.size = row.size_as_of(clock);
            }
            if old.is_none_or(|old| old.to_entry() != row) {
                upserts.push((f.rel_path.clone(), row));
            }
        }
        entries.push(ManifestEntry {
            path: f.rel_path,
            blob_hash,
            mode: f.mode,
        });
    }

    // Phase 3: persist cache changes. Only rebuild the full path set when the
    // walk could have dropped a cached path; steady-state scans with no path
    // churn can write miss upserts directly (or skip the call entirely).
    if policy.update_cache {
        activity.set_message("Updating stat cache...");
        let removed: Vec<String> = if may_have_removed_paths {
            for entry in &entries {
                cache.remove(entry.path.as_str());
            }
            cache
                .into_keys()
                .filter(|path| !is_unreadable(path, &unreadable))
                .map(str::to_string)
                .collect()
        } else {
            Vec::new()
        };
        let updated = repo.update_stat_cache(&upserts, &removed);
        // A status only saves itself work here, so one that can't write (a
        // read-only checkout, another command writing) still answers.
        if policy.store_misses {
            updated?;
        }
    }

    if let Some(mut before) = before_capture {
        let after = walk_dir(
            root,
            Path::new(""),
            root,
            ignore,
            policy.verify_stable,
            &failures,
        );
        let mut after = after.map_err(|error| OakError::WorktreeCaptureRaced {
            detail: format!("the working-tree inventory changed: {error}"),
        })?;
        before.sort_by(|a, b| a.rel_path.as_bytes().cmp(b.rel_path.as_bytes()));
        after.sort_by(|a, b| a.rel_path.as_bytes().cmp(b.rel_path.as_bytes()));
        if before != after {
            return Err(OakError::WorktreeCaptureRaced {
                detail: "the working-tree path or metadata inventory changed".to_string(),
            });
        }
    }

    if !cfg!(unix) {
        let branch = repo.get_current_branch_name()?;
        let head = clean_check_head(repo, branch.as_deref())?;
        let commit = match head {
            Some(head) => repo.get_commit_links(&head)?,
            None => None,
        };
        if let Some(commit) = commit {
            let special = special_modes(repo, &commit.manifest_hash)?;
            carry_modes(root, &mut entries, |path| special.get(path).copied());
        }
    }

    Ok(WorkingDirScan {
        entries,
        ephemeral_blobs,
        unreadable,
    })
}

/// Give scanned files the mode `tracked` has for their path. For working trees
/// that can't hold one (Windows): there a script has no executable bit and a
/// symlink is checked out as a file holding its target, so the disk says
/// "regular" for both, and committing that would turn every script and link in
/// the repository into a plain file. A real symlink on disk is the user's and
/// stays one.
pub(crate) fn carry_tracked_modes(root: &Path, entries: &mut [ManifestEntry], tracked: &Manifest) {
    let modes: HashMap<&str, FileMode> = tracked
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.mode))
        .collect();
    carry_modes(root, entries, |path| modes.get(path).copied());
}

/// The scripts and symlinks of the tree at `root`: every file whose mode isn't
/// the regular one. A folder that isn't stored locally is left out rather than
/// an error, so a scan needs no more of HEAD here than on other platforms.
fn special_modes(repo: &dyn Repository, root: &Hash) -> Result<HashMap<String, FileMode>> {
    let mut found = HashMap::new();
    let mut folders = vec![(String::new(), root.clone())];
    while let Some((prefix, hash)) = folders.pop() {
        let Some(tree) = repo.get_tree(&hash)? else {
            continue;
        };
        for entry in tree.entries {
            let path = format!("{prefix}{}", entry.name);
            if entry.kind == oak_core::TreeEntryKind::Tree {
                folders.push((path + "/", entry.hash));
            } else if entry.mode != FileMode::Regular {
                found.insert(path, entry.mode);
            }
        }
    }
    Ok(found)
}

fn carry_modes(
    root: &Path,
    entries: &mut [ManifestEntry],
    tracked: impl Fn(&str) -> Option<FileMode>,
) {
    for entry in entries {
        let Some(mode) = tracked(&entry.path) else {
            continue;
        };
        if mode == entry.mode {
            continue;
        }
        let real_link = entry.mode == FileMode::Symlink
            && fs::symlink_metadata(root.join(&entry.path))
                .is_ok_and(|md| md.file_type().is_symlink());
        if !real_link {
            entry.mode = mode;
        }
    }
}

/// Replace the sources under encrypted paths with their encrypted blobs, so
/// the hashing and storing below only ever see ciphertext for them. `retain`
/// keeps each file's plaintext under its blob's hash, for showing.
fn seal_encrypted_sources<'a>(
    repo: &dyn Repository,
    paths: impl Iterator<Item = &'a str>,
    sources: &mut [BlobSource],
    mut retain: Option<&mut HashMap<Hash, Vec<u8>>>,
) -> Result<()> {
    let Some(codec) = repo.codec()? else {
        return Ok(());
    };
    for (path, source) in paths.zip(sources) {
        if codec.covering(path).is_none() {
            continue;
        }
        let plain = std::mem::replace(source, BlobSource::from_content(Vec::new()));
        let content = plain.read()?;
        let sealed = repo.worktree_blob(path, content.clone())?;
        if let Some(retain) = retain.as_deref_mut() {
            retain.insert(repo.hash_blob_content(&sealed), content);
        }
        *source = BlobSource::from_content(sealed);
    }
    Ok(())
}

/// A large file being scanned, which checks at its end that it is still the
/// file the walk saw.
struct ScannedFile {
    file: fs::File,
    at_end: Option<Box<dyn FnOnce() -> Result<()>>>,
}

impl std::io::Read for ScannedFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(buf)?;
        if read == 0 && !buf.is_empty() {
            if let Some(check) = self.at_end.take() {
                check().map_err(std::io::Error::other)?;
            }
        }
        Ok(read)
    }
}

fn verify_capture_file_metadata(
    path: &Path,
    rel_path: &str,
    is_symlink: bool,
    expected_size: u64,
    expected_mtime: Option<std::time::SystemTime>,
    expected_ctime_ns: i64,
) -> Result<()> {
    let md = fs::symlink_metadata(path).map_err(|error| OakError::WorktreeCaptureRaced {
        detail: format!("{rel_path:?} changed while it was captured: {error}"),
    })?;
    let (_, _, ctime_ns) = file_stat_for_cache(&md);
    if md.len() != expected_size
        || md.modified().ok() != expected_mtime
        || ctime_ns != expected_ctime_ns
        || md.file_type().is_symlink() != is_symlink
        || (!is_symlink && !md.file_type().is_file())
    {
        return Err(OakError::WorktreeCaptureRaced {
            detail: format!("{rel_path:?} changed while its bytes were read"),
        });
    }
    Ok(())
}

fn scan_relative_path(path: &Path, strict: bool) -> Result<String> {
    if strict {
        return capture_path_string(path);
    }
    // On Unix a backslash is a literal filename byte. Normalizing it would
    // commit a different path (or alias another file) while reporting success.
    #[cfg(unix)]
    if path.as_os_str().as_encoded_bytes().contains(&b'\\') {
        return Err(OakError::InvalidPath(format!(
            "Oak cannot represent the literal backslash in path {path:?}; rename it, or ignore it in .oakignore"
        )));
    }
    Ok(path.to_string_lossy().replace('\\', "/"))
}

/// Convert a physical path without silently changing
/// its identity. On Unix a backslash is a filename byte, not a separator;
/// Oak's tree format cannot round-trip it as a distinct physical path.
fn capture_path_string(path: &Path) -> Result<String> {
    let path = path.to_str().ok_or_else(|| {
        OakError::InvalidPath(
            "Oak cannot represent a non-UTF-8 path in the working tree".to_string(),
        )
    })?;
    #[cfg(unix)]
    if path.contains('\\') {
        return Err(OakError::InvalidPath(format!(
            "Oak cannot represent the literal backslash in path {path:?}; rename the path"
        )));
    }
    Ok(path.replace('\\', "/"))
}

/// Read a symlink's target as the bytes oak stores for it — the raw target
/// path, matching what git records as a symlink blob (and what
/// `oak clone` of a git repo imports). Never follows the link.
#[cfg(unix)]
pub(crate) fn symlink_target_bytes(path: &std::path::Path) -> Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(fs::read_link(path)?.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
pub(crate) fn symlink_target_bytes(path: &std::path::Path) -> Result<Vec<u8>> {
    Ok(slashed_link_target(&fs::read_link(path)?.to_string_lossy()).into_bytes())
}

/// A Windows symlink's target as every other system reads it: with `/`, which
/// Windows follows as well. Stored with `\`, the link would point nowhere on
/// macOS and Linux, where that is a character of the name.
#[cfg(any(not(unix), test))]
fn slashed_link_target(target: &str) -> String {
    target.replace('\\', "/")
}

/// Extract the stat-cache triple `(size, mtime_ns, ctime_ns)` from a file's
/// metadata. `mtime_ns` is `None` when the platform can't report a
/// modification time (then the file is never cached and always re-hashed).
/// `ctime_ns` (inode change time) is the forgery guard on top of
/// `(mtime, size)`: it bumps on any content write or mtime reset and can't be
/// moved backwards from userspace; it's 0 where there's no POSIX ctime (e.g.
/// Windows), degrading the hit check to `(mtime, size)`. Shared by the
/// working-dir walk and by [`stat_cache_upsert`] so the two never drift.
pub(crate) fn file_stat_for_cache(md: &fs::Metadata) -> (i64, Option<i64>, i64) {
    let size = md.len() as i64;
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64);
    #[cfg(unix)]
    let ctime_ns = {
        use std::os::unix::fs::MetadataExt;
        md.ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(md.ctime_nsec())
    };
    #[cfg(not(unix))]
    let ctime_ns = 0i64;
    (size, mtime_ns, ctime_ns)
}

/// Build a stat-cache upsert for a file a materializer just wrote to
/// `abs_path` with known content hash `blob_hash`. Returns `None` — meaning
/// "don't cache this path, let the next scan re-hash it" — when the file can't
/// be stat'd or the platform reports no mtime.
///
/// Callers that materialize the working tree (branch switch, sync/merge reset,
/// conflict write-out, pull) MUST refresh the cache for what they wrote: the
/// `stat_cache` table is keyed by path only and shared across every branch in
/// the working dir, so a row left over from another branch's version of a path
/// would otherwise be trusted on the next scan and silently record a foreign
/// blob — the data-integrity bug this guards. Stat after the write *and* any
/// permission change, since chmod also bumps ctime.
pub(crate) fn stat_cache_upsert(
    rel_path: &str,
    abs_path: &Path,
    blob_hash: &Hash,
) -> Option<(String, StatCacheEntry)> {
    let md = fs::metadata(abs_path).ok()?;
    let (size, mtime_ns, ctime_ns) = file_stat_for_cache(&md);
    Some((
        rel_path.to_string(),
        StatCacheEntry {
            mtime_ns: mtime_ns?,
            ctime_ns,
            size,
            blob_hash: blob_hash.clone(),
        },
    ))
}

/// Refresh the stat cache after a materialization wrote `upserts` to the
/// working tree, dropping rows for paths no longer present so the cache stays
/// a faithful mirror of the on-disk tree. Mirrors [`scan_working_dir`]'s
/// phase-3 pruning.
///
/// Pass one upsert per file the materializer actually wrote; any cached path
/// not in `upserts` is treated as vanished and pruned. Callers that only *add*
/// files without deleting (the conflict write-out) should instead upsert
/// directly with an empty `removed` set.
pub(crate) fn refresh_stat_cache_after_materialize(
    repo: &dyn Repository,
    upserts: Vec<(String, StatCacheEntry)>,
) -> Result<()> {
    let upserted: HashSet<&str> = upserts.iter().map(|(p, _)| p.as_str()).collect();
    let removed: Vec<String> = repo
        .load_stat_cache()?
        .into_keys()
        .filter(|k| !upserted.contains(k.as_str()))
        .collect();
    repo.update_stat_cache(&upserts, &removed)
}

/// Options that can tweak commit behavior beyond message + path.
///
/// Kept as a struct (not extra `run_*` variants) so callsites that don't care
/// — primarily tests — stay on the simpler [`run`] entry point and aren't
/// disturbed when we add new toggles.
#[derive(Debug, Default, Clone)]
pub struct CommitOptions {
    /// Skip both `pre-commit` and `post-commit` hooks. Mirrors `git commit
    /// --no-verify`.
    pub no_verify: bool,

    /// Commit files that leave an encrypted path.
    pub allow_decrypt: bool,

    /// Commit only changes under these paths (files or directories, absolute
    /// or cwd-relative). Empty — the default — commits every change.
    pub paths: Vec<PathBuf>,

    /// After creating the local commit, explicitly publish pending branch
    /// commits. Plain `oak commit` never contacts the remote.
    pub push: bool,

    /// Emit machine-readable JSON instead of human/piped commit output.
    pub json: bool,

    /// Suppress human success/no-op text. JSON output is still emitted when
    /// `json` is true.
    pub quiet: bool,
}

#[derive(Debug, Serialize)]
pub struct CommitJson {
    pub schema_version: u32,
    pub committed: bool,
    pub pushed: bool,
    pub published: bool,
    pub remote_contacted: bool,
    pub branch: String,
    pub head_before: Option<String>,
    pub head_after: Option<String>,
    pub change_counts: output::StatusChangeCountsJson,
    pub paths_sample: Vec<String>,
    pub paths_sample_omitted: usize,
    /// Files encrypted into this commit, when the repository has encrypted
    /// paths.
    #[serde(skip_serializing_if = "crate::output::usize_is_zero")]
    pub encrypted_files: usize,
    pub unpushed_commit_count: usize,
    /// Whether the pushed branch still merges into its parent (`--push`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_check: Option<super::merge_check::MergeCheckJson>,
    /// The same list under the name every other document uses.
    pub recommended_next_commands: Vec<String>,
    /// Older name for `recommended_next_commands`, kept for existing parsers.
    pub next_commands: Vec<String>,
}

#[derive(Debug)]
struct CommitOutcome {
    committed: bool,
    pushed: bool,
    published: bool,
    remote_contacted: bool,
    remote_configured: bool,
    branch: String,
    head_before: Option<String>,
    head_after: Option<String>,
    changes: Vec<FileChange>,
    /// How many of them were encrypted.
    encrypted: usize,
    unpushed_commit_count: usize,
    merge_check: Option<super::merge_check::MergeCheckJson>,
}

impl CommitOutcome {
    fn json(&self) -> CommitJson {
        let paths_sample: Vec<String> = self
            .changes
            .iter()
            .take(output::COMPACT_CHANGE_LIMIT)
            .map(|change| change.path.clone())
            .collect();
        let next_commands = self
            .merge_check
            .as_ref()
            .filter(|check| check.has_conflicts())
            .map(|check| check.recommended_next_commands.clone())
            .unwrap_or_else(|| {
                commit_next_commands(
                    self.unpushed_commit_count,
                    self.pushed,
                    self.remote_configured,
                )
            });
        CommitJson {
            schema_version: crate::work_state::SCHEMA_VERSION,
            committed: self.committed,
            pushed: self.pushed,
            published: self.published,
            remote_contacted: self.remote_contacted,
            branch: self.branch.clone(),
            head_before: self.head_before.clone(),
            head_after: self.head_after.clone(),
            change_counts: commit_change_counts(&self.changes),
            paths_sample,
            paths_sample_omitted: self
                .changes
                .len()
                .saturating_sub(output::COMPACT_CHANGE_LIMIT),
            encrypted_files: self.encrypted,
            unpushed_commit_count: self.unpushed_commit_count,
            merge_check: self.merge_check.clone(),
            recommended_next_commands: next_commands.clone(),
            next_commands,
        }
    }
}

/// Create a commit within the current branch using default options.
///
/// Local commits no longer carry messages — the source of truth for "what
/// happened" is the branch description, which becomes the (single) main
/// commit's message at squash-merge time on the server.
pub fn run(path: &Path) -> Result<()> {
    run_with_options(path, CommitOptions::default())
}

/// Variant of [`run`] that accepts behavioral toggles.
pub fn run_with_options(path: &Path, opts: CommitOptions) -> Result<()> {
    let no_verify = opts.no_verify;
    let push_after_commit = opts.push;
    output::vlog("commit: start");
    // `oak commit` somewhere with no repository: rather than erroring out,
    // offer to initialize one right here (interactive only). This is the same
    // courtesy `oak status` extends, and it lets a brand-new project go from
    // `oak commit` straight to a tracked repo — and, after the commit, an
    // offer to push it up as a new repo on the server.
    let ctx = match crate::resolve::resolve(path) {
        Ok(ctx) => ctx,
        Err(OakError::RepoNotFound) => match offer_init_here(path)? {
            Some(ctx) => ctx,
            None => return Err(OakError::RepoNotFound),
        },
        Err(e) => return Err(e),
    };
    let work_tree = ctx.work_tree.clone();
    let _lock =
        crate::workdir_lock::WorkdirLock::acquire_wait(&ctx.oak_dir, Duration::from_secs(2))?;

    let repo = ctx.open()?;
    output::vlog("commit: opened repo + acquired workdir lock");

    // Get branch name from DB / git HEAD
    // A detached HEAD (`oak switch --detach`, `oak clone --detached`) has no
    // branch to advance; name the exact way forward instead of a bare
    // "branch not found".
    let branch_name = repo.get_current_branch_name()?.ok_or_else(|| {
        OakError::DetachedHeadCommit(format!(
            "{DETACHED_HEAD_COMMIT_REFUSAL} Create a branch first: oak switch -c <name> (it starts from the latest main, not from this commit, and keeps your uncommitted edits)"
        ))
    })?;

    // Verify the branch exists and is open.
    let branch = repo
        .get_branch(&branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.clone()))?;

    if branch.status == BranchStatus::Closed {
        return Err(OakError::BranchClosed(branch_name.clone()));
    }
    let remote_configured = repo.get_metadata(MetadataKey::RemoteUrl)?.is_some()
        && repo.get_metadata(MetadataKey::RepoOwner)?.is_some()
        && repo.get_metadata(MetadataKey::RepoName)?.is_some();

    if push_after_commit {
        preflight_push_after_commit(&work_tree, repo.as_ref())?;
    }

    // Run pre-commit hook before scanning so a hook that mutates working-tree
    // files (e.g. `cargo fmt`) is reflected in the commit. For `--push`, the
    // publish preflight above runs first so a missing remote link never changes
    // the tree or HEAD before failing.
    if !no_verify {
        hooks::run_hook(&ctx, "pre-commit", true)?;
    }

    let ignore = IgnorePatterns::new(&work_tree)?;

    // Get branch head as parent hash. If this branch has no commits yet,
    // inherit the parent branch's head so the first commit diffs against it
    // and is recorded as its child.
    let parent_hash = resolve_effective_head(repo.as_ref(), &branch_name)?;

    // The scan of the working directory and the parent's manifest (below)
    // don't depend on each other, so they overlap, as in `oak status`.
    let (scan, old_manifest) = rayon::join(
        || {
            scan_working_dir_inner(
                &work_tree,
                repo.as_ref(),
                &ignore,
                ScanPolicy::commit().noting_unreadable(),
                None,
                None,
            )
        },
        || manifest_for_head_or_empty(repo.as_ref(), parent_hash.as_ref(), &branch_name),
    );
    let WorkingDirScan {
        mut entries,
        mut unreadable,
        ..
    } = scan?;
    output::vlog(&format!(
        "commit: scanned working dir ({} entries)",
        entries.len()
    ));

    // Whether this is the first commit reachable from the current branch.
    // Plain commits stay local even in this case; the flag only feeds verbose
    // diagnostics now that publishing is explicit.
    let is_first_commit = parent_hash.is_none();

    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    );
    let filters = super::diff::resolve_filters(path, &work_tree, &opts.paths)?;
    if let Some(c) = &cone {
        if let Some(outside) = filters.iter().find(|f| !c.intersects(f)) {
            return Err(OakError::InvalidArgument(format!(
                "'{outside}' is outside the sparse cone ({}); sparse commits carry out-of-cone paths forward unchanged, so changes there can't be committed. Widen the cone with `oak sparse add {}` first",
                c.prefixes().join(", "),
                output::shell_quote(outside)
            )));
        }
    }

    // Get old manifest for comparison. A sparse working tree deliberately has
    // no bytes outside its cone, but the full manifest identity is retained so
    // the commit can carry those entries forward unchanged.
    let old_manifest = old_manifest?;

    // What an unreadable file holds isn't known, so a commit it belongs in
    // can't be made. One of other paths leaves it as it was.
    carry_unreadable(&mut entries, &unreadable, &old_manifest);
    unreadable.retain(|u| {
        cone.as_ref().is_none_or(|cone| cone.intersects(&u.path))
            && (filters.is_empty()
                || super::diff::path_matches(&u.path, &filters)
                || filters
                    .iter()
                    .any(|filter| super::diff::path_matches(filter, std::slice::from_ref(&u.path))))
    });
    if !unreadable.is_empty() {
        return Err(unreadable_error(
            &unreadable,
            ". To commit other work first, name its paths: oak commit <paths>",
        ));
    }

    // Files sharing a name here are committed as they were, unless edited.
    {
        let (mut old, mut new) =
            differing_entries(&old_manifest, &index_manifest(&old_manifest), &entries);
        if let Some(cone) = &cone {
            old.entries.retain(|entry| cone.covers(&entry.path));
        }
        let looked_changed: HashSet<String> = new.iter().map(|e| e.path.clone()).collect();
        let settled = settle_twins(
            repo.as_ref(),
            &work_tree,
            &old_manifest,
            &mut old.entries,
            &mut new,
        )?;
        if !settled.is_empty() {
            let changed: HashSet<&str> = new.iter().map(|e| e.path.as_str()).collect();
            entries
                .retain(|e| !looked_changed.contains(&e.path) || changed.contains(e.path.as_str()));
            entries.extend(
                old_manifest
                    .entries
                    .iter()
                    .filter(|entry| settled.contains(&entry.path))
                    .cloned(),
            );
        }
    }

    // Only its entries are read: what the commit stores is built below, so
    // its tree isn't hashed here as well.
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let new_manifest = Manifest {
        hash: oak_core::Tree::empty_hash(),
        entries,
    };
    if let Some(c) = &cone {
        warn_ignored_outside_cone(&changes_outside_cone(
            repo.as_ref(),
            &new_manifest,
            &old_manifest,
            c,
        )?);
    }

    // Compute file changes. The manifest-level diff catches exact-hash
    // renames (pure moves with no edit); content-similarity promotes any
    // rename-with-edit pairs in the same pass.
    let renames = RenameConfig::default();
    let load = |h: &Hash| repo.readable_start(h, renames.max_file_bytes);
    let mut changes = match cone.as_ref() {
        None => old_manifest.diff_with_content_renames(&new_manifest, load, &renames)?,
        Some(cone) => manifest_in_cone(&old_manifest, Some(cone)).diff_with_content_renames(
            &manifest_in_cone(&new_manifest, Some(cone)),
            load,
            &renames,
        )?,
    };
    output::vlog(&format!(
        "commit: diffed manifest ({} changes)",
        changes.len()
    ));
    reject_mismatched_known_loss_replacements(repo.as_ref(), &old_manifest, &changes)?;

    // A rename that is only this filesystem's spelling of a tracked file
    // (an update kept the old name; see `kept_spellings`) would commit the
    // old spelling back over the branch's. Refuse a whole-tree commit rather
    // than record it, or quietly leave it out; naming paths commits exactly
    // those, kept spelling included.
    if opts.paths.is_empty() {
        let kept = kept_spellings(&work_tree, &ctx.oak_dir, &changes);
        if let Some(hint) = kept_spelling_hint(&kept) {
            output::note_kept_spellings(kept.iter().map(|(a, b)| (a.as_str(), b.as_str())));
            let mut spelled: Vec<&str> = kept
                .iter()
                .map(|(on_disk, tracked)| respelled_prefix(on_disk, tracked).0)
                .collect();
            spelled.sort_unstable();
            spelled.dedup();
            return Err(OakError::DirtyWorkingTree(format!(
                "Nothing committed: {} path(s) here would record an older spelling back over \
                 the tracked one. {hint}\nThen run `oak commit` again. To commit other work \
                 first, name only paths outside {} with `oak commit <paths>`",
                kept.len(),
                spelled
                    .iter()
                    .map(|path| format!("'{path}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }

    // Two tracked names that are one file here can't both be on disk, so the
    // scan reads one as deleted and the other as edited. Nobody made those
    // changes, and committing them would lose a file for everyone. Checked
    // below, against what this commit takes in.
    let folded = folded_twins(&work_tree, &old_manifest, &changes);

    // Check if there are any changes
    if changes.is_empty() {
        let mut outcome = CommitOutcome {
            committed: false,
            pushed: false,
            published: false,
            remote_contacted: false,
            remote_configured,
            branch: branch_name.clone(),
            head_before: parent_hash.as_ref().map(|h| h.to_string()),
            head_after: parent_hash.as_ref().map(|h| h.to_string()),
            changes: Vec::new(),
            encrypted: 0,
            unpushed_commit_count: unmerged_commit_count(repo.as_ref(), &branch_name)?,
            merge_check: None,
        };
        finalize_commit_outcome(
            &work_tree,
            repo.as_ref(),
            &opts,
            &mut outcome,
            0,
            Some("Nothing to commit"),
        )?;
        return Ok(());
    }

    // Scope the commit to the user's paths, if any were given. Selection uses
    // the exact filter `oak diff <paths>` applies, so a scoped diff and a
    // scoped commit always agree on which files are in. Whatever isn't
    // selected keeps its parent-commit state in the new manifest and stays a
    // working-tree change for a later commit.
    let mut unselected = {
        let total = changes.len();
        changes = super::diff::filter_changes(changes, &filters);
        total - changes.len()
    };

    let folded = folded_in(&work_tree, folded, &changes);
    if let Some((missing, twin)) = folded.first() {
        return Err(OakError::DirtyWorkingTree(format!(
            "Nothing committed: '{missing}' and '{twin}' are both tracked, but this filesystem \
             can't tell the two names apart and holds only one of them{}. Committing would \
             record a change nobody made. Commit other work by naming only its files with \
             `oak commit <paths>`, or rename one of the two where both can exist",
            match folded.len() {
                1 => String::new(),
                more => format!(" ({more} such paths)"),
            }
        )));
    }

    // Sparse checkout: out-of-cone files aren't materialized, so the working-
    // tree scan can't see them and the diff above reports each one as a
    // deletion. Drop those phantom changes and force the carry-forward path
    // (`scoped_manifest_entries` below), so a sparse commit preserves the
    // out-of-cone tree verbatim instead of erasing it.
    if let Some(c) = &cone {
        let total = changes.len();
        changes.retain(|ch| c.covers(&ch.path));
        unselected += total - changes.len();
    }

    // A view checkout only holds its directories: work outside them would
    // be refused by the server's push, so refuse it here, naming the
    // `oak sparse add` that brings it in.
    let outside = super::view::outside_view(repo.as_ref(), changes.iter().map(|c| c.path.as_str()));
    if !outside.is_empty() {
        return Err(super::view::outside_view_error(outside));
    }

    // Path permissions: restricted (server-withheld) files were likewise never
    // materialized, so the diff reports each as a deletion. Drop those phantom
    // deletions and count them as unselected, which forces the carry-forward
    // path below — a commit must preserve the withheld entries verbatim, never
    // erase them from the branch.
    let restricted_paths =
        super::restricted::restricted_paths_in_manifest(repo.as_ref(), &old_manifest);
    if !restricted_paths.is_empty() {
        let restricted: std::collections::HashSet<&str> =
            restricted_paths.iter().map(String::as_str).collect();
        let total = changes.len();
        changes.retain(|ch| {
            ch.change_type != ChangeType::Deleted || !restricted.contains(ch.path.as_str())
        });
        unselected += total - changes.len();
    }
    let known_lost_paths =
        super::known_loss::known_lost_paths_in_manifest(repo.as_ref(), &old_manifest);
    if !known_lost_paths.is_empty() {
        let known_lost: std::collections::HashSet<&str> =
            known_lost_paths.iter().map(String::as_str).collect();
        let total = changes.len();
        changes.retain(|change| {
            change.change_type != ChangeType::Deleted || !known_lost.contains(change.path.as_str())
        });
        unselected += total - changes.len();
    }

    warn_changes_under_restricted_paths(&changes, &restricted_paths);

    if changes.is_empty() {
        let mut outcome = CommitOutcome {
            committed: false,
            pushed: false,
            published: false,
            remote_contacted: false,
            remote_configured,
            branch: branch_name.clone(),
            head_before: parent_hash.as_ref().map(|h| h.to_string()),
            head_after: parent_hash.as_ref().map(|h| h.to_string()),
            changes: Vec::new(),
            encrypted: 0,
            unpushed_commit_count: unmerged_commit_count(repo.as_ref(), &branch_name)?,
            merge_check: None,
        };
        finalize_commit_outcome(
            &work_tree,
            repo.as_ref(),
            &opts,
            &mut outcome,
            unselected,
            Some("No changes to commit in the given paths"),
        )?;
        return Ok(());
    }

    if !opts.allow_decrypt {
        let leaving = crate::crypt_state::leaving(repo.as_ref(), &changes)?;
        if !leaving.is_empty() && !confirm_leaving(&leaving, opts.json)? {
            return Err(OakError::LeavesEncryptedPath { paths: leaving });
        }
    }

    // Tracked files dropped solely because they're now ignored get a loud
    // callout: in the change list they look like ordinary deletions, and on a
    // big commit an over-broad ignore pattern can silently sweep thousands of
    // real files off the branch.
    warn_tracked_now_ignored(
        &changes,
        &work_tree,
        "will be removed from the branch by this commit",
    );

    // No commit message: under the new model, branch descriptions are the
    // source of truth for "what happened." A real message only gets
    // attached when the server squash-merges a feature branch into main.

    // Store the manifest and commit using the backend's canonical hashes
    // (BLAKE3 for sqlite, tree/commit OIDs for git), then advance refs through
    // one backend-aware transition. A scoped commit stores the parent manifest
    // with only the selected changes applied, not the full working-tree snapshot.
    // A sparse checkout must always carry forward the out-of-cone tree, even
    // when `unselected == 0`: the working-tree scan omits those paths, so
    // `new_manifest` lacks them and only the parent-manifest-based scoped build
    // preserves them.
    // A sparse checkout's HEAD holds only its in-cone entries, so its commit
    // edits HEAD's tree: only the directories on the way to a change are
    // read and rebuilt, and everything else keeps its hash. A small change to
    // a full checkout goes the same way: it comes to the same root without
    // hashing every directory again.
    let small = !old_manifest.entries.is_empty()
        && changes.len().saturating_mul(4) < old_manifest.entries.len();
    let edited_root = match cone.is_some() || small {
        true => Some(edit_head_tree(
            repo.as_ref(),
            &old_manifest,
            &new_manifest,
            &changes,
        )?),
        false => None,
    };
    let entries = if edited_root.is_some() {
        Vec::new()
    } else if unselected == 0 {
        new_manifest.entries.clone()
    } else {
        scoped_manifest_entries(&old_manifest, &new_manifest, &changes)
    };

    let files: Vec<FileChange> = changes
        .iter()
        .map(|c| FileChange {
            path: c.path.clone(),
            change_type: c.change_type,
            old_blob_hash: c.old_blob_hash.clone(),
            new_blob_hash: c.new_blob_hash.clone(),
            old_path: c.old_path.clone(),
            old_mode: None,
            new_mode: None,
        })
        .collect();

    let commit_hash = match edited_root {
        Some(built) => repo.put_tree_commit_and_advance_refs(
            branch_name.clone(),
            parent_hash.clone(),
            None,
            built.root_hash,
            &built.trees,
            String::new(),
            None,
            chrono::Utc::now(),
            files,
        )?,
        None => repo.put_commit_and_advance_refs(
            branch_name.clone(),
            parent_hash.clone(),
            None,
            entries,
            String::new(),
            None,
            chrono::Utc::now(),
            files,
        )?,
    };
    output::vlog("commit: stored commit object and updated refs");

    let mut outcome = CommitOutcome {
        committed: true,
        pushed: false,
        published: false,
        remote_contacted: false,
        remote_configured,
        branch: branch_name.clone(),
        head_before: parent_hash.as_ref().map(|h| h.to_string()),
        head_after: Some(commit_hash.to_string()),
        changes: changes.clone(),
        encrypted: crate::crypt_state::encrypted_count(repo.as_ref(), &changes),
        unpushed_commit_count: unmerged_commit_count(repo.as_ref(), &branch_name)?,
        merge_check: None,
    };

    finalize_commit_outcome(
        &work_tree,
        repo.as_ref(),
        &opts,
        &mut outcome,
        unselected,
        None,
    )?;

    // Post-commit hook (non-blocking — the commit already landed, so a hook
    // failure here only warns).
    if !no_verify {
        let _ = hooks::run_hook(&ctx, "post-commit", false);
    }

    if is_first_commit && !push_after_commit {
        output::vlog("commit: first local commit saved without publishing");
    }

    Ok(())
}

/// Ask a person whether files may leave their encrypted path. `false` without
/// asking when there is nobody to ask.
fn confirm_leaving(paths: &[String], json: bool) -> Result<bool> {
    if json || !output::can_prompt() {
        return Ok(false);
    }
    output::warning(&format!(
        "{} file(s) would leave an encrypted path, and the server would store them in plaintext:",
        paths.len()
    ));
    for path in paths.iter().take(output::COMPACT_CHANGE_LIMIT) {
        output::info(&format!("  {path}"));
    }
    dialoguer::Confirm::new()
        .with_prompt("Commit them anyway?")
        .default(false)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))
}

/// Manifest entries for a path-scoped commit: the parent commit's entries
/// with only the selected changes applied. Unselected paths keep their
/// parent-commit state — the working tree still differs from the new head
/// there, so `oak status` keeps reporting them after the commit.
pub(crate) fn scoped_manifest_entries(
    old_manifest: &Manifest,
    new_manifest: &Manifest,
    selected: &[FileChange],
) -> Vec<ManifestEntry> {
    let new_by_path: HashMap<&str, &ManifestEntry> = new_manifest
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let mut merged: BTreeMap<String, ManifestEntry> = old_manifest
        .entries
        .iter()
        .map(|e| (e.path.clone(), e.clone()))
        .collect();
    for change in selected {
        // A rename retires its old path along with landing the new one.
        if let Some(old) = change.old_path.as_deref() {
            merged.remove(old);
        }
        if change.change_type == ChangeType::Deleted {
            merged.remove(&change.path);
        } else if let Some(entry) = new_by_path.get(change.path.as_str()) {
            merged.insert(entry.path.clone(), (*entry).clone());
        }
    }
    merged.into_values().collect()
}

/// HEAD's tree (`old.hash`) with `selected` applied: what a sparse commit
/// stores. Equal to building the tree from the full parent snapshot with
/// [`scoped_manifest_entries`], without reading the rest of it.
fn edit_head_tree(
    repo: &dyn Repository,
    old: &Manifest,
    new: &Manifest,
    selected: &[FileChange],
) -> Result<oak_core::BuiltTree> {
    let new_by_path: HashMap<&str, &ManifestEntry> =
        new.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut upserts: Vec<ManifestEntry> = Vec::new();
    let mut removals: Vec<String> = Vec::new();
    for change in selected {
        if let Some(old_path) = change.old_path.as_deref() {
            removals.push(old_path.to_string());
        }
        if change.change_type == ChangeType::Deleted {
            removals.push(change.path.clone());
        } else if let Some(entry) = new_by_path.get(change.path.as_str()) {
            upserts.push((*entry).clone());
        }
    }
    // A path both removed (a rename's old side) and re-added stays added.
    let upserted: HashSet<&str> = upserts.iter().map(|e| e.path.as_str()).collect();
    removals.retain(|p| !upserted.contains(p.as_str()));
    removals.sort();
    removals.dedup();
    let mut fetch = |hash: &Hash| -> Result<oak_core::Tree> {
        repo.get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };
    let upserts = repo.encode_entries(upserts)?;
    let removals = removals
        .iter()
        .map(|path| repo.encode_path(path))
        .collect::<Result<Vec<_>>>()?;
    oak_core::edit_tree(&old.hash, &upserts, &removals, &mut fetch)
}

fn finalize_commit_outcome(
    work_tree: &Path,
    repo: &dyn Repository,
    opts: &CommitOptions,
    outcome: &mut CommitOutcome,
    unselected: usize,
    no_change_message: Option<&str>,
) -> Result<()> {
    if !opts.json && !opts.quiet && outcome.committed && !std::io::stdout().is_terminal() {
        // The hash is the only information a piped reader can't already know.
        if let Some(head) = &outcome.head_after {
            output::print_line(Hash(head.clone()).short());
        }
    } else if !opts.json && !opts.quiet {
        if outcome.committed {
            print_commit_human(outcome, unselected);
        } else if let Some(message) = no_change_message {
            output::info(message);
        }
    }

    if opts.push && outcome.unpushed_commit_count > 0 {
        outcome.remote_contacted = true;
        let suppress_output = opts.json || opts.quiet;
        match push_pending_commits(work_tree, suppress_output) {
            Ok(check) => {
                if let (Some(check), false) = (&check, suppress_output) {
                    check.report(&outcome.branch);
                }
                outcome.merge_check = check;
            }
            Err(err) => {
                let remaining = unmerged_commit_count(repo, &outcome.branch)
                    .unwrap_or(outcome.unpushed_commit_count);
                let (message, retry_command, manual_recovery_commands) =
                    if let OakError::PublicationUnconfirmed {
                        reconciliation_commands,
                        ..
                    } = &err
                    {
                        let mut commands = reconciliation_commands.clone();
                        commands.push("oak status --json".to_string());
                        (
                            format!(
                            "commit saved locally, but publication outcome is unconfirmed: {err}"
                        ),
                            None,
                            commands,
                        )
                    } else if let OakError::PushCapabilityUnavailable {
                        recommended_next_commands,
                        ..
                    } = &err
                    {
                        // Deterministic: the same push fails the same way
                        // until the server's capabilities change.
                        let mut commands = recommended_next_commands.clone();
                        commands.push("oak status --json".to_string());
                        (
                            format!("commit saved locally, but it cannot be published yet: {err}"),
                            None,
                            commands,
                        )
                    } else if matches!(
                        err,
                        OakError::RemoteRepoNotFound(_)
                            | OakError::NotLoggedIn { .. }
                            | OakError::AuthRequired { .. }
                    ) {
                        // The same push fails until the credential changes.
                        (
                            format!("commit saved locally, but push failed: {err}"),
                            Some("oak push".to_string()),
                            vec!["oak auth status --json".to_string(), "oak push".to_string()],
                        )
                    } else {
                        let (hint, retry, commands) = crate::contract::after_failed_push(&err);
                        (
                            format!(
                                "commit saved locally, but push failed: {}{hint}",
                                crate::contract::sentence(&err)
                            ),
                            retry,
                            commands,
                        )
                    };
                return Err(OakError::CommitPhaseFailed(Box::new(CommitPhaseError {
                    phase: "push".to_string(),
                    committed: outcome.committed,
                    pushed: false,
                    published: false,
                    remote_contacted: true,
                    branch: outcome.branch.clone(),
                    head_before: outcome.head_before.clone(),
                    head_after: outcome.head_after.clone(),
                    unpushed_commit_count: remaining,
                    message,
                    retry_command,
                    manual_recovery_commands,
                    cause: Some(Box::new(err)),
                })));
            }
        }
        outcome.pushed = true;
        outcome.published = true;
        outcome.unpushed_commit_count = 0;
    }

    if opts.json {
        output::print_json(&outcome.json())?;
    } else if !opts.quiet
        && outcome.committed
        && !opts.push
        && outcome.unpushed_commit_count > 0
        && std::io::stdout().is_terminal()
    {
        output::info("Committed locally. Run `oak push` to publish.");
    }

    Ok(())
}

fn print_commit_human(outcome: &CommitOutcome, unselected: usize) {
    let short = outcome
        .head_after
        .as_deref()
        .map(|head| Hash(head.to_string()).short().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    output::success(&format!(
        "Created commit {}{}{} on branch {}{}{}",
        output::colors::CYAN,
        short,
        output::colors::RESET,
        output::colors::CYAN,
        outcome.branch,
        output::colors::RESET,
    ));

    for change in &outcome.changes {
        if change.change_type == ChangeType::Renamed {
            if let Some(ref old_path) = change.old_path {
                output::item(&output::format_rename(old_path, &change.path));
            } else {
                output::item(&output::format_change_type(
                    change.change_type,
                    &change.path,
                ));
            }
        } else {
            output::item(&output::format_change_type(
                change.change_type,
                &change.path,
            ));
        }
    }

    if outcome.encrypted > 0 {
        output::info(&format!(
            "{} file{} encrypted",
            outcome.encrypted,
            if outcome.encrypted == 1 { "" } else { "s" },
        ));
    }
    if unselected > 0 {
        output::info(&format!(
            "{unselected} other change{} left uncommitted (see `oak status`)",
            if unselected == 1 { "" } else { "s" },
        ));
    }
}

fn preflight_push_after_commit(work_tree: &Path, repo: &dyn Repository) -> Result<()> {
    let remote = push::resolve_push_remote(work_tree, None)?;
    if remote.source == push::PushRemoteSource::Default {
        return Err(OakError::RepoNotLinked(format!(
            "This repository is not linked to an Oak remote repo. Run `{}` once to link it before using `oak commit --push`.",
            push::PUSH_REPO_PLACEHOLDER_COMMAND
        )));
    }
    let owner = repo.get_metadata(MetadataKey::RepoOwner)?.ok_or_else(|| {
        OakError::RepoNotLinked(format!(
            "This repository is not linked to an Oak remote repo. Run `{}` once to link it before using `oak commit --push`.",
            push::PUSH_REPO_PLACEHOLDER_COMMAND
        ))
    })?;
    let _repo_name = repo.get_metadata(MetadataKey::RepoName)?.ok_or_else(|| {
        OakError::RepoNotLinked(format!(
            "Repository metadata is missing the remote repo name. Re-clone with `oak clone <org>/<repo>` or re-link with `{}` before using `oak commit --push`.",
            push::PUSH_REPO_PLACEHOLDER_COMMAND
        ))
    })?;
    if owner.trim().is_empty() {
        return Err(OakError::RepoNotLinked(format!(
            "Repository metadata has an empty remote owner. Re-link with `{}` before using `oak commit --push`.",
            push::PUSH_REPO_PLACEHOLDER_COMMAND
        )));
    }

    // Authentication belongs to the same push path used by `oak push`.
    // Rejected publication retains the local checkpoint and returns the
    // existing push-phase failure receipt for retry.
    Ok(())
}

fn push_pending_commits(
    work_tree: &Path,
    suppress_output: bool,
) -> Result<Option<super::merge_check::MergeCheckJson>> {
    let remote = push::resolve_push_remote(work_tree, None)?;
    output::vlog(&format!("commit: --push to {}", remote.url));
    let rt = tokio::runtime::Runtime::new().map_err(|e| OakError::Http(e.to_string()))?;
    if suppress_output {
        output::begin_capture();
        let result = rt.block_on(push::run_resolved_checked(
            work_tree,
            &remote.url,
            remote.persist,
        ));
        let _captured = output::end_capture();
        result
    } else {
        output::print_line("");
        rt.block_on(push::run_resolved_checked(
            work_tree,
            &remote.url,
            remote.persist,
        ))
    }
}

fn commit_change_counts(changes: &[FileChange]) -> output::StatusChangeCountsJson {
    let mut counts = output::StatusChangeCountsJson::default();
    for change in changes {
        match change.change_type {
            ChangeType::Added => counts.added += 1,
            ChangeType::Modified => counts.modified += 1,
            ChangeType::Deleted => counts.deleted += 1,
            ChangeType::Renamed => counts.renamed += 1,
        }
    }
    counts
}

fn commit_next_commands(
    unpushed_commit_count: usize,
    pushed: bool,
    remote_configured: bool,
) -> Vec<String> {
    if unpushed_commit_count > 0 {
        vec![
            if remote_configured {
                "oak push".to_string()
            } else {
                push::PUSH_REPO_PLACEHOLDER_COMMAND.to_string()
            },
            "oak finish --desc-file <file> --json".to_string(),
        ]
    } else if pushed {
        vec!["oak finish --desc-file <file> --json".to_string()]
    } else {
        vec!["oak status --json".to_string()]
    }
}

/// `oak commit` was run somewhere with no Oak repository. Explain the situation
/// and (interactive only) offer to initialize one right here, returning the
/// resolved context when the user accepts. Returns `Ok(None)` when declined or
/// when stdin isn't a terminal, so the caller surfaces the normal
/// `RepoNotFound` error (whose message points at `oak init` / `oak clone`).
fn offer_init_here(path: &Path) -> Result<Option<crate::resolve::RepoContext>> {
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return Ok(None);
    }
    output::warning(&format!(
        "Not an Oak repository (no .oak found in {} or any parent).",
        path.display()
    ));
    let create = Confirm::new()
        .with_prompt("Initialize an Oak repository here so you can commit?")
        .default(true)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    if !create {
        return Ok(None);
    }
    output::blank();
    // Reached only past the stdin-terminal guard above, so init runs interactively.
    super::init::run(path, true)?;
    output::blank();
    Ok(Some(crate::resolve::resolve(path)?))
}

/// Get the current working directory status (for status command)
///
/// Tries to use the current branch head. If no branch is set,
/// falls back to the legacy get_head() for backward compatibility.
/// Resolve the effective head for a branch: its own head if present,
/// otherwise walk parent_branch until one has a head. Guards against cycles.
pub(crate) fn resolve_effective_head(repo: &dyn Repository, name: &str) -> Result<Option<Hash>> {
    let mut seen = std::collections::HashSet::new();
    let mut current = name.to_string();
    loop {
        if !seen.insert(current.clone()) {
            return Ok(None);
        }
        if let Some(h) = repo.get_branch_head(&current)? {
            return Ok(Some(h));
        }
        match repo.get_branch(&current)? {
            Some(b) => match b.parent_branch {
                Some(p) => current = p,
                None => return Ok(None),
            },
            None => return Ok(None),
        }
    }
}

/// How many commits on `branch_name` are waiting to be merged into its parent
/// — the branch's local work that a squash-merge onto `main` would carry.
///
/// This is just the number of commits authored on the branch (see
/// [`Repository::count_commits_for_branch`]): a branch starts seeded at its
/// parent's head with zero commits of its own, each `oak commit` adds one, and
/// merging squashes them onto the parent and drops you on a fresh branch with
/// zero again. It's deliberately offline — we don't diff against the local
/// `main` head, which is treated as unreliable/stale elsewhere (see `sync.rs`)
/// and would also force a network round-trip on the prompt's hot path.
pub(crate) fn unmerged_commit_count(repo: &dyn Repository, branch_name: &str) -> Result<usize> {
    repo.count_commits_for_branch(branch_name)
}

/// Tracked paths this change set records as deletions only because ignore
/// rules now cover them: the file is still on disk, but the working-tree scan
/// skipped it, so the manifest diff reads "tracked then, absent now" as a
/// deletion. Dropping such files is intentional — it's how a branch self-heals
/// after build artifacts get committed and then ignored — but it's also how an
/// over-broad pattern silently sweeps real files off the branch, so commit/
/// status/diff surface these loudly instead of letting them blend into the
/// change list. Paths gone from disk are excluded: those are genuine deletions
/// no matter what the ignore rules say.
pub fn tracked_now_ignored<'a>(
    changes: &'a [FileChange],
    work_tree: &Path,
    ignore: &IgnorePatterns,
) -> Vec<&'a str> {
    changes
        .iter()
        .filter(|c| c.change_type == ChangeType::Deleted)
        .filter(|c| is_tracked_path_now_ignored(&c.path, work_tree, ignore))
        .map(|c| c.path.as_str())
        .collect()
}

/// The single tracked-vs-ignored decision shared by every command that has to
/// answer "is this manifest path in the newly-ignored limbo state?": true when
/// ignore rules cover the path but it still exists on disk. The working-tree
/// scan skips such paths, so status/diff/commit report them as pending
/// deletions regardless of on-disk content — and `oak reset`/`oak restore`
/// cannot clear that report by rewriting files. Status's warning
/// ([`tracked_now_ignored`]) and reset/restore's explanation
/// ([`explain_now_ignored_unclearable`]) both route through this predicate so
/// the commands can never disagree about which paths are in this state (fb-25).
pub(crate) fn is_tracked_path_now_ignored(
    path: &str,
    work_tree: &Path,
    ignore: &IgnorePatterns,
) -> bool {
    // lstat, not stat: a now-ignored symlink still counts even when its
    // target dangles. A path gone from disk is a genuine deletion, not limbo.
    ignore.is_path_or_ancestors_ignored(path) && work_tree.join(path).symlink_metadata().is_ok()
}

/// How many now-ignored paths reset/restore list before eliding.
const NOW_IGNORED_EXPLAIN_LIMIT: usize = 10;

/// Explain (stderr) why `oak reset`/`oak restore` cannot clear the pending
/// deletion `oak status` reports for tracked-but-now-ignored paths: the status
/// scan skips them on disk, so no amount of rewriting files changes the
/// report. Names the two real exits — drop the ignore rule, or commit the
/// removal — instead of claiming the path is "already at HEAD state" while
/// status disagrees (fb-25).
pub(crate) fn explain_now_ignored_unclearable(paths: &[String], command: &str) {
    if paths.is_empty() {
        return;
    }
    let (subject, pronoun) = if paths.len() == 1 {
        (format!("'{}' is tracked but", paths[0]), "it")
    } else {
        (format!("{} tracked paths are", paths.len()), "them")
    };
    let mut msg = format!(
        "{subject} now matched by ignore rules, so `oak status` reports {pronoun} as pending \
         deletion(s). `oak {command}` cannot clear this: remove the matching pattern from \
         .oakignore/.gitignore to keep the file(s) tracked, or run `oak commit` to remove \
         {pronoun} from the branch."
    );
    if paths.len() > 1 {
        for p in paths.iter().take(NOW_IGNORED_EXPLAIN_LIMIT) {
            msg.push_str(&format!("\n  {p}"));
        }
        if paths.len() > NOW_IGNORED_EXPLAIN_LIMIT {
            msg.push_str(&format!(
                "\n  ... and {} more",
                paths.len() - NOW_IGNORED_EXPLAIN_LIMIT
            ));
        }
    }
    output::warning(&msg);
}

/// How many top-level groups the now-ignored warning lists before eliding.
const NOW_IGNORED_GROUP_LIMIT: usize = 5;

/// Warn (stderr) when `changes` would drop tracked-but-now-ignored files, with
/// a per-top-level-directory breakdown so a mass drop is legible at a glance.
/// `fate` finishes the sentence — "will be removed from the branch by this
/// commit" (commit) vs "… by the next commit" (status/diff). Best-effort: an
/// unreadable ignore file just suppresses the warning, never fails the command.
/// `(on-disk path, tracked path)` for each change pair in `changes` that is
/// only the filesystem's spelling of a tracked file, not a rename anyone
/// made: shown as `renamed`, or as `added` + `deleted` once the kept file is
/// edited. An update recorded leaving it (`.oak/KEPT_SPELLINGS`), and the
/// tracked path still resolves, by lstat, to the very entry the scan listed
/// under the on-disk name (see [`crate::materialize::is_kept_spelling`]). The
/// record matters: on a folding volume a user's own case-only rename looks
/// the same on disk. An update leaves these where a
/// volume folds two spellings into one name but will not respell in place
/// (case-sensitive APFS for NFC/NFD); committing one records the old
/// spelling back.
pub(crate) fn kept_spellings(
    work_tree: &Path,
    oak_dir: &Path,
    changes: &[FileChange],
) -> Vec<(String, String)> {
    // The on-disk spelling shows up as the new side of a change (`renamed`
    // to it, or `added` once the kept file is edited) and the tracked one as
    // the old side (`renamed` from it, or `deleted`).
    let mut appeared = HashSet::new();
    let mut vanished = HashSet::new();
    for change in changes {
        match change.change_type {
            ChangeType::Added => {
                appeared.insert(change.path.as_str());
            }
            ChangeType::Deleted => {
                vanished.insert(change.path.as_str());
            }
            ChangeType::Renamed => {
                appeared.insert(change.path.as_str());
                if let Some(old) = change.old_path.as_deref() {
                    vanished.insert(old);
                }
            }
            _ => {}
        }
    }
    if appeared.is_empty() || vanished.is_empty() {
        return Vec::new();
    }
    let mut kept: Vec<(String, String)> = crate::materialize::recorded_kept_spellings(oak_dir)
        .into_iter()
        .filter(|(on_disk, tracked)| {
            appeared.contains(on_disk.as_str())
                && vanished.contains(tracked.as_str())
                && crate::materialize::is_kept_spelling(work_tree, on_disk, tracked)
        })
        .collect();
    kept.sort();
    kept
}

/// The `folded` pairs (see [`folded_twins`]) that committing `changes` would
/// record: a change to the missing path, or to what stands in its place under
/// another spelling, whose bytes may be either file's.
fn folded_in(
    work_tree: &Path,
    folded: Vec<(String, String)>,
    changes: &[FileChange],
) -> Vec<(String, String)> {
    if folded.is_empty() {
        return folded;
    }
    let touched: Vec<&str> = changes
        .iter()
        .flat_map(|change| [Some(change.path.as_str()), change.old_path.as_deref()])
        .flatten()
        .collect();
    folded
        .into_iter()
        .filter(|(missing, _)| {
            touched.iter().any(|path| {
                **path == *missing
                    || ((!path.is_ascii()
                        || !missing.is_ascii()
                        || path.eq_ignore_ascii_case(missing))
                        && crate::entry_identity::same_entry(
                            &work_tree.join(path),
                            &work_tree.join(missing),
                        ))
            })
        })
        .collect()
}

/// Tracked paths `changes` takes for gone though something is there on disk:
/// another tracked file or folder whose name this filesystem folds with
/// theirs (`README` and `readme`, on macOS and Windows). Each comes with that
/// other name. A rename the user made isn't one: its new name isn't tracked.
fn folded_twins(
    work_tree: &Path,
    tracked: &Manifest,
    changes: &[FileChange],
) -> Vec<(String, String)> {
    let vanished: Vec<&str> = changes
        .iter()
        .filter_map(|change| match change.change_type {
            ChangeType::Deleted => Some(change.path.as_str()),
            ChangeType::Renamed => change.old_path.as_deref(),
            _ => None,
        })
        .filter(|path| fs::symlink_metadata(work_tree.join(path)).is_ok())
        .collect();
    if vanished.is_empty() {
        return Vec::new();
    }
    let split = |path: &'_ str| path.rfind('/').map_or(0, |slash| slash + 1);
    // The names in each tracked folder.
    let mut folders: HashMap<&str, HashSet<&str>> = HashMap::new();
    for entry in &tracked.entries {
        let mut path = entry.path.as_str();
        loop {
            let (folder, name) = path.split_at(split(path));
            if !folders.entry(folder).or_default().insert(name) || folder.is_empty() {
                break;
            }
            path = folder.trim_end_matches('/');
        }
    }
    let twin_of = |path: &str| -> Option<String> {
        let (folder, name) = path.split_at(split(path));
        let mut twins: Vec<String> = folders
            .get(folder)?
            .iter()
            .filter(|other| {
                **other != name
                    && (!other.is_ascii() || !name.is_ascii() || other.eq_ignore_ascii_case(name))
            })
            .map(|other| format!("{folder}{other}"))
            .filter(|other| {
                crate::entry_identity::same_entry(&work_tree.join(path), &work_tree.join(other))
            })
            .collect();
        twins.sort();
        twins.into_iter().next()
    };
    let mut known: HashMap<&str, Option<String>> = HashMap::new();
    let mut found = Vec::new();
    for path in vanished {
        let ends = path.match_indices('/').map(|(at, _)| at);
        let twin = ends.chain([path.len()]).find_map(|end| {
            known
                .entry(&path[..end])
                .or_insert_with_key(|prefix| twin_of(prefix))
                .clone()
        });
        if let Some(twin) = twin {
            found.push((path.to_string(), twin));
        }
    }
    found.sort();
    found
}

/// The shortest prefixes of `on_disk` and `tracked` that differ: the
/// component a kept spelling is respelled at.
pub(crate) fn respelled_prefix<'a>(on_disk: &'a str, tracked: &'a str) -> (&'a str, &'a str) {
    let (mut a, mut b) = (0, 0);
    let mut on_disk_parts = on_disk.split('/');
    let mut tracked_parts = tracked.split('/');
    loop {
        match (on_disk_parts.next(), tracked_parts.next()) {
            (Some(x), Some(y)) => {
                a += x.len();
                b += y.len();
                if x != y {
                    return (&on_disk[..a], &tracked[..b]);
                }
                a += 1;
                b += 1;
            }
            _ => return (on_disk, tracked),
        }
    }
}

/// The one-line way out for a kept spelling, shown by `oak status` and in
/// the `oak commit` refusal.
pub(crate) fn kept_spelling_hint(kept: &[(String, String)]) -> Option<String> {
    // Respell the first component that differs: a kept directory spelling
    // is renamed once, as a directory, not file by file.
    let mut steps: Vec<(&str, &str)> = kept
        .iter()
        .map(|(on_disk, tracked)| respelled_prefix(on_disk, tracked))
        .collect();
    steps.sort_unstable();
    steps.dedup();
    let first = *steps.first()?;
    let mut out = if steps.len() == 1 {
        format!(
            "'{}' is this filesystem's spelling of the tracked '{}', kept by an update, \
             not a rename you made; to take the tracked spelling run:",
            first.0, first.1
        )
    } else {
        format!(
            "{} entries are this filesystem's spelling of the tracked names, kept by an \
             update, not renames you made; to take the tracked spellings run:",
            steps.len()
        )
    };
    for (on_disk, tracked) in steps.iter().take(KEPT_SPELLING_HINT_LIMIT) {
        let tmp = format!("{on_disk}.respell");
        out.push_str(&format!(
            "\n  mv -- {} {} && mv -- {} {}",
            sh_quote(on_disk),
            sh_quote(&tmp),
            sh_quote(&tmp),
            sh_quote(tracked)
        ));
    }
    if steps.len() > KEPT_SPELLING_HINT_LIMIT {
        out.push_str(&format!(
            "\n  ...and {} more; run `oak status` for the full list",
            steps.len() - KEPT_SPELLING_HINT_LIMIT
        ));
    }
    Some(out)
}

/// Most `mv` lines the kept-spelling hint prints; `oak status --json` lists
/// every pair.
const KEPT_SPELLING_HINT_LIMIT: usize = 20;

/// POSIX single-quote a word: `'` becomes `'\''`.
fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

pub fn warn_tracked_now_ignored(changes: &[FileChange], work_tree: &Path, fate: &str) {
    if !changes
        .iter()
        .any(|change| change.change_type == ChangeType::Deleted)
    {
        return;
    }
    let Ok(ignore) = IgnorePatterns::new(work_tree) else {
        return;
    };
    let dropped = tracked_now_ignored(changes, work_tree, &ignore);
    if dropped.is_empty() {
        return;
    }

    // Group by top-level path component; files at the repo root group as
    // themselves.
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for path in &dropped {
        let key = match path.split_once('/') {
            Some((top, _)) => format!("{top}/"),
            None => (*path).to_string(),
        };
        *counts.entry(key).or_default() += 1;
    }
    let mut groups: Vec<(String, usize)> = counts.into_iter().collect();
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let total = dropped.len();
    let (count, verb) = if total == 1 {
        ("1 tracked file".to_string(), "is")
    } else {
        (format!("{} tracked files", with_thousands(total)), "are")
    };

    // Everything under a single top-level directory: one self-contained line
    // ("1,234 tracked files under target/ are …"). Otherwise a summary line
    // plus a per-directory breakdown.
    let msg = if groups.len() == 1 {
        let (name, _) = &groups[0];
        if name.ends_with('/') {
            format!("{count} under {name} {verb} now ignored and {fate}")
        } else {
            format!("{count} ({name}) {verb} now ignored and {fate}")
        }
    } else {
        let mut msg = format!("{count} {verb} now ignored and {fate}:");
        for (name, n) in groups.iter().take(NOW_IGNORED_GROUP_LIMIT) {
            if name.ends_with('/') {
                msg.push_str(&format!(
                    "\n  {name} ({} file{})",
                    with_thousands(*n),
                    if *n == 1 { "" } else { "s" }
                ));
            } else {
                msg.push_str(&format!("\n  {name}"));
            }
        }
        if groups.len() > NOW_IGNORED_GROUP_LIMIT {
            msg.push_str(&format!(
                "\n  ... and {} more",
                groups.len() - NOW_IGNORED_GROUP_LIMIT
            ));
        }
        msg
    };
    output::warning(&msg);
}

/// Format a count with thousands separators ("1234567" → "1,234,567") so a
/// mass drop reads at a glance.
fn with_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn get_status(path: &Path) -> Result<(Vec<FileChange>, Option<Hash>, Option<String>)> {
    let ctx = crate::resolve::resolve(path)?;
    let work_tree = ctx.work_tree.clone();
    let repo = ctx.open()?;
    compute_changes_for_status(repo.as_ref(), &work_tree)
}

/// Compute the working-tree change set against the effective head, honoring the
/// active sparse cone.
///
/// This shares the same scan + manifest-diff + rename-detection pipeline that
/// `oak status` uses, but persists dirty cache misses for callers that need
/// those blobs available locally. It mirrors what [`run_with_options`] performs
/// before committing, so status, diff, and commit agree by construction (the
/// regression test in `tests/` pins this down).
/// Returns `(changes, effective_head, current_branch_name)`.
pub fn compute_changes(
    repo: &dyn Repository,
    work_tree: &Path,
) -> Result<(Vec<FileChange>, Option<Hash>, Option<String>)> {
    let scan = compute_changes_inner(repo, work_tree, ScanPolicy::commit())?;
    Ok((scan.changes, scan.head, scan.branch_name))
}

/// Compute the same working-tree change set without persisting dirty blobs.
/// Used by read-only paths such as `oak status` and regular `oak diff`, whose
/// output can be computed from committed pre-image blobs plus current worktree
/// bytes and must not mutate the object store.
pub(crate) fn compute_changes_for_status(
    repo: &dyn Repository,
    work_tree: &Path,
) -> Result<(Vec<FileChange>, Option<Hash>, Option<String>)> {
    let scan = scan_status(repo, work_tree)?;
    Ok((scan.changes, scan.head, scan.branch_name))
}

/// Check cleanliness using the read-only status scan. This is for callers that
/// only need a boolean guard before moving refs or resetting the worktree; it
/// must not populate the blob store with dirty worktree content.
///
/// A clean tree is proved by tree hash ([`scan_matches_head_by_tree`]): the
/// scanned files are hashed into trees in memory and compared with HEAD's,
/// which never flattens HEAD or reads its blobs. Anything that proof can't
/// settle runs the full status comparison over the same scan, so a dirty
/// answer, and every error, is `oak status`'s.
///
/// The proof deliberately skips one status check: that every in-cone blob
/// of HEAD is stored locally. A tree whose files hash to HEAD's holds no
/// uncommitted work whether or not the store has those bytes, and the
/// callers read the blobs they need (merge, working-tree update) where they
/// need them. `oak status` and `oak commit` keep the full check.
pub fn worktree_is_clean_without_storing_blobs(
    repo: &dyn Repository,
    work_tree: &Path,
) -> Result<bool> {
    let branch_name = repo.get_current_branch_name().ok().flatten();
    let head = clean_check_head(repo, branch_name.as_deref())?;
    let (head_entries, scan) = load_and_scan(
        || stored_head_entries(repo, head.as_ref()),
        repo,
        work_tree,
        ScanPolicy::status(),
    );
    let scan = scan?;
    if let Ok(Some(head)) = head_entries {
        let (old, new) = differing_entries(&head, &index_manifest(&head), &scan.entries);
        if old.entries.is_empty() && new.is_empty() {
            return Ok(true);
        }
    }
    if scan_matches_head_by_tree(repo, head.as_ref(), &scan.entries)? {
        return Ok(true);
    }
    let old_manifest = manifest_for_head_or_empty(
        repo,
        head.as_ref(),
        branch_name.as_deref().unwrap_or("HEAD"),
    )?;
    let index = index_manifest(&old_manifest);
    Ok(
        changes_vs_manifest(repo, work_tree, scan, &old_manifest, &index)?
            .0
            .is_empty(),
    )
}

/// Working-tree paths that differ from HEAD anywhere `in_scope` covers,
/// *regardless of the active sparse cone* — the guard for changing the cone,
/// which rewrites paths on both sides of it. Reports modified tracked files,
/// untracked (unignored) files, and tracked files missing from disk that
/// `expected_on_disk` says should be there (a path the old cone never wrote,
/// or whose content was withheld, is absent by design). Nothing is stored.
/// Sorted.
pub(crate) fn dirty_paths_in_scope(
    repo: &dyn Repository,
    work_tree: &Path,
    head_manifest: &Manifest,
    in_scope: &dyn Fn(&str) -> bool,
    expected_on_disk: &dyn Fn(&ManifestEntry) -> bool,
) -> Result<Vec<String>> {
    let ignore = IgnorePatterns::new(work_tree)?;
    let scan = scan_working_dir_inner(work_tree, repo, &ignore, ScanPolicy::status(), None, None)?;
    let (mut old, mut new) =
        differing_entries(head_manifest, &index_manifest(head_manifest), &scan.entries);
    old.entries.retain(|entry| in_scope(&entry.path));
    settle_twins(repo, work_tree, head_manifest, &mut old.entries, &mut new)?;
    let mut dirty = Vec::new();
    let on_disk: HashSet<&str> = new.iter().map(|entry| entry.path.as_str()).collect();
    for entry in &old.entries {
        if on_disk.contains(entry.path.as_str()) || expected_on_disk(entry) {
            dirty.push(entry.path.clone());
        }
    }
    dirty.extend(
        new.iter()
            .filter(|entry| in_scope(&entry.path))
            .map(|entry| entry.path.clone()),
    );
    dirty.sort();
    dirty.dedup();
    Ok(dirty)
}

/// The commit [`worktree_is_clean_without_storing_blobs`] compares the
/// working tree against: the current branch's effective head, or HEAD when
/// detached.
fn clean_check_head(repo: &dyn Repository, branch_name: Option<&str>) -> Result<Option<Hash>> {
    match branch_name {
        Some(name) => resolve_effective_head(repo, name),
        None => repo.get_head(),
    }
}

/// The root tree of the snapshot a working tree that passed
/// [`worktree_is_clean_without_storing_blobs`] holds (the empty tree when
/// there's no head yet), so a caller can move the tree by diff from it.
/// `None` when that commit or its root tree isn't stored locally.
pub(crate) fn clean_worktree_root(repo: &dyn Repository) -> Result<Option<Hash>> {
    let branch_name = repo.get_current_branch_name().ok().flatten();
    let Some(head) = clean_check_head(repo, branch_name.as_deref())? else {
        return Ok(Some(oak_core::Tree::empty_hash()));
    };
    let Some(commit) = repo.get_commit_links(&head)? else {
        return Ok(None);
    };
    Ok(repo
        .has_tree(&commit.manifest_hash)?
        .then_some(commit.manifest_hash))
}

/// HEAD's files for the clean check, read while the tree is
/// scanned. `None` with a sparse cone, which [`scan_matches_head_by_tree`]
/// answers without reading most of HEAD, and for a HEAD that isn't stored.
fn stored_head_entries(repo: &dyn Repository, head: Option<&Hash>) -> Result<Option<Manifest>> {
    // Both sides have to name content the same way.
    if repo.hash_blob_content(&[]) != oak_core::hash_bytes(&[])
        || oak_core::SparseCone::from_metadata(
            repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
        )
        .is_some()
    {
        return Ok(None);
    }
    let Some(head) = head else { return Ok(None) };
    let Some(commit) = repo.get_commit_links(head)? else {
        return Ok(None);
    };
    repo.get_manifest(&commit.manifest_hash)
}

/// Whether the scanned working tree holds exactly HEAD's snapshot within the
/// sparse cone, decided by tree hashes. The scan's in-cone files are built
/// into trees in memory; without a cone the roots are compared, and with one
/// the comparison reads only HEAD's directories on the way to the cone's
/// prefixes. `false` means "not proved" — a difference, or a HEAD commit or
/// root tree that isn't stored — never an error, so the caller's full
/// comparison can report it.
fn scan_matches_head_by_tree(
    repo: &dyn Repository,
    head: Option<&Hash>,
    scan: &[ManifestEntry],
) -> Result<bool> {
    // Trees are compared by Oak's canonical hashes, so the scan must hash
    // blobs the way those trees do.
    if repo.hash_blob_content(&[]) != oak_core::hash_bytes(&[]) {
        return Ok(false);
    }
    let head_root = match head {
        Some(head) => match repo.get_commit_links(head)? {
            Some(commit) => commit.manifest_hash,
            None => return Ok(false),
        },
        None => oak_core::Tree::empty_hash(),
    };
    if !repo.has_tree(&head_root)? {
        return Ok(false);
    }
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    );
    let Some(cone) = cone else {
        return Ok(repo.manifest_of(scan.to_vec())?.hash == head_root);
    };
    let in_cone: Vec<ManifestEntry> = scan
        .iter()
        .filter(|entry| cone.covers(&entry.path))
        .cloned()
        .collect();
    let Ok(built) = oak_core::build_tree(&repo.encode_entries(in_cone)?) else {
        return Ok(false);
    };
    let scanned: HashMap<&Hash, &oak_core::Tree> =
        built.trees.iter().map(|tree| (&tree.hash, tree)).collect();
    same_in_cone(
        repo,
        &scanned,
        &cone,
        tree_dir(&head_root),
        tree_dir(&built.root_hash),
        "",
    )
}

/// A directory's tree hash, with the empty tree as "no directory".
fn tree_dir(hash: &Hash) -> Option<&Hash> {
    (hash != &oak_core::Tree::empty_hash()).then_some(hash)
}

/// Do HEAD's directory `head` and the scanned directory `scan` at `prefix`
/// hold the same files inside `cone`? Equal hashes settle it, as does a
/// directory wholly inside the cone (unequal) or wholly outside it (out of
/// scope). Only a directory on the way to a cone prefix is read, and its
/// children compared one by one.
fn same_in_cone(
    repo: &dyn Repository,
    scanned: &HashMap<&Hash, &oak_core::Tree>,
    cone: &oak_core::SparseCone,
    head: Option<&Hash>,
    scan: Option<&Hash>,
    prefix: &str,
) -> Result<bool> {
    if head == scan {
        return Ok(true);
    }
    if !prefix.is_empty() && cone.covers(prefix) {
        return Ok(false);
    }
    let leads_into_cone = |dir: &str| {
        dir.is_empty()
            || cone.prefixes().iter().any(|p| {
                p.len() > dir.len() && p.starts_with(dir) && p.as_bytes()[dir.len()] == b'/'
            })
    };
    if !leads_into_cone(prefix) {
        return Ok(true);
    }
    let head_tree = match head {
        Some(hash) => match repo.get_tree(hash)? {
            Some(tree) => tree,
            None => return Ok(false),
        },
        None => oak_core::Tree::empty(),
    };
    let empty = oak_core::Tree::empty();
    let scan_tree: &oak_core::Tree = match scan {
        Some(hash) => match scanned.get(hash) {
            Some(tree) => tree,
            None => return Ok(false),
        },
        None => &empty,
    };
    let mut names: Vec<&str> = head_tree
        .entries
        .iter()
        .chain(scan_tree.entries.iter())
        .map(|entry| entry.name.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    let file = |entry: Option<&oak_core::TreeEntry>| {
        entry
            .filter(|e| e.kind == oak_core::TreeEntryKind::Blob)
            .map(|e| (e.hash.clone(), e.mode))
    };
    let dir = |entry: Option<&oak_core::TreeEntry>| {
        entry
            .filter(|e| e.kind == oak_core::TreeEntryKind::Tree)
            .and_then(|e| tree_dir(&e.hash))
            .cloned()
    };
    for name in names {
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let (h, s) = (head_tree.get(name), scan_tree.get(name));
        if file(h) != file(s) && cone.covers(&path) {
            return Ok(false);
        }
        if !same_in_cone(repo, scanned, cone, dir(h).as_ref(), dir(s).as_ref(), &path)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn worktree_has_no_unignored_files_without_storing_blobs(
    repo: &dyn Repository,
    work_tree: &Path,
) -> Result<bool> {
    let ignore = IgnorePatterns::new(work_tree)?;
    Ok(scan_working_dir_for_changes(work_tree, repo, &ignore)?
        .entries
        .is_empty())
}

/// Everything one status pass reads: the working-tree change set plus the
/// HEAD manifest it was diffed against. Status-shaped commands that need
/// anything else from HEAD's tree (restricted paths, say) take it from
/// `head_manifest` instead of loading the manifest again — on a large repo
/// each load is a full tree walk.
pub(crate) struct StatusScan {
    pub changes: Vec<FileChange>,
    pub head: Option<Hash>,
    pub branch_name: Option<String>,
    /// Bytes of dirty files the scan hashed in memory but did not persist,
    /// keyed by blob hash.
    pub ephemeral_blobs: HashMap<Hash, Vec<u8>>,
    pub head_manifest: Manifest,
    /// What the scan couldn't read, for a caller that asked with
    /// [`scan_status_noting_unreadable`]. Nothing at or under these paths is
    /// in `changes`.
    pub unreadable: Vec<output::UnreadablePathJson>,
}

/// Run `load` (which reads the store) while the working tree is scanned. On a
/// thread of its own: the scan keeps every rayon thread busy.
fn load_and_scan<T: Send>(
    load: impl FnOnce() -> Result<T> + Send,
    repo: &dyn Repository,
    work_tree: &Path,
    policy: ScanPolicy,
) -> (Result<T>, Result<WorkingDirScan>) {
    std::thread::scope(|scope| {
        let loaded = scope.spawn(load);
        let scan = IgnorePatterns::new(work_tree).and_then(|ignore| {
            scan_working_dir_inner(work_tree, repo, &ignore, policy, None, None)
        });
        let loaded = loaded
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (loaded, scan)
    })
}

/// The read-only status pass (dirty blobs are hashed, never persisted): one
/// working-tree scan and one HEAD-manifest load.
pub(crate) fn scan_status(repo: &dyn Repository, work_tree: &Path) -> Result<StatusScan> {
    compute_changes_inner(repo, work_tree, ScanPolicy::status())
}

/// [`scan_status`] for showing the state of the working tree: files that can't
/// be read are listed beside the changes instead of failing it.
pub(crate) fn scan_status_noting_unreadable(
    repo: &dyn Repository,
    work_tree: &Path,
) -> Result<StatusScan> {
    compute_changes_inner(repo, work_tree, ScanPolicy::status().noting_unreadable())
}

/// Prefix of the detached-HEAD commit refusal; the JSON error envelope keys
/// its `recommended_next_commands` on it.
pub(crate) const DETACHED_HEAD_COMMIT_REFUSAL: &str =
    "HEAD is detached (no current branch), so there is nothing to commit onto.";

fn compute_changes_inner(
    repo: &dyn Repository,
    work_tree: &Path,
    policy: ScanPolicy,
) -> Result<StatusScan> {
    // Determine the current head: prefer DB branch, fall back to legacy head.
    // For a branch with no commits of its own, walk parent_branch so status
    // diffs against the parent's manifest rather than an empty one.
    let branch_name = repo.get_current_branch_name().ok().flatten();
    let head = match &branch_name {
        Some(name) => resolve_effective_head(repo, name)?,
        None => repo.get_head()?,
    };

    // Loading HEAD's manifest (tree reads from the store) and walking the
    // working tree (filesystem stats) don't depend on each other, so overlap
    // them. A manifest error still wins over a scan error, as when the two ran
    // in sequence.
    let (head_manifest, (changes, ephemeral_blobs), mut unreadable) = scan_changes_vs_base(
        repo,
        work_tree,
        || {
            manifest_for_head_or_empty(
                repo,
                head.as_ref(),
                branch_name.as_deref().unwrap_or("HEAD"),
            )
        },
        policy,
    )?;
    if !unreadable.is_empty() {
        if let Some(cone) = oak_core::SparseCone::from_metadata(
            repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
        ) {
            unreadable.retain(|u| cone.intersects(&u.path));
        }
    }
    Ok(StatusScan {
        unreadable,
        changes,
        head,
        branch_name,
        ephemeral_blobs,
        head_manifest,
    })
}

/// Change set plus the ephemeral blob cache built while scanning the working
/// tree: `(changes, hash→bytes for blobs hashed in-memory but not persisted)`.
type ChangesWithEphemeralBlobs = (Vec<FileChange>, HashMap<Hash, Vec<u8>>);

/// Working-tree change set against an arbitrary base manifest, without
/// persisting dirty blobs. Same scan/rename/sparse rules as the status change
/// set — only the pre-image differs. This is what `oak diff --branch` uses to
/// diff the branch's whole contribution (commits plus dirty files) against its
/// fork point.
pub(crate) fn compute_worktree_changes_vs_manifest(
    repo: &dyn Repository,
    work_tree: &Path,
    base_manifest: &Manifest,
) -> Result<ChangesWithEphemeralBlobs> {
    // Hashes dirty cache misses without writing their blobs; the bytes come
    // back in the ephemeral map.
    let ignore = IgnorePatterns::new(work_tree)?;
    let scan = scan_working_dir_for_changes(work_tree, repo, &ignore)?;
    changes_vs_manifest(
        repo,
        work_tree,
        scan,
        base_manifest,
        &index_manifest(base_manifest),
    )
}

/// [`compute_worktree_changes_vs_manifest`] with a base that still has to be
/// read: it is read while the working tree is scanned.
pub(crate) fn compute_worktree_changes_vs_base(
    repo: &dyn Repository,
    work_tree: &Path,
    load_base: impl FnOnce() -> Result<Manifest> + Send,
) -> Result<(Manifest, ChangesWithEphemeralBlobs)> {
    let (base, changes, _) =
        scan_changes_vs_base(repo, work_tree, load_base, ScanPolicy::status())?;
    Ok((base, changes))
}

/// Scan the working tree while `load_base` reads what to compare it with and
/// its paths are indexed, then compare the two. Also gives what the scan
/// couldn't read (see [`WorkingDirScan::unreadable`]).
fn scan_changes_vs_base(
    repo: &dyn Repository,
    work_tree: &Path,
    load_base: impl FnOnce() -> Result<Manifest> + Send,
    policy: ScanPolicy,
) -> Result<(
    Manifest,
    ChangesWithEphemeralBlobs,
    Vec<output::UnreadablePathJson>,
)> {
    let base = OnceLock::new();
    let (index, scan) = load_and_scan(
        || {
            let manifest = load_base()?;
            Ok(index_manifest(base.get_or_init(|| manifest)))
        },
        repo,
        work_tree,
        policy,
    );
    let index = index?;
    let scan = scan?;
    let unreadable = scan.unreadable.clone();
    let manifest = base.get().expect("the index is of this manifest");
    let changes = changes_vs_manifest(repo, work_tree, scan, manifest, &index)?;
    drop(index);
    let base = base.into_inner().expect("the base was loaded");
    Ok((base, changes, unreadable))
}

/// Only the entries two large trees disagree on: what a diff of the whole
/// trees lists, and all its rename detection looks at. Found in parallel,
/// which the diff itself isn't. `old_index` is [`index_manifest`] of `old`.
fn differing_entries(
    old: &Manifest,
    old_index: &PathIndex<'_>,
    new: &[ManifestEntry],
) -> (Manifest, Vec<ManifestEntry>) {
    let same: Vec<std::sync::atomic::AtomicBool> =
        old.entries.iter().map(|_| false.into()).collect();
    let new: Vec<ManifestEntry> = new
        .par_iter()
        .with_min_len(1024)
        .filter(|entry| {
            let Some(&index) = old_index.get(entry.path.as_str()) else {
                return true;
            };
            let old = &old.entries[index];
            if old.blob_hash != entry.blob_hash || old.mode != entry.mode {
                return true;
            }
            same[index].store(true, std::sync::atomic::Ordering::Relaxed);
            false
        })
        .cloned()
        .collect();
    let entries = old
        .entries
        .iter()
        .zip(same)
        .filter(|(_, same)| !same.load(std::sync::atomic::Ordering::Relaxed))
        .map(|(entry, _)| entry.clone())
        .collect();
    let old = Manifest {
        hash: old.hash.clone(),
        entries,
    };
    (old, new)
}

/// Leave out of `old` and `new`, what a scan and `tracked` disagree on, the
/// files that only look changed because this filesystem folds their names
/// (see [`crate::folded`]). Returns the tracked ones left out.
fn settle_twins(
    repo: &dyn Repository,
    work_tree: &Path,
    tracked: &Manifest,
    old: &mut Vec<ManifestEntry>,
    new: &mut Vec<ManifestEntry>,
) -> Result<HashSet<String>> {
    // Of files sharing a name all but one are missing from the scan, yet
    // there when asked for.
    let scanned: HashSet<&str> = new.iter().map(|entry| entry.path.as_str()).collect();
    if !old.iter().any(|entry| {
        !scanned.contains(entry.path.as_str())
            && fs::symlink_metadata(work_tree.join(&entry.path)).is_ok()
    }) {
        return Ok(HashSet::new());
    }
    let suspects: Vec<&str> = old.iter().map(|entry| entry.path.as_str()).collect();
    let settled = crate::folded::as_committed(work_tree, repo, tracked, &suspects)?;
    if settled.is_empty() {
        return Ok(settled);
    }
    let mut by_name: HashMap<String, Vec<&str>> = HashMap::new();
    for path in &settled {
        by_name.entry(path.to_lowercase()).or_default().push(path);
    }
    new.retain(|entry| {
        !by_name
            .get(&entry.path.to_lowercase())
            .is_some_and(|sharing| {
                sharing.iter().any(|path| {
                    entry.path == **path
                        || crate::entry_identity::same_entry(
                            &work_tree.join(&entry.path),
                            &work_tree.join(path),
                        )
                })
            })
    });
    old.retain(|entry| !settled.contains(&entry.path));
    Ok(settled)
}

/// The status change set of a finished working-tree scan against
/// `old_manifest`, whose [`index_manifest`] is `old_index`.
fn changes_vs_manifest(
    repo: &dyn Repository,
    work_tree: &Path,
    mut scan: WorkingDirScan,
    old_manifest: &Manifest,
    old_index: &PathIndex<'_>,
) -> Result<ChangesWithEphemeralBlobs> {
    carry_unreadable(&mut scan.entries, &scan.unreadable, old_manifest);
    // Compute file changes. Same two-pass logic as commit: exact-hash
    // renames, then content-similarity to catch rename-with-edit.
    let activity = output::activity("Comparing snapshots...");
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    );
    // Without a sparse cone both sides are compared whole. The diff only
    // reads entries (any order), so don't copy, sort and re-hash either tree
    // into a fresh `Manifest` just to compare it.
    let comparison_old;
    let comparison_index;
    let comparison_scan: Vec<ManifestEntry>;
    let (old_side, old_index, new_side) = match cone.as_ref() {
        None => (old_manifest, old_index, &scan.entries),
        Some(cone) => {
            comparison_old = manifest_in_cone(old_manifest, Some(cone));
            comparison_scan = scan
                .entries
                .iter()
                .filter(|entry| cone.covers(&entry.path))
                .cloned()
                .collect();
            comparison_index = index_manifest(&comparison_old);
            (&comparison_old, &comparison_index, &comparison_scan)
        }
    };
    let (mut old_side, mut new_side) = differing_entries(old_side, old_index, new_side);
    settle_twins(
        repo,
        work_tree,
        old_manifest,
        &mut old_side.entries,
        &mut new_side,
    )?;
    free_entries(std::mem::take(&mut scan.entries));
    let renames = RenameConfig::default();
    let mut changes = old_side.diff_entries_with_content_renames(
        &new_side,
        |h| {
            // The loader only runs during the content-similarity pass, so this
            // flips the spinner message exactly when rename scanning starts.
            activity.set_message("Checking rename candidates...");
            if let Some(content) = scan.ephemeral_blobs.get(h) {
                Ok(Some(content.clone()))
            } else {
                repo.readable_start(h, renames.max_file_bytes)
            }
        },
        &renames,
    )?;

    // Sparse checkout: out-of-cone files aren't on disk, so the scan reports
    // each as a deletion. Hide those phantom changes so `oak status`/`oak diff`
    // reflect only the checked-out cone (commit carries the rest forward).
    if let Some(cone) = cone {
        changes.retain(|ch| cone.covers(&ch.path));
    }

    // Path permissions: files the server withheld as restricted were never
    // materialized, so the scan reports each as a deletion too. Hide those
    // phantom deletions the same way (commit carries the entries forward);
    // `oak status` lists the paths in its own restricted section instead. A
    // file the user *created* at a restricted path still shows up normally.
    let restricted = super::restricted::restricted_paths_in_manifest(repo, old_manifest);
    if !restricted.is_empty() {
        let restricted: std::collections::HashSet<&str> =
            restricted.iter().map(String::as_str).collect();
        changes.retain(|ch| {
            ch.change_type != ChangeType::Deleted || !restricted.contains(ch.path.as_str())
        });
    }
    let known_lost = super::known_loss::known_lost_paths_in_manifest(repo, old_manifest);
    if !known_lost.is_empty() {
        let known_lost: std::collections::HashSet<&str> =
            known_lost.iter().map(String::as_str).collect();
        changes.retain(|change| {
            change.change_type != ChangeType::Deleted || !known_lost.contains(change.path.as_str())
        });
    }

    Ok((changes, scan.ephemeral_blobs))
}

fn reject_mismatched_known_loss_replacements(
    repo: &dyn Repository,
    old_manifest: &Manifest,
    changes: &[FileChange],
) -> Result<()> {
    let declared = super::known_loss::load_known_lost_blobs(repo);
    if declared.is_empty() {
        return Ok(());
    }
    for change in changes {
        if change.change_type == ChangeType::Deleted {
            continue;
        }
        let Some(entry) = old_manifest
            .entries
            .iter()
            .find(|entry| entry.path == change.path && declared.contains(entry.blob_hash.as_str()))
        else {
            continue;
        };
        if change.new_blob_hash.as_ref() == Some(&entry.blob_hash) {
            continue;
        }
        let actual = change
            .new_blob_hash
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "no content".to_string());
        return Err(OakError::InvalidArgument(format!(
            "known-loss recovery for '{}' produced {actual}, but this historical snapshot declares {}; recover the exact authoritative bytes, or switch to a healthy revision and commit an intentional replacement there",
            entry.path, entry.blob_hash
        )));
    }
    Ok(())
}

pub(crate) fn manifest_for_head_or_empty(
    repo: &dyn Repository,
    head: Option<&Hash>,
    branch_name: &str,
) -> Result<Manifest> {
    let Some(head_hash) = head else {
        return Ok(Manifest::empty());
    };
    let Some(head_commit) = repo.get_commit_links(head_hash)? else {
        return Err(OakError::IncompleteCommitData {
            context: format!("effective HEAD for branch '{branch_name}'"),
            missing: head_hash.short().to_string(),
        });
    };
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    );
    match cone {
        Some(cone) => scoped_head_manifest(repo, &head_commit.manifest_hash, branch_name, &cone),
        None => super::merge::manifest_for_root_or_unavailable(
            repo,
            &head_commit.manifest_hash,
            branch_name,
            "HEAD",
            None,
        ),
    }
}

/// HEAD for a sparse checkout: the commit's root hash with only the entries
/// inside `cone`, read from the trees on the way to the cone's prefixes and
/// the trees under them, never the rest. So status and commit cost what is
/// checked out, not the size of the repo. Every in-cone blob must be stored
/// (or withheld, or declared lost), as for a full checkout.
///
/// The entries are *not* the whole snapshot: nothing may rebuild a tree from
/// them. A sparse commit edits HEAD's tree instead ([`edit_tree`]), and the
/// out-of-cone checks resolve paths in it.
///
/// [`edit_tree`]: oak_core::edit_tree
fn scoped_head_manifest(
    repo: &dyn Repository,
    root: &Hash,
    branch_name: &str,
    cone: &oak_core::SparseCone,
) -> Result<Manifest> {
    let root = root.clone();
    if !repo.has_tree(&root)? {
        return Err(super::merge::incomplete_manifest_error(
            branch_name,
            "HEAD",
            std::slice::from_ref(&root),
        ));
    }
    let mut fetch = |hash: &Hash| -> Result<oak_core::Tree> {
        repo.get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };
    let mut entries = Vec::new();
    collect_in_cone(&root, "", cone, &mut fetch, &mut entries)?;
    let manifest = Manifest {
        hash: root,
        entries: repo.decode_entries(entries)?,
    };
    oak_core::ensure_empty_blobs_in_manifest(repo, &manifest)?;
    let restricted = super::restricted::load_restricted_blobs(repo);
    let known_lost = super::known_loss::load_known_lost_blobs(repo);
    let candidates: Vec<&Hash> = manifest
        .entries
        .iter()
        .map(|entry| &entry.blob_hash)
        .filter(|hash| !restricted.contains(hash.as_str()) && !known_lost.contains(hash.as_str()))
        .collect();
    let present = repo.has_blobs(&candidates)?;
    let missing: Vec<Hash> = candidates
        .into_iter()
        .zip(present)
        .filter(|(_, present)| !present)
        .map(|(hash, _)| hash.clone())
        .collect();
    if !missing.is_empty() {
        return Err(super::merge::incomplete_blob_error(
            &format!("snapshot for '{branch_name}' while merging with 'HEAD'"),
            &missing,
        ));
    }
    Ok(manifest)
}

/// Append the files under the directory `dir` (tree `hash`) that `cone`
/// covers, reading only directories that lead into the cone.
fn collect_in_cone(
    hash: &Hash,
    dir: &str,
    cone: &oak_core::SparseCone,
    fetch: &mut dyn FnMut(&Hash) -> Result<oak_core::Tree>,
    out: &mut Vec<ManifestEntry>,
) -> Result<()> {
    if hash == &oak_core::Tree::empty_hash() {
        return Ok(());
    }
    if !dir.is_empty() && cone.covers(dir) {
        let mut fetch = |h: &Hash| fetch(h);
        for mut entry in oak_core::flatten_tree(hash, &mut fetch)? {
            entry.path = format!("{dir}/{}", entry.path);
            out.push(entry);
        }
        return Ok(());
    }
    let tree = fetch(hash)?;
    for entry in &tree.entries {
        let path = if dir.is_empty() {
            entry.name.clone()
        } else {
            format!("{dir}/{}", entry.name)
        };
        match entry.kind {
            oak_core::TreeEntryKind::Tree => {
                if cone.intersects(&path) {
                    collect_in_cone(&entry.hash, &path, cone, fetch, out)?;
                }
            }
            oak_core::TreeEntryKind::Blob => {
                if cone.covers(&path) {
                    out.push(ManifestEntry {
                        path,
                        blob_hash: entry.hash.clone(),
                        mode: entry.mode,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Paths outside `cone` whose working-tree file differs from `old` (edited,
/// or created). Sparse commits carry the out-of-cone tree forward verbatim,
/// so these edits are never recorded. Sorted.
///
/// `old` may be a sparse HEAD (in-cone entries only), so each out-of-cone
/// file is looked up in `old`'s tree by path.
fn changes_outside_cone(
    repo: &dyn Repository,
    scanned: &Manifest,
    old: &Manifest,
    cone: &oak_core::SparseCone,
) -> Result<Vec<String>> {
    let mut fetch = |hash: &Hash| -> Result<oak_core::Tree> {
        repo.get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };
    let mut out = Vec::new();
    for e in scanned.entries.iter().filter(|e| !cone.covers(&e.path)) {
        let tracked = if old.hash == oak_core::Tree::empty_hash() || !repo.has_tree(&old.hash)? {
            None
        } else {
            oak_core::resolve_path(&old.hash, &repo.encode_path(&e.path)?, &mut fetch)?
        };
        let same = tracked.is_some_and(|t| {
            t.kind == oak_core::TreeEntryKind::Blob && t.hash == e.blob_hash && t.mode == e.mode
        });
        if !same {
            out.push(e.path.clone());
        }
    }
    out.sort();
    Ok(out)
}

/// Files on disk outside the active sparse cone. Status and commit scope
/// themselves to the cone, so anything here is invisible to them. Walks only
/// directories that lead out of the cone (never one wholly inside it), and
/// reads no file content. Sorted; empty for a full checkout.
pub(crate) fn files_outside_cone(repo: &dyn Repository, work_tree: &Path) -> Result<Vec<String>> {
    let Some(cone) = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    ) else {
        return Ok(Vec::new());
    };
    let ignore = IgnorePatterns::new(work_tree)?;
    let mut out = Vec::new();
    let mut stack = vec![(work_tree.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let is_dir = entry.file_type()?.is_dir();
            if ignore.is_ignored(Path::new(&child), is_dir) || cone.covers(&child) {
                continue;
            }
            if is_dir {
                stack.push((entry.path(), child));
            } else {
                out.push(child);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Warn that `paths` — outside the sparse cone — are ignored by status and
/// commit. No-op when empty.
pub(crate) fn warn_ignored_outside_cone(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    const SHOWN: usize = 5;
    let mut list = paths
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SHOWN {
        list.push_str(&format!(" (+{} more)", paths.len() - SHOWN));
    }
    output::warning(&format!(
        "{} file(s) outside the sparse cone are ignored by status and commit: {list}. Widen the cone with `oak sparse add <path>` to track them",
        paths.len()
    ));
}

/// Warn when a commit touches paths whose content the server withholds from
/// this user: path permissions usually deny writes there too, so the push is
/// likely to be refused. Heuristic: the path itself is restricted, or sits in
/// a directory holding a restricted file.
fn warn_changes_under_restricted_paths(changes: &[FileChange], restricted_paths: &[String]) {
    if restricted_paths.is_empty() || changes.is_empty() {
        return;
    }
    let restricted: HashSet<&str> = restricted_paths.iter().map(String::as_str).collect();
    let dirs: HashSet<&str> = restricted_paths
        .iter()
        .filter_map(|p| p.rsplit_once('/').map(|(dir, _)| dir))
        .collect();
    let touched: Vec<&str> = changes
        .iter()
        .map(|c| c.path.as_str())
        .filter(|p| {
            restricted.contains(p)
                || p.rsplit_once('/')
                    .is_some_and(|(dir, _)| dirs.contains(dir))
        })
        .collect();
    if touched.is_empty() {
        return;
    }
    const SHOWN: usize = 5;
    let mut list = touched
        .iter()
        .take(SHOWN)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if touched.len() > SHOWN {
        list.push_str(&format!(" (+{} more)", touched.len() - SHOWN));
    }
    output::warning(&format!(
        "{} change(s) are under restricted paths whose content the server withholds from you ({list}); the server will likely refuse to publish them unless you're granted access ({})",
        touched.len(),
        super::restricted::ACCESS_HINT
    ));
}

fn manifest_in_cone(manifest: &Manifest, cone: Option<&oak_core::SparseCone>) -> Manifest {
    Manifest::new(
        manifest
            .entries
            .iter()
            .filter(|entry| cone.is_none_or(|cone| cone.covers(&entry.path)))
            .cloned()
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit of a few changes rebuilds only the folders they are in, and
    /// comes to the very tree that building the whole snapshot would.
    #[test]
    fn a_small_commit_has_the_tree_of_its_whole_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::commands::init::run(root, false).unwrap();
        let write = |path: &str, content: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        for i in 0..300 {
            write(
                &format!("d{}/s{}/f{i}", i % 9, i % 4),
                &format!("file {i}\n"),
            );
        }
        let commit = || {
            run(root).unwrap();
            let repo = oak_core::SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
            let head = repo.get_head().unwrap().unwrap();
            let tree = repo.get_commit(&head).unwrap().unwrap().manifest_hash;
            let ignore = IgnorePatterns::new(root).unwrap();
            let files = scan_working_dir_no_cache(root, &repo, &ignore).unwrap();
            assert_eq!(tree, Manifest::new(files).hash);
            // Every directory of it is stored.
            assert!(repo.get_manifest(&tree).unwrap().is_some());
        };
        commit();
        write("d1/s1/f1", "edited\n");
        write("new/deep/er/file", "new\n");
        commit();
        // Moved, and edited while moved.
        fs::rename(root.join("d2/s2/f2"), root.join("moved")).unwrap();
        write("moved-edit", "file 38\nand more\n");
        fs::remove_file(root.join("d2/s2/f38")).unwrap();
        commit();
        // A file becomes a directory, a directory a file, and one empties.
        fs::remove_file(root.join("moved")).unwrap();
        write("moved/inside", "dir now\n");
        fs::remove_dir_all(root.join("new")).unwrap();
        write("new", "file now\n");
        fs::remove_dir_all(root.join("d8/s0")).unwrap();
        commit();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join("new"), fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("d1", root.join("link")).unwrap();
            commit();
        }
    }

    #[test]
    fn kept_spelling_hint_lists_every_mv_quoted_and_bounded() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(kept_spelling_hint(&[]), None);

        let one = kept_spelling_hint(&[pair("d'a/x.txt", "d'b/x.txt")]).unwrap();
        assert!(one.contains("kept by an update"), "{one}");
        assert!(
            one.contains("mv -- 'd'\\''a' 'd'\\''a.respell' && mv -- 'd'\\''a.respell' 'd'\\''b'"),
            "{one}"
        );
        assert!(!one.contains("likewise"), "{one}");

        // Pairs under one kept directory dedupe to a single mv.
        let dir = kept_spelling_hint(&[pair("A/x", "a/x"), pair("A/y", "a/y")]).unwrap();
        assert_eq!(dir.matches("mv -- 'A'").count(), 1, "{dir}");

        let many: Vec<_> = (0..23)
            .map(|i| pair(&format!("F{i:02}.txt"), &format!("f{i:02}.txt")))
            .collect();
        let hint = kept_spelling_hint(&many).unwrap();
        assert_eq!(hint.matches("&& mv").count(), 20, "{hint}");
        assert!(hint.contains("F19.txt"), "{hint}");
        assert!(!hint.contains("F20.txt"), "{hint}");
        assert!(
            hint.lines()
                .last()
                .unwrap()
                .contains("...and 3 more; run `oak status` for the full list"),
            "{hint}"
        );
    }

    /// Every `mv` line is a complete shell command with nothing after it,
    /// and running them respells quote- and dash-leading names.
    #[cfg(unix)]
    #[test]
    fn kept_spelling_hint_mv_lines_run_as_shell() {
        let temp = tempfile::TempDir::new().unwrap();
        let names = [("-lead.txt", "-Lead.txt"), ("it's", "It's")];
        let mut kept = Vec::new();
        for (on_disk, tracked) in names {
            std::fs::write(temp.path().join(on_disk), b"x").unwrap();
            kept.push((on_disk.to_string(), tracked.to_string()));
        }
        let hint = kept_spelling_hint(&kept).unwrap();
        let lines: Vec<&str> = hint.lines().filter(|l| l.starts_with("  mv ")).collect();
        assert_eq!(lines.len(), 2, "{hint}");
        for line in &lines {
            assert!(line.ends_with('\''), "trailing prose: {line}");
            let status = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(line)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "{line}");
        }
        for (_, tracked) in names {
            assert!(
                temp.path().join(tracked).exists(),
                "{tracked} missing after running the hint"
            );
        }
    }

    /// A scan's hits, misses and pruning, with a symlink (never cached) and a
    /// nested directory in the tree.
    #[cfg(unix)]
    #[test]
    fn scans_reuse_fresh_rows_rehash_forged_ones_and_prune_vanished_ones() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        for name in ["a", "sub/b", "sub/deep/c", "gone"] {
            fs::write(root.join(name), name).unwrap();
        }
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let ignore = IgnorePatterns::empty(&root);
        let scan = || -> BTreeMap<String, (Hash, FileMode)> {
            scan_working_dir(&root, &repo, &ignore)
                .unwrap()
                .into_iter()
                .map(|e| (e.path, (e.blob_hash, e.mode)))
                .collect()
        };
        let cached = || -> Vec<String> {
            let mut paths: Vec<_> = repo.load_stat_cache().unwrap().into_keys().collect();
            paths.sort();
            paths
        };

        let first = scan();
        assert_eq!(
            first["link"],
            (oak_core::hash_bytes(b"a"), FileMode::Symlink)
        );
        assert_eq!(cached(), ["a", "gone", "sub/b", "sub/deep/c"]);
        assert_eq!(scan(), first);

        // Served from the cache: a row that says otherwise is believed.
        let mut row = settled_row(&repo, "a", &root.join("a"));
        row.blob_hash = oak_core::hash_bytes(b"planted");
        repo.update_stat_cache(&[("a".to_string(), row)], &[])
            .unwrap();
        assert_eq!(scan()["a"].0, oak_core::hash_bytes(b"planted"));

        // Same size, and the old mtime put back: only ctime tells.
        let path = root.join("sub/b");
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, "BUS/b").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(mtime))
            .unwrap();
        assert_eq!(scan()["sub/b"].0, oak_core::hash_bytes(b"BUS/b"));

        fs::remove_file(root.join("gone")).unwrap();
        assert!(!scan().contains_key("gone"));
        assert_eq!(cached(), ["a", "sub/b", "sub/deep/c"]);
    }

    /// On a file system with coarse ticks, an edit right after a commit can
    /// leave a file with the size and times it was committed with. The scan
    /// must not have vouched for them. Times in the future stand in for the
    /// current tick here.
    #[test]
    fn an_edit_in_the_tick_of_the_scan_is_not_taken_for_the_scanned_content() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir(&root).unwrap();
        let path = root.join("a");
        fs::write(&path, "one").unwrap();
        let future = std::time::SystemTime::now() + Duration::from_secs(3600);
        let stamp = || {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(future).unwrap();
        };
        stamp();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let ignore = IgnorePatterns::empty(&root);
        let hash = |content: &[u8]| oak_core::hash_bytes(content);
        let scan = || scan_working_dir(&root, &repo, &ignore).unwrap()[0].clone();
        assert_eq!(scan().blob_hash, hash(b"one"));

        // An unsettled row is not written again while nothing changes.
        let row = repo.load_stat_cache().unwrap()["a"].clone();
        assert_eq!((row.size, &row.blob_hash), (-1, &hash(b"one")));
        assert_eq!(scan().blob_hash, hash(b"one"));
        assert_eq!(repo.load_stat_cache().unwrap()["a"], row);

        // The same tick: everything the row records is as it was.
        fs::write(&path, "two").unwrap();
        stamp();
        let md = fs::metadata(&path).unwrap();
        let mut same_times = row;
        (_, _, same_times.ctime_ns) = file_stat_for_cache(&md);
        repo.update_stat_cache(&[("a".to_string(), same_times)], &[])
            .unwrap();
        assert_eq!(scan().blob_hash, hash(b"two"));

        // Once the tick is over, one read settles it.
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        drop(file);
        settled_row(&repo, "a", &path);
        scan();
        assert_eq!(repo.load_stat_cache().unwrap()["a"].size, 3);
    }

    /// Wait until the file system's clock is past the times of the file at
    /// `path`, so a scan from here on trusts them, and give the row it would
    /// keep with the hash recorded for `rel_path` (or none).
    fn settled_row(
        repo: &oak_core::SqliteRepository,
        rel_path: &str,
        path: &Path,
    ) -> StatCacheEntry {
        let (size, mtime_ns, ctime_ns) = file_stat_for_cache(&fs::metadata(path).unwrap());
        let mtime_ns = mtime_ns.unwrap();
        while repo.stat_cache_clock().unwrap() <= mtime_ns.max(ctime_ns) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let row = repo.load_stat_cache().unwrap().remove(rel_path);
        StatCacheEntry {
            mtime_ns,
            ctime_ns,
            size,
            blob_hash: row.map_or_else(|| oak_core::hash_bytes(b""), |row| row.blob_hash),
        }
    }

    /// Status remembers a file it read and found to be what its row said, as
    /// after a checkout is copied, and never one whose bytes aren't stored.
    #[test]
    fn a_status_scan_remembers_only_unchanged_files() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("same"), "same").unwrap();
        fs::write(root.join("edited"), "before").unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let ignore = IgnorePatterns::empty(&root);
        scan_working_dir(&root, &repo, &ignore).unwrap();
        let before = repo.load_stat_cache().unwrap();

        fs::write(root.join("same"), "same").unwrap();
        fs::write(root.join("edited"), "after!").unwrap();
        fs::write(root.join("new"), "new").unwrap();
        settled_row(&repo, "new", &root.join("new"));
        for _ in 0..2 {
            scan_working_dir_for_changes(&root, &repo, &ignore).unwrap();
        }
        let after = repo.load_stat_cache().unwrap();
        assert_ne!(after["same"], before["same"]);
        assert_eq!(after["same"].blob_hash, before["same"].blob_hash);
        assert_eq!(after["edited"], before["edited"]);
        assert!(!after.contains_key("new"));
        let scan = scan_working_dir_for_changes(&root, &repo, &ignore).unwrap();
        assert!(!scan
            .ephemeral_blobs
            .contains_key(&oak_core::hash_bytes(b"same")));
    }

    /// Large enough that the lists of entries are freed in the background.
    #[test]
    fn a_large_tree_shows_every_kind_of_change() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        for dir in 0..11 {
            let dir = root.join(format!("d{dir}"));
            fs::create_dir_all(&dir).unwrap();
            for file in 0..1000 {
                fs::write(dir.join(format!("f{file}")), "x").unwrap();
            }
        }
        fs::write(root.join("moving"), "a file that moves").unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let ignore = IgnorePatterns::empty(&root);
        let base = Manifest::new(scan_working_dir(&root, &repo, &ignore).unwrap());
        let changes = || {
            let load = || Ok(base.clone());
            let (loaded, (changes, _)) =
                compute_worktree_changes_vs_base(&repo, &root, load).unwrap();
            assert_eq!(loaded.entries.len(), 11_001);
            let mut changes: Vec<_> = changes
                .into_iter()
                .map(|change| (change.path, change.change_type))
                .collect();
            changes.sort_by(|a, b| a.0.cmp(&b.0));
            changes
        };
        assert_eq!(changes(), []);

        fs::write(root.join("d3/f500"), "y").unwrap();
        fs::remove_file(root.join("d4/f1")).unwrap();
        fs::write(root.join("d5/new"), "something new").unwrap();
        fs::rename(root.join("moving"), root.join("d6/moved")).unwrap();
        let expected = [
            ("d3/f500".to_string(), ChangeType::Modified),
            ("d4/f1".to_string(), ChangeType::Deleted),
            ("d5/new".to_string(), ChangeType::Added),
            ("d6/moved".to_string(), ChangeType::Renamed),
        ];
        assert_eq!(changes(), expected);
        assert_eq!(changes(), expected);
    }

    /// Off unix the disk can't say that a file is a script or a link.
    #[test]
    fn carried_modes_come_from_the_tracked_file() {
        let temp = tempfile::tempdir().unwrap();
        let entry = |path: &str, mode| ManifestEntry {
            path: path.into(),
            blob_hash: oak_core::hash_bytes(path.as_bytes()),
            mode,
        };
        let tracked = Manifest::new(vec![
            entry("run.sh", FileMode::Executable),
            entry("link", FileMode::Symlink),
            entry("plain", FileMode::Regular),
        ]);
        let mut scanned = vec![
            entry("run.sh", FileMode::Regular),
            entry("link", FileMode::Regular),
            // An earlier pass, for another tree, said executable.
            entry("plain", FileMode::Executable),
            entry("new.sh", FileMode::Regular),
        ];
        carry_tracked_modes(temp.path(), &mut scanned, &tracked);
        let modes: Vec<_> = scanned.iter().map(|entry| entry.mode).collect();
        assert_eq!(
            modes,
            [
                FileMode::Executable,
                FileMode::Symlink,
                FileMode::Regular,
                FileMode::Regular
            ]
        );
    }

    #[test]
    fn a_link_made_on_windows_is_stored_with_slashes() {
        assert_eq!(slashed_link_target(r"..\lib\x.so"), "../lib/x.so");
        assert_eq!(slashed_link_target("../lib/x.so"), "../lib/x.so");
    }

    /// Diffing only the entries two trees disagree on finds what diffing the
    /// trees does, renames included.
    #[test]
    fn differing_entries_diff_like_the_whole_trees() {
        let entry = |path: String, content: usize, executable: bool| ManifestEntry {
            path,
            blob_hash: oak_core::hash_bytes(&content.to_le_bytes()),
            mode: if executable {
                FileMode::Executable
            } else {
                FileMode::Regular
            },
        };
        let old: Vec<_> = (0..3000)
            .map(|i| entry(format!("d{}/f{i}", i % 7), i % 900, false))
            .collect();
        let new: Vec<_> = (0..3000)
            .filter(|i| i % 11 != 0)
            .map(|i| match i % 13 {
                1 => entry(format!("moved/f{i}"), i % 900, false),
                2 => entry(format!("d{}/f{i}", i % 7), i + 5000, false),
                3 => entry(format!("d{}/f{i}", i % 7), i % 900, true),
                4 => entry(format!("new/f{i}"), i + 9000, false),
                _ => entry(format!("d{}/f{i}", i % 7), i % 900, false),
            })
            .collect();
        let old = Manifest::new(old);
        let expected = old.diff_entries_with_renames(&new);
        let (fewer_old, fewer_new) = differing_entries(&old, &index_manifest(&old), &new);
        assert!(fewer_old.entries.len() < old.entries.len() / 2);
        let changes = fewer_old.diff_entries_with_renames(&fewer_new);
        assert!(changes.iter().any(|c| c.change_type == ChangeType::Renamed));
        assert_eq!(format!("{changes:?}"), format!("{expected:?}"));
        let (old_same, new_same) = differing_entries(&old, &index_manifest(&old), &old.entries);
        assert!(old_same.entries.is_empty() && new_same.is_empty());
    }

    #[test]
    fn capture_scan_returns_a_typed_race_when_an_external_writer_changes_a_file() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(temp.path().join(".oak")).unwrap();
        std::fs::write(temp.path().join("raced.txt"), b"before").unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
        let ignore = IgnorePatterns::new(temp.path()).unwrap();

        let error =
            scan_working_dir_for_capture_after_inventory(temp.path(), &repo, &ignore, &|| {
                std::fs::write(temp.path().join("raced.txt"), b"after!").unwrap()
            })
            .unwrap_err();

        assert!(
            matches!(error, OakError::WorktreeCaptureRaced { .. }),
            "unexpected error: {error:?}"
        );
    }

    /// Editors and builds delete files all the time: one that goes between the
    /// listing and the read was simply never there.
    #[test]
    fn a_file_that_vanishes_during_the_scan_is_absent() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
        let ignore = IgnorePatterns::new(root).unwrap();
        std::fs::write(root.join("kept.txt"), "kept").unwrap();
        for policy in [ScanPolicy::commit(), ScanPolicy::status()] {
            std::fs::create_dir(root.join("dir")).unwrap();
            for gone in ["gone.txt", "dir/gone.txt"] {
                std::fs::write(root.join(gone), "gone").unwrap();
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink("kept.txt", root.join("link")).unwrap();
            let remove = || {
                std::fs::remove_file(root.join("gone.txt")).unwrap();
                std::fs::remove_dir_all(root.join("dir")).unwrap();
                // A directory in its path can be a file by now, too.
                std::fs::write(root.join("dir"), "a file now").unwrap();
                #[cfg(unix)]
                std::fs::remove_file(root.join("link")).unwrap();
            };
            let scan =
                scan_working_dir_inner(root, &repo, &ignore, policy, Some(&remove), None).unwrap();
            let paths: Vec<&str> = scan.entries.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(paths, ["kept.txt"]);
            assert!(repo
                .stat_cache_rows()
                .unwrap()
                .iter()
                .all(|row| !row.path.contains("gone")));
            std::fs::remove_file(root.join("dir")).unwrap();
        }
    }

    /// A file whose blob the server withheld under path-based permissions
    /// (hash recorded in `RestrictedBlobs`, content absent, file never
    /// materialized) must not fail HEAD resolution and must not surface as a
    /// deletion in the status/diff scan — a commit would otherwise erase it
    /// from the branch.
    #[test]
    fn status_does_not_report_restricted_files_as_deleted() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let readme_content = b"open file\n".to_vec();
        let readme_hash = oak_core::hash_bytes(&readme_content);
        repo.store_blob(&oak_core::Blob {
            hash: readme_hash.clone(),
            size: readme_content.len() as u64,
            content: readme_content.clone(),
        })
        .unwrap();
        std::fs::write(temp.path().join("README.md"), &readme_content).unwrap();

        let secret_hash = Hash("5e".repeat(32));
        let manifest = oak_core::Manifest::new(vec![
            oak_core::ManifestEntry {
                path: "README.md".to_string(),
                blob_hash: readme_hash,
                mode: FileMode::Regular,
            },
            oak_core::ManifestEntry {
                path: "scripts/secret.sh".to_string(),
                blob_hash: secret_hash.clone(),
                mode: FileMode::Regular,
            },
        ]);
        repo.store_manifest(&manifest).unwrap();
        let commit = oak_core::Commit::with_timestamp(
            "feature".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let head = commit.hash.clone();
        repo.store_commit(&commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("feature".to_string(), None, None))
            .unwrap();
        repo.set_current_branch("feature").unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();

        // Without the restricted marker, the absent blob reads as a torn
        // snapshot and status refuses (the pre-existing corruption guard).
        let err = compute_changes_for_status(&repo, temp.path())
            .expect_err("absent blob without restricted marker is a torn snapshot");
        assert!(
            matches!(err, OakError::IncompleteBlobData { .. }),
            "expected IncompleteBlobData, got {err:?}"
        );

        // With the marker, status succeeds and the never-materialized file is
        // NOT a deletion (nor any other change).
        super::super::restricted::record_restricted_blobs(
            &repo,
            &[secret_hash.as_str().to_string()],
        )
        .unwrap();
        let (changes, _, _) = compute_changes_for_status(&repo, temp.path()).unwrap();
        assert!(
            changes.is_empty(),
            "restricted file must not appear as a change: {changes:?}"
        );
    }

    fn repo_with_missing_head_manifest() -> (tempfile::TempDir, oak_core::SqliteRepository, Hash) {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let missing_manifest = Hash("62".repeat(32));
        let head_commit = oak_core::Commit::with_timestamp(
            "feature".to_string(),
            None,
            None,
            missing_manifest,
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let head = head_commit.hash.clone();
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new("feature".to_string(), None, None))
            .unwrap();
        repo.set_current_branch("feature").unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "new work\n").unwrap();

        (temp, repo, head)
    }

    fn repo_with_missing_head_commit() -> (tempfile::TempDir, oak_core::SqliteRepository, Hash) {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let head = Hash("63".repeat(32));
        repo.store_branch(&oak_core::Branch::new("feature".to_string(), None, None))
            .unwrap();
        repo.set_current_branch("feature").unwrap();
        repo.set_foreign_keys(false).unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();
        repo.set_foreign_keys(true).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "new work\n").unwrap();

        (temp, repo, head)
    }

    #[test]
    fn status_fails_closed_when_head_manifest_is_missing() {
        let (temp, repo, _head) = repo_with_missing_head_manifest();

        let err = compute_changes_for_status(&repo, temp.path())
            .expect_err("status must not compare against an empty synthetic baseline");

        assert!(
            matches!(err, OakError::IncompleteManifestData { .. }),
            "expected typed missing-manifest error, got {err:?}"
        );
    }

    #[test]
    fn commit_fails_closed_when_parent_manifest_is_missing() {
        let (temp, repo, head) = repo_with_missing_head_manifest();

        let err = run_with_options(
            temp.path(),
            CommitOptions {
                no_verify: true,
                ..CommitOptions::default()
            },
        )
        .expect_err("commit must not record all files as added against a missing baseline");

        assert!(
            matches!(err, OakError::IncompleteManifestData { .. }),
            "expected typed missing-manifest error, got {err:?}"
        );
        assert_eq!(repo.get_branch_head("feature").unwrap(), Some(head));
    }

    #[test]
    fn status_fails_closed_when_head_commit_row_is_missing() {
        let (temp, repo, _head) = repo_with_missing_head_commit();

        let err = compute_changes_for_status(&repo, temp.path())
            .expect_err("status must not compare against an empty synthetic baseline");

        assert!(
            matches!(err, OakError::IncompleteCommitData { .. }),
            "expected typed missing-commit error, got {err:?}"
        );
    }

    #[test]
    fn commit_fails_closed_when_parent_commit_row_is_missing() {
        let (temp, repo, head) = repo_with_missing_head_commit();

        let err = run_with_options(
            temp.path(),
            CommitOptions {
                no_verify: true,
                ..CommitOptions::default()
            },
        )
        .expect_err("commit must not record all files as added against a missing parent row");

        assert!(
            matches!(err, OakError::IncompleteCommitData { .. }),
            "expected typed missing-commit error, got {err:?}"
        );
        assert_eq!(repo.get_branch_head("feature").unwrap(), Some(head));
    }
}
