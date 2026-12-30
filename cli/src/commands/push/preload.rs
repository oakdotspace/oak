//! Headless blob preloading, phase-one ordinary bootstrap, import windows, and chunk uploads.

use std::path::Path;
use std::sync::Arc;

use oak_core::protocol::{BlobData, ChunkRefData as ChunkRef, PushRequest, PushResponse};
use oak_core::{Hash, OakError, Repository, Result, SqliteRepository};

use super::blobs::{
    is_deferred, map_outgoing_blobs, materialize_next_staged_tree_batch,
    materialize_planned_blob_batch, preflight_staged_blob_batches, LocalBlobChunks,
};
use super::execute::{push_async_with_endpoint, PreparedChunk, PreplannedBatch, PreplannedObjects};
use super::planning::{PlannedBlob, PlannedObjects};
use super::publication::{create_remote_repo, push_info};
use super::transport::{
    order_for_packs, outgoing_operation_is_self_contained, remote_missing_staged_blobs,
    split_ordinary_preload_batches,
};
use super::wire::{push_wire_body, PreloadRequestContext, WireBody, JSON_CONTENT_TYPE};
use crate::http::with_auth;
use crate::output;
use crate::transfer::{ChunkBusyRetryState, ChunkUploader, TransferSession};

/// Minute-zero bridge for a fixed server whose staged workers are not ready.
/// Immutable blobs and trees are uploaded in bounded, headless ordinary
/// requests; the complete self-contained commit graph is then published by
/// one ordinary request. The capability probe is what distinguishes this
/// behavior from an unknown legacy server.
#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_phase_one_ordinary_bootstrap(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    endpoint_path: &str,
    branch_name: &str,
    force: bool,
    api_key: Option<&str>,
    expected_head: Option<Hash>,
    repo_needs_creation: bool,
    commits: Vec<oak_core::Commit>,
    objects: PlannedObjects,
    progress: Option<&indicatif::ProgressBar>,
    transfer: &Arc<TransferSession>,
) -> Result<()> {
    if expected_head.is_some() || !outgoing_operation_is_self_contained(&commits) {
        return Err(OakError::InvalidArgument(
            "this push needs commits the server doesn't have yet. Nothing changed on the server; run `oak pull`, then push again"
                .to_string(),
        ));
    }
    let PlannedObjects {
        mut tree_hashes,
        blobs,
        missing_blobs,
        ..
    } = objects;
    if !missing_blobs.is_empty() {
        let mut missing: Vec<String> = missing_blobs
            .into_iter()
            .map(|hash| hash.to_string())
            .collect();
        missing.sort();
        return Err(OakError::InvalidArgument(format!(
            "phase-one ordinary bootstrap is missing local blob(s) {}; restore them before retrying. No remote state was mutated",
            missing.join(", ")
        )));
    }

    // Reuse the staged client's bounded materializers, but deliberately send
    // ordinary wire requests. Each preload has no commits and therefore no
    // candidate head; only the final complete commit envelope is visible.
    let framed = crate::http::push_body_is_framed(remote, endpoint_path);
    let mut rest: Vec<PlannedBlob>;
    if framed {
        // Creating the repository is the only thing the requests below wait
        // for, so every file goes up side by side.
        if repo_needs_creation {
            let client = crate::http::api_client();
            create_remote_repo(&client, remote, endpoint_path, api_key).await?;
        }
        rest = blobs;
        if let Some(tip) = commits.last() {
            order_for_packs(repo, tip, &mut rest)?;
        }
    } else {
        let mut blob_batches = preflight_staged_blob_batches(repo, blobs)?.into_iter();
        // The first request creates the repository if need be, and settles that
        // the server takes these requests from this caller. The rest depend on
        // neither it nor each other.
        if let Some(batch) = blob_batches.next() {
            let objects = materialize_planned_blob_batch(repo, batch)?;
            Box::pin(push_async_with_endpoint(
                repo,
                work_tree,
                remote,
                endpoint_path,
                Some(branch_name),
                force,
                api_key,
                Some(PreplannedBatch {
                    expected_head: None,
                    commits: Vec::new(),
                    objects: Some(objects),
                    transfer: transfer.clone(),
                }),
                None,
                false,
            ))
            .await?;
        }
        rest = blob_batches.flatten().collect();
    }
    if !rest.is_empty() {
        let client = crate::http::api_client();
        // An earlier attempt may have stored some of them.
        if !(framed && repo_needs_creation) {
            let missing =
                remote_missing_staged_blobs(&client, remote, endpoint_path, api_key, &rest).await?;
            rest.retain(|blob| missing.contains(&blob.hash));
        }
        let batches = split_ordinary_preload_batches(rest, framed).map_err(|reason| {
            OakError::InvalidArgument(format!("this push can't upload its files: {reason}"))
        })?;
        // Only for a repository this push created: nothing is hidden from
        // its creator, and an earlier attempt left no files behind.
        let batch_trees = if framed && repo_needs_creation {
            trees_with_their_files(repo, &batches, &mut tree_hashes)?
        } else {
            Vec::new()
        };
        preload_blobs_headless(
            &client,
            repo,
            remote,
            endpoint_path,
            api_key,
            None,
            batches,
            batch_trees,
            false,
            true,
            transfer,
        )
        .await?;
    }
    let mut pending_trees = std::collections::VecDeque::from(tree_hashes);
    let mut last_trees = Vec::new();
    while let Some(objects) = materialize_next_staged_tree_batch(repo, &mut pending_trees)? {
        if framed && pending_trees.is_empty() {
            // The last of them fit the request that publishes the commits.
            last_trees = objects.trees;
            break;
        }
        Box::pin(push_async_with_endpoint(
            repo,
            work_tree,
            remote,
            endpoint_path,
            Some(branch_name),
            force,
            api_key,
            Some(PreplannedBatch {
                expected_head: None,
                commits: Vec::new(),
                objects: Some(objects),
                transfer: transfer.clone(),
            }),
            None,
            false,
        ))
        .await?;
    }
    let commit_count = commits.len();
    Box::pin(push_async_with_endpoint(
        repo,
        work_tree,
        remote,
        endpoint_path,
        Some(branch_name),
        force,
        api_key,
        Some(PreplannedBatch {
            expected_head: None,
            commits,
            objects: Some(PreplannedObjects {
                trees: last_trees,
                blobs: Vec::new(),
                chunks: Vec::new(),
            }),
            transfer: transfer.clone(),
        }),
        None,
        false,
    ))
    .await?;
    if let Some(progress) = progress {
        progress.inc(commit_count as u64);
    }
    Ok(())
}

