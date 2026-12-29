//! Offline content-addressing migration from [`HashFormat::V1`] to
//! [`HashFormat::V2`] for local SQLite repositories.
//!
//! Switching a repository from v1 (bare BLAKE3 over raw bytes, newline-joined
//! commit preimage excluding `files`) to v2 (domain-separated BLAKE3,
//! length-prefixed commit preimage including `files`) changes the content
//! address of every chunk, blob, tree, and commit. Because every reference in
//! the repository points by hash, this migration rewrites the entire object
//! graph atomically in topological order inside a single SQLite transaction
//! and verifies every migrated tree and commit before committing.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection};

use crate::hash_format::{hash_blob, hash_chunk, hash_tree, HashFormat};
use crate::sqlite::large_blobs::{CHUNKED_CONTENT, CODEC_CHUNKS};
use crate::sqlite::{decode_blob_bytes, encode_blob_bytes, SqliteRepository};
use crate::{
    ChangeType, Commit, FileChange, FileMode, Hash, MetadataKey, OakError, Result, Tree, TreeEntry,
    TreeEntryKind,
};

/// Summary of an atomic local repository hash-format migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashMigrationReport {
    pub from: HashFormat,
    pub to: HashFormat,
    pub chunks_migrated: usize,
    pub blobs_migrated: usize,
    pub trees_migrated: usize,
    pub commits_migrated: usize,
    pub branches_updated: usize,
}

