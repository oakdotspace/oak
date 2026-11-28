//! Push operation caps, envelope sizing, capability probes, and transport selection.

use oak_core::protocol::{BlobCheckRequest, BlobCheckResponse, BranchPushData as BranchData};
use oak_core::{Hash, OakError, Repository, Result, SqliteRepository};

use super::planning::{PlannedBlob, PlannedObjects};
use super::wire::{commit_to_wire, with_auth};

#[cfg(test)]
pub(super) fn wire_size<T: serde::Serialize>(value: &T) -> Result<usize> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|error| OakError::InvalidArgument(format!(
            "push admission phase could not size the staged metadata envelope: {error}; no remote state was mutated"
        )))
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct PushOperationTotals {
    pub(super) commits: usize,
    pub(super) trees: usize,
    pub(super) direct_tree_entries: usize,
    pub(super) file_changes: usize,
    pub(super) canonical_metadata_bytes: usize,
    pub(super) chunk_refs: usize,
    pub(super) blobs: usize,
    pub(super) declared_blob_bytes: u64,
    /// The server reads framed bodies.
    pub(super) framed: bool,
}

pub(super) fn push_operation_totals(
    commits: &[&oak_core::Commit],
    objects: &PlannedObjects,
    branches: &[BranchData],
    framed: bool,
) -> PushOperationTotals {
    let commit_metadata = commits.iter().fold(0usize, |total, commit| {
        total.saturating_add(oak_core::protocol::staged_commit_metadata_bytes(
            &commit_to_wire(commit),
        ))
    });
    let blob_metadata = objects.blobs.iter().fold(0usize, |total, blob| {
        total.saturating_add(blob_metadata_bytes(blob))
    });
    PushOperationTotals {
        commits: commits.len(),
        trees: objects.tree_hashes.len(),
        direct_tree_entries: objects.direct_tree_entries,
        file_changes: commits.iter().fold(0usize, |total, commit| {
            total.saturating_add(commit.files.len())
        }),
        canonical_metadata_bytes: branches
            .iter()
            .fold(0usize, |total, branch| {
                total.saturating_add(oak_core::protocol::staged_branch_metadata_bytes(branch))
            })
            .saturating_add(commit_metadata)
            .saturating_add(objects.tree_metadata_bytes)
            .saturating_add(blob_metadata),
        chunk_refs: objects
            .blobs
            .iter()
            .fold(0usize, |total, blob| total.saturating_add(blob.chunk_refs)),
        blobs: objects.blobs.len(),
        declared_blob_bytes: objects
            .blobs
            .iter()
            .fold(0u64, |total, blob| total.saturating_add(blob.size)),
        framed,
    }
}

pub(super) fn blob_metadata_bytes(blob: &PlannedBlob) -> usize {
    blob.hash
        .as_str()
        .len()
        .saturating_add(16)
        .saturating_add(blob.chunk_refs.saturating_mul(64 + 16))
}

pub(super) fn totals_for_remote_missing_blobs(
    mut totals: PushOperationTotals,
    objects: &PlannedObjects,
    missing: &std::collections::HashSet<Hash>,
) -> PushOperationTotals {
    let all_blob_metadata = objects.blobs.iter().fold(0usize, |total, blob| {
        total.saturating_add(blob_metadata_bytes(blob))
    });
    let mut missing_blob_metadata = 0usize;
    totals.blobs = 0;
    totals.chunk_refs = 0;
    totals.declared_blob_bytes = 0;
    for blob in &objects.blobs {
        if missing.contains(&blob.hash) {
            totals.blobs = totals.blobs.saturating_add(1);
            totals.chunk_refs = totals.chunk_refs.saturating_add(blob.chunk_refs);
            totals.declared_blob_bytes = totals.declared_blob_bytes.saturating_add(blob.size);
            missing_blob_metadata = missing_blob_metadata.saturating_add(blob_metadata_bytes(blob));
        }
    }
    totals.canonical_metadata_bytes = totals
        .canonical_metadata_bytes
        .saturating_sub(all_blob_metadata)
        .saturating_add(missing_blob_metadata);
    totals
}