/// The trees each of `batches` can carry: those whose files are all in it, so
/// the server learns every size it stores with a tree from the same request.
/// Takes them out of `tree_hashes`; the rest go with the commits. They upload
/// while other files do, and compress to almost nothing next to their files'
/// hashes.
pub(super) fn trees_with_their_files(
    repo: &SqliteRepository,
    batches: &[Vec<PlannedBlob>],
    tree_hashes: &mut Vec<Hash>,
) -> Result<Vec<Vec<Hash>>> {
    let batch_of: std::collections::HashMap<&Hash, usize> = batches
        .iter()
        .enumerate()
        .flat_map(|(index, batch)| batch.iter().map(move |blob| (&blob.hash, index)))
        .collect();
    let mut batch_trees = vec![Vec::new(); batches.len()];
    let mut rest = Vec::new();
    for hash in std::mem::take(tree_hashes) {
        let tree = repo.get_tree(&hash)?.ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "this push lost its local tree {hash}; no commit was published"
            ))
        })?;
        let mut files = tree
            .entries
            .iter()
            .filter(|entry| entry.kind == oak_core::TreeEntryKind::Blob)
            .map(|entry| batch_of.get(&entry.hash));
        match files.next().flatten() {
            Some(first) if files.all(|batch| batch == Some(first)) => {
                batch_trees[*first].push(hash)
            }
            _ => rest.push(hash),
        }
    }
    *tree_hashes = rest;
    Ok(batch_trees)
}

/// Refuse a bootstrap of `main_commits` imported commits that one push
/// operation can't carry, pointing at `oak import`.
pub(super) fn refuse_oversized_bootstrap(main_commits: usize) -> Result<()> {
    let limit = oak_core::protocol::STAGED_OPERATION_MAX_COMMITS;
    if main_commits > limit {
        return Err(OakError::InvalidArgument(format!(
            "`main` holds {main_commits} imported commits, more than one push can publish ({limit}). Publish a large git history with `oak import <git-repo> --repo ORG/REPO`, which sends it in windows without a local Oak copy. No remote state was mutated"
        )));
    }
    Ok(())
}

