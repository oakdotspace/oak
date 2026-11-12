//! `oak serve` — a minimal, self-hostable Oak server backed by SQLite.
//!
//! This is the answer to "I want to host my own Oak repos without running the
//! whole oak.space stack." It speaks the same push/pull/clone wire protocol the
//! hosted server speaks (the shared [`oak_core::protocol`] types), but with a
//! deliberately tiny surface:
//!
//!   * **Storage is SQLite + the local blob store** — one `*.oakdb` file per
//!     repo under `--dir`, opened through [`oak_core::SqliteRepository`] (the
//!     exact store the `oak` CLI uses locally). No PostgreSQL, no R2.
//!   * **No organizations, users, or auth model.** Repos are addressed as
//!     `{owner}/{name}` purely as a directory namespace — `owner` carries no
//!     permission meaning. An optional `--token` shared secret is the only
//!     access control. The server binds loopback by default; widening the bind
//!     address requires a token.
//!
//! Point the CLI at it with `oak clone http://<host>:<port>/<owner>/<name>`;
//! everything after that is the ordinary CLI. Because this server never
//! configures R2, every chunk-check response sets `upload_url: None`, which
//! routes the client onto the server-mediated `PUT /chunks/{hash}` +
//! inline-download path it already supports in production.
//!
//! Beyond push/pull/clone it carries the collaboration surface the CLI
//! expects of a server: squash-merge onto `main` (`oak merge`), branch
//! listing/detail/rename (`oak branch list --remote`, `oak close --remote`,
//! remote review, `oak log --remote`), repo listing, `whoami`, raw file reads
//! for parent sync, and a local content-integrity proof with snapshot-pinned
//! clones (`oak doctor`, `oak blob info`, `clone --shallow/--path/
//! --expected-head`). A token-protected server also serves the `/cli-auth`
//! page `oak login` opens: the operator pastes the shared token there once and
//! the CLI stores it, so later commands need no `OAK_API_KEY`. Repo admin
//! works too: stored description/visibility (`oak repo visibility`; the label
//! is reported, not enforced — `--token` is the only access control), delete,
//! transfer between owner namespaces, and `/api/orgs`, which lists owner
//! directories so the interactive first `oak push` can pick one. Hosted-only
//! surfaces stay absent: there is no CI (runs list is always empty and merges
//! are never gated), no web UI, no feedback, sites, users, or path
//! permissions. See `docs/self-hosting.md`.

#[path = "serve_tags.rs"]
mod tags;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path as AxPath, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};

use oak_core::protocol::{
    tree_data_to_core, tree_to_wire, validate_staged_closure_bounded, BlobCheckRequest,
    BlobCheckResponse, BlobData, BlobInfoRequest, BlobInfoResponse, BlobProofChunk,
    BlobProofDescriptor, BlobProofFinalizeRequest, BlobProofPagesRequest, BlobProofPagesResponse,
    BlobProofRequest, BlobProofResponse, BranchPullData, BranchPushData, ChunkCheckRequest,
    ChunkCheckServerResponse, ChunkDownloadInfo, ChunkDownloadRequest, ChunkDownloadResponse,
    ChunkRefData, ChunkUploadInfo, ChunkUploadedRequest, CommitData, CommitInfoRequest,
    CommitInfoResponse, CreateRepoRequest, ErrorResponse, FileChangeData, MappingProofJob,
    PullQuery, PullResponse, PushRequest, PushResponse, RepoResponse, StagedAbortRequest,
    StagedAbortResponse, StagedPushRequest,
};
use oak_core::{
    collect_tree_objects, hash_bytes, Blob, Branch, BranchStatus, ChangeType, ChunkInfo,
    CloseReason, Commit, Hash, MetadataKey, OakError, Repository, Result, SqliteRepository, Tree,
};

/// Shared server state. Cheap to clone (a path + `Arc`s), as axum requires.
#[derive(Clone)]
struct ServeState {
    /// Directory holding one `<owner>/<name>.oakdb` per repo.
    root: PathBuf,
    /// Optional shared bearer token. When `Some`, every request must send
    /// `Authorization: Bearer <token>` (except the `oak login` page, which
    /// takes it as a form field). When `None`, the server is open.
    token: Option<Arc<String>>,
    /// One writer lock per repo. Merge, rename, and push each read refs and
    /// then move them; serializing them per repo keeps a merge from landing
    /// on a branch head a concurrent push just replaced.
    writers: Arc<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>>>,
    /// Per-process key for the chunk-fetch capabilities `chunks/download`
    /// hands out (see [`chunk_fetch_capability`]).
    chunk_link_key: Arc<[u8; 32]>,
}

impl ServeState {
    fn new(root: PathBuf, token: Option<String>) -> Self {
        let seed = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        Self {
            root,
            token: token.map(Arc::new),
            writers: Arc::default(),
            chunk_link_key: Arc::new(*blake3::hash(seed.as_bytes()).as_bytes()),
        }
    }

    fn writer(&self, owner: &str, name: &str) -> Arc<std::sync::Mutex<()>> {
        // Invalid names never reach a repo (`repo_db_path` rejects them), so
        // they get a private lock instead of a map entry.
        if check_segment(owner).is_err() || check_segment(name).is_err() {
            return Arc::default();
        }
        let mut writers = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        // Requests may name repos that don't exist; drop locks nobody holds
        // so the map stays bounded by the repos actually in use.
        if writers.len() >= MAX_IDLE_WRITER_LOCKS {
            writers.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        writers
            .entry(format!("{owner}/{name}"))
            .or_default()
            .clone()
    }
}

/// Writer-lock map size at which idle entries are pruned.
const MAX_IDLE_WRITER_LOCKS: usize = 1024;

/// Hold a repo's writer lock for the rest of the enclosing blocking closure.
fn lock_writer(writer: &std::sync::Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    writer.lock().unwrap_or_else(|e| e.into_inner())
}

const STAGED_SESSION_TTL_SECS: i64 = oak_core::protocol::STAGED_ACTIVE_SESSION_TTL_SECS;
const MAX_TREE_OBJECTS: usize = oak_core::protocol::STAGED_MAX_TREE_OBJECTS;
const MAX_DIRECT_TREE_ENTRIES: usize = oak_core::protocol::STAGED_MAX_DIRECT_TREE_ENTRIES;
const MAX_FILE_CHANGES: usize = oak_core::protocol::STAGED_MAX_FILE_CHANGES;
const MAX_METADATA_BYTES: usize = oak_core::protocol::STAGED_MAX_CANONICAL_METADATA_BYTES;
const MAX_BLOBS: usize = oak_core::protocol::STAGED_MAX_BLOBS;
const MAX_BLOB_BYTES: u64 = oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES;
const MAX_COMPLETED_STAGE_TOMBSTONES: usize = 256;

fn staged_branch_identity(branch: &BranchPushData) -> std::result::Result<String, ServeError> {
    let bytes = serde_json::to_vec(branch)
        .map_err(|error| ServeError::bad_request(format!("invalid staged branch data: {error}")))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn validate_object_envelope_caps(
    commits: &[CommitData],
    trees: &[oak_core::protocol::TreeData],
    blobs: &[BlobData],
    branch: &BranchPushData,
    max_commits: usize,
) -> std::result::Result<(), ServeError> {
    let direct_entries = trees.iter().map(|tree| tree.entries.len()).sum::<usize>();
    let file_changes = commits
        .iter()
        .map(|commit| commit.files.len())
        .sum::<usize>();
    let blob_bytes = blobs
        .iter()
        .fold(0u64, |total, blob| total.saturating_add(blob.size));
    let chunk_refs = blobs.iter().fold(0usize, |total, blob| {
        total.saturating_add(blob.chunks.len())
    });
    let metadata = oak_core::protocol::staged_branch_metadata_bytes(branch).saturating_add(
        commits
            .iter()
            .fold(0usize, |total, commit| {
                total.saturating_add(oak_core::protocol::staged_commit_metadata_bytes(commit))
            })
            .saturating_add(trees.iter().fold(0usize, |total, tree| {
                total.saturating_add(oak_core::protocol::staged_tree_metadata_bytes(tree))
            }))
            .saturating_add(blobs.iter().fold(0usize, |total, blob| {
                total.saturating_add(oak_core::protocol::staged_blob_metadata_bytes(blob))
            })),
    );
    if commits.len() > max_commits
        || trees.len() > MAX_TREE_OBJECTS
        || direct_entries > MAX_DIRECT_TREE_ENTRIES
        || file_changes > MAX_FILE_CHANGES
        || blobs.len() > MAX_BLOBS
        || blob_bytes > MAX_BLOB_BYTES
        || chunk_refs > oak_core::protocol::STAGED_MAX_CHUNK_REFS
        || metadata > MAX_METADATA_BYTES
    {
        return Err(ServeError::bad_request(
            "object envelope exceeds server admission caps",
        ));
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ServeStageState {
    #[default]
    Active,
    Finalizing,
    Completed,
    Aborted,
}

fn stage_state_is_terminal(state: ServeStageState) -> bool {
    matches!(state, ServeStageState::Completed | ServeStageState::Aborted)
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct ServeStageTotals {
    commits: usize,
    trees: usize,
    direct_tree_entries: usize,
    resolved_manifest_entries: usize,
    file_changes: usize,
    canonical_metadata_bytes: usize,
    expanded_path_bytes: usize,
    chunk_refs: usize,
    blobs: usize,
    declared_blob_bytes: u64,
}

fn staged_totals_are_empty(totals: &ServeStageTotals) -> bool {
    *totals == ServeStageTotals::default()
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ServeStageSession {
    #[serde(default)]
    window_budget: bool,
    branch: String,
    #[serde(default)]
    branch_identity: String,
    expected_head: Option<String>,
    #[serde(default)]
    force: bool,
    updated_at: i64,
    #[serde(default)]
    state: ServeStageState,
    #[serde(default)]
    completed_target: Option<String>,
    #[serde(default, skip_serializing_if = "staged_totals_are_empty")]
    totals: ServeStageTotals,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    manifest_roots: HashSet<String>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    commits: HashSet<String>,
    /// Tree/blob/chunk receipts written inline by older `oak serve`
    /// versions. Read only to move them into `serve_stage_objects` (see
    /// [`StageObjects`]); never written back.
    #[serde(default, rename = "trees", skip_serializing)]
    legacy_trees: HashSet<String>,
    #[serde(default, rename = "blobs", skip_serializing)]
    legacy_blobs: HashSet<String>,
    #[serde(default, rename = "blob_mappings", skip_serializing)]
    legacy_blob_mappings: HashMap<String, String>,
    #[serde(default, rename = "chunks", skip_serializing)]
    legacy_chunks: HashSet<String>,
}

const STAGE_TREE: u8 = 1;
const STAGE_BLOB: u8 = 2;
const STAGE_CHUNK: u8 = 3;

/// The tree/blob/chunk receipts one staged session owns, kept in the repo's
/// `serve_stage_objects` table so an envelope touches only its own objects
/// instead of rewriting the whole session.
#[derive(Clone, Copy)]
struct StageObjects<'a> {
    repo: &'a SqliteRepository,
    stage_id: &'a str,
}

impl StageObjects<'_> {
    fn has(&self, kind: u8, hash: &str) -> bool {
        // A failed lookup answers "not owned": callers then refuse the object.
        self.repo
            .serve_stage_contains(self.stage_id, kind, hash)
            .unwrap_or_else(|error| {
                eprintln!("oak serve: staged-object lookup failed: {error}");
                false
            })
    }
    fn tree(&self, hash: &str) -> bool {
        self.has(STAGE_TREE, hash)
    }
    fn blob(&self, hash: &str) -> bool {
        self.has(STAGE_BLOB, hash)
    }
    fn blob_mapping(&self, hash: &str) -> Result<Option<String>> {
        Ok(self
            .repo
            .serve_stage_mapping(self.stage_id, STAGE_BLOB, hash)?
            .flatten())
    }
    fn all(&self, kind: u8) -> Result<HashSet<String>> {
        Ok(self
            .repo
            .serve_stage_list(self.stage_id, kind)?
            .into_iter()
            .collect())
    }
}

/// Receipts an envelope adds to its session, written with its objects.
#[derive(Default)]
struct StageDelta {
    trees: Vec<String>,
    blobs: Vec<(String, String)>,
    chunks: Vec<String>,
}

fn store_stage_delta(repo: &SqliteRepository, stage_id: &str, delta: &StageDelta) -> Result<()> {
    repo.serve_stage_insert(
        stage_id,
        STAGE_TREE,
        delta.trees.iter().map(|hash| (hash.as_str(), None)),
    )?;
    repo.serve_stage_insert(
        stage_id,
        STAGE_BLOB,
        delta
            .blobs
            .iter()
            .map(|(hash, mapping)| (hash.as_str(), Some(mapping.as_str()))),
    )?;
    repo.serve_stage_insert(
        stage_id,
        STAGE_CHUNK,
        delta.chunks.iter().map(|hash| (hash.as_str(), None)),
    )
}

/// Move receipts an older `oak serve` stored inline into the table.
fn migrate_legacy_stage_objects(
    repo: &SqliteRepository,
    stage_id: &str,
    session: &mut ServeStageSession,
) -> Result<()> {
    if session.legacy_trees.is_empty()
        && session.legacy_blobs.is_empty()
        && session.legacy_chunks.is_empty()
    {
        return Ok(());
    }
    let delta = StageDelta {
        trees: std::mem::take(&mut session.legacy_trees)
            .into_iter()
            .collect(),
        blobs: std::mem::take(&mut session.legacy_blobs)
            .into_iter()
            .map(|hash| {
                let mapping = session
                    .legacy_blob_mappings
                    .get(&hash)
                    .cloned()
                    .unwrap_or_default();
                (hash, mapping)
            })
            .collect(),
        chunks: std::mem::take(&mut session.legacy_chunks)
            .into_iter()
            .collect(),
    };
    session.legacy_blob_mappings.clear();
    store_stage_delta(repo, stage_id, &delta)
}

fn load_active_stage_sessions(
    repo: &SqliteRepository,
) -> Result<HashMap<String, ServeStageSession>> {
    let raw = repo
        .get_metadata(MetadataKey::StagedPushV1Sessions)?
        .unwrap_or_default();
    let mut sessions: HashMap<String, ServeStageSession> = if raw.trim().is_empty() {
        HashMap::new()
    } else {
        serde_json::from_str(&raw).map_err(|error| {
            OakError::Database(format!("invalid staged session metadata: {error}"))
        })?
    };
    let now = chrono::Utc::now().timestamp();
    // Expiry drops only ownership receipts. Terminal IDs are fenced for the
    // advertised seven-day/256-receipt replay window, not forever. Immutable
    // content-addressed objects are retained: deleting content shared with
    // another session or published commit would be unsafe without references.
    sessions.retain(|_, session| {
        let ttl = if stage_state_is_terminal(session.state) {
            oak_core::protocol::STAGED_COMPLETED_TOMBSTONE_TTL_SECS
        } else {
            STAGED_SESSION_TTL_SECS
        };
        session.updated_at >= now - ttl
    });
    prune_completed_stage_tombstones(&mut sessions);
    prune_stage_objects(repo, &sessions)?;
    for (stage_id, session) in sessions.iter_mut() {
        if !stage_state_is_terminal(session.state) {
            migrate_legacy_stage_objects(repo, stage_id, session)?;
        }
    }
    Ok(sessions)
}

fn prune_completed_stage_tombstones(sessions: &mut HashMap<String, ServeStageSession>) {
    let mut completed: Vec<(String, i64)> = sessions
        .iter()
        .filter(|(_, session)| stage_state_is_terminal(session.state))
        .map(|(stage_id, session)| (stage_id.clone(), session.updated_at))
        .collect();
    completed
        .sort_unstable_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    for (stage_id, _) in completed.into_iter().skip(MAX_COMPLETED_STAGE_TOMBSTONES) {
        sessions.remove(&stage_id);
    }
}

fn compact_completed_stage_session(
    session: &mut ServeStageSession,
    target: String,
    completed_at: i64,
) {
    session.state = ServeStageState::Completed;
    session.completed_target = Some(target);
    session.updated_at = completed_at;
    session.totals = ServeStageTotals::default();
    session.manifest_roots.clear();
    session.commits.clear();
}

fn compact_aborted_stage_session(session: &mut ServeStageSession, aborted_at: i64) {
    session.state = ServeStageState::Aborted;
    session.completed_target = None;
    session.updated_at = aborted_at;
    session.totals = ServeStageTotals::default();
    session.manifest_roots.clear();
    session.commits.clear();
}

fn store_stage_sessions(
    repo: &SqliteRepository,
    sessions: &HashMap<String, ServeStageSession>,
) -> Result<()> {
    let encoded = serde_json::to_string(sessions)
        .map_err(|error| OakError::Database(format!("encode staged sessions: {error}")))?;
    repo.set_metadata(MetadataKey::StagedPushV1Sessions, &encoded)?;
    prune_stage_objects(repo, sessions)
}

/// Receipts belong only to active sessions: drop those of sessions that
/// completed, aborted, or expired, so a reused stage ID never inherits them.
fn prune_stage_objects(
    repo: &SqliteRepository,
    sessions: &HashMap<String, ServeStageSession>,
) -> Result<()> {
    for stage_id in repo.serve_stage_ids()? {
        let active = sessions
            .get(&stage_id)
            .is_some_and(|session| !stage_state_is_terminal(session.state));
        if !active {
            repo.serve_stage_delete(&stage_id)?;
        }
    }
    Ok(())
}

fn validate_stage_operation_totals(
    totals: &ServeStageTotals,
    window_budget: bool,
) -> std::result::Result<(), ServeError> {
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
            "resolved manifest entries",
            totals.resolved_manifest_entries,
            if window_budget {
                oak_core::protocol::STAGED_WINDOW_MAX_RESOLVED_MANIFEST_ENTRIES
            } else {
                oak_core::protocol::STAGED_MAX_RESOLVED_MANIFEST_ENTRIES
            },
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
            "expanded path bytes",
            totals.expanded_path_bytes,
            oak_core::protocol::STAGED_MAX_EXPANDED_PATH_BYTES,
        ),
        (
            "chunk references",
            totals.chunk_refs,
            oak_core::protocol::STAGED_MAX_CHUNK_REFS,
        ),
        (
            "blobs",
            totals.blobs,
            if window_budget {
                oak_core::protocol::STAGED_WINDOW_MAX_BLOBS
            } else {
                oak_core::protocol::STAGED_MAX_BLOBS
            },
        ),
    ];
    if let Some((dimension, actual, limit)) =
        checks.into_iter().find(|(_, actual, limit)| actual > limit)
    {
        return Err(ServeError::bad_request(format!(
            "staged operation {dimension} total {actual} exceeds limit {limit}"
        )));
    }
    if totals.declared_blob_bytes > oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES {
        return Err(ServeError::bad_request(format!(
            "staged operation declared blob bytes total {} exceeds limit {}",
            totals.declared_blob_bytes,
            oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES
        )));
    }
    Ok(())
}

/// Count every placement, including repeated shared subtrees. Bound work
/// before scheduling descendants; a compact DAG must not expand unboundedly.
fn manifest_size_for_stage(
    repo: &SqliteRepository,
    root: &Hash,
    incoming: &HashMap<Hash, Tree>,
    max_entries: usize,
    max_paths: usize,
    window_budget: bool,
) -> Result<(usize, usize)> {
    if *root == Tree::empty_hash() {
        return Ok((0, 0));
    }
    let mut entries = 0usize;
    let mut path_bytes = 0usize;
    let mut visits = 0usize;
    let mut stack = vec![(root.clone(), 0usize)];
    while let Some((hash, prefix_bytes)) = stack.pop() {
        let stored;
        let tree = match incoming.get(&hash) {
            Some(tree) => tree,
            None => {
                stored = repo
                    .get_tree(&hash)?
                    .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))?;
                &stored
            }
        };
        for entry in &tree.entries {
            visits = visits
                .checked_add(1)
                .ok_or_else(|| OakError::InvalidArgument("staged traversal overflow".into()))?;
            // Legacy counts leaves, but path bytes still bound directory-only work.
            if window_budget || entry.kind != oak_core::TreeEntryKind::Tree {
                entries = entries.checked_add(1).ok_or_else(|| {
                    OakError::InvalidArgument("staged entry count overflow".into())
                })?;
            }
            let full_path_bytes = prefix_bytes
                .checked_add(usize::from(prefix_bytes != 0))
                .and_then(|n| n.checked_add(entry.name.len()))
                .ok_or_else(|| OakError::InvalidArgument("staged path length overflow".into()))?;
            path_bytes = path_bytes
                .checked_add(full_path_bytes)
                .ok_or_else(|| OakError::InvalidArgument("staged path budget overflow".into()))?;
            if entries > max_entries
                || path_bytes > max_paths
                || visits > oak_core::protocol::STAGED_MAX_EXPANDED_PATH_BYTES
            {
                return Err(OakError::InvalidArgument(
                    "staged manifest traversal budget exceeded".into(),
                ));
            }
            if entry.kind == oak_core::TreeEntryKind::Tree {
                stack.push((entry.hash.clone(), full_path_bytes));
            }
        }
    }
    Ok((entries, path_bytes))
}

fn updated_stage_session(
    repo: &SqliteRepository,
    req: &StagedPushRequest,
    admitted: &oak_core::protocol::ValidatedStagedClosure,
    existing: Option<&ServeStageSession>,
    window_budget: bool,
) -> std::result::Result<(ServeStageSession, StageDelta), ServeError> {
    let staged = StageObjects {
        repo,
        stage_id: &req.stage_id,
    };
    let mut delta = StageDelta::default();
    let mut new_trees = HashSet::new();
    let mut new_blobs: HashMap<String, String> = HashMap::new();
    let mut new_chunks = HashSet::new();
    let branch_identity = staged_branch_identity(&req.branch)?;
    let mut session = existing.cloned().unwrap_or_else(|| ServeStageSession {
        window_budget,
        branch: req.branch.name.clone(),
        branch_identity,
        expected_head: req.expected_branch_head.clone(),
        force: req.force,
        state: ServeStageState::Active,
        totals: ServeStageTotals {
            canonical_metadata_bytes: oak_core::protocol::staged_branch_metadata_bytes(&req.branch),
            ..ServeStageTotals::default()
        },
        ..ServeStageSession::default()
    });
    let incoming_trees: HashMap<Hash, Tree> = admitted
        .trees
        .iter()
        .map(|tree| (tree.hash.clone(), tree.clone()))
        .collect();
    let mut request_entries = 0usize;
    let mut request_paths = 0usize;
    let mut request_roots = HashSet::new();
    for (wire, commit) in req.commits.iter().zip(&admitted.commits) {
        if session.commits.insert(commit.hash.to_string()) {
            session.totals.commits = session.totals.commits.saturating_add(1);
            session.totals.file_changes = session
                .totals
                .file_changes
                .saturating_add(commit.files.len());
            session.totals.canonical_metadata_bytes = session
                .totals
                .canonical_metadata_bytes
                .saturating_add(oak_core::protocol::staged_commit_metadata_bytes(wire));
        }
        if request_roots.insert(commit.manifest_hash.clone()) {
            let (entries, paths) = manifest_size_for_stage(
                repo,
                &commit.manifest_hash,
                &incoming_trees,
                oak_core::protocol::STAGED_MAX_RESOLVED_MANIFEST_ENTRIES
                    .saturating_sub(request_entries),
                oak_core::protocol::STAGED_MAX_EXPANDED_PATH_BYTES.saturating_sub(request_paths),
                window_budget,
            )?;
            request_entries = request_entries
                .checked_add(entries)
                .ok_or_else(|| ServeError::bad_request("staged request count overflow"))?;
            request_paths = request_paths
                .checked_add(paths)
                .ok_or_else(|| ServeError::bad_request("staged request path overflow"))?;
            if session
                .manifest_roots
                .insert(commit.manifest_hash.to_string())
            {
                session.totals.resolved_manifest_entries = session
                    .totals
                    .resolved_manifest_entries
                    .checked_add(entries)
                    .ok_or_else(|| ServeError::bad_request("staged count overflow"))?;
                session.totals.expanded_path_bytes = session
                    .totals
                    .expanded_path_bytes
                    .checked_add(paths)
                    .ok_or_else(|| ServeError::bad_request("staged path overflow"))?;
            }
        }
    }
    for (wire, tree) in req.trees.iter().zip(&admitted.trees) {
        let hash = tree.hash.to_string();
        if !staged.tree(&hash) && new_trees.insert(hash.clone()) {
            delta.trees.push(hash);
            session.totals.trees = session.totals.trees.saturating_add(1);
            session.totals.direct_tree_entries = session
                .totals
                .direct_tree_entries
                .saturating_add(tree.entries.len());
            session.totals.canonical_metadata_bytes = session
                .totals
                .canonical_metadata_bytes
                .saturating_add(oak_core::protocol::staged_tree_metadata_bytes(wire));
        }
    }
    for (wire, blob) in req.blobs.iter().zip(&admitted.blobs) {
        let hash = blob.blob.hash.to_string();
        let mapping_digest = canonical_blob_mapping_digest(&blob.chunks);
        let reserved = match new_blobs.get(&hash) {
            Some(mapping) => Some(mapping.clone()),
            None if staged.blob(&hash) => Some(staged.blob_mapping(&hash)?.unwrap_or_default()),
            None => None,
        };
        if let Some(existing) = &reserved {
            if existing != &mapping_digest {
                return Err(ServeError::bad_request(format!(
                    "blob {hash} was already reserved with a different canonical chunk mapping"
                )));
            }
        }
        if reserved.is_none() {
            new_blobs.insert(hash.clone(), mapping_digest.clone());
            delta.blobs.push((hash, mapping_digest));
            session.totals.blobs = session.totals.blobs.saturating_add(1);
            session.totals.declared_blob_bytes = session
                .totals
                .declared_blob_bytes
                .saturating_add(blob.blob.size);
            session.totals.chunk_refs = session.totals.chunk_refs.saturating_add(blob.chunks.len());
            session.totals.canonical_metadata_bytes = session
                .totals
                .canonical_metadata_bytes
                .saturating_add(oak_core::protocol::staged_blob_metadata_bytes(wire));
        }
        for chunk in &blob.chunks {
            let hash = chunk.hash.to_string();
            if new_chunks.insert(hash.clone()) && !staged.has(STAGE_CHUNK, &hash) {
                delta.chunks.push(hash);
            }
        }
    }
    session.updated_at = chrono::Utc::now().timestamp();
    validate_stage_operation_totals(&session.totals, window_budget)?;
    Ok((session, delta))
}

fn canonical_blob_mapping_digest(chunks: &[ChunkInfo]) -> String {
    let wire: Vec<BlobProofChunk> = chunks
        .iter()
        .map(|chunk| BlobProofChunk {
            hash: chunk.hash.to_string(),
            offset: chunk.offset,
            size: chunk.length,
        })
        .collect();
    oak_core::protocol::blob_mapping_digest(&wire)
}

type ServeMappingProofJob = oak_core::ServeMappingProofRecord;

fn serve_mapping_proof_request_digest(
    owner: &str,
    name: &str,
    descriptors: &[BlobProofDescriptor],
    published: &PublishedObjectClosure,
    repo: &SqliteRepository,
) -> std::result::Result<String, ServeError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"oak-serve-mapping-proof-async-v1\0");
    hasher.update(owner.as_bytes());
    hasher.update(b"\0");
    hasher.update(name.as_bytes());
    hasher.update(b"\0");
    hasher.update(
        &serde_json::to_vec(descriptors)
            .map_err(|error| ServeError::bad_request(error.to_string()))?,
    );
    for descriptor in descriptors {
        hasher.update(b"\0base\0");
        if published.blobs.contains(&descriptor.hash) {
            let hash = Hash::from_hex(&descriptor.hash)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
            let mapping = repo.get_blob_chunks(&hash)?.unwrap_or_default();
            hasher.update(canonical_blob_mapping_digest(&mapping).as_bytes());
        } else {
            hasher.update(b"none");
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn mapping_proof_response(job: &ServeMappingProofJob) -> BlobProofResponse {
    if job.status == "complete" {
        BlobProofResponse {
            verified: job.verified.clone(),
            missing: job.missing.clone(),
            proof_token: job.missing.is_empty().then(|| job.token.clone()),
            mapping_proof_job: None,
        }
    } else {
        BlobProofResponse {
            verified: Vec::new(),
            missing: Vec::new(),
            proof_token: None,
            mapping_proof_job: Some(MappingProofJob {
                token: job.token.clone(),
                status: job.status.clone(),
                retry_after_ms: 500,
            }),
        }
    }
}

fn mapping_proof_http_status(
    repo: &SqliteRepository,
    job: &ServeMappingProofJob,
) -> std::result::Result<StatusCode, ServeError> {
    if job.status == "conflict" {
        let code = repo
            .serve_mapping_proof_terminal_code(&job.token)?
            .unwrap_or_else(|| oak_core::protocol::MAPPING_PROOF_GENERATION_CONFLICT.to_string());
        return Err(ServeError::new(StatusCode::CONFLICT, code));
    }
    Ok(if job.status == "complete" {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    })
}

fn persist_mapping_generation_conflict(
    repo: &SqliteRepository,
    token: &str,
    worker_token: &str,
) -> std::result::Result<(), ServeError> {
    if repo.conflict_claimed_serve_mapping_proof(
        token,
        worker_token,
        oak_core::protocol::MAPPING_PROOF_GENERATION_CONFLICT,
        chrono::Utc::now().timestamp(),
    )? {
        Ok(())
    } else {
        Err(ServeError::internal(
            "mapping proof worker lost its claim before recording generation conflict",
        ))
    }
}

fn is_mapping_generation_conflict(error: &OakError) -> bool {
    matches!(
        error,
        OakError::InvalidArgument(message)
            if message == "blob acquired a different immutable mapping identity"
                || message == "blob metadata size changed before mapping activation"
    )
}

fn missing_mapping_proof_content_is_now_valid(
    repo: &SqliteRepository,
    job: &ServeMappingProofJob,
) -> Result<bool> {
    let missing: HashSet<&str> = job.missing.iter().map(String::as_str).collect();
    for (blob_index, descriptor) in job.descriptors.iter().enumerate() {
        if !missing.contains(descriptor.hash.as_str()) {
            continue;
        }
        let expected = Hash::from_hex(&descriptor.hash)?;
        let mut hasher = blake3::Hasher::new();
        let mut present = true;
        let mut bytes_seen = 0u64;
        repo.visit_serve_mapping_proof_chunks(&job.token, blob_index as u32, |_, chunk| {
            let chunk_hash = Hash::from_hex(&chunk.hash)?;
            match repo.get_chunk(&chunk_hash)? {
                Some(bytes)
                    if bytes.len() == chunk.size as usize && hash_bytes(&bytes) == chunk_hash =>
                {
                    bytes_seen = bytes_seen.saturating_add(bytes.len() as u64);
                    hasher.update(&bytes);
                }
                _ => present = false,
            }
            Ok(())
        })?;
        if !present
            || bytes_seen != descriptor.size
            || hasher.finalize().to_hex().as_str() != expected.as_str()
        {
            return Ok(false);
        }
    }
    Ok(!missing.is_empty())
}

fn validate_staged_mapping_proof_tokens(
    _owner: &str,
    _name: &str,
    blobs: &[BlobData],
    published: &PublishedObjectClosure,
    repo: &SqliteRepository,
) -> std::result::Result<(), ServeError> {
    let mut groups: HashMap<&str, Vec<&BlobData>> = HashMap::new();
    for blob in blobs {
        if blob.chunks.is_empty() {
            if blob.mapping_proof_token.is_some() {
                return Err(ServeError::bad_request(
                    "inline staged blob must not carry a mapping proof token",
                ));
            }
            continue;
        }
        let token = blob.mapping_proof_token.as_deref().ok_or_else(|| {
            ServeError::bad_request("chunked staged blob requires async_v1 mapping proof token")
        })?;
        groups.entry(token).or_default().push(blob);
    }
    for (token, blobs) in groups {
        let job = repo
            .load_serve_mapping_proof_header(token)?
            .ok_or_else(|| {
                ServeError::new(
                    StatusCode::CONFLICT,
                    "mapping proof token is unknown or expired",
                )
            })?;
        if job.status != "complete" {
            return Err(ServeError::new(
                StatusCode::CONFLICT,
                "mapping proof token is not terminal",
            ));
        }
        for (index, descriptor) in job.descriptors.iter().enumerate() {
            let current = if published.blobs.contains(&descriptor.hash) {
                let hash = Hash::from_hex(&descriptor.hash)
                    .map_err(|error| ServeError::bad_request(error.to_string()))?;
                Some(canonical_blob_mapping_digest(
                    &repo.get_blob_chunks(&hash)?.unwrap_or_default(),
                ))
            } else {
                None
            };
            let base = job.base_mapping_digests.get(index).cloned().flatten();
            if current != base && current.as_deref() != Some(descriptor.mapping_digest.as_str()) {
                return Err(ServeError::new(
                    StatusCode::CONFLICT,
                    "mapping proof live generation changed after verification",
                ));
            }
        }
        for blob in blobs {
            let descriptor = job
                .descriptors
                .iter()
                .find(|descriptor| descriptor.hash == blob.hash)
                .ok_or_else(|| {
                    ServeError::new(
                        StatusCode::CONFLICT,
                        "mapping proof token does not cover this blob",
                    )
                })?;
            let chunks: Vec<BlobProofChunk> = blob
                .chunks
                .iter()
                .map(|chunk| BlobProofChunk {
                    hash: chunk.hash.clone(),
                    offset: chunk.offset,
                    size: chunk.size,
                })
                .collect();
            if descriptor.size != blob.size
                || descriptor.total_chunks as usize != chunks.len()
                || descriptor.mapping_digest != oak_core::protocol::blob_mapping_digest(&chunks)
                || !job.verified.contains(&blob.hash)
            {
                return Err(ServeError::new(
                    StatusCode::CONFLICT,
                    "mapping proof token does not bind this exact blob mapping",
                ));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Error handling
// ---------------------------------------------------------------------------

/// A handler error that renders as `(status, {"error": ...})` — the same JSON
/// error shape the hosted server uses, so the CLI's existing error parsing
/// works unchanged.
#[derive(Debug)]
struct ServeError {
    status: StatusCode,
    message: String,
    /// Set only on merge conflicts, rendered as hosted's `conflict_paths`.
    conflict_paths: Option<Vec<String>>,
}

impl ServeError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            conflict_paths: None,
        }
    }
    fn conflict(message: impl Into<String>, conflict_paths: Vec<String>) -> Self {
        Self {
            conflict_paths: Some(conflict_paths),
            ..Self::new(StatusCode::CONFLICT, message)
        }
    }
    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
}

impl IntoResponse for ServeError {
    fn into_response(self) -> Response {
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            return (
                self.status,
                [(axum::http::header::RETRY_AFTER, "1")],
                Json(serde_json::json!({"error": self.message, "code": "database_busy"})),
            )
                .into_response();
        }
        if self.status == StatusCode::INSUFFICIENT_STORAGE {
            return (
                self.status,
                Json(serde_json::json!({"error": self.message, "code": "disk_full"})),
            )
                .into_response();
        }
        match self.conflict_paths {
            Some(conflict_paths) => (
                self.status,
                Json(serde_json::json!({
                    "error": self.message,
                    "conflict_paths": conflict_paths,
                })),
            )
                .into_response(),
            None => (
                self.status,
                Json(ErrorResponse {
                    error: self.message,
                }),
            )
                .into_response(),
        }
    }
}

impl From<OakError> for ServeError {
    fn from(e: OakError) -> Self {
        // The repository currently preserves SQLite errors as strings. Match
        // only SQLite's exact contention messages: corruption and arbitrary
        // database failures must not become retryable. The client already
        // retries 503 for bounded, explicitly idempotent object transfers.
        if matches!(&e, OakError::Database(message) if matches!(message.as_str(),
            "database is locked" | "database table is locked" | "database schema is locked"))
        {
            return ServeError::new(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
        }
        if matches!(&e, OakError::DiskFull { .. })
            || matches!(&e, OakError::Io(error) if error.kind() == std::io::ErrorKind::StorageFull)
        {
            return ServeError::new(StatusCode::INSUFFICIENT_STORAGE, e.to_string());
        }
        ServeError::internal(e.to_string())
    }
}

/// Run a synchronous (rusqlite) repository operation off the async runtime.
/// SQLite calls block, so they must not run on a tokio worker thread.
async fn blocking<T>(
    f: impl FnOnce() -> std::result::Result<T, ServeError> + Send + 'static,
) -> std::result::Result<T, ServeError>
where
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => Err(ServeError::internal(format!("blocking task panicked: {e}"))),
    }
}

// ---------------------------------------------------------------------------
// Repo path resolution
// ---------------------------------------------------------------------------

/// Validate a single `{owner}` / `{name}` path segment and reject anything
/// that could escape the data directory (`..`, slashes, etc.).
fn check_segment(seg: &str) -> std::result::Result<(), ServeError> {
    let ok = !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(ServeError::bad_request(format!(
            "invalid repo path segment: {seg:?}"
        )))
    }
}

/// `<root>/<owner>/<name>.oakdb`.
fn repo_db_path(root: &Path, owner: &str, name: &str) -> std::result::Result<PathBuf, ServeError> {
    check_segment(owner)?;
    check_segment(name)?;
    Ok(root.join(owner).join(format!("{name}.oakdb")))
}

/// Identity of a repo file: its path, foreign-key mode, and (on Unix) the
/// inode it resolves to. A deleted or moved repo gets a new identity, so a
/// pooled handle never outlives the file it was opened on.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    path: PathBuf,
    relaxed: bool,
    file: (u64, u64),
}

impl PoolKey {
    fn for_path(path: &Path, relaxed: bool) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(path).ok()?;
            Some(Self {
                path: path.to_path_buf(),
                relaxed,
                file: (meta.dev(), meta.ino()),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (path, relaxed);
            None
        }
    }
}

/// Idle connections kept per repo file, and repo files kept in all.
const POOL_PER_REPO: usize = 8;
const POOL_MAX_REPOS: usize = 256;

/// Process-wide pool of idle repo connections. Reusing them skips the open +
/// migration check per request and, more importantly, keeps a connection
/// open so the last per-request close no longer checkpoints and deletes the
/// WAL every time; SQLite's auto-checkpoint amortizes that instead.
static REPO_POOL: std::sync::LazyLock<std::sync::Mutex<HashMap<PoolKey, Vec<SqliteRepository>>>> =
    std::sync::LazyLock::new(Default::default);

/// A repo connection borrowed from [`REPO_POOL`]; returned on drop when it is
/// idle (no transaction left open).
struct PooledRepo {
    repo: Option<SqliteRepository>,
    key: Option<PoolKey>,
}

impl PooledRepo {
    /// Take the connection out of the pool's care; it closes when dropped.
    fn detach(mut self) -> SqliteRepository {
        self.key = None;
        self.repo.take().expect("pooled repo present until drop")
    }
}

impl std::ops::Deref for PooledRepo {
    type Target = SqliteRepository;
    fn deref(&self) -> &SqliteRepository {
        self.repo.as_ref().expect("pooled repo present until drop")
    }
}

impl Drop for PooledRepo {
    fn drop(&mut self) {
        let (Some(repo), Some(key)) = (self.repo.take(), self.key.take()) else {
            return;
        };
        if !repo.is_idle() || PoolKey::for_path(&key.path, key.relaxed).as_ref() != Some(&key) {
            return;
        }
        let mut pool = REPO_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() >= POOL_MAX_REPOS && !pool.contains_key(&key) {
            pool.clear();
        }
        let idle = pool.entry(key).or_default();
        if idle.len() < POOL_PER_REPO {
            idle.push(repo);
        }
    }
}

fn pooled_open(path: &Path, relaxed: bool) -> std::result::Result<PooledRepo, ServeError> {
    let key = PoolKey::for_path(path, relaxed);
    if let Some(key) = &key {
        let pooled = REPO_POOL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(key)
            .and_then(Vec::pop);
        if let Some(repo) = pooled {
            return Ok(PooledRepo {
                repo: Some(repo),
                key: Some(key.clone()),
            });
        }
    }
    let repo = if relaxed {
        SqliteRepository::open_relaxed(path)
    } else {
        SqliteRepository::open(path)
    }
    .map_err(ServeError::from)?;
    // A file created by this open gets its identity now.
    let key = key.or_else(|| PoolKey::for_path(path, relaxed));
    Ok(PooledRepo {
        repo: Some(repo),
        key,
    })
}

/// Close every pooled connection to `path` (before deleting or moving it).
fn evict_pooled(path: &Path) {
    REPO_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|key, _| key.path != path);
}

/// Open an existing repo, or 404 if its file doesn't exist yet.
fn open_existing(
    root: &Path,
    owner: &str,
    name: &str,
) -> std::result::Result<PooledRepo, ServeError> {
    let path = repo_db_path(root, owner, name)?;
    if !path.exists() {
        return Err(ServeError::not_found(format!(
            "repository '{owner}/{name}' not found"
        )));
    }
    pooled_open(&path, false)
}

/// Open a repo for writing, creating the file + schema if absent. Foreign-key
/// enforcement is off (like the mount cache) so we can ingest server-shaped
/// data — branches whose parent isn't materialized, commits out of topo order —
/// exactly as the CLI's bulk-import path does.
fn open_for_write(
    root: &Path,
    owner: &str,
    name: &str,
) -> std::result::Result<PooledRepo, ServeError> {
    let path = repo_db_path(root, owner, name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ServeError::internal(format!("create repo dir: {e}")))?;
    }
    let repo = pooled_open(&path, true)?;
    // Local merge has always bootstrapped this canonical root. Materialize
    // its metadata on the mutation path so read-only review can prove it.
    // SQLite store_branch is INSERT OR IGNORE: a concurrent existing row,
    // including a closed row or edited description, is never overwritten.
    if repo.get_branch(oak_core::DEFAULT_BRANCH)?.is_none() {
        repo.store_branch(&Branch::new(oak_core::DEFAULT_BRANCH.into(), None, None))?;
    }
    Ok(repo)
}

// ---------------------------------------------------------------------------
// Default-branch resolution + conversions (mirrors the hosted server/CLI)
// ---------------------------------------------------------------------------

/// Resolve the name of the repo's default branch for clone/pull:
///   1. `main` if it has a head (the post-merge norm);
///   2. else the first root branch (no parent) with a head;
///   3. else *any* branch with a head.
///
/// Steps 2–3 keep a repo that has only ever had feature branches pushed to it
/// (nothing merged yet) cloneable: the plain "push here, clone there" flow
/// works before the first `oak merge` bootstraps `main`.
fn default_branch_name(repo: &SqliteRepository) -> Result<Option<String>> {
    if repo.get_branch_head("main")?.is_some() {
        return Ok(Some("main".to_string()));
    }
    let branches = repo.list_branches()?;
    for b in &branches {
        if b.parent_branch.is_none() && repo.get_branch_head(&b.name)?.is_some() {
            return Ok(Some(b.name.clone()));
        }
    }
    for b in &branches {
        if repo.get_branch_head(&b.name)?.is_some() {
            return Ok(Some(b.name.clone()));
        }
    }
    Ok(None)
}

fn branch_to_pull(b: &Branch) -> BranchPullData {
    BranchPullData {
        name: b.name.clone(),
        description: b.description.clone(),
        parent_branch: b.parent_branch.clone(),
        status: b.status.to_string(),
        created_at: b.created_at.to_rfc3339(),
        close_reason: b.close_reason.as_ref().map(|r| r.as_str().to_string()),
    }
}

fn commit_to_wire(c: &Commit) -> CommitData {
    CommitData {
        hash: c.hash.to_string(),
        branch_name: c.branch_name.clone(),
        parent_hash: c.parent_hash.as_ref().map(|h| h.to_string()),
        merge_parent_hash: c.merge_parent_hash.as_ref().map(|h| h.to_string()),
        manifest_hash: c.manifest_hash.to_string(),
        author: c.author.clone(),
        message: c.message.clone(),
        timestamp: c.timestamp.to_rfc3339(),
        files: c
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
    }
}

fn parse_ts(s: &str) -> std::result::Result<chrono::DateTime<chrono::Utc>, ServeError> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&chrono::Utc))
        .map_err(|e| ServeError::bad_request(format!("invalid timestamp {s:?}: {e}")))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn capabilities() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "push_protocol": "staged_v1",
        "branch_seed_protocol": "parent_head_cas_v1",
        "staged_session_protocol": "opaque_v1",
        "staged_budget_protocol": oak_core::protocol::STAGED_WINDOW_BUDGET_PROTOCOL,
        "staged_capabilities_ready": true,
        "staged_abort_protocol": oak_core::protocol::STAGED_ABORT_PROTOCOL,
        "mapping_proof_protocol": oak_core::protocol::MAPPING_PROOF_PROTOCOL,
        "chunk_batch_protocol": oak_core::protocol::CHUNK_BATCH_PROTOCOL,
        "known_loss_protocol": oak_core::protocol::KNOWN_LOSS_PROTOCOL,
        "release_protocol": oak_core::protocol::RELEASE_PROTOCOL_V1
    }))
}

const PUBLISHED_COMMIT: u8 = 0;
const PUBLISHED_TREE: u8 = 1;
const PUBLISHED_BLOB: u8 = 2;
const PUBLISHED_CHUNK: u8 = 3;

/// One kind of published object, answered by a primary-key lookup in the
/// repo's `serve_published_objects` table.
#[derive(Clone, Copy)]
struct PublishedSet<'a> {
    repo: &'a SqliteRepository,
    kind: u8,
}

impl PublishedSet<'_> {
    fn contains(&self, hash: &str) -> bool {
        // A failed lookup answers "not published": every caller treats that
        // conservatively (re-validate, re-upload, refuse to serve).
        self.repo
            .serve_published_contains(self.kind, hash)
            .unwrap_or_else(|error| {
                eprintln!("oak serve: published-object lookup failed: {error}");
                false
            })
    }
}

/// Monotonic set of immutable objects that have been made reachable by a
/// branch head. A superset is safe because hashes are immutable.
#[derive(Clone, Copy)]
struct PublishedObjectClosure<'a> {
    commits: PublishedSet<'a>,
    trees: PublishedSet<'a>,
    blobs: PublishedSet<'a>,
    chunks: PublishedSet<'a>,
}

/// Legacy (pre-`serve_published_objects`) cache: one JSON value holding every
/// published hash. Read once to migrate, and again whenever an older `oak
/// serve` binary wrote it after a downgrade.
#[derive(Default, Deserialize)]
struct LegacyPublishedObjectClosure {
    commits: Vec<String>,
    trees: Vec<String>,
    blobs: Vec<String>,
    #[serde(default)]
    chunks: Vec<String>,
}

fn published_object_closure(repo: &SqliteRepository) -> Result<PublishedObjectClosure<'_>> {
    ensure_published_index(repo)?;
    let set = |kind| PublishedSet { repo, kind };
    Ok(PublishedObjectClosure {
        commits: set(PUBLISHED_COMMIT),
        trees: set(PUBLISHED_TREE),
        blobs: set(PUBLISHED_BLOB),
        chunks: set(PUBLISHED_CHUNK),
    })
}

/// Make sure `serve_published_objects` holds the whole published closure:
/// fold in a legacy JSON cache if one exists, otherwise backfill once from
/// branch history. Afterwards this is a single metadata read.
fn ensure_published_index(repo: &SqliteRepository) -> Result<()> {
    let ready = repo
        .get_metadata(MetadataKey::ServePublishedIndex)?
        .is_some();
    let legacy = repo.get_metadata(MetadataKey::ServePublishedClosure)?;
    if ready && legacy.is_none() {
        return Ok(());
    }
    // No transaction of its own (callers may already hold one): every step
    // is an idempotent insert, and the marker is written only after the rows
    // exist, so an interrupted run simply repeats.
    if let Some(encoded) = &legacy {
        let closure: LegacyPublishedObjectClosure =
            serde_json::from_str(encoded).map_err(|error| {
                OakError::Database(format!("invalid published closure cache: {error}"))
            })?;
        record_published_hashes(repo, PUBLISHED_COMMIT, &closure.commits)?;
        record_published_hashes(repo, PUBLISHED_TREE, &closure.trees)?;
        record_published_hashes(repo, PUBLISHED_CHUNK, &closure.chunks)?;
        // Older caches predate chunk tracking; derive chunks from mappings.
        record_published_blobs(repo, &closure.blobs)?;
    } else {
        backfill_published_index(repo)?;
    }
    repo.set_metadata(MetadataKey::ServePublishedIndex, "1")?;
    if legacy.is_some() {
        repo.delete_metadata(MetadataKey::ServePublishedClosure)?;
    }
    Ok(())
}

fn backfill_published_index(repo: &SqliteRepository) -> Result<()> {
    let mut commits = HashSet::new();
    let mut trees = HashSet::new();
    let mut blobs = HashSet::new();
    let mut commit_stack = Vec::new();
    for branch in repo.list_branches()? {
        if let Some(head) = repo.get_branch_head(&branch.name)? {
            commit_stack.push(head);
        }
    }
    let mut tree_stack = Vec::new();
    while let Some(hash) = commit_stack.pop() {
        if !commits.insert(hash.to_string()) {
            continue;
        }
        let commit = repo
            .get_commit(&hash)?
            .ok_or_else(|| OakError::Database(format!("published commit {hash} is missing")))?;
        tree_stack.push(commit.manifest_hash);
        if let Some(parent) = commit.parent_hash {
            commit_stack.push(parent);
        }
        if let Some(merge_parent) = commit.merge_parent_hash {
            commit_stack.push(merge_parent);
        }
    }
    while let Some(hash) = tree_stack.pop() {
        if hash == Tree::empty_hash() || !trees.insert(hash.to_string()) {
            continue;
        }
        let tree = repo
            .get_tree(&hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string()))?;
        for entry in tree.entries {
            match entry.kind {
                oak_core::TreeEntryKind::Tree => tree_stack.push(entry.hash),
                oak_core::TreeEntryKind::Blob => {
                    blobs.insert(entry.hash.to_string());
                }
            }
        }
    }
    let commits: Vec<String> = commits.into_iter().collect();
    let trees: Vec<String> = trees.into_iter().collect();
    let blobs: Vec<String> = blobs.into_iter().collect();
    record_published_hashes(repo, PUBLISHED_COMMIT, &commits)?;
    record_published_hashes(repo, PUBLISHED_TREE, &trees)?;
    record_published_blobs(repo, &blobs)
}

fn record_published_hashes(repo: &SqliteRepository, kind: u8, hashes: &[String]) -> Result<()> {
    repo.serve_published_insert(kind, hashes.iter().map(String::as_str))
}

/// Publish blobs together with the chunks their stored mappings reference.
fn record_published_blobs(repo: &SqliteRepository, blobs: &[String]) -> Result<()> {
    record_published_hashes(repo, PUBLISHED_BLOB, blobs)?;
    let mut chunks = Vec::new();
    for blob in blobs {
        let hash = Hash::from_hex(blob)?;
        if let Some(mapping) = repo.get_blob_chunks(&hash)? {
            chunks.extend(mapping.into_iter().map(|chunk| chunk.hash.to_string()));
        }
    }
    record_published_hashes(repo, PUBLISHED_CHUNK, &chunks)
}

fn record_published_objects(
    repo: &SqliteRepository,
    commits: impl IntoIterator<Item = String>,
    trees: impl IntoIterator<Item = String>,
    blobs: impl IntoIterator<Item = String>,
) -> Result<()> {
    ensure_published_index(repo)?;
    let commits: Vec<String> = commits.into_iter().collect();
    let trees: Vec<String> = trees.into_iter().collect();
    let blobs: Vec<String> = blobs.into_iter().collect();
    record_published_hashes(repo, PUBLISHED_COMMIT, &commits)?;
    record_published_hashes(repo, PUBLISHED_TREE, &trees)?;
    record_published_blobs(repo, &blobs)
}

fn verify_stored_blob(repo: &SqliteRepository, hash: &Hash) -> Result<bool> {
    let Some(size) = repo.get_blob_size(hash)? else {
        return Ok(false);
    };
    let mut chunks = repo.get_blob_chunks(hash)?.unwrap_or_default();
    if chunks.is_empty() {
        return Ok(repo.get_blob(hash)?.is_some_and(|blob| {
            blob.size == size
                && blob.content.len() as u64 == size
                && hash_bytes(&blob.content) == *hash
        }));
    }
    chunks.sort_by_key(|chunk| chunk.offset);
    // One chunk spanning the whole blob is the blob: its content hash is the
    // blob hash, so a single hash proves both.
    if let [chunk] = chunks.as_slice() {
        if chunk.offset == 0 && chunk.length as u64 == size && chunk.hash == *hash {
            return Ok(repo
                .get_chunk(&chunk.hash)?
                .is_some_and(|bytes| bytes.len() as u64 == size && hash_bytes(&bytes) == *hash));
        }
    }
    let mut expected_offset = 0u64;
    let mut hasher = blake3::Hasher::new();
    for chunk in chunks {
        if chunk.offset != expected_offset {
            return Ok(false);
        }
        let Some(bytes) = repo.get_chunk(&chunk.hash)? else {
            return Ok(false);
        };
        if bytes.len() != chunk.length as usize || hash_bytes(&bytes) != chunk.hash {
            return Ok(false);
        }
        expected_offset = expected_offset.saturating_add(chunk.length as u64);
        hasher.update(&bytes);
    }
    Ok(expected_offset == size && hasher.finalize().to_hex().as_str() == hash.as_str())
}

fn store_blob_mapping_immutable(
    repo: &SqliteRepository,
    blob_hash: &Hash,
    chunks: &[ChunkInfo],
) -> std::result::Result<(), ServeError> {
    if let Some(existing) = repo.get_blob_chunks(blob_hash)? {
        let exact_replay = existing.len() == chunks.len()
            && existing.iter().zip(chunks).all(|(left, right)| {
                left.hash == right.hash
                    && left.offset == right.offset
                    && left.length == right.length
            });
        if exact_replay {
            return Ok(());
        }
        return Err(ServeError::bad_request(format!(
            "blob {blob_hash} is already bound to a different canonical chunk mapping"
        )));
    }
    repo.store_blob_chunks(blob_hash, chunks)?;
    Ok(())
}

/// `oak serve`'s stored repo settings ([`MetadataKey::ServeRepoInfo`]).
/// Visibility is a label only: `--token` is the sole access control.
#[derive(Default, Serialize, Deserialize)]
struct ServeRepoInfo {
    #[serde(default)]
    description: Option<String>,
    /// Repos created before settings were stored report public, as they
    /// always did.
    #[serde(default = "default_true")]
    is_public: bool,
}

fn default_true() -> bool {
    true
}

fn load_repo_info(repo: &SqliteRepository) -> Result<ServeRepoInfo> {
    match repo.get_metadata(MetadataKey::ServeRepoInfo)? {
        Some(raw) => serde_json::from_str(&raw)
            .map_err(|error| OakError::Database(format!("invalid repo settings: {error}"))),
        None => Ok(ServeRepoInfo {
            description: None,
            is_public: true,
        }),
    }
}

fn store_repo_info(repo: &SqliteRepository, info: &ServeRepoInfo) -> Result<()> {
    let encoded = serde_json::to_string(info)
        .map_err(|error| OakError::Database(format!("encode repo settings: {error}")))?;
    repo.set_metadata(MetadataKey::ServeRepoInfo, &encoded)
}

/// Owner namespaces that would collide with fixed `/api/...` routes.
fn check_owner_namespace(owner: &str) -> std::result::Result<(), ServeError> {
    check_segment(owner)?;
    if owner == "orgs" {
        return Err(ServeError::bad_request(format!(
            "'{owner}' is reserved and can't be used as an owner"
        )));
    }
    Ok(())
}

/// `POST /api/repos` — create a repo. `organization_slug` is treated as the
/// owner namespace (no org concept); it defaults to `local`. Creating a repo
/// that already exists keeps its stored settings.
async fn create_repo(
    State(state): State<ServeState>,
    Json(req): Json<CreateRepoRequest>,
) -> std::result::Result<Json<RepoResponse>, ServeError> {
    let owner = req
        .organization_slug
        .clone()
        .unwrap_or_else(|| "local".to_string());
    check_owner_namespace(&owner)?;
    let name = req.name.clone();
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        // Opening for write creates the file + schema.
        let repo = open_for_write(&root, &owner, &name)?;
        if repo.get_metadata(MetadataKey::ServeRepoInfo)?.is_none() {
            store_repo_info(
                &repo,
                &ServeRepoInfo {
                    description: req.description.filter(|d| !d.trim().is_empty()),
                    is_public: req.is_public,
                },
            )?;
        }
        Ok(Json(repo_summary(&root, &repo, owner, name)?))
    })
    .await
}

#[derive(Deserialize)]
struct VisibilityRequest {
    is_public: bool,
}

/// `PATCH /api/{owner}/{name}/visibility` — store the repo's visibility label
/// (`oak repo visibility`). `oak serve` enforces no visibility rules.
async fn set_visibility(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<VisibilityRequest>,
) -> std::result::Result<Json<RepoResponse>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        let repo = open_existing(&root, &owner, &name)?;
        let mut info = load_repo_info(&repo)?;
        if info.is_public != req.is_public {
            info.is_public = req.is_public;
            store_repo_info(&repo, &info)?;
        }
        Ok(Json(repo_summary(&root, &repo, owner, name)?))
    })
    .await
}

/// The repo database plus its WAL sidecars, in that order.
fn repo_files(db: &Path) -> [PathBuf; 3] {
    let sidecar = |suffix: &str| {
        let mut path = db.as_os_str().to_owned();
        path.push(suffix);
        PathBuf::from(path)
    };
    [db.to_path_buf(), sidecar("-wal"), sidecar("-shm")]
}

/// Fold the WAL into the main file so the repo is one self-contained file,
/// or refuse (409) while another connection still has it in use.
fn quiesce_repo(root: &Path, owner: &str, name: &str) -> std::result::Result<(), ServeError> {
    // Detached so this handle closes here instead of rejoining the pool.
    let repo = open_existing(root, owner, name)?.detach();
    evict_pooled(&repo_db_path(root, owner, name)?);
    repo.checkpoint_wal_truncate().map_err(|error| {
        ServeError::new(
            StatusCode::CONFLICT,
            format!("repository '{owner}/{name}' is busy; retry shortly ({error})"),
        )
    })
}

/// `DELETE /api/{owner}/{name}` — permanently delete a repo (`oak repo
/// delete`): its database file and WAL sidecars are removed.
async fn delete_repo(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        let db = repo_db_path(&root, &owner, &name)?;
        quiesce_repo(&root, &owner, &name)?;
        for path in repo_files(&db) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ServeError::internal(format!(
                        "delete {}: {error}",
                        path.display()
                    )))
                }
            }
        }
        // Leave no empty owner directory behind (best effort).
        if let Some(dir) = db.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        Ok(Json(serde_json::json!({
            "deleted": true,
            "message": format!("Deleted repository '{owner}/{name}'"),
        })))
    })
    .await
}

#[derive(Deserialize)]
struct TransferRequest {
    #[serde(default)]
    to_organization: Option<String>,
    #[serde(default)]
    to_user: Option<String>,
}

/// `POST /api/{owner}/{name}/transfer` — move a repo to another owner
/// namespace (`oak repo transfer`). Owners are plain directories here, so
/// organizations and users are the same thing; the name is kept.
async fn transfer_repo(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<TransferRequest>,
) -> std::result::Result<Json<RepoResponse>, ServeError> {
    let Some(target) = req.to_organization.or(req.to_user) else {
        return Err(ServeError::bad_request(
            "transfer needs to_organization or to_user",
        ));
    };
    check_owner_namespace(&target)?;
    if target == owner {
        return Err(ServeError::bad_request(format!(
            "'{owner}/{name}' is already owned by '{target}'"
        )));
    }
    let root = state.root.clone();
    // Lock both names in a fixed order so two crossing transfers can't
    // deadlock.
    let (first, second) = if (owner.as_str(), name.as_str()) <= (target.as_str(), name.as_str()) {
        (state.writer(&owner, &name), state.writer(&target, &name))
    } else {
        (state.writer(&target, &name), state.writer(&owner, &name))
    };
    blocking(move || {
        let _first = lock_writer(&first);
        let _second = lock_writer(&second);
        let from = repo_db_path(&root, &owner, &name)?;
        let to = repo_db_path(&root, &target, &name)?;
        quiesce_repo(&root, &owner, &name)?;
        if to.exists() {
            return Err(ServeError::new(
                StatusCode::CONFLICT,
                format!("repository '{target}/{name}' already exists"),
            ));
        }
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|error| ServeError::internal(format!("create owner dir: {error}")))?;
        }
        for (src, dst) in repo_files(&from).into_iter().zip(repo_files(&to)) {
            match std::fs::rename(&src, &dst) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ServeError::internal(format!(
                        "move {}: {error}",
                        src.display()
                    )))
                }
            }
        }
        if let Some(dir) = from.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        let repo = open_existing(&root, &target, &name)?;
        Ok(Json(repo_summary(&root, &repo, target, name)?))
    })
    .await
}

/// Every owner namespace (directory) under the data root.
fn scan_owners(root: &Path) -> std::result::Result<Vec<String>, ServeError> {
    let mut owners: Vec<String> = scan_repos(root)?
        .into_iter()
        .map(|(owner, _)| owner)
        .collect();
    owners.dedup();
    Ok(owners)
}

fn org_item(slug: &str) -> serde_json::Value {
    serde_json::json!({ "slug": slug, "name": slug, "emoji": null, "role": "owner" })
}

/// `GET /api/orgs` — owner namespaces that hold repos, shaped like hosted
/// organizations so the interactive first `oak push` can pick one.
async fn list_orgs(
    State(state): State<ServeState>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let orgs: Vec<_> = scan_owners(&root)?.iter().map(|o| org_item(o)).collect();
        Ok(Json(serde_json::json!({ "organizations": orgs })))
    })
    .await
}

/// `GET /api/orgs/{slug}` — an owner namespace, 404 when it holds no repo.
async fn get_org(
    State(state): State<ServeState>,
    AxPath(slug): AxPath<String>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        check_segment(&slug)?;
        if scan_owners(&root)?.contains(&slug) {
            Ok(Json(org_item(&slug)))
        } else {
            Err(ServeError::not_found(format!(
                "organization '{slug}' not found"
            )))
        }
    })
    .await
}

#[derive(Deserialize)]
struct CreateOrgRequest {
    slug: String,
}

/// `POST /api/orgs` — accept a new owner namespace. Owners exist only as
/// directories of repos, so nothing is stored until the first repo is.
async fn create_org(
    Json(req): Json<CreateOrgRequest>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    check_owner_namespace(&req.slug)?;
    Ok(Json(org_item(&req.slug)))
}

async fn commit_info(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<CommitInfoRequest>,
) -> std::result::Result<Json<CommitInfoResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        if req.hashes.len() > 256 {
            return Err(ServeError::bad_request("commit info exceeds 256-hash cap"));
        }
        let mut commits = Vec::new();
        let mut trees = Vec::new();
        let mut seen_trees = HashSet::new();
        let mut seen_commits = HashSet::new();
        let published = published_object_closure(&repo)?;
        for hash in req.hashes {
            let hash = Hash::from_hex(&hash).map_err(|error| {
                ServeError::bad_request(format!("invalid commit hash: {error}"))
            })?;
            if !seen_commits.insert(hash.clone()) {
                return Err(ServeError::bad_request(
                    "commit info contains duplicate hash",
                ));
            }
            if !published.commits.contains(hash.as_str()) {
                continue;
            }
            let Some(commit) = repo.get_commit(&hash)? else {
                continue;
            };
            if !req.metadata_only {
                let mut fetch = |tree_hash: &Hash| -> Result<Tree> {
                    repo.get_tree(tree_hash)?
                        .ok_or_else(|| OakError::ManifestNotFound(tree_hash.to_string()))
                };
                for tree in collect_tree_objects(&commit.manifest_hash, &mut fetch)? {
                    if seen_trees.insert(tree.hash.to_string()) {
                        trees.push(tree_to_wire(&tree));
                    }
                }
            }
            commits.push(commit_to_wire(&commit));
        }
        Ok(Json(CommitInfoResponse {
            commits,
            trees,
            view: None,
        }))
    })
    .await
}

fn repo_summary(
    root: &Path,
    repo: &SqliteRepository,
    owner: String,
    name: String,
) -> std::result::Result<RepoResponse, ServeError> {
    let head = match default_branch_name(repo)? {
        Some(b) => repo.get_branch_head(&b)?.map(|h| h.to_string()),
        None => None,
    };
    let info = load_repo_info(repo)?;
    Ok(RepoResponse {
        updated_at: repo_updated_at(&repo_db_path(root, &owner, &name)?),
        name,
        description: info.description,
        head,
        is_public: info.is_public,
        owner: Some(owner),
        emoji: None,
    })
}

/// Last write to the repo: the newest mtime of its database and WAL.
fn repo_updated_at(db: &Path) -> Option<String> {
    repo_files(db)
        .iter()
        .filter_map(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok())
        .max()
        .map(|time| chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339())
}

/// Every `(owner, name)` with a repo file under the data root, sorted.
fn scan_repos(root: &Path) -> std::result::Result<Vec<(String, String)>, ServeError> {
    let mut repos = Vec::new();
    let owners = std::fs::read_dir(root)
        .map_err(|error| ServeError::internal(format!("scan Serve data root: {error}")))?;
    for owner_entry in owners.flatten().filter(|entry| entry.path().is_dir()) {
        let owner = owner_entry.file_name().to_string_lossy().to_string();
        if check_segment(&owner).is_err() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(owner_entry.path()) else {
            continue;
        };
        for repo_entry in entries.flatten().filter(|entry| entry.path().is_file()) {
            let filename = repo_entry.file_name().to_string_lossy().to_string();
            if let Some(name) = filename.strip_suffix(".oakdb") {
                if check_segment(name).is_ok() {
                    repos.push((owner.clone(), name.to_string()));
                }
            }
        }
    }
    repos.sort();
    Ok(repos)
}

/// `GET /api/repos` — every repo under the data dir. There are no
/// visibility rules here: anyone the server admits sees everything.
#[derive(Deserialize)]
struct ListReposQuery {
    /// `name` (default) or `updated` (most recently written first).
    #[serde(default)]
    sort: Option<String>,
}

async fn list_repos(
    State(state): State<ServeState>,
    Query(query): Query<ListReposQuery>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let mut repos = Vec::new();
        for (owner, name) in scan_repos(&root)? {
            let repo = open_existing(&root, &owner, &name)?;
            repos.push(repo_summary(&root, &repo, owner, name)?);
        }
        if query.sort.as_deref() == Some("updated") {
            // RFC 3339 UTC timestamps sort lexically.
            repos.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        }
        Ok(Json(serde_json::json!({ "repos": repos })))
    })
    .await
}

/// `GET /api/{owner}/{name}` — repo existence + default-branch head.
async fn get_repo(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
) -> std::result::Result<Json<RepoResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        Ok(Json(repo_summary(&root, &repo, owner, name)?))
    })
    .await
}

/// `GET /api/{owner}/{name}/branches/{branch}` — the branch head plus, for a
/// known branch, the full row hosted's branch detail carries (publication
/// refresh needs every field to certify a description/close). Unknown
/// branch → 404, as on the hosted server.
async fn get_branch(
    State(state): State<ServeState>,
    AxPath((owner, name, branch)): AxPath<(String, String, String)>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let head = repo.get_branch_head(&branch)?.map(|h| h.to_string());
        let Some(row) = repo.get_branch(&branch)? else {
            return Err(ServeError::not_found(format!(
                "branch '{branch}' not found in '{owner}/{name}'"
            )));
        };
        let row = branch_to_pull(&row);
        let mut detail = serde_json::json!({
            "name": row.name,
            "head": head,
            "description": row.description,
            "parent_branch": row.parent_branch,
            "status": row.status,
            "created_at": row.created_at,
        });
        if let Some(reason) = row.close_reason {
            detail["close_reason"] = reason.into();
        }
        Ok(Json(detail))
    })
    .await
}

/// CI-less local serve still proves whether this exact publication passes its
/// (empty) CI gate. This is not a test pass and never describes a historical head.
#[derive(Deserialize)]
struct ExactChecksQuery {
    branch: String,
    commit: String,
}
async fn exact_checks(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Query(query): Query<ExactChecksQuery>,
) -> std::result::Result<Response, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let commit = Hash::from_hex(&query.commit).map_err(|_| ServeError::bad_request("invalid commit pin"))?;
        let row = repo.get_branch(&query.branch)?.ok_or_else(|| ServeError::not_found("branch not found"))?;
        if row.status != BranchStatus::Open || repo.get_branch_head(&query.branch)?.as_ref() != Some(&commit) || repo.get_commit(&commit)?.is_none() {
            return Err(ServeError::bad_request("branch publication no longer matches the requested open head"));
        }
        Ok(Json(serde_json::json!({"schema_version":1,"branch":query.branch,"commit":query.commit,
            "publication_bound":true,"state":"no_runs","gate_passed":true,"reason":"local_server_has_no_ci"})))
    }).await.map(|body| {
        let mut response = body.into_response();
        response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
        response
    })
}

#[derive(Deserialize)]
struct CreateBranchRequest {
    name: String,
    description: Option<String>,
    parent_branch: Option<String>,
    initial_head: Option<String>,
    expected_head: Option<String>,
}

/// Publish an unchanged parent's head without inventing a branch-owned commit.
/// The writer gate and transaction fence parent validation and target creation.
async fn create_branch(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(request): Json<CreateBranchRequest>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        super::branch::validate_branch_name(&request.name)
            .map_err(|error| ServeError::bad_request(error.to_string()))?;
        let repo = open_existing(&root, &owner, &name)?;
        let expected_head = request.expected_head.as_deref().map(|value| {
            if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                return Err(ServeError::bad_request("expected_head must be canonical lowercase 64-hex"));
            }
            Hash::from_hex(value).map_err(|error| ServeError::bad_request(error.to_string()))
        }).transpose()?;
        if expected_head.is_some() && request.initial_head.is_none() {
            return Err(ServeError::bad_request("expected_head requires initial_head"));
        }
        let mut branch = Branch::new(
            request.name.clone(), request.description.clone(), request.parent_branch.clone(),
        );
        let head = match request.initial_head.as_deref() {
            None => {
                validate_pushed_parent(&*repo, &request.name, request.parent_branch.as_deref())?;
                match repo.get_branch(&branch.name)? {
                    Some(existing) if existing.status == BranchStatus::Open
                        && existing.description == branch.description
                        && existing.parent_branch == branch.parent_branch => branch = existing,
                    Some(_) => return Err(ServeError::conflict("target branch already exists with different metadata or is closed", vec![])),
                    None => repo.store_branch(&branch)?,
                }
                repo.get_branch_head(&branch.name)?
            }
            Some(initial_head) => {
                let head = Hash::from_hex(initial_head)
                    .map_err(|error| ServeError::bad_request(error.to_string()))?;
                if head.as_str() != initial_head || initial_head.len() != 64
                    || !initial_head.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(ServeError::bad_request("initial_head must be canonical lowercase 64-hex"));
                }
                let parent = branch.parent_branch.as_deref().filter(|parent| *parent != branch.name)
                    .ok_or_else(|| ServeError::bad_request("initial head publication requires a distinct parent branch"))?;
                if branch.name == oak_core::DEFAULT_BRANCH {
                    return Err(ServeError::bad_request("initial head publication cannot target main; use the ordinary merge gate"));
                }
                let published = published_object_closure(&repo)?;
                if !published.commits.contains(head.as_str()) || repo.get_commit(&head)?.is_none() {
                    return Err(ServeError::bad_request("initial head must already be published in this repository"));
                }
                let txn = super::BulkTxn::begin(&repo)?;
                let existing = repo.get_branch(&branch.name)?;
                let current = repo.get_branch_head(&branch.name)?;
                if let Some(existing) = existing {
                    if existing.status != BranchStatus::Open
                        || existing.parent_branch != branch.parent_branch
                        || existing.description != branch.description
                    {
                        return Err(ServeError::conflict("target branch metadata changed or branch is closed", vec![]));
                    }
                    branch.created_at = existing.created_at;
                }
                if current.as_ref() != Some(&head) {
                    if current != expected_head {
                        return Err(ServeError::conflict("target branch already has a different published head; inspect it before retrying", vec![]));
                    }
                    let parent_row = repo.get_branch(parent)?;
                    if parent_row.is_none_or(|row| row.status != BranchStatus::Open)
                        || repo.get_branch_head(parent)?.as_ref() != Some(&head)
                    {
                        return Err(ServeError::conflict("parent branch is not open at initial_head; refresh and synchronize the parent before publishing", vec![]));
                    }
                    validate_pushed_parent(&*repo, &request.name, request.parent_branch.as_deref())?;
                    let owned = repo.get_commits_for_branch(&branch.name)?.into_iter()
                        .any(|commit| published.commits.contains(commit.hash.as_str()));
                    if owned {
                        return Err(ServeError::conflict("target has branch-owned published work; inherited publication refused", vec![]));
                    }
                    if let Some(old) = expected_head.as_ref() {
                        if !published.commits.contains(old.as_str())
                            || !super::sync::local_history_contains(&*repo, &head, old)?
                        {
                            return Err(ServeError::conflict("target has branch-owned work or is not a published ancestor of the current parent; inherited fast-forward refused", vec![]));
                        }
                    }
                    repo.store_branch(&branch)?;
                    repo.set_branch_head(&branch.name, &head)?;
                }
                txn.commit()?;
                Some(head)
            }
        };
        Ok(Json(serde_json::json!({
            "name": branch.name, "description": branch.description,
            "parent_branch": branch.parent_branch, "status": branch.status.to_string(),
            "created_at": branch.created_at.to_rfc3339(), "head": head.map(|h| h.to_string()),
        })))
    }).await
}

/// `GET /api/{owner}/{name}/branches` — every branch row with its head, the
/// listing `oak branch list --remote`, `oak close --remote`, and remote review
/// read. A real headless main remains visible for initialization review.
async fn list_branches(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let mut rows = Vec::new();
        for branch in repo.list_branches()? {
            let head = repo.get_branch_head(&branch.name)?;
            let pull = branch_to_pull(&branch);
            rows.push(serde_json::json!({
                "name": pull.name,
                "initialization_target": head.is_none() && branch.status == BranchStatus::Open && branch.name == oak_core::DEFAULT_BRANCH && branch.parent_branch.is_none(),
                "head": head.map(|h| h.to_string()),
                "description": pull.description,
                "parent_branch": pull.parent_branch,
                "status": pull.status,
                "created_at": pull.created_at,
                "close_reason": pull.close_reason,
            }));
        }
        Ok(Json(serde_json::json!({ "branches": rows })))
    })
    .await
}

fn load_branch_renames(
    repo: &SqliteRepository,
) -> Result<Vec<oak_core::protocol::BranchRenameData>> {
    match repo.get_metadata(MetadataKey::ServeBranchRenames)? {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw)
            .map_err(|error| OakError::Database(format!("invalid branch rename log: {error}"))),
        _ => Ok(Vec::new()),
    }
}

/// The branch-name rules `oak branch rename` enforces client-side, so a
/// server-side rename can't mint a name that breaks remote paths.
fn validate_new_branch_name(name: &str) -> std::result::Result<(), ServeError> {
    if name.is_empty()
        || name.trim() != name
        || name == oak_core::DEFAULT_BRANCH
        || name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
    {
        return Err(ServeError::bad_request(format!(
            "invalid branch name {name:?}"
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
struct RenameBranchRequest {
    new_name: String,
}

/// `POST /api/{owner}/{name}/branches/{branch}/rename` — rename a branch and
/// log the event so other clones replay it on their next pull.
async fn rename_branch(
    State(state): State<ServeState>,
    AxPath((owner, name, branch)): AxPath<(String, String, String)>,
    Json(req): Json<RenameBranchRequest>,
) -> std::result::Result<Json<oak_core::protocol::BranchRenameData>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        let repo = open_existing(&root, &owner, &name)?;
        if branch == oak_core::DEFAULT_BRANCH {
            return Err(ServeError::bad_request("main cannot be renamed"));
        }
        validate_new_branch_name(&req.new_name)?;
        if repo.get_branch(&branch)?.is_none() {
            return Err(ServeError::not_found(format!(
                "branch '{branch}' not found"
            )));
        }
        if repo.get_branch(&req.new_name)?.is_some()
            || repo.get_branch_head(&req.new_name)?.is_some()
        {
            return Err(ServeError::new(
                StatusCode::CONFLICT,
                format!("branch '{}' already exists", req.new_name),
            ));
        }
        let mut renames = load_branch_renames(&repo)?;
        let event = oak_core::protocol::BranchRenameData {
            id: renames.last().map_or(1, |last| last.id + 1),
            old_name: branch.clone(),
            new_name: req.new_name.clone(),
            renamed_at: chrono::Utc::now().to_rfc3339(),
        };
        // Move the branch row and head only. `SqliteRepository::rename_branch`
        // also relabels the branch's commits, but a commit's branch name is
        // part of its hash, so relabelled commits would no longer verify for
        // anyone who pulls them. `branch_commits_since` finds them instead.
        let row = repo
            .get_branch(&branch)?
            .ok_or_else(|| ServeError::not_found(format!("branch '{branch}' not found")))?;
        let head = repo.get_branch_head(&branch)?;
        let txn = crate::commands::BulkTxn::begin(&repo)?;
        repo.store_branch(&Branch {
            name: req.new_name.clone(),
            ..row
        })?;
        if let Some(head) = &head {
            repo.set_branch_head(&req.new_name, head)?;
        }
        renames.push(oak_core::protocol::BranchRenameData {
            id: event.id,
            old_name: event.old_name.clone(),
            new_name: event.new_name.clone(),
            renamed_at: event.renamed_at.clone(),
        });
        let encoded = serde_json::to_string(&renames)
            .map_err(|error| ServeError::internal(format!("encode rename log: {error}")))?;
        repo.set_metadata(MetadataKey::ServeBranchRenames, &encoded)?;
        txn.commit()?;
        // `delete_branch` opens its own transaction, so it runs after the
        // commit; the new name is already authoritative by then.
        repo.delete_branch(&branch)?;
        Ok(Json(event))
    })
    .await
}

/// `GET /api/whoami`. `oak serve` has no accounts, so the identity is the
/// server itself; reaching this handler at all means the caller passed the
/// token gate (or the server is open on loopback). `oak finish` requires an
/// open server not to answer 401/403 here.
async fn whoami(State(state): State<ServeState>) -> Json<serde_json::Value> {
    let mode = if state.token.is_some() {
        "oak serve (shared token)"
    } else {
        "oak serve (open, loopback only)"
    };
    Json(serde_json::json!({
        "username": "oak-serve",
        "email": "",
        "display_name": mode,
    }))
}

/// `GET /api/{owner}/{name}/ci/runs` — always empty: `oak serve` runs no CI,
/// so `oak ci status` reports no runs and merges are never CI-gated.
async fn list_ci_runs(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
) -> std::result::Result<Json<Vec<serde_json::Value>>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        open_existing(&root, &owner, &name)?;
        Ok(Json(Vec::new()))
    })
    .await
}

// ---------------------------------------------------------------------------
// Content integrity: `oak doctor`, `oak blob info`, and the clone preflight
// ---------------------------------------------------------------------------
//
// A small, honest version of hosted's bounded proof. It walks the requested
// history, checks every commit, tree, blob, and chunk the scope reaches at the
// requested verification level, and hands clone a snapshot token pinning the
// branch roots it proved. Pull refuses (412) a token whose roots have moved,
// so a clone never downloads a snapshot nobody checked.

#[derive(Deserialize, Default)]
struct IntegrityQuery {
    verify: Option<String>,
    depth: Option<u32>,
    blob: Option<String>,
    branch: Option<String>,
    selected_branch: Option<String>,
    expected_head: Option<String>,
    paths: Option<String>,
    max_chunks: Option<usize>,
    max_bytes: Option<u64>,
    proof_profile: Option<String>,
    sparse_materialization_protocol: Option<String>,
    known_loss_protocol: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SelectedBranchEvidence {
    name: String,
    head: String,
    status: String,
}

/// What a snapshot token pins: a fixed-size commitment to the proved root set
/// plus the exact request scope, so pull can refuse a token used for a
/// different selection.
///
/// The token never carries the root list itself. Pull only ever compares the
/// pinned roots with the roots it captures from the repository at pull time
/// (it never traverses from token data), so a digest gives the same guarantee
/// while keeping the token O(1) in the number of branches: a full-clone root
/// set is every distinct branch head ever published, and a list-form token
/// outgrew the request URL after a few hundred branches (fb-621).
///
/// A list-form token from an older `oak serve` (it has `roots` and no
/// `roots_digest`) is never admitted or migrated. Tokens are minted and
/// consumed within one clone, so the only holder of one is a clone that
/// straddled a server upgrade: a well-formed one gets the same 412 "rerun
/// clone preflight" refusal as a moved root set (see
/// [`decode_integrity_snapshot`]), which the client answers by proving the
/// snapshot again. Anything else that does not parse is a 400.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct IntegritySnapshot {
    roots_digest: String,
    root_count: u64,
    head: Option<String>,
    depth: Option<u32>,
    branch: Option<String>,
    paths: Option<String>,
    selected_branch: Option<SelectedBranchEvidence>,
    expected_head: Option<String>,
}

/// Domain separator for [`integrity_roots_digest`].
const INTEGRITY_ROOTS_DIGEST_DOMAIN: &[u8] = b"oak-serve/integrity-snapshot-roots/v1\0";

/// SHA-256 commitment to a captured root set. `roots` must be the sorted,
/// deduplicated list [`capture_integrity_snapshot`] produces. The encoding is
/// unambiguous: a domain prefix, the root count, then every root
/// length-prefixed, so no two different root lists share an input.
fn integrity_roots_digest(roots: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(INTEGRITY_ROOTS_DIGEST_DOMAIN);
    hasher.update((roots.len() as u64).to_le_bytes());
    for root in roots {
        hasher.update((root.len() as u64).to_le_bytes());
        hasher.update(root.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn encode_integrity_snapshot(snapshot: &IntegritySnapshot) -> String {
    let bytes = serde_json::to_vec(snapshot).expect("integrity snapshot serializes");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_integrity_snapshot(token: &str) -> std::result::Result<IntegritySnapshot, ServeError> {
    let invalid = || ServeError::bad_request("invalid integrity snapshot");
    if !token.len().is_multiple_of(2) || token.len() > 64 * 1024 || !token.is_ascii() {
        return Err(invalid());
    }
    let bytes = (0..token.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&token[i..i + 2], 16))
        .collect::<std::result::Result<Vec<u8>, _>>()
        .map_err(|_| invalid())?;
    serde_json::from_slice(&bytes).map_err(|_| {
        // Exactly the previous token shape: stale, not malformed. Refuse it
        // the way a changed root set is refused so the client re-proves.
        if serde_json::from_slice::<ListFormIntegritySnapshot>(&bytes).is_ok() {
            ServeError::new(
                StatusCode::PRECONDITION_FAILED,
                "integrity snapshot was issued by an earlier server version; rerun clone preflight",
            )
        } else {
            invalid()
        }
    })
}

/// The token shape `oak serve` issued before the root list became a digest.
/// Recognized only to tell a stale token from a malformed one; its contents
/// are never used.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct ListFormIntegritySnapshot {
    roots: Vec<String>,
    head: Option<String>,
    depth: Option<u32>,
    branch: Option<String>,
    paths: Option<String>,
    selected_branch: Option<SelectedBranchEvidence>,
    expected_head: Option<String>,
}

struct SnapshotCapture {
    roots: Vec<String>,
    head: Option<Hash>,
    selected: Option<SelectedBranchEvidence>,
}

/// The current root set for a scope: just the history head when shallow,
/// every branch head otherwise.
fn capture_integrity_snapshot(
    repo: &SqliteRepository,
    depth: Option<u32>,
    branch: Option<&str>,
    selected_branch: Option<&str>,
) -> Result<SnapshotCapture> {
    let head_branch = match branch {
        Some(branch) => Some(branch.to_string()),
        None => default_branch_name(repo)?,
    };
    let head = match &head_branch {
        Some(branch) => repo.get_branch_head(branch)?,
        None => None,
    };
    let mut roots = Vec::new();
    let mut selected = None;
    for row in repo.list_branches()? {
        let Some(branch_head) = repo.get_branch_head(&row.name)? else {
            continue;
        };
        if Some(row.name.as_str()) == selected_branch {
            selected = Some(SelectedBranchEvidence {
                name: row.name.clone(),
                head: branch_head.to_string(),
                status: row.status.to_string(),
            });
        }
        if depth.is_none() {
            roots.push(branch_head.to_string());
        }
    }
    if depth.is_some() {
        roots.extend(head.iter().map(Hash::to_string));
    }
    roots.sort();
    roots.dedup();
    Ok(SnapshotCapture {
        roots,
        head,
        selected,
    })
}

fn validate_selected_branch_request(
    selected_branch: Option<&str>,
    expected_head: Option<&str>,
) -> std::result::Result<(), ServeError> {
    if expected_head.is_some() && selected_branch.is_none() {
        return Err(ServeError::bad_request(
            "expected_head requires selected_branch",
        ));
    }
    if selected_branch
        .is_some_and(|branch| branch.is_empty() || branch.chars().any(char::is_control))
    {
        return Err(ServeError::bad_request(
            "selected_branch must be non-empty and contain no control characters",
        ));
    }
    if let Some(expected) = expected_head {
        if expected.len() != 64
            || !expected
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ServeError::bad_request(
                "expected_head must be a full lowercase 64-character Oak commit hash",
            ));
        }
    }
    Ok(())
}

fn validate_selected_branch_evidence(
    selected_branch: Option<&str>,
    expected_head: Option<&str>,
    evidence: Option<&SelectedBranchEvidence>,
) -> std::result::Result<(), ServeError> {
    let Some(requested) = selected_branch else {
        return Ok(());
    };
    let precondition = |message: String| ServeError::new(StatusCode::PRECONDITION_FAILED, message);
    let Some(selected) = evidence else {
        return Err(precondition(format!(
            "selected branch '{requested}' is missing or has no published head"
        )));
    };
    if selected.status != "open" {
        return Err(precondition(format!(
            "selected branch '{requested}' is not open"
        )));
    }
    if expected_head.is_some_and(|expected| expected != selected.head) {
        return Err(precondition(format!(
            "selected branch '{requested}' does not match expected_head"
        )));
    }
    Ok(())
}

/// Running totals and findings for one proof.
#[derive(Default)]
struct IntegrityProof {
    findings: Vec<serde_json::Value>,
    commit_count: usize,
    manifest_count: usize,
    blob_count: usize,
    chunk_count: usize,
    verified_chunk_count: usize,
    verified_byte_count: u64,
    head_affected: bool,
    budget_exhausted: bool,
}

const INTEGRITY_MAX_AFFECTED: usize = 20;

/// `GET /api/{owner}/{name}/integrity/capabilities`
async fn integrity_capabilities(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    headers: axum::http::HeaderMap,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    let presented = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("Bearer "));
    // The token gate already rejected a wrong token, so a presented one was
    // accepted exactly when this server has a token to check it against.
    let accepted = presented && state.token.is_some();
    blocking(move || {
        open_existing(&root, &owner, &name)?;
        Ok(Json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "selected_branch_acquisition": "exact_head_v1",
            "credential_presented": presented,
            "credential_accepted": accepted,
        })))
    })
    .await
}

/// `GET /api/{owner}/{name}/integrity` — prove the requested scope's content.
async fn content_integrity(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Query(query): Query<IntegrityQuery>,
) -> std::result::Result<Json<serde_json::Value>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let verification = query.verify.as_deref().unwrap_or("metadata");
        if !matches!(verification, "metadata" | "existence" | "bytes") {
            return Err(ServeError::bad_request(format!(
                "unsupported verification {verification:?}"
            )));
        }
        let bounded = match query.proof_profile.as_deref() {
            None | Some("unbounded") => false,
            Some("bounded_v1") => true,
            Some(other) => {
                return Err(ServeError::bad_request(format!(
                    "unsupported proof_profile {other:?}"
                )))
            }
        };
        if query.depth == Some(0) {
            return Err(ServeError::bad_request("depth must be greater than zero"));
        }
        validate_selected_branch_request(
            query.selected_branch.as_deref(),
            query.expected_head.as_deref(),
        )?;
        if !bounded && (query.selected_branch.is_some() || query.known_loss_protocol.is_some()) {
            return Err(ServeError::bad_request(
                "selected_branch and known_loss_protocol require proof_profile=bounded_v1",
            ));
        }
        if bounded && query.blob.is_some() {
            return Err(ServeError::bad_request(
                "blob evidence is not available under proof_profile=bounded_v1",
            ));
        }
        if query.sparse_materialization_protocol.is_some() {
            return Err(ServeError::bad_request(
                "oak serve does not offer a sparse materialization protocol",
            ));
        }
        if let Some(protocol) = query.known_loss_protocol.as_deref() {
            if protocol != oak_core::protocol::KNOWN_LOSS_PROTOCOL {
                return Err(ServeError::bad_request(format!(
                    "unsupported known_loss_protocol {protocol:?}"
                )));
            }
        }
        if query.depth.is_some()
            && query.selected_branch.is_some()
            && query.branch.is_some()
            && query.branch != query.selected_branch
        {
            return Err(ServeError::bad_request(
                "shallow history branch must match selected_branch",
            ));
        }
        let requested_blob = query
            .blob
            .as_deref()
            .map(Hash::from_hex)
            .transpose()
            .map_err(|error| ServeError::bad_request(format!("invalid blob hash: {error}")))?;

        let capture = capture_integrity_snapshot(
            &repo,
            query.depth,
            query.branch.as_deref(),
            query.selected_branch.as_deref(),
        )?;
        validate_selected_branch_evidence(
            query.selected_branch.as_deref(),
            query.expected_head.as_deref(),
            capture.selected.as_ref(),
        )?;

        // The commits in scope: the newest `depth` first-parent commits of the
        // history head, or everything reachable from every root.
        let mut scope: Vec<Hash> = Vec::new();
        let mut proof = IntegrityProof::default();
        let mut missing_commits: Vec<Hash> = Vec::new();
        match query.depth {
            Some(depth) => {
                let mut next = capture.head.clone();
                while let Some(hash) = next {
                    if scope.len() >= depth as usize {
                        break;
                    }
                    next = repo
                        .get_commit(&hash)?
                        .and_then(|commit| commit.parent_hash);
                    scope.push(hash);
                }
            }
            None => {
                let mut stack: Vec<Hash> = capture
                    .roots
                    .iter()
                    .map(|root| Hash::from_hex(root))
                    .collect::<Result<_>>()?;
                let mut seen = HashSet::new();
                while let Some(hash) = stack.pop() {
                    if !seen.insert(hash.clone()) {
                        continue;
                    }
                    if let Some(commit) = repo.get_commit(&hash)? {
                        stack.extend(commit.parent_hash);
                        stack.extend(commit.merge_parent_hash);
                    }
                    scope.push(hash);
                }
            }
        }

        // blob hash -> where it appears (bounded).
        let mut blobs: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
        let mut manifests = HashSet::new();
        let mut trees_checked = HashSet::new();
        for hash in &scope {
            let Some(commit) = repo.get_commit(hash)? else {
                missing_commits.push(hash.clone());
                continue;
            };
            proof.commit_count += 1;
            if !manifests.insert(commit.manifest_hash.clone()) {
                continue;
            }
            let mut tree_stack = vec![(commit.manifest_hash.clone(), String::new())];
            while let Some((tree_hash, prefix)) = tree_stack.pop() {
                if tree_hash == Tree::empty_hash() {
                    continue;
                }
                let Some(tree) = repo.get_tree(&tree_hash)? else {
                    if Some(hash) == capture.head.as_ref() {
                        proof.head_affected = true;
                    }
                    proof.findings.push(serde_json::json!({
                        "code": "missing_tree",
                        "commit_hash": hash.to_string(),
                        "tree_hash": tree_hash.to_string(),
                        "recoverability": "repush_from_complete_clone",
                        "detail": format!(
                            "tree {tree_hash} reachable from commit {hash} is not stored"
                        ),
                    }));
                    continue;
                };
                let first_visit = trees_checked.insert(tree_hash.clone());
                for entry in tree.entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        oak_core::TreeEntryKind::Tree => {
                            if first_visit {
                                tree_stack.push((entry.hash, path));
                            }
                        }
                        oak_core::TreeEntryKind::Blob => {
                            let affected = blobs.entry(entry.hash.to_string()).or_default();
                            if affected.len() < INTEGRITY_MAX_AFFECTED {
                                affected.push(serde_json::json!({
                                    "commit": hash.to_string(),
                                    "path": path,
                                }));
                            }
                        }
                    }
                }
            }
        }
        proof.manifest_count = manifests.len();
        for hash in missing_commits {
            if Some(&hash) == capture.head.as_ref() {
                proof.head_affected = true;
            }
            proof.findings.push(serde_json::json!({
                "code": "missing_commit",
                "commit_hash": hash.to_string(),
                "recoverability": "repush_from_complete_clone",
                "detail": format!("commit {hash} is referenced but not stored"),
            }));
        }

        let head_blobs: HashSet<String> = match &capture.head {
            Some(head) => match repo.get_commit(head)? {
                Some(commit) if commit.manifest_hash != Tree::empty_hash() => repo
                    .walk_tree(&commit.manifest_hash)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|entry| entry.blob_hash.to_string())
                    .collect(),
                _ => HashSet::new(),
            },
            None => HashSet::new(),
        };
        let mut chunks_seen = HashSet::new();
        let mut blob_evidence = Vec::new();
        if let Some(requested) = &requested_blob {
            blobs.entry(requested.to_string()).or_default();
        }
        for (blob, affected) in &blobs {
            let blob_hash = Hash::from_hex(blob)?;
            let (evidence, problem) = prove_blob(
                &repo,
                &blob_hash,
                verification,
                &query,
                &mut proof,
                &mut chunks_seen,
            )?;
            proof.blob_count += 1;
            if let Some((code, mut detail)) = problem {
                if head_blobs.contains(blob) {
                    proof.head_affected = true;
                }
                if let Some(path) = affected
                    .first()
                    .and_then(|location| location["path"].as_str())
                {
                    detail = format!("{detail} (at {path})");
                }
                proof.findings.push(serde_json::json!({
                    "code": code,
                    "blob_hash": blob,
                    "affected": affected,
                    "recoverability": finding_recoverability(code),
                    "detail": detail,
                }));
            }
            if requested_blob.as_ref() == Some(&blob_hash) {
                let mut evidence = evidence;
                evidence["affected"] = serde_json::Value::Array(affected.clone());
                blob_evidence.push(evidence);
            }
            if proof.budget_exhausted {
                break;
            }
        }

        let complete = !proof.budget_exhausted;
        let healthy = proof.findings.is_empty() && complete;
        let mut report = serde_json::json!({
            "schema_version": 1,
            "repo": format!("{owner}/{name}"),
            "head": capture.head.as_ref().map(Hash::to_string),
            "status": if healthy { "healthy" } else { "content_incomplete" },
            "healthy": healthy,
            "complete": complete,
            "truncated": !complete,
            "verification": verification,
            "scope": {
                "depth": query.depth,
                "commit_count": proof.commit_count,
                "manifest_count": proof.manifest_count,
                "blob_count": proof.blob_count,
                "chunk_count": proof.chunk_count,
                "verified_chunk_count": proof.verified_chunk_count,
                "verified_byte_count": proof.verified_byte_count,
            },
            "findings": proof.findings,
            "advisories": [],
            "blob_evidence": blob_evidence,
            "head_affected": proof.head_affected,
            "shallow_recovery_available": !healthy && !proof.head_affected && query.depth.is_none(),
            "recommended_next_commands": [],
        });
        if bounded {
            report["proof_profile"] = "bounded_v1".into();
            let snapshot = IntegritySnapshot {
                roots_digest: integrity_roots_digest(&capture.roots),
                root_count: capture.roots.len() as u64,
                head: capture.head.as_ref().map(Hash::to_string),
                depth: query.depth,
                branch: query.branch.clone(),
                paths: query.paths.clone(),
                selected_branch: capture.selected.clone(),
                expected_head: query.expected_head.clone(),
            };
            report["snapshot_token"] = encode_integrity_snapshot(&snapshot).into();
            if let Some(selected) = &capture.selected {
                report["selected_branch"] = serde_json::to_value(selected)
                    .map_err(|error| ServeError::internal(error.to_string()))?;
            }
        }
        if let Some(protocol) = query.known_loss_protocol {
            report["known_loss_protocol"] = protocol.into();
        }
        Ok(Json(report))
    })
    .await
}

/// A proof finding's `(code, detail)`.
type ProofProblem = (&'static str, String);

/// Budget exhaustion is inconclusive; anything else needs the bytes re-sent
/// from a checkout that still has them.
fn finding_recoverability(code: &str) -> &'static str {
    if code == "verification_budget_exhausted" {
        "inconclusive"
    } else {
        "repush_from_complete_clone"
    }
}

/// Evidence for one blob at `verification`, plus the finding (code, detail)
/// when it falls short. Byte verification honors the request's chunk and
/// byte budgets; running out is reported as inconclusive, never as healthy.
fn prove_blob(
    repo: &SqliteRepository,
    hash: &Hash,
    verification: &str,
    query: &IntegrityQuery,
    proof: &mut IntegrityProof,
    chunks_seen: &mut HashSet<Hash>,
) -> std::result::Result<(serde_json::Value, Option<ProofProblem>), ServeError> {
    let chunks = repo.get_blob_chunks(hash)?.unwrap_or_default();
    let inline = chunks.is_empty() && *hash != Blob::empty_hash();
    let size = repo.get_blob_size(hash)?;
    let metadata_present = *hash == Blob::empty_hash() || size.is_some() || !chunks.is_empty();
    let mapping_present = *hash == Blob::empty_hash() || !chunks.is_empty() || size.is_some();
    let mut chunk_evidence = Vec::new();
    let mut problem = None;
    for chunk in &chunks {
        if chunks_seen.insert(chunk.hash.clone()) {
            proof.chunk_count += 1;
        }
        let mut evidence = serde_json::json!({
            "hash": chunk.hash.to_string(),
            "offset": chunk.offset,
            "size": chunk.length,
            "metadata_present": true,
        });
        if verification != "metadata" {
            let present = repo.has_chunk(&chunk.hash)?;
            evidence["object_present"] = present.into();
            if !present && problem.is_none() {
                problem = Some((
                    "missing_chunk",
                    format!("chunk {} of blob {hash} is not stored", chunk.hash),
                ));
            }
        }
        chunk_evidence.push(evidence);
    }
    if !metadata_present {
        problem = Some(("missing_blob", format!("blob {hash} is not stored")));
    } else if verification == "existence" && inline && repo.get_blob(hash)?.is_none() {
        problem = Some(("missing_blob", format!("blob {hash} has no stored bytes")));
    } else if verification == "bytes" && problem.is_none() {
        let bytes = size.unwrap_or(0);
        let over_budget = query
            .max_chunks
            .is_some_and(|max| proof.verified_chunk_count + chunks.len() > max)
            || query
                .max_bytes
                .is_some_and(|max| proof.verified_byte_count.saturating_add(bytes) > max);
        if over_budget {
            proof.budget_exhausted = true;
            problem = Some((
                "verification_budget_exhausted",
                format!("byte verification budget ran out before blob {hash}"),
            ));
        } else {
            let verified = *hash == Blob::empty_hash() || verify_stored_blob(repo, hash)?;
            proof.verified_chunk_count += chunks.len();
            proof.verified_byte_count = proof.verified_byte_count.saturating_add(bytes);
            for evidence in &mut chunk_evidence {
                evidence["hash_verified"] = verified.into();
            }
            if !verified {
                problem = Some((
                    "blob_hash_mismatch",
                    format!("stored bytes for blob {hash} do not hash to {hash}"),
                ));
            }
        }
    }
    Ok((
        serde_json::json!({
            "hash": hash.to_string(),
            "metadata_present": metadata_present,
            "mapping_present": mapping_present,
            "chunks": chunk_evidence,
        }),
        problem,
    ))
}

fn manifest_at(repo: &SqliteRepository, commit: &Hash) -> Result<oak_core::Manifest> {
    let commit = repo
        .get_commit(commit)?
        .ok_or_else(|| OakError::Database(format!("published commit {commit} is missing")))?;
    if commit.manifest_hash == Tree::empty_hash() {
        return Ok(oak_core::Manifest::empty());
    }
    repo.get_manifest(&commit.manifest_hash)?
        .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))
}

/// The squash commit's author: the branch's oldest real author, as hosted
/// picks it. Walks the branch's own first-parent run back to the merge base.
fn squash_author(repo: &SqliteRepository, head: &Hash, base: Option<&Hash>) -> Result<String> {
    let mut author = None;
    let mut next = Some(head.clone());
    while let Some(hash) = next.filter(|hash| Some(hash) != base) {
        let Some(commit) = repo.get_commit(&hash)? else {
            break;
        };
        let name = commit.author.trim();
        if !name.is_empty() && name != "anonymous" {
            author = Some(name.to_string());
        }
        next = commit.parent_hash;
    }
    Ok(author.unwrap_or_else(|| "oak-serve".to_string()))
}

#[derive(Serialize)]
struct ServeMergeResponse {
    message: String,
    commit_hash: String,
    manifest_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_hash: Option<String>,
    merge_parent_hash: String,
    /// Open branches that were stacked on the merged branch and now sit on
    /// its parent (sorted). Always present.
    restacked_branches: Vec<String>,
}

/// Check a pushed branch's `parent_branch` against the stacking rules: the
/// trunk (or none), or an open branch whose parents reach the trunk.
fn validate_pushed_parent(
    repo: &dyn Repository,
    name: &str,
    parent: Option<&str>,
) -> std::result::Result<(), ServeError> {
    oak_core::validate_stack_parent(name, parent, |n| {
        repo.get_branch(n)
            .ok()
            .flatten()
            .map(|b| oak_core::StackNode {
                parent_branch: b.parent_branch,
                open: b.status == BranchStatus::Open,
            })
    })
    .map_err(|e| {
        let hint = match &e {
            oak_core::StackParentError::Missing(p) => {
                format!(" Push '{p}' first (`oak switch {p} && oak push`), then retry.")
            }
            oak_core::StackParentError::Closed(_) => {
                " Run `oak pull` to restack onto its parent.".to_string()
            }
            _ => String::new(),
        };
        ServeError::bad_request(format!("Can't stack branch '{name}': {e}.{hint}"))
    })
}

/// Apply a pushed parent to a branch row that already exists (`store_branch`
/// never overwrites one): a re-push with a different parent restacks it.
fn apply_pushed_parent(
    repo: &dyn Repository,
    name: &str,
    parent: Option<&str>,
) -> std::result::Result<(), ServeError> {
    if let Some(current) = repo.get_branch(name)? {
        if current.parent_branch.as_deref() != parent && parent.is_some() {
            repo.set_branch_parent(name, parent)?;
        }
    }
    Ok(())
}

/// `POST /api/{owner}/{name}/branches/{branch}/merge` — squash-merge a branch
/// onto its parent (`main`) and close it, as `oak merge` expects.
///
/// Mirrors hosted: three-way merge against the commit-graph merge base, a
/// line-level text merge where both sides edited the same UTF-8 file, 409 with
/// `conflict_paths` for anything left over, and a squash commit whose parent is
/// the old `main` head and whose merge parent is the branch head. The branch
/// description is the commit message. A `main` with no head yet is
/// bootstrapped from the branch. A `?force=` query is ignored: it only
/// bypasses the CI gate, and `oak serve` has no CI.
async fn merge_branch(
    State(state): State<ServeState>,
    AxPath((owner, name, branch)): AxPath<(String, String, String)>,
) -> std::result::Result<Json<ServeMergeResponse>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        let repo = open_existing(&root, &owner, &name)?;
        let source = repo
            .get_branch(&branch)?
            .ok_or_else(|| ServeError::not_found(format!("Branch '{branch}' not found")))?;
        if source.status == BranchStatus::Closed {
            return Err(ServeError::bad_request(format!(
                "Branch '{branch}' is already closed"
            )));
        }
        let parent = source.parent_branch.clone().ok_or_else(|| {
            ServeError::bad_request(format!("Branch '{branch}' has no parent to merge into"))
        })?;
        let branch_head = repo.get_branch_head(&branch)?.ok_or_else(|| {
            ServeError::bad_request(format!("Branch '{branch}' has no commits to merge"))
        })?;
        let parent_head = repo.get_branch_head(&parent)?;

        let branch_manifest = manifest_at(&repo, &branch_head)?;
        let parent_manifest = match &parent_head {
            Some(head) => manifest_at(&repo, head)?,
            None => oak_core::Manifest::empty(),
        };
        let base_commit = match &parent_head {
            None => None,
            Some(parent_head) => {
                use crate::commands::merge::{MergeBaseIdentity, MergeBaseUnavailable};
                match crate::commands::merge::resolve_merge_base_identity_from_heads(
                    &*repo,
                    &branch,
                    Some(&branch_head),
                    Some(&parent),
                    &parent,
                    Some(parent_head),
                )? {
                    MergeBaseIdentity::Commit(hash) => Some(hash),
                    // Disjoint histories merge like hosted: against the empty
                    // tree, so anything both sides hold differently conflicts.
                    MergeBaseIdentity::DeclaredRoot
                    | MergeBaseIdentity::Unavailable(
                        MergeBaseUnavailable::NoVerifiedCommonAncestor,
                    ) => None,
                    MergeBaseIdentity::Unavailable(reason) => {
                        return Err(ServeError::internal(
                            reason.to_error(&branch, &parent).to_string(),
                        ))
                    }
                }
            }
        };
        let base_manifest = match &base_commit {
            Some(hash) => manifest_at(&repo, hash)?,
            None => oak_core::Manifest::empty(),
        };

        let outcome =
            oak_core::three_way_merge_manifests(&base_manifest, &branch_manifest, &parent_manifest);
        let mut entries = outcome.clean_entries;
        let mut new_blobs = Vec::new();
        let mut conflict_paths = Vec::new();
        for conflict in outcome.conflicts {
            let (Some(ours), Some(theirs)) = (&conflict.branch_entry, &conflict.parent_entry) else {
                conflict_paths.push(conflict.path);
                continue;
            };
            let text = |hash: &Hash| -> Result<Option<String>> {
                Ok(read_blob_content(&repo, hash)?.and_then(|bytes| String::from_utf8(bytes).ok()))
            };
            let base_text = match base_manifest.get(&conflict.path) {
                Some(entry) => text(&entry.blob_hash)?,
                None => Some(String::new()),
            };
            let sides = (text(&ours.blob_hash)?, text(&theirs.blob_hash)?);
            let merged = match (ours.mode == theirs.mode, base_text, sides) {
                (true, Some(base), (Some(ours_text), Some(theirs_text))) => {
                    match oak_core::three_way_merge_text(&base, &ours_text, &theirs_text) {
                        oak_core::TextMerge::Clean(merged) => Some(merged),
                        oak_core::TextMerge::Conflicted(_) => None,
                    }
                }
                _ => None,
            };
            match merged {
                Some(merged) => {
                    let blob = Blob::new(merged.into_bytes());
                    entries.push(oak_core::ManifestEntry {
                        path: conflict.path,
                        blob_hash: blob.hash.clone(),
                        mode: ours.mode,
                    });
                    new_blobs.push(blob);
                }
                None => conflict_paths.push(conflict.path),
            }
        }
        if !conflict_paths.is_empty() {
            conflict_paths.sort();
            return Err(ServeError::conflict(
                format!(
                    "Merge conflict: {} file(s) have overlapping edits on both branches: {}",
                    conflict_paths.len(),
                    conflict_paths.join(", ")
                ),
                conflict_paths,
            ));
        }

        let built = oak_core::build_tree(&entries).map_err(|error| {
            ServeError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("merged tree is not publishable: {error}"),
            )
        })?;
        if built.root_hash == parent_manifest.hash {
            return Err(ServeError::bad_request(format!(
                "Branch '{branch}' has no changes relative to '{parent}'; close it instead of merging."
            )));
        }
        let merged_manifest = oak_core::Manifest::new(entries);
        let message = source
            .description
            .as_deref()
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .unwrap_or(&branch)
            .to_string();
        let commit = Commit::new(
            parent.clone(),
            parent_head.clone(),
            Some(branch_head.clone()),
            built.root_hash.clone(),
            squash_author(&repo, &branch_head, base_commit.as_ref())?,
            Some(message.clone()),
            parent_manifest.diff(&merged_manifest),
        )?;

        let txn = crate::commands::BulkTxn::begin(&repo)?;
        for blob in &new_blobs {
            repo.store_blob(blob)?;
        }
        for tree in &built.trees {
            repo.store_tree(tree)?;
        }
        repo.store_commit(&commit)?;
        if repo.get_branch(&parent)?.is_none() {
            repo.store_branch(&Branch::new(parent.clone(), None, None))?;
        }
        repo.set_branch_head(&parent, &commit.hash)?;
        repo.update_branch_status(&branch, BranchStatus::Closed)?;
        // Restack: branches stacked on the one that just landed now sit on
        // its parent. Their heads don't move; `oak pull` merges the new
        // parent in.
        let restacked_branches = repo.restack_children(&branch, &parent)?;
        record_published_objects(
            &repo,
            [commit.hash.to_string()],
            built.trees.iter().map(|tree| tree.hash.to_string()),
            new_blobs.iter().map(|blob| blob.hash.to_string()),
        )?;
        txn.commit()?;

        Ok(Json(ServeMergeResponse {
            message,
            commit_hash: commit.hash.to_string(),
            manifest_hash: built.root_hash.to_string(),
            parent_hash: parent_head.map(|hash| hash.to_string()),
            merge_parent_hash: branch_head.to_string(),
            restacked_branches,
        }))
    })
    .await
}

/// How many object writes to batch per bulk-transaction flush during a push,
/// bounding WAL growth on a large import without re-introducing per-object
/// fsyncs. Matches the clone/pull ingest's `BULK_FLUSH_ROWS`.
/// `POST /api/{owner}/{name}/push` — ingest commits/blobs/trees onto a branch.
/// No org/quota/`main`-protection logic — just optimistic-concurrency conflict
/// detection and a store.
async fn push(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<PushRequest>,
) -> std::result::Result<Json<PushResponse>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        let repo = open_existing(&root, &owner, &name)?;

        // Optimistic-concurrency check (skipped on --force). Mirrors the hosted
        // server: a per-branch fast-forward/idempotent check when the push
        // carries branch metadata, else the legacy global-head check.
        //
        // A push with no commits at all is exempt: that's the metadata-only
        // shape `push_branch_metadata` sends for `oak desc` — it upserts the
        // branch row and moves no heads, so there is nothing to CAS against.
        // Running it through the head checks below would reject every
        // description-only sync with a bogus "remote head has changed".
        let metadata_only = req.branch.is_some() && req.commits.is_empty();
        if !metadata_only {
            let branch = req.branch.as_ref().ok_or_else(|| {
                ServeError::bad_request("ordinary object push requires branch metadata")
            })?;
            let audit = StagedPushRequest {
                stage_id: "ordinary_push_validation".to_string(),
                expected_branch_head: req.expected_branch_head.clone(),
                branch: branch.clone(),
                finalize: false,
                force: false,
                target_head: None,
                commits: req.commits.clone(),
                blobs: req.blobs.clone(),
                trees: req.trees.clone(),
            };
            let published = published_object_closure(&repo)?;
            // A published tree's closure was validated when it was admitted
            // (pushes record only fully validated objects; merges publish
            // trees over already-published blobs), so stop the walk there
            // rather than re-hashing every blob of the snapshot per push.
            let admitted = oak_core::protocol::validate_staged_closure_over_admitted(
                &audit,
                |hash| Ok(published.commits.contains(hash.as_str())),
                |hash| {
                    if published.trees.contains(hash.as_str()) {
                        repo.get_tree(hash).map_err(|error| error.to_string())
                    } else {
                        Ok(None)
                    }
                },
                |hash| {
                    if published.blobs.contains(hash.as_str()) {
                        verify_stored_blob(&repo, hash).map_err(|error| error.to_string())
                    } else {
                        Ok(false)
                    }
                },
                |hash| repo.get_chunk(hash).map_err(|error| error.to_string()),
                |hash| published.trees.contains(hash.as_str()),
                |hash| published.blobs.contains(hash.as_str()),
            )
            .map_err(ServeError::bad_request)?;
            if admitted
                .commits
                .iter()
                .any(|commit| commit.branch_name != branch.name)
            {
                return Err(ServeError::bad_request(
                    "ordinary push commits must belong to the target branch",
                ));
            }
            let incoming: HashSet<String> = admitted
                .commits
                .iter()
                .map(|commit| commit.hash.to_string())
                .collect();
            let referenced: HashSet<String> = admitted
                .commits
                .iter()
                .flat_map(|commit| [&commit.parent_hash, &commit.merge_parent_hash])
                .flatten()
                .filter(|hash| incoming.contains(hash.as_str()))
                .map(ToString::to_string)
                .collect();
            let tips: Vec<&Commit> = admitted
                .commits
                .iter()
                .filter(|commit| !referenced.contains(commit.hash.as_str()))
                .collect();
            if !admitted.commits.is_empty() && tips.len() != 1 {
                return Err(ServeError::bad_request(
                    "ordinary push requires exactly one incoming dominating tip",
                ));
            }
            if let Some(tip) = tips.first() {
                let mut reached = HashSet::new();
                let mut stack = vec![tip.hash.clone()];
                while let Some(hash) = stack.pop() {
                    if !incoming.contains(hash.as_str()) || !reached.insert(hash.to_string()) {
                        continue;
                    }
                    let commit = admitted
                        .commits
                        .iter()
                        .find(|commit| commit.hash == hash)
                        .expect("incoming hash indexed above");
                    if let Some(parent) = &commit.parent_hash {
                        stack.push(parent.clone());
                    }
                    if let Some(merge_parent) = &commit.merge_parent_hash {
                        stack.push(merge_parent.clone());
                    }
                }
                if reached != incoming {
                    return Err(ServeError::bad_request(
                        "ordinary push contains commits not reachable from its exposed tip",
                    ));
                }
            }
        }
        if !req.force && !metadata_only {
            let conflicted = if let Some(branch_data) = &req.branch {
                let pushed: HashSet<&str> = req
                    .commits
                    .iter()
                    .filter(|c| c.branch_name == branch_data.name)
                    .map(|c| c.hash.as_str())
                    .collect();
                let chain_starts: Vec<&CommitData> = req
                    .commits
                    .iter()
                    .filter(|c| {
                        c.branch_name == branch_data.name
                            && match &c.parent_hash {
                                None => true,
                                Some(p) => !pushed.contains(p.as_str()),
                            }
                    })
                    .collect();
                if chain_starts.is_empty() {
                    let expected = req.expected_head.as_ref().map(|s| Hash(s.clone()));
                    repo.get_head()? != expected
                } else {
                    let server_head = repo.get_branch_head(&branch_data.name)?;
                    let server_head_str = server_head.as_ref().map(|h| h.0.as_str());
                    let extending = chain_starts
                        .iter()
                        .any(|c| c.parent_hash.as_deref() == server_head_str);
                    let idempotent = req.commits.iter().any(|c| {
                        c.branch_name == branch_data.name
                            && Some(c.hash.as_str()) == server_head_str
                    });
                    !(server_head_str.is_none() || extending || idempotent)
                }
            } else {
                let expected = req.expected_head.as_ref().map(|s| Hash(s.clone()));
                repo.get_head()? != expected
            };

            if conflicted {
                return Ok(Json(PushResponse {
                    success: false,
                    new_head: repo.get_head()?.map(|h| h.to_string()),
                    message: "Conflict: remote head has changed. Pull first.".to_string(),
                    view: None,
                }));
            }
        }

        // Every object write below goes through one relaxed-durability bulk
        // transaction. Outside it, each `store_*` auto-commits, and in WAL mode
        // with `synchronous=FULL` that fsyncs per statement — so a push paid
        // roughly one fsync per commit *plus* one per file/blob/chunk/tree row,
        // which dominated web-import time (~one fsync-bound commit at a time).
        // This mirrors the `oak clone` / `oak pull` ingest. The guard rolls
        // back on drop, so an early `return Err` (e.g. a bad wire object) can't
        // leave a half-applied push behind — previously those committed object
        // by object.
        let bulk = super::BulkTxn::begin(&repo)?;

        // Branch metadata. `store_branch` is insert-if-absent by design
        // (callers all over the CLI rely on it never clobbering an existing
        // row), so for a row that already exists pushed metadata must be
        // applied explicitly. Metadata-only pushes are narrower: `oak desc`
        // must not let a stale open checkout reopen a server-closed branch,
        // while `oak close` still has to close an open one.
        if let Some(bd) = &req.branch {
            let branch = Branch {
                name: bd.name.clone(),
                description: bd.description.clone(),
                parent_branch: bd.parent_branch.clone(),
                status: BranchStatus::from_db_str(&bd.status),
                close_reason: bd
                    .close_reason
                    .as_deref()
                    .map(CloseReason::parse)
                    .transpose()
                    .map_err(|e| ServeError::bad_request(e.to_string()))?,
                created_at: parse_ts(&bd.created_at)?,
            };
            if metadata_only {
                if let Some(current) = repo.get_branch(&bd.name)? {
                    if let Some(desc) = &bd.description {
                        repo.update_branch_description(&bd.name, desc)?;
                    }
                    match (current.status, branch.status) {
                        (BranchStatus::Open, BranchStatus::Closed) => {
                            repo.update_branch_status(&bd.name, BranchStatus::Closed)?;
                            if let Some(reason) = branch.close_reason.clone() {
                                repo.update_branch_close_reason(&bd.name, reason)?;
                            }
                            // Closing a stack's middle restacks the branches
                            // above it onto its own parent.
                            let onto = current
                                .parent_branch
                                .clone()
                                .unwrap_or_else(|| oak_core::DEFAULT_BRANCH.to_string());
                            repo.restack_children(&bd.name, &onto)?;
                        }
                        (BranchStatus::Closed, BranchStatus::Closed) => {
                            if let Some(reason) = branch.close_reason.clone() {
                                repo.update_branch_close_reason(&bd.name, reason)?;
                            }
                        }
                        (BranchStatus::Closed, BranchStatus::Open)
                        | (BranchStatus::Open, BranchStatus::Open) => {}
                    }
                } else {
                    repo.store_branch(&branch)?;
                    if let Some(desc) = &bd.description {
                        repo.update_branch_description(&bd.name, desc)?;
                    }
                    repo.update_branch_status(&bd.name, branch.status)?;
                    if let Some(reason) = branch.close_reason.clone() {
                        repo.update_branch_close_reason(&bd.name, reason)?;
                    }
                }
            } else {
                // Closing a branch whose parent has since closed is fine;
                // only an open branch must sit on a valid stack.
                if branch.status == BranchStatus::Open {
                    validate_pushed_parent(&*repo, &bd.name, bd.parent_branch.as_deref())?;
                }
                apply_pushed_parent(&*repo, &bd.name, bd.parent_branch.as_deref())?;
                repo.store_branch(&branch)?;
                if let Some(desc) = &bd.description {
                    repo.update_branch_description(&bd.name, desc)?;
                }
                repo.update_branch_status(&bd.name, BranchStatus::from_db_str(&bd.status))?;
                if let Some(reason) = branch.close_reason.clone() {
                    repo.update_branch_close_reason(&bd.name, reason)?;
                }
            }
        }

        // Tree objects.
        for td in &req.trees {
            let tree = tree_data_to_core(td).map_err(ServeError::bad_request)?;
            repo.store_tree(&tree)?;
        }

        // Blobs. The client's download path (pull *and* clone) always expects
        // blobs to come back as chunk refs — there is no inline-content wire
        // format on read. So every blob lands as a `blob_chunks` mapping, just
        // like the hosted server:
        //   * inline blobs (bytes on the wire) → one self-chunk keyed by the
        //     blob hash;
        //   * chunked blobs → their chunks were uploaded ahead of this request
        //     via `PUT /chunks/{hash}`; we record the map and reassemble the
        //     `blobs` row (what `has_blob` uses for dedup on the next push).
        for b in &req.blobs {
            // Wire hashes are untrusted: a non-hex "hash" would poison the
            // content-addressed tables (and anything that later embeds the
            // string in a hash preimage), so reject it at the door.
            let blob_hash =
                Hash::from_hex(&b.hash).map_err(|e| ServeError::bad_request(e.to_string()))?;
            if b.chunks.is_empty() {
                let length = u32::try_from(b.size).map_err(|_| {
                    ServeError::bad_request(format!(
                        "inline blob {} too large for single-chunk encoding ({} bytes)",
                        b.hash, b.size
                    ))
                })?;
                // Content is untrusted too: a blob stored under a hash it
                // doesn't match poisons every future pull of this repo.
                if oak_core::hash_bytes(&b.content) != blob_hash {
                    return Err(ServeError::bad_request(format!(
                        "inline blob {} does not hash to its claimed hash",
                        b.hash
                    )));
                }
                repo.store_chunk(&blob_hash, &b.content)?;
                repo.store_blob(&Blob {
                    hash: blob_hash.clone(),
                    content: b.content.clone(),
                    size: b.size,
                })?;
                store_blob_mapping_immutable(
                    &repo,
                    &blob_hash,
                    &[ChunkInfo {
                        hash: blob_hash.clone(),
                        offset: 0,
                        length,
                    }],
                )?;
            } else {
                let mut refs = b.chunks.clone();
                refs.sort_by_key(|c| c.offset);
                let mut chunk_infos: Vec<ChunkInfo> = Vec::with_capacity(refs.len());
                let mut expected_offset = 0u64;
                let mut hasher = blake3::Hasher::new();
                for c in &refs {
                    if c.offset != expected_offset {
                        return Err(ServeError::bad_request(format!(
                            "blob {} has non-contiguous chunk mapping",
                            b.hash
                        )));
                    }
                    let chunk_hash = Hash::from_hex(&c.hash)
                        .map_err(|e| ServeError::bad_request(e.to_string()))?;
                    let content = repo.get_chunk(&chunk_hash)?.ok_or_else(|| {
                        ServeError::bad_request(format!(
                            "chunk {} for blob {} was not uploaded before push",
                            c.hash, b.hash
                        ))
                    })?;
                    if content.len() != c.size as usize || hash_bytes(&content) != chunk_hash {
                        return Err(ServeError::bad_request(format!(
                            "chunk {} for blob {} fails physical verification",
                            c.hash, b.hash
                        )));
                    }
                    hasher.update(&content);
                    expected_offset = expected_offset.saturating_add(c.size as u64);
                    chunk_infos.push(ChunkInfo {
                        hash: chunk_hash,
                        offset: c.offset,
                        length: c.size,
                    });
                }
                if expected_offset != b.size
                    || hasher.finalize().to_hex().as_str() != blob_hash.as_str()
                {
                    return Err(ServeError::bad_request(format!(
                        "blob {} streamed from its chunks does not match its declared size/hash",
                        b.hash
                    )));
                }
                repo.store_blob(&Blob {
                    hash: blob_hash.clone(),
                    content: Vec::new(),
                    size: b.size,
                })?;
                store_blob_mapping_immutable(&repo, &blob_hash, &chunk_infos)?;
            }
        }

        // Commits + branch heads. Commits arrive oldest-first, so the last one
        // seen per branch is that branch's new head.
        let mut heads: HashMap<String, Hash> = HashMap::new();
        for c in &req.commits {
            let commit =
                oak_core::protocol::commit_data_to_core(c).map_err(ServeError::bad_request)?;
            repo.store_commit(&commit)?;
            heads.insert(commit.branch_name.clone(), commit.hash.clone());
        }
        for c in &req.commits {
            let commit =
                oak_core::protocol::commit_data_to_core(c).map_err(ServeError::bad_request)?;
            super::push::admit_commit_file_changes(&repo, &commit)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
        }
        for (branch, head) in &heads {
            repo.set_branch_head(branch, head)?;
        }
        if !heads.is_empty() {
            record_published_objects(
                &repo,
                req.commits.iter().map(|commit| commit.hash.clone()),
                req.trees.iter().map(|tree| tree.hash.clone()),
                req.blobs.iter().map(|blob| blob.hash.clone()),
            )?;
        }

        // Commit the batch and restore full durability before the post-write
        // reads below. On any early return above, the guard's `Drop` rolls back.
        bulk.commit()?;

        let target = req
            .branch
            .as_ref()
            .map(|b| b.name.clone())
            .or_else(|| req.commits.last().map(|c| c.branch_name.clone()));
        let new_head = match target.as_ref().and_then(|t| heads.get(t).cloned()) {
            Some(h) => Some(h),
            None => repo.get_head()?,
        };

        Ok(Json(PushResponse {
            success: true,
            new_head: new_head.map(|h| h.to_string()),
            message: "ok".to_string(),
            view: None,
        }))
    })
    .await
}

/// Versioned, fail-closed publication session. Immutable objects are admitted
/// under one opaque `stage_id`; only its final request may atomically move the
/// exact branch boundary observed by the planner.
async fn staged_push_v1(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<StagedPushRequest>,
) -> std::result::Result<Json<PushResponse>, ServeError> {
    staged_push_with_budget(state, owner, name, req, false).await
}

async fn staged_push_window_v1(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<StagedPushRequest>,
) -> std::result::Result<Json<PushResponse>, ServeError> {
    staged_push_with_budget(state, owner, name, req, true).await
}

async fn staged_push_with_budget(
    state: ServeState,
    owner: String,
    name: String,
    req: StagedPushRequest,
    window_budget: bool,
) -> std::result::Result<Json<PushResponse>, ServeError> {
    let root = state.root.clone();
    let writer = state.writer(&owner, &name);
    blocking(move || {
        let _writer = lock_writer(&writer);
        oak_core::protocol::validate_stage_id(&req.stage_id).map_err(ServeError::bad_request)?;
        let expected = req
            .expected_branch_head
            .as_deref()
            .map(Hash::from_hex)
            .transpose()
            .map_err(|error| ServeError::bad_request(error.to_string()))?;
        // Repository creation is a separate, explicit mutation performed by
        // `/api/repos` only after the client has admitted its whole local
        // operation. A malformed staged request must never materialize a DB.
        let repo = open_existing(&root, &owner, &name)?;
        let mut sessions = load_active_stage_sessions(&repo)?;
        let request_branch_identity = staged_branch_identity(&req.branch)?;
        if let Some(session) = sessions.get(&req.stage_id) {
            if session.window_budget != window_budget
                || session.branch != req.branch.name
                || session.branch_identity != request_branch_identity
                || session.expected_head != req.expected_branch_head
                || session.force != req.force
            {
                return Err(ServeError::bad_request(
                    "stage_id is already bound to a different branch boundary",
                ));
            }
            if session.state == ServeStageState::Completed {
                let exact_replay = req.finalize
                    && req.commits.is_empty()
                    && req.trees.is_empty()
                    && req.blobs.is_empty()
                    && req.target_head == session.completed_target;
                if exact_replay {
                    return Ok(Json(PushResponse {
                        success: true,
                        new_head: session.completed_target.clone(),
                        message: "already finalized".to_string(),
                        view: None,
                    }));
                }
                return Err(ServeError::bad_request(
                    "completed stage_id accepts only an exact finalization replay",
                ));
            }
            if session.state == ServeStageState::Aborted {
                return Err(ServeError::new(
                    StatusCode::CONFLICT,
                    "staged session was aborted and cannot be reused",
                ));
            }
            if session.state == ServeStageState::Finalizing {
                return Err(ServeError::new(
                    StatusCode::CONFLICT,
                    "staged session is finalizing; retry the exact finalizer",
                ));
            }
        } else if sessions
            .values()
            .filter(|session| !stage_state_is_terminal(session.state))
            .count()
            >= oak_core::protocol::STAGED_MAX_ACTIVE_SESSIONS_PER_REPO
        {
            return Err(ServeError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "repository has reached its active staged-session limit",
            ));
        }
        let current = repo.get_branch_head(&req.branch.name)?;
        if current != expected {
            return Ok(Json(PushResponse {
                success: false,
                new_head: current.map(|hash| hash.to_string()),
                message: "Conflict: staged session boundary changed".to_string(),
                view: None,
            }));
        }
        if req.finalize {
            if !req.commits.is_empty() || !req.trees.is_empty() || !req.blobs.is_empty() {
                return Err(ServeError::bad_request(
                    "staged-v1 finalization requires an empty object envelope",
                ));
            }
            let target = req
                .target_head
                .as_deref()
                .ok_or_else(|| ServeError::bad_request("finalization requires target_head"))
                .and_then(|hash| {
                    Hash::from_hex(hash).map_err(|error| ServeError::bad_request(error.to_string()))
                })?;
            let target_commit = repo.get_commit(&target)?.ok_or_else(|| {
                ServeError::bad_request(format!("target head {target} is not staged"))
            })?;
            let session = sessions
                .get(&req.stage_id)
                .cloned()
                .ok_or_else(|| ServeError::bad_request("staged session is missing or expired"))?;
            if target_commit.branch_name != req.branch.name
                || !session.commits.contains(target.as_str())
            {
                return Err(ServeError::bad_request(
                    "target head does not belong to this staged session and branch",
                ));
            }
            let mut reachable = HashSet::new();
            let mut stack = vec![target.clone()];
            let mut reached_boundary = expected.is_none();
            while let Some(hash) = stack.pop() {
                if expected.as_ref() == Some(&hash) {
                    reached_boundary = true;
                    continue;
                }
                if !reachable.insert(hash.to_string()) {
                    continue;
                }
                let commit = repo.get_commit(&hash)?.ok_or_else(|| {
                    ServeError::bad_request(format!("staged target has missing ancestor {hash}"))
                })?;
                if let Some(parent) = commit.parent_hash {
                    stack.push(parent);
                }
                if let Some(merge_parent) = commit.merge_parent_hash {
                    stack.push(merge_parent);
                }
            }
            if (!req.force && !reached_boundary) || !session.commits.is_subset(&reachable) {
                return Err(ServeError::bad_request(
                    "target head does not reach the expected boundary and every session commit",
                ));
            }

            let staged = StageObjects {
                repo: &repo,
                stage_id: &req.stage_id,
            };
            let staged_trees = staged.all(STAGE_TREE)?;
            let staged_blobs = staged.all(STAGE_BLOB)?;
            let staged_chunks = staged.all(STAGE_CHUNK)?;

            // Rebuild and verify the complete session commit closure from
            // durable storage immediately before the CAS. This catches a
            // missing/corrupt tree, blob, or chunk after its earlier stage.
            let mut audit_commits = Vec::with_capacity(session.commits.len());
            for hash in &session.commits {
                let hash = Hash::from_hex(hash)
                    .map_err(|error| ServeError::bad_request(error.to_string()))?;
                let commit = repo.get_commit(&hash)?.ok_or_else(|| {
                    ServeError::bad_request(format!("staged commit {hash} is missing"))
                })?;
                audit_commits.push(commit_to_wire(&commit));
            }
            let published = published_object_closure(&repo)?;
            let audit = StagedPushRequest {
                stage_id: req.stage_id.clone(),
                expected_branch_head: req.expected_branch_head.clone(),
                branch: req.branch.clone(),
                finalize: false,
                force: req.force,
                target_head: None,
                commits: audit_commits,
                blobs: Vec::new(),
                trees: Vec::new(),
            };
            let final_audit = validate_staged_closure_bounded(
                &audit,
                MAX_DIRECT_TREE_ENTRIES,
                |hash| {
                    Ok(session.commits.contains(hash.as_str())
                        || published.commits.contains(hash.as_str()))
                },
                |hash| {
                    if staged_trees.contains(hash.as_str())
                        || published.trees.contains(hash.as_str())
                    {
                        repo.get_tree(hash).map_err(|error| error.to_string())
                    } else {
                        Ok(None)
                    }
                },
                |hash| {
                    if staged_blobs.contains(hash.as_str())
                        || published.blobs.contains(hash.as_str())
                    {
                        verify_stored_blob(&repo, hash).map_err(|error| error.to_string())
                    } else {
                        Ok(false)
                    }
                },
                |hash| repo.get_chunk(hash).map_err(|error| error.to_string()),
            )
            .map_err(ServeError::bad_request)?;
            if final_audit.resolved_tree_entries > MAX_DIRECT_TREE_ENTRIES {
                return Err(ServeError::bad_request(
                    "final staged manifest exceeds admission cap",
                ));
            }

            // Object-only envelopes make bounded staging possible, but they
            // must not become an addressable orphan side channel merely
            // because some unrelated target commits successfully. Prove that
            // every receipt owned by this session is reachable from at least
            // one of its commits before publishing any receipt or branch ref.
            let mut reachable_trees = HashSet::new();
            let mut reachable_blobs = HashSet::new();
            let mut reachable_chunks = HashSet::new();
            let mut tree_stack: Vec<Hash> = final_audit
                .commits
                .iter()
                .map(|commit| commit.manifest_hash.clone())
                .collect();
            while let Some(hash) = tree_stack.pop() {
                if hash == Tree::empty_hash() || !reachable_trees.insert(hash.to_string()) {
                    continue;
                }
                if !staged_trees.contains(hash.as_str()) && !published.trees.contains(hash.as_str())
                {
                    return Err(ServeError::bad_request(format!(
                        "final staged closure references unowned tree {hash}"
                    )));
                }
                let tree = repo.get_tree(&hash)?.ok_or_else(|| {
                    ServeError::bad_request(format!(
                        "final staged closure is missing reachable tree {hash}"
                    ))
                })?;
                for entry in tree.entries {
                    match entry.kind {
                        oak_core::TreeEntryKind::Tree => tree_stack.push(entry.hash),
                        oak_core::TreeEntryKind::Blob => {
                            if reachable_blobs.insert(entry.hash.to_string()) {
                                match repo.get_blob_chunks(&entry.hash)? {
                                    Some(chunks) => reachable_chunks.extend(
                                        chunks.into_iter().map(|chunk| chunk.hash.to_string()),
                                    ),
                                    None if staged_blobs.contains(entry.hash.as_str()) => {
                                        return Err(ServeError::bad_request(format!(
                                            "final staged closure is missing blob mapping {}",
                                            entry.hash
                                        )));
                                    }
                                    None => {}
                                }
                            }
                        }
                    }
                }
            }
            let orphan = staged_trees
                .iter()
                .find(|hash| !reachable_trees.contains(*hash))
                .map(|hash| ("tree", hash))
                .or_else(|| {
                    staged_blobs
                        .iter()
                        .find(|hash| !reachable_blobs.contains(*hash))
                        .map(|hash| ("blob", hash))
                })
                .or_else(|| {
                    staged_chunks
                        .iter()
                        .find(|hash| !reachable_chunks.contains(*hash))
                        .map(|hash| ("chunk", hash))
                });
            if let Some((kind, hash)) = orphan {
                return Err(ServeError::bad_request(format!(
                    "staged session contains unreachable {kind} {hash}"
                )));
            }

            let branch = Branch {
                name: req.branch.name.clone(),
                description: req.branch.description.clone(),
                parent_branch: req.branch.parent_branch.clone(),
                status: BranchStatus::from_db_str(&req.branch.status),
                close_reason: req
                    .branch
                    .close_reason
                    .as_deref()
                    .map(CloseReason::parse)
                    .transpose()
                    .map_err(|error| ServeError::bad_request(error.to_string()))?,
                created_at: parse_ts(&req.branch.created_at)?,
            };
            if branch.status == BranchStatus::Open {
                validate_pushed_parent(&*repo, &branch.name, branch.parent_branch.as_deref())?;
            }
            let bulk = super::BulkTxn::begin(&repo)?;
            let current = repo.get_branch_head(&req.branch.name)?;
            if current != expected {
                return Ok(Json(PushResponse {
                    success: false,
                    new_head: current.map(|hash| hash.to_string()),
                    message: "Conflict: staged session boundary changed".to_string(),
                    view: None,
                }));
            }
            sessions = load_active_stage_sessions(&repo)?;
            if sessions.get(&req.stage_id).map(|entry| &entry.commits) != Some(&session.commits) {
                return Err(ServeError::bad_request(
                    "staged session changed or expired during finalization",
                ));
            }
            sessions
                .get_mut(&req.stage_id)
                .expect("session checked above")
                .state = ServeStageState::Finalizing;
            apply_pushed_parent(&*repo, &branch.name, branch.parent_branch.as_deref())?;
            repo.store_branch(&branch)?;
            if let Some(description) = &branch.description {
                repo.update_branch_description(&branch.name, description)?;
            }
            repo.set_branch_head(&branch.name, &target)?;
            record_published_objects(
                &repo,
                session.commits.iter().cloned(),
                staged_trees.iter().cloned(),
                staged_blobs.iter().cloned(),
            )?;
            let completed = sessions
                .get_mut(&req.stage_id)
                .expect("session retained through finalization");
            // A completed record is only an idempotency tombstone. Retaining
            // the staged closure here makes every future request parse an
            // operation-sized receipt forever and duplicates immutable-store
            // ownership that no longer exists. Exact replay identity remains
            // bound by stage_id + branch_identity + expected boundary + target.
            compact_completed_stage_session(
                completed,
                target.to_string(),
                chrono::Utc::now().timestamp(),
            );
            prune_completed_stage_tombstones(&mut sessions);
            store_stage_sessions(&repo, &sessions)?;
            bulk.commit()?;
            return Ok(Json(PushResponse {
                success: true,
                new_head: Some(target.to_string()),
                message: "ok".to_string(),
                view: None,
            }));
        }

        validate_object_envelope_caps(
            &req.commits,
            &req.trees,
            &req.blobs,
            &req.branch,
            oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS,
        )?;
        let published = published_object_closure(&repo)?;
        validate_staged_mapping_proof_tokens(&owner, &name, &req.blobs, &published, &repo)?;
        let session = sessions.get(&req.stage_id).cloned().unwrap_or_default();
        let staged = StageObjects {
            repo: &repo,
            stage_id: &req.stage_id,
        };
        let admitted = validate_staged_closure_bounded(
            &req,
            MAX_DIRECT_TREE_ENTRIES,
            |hash| {
                Ok(session.commits.contains(hash.as_str())
                    || published.commits.contains(hash.as_str()))
            },
            |hash| {
                if staged.tree(hash.as_str()) || published.trees.contains(hash.as_str()) {
                    repo.get_tree(hash).map_err(|error| error.to_string())
                } else {
                    Ok(None)
                }
            },
            |hash| {
                if staged.blob(hash.as_str()) || published.blobs.contains(hash.as_str()) {
                    verify_stored_blob(&repo, hash).map_err(|error| error.to_string())
                } else {
                    Ok(false)
                }
            },
            |hash| repo.get_chunk(hash).map_err(|error| error.to_string()),
        )
        .map_err(ServeError::bad_request)?;
        if admitted.resolved_tree_entries > MAX_DIRECT_TREE_ENTRIES {
            return Err(ServeError::bad_request(
                "staged-v1 resolved manifest exceeds admission cap",
            ));
        }
        if admitted
            .commits
            .iter()
            .any(|commit| commit.branch_name != req.branch.name)
        {
            return Err(ServeError::bad_request(
                "staged commits must belong to the target branch",
            ));
        }
        let (updated_session, delta) = updated_stage_session(
            &repo,
            &req,
            &admitted,
            sessions.get(&req.stage_id),
            window_budget,
        )?;
        let prior_session = sessions.get(&req.stage_id).cloned();

        let bulk = super::BulkTxn::begin(&repo)?;
        let current = repo.get_branch_head(&req.branch.name)?;
        if current != expected {
            return Ok(Json(PushResponse {
                success: false,
                new_head: current.map(|hash| hash.to_string()),
                message: "Conflict: staged session boundary changed".to_string(),
                view: None,
            }));
        }
        for tree in &admitted.trees {
            repo.store_tree(tree)?;
        }
        for blob in &admitted.blobs {
            if let Some((hash, content)) = &blob.inline_chunk {
                repo.store_chunk(hash, content)?;
            }
            repo.store_blob(&blob.blob)?;
            store_blob_mapping_immutable(&repo, &blob.blob.hash, &blob.chunks)?;
        }
        for commit in &admitted.commits {
            repo.store_commit(commit)?;
        }
        for commit in &admitted.commits {
            super::push::admit_commit_file_changes(&repo, commit)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
        }
        sessions = load_active_stage_sessions(&repo)?;
        if sessions.get(&req.stage_id) != prior_session.as_ref() {
            return Err(ServeError::new(
                StatusCode::CONFLICT,
                "staged session changed concurrently; retry the same request",
            ));
        }
        store_stage_delta(&repo, &req.stage_id, &delta)?;
        sessions.insert(req.stage_id.clone(), updated_session);
        store_stage_sessions(&repo, &sessions)?;
        bulk.commit()?;
        Ok(Json(PushResponse {
            success: true,
            new_head: None,
            message: "staged".to_string(),
            view: None,
        }))
    })
    .await
}

/// Release an unfinished staged session without publishing any of its object
/// receipts. SQLite's write transaction serializes this with finalization: an
/// abort that wins leaves a durable terminal tombstone, while a completed
/// finalization wins atomically and makes abort return 409.
async fn abort_staged_push_v1(
    State(state): State<ServeState>,
    AxPath((owner, name, stage_id)): AxPath<(String, String, String)>,
    Json(req): Json<StagedAbortRequest>,
) -> std::result::Result<Json<StagedAbortResponse>, ServeError> {
    oak_core::protocol::validate_stage_id(&stage_id).map_err(ServeError::bad_request)?;
    req.expected_branch_head
        .as_deref()
        .map(Hash::from_hex)
        .transpose()
        .map_err(|error| ServeError::bad_request(error.to_string()))?;
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let bulk = super::BulkTxn::begin(&repo)?;
        let mut sessions = load_active_stage_sessions(&repo)?;
        let Some(session) = sessions.get_mut(&stage_id) else {
            bulk.commit()?;
            return Ok(Json(StagedAbortResponse {
                aborted: false,
                state: "missing".to_string(),
            }));
        };
        if session.branch != req.branch_name || session.expected_head != req.expected_branch_head {
            return Err(ServeError::bad_request(
                "staged abort does not match the session branch boundary",
            ));
        }
        match session.state {
            ServeStageState::Completed => {
                return Err(ServeError::new(
                    StatusCode::CONFLICT,
                    "completed staged session cannot be aborted",
                ));
            }
            ServeStageState::Aborted => {}
            ServeStageState::Active | ServeStageState::Finalizing => {
                compact_aborted_stage_session(session, chrono::Utc::now().timestamp());
                prune_completed_stage_tombstones(&mut sessions);
                store_stage_sessions(&repo, &sessions)?;
            }
        }
        bulk.commit()?;
        Ok(Json(StagedAbortResponse {
            aborted: true,
            state: oak_core::protocol::STAGED_ABORTED_STATE.to_string(),
        }))
    })
    .await
}

/// The newest `depth` commits reachable from `branch`'s head through
/// `parent_hash` only, returned oldest first so the client writes the head
/// last. Mirrors hosted oakspace `shallow_clone_commits`: the oldest commit's
/// parent may dangle (the shallow boundary), and a branch without a head
/// yields nothing.
/// Every name `branch` has had here, through the rename log (excluding its
/// current name).
fn former_branch_names(repo: &SqliteRepository, branch: &str) -> Result<HashSet<String>> {
    let renames = load_branch_renames(repo)?;
    let mut names = HashSet::from([branch.to_string()]);
    for rename in renames.iter().rev() {
        if names.contains(&rename.new_name) {
            names.insert(rename.old_name.clone());
        }
    }
    names.remove(branch);
    Ok(names)
}

/// The commits on `branch` after `since`, oldest first — what pull ships.
/// For a branch never renamed here that's exactly the commits labelled with
/// its name. A renamed branch also carries the commits it made under former
/// names (their labels can't change: the label is hashed), found by walking
/// back from its head through commits labelled with any of its names.
fn branch_commits_since(
    repo: &SqliteRepository,
    branch: &str,
    since: Option<&Hash>,
) -> Result<Vec<Commit>> {
    let former = former_branch_names(repo, branch)?;
    if former.is_empty() {
        return repo.get_commits_since(branch, since);
    }
    let mut commits = repo.get_commits_for_branch(branch)?;
    let mut seen: HashSet<Hash> = commits.iter().map(|commit| commit.hash.clone()).collect();
    let mut stack: Vec<Hash> = repo.get_branch_head(branch)?.into_iter().collect();
    let mut visited = HashSet::new();
    while let Some(hash) = stack.pop() {
        if !visited.insert(hash.clone()) {
            continue;
        }
        let Some(commit) = repo.get_commit(&hash)? else {
            continue;
        };
        if commit.branch_name != branch && !former.contains(&commit.branch_name) {
            continue;
        }
        stack.extend(commit.parent_hash.clone());
        stack.extend(commit.merge_parent_hash.clone());
        if seen.insert(commit.hash.clone()) {
            commits.push(commit);
        }
    }
    commits.sort_by_key(|commit| commit.timestamp);
    // Same `since` contract as `get_commits_since`: everything after it, or
    // everything when it isn't on this branch.
    if let Some(position) = since.and_then(|since| commits.iter().position(|c| &c.hash == since)) {
        commits.drain(..=position);
    }
    Ok(commits)
}

fn shallow_commits(repo: &SqliteRepository, branch: &str, depth: u32) -> Result<Vec<Commit>> {
    let mut walked = Vec::new();
    let mut current = repo.get_branch_head(branch)?;
    while let Some(hash) = current {
        if walked.len() as u64 >= u64::from(depth) {
            break;
        }
        let Some(commit) = repo.get_commit(&hash)? else {
            break;
        };
        current = commit.parent_hash.clone();
        walked.push(commit);
    }
    walked.reverse();
    Ok(walked)
}

/// Divergence check for `?since=` (the loopback counterpart of hosted
/// oakspace's `pull` 409s). It applies only when the target branch has a head
/// here — without one there is no server-side branch history to hand back,
/// so nothing a client adopts could strand its tip:
/// - a `since` this server never published means the client carries
///   local-only commits → 409 (the client converges and keeps them);
/// - a published `since` no longer on the branch's first-parent chain means
///   the branch was rewritten → 409.
///
/// `force=true` skips both (the client parks its old tip first). Before
/// this, an unknown `since` fell through to `get_commits_since`, which
/// returns the branch's entire history, and clients reset the branch onto it
/// — silently orphaning unpushed commits.
fn pull_since_or_conflict(
    repo: &SqliteRepository,
    published: &PublishedObjectClosure,
    query: &PullQuery,
    target: Option<&str>,
) -> std::result::Result<Option<Hash>, ServeError> {
    const MAX_ANCESTRY_WALK: usize = 100_000;
    let Some(since) = query.since.as_ref().map(|s| Hash(s.clone())) else {
        return Ok(None);
    };
    let Some(start) = target
        .map(|b| repo.get_branch_head(b))
        .transpose()?
        .flatten()
    else {
        return Ok(Some(since));
    };
    if query.force {
        return Ok(if published.commits.contains(since.as_str()) {
            Some(since)
        } else {
            None
        });
    }
    if !published.commits.contains(since.as_str()) {
        return Err(ServeError::new(
            StatusCode::CONFLICT,
            "Conflict detected: local has commits not in remote history. Push your changes first.",
        ));
    }
    let mut current = Some(start);
    let mut steps = 0usize;
    while let Some(hash) = current {
        if hash == since || steps >= MAX_ANCESTRY_WALK {
            // Deep histories stay permissive, like hosted: the client
            // independently refuses to strand a tip the response does not
            // descend from.
            return Ok(Some(since));
        }
        steps += 1;
        current = repo
            .get_commit(&hash)?
            .and_then(|commit| commit.parent_hash);
    }
    Err(ServeError::new(
        StatusCode::CONFLICT,
        "Conflict detected: server history has been rewritten (force-pushed). Use `oak pull --force` to discard local commits and sync.",
    ))
}

/// `GET /api/{owner}/{name}/pull` — return commits (+ reachable trees/blobs and
/// branch heads) on the requested branch since `?since=`. Clone (no
/// `branch_name`) defaults to the repo's default branch. `?depth=N` (N > 0)
/// returns only the newest N first-parent commits instead (shallow clone).
/// Pull parameters beyond the shared [`PullQuery`]: the clone preflight's
/// snapshot pin and its exact selected-branch acquisition.
#[derive(Deserialize, Default)]
struct PullScopeQuery {
    integrity_snapshot: Option<String>,
    selected_branch: Option<String>,
    expected_head: Option<String>,
    paths: Option<String>,
    /// `v1` asks for the tag/release snapshot.
    tags: Option<String>,
}

async fn pull(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Query(query): Query<PullQuery>,
    Query(scope): Query<PullScopeQuery>,
) -> std::result::Result<Json<PullResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;

        validate_selected_branch_request(
            scope.selected_branch.as_deref(),
            scope.expected_head.as_deref(),
        )?;
        if query.depth.is_some()
            && scope.selected_branch.is_some()
            && query.branch_name != scope.selected_branch
        {
            return Err(ServeError::bad_request(
                "shallow history branch must match selected_branch",
            ));
        }
        let snapshot = scope
            .integrity_snapshot
            .as_deref()
            .map(decode_integrity_snapshot)
            .transpose()?;
        if scope.selected_branch.is_some() && snapshot.is_none() {
            return Err(ServeError::new(
                StatusCode::PRECONDITION_FAILED,
                "selected_branch requires an integrity snapshot precondition",
            ));
        }
        if let Some(snapshot) = &snapshot {
            let changed = |message: &str| {
                ServeError::new(
                    StatusCode::PRECONDITION_FAILED,
                    format!("{message}; rerun clone preflight"),
                )
            };
            if snapshot.depth != query.depth
                || snapshot.branch != query.branch_name
                || snapshot.paths != scope.paths
                || snapshot.selected_branch.as_ref().map(|s| &s.name)
                    != scope.selected_branch.as_ref()
                || snapshot.expected_head != scope.expected_head
            {
                return Err(changed(
                    "integrity snapshot scope does not match pull request",
                ));
            }
            let current = capture_integrity_snapshot(
                &repo,
                query.depth,
                query.branch_name.as_deref(),
                scope.selected_branch.as_deref(),
            )?;
            validate_selected_branch_evidence(
                scope.selected_branch.as_deref(),
                scope.expected_head.as_deref(),
                current.selected.as_ref(),
            )?;
            if snapshot.root_count != current.roots.len() as u64
                || snapshot.roots_digest != integrity_roots_digest(&current.roots)
                || snapshot.head != current.head.as_ref().map(Hash::to_string)
                || snapshot.selected_branch != current.selected
            {
                return Err(changed(
                    "repository branch roots changed after integrity preflight",
                ));
            }
        }

        let target = match &query.branch_name {
            Some(b) => Some(b.clone()),
            None => default_branch_name(&repo)?,
        };

        let published = published_object_closure(&repo)?;
        let since = pull_since_or_conflict(&repo, &published, &query, target.as_deref())?;
        // Shallow clone (`oak clone --shallow` sends `depth=1`): mirror hosted
        // `shallow_clone_commits` — the newest `depth` commits on the target
        // branch's first-parent chain, oldest first, ignoring `since`. `0`
        // means "no limit", same as unset.
        let mut commits = match (query.depth.filter(|depth| *depth > 0), &target) {
            (Some(depth), Some(b)) => shallow_commits(&repo, b, depth)?,
            (None, Some(b)) => branch_commits_since(&repo, b, since.as_ref())?,
            (_, None) => Vec::new(),
        };
        // A full clone of a selected branch also needs that branch's own
        // commits, not just the default branch's history.
        if let Some(selected) = scope.selected_branch.as_deref() {
            if query.depth.filter(|depth| *depth > 0).is_none()
                && target.as_deref() != Some(selected)
            {
                let mut have: HashSet<Hash> = commits.iter().map(|c| c.hash.clone()).collect();
                for commit in branch_commits_since(&repo, selected, None)? {
                    if have.insert(commit.hash.clone()) {
                        commits.push(commit);
                    }
                }
                commits.sort_by_key(|commit| commit.timestamp);
            }
        }
        commits.retain(|commit| published.commits.contains(commit.hash.as_str()));

        // Collect every tree object and blob reachable from the returned
        // commits' root trees.
        let mut seen_trees: HashSet<String> = HashSet::new();
        let mut trees = Vec::new();
        let mut seen_blobs: HashSet<String> = HashSet::new();
        let mut blobs = Vec::new();
        let empty = Tree::empty_hash();
        for c in &commits {
            let root_tree = &c.manifest_hash;
            if root_tree == &empty {
                continue;
            }
            let mut fetch = |h: &Hash| {
                repo.get_tree(h)?
                    .ok_or_else(|| OakError::ManifestNotFound(h.to_string()))
            };
            for t in collect_tree_objects(root_tree, &mut fetch)? {
                if seen_trees.insert(t.hash.0.clone()) {
                    trees.push(tree_to_wire(&t));
                }
            }
            for entry in repo.walk_tree(root_tree)? {
                if !seen_blobs.insert(entry.blob_hash.0.clone()) {
                    continue;
                }
                if let Some(blob) = blob_wire_data(&repo, &entry.blob_hash)? {
                    blobs.push(blob);
                }
            }
        }

        let all_branches = repo.list_branches()?;
        let branches: Vec<BranchPullData> = all_branches.iter().map(branch_to_pull).collect();
        let (branch, head) = match &target {
            Some(b) => {
                let bp = all_branches
                    .iter()
                    .find(|x| &x.name == b)
                    .map(branch_to_pull);
                (bp, repo.get_branch_head(b)?.map(|h| h.to_string()))
            }
            None => (None, None),
        };
        let commits_wire: Vec<CommitData> = commits.iter().map(commit_to_wire).collect();
        let renames = load_branch_renames(&repo)?
            .into_iter()
            .filter(|rename| rename.id > query.since_rename_id)
            .collect();

        Ok(Json(PullResponse {
            head,
            branch,
            branches,
            commits: commits_wire,
            blobs,
            trees,
            renames,
            // `oak serve` has no path permissions — nothing is ever withheld.
            restricted_blobs: Vec::new(),
            // Local Serve never operator-adjudicates content loss.
            missing_content: Vec::new(),
            tags: match scope.tags.as_deref() {
                Some(oak_core::protocol::RELEASE_PROTOCOL_V1) => Some(tags::pull_snapshot(&repo)?),
                _ => None,
            },
            view: None,
        }))
    })
    .await
}

/// Wire form of one stored blob, as `pull` and `blobs/info` ship it: chunk
/// refs when the blob is chunked, otherwise its inline bytes. `None` when the
/// blob is not stored here.
fn blob_wire_data(repo: &SqliteRepository, hash: &Hash) -> Result<Option<BlobData>> {
    match repo.get_blob_chunks(hash)? {
        Some(chunks) if !chunks.is_empty() => {
            let size = chunks.iter().map(|c| c.length as u64).sum();
            Ok(Some(BlobData {
                hash: hash.to_string(),
                content: Vec::new(),
                size,
                chunks: chunks
                    .iter()
                    .map(|c| ChunkRefData {
                        hash: c.hash.to_string(),
                        offset: c.offset,
                        size: c.length,
                    })
                    .collect(),
                mapping_proof_token: None,
            }))
        }
        _ => Ok(repo.get_blob(hash)?.map(|blob| BlobData {
            hash: blob.hash.to_string(),
            content: blob.content,
            size: blob.size,
            chunks: Vec::new(),
            mapping_proof_token: None,
        })),
    }
}

/// A stored blob's full bytes, reassembled from its chunks when chunked and
/// verified against its hash either way. `None` when the bytes aren't all here.
fn read_blob_content(repo: &SqliteRepository, hash: &Hash) -> Result<Option<Vec<u8>>> {
    if *hash == Blob::empty_hash() {
        return Ok(Some(Vec::new()));
    }
    let content = match repo.get_blob_chunks(hash)? {
        Some(mut chunks) if !chunks.is_empty() => {
            chunks.sort_by_key(|chunk| chunk.offset);
            let mut content = Vec::new();
            for chunk in chunks {
                let Some(bytes) = repo.get_chunk(&chunk.hash)? else {
                    return Ok(None);
                };
                if chunk.offset != content.len() as u64 {
                    return Ok(None);
                }
                content.extend_from_slice(&bytes);
            }
            content
        }
        _ => match repo.get_blob(hash)? {
            Some(blob) => blob.content,
            None => return Ok(None),
        },
    };
    if hash_bytes(&content) != *hash {
        return Err(OakError::Database(format!(
            "stored bytes for blob {hash} do not match its hash"
        )));
    }
    Ok(Some(content))
}

/// `GET /api/{owner}/{name}/raw/{head}/{*path}` — one file's bytes at a
/// published commit. The CLI's parent sync falls back to this for blobs a
/// merged `main` references that it has never seen.
async fn raw_file(
    State(state): State<ServeState>,
    AxPath((owner, name, head, path)): AxPath<(String, String, String, String)>,
) -> std::result::Result<Response, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let head = Hash::from_hex(&head)
            .map_err(|error| ServeError::bad_request(format!("invalid commit hash: {error}")))?;
        let not_found = || ServeError::not_found(format!("'{path}' not found at {head}"));
        if !published_object_closure(&repo)?
            .commits
            .contains(head.as_str())
        {
            return Err(not_found());
        }
        let commit = repo.get_commit(&head)?.ok_or_else(not_found)?;
        let entry = repo
            .resolve_path_in_tree(&commit.manifest_hash, &path)?
            .filter(|entry| entry.kind == oak_core::TreeEntryKind::Blob)
            .ok_or_else(not_found)?;
        let content = read_blob_content(&repo, &entry.hash)?
            .ok_or_else(|| ServeError::internal(format!("blob {} is incomplete", entry.hash)))?;
        Ok((
            [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
            content,
        )
            .into_response())
    })
    .await
}

/// Upper bound on hashes per `blobs/info` request. Hosted pages its lookups
/// but has no hard cap; clients send one manifest's missing blobs at once,
/// so this admits very wide snapshots while bounding one request's work.
const BLOB_INFO_MAX_HASHES: usize = 250_000;

/// `POST /api/{owner}/{name}/blobs/info` — size + chunk refs (or inline
/// bytes) for requested blobs this repository has PUBLISHED. Same contract
/// as hosted oakspace: unknown or unpublished hashes are omitted (callers
/// diff against the requested set); `oak serve` has no path permissions, so
/// `restricted` is always empty. Lets bounded hydration (re-parent seeds,
/// mounts, remote review) work against loopback serve instead of falling
/// back to a capped whole-branch pull.
async fn blob_info(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<BlobInfoRequest>,
) -> std::result::Result<Json<BlobInfoResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        if req.hashes.len() > BLOB_INFO_MAX_HASHES {
            return Err(ServeError::bad_request("blob info exceeds admission cap"));
        }
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        let mut unique = HashSet::with_capacity(req.hashes.len());
        let mut blobs = Vec::new();
        for value in &req.hashes {
            let hash = Hash::from_hex(value)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
            if !unique.insert(hash.clone()) || !published.blobs.contains(hash.as_str()) {
                continue;
            }
            if let Some(blob) = blob_wire_data(&repo, &hash)? {
                blobs.push(blob);
            }
        }
        Ok(Json(BlobInfoResponse {
            blobs,
            restricted: Vec::new(),
        }))
    })
    .await
}

/// `POST /api/{owner}/{name}/blobs/check` — which of `hashes` the server lacks.
async fn check_blobs(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<BlobCheckRequest>,
) -> std::result::Result<Json<BlobCheckResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        if req.hashes.len() > 10_000 || (req.verify_content && req.hashes.len() > 32) {
            return Err(ServeError::bad_request("blob check exceeds admission cap"));
        }
        let mut unique = HashSet::with_capacity(req.hashes.len());
        for value in &req.hashes {
            let hash = Hash::from_hex(value)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
            if !unique.insert(hash) {
                return Err(ServeError::bad_request(
                    "blob check contains duplicate hash",
                ));
            }
        }
        let mut missing = Vec::new();
        for h in &req.hashes {
            let hash =
                Hash::from_hex(h).map_err(|error| ServeError::bad_request(error.to_string()))?;
            let present = if !published.blobs.contains(hash.as_str()) {
                false
            } else if req.verify_content || req.require_verified_receipts {
                verify_stored_blob(&repo, &hash)?
            } else {
                repo.has_blob(&hash)?
            };
            if !present {
                missing.push(h.clone());
            }
        }
        Ok(Json(BlobCheckResponse {
            missing,
            verified_content: req.verify_content,
            verified_receipts_required: req.require_verified_receipts,
        }))
    })
    .await
}

async fn create_blob_mapping_proof_async_v1(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<BlobProofRequest>,
) -> std::result::Result<(StatusCode, Json<BlobProofResponse>), ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let total_refs = req.blobs.iter().try_fold(0usize, |total, blob| {
            total.checked_add(blob.total_chunks as usize)
        });
        let total_bytes = req
            .blobs
            .iter()
            .fold(0u64, |total, blob| total.saturating_add(blob.size));
        if req.blobs.is_empty()
            || req.blobs.len() > oak_core::protocol::MAPPING_PROOF_MAX_BLOBS
            || total_refs
                .is_none_or(|refs| refs > oak_core::protocol::MAPPING_PROOF_MAX_SET_CHUNK_REFS)
            || total_bytes > oak_core::protocol::MAPPING_PROOF_MAX_SET_BYTES
        {
            return Err(ServeError::bad_request("async-v1 proof set exceeds bounds"));
        }
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        let mut unique_blobs = HashSet::with_capacity(req.blobs.len());
        for descriptor in &req.blobs {
            let blob_hash = Hash::from_hex(&descriptor.hash)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
            Hash::from_hex(&descriptor.mapping_digest)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
            if !unique_blobs.insert(blob_hash.clone())
                || descriptor.total_chunks == 0
                || descriptor.total_chunks as usize
                    > oak_core::protocol::MAPPING_PROOF_MAX_BLOB_CHUNK_REFS
                || descriptor.size > oak_core::protocol::MAPPING_PROOF_MAX_BLOB_BYTES
            {
                return Err(ServeError::bad_request(
                    "async-v1 proof header has duplicate/empty/out-of-range blob",
                ));
            }
        }
        let request_digest =
            serve_mapping_proof_request_digest(&owner, &name, &req.blobs, &published, &repo)?;
        if let Some(mut existing) =
            repo.find_serve_mapping_proof_by_request_digest(&request_digest)?
        {
            let now = chrono::Utc::now().timestamp();
            if existing.status == "complete"
                && !existing.missing.is_empty()
                && missing_mapping_proof_content_is_now_valid(&repo, &existing)?
                && repo.restart_missing_serve_mapping_proof(&existing.token, now)?
            {
                existing = repo
                    .load_serve_mapping_proof_header(&existing.token)?
                    .ok_or_else(|| {
                        OakError::Database("restarted mapping proof disappeared".into())
                    })?;
            } else if existing.status == "uploading" {
                repo.touch_uploading_serve_mapping_proof(&existing.token, now)?;
                existing.updated_at = now;
            }
            let status = mapping_proof_http_status(&repo, &existing)?;
            return Ok((status, Json(mapping_proof_response(&existing))));
        }
        let mut base_mapping_digests = Vec::with_capacity(req.blobs.len());
        for descriptor in &req.blobs {
            let blob_hash = Hash::from_hex(&descriptor.hash)
                .map_err(|error| ServeError::bad_request(error.to_string()))?;
            if let Some(existing) = repo.get_blob_chunks(&blob_hash)? {
                let existing_digest = canonical_blob_mapping_digest(&existing);
                if existing_digest != descriptor.mapping_digest {
                    return Err(ServeError::new(
                        StatusCode::CONFLICT,
                        "blob already has a different immutable mapping identity",
                    ));
                }
            }
            base_mapping_digests.push(if published.blobs.contains(&descriptor.hash) {
                let base = canonical_blob_mapping_digest(
                    &repo.get_blob_chunks(&blob_hash)?.unwrap_or_default(),
                );
                if base != descriptor.mapping_digest {
                    return Err(ServeError::new(
                        StatusCode::CONFLICT,
                        "published blob is bound to a different mapping generation",
                    ));
                }
                Some(base)
            } else {
                None
            });
        }
        let now = chrono::Utc::now().timestamp();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let job = ServeMappingProofJob {
            token: token.clone(),
            request_digest,
            status: "uploading".to_string(),
            worker_token: None,
            lease_expires_at: None,
            created_at: now,
            updated_at: now,
            mappings: vec![BTreeMap::new(); req.blobs.len()],
            descriptors: req.blobs,
            base_mapping_digests,
            verified: Vec::new(),
            missing: Vec::new(),
        };
        let stored_token = repo.create_serve_mapping_proof(&job).map_err(|error| {
            if error.to_string().contains("too many active mapping proofs") {
                ServeError::new(StatusCode::TOO_MANY_REQUESTS, error.to_string())
            } else {
                ServeError::from(error)
            }
        })?;
        if stored_token == token {
            Ok((StatusCode::ACCEPTED, Json(mapping_proof_response(&job))))
        } else {
            let stored = repo
                .load_serve_mapping_proof_header(&stored_token)?
                .ok_or_else(|| OakError::Database("coalesced mapping proof disappeared".into()))?;
            let status = mapping_proof_http_status(&repo, &stored)?;
            Ok((status, Json(mapping_proof_response(&stored))))
        }
    })
    .await
}

async fn upload_blob_mapping_pages(
    State(state): State<ServeState>,
    AxPath((owner, name, token)): AxPath<(String, String, String)>,
    Json(req): Json<BlobProofPagesRequest>,
) -> std::result::Result<Json<BlobProofPagesResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let accepted_chunks = req
            .pages
            .iter()
            .map(|page| page.chunks.len())
            .sum::<usize>();
        if req.pages.is_empty()
            || accepted_chunks == 0
            || accepted_chunks > oak_core::protocol::MAPPING_PROOF_PAGE_CHUNK_REFS
        {
            return Err(ServeError::bad_request("mapping proof page exceeds bounds"));
        }
        let repo = open_existing(&root, &owner, &name)?;
        let job = repo
            .load_serve_mapping_proof_header(&token)?
            .ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "mapping proof not found"))?;
        let terminal = job.status == "complete";
        if !terminal && job.status != "uploading" {
            return Err(ServeError::new(
                StatusCode::CONFLICT,
                "mapping proof is not uploading",
            ));
        }
        for page in &req.pages {
            let blob_index = page.blob_index as usize;
            let descriptor = job.descriptors.get(blob_index).ok_or_else(|| {
                ServeError::bad_request("mapping page blob index is out of range")
            })?;
            let end = page
                .first_chunk_index
                .checked_add(page.chunks.len() as u32)
                .ok_or_else(|| ServeError::bad_request("mapping page index overflow"))?;
            if end > descriptor.total_chunks || page.chunks.is_empty() {
                return Err(ServeError::bad_request(
                    "mapping page exceeds declared chunk count",
                ));
            }
            for chunk in &page.chunks {
                Hash::from_hex(&chunk.hash)
                    .map_err(|error| ServeError::bad_request(error.to_string()))?;
                if chunk.size == 0
                    || chunk.size as u64 > oak_core::protocol::MAPPING_PROOF_MAX_CHUNK_BYTES
                {
                    return Err(ServeError::bad_request(
                        "mapping page chunk size is invalid",
                    ));
                }
            }
        }
        repo.store_serve_mapping_proof_pages(&token, &req.pages, chrono::Utc::now().timestamp())
            .map_err(|error| ServeError::new(StatusCode::CONFLICT, error.to_string()))?;
        let complete_blobs = repo.serve_mapping_proof_complete_blobs(&token)?;
        let all_mappings_complete = complete_blobs.len() == job.descriptors.len();
        Ok(Json(BlobProofPagesResponse {
            accepted_chunks: accepted_chunks as u32,
            complete_blobs,
            all_mappings_complete,
        }))
    })
    .await
}

const MAPPING_PROOF_LEASE_SECS: i64 = 120;
const MAPPING_PROOF_HEARTBEAT_SECS: u64 = 10;

fn run_blob_mapping_proof_worker(
    root: PathBuf,
    owner: String,
    name: String,
    token: String,
    worker_token: String,
) -> std::result::Result<(), ServeError> {
    let repo = open_existing(&root, &owner, &name)?;
    let published = published_object_closure(&repo)?;
    let job = repo
        .load_serve_mapping_proof_header(&token)?
        .ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "mapping proof not found"))?;
    if job.status != "running" || job.worker_token.as_deref() != Some(worker_token.as_str()) {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut next_heartbeat = std::time::Instant::now();
    for (index, descriptor) in job.descriptors.iter().enumerate() {
        let mut hasher = blake3::Hasher::new();
        let mut content_present = true;
        repo.visit_serve_mapping_proof_chunks(&token, index as u32, |_, chunk| {
            if std::time::Instant::now() >= next_heartbeat {
                let now = chrono::Utc::now().timestamp();
                if !repo.heartbeat_serve_mapping_proof(
                    &token,
                    &worker_token,
                    now,
                    now + MAPPING_PROOF_LEASE_SECS,
                )? {
                    return Err(OakError::Database(
                        "mapping proof worker lost its claim".to_string(),
                    ));
                }
                next_heartbeat = std::time::Instant::now()
                    + std::time::Duration::from_secs(MAPPING_PROOF_HEARTBEAT_SECS);
            }
            let chunk_hash = Hash::from_hex(&chunk.hash)
                .map_err(|error| OakError::InvalidHash(error.to_string()))?;
            match repo.get_chunk(&chunk_hash)? {
                Some(bytes)
                    if bytes.len() == chunk.size as usize && hash_bytes(&bytes) == chunk_hash =>
                {
                    hasher.update(&bytes);
                }
                _ => content_present = false,
            }
            Ok(())
        })?;
        let blob_hash = Hash::from_hex(&descriptor.hash)
            .map_err(|error| ServeError::bad_request(error.to_string()))?;
        let current_base = if published.blobs.contains(&descriptor.hash) {
            Some(canonical_blob_mapping_digest(
                &repo.get_blob_chunks(&blob_hash)?.unwrap_or_default(),
            ))
        } else {
            None
        };
        if current_base != job.base_mapping_digests[index]
            && current_base.as_deref() != Some(descriptor.mapping_digest.as_str())
        {
            persist_mapping_generation_conflict(&repo, &token, &worker_token)?;
            return Ok(());
        }
        if let Some(existing) = repo.get_blob_chunks(&blob_hash)? {
            if canonical_blob_mapping_digest(&existing) != descriptor.mapping_digest {
                persist_mapping_generation_conflict(&repo, &token, &worker_token)?;
                return Ok(());
            }
        }
        if !content_present || hasher.finalize().to_hex().as_str() != blob_hash.as_str() {
            missing.push(descriptor.hash.clone());
        }
    }
    let verified: Vec<String> = job
        .descriptors
        .iter()
        .filter(|descriptor| !missing.contains(&descriptor.hash))
        .map(|descriptor| descriptor.hash.clone())
        .collect();
    let completed_at = chrono::Utc::now().timestamp();
    repo.write_txn_begin()?;
    let stored = (|| -> Result<()> {
        if missing.is_empty() {
            repo.activate_claimed_serve_mapping_proof_mappings(&token, &worker_token)?;
        }
        repo.complete_claimed_serve_mapping_proof(
            &token,
            &worker_token,
            &verified,
            &missing,
            completed_at,
        )
    })();
    if let Err(error) = stored {
        repo.write_txn_rollback();
        if is_mapping_generation_conflict(&error) {
            persist_mapping_generation_conflict(&repo, &token, &worker_token)?;
            return Ok(());
        }
        return Err(error.into());
    }
    if let Err(error) = repo.write_txn_commit() {
        repo.write_txn_rollback();
        return Err(error.into());
    }
    Ok(())
}

async fn finalize_blob_mapping_proof(
    State(state): State<ServeState>,
    AxPath((owner, name, token)): AxPath<(String, String, String)>,
    Json(_req): Json<BlobProofFinalizeRequest>,
) -> std::result::Result<(StatusCode, Json<BlobProofResponse>), ServeError> {
    let root = state.root.clone();
    let worker_root = root.clone();
    let worker_owner = owner.clone();
    let worker_name = name.clone();
    let worker_job_token = token.clone();
    let (mut job, worker_token) = blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let mut job = repo
            .load_serve_mapping_proof_header(&token)?
            .ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "mapping proof not found"))?;
        mapping_proof_http_status(&repo, &job)?;
        if job.status == "complete" {
            return Ok((job, None));
        }
        let now = chrono::Utc::now().timestamp();
        if matches!(job.status.as_str(), "pending" | "running")
            && job.lease_expires_at.is_some_and(|lease| lease >= now)
        {
            return Ok((job, None));
        }
        repo.validate_serve_mapping_proof_pages(&job.token)
            .map_err(|error| ServeError::new(StatusCode::CONFLICT, error.to_string()))?;
        let worker_token = uuid::Uuid::new_v4().simple().to_string();
        let claimed = repo.claim_serve_mapping_proof(
            &job.token,
            &worker_token,
            now,
            now + MAPPING_PROOF_LEASE_SECS,
        )?;
        if claimed {
            job.status = "running".to_string();
            job.worker_token = Some(worker_token.clone());
            job.lease_expires_at = Some(now + MAPPING_PROOF_LEASE_SECS);
            Ok((job, Some(worker_token)))
        } else {
            let current = repo
                .load_serve_mapping_proof_header(&job.token)?
                .ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "mapping proof not found"))?;
            mapping_proof_http_status(&repo, &current)?;
            Ok((current, None))
        }
    })
    .await?;
    if let Some(worker_token) = worker_token {
        tokio::task::spawn_blocking(move || {
            if let Err(error) = run_blob_mapping_proof_worker(
                worker_root,
                worker_owner,
                worker_name,
                worker_job_token,
                worker_token,
            ) {
                eprintln!("oak serve mapping proof worker failed: {}", error.message);
            }
        });
    }
    let status = if job.status == "complete" {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    // Never expose worker ownership as part of the wire response.
    job.worker_token = None;
    job.lease_expires_at = None;
    Ok((status, Json(mapping_proof_response(&job))))
}

async fn poll_blob_mapping_proof(
    State(state): State<ServeState>,
    AxPath((owner, name, token)): AxPath<(String, String, String)>,
) -> std::result::Result<(StatusCode, Json<BlobProofResponse>), ServeError> {
    let root = state.root.clone();
    let worker_root = root.clone();
    let worker_owner = owner.clone();
    let worker_name = name.clone();
    let worker_job_token = token.clone();
    let (mut job, worker_token) = blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let mut job = repo
            .load_serve_mapping_proof_header(&token)?
            .ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "mapping proof not found"))?;
        mapping_proof_http_status(&repo, &job)?;
        let now = chrono::Utc::now().timestamp();
        if matches!(job.status.as_str(), "pending" | "running")
            && job.lease_expires_at.is_none_or(|lease| lease < now)
        {
            let worker_token = uuid::Uuid::new_v4().simple().to_string();
            if repo.claim_serve_mapping_proof(
                &token,
                &worker_token,
                now,
                now + MAPPING_PROOF_LEASE_SECS,
            )? {
                job.status = "running".to_string();
                job.worker_token = Some(worker_token.clone());
                job.lease_expires_at = Some(now + MAPPING_PROOF_LEASE_SECS);
                return Ok((job, Some(worker_token)));
            }
            job = repo
                .load_serve_mapping_proof_header(&token)?
                .ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "mapping proof not found"))?;
            mapping_proof_http_status(&repo, &job)?;
        }
        Ok((job, None))
    })
    .await?;
    if let Some(worker_token) = worker_token {
        tokio::task::spawn_blocking(move || {
            if let Err(error) = run_blob_mapping_proof_worker(
                worker_root,
                worker_owner,
                worker_name,
                worker_job_token,
                worker_token,
            ) {
                eprintln!("oak serve mapping proof worker failed: {}", error.message);
            }
        });
    }
    let status = if job.status == "complete" {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    job.worker_token = None;
    job.lease_expires_at = None;
    Ok((status, Json(mapping_proof_response(&job))))
}

/// `POST /api/{owner}/{name}/chunks/check` — which of `hashes` the server
/// lacks. `upload_url` is always `None` (no R2), routing the client onto the
/// server-mediated `PUT /chunks/{hash}` path.
async fn check_chunks(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Json(req): Json<ChunkCheckRequest>,
) -> std::result::Result<Json<ChunkCheckServerResponse>, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        let bounded = match req.chunk_batch_protocol.as_deref() {
            None => false,
            Some(oak_core::protocol::CHUNK_BATCH_PROTOCOL) => true,
            Some(_) => return Err(ServeError::bad_request("unsupported chunk batch protocol")),
        };
        if (bounded && req.hashes.len() > oak_core::protocol::CHUNK_BATCH_MAX_HASHES)
            || req
                .sizes
                .as_ref()
                .is_some_and(|sizes| sizes.len() != req.hashes.len())
        {
            return Err(ServeError::bad_request(
                "chunk check exceeds admission cap or has mismatched sizes",
            ));
        }
        let mut unique = HashSet::with_capacity(req.hashes.len());
        let mut missing = Vec::new();
        for h in &req.hashes {
            let hash =
                Hash::from_hex(h).map_err(|error| ServeError::bad_request(error.to_string()))?;
            if bounded && !unique.insert(hash.clone()) {
                return Err(ServeError::bad_request(
                    "chunk check contains duplicate hash",
                ));
            }
            if !published.chunks.contains(hash.as_str()) || !repo.has_chunk(&hash)? {
                missing.push(ChunkUploadInfo {
                    hash: h.clone(),
                    upload_url: None,
                });
            }
        }
        Ok(Json(ChunkCheckServerResponse { missing }))
    })
    .await
}

/// `PUT /api/{owner}/{name}/chunks/{hash}` — store one chunk's raw bytes.
async fn upload_chunk(
    State(state): State<ServeState>,
    AxPath((owner, name, hash)): AxPath<(String, String, String)>,
    body: Bytes,
) -> std::result::Result<StatusCode, ServeError> {
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        if body.len() > 64 * 1024 * 1024 {
            return Err(ServeError::bad_request("chunk exceeds 64 MiB upload cap"));
        }
        let hash = Hash::from_hex(&hash).map_err(|e| ServeError::bad_request(e.to_string()))?;
        // Bytes are untrusted: verify they hash to the claimed key before
        // they enter the content-addressed store. `chunk_decode` tolerates a
        // zstd-encoded body (decompresses only when the plaintext matches),
        // so both wire forms verify; plaintext is what gets stored.
        let content = oak_core::chunk_decode(body.to_vec(), &hash);
        if oak_core::hash_bytes(&content) != hash {
            return Err(ServeError::bad_request(format!(
                "chunk {hash} does not hash to its claimed key"
            )));
        }
        repo.store_chunk(&hash, &content)?;
        Ok(StatusCode::OK)
    })
    .await
}

async fn upload_chunk_batch(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    body: Bytes,
) -> std::result::Result<StatusCode, ServeError> {
    if body.len() > 64 * 1024 * 1024 {
        return Err(ServeError::bad_request("chunk batch exceeds 64 MiB cap"));
    }
    let mut cursor = body.as_ref();
    let mut entries = Vec::new();
    while !cursor.is_empty() {
        if entries.len() == 256 || cursor.len() < 4 {
            return Err(ServeError::bad_request(
                "malformed or oversized chunk batch",
            ));
        }
        let hash_len = u32::from_be_bytes(cursor[..4].try_into().unwrap()) as usize;
        cursor = &cursor[4..];
        if cursor.len() < hash_len + 4 {
            return Err(ServeError::bad_request("truncated chunk batch hash"));
        }
        let hash = std::str::from_utf8(&cursor[..hash_len])
            .map_err(|_| ServeError::bad_request("chunk batch hash is not UTF-8"))?;
        let hash =
            Hash::from_hex(hash).map_err(|error| ServeError::bad_request(error.to_string()))?;
        cursor = &cursor[hash_len..];
        let data_len = u32::from_be_bytes(cursor[..4].try_into().unwrap()) as usize;
        cursor = &cursor[4..];
        if cursor.len() < data_len {
            return Err(ServeError::bad_request("truncated chunk batch content"));
        }
        let data = cursor[..data_len].to_vec();
        cursor = &cursor[data_len..];
        if hash_bytes(&data) != hash {
            return Err(ServeError::bad_request(format!(
                "chunk {hash} content hash mismatch"
            )));
        }
        entries.push((hash, data));
    }
    let root = state.root.clone();
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let bulk = super::BulkTxn::begin(&repo)?;
        for (hash, data) in entries {
            repo.store_chunk(&hash, &data)?;
        }
        bulk.commit()?;
        Ok(StatusCode::OK)
    })
    .await
}

/// How long a chunk-fetch capability from `chunks/download` stays valid.
const CHUNK_FETCH_CAPABILITY_SECS: i64 = 60 * 60;

/// A capability for `chunks/fetch` on one repository until `expires`:
/// `<expires>.<keyed BLAKE3 of owner/name and expiry>`. Clients present it in
/// the URL (`?t=`), without their API credential, as they do for the hosted
/// chunk CDN; it grants only reads of published chunks of that repository.
fn chunk_fetch_capability(key: &[u8; 32], owner: &str, name: &str, expires: i64) -> String {
    let mac = blake3::keyed_hash(key, format!("{owner}/{name}\n{expires}").as_bytes());
    format!("{expires}.{}", mac.to_hex())
}

fn check_chunk_fetch_capability(
    key: &[u8; 32],
    owner: &str,
    name: &str,
    token: &str,
) -> std::result::Result<(), ServeError> {
    let denied = || ServeError::new(StatusCode::UNAUTHORIZED, "invalid chunk fetch capability");
    let expires: i64 = token
        .split_once('.')
        .and_then(|(expires, _)| expires.parse().ok())
        .ok_or_else(denied)?;
    if expires < chrono::Utc::now().timestamp()
        || !constant_time_eq(token, &chunk_fetch_capability(key, owner, name, expires))
    {
        return Err(denied());
    }
    Ok(())
}

/// The origin clients reached this server at, for the absolute chunk-fetch
/// URLs. `None` (inline content instead) when the request names no host.
fn request_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get("host")?.to_str().ok()?;
    if host.is_empty() || host.contains(['/', ' ', '?', '#']) {
        return None;
    }
    let scheme = match headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
    {
        Some("https") => "https",
        _ => "http",
    };
    Some(format!("{scheme}://{host}"))
}

/// `POST /api/{owner}/{name}/chunks/download` — where to get each chunk. A
/// client speaking the bounded batch protocol gets binary fetch URLs: a
/// `batch_url` for small chunks and a per-chunk URL for the rest (and as the
/// batch fallback). Inline content is JSON — one number per byte — which made
/// serializing and parsing it the whole cost of a clone. Older clients keep
/// inline content. Missing hashes are silently omitted.
async fn download_chunks(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    headers: HeaderMap,
    Json(req): Json<ChunkDownloadRequest>,
) -> std::result::Result<Json<ChunkDownloadResponse>, ServeError> {
    let root = state.root.clone();
    let key = state.chunk_link_key.clone();
    let origin = request_origin(&headers);
    blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        let bounded = match req.chunk_batch_protocol.as_deref() {
            None => false,
            Some(oak_core::protocol::CHUNK_BATCH_PROTOCOL) => true,
            Some(_) => return Err(ServeError::bad_request("unsupported chunk batch protocol")),
        };
        if bounded && req.hashes.len() > oak_core::protocol::CHUNK_BATCH_MAX_HASHES {
            return Err(ServeError::bad_request(
                "chunk download exceeds 10000-hash cap",
            ));
        }
        let base_token = chunk_fetch_capability(
            &key,
            &owner,
            &name,
            chrono::Utc::now().timestamp() + CHUNK_FETCH_CAPABILITY_SECS,
        );
        let linked = origin
            .filter(|_| bounded)
            .map(|origin| format!("{origin}/api/{owner}/{name}/chunks/fetch"));
        let mut unique = HashSet::with_capacity(req.hashes.len());
        let mut chunks = Vec::new();
        for h in &req.hashes {
            let hash =
                Hash::from_hex(h).map_err(|error| ServeError::bad_request(error.to_string()))?;
            if bounded && !unique.insert(hash.clone()) {
                return Err(ServeError::bad_request(
                    "chunk download contains duplicate hash",
                ));
            }
            if published.chunks.contains(hash.as_str()) {
                if let Some(base) = linked.as_ref() {
                    if !repo.has_chunk(&hash)? {
                        continue;
                    }
                    chunks.push(ChunkDownloadInfo {
                        hash: h.clone(),
                        download_url: Some(format!("{base}/{h}?t={}", base_token)),
                        content: None,
                    });
                    continue;
                }
                let Some(content) = repo.get_chunk(&hash)? else {
                    continue;
                };
                chunks.push(ChunkDownloadInfo {
                    hash: h.clone(),
                    download_url: None,
                    content: Some(content),
                });
            }
        }
        Ok(Json(ChunkDownloadResponse {
            batch_url: linked.as_ref().map(|base| format!("{base}?t={base_token}")),
            chunks,
            restricted: Vec::new(),
        }))
    })
    .await
}

#[derive(Deserialize)]
struct ChunkFetchQuery {
    t: String,
}

#[derive(Deserialize)]
struct ChunkFetchBatchRequest {
    hashes: Vec<String>,
}

/// `POST /api/{owner}/{name}/chunks/fetch?t=` — the published chunks among
/// `hashes`, length-framed (`u32` BE hash length, hash, `u32` BE data length,
/// data; the format of the hosted batch endpoint). Unknown or unpublished
/// hashes are omitted, and the client fetches those one at a time.
async fn fetch_chunk_batch(
    State(state): State<ServeState>,
    AxPath((owner, name)): AxPath<(String, String)>,
    Query(query): Query<ChunkFetchQuery>,
    Json(req): Json<ChunkFetchBatchRequest>,
) -> std::result::Result<Response, ServeError> {
    check_chunk_fetch_capability(&state.chunk_link_key, &owner, &name, &query.t)?;
    if req.hashes.len() > oak_core::protocol::CHUNK_BATCH_MAX_HASHES {
        return Err(ServeError::bad_request(
            "chunk fetch exceeds 10000-hash cap",
        ));
    }
    let root = state.root.clone();
    let body = blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        let mut body = Vec::new();
        for h in &req.hashes {
            let hash =
                Hash::from_hex(h).map_err(|error| ServeError::bad_request(error.to_string()))?;
            if !published.chunks.contains(hash.as_str()) {
                continue;
            }
            let Some(content) = repo.get_chunk(&hash)? else {
                continue;
            };
            let frame_len = |len: usize| {
                u32::try_from(len).map_err(|_| ServeError::bad_request("chunk too large to frame"))
            };
            body.extend_from_slice(&frame_len(h.len())?.to_be_bytes());
            body.extend_from_slice(h.as_bytes());
            body.extend_from_slice(&frame_len(content.len())?.to_be_bytes());
            body.extend_from_slice(&content);
        }
        Ok::<_, ServeError>(body)
    })
    .await?;
    Ok(([("content-type", "application/octet-stream")], body).into_response())
}

/// `GET /api/{owner}/{name}/chunks/fetch/{hash}?t=` — one published chunk's
/// raw bytes.
async fn fetch_chunk(
    State(state): State<ServeState>,
    AxPath((owner, name, hash)): AxPath<(String, String, String)>,
    Query(query): Query<ChunkFetchQuery>,
) -> std::result::Result<Response, ServeError> {
    check_chunk_fetch_capability(&state.chunk_link_key, &owner, &name, &query.t)?;
    let hash = Hash::from_hex(&hash).map_err(|error| ServeError::bad_request(error.to_string()))?;
    let root = state.root.clone();
    let content = blocking(move || {
        let repo = open_existing(&root, &owner, &name)?;
        let published = published_object_closure(&repo)?;
        let content = published
            .chunks
            .contains(hash.as_str())
            .then(|| repo.get_chunk(&hash))
            .transpose()?
            .flatten();
        content.ok_or_else(|| ServeError::new(StatusCode::NOT_FOUND, "chunk not found"))
    })
    .await?;
    Ok(([("content-type", "application/octet-stream")], content).into_response())
}

/// `POST /api/{owner}/{name}/chunks/uploaded` — a no-op here. On the hosted
/// server this confirms a presigned-R2 upload landed; with the server-mediated
/// path the bytes are already durable from `PUT /chunks/{hash}`.
async fn confirm_chunks_uploaded(
    State(_state): State<ServeState>,
    AxPath((_owner, _name)): AxPath<(String, String)>,
    Json(req): Json<ChunkUploadedRequest>,
) -> std::result::Result<StatusCode, ServeError> {
    if req.hashes.len() > 256
        || req.hashes.iter().any(|entry| entry.size > 64 * 1024 * 1024)
        || req
            .hashes
            .iter()
            .fold(0u64, |total, entry| total.saturating_add(entry.size))
            > 256 * 1024 * 1024
    {
        return Err(ServeError::bad_request(
            "chunk confirmation exceeds admission cap",
        ));
    }
    let mut unique = HashSet::with_capacity(req.hashes.len());
    for entry in req.hashes {
        let hash = Hash::from_hex(&entry.hash)
            .map_err(|error| ServeError::bad_request(error.to_string()))?;
        if !unique.insert(hash) {
            return Err(ServeError::bad_request(
                "chunk confirmation contains duplicate hash",
            ));
        }
    }
    Ok(StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Auth middleware + router
// ---------------------------------------------------------------------------

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for idx in 0..max_len {
        let left = a.get(idx).copied().unwrap_or(0);
        let right = b.get(idx).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    diff == 0
}

/// Whether `authority` (`host[:port]`) names a loopback host.
fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _port)| host),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The gate for a tokenless server, which is reachable only on loopback but
/// would otherwise answer any web page the user visits: DNS rebinding points
/// an attacker's hostname at 127.0.0.1 (so the `Host` header names that
/// hostname), and a cross-site `fetch(…, {mode: "no-cors"})` can still POST
/// a merge (so the browser's `Origin` names the attacking site). The CLI sends
/// a loopback `Host` and no `Origin`.
fn loopback_browser_context(headers: &axum::http::HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let host_ok = header("host").is_none_or(is_loopback_authority);
    let origin_ok = header("origin").is_none_or(|origin| {
        origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .is_some_and(is_loopback_authority)
    });
    host_ok && origin_ok
}

/// Optional shared-secret gate. Active only when `--token` is set.
///
/// [`CLI_AUTH_PATH`] is the one exemption: a browser loading the `oak login`
/// page has no bearer header to send, so that page takes the token as a form
/// field instead and [`cli_auth_submit`] checks it.
async fn require_token(
    State(state): State<ServeState>,
    request: Request,
    next: Next,
) -> std::result::Result<Response, ServeError> {
    if state.token.is_none() && !loopback_browser_context(request.headers()) {
        return Err(ServeError::new(
            StatusCode::FORBIDDEN,
            "an open (tokenless) oak serve only answers requests addressed to a loopback host",
        ));
    }
    if request.uri().path() == CLI_AUTH_PATH {
        return Ok(next.run(request).await);
    }
    if let Some(expected) = &state.token {
        let presented = request
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "));
        if presented.is_none_or(|presented| !constant_time_eq(presented, expected)) {
            return Err(ServeError::new(
                StatusCode::UNAUTHORIZED,
                "missing or invalid bearer token",
            ));
        }
    }
    Ok(next.run(request).await)
}

// ---------------------------------------------------------------------------
// `oak login` page
// ---------------------------------------------------------------------------

/// The page `oak login` opens (`{remote}/cli-auth?callback=…&state=…`, or bare
/// for its manual paste flow). `oak serve` has no accounts, so "signing in"
/// means pasting the shared `--token` and picking the name `oak whoami` shows;
/// the CLI then stores that token like any other login.
const CLI_AUTH_PATH: &str = "/cli-auth";

#[derive(Deserialize)]
struct CliAuthQuery {
    #[serde(default)]
    callback: String,
    #[serde(default)]
    state: String,
}

#[derive(Deserialize)]
struct CliAuthForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    callback: String,
    #[serde(default)]
    state: String,
}

/// Where an authorized submit sends the token: the `oak login` loopback
/// listener, or `None` for the manual flow (no callback), which shows a
/// `username:token` code to paste instead. Only `http://127.0.0.1:<port>` and
/// `http://localhost:<port>` pass, so this page can never hand the token to
/// another host. The origin is rebuilt from the parsed parts rather than
/// echoed back.
fn cli_auth_callback(
    callback: &str,
    state: &str,
) -> std::result::Result<Option<String>, &'static str> {
    if callback.is_empty() {
        return Ok(None);
    }
    let invalid = "callback must be http://127.0.0.1:<port> or http://localhost:<port>";
    let rest = callback.strip_prefix("http://").ok_or(invalid)?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = rest.split_once(':').ok_or(invalid)?;
    if host != "127.0.0.1" && host != "localhost" {
        return Err(invalid);
    }
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid);
    }
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(invalid)?;
    if state.is_empty() {
        return Err("callback is missing its state; re-run `oak login`");
    }
    Ok(Some(format!("http://{host}:{port}")))
}

/// A display name for the stored credential. `:` is refused because the
/// manual flow's code is `username:token`, split at the first colon.
fn cli_auth_username(raw: &str) -> Option<&str> {
    let name = raw.trim();
    let valid = !name.is_empty()
        && name.chars().count() <= 64
        && !name.chars().any(|c| c == ':' || c.is_control());
    valid.then_some(name)
}

fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Headers for every `/cli-auth` response: the pages carry a secret (the form
/// takes it; the manual code and the redirect echo it), so nothing may cache
/// or frame them.
const CLI_AUTH_HEADERS: [(axum::http::HeaderName, &str); 4] = [
    (axum::http::header::CACHE_CONTROL, "no-store"),
    (axum::http::header::REFERRER_POLICY, "no-referrer"),
    (axum::http::header::X_FRAME_OPTIONS, "DENY"),
    (
        axum::http::header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'",
    ),
];

/// Styled like oak.space's own sign-in pages (its gallery theme) and the
/// page `oak login` lands on afterwards: the Oak mark at the top left, then a
/// narrow centred column of small monospace text, black on white (reversed
/// in dark mode), with outlines only on what you type in or press. Inline
/// only, since the CSP allows nothing else.
const CLI_AUTH_STYLE: &str = r#"<style>
:root{color-scheme:light dark;--paper:255 255 255;--ink:10 10 10;--soft:74 74 74;--line:184 184 184;--bad:198 40 40}
@media(prefers-color-scheme:dark){:root{--paper:0 0 0;--ink:245 245 245;--soft:160 160 160;--line:90 90 90;--bad:240 130 120}}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;background:rgb(var(--paper));color:rgb(var(--ink));
  font-family:'Geist Mono','JetBrains Mono',ui-monospace,SFMono-Regular,Menlo,monospace;
  font-size:.8125rem;line-height:1.7;-webkit-font-smoothing:antialiased}
:focus-visible{outline:2px solid rgb(var(--ink));outline-offset:2px}
.top,main{width:100%;margin-inline:auto;padding-inline:1.5rem}
.top{max-width:58rem;display:flex;align-items:center;gap:.6rem;padding-block:clamp(1.25rem,4.5vh,3rem);color:rgb(var(--soft))}
.top svg{display:block;width:1.25rem;height:1.25rem;color:rgb(var(--ink))}
main{max-width:25rem;display:flex;flex-direction:column;gap:1.75rem;
  padding-top:clamp(1rem,9vh,5.5rem);padding-bottom:4rem;text-align:center}
main>*{margin:0}
h1{font-size:inherit;font-weight:600}
p{color:rgb(var(--soft))}
code{font:inherit;color:rgb(var(--ink))}
p.err{color:rgb(var(--bad));font-weight:600}
form{display:flex;flex-direction:column;gap:1.1rem;text-align:left}
label{display:flex;flex-direction:column;gap:.35rem;color:rgb(var(--soft))}
input{width:100%;padding:.5rem .65rem;font:inherit;color:rgb(var(--ink));background:rgb(var(--paper));
  border:1px solid rgb(var(--line));border-radius:0}
input:focus{border-color:rgb(var(--ink));outline:none}
button{padding:.5rem .65rem;font:inherit;font-weight:600;color:rgb(var(--ink));background:rgb(var(--paper));
  border:1px solid rgb(var(--ink));cursor:pointer}
button:hover{background:rgb(var(--ink));color:rgb(var(--paper))}
pre{margin:0;padding:.6rem .9rem;border:1px solid rgb(var(--line));font:inherit;color:rgb(var(--ink));
  text-align:left;white-space:pre-wrap;word-break:break-all;user-select:all}
</style>"#;

fn cli_auth_page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <title>{title} · oak serve</title>\n{CLI_AUTH_STYLE}</head>\n\
         <body><div class=\"top\"><svg viewBox=\"0 0 512 512\" fill=\"currentColor\" \
         role=\"img\" aria-label=\"Oak\"><path d=\"{mark}\"/></svg><span>oak serve</span></div>\n\
         <main>\n{body}\n</main></body></html>",
        title = html_escape(title),
        mark = super::login::OAK_MARK_PATH,
    );
    (status, CLI_AUTH_HEADERS, axum::response::Html(html)).into_response()
}

fn cli_auth_form_page(
    status: StatusCode,
    callback: &str,
    state: &str,
    username: &str,
    error: Option<&str>,
) -> Response {
    let next = if callback.is_empty() {
        "You'll get a code to paste back into the terminal running <code>oak login</code>."
    } else {
        "Your terminal picks the login up as soon as you authorize."
    };
    let error = error
        .map(|error| {
            format!(
                "<p class=\"err\" role=\"alert\">{}</p>\n",
                html_escape(error)
            )
        })
        .unwrap_or_default();
    let body = format!(
        "<h1>Authorize the Oak CLI</h1>\n\
         <p>Paste the token this server was started with (<code>--token</code> or \
         <code>OAK_SERVE_TOKEN</code>) and pick the name <code>oak whoami</code> \
         shows. {next}</p>\n{error}\
         <form method=\"post\" action=\"{CLI_AUTH_PATH}\">\n\
         <input type=\"hidden\" name=\"callback\" value=\"{callback}\">\n\
         <input type=\"hidden\" name=\"state\" value=\"{state}\">\n\
         <label>Token<input type=\"password\" name=\"token\" required autofocus \
         autocomplete=\"current-password\"></label>\n\
         <label>Username<input type=\"text\" name=\"username\" value=\"{username}\" \
         maxlength=\"64\" required autocomplete=\"username\"></label>\n\
         <button type=\"submit\">Authorize</button>\n</form>",
        callback = html_escape(callback),
        state = html_escape(state),
        username = html_escape(username),
    );
    cli_auth_page(status, "Authorize", &body)
}

fn cli_auth_open_page() -> Response {
    cli_auth_page(
        StatusCode::OK,
        "No login needed",
        "<h1>No login needed</h1>\n\
         <p>This server runs without <code>--token</code>, so every <code>oak</code> \
         command already works against it, with no <code>oak login</code> and no \
         <code>OAK_API_KEY</code>.</p>\n\
         <p>Stop the waiting <code>oak login</code> with Ctrl-C.</p>",
    )
}

fn cli_auth_bad_callback_page(message: &str) -> Response {
    cli_auth_page(
        StatusCode::BAD_REQUEST,
        "Bad login link",
        &format!(
            "<h1>Bad login link</h1>\n<p>{}.</p>\n\
             <p>Re-run <code>oak login</code> to get a fresh link.</p>",
            html_escape(&capitalize(message))
        ),
    )
}

/// `message` with its first letter capitalized, for showing a lowercase
/// error string as a sentence.
fn capitalize(message: &str) -> String {
    let mut chars = message.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `GET /cli-auth` — the login form (or, on an open server, a note that no
/// login is needed). Reachable without the bearer token; see [`require_token`].
async fn cli_auth(State(state): State<ServeState>, Query(query): Query<CliAuthQuery>) -> Response {
    if state.token.is_none() {
        return cli_auth_open_page();
    }
    if let Err(message) = cli_auth_callback(&query.callback, &query.state) {
        return cli_auth_bad_callback_page(message);
    }
    cli_auth_form_page(StatusCode::OK, &query.callback, &query.state, "", None)
}

/// `POST /cli-auth` — check the pasted token, then 303 to the `oak login`
/// loopback listener with `token`, `username`, and `state` (what its
/// `handle_callback` parses), or show the `username:token` code for the
/// manual flow.
async fn cli_auth_submit(
    State(state): State<ServeState>,
    axum::Form(form): axum::Form<CliAuthForm>,
) -> Response {
    let Some(expected) = state.token.as_deref() else {
        return cli_auth_open_page();
    };
    let callback = match cli_auth_callback(&form.callback, &form.state) {
        Ok(callback) => callback,
        Err(message) => return cli_auth_bad_callback_page(message),
    };
    if !constant_time_eq(&form.token, expected) {
        return cli_auth_form_page(
            StatusCode::UNAUTHORIZED,
            &form.callback,
            &form.state,
            &form.username,
            Some("That token doesn't match this server's --token."),
        );
    }
    let Some(username) = cli_auth_username(&form.username) else {
        return cli_auth_form_page(
            StatusCode::BAD_REQUEST,
            &form.callback,
            &form.state,
            &form.username,
            Some("Pick a username of 1-64 characters without ':'."),
        );
    };
    match callback {
        Some(origin) => {
            let location = format!(
                "{origin}/?token={token}&username={username}&state={state}",
                token = urlencoding::encode(expected),
                username = urlencoding::encode(username),
                state = urlencoding::encode(&form.state),
            );
            (CLI_AUTH_HEADERS, axum::response::Redirect::to(&location)).into_response()
        }
        None => cli_auth_page(
            StatusCode::OK,
            "Authorized",
            &format!(
                "<h1>Authorized</h1>\n\
                 <p>Paste this code into the terminal running <code>oak login</code>, then close this tab.</p>\n\
                 <pre>{}</pre>",
                html_escape(&format!("{username}:{expected}"))
            ),
        ),
    }
}

/// Gzip JSON responses big enough to matter (a pull or `blobs/info` over a
/// real network), at the fastest level so loopback clones don't pay for it.
/// Chunk bytes (`application/octet-stream`) are left alone: stored chunks of
/// incompressible content wouldn't shrink, and the CLI's batch reader frames
/// them itself.
fn response_compression(
) -> tower_http::compression::CompressionLayer<impl tower_http::compression::Predicate> {
    use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};
    tower_http::compression::CompressionLayer::new()
        .quality(tower_http::CompressionLevel::Fastest)
        .compress_when(
            SizeAbove::new(32 * 1024).and(NotForContentType::const_new("application/octet-stream")),
        )
}

fn build_router(state: ServeState) -> Router {
    Router::new()
        .route(
            CLI_AUTH_PATH,
            get(cli_auth)
                .post(cli_auth_submit)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/capabilities", get(capabilities))
        .route("/api/whoami", get(whoami))
        .route(
            "/api/repos",
            get(list_repos)
                .post(create_repo)
                .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(
            "/api/orgs",
            get(list_orgs)
                .post(create_org)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/orgs/{slug}", get(get_org))
        .route("/api/{owner}/{name}", get(get_repo).delete(delete_repo))
        .route(
            "/api/{owner}/{name}/visibility",
            patch(set_visibility).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/transfer",
            post(transfer_repo).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/{owner}/{name}/push", post(push))
        .route("/api/{owner}/{name}/push/staged-v1", post(staged_push_v1))
        .route(
            "/api/{owner}/{name}/push/staged-window-v1",
            post(staged_push_window_v1),
        )
        .route(
            "/api/{owner}/{name}/push/staged-v1/{stage_id}/abort",
            post(abort_staged_push_v1).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/{owner}/{name}/pull", get(pull))
        .route(
            "/api/{owner}/{name}/tags",
            get(tags::list_tags).post(tags::create_tag),
        )
        .route(
            "/api/{owner}/{name}/tags/{tag}",
            get(tags::get_tag)
                .patch(tags::update_tag)
                .delete(tags::delete_tag),
        )
        .route(
            "/api/{owner}/{name}/tags/{tag}/assets",
            post(tags::add_asset),
        )
        .route(
            "/api/{owner}/{name}/tags/{tag}/assets/{asset}",
            get(tags::download_asset).delete(tags::delete_asset),
        )
        .route("/api/{owner}/{name}/ci/runs", get(list_ci_runs))
        .route("/api/{owner}/{name}/integrity", get(content_integrity))
        .route(
            "/api/{owner}/{name}/integrity/capabilities",
            get(integrity_capabilities),
        )
        .route("/api/{owner}/{name}/raw/{head}/{*path}", get(raw_file))
        .route(
            "/api/{owner}/{name}/commits/info",
            post(commit_info).layer(axum::extract::DefaultBodyLimit::max(256 * 1024)),
        )
        .route("/api/{owner}/{name}/ci/checks", get(exact_checks))
        .route(
            "/api/{owner}/{name}/branches",
            get(list_branches)
                .post(create_branch)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/{owner}/{name}/branches/{branch}", get(get_branch))
        .route(
            "/api/{owner}/{name}/branches/{branch}/merge",
            post(merge_branch),
        )
        .route(
            "/api/{owner}/{name}/branches/{branch}/rename",
            post(rename_branch).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/blobs/info",
            post(blob_info).layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/blobs/check",
            post(check_blobs).layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/blobs/proofs/async-v1",
            post(create_blob_mapping_proof_async_v1)
                .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/blobs/proofs/{token}/mappings",
            put(upload_blob_mapping_pages)
                .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/blobs/proofs/{token}/finalize",
            post(finalize_blob_mapping_proof).layer(axum::extract::DefaultBodyLimit::max(
                oak_core::protocol::MAPPING_PROOF_FINALIZE_BODY_BYTES,
            )),
        )
        .route(
            "/api/{owner}/{name}/blobs/proofs/{token}",
            get(poll_blob_mapping_proof),
        )
        .route(
            "/api/{owner}/{name}/chunks/check",
            post(check_chunks).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/chunks/{hash}",
            put(upload_chunk).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/chunks/batch",
            post(upload_chunk_batch).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/chunks/download",
            post(download_chunks).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/{owner}/{name}/chunks/uploaded",
            post(confirm_chunks_uploaded)
                .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .layer(middleware::from_fn_with_state(state.clone(), require_token))
        // Authorized by the capability in their URL instead of the bearer
        // token, like the hosted chunk CDN they stand in for.
        .route(
            "/api/{owner}/{name}/chunks/fetch",
            post(fetch_chunk_batch).layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/api/{owner}/{name}/chunks/fetch/{hash}", get(fetch_chunk))
        // Allow large blob/chunk uploads (default axum limit is 2 MB).
        .layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024))
        .layer(response_compression())
        .with_state(state)
}

async fn resume_mapping_proof_workers(root: PathBuf) -> Result<()> {
    let scan_root = root.clone();
    let claims = blocking(move || {
        let mut claims = Vec::new();
        for (owner, name) in scan_repos(&scan_root)? {
            let repo = open_existing(&scan_root, &owner, &name)?;
            let now = chrono::Utc::now().timestamp();
            for token in repo.list_resumable_serve_mapping_proofs(now)? {
                let worker_token = uuid::Uuid::new_v4().simple().to_string();
                if repo.claim_serve_mapping_proof(
                    &token,
                    &worker_token,
                    now,
                    now + MAPPING_PROOF_LEASE_SECS,
                )? {
                    claims.push((owner.clone(), name.clone(), token, worker_token));
                }
            }
        }
        Ok(claims)
    })
    .await
    .map_err(|error| OakError::Server(error.message))?;
    for (owner, name, token, worker_token) in claims {
        let worker_root = root.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) =
                run_blob_mapping_proof_worker(worker_root, owner, name, token, worker_token)
            {
                eprintln!(
                    "oak serve resumed mapping proof worker failed: {}",
                    error.message
                );
            }
        });
    }
    Ok(())
}

/// Bind the reference server on an ephemeral loopback port, drive it on a
/// background task, and return its base URL (`http://127.0.0.1:<port>`).
///
/// [`run`] prints its bound address rather than returning it, which makes it
/// unusable from a test that needs to point a client at the server it just
/// started. This is the same router and the same handlers — only the plumbing
/// differs — so end-to-end tests exercise the real push/pull wire path.
pub async fn spawn_loopback(dir: PathBuf) -> Result<String> {
    std::fs::create_dir_all(&dir)?;
    let root = dir.canonicalize().unwrap_or(dir);
    resume_mapping_proof_workers(root.clone()).await?;
    let app = build_router(ServeState::new(root, None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| OakError::Server(format!("failed to bind loopback: {e}")))?;
    let addr = listener
        .local_addr()
        .map_err(|e| OakError::Server(e.to_string()))?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

/// Entry point for `oak serve` (run on the CLI's shared tokio runtime).
pub async fn run(dir: PathBuf, host: IpAddr, port: u16, token: Option<String>) -> Result<()> {
    let token = match token {
        Some(token) if token.trim().is_empty() => {
            return Err(OakError::Server(
                "--token must not be empty or whitespace".to_string(),
            ));
        }
        other => other,
    };
    if !host.is_loopback() && token.is_none() {
        return Err(OakError::Server(
            "refusing to bind oak serve on a non-loopback address without --token".to_string(),
        ));
    }
    std::fs::create_dir_all(&dir)?;
    let root = dir.canonicalize().unwrap_or(dir);
    let has_token = token.is_some();
    let state = ServeState::new(root.clone(), token);
    resume_mapping_proof_workers(root.clone()).await?;
    let app = build_router(state);

    let addr = SocketAddr::new(host, port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| OakError::Server(format!("failed to bind {addr}: {e}")))?;
    // Report the bound address, so `--port 0` (an OS-assigned port, race-free
    // for tests and scripts) prints the port actually in use.
    let addr = listener.local_addr().unwrap_or(addr);
    let port = addr.port();

    crate::output::print_line(&format!("oak serve — data dir: {}", root.display()));
    crate::output::print_line(&format!("listening on http://{addr}  (Ctrl-C to stop)"));
    crate::output::print_line(&format!(
        "auth: {}",
        if has_token {
            "shared bearer token required"
        } else {
            "open on loopback only (use --token before widening --host)"
        }
    ));
    crate::output::print_line("warning: owner paths are namespaces only; any accepted client can access every repo under this data dir");
    crate::output::print_line(&format!(
        "clone with:  oak clone http://<host>:{port}/<owner>/<name>"
    ));
    if has_token {
        crate::output::print_line(&format!(
            "log in with: oak login -r http://<host>:{port}  (paste the token in the browser)"
        ));
    }

    axum::serve(listener, app)
        .await
        .map_err(|e| OakError::Server(format!("server error: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idempotent_chunk_upload_recovers_after_sqlite_writer_releases() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let bytes = b"contended chunk";
        let hash = oak_core::hash_bytes(bytes);
        let repo = super::open_for_write(&root, "oak", "oak").unwrap();
        repo.store_chunk(&hash, bytes).unwrap();
        drop(repo);
        let base = spawn_server(root.clone()).await;
        let connection =
            rusqlite::Connection::open(super::repo_db_path(&root, "oak", "oak").unwrap()).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5700));
            connection.execute_batch("ROLLBACK").unwrap();
        });
        let started = std::time::Instant::now();
        let response = crate::http::send_idempotent_with_retry_until(
            test_client()
                .put(format!("{base}/api/oak/oak/chunks/{hash}"))
                .body(bytes.to_vec()),
            "contended chunk upload",
            tokio::time::Instant::now() + std::time::Duration::from_secs(12),
        )
        .await
        .unwrap();
        release.join().unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(started.elapsed() < std::time::Duration::from_secs(12));
        assert_eq!(
            super::open_existing(&root, "oak", "oak")
                .unwrap()
                .get_chunk(&hash)
                .unwrap()
                .unwrap(),
            bytes
        );
    }

    #[tokio::test]
    async fn sqlite_contention_is_retryable_without_reclassifying_other_errors() {
        use axum::response::IntoResponse;
        for message in [
            "database is locked",
            "database table is locked",
            "database schema is locked",
        ] {
            let response = super::ServeError::from(oak_core::OakError::Database(message.into()))
                .into_response();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(response.headers()["retry-after"], "1");
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "database_busy");
        }
        for message in [
            "database disk image is malformed",
            "no such table: chunks",
            "database is locked: unrelated context",
        ] {
            let response = super::ServeError::from(oak_core::OakError::Database(message.into()))
                .into_response();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            );
            assert!(!response.headers().contains_key("retry-after"));
        }
    }

    use super::*;
    use chrono::Utc;
    use oak_core::protocol::{BlobProofMappingPage, BranchPushData};
    use oak_core::{Branch, Commit, FileMode};

    #[test]
    fn window_budget_retains_old_limits_and_checks_exact_boundaries() {
        for window in [false, true] {
            let resolved = if window {
                oak_core::protocol::STAGED_WINDOW_MAX_RESOLVED_MANIFEST_ENTRIES
            } else {
                oak_core::protocol::STAGED_MAX_RESOLVED_MANIFEST_ENTRIES
            };
            let blobs = if window {
                oak_core::protocol::STAGED_WINDOW_MAX_BLOBS
            } else {
                oak_core::protocol::STAGED_MAX_BLOBS
            };
            let mut totals = ServeStageTotals {
                resolved_manifest_entries: resolved,
                blobs,
                ..Default::default()
            };
            assert!(validate_stage_operation_totals(&totals, window).is_ok());
            totals.resolved_manifest_entries += 1;
            assert!(validate_stage_operation_totals(&totals, window).is_err());
            totals.resolved_manifest_entries -= 1;
            totals.blobs += 1;
            assert!(validate_stage_operation_totals(&totals, window).is_err());
            totals.blobs -= 1;
            totals.direct_tree_entries = oak_core::protocol::STAGED_MAX_DIRECT_TREE_ENTRIES + 1;
            assert!(validate_stage_operation_totals(&totals, window).is_err());
        }
    }

    #[test]
    fn window_budget_counts_shared_subtree_placements_and_stops_before_expansion() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("test.db")).unwrap();
        let leaf = Tree::new(vec![oak_core::TreeEntry {
            name: "f".into(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: hash_bytes(b"x"),
            mode: FileMode::Regular,
        }])
        .unwrap();
        let mut incoming = HashMap::from([(leaf.hash.clone(), leaf.clone())]);
        let mut root = leaf;
        for _ in 0..30 {
            root = Tree::new(
                ["a", "b"]
                    .into_iter()
                    .map(|name| oak_core::TreeEntry {
                        name: name.into(),
                        kind: oak_core::TreeEntryKind::Tree,
                        hash: root.hash.clone(),
                        mode: FileMode::Regular,
                    })
                    .collect(),
            )
            .unwrap();
            incoming.insert(root.hash.clone(), root.clone());
        }
        // Only31 immutable objects encode billions of path placements.
        let started = std::time::Instant::now();
        assert!(
            manifest_size_for_stage(&repo, &root.hash, &incoming, 1000, 1_000_000, true).is_err()
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let two = incoming
            .values()
            .find(|t| t.entries.len() == 2 && incoming[&t.entries[0].hash].entries.len() == 1)
            .unwrap();
        assert_eq!(
            manifest_size_for_stage(&repo, &two.hash, &incoming, 4, 8, true).unwrap(),
            (4, 8)
        );
        assert!(manifest_size_for_stage(&repo, &two.hash, &incoming, 3, 8, true).is_err());
        assert!(manifest_size_for_stage(&repo, &two.hash, &incoming, 4, 7, true).is_err());
    }

    #[test]
    fn window_budget_replayed_root_does_not_charge_aggregate_again() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("test.db")).unwrap();
        let tree = Tree::new(vec![oak_core::TreeEntry {
            name: "f".into(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: hash_bytes(b"x"),
            mode: FileMode::Regular,
        }])
        .unwrap();
        let commit = Commit::new(
            "main".into(),
            None,
            None,
            tree.hash.clone(),
            "tester".into(),
            None,
            vec![],
        )
        .unwrap();
        let req = staged_request(vec![commit_to_wire(&commit)], vec![], vec![]);
        let admitted = oak_core::protocol::ValidatedStagedClosure {
            commits: vec![commit],
            trees: vec![tree],
            blobs: vec![],
            resolved_tree_entries: 1,
        };
        let (first, _) = updated_stage_session(&repo, &req, &admitted, None, true).unwrap();
        let (again, _) = updated_stage_session(&repo, &req, &admitted, Some(&first), true).unwrap();
        assert_eq!(first.totals, again.totals);
        assert_eq!(again.totals.resolved_manifest_entries, 1);
        let mut full = first.clone();
        full.manifest_roots.clear();
        full.totals.resolved_manifest_entries =
            oak_core::protocol::STAGED_WINDOW_MAX_RESOLVED_MANIFEST_ENTRIES;
        assert!(updated_stage_session(&repo, &req, &admitted, Some(&full), true).is_err());
        assert_eq!(
            full.totals.resolved_manifest_entries,
            oak_core::protocol::STAGED_WINDOW_MAX_RESOLVED_MANIFEST_ENTRIES
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn window_budget_session_mode_and_final_cas_are_bound_through_replay() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = open_for_write(temp.path(), "oak", "oak").unwrap();
        let base = spawn_server(temp.path().to_path_buf()).await;
        let window = format!("{base}/api/oak/oak/push/staged-window-v1");
        let legacy = format!("{base}/api/oak/oak/push/staged-v1");
        let commit = Commit::new(
            "main".into(),
            None,
            None,
            Tree::empty_hash(),
            "tester".into(),
            None,
            vec![],
        )
        .unwrap();
        let request = staged_request(vec![commit_to_wire(&commit)], vec![], vec![]);
        for _ in 0..2 {
            assert_eq!(
                test_client()
                    .post(&window)
                    .json(&request)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::OK
            );
        }
        assert!(repo.get_branch_head("main").unwrap().is_none());
        let before = load_active_stage_sessions(&repo).unwrap();
        assert!(before[&request.stage_id].window_budget);
        assert_eq!(before[&request.stage_id].totals.commits, 1);
        assert_eq!(
            test_client()
                .post(&legacy)
                .json(&request)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(load_active_stage_sessions(&repo).unwrap(), before);
        let mut finalizer = staged_request(vec![], vec![], vec![]);
        finalizer.finalize = true;
        finalizer.target_head = Some(commit.hash.to_string());
        for _ in 0..2 {
            assert_eq!(
                test_client()
                    .post(&window)
                    .json(&finalizer)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::OK
            );
        }
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(commit.hash));
        assert_eq!(
            test_client()
                .post(&legacy)
                .json(&finalizer)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn tokenless_server_answers_only_loopback_browser_contexts() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = axum::http::HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, value.parse().unwrap());
            }
            map
        };
        for ok in [
            headers(&[]),
            headers(&[("host", "127.0.0.1:8080")]),
            headers(&[("host", "localhost:8080")]),
            headers(&[("host", "[::1]:8080")]),
            headers(&[("host", "127.0.0.1"), ("origin", "http://127.0.0.1:8080")]),
        ] {
            assert!(loopback_browser_context(&ok), "{ok:?}");
        }
        for bad in [
            // DNS rebinding: the attacker's name resolved to 127.0.0.1.
            headers(&[("host", "evil.example:8080")]),
            // Cross-site no-cors POST straight at the loopback address.
            headers(&[
                ("host", "127.0.0.1:8080"),
                ("origin", "https://evil.example"),
            ]),
            headers(&[("host", "127.0.0.1:8080"), ("origin", "null")]),
        ] {
            assert!(!loopback_browser_context(&bad), "{bad:?}");
        }
    }

    /// A reqwest client for tests. reqwest is on `rustls-no-provider`, so
    /// building a client panics unless the process-default crypto provider is
    /// installed first (these tests don't go through `main`).
    fn test_client() -> reqwest::Client {
        crate::http::ensure_crypto_provider();
        reqwest::Client::new()
    }

    #[test]
    fn token_compare_matches_exact_values_only() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secreu"));
        assert!(!constant_time_eq("secret", "secret-longer"));
        assert!(!constant_time_eq("secret-longer", "secret"));
    }

    #[test]
    fn staged_session_cumulative_caps_cover_every_operation_dimension() {
        let cases = [
            ServeStageTotals {
                commits: oak_core::protocol::STAGED_OPERATION_MAX_COMMITS + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                trees: oak_core::protocol::STAGED_MAX_TREE_OBJECTS + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                direct_tree_entries: oak_core::protocol::STAGED_MAX_DIRECT_TREE_ENTRIES + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                resolved_manifest_entries: oak_core::protocol::STAGED_MAX_RESOLVED_MANIFEST_ENTRIES
                    + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                file_changes: oak_core::protocol::STAGED_MAX_FILE_CHANGES + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                canonical_metadata_bytes: oak_core::protocol::STAGED_MAX_CANONICAL_METADATA_BYTES
                    + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                expanded_path_bytes: oak_core::protocol::STAGED_MAX_EXPANDED_PATH_BYTES + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                chunk_refs: oak_core::protocol::STAGED_MAX_CHUNK_REFS + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                blobs: oak_core::protocol::STAGED_MAX_BLOBS + 1,
                ..ServeStageTotals::default()
            },
            ServeStageTotals {
                declared_blob_bytes: oak_core::protocol::STAGED_MAX_DECLARED_BLOB_BYTES + 1,
                ..ServeStageTotals::default()
            },
        ];
        for totals in cases {
            assert!(validate_stage_operation_totals(&totals, false).is_err());
        }
    }

    #[test]
    fn completed_session_tombstones_outlive_active_receipts_then_expire() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let now = Utc::now().timestamp();
        let stage_id = "completed-session-0123456789abcdef".to_string();
        let mut sessions = HashMap::from([(
            stage_id.clone(),
            ServeStageSession {
                branch: "main".to_string(),
                updated_at: now - STAGED_SESSION_TTL_SECS - 1,
                state: ServeStageState::Completed,
                completed_target: Some("ab".repeat(32)),
                ..ServeStageSession::default()
            },
        )]);
        store_stage_sessions(&repo, &sessions).unwrap();
        assert!(load_active_stage_sessions(&repo)
            .unwrap()
            .contains_key(&stage_id));

        sessions.get_mut(&stage_id).unwrap().updated_at =
            now - oak_core::protocol::STAGED_COMPLETED_TOMBSTONE_TTL_SECS - 1;
        store_stage_sessions(&repo, &sessions).unwrap();
        assert!(!load_active_stage_sessions(&repo)
            .unwrap()
            .contains_key(&stage_id));
    }

    #[test]
    fn completed_tombstone_retention_is_count_and_record_size_bounded() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let now = Utc::now().timestamp();
        let large_membership: HashSet<String> =
            (0..10_000).map(|index| format!("{index:064x}")).collect();
        let mut large = ServeStageSession {
            branch: "main".to_string(),
            branch_identity: "ab".repeat(32),
            expected_head: Some("cd".repeat(32)),
            totals: ServeStageTotals {
                commits: 10_000,
                trees: 10_000,
                blobs: 10_000,
                chunk_refs: 10_000,
                ..ServeStageTotals::default()
            },
            manifest_roots: large_membership.clone(),
            commits: large_membership.clone(),
            legacy_trees: large_membership.clone(),
            legacy_blobs: large_membership.clone(),
            legacy_chunks: large_membership,
            ..ServeStageSession::default()
        };
        assert!(serde_json::to_vec(&large).unwrap().len() > 1024 * 1024);
        compact_completed_stage_session(&mut large, "ef".repeat(32), now);
        assert!(serde_json::to_vec(&large).unwrap().len() < 512);

        let mut sessions = HashMap::new();
        for index in 0..(MAX_COMPLETED_STAGE_TOMBSTONES + 50) {
            sessions.insert(
                format!("completed-{index:04}-0123456789abcdef"),
                ServeStageSession {
                    branch: "main".to_string(),
                    branch_identity: "ab".repeat(32),
                    expected_head: Some("cd".repeat(32)),
                    updated_at: now - index as i64,
                    state: ServeStageState::Completed,
                    completed_target: Some("ef".repeat(32)),
                    ..ServeStageSession::default()
                },
            );
        }
        store_stage_sessions(&repo, &sessions).unwrap();
        let retained = load_active_stage_sessions(&repo).unwrap();
        assert_eq!(retained.len(), MAX_COMPLETED_STAGE_TOMBSTONES);
        assert!(retained.values().all(|session| {
            serde_json::to_vec(session).unwrap().len() < 512
                && session.commits.is_empty()
                && session.legacy_trees.is_empty()
                && session.legacy_blobs.is_empty()
                && session.legacy_chunks.is_empty()
                && session.manifest_roots.is_empty()
                && session.totals == ServeStageTotals::default()
        }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_refuses_non_loopback_without_token() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(dir.path().join("data"), "0.0.0.0".parse().unwrap(), 0, None)
            .await
            .expect_err("non-loopback bind without token must fail before listening");

        assert!(
            err.to_string().contains("non-loopback"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_rejects_empty_token_before_listening() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            dir.path().join("data"),
            "0.0.0.0".parse().unwrap(),
            0,
            Some("  ".to_string()),
        )
        .await
        .expect_err("empty token must not count as public-bind protection");

        assert!(
            err.to_string().contains("must not be empty"),
            "unexpected error: {err}"
        );
    }

    /// Spin the real router on an ephemeral port; returns its base URL.
    async fn spawn_server(root: PathBuf) -> String {
        spawn_server_with_token(root, None).await
    }

    async fn spawn_server_with_token(root: PathBuf, token: Option<&str>) -> String {
        resume_mapping_proof_workers(root.clone()).await.unwrap();
        let state = ServeState::new(root, token.map(str::to_string));
        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[test]
    fn cli_auth_callback_allows_only_loopback_origins() {
        for (callback, origin) in [
            ("http://127.0.0.1:4321", "http://127.0.0.1:4321"),
            ("http://127.0.0.1:4321/", "http://127.0.0.1:4321"),
            ("http://localhost:65535", "http://localhost:65535"),
        ] {
            assert_eq!(
                cli_auth_callback(callback, "st"),
                Ok(Some(origin.to_string())),
                "{callback}"
            );
        }
        assert_eq!(cli_auth_callback("", ""), Ok(None), "the manual flow");
        for callback in [
            "https://127.0.0.1:4321",
            "HTTP://127.0.0.1:4321",
            "//127.0.0.1:4321",
            "http://127.0.0.1",
            "http://127.0.0.1:",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            "http://127.0.0.1:+80",
            "http://127.0.0.1:4321/steal",
            "http://127.0.0.1:4321?x=1",
            "http://127.0.0.1:4321#x",
            "http://127.0.0.1:4321@evil.example",
            "http://user@127.0.0.1:4321",
            "http://127.0.0.1.evil.example:4321",
            "http://localhost.evil.example:4321",
            "http://evil.example:4321",
            "http://[::1]:4321",
            "javascript:alert(1)",
        ] {
            assert!(
                cli_auth_callback(callback, "st").is_err(),
                "{callback} must be refused"
            );
        }
        assert!(
            cli_auth_callback("http://127.0.0.1:4321", "").is_err(),
            "a callback without its state can't complete a login"
        );
    }

    /// POST the `oak login` form without following the redirect, so the test
    /// sees exactly where the server sends the browser.
    async fn cli_auth_post(base: &str, fields: &[(&str, &str)]) -> reqwest::Response {
        crate::http::ensure_crypto_provider();
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .post(format!("{base}/cli-auth"))
            .form(fields)
            .send()
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_auth_redirects_to_loopback_only_with_the_right_token() {
        let temp = tempfile::TempDir::new().unwrap();
        let (token_root, open_root) = (temp.path().join("token"), temp.path().join("open"));
        std::fs::create_dir_all(&token_root).unwrap();
        std::fs::create_dir_all(&open_root).unwrap();
        let base = spawn_server_with_token(token_root, Some("s3cret")).await;
        let callback = "http://127.0.0.1:4321";
        let page_url = |callback: &str| {
            format!(
                "{base}/cli-auth?callback={}&state=a%22b",
                urlencoding::encode(callback)
            )
        };

        // The page loads without a bearer token; the API beside it doesn't.
        let page = test_client().get(page_url(callback)).send().await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()["cache-control"], "no-store");
        let html = page.text().await.unwrap();
        assert!(
            html.contains(r#"name="callback" value="http://127.0.0.1:4321""#),
            "{html}"
        );
        assert!(html.contains(r#"name="state" value="a&quot;b""#), "{html}");
        assert_eq!(
            get_json(format!("{base}/api/whoami")).await.0,
            StatusCode::UNAUTHORIZED
        );

        // A wrong token re-renders the form, keeping the name, and goes nowhere.
        let wrong = cli_auth_post(
            &base,
            &[
                ("token", "s3cre"),
                ("username", "alice"),
                ("callback", callback),
                ("state", "st"),
            ],
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert!(wrong.headers().get("location").is_none());
        let html = wrong.text().await.unwrap();
        assert!(html.contains("match this server"), "{html}");
        assert!(html.contains(r#"value="alice""#), "{html}");
        assert!(!html.contains("s3cret"), "{html}");

        // The right token sends the browser back to the CLI's listener with
        // the three fields `oak login`'s `handle_callback` reads.
        let redirected = cli_auth_post(
            &base,
            &[
                ("token", "s3cret"),
                ("username", " alice smith "),
                ("callback", callback),
                ("state", "a b&c"),
            ],
        )
        .await;
        assert_eq!(redirected.status(), StatusCode::SEE_OTHER);
        assert_eq!(redirected.headers()["cache-control"], "no-store");
        assert_eq!(
            redirected.headers()["location"],
            "http://127.0.0.1:4321/?token=s3cret&username=alice%20smith&state=a%20b%26c"
        );
        let localhost = cli_auth_post(
            &base,
            &[
                ("token", "s3cret"),
                ("username", "bob"),
                ("callback", "http://localhost:9/"),
                ("state", "st"),
            ],
        )
        .await;
        assert_eq!(
            localhost.headers()["location"],
            "http://localhost:9/?token=s3cret&username=bob&state=st"
        );

        // Callbacks off loopback are refused even with the right token, and
        // the page won't render a form that would post toward them.
        for evil in [
            "http://evil.example:4321",
            "http://127.0.0.1:4321@evil.example",
            "https://127.0.0.1:4321",
        ] {
            let refused = cli_auth_post(
                &base,
                &[
                    ("token", "s3cret"),
                    ("username", "alice"),
                    ("callback", evil),
                    ("state", "st"),
                ],
            )
            .await;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{evil}");
            assert!(refused.headers().get("location").is_none(), "{evil}");
            assert!(!refused.text().await.unwrap().contains("s3cret"), "{evil}");
            let page = test_client().get(page_url(evil)).send().await.unwrap();
            assert_eq!(page.status(), StatusCode::BAD_REQUEST, "{evil}");
        }

        // A ':' in the name would split the manual code in the wrong place.
        let bad_name = cli_auth_post(
            &base,
            &[
                ("token", "s3cret"),
                ("username", "a:b"),
                ("callback", callback),
                ("state", "st"),
            ],
        )
        .await;
        assert_eq!(bad_name.status(), StatusCode::BAD_REQUEST);
        assert!(bad_name.headers().get("location").is_none());

        // No callback is the manual flow: show the code to paste back.
        let manual = cli_auth_post(&base, &[("token", "s3cret"), ("username", "alice")]).await;
        assert_eq!(manual.status(), StatusCode::OK);
        assert!(manual
            .text()
            .await
            .unwrap()
            .contains("<pre>alice:s3cret</pre>"));

        // An open server has nothing to log in to.
        let open = spawn_server(open_root).await;
        let page = test_client()
            .get(format!("{open}/cli-auth"))
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert!(page.text().await.unwrap().contains("No login needed"));
        let submitted = cli_auth_post(
            &open,
            &[
                ("token", "anything"),
                ("username", "alice"),
                ("callback", callback),
                ("state", "st"),
            ],
        )
        .await;
        assert!(submitted.headers().get("location").is_none());
        assert!(submitted.text().await.unwrap().contains("No login needed"));
    }

    /// Seed `oak/oak` with one branch holding one commit, mirroring a repo
    /// that has already received a real push. Returns the branch head.
    fn seed_branch(root: &Path, branch: &str, desc: &str) -> Hash {
        let repo = open_for_write(root, "oak", "oak").unwrap();
        repo.store_branch(&Branch::new(
            branch.to_string(),
            Some(desc.to_string()),
            Some("main".to_string()),
        ))
        .unwrap();
        let manifest_hash = repo.put_manifest(Vec::new()).unwrap();
        let commit = Commit::new(
            branch.to_string(),
            None,
            None,
            manifest_hash,
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        let head = commit.hash.clone();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head(branch, &head).unwrap();
        repo.set_head(&head).unwrap();
        head
    }

    fn metadata_only_push(branch: &str, desc: &str) -> PushRequest {
        metadata_only_push_with_status(branch, desc, "open", None)
    }

    fn metadata_only_push_with_status(
        branch: &str,
        desc: &str,
        status: &str,
        close_reason: Option<&str>,
    ) -> PushRequest {
        PushRequest {
            expected_head: None,
            expected_branch_head: None,
            force: false,
            branch: Some(BranchPushData {
                name: branch.to_string(),
                description: Some(desc.to_string()),
                parent_branch: Some("main".to_string()),
                status: status.to_string(),
                created_at: Utc::now().to_rfc3339(),
                close_reason: close_reason.map(str::to_string),
            }),
            commits: Vec::new(),
            blobs: Vec::new(),
            trees: Vec::new(),
        }
    }

    fn staged_request(
        commits: Vec<CommitData>,
        trees: Vec<oak_core::protocol::TreeData>,
        blobs: Vec<BlobData>,
    ) -> StagedPushRequest {
        StagedPushRequest {
            stage_id: "0123456789abcdef0123456789abcdef".to_string(),
            expected_branch_head: None,
            branch: BranchPushData {
                name: "main".to_string(),
                description: Some("main".to_string()),
                parent_branch: None,
                status: "open".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                close_reason: None,
            },
            finalize: false,
            force: false,
            target_head: None,
            commits,
            blobs,
            trees,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_force_rewrite_preserves_the_expected_head_cas() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        repo.store_branch(&Branch::new("main".to_string(), None, None))
            .unwrap();
        let boundary = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            Some("published boundary".to_string()),
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        repo.store_commit(&boundary).unwrap();
        repo.set_branch_head("main", &boundary.hash).unwrap();
        let rewritten = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            Some("deliberate rewrite".to_string()),
            Vec::new(),
            Utc::now() + chrono::Duration::seconds(1),
        )
        .unwrap();

        let base = spawn_server(root).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");
        let mut stage = staged_request(vec![commit_to_wire(&rewritten)], Vec::new(), Vec::new());
        stage.expected_branch_head = Some(boundary.hash.to_string());
        stage.force = true;
        let response = test_client()
            .post(&endpoint)
            .json(&stage)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let mut finalize = staged_request(Vec::new(), Vec::new(), Vec::new());
        finalize.expected_branch_head = Some(boundary.hash.to_string());
        finalize.force = true;
        finalize.finalize = true;
        finalize.target_head = Some(rewritten.hash.to_string());
        let response = test_client()
            .post(&endpoint)
            .json(&finalize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(rewritten.hash.clone())
        );

        let rejected = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            Some("unforced rewrite".to_string()),
            Vec::new(),
            Utc::now() + chrono::Duration::seconds(2),
        )
        .unwrap();
        let mut unforced = staged_request(vec![commit_to_wire(&rejected)], Vec::new(), Vec::new());
        unforced.stage_id = "fedcba9876543210fedcba9876543210".to_string();
        unforced.expected_branch_head = Some(rewritten.hash.to_string());
        let response = test_client()
            .post(&endpoint)
            .json(&unforced)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let mut unforced_finalize = staged_request(Vec::new(), Vec::new(), Vec::new());
        unforced_finalize.stage_id = unforced.stage_id.clone();
        unforced_finalize.expected_branch_head = Some(rewritten.hash.to_string());
        unforced_finalize.finalize = true;
        unforced_finalize.target_head = Some(rejected.hash.to_string());
        let response = test_client()
            .post(&endpoint)
            .json(&unforced_finalize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(rewritten.hash.clone())
        );

        unforced_finalize.force = true;
        let response = test_client()
            .post(&endpoint)
            .json(&unforced_finalize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(rewritten.hash));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_staged_request_does_not_create_a_repository() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let base = spawn_server(root.clone()).await;
        let missing_parent = Hash("ab".repeat(32));
        let orphan = Commit::with_timestamp(
            "main".to_string(),
            Some(missing_parent),
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        let response = test_client()
            .post(format!("{base}/api/oak/fresh/push/staged-v1"))
            .json(&staged_request(
                vec![commit_to_wire(&orphan)],
                vec![],
                vec![],
            ))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_client_error());
        assert!(!root.join("oak/fresh.oakdb").exists());

        let response = test_client()
            .get(format!("{base}/api/oak/fresh"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!root.join("oak/fresh.oakdb").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_v1_proof_reserves_exact_mapping_without_publishing_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let left = b"abc".to_vec();
        let right = b"def".to_vec();
        let whole = b"abcdef".to_vec();
        let left_hash = hash_bytes(&left);
        let right_hash = hash_bytes(&right);
        let whole_hash = hash_bytes(&whole);
        repo.store_chunk(&left_hash, &left).unwrap();
        repo.store_chunk(&right_hash, &right).unwrap();
        repo.store_chunk(&whole_hash, &whole).unwrap();
        let base = spawn_server(root).await;

        let proof_chunks = vec![
            oak_core::protocol::BlobProofChunk {
                hash: left_hash.to_string(),
                offset: 0,
                size: 3,
            },
            oak_core::protocol::BlobProofChunk {
                hash: right_hash.to_string(),
                offset: 3,
                size: 3,
            },
        ];
        let proof_descriptor = oak_core::protocol::BlobProofDescriptor {
            hash: whole_hash.to_string(),
            size: 6,
            mapping_digest: oak_core::protocol::blob_mapping_digest(&proof_chunks),
            total_chunks: 2,
        };

        let response = test_client()
            .post(format!("{base}/api/oak/oak/blobs/proofs/async-v1"))
            .json(&BlobProofRequest {
                blobs: vec![proof_descriptor.clone()],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let created: BlobProofResponse = response.json().await.unwrap();
        let proof_token = created.mapping_proof_job.unwrap().token;

        let duplicate_create = test_client()
            .post(format!("{base}/api/oak/oak/blobs/proofs/async-v1"))
            .json(&BlobProofRequest {
                blobs: vec![proof_descriptor],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(duplicate_create.status(), StatusCode::ACCEPTED);
        let duplicate: BlobProofResponse = duplicate_create.json().await.unwrap();
        assert_eq!(duplicate.mapping_proof_job.unwrap().token, proof_token);

        let mapping_url = format!("{base}/api/oak/oak/blobs/proofs/{proof_token}/mappings");
        let pages = BlobProofPagesRequest {
            pages: vec![oak_core::protocol::BlobProofMappingPage {
                blob_index: 0,
                first_chunk_index: 0,
                chunks: proof_chunks,
            }],
        };
        let uploaded = test_client()
            .put(&mapping_url)
            .json(&BlobProofPagesRequest {
                pages: pages.pages.clone(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(uploaded.status(), StatusCode::OK);
        let replayed = test_client()
            .put(&mapping_url)
            .json(&pages)
            .send()
            .await
            .unwrap();
        assert_eq!(replayed.status(), StatusCode::OK);
        let conflicting = test_client()
            .put(&mapping_url)
            .json(&BlobProofPagesRequest {
                pages: vec![oak_core::protocol::BlobProofMappingPage {
                    blob_index: 0,
                    first_chunk_index: 0,
                    chunks: vec![oak_core::protocol::BlobProofChunk {
                        hash: whole_hash.to_string(),
                        offset: 0,
                        size: 3,
                    }],
                }],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(conflicting.status(), StatusCode::CONFLICT);

        let finalize_url = format!("{base}/api/oak/oak/blobs/proofs/{proof_token}/finalize");
        let response = test_client()
            .post(&finalize_url)
            .json(&BlobProofFinalizeRequest {})
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let pending: BlobProofResponse = response.json().await.unwrap();
        assert_eq!(pending.mapping_proof_job.unwrap().token, proof_token);
        let duplicate_finalize = test_client()
            .post(&finalize_url)
            .json(&BlobProofFinalizeRequest {})
            .send()
            .await
            .unwrap();
        assert!(matches!(
            duplicate_finalize.status(),
            StatusCode::ACCEPTED | StatusCode::OK
        ));
        let mut proof = None;
        for _ in 0..100 {
            let response = test_client()
                .get(format!("{base}/api/oak/oak/blobs/proofs/{proof_token}"))
                .send()
                .await
                .unwrap();
            if response.status() == StatusCode::OK {
                proof = Some(response.json::<BlobProofResponse>().await.unwrap());
                break;
            }
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let proof = proof.expect("background mapping proof should complete");
        assert_eq!(proof.verified, vec![whole_hash.to_string()]);
        assert_eq!(proof.proof_token.as_deref(), Some(proof_token.as_str()));
        let replayed_response = test_client()
            .post(&finalize_url)
            .json(&BlobProofFinalizeRequest {})
            .send()
            .await
            .unwrap();
        assert_eq!(replayed_response.status(), StatusCode::OK);
        let replayed: BlobProofResponse = replayed_response.json().await.unwrap();
        assert_eq!(replayed.proof_token.as_deref(), Some(proof_token.as_str()));
        let terminal_page_replay = test_client()
            .put(&mapping_url)
            .json(&pages)
            .send()
            .await
            .unwrap();
        assert_eq!(terminal_page_replay.status(), StatusCode::OK);
        let terminal_page_mismatch = test_client()
            .put(&mapping_url)
            .json(&BlobProofPagesRequest {
                pages: vec![oak_core::protocol::BlobProofMappingPage {
                    blob_index: 0,
                    first_chunk_index: 0,
                    chunks: vec![oak_core::protocol::BlobProofChunk {
                        hash: whole_hash.to_string(),
                        offset: 0,
                        size: 3,
                    }],
                }],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(terminal_page_mismatch.status(), StatusCode::CONFLICT);
        let polled: BlobProofResponse = test_client()
            .get(format!("{base}/api/oak/oak/blobs/proofs/{proof_token}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(polled.proof_token.as_deref(), Some(proof_token.as_str()));

        let unpublished: BlobCheckResponse = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![whole_hash.to_string()],
                require_verified_receipts: false,
                verify_content: true,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(unpublished.missing, vec![whole_hash.to_string()]);

        let chunk_refs = vec![
            ChunkRefData {
                hash: left_hash.to_string(),
                offset: 0,
                size: 3,
            },
            ChunkRefData {
                hash: right_hash.to_string(),
                offset: 3,
                size: 3,
            },
        ];
        let wrong_token = test_client()
            .post(format!("{base}/api/oak/oak/push/staged-v1"))
            .json(&staged_request(
                Vec::new(),
                Vec::new(),
                vec![BlobData {
                    hash: whole_hash.to_string(),
                    content: Vec::new(),
                    size: 6,
                    chunks: chunk_refs.clone(),
                    mapping_proof_token: Some("wrong".to_string()),
                }],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_token.status(), StatusCode::CONFLICT);

        let staged = test_client()
            .post(format!("{base}/api/oak/oak/push/staged-v1"))
            .json(&staged_request(
                Vec::new(),
                Vec::new(),
                vec![BlobData {
                    hash: whole_hash.to_string(),
                    content: Vec::new(),
                    size: 6,
                    chunks: chunk_refs,
                    mapping_proof_token: Some(proof_token),
                }],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(staged.status(), StatusCode::OK);

        let alternate = test_client()
            .post(format!("{base}/api/oak/oak/blobs/proofs/async-v1"))
            .json(&BlobProofRequest {
                blobs: vec![oak_core::protocol::BlobProofDescriptor {
                    hash: whole_hash.to_string(),
                    size: 6,
                    mapping_digest: oak_core::protocol::blob_mapping_digest(&[
                        oak_core::protocol::BlobProofChunk {
                            hash: whole_hash.to_string(),
                            offset: 0,
                            size: 6,
                        },
                    ]),
                    total_chunks: 1,
                }],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(alternate.status(), StatusCode::CONFLICT);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mapping_generation_race_is_a_fenced_terminal_conflict_and_fresh_request_can_retry() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let left = b"abc";
        let right = b"def";
        let whole = b"abcdef";
        let left_hash = hash_bytes(left);
        let right_hash = hash_bytes(right);
        let whole_hash = hash_bytes(whole);
        repo.store_chunk(&left_hash, left).unwrap();
        repo.store_chunk(&right_hash, right).unwrap();
        let desired_chunks = vec![
            BlobProofChunk {
                hash: left_hash.to_string(),
                offset: 0,
                size: 3,
            },
            BlobProofChunk {
                hash: right_hash.to_string(),
                offset: 3,
                size: 3,
            },
        ];
        let desired = BlobProofDescriptor {
            hash: whole_hash.to_string(),
            size: 6,
            mapping_digest: oak_core::protocol::blob_mapping_digest(&desired_chunks),
            total_chunks: 2,
        };
        let base = spawn_server(root).await;
        let create_url = format!("{base}/api/oak/oak/blobs/proofs/async-v1");
        let create_body = BlobProofRequest {
            blobs: vec![desired],
        };
        let created: BlobProofResponse = test_client()
            .post(&create_url)
            .json(&create_body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = created.mapping_proof_job.unwrap().token;
        test_client()
            .put(format!("{base}/api/oak/oak/blobs/proofs/{token}/mappings"))
            .json(&BlobProofPagesRequest {
                pages: vec![BlobProofMappingPage {
                    blob_index: 0,
                    first_chunk_index: 0,
                    chunks: desired_chunks,
                }],
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        // A concurrent writer installs a different valid segmentation after
        // this proof captured its base generation.
        repo.store_chunk(&whole_hash, whole).unwrap();
        repo.store_blob_chunks(
            &whole_hash,
            &[ChunkInfo {
                hash: whole_hash.clone(),
                offset: 0,
                length: 6,
            }],
        )
        .unwrap();

        let finalize_url = format!("{base}/api/oak/oak/blobs/proofs/{token}/finalize");
        assert_eq!(
            test_client()
                .post(&finalize_url)
                .json(&BlobProofFinalizeRequest {})
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let poll_url = format!("{base}/api/oak/oak/blobs/proofs/{token}");
        let conflict = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let response = test_client().get(&poll_url).send().await.unwrap();
                if response.status() == StatusCode::CONFLICT {
                    break response;
                }
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("generation conflict must become terminal");
        assert_eq!(
            conflict.json::<ErrorResponse>().await.unwrap().error,
            oak_core::protocol::MAPPING_PROOF_GENERATION_CONFLICT
        );
        for response in [
            test_client().get(&poll_url).send().await.unwrap(),
            test_client()
                .post(&finalize_url)
                .json(&BlobProofFinalizeRequest {})
                .send()
                .await
                .unwrap(),
            test_client()
                .post(&create_url)
                .json(&create_body)
                .send()
                .await
                .unwrap(),
        ] {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.json::<ErrorResponse>().await.unwrap().error,
                oak_core::protocol::MAPPING_PROOF_GENERATION_CONFLICT
            );
        }
        assert!(!repo
            .list_resumable_serve_mapping_proofs(Utc::now().timestamp() + 10_000)
            .unwrap()
            .contains(&token));

        // The newly canonical mapping is a distinct request identity and can
        // retry while the old conflict tombstone remains deterministic.
        let fresh_chunks = vec![BlobProofChunk {
            hash: whole_hash.to_string(),
            offset: 0,
            size: 6,
        }];
        let fresh: BlobProofResponse = test_client()
            .post(&create_url)
            .json(&BlobProofRequest {
                blobs: vec![BlobProofDescriptor {
                    hash: whole_hash.to_string(),
                    size: 6,
                    mapping_digest: oak_core::protocol::blob_mapping_digest(&fresh_chunks),
                    total_chunks: 1,
                }],
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let fresh_token = fresh.mapping_proof_job.unwrap().token;
        assert_ne!(fresh_token, token);
        test_client()
            .put(format!(
                "{base}/api/oak/oak/blobs/proofs/{fresh_token}/mappings"
            ))
            .json(&BlobProofPagesRequest {
                pages: vec![BlobProofMappingPage {
                    blob_index: 0,
                    first_chunk_index: 0,
                    chunks: fresh_chunks,
                }],
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        test_client()
            .post(format!(
                "{base}/api/oak/oak/blobs/proofs/{fresh_token}/finalize"
            ))
            .json(&BlobProofFinalizeRequest {})
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let fresh_poll = format!("{base}/api/oak/oak/blobs/proofs/{fresh_token}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let response = test_client().get(&fresh_poll).send().await.unwrap();
                if response.status() == StatusCode::OK {
                    let proof: BlobProofResponse = response.json().await.unwrap();
                    assert_eq!(proof.proof_token.as_deref(), Some(fresh_token.as_str()));
                    break;
                }
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fresh generation proof must complete deterministically");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_missing_proof_reverifies_same_request_after_content_repair() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let bytes = b"repaired proof content";
        let hash = hash_bytes(bytes);
        let chunk = BlobProofChunk {
            hash: hash.to_string(),
            offset: 0,
            size: bytes.len() as u32,
        };
        let descriptor = BlobProofDescriptor {
            hash: hash.to_string(),
            size: bytes.len() as u64,
            mapping_digest: oak_core::protocol::blob_mapping_digest(std::slice::from_ref(&chunk)),
            total_chunks: 1,
        };
        let create_url = format!("{base}/api/oak/oak/blobs/proofs/async-v1");
        let create_request = BlobProofRequest {
            blobs: vec![descriptor],
        };
        let created: BlobProofResponse = test_client()
            .post(&create_url)
            .json(&create_request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = created.mapping_proof_job.unwrap().token;
        let mapping_url = format!("{base}/api/oak/oak/blobs/proofs/{token}/mappings");
        let pages = BlobProofPagesRequest {
            pages: vec![oak_core::protocol::BlobProofMappingPage {
                blob_index: 0,
                first_chunk_index: 0,
                chunks: vec![chunk],
            }],
        };
        assert_eq!(
            test_client()
                .put(&mapping_url)
                .json(&pages)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let finalize_url = format!("{base}/api/oak/oak/blobs/proofs/{token}/finalize");
        assert_eq!(
            test_client()
                .post(&finalize_url)
                .json(&BlobProofFinalizeRequest {})
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let poll_url = format!("{base}/api/oak/oak/blobs/proofs/{token}");
        let missing = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let response = test_client().get(&poll_url).send().await.unwrap();
                if response.status() == StatusCode::OK {
                    break response.json::<BlobProofResponse>().await.unwrap();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(missing.missing, vec![hash.to_string()]);

        let unchanged: BlobProofResponse = test_client()
            .post(&create_url)
            .json(&create_request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(unchanged.missing, vec![hash.to_string()]);

        assert_eq!(
            test_client()
                .put(format!("{base}/api/oak/oak/chunks/{hash}"))
                .body(bytes.to_vec())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let restarted: BlobProofResponse = test_client()
            .post(&create_url)
            .json(&create_request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let restarted_job = restarted.mapping_proof_job.unwrap();
        assert_eq!(restarted_job.token, token);
        assert_eq!(restarted_job.status, "uploading");
        assert_eq!(
            test_client()
                .put(&mapping_url)
                .json(&pages)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            test_client()
                .post(&finalize_url)
                .json(&BlobProofFinalizeRequest {})
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let verified = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let response = test_client().get(&poll_url).send().await.unwrap();
                if response.status() == StatusCode::OK {
                    break response.json::<BlobProofResponse>().await.unwrap();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(verified.verified, vec![hash.to_string()]);
        assert_eq!(verified.proof_token.as_deref(), Some(token.as_str()));
    }

    #[test]
    fn mapping_proof_jobs_preserve_expired_running_work_for_lease_reclamation() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("proofs.oakdb")).unwrap();
        let now = Utc::now().timestamp();
        let descriptor = BlobProofDescriptor {
            hash: "a".repeat(64),
            size: 3,
            mapping_digest: "b".repeat(64),
            total_chunks: 1,
        };
        let job = |token: &str, status: &str, updated_at: i64| ServeMappingProofJob {
            token: token.to_string(),
            request_digest: format!("request-{token}"),
            status: status.to_string(),
            worker_token: None,
            lease_expires_at: None,
            created_at: updated_at,
            updated_at,
            descriptors: vec![descriptor.clone()],
            base_mapping_digests: vec![None],
            mappings: vec![BTreeMap::new()],
            verified: Vec::new(),
            missing: Vec::new(),
        };
        let mut live_leased = job("running-live", "running", now - 2 * 60 * 60);
        live_leased.worker_token = Some("live-worker".to_string());
        live_leased.lease_expires_at = Some(now + 30);
        let jobs = HashMap::from([
            (
                "pending-live".to_string(),
                job("pending-live", "uploading", now - 60 * 60 + 1),
            ),
            (
                "pending-expired".to_string(),
                job("pending-expired", "running", now - 60 * 60 - 1),
            ),
            (
                "complete-live".to_string(),
                job("complete-live", "complete", now - 24 * 60 * 60 + 1),
            ),
            (
                "complete-expired".to_string(),
                job("complete-expired", "complete", now - 24 * 60 * 60 - 1),
            ),
            ("running-live".to_string(), live_leased),
        ]);
        for job in jobs.values() {
            repo.create_serve_mapping_proof(job).unwrap();
        }

        assert!(repo
            .load_serve_mapping_proof_header("pending-live")
            .unwrap()
            .is_some());
        assert!(repo
            .load_serve_mapping_proof_header("pending-expired")
            .unwrap()
            .is_some());
        assert!(repo
            .load_serve_mapping_proof_header("complete-live")
            .unwrap()
            .is_some());
        assert!(repo
            .load_serve_mapping_proof_header("complete-expired")
            .unwrap()
            .is_none());
        assert!(repo
            .load_serve_mapping_proof_header("running-live")
            .unwrap()
            .is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_reclaims_expired_running_mapping_proof_and_fences_crashed_worker() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let bytes = b"resume after crash";
        let hash = hash_bytes(bytes);
        repo.store_chunk(&hash, bytes).unwrap();
        let chunk = BlobProofChunk {
            hash: hash.to_string(),
            offset: 0,
            size: bytes.len() as u32,
        };
        let now = Utc::now().timestamp();
        repo.create_serve_mapping_proof(&ServeMappingProofJob {
            token: "crashed-proof".to_string(),
            request_digest: "crashed-request".to_string(),
            status: "uploading".to_string(),
            worker_token: None,
            lease_expires_at: None,
            created_at: now - 300,
            updated_at: now - 300,
            descriptors: vec![BlobProofDescriptor {
                hash: hash.to_string(),
                size: bytes.len() as u64,
                mapping_digest: oak_core::protocol::blob_mapping_digest(std::slice::from_ref(
                    &chunk,
                )),
                total_chunks: 1,
            }],
            base_mapping_digests: vec![None],
            mappings: vec![BTreeMap::new()],
            verified: Vec::new(),
            missing: Vec::new(),
        })
        .unwrap();
        repo.store_serve_mapping_proof_pages(
            "crashed-proof",
            &[oak_core::protocol::BlobProofMappingPage {
                blob_index: 0,
                first_chunk_index: 0,
                chunks: vec![chunk],
            }],
            now - 300,
        )
        .unwrap();
        assert!(repo
            .claim_serve_mapping_proof("crashed-proof", "dead-worker", now - 200, now - 1)
            .unwrap());
        drop(repo);

        let base = spawn_server(root).await;
        let endpoint = format!("{base}/api/oak/oak/blobs/proofs/crashed-proof");
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let response = test_client().get(&endpoint).send().await.unwrap();
                if response.status() == StatusCode::OK {
                    break response.json::<BlobProofResponse>().await.unwrap();
                }
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup worker must reclaim the expired lease");
        assert_eq!(terminal.verified, vec![hash.to_string()]);
        assert_eq!(terminal.proof_token.as_deref(), Some("crashed-proof"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mapping_proof_create_accepts_exact_set_bounds_and_rejects_one_more_ref() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let request = |hash: String, total_chunks: u32| BlobProofRequest {
            blobs: vec![BlobProofDescriptor {
                hash,
                size: oak_core::protocol::MAPPING_PROOF_MAX_SET_BYTES,
                mapping_digest: "b".repeat(64),
                total_chunks,
            }],
        };

        let exact = test_client()
            .post(format!("{base}/api/oak/oak/blobs/proofs/async-v1"))
            .json(&request(
                "a".repeat(64),
                oak_core::protocol::MAPPING_PROOF_MAX_SET_CHUNK_REFS as u32,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(exact.status(), StatusCode::ACCEPTED);

        let over = test_client()
            .post(format!("{base}/api/oak/oak/blobs/proofs/async-v1"))
            .json(&request(
                "c".repeat(64),
                oak_core::protocol::MAPPING_PROOF_MAX_SET_CHUNK_REFS as u32 + 1,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(over.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mapping_proof_finalize_body_limit_is_exactly_four_kibibytes() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let endpoint = format!("{base}/api/oak/oak/blobs/proofs/unknown/finalize");
        let exact = format!(
            "{{}}{}",
            " ".repeat(oak_core::protocol::MAPPING_PROOF_FINALIZE_BODY_BYTES - 2)
        );
        let accepted = test_client()
            .post(&endpoint)
            .header("content-type", "application/json")
            .body(exact)
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::NOT_FOUND);

        let over = format!(
            "{{}}{}",
            " ".repeat(oak_core::protocol::MAPPING_PROOF_FINALIZE_BODY_BYTES - 1)
        );
        let rejected = test_client()
            .post(&endpoint)
            .header("content-type", "application/json")
            .body(over)
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_push_rejects_alternate_mapping_for_published_blob() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let bytes = b"abcdef".to_vec();
        let blob_hash = hash_bytes(&bytes);
        let tree = Tree::new(vec![oak_core::TreeEntry {
            name: "data.bin".to_string(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: blob_hash.clone(),
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            tree.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        let publish = PushRequest {
            expected_head: None,
            expected_branch_head: None,
            force: false,
            branch: Some(staged_request(Vec::new(), Vec::new(), Vec::new()).branch),
            commits: vec![commit_to_wire(&commit)],
            blobs: vec![BlobData {
                hash: blob_hash.to_string(),
                content: bytes.clone(),
                size: bytes.len() as u64,
                chunks: Vec::new(),
                mapping_proof_token: None,
            }],
            trees: vec![tree_to_wire(&tree)],
        };
        let response: PushResponse = test_client()
            .post(format!("{base}/api/oak/oak/push"))
            .json(&publish)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);

        let first = bytes[..3].to_vec();
        let second = bytes[3..].to_vec();
        let first_hash = hash_bytes(&first);
        let second_hash = hash_bytes(&second);
        for (hash, content) in [(&first_hash, &first), (&second_hash, &second)] {
            let response = test_client()
                .put(format!("{base}/api/oak/oak/chunks/{hash}"))
                .body(content.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let mut alternate = staged_request(
            Vec::new(),
            Vec::new(),
            vec![BlobData {
                hash: blob_hash.to_string(),
                content: Vec::new(),
                size: bytes.len() as u64,
                chunks: vec![
                    ChunkRefData {
                        hash: first_hash.to_string(),
                        offset: 0,
                        size: first.len() as u32,
                    },
                    ChunkRefData {
                        hash: second_hash.to_string(),
                        offset: first.len() as u64,
                        size: second.len() as u32,
                    },
                ],
                mapping_proof_token: None,
            }],
        );
        alternate.expected_branch_head = Some(commit.hash.to_string());
        let response = test_client()
            .post(format!("{base}/api/oak/oak/push/staged-v1"))
            .json(&alternate)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let check: BlobCheckResponse = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![blob_hash.to_string()],
                require_verified_receipts: false,
                verify_content: true,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(check.missing.is_empty());
        assert!(check.verified_content);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_abort_is_boundary_bound_and_idempotent_within_replay_window() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");
        let bytes = b"abandoned".to_vec();
        let blob = hash_bytes(&bytes);
        let stage = staged_request(
            Vec::new(),
            Vec::new(),
            vec![BlobData {
                hash: blob.to_string(),
                content: bytes,
                size: 9,
                chunks: Vec::new(),
                mapping_proof_token: None,
            }],
        );
        let response = test_client()
            .post(&endpoint)
            .json(&stage)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let abort_url = format!("{endpoint}/{}/abort", stage.stage_id);
        let abort = StagedAbortRequest {
            branch_name: stage.branch.name.clone(),
            expected_branch_head: stage.expected_branch_head.clone(),
        };
        for _ in 0..2 {
            let response: StagedAbortResponse = test_client()
                .post(&abort_url)
                .json(&abort)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(response.aborted);
            assert_eq!(response.state, "aborted");
        }
        let tombstone = load_active_stage_sessions(&repo)
            .unwrap()
            .remove(&stage.stage_id)
            .unwrap();
        assert_eq!(tombstone.state, ServeStageState::Aborted);
        assert!(tombstone.commits.is_empty());
        assert!(!repo.serve_stage_ids().unwrap().contains(&stage.stage_id));
        assert_eq!(tombstone.totals, ServeStageTotals::default());
        assert!(repo.get_branch_head("main").unwrap().is_none());

        let retry = test_client()
            .post(&endpoint)
            .json(&stage)
            .send()
            .await
            .unwrap();
        assert_eq!(retry.status(), StatusCode::CONFLICT);
        let hidden: BlobCheckResponse = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![blob.to_string()],
                require_verified_receipts: false,
                verify_content: false,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hidden.missing, vec![blob.to_string()]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalization_rejects_unreachable_session_objects_without_publishing_them() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");
        let bytes = b"orphan".to_vec();
        let orphan_blob = hash_bytes(&bytes);
        let stage = staged_request(
            Vec::new(),
            Vec::new(),
            vec![BlobData {
                hash: orphan_blob.to_string(),
                content: bytes,
                size: 6,
                chunks: Vec::new(),
                mapping_proof_token: None,
            }],
        );
        assert_eq!(
            test_client()
                .post(&endpoint)
                .json(&stage)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        let mut commit_stage = staged_request(vec![commit_to_wire(&commit)], vec![], vec![]);
        commit_stage.stage_id = stage.stage_id.clone();
        assert_eq!(
            test_client()
                .post(&endpoint)
                .json(&commit_stage)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let mut finalize = staged_request(Vec::new(), Vec::new(), Vec::new());
        finalize.stage_id = stage.stage_id;
        finalize.finalize = true;
        finalize.target_head = Some(commit.hash.to_string());
        let response = test_client()
            .post(&endpoint)
            .json(&finalize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(repo.get_branch_head("main").unwrap().is_none());
        let hidden: BlobCheckResponse = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![orphan_blob.to_string()],
                require_verified_receipts: false,
                verify_content: false,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hidden.missing, vec![orphan_blob.to_string()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn staged_v1_rejects_incomplete_closure_and_finalizes_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root.clone()).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");
        let timestamp = Utc::now();

        let missing_parent = Hash("ab".repeat(32));
        let orphan = Commit::with_timestamp(
            "main".to_string(),
            Some(missing_parent),
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
            timestamp,
        )
        .unwrap();
        let response = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![commit_to_wire(&orphan)],
                vec![],
                vec![],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&orphan.hash).unwrap());

        let missing_tree_hash = Hash("cd".repeat(32));
        let missing_tree_commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_tree_hash,
            "tester".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(1),
        )
        .unwrap();
        let response = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![commit_to_wire(&missing_tree_commit)],
                vec![],
                vec![],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&missing_tree_commit.hash).unwrap());

        let absent_blob = Hash("ef".repeat(32));
        let blob_tree = Tree::new(vec![oak_core::TreeEntry {
            name: "missing.bin".to_string(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: absent_blob,
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
        let missing_blob_commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            blob_tree.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(2),
        )
        .unwrap();
        let response = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![commit_to_wire(&missing_blob_commit)],
                vec![tree_to_wire(&blob_tree)],
                vec![],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&missing_blob_commit.hash).unwrap());
        assert!(repo.get_tree(&blob_tree.hash).unwrap().is_none());

        let chunk_bytes = b"abc".to_vec();
        let chunk_hash = hash_bytes(&chunk_bytes);
        repo.store_chunk(&chunk_hash, &chunk_bytes).unwrap();
        let malformed_tree = Tree::new(vec![oak_core::TreeEntry {
            name: "bad.bin".to_string(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: chunk_hash.clone(),
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
        let malformed_commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            malformed_tree.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(3),
        )
        .unwrap();
        let response = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![commit_to_wire(&malformed_commit)],
                vec![tree_to_wire(&malformed_tree)],
                vec![BlobData {
                    hash: chunk_hash.to_string(),
                    content: Vec::new(),
                    size: 3,
                    chunks: vec![ChunkRefData {
                        hash: chunk_hash.to_string(),
                        offset: 1,
                        size: 3,
                    }],
                    mapping_proof_token: None,
                }],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&malformed_commit.hash).unwrap());
        assert!(repo.get_tree(&malformed_tree.hash).unwrap().is_none());
        assert!(repo.get_blob(&chunk_hash).unwrap().is_none());

        let staged_bytes = b"pre-staged closure".to_vec();
        let staged_blob = hash_bytes(&staged_bytes);
        let staged_tree = Tree::new(vec![oak_core::TreeEntry {
            name: "ready.txt".to_string(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: staged_blob.clone(),
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![],
                vec![],
                vec![BlobData {
                    hash: staged_blob.to_string(),
                    content: staged_bytes.clone(),
                    size: staged_bytes.len() as u64,
                    chunks: vec![],
                    mapping_proof_token: None,
                }],
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![],
                vec![tree_to_wire(&staged_tree)],
                vec![],
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);
        // Repository initialization exposes canonical main metadata, but staging
        // must not publish any head or staged object before finalization.
        assert_eq!(
            repo.get_branch("main").unwrap().unwrap().status,
            BranchStatus::Open
        );
        assert!(repo.get_branch_head("main").unwrap().is_none());

        let staged = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            staged_tree.hash,
            "tester".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(4),
        )
        .unwrap();
        let unrelated = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "other".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(5),
        )
        .unwrap();
        repo.store_commit(&unrelated).unwrap();
        let mut premature_target = staged_request(vec![commit_to_wire(&staged)], vec![], vec![]);
        premature_target.target_head = Some(staged.hash.to_string());
        let response = test_client()
            .post(&endpoint)
            .json(&premature_target)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&staged.hash).unwrap());

        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![commit_to_wire(&staged)],
                vec![],
                vec![],
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);
        // Repository initialization exposes canonical main metadata, but staging
        // must not publish any head or staged object before finalization.
        assert_eq!(
            repo.get_branch("main").unwrap().unwrap().status,
            BranchStatus::Open
        );
        assert!(repo.get_branch_head("main").unwrap().is_none());

        let hidden_commits: CommitInfoResponse = test_client()
            .post(format!("{base}/api/oak/oak/commits/info"))
            .json(&CommitInfoRequest {
                hashes: vec![staged.hash.to_string()],
                metadata_only: true,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            hidden_commits.commits.is_empty(),
            "staged commits must not be visible through hash-addressed reads"
        );
        let hidden_blobs: BlobCheckResponse = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![staged_blob.to_string()],
                require_verified_receipts: false,
                verify_content: false,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hidden_blobs.missing, vec![staged_blob.to_string()]);
        let hidden_chunks: ChunkDownloadResponse = test_client()
            .post(format!("{base}/api/oak/oak/chunks/download"))
            .json(&ChunkDownloadRequest {
                hashes: vec![staged_blob.to_string()],
                chunk_batch_protocol: Some(oak_core::protocol::CHUNK_BATCH_PROTOCOL.to_string()),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            hidden_chunks.chunks.is_empty(),
            "staged chunks must not be visible before atomic finalization"
        );
        let hidden_pull: PullResponse = test_client()
            .get(format!("{base}/api/oak/oak/pull?branch_name=main"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            hidden_pull.commits.is_empty(),
            "branch pull must not expose commits before atomic finalization"
        );

        let mut unrelated_final = staged_request(vec![], vec![], vec![]);
        unrelated_final.finalize = true;
        unrelated_final.target_head = Some(unrelated.hash.to_string());
        let response = test_client()
            .post(&endpoint)
            .json(&unrelated_final)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(repo.get_branch_head("main").unwrap().is_none());

        let mut final_request = staged_request(vec![], vec![], vec![]);
        final_request.finalize = true;
        final_request.target_head = Some(staged.hash.to_string());
        let first = test_client().post(&endpoint).json(&final_request).send();
        let second = test_client().post(&endpoint).json(&final_request).send();
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let first_body = first.text().await.unwrap();
        let second = second.unwrap();
        let second_body = second.text().await.unwrap();
        let responses = [first_body.as_str(), second_body.as_str()];
        let is_winner = |body: &str| {
            serde_json::from_str::<PushResponse>(body)
                .is_ok_and(|response| response.success && response.message == "ok")
        };
        assert_eq!(
            responses.iter().filter(|body| is_winner(body)).count(),
            1,
            "concurrent finalizers must have exactly one transactional winner"
        );
        let replay: PushResponse = test_client()
            .post(&endpoint)
            .json(&final_request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(replay.success, "the exact lost-response retry must replay");
        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(staged.hash.clone())
        );
        let published_commits: CommitInfoResponse = test_client()
            .post(format!("{base}/api/oak/oak/commits/info"))
            .json(&CommitInfoRequest {
                hashes: vec![staged.hash.to_string()],
                metadata_only: true,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(published_commits.commits.len(), 1);
        let published_blobs: BlobCheckResponse = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![staged_blob.to_string()],
                require_verified_receipts: false,
                verify_content: true,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(published_blobs.missing.is_empty());
        assert!(published_blobs.verified_content);
        let sessions = load_active_stage_sessions(&repo).unwrap();
        let tombstone = sessions.get(&final_request.stage_id).unwrap();
        assert_eq!(tombstone.state, ServeStageState::Completed);
        assert!(tombstone.commits.is_empty());
        assert!(!repo
            .serve_stage_ids()
            .unwrap()
            .contains(&final_request.stage_id));
        assert!(tombstone.manifest_roots.is_empty());
        assert_eq!(tombstone.totals, ServeStageTotals::default());
        assert!(serde_json::to_vec(tombstone).unwrap().len() < 512);

        let mut altered_replay = final_request;
        altered_replay.branch.status = "closed".to_string();
        let response = test_client()
            .post(&endpoint)
            .json(&altered_replay)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_sessions_are_isolated_and_finalization_clears_only_its_owner() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root.clone()).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");
        let timestamp = Utc::now();
        let a = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "a".to_string(),
            None,
            Vec::new(),
            timestamp,
        )
        .unwrap();
        let b = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "b".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(1),
        )
        .unwrap();
        let steals_a = Commit::with_timestamp(
            "main".to_string(),
            Some(a.hash.clone()),
            None,
            Tree::empty_hash(),
            "b".to_string(),
            None,
            Vec::new(),
            timestamp + chrono::Duration::seconds(2),
        )
        .unwrap();

        let mut stage_a = staged_request(vec![commit_to_wire(&a)], vec![], vec![]);
        stage_a.stage_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&stage_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);

        let mut cross_session = staged_request(vec![commit_to_wire(&steals_a)], vec![], vec![]);
        cross_session.stage_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        let response = test_client()
            .post(&endpoint)
            .json(&cross_session)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&steals_a.hash).unwrap());

        let mut stage_b = staged_request(vec![commit_to_wire(&b)], vec![], vec![]);
        stage_b.stage_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&stage_b)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);

        let mut finalize_a = staged_request(vec![], vec![], vec![]);
        finalize_a.stage_id = stage_a.stage_id.clone();
        finalize_a.finalize = true;
        finalize_a.target_head = Some(a.hash.to_string());
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&finalize_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);

        let sessions = load_active_stage_sessions(&repo).unwrap();
        assert_eq!(
            sessions.get(&stage_a.stage_id).map(|session| session.state),
            Some(ServeStageState::Completed)
        );
        assert!(sessions.contains_key(&stage_b.stage_id));

        let mut stale_finalize_b = staged_request(vec![], vec![], vec![]);
        stale_finalize_b.stage_id = stage_b.stage_id.clone();
        stale_finalize_b.finalize = true;
        stale_finalize_b.target_head = Some(b.hash.to_string());
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&stale_finalize_b)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!response.success);
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(a.hash));
        assert!(load_active_stage_sessions(&repo)
            .unwrap()
            .contains_key(&stage_b.stage_id));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_sessions_enforce_the_per_repository_active_limit() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");

        for index in 0..oak_core::protocol::STAGED_MAX_ACTIVE_SESSIONS_PER_REPO {
            let mut request = staged_request(Vec::new(), Vec::new(), Vec::new());
            request.stage_id = format!("active-session-{index:02}-0123456789abcdef");
            let response = test_client()
                .post(&endpoint)
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let mut overflow = staged_request(Vec::new(), Vec::new(), Vec::new());
        overflow.stage_id = "active-session-overflow-0123456789abcdef".to_string();
        let response = test_client()
            .post(&endpoint)
            .json(&overflow)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_commit_file_modes_must_match_manifest_with_zero_writes() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root.clone()).await;
        let bytes = b"mode semantics".to_vec();
        let blob_hash = hash_bytes(&bytes);
        let tree = Tree::new(vec![oak_core::TreeEntry {
            name: "tool".to_string(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: blob_hash.clone(),
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            tree.hash.clone(),
            "tester".to_string(),
            None,
            vec![oak_core::FileChange {
                path: "tool".to_string(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(blob_hash.clone()),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Executable),
            }],
            Utc::now(),
        )
        .unwrap();
        let response = test_client()
            .post(format!("{base}/api/oak/oak/push/staged-v1"))
            .json(&staged_request(
                vec![commit_to_wire(&commit)],
                vec![tree_to_wire(&tree)],
                vec![BlobData {
                    hash: blob_hash.to_string(),
                    content: bytes,
                    size: 14,
                    chunks: Vec::new(),
                    mapping_proof_token: None,
                }],
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!repo.has_commit(&commit.hash).unwrap());
        assert!(repo.get_tree(&tree.hash).unwrap().is_none());
        assert!(repo.get_blob(&blob_hash).unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_object_only_session_revokes_trust_without_deleting_immutable_bytes() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root.clone()).await;
        let endpoint = format!("{base}/api/oak/oak/push/staged-v1");
        let bytes = b"expired session".to_vec();
        let blob_hash = hash_bytes(&bytes);
        let tree = Tree::new(vec![oak_core::TreeEntry {
            name: "orphan.txt".to_string(),
            kind: oak_core::TreeEntryKind::Blob,
            hash: blob_hash.clone(),
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
        let request = staged_request(
            Vec::new(),
            vec![tree_to_wire(&tree)],
            vec![BlobData {
                hash: blob_hash.to_string(),
                content: bytes,
                size: 15,
                chunks: Vec::new(),
                mapping_proof_token: None,
            }],
        );
        let response: PushResponse = test_client()
            .post(&endpoint)
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success);

        let mut sessions = load_active_stage_sessions(&repo).unwrap();
        sessions.get_mut(&request.stage_id).unwrap().updated_at =
            Utc::now().timestamp() - STAGED_SESSION_TTL_SECS - 1;
        store_stage_sessions(&repo, &sessions).unwrap();

        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            tree.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        let response = test_client()
            .post(&endpoint)
            .json(&staged_request(
                vec![commit_to_wire(&commit)],
                Vec::new(),
                Vec::new(),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(load_active_stage_sessions(&repo).unwrap().is_empty());
        assert!(repo.get_tree(&tree.hash).unwrap().is_some());
        assert!(verify_stored_blob(&repo, &blob_hash).unwrap());
        assert!(!repo.has_commit(&commit.hash).unwrap());
    }

    #[test]
    fn published_closure_scan_is_persisted_and_not_repeated_per_stage() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        repo.store_branch(&Branch::new("main".to_string(), None, None))
            .unwrap();
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head("main", &commit.hash).unwrap();

        let first = published_object_closure(&repo).unwrap();
        assert!(first.commits.contains(commit.hash.as_str()));
        assert!(repo
            .get_metadata(MetadataKey::ServePublishedIndex)
            .unwrap()
            .is_some());

        // Removing the row makes a rescan fail. A second lookup still
        // succeeds from the persisted monotonic index, proving staging does
        // not repeatedly charge the full published graph.
        let connection =
            rusqlite::Connection::open(repo_db_path(&root, "oak", "oak").unwrap()).unwrap();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        connection
            .execute(
                "UPDATE branch_heads SET head_hash = ?1 WHERE branch_name = 'main'",
                rusqlite::params!["ab".repeat(32)],
            )
            .unwrap();
        drop(connection);
        let cached = published_object_closure(&repo).unwrap();
        assert!(cached.commits.contains(commit.hash.as_str()));
    }

    #[test]
    fn legacy_inline_stage_receipts_move_into_the_table() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let now = chrono::Utc::now().timestamp();
        let (tree, blob, chunk) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        // The shape an older `oak serve` wrote: receipts inline in the header.
        repo.set_metadata(
            MetadataKey::StagedPushV1Sessions,
            &serde_json::json!({
                "active-stage-0123456789abcdef": {
                    "branch": "topic", "branch_identity": "x", "expected_head": null,
                    "updated_at": now, "state": "active",
                    "trees": [tree], "blobs": [blob],
                    "blob_mappings": {blob.clone(): "digest"}, "chunks": [chunk],
                },
                "done-stage-0123456789abcdef": {
                    "branch": "topic", "branch_identity": "x", "expected_head": null,
                    "updated_at": now, "state": "completed", "completed_target": tree,
                },
            })
            .to_string(),
        )
        .unwrap();
        let sessions = load_active_stage_sessions(&repo).unwrap();
        let staged = StageObjects {
            repo: &repo,
            stage_id: "active-stage-0123456789abcdef",
        };
        assert!(staged.tree(&tree));
        assert!(staged.blob(&blob));
        assert_eq!(
            staged.blob_mapping(&blob).unwrap().as_deref(),
            Some("digest")
        );
        assert!(staged.has(STAGE_CHUNK, &chunk));
        // Re-stored headers no longer carry the receipts.
        store_stage_sessions(&repo, &sessions).unwrap();
        let raw = repo
            .get_metadata(MetadataKey::StagedPushV1Sessions)
            .unwrap()
            .unwrap();
        assert!(!raw.contains(&blob), "{raw}");
        assert!(staged.blob(&blob));
        // Ending the session drops its receipts.
        let mut sessions = load_active_stage_sessions(&repo).unwrap();
        compact_aborted_stage_session(
            sessions.get_mut("active-stage-0123456789abcdef").unwrap(),
            now,
        );
        store_stage_sessions(&repo, &sessions).unwrap();
        assert!(!staged.blob(&blob));
        assert!(repo.serve_stage_ids().unwrap().is_empty());
    }

    #[test]
    fn legacy_published_closure_json_migrates_into_the_index() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let chunk = b"legacy chunk".to_vec();
        let chunk_hash = hash_bytes(&chunk);
        repo.store_chunk(&chunk_hash, &chunk).unwrap();
        let commit = "cd".repeat(32);
        // Written by an older `oak serve` (no chunk tracking yet).
        repo.set_metadata(
            MetadataKey::ServePublishedClosure,
            &serde_json::json!({
                "commits": [commit],
                "trees": [],
                "blobs": [],
                "chunks": [chunk_hash.to_string()],
            })
            .to_string(),
        )
        .unwrap();
        let published = published_object_closure(&repo).unwrap();
        assert!(published.commits.contains(&commit));
        assert!(published.chunks.contains(chunk_hash.as_str()));
        assert!(!published.commits.contains(&"ef".repeat(32)));
        assert!(repo
            .get_metadata(MetadataKey::ServePublishedClosure)
            .unwrap()
            .is_none());
        // A downgraded binary that writes the JSON again is folded back in.
        repo.set_metadata(
            MetadataKey::ServePublishedClosure,
            &serde_json::json!({"commits": ["ef".repeat(32)], "trees": [], "blobs": []})
                .to_string(),
        )
        .unwrap();
        let published = published_object_closure(&repo).unwrap();
        assert!(published.commits.contains(&"ef".repeat(32)));
        assert!(published.commits.contains(&commit));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bounded_chunk_download_links_binary_fetches_scoped_by_capability() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let content = b"published chunk bytes".to_vec();
        let hash = hash_bytes(&content);
        repo.store_chunk(&hash, &content).unwrap();
        let unpublished = b"not published".to_vec();
        let unpublished_hash = hash_bytes(&unpublished);
        repo.store_chunk(&unpublished_hash, &unpublished).unwrap();
        record_published_objects(&repo, [], [], []).unwrap();
        record_published_hashes(&repo, PUBLISHED_CHUNK, &[hash.to_string()]).unwrap();
        let base = spawn_server(root).await;

        let linked: ChunkDownloadResponse = test_client()
            .post(format!("{base}/api/oak/oak/chunks/download"))
            .json(&ChunkDownloadRequest {
                hashes: vec![hash.to_string(), unpublished_hash.to_string()],
                chunk_batch_protocol: Some(oak_core::protocol::CHUNK_BATCH_PROTOCOL.to_string()),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(linked.chunks.len(), 1);
        assert!(linked.chunks[0].content.is_none());
        let batch_url = linked.batch_url.expect("bounded clients get a batch URL");
        let chunk_url = linked.chunks[0].download_url.clone().unwrap();

        // The batch frames only published chunks, in the hosted format.
        let body = test_client()
            .post(&batch_url)
            .json(&serde_json::json!({
                "hashes": [hash.to_string(), unpublished_hash.to_string()]
            }))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(
            crate::commands::pull::decode_chunk_batch(&body).unwrap(),
            vec![(hash.to_string(), content.clone())]
        );
        let single = test_client().get(&chunk_url).send().await.unwrap();
        assert_eq!(single.status(), StatusCode::OK);
        assert_eq!(single.bytes().await.unwrap().to_vec(), content);

        // The capability is bound to its repository and can't be forged.
        let (_, token) = batch_url.split_once("?t=").unwrap();
        let forged = format!("{}.{}", token.split_once('.').unwrap().0, "0".repeat(64));
        for url in [
            format!("{base}/api/oak/oak/chunks/fetch?t={forged}"),
            format!("{base}/api/oak/other/chunks/fetch?t={token}"),
        ] {
            let response = test_client()
                .post(&url)
                .json(&serde_json::json!({ "hashes": [hash.to_string()] }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        // Clients that predate the bounded protocol keep inline content.
        let inline: ChunkDownloadResponse = test_client()
            .post(format!("{base}/api/oak/oak/chunks/download"))
            .json(&ChunkDownloadRequest {
                hashes: vec![hash.to_string()],
                chunk_batch_protocol: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(inline.batch_url.is_none());
        assert_eq!(
            inline.chunks[0].content.as_deref(),
            Some(content.as_slice())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auxiliary_endpoints_enforce_hosted_list_caps() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root).await;
        let hash = Blob::empty_hash().to_string();
        let response = test_client()
            .post(format!("{base}/api/oak/oak/blobs/check"))
            .json(&BlobCheckRequest {
                hashes: vec![hash.clone(); 33],
                require_verified_receipts: false,
                verify_content: true,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = test_client()
            .post(format!("{base}/api/oak/oak/chunks/check"))
            .json(&ChunkCheckRequest {
                hashes: vec![hash.clone(); 10_001],
                sizes: Some(vec![0; 10_001]),
                chunk_batch_protocol: Some("bounded_v1".to_string()),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Compatibility rollout: only clients declaring bounded_v1 opt in to
        // the new cap. Deployed clients omit the append-only field and retain
        // the legacy endpoint behavior while they are upgraded.
        let response = test_client()
            .post(format!("{base}/api/oak/oak/chunks/check"))
            .json(&ChunkCheckRequest {
                hashes: vec![hash.clone(); 40_000],
                sizes: None,
                chunk_batch_protocol: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = test_client()
            .post(format!("{base}/api/oak/oak/chunks/download"))
            .json(&ChunkDownloadRequest {
                hashes: vec![hash.clone(); 10_001],
                chunk_batch_protocol: Some("bounded_v1".to_string()),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = test_client()
            .post(format!("{base}/api/oak/oak/chunks/download"))
            .json(&ChunkDownloadRequest {
                hashes: vec![hash.clone(); 40_000],
                chunk_batch_protocol: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = test_client()
            .post(format!("{base}/api/oak/oak/chunks/uploaded"))
            .json(&ChunkUploadedRequest {
                hashes: (0..257)
                    .map(|_| oak_core::protocol::ChunkUploadedEntry {
                        hash: hash.clone(),
                        size: 0,
                    })
                    .collect(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let mut body = Vec::new();
        for _ in 0..257 {
            body.extend_from_slice(&(hash.len() as u32).to_be_bytes());
            body.extend_from_slice(hash.as_bytes());
            body.extend_from_slice(&0u32.to_be_bytes());
        }
        let response = test_client()
            .post(format!("{base}/api/oak/oak/chunks/batch"))
            .header("content-type", "application/octet-stream")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ordinary_push_keeps_legacy_more_than_one_thousand_commit_compatibility() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root.clone()).await;
        let timestamp = Utc::now();
        let mut parent = None;
        let mut commits = Vec::new();
        for index in 0..1_001 {
            let commit = Commit::with_timestamp(
                "feature".to_string(),
                parent,
                None,
                Tree::empty_hash(),
                "legacy".to_string(),
                Some(format!("commit {index}")),
                Vec::new(),
                timestamp + chrono::Duration::milliseconds(index),
            )
            .unwrap();
            parent = Some(commit.hash.clone());
            commits.push(commit_to_wire(&commit));
        }
        let tip = parent.unwrap();
        let request = PushRequest {
            expected_head: None,
            expected_branch_head: None,
            force: false,
            branch: Some(BranchPushData {
                name: "feature".to_string(),
                description: Some("legacy batch".to_string()),
                parent_branch: Some("main".to_string()),
                status: "open".to_string(),
                created_at: timestamp.to_rfc3339(),
                close_reason: None,
            }),
            commits,
            blobs: Vec::new(),
            trees: Vec::new(),
        };
        let response: PushResponse = test_client()
            .post(format!("{base}/api/oak/oak/push"))
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.success, "{}", response.message);
        assert_eq!(repo.get_branch_head("feature").unwrap(), Some(tip));
    }

    /// The `oak desc` sync shape: no commits, `expected_head: None`. Must be
    /// accepted (not "Conflict: remote head has changed"), must update the
    /// branch description, and must NOT move the branch head — the hosted
    /// server regressed on both halves of this at one point.
    #[tokio::test(flavor = "current_thread")]
    async fn metadata_only_push_updates_description_without_moving_head() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let head = seed_branch(&root, "feature-x", "old desc");
        let base = spawn_server(root.clone()).await;

        let resp: PushResponse = test_client()
            .post(format!("{base}/api/oak/oak/push"))
            .json(&metadata_only_push("feature-x", "new desc"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            resp.success,
            "metadata-only push rejected: {}",
            resp.message
        );

        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let br = repo.get_branch("feature-x").unwrap().unwrap();
        assert_eq!(br.description.as_deref(), Some("new desc"));
        assert_eq!(
            repo.get_branch_head("feature-x").unwrap(),
            Some(head),
            "a commit-less push must never move a branch head"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn push_rejects_mismatched_commit_hash() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let base = spawn_server(root.clone()).await;

        let commit = Commit::new(
            "feature-x".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        let mut wire = commit_to_wire(&commit);
        wire.hash = "d".repeat(64);
        let req = PushRequest {
            expected_head: None,
            expected_branch_head: None,
            force: false,
            branch: Some(BranchPushData {
                name: "feature-x".to_string(),
                description: Some("feature".to_string()),
                parent_branch: Some("main".to_string()),
                status: "open".to_string(),
                created_at: Utc::now().to_rfc3339(),
                close_reason: None,
            }),
            commits: vec![wire],
            blobs: Vec::new(),
            trees: Vec::new(),
        };

        let resp = test_client()
            .post(format!("{base}/api/oak/oak/push"))
            .json(&req)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err: ErrorResponse = resp.json().await.unwrap();
        assert!(
            err.error.contains("commit hash mismatch"),
            "unexpected error: {}",
            err.error
        );

        assert!(repo.get_commit(&commit.hash).unwrap().is_none());
        assert!(repo.get_branch("feature-x").unwrap().is_none());
    }

    /// `store_branch` is insert-if-absent; the push handler must still apply
    /// a changed description on every push, not only the first.
    #[tokio::test(flavor = "current_thread")]
    async fn repeated_metadata_pushes_upsert_the_description() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        seed_branch(&root, "feature-y", "v1");
        let base = spawn_server(root.clone()).await;

        let client = test_client();
        for desc in ["v2", "v3"] {
            let resp: PushResponse = client
                .post(format!("{base}/api/oak/oak/push"))
                .json(&metadata_only_push("feature-y", desc))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(
                resp.success,
                "push of desc {desc:?} rejected: {}",
                resp.message
            );
        }

        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let br = repo.get_branch("feature-y").unwrap().unwrap();
        assert_eq!(br.description.as_deref(), Some("v3"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn metadata_only_push_from_stale_open_client_does_not_reopen_closed_branch() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let head = seed_branch(&root, "feature-z", "old desc");
        {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            repo.update_branch_status("feature-z", BranchStatus::Closed)
                .unwrap();
        }
        let base = spawn_server(root.clone()).await;

        let resp: PushResponse = test_client()
            .post(format!("{base}/api/oak/oak/push"))
            .json(&metadata_only_push(
                "feature-z",
                "new desc from stale client",
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            resp.success,
            "metadata-only push rejected: {}",
            resp.message
        );

        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let br = repo.get_branch("feature-z").unwrap().unwrap();
        assert_eq!(
            br.description.as_deref(),
            Some("new desc from stale client")
        );
        assert_eq!(
            br.status,
            BranchStatus::Closed,
            "a stale desc sync must not reopen an already closed branch"
        );
        assert_eq!(
            repo.get_branch_head("feature-z").unwrap(),
            Some(head),
            "a stale desc sync must not move a closed branch head"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn metadata_only_push_can_close_open_branch() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let head = seed_branch(&root, "feature-close", "old desc");
        let base = spawn_server(root.clone()).await;

        let resp: PushResponse = test_client()
            .post(format!("{base}/api/oak/oak/push"))
            .json(&metadata_only_push_with_status(
                "feature-close",
                "closing desc",
                "closed",
                Some("stale"),
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            resp.success,
            "metadata-only close rejected: {}",
            resp.message
        );

        let repo = open_for_write(&root, "oak", "oak").unwrap();
        let br = repo.get_branch("feature-close").unwrap().unwrap();
        assert_eq!(br.description.as_deref(), Some("closing desc"));
        assert_eq!(br.status, BranchStatus::Closed);
        assert_eq!(br.close_reason, Some(CloseReason::Stale));
        assert_eq!(
            repo.get_branch_head("feature-close").unwrap(),
            Some(head),
            "a metadata-only close must not move the branch head"
        );
    }

    /// Seed `oak/oak` with a first-parent `main` chain of `len` commits (each
    /// commit's tree holds only its own `f{i}.txt`), a `side` branch commit
    /// merged into the last `main` commit, and a `feature` branch forked from
    /// `main`'s head with `feature_len` commits. Returns (main chain oldest
    /// first, side commit, feature chain oldest first).
    fn seed_history(root: &Path, len: usize, feature_len: usize) -> (Vec<Hash>, Hash, Vec<Hash>) {
        let repo = open_for_write(root, "oak", "oak").unwrap();
        repo.store_branch(&Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&Branch::new(
            "side".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.store_branch(&Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        let base = Utc::now() - chrono::Duration::hours(1);
        let mut tick = 0i64;
        let mut commit_on =
            |branch: &str, file: &str, parent: Option<Hash>, merge_parent: Option<Hash>| {
                let blob = repo
                    .put_blob(format!("{file} content").into_bytes())
                    .unwrap();
                let manifest = repo
                    .put_manifest(vec![oak_core::ManifestEntry {
                        path: file.to_string(),
                        blob_hash: blob,
                        mode: oak_core::FileMode::Regular,
                    }])
                    .unwrap();
                tick += 1;
                let commit = Commit::with_timestamp(
                    branch.to_string(),
                    parent,
                    merge_parent,
                    manifest,
                    "tester".to_string(),
                    None,
                    Vec::new(),
                    base + chrono::Duration::seconds(tick),
                )
                .unwrap();
                repo.store_commit(&commit).unwrap();
                commit.hash
            };
        let mut main = Vec::new();
        let mut side = None;
        for i in 0..len {
            let parent = main.last().cloned();
            if i + 1 == len {
                side = Some(commit_on("side", "side.txt", main.first().cloned(), None));
            }
            let merge_parent = if i + 1 == len { side.clone() } else { None };
            main.push(commit_on(
                "main",
                &format!("f{i}.txt"),
                parent,
                merge_parent,
            ));
        }
        let mut feature = Vec::new();
        for i in 0..feature_len {
            let parent = feature.last().or(main.last()).cloned();
            feature.push(commit_on("feature", &format!("feat{i}.txt"), parent, None));
        }
        let side = side.unwrap();
        repo.set_branch_head("main", main.last().unwrap()).unwrap();
        repo.set_branch_head("side", &side).unwrap();
        if let Some(head) = feature.last() {
            repo.set_branch_head("feature", head).unwrap();
        }
        repo.set_head(main.last().unwrap()).unwrap();
        (main, side, feature)
    }

    async fn pull_query(base: &str, query: &str) -> PullResponse {
        let response = test_client()
            .get(format!("{base}/api/oak/oak/pull{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "pull{query}");
        response.json().await.unwrap()
    }

    fn pulled_hashes(response: &PullResponse) -> Vec<String> {
        response.commits.iter().map(|c| c.hash.clone()).collect()
    }

    fn hex(hashes: &[Hash]) -> Vec<String> {
        hashes.iter().map(Hash::to_string).collect()
    }

    /// Hosted parity (oakspace `repos.rs` `shallow_clone_commits`): `depth=N`
    /// returns the newest N commits of the first-parent chain from the target
    /// head, oldest first, with only those commits' trees and blobs.
    #[tokio::test(flavor = "current_thread")]
    async fn pull_depth_returns_newest_first_parent_commits_like_hosted() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let (main, side, _) = seed_history(&root, 5, 0);
        let base = spawn_server(root).await;

        let full = pull_query(&base, "").await;
        assert_eq!(full.commits.len(), 5, "full clone returns the main chain");

        let shallow = pull_query(&base, "?depth=1").await;
        assert_eq!(pulled_hashes(&shallow), hex(&main[4..]));
        assert_eq!(shallow.head.as_deref(), Some(main[4].to_string().as_str()));
        let blob_count = shallow.blobs.len();
        assert_eq!(
            blob_count, 1,
            "a depth-1 response carries only the head snapshot's blobs"
        );
        assert!(
            shallow.branches.iter().any(|b| b.name == "main"),
            "branch metadata is unchanged by depth"
        );

        // First-parent walk: the merged-in side commit is never included,
        // and the result stays oldest-first so the head is written last.
        let two = pull_query(&base, "?depth=2").await;
        assert_eq!(pulled_hashes(&two), hex(&main[3..]));
        assert!(!pulled_hashes(&two).contains(&side.to_string()));

        // Deeper than history: the whole first-parent chain, nothing more.
        let deep = pull_query(&base, "?depth=50").await;
        assert_eq!(pulled_hashes(&deep), hex(&main));

        // depth=0 is "no limit" — identical to an unset depth.
        let zero = pull_query(&base, "?depth=0").await;
        assert_eq!(pulled_hashes(&zero), pulled_hashes(&full));
        assert_eq!(zero.blobs.len(), full.blobs.len());
        assert_eq!(zero.trees.len(), full.trees.len());

        // Hosted ignores `since` on the shallow path.
        let since = pull_query(&base, &format!("?depth=1&since={}", main[4])).await;
        assert_eq!(pulled_hashes(&since), hex(&main[4..]));
    }

    /// Hosted parity: a branch-selected shallow clone (`oak clone --shallow
    /// --branch B` sends `depth=1&branch_name=B`) walks from that branch's
    /// head, following the first parent across the fork into its parent.
    #[tokio::test(flavor = "current_thread")]
    async fn pull_depth_with_branch_name_walks_from_that_branch_head() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let (main, _, feature) = seed_history(&root, 3, 2);
        let base = spawn_server(root).await;

        let one = pull_query(&base, "?depth=1&branch_name=feature").await;
        assert_eq!(pulled_hashes(&one), hex(&feature[1..]));

        let three = pull_query(&base, "?depth=3&branch_name=feature").await;
        let mut expected = hex(&main[2..]);
        expected.extend(hex(&feature));
        assert_eq!(pulled_hashes(&three), expected);

        let missing = pull_query(&base, "?depth=1&branch_name=nope").await;
        assert!(missing.commits.is_empty());
    }

    // -----------------------------------------------------------------------
    // Collaboration surface: merge, rename, listings, integrity, raw
    // -----------------------------------------------------------------------

    /// Open a feature branch row parented on `main`, as a first push would.
    fn open_feature(repo: &SqliteRepository, name: &str, description: &str) {
        repo.store_branch(&Branch::new(
            name.to_string(),
            Some(description.to_string()),
            Some("main".to_string()),
        ))
        .unwrap();
    }

    /// Commit `files` as the whole tree of `branch` on top of `parent` and
    /// move the branch head there. Returns the commit hash.
    fn commit_tree(
        repo: &SqliteRepository,
        branch: &str,
        parent: Option<Hash>,
        files: &[(&str, &str)],
    ) -> Hash {
        let entries = files
            .iter()
            .map(|(path, content)| oak_core::ManifestEntry {
                path: path.to_string(),
                blob_hash: repo.put_blob(content.as_bytes().to_vec()).unwrap(),
                mode: oak_core::FileMode::Regular,
            })
            .collect();
        let manifest = repo.put_manifest(entries).unwrap();
        let commit = Commit::new(
            branch.to_string(),
            parent,
            None,
            manifest,
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head(branch, &commit.hash).unwrap();
        commit.hash
    }

    async fn post_json(
        url: String,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let request = test_client().post(url);
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        let response = request.send().await.unwrap();
        let status = response.status();
        (
            status,
            response.json().await.unwrap_or(serde_json::Value::Null),
        )
    }

    async fn get_json(url: String) -> (StatusCode, serde_json::Value) {
        let response = test_client().get(url).send().await.unwrap();
        let status = response.status();
        (
            status,
            response.json().await.unwrap_or(serde_json::Value::Null),
        )
    }

    async fn merge(base: &str, branch: &str) -> (StatusCode, serde_json::Value) {
        post_json(format!("{base}/api/oak/oak/branches/{branch}/merge"), None).await
    }

    async fn raw(base: &str, commit: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let response = test_client()
            .get(format!("{base}/api/oak/oak/raw/{commit}/{path}"))
            .send()
            .await
            .unwrap();
        (response.status(), response.bytes().await.unwrap().to_vec())
    }

    /// Every commit the server hands out must re-verify against its hash on
    /// the client, which hashes the branch label too.
    async fn assert_commits_verify(base: &str, hashes: &[String]) {
        let (status, info) = post_json(
            format!("{base}/api/oak/oak/commits/info"),
            Some(serde_json::json!({ "hashes": hashes })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let info: CommitInfoResponse = serde_json::from_value(info).unwrap();
        assert_eq!(info.commits.len(), hashes.len());
        for commit in &info.commits {
            oak_core::protocol::commit_data_to_core(commit)
                .unwrap_or_else(|error| panic!("commit {} does not verify: {error}", commit.hash));
        }
    }

    /// The first merge bootstraps an empty `main` from the branch; the next
    /// one squashes onto it. Both match hosted's receipt and commit shape.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_bootstraps_main_then_squashes_onto_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let first = {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "first", "  initial import  ");
            commit_tree(&repo, "first", None, &[("README.md", "hello\n")])
        };
        let base = spawn_server(root.clone()).await;

        let (status, receipt) = merge(&base, "first").await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["message"], "initial import");
        assert_eq!(receipt["merge_parent_hash"], first.to_string());
        assert!(
            receipt.get("parent_hash").is_none(),
            "bootstrap has no parent"
        );
        let main1 = receipt["commit_hash"].as_str().unwrap().to_string();

        let second = {
            let repo = open_existing(&root, "oak", "oak").unwrap();
            assert_eq!(
                repo.get_branch_head("main").unwrap().unwrap().as_str(),
                main1
            );
            assert_eq!(
                repo.get_branch("first").unwrap().unwrap().status,
                BranchStatus::Closed
            );
            let squash = repo.get_commit(&Hash(main1.clone())).unwrap().unwrap();
            assert_eq!(squash.branch_name, "main");
            assert_eq!(squash.author, "tester");
            open_feature(&repo, "second", "");
            commit_tree(
                &repo,
                "second",
                Some(Hash(main1.clone())),
                &[("README.md", "hello\n"), ("two.txt", "2\n")],
            )
        };
        let (status, receipt) = merge(&base, "second").await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["parent_hash"], main1);
        assert_eq!(receipt["merge_parent_hash"], second.to_string());
        assert_eq!(
            receipt["message"], "second",
            "empty description falls back to the name"
        );
        // Main hadn't moved since the fork, so the result is the branch tree.
        let repo = open_existing(&root, "oak", "oak").unwrap();
        let second_manifest = repo.get_commit(&second).unwrap().unwrap().manifest_hash;
        assert_eq!(receipt["manifest_hash"], second_manifest.to_string());
        let main2 = receipt["commit_hash"].as_str().unwrap().to_string();
        assert_commits_verify(&base, &[main1.clone(), main2.clone()]).await;

        let (status, branches) = get_json(format!("{base}/api/oak/oak/branches")).await;
        assert_eq!(status, StatusCode::OK);
        let rows = branches["branches"].as_array().unwrap();
        let row = |name: &str| rows.iter().find(|row| row["name"] == name).unwrap().clone();
        assert_eq!(row("main")["head"], main2);
        assert_eq!(row("first")["status"], "closed");
        assert_eq!(row("second")["status"], "closed");
        let (_, repo_info) = get_json(format!("{base}/api/oak/oak")).await;
        assert_eq!(repo_info["head"], main2);
    }

    /// Edits to different lines of one file merge cleanly server-side (hosted
    /// runs the same diffy merge); overlapping edits come back as a 409 with
    /// `conflict_paths` and leave the branch open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_text_merges_disjoint_edits_and_refuses_overlaps() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "seed", "seed");
            commit_tree(&repo, "seed", None, &[("notes.txt", "a\nb\nc\nd\ne\n")]);
        }
        let base = spawn_server(root.clone()).await;
        let (status, seeded) = merge(&base, "seed").await;
        assert_eq!(status, StatusCode::OK, "{seeded}");
        let fork = Hash(seeded["commit_hash"].as_str().unwrap().to_string());
        {
            let repo = open_existing(&root, "oak", "oak").unwrap();
            for (branch, content) in [
                ("top", "A\nb\nc\nd\ne\n"),
                ("bottom", "a\nb\nc\nd\nE\n"),
                ("clash", "a2\nb\nc\nd\ne\n"),
            ] {
                open_feature(&repo, branch, branch);
                commit_tree(&repo, branch, Some(fork.clone()), &[("notes.txt", content)]);
            }
        }
        assert_eq!(merge(&base, "top").await.0, StatusCode::OK);
        let (status, receipt) = merge(&base, "bottom").await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let main = receipt["commit_hash"].as_str().unwrap();
        let (status, bytes) = raw(&base, main, "notes.txt").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(bytes).unwrap(), "A\nb\nc\nd\nE\n");
        // The merged blob is new to the server and must be pullable.
        let pulled = pull_query(&base, "").await;
        assert!(pulled.commits.iter().any(|commit| commit.hash == main));

        let (status, conflict) = merge(&base, "clash").await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["conflict_paths"], serde_json::json!(["notes.txt"]));
        assert!(conflict["error"]
            .as_str()
            .unwrap()
            .contains("overlapping edits on both branches: notes.txt"));
        let repo = open_existing(&root, "oak", "oak").unwrap();
        assert_eq!(
            repo.get_branch("clash").unwrap().unwrap().status,
            BranchStatus::Open
        );
        assert_eq!(
            repo.get_branch_head("main").unwrap().unwrap().as_str(),
            main
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initialization_marker_and_ci_gate_bind_real_open_publications() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let head;
        {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "work", "work");
            open_feature(&repo, "headless-child", "inherits main, not empty");
            head = commit_tree(&repo, "work", None, &[("a.txt", "a\n")]);
        }
        let protected = spawn_server_with_token(root.clone(), Some("fixture-token")).await;
        assert_eq!(
            get_json(format!(
                "{protected}/api/oak/oak/ci/checks?branch=work&commit={head}"
            ))
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        let base = spawn_server(root.clone()).await;
        let (_, listing) = get_json(format!("{base}/api/oak/oak/branches")).await;
        let rows = listing["branches"].as_array().unwrap();
        assert_eq!(
            rows.iter().find(|b| b["name"] == "main").unwrap()["initialization_target"],
            true
        );
        assert_eq!(
            rows.iter().find(|b| b["name"] == "headless-child").unwrap()["initialization_target"],
            false
        );
        let (status, check) = get_json(format!(
            "{base}/api/oak/oak/ci/checks?branch=work&commit={head}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(check["state"], "no_runs");
        assert_eq!(check["gate_passed"], true);
        for branch in ["missing", "main", "headless-child"] {
            assert_ne!(
                get_json(format!(
                    "{base}/api/oak/oak/ci/checks?branch={branch}&commit={head}"
                ))
                .await
                .0,
                StatusCode::OK
            );
        }
        let stale = "ab".repeat(32);
        assert_ne!(
            get_json(format!(
                "{base}/api/oak/oak/ci/checks?branch=work&commit={stale}"
            ))
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(merge(&base, "work").await.0, StatusCode::OK);
        assert_ne!(
            get_json(format!(
                "{base}/api/oak/oak/ci/checks?branch=work&commit={head}"
            ))
            .await
            .0,
            StatusCode::OK
        );
        let (_, listing) = get_json(format!("{base}/api/oak/oak/branches")).await;
        assert_eq!(
            listing["branches"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["name"] == "main")
                .unwrap()["initialization_target"],
            false
        );
    }

    #[test]
    fn writable_repo_initializes_missing_main_without_overwriting_existing_state() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = repo_db_path(temp.path(), "oak", "oak").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        drop(SqliteRepository::open(&path).unwrap());
        let read = open_existing(temp.path(), "oak", "oak").unwrap();
        assert!(read.get_branch("main").unwrap().is_none());
        drop(read);
        let repo = open_for_write(temp.path(), "oak", "oak").unwrap();
        let main = repo.get_branch("main").unwrap().unwrap();
        assert_eq!(main.status, BranchStatus::Open);
        assert!(main.parent_branch.is_none());
        assert!(repo.get_branch_head("main").unwrap().is_none());
        let head = commit_tree(&repo, "main", None, &[("keep", "preserve\n")]);
        repo.update_branch_status("main", BranchStatus::Closed)
            .unwrap();
        let before = repo.get_branch("main").unwrap().unwrap();
        drop(repo);
        let reopened = open_for_write(temp.path(), "oak", "oak").unwrap();
        let after = reopened.get_branch("main").unwrap().unwrap();
        assert_eq!(after.status, BranchStatus::Closed);
        assert_eq!(after.created_at, before.created_at);
        assert_eq!(after.parent_branch, before.parent_branch);
        assert_eq!(reopened.get_branch_head("main").unwrap(), Some(head));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_refuses_unknown_closed_and_empty_branches() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "work", "work");
            commit_tree(&repo, "work", None, &[("a.txt", "a\n")]);
        }
        let base = spawn_server(root.clone()).await;
        assert_eq!(merge(&base, "missing").await.0, StatusCode::NOT_FOUND);
        let (status, receipt) = merge(&base, "work").await;
        assert_eq!(status, StatusCode::OK);
        let (status, again) = merge(&base, "work").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // The CLI recovers from exactly this wording.
        assert!(again["error"].as_str().unwrap().contains("already closed"));

        {
            let repo = open_existing(&root, "oak", "oak").unwrap();
            open_feature(&repo, "noop", "noop");
            commit_tree(
                &repo,
                "noop",
                Some(Hash(receipt["commit_hash"].as_str().unwrap().to_string())),
                &[("a.txt", "a\n")],
            );
        }
        let (status, noop) = merge(&base, "noop").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(noop["error"].as_str().unwrap().contains("no changes"));
        // `force=1` is accepted (it only bypasses a CI gate serve never has).
        let (status, _) = post_json(
            format!("{base}/api/oak/oak/branches/noop/merge?force=1"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A rename moves the branch, never its commits' labels: the label is
    /// hashed, so relabelled commits would stop verifying for other clones.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rename_keeps_commits_verifiable_and_is_replayed_through_pull() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let old_head = {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "taken", "taken");
            commit_tree(&repo, "taken", None, &[("t.txt", "t\n")]);
            open_feature(&repo, "old", "renamed work");
            commit_tree(&repo, "old", None, &[("o.txt", "o\n")])
        };
        let base = spawn_server(root.clone()).await;
        let rename = |from: &str, to: &str| {
            post_json(
                format!("{base}/api/oak/oak/branches/{from}/rename"),
                Some(serde_json::json!({ "new_name": to })),
            )
        };
        assert_eq!(rename("missing", "x").await.0, StatusCode::NOT_FOUND);
        assert_eq!(rename("old", "taken").await.0, StatusCode::CONFLICT);
        assert_eq!(rename("old", "main").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(rename("old", "has/slash").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(rename("main", "x").await.0, StatusCode::BAD_REQUEST);

        let (status, event) = rename("old", "new").await;
        assert_eq!(status, StatusCode::OK, "{event}");
        assert_eq!(event["id"], 1);
        assert_eq!(event["old_name"], "old");
        assert_eq!(event["new_name"], "new");
        assert!(event["renamed_at"].is_string());

        let repo = open_existing(&root, "oak", "oak").unwrap();
        assert!(repo.get_branch("old").unwrap().is_none());
        let row = repo.get_branch("new").unwrap().unwrap();
        assert_eq!(row.description.as_deref(), Some("renamed work"));
        assert_eq!(repo.get_branch_head("new").unwrap(), Some(old_head.clone()));
        assert_eq!(
            repo.get_commit(&old_head).unwrap().unwrap().branch_name,
            "old",
            "commit labels are immutable"
        );

        // Pulling the new name still ships the pre-rename commit, verifiably.
        let pulled = pull_query(&base, "?branch_name=new").await;
        assert_eq!(pulled_hashes(&pulled), vec![old_head.to_string()]);
        for commit in &pulled.commits {
            oak_core::protocol::commit_data_to_core(commit).unwrap();
        }
        assert_eq!(pulled.renames.len(), 1);
        assert!(pull_query(&base, "?branch_name=new&since_rename_id=1")
            .await
            .renames
            .is_empty());
        // A commit pushed after the rename joins the same history.
        let next = commit_tree(&repo, "new", Some(old_head.clone()), &[("o.txt", "o2\n")]);
        record_published_objects(&repo, [next.to_string()], [], []).unwrap();
        let pulled = pull_query(&base, &format!("?branch_name=new&since={old_head}")).await;
        assert_eq!(pulled_hashes(&pulled), vec![next.to_string()]);
        // A second rename chains through the log.
        assert_eq!(rename("new", "newer").await.0, StatusCode::OK);
        let pulled = pull_query(&base, "?branch_name=newer").await;
        assert_eq!(pulled_hashes(&pulled), hex(&[old_head, next]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn listings_whoami_and_ci_answer_like_hosted() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        seed_branch(&root, "topic", "topic");
        open_for_write(&root, "acme", "empty").unwrap();
        let base = spawn_server(root.clone()).await;

        let (status, repos) = get_json(format!("{base}/api/repos?sort=name")).await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<_> = repos["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{}/{}",
                    row["owner"].as_str().unwrap(),
                    row["name"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(names, vec!["acme/empty", "oak/oak"]);

        let (status, branches) = get_json(format!("{base}/api/oak/oak/branches")).await;
        assert_eq!(status, StatusCode::OK);
        let rows = branches["branches"].as_array().unwrap();
        let topic = rows.iter().find(|row| row["name"] == "topic").unwrap();
        assert_eq!(topic["status"], "open");
        let main = rows.iter().find(|row| row["name"] == "main").unwrap();
        assert_eq!(main["initialization_target"], true);
        assert!(main["head"].is_null());
        assert_eq!(
            get_json(format!("{base}/api/oak/nope/branches")).await.0,
            StatusCode::NOT_FOUND
        );

        // An open server must not 401 whoami: `oak finish` reads that as
        // "credentials required".
        let (status, me) = get_json(format!("{base}/api/whoami")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(me["username"], "oak-serve");

        let (status, runs) = get_json(format!("{base}/api/oak/oak/ci/runs?limit=50")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(runs, serde_json::json!([]));
        assert_eq!(
            get_json(format!("{base}/api/oak/nope/ci/runs")).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_admin_settings_delete_transfer_and_orgs() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        seed_branch(&root, "topic", "topic");
        let base = spawn_server(root.clone()).await;
        let client = test_client();

        // Created settings are stored and reported back.
        let created: serde_json::Value = client
            .post(format!("{base}/api/repos"))
            .json(&serde_json::json!({
                "name": "notes",
                "description": "team notes",
                "is_public": false,
                "organization_slug": "acme",
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created["is_public"], false);
        let (status, repo) = get_json(format!("{base}/api/acme/notes")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(repo["description"], "team notes");
        assert_eq!(repo["is_public"], false);
        assert!(repo["updated_at"].as_str().is_some());
        // Re-creating keeps the stored settings.
        client
            .post(format!("{base}/api/repos"))
            .json(&serde_json::json!({"name": "notes", "is_public": true, "organization_slug": "acme"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            get_json(format!("{base}/api/acme/notes")).await.1["is_public"],
            false
        );
        // Repos from before stored settings stay public.
        assert_eq!(
            get_json(format!("{base}/api/oak/oak")).await.1["is_public"],
            true
        );

        let patched: serde_json::Value = client
            .patch(format!("{base}/api/acme/notes/visibility"))
            .json(&serde_json::json!({"is_public": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(patched["is_public"], true);
        assert_eq!(
            get_json(format!("{base}/api/acme/notes")).await.1["is_public"],
            true
        );
        let missing = client
            .patch(format!("{base}/api/acme/nope/visibility"))
            .json(&serde_json::json!({"is_public": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Owners double as organizations.
        let (status, orgs) = get_json(format!("{base}/api/orgs")).await;
        assert_eq!(status, StatusCode::OK);
        let slugs: Vec<_> = orgs["organizations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|org| org["slug"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(slugs, vec!["acme", "oak"]);
        assert_eq!(
            get_json(format!("{base}/api/orgs/acme")).await.0,
            StatusCode::OK
        );
        assert_eq!(
            get_json(format!("{base}/api/orgs/ghost")).await.0,
            StatusCode::NOT_FOUND
        );
        let reserved = client
            .post(format!("{base}/api/repos"))
            .json(&serde_json::json!({"name": "x", "organization_slug": "orgs"}))
            .send()
            .await
            .unwrap();
        assert_eq!(reserved.status(), StatusCode::BAD_REQUEST);

        // Transfer moves history and settings; collisions are refused.
        let moved: serde_json::Value = client
            .post(format!("{base}/api/oak/oak/transfer"))
            .json(&serde_json::json!({"to_user": "zed"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(moved["owner"], "zed");
        assert_eq!(
            get_json(format!("{base}/api/oak/oak")).await.0,
            StatusCode::NOT_FOUND
        );
        let (status, branches) = get_json(format!("{base}/api/zed/oak/branches")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(branches["branches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "topic"));
        assert!(!root.join("oak").exists());
        open_for_write(&root, "acme", "oak").unwrap();
        let collide = client
            .post(format!("{base}/api/zed/oak/transfer"))
            .json(&serde_json::json!({"to_organization": "acme"}))
            .send()
            .await
            .unwrap();
        assert_eq!(collide.status(), StatusCode::CONFLICT);

        // Delete removes the database and its sidecars.
        let deleted: serde_json::Value = client
            .delete(format!("{base}/api/zed/oak"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(
            get_json(format!("{base}/api/zed/oak")).await.0,
            StatusCode::NOT_FOUND
        );
        assert!(!root.join("zed").exists());
        let again = client
            .delete(format!("{base}/api/zed/oak"))
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_json_responses_are_gzipped_for_clients_that_accept_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "big", "big");
            let content = "line of text that compresses well\n".repeat(64);
            let files: Vec<(String, String)> = (0..64)
                .map(|i| (format!("src/f{i}.txt"), format!("{i}\n{content}")))
                .collect();
            let files: Vec<(&str, &str)> = files
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_str()))
                .collect();
            commit_tree(&repo, "big", None, &files);
        }
        let base = spawn_server(root).await;
        crate::http::ensure_crypto_provider();
        let raw = reqwest::Client::builder().no_gzip().build().unwrap();
        let url = format!("{base}/api/oak/oak/pull?branch_name=big");
        let gzipped = raw
            .get(&url)
            .header("accept-encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(gzipped.status(), StatusCode::OK);
        assert_eq!(gzipped.headers()["content-encoding"], "gzip");
        let plain = raw.get(&url).send().await.unwrap();
        assert!(plain.headers().get("content-encoding").is_none());
        let plain_len = plain.bytes().await.unwrap().len();
        assert!(plain_len > 32 * 1024, "{plain_len}");
        assert!(gzipped.bytes().await.unwrap().len() < plain_len / 4);
        // The CLI's client decodes transparently.
        let decoded: PullResponse = test_client()
            .get(&url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(decoded.blobs.len(), 64);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_branch_and_dot_segments_are_rejected() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        seed_branch(&root, "topic", "topic");
        let base = spawn_server(root).await;
        assert_eq!(
            get_json(format!("{base}/api/oak/oak/branches/ghost"))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get_json(format!("{base}/api/oak/oak/branches/topic"))
                .await
                .0,
            StatusCode::OK
        );
        // `.` would resolve the owner directory to the data root itself.
        assert!(check_segment(".").is_err());
        assert!(check_segment("..").is_err());
        assert!(check_segment("a/b").is_err());
        assert!(check_segment("ok.name-1_x").is_ok());
    }

    #[test]
    fn writer_locks_for_unknown_repos_are_pruned() {
        let state = ServeState::new(PathBuf::from("/nonexistent"), None);
        let held = state.writer("oak", "oak");
        for i in 0..(MAX_IDLE_WRITER_LOCKS * 3) {
            drop(state.writer("ghost", &format!("r{i}")));
        }
        drop(state.writer("bad/owner", "x"));
        let writers = state.writers.lock().unwrap();
        assert!(writers.len() <= MAX_IDLE_WRITER_LOCKS + 1);
        assert!(writers.contains_key("oak/oak"));
        assert!(!writers.keys().any(|key| key.starts_with("bad/")));
        drop(writers);
        // The held lock is still the shared one.
        assert!(Arc::ptr_eq(&held, &state.writer("oak", "oak")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_serves_published_files_only() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let (head, orphan) = {
            let repo = open_for_write(&root, "oak", "oak").unwrap();
            open_feature(&repo, "docs", "docs");
            let head = commit_tree(&repo, "docs", None, &[("guide/intro.md", "# Intro\n")]);
            let orphan = Commit::new(
                "docs".to_string(),
                None,
                None,
                repo.get_commit(&head).unwrap().unwrap().manifest_hash,
                "other".to_string(),
                None,
                Vec::new(),
            )
            .unwrap();
            repo.store_commit(&orphan).unwrap();
            (head, orphan.hash)
        };
        let base = spawn_server(root).await;
        let (status, bytes) = raw(&base, head.as_str(), "guide/intro.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"# Intro\n");
        assert_eq!(
            raw(&base, head.as_str(), "guide").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            raw(&base, head.as_str(), "nope.md").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            raw(&base, orphan.as_str(), "guide/intro.md").await.0,
            StatusCode::NOT_FOUND,
            "a stored but unpublished commit is not served"
        );
    }

    /// Doctor-style proofs check every object the scope reaches; a clone's
    /// bounded proof pins the root set, and pull refuses once it moves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn integrity_proves_scope_and_pull_enforces_the_snapshot() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let (main, side, feature) = seed_history(&root, 3, 2);
        let base = spawn_server(root.clone()).await;
        let integrity = |query: &str| get_json(format!("{base}/api/oak/oak/integrity?{query}"));

        let (status, caps) = get_json(format!("{base}/api/oak/oak/integrity/capabilities")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(caps["clone_preflight_profile"], "bounded_v1");
        assert_eq!(caps["selected_branch_acquisition"], "exact_head_v1");
        assert_eq!(caps["credential_accepted"], false);

        for verify in ["metadata", "existence", "bytes"] {
            let (status, report) = integrity(&format!("verify={verify}")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(report["healthy"], true, "{verify}: {report}");
            assert_eq!(report["verification"], verify);
            assert_eq!(
                report["scope"]["commit_count"],
                main.len() + 1 + feature.len()
            );
            assert!(report.get("snapshot_token").is_none());
        }
        let (_, shallow) = integrity("verify=metadata&depth=2").await;
        assert_eq!(shallow["scope"]["depth"], 2);
        assert_eq!(shallow["scope"]["commit_count"], 2);
        let (_, budget) = integrity("verify=bytes&depth=3&max_bytes=1").await;
        assert_eq!(budget["healthy"], false);
        assert_eq!(budget["complete"], false);
        assert_eq!(
            budget["findings"][0]["code"],
            "verification_budget_exhausted"
        );
        assert_eq!(
            integrity("expected_head=00").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            integrity("selected_branch=feature").await.0,
            StatusCode::BAD_REQUEST,
            "selected_branch is a bounded_v1 clone parameter"
        );

        // Exact selected-branch acquisition, pinned by the snapshot.
        let feature_head = feature.last().unwrap().to_string();
        let (status, proof) = integrity(&format!(
            "verify=metadata&proof_profile=bounded_v1&selected_branch=feature&expected_head={feature_head}&known_loss_protocol={}",
            oak_core::protocol::KNOWN_LOSS_PROTOCOL
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{proof}");
        assert_eq!(proof["selected_branch"]["head"], feature_head);
        let token = proof["snapshot_token"].as_str().unwrap().to_string();
        let pinned = format!(
            "?selected_branch=feature&expected_head={feature_head}&integrity_snapshot={token}"
        );
        let pulled = pull_query(&base, &pinned).await;
        let hashes = pulled_hashes(&pulled);
        assert!(hashes.contains(&feature_head), "selected head shipped");
        assert!(hashes.contains(&main.last().unwrap().to_string()));
        let (status, _) = integrity(&format!(
            "proof_profile=bounded_v1&selected_branch=feature&expected_head={}",
            main[0]
        ))
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "stale pin");
        let unpinned = test_client()
            .get(format!("{base}/api/oak/oak/pull?selected_branch=feature"))
            .send()
            .await
            .unwrap();
        assert_eq!(unpinned.status(), StatusCode::PRECONDITION_FAILED);

        // Moving any root after the proof invalidates the snapshot.
        open_existing(&root, "oak", "oak")
            .unwrap()
            .set_branch_head("side", &main[0])
            .unwrap();
        let moved = test_client()
            .get(format!("{base}/api/oak/oak/pull{pinned}"))
            .send()
            .await
            .unwrap();
        assert_eq!(moved.status(), StatusCode::PRECONDITION_FAILED);
        let _ = side;

        // A head whose tree names a blob the server never received fails the
        // proof and is attributed to the head.
        {
            let repo = open_existing(&root, "oak", "oak").unwrap();
            let manifest = repo
                .put_manifest(vec![oak_core::ManifestEntry {
                    path: "lost.bin".to_string(),
                    blob_hash: hash_bytes(b"never uploaded"),
                    mode: oak_core::FileMode::Regular,
                }])
                .unwrap();
            let commit = Commit::new(
                "main".to_string(),
                main.last().cloned(),
                None,
                manifest,
                "tester".to_string(),
                None,
                Vec::new(),
            )
            .unwrap();
            repo.store_commit(&commit).unwrap();
            repo.set_branch_head("main", &commit.hash).unwrap();
        }
        let (_, broken) = integrity("verify=metadata").await;
        assert_eq!(broken["healthy"], false);
        assert_eq!(broken["head_affected"], true);
        assert_eq!(broken["findings"][0]["code"], "missing_blob");
        assert_eq!(broken["findings"][0]["affected"][0]["path"], "lost.bin");
    }

    /// `count` extra open branches off `main`, each with its own head commit
    /// (the tree is shared, so seeding stays cheap). Returns main's head.
    fn seed_many_branches(root: &Path, count: usize) -> Hash {
        let repo = open_for_write(root, "oak", "oak").unwrap();
        let main = commit_tree(&repo, "main", None, &[("README.md", "many branches\n")]);
        repo.set_head(&main).unwrap();
        let manifest = repo.get_commit(&main).unwrap().unwrap().manifest_hash;
        for index in 0..count {
            let name = format!("topic-{index:04}");
            open_feature(&repo, &name, "topic");
            let commit = Commit::new(
                name.clone(),
                Some(main.clone()),
                None,
                manifest.clone(),
                "tester".to_string(),
                None,
                Vec::new(),
            )
            .unwrap();
            repo.store_commit(&commit).unwrap();
            repo.set_branch_head(&name, &commit.hash).unwrap();
        }
        main
    }

    const BOUNDED_PREFLIGHT: &str = "verify=metadata&proof_profile=bounded_v1";

    async fn snapshot_token(base: &str, extra: &str) -> String {
        let (status, proof) = get_json(format!(
            "{base}/api/oak/oak/integrity?{BOUNDED_PREFLIGHT}{extra}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{proof}");
        assert_eq!(proof["healthy"], true, "{proof}");
        proof["snapshot_token"].as_str().unwrap().to_string()
    }

    async fn pull_status(base: &str, query: &str) -> StatusCode {
        test_client()
            .get(format!("{base}/api/oak/oak/pull{query}"))
            .send()
            .await
            .unwrap()
            .status()
    }

    fn decoded_snapshot(token: &str) -> serde_json::Value {
        serde_json::from_slice(&hex::decode(token).unwrap()).unwrap()
    }

    fn encoded_snapshot(snapshot: &serde_json::Value) -> String {
        hex::encode(serde_json::to_vec(snapshot).unwrap())
    }

    /// fb-621: the clone admission token used to list every branch head, so
    /// it grew linearly and outgrew the request URL (and this server's own
    /// 64 KiB decode cap at ~480 branches). It is now a fixed-size commitment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_token_size_is_independent_of_branch_count() {
        let mut lengths = Vec::new();
        for branches in [10usize, 1_500] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path().to_path_buf();
            let main = seed_many_branches(&root, branches);
            let base = spawn_server(root).await;
            let token = snapshot_token(&base, "").await;
            assert!(
                token.len() < 1024,
                "{branches} branches: token is {} bytes",
                token.len()
            );
            let snapshot = decoded_snapshot(&token);
            assert_eq!(snapshot["root_count"], branches + 1);
            assert!(snapshot.get("roots").is_none(), "no root list in the token");
            // The full-history pull is admitted with the compact token.
            let pulled = pull_query(&base, &format!("?integrity_snapshot={token}")).await;
            assert_eq!(pulled.head.as_deref(), Some(main.as_str()));
            assert_eq!(pulled.branches.len(), branches + 1);
            lengths.push(token.len());
        }
        // Only the decimal root count differs ("11" vs "1501"), hex-encoded.
        assert!(lengths[1] - lengths[0] <= 8, "{lengths:?}");
    }

    /// The compact token keeps the list-form guarantee: pull serves only
    /// while the repository's roots, head, scope and selected-branch evidence
    /// equal what the preflight captured.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compact_snapshot_token_still_pins_roots_and_scope() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let (main, _side, feature) = seed_history(&root, 3, 2);
        let base = spawn_server(root.clone()).await;
        let repo = || open_existing(&root, "oak", "oak").unwrap();
        let full = snapshot_token(&base, "").await;
        let full_pull = format!("?integrity_snapshot={full}");
        assert_eq!(pull_status(&base, &full_pull).await, StatusCode::OK);

        // Scope: a full-history token never admits a different selection.
        for mismatched in [
            format!("?depth=1&integrity_snapshot={full}"),
            format!("?paths=docs&integrity_snapshot={full}"),
            format!("?branch_name=feature&integrity_snapshot={full}"),
            format!("?selected_branch=feature&integrity_snapshot={full}"),
        ] {
            assert_eq!(
                pull_status(&base, &mismatched).await,
                StatusCode::PRECONDITION_FAILED,
                "{mismatched}"
            );
        }

        // Tampering: the digest and the count are both bound.
        let snapshot = decoded_snapshot(&full);
        assert_eq!(snapshot["root_count"], 3);
        let digest = snapshot["roots_digest"].as_str().unwrap();
        assert_eq!(digest.len(), 64);
        let mut wrong_digest = snapshot.clone();
        let flipped = if digest.ends_with('0') { '1' } else { '0' };
        wrong_digest["roots_digest"] = format!("{}{flipped}", &digest[..63]).into();
        let mut wrong_count = snapshot.clone();
        wrong_count["root_count"] = 2.into();
        for tampered in [&wrong_digest, &wrong_count] {
            assert_eq!(
                pull_status(
                    &base,
                    &format!("?integrity_snapshot={}", encoded_snapshot(tampered))
                )
                .await,
                StatusCode::PRECONDITION_FAILED,
                "{tampered}"
            );
        }
        // A digest over a different (client-chosen) root list is not the
        // repository's digest either.
        let mut forged = snapshot.clone();
        forged["roots_digest"] = integrity_roots_digest(&[main[0].to_string()]).into();
        forged["root_count"] = 1.into();
        assert_eq!(
            pull_status(
                &base,
                &format!("?integrity_snapshot={}", encoded_snapshot(&forged))
            )
            .await,
            StatusCode::PRECONDITION_FAILED
        );

        // A well-formed list-form token from an older server is stale: the
        // same 412 as a moved root set, even when its roots are current, so
        // the client re-runs its preflight. Mixed shapes, garbage, and
        // non-ASCII input are invalid. None is admitted.
        let legacy = serde_json::json!({
            "roots": [main.last().unwrap().to_string()],
            "head": main.last().unwrap().to_string(),
            "depth": null, "branch": null, "paths": null,
            "selected_branch": null, "expected_head": null,
        });
        let mut both = snapshot.clone();
        both["roots"] = serde_json::json!([]);
        let mut current_roots: Vec<String> = open_existing(&root, "oak", "oak")
            .unwrap()
            .list_branches()
            .unwrap()
            .iter()
            .filter_map(|branch| repo().get_branch_head(&branch.name).unwrap())
            .map(|head| head.to_string())
            .collect();
        current_roots.sort();
        current_roots.dedup();
        let mut legacy_current = legacy.clone();
        legacy_current["roots"] = current_roots.into();
        for stale in [&legacy, &legacy_current] {
            let response = test_client()
                .get(format!(
                    "{base}/api/oak/oak/pull?integrity_snapshot={}",
                    encoded_snapshot(stale)
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::PRECONDITION_FAILED,
                "{stale}"
            );
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains("rerun clone preflight"),
                "{stale}"
            );
        }
        for invalid in [
            encoded_snapshot(&both),
            "zz".to_string(),
            "a%C3%A9a".to_string(),
        ] {
            assert_eq!(
                pull_status(&base, &format!("?integrity_snapshot={invalid}")).await,
                StatusCode::BAD_REQUEST,
                "{invalid}"
            );
        }

        // Shallow: the root set is just the history head, so the token
        // survives unrelated branch movement but not a moved head.
        let shallow = snapshot_token(&base, "&depth=1").await;
        assert_eq!(decoded_snapshot(&shallow)["root_count"], 1);
        let shallow_pull = format!("?depth=1&integrity_snapshot={shallow}");
        assert_eq!(pull_status(&base, &shallow_pull).await, StatusCode::OK);

        // Selected branch with an exact head.
        let feature_head = feature.last().unwrap().to_string();
        let selection = format!("selected_branch=feature&expected_head={feature_head}");
        let selected = snapshot_token(&base, &format!("&{selection}")).await;
        let selected_pull = format!("?{selection}&integrity_snapshot={selected}");
        assert_eq!(pull_status(&base, &selected_pull).await, StatusCode::OK);
        assert_eq!(
            pull_status(
                &base,
                &format!(
                    "?selected_branch=feature&expected_head={}&integrity_snapshot={selected}",
                    main[0]
                )
            )
            .await,
            StatusCode::PRECONDITION_FAILED,
            "a token for one expected head never admits another"
        );

        // A branch added after the proof invalidates every full-history
        // token, and leaves the shallow one valid.
        seed_branch(&root, "late", "late");
        repo().set_head(main.last().unwrap()).unwrap();
        for stale in [&full_pull, &selected_pull] {
            assert_eq!(
                pull_status(&base, stale).await,
                StatusCode::PRECONDITION_FAILED,
                "{stale}"
            );
        }
        assert_eq!(pull_status(&base, &shallow_pull).await, StatusCode::OK);

        // A moved branch head (same branch count) invalidates a fresh token.
        let fresh = snapshot_token(&base, "").await;
        let fresh_pull = format!("?integrity_snapshot={fresh}");
        assert_eq!(pull_status(&base, &fresh_pull).await, StatusCode::OK);
        repo().set_branch_head("feature", &feature[0]).unwrap();
        assert_eq!(
            pull_status(&base, &fresh_pull).await,
            StatusCode::PRECONDITION_FAILED
        );

        // And a moved history head invalidates the shallow token.
        repo().set_branch_head("main", &main[1]).unwrap();
        assert_eq!(
            pull_status(&base, &shallow_pull).await,
            StatusCode::PRECONDITION_FAILED
        );
    }

    #[test]
    fn integrity_roots_digest_is_unambiguous() {
        let root = |fill: char| fill.to_string().repeat(64);
        let (a, b) = (root('a'), root('b'));
        let one = integrity_roots_digest(std::slice::from_ref(&a));
        assert_eq!(one.len(), 64);
        assert_eq!(one, integrity_roots_digest(std::slice::from_ref(&a)));
        assert_ne!(one, integrity_roots_digest(&[]));
        assert_ne!(one, integrity_roots_digest(std::slice::from_ref(&b)));
        assert_ne!(
            integrity_roots_digest(&[a.clone(), b.clone()]),
            integrity_roots_digest(&[format!("{a}{b}")]),
            "length prefixes keep concatenations apart"
        );
        assert_ne!(
            integrity_roots_digest(&[a.clone(), b.clone()]),
            integrity_roots_digest(&[b, a]),
        );
    }
}

#[cfg(test)]
mod storage_diagnostic_tests {
    use super::*;

    #[tokio::test]
    async fn exhausted_storage_returns_507_and_typed_json() {
        let response = ServeError::from(OakError::DiskFull {
            path: "repo.oakdb".into(),
        })
        .into_response();
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["code"], "disk_full");
        assert!(value["error"].as_str().unwrap().contains("repo.oakdb"));
        let io = ServeError::from(OakError::Io(std::io::Error::from(
            std::io::ErrorKind::StorageFull,
        )));
        assert_eq!(io.status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(
            ServeError::from(OakError::Database("schema mismatch".into())).status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
