//! Local blob streaming, chunk mapping, verification, and staged batch materialization.

use std::io::Read;

#[cfg(test)]
use oak_core::protocol::TreeData;
use oak_core::protocol::{BlobData, ChunkRefData as ChunkRef};
use oak_core::{hash_bytes, Blob, Hash, OakError, Repository, Result, SqliteRepository};

use super::execute::{PreparedChunk, PreplannedObjects};
use super::planning::PlannedBlob;
#[cfg(test)]
use super::transport::wire_size;
use super::transport::{
    FRAMED_PUBLICATION_BYTES, STAGED_CLIENT_BLOB_BATCH_BYTES, STAGED_MAX_BLOBS,
    STAGED_MAX_BLOB_BYTES, STAGED_MAX_METADATA_BYTES, STAGED_MAX_TREES, STAGED_MAX_TREE_ENTRIES,
};
use super::wire::admit_local_blob;
use crate::transfer;

/// Reads a blob's bytes back through its locally stored chunk mapping,
/// verifying each chunk as it is read.
pub(super) struct StoredChunkReader<'a> {
    pub(super) repo: &'a SqliteRepository,
    pub(super) chunks: std::vec::IntoIter<oak_core::ChunkInfo>,
    pub(super) current: std::io::Cursor<Vec<u8>>,
}

impl Read for StoredChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let read = self.current.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            let Some(chunk) = self.chunks.next() else {
                return Ok(0);
            };
            let bytes = self
                .repo
                .get_chunk(&chunk.hash)
                .map_err(|error| std::io::Error::other(error.to_string()))?
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("local chunk {} is missing", chunk.hash),
                    )
                })?;
            if bytes.len() != chunk.length as usize || hash_bytes(&bytes) != chunk.hash {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("local chunk {} fails size/hash verification", chunk.hash),
                ));
            }
            self.current = std::io::Cursor::new(bytes);
        }
    }
}

/// A sequential, bounded-memory reader over a locally held blob, whichever
/// way the local store holds it: as chunks under a stored mapping (how a
/// pulled blob is kept) or as one content row (how a committed blob is
/// kept). At most one stored chunk, or about a megabyte of a row, is
/// resident.
pub(super) enum LocalBlobReader<'a> {
    Chunks(StoredChunkReader<'a>),
    Row(oak_core::StoredBlobReader),
}

impl Read for LocalBlobReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Chunks(reader) => reader.read(buf),
            Self::Row(reader) => reader.read(buf),
        }
    }
}

pub(super) fn open_local_blob<'a>(
    repo: &'a SqliteRepository,
    hash: &Hash,
) -> Result<Option<LocalBlobReader<'a>>> {
    if let Some(mut mapping) = repo.get_blob_chunks(hash)? {
        if !mapping.is_empty() {
            mapping.sort_by_key(|chunk| chunk.offset);
            return Ok(Some(LocalBlobReader::Chunks(StoredChunkReader {
                repo,
                chunks: mapping.into_iter(),
                current: std::io::Cursor::new(Vec::new()),
            })));
        }
    }
    Ok(repo
        .stored_blob_reader(hash)?
        .map(|(_, reader)| LocalBlobReader::Row(reader)))
}

/// Stream a locally held blob and require it to be exactly `size` bytes
/// hashing to `hash`, without holding it in memory.
pub(super) fn verify_local_blob_stream(
    repo: &SqliteRepository,
    hash: &Hash,
    size: u64,
) -> Result<()> {
    let mut reader = open_local_blob(repo, hash)?.ok_or_else(|| {
        OakError::InvalidArgument(format!(
            "push admission phase rejected local blob {hash}: metadata exists but bytes are missing; no remote state was mutated"
        ))
    })?;
    let mut hasher = blake3::Hasher::new();
    let read = std::io::copy(&mut reader, &mut hasher).map_err(|error| {
        OakError::InvalidArgument(format!(
            "push admission phase rejected local blob {hash}: {error}; no remote state was mutated"
        ))
    })?;
    if read != size {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected local blob {hash}: stored size {size} does not match decoded content size {read}; no remote state was mutated"
        )));
    }
    let actual = Hash(hasher.finalize().to_hex().to_string());
    if &actual != hash {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected local blob {hash}: content hash mismatch (decoded bytes hash to {actual}); no remote state was mutated"
        )));
    }
    Ok(())
}

