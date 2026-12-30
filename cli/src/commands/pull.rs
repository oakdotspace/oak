use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use oak_core::{
    reassemble_chunks, Blob, Branch, BranchStatus, ChunkInfo, CloseReason, Commit, Hash,
    MetadataKey, OakError, Result, SparseCone,
};
use oak_core::{Repository, SqliteRepository};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::materialize::MissingBlobs;
use crate::output;
use crate::workdir_lock::WorkdirLock;

/// The `t` capability-token query parameter of a per-chunk CDN download URL
/// (`{base}/ws/{org}/chunks/{hash}?t={org}.{exp}.{hash}.{sig}`).
fn chunk_url_token(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .query_pairs()
        .find(|(key, _)| key == "t")
        .map(|(_, value)| value.into_owned())
        .filter(|token| !token.is_empty())
}

/// Request body for one chunk-batch POST: `{"hashes": [...]}`, plus a
/// parallel `"tokens"` array — each chunk's own per-chunk token, taken from
/// its download URL — when every hash in the group has one. Scoped servers
/// mint the batch URL without a `?t=`, so the Worker authorizes each chunk
/// from these; if any hash lacks a token the field is omitted and the batch
/// URL's own token (older servers) applies. Old Workers ignore the field.
fn chunk_batch_body(
    group: &[String],
    urls: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    let tokens: Option<Vec<String>> = group
        .iter()
        .map(|hash| urls.get(hash).and_then(|url| chunk_url_token(url)))
        .collect();
    match tokens {
        Some(tokens) => serde_json::json!({ "hashes": group, "tokens": tokens }),
        None => serde_json::json!({ "hashes": group }),
    }
}

/// Default number of concurrent chunk downloads.
///
/// Symmetric to uploads: each chunk is a separate GET whose throughput is
/// per-connection limited, and the default `reqwest::Client` would multiplex
/// every concurrent GET onto a single HTTP/2 connection whose ~64 KB
/// flow-control window caps aggregate throughput. A repo with thousands of
/// small files clones as thousands of tiny per-chunk GETs, so concurrency
/// matters. Override with `OAK_DOWNLOAD_CONCURRENCY`.
const DEFAULT_CONCURRENT_DOWNLOADS: usize = 32;

/// Resolve the chunk-download concurrency, honoring `OAK_DOWNLOAD_CONCURRENCY`.
pub(crate) fn max_concurrent_downloads() -> usize {
    std::env::var("OAK_DOWNLOAD_CONCURRENCY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_CONCURRENT_DOWNLOADS)
}

/// HTTP/1.1 client dedicated to concurrent chunk downloads, so each download
/// gets its own pooled connection (and its own flow-control window) instead of
/// being multiplexed onto one throttled HTTP/2 connection — the download
/// counterpart of the upload client in `push.rs`.
pub(crate) fn download_client(concurrency: usize) -> reqwest::Client {
    crate::http::ensure_crypto_provider();
    crate::http::stall_bounds(reqwest::Client::builder())
        .user_agent(crate::http::USER_AGENT)
        .http1_only()
        .pool_max_idle_per_host(concurrency)
        .tcp_nodelay(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| crate::http::api_client())
}

/// Below this size a chunk is fetched via the CDN Worker's batch endpoint
/// rather than its own GET. Matches the upload-side small/large split
/// (`push.rs`) and the FastCDC minimum, so genuine CDC chunks (always larger)
/// keep their own cache-fronted GET while the many tiny self-chunk blobs batch.
pub(crate) const SMALL_CHUNK_THRESHOLD: u64 = 256 * 1024;

/// Chunks per batch-download request. The CDN reads each cold
/// chunk from storage and caps how many it reads per request; past the cap it
/// drops the rest of the batch, and those fall to the slow per-chunk recovery
/// path. Stay comfortably under that cap (50).
pub(crate) const BATCH_DOWNLOAD_SIZE: usize = 40;

/// Batches of small chunks in flight at once (or fewer, when
/// `OAK_DOWNLOAD_CONCURRENCY` is lower).
const MAX_CONCURRENT_BATCHES: usize = 24;

/// Hashes per `chunks/download` request, and requests at once.
const DOWNLOAD_PAGE_HASHES: usize = 10_000;
const DOWNLOAD_PAGES_AT_ONCE: usize = 4;

/// Bytes to ask the server for in the first round, while it isn't known
/// whether it answers with URLs or with the content itself.
const FIRST_ROUND_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes in each later round when it answers with URLs, few enough that a slow
/// connection fetches them all before the URLs expire.
const URL_ROUND_BYTES: u64 = 512 * 1024 * 1024;

/// What is left of a download, handed out in rounds: each is asked for only
/// once the one before it is stored, so a download of any size neither
/// outlives its URLs nor has to fit in memory.
pub(crate) struct DownloadRounds<'a> {
    left: &'a [String],
    sizes: &'a std::collections::HashMap<String, u32>,
    limit: u64,
}

impl<'a> DownloadRounds<'a> {
    pub(crate) fn new(
        hashes: &'a [String],
        sizes: &'a std::collections::HashMap<String, u32>,
    ) -> Self {
        Self {
            left: hashes,
            sizes,
            limit: FIRST_ROUND_BYTES,
        }
    }

    /// The next hashes to ask for: at least one, whatever its size.
    pub(crate) fn next_round(&mut self) -> Option<&'a [String]> {
        let mut bytes = 0;
        let fits = self
            .left
            .iter()
            .take_while(|hash| {
                bytes += u64::from(*self.sizes.get(*hash).unwrap_or(&0));
                bytes <= self.limit
            })
            .count();
        let (round, left) = self.left.split_at(fits.max(1).min(self.left.len()));
        self.left = left;
        (!round.is_empty()).then_some(round)
    }

    /// Size later rounds by whether this one's answer carried content.
    pub(crate) fn answered(&mut self, with_content: bool) {
        self.limit = if with_content {
            FIRST_ROUND_BYTES
        } else {
            URL_ROUND_BYTES
        };
    }
}

#[cfg(test)]
mod download_round_tests {
    use super::*;

    #[test]
    fn rounds_cover_everything_in_order_within_their_limit() {
        let names = |count: usize| (0..count).map(|i| i.to_string()).collect::<Vec<_>>();
        let hashes = names(10);
        let chunk = (FIRST_ROUND_BYTES / 4) as u32;
        let mut sizes: std::collections::HashMap<String, u32> =
            hashes.iter().map(|hash| (hash.clone(), chunk)).collect();

        let mut rounds = DownloadRounds::new(&hashes, &sizes);
        assert_eq!(rounds.next_round().unwrap(), &hashes[..4]);
        rounds.answered(true);
        assert_eq!(rounds.next_round().unwrap(), &hashes[4..8]);
        rounds.answered(false);
        assert_eq!(rounds.next_round().unwrap(), &hashes[8..]);
        assert!(rounds.next_round().is_none());

        // One larger than a round still goes, alone.
        sizes.insert("0".into(), u32::MAX);
        let mut rounds = DownloadRounds::new(&hashes, &sizes);
        assert_eq!(rounds.next_round().unwrap(), &hashes[..1]);
        assert_eq!(rounds.next_round().unwrap(), &hashes[1..5]);
    }
}

/// A decoded chunk batch: `(hash, bytes)` pairs.
pub(crate) type ChunkBatch = Vec<(String, Vec<u8>)>;

/// Decode the length-framed body returned by the CDN Worker's batch endpoint:
/// `[u32 BE hash_len][hash utf8][u32 BE data_len][data]` per entry. Mirror of
/// the server/Worker encoder; tolerant of a partial trailing frame only by
/// erroring rather than panicking.
pub(crate) fn decode_chunk_batch(body: &[u8]) -> Result<ChunkBatch> {
    fn read_u32(body: &[u8], pos: usize) -> Result<usize> {
        let end = pos
            .checked_add(4)
            .filter(|&e| e <= body.len())
            .ok_or_else(|| OakError::Server("truncated chunk batch (length prefix)".into()))?;
        Ok(u32::from_be_bytes(body[pos..end].try_into().unwrap()) as usize)
    }

    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let hash_len = read_u32(body, pos)?;
        pos += 4;
        let hash_end = pos
            .checked_add(hash_len)
            .filter(|&e| e <= body.len())
            .ok_or_else(|| OakError::Server("truncated chunk batch (hash)".into()))?;
        let hash = String::from_utf8(body[pos..hash_end].to_vec())
            .map_err(|_| OakError::Server("invalid hash in chunk batch".into()))?;
        pos = hash_end;

        let data_len = read_u32(body, pos)?;
        pos += 4;
        let data_end = pos
            .checked_add(data_len)
            .filter(|&e| e <= body.len())
            .ok_or_else(|| OakError::Server("truncated chunk batch (data)".into()))?;
        out.push((hash, body[pos..data_end].to_vec()));
        pos = data_end;
    }
    Ok(out)
}

/// Fetch one chunk's raw (possibly zstd-compressed) bytes from its single-chunk
/// CDN GET URL, retrying a few times on transient failure. This is the fallback
/// path when a bulk batch request fails (e.g. the CDN returns a 5xx): rather than aborting the whole pull, each chunk
/// in the failed batch is fetched individually, which the Worker serves one R2
/// read at a time. Returns the raw bytes; the caller `chunk_decode`s them.
async fn fetch_chunk_via_url(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    const ATTEMPTS: usize = 3;
    let mut last_err = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            let wait = std::time::Duration::from_millis(200 * attempt as u64);
            tokio::time::sleep(crate::test_waits::scaled(wait)).await;
        }
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                match crate::http::bytes_capped(resp, crate::http::chunk_download_cap(0), "chunk")
                    .await
                {
                    Ok(b) => return Ok(b),
                    // Too large is not transient: don't retry it.
                    Err(e @ OakError::Server(_)) => return Err(e),
                    Err(e) => last_err = e.to_string(),
                }
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                last_err = format!("{status}: {body}");
                // A 404 means the object is genuinely absent (not transient), so
                // retrying won't help — give up on this chunk immediately.
                if status == reqwest::StatusCode::NOT_FOUND {
                    break;
                }
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(OakError::Server(format!(
        "single-chunk fallback GET failed: {last_err}"
    )))
}

/// Commit the bulk-import transaction roughly every this many bytes of
/// chunk/blob content, so a large clone doesn't hold its entire dataset in
/// the WAL before the first commit. Flushing is cheap under
/// `synchronous=NORMAL`, so this only bounds transient WAL size; it doesn't
/// reintroduce a per-object fsync.
const BULK_FLUSH_BYTES: u64 = 64 * 1024 * 1024;

