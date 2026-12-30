use rusqlite::{params, Connection, OptionalExtension};
pub mod file_inspect;
mod large_blobs;
#[cfg(test)]
mod upgrade_tests;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[cfg(test)]
use crate::hash::hash_bytes;
use crate::hash_format::{hash_chunk, hash_tree, HashFormat};
use crate::{
    Blob, Branch, BranchStatus, ChangeType, ChunkInfo, CloseReason, Commit, FileChange, FileMode,
    Hash, Manifest, ManifestEntry, MetadataKey, OakError, Result, Tree, TreeEntry, TreeEntryKind,
};
use large_blobs::{
    encode_chunks, insert_chunked_blob, insert_chunks, read_chunk_row, read_mapping, write_mapping,
    StoredChunk, CODEC_CHUNKS,
};

use crate::traits::{
    BlobContent, BlobReader, BlobSource, CommitLinks, Repository, StatCacheEntry, StatCacheRow,
    StatCacheRows,
};

/// Decode one stored `branches` row. A column that cannot be decoded yields
/// an [`crate::UnreadableBranch`] naming the branch and column (fb-118);
/// legacy SQLite-default timestamps decode losslessly.
fn decode_branch_row(
    name: String,
    description: Option<String>,
    parent_branch: Option<String>,
    status: BranchStatus,
    close_reason: Option<String>,
    created_at: &str,
) -> std::result::Result<Branch, crate::UnreadableBranch> {
    let unreadable = |name: &str, column| crate::UnreadableBranch {
        name: name.to_string(),
        status,
        column,
    };
    let Some(created_at) = crate::parse_stored_timestamp(created_at) else {
        return Err(unreadable(&name, "created_at"));
    };
    let close_reason = match close_reason.as_deref().map(CloseReason::parse).transpose() {
        Ok(reason) => reason,
        Err(_) => return Err(unreadable(&name, "close_reason")),
    };
    Ok(Branch {
        name,
        description,
        parent_branch: crate::flat_parent(parent_branch),
        status,
        close_reason,
        created_at,
    })
}

fn advance_description_generation(conn: &Connection) -> Result<i64> {
    conn.query_row(
        "UPDATE branch_description_clock SET generation = generation + 1
         WHERE singleton = 1 AND generation < 9223372036854775807 RETURNING generation",
        [],
        |row| row.get(0),
    )
    .map_err(|error| {
        OakError::Database(format!(
            "could not advance branch description generation: {error}"
        ))
    })
}

const MIGRATION_BASELINE: &str = include_str!("migrations/sqlite/0000_baseline.sql");
const MIGRATION_0001_RELAX_BRANCH_FKS_AND_MESSAGE: &str =
    include_str!("migrations/sqlite/0001_relax_branch_fks_and_message.sql");
const MIGRATION_0002_RELAX_COMMITS_PARENT_HASH_FK: &str =
    include_str!("migrations/sqlite/0002_relax_commits_parent_hash_fk.sql");
const MIGRATION_0003_STAT_CACHE: &str = include_str!("migrations/sqlite/0003_stat_cache.sql");
const MIGRATION_0004_STAT_CACHE_CTIME: &str =
    include_str!("migrations/sqlite/0004_stat_cache_ctime.sql");
const MIGRATION_0005_MERGE_PARENT_INDEX: &str =
    include_str!("migrations/sqlite/0005_merge_parent_index.sql");
const MIGRATION_0006_DROP_REDUNDANT_TREE_ENTRIES_INDEX: &str =
    include_str!("migrations/sqlite/0006_drop_redundant_tree_entries_index.sql");
const MIGRATION_0007_BLOBS_CODEC: &str = include_str!("migrations/sqlite/0007_blobs_codec.sql");
const MIGRATION_0008_TREES_CONTENT: &str = include_str!("migrations/sqlite/0008_trees_content.sql");
const MIGRATION_0009_RELAX_BLOB_CHUNKS_FK: &str =
    include_str!("migrations/sqlite/0009_relax_blob_chunks_fk.sql");
const MIGRATION_0010_BRANCH_CLOSE_REASON: &str =
    include_str!("migrations/sqlite/0010_branch_close_reason.sql");
const MIGRATION_0011_SERVE_MAPPING_PROOFS: &str =
    include_str!("migrations/sqlite/0011_serve_mapping_proofs.sql");

/// SQLite-backed repository for local storage
pub struct SqliteRepository {
    conn: Mutex<Connection>,
    /// For reading objects while `conn` is busy on another thread.
    readers: ReaderPool,
    /// Whole-tree flattens served through this handle
    /// ([`Repository::walk_tree`], and [`Repository::get_manifest`], which
    /// goes through it). Each one reads every directory of a tree, so
    /// commands with a "loads HEAD once" budget assert on it in tests.
    tree_flattens: AtomicU64,
    /// Individual tree objects read through this handle
    /// ([`Repository::get_tree`]) — what any flatten, however it is spelled,
    /// is made of.
    tree_reads: AtomicU64,
    /// Where an [`SqliteRepository::open_history`] repository was opened.
    history: Option<PathBuf>,
    /// The codec for the stored [`MetadataKey::EncryptedPaths`], built on
    /// first use and dropped when that key changes. Outer `None`: not built.
    codec: Mutex<Option<StoredCodec>>,
}

type StoredCodec = Option<std::sync::Arc<dyn crate::crypt::WorktreeCodec>>;

/// Spare read-only connections, opened as threads need them. Objects are
/// content-addressed and immutable, so one found on any connection is the one
/// asked for; only "not stored" depends on which transaction looks.
struct ReaderPool {
    path: Option<PathBuf>,
    idle: Mutex<Vec<Connection>>,
    opened: AtomicU64,
}

impl ReaderPool {
    /// More would only wait for each other in the page cache.
    const MAX: u64 = 8;

    /// No spare connections: in-memory and pinned-snapshot repositories.
    fn none() -> Self {
        Self {
            path: None,
            idle: Mutex::new(Vec::new()),
            opened: AtomicU64::new(0),
        }
    }

    fn of(db_path: &Path) -> Self {
        Self {
            path: Some(db_path.to_path_buf()),
            ..Self::none()
        }
    }

    /// What `read` finds on a spare connection. `None` when it finds nothing,
    /// fails, or no connection is to be had: the caller asks its own.
    fn find<T>(&self, read: impl Fn(&Connection) -> Result<Option<T>>) -> Option<T> {
        let path = self.path.as_ref()?;
        let idle = self.idle.lock().unwrap().pop();
        let conn = match idle {
            Some(conn) => conn,
            None => {
                if self.opened.fetch_add(1, Ordering::Relaxed) >= Self::MAX {
                    self.opened.fetch_sub(1, Ordering::Relaxed);
                    return None;
                }
                let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
                let conn = Connection::open_with_flags(path, flags).ok()?;
                conn.busy_timeout(std::time::Duration::from_secs(5)).ok()?;
                let _ =
                    conn.execute_batch("PRAGMA cache_size = -32768; PRAGMA mmap_size = 268435456;");
                conn
            }
        };
        let found = read(&conn).ok().flatten();
        self.idle.lock().unwrap().push(conn);
        found
    }
}

/// One row per migration. New migrations append to `MIGRATIONS` below; what an
/// existing entry does is immutable once shipped. The SQL never opens a
/// transaction or sets a pragma: [`apply_migrations`] does both.
struct Migration {
    version: &'static str,
    sql: &'static str,
}

/// Canonical ordering of migrations. Migrations 001..011 were squashed into
/// `0000_baseline` on 2026-05-05; the `migration_already_applied` heuristic
/// recognises previously-migrated repositories and marks the baseline as
/// applied without re-running its DDL.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: "0000_baseline",
        sql: MIGRATION_BASELINE,
    },
    Migration {
        version: "0001_relax_branch_fks_and_message",
        sql: MIGRATION_0001_RELAX_BRANCH_FKS_AND_MESSAGE,
    },
    Migration {
        version: "0002_relax_commits_parent_hash_fk",
        sql: MIGRATION_0002_RELAX_COMMITS_PARENT_HASH_FK,
    },
    Migration {
        version: "0003_stat_cache",
        sql: MIGRATION_0003_STAT_CACHE,
    },
    Migration {
        version: "0004_stat_cache_ctime",
        sql: MIGRATION_0004_STAT_CACHE_CTIME,
    },
    Migration {
        version: "0005_merge_parent_index",
        sql: MIGRATION_0005_MERGE_PARENT_INDEX,
    },
    Migration {
        version: "0006_drop_redundant_tree_entries_index",
        sql: MIGRATION_0006_DROP_REDUNDANT_TREE_ENTRIES_INDEX,
    },
    Migration {
        version: "0007_blobs_codec",
        sql: MIGRATION_0007_BLOBS_CODEC,
    },
    Migration {
        version: "0008_trees_content",
        sql: MIGRATION_0008_TREES_CONTENT,
    },
    Migration {
        version: "0009_relax_blob_chunks_fk",
        sql: MIGRATION_0009_RELAX_BLOB_CHUNKS_FK,
    },
    Migration {
        version: "0010_branch_close_reason",
        sql: MIGRATION_0010_BRANCH_CLOSE_REASON,
    },
    Migration {
        version: "0011_serve_mapping_proofs",
        sql: MIGRATION_0011_SERVE_MAPPING_PROOFS,
    },
    Migration {
        version: "0012_pending_branch_description",
        sql: include_str!("migrations/sqlite/0012_pending_branch_description.sql"),
    },
    Migration {
        version: "0013_branch_description_generation",
        sql: include_str!("migrations/sqlite/0013_branch_description_generation.sql"),
    },
    Migration {
        version: "0014_change_captures",
        sql: include_str!("migrations/sqlite/0014_change_captures.sql"),
    },
    Migration {
        version: "0015_serve_published_objects",
        sql: include_str!("migrations/sqlite/0015_serve_published_objects.sql"),
    },
    Migration {
        version: "0016_serve_stage_objects",
        sql: include_str!("migrations/sqlite/0016_serve_stage_objects.sql"),
    },
    Migration {
        version: "0017_tag_releases",
        sql: include_str!("migrations/sqlite/0017_tag_releases.sql"),
    },
    Migration {
        version: "0018_drop_tags_commit_fk",
        sql: include_str!("migrations/sqlite/0018_drop_tags_commit_fk.sql"),
    },
    Migration {
        version: "0019_drop_change_captures",
        sql: include_str!("migrations/sqlite/0019_drop_change_captures.sql"),
    },
    Migration {
        version: CHUNK_CODEC_MIGRATION,
        sql: include_str!("migrations/sqlite/0020_chunk_codec.sql"),
    },
];

/// The last migration that added something reads use. A read-only connection
/// can't migrate, so it refuses a repository without these. Later ones only
/// concern tags and tables nothing reads, and `chunks.codec`, which it can do
/// without (see [`SqliteRepository::open_read_only_with`]).
const LAST_MIGRATION_READS_NEED: &str = "0013_branch_description_generation";

const CHUNK_CODEC_MIGRATION: &str = "0020_chunk_codec";

/// zstd level for at-rest compression. 3 is the default — fast, and tree
/// content / source blobs are highly compressible, so a higher level buys
/// little for the per-write cost during bulk import.
const ZSTD_LEVEL: i32 = 3;

/// A commit that lists at least this many changed files has them read in
/// parts.
const LONG_FILE_LIST: i64 = 20_000;
const LONG_FILE_LIST_PARTS: i64 = 8;

/// `blobs.codec` markers.
const CODEC_RAW: i64 = 0;
const CODEC_ZSTD: i64 = 1;

fn zstd_compress(data: &[u8]) -> Result<Vec<u8>> {
    zstd::encode_all(data, ZSTD_LEVEL)
        .map_err(|e| OakError::Database(format!("zstd compress: {e}")))
}

fn zstd_decompress(data: &[u8]) -> Result<Vec<u8>> {
    zstd::decode_all(data).map_err(|e| OakError::Database(format!("zstd decompress: {e}")))
}

/// The line for `name` in a tree's canonical listing, whose lines are
/// `kind\tname\thash\tmode`. They are sorted by name, so bisect; a listing in
/// another order is read through.
fn find_tree_line<'a>(listing: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    fn name_of(line: &[u8]) -> &[u8] {
        line.split(|b| *b == b'\t').nth(1).unwrap_or_default()
    }
    let (mut low, mut high) = (0, listing.len());
    while low < high {
        let middle = low + (high - low) / 2;
        let start = listing[low..middle]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(low, |at| low + at + 1);
        let end = listing[middle..high]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(high, |at| middle + at);
        let line = &listing[start..end];
        match name_of(line).cmp(name) {
            std::cmp::Ordering::Equal => return Some(line),
            std::cmp::Ordering::Less => low = end + 1,
            std::cmp::Ordering::Greater => high = start.saturating_sub(1).max(low),
        }
    }
    listing
        .split(|b| *b == b'\n')
        .find(|line| name_of(line) == name)
}

/// Decompress a stored tree row. A manifest walk reads one row per directory,
/// and [`zstd_decompress`] builds a fresh decompression context per call,
/// which costs several times the decode itself on rows this small. Reuse one
/// context and output buffer per thread. Tree frames don't record their
/// decoded size, so the buffer grows on demand; rows past `MAX_REUSED` (or
/// corrupt ones) go through the streaming decoder, which reports the error.
fn zstd_decompress_tree(data: &[u8]) -> Result<Vec<u8>> {
    with_tree_bytes(data, |raw| Ok(raw.to_vec()))
}

/// [`zstd_decompress_tree`] for a reader that needs the bytes only once.
fn with_tree_bytes<T>(data: &[u8], read: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    use std::cell::RefCell;
    const INITIAL: usize = 64 * 1024;
    const KEEP: usize = 1024 * 1024;
    const MAX_REUSED: usize = 16 * 1024 * 1024;
    thread_local! {
        static TREE_DECODER: RefCell<Option<(zstd::bulk::Decompressor<'static>, Vec<u8>)>> =
            const { RefCell::new(None) };
    }
    // An empty row is an incomplete frame to the streaming decoder but
    // decodes to nothing in bulk; keep the streaming decoder's error.
    if data.is_empty() {
        return read(&zstd_decompress(data)?);
    }
    TREE_DECODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let decoder = zstd::bulk::Decompressor::new()
                .map_err(|e| OakError::Database(format!("zstd decompress: {e}")))?;
            *slot = Some((decoder, Vec::with_capacity(INITIAL)));
        }
        let (decoder, buf) = slot.as_mut().expect("decoder initialized above");
        loop {
            buf.clear();
            match decoder.decompress_to_buffer(data, buf) {
                Ok(_) => {
                    let result = read(buf);
                    if buf.capacity() > KEEP {
                        *buf = Vec::with_capacity(INITIAL);
                    }
                    return result;
                }
                Err(_) if buf.capacity() < MAX_REUSED => buf.reserve(buf.capacity() * 4),
                Err(_) => return read(&zstd_decompress(data)?),
            }
        }
    })
}

/// Encode blob content for storage: zstd when it actually shrinks, else raw.
/// Returns the bytes to store and the codec marker. Hashing is always over the
/// plaintext, so this choice never affects a blob's content-addressed identity.
fn encode_blob(content: &[u8]) -> Result<(std::borrow::Cow<'_, [u8]>, i64)> {
    let compressed = zstd_compress(content)?;
    if compressed.len() < content.len() {
        Ok((std::borrow::Cow::Owned(compressed), CODEC_ZSTD))
    } else {
        Ok((std::borrow::Cow::Borrowed(content), CODEC_RAW))
    }
}

/// The time a file made in `dir` now gets, by making one.
fn file_clock(dir: &Path) -> Option<i64> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(format!(
        "clock-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let modified = std::fs::File::create_new(&path)
        .and_then(|file| file.metadata())
        .and_then(|metadata| metadata.modified());
    let _ = std::fs::remove_file(&path);
    let since_epoch = modified.ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since_epoch.as_nanos() as i64)
}

/// [`decode_blob`] for a stored row, whose size is known: one decompression
/// context serves every blob a thread reads. A row that doesn't decode to its
/// size that way, or is large, goes through [`decode_blob`].
fn decode_stored_blob(content: Vec<u8>, size: u64, codec: i64) -> Result<Vec<u8>> {
    use std::cell::RefCell;
    const MAX_REUSED: u64 = 16 * 1024 * 1024;
    thread_local! {
        static DECODER: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
            const { RefCell::new(None) };
    }
    if codec == CODEC_ZSTD && !content.is_empty() && size <= MAX_REUSED {
        let decoded = DECODER.with_borrow_mut(|slot| {
            if slot.is_none() {
                *slot = zstd::bulk::Decompressor::new().ok();
            }
            slot.as_mut()?.decompress(&content, size as usize).ok()
        });
        if let Some(decoded) = decoded.filter(|decoded| decoded.len() as u64 == size) {
            return Ok(decoded);
        }
    }
    decode_blob(content, codec)
}

/// Decode stored blob content given its codec marker.
fn decode_blob(content: Vec<u8>, codec: i64) -> Result<Vec<u8>> {
    if codec == CODEC_ZSTD {
        zstd_decompress(&content)
    } else {
        Ok(content)
    }
}

/// Read the repository's configured content-addressing [`HashFormat`].
fn read_hash_format(conn: &Connection) -> Result<HashFormat> {
    // Asked before every tree lookup: parsing the statement each time cost
    // more than the lookup itself.
    let value: Option<String> = conn
        .prepare_cached("SELECT value FROM metadata WHERE key = ?1")
        .and_then(|mut stmt| {
            stmt.query_row(params![MetadataKey::HashFormat.as_str()], |row| row.get(0))
                .optional()
        })
        .map_err(|e| OakError::Database(e.to_string()))?;
    HashFormat::from_metadata(value.as_deref())
}

/// Insert a tree in the new on-disk format (migration 0008): its canonical hash
/// preimage, zstd-compressed, as a single `trees.content` row — no per-entry
/// `tree_entries` rows. `conn` may be a plain connection, a transaction, or a
/// savepoint (all deref to `Connection`).
fn insert_tree_row(conn: &Connection, tree: &Tree) -> Result<()> {
    insert_tree_row_as(conn, tree, read_hash_format(conn)?)
}

/// [`insert_tree_row`] with the hash format already read, for a caller whose
/// write transaction must not begin with a read (see [`BulkImporter`]).
fn insert_tree_row_as(conn: &Connection, tree: &Tree, format: HashFormat) -> Result<()> {
    for e in &tree.entries {
        crate::validate_entry_name(&e.name)?;
    }
    let bytes = if tree
        .entries
        .windows(2)
        .all(|pair| pair[0].name < pair[1].name)
    {
        tree.canonical_bytes()
    } else {
        let mut sorted = tree.entries.clone();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(duplicate) = sorted
            .windows(2)
            .find(|pair| pair[0].name == pair[1].name)
            .map(|pair| pair[0].name.as_str())
        {
            return Err(OakError::InvalidPath(format!(
                "duplicate tree entry name {duplicate:?}"
            )));
        }
        Tree {
            hash: tree.hash.clone(),
            entries: sorted,
        }
        .canonical_bytes()
    };
    let actual_hash = crate::hash_format::hash_tree(format, &bytes);
    if actual_hash != tree.hash {
        return Err(OakError::InvalidHash(format!(
            "tree {} does not match content hash {}",
            tree.hash, actual_hash
        )));
    }
    let content = zstd_compress(&bytes)?;
    let mut stmt = conn
        .prepare_cached("INSERT OR IGNORE INTO trees (hash, content) VALUES (?1, ?2)")
        .map_err(|e| OakError::Database(e.to_string()))?;
    stmt.execute(params![actual_hash.as_str(), content])
        .map_err(|e| OakError::Database(e.to_string()))?;
    Ok(())
}

/// Read a legacy tree (one stored as `tree_entries` rows, i.e. `trees.content`
/// is NULL). Used as the fallback path in `get_tree` for repos written before
/// migration 0008 / not yet compacted.
fn read_tree_entries(conn: &Connection, hash: &Hash) -> Result<Tree> {
    let mut stmt = conn
        .prepare("SELECT name, kind, hash, mode FROM tree_entries WHERE tree_hash = ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;

    let mut entries: Vec<TreeEntry> = stmt
        .query_map(params![hash.as_str()], |row| {
            let name: String = row.get(0)?;
            let kind_str: String = row.get(1)?;
            let entry_hash: String = row.get(2)?;
            let mode_str: String = row.get(3)?;

            let kind = match kind_str.as_str() {
                "tree" => TreeEntryKind::Tree,
                _ => TreeEntryKind::Blob,
            };
            let mode = match mode_str.as_str() {
                "executable" => FileMode::Executable,
                "symlink" => FileMode::Symlink,
                _ => FileMode::Regular,
            };
            Ok(TreeEntry {
                name,
                kind,
                hash: Hash(entry_hash),
                mode,
                size: None,
            })
        })
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| OakError::Database(e.to_string()))?;

    // Re-sort to match Tree::new canonical ordering (PK guarantees uniqueness,
    // not row order).
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Tree {
        hash: hash.clone(),
        entries,
    })
}

/// Resolve the commit hashes belonging to `branch_name` (oldest-first).
///
/// For `main`, commits always carry `branch_name = 'main'` (since `main` can
/// never be renamed), so the indexed `branch_name` lookup is exact and avoids
/// walking deep trunk histories.
///
/// For non-`main` branches, `commits.branch_name` is an immutable hashed field
/// (the origin branch name at commit time) and is never rewritten on rename.
/// Membership therefore follows first-parent (`parent_hash`) lineage from
/// `branch_heads[branch_name]` down to `main` (or a stacked parent branch's
/// head). When no `branch_heads` row exists for `branch_name`, falls back to
/// `commits.branch_name` while excluding commits owned by another branch's
/// lineage (preserving compatibility with headless test fixtures without
/// leaking renamed commits onto a reused branch name).
fn branch_lineage_hashes(conn: &Connection, branch_name: &str) -> Result<Vec<String>> {
    if branch_name == crate::DEFAULT_BRANCH {
        let mut stmt = conn
            .prepare_cached(
                "SELECT hash FROM commits WHERE branch_name = ?1 ORDER BY timestamp ASC",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let hashes: Vec<String> = stmt
            .query_map(params![branch_name], |row| row.get(0))
            .map_err(|e| OakError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| OakError::Database(e.to_string()))?;
        return Ok(hashes);
    }

    let head: Option<String> = conn
        .query_row(
            "SELECT head_hash FROM branch_heads WHERE branch_name = ?1",
            params![branch_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| OakError::Database(e.to_string()))?;

    if let Some(head_hash) = head {
        let parent_head: Option<String> = conn
            .query_row(
                "SELECT bh.head_hash FROM branches b \
                 JOIN branch_heads bh ON bh.branch_name = b.parent_branch \
                 WHERE b.name = ?1 AND b.parent_branch IS NOT NULL AND b.parent_branch <> ?2",
                params![branch_name, crate::DEFAULT_BRANCH],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;
        return walk_first_parent_lineage(conn, &head_hash, parent_head.as_deref());
    }

    // No `branch_heads` row for `branch_name`: fall back to `commits.branch_name`,
    // excluding commits reachable from any other non-`main` branch head.
    let mut stmt = conn
        .prepare_cached("SELECT hash FROM commits WHERE branch_name = ?1 ORDER BY timestamp ASC")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let candidates: Vec<String> = stmt
        .query_map(params![branch_name], |row| row.get(0))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| OakError::Database(e.to_string()))?;
    drop(stmt);

    if candidates.is_empty() {
        return Ok(candidates);
    }

    let mut heads_stmt = conn
        .prepare_cached("SELECT head_hash FROM branch_heads WHERE branch_name <> ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let other_heads: Vec<String> = heads_stmt
        .query_map(params![crate::DEFAULT_BRANCH], |row| row.get(0))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| OakError::Database(e.to_string()))?;
    drop(heads_stmt);

    if other_heads.is_empty() {
        return Ok(candidates);
    }

    let mut owned_by_other = HashSet::new();
    for other_head in other_heads {
        for h in walk_first_parent_lineage(conn, &other_head, None)? {
            owned_by_other.insert(h);
        }
    }
    Ok(candidates
        .into_iter()
        .filter(|h| !owned_by_other.contains(h))
        .collect())
}

fn walk_first_parent_lineage(
    conn: &Connection,
    head_hash: &str,
    stop_hash: Option<&str>,
) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare_cached("SELECT branch_name, parent_hash FROM commits WHERE hash = ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let mut visited = HashSet::new();
    let mut lineage = Vec::new();
    let mut current = Some(head_hash.to_string());
    while let Some(hash) = current {
        if stop_hash.is_some_and(|stop| stop == hash) || !visited.insert(hash.clone()) {
            break;
        }
        let row: Option<(String, Option<String>)> = stmt
            .query_row(params![hash.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;
        let Some((commit_branch, parent_hash)) = row else {
            break;
        };
        if commit_branch == crate::DEFAULT_BRANCH {
            break;
        }
        lineage.push(hash);
        current = parent_hash;
    }
    lineage.reverse();
    Ok(lineage)
}

/// A row of `branch_name, parent_hash, merge_parent_hash, manifest_hash`.
fn commit_links_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CommitLinks> {
    Ok(CommitLinks {
        branch_name: row.get(0)?,
        parent_hash: row.get::<_, Option<String>>(1)?.map(Hash),
        merge_parent_hash: row.get::<_, Option<String>>(2)?.map(Hash),
        manifest_hash: Hash(row.get(3)?),
    })
}

/// The tree in a `trees.content` row, checked against its hash.
fn decode_tree_row(format: HashFormat, hash: &Hash, content: &[u8]) -> Result<Tree> {
    let raw = zstd_decompress_tree(content)?;
    let actual = hash_tree(format, &raw);
    if &actual != hash {
        return Err(OakError::InvalidHash(format!(
            "tree {} does not match stored content hash {}",
            hash, actual
        )));
    }
    Tree::from_canonical_bytes(hash.clone(), &raw)
}

/// One directory of a flatten: its files, and where its subdirectories'
/// files go among them.
enum FlatItem {
    File(ManifestEntry),
    /// Until the directory is read, its path and tree; then its number.
    Unread(String, Hash),
    Directory(usize),
}

fn flat_items(prefix: &str, tree: Tree) -> Vec<FlatItem> {
    tree.entries
        .into_iter()
        .map(|entry| {
            let path = crate::tree::child_path(prefix, &entry.name);
            match entry.kind {
                TreeEntryKind::Blob => FlatItem::File(ManifestEntry {
                    path,
                    blob_hash: entry.hash,
                    mode: entry.mode,
                }),
                TreeEntryKind::Tree => FlatItem::Unread(path, entry.hash),
            }
        })
        .collect()
}

/// [`crate::flatten_tree`] over stored trees, and how many it read. Reading
/// rows needs the connection; decoding and checking them, which is most of the
/// work, doesn't, and goes to other threads once there is enough of it.
fn flatten_stored_tree(conn: &Connection, root: &Hash) -> Result<(Vec<ManifestEntry>, u64)> {
    use std::sync::mpsc;

    /// A directory's number, path, tree and row.
    type Job = (usize, String, Hash, Vec<u8>);
    type Decoded = (usize, Result<Vec<FlatItem>>);
    /// Directories decoded before starting threads.
    const INLINE: usize = 48;
    const THREADS: usize = 4;

    let format = read_hash_format(conn)?;
    let empty_tree_hash = Tree::empty_hash_for(format);

    let mut stmt = conn
        .prepare_cached("SELECT content FROM trees WHERE hash = ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let mut read_row = |hash: &Hash| -> Result<Option<Vec<u8>>> {
        stmt.query_row(params![hash.as_str()], |r| r.get::<_, Option<Vec<u8>>>(0))
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };

    let mut directories: Vec<Vec<FlatItem>> = vec![Vec::new()];
    let mut unread = vec![(0usize, String::new(), root.clone())];
    let mut reads = 0u64;

    std::thread::scope(|scope| -> Result<()> {
        // Number and queue the subdirectories of a decoded directory.
        let place = |number: usize,
                     mut items: Vec<FlatItem>,
                     directories: &mut Vec<Vec<FlatItem>>,
                     unread: &mut Vec<(usize, String, Hash)>| {
            for item in &mut items {
                if let FlatItem::Unread(path, hash) = item {
                    // The empty tree needs no row.
                    if *hash != empty_tree_hash {
                        let path = std::mem::take(path);
                        unread.push((directories.len(), path, hash.clone()));
                    }
                    *item = FlatItem::Directory(directories.len());
                    directories.push(Vec::new());
                }
            }
            directories[number] = items;
        };

        let (decoded_tx, decoded_rx) = mpsc::channel::<Decoded>();
        let mut workers: Vec<mpsc::Sender<Job>> = Vec::new();
        let mut waiting = 0usize;
        loop {
            while let Some((number, prefix, hash)) = unread.pop() {
                reads += 1;
                let Some(content) = read_row(&hash)? else {
                    let tree = read_tree_entries(conn, &hash)?;
                    let items = flat_items(&prefix, tree);
                    place(number, items, &mut directories, &mut unread);
                    continue;
                };
                if reads as usize <= INLINE {
                    let items = flat_items(&prefix, decode_tree_row(format, &hash, &content)?);
                    place(number, items, &mut directories, &mut unread);
                    continue;
                }
                if workers.is_empty() {
                    for _ in 0..THREADS {
                        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
                        let decoded = decoded_tx.clone();
                        scope.spawn(move || {
                            for (number, prefix, hash, content) in jobs_rx {
                                let items = decode_tree_row(format, &hash, &content)
                                    .map(|tree| flat_items(&prefix, tree));
                                if decoded.send((number, items)).is_err() {
                                    return;
                                }
                            }
                        });
                        workers.push(jobs_tx);
                    }
                }
                let worker = &workers[reads as usize % workers.len()];
                if worker.send((number, prefix, hash, content)).is_err() {
                    return Err(OakError::Database("a tree decoder stopped".to_string()));
                }
                waiting += 1;
                while let Ok((number, items)) = decoded_rx.try_recv() {
                    waiting -= 1;
                    place(number, items?, &mut directories, &mut unread);
                }
            }
            if waiting == 0 {
                return Ok(());
            }
            let (number, items) = decoded_rx
                .recv()
                .map_err(|_| OakError::Database("the tree decoders stopped".to_string()))?;
            waiting -= 1;
            place(number, items?, &mut directories, &mut unread);
        }
    })?;

    fn collect(number: usize, directories: &mut [Vec<FlatItem>], out: &mut Vec<ManifestEntry>) {
        for item in std::mem::take(&mut directories[number]) {
            match item {
                FlatItem::File(entry) => out.push(entry),
                FlatItem::Directory(number) => collect(number, directories, out),
                FlatItem::Unread(..) => {}
            }
        }
    }
    let mut entries = Vec::with_capacity(directories.iter().map(Vec::len).sum());
    collect(0, &mut directories, &mut entries);
    Ok((entries, reads))
}

/// A group of writes that lands as one, opened by [`begin_write`]. Dropped
/// without [`WriteTxn::commit`], it rolls back.
enum WriteTxn<'c> {
    /// Its own transaction.
    Own(rusqlite::Transaction<'c>),
    /// Part of a transaction already open on this connection, such as a
    /// pull's bulk ingest, where SQLite refuses another `BEGIN`.
    Nested(rusqlite::Savepoint<'c>),
}

impl std::ops::Deref for WriteTxn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            WriteTxn::Own(tx) => tx,
            WriteTxn::Nested(savepoint) => savepoint,
        }
    }
}

impl WriteTxn<'_> {
    fn commit(self) -> Result<()> {
        match self {
            WriteTxn::Own(tx) => tx.commit(),
            WriteTxn::Nested(savepoint) => savepoint.commit(),
        }
        .map_err(|e| OakError::Database(e.to_string()))
    }
}

/// Start a group of writes, waiting for another process's write to finish.
///
/// The write lock is taken here, not at the first write. A transaction that
/// reads first holds a snapshot, and once another process has written, SQLite
/// can't turn that snapshot into a write: it fails at once with "database is
/// locked", without waiting out the busy timeout. So hash and read files
/// before calling this, not after.
fn begin_write(conn: &mut Connection) -> Result<WriteTxn<'_>> {
    if conn.is_autocommit() {
        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map(WriteTxn::Own)
    } else {
        conn.savepoint().map(WriteTxn::Nested)
    }
    .map_err(|e| OakError::Database(e.to_string()))
}

