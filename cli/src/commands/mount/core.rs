//! Backend-neutral engine behind `oak mount`.
//!
//! `MountCore` owns everything that is *not* specific to a particular OS
//! virtualization API: the inode tree built from the manifest, the overlay
//! (uncommitted writes), lazy blob hydration (overlay → SQLite cache →
//! remote), and reconciliation with out-of-band `oak commit`s.
//!
//! Each platform backend is a thin adapter over this type:
//!   - Linux  → `fuse_fs.rs` (`impl fuser::Filesystem`)
//!   - macOS  → `fskit` (XPC server forwarding ops from the FSKit extension)
//!   - Windows→ `projfs_fs.rs`
//!
//! Methods return *neutral* shapes — [`NodeAttr`], [`DirEntry`], [`ReadSource`]
//! — and signal failures with raw `libc` errno values, which every backend can
//! map onto its own reply type. Nothing here references `fuser`, FSKit, or
//! ProjFS.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oak_core::{Blob, FileMode, Hash, IgnorePatterns, Manifest, OakError, Result, TreeEntryKind};
use oak_core::{Repository, SqliteRepository};
use tokio::runtime::Handle;

use super::shared_blobs::SharedBlobs;
use super::state::{self, DirtyEntry, MountConfig, OverlayMeta, XattrMap};

pub const ROOT_INODE: u64 = 1;

/// Max concurrent off-thread blob hydrations in the read path. Bounds remote
/// pressure during directory-wide read storms (one HTTP fetch per cache-missed
/// file) while staying wide enough to keep a backend's dispatch loop fed.
pub const MAX_CONCURRENT_FETCHES: usize = 8;

/// How long after a failed remote size lookup the mount stops asking the
/// remote for sizes. Short, so a transient failure (a dropped connection, one
/// 5xx) heals within the same session instead of poisoning it.
const REMOTE_SIZES_RETRY_AFTER: Duration = Duration::from_secs(5);

/// Longest extended-attribute name accepted (macOS `XATTR_MAXNAMELEN`).
const XATTR_MAX_NAME_LEN: usize = 127;
/// Largest extended-attribute value accepted. Every set rewrites
/// `xattrs.json`, so this keeps one large value (a resource fork, say) from
/// making every later set slow.
const XATTR_MAX_VALUE_LEN: usize = 1 << 20;

/// "No such attribute". macOS spells it `ENOATTR`; Linux has none and uses
/// `ENODATA`.
#[cfg(target_os = "macos")]
pub const ENOATTR: i32 = libc::ENOATTR;
#[cfg(not(target_os = "macos"))]
pub const ENOATTR: i32 = libc::ENODATA;

/// How [`MountCore::set_xattr`] treats an attribute that does or doesn't
/// already exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XattrPolicy {
    Always,
    /// Fail with `EEXIST` if it exists.
    Create,
    /// Fail with [`ENOATTR`] if it doesn't.
    Replace,
}

/// A cheap fingerprint of `overlay-meta.json` on disk. The mount server is a
/// long-running process, but `oak commit` / `oak status` / `oak push` each run
/// as *separate* processes that mutate the same mount state. After an
/// out-of-band `oak commit` clears the overlay and advances the virtual
/// branch, the server would otherwise keep serving the pre-commit base blobs
/// it captured at mount time. We detect that by stat-ing the overlay metadata
/// file before content reads and reconciling when this signature changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OverlaySig {
    exists: bool,
    len: u64,
    mtime_ns: u128,
}

/// Fingerprint `overlay-meta.json` (existence + length + mtime). A missing
/// file is the all-default signature, so the first write is detected too.
fn overlay_sig(state_dir: &Path) -> OverlaySig {
    match std::fs::metadata(state::overlay_meta_path(state_dir)) {
        Ok(m) => {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            OverlaySig {
                exists: true,
                len: m.len(),
                mtime_ns,
            }
        }
        Err(_) => OverlaySig::default(),
    }
}

/// What kind of entry an inode represents. Backend-neutral; each adapter maps
/// this onto its own file-type enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
    Symlink,
}

/// A backend-neutral stat result. Backends fill in uid/gid/blocks/etc. from
/// this plus their own conventions.
#[derive(Debug, Clone, Copy)]
pub struct NodeAttr {
    pub ino: u64,
    pub size: u64,
    pub kind: EntryKind,
    /// Unix permission bits (e.g. 0o644 / 0o755 / 0o777).
    pub perm: u16,
    pub mtime: SystemTime,
}

/// One directory entry returned by [`MountCore::readdir`]. The `.`/`..`
/// pseudo-entries are included at the front so backends don't have to
/// synthesize them.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub ino: u64,
    pub kind: EntryKind,
    pub name: OsString,
}

/// What kind of node a given inode represents (internal tree representation).
#[derive(Debug, Clone)]
enum NodeKind {
    Directory {
        /// Tree object backing this directory, if it comes from the mounted
        /// commit. Overlay-only directories have no base tree.
        base_tree: Option<Hash>,
        /// Whether direct children from `base_tree` have been materialized
        /// into `children`.
        loaded: bool,
    },
    /// A file backed (initially) by a manifest entry.
    File {
        /// Blob hash from the base manifest, or None for files created in
        /// the mount session.
        base_blob: Option<Hash>,
        /// Best-known size: from blob info if available, or from the dirty
        /// overlay file's metadata.
        size: u64,
        mode: FileMode,
    },
}

#[derive(Debug, Clone)]
struct Node {
    ino: u64,
    /// In-mount logical path (forward slashes, no leading `/`). The root
    /// directory has an empty path.
    path: String,
    kind: NodeKind,
    /// Children, by name. Only meaningful for directories.
    children: HashMap<OsString, u64>,
    /// Parent inode (root's parent is itself).
    parent: u64,
}

/// The clonable bundle a backend needs to hydrate a blob off its own dispatch
/// thread. Handed out by [`MountCore::fetch_ctx`].
#[derive(Clone)]
pub struct FetchCtx {
    pub cache: Arc<SqliteRepository>,
    pub remote: String,
    pub owner: String,
    pub repo: String,
    pub token: Option<String>,
    pub sem: Arc<tokio::sync::Semaphore>,
    /// The mount's cache-writer lock (see [`MountCore`]'s `cache_writer`).
    pub cache_writer: Arc<tokio::sync::Mutex<()>>,
    /// Blob content shared with other mounts of the repo (see
    /// [`MountCore`]'s `shared_blobs`).
    pub shared: Option<Arc<SharedBlobs>>,
    pub rt: Handle,
}

impl FetchCtx {
    /// Fetch `hash` into the local cache (if missing) and return its bytes.
    /// Bounds concurrency via the shared semaphore. Safe to call from a
    /// spawned task — holds no `&MountCore`.
    pub async fn hydrate(&self, hash: Hash) -> Result<Vec<u8>> {
        let _permit = self
            .sem
            .acquire()
            .await
            .map_err(|_| OakError::Server("fetch semaphore closed".into()))?;
        self.ensure_local(std::slice::from_ref(&hash)).await?;
        let blob = self
            .cache
            .get_blob(&hash)?
            .ok_or_else(|| OakError::Server(format!("blob {} unavailable after fetch", hash)))?;
        Ok(blob.content)
    }

    /// `ensure_blobs_local` under the cache-writer lock. Every mount-daemon
    /// write into the shared cache goes through here (or takes the lock
    /// itself), so a background directory prefetch can never interleave its
    /// bulk transaction with a foreground read's. Blobs another writer stored
    /// while we waited are skipped by `ensure_blobs_local`'s own presence check.
    pub async fn ensure_local(&self, hashes: &[Hash]) -> Result<()> {
        let _writer = self.cache_writer.lock().await;
        ensure_local_via(
            self.shared.as_deref(),
            self.cache.as_ref(),
            &self.remote,
            &self.owner,
            &self.repo,
            self.token.as_deref(),
            hashes,
        )
        .await
    }
}

/// Fetch `hashes` into `cache`, through the repo's shared blob store when the
/// mount has one so other mounts' fetches are reused.
async fn ensure_local_via(
    shared: Option<&SharedBlobs>,
    cache: &SqliteRepository,
    remote: &str,
    owner: &str,
    repo: &str,
    token: Option<&str>,
    hashes: &[Hash],
) -> Result<()> {
    match shared {
        Some(shared) => {
            shared
                .ensure_local(cache, remote, owner, repo, token, hashes)
                .await
        }
        None => {
            super::super::blob_fetch::ensure_blobs_local(cache, remote, owner, repo, token, hashes)
                .await
        }
    }
}

pub struct MountCore {
    /// Inode → Node, protected by a mutex so backend worker threads can mutate.
    inner: Arc<Mutex<Inner>>,
    /// Mount config (immutable for the session).
    cfg: MountConfig,
    /// Bearer token for the remote (looked up from credentials at mount time).
    token: Option<String>,
    /// Tokio runtime handle so we can call async fetch helpers from sync
    /// backend callbacks.
    rt: Handle,
    /// Overlay directory.
    overlay_dir: PathBuf,
    /// Mount state directory (where overlay-meta.json lives).
    state_dir: PathBuf,
    /// Local SQLite cache wrapped in Arc so we can hand it to async tasks.
    cache: Arc<SqliteRepository>,
    /// Sizes known at mount startup. A cold lazy mount may intentionally leave
    /// this empty to avoid fetching every blob's metadata before the mount is
    /// usable; in that case base files without cached metadata stat as size 0
    /// for the mount session.
    base_sizes: HashMap<String, u64>,
    /// Sizes fetched from the remote the first time a directory whose files
    /// had no local size was listed (see [`MountCore::prefetch_dir_sizes`]).
    fetched_sizes: Mutex<HashMap<String, u64>>,
    /// When the last remote size lookup failed. Within
    /// [`REMOTE_SIZES_RETRY_AFTER`] of it, an offline mount doesn't wait on
    /// the remote again for every new directory; after it, a transient
    /// failure stops mattering.
    remote_sizes_failed_at: Mutex<Option<Instant>>,
    /// The backoff after a failed size lookup; see `remote_sizes_failed_at`.
    remote_sizes_retry_after: Duration,
    /// Stable mtime for clean (un-dirtied) files and directories — the
    /// timestamp of the base commit we mounted. Returning a *fresh*
    /// `SystemTime::now()` on every getattr/lookup makes editors like vim
    /// think the file changed between open and write.
    base_mtime: SystemTime,
    /// Caps concurrent blob hydrations. Off-thread fetches keep a backend's
    /// dispatch loop responsive, but unbounded fan-out under a read storm
    /// would hit the remote with one request per file at once.
    fetch_sem: Arc<tokio::sync::Semaphore>,
    /// Serializes every write this daemon makes into `cache`. The cache is a
    /// single SQLite connection, and `ensure_blobs_local` wraps its writes in
    /// a bulk transaction that lives on that connection across many
    /// statements — it is single-writer only. Without this lock a readdir's
    /// background prefetch and a cold read's hydrate overlap: the second
    /// `BEGIN` fails ("cannot start a transaction within a transaction"), or
    /// one writer's rollback discards the other's chunks, and the read
    /// surfaces as a transient EIO.
    cache_writer: Arc<tokio::sync::Mutex<()>>,
    /// Blob content shared by every mount of this repo, so a file two mounts
    /// both read unmodified is fetched from the server once. `None` when the
    /// store can't be opened; fetches then go straight to the server.
    shared_blobs: Option<Arc<SharedBlobs>>,
    /// Repository ignore patterns (`.oakignore` / `.gitignore`), loaded once
    /// at mount time. Ignored paths — build output under a gitignored
    /// `target/`, `node_modules/`, etc. — are kept usable on-disk in the
    /// overlay so the filesystem works, but are never recorded as tracked
    /// dirty entries. Recording them would (a) leak them into `oak status` /
    /// `oak commit` and (b) — far worse — force a full `overlay-meta.json`
    /// rewrite on *every* write. A `cargo build` emits tens of thousands of
    /// files into `target/`; with each one re-serializing an ever-growing
    /// overlay manifest, the write path degrades to O(n²) and a single file
    /// create can take many seconds. Skipping ignored paths keeps those
    /// writes O(1).
    ignore: IgnorePatterns,
    /// Extended attributes set through the mount, by path, mirrored in
    /// `xattrs.json`. Without them the macOS kernel falls back to AppleDouble
    /// `._name` sidecar files, which would show up as new files. Kept apart
    /// from the overlay so they never count as changes or get committed.
    /// Lock order: never take `inner` while holding this.
    xattrs: Mutex<XattrMap>,
}

struct Inner {
    /// All inodes, keyed by ino. Inode 1 is the root.
    nodes: HashMap<u64, Node>,
    /// Next ino to allocate.
    next_ino: u64,
    /// Persistent overlay metadata (deletions, dirty entries, renames).
    overlay: OverlayMeta,
    /// Signature of `overlay-meta.json` as this server last wrote or observed
    /// it. A mismatch on the next content read means another process rewrote
    /// it (almost always an out-of-band `oak commit`), so we reconcile.
    last_overlay_sig: OverlaySig,
    /// Virtual-branch head the in-memory tree currently reflects.
    last_head: Option<Hash>,
}

/// Load the repository's ignore rules from the mounted tree. Prefers
/// `.oakignore`, falling back to `.gitignore` — mirroring
/// [`IgnorePatterns::new`], but sourcing the file from the committed blob
/// rather than the working tree (the daemon must not read its own FUSE mount).
/// The blob is hydrated on demand; if it can't be fetched or decoded we fall
/// back to empty patterns (ignore nothing) so the mount still functions — the
/// only cost is losing the build-output fast path until the next mount.
fn load_mount_ignore(
    manifest: &Manifest,
    cache: &SqliteRepository,
    cfg: &MountConfig,
    token: Option<&str>,
    shared: Option<&SharedBlobs>,
    rt: &Handle,
) -> IgnorePatterns {
    let mut ignore_blob: Option<Hash> = None;
    for path in [".oakignore", ".gitignore"] {
        if let Some(entry) = manifest.entries.iter().find(|e| e.path == path) {
            ignore_blob = Some(entry.blob_hash.clone());
            break;
        }
        match cache.resolve_path_in_tree(&manifest.hash, path) {
            Ok(Some(entry)) if entry.kind == TreeEntryKind::Blob => {
                ignore_blob = Some(entry.hash);
                break;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(?e, path, "mount: could not resolve ignore file");
                return IgnorePatterns::from_patterns("");
            }
        }
    }

    let Some(ignore_blob) = ignore_blob else {
        return IgnorePatterns::from_patterns("");
    };

    // Hydrate the ignore-file blob if it isn't already in the local cache.
    if cache.get_blob(&ignore_blob).ok().flatten().is_none() {
        // `new()` runs on whatever thread its caller is on. The mount `serve`
        // path constructs us from inside an async fn — i.e. on a tokio worker
        // thread — where `Handle::block_on` panics outright ("Cannot start a
        // runtime from within a runtime"). Setup code and tests, by contrast,
        // call us from a plain thread where `block_on` is fine. Drive this
        // one-off hydrate on a dedicated scratch thread instead: a freshly
        // spawned thread is never a runtime worker, so `block_on` is always
        // legal there regardless of who called `new()`.
        let fetch = std::thread::scope(|s| {
            s.spawn(|| {
                rt.block_on(ensure_local_via(
                    shared,
                    cache,
                    &cfg.remote_url,
                    &cfg.owner,
                    &cfg.repo,
                    token,
                    std::slice::from_ref(&ignore_blob),
                ))
            })
            .join()
            .expect("ignore-hydrate thread panicked")
        });
        if let Err(e) = fetch {
            tracing::warn!(?e, "mount: could not hydrate ignore file");
            return IgnorePatterns::from_patterns("");
        }
    }

    match cache
        .get_blob(&ignore_blob)
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b.content).ok())
    {
        Some(text) => IgnorePatterns::from_patterns(&text),
        None => IgnorePatterns::from_patterns(""),
    }
}