/// Validate one untrusted blob-to-chunk descriptor before any of its objects
/// are persisted. Wire order is canonical order: offsets must begin at zero
/// and advance exactly by each preceding chunk's declared length.
pub(crate) fn validate_blob_mapping_descriptor<'a>(
    blob_hash: &str,
    blob_size: u64,
    chunks: impl IntoIterator<Item = (&'a str, u64, u64)>,
) -> Result<(Hash, Vec<ChunkInfo>)> {
    let blob_hash = Hash::from_hex(blob_hash)
        .map_err(|error| OakError::Server(format!("invalid blob hash in mapping: {error}")))?;
    if blob_hash.kind() != oak_core::HashKind::Blake3 {
        return Err(OakError::Server(format!(
            "blob mapping uses non-canonical content hash {blob_hash}"
        )));
    }
    let supplied: Vec<_> = chunks.into_iter().collect();
    if blob_hash == Blob::empty_hash() && blob_size == 0 {
        if supplied.is_empty() {
            return Ok((blob_hash, Vec::new()));
        }
        if supplied.len() == 1 {
            let (hash, offset, size) = supplied[0];
            let hash = Hash::from_hex(hash).map_err(|error| {
                OakError::Server(format!(
                    "empty blob has invalid sentinel chunk hash: {error}"
                ))
            })?;
            if hash == blob_hash && offset == 0 && size == 0 {
                return Ok((blob_hash, Vec::new()));
            }
        }
        return Err(OakError::Server(
            "empty blob has a non-canonical chunk mapping".to_string(),
        ));
    }
    let mut raw = Vec::new();
    let mut expected_offset = 0u64;
    let mut summed_size = 0u64;
    for (chunk_hash, offset, size) in supplied {
        let chunk_hash = Hash::from_hex(chunk_hash).map_err(|error| {
            OakError::Server(format!(
                "blob {blob_hash} has invalid chunk hash in mapping: {error}"
            ))
        })?;
        if chunk_hash.kind() != oak_core::HashKind::Blake3 {
            return Err(OakError::Server(format!(
                "blob {blob_hash} mapping uses non-canonical chunk hash {chunk_hash}"
            )));
        }
        if size == 0 {
            return Err(OakError::Server(format!(
                "blob {blob_hash} has a zero-length chunk in its mapping"
            )));
        }
        if offset != expected_offset {
            return Err(OakError::Server(format!(
                "blob {blob_hash} has non-contiguous chunk offset {offset}; expected {expected_offset}"
            )));
        }
        expected_offset = expected_offset
            .checked_add(size)
            .ok_or_else(|| OakError::Server(format!("blob {blob_hash} chunk offsets overflow")))?;
        summed_size = summed_size
            .checked_add(size)
            .ok_or_else(|| OakError::Server(format!("blob {blob_hash} chunk sizes overflow")))?;
        raw.push((chunk_hash, offset, size));
    }

    if raw.is_empty() {
        return Err(OakError::Server(format!(
            "blob {blob_hash} has no chunk refs"
        )));
    }
    if expected_offset != blob_size || summed_size != blob_size {
        return Err(OakError::Server(format!(
            "blob {blob_hash} chunk mapping covers {expected_offset} bytes (sum {summed_size}), expected {blob_size}"
        )));
    }

    let chunks = raw
        .into_iter()
        .map(|(hash, offset, size)| {
            Ok(ChunkInfo {
                hash,
                offset,
                length: u32::try_from(size).map_err(|_| {
                    OakError::Server(format!(
                        "blob {blob_hash} chunk length {size} exceeds the wire range"
                    ))
                })?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((blob_hash, chunks))
}

pub(crate) fn validate_fetched_chunk(
    blob_hash: &Hash,
    chunk: &ChunkInfo,
    content: &[u8],
) -> Result<()> {
    if content.len() as u64 != chunk.length as u64 {
        return Err(OakError::Server(format!(
            "blob {blob_hash} chunk {} has fetched size {}, expected {}",
            chunk.hash,
            content.len(),
            chunk.length
        )));
    }
    let actual = oak_core::hash_bytes(content);
    if actual != chunk.hash {
        return Err(OakError::Server(format!(
            "blob {blob_hash} chunk {} fetched bytes hash to {actual}",
            chunk.hash
        )));
    }
    Ok(())
}

// Wire protocol types come from `oak_core::protocol` (the single source of
// truth shared with the hosted server), aliased to the names
// this module has always used. `BlobData` is re-exported because `repo.rs`'s
// clone path imports it via `super::pull::BlobData` and shares
// `fetch_and_store_blobs`.
pub use oak_core::protocol::BlobData;
use oak_core::protocol::{
    BranchPullData as BranchData, BranchRenameData, ChunkDownloadResponse, CommitData,
    PullResponse, TreeData,
};

pub(crate) fn wire_to_core_tree(td: &TreeData) -> oak_core::Result<oak_core::Tree> {
    oak_core::protocol::tree_data_to_core(td)
        .map_err(|e| OakError::Server(format!("invalid tree object from server: {e}")))
}

fn branch_from_pull_data(br_data: &BranchData) -> Result<Branch> {
    let status = BranchStatus::from_db_str(&br_data.status);
    let created_at = chrono::DateTime::parse_from_rfc3339(&br_data.created_at)
        .map_err(|e| OakError::Database(e.to_string()))?
        .with_timezone(&chrono::Utc);

    Ok(Branch {
        name: br_data.name.clone(),
        description: br_data.description.clone(),
        parent_branch: br_data.parent_branch.clone(),
        status,
        close_reason: br_data
            .close_reason
            .as_deref()
            .map(CloseReason::parse)
            .transpose()?,
        created_at,
    })
}

pub(crate) fn commit_from_pull_data(commit_data: &CommitData) -> Result<Commit> {
    oak_core::protocol::commit_data_to_core(commit_data)
        .map_err(|e| OakError::Server(format!("invalid commit object from server: {e}")))
}

pub(crate) fn response_head_for_branch(
    pull_resp: &PullResponse,
    requested_branch: Option<&str>,
) -> Result<Option<(String, Hash)>> {
    let Some(head_str) = pull_resp.head.as_deref() else {
        return Ok(None);
    };
    let head = Hash::from_hex(head_str).map_err(|e| {
        OakError::Server(format!(
            "invalid response head from server {head_str:?}: {e}"
        ))
    })?;
    let branch_name = requested_branch
        .map(str::to_string)
        .or_else(|| pull_resp.branch.as_ref().map(|b| b.name.clone()))
        .or_else(|| {
            pull_resp
                .branches
                .iter()
                .find(|b| b.name == oak_core::DEFAULT_BRANCH)
                .map(|b| b.name.clone())
        });
    Ok(branch_name.map(|name| (name, head)))
}

/// Which of a pull's missing content the head of `branch` may not have.
/// Everything, for `main` or an unnamed branch: the server never removes what
/// `main` has. Another open branch can still have a file that was removed with
/// `oak forget`, which arrives as retention-expired; the checkout leaves it
/// out, as it does in an old commit.
pub(crate) fn never_at_head(
    declared: &[oak_core::protocol::MissingContentData],
    branch: Option<&str>,
) -> Result<std::collections::HashSet<String>> {
    match branch {
        Some(name) if name != oak_core::DEFAULT_BRANCH => {
            Ok(super::repo::split_pull_missing_content(declared)?.0)
        }
        _ => super::repo::parse_pull_missing_content(declared),
    }
}

/// Defense-in-depth for the historical-only known-loss contract. The hosted
/// server proves that no published branch head contains a declared lost blob;
/// the client independently proves the selected response head before it
/// records the disposition or publishes any local refs.
pub(crate) fn validate_known_loss_absent_from_selected_head(
    repo: &SqliteRepository,
    pull_resp: &PullResponse,
    selected_head: Option<&Hash>,
    known_lost: &std::collections::HashSet<String>,
) -> Result<()> {
    if known_lost.is_empty() {
        return Ok(());
    }
    let head = selected_head.ok_or_else(|| {
        OakError::Server(
            "report_v1 returned missing content without a selected response head".to_string(),
        )
    })?;
    let commit = if let Some(wire) = pull_resp
        .commits
        .iter()
        .find(|commit| commit.hash == head.0)
    {
        commit_from_pull_data(wire)?
    } else {
        repo.get_commit(head)?.ok_or_else(|| {
            OakError::Server(format!(
                "report_v1 could not prove selected head {head} before publishing refs"
            ))
        })?
    };

    let mut response_trees = std::collections::HashMap::with_capacity(pull_resp.trees.len());
    for wire in &pull_resp.trees {
        let tree = wire_to_core_tree(wire)?;
        response_trees.insert(tree.hash.clone(), tree);
    }
    let mut pending = vec![commit.manifest_hash];
    let mut visited = std::collections::HashSet::new();
    while let Some(hash) = pending.pop() {
        if !visited.insert(hash.clone()) {
            continue;
        }
        let tree = match response_trees.get(&hash) {
            Some(tree) => tree.clone(),
            None => repo.get_tree(&hash)?.ok_or_else(|| {
                OakError::Server(format!(
                    "report_v1 selected head references missing tree {hash}"
                ))
            })?,
        };
        for entry in tree.entries {
            match entry.kind {
                oak_core::TreeEntryKind::Blob if known_lost.contains(entry.hash.as_str()) => {
                    return Err(OakError::Server(format!(
                        "report_v1 rejected missing blob {} because it is reachable from selected head {head}",
                        entry.hash
                    )));
                }
                oak_core::TreeEntryKind::Tree => pending.push(entry.hash),
                oak_core::TreeEntryKind::Blob => {}
            }
        }
    }
    Ok(())
}

/// Helper to add auth header to a request builder
fn with_auth(builder: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    if let Some(key) = api_key {
        builder.header("authorization", format!("Bearer {key}"))
    } else {
        builder
    }
}

/// Fetch every chunk a blob list references and materialize each blob into
/// local SQLite (writing both the `blobs` row and the `blob_chunks`
/// mapping). Shared between `oak pull` and `oak clone` so they go through
/// one wire-and-storage path.
///
/// Missing chunks are downloaded from R2 via presigned URLs (requested
/// from `/api/{owner}/{name}/chunks/download`). Chunks the server inlines
/// (no-R2 deployments) are stored directly. A blob with an empty `chunks`
/// list is rejected — the server should never advertise such a blob, and
/// silently writing empty content here was the bug that caused 256-files-
/// modified clones.
#[derive(Debug, Default)]
pub(crate) struct BlobFetchStats {
    pub(crate) required: std::collections::HashSet<Hash>,
    pub(crate) downloaded: std::collections::HashSet<Hash>,
    pub(crate) valid_before_fetch: std::collections::HashSet<Hash>,
    pub(crate) downloaded_logical_bytes: u64,
}

pub async fn fetch_and_store_blobs(
    repo: &SqliteRepository,
    blobs: &[BlobData],
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    name: &str,
    api_key: Option<&str>,
) -> Result<()> {
    fetch_and_store_blobs_with_stats(
        repo,
        blobs,
        BlobFetchContext {
            client,
            remote,
            owner,
            name,
            api_key,
            emit_human_output: true,
            early: None,
        },
    )
    .await
    .map(|_| ())
}

pub(crate) struct BlobFetchContext<'a> {
    pub(crate) client: &'a reqwest::Client,
    pub(crate) remote: &'a str,
    pub(crate) owner: &'a str,
    pub(crate) name: &'a str,
    pub(crate) api_key: Option<&'a str>,
    pub(crate) emit_human_output: bool,
    /// Write files as they arrive.
    pub(crate) early: Option<&'a Arc<crate::early_files::EarlyFiles>>,
}

/// Stored bytes as they came, checked and ready to keep: on a thread of their
/// own, since decoding and hashing is the work of a download that isn't
/// waiting.
enum Arrived {
    /// A file that is one chunk, kept as its blob.
    File(oak_core::EncodedBlob),
    /// A chunk of a larger file.
    Chunk(oak_core::EncodedBlob),
}

/// What decoding a download needs to know.
struct Arrivals {
    /// Files that are their own single chunk, and their sizes.
    files: std::collections::HashMap<String, u64>,
    early: Option<Arc<crate::early_files::EarlyFiles>>,
}

impl Arrivals {
    fn check(&self, hash: String, stored: Vec<u8>) -> Result<Arrived> {
        let size = self.files.get(&hash).copied();
        let (encoded, content) = check_stored(Hash(hash), stored, size)?;
        if size.is_none() {
            return Ok(Arrived::Chunk(encoded));
        }
        if let Some(early) = &self.early {
            early.write(&encoded.hash, content.as_ref().unwrap_or(&encoded.stored));
        }
        Ok(Arrived::File(encoded))
    }

    async fn check_all(self: &Arc<Self>, files: Vec<(String, Vec<u8>)>) -> Result<Vec<Arrived>> {
        let arrivals = Arc::clone(self);
        // Files of one range are decoded, hashed and (in a clone) written in
        // parallel: written one after another, a clone of many small files
        // waited on creating each of them in turn. `EarlyFiles` bounds how
        // many write at once.
        tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            files
                .into_par_iter()
                .map(|(hash, stored)| arrivals.check(hash, stored))
                .collect()
        })
        .await
        .map_err(|e| OakError::Http(format!("Download task panicked: {e}")))?
    }
}

/// Stored bytes as they came, checked against `hash` (and `size`, when it is
/// known) and kept in that form unless it is larger than the content. The
/// content comes with them when it isn't what is kept.
fn check_stored(
    hash: Hash,
    stored: Vec<u8>,
    size: Option<u64>,
) -> Result<(oak_core::EncodedBlob, Option<Vec<u8>>)> {
    let content = oak_core::chunk_decode(stored.clone(), &hash);
    let actual = oak_core::hash_bytes(&content);
    let length = content.len() as u64;
    if actual != hash || size.is_some_and(|size| size != length) {
        return Err(OakError::InvalidHash(format!(
            "chunk {hash} does not match content hash {actual}"
        )));
    }
    let zstd = stored != content && stored.len() <= content.len();
    Ok(if zstd {
        let encoded = oak_core::EncodedBlob {
            hash,
            size: length,
            zstd,
            stored,
        };
        (encoded, Some(content))
    } else {
        let encoded = oak_core::EncodedBlob {
            hash,
            size: length,
            zstd,
            stored: content,
        };
        (encoded, None)
    })
}

/// Check downloaded chunks of large files, several at once and off the task
/// that waits for the network, ready for `store_encoded_chunks`.
pub(crate) async fn check_chunks(
    chunks: Vec<(String, Vec<u8>)>,
) -> Result<Vec<oak_core::EncodedBlob>> {
    tokio::task::spawn_blocking(move || {
        use rayon::prelude::*;
        chunks
            .into_par_iter()
            .map(|(hash, stored)| Ok(check_stored(Hash(hash), stored, None)?.0))
            .collect()
    })
    .await
    .map_err(|e| OakError::Http(format!("Download task panicked: {e}")))?
}

/// Keep what arrived; returns its content's bytes.
fn store_arrived(repo: &SqliteRepository, arrived: Vec<Arrived>) -> Result<u64> {
    let mut bytes = 0;
    let mut files = Vec::with_capacity(arrived.len());
    let mut chunks = Vec::new();
    for item in arrived {
        match item {
            Arrived::File(file) => {
                bytes += file.size;
                files.push(file);
            }
            Arrived::Chunk(chunk) => {
                bytes += chunk.size;
                chunks.push(chunk);
            }
        }
    }
    repo.store_encoded_chunks(&chunks)?;
    repo.store_encoded_blobs(&files)?;
    Ok(bytes)
}

pub(crate) async fn fetch_and_store_blobs_with_stats(
    repo: &SqliteRepository,
    blobs: &[BlobData],
    context: BlobFetchContext<'_>,
) -> Result<BlobFetchStats> {
    let BlobFetchContext {
        client,
        remote,
        owner,
        name,
        api_key,
        emit_human_output,
        early,
    } = context;
    let validated_mappings: Vec<(Hash, Vec<ChunkInfo>)> = blobs
        .iter()
        .map(|blob| {
            validate_blob_mapping_descriptor(
                &blob.hash,
                blob.size,
                blob.chunks
                    .iter()
                    .map(|chunk| (chunk.hash.as_str(), chunk.offset, u64::from(chunk.size))),
            )
        })
        .collect::<Result<_>>()?;

    // Open the rollback guard only after every descriptor has passed. From
    // this point, corrupt-cache removal, empty-blob synthesis, downloaded
    // chunks, blobs, and replacement mappings are batched. The batch is
    // committed and paused while waiting for downloads, so what a failed run
    // did store stays: checked bytes under their own hash, there for a retry.
    let bulk = super::BulkTxn::begin(repo)?;

    // First, collect all missing chunk hashes across all blobs.
    let mut all_missing_hashes: Vec<String> = Vec::new();
    let mut all_missing_sizes: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();
    let mut stats = BlobFetchStats::default();
    let mut whole_files: std::collections::HashMap<String, u64> = Default::default();

    for (blob_data, (blob_hash, chunks)) in blobs.iter().zip(&validated_mappings) {
        if chunks.is_empty() {
            // The empty blob legitimately has no chunks — push never sends it
            // through the chunk pipeline (`chunk_content(&[])` is empty), so
            // "no chunk refs" is its normal shape, not unreachable bytes. Its
            // content is implied by its hash, so store it and move on.
            if oak_core::ensure_empty_blob(repo, blob_hash)? {
                continue;
            }
            return Err(OakError::Server(format!(
                "The server listed blob {} without saying where its content is, so it can't be downloaded.",
                blob_data.hash
            )));
        }
        for chunk in chunks {
            if stats.required.insert(chunk.hash.clone()) {
                let is_the_file = chunks.len() == 1 && chunk.hash == *blob_hash;
                if chunk_is_present_and_valid(repo, &chunk.hash)?
                    || (is_the_file && repo.has_blob(blob_hash)?)
                {
                    stats.valid_before_fetch.insert(chunk.hash.clone());
                } else {
                    if is_the_file {
                        whole_files.insert(chunk.hash.to_string(), u64::from(chunk.length));
                    }
                    all_missing_hashes.push(chunk.hash.to_string());
                    all_missing_sizes.insert(chunk.hash.to_string(), chunk.length);
                }
            }
        }
    }

    // Batch every per-object write below into one relaxed-durability
    // transaction. Without it each store_chunk / store_blob /
    // store_blob_chunks is its own fsync'd commit (synchronous=FULL in WAL),
    // which is the dominant cost when cloning a repo with many files. The
    // guard rolls the open batch back if any step below errors out.
    let mut bytes_since_flush: u64 = 0;

    if !all_missing_hashes.is_empty() {
        let all_missing_sizes = Arc::new(all_missing_sizes);
        let total_bytes: u64 = all_missing_sizes.values().copied().map(u64::from).sum();
        let pb = indicatif::ProgressBar::new(total_bytes);
        pb.set_style(
            indicatif::ProgressStyle::default_bar()
                .template(
                    "  Downloading [{bar:30.cyan/dim}] {bytes}/{total_bytes} ({bytes_per_sec})",
                )
                .unwrap()
                .progress_chars("━╸─"),
        );

        let concurrency = max_concurrent_downloads();
        let semaphore = Arc::new(Semaphore::new(concurrency));
        // Dedicated HTTP/1.1 client so concurrent chunk GETs each get their own
        // connection instead of being multiplexed (and throttled) onto one
        // shared HTTP/2 connection — see `download_client`.
        let dl_client = download_client(concurrency);
        let arrivals = Arc::new(Arrivals {
            files: whole_files,
            early: early.cloned(),
        });
        let mut rounds = DownloadRounds::new(&all_missing_hashes, &all_missing_sizes);
        while let Some(round) = rounds.next_round() {
            // Other commands may write to this checkout's database while this one
            // waits for the server.
            bulk.pause()?;
            let mut dl_result = ChunkDownloadResponse {
                chunks: Vec::new(),
                batch_url: None,
                restricted: Vec::new(),
                pack_ranges: Vec::new(),
                pack_batch_url: None,
            };
            // The pages are independent, and each is a wait on the server.
            let pages: Vec<_> = round
                .chunks(DOWNLOAD_PAGE_HASHES)
                .map(|page| {
                    let request = with_auth(
                        client
                            .post(format!("{remote}/api/{owner}/{name}/chunks/download"))
                            .json(&serde_json::json!({
                                "hashes": page,
                                "chunk_batch_protocol": oak_core::protocol::CHUNK_BATCH_PROTOCOL,
                                "pack_ranges": oak_core::protocol::PACK_RANGES_PROTOCOL,
                            })),
                        api_key,
                    );
                    async move {
                        let dl_resp = crate::http::send_idempotent_with_retry_until(
                            request,
                            "chunk download metadata",
                            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                        )
                        .await?;
                        if !dl_resp.status().is_success() {
                            return Err(OakError::Server(format!(
                                "Failed to get chunk download info: {}",
                                crate::http::error_text(dl_resp).await
                            )));
                        }
                        dl_resp
                            .json::<ChunkDownloadResponse>()
                            .await
                            .map_err(|e| OakError::Http(e.to_string()))
                    }
                })
                .collect();
            let pages: Vec<ChunkDownloadResponse> = {
                use futures_util::stream::{StreamExt, TryStreamExt};
                futures_util::stream::iter(pages)
                    .buffered(DOWNLOAD_PAGES_AT_ONCE)
                    .try_collect()
                    .await?
            };
            for page in pages {
                if dl_result.batch_url.is_none() {
                    dl_result.batch_url = page.batch_url;
                }
                if dl_result.pack_batch_url.is_none() {
                    dl_result.pack_batch_url = page.pack_batch_url;
                }
                dl_result.chunks.extend(page.chunks);
                dl_result.restricted.extend(page.restricted);
                dl_result.pack_ranges.extend(page.pack_ranges);
            }

            let mut join_set: JoinSet<Result<(Vec<Arrived>, tokio::sync::OwnedSemaphorePermit)>> =
                JoinSet::new();
            let chunk_count = dl_result.chunks.len();
            let inline_count = dl_result
                .chunks
                .iter()
                .filter(|c| {
                    c.content
                        .as_ref()
                        .is_some_and(|content| !content.is_empty())
                })
                .count();
            rounds.answered(inline_count > 0);

            // When the server advertises a batch endpoint (chunk CDN configured),
            // route small chunks through it: one request per `BATCH_DOWNLOAD_SIZE`
            // chunks instead of one cold ~per-request-latency GET each. Large CDC
            // chunks keep their own cache-fronted GET (the RTT amortizes over MBs).
            let batch_url = dl_result.batch_url.clone();
            let mut batch_hashes: Vec<String> = Vec::new();
            // Per-chunk single-GET URLs for the hashes routed to the batch, kept so
            // a failed batch request can fall back to fetching them individually.
            let mut batch_urls: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();

            output::vlog(&format!(
            "pull: downloading {chunk_count} chunk(s) ({inline_count} inline), concurrency={concurrency}, batch_endpoint={}",
            batch_url.is_some()
        ));

            // Files the server keeps packed together come down a range at a
            // time, each range cut into its files (`pack_ranges`).
            let mut range_set: JoinSet<
                Result<(Vec<Arrived>, u64, tokio::sync::OwnedSemaphorePermit)>,
            > = JoinSet::new();
            if !dl_result.pack_ranges.is_empty() {
                output::vlog(&format!(
                    "pull: {} packed file(s) in {} range(s)",
                    dl_result
                        .pack_ranges
                        .iter()
                        .map(|range| range.files.len())
                        .sum::<usize>(),
                    dl_result.pack_ranges.len()
                ));
            }
            let pack_batch_url = dl_result.pack_batch_url.take().map(Arc::<str>::from);
            let range_client = crate::pack_ranges::client_for(
                &dl_result.pack_ranges,
                pack_batch_url.as_deref(),
                remote,
                &dl_client,
            );
            let groups = crate::pack_ranges::plan(
                std::mem::take(&mut dl_result.pack_ranges),
                pack_batch_url.as_deref(),
            );
            for group in groups {
                let client = range_client.clone();
                let sem = semaphore.clone();
                let batch_url = pack_batch_url.clone();
                let arrivals = arrivals.clone();
                let sizes = all_missing_sizes.clone();
                range_set.spawn(async move {
                    // Kept until the files are stored, like a batch's.
                    let permit = sem
                        .acquire_owned()
                        .await
                        .map_err(|e| OakError::Http(e.to_string()))?;
                    let files =
                        crate::pack_ranges::fetch_group(&client, group, batch_url.as_deref())
                            .await?;
                    let bytes = files
                        .iter()
                        .map(|(hash, _)| u64::from(*sizes.get(hash).unwrap_or(&0)))
                        .sum();
                    Ok((arrivals.check_all(files).await?, bytes, permit))
                });
            }

            bulk.resume()?;
            for chunk_info in dl_result.chunks {
                let chunk_size = *all_missing_sizes.get(&chunk_info.hash).unwrap_or(&0) as u64;

                if let Some(content) = chunk_info.content {
                    // R2 chunks may be stored zstd-compressed; decoding (raw passes
                    // through) is part of checking them.
                    let arrived = arrivals.check(chunk_info.hash, content)?;
                    bytes_since_flush += store_arrived(repo, vec![arrived])?;
                    pb.inc(chunk_size);
                    if bytes_since_flush >= BULK_FLUSH_BYTES {
                        bulk.flush()?;
                        bytes_since_flush = 0;
                    }
                } else if batch_url.is_some() && chunk_size < SMALL_CHUNK_THRESHOLD {
                    // Keep the chunk's own GET URL for the per-chunk fallback path.
                    if let Some(durl) = chunk_info.download_url {
                        batch_urls.insert(chunk_info.hash.clone(), durl);
                    }
                    batch_hashes.push(chunk_info.hash);
                } else if let Some(download_url) = chunk_info.download_url {
                    let client = dl_client.clone();
                    let pb = pb.clone();
                    let sem = semaphore.clone();
                    let hash = chunk_info.hash;
                    let arrivals = arrivals.clone();

                    join_set.spawn(async move {
                        let permit = sem
                            .acquire_owned()
                            .await
                            .map_err(|e| OakError::Http(e.to_string()))?;

                        let t_chunk = std::time::Instant::now();
                        let chunk_resp = client
                            .get(&download_url)
                            .send()
                            .await
                            .map_err(|e| OakError::Http(e.to_string()))?;

                        if !chunk_resp.status().is_success() {
                            return Err(OakError::Server(format!(
                                "Failed to download file content: {}",
                                crate::http::error_text(chunk_resp).await
                            )));
                        }

                        // The CDN sets cf-cache-status (HIT/MISS/…) — surfacing it
                        // tells us whether a slow clone is paying cold edge→R2
                        // fetches per chunk (the case the batch endpoint fixes).
                        let cache_status = chunk_resp
                            .headers()
                            .get("cf-cache-status")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("-")
                            .to_string();
                        let chunk_bytes = crate::http::bytes_capped(
                            chunk_resp,
                            crate::http::chunk_download_cap(chunk_size),
                            "chunk",
                        )
                        .await?;
                        let dt = t_chunk.elapsed().as_secs_f64();
                        output::vlog(&format!(
                            "pull: chunk {} ({} B) cf-cache={} in {:.3}s ({:.0} KiB/s)",
                            &hash[..hash.len().min(8)],
                            chunk_bytes.len(),
                            cache_status,
                            dt,
                            (chunk_bytes.len() as f64 / 1024.0) / dt.max(0.001),
                        ));
                        pb.inc(chunk_size);
                        Ok((arrivals.check_all(vec![(hash, chunk_bytes)]).await?, permit))
                    });
                } else {
                    pb.finish_and_clear();
                    return Err(OakError::Server(format!(
                        "No download URL or content for chunk: {}",
                        chunk_info.hash
                    )));
                }
            }

            bulk.pause()?;

            // Spawn the small-chunk batch requests now, BEFORE draining the
            // per-chunk GETs: the two pipelines are independent (disjoint chunk
            // sets, separate semaphores), and running them as sequential phases
            // added the whole batch phase — connection setup to the CDN host
            // included — onto the tail of the slowest per-chunk GET.
            // Each batch keeps its permit until it is stored, so when the local
            // store is the slower side, no more than that many wait in memory.
            let mut batch_set: JoinSet<Result<(Vec<Arrived>, tokio::sync::OwnedSemaphorePermit)>> =
                JoinSet::new();
            if let Some(batch_url) = batch_url {
                if !batch_hashes.is_empty() {
                    output::vlog(&format!(
                        "pull: batching {} small chunk(s), {} per request",
                        batch_hashes.len(),
                        BATCH_DOWNLOAD_SIZE
                    ));
                    // Small files make a batch of a few hundred KB, so a handful at
                    // once leaves most of the link idle between round trips.
                    let batch_sem =
                        Arc::new(Semaphore::new(concurrency.min(MAX_CONCURRENT_BATCHES)));
                    let batch_urls = Arc::new(batch_urls);
                    for group in batch_hashes.chunks(BATCH_DOWNLOAD_SIZE) {
                        let group: Vec<String> = group.to_vec();
                        let client = dl_client.clone();
                        let pb = pb.clone();
                        let sem = batch_sem.clone();
                        let url = batch_url.clone();
                        let sizes = all_missing_sizes.clone();
                        let urls = batch_urls.clone();
                        let arrivals = arrivals.clone();
                        batch_set.spawn(async move {
                            let permit = sem
                                .acquire_owned()
                                .await
                                .map_err(|e| OakError::Http(e.to_string()))?;
                            // The Worker authorizes on capability tokens, no API
                            // key: per-chunk tokens in the body when every chunk's
                            // own URL carries one, else the batch URL's `?t=`.
                            let t = std::time::Instant::now();
                            let body = chunk_batch_body(&group, &urls);
                            let batch_result = async {
                                let resp = client
                                    .post(&url)
                                    .json(&body)
                                    .send()
                                    .await
                                    .map_err(|e| OakError::Http(e.to_string()))?;
                                if !resp.status().is_success() {
                                    return Err(OakError::Server(format!(
                                        "Failed to download chunk batch: {}",
                                        crate::http::error_text(resp).await
                                    )));
                                }
                                // Each frame: two length prefixes, the hash, the data.
                                let cap = group
                                    .iter()
                                    .map(|h| {
                                        crate::http::chunk_download_cap(u64::from(
                                            *sizes.get(h).unwrap_or(&0),
                                        )) + 8
                                            + h.len() as u64
                                    })
                                    .sum();
                                let body =
                                    crate::http::bytes_capped(resp, cap, "chunk batch").await?;
                                decode_chunk_batch(&body)
                            }
                            .await;

                            // The batch endpoint can return HTTP 200 with only a
                            // SUBSET of the requested hashes: each chunk is one R2
                            // read inside the Worker, and a read that throws or
                            // transiently fails is silently omitted from the framed
                            // body (the Worker tolerates it by design). A whole-batch
                            // failure (e.g. a 5xx from the CDN) yields no chunks at all. Either way, recover every
                            // hash the batch didn't return via its own cache-fronted
                            // single-chunk GET — the same path the Worker serves one
                            // R2 read at a time. Without this, omitted chunks slip
                            // through to blob reassembly and surface as the misleading
                            // "Missing chunk after download".
                            let mut decoded = match batch_result {
                                Ok(decoded) => {
                                    output::vlog(&format!(
                                        "pull: batch of {} chunk(s) -> {} returned in {:.3}s",
                                        group.len(),
                                        decoded.len(),
                                        t.elapsed().as_secs_f64(),
                                    ));
                                    decoded
                                }
                                Err(e) => {
                                    output::vlog(&format!(
                                        "pull: batch of {} chunk(s) failed ({e}); \
                                     falling back to per-chunk GETs",
                                        group.len(),
                                    ));
                                    ChunkBatch::new()
                                }
                            };

                            // Account progress for what the batch actually delivered,
                            // then refetch the rest one GET at a time.
                            let got: std::collections::HashSet<&str> =
                                decoded.iter().map(|(h, _)| h.as_str()).collect();
                            pb.inc(
                                group
                                    .iter()
                                    .filter(|h| got.contains(h.as_str()))
                                    .map(|h| *sizes.get(h).unwrap_or(&0) as u64)
                                    .sum::<u64>(),
                            );
                            let missing: Vec<&String> =
                                group.iter().filter(|h| !got.contains(h.as_str())).collect();
                            if !missing.is_empty() {
                                output::vlog(&format!(
                                    "pull: batch omitted {} of {} chunk(s); \
                                 recovering via per-chunk GETs",
                                    missing.len(),
                                    group.len(),
                                ));
                                for hash in missing {
                                    let Some(durl) = urls.get(hash) else {
                                        output::vlog(&format!(
                                            "pull: no single-chunk URL for {}, skipping",
                                            &hash[..hash.len().min(8)]
                                        ));
                                        continue;
                                    };
                                    match fetch_chunk_via_url(&client, durl).await {
                                        Ok(bytes) => {
                                            pb.inc(*sizes.get(hash).unwrap_or(&0) as u64);
                                            decoded.push((hash.clone(), bytes));
                                        }
                                        Err(e) => output::vlog(&format!(
                                            "pull: fallback GET for {} failed: {e}",
                                            &hash[..hash.len().min(8)]
                                        )),
                                    }
                                }
                            }
                            Ok((arrivals.check_all(decoded).await?, permit))
                        });
                    }
                }
            }

            // Drain both pipelines concurrently, storing each chunk as it
            // lands, in a batch of its own. Stores stay on this task (SQLite is
            // single-writer here).
            // `tokio::join!` waits for BOTH drains even when one errors — the
            // errors are checked afterwards so no spawned task is left running
            // against a rolled-back transaction.
            let store_batch = |arrived: Vec<Arrived>| -> Result<()> {
                bulk.resume()?;
                store_arrived(repo, arrived)?;
                bulk.pause()
            };
            let drain_large = async {
                while let Some(result) = join_set.join_next().await {
                    let (arrived, _permit) = result
                        .map_err(|e| OakError::Http(format!("Download task panicked: {e}")))??;
                    store_batch(arrived)?;
                }
                Ok::<(), OakError>(())
            };
            let drain_batches = async {
                while let Some(res) = batch_set.join_next().await {
                    let (arrived, _permit) =
                        res.map_err(|e| OakError::Http(format!("Batch task panicked: {e}")))??;
                    store_batch(arrived)?;
                }
                Ok::<(), OakError>(())
            };
            let drain_ranges = async {
                while let Some(res) = range_set.join_next().await {
                    let (arrived, bytes, _permit) =
                        res.map_err(|e| OakError::Http(format!("Range task panicked: {e}")))??;
                    pb.inc(bytes);
                    store_batch(arrived)?;
                }
                Ok::<(), OakError>(())
            };
            let (large_res, batch_res, range_res) =
                tokio::join!(drain_large, drain_batches, drain_ranges);
            large_res?;
            batch_res?;
            range_res?;
            bulk.resume()?;
            bytes_since_flush = 0;
        }

        // Integrity gate: every chunk we set out to download must now be in
        // local storage before we reassemble blobs from it. The batch endpoint
        // can return a 200 with a partial set and the per-chunk recovery above
        // can itself fail; proceeding with gaps is what produced the misleading
        // "Server error: Missing chunk after download" at reassembly time. Fail
        // here instead, with the real cause and an actionable, retryable message.
        // Same-connection reads see the open bulk transaction's writes, so no
        // flush is needed for `has_chunk` to observe what we just stored.
        let mut still_missing: Vec<&String> = Vec::new();
        for h in &all_missing_hashes {
            let hash = Hash(h.clone());
            // Checked when it arrived. A file is its blob now.
            let present = if arrivals.files.contains_key(h) {
                repo.has_blob(&hash)?
            } else {
                repo.has_chunk(&hash)?
            };
            if !present {
                still_missing.push(h);
            }
        }
        if !still_missing.is_empty() {
            pb.finish_and_clear();
            let sample = &still_missing[0][..still_missing[0].len().min(12)];
            return Err(OakError::Server(format!(
                "{} of {} chunk(s) could not be downloaded (e.g. {sample}…). The chunk \
                 CDN batch endpoint returned an incomplete response and the per-chunk \
                 fallback also failed. This is usually transient, so retry the command. \
                 (Run with OAK_TIMINGS=1 to see which chunks failed.)",
                still_missing.len(),
                all_missing_hashes.len(),
            )));
        }

        stats.downloaded = all_missing_hashes
            .iter()
            .map(|hash| Hash(hash.clone()))
            .collect();
        stats.downloaded_logical_bytes = all_missing_hashes
            .iter()
            .map(|hash| u64::from(*all_missing_sizes.get(hash).unwrap_or(&0)))
            .sum();

        pb.finish_and_clear();
        if emit_human_output {
            output::success(&format!("Downloaded {} chunk(s)", all_missing_hashes.len()));
        }
    }

    // Reassemble every blob from its (now-local) chunks and write the
    // `blobs` row + `blob_chunks` mapping.
    let mut repaired = 0usize;
    for (_blob_data, (expected, mapping)) in blobs.iter().zip(&validated_mappings) {
        if mapping.is_empty() {
            continue;
        }
        if mapping.len() == 1 && mapping[0].hash == *expected && repo.has_blob(expected)? {
            continue;
        }
        if store_large_from_chunks(repo, expected, mapping)? {
            continue;
        }
        let mut chunk_data_vec: Vec<Vec<u8>> = Vec::new();
        for chunk in mapping {
            let data = repo.get_chunk(&chunk.hash)?.ok_or_else(|| {
                OakError::Server(format!("Missing chunk after download: {}", chunk.hash))
            })?;
            validate_fetched_chunk(expected, chunk, &data)?;
            chunk_data_vec.push(data);
        }

        let data_refs: Vec<&[u8]> = chunk_data_vec.iter().map(|d| d.as_slice()).collect();
        let content = reassemble_chunks(&data_refs);

        let verified = verify_blob_content(content, expected)?;
        if verified.repaired {
            repaired += 1;
        }
        let size = verified.content.len() as u64;
        repo.store_blob(&Blob {
            hash: expected.clone(),
            content: verified.content,
            size,
        })?;
        store_verified_blob_chunks(repo, expected, mapping.clone(), verified.repaired)?;

        bytes_since_flush += size;
        if bytes_since_flush >= BULK_FLUSH_BYTES {
            bulk.flush()?;
            bytes_since_flush = 0;
        }
    }
    warn_repaired_blobs(repaired);

    bulk.commit()?;
    super::known_loss::clear_recovered_known_lost_blobs(
        repo,
        blobs.iter().map(|blob| blob.hash.clone()),
    )?;
    Ok(stats)
}

/// A blob's verified plaintext, plus whether it had to be repaired from the
/// known server-side skew (see [`verify_blob_content`]).
pub(crate) struct VerifiedBlob {
    pub(crate) content: Vec<u8>,
    pub(crate) repaired: bool,
}

/// The most a skew repair in [`verify_blob_content`] inflates a blob to, so a
/// small hostile zstd frame can't exhaust memory before its hash is checked.
const MAX_REPAIRED_BLOB_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Gate every downloaded blob on `hash(content) == expected` before it is
/// stored. Without this, a server bug ships bytes that get written to the
/// local blob store under a hash they don't match — and from there straight
/// into the working tree, where the path-keyed stat cache hides the damage
/// until the next full scan (and an unattended commit then records the
/// garbage under its garbage hash).
///
/// One mismatch is repairable: a server whose `blob_chunks` rows were cut
/// from the zstd-compressed *at-rest* bytes instead of the plaintext (the
/// blob-store/chunk-CDN skew). The chunks themselves hash-verify — they're
/// honest chunks of the compressed frame — so the skew is only detectable
/// here, after reassembly: the result is a zstd frame that decompresses to
/// the true content. `chunk_decode` does exactly that probe (decompress,
/// check the hash, pass through unchanged otherwise). Anything else is
/// corruption and gets a hard error rather than a silent store.
pub(crate) fn verify_blob_content(content: Vec<u8>, expected: &Hash) -> Result<VerifiedBlob> {
    if &oak_core::hash_bytes(&content) == expected {
        return Ok(VerifiedBlob {
            content,
            repaired: false,
        });
    }
    let decoded = oak_core::chunk_decode_limited(content, expected, MAX_REPAIRED_BLOB_BYTES);
    if &oak_core::hash_bytes(&decoded) == expected {
        return Ok(VerifiedBlob {
            content: decoded,
            repaired: true,
        });
    }
    Err(corrupt_download(expected))
}

/// Record a large file as the chunks just stored for it, after checking that
/// together they hash to it, one in memory at a time. `false` leaves it to
/// the caller: it is small, or [`verify_blob_content`] may repair it.
pub(crate) fn store_large_from_chunks(
    repo: &SqliteRepository,
    expected: &Hash,
    mapping: &[ChunkInfo],
) -> Result<bool> {
    let size: u64 = mapping.iter().map(|chunk| u64::from(chunk.length)).sum();
    if size < oak_core::LARGE_FILE_THRESHOLD {
        return Ok(false);
    }
    let mut hasher = blake3::Hasher::new();
    for chunk in mapping {
        let data = repo.get_chunk(&chunk.hash)?.ok_or_else(|| {
            OakError::Server(format!("Missing chunk after download: {}", chunk.hash))
        })?;
        // Its content is checked with the whole file's.
        if data.len() as u64 != u64::from(chunk.length) {
            validate_fetched_chunk(expected, chunk, &data)?;
        }
        hasher.update(&data);
    }
    if hasher.finalize().to_hex().as_str() == expected.as_str() {
        repo.store_chunked_blob(expected, size, mapping)?;
        return Ok(true);
    }
    if size > MAX_REPAIRED_BLOB_BYTES as u64 {
        return Err(corrupt_download(expected));
    }
    Ok(false)
}

fn corrupt_download(expected: &Hash) -> OakError {
    OakError::Server(format!(
        "downloaded blob {expected} does not match its hash; refusing to store \
         corrupt content. Retry the command; if this persists, the server's \
         chunk data for this blob is corrupt.",
    ))
}

/// Return whether a local chunk row exists and still matches its content hash.
/// If a stale/corrupt row is found, delete it so the caller can refetch it.
pub(crate) fn chunk_is_present_and_valid(repo: &SqliteRepository, hash: &Hash) -> Result<bool> {
    let Some(content) = repo.get_chunk(hash)? else {
        return Ok(false);
    };
    if &oak_core::hash_bytes(&content) == hash {
        return Ok(true);
    }
    output::vlog(&format!(
        "discarding corrupt cached chunk {} before retry",
        hash.short()
    ));
    repo.delete_chunk(hash)?;
    Ok(false)
}

/// Persist a verified blob's chunk mapping. A repaired blob's advertised
/// chunk refs describe the compressed frame, not the plaintext we stored, so
/// recording them would re-poison push/serve (both re-advertise
/// `blob_chunks` as-is). Re-chunk the plaintext instead so the mapping
/// matches the stored bytes.
pub(crate) fn store_verified_blob_chunks(
    repo: &SqliteRepository,
    blob_hash: &Hash,
    advertised: Vec<ChunkInfo>,
    repaired: bool,
) -> Result<()> {
    if !repaired {
        return repo.replace_blob_chunks(blob_hash, &advertised);
    }
    let blob = repo
        .get_blob(blob_hash)?
        .ok_or_else(|| OakError::BlobNotFound(blob_hash.to_string()))?;
    let mut infos = Vec::new();
    for (chunk, data) in crate::transfer::map_blob(&blob.content)? {
        let info = ChunkInfo {
            hash: Hash::from_hex(&chunk.hash)?,
            offset: chunk.offset,
            length: chunk.size,
        };
        repo.store_chunk(&info.hash, &data)?;
        infos.push(info);
    }
    repo.replace_blob_chunks(blob_hash, &infos)
}

/// One warning per download, not one per blob — a skewed server repo skews
/// every recently-pushed blob at once.
pub(crate) fn warn_repaired_blobs(repaired: usize) {
    if repaired > 0 {
        output::warning(&format!(
            "The server stored {repaired} file version(s) in the wrong form. \
             Oak repaired them here; the copies on the server still need fixing"
        ));
    }
}

/// Orchestrator for `oak pull`: bring the local clone fully up to date.
///
/// Three phases:
/// 1. `--continue` / `--abort` — finish or abandon a parent-sync that
///    paused for conflict resolution. Returns early; no fetch happens.
/// 2. Fetch any new commits on the current branch from the server and
///    fast-forward the working tree (`fetch_current_branch`).
/// 3. Pull in the parent branch's new commits and 3-way-merge them into
///    the current branch (`sync::sync_from_parent`). This is what used to
///    be `oak sync`. On conflict, writes `.oak/SYNC_HEAD` and instructs
///    the user to run `oak pull --continue`.
///
/// `--force` discards local commits not on the remote during phase 2; it
/// does not affect phase 3.
///
/// When the remote answers with a redirect to a trusted Oak host (the old
/// origin has moved), the repo's stored remote is updated and the whole
/// pull retried once against the new origin — see `follow_remote_move`.
pub async fn run(
    path: &Path,
    remote_url: Option<&str>,
    force: bool,
    continue_after_conflict: bool,
    abort: bool,
) -> Result<()> {
    run_with_options(
        path,
        remote_url,
        PullOptions {
            force,
            branch_only: false,
            allow_markers: false,
        },
        continue_after_conflict,
        abort,
    )
    .await
}

/// Per-invocation `oak pull` switches beyond the remote.
#[derive(Clone, Copy, Debug, Default)]
pub struct PullOptions {
    /// Discard local commits not on the remote (phase 2 only).
    pub force: bool,
    /// Refresh only the current branch head + metadata; skip the parent
    /// sync (phase 3) and the merged-branch sweep (phase 4) (fb-314).
    pub branch_only: bool,
    /// With `--continue`: commit files whose lines look like conflict markers.
    pub allow_markers: bool,
}

/// Human `oak pull` with options. Output and exit codes match the historical
/// command; `--branch-only` adds a loud "parent not synced" warning.
pub async fn run_with_options(
    path: &Path,
    remote_url: Option<&str>,
    options: PullOptions,
    continue_after_conflict: bool,
    abort: bool,
) -> Result<()> {
    let Some(pull) =
        run_resolving_remote(path, remote_url, options, continue_after_conflict, abort).await?
    else {
        return Ok(());
    };
    if pull.receipt.parent_sync == ParentSyncState::Skipped {
        if let Some(parent) = pull.receipt.parent.as_deref() {
            output::warning(&format!(
                "Parent '{parent}' was not synced (--branch-only). Run `oak pull` to converge this branch with '{parent}' before merging."
            ));
        }
    }
    match pull.deferred_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// `oak pull --json` (fb-319/353): the same pull, reporting one JSON
/// document on stdout. Narration goes to stderr. A parent-sync conflict (or
/// other parent-sync failure) still prints the receipt, then exits with the
/// same non-zero code as the human command.
pub async fn run_json(path: &Path, remote_url: Option<&str>, options: PullOptions) -> Result<()> {
    output::route_narration_to_stderr();
    let Some(pull) = run_resolving_remote(path, remote_url, options, false, false).await? else {
        return Err(OakError::InvalidArgument(
            "`oak pull --json` cannot be combined with --continue or --abort".to_string(),
        ));
    };
    let mut receipt = pull.receipt;
    if pull.deferred_error.is_some() {
        receipt.conflict_paths = crate::work_state::conflict_paths_for_path(path);
    }
    match pull.deferred_error {
        Some(error) => {
            // The receipt IS this run's JSON document. It carries the
            // failure as a trailing `error` object (the same body the
            // envelope would have), so a non-zero exit always has
            // `error.code`; the error also goes to stderr and the exit code
            // carries it. No second document.
            output::print_json_with_error(&receipt, &error, Some(path))?;
            Err(error)
        }
        None => output::print_json(&receipt),
    }
}

async fn run_resolving_remote(
    path: &Path,
    remote_url: Option<&str>,
    options: PullOptions,
    continue_after_conflict: bool,
    abort: bool,
) -> Result<Option<PullRun>> {
    if continue_after_conflict || abort {
        return run_once(path, "", false, options, continue_after_conflict, abort).await;
    }

    let remote = super::push::resolve_push_remote(path, remote_url)?;
    match run_once(
        path,
        &remote.url,
        remote.persist,
        options,
        continue_after_conflict,
        abort,
    )
    .await
    {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            if remote.persist {
                super::follow_remote_move(path, &remote.url, &origin)?;
            } else {
                output::info(&format!(
                    "Remote {} has moved to {origin}; retrying for this command",
                    remote.url
                ));
            }
            run_once(
                path,
                &origin,
                remote.persist,
                options,
                continue_after_conflict,
                abort,
            )
            .await
        }
        result => result,
    }
}

/// One completed pull: the receipt plus the parent-sync error (if any) the
/// caller must still surface with the historical exit code.
struct PullRun {
    receipt: PullJson,
    deferred_error: Option<OakError>,
}

/// How phase 2 moved the current branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchUpdateState {
    UpToDate,
    FastForward,
    /// The remote head did not contain the local tip but is already in
    /// local history: the branch did not move and its unpushed commits were
    /// kept (see `local_commits: kept_ahead`).
    KeptLocal,
    /// History was re-anchored (409 divergence re-parent, or `--force`).
    Reparented,
    /// `--force` replaced local-only history (parked on an orphan branch).
    Forced,
    /// Without `--force` and without a re-parent edge, the branch head moved
    /// to a commit that does not contain the previous head: local commits
    /// may no longer be on the branch. Never reported as benign.
    Replaced,
}