/// Apply a batch of stat-cache changes in one transaction. Files were being
/// stamped `clock` when it was made.
fn write_stat_cache(
    conn: &mut Connection,
    clock: Option<i64>,
    upserts: &[(String, StatCacheEntry)],
    removed: &[String],
) -> Result<()> {
    let tx = begin_write(conn)?;
    {
        let mut upsert = tx
            .prepare(
                "INSERT INTO stat_cache (path, mtime_ns, ctime_ns, size, blob_hash) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(path) DO UPDATE SET
                     mtime_ns = excluded.mtime_ns,
                     ctime_ns = excluded.ctime_ns,
                     size = excluded.size,
                     blob_hash = excluded.blob_hash",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        for (path, entry) in upserts {
            upsert
                .execute(params![
                    path,
                    entry.mtime_ns,
                    entry.ctime_ns,
                    clock.map_or(entry.size, |clock| entry.size_as_of(clock)),
                    entry.blob_hash.as_str()
                ])
                .map_err(|e| OakError::Database(e.to_string()))?;
        }
        let mut delete = tx
            .prepare("DELETE FROM stat_cache WHERE path = ?1")
            .map_err(|e| OakError::Database(e.to_string()))?;
        for path in removed {
            delete
                .execute(params![path])
                .map_err(|e| OakError::Database(e.to_string()))?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn read_stat_cache(conn: &Connection) -> Result<StatCacheRows> {
    let mut stmt = conn
        .prepare("SELECT path, mtime_ns, ctime_ns, size, blob_hash FROM stat_cache")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let mut rows = StatCacheRows::default();
    let mut read = || -> rusqlite::Result<()> {
        let mut stored = stmt.query([])?;
        while let Some(row) = stored.next()? {
            rows.push(StatCacheRow {
                path: row.get_ref(0)?.as_str()?,
                mtime_ns: row.get(1)?,
                ctime_ns: row.get(2)?,
                size: row.get(3)?,
                blob_hash: row.get_ref(4)?.as_str()?,
            });
        }
        Ok(())
    };
    read().map_err(|e| OakError::Database(e.to_string()))?;
    Ok(rows)
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        params![name],
        |row| row.get(0),
    )
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| OakError::Database(e.to_string()))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| OakError::Database(e.to_string()))?;
    while let Some(row) = rows.next().map_err(|e| OakError::Database(e.to_string()))? {
        let name: String = row.get(1).map_err(|e| OakError::Database(e.to_string()))?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Heuristic: has this migration already been applied? A positive result
/// lets the runner record the version without re-executing its DDL — used
/// when an existing repository (created under the pre-squash chain) is
/// opened by a build that only knows about the baseline.
fn migration_already_applied(version: &str, conn: &Connection) -> Result<bool> {
    match version {
        // Baseline is "applied" iff the schema already has the canonical
        // `commits` table — created by the original 001_initial and never
        // dropped, so its presence implies the squashed baseline's effects
        // are already in place.
        "0000_baseline" => {
            table_exists(conn, "commits").map_err(|e| OakError::Database(e.to_string()))
        }
        // 0001 rebuilds `commits`, `branches`, `branch_heads` to drop the
        // strict FKs on branch_name/parent_branch and to make
        // `commits.message` nullable. A freshly-created DB (built from the
        // current `0000_baseline`) already has the relaxed schema, so the
        // migration is a no-op there. Detect that case by checking whether
        // the stored CREATE TABLE for `commits` still has `message TEXT
        // NOT NULL` — the marker of the pre-relax schema.
        "0001_relax_branch_fks_and_message" => {
            let sql: Option<String> = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name='commits'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| OakError::Database(e.to_string()))?;
            // No `commits` table at all means the baseline hasn't run yet;
            // leave to the baseline migration to set up. If `commits` is
            // present and `message` is already nullable, the relax-pass is
            // implicit and we mark this version applied without re-running.
            Ok(sql
                .map(|s| !s.contains("message TEXT NOT NULL"))
                .unwrap_or(false))
        }
        // 0002 rebuilds `commits` to drop the FK on `parent_hash`. The
        // current baseline still has that FK, so a freshly-applied
        // baseline always needs this migration to run; only DBs that have
        // already been migrated (the stored `commits` CREATE TABLE no
        // longer mentions a FOREIGN KEY clause for parent_hash) should
        // mark this version applied without re-running.
        "0002_relax_commits_parent_hash_fk" => {
            let sql: Option<String> = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name='commits'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| OakError::Database(e.to_string()))?;
            Ok(sql
                .map(|s| !s.contains("FOREIGN KEY (parent_hash)"))
                .unwrap_or(false))
        }
        // These migrations are single ADD COLUMN statements. If a repository
        // was already upgraded but missed the corresponding tracker row, the
        // column is the authoritative marker; re-running the ALTER would fail
        // with "duplicate column name" and block opening the repo.
        "0007_blobs_codec" => column_exists(conn, "blobs", "codec"),
        "0008_trees_content" => column_exists(conn, "trees", "content"),
        "0010_branch_close_reason" => column_exists(conn, "branches", "close_reason"),
        CHUNK_CODEC_MIGRATION => column_exists(conn, "chunks", "codec"),
        _ => Ok(false),
    }
}

/// Take out what part of a migration left behind. Versions before 0.140 ran
/// each statement of a migration on its own, so one that was killed midway
/// left some of its changes and no record, and running it again failed with
/// "already exists" on every open. Nothing can have used the partial schema:
/// no open got past it.
///
/// 0012 is the exception. Its column alone let later opens record it, without
/// the UPDATE that marks existing descriptions as unpublished. Running it
/// again at worst keeps a local description until it is seen on the server.
fn undo_partial_migration(version: &str, conn: &Connection) -> Result<()> {
    let columns: &[(&str, &str)] = match version {
        "0012_pending_branch_description" => &[("branches", "description_pending")],
        "0013_branch_description_generation" => &[("branches", "description_generation")],
        "0017_tag_releases" => &[
            ("tags", "title"),
            ("tags", "notes"),
            ("tags", "is_prerelease"),
            ("tags", "finalized"),
            ("tags", "published_at"),
            ("tags", "created_by"),
            ("tags", "revision"),
            ("tags", "synced"),
        ],
        _ => return Ok(()),
    };
    for (table, column) in columns {
        if column_exists(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
                .map_err(|e| OakError::Database(e.to_string()))?;
        }
    }
    if version == "0013_branch_description_generation" {
        conn.execute_batch("DROP TABLE IF EXISTS branch_description_clock")
            .map_err(|e| OakError::Database(e.to_string()))?;
    }
    Ok(())
}

/// The table that records which migrations ran. Before 0.141 it was
/// `schema_migrations`; see [`move_migration_record`].
fn migration_record(conn: &Connection) -> Result<Option<&'static str>> {
    for table in ["migrations", "schema_migrations"] {
        if table_exists(conn, table).map_err(|e| OakError::Database(e.to_string()))? {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// Record migrations in `migrations`, and leave a `schema_migrations` that
/// can't be read.
///
/// Versions before 0.140 open a repository whatever newer migrations it
/// records, and would take a file stored as chunks for a damaged one. Every
/// version reads `schema_migrations` before anything else, so its `version`
/// is computed by an expression that fails, with a message that says what to
/// do. SQLite computes it on reading only, but also on inserting, which is
/// why the column is added after the row.
fn move_migration_record(conn: &Connection) -> Result<()> {
    let record = match migration_record(conn)? {
        Some("migrations") => return Ok(()),
        Some(_) => "ALTER TABLE schema_migrations RENAME TO migrations;",
        None => {
            "CREATE TABLE migrations (
                version TEXT PRIMARY KEY,
                applied_at TEXT NOT NULL DEFAULT (datetime('now')),
                succeeded INTEGER NOT NULL DEFAULT 1
            );"
        }
    };
    conn.execute_batch(&format!(
        "{record}
         CREATE TABLE schema_migrations (succeeded INTEGER NOT NULL);
         INSERT INTO schema_migrations VALUES (1);
         ALTER TABLE schema_migrations ADD COLUMN version TEXT GENERATED ALWAYS AS (
             json_extract('{{}}', 'this repository was upgraded by a newer version of Oak; run oak upgrade')
         ) VIRTUAL;"
    ))
    .map_err(|e| OakError::Database(e.to_string()))
}

/// The migrations `conn` records as applied. Reads only.
fn recorded_migrations(conn: &Connection) -> Result<HashSet<String>> {
    let db = |e: rusqlite::Error| OakError::Database(e.to_string());
    let Some(table) = migration_record(conn)? else {
        return Ok(HashSet::new());
    };
    let mut stmt = conn
        .prepare(&format!("SELECT version FROM {table} WHERE succeeded = 1"))
        .map_err(db)?;
    let rows = stmt.query_map([], |row| row.get(0)).map_err(db)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db)
}

/// Refuse a repository with a migration numbered after the last one here: a
/// newer Oak changed its schema, and writing to it by the old rules could
/// lose work. Names this version doesn't know but numbers it does are from
/// before the baseline was squashed.
fn refuse_newer_schema<'a>(recorded: impl IntoIterator<Item = &'a String>) -> Result<()> {
    let number =
        |version: &str| -> Option<u32> { version.split('_').next().and_then(|n| n.parse().ok()) };
    let known = MIGRATIONS.last().and_then(|m| number(m.version));
    match recorded
        .into_iter()
        .filter(|version| number(version) > known)
        .max()
    {
        Some(version) => Err(OakError::Database(format!(
            "this repository was upgraded by a newer version of Oak ({version}), and this one \
             can't use it safely. Nothing was changed. Run `oak upgrade`, then try again"
        ))),
        None => Ok(()),
    }
}

fn run_migrations(conn: &Connection) -> Result<()> {
    apply_migrations(conn, MIGRATIONS)
}

/// Bring `conn` up to `migrations`, all of them or none. One transaction
/// holds the write lock throughout, so a process killed midway leaves the
/// repository as it was, and another opening it at the same time waits and
/// then finds the work done.
fn apply_migrations(conn: &Connection, migrations: &[Migration]) -> Result<()> {
    let db = |e: rusqlite::Error| OakError::Database(e.to_string());

    // Every open comes through here and nearly always finds nothing to do, so
    // ask once for all migrations, without the write lock.
    let applied = recorded_migrations(conn)?;
    if migrations.iter().all(|m| applied.contains(m.version)) {
        return Ok(());
    }

    // For the table rebuilds; see 0001. Neither can change in a transaction.
    let enforced: bool = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .map_err(db)?;
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA legacy_alter_table = ON;")
        .map_err(db)?;
    let result = (|| {
        conn.execute_batch("BEGIN IMMEDIATE").map_err(db)?;
        apply_missing_migrations(conn, migrations)?;
        conn.execute_batch("COMMIT").map_err(db)
    })();
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    let restored = conn
        .execute_batch(if enforced {
            "PRAGMA legacy_alter_table = OFF; PRAGMA foreign_keys = ON;"
        } else {
            "PRAGMA legacy_alter_table = OFF;"
        })
        .map_err(db);
    result.and(restored)
}

fn apply_missing_migrations(conn: &Connection, migrations: &[Migration]) -> Result<()> {
    let db = |e: rusqlite::Error| OakError::Database(e.to_string());
    // Another process may have got here first; read again under the lock.
    let applied = recorded_migrations(conn)?;
    refuse_newer_schema(&applied)?;
    move_migration_record(conn)?;
    for m in migrations {
        if applied.contains(m.version) {
            continue;
        }
        // Tracker doesn't know about this migration. If the schema already
        // reflects it (squashed baseline running against a database that
        // was migrated under the old per-step chain), mark applied without
        // re-running the DDL.
        if !migration_already_applied(m.version, conn)? {
            undo_partial_migration(m.version, conn)?;
            conn.execute_batch(m.sql).map_err(|e| {
                OakError::Database(format!("migration {} failed: {}", m.version, e))
            })?;
        }
        conn.execute(
            "INSERT INTO migrations (version, succeeded) VALUES (?1, 1)
             ON CONFLICT(version) DO UPDATE SET succeeded = 1",
            params![m.version],
        )
        .map_err(db)?;
    }
    Ok(())
}

/// Restrict a freshly-created repo database to owner-only access (`0600`).
///
/// The repo `oak.db` can hold the user's API token (persisted on `oak clone`
/// / `oak create`), so it must not land at the umask default (typically
/// `0644`, world-readable) inside the working tree — mirroring the `0600`
/// handling of `~/.config/oak/credentials`. No-op on non-Unix; best-effort (a chmod
/// failure must not break opening the repo).
fn harden_db_file_permissions(db_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(db_path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = db_path;
    }
}

/// SQLite can report CANTOPEN when a full filesystem prevents WAL/SHM
/// creation. Consult free space only after that specific failure; permissions
/// and malformed database errors must retain their original diagnosis.
fn sqlite_open_error(path: &Path, error: rusqlite::Error) -> OakError {
    if matches!(&error, rusqlite::Error::SqliteFailure(code, _) if code.code == rusqlite::ErrorCode::DiskFull)
    {
        return OakError::DiskFull {
            path: path.display().to_string(),
        };
    }
    diagnose_open_storage_error(path, OakError::Database(error.to_string()))
}

fn diagnose_open_storage_error(path: &Path, error: OakError) -> OakError {
    let OakError::Database(message) = &error else {
        return error;
    };
    let sqlite_full = message == "database or disk is full";
    let may_be_full = message.starts_with("unable to open database file")
        || message.starts_with("disk I/O error");
    if sqlite_full || (may_be_full && filesystem_is_full(path)) {
        OakError::DiskFull {
            path: path.display().to_string(),
        }
    } else {
        error
    }
}

#[cfg(unix)]
fn filesystem_is_full(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(existing) = path.ancestors().find(|p| p.exists()) else {
        return false;
    };
    let Ok(path) = std::ffi::CString::new(existing.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL terminated and stats points to writable storage.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: statvfs initialized stats on success.
    let stats = unsafe { stats.assume_init() };
    stats.f_bavail == 0
}

#[cfg(not(unix))]
fn filesystem_is_full(_path: &Path) -> bool {
    false
}

/// Buffer between SQLite incremental blob I/O and the decoder.
const STORED_BLOB_READ_BYTES: usize = 1024 * 1024;

/// One open incremental-I/O handle on a `blobs.content` row, together with
/// the read-only connection it belongs to.
///
/// The handle must stay open for the whole stream: SQLite finds an offset in
/// a large row by walking its overflow-page chain, and only an open handle
/// remembers that chain, so re-opening per read makes a sequential read
/// quadratic. A handle borrows its connection, and the repository's own
/// connection sits behind a mutex that must not stay locked between reads,
/// so the stream owns a private read-only connection instead.
struct StoredBlobRows {
    // Field order is drop order: the handle is closed before its connection.
    blob: rusqlite::blob::Blob<'static>,
    _conn: Box<Connection>,
}

// SAFETY: `blob` borrows only `_conn`, which this struct owns exclusively and
// which is never shared, so the pair is used by one thread at a time and may
// move between threads together (`Connection` itself is `Send`).
unsafe impl Send for StoredBlobRows {}

impl StoredBlobRows {
    fn open(db_path: &Path, rowid: i64) -> Result<Self> {
        let conn = Box::new(
            Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| OakError::Database(e.to_string()))?,
        );
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| OakError::Database(e.to_string()))?;
        let blob = conn
            .blob_open(rusqlite::MAIN_DB, "blobs", "content", rowid, true)
            .map_err(|e| OakError::Database(e.to_string()))?;
        // SAFETY: the handle borrows the boxed connection, whose heap address
        // is stable for as long as `_conn` lives; the struct never hands out
        // the connection and drops `blob` first (field order above), so the
        // extended lifetime never outlives the connection it refers to.
        let blob = unsafe {
            std::mem::transmute::<rusqlite::blob::Blob<'_>, rusqlite::blob::Blob<'static>>(blob)
        };
        Ok(Self { blob, _conn: conn })
    }
}

impl std::io::Read for StoredBlobRows {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut self.blob, buf)
    }
}

enum StoredBlobReaderInner {
    Raw(std::io::BufReader<StoredBlobRows>),
    Zstd(Box<zstd::stream::read::Decoder<'static, std::io::BufReader<StoredBlobRows>>>),
}

/// Reader returned by [`SqliteRepository::stored_blob_reader`].
pub struct StoredBlobReader {
    inner: StoredBlobReaderInner,
}

impl std::io::Read for StoredBlobReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            StoredBlobReaderInner::Raw(rows) => rows.read(buf),
            StoredBlobReaderInner::Zstd(decoder) => decoder.read(buf),
        }
    }
}

impl SqliteRepository {
    /// Content-addressing format of this repository (`HashFormat::V1` when unset).
    pub fn hash_format(&self) -> Result<HashFormat> {
        let conn = self.conn.lock().unwrap();
        read_hash_format(&conn)
    }