impl MountCore {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: MountConfig,
        cache: Arc<SqliteRepository>,
        manifest: &Manifest,
        sizes: &HashMap<String, u64>,
        token: Option<String>,
        rt: Handle,
        state_dir: PathBuf,
        base_mtime: SystemTime,
    ) -> Result<Self> {
        let overlay_dir = state::overlay_dir(&state_dir);
        std::fs::create_dir_all(&overlay_dir)?;
        let overlay = state::load_overlay_meta(&state_dir)?;

        let mut nodes = HashMap::new();
        nodes.insert(
            ROOT_INODE,
            Node {
                ino: ROOT_INODE,
                path: String::new(),
                kind: NodeKind::Directory {
                    base_tree: Some(manifest.hash.clone()),
                    loaded: false,
                },
                children: HashMap::new(),
                parent: ROOT_INODE,
            },
        );
        let mut next_ino = ROOT_INODE + 1;

        // Base-tree children are materialized lazily by `lookup`/`readdir`.
        // Overlay edits are bounded by local writes, so layering them eagerly
        // preserves active-session state without making startup O(repo files).
        for (old_path, new_path) in &overlay.renames {
            let Some(entry) = cache.resolve_path_in_tree(&manifest.hash, old_path)? else {
                continue;
            };
            if entry.kind != TreeEntryKind::Blob {
                continue;
            }
            let size = sizes.get(entry.hash.as_str()).copied().unwrap_or(0);
            insert_path(
                &mut nodes,
                &mut next_ino,
                new_path,
                NodeKind::File {
                    base_blob: Some(entry.hash),
                    size,
                    mode: entry.mode,
                },
            );
        }

        // Layer in dirty files: any path in the overlay that isn't already in
        // the tree (e.g. a file the user just created). For files that already
        // exist we update their size.
        for (path, dirty) in &overlay.dirty {
            let real_size = std::fs::metadata(overlay_dir.join(&dirty.overlay_file))
                .map(|m| m.len())
                .unwrap_or(0);
            let mode = match dirty.mode.as_str() {
                "executable" => FileMode::Executable,
                "symlink" => FileMode::Symlink,
                _ => FileMode::Regular,
            };
            if let Some(ino) = lookup_path(&nodes, path) {
                if let Some(node) = nodes.get_mut(&ino) {
                    if let NodeKind::File {
                        size: ref mut s,
                        mode: ref mut m,
                        ..
                    } = node.kind
                    {
                        *s = real_size;
                        *m = mode;
                    }
                }
            } else {
                let base_blob = cache
                    .resolve_path_in_tree(&manifest.hash, path)?
                    .and_then(|entry| (entry.kind == TreeEntryKind::Blob).then_some(entry.hash));
                insert_path(
                    &mut nodes,
                    &mut next_ino,
                    path,
                    NodeKind::File {
                        base_blob,
                        size: real_size,
                        mode,
                    },
                );
            }
        }

        // Record the state we're consistent with at mount time so a later
        // out-of-band commit is detectable.
        let last_overlay_sig = overlay_sig(&state_dir);
        let last_head = cache.get_branch_head(&cfg.virtual_branch).ok().flatten();
        let xattrs = state::load_xattrs(&state_dir);

        // Load the repo's ignore rules from the mounted manifest so the write
        // path can skip recording build output (see the `ignore` field).
        let shared_blobs = SharedBlobs::for_mount(&cfg);
        let ignore = load_mount_ignore(
            manifest,
            cache.as_ref(),
            &cfg,
            token.as_deref(),
            shared_blobs.as_deref(),
            &rt,
        );

        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                nodes,
                next_ino,
                overlay,
                last_overlay_sig,
                last_head,
            })),
            cfg,
            token,
            rt,
            overlay_dir,
            state_dir,
            cache,
            base_sizes: sizes.clone(),
            fetched_sizes: Mutex::new(HashMap::new()),
            remote_sizes_failed_at: Mutex::new(None),
            remote_sizes_retry_after: REMOTE_SIZES_RETRY_AFTER,
            base_mtime,
            fetch_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES)),
            cache_writer: Arc::new(tokio::sync::Mutex::new(())),
            shared_blobs,
            ignore,
            xattrs: Mutex::new(xattrs),
        })
    }

    /// Whether `path` should be recorded as a tracked dirty entry in the
    /// overlay (and trigger an `overlay-meta.json` rewrite). Ignored paths —
    /// OS metadata and anything matched by `.oakignore` / `.gitignore`, such
    /// as a gitignored `target/` directory — return `false`: their content
    /// still lives in the overlay on disk so reads/writes work within the
    /// session, but they are never recorded as changes. See the `ignore`
    /// field for why this matters for build-tool performance.
    fn is_overlay_tracked(&self, path: &str) -> bool {
        !self.ignore.is_path_or_ancestors_ignored(path)
    }

    /// A clonable fetch context for backends that hydrate blobs off-thread.
    pub fn fetch_ctx(&self) -> FetchCtx {
        FetchCtx {
            cache: self.cache.clone(),
            remote: self.cfg.remote_url.clone(),
            owner: self.cfg.owner.clone(),
            repo: self.cfg.repo.clone(),
            token: self.token.clone(),
            sem: self.fetch_sem.clone(),
            cache_writer: self.cache_writer.clone(),
            shared: self.shared_blobs.clone(),
            rt: self.rt.clone(),
        }
    }

    /// The mount's stable FS identifier (used in `mount` output / volume name).
    pub fn mount_id(&self) -> &str {
        &self.cfg.id
    }

    // ---- attribute / lookup ---------------------------------------------

    /// Build a neutral attr for a node.
    fn node_attr(&self, node: &Node, overlay: &OverlayMeta) -> NodeAttr {
        let mtime = self.mtime_for_node(node, overlay);
        match &node.kind {
            NodeKind::Directory { .. } => NodeAttr {
                ino: node.ino,
                size: 0,
                kind: EntryKind::Dir,
                perm: 0o755,
                mtime,
            },
            NodeKind::File { size, mode, .. } => NodeAttr {
                ino: node.ino,
                size: *size,
                kind: match mode {
                    FileMode::Symlink => EntryKind::Symlink,
                    _ => EntryKind::File,
                },
                perm: perm_for(*mode),
                mtime,
            },
        }
    }

    /// Pick the mtime to report for a node. Dirty files use their overlay
    /// file's actual mtime; everything else returns the head commit timestamp.
    fn mtime_for_node(&self, node: &Node, overlay: &OverlayMeta) -> SystemTime {
        if let NodeKind::File { .. } = &node.kind {
            let overlay_file = overlay
                .dirty
                .get(&node.path)
                .filter(|dirty| !dirty.in_place && !dirty.overlay_file.is_empty())
                .map(|dirty| dirty.overlay_file.clone())
                .unwrap_or_else(|| state::overlay_filename_for(&node.path));
            let overlay_path = self.overlay_dir.join(overlay_file);
            if let Ok(meta) = std::fs::metadata(&overlay_path) {
                if let Ok(t) = meta.modified() {
                    return t;
                }
            }
        }
        self.base_mtime
    }

    fn overlay_file_for_path(&self, path: &str) -> String {
        let inner = self.inner.lock().unwrap();
        inner
            .overlay
            .dirty
            .get(path)
            .filter(|dirty| !dirty.in_place && !dirty.overlay_file.is_empty())
            .map(|dirty| dirty.overlay_file.clone())
            .unwrap_or_else(|| state::overlay_filename_for(path))
    }

    fn overlay_path_for(&self, path: &str) -> PathBuf {
        self.overlay_dir.join(self.overlay_file_for_path(path))
    }

    /// `getattr`: attributes for an inode. `ENOENT` if it doesn't exist;
    /// `EIO` if it's a base file whose size can't be determined (see
    /// [`Self::resolve_file_size`]).
    pub fn attr(&self, ino: u64) -> std::result::Result<NodeAttr, i32> {
        self.resolve_file_size(ino)?;
        let inner = self.inner.lock().unwrap();
        inner
            .nodes
            .get(&ino)
            .map(|n| self.node_attr(n, &inner.overlay))
            .ok_or(libc::ENOENT)
    }

    /// Make sure a clean base file reports its real size. A file is inserted
    /// with a placeholder size of 0 when its directory loaded before the size
    /// was known (the batched lookup in [`Self::prefetch_dir_sizes`] failed or
    /// was backing off). Serving that 0 is silently wrong: most readers stop
    /// at EOF without ever issuing a read, so the file looks empty — a `grep`
    /// over a cold mount finds nothing and reports no error. Look the size up
    /// again, locally and then from the remote; if it's still unknown, fail
    /// the stat with `EIO` rather than lie.
    fn resolve_file_size(&self, ino: u64) -> std::result::Result<(), i32> {
        let (path, hash) = {
            let inner = self.inner.lock().unwrap();
            let Some(node) = inner.nodes.get(&ino) else {
                return Ok(());
            };
            match &node.kind {
                NodeKind::File {
                    base_blob: Some(hash),
                    size: 0,
                    ..
                } if !inner.overlay.dirty.contains_key(&node.path) => {
                    (node.path.clone(), hash.clone())
                }
                _ => return Ok(()),
            }
        };
        // An overlay file (an ignored path written this session) owns the
        // size, and the empty blob's 0 is real.
        if hash == Blob::empty_hash() || self.overlay_path_for(&path).exists() {
            return Ok(());
        }
        let size = match self.base_blob_size(&hash) {
            Some(size) => size,
            None => {
                self.fetch_remote_sizes(vec![hash.as_str().to_string()]);
                self.base_blob_size(&hash).ok_or_else(|| {
                    tracing::warn!(%hash, path, "mount: file size unknown; failing stat");
                    libc::EIO
                })?
            }
        };
        let mut inner = self.inner.lock().unwrap();
        if let Some(Node {
            kind:
                NodeKind::File {
                    base_blob: Some(current),
                    size: current_size,
                    ..
                },
            ..
        }) = inner.nodes.get_mut(&ino)
        {
            // Only fill the placeholder: a write that landed meanwhile owns
            // the size now.
            if *current == hash && *current_size == 0 {
                *current_size = size;
            }
        }
        Ok(())
    }

    /// Look up `hashes`' sizes on the remote, recording them in
    /// `fetched_sizes`. A failure starts the [`REMOTE_SIZES_RETRY_AFTER`]
    /// backoff, during which this returns without asking. Runs without the
    /// inode lock, so other operations proceed during the round trip.
    fn fetch_remote_sizes(&self, hashes: Vec<String>) {
        let backing_off = self
            .remote_sizes_failed_at
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < self.remote_sizes_retry_after);
        if backing_off || hashes.is_empty() {
            return;
        }
        // Drive the request from a scratch thread so `block_on` never runs on
        // a runtime worker, whoever calls us (see `load_mount_ignore`). The
        // lookup persists chunk refs into the cache, so it takes the
        // cache-writer lock like every other cache write.
        let fetched = std::thread::scope(|s| {
            s.spawn(|| {
                self.rt.block_on(async {
                    let _writer = self.cache_writer.lock().await;
                    super::remote::fetch_blob_sizes(
                        &self.cache,
                        &self.cfg.remote_url,
                        &self.cfg.owner,
                        &self.cfg.repo,
                        &hashes,
                        self.token.as_deref(),
                    )
                    .await
                })
            })
            .join()
        });
        match fetched {
            Ok(Ok(sizes)) => {
                self.fetched_sizes.lock().unwrap().extend(sizes);
                *self.remote_sizes_failed_at.lock().unwrap() = None;
            }
            Ok(Err(e)) => {
                tracing::warn!(?e, count = hashes.len(), "mount: couldn't fetch blob sizes");
                *self.remote_sizes_failed_at.lock().unwrap() = Some(Instant::now());
            }
            Err(_) => tracing::warn!("mount: blob-size fetch thread panicked"),
        }
    }

    /// Size a directory's base files before its children are first
    /// materialized: any file with no size in the startup map or the local
    /// cache gets one, from a single batched `blobs/info` request for the
    /// whole directory. This replaces sizing every blob in the repo before
    /// the mount serves anything — each directory pays for its own files the
    /// first time it's listed or looked into. If the lookup fails, the files
    /// get a placeholder size that [`Self::resolve_file_size`] replaces (or
    /// refuses to serve) when each one is stat'd.
    fn prefetch_dir_sizes(&self, ino: u64) {
        let base_tree = {
            let inner = self.inner.lock().unwrap();
            match inner.nodes.get(&ino).map(|n| &n.kind) {
                Some(NodeKind::Directory {
                    base_tree: Some(tree),
                    loaded: false,
                }) => tree.clone(),
                _ => return,
            }
        };
        let Ok(Some(tree)) = self.cache.get_tree(&base_tree) else {
            return;
        };
        let mut seen = HashSet::new();
        let missing: Vec<String> = tree
            .entries
            .iter()
            .filter(|e| e.kind == TreeEntryKind::Blob && seen.insert(e.hash.as_str()))
            .filter(|e| self.base_blob_size(&e.hash).is_none())
            .map(|e| e.hash.as_str().to_string())
            .collect();
        self.fetch_remote_sizes(missing);
    }

    fn ensure_dir_loaded(&self, inner: &mut Inner, ino: u64) -> std::result::Result<(), i32> {
        let (base_tree, parent_path) = {
            let node = inner.nodes.get(&ino).ok_or(libc::ENOENT)?;
            match &node.kind {
                NodeKind::Directory { base_tree, loaded } => {
                    if *loaded {
                        return Ok(());
                    }
                    (base_tree.clone(), node.path.clone())
                }
                NodeKind::File { .. } => return Err(libc::ENOTDIR),
            }
        };

        let Some(base_tree) = base_tree else {
            if let Some(Node {
                kind: NodeKind::Directory { loaded, .. },
                ..
            }) = inner.nodes.get_mut(&ino)
            {
                *loaded = true;
            }
            return Ok(());
        };

        let tree = self
            .cache
            .get_tree(&base_tree)
            .map_err(|e| {
                tracing::warn!(?e, %base_tree, "mount: failed to load tree");
                libc::EIO
            })?
            .ok_or_else(|| {
                tracing::warn!(%base_tree, "mount: tree missing from cache");
                libc::EIO
            })?;

        let deleted: HashSet<&str> = inner.overlay.deletions.iter().map(String::as_str).collect();
        for entry in tree.entries {
            let original_path = join_path(&parent_path, &entry.name);
            if deleted.contains(original_path.as_str())
                || inner.overlay.renames.contains_key(&original_path)
            {
                continue;
            }
            match entry.kind {
                TreeEntryKind::Tree => {
                    insert_child(
                        &mut inner.nodes,
                        &mut inner.next_ino,
                        ino,
                        OsString::from(&entry.name),
                        original_path,
                        NodeKind::Directory {
                            base_tree: Some(entry.hash),
                            loaded: false,
                        },
                    );
                }
                TreeEntryKind::Blob => {
                    let size = self.base_blob_size(&entry.hash).unwrap_or(0);
                    insert_child(
                        &mut inner.nodes,
                        &mut inner.next_ino,
                        ino,
                        OsString::from(&entry.name),
                        original_path,
                        NodeKind::File {
                            base_blob: Some(entry.hash),
                            size,
                            mode: entry.mode,
                        },
                    );
                }
            }
        }
        if let Some(Node {
            kind: NodeKind::Directory { loaded, .. },
            ..
        }) = inner.nodes.get_mut(&ino)
        {
            *loaded = true;
        }
        Ok(())
    }

    /// `lookup`: resolve `(parent, name)` to a child's attributes. Errors like
    /// [`Self::attr`]; a missing parent or child is `ENOENT`.
    pub fn lookup(&self, parent: u64, name: &OsStr) -> std::result::Result<NodeAttr, i32> {
        self.prefetch_dir_sizes(parent);
        let child_ino = {
            let mut inner = self.inner.lock().unwrap();
            self.ensure_dir_loaded(&mut inner, parent)
                .map_err(|_| libc::ENOENT)?;
            let parent_node = inner.nodes.get(&parent).ok_or(libc::ENOENT)?;
            *parent_node.children.get(name).ok_or(libc::ENOENT)?
        };
        self.attr(child_ino)
    }

    /// `readdir`: directory contents including `.` and `..`. Errors with
    /// `ENOENT`/`ENOTDIR`.
    pub fn readdir(&self, ino: u64) -> std::result::Result<Vec<DirEntry>, i32> {
        self.prefetch_dir_sizes(ino);
        let mut inner = self.inner.lock().unwrap();
        self.ensure_dir_loaded(&mut inner, ino)?;
        let node = inner.nodes.get(&ino).ok_or(libc::ENOENT)?;
        if !matches!(node.kind, NodeKind::Directory { .. }) {
            return Err(libc::ENOTDIR);
        }
        let mut entries: Vec<DirEntry> = Vec::with_capacity(2 + node.children.len());
        entries.push(DirEntry {
            ino: node.ino,
            kind: EntryKind::Dir,
            name: OsString::from("."),
        });
        entries.push(DirEntry {
            ino: node.parent,
            kind: EntryKind::Dir,
            name: OsString::from(".."),
        });
        for (name, &child_ino) in &node.children {
            let kind = match inner.nodes.get(&child_ino).map(|n| &n.kind) {
                Some(NodeKind::Directory { .. }) => EntryKind::Dir,
                Some(NodeKind::File {
                    mode: FileMode::Symlink,
                    ..
                }) => EntryKind::Symlink,
                _ => EntryKind::File,
            };
            entries.push(DirEntry {
                ino: child_ino,
                kind,
                name: name.clone(),
            });
        }
        Ok(entries)
    }

    // ---- read ------------------------------------------------------------

    /// Read the full content for an inode (overlay → cache → remote, the last
    /// one blocking via the runtime handle). Returns None for directories.
    pub fn read_full(&self, ino: u64) -> std::io::Result<Option<Vec<u8>>> {
        let (path, base_blob) = {
            let inner = self.inner.lock().unwrap();
            let node = inner
                .nodes
                .get(&ino)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
            match &node.kind {
                NodeKind::Directory { .. } => return Ok(None),
                NodeKind::File { base_blob, .. } => (node.path.clone(), base_blob.clone()),
            }
        };

        // 1. Overlay
        let overlay_path = self.overlay_path_for(&path);
        if overlay_path.exists() {
            return std::fs::read(&overlay_path).map(Some);
        }

        // 2. Cache → 3. Remote
        let Some(blob_hash) = base_blob else {
            return Ok(Some(Vec::new()));
        };
        let blob = self.fetch_blob(&blob_hash).map_err(io_err)?;
        Ok(Some(blob))
    }

    /// Synchronously fetch a blob from the cache, falling back to the remote
    /// (blocking on the runtime handle).
    fn fetch_blob(&self, hash: &Hash) -> Result<Vec<u8>> {
        if let Some(blob) = self.cache.get_blob(hash)? {
            return Ok(blob.content);
        }
        let ctx = self.fetch_ctx();
        let h = hash.clone();
        self.rt.block_on(async move { ctx.hydrate(h).await })
    }

    /// Resolve where a read should get its bytes WITHOUT touching the network.
    /// Overlay and cache hits return `Ready`; a cache miss with a base blob
    /// returns `Fetch(hash)` for the caller to hydrate off its dispatch
    /// thread (see [`FetchCtx::hydrate`]).
    pub fn read_source(&self, ino: u64) -> std::io::Result<ReadSource> {
        let (path, base_blob) = {
            let inner = self.inner.lock().unwrap();
            let node = inner
                .nodes
                .get(&ino)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
            match &node.kind {
                NodeKind::Directory { .. } => return Ok(ReadSource::Dir),
                NodeKind::File { base_blob, .. } => (node.path.clone(), base_blob.clone()),
            }
        };

        // 1. Overlay (writes made this session).
        let overlay_path = self.overlay_path_for(&path);
        if overlay_path.exists() {
            return std::fs::read(&overlay_path).map(ReadSource::Ready);
        }

        // No base blob and no overlay → empty new file.
        let Some(blob_hash) = base_blob else {
            return Ok(ReadSource::Ready(Vec::new()));
        };

        // 2. Local cache hit → ready immediately, no network.
        if let Some(blob) = self.cache.get_blob(&blob_hash).map_err(io_err)? {
            return Ok(ReadSource::Ready(blob.content));
        }

        // 3. Cache miss → must hit the remote; defer to an off-thread fetch.
        Ok(ReadSource::Fetch(blob_hash))
    }

    /// Fire-and-forget background prefetch of every uncached file blob directly
    /// under `ino`. A `readdir` is a strong signal the caller is about to
    /// `stat`/open those files (editors and Finder do exactly this), so we
    /// batch-hydrate the whole directory in one round-trip instead of paying a
    /// separate cold fetch per file. The subsequent reads then hit the local
    /// cache. Best-effort: errors are logged, never surfaced.
    pub fn prefetch_dir_children(&self, ino: u64) {
        self.prefetch_dir_sizes(ino);
        let hashes: Vec<Hash> = {
            let mut inner = self.inner.lock().unwrap();
            if self.ensure_dir_loaded(&mut inner, ino).is_err() {
                return;
            }
            let Some(node) = inner.nodes.get(&ino) else {
                return;
            };
            if !matches!(node.kind, NodeKind::Directory { .. }) {
                return;
            }
            node.children
                .values()
                .filter_map(|child_ino| inner.nodes.get(child_ino))
                .filter_map(|child| match &child.kind {
                    NodeKind::File {
                        base_blob: Some(h), ..
                    } => Some(h.clone()),
                    _ => None,
                })
                .collect()
        };
        // Skip blobs already present locally — no point dispatching a fetch.
        let missing: Vec<Hash> = hashes
            .into_iter()
            .filter(|h| !self.cache.has_blob(h).unwrap_or(false))
            .collect();
        if missing.is_empty() {
            return;
        }
        let ctx = self.fetch_ctx();
        self.rt.spawn(async move {
            if let Err(e) = ctx.ensure_local(&missing).await {
                tracing::debug!(?e, ino, "fskit: directory prefetch failed");
            }
        });
    }

    // ---- write / create / mutate ----------------------------------------

    /// Materialize a file into the overlay if it isn't already there. The
    /// file's current content is copied first so writes behave like opening
    /// an existing file. Returns the overlay path.
    pub fn materialize_to_overlay(&self, ino: u64) -> std::io::Result<PathBuf> {
        let path = {
            let inner = self.inner.lock().unwrap();
            let node = inner
                .nodes
                .get(&ino)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
            node.path.clone()
        };
        let overlay_name = self.overlay_file_for_path(&path);
        let overlay_path = self.overlay_dir.join(&overlay_name);
        if !overlay_path.exists() {
            let content = self.read_full(ino)?.unwrap_or_default();
            std::fs::create_dir_all(&self.overlay_dir)?;
            std::fs::write(&overlay_path, &content)?;
        }
        let mode = {
            let inner = self.inner.lock().unwrap();
            match inner.nodes.get(&ino).map(|n| n.kind.clone()) {
                Some(NodeKind::File { mode, .. }) => mode,
                _ => FileMode::Regular,
            }
        };
        // The overlay file on disk is enough for reads/writes within this
        // session (see `read_source`); recording OS metadata or ignored build
        // output in the tracked set would leak it into status / commit and
        // force a full overlay-meta rewrite on every write, so we skip that
        // here (see `is_overlay_tracked`).
        if self.is_overlay_tracked(&path) {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.overlay.dirty.insert(
                    path.clone(),
                    DirtyEntry {
                        overlay_file: overlay_name,
                        mode: mode_str(mode).into(),
                        in_place: false,
                    },
                );
            }
            self.persist_overlay().map_err(io_err)?;
        }
        Ok(overlay_path)
    }

    /// `write`: apply `data` at `offset`, materializing the file first.
    /// Returns the number of bytes written.
    pub fn write(&self, ino: u64, offset: i64, data: &[u8]) -> std::result::Result<u32, i32> {
        let overlay_path = self.materialize_to_overlay(ino).map_err(errno_of)?;
        let result: std::io::Result<u32> = (|| {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&overlay_path)?;
            f.seek(SeekFrom::Start(offset.max(0) as u64))?;
            f.write_all(data)?;
            f.flush()?;
            let new_size = std::fs::metadata(&overlay_path)?.len();
            let mut inner = self.inner.lock().unwrap();
            if let Some(node) = inner.nodes.get_mut(&ino) {
                if let NodeKind::File { size, .. } = &mut node.kind {
                    *size = new_size;
                }
            }
            Ok(data.len() as u32)
        })();
        result.map_err(|e| {
            tracing::warn!(?e, ino, "mount write failed");
            libc::EIO
        })
    }

    /// `create`: make a new empty file under `parent`. `exec` sets the
    /// executable mode bit. Returns the new file's attributes.
    pub fn create(
        &self,
        parent: u64,
        name: &OsStr,
        exec: bool,
    ) -> std::result::Result<NodeAttr, i32> {
        let file_mode = if exec {
            FileMode::Executable
        } else {
            FileMode::Regular
        };
        self.create_node(parent, name, file_mode, b"")
    }

    /// `symlink`: make a new symlink under `parent` pointing at `target`.
    /// Oak stores a symlink as a file whose content is the target path, so
    /// this is a [`create`](Self::create) in symlink mode with the target as
    /// the overlay content — `oak commit` lands it like any other new file.
    pub fn symlink(
        &self,
        parent: u64,
        name: &OsStr,
        target: &[u8],
    ) -> std::result::Result<NodeAttr, i32> {
        if target.is_empty() {
            return Err(libc::ENOENT);
        }
        self.create_node(parent, name, FileMode::Symlink, target)
    }

    fn create_node(
        &self,
        parent: u64,
        name: &OsStr,
        file_mode: FileMode,
        content: &[u8],
    ) -> std::result::Result<NodeAttr, i32> {
        let name_str = name.to_str().ok_or(libc::EINVAL)?.to_string();

        let new_path = {
            let mut inner = self.inner.lock().unwrap();
            self.ensure_dir_loaded(&mut inner, parent)?;
            let parent_node = inner.nodes.get(&parent).ok_or(libc::ENOENT)?;
            if !matches!(parent_node.kind, NodeKind::Directory { .. }) {
                return Err(libc::ENOTDIR);
            }
            if parent_node.children.contains_key(name) {
                return Err(libc::EEXIST);
            }
            if parent_node.path.is_empty() {
                name_str.clone()
            } else {
                format!("{}/{}", parent_node.path, name_str)
            }
        };

        // Allocate the inode and write its overlay file (empty for a new
        // regular file, the target path for a symlink).
        let overlay_name = state::overlay_filename_for(&new_path);
        let overlay_path = self.overlay_dir.join(&overlay_name);
        if let Err(e) = std::fs::write(&overlay_path, content) {
            tracing::warn!(?e, "create: write overlay");
            return Err(libc::EIO);
        }

        let new_ino = {
            let mut inner = self.inner.lock().unwrap();
            let ino = inner.next_ino;
            inner.next_ino += 1;
            inner.nodes.insert(
                ino,
                Node {
                    ino,
                    path: new_path.clone(),
                    kind: NodeKind::File {
                        base_blob: None,
                        size: content.len() as u64,
                        mode: file_mode,
                    },
                    children: HashMap::new(),
                    parent,
                },
            );
            if let Some(p) = inner.nodes.get_mut(&parent) {
                p.children.insert(name.to_owned(), ino);
            }
            // If this path was previously deleted, undelete it.
            inner.overlay.deletions.retain(|d| d != &new_path);
            // OS metadata (.fseventsd/*, .DS_Store, …) and ignored build
            // output (a gitignored `target/`, `node_modules/`, …) stay usable
            // via their on-disk overlay file but are never recorded as a
            // tracked change (see `is_overlay_tracked`).
            if self.is_overlay_tracked(&new_path) {
                inner.overlay.dirty.insert(
                    new_path.clone(),
                    DirtyEntry {
                        overlay_file: overlay_name,
                        mode: mode_str(file_mode).into(),
                        in_place: false,
                    },
                );
            }
            ino
        };
        if self.is_overlay_tracked(&new_path) {
            if let Err(e) = self.persist_overlay() {
                tracing::warn!(?e, "create: persist overlay-meta");
            }
        }

        let inner = self.inner.lock().unwrap();
        Ok(inner
            .nodes
            .get(&new_ino)
            .map(|n| self.node_attr(n, &inner.overlay))
            .unwrap_or(NodeAttr {
                ino: new_ino,
                size: content.len() as u64,
                kind: if file_mode == FileMode::Symlink {
                    EntryKind::Symlink
                } else {
                    EntryKind::File
                },
                perm: perm_for(file_mode),
                mtime: self.base_mtime,
            }))
    }

    /// `mkdir`: create an (in-memory only) directory under `parent`.
    /// Directories aren't first-class in the manifest — they appear implicitly
    /// when files inside them are committed — so this records nothing in the
    /// overlay.
    pub fn mkdir(&self, parent: u64, name: &OsStr) -> std::result::Result<NodeAttr, i32> {
        let mut inner = self.inner.lock().unwrap();
        self.ensure_dir_loaded(&mut inner, parent)?;
        let parent_node = inner.nodes.get(&parent).ok_or(libc::ENOENT)?;
        if !matches!(parent_node.kind, NodeKind::Directory { .. }) {
            return Err(libc::ENOTDIR);
        }
        if parent_node.children.contains_key(name) {
            return Err(libc::EEXIST);
        }
        let new_path = if parent_node.path.is_empty() {
            name.to_string_lossy().into_owned()
        } else {
            format!("{}/{}", parent_node.path, name.to_string_lossy())
        };
        let ino = inner.next_ino;
        inner.next_ino += 1;
        inner.nodes.insert(
            ino,
            Node {
                ino,
                path: new_path,
                kind: NodeKind::Directory {
                    base_tree: None,
                    loaded: true,
                },
                children: HashMap::new(),
                parent,
            },
        );
        if let Some(p) = inner.nodes.get_mut(&parent) {
            p.children.insert(name.to_owned(), ino);
        }
        Ok(NodeAttr {
            ino,
            size: 0,
            kind: EntryKind::Dir,
            perm: 0o755,
            mtime: self.base_mtime,
        })
    }

    /// `unlink`: remove a file. Records a deletion if the file came from the
    /// base manifest; drops the dirty overlay otherwise.
    pub fn unlink(&self, parent: u64, name: &OsStr) -> std::result::Result<(), i32> {
        let (path, removed_overlay_file) = {
            let mut inner = self.inner.lock().unwrap();
            self.ensure_dir_loaded(&mut inner, parent)?;
            let parent_node = inner.nodes.get(&parent).ok_or(libc::ENOENT)?;
            let &child_ino = parent_node.children.get(name).ok_or(libc::ENOENT)?;
            let child = inner.nodes.get(&child_ino).cloned().ok_or(libc::ENOENT)?;
            if matches!(child.kind, NodeKind::Directory { .. }) {
                return Err(libc::EISDIR);
            }

            if let Some(p) = inner.nodes.get_mut(&parent) {
                p.children.remove(name);
            }
            inner.nodes.remove(&child_ino);

            let dirty = inner.overlay.dirty.remove(&child.path);
            self.record_removal(&mut inner, &child, dirty.is_some());
            let removed_overlay_file = dirty
                .filter(|dirty| !dirty.in_place && !dirty.overlay_file.is_empty())
                .map(|dirty| dirty.overlay_file);
            (child.path, removed_overlay_file)
        };
        let overlay_path = self
            .overlay_dir
            .join(removed_overlay_file.unwrap_or_else(|| state::overlay_filename_for(&path)));
        if overlay_path.exists() {
            let _ = std::fs::remove_file(&overlay_path);
        }
        self.drop_xattrs(&path);
        self.persist_overlay().map_err(|e| {
            tracing::warn!(?e, "unlink: persist overlay-meta");
            libc::EIO
        })
    }

    /// `rmdir`: remove an empty directory.
    pub fn rmdir(&self, parent: u64, name: &OsStr) -> std::result::Result<(), i32> {
        let mut inner = self.inner.lock().unwrap();
        self.ensure_dir_loaded(&mut inner, parent)?;
        let parent_node = inner.nodes.get(&parent).ok_or(libc::ENOENT)?;
        let &child_ino = parent_node.children.get(name).ok_or(libc::ENOENT)?;
        self.ensure_dir_loaded(&mut inner, child_ino)?;
        let child = inner.nodes.get(&child_ino).ok_or(libc::ENOENT)?;
        if !matches!(child.kind, NodeKind::Directory { .. }) {
            return Err(libc::ENOTDIR);
        }
        if !child.children.is_empty() {
            return Err(libc::ENOTEMPTY);
        }
        let path = child.path.clone();
        inner.nodes.remove(&child_ino);
        if let Some(p) = inner.nodes.get_mut(&parent) {
            p.children.remove(name);
        }
        drop(inner);
        self.drop_xattrs(&path);
        Ok(())
    }

    /// `rename`: move `(parent, name)` to `(newparent, newname)`, updating the
    /// overlay's dirty/rename bookkeeping. A directory takes everything under
    /// it along: the overlay tracks files by full path, so each one moves
    /// individually.
    pub fn rename(
        &self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
    ) -> std::result::Result<(), i32> {
        let moves = {
            let mut inner = self.inner.lock().unwrap();
            self.ensure_dir_loaded(&mut inner, parent)?;
            self.ensure_dir_loaded(&mut inner, newparent)?;
            let parent_node = inner.nodes.get(&parent).ok_or(libc::ENOENT)?;
            let &child_ino = parent_node.children.get(name).ok_or(libc::ENOENT)?;
            let new_parent_node = inner.nodes.get(&newparent).ok_or(libc::ENOENT)?;
            let replaced_ino = new_parent_node.children.get(newname).copied();
            if replaced_ino == Some(child_ino) {
                return Ok(());
            }
            let new_path = join_path(&new_parent_node.path, &newname.to_string_lossy());

            // Nothing below changes until the content has moved, so a failure
            // up to here leaves the tree intact.
            let mut moves = self.plan_moves(&mut inner, child_ino, new_path)?;
            self.move_overlay_files(&inner, &mut moves)?;

            if let Some(replaced) = replaced_ino.and_then(|ino| inner.nodes.remove(&ino)) {
                let was_dirty = inner.overlay.dirty.remove(&replaced.path).is_some();
                if matches!(replaced.kind, NodeKind::File { .. }) {
                    self.record_removal(&mut inner, &replaced, was_dirty);
                }
            }

            if let Some(p) = inner.nodes.get_mut(&parent) {
                p.children.remove(name);
            }
            if let Some(np) = inner.nodes.get_mut(&newparent) {
                np.children.insert(newname.to_owned(), child_ino);
            }
            if let Some(node) = inner.nodes.get_mut(&child_ino) {
                node.parent = newparent;
            }

            let origins: HashMap<String, String> = inner
                .overlay
                .renames
                .iter()
                .map(|(from, to)| (to.clone(), from.clone()))
                .collect();
            for node_move in &moves {
                let Some(node) = inner.nodes.get_mut(&node_move.ino) else {
                    continue;
                };
                node.path = node_move.new_path.clone();
                let kind = node.kind.clone();
                if matches!(kind, NodeKind::File { .. }) {
                    let origin = origins.get(&node_move.old_path).cloned();
                    self.record_file_move(&mut inner, node_move, &kind, origin);
                }
            }
            moves
        };
        for node_move in &moves {
            self.move_xattrs(&node_move.old_path, &node_move.new_path);
        }
        self.persist_overlay().map_err(|e| {
            tracing::warn!(?e, "rename: persist overlay-meta");
            libc::EIO
        })?;
        tracing::debug!(
            old_path = %moves[0].old_path,
            new_path = %moves[0].new_path,
            ino = moves[0].ino,
            "rename"
        );
        Ok(())
    }

    /// Every node that changes path when `ino` moves to `new_path`: the node
    /// itself first, then everything under it. Loads unread directories on the
    /// way, since a base file nobody has listed yet moves too.
    fn plan_moves(
        &self,
        inner: &mut Inner,
        ino: u64,
        new_path: String,
    ) -> std::result::Result<Vec<NodeMove>, i32> {
        let old_path = inner.nodes.get(&ino).ok_or(libc::ENOENT)?.path.clone();
        let mut moves = vec![NodeMove {
            ino,
            old_path,
            new_path,
            overlay_moved: false,
        }];
        let mut next = 0;
        while next < moves.len() {
            let (ino, new_parent) = (moves[next].ino, moves[next].new_path.clone());
            next += 1;
            let node = inner.nodes.get(&ino).ok_or(libc::ENOENT)?;
            if matches!(node.kind, NodeKind::File { .. }) {
                continue;
            }
            self.ensure_dir_loaded(inner, ino)?;
            let node = inner.nodes.get(&ino).ok_or(libc::ENOENT)?;
            for (name, child_ino) in &node.children {
                let child = inner.nodes.get(child_ino).ok_or(libc::ENOENT)?;
                moves.push(NodeMove {
                    ino: *child_ino,
                    old_path: child.path.clone(),
                    new_path: join_path(&new_parent, &name.to_string_lossy()),
                    overlay_moved: false,
                });
            }
        }
        Ok(moves)
    }

    /// Move each file's overlay content to its new name, undoing the moves
    /// made so far if one fails. An ignored file has an overlay file but no
    /// dirty entry (see `is_overlay_tracked`), so the dirty entry can't decide
    /// whether there's a file to move: reads go by the new path and would miss
    /// one left under the old name.
    fn move_overlay_files(
        &self,
        inner: &Inner,
        moves: &mut [NodeMove],
    ) -> std::result::Result<(), i32> {
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        for node_move in moves {
            let is_file = matches!(
                inner.nodes.get(&node_move.ino).map(|n| &n.kind),
                Some(NodeKind::File { .. })
            );
            let dirty = inner.overlay.dirty.get(&node_move.old_path);
            if !is_file || dirty.is_some_and(|de| de.in_place) {
                continue;
            }
            let from =
                self.overlay_dir
                    .join(dirty.filter(|de| !de.overlay_file.is_empty()).map_or_else(
                        || state::overlay_filename_for(&node_move.old_path),
                        |de| de.overlay_file.clone(),
                    ));
            let to = self
                .overlay_dir
                .join(state::overlay_filename_for(&node_move.new_path));
            match std::fs::rename(&from, &to) {
                Ok(()) => {
                    node_move.overlay_moved = true;
                    moved.push((from, to));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(?e, "rename: move overlay file");
                    for (from, to) in moved.iter().rev() {
                        let _ = std::fs::rename(to, from);
                    }
                    return Err(libc::EIO);
                }
            }
        }
        Ok(())
    }

    /// Update the overlay for a file that moved. `origin` is the base path it
    /// was already renamed from, if any.
    fn record_file_move(
        &self,
        inner: &mut Inner,
        node_move: &NodeMove,
        kind: &NodeKind,
        origin: Option<String>,
    ) {
        let NodeMove {
            old_path,
            new_path,
            overlay_moved,
            ..
        } = node_move;
        let &NodeKind::File {
            ref base_blob,
            mode,
            ..
        } = kind
        else {
            return;
        };

        // Whatever is left at the destination would shadow this file's base
        // content.
        if !overlay_moved {
            let stale = self.overlay_dir.join(state::overlay_filename_for(new_path));
            let _ = std::fs::remove_file(stale);
        }

        let dirty = inner.overlay.dirty.remove(old_path);
        let has_base = base_blob.is_some();
        if dirty.is_some() && self.hides_base_file(inner, old_path, has_base, origin.is_some()) {
            record_deletion(&mut inner.overlay, old_path);
        }
        if has_base {
            let from = origin.unwrap_or_else(|| old_path.clone());
            if &from == new_path {
                inner.overlay.renames.remove(&from);
                inner.overlay.deletions.retain(|d| d != new_path);
            } else {
                inner.overlay.renames.insert(from, new_path.clone());
            }
        }

        let new_overlay = state::overlay_filename_for(new_path);
        let entry = match dirty {
            Some(de) => Some(DirtyEntry {
                overlay_file: if de.in_place {
                    de.overlay_file
                } else {
                    new_overlay
                },
                mode: de.mode,
                in_place: de.in_place,
            }),
            // Ignored content renamed onto a tracked path is now a change to
            // that path, like an atomic save from a temp file.
            None if *overlay_moved && self.is_overlay_tracked(new_path) => Some(DirtyEntry {
                overlay_file: new_overlay,
                mode: mode_str(mode).into(),
                in_place: false,
            }),
            None => None,
        };
        if let Some(entry) = entry {
            inner.overlay.dirty.insert(new_path.clone(), entry);
            inner.overlay.deletions.retain(|d| d != new_path);
        }
    }

    /// Record that the file `node` is gone, so a commit drops every base file
    /// it stood for: the one it was renamed from, and any under its own path.
    fn record_removal(&self, inner: &mut Inner, node: &Node, was_dirty: bool) {
        let has_base = matches!(
            node.kind,
            NodeKind::File {
                base_blob: Some(_),
                ..
            }
        );
        let origin = inner
            .overlay
            .renames
            .iter()
            .find(|(_, to)| **to == node.path)
            .map(|(from, _)| from.clone());
        let renamed = origin.is_some();
        let delete_path = (has_base && !renamed)
            || (was_dirty && self.hides_base_file(inner, &node.path, has_base, renamed));
        if let Some(origin) = origin {
            inner.overlay.renames.remove(&origin);
            record_deletion(&mut inner.overlay, &origin);
        }
        if delete_path {
            record_deletion(&mut inner.overlay, &node.path);
        }
    }

    /// Whether a dirty file at `path` sits on top of a base file it didn't
    /// come from, as after an atomic save. The node's `base_blob` can't say:
    /// it describes the file that moved in, not what's committed at `path`.
    fn hides_base_file(&self, inner: &Inner, path: &str, has_base: bool, renamed: bool) -> bool {
        (!has_base || renamed)
            && self.base_has_file(inner, path).unwrap_or_else(|e| {
                tracing::warn!(?e, path, "mount: could not resolve base path");
                false
            })
    }

    /// Whether the head commit has a file at `path`. Resolved from the head
    /// rather than the root node, whose tree goes stale after a commit (see
    /// [`Self::reconcile_locked`]).
    fn base_has_file(&self, inner: &Inner, path: &str) -> Result<bool> {
        let Some(head) = &inner.last_head else {
            return Ok(false);
        };
        let Some(commit) = self.cache.get_commit(head)? else {
            return Ok(false);
        };
        let entry = self
            .cache
            .resolve_path_in_tree(&commit.manifest_hash, path)?;
        Ok(entry.is_some_and(|entry| entry.kind == TreeEntryKind::Blob))
    }

    /// `setattr(size=)`: truncate (or extend) a file to `new_size`. Returns the
    /// updated attributes. Other setattr fields (mode/uid/times) are read-only
    /// in this filesystem and ignored by callers.
    pub fn truncate(&self, ino: u64, new_size: u64) -> std::result::Result<NodeAttr, i32> {
        let overlay_path = self.materialize_to_overlay(ino).map_err(errno_of)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&overlay_path)
            .and_then(|f| f.set_len(new_size))
            .map_err(|e| {
                tracing::warn!(?e, "setattr: truncate failed");
                libc::EIO
            })?;
        let mut inner = self.inner.lock().unwrap();
        if let Some(node) = inner.nodes.get_mut(&ino) {
            if let NodeKind::File { size, .. } = &mut node.kind {
                *size = new_size;
            }
        }
        inner
            .nodes
            .get(&ino)
            .map(|n| self.node_attr(n, &inner.overlay))
            .ok_or(libc::ENOENT)
    }

    // ---- extended attributes --------------------------------------------

    /// The in-mount path of `ino`, which is what xattrs are keyed by (inode
    /// numbers don't survive a daemon restart).
    fn xattr_key(&self, ino: u64) -> std::result::Result<String, i32> {
        let inner = self.inner.lock().unwrap();
        inner
            .nodes
            .get(&ino)
            .map(|n| n.path.clone())
            .ok_or(libc::ENOENT)
    }

    /// `getxattr`: one attribute's value, or [`ENOATTR`].
    pub fn get_xattr(&self, ino: u64, name: &str) -> std::result::Result<Vec<u8>, i32> {
        let key = self.xattr_key(ino)?;
        let xattrs = self.xattrs.lock().unwrap();
        xattrs
            .get(&key)
            .and_then(|attrs| attrs.get(name))
            .cloned()
            .ok_or(ENOATTR)
    }

    /// `listxattr`: the names set on `ino`, sorted.
    pub fn list_xattrs(&self, ino: u64) -> std::result::Result<Vec<String>, i32> {
        let key = self.xattr_key(ino)?;
        let xattrs = self.xattrs.lock().unwrap();
        Ok(xattrs
            .get(&key)
            .map(|attrs| attrs.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// `setxattr`: store `value` under `name` on `ino`, honoring `policy`.
    pub fn set_xattr(
        &self,
        ino: u64,
        name: &str,
        value: &[u8],
        policy: XattrPolicy,
    ) -> std::result::Result<(), i32> {
        if name.is_empty() {
            return Err(libc::EINVAL);
        }
        if name.len() > XATTR_MAX_NAME_LEN {
            return Err(libc::ENAMETOOLONG);
        }
        if value.len() > XATTR_MAX_VALUE_LEN {
            return Err(libc::E2BIG);
        }
        let key = self.xattr_key(ino)?;
        let mut xattrs = self.xattrs.lock().unwrap();
        let exists = xattrs.get(&key).is_some_and(|a| a.contains_key(name));
        match policy {
            XattrPolicy::Create if exists => return Err(libc::EEXIST),
            XattrPolicy::Replace if !exists => return Err(ENOATTR),
            _ => {}
        }
        xattrs
            .entry(key)
            .or_default()
            .insert(name.to_string(), value.to_vec());
        self.save_xattrs_locked(&xattrs)
    }

    /// `removexattr`: delete `name` from `ino`, or [`ENOATTR`].
    pub fn remove_xattr(&self, ino: u64, name: &str) -> std::result::Result<(), i32> {
        let key = self.xattr_key(ino)?;
        let mut xattrs = self.xattrs.lock().unwrap();
        let attrs = xattrs.get_mut(&key).ok_or(ENOATTR)?;
        attrs.remove(name).ok_or(ENOATTR)?;
        if attrs.is_empty() {
            xattrs.remove(&key);
        }
        self.save_xattrs_locked(&xattrs)
    }

    /// Forget the xattrs of a removed path. Best-effort, like the removal's
    /// own overlay cleanup.
    fn drop_xattrs(&self, path: &str) {
        let mut xattrs = self.xattrs.lock().unwrap();
        if xattrs.remove(path).is_some() {
            let _ = self.save_xattrs_locked(&xattrs);
        }
    }

    /// Carry a renamed path's xattrs to its new path. Whatever the
    /// destination had is gone with the file the rename replaced.
    fn move_xattrs(&self, old_path: &str, new_path: &str) {
        let mut xattrs = self.xattrs.lock().unwrap();
        let moved = xattrs.remove(old_path);
        let replaced = xattrs.remove(new_path);
        if let Some(attrs) = moved {
            xattrs.insert(new_path.to_string(), attrs);
        } else if replaced.is_none() {
            return;
        }
        let _ = self.save_xattrs_locked(&xattrs);
    }

    fn save_xattrs_locked(&self, xattrs: &XattrMap) -> std::result::Result<(), i32> {
        state::save_xattrs(&self.state_dir, xattrs).map_err(|e| {
            tracing::warn!(?e, "mount: persist xattrs");
            libc::EIO
        })
    }

    // ---- overlay persistence / reconciliation ---------------------------

    pub fn persist_overlay(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        // Cross-process lock shared with `oak commit`'s overlay clear, so the
        // two writes can't interleave (the daemon overwriting a fresh clear
        // would resurrect just-committed entries as phantom dirty files).
        let _lock = state::lock_overlay_meta(&self.state_dir)?;
        // Untracked churn (a Vim swap file, build output) leaves the overlay
        // unchanged, and a durable rewrite costs several `F_FULLFSYNC`s. Keep
        // `last_overlay_sig` as is when skipping: an out-of-band writer that
        // left the same bytes may still need reconciling.
        if !state::overlay_meta_is_current(&self.state_dir, &inner.overlay)? {
            state::save_overlay_meta(&self.state_dir, &inner.overlay)?;
            inner.last_overlay_sig = overlay_sig(&self.state_dir);
        }
        Ok(())
    }

    /// Cheaply detect, and reconcile with, an out-of-band change to the mount
    /// state — usually `oak commit` running in another process. When the
    /// on-disk overlay signature is unchanged this does a single `stat` and
    /// returns. Backends should call this at the start of read-side ops.
    pub fn reconcile_if_external_change(&self) {
        let sig = overlay_sig(&self.state_dir);
        let mut inner = self.inner.lock().unwrap();
        if inner.last_overlay_sig == sig {
            return;
        }
        if let Err(e) = self.reconcile_locked(&mut inner) {
            tracing::warn!(?e, "mount: reconcile after external overlay change failed");
        }
        inner.last_overlay_sig = sig;
    }

    /// Rebuild in-memory base blobs/sizes from the current virtual-branch head
    /// manifest. Called with `inner` already locked.
    fn reconcile_locked(&self, inner: &mut Inner) -> Result<()> {
        inner.overlay = state::load_overlay_meta(&self.state_dir)?;

        let head = self.cache.get_branch_head(&self.cfg.virtual_branch)?;
        if head == inner.last_head {
            return Ok(());
        }
        let Some(head) = head else {
            return Ok(());
        };
        let commit = self
            .cache
            .get_commit(&head)?
            .ok_or_else(|| OakError::Server("reconcile: head commit missing".into()))?;
        let manifest = self
            .cache
            .get_manifest(&commit.manifest_hash)?
            .ok_or_else(|| OakError::Server("reconcile: head manifest missing".into()))?;

        let renames = inner.overlay.renames.clone();
        let deleted: HashSet<String> = inner.overlay.deletions.iter().cloned().collect();
        let dirty: HashSet<String> = inner.overlay.dirty.keys().cloned().collect();

        let mut want: HashMap<String, (Hash, FileMode)> = HashMap::new();
        for entry in &manifest.entries {
            if deleted.contains(&entry.path) {
                continue;
            }
            let display = renames
                .get(&entry.path)
                .cloned()
                .unwrap_or_else(|| entry.path.clone());
            want.insert(display, (entry.blob_hash.clone(), entry.mode));
        }

        for (path, (blob, mode)) in &want {
            if dirty.contains(path) {
                continue;
            }
            match lookup_path(&inner.nodes, path) {
                Some(ino) => {
                    let unchanged = matches!(
                        inner.nodes.get(&ino).map(|n| &n.kind),
                        Some(NodeKind::File { base_blob, .. }) if base_blob.as_ref() == Some(blob)
                    );
                    if unchanged {
                        continue;
                    }
                    let size = self.base_blob_size(blob).unwrap_or(0);
                    if let Some(NodeKind::File {
                        base_blob,
                        size: s,
                        mode: m,
                    }) = inner.nodes.get_mut(&ino).map(|n| &mut n.kind)
                    {
                        *base_blob = Some(blob.clone());
                        *s = size;
                        *m = *mode;
                    }
                }
                None => {
                    let size = self.base_blob_size(blob).unwrap_or(0);
                    let kind = NodeKind::File {
                        base_blob: Some(blob.clone()),
                        size,
                        mode: *mode,
                    };
                    insert_path(&mut inner.nodes, &mut inner.next_ino, path, kind);
                }
            }
        }

        let stale: Vec<u64> = inner
            .nodes
            .iter()
            .filter(|(&ino, node)| {
                ino != ROOT_INODE
                    && matches!(node.kind, NodeKind::File { .. })
                    && !want.contains_key(&node.path)
                    && !dirty.contains(&node.path)
            })
            .map(|(&ino, _)| ino)
            .collect();
        for ino in stale {
            remove_node(&mut inner.nodes, ino);
        }

        inner.last_head = Some(head);
        Ok(())
    }

    /// Size for a committed base blob when serving attributes. Prefer the
    /// startup size map, then sizes fetched per directory
    /// ([`Self::prefetch_dir_sizes`]), then the local cache — the startup map
    /// is empty on a lazy mount. `blob_size` reads the chunk-length index (or
    /// the blob record) and returns `None` only on a genuine cache miss, so a
    /// wide-directory listing degrades to a cheap indexed probe per file
    /// rather than the old hard `size 0`.
    fn base_blob_size(&self, hash: &Hash) -> Option<u64> {
        if let Some(size) = self.base_sizes.get(hash.as_str()) {
            return Some(*size);
        }
        if let Some(size) = self.fetched_sizes.lock().unwrap().get(hash.as_str()) {
            return Some(*size);
        }
        self.blob_size(hash)
    }

    /// Best-effort size of a (locally-cached) blob without loading its full
    /// content: sum the chunk lengths, falling back to the blob record.
    fn blob_size(&self, hash: &Hash) -> Option<u64> {
        if let Ok(Some(chunks)) = self.cache.get_blob_chunks(hash) {
            if !chunks.is_empty() {
                return Some(chunks.iter().map(|c| c.length as u64).sum());
            }
        }
        self.cache.get_blob_size(hash).ok().flatten()
    }
}

/// One node changing path during a [`MountCore::rename`].
struct NodeMove {
    ino: u64,
    old_path: String,
    new_path: String,
    /// Whether an overlay file moved with it.
    overlay_moved: bool,
}

/// Where a `read` gets its bytes. Resolved without the network; only `Fetch`
/// needs the remote, hydrated off the dispatch thread via [`FetchCtx`].
pub enum ReadSource {
    /// The inode is a directory (read should return EISDIR).
    Dir,
    /// Content available locally (overlay hit, cache hit, or empty new file).
    Ready(Vec<u8>),
    /// Cache miss with a base blob — fetch this hash from the remote.
    Fetch(Hash),
}

/// Slice `[offset, offset + size)` out of `content`, clamped to its length.
/// Shared by backends that answer reads with a byte range.
pub fn slice_range(content: &[u8], offset: i64, size: u32) -> &[u8] {
    let start = offset.max(0) as usize;
    if start >= content.len() {
        return &[];
    }
    let end = (start + size as usize).min(content.len());
    &content[start..end]
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn insert_child(
    nodes: &mut HashMap<u64, Node>,
    next_ino: &mut u64,
    parent_ino: u64,
    name: OsString,
    path: String,
    kind: NodeKind,
) -> u64 {
    if let Some(existing) = nodes
        .get(&parent_ino)
        .and_then(|parent| parent.children.get(&name))
        .copied()
    {
        if let Some(node) = nodes.get_mut(&existing) {
            match (&mut node.kind, kind) {
                (
                    NodeKind::Directory { base_tree, loaded },
                    NodeKind::Directory {
                        base_tree: new_base,
                        ..
                    },
                ) => {
                    if new_base.is_some() && *base_tree != new_base {
                        *base_tree = new_base;
                        *loaded = false;
                    }
                }
                (
                    NodeKind::File {
                        base_blob, mode, ..
                    },
                    NodeKind::File {
                        base_blob: new_base,
                        mode: new_mode,
                        ..
                    },
                ) => {
                    if base_blob.is_none() {
                        *base_blob = new_base;
                    }
                    *mode = new_mode;
                }
                _ => {}
            }
        }
        return existing;
    }

    let ino = *next_ino;
    *next_ino += 1;
    nodes.insert(
        ino,
        Node {
            ino,
            path,
            kind,
            children: HashMap::new(),
            parent: parent_ino,
        },
    );
    if let Some(parent) = nodes.get_mut(&parent_ino) {
        parent.children.insert(name, ino);
    }
    ino
}

/// Walk the tree, creating directory nodes as needed, and place a file or
/// directory at the given relative path.
fn insert_path(nodes: &mut HashMap<u64, Node>, next_ino: &mut u64, path: &str, kind: NodeKind) {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return;
    }
    let mut parent_ino = ROOT_INODE;
    for (i, part) in parts.iter().enumerate() {
        let is_last = i + 1 == parts.len();
        let name = OsString::from(*part);

        if let Some(&child_ino) = nodes.get(&parent_ino).and_then(|n| n.children.get(&name)) {
            if is_last {
                return; // already present
            }
            parent_ino = child_ino;
            continue;
        }

        let ino = *next_ino;
        *next_ino += 1;

        let child_path = if is_last {
            path.to_string()
        } else {
            parts[..=i].join("/")
        };
        let child_kind = if is_last {
            kind.clone()
        } else {
            NodeKind::Directory {
                base_tree: None,
                loaded: true,
            }
        };

        nodes.insert(
            ino,
            Node {
                ino,
                path: child_path,
                kind: child_kind,
                children: HashMap::new(),
                parent: parent_ino,
            },
        );
        if let Some(parent) = nodes.get_mut(&parent_ino) {
            parent.children.insert(name, ino);
        }
        parent_ino = ino;
    }
}

fn lookup_path(nodes: &HashMap<u64, Node>, path: &str) -> Option<u64> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut cur = ROOT_INODE;
    for part in parts {
        let name = OsString::from(part);
        let next = nodes.get(&cur)?.children.get(&name).copied()?;
        cur = next;
    }
    Some(cur)
}

/// Detach a file node from its parent and drop it from the inode table.
fn remove_node(nodes: &mut HashMap<u64, Node>, ino: u64) {
    let Some((parent, name)) = nodes.get(&ino).map(|n| {
        let leaf = n.path.rsplit('/').next().unwrap_or(n.path.as_str());
        (n.parent, OsString::from(leaf))
    }) else {
        return;
    };
    if let Some(p) = nodes.get_mut(&parent) {
        p.children.remove(&name);
    }
    nodes.remove(&ino);
}

fn record_deletion(overlay: &mut OverlayMeta, path: &str) {
    if !overlay.deletions.iter().any(|d| d == path) {
        overlay.deletions.push(path.to_string());
    }
}

fn perm_for(mode: FileMode) -> u16 {
    match mode {
        FileMode::Executable => 0o755,
        FileMode::Symlink => 0o777,
        FileMode::Regular => 0o644,
    }
}

fn mode_str(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Executable => "executable",
        FileMode::Symlink => "symlink",
        FileMode::Regular => "regular",
    }
}

