use std::collections::HashMap;
use std::io::Read;

use crate::blame::PathRecord;
use crate::{
    Blob, Branch, BranchStatus, ChunkInfo, Commit, FileChange, Hash, Manifest, ManifestEntry,
    MetadataKey, Result, Tree, TreeEntry,
};

/// A working-tree stat-cache row: the blob hash a file produced the last time
/// it was scanned, keyed (by the caller) on its path and validated by `(mtime_ns,
/// ctime_ns, size)`. If a file's mtime, ctime, and size all match a cached row,
/// the scan can reuse `blob_hash` instead of re-reading and re-hashing the file —
/// the same trick git's index uses to keep `status` cheap on large trees.
///
/// `ctime_ns` (inode change time) is the guard against a forged `(mtime, size)`:
/// any content write bumps ctime, and so does an mtime reset (`touch`, `utime`,
/// a checkout), because the metadata-update syscall itself touches ctime — and
/// ctime can't be set backwards from userspace. Without it, an edit that keeps
/// the size and reuses an old mtime (same-second clock, rapid edits, explicit
/// reset) looks unchanged and the change is silently dropped by status, diff,
/// AND commit. `ctime_ns` is 0 on platforms with no POSIX ctime (e.g. Windows),
/// where the hit check degrades to the previous `(mtime, size)` behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatCacheEntry {
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// Inode change time (ctime) in nanoseconds since the Unix epoch, or 0 when
    /// the platform can't report one.
    pub ctime_ns: i64,
    /// File size in bytes.
    pub size: i64,
    /// The blob hash this file content produced when last hashed.
    pub blob_hash: Hash,
}

impl StatCacheEntry {
    /// The size to keep for a file last known to hold `blob_hash` when the
    /// clock that stamps files read `clock`.
    ///
    /// File systems stamp files in ticks, from nanoseconds to two seconds
    /// long. A file stamped in the tick `clock` is in can be edited again
    /// within it and come out with the same times (and size), so its times
    /// can't vouch for its content: git calls it "racily clean". Such a row
    /// gets a size no file has. It never matches, so the next scan reads the
    /// file, and settles the row if the content is still what `blob_hash`
    /// says.
    pub fn size_as_of(&self, clock: i64) -> i64 {
        if self.mtime_ns < clock && self.ctime_ns < clock {
            self.size
        } else {
            -1
        }
    }
}

/// Every row of the stat cache, in no particular order. All the text is in one
/// buffer: a large tree has a row per file, and two strings for each cost more
/// to allocate and free than the rows take to read.
#[derive(Debug, Clone, Default)]
pub struct StatCacheRows {
    text: String,
    rows: Vec<PackedStatCacheRow>,
}

#[derive(Debug, Clone)]
struct PackedStatCacheRow {
    /// Where the path and, right behind it, the blob hash are in the text.
    path_start: usize,
    path_end: usize,
    hash_end: usize,
    mtime_ns: i64,
    ctime_ns: i64,
    size: i64,
}

/// One of [`StatCacheRows`]: a path and the fields of its [`StatCacheEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatCacheRow<'a> {
    pub path: &'a str,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub size: i64,
    pub blob_hash: &'a str,
}

impl StatCacheRow<'_> {
    pub fn to_entry(&self) -> StatCacheEntry {
        StatCacheEntry {
            mtime_ns: self.mtime_ns,
            ctime_ns: self.ctime_ns,
            size: self.size,
            blob_hash: Hash(self.blob_hash.to_string()),
        }
    }
}

impl StatCacheRows {
    pub fn push(&mut self, row: StatCacheRow<'_>) {
        let path_start = self.text.len();
        self.text.push_str(row.path);
        let path_end = self.text.len();
        self.text.push_str(row.blob_hash);
        self.rows.push(PackedStatCacheRow {
            path_start,
            path_end,
            hash_end: self.text.len(),
            mtime_ns: row.mtime_ns,
            ctime_ns: row.ctime_ns,
            size: row.size,
        });
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The row at `index`, counted as [`Self::iter`] yields them.
    pub fn get(&self, index: usize) -> Option<StatCacheRow<'_>> {
        self.rows.get(index).map(|row| self.unpack(row))
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = StatCacheRow<'_>> {
        self.rows.iter().map(|row| self.unpack(row))
    }

    fn unpack(&self, row: &PackedStatCacheRow) -> StatCacheRow<'_> {
        StatCacheRow {
            path: &self.text[row.path_start..row.path_end],
            mtime_ns: row.mtime_ns,
            ctime_ns: row.ctime_ns,
            size: row.size,
            blob_hash: &self.text[row.path_end..row.hash_end],
        }
    }
}

/// What a commit points at: everything walking history or finding a snapshot
/// needs, without the commit's list of changed files. See
/// [`Repository::get_commit_links`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLinks {
    pub branch_name: String,
    pub parent_hash: Option<Hash>,
    pub merge_parent_hash: Option<Hash>,
    pub manifest_hash: Hash,
}

/// A deferred blob content producer for [`Repository::put_blob_sources`]:
/// `read` is invoked exactly once — possibly on a worker thread — to obtain
/// the bytes to store (e.g. by reading a file). Boxed so the trait stays
/// object-safe.
pub struct BlobSource {
    /// Content size in bytes when known in advance (e.g. from the directory
    /// walk's stat), letting a backend bound how much content it keeps in
    /// flight at once. `None` is treated as "could be huge" and admitted with
    /// the most conservative charge.
    pub size_hint: Option<u64>,
    pub content: BlobContent,
}