/// What phase 3 (parent sync) did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentSyncState {
    /// The parent had nothing new for this branch.
    UpToDate,
    /// The branch was moved to the parent head (empty-branch reseed).
    FastForward,
    /// A sync commit merged the parent into the branch.
    Merged,
    /// The branch had already been merged on main; switched to a new branch.
    ReconciledMergedBranch,
    /// Conflicts were written; finish with `oak pull --continue`.
    Conflict,
    /// The parent sync failed; see `parent_sync_error`.
    Failed,
    /// Skipped on request (`--branch-only`).
    Skipped,
    /// Not attempted: the branch fetch itself paused on a conflict (the
    /// 409 divergence re-parent overlapped local edits).
    NotRun,
    /// The branch has no parent to sync from.
    NoParent,
    /// The parent has no commits yet.
    ParentEmpty,
    /// The branch has no commits and nothing to seed.
    NoCommits,
    /// The branch head moved in a way this receipt cannot classify.
    Updated,
}

/// `oak pull --json` receipt. Append-only within `schema_version`.
#[derive(Debug, serde::Serialize)]
pub struct PullJson {
    pub schema_version: u32,
    /// Remote URL this pull contacted (userinfo redacted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// `owner/name` of the remote repository, when linked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Current branch when the pull started.
    pub branch: Option<String>,
    /// Current branch when the pull finished (differs only when a branch
    /// that was already merged on main was reconciled onto a new branch).
    pub branch_after: Option<String>,
    pub head_before: Option<String>,
    pub head_after: Option<String>,
    pub parent: Option<String>,
    /// Local parent head before the pull (the last observed remote head).
    pub parent_head_before: Option<String>,
    /// Local parent head after the pull. Equals `parent_head_before` when
    /// the parent was not synced.
    pub parent_head_after: Option<String>,
    /// Commits the branch fetch received; null when not observable (see
    /// `unknowns`).
    pub commits_fetched: Option<u64>,
    /// How the branch fetch moved the branch head.
    pub branch_update: BranchUpdateState,
    /// `true` only when this run completed a parent sync (including a no-op
    /// "already up to date" or a branch without a parent).
    pub parent_synced: bool,
    pub parent_sync: ParentSyncState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_sync_error: Option<String>,
    /// Stable error code of a failed parent sync (the `error.code` the JSON
    /// error envelope would have carried), e.g. `remote_error`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_sync_error_code: Option<String>,
    /// `parent_sync_error_code: "local_changes_would_be_overwritten"` only:
    /// the uncommitted paths that refused the sync (bounded, with the total).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_sync_local_changes: Option<output::LocalChangesJson>,
    /// Summary: `up_to_date`, `fast_forward`, `kept_local` (unpushed local
    /// commits kept; the remote head is behind them), `reparented`,
    /// `merged`, `reconciled_merged_branch`, `conflict`, `failed`,
    /// `replaced`, or `parent_not_synced` (`--branch-only`).
    pub convergence: &'static str,
    /// `refreshed`, `unchanged`, `retained_local`, `retained_newer_local`,
    /// or `unknown`.
    pub description: &'static str,
    pub description_refreshed: bool,
    pub description_retained_local: bool,
    /// Local description still differs from its confirmed remote baseline.
    pub description_pending: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pruned: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflict_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_count: Option<usize>,
    /// Set when the remote head did not contain the local tip: what happened
    /// to the local-only commits (`kept_ahead`, `reparented`, `conflict`, or
    /// `parked` under `--force`). Every value means they stay reachable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_commits: Option<LocalCommitsOutcome>,
    /// The remote head that did not contain the local tip, when the server
    /// named it (a 409 does not).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub divergent_remote_head: Option<String>,
    /// `--force`: the ref (`<branch>.orphaned-<ts>`) now holding the replaced
    /// local tip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parked_ref: Option<String>,
    /// Fields this receipt could not observe, by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unknowns: Vec<String>,
    pub recommended_next_commands: Vec<String>,
}

/// Local branch/parent/description state observed before and after pull
/// phases. Reads only; never takes the workdir lock.
struct PullObservation {
    branch: Option<String>,
    head: Option<Hash>,
    parent: Option<String>,
    parent_head: Option<Hash>,
    description_pending: bool,
}

fn observe_pull_state(path: &Path) -> Result<PullObservation> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let branch = repo
        .get_current_branch_name()?
        .filter(|name| !name.is_empty());
    let head = match branch.as_deref() {
        Some(name) => repo.get_branch_head(name)?,
        None => repo.get_head()?,
    };
    let row = match branch.as_deref() {
        Some(name) => repo.get_branch(name)?,
        None => None,
    };
    let parent = row.as_ref().and_then(|row| row.parent_branch.clone());
    let parent_head = match parent.as_deref() {
        Some(parent) => repo.get_branch_head(parent)?,
        None => None,
    };
    let description_pending = match branch.as_deref() {
        Some(name) => repo.branch_description_pending(name)?,
        None => false,
    };
    Ok(PullObservation {
        branch,
        head,
        parent,
        parent_head,
        description_pending,
    })
}

fn classify_branch_update(
    path: &Path,
    before: Option<&Hash>,
    after: Option<&Hash>,
    force: bool,
) -> Result<BranchUpdateState> {
    let (before, after) = match (before, after) {
        (_, None) => return Ok(BranchUpdateState::UpToDate),
        (None, Some(_)) => return Ok(BranchUpdateState::FastForward),
        (Some(before), Some(after)) if before == after => return Ok(BranchUpdateState::UpToDate),
        (Some(before), Some(after)) => (before, after),
    };
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    if super::sync::local_history_contains(&repo, after, before)? {
        // A 409 re-parent also descends from the old tip (merge-parent
        // edge); it records the old tip as merge parent, a fast-forward
        // does not.
        let reparented = repo
            .get_commit(after)?
            .and_then(|commit| commit.merge_parent_hash)
            .is_some_and(|merge_parent| &merge_parent == before);
        return Ok(if reparented {
            BranchUpdateState::Reparented
        } else {
            BranchUpdateState::FastForward
        });
    }
    Ok(if force {
        BranchUpdateState::Forced
    } else {
        BranchUpdateState::Replaced
    })
}

fn classify_parent_sync(
    path: &Path,
    head_before_sync: Option<&Hash>,
    after: &PullObservation,
) -> Result<ParentSyncState> {
    if after.parent_head.is_none() {
        return Ok(ParentSyncState::ParentEmpty);
    }
    if after.head.as_ref() == head_before_sync {
        return Ok(ParentSyncState::UpToDate);
    }
    if after.head.is_some() && after.head == after.parent_head {
        return Ok(ParentSyncState::FastForward);
    }
    let Some(head) = after.head.as_ref() else {
        return Ok(ParentSyncState::Updated);
    };
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let merged = repo.get_commit(head)?.is_some_and(|commit| {
        commit.merge_parent_hash.as_ref() == after.parent_head.as_ref()
            && commit.parent_hash.as_ref() == head_before_sync
    });
    Ok(if merged {
        ParentSyncState::Merged
    } else {
        ParentSyncState::Updated
    })
}

