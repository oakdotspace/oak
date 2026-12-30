//! Files of [`LARGE_FILE_THRESHOLD`](crate::LARGE_FILE_THRESHOLD) and over,
//! stored as the chunks push sends and never held whole in memory.
//!
//! One SQLite row can't hold more than a gigabyte, and a whole row per
//! version keeps a full copy of the file for every edit. As chunks, a file
//! can be any size and two versions share what the edit didn't touch.

use std::io::{Cursor, Read};

use rusqlite::{params, Connection, OptionalExtension};

use super::{begin_write, decode_stored_blob, encode_blob, SqliteRepository, CODEC_RAW};
use crate::chunking::stream_chunk_content;
use crate::{ChunkInfo, Hash, OakError, Repository, Result, LARGE_FILE_THRESHOLD};

/// `blobs.codec` of a file stored as chunks.
pub(super) const CODEC_CHUNKS: i64 = 2;
/// What `blobs.content` holds for one. It is text, so a version of Oak that
/// had the repository open during the upgrade fails to read it as content
/// rather than taking it for the file.
const CHUNKED_CONTENT: &str = "chunks";

/// Chunks compressed and stored together: about 16 MiB, at most 64.
const BATCH_CHUNKS: usize = 16;

fn db(error: rusqlite::Error) -> OakError {
    OakError::Database(error.to_string())
}

/// A chunk in its stored form.
pub(super) struct StoredChunk {
    pub info: ChunkInfo,
    content: Vec<u8>,
    codec: i64,
}

impl StoredChunk {
    pub(super) fn new(info: ChunkInfo, content: Vec<u8>, compress: bool) -> Result<Self> {
        let (content, codec) = if compress {
            match encode_blob(&content)? {
                (std::borrow::Cow::Owned(stored), codec) => (stored, codec),
                (std::borrow::Cow::Borrowed(_), codec) => (content, codec),
            }
        } else {
            (content, CODEC_RAW)
        };
        Ok(Self {
            info,
            content,
            codec,
        })
    }
}

/// A large file's chunks, each in its stored form.
pub(super) fn encode_chunks(content: &[u8], compress: bool) -> Result<Vec<StoredChunk>> {
    stream_chunk_content(content)
        .map(|chunk| {
            let (info, content) = chunk?;
            StoredChunk::new(info, content, compress)
        })
        .collect()
}

pub(super) fn insert_chunks(conn: &Connection, chunks: &[StoredChunk]) -> Result<()> {
    for chunk in chunks {
        let info = &chunk.info;
        let size = u64::from(info.length);
        insert_chunk(conn, &info.hash, &chunk.content, size, chunk.codec)?;
    }
    Ok(())
}

pub(super) fn insert_chunk(
    conn: &Connection,
    hash: &Hash,
    stored: &[u8],
    size: u64,
    codec: i64,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO chunks (hash, content, size, codec) VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut insert| insert.execute(params![hash.as_str(), stored, size as i64, codec]))
    .map_err(db)?;
    Ok(())
}

pub(super) fn has_chunk_row(conn: &Connection, hash: &Hash) -> Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM chunks WHERE hash = ?1)")
        .and_then(|mut stmt| stmt.query_row(params![hash.as_str()], |row| row.get(0)))
        .map_err(db)
}

pub(super) fn read_chunk_row(conn: &Connection, hash: &Hash) -> Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>, i64, i64)> = conn
        .prepare_cached("SELECT content, size, codec FROM chunks WHERE hash = ?1")
        .and_then(|mut stmt| {
            stmt.query_row(params![hash.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
        })
        .map_err(db)?;
    row.map(|(content, size, codec)| decode_stored_blob(content, size as u64, codec))
        .transpose()
}

pub(super) fn read_mapping(conn: &Connection, blob: &Hash) -> Result<Vec<ChunkInfo>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT chunk_hash, offset, size FROM blob_chunks
             WHERE blob_hash = ?1 ORDER BY chunk_index",
        )
        .map_err(db)?;
    let rows = stmt
        .query_map(params![blob.as_str()], |row| {
            Ok(ChunkInfo {
                hash: Hash(row.get(0)?),
                offset: row.get::<_, i64>(1)? as u64,
                length: row.get::<_, i64>(2)? as u32,
            })
        })
        .map_err(db)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db)
}