/// Migrate a local SQLite repository from [`HashFormat::V1`] to
/// [`HashFormat::V2`] in a single atomic transaction.
///
/// Idempotent: if the repository is already at [`HashFormat::V2`], returns
/// immediately with zero counts and makes no writes.
pub fn migrate_sqlite_repo_to_v2(repo: &SqliteRepository) -> Result<HashMigrationReport> {
    let current = repo.hash_format()?;
    if current == HashFormat::V2 {
        return Ok(HashMigrationReport {
            from: HashFormat::V2,
            to: HashFormat::V2,
            chunks_migrated: 0,
            blobs_migrated: 0,
            trees_migrated: 0,
            commits_migrated: 0,
            branches_updated: 0,
        });
    }

    let mut conn = repo.conn.lock().unwrap();
    // Temporarily disable FK enforcement inside the rewrite transaction while
    // primary keys and references are replaced together; re-enable afterwards.
    let fk_was_on: bool = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
        .map(|v| v != 0)
        .unwrap_or(false);
    if fk_was_on {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .map_err(|e| OakError::Database(e.to_string()))?;
    }

    let outcome = (|| -> Result<HashMigrationReport> {
        // Immediate: it reads everything before it rewrites it, and nothing
        // may be written in between.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| OakError::Database(e.to_string()))?;

        // 1. Chunks: re-hash raw chunk content under v2 ("oak-chunk\0" ++ content).
        let (chunk_map, new_chunks) = load_and_remap_chunks(&tx)?;

        // 2. Blobs & blob_chunks: re-hash plaintext blob bytes under v2 ("oak-blob\0" ++ content).
        let (blob_map, new_blobs, new_blob_chunks) = load_and_remap_blobs(&tx, &chunk_map)?;

        // 3. Trees: re-hash bottom-up in topological order so child hashes are remapped first.
        let (tree_map, new_trees) = load_and_remap_trees(&tx, &blob_map)?;

        // 4. Commits & commit_files: re-hash topologically (parents before children).
        let (commit_map, new_commits) = load_and_remap_commits(&tx, &blob_map, &tree_map)?;

        // 5. Rewrite all hash-keyed tables atomically.
        tx.execute_batch(
            "DELETE FROM commit_files;
             DELETE FROM commits;
             DELETE FROM tree_entries;
             DELETE FROM trees;
             DELETE FROM blob_chunks;
             DELETE FROM blobs;
             DELETE FROM chunks;",
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        {
            let mut stmt = tx
                .prepare("INSERT OR IGNORE INTO chunks (hash, content, size, codec) VALUES (?1, ?2, ?3, 0)")
                .map_err(|e| OakError::Database(e.to_string()))?;
            for (hash, content, size) in &new_chunks {
                stmt.execute(params![hash.as_str(), content.as_slice(), *size])
                    .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }

        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO blobs (hash, content, size, codec) VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            for (hash, encoded, size, codec) in &new_blobs {
                // Content in chunks is a text marker, which stays one.
                let content: &dyn rusqlite::ToSql = if *codec == CODEC_CHUNKS {
                    &CHUNKED_CONTENT
                } else {
                    encoded
                };
                stmt.execute(params![hash.as_str(), content, *size, *codec])
                    .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }

        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO blob_chunks (blob_hash, chunk_index, chunk_hash, offset, size) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            for (blob_hash, idx, chunk_hash, offset, size) in &new_blob_chunks {
                stmt.execute(params![
                    blob_hash.as_str(),
                    *idx,
                    chunk_hash.as_str(),
                    *offset,
                    *size
                ])
                .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }

        {
            let mut stmt = tx
                .prepare("INSERT OR IGNORE INTO trees (hash, content) VALUES (?1, ?2)")
                .map_err(|e| OakError::Database(e.to_string()))?;
            for (tree, compressed) in &new_trees {
                // Verify v2 tree hash before persisting.
                let expected = hash_tree(HashFormat::V2, &tree.canonical_bytes());
                if expected != tree.hash {
                    return Err(OakError::InvalidHash(format!(
                        "migrated tree {} failed v2 verification (computed {expected})",
                        tree.hash
                    )));
                }
                stmt.execute(params![tree.hash.as_str(), compressed.as_slice()])
                    .map_err(|e| OakError::Database(e.to_string()))?;
            }
        }

        {
            let mut commit_stmt = tx
                .prepare(
                    "INSERT INTO commits (hash, branch_name, parent_hash, merge_parent_hash, manifest_hash, author, message, timestamp) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(|e| OakError::Database(e.to_string()))?;
            let mut file_stmt = tx
                .prepare(
                    "INSERT INTO commit_files (commit_hash, path, change_type, old_blob_hash, new_blob_hash, old_path) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(|e| OakError::Database(e.to_string()))?;

            for commit in &new_commits {
                commit.verify_fields_with_format(HashFormat::V2)?;
                commit_stmt
                    .execute(params![
                        commit.hash.as_str(),
                        commit.branch_name,
                        commit.parent_hash.as_ref().map(|h| h.as_str()),
                        commit.merge_parent_hash.as_ref().map(|h| h.as_str()),
                        commit.manifest_hash.as_str(),
                        commit.author,
                        commit.message,
                        commit.timestamp.to_rfc3339(),
                    ])
                    .map_err(|e| OakError::Database(e.to_string()))?;

                for file in &commit.files {
                    file_stmt
                        .execute(params![
                            commit.hash.as_str(),
                            file.path,
                            change_type_db_str(file.change_type),
                            file.old_blob_hash.as_ref().map(|h| h.as_str()),
                            file.new_blob_hash.as_ref().map(|h| h.as_str()),
                            file.old_path,
                        ])
                        .map_err(|e| OakError::Database(e.to_string()))?;
                }
            }
        }

        // 6. Remap branch_heads, tags, hash-bearing metadata, and stat_cache.
        let branches_updated = remap_branch_heads(&tx, &commit_map)?;
        remap_tags(&tx, &commit_map)?;
        remap_hash_metadata(&tx, &commit_map, &tree_map)?;
        remap_stat_cache(&tx, &blob_map)?;

        // 7. Record hash_format = 'v2' in metadata.
        tx.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params![MetadataKey::HashFormat.as_str(), HashFormat::V2.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;

        tx.commit().map_err(|e| OakError::Database(e.to_string()))?;

        Ok(HashMigrationReport {
            from: HashFormat::V1,
            to: HashFormat::V2,
            chunks_migrated: new_chunks.len(),
            blobs_migrated: new_blobs.len(),
            trees_migrated: new_trees.len(),
            commits_migrated: new_commits.len(),
            branches_updated,
        })
    })();

    if fk_was_on {
        let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");
    }

    outcome
}

type RemappedChunk = (Hash, Vec<u8>, i64);
type RemappedTree = (Tree, Vec<u8>);

fn load_and_remap_chunks(conn: &Connection) -> Result<(HashMap<String, Hash>, Vec<RemappedChunk>)> {
    let mut stmt = conn
        .prepare("SELECT hash, content, size, codec FROM chunks")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let rows: Vec<(String, Vec<u8>, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| OakError::Database(e.to_string()))?;

    let mut chunk_map = HashMap::with_capacity(rows.len());
    let mut new_chunks = Vec::with_capacity(rows.len());
    for (old_hash, stored, size, codec) in rows {
        let raw = decode_blob_bytes(stored, codec)?;
        let new_hash = hash_chunk(HashFormat::V2, &raw);
        chunk_map.insert(old_hash, new_hash.clone());
        new_chunks.push((new_hash, raw, size));
    }
    Ok((chunk_map, new_chunks))
}

#[allow(clippy::type_complexity)]
fn load_and_remap_blobs(
    conn: &Connection,
    chunk_map: &HashMap<String, Hash>,
) -> Result<(
    HashMap<String, Hash>,
    Vec<(Hash, Vec<u8>, i64, i64)>,
    Vec<(Hash, i64, Hash, i64, i64)>,
)> {
    let mut blob_map = HashMap::new();
    // Always map the v1 empty blob sentinel to the v2 empty blob sentinel.
    blob_map.insert(
        crate::Blob::empty_hash_for(HashFormat::V1).0,
        crate::Blob::empty_hash_for(HashFormat::V2),
    );

    // Load blob_chunks grouped by old blob hash.
    let mut bc_by_blob: HashMap<String, Vec<(i64, String, i64, i64)>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT blob_hash, chunk_index, chunk_hash, offset, size \
                 FROM blob_chunks ORDER BY blob_hash, chunk_index ASC",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(|e| OakError::Database(e.to_string()))?;
        for row in rows {
            let (bh, idx, ch, off, len) = row.map_err(|e| OakError::Database(e.to_string()))?;
            bc_by_blob.entry(bh).or_default().push((idx, ch, off, len));
        }
    }

    // Read chunk raw bytes when needed to re-hash chunked blobs.
    let mut chunk_stmt = conn
        .prepare("SELECT content, codec FROM chunks WHERE hash = ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;

    let mut stmt = conn
        .prepare("SELECT hash, CAST(content AS BLOB), size, codec FROM blobs")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let rows: Vec<(String, Vec<u8>, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| OakError::Database(e.to_string()))?;

    let mut new_blobs = Vec::with_capacity(rows.len());
    let mut new_blob_chunks = Vec::new();

    for (old_hash, stored_content, size, codec) in rows {
        if let Some(chunk_refs) = bc_by_blob.remove(&old_hash) {
            // Stream-hash the reconstructed blob under the v2 blob domain prefix.
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"oak-blob\0");
            for (_, old_ch, _, _) in &chunk_refs {
                let (stored, codec): (Vec<u8>, i64) = chunk_stmt
                    .query_row(params![old_ch], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| {
                        OakError::Database(format!(
                            "chunk {old_ch} missing for blob {old_hash}: {e}"
                        ))
                    })?;
                hasher.update(&decode_blob_bytes(stored, codec)?);
            }
            let new_blob_hash = Hash(hasher.finalize().to_hex().to_string());
            blob_map.insert(old_hash.clone(), new_blob_hash.clone());
            new_blobs.push((new_blob_hash.clone(), stored_content, size, codec));
            for (idx, old_ch, offset, length) in chunk_refs {
                let new_ch = chunk_map.get(&old_ch).cloned().ok_or_else(|| {
                    OakError::Database(format!(
                        "chunk {old_ch} referenced by blob {old_hash} not found"
                    ))
                })?;
                new_blob_chunks.push((new_blob_hash.clone(), idx, new_ch, offset, length));
            }
        } else {
            let plaintext = decode_blob_bytes(stored_content, codec)?;
            let new_blob_hash = hash_blob(HashFormat::V2, &plaintext);
            let (encoded, new_codec) = encode_blob_bytes(&plaintext)?;
            blob_map.insert(old_hash, new_blob_hash.clone());
            new_blobs.push((new_blob_hash, encoded.into_owned(), size, new_codec));
        }
    }

    // Handle any blob_chunks rows whose blob has no row in `blobs` (chunked-only blobs).
    for (old_hash, chunk_refs) in bc_by_blob {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"oak-blob\0");
        for (_, old_ch, _, _) in &chunk_refs {
            let (stored, codec): (Vec<u8>, i64) = chunk_stmt
                .query_row(params![old_ch], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| {
                    OakError::Database(format!("chunk {old_ch} missing for blob {old_hash}: {e}"))
                })?;
            hasher.update(&decode_blob_bytes(stored, codec)?);
        }
        let new_blob_hash = Hash(hasher.finalize().to_hex().to_string());
        blob_map.insert(old_hash.clone(), new_blob_hash.clone());
        for (idx, old_ch, offset, length) in chunk_refs {
            let new_ch = chunk_map.get(&old_ch).cloned().ok_or_else(|| {
                OakError::Database(format!(
                    "chunk {old_ch} referenced by blob {old_hash} not found"
                ))
            })?;
            new_blob_chunks.push((new_blob_hash.clone(), idx, new_ch, offset, length));
        }
    }

    Ok((blob_map, new_blobs, new_blob_chunks))
}

fn load_and_remap_trees(
    conn: &Connection,
    blob_map: &HashMap<String, Hash>,
) -> Result<(HashMap<String, Hash>, Vec<RemappedTree>)> {
    let mut raw_trees: HashMap<String, Vec<TreeEntry>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT hash, content FROM trees")
            .map_err(|e| OakError::Database(e.to_string()))?;
        let rows: Vec<(String, Option<Vec<u8>>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| OakError::Database(e.to_string()))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| OakError::Database(e.to_string()))?;

        for (old_hash, content) in rows {
            let entries = match content {
                Some(compressed) => {
                    let raw = zstd::decode_all(compressed.as_slice())
                        .map_err(|e| OakError::Database(format!("zstd decompress tree: {e}")))?;
                    Tree::from_canonical_bytes(Hash(old_hash.clone()), &raw)?.entries
                }
                None => read_legacy_tree_entries(conn, &old_hash)?,
            };
            raw_trees.insert(old_hash, entries);
        }
    }

    let mut tree_map: HashMap<String, Hash> = HashMap::new();
    tree_map.insert(
        Tree::empty_hash_for(HashFormat::V1).0,
        Tree::empty_hash_for(HashFormat::V2),
    );
    let mut new_trees: Vec<(Tree, Vec<u8>)> = Vec::with_capacity(raw_trees.len());
    let mut visiting: HashSet<String> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn visit(
        old_hash: &str,
        raw_trees: &HashMap<String, Vec<TreeEntry>>,
        blob_map: &HashMap<String, Hash>,
        tree_map: &mut HashMap<String, Hash>,
        new_trees: &mut Vec<(Tree, Vec<u8>)>,
        visiting: &mut HashSet<String>,
    ) -> Result<Hash> {
        if let Some(mapped) = tree_map.get(old_hash) {
            return Ok(mapped.clone());
        }
        if !visiting.insert(old_hash.to_string()) {
            return Err(OakError::Database(format!(
                "cycle detected while migrating tree {old_hash}"
            )));
        }
        let entries = raw_trees.get(old_hash).ok_or_else(|| {
            OakError::ManifestNotFound(format!(
                "tree {old_hash} referenced during v2 migration not found"
            ))
        })?;
        let mut remapped = Vec::with_capacity(entries.len());
        for entry in entries {
            let new_child_hash = match entry.kind {
                TreeEntryKind::Blob => {
                    blob_map.get(entry.hash.as_str()).cloned().ok_or_else(|| {
                        OakError::Database(format!(
                            "blob {} referenced by tree {old_hash} not found",
                            entry.hash
                        ))
                    })?
                }
                TreeEntryKind::Tree => visit(
                    entry.hash.as_str(),
                    raw_trees,
                    blob_map,
                    tree_map,
                    new_trees,
                    visiting,
                )?,
            };
            remapped.push(TreeEntry {
                name: entry.name.clone(),
                kind: entry.kind,
                hash: new_child_hash,
                mode: entry.mode,
                size: entry.size,
            });
        }
        visiting.remove(old_hash);
        let tree = Tree::new_with_format(HashFormat::V2, remapped)?;
        let compressed = zstd::encode_all(tree.canonical_bytes().as_slice(), 3)
            .map_err(|e| OakError::Database(format!("zstd compress tree: {e}")))?;
        let new_hash = tree.hash.clone();
        tree_map.insert(old_hash.to_string(), new_hash.clone());
        new_trees.push((tree, compressed));
        Ok(new_hash)
    }

    let mut keys: Vec<String> = raw_trees.keys().cloned().collect();
    keys.sort();
    for key in keys {
        visit(
            &key,
            &raw_trees,
            blob_map,
            &mut tree_map,
            &mut new_trees,
            &mut visiting,
        )?;
    }

    Ok((tree_map, new_trees))
}

fn read_legacy_tree_entries(conn: &Connection, tree_hash: &str) -> Result<Vec<TreeEntry>> {
    let mut stmt = conn
        .prepare("SELECT name, kind, hash, mode FROM tree_entries WHERE tree_hash = ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let mut entries: Vec<TreeEntry> = stmt
        .query_map(params![tree_hash], |row| {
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
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| OakError::Database(e.to_string()))?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

#[derive(Clone)]
struct RawCommitRow {
    hash: String,
    branch_name: String,
    parent_hash: Option<String>,
    merge_parent_hash: Option<String>,
    manifest_hash: String,
    author: String,
    message: Option<String>,
    timestamp: chrono::DateTime<chrono::Utc>,
    files: Vec<FileChange>,
}

fn load_and_remap_commits(
    conn: &Connection,
    blob_map: &HashMap<String, Hash>,
    tree_map: &HashMap<String, Hash>,
) -> Result<(HashMap<String, Hash>, Vec<Commit>)> {
    let mut files_by_commit: HashMap<String, Vec<FileChange>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT commit_hash, path, change_type, old_blob_hash, new_blob_hash, old_path \
                 FROM commit_files ORDER BY id ASC",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                let commit_hash: String = r.get(0)?;
                let path: String = r.get(1)?;
                let change_str: String = r.get(2)?;
                let old_blob: Option<String> = r.get(3)?;
                let new_blob: Option<String> = r.get(4)?;
                let old_path: Option<String> = r.get(5)?;
                let change_type = match change_str.as_str() {
                    "added" => ChangeType::Added,
                    "modified" => ChangeType::Modified,
                    "deleted" => ChangeType::Deleted,
                    "renamed" => ChangeType::Renamed,
                    _ => ChangeType::Modified,
                };
                Ok((
                    commit_hash,
                    FileChange {
                        path,
                        change_type,
                        old_blob_hash: old_blob.map(Hash),
                        new_blob_hash: new_blob.map(Hash),
                        old_path,
                        old_mode: None,
                        new_mode: None,
                    },
                ))
            })
            .map_err(|e| OakError::Database(e.to_string()))?;
        for row in rows {
            let (ch, fc) = row.map_err(|e| OakError::Database(e.to_string()))?;
            files_by_commit.entry(ch).or_default().push(fc);
        }
    }

    let mut raw_commits: HashMap<String, RawCommitRow> = HashMap::new();
    let mut order_keys: Vec<String> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT hash, branch_name, parent_hash, merge_parent_hash, manifest_hash, author, message, timestamp \
                 FROM commits ORDER BY timestamp ASC, hash ASC",
            )
            .map_err(|e| OakError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(|e| OakError::Database(e.to_string()))?;
        for row in rows {
            let (
                hash,
                branch_name,
                parent_hash,
                merge_parent_hash,
                manifest_hash,
                author,
                message,
                ts_str,
            ) = row.map_err(|e| OakError::Database(e.to_string()))?;
            let timestamp = crate::parse_stored_timestamp(&ts_str).ok_or_else(|| {
                OakError::Database(format!("invalid timestamp {ts_str:?} on commit {hash}"))
            })?;
            let files = files_by_commit.remove(&hash).unwrap_or_default();
            order_keys.push(hash.clone());
            raw_commits.insert(
                hash.clone(),
                RawCommitRow {
                    hash,
                    branch_name,
                    parent_hash,
                    merge_parent_hash,
                    manifest_hash,
                    author,
                    message,
                    timestamp,
                    files,
                },
            );
        }
    }

    let mut commit_map: HashMap<String, Hash> = HashMap::with_capacity(raw_commits.len());
    let mut new_commits: Vec<Commit> = Vec::with_capacity(raw_commits.len());
    let mut visiting: HashSet<String> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn visit(
        old_hash: &str,
        raw_commits: &HashMap<String, RawCommitRow>,
        blob_map: &HashMap<String, Hash>,
        tree_map: &HashMap<String, Hash>,
        commit_map: &mut HashMap<String, Hash>,
        new_commits: &mut Vec<Commit>,
        visiting: &mut HashSet<String>,
    ) -> Result<Hash> {
        if let Some(mapped) = commit_map.get(old_hash) {
            return Ok(mapped.clone());
        }
        let Some(row) = raw_commits.get(old_hash) else {
            return Err(OakError::CommitNotFound(format!(
                "commit {old_hash} referenced as parent is missing (shallow repositories cannot be migrated offline)"
            )));
        };
        if !visiting.insert(old_hash.to_string()) {
            return Err(OakError::Database(format!(
                "cycle detected while migrating commit {old_hash}"
            )));
        }

        let new_parent = match row.parent_hash.as_deref() {
            Some(p) => Some(visit(
                p,
                raw_commits,
                blob_map,
                tree_map,
                commit_map,
                new_commits,
                visiting,
            )?),
            None => None,
        };
        let new_merge_parent = match row.merge_parent_hash.as_deref() {
            Some(mp) => Some(visit(
                mp,
                raw_commits,
                blob_map,
                tree_map,
                commit_map,
                new_commits,
                visiting,
            )?),
            None => None,
        };
        let new_manifest = tree_map.get(&row.manifest_hash).cloned().ok_or_else(|| {
            OakError::ManifestNotFound(format!(
                "manifest tree {} for commit {} not found",
                row.manifest_hash, row.hash
            ))
        })?;

        let remapped_files: Vec<FileChange> = row
            .files
            .iter()
            .map(|fc| -> Result<FileChange> {
                let remap_blob = |h: &Option<Hash>| -> Result<Option<Hash>> {
                    match h {
                        None => Ok(None),
                        Some(old) => blob_map.get(old.as_str()).cloned().map(Some).ok_or_else(|| {
                            OakError::BlobNotFound(format!(
                                "blob {old} referenced in commit {} ({}) not found (shallow or incomplete repositories cannot be migrated offline)",
                                row.hash, fc.path
                            ))
                        }),
                    }
                };
                Ok(FileChange {
                    path: fc.path.clone(),
                    change_type: fc.change_type,
                    old_blob_hash: remap_blob(&fc.old_blob_hash)?,
                    new_blob_hash: remap_blob(&fc.new_blob_hash)?,
                    old_path: fc.old_path.clone(),
                    old_mode: fc.old_mode,
                    new_mode: fc.new_mode,
                })
            })
            .collect::<Result<_>>()?;

        visiting.remove(old_hash);
        let migrated = Commit::with_timestamp_and_format(
            HashFormat::V2,
            row.branch_name.clone(),
            new_parent,
            new_merge_parent,
            new_manifest,
            row.author.clone(),
            row.message.clone(),
            remapped_files,
            row.timestamp,
        )?;
        let new_hash = migrated.hash.clone();
        commit_map.insert(old_hash.to_string(), new_hash.clone());
        new_commits.push(migrated);
        Ok(new_hash)
    }

    for key in order_keys {
        visit(
            &key,
            &raw_commits,
            blob_map,
            tree_map,
            &mut commit_map,
            &mut new_commits,
            &mut visiting,
        )?;
    }

    Ok((commit_map, new_commits))
}