/// `oak pull --branch-only` leaves a durable per-branch marker so `oak
/// status` keeps saying that branch still needs a parent sync; only a
/// completed parent sync of that same branch clears its entry.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ParentSyncDeferred {
    pub branch: String,
    pub parent: String,
    /// Unix seconds.
    pub deferred_at: u64,
}

/// Stored form: one entry per branch. The first release of this marker wrote
/// a single `ParentSyncDeferred` object; it is still read (as a one-entry
/// set) and rewritten in this form on the next update.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct ParentSyncDeferredSet {
    branches: std::collections::BTreeMap<String, ParentSyncDeferred>,
}

fn load_parent_sync_deferred(repo: &dyn Repository) -> ParentSyncDeferredSet {
    let Some(raw) = repo
        .get_metadata(MetadataKey::ParentSyncDeferred)
        .ok()
        .flatten()
        .filter(|raw| !raw.is_empty())
    else {
        return ParentSyncDeferredSet::default();
    };
    if let Ok(set) = serde_json::from_str::<ParentSyncDeferredSet>(&raw) {
        return set;
    }
    let mut set = ParentSyncDeferredSet::default();
    if let Ok(single) = serde_json::from_str::<ParentSyncDeferred>(&raw) {
        set.branches.insert(single.branch.clone(), single);
    }
    set
}

fn store_parent_sync_deferred(repo: &dyn Repository, set: &ParentSyncDeferredSet) -> Result<()> {
    if set.branches.is_empty() {
        repo.set_metadata(MetadataKey::ParentSyncDeferred, "")
    } else {
        repo.set_metadata(
            MetadataKey::ParentSyncDeferred,
            &serde_json::to_string(set)?,
        )
    }
}

pub(crate) fn read_parent_sync_deferred(
    repo: &dyn Repository,
    branch: &str,
) -> Option<ParentSyncDeferred> {
    load_parent_sync_deferred(repo).branches.remove(branch)
}

fn record_parent_sync_deferred(path: &Path, branch: &str, parent: &str) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let mut set = load_parent_sync_deferred(&repo);
    set.branches.insert(
        branch.to_string(),
        ParentSyncDeferred {
            branch: branch.to_string(),
            parent: parent.to_string(),
            deferred_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or_default(),
        },
    );
    store_parent_sync_deferred(&repo, &set)
}

/// Clear the deferral of exactly the branches whose parent sync completed.
fn clear_parent_sync_deferred(path: &Path, branches: &[Option<&str>]) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let mut set = load_parent_sync_deferred(&repo);
    let mut changed = false;
    for branch in branches.iter().flatten() {
        changed |= set.branches.remove(*branch).is_some();
    }
    if changed {
        store_parent_sync_deferred(&repo, &set)?;
    }
    Ok(())
}

fn hex(hash: Option<&Hash>) -> Option<String> {
    hash.map(ToString::to_string)
}

/// Recover the checkout from an interrupted working-tree update, if one is
/// recorded. Content the recovery must write that is not stored locally is
/// fetched first when the repo has a remote; if it cannot be, the recovery
/// refuses and keeps the record.
async fn recover_interrupted(path: &Path) -> Result<Option<crate::worktree_update::Recovered>> {
    let needed = crate::worktree_update::blobs_needed(path);
    if !needed.is_empty() {
        let repo = crate::resolve::resolve(path)
            .and_then(|ctx| ctx.db_path())
            .and_then(|db| SqliteRepository::open(&db));
        if let Ok(repo) = repo {
            if let Ok(Some(source)) = super::hydrate::FetchSource::linked(&repo) {
                let _ = super::hydrate::fetch_blobs(&repo, &source, &needed).await;
            }
        }
    }
    crate::worktree_update::recover_at(path)
}

/// Download what is missing here of the checked-out branch's last commit, so
/// that `oak pull --abort` can put its files back. Asks the server nothing
/// when it is all here.
async fn fetch_branch_snapshot(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    if !ctx.oak_dir.join("SYNC_HEAD").exists() {
        return Ok(());
    }
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let Some(source) = super::hydrate::FetchSource::linked(&repo)? else {
        return Ok(());
    };
    let Some(branch) = repo.get_current_branch_name()? else {
        return Ok(());
    };
    let Some(head) = repo.get_branch_head(&branch)? else {
        return Ok(());
    };
    super::blob_fetch::ensure_commits_local(
        &repo,
        &source.remote,
        &source.owner,
        &source.name,
        source.api_key.as_deref(),
        std::slice::from_ref(&head),
    )
    .await?;
    let Some(commit) = repo.get_commit(&head)? else {
        return Ok(());
    };
    let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? else {
        return Ok(());
    };
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(oak_core::MetadataKey::SparsePaths)?
            .as_deref(),
    );
    let in_cone = |path: &str| cone.as_ref().is_none_or(|cone| cone.covers(path));
    let missing = super::hydrate::unhydrated_blobs(&repo, &manifest, &in_cone)?;
    if !missing.is_empty() {
        super::hydrate::fetch_blobs(&repo, &source, &missing).await?;
    }
    Ok(())
}

/// What `oak pull --abort` did.
struct Aborted {
    recovered: Option<crate::worktree_update::Recovered>,
    sync_aborted: bool,
}

/// `oak pull --abort`: recover an interrupted working-tree update if one is
/// recorded — and stop there, since a paused sync is a separate decision —
/// otherwise abort the paused sync. When the interrupted update was itself an
/// `oak pull --abort`, both: that is the decision being finished.
async fn abort_interrupted_or_sync(path: &Path) -> Result<Aborted> {
    let resumed = crate::resolve::resolve(path)
        .and_then(|ctx| crate::paused_pull::aborting(&ctx.oak_dir))
        .unwrap_or(false);
    let recovered = recover_interrupted(path).await?;
    if let Some(recovered) = recovered.filter(|_| !resumed) {
        output::success(&recovered.message());
        return Ok(Aborted {
            recovered: Some(recovered),
            sync_aborted: false,
        });
    }
    // Offline, or a repo without a remote: the abort says what is missing.
    let _ = fetch_branch_snapshot(path).await;
    super::sync::sync_abort(path)?;
    Ok(Aborted {
        recovered: None,
        sync_aborted: true,
    })
}

/// Complete the paused parent sync (`oak pull --continue`) and report what
/// it committed and where.
fn continue_paused_sync(path: &Path, allow_markers: bool) -> Result<super::sync::SyncContinued> {
    let branch = observe_pull_state(path)?.branch;
    let continued = super::sync::sync_continue_with(path, allow_markers)?;
    // This branch's paused parent sync is now complete.
    clear_parent_sync_deferred(path, &[branch.as_deref()])?;
    Ok(continued)
}

/// The receipt of `oak pull --continue --json`: the sync's own result.
#[derive(serde::Serialize)]
struct PullContinueJson {
    schema_version: u32,
    kind: &'static str,
    /// The branch whose paused sync was completed.
    branch: String,
    /// The parent it was synced from.
    parent: String,
    /// That branch's head after the sync commit.
    head: Option<String>,
    /// The branch checked out now; differs from `branch` when the checkout
    /// was switched while the sync was paused.
    checkout_branch: Option<String>,
    recommended_next_commands: Vec<String>,
}

/// `oak pull --continue --json`: complete the paused parent sync and print
/// one receipt of what the sync committed. Narration goes to stderr.
pub async fn run_continue_json(path: &Path, allow_markers: bool) -> Result<()> {
    output::route_narration_to_stderr();
    // A working-tree update that was killed part-way is recovered first,
    // exactly as the human command does.
    if let Some(recovered) = recover_interrupted(path).await? {
        output::success(&recovered.message());
    }
    let continued = continue_paused_sync(path, allow_markers)?;
    output::print_json(&PullContinueJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        kind: "pull_continue",
        branch: continued.branch,
        parent: continued.parent,
        head: continued.head,
        checkout_branch: observe_pull_state(path)?.branch,
        recommended_next_commands: vec![crate::contract::NextCommand::StatusJsonCompact.render()],
    })
}

/// The receipt of `oak pull --abort --json`.
#[derive(serde::Serialize)]
struct PullAbortJson {
    schema_version: u32,
    kind: &'static str,
    /// The interrupted update that was recovered: what was written back,
    /// removed, and left untouched. Absent when none was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    recovered: Option<crate::worktree_update::Recovered>,
    /// A paused parent sync was aborted.
    sync_aborted: bool,
    /// The checkout's state afterwards.
    progress_state: output::ProgressStateJson,
    recommended_next_commands: Vec<String>,
}

/// `oak pull --abort --json`: one receipt on stdout.
pub async fn run_abort_json(path: &Path) -> Result<()> {
    output::route_narration_to_stderr();
    let aborted = abort_interrupted_or_sync(path).await?;
    let ctx = crate::resolve::resolve(path)?;
    let progress_state = crate::work_state::checkout_progress_state(&ctx).json;
    let mut recommended_next_commands = progress_state.next_commands.clone();
    if recommended_next_commands.is_empty() {
        recommended_next_commands.push("oak status --json".to_string());
        if aborted
            .recovered
            .as_ref()
            .is_some_and(|r| r.operation == "pull")
        {
            recommended_next_commands.push("oak pull".to_string());
        }
    }
    output::print_json(&PullAbortJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        kind: "pull_abort",
        recovered: aborted.recovered,
        sync_aborted: aborted.sync_aborted,
        progress_state,
        recommended_next_commands,
    })
}

async fn run_once(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
    options: PullOptions,
    continue_after_conflict: bool,
    abort: bool,
) -> Result<Option<PullRun>> {
    let force = options.force;
    if continue_after_conflict && abort {
        return Err(OakError::Io(std::io::Error::other(
            "--continue and --abort cannot be combined",
        )));
    }
    if abort {
        abort_interrupted_or_sync(path).await?;
        return Ok(None);
    }
    // A working-tree update that was killed part-way is recovered before
    // anything else looks at the tree.
    if let Some(recovered) = recover_interrupted(path).await? {
        output::success(&recovered.message());
    }
    if continue_after_conflict {
        continue_paused_sync(path, options.allow_markers)?;
        return Ok(None);
    }
    crate::paused_pull::refuse(&crate::resolve::resolve(path)?.oak_dir)?;
    let branch_open_at_pull_start = current_open_branch_name(path)?;
    let before = observe_pull_state(path)?;

    // Phase 3 starts by asking for `main`'s head, which doesn't depend on
    // what phase 2 finds: ask for both now.
    let ahead = branch_open_at_pull_start.is_some()
        && !options.branch_only
        && before.parent.as_deref() == Some(oak_core::DEFAULT_BRANCH);
    let ahead_repo = ahead
        .then(|| crate::resolve::resolve(path)?.open())
        .transpose()?;
    if let Some(repo) = &ahead_repo {
        super::sync::ask_remote_head_ahead(repo.as_ref(), Some(remote_url));
    }

    // Phase 2: fetch current branch. A divergence re-parent whose overlay
    // overlaps local edits pauses in the ordinary conflict flow; report it
    // in the receipt like a parent-sync conflict (same exit code).
    let (stats, fetch_conflict) =
        match fetch_current_branch_with_stats(path, remote_url, persist_remote, force).await {
            Ok(stats) => (Some(stats), None),
            Err(OakError::MergeConflict(count)) => (None, Some(count)),
            Err(error) => return Err(error),
        };
    let after_fetch = observe_pull_state(path)?;
    if let Some(repo) = &ahead_repo {
        // The branch moved: what moved it may have moved `main` too, after
        // it was asked for.
        if fetch_conflict.is_some()
            || after_fetch.branch != before.branch
            || after_fetch.head != before.head
            || after_fetch.parent_head != before.parent_head
            || current_open_branch_name(path)? != branch_open_at_pull_start
        {
            super::sync::forget_remote_head(repo.as_ref(), Some(remote_url));
        }
    }
    drop(ahead_repo);
    let local_commits = match fetch_conflict {
        Some(_) => Some(LocalCommitsOutcome::Conflict),
        None => stats.as_ref().and_then(|stats| stats.local_commits),
    };
    let divergent_remote_head = stats
        .as_ref()
        .and_then(|stats| stats.divergent_remote_head.as_ref())
        .map(ToString::to_string);
    let parked_ref = stats.as_ref().and_then(|stats| stats.parked_ref.clone());
    let mut branch_update =
        classify_branch_update(path, before.head.as_ref(), after_fetch.head.as_ref(), force)?;
    if local_commits == Some(LocalCommitsOutcome::KeptAhead)
        && branch_update == BranchUpdateState::UpToDate
    {
        branch_update = BranchUpdateState::KeptLocal;
    }
    if local_commits == Some(LocalCommitsOutcome::ContainedByRemote)
        && branch_update == BranchUpdateState::Replaced
    {
        // Containment was proven with verified ancestor rows.
        branch_update = BranchUpdateState::FastForward;
    }

    let mut unknowns = Vec::new();
    let mut replaced_head = None;
    if branch_update == BranchUpdateState::Replaced {
        if let (Some(old), Some(new)) = (before.head.as_ref(), after_fetch.head.as_ref()) {
            output::warning(&format!(
                "Branch head moved from {} to {}, which does not contain it: local commits after the remote head may no longer be on this branch. The old commit {} is still in the local store; inspect it with `oak diff {}` before doing anything else.",
                old.short(),
                new.short(),
                old,
                old
            ));
            replaced_head = Some(old.to_string());
        }
        unknowns.push("local_commits_preserved".to_string());
    }
    let commits_fetched = match stats.as_ref() {
        Some(stats) if stats.counters_complete => Some(stats.commits_received),
        _ => {
            unknowns.push("commits_fetched".to_string());
            None
        }
    };
    let description = match stats.as_ref().and_then(|stats| stats.branch_description) {
        Some(outcome) => outcome.as_str(),
        None => {
            unknowns.push("description".to_string());
            "unknown"
        }
    };

    let mut deferred_error = None;
    let mut parent_sync_error = None;
    let mut parent_sync_error_code = None;
    let mut parent_sync_local_changes = None;
    // The refusal's own next commands, when it carries exact ones.
    let mut parent_sync_next_commands: Vec<String> = Vec::new();
    let mut conflict_count = None;
    let mut pruned = Vec::new();
    let mut reconciled_behind_parent = false;
    let parent_sync = if let Some(count) = fetch_conflict {
        conflict_count = Some(count);
        deferred_error = Some(OakError::MergeConflict(count));
        ParentSyncState::NotRun
    } else if options.branch_only {
        // Phase 3/4 skipped on request. Phase 2's publication is the same
        // one an ordinary pull commits before its parent sync, so the branch
        // is in a state every later command already handles; the marker only
        // keeps `oak status` honest about the pending convergence.
        if let (Some(branch), Some(parent)) =
            (after_fetch.branch.as_deref(), after_fetch.parent.as_deref())
        {
            record_parent_sync_deferred(path, branch, parent)?;
        }
        ParentSyncState::Skipped
    } else {
        // Phase 3: sync parent into current branch. The branch may have no
        // parent (e.g. detached or a freshly-init'd repo with no remote yet);
        // surface those as success — there's nothing to sync.
        let branch_open_for_sync =
            if branch_open_at_pull_start.is_some() && after_fetch.branch != before.branch {
                current_open_branch_name(path)?
            } else {
                branch_open_at_pull_start.clone()
            };
        let state = match super::sync::sync_from_parent_for_pull(
            path,
            branch_open_for_sync.as_deref(),
            Some(remote_url),
        )
        .await
        // A refusal to overwrite local work is advised as a pull's:
        // commit, then pull again.
        .map_err(|error| error.in_transition(oak_core::WorktreeTransition::Pull))
        {
            Ok(Some(reconciled)) => {
                super::merge::print_remote_merge_reconcile(&reconciled);
                reconciled_behind_parent = reconciled.behind_main;
                ParentSyncState::ReconciledMergedBranch
            }
            Ok(None) => {
                let after = observe_pull_state(path)?;
                classify_parent_sync(path, after_fetch.head.as_ref(), &after)?
            }
            Err(OakError::BranchNotFound(msg)) if msg.contains("no parent to sync from") => {
                ParentSyncState::NoParent
            }
            Err(OakError::NoCommits) => ParentSyncState::NoCommits,
            Err(OakError::MergeConflict(count)) => {
                conflict_count = Some(count);
                deferred_error = Some(OakError::MergeConflict(count));
                ParentSyncState::Conflict
            }
            Err(error) => {
                parent_sync_error = Some(error.to_string());
                let envelope = output::JsonErrorEnvelope::from_error(&error).error;
                parent_sync_error_code = Some(envelope.code.to_string());
                parent_sync_local_changes = envelope.local_changes;
                if parent_sync_local_changes.is_some() {
                    parent_sync_next_commands = envelope.recommended_next_commands;
                }
                deferred_error = Some(error);
                ParentSyncState::Failed
            }
        };

        if deferred_error.is_none() {
            // Only the branch whose parent sync just completed (and, when a
            // merged branch was reconciled onto a new one, the closed one).
            clear_parent_sync_deferred(
                path,
                &[after_fetch.branch.as_deref(), before.branch.as_deref()],
            )?;
            // Phase 4: with main's history freshly refreshed, sweep local
            // rows for branches whose work already landed on main (merged
            // here, by another client, or in the web UI) so they stop
            // cluttering `oak switch`.
            let ctx = crate::resolve::resolve(path)?;
            let repo = SqliteRepository::open(&ctx.db_path()?)?;
            pruned = super::merge::prune_merged_branches(&repo)?;
            super::merge::print_pruned_branches(&pruned);
        }
        state
    };

    let after = observe_pull_state(path)?;
    let parent_synced = !reconciled_behind_parent
        && matches!(
            parent_sync,
            ParentSyncState::UpToDate
                | ParentSyncState::FastForward
                | ParentSyncState::Merged
                | ParentSyncState::ReconciledMergedBranch
                | ParentSyncState::NoParent
                | ParentSyncState::ParentEmpty
                | ParentSyncState::NoCommits
                | ParentSyncState::Updated
        );
    let convergence = match parent_sync {
        ParentSyncState::Conflict => "conflict",
        _ if conflict_count.is_some() => "conflict",
        ParentSyncState::Failed => "failed",
        ParentSyncState::Skipped => "parent_not_synced",
        ParentSyncState::ReconciledMergedBranch => "reconciled_merged_branch",
        ParentSyncState::Merged | ParentSyncState::Updated => "merged",
        _ if branch_update == BranchUpdateState::Replaced => "replaced",
        _ if branch_update == BranchUpdateState::KeptLocal => "kept_local",
        _ if matches!(
            branch_update,
            BranchUpdateState::Reparented | BranchUpdateState::Forced
        ) =>
        {
            "reparented"
        }
        ParentSyncState::FastForward => "fast_forward",
        _ if branch_update == BranchUpdateState::FastForward => "fast_forward",
        _ => "up_to_date",
    };

    let mut recommended_next_commands = Vec::new();
    match parent_sync {
        ParentSyncState::Conflict | ParentSyncState::NotRun => {
            recommended_next_commands.extend([
                "oak conflict status --json".to_string(),
                "oak pull --continue".to_string(),
                "oak pull --abort".to_string(),
            ]);
        }
        // The refusal's own advice (`contract::classify`) is complete: for
        // a pull, commit then pull again; with something in the way, status.
        ParentSyncState::Failed if !parent_sync_next_commands.is_empty() => {
            recommended_next_commands.extend(parent_sync_next_commands);
        }
        ParentSyncState::Failed => {
            recommended_next_commands.push("oak status --json".to_string());
        }
        ParentSyncState::Skipped => {
            recommended_next_commands.push("oak pull --json".to_string());
        }
        _ => {
            recommended_next_commands.push("oak status --json".to_string());
        }
    }
    if branch_update == BranchUpdateState::KeptLocal
        && matches!(
            parent_sync,
            ParentSyncState::UpToDate
                | ParentSyncState::NoParent
                | ParentSyncState::ParentEmpty
                | ParentSyncState::Skipped
        )
    {
        recommended_next_commands.insert(0, "oak push --json".to_string());
    }
    if let Some(parked) = parked_ref.as_deref() {
        recommended_next_commands.insert(
            0,
            format!("oak diff {} --stat", output::shell_quote(parked)),
        );
    }
    if let Some(old) = replaced_head.as_deref() {
        recommended_next_commands
            .insert(0, format!("oak diff {} --stat", output::shell_quote(old)));
        recommended_next_commands.insert(1, "oak log --json".to_string());
    }

    let repo_identity = {
        let ctx = crate::resolve::resolve(path)?;
        let repo = SqliteRepository::open(&ctx.db_path()?)?;
        super::read_repo_identity(&repo)
            .ok()
            .map(|(owner, name)| format!("{owner}/{name}"))
    };

    let receipt = PullJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        remote: (!remote_url.is_empty())
            .then(|| crate::http::redact_url_userinfo(remote_url.trim_end_matches('/'))),
        repo: repo_identity,
        branch: before.branch.clone(),
        branch_after: after.branch.clone(),
        head_before: hex(before.head.as_ref()),
        head_after: hex(after.head.as_ref()),
        parent: before.parent.clone().or_else(|| after.parent.clone()),
        parent_head_before: hex(before.parent_head.as_ref()),
        parent_head_after: hex(after.parent_head.as_ref()),
        commits_fetched,
        branch_update,
        parent_synced,
        parent_sync,
        parent_sync_error,
        parent_sync_error_code,
        parent_sync_local_changes,
        convergence,
        description,
        description_refreshed: description == "refreshed",
        description_retained_local: matches!(
            description,
            "retained_local" | "retained_newer_local"
        ),
        description_pending: after.description_pending,
        pruned,
        conflict_paths: Vec::new(),
        conflict_count,
        local_commits,
        divergent_remote_head,
        parked_ref,
        unknowns,
        recommended_next_commands,
    };
    Ok(Some(PullRun {
        receipt,
        deferred_error,
    }))
}