/// One window of a direct git import (`oak import`): commits that extend the
/// server's `main` from `expected_head`, and exactly the blobs and trees this
/// window stored for the first time.
pub(crate) struct ImportWindow {
    pub commits: Vec<oak_core::Commit>,
    pub blobs: Vec<(Hash, u64)>,
    pub trees: Vec<Hash>,
    /// Ask the server which of `blobs` it lacks before sending. Needed after
    /// a resume, when blobs a crashed run already uploaded are recorded as
    /// fresh again; skipped otherwise, since a fresh blob is new by definition.
    pub check_remote_blobs: bool,
}

/// What one import window sent.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ImportWindowSent {
    pub blobs: usize,
    pub blob_bytes: u64,
    pub trees: usize,
}

/// Publish one window of a direct git import onto the server's `main`.
///
/// The server lets `main` take further pushes while a repository is still
/// being bootstrapped, as long as each one extends `main` and no other branch
/// has a head yet. Each window goes up the way the ordinary bootstrap sends
/// one operation, minus the requirement that it be the whole history: blobs
/// first (concurrent, idempotent, no head moves), then trees (object-only
/// requests), then one publication of the window's commits, guarded by the
/// head it extends. A window that fails leaves `main` where it was.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn publish_import_window(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    expected_head: Option<Hash>,
    window: ImportWindow,
    transfer: &Arc<TransferSession>,
) -> Result<ImportWindowSent> {
    let ImportWindow {
        commits,
        blobs,
        trees,
        check_remote_blobs,
    } = window;
    let Some(tip) = commits.last().map(|commit| commit.hash.clone()) else {
        return Ok(ImportWindowSent::default());
    };
    let mut sent = upload_import_blobs(
        repo,
        remote,
        endpoint_path,
        api_key,
        expected_head.clone(),
        blobs,
        &[],
        check_remote_blobs,
        transfer,
    )
    .await?;

    // Trees, as object-only requests that move no head. They name no
    // branch: the server treats any request naming `main` as a push to it,
    // and a continuation push to `main` must carry commits that extend it.
    let mut unique = std::collections::HashSet::new();
    let mut pending: std::collections::VecDeque<Hash> = trees
        .into_iter()
        .filter(|hash| *hash != oak_core::Tree::empty_hash() && unique.insert(hash.clone()))
        .collect();
    sent.trees = pending.len();
    while let Some(objects) = materialize_next_staged_tree_batch(repo, &mut pending)? {
        Box::pin(push_async_with_endpoint(
            repo,
            work_tree,
            remote,
            endpoint_path,
            None,
            false,
            api_key,
            Some(PreplannedBatch {
                expected_head: expected_head.clone(),
                commits: Vec::new(),
                objects: Some(objects),
                transfer: transfer.clone(),
            }),
            None,
            false,
        ))
        .await?;
    }

    // The commits, in one publication that extends `expected_head`.
    repo.set_branch_head(oak_core::DEFAULT_BRANCH, &tip)?;
    Box::pin(push_async_with_endpoint(
        repo,
        work_tree,
        remote,
        endpoint_path,
        Some(oak_core::DEFAULT_BRANCH),
        false,
        api_key,
        Some(PreplannedBatch {
            expected_head,
            commits,
            objects: Some(PreplannedObjects {
                trees: Vec::new(),
                blobs: Vec::new(),
                chunks: Vec::new(),
            }),
            transfer: transfer.clone(),
        }),
        None,
        false,
    ))
    .await?;
    Ok(sent)
}