fn remap_branch_heads(conn: &Connection, commit_map: &HashMap<String, Hash>) -> Result<usize> {
    let mut stmt = conn
        .prepare("SELECT branch_name, head_hash FROM branch_heads")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| OakError::Database(e.to_string()))?;
    drop(stmt);

    let mut updated = 0;
    let mut update_stmt = conn
        .prepare("UPDATE branch_heads SET head_hash = ?1 WHERE branch_name = ?2")
        .map_err(|e| OakError::Database(e.to_string()))?;
    for (branch_name, old_head) in rows {
        let new_head = commit_map.get(&old_head).ok_or_else(|| {
            OakError::CommitNotFound(format!(
                "branch head {old_head} for branch {branch_name:?} not found"
            ))
        })?;
        update_stmt
            .execute(params![new_head.as_str(), branch_name])
            .map_err(|e| OakError::Database(e.to_string()))?;
        updated += 1;
    }
    Ok(updated)
}

fn remap_tags(conn: &Connection, commit_map: &HashMap<String, Hash>) -> Result<()> {
    let mut stmt = conn
        .prepare("SELECT name, commit_hash FROM tags")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| OakError::Database(e.to_string()))?;
    drop(stmt);

    let mut update_stmt = conn
        .prepare("UPDATE tags SET commit_hash = ?1 WHERE name = ?2")
        .map_err(|e| OakError::Database(e.to_string()))?;
    for (name, old_commit) in rows {
        let new_commit = commit_map.get(&old_commit).ok_or_else(|| {
            OakError::CommitNotFound(format!(
                "tag {name:?} references commit {old_commit} which is not present locally"
            ))
        })?;
        update_stmt
            .execute(params![new_commit.as_str(), name])
            .map_err(|e| OakError::Database(e.to_string()))?;
    }
    Ok(())
}