fn current_open_branch_name(path: &Path) -> Result<Option<String>> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let Some(branch_name) = repo.get_current_branch_name()? else {
        return Ok(None);
    };
    let Some(branch) = repo.get_branch(&branch_name)? else {
        return Ok(None);
    };
    if branch.status == BranchStatus::Open {
        Ok(Some(branch_name))
    } else {
        Ok(None)
    }
}

/// Phase 2 of `oak pull`: fetch any new commits on the current branch from
/// the server and fast-forward the working tree. Was the entire body of
/// `oak pull` before `oak sync` was folded in.
pub async fn fetch_current_branch(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
    force: bool,
) -> Result<()> {
    fetch_current_branch_with_stats(path, remote_url, persist_remote, force)
        .await
        .map(|_| ())
}

/// [`fetch_current_branch`], returning what the fetch observed (commit
/// counts, the pulled branch's description outcome) for `oak pull --json`.
pub(crate) async fn fetch_current_branch_with_stats(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
    force: bool,
) -> Result<PullAcquisitionStats> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = crate::workdir_lock::WorkdirLock::acquire(&ctx.oak_dir)?;
    let db_path = ctx.db_path()?;
    let work_tree = ctx.work_tree.clone();
    let repo = SqliteRepository::open(&db_path)?;

    if persist_remote {
        super::credentials::set_repository_remote(&repo, remote_url)?;
    }

    // Get local head
    let branch_name = repo.get_current_branch_name().ok().flatten();
    let local_head = if let Some(ref name) = branch_name {
        repo.get_branch_head(name)?
    } else {
        repo.get_head()?
    };

    // Get API key from env var, per-repo metadata, or global credentials
    let api_key = super::credentials::effective_token_for_repository(remote_url, &repo);

    let (owner, repo_name) = super::read_repo_identity(&repo)?;

    pull_async_with_stats(
        &lock,
        &repo,
        remote_url,
        &format!("{owner}/{repo_name}/pull"),
        branch_name.as_deref(),
        local_head.as_ref(),
        force,
        &work_tree,
        api_key.as_deref(),
        true,
        PullWorktreeMode::Apply,
    )
    .await
}

/// Stage pull response objects that are safe to leave unreferenced on retry.
///
/// This deliberately does not store branch rows, branch heads, current branch,
/// legacy HEAD, or rename metadata. Those are the publication surface callers
/// observe; they move only after content is present and the worktree update has
/// succeeded.
#[cfg(test)]
fn stage_pull_objects(
    repo: &SqliteRepository,
    pull_resp: &PullResponse,
) -> Result<std::collections::HashMap<String, Hash>> {
    stage_pull_objects_with_output(repo, pull_resp, true)
}

fn stage_pull_objects_with_output(
    repo: &SqliteRepository,
    pull_resp: &PullResponse,
    emit_human_output: bool,
) -> Result<std::collections::HashMap<String, Hash>> {
    let remote_format = oak_core::HashFormat::from_metadata(pull_resp.hash_format.as_deref())?;
    let local_format = repo.hash_format()?;
    if remote_format != local_format {
        let local_empty = repo.get_all_commits()?.is_empty() && repo.get_head()?.is_none();
        if local_empty {
            repo.set_metadata(MetadataKey::HashFormat, remote_format.as_str())?;
        } else {
            return Err(OakError::Config(format!(
                "remote repository uses hash format {remote_format}, but local repository uses {local_format}; mixed-format pull is not supported"
            )));
        }
    }

    repo.set_foreign_keys(false)?;
    let _fk_guard = super::FkGuard { repo };
    let bulk = super::BulkTxn::begin(repo)?;

    for tree_data in &pull_resp.trees {
        let tree = oak_core::protocol::tree_data_to_core_with_format(remote_format, tree_data)
            .map_err(|e| OakError::Server(format!("invalid tree object from server: {e}")))?;
        repo.store_tree(&tree)?;
    }

    let mut branch_heads_seen: std::collections::HashMap<String, Hash> =
        std::collections::HashMap::new();
    for commit_data in &pull_resp.commits {
        let commit =
            oak_core::protocol::commit_data_to_core_with_format(remote_format, commit_data)
                .map_err(|e| OakError::Server(format!("invalid commit object from server: {e}")))?;
        repo.store_commit(&commit)?;
        branch_heads_seen.insert(commit.branch_name.clone(), commit.hash.clone());

        if emit_human_output {
            output::item(&format!(
                "{}{}{} {}",
                output::colors::CYAN,
                &commit_data.hash[..12],
                output::colors::RESET,
                commit_data.message.as_deref().unwrap_or(""),
            ));
        }
    }

    bulk.commit()?;
    Ok(branch_heads_seen)
}

fn apply_pull_renames(
    repo: &SqliteRepository,
    renames: &[BranchRenameData],
    last_rename_id: i64,
) -> Result<(usize, i64)> {
    let mut applied = 0usize;
    let mut highest_id = last_rename_id;
    for rn in renames {
        highest_id = highest_id.max(rn.id);
        if rn.old_name == rn.new_name {
            continue;
        }
        let has_old = repo.get_branch(&rn.old_name)?.is_some();
        if !has_old {
            continue;
        }
        if repo.get_branch(&rn.new_name)?.is_some() || repo.get_branch_head(&rn.new_name)?.is_some()
        {
            output::warning(&format!(
                "Skipping rename '{}' -> '{}': target name already exists locally",
                rn.old_name, rn.new_name
            ));
            continue;
        }
        repo.rename_branch(&rn.old_name, &rn.new_name)?;
        applied += 1;
    }
    Ok((applied, highest_id))
}

#[derive(Debug)]
struct PullRefPublication {
    orphaned_branch: Option<String>,
    renames_applied: usize,
    /// Description outcome for the pulled (requested) branch, when the
    /// response carried its row.
    branch_description: Option<PulledDescription>,
}

struct PublishTxn<'a> {
    repo: &'a SqliteRepository,
    armed: bool,
}

impl<'a> PublishTxn<'a> {
    fn begin(repo: &'a SqliteRepository) -> Result<Self> {
        repo.write_txn_begin()?;
        Ok(Self { repo, armed: true })
    }

    fn commit(mut self) -> Result<()> {
        self.repo.write_txn_commit()?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for PublishTxn<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.repo.write_txn_rollback();
        }
    }
}

/// Would moving `branch` from `old` to `new` leave `old` — and any local-only
/// commits behind it — reachable from no local ref?
///
/// A pull may only replace a branch head without parking it when the new
/// head's history contains the old one (a fast-forward), or when the old tip
/// is still referenced by another local ref (a branch seeded at a `main`
/// commit with no commits of its own, or a tip already squash-merged into
/// local `main`). Everything else is a divergence: the old tip may hold
/// commits the server has never seen, and dropping the ref orphans them
/// silently. Unknown/missing local ancestry counts as "would strand" — the
/// caller then converges or refuses instead of discarding.
fn pull_move_strands_local_tip(
    repo: &SqliteRepository,
    branch: Option<&str>,
    old: &Hash,
    new: &Hash,
) -> Result<bool> {
    if old == new || super::sync::local_history_contains(repo, new, old)? {
        return Ok(false);
    }
    for other in repo.list_branches()? {
        if Some(other.name.as_str()) == branch {
            continue;
        }
        if repo.get_branch_head(&other.name)?.as_ref() == Some(old) {
            return Ok(false);
        }
    }
    if branch != Some(oak_core::DEFAULT_BRANCH) {
        if let Some(main_head) = repo.get_branch_head(oak_core::DEFAULT_BRANCH)? {
            if super::sync::local_history_contains(repo, &main_head, old)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether publication may move a NON-selected branch's local head to
/// `new`. A response may carry commits labelled with other branch names;
/// those must never regress a local head to a commit that does not contain
/// it. The selected branch is not judged here: its only candidate is the
/// pull's `new_head`, which [`converge_instead_of_stranding`] checked before
/// any worktree or ref write, so a refusal can never wedge a half-updated
/// checkout.
fn other_ref_move_allowed(repo: &SqliteRepository, name: &str, new: &Hash) -> Result<bool> {
    let Some(current) = repo.get_branch_head(name)? else {
        return Ok(true);
    };
    if !pull_move_strands_local_tip(repo, Some(name), &current, new)? {
        return Ok(true);
    }
    output::vlog(&format!(
        "pull: kept local head {} of branch '{name}': the response head {} does not contain it",
        current.short(),
        new.short()
    ));
    Ok(false)
}

fn ensure_commit_present(repo: &SqliteRepository, hash: &Hash, context: &str) -> Result<()> {
    if repo.get_commit(hash)?.is_some() {
        return Ok(());
    }
    Err(OakError::Database(format!(
        "ref publication blocked: {context} points at missing commit {hash}"
    )))
}

/// Resolve the server-advertised response head to one whose commit is
/// actually present locally after staging. Servers predating the
/// branch-scoped head fix report the repo-global head (main's tip) even for
/// branch-scoped pulls; a branch pull never ships that commit (typical
/// trigger: the branch was squash-merged elsewhere, so main's tip is the
/// squash commit), and adopting it would publish a dangling ref. Fall back
/// to the newest commit the response actually shipped for the branch, or to
/// no advance at all — the parent-sync phase of `oak pull` converges the
/// branch with main afterwards.
fn resolve_response_head(
    repo: &SqliteRepository,
    advertised: Option<(String, Hash)>,
    branch_heads_seen: &std::collections::HashMap<String, Hash>,
) -> Result<Option<(String, Hash)>> {
    let Some((branch, head)) = advertised else {
        return Ok(None);
    };
    if repo.get_commit(&head)?.is_some() {
        return Ok(Some((branch, head)));
    }
    let fallback = branch_heads_seen.get(&branch).cloned();
    if let Some(ref fb) = fallback {
        // Commits were shipped but the advertised head wasn't among them —
        // possibly a truncated response. Publishing the newest shipped
        // commit is consistent; flag the oddity instead of dead-ending.
        output::warning(&format!(
            "server advertised head {} for branch '{}' without shipping it; staying at {}",
            head.short(),
            branch,
            fb.short()
        ));
    }
    Ok(fallback.map(|h| (branch, h)))
}

/// What one pull did to a branch's local description (fb-319 receipt).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PulledDescription {
    /// The remote value replaced a different local value.
    Refreshed,
    /// The local value already matched what the response carried.
    Unchanged,
    /// A pending local edit (no confirmed sync baseline) was kept.
    RetainedLocal,
    /// A local edit newer than this response was kept (generation fence).
    RetainedNewerLocal,
}

impl PulledDescription {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PulledDescription::Refreshed => "refreshed",
            PulledDescription::Unchanged => "unchanged",
            PulledDescription::RetainedLocal => "retained_local",
            PulledDescription::RetainedNewerLocal => "retained_newer_local",
        }
    }
}

pub(crate) fn reconcile_pull_branch(
    repo: &SqliteRepository,
    branch: &Branch,
    observed_generation: i64,
) -> Result<PulledDescription> {
    let before = repo
        .get_branch(&branch.name)?
        .and_then(|existing| existing.description);
    let fresh = repo.reconcile_pulled_branch_metadata(branch, observed_generation)?;
    if !fresh {
        output::warning(&format!("Retained newer local description for branch {:?}: the remote response predates a local metadata update. Run `oak pull` again to refresh.", branch.name));
        return Ok(PulledDescription::RetainedNewerLocal);
    }
    if repo.branch_description_pending(&branch.name)? {
        output::warning(&format!(
            "Retained local description for branch {:?}: it differs from the remote and has no confirmed synchronization baseline. Inspect `oak branch list --remote --json`, then use `oak desc` on that branch with your chosen description to publish it.",
            branch.name
        ));
        return Ok(PulledDescription::RetainedLocal);
    }
    let after = repo
        .get_branch(&branch.name)?
        .and_then(|existing| existing.description);
    Ok(if before == after {
        PulledDescription::Unchanged
    } else {
        PulledDescription::Refreshed
    })
}

#[allow(clippy::too_many_arguments)]
fn publish_pull_refs_at_generation(
    repo: &SqliteRepository,
    pull_resp: &PullResponse,
    branch_name: Option<&str>,
    local_head: Option<&Hash>,
    force: bool,
    branch_heads_seen: &std::collections::HashMap<String, Hash>,
    response_head: Option<&(String, Hash)>,
    new_head: Option<&Hash>,
    known_lost_hashes: &[String],
    last_rename_id: i64,
    observed_generation: i64,
    worktree_mode: PullWorktreeMode,
) -> Result<PullRefPublication> {
    let checkout = worktree_mode.publishes_checkout();
    repo.set_foreign_keys(false)?;
    let _fk_guard = super::FkGuard { repo };
    let txn = PublishTxn::begin(repo)?;

    let (renames_applied, highest_rename_id) =
        apply_pull_renames(repo, &pull_resp.renames, last_rename_id)?;

    // Each branch's metadata is reconciled at most once per publication. The
    // response usually repeats the current branch in `branches`; reconciling
    // it a second time against the same `observed_generation` would compare
    // with the generation the first reconcile just advanced and falsely
    // report a "newer local description" (D1).
    let mut reconciled: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut branch_description = None;
    if let Some(br_data) = &pull_resp.branch {
        let br = branch_from_pull_data(br_data)?;
        let outcome = reconcile_pull_branch(repo, &br, observed_generation)?;
        if branch_name == Some(br_data.name.as_str()) {
            branch_description = Some(outcome);
        }
        reconciled.insert(br_data.name.as_str());

        // Set as current if we don't have one.
        if checkout && repo.get_current_branch_name()?.is_none() {
            repo.set_current_branch(&br_data.name)?;
        }
    }

    // Store all branches referenced by commits. Sort parent-before-child so
    // the self-referential FK on branches(parent_branch) is satisfied when FK
    // checks are enabled by a future backend.
    let sorted_branches = super::sort_branches_topologically(
        pull_resp.branches.iter().collect::<Vec<_>>(),
        |b: &&BranchData| b.name.as_str(),
        |b: &&BranchData| b.parent_branch.as_deref(),
    );
    for br_data in sorted_branches {
        if !reconciled.insert(br_data.name.as_str()) {
            continue;
        }
        let status = BranchStatus::from_db_str(&br_data.status);
        // A branch that's already closed on the server and has no local row is
        // finished history (merged or abandoned elsewhere) — don't materialize
        // a tombstone for it.
        if status == BranchStatus::Closed && repo.get_branch(&br_data.name)?.is_none() {
            continue;
        }
        let br = branch_from_pull_data(br_data)?;
        let outcome = reconcile_pull_branch(repo, &br, observed_generation)?;
        if branch_name == Some(br_data.name.as_str()) {
            branch_description = Some(outcome);
        }
    }

    // Set current branch from branches vec if not already set.
    if checkout && pull_resp.branch.is_none() && repo.get_current_branch_name()?.is_none() {
        if let Some(br_data) = pull_resp.branches.first() {
            repo.set_current_branch(&br_data.name)?;
        }
    }

    let mut orphaned_branch = None;
    if force {
        if let (Some(branch), Some(old_tip)) = (branch_name, local_head) {
            let new_branch_head = response_head
                .filter(|(name, _)| name == branch)
                .map(|(_, head)| head)
                .or_else(|| branch_heads_seen.get(branch));
            if let Some(new_branch_head) = new_branch_head {
                if new_branch_head != old_tip
                    && !super::sync::local_history_contains(repo, new_branch_head, old_tip)?
                {
                    orphaned_branch = Some(park_orphaned_branch_in_txn(repo, branch, old_tip)?);
                }
            }
        }
    }

    // `branch_heads_seen` is only "the last shipped commit labelled with
    // this branch" — servers order by timestamp, so it can be a stray
    // (force-pushed-away tip, clock-skewed ancestor), and after a branch
    // rename commits retain their immutable origin `branch_name` rather than
    // the branch's current name. When the server sends authoritative branch
    // heads in `BranchPullData.head`, prefer those and do not invent phantom
    // heads for old renamed names absent from the response's branch list.
    let selected = branch_name;
    let mut authoritative_heads: std::collections::BTreeMap<String, Hash> =
        std::collections::BTreeMap::new();
    let mut listed_branches: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for br_data in pull_resp.branch.iter().chain(pull_resp.branches.iter()) {
        listed_branches.insert(br_data.name.as_str());
        if let Some(head_str) = br_data.head.as_deref() {
            let status = BranchStatus::from_db_str(&br_data.status);
            // Match the closed-branch tombstone policy above: skip closed
            // branches we chose not to materialize locally.
            if status == BranchStatus::Closed && repo.get_branch(&br_data.name)?.is_none() {
                continue;
            }
            let head = Hash::from_hex(head_str).map_err(|e| {
                OakError::Server(format!(
                    "invalid branch head {head_str:?} for branch '{}': {e}",
                    br_data.name
                ))
            })?;
            authoritative_heads.insert(br_data.name.clone(), head);
        }
    }

    for (br_name, br_head) in &authoritative_heads {
        ensure_commit_present(repo, br_head, &format!("branch '{br_name}' head"))?;
        if Some(br_name.as_str()) == selected {
            continue;
        }
        if response_head.is_some_and(|(name, _)| name == br_name) {
            continue;
        }
        if other_ref_move_allowed(repo, br_name, br_head)? {
            repo.set_branch_head(br_name, br_head)?;
        }
    }

    let has_authoritative_heads = !authoritative_heads.is_empty();
    for (br_name, br_head) in branch_heads_seen {
        ensure_commit_present(repo, br_head, &format!("branch '{br_name}' head"))?;
        if authoritative_heads.contains_key(br_name) {
            continue;
        }
        if has_authoritative_heads && !listed_branches.contains(br_name.as_str()) {
            // Do not create a phantom branch_head for a commit's immutable
            // pre-rename origin `branch_name` when the server gave authoritative
            // branch heads.
            continue;
        }
        if Some(br_name.as_str()) == selected {
            continue;
        }
        if response_head.is_some_and(|(name, _)| name == br_name) {
            // Published below from the response head itself.
            continue;
        }
        if other_ref_move_allowed(repo, br_name, br_head)? {
            repo.set_branch_head(br_name, br_head)?;
        }
    }

    if let Some((branch, head)) = response_head {
        ensure_commit_present(repo, head, &format!("response head for branch '{branch}'"))?;
        if Some(branch.as_str()) == selected || other_ref_move_allowed(repo, branch, head)? {
            repo.set_branch_head(branch, head)?;
        } else if force {
            // `--force` adopts the remote for the branch the response is
            // about even when it was not requested — but parks first.
            if let Some(old) = repo.get_branch_head(branch)? {
                let parked = park_orphaned_branch_in_txn(repo, branch, &old)?;
                orphaned_branch.get_or_insert(parked);
            }
            repo.set_branch_head(branch, head)?;
        }
    } else if let (Some(branch), Some(head)) = (branch_name, new_head) {
        // Older servers omit the response head; `new_head` then fell back to
        // the newest shipped commit for the branch (checked pre-materialize).
        if branch_heads_seen.contains_key(branch) {
            repo.set_branch_head(branch, head)?;
        }
    }

    if let Some(head) = new_head.filter(|_| checkout) {
        ensure_commit_present(repo, head, "HEAD")?;
        repo.set_head(head)?;
    }

    if highest_rename_id > last_rename_id {
        repo.set_metadata(MetadataKey::LastRenameId, &highest_rename_id.to_string())?;
    }
    super::known_loss::record_known_lost_blobs(repo, known_lost_hashes)?;

    txn.commit()?;
    Ok(PullRefPublication {
        orphaned_branch,
        renames_applied,
        branch_description,
    })
}