/// Upload one import window's new blobs: concurrent blob-only requests that
/// move no head (see [`publish_import_window`]). An import runs this for the
/// next window while the current one publishes its trees and commits, since
/// blobs are content-addressed and depend on nothing the publication does.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upload_import_blobs(
    repo: &SqliteRepository,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    expected_head: Option<Hash>,
    blobs: Vec<(Hash, u64)>,
    history_only: &[(String, Hash)],
    check_remote_blobs: bool,
    transfer: &Arc<TransferSession>,
) -> Result<ImportWindowSent> {
    let client = crate::http::api_client();
    let mut sent = ImportWindowSent::default();
    let mut unique = std::collections::HashSet::new();
    let hashes: Vec<Hash> = blobs
        .into_iter()
        .filter(|(hash, _)| unique.insert(hash.clone()))
        .map(|(hash, _)| hash)
        .collect();
    let refs: Vec<&Hash> = hashes.iter().collect();
    let mut planned = Vec::with_capacity(hashes.len());
    for (hash, descriptor) in hashes.iter().zip(repo.blob_descriptors(&refs)?) {
        let (size, chunk_refs) = descriptor.ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "import window lost local blob {hash} before upload; no remote state was mutated by this window"
            ))
        })?;
        planned.push(PlannedBlob {
            hash: hash.clone(),
            size,
            chunk_refs,
        });
    }
    if check_remote_blobs && !planned.is_empty() {
        let missing =
            remote_missing_staged_blobs(&client, remote, endpoint_path, api_key, &planned).await?;
        planned.retain(|blob| missing.contains(&blob.hash));
    }
    if !planned.is_empty() {
        sent.blobs = planned.len();
        sent.blob_bytes = planned
            .iter()
            .fold(0u64, |total, blob| total.saturating_add(blob.size));
        // Small files that only history names go up together, in path
        // order, for the server to keep as packs; the rest (the files of the
        // final tree, and anything large) as objects of their own.
        let (packed, loose) = split_history_only(planned, history_only);
        if !loose.is_empty() {
            let framed = crate::http::push_body_is_framed(remote, endpoint_path);
            let batches = split_ordinary_preload_batches(loose, framed).map_err(|reason| {
                OakError::InvalidArgument(format!("import window can't upload its blobs: {reason}"))
            })?;
            preload_blobs_headless(
                &client,
                repo,
                remote,
                endpoint_path,
                api_key,
                expected_head.clone(),
                batches,
                Vec::new(),
                false,
                false,
                transfer,
            )
            .await?;
        }
        if !packed.is_empty() {
            preload_blobs_headless(
                &client,
                repo,
                remote,
                endpoint_path,
                api_key,
                expected_head.clone(),
                split_pack_batches(packed),
                Vec::new(),
                true,
                false,
                transfer,
            )
            .await?;
        }
    }

    Ok(sent)
}

/// The largest file sent to be packed: one the server keeps as a single
/// chunk with no chunk list.
pub(super) const PACK_FILE_MAX_BYTES: u64 = 256 * 1024;
/// A request of files to pack carries at most this many, and this much
/// declared content. The server writes one pack per request, so these are
/// what bound a pack. The byte limit is small on purpose: the server holds a
/// request's whole body in memory, as JSON several times the size of the
/// content, and an import sends a few of these at once. It is also well
/// under the size past which a request's small files stop travelling inline
/// ([`map_outgoing_blobs`]); only inline files can be packed.
pub(super) const PACK_BATCH_BLOBS: usize = 2048;
pub(super) const PACK_BATCH_BYTES: u64 = 4 * 1024 * 1024;

/// Split an import window's blobs into the ones to send for packing (small,
/// and named by `history_only`), ordered by the path each was first seen at
/// so a folder's files sit together in the pack, and the rest.
pub(super) fn split_history_only(
    planned: Vec<PlannedBlob>,
    history_only: &[(String, Hash)],
) -> (Vec<PlannedBlob>, Vec<PlannedBlob>) {
    if history_only.is_empty() {
        return (Vec::new(), planned);
    }
    let mut paths: std::collections::HashMap<&Hash, &str> = std::collections::HashMap::new();
    for (path, hash) in history_only {
        paths.entry(hash).or_insert(path.as_str());
    }
    let mut packed: Vec<(&str, PlannedBlob)> = Vec::new();
    let mut loose = Vec::new();
    for blob in planned {
        match paths.get(&blob.hash) {
            Some(path) if blob.size > 0 && blob.size <= PACK_FILE_MAX_BYTES => {
                packed.push((*path, blob));
            }
            _ => loose.push(blob),
        }
    }
    packed.sort_by(|left, right| left.0.cmp(right.0));
    (packed.into_iter().map(|(_, blob)| blob).collect(), loose)
}