/// What one push may carry in all. New blobs aren't counted: they go up ahead
/// of the publication in requests of their own, each bounded by
/// [`split_ordinary_preload_batches`]. Nor are the files every commit's
/// snapshot resolves to: a commit sends only the trees it changes, so fifty
/// commits to a large repository cost no more than fifty to a small one.
pub(super) fn validate_push_operation_caps(totals: PushOperationTotals) -> Result<()> {
    let checks = [
        (
            "commits",
            totals.commits,
            oak_core::protocol::STAGED_OPERATION_MAX_COMMITS,
        ),
        (
            "tree objects",
            totals.trees,
            oak_core::protocol::STAGED_MAX_TREE_OBJECTS,
        ),
        (
            "direct tree entries",
            totals.direct_tree_entries,
            oak_core::protocol::STAGED_MAX_DIRECT_TREE_ENTRIES,
        ),
        (
            "file changes",
            totals.file_changes,
            oak_core::protocol::STAGED_MAX_FILE_CHANGES,
        ),
        (
            "canonical metadata bytes",
            totals.canonical_metadata_bytes,
            oak_core::protocol::STAGED_MAX_CANONICAL_METADATA_BYTES,
        ),
        (
            "chunk references",
            totals.chunk_refs,
            oak_core::protocol::STAGED_MAX_CHUNK_REFS,
        ),
    ];
    for (dimension, actual, limit) in checks {
        if actual > limit {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected the whole operation: {dimension} total {actual} exceeds limit {limit}; split the work into smaller commits or pushes so each fits. No remote state was mutated"
            )));
        }
    }
    if totals.declared_blob_bytes > oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected the whole operation: declared blob bytes total {} exceeds limit {}; reduce the outgoing content to fit this cumulative limit. No remote state was mutated",
            totals.declared_blob_bytes,
            oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES
        )));
    }
    Ok(())
}

/// The files one publication request carries: more when it carries them as
/// bytes, as long as they are small.
pub(super) fn publication_max_blobs(framed: bool, declared_blob_bytes: u64) -> usize {
    if framed && declared_blob_bytes <= FRAMED_PUBLICATION_BYTES {
        FRAMED_BATCH_BLOBS
    } else {
        oak_core::protocol::MAPPING_PROOF_MAX_BLOBS
    }
}

/// Files, and their content, in one framed request that only carries files.
pub(super) const FRAMED_BATCH_BLOBS: usize = 4096;
pub(super) const FRAMED_BATCH_BYTES: u64 = 16 * 1024 * 1024;
/// New content a framed publication carries itself. More goes ahead of it,
/// several requests at a time.
pub(super) const FRAMED_PUBLICATION_BYTES: u64 = 24 * 1024 * 1024;

pub(super) fn staged_protocol_required(totals: PushOperationTotals) -> bool {
    totals.commits > oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS
        || totals.blobs > publication_max_blobs(totals.framed, totals.declared_blob_bytes)
        || totals.chunk_refs > oak_core::protocol::MAPPING_PROOF_PAGE_CHUNK_REFS
        || totals.declared_blob_bytes > STAGED_CLIENT_BLOB_BATCH_BYTES
}