/// Async pull implementation.
/// `endpoint_pull_path` is e.g. "repos/my-repo/pull".
#[allow(clippy::too_many_arguments)]
pub async fn pull_async(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    remote: &str,
    endpoint_pull_path: &str,
    branch_name: Option<&str>,
    local_head: Option<&Hash>,
    force: bool,
    work_tree: &Path,
    api_key: Option<&str>,
) -> Result<()> {
    pull_async_with_stats(
        lock,
        repo,
        remote,
        endpoint_pull_path,
        branch_name,
        local_head,
        force,
        work_tree,
        api_key,
        true,
        PullWorktreeMode::Apply,
    )
    .await
    .map(|_| ())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PullWorktreeMode {
    /// Complete the ordinary pull lifecycle before publishing local refs.
    Apply,
    /// A guarded clone owns the empty destination and will materialize the
    /// selected head once after this fetch publishes its local object graph.
    DeferToClone,
    /// `oak switch NAME` fetches a branch that isn't checked out. Publish
    /// its objects, rows and head only: the working tree still holds the
    /// checked-out snapshot, so HEAD and the current branch stay on it, and
    /// the switch moves the tree (by diff from that snapshot) and then both.
    DeferToSwitch,
}

impl PullWorktreeMode {
    /// Whether publication may point HEAD (and, when none is set, the current
    /// branch) at the pulled branch.
    fn publishes_checkout(self) -> bool {
        !matches!(self, Self::DeferToSwitch)
    }
}

#[derive(Debug, Default)]
pub(crate) struct PullAcquisitionStats {
    pub(crate) response_body_bytes: Option<u64>,
    pub(crate) commits_received: u64,
    pub(crate) trees_received: u64,
    pub(crate) blob_descriptors_received: u64,
    pub(crate) blob_fetch: BlobFetchStats,
    pub(crate) materialization_passes: u64,
    pub(crate) counters_complete: bool,
    /// Description outcome for the requested branch; `None` when the
    /// response did not carry its row or the pull took the 409 re-parent
    /// path (which does not observe the remote description).
    pub(crate) branch_description: Option<PulledDescription>,
    /// What happened to local-only commits when the remote head did not
    /// contain the local tip (409 divergence, or a 200 whose head does not
    /// descend from it). `None`: no divergence was observed.
    pub(crate) local_commits: Option<LocalCommitsOutcome>,
    /// The remote head that did not contain the local tip (200 responses
    /// only; a 409 does not name it).
    pub(crate) divergent_remote_head: Option<Hash>,
    /// `--force` only: the `<branch>.orphaned-<ts>` ref that now holds the
    /// replaced local tip.
    pub(crate) parked_ref: Option<String>,
}

/// Outcome for local-only commits on a divergence. Every variant keeps them
/// reachable; none is a discard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalCommitsOutcome {
    /// The server head is already in local history: nothing moved; the
    /// local commits are simply not pushed yet.
    KeptAhead,
    /// One re-parent commit on the server head; the old local tip is its
    /// `merge_parent_hash`.
    Reparented,
    /// The re-parent overlay overlapped; paused in the conflict flow with
    /// the old tip recorded (`oak pull --continue` / `--abort`).
    Conflict,
    /// `--force`: the old tip was parked on `parked_ref`, then replaced.
    Parked,
    /// The server rejected `since` (first-parent walk), but its head already
    /// contains the local tip through a merge parent: fast-forwarded, no
    /// re-parent commit.
    ContainedByRemote,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn pull_async_with_stats(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    remote: &str,
    endpoint_pull_path: &str,
    branch_name: Option<&str>,
    local_head: Option<&Hash>,
    force: bool,
    work_tree: &Path,
    api_key: Option<&str>,
    emit_human_output: bool,
    worktree_mode: PullWorktreeMode,
) -> Result<PullAcquisitionStats> {
    let client = crate::http::api_client();

    // Build pull URL
    let mut url = format!("{remote}/api/{endpoint_pull_path}");
    let separator = if url.contains('?') { "&" } else { "?" };
    let mut params = Vec::new();
    if let Some(head) = local_head {
        params.push(format!("since={head}"));
    }
    if force {
        params.push("force=true".to_string());
    }
    if let Some(name) = branch_name {
        params.push(format!(
            "branch_name={}",
            oak_core::urlencoding::encode(name)
        ));
    }
    params.push(format!(
        "known_loss_protocol={}",
        super::known_loss::KNOWN_LOSS_PROTOCOL
    ));
    // Accept retention-expired history (older servers ignore the parameter).
    params.push(format!(
        "retention_protocol={}",
        oak_core::protocol::RETENTION_PROTOCOL
    ));

    // Tell the server which rename events we've already applied so it
    // only returns ones we still need to replay.
    let last_rename_id: i64 = repo
        .get_metadata(MetadataKey::LastRenameId)?
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if last_rename_id > 0 {
        params.push(format!("since_rename_id={last_rename_id}"));
    }

    // Sparse checkout: ask the server to ship only the blobs reachable from the
    // active cone. Out-of-cone files still come back in the tree structure (so
    // the manifest hash verifies) but with their content withheld.
    if let Some(cone) =
        SparseCone::from_metadata(repo.get_metadata(MetadataKey::SparsePaths)?.as_deref())
    {
        params.push(format!(
            "paths={}",
            oak_core::urlencoding::encode(&cone.prefixes().join(","))
        ));
        // This exact opt-in tells corrected servers that the client preserves
        // full manifest identities while intentionally storing bytes for only
        // the active cone. Older servers ignore the additive query parameter
        // and may safely overfetch, preserving compatibility.
        params.push(format!(
            "sparse_materialization_protocol={}",
            super::integrity::SPARSE_MATERIALIZATION_PROTOCOL
        ));
    }

    if !params.is_empty() {
        url = format!("{}{}{}", url, separator, params.join("&"));
    }

    let observed_generation = repo.description_generation()?;
    let resp = with_auth(client.get(&url), api_key)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    if resp.status().as_u16() == 404 {
        let repo_path = endpoint_pull_path
            .strip_suffix("/pull")
            .unwrap_or(endpoint_pull_path);
        return Err(super::push::hidden_repo_error(remote, repo_path, api_key));
    }

    if resp.status().as_u16() == 409 {
        // The server doesn't know our `since` commit: this branch's local
        // history isn't anchored on the remote's. Converge by snapshot
        // re-parenting instead of dead-ending (Invariant 2). A branch renamed
        // on the server is renamed here first, so the commits converge onto
        // the branch they belong to rather than onto main.
        if let Some(new_name) = follow_remote_rename(
            repo,
            &client,
            remote,
            endpoint_pull_path,
            branch_name,
            api_key,
        )
        .await?
        {
            return Box::pin(pull_async_with_stats(
                lock,
                repo,
                remote,
                endpoint_pull_path,
                Some(&new_name),
                local_head,
                force,
                work_tree,
                api_key,
                emit_human_output,
                worktree_mode,
            ))
            .await;
        }
        let outcome = reparent_after_divergence(
            lock,
            repo,
            remote,
            branch_name,
            local_head,
            work_tree,
            api_key,
        )
        .await?;
        return Ok(PullAcquisitionStats {
            counters_complete: false,
            local_commits: Some(outcome),
            ..PullAcquisitionStats::default()
        });
    }

    if force && local_head.is_some() {
        output::warning(
            "Force pull: local-only commits will be parked on an orphaned branch, then re-synced from remote",
        );
    }

    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }

    let response_body = resp
        .bytes()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    let pull_resp: PullResponse =
        serde_json::from_slice(&response_body).map_err(|e| OakError::Http(e.to_string()))?;
    if let Some(target) =
        super::access::RepoTarget::for_endpoint(remote, endpoint_pull_path, api_key)
    {
        let learned = crate::crypt_state::refresh(
            repo,
            &target,
            pull_resp.encrypted_paths.as_deref(),
            crate::crypt_state::WhenLocked::Refuse,
        )
        .await?;
        if learned && emit_human_output {
            crate::crypt_state::announce(repo);
        }
    }
    let mut acquisition = PullAcquisitionStats {
        response_body_bytes: Some(response_body.len() as u64),
        commits_received: pull_resp.commits.len() as u64,
        trees_received: pull_resp.trees.len() as u64,
        blob_descriptors_received: pull_resp.blobs.len() as u64,
        counters_complete: true,
        ..PullAcquisitionStats::default()
    };

    let known_lost = super::repo::parse_pull_missing_content(&pull_resp.missing_content)?;
    let response_head = response_head_for_branch(&pull_resp, branch_name)?;
    validate_known_loss_absent_from_selected_head(
        repo,
        &pull_resp,
        response_head.as_ref().map(|(_, head)| head),
        &never_at_head(
            &pull_resp.missing_content,
            response_head.as_ref().map(|(name, _)| name.as_str()),
        )?,
    )?;
    let mut known_lost_hashes: Vec<String> = known_lost.iter().cloned().collect();
    known_lost_hashes.sort();

    // Path permissions: remember which blobs the server withheld as
    // restricted BEFORE materializing, so the working-dir update (and later
    // status/commit) can skip those files with an access message instead of
    // failing the pull as incomplete.
    super::restricted::record_restricted_blobs(repo, &pull_resp.restricted_blobs)?;

    if pull_resp.commits.is_empty() {
        let response_head =
            resolve_response_head(repo, response_head, &std::collections::HashMap::new())?;
        let new_head = response_head
            .as_ref()
            .map(|(_, head)| head.clone())
            .or_else(|| local_head.cloned());
        if let Some(outcome) = converge_instead_of_stranding(
            lock,
            repo,
            remote,
            branch_name,
            local_head,
            new_head.as_ref(),
            force,
            work_tree,
            api_key,
        )
        .await?
        {
            acquisition.local_commits = Some(outcome);
            acquisition.divergent_remote_head = new_head;
            return Ok(acquisition);
        }
        let published = publish_pull_refs_at_generation(
            repo,
            &pull_resp,
            branch_name,
            local_head,
            force,
            &std::collections::HashMap::new(),
            response_head.as_ref(),
            new_head.as_ref(),
            &known_lost_hashes,
            last_rename_id,
            observed_generation,
            worktree_mode,
        )?;
        acquisition.branch_description = published.branch_description;
        if emit_human_output && published.renames_applied > 0 {
            output::info(&format!(
                "Applied {} branch rename(s)",
                published.renames_applied
            ));
        }
        // If the branch we just asked the server to pull was renamed remotely,
        // the server had no commits under the old name and sent the rename
        // log instead. Now that the rename has been applied locally, follow
        // up immediately under the new name so a single `oak pull` advances
        // to any commits pushed after the rename.
        if published.renames_applied > 0 {
            if let Some(requested) = branch_name {
                let mut resolved = requested;
                for rn in &pull_resp.renames {
                    if rn.old_name == resolved {
                        resolved = rn.new_name.as_str();
                    }
                }
                if resolved != requested && repo.get_branch(resolved)?.is_some() {
                    let renamed_head = repo.get_branch_head(resolved)?;
                    return Box::pin(pull_async_with_stats(
                        lock,
                        repo,
                        remote,
                        endpoint_pull_path,
                        Some(resolved),
                        renamed_head.as_ref().or(local_head),
                        force,
                        work_tree,
                        api_key,
                        emit_human_output,
                        worktree_mode,
                    ))
                    .await;
                }
            }
        }
        super::known_loss::report_history(&pull_resp.missing_content);
        // Nothing new upstream, but the working tree may still be missing
        // files by design: in-cone content a sparse checkout never downloaded,
        // or content withheld under path permissions that an admin has since
        // granted. Ask again and write whatever is now readable.
        if worktree_mode == PullWorktreeMode::Apply && new_head.as_ref() == local_head {
            if let Some(head) = local_head {
                hydrate_unwritten_files(
                    lock,
                    repo,
                    work_tree,
                    head,
                    remote,
                    api_key,
                    emit_human_output,
                )
                .await;
            }
        }
        if emit_human_output {
            output::info("Already up to date");
        }
        return Ok(acquisition);
    }

    if emit_human_output {
        output::info(&format!("Pulling {} commit(s)...", pull_resp.commits.len()));
    }

    // Fetch chunks from R2 (or inline from server) and materialize every
    // blob into local SQLite. Shared with `oak clone`.
    let (owner_pull, repo_pull) = super::read_repo_identity(repo)?;
    acquisition.blob_fetch = fetch_and_store_blobs_with_stats(
        repo,
        &pull_resp.blobs,
        BlobFetchContext {
            client: &client,
            remote,
            owner: &owner_pull,
            name: &repo_pull,
            api_key,
            emit_human_output,
            early: None,
        },
    )
    .await?;

    let branch_heads_seen = stage_pull_objects_with_output(repo, &pull_resp, emit_human_output)?;
    // The server may not send every parent of the commits it sends (the merge
    // parent of a re-parented commit was left out). Fetch those before any ref
    // names the commits, so a failure here is a pull to run again.
    let received: Vec<Hash> = pull_resp
        .commits
        .iter()
        .map(|commit| Hash(commit.hash.clone()))
        .collect();
    super::sync::link_branch_history(
        repo,
        &super::sync::HistoryRemote::new(remote, &owner_pull, &repo_pull, api_key),
        &received,
    )
    .await?;
    let response_head = resolve_response_head(repo, response_head, &branch_heads_seen)?;

    // Determine the head to advance the current branch / global head to.
    // Prefer the server's explicit response head for the requested branch; if
    // an older server omits it, fall back to the last commit seen for the
    // branch, then to the local head (no change).
    let new_head: Option<Hash> = response_head
        .as_ref()
        .map(|(_, head)| head.clone())
        .or_else(|| {
            branch_name
                .and_then(|n| branch_heads_seen.get(n).cloned())
                .or_else(|| local_head.cloned())
        });

    // Never replace a local head the response does not descend from: that
    // orphans unpushed local commits (the loopback `oak serve` and older
    // servers answer an unknown `since` with 200 + full history instead of
    // hosted's 409). Converge exactly as a 409 would, before touching the
    // worktree or any ref.
    if let Some(outcome) = converge_instead_of_stranding(
        lock,
        repo,
        remote,
        branch_name,
        local_head,
        new_head.as_ref(),
        force,
        work_tree,
        api_key,
    )
    .await?
    {
        acquisition.local_commits = Some(outcome);
        acquisition.divergent_remote_head = new_head;
        return Ok(acquisition);
    }

    // Refuse to materialize over uncommitted work BEFORE moving any pointers,
    // so a refused pull is a clean, retryable no-op. `update_working_dir`
    // (below) overwrites the files that changed upstream and deletes
    // upstream-removed tracked files, and it trusts every other file to
    // already hold the old head — the clean guard is what proves that. Any
    // pull that reaches the materialize step (`new_head.is_some()`) touches
    // the tree, so the guard keys off that, not just on the current branch
    // advancing. `merge`/`switch` refuse a dirty tree the same way; the
    // 409-divergence path has its own clean probe. `--force` refuses too: it
    // parks replaced commits where they can be recovered, but an uncommitted
    // edit it rewrote would be gone.
    if new_head.is_some() && worktree_mode == PullWorktreeMode::Apply {
        match super::commit::worktree_is_clean_without_storing_blobs(repo, work_tree) {
            Ok(true) => {}
            Ok(false) => return Err(OakError::DirtyWorkingTree(dirty_pull_message(force))),
            // The snapshot the files came from isn't stored, even with what
            // this pull fetched, so nothing says which files hold edits.
            Err(OakError::ManifestNotFound(_)) if force => {
                return Err(OakError::DirtyWorkingTree(
                    "can't tell which files have uncommitted changes, because this checkout's \
                     history is incomplete, so nothing was overwritten. Clone the repository into \
                     a new folder and copy the files you changed into it"
                        .to_string(),
                ))
            }
            Err(error) => return Err(error),
        }
    }

    // Update working directory to match new head, applying upstream
    // deletions relative to the pre-pull head. Keep refs on the old state
    // until this succeeds, so a crash before publication can be retried
    // without exposing a head that the worktree did not reach.
    // A legacy selected-branch clone has an empty, guarded destination. Its
    // caller performs the one final materialization after selecting the exact
    // local branch head, so applying here would rewrite the entire tree twice.
    // `oak switch` likewise moves the tree itself, by diff from the snapshot
    // it holds; applying here (with no local head to diff from) would write
    // every file of the fetched head first.
    let mut worktree_update = crate::worktree_update::WorktreeUpdate::none();
    if worktree_mode == PullWorktreeMode::Apply {
        if let Some(ref head) = new_head {
            let rewrite = if force {
                PullRewrite::Everything
            } else {
                PullRewrite::Changed
            };
            worktree_update = update_working_dir(
                lock,
                work_tree,
                repo,
                local_head,
                head,
                &known_lost,
                rewrite,
            )?;
            acquisition.materialization_passes = 1;
        }
    }

    let published = publish_pull_refs_at_generation(
        repo,
        &pull_resp,
        branch_name,
        local_head,
        force,
        &branch_heads_seen,
        response_head.as_ref(),
        new_head.as_ref(),
        &known_lost_hashes,
        last_rename_id,
        observed_generation,
        worktree_mode,
    )?;
    // The refs now name the tree on disk: the update is no longer in flight.
    worktree_update.finish();
    acquisition.branch_description = published.branch_description;
    if emit_human_output && published.renames_applied > 0 {
        output::info(&format!(
            "Applied {} branch rename(s)",
            published.renames_applied
        ));
    }
    super::known_loss::report_history(&pull_resp.missing_content);
    if let Some(orphan) = published.orphaned_branch {
        if emit_human_output {
            output::info(&format!(
                "Parked local commits as '{orphan}' (recover with `oak switch {}`)",
                output::shell_quote(&orphan)
            ));
        }
        acquisition.local_commits = Some(LocalCommitsOutcome::Parked);
        acquisition.parked_ref = Some(orphan);
    }
    if emit_human_output {
        output::success(&format!("Pulled {} commit(s)", pull_resp.commits.len()));
    }

    Ok(acquisition)
}

/// Rename the checked-out branch `branch_name` as the server did, when the
/// server no longer has it under this name. The ordinary pull response
/// carries renames too, but a pull with unpushed commits is answered 409
/// without one. Returns the new name when the branch was renamed.
async fn follow_remote_rename(
    repo: &SqliteRepository,
    client: &reqwest::Client,
    remote: &str,
    endpoint_pull_path: &str,
    branch_name: Option<&str>,
    api_key: Option<&str>,
) -> Result<Option<String>> {
    let (Some(branch), Some(endpoint)) = (branch_name, endpoint_pull_path.strip_suffix("/pull"))
    else {
        return Ok(None);
    };
    if repo.get_current_branch_name()?.as_deref() != Some(branch)
        || super::push::fetch_remote_branch_head(client, remote, endpoint, branch, api_key)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let new_name =
        match super::push::renamed_on_server(repo, client, remote, endpoint, branch, api_key).await
        {
            Ok(Some(new_name)) => new_name,
            Ok(None) => return Ok(None),
            Err(error) => {
                output::vlog(&format!("pull: could not check for a rename: {error}"));
                return Ok(None);
            }
        };
    if repo.get_branch(&new_name)?.is_some() || repo.get_branch_head(&new_name)?.is_some() {
        output::warning(&format!(
            "'{branch}' was renamed to '{new_name}' on the server, but a local branch already has \
             that name; keeping '{branch}'"
        ));
        return Ok(None);
    }
    repo.rename_branch(branch, &new_name)?;
    output::info(&format!(
        "'{branch}' was renamed to '{new_name}' on the server; renamed it here too"
    ));
    Ok(Some(new_name))
}

/// Why a pull refused a working tree with uncommitted changes, and how to go
/// on without losing them.
fn dirty_pull_message(force: bool) -> String {
    if force {
        "working tree has uncommitted changes, which `oak pull --force` would overwrite. Run \
         `oak commit` first (the forced pull then keeps that commit on a `<branch>.orphaned-...` \
         branch), or `oak reset` to discard them, then run `oak pull --force` again"
            .to_string()
    } else {
        "working tree has uncommitted changes. Run `oak commit` to keep them \
         (or `oak reset` to discard them), then run `oak pull` again"
            .to_string()
    }
}

/// Client-side divergence check for a successful (200) pull response. When
/// adopting `new_head` would strand the local tip, report it and converge
/// through [`reparent_after_divergence`] — the same path a hosted 409 takes —
/// so local commits are kept (already-anchored: no movement; diverged: one
/// re-parent commit whose `merge_parent_hash` is the old tip; overlapping
/// edits: the normal conflict flow). `--force` keeps its park-then-replace
/// semantics. Returns the local-commit outcome when the pull was handled
/// here (a conflict pause is the `MergeConflict` error, as for a 409).
#[allow(clippy::too_many_arguments)]
async fn converge_instead_of_stranding(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    remote: &str,
    branch_name: Option<&str>,
    local_head: Option<&Hash>,
    new_head: Option<&Hash>,
    force: bool,
    work_tree: &Path,
    api_key: Option<&str>,
) -> Result<Option<LocalCommitsOutcome>> {
    if force {
        return Ok(None);
    }
    let (Some(old), Some(new)) = (local_head, new_head) else {
        return Ok(None);
    };
    if !pull_move_strands_local_tip(repo, branch_name, old, new)? {
        return Ok(None);
    }
    output::warning(&format!(
        "Remote head {} does not contain local commit {}; keeping local commits instead of resetting to the remote",
        new.short(),
        old.short()
    ));
    reparent_after_divergence(
        lock,
        repo,
        remote,
        branch_name,
        local_head,
        work_tree,
        api_key,
    )
    .await
    .map(Some)
}

/// Converge a diverged branch after the server rejected our `since` (HTTP
/// 409): snapshot re-parenting per Invariant 2. The branch's changes are
/// overlaid onto the server's current snapshot as one new commit; overlapping
/// edits route into the EXISTING `oak pull --continue` / `--abort` conflict
/// flow. Local commits are never discarded — the old tip stays reachable via
/// the new commit's `merge_parent_hash`.
async fn reparent_after_divergence(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    remote: &str,
    branch_name: Option<&str>,
    local_head: Option<&Hash>,
    work_tree: &Path,
    api_key: Option<&str>,
) -> Result<LocalCommitsOutcome> {
    let Some(branch) = branch_name else {
        return Err(OakError::DetachedHeadCommit(
            "HEAD is detached (no current branch), so there is no branch to pull into; nothing \
             was changed. Create a branch here with `oak switch -c <name>` (it keeps your \
             uncommitted edits), or go back to one with `oak switch <branch>`."
                .to_string(),
        ));
    };
    if local_head.is_none() {
        return Err(OakError::LocalCommitsNotInRemoteHistory);
    }
    // Only re-parent the checked-out branch: every mutation below (heads,
    // conflict write-out, worktree reset) assumes it.
    if repo.get_current_branch_name()?.as_deref() != Some(branch) {
        return Err(OakError::LocalCommitsNotInRemoteHistory);
    }
    let (owner, repo_name) = super::read_repo_identity(repo)?;

    // The server moved this branch, maybe since `main` was asked for.
    super::sync::forget_remote_head(repo, Some(remote));
    // Refresh canonical main first: stores the server's main head verbatim,
    // backfills ancestry for the LCA finder, and repoints anything still
    // anchored on a synthetic main duplicate (Invariant 1). Best-effort —
    // the re-parent itself fetches what it needs.
    if let Err(e) = super::sync::fetch_parent_from_server_with_remote_quiet(
        repo,
        oak_core::DEFAULT_BRANCH,
        None,
        true,
        super::sync::AncestryNeed::Complete,
    )
    .await
    {
        output::vlog(&format!("pull: main refresh before re-parent failed: {e}"));
    }

    // Probe dirtiness BEFORE moving any pointers — the probe compares the
    // working tree against the current head.
    let worktree_clean = super::commit::worktree_is_clean_without_storing_blobs(repo, work_tree)?;

    match super::sync::prepare_reparent(repo, remote, &owner, &repo_name, branch, api_key).await? {
        super::sync::ReparentCheck::AlreadyAnchored => {
            output::info("Already up to date (local commits not pushed yet)");
            Ok(LocalCommitsOutcome::KeptAhead)
        }
        super::sync::ReparentCheck::RemoteContainsTip { seed } => {
            if !worktree_clean {
                return Err(OakError::DirtyWorkingTree(dirty_pull_message(false)));
            }
            let old_tip = repo.get_branch_head(branch)?;
            // Tree first, refs last (same crash-safety order as a normal pull).
            // The clean probe above proved the tree holds the old tip.
            let worktree_update = update_working_dir(
                lock,
                work_tree,
                repo,
                old_tip.as_ref(),
                &seed,
                &std::collections::HashSet::new(),
                PullRewrite::Changed,
            )?;
            let txn = PublishTxn::begin(repo)?;
            repo.set_branch_head(branch, &seed)?;
            repo.set_head(&seed)?;
            txn.commit()?;
            worktree_update.finish();
            output::success(&format!(
                "Fast-forwarded '{branch}' to {} (it already contains your commits)",
                seed.short()
            ));
            Ok(LocalCommitsOutcome::ContainedByRemote)
        }
        super::sync::ReparentCheck::Ready(plan) => {
            // Converging moves the branch and rewrites the tree. Over
            // uncommitted edits that would leave the remote side's changes
            // unmaterialized, and the next `oak commit` would silently revert
            // them. Refuse before any ref or file write, like a fast-forward
            // pull does; content-addressed objects fetched above are inert.
            if !worktree_clean {
                return Err(OakError::DirtyWorkingTree(format!(
                    "the remote branch diverged from your local commits and the working tree has \
                     uncommitted changes. Run `oak commit` (or `oak reset` to discard them), then \
                     `oak pull` again to converge onto {}@{}; nothing was moved",
                    plan.seed_branch_name,
                    plan.seed.short()
                )));
            }
            if plan.conflict_count() > 0 {
                super::sync::write_sync_conflict_state(
                    lock,
                    repo,
                    work_tree,
                    branch,
                    &plan.seed_branch_name,
                    Some(&plan.seed),
                    Some(&plan.old_tip),
                    &plan.old_tip_root,
                    &plan.merge,
                )?;
                return Err(OakError::MergeConflict(plan.conflict_count()));
            }
            let result = super::sync::complete_reparent(
                Some(lock),
                repo,
                work_tree,
                branch,
                &plan,
                worktree_clean,
            )?;
            output::success(&format!(
                "Re-parented '{branch}' onto {}@{} (local commits kept)",
                plan.seed_branch_name,
                plan.seed.short()
            ));
            output::item(&format!("commit {}", result.commit.short()));
            if !result.reset_worktree {
                output::warning("Preserved uncommitted changes in the working tree.");
            }
            Ok(LocalCommitsOutcome::Reparented)
        }
    }
}

