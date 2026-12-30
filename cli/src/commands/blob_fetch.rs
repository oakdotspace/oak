//! Lazy blob fetch for on-demand hydration.
//!
//! A sparse `--path` clone only materializes the
//! blobs it needs up front — `oak pull` fetches blobs matching the active
//! scope's filter, so blobs outside that scope are absent locally until
//! something references them.
//!
//! This module provides [`ensure_blobs_local`], which fills those gaps on
//! demand using two server endpoints:
//!
//! 1. `POST /api/:owner/:name/blobs/info` — returns blob metadata (size +
//!    chunk list) for a batch of blob hashes.
//! 2. `POST /api/:owner/:name/chunks/download` — returns presigned URLs or
//!    inline content for a batch of chunk hashes.
//!
//! Chunks are fetched concurrently; blobs are then reassembled and stored.
//! The whole operation is a no-op if every requested blob is already local.
//!
//! Requires commits and manifests for the dep pins to already be present
//! locally (pulled as part of a normal `oak pull`). A dedicated "fetch a
//! commit by hash" endpoint is out of scope for this helper.

use std::sync::Arc;

use futures_util::StreamExt;
use oak_core::protocol::{CommitData, TreeData};
use oak_core::{reassemble_chunks, Blob, ChunkInfo, Hash, Manifest, OakError, Result};
use oak_core::{Repository, SqliteRepository};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Process-wide HTTP client. A `reqwest::Client` owns a connection pool with
/// keep-alive; creating a fresh one per fetch (as this module used to) forced a
/// new TLS handshake to the remote on every cold blob read. Sharing one client lets sequential reads reuse
/// the warmed TLS connection. Cheap to clone (it's `Arc` inside). This is the
/// shared API client itself (not a second cache of it), so it inherits that
/// client's per-runtime pooling in debug/test builds.
fn shared_client() -> reqwest::Client {
    crate::http::api_client()
}

use super::pull::{download_client, max_concurrent_downloads};
use crate::http::with_auth;
mod review_budget;
pub(crate) use review_budget::{AcquisitionCounters, ReviewPreparationBudget};

#[derive(Serialize)]
struct BlobInfoRequest<'a> {
    hashes: &'a [String],
    /// One per hash: the file's size from the tree that names it, when
    /// known. Servers that read it skip reading small files to size them;
    /// older servers ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    sizes: Option<Vec<Option<u64>>>,
}

/// Files' sizes by blob hash, from the trees that name them.
pub type BlobSizes = std::collections::HashMap<Hash, u64>;

#[derive(Deserialize, Clone)]
struct ChunkRef {
    hash: String,
    offset: u64,
    size: u32,
}

#[derive(Deserialize)]
struct BlobData {
    hash: String,
    #[serde(default)]
    content: Vec<u8>,
    size: u64,
    #[serde(default)]
    chunks: Vec<ChunkRef>,
}

#[derive(Deserialize)]
struct LegacyPullBranch {
    name: String,
}

#[derive(Deserialize)]
struct LegacyPullBlobInfo {
    branch: Option<LegacyPullBranch>,
    #[serde(default)]
    blobs: Vec<BlobData>,
}

const LEGACY_PULL_PROOF_MAX_BYTES: usize = 64 * 1024 * 1024;
const LEGACY_PULL_PROOF_MAX_BLOBS: usize = oak_core::protocol::STAGED_MAX_BLOBS;

fn legacy_pull_envelope_error(reason: impl std::fmt::Display) -> OakError {
    OakError::Server(format!(
        "legacy blob hydration {reason}; upgrade the server to one with /blobs/info and retry"
    ))
}

async fn legacy_pull_blob_info(
    client: &reqwest::Client,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    branch_name: &str,
    api_key: Option<&str>,
) -> Result<Vec<BlobData>> {
    let mut url = reqwest::Url::parse(&format!("{remote_url}/api/{owner}/{repo_name}/pull"))
        .map_err(|error| OakError::InvalidArgument(error.to_string()))?;
    url.query_pairs_mut()
        .append_pair("branch_name", branch_name);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let response = crate::http::send_idempotent_with_retry_until(
        with_auth(client.get(url), api_key),
        "legacy blob hydration pull",
        deadline,
    )
    .await?;
    if !response.status().is_success() {
        return Err(OakError::Server(format!(
            "legacy blob hydration pull failed: {}. The server may not expose this content to you: check access to the repository and branch, and your credentials (`oak auth status --json`)",
            crate::http::error_text(response).await
        )));
    }
    if response
        .content_length()
        .is_some_and(|length| length > LEGACY_PULL_PROOF_MAX_BYTES as u64)
    {
        return Err(legacy_pull_envelope_error(format!(
            "pull exceeds the {} MiB compatibility envelope",
            LEGACY_PULL_PROOF_MAX_BYTES / (1024 * 1024)
        )));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(legacy_pull_envelope_error(
                "pull exceeded its 60 second compatibility deadline",
            ));
        }
        let frame = tokio::time::timeout(remaining, stream.next())
            .await
            .map_err(|_| {
                legacy_pull_envelope_error("pull exceeded its 60 second compatibility deadline")
            })?;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|error| OakError::Http(error.to_string()))?;
        if body.len().saturating_add(frame.len()) > LEGACY_PULL_PROOF_MAX_BYTES {
            return Err(legacy_pull_envelope_error(format!(
                "pull exceeds the {} MiB compatibility envelope",
                LEGACY_PULL_PROOF_MAX_BYTES / (1024 * 1024)
            )));
        }
        body.extend_from_slice(&frame);
    }
    let pull: LegacyPullBlobInfo =
        serde_json::from_slice(&body).map_err(|error| OakError::Http(error.to_string()))?;
    if pull.branch.is_none() {
        return Err(legacy_pull_envelope_error(format!(
            "pull returned branch:null for unpublished branch {branch_name}; this server is too old to send content for a branch it doesn't have, so it must be updated first"
        )));
    }
    if pull.branch.as_ref().map(|branch| branch.name.as_str()) != Some(branch_name) {
        return Err(legacy_pull_envelope_error(format!(
            "pull returned a different branch than {branch_name}"
        )));
    }
    if pull.blobs.len() > LEGACY_PULL_PROOF_MAX_BLOBS {
        return Err(legacy_pull_envelope_error(format!(
            "pull returned {} blobs (safe limit {LEGACY_PULL_PROOF_MAX_BLOBS})",
            pull.blobs.len()
        )));
    }
    Ok(pull.blobs)
}

#[derive(Deserialize)]
struct BlobInfoResponse {
    blobs: Vec<BlobData>,
    /// Requested hashes the server withheld under path-based permissions
    /// (as opposed to hashes it doesn't know). Older servers omit this.
    #[serde(default)]
    restricted: Vec<String>,
    /// Requested hashes whose content expired under a retention rule or was
    /// removed with `oak forget`.
    #[serde(default)]
    expired: Vec<String>,
}

#[derive(Serialize)]
struct ChunkDownloadRequest<'a> {
    hashes: &'a [String],
    chunk_batch_protocol: &'static str,
    pack_ranges: &'static str,
}

#[derive(Deserialize)]
struct ChunkDownloadInfo {
    hash: String,
    download_url: Option<String>,
    content: Option<Vec<u8>>,
}

#[derive(Deserialize)]
struct ChunkDownloadResponse {
    chunks: Vec<ChunkDownloadInfo>,
    /// Requested chunk hashes withheld under path-based permissions.
    #[serde(default)]
    restricted: Vec<String>,
    /// Requested chunks of files that expired or were forgotten.
    #[serde(default)]
    expired: Vec<String>,
    /// Requested chunks the server keeps packed with others, as ranges.
    #[serde(default)]
    pack_ranges: Vec<oak_core::protocol::PackRange>,
    /// Where several of them can be fetched with one request.
    #[serde(default)]
    pack_batch_url: Option<String>,
}