#[cfg(test)]
pub(super) fn select_staged_protocol(totals: PushOperationTotals) -> Result<bool> {
    let staged = staged_protocol_required(totals);
    if staged {
        validate_push_operation_caps(totals)?;
    }
    Ok(staged)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PushTransport {
    LegacyOrdinary,
    /// The server's staged workers are not ready, but it advertises
    /// `headless_preload_v1` and only the remote-missing blob totals exceed
    /// one ordinary request: preload those blobs in bounded headless
    /// requests, then publish through the unchanged ordinary path.
    OrdinaryBlobPreload,
    PhaseOneOrdinaryBootstrap,
    StagedRequiredUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerPushCapability {
    Legacy,
    PhaseOneOrdinaryBootstrap,
}

#[derive(Clone, Copy)]
pub(super) struct FirstPublicationState<'a> {
    /// The commit whose files come first in what is uploaded
    /// ([`order_for_packs`]).
    pub(super) pack_order: Option<(&'a SqliteRepository, &'a oak_core::Commit)>,
    pub(super) repo_needs_creation: bool,
    pub(super) phase_one_ordinary_allowed: bool,
    /// Why this operation may never be a blob preload followed by one
    /// publication, whatever the server offers. Part of the decision so
    /// push and `push --plan` cannot disagree.
    pub(super) blob_preload_excluded: Option<&'static str>,
}

/// `main` is bootstrapped only into a repository without one, as one
/// self-contained first publication: never as a preload-then-publish. Push
/// and `push --plan` both feed this into the shared transport decision.
pub(super) const MAIN_BOOTSTRAP_PRELOAD_EXCLUSION: &str =
    "the first publication of `main` is not self-contained";

/// The selected transport plus what it was selected from, so the caller can
/// execute a blob preload or report exactly why publication is impossible.
pub(super) struct PushTransportDecision {
    pub(super) transport: PushTransport,
    /// Operation totals counting only blobs the server reported missing.
    pub(super) totals: PushOperationTotals,
    /// `None` when the push fits one ordinary request and no probe was sent.
    pub(super) capability: Option<ServerPushCapability>,
    /// Bounded headless requests for [`PushTransport::OrdinaryBlobPreload`].
    pub(super) preload_batches: Vec<Vec<PlannedBlob>>,
    /// Why a blob preload was not selected although the server offers it.
    pub(super) preload_refusal: Option<String>,
}

impl PushTransportDecision {
    pub(super) fn ordinary(totals: PushOperationTotals) -> Self {
        Self {
            transport: PushTransport::LegacyOrdinary,
            totals,
            capability: None,
            preload_batches: Vec::new(),
            preload_refusal: None,
        }
    }

    /// Stable label for `oak push --plan --json`.
    pub(super) fn label(&self) -> &'static str {
        match self.transport {
            PushTransport::LegacyOrdinary => "ordinary",
            PushTransport::OrdinaryBlobPreload => "ordinary_blob_preload",
            PushTransport::PhaseOneOrdinaryBootstrap => "phase_one_bootstrap",
            PushTransport::StagedRequiredUnavailable => "unavailable",
        }
    }

    pub(super) fn unavailable_error(&self) -> OakError {
        staged_required_unavailable_error(
            self.totals,
            self.capability,
            self.preload_refusal.as_deref(),
        )
    }
}

/// The totals that remain once every remote-missing blob has been preloaded:
/// what the final ordinary publication request itself must fit.
pub(super) fn totals_without_blobs(mut totals: PushOperationTotals) -> PushOperationTotals {
    totals.blobs = 0;
    totals.chunk_refs = 0;
    totals.declared_blob_bytes = 0;
    totals
}

pub(super) async fn select_push_transport(
    client: &reqwest::Client,
    remote: &str,
    api_key: Option<&str>,
    totals: PushOperationTotals,
    allow_phase_one_ordinary_bootstrap: bool,
    allow_ordinary_blob_preload: bool,
) -> Result<(PushTransport, Option<ServerPushCapability>)> {
    if !staged_protocol_required(totals) {
        return Ok((PushTransport::LegacyOrdinary, None));
    }
    validate_push_operation_caps(totals)?;
    let capability = server_push_capability(client, remote, api_key).await?;
    let transport = match capability {
        ServerPushCapability::PhaseOneOrdinaryBootstrap if allow_phase_one_ordinary_bootstrap => {
            PushTransport::PhaseOneOrdinaryBootstrap
        }
        // Blobs are immutable, content-addressed and referenced by no head
        // until a commit names them, so uploading them ahead of the single
        // ordinary publication changes nothing a reader can observe. Commit
        // count is different: it bounds the publication request itself.
        ServerPushCapability::PhaseOneOrdinaryBootstrap
            if allow_ordinary_blob_preload
                && !staged_protocol_required(totals_without_blobs(totals)) =>
        {
            PushTransport::OrdinaryBlobPreload
        }
        ServerPushCapability::Legacy | ServerPushCapability::PhaseOneOrdinaryBootstrap => {
            PushTransport::StagedRequiredUnavailable
        }
    };
    Ok((transport, Some(capability)))
}