fn io_err(e: OakError) -> std::io::Error {
    // Keep permission-withheld content distinguishable through the io::Error
    // seam so it can surface as EACCES instead of a generic I/O fault.
    if matches!(e, OakError::RestrictedContent(_)) {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string())
    } else {
        std::io::Error::other(e.to_string())
    }
}

/// Map an `io::Error` to a libc errno, defaulting to EIO.
fn errno_of(e: std::io::Error) -> i32 {
    if let Some(errno) = e.raw_os_error() {
        return errno;
    }
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => libc::EACCES,
        _ => libc::EIO,
    }
}

/// Errno for a failed blob hydration: content the server withheld under
/// path-based permissions reads as "permission denied" (the file IS
/// restricted — ask an org admin for access), everything else as an I/O
/// fault. Backends log the full error alongside this.
pub fn hydrate_errno(e: &OakError) -> i32 {
    match e {
        OakError::RestrictedContent(_) => libc::EACCES,
        _ => libc::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> (HashMap<u64, Node>, u64) {
        let mut nodes = HashMap::new();
        nodes.insert(
            ROOT_INODE,
            Node {
                ino: ROOT_INODE,
                path: String::new(),
                kind: NodeKind::Directory {
                    base_tree: None,
                    loaded: true,
                },
                children: HashMap::new(),
                parent: ROOT_INODE,
            },
        );
        (nodes, ROOT_INODE + 1)
    }

    fn file_kind() -> NodeKind {
        NodeKind::File {
            base_blob: Some(Hash("h".into())),
            size: 0,
            mode: FileMode::Regular,
        }
    }

    #[test]
    fn insert_path_creates_intermediate_dirs() {
        let (mut nodes, mut next_ino) = fresh();
        insert_path(&mut nodes, &mut next_ino, "src/utils/io.rs", file_kind());

        assert_eq!(nodes.len(), 4);

        let src_ino = lookup_path(&nodes, "src").expect("src dir");
        let utils_ino = lookup_path(&nodes, "src/utils").expect("utils dir");
        let leaf_ino = lookup_path(&nodes, "src/utils/io.rs").expect("file");

        assert!(matches!(nodes[&src_ino].kind, NodeKind::Directory { .. }));
        assert!(matches!(nodes[&utils_ino].kind, NodeKind::Directory { .. }));
        assert!(matches!(nodes[&leaf_ino].kind, NodeKind::File { .. }));

        assert_eq!(nodes[&utils_ino].parent, src_ino);
        assert_eq!(nodes[&leaf_ino].parent, utils_ino);
    }

    #[test]
    fn insert_path_reuses_existing_dirs() {
        let (mut nodes, mut next_ino) = fresh();
        insert_path(&mut nodes, &mut next_ino, "src/a.rs", file_kind());
        insert_path(&mut nodes, &mut next_ino, "src/b.rs", file_kind());

        let src_ino = lookup_path(&nodes, "src").expect("one src dir");
        let src = &nodes[&src_ino];
        assert_eq!(src.children.len(), 2);
        assert!(src.children.contains_key(std::ffi::OsStr::new("a.rs")));
        assert!(src.children.contains_key(std::ffi::OsStr::new("b.rs")));
    }

    #[test]
    fn insert_path_idempotent_on_duplicate() {
        let (mut nodes, mut next_ino) = fresh();
        insert_path(&mut nodes, &mut next_ino, "src/a.rs", file_kind());
        let count = nodes.len();
        insert_path(&mut nodes, &mut next_ino, "src/a.rs", file_kind());
        assert_eq!(nodes.len(), count, "duplicate insert is a no-op");
    }

    #[test]
    fn insert_path_handles_top_level_file() {
        let (mut nodes, mut next_ino) = fresh();
        insert_path(&mut nodes, &mut next_ino, "README.md", file_kind());
        assert_eq!(nodes.len(), 2);
        let leaf = lookup_path(&nodes, "README.md").expect("top-level file");
        assert_eq!(nodes[&leaf].parent, ROOT_INODE);
    }

    #[test]
    fn lookup_path_missing_returns_none() {
        let (nodes, _) = fresh();
        assert_eq!(lookup_path(&nodes, "does/not/exist"), None);
    }

    #[test]
    fn slice_range_clamps() {
        assert_eq!(slice_range(b"hello", 0, 3), b"hel");
        assert_eq!(slice_range(b"hello", 3, 10), b"lo");
        assert_eq!(slice_range(b"hello", 10, 3), b"");
        assert_eq!(slice_range(b"hello", -1, 2), b"he");
    }

    use oak_core::{Blob, FileChange, ManifestEntry};
    use tempfile::TempDir;

    /// Build a `MountCore` over a temp SQLite cache whose virtual branch `vb`
    /// has a single commit containing `files`.
    fn build_core(
        files: &[(&str, &[u8])],
    ) -> (
        MountCore,
        Arc<SqliteRepository>,
        tokio::runtime::Runtime,
        TempDir,
    ) {
        build_core_with_size_map(files, true)
    }

    fn build_core_with_size_map(
        files: &[(&str, &[u8])],
        include_sizes: bool,
    ) -> (
        MountCore,
        Arc<SqliteRepository>,
        tokio::runtime::Runtime,
        TempDir,
    ) {
        build_core_with_options(files, include_sizes, false)
    }

    fn build_core_with_options(
        files: &[(&str, &[u8])],
        include_sizes: bool,
        root_only_manifest: bool,
    ) -> (
        MountCore,
        Arc<SqliteRepository>,
        tokio::runtime::Runtime,
        TempDir,
    ) {
        let dir = TempDir::new().unwrap();
        let state_dir = dir.path().to_path_buf();
        let cache = Arc::new(SqliteRepository::open(&state_dir.join("cache.db")).unwrap());

        let manifest = store_commit(&cache, None, files);
        cache.set_branch_head("vb", &head_of(&cache)).unwrap();

        let cfg = MountConfig {
            id: "testid".into(),
            mount_point: state_dir.join("mnt"),
            remote_url: "https://example.invalid".into(),
            owner: "o".into(),
            repo: "r".into(),
            base_branch: "main".into(),
            base_commit: head_of(&cache).as_str().to_string(),
            virtual_branch: "vb".into(),
            mounted_branch: None,
            view: None,
        };
        let mut sizes = HashMap::new();
        if include_sizes {
            for e in &manifest.entries {
                let b = cache.get_blob(&e.blob_hash).unwrap().unwrap();
                sizes.insert(e.blob_hash.as_str().to_string(), b.size);
            }
        }
        let mount_manifest = if root_only_manifest {
            Manifest {
                hash: manifest.hash.clone(),
                entries: Vec::new(),
            }
        } else {
            manifest
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let core = MountCore::new(
            cfg,
            cache.clone(),
            &mount_manifest,
            &sizes,
            None,
            rt.handle().clone(),
            state_dir,
            SystemTime::now(),
        )
        .unwrap();
        (core, cache, rt, dir)
    }

    fn head_of(cache: &SqliteRepository) -> Hash {
        cache.get_branch_head("vb").unwrap().unwrap()
    }

    fn store_commit(
        cache: &SqliteRepository,
        parent: Option<Hash>,
        files: &[(&str, &[u8])],
    ) -> Manifest {
        let mut entries = Vec::new();
        for (path, content) in files {
            let blob = Blob::new(content.to_vec());
            cache.store_blob(&blob).unwrap();
            entries.push(ManifestEntry {
                path: (*path).to_string(),
                blob_hash: blob.hash.clone(),
                mode: FileMode::Regular,
            });
        }
        let manifest = Manifest::new(entries);
        let mh = cache.put_manifest(manifest.entries.clone()).unwrap();
        let no_files: Vec<FileChange> = Vec::new();
        let head = cache
            .put_commit(
                "vb".into(),
                parent,
                None,
                mh,
                "tester".into(),
                None,
                chrono::Utc::now(),
                no_files,
            )
            .unwrap();
        cache.set_branch_head("vb", &head).unwrap();
        manifest
    }

    /// Simulate an out-of-band `oak commit`: advance `vb` to a new manifest and
    /// clear the on-disk overlay metadata, exactly as the real commit path does.
    fn external_commit(cache: &SqliteRepository, state_dir: &Path, files: &[(&str, &[u8])]) {
        let parent = cache.get_branch_head("vb").unwrap();
        store_commit(cache, parent, files);
        state::save_overlay_meta(state_dir, &OverlayMeta::default()).unwrap();
    }

    fn ino_of(core: &MountCore, path: &str) -> Option<u64> {
        if path.is_empty() {
            return Some(ROOT_INODE);
        }
        let mut cur = ROOT_INODE;
        for part in path.split('/').filter(|part| !part.is_empty()) {
            cur = core.lookup(cur, OsStr::new(part)).ok()?.ino;
        }
        Some(cur)
    }

    fn node_size(core: &MountCore, ino: u64) -> u64 {
        let inner = core.inner.lock().unwrap();
        match &inner.nodes.get(&ino).unwrap().kind {
            NodeKind::File { size, .. } => *size,
            _ => panic!("not a file"),
        }
    }

    fn is_dirty(core: &MountCore, path: &str) -> bool {
        core.inner.lock().unwrap().overlay.dirty.contains_key(path)
    }

    /// Regression test for the cargo-in-a-mount slowdown: files matched by the
    /// repo's `.gitignore` (e.g. everything under a build `target/`) must never
    /// be recorded as tracked overlay entries. Recording them forced a full
    /// `overlay-meta.json` rewrite on every create/write, turning a build that
    /// emits tens of thousands of artifacts into an O(n²) crawl.
    #[test]
    fn xattrs_survive_a_daemon_restart_and_stay_out_of_the_overlay() {
        let (core, cache, rt, dir) = build_core(&[("src/main.rs", b"fn main() {}\n")]);
        let ino = ino_of(&core, "src/main.rs").unwrap();
        core.set_xattr(
            ino,
            "com.apple.provenance",
            b"\x01\x02",
            XattrPolicy::Always,
        )
        .unwrap();
        core.set_xattr(ino, "gone", b"x", XattrPolicy::Always)
            .unwrap();
        core.remove_xattr(ino, "gone").unwrap();

        // An xattr is not a content change: nothing for `oak commit` to pick up.
        assert!(state::overlay_is_clean(dir.path()));
        assert!(!is_dirty(&core, "src/main.rs"));

        // A new daemon over the same state dir sees the same attributes.
        let base_tree = {
            let inner = core.inner.lock().unwrap();
            match &inner.nodes[&ROOT_INODE].kind {
                NodeKind::Directory { base_tree, .. } => base_tree.clone().unwrap(),
                _ => unreachable!(),
            }
        };
        let restarted = MountCore::new(
            core.cfg.clone(),
            cache,
            &Manifest {
                hash: base_tree,
                entries: Vec::new(),
            },
            &HashMap::new(),
            None,
            rt.handle().clone(),
            dir.path().to_path_buf(),
            SystemTime::now(),
        )
        .unwrap();
        let ino = ino_of(&restarted, "src/main.rs").unwrap();
        assert_eq!(
            restarted.list_xattrs(ino).unwrap(),
            vec!["com.apple.provenance".to_string()]
        );
        assert_eq!(
            restarted.get_xattr(ino, "com.apple.provenance").unwrap(),
            b"\x01\x02".to_vec()
        );
        assert_eq!(restarted.get_xattr(ino, "gone"), Err(ENOATTR));
    }

    #[test]
    fn xattrs_on_a_directory_go_with_rmdir() {
        let (core, _cache, _rt, dir) = build_core(&[]);
        let d = core.mkdir(ROOT_INODE, OsStr::new("d")).unwrap().ino;
        core.set_xattr(d, "k", b"v", XattrPolicy::Always).unwrap();
        core.rmdir(ROOT_INODE, OsStr::new("d")).unwrap();
        assert!(state::load_xattrs(dir.path()).is_empty());
        let d = core.mkdir(ROOT_INODE, OsStr::new("d")).unwrap().ino;
        assert!(core.list_xattrs(d).unwrap().is_empty());
    }

    #[test]
    fn ignored_build_output_is_not_recorded_in_overlay() {
        use std::ffi::OsStr;
        let (core, _cache, _rt, _dir) = build_core(&[
            (".gitignore", b"/target/\n"),
            ("src/main.rs", b"fn main() {}\n"),
        ]);

        // A normal new file under a tracked dir IS recorded.
        let src = ino_of(&core, "src").expect("src dir present");
        core.create(src, OsStr::new("new.rs"), false).unwrap();
        assert!(
            is_dirty(&core, "src/new.rs"),
            "a normal new file must be recorded as a dirty overlay entry"
        );

        // A file created under the gitignored `target/` is NOT recorded...
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let obj = core.create(target, OsStr::new("app.o"), false).unwrap().ino;
        assert!(
            !is_dirty(&core, "target/app.o"),
            "gitignored build output must not be recorded in the overlay"
        );

        // ...yet it is still a live, writable node within the session.
        core.write(obj, 0, b"OBJ").unwrap();
        assert_eq!(core.read_full(obj).unwrap().unwrap(), b"OBJ");
        assert!(
            !is_dirty(&core, "target/app.o"),
            "writing ignored output must not record a dirty entry either"
        );

        // The whole point: the overlay manifest stays empty of build output,
        // so persisting it never balloons.
        assert!(
            core.inner
                .lock()
                .unwrap()
                .overlay
                .dirty
                .keys()
                .all(|p| !p.starts_with("target/")),
            "no target/ paths should ever land in the overlay"
        );
    }

    #[test]
    fn root_only_manifest_still_loads_ignore_rules_from_tree() {
        use std::ffi::OsStr;
        let (core, _cache, _rt, _dir) = build_core_with_options(
            &[
                (".gitignore", b"/target/\n"),
                ("src/main.rs", b"fn main() {}\n"),
            ],
            false,
            true,
        );

        let src = core
            .lookup(ROOT_INODE, OsStr::new("src"))
            .expect("src should hydrate from root tree");
        core.create(src.ino, OsStr::new("new.rs"), false).unwrap();
        assert!(
            is_dirty(&core, "src/new.rs"),
            "tracked paths should still be recorded with a root-only startup manifest"
        );

        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let obj = core.create(target, OsStr::new("app.o"), false).unwrap().ino;
        core.write(obj, 0, b"OBJ").unwrap();
        assert_eq!(core.read_full(obj).unwrap().unwrap(), b"OBJ");
        assert!(
            !is_dirty(&core, "target/app.o"),
            "root-only startup must still honor committed .gitignore rules"
        );
    }

    #[test]
    fn reconcile_follows_out_of_band_commit() {
        let (core, cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n"), ("gone.txt", b"X\n")]);
        let state_dir = dir.path().to_path_buf();

        let foo = ino_of(&core, "foo.txt").expect("foo present");
        assert_eq!(core.read_full(foo).unwrap().unwrap(), b"BASE\n");
        assert!(ino_of(&core, "gone.txt").is_some());

        const NEW: &[u8] = b"NEW CONTENT, LONGER THAN BASE\n";
        external_commit(
            &cache,
            &state_dir,
            &[("foo.txt", NEW), ("added.txt", b"added\n")],
        );

        core.reconcile_if_external_change();

        assert_eq!(
            core.read_full(foo).unwrap().unwrap(),
            NEW,
            "read must follow committed content, not revert to base"
        );
        assert_eq!(
            node_size(&core, foo),
            NEW.len() as u64,
            "reported size must match committed content"
        );

        let added = ino_of(&core, "added.txt").expect("added.txt should appear");
        assert_eq!(core.read_full(added).unwrap().unwrap(), b"added\n");
        assert!(
            ino_of(&core, "gone.txt").is_none(),
            "committed deletion should drop the node"
        );
    }

    #[test]
    fn reconcile_preserves_dirty_overlay() {
        let (core, cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        let state_dir = dir.path().to_path_buf();

        let overlay_dir = state::overlay_dir(&state_dir);
        std::fs::create_dir_all(&overlay_dir).unwrap();
        std::fs::write(
            overlay_dir.join(state::overlay_filename_for("foo.txt")),
            b"MY EDIT\n",
        )
        .unwrap();
        {
            let mut inner = core.inner.lock().unwrap();
            inner.overlay.dirty.insert(
                "foo.txt".into(),
                DirtyEntry {
                    overlay_file: state::overlay_filename_for("foo.txt"),
                    mode: "regular".into(),
                    in_place: false,
                },
            );
        }
        core.persist_overlay().unwrap();

        external_commit(
            &cache,
            &state_dir,
            &[("foo.txt", b"BASE\n"), ("other.txt", b"o\n")],
        );
        {
            let mut inner = core.inner.lock().unwrap();
            inner.overlay.dirty.insert(
                "foo.txt".into(),
                DirtyEntry {
                    overlay_file: state::overlay_filename_for("foo.txt"),
                    mode: "regular".into(),
                    in_place: false,
                },
            );
        }
        core.persist_overlay().unwrap();
        core.reconcile_if_external_change();

        let foo = ino_of(&core, "foo.txt").unwrap();
        assert_eq!(
            core.read_full(foo).unwrap().unwrap(),
            b"MY EDIT\n",
            "dirty overlay content must survive an out-of-band reconcile"
        );
    }

    #[test]
    fn reconcile_is_noop_without_external_change() {
        let (core, _cache, _rt, _dir) = build_core(&[("foo.txt", b"BASE\n")]);
        let foo = ino_of(&core, "foo.txt").unwrap();
        core.reconcile_if_external_change();
        core.reconcile_if_external_change();
        assert_eq!(core.read_full(foo).unwrap().unwrap(), b"BASE\n");
    }

    #[test]
    fn new_defers_manifest_inode_materialization_until_directory_read() {
        let owned: Vec<(String, Vec<u8>)> = (0..1_000)
            .map(|i| (format!("src/file-{i:04}.txt"), b"x".to_vec()))
            .collect();
        let files: Vec<(&str, &[u8])> = owned
            .iter()
            .map(|(path, content)| (path.as_str(), content.as_slice()))
            .collect();
        let (core, _cache, _rt, _dir) = build_core(&files);

        assert_eq!(
            core.inner.lock().unwrap().nodes.len(),
            1,
            "startup should materialize only the root inode"
        );

        let root = core.readdir(ROOT_INODE).expect("root readdir");
        assert!(
            root.iter().any(|entry| entry.name == OsStr::new("src")),
            "root readdir should expose the top-level directory"
        );
        assert_eq!(
            core.inner.lock().unwrap().nodes.len(),
            2,
            "root readdir should not materialize every file below src/"
        );

        let src = core
            .lookup(ROOT_INODE, OsStr::new("src"))
            .expect("src lookup");
        let src_entries = core.readdir(src.ino).expect("src readdir");
        assert!(
            src_entries
                .iter()
                .any(|entry| entry.name == OsStr::new("file-0000.txt")),
            "reading src should hydrate that directory's direct children"
        );
        assert!(
            core.inner.lock().unwrap().nodes.len() >= 1_002,
            "only the demanded directory should be hydrated"
        );
    }

    #[test]
    fn directory_hydration_tolerates_deferred_base_sizes() {
        let (core, _cache, _rt, _dir) =
            build_core_with_size_map(&[("src/foo.txt", b"hello")], false);

        let src = core
            .lookup(ROOT_INODE, OsStr::new("src"))
            .expect("src lookup");
        let src_entries = core.readdir(src.ino).expect("src readdir");
        assert!(
            src_entries
                .iter()
                .any(|entry| entry.name == OsStr::new("foo.txt")),
            "directory hydration should not require startup blob sizes"
        );

        let foo = core
            .lookup(src.ino, OsStr::new("foo.txt"))
            .expect("foo lookup");
        assert_eq!(
            foo.size, 5,
            "an empty startup size map falls back to the cached blob size \
             rather than statting the file as size 0"
        );
        assert_eq!(
            core.read_full(foo.ino).unwrap().unwrap(),
            b"hello",
            "content reads still use the cached blob even when size metadata was deferred"
        );
    }

    /// A fresh lazy mount: the cache holds the tree but no blob rows or chunk
    /// refs, so every size has to come from `remote_url`'s `blobs/info`.
    fn build_core_without_blob_metadata(
        remote_url: &str,
        files: &[(&str, u64)],
    ) -> (
        MountCore,
        HashMap<String, u64>,
        tokio::runtime::Runtime,
        TempDir,
    ) {
        let mut remote_sizes = HashMap::new();
        let entries: Vec<ManifestEntry> = files
            .iter()
            .map(|(path, size)| {
                let blob_hash = oak_core::hash_string(&format!("{path}:{size}"));
                remote_sizes.insert(blob_hash.as_str().to_string(), *size);
                ManifestEntry {
                    path: (*path).to_string(),
                    blob_hash,
                    mode: FileMode::Regular,
                }
            })
            .collect();
        let (core, rt, dir) = build_lazy_core(remote_url, entries);
        (core, remote_sizes, rt, dir)
    }

    /// A mount core over `entries` with nothing but the tree cached locally:
    /// every size and every byte has to come from `remote_url`.
    fn build_lazy_core(
        remote_url: &str,
        entries: Vec<ManifestEntry>,
    ) -> (MountCore, tokio::runtime::Runtime, TempDir) {
        let dir = TempDir::new().unwrap();
        let state_dir = dir.path().to_path_buf();
        let cache = Arc::new(SqliteRepository::open_relaxed(&state_dir.join("cache.db")).unwrap());
        let root = cache.put_tree(entries).unwrap();
        let cfg = MountConfig {
            id: "testid".into(),
            mount_point: state_dir.join("mnt"),
            remote_url: remote_url.into(),
            owner: "o".into(),
            repo: "r".into(),
            base_branch: "main".into(),
            base_commit: String::new(),
            virtual_branch: "vb".into(),
            mounted_branch: None,
            view: None,
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let manifest = Manifest {
            hash: root,
            entries: Vec::new(),
        };
        let core = MountCore::new(
            cfg,
            cache,
            &manifest,
            &HashMap::new(),
            None,
            rt.handle().clone(),
            state_dir,
            SystemTime::now(),
        )
        .unwrap();
        (core, rt, dir)
    }

    /// `blobs/info` stub answering with `sizes` for whatever hashes are asked.
    fn blobs_info_responder(
        sizes: HashMap<String, u64>,
    ) -> impl Fn(&wiremock::Request) -> wiremock::ResponseTemplate {
        move |req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let blobs: Vec<serde_json::Value> = body["hashes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| {
                    let hash = h.as_str().unwrap();
                    serde_json::json!({ "hash": hash, "size": sizes[hash] })
                })
                .collect();
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "blobs": blobs }))
        }
    }

    #[test]
    fn listing_a_directory_fetches_its_sizes_in_one_request() {
        let server_rt = tokio::runtime::Runtime::new().unwrap();
        let server = server_rt.block_on(wiremock::MockServer::start());
        let files = [("src/a.rs", 11), ("src/b.rs", 22), ("docs/c.md", 33)];
        let (core, remote_sizes, _rt, _dir) =
            build_core_without_blob_metadata(&server.uri(), &files);
        server_rt.block_on(
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(blobs_info_responder(remote_sizes))
                // One per directory with files; none at startup or for the root.
                .expect(2)
                .mount(&server),
        );

        core.readdir(ROOT_INODE).expect("root readdir");
        let src = core.lookup(ROOT_INODE, OsStr::new("src")).unwrap();
        core.readdir(src.ino).expect("src readdir");
        assert_eq!(core.lookup(src.ino, OsStr::new("a.rs")).unwrap().size, 11);
        assert_eq!(core.lookup(src.ino, OsStr::new("b.rs")).unwrap().size, 22);
        let docs = core.lookup(ROOT_INODE, OsStr::new("docs")).unwrap();
        assert_eq!(core.lookup(docs.ino, OsStr::new("c.md")).unwrap().size, 33);
        // Looking again doesn't re-fetch.
        assert_eq!(core.lookup(docs.ino, OsStr::new("c.md")).unwrap().size, 33);
        server_rt.block_on(server.verify());
    }

    #[test]
    fn a_failed_size_lookup_fails_stats_instead_of_reporting_empty_files() {
        let server_rt = tokio::runtime::Runtime::new().unwrap();
        let server = server_rt.block_on(wiremock::MockServer::start());
        let files = [("src/a.rs", 11), ("docs/c.md", 33)];
        let (core, _remote_sizes, _rt, _dir) =
            build_core_without_blob_metadata(&server.uri(), &files);
        server_rt.block_on(
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(wiremock::ResponseTemplate::new(500))
                // Within the backoff nothing asks the remote again — not the
                // next directory, not the per-file retries.
                .expect(1)
                .mount(&server),
        );

        let src = core.lookup(ROOT_INODE, OsStr::new("src")).unwrap();
        // A size of 0 would make readers see an empty file; refuse instead.
        assert_eq!(
            core.lookup(src.ino, OsStr::new("a.rs")).err(),
            Some(libc::EIO)
        );
        let docs = core.lookup(ROOT_INODE, OsStr::new("docs")).unwrap();
        assert_eq!(
            core.lookup(docs.ino, OsStr::new("c.md")).err(),
            Some(libc::EIO)
        );
        let a = ino_of_unchecked(&core, src.ino, "a.rs");
        assert_eq!(core.attr(a).err(), Some(libc::EIO));
        server_rt.block_on(server.verify());
    }

    #[test]
    fn sizes_recover_after_a_transient_lookup_failure() {
        let server_rt = tokio::runtime::Runtime::new().unwrap();
        let server = server_rt.block_on(wiremock::MockServer::start());
        let files = [("src/a.rs", 11), ("src/b.rs", 22), ("docs/c.md", 33)];
        let (mut core, remote_sizes, _rt, _dir) =
            build_core_without_blob_metadata(&server.uri(), &files);
        core.remote_sizes_retry_after = Duration::ZERO;
        server_rt.block_on(async {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(wiremock::ResponseTemplate::new(500))
                .with_priority(1)
                .up_to_n_times(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(blobs_info_responder(remote_sizes))
                .with_priority(2)
                .mount(&server)
                .await;
        });

        // `src`'s batched lookup hits the one 500; its files still get their
        // real sizes, one retry each, once the backoff has passed.
        let src = core.lookup(ROOT_INODE, OsStr::new("src")).unwrap();
        assert_eq!(core.lookup(src.ino, OsStr::new("a.rs")).unwrap().size, 11);
        assert_eq!(core.lookup(src.ino, OsStr::new("b.rs")).unwrap().size, 22);
        // Later directories aren't poisoned by the earlier failure.
        let docs = core.lookup(ROOT_INODE, OsStr::new("docs")).unwrap();
        assert_eq!(core.lookup(docs.ino, OsStr::new("c.md")).unwrap().size, 33);
    }

    #[test]
    fn a_throttled_size_lookup_is_retried_not_backed_off() {
        let server_rt = tokio::runtime::Runtime::new().unwrap();
        let server = server_rt.block_on(wiremock::MockServer::start());
        let files = [("src/a.rs", 11)];
        let (core, remote_sizes, _rt, _dir) =
            build_core_without_blob_metadata(&server.uri(), &files);
        server_rt.block_on(async {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(
                    wiremock::ResponseTemplate::new(429).insert_header("Retry-After", "0"),
                )
                .with_priority(1)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(blobs_info_responder(remote_sizes))
                .with_priority(2)
                .expect(1)
                .mount(&server)
                .await;
        });

        // The directory's one lookup absorbs the 429, so the default backoff
        // never starts and the file has its size straight away.
        let src = core.lookup(ROOT_INODE, OsStr::new("src")).unwrap();
        assert_eq!(core.lookup(src.ino, OsStr::new("a.rs")).unwrap().size, 11);
        assert!(core.remote_sizes_failed_at.lock().unwrap().is_none());
        server_rt.block_on(server.verify());
    }

    /// `ino` of `name` directly under `parent`, read from the inode table
    /// without going through `lookup` (and so without resolving its size).
    fn ino_of_unchecked(core: &MountCore, parent: u64, name: &str) -> u64 {
        let inner = core.inner.lock().unwrap();
        inner.nodes[&parent].children[OsStr::new(name)]
    }

    /// A remote serving `contents` through `blobs/info` + inline
    /// `chunks/download`, slowly enough that concurrent hydrations overlap.
    fn serve_blob_contents(
        server_rt: &tokio::runtime::Runtime,
        server: &wiremock::MockServer,
        contents: HashMap<String, Vec<u8>>,
    ) {
        let delay = std::time::Duration::from_millis(30);
        let info_contents = contents.clone();
        server_rt.block_on(async {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/blobs/info"))
                .respond_with(move |req: &wiremock::Request| {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    let blobs: Vec<serde_json::Value> = body["hashes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|h| {
                            let hash = h.as_str().unwrap();
                            let len = info_contents[hash].len();
                            serde_json::json!({
                                "hash": hash,
                                "size": len,
                                "chunks": [{ "hash": hash, "offset": 0, "size": len }],
                            })
                        })
                        .collect();
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "blobs": blobs }))
                        .set_delay(delay)
                })
                .mount(server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/o/r/chunks/download"))
                .respond_with(move |req: &wiremock::Request| {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    let chunks: Vec<serde_json::Value> = body["hashes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|h| {
                            let hash = h.as_str().unwrap();
                            serde_json::json!({ "hash": hash, "content": contents[hash] })
                        })
                        .collect();
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "chunks": chunks }))
                        .set_delay(delay)
                })
                .mount(server)
                .await;
        });
    }

    #[test]
    fn concurrent_cold_reads_and_directory_prefetch_all_succeed() {
        let server_rt = tokio::runtime::Runtime::new().unwrap();
        let server = server_rt.block_on(wiremock::MockServer::start());
        let mut contents = HashMap::new();
        let mut entries = Vec::new();
        for i in 0..24 {
            let content = format!("fn main() {{ /* file {i} */ }}\n").repeat(i + 1);
            let blob_hash = oak_core::hash_bytes(content.as_bytes());
            contents.insert(blob_hash.as_str().to_string(), content.into_bytes());
            entries.push(ManifestEntry {
                path: format!("src/f{i:02}.rs"),
                blob_hash,
                mode: FileMode::Regular,
            });
        }
        serve_blob_contents(&server_rt, &server, contents.clone());
        let (core, _rt, _dir) = build_lazy_core(&server.uri(), entries.clone());
        let core = Arc::new(core);

        // What a parallel `grep -r` does to a cold mount: list the directory
        // (spawning its background prefetch) while every file is read at
        // once. Each read is a separate bulk-transaction writer on the one
        // cache connection, racing the prefetch's.
        let src = core.lookup(ROOT_INODE, OsStr::new("src")).unwrap().ino;
        core.readdir(src).unwrap();
        core.prefetch_dir_children(src);
        let readers: Vec<_> = entries
            .iter()
            .map(|entry| {
                let core = core.clone();
                let name = entry.path.rsplit('/').next().unwrap().to_string();
                std::thread::spawn(move || {
                    let ino = core.lookup(src, OsStr::new(&name))?.ino;
                    let hash = match core.read_source(ino).map_err(|_| libc::EIO)? {
                        ReadSource::Ready(content) => return Ok(content),
                        ReadSource::Fetch(hash) => hash,
                        ReadSource::Dir => return Err(libc::EISDIR),
                    };
                    let ctx = core.fetch_ctx();
                    ctx.rt
                        .clone()
                        .block_on(ctx.hydrate(hash))
                        .map_err(|e| hydrate_errno(&e))
                })
            })
            .collect();
        for (entry, reader) in entries.iter().zip(readers) {
            let content = reader.join().unwrap().unwrap_or_else(|errno| {
                panic!("cold read of {} failed with errno {errno}", entry.path)
            });
            assert_eq!(
                content,
                contents[entry.blob_hash.as_str()],
                "{}",
                entry.path
            );
        }
    }

    /// Requests the mock remote received on `path`.
    fn requests_to(
        server_rt: &tokio::runtime::Runtime,
        server: &wiremock::MockServer,
        path: &str,
    ) -> usize {
        server_rt
            .block_on(server.received_requests())
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == path)
            .count()
    }

    /// One file (`AGENTS.md`) served by a fresh mock remote, plus a test
    /// mounts root so both mounts share one repo cache.
    fn shared_blob_fixture() -> (
        tokio::runtime::Runtime,
        wiremock::MockServer,
        Vec<ManifestEntry>,
        Vec<u8>,
        TempDir,
    ) {
        let mounts_root = TempDir::new().unwrap();
        state::set_mounts_root(mounts_root.path().to_path_buf());
        let server_rt = tokio::runtime::Runtime::new().unwrap();
        let server = server_rt.block_on(wiremock::MockServer::start());
        let content = b"# Agents\nRead me before you start.\n".to_vec();
        let blob_hash = oak_core::hash_bytes(&content);
        serve_blob_contents(
            &server_rt,
            &server,
            [(blob_hash.as_str().to_string(), content.clone())]
                .into_iter()
                .collect(),
        );
        let entries = vec![ManifestEntry {
            path: "AGENTS.md".into(),
            blob_hash,
            mode: FileMode::Regular,
        }];
        (server_rt, server, entries, content, mounts_root)
    }

    fn read_path(core: &MountCore, name: &str) -> Vec<u8> {
        let ino = core.lookup(ROOT_INODE, OsStr::new(name)).unwrap().ino;
        core.read_full(ino).unwrap().unwrap()
    }

    #[test]
    fn second_mount_reads_an_unmodified_file_without_refetching() {
        let (server_rt, server, entries, content, _root) = shared_blob_fixture();
        let (first, _rt1, _dir1) = build_lazy_core(&server.uri(), entries.clone());
        let (second, _rt2, _dir2) = build_lazy_core(&server.uri(), entries);

        assert_eq!(read_path(&first, "AGENTS.md"), content);
        assert_eq!(read_path(&second, "AGENTS.md"), content);

        // Content is fetched once. (Each mount still sizes its files for
        // `stat` through its own `blobs/info` lookup.)
        assert_eq!(
            requests_to(&server_rt, &server, "/api/o/r/chunks/download"),
            1
        );
    }

    #[test]
    fn concurrent_mounts_reading_one_file_fetch_it_once() {
        let (server_rt, server, entries, content, _root) = shared_blob_fixture();
        let mounts: Vec<_> = (0..4)
            .map(|_| build_lazy_core(&server.uri(), entries.clone()))
            .collect();

        // Every mount goes cold at once; the remote answers slowly enough
        // that, without the shared fetch lock, all four would be in flight.
        let barrier = Arc::new(std::sync::Barrier::new(mounts.len()));
        std::thread::scope(|s| {
            let readers: Vec<_> = mounts
                .iter()
                .map(|(core, _, _)| {
                    let barrier = barrier.clone();
                    s.spawn(move || {
                        barrier.wait();
                        read_path(core, "AGENTS.md")
                    })
                })
                .collect();
            for reader in readers {
                assert_eq!(reader.join().unwrap(), content);
            }
        });

        assert_eq!(
            requests_to(&server_rt, &server, "/api/o/r/chunks/download"),
            1
        );
    }

    #[test]
    fn overlay_sig_changes_when_meta_written() {
        let dir = TempDir::new().unwrap();
        let before = overlay_sig(dir.path());
        assert!(!before.exists);
        state::save_overlay_meta(dir.path(), &OverlayMeta::default()).unwrap();
        let after = overlay_sig(dir.path());
        assert!(after.exists);
        assert_ne!(before, after);
    }

    #[test]
    fn untracked_churn_leaves_overlay_meta_untouched() {
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        core.persist_overlay().unwrap();
        let before = overlay_sig(dir.path());

        core.create(ROOT_INODE, OsStr::new(".DS_Store"), false)
            .unwrap();
        core.unlink(ROOT_INODE, OsStr::new(".DS_Store")).unwrap();

        assert_eq!(overlay_sig(dir.path()), before);
    }

    #[test]
    fn tracked_changes_still_reach_overlay_meta() {
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        core.persist_overlay().unwrap();

        core.create(ROOT_INODE, OsStr::new("new.txt"), false)
            .unwrap();

        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert!(meta.dirty.contains_key("new.txt"));
    }

    /// `oak pull` and friends tell the daemon to reconcile by rewriting
    /// overlay-meta, possibly with identical bytes. Skipping our own write must
    /// leave that signal pending.
    #[test]
    fn skipped_persist_does_not_absorb_external_signal() {
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        core.persist_overlay().unwrap();

        let meta = state::load_overlay_meta(dir.path()).unwrap();
        let before = overlay_sig(dir.path());
        state::save_overlay_meta(dir.path(), &meta).unwrap();
        // Same bytes, so only the mtime tells the rewrite apart, and two
        // writes can share a filesystem timestamp tick (seen on Linux CI).
        // Move it explicitly so the external signal is always visible.
        let path = state::overlay_meta_path(dir.path());
        let bumped = std::time::UNIX_EPOCH
            + std::time::Duration::from_nanos(before.mtime_ns as u64)
            + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(bumped)
            .unwrap();
        assert_ne!(overlay_sig(dir.path()), before);
        core.persist_overlay().unwrap();

        let last = core.inner.lock().unwrap().last_overlay_sig;
        assert_ne!(last, overlay_sig(dir.path()));
    }

    // ---- op-level coverage on the neutral API ---------------------------

    #[test]
    fn create_write_read_roundtrip() {
        let (core, _cache, _rt, _dir) = build_core(&[("foo.txt", b"BASE\n")]);
        let attr = core
            .create(ROOT_INODE, OsStr::new("new.txt"), false)
            .expect("create");
        assert_eq!(attr.kind, EntryKind::File);
        let n = core.write(attr.ino, 0, b"hello world").expect("write");
        assert_eq!(n, 11);
        assert_eq!(core.read_full(attr.ino).unwrap().unwrap(), b"hello world");
        assert_eq!(core.attr(attr.ino).unwrap().size, 11);
    }

    #[test]
    fn dirty_overlay_paths_do_not_alias_separator_lookalikes() {
        let (core, _cache, _rt, _dir) = build_core(&[("a/b", b"------"), ("a__b", b"------")]);
        let nested = ino_of(&core, "a/b").expect("nested file");
        let flat = ino_of(&core, "a__b").expect("flat file");

        core.write(nested, 0, b"NESTED").expect("write nested");
        core.write(flat, 0, b"FLAT!!").expect("write flat");

        assert_eq!(core.read_full(nested).unwrap().unwrap(), b"NESTED");
        assert_eq!(core.read_full(flat).unwrap().unwrap(), b"FLAT!!");

        let inner = core.inner.lock().unwrap();
        let nested_overlay = &inner.overlay.dirty.get("a/b").unwrap().overlay_file;
        let flat_overlay = &inner.overlay.dirty.get("a__b").unwrap().overlay_file;
        assert_ne!(
            nested_overlay, flat_overlay,
            "overlay filenames must be injective for distinct logical paths"
        );
    }

    #[test]
    fn os_metadata_is_usable_but_untracked() {
        // Reproduces macOS writing `.fseventsd/fseventsd-uuid` into a fresh
        // mount: the file must work in-session but never appear in status.
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        let fsd = core
            .mkdir(ROOT_INODE, OsStr::new(".fseventsd"))
            .expect("mkdir");
        let attr = core
            .create(fsd.ino, OsStr::new("fseventsd-uuid"), false)
            .expect("create");
        let n = core.write(attr.ino, 0, b"ABCD-1234").expect("write");
        assert_eq!(n, 9);
        // Reads still resolve from the overlay file on disk.
        assert_eq!(core.read_full(attr.ino).unwrap().unwrap(), b"ABCD-1234");
        // ...but nothing is recorded as a tracked change.
        {
            let inner = core.inner.lock().unwrap();
            assert!(inner.overlay.dirty.is_empty(), "in-memory overlay clean");
        }
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert!(meta.dirty.is_empty(), "persisted overlay clean");
    }

    #[test]
    fn load_overlay_meta_strips_legacy_os_metadata() {
        // An overlay persisted by an older build (before the create-time guard)
        // is cleaned on load so stale junk never resurfaces in status.
        let dir = TempDir::new().unwrap();
        let mut meta = OverlayMeta::default();
        meta.dirty.insert(
            ".fseventsd/fseventsd-uuid".into(),
            DirtyEntry {
                overlay_file: "x".into(),
                mode: "regular".into(),
                in_place: false,
            },
        );
        meta.dirty.insert(
            "src/main.rs".into(),
            DirtyEntry {
                overlay_file: "y".into(),
                mode: "regular".into(),
                in_place: false,
            },
        );
        meta.deletions.push(".DS_Store".into());
        state::save_overlay_meta(dir.path(), &meta).unwrap();

        let loaded = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(loaded.dirty.len(), 1);
        assert!(loaded.dirty.contains_key("src/main.rs"));
        assert!(loaded.deletions.is_empty());
    }

    #[test]
    fn unlink_records_deletion_for_base_file() {
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        let foo = ino_of(&core, "foo.txt").unwrap();
        core.unlink(ROOT_INODE, OsStr::new("foo.txt"))
            .expect("unlink");
        assert!(ino_of(&core, "foo.txt").is_none());
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert!(meta.deletions.contains(&"foo.txt".to_string()));
        let _ = foo;
    }

    #[test]
    fn rename_base_file_records_rename() {
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        core.rename(
            ROOT_INODE,
            OsStr::new("foo.txt"),
            ROOT_INODE,
            OsStr::new("bar.txt"),
        )
        .expect("rename");
        assert!(ino_of(&core, "foo.txt").is_none());
        assert!(ino_of(&core, "bar.txt").is_some());
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(meta.renames.get("foo.txt"), Some(&"bar.txt".to_string()));
    }

    /// Bytes a cold read would serve, with no kernel cache in front of it.
    fn source_bytes(core: &MountCore, ino: u64) -> Vec<u8> {
        match core.read_source(ino).unwrap() {
            ReadSource::Ready(bytes) => bytes,
            _ => panic!("expected local content"),
        }
    }

    fn overlay_files(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(state::overlay_dir(dir.path()))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn create_with(core: &MountCore, parent: u64, name: &str, content: &[u8]) -> u64 {
        let ino = core.create(parent, OsStr::new(name), false).unwrap().ino;
        core.write(ino, 0, content).unwrap();
        ino
    }

    #[test]
    fn rename_moves_ignored_overlay_file() {
        let (core, _cache, _rt, dir) = build_core(&[(".gitignore", b"/target/\n")]);
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let a = create_with(&core, target, "a.bin", b"OBJ");

        core.rename(target, OsStr::new("a.bin"), target, OsStr::new("b.bin"))
            .unwrap();

        assert_eq!(source_bytes(&core, a), b"OBJ");
        assert_eq!(
            overlay_files(&dir),
            vec![state::overlay_filename_for("target/b.bin")]
        );
        assert!(!is_dirty(&core, "target/b.bin"));
    }

    #[test]
    fn rename_moves_os_metadata_overlay_file() {
        let (core, _cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        let fsd = core
            .mkdir(ROOT_INODE, OsStr::new(".fseventsd"))
            .unwrap()
            .ino;
        let log = create_with(&core, fsd, "one", b"LOG");

        core.rename(fsd, OsStr::new("one"), fsd, OsStr::new("two"))
            .unwrap();

        assert_eq!(source_bytes(&core, log), b"LOG");
        assert_eq!(
            overlay_files(&dir),
            vec![state::overlay_filename_for(".fseventsd/two")]
        );
    }

    #[test]
    fn write_after_renaming_ignored_file_keeps_its_content() {
        let (core, _cache, _rt, _dir) = build_core(&[(".gitignore", b"/target/\n")]);
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let a = create_with(&core, target, "a.bin", b"HELLO");

        core.rename(target, OsStr::new("a.bin"), target, OsStr::new("b.bin"))
            .unwrap();
        core.write(a, 5, b" WORLD").unwrap();

        assert_eq!(source_bytes(&core, a), b"HELLO WORLD");
    }

    #[test]
    fn unlink_after_renaming_ignored_file_leaves_no_overlay_file() {
        let (core, _cache, _rt, dir) = build_core(&[(".gitignore", b"/target/\n")]);
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        create_with(&core, target, "a.bin", b"OBJ");

        core.rename(target, OsStr::new("a.bin"), target, OsStr::new("b.bin"))
            .unwrap();
        core.unlink(target, OsStr::new("b.bin")).unwrap();

        assert!(overlay_files(&dir).is_empty());
    }

    #[test]
    fn rename_ignored_file_over_ignored_file_replaces_it() {
        let (core, _cache, _rt, dir) = build_core(&[(".gitignore", b"/target/\n")]);
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let a = create_with(&core, target, "a.bin", b"NEW");
        let b = create_with(&core, target, "b.bin", b"OLD-LONGER");

        core.rename(target, OsStr::new("a.bin"), target, OsStr::new("b.bin"))
            .unwrap();

        assert_eq!(ino_of(&core, "target/b.bin"), Some(a));
        assert_eq!(source_bytes(&core, a), b"NEW");
        assert!(!core.inner.lock().unwrap().nodes.contains_key(&b));

        core.unlink(target, OsStr::new("b.bin")).unwrap();
        assert!(overlay_files(&dir).is_empty());
    }

    /// An editor's atomic save: write an ignored temp file, rename it over the
    /// real one. The edit must land as a tracked change or commit drops it.
    #[test]
    fn rename_ignored_file_over_tracked_file_records_the_edit() {
        let (core, _cache, _rt, dir) =
            build_core(&[(".gitignore", b"*.tmp\n"), ("foo.txt", b"BASE\n")]);
        let tmp = create_with(&core, ROOT_INODE, "foo.txt.tmp", b"EDITED\n");
        assert!(!is_dirty(&core, "foo.txt.tmp"));

        core.rename(
            ROOT_INODE,
            OsStr::new("foo.txt.tmp"),
            ROOT_INODE,
            OsStr::new("foo.txt"),
        )
        .unwrap();

        assert_eq!(source_bytes(&core, tmp), b"EDITED\n");
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(
            meta.dirty.get("foo.txt").map(|d| d.overlay_file.clone()),
            Some(state::overlay_filename_for("foo.txt"))
        );
        assert!(!meta.deletions.contains(&"foo.txt".to_string()));
    }

    #[test]
    fn rename_clean_base_file_over_dirty_file_serves_the_source() {
        let (core, _cache, _rt, dir) = build_core(&[("a.txt", b"AAA"), ("b.txt", b"BBB")]);
        let a = ino_of(&core, "a.txt").unwrap();
        let b = ino_of(&core, "b.txt").unwrap();
        core.write(b, 0, b"EDIT").unwrap();

        core.rename(
            ROOT_INODE,
            OsStr::new("a.txt"),
            ROOT_INODE,
            OsStr::new("b.txt"),
        )
        .unwrap();

        assert_eq!(source_bytes(&core, a), b"AAA");
        assert!(overlay_files(&dir).is_empty());
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert!(meta.dirty.is_empty());
        assert_eq!(meta.renames.get("a.txt"), Some(&"b.txt".to_string()));
        // The base `b.txt` is gone, or the commit would hold the path twice.
        assert!(meta.deletions.contains(&"b.txt".to_string()));
    }

    #[test]
    fn rename_onto_itself_keeps_the_file() {
        let (core, _cache, _rt, dir) = build_core(&[(".gitignore", b"/target/\n")]);
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let a = create_with(&core, target, "a.bin", b"OBJ");

        core.rename(target, OsStr::new("a.bin"), target, OsStr::new("a.bin"))
            .unwrap();

        assert_eq!(ino_of(&core, "target/a.bin"), Some(a));
        assert_eq!(source_bytes(&core, a), b"OBJ");
        assert_eq!(
            overlay_files(&dir),
            vec![state::overlay_filename_for("target/a.bin")]
        );
    }

    /// The paths `oak commit` would write for this mount's current overlay,
    /// duplicates included.
    fn committed_paths(cache: &SqliteRepository, dir: &TempDir) -> Vec<String> {
        let commit = cache.get_commit(&head_of(cache)).unwrap().unwrap();
        let base = cache.get_manifest(&commit.manifest_hash).unwrap().unwrap();
        let overlay = state::load_overlay_meta(dir.path()).unwrap();
        let dirty_blobs = overlay
            .dirty
            .keys()
            .map(|path| (path.clone(), Hash("dirty".into())))
            .collect();
        super::super::build_committed_manifest(&base, &overlay, &dirty_blobs)
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    fn rename_at_root(core: &MountCore, from: &str, to: &str) {
        core.rename(ROOT_INODE, OsStr::new(from), ROOT_INODE, OsStr::new(to))
            .unwrap();
    }

    #[test]
    fn unlink_after_atomic_save_deletes_the_base_file() {
        let (core, cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        create_with(&core, ROOT_INODE, "tmp", b"EDITED\n");
        rename_at_root(&core, "tmp", "foo.txt");

        core.unlink(ROOT_INODE, OsStr::new("foo.txt")).unwrap();

        assert!(committed_paths(&cache, &dir).is_empty());
    }

    #[test]
    fn renaming_away_after_atomic_save_deletes_the_base_file() {
        let (core, cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        create_with(&core, ROOT_INODE, "tmp", b"EDITED\n");
        rename_at_root(&core, "tmp", "foo.txt");

        rename_at_root(&core, "foo.txt", "bar.txt");

        assert_eq!(committed_paths(&cache, &dir), vec!["bar.txt"]);
    }

    #[test]
    fn unlink_after_renaming_base_file_deletes_it() {
        let (core, cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        rename_at_root(&core, "foo.txt", "bar.txt");

        core.unlink(ROOT_INODE, OsStr::new("bar.txt")).unwrap();

        assert!(committed_paths(&cache, &dir).is_empty());
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(meta.deletions, vec!["foo.txt".to_string()]);
    }

    #[test]
    fn renaming_base_file_twice_records_one_rename() {
        let (core, cache, _rt, dir) = build_core(&[("a.txt", b"AAA")]);
        rename_at_root(&core, "a.txt", "b.txt");
        rename_at_root(&core, "b.txt", "c.txt");

        assert_eq!(committed_paths(&cache, &dir), vec!["c.txt"]);
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(meta.renames.len(), 1);
        assert_eq!(meta.renames.get("a.txt"), Some(&"c.txt".to_string()));
    }

    #[test]
    fn renaming_base_file_back_leaves_no_change() {
        let (core, cache, _rt, dir) = build_core(&[("a.txt", b"AAA")]);
        rename_at_root(&core, "a.txt", "b.txt");
        rename_at_root(&core, "b.txt", "a.txt");

        assert_eq!(committed_paths(&cache, &dir), vec!["a.txt"]);
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert!(meta.renames.is_empty());
        assert!(meta.deletions.is_empty());
    }

    #[test]
    fn swapping_two_base_files_commits_both() {
        let (core, cache, _rt, dir) = build_core(&[("a.txt", b"AAA"), ("b.txt", b"BBB")]);
        let a = ino_of(&core, "a.txt").unwrap();
        rename_at_root(&core, "a.txt", "tmp");
        rename_at_root(&core, "b.txt", "a.txt");
        rename_at_root(&core, "tmp", "b.txt");

        assert_eq!(committed_paths(&cache, &dir), vec!["a.txt", "b.txt"]);
        assert_eq!(ino_of(&core, "b.txt"), Some(a));
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(meta.renames.get("a.txt"), Some(&"b.txt".to_string()));
        assert_eq!(meta.renames.get("b.txt"), Some(&"a.txt".to_string()));
    }

    #[test]
    fn rename_over_a_renamed_file_drops_what_it_replaced() {
        let (core, cache, _rt, dir) = build_core(&[("a.txt", b"AAA"), ("x.txt", b"XXX")]);
        rename_at_root(&core, "x.txt", "b.txt");

        rename_at_root(&core, "a.txt", "b.txt");

        assert_eq!(committed_paths(&cache, &dir), vec!["b.txt"]);
        let meta = state::load_overlay_meta(dir.path()).unwrap();
        assert_eq!(meta.renames.get("a.txt"), Some(&"b.txt".to_string()));
        assert!(meta.deletions.contains(&"x.txt".to_string()));
    }

    #[test]
    fn unlink_after_external_commit_sees_the_new_base() {
        let (core, cache, _rt, dir) = build_core(&[("foo.txt", b"BASE\n")]);
        external_commit(
            &cache,
            dir.path(),
            &[("foo.txt", b"BASE\n"), ("new.txt", b"NEW\n")],
        );
        core.reconcile_if_external_change();
        create_with(&core, ROOT_INODE, "tmp", b"EDITED\n");
        rename_at_root(&core, "tmp", "new.txt");

        core.unlink(ROOT_INODE, OsStr::new("new.txt")).unwrap();

        assert_eq!(committed_paths(&cache, &dir), vec!["foo.txt"]);
    }

    #[test]
    fn directory_rename_moves_every_file_under_it() {
        let (core, cache, _rt, dir) = build_core(&[
            ("d/edited.txt", b"BASE"),
            ("d/clean.txt", b"CLEAN"),
            ("d/sub/deep/never_opened.txt", b"DEEP"),
            ("keep.txt", b"KEEP"),
        ]);
        let edited = ino_of(&core, "d/edited.txt").unwrap();
        core.write(edited, 0, b"EDIT").unwrap();
        let d = ino_of(&core, "d").unwrap();
        create_with(&core, d, "new.txt", b"NEW");

        rename_at_root(&core, "d", "e");

        assert_eq!(
            committed_paths(&cache, &dir),
            vec![
                "e/clean.txt",
                "e/edited.txt",
                "e/new.txt",
                "e/sub/deep/never_opened.txt",
                "keep.txt",
            ]
        );
        assert_eq!(source_bytes(&core, edited), b"EDIT");
        let deep = ino_of(&core, "e/sub/deep/never_opened.txt").unwrap();
        assert_eq!(core.read_full(deep).unwrap().unwrap(), b"DEEP");
        let inner = core.inner.lock().unwrap();
        assert_eq!(inner.nodes[&deep].path, "e/sub/deep/never_opened.txt");
        assert_eq!(
            inner.overlay.dirty["e/new.txt"].overlay_file,
            state::overlay_filename_for("e/new.txt")
        );
    }

    #[test]
    fn directory_rename_moves_ignored_overlay_files() {
        let (core, _cache, _rt, dir) = build_core(&[(".gitignore", b"/target/\n")]);
        let target = core.mkdir(ROOT_INODE, OsStr::new("target")).unwrap().ino;
        let working = core.mkdir(target, OsStr::new("s-working")).unwrap().ino;
        let dep = create_with(&core, working, "dep.bin", b"DEP");

        core.rename(
            target,
            OsStr::new("s-working"),
            target,
            OsStr::new("s-final"),
        )
        .unwrap();

        assert_eq!(source_bytes(&core, dep), b"DEP");
        assert_eq!(
            overlay_files(&dir),
            vec![state::overlay_filename_for("target/s-final/dep.bin")]
        );
        core.unlink(working, OsStr::new("dep.bin")).unwrap();
        assert!(overlay_files(&dir).is_empty());
    }

    #[test]
    fn directory_rename_carries_xattrs_of_files_under_it() {
        let (core, _cache, _rt, dir) = build_core(&[("d/a.txt", b"AAA")]);
        let a = ino_of(&core, "d/a.txt").unwrap();
        core.set_xattr(a, "user.tag", b"v", XattrPolicy::Always)
            .unwrap();

        rename_at_root(&core, "d", "e");

        assert_eq!(core.get_xattr(a, "user.tag").unwrap(), b"v");
        assert!(state::load_xattrs(dir.path()).contains_key("e/a.txt"));
    }

    #[test]
    fn renaming_a_renamed_directory_keeps_one_rename_per_file() {
        let (core, cache, _rt, dir) = build_core(&[("d/a.txt", b"AAA")]);
        rename_at_root(&core, "d", "e");
        rename_at_root(&core, "e", "f");

        assert_eq!(committed_paths(&cache, &dir), vec!["f/a.txt"]);
    }

    #[test]
    fn readdir_lists_dot_and_children() {
        let (core, _cache, _rt, _dir) = build_core(&[("a.txt", b"1"), ("b.txt", b"2")]);
        let entries = core.readdir(ROOT_INODE).expect("readdir");
        let names: HashSet<String> = entries
            .iter()
            .map(|e| e.name.to_string_lossy().into_owned())
            .collect();
        assert!(names.contains("."));
        assert!(names.contains(".."));
        assert!(names.contains("a.txt"));
        assert!(names.contains("b.txt"));
    }

    #[test]
    fn truncate_shrinks_file() {
        let (core, _cache, _rt, _dir) = build_core(&[("foo.txt", b"BASE-CONTENT\n")]);
        let foo = ino_of(&core, "foo.txt").unwrap();
        let attr = core.truncate(foo, 4).expect("truncate");
        assert_eq!(attr.size, 4);
        assert_eq!(core.read_full(foo).unwrap().unwrap(), b"BASE");
    }
}