/// Asked for content the server no longer has, on purpose.
fn content_removed(hashes: &[String]) -> OakError {
    let mut hashes: Vec<&String> = hashes.iter().collect();
    hashes.sort();
    OakError::Server(format!(
        "the content of {} file(s) is no longer on the server: it expired under the repository's \
         retention rules, or was removed with `oak forget`. First: {}",
        hashes.len(),
        hashes[0]
    ))
}

// ---------------------------------------------------------------------------
// Commit + manifest fetch
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CommitInfoRequest<'a> {
    hashes: &'a [String],
}

#[derive(Deserialize)]
struct CommitInfoResponse {
    commits: Vec<CommitData>,
    #[serde(default)]
    trees: Vec<TreeData>,
}

fn validate_exact_hash_response<'a>(
    requested: &[String],
    returned: impl IntoIterator<Item = &'a str>,
    context: &str,
) -> Result<()> {
    validate_hash_response_allowing(requested, returned, &[], context)
}

fn validate_hash_response_allowing<'a>(
    requested: &[String],
    returned: impl IntoIterator<Item = &'a str>,
    allowed_unrequested: &[&str],
    context: &str,
) -> Result<()> {
    let expected: std::collections::HashSet<&str> = requested.iter().map(String::as_str).collect();
    let allowed: std::collections::HashSet<&str> = allowed_unrequested.iter().copied().collect();
    let mut received = std::collections::HashSet::new();
    for hash in returned {
        if !expected.contains(hash) && !allowed.contains(hash) {
            return Err(OakError::Server(format!(
                "{context} returned unrequested hash {hash}"
            )));
        }
        if !received.insert(hash) {
            return Err(OakError::Server(format!(
                "{context} returned duplicate hash {hash}"
            )));
        }
    }
    let mut missing: Vec<_> = expected.difference(&received).copied().collect();
    missing.sort_unstable();
    if let Some(hash) = missing.first() {
        return Err(OakError::Server(format!(
            "{context} omitted requested hash {hash}"
        )));
    }
    Ok(())
}

/// Ensure each commit in `commit_hashes` is present locally, fetching missing
/// commits (and their manifests) from the remote. Does not touch blobs.
///
/// Used during lazy pull hydration so an operation can reference any
/// commit the server knows about, not just commits the user has pulled.
pub async fn ensure_commits_local(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    commit_hashes: &[Hash],
) -> Result<()> {
    ensure_commits_local_impl(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        commit_hashes,
        None,
    )
    .await
}

/// Review-specific transport bounds; legacy hydration callers keep their envelope.
#[cfg(test)]
pub(crate) async fn ensure_review_commits_local(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    commit_hashes: &[Hash],
) -> Result<()> {
    ensure_commits_local_bounded(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        commit_hashes,
        (128 * 1024 * 1024, std::time::Duration::from_secs(30)),
    )
    .await
}

pub(crate) async fn ensure_review_commits_with_budget(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    commit_hashes: &[Hash],
    budget: &mut ReviewPreparationBudget,
) -> Result<()> {
    budget.check_deadline()?;
    if commit_hashes.len() > 256 {
        return Err(OakError::Server("review preparation incomplete: at most 256 exact commits per request; narrow the branch selection".into()));
    }
    tokio::time::timeout(
        budget.remaining(),
        ensure_commits_local_impl(
            repo,
            remote_url,
            owner,
            repo_name,
            api_key,
            commit_hashes,
            Some(budget),
        ),
    )
    .await
    .map_err(|_| OakError::Server("review preparation incomplete: time budget exceeded".into()))?
}

#[cfg(test)]
async fn ensure_commits_local_bounded(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    commit_hashes: &[Hash],
    budget: (usize, std::time::Duration),
) -> Result<()> {
    let mut limits = ReviewPreparationBudget::with_limits(budget.0, budget.1);
    ensure_review_commits_with_budget(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        commit_hashes,
        &mut limits,
    )
    .await
}