fn remap_hash_metadata(
    conn: &Connection,
    commit_map: &HashMap<String, Hash>,
    tree_map: &HashMap<String, Hash>,
) -> Result<()> {
    use rusqlite::OptionalExtension;

    let read_meta = |key: MetadataKey| -> Result<Option<String>> {
        conn.query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![key.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| OakError::Database(e.to_string()))
    };
    let set_meta = |key: MetadataKey, value: &str| -> Result<()> {
        conn.execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2",
            params![value, key.as_str()],
        )
        .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    };
    let delete_meta = |key: MetadataKey| -> Result<()> {
        conn.execute("DELETE FROM metadata WHERE key = ?1", params![key.as_str()])
            .map_err(|e| OakError::Database(e.to_string()))?;
        Ok(())
    };

    if let Some(old_head) = read_meta(MetadataKey::Head)? {
        if !old_head.is_empty() {
            let new_head = commit_map.get(&old_head).ok_or_else(|| {
                OakError::CommitNotFound(format!("HEAD commit {old_head} not found"))
            })?;
            set_meta(MetadataKey::Head, new_head.as_str())?;
        }
    }

    // Hydration / observation caches are pure optimizations; remap when
    // present in the migrated graph and clear otherwise so no stale v1 hash
    // survives.
    if let Some(old_hydrated) = read_meta(MetadataKey::MainHydratedHead)? {
        if let Some(new_hydrated) = commit_map.get(&old_hydrated) {
            set_meta(MetadataKey::MainHydratedHead, new_hydrated.as_str())?;
        } else {
            delete_meta(MetadataKey::MainHydratedHead)?;
        }
    }

    if let Some(old_tree) = read_meta(MetadataKey::HydratedTree)? {
        if let Some(new_tree) = tree_map.get(&old_tree) {
            set_meta(MetadataKey::HydratedTree, new_tree.as_str())?;
        } else {
            delete_meta(MetadataKey::HydratedTree)?;
        }
    }

    if let Some(observed) = read_meta(MetadataKey::MainLastObservedHead)? {
        match observed.split_once(' ') {
            Some((ts, "")) => {
                // Empty head sentinel ("<unix_secs> ") stays valid.
                set_meta(MetadataKey::MainLastObservedHead, &format!("{ts} "))?;
            }
            Some((ts, old_hash)) => {
                if let Some(new_hash) = commit_map.get(old_hash) {
                    set_meta(
                        MetadataKey::MainLastObservedHead,
                        &format!("{ts} {}", new_hash.as_str()),
                    )?;
                } else {
                    delete_meta(MetadataKey::MainLastObservedHead)?;
                }
            }
            None => {
                delete_meta(MetadataKey::MainLastObservedHead)?;
            }
        }
    }

    Ok(())
}