/// The one chunk mapping (`crate::transfer`) of a locally held blob, cut
/// lazily from the local store: one chunk's bytes at a time. However the
/// blob is stored — a content row, or chunks cut by some earlier transfer —
/// the bytes are streamed through the mapping function, so the mapping on
/// the wire depends on the bytes alone and nothing is written locally. The
/// stream ends with an error unless the bytes were exactly `size` long and
/// hash to `hash`.
pub(super) struct LocalBlobChunks<'a> {
    pub(super) mapping: Box<dyn Iterator<Item = Result<(ChunkRef, Vec<u8>)>> + Send + 'a>,
    pub(super) hasher: blake3::Hasher,
    pub(super) hash: Hash,
    pub(super) finished: bool,
}

impl<'a> LocalBlobChunks<'a> {
    pub(super) fn open(repo: &'a SqliteRepository, hash: &Hash, size: u64) -> Result<Self> {
        let reader = open_local_blob(repo, hash)?.ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "push admission phase lost staged blob {hash}; no branch state was mutated"
            ))
        })?;
        Ok(Self {
            mapping: Box::new(transfer::map_blob_reader(size, reader)),
            hasher: blake3::Hasher::new(),
            hash: hash.clone(),
            finished: false,
        })
    }
}

impl Iterator for LocalBlobChunks<'_> {
    type Item = Result<(ChunkRef, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        let unreadable = |hash: &Hash, detail: String| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected local blob {hash}: {detail}; no branch state was mutated"
            ))
        };
        match self.mapping.next() {
            Some(Ok((chunk, bytes))) => {
                self.hasher.update(&bytes);
                Some(Ok((chunk, bytes)))
            }
            Some(Err(error)) => {
                self.finished = true;
                Some(Err(unreadable(&self.hash, error.to_string())))
            }
            None => {
                self.finished = true;
                let actual = Hash(self.hasher.finalize().to_hex().to_string());
                (actual != self.hash).then(|| {
                    Err(unreadable(
                        &self.hash,
                        format!("content hash mismatch (decoded bytes hash to {actual})"),
                    ))
                })
            }
        }
    }
}

/// The chunk mapping of a locally held content-defined blob, as references
/// only (one streaming pass, nothing retained but the references).
pub(super) fn local_blob_mapping(
    repo: &SqliteRepository,
    hash: &Hash,
    size: u64,
) -> Result<Vec<ChunkRef>> {
    LocalBlobChunks::open(repo, hash, size)?
        .map(|chunk| chunk.map(|(chunk_ref, _)| chunk_ref))
        .collect()
}

/// Whether `blob` is a content-defined blob still to be mapped: it carries
/// neither inline bytes nor chunk references, and its bytes are streamed
/// from the local store when its chunks are needed.
pub(super) fn is_deferred(blob: &BlobData) -> bool {
    blob.chunks.is_empty() && transfer::is_content_defined(blob.size)
}