/// How a [`BlobSource`] produces its content. Invoked exactly once.
pub enum BlobContent {
    Bytes(Box<dyn FnOnce() -> Result<Vec<u8>> + Send>),
    /// Opens a reader, for a file that may be larger than memory.
    Reader(Box<dyn FnOnce() -> Result<Box<dyn Read>> + Send>),
}

/// A stored blob's size and a reader over its content.
pub type BlobReader<'a> = (u64, Box<dyn Read + Send + 'a>);

impl BlobSource {
    pub fn new(
        size_hint: Option<u64>,
        read: impl FnOnce() -> Result<Vec<u8>> + Send + 'static,
    ) -> Self {
        Self {
            size_hint,
            content: BlobContent::Bytes(Box::new(read)),
        }
    }

    /// Content of about `size` bytes, read a piece at a time.
    pub fn from_reader(
        size: u64,
        open: impl FnOnce() -> Result<Box<dyn Read>> + Send + 'static,
    ) -> Self {
        Self {
            size_hint: Some(size),
            content: BlobContent::Reader(Box::new(open)),
        }
    }

    /// Wrap content that's already in memory (its size hint is exact).
    pub fn from_content(content: Vec<u8>) -> Self {
        let size = content.len() as u64;
        Self::new(Some(size), move || Ok(content))
    }

    /// All of the content, in memory.
    pub fn read(self) -> Result<Vec<u8>> {
        match self.content {
            BlobContent::Bytes(read) => read(),
            BlobContent::Reader(open) => {
                let mut content = Vec::new();
                open()?.read_to_end(&mut content)?;
                Ok(content)
            }
        }
    }
}

/// Trait defining the storage interface for Oak repositories
pub trait Repository: Send + Sync {
    /// The local SQLite store, when this is one: some transfers write
    /// through its transactions.
    fn as_sqlite(&self) -> Option<&crate::SqliteRepository> {
        None
    }