/// Cut files to pack into requests, keeping their order.
pub(super) fn split_pack_batches(blobs: Vec<PlannedBlob>) -> Vec<Vec<PlannedBlob>> {
    let mut batches = Vec::new();
    let mut current: Vec<PlannedBlob> = Vec::new();
    let mut current_bytes = 0u64;
    for blob in blobs {
        if !current.is_empty()
            && (current.len() == PACK_BATCH_BLOBS
                || current_bytes.saturating_add(blob.size) > PACK_BATCH_BYTES)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(blob.size);
        current.push(blob);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Upload the chunks of `blobs` through the one uploader and record the
/// mapping each content-defined blob was sent with. A
/// [`PreparedChunk::Blob`] source is cut from the local store one
/// negotiation page at a time, so memory does not grow with blob size. When
/// a blob already carries a mapping (a staged proof), the uploaded mapping
/// must be exactly that one.
pub(super) async fn upload_outgoing_chunks(
    uploader: &ChunkUploader<'_>,
    repo: &SqliteRepository,
    prepared: Vec<PreparedChunk>,
    blobs: &mut [BlobData],
) -> Result<()> {
    type ChunkStream<'a> = Box<dyn Iterator<Item = Result<(String, Vec<u8>)>> + Send + 'a>;
    let mapped: std::sync::Mutex<std::collections::HashMap<String, Vec<ChunkRef>>> =
        std::sync::Mutex::new(std::collections::HashMap::new());
    let mapped_ref = &mapped;
    let chunks = prepared
        .into_iter()
        .flat_map(move |source| -> ChunkStream<'_> {
            match source {
                PreparedChunk::Buffered(chunk_ref, data) => {
                    Box::new(std::iter::once(Ok((chunk_ref.hash, data))))
                }
                PreparedChunk::Blob { hash, size } => {
                    let stream = match LocalBlobChunks::open(repo, &hash, size) {
                        Ok(stream) => stream,
                        Err(error) => return Box::new(std::iter::once(Err(error))),
                    };
                    let key = hash.to_string();
                    mapped_ref
                        .lock()
                        .expect("uploaded mapping lock poisoned")
                        .insert(key.clone(), Vec::new());
                    Box::new(stream.map(move |chunk| {
                        let (chunk_ref, data) = chunk?;
                        let chunk_hash = chunk_ref.hash.clone();
                        mapped_ref
                            .lock()
                            .expect("uploaded mapping lock poisoned")
                            .get_mut(&key)
                            .expect("mapping entry inserted above")
                            .push(chunk_ref);
                        Ok((chunk_hash, data))
                    }))
                }
            }
        });
    uploader.upload(chunks).await?;
    let mut mapped = mapped.into_inner().expect("uploaded mapping lock poisoned");
    for blob in blobs.iter_mut() {
        let Some(uploaded) = mapped.remove(&blob.hash) else {
            continue;
        };
        if blob.chunks.is_empty() {
            blob.chunks = uploaded;
        } else if blob.chunks.len() != uploaded.len()
            || blob.chunks.iter().zip(&uploaded).any(|(proven, sent)| {
                proven.hash != sent.hash || proven.offset != sent.offset || proven.size != sent.size
            })
        {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected blob {}: its local bytes changed between mapping proof and upload; no branch state was mutated",
                blob.hash
            )));
        }
    }
    if let Some(blob) = blobs.iter().find(|blob| is_deferred(blob)) {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase did not map blob {}; no branch state was mutated",
            blob.hash
        )));
    }
    Ok(())
}

/// A deterministic server refusal of one preload request; the caller adds
/// what was and was not changed.
pub(super) fn preload_refused(detail: String) -> OakError {
    OakError::PushCapabilityUnavailable {
        message: detail,
        recommended_next_commands: Vec::new(),
    }
}

/// Headless preload requests in flight at once. Every request is a
/// blob-only ordinary `/push`: content-addressed, idempotent and coupled to
/// the others only through the repository-head guard, which none of them
/// moves, so they are safe to run concurrently. The hosted server publishes
/// each blob under one per-organization lock, which bounds what more
/// requests can gain; `OAK_PRELOAD_CONCURRENCY` overrides for measurement.
pub(super) const PRELOAD_CONCURRENCY: usize = 3;
/// Framed ones are cheap for the server to read and write one object each.
pub(super) const FRAMED_PRELOAD_CONCURRENCY: usize = 8;