/// Give every outgoing blob its wire shape under the one chunk mapping
/// (`crate::transfer`). Every transport's blobs pass through here, so the
/// shape depends on the bytes alone:
///
/// - a content-defined blob (at or above the large-file threshold) always
///   travels as its FastCDC chunks — never inline, never as one chunk. Its
///   bytes are not loaded here: a [`PreparedChunk::Blob`] source cuts them
///   from the local store while they upload;
/// - a smaller blob is one chunk that is the blob itself. It stays inline in
///   the request unless the inline total would approach the request-body
///   envelope, in which case that same single chunk goes through the chunk
///   endpoints instead.
pub(super) fn map_outgoing_blobs(
    blobs: &mut [BlobData],
    sources: &mut Vec<PreparedChunk>,
    framed: bool,
) -> Result<()> {
    // In JSON a Vec<u8> is a number array, so 15 MiB raw is already close to
    // the hosted request-body envelope. A framed body carries the bytes.
    let max_inline_bytes: u64 = if framed {
        FRAMED_PUBLICATION_BYTES
    } else {
        15 * 1024 * 1024
    };
    let total_inline: u64 = blobs
        .iter()
        .filter(|blob| !transfer::is_content_defined(blob.size))
        .map(|blob| blob.content.len() as u64)
        .sum();
    let spill_small_blobs = total_inline > max_inline_bytes;
    for blob in blobs {
        if !blob.chunks.is_empty() {
            continue;
        }
        if transfer::is_content_defined(blob.size) {
            // Never inline: whatever loaded these bytes, the local store
            // still holds them and the upload streams them from there.
            blob.content = Vec::new();
            sources.push(PreparedChunk::Blob {
                hash: Hash::from_hex(&blob.hash)?,
                size: blob.size,
            });
            continue;
        }
        if blob.content.is_empty() || !spill_small_blobs {
            continue;
        }
        let data = std::mem::take(&mut blob.content);
        for (chunk_ref, bytes) in transfer::map_blob(&data)? {
            sources.push(PreparedChunk::Buffered(chunk_ref.clone(), bytes));
            blob.chunks.push(chunk_ref);
        }
    }
    Ok(())
}

/// Prove, before any remote mutation, the exact chunk mapping every chunked
/// blob of a staged batch will be published with. A content-defined blob's
/// mapping is computed here in one streaming pass over the local store
/// (verifying its bytes against its hash); the upload later cuts the same
/// bytes with the same function and is checked against it.
pub(super) fn prepare_staged_mapping_proofs(
    repo: &SqliteRepository,
    blobs: &mut [BlobData],
) -> Result<()> {
    for blob in blobs.iter_mut() {
        if is_deferred(blob) {
            if blob.size > oak_core::protocol::MAPPING_PROOF_MAX_BLOB_BYTES {
                return Err(OakError::InvalidArgument(format!(
                    "push admission phase rejected blob {}: declared size {} exceeds async_v1 per-blob limit {}; no remote state was mutated",
                    blob.hash,
                    blob.size,
                    oak_core::protocol::MAPPING_PROOF_MAX_BLOB_BYTES
                )));
            }
            blob.chunks = local_blob_mapping(repo, &Hash::from_hex(&blob.hash)?, blob.size)
                .map_err(|error| match error {
                    OakError::InvalidArgument(detail) => OakError::InvalidArgument(
                        detail
                            .replace("no branch state was mutated", "no remote state was mutated"),
                    ),
                    other => other,
                })?;
        }
        if blob.chunks.is_empty() {
            continue;
        }
        // The one chunk mapping keeps every chunk far below these limits
        // for any blob async_v1 admits; a mapping outside them is refused,
        // never re-cut into a transport-specific shape.
        if blob.chunks.len() > oak_core::protocol::MAPPING_PROOF_MAX_BLOB_CHUNK_REFS
            || blob
                .chunks
                .iter()
                .any(|chunk| chunk.size as u64 > oak_core::protocol::MAPPING_PROOF_MAX_CHUNK_BYTES)
        {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected blob {}: its chunk mapping exceeds async_v1's per-blob limits; no remote state was mutated",
                blob.hash
            )));
        }
    }
    Ok(())
}

pub(super) fn preflight_staged_blob_batches(
    repo: &SqliteRepository,
    blobs: Vec<PlannedBlob>,
) -> Result<Vec<Vec<PlannedBlob>>> {
    let batches = split_staged_blob_batches(blobs)?;
    for batch in &batches {
        let mut objects = materialize_planned_blob_batch(repo, batch.clone())?;
        map_outgoing_blobs(&mut objects.blobs, &mut objects.chunks, false)?;
        prepare_staged_mapping_proofs(repo, &mut objects.blobs)?;
    }
    Ok(batches)
}