fn park_orphaned_branch_in_txn(
    repo: &SqliteRepository,
    branch: &str,
    tip: &Hash,
) -> Result<String> {
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let mut orphan = format!("{branch}.orphaned-{ts}");
    let mut n = 2;
    while repo.get_branch(&orphan)?.is_some() {
        orphan = format!("{branch}.orphaned-{ts}-{n}");
        n += 1;
    }
    let row = Branch::new(
        orphan.clone(),
        Some(format!(
            "local commits parked by `oak pull --force` from '{branch}'"
        )),
        Some(oak_core::DEFAULT_BRANCH.to_string()),
    );
    repo.store_branch(&row)?;
    repo.set_branch_head(&orphan, tip)?;
    Ok(orphan)
}

/// Best-effort hydration pass for a pull that brought nothing new: fetch the
/// in-cone blobs of `head` that were never downloaded (previously withheld
/// ones included, so a fresh grant is picked up), then write the files that
/// are still absent on disk. Never fails the pull — a hydration problem is a
/// warning, and the next pull retries.
async fn hydrate_unwritten_files(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    work_tree: &Path,
    head: &Hash,
    remote: &str,
    api_key: Option<&str>,
    emit_human_output: bool,
) {
    if let Err(error) = hydrate_unwritten_files_inner(
        lock,
        repo,
        work_tree,
        head,
        remote,
        api_key,
        emit_human_output,
    )
    .await
    {
        output::warning(&format!(
            "Could not download files missing from the working tree: {error}"
        ));
    }
}

async fn hydrate_unwritten_files_inner(
    lock: &WorkdirLock,
    repo: &SqliteRepository,
    work_tree: &Path,
    head: &Hash,
    remote: &str,
    api_key: Option<&str>,
    emit_human_output: bool,
) -> Result<()> {
    let cone = SparseCone::from_metadata(repo.get_metadata(MetadataKey::SparsePaths)?.as_deref());
    // A full checkout with nothing withheld already holds every blob; skip
    // the O(files) scan on the common no-op pull.
    if cone.is_none() && super::restricted::load_restricted_blobs(repo).is_empty() {
        return Ok(());
    }
    let Some(commit) = repo.get_commit(head)? else {
        return Ok(());
    };
    let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? else {
        return Ok(());
    };
    let in_scope = |path: &str| cone.as_ref().is_none_or(|c| c.covers(path));
    let to_fetch = super::hydrate::unhydrated_blobs(repo, &manifest, &in_scope)?;
    let withheld: HashSet<String> = if to_fetch.is_empty() {
        HashSet::new()
    } else {
        let (owner, name) = super::read_repo_identity(repo)?;
        let source = super::hydrate::FetchSource {
            remote: remote.to_string(),
            owner,
            name,
            api_key: api_key.map(str::to_string),
        };
        super::hydrate::fetch_blobs(repo, &source, &to_fetch)
            .await?
            .into_iter()
            .map(|h| h.0)
            .collect()
    };
    let fetched: HashSet<&str> = to_fetch
        .iter()
        .map(Hash::as_str)
        .filter(|h| !withheld.contains(*h))
        .collect();
    let written =
        super::hydrate::write_unwritten_files(lock, work_tree, repo, &manifest, &fetched)?;
    if emit_human_output && !written.is_empty() {
        output::info(&format!(
            "Downloaded {} file(s) missing from the working tree",
            written.len()
        ));
    }
    let still_withheld = manifest
        .entries
        .iter()
        .filter(|e| in_scope(&e.path) && withheld.contains(e.blob_hash.as_str()))
        .count();
    if emit_human_output && still_withheld > 0 {
        output::warning(&super::restricted::withheld_summary(still_withheld));
    }
    Ok(())
}

/// How much of the working tree a pull's branch update rewrites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PullRewrite {
    /// The working tree holds the old head's snapshot — the clean guard
    /// passed — so only the files that differ between the two heads are
    /// written, plus any file the old head withheld (restricted) whose blob
    /// this pull brought in: its marker keeps the absent file from reading as
    /// a deletion, and [`update_working_dir`] writes it once the bytes land.
    Changed,
    /// Write every file of the new head, whatever the old one held: what
    /// `--force` does once the clean guard passed. O(files).
    Everything,
}

/// Update working directory to match the given commit, treating the pull as a
/// fast-forward from `old_head`: files that differ between the two heads are
/// written (every file of `head` with [`PullRewrite::Everything`]), and any
/// path tracked at `old_head` but absent from `head` — a deletion that
/// happened upstream — is removed from disk (and from the stat cache).
/// The user's untracked files are preserved. Without the deletion pass, a
/// file deleted upstream stayed on disk and, because Oak commits are
/// whole-worktree snapshots, silently resurrected on the next `oak commit`.
///
/// The two heads are compared by tree diff, which reads only the directories
/// that differ, so a one-file pull doesn't flatten either snapshot. Every
/// blob the update writes is checked before the first file is touched, and
/// callers publish refs only after this returns.
pub(crate) fn update_working_dir(
    lock: &WorkdirLock,
    path: &Path,
    repo: &SqliteRepository,
    old_head: Option<&Hash>,
    head: &Hash,
    declared_known_lost: &std::collections::HashSet<String>,
    rewrite: PullRewrite,
) -> Result<crate::worktree_update::WorktreeUpdate> {
    let commit = repo
        .get_commit(head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    let new_root = commit.manifest_hash;
    if !repo.has_tree(&new_root)? {
        return Err(OakError::ManifestNotFound(new_root.to_string()));
    }

    // The pre-pull head's snapshot drives the diff. Tolerant lookups: a
    // missing old commit or root tree just means nothing tracked to compare
    // against (e.g. a fresh clone) — every file is written, none deleted.
    let old_root = match old_head {
        Some(h) => match repo.get_commit(h)? {
            Some(c) if repo.has_tree(&c.manifest_hash)? => c.manifest_hash,
            _ => oak_core::Tree::empty_hash(),
        },
        None => oak_core::Tree::empty_hash(),
    };
    let mut fetch = |hash: &Hash| {
        repo.get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))
    };
    let mut plan = super::merge_tree::WorktreeDiff::between(
        repo,
        &old_root,
        &new_root,
        super::merge_tree::Removed::Delete,
        &mut fetch,
    )?;
    if rewrite == PullRewrite::Everything {
        plan = plan.rewrite_everything(
            repo.decode_entries(oak_core::flatten_tree(&new_root, &mut fetch)?)?,
        );
    }
    let target = plan.target();

    let allow_partial = std::env::var("OAK_ALLOW_PARTIAL_CLONE")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));

    // In a sparse checkout, out-of-cone files are intentionally withheld by the
    // server, so their absence here is expected — not a broken pull. Only
    // in-cone entries must have their blobs present.
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(oak_core::MetadataKey::SparsePaths)?
            .as_deref(),
    );

    // Files the server withheld under path-based permissions can't
    // materialize: skip them with an access message rather than failing the
    // pull as incomplete. (Absence + the recorded restricted marker is what
    // status/commit later use to avoid reporting them as deletions.)
    let restricted: std::collections::HashSet<String> =
        super::restricted::restricted_paths_in_manifest(repo, target)
            .into_iter()
            .collect();
    let mut known_lost: std::collections::HashSet<String> =
        super::known_loss::known_lost_paths_in_manifest(repo, target)
            .into_iter()
            .collect();
    known_lost.extend(
        target
            .entries
            .iter()
            .filter(|entry| declared_known_lost.contains(entry.blob_hash.as_str()))
            .map(|entry| entry.path.clone()),
    );

    // The empty blob is derivable from its hash alone, so reconstruct it up
    // front rather than reporting it as a blob the server failed to ship.
    // (`apply_manifest` does the same for the callers that reach it directly;
    // this pull path has its own preflight below.)
    oak_core::ensure_empty_blobs_in_manifest(repo, target)?;

    // Same rationale as `clone_repo`'s `write_working_directory`: a silent
    // skip on a missing blob produces a partial working tree that
    // masquerades as "everything modified" in `oak status`. Surface the gap
    // as a hard error instead — unless the operator opts into a partial pull
    // with OAK_ALLOW_PARTIAL_CLONE=1 to recover from a server in a broken
    // state. Checked up front so the error fires before any file is touched.
    if !allow_partial {
        for entry in &target.entries {
            if cone.as_ref().is_some_and(|c| !c.covers(&entry.path)) {
                continue;
            }
            if restricted.contains(&entry.path) {
                continue;
            }
            if known_lost.contains(&entry.path) {
                continue;
            }
            if !repo.has_blob(&entry.blob_hash)? {
                return Err(OakError::Server(format!(
                    "pull is missing blob {} for '{}'. The server didn't send \
                     its content. Set OAK_ALLOW_PARTIAL_CLONE=1 to skip \
                     missing files instead.",
                    entry.blob_hash, entry.path,
                )));
            }
        }
    }

    let (report, update) = plan.apply_with(
        lock,
        path,
        repo,
        if allow_partial || !restricted.is_empty() || !known_lost.is_empty() {
            MissingBlobs::Skip
        } else {
            MissingBlobs::Error
        },
        None,
    )?;

    // Files the old head withheld whose content this pull brought in are the
    // same in both heads, so the tree diff above never writes them. Their
    // restricted marker kept the clean guard from reading them as deleted;
    // write them now that the bytes are here (only where nothing is on disk).
    if rewrite == PullRewrite::Changed && !super::restricted::load_restricted_blobs(repo).is_empty()
    {
        if let Some(full) = repo.get_manifest(&new_root)? {
            super::hydrate::write_unwritten_files(lock, path, repo, &full, &HashSet::new())?;
        }
    }

    // Split the skips: restricted paths get the access message; anything else
    // only ever skips under OAK_ALLOW_PARTIAL_CLONE (the preflight above hard
    // errors otherwise).
    let (restricted_skips, remaining_skips): (Vec<&String>, Vec<&String>) = report
        .skipped
        .iter()
        .partition(|p| restricted.contains(p.as_str()));
    let (known_lost_skips, partial_skips): (Vec<&String>, Vec<&String>) = remaining_skips
        .into_iter()
        .partition(|p| known_lost.contains(p.as_str()));
    if !restricted_skips.is_empty() {
        output::warning(&super::restricted::withheld_summary(restricted_skips.len()));
        for p in &restricted_skips {
            output::warning(&format!("  - {p}"));
        }
    }
    if !known_lost_skips.is_empty() {
        output::warning(&super::known_loss::warning(known_lost_skips.len()));
        for path in &known_lost_skips {
            output::warning(&format!("  - {path}"));
        }
    }
    if !partial_skips.is_empty() {
        output::warning(&format!(
            "OAK_ALLOW_PARTIAL_CLONE: skipped {} missing file(s):",
            partial_skips.len()
        ));
        for p in &partial_skips {
            output::warning(&format!("  - {p}"));
        }
    }

    Ok(update)
}

#[cfg(test)]
mod chunk_batch_body_tests {
    use super::{chunk_batch_body, chunk_url_token};
    use std::collections::HashMap;

    fn url(hash: &str) -> String {
        format!("https://cdn.example/ws/acme/chunks/{hash}?t=acme.1700000000.{hash}.c2ln")
    }

    #[test]
    fn extracts_the_t_query_param() {
        assert_eq!(
            chunk_url_token(&url("ab12")).as_deref(),
            Some("acme.1700000000.ab12.c2ln")
        );
        assert_eq!(
            chunk_url_token("https://cdn.example/ws/acme/chunks/ab12?x=1&t=tok%2E1").as_deref(),
            Some("tok.1")
        );
        assert_eq!(chunk_url_token("https://cdn.example/chunks/ab12"), None);
        assert_eq!(chunk_url_token("https://cdn.example/chunks/ab12?t="), None);
        assert_eq!(chunk_url_token("not a url"), None);
    }

    #[test]
    fn body_carries_parallel_tokens_when_every_hash_has_one() {
        let group = vec!["aa".to_string(), "bb".to_string()];
        let urls: HashMap<String, String> = group.iter().map(|h| (h.clone(), url(h))).collect();
        assert_eq!(
            chunk_batch_body(&group, &urls),
            serde_json::json!({
                "hashes": ["aa", "bb"],
                "tokens": ["acme.1700000000.aa.c2ln", "acme.1700000000.bb.c2ln"],
            })
        );
    }

    #[test]
    fn body_omits_tokens_when_any_hash_lacks_one() {
        let group = vec!["aa".to_string(), "bb".to_string(), "cc".to_string()];
        let mut urls: HashMap<String, String> = HashMap::new();
        urls.insert("aa".into(), url("aa"));
        urls.insert("bb".into(), "https://cdn.example/ws/acme/chunks/bb".into());
        // "cc" has no per-chunk URL at all.
        assert_eq!(
            chunk_batch_body(&group, &urls),
            serde_json::json!({ "hashes": ["aa", "bb", "cc"] })
        );
    }
}

#[cfg(test)]
mod verify_blob_content_tests {
    use super::{
        store_verified_blob_chunks, validate_blob_mapping_descriptor, verify_blob_content,
    };
    use oak_core::{hash_bytes, Blob, ChunkInfo, Hash, Repository, SqliteRepository};

    #[test]
    fn matching_content_passes_through() {
        let content = b"hello world".to_vec();
        let expected = hash_bytes(&content);
        let v = verify_blob_content(content.clone(), &expected).unwrap();
        assert!(!v.repaired);
        assert_eq!(v.content, content);
    }

    /// The blob-store/chunk skew: the server chunked the zstd-compressed
    /// at-rest bytes, so reassembly yields a zstd frame of the true content
    /// under the plaintext blob hash. Must decompress and verify.
    #[test]
    fn zstd_frame_of_true_content_is_repaired() {
        let plaintext = "the real file content\n".repeat(50).into_bytes();
        let expected = hash_bytes(&plaintext);
        let frame = zstd::encode_all(&plaintext[..], 3).unwrap();
        assert_ne!(hash_bytes(&frame), expected);
        let v = verify_blob_content(frame, &expected).unwrap();
        assert!(v.repaired);
        assert_eq!(v.content, plaintext);
    }

    #[test]
    fn corrupt_content_is_rejected_not_stored() {
        let expected = hash_bytes(b"what the server promised");
        assert!(verify_blob_content(b"something else entirely".to_vec(), &expected).is_err());
        // A valid zstd frame of the WRONG plaintext must also be rejected.
        let frame = zstd::encode_all(&b"wrong plaintext"[..], 3).unwrap();
        assert!(verify_blob_content(frame, &expected).is_err());
        // And garbage that merely starts with the zstd magic.
        let mut garbage = vec![0x28, 0xB5, 0x2F, 0xFD];
        garbage.extend_from_slice(b"not a real frame");
        assert!(verify_blob_content(garbage, &Hash(expected.0.clone())).is_err());
    }

    #[test]
    fn mapping_extent_checked_add_rejects_overflow() {
        let blob = "aa".repeat(32);
        let first = "bb".repeat(32);
        let second = "cc".repeat(32);
        let error = validate_blob_mapping_descriptor(
            &blob,
            u64::MAX,
            [
                (first.as_str(), 0, u64::MAX),
                (second.as_str(), u64::MAX, 1),
            ],
        )
        .unwrap_err();
        assert!(error.to_string().contains("offsets overflow"));
    }

    #[test]
    fn mapping_rejects_non_blake3_chunk_hash_shape() {
        let blob = "aa".repeat(32);
        let sha1_shaped = "bb".repeat(20);
        let error =
            validate_blob_mapping_descriptor(&blob, 1, [(sha1_shaped.as_str(), 0, 1)]).unwrap_err();
        assert!(error.to_string().contains("non-canonical chunk hash"));
    }

    #[test]
    fn verified_mapping_replaces_stale_rows_instead_of_appending() {
        let temp = tempfile::tempdir().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let content = b"replacement mapping".to_vec();
        let blob = Blob::new(content.clone());
        repo.store_blob(&blob).unwrap();
        let stale = hash_bytes(b"stale chunk");
        repo.store_chunk(&stale, b"stale chunk").unwrap();
        repo.store_blob_chunks(
            &blob.hash,
            &[ChunkInfo {
                hash: stale,
                offset: 0,
                length: 11,
            }],
        )
        .unwrap();
        repo.store_chunk(&blob.hash, &content).unwrap();

        store_verified_blob_chunks(
            &repo,
            &blob.hash,
            vec![ChunkInfo {
                hash: blob.hash.clone(),
                offset: 0,
                length: content.len() as u32,
            }],
            false,
        )
        .unwrap();

        let mapping = repo.get_blob_chunks(&blob.hash).unwrap().unwrap();
        assert_eq!(mapping.len(), 1);
        assert_eq!(mapping[0].hash, blob.hash);
        assert_eq!(mapping[0].length, content.len() as u32);
    }
}

#[cfg(test)]
mod arrived_chunk_tests {
    use super::*;

    #[test]
    fn a_chunk_is_kept_as_it_came_and_a_damaged_one_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let content = b"compresses well ".repeat(40_000);
        let hash = oak_core::hash_bytes(&content);
        let sent = oak_core::chunk_encode(&content);
        assert!(sent.len() < content.len());

        let (chunk, _) = check_stored(hash.clone(), sent.clone(), None).unwrap();
        assert!(chunk.zstd);
        assert_eq!(chunk.stored, sent, "not compressed a second time");
        assert_eq!(chunk.size, content.len() as u64);
        repo.store_encoded_chunks(&[chunk]).unwrap();
        assert_eq!(repo.get_chunk(&hash).unwrap().unwrap(), content);

        let mut damaged = content;
        damaged[7] ^= 1;
        assert!(check_stored(hash.clone(), damaged, None).is_err());
        let mut damaged = sent;
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        assert!(check_stored(hash, damaged, None).is_err());
    }

    /// The chunks of a large file are not hashed one by one again, so the
    /// hash of the whole has to catch one that changed in the local store.
    #[test]
    fn a_large_file_is_not_recorded_over_a_chunk_that_changed() {
        let temp = tempfile::tempdir().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let part = |byte: u8| vec![byte; oak_core::LARGE_FILE_THRESHOLD as usize / 4];
        let parts: Vec<Vec<u8>> = (0..5).map(part).collect();
        let whole = oak_core::hash_bytes(&parts.concat());
        let mut offset = 0;
        let mut mapping = Vec::new();
        let mut chunks = Vec::new();
        for content in parts {
            let hash = oak_core::hash_bytes(&content);
            mapping.push(ChunkInfo {
                hash: hash.clone(),
                offset,
                length: content.len() as u32,
            });
            offset += content.len() as u64;
            chunks.push(check_stored(hash, content, None).unwrap().0);
        }
        // `store_encoded_chunks` trusts its caller: put one in with a byte off.
        let good = std::mem::replace(&mut chunks[3].stored, part(9));
        repo.store_encoded_chunks(&chunks).unwrap();
        assert!(!store_large_from_chunks(&repo, &whole, &mapping).unwrap());
        assert!(!repo.has_blob(&whole).unwrap());

        repo.delete_chunk(&mapping[3].hash).unwrap();
        chunks[3].stored = good;
        repo.store_encoded_chunks(&chunks[3..4]).unwrap();
        assert!(store_large_from_chunks(&repo, &whole, &mapping).unwrap());
        assert!(repo.has_blob(&whole).unwrap());
    }
}

#[cfg(test)]
mod pull_ingest_publish_tests {
    use super::{
        resolve_response_head, stage_pull_objects, validate_known_loss_absent_from_selected_head,
        BranchData, BranchRenameData, CommitData, PullResponse,
    };
    use oak_core::protocol::{tree_to_wire, BlobData, FileChangeData};
    use oak_core::{
        Branch, ChangeType, Commit, FileChange, FileMode, Hash, MetadataKey, Repository,
        SqliteRepository, Tree, TreeEntry, TreeEntryKind,
    };
    use tempfile::TempDir;

    #[allow(clippy::too_many_arguments)]
    fn publish_pull_refs(
        repo: &SqliteRepository,
        response: &PullResponse,
        branch: Option<&str>,
        local_head: Option<&Hash>,
        force: bool,
        heads: &std::collections::HashMap<String, Hash>,
        response_head: Option<&(String, Hash)>,
        new_head: Option<&Hash>,
        known_lost: &[String],
        rename_id: i64,
    ) -> oak_core::Result<super::PullRefPublication> {
        super::publish_pull_refs_at_generation(
            repo,
            response,
            branch,
            local_head,
            force,
            heads,
            response_head,
            new_head,
            known_lost,
            rename_id,
            repo.description_generation()?,
            super::PullWorktreeMode::Apply,
        )
    }

    fn repo() -> (TempDir, SqliteRepository) {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        (temp, repo)
    }