pub(super) fn preload_concurrency() -> usize {
    std::env::var("OAK_PRELOAD_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(PRELOAD_CONCURRENCY)
}

/// Upload remote-missing blobs to an existing repository ahead of one
/// ordinary publication (`ordinary_bootstrap_protocol: headless_preload_v1`).
///
/// Every request is an ordinary `/push` with no commits, no trees and no
/// branch metadata, so the server stores verified content-addressed blobs
/// and nothing else: no branch row, description, head, publication event or
/// webhook. The requests are idempotent, and a retried push asks the server
/// which blobs it already holds before planning, so an interrupted preload
/// resumes with only the blobs still missing. After the first request has
/// been accepted, up to [`PRELOAD_CONCURRENCY`] requests run at once; after
/// a failure no new request starts, and the ones in flight are allowed to
/// finish so the reported stored count is what the server acknowledged.
#[allow(clippy::too_many_arguments)]
pub(super) async fn preload_blobs_headless(
    client: &reqwest::Client,
    repo: &SqliteRepository,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    repo_head: Option<Hash>,
    batches: Vec<Vec<PlannedBlob>>,
    // The trees that go with each batch, or none at all.
    mut batch_trees: Vec<Vec<Hash>>,
    pack_blobs: bool,
    // The server has already accepted a request of this kind from this push.
    admitted: bool,
    transfer: &Arc<TransferSession>,
) -> Result<()> {
    use futures_util::stream::{FuturesUnordered, StreamExt};

    let total_requests = batches.len();
    let total_blobs: usize = batches.iter().map(Vec::len).sum();
    let framed = crate::http::push_body_is_framed(remote, endpoint_path);
    let concurrency = preload_concurrency().max(if framed {
        FRAMED_PRELOAD_CONCURRENCY
    } else {
        1
    });
    push_info(&format!(
        "Preloading {total_blobs} new blob(s) in {total_requests} request(s) before publication..."
    ));
    output::vlog(&format!(
        "push: headless blob preload: {total_requests} request(s), up to {concurrency} at once"
    ));
    let request = PreloadRequestContext {
        client,
        repo,
        remote,
        endpoint_path,
        api_key,
        request_path: format!("{remote}/api/{endpoint_path}/push"),
        // Shared so a head observed by one request guards the others too.
        repo_head: std::sync::Mutex::new(repo_head),
        total_requests,
        pack_blobs,
        framed,
        transfer,
    };
    // The first request runs alone as the admission probe (below), so send
    // the cheapest batch first: the fewest blobs, then the fewest bytes.
    batch_trees.resize(batches.len(), Vec::new());
    let mut batches: Vec<_> = batches.into_iter().zip(batch_trees).collect();
    let probe = batches
        .iter()
        .enumerate()
        .min_by_key(|(_, (batch, _))| {
            (
                batch.len(),
                batch
                    .iter()
                    .fold(0u64, |total, blob| total.saturating_add(blob.size)),
            )
        })
        .map(|(index, _)| index);
    if let Some(probe) = probe {
        let batch = batches.remove(probe);
        batches.insert(0, batch);
    }
    let mut queue = batches.into_iter().enumerate();
    let mut in_flight = FuturesUnordered::new();
    let mut stored_blobs = 0usize;
    let mut finished_requests = 0usize;
    let mut failure: Option<(usize, OakError)> = None;
    loop {
        // The first request runs alone: it is the admission probe. A server
        // that refuses the preload, a stale head guard or a transient
        // conflict is discovered (and retried) by one request, exactly as
        // when the requests were sequential; only once the server has
        // accepted one do the rest fan out.
        let limit = if finished_requests == 0 && !admitted {
            1
        } else {
            concurrency
        };
        while failure.is_none() && in_flight.len() < limit {
            let Some((index, (batch, trees))) = queue.next() else {
                break;
            };
            let ordinal = index + 1;
            let batch_blobs = batch.len();
            let request = &request;
            in_flight.push(async move {
                (
                    ordinal,
                    batch_blobs,
                    preload_one_batch(request, ordinal, batch, trees).await,
                )
            });
        }
        let Some((ordinal, batch_blobs, outcome)) = in_flight.next().await else {
            break;
        };
        match outcome {
            Ok(()) => {
                stored_blobs += batch_blobs;
                finished_requests += 1;
                transfer.report_phase(&format!(
                    "Preloaded {stored_blobs}/{total_blobs} blob(s) ({finished_requests}/{total_requests} request(s))"
                ));
            }
            Err(error) => {
                failure.get_or_insert((ordinal, error));
            }
        }
    }
    let Some((ordinal, error)) = failure else {
        return Ok(());
    };
    match error {
        error @ (OakError::AuthRequired { .. }
        | OakError::RemoteMoved { .. }
        | OakError::RepoLocked) => Err(error),
        OakError::PushCapabilityUnavailable { message, .. } if message.starts_with("HTTP 413") => {
            Err(OakError::PushCapabilityUnavailable {
                message: format!(
                    "the server refused this push's files (request {ordinal}/{total_requests}: {message}); no branch state was changed; {stored_blobs} of {total_blobs} new blob(s) were uploaded and won't be sent again; the commits stay safe locally"
                ),
                recommended_next_commands: vec!["oak status --json".to_string()],
            })
        }
        OakError::PushCapabilityUnavailable { message, .. } => {
            Err(OakError::PushCapabilityUnavailable {
                message: format!(
                    "the server refused blob preload for this repository (request {ordinal}/{total_requests}: {message}), and it is too large to send without that. No branch changed; {stored_blobs} of {total_blobs} new files were uploaded, and nothing uses them yet. Your commits are safe here. Please tell us with `oak feedback`"
                ),
                recommended_next_commands: vec!["oak status --json".to_string()],
            })
        }
        error => {
            let detail = match error {
                OakError::Server(detail) | OakError::Http(detail) => detail,
                other => other.to_string(),
            };
            Err(OakError::Server(format!(
                "blob preload request {ordinal}/{total_requests} failed: {detail}. No branch head was moved and nothing was published; {stored_blobs} of {total_blobs} new blob(s) are stored on the server as unreferenced content-addressed objects and will not be re-sent. Retry `oak push`"
            )))
        }
    }
}

/// One headless preload request: upload the batch's chunks through the one
/// uploader, then store its blobs, and any trees that go with them, with an
/// ordinary `/push` that has no commit.
pub(super) async fn preload_one_batch(
    context: &PreloadRequestContext<'_>,
    ordinal: usize,
    batch: Vec<PlannedBlob>,
    trees: Vec<Hash>,
) -> Result<()> {
    const PRELOAD_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
    const PRELOAD_HEAD_RETRIES: usize = 3;
    let PreloadRequestContext {
        client,
        repo,
        remote,
        endpoint_path,
        api_key,
        request_path,
        repo_head,
        total_requests,
        pack_blobs,
        framed,
        transfer,
    } = context;
    let batch_blobs = batch.len();
    let declared_bytes = batch
        .iter()
        .fold(0u64, |total, blob| total.saturating_add(blob.size));
    let mut objects = materialize_planned_blob_batch(repo, batch)?;
    map_outgoing_blobs(&mut objects.blobs, &mut objects.chunks, *framed)?;
    let uploader = ChunkUploader {
        remote,
        endpoint_path,
        api_key: *api_key,
        retry: ChunkBusyRetryState::for_upload(declared_bytes),
        session: (*transfer).clone(),
    };
    upload_outgoing_chunks(
        &uploader,
        repo,
        std::mem::take(&mut objects.chunks),
        &mut objects.blobs,
    )
    .await?;
    let mut blobs = objects.blobs;
    let mut pending_trees = std::collections::VecDeque::from(trees);
    let mut trees = Vec::new();
    while let Some(objects) = materialize_next_staged_tree_batch(repo, &mut pending_trees)? {
        trees.extend(objects.trees);
    }
    let batch_trees = trees.len();
    let inline_blobs = blobs.iter().filter(|blob| !blob.content.is_empty()).count() as u64;
    let inline_bytes: u64 = blobs.iter().map(|blob| blob.content.len() as u64).sum();
    let wire_hash_format = match repo.hash_format()? {
        oak_core::HashFormat::V1 => None,
        other => Some(other.as_str().to_string()),
    };
    for attempt in 0..=PRELOAD_HEAD_RETRIES {
        let expected_head = repo_head
            .lock()
            .expect("preload head lock poisoned")
            .as_ref()
            .map(ToString::to_string);
        let request = PushRequest {
            // Without branch metadata the server compares this with
            // the repository head; it is a guard, not a head move.
            expected_head,
            expected_branch_head: None,
            force: false,
            branch: None,
            commits: Vec::new(),
            blobs,
            trees,
            hash_format: wire_hash_format.clone(),
        };
        let mut request = request;
        let WireBody {
            bytes: body,
            content_type,
        } = push_wire_body(&mut request, Some(*pack_blobs), *framed).map_err(|_| {
            OakError::InvalidArgument("could not encode the blob preload request".to_string())
        })?;
        blobs = request.blobs;
        trees = request.trees;
        let json_bytes = body.len();
        let compressed = if content_type == JSON_CONTENT_TYPE {
            crate::http::compress_push_body(remote, &body)
        } else {
            crate::http::compress_publication_body(remote, &body)
        };
        let (body, encoding) = match compressed {
            Some(compressed) => (compressed, Some("zstd")),
            None => (body, None),
        };
        output::vlog(&format!(
            "push: POST {request_path} (headless blob preload {ordinal}/{total_requests}: 0 commit(s), {batch_blobs} blob(s), {batch_trees} tree(s), {} body bytes{})",
            body.len(),
            if encoding.is_some() { format!(" zstd from {json_bytes}") } else { String::new() }
        ));
        let started = std::time::Instant::now();
        let mut builder = client
            .post(request_path)
            .header(reqwest::header::CONTENT_TYPE, content_type);
        if let Some(encoding) = encoding {
            builder = builder.header(reqwest::header::CONTENT_ENCODING, encoding);
        }
        let response = crate::http::send_idempotent_with_retry_until(
            with_auth(builder.body(body), *api_key),
            "blob preload",
            tokio::time::Instant::now() + PRELOAD_REQUEST_TIMEOUT,
        )
        .await?;
        let status = response.status();
        output::vlog(&format!(
            "push: headless blob preload {ordinal}/{total_requests} returned {status} in {:.3}s",
            started.elapsed().as_secs_f64()
        ));
        // A server that predates compressed push bodies tries to read the
        // zstd bytes as JSON and refuses them. Nothing was stored; resend
        // this request, and every later one to this server, uncompressed.
        if encoding.is_some() && status.as_u16() == 400 {
            let text = response.text().await.unwrap_or_default();
            if crate::http::is_json_body_refusal(&text) {
                crate::http::disable_push_body_compression(remote);
                output::vlog("push: the server doesn't read compressed push bodies; sending them uncompressed");
                continue;
            }
            return Err(preload_refused(format!("HTTP {status}")));
        }
        if status.is_redirection() {
            return Err(crate::http::server_error(response).await);
        }
        if status.as_u16() == 401 {
            return Err(OakError::AuthRequired {
                remote: remote.to_string(),
                status: 401,
            });
        }
        if matches!(status.as_u16(), 409 | 423 | 425) {
            // The server's "changed during push; retry" family:
            // transient, never a statement about capabilities.
            if attempt < PRELOAD_HEAD_RETRIES {
                let wait = std::time::Duration::from_millis(250 * (attempt as u64 + 1));
                tokio::time::sleep(crate::test_waits::scaled(wait)).await;
                continue;
            }
            return Err(OakError::Server(format!(
                "the server kept answering HTTP {status} (a transient conflict it asks clients to retry)"
            )));
        }
        if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
            // Out of space, or over a size limit: only the server knows
            // which, and says so.
            return Err(match crate::http::server_error(response).await {
                OakError::Server(detail) => preload_refused(detail),
                error => error,
            });
        }
        if status.is_client_error() && !crate::http::retryable_idempotent_status(status) {
            // A deterministic refusal of the preload itself (for
            // example a caller the server lets push only its own
            // branch): not a credential problem, and resending the
            // same request cannot succeed.
            return Err(preload_refused(format!("HTTP {status}")));
        }
        if !status.is_success() {
            return Err(OakError::Server(format!(
                "the server returned HTTP {status}; the response body was omitted because remote diagnostics may contain secrets"
            )));
        }
        let ack: PushResponse = response.json().await.map_err(|_| {
            OakError::Server("the server's reply was not a push receipt".to_string())
        })?;
        if encoding.is_some() {
            crate::http::confirm_push_body_compression(remote);
        }
        if ack.success {
            transfer.record_inline_blobs(inline_blobs, inline_bytes);
            return Ok(());
        }
        // The repository head moved since it was read. Nothing was
        // stored; resend against the head the server reported.
        if attempt == PRELOAD_HEAD_RETRIES {
            break;
        }
        let observed = match ack.new_head {
            Some(head) => Some(Hash::from_hex(&head)?),
            None => None,
        };
        *repo_head.lock().expect("preload head lock poisoned") = observed;
    }
    // `main` genuinely moved under every attempt: transient.
    Err(OakError::Server(
        "the repository head kept moving during preload".to_string(),
    ))
}