pub(super) fn write_mapping(conn: &Connection, blob: &Hash, chunks: &[ChunkInfo]) -> Result<()> {
    conn.prepare_cached("DELETE FROM blob_chunks WHERE blob_hash = ?1")
        .and_then(|mut stmt| stmt.execute(params![blob.as_str()]))
        .map_err(db)?;
    let mut insert = conn
        .prepare_cached(
            "INSERT INTO blob_chunks (blob_hash, chunk_hash, chunk_index, offset, size)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(db)?;
    for (index, chunk) in chunks.iter().enumerate() {
        insert
            .execute(params![
                blob.as_str(),
                chunk.hash.as_str(),
                index as i64,
                chunk.offset as i64,
                i64::from(chunk.length),
            ])
            .map_err(db)?;
    }
    Ok(())
}

/// Whether `chunks` make up all `size` bytes of a file, in order.
fn check_mapping(blob: &Hash, size: u64, chunks: &[ChunkInfo]) -> Result<()> {
    let end = chunks.iter().try_fold(0, |end, chunk| {
        (chunk.offset == end).then(|| end + u64::from(chunk.length))
    });
    if end != Some(size) {
        return Err(OakError::Database(format!(
            "the chunks of blob {blob} do not make up its {size} bytes"
        )));
    }
    Ok(())
}

/// Record a file whose chunks are all stored. Call it in a transaction: the
/// `blobs` row is what says the file is here. A file already stored whole
/// keeps its row.
pub(super) fn insert_chunked_blob(
    conn: &Connection,
    blob: &Hash,
    size: u64,
    chunks: &[ChunkInfo],
) -> Result<()> {
    check_mapping(blob, size, chunks)?;
    for chunk in chunks {
        if !has_chunk_row(conn, &chunk.hash)? {
            return Err(OakError::Database(format!(
                "chunk {} of blob {blob} is not stored",
                chunk.hash
            )));
        }
    }
    write_mapping(conn, blob, chunks)?;
    conn.prepare_cached(
        "INSERT OR IGNORE INTO blobs (hash, content, size, codec) VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut stmt| {
        stmt.execute(params![
            blob.as_str(),
            CHUNKED_CONTENT,
            size as i64,
            CODEC_CHUNKS
        ])
    })
    .map_err(db)?;
    Ok(())
}

/// A file's content from its chunks, one in memory at a time.
pub(super) struct ChunkReader<F> {
    get: F,
    chunks: std::vec::IntoIter<ChunkInfo>,
    current: Cursor<Vec<u8>>,
}

impl<F: FnMut(&Hash) -> Result<Option<Vec<u8>>>> ChunkReader<F> {
    pub(super) fn new(chunks: Vec<ChunkInfo>, get: F) -> Self {
        Self {
            get,
            chunks: chunks.into_iter(),
            current: Cursor::default(),
        }
    }
}

impl<F: FnMut(&Hash) -> Result<Option<Vec<u8>>>> Read for ChunkReader<F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let read = self.current.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            let Some(info) = self.chunks.next() else {
                return Ok(0);
            };
            let content = (self.get)(&info.hash)
                .map_err(std::io::Error::other)?
                .filter(|content| content.len() as u64 == u64::from(info.length))
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("chunk {} is missing or damaged", info.hash),
                    )
                })?;
            self.current = Cursor::new(content);
        }
    }
}

impl SqliteRepository {
    /// [`Repository::put_blob_reader`].
    pub(super) fn put_from_reader(&self, reader: &mut dyn Read) -> Result<Hash> {
        let mut start = Vec::new();
        reader.take(LARGE_FILE_THRESHOLD).read_to_end(&mut start)?;
        if (start.len() as u64) < LARGE_FILE_THRESHOLD {
            return self.put_blob(start);
        }

        // Chunks go in as they come, and the file last, so an interrupted
        // write leaves only chunks the next try finds and reuses.
        let mut hasher = blake3::Hasher::new();
        let mut mapping = Vec::new();
        let mut size = 0;
        let mut chunks = stream_chunk_content(Cursor::new(start).chain(reader));
        loop {
            let batch = chunks
                .by_ref()
                .take(BATCH_CHUNKS)
                .collect::<std::io::Result<Vec<_>>>()?;
            if batch.is_empty() {
                break;
            }
            for (info, _) in &batch {
                mapping.push(info.clone());
                size += u64::from(info.length);
            }
            let ((), encoded) = rayon::join(
                || {
                    for (_, content) in &batch {
                        hasher.update(content);
                    }
                },
                || self.encode_new_chunks(&batch),
            );
            let encoded = encoded?;
            if !encoded.is_empty() {
                let mut conn = self.conn.lock().unwrap();
                let tx = begin_write(&mut conn)?;
                insert_chunks(&tx, &encoded)?;
                tx.commit()?;
            }
        }
        let hash = Hash(hasher.finalize().to_hex().to_string());
        self.store_chunked_blob(&hash, size, &mapping)?;
        Ok(hash)
    }

    /// The chunks of `batch` not stored yet, compressed.
    fn encode_new_chunks(&self, batch: &[(ChunkInfo, Vec<u8>)]) -> Result<Vec<StoredChunk>> {
        use rayon::prelude::*;
        let new = {
            let conn = self.conn.lock().unwrap();
            batch
                .iter()
                .map(|(info, _)| has_chunk_row(&conn, &info.hash).map(|stored| !stored))
                .collect::<Result<Vec<_>>>()?
        };
        batch
            .par_iter()
            .zip(new)
            .filter(|(_, new)| *new)
            .map(|((info, content), _)| StoredChunk::new(info.clone(), content.clone(), true))
            .collect()
    }

    /// Record a file as the chunks already stored for it. The caller has
    /// checked that they hash to `blob`.
    pub fn store_chunked_blob(&self, blob: &Hash, size: u64, chunks: &[ChunkInfo]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = begin_write(&mut conn)?;
        insert_chunked_blob(&tx, blob, size, chunks)?;
        tx.commit()
    }

    /// A reader over a file of `size` bytes stored as chunks.
    pub(super) fn chunked_blob_reader(
        &self,
        blob: &Hash,
        size: u64,
    ) -> Result<impl Read + Send + '_> {
        let chunks = read_mapping(&self.conn.lock().unwrap(), blob)?;
        check_mapping(blob, size, &chunks)?;
        Ok(ChunkReader::new(chunks, |hash| self.get_chunk(hash)))
    }
}