    #[test]
    fn pull_refreshes_remote_description_without_moving_heads() {
        let (_temp, repo) = repo();
        let mut remote = branch("feature");
        repo.store_branch(&super::branch_from_pull_data(&remote).unwrap())
            .unwrap();
        remote.description = Some("updated remotely".to_string());
        let (mut response, _) = response_for("feature");
        response.branches = vec![remote];
        response.commits.clear();
        response.head = None;
        for _ in 0..2 {
            publish_pull_refs(
                &repo,
                &response,
                Some("feature"),
                None,
                false,
                &std::collections::HashMap::new(),
                None,
                None,
                &[],
                0,
            )
            .unwrap();
            assert_eq!(
                repo.get_branch("feature")
                    .unwrap()
                    .unwrap()
                    .description
                    .as_deref(),
                Some("updated remotely")
            );
            assert_eq!(repo.get_branch_head("feature").unwrap(), None);
        }
    }

    #[test]
    fn pull_refreshing_current_branch_listed_twice_does_not_warn_retained() {
        // D1: the response carries the current branch both as `branch` and
        // inside `branches`; the refresh must not report a retained newer
        // local description it did not retain.
        let (_temp, repo) = repo();
        let mut remote = branch("feature");
        repo.store_branch(&super::branch_from_pull_data(&remote).unwrap())
            .unwrap();
        remote.description = Some("updated remotely".to_string());
        let (mut response, _) = response_for("feature");
        response.branch = Some(super::BranchData {
            description: remote.description.clone(),
            ..branch("feature")
        });
        response.branches = vec![remote];
        response.commits.clear();
        response.head = None;

        crate::output::begin_capture();
        let result = publish_pull_refs(
            &repo,
            &response,
            Some("feature"),
            None,
            false,
            &std::collections::HashMap::new(),
            None,
            None,
            &[],
            0,
        );
        let captured = crate::output::end_capture();
        result.unwrap();

        assert!(!captured.contains("Retained"), "{captured}");
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("updated remotely")
        );
    }

    #[test]
    fn pull_warns_retained_only_when_local_description_is_newer() {
        let (_temp, repo) = repo();
        let mut remote = branch("feature");
        repo.store_branch(&super::branch_from_pull_data(&remote).unwrap())
            .unwrap();
        // The pull observed the metadata clock before a concurrent local edit.
        let observed = repo.description_generation().unwrap();
        repo.edit_branch_description("feature", "newer local text")
            .unwrap();
        remote.description = Some("stale remote text".to_string());
        let (mut response, _) = response_for("feature");
        response.branch = Some(super::BranchData {
            description: remote.description.clone(),
            ..branch("feature")
        });
        response.branches = vec![remote];
        response.commits.clear();
        response.head = None;

        crate::output::begin_capture();
        let result = super::publish_pull_refs_at_generation(
            &repo,
            &response,
            Some("feature"),
            None,
            false,
            &std::collections::HashMap::new(),
            None,
            None,
            &[],
            0,
            observed,
            super::PullWorktreeMode::Apply,
        );
        let captured = crate::output::end_capture();
        result.unwrap();

        assert_eq!(
            captured.matches("Retained newer local description").count(),
            1,
            "{captured}"
        );
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("newer local text")
        );
    }

    #[test]
    fn pull_preserves_pending_description_until_matching_acknowledgement() {
        let (_temp, repo) = repo();
        let remote = branch("feature");
        repo.store_branch(&super::branch_from_pull_data(&remote).unwrap())
            .unwrap();
        repo.edit_branch_description("feature", "my unsynced text")
            .unwrap();
        repo.update_branch_status("feature", oak_core::BranchStatus::Closed)
            .unwrap();
        let (mut response, _) = response_for("feature");
        response.branch = Some(remote);
        response.branches.clear();
        response.commits.clear();
        response.head = None;
        let publish = |response: &PullResponse| {
            publish_pull_refs(
                &repo,
                response,
                Some("feature"),
                None,
                false,
                &std::collections::HashMap::new(),
                None,
                None,
                &[],
                0,
            )
            .unwrap();
        };
        crate::output::begin_capture();
        publish(&response);
        let warning = crate::output::end_capture();
        assert!(warning.contains("Retained local description"));
        assert!(warning.contains("oak branch list --remote --json"));
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("my unsynced text")
        );
        assert!(repo.branch_description_pending("feature").unwrap());
        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().status,
            oak_core::BranchStatus::Closed
        );
        // An older publication completing after a newer local edit cannot clear it.
        repo.acknowledge_branch_description(
            "feature",
            Some("older text"),
            repo.description_publication_generation().unwrap(),
        )
        .unwrap();
        assert!(repo.branch_description_pending("feature").unwrap());
        response.branch.as_mut().unwrap().description = Some("my unsynced text".into());
        publish(&response);
        assert!(!repo.branch_description_pending("feature").unwrap());
        response.branch.as_mut().unwrap().description = Some("next remote edit".into());
        publish(&response);
        assert_eq!(
            repo.get_branch("feature")
                .unwrap()
                .unwrap()
                .description
                .as_deref(),
            Some("next remote edit")
        );
    }

    fn branch(name: &str) -> BranchData {
        BranchData {
            name: name.to_string(),
            description: Some(format!("{name} branch")),
            parent_branch: Some("main".to_string()),
            status: "open".to_string(),
            created_at: "2026-06-16T00:00:00Z".to_string(),
            close_reason: None,
            head: None,
        }
    }

    fn commit_to_wire(commit: &Commit) -> CommitData {
        CommitData {
            hash: commit.hash.to_string(),
            branch_name: commit.branch_name.clone(),
            parent_hash: commit.parent_hash.as_ref().map(|h| h.to_string()),
            merge_parent_hash: commit.merge_parent_hash.as_ref().map(|h| h.to_string()),
            manifest_hash: commit.manifest_hash.to_string(),
            author: commit.author.clone(),
            message: commit.message.clone(),
            timestamp: commit.timestamp.to_rfc3339(),
            files: commit
                .files
                .iter()
                .map(|f| FileChangeData {
                    path: f.path.clone(),
                    change_type: match f.change_type {
                        ChangeType::Added => "added".to_string(),
                        ChangeType::Modified => "modified".to_string(),
                        ChangeType::Deleted => "deleted".to_string(),
                        ChangeType::Renamed => "renamed".to_string(),
                    },
                    old_blob_hash: f.old_blob_hash.as_ref().map(|h| h.to_string()),
                    new_blob_hash: f.new_blob_hash.as_ref().map(|h| h.to_string()),
                    old_path: f.old_path.clone(),
                    old_mode: f
                        .old_mode
                        .map(|mode| oak_core::protocol::file_mode_to_wire(mode).to_string()),
                    new_mode: f
                        .new_mode
                        .map(|mode| oak_core::protocol::file_mode_to_wire(mode).to_string()),
                })
                .collect(),
            account: None,
            merged_by: None,
        }
    }

    fn wire_commit(
        branch_name: &str,
        parent_hash: Option<Hash>,
        timestamp: &str,
    ) -> (CommitData, Hash) {
        let timestamp = chrono::DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .with_timezone(&chrono::Utc);
        let commit = Commit::with_timestamp(
            branch_name.to_string(),
            parent_hash,
            None,
            Tree::empty_hash(),
            "test".to_string(),
            Some("test commit".to_string()),
            vec![FileChange {
                path: "src/lib.rs".to_string(),
                change_type: ChangeType::Modified,
                old_blob_hash: None,
                new_blob_hash: Some(Hash::from_hex(&"b".repeat(64)).unwrap()),
                old_path: None,
                old_mode: None,
                new_mode: None,
            }],
            timestamp,
        )
        .unwrap();
        let hash = commit.hash.clone();
        (commit_to_wire(&commit), hash)
    }

    fn response_for(branch_name: &str) -> (PullResponse, Hash) {
        let (commit, commit_hash) = wire_commit(branch_name, None, "2026-06-16T00:00:00Z");
        (
            PullResponse {
                head: Some(commit_hash.to_string()),
                branch: None,
                branches: vec![branch(branch_name)],
                commits: vec![commit],
                blobs: Vec::<BlobData>::new(),
                trees: Vec::new(),
                renames: Vec::new(),
                restricted_blobs: Vec::new(),
                missing_content: Vec::new(),
                tags: None,
                view: None,
                encrypted_paths: None,
                hash_format: None,
                single_chunk_blobs: Vec::new(),
                files_from_trees: Vec::new(),
            },
            commit_hash,
        )
    }

    #[test]
    fn only_a_branch_can_have_a_forgotten_file_at_its_head() {
        let item = |hash: &str, reason: &str| oak_core::protocol::MissingContentData {
            kind: "blob".to_string(),
            hash: hash.repeat(32),
            reason_code: reason.to_string(),
        };
        let declared = [
            item("a1", oak_core::protocol::RETENTION_EXPIRED_REASON),
            item("b2", oak_core::protocol::OPERATOR_LOSS_REASON),
        ];
        let lost_only = std::collections::HashSet::from(["b2".repeat(32)]);
        assert_eq!(
            super::never_at_head(&declared, Some("fix")).unwrap(),
            lost_only
        );
        for branch in [Some("main"), None] {
            assert_eq!(super::never_at_head(&declared, branch).unwrap().len(), 2);
        }
    }

    #[test]
    fn report_v1_loss_must_be_absent_from_selected_head_manifest() {
        let (_temp, repo) = repo();
        let current_blob = Hash::from_hex(&"a1".repeat(32)).unwrap();
        let historical_blob = Hash::from_hex(&"b2".repeat(32)).unwrap();
        let tree = Tree::new(vec![TreeEntry {
            name: "current.txt".to_string(),
            kind: TreeEntryKind::Blob,
            hash: current_blob.clone(),
            mode: FileMode::Regular,
            size: None,
        }])
        .unwrap();
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            tree.hash.clone(),
            "test".to_string(),
            Some("head".to_string()),
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let response = PullResponse {
            head: Some(commit.hash.to_string()),
            branch: None,
            branches: vec![branch("main")],
            commits: vec![commit_to_wire(&commit)],
            blobs: Vec::new(),
            trees: vec![tree_to_wire(&tree)],
            renames: Vec::new(),
            restricted_blobs: Vec::new(),
            missing_content: Vec::new(),
            tags: None,
            view: None,
            encrypted_paths: None,
            hash_format: None,
            single_chunk_blobs: Vec::new(),
            files_from_trees: Vec::new(),
        };

        validate_known_loss_absent_from_selected_head(
            &repo,
            &response,
            Some(&commit.hash),
            &std::collections::HashSet::from([historical_blob.to_string()]),
        )
        .expect("historical-only loss is safe for the selected checkout");
        let error = validate_known_loss_absent_from_selected_head(
            &repo,
            &response,
            Some(&commit.hash),
            &std::collections::HashSet::from([current_blob.to_string()]),
        )
        .expect_err("a missing current file must remain fail closed");
        assert!(error.to_string().contains("selected head"), "{error}");
    }

    #[test]
    fn staging_pull_objects_does_not_publish_branch_refs() {
        let (_temp, repo) = repo();
        repo.store_branch(&Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_current_branch("main").unwrap();

        let (pull, commit_hash) = response_for("feature");

        let heads = stage_pull_objects(&repo, &pull).unwrap();

        assert_eq!(heads.get("feature"), Some(&commit_hash));
        assert!(repo.get_commit(&commit_hash).unwrap().is_some());
        assert!(repo.get_branch("feature").unwrap().is_none());
        assert!(repo.get_branch_head("feature").unwrap().is_none());
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some("main")
        );
    }

    #[test]
    fn publish_refs_rolls_back_branch_rows_on_error() {
        let (_temp, repo) = repo();
        let mut pull = PullResponse {
            head: None,
            branch: Some(branch("feature")),
            branches: vec![branch("broken")],
            commits: Vec::new(),
            blobs: Vec::<BlobData>::new(),
            trees: Vec::new(),
            renames: Vec::new(),
            restricted_blobs: Vec::new(),
            missing_content: Vec::new(),
            tags: None,
            view: None,
            encrypted_paths: None,
            hash_format: None,
            single_chunk_blobs: Vec::new(),
            files_from_trees: Vec::new(),
        };
        pull.branches[0].created_at = "not a timestamp".to_string();
        let known_lost = vec!["ab".repeat(32)];

        let err = publish_pull_refs(
            &repo,
            &pull,
            Some("feature"),
            None,
            false,
            &std::collections::HashMap::new(),
            None,
            None,
            &known_lost,
            0,
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("input contains invalid characters")
                || err.to_string().contains("premature end of input")
                || err.to_string().contains("too short"),
            "unexpected error: {err}"
        );
        assert!(repo.get_branch("feature").unwrap().is_none());
        assert!(repo.get_branch("broken").unwrap().is_none());
        assert!(repo.get_current_branch_name().unwrap().is_none());
        assert!(
            super::super::known_loss::load_known_lost_blobs(&repo).is_empty(),
            "known-loss marker must roll back with rejected ref publication"
        );
    }

    #[test]
    fn publish_refs_rejects_missing_commit_head_and_rolls_back() {
        let (_temp, repo) = repo();
        let missing_hash = Hash::from_hex(&"d".repeat(64)).unwrap();
        let pull = PullResponse {
            head: Some(missing_hash.to_string()),
            branch: Some(branch("feature")),
            branches: vec![branch("feature")],
            commits: Vec::new(),
            blobs: Vec::<BlobData>::new(),
            trees: Vec::new(),
            renames: Vec::new(),
            restricted_blobs: Vec::new(),
            missing_content: Vec::new(),
            tags: None,
            view: None,
            encrypted_paths: None,
            hash_format: None,
            single_chunk_blobs: Vec::new(),
            files_from_trees: Vec::new(),
        };
        let branch_heads_seen =
            std::collections::HashMap::from([("feature".to_string(), missing_hash.clone())]);
        let response_head = ("feature".to_string(), missing_hash.clone());

        let err = publish_pull_refs(
            &repo,
            &pull,
            Some("feature"),
            None,
            false,
            &branch_heads_seen,
            Some(&response_head),
            Some(&missing_hash),
            &[],
            0,
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("missing commit"),
            "unexpected error: {err}"
        );
        assert!(repo.get_branch("feature").unwrap().is_none());
        assert!(repo.get_branch_head("feature").unwrap().is_none());
        assert!(repo.get_head().unwrap().is_none());
    }

    #[test]
    fn publish_refs_lands_rename_heads_current_head_and_watermark_together() {
        let (_temp, repo) = repo();
        repo.store_branch(&Branch::new("old".to_string(), None, None))
            .unwrap();
        repo.set_current_branch("old").unwrap();

        let (mut pull, commit_hash) = response_for("new");
        pull.renames = vec![BranchRenameData {
            id: 42,
            old_name: "old".to_string(),
            new_name: "new".to_string(),
            renamed_at: "2026-06-16T00:00:00Z".to_string(),
        }];

        let heads = stage_pull_objects(&repo, &pull).unwrap();
        let response_head = ("new".to_string(), commit_hash.clone());
        let published = publish_pull_refs(
            &repo,
            &pull,
            Some("new"),
            None,
            false,
            &heads,
            Some(&response_head),
            Some(&commit_hash),
            &[],
            0,
        )
        .unwrap();

        assert_eq!(published.renames_applied, 1);
        assert!(repo.get_branch("old").unwrap().is_none());
        assert!(repo.get_branch("new").unwrap().is_some());
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some("new")
        );
        assert_eq!(
            repo.get_branch_head("new").unwrap(),
            Some(commit_hash.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(commit_hash));
        assert_eq!(
            repo.get_metadata(MetadataKey::LastRenameId)
                .unwrap()
                .as_deref(),
            Some("42")
        );
    }

    #[test]
    fn staging_pull_objects_rejects_mismatched_commit_hash() {
        let (_temp, repo) = repo();
        let (mut pull, original_hash) = response_for("feature");
        pull.commits[0].hash = "d".repeat(64);

        let err = stage_pull_objects(&repo, &pull).unwrap_err();
        assert!(
            err.to_string().contains("commit hash mismatch"),
            "unexpected error: {err}"
        );
        assert!(repo.get_commit(&original_hash).unwrap().is_none());
    }

    #[test]
    fn publish_refs_prefers_response_head_over_payload_order() {
        let (_temp, repo) = repo();
        let (base, base_hash) = wire_commit("feature", None, "2026-06-16T00:00:00Z");
        let (tip, tip_hash) =
            wire_commit("feature", Some(base_hash.clone()), "2026-06-16T00:01:00Z");
        let pull = PullResponse {
            head: Some(tip_hash.to_string()),
            branch: Some(branch("feature")),
            branches: vec![branch("feature")],
            commits: vec![tip, base],
            blobs: Vec::<BlobData>::new(),
            trees: Vec::new(),
            renames: Vec::new(),
            restricted_blobs: Vec::new(),
            missing_content: Vec::new(),
            tags: None,
            view: None,
            encrypted_paths: None,
            hash_format: None,
            single_chunk_blobs: Vec::new(),
            files_from_trees: Vec::new(),
        };

        let heads = stage_pull_objects(&repo, &pull).unwrap();
        assert_eq!(heads.get("feature"), Some(&base_hash));

        let response_head = ("feature".to_string(), tip_hash.clone());
        publish_pull_refs(
            &repo,
            &pull,
            Some("feature"),
            None,
            false,
            &heads,
            Some(&response_head),
            Some(&tip_hash),
            &[],
            0,
        )
        .unwrap();

        assert_eq!(repo.get_branch_head("feature").unwrap(), Some(tip_hash));
    }

    #[test]
    fn resolve_response_head_demotes_unshipped_head() {
        let (_temp, repo) = repo();
        let missing = Hash::from_hex(&"d".repeat(64)).unwrap();

        // Nothing shipped for the branch and the advertised head is unknown
        // locally: this is an old server leaking the repo-global head (main's
        // tip) into a branch-scoped pull — e.g. after the branch was
        // squash-merged elsewhere. Drop the head instead of dead-ending the
        // pull; the parent-sync phase converges with main.
        let resolved = resolve_response_head(
            &repo,
            Some(("feature".to_string(), missing.clone())),
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(resolved.is_none());

        // Commits were shipped but the advertised head wasn't among them:
        // publish the newest shipped commit rather than a dangling ref.
        let (pull, shipped) = response_for("feature");
        stage_pull_objects(&repo, &pull).unwrap();
        let heads = std::collections::HashMap::from([("feature".to_string(), shipped.clone())]);
        let resolved =
            resolve_response_head(&repo, Some(("feature".to_string(), missing)), &heads).unwrap();
        assert_eq!(resolved, Some(("feature".to_string(), shipped.clone())));

        // A head whose commit is present resolves to itself.
        let resolved = resolve_response_head(
            &repo,
            Some(("feature".to_string(), shipped.clone())),
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert_eq!(resolved, Some(("feature".to_string(), shipped)));
    }

    #[test]
    fn publish_refs_uses_authoritative_branch_head_without_phantom_old_name() {
        let (_temp, repo) = repo();
        let (main_commit, main_hash) = wire_commit("main", None, "2026-06-16T00:00:00Z");
        // Commit was created on `old`, which was later renamed to `new`.
        let (old_commit, old_hash) =
            wire_commit("old", Some(main_hash.clone()), "2026-06-16T00:01:00Z");

        let mut main_br = branch("main");
        main_br.parent_branch = None;
        main_br.head = Some(main_hash.to_string());
        let mut renamed_br = branch("new");
        renamed_br.head = Some(old_hash.to_string());

        let pull = PullResponse {
            head: Some(main_hash.to_string()),
            branch: Some(main_br),
            branches: vec![renamed_br],
            commits: vec![main_commit, old_commit],
            blobs: Vec::<BlobData>::new(),
            trees: Vec::new(),
            renames: Vec::new(),
            restricted_blobs: Vec::new(),
            missing_content: Vec::new(),
            tags: None,
            view: None,
            encrypted_paths: None,
            hash_format: None,
            single_chunk_blobs: Vec::new(),
            files_from_trees: Vec::new(),
        };

        let heads = stage_pull_objects(&repo, &pull).unwrap();
        let response_head = ("main".to_string(), main_hash.clone());
        publish_pull_refs(
            &repo,
            &pull,
            None,
            None,
            false,
            &heads,
            Some(&response_head),
            Some(&main_hash),
            &[],
            0,
        )
        .unwrap();

        assert_eq!(repo.get_branch_head("main").unwrap(), Some(main_hash));
        assert_eq!(repo.get_branch_head("new").unwrap(), Some(old_hash));
        assert_eq!(
            repo.get_branch_head("old").unwrap(),
            None,
            "immutable pre-rename commit.branch_name must not create a phantom branch head"
        );
    }
}

#[cfg(test)]
mod chunk_batch_decode_tests {
    use super::decode_chunk_batch;

    /// Build a frame the way the CDN Worker (and server) do:
    /// `[u32 BE hash_len][hash][u32 BE data_len][data]` per entry.
    fn frame(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (hash, data) in entries {
            buf.extend_from_slice(&(hash.len() as u32).to_be_bytes());
            buf.extend_from_slice(hash.as_bytes());
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(data);
        }
        buf
    }

    #[test]
    fn decodes_multiple_entries() {
        let entries: &[(&str, &[u8])] = &[
            ("aaaa", b"hello"),
            ("bbbb", b""),
            ("cccc", &[0u8, 1, 2, 255]),
        ];
        let decoded = decode_chunk_batch(&frame(entries)).expect("valid frame decodes");
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], ("aaaa".to_string(), b"hello".to_vec()));
        assert_eq!(decoded[1], ("bbbb".to_string(), Vec::<u8>::new()));
        assert_eq!(decoded[2], ("cccc".to_string(), vec![0, 1, 2, 255]));
    }

    #[test]
    fn empty_body_decodes_to_empty() {
        assert!(decode_chunk_batch(&[]).unwrap().is_empty());
    }

    #[test]
    fn truncated_frames_error_not_panic() {
        let mut body = frame(&[("aaaa", b"hello")]);
        body.truncate(body.len() - 2);
        assert!(decode_chunk_batch(&body).is_err());
        assert!(decode_chunk_batch(&[0, 0, 0, 8]).is_err());
        assert!(decode_chunk_batch(&[0, 0]).is_err());
    }
}