pub(super) fn split_staged_blob_batches(blobs: Vec<PlannedBlob>) -> Result<Vec<Vec<PlannedBlob>>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0u64;
    let mut current_metadata = 0usize;
    let mut current_chunk_refs = 0usize;
    for blob in blobs {
        let metadata = blob
            .hash
            .as_str()
            .len()
            .saturating_add(16)
            .saturating_add(blob.chunk_refs.saturating_mul(64 + 16));
        if blob.size > STAGED_MAX_BLOB_BYTES
            || metadata > STAGED_MAX_METADATA_BYTES
            || blob.chunk_refs > oak_core::protocol::STAGED_MAX_CHUNK_REFS
        {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected blob {} because it exceeds one staged-v1 admission envelope; no remote state was mutated",
                blob.hash
            )));
        }
        if !current.is_empty()
            && (current.len() == STAGED_MAX_BLOBS.min(oak_core::protocol::MAPPING_PROOF_MAX_BLOBS)
                || current_bytes.saturating_add(blob.size)
                    > STAGED_CLIENT_BLOB_BATCH_BYTES.min(STAGED_MAX_BLOB_BYTES)
                || current_metadata.saturating_add(metadata) > STAGED_MAX_METADATA_BYTES
                || current_chunk_refs.saturating_add(blob.chunk_refs)
                    > oak_core::protocol::MAPPING_PROOF_MAX_SET_CHUNK_REFS)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
            current_metadata = 0;
            current_chunk_refs = 0;
        }
        current_bytes = current_bytes.saturating_add(blob.size);
        current_metadata = current_metadata.saturating_add(metadata);
        current_chunk_refs = current_chunk_refs.saturating_add(blob.chunk_refs);
        current.push(blob);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Ok(batches)
}

/// The verified bytes of a small (not content-defined) locally held blob,
/// whether the local store keeps it as a content row or as chunks. `None`
/// when the local store does not hold its bytes.
pub(super) fn load_small_local_blob(
    repo: &SqliteRepository,
    hash: &Hash,
    size: u64,
) -> Result<Option<Vec<u8>>> {
    let content = if repo
        .get_blob_chunks(hash)?
        .is_some_and(|mapping| !mapping.is_empty())
    {
        let mut content = Vec::with_capacity(size as usize);
        let Some(mut reader) = open_local_blob(repo, hash)? else {
            return Ok(None);
        };
        reader.read_to_end(&mut content).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected local blob {hash}: {error}; no remote state was mutated"
            ))
        })?;
        content
    } else {
        match repo.get_blob(hash)? {
            Some(blob) => blob.content,
            None => return Ok(None),
        }
    };
    let blob = Blob {
        hash: hash.clone(),
        content,
        size,
    };
    admit_local_blob(&blob, hash)?;
    Ok(Some(blob.content))
}

/// Admit one locally held blob for sending and queue it in the shape
/// `map_outgoing_blobs` expects: a small blob with its verified bytes, a
/// content-defined blob with none (its bytes are streamed and hashed here,
/// unless the planner already did, and again while its chunks upload).
/// `None` when the local store does not hold the blob.
pub(super) fn admit_outgoing_blob(
    repo: &SqliteRepository,
    hash: &Hash,
    admitted_by_plan: bool,
) -> Result<Option<BlobData>> {
    let Some(size) = repo.get_blob_size(hash)? else {
        return Ok(None);
    };
    let content = if transfer::is_content_defined(size) {
        if !admitted_by_plan {
            verify_local_blob_stream(repo, hash, size)?;
        }
        Vec::new()
    } else {
        match load_small_local_blob(repo, hash, size)? {
            Some(content) => content,
            None => return Ok(None),
        }
    };
    Ok(Some(BlobData {
        hash: hash.to_string(),
        content,
        size,
        chunks: Vec::new(),
    }))
}