pub(super) async fn select_push_transport_for_plan(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    totals: PushOperationTotals,
    objects: &PlannedObjects,
    first_publication: FirstPublicationState<'_>,
) -> Result<PushTransportDecision> {
    if !staged_protocol_required(totals) {
        return Ok(PushTransportDecision::ordinary(totals));
    }
    let mut totals = totals;
    if first_publication.repo_needs_creation && !totals.framed {
        // A repo that isn't there yet said nothing about itself.
        server_push_capability(client, remote, api_key).await?;
        totals.framed = crate::http::push_body_is_framed(remote, endpoint_path);
        if !staged_protocol_required(totals) {
            return Ok(PushTransportDecision::ordinary(totals));
        }
    }
    let missing = if first_publication.repo_needs_creation {
        objects.blobs.iter().map(|blob| blob.hash.clone()).collect()
    } else {
        let unproven: Vec<PlannedBlob> = objects
            .blobs
            .iter()
            .filter(|blob| !objects.server_has_blobs.contains(&blob.hash))
            .cloned()
            .collect();
        // The server is missing at most the blobs not already proven present,
        // so when even all of those fit one ordinary publication there is
        // nothing to decide: skip the presence probe, a sequential round trip
        // the publication's own blob check would repeat. This is the common
        // case of a small change to a repository with more files than one
        // envelope holds.
        let unproven_hashes: std::collections::HashSet<Hash> =
            unproven.iter().map(|blob| blob.hash.clone()).collect();
        let upper_bound = totals_for_remote_missing_blobs(totals, objects, &unproven_hashes);
        if !staged_protocol_required(upper_bound) {
            return Ok(PushTransportDecision::ordinary(upper_bound));
        }
        remote_missing_staged_blobs(client, remote, endpoint_path, api_key, &unproven).await?
    };
    select_push_transport_for_missing(
        client,
        remote,
        api_key,
        totals,
        objects,
        &missing,
        first_publication,
    )
    .await
}

/// [`select_push_transport_for_plan`] for a caller that already asked the
/// server which outgoing blobs it is missing.
pub(super) async fn select_push_transport_for_missing(
    client: &reqwest::Client,
    remote: &str,
    api_key: Option<&str>,
    totals: PushOperationTotals,
    objects: &PlannedObjects,
    missing: &std::collections::HashSet<Hash>,
    first_publication: FirstPublicationState<'_>,
) -> Result<PushTransportDecision> {
    let totals = totals_for_remote_missing_blobs(totals, objects, missing);
    // A preload sends blobs to a repository that already exists; creating
    // one stays behind the first-publication paths.
    let (mut transport, capability) = select_push_transport(
        client,
        remote,
        api_key,
        totals,
        first_publication.phase_one_ordinary_allowed,
        !first_publication.repo_needs_creation && first_publication.blob_preload_excluded.is_none(),
    )
    .await?;
    let mut preload_batches = Vec::new();
    let mut preload_refusal = first_publication
        .blob_preload_excluded
        .filter(|_| {
            transport == PushTransport::StagedRequiredUnavailable
                && capability == Some(ServerPushCapability::PhaseOneOrdinaryBootstrap)
                && !staged_protocol_required(totals_without_blobs(totals))
        })
        .map(str::to_string);
    if transport == PushTransport::OrdinaryBlobPreload {
        let mut blobs: Vec<PlannedBlob> = objects
            .blobs
            .iter()
            .filter(|blob| missing.contains(&blob.hash))
            .cloned()
            .collect();
        if let Some((repo, tip)) = first_publication.pack_order.filter(|_| totals.framed) {
            order_for_packs(repo, tip, &mut blobs)?;
        }
        match split_ordinary_preload_batches(blobs, totals.framed) {
            Ok(batches) => preload_batches = batches,
            Err(reason) => {
                transport = PushTransport::StagedRequiredUnavailable;
                preload_refusal = Some(reason);
            }
        }
    }
    Ok(PushTransportDecision {
        transport,
        totals,
        capability,
        preload_batches,
        preload_refusal,
    })
}