    /// A stored tree flattened, with the paths it stores.
    fn flatten_stored(&self, root: &Hash) -> Result<Vec<ManifestEntry>> {
        let format = self.hash_format()?;
        if root == &Tree::empty_hash_for(format) {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        Self::with_read_txn(&conn, |conn| {
            let (entries, reads) = flatten_stored_tree(conn, root)?;
            self.tree_reads.fetch_add(reads, Ordering::Relaxed);
            Ok(entries)
        })
    }

    /// Run `f` inside one read transaction when the connection isn't already
    /// in one. In WAL mode every autocommit statement takes and releases the
    /// shared-memory read lock itself, which dominates a loop of point lookups.
    fn with_read_txn<T>(conn: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if !conn.is_autocommit() {
            return f(conn);
        }
        conn.execute_batch("BEGIN DEFERRED")
            .map_err(|e| OakError::Database(e.to_string()))?;
        let result = f(conn);
        let end = conn
            .execute_batch("COMMIT")
            .map_err(|e| OakError::Database(e.to_string()));
        let value = result?;
        end?;
        Ok(value)
    }

    /// Read one immutable object. Threads reading at the same time get
    /// connections of their own instead of waiting for this one.
    fn read_object<T>(&self, read: impl Fn(&Connection) -> Result<Option<T>>) -> Result<Option<T>> {
        if let Ok(conn) = self.conn.try_lock() {
            return read(&conn);
        }
        if let Some(found) = self.readers.find(&read) {
            return Ok(Some(found));
        }
        read(&self.conn.lock().unwrap())
    }

    /// Read a commit's list of changed files in parts, by row id, and return
    /// what `read` makes of each. The commit that added every file of a large
    /// repository lists a million; a history snapshot reads the parts on
    /// several threads.
    fn read_long_file_list<T: Send>(
        &self,
        commit: &Hash,
        read: impl Fn(&Connection, i64, i64) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        let (first, last): (i64, i64) = self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT (SELECT MIN(id) FROM commit_files WHERE commit_hash = ?1),
                        (SELECT MAX(id) FROM commit_files WHERE commit_hash = ?1)",
                params![commit.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        if self.history.is_none() {
            return Ok(vec![read(&self.conn.lock().unwrap(), first, last)?]);
        }
        let step = (last - first) / LONG_FILE_LIST_PARTS + 1;
        std::thread::scope(|scope| {
            let read = &read;
            let parts: Vec<_> = (first..=last)
                .step_by(step as usize)
                .map(|from| {
                    let to = last.min(from + step - 1);
                    scope.spawn(move || {
                        let own = self.another_history();
                        let repo = own.as_ref().unwrap_or(self);
                        let conn = repo.conn.lock().unwrap();
                        read(&conn, from, to)
                    })
                })
                .collect();
            parts
                .into_iter()
                .map(|part| part.join().expect("reading a file list doesn't panic"))
                .collect()
        })
    }

    /// Delete the stored content of `hashes`, with the chunks no other blob
    /// uses. For a scratch store whose content the server already
    /// holds, such as a direct git import between windows; never for a
    /// working repository, where trees still name these blobs.
    pub fn delete_blob_rows(&self, hashes: &[Hash]) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let mut deleted = 0usize;
        {
            let db = |e: rusqlite::Error| OakError::Database(e.to_string());
            let mut chunks = HashSet::new();
            let mut blob = tx
                .prepare_cached("DELETE FROM blobs WHERE hash = ?1")
                .map_err(db)?;
            let mut mapping = tx
                .prepare_cached("DELETE FROM blob_chunks WHERE blob_hash = ?1")
                .map_err(db)?;
            for hash in hashes {
                deleted += blob.execute(params![hash.as_str()]).map_err(db)?;
                chunks.extend(read_mapping(&tx, hash)?.into_iter().map(|chunk| chunk.hash));
                mapping.execute(params![hash.as_str()]).map_err(db)?;
            }
            if !chunks.is_empty() {
                let mut used = tx
                    .prepare("SELECT DISTINCT chunk_hash FROM blob_chunks")
                    .map_err(db)?;
                for hash in used.query_map([], |row| row.get(0)).map_err(db)? {
                    chunks.remove(&Hash(hash.map_err(db)?));
                }
                let mut chunk = tx
                    .prepare_cached("DELETE FROM chunks WHERE hash = ?1")
                    .map_err(db)?;
                for hash in chunks {
                    chunk.execute(params![hash.as_str()]).map_err(db)?;
                }
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Delete the stored `trees` rows of `hashes`. For a scratch store whose
    /// trees the server already holds (a direct git import between windows);
    /// never for a working repository, where commits still name these trees.
    pub fn delete_tree_rows(&self, hashes: &[Hash]) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM trees WHERE hash = ?1")
                .map_err(|e| OakError::Database(e.to_string()))?;
            for hash in hashes {
                deleted += stmt
                    .execute(params![hash.as_str()])
                    .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Delete every `trees` row and give the space back to the file system.
    /// For a scratch store being resumed: its trees are on the server, and
    /// the converter rebuilds the ones it needs.
    pub fn clear_trees_and_vacuum(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("DELETE FROM trees; VACUUM;")
            .map_err(|e| OakError::Database(e.to_string()))
    }

    /// `(size, chunk reference count)` of each stored blob, in order, without
    /// reading blob bytes; `None` for a blob not stored locally. One read
    /// transaction and two cached statements for the whole batch.
    pub fn blob_descriptors(&self, hashes: &[&Hash]) -> Result<Vec<Option<(u64, usize)>>> {
        let conn = self.conn.lock().unwrap();
        Self::with_read_txn(&conn, |conn| {
            let db = |e: rusqlite::Error| OakError::Database(e.to_string());
            let mut size_stmt = conn
                .prepare_cached("SELECT size FROM blobs WHERE hash = ?1")
                .map_err(db)?;
            let mut chunks_stmt = conn
                .prepare_cached("SELECT COUNT(*) FROM blob_chunks WHERE blob_hash = ?1")
                .map_err(db)?;
            hashes
                .iter()
                .map(|hash| {
                    let Some(size) = size_stmt
                        .query_row(params![hash.as_str()], |row| row.get::<_, i64>(0))
                        .optional()
                        .map_err(db)?
                    else {
                        return Ok(None);
                    };
                    let chunk_refs: i64 = chunks_stmt
                        .query_row(params![hash.as_str()], |row| row.get(0))
                        .map_err(db)?;
                    Ok(Some((size as u64, chunk_refs as usize)))
                })
                .collect()
        })
    }

    /// Store blobs whose content the caller has checked against their hashes,
    /// as the bytes they arrived in: a zstd frame, or the content itself.
    pub fn store_encoded_blobs(&self, blobs: &[EncodedBlob]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let db = |e: rusqlite::Error| OakError::Database(e.to_string());
        let mut insert = conn.prepare_cached(BLOB_INSERT_SQL).map_err(db)?;
        for blob in blobs {
            let codec = if blob.zstd { CODEC_ZSTD } else { CODEC_RAW };
            insert
                .execute(params![
                    blob.hash.as_str(),
                    blob.stored,
                    blob.size as i64,
                    codec
                ])
                .map_err(db)?;
        }
        Ok(())
    }

    /// [`store_encoded_blobs`](Self::store_encoded_blobs) for chunks of large
    /// files.
    pub fn store_encoded_chunks(&self, chunks: &[EncodedBlob]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        for chunk in chunks {
            let codec = if chunk.zstd { CODEC_ZSTD } else { CODEC_RAW };
            large_blobs::insert_chunk(&conn, &chunk.hash, &chunk.stored, chunk.size, codec)?;
        }
        Ok(())
    }

    /// Inspect an existing repository in one SQLite read transaction. Does not
    /// create a database, migrate schema, chmod, or change journal mode. Normal
    /// SQLite locking remains enabled (WAL coordination sidecars may be used).
    /// Mutating Repository methods fail on this connection.
    pub fn open_read_only(db_path: &Path) -> Result<Self> {
        Self::open_read_only_with(db_path, "")
    }

    /// [`SqliteRepository::open_read_only`] for commands that walk history:
    /// thousands of small lookups, for which the file is mapped and more of
    /// it kept in memory.
    pub fn open_history(db_path: &Path) -> Result<Self> {
        let mut repo = Self::open_read_only_with(
            db_path,
            "PRAGMA mmap_size = 1073741824; PRAGMA cache_size = -32768;",
        )?;
        repo.history = Some(db_path.to_path_buf());
        Ok(repo)
    }

    /// Another connection to the database [`SqliteRepository::open_history`]
    /// opened, for one more thread to read with. It may see objects stored
    /// since, but none that are different. `None` for other repositories.
    pub fn another_history(&self) -> Option<Self> {
        Self::open_history(self.history.as_ref()?).ok()
    }

    /// [`SqliteRepository::open_read_only`] where nothing can be written, not
    /// even the files SQLite keeps beside the database: a full disk, or a
    /// folder this user may only read. Fails when a write-ahead log is there,
    /// which only an ordinary open can read.
    pub fn open_unwritable(db_path: &Path) -> Result<Self> {
        let mut wal = db_path.as_os_str().to_owned();
        wal.push("-wal");
        if std::fs::metadata(&wal).is_ok_and(|wal| wal.len() > 0) {
            return Err(OakError::Database(
                "changes to the database haven't been written into it yet".into(),
            ));
        }
        let path = db_path
            .to_str()
            .ok_or_else(|| OakError::Database("the path isn't UTF-8".into()))?
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        let conn = Connection::open_with_flags(
            format!("file:{path}?immutable=1"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Self::read_only(conn, "")
    }

    fn open_read_only_with(db_path: &Path, pragmas: &str) -> Result<Self> {
        let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| OakError::Database(e.to_string()))?;
        Self::read_only(conn, pragmas)
    }

    fn read_only(conn: Connection, pragmas: &str) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_millis(100))
            .map_err(|e| OakError::Database(e.to_string()))?;
        conn.execute_batch(pragmas)
            .map_err(|e| OakError::Database(e.to_string()))?;
        conn.execute_batch("BEGIN DEFERRED")
            .map_err(|e| OakError::Database(e.to_string()))?;
        // Pin the read snapshot now. Refuse an unknown/partial schema rather
        // than migrating it or interpreting missing columns as empty state.
        {
            let table = migration_record(&conn)?.unwrap_or("migrations");
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT version, succeeded FROM {table} LIMIT 1000"
                ))
                .map_err(|e| OakError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))
                .map_err(|e| OakError::Database(e.to_string()))?;
            let versions = rows
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| OakError::Database(e.to_string()))?;
            refuse_newer_schema(versions.iter().map(|(version, _)| version))?;
            let recorded = |wanted: &str| versions.iter().any(|(v, ok)| *ok && v == wanted);
            if versions.iter().any(|(_, ok)| !ok)
                || !MIGRATIONS
                    .iter()
                    .take_while(|m| m.version <= LAST_MIGRATION_READS_NEED)
                    .all(|m| recorded(m.version))
            {
                return Err(OakError::Database(
                    "this repository was last used by an older version of Oak. \
                     Run `oak status` to upgrade it, then try again"
                        .into(),
                ));
            }
            // A repository not upgraded yet has no compressed chunks. Give
            // its table the column the queries name.
            if !recorded(CHUNK_CODEC_MIGRATION) {
                conn.execute_batch(
                    "CREATE TEMP VIEW chunks AS SELECT hash, content, size, 0 AS codec FROM main.chunks",
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }
        Ok(Self {
            conn: Mutex::new(conn),
            // Every read sees the one pinned snapshot.
            readers: ReaderPool::none(),
            tree_flattens: AtomicU64::new(0),
            tree_reads: AtomicU64::new(0),
            history: None,
            codec: Mutex::new(None),
        })
    }

    /// Open or create a SQLite repository at the given path
    pub fn open(db_path: &Path) -> Result<Self> {
        (|| -> Result<Self> {
            let conn = Connection::open(db_path).map_err(|e| sqlite_open_error(db_path, e))?;
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .map_err(|e| sqlite_open_error(db_path, e))?;
            // Before anything below writes.
            refuse_newer_schema(&recorded_migrations(&conn)?)?;
            harden_db_file_permissions(db_path);

            // Enable WAL mode for concurrent multi-process access, and tune
            // page cache / temp storage / mmap for large-repo workloads while
            // preserving default `PRAGMA synchronous=FULL` durability.
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA cache_size=-32768;
                 PRAGMA temp_store=MEMORY;
                 PRAGMA mmap_size=268435456;",
            )
            .map_err(|e| sqlite_open_error(db_path, e))?;

            run_migrations(&conn)?;

            Ok(SqliteRepository {
                conn: Mutex::new(conn),
                readers: ReaderPool::of(db_path),
                tree_flattens: AtomicU64::new(0),
                tree_reads: AtomicU64::new(0),
                history: None,
                codec: Mutex::new(None),
            })
        })()
        .map_err(|error| diagnose_open_storage_error(db_path, error))
    }

    /// A sequential reader over a stored blob's plaintext that never holds
    /// the whole blob: the stored row is read through SQLite incremental
    /// blob I/O on a private read-only connection (the repository's own
    /// connection is not locked while the stream is open) and zstd rows are
    /// decoded as a stream. It reads committed state. Returns the blob's
    /// declared size with the reader, or `None` when the blob has no
    /// content of its own: it isn't stored, or is stored as chunks
    /// ([`Repository::blob_reader`] reads either). The caller verifies the
    /// bytes against the hash.
    pub fn stored_blob_reader(&self, hash: &Hash) -> Result<Option<(u64, StoredBlobReader)>> {
        let row: Option<(i64, i64, i64)> = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "SELECT rowid, size, codec FROM blobs WHERE hash = ?1",
                params![hash.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?
        };
        let Some((rowid, size, codec)) = row.filter(|(_, _, codec)| *codec != CODEC_CHUNKS) else {
            return Ok(None);
        };
        let rows = std::io::BufReader::with_capacity(
            STORED_BLOB_READ_BYTES,
            StoredBlobRows::open(&self.database_path()?, rowid)?,
        );
        let inner = if codec == CODEC_ZSTD {
            StoredBlobReaderInner::Zstd(Box::new(
                zstd::stream::read::Decoder::with_buffer(rows)
                    .map_err(|e| OakError::Database(format!("zstd decompress: {e}")))?,
            ))
        } else {
            StoredBlobReaderInner::Raw(rows)
        };
        Ok(Some((size as u64, StoredBlobReader { inner })))
    }

    pub fn database_path(&self) -> Result<PathBuf> {
        let conn = self.conn.lock().unwrap();
        conn.path()
            .map(PathBuf::from)
            .ok_or_else(|| OakError::Database("repository is not file-backed".to_string()))
    }

    ///
    /// The server's PostgreSQL schema is more permissive than the client's
    /// SQLite schema: `parent_branch` and `parent_hash` are unenforced on the
    /// server but FK-checked here. Bulk imports (e.g. `oak clone`) need to relax
    /// enforcement so that legitimate server data — branches whose parent has
    /// been deleted, or commits whose timestamp ordering doesn't match
    /// topology — can be ingested. Always re-enable after the bulk load so
    /// subsequent normal operations stay validated.
    pub fn set_foreign_keys(&self, enabled: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let pragma = if enabled {
            "PRAGMA foreign_keys=ON;"
        } else {
            "PRAGMA foreign_keys=OFF;"
        };
        conn.execute_batch(pragma)
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Reconcile cached metadata with a remote row, retaining pending local descriptions.
    ///
    /// `store_branch` is insert-only because local callers often create a
    /// placeholder branch row before later local edits. Remote refresh paths
    /// refresh lifecycle fields, but a locally edited description remains owned
    /// by the user until observed/published remotely with that exact value.
    /// Returns false when a newer local generation fenced out this response's
    /// description. Lifecycle reconciliation still follows the caller policy.
    pub fn upsert_branch_metadata_at_generation(
        &self,
        branch: &Branch,
        observed_generation: i64,
    ) -> Result<bool> {
        self.reconcile_branch_metadata(branch, true, observed_generation)
    }

    /// Pull preserves existing local lifecycle decisions (e.g. an unsynced
    /// close) while refreshing descriptions that have no pending local edit.
    /// The parent branch is the exception: the server owns it, so a non-null
    /// remote parent always wins.
    /// Returns false if the response predates this branch's local generation.
    pub fn reconcile_pulled_branch_metadata(
        &self,
        branch: &Branch,
        observed_generation: i64,
    ) -> Result<bool> {
        self.reconcile_branch_metadata(branch, false, observed_generation)
    }

    /// Capture before issuing a remote metadata request; never reconstruct this
    /// token from local state after the response arrives.
    pub fn description_generation(&self) -> Result<i64> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT generation FROM branch_description_clock WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(|error| OakError::Database(error.to_string()))
    }

    fn reconcile_branch_metadata(
        &self,
        branch: &Branch,
        refresh_lifecycle: bool,
        observed_generation: i64,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let generation = advance_description_generation(&tx)?;
        let fresh = tx
            .query_row(
                "SELECT description_generation <= ?2 FROM branches WHERE name = ?1",
                params![branch.name, observed_generation],
                |row| row.get::<_, bool>(0),
            )
            .optional()
            .map_err(|error| OakError::Database(error.to_string()))?
            .unwrap_or(true);
        tx.execute(
            "INSERT INTO branches (name, description, parent_branch, status, close_reason, created_at, description_generation) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?9) \
             ON CONFLICT(name) DO UPDATE SET \
               description = CASE WHEN branches.description_generation <= ?8 AND branches.description_pending = 0 THEN excluded.description ELSE branches.description END, \
               description_pending = CASE WHEN branches.description_generation <= ?8 AND branches.description IS excluded.description THEN 0 ELSE branches.description_pending END, \
               description_generation = CASE WHEN branches.description_generation <= ?8 AND (branches.description_pending = 0 OR branches.description IS excluded.description) THEN ?9 ELSE branches.description_generation END, \
               parent_branch = CASE WHEN ?7 OR excluded.parent_branch IS NOT NULL THEN excluded.parent_branch ELSE branches.parent_branch END, \
               status = CASE WHEN ?7 THEN excluded.status ELSE branches.status END, \
               close_reason = CASE WHEN ?7 THEN excluded.close_reason ELSE branches.close_reason END, \
               created_at = CASE WHEN ?7 THEN excluded.created_at ELSE branches.created_at END",
            params![
                branch.name,
                branch.description,
                branch.parent_branch,
                branch.status.as_str(),
                branch.close_reason.as_ref().map(|r| r.as_str()),
                branch.created_at.to_rfc3339(),
                refresh_lifecycle,
                observed_generation,
                generation,
            ],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.commit()?;
        Ok(fresh)
    }

    /// A description edited locally (or predating synchronization tracking)
    /// must not be replaced by a differing remote value.
    pub fn branch_description_pending(&self, name: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT description_pending != 0 FROM branches WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .optional()
        .map(|value| value.unwrap_or(false))
        .map_err(|error| OakError::Database(error.to_string()))
    }

    /// Begin a relaxed-durability transaction for a bulk ingest (clone / pull).
    ///
    /// Lowers `synchronous` to `NORMAL` and opens a transaction, so the many
    /// per-object INSERTs that follow commit as a batch instead of fsync-ing
    /// once per statement. The default `synchronous=FULL` in WAL mode fsyncs
    /// on every auto-commit, and the clone ingest writes each chunk, blob,
    /// `blob_chunks` row, tree, and commit as its own statement — so that
    /// per-statement fsync dominates clone time on repos with many files.
    /// Subsequent `store_*` calls join this open transaction (SQLite leaves
    /// auto-commit mode while a manual `BEGIN` is active).
    ///
    /// Pair with [`Self::bulk_flush`] (called periodically to bound WAL
    /// growth on a large import) and exactly one of [`Self::bulk_commit`] /
    /// [`Self::bulk_rollback`]. Single-writer only: the caller must not issue
    /// writes through another handle to the same database while the batch is
    /// open, or that write will silently join — and ride the fate of — this
    /// transaction. Other processes can't write while it is open either, so
    /// [`Self::bulk_pause`] it before waiting on the network.
    pub fn bulk_begin(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        // Immediate for the reason given at `begin_write`: an ingest looks up
        // what it already has before it stores anything.
        conn.execute_batch("PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;")
            .map_err(|e| {
                let _ = conn.execute_batch("PRAGMA synchronous=FULL;");
                OakError::Database(e.to_string())
            })
    }

    /// Commit the current bulk batch and immediately open the next, so a long
    /// import doesn't accumulate its entire dataset in the WAL before a single
    /// final commit. Cheap under `synchronous=NORMAL` — no fsync until the
    /// next checkpoint.
    pub fn bulk_flush(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("COMMIT; BEGIN IMMEDIATE;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Commit the current bulk batch and let other processes write until
    /// [`Self::bulk_resume`], keeping the relaxed durability.
    pub fn bulk_pause(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("COMMIT;")
            .map_err(|e| OakError::Database(e.to_string()))
    }

    /// Open the next bulk batch after [`Self::bulk_pause`].
    pub fn bulk_resume(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| OakError::Database(e.to_string()))
    }

    /// Commit the bulk transaction and restore full durability.
    pub fn bulk_commit(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("COMMIT; PRAGMA synchronous=FULL;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Roll back an in-flight bulk transaction and restore full durability.
    /// Best-effort, for the error path so a failed import doesn't leave a
    /// dangling transaction or a half-applied batch behind.
    pub fn bulk_rollback(&self) {
        if let Ok(conn) = self.conn.lock() {
            // Fails harmlessly when no batch is open (paused, or a `BEGIN`
            // that timed out).
            let _ = conn.execute_batch("ROLLBACK;");
            let _ = conn.execute_batch("PRAGMA synchronous=FULL;");
        }
    }

    /// Begin a normal durable write transaction.
    ///
    /// Unlike [`Self::bulk_begin`], this deliberately leaves SQLite's
    /// durability pragmas alone. Use it for small publication steps where the
    /// caller needs many repository setters to become observable as one unit.
    pub fn write_txn_begin(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Commit a transaction opened with [`Self::write_txn_begin`].
    pub fn write_txn_commit(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("COMMIT;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Roll back a transaction opened with [`Self::write_txn_begin`].
    pub fn write_txn_rollback(&self) {
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute_batch("ROLLBACK;");
        }
    }

    /// Create an in-memory repository (for testing)
    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|e| OakError::Database(e.to_string()))?;
        run_migrations(&conn)?;
        Ok(SqliteRepository {
            conn: Mutex::new(conn),
            readers: ReaderPool::none(),
            tree_flattens: AtomicU64::new(0),
            tree_reads: AtomicU64::new(0),
            history: None,
            codec: Mutex::new(None),
        })
    }

    /// Local Git provenance is optional on older and server-cloned stores.
    pub fn has_git_originals(&self) -> Result<bool> {
        self.conn
            .lock()
            .unwrap()
            .table_exists(None, "git_originals")
            .map_err(|e| OakError::Database(e.to_string()))
    }

    /// Call only when the local Git provenance table exists.
    pub fn git_original(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT raw FROM git_originals WHERE hash = ?1",
                [hash.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))
    }

    /// Open a [`BulkImporter`] against the same database file.
    ///
    /// The importer holds its own connection (so it can manage long-lived
    /// transactions independently of the regular repo's mutex), batches writes
    /// across `batch_size` commits, and caches inserted-tree hashes in memory
    /// to skip per-subtree EXISTS lookups during deeply repetitive imports
    /// (e.g. `oak clone <git-url>` or `oak init` over an existing `.git`).
    ///
    /// The caller must not concurrently issue writes via the underlying
    /// `SqliteRepository` until the importer is dropped or finished —
    /// SQLite only allows one writer at a time, and a clash will block.
    pub fn bulk_importer(&self, batch_size: usize) -> Result<BulkImporter> {
        let conn = self.conn.lock().unwrap();
        let path = conn
            .path()
            .ok_or_else(|| {
                OakError::Database("bulk importer requires a file-backed connection".to_string())
            })?
            .to_string();
        drop(conn);
        BulkImporter::open(Path::new(&path), batch_size)
    }

    /// One-shot storage compaction. Converts the database to the compact
    /// on-disk format and reclaims the freed space:
    ///   1. Backfills `trees.content` for every legacy tree (one still stored as
    ///      `tree_entries` rows), verifying each reconstructed tree re-hashes to
    ///      its key before writing.
    ///   2. Drops the now-unused `tree_entries` table (only if every tree has
    ///      `content`, so the fallback path is never needed again).
    ///   3. Re-compresses legacy raw blobs (`codec = 0`) that actually shrink.
    ///   4. `VACUUM`s to shrink the file on disk.
    ///
    /// Idempotent: a second run finds nothing to backfill/recompress and just
    /// VACUUMs. `VACUUM` needs transient free disk roughly equal to the final
    /// database size.
    pub fn compact_storage(&self) -> Result<CompactStats> {
        let mut conn = self.conn.lock().unwrap();

        // 1. Backfill legacy trees (content IS NULL) from tree_entries.
        let legacy_trees: Vec<String> = {
            let table = table_exists(&conn, "tree_entries")
                .map_err(|e| OakError::Database(e.to_string()))?;
            if !table {
                Vec::new() // already compacted away
            } else {
                let mut stmt = conn
                    .prepare("SELECT hash FROM trees WHERE content IS NULL")
                    .map_err(|e| OakError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| OakError::Database(e.to_string()))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| OakError::Database(e.to_string()))?
            }
        };

        let mut trees_backfilled = 0u64;
        if !legacy_trees.is_empty() {
            let format = read_hash_format(&conn)?;
            let tx = begin_write(&mut conn)?;
            for h in &legacy_trees {
                let hash = Hash(h.clone());
                let tree = read_tree_entries(&tx, &hash)?;
                // Integrity: the reconstructed tree must re-hash to its key.
                if hash_tree(format, &tree.canonical_bytes()) != hash {
                    return Err(OakError::Database(format!(
                        "tree {h} failed integrity check during compaction"
                    )));
                }
                let content = zstd_compress(&tree.canonical_bytes())?;
                tx.execute(
                    "UPDATE trees SET content = ?2 WHERE hash = ?1",
                    params![h, content],
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
                trees_backfilled += 1;
            }
            tx.commit()?;
        }

        // 2. Drop tree_entries once every tree has content.
        let remaining_null: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trees WHERE content IS NULL",
                [],
                |r| r.get(0),
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let tree_entries_dropped = if remaining_null == 0
            && table_exists(&conn, "tree_entries").map_err(|e| OakError::Database(e.to_string()))?
        {
            conn.execute_batch("DROP TABLE IF EXISTS tree_entries;")
                .map_err(|e| OakError::Database(e.to_string()))?;
            true
        } else {
            false
        };

        // 3. Re-compress legacy raw blobs that shrink.
        let raw_blobs: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT hash FROM blobs WHERE codec = 0")
                .map_err(|e| OakError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| OakError::Database(e.to_string()))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| OakError::Database(e.to_string()))?
        };

        let mut blobs_recompressed = 0u64;
        if !raw_blobs.is_empty() {
            let tx = begin_write(&mut conn)?;
            for h in &raw_blobs {
                let content: Vec<u8> = tx
                    .query_row(
                        "SELECT content FROM blobs WHERE hash = ?1",
                        params![h],
                        |r| r.get(0),
                    )
                    .map_err(|e| OakError::Database(e.to_string()))?;
                let compressed = zstd_compress(&content)?;
                if compressed.len() < content.len() {
                    tx.execute(
                        "UPDATE blobs SET content = ?2, codec = 1 WHERE hash = ?1",
                        params![h, compressed],
                    )
                    .map_err(|e| OakError::Database(e.to_string()))?;
                    blobs_recompressed += 1;
                }
            }
            tx.commit()?;
        }

        // 4. VACUUM (must run outside any transaction) to reclaim freed pages.
        conn.execute_batch("VACUUM;")
            .map_err(|e| OakError::Database(e.to_string()))?;

        Ok(CompactStats {
            trees_backfilled,
            tree_entries_dropped,
            blobs_recompressed,
        })
    }

    /// Replace a blob's chunk mapping wholesale. `store_blob_chunks` is
    /// `INSERT OR IGNORE` (append-only), which is right for ingest but can't
    /// correct an existing mapping — needed when a blob arrives mis-chunked
    /// from a skewed server and the client re-chunks the repaired plaintext.
    pub fn replace_blob_chunks(&self, blob_hash: &Hash, chunks: &[ChunkInfo]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let chunked: Option<i64> = tx
            .query_row(
                "SELECT size FROM blobs WHERE hash = ?1 AND codec = ?2",
                params![blob_hash.as_str(), CODEC_CHUNKS],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;
        match chunked {
            // The mapping is the file: every chunk of a new one must be here.
            Some(size) => insert_chunked_blob(&tx, blob_hash, size as u64, chunks)?,
            None => write_mapping(&tx, blob_hash, chunks)?,
        }
        tx.commit()
    }

    /// Remove a cached chunk by content hash.
    ///
    /// Lazy hydration uses this to discard a previously-persisted corrupt row
    /// before retrying the download. Blob-to-chunk mappings are intentionally
    /// left intact: migration 0009 made those references metadata hints, so a
    /// later hydration can still use them to fetch the missing bytes.
    pub fn delete_chunk(&self, hash: &Hash) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM chunks WHERE hash = ?1", params![hash.as_str()])
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Insert encoded blobs in one transaction; nothing to do for none.
    fn insert_blob_rows(&self, rows: &[EncodedRow]) -> Result<()> {
        if rows.iter().all(|row| row.codec == CODEC_CHUNKS) {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        {
            let mut stmt = tx
                .prepare(BLOB_INSERT_SQL)
                .map_err(|e| OakError::Database(e.to_string()))?;
            // Those stored as chunks are in already.
            for row in rows.iter().filter(|row| row.codec != CODEC_CHUNKS) {
                stmt.execute(params![row.hash.as_str(), row.stored, row.size, row.codec])
                    .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }
        tx.commit()
    }

    /// Store `trees` (skipping ones already present), insert `commit` with
    /// its file rows, and point the commit's branch and the legacy head at
    /// it — all in one transaction. With `require_root`, refuses a commit
    /// whose root tree is neither in `trees` nor already stored.
    fn publish_commit(&self, commit: &Commit, trees: &[Tree], require_root: bool) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;

        for tree in trees {
            let already_present: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM trees WHERE hash = ?1)",
                    params![tree.hash.as_str()],
                    |row| row.get(0),
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            if already_present {
                continue;
            }
            insert_tree_row(&tx, tree)?;
        }

        if require_root {
            let format = read_hash_format(&tx)?;
            let root = &commit.manifest_hash;
            let root_present: bool = *root == Tree::empty_hash_for(format)
                || tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM trees WHERE hash = ?1)",
                        params![root.as_str()],
                        |row| row.get(0),
                    )
                    .map_err(|e| OakError::Database(e.to_string()))?;
            if !root_present {
                return Err(OakError::ManifestNotFound(root.to_string()));
            }
        }

        let inserted = tx
            .execute(
            "INSERT OR IGNORE INTO commits (hash, branch_name, parent_hash, merge_parent_hash, manifest_hash, author, message, timestamp) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                commit.hash.as_str(),
                commit.branch_name.as_str(),
                commit.parent_hash.as_ref().map(|h| h.as_str()),
                commit.merge_parent_hash.as_ref().map(|h| h.as_str()),
                commit.manifest_hash.as_str(),
                commit.author.as_str(),
                commit.message.as_deref(),
                commit.timestamp.to_rfc3339(),
            ],
        )
            .map_err(|e| OakError::Database(e.to_string()))?;

        if inserted != 0 {
            for file in &commit.files {
                let change_type_str = match file.change_type {
                    ChangeType::Added => "added",
                    ChangeType::Modified => "modified",
                    ChangeType::Deleted => "deleted",
                    ChangeType::Renamed => "renamed",
                };
                tx.execute(
                    "INSERT INTO commit_files (commit_hash, path, change_type, old_blob_hash, new_blob_hash, old_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        commit.hash.as_str(),
                        file.path.as_str(),
                        change_type_str,
                        file.old_blob_hash.as_ref().map(|h| h.as_str()),
                        file.new_blob_hash.as_ref().map(|h| h.as_str()),
                        file.old_path.as_deref(),
                    ],
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }

        tx.execute(
            "INSERT OR REPLACE INTO branch_heads (branch_name, head_hash) VALUES (?1, ?2)",
            params![commit.branch_name.as_str(), commit.hash.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params![MetadataKey::Head.as_str(), commit.hash.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.commit()?;
        Ok(())
    }
}

/// Outcome of [`SqliteRepository::compact_storage`].
#[derive(Debug, Clone, Default)]
pub struct CompactStats {
    /// Legacy trees converted from `tree_entries` rows to `trees.content`.
    pub trees_backfilled: u64,
    /// Whether the `tree_entries` table was dropped (all trees now compact).
    pub tree_entries_dropped: bool,
    /// Legacy raw blobs re-compressed with zstd.
    pub blobs_recompressed: u64,
}

/// A blob hashed, and optionally zstd-compressed, for
/// [`BulkImporter::put_prepared_blob`]. Building one is the expensive part of
/// storing a blob and needs no database, so many can be built in parallel.
pub struct PreparedBlob {
    pub hash: Hash,
    pub size: u64,
    stored: PreparedContent,
}

enum PreparedContent {
    Whole(Vec<u8>, i64),
    Chunks(Vec<StoredChunk>),
}

impl PreparedBlob {
    /// Hash `content`; with `compress`, store it zstd-compressed when that
    /// is smaller, as every other write path does. Without, store it as is
    /// (for a short-lived store, where compression is wasted work).
    pub fn new(content: Vec<u8>, compress: bool) -> Result<Self> {
        let blob = Blob::new(content);
        let stored = if blob.size >= crate::LARGE_FILE_THRESHOLD {
            PreparedContent::Chunks(encode_chunks(&blob.content, compress)?)
        } else if compress {
            match encode_blob(&blob.content)? {
                (std::borrow::Cow::Owned(stored), codec) => PreparedContent::Whole(stored, codec),
                (std::borrow::Cow::Borrowed(_), codec) => {
                    PreparedContent::Whole(blob.content, codec)
                }
            }
        } else {
            PreparedContent::Whole(blob.content, CODEC_RAW)
        };
        Ok(PreparedBlob {
            hash: blob.hash,
            size: blob.size,
            stored,
        })
    }
}

/// Bulk-write helper for git import (and similar one-shot replays).
///
/// Wraps a private connection to the repo's SQLite database that:
///   - Runs with relaxed durability pragmas (`synchronous=NORMAL`, larger cache,
///     `temp_store=MEMORY`) — appropriate for a re-runnable bulk import.
///   - Holds an outer transaction across `batch_size` commits, flushed
///     automatically when the threshold is reached. This collapses thousands
///     of per-commit `tx.commit()` fsyncs into a handful.
///   - Caches inserted tree hashes in a `HashSet` so unchanged subtrees skip
///     the SQL `SELECT EXISTS` lookup on every commit.
///
/// `finish()` flushes the final batch and must be called for the import to
/// be durable. If the importer is dropped without finishing, the open
/// transaction is rolled back.
pub struct BulkImporter {
    retain_git: bool,
    conn: Connection,
    /// The repository's hash format, read between batches rather than inside
    /// one. A batch is a deferred transaction: if its first statement were a
    /// read, its first write would have to upgrade a read snapshot to a write
    /// lock, and SQLite fails that at once with "database is locked" (without
    /// waiting out the busy timeout) when another connection to the same
    /// database has written meanwhile, as `oak import`'s uploader does.
    hash_format: HashFormat,
    tree_cache: HashSet<Hash>,
    uncommitted: usize,
    batch_size: usize,
    in_tx: bool,
}

impl BulkImporter {
    fn open(db_path: &Path, batch_size: usize) -> Result<Self> {
        let conn = Connection::open(db_path).map_err(|e| OakError::Database(e.to_string()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| OakError::Database(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-262144;",
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        let hash_format = read_hash_format(&conn)?;
        conn.execute_batch("BEGIN;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(BulkImporter {
            retain_git: false,
            conn,
            hash_format,
            tree_cache: HashSet::new(),
            uncommitted: 0,
            batch_size: batch_size.max(1),
            in_tx: true,
        })
    }

    /// Insert a blob already hashed and encoded by [`PreparedBlob::new`],
    /// typically on another thread, into the open batch.
    pub fn put_prepared_blob(&mut self, blob: &PreparedBlob) -> Result<()> {
        match &blob.stored {
            PreparedContent::Whole(stored, codec) => {
                self.conn
                    .prepare_cached(BLOB_INSERT_SQL)
                    .and_then(|mut insert| {
                        insert.execute(params![blob.hash.as_str(), stored, blob.size as i64, codec])
                    })
                    .map_err(|e| OakError::Database(e.to_string()))?;
                Ok(())
            }
            PreparedContent::Chunks(chunks) => {
                insert_chunks(&self.conn, chunks)?;
                let mapping: Vec<ChunkInfo> =
                    chunks.iter().map(|chunk| chunk.info.clone()).collect();
                insert_chunked_blob(&self.conn, &blob.hash, blob.size, &mapping)
            }
        }
    }

    /// Skip fsync on this connection's commits, for a disposable scratch store
    /// whose contents can be rebuilt from scratch. Under `PRAGMA synchronous=OFF`,
    /// an OS crash or power loss (as opposed to an application crash) can corrupt
    /// the database even in WAL mode, so never enable this on a durable repo.
    pub fn skip_fsync(&mut self) -> Result<()> {
        self.conn
            .execute_batch("COMMIT; PRAGMA synchronous=OFF;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        self.begin_batch()
    }

    /// Start the next batch, reading the hash format first, outside it.
    fn begin_batch(&mut self) -> Result<()> {
        self.in_tx = false;
        self.hash_format = read_hash_format(&self.conn)?;
        self.conn
            .execute_batch("BEGIN;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        self.in_tx = true;
        Ok(())
    }

    /// Commit the open batch now and start a new one, so other connections
    /// writing to the same database aren't kept waiting.
    pub fn flush(&mut self) -> Result<()> {
        self.flush_batch()
    }

    /// Build a tree from manifest entries and insert all subtrees into the
    /// open batch. Subtrees already inserted in this importer session are
    /// skipped without a roundtrip; subtrees already present on disk from
    /// prior work fall through to `INSERT OR IGNORE` and silently no-op.
    pub fn put_tree(&mut self, entries: Vec<ManifestEntry>) -> Result<Hash> {
        let built = crate::build_tree(&entries)?;
        for tree in &built.trees {
            if !self.tree_cache.insert(tree.hash.clone()) {
                continue;
            }
            insert_tree_row_as(&self.conn, tree, self.hash_format)?;
        }
        Ok(built.root_hash)
    }

    /// Insert a single, already-built tree node into the open batch, skipping
    /// the write if this importer session already stored a tree with the same
    /// hash (same dedup as [`Self::put_tree`], one node at a time).
    ///
    /// Lets a caller that builds trees bottom-up — the git converter memoizing
    /// on git tree oids — store each node as it's produced instead of handing
    /// over a flat manifest and rebuilding the whole hierarchy per commit.
    pub fn put_tree_node(&mut self, tree: &Tree) -> Result<()> {
        if self.tree_cache.insert(tree.hash.clone()) {
            insert_tree_row_as(&self.conn, tree, self.hash_format)?;
        }
        Ok(())
    }

    /// Store exact Git bytes in the same transaction as the upcoming commit.
    /// These are local export metadata, never part of Oak's commit hash.
    pub fn store_git_original(&mut self, hash: &Hash, raw: &[u8]) -> Result<()> {
        if !self.retain_git {
            return Ok(());
        }
        self.conn
            .execute(
                "INSERT OR IGNORE INTO git_originals(hash,raw) VALUES (?1,?2)",
                params![hash.as_str(), raw],
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    /// Start retaining Git provenance for a local conversion.
    pub fn enable_git_originals(&mut self) -> Result<()> {
        self.retain_git = true;
        self.conn.execute_batch("CREATE TABLE IF NOT EXISTS git_originals(hash TEXT PRIMARY KEY, raw BLOB NOT NULL) WITHOUT ROWID;")
            .map_err(|e| OakError::Database(e.to_string()))
    }

    /// Insert a commit (plus its `commit_files`, if any) and tick the batch
    /// counter. Flushes the current transaction when the threshold is hit.
    pub fn store_commit(&mut self, commit: &Commit) -> Result<()> {
        let inserted = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO commits (hash, branch_name, parent_hash, merge_parent_hash, manifest_hash, author, message, timestamp) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    commit.hash.as_str(),
                    commit.branch_name,
                    commit.parent_hash.as_ref().map(|h| h.as_str()),
                    commit.merge_parent_hash.as_ref().map(|h| h.as_str()),
                    commit.manifest_hash.as_str(),
                    commit.author,
                    commit.message,
                    commit.timestamp.to_rfc3339(),
                ],
            )
            .map_err(|e| OakError::Database(e.to_string()))?;

        if inserted == 0 {
            return Ok(());
        }

        for file in &commit.files {
            let change_type_str = match file.change_type {
                ChangeType::Added => "added",
                ChangeType::Modified => "modified",
                ChangeType::Deleted => "deleted",
                ChangeType::Renamed => "renamed",
            };
            self.conn
                .execute(
                    "INSERT INTO commit_files (commit_hash, path, change_type, old_blob_hash, new_blob_hash, old_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        commit.hash.as_str(),
                        file.path,
                        change_type_str,
                        file.old_blob_hash.as_ref().map(|h| h.as_str()),
                        file.new_blob_hash.as_ref().map(|h| h.as_str()),
                        file.old_path,
                    ],
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
        }

        self.uncommitted += 1;
        if self.uncommitted >= self.batch_size {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> Result<()> {
        if !self.in_tx {
            return Ok(());
        }
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|e| OakError::Database(e.to_string()))?;
        self.begin_batch()?;
        self.uncommitted = 0;
        Ok(())
    }

    /// Commit the final batch. After this the importer is durable on disk.
    pub fn finish(mut self) -> Result<()> {
        if self.in_tx {
            self.conn
                .execute_batch("COMMIT;")
                .map_err(|e| OakError::Database(e.to_string()))?;
            self.in_tx = false;
        }
        Ok(())
    }
}

impl Drop for BulkImporter {
    fn drop(&mut self) {
        if self.in_tx {
            // Best-effort rollback so a panicked / errored import doesn't leave
            // a half-applied batch behind. `finish()` clears `in_tx` first, so
            // a clean finish path skips this.
            let _ = self.conn.execute_batch("ROLLBACK;");
        }
    }
}

/// How much blob content a [`Repository::put_blob_sources`] pipeline may hold
/// in memory at once (in-flight reads plus rows queued for insert).
const BLOB_BATCH_BUDGET_BYTES: i64 = 48 * 1024 * 1024;

/// How much encoded content the pipeline gathers before inserting it, in one
/// transaction. The rows are gathered first so the write lock is held only
/// for the inserts, never while the next files are read and hashed: other
/// `oak` processes get a turn between batches.
const BLOB_INSERT_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Below this much total hinted content, `put_blob_sources` skips the
/// streaming pipeline and stores the batch as one fused parallel pass plus a
/// single transaction. The pipeline's spawned thread + channel + budget
/// bookkeeping only pays for itself when there's enough content for reads and
/// hashes to genuinely overlap the inserts (multi-megabyte batches); on a
/// few-KB commit it's pure fixed cost per call — measurable as lost snapshot
/// throughput when many tiny commits contend for the same repository.
const BLOB_STREAMING_THRESHOLD_BYTES: i64 = 8 * 1024 * 1024;

/// A blob in its stored form; see [`SqliteRepository::store_encoded_blobs`].
pub struct EncodedBlob {
    pub hash: Hash,
    pub stored: Vec<u8>,
    /// `stored` is a zstd frame of the content rather than the content.
    pub zstd: bool,
    /// The content's length.
    pub size: u64,
}

const BLOB_INSERT_SQL: &str =
    "INSERT OR IGNORE INTO blobs (hash, content, size, codec) VALUES (?1, ?2, ?3, ?4)";

/// A file read, hashed and encoded, ready to insert into `blobs`. One stored
/// as chunks is in already, and its row carries no content.
struct EncodedRow {
    hash: Hash,
    stored: Vec<u8>,
    size: i64,
    codec: i64,
}

impl EncodedRow {
    fn read(source: BlobSource, repo: &SqliteRepository) -> Result<Self> {
        let in_chunks = |hash| EncodedRow {
            hash,
            stored: Vec::new(),
            size: 0,
            codec: CODEC_CHUNKS,
        };
        let content = match source.content {
            BlobContent::Reader(open) => {
                return Ok(in_chunks(repo.put_from_reader(&mut *open()?)?));
            }
            BlobContent::Bytes(read) => read()?,
        };
        if content.len() as u64 >= crate::LARGE_FILE_THRESHOLD {
            return Ok(in_chunks(repo.put_from_reader(&mut &content[..])?));
        }
        let blob = Blob::new(content);
        let size = blob.size as i64;
        let (encoded, codec) = encode_blob(&blob.content)?;
        let stored = match encoded {
            std::borrow::Cow::Owned(stored) => stored,
            std::borrow::Cow::Borrowed(_) => blob.content,
        };
        Ok(EncodedRow {
            hash: blob.hash,
            stored,
            size,
            codec,
        })
    }
}

/// What a source counts against the byte budget: its hinted size clamped to
/// the whole budget (so an oversized file is admitted alone rather than
/// never); an unknown size is treated as "could be huge".
fn source_charge(source: &BlobSource) -> i64 {
    source.size_hint.map_or(BLOB_BATCH_BUDGET_BYTES, |s| {
        (s.min(i64::MAX as u64) as i64).min(BLOB_BATCH_BUDGET_BYTES)
    })
}

/// Byte-budget gate bounding a `put_blob_sources` pipeline's in-flight
/// content. Workers [`ByteBudget::acquire`] a source's size before reading it
/// and the insert thread [`ByteBudget::release`]s after the row lands, so the
/// total stays under the cap without imposing pre-partitioned batches (whose
/// boundaries serialize — the tail batch overlaps nothing). [`ByteBudget::close`]
/// unparks every waiter for teardown when the releaser is gone, so an aborted
/// batch can't deadlock.
struct ByteBudget {
    remaining: std::sync::Mutex<i64>,
    available: std::sync::Condvar,
}

impl ByteBudget {
    fn new(cap: i64) -> Self {
        Self {
            remaining: std::sync::Mutex::new(cap),
            available: std::sync::Condvar::new(),
        }
    }

    /// Block until `n` bytes fit, then take them. Callers must clamp `n` to
    /// the cap (a charge larger than the cap would wait forever).
    fn acquire(&self, n: i64) {
        let mut remaining = self.remaining.lock().unwrap();
        while *remaining < n {
            remaining = self.available.wait(remaining).unwrap();
        }
        *remaining -= n;
    }

    fn release(&self, n: i64) {
        *self.remaining.lock().unwrap() += n;
        self.available.notify_all();
    }

    /// Open the gate unconditionally so every parked `acquire` returns.
    fn close(&self) {
        *self.remaining.lock().unwrap() = i64::MAX;
        self.available.notify_all();
    }
}

impl Repository for SqliteRepository {
    fn as_sqlite(&self) -> Option<&SqliteRepository> {
        Some(self)
    }

    fn put_blob_reader(&self, reader: &mut dyn std::io::Read) -> Result<Hash> {
        self.put_from_reader(reader)
    }

    fn blob_reader(&self, hash: &Hash) -> Result<Option<BlobReader<'_>>> {
        let row: Option<(i64, i64)> = self.read_object(|conn| {
            conn.prepare_cached("SELECT size, codec FROM blobs WHERE hash = ?1")
                .and_then(|mut stmt| {
                    stmt.query_row(params![hash.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
                        .optional()
                })
                .map_err(|e| OakError::Database(e.to_string()))
        })?;
        let Some((size, codec)) = row else {
            return Ok(None);
        };
        let size = size as u64;
        if codec == CODEC_CHUNKS {
            return Ok(Some((
                size,
                Box::new(self.chunked_blob_reader(hash, size)?),
            )));
        }
        if size >= crate::LARGE_FILE_THRESHOLD {
            // Stored whole by a version before 0.141.
            if let Some((size, reader)) = self.stored_blob_reader(hash)? {
                return Ok(Some((size, Box::new(reader))));
            }
        }
        Ok(self
            .get_blob(hash)?
            .map(|blob| (blob.size, Box::new(std::io::Cursor::new(blob.content)) as _)))
    }

    fn store_blob(&self, blob: &Blob) -> Result<()> {
        if blob.content.len() as u64 >= crate::LARGE_FILE_THRESHOLD {
            let stored = self.put_from_reader(&mut &blob.content[..])?;
            if stored != blob.hash {
                return Err(OakError::InvalidHash(format!(
                    "blob {} does not match content hash {stored}",
                    blob.hash
                )));
            }
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let (stored, codec) = encode_blob(&blob.content)?;
        conn.execute(
            "INSERT OR IGNORE INTO blobs (hash, content, size, codec) VALUES (?1, ?2, ?3, ?4)",
            params![blob.hash.as_str(), stored.as_ref(), blob.size as i64, codec],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    fn put_blob_sources(&self, sources: Vec<BlobSource>) -> Result<Vec<Hash>> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        if sources.len() == 1 {
            // A one-blob batch gains nothing from an explicit transaction;
            // keep it a single autocommit insert like `put_blob`.
            let hash = match sources.into_iter().next().unwrap().content {
                BlobContent::Bytes(read) => self.put_blob(read()?)?,
                BlobContent::Reader(open) => self.put_from_reader(&mut *open()?)?,
            };
            return Ok(vec![hash]);
        }

        use rayon::prelude::*;

        // Small batch (by hinted bytes): read + hash + encode fused per blob
        // in one parallel pass, then insert everything in one transaction — a
        // `put_blob` loop would pay an autocommit (WAL append + sync) per
        // blob. The all-hashed-before-any-insert barrier is harmless at this
        // size, and skipping the streaming pipeline below keeps a tiny
        // commit's latency free of its thread/channel setup cost.
        let total_hinted = sources
            .iter()
            .map(source_charge)
            .fold(0i64, |acc, charge| acc.saturating_add(charge));
        if total_hinted <= BLOB_STREAMING_THRESHOLD_BYTES {
            let rows = sources
                .into_par_iter()
                .map(|source| EncodedRow::read(source, self))
                .collect::<Result<Vec<_>>>()?;
            self.insert_blob_rows(&rows)?;
            return Ok(rows.into_iter().map(|row| row.hash).collect());
        }

        // Big batch: pipeline, not phases. Rayon workers read + hash + encode
        // each source fused per blob (so one file's read overlaps another's
        // BLAKE3/zstd) and stream finished rows over a channel to this
        // thread, which inserts them a batch at a time. There is no all-read
        // or all-hash barrier anywhere: with a few large files the insert of
        // the first overlaps the hash of the last, and with thousands of files
        // the inserts run behind the hashing instead of after it. A failure
        // can leave earlier batches stored; they are named by their content,
        // so a retry reuses them.
        //
        // Memory is bounded by `BLOB_BATCH_BUDGET_BYTES` plus one batch: a
        // worker admits a source's charge (see `source_charge`) before reading
        // it, and this thread releases it as below.
        let n = sources.len();
        let budget = ByteBudget::new(BLOB_BATCH_BUDGET_BYTES);
        let (sender, receiver) = std::sync::mpsc::channel::<(usize, EncodedRow, i64)>();

        let mut hashes: Vec<Option<Hash>> = Vec::with_capacity(n);
        hashes.resize_with(n, || None);

        let (producer_result, consumer_result) = std::thread::scope(|scope| {
            let budget_ref = &budget;
            let producer = scope.spawn(move || -> Result<()> {
                sources
                    .into_par_iter()
                    .enumerate()
                    .try_for_each(|(idx, source)| -> Result<()> {
                        let charge = source_charge(&source);
                        budget_ref.acquire(charge);
                        // A failed read gives its share back, or the workers
                        // waiting for it would keep the batch from ending.
                        let row = EncodedRow::read(source, self)
                            .inspect_err(|_| budget_ref.release(charge))?;
                        sender.send((idx, row, charge)).map_err(|_| {
                            OakError::Database("blob batch insert aborted".to_string())
                        })
                    })
            });

            let consumer_result = (|| -> Result<()> {
                let mut batch: Vec<EncodedRow> = Vec::new();
                let mut batch_bytes = 0;
                for (idx, row, charge) in &receiver {
                    // A gathered row must give its budget back before the
                    // insert: a large file waits for the whole budget, and no
                    // later row may be coming to fill the batch. One that
                    // fills the batch alone is inserted right here, so it
                    // keeps its charge until it is dropped.
                    let alone = row.stored.len() >= BLOB_INSERT_BATCH_BYTES;
                    if !alone {
                        budget_ref.release(charge);
                    }
                    hashes[idx] = Some(row.hash.clone());
                    batch_bytes += row.stored.len();
                    batch.push(row);
                    if batch_bytes >= BLOB_INSERT_BATCH_BYTES {
                        self.insert_blob_rows(&batch)?;
                        batch.clear();
                        batch_bytes = 0;
                    }
                    if alone {
                        budget_ref.release(charge);
                    }
                }
                self.insert_blob_rows(&batch)
            })();

            // Teardown for the error path: this thread is the only budget
            // releaser, so a worker could be parked in `acquire` forever once
            // the insert loop has bailed. Closing the channel fails the sends
            // and opening the budget unparks the waiters, so the producer
            // drains with errors instead of deadlocking. Both are no-ops when
            // everything succeeded (the producer already finished — that's
            // what ended the insert loop).
            drop(receiver);
            budget.close();
            let producer_result = match producer.join() {
                Ok(result) => result,
                Err(_) => Err(OakError::Database(
                    "blob batch producer panicked".to_string(),
                )),
            };
            (producer_result, consumer_result)
        });
        consumer_result?;
        producer_result?;
        Ok(hashes
            .into_iter()
            .map(|h| h.expect("every source yields exactly one inserted row"))
            .collect())
    }

    fn get_blob(&self, hash: &Hash) -> Result<Option<Blob>> {
        let row: Option<(Vec<u8>, i64, i64)> = self.read_object(|conn| {
            conn.prepare_cached("SELECT content, size, codec FROM blobs WHERE hash = ?1")
                .and_then(|mut stmt| {
                    stmt.query_row(params![hash.as_str()], |row| {
                        let codec = row.get(2)?;
                        let content = if codec == CODEC_CHUNKS {
                            Vec::new()
                        } else {
                            row.get(0)?
                        };
                        Ok((content, row.get(1)?, codec))
                    })
                    .optional()
                })
                .map_err(|e| OakError::Database(e.to_string()))
        })?;
        match row {
            None => Ok(None),
            Some((_, size, CODEC_CHUNKS)) => {
                let mut content = Vec::with_capacity(size as usize);
                std::io::Read::read_to_end(
                    &mut self.chunked_blob_reader(hash, size as u64)?,
                    &mut content,
                )?;
                Ok(Some(Blob {
                    hash: hash.clone(),
                    content,
                    size: size as u64,
                }))
            }
            Some((content, size, codec)) => Ok(Some(Blob {
                hash: hash.clone(),
                content: decode_stored_blob(content, size as u64, codec)?,
                size: size as u64,
            })),
        }
    }

    fn has_blob(&self, hash: &Hash) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM blobs WHERE hash = ?1)")
            .and_then(|mut stmt| stmt.query_row(params![hash.as_str()], |row| row.get(0)))
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(exists)
    }

    fn has_blobs(&self, hashes: &[&Hash]) -> Result<Vec<bool>> {
        let conn = self.conn.lock().unwrap();
        Self::with_read_txn(&conn, |conn| {
            let mut stmt = conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM blobs WHERE hash = ?1)")
                .map_err(|e| OakError::Database(e.to_string()))?;
            hashes
                .iter()
                .map(|hash| {
                    stmt.query_row(params![hash.as_str()], |row| row.get(0))
                        .map_err(|e| OakError::Database(e.to_string()))
                })
                .collect()
        })
    }

    fn get_blob_size(&self, hash: &Hash) -> Result<Option<u64>> {
        let conn = self.conn.lock().unwrap();
        conn.prepare_cached("SELECT size FROM blobs WHERE hash = ?1")
            .and_then(|mut stmt| {
                stmt.query_row(params![hash.as_str()], |row| row.get::<_, i64>(0))
                    .optional()
            })
            .map(|size| size.map(|size| size as u64))
            .map_err(|error| OakError::Database(error.to_string()))
    }

    /// Write a manifest as a tree. The hash of `manifest` is already the tree
    /// root hash (computed by `Manifest::new` via `build_tree`), so this is
    /// just a tree-store of the corresponding nested structure.
    fn store_manifest(&self, manifest: &Manifest) -> Result<()> {
        self.put_tree(manifest.entries.clone()).map(|_| ())
    }

    /// Read a manifest by hash. Reads from the tree tables.
    fn get_manifest(&self, hash: &Hash) -> Result<Option<Manifest>> {
        if self.has_tree(hash)? {
            let entries = self.walk_tree(hash)?;
            return Ok(Some(Manifest {
                hash: hash.clone(),
                entries,
            }));
        }
        Ok(None)
    }

    // --- Tree operations ---

    fn store_tree(&self, tree: &Tree) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;

        insert_tree_row(&tx, tree)?;

        tx.commit()?;
        Ok(())
    }

    fn walk_tree(&self, root: &Hash) -> Result<Vec<ManifestEntry>> {
        self.tree_flattens.fetch_add(1, Ordering::Relaxed);
        let entries = self.flatten_stored(root)?;
        self.decode_entries(entries)
    }

    fn get_stored_manifest(&self, hash: &Hash) -> Result<Option<Manifest>> {
        if !self.has_tree(hash)? {
            return Ok(None);
        }
        self.tree_flattens.fetch_add(1, Ordering::Relaxed);
        Ok(Some(Manifest {
            hash: hash.clone(),
            entries: self.flatten_stored(hash)?,
        }))
    }

    fn codec(&self) -> Result<Option<std::sync::Arc<dyn crate::crypt::WorktreeCodec>>> {
        let mut codec = self.codec.lock().unwrap();
        if let Some(codec) = codec.as_ref() {
            return Ok(codec.clone());
        }
        let stored = self.get_metadata(MetadataKey::EncryptedPaths)?;
        let built = match stored.as_deref().filter(|text| !text.is_empty()) {
            Some(text) => crate::crypt::codec_for(&crate::crypt::EncryptedPaths::parse(text)?)?,
            None => None,
        };
        *codec = Some(built.clone());
        Ok(built)
    }

    fn get_tree(&self, hash: &Hash) -> Result<Option<Tree>> {
        self.tree_reads.fetch_add(1, Ordering::Relaxed);
        let format = self.hash_format()?;
        if hash == &Tree::empty_hash_for(format) {
            return Ok(Some(Tree::empty_for(format)));
        }
        // New format (migration 0008): a single compressed-content row.
        // `content` is NULL for legacy trees still stored as tree_entries rows.
        let row: Option<Option<Vec<u8>>> = self.read_object(|conn| {
            conn.prepare_cached("SELECT content FROM trees WHERE hash = ?1")
                .and_then(|mut stmt| {
                    stmt.query_row(params![hash.as_str()], |r| r.get::<_, Option<Vec<u8>>>(0))
                        .optional()
                })
                .map_err(|e| OakError::Database(e.to_string()))
        })?;

        match row {
            None => Ok(None), // no such tree
            Some(Some(content)) => Ok(Some(decode_tree_row(format, hash, &content)?)),
            // legacy fallback
            Some(None) => Ok(Some(read_tree_entries(&self.conn.lock().unwrap(), hash)?)),
        }
    }

    /// Reads one line of the stored listing instead of building the tree. The
    /// listing is not hashed again: a history walk makes thousands of these.
    fn get_tree_entry(&self, tree: &Hash, name: &str) -> Result<Option<Option<TreeEntry>>> {
        let content: Option<Option<Vec<u8>>> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn
                .prepare_cached("SELECT content FROM trees WHERE hash = ?1")
                .map_err(|e| OakError::Database(e.to_string()))?;
            stmt.query_row(params![tree.as_str()], |row| row.get(0))
                .optional()
                .map_err(|e| OakError::Database(e.to_string()))?
        };
        let content = match content {
            // The empty tree needs no row.
            None => return Ok((tree == &Tree::empty_hash_for(self.hash_format()?)).then_some(None)),
            // Legacy row storage.
            Some(None) => {
                return Ok(self
                    .get_tree(tree)?
                    .map(|tree| tree.entries.into_iter().find(|entry| entry.name == name)))
            }
            Some(Some(content)) => content,
        };
        self.tree_reads.fetch_add(1, Ordering::Relaxed);
        with_tree_bytes(&content, |raw| {
            let Some(line) = find_tree_line(raw, name.as_bytes()) else {
                return Ok(Some(None));
            };
            let found = Tree::from_canonical_bytes(tree.clone(), line)?;
            Ok(Some(found.entries.into_iter().next()))
        })
    }

    fn has_tree(&self, hash: &Hash) -> Result<bool> {
        let format = self.hash_format()?;
        if hash == &Tree::empty_hash_for(format) {
            return Ok(true);
        }
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM trees WHERE hash = ?1)",
                params![hash.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(exists)
    }

    /// Optimized `put_tree`: builds the nested tree, then inserts all tree
    /// objects in a single transaction, skipping subtrees whose hash already
    /// exists. This is the key write-path optimization for tree storage.
    fn put_tree(&self, entries: Vec<ManifestEntry>) -> Result<Hash> {
        let built = crate::build_tree(&self.encode_entries(entries)?)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;

        for tree in &built.trees {
            let already_present: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM trees WHERE hash = ?1)",
                    params![tree.hash.as_str()],
                    |row| row.get(0),
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            if already_present {
                continue;
            }

            insert_tree_row(&tx, tree)?;
        }

        tx.commit()?;
        Ok(built.root_hash)
    }

    // --- Branch operations ---

    fn close_branch(&self, name: &str, close_reason: Option<crate::CloseReason>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE branches SET status = ?1, close_reason = ?2 WHERE name = ?3",
            params![
                BranchStatus::Closed.as_str(),
                close_reason.as_ref().map(|r| r.as_str()),
                name,
            ],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    fn update_branch_close_reason(
        &self,
        name: &str,
        close_reason: crate::CloseReason,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE branches SET close_reason = ?1 WHERE name = ?2",
            params![close_reason.as_str(), name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    fn store_branch(&self, branch: &Branch) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let generation = advance_description_generation(&tx)?;
        tx.execute(
            "INSERT OR IGNORE INTO branches (name, description, parent_branch, status, close_reason, created_at, description_generation) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                branch.name,
                branch.description,
                branch.parent_branch,
                branch.status.as_str(),
                branch.close_reason.as_ref().map(|r| r.as_str()),
                branch.created_at.to_rfc3339(),
                generation,
            ],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.commit()
    }

    fn get_branch(&self, name: &str) -> Result<Option<Branch>> {
        // (description, parent_branch, status, close_reason, created_at)
        type BranchRow = (
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            String,
        );
        let conn = self.conn.lock().unwrap();
        let result: Option<BranchRow> = conn
            .query_row(
                "SELECT description, parent_branch, status, close_reason, created_at FROM branches WHERE name = ?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;

        match result {
            Some((description, parent_branch, status_str, close_reason_str, created_at_str)) => {
                let status = BranchStatus::from_db_str(&status_str);
                decode_branch_row(
                    name.to_string(),
                    description,
                    parent_branch,
                    status,
                    close_reason_str,
                    &created_at_str,
                )
                .map(Some)
                .map_err(|unreadable| unreadable.to_error())
            }
            None => Ok(None),
        }
    }

    fn list_branches(&self) -> Result<Vec<Branch>> {
        self.list_branches_isolated()?
            .into_iter()
            .map(|row| row.map_err(|unreadable| unreadable.to_error()))
            .collect()
    }

    fn list_branches_isolated(
        &self,
    ) -> Result<Vec<std::result::Result<Branch, crate::UnreadableBranch>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT name, description, parent_branch, status, close_reason, created_at FROM branches ORDER BY created_at ASC")
            .map_err(|e| OakError::Database(e.to_string()))?;

        let branches = stmt
            .query_map([], |row| {
                let name: String = row.get(0)?;
                let description: Option<String> = row.get(1)?;
                let parent_branch: Option<String> = row.get(2)?;
                let status_str: String = row.get(3)?;
                let close_reason_str: Option<String> = row.get(4)?;
                let created_at_str: String = row.get(5)?;
                Ok((
                    name,
                    description,
                    parent_branch,
                    status_str,
                    close_reason_str,
                    created_at_str,
                ))
            })
            .map_err(|e| OakError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| OakError::Database(e.to_string()))?;

        branches
            .into_iter()
            .map(
                |(
                    name,
                    description,
                    parent_branch,
                    status_str,
                    close_reason_str,
                    created_at_str,
                )| {
                    decode_branch_row(
                        name,
                        description,
                        parent_branch,
                        BranchStatus::from_db_str(&status_str),
                        close_reason_str,
                        &created_at_str,
                    )
                },
            )
            .map(Ok)
            .collect()
    }

    fn update_branch_status(&self, name: &str, status: BranchStatus) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE branches SET status = ?1 WHERE name = ?2",
            params![status.as_str(), name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    fn update_branch_description(&self, name: &str, description: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let generation = advance_description_generation(&tx)?;
        tx.execute(
            "UPDATE branches SET description = ?1, description_generation = ?3 WHERE name = ?2",
            params![description, name, generation],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.commit()
    }

    fn edit_branch_description(&self, name: &str, description: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let generation = advance_description_generation(&tx)?;
        tx.execute(
            "UPDATE branches SET description = ?1, description_pending = 1, description_generation = ?3 WHERE name = ?2",
            params![description, name, generation],
        )
        .map_err(|error| OakError::Database(error.to_string()))?;
        tx.commit()
    }

    fn branch_description_pending(&self, name: &str) -> Result<bool> {
        SqliteRepository::branch_description_pending(self, name)
    }

    fn description_publication_generation(&self) -> Result<Option<i64>> {
        self.description_generation().map(Some)
    }

    fn acknowledge_branch_description(
        &self,
        name: &str,
        description: Option<&str>,
        generation: Option<i64>,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        // Publication changes which remote responses are safe to reconcile,
        // even when the text itself did not change. Fence fetches that began
        // before this acknowledgment, including while the POST was in flight.
        let acknowledged_generation = advance_description_generation(&tx)?;
        tx.execute(
            "UPDATE branches SET description_pending = 0, description_generation = ?4 WHERE name = ?1 AND description IS ?2 AND description_generation <= ?3",
            params![name, description, generation, acknowledged_generation],
        )
        .map_err(|error| OakError::Database(error.to_string()))?;
        tx.commit()
    }

    fn rename_branch(&self, old_name: &str, new_name: &str) -> Result<()> {
        if old_name == new_name {
            return Ok(());
        }
        if old_name == crate::DEFAULT_BRANCH || new_name == crate::DEFAULT_BRANCH {
            return Err(OakError::InvalidArgument(format!(
                "cannot rename the `{}` branch",
                crate::DEFAULT_BRANCH
            )));
        }
        if new_name.is_empty() {
            return Err(OakError::Database("new branch name cannot be empty".into()));
        }

        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;

        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM branches WHERE name = ?1",
                params![old_name],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?
            .unwrap_or(false);
        if !exists {
            return Err(OakError::BranchNotFound(old_name.to_string()));
        }

        let conflict: bool = tx
            .query_row(
                "SELECT 1 FROM branches WHERE name = ?1
                 UNION
                 SELECT 1 FROM branch_heads WHERE branch_name = ?1",
                params![new_name],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?
            .unwrap_or(false);
        if conflict {
            return Err(OakError::BranchAlreadyExists(new_name.to_string()));
        }

        // Insert renamed row, repoint mutable ref/metadata references, then
        // delete the old row. `commits.branch_name` is a hashed commit field
        // and stays immutable — branch commit membership follows first-parent
        // lineage from `branch_heads`.
        let generation = advance_description_generation(&tx)?;
        tx.execute(
            "INSERT INTO branches (name, description, parent_branch, status, close_reason, created_at, description_pending, description_generation) \
             SELECT ?1, description, parent_branch, status, close_reason, created_at, description_pending, ?3 FROM branches WHERE name = ?2",
            params![new_name, old_name, generation],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.execute(
            "UPDATE branches SET parent_branch = ?1 WHERE parent_branch = ?2",
            params![new_name, old_name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.execute(
            "UPDATE branch_heads SET branch_name = ?1 WHERE branch_name = ?2",
            params![new_name, old_name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2 AND value = ?3",
            params![new_name, MetadataKey::CurrentBranch.as_str(), old_name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.execute("DELETE FROM branches WHERE name = ?1", params![old_name])
            .map_err(|e| OakError::Database(e.to_string()))?;

        tx.commit()?;
        Ok(())
    }

    fn delete_branch(&self, name: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        tx.execute(
            "DELETE FROM branch_heads WHERE branch_name = ?1",
            params![name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.execute("DELETE FROM branches WHERE name = ?1", params![name])
            .map_err(|e| OakError::Database(e.to_string()))?;
        tx.commit()?;
        Ok(())
    }

    fn get_branch_head(&self, name: &str) -> Result<Option<Hash>> {
        let conn = self.conn.lock().unwrap();
        let result: Option<String> = conn
            .query_row(
                "SELECT head_hash FROM branch_heads WHERE branch_name = ?1",
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(result.map(Hash))
    }

    fn set_branch_head(&self, name: &str, hash: &Hash) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO branch_heads (branch_name, head_hash) VALUES (?1, ?2)",
            params![name, hash.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    }

    fn move_checkout(
        &self,
        create: Option<&Branch>,
        branch: &str,
        head: Option<&Hash>,
    ) -> Result<()> {
        self.write_txn_begin()?;
        let moved = (|| {
            if let Some(create) = create {
                self.store_branch(create)?;
                if let Some(head) = head {
                    self.set_branch_head(&create.name, head)?;
                }
            }
            if let Some(head) = head {
                self.set_head(head)?;
            }
            self.set_current_branch(branch)?;
            self.write_txn_commit()
        })();
        if moved.is_err() {
            self.write_txn_rollback();
        }
        moved
    }

    fn reconcile_remote_merge_branch_state(
        &self,
        closed_branch: &str,
        new_branch: &Branch,
        seed_head: &Hash,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        let generation = advance_description_generation(&tx)?;

        tx.execute(
            "UPDATE branches SET status = ?1 WHERE name = ?2",
            params![BranchStatus::Closed.as_str(), closed_branch],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.execute(
            "INSERT OR IGNORE INTO branches (name, description, parent_branch, status, close_reason, created_at, description_generation) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                new_branch.name,
                new_branch.description,
                new_branch.parent_branch,
                new_branch.status.as_str(),
                new_branch.close_reason.as_ref().map(|r| r.as_str()),
                new_branch.created_at.to_rfc3339(),
                generation,
            ],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO branch_heads (branch_name, head_hash) VALUES (?1, ?2)",
            params![new_branch.name, seed_head.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params![MetadataKey::Head.as_str(), seed_head.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params![MetadataKey::CurrentBranch.as_str(), new_branch.name],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.commit()?;
        Ok(())
    }

    // --- Commit operations ---

    fn store_commit(&self, commit: &Commit) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;

        let inserted = tx
            .execute(
            "INSERT OR IGNORE INTO commits (hash, branch_name, parent_hash, merge_parent_hash, manifest_hash, author, message, timestamp) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                commit.hash.as_str(),
                commit.branch_name,
                commit.parent_hash.as_ref().map(|h| h.as_str()),
                commit.merge_parent_hash.as_ref().map(|h| h.as_str()),
                commit.manifest_hash.as_str(),
                commit.author,
                commit.message,
                commit.timestamp.to_rfc3339(),
            ],
        )
            .map_err(|e| OakError::Database(e.to_string()))?;

        if inserted != 0 {
            for file in &commit.files {
                let change_type_str = match file.change_type {
                    ChangeType::Added => "added",
                    ChangeType::Modified => "modified",
                    ChangeType::Deleted => "deleted",
                    ChangeType::Renamed => "renamed",
                };

                tx.execute(
                    "INSERT INTO commit_files (commit_hash, path, change_type, old_blob_hash, new_blob_hash, old_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        commit.hash.as_str(),
                        file.path,
                        change_type_str,
                        file.old_blob_hash.as_ref().map(|h| h.as_str()),
                        file.new_blob_hash.as_ref().map(|h| h.as_str()),
                        file.old_path,
                    ],
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    fn get_commit(&self, hash: &Hash) -> Result<Option<Commit>> {
        let Some(mut commit) = self.get_commit_without_files(hash)? else {
            return Ok(None);
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare_cached("SELECT path, change_type, old_blob_hash, new_blob_hash, old_path FROM commit_files WHERE commit_hash = ?1")
            .map_err(|e| OakError::Database(e.to_string()))?;

        let files: Vec<FileChange> = stmt
            .query_map(params![hash.as_str()], |row| {
                let path: String = row.get(0)?;
                let change_type_str: String = row.get(1)?;
                let old_blob_hash: Option<String> = row.get(2)?;
                let new_blob_hash: Option<String> = row.get(3)?;
                let old_path: Option<String> = row.get(4)?;

                let change_type = match change_type_str.as_str() {
                    "added" => ChangeType::Added,
                    "deleted" => ChangeType::Deleted,
                    "renamed" => ChangeType::Renamed,
                    _ => ChangeType::Modified,
                };

                Ok(FileChange {
                    path,
                    change_type,
                    old_blob_hash: old_blob_hash.map(Hash),
                    new_blob_hash: new_blob_hash.map(Hash),
                    old_path,
                    old_mode: None,
                    new_mode: None,
                })
            })
            .map_err(|e| OakError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| OakError::Database(e.to_string()))?;
        commit.files = files;
        Ok(Some(commit))
    }

    fn count_commit_files(&self, hash: &Hash) -> Result<usize> {
        let count = |conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]| {
            conn.prepare_cached(sql)
                .and_then(|mut stmt| stmt.query_row(args, |row| row.get::<_, i64>(0)))
                .map_err(|e| OakError::Database(e.to_string()))
        };
        let counted = count(
            &self.conn.lock().unwrap(),
            // A bound LIMIT would have the statement prepared again each time.
            &format!(
                "SELECT COUNT(*) FROM (
                     SELECT 1 FROM commit_files WHERE commit_hash = ?1 LIMIT {LONG_FILE_LIST})"
            ),
            &[&hash.as_str()],
        )?;
        if counted < LONG_FILE_LIST {
            return Ok(counted as usize);
        }
        let counts = self.read_long_file_list(hash, |conn, first, last| {
            count(
                conn,
                "SELECT COUNT(*) FROM commit_files
                 WHERE commit_hash = ?1 AND id BETWEEN ?2 AND ?3",
                &[&hash.as_str(), &first, &last],
            )
        })?;
        Ok(counts.into_iter().sum::<i64>() as usize)
    }

    fn commit_lists_path(&self, hash: &Hash, paths: &[String]) -> Result<bool> {
        // Everything under `a/b` sorts between `a/b/` and `a/b0`, the next
        // string that doesn't start with it.
        const AT_PATH: &str = "(path = ?2 OR (path >= ?2 || '/' AND path < ?2 || '0') OR
             old_path = ?2 OR (old_path >= ?2 || '/' AND old_path < ?2 || '0'))";
        for path in paths {
            let (read, found) = self
                .conn
                .lock()
                .unwrap()
                .prepare_cached(&format!(
                    "SELECT COUNT(*), COALESCE(MAX({AT_PATH}), 0) FROM (
                         SELECT path, old_path FROM commit_files WHERE commit_hash = ?1
                         LIMIT {LONG_FILE_LIST})"
                ))
                .and_then(|mut stmt| {
                    stmt.query_row(params![hash.as_str(), path], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?))
                    })
                })
                .map_err(|e| OakError::Database(e.to_string()))?;
            if found {
                return Ok(true);
            }
            if read < LONG_FILE_LIST {
                continue;
            }
            let found = self.read_long_file_list(hash, |conn, first, last| {
                conn.prepare_cached(&format!(
                    "SELECT EXISTS(SELECT 1 FROM commit_files
                     WHERE commit_hash = ?1 AND id BETWEEN ?3 AND ?4 AND {AT_PATH})"
                ))
                .and_then(|mut stmt| {
                    stmt.query_row(params![hash.as_str(), path, first, last], |row| {
                        row.get::<_, bool>(0)
                    })
                })
                .map_err(|e| OakError::Database(e.to_string()))
            })?;
            if found.contains(&true) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn get_commit_without_files(&self, hash: &Hash) -> Result<Option<Commit>> {
        let conn = self.conn.lock().unwrap();

        #[allow(clippy::type_complexity)]
        let result: Option<(String, Option<String>, Option<String>, String, String, Option<String>, String)> = conn
            .prepare_cached(
                "SELECT branch_name, parent_hash, merge_parent_hash, manifest_hash, author, message, timestamp FROM commits WHERE hash = ?1",
            )
            .and_then(|mut stmt| {
                stmt.query_row(
                    params![hash.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
                )
                .optional()
            })
            .map_err(|e| OakError::Database(e.to_string()))?;

        let (
            branch_name,
            parent_hash,
            merge_parent_hash,
            manifest_hash,
            author,
            message,
            timestamp_str,
        ) = match result {
            Some(r) => r,
            None => return Ok(None),
        };

        let timestamp = chrono::DateTime::parse_from_rfc3339(&timestamp_str)
            .map_err(|e| OakError::Database(e.to_string()))?
            .with_timezone(&chrono::Utc);

        Ok(Some(Commit {
            hash: hash.clone(),
            branch_name,
            parent_hash: parent_hash.map(Hash),
            merge_parent_hash: merge_parent_hash.map(Hash),
            manifest_hash: Hash(manifest_hash),
            author,
            message,
            timestamp,
            files: Vec::new(),
        }))
    }

    fn get_commit_links(&self, hash: &Hash) -> Result<Option<CommitLinks>> {
        let conn = self.conn.lock().unwrap();
        conn.prepare_cached(
            "SELECT branch_name, parent_hash, merge_parent_hash, manifest_hash FROM commits WHERE hash = ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_row(params![hash.as_str()], commit_links_row)
                .optional()
        })
        .map_err(|e| OakError::Database(e.to_string()))
    }

    fn get_commit_links_for_branch(&self, branch_name: &str) -> Result<Vec<(Hash, CommitLinks)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT branch_name, parent_hash, merge_parent_hash, manifest_hash, hash FROM commits WHERE branch_name = ?1 ORDER BY timestamp ASC")
            .map_err(|e| OakError::Database(e.to_string()))?;
        let links = stmt
            .query_map(params![branch_name], |row| {
                Ok((Hash(row.get(4)?), commit_links_row(row)?))
            })
            .map_err(|e| OakError::Database(e.to_string()))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(links)
    }

    fn get_commit_header(&self, hash: &Hash) -> Result<Option<Commit>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare_cached(
                "SELECT branch_name, parent_hash, merge_parent_hash, manifest_hash, author, \
                 message, timestamp FROM commits WHERE hash = ?1",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let row = stmt
            .query_row(params![hash.as_str()], |row| {
                Ok((
                    Commit {
                        hash: hash.clone(),
                        branch_name: row.get(0)?,
                        parent_hash: row.get::<_, Option<String>>(1)?.map(Hash),
                        merge_parent_hash: row.get::<_, Option<String>>(2)?.map(Hash),
                        manifest_hash: Hash(row.get(3)?),
                        author: row.get(4)?,
                        message: row.get(5)?,
                        timestamp: chrono::DateTime::UNIX_EPOCH,
                        files: Vec::new(),
                    },
                    row.get::<_, String>(6)?,
                ))
            })
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;
        let Some((mut commit, timestamp)) = row else {
            return Ok(None);
        };
        commit.timestamp = chrono::DateTime::parse_from_rfc3339(&timestamp)
            .map_err(|e| OakError::Database(e.to_string()))?
            .with_timezone(&chrono::Utc);
        Ok(Some(commit))
    }

    fn get_path_record(
        &self,
        commit: &Hash,
        path: &str,
        limit: usize,
    ) -> Result<crate::blame::PathRecord> {
        let conn = self.conn.lock().unwrap();
        let mut failed = None;
        let mut stmt = conn
            .prepare_cached(
                "SELECT path, change_type, old_path, old_blob_hash FROM commit_files WHERE commit_hash = ?1",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![commit.as_str()], |row| {
                let change_type = match row.get_ref(1)?.as_str()? {
                    "added" => ChangeType::Added,
                    "deleted" => ChangeType::Deleted,
                    "renamed" => ChangeType::Renamed,
                    _ => ChangeType::Modified,
                };
                let old_blob: Option<String> = row.get(3)?;
                Ok((row.get(0)?, change_type, row.get(2)?, old_blob.map(Hash)))
            })
            .map_err(|e| OakError::Database(e.to_string()))?
            .map_while(|row| row.map_err(|e| failed = Some(e)).ok());
        let record = crate::blame::PathRecord::find(rows, path, limit);
        match failed {
            Some(e) => Err(OakError::Database(e.to_string())),
            None => Ok(record),
        }
    }

    fn commits_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<Hash>> {
        let conn = self.conn.lock().unwrap();
        // 'g' sorts after every hex digit, so the range is the prefix.
        let mut stmt = conn
            .prepare_cached("SELECT hash FROM commits WHERE hash >= ?1 AND hash < ?2 LIMIT ?3")
            .map_err(|e| OakError::Database(e.to_string()))?;
        let hashes = stmt
            .query_map(params![prefix, format!("{prefix}g"), limit as i64], |row| {
                row.get(0).map(Hash)
            })
            .and_then(|rows| rows.collect())
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(hashes)
    }

    fn repair_commit_fields(&self, verified: &Commit) -> Result<bool> {
        verified.verify_fields()?;
        let Some(stored) = self.get_commit(&verified.hash)? else {
            return Ok(false);
        };
        if stored.verify_fields().is_ok() {
            return Ok(false);
        }
        if stored.parent_hash != verified.parent_hash
            || stored.merge_parent_hash != verified.merge_parent_hash
            || stored.manifest_hash != verified.manifest_hash
        {
            return Err(OakError::InvalidHash(format!(
                "refusing to repair commit {}: the verified fields name different parents or a different manifest than the stored row",
                verified.hash.short()
            )));
        }
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE commits SET branch_name = ?2, author = ?3, message = ?4, timestamp = ?5 WHERE hash = ?1",
                params![
                    verified.hash.as_str(),
                    verified.branch_name,
                    verified.author,
                    verified.message,
                    verified.timestamp.to_rfc3339(),
                ],
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(changed != 0)
    }

    fn has_commit(&self, hash: &Hash) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM commits WHERE hash = ?1",
                params![hash.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(count > 0)
    }

    fn get_commits_for_branch(&self, branch_name: &str) -> Result<Vec<Commit>> {
        let hashes = {
            let conn = self.conn.lock().unwrap();
            branch_lineage_hashes(&conn, branch_name)?
        };

        let mut commits = Vec::new();
        for hash in hashes {
            if let Some(edit) = self.get_commit(&Hash(hash))? {
                commits.push(edit);
            }
        }
        Ok(commits)
    }

    fn count_commits_for_branch(&self, branch_name: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        if branch_name == crate::DEFAULT_BRANCH {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM commits WHERE branch_name = ?1",
                    params![branch_name],
                    |row| row.get(0),
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            return Ok(count as usize);
        }
        Ok(branch_lineage_hashes(&conn, branch_name)?.len())
    }

    fn merge_child_exists(&self, branch_head: &Hash) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM commits WHERE merge_parent_hash = ?1)",
                params![branch_head.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(exists)
    }

    fn get_commits_since(&self, branch_name: &str, since: Option<&Hash>) -> Result<Vec<Commit>> {
        let all = self.get_commits_for_branch(branch_name)?;

        match since {
            None => Ok(all),
            Some(since_hash) => {
                let mut found = false;
                let mut result = Vec::new();
                for commit in &all {
                    if &commit.hash == since_hash {
                        found = true;
                    } else if found {
                        result.push(commit.clone());
                    }
                }
                // If since_hash wasn't found in this branch's commits (e.g.
                // it belongs to a different branch), return all commits —
                // they are all new from the caller's perspective.
                if !found {
                    return Ok(all);
                }
                Ok(result)
            }
        }
    }

    fn get_all_commit_hashes(&self) -> Result<Vec<Hash>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT hash FROM commits ORDER BY timestamp ASC")
            .map_err(|e| OakError::Database(e.to_string()))?;
        let hashes = stmt
            .query_map([], |row| row.get(0).map(Hash))
            .map_err(|e| OakError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(hashes)
    }

    fn get_all_commits(&self) -> Result<Vec<Commit>> {
        let mut commits = Vec::new();
        for hash in self.get_all_commit_hashes()? {
            if let Some(edit) = self.get_commit(&hash)? {
                commits.push(edit);
            }
        }
        Ok(commits)
    }

    // --- Metadata ---

    fn get_metadata(&self, key: MetadataKey) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let result: Option<String> = conn
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                params![key.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(result)
    }

    fn set_metadata(&self, key: MetadataKey, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params![key.as_str(), value],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        drop(conn);
        if key == MetadataKey::EncryptedPaths {
            *self.codec.lock().unwrap() = None;
        }
        Ok(())
    }

    fn insert_metadata_if_absent(&self, key: MetadataKey, value: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, ?2)",
                params![key.as_str(), value],
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(inserted > 0)
    }

    // --- Working-tree stat cache ---

    fn load_stat_cache(&self) -> Result<HashMap<String, StatCacheEntry>> {
        Ok(self
            .stat_cache_rows()?
            .iter()
            .map(|row| (row.path.to_string(), row.to_entry()))
            .collect())
    }

    fn stat_cache_rows(&self) -> Result<StatCacheRows> {
        // On a connection of its own where it can be, so that loading a large
        // cache doesn't hold up (or wait for) other reads of this repository.
        // Inside a transaction only this connection sees its changes.
        let own = {
            let conn = self.conn.lock().unwrap();
            conn.is_autocommit()
                .then(|| conn.path().filter(|path| !path.is_empty()))
                .flatten()
                .map(PathBuf::from)
        }
        .and_then(|path| {
            // Only this thread has it, so SQLite needn't lock it for every
            // column it hands out.
            let conn = Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()?;
            conn.busy_timeout(std::time::Duration::from_secs(5)).ok()?;
            // As on the main connection; without it this reads page by page.
            conn.execute_batch("PRAGMA mmap_size=268435456;").ok()?;
            Some(conn)
        });
        match own.and_then(|conn| read_stat_cache(&conn).ok()) {
            Some(rows) => Ok(rows),
            None => read_stat_cache(&self.conn.lock().unwrap()),
        }
    }

    fn update_stat_cache(
        &self,
        upserts: &[(String, StatCacheEntry)],
        removed: &[String],
    ) -> Result<()> {
        if upserts.is_empty() && removed.is_empty() {
            return Ok(());
        }
        let clock = (!upserts.is_empty())
            .then(|| self.stat_cache_clock())
            .flatten();
        let mut conn = self.conn.lock().unwrap();
        // Rows a power loss takes back only cost reading those files again,
        // so this commit doesn't wait for the disk. (It can still not be torn:
        // in WAL mode `NORMAL` gives up durability, never consistency.)
        let full = conn.is_autocommit()
            && conn
                .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
                .is_ok_and(|level| level == 2)
            && conn.execute_batch("PRAGMA synchronous=NORMAL").is_ok();
        let updated = write_stat_cache(&mut conn, clock, upserts, removed);
        if full {
            conn.execute_batch("PRAGMA synchronous=FULL")
                .map_err(|e| OakError::Database(e.to_string()))?;
        }
        updated
    }

    fn stat_cache_clock(&self) -> Option<i64> {
        // The database is in `.oak`, on the working tree's file system.
        file_clock(self.database_path().ok()?.parent()?)
    }

    // --- Chunk operations ---

    fn store_chunk(&self, hash: &Hash, content: &[u8]) -> Result<()> {
        let format = self.hash_format()?;
        let actual = hash_chunk(format, content);
        if &actual != hash {
            return Err(OakError::InvalidHash(format!(
                "chunk {} does not match content hash {}",
                hash, actual
            )));
        }
        let info = ChunkInfo {
            hash: hash.clone(),
            offset: 0,
            length: u32::try_from(content.len())
                .map_err(|_| OakError::InvalidArgument(format!("chunk {hash} is too large")))?,
        };
        let chunk = StoredChunk::new(info, content.to_vec(), true)?;
        insert_chunks(&self.conn.lock().unwrap(), &[chunk])
    }

    fn get_chunk(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        self.read_object(|conn| read_chunk_row(conn, hash))
    }

    fn has_chunk(&self, hash: &Hash) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM chunks WHERE hash = ?1)",
                params![hash.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(exists)
    }

    fn store_blob_chunks(&self, blob_hash: &Hash, chunks: &[ChunkInfo]) -> Result<()> {
        self.replace_blob_chunks(blob_hash, chunks)
    }

    fn get_blob_chunks(&self, blob_hash: &Hash) -> Result<Option<Vec<ChunkInfo>>> {
        let chunks = self.read_object(|conn| read_mapping(conn, blob_hash).map(Some))?;
        Ok(chunks.filter(|chunks| !chunks.is_empty()))
    }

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
        // Build tree structure and hash the commit before opening the
        // transaction so the SQLite write lock is held only for publication.
        let built = crate::build_tree(&self.encode_entries(entries)?)?;
        let files = self.encode_changes(files)?;
        let manifest_hash = built.root_hash.clone();
        let commit = Commit::with_timestamp(
            branch_name,
            parent_hash,
            merge_parent_hash,
            manifest_hash,
            author,
            message,
            files,
            timestamp,
        )?;
        let commit_hash = commit.hash.clone();

        self.publish_commit(&commit, &built.trees, false)?;
        Ok(commit_hash)
    }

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
        let files = self.encode_changes(files)?;
        let commit = Commit::with_timestamp(
            branch_name,
            parent_hash,
            merge_parent_hash,
            root,
            author,
            message,
            files,
            timestamp,
        )?;
        let commit_hash = commit.hash.clone();
        self.publish_commit(&commit, trees, true)?;
        Ok(commit_hash)
    }
}

// --- Test instrumentation ---

impl SqliteRepository {
    /// How many whole trees have been flattened through this handle by
    /// [`Repository::walk_tree`] or [`Repository::get_manifest`]. Test
    /// instrumentation for load budgets (e.g. `oak status --json` flattens
    /// HEAD exactly once).
    #[doc(hidden)]
    pub fn tree_flatten_count(&self) -> u64 {
        self.tree_flattens.load(Ordering::Relaxed)
    }

    /// How many tree objects [`Repository::get_tree`] has been asked for
    /// through this handle. A flatten that bypasses `walk_tree` (a caller
    /// driving `flatten_tree` with its own fetch closure) still shows up
    /// here, one read per directory.
    #[doc(hidden)]
    pub fn tree_read_count(&self) -> u64 {
        self.tree_reads.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_decoder_reuses_context_and_grows_for_large_rows() {
        let small = b"blob\ta.txt\tabc\tregular".to_vec();
        // Larger than the initial 64 KiB buffer and poorly compressible.
        let large: Vec<u8> = (0..300_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for raw in [&small, &large, &small] {
            let stored = zstd_compress(raw).unwrap();
            assert_eq!(&zstd_decompress_tree(&stored).unwrap(), raw);
        }
        let frame = zstd_compress(&small).unwrap();
        for bad in [
            b"not a zstd frame".to_vec(),
            Vec::new(),
            [frame.as_slice(), b"trailing"].concat(),
            frame[..frame.len() - 1].to_vec(),
        ] {
            assert_eq!(
                zstd_decompress_tree(&bad).is_err(),
                zstd_decompress(&bad).is_err(),
                "{bad:?}"
            );
        }
        let two = [frame.as_slice(), frame.as_slice()].concat();
        assert_eq!(
            zstd_decompress_tree(&two).unwrap(),
            zstd_decompress(&two).unwrap()
        );
        assert!(zstd_decompress_tree(b"not a zstd frame").is_err());
        // A failed row leaves the per-thread decoder usable.
        assert_eq!(
            zstd_decompress_tree(&zstd_compress(&small).unwrap()).unwrap(),
            small
        );
    }

    fn delete_migration_row(db_path: &Path, version: &str) {
        let conn = Connection::open(db_path).unwrap();
        conn.execute(
            "DELETE FROM migrations WHERE version = ?1",
            params![version],
        )
        .unwrap();
    }

    fn migration_succeeded(db_path: &Path, version: &str) -> bool {
        let conn = Connection::open(db_path).unwrap();
        conn.query_row(
            "SELECT succeeded FROM migrations WHERE version = ?1",
            params![version],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .unwrap()
            == Some(1)
    }

    #[test]
    fn missing_0007_row_with_existing_blob_codec_is_marked_applied() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("oak.db");
        drop(SqliteRepository::open(&db_path).unwrap());
        delete_migration_row(&db_path, "0007_blobs_codec");

        SqliteRepository::open(&db_path).unwrap();

        assert!(migration_succeeded(&db_path, "0007_blobs_codec"));
    }

    #[test]
    fn missing_0008_row_with_existing_tree_content_is_marked_applied() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("oak.db");
        drop(SqliteRepository::open(&db_path).unwrap());
        delete_migration_row(&db_path, "0008_trees_content");

        SqliteRepository::open(&db_path).unwrap();

        assert!(migration_succeeded(&db_path, "0008_trees_content"));
    }

    /// Objects come back right from many threads, including what only an open
    /// transaction has, and what isn't stored isn't found.
    #[test]
    fn objects_read_from_many_threads_at_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let content = |i: usize| format!("blob {i} ").repeat(1 + i % 50).into_bytes();
        let mut hashes: Vec<Hash> = (0..300)
            .map(|i| repo.put_blob(content(i)).unwrap())
            .collect();
        let tree = repo
            .put_tree(vec![ManifestEntry {
                path: "a".to_string(),
                blob_hash: hashes[0].clone(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        repo.bulk_begin().unwrap();
        hashes.extend((300..400).map(|i| repo.put_blob(content(i)).unwrap()));
        let absent = hash_bytes(b"absent");

        std::thread::scope(|scope| {
            for start in 0..16 {
                let (repo, hashes, tree, absent) = (&repo, &hashes, &tree, &absent);
                scope.spawn(move || {
                    for k in 0..hashes.len() {
                        let i = (k * 7 + start * 31) % hashes.len();
                        let blob = repo.get_blob(&hashes[i]).unwrap().unwrap();
                        assert_eq!(blob.content, content(i));
                        assert!(repo.get_blob(absent).unwrap().is_none());
                        assert_eq!(repo.get_tree(tree).unwrap().unwrap().entries.len(), 1);
                    }
                });
            }
        });
        repo.bulk_commit().unwrap();
        assert!(repo.readers.opened.load(Ordering::Relaxed) <= ReaderPool::MAX);
    }

    #[test]
    fn test_blob_roundtrip() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_str("hello world");

        repo.store_blob(&blob).unwrap();
        let retrieved = repo.get_blob(&blob.hash).unwrap().unwrap();

        assert_eq!(retrieved.hash, blob.hash);
        assert_eq!(retrieved.content, blob.content);
    }

    /// Enough directories that rows are decoded on other threads, in shapes
    /// the order could go wrong in: files between directories, one subtree in
    /// two places, deep chains.
    #[test]
    fn walk_tree_matches_a_plain_flatten_and_reports_bad_rows() {
        let repo = SqliteRepository::in_memory().unwrap();
        let mut entries = Vec::new();
        let mut add = |path: String, content: String| {
            entries.push(ManifestEntry {
                path,
                blob_hash: Blob::from_str(&content).hash,
                mode: FileMode::Regular,
            });
        };
        for i in 0..40 {
            for j in 0..5 {
                add(format!("d{i}/s{j}/file"), format!("{i}-{j}"));
                add(format!("d{i}/s{j}.txt"), format!("{i}.{j}"));
                add(format!("d{i}/same/x/y{j}"), format!("same {j}"));
            }
            add(format!("d{i}-after"), format!("after {i}"));
            let deep = vec![format!("n{i}"); 1 + i % 12].join("/");
            add(format!("deep/{deep}/leaf"), format!("leaf {i}"));
        }
        let root = repo.put_tree(entries).unwrap();

        let mut reads = 0;
        let expected = crate::flatten_tree(&root, &mut |hash| {
            reads += 1;
            Ok(repo.get_tree(hash)?.unwrap())
        })
        .unwrap();
        let before = repo.tree_read_count();
        let walked = repo.walk_tree(&root).unwrap();
        assert_eq!(repo.tree_read_count() - before, reads);
        let key = |e: &ManifestEntry| (e.path.clone(), e.blob_hash.clone(), e.mode);
        assert_eq!(
            walked.iter().map(key).collect::<Vec<_>>(),
            expected.iter().map(key).collect::<Vec<_>>()
        );

        let leaf = repo
            .resolve_path_in_tree(&root, "d39/s4")
            .unwrap()
            .unwrap()
            .hash;
        let set = |sql: &str| {
            let conn = repo.conn.lock().unwrap();
            assert_eq!(conn.execute(sql, params![leaf.as_str()]).unwrap(), 1);
        };
        set("UPDATE trees SET content = (SELECT content FROM trees WHERE hash <> ?1) WHERE hash = ?1");
        assert!(matches!(
            repo.walk_tree(&root),
            Err(OakError::InvalidHash(_))
        ));
        set("DELETE FROM trees WHERE hash = ?1");
        assert!(matches!(
            repo.walk_tree(&root),
            Err(OakError::ManifestNotFound(hash)) if hash == leaf.as_str()
        ));
        // The failed walks leave no transaction open.
        repo.put_tree(Vec::new()).unwrap();
        assert!(repo.conn.lock().unwrap().is_autocommit());
    }

    /// The cache is read on another connection, except inside a transaction,
    /// whose changes only this one sees.
    #[test]
    fn stat_cache_rows_see_this_connections_changes() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let entry = StatCacheEntry {
            mtime_ns: 1,
            ctime_ns: 2,
            size: 3,
            blob_hash: Blob::from_str("x").hash,
        };
        repo.update_stat_cache(&[("a".to_string(), entry.clone())], &[])
            .unwrap();
        let rows = repo.stat_cache_rows().unwrap();
        assert_eq!(rows.len(), 1);
        let row = rows.get(0).unwrap();
        assert_eq!((row.path, row.to_entry()), ("a", entry.clone()));
        repo.write_txn_begin().unwrap();
        repo.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM stat_cache", [])
            .unwrap();
        assert!(repo.stat_cache_rows().unwrap().is_empty());
        repo.write_txn_rollback();
        assert_eq!(repo.load_stat_cache().unwrap()["a"], entry);
    }

    #[test]
    fn commit_lists_path_matches_files_and_directories_on_either_side() {
        let repo = SqliteRepository::in_memory().unwrap();
        let change = |path: &str, old_path: Option<&str>| FileChange {
            path: path.to_string(),
            change_type: ChangeType::Added,
            old_blob_hash: None,
            new_blob_hash: None,
            old_path: old_path.map(str::to_string),
            old_mode: None,
            new_mode: None,
        };
        let commit = Commit::new(
            "a".to_string(),
            None,
            None,
            hash_bytes(b"root"),
            "author".to_string(),
            None,
            vec![
                change("dir/sub/file", None),
                change("dir-2", None),
                change("new/name", Some("old/name")),
                change("100%_x/y", None),
            ],
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        for (path, listed) in [
            ("dir", true),
            ("dir/sub", true),
            ("dir/sub/file", true),
            ("dir/su", false),
            ("dir/sub/file/x", false),
            ("dir-", false),
            ("dir-2", true),
            ("new", true),
            ("old", true),
            ("old/name", true),
            ("ol", false),
            ("100%_x", true),
            ("100", false),
            ("Dir", false),
            ("", false),
        ] {
            let found = repo
                .commit_lists_path(&commit.hash, &["other".to_string(), path.to_string()])
                .unwrap();
            assert_eq!(found, listed, "{path}");
        }
        assert!(!repo.commit_lists_path(&commit.hash, &[]).unwrap());
    }

    #[test]
    fn commit_links_are_the_commits_own() {
        let repo = SqliteRepository::in_memory().unwrap();
        let commit = |branch: &str, parent: Option<&Commit>, merged: Option<&Commit>| {
            let commit = Commit::new(
                branch.to_string(),
                parent.map(|c| c.hash.clone()),
                merged.map(|c| c.hash.clone()),
                hash_bytes(format!("{branch} {}", parent.is_some()).as_bytes()),
                "author".to_string(),
                None,
                vec![FileChange {
                    path: "f".to_string(),
                    change_type: ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(hash_bytes(b"f")),
                    old_path: None,
                    old_mode: None,
                    new_mode: None,
                }],
            )
            .unwrap();
            repo.store_commit(&commit).unwrap();
            commit
        };
        let root = commit("a", None, None);
        let other = commit("b", Some(&root), None);
        let merge = commit("a", Some(&root), Some(&other));

        for stored in [&root, &other, &merge] {
            let links = repo.get_commit_links(&stored.hash).unwrap().unwrap();
            assert_eq!(links.branch_name, stored.branch_name);
            assert_eq!(links.parent_hash, stored.parent_hash);
            assert_eq!(links.merge_parent_hash, stored.merge_parent_hash);
            assert_eq!(links.manifest_hash, stored.manifest_hash);
            assert_eq!(repo.count_commit_files(&stored.hash).unwrap(), 1);
            let full = repo.get_commit(&stored.hash).unwrap().unwrap();
            assert_eq!(full.files.len(), 1);
            let bare = repo
                .get_commit_without_files(&stored.hash)
                .unwrap()
                .unwrap();
            assert!(bare.files.is_empty());
            assert_eq!((bare.hash, bare.timestamp), (full.hash, full.timestamp));
        }
        assert_eq!(repo.get_commit_links(&hash_bytes(b"no")).unwrap(), None);
        let on_a = repo.get_commit_links_for_branch("a").unwrap();
        let hashes: Vec<&Hash> = on_a.iter().map(|(hash, _)| hash).collect();
        assert_eq!(hashes, [&root.hash, &merge.hash]);
        assert_eq!(on_a[1].1.merge_parent_hash.as_ref(), Some(&other.hash));
        assert!(repo.get_commit_links_for_branch("c").unwrap().is_empty());
    }

    #[test]
    fn test_tree_put_walk_roundtrip() {
        let repo = SqliteRepository::in_memory().unwrap();
        // Store the blobs first (FK enforcement at sqlite level requires they exist).
        for content in ["a", "b", "c"] {
            repo.store_blob(&Blob::from_str(content)).unwrap();
        }

        let entries = vec![
            ManifestEntry {
                path: "src/lib.rs".to_string(),
                blob_hash: Blob::from_str("a").hash,
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "src/bin/main.rs".to_string(),
                blob_hash: Blob::from_str("b").hash,
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "README.md".to_string(),
                blob_hash: Blob::from_str("c").hash,
                mode: FileMode::Regular,
            },
        ];

        let root = repo.put_tree(entries.clone()).unwrap();
        assert!(repo.has_tree(&root).unwrap());

        let walked = repo.walk_tree(&root).unwrap();
        assert_eq!(walked.len(), 3);

        let manifest = Manifest::new(entries);
        let walked_manifest = Manifest::new(walked);
        assert_eq!(manifest.hash, walked_manifest.hash);
    }

    #[test]
    fn put_tree_commit_stores_new_trees_and_advances_refs() {
        let repo = SqliteRepository::in_memory().unwrap();
        let entry = |path: &str, content: &str| ManifestEntry {
            path: path.to_string(),
            blob_hash: crate::hash_string(content),
            mode: FileMode::Regular,
        };
        let base = crate::build_tree(&[entry("src/a.rs", "a"), entry("docs/x.md", "x")]).unwrap();
        for tree in &base.trees {
            repo.store_tree(tree).unwrap();
        }
        // An edit that reuses the stored `docs/` subtree by hash.
        let mut fetch = |h: &Hash| {
            repo.get_tree(h)?
                .ok_or_else(|| OakError::ManifestNotFound(h.to_string()))
        };
        let edited =
            crate::edit_tree(&base.root_hash, &[entry("src/a.rs", "a2")], &[], &mut fetch).unwrap();
        assert_eq!(edited.trees.len(), 2, "new root and src/ only");

        let commit = repo
            .put_tree_commit_and_advance_refs(
                "feature".to_string(),
                None,
                None,
                edited.root_hash.clone(),
                &edited.trees,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        assert_eq!(
            repo.get_branch_head("feature").unwrap(),
            Some(commit.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(commit.clone()));
        assert_eq!(
            repo.get_commit(&commit).unwrap().unwrap().manifest_hash,
            edited.root_hash
        );
        let manifest = repo.get_manifest(&edited.root_hash).unwrap().unwrap();
        assert_eq!(
            manifest.hash,
            Manifest::new(vec![entry("src/a.rs", "a2"), entry("docs/x.md", "x")]).hash
        );

        // A root that is neither passed nor stored is refused, and no ref moves.
        let dangling = crate::build_tree(&[entry("lost.txt", "lost")]).unwrap();
        let err = repo
            .put_tree_commit_and_advance_refs(
                "feature".to_string(),
                Some(commit.clone()),
                None,
                dangling.root_hash,
                &[],
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap_err();
        assert!(matches!(err, OakError::ManifestNotFound(_)), "got {err:?}");
        assert_eq!(repo.get_branch_head("feature").unwrap(), Some(commit));
    }

    #[test]
    fn store_tree_rejects_mismatched_storage_hash() {
        let repo = SqliteRepository::in_memory().unwrap();
        let tree = Tree::new(vec![TreeEntry {
            name: "a.txt".to_string(),
            kind: TreeEntryKind::Blob,
            hash: Hash::from_hex(&"a".repeat(64)).unwrap(),
            mode: FileMode::Regular,
            size: None,
        }])
        .unwrap();
        let mut tampered = tree.clone();
        tampered.hash = Hash::from_hex(&"b".repeat(64)).unwrap();

        let err = repo.store_tree(&tampered).unwrap_err();
        assert!(
            matches!(err, OakError::InvalidHash(_)),
            "expected invalid hash error, got {err:?}"
        );
        assert!(!repo.has_tree(&tampered.hash).unwrap());
        assert!(repo.get_tree(&tampered.hash).unwrap().is_none());
    }

    #[test]
    fn get_tree_rejects_compressed_row_under_mismatched_hash() {
        let repo = SqliteRepository::in_memory().unwrap();
        let tree = Tree::new(vec![TreeEntry {
            name: "a.txt".to_string(),
            kind: TreeEntryKind::Blob,
            hash: Hash::from_hex(&"a".repeat(64)).unwrap(),
            mode: FileMode::Regular,
            size: None,
        }])
        .unwrap();
        let claimed = Hash::from_hex(&"c".repeat(64)).unwrap();
        let content = zstd_compress(&tree.canonical_bytes()).unwrap();
        {
            let conn = repo.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO trees (hash, content) VALUES (?1, ?2)",
                rusqlite::params![claimed.as_str(), content],
            )
            .unwrap();
        }

        let err = repo.get_tree(&claimed).unwrap_err();
        assert!(
            matches!(err, OakError::InvalidHash(_)),
            "expected invalid hash error, got {err:?}"
        );
    }

    #[test]
    fn legacy_tree_entries_fallback() {
        // A tree written in the pre-0008 format (trees.content NULL + per-entry
        // tree_entries rows) must still read back correctly via get_tree's
        // fallback, identically to the new compressed-content format.
        let repo = SqliteRepository::in_memory().unwrap();
        let entries = vec![
            TreeEntry {
                name: "a.txt".to_string(),
                kind: TreeEntryKind::Blob,
                hash: Hash::from_hex(&"a".repeat(64)).unwrap(),
                mode: FileMode::Executable,
                size: None,
            },
            TreeEntry {
                name: "sub".to_string(),
                kind: TreeEntryKind::Tree,
                hash: Hash::from_hex(&"b".repeat(64)).unwrap(),
                mode: FileMode::Regular,
                size: None,
            },
        ];
        let tree = Tree::new(entries).unwrap();
        {
            let conn = repo.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO trees (hash) VALUES (?1)",
                rusqlite::params![tree.hash.as_str()],
            )
            .unwrap();
            for e in &tree.entries {
                let mode_str = match (e.kind, e.mode) {
                    (TreeEntryKind::Tree, _) => "tree",
                    (TreeEntryKind::Blob, FileMode::Regular) => "regular",
                    (TreeEntryKind::Blob, FileMode::Executable) => "executable",
                    (TreeEntryKind::Blob, FileMode::Symlink) => "symlink",
                };
                conn.execute(
                    "INSERT INTO tree_entries (tree_hash, name, kind, hash, mode) VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![tree.hash.as_str(), e.name, e.kind.as_str(), e.hash.as_str(), mode_str],
                )
                .unwrap();
            }
        }
        let got = repo.get_tree(&tree.hash).unwrap().unwrap();
        assert_eq!(got.hash, tree.hash);
        assert_eq!(got.canonical_bytes(), tree.canonical_bytes());
        for entry in &tree.entries {
            let found = repo.get_tree_entry(&tree.hash, &entry.name).unwrap();
            assert_eq!(found.unwrap().unwrap().hash, entry.hash);
        }
        assert!(repo
            .get_tree_entry(&tree.hash, "c")
            .unwrap()
            .unwrap()
            .is_none());
    }

    /// Rows are decoded with the size they record; one that is wrong about it
    /// still reads as what it holds, and a damaged one is an error.
    #[test]
    fn a_blob_row_with_a_wrong_size_or_bad_content() {
        let repo = SqliteRepository::in_memory().unwrap();
        let text = b"the same line\n".repeat(400);
        let blob = Blob::new(text.clone());
        repo.store_blob(&blob).unwrap();
        for size in [0, 10, 100_000, i64::MAX, -1] {
            repo.conn
                .lock()
                .unwrap()
                .execute("UPDATE blobs SET size = ?1", params![size])
                .unwrap();
            let got = repo.get_blob(&blob.hash).unwrap().unwrap();
            assert_eq!(got.content, text, "size {size}");
        }
        repo.conn
            .lock()
            .unwrap()
            .execute("UPDATE blobs SET content = substr(content, 1, 20)", [])
            .unwrap();
        assert!(repo.get_blob(&blob.hash).is_err());
        // Good rows still decode afterwards.
        let other = Blob::new(b"another line\n".repeat(50));
        repo.store_blob(&other).unwrap();
        assert_eq!(
            repo.get_blob(&other.hash).unwrap().unwrap().content,
            other.content
        );
    }

    /// The commit that adds a large repository is read in parts; every file
    /// is in exactly one of them.
    #[test]
    fn long_file_lists_are_read_in_full() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("oak.db");
        let repo = SqliteRepository::open(&path).unwrap();
        let long = LONG_FILE_LIST as usize;
        let mut commits = Vec::new();
        repo.write_txn_begin().unwrap();
        for (name, files) in [("before", 3), ("exact", long), ("long", long * 2 + 7)] {
            let changes = (0..files)
                .map(|i| FileChange {
                    path: format!("{name}/{i}"),
                    change_type: ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: None,
                    old_path: None,
                    old_mode: None,
                    new_mode: None,
                })
                .collect();
            let commit = Commit::new(
                "main".to_string(),
                None,
                None,
                hash_bytes(name.as_bytes()),
                "author".to_string(),
                None,
                changes,
            )
            .unwrap();
            repo.store_commit(&commit).unwrap();
            commits.push((name, files, commit.hash));
        }
        repo.write_txn_commit().unwrap();
        // Holes in the row ids are no files.
        repo.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM commit_files WHERE path = 'long/30000'", [])
            .unwrap();
        commits[2].1 -= 1;

        let history = SqliteRepository::open_history(&path).unwrap();
        for repo in [&repo, &history] {
            for (name, files, hash) in &commits {
                assert_eq!(repo.count_commit_files(hash).unwrap(), *files, "{name}");
                let lists = |path: String| repo.commit_lists_path(hash, &[path]).unwrap();
                assert!(lists(name.to_string()));
                assert!(lists(format!("{name}/0")));
                assert!(lists(format!("{name}/{}", files - 1)));
                assert!(!lists(format!("{name}/x")));
                assert!(!lists("none".to_string()));
            }
        }
    }

    /// Threads that read history each open their own connection, and see what
    /// the first one does.
    #[test]
    fn another_history_reads_the_same_trees() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("oak.db");
        let repo = SqliteRepository::open(&path).unwrap();
        assert!(repo.another_history().is_none());
        let blob = Blob::new(b"a".to_vec());
        repo.store_blob(&blob).unwrap();
        let root = repo
            .put_tree(vec![ManifestEntry {
                path: "a.txt".to_string(),
                blob_hash: blob.hash.clone(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        let history = SqliteRepository::open_history(&path).unwrap();
        let another = history.another_history().unwrap();
        for repo in [&history, &another, &another.another_history().unwrap()] {
            let entry = repo.get_tree_entry(&root, "a.txt").unwrap();
            assert_eq!(entry.unwrap().unwrap().hash, blob.hash);
            let none = repo.get_tree_entry(&crate::hash_string("none"), "a.txt");
            assert!(none.unwrap().is_none());
        }
    }

    #[test]
    fn compact_storage_backfills_drops_and_recompresses() {
        let repo = SqliteRepository::in_memory().unwrap();

        // A new-format tree via the normal write path (gets trees.content).
        repo.store_blob(&Blob::from_str("x")).unwrap();
        let new_root = repo
            .put_tree(vec![ManifestEntry {
                path: "dir/x.txt".to_string(),
                blob_hash: Blob::from_str("x").hash,
                mode: FileMode::Regular,
            }])
            .unwrap();

        // A legacy tree: content NULL + tree_entries rows.
        let legacy = Tree::new(vec![TreeEntry {
            name: "old.txt".to_string(),
            kind: TreeEntryKind::Blob,
            hash: Hash::from_hex(&"c".repeat(64)).unwrap(),
            mode: FileMode::Regular,
            size: None,
        }])
        .unwrap();
        // A legacy raw blob: codec 0, compressible.
        let legacy_blob = Blob::from_str(&"zzzz ".repeat(80));
        {
            let conn = repo.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO trees (hash) VALUES (?1)",
                rusqlite::params![legacy.hash.as_str()],
            )
            .unwrap();
            for e in &legacy.entries {
                conn.execute(
                    "INSERT INTO tree_entries (tree_hash, name, kind, hash, mode) VALUES (?1, ?2, ?3, ?4, 'regular')",
                    rusqlite::params![legacy.hash.as_str(), e.name, e.kind.as_str(), e.hash.as_str()],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO blobs (hash, content, size, codec) VALUES (?1, ?2, ?3, 0)",
                rusqlite::params![
                    legacy_blob.hash.as_str(),
                    legacy_blob.content,
                    legacy_blob.size as i64
                ],
            )
            .unwrap();
        }

        let stats = repo.compact_storage().unwrap();
        assert_eq!(stats.trees_backfilled, 1);
        assert!(stats.tree_entries_dropped);
        assert!(stats.blobs_recompressed >= 1);

        // tree_entries table is gone.
        {
            let conn = repo.conn.lock().unwrap();
            assert!(!table_exists(&conn, "tree_entries").unwrap());
        }

        // Both trees and both blobs still read correctly.
        assert!(repo.get_tree(&new_root).unwrap().is_some());
        let got_legacy = repo.get_tree(&legacy.hash).unwrap().unwrap();
        assert_eq!(got_legacy.canonical_bytes(), legacy.canonical_bytes());
        assert_eq!(
            repo.get_blob(&legacy_blob.hash).unwrap().unwrap().content,
            legacy_blob.content
        );

        // Idempotent: a second run is a no-op (plus a VACUUM).
        let stats2 = repo.compact_storage().unwrap();
        assert_eq!(stats2.trees_backfilled, 0);
        assert_eq!(stats2.blobs_recompressed, 0);
    }

    #[test]
    fn legacy_raw_blob_fallback() {
        // A pre-0007 blob row (raw content, codec 0) must read back as plaintext
        // even though new writes would have zstd-compressed it.
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_str(&"hello world ".repeat(50)); // very compressible
        {
            let conn = repo.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO blobs (hash, content, size, codec) VALUES (?1, ?2, ?3, 0)",
                rusqlite::params![blob.hash.as_str(), blob.content, blob.size as i64],
            )
            .unwrap();
        }
        let got = repo.get_blob(&blob.hash).unwrap().unwrap();
        assert_eq!(got.content, blob.content);
    }

    #[test]
    fn new_blob_compresses_and_roundtrips() {
        // A compressible blob stored through the normal path is zstd-encoded
        // (codec 1) yet returns identical plaintext.
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_str(&"abcabcabc ".repeat(100));
        repo.store_blob(&blob).unwrap();
        let codec: i64 = {
            let conn = repo.conn.lock().unwrap();
            conn.query_row(
                "SELECT codec FROM blobs WHERE hash = ?1",
                rusqlite::params![blob.hash.as_str()],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(codec, 1, "compressible blob should store as zstd");
        let got = repo.get_blob(&blob.hash).unwrap().unwrap();
        assert_eq!(got.content, blob.content);
    }

    #[test]
    fn test_tree_subtree_dedup() {
        let repo = SqliteRepository::in_memory().unwrap();
        for content in ["x", "y"] {
            repo.store_blob(&Blob::from_str(content)).unwrap();
        }

        // Two roots that share the "shared/" subtree exactly.
        let entries_a = vec![
            ManifestEntry {
                path: "shared/x.txt".to_string(),
                blob_hash: Blob::from_str("x").hash,
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "shared/y.txt".to_string(),
                blob_hash: Blob::from_str("y").hash,
                mode: FileMode::Regular,
            },
        ];
        let entries_b = vec![
            ManifestEntry {
                path: "shared/x.txt".to_string(),
                blob_hash: Blob::from_str("x").hash,
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "shared/y.txt".to_string(),
                blob_hash: Blob::from_str("y").hash,
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "extra.txt".to_string(),
                blob_hash: Blob::from_str("x").hash,
                mode: FileMode::Regular,
            },
        ];

        let root_a = repo.put_tree(entries_a).unwrap();
        let root_b = repo.put_tree(entries_b).unwrap();
        assert_ne!(root_a, root_b);

        // The "shared" subtree should be the same object for both roots.
        let shared_a = repo.subtree_at_path(&root_a, "shared").unwrap().unwrap();
        let shared_b = repo.subtree_at_path(&root_b, "shared").unwrap().unwrap();
        assert_eq!(shared_a, shared_b);
    }

    #[test]
    fn test_tree_resolve_path() {
        let repo = SqliteRepository::in_memory().unwrap();
        repo.store_blob(&Blob::from_str("file")).unwrap();
        let entries = vec![ManifestEntry {
            path: "a/b/c.txt".to_string(),
            blob_hash: Blob::from_str("file").hash,
            mode: FileMode::Regular,
        }];
        let root = repo.put_tree(entries).unwrap();

        let blob = repo.resolve_path_in_tree(&root, "a/b/c.txt").unwrap();
        assert!(blob.is_some());
        assert_eq!(blob.unwrap().kind, TreeEntryKind::Blob);

        let dir = repo.resolve_path_in_tree(&root, "a/b").unwrap();
        assert_eq!(dir.unwrap().kind, TreeEntryKind::Tree);

        let missing = repo.resolve_path_in_tree(&root, "a/zzz.txt").unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn test_tree_put_idempotent() {
        let repo = SqliteRepository::in_memory().unwrap();
        repo.store_blob(&Blob::from_str("c")).unwrap();
        let entries = vec![ManifestEntry {
            path: "x.txt".to_string(),
            blob_hash: Blob::from_str("c").hash,
            mode: FileMode::Regular,
        }];
        let r1 = repo.put_tree(entries.clone()).unwrap();
        let r2 = repo.put_tree(entries).unwrap();
        assert_eq!(r1, r2);
    }

    #[test]
    fn test_put_commit_and_advance_refs_stores_commit_and_moves_heads() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_str("content");
        repo.store_blob(&blob).unwrap();
        let entries = vec![ManifestEntry {
            path: "file.txt".to_string(),
            blob_hash: blob.hash.clone(),
            mode: FileMode::Regular,
        }];
        let files = vec![FileChange {
            path: "file.txt".to_string(),
            change_type: ChangeType::Added,
            old_blob_hash: None,
            new_blob_hash: Some(blob.hash),
            old_path: None,
            old_mode: None,
            new_mode: None,
        }];
        let timestamp = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

        let commit_hash = repo
            .put_commit_and_advance_refs(
                "main".to_string(),
                None,
                None,
                entries,
                "tester <t@example.com>".to_string(),
                None,
                timestamp,
                files,
            )
            .unwrap();

        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(commit_hash.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(commit_hash.clone()));
        let commit = repo.get_commit(&commit_hash).unwrap().unwrap();
        assert_eq!(commit.timestamp, timestamp);
        assert_eq!(commit.files.len(), 1);
        let manifest = repo.get_manifest(&commit.manifest_hash).unwrap().unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].path, "file.txt");
    }

    #[test]
    fn test_manifest_roundtrip() {
        let repo = SqliteRepository::in_memory().unwrap();

        let blob = Blob::from_str("content");
        repo.store_blob(&blob).unwrap();

        let manifest = Manifest::new(vec![ManifestEntry {
            path: "test.txt".to_string(),
            blob_hash: blob.hash.clone(),
            mode: FileMode::Regular,
        }]);

        repo.store_manifest(&manifest).unwrap();
        let retrieved = repo.get_manifest(&manifest.hash).unwrap().unwrap();

        assert_eq!(retrieved.hash, manifest.hash);
        assert_eq!(retrieved.entries.len(), 1);
        assert_eq!(retrieved.entries[0].path, "test.txt");
    }

    #[test]
    fn move_checkout_moves_everything_or_nothing() {
        let repo = SqliteRepository::in_memory().unwrap();
        let commit = Commit::new(
            "a".to_string(),
            None,
            None,
            hash_bytes(b"root"),
            "author".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        let branch = Branch::new("b".to_string(), None, Some("main".to_string()));

        repo.move_checkout(Some(&branch), "b", Some(&commit.hash))
            .unwrap();
        assert_eq!(
            repo.get_branch_head("b").unwrap(),
            Some(commit.hash.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(commit.hash.clone()));
        assert_eq!(repo.get_current_branch_name().unwrap(), Some("b".into()));

        // A head whose commit isn't stored violates the branch head's key.
        let other = Branch::new("c".to_string(), None, Some("main".to_string()));
        let absent = hash_bytes(b"absent");
        assert!(repo
            .move_checkout(Some(&other), "c", Some(&absent))
            .is_err());
        assert!(repo.get_branch("c").unwrap().is_none());
        assert_eq!(repo.get_head().unwrap(), Some(commit.hash.clone()));
        assert_eq!(repo.get_current_branch_name().unwrap(), Some("b".into()));

        repo.move_checkout(None, "", None).unwrap();
        assert_eq!(repo.get_current_branch_name().unwrap(), None);
        assert_eq!(repo.get_head().unwrap(), Some(commit.hash));
    }

    #[test]
    fn stat_cache_updates_leave_the_connection_fully_durable() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let synchronous = || -> i64 {
            let conn = repo.conn.lock().unwrap();
            conn.query_row("PRAGMA synchronous", [], |row| row.get(0))
                .unwrap()
        };
        let entry = StatCacheEntry {
            mtime_ns: 1,
            ctime_ns: 2,
            size: 3,
            blob_hash: hash_bytes(b"x"),
        };
        assert_eq!(synchronous(), 2);
        repo.update_stat_cache(&[("a".into(), entry.clone())], &["b".into()])
            .unwrap();
        assert_eq!(synchronous(), 2);
        // A bulk transaction's own setting stays its own.
        repo.bulk_begin().unwrap();
        repo.update_stat_cache(&[("b".into(), entry.clone())], &[])
            .unwrap_or_default();
        assert_eq!(synchronous(), 1);
        repo.bulk_commit().unwrap();
        assert_eq!(synchronous(), 2);
        assert_eq!(repo.load_stat_cache().unwrap()["a"], entry);
    }

    /// A file stamped no earlier than the clock reads could be edited again
    /// without its times changing: its row keeps the hash but matches no file.
    #[test]
    fn stat_cache_rows_of_files_changed_just_now_match_nothing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let clock = repo.stat_cache_clock().unwrap();
        let hour = 3600 * 1_000_000_000;
        let row = |mtime_ns, ctime_ns| StatCacheEntry {
            mtime_ns,
            ctime_ns,
            size: 3,
            blob_hash: hash_bytes(b"x"),
        };
        repo.update_stat_cache(
            &[
                ("old".into(), row(clock - hour, clock - hour)),
                ("written".into(), row(clock + hour, clock - hour)),
                ("touched".into(), row(clock - hour, clock + hour)),
            ],
            &[],
        )
        .unwrap();
        let rows = repo.load_stat_cache().unwrap();
        assert_eq!(rows["old"], row(clock - hour, clock - hour));
        assert_eq!(rows["written"].size, -1);
        assert_eq!(rows["touched"].size, -1);
        assert_eq!(rows["touched"].blob_hash, hash_bytes(b"x"));

        // The same tick is as bad as a later one.
        assert_eq!(row(7, 6).size_as_of(7), -1);
        assert_eq!(row(6, 7).size_as_of(7), -1);
        assert_eq!(row(6, 6).size_as_of(7), 3);
        assert_eq!(
            std::fs::read_dir(temp.path())
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with("clock-")
                })
                .count(),
            0
        );
    }

    #[test]
    fn test_branch_roundtrip() {
        let repo = SqliteRepository::in_memory().unwrap();

        let br = Branch::new("feature-x".to_string(), Some("A feature".to_string()), None);
        repo.store_branch(&br).unwrap();

        let retrieved = repo.get_branch("feature-x").unwrap().unwrap();
        assert_eq!(retrieved.name, "feature-x");
        assert_eq!(retrieved.description, Some("A feature".to_string()));
        assert_eq!(retrieved.status, BranchStatus::Open);
    }

    #[test]
    fn test_commit_roundtrip() {
        let repo = SqliteRepository::in_memory().unwrap();

        let blob = Blob::from_str("content");
        repo.store_blob(&blob).unwrap();

        let manifest = Manifest::new(vec![ManifestEntry {
            path: "test.txt".to_string(),
            blob_hash: blob.hash.clone(),
            mode: FileMode::Regular,
        }]);
        repo.store_manifest(&manifest).unwrap();

        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        let commit = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "Test Author".to_string(),
            Some("Initial commit".to_string()),
            vec![FileChange {
                path: "test.txt".to_string(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(blob.hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: None,
            }],
        )
        .unwrap();

        repo.store_commit(&commit).unwrap();
        let retrieved = repo.get_commit(&commit.hash).unwrap().unwrap();

        assert_eq!(retrieved.hash, commit.hash);
        assert_eq!(retrieved.branch_name, "main");
        assert_eq!(retrieved.message, Some("Initial commit".to_string()));
        assert_eq!(retrieved.files.len(), 1);
    }

    #[test]
    fn store_commit_is_idempotent_for_file_changes() {
        let repo = SqliteRepository::in_memory().unwrap();

        let blob = Blob::from_str("content");
        repo.store_blob(&blob).unwrap();
        let manifest = Manifest::new(vec![ManifestEntry {
            path: "test.txt".to_string(),
            blob_hash: blob.hash.clone(),
            mode: FileMode::Regular,
        }]);
        repo.store_manifest(&manifest).unwrap();

        let commit = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "Test Author".to_string(),
            Some("Initial commit".to_string()),
            vec![FileChange {
                path: "test.txt".to_string(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(blob.hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: None,
            }],
        )
        .unwrap();

        repo.store_commit(&commit).unwrap();
        repo.store_commit(&commit).unwrap();

        let conn = repo.conn.lock().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM commit_files WHERE commit_hash = ?1",
                rusqlite::params![commit.hash.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    /// The server's squash commit, and the row older `oak merge` binaries
    /// stored for it: the server's hash over a placeholder author and the
    /// client's clock.
    fn squash_commit_and_placeholder_row() -> (Commit, Commit) {
        let server = Commit::with_timestamp(
            "main".to_string(),
            None,
            Some(Hash("e5".repeat(32))),
            Tree::empty_hash(),
            "zach".to_string(),
            Some("Land the feature".to_string()),
            Vec::new(),
            chrono::DateTime::parse_from_rfc3339("2026-10-22T02:14:31.185316+00:00")
                .unwrap()
                .with_timezone(&chrono::Utc),
        )
        .unwrap();
        let placeholder = Commit {
            author: "<remote>".to_string(),
            timestamp: server.timestamp + chrono::Duration::microseconds(153_983),
            ..server.clone()
        };
        (server, placeholder)
    }

    #[test]
    fn repair_commit_fields_rewrites_a_placeholder_row_to_the_verified_preimage() {
        let repo = SqliteRepository::in_memory().unwrap();
        let (server, placeholder) = squash_commit_and_placeholder_row();
        repo.store_commit(&placeholder).unwrap();
        // `store_commit` keeps the first row, so storing the verified commit
        // alone can't fix it.
        repo.store_commit(&server).unwrap();
        let err = repo
            .get_commit(&server.hash)
            .unwrap()
            .unwrap()
            .verify_fields()
            .unwrap_err();
        assert!(err.to_string().contains("author=\"<remote>\""), "{err}");

        assert!(repo.repair_commit_fields(&server).unwrap());
        let repaired = repo.get_commit(&server.hash).unwrap().unwrap();
        repaired.verify_fields().unwrap();
        assert_eq!(repaired.author, "zach");
        assert_eq!(repaired.timestamp, server.timestamp);

        // A row that already verifies is left alone.
        assert!(!repo.repair_commit_fields(&server).unwrap());
    }

    #[test]
    fn repair_commit_fields_refuses_unverified_input_and_edge_changes() {
        let repo = SqliteRepository::in_memory().unwrap();
        let (server, placeholder) = squash_commit_and_placeholder_row();
        repo.store_commit(&placeholder).unwrap();

        // The "repair" must itself reproduce the hash.
        assert!(repo.repair_commit_fields(&placeholder).is_err());

        // A verified commit with the same hash but different graph edges
        // cannot exist without a BLAKE3 collision, so fake one by
        // rewriting the stored row's parent instead.
        repo.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE commits SET merge_parent_hash = ?2 WHERE hash = ?1",
                rusqlite::params![server.hash.as_str(), "ab".repeat(32)],
            )
            .unwrap();
        let err = repo.repair_commit_fields(&server).unwrap_err();
        assert!(err.to_string().contains("refusing to repair"), "{err}");
        assert_eq!(
            repo.get_commit(&server.hash).unwrap().unwrap().author,
            "<remote>"
        );

        // Nothing stored under the hash: nothing to repair.
        let empty = SqliteRepository::in_memory().unwrap();
        assert!(!empty.repair_commit_fields(&server).unwrap());
    }

    #[test]
    fn test_branch_head() {
        let repo = SqliteRepository::in_memory().unwrap();

        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        assert!(repo.get_branch_head("main").unwrap().is_none());

        let blob = Blob::new(b"test".to_vec());
        repo.store_blob(&blob).unwrap();
        let manifest = Manifest::new(vec![ManifestEntry {
            path: "test.txt".to_string(),
            blob_hash: blob.hash.clone(),
            mode: FileMode::Regular,
        }]);
        repo.store_manifest(&manifest).unwrap();

        let commit = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "test".to_string(),
            Some("test commit".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();

        repo.set_branch_head("main", &commit.hash).unwrap();

        let retrieved = repo.get_branch_head("main").unwrap().unwrap();
        assert_eq!(retrieved, commit.hash);
    }

    #[test]
    fn test_list_branches() {
        let repo = SqliteRepository::in_memory().unwrap();

        let br1 = Branch::new("main".to_string(), None, None);
        let br2 = Branch::new(
            "feature".to_string(),
            Some("feature branch".to_string()),
            Some("main".to_string()),
        );
        repo.store_branch(&br1).unwrap();
        repo.store_branch(&br2).unwrap();

        let all = repo.list_branches().unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn legacy_sqlite_default_created_at_decodes_losslessly() {
        // fb-118: rows written through the column default `datetime('now')`
        // (space-separated UTC, no offset) used to abort every listing with
        // "premature end of input".
        let repo = SqliteRepository::in_memory().unwrap();
        repo.store_branch(&Branch::new("main".into(), None, None))
            .unwrap();
        repo.store_branch(&Branch::new("legacy".into(), None, Some("main".into())))
            .unwrap();
        repo.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE branches SET created_at = '2026-03-04 05:06:07' WHERE name = 'legacy'",
                [],
            )
            .unwrap();

        let legacy = repo.get_branch("legacy").unwrap().unwrap();
        assert_eq!(legacy.created_at.to_rfc3339(), "2026-03-04T05:06:07+00:00");
        assert_eq!(repo.list_branches().unwrap().len(), 2);
    }

    #[test]
    fn corrupt_created_at_is_isolated_to_its_row() {
        let repo = SqliteRepository::in_memory().unwrap();
        repo.store_branch(&Branch::new("main".into(), None, None))
            .unwrap();
        repo.store_branch(&Branch::new("broken".into(), None, Some("main".into())))
            .unwrap();
        repo.store_branch(&Branch::new("healthy".into(), None, Some("main".into())))
            .unwrap();
        repo.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE branches SET created_at = 'not-a-time' WHERE name = 'broken'",
                [],
            )
            .unwrap();

        let rows = repo.list_branches_isolated().unwrap();
        assert_eq!(rows.len(), 3);
        let unreadable: Vec<_> = rows.iter().filter_map(|row| row.as_ref().err()).collect();
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].name, "broken");
        assert_eq!(unreadable[0].column, "created_at");
        assert_eq!(unreadable[0].status, BranchStatus::Open);
        assert_eq!(unreadable[0].code(), crate::BRANCH_METADATA_UNREADABLE);

        // Point reads of other rows are unaffected; the bad row's own read
        // fails with a typed error naming the branch, not a parser dump.
        assert!(repo.get_branch("healthy").unwrap().is_some());
        let error = repo.get_branch("broken").unwrap_err().to_string();
        assert!(error.contains("branch_metadata_unreadable"), "{error}");
        assert!(error.contains("'broken'") && error.contains("created_at"));
        assert!(!error.contains("not-a-time") && !error.contains("premature"));
    }

    #[test]
    fn parse_stored_timestamp_accepts_rfc3339_and_sqlite_forms_only() {
        use crate::parse_stored_timestamp as parse;
        assert!(parse("2026-03-04T05:06:07.123456+00:00").is_some());
        assert!(parse("2026-03-04T05:06:07Z").is_some());
        assert_eq!(
            parse("2026-03-04 05:06:07.250").unwrap().to_rfc3339(),
            "2026-03-04T05:06:07.250+00:00"
        );
        assert!(parse("2026-03-04").is_none());
        assert!(parse("").is_none());
        assert!(parse("yesterday").is_none());
    }

    #[test]
    fn test_commits_for_branch() {
        let repo = SqliteRepository::in_memory().unwrap();

        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();

        let commit1 = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            Some("commit 1".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&commit1).unwrap();

        let commit2 = Commit::new(
            "main".to_string(),
            Some(commit1.hash.clone()),
            None,
            manifest.hash.clone(),
            "author".to_string(),
            Some("commit 2".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&commit2).unwrap();

        let commits = repo.get_commits_for_branch("main").unwrap();
        assert_eq!(commits.len(), 2);
    }

    #[test]
    fn test_count_commits_for_branch() {
        let repo = SqliteRepository::in_memory().unwrap();

        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();

        // A branch with no commits of its own (freshly seeded onto a parent)
        // counts zero — the unmerged-work baseline.
        assert_eq!(repo.count_commits_for_branch("feature").unwrap(), 0);

        // One commit on `main`, two authored on `feature`. The count is keyed
        // strictly off the `branch_name` column, so `feature` reports 2
        // regardless of `main`'s history — exactly the "commits not yet merged
        // into the parent" signal.
        let base = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&base).unwrap();

        let feat1 = Commit::new(
            "feature".to_string(),
            Some(base.hash.clone()),
            None,
            manifest.hash.clone(),
            "author".to_string(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&feat1).unwrap();

        let feat2 = Commit::new(
            "feature".to_string(),
            Some(feat1.hash.clone()),
            None,
            manifest.hash.clone(),
            "author".to_string(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&feat2).unwrap();

        assert_eq!(repo.count_commits_for_branch("feature").unwrap(), 2);
        assert_eq!(repo.count_commits_for_branch("main").unwrap(), 1);
        // Matches the materializing path it optimizes.
        assert_eq!(
            repo.count_commits_for_branch("feature").unwrap(),
            repo.get_commits_for_branch("feature").unwrap().len()
        );
    }

    #[test]
    fn test_merge_child_exists() {
        let repo = SqliteRepository::in_memory().unwrap();

        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();

        let feature = Commit::new(
            "feature".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&feature).unwrap();

        assert!(!repo.merge_child_exists(&feature.hash).unwrap());

        let main_merge = Commit::new(
            "main".to_string(),
            None,
            Some(feature.hash.clone()),
            manifest.hash.clone(),
            "author".to_string(),
            Some("merged feature".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&main_merge).unwrap();

        assert!(repo.merge_child_exists(&feature.hash).unwrap());
    }

    #[test]
    fn test_metadata() {
        let repo = SqliteRepository::in_memory().unwrap();

        assert!(repo.get_head().unwrap().is_none());

        let hash = Hash("a".repeat(64));
        repo.set_head(&hash).unwrap();

        let retrieved = repo.get_head().unwrap().unwrap();
        assert_eq!(retrieved, hash);
    }

    #[test]
    fn test_current_branch() {
        let repo = SqliteRepository::in_memory().unwrap();

        assert!(repo.get_current_branch_name().unwrap().is_none());

        repo.set_current_branch("main").unwrap();
        let name = repo.get_current_branch_name().unwrap().unwrap();
        assert_eq!(name, "main");
    }

    /// A repo that stored change captures opens, loses both tables, and keeps
    /// everything else.
    #[test]
    fn change_capture_tables_are_dropped_from_existing_repos() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("oak.db");
        drop(SqliteRepository::open(&path).unwrap());

        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("migrations/sqlite/0014_change_captures.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO change_sets VALUES ('c', 1, 'oak_v1_blake3', 'b', 'r', 'full', '[]',
                 '{}', '2026-11-01T00:00:00+00:00');
             INSERT INTO change_captures VALUES ('capture-1', 'c', 1, 'acme', 'web', NULL,
                 'main', NULL, '2026-11-01T00:00:00+00:00');
             INSERT INTO branches (name, parent_branch) VALUES ('kept', NULL);
             DELETE FROM migrations WHERE version = '0019_drop_change_captures';",
        )
        .unwrap();
        drop(conn);

        let repo = SqliteRepository::open(&path).unwrap();
        assert!(repo.get_branch("kept").unwrap().is_some());
        let conn = repo.conn.lock().unwrap();
        assert!(!table_exists(&conn, "change_captures").unwrap());
        assert!(!table_exists(&conn, "change_sets").unwrap());
    }

    /// A repo created before the foreign key was dropped keeps its tags, with
    /// every column intact, and leaves enforcement as the connection set it.
    #[test]
    fn tag_foreign_key_migration_preserves_existing_tags() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("oak.db");
        drop(SqliteRepository::open(&path).unwrap());

        // Put the database back to the schema before the migration.
        let conn = Connection::open(&path).unwrap();
        let commit = "cd".repeat(32);
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys=OFF;
             DROP TABLE tags;
             CREATE TABLE tags (
                 name TEXT PRIMARY KEY,
                 commit_hash TEXT NOT NULL,
                 created_at TEXT NOT NULL DEFAULT (datetime('now')),
                 title TEXT,
                 notes TEXT,
                 is_prerelease INTEGER NOT NULL DEFAULT 0,
                 finalized INTEGER NOT NULL DEFAULT 0,
                 published_at TEXT,
                 created_by TEXT NOT NULL DEFAULT '',
                 revision INTEGER NOT NULL DEFAULT 0,
                 synced INTEGER NOT NULL DEFAULT 0,
                 FOREIGN KEY (commit_hash) REFERENCES commits(hash)
             );
             INSERT INTO tags VALUES ('v1.0', '{commit}', '2026-11-01T00:00:00+00:00',
                 'Title', 'Notes', 1, 1, '2026-11-02T00:00:00+00:00', 'bot', 7, 1);
             DELETE FROM migrations WHERE version = '0018_drop_tags_commit_fk';"
        ))
        .unwrap();
        drop(conn);

        let repo = SqliteRepository::open(&path).unwrap();
        let conn = repo.conn.lock().unwrap();
        let row: (String, String, String, i64, i64, String, i64, i64) = conn
            .query_row(
                "SELECT commit_hash, title, notes, is_prerelease, finalized, created_by, \
                        revision, synced FROM tags WHERE name = 'v1.0'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            row,
            (
                commit,
                "Title".into(),
                "Notes".into(),
                1,
                1,
                "bot".into(),
                7,
                1
            )
        );

        let fks: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_foreign_key_list('tags')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fks, 0);
        let enforced: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(enforced, 1, "the migration must not change enforcement");
    }

    #[test]
    fn test_branch_description_update() {
        let repo = SqliteRepository::in_memory().unwrap();

        let br = Branch::new("main".to_string(), Some("old desc".to_string()), None);
        repo.store_branch(&br).unwrap();

        repo.update_branch_description("main", "new desc").unwrap();

        let updated = repo.get_branch("main").unwrap().unwrap();
        assert_eq!(updated.description, Some("new desc".to_string()));
    }

    #[test]
    fn legacy_description_requires_matching_baseline_before_remote_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("oak.db");
        {
            let repo = SqliteRepository::open(&path).unwrap();
            repo.store_branch(&Branch::new(
                "feature".into(),
                Some("legacy local".into()),
                None,
            ))
            .unwrap();
            // Fixture of the previous schema: no local/remote synchronization evidence.
            repo.conn
                .lock()
                .unwrap()
                .execute_batch(
                    "ALTER TABLE branches DROP COLUMN description_pending;
                 DELETE FROM migrations WHERE version = '0012_pending_branch_description';",
                )
                .unwrap();
        }
        let repo = SqliteRepository::open(&path).unwrap();
        assert!(repo.branch_description_pending("feature").unwrap());
        let mut remote = Branch::new("feature".into(), Some("remote changed".into()), None);
        repo.upsert_branch_metadata_at_generation(&remote, repo.description_generation().unwrap())
            .unwrap();
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("legacy local")
        );
        remote.description = Some("legacy local".into());
        repo.upsert_branch_metadata_at_generation(&remote, repo.description_generation().unwrap())
            .unwrap();
        assert!(!repo.branch_description_pending("feature").unwrap());
        remote.description = None;
        repo.upsert_branch_metadata_at_generation(&remote, repo.description_generation().unwrap())
            .unwrap();
        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().description,
            None
        );
    }

    #[test]
    fn pending_description_survives_rename_and_stale_publish_ack() {
        let repo = SqliteRepository::in_memory().unwrap();
        repo.store_branch(&Branch::new("feature".into(), None, None))
            .unwrap();
        repo.edit_branch_description("feature", "pending").unwrap();
        repo.rename_branch("feature", "renamed").unwrap();
        assert!(repo.branch_description_pending("renamed").unwrap());
        repo.edit_branch_description("renamed", "newer").unwrap();
        repo.acknowledge_branch_description(
            "renamed",
            Some("pending"),
            repo.description_publication_generation().unwrap(),
        )
        .unwrap();
        assert!(repo.branch_description_pending("renamed").unwrap());
        repo.acknowledge_branch_description(
            "renamed",
            Some("newer"),
            repo.description_publication_generation().unwrap(),
        )
        .unwrap();
        assert!(!repo.branch_description_pending("renamed").unwrap());
    }

    #[test]
    fn description_fetch_fence_covers_aba_new_rows_and_overlapping_refreshes() {
        let repo = SqliteRepository::in_memory().unwrap();
        let mut remote = Branch::new("feature".into(), Some("A".into()), None);
        repo.store_branch(&remote).unwrap();
        let before = repo.description_generation().unwrap();
        repo.edit_branch_description("feature", "B").unwrap();
        repo.edit_branch_description("feature", "A").unwrap();
        // Matching text from an older fetch cannot acknowledge an ABA edit.
        assert!(!repo
            .reconcile_pulled_branch_metadata(&remote, before)
            .unwrap());
        assert!(repo.branch_description_pending("feature").unwrap());
        repo.acknowledge_branch_description("feature", Some("A"), Some(before))
            .unwrap();
        assert!(
            repo.branch_description_pending("feature").unwrap(),
            "old successful POST cannot acknowledge an ABA edit"
        );
        repo.acknowledge_branch_description(
            "feature",
            Some("A"),
            repo.description_publication_generation().unwrap(),
        )
        .unwrap();
        remote.description = Some("stale remote".into());
        assert!(!repo
            .reconcile_pulled_branch_metadata(&remote, before)
            .unwrap());
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("A")
        );
        let fresh = repo.description_generation().unwrap();
        assert!(repo
            .reconcile_pulled_branch_metadata(&remote, fresh)
            .unwrap());
        remote.description = Some("overlapping old response".into());
        assert!(!repo
            .upsert_branch_metadata_at_generation(&remote, fresh)
            .unwrap());
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("stale remote")
        );

        let before_creation = repo.description_generation().unwrap();
        let mut new_branch = Branch::new("new".into(), Some("locally created".into()), None);
        repo.store_branch(&new_branch).unwrap();
        new_branch.description = Some("older remote response".into());
        assert!(!repo
            .upsert_branch_metadata_at_generation(&new_branch, before_creation)
            .unwrap());
        assert_eq!(
            repo.get_branch("new")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("locally created")
        );

        // A sibling edit does not unnecessarily block this branch's refresh.
        let before_sibling = repo.description_generation().unwrap();
        repo.edit_branch_description("new", "sibling update")
            .unwrap();
        assert!(repo
            .reconcile_pulled_branch_metadata(&remote, before_sibling)
            .unwrap());
    }

    #[test]
    fn test_get_commits_since_edge_cases() {
        let repo = SqliteRepository::in_memory().unwrap();

        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();

        // No commits - get_commits_since should return empty
        let commits = repo.get_commits_since("main", None).unwrap();
        assert!(commits.is_empty());

        // With a non-existent since hash and no commits — returns empty (no commits on branch)
        let commits = repo
            .get_commits_since("main", Some(&Hash("nonexistent".to_string())))
            .unwrap();
        assert!(commits.is_empty());
    }

    #[test]
    fn test_get_commits_since_cross_branch_hash_returns_all() {
        // When since_hash belongs to a different branch (not found in this
        // branch's commits), get_commits_since should return ALL commits
        // for this branch, since they are all new from the caller's view.
        let repo = SqliteRepository::in_memory().unwrap();
        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();
        repo.store_branch(&Branch::new("default".to_string(), None, None))
            .unwrap();
        repo.store_branch(&Branch::new(
            "update".to_string(),
            None,
            Some("default".to_string()),
        ))
        .unwrap();

        // Commit on "default"
        let c_default = Commit::new(
            "default".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("default commit".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&c_default).unwrap();

        // Commits on "update"
        let c_update1 = Commit::new(
            "update".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("update commit 1".to_string()),
            vec![],
        )
        .unwrap();
        let c_update2 = Commit::new(
            "update".to_string(),
            Some(c_update1.hash.clone()),
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("update commit 2".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&c_update1).unwrap();
        repo.store_commit(&c_update2).unwrap();

        // get_commits_since("update", default_branch_head) should return
        // ALL "update" commits since the hash doesn't belong to "update"
        let since = repo
            .get_commits_since("update", Some(&c_default.hash))
            .unwrap();
        assert_eq!(
            since.len(),
            2,
            "should return all update commits when since_hash is from another branch"
        );
        assert_eq!(since[0].message, Some("update commit 1".to_string()));
        assert_eq!(since[1].message, Some("update commit 2".to_string()));
    }

    // ============================================================
    // Blob edge cases
    // ============================================================

    #[test]
    fn test_has_blob() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_str("test content");

        assert!(!repo.has_blob(&blob.hash).unwrap());
        repo.store_blob(&blob).unwrap();
        assert!(repo.has_blob(&blob.hash).unwrap());
    }

    #[test]
    fn test_get_nonexistent_blob() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_blob(&Hash("nonexistent".to_string())).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_store_blob_idempotent() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_str("same content");

        repo.store_blob(&blob).unwrap();
        repo.store_blob(&blob).unwrap(); // Should not error (INSERT OR IGNORE)

        let retrieved = repo.get_blob(&blob.hash).unwrap().unwrap();
        assert_eq!(retrieved.content, blob.content);
    }

    #[test]
    fn test_blob_empty_content() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::new(Vec::new());

        repo.store_blob(&blob).unwrap();
        let retrieved = repo.get_blob(&blob.hash).unwrap().unwrap();
        assert!(retrieved.content.is_empty());
        assert_eq!(retrieved.size, 0);
    }

    #[test]
    fn test_put_blob_sources_matches_put_blob() {
        let repo = SqliteRepository::in_memory().unwrap();
        let contents: Vec<Vec<u8>> = vec![
            b"alpha".to_vec(),
            Vec::new(),
            b"alpha".to_vec(), // duplicate within one batch
            vec![0u8; 64 * 1024],
        ];

        let hashes = repo
            .put_blob_sources(
                contents
                    .iter()
                    .cloned()
                    .map(BlobSource::from_content)
                    .collect(),
            )
            .unwrap();
        assert_eq!(hashes.len(), contents.len());
        for (content, hash) in contents.iter().zip(&hashes) {
            // Same canonical hash as the one-at-a-time path...
            assert_eq!(hash, &repo.put_blob(content.clone()).unwrap());
            // ...and the content round-trips.
            let retrieved = repo.get_blob(hash).unwrap().unwrap();
            assert_eq!(&retrieved.content, content);
        }
        assert_eq!(hashes[0], hashes[2]);

        assert!(repo.put_blob_sources(Vec::new()).unwrap().is_empty());

        // The deferred-source entry point yields the same canonical hashes,
        // in input order, with or without size hints.
        let sources: Vec<BlobSource> = contents
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, c)| {
                let hint = if i % 2 == 0 {
                    Some(c.len() as u64)
                } else {
                    None
                };
                BlobSource::new(hint, move || Ok(c))
            })
            .collect();
        assert_eq!(repo.put_blob_sources(sources).unwrap(), hashes);
        assert!(repo.put_blob_sources(Vec::new()).unwrap().is_empty());
        // Single-source fast path (autocommit, no transaction) agrees too.
        let single = vec![BlobSource::new(None, || Ok(b"alpha".to_vec()))];
        assert_eq!(
            repo.put_blob_sources(single).unwrap(),
            vec![hashes[0].clone()]
        );
    }

    /// Large files that can't be read fail the batch. One used to keep its
    /// share of the memory budget, and the files waiting for that share
    /// waited forever.
    #[test]
    fn a_batch_with_unreadable_large_files_fails_instead_of_hanging() {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let repo = SqliteRepository::in_memory().unwrap();
            for _ in 0..20 {
                let source = || {
                    BlobSource::from_reader(BLOB_BATCH_BUDGET_BYTES as u64, || {
                        // Long enough that other workers are waiting by now.
                        std::hint::black_box(hash_bytes(&vec![0; 1 << 20]));
                        Err(std::io::Error::other("the file went away").into())
                    })
                };
                let result = repo.put_blob_sources((0..32).map(|_| source()).collect());
                let _ = done.send(result.map_err(|e| e.to_string()));
            }
        });
        for _ in 0..20 {
            let result = finished
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the batch hangs");
            assert!(result.unwrap_err().contains("went away"));
        }
    }

    /// A read that fails midway through a large file is an error, and what
    /// was read so far is not taken for the file.
    #[test]
    fn a_large_file_that_stops_midway_is_not_stored() {
        struct Stops(usize);
        impl std::io::Read for Stops {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::Error::other("the disk went away"));
                }
                // Short reads, as from a network drive.
                let n = buf.len().min(self.0).min(70_001);
                for (i, byte) in buf[..n].iter_mut().enumerate() {
                    *byte = ((self.0 - i) * 31 % 251) as u8;
                }
                self.0 -= n;
                Ok(n)
            }
        }
        let repo = SqliteRepository::in_memory().unwrap();
        let threshold = crate::LARGE_FILE_THRESHOLD as usize;
        for len in [100, threshold, threshold * 3] {
            let error = repo.put_blob_reader(&mut Stops(len)).unwrap_err();
            assert!(error.to_string().contains("disk went away"), "{error}");
            let conn = repo.conn.lock().unwrap();
            for table in ["blobs", "blob_chunks"] {
                let rows: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(rows, 0, "{table} after {len} bytes");
            }
        }
        // The next try, with the same bytes and then an end, reads back.
        let mut whole = Vec::new();
        let len = threshold * 3;
        std::io::Read::read_to_end(
            &mut std::io::Read::take(Stops(len + 1), len as u64),
            &mut whole,
        )
        .unwrap();
        let mut source = std::io::Read::take(Stops(len + 1), len as u64);
        let hash = repo.put_blob_reader(&mut source).unwrap();
        assert_eq!(hash, hash_bytes(&whole));
        assert!(repo.get_blob(&hash).unwrap().unwrap().content == whole);
    }

    #[test]
    fn test_blob_binary_content() {
        let repo = SqliteRepository::in_memory().unwrap();
        let binary_data: Vec<u8> = (0..=255).collect();
        let blob = Blob::new(binary_data.clone());

        repo.store_blob(&blob).unwrap();
        let retrieved = repo.get_blob(&blob.hash).unwrap().unwrap();
        assert_eq!(retrieved.content, binary_data);
    }

    // ============================================================
    // Manifest edge cases
    // ============================================================

    #[test]
    fn test_get_nonexistent_manifest() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_manifest(&Hash("nonexistent".to_string())).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_manifest_with_multiple_entries() {
        let repo = SqliteRepository::in_memory().unwrap();

        let blob1 = Blob::from_str("content1");
        let blob2 = Blob::from_str("content2");
        repo.store_blob(&blob1).unwrap();
        repo.store_blob(&blob2).unwrap();

        let manifest = Manifest::new(vec![
            ManifestEntry {
                path: "src/main.rs".to_string(),
                blob_hash: blob1.hash.clone(),
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "scripts/build.sh".to_string(),
                blob_hash: blob2.hash.clone(),
                mode: FileMode::Executable,
            },
        ]);

        repo.store_manifest(&manifest).unwrap();
        let retrieved = repo.get_manifest(&manifest.hash).unwrap().unwrap();

        assert_eq!(retrieved.entries.len(), 2);
        let paths: Vec<&str> = retrieved.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"scripts/build.sh"));