async fn ensure_commits_local_impl(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    commit_hashes: &[Hash],
    mut review_budget: Option<&mut ReviewPreparationBudget>,
) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    let mut verified_trees: std::collections::HashSet<Hash> = std::collections::HashSet::new();
    for hash in commit_hashes {
        if let Some(budget) = review_budget.as_deref_mut() {
            if let Some(commit) = repo.get_commit(hash)? {
                match budget.inspect(&commit.manifest_hash, |hash| repo.get_tree(hash)) {
                    Ok(()) => {
                        budget.record_commit_reused();
                        continue;
                    }
                    Err(OakError::ManifestNotFound(_)) => {
                        missing.push(hash.to_string());
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            missing.push(hash.to_string());
            continue;
        }
        match repo.get_commit(hash)? {
            Some(commit) if commit.manifest_hash == Manifest::empty().hash => {
                repo.store_manifest(&Manifest::empty())?;
            }
            Some(commit)
                if repo.has_tree_closure(&commit.manifest_hash, &mut verified_trees)? => {}
            _ => missing.push(hash.as_str().to_string()),
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    missing.sort();
    missing.dedup();

    if let Some(budget) = review_budget.as_deref_mut() {
        budget.record_commit_request(missing.len());
    }
    let client = shared_client();
    let url = format!("{remote_url}/api/{owner}/{repo_name}/commits/info");
    let resp = with_auth(
        client
            .post(&url)
            .json(&CommitInfoRequest { hashes: &missing }),
        api_key,
    )
    .send()
    .await
    .map_err(|e| OakError::Http(e.to_string()))?;

    if !resp.status().is_success() {
        if let Some(budget) = review_budget.as_deref() {
            budget.check_deadline()?;
            // Error bodies are untrusted too. Review needs the failure status,
            // not an unbounded diagnostic body outside its response-byte budget.
            return Err(OakError::Server(format!(
                "review preparation incomplete: commit info request failed: HTTP {} (response body omitted)",
                resp.status()
            )));
        }
        return Err(OakError::Server(format!(
            "commit info request failed: {}",
            crate::http::error_text(resp).await
        )));
    }

    let info: CommitInfoResponse = if let Some(budget) = review_budget.as_deref_mut() {
        let mut bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(frame) = stream.next().await {
            budget.check_deadline()?;
            let frame = frame.map_err(|e| OakError::Http(e.to_string()))?;
            if frame.len() > budget.bytes_left {
                return Err(OakError::Server(
                    "review preparation incomplete: commit response byte budget exceeded".into(),
                ));
            }
            budget.bytes_left -= frame.len();
            budget.record_downloaded_bytes(frame.len());
            bytes.extend_from_slice(&frame);
        }
        budget.check_deadline()?;
        let parsed = serde_json::from_slice(&bytes).map_err(|e| OakError::Http(e.to_string()))?;
        budget.check_deadline()?;
        parsed
    } else {
        resp.json()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?
    };

    validate_exact_hash_response(
        &missing,
        info.commits.iter().map(|commit| commit.hash.as_str()),
        "commit info response",
    )?;

    // Decode and validate the entire response before touching the local
    // repository. A valid commit DTO is not sufficient: its root tree and
    // every transitive subtree must be present exactly once, and the response
    // must not smuggle in trees unrelated to the requested commits.
    let mut commits = Vec::with_capacity(info.commits.len());
    for commit_data in &info.commits {
        if let Some(budget) = review_budget.as_deref() {
            budget.check_deadline()?;
        }
        commits.push(
            oak_core::protocol::commit_data_to_core(commit_data)
                .map_err(|e| OakError::Server(format!("invalid commit object from server: {e}")))?,
        );
    }

    let mut trees = Vec::with_capacity(info.trees.len());
    let mut tree_by_hash = std::collections::HashMap::with_capacity(info.trees.len());
    for tree_data in &info.trees {
        if let Some(budget) = review_budget.as_deref() {
            budget.check_deadline()?;
        }
        let tree = oak_core::protocol::tree_data_to_core(tree_data)
            .map_err(|e| OakError::Server(format!("invalid tree object from server: {e}")))?;
        if tree_by_hash
            .insert(tree.hash.clone(), tree.clone())
            .is_some()
        {
            return Err(OakError::Server(format!(
                "commit info response returned duplicate tree {}",
                tree.hash
            )));
        }
        trees.push(tree);
    }

    let empty_tree_hash = oak_core::Tree::empty_hash();
    let mut reachable = std::collections::HashSet::with_capacity(trees.len());
    let mut pending: Vec<Hash> = commits
        .iter()
        .filter(|commit| commit.manifest_hash != empty_tree_hash)
        .map(|commit| commit.manifest_hash.clone())
        .collect();
    while let Some(hash) = pending.pop() {
        if let Some(budget) = review_budget.as_deref() {
            budget.check_deadline()?;
        }
        if !reachable.insert(hash.clone()) {
            continue;
        }
        let tree = tree_by_hash
            .get(&hash)
            .ok_or_else(|| OakError::IncompleteManifestData {
                left: "remote commit fetch".to_string(),
                right: "server response".to_string(),
                missing: hash.short().to_string(),
            })?;
        pending.extend(
            tree.entries
                .iter()
                .filter(|entry| {
                    entry.kind == oak_core::TreeEntryKind::Tree && entry.hash != empty_tree_hash
                })
                .map(|entry| entry.hash.clone()),
        );
    }
    if let Some(extra) = tree_by_hash
        .keys()
        .filter(|hash| !reachable.contains(*hash))
        .min_by(|left, right| left.as_str().cmp(right.as_str()))
    {
        return Err(OakError::Server(format!(
            "commit info response returned unreachable tree {extra}"
        )));
    }

    if let Some(budget) = review_budget.as_deref_mut() {
        for commit in &commits {
            budget.inspect(&commit.manifest_hash, |hash| {
                Ok(tree_by_hash.get(hash).cloned())
            })?;
        }
        budget.check_deadline()?;
    }

    // One transaction covers all tree/commit writes. Although every object
    // above is already valid, a storage failure halfway through must not leave
    // a torn local cache that makes a later fetch incorrectly look complete.
    let bulk = super::BulkTxn::begin(repo)?;
    for tree in &trees {
        if let Some(budget) = review_budget.as_deref() {
            budget.check_deadline()?;
        }
        repo.store_tree(tree)?;
    }
    if commits
        .iter()
        .any(|commit| commit.manifest_hash == empty_tree_hash)
    {
        repo.store_manifest(&Manifest::empty())?;
    }
    for commit in &commits {
        if review_budget.is_none()
            && commit.manifest_hash != empty_tree_hash
            && !repo.has_tree_closure(&commit.manifest_hash, &mut verified_trees)?
        {
            return Err(OakError::IncompleteManifestData {
                left: "remote commit fetch".to_string(),
                right: "server response".to_string(),
                missing: commit.manifest_hash.short().to_string(),
            });
        }
        if let Some(budget) = review_budget.as_deref() {
            budget.check_deadline()?;
        }
        repo.store_commit(commit)?;
    }
    if let Some(budget) = review_budget.as_deref() {
        budget.check_deadline()?;
    }
    bulk.commit()?;

    Ok(())
}

/// Ensure every blob in `blob_hashes` is present in the local repo, fetching
/// missing ones from the remote.
///
/// Returns Ok(()) even if the set was empty. Fails if the remote is
/// reachable but returns no info for a blob the caller asked about —
/// that means the server doesn't have it either, and the caller should
/// fall back to `oak pull` or surface the underlying gap.
pub async fn ensure_blobs_local(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    blob_hashes: &[Hash],
) -> Result<()> {
    ensure_blobs_local_with_legacy_branch(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        blob_hashes,
        None,
        false,
        None,
        false,
    )
    .await
    .map(|_| ())
}

/// [`ensure_blobs_local`] with the files' sizes from their trees, which
/// spares the server reading small files to size them.
pub async fn ensure_blobs_local_sized(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    blob_hashes: &[Hash],
    sizes: &BlobSizes,
) -> Result<()> {
    ensure_blobs_local_with_legacy_branch(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        blob_hashes,
        None,
        false,
        Some(sizes),
        false,
    )
    .await
    .map(|_| ())
}

/// A file no larger than this is always one chunk, itself: the chunker's
/// minimum, which servers go by too.
const SINGLE_CHUNK_MAX: u64 = 256 * 1024;

/// [`ensure_blobs_local_sized`] without asking for the chunks of files small
/// enough to have only one, which saves a wait on the server. The bytes are
/// checked against the files' hashes as always. When the server has or gives
/// out something other than that, this fails with no file stored, and
/// [`ensure_blobs_local_sized`] finds out what.
pub async fn ensure_single_chunk_blobs_local(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    blob_hashes: &[Hash],
    sizes: &BlobSizes,
) -> Result<()> {
    ensure_blobs_local_with_legacy_branch(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        blob_hashes,
        None,
        false,
        Some(sizes),
        true,
    )
    .await
    .map(|_| ())
}

/// Like [`ensure_blobs_local`], but content the server withholds under
/// path-based permissions doesn't fail the fetch: every permitted blob is
/// stored and the withheld hashes are returned (and recorded as restricted).
/// Callers that hydrate a whole working tree — `oak sparse add`, `oak pull`'s
/// hydration pass — use this so one restricted file can't block the rest, and
/// so re-asking about previously withheld hashes picks up a fresh grant.
pub async fn ensure_blobs_local_allowing_restricted(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    blob_hashes: &[Hash],
) -> Result<Vec<Hash>> {
    ensure_blobs_local_with_legacy_branch(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        blob_hashes,
        None,
        true,
        None,
        false,
    )
    .await
}

/// Push-only bridge for released servers that predate `/blobs/info`.
/// The fallback reads one exact branch through the old pull protocol under a
/// strict resource envelope, then uses the same chunk and plaintext hash
/// verification as the normal hydration path before the push may mutate.
pub async fn ensure_blobs_local_for_legacy_push(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    branch_name: &str,
    api_key: Option<&str>,
    blob_hashes: &[Hash],
) -> Result<()> {
    ensure_blobs_local_with_legacy_branch(
        repo,
        remote_url,
        owner,
        repo_name,
        api_key,
        blob_hashes,
        Some(branch_name),
        false,
        None,
        false,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn ensure_blobs_local_with_legacy_branch(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
    blob_hashes: &[Hash],
    legacy_branch_name: Option<&str>,
    allow_restricted: bool,
    sizes: Option<&BlobSizes>,
    assume_single_chunks: bool,
) -> Result<Vec<Hash>> {
    // Filter to blobs that aren't already present locally. The empty blob
    // never needs the network: its bytes are implied by its hash, so
    // reconstruct it here rather than asking a server that may not have it
    // (a metadata-only row with no chunks and no object storage backing is a
    // known post-migration state) and then failing the whole fetch.
    let mut missing: Vec<String> = Vec::new();
    for hash in blob_hashes {
        if !repo.has_blob(hash)? && !oak_core::ensure_empty_blob(repo, hash)? {
            missing.push(hash.as_str().to_string());
        }
    }
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    // Deduplicate — the same blob can appear multiple times in a manifest.
    missing.sort();
    missing.dedup();

    let client = shared_client();

    // Step 1: resolve each missing blob's chunk refs. We often already know
    // them locally — each fetch persists its own mapping (see `store_blob_chunks` below) —
    // so a cold read can skip the `/blobs/info` round-trip entirely and go
    // straight to downloading chunks. Only blobs whose refs we don't have
    // locally cost an info request.
    let mut info_blobs: Vec<BlobData> = Vec::new();
    let mut need_info: Vec<String> = Vec::new();
    // Hashes the server withheld under path permissions (`allow_restricted`).
    let mut withheld: Vec<String> = Vec::new();
    for hash in &missing {
        match repo.get_blob_chunks(&Hash(hash.clone()))? {
            Some(chunks) if !chunks.is_empty() => {
                let size = chunks.iter().try_fold(0u64, |size, chunk| {
                    size.checked_add(u64::from(chunk.length)).ok_or_else(|| {
                        OakError::Server(format!("cached blob {hash} chunk sizes overflow"))
                    })
                })?;
                let chunk_refs = chunks
                    .into_iter()
                    .map(|c| ChunkRef {
                        hash: c.hash.as_str().to_string(),
                        offset: c.offset,
                        size: c.length,
                    })
                    .collect();
                info_blobs.push(BlobData {
                    hash: hash.clone(),
                    content: Vec::new(),
                    size,
                    chunks: chunk_refs,
                });
            }
            _ => match sizes
                .filter(|_| assume_single_chunks)
                .and_then(|sizes| sizes.get(&Hash(hash.clone())).copied())
                .filter(|size| (1..=SINGLE_CHUNK_MAX).contains(size))
            {
                Some(size) => info_blobs.push(BlobData {
                    hash: hash.clone(),
                    content: Vec::new(),
                    size,
                    chunks: vec![ChunkRef {
                        hash: hash.clone(),
                        offset: 0,
                        size: size as u32,
                    }],
                }),
                None => need_info.push(hash.clone()),
            },
        }
    }

    if !need_info.is_empty() {
        let info_url = format!("{remote_url}/api/{owner}/{repo_name}/blobs/info");
        let info_resp = crate::http::send_idempotent_with_retry_until(
            with_auth(
                client.post(&info_url).json(&BlobInfoRequest {
                    hashes: &need_info,
                    sizes: sizes.map(|sizes| {
                        need_info
                            .iter()
                            .map(|hash| sizes.get(&Hash(hash.clone())).copied())
                            .collect()
                    }),
                }),
                api_key,
            ),
            "blob info",
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        )
        .await?;

        let legacy_full_branch = matches!(info_resp.status().as_u16(), 404 | 405);
        let mut info = if legacy_full_branch {
            let branch = legacy_branch_name.ok_or_else(|| {
                OakError::Server(format!(
                    "blob info request failed: HTTP {}; this legacy server requires a branch-scoped pull for safe hydration",
                    info_resp.status()
                ))
            })?;
            BlobInfoResponse {
                blobs: legacy_pull_blob_info(
                    &client, remote_url, owner, repo_name, branch, api_key,
                )
                .await?,
                restricted: Vec::new(),
                expired: Vec::new(),
            }
        } else if !info_resp.status().is_success() {
            return Err(OakError::Server(format!(
                "blob info request failed: {}",
                crate::http::error_text(info_resp).await
            )));
        } else {
            info_resp
                .json()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?
        };

        // Path permissions: the server names requested blobs it withheld
        // because the user isn't granted on their path. Record them (so
        // status/clone can explain the gap) and fail with the actual cause
        // instead of the generic missing-blob error below. Best-effort on the
        // record — the error itself is what matters here.
        if !info.restricted.is_empty() && allow_restricted {
            super::restricted::record_restricted_blobs(repo, &info.restricted)?;
            let restricted: std::collections::HashSet<&str> =
                info.restricted.iter().map(String::as_str).collect();
            need_info.retain(|hash| !restricted.contains(hash.as_str()));
            info.blobs
                .retain(|blob| !restricted.contains(blob.hash.as_str()));
            withheld.extend(info.restricted.iter().cloned());
        } else if !info.restricted.is_empty() {
            super::restricted::record_restricted_blobs(repo, &info.restricted).ok();
            let mut restricted = info.restricted.clone();
            restricted.sort();
            return Err(OakError::RestrictedContent(format!(
                "{} file(s) are under a restricted path; content withheld by the server; {}. \
                 First withheld blob: {}",
                restricted.len(),
                super::restricted::ACCESS_HINT,
                restricted[0],
            )));
        }

        // Content the server no longer has on purpose. Record it, so later
        // commands skip it without asking.
        if !info.expired.is_empty() {
            super::known_loss::record_known_lost_blobs(repo, &info.expired)?;
            if !allow_restricted {
                return Err(content_removed(&info.expired));
            }
            need_info.retain(|hash| !info.expired.contains(hash));
            withheld.extend(info.expired.iter().cloned());
        }

        if legacy_full_branch {
            // Released servers return the whole branch snapshot. Narrow that
            // response to this request before validating or persisting it: a
            // same-cardinality set of unrelated branch blobs is not proof that
            // the requested bytes exist.
            let requested: std::collections::HashSet<&str> =
                need_info.iter().map(String::as_str).collect();
            info.blobs
                .retain(|blob| requested.contains(blob.hash.as_str()));
        }
        let empty_hash = Blob::empty_hash();
        validate_hash_response_allowing(
            &need_info,
            info.blobs.iter().map(|blob| blob.hash.as_str()),
            &[empty_hash.as_str()],
            "blob info response",
        )?;

        info_blobs.extend(info.blobs);
    }

    let mut validated_mappings: Vec<(Hash, Vec<ChunkInfo>)> = info_blobs
        .iter()
        .map(|blob| {
            if blob.chunks.is_empty() && !blob.content.is_empty() {
                let hash = Hash::from_hex(&blob.hash).map_err(|error| {
                    OakError::Server(format!("invalid inline blob hash: {error}"))
                })?;
                if blob.size != blob.content.len() as u64 {
                    return Err(OakError::Server(format!(
                        "inline blob {hash} has fetched size {}, expected {}",
                        blob.content.len(),
                        blob.size
                    )));
                }
                return Ok((hash, Vec::new()));
            }
            super::pull::validate_blob_mapping_descriptor(
                &blob.hash,
                blob.size,
                blob.chunks
                    .iter()
                    .map(|chunk| (chunk.hash.as_str(), chunk.offset, u64::from(chunk.size))),
            )
        })
        .collect::<Result<_>>()?;

    // All descriptor validation precedes the transaction. Blob writes and
    // mapping replacements roll back together if reassembly fails. Chunks are
    // committed as they arrive, checked, so a retry has them.
    let bulk = super::BulkTxn::begin(repo)?;

    // Step 2: collect chunk hashes across all chunked blobs we still need.
    let mut needed_chunk_hashes: Vec<String> = Vec::new();
    for (_blob, (_blob_hash, mapping)) in info_blobs.iter().zip(&validated_mappings) {
        for chunk in mapping {
            if !super::pull::chunk_is_present_and_valid(repo, &chunk.hash)? {
                needed_chunk_hashes.push(chunk.hash.to_string());
            }
        }
    }
    needed_chunk_hashes.sort();
    needed_chunk_hashes.dedup();

    // Step 3: fetch any missing chunks concurrently.
    if !needed_chunk_hashes.is_empty() {
        let concurrency = max_concurrent_downloads();
        let semaphore = Arc::new(Semaphore::new(concurrency));
        // Dedicated HTTP/1.1 client so concurrent chunk GETs each get their own
        // connection rather than sharing one throttled HTTP/2 connection.
        let dl_client = download_client(concurrency);
        // Declared plaintext lengths bound each chunk's download.
        let declared_lengths: std::collections::HashMap<String, u32> = validated_mappings
            .iter()
            .flat_map(|(_, mapping)| mapping.iter())
            .map(|chunk| (chunk.hash.to_string(), chunk.length))
            .collect();
        let mut restricted_chunks: Vec<String> = Vec::new();
        let mut rounds = super::pull::DownloadRounds::new(&needed_chunk_hashes, &declared_lengths);
        while let Some(round) = rounds.next_round() {
            // Other commands may write to this checkout's database while this one
            // waits for the server.
            bulk.pause()?;
            let dl_url = format!("{remote_url}/api/{owner}/{repo_name}/chunks/download");
            let mut dl = ChunkDownloadResponse {
                chunks: Vec::new(),
                restricted: Vec::new(),
                expired: Vec::new(),
                pack_ranges: Vec::new(),
                pack_batch_url: None,
            };
            for hashes in round.chunks(oak_core::protocol::CHUNK_BATCH_MAX_HASHES) {
                let requested_page = hashes.to_vec();
                let dl_request = with_auth(
                    client.post(&dl_url).json(&ChunkDownloadRequest {
                        hashes,
                        chunk_batch_protocol: oak_core::protocol::CHUNK_BATCH_PROTOCOL,
                        pack_ranges: oak_core::protocol::PACK_RANGES_PROTOCOL,
                    }),
                    api_key,
                );
                let dl_resp = crate::http::send_idempotent_with_retry_until(
                    dl_request,
                    "chunk download metadata",
                    tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                )
                .await?;

                if !dl_resp.status().is_success() {
                    return Err(OakError::Server(format!(
                        "chunk download request failed: {}",
                        crate::http::error_text(dl_resp).await
                    )));
                }

                let page: ChunkDownloadResponse = dl_resp
                    .json()
                    .await
                    .map_err(|e| OakError::Http(e.to_string()))?;
                validate_exact_hash_response(
                    &requested_page,
                    page.chunks
                        .iter()
                        .map(|chunk| chunk.hash.as_str())
                        .chain(page.restricted.iter().map(String::as_str))
                        .chain(page.expired.iter().map(String::as_str))
                        .chain(
                            page.pack_ranges.iter().flat_map(|range| {
                                range.files.iter().map(|file| file.hash.as_str())
                            }),
                        ),
                    "chunk download response",
                )?;
                dl.pack_ranges.extend(page.pack_ranges);
                dl.pack_batch_url = dl.pack_batch_url.or(page.pack_batch_url);
                dl.chunks.extend(page.chunks);
                dl.restricted.extend(page.restricted);
                dl.expired.extend(page.expired);
            }
            // `blobs/info` leaves these files out, so they were removed since.
            // Trying again gets that answer.
            if !dl.expired.is_empty() {
                return Err(content_removed(&dl.expired));
            }

            if !dl.restricted.is_empty() && !allow_restricted {
                return Err(OakError::RestrictedContent(format!(
                    "{} chunk(s) belong to a file under a restricted path; content withheld by \
                     the server; {}",
                    dl.restricted.len(),
                    super::restricted::ACCESS_HINT,
                )));
            }
            rounds.answered(dl.chunks.iter().any(|chunk| {
                chunk
                    .content
                    .as_ref()
                    .is_some_and(|content| !content.is_empty())
            }));
            restricted_chunks.append(&mut dl.restricted);

            type Checked = (
                Vec<oak_core::EncodedBlob>,
                tokio::sync::OwnedSemaphorePermit,
            );
            let mut tasks: JoinSet<Result<Checked>> = JoinSet::new();

            for chunk in dl.chunks {
                if let Some(content) = chunk.content {
                    // Inline content — store immediately, no task needed.
                    let chunks = vec![(chunk.hash, content)];
                    repo.store_encoded_chunks(&super::pull::check_chunks(chunks).await?)?;
                } else if let Some(url) = chunk.download_url {
                    let client = dl_client.clone();
                    let sem = semaphore.clone();
                    let declared =
                        u64::from(declared_lengths.get(&chunk.hash).copied().unwrap_or(0));
                    let hash = chunk.hash;
                    tasks.spawn(async move {
                        let permit = sem
                            .acquire_owned()
                            .await
                            .map_err(|e| OakError::Http(e.to_string()))?;
                        let (bytes, _) = crate::http::download(
                            &client,
                            &url,
                            crate::http::chunk_download_cap(declared),
                            "a chunk",
                        )
                        .await?;
                        let chunks = super::pull::check_chunks(vec![(hash, bytes)]).await?;
                        Ok((chunks, permit))
                    });
                } else {
                    return Err(OakError::Server(format!(
                        "server returned no content or URL for chunk {}",
                        chunk.hash
                    )));
                }
            }

            // Chunks the server keeps packed together, a range or a batch of
            // small ranges per download.
            let batch_url = dl.pack_batch_url.map(Arc::<str>::from);
            let range_client = crate::pack_ranges::client_for(
                &dl.pack_ranges,
                batch_url.as_deref(),
                remote_url,
                &dl_client,
            );
            for group in crate::pack_ranges::plan(dl.pack_ranges, batch_url.as_deref()) {
                let client = range_client.clone();
                let batch_url = batch_url.clone();
                let sem = semaphore.clone();
                tasks.spawn(async move {
                    let permit = sem
                        .acquire_owned()
                        .await
                        .map_err(|e| OakError::Http(e.to_string()))?;
                    let files =
                        crate::pack_ranges::fetch_group(&client, group, batch_url.as_deref())
                            .await?;
                    Ok((super::pull::check_chunks(files).await?, permit))
                });
            }

            // Each download keeps its permit until it is stored, so no more than
            // that many wait in memory.
            while let Some(result) = tasks.join_next().await {
                let (chunks, _permit) =
                    result.map_err(|e| OakError::Http(format!("chunk task panicked: {e}")))??;
                bulk.resume()?;
                repo.store_encoded_chunks(&chunks)?;
                bulk.pause()?;
            }
            bulk.resume()?;
        }

        // Defense-in-depth mirror of the blobs/info check: chunk refs can be
        // cached locally (skipping blobs/info entirely), so the withheld
        // marker may first appear here.
        if !restricted_chunks.is_empty() {
            // Drop every blob that needs a withheld chunk; the rest still land.
            let chunks: std::collections::HashSet<&str> =
                restricted_chunks.iter().map(String::as_str).collect();
            let mut kept_blobs = Vec::with_capacity(info_blobs.len());
            let mut kept_mappings = Vec::with_capacity(validated_mappings.len());
            let mut newly_withheld = Vec::new();
            for (blob, mapping) in info_blobs.drain(..).zip(validated_mappings.drain(..)) {
                if mapping.1.iter().any(|c| chunks.contains(c.hash.as_str())) {
                    newly_withheld.push(blob.hash.clone());
                } else {
                    kept_blobs.push(blob);
                    kept_mappings.push(mapping);
                }
            }
            info_blobs = kept_blobs;
            validated_mappings = kept_mappings;
            super::restricted::record_restricted_blobs(repo, &newly_withheld)?;
            withheld.extend(newly_withheld);
        }
    }

    // Step 4: reassemble each blob from its chunks. The server always ships
    // chunk refs (small/inline blobs land as a single self-chunk on push).
    // An empty `chunks` list means the server couldn't resolve the blob's
    // bytes — refuse rather than storing an empty blob. The sole exception is
    // the empty blob itself, which is *correctly* chunkless and whose content
    // its hash already pins down.
    let mut repaired = 0usize;
    for (blob_data, (blob_hash, mapping)) in info_blobs.iter().zip(&validated_mappings) {
        if mapping.is_empty() {
            if oak_core::ensure_empty_blob(repo, blob_hash)? {
                continue;
            }
            if !blob_data.content.is_empty() {
                let verified =
                    super::pull::verify_blob_content(blob_data.content.clone(), blob_hash)?;
                repo.store_blob(&Blob {
                    hash: blob_hash.clone(),
                    size: verified.content.len() as u64,
                    content: verified.content,
                })?;
                continue;
            }
            return Err(OakError::Server(format!(
                "The server listed blob {} without saying where its content is, so it can't be downloaded.",
                blob_data.hash
            )));
        }
        if super::pull::store_large_from_chunks(repo, blob_hash, mapping)? {
            continue;
        }
        let mut chunk_data: Vec<Vec<u8>> = Vec::with_capacity(mapping.len());
        for chunk in mapping {
            let data = repo.get_chunk(&chunk.hash)?.ok_or_else(|| {
                OakError::Server(format!(
                    "chunk {} missing after download (blob {})",
                    chunk.hash, blob_hash
                ))
            })?;
            super::pull::validate_fetched_chunk(blob_hash, chunk, &data)?;
            chunk_data.push(data);
        }
        let refs: Vec<&[u8]> = chunk_data.iter().map(|d| d.as_slice()).collect();
        let content = reassemble_chunks(&refs);
        // Gate on hash(content) == hash before storing; repairs the
        // chunks-of-compressed-bytes server skew. See `verify_blob_content`.
        let verified = super::pull::verify_blob_content(content, blob_hash)?;
        if verified.repaired {
            repaired += 1;
        }
        let size = verified.content.len() as u64;
        repo.store_blob(&Blob {
            hash: blob_hash.clone(),
            content: verified.content,
            size,
        })?;
        super::pull::store_verified_blob_chunks(
            repo,
            blob_hash,
            mapping.clone(),
            verified.repaired,
        )?;
    }
    super::pull::warn_repaired_blobs(repaired);
    bulk.commit()?;
    super::known_loss::clear_recovered_known_lost_blobs(
        repo,
        info_blobs.iter().map(|blob| blob.hash.clone()),
    )?;

    withheld.sort();
    withheld.dedup();
    Ok(withheld.into_iter().map(Hash).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oak_core::protocol::CommitData;
    use oak_core::{Commit, FileMode, ManifestEntry, Repository};
    use tempfile::TempDir;
    use wiremock::matchers::{method, path as urlpath};

    fn shared_tree_graph(depth: usize) -> (Commit, Vec<oak_core::Tree>) {
        let mut trees = vec![oak_core::Tree::new(vec![oak_core::TreeEntry {
            name: "file".into(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: oak_core::hash_bytes(b"x"),
            mode: FileMode::Regular,
            size: None,
        }])
        .unwrap()];
        for _ in 0..depth {
            let child = trees.last().unwrap().hash.clone();
            trees.push(
                oak_core::Tree::new(
                    ["a", "b"]
                        .into_iter()
                        .map(|name| oak_core::TreeEntry {
                            name: name.into(),
                            kind: oak_core::TreeEntryKind::Tree,
                            hash: child.clone(),
                            mode: FileMode::Regular,
                            size: None,
                        })
                        .collect(),
                )
                .unwrap(),
            );
        }
        let commit = Commit::with_timestamp(
            "main".into(),
            None,
            None,
            trees.last().unwrap().hash.clone(),
            "qa".into(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        (commit, trees)
    }

    #[tokio::test]
    async fn cached_review_rejects_tiny_dag_with_exponential_expansion() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let (commit, trees) = shared_tree_graph(20);
        assert!(
            trees
                .iter()
                .map(|t| t.canonical_bytes().len())
                .sum::<usize>()
                < 10_000
        );
        for tree in &trees {
            repo.store_tree(tree).unwrap();
        }
        repo.store_commit(&commit).unwrap();
        let error = ensure_review_commits_local(
            &repo,
            "http://127.0.0.1:1",
            "oak",
            "oak",
            None,
            &[commit.hash],
        )
        .await
        .expect_err("review must reject expanded work before flattening a tiny shared DAG");
        assert!(error.to_string().contains("work budget"), "{error}");
    }

    #[tokio::test]
    async fn fresh_review_rejects_expansion_before_publishing_any_tree() {
        review_shared_response(20, false).await;
    }

    #[tokio::test]
    async fn review_accepts_small_valid_shared_tree_graph() {
        review_shared_response(4, true).await;
    }

    async fn review_shared_response(depth: usize, accepted: bool) {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;
        let (commit, trees) = shared_tree_graph(depth);
        let wire = CommitData {
            hash: commit.hash.to_string(),
            branch_name: commit.branch_name.clone(),
            parent_hash: None,
            merge_parent_hash: None,
            manifest_hash: commit.manifest_hash.to_string(),
            author: commit.author.clone(),
            message: None,
            timestamp: commit.timestamp.to_rfc3339(),
            files: vec![],
            account: None,
            merged_by: None,
        };
        let body = serde_json::json!({"commits":[wire],"trees":trees.iter().map(oak_core::protocol::tree_to_wire).collect::<Vec<_>>()});
        assert!(serde_json::to_vec(&body).unwrap().len() < 20_000);
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let result = ensure_review_commits_local(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            std::slice::from_ref(&commit.hash),
        )
        .await;
        if accepted {
            result.unwrap();
        } else {
            assert!(result.unwrap_err().to_string().contains("work budget"));
        }
        assert_eq!(repo.get_commit(&commit.hash).unwrap().is_some(), accepted);
        for tree in &trees {
            assert_eq!(repo.get_tree(&tree.hash).unwrap().is_some(), accepted);
        }
    }

    #[tokio::test]
    async fn review_work_budget_is_shared_across_head_and_base_fetches() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let (commit, trees) = shared_tree_graph(18);
        for tree in &trees {
            repo.store_tree(tree).unwrap();
        }
        repo.store_commit(&commit).unwrap();
        let mut second_entries = trees.last().unwrap().entries.clone();
        second_entries[0].name = "c".into();
        let second_tree = oak_core::Tree::new(second_entries).unwrap();
        repo.store_tree(&second_tree).unwrap();
        let second = Commit::with_timestamp(
            "main".into(),
            None,
            None,
            second_tree.hash,
            "qa".into(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        repo.store_commit(&second).unwrap();
        let mut budget = ReviewPreparationBudget::new();
        ensure_review_commits_with_budget(
            &repo,
            "http://127.0.0.1:1",
            "oak",
            "oak",
            None,
            &[commit.hash],
            &mut budget,
        )
        .await
        .unwrap();
        let error = ensure_review_commits_with_budget(
            &repo,
            "http://127.0.0.1:1",
            "oak",
            "oak",
            None,
            &[second.hash],
            &mut budget,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("work budget"), "{error}");
    }
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A blob the server marks `restricted` (path permissions) must fail with
    /// the access-hint error — not the generic "remote is missing blob(s)"
    /// corruption message — and land in the recorded restricted set.
    #[tokio::test(flavor = "current_thread")]
    async fn ensure_blobs_local_surfaces_restricted_marker() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;

        let withheld = Hash("ab".repeat(32));
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/blobs/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "blobs": [],
                "restricted": [withheld.as_str()],
            })))
            .mount(&server)
            .await;

        let err = ensure_blobs_local(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            std::slice::from_ref(&withheld),
        )
        .await
        .expect_err("permission-withheld blob must error");

        assert!(
            matches!(err, OakError::RestrictedContent(_)),
            "expected RestrictedContent, got {err:?}"
        );
        assert!(
            err.to_string().contains("ask an org admin"),
            "error must carry the access hint: {err}"
        );
        assert!(
            super::super::restricted::load_restricted_blobs(&repo).contains(withheld.as_str()),
            "withheld hash must be recorded for status/clone messaging"
        );
    }

    /// The sized variant sends each file's size beside its hash (`null` when
    /// unknown); the plain one sends no sizes, as before.
    #[tokio::test(flavor = "current_thread")]
    async fn sized_fetch_sends_sizes_beside_hashes() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;
        let known = Hash("ab".repeat(32));
        let unknown = Hash("cd".repeat(32));
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/blobs/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "blobs": [],
                "restricted": [known.as_str(), unknown.as_str()],
            })))
            .mount(&server)
            .await;
        let sizes: BlobSizes = [(known.clone(), 42)].into_iter().collect();
        let hashes = [known.clone(), unknown.clone()];
        let _ = ensure_blobs_local_sized(&repo, &server.uri(), "oak", "oak", None, &hashes, &sizes)
            .await;
        let _ = ensure_blobs_local(&repo, &server.uri(), "oak", "oak", None, &hashes).await;
        let bodies: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert_eq!(
            bodies[0]["hashes"],
            serde_json::json!([known.as_str(), unknown.as_str()])
        );
        assert_eq!(bodies[0]["sizes"], serde_json::json!([42, null]));
        assert!(bodies[1].get("sizes").is_none(), "{bodies:?}");
    }

    /// Files of up to the single-chunk size are downloaded without asking for
    /// their chunks first; larger ones and those of unknown size are asked for.
    #[tokio::test(flavor = "current_thread")]
    async fn small_files_are_downloaded_without_asking_for_their_chunks() {
        let small = b"small\n".to_vec();
        let small_hash = oak_core::hash_bytes(&small);
        let limit = SINGLE_CHUNK_MAX;
        for (size, asked) in [
            (Some(small.len() as u64), false),
            (Some(limit + 1), true),
            (Some(0), true),
            (None, true),
        ] {
            let temp = TempDir::new().unwrap();
            let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/blobs/info"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "blobs": [{
                        "hash": small_hash.as_str(),
                        "content": small,
                        "size": small.len(),
                        "chunks": [],
                    }],
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/chunks/download"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "chunks": [{"hash": small_hash.as_str(), "content": small}],
                })))
                .mount(&server)
                .await;
            let sizes: BlobSizes = size
                .map(|size| (small_hash.clone(), size))
                .into_iter()
                .collect();
            ensure_single_chunk_blobs_local(
                &repo,
                &server.uri(),
                "oak",
                "oak",
                None,
                std::slice::from_ref(&small_hash),
                &sizes,
            )
            .await
            .unwrap();
            assert!(repo.has_blob(&small_hash).unwrap());
            let paths: Vec<String> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|request| request.url.path().to_string())
                .collect();
            let expected = if asked {
                "/api/oak/oak/blobs/info"
            } else {
                "/api/oak/oak/chunks/download"
            };
            assert_eq!(paths, [expected], "size {size:?}");
        }
    }

    /// Content the server withholds, leaves out or gets wrong is an error, and
    /// nothing of the batch is stored.
    #[tokio::test(flavor = "current_thread")]
    async fn small_files_the_server_does_not_give_out_store_nothing() {
        let given = b"given\n".to_vec();
        let given_hash = oak_core::hash_bytes(&given);
        let other = oak_core::hash_bytes(b"other\n");
        let good = serde_json::json!({"hash": given_hash.as_str(), "content": given});
        for answer in [
            serde_json::json!({"chunks": [good], "restricted": [other.as_str()]}),
            serde_json::json!({"chunks": [good]}),
            serde_json::json!({"chunks": [
                good, {"hash": other.as_str(), "content": b"wrong\n".to_vec()},
            ]}),
        ] {
            let temp = TempDir::new().unwrap();
            let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/chunks/download"))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
                .mount(&server)
                .await;
            let sizes: BlobSizes = [(given_hash.clone(), 6), (other.clone(), 6)]
                .into_iter()
                .collect();
            ensure_single_chunk_blobs_local(
                &repo,
                &server.uri(),
                "oak",
                "oak",
                None,
                &[given_hash.clone(), other.clone()],
                &sizes,
            )
            .await
            .expect_err(&format!("{answer}"));
            for hash in [&given_hash, &other] {
                assert!(!repo.has_blob(hash).unwrap(), "{answer}");
                assert!(repo
                    .get_blob_chunks(hash)
                    .unwrap()
                    .is_none_or(|c| c.is_empty()));
            }
        }
    }

    /// Another `oak` command may write to the database while a download waits
    /// for the server: neither gets "database is locked". The server here does
    /// the writing, at the moment it answers.
    #[tokio::test(flavor = "current_thread")]
    async fn downloads_leave_the_database_to_other_commands_while_they_wait() {
        let content = b"downloaded\n".to_vec();
        let hash = oak_core::hash_bytes(&content);
        let chunks = serde_json::json!([
            {"hash": hash.as_str(), "offset": 0, "size": content.len()}
        ]);
        let info = serde_json::json!({
            "hash": hash.as_str(), "content": [], "size": content.len(), "chunks": chunks,
        });

        for pull in [true, false] {
            let temp = TempDir::new().unwrap();
            let db = temp.path().join("oak.db");
            let repo = SqliteRepository::open(&db).unwrap();
            let server = MockServer::start().await;
            let other_command = move |body: ResponseTemplate, who: &'static str| {
                let db = db.clone();
                move |_: &wiremock::Request| {
                    let other = SqliteRepository::open(&db).unwrap();
                    other
                        .set_metadata(oak_core::MetadataKey::RepoOwner, who)
                        .unwrap();
                    body.clone()
                }
            };
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/blobs/info"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"blobs": [info]})),
                )
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/chunks/download"))
                .respond_with(other_command(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"chunks": [{
                        "hash": hash.as_str(),
                        "download_url": format!("{}/chunk", server.uri()),
                    }]})),
                    "during the listing",
                ))
                .mount(&server)
                .await;
            Mock::given(urlpath("/chunk"))
                .respond_with(other_command(
                    ResponseTemplate::new(200).set_body_bytes(content.clone()),
                    "during the download",
                ))
                .mount(&server)
                .await;

            if pull {
                let client = crate::http::api_client();
                super::super::pull::fetch_and_store_blobs(
                    &repo,
                    &[serde_json::from_value(info.clone()).unwrap()],
                    &client,
                    &server.uri(),
                    "oak",
                    "oak",
                    None,
                )
                .await
                .unwrap();
            } else {
                let hashes = std::slice::from_ref(&hash);
                ensure_blobs_local(&repo, &server.uri(), "oak", "oak", None, hashes)
                    .await
                    .unwrap();
            }
            assert_eq!(
                repo.get_blob(&hash).unwrap().unwrap().content,
                content,
                "pull: {pull}"
            );
            assert_eq!(
                repo.get_metadata(oak_core::MetadataKey::RepoOwner)
                    .unwrap()
                    .as_deref(),
                Some("during the download")
            );
        }
    }

    /// One download the store refuses for a moment doesn't fail the command,
    /// whether a file has its own address or is a range of packed files.
    #[tokio::test(flavor = "current_thread")]
    async fn a_download_refused_once_is_tried_again() {
        let content = b"downloaded\n".to_vec();
        let hash = oak_core::hash_bytes(&content);
        let info = serde_json::json!({
            "hash": hash.as_str(), "content": [], "size": content.len(),
            "chunks": [{"hash": hash.as_str(), "offset": 0, "size": content.len()}],
        });
        for (pull, packed) in [(true, false), (true, true), (false, false), (false, true)] {
            let temp = TempDir::new().unwrap();
            let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
            let server = MockServer::start().await;
            let url = format!("{}/object", server.uri());
            let listing = if packed {
                serde_json::json!({"chunks": [], "pack_ranges": [{
                    "download_url": url, "len": content.len(),
                    "files": [{"hash": hash.as_str(), "offset": 0, "len": content.len()}],
                }]})
            } else {
                serde_json::json!({"chunks": [{"hash": hash.as_str(), "download_url": url}]})
            };
            for (at, answer) in [
                ("blobs/info", serde_json::json!({"blobs": [info]})),
                ("chunks/download", listing),
            ] {
                Mock::given(method("POST"))
                    .and(urlpath(format!("/api/oak/oak/{at}")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                    .mount(&server)
                    .await;
            }
            Mock::given(urlpath("/object"))
                .respond_with(ResponseTemplate::new(502))
                .with_priority(1)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(urlpath("/object"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
                .expect(1)
                .mount(&server)
                .await;

            let result = if pull {
                super::super::pull::fetch_and_store_blobs(
                    &repo,
                    &[serde_json::from_value(info.clone()).unwrap()],
                    &crate::http::api_client(),
                    &server.uri(),
                    "oak",
                    "oak",
                    None,
                )
                .await
                .map(|_| ())
            } else {
                let hashes = std::slice::from_ref(&hash);
                ensure_blobs_local(&repo, &server.uri(), "oak", "oak", None, hashes)
                    .await
                    .map(|_| ())
            };
            result.unwrap_or_else(|error| panic!("pull {pull}, packed {packed}: {error}"));
            assert_eq!(repo.get_blob(&hash).unwrap().unwrap().content, content);
        }
    }

    /// The tolerant variant stores every permitted blob and returns (and
    /// records) the withheld ones instead of failing the whole fetch.
    #[tokio::test(flavor = "current_thread")]
    async fn allowing_restricted_stores_permitted_blobs_and_returns_withheld() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;
        let permitted = b"granted\n".to_vec();
        let permitted_hash = oak_core::hash_bytes(&permitted);
        let withheld = Hash("cd".repeat(32));
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/blobs/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "blobs": [{
                    "hash": permitted_hash.as_str(),
                    "content": permitted,
                    "size": permitted.len(),
                    "chunks": [],
                }],
                "restricted": [withheld.as_str()],
            })))
            .mount(&server)
            .await;

        let returned = ensure_blobs_local_allowing_restricted(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            &[permitted_hash.clone(), withheld.clone()],
        )
        .await
        .unwrap();

        assert_eq!(returned, vec![withheld.clone()]);
        assert!(repo.has_blob(&permitted_hash).unwrap());
        assert!(!repo.has_blob(&withheld).unwrap());
        assert!(super::super::restricted::load_restricted_blobs(&repo).contains(withheld.as_str()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ensure_commits_local_refuses_commit_when_manifest_tree_is_missing() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;

        let missing_manifest = Hash("e1".repeat(32));
        let commit = Commit::with_timestamp(
            "dep".to_string(),
            None,
            None,
            missing_manifest.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let wire = CommitData {
            hash: commit.hash.to_string(),
            branch_name: commit.branch_name.clone(),
            parent_hash: None,
            merge_parent_hash: None,
            manifest_hash: missing_manifest.to_string(),
            author: commit.author.clone(),
            message: None,
            timestamp: commit.timestamp.to_rfc3339(),
            files: Vec::new(),
            account: None,
            merged_by: None,
        };

        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [wire],
                "trees": []
            })))
            .mount(&server)
            .await;

        let err = ensure_commits_local(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            std::slice::from_ref(&commit.hash),
        )
        .await
        .expect_err("commit without its manifest tree must be rejected");

        assert!(
            matches!(
                err,
                OakError::IncompleteManifestData {
                    ref missing, ..
                } if missing.contains(missing_manifest.short())
            ),
            "expected typed missing-manifest error, got {err:?}"
        );
        assert!(
            repo.get_commit(&commit.hash).unwrap().is_none(),
            "commit row must not be stored without its manifest"
        );
    }

    #[tokio::test]
    async fn review_commit_error_does_not_wait_for_unbounded_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        for framing in ["Content-Length: 1073741824", "Transfer-Encoding: chunked"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (headers_sent, headers_received) = tokio::sync::oneshot::channel();
            let (release_body, wait_for_release) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                socket
                    .write_all(
                        format!("HTTP/1.1 503 Service Unavailable\r\n{framing}\r\n\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
                headers_sent.send(()).unwrap();
                // A body-consuming client cannot finish until this is released.
                let _ = wait_for_release.await;
            });
            let temp = tempfile::TempDir::new().unwrap();
            let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
            let hash = oak_core::hash_bytes(b"missing commit");
            let fetch = ensure_review_commits_local(
                &repo,
                &url,
                "oak",
                "oak",
                None,
                std::slice::from_ref(&hash),
            );
            let observe = async {
                headers_received.await.unwrap();
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            };
            tokio::pin!(fetch);
            let result = tokio::select! {
                result = &mut fetch => Some(result),
                () = observe => None,
            };
            let _ = release_body.send(());
            server.await.unwrap();
            let error = result
                .expect("review must not consume an error body")
                .unwrap_err();
            assert!(error.to_string().contains("503"), "{error}");
            assert!(repo.get_commit(&hash).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn review_commit_budget_rejects_large_body_before_cache_publication() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_string(" ".repeat(129)))
            .mount(&server)
            .await;
        let hash = Hash("ab".repeat(32));
        let error = ensure_commits_local_bounded(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            std::slice::from_ref(&hash),
            (128, std::time::Duration::from_secs(30)),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("response byte budget"),
            "{error}"
        );
        assert!(repo.get_commit(&hash).unwrap().is_none());
    }

    #[tokio::test]
    async fn review_commit_deadline_leaves_cache_unpublished() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(1)))
            .mount(&server)
            .await;
        let hash = Hash("ab".repeat(32));
        let error = ensure_commits_local_bounded(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            std::slice::from_ref(&hash),
            (128, std::time::Duration::from_millis(10)),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("time budget"), "{error}");
        assert!(repo.get_commit(&hash).unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ensure_commits_local_refetches_existing_commit_with_missing_manifest() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let server = MockServer::start().await;

        let manifest = Manifest::new(vec![ManifestEntry {
            path: "README.md".to_string(),
            blob_hash: Hash("ab".repeat(32)),
            mode: FileMode::Regular,
        }]);
        let commit = Commit::with_timestamp(
            "dep".to_string(),
            None,
            None,
            manifest.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        assert!(
            repo.get_manifest(&manifest.hash).unwrap().is_none(),
            "fixture starts with a torn commit cache"
        );
        let wire = CommitData {
            hash: commit.hash.to_string(),
            branch_name: commit.branch_name.clone(),
            parent_hash: None,
            merge_parent_hash: None,
            manifest_hash: manifest.hash.to_string(),
            author: commit.author.clone(),
            message: None,
            timestamp: commit.timestamp.to_rfc3339(),
            files: Vec::new(),
            account: None,
            merged_by: None,
        };
        let built = oak_core::build_tree(&manifest.entries).unwrap();
        let trees: Vec<_> = built
            .trees
            .iter()
            .map(oak_core::protocol::tree_to_wire)
            .collect();

        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [wire],
                "trees": trees
            })))
            .expect(1)
            .mount(&server)
            .await;

        ensure_commits_local(
            &repo,
            &server.uri(),
            "oak",
            "oak",
            None,
            std::slice::from_ref(&commit.hash),
        )
        .await
        .expect("existing commit with missing manifest should be repaired");

        assert!(repo.get_commit(&commit.hash).unwrap().is_some());
        assert!(
            repo.get_manifest(&manifest.hash).unwrap().is_some(),
            "manifest tree should be hydrated from the remote response"
        );
    }
}