/// Put a push's files in the order their packs should have: the tip's files
/// by path, so a folder is one range of a pack, and then the files only its
/// history names, which a reader of the tip then never has to skip.
pub(super) fn order_for_packs(
    repo: &SqliteRepository,
    tip: &oak_core::Commit,
    blobs: &mut [PlannedBlob],
) -> Result<()> {
    // By stored path: the order of a pack shouldn't say how the names in an
    // encrypted path sort.
    let Some(manifest) = repo.get_stored_manifest(&tip.manifest_hash)? else {
        return Ok(());
    };
    let mut places = std::collections::HashMap::with_capacity(manifest.entries.len());
    for (place, entry) in manifest.entries.iter().enumerate() {
        places.entry(&entry.blob_hash).or_insert(place);
    }
    blobs.sort_by_key(|blob| places.get(&blob.hash).copied().unwrap_or(usize::MAX));
    Ok(())
}

/// Split remote-missing blobs into headless preload requests that each stay
/// inside the ordinary publication envelope: at most 128 blobs, 64 MiB of
/// declared content and 10,000 chunk references. A `framed` request takes
/// more, smaller files (4,096, 16 MiB), which the server keeps as one pack. A single blob larger than
/// 64 MiB travels alone; its bytes go through the chunk endpoints and the
/// request carries only its chunk references, exactly as an ordinary push of
/// one large file does.
pub(super) fn split_ordinary_preload_batches(
    blobs: Vec<PlannedBlob>,
    framed: bool,
) -> std::result::Result<Vec<Vec<PlannedBlob>>, String> {
    let (max_blobs, max_bytes) = if framed {
        (FRAMED_BATCH_BLOBS, FRAMED_BATCH_BYTES)
    } else {
        (
            oak_core::protocol::MAPPING_PROOF_MAX_BLOBS,
            STAGED_CLIENT_BLOB_BATCH_BYTES,
        )
    };
    let max_chunk_refs = oak_core::protocol::MAPPING_PROOF_PAGE_CHUNK_REFS;
    let mut batches = Vec::new();
    let mut current: Vec<PlannedBlob> = Vec::new();
    let mut current_bytes = 0u64;
    let mut current_chunk_refs = 0usize;
    for blob in blobs {
        if blob.chunk_refs > max_chunk_refs {
            return Err(format!(
                "blob {} alone carries {} chunk references > {max_chunk_refs}",
                blob.hash, blob.chunk_refs
            ));
        }
        if !current.is_empty()
            && (current.len() == max_blobs
                || current_bytes.saturating_add(blob.size) > max_bytes
                || current_chunk_refs.saturating_add(blob.chunk_refs) > max_chunk_refs)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
            current_chunk_refs = 0;
        }
        current_bytes = current_bytes.saturating_add(blob.size);
        current_chunk_refs = current_chunk_refs.saturating_add(blob.chunk_refs);
        current.push(blob);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Ok(batches)
}

/// Each measured total that exceeds the ordinary publication envelope, as
/// `"<measured> > <limit>"`.
pub(super) fn ordinary_envelope_excess(totals: PushOperationTotals) -> Vec<String> {
    let mut excess = Vec::new();
    if totals.commits > oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS {
        excess.push(format!(
            "{} outgoing commits > {}",
            totals.commits,
            oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS
        ));
    }
    let max_blobs = publication_max_blobs(totals.framed, totals.declared_blob_bytes);
    if totals.blobs > max_blobs {
        excess.push(format!("{} new blobs > {max_blobs}", totals.blobs));
    }
    if totals.declared_blob_bytes > STAGED_CLIENT_BLOB_BATCH_BYTES {
        excess.push(format!(
            "{} new blob bytes > {} (64 MiB)",
            totals.declared_blob_bytes, STAGED_CLIENT_BLOB_BATCH_BYTES
        ));
    }
    if totals.chunk_refs > oak_core::protocol::MAPPING_PROOF_PAGE_CHUNK_REFS {
        excess.push(format!(
            "{} new chunk references > {}",
            totals.chunk_refs,
            oak_core::protocol::MAPPING_PROOF_PAGE_CHUNK_REFS
        ));
    }
    excess
}