        // Check modes are preserved
        let exec_entry = retrieved
            .entries
            .iter()
            .find(|e| e.path == "scripts/build.sh")
            .unwrap();
        assert_eq!(exec_entry.mode, FileMode::Executable);
    }

    #[test]
    fn test_store_manifest_idempotent() {
        let repo = SqliteRepository::in_memory().unwrap();
        let entry = |path: &str| ManifestEntry {
            path: path.to_string(),
            blob_hash: hash_bytes(path.as_bytes()),
            mode: FileMode::Regular,
        };
        let manifest = Manifest::new(vec![entry("a.txt"), entry("dir/b.txt")]);

        repo.store_manifest(&manifest).unwrap();
        repo.store_manifest(&manifest).unwrap();
        let stored = repo.get_manifest(&manifest.hash).unwrap().unwrap();
        assert_eq!(Manifest::new(stored.entries).hash, manifest.hash);
    }

    // ============================================================
    // Branch edge cases
    // ============================================================

    #[test]
    fn test_get_nonexistent_branch() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_branch("nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_branch_status_update() {
        let repo = SqliteRepository::in_memory().unwrap();
        let br = Branch::new("feature".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().status,
            BranchStatus::Open
        );

        repo.update_branch_status("feature", BranchStatus::Closed)
            .unwrap();
        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().status,
            BranchStatus::Closed
        );

        repo.update_branch_status("feature", BranchStatus::Open)
            .unwrap();
        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().status,
            BranchStatus::Open
        );
    }

    #[test]
    fn test_branch_with_parent() {
        let repo = SqliteRepository::in_memory().unwrap();

        let main = Branch::new("main".to_string(), None, None);
        let feature = Branch::new(
            "feature".to_string(),
            Some("my feature".to_string()),
            Some("main".to_string()),
        );
        repo.store_branch(&main).unwrap();
        repo.store_branch(&feature).unwrap();

        let retrieved = repo.get_branch("feature").unwrap().unwrap();
        assert_eq!(retrieved.parent_branch, Some("main".to_string()));
        assert_eq!(retrieved.description, Some("my feature".to_string()));
    }

    #[test]
    fn test_get_branch_head_nonexistent() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_branch_head("nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_rename_branch_rejects_orphan_target_head() {
        let repo = SqliteRepository::in_memory().unwrap();
        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();

        repo.store_branch(&Branch::new("old".to_string(), None, None))
            .unwrap();

        let old_commit = Commit::new(
            "old".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            Some("old".to_string()),
            vec![],
        )
        .unwrap();
        let target_commit = Commit::new(
            "target".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            Some("target".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&old_commit).unwrap();
        repo.store_commit(&target_commit).unwrap();
        repo.set_branch_head("old", &old_commit.hash).unwrap();
        repo.set_branch_head("target", &target_commit.hash).unwrap();

        let err = repo.rename_branch("old", "target").unwrap_err();
        assert!(
            matches!(err, OakError::BranchAlreadyExists(ref name) if name == "target"),
            "expected BranchAlreadyExists, got {err:?}"
        );
        assert_eq!(
            repo.get_branch_head("old").unwrap(),
            Some(old_commit.hash.clone())
        );
        assert_eq!(
            repo.get_branch_head("target").unwrap(),
            Some(target_commit.hash.clone())
        );
    }

    // ============================================================
    // Commit edge cases
    // ============================================================

    #[test]
    fn test_has_commit() {
        let repo = SqliteRepository::in_memory().unwrap();
        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();
        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        let commit = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            Some("test".to_string()),
            vec![],
        )
        .unwrap();

        assert!(!repo.has_commit(&commit.hash).unwrap());
        repo.store_commit(&commit).unwrap();
        assert!(repo.has_commit(&commit.hash).unwrap());
    }

    #[test]
    fn test_get_nonexistent_commit() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_commit(&Hash("nonexistent".to_string())).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_get_commits_since_with_valid_hash() {
        let repo = SqliteRepository::in_memory().unwrap();
        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();
        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        let c1 = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("c1".to_string()),
            vec![],
        )
        .unwrap();
        let c2 = Commit::new(
            "main".to_string(),
            Some(c1.hash.clone()),
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("c2".to_string()),
            vec![],
        )
        .unwrap();
        let c3 = Commit::new(
            "main".to_string(),
            Some(c2.hash.clone()),
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("c3".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&c1).unwrap();
        repo.store_commit(&c2).unwrap();
        repo.store_commit(&c3).unwrap();

        // Get commits since c1 should return c2 and c3
        let since = repo.get_commits_since("main", Some(&c1.hash)).unwrap();
        assert_eq!(since.len(), 2);
        assert_eq!(since[0].message, Some("c2".to_string()));
        assert_eq!(since[1].message, Some("c3".to_string()));

        // Get commits since c2 should return only c3
        let since = repo.get_commits_since("main", Some(&c2.hash)).unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].message, Some("c3".to_string()));

        // Get commits since c3 should return empty
        let since = repo.get_commits_since("main", Some(&c3.hash)).unwrap();
        assert!(since.is_empty());
    }

    #[test]
    fn test_get_all_commits() {
        let repo = SqliteRepository::in_memory().unwrap();
        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();
        repo.store_branch(&Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();

        let c1 = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("main commit".to_string()),
            vec![],
        )
        .unwrap();
        let c2 = Commit::new(
            "feature".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "a".to_string(),
            Some("feature commit".to_string()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&c1).unwrap();
        repo.store_commit(&c2).unwrap();

        let all = repo.get_all_commits().unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_commit_with_file_changes() {
        let repo = SqliteRepository::in_memory().unwrap();
        let manifest = Manifest::empty();
        repo.store_manifest(&manifest).unwrap();
        let br = Branch::new("main".to_string(), None, None);
        repo.store_branch(&br).unwrap();

        let blob_hash = Hash("abc123".repeat(11)[..64].to_string());
        let commit = Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "author".to_string(),
            Some("with changes".to_string()),
            vec![
                FileChange {
                    path: "added.txt".to_string(),
                    change_type: ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(blob_hash.clone()),
                    old_path: None,
                    old_mode: None,
                    new_mode: None,
                },
                FileChange {
                    path: "modified.txt".to_string(),
                    change_type: ChangeType::Modified,
                    old_blob_hash: Some(blob_hash.clone()),
                    new_blob_hash: Some(blob_hash.clone()),
                    old_path: None,
                    old_mode: None,
                    new_mode: None,
                },
                FileChange {
                    path: "deleted.txt".to_string(),
                    change_type: ChangeType::Deleted,
                    old_blob_hash: Some(blob_hash.clone()),
                    new_blob_hash: None,
                    old_path: None,
                    old_mode: None,
                    new_mode: None,
                },
            ],
        )
        .unwrap();

        repo.store_commit(&commit).unwrap();
        let retrieved = repo.get_commit(&commit.hash).unwrap().unwrap();

        assert_eq!(retrieved.files.len(), 3);
        assert!(retrieved
            .files
            .iter()
            .any(|f| f.path == "added.txt" && f.change_type == ChangeType::Added));
        assert!(retrieved
            .files
            .iter()
            .any(|f| f.path == "modified.txt" && f.change_type == ChangeType::Modified));
        assert!(retrieved
            .files
            .iter()
            .any(|f| f.path == "deleted.txt" && f.change_type == ChangeType::Deleted));
    }

    // ============================================================
    // Chunk operations
    // ============================================================

    #[test]
    fn test_chunk_roundtrip() {
        let repo = SqliteRepository::in_memory().unwrap();
        let data = b"chunk content here";
        let hash = hash_bytes(data);

        assert!(!repo.has_chunk(&hash).unwrap());
        repo.store_chunk(&hash, data).unwrap();
        assert!(repo.has_chunk(&hash).unwrap());

        let retrieved = repo.get_chunk(&hash).unwrap().unwrap();
        assert_eq!(retrieved, data);
    }

    #[test]
    fn stored_blob_reader_streams_raw_and_compressed_rows() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let repo = SqliteRepository::open(&dir.path().join("oak.db")).unwrap();
        let mut state = 0x9E37_79B9u32;
        let incompressible: Vec<u8> = (0..3 * 1024 * 1024 + 17)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xFF) as u8
            })
            .collect();
        let compressible = b"oak stored blob reader\n".repeat(200_000);
        for content in [incompressible, compressible, Vec::new()] {
            let hash = repo.put_blob(content.clone()).unwrap();
            let (size, mut reader) = repo.stored_blob_reader(&hash).unwrap().unwrap();
            assert_eq!(size, content.len() as u64);
            let mut read = Vec::new();
            reader.read_to_end(&mut read).unwrap();
            assert!(read == content, "streamed bytes differ for {hash}");
            // Other repository calls interleave with an open reader.
            let (_, mut interleaved) = repo.stored_blob_reader(&hash).unwrap().unwrap();
            let mut first = [0u8; 7];
            let got = interleaved.read(&mut first).unwrap();
            assert_eq!(repo.get_blob_size(&hash).unwrap(), Some(size));
            assert_eq!(&first[..got], &content[..got]);
        }
        assert!(repo
            .stored_blob_reader(&crate::hash_bytes(b"absent"))
            .unwrap()
            .is_none());
    }

    /// A large file with a lost or damaged piece is an error, never a shorter
    /// or emptier file: what is read is what a checkout writes.
    #[test]
    fn a_large_file_with_a_damaged_piece_is_refused_not_cut_short() {
        let repo = SqliteRepository::in_memory().unwrap();
        let mut content = vec![0u8; crate::LARGE_FILE_THRESHOLD as usize + 1];
        blake3::Hasher::new().finalize_xof().fill(&mut content);
        let hash = repo.put_blob(content.clone()).unwrap();
        let chunks = repo.get_blob_chunks(&hash).unwrap().unwrap();
        assert!(chunks.len() > 2);
        let last = &chunks[chunks.len() - 1].hash;
        for damage in [
            format!("DELETE FROM chunks WHERE hash = '{last}'"),
            format!("UPDATE chunks SET content = X'00', codec = 0 WHERE hash = '{last}'"),
            format!("DELETE FROM blob_chunks WHERE chunk_hash = '{last}'"),
            "DELETE FROM blob_chunks".to_string(),
        ] {
            let run = |sql: &str| {
                let conn = repo.conn.lock().unwrap();
                conn.execute_batch(sql).unwrap();
            };
            run(&format!(
                "PRAGMA foreign_keys = OFF; SAVEPOINT whole; {damage}"
            ));
            assert!(repo.get_blob(&hash).is_err(), "{damage}");
            let read = repo.blob_reader(&hash).and_then(|reader| {
                let (_, mut reader) = reader.unwrap();
                Ok(std::io::copy(&mut reader, &mut std::io::sink())?)
            });
            assert!(read.is_err(), "{damage}");
            run("ROLLBACK TO whole; RELEASE whole");
        }
        assert!(repo.get_blob(&hash).unwrap().unwrap().content == content);

        // Nor is one recorded from pieces that leave a gap, don't add up, or
        // aren't here.
        let other = hash_bytes(b"another file");
        let size = content.len() as u64;
        let mut absent = chunks.clone();
        absent[1].hash = hash_bytes(b"never stored");
        for (size, chunks) in [
            (size, &chunks[1..]),
            (size, &chunks[..chunks.len() - 1]),
            (size + 1, &chunks[..]),
            (size, &absent[..]),
        ] {
            assert!(repo.store_chunked_blob(&other, size, chunks).is_err());
            assert!(!repo.has_blob(&other).unwrap());
        }
    }

    /// A commit stopped at any of its writes leaves the branch, the head and
    /// the history as they were.
    #[test]
    fn a_commit_that_stops_partway_changes_nothing() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = repo.put_blob(b"one".to_vec()).unwrap();
        let commit = |path: &str, parent: Option<Hash>| {
            repo.put_commit_and_advance_refs(
                "main".to_string(),
                parent,
                None,
                vec![ManifestEntry {
                    path: path.to_string(),
                    blob_hash: blob.clone(),
                    mode: FileMode::Regular,
                }],
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: path.to_string(),
                    change_type: ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(blob.clone()),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(FileMode::Regular),
                }],
            )
        };
        let first = commit("a", None).unwrap();
        let run = |sql: &str| repo.conn.lock().unwrap().execute_batch(sql).unwrap();
        let state = || {
            let conn = repo.conn.lock().unwrap();
            ["trees", "commits", "commit_files"].map(|table| {
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
            })
        };
        let before = state();
        for table in [
            "trees",
            "commits",
            "commit_files",
            "branch_heads",
            "metadata",
        ] {
            run(&format!(
                "CREATE TEMP TRIGGER stop BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END"
            ));
            let error = commit("b/c", Some(first.clone())).unwrap_err();
            assert!(error.to_string().contains("disk full"), "{table}: {error}");
            run("DROP TRIGGER stop");
            assert_eq!(state(), before, "{table}");
            assert_eq!(repo.get_branch_head("main").unwrap(), Some(first.clone()));
            let head = repo.get_metadata(MetadataKey::Head).unwrap();
            assert_eq!(head.as_deref(), Some(first.as_str()), "{table}");
        }
        let second = commit("b/c", Some(first)).unwrap();
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(second));
    }

    #[test]
    fn test_store_chunk_rejects_hash_mismatch() {
        let repo = SqliteRepository::in_memory().unwrap();
        let claimed = hash_bytes(b"expected");

        let err = repo.store_chunk(&claimed, b"different").unwrap_err();
        assert!(
            matches!(err, OakError::InvalidHash(_)),
            "expected invalid hash error, got {err:?}"
        );
        assert!(!repo.has_chunk(&claimed).unwrap());
    }

    #[test]
    fn test_get_nonexistent_chunk() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_chunk(&Hash("nonexistent".to_string())).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_blob_chunks_mapping() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob_hash = Hash("blobhash".repeat(8)[..64].to_string());
        let chunk1_data = b"chunk1data";
        let chunk2_data = b"chunk2data";
        let chunk1_hash = hash_bytes(chunk1_data);
        let chunk2_hash = hash_bytes(chunk2_data);

        // Store the actual chunks first (FK constraint)
        repo.store_chunk(&chunk1_hash, chunk1_data).unwrap();
        repo.store_chunk(&chunk2_hash, chunk2_data).unwrap();

        let chunks = vec![
            ChunkInfo {
                hash: chunk1_hash,
                offset: 0,
                length: 1024,
            },
            ChunkInfo {
                hash: chunk2_hash,
                offset: 1024,
                length: 512,
            },
        ];

        // No mapping initially
        assert!(repo.get_blob_chunks(&blob_hash).unwrap().is_none());

        repo.store_blob_chunks(&blob_hash, &chunks).unwrap();

        let retrieved = repo.get_blob_chunks(&blob_hash).unwrap().unwrap();
        assert_eq!(retrieved.len(), 2);
        assert_eq!(retrieved[0].offset, 0);
        assert_eq!(retrieved[0].length, 1024);
        assert_eq!(retrieved[1].offset, 1024);
        assert_eq!(retrieved[1].length, 512);
    }

    // ============================================================
    // Metadata edge cases
    // ============================================================

    #[test]
    fn test_metadata_overwrite() {
        let repo = SqliteRepository::in_memory().unwrap();

        repo.set_metadata(MetadataKey::RemoteUrl, "http://old.example.com")
            .unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, "http://new.example.com")
            .unwrap();

        let val = repo.get_metadata(MetadataKey::RemoteUrl).unwrap().unwrap();
        assert_eq!(val, "http://new.example.com");
    }

    #[test]
    fn test_metadata_nonexistent_key() {
        let repo = SqliteRepository::in_memory().unwrap();
        let result = repo.get_metadata(MetadataKey::ApiKey).unwrap();
        assert!(result.is_none());
    }

    // ============================================================
    // BulkImporter
    // ============================================================

    #[test]
    fn test_bulk_importer_roundtrip() {
        // Importer needs a file-backed connection — in-memory rejects.
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("oak.db");
        let repo = SqliteRepository::open(&db_path).unwrap();
        let branch = Branch::new("main".to_string(), None, None);
        repo.store_branch(&branch).unwrap();

        let mut importer = repo.bulk_importer(2).unwrap();
        // Two commits, each with the same single-file manifest. Forces the
        // tree cache to short-circuit the second commit's subtree inserts.
        let blob = PreparedBlob::new(b"hello".to_vec(), true).unwrap();
        importer.put_prepared_blob(&blob).unwrap();
        let blob_hash = blob.hash;
        let entries = vec![ManifestEntry {
            path: "a.txt".to_string(),
            blob_hash: blob_hash.clone(),
            mode: FileMode::Regular,
        }];
        let manifest_hash = importer.put_tree(entries.clone()).unwrap();

        let ts = chrono::DateTime::from_timestamp(1_000_000, 0).unwrap();
        let c1 = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            manifest_hash.clone(),
            "tester <t@example.com>".to_string(),
            None,
            vec![FileChange {
                path: "a.txt".to_string(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(blob_hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: None,
            }],
            ts,
        )
        .unwrap();
        importer.store_commit(&c1).unwrap();
        importer.store_commit(&c1).unwrap();
        // Re-using the same entries on commit 2 exercises the in-memory
        // tree cache: build_tree returns the same subtree hashes, which the
        // importer should recognize without re-inserting.
        let manifest_hash2 = importer.put_tree(entries).unwrap();
        assert_eq!(manifest_hash, manifest_hash2);
        let c2 = Commit::with_timestamp(
            "main".to_string(),
            Some(c1.hash.clone()),
            None,
            manifest_hash2,
            "tester <t@example.com>".to_string(),
            None,
            Vec::new(),
            ts,
        )
        .unwrap();
        importer.store_commit(&c2).unwrap();
        importer.finish().unwrap();

        // Both commits durable, blob readable through the normal repo.
        assert!(repo.has_commit(&c1.hash).unwrap());
        assert!(repo.has_commit(&c2.hash).unwrap());
        assert!(repo.has_blob(&blob_hash).unwrap());
        let manifest = repo.get_manifest(&manifest_hash).unwrap().unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].path, "a.txt");
        let commit_file_count: i64 = repo
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM commit_files WHERE commit_hash = ?1",
                rusqlite::params![c1.hash.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(commit_file_count, 1);
    }

    /// A batch whose first write stores a tree waits for another connection's
    /// write lock like any other write, rather than failing at once with
    /// "database is locked" (as `oak import` did while its uploader wrote).
    #[test]
    fn test_bulk_importer_tree_waits_for_another_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("oak.db");
        let repo = SqliteRepository::open(&db_path).unwrap();
        let mut importer = repo.bulk_importer(100).unwrap();
        // A fresh, empty batch, as between two import windows.
        importer.flush().unwrap();

        let (locked, is_locked) = std::sync::mpsc::channel();
        let path = db_path.clone();
        let writer = std::thread::spawn(move || {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            conn.execute_batch("COMMIT;").unwrap();
        });
        is_locked.recv().unwrap();

        let entries = vec![ManifestEntry {
            path: "a.txt".to_string(),
            blob_hash: Blob::new(b"a".to_vec()).hash,
            mode: FileMode::Regular,
        }];
        let tree = importer
            .put_tree(entries)
            .expect("the batch waits for the other writer");
        writer.join().unwrap();
        importer.finish().unwrap();
        assert!(repo.get_manifest(&tree).unwrap().is_some());
    }

    thread_local! {
        /// The other process of [`while_another_process_writes`], and how
        /// often its lock was waited for.
        static WRITER: std::cell::RefCell<(Option<Connection>, u32)> =
            const { std::cell::RefCell::new((None, 0)) };
    }

    /// Run `write` while another connection holds the write lock, which it
    /// gives up only once `write` waits for it. SQLite asks the busy handler
    /// exactly when a connection may wait, so there is no timing here: a
    /// write that can't wait fails.
    fn while_another_process_writes<T>(
        repo: &SqliteRepository,
        write: impl FnOnce() -> Result<T>,
    ) -> T {
        let other = Connection::open(repo.database_path().unwrap()).unwrap();
        other
            .execute_batch(
                "BEGIN IMMEDIATE;
                 INSERT OR REPLACE INTO metadata (key, value) VALUES ('other', 'x');",
            )
            .unwrap();
        WRITER.with(|writer| *writer.borrow_mut() = (Some(other), 0));
        repo.conn
            .lock()
            .unwrap()
            .busy_handler(Some(|_| {
                WRITER.with(|writer| {
                    let mut writer = writer.borrow_mut();
                    writer.1 += 1;
                    if let Some(other) = writer.0.take() {
                        other.execute_batch("COMMIT;").unwrap();
                    }
                });
                true
            }))
            .unwrap();
        let value = write().expect("waits for the other process");
        let (_, waits) = WRITER.with(|writer| writer.take());
        assert_eq!(waits, 1, "the other process really was in the way");
        value
    }

    /// Writes that look something up first wait for another process's write
    /// like any other, instead of failing at once with "database is locked"
    /// (as `oak commit` did beside `oak desc`).
    #[test]
    fn writes_that_read_first_wait_for_another_process() {
        let temp = tempfile::tempdir().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let entry = |content: &str| ManifestEntry {
            path: "a.txt".to_string(),
            blob_hash: crate::hash_string(content),
            mode: FileMode::Regular,
        };

        while_another_process_writes(&repo, || repo.put_tree(vec![entry("0")]));
        let commit = while_another_process_writes(&repo, || {
            repo.put_commit_and_advance_refs(
                "work".to_string(),
                None,
                None,
                vec![entry("a")],
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
        });
        assert_eq!(repo.get_branch_head("work").unwrap(), Some(commit));

        let edited = crate::build_tree(&[entry("b")]).unwrap();
        let commit = while_another_process_writes(&repo, || {
            repo.put_tree_commit_and_advance_refs(
                "work".to_string(),
                None,
                None,
                edited.root_hash.clone(),
                &edited.trees,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
        });
        assert_eq!(repo.get_head().unwrap(), Some(commit.clone()));

        repo.store_branch(&Branch::new("work".to_string(), None, None))
            .unwrap();
        while_another_process_writes(&repo, || repo.rename_branch("work", "renamed"));
        assert_eq!(repo.get_branch_head("renamed").unwrap(), Some(commit));

        // An ingest looks up what it has before it stores the rest.
        let chunk = hash_bytes(b"chunk");
        while_another_process_writes(&repo, || {
            repo.bulk_begin()?;
            assert!(!repo.has_chunk(&chunk)?);
            repo.store_chunk(&chunk, b"chunk")?;
            repo.bulk_commit()
        });
        assert!(repo.has_chunk(&chunk).unwrap());
    }

    #[test]
    fn a_paused_bulk_batch_lets_others_write_and_ends_durable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("oak.db");
        let repo = SqliteRepository::open(&path).unwrap();
        let other = SqliteRepository::open(&path).unwrap();
        let (first, second) = (hash_bytes(b"first"), hash_bytes(b"second"));
        let synchronous = || -> i64 {
            let conn = repo.conn.lock().unwrap();
            conn.query_row("PRAGMA synchronous", [], |row| row.get(0))
                .unwrap()
        };

        repo.bulk_begin().unwrap();
        repo.store_chunk(&first, b"first").unwrap();
        repo.bulk_pause().unwrap();
        other.set_metadata(MetadataKey::RepoOwner, "acme").unwrap();
        repo.bulk_resume().unwrap();
        assert!(!repo.has_chunk(&second).unwrap());
        repo.store_chunk(&second, b"second").unwrap();
        repo.bulk_commit().unwrap();
        assert!(other.has_chunk(&first).unwrap() && other.has_chunk(&second).unwrap());

        // Given up while paused: nothing to roll back, but the relaxed
        // durability must not outlive the ingest.
        repo.bulk_begin().unwrap();
        repo.bulk_pause().unwrap();
        repo.bulk_rollback();
        assert_eq!(synchronous(), 2);
    }

    /// The write lock isn't held while the rest of a large batch is read: the
    /// second file's read finds the first already committed, and can write.
    #[test]
    fn a_large_blob_batch_lets_others_write_between_inserts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("oak.db");
        let repo = SqliteRepository::open(&path).unwrap();
        let other = SqliteRepository::open(&path).unwrap();
        // Incompressible, so it is an insert batch of its own.
        let mut large = Vec::with_capacity(BLOB_INSERT_BATCH_BYTES + 32);
        let mut block = *blake3::hash(b"seed").as_bytes();
        while large.len() < BLOB_INSERT_BATCH_BYTES {
            large.extend_from_slice(&block);
            block = *blake3::hash(&block).as_bytes();
        }
        let large_hash = hash_bytes(&large);
        let expected = large_hash.clone();
        let hashes = repo
            .put_blob_sources(vec![
                BlobSource::new(Some(large.len() as u64), move || Ok(large)),
                BlobSource::new(Some(1), move || {
                    // Not a race: this only ever gives up when the first file
                    // can't be committed before this one is read.
                    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    while !other.has_blob(&large_hash)? {
                        if std::time::Instant::now() > give_up {
                            return Err(OakError::Database("held for the whole batch".into()));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    other.set_metadata(MetadataKey::RepoOwner, "acme")?;
                    Ok(b"x".to_vec())
                }),
            ])
            .unwrap();
        assert_eq!(hashes, [expected, hash_bytes(b"x")]);
    }

    #[test]
    fn test_bulk_importer_drop_rolls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("oak.db");
        let repo = SqliteRepository::open(&db_path).unwrap();

        let commit_hash = {
            let mut importer = repo.bulk_importer(100).unwrap();
            let blob = PreparedBlob::new(b"ephemeral".to_vec(), true).unwrap();
            importer.put_prepared_blob(&blob).unwrap();
            let blob_hash = blob.hash;
            let entries = vec![ManifestEntry {
                path: "x.txt".to_string(),
                blob_hash,
                mode: FileMode::Regular,
            }];
            let manifest_hash = importer.put_tree(entries).unwrap();
            let c = Commit::with_timestamp(
                "main".to_string(),
                None,
                None,
                manifest_hash,
                "tester <t@example.com>".to_string(),
                None,
                Vec::new(),
                chrono::DateTime::from_timestamp(0, 0).unwrap(),
            )
            .unwrap();
            importer.store_commit(&c).unwrap();
            c.hash
            // importer dropped here without finish() → outer tx rolled back.
        };

        // The unflushed commit must not be visible.
        assert!(!repo.has_commit(&commit_hash).unwrap());
    }

    #[test]
    fn test_bulk_txn_commit_persists() {
        // Writes issued inside a bulk transaction are durable after commit —
        // this is the clone/pull ingest path (store_chunk et al. join the
        // open BEGIN rather than auto-committing per statement).
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("oak.db");
        let repo = SqliteRepository::open(&db_path).unwrap();

        let a = hash_bytes(b"aaaa");
        let b = hash_bytes(b"bbbb");
        repo.bulk_begin().unwrap();
        repo.store_chunk(&a, b"aaaa").unwrap();
        repo.store_chunk(&b, b"bbbb").unwrap();
        repo.bulk_commit().unwrap();

        assert!(repo.has_chunk(&a).unwrap());
        assert!(repo.has_chunk(&b).unwrap());
    }

    #[test]
    fn test_bulk_txn_rollback_discards() {
        // bulk_rollback (the BulkTxn guard's drop path) must discard every
        // write made since bulk_begin, so a failed import leaves nothing
        // half-applied.
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("oak.db");
        let repo = SqliteRepository::open(&db_path).unwrap();

        let a = hash_bytes(b"aaaa");
        repo.bulk_begin().unwrap();
        repo.store_chunk(&a, b"aaaa").unwrap();
        repo.bulk_rollback();

        assert!(!repo.has_chunk(&a).unwrap());
        // Connection is usable again afterwards (rollback restored a clean
        // auto-commit state, not a dangling transaction).
        repo.store_chunk(&a, b"aaaa").unwrap();
        assert!(repo.has_chunk(&a).unwrap());
    }

    #[test]
    fn test_bulk_txn_flush_checkpoints_then_rollback() {
        // bulk_flush commits the batch so far and opens the next one. A write
        // before the flush survives; a write after it (with no further
        // commit) is rolled back. This is what bounds WAL growth mid-import
        // without losing already-flushed objects.
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("oak.db");
        let repo = SqliteRepository::open(&db_path).unwrap();

        let before = hash_bytes(b"keep");
        let after = hash_bytes(b"drop");
        repo.bulk_begin().unwrap();
        repo.store_chunk(&before, b"keep").unwrap();
        repo.bulk_flush().unwrap();
        repo.store_chunk(&after, b"drop").unwrap();
        repo.bulk_rollback();

        assert!(repo.has_chunk(&before).unwrap());
        assert!(!repo.has_chunk(&after).unwrap());
    }

    #[test]
    fn test_write_txn_commit_persists() {
        let repo = SqliteRepository::in_memory().unwrap();

        repo.write_txn_begin().unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, "https://example.com")
            .unwrap();
        repo.write_txn_commit().unwrap();

        assert_eq!(
            repo.get_metadata(MetadataKey::RemoteUrl)
                .unwrap()
                .as_deref(),
            Some("https://example.com")
        );
    }

    #[test]
    fn test_write_txn_rollback_discards() {
        let repo = SqliteRepository::in_memory().unwrap();

        repo.write_txn_begin().unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, "https://example.com")
            .unwrap();
        repo.write_txn_rollback();

        assert_eq!(repo.get_metadata(MetadataKey::RemoteUrl).unwrap(), None);
        repo.set_metadata(MetadataKey::RemoteUrl, "https://example.com")
            .unwrap();
        assert_eq!(
            repo.get_metadata(MetadataKey::RemoteUrl)
                .unwrap()
                .as_deref(),
            Some("https://example.com")
        );
    }

    #[test]
    fn rename_preserves_commit_hash_and_branch_lineage_and_isolates_reused_names() {
        let repo = SqliteRepository::in_memory().unwrap();
        let empty = Tree::empty_hash();

        repo.store_branch(&Branch::new("main".into(), None, None))
            .unwrap();
        let m1 = Commit::new(
            "main".into(),
            None,
            None,
            empty.clone(),
            "a".into(),
            Some("m1".into()),
            vec![],
        )
        .unwrap();
        repo.store_commit(&m1).unwrap();
        repo.set_branch_head("main", &m1.hash).unwrap();

        // Create branch `old`, commit c1 and c2.
        repo.store_branch(&Branch::new(
            "old".into(),
            Some("work".into()),
            Some("main".into()),
        ))
        .unwrap();
        let c1 = Commit::new(
            "old".into(),
            Some(m1.hash.clone()),
            None,
            empty.clone(),
            "a".into(),
            None,
            vec![],
        )
        .unwrap();
        let c2 = Commit::new(
            "old".into(),
            Some(c1.hash.clone()),
            None,
            empty.clone(),
            "a".into(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&c1).unwrap();
        repo.store_commit(&c2).unwrap();
        repo.set_branch_head("old", &c2.hash).unwrap();
        repo.set_current_branch("old").unwrap();

        // Rename `old` -> `new`: commits keep their immutable origin `branch_name = "old"`
        // so hash verification still passes, and lineage follows `branch_heads["new"]`.
        repo.rename_branch("old", "new").unwrap();
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some("new")
        );
        assert_eq!(repo.get_branch_head("new").unwrap(), Some(c2.hash.clone()));
        assert_eq!(repo.get_branch_head("old").unwrap(), None);

        let stored_c1 = repo.get_commit(&c1.hash).unwrap().unwrap();
        let stored_c2 = repo.get_commit(&c2.hash).unwrap().unwrap();
        assert_eq!(stored_c1.branch_name, "old");
        assert_eq!(stored_c2.branch_name, "old");
        stored_c1.verify_fields().unwrap();
        stored_c2.verify_fields().unwrap();

        let new_commits = repo.get_commits_for_branch("new").unwrap();
        assert_eq!(
            new_commits
                .iter()
                .map(|c| c.hash.clone())
                .collect::<Vec<_>>(),
            vec![c1.hash.clone(), c2.hash.clone()]
        );
        assert_eq!(repo.count_commits_for_branch("new").unwrap(), 2);

        // Commit c3 on `new` and rename again to `final`.
        let c3 = Commit::new(
            "new".into(),
            Some(c2.hash.clone()),
            None,
            empty.clone(),
            "a".into(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&c3).unwrap();
        repo.set_branch_head("new", &c3.hash).unwrap();
        repo.rename_branch("new", "final").unwrap();

        let final_commits = repo.get_commits_for_branch("final").unwrap();
        assert_eq!(
            final_commits
                .iter()
                .map(|c| c.hash.clone())
                .collect::<Vec<_>>(),
            vec![c1.hash.clone(), c2.hash.clone(), c3.hash.clone()]
        );
        let since_c1 = repo.get_commits_since("final", Some(&c1.hash)).unwrap();
        assert_eq!(
            since_c1.iter().map(|c| c.hash.clone()).collect::<Vec<_>>(),
            vec![c2.hash.clone(), c3.hash.clone()]
        );

        // Reuse the old branch name `old`: must NOT inherit c1/c2 from `final`!
        repo.store_branch(&Branch::new("old".into(), None, Some("main".into())))
            .unwrap();
        assert!(repo.get_commits_for_branch("old").unwrap().is_empty());
        let d1 = Commit::new(
            "old".into(),
            Some(m1.hash.clone()),
            None,
            empty,
            "a".into(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&d1).unwrap();
        repo.set_branch_head("old", &d1.hash).unwrap();
        let reused_commits = repo.get_commits_for_branch("old").unwrap();
        assert_eq!(
            reused_commits
                .iter()
                .map(|c| c.hash.clone())
                .collect::<Vec<_>>(),
            vec![d1.hash]
        );

        // Renaming `main` is rejected.
        assert!(repo.rename_branch("main", "trunk").is_err());
        assert!(repo.rename_branch("final", "main").is_err());
    }
}

#[cfg(test)]
mod storage_diagnostic_tests {
    use super::*;

    #[test]
    fn sqlite_full_becomes_typed_path_diagnostic() {
        let sqlite = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            None,
        );
        let error = sqlite_open_error(Path::new("repo/.oak/oak.db"), sqlite);
        assert!(matches!(error, OakError::DiskFull { path } if path == "repo/.oak/oak.db"));
    }

    #[test]
    fn missing_database_parent_is_not_misreported_as_full() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("missing/oak.db");
        let error = SqliteRepository::open(&path).err().unwrap();
        assert!(matches!(error, OakError::Database(_)), "{error}");
        assert!(!path.exists());
    }
}