pub(super) fn materialize_planned_blob_batch(
    repo: &SqliteRepository,
    planned: Vec<PlannedBlob>,
) -> Result<PreplannedObjects> {
    let mut blobs = Vec::with_capacity(planned.len());
    for descriptor in planned {
        let content = if transfer::is_content_defined(descriptor.size) {
            // Admitted (streamed and hashed) when the operation was planned;
            // its bytes stay in the local store until its chunks upload.
            Vec::new()
        } else {
            load_small_local_blob(repo, &descriptor.hash, descriptor.size)?.ok_or_else(|| {
                OakError::InvalidArgument(format!(
                    "push admission phase lost staged blob {}; no remote state was mutated",
                    descriptor.hash
                ))
            })?
        };
        blobs.push(BlobData {
            hash: descriptor.hash.to_string(),
            content,
            size: descriptor.size,
            chunks: Vec::new(),
        });
    }
    Ok(PreplannedObjects {
        trees: Vec::new(),
        blobs,
        chunks: Vec::new(),
    })
}

pub(super) fn materialize_next_staged_tree_batch(
    repo: &SqliteRepository,
    pending: &mut std::collections::VecDeque<Hash>,
) -> Result<Option<PreplannedObjects>> {
    let mut trees = Vec::new();
    let mut entries = 0usize;
    let mut metadata = 0usize;
    while let Some(hash) = pending.front() {
        let tree = repo.get_tree(hash)?.ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "push admission phase lost staged tree {hash}; no remote state was mutated"
            ))
        })?;
        let wire = oak_core::protocol::tree_to_wire(&tree);
        oak_core::protocol::tree_data_to_core(&wire).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected staged tree {hash}: {error}; no remote state was mutated"
            ))
        })?;
        let next_entries = tree.entries.len();
        let next_metadata = oak_core::protocol::staged_tree_metadata_bytes(&wire);
        if next_entries > STAGED_MAX_TREE_ENTRIES || next_metadata > STAGED_MAX_METADATA_BYTES {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected tree {hash} because it exceeds one staged-v1 admission envelope; no remote state was mutated"
            )));
        }
        if !trees.is_empty()
            && (trees.len() == STAGED_MAX_TREES
                || entries.saturating_add(next_entries) > STAGED_MAX_TREE_ENTRIES
                || metadata.saturating_add(next_metadata) > STAGED_MAX_METADATA_BYTES)
        {
            break;
        }
        pending.pop_front();
        entries = entries.saturating_add(next_entries);
        metadata = metadata.saturating_add(next_metadata);
        trees.push(wire);
    }
    Ok((!trees.is_empty()).then_some(PreplannedObjects {
        trees,
        blobs: Vec::new(),
        chunks: Vec::new(),
    }))
}

#[cfg(test)]
pub(super) fn split_staged_tree_batches_with_limits(
    trees: Vec<TreeData>,
    max_trees: usize,
    max_entries: usize,
    max_metadata: usize,
) -> Result<Vec<PreplannedObjects>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_entries = 0usize;
    let mut current_metadata = 0usize;
    for tree in trees {
        let entries = tree.entries.len();
        let metadata = wire_size(&tree)?;
        if entries > max_entries || metadata > max_metadata {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected tree {} because it exceeds one staged-v1 admission envelope; no remote state was mutated",
                tree.hash
            )));
        }
        if !current.is_empty()
            && (current.len() == max_trees
                || current_entries.saturating_add(entries) > max_entries
                || current_metadata.saturating_add(metadata) > max_metadata)
        {
            batches.push(PreplannedObjects {
                trees: std::mem::take(&mut current),
                blobs: Vec::new(),
                chunks: Vec::new(),
            });
            current_entries = 0;
            current_metadata = 0;
        }
        current_entries = current_entries.saturating_add(entries);
        current_metadata = current_metadata.saturating_add(metadata);
        current.push(tree);
    }
    if !current.is_empty() {
        batches.push(PreplannedObjects {
            trees: current,
            blobs: Vec::new(),
            chunks: Vec::new(),
        });
    }
    Ok(batches)
}