/// The deterministic refusal for a push that needs `staged_v1` on a server
/// that has not activated it and offers no bridge for this operation. It is a
/// server-capability outcome (exit 6, `push_capability_unavailable`), never a
/// usage error, and it is returned before the first mutating request.
pub(super) fn staged_required_unavailable_error(
    totals: PushOperationTotals,
    capability: Option<ServerPushCapability>,
    preload_refusal: Option<&str>,
) -> OakError {
    let excess = ordinary_envelope_excess(totals);
    let measured = if excess.is_empty() {
        String::new()
    } else {
        format!(" ({})", excess.join("; "))
    };
    let blob_only = !staged_protocol_required(totals_without_blobs(totals));
    let bridge = match (capability, preload_refusal) {
        (_, Some(reason)) => format!(
            ", and its headless blob preload (ordinary_bootstrap_protocol=headless_preload_v1) cannot carry this content: {reason}"
        ),
        (Some(ServerPushCapability::PhaseOneOrdinaryBootstrap), None) if blob_only => {
            ", and its headless blob preload (ordinary_bootstrap_protocol=headless_preload_v1) needs a remote repository that already exists".to_string()
        }
        (Some(ServerPushCapability::PhaseOneOrdinaryBootstrap), None) => {
            ", and its headless blob preload (ordinary_bootstrap_protocol=headless_preload_v1) lifts only the new-blob count and byte limits".to_string()
        }
        _ => ", and it does not advertise ordinary_bootstrap_protocol=headless_preload_v1, so new blobs cannot be preloaded ahead of one ordinary publication".to_string(),
    };
    OakError::PushCapabilityUnavailable {
        message: format!(
            "this push exceeds the safe ordinary publication envelope{measured} and requires staged_v1, but the server has not advertised the complete staged capability set{bridge}; the commits stay safe locally and publish unchanged once the server activates staged_v1; no remote state was mutated"
        ),
        recommended_next_commands: vec!["oak push --plan --json".to_string()],
    }
}

/// Parents of `commits` that are not among them: where the outgoing suffix
/// meets history the server already holds. Distinct, in first-seen order.
pub(super) fn outgoing_boundary_parents(commits: &[oak_core::Commit]) -> Vec<Hash> {
    let outgoing: std::collections::HashSet<&Hash> =
        commits.iter().map(|commit| &commit.hash).collect();
    let mut seen = std::collections::HashSet::new();
    let mut parents = Vec::new();
    for commit in commits {
        for parent in [
            commit.parent_hash.as_ref(),
            commit.merge_parent_hash.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !outgoing.contains(parent) && seen.insert(parent.clone()) {
                parents.push(parent.clone());
            }
        }
    }
    parents
}

pub(super) fn outgoing_operation_is_self_contained(commits: &[oak_core::Commit]) -> bool {
    let hashes: std::collections::HashSet<&Hash> =
        commits.iter().map(|commit| &commit.hash).collect();
    commits.iter().all(|commit| {
        [
            commit.parent_hash.as_ref(),
            commit.merge_parent_hash.as_ref(),
        ]
        .into_iter()
        .flatten()
        .all(|parent| hashes.contains(parent))
    })
}

pub(super) const BLOB_CHECK_PAGE_HASHES: usize = 10_000;

pub(super) fn validate_blob_check_missing(
    requested: &[String],
    returned: Vec<String>,
    context: &str,
) -> Result<std::collections::HashSet<String>> {
    let expected: std::collections::HashSet<&str> = requested.iter().map(String::as_str).collect();
    let mut missing = std::collections::HashSet::new();
    for hash in returned {
        if !expected.contains(hash.as_str()) {
            return Err(OakError::InvalidArgument(format!(
                "{context} returned unrequested hash {hash}; no remote state was mutated"
            )));
        }
        if !missing.insert(hash.clone()) {
            return Err(OakError::InvalidArgument(format!(
                "{context} returned duplicate hash {hash}; no remote state was mutated"
            )));
        }
    }
    Ok(missing)
}