    // Blob operations
    fn store_blob(&self, blob: &Blob) -> Result<()>;
    /// The hash this backend would assign `content` via [`Self::put_blob`],
    /// computed without storing anything. Read-only paths (`oak status`,
    /// `restore` previews) compare working files against manifest entries
    /// with this; BLAKE3 by default.
    fn hash_blob_content(&self, content: &[u8]) -> Hash {
        crate::hash_bytes(content)
    }
    fn get_blob(&self, hash: &Hash) -> Result<Option<Blob>>;
    /// A stored blob's content a piece at a time, for files that may not fit
    /// in memory. Reading fails if the content is damaged in a way the store
    /// notices; it is not checked against the hash.
    fn blob_reader(&self, hash: &Hash) -> Result<Option<BlobReader<'_>>> {
        Ok(self
            .get_blob(hash)?
            .map(|blob| (blob.size, Box::new(std::io::Cursor::new(blob.content)) as _)))
    }
    fn has_blob(&self, hash: &Hash) -> Result<bool>;
    /// [`Repository::has_blob`] for many hashes, in order. Backends override
    /// it to answer a whole manifest's presence check with one prepared
    /// statement instead of one round trip per entry.
    fn has_blobs(&self, hashes: &[&Hash]) -> Result<Vec<bool>> {
        hashes.iter().map(|hash| self.has_blob(hash)).collect()
    }
    fn get_blob_size(&self, hash: &Hash) -> Result<Option<u64>> {
        Ok(self.get_blob(hash)?.map(|blob| blob.size))
    }

    // Manifest operations
    fn store_manifest(&self, manifest: &Manifest) -> Result<()>;
    fn get_manifest(&self, hash: &Hash) -> Result<Option<Manifest>>;

    // Tree operations (content-addressed nested manifests).
    //
    // Defaults are intentionally inefficient — they emulate trees on top of the
    // flat manifest tables so backends can opt in incrementally. SQLite/Postgres
    // override these with native tree-table implementations.
    fn store_tree(&self, tree: &Tree) -> Result<()> {
        let _ = tree;
        Err(crate::OakError::Unsupported {
            backend: "default",
            op: "store_tree",
        })
    }

    fn get_tree(&self, hash: &Hash) -> Result<Option<Tree>> {
        let _ = hash;
        Err(crate::OakError::Unsupported {
            backend: "default",
            op: "get_tree",
        })
    }

    /// The entry called `name` in one tree. The outer `None` means the tree
    /// itself is not stored. Meant for read-only history walks: unlike
    /// [`Repository::get_tree`], it need not check the tree against its hash.
    fn get_tree_entry(&self, tree: &Hash, name: &str) -> Result<Option<Option<TreeEntry>>> {
        Ok(self
            .get_tree(tree)?
            .map(|tree| tree.entries.into_iter().find(|entry| entry.name == name)))
    }

    fn has_tree(&self, hash: &Hash) -> Result<bool> {
        Ok(self.get_tree(hash)?.is_some())
    }

    /// Return `true` iff `root` and every subtree reachable from it are stored
    /// locally, without allocating flat `ManifestEntry` paths.
    ///
    /// `verified` caches tree hashes already proven complete during the same
    /// batch (e.g. checking multiple commits), so shared subtrees are visited
    /// at most once. Only hashes whose entire subtree closure is present are
    /// inserted into `verified`.
    fn has_tree_closure(
        &self,
        root: &Hash,
        verified: &mut std::collections::HashSet<Hash>,
    ) -> Result<bool> {
        let empty = Tree::empty_hash();
        if *root == empty || verified.contains(root) {
            return Ok(true);
        }
        let mut local_seen = std::collections::HashSet::new();
        let mut stack = vec![root.clone()];
        while let Some(hash) = stack.pop() {
            if hash == empty || verified.contains(&hash) || !local_seen.insert(hash.clone()) {
                continue;
            }
            let Some(tree) = self.get_tree(&hash)? else {
                return Ok(false);
            };
            for entry in tree.entries {
                if entry.kind == crate::TreeEntryKind::Tree
                    && entry.hash != empty
                    && !verified.contains(&entry.hash)
                    && !local_seen.contains(&entry.hash)
                {
                    stack.push(entry.hash);
                }
            }
        }
        verified.extend(local_seen);
        Ok(true)
    }

    /// Return `true` iff the manifest tree rooted at `hash` is completely
    /// stored locally, without flattening it into a `Manifest`.
    fn has_manifest(&self, hash: &Hash) -> Result<bool> {
        self.has_tree_closure(hash, &mut std::collections::HashSet::new())
    }

    /// Build a nested tree from a flat list of entries and store every tree
    /// object produced. Returns the root tree hash. Default impl uses
    /// [`crate::build_tree`] and the per-tree `store_tree`.
    fn put_tree(&self, entries: Vec<ManifestEntry>) -> Result<Hash> {
        let built = crate::build_tree(&self.encode_entries(entries)?)?;
        for tree in &built.trees {
            self.store_tree(tree)?;
        }
        Ok(built.root_hash)
    }

    /// Walk the tree rooted at `root` and return its flat entry list.
    fn walk_tree(&self, root: &Hash) -> Result<Vec<ManifestEntry>> {
        let mut fetch = |h: &Hash| -> Result<Tree> {
            self.get_tree(h)?
                .ok_or_else(|| crate::OakError::ManifestNotFound(h.to_string()))
        };
        self.decode_entries(crate::flatten_tree(root, &mut fetch)?)
    }

    /// Resolve a `/`-separated path to a TreeEntry within the tree at `root`.
    fn resolve_path_in_tree(&self, root: &Hash, path: &str) -> Result<Option<TreeEntry>> {
        let mut fetch = |h: &Hash| -> Result<Tree> {
            self.get_tree(h)?
                .ok_or_else(|| crate::OakError::ManifestNotFound(h.to_string()))
        };
        crate::resolve_path(root, &self.encode_path(path)?, &mut fetch)
    }

    /// Return the hash of the subtree at `path` (must be a directory).
    /// An empty `path` returns `Some(root)`.
    fn subtree_at_path(&self, root: &Hash, path: &str) -> Result<Option<Hash>> {
        let mut fetch = |h: &Hash| -> Result<Tree> {
            self.get_tree(h)?
                .ok_or_else(|| crate::OakError::ManifestNotFound(h.to_string()))
        };
        crate::subtree_at_path(root, &self.encode_path(path)?, &mut fetch)
    }

    // Encrypted paths.
    //
    // Trees and blobs hold encrypted names and contents; everything that
    // works with the working tree speaks plaintext paths. `get_manifest`,
    // `walk_tree`, `put_manifest`, `put_tree` and `put_commit` translate, so a
    // flat entry list is always in plaintext paths, with the hashes of the
    // stored (encrypted) blobs. `get_tree`/`store_tree` and `get_blob`/
    // `put_blob` stay raw: they are what sync sends and receives.

    /// The codec for this repository's encrypted paths, or `None` when it has
    /// none (or the program installed no provider).
    fn codec(&self) -> Result<Option<std::sync::Arc<dyn crate::crypt::WorktreeCodec>>> {
        Ok(None)
    }

    /// Entries with repository paths → entries with working-tree paths.
    fn decode_entries(&self, entries: Vec<ManifestEntry>) -> Result<Vec<ManifestEntry>> {
        let Some(codec) = self.codec()? else {
            return Ok(entries);
        };
        let mut entries = entries;
        let mut changed = false;
        for entry in &mut entries {
            if let std::borrow::Cow::Owned(path) = codec.decode_path(&entry.path) {
                changed |= path != entry.path;
                entry.path = path;
            }
        }
        if changed {
            entries.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Ok(entries)
    }

    /// Entries with working-tree paths → entries with repository paths.
    fn encode_entries(&self, entries: Vec<ManifestEntry>) -> Result<Vec<ManifestEntry>> {
        let Some(codec) = self.codec()? else {
            return Ok(entries);
        };
        let mut entries = entries;
        for entry in &mut entries {
            if let std::borrow::Cow::Owned(path) = codec.encode_path(&entry.path)? {
                entry.path = path;
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    /// [`Self::get_manifest`] in repository paths, for checks of what is sent.
    fn get_stored_manifest(&self, hash: &Hash) -> Result<Option<Manifest>> {
        match self.get_manifest(hash)? {
            Some(manifest) => Ok(Some(Manifest {
                entries: self.encode_entries(manifest.entries)?,
                hash: manifest.hash,
            })),
            None => Ok(None),
        }
    }

    /// One working-tree path as the repository stores it.
    fn encode_path(&self, path: &str) -> Result<String> {
        Ok(match self.codec()? {
            Some(codec) => codec.encode_path(path)?.into_owned(),
            None => path.to_string(),
        })
    }

    /// One repository path as the working tree spells it.
    fn decode_path(&self, path: &str) -> Result<String> {
        Ok(match self.codec()? {
            Some(codec) => codec.decode_path(path).into_owned(),
            None => path.to_string(),
        })
    }

    /// A commit's or a tree diff's changes with working-tree paths.
    fn decode_changes(&self, changes: Vec<FileChange>) -> Result<Vec<FileChange>> {
        let Some(codec) = self.codec()? else {
            return Ok(changes);
        };
        Ok(changes
            .into_iter()
            .map(|mut change| {
                change.path = codec.decode_path(&change.path).into_owned();
                change.old_path = change
                    .old_path
                    .map(|path| codec.decode_path(&path).into_owned());
                change
            })
            .collect())
    }

    /// Changes with repository paths, for storing in a commit.
    fn encode_changes(&self, changes: Vec<FileChange>) -> Result<Vec<FileChange>> {
        let Some(codec) = self.codec()? else {
            return Ok(changes);
        };
        changes
            .into_iter()
            .map(|mut change| {
                change.path = codec.encode_path(&change.path)?.into_owned();
                change.old_path = match change.old_path {
                    Some(path) => Some(codec.encode_path(&path)?.into_owned()),
                    None => None,
                };
                Ok(change)
            })
            .collect()
    }

    /// [`Manifest::new`] over working-tree entries: the hash is the one their
    /// stored tree has.
    fn manifest_of(&self, entries: Vec<ManifestEntry>) -> Result<Manifest> {
        if self.codec()?.is_none() {
            return Ok(Manifest::new(entries));
        }
        let hash = Manifest::new(self.encode_entries(entries.clone())?).hash;
        let mut manifest = Manifest::new(entries);
        manifest.hash = hash;
        Ok(manifest)
    }

    /// The bytes stored for a file at working-tree path `path`: the content
    /// itself, or its encrypted blob.
    ///
    /// A file whose content HEAD already holds at this path keeps HEAD's blob,
    /// and one stored under another version of the path's key keeps that, so
    /// neither rotating a key nor another compressor makes an unchanged file
    /// look changed.
    fn worktree_blob(&self, path: &str, content: Vec<u8>) -> Result<Vec<u8>> {
        let Some(codec) = self.codec()? else {
            return Ok(content);
        };
        if codec.covering(path).is_none() {
            return Ok(content);
        }
        if crate::crypt::rewriting() {
            return Ok(codec.seal(path, &content, None)?.unwrap_or(content));
        }
        if let Some(head) = self.head_blob(path)? {
            if matches!(codec.open(&head), Ok(Some(held)) if held == content) {
                return Ok(head);
            }
        }
        let Some(current) = codec.seal(path, &content, None)? else {
            return Ok(content);
        };
        if !self.has_blob(&self.hash_blob_content(&current))? {
            for version in codec.key_versions(path).into_iter().skip(1) {
                if let Some(older) = codec.seal(path, &content, Some(version))? {
                    if self.has_blob(&self.hash_blob_content(&older))? {
                        return Ok(older);
                    }
                }
            }
        }
        Ok(current)
    }

    /// The stored blob HEAD has at working-tree path `path`.
    fn head_blob(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(head) = self.get_head()? else {
            return Ok(None);
        };
        let Some(commit) = self.get_commit(&head)? else {
            return Ok(None);
        };
        if !self.has_tree(&commit.manifest_hash)? {
            return Ok(None);
        }
        match self.resolve_path_in_tree(&commit.manifest_hash, path) {
            Ok(Some(entry)) if entry.kind == crate::TreeEntryKind::Blob => {
                Ok(self.get_blob(&entry.hash)?.map(|blob| blob.content))
            }
            _ => Ok(None),
        }
    }

    /// The hash a working-tree file at `path` has in the repository.
    fn worktree_hash(&self, path: &str, content: &[u8]) -> Result<Hash> {
        if self.codec()?.is_none() {
            return Ok(self.hash_blob_content(content));
        }
        Ok(self.hash_blob_content(&self.worktree_blob(path, content.to_vec())?))
    }

    /// Store a working-tree file's content and return its hash.
    fn put_worktree_blob(&self, path: &str, content: Vec<u8>) -> Result<Hash> {
        self.put_blob(self.worktree_blob(path, content)?)
    }

    /// Whether the file at working-tree path `path` is encrypted when stored.
    /// Those are sealed and opened whole, in memory.
    fn encrypts(&self, path: &str) -> Result<bool> {
        Ok(self
            .codec()?
            .is_some_and(|codec| codec.covering(path).is_some()))
    }

    /// [`Self::worktree_hash`] of a file read a piece at a time.
    fn worktree_reader_hash(&self, path: &str, reader: &mut dyn Read) -> Result<Hash> {
        if self.encrypts(path)? {
            let mut content = Vec::new();
            reader.read_to_end(&mut content)?;
            return self.worktree_hash(path, &content);
        }
        Ok(crate::hash_reader(reader)?.0)
    }

    /// [`Self::put_worktree_blob`] of a file read a piece at a time.
    fn put_worktree_reader(&self, path: &str, reader: &mut dyn Read) -> Result<Hash> {
        if self.encrypts(path)? {
            let mut content = Vec::new();
            reader.read_to_end(&mut content)?;
            return self.put_worktree_blob(path, content);
        }
        self.put_blob_reader(reader)
    }

    /// [`Self::worktree_content`] a piece at a time.
    fn worktree_content_reader(&self, path: &str, hash: &Hash) -> Result<Option<BlobReader<'_>>> {
        if self.encrypts(path)? {
            return Ok(self.worktree_content(path, hash)?.map(|content| {
                (
                    content.len() as u64,
                    Box::new(std::io::Cursor::new(content)) as _,
                )
            }));
        }
        self.blob_reader(hash)
    }

    /// A stored blob as the working tree holds it at `path`: decrypted when
    /// the path is encrypted.
    fn worktree_content(&self, path: &str, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let Some(blob) = self.get_blob(hash)? else {
            return Ok(None);
        };
        if let Some(codec) = self.codec()? {
            if let Some(state) = codec.covering(path) {
                crate::crypt::require_own_folder(&state, path, &blob.content)?;
                if let Some(content) = codec.open(&blob.content)? {
                    return Ok(Some(content));
                }
            }
        }
        Ok(Some(blob.content))
    }

    /// A stored blob for showing: decrypted when it is an encrypted blob
    /// whose key is held, and otherwise as it is.
    fn readable_content(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let Some(blob) = self.get_blob(hash)? else {
            return Ok(None);
        };
        if crate::crypt::BlobHeader::parse(&blob.content).is_some() {
            if let Some(codec) = self.codec()? {
                if let Ok(Some(content)) = codec.open(&blob.content) {
                    return Ok(Some(content));
                }
            }
        }
        Ok(Some(blob.content))
    }

    /// [`Self::readable_content`] when that is at most `max` bytes, and
    /// otherwise only its first `max + 1`: enough to see that it is longer.
    fn readable_start(&self, hash: &Hash, max: usize) -> Result<Option<Vec<u8>>> {
        let max = max as u64;
        if self.get_blob_size(hash)?.is_none_or(|size| size <= max) {
            return self.readable_content(hash);
        }
        let Some((_, reader)) = self.blob_reader(hash)? else {
            return Ok(None);
        };
        let mut start = Vec::new();
        reader.take(max + 1).read_to_end(&mut start)?;
        if crate::crypt::BlobHeader::parse(&start).is_some() {
            return self.readable_content(hash);
        }
        Ok(Some(start))
    }

    // Branch operations
    fn store_branch(&self, branch: &Branch) -> Result<()>;
    fn get_branch(&self, name: &str) -> Result<Option<Branch>>;
    fn list_branches(&self) -> Result<Vec<Branch>>;
    /// Like [`Self::list_branches`], but one stored row whose metadata cannot
    /// be decoded becomes an `Err(UnreadableBranch)` entry instead of failing
    /// the whole listing (fb-118). Batch assessment uses this so a single
    /// corrupt row cannot hide every other branch.
    fn list_branches_isolated(
        &self,
    ) -> Result<Vec<std::result::Result<Branch, crate::UnreadableBranch>>> {
        Ok(self.list_branches()?.into_iter().map(Ok).collect())
    }
    fn update_branch_status(&self, name: &str, status: BranchStatus) -> Result<()>;
    /// Close a branch and optionally record an explicit close reason.
    fn close_branch(&self, name: &str, close_reason: Option<crate::CloseReason>) -> Result<()> {
        self.update_branch_status(name, BranchStatus::Closed)?;
        if let Some(reason) = close_reason {
            self.update_branch_close_reason(name, reason)?;
        }
        Ok(())
    }
    fn update_branch_close_reason(
        &self,
        name: &str,
        close_reason: crate::CloseReason,
    ) -> Result<()> {
        let _ = (name, close_reason);
        Err(crate::OakError::Unsupported {
            backend: "default",
            op: "update_branch_close_reason",
        })
    }
    fn update_branch_description(&self, name: &str, description: &str) -> Result<()>;
    /// Record user-authored text separately from server/import metadata updates.
    fn edit_branch_description(&self, name: &str, description: &str) -> Result<()> {
        self.update_branch_description(name, description)
    }
    /// Whether the local description may hold an edit the server doesn't have.
    /// Backends without local synchronization tracking can't rule it out.
    fn branch_description_pending(&self, name: &str) -> Result<bool> {
        let _ = name;
        Ok(true)
    }
    /// Capture before reading description text for publication. Backends without
    /// local synchronization tracking return no token and do not acknowledge.
    fn description_publication_generation(&self) -> Result<Option<i64>> {
        Ok(None)
    }
    /// Acknowledge exact text and generation, without clearing a newer/ABA edit.
    fn acknowledge_branch_description(
        &self,
        name: &str,
        description: Option<&str>,
        generation: Option<i64>,
    ) -> Result<()> {
        let _ = (name, description, generation);
        Ok(())
    }
    fn rename_branch(&self, old_name: &str, new_name: &str) -> Result<()> {
        let _ = (old_name, new_name);
        Err(crate::OakError::Unsupported {
            backend: "default",
            op: "rename_branch",
        })
    }
    /// Remove a branch row and its head pointer from local storage. Commits
    /// authored on the branch are untouched — `commits.branch_name` is a soft
    /// label. Deleting a branch that doesn't exist is a no-op.
    fn delete_branch(&self, name: &str) -> Result<()> {
        let _ = name;
        Err(crate::OakError::Unsupported {
            backend: "default",
            op: "delete_branch",
        })
    }
    fn get_branch_head(&self, name: &str) -> Result<Option<Hash>>;
    fn set_branch_head(&self, name: &str, hash: &Hash) -> Result<()>;

    /// Atomically close a remotely-merged branch, create the fresh current
    /// branch, and point branch/HEAD metadata at `seed_head`.
    ///
    /// Default impl calls individual methods (not atomic across calls). SQLite
    /// overrides with a true single-transaction impl.
    fn reconcile_remote_merge_branch_state(
        &self,
        closed_branch: &str,
        new_branch: &Branch,
        seed_head: &Hash,
    ) -> Result<()> {
        self.update_branch_status(closed_branch, BranchStatus::Closed)?;
        self.store_branch(new_branch)?;
        self.set_branch_head(&new_branch.name, seed_head)?;
        self.set_head(seed_head)?;
        self.set_current_branch(&new_branch.name)
    }

    // Commit operations
    fn store_commit(&self, commit: &Commit) -> Result<()>;
    fn get_commit(&self, hash: &Hash) -> Result<Option<Commit>>;
    /// [`Repository::get_commit`] without the file changes: `files` is empty.
    fn get_commit_header(&self, hash: &Hash) -> Result<Option<Commit>> {
        Ok(self.get_commit(hash)?.map(|mut commit| {
            commit.files = Vec::new();
            commit
        }))
    }
    /// What `commit`'s recorded file changes say about `path`, reading at most
    /// `limit` of them.
    fn get_path_record(&self, commit: &Hash, path: &str, limit: usize) -> Result<PathRecord> {
        let files = self
            .get_commit(commit)?
            .map(|commit| commit.files)
            .unwrap_or_default();
        Ok(PathRecord::find(
            files.into_iter().map(|file| {
                (
                    file.path,
                    file.change_type,
                    file.old_path,
                    file.old_blob_hash,
                )
            }),
            path,
            limit,
        ))
    }
    /// Up to `limit` stored commits whose hash starts with `prefix`.
    fn commits_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<Hash>> {
        Ok(self
            .get_all_commits()?
            .into_iter()
            .map(|commit| commit.hash)
            .filter(|hash| hash.as_str().starts_with(prefix))
            .take(limit)
            .collect())
    }
    fn has_commit(&self, hash: &Hash) -> Result<bool>;
    fn get_commits_for_branch(&self, branch_name: &str) -> Result<Vec<Commit>>;
    fn get_commits_since(&self, branch_name: &str, since: Option<&Hash>) -> Result<Vec<Commit>>;
    fn get_all_commits(&self) -> Result<Vec<Commit>>;
    /// The hashes [`Self::get_all_commits`] reads, in the same order.
    fn get_all_commit_hashes(&self) -> Result<Vec<Hash>> {
        let commits = self.get_all_commits()?;
        Ok(commits.into_iter().map(|commit| commit.hash).collect())
    }

    /// Repair the commit row stored under `verified.hash` when its stored
    /// fields don't reproduce that hash. `store_commit` keeps the first row it
    /// sees, so a row written with a placeholder author and the client's
    /// clock (older `oak merge` binaries did this for the server's squash
    /// commit) would otherwise never self-verify.
    ///
    /// `verified` must itself reproduce its hash, and must carry the stored
    /// row's parents and manifest: only the metadata fields (branch name,
    /// author, message, timestamp) are rewritten, never graph edges, the
    /// snapshot or file rows. Returns whether a row changed; a missing row
    /// or one that already verifies is left alone.
    fn repair_commit_fields(&self, verified: &Commit) -> Result<bool> {
        let _ = verified;
        Err(crate::OakError::Unsupported {
            backend: "default",
            op: "repair_commit_fields",
        })
    }

    /// Fast negative check for "does any local commit claim this commit as its
    /// merge parent?" SQLite backs this with an index on
    /// `commits.merge_parent_hash`; the default implementation is only for
    /// backends without a native query path.
    fn merge_child_exists(&self, branch_head: &Hash) -> Result<bool> {
        Ok(self
            .get_all_commits()?
            .iter()
            .any(|c| c.merge_parent_hash.as_ref() == Some(branch_head)))
    }

    /// Number of commits authored directly on `branch_name` — rows whose
    /// `branch_name` column equals this branch. In Oak's branch-per-session
    /// model a feature branch is seeded at its parent's head with none of its
    /// own commits; each `oak commit` adds one, and a squash-merge moves you
    /// onto a fresh branch with zero again. So this count is exactly the
    /// branch's local work not yet merged into its parent. Purely local — it
    /// never consults the server. Defaults to counting
    /// [`Repository::get_commits_for_branch`]; backends override it with a
    /// cheaper `COUNT(*)`.
    fn count_commits_for_branch(&self, branch_name: &str) -> Result<usize> {
        Ok(self.get_commits_for_branch(branch_name)?.len())
    }

    /// [`Self::get_commit`] with `files` left empty. For display: such a
    /// commit can't be verified or stored again.
    fn get_commit_without_files(&self, hash: &Hash) -> Result<Option<Commit>> {
        Ok(self.get_commit(hash)?.map(|commit| Commit {
            files: Vec::new(),
            ..commit
        }))
    }

    /// How many files [`Self::get_commit`] would list.
    fn count_commit_files(&self, hash: &Hash) -> Result<usize> {
        Ok(self
            .get_commit(hash)?
            .map_or(0, |commit| commit.files.len()))
    }

    /// Whether a file [`Self::get_commit`] would list is, or was renamed from,
    /// one of `paths` or something under it.
    fn commit_lists_path(&self, hash: &Hash, paths: &[String]) -> Result<bool> {
        let at = |file: &str| {
            paths.iter().any(|path| {
                file.strip_prefix(path.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        };
        Ok(self.get_commit(hash)?.is_some_and(|commit| {
            commit
                .files
                .iter()
                .any(|file| at(&file.path) || file.old_path.as_deref().is_some_and(at))
        }))
    }

    /// [`Self::get_commit`] without the list of changed files, which is as
    /// long as the tree for a commit that adds everything.
    fn get_commit_links(&self, hash: &Hash) -> Result<Option<CommitLinks>> {
        Ok(self.get_commit(hash)?.map(|commit| CommitLinks {
            branch_name: commit.branch_name,
            parent_hash: commit.parent_hash,
            merge_parent_hash: commit.merge_parent_hash,
            manifest_hash: commit.manifest_hash,
        }))
    }

    /// [`Self::get_commits_for_branch`], as links: every commit made on the
    /// branch, oldest first.
    fn get_commit_links_for_branch(&self, branch_name: &str) -> Result<Vec<(Hash, CommitLinks)>> {
        let mut links = Vec::new();
        for commit in self.get_commits_for_branch(branch_name)? {
            if let Some(link) = self.get_commit_links(&commit.hash)? {
                links.push((commit.hash, link));
            }
        }
        Ok(links)
    }

    // Metadata operations
    fn get_metadata(&self, key: MetadataKey) -> Result<Option<String>>;
    fn set_metadata(&self, key: MetadataKey, value: &str) -> Result<()>;
    /// Write `value` only when `key` has no value yet; returns whether it was
    /// written. Backends that can should make this a single atomic statement
    /// so a concurrent writer's value is never overwritten.
    fn insert_metadata_if_absent(&self, key: MetadataKey, value: &str) -> Result<bool> {
        if self.get_metadata(key)?.is_some() {
            return Ok(false);
        }
        self.set_metadata(key, value)?;
        Ok(true)
    }

    // --- Working-tree stat cache ----------------------------------------------------
    //
    // Lets the CLI's working-dir scan skip re-reading + re-hashing files whose
    // `(mtime, size)` are unchanged since the last scan. Purely a local
    // working-tree optimization, so the default impls are no-ops: backends that
    // don't materialize a working tree (or haven't opted in) simply re-hash every
    // file as before. SQLite overrides these with a real `stat_cache` table.

    /// Load the entire stat cache as a `path -> entry` map.
    fn load_stat_cache(&self) -> Result<HashMap<String, StatCacheEntry>> {
        Ok(HashMap::new())
    }

    /// [`Self::load_stat_cache`] without the map: every row once.
    fn stat_cache_rows(&self) -> Result<StatCacheRows> {
        let mut rows = StatCacheRows::default();
        for (path, entry) in &self.load_stat_cache()? {
            rows.push(StatCacheRow {
                path,
                mtime_ns: entry.mtime_ns,
                ctime_ns: entry.ctime_ns,
                size: entry.size,
                blob_hash: entry.blob_hash.as_str(),
            });
        }
        Ok(rows)
    }

    /// Apply a batch of stat-cache changes: upsert `upserts` (path + entry) and
    /// delete the paths in `removed`. Implementations should run this as one
    /// transaction. An empty batch must be a no-op so an unchanged `oak status`
    /// performs zero writes. A file changed too recently for its times to be
    /// trusted is kept as [`StatCacheEntry::size_as_of`] says.
    fn update_stat_cache(
        &self,
        upserts: &[(String, StatCacheEntry)],
        removed: &[String],
    ) -> Result<()> {
        let _ = (upserts, removed);
        Ok(())
    }

    /// What the file system would stamp a file written now with, on the clock
    /// and in the ticks of the working tree's files (which on a network mount
    /// aren't this machine's). `None` when it can't be told.
    fn stat_cache_clock(&self) -> Option<i64> {
        None
    }

    // Chunk operations
    fn store_chunk(&self, hash: &Hash, content: &[u8]) -> Result<()>;
    fn get_chunk(&self, hash: &Hash) -> Result<Option<Vec<u8>>>;
    fn has_chunk(&self, hash: &Hash) -> Result<bool>;
    fn store_blob_chunks(&self, blob_hash: &Hash, chunks: &[ChunkInfo]) -> Result<()>;
    fn get_blob_chunks(&self, blob_hash: &Hash) -> Result<Option<Vec<ChunkInfo>>>;

    // --- Backend-aware "put" methods ------------------------------------------------
    //
    // These hash and store in one shot, returning the canonical hash assigned by the
    // backend. SQLite/Postgres backends compute BLAKE3 (matches their storage primary
    // key).
    //
    // Default impls preserve the existing two-step (Blob::new + store_blob) behavior
    // for backends that haven't overridden them — that means the input data is
    // BLAKE3-hashed even though it could be wasted work on backends that don't use
    // BLAKE3. Backends that care about that cost should override.

    /// Hash and store a blob's content. Returns the backend's canonical hash.
    fn put_blob(&self, content: Vec<u8>) -> Result<Hash> {
        let blob = Blob::new(content);
        let hash = blob.hash.clone();
        self.store_blob(&blob)?;
        Ok(hash)
    }

    /// [`Repository::put_blob`] of content read a piece at a time, for files
    /// that may not fit in memory.
    fn put_blob_reader(&self, reader: &mut dyn Read) -> Result<Hash> {
        let mut content = Vec::new();
        reader.read_to_end(&mut content)?;
        self.put_blob(content)
    }

    /// Hash and store many blobs, returning each source's canonical hash in
    /// input order. Each source's `read` is invoked exactly once, possibly on
    /// a worker thread, to obtain the bytes to store. Semantically identical
    /// to a [`Repository::put_blob`] loop (which is the default impl), but it lets
    /// a backend overlap producing one blob's content (e.g. reading a file)
    /// with hashing/encoding/storing another's instead of forcing
    /// all-produce-then-all-hash barriers — which is what makes a snapshot of
    /// a few large files fast.
    fn put_blob_sources(&self, sources: Vec<BlobSource>) -> Result<Vec<Hash>> {
        sources
            .into_iter()
            .map(|source| self.put_blob(source.read()?))
            .collect()
    }

    /// Build and store a manifest from the given entries. Returns the backend's
    /// canonical hash for the manifest.
    fn put_manifest(&self, entries: Vec<ManifestEntry>) -> Result<Hash> {
        let manifest = self.manifest_of(entries)?;
        let hash = manifest.hash.clone();
        self.store_manifest(&manifest)?;
        Ok(hash)
    }

    /// Build and store a commit. Returns the backend's canonical commit hash.
    #[allow(clippy::too_many_arguments)]
    fn put_commit(
        &self,
        branch_name: String,
        parent_hash: Option<Hash>,
        merge_parent_hash: Option<Hash>,
        manifest_hash: Hash,
        author: String,
        message: Option<String>,
        _timestamp: chrono::DateTime<chrono::Utc>,
        files: Vec<FileChange>,
    ) -> Result<Hash> {
        // Default impl uses `Commit::new` which stamps `Utc::now()` and includes it
        // in the BLAKE3 derivation — so the supplied `_timestamp` is dropped. That's
        // fine for SQLite's existing callers (they compute "now" themselves and don't
        // depend on bit-for-bit timestamp preservation). Backends that need to honor
        // the supplied timestamp (git) should override this method.
        let files = self.encode_changes(files)?;
        let commit = Commit::new(
            branch_name,
            parent_hash,
            merge_parent_hash,
            manifest_hash,
            author,
            message,
            files,
        )?;
        let hash = commit.hash.clone();
        self.store_commit(&commit)?;
        Ok(hash)
    }

    /// Build/store a manifest, create a commit for it, and advance the branch
    /// head plus legacy HEAD to that commit. Backends that can transactionally
    /// publish the whole transition should override this method.
    #[allow(clippy::too_many_arguments)]
    fn put_commit_and_advance_refs(
        &self,
        branch_name: String,
        parent_hash: Option<Hash>,
        merge_parent_hash: Option<Hash>,
        entries: Vec<ManifestEntry>,
        author: String,
        message: Option<String>,
        timestamp: chrono::DateTime<chrono::Utc>,
        files: Vec<FileChange>,
    ) -> Result<Hash> {
        let manifest_hash = self.put_manifest(entries)?;
        let commit_hash = self.put_commit(
            branch_name.clone(),
            parent_hash,
            merge_parent_hash,
            manifest_hash,
            author,
            message,
            timestamp,
            files,
        )?;
        self.set_branch_head(&branch_name, &commit_hash)?;
        self.set_head(&commit_hash)?;
        Ok(commit_hash)
    }

    /// [`Self::put_commit_and_advance_refs`] for a snapshot that already
    /// exists as trees — a tree-level merge's result — so the whole tree is
    /// never rebuilt from a flat entry list. `root` is the commit's root
    /// tree; `trees` are the ones not stored yet (every other tree under
    /// `root` must already be). Backends that can publish the whole
    /// transition in one transaction should override this method.
    #[allow(clippy::too_many_arguments)]
    fn put_tree_commit_and_advance_refs(
        &self,
        branch_name: String,
        parent_hash: Option<Hash>,
        merge_parent_hash: Option<Hash>,
        root: Hash,
        trees: &[Tree],
        author: String,
        message: Option<String>,
        timestamp: chrono::DateTime<chrono::Utc>,
        files: Vec<FileChange>,
    ) -> Result<Hash> {
        for tree in trees {
            self.store_tree(tree)?;
        }
        let commit_hash = self.put_commit(
            branch_name.clone(),
            parent_hash,
            merge_parent_hash,
            root,
            author,
            message,
            timestamp,
            files,
        )?;
        self.set_branch_head(&branch_name, &commit_hash)?;
        self.set_head(&commit_hash)?;
        Ok(commit_hash)
    }

    // Head operations (convenience methods)
    fn get_head(&self) -> Result<Option<Hash>> {
        self.get_metadata(MetadataKey::Head)
            .map(|opt| opt.map(Hash))
    }

    fn set_head(&self, hash: &Hash) -> Result<()> {
        self.set_metadata(MetadataKey::Head, hash.as_str())
    }

    /// Make `branch` (empty for a detached HEAD) the checked-out branch at
    /// `head`, storing it as `create` first when it is new. Backends that can
    /// should make this one transaction.
    fn move_checkout(
        &self,
        create: Option<&Branch>,
        branch: &str,
        head: Option<&Hash>,
    ) -> Result<()> {
        if let Some(create) = create {
            self.store_branch(create)?;
            if let Some(head) = head {
                self.set_branch_head(&create.name, head)?;
            }
        }
        if let Some(head) = head {
            self.set_head(head)?;
        }
        self.set_current_branch(branch)
    }

    // Remote operations
    fn get_remote_url(&self) -> Result<Option<String>> {
        self.get_metadata(MetadataKey::RemoteUrl)
    }

    // Current branch convenience.
    //
    // The detached-HEAD state is recorded by writing an empty string into the
    // CurrentBranch metadata (see `oak switch -d`). All
    // callers want to treat that the same as "no branch", so we collapse
    // `Some("")` to `None` here at the read boundary instead of forcing
    // every caller to remember the convention.
    fn get_current_branch_name(&self) -> Result<Option<String>> {
        Ok(self
            .get_metadata(MetadataKey::CurrentBranch)?
            .filter(|s| !s.is_empty()))
    }

    fn set_current_branch(&self, name: &str) -> Result<()> {
        self.set_metadata(MetadataKey::CurrentBranch, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_cache_rows_keep_every_row_apart() {
        let row = |path, blob_hash, size: i64| StatCacheRow {
            path,
            mtime_ns: size + 1,
            ctime_ns: -size,
            size,
            blob_hash,
        };
        let expected = [
            row("a", "1111", 1),
            row("dir/snowman \u{2603}", "\u{e9}", 2),
            row("no hash", "", 3),
            row("", "no path", i64::MAX - 1),
            row("a", "2222", 4),
        ];
        let mut rows = StatCacheRows::default();
        assert!(rows.is_empty() && rows.get(0).is_none());
        for row in expected {
            rows.push(row);
        }
        assert_eq!(rows.iter().collect::<Vec<_>>(), expected);
        assert_eq!(rows.len(), expected.len());
        assert_eq!(rows.get(3), Some(expected[3]));
        assert_eq!(rows.get(5), None);
        assert_eq!(expected[1].to_entry().blob_hash, Hash("\u{e9}".into()));
    }
}