fn remap_stat_cache(conn: &Connection, blob_map: &HashMap<String, Hash>) -> Result<()> {
    let mut stmt = conn
        .prepare("SELECT path, blob_hash FROM stat_cache")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| OakError::Database(e.to_string()))?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| OakError::Database(e.to_string()))?;
    drop(stmt);

    let mut update_stmt = conn
        .prepare("UPDATE stat_cache SET blob_hash = ?1 WHERE path = ?2")
        .map_err(|e| OakError::Database(e.to_string()))?;
    let mut delete_stmt = conn
        .prepare("DELETE FROM stat_cache WHERE path = ?1")
        .map_err(|e| OakError::Database(e.to_string()))?;

    for (path, old_blob) in rows {
        if let Some(new_blob) = blob_map.get(&old_blob) {
            update_stmt
                .execute(params![new_blob.as_str(), path])
                .map_err(|e| OakError::Database(e.to_string()))?;
        } else {
            delete_stmt
                .execute(params![path])
                .map_err(|e| OakError::Database(e.to_string()))?;
        }
    }
    Ok(())
}

fn change_type_db_str(ct: ChangeType) -> &'static str {
    match ct {
        ChangeType::Added => "added",
        ChangeType::Modified => "modified",
        ChangeType::Deleted => "deleted",
        ChangeType::Renamed => "renamed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::Repository;
    use crate::{Blob, Branch, ManifestEntry};

    #[test]
    fn migrates_multi_branch_repo_with_renamed_branch_and_chunks_to_v2() {
        let repo = SqliteRepository::in_memory().unwrap();
        assert_eq!(repo.hash_format().unwrap(), HashFormat::V1);

        // Store small blob, empty blob, and nested directory tree on main.
        let readme = Blob::from_string("hello oak\n");
        let empty = Blob::empty();
        let script = Blob::from_string("#!/bin/sh\necho hi\n");
        repo.store_blob(&readme).unwrap();
        repo.store_blob(&empty).unwrap();
        repo.store_blob(&script).unwrap();

        let root_main = repo
            .put_tree(vec![
                ManifestEntry {
                    path: "README.md".into(),
                    blob_hash: readme.hash.clone(),
                    mode: FileMode::Regular,
                },
                ManifestEntry {
                    path: "empty.txt".into(),
                    blob_hash: empty.hash.clone(),
                    mode: FileMode::Regular,
                },
                ManifestEntry {
                    path: "bin/run.sh".into(),
                    blob_hash: script.hash.clone(),
                    mode: FileMode::Executable,
                },
            ])
            .unwrap();

        let c_main = Commit::new(
            "main".into(),
            None,
            None,
            root_main,
            "alice".into(),
            Some("initial".into()),
            vec![FileChange {
                path: "README.md".into(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(readme.hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
        repo.store_branch(&Branch::new("main".into(), None, None))
            .unwrap();
        repo.store_commit(&c_main).unwrap();
        repo.set_branch_head("main", &c_main.hash).unwrap();
        repo.set_head(&c_main.hash).unwrap();

        // Feature branch with a chunked blob and a rename.
        repo.store_branch(&Branch::new(
            "old-feat".into(),
            Some("feature work".into()),
            Some("main".into()),
        ))
        .unwrap();
        let chunk_bytes = vec![b'x'; 2048];
        let chunk_hash = crate::hash_bytes(&chunk_bytes);
        repo.store_chunk(&chunk_hash, &chunk_bytes).unwrap();
        let chunked_blob = Blob::new(chunk_bytes.clone());
        repo.store_blob_chunks(
            &chunked_blob.hash,
            &[crate::ChunkInfo {
                hash: chunk_hash,
                offset: 0,
                length: chunk_bytes.len() as u32,
            }],
        )
        .unwrap();

        let root_feat = repo
            .put_tree(vec![
                ManifestEntry {
                    path: "README.md".into(),
                    blob_hash: readme.hash.clone(),
                    mode: FileMode::Regular,
                },
                ManifestEntry {
                    path: "data/large.bin".into(),
                    blob_hash: chunked_blob.hash.clone(),
                    mode: FileMode::Regular,
                },
            ])
            .unwrap();
        let c_feat = Commit::new(
            "old-feat".into(),
            Some(c_main.hash.clone()),
            None,
            root_feat,
            "alice".into(),
            None,
            vec![FileChange {
                path: "data/large.bin".into(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(chunked_blob.hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
        repo.store_commit(&c_feat).unwrap();
        repo.set_branch_head("old-feat", &c_feat.hash).unwrap();
        repo.rename_branch("old-feat", "new-feat").unwrap();

        let old_main_hash = c_main.hash.clone();
        let old_feat_hash = c_feat.hash.clone();
        let old_main_tree = c_main.manifest_hash.clone();

        // Populate a tag and hash-bearing metadata keys before migrating.
        repo.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO tags (name, commit_hash, created_by) VALUES (?1, ?2, ?3)",
                params!["v0.1.0", old_main_hash.as_str(), "alice"],
            )
            .unwrap();
        repo.set_metadata(MetadataKey::MainHydratedHead, old_main_hash.as_str())
            .unwrap();
        repo.set_metadata(MetadataKey::HydratedTree, old_main_tree.as_str())
            .unwrap();
        repo.set_metadata(
            MetadataKey::MainLastObservedHead,
            &format!("1700000000 {}", old_main_hash.as_str()),
        )
        .unwrap();

        let report = migrate_sqlite_repo_to_v2(&repo).unwrap();
        assert_eq!(report.from, HashFormat::V1);
        assert_eq!(report.to, HashFormat::V2);
        assert_eq!(report.commits_migrated, 2);
        assert_eq!(report.branches_updated, 2);
        assert!(report.trees_migrated >= 3);
        assert_eq!(repo.hash_format().unwrap(), HashFormat::V2);

        // Branch heads, HEAD, tags, and hash-bearing metadata point to new v2 hashes.
        let new_main_head = repo.get_branch_head("main").unwrap().unwrap();
        let new_feat_head = repo.get_branch_head("new-feat").unwrap().unwrap();
        assert_ne!(new_main_head, old_main_hash);
        assert_ne!(new_feat_head, old_feat_hash);
        assert_eq!(repo.get_head().unwrap(), Some(new_main_head.clone()));
        let tag_commit: String = repo
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT commit_hash FROM tags WHERE name = 'v0.1.0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_commit, new_main_head.as_str());
        assert_eq!(
            repo.get_metadata(MetadataKey::MainHydratedHead)
                .unwrap()
                .as_deref(),
            Some(new_main_head.as_str())
        );
        assert_eq!(
            repo.get_metadata(MetadataKey::MainLastObservedHead)
                .unwrap()
                .as_deref(),
            Some(format!("1700000000 {}", new_main_head.as_str()).as_str())
        );

        // Every migrated commit verifies under HashFormat::V2, and renamed
        // branch keeps its immutable origin branch_name and full lineage.
        let main_c = repo.get_commit(&new_main_head).unwrap().unwrap();
        main_c.verify_fields_with_format(HashFormat::V2).unwrap();
        assert_eq!(
            repo.get_metadata(MetadataKey::HydratedTree)
                .unwrap()
                .as_deref(),
            Some(main_c.manifest_hash.as_str())
        );
        let feat_c = repo.get_commit(&new_feat_head).unwrap().unwrap();
        assert_eq!(feat_c.branch_name, "old-feat");
        assert_eq!(feat_c.parent_hash, Some(new_main_head.clone()));
        feat_c.verify_fields_with_format(HashFormat::V2).unwrap();

        let feat_lineage = repo.get_commits_for_branch("new-feat").unwrap();
        assert_eq!(feat_lineage.len(), 1);
        assert_eq!(feat_lineage[0].hash, new_feat_head);

        // Trees decode and verify under HashFormat::V2.
        let main_entries = repo.walk_tree(&main_c.manifest_hash).unwrap();
        assert_eq!(main_entries.len(), 3);
        let readme_entry = main_entries.iter().find(|e| e.path == "README.md").unwrap();
        assert_eq!(
            readme_entry.blob_hash,
            hash_blob(HashFormat::V2, b"hello oak\n")
        );
        let stored_readme = repo.get_blob(&readme_entry.blob_hash).unwrap().unwrap();
        assert_eq!(stored_readme.content, b"hello oak\n");

        // Chunked blob resolves under its new v2 hash and v2 chunk hash.
        let feat_entries = repo.walk_tree(&feat_c.manifest_hash).unwrap();
        let large_entry = feat_entries
            .iter()
            .find(|e| e.path == "data/large.bin")
            .unwrap();
        assert_eq!(
            large_entry.blob_hash,
            hash_blob(HashFormat::V2, &chunk_bytes)
        );
        let chunks = repo
            .get_blob_chunks(&large_entry.blob_hash)
            .unwrap()
            .unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].hash, hash_chunk(HashFormat::V2, &chunk_bytes));
        assert_eq!(
            repo.get_chunk(&chunks[0].hash).unwrap().unwrap(),
            chunk_bytes
        );

        // Idempotent re-run is a no-op.
        let second = migrate_sqlite_repo_to_v2(&repo).unwrap();
        assert_eq!(second.from, HashFormat::V2);
        assert_eq!(second.to, HashFormat::V2);
        assert_eq!(second.commits_migrated, 0);
    }

    #[test]
    fn rejects_commit_file_referencing_missing_blob_and_rolls_back() {
        let repo = SqliteRepository::in_memory().unwrap();
        let blob = Blob::from_string("present\n");
        repo.store_blob(&blob).unwrap();
        let missing_blob = Blob::from_string("absent from local blobs table\n");

        let root = repo
            .put_tree(vec![ManifestEntry {
                path: "a.txt".into(),
                blob_hash: blob.hash.clone(),
                mode: FileMode::Regular,
            }])
            .unwrap();
        let commit = Commit::new(
            "main".into(),
            None,
            None,
            root,
            "alice".into(),
            None,
            vec![FileChange {
                path: "a.txt".into(),
                change_type: ChangeType::Modified,
                old_blob_hash: Some(missing_blob.hash.clone()),
                new_blob_hash: Some(blob.hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head("main", &commit.hash).unwrap();
        repo.set_head(&commit.hash).unwrap();

        // Stale unmapped metadata cache must also stay untouched on rollback.
        repo.set_metadata(MetadataKey::MainHydratedHead, "deadbeef")
            .unwrap();

        let err = migrate_sqlite_repo_to_v2(&repo).unwrap_err();
        assert!(
            matches!(err, OakError::BlobNotFound(_)),
            "expected BlobNotFound for missing commit_files blob, got: {err:?}"
        );
        // Repo stayed cleanly in v1 with original commit intact.
        assert_eq!(repo.hash_format().unwrap(), HashFormat::V1);
        assert_eq!(repo.get_head().unwrap(), Some(commit.hash.clone()));
        assert!(repo.get_commit(&commit.hash).unwrap().is_some());
    }
}