pub(super) async fn remote_missing_staged_blobs(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    blobs: &[PlannedBlob],
) -> Result<std::collections::HashSet<Hash>> {
    let mut missing = std::collections::HashSet::new();
    for page in blobs.chunks(BLOB_CHECK_PAGE_HASHES) {
        let hashes: Vec<String> = page.iter().map(|blob| blob.hash.to_string()).collect();
        let request = with_auth(
            client
                .post(format!("{remote}/api/{endpoint_path}/blobs/check"))
                .json(&BlobCheckRequest {
                    hashes: hashes.clone(),
                    verify_content: false,
                }),
            api_key,
        );
        let response = crate::http::send_idempotent_with_retry_until(
            request,
            "staged blob-content check",
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await
        .map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase could not check staged blob content: {error}; no remote state was mutated"
            ))
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let detail = crate::http::error_text(response).await;
            return Err(OakError::InvalidArgument(format!(
                "push admission phase could not check staged blob content: blobs/check returned {status} ({detail}); no remote state was mutated"
            )));
        }
        let proof: BlobCheckResponse = response.json().await.map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase could not decode staged blob content check: {error}; no remote state was mutated"
            ))
        })?;
        let checked = validate_blob_check_missing(&hashes, proof.missing, "staged blob check")?;
        for hash in checked {
            missing.insert(Hash::from_hex(&hash).map_err(|error| {
                OakError::InvalidArgument(format!(
                    "staged blob check returned an invalid hash {hash}: {error}; no remote state was mutated"
                ))
            })?);
        }
    }
    Ok(missing)
}

pub(super) async fn server_push_capability(
    client: &reqwest::Client,
    remote: &str,
    api_key: Option<&str>,
) -> Result<ServerPushCapability> {
    let response = with_auth(client.get(format!("{remote}/api/capabilities")), api_key)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|error| OakError::Http(error.to_string()))?;
    if matches!(response.status().as_u16(), 404 | 405) {
        return Ok(ServerPushCapability::Legacy);
    }
    if !response.status().is_success() {
        return Err(OakError::InvalidArgument(format!(
            "server staged-session capability probe failed (HTTP {}); no remote state was mutated",
            response.status()
        )));
    }
    let capability: serde_json::Value =
        tokio::time::timeout(std::time::Duration::from_secs(10), response.json())
            .await
            .map_err(|_| OakError::Http("server capability response timed out".to_string()))?
            .map_err(|error| OakError::Http(error.to_string()))?;
    // The server advertises this exact append-only shape. It preserves
    // object-only ordinary pushes (which cannot move a head) and one bounded
    // ordinary publication, unlike an unknown legacy server whose semantics
    // cannot be assumed safely.
    if let Some(push_body) = capability["push_body"].as_str() {
        crate::http::note_push_body(remote, "", Some(push_body));
    }
    let phase_one_ordinary = capability["push_protocol"] == "legacy"
        && capability["staged_capabilities_ready"] == false
        && capability["staged_session_protocol"] == "opaque_v1"
        && capability["staged_abort_protocol"] == oak_core::protocol::STAGED_ABORT_PROTOCOL
        && capability["known_loss_protocol"] == oak_core::protocol::KNOWN_LOSS_PROTOCOL
        && capability["ordinary_bootstrap_protocol"]
            == oak_core::protocol::ORDINARY_BOOTSTRAP_PROTOCOL;
    Ok(if phase_one_ordinary {
        ServerPushCapability::PhaseOneOrdinaryBootstrap
    } else {
        ServerPushCapability::Legacy
    })
}

/// Batch size for the bootstrap loop that pushes imported git history.
/// Each batch is one round-trip and one round of in-memory blob/tree
/// collection — so the value trades request count vs. peak memory. 500
/// commits keeps the per-batch JSON body well under the 100 MB Cloudflare
/// request limit and bounds the blob working set for typical repos.
pub(super) const BOOTSTRAP_BATCH_SIZE: usize = oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS;
pub(super) const STAGED_MAX_TREES: usize = oak_core::protocol::STAGED_MAX_TREE_OBJECTS;
pub(super) const STAGED_MAX_TREE_ENTRIES: usize =
    oak_core::protocol::STAGED_MAX_DIRECT_TREE_ENTRIES;
pub(super) const STAGED_MAX_BLOBS: usize = oak_core::protocol::STAGED_MAX_BLOBS;
pub(super) const STAGED_MAX_BLOB_BYTES: u64 = oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES;
pub(super) const STAGED_CLIENT_BLOB_BATCH_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const STAGED_MAX_METADATA_BYTES: usize =
    oak_core::protocol::STAGED_MAX_CANONICAL_METADATA_BYTES;
