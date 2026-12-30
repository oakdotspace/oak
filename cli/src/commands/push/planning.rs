//! Outgoing commit planning, remote boundary/edge proofs, object collection, and `--plan --json`.

use std::path::Path;

use oak_core::protocol::{CommitData, CommitInfoRequest, CommitInfoResponse};
use oak_core::{Blob, Hash, MetadataKey, OakError, Repository, Result, SqliteRepository};

use super::preload::refuse_oversized_bootstrap;
use super::publication::parse_remote_identity;
use super::resolve_push_remote;
use super::transport::{
    outgoing_operation_is_self_contained, push_operation_totals, remote_missing_staged_blobs,
    select_push_transport_for_missing, staged_protocol_required, FirstPublicationState,
    PushTransport, PushTransportDecision, MAIN_BOOTSTRAP_PRELOAD_EXCLUSION,
};
use super::wire::{
    admit_commit_file_changes, admit_local_blob_descriptor, branch_to_push_data, commit_to_wire,
    BranchHeadResponse, RepoResponse,
};
use crate::http::with_auth;
use crate::output;

pub(super) fn plan_outgoing_commits(
    repo: &SqliteRepository,
    branch_name: &str,
    tip: Option<&Hash>,
    required_boundary: Option<&Hash>,
    allowed_external: &std::collections::HashSet<String>,
) -> Result<Vec<oak_core::Commit>> {
    let Some(tip) = tip else {
        return Ok(Vec::new());
    };
    if required_boundary == Some(tip) {
        return Ok(Vec::new());
    }

    // Iterative post-order DFS produces parent-before-child wire order without
    // trusting imported timestamps or risking stack overflow on deep history.
    // Remote heads are opaque proven boundaries: old local ancestry is never
    // walked or charged to the outgoing operation.
    let mut state: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
    let mut loaded: std::collections::HashMap<String, oak_core::Commit> =
        std::collections::HashMap::new();
    let mut ordered = Vec::new();
    let mut reached_boundary = required_boundary.is_none();
    let mut stack = vec![(tip.clone(), false)];
    while let Some((hash, expanded)) = stack.pop() {
        if required_boundary == Some(&hash) {
            reached_boundary = true;
            continue;
        }
        if allowed_external.contains(hash.as_str()) {
            continue;
        }
        if expanded {
            state.insert(hash.to_string(), 2);
            let commit = loaded.remove(hash.as_str()).expect("loaded during DFS");
            admit_commit_file_changes(repo, &commit)?;
            ordered.push(commit);
            continue;
        }
        match state.get(hash.as_str()) {
            Some(1) => {
                return Err(OakError::InvalidArgument(format!(
                    "push admission phase rejected outgoing graph: cycle at commit {hash}; no remote state was mutated"
                )));
            }
            Some(2) => continue,
            _ => {}
        }
        let commit = repo.get_commit(&hash)?.ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected outgoing graph: missing parent or merge parent {hash}; no remote state was mutated"
            ))
        })?;
        // Commits retain their immutable origin `branch_name` across renames.
        // For `main`, every commit must originate on `main`. For a feature
        // branch, `main` commits (and heads of distinct other branches) remain
        // external boundaries, while pre-rename commits on this branch's own
        // lineage are part of the outgoing graph.
        let is_foreign_branch = if branch_name == oak_core::DEFAULT_BRANCH {
            commit.branch_name != oak_core::DEFAULT_BRANCH
        } else {
            commit.branch_name == oak_core::DEFAULT_BRANCH
                || (commit.branch_name != branch_name
                    && repo.get_branch(&commit.branch_name)?.is_some()
                    && repo.get_branch_head(&commit.branch_name)?.as_ref() == Some(&hash))
        };
        if is_foreign_branch {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase rejected outgoing {branch_name} graph: dependency {hash} belongs to branch {}; no remote state was mutated",
                commit.branch_name
            )));
        }
        state.insert(hash.to_string(), 1);
        loaded.insert(hash.to_string(), commit.clone());
        stack.push((hash, true));
        if let Some(merge_parent) = commit.merge_parent_hash {
            stack.push((merge_parent, false));
        }
        if let Some(parent) = commit.parent_hash {
            stack.push((parent, false));
        }
    }
    if !reached_boundary {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected outgoing graph: target tip {tip} does not close over required remote boundary {}; no remote state was mutated",
            required_boundary.unwrap()
        )));
    }
    Ok(ordered)
}

pub(super) fn collect_unproven_external_edges(
    repo: &SqliteRepository,
    branch_name: &str,
    tip: Option<&Hash>,
    boundary: Option<&Hash>,
    allowed_external: &std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<Hash>> {
    let mut external = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<Hash> = tip.into_iter().cloned().collect();
    while let Some(hash) = stack.pop() {
        if boundary == Some(&hash)
            || allowed_external.contains(hash.as_str())
            || !seen.insert(hash.to_string())
        {
            continue;
        }
        let Some(commit) = repo.get_commit(&hash)? else {
            external.insert(hash);
            continue;
        };
        let is_external = if branch_name == oak_core::DEFAULT_BRANCH {
            commit.branch_name != oak_core::DEFAULT_BRANCH
        } else {
            commit.branch_name == oak_core::DEFAULT_BRANCH
                || (commit.branch_name != branch_name
                    && repo.get_branch(&commit.branch_name)?.is_some()
                    && repo.get_branch_head(&commit.branch_name)?.as_ref() == Some(&hash))
        };
        if is_external {
            external.insert(hash);
            continue;
        }
        if let Some(parent) = commit.parent_hash {
            stack.push(parent);
        }
        if let Some(merge_parent) = commit.merge_parent_hash {
            stack.push(merge_parent);
        }
    }
    Ok(external)
}

pub(super) async fn prove_external_edges(
    repo: &SqliteRepository,
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    hashes: &std::collections::HashSet<Hash>,
) -> Result<()> {
    const MAX_EXTERNAL_EDGE_PROOFS: usize = 256;
    if hashes.is_empty() {
        return Ok(());
    }
    if hashes.len() > MAX_EXTERNAL_EDGE_PROOFS {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase found {} external graph edges (limit {MAX_EXTERNAL_EDGE_PROOFS}); no remote state was mutated",
            hashes.len()
        )));
    }
    let mut requested: Vec<String> = hashes.iter().map(ToString::to_string).collect();
    requested.sort();
    let request = with_auth(
        client
            .post(format!("{remote}/api/{endpoint_path}/commits/info"))
            .json(&CommitInfoRequest {
                hashes: requested.clone(),
                metadata_only: true,
            }),
        api_key,
    );
    let response = crate::http::send_idempotent_with_retry_until(
        request,
        "remote commit-edge proof",
        tokio::time::Instant::now() + std::time::Duration::from_secs(30),
    )
    .await?;
    if !response.status().is_success() {
        // A repository that isn't there yet, and a branch started from
        // another one whose commits nobody has pushed.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            for hash in hashes {
                if let Some(commit) = repo.get_commit(hash)? {
                    if commit.branch_name != oak_core::DEFAULT_BRANCH {
                        return Err(OakError::InvalidArgument(format!(
                            "this branch starts from '{base}', and {endpoint_path} doesn't have '{base}' yet. Push '{base}' first, from the checkout it is in, then push this branch",
                            base = commit.branch_name
                        )));
                    }
                }
            }
        }
        if matches!(response.status().as_u16(), 404 | 405) {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase requires /commits/info to prove remote commit edges, but this server returned HTTP {}; upgrade the server and retry; no remote state was mutated",
                response.status()
            )));
        }
        if matches!(response.status().as_u16(), 401 | 403) {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase was not authorized to prove older remote commit edges (HTTP {}); refresh credentials and retry; no remote state was mutated",
                response.status()
            )));
        }
        return Err(OakError::InvalidArgument(format!(
            "push admission phase could not prove older remote commit edges (HTTP {}); retry after the server is healthy; no remote state was mutated",
            response.status()
        )));
    }
    let response: CommitInfoResponse = response
        .json()
        .await
        .map_err(|error| OakError::Http(error.to_string()))?;
    validate_external_edge_proofs(hashes, response.commits)
}

const UNPROVEN_EDGES: &str = "could not prove older remote commit edge(s)";

pub(super) fn validate_external_edge_proofs(
    requested: &std::collections::HashSet<Hash>,
    commits: Vec<CommitData>,
) -> Result<()> {
    let mut proven = std::collections::HashSet::new();
    for commit in commits {
        let commit = oak_core::protocol::commit_data_to_core(&commit).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase received an invalid remote commit proof: {error}; no remote state was mutated"
            ))
        })?;
        if !requested.contains(&commit.hash) {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase received unrequested remote commit proof {}; no remote state was mutated",
                commit.hash
            )));
        }
        if !proven.insert(commit.hash.to_string()) {
            return Err(OakError::InvalidArgument(format!(
                "push admission phase received duplicate remote commit proof {}; no remote state was mutated",
                commit.hash
            )));
        }
    }
    let mut expected: Vec<String> = requested.iter().map(ToString::to_string).collect();
    expected.sort();
    let missing: Vec<&String> = expected
        .iter()
        .filter(|hash| !proven.contains(hash.as_str()))
        .collect();
    if !missing.is_empty() {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase {UNPROVEN_EDGES} {}; pull full history before retrying; no remote state was mutated",
            missing.into_iter().cloned().collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(())
}

/// What the two boundary GETs of a push observed.
pub(super) struct ObservedPushBoundaries {
    /// The repo GET answered 404: the first publication must create it.
    pub(super) repo_needs_creation: bool,
    pub(super) boundaries: PushBoundaries,
    pub(super) encrypted_paths: Option<String>,
}

/// The two reads of [`fetch_push_boundaries`]: the repo, and `branch_name` in it.
fn boundary_requests(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    branch_name: Option<&str>,
    api_key: Option<&str>,
) -> (reqwest::RequestBuilder, Option<reqwest::RequestBuilder>) {
    let repo_url = format!("{remote}/api/{endpoint_path}");
    let branch = branch_name.map(|name| {
        let branch = crate::commands::branch_api_segment(name);
        with_auth(client.get(format!("{repo_url}/branches/{branch}")), api_key)
    });
    (with_auth(client.get(repo_url), api_key), branch)
}

/// Ask for a push's boundaries now, for a push of `branch_name` soon to follow
/// ([`crate::http::ahead`]). A head that moves in between is the same race as
/// one that moves after the push has asked: the server refuses a push that
/// doesn't extend the head it has.
pub(crate) fn ask_push_boundaries_ahead(
    repo: &dyn Repository,
    remote: &str,
    endpoint_path: &str,
    branch_name: &str,
) {
    let api_key = crate::commands::credentials::effective_token_for_repository(remote, repo);
    let (head, branch) = boundary_requests(
        &crate::http::api_client(),
        remote,
        endpoint_path,
        Some(branch_name),
        api_key.as_deref(),
    );
    crate::http::ahead::start(head);
    if let Some(branch) = branch {
        crate::http::ahead::start(branch);
    }
}

/// Resolve the server boundaries a push plans against: the repo head and,
/// for a branch-scoped push, the branch head, fetched concurrently. Both
/// requests are read-only. Shared by push and `push --plan`.
pub(super) async fn fetch_push_boundaries(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    branch_name: Option<&str>,
    api_key: Option<&str>,
) -> Result<ObservedPushBoundaries> {
    output::vlog(&format!(
        "push: GET {remote}/api/{endpoint_path} (fetch remote head{})",
        if branch_name.is_some() {
            " + branch head, concurrent"
        } else {
            ""
        }
    ));
    let t0 = std::time::Instant::now();
    let (repo_request, branch_request) =
        boundary_requests(client, remote, endpoint_path, branch_name, api_key);
    let repo_head_fut = crate::http::ahead::send(repo_request);
    let branch_head_fut = async {
        match branch_request {
            Some(request) => Some(crate::http::ahead::send(request).await),
            None => None,
        }
    };
    let (resp, branch_head_resp) = tokio::join!(repo_head_fut, branch_head_fut);
    let resp = resp.map_err(|e| OakError::Http(e.to_string()))?;
    output::vlog(&format!(
        "push: GET head returned {} in {:.3}s",
        resp.status(),
        t0.elapsed().as_secs_f64()
    ));

    // Repo-wide head (server's `main` head). For branch-scoped pushes this
    // is the *wrong* "since" point — `default` and `main` are independent
    // chains, so using the repo head would treat every commit on the
    // pushed branch as new and re-collect tree objects for commits the
    // server already has. We only use the repo GET here to confirm the
    // repo exists (and to auto-create it on 404); the actual
    // `remote_head` for a branch push is fetched from the per-branch
    // endpoint below. A 404 is remembered rather than immediately creating
    // the repo: creation is a persistent mutation and must wait until the
    // exact outgoing commit/tree DTOs pass local admission.
    let mut repo_needs_creation = false;
    let mut encrypted_paths = None;
    let repo_head: Option<Hash> = if resp.status().is_success() {
        let repo_info: RepoResponse = resp
            .json()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        encrypted_paths = repo_info.encrypted_paths;
        crate::http::note_push_body(remote, endpoint_path, repo_info.push_body.as_deref());
        repo_info.head.map(Hash)
    } else if resp.status().as_u16() == 404 {
        repo_needs_creation = true;
        None
    } else {
        return Err(crate::http::server_error(resp).await);
    };

    // Resolve the branch boundary before planning any mutation. Bootstrap
    // admission needs both the target branch boundary and main's boundary so
    // it can certify the whole operation, not merely the first batch.
    let remote_head: Option<Hash> = if let Some(resp) = branch_head_resp {
        let resp = resp.map_err(|e| OakError::Http(e.to_string()))?;
        if resp.status().is_success() {
            let body: BranchHeadResponse = resp
                .json()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            body.head.map(Hash)
        } else if resp.status().as_u16() == 404 {
            None
        } else {
            return Err(crate::http::server_error(resp).await);
        }
    } else {
        repo_head.clone()
    };
    Ok(ObservedPushBoundaries {
        repo_needs_creation,
        boundaries: PushBoundaries {
            repo_head,
            remote_head,
        },
        encrypted_paths,
    })
}
/// The server heads a branch push plans against: the repo head (server
/// `main`) and the pushed branch's own head.
#[derive(Clone, Debug)]
pub(super) struct PushBoundaries {
    pub(super) repo_head: Option<Hash>,
    pub(super) remote_head: Option<Hash>,
}

/// With an empty server repo (no repo head), a branch parented on `main`
/// whose local `main` has commits first bootstraps `main`. Shared by push
/// and `push --plan`.
pub(super) fn push_needs_main_bootstrap(
    repo: &SqliteRepository,
    branch_name: &str,
) -> Result<bool> {
    let on_main_child = branch_name != "main"
        && repo
            .get_branch(branch_name)?
            .and_then(|branch| branch.parent_branch)
            .is_some_and(|parent| parent == "main");
    Ok(on_main_child && repo.get_branch_head("main")?.is_some())
}

/// Whether the local target no longer extends the server's head. For a
/// branch push this is ancestry, not mere presence; the repo-scoped fallback
/// keeps the legacy presence check. Shared by push and `push --plan`.
pub(super) fn push_target_diverged(
    repo: &SqliteRepository,
    branch_name: Option<&str>,
    remote_head: &Hash,
) -> Result<bool> {
    Ok(match branch_name {
        Some(name) => match repo.get_branch_head(name)? {
            Some(lh) => {
                lh != *remote_head
                    && !crate::commands::sync::local_history_contains(repo, &lh, remote_head)?
            }
            None => false,
        },
        None => repo.get_head()?.is_some() && !repo.has_commit(remote_head)?,
    })
}

/// The exact outgoing commit suffix an ordinary (non-bootstrap, not
/// pre-planned) branch push admits over the server boundaries. Shared by
/// push and `push --plan` so the plan cannot drift from what push sends.
#[allow(clippy::too_many_arguments)]
pub(super) async fn plan_ordinary_branch_commits(
    repo: &SqliteRepository,
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    branch_name: &str,
    boundaries: PushBoundaries,
    bootstrap_head: Option<&Hash>,
    force: bool,
) -> Result<Vec<oak_core::Commit>> {
    let allowed_external: std::collections::HashSet<String> = [
        boundaries.repo_head.as_ref(),
        boundaries.remote_head.as_ref(),
        bootstrap_head,
    ]
    .into_iter()
    .flatten()
    .map(ToString::to_string)
    .collect();
    let required_boundary = (!force)
        .then_some(boundaries.remote_head.as_ref())
        .flatten();
    plan_target_with_remote_proofs(
        repo,
        client,
        remote,
        endpoint_path,
        api_key,
        branch_name,
        repo.get_branch_head(branch_name)?.as_ref(),
        required_boundary,
        allowed_external,
    )
    .await
}

/// The local branch whose tip the server was asked for and doesn't have: the
/// pushed branch was started on it, and it has to be pushed first.
fn unpushed_base(
    repo: &SqliteRepository,
    external: &std::collections::HashSet<Hash>,
    error: &OakError,
) -> Result<Option<String>> {
    let message = error.to_string();
    if !message.contains(UNPROVEN_EDGES) {
        return Ok(None);
    }
    for hash in external {
        if !message.contains(hash.as_str()) {
            continue;
        }
        if let Some(commit) = repo.get_commit(hash)? {
            if commit.branch_name != oak_core::DEFAULT_BRANCH {
                return Ok(Some(commit.branch_name));
            }
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn plan_target_with_remote_proofs(
    repo: &SqliteRepository,
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
    branch_name: &str,
    tip: Option<&Hash>,
    boundary: Option<&Hash>,
    mut allowed_external: std::collections::HashSet<String>,
) -> Result<Vec<oak_core::Commit>> {
    let external =
        collect_unproven_external_edges(repo, branch_name, tip, boundary, &allowed_external)?;
    if let Err(error) =
        prove_external_edges(repo, client, remote, endpoint_path, api_key, &external).await
    {
        return Err(match unpushed_base(repo, &external, &error)? {
            Some(base) => OakError::InvalidArgument(format!(
                "branch '{branch_name}' builds on commits of '{base}' that aren't on the server. \
                 Run `oak switch {}` and `oak push`, then `oak switch {}` and push \
                 again; no remote state was mutated",
                crate::output::shell_quote(&base),
                crate::output::shell_quote(branch_name)
            )),
            None => error,
        });
    }
    allowed_external.extend(external.into_iter().map(|hash| hash.to_string()));
    plan_outgoing_commits(repo, branch_name, tip, boundary, &allowed_external)
}

pub(super) struct PlannedObjects {
    pub(super) tree_hashes: Vec<Hash>,
    pub(super) blobs: Vec<PlannedBlob>,
    pub(super) missing_blobs: std::collections::HashSet<Hash>,
    pub(super) direct_tree_entries: usize,
    pub(super) tree_metadata_bytes: usize,
    /// Planned blobs the server provably holds (see [`ServerKnownObjects`]);
    /// transport selection need not ask the server about them.
    pub(super) server_has_blobs: std::collections::HashSet<Hash>,
}

#[derive(Clone, Debug)]
pub(super) struct PlannedBlob {
    pub(super) hash: Hash,
    pub(super) size: u64,
    pub(super) chunk_refs: usize,
}

/// a head it reported for this push (the branch head and the repository's
/// `main` head). A server head is published, and a published commit's whole
/// closure is stored, so these need not be re-read, re-verified or re-sent.
///
/// Found by walking each outgoing snapshot alongside the server heads'
/// snapshots path by path: unchanged subtrees are matched by hash and never
/// opened, so the cost follows the changed directories, not the repository.
/// Objects the walk can't prove (moved files, heads not stored locally) are
/// simply not listed and go through the normal blob check.
#[derive(Default)]
pub(super) struct ServerKnownObjects {
    pub(super) trees: std::collections::HashSet<Hash>,
    pub(super) blobs: std::collections::HashSet<Hash>,
}

impl ServerKnownObjects {
    pub(super) fn has_blob(&self, hash: &Hash) -> bool {
        // The empty blob is always re-sent: a server may hold only a
        // metadata row for it (see the blob-check retain below).
        self.blobs.contains(hash) && *hash != Blob::empty_hash()
    }
}

pub(super) fn server_known_objects<'a>(
    repo: &SqliteRepository,
    outgoing_roots: impl IntoIterator<Item = &'a Hash>,
    server_heads: &[&Hash],
) -> Result<ServerKnownObjects> {
    let mut known = ServerKnownObjects::default();
    let mut base_roots = Vec::new();
    for head in server_heads {
        if let Some(commit) = repo.get_commit(head)? {
            if commit.manifest_hash != oak_core::Tree::empty_hash() {
                base_roots.push(commit.manifest_hash);
            }
        }
    }
    if base_roots.is_empty() {
        return Ok(known);
    }
    let mut visited = std::collections::HashSet::new();
    let mut stack: Vec<(Hash, Hash)> = Vec::new();
    for root in outgoing_roots {
        for base in &base_roots {
            stack.push((root.clone(), base.clone()));
        }
    }
    while let Some((new, base)) = stack.pop() {
        if new == base {
            known.trees.insert(base);
            continue;
        }
        if !visited.insert((new.clone(), base.clone())) {
            continue;
        }
        let (Some(new_tree), Some(base_tree)) = (repo.get_tree(&new)?, repo.get_tree(&base)?)
        else {
            continue;
        };
        let mut base_subtrees = std::collections::HashMap::new();
        for entry in base_tree.entries {
            match entry.kind {
                oak_core::TreeEntryKind::Blob => {
                    known.blobs.insert(entry.hash);
                }
                oak_core::TreeEntryKind::Tree => {
                    known.trees.insert(entry.hash.clone());
                    base_subtrees.insert(entry.name, entry.hash);
                }
            }
        }
        known.trees.insert(base);
        for entry in new_tree.entries {
            if entry.kind != oak_core::TreeEntryKind::Tree {
                continue;
            }
            if let Some(base_child) = base_subtrees.get(&entry.name) {
                stack.push((entry.hash, base_child.clone()));
            }
        }
    }
    Ok(known)
}

/// The refusal of a push whose tree `holder` has an entry `name` with a
/// backslash, naming the file's whole path and the first of `commits` with it.
fn backslash_name_error(
    repo: &SqliteRepository,
    commits: &[&oak_core::Commit],
    holder: &Hash,
    name: &str,
) -> OakError {
    let mut seen = std::collections::HashSet::new();
    let mut found = None;
    'commits: for commit in commits {
        let mut stack = vec![(commit.manifest_hash.clone(), String::new())];
        while let Some((hash, dir)) = stack.pop() {
            if hash == *holder {
                found = Some((commit.hash.short(), dir));
                break 'commits;
            }
            if !seen.insert(hash.clone()) {
                continue;
            }
            let Ok(Some(tree)) = repo.get_tree(&hash) else {
                continue;
            };
            stack.extend(
                tree.entries
                    .into_iter()
                    .filter(|entry| entry.kind == oak_core::TreeEntryKind::Tree)
                    .map(|entry| (entry.hash, format!("{dir}{}/", entry.name))),
            );
        }
    }
    let (commit, dir) = found.unwrap_or_default();
    OakError::InvalidPath(format!(
        "commit {commit} holds '{dir}{name}', and Oak doesn't take names with a backslash. Nothing was sent. `oak docs git` says how to leave that file out."
    ))
}

pub(super) fn collect_planned_objects(
    repo: &SqliteRepository,
    commits: &[&oak_core::Commit],
) -> Result<PlannedObjects> {
    collect_planned_objects_with_known(repo, commits, None)
}

/// [`collect_planned_objects`], leaving out the subtrees `known` says the
/// server already holds and the byte-level re-verification of its blobs: they
/// will not be sent, so their local bytes can't affect the push.
pub(super) fn collect_planned_objects_with_known(
    repo: &SqliteRepository,
    commits: &[&oak_core::Commit],
    known: Option<&ServerKnownObjects>,
) -> Result<PlannedObjects> {
    let mut known_pending: Vec<Hash> = Vec::new();
    let mut new_pending: Vec<Hash> = Vec::new();
    let mut tree_state: std::collections::HashMap<Hash, u8> = std::collections::HashMap::new();
    let mut seen_blobs = std::collections::HashSet::new();
    let mut missing_blobs = std::collections::HashSet::new();
    let mut tree_hashes = Vec::new();
    let mut blobs = Vec::new();
    let mut direct_tree_entries = 0usize;
    let mut tree_metadata_bytes = 0usize;
    for commit in commits {
        // Oak before 0.140 committed the `.git` file of a submodule or a
        // linked git worktree. No server takes one.
        if let Some(file) = commit.files.iter().find(|file| {
            file.new_blob_hash.is_some()
                && file
                    .path
                    .split('/')
                    .any(|part| oak_core::is_metadata_dir_component(part, ".git"))
        }) {
            return Err(OakError::InvalidPath(format!(
                "commit {} holds '{}', and Oak doesn't take '.git' files. Nothing was sent. `oak docs git` says how to leave that commit out.",
                commit.hash.short(),
                file.path
            )));
        }
        let wire = commit_to_wire(commit);
        oak_core::protocol::commit_data_to_core(&wire).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected outgoing commit {}: {error}; no remote state was mutated",
                commit.hash
            ))
        })?;
    }
    // A tree waits under its subtrees, already read.
    let mut stack: Vec<(Hash, Option<oak_core::Tree>)> = commits
        .iter()
        .map(|commit| (commit.manifest_hash.clone(), None))
        .collect();
    while let Some((hash, expanded)) = stack.pop() {
        if hash == oak_core::Tree::empty_hash() {
            continue;
        }
        if let Some(tree) = expanded {
            tree_state.insert(hash.clone(), 2);
            for entry in &tree.entries {
                if entry.kind != oak_core::TreeEntryKind::Blob
                    || !seen_blobs.insert(entry.hash.clone())
                {
                    continue;
                }
                let server_has = entry.hash != Blob::empty_hash()
                    && known.is_some_and(|known| known.has_blob(&entry.hash));
                // Sized in one batch after the walk.
                if server_has {
                    known_pending.push(entry.hash.clone());
                } else {
                    new_pending.push(entry.hash.clone());
                }
            }
            tree_hashes.push(hash);
            continue;
        }
        match tree_state.get(&hash) {
            Some(1) => {
                return Err(OakError::InvalidArgument(format!(
                    "push admission phase rejected outgoing tree graph: cycle at {hash}; no remote state was mutated"
                )));
            }
            Some(2) => continue,
            _ => {}
        }
        // The server holds everything under this one, and none of it is sent:
        // a small change to a large repository reads only what it changed.
        if known.is_some_and(|known| known.trees.contains(&hash)) {
            tree_state.insert(hash, 2);
            continue;
        }
        let tree = repo
            .get_tree(&hash)
            .map_err(|error| {
                OakError::InvalidArgument(format!(
                    "push admission phase rejected local tree {hash}: {error}; no remote state was mutated"
                ))
            })?
            .ok_or_else(|| {
                OakError::InvalidArgument(format!(
                    "push admission phase rejected local tree {hash}: object is missing; no remote state was mutated"
                ))
            })?;
        // Oak before 0.140 imported these names from git. No server takes one,
        // and its refusal doesn't say where the file is.
        if let Some(entry) = tree.entries.iter().find(|e| e.name.contains('\\')) {
            return Err(backslash_name_error(repo, commits, &hash, &entry.name));
        }
        let wire = oak_core::protocol::tree_to_wire(&tree);
        oak_core::protocol::tree_data_to_core(&wire).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected outgoing tree {}: {error}; no remote state was mutated",
                tree.hash
            ))
        })?;
        direct_tree_entries = direct_tree_entries.saturating_add(tree.entries.len());
        tree_metadata_bytes = tree_metadata_bytes
            .saturating_add(oak_core::protocol::staged_tree_metadata_bytes(&wire));
        tree_state.insert(hash.clone(), 1);
        let subtrees: Vec<Hash> = tree
            .entries
            .iter()
            .rev()
            .filter(|entry| entry.kind == oak_core::TreeEntryKind::Tree)
            .map(|entry| entry.hash.clone())
            .collect();
        stack.push((hash, Some(tree)));
        stack.extend(subtrees.into_iter().map(|subtree| (subtree, None)));
    }
    let new_refs: Vec<&Hash> = new_pending.iter().collect();
    for (hash, descriptor) in new_pending.iter().zip(repo.blob_descriptors(&new_refs)?) {
        // A small file kept whole is read and hashed when it is loaded to be
        // sent. Any other (in chunks, large, or not there) is checked now.
        let planned = match descriptor {
            Some((size, 0)) if !crate::transfer::is_content_defined(size) => Some(PlannedBlob {
                hash: hash.clone(),
                size,
                chunk_refs: 0,
            }),
            _ => admit_local_blob_descriptor(repo, hash)?,
        };
        match planned {
            Some(blob) => blobs.push(blob),
            None => {
                missing_blobs.insert(hash.clone());
            }
        }
    }
    let pending_refs: Vec<&Hash> = known_pending.iter().collect();
    let mut server_has_blobs = std::collections::HashSet::new();
    for (hash, descriptor) in known_pending
        .iter()
        .zip(repo.blob_descriptors(&pending_refs)?)
    {
        match descriptor {
            Some((size, chunk_refs)) => {
                server_has_blobs.insert(hash.clone());
                blobs.push(PlannedBlob {
                    hash: hash.clone(),
                    size,
                    chunk_refs,
                });
            }
            None => {
                missing_blobs.insert(hash.clone());
            }
        }
    }
    Ok(PlannedObjects {
        tree_hashes,
        blobs,
        missing_blobs,
        direct_tree_entries,
        tree_metadata_bytes,
        server_has_blobs,
    })
}

/// Most commits / missing-blob hashes listed individually in a push plan.
pub(super) const PUSH_PLAN_LIST_LIMIT: usize = 1000;

/// One outgoing commit in a push plan, in wire (parent-before-child) order.
#[derive(Debug, serde::Serialize)]
pub struct PushPlanCommitJson {
    pub hash: String,
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_parent: Option<String>,
    pub file_changes: usize,
}

/// Something the plan could not determine, and why.
#[derive(Debug, serde::Serialize)]
pub struct PushPlanIncompleteJson {
    pub reason: &'static str,
    pub detail: String,
}

/// `oak push --plan --json` (fb-471). Read-only: bound to `local_head` and
/// the observed server heads of `remote`/`repo`; any change to either makes
/// the plan stale. Append-only within `schema_version`.
#[derive(Debug, serde::Serialize)]
pub struct PushPlanJson {
    pub schema_version: u32,
    pub plan: bool,
    /// Always false: planning sends only read-only requests.
    pub mutated: bool,
    pub remote: String,
    pub repo: String,
    pub branch: String,
    pub local_head: Option<String>,
    /// The server's head for this branch when planned (null: none yet).
    pub remote_head: Option<String>,
    /// The server's repository head (`main`) when planned.
    pub repo_head: Option<String>,
    /// The repository does not exist on the server yet; push creates it.
    pub repo_will_be_created: bool,
    pub force: bool,
    /// True when every field below was determined; see `incomplete`.
    pub plan_complete: bool,
    /// True when push would publish nothing (the server already has
    /// `local_head` as this branch's head).
    pub up_to_date: bool,
    pub commit_count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<PushPlanCommitJson>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub commits_truncated: bool,
    pub tree_count: Option<usize>,
    pub blob_count: Option<usize>,
    pub declared_blob_bytes: Option<u64>,
    /// Outgoing blobs the server reported it already has (read-only
    /// `blobs/check` probe without the verified-receipt predicate); null when
    /// the probe was not possible. This is server PRESENCE, not an upload
    /// estimate: push sends every blob inline for small operations (it skips
    /// the check below its byte threshold), and the staged protocol also
    /// re-uploads present blobs that lack verified receipts. See
    /// `blob_fields_semantics`.
    pub blobs_server_has: Option<usize>,
    pub blobs_missing_on_server_count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blobs_missing_on_server: Vec<String>,
    /// Always `"server_presence_not_upload_set"`: names what the blob
    /// fields above measure so callers do not read them as bytes to send.
    pub blob_fields_semantics: &'static str,
    /// Outgoing blobs absent from the local store.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_local_blobs: Vec<String>,
    /// How push would publish this exact plan against the server's current
    /// capabilities: `ordinary` (one request), `ordinary_blob_preload`
    /// (new blobs uploaded in `preload_requests` headless requests, then one
    /// ordinary publication), `phase_one_bootstrap`,
    /// or `unavailable` (see `publication_blocked`).
    /// Absent when it could not be determined (see `incomplete`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<&'static str>,
    /// Headless blob-only requests push would send before the publication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preload_requests: Option<usize>,
    /// Present when push would refuse this plan before mutating anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_blocked: Option<PushPlanBlockedJson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<PushPlanIncompleteJson>,
    pub recommended_next_commands: Vec<String>,
}

/// Why `oak push` would refuse the planned operation, with the same stable
/// code and message its error envelope carries.
#[derive(Debug, serde::Serialize)]
pub struct PushPlanBlockedJson {
    pub code: &'static str,
    pub message: String,
}

/// `oak push --plan --json`: run push's own boundary resolution and outgoing
/// planner, plus read-only presence probes, and stop before the first
/// mutating request. Never persists a remote, links a repository, creates
/// one, re-parents, or writes local state.
pub async fn plan_json(
    path: &Path,
    remote_url: Option<&str>,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<()> {
    output::route_narration_to_stderr();
    let remote = resolve_push_remote(path, remote_url)?;
    let remote_url = remote.url;
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let branch = repo
        .get_current_branch_name()?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?;
    let owner = repo.get_metadata(MetadataKey::RepoOwner)?;
    let repo_name = repo.get_metadata(MetadataKey::RepoName)?;
    // A repository not linked yet is planned against `--repo ORG/REPO`, the
    // destination its first push would name; nothing is linked or created.
    let (owner, repo_name) = match (owner, repo_name, repo_spec) {
        (Some(owner), Some(repo_name), _) => (owner, repo_name),
        (None, _, Some(spec)) => parse_remote_identity(spec)?,
        _ => {
            return Err(OakError::InvalidArgument(
                "`oak push --plan` needs a destination: pass `--repo ORG/REPO` for a repository's first push (it never links or creates one)"
                    .to_string(),
            ))
        }
    };
    let api_key = crate::commands::credentials::effective_token_for_repository(&remote_url, &repo);
    plan_json_for_repo(
        &repo,
        &remote_url,
        &owner,
        &repo_name,
        &branch,
        api_key.as_deref(),
        force,
    )
    .await
}

/// The read-only planner behind `oak push --plan --json`, for a repository,
/// identity and branch the caller already resolved.
pub(crate) async fn plan_json_for_repo(
    repo: &SqliteRepository,
    remote_url: &str,
    owner: &str,
    repo_name: &str,
    branch: &str,
    api_key: Option<&str>,
    force: bool,
) -> Result<()> {
    output::route_narration_to_stderr();
    let branch = branch.to_string();
    let endpoint_path = format!("{owner}/{repo_name}");
    let client = crate::http::api_client();
    let local_head = repo.get_branch_head(&branch)?;

    let observed =
        fetch_push_boundaries(&client, remote_url, &endpoint_path, Some(&branch), api_key).await?;
    if observed.repo_needs_creation {
        super::publication::refuse_missing_linked_repo(repo, remote_url, &endpoint_path, api_key)?;
    }
    let boundaries = observed.boundaries.clone();

    let mut plan = PushPlanJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        plan: true,
        mutated: false,
        remote: crate::http::redact_url_userinfo(remote_url),
        repo: endpoint_path.clone(),
        branch: branch.clone(),
        local_head: local_head.as_ref().map(ToString::to_string),
        remote_head: boundaries.remote_head.as_ref().map(ToString::to_string),
        repo_head: boundaries.repo_head.as_ref().map(ToString::to_string),
        repo_will_be_created: observed.repo_needs_creation,
        force,
        plan_complete: false,
        up_to_date: false,
        commit_count: None,
        commits: Vec::new(),
        commits_truncated: false,
        tree_count: None,
        blob_count: None,
        declared_blob_bytes: None,
        blobs_server_has: None,
        blobs_missing_on_server_count: None,
        blobs_missing_on_server: Vec::new(),
        blob_fields_semantics: "server_presence_not_upload_set",
        missing_local_blobs: Vec::new(),
        transport: None,
        preload_requests: None,
        publication_blocked: None,
        incomplete: Vec::new(),
        recommended_next_commands: vec!["oak push --json".to_string()],
    };

    // Push paths this read-only plan does not model are reported, not
    // guessed: each would plan differently (or mutate) before sending.
    let bootstraps_main =
        boundaries.repo_head.is_none() && push_needs_main_bootstrap(repo, &branch)?;
    if bootstraps_main {
        // The bootstrap sends every local `main` commit; its count alone
        // decides whether one operation can carry it.
        let main_commits = repo.count_commits_for_branch(oak_core::DEFAULT_BRANCH)?;
        plan.commit_count = Some(main_commits);
        if let Err(error) = refuse_oversized_bootstrap(main_commits) {
            plan.publication_blocked = Some(PushPlanBlockedJson {
                code: "bootstrap_too_large",
                message: error.to_string(),
            });
            plan.recommended_next_commands = Vec::new();
        }
        plan.incomplete.push(PushPlanIncompleteJson {
            reason: "bootstrap_main",
            detail: "the server repository has no main; push first bootstraps main from local history as a separate operation, so only its commit count is planned here".to_string(),
        });
        return output::print_json(&plan);
    }
    if !force {
        if let Some(remote_head) = boundaries.remote_head.as_ref() {
            if push_target_diverged(repo, Some(&branch), remote_head)? {
                plan.incomplete.push(PushPlanIncompleteJson {
                    reason: "diverged",
                    detail: format!(
                        "the server branch head {remote_head} is not in local history; push would first re-parent (or ask for `oak pull`), so the outgoing commits are not known yet"
                    ),
                });
                plan.recommended_next_commands =
                    vec!["oak pull --json".to_string(), "oak push --json".to_string()];
                return output::print_json(&plan);
            }
        }
    }

    let no_server_heads = boundaries.repo_head.is_none() && boundaries.remote_head.is_none();
    let commits = plan_ordinary_branch_commits(
        repo,
        &client,
        remote_url,
        &endpoint_path,
        api_key,
        &branch,
        boundaries,
        None,
        force,
    )
    .await?;
    let refs: Vec<&oak_core::Commit> = commits.iter().collect();
    let objects = collect_planned_objects(repo, &refs)?;

    plan.up_to_date = commits.is_empty();
    plan.commit_count = Some(commits.len());
    plan.commits_truncated = commits.len() > PUSH_PLAN_LIST_LIMIT;
    plan.commits = commits
        .iter()
        .take(PUSH_PLAN_LIST_LIMIT)
        .map(|commit| PushPlanCommitJson {
            hash: commit.hash.to_string(),
            parent: commit.parent_hash.as_ref().map(ToString::to_string),
            merge_parent: commit.merge_parent_hash.as_ref().map(ToString::to_string),
            file_changes: commit.files.len(),
        })
        .collect();
    plan.tree_count = Some(objects.tree_hashes.len());
    plan.blob_count = Some(objects.blobs.len());
    plan.declared_blob_bytes = Some(
        objects
            .blobs
            .iter()
            .fold(0u64, |total, blob| total.saturating_add(blob.size)),
    );
    let mut missing_local: Vec<String> = objects
        .missing_blobs
        .iter()
        .map(ToString::to_string)
        .collect();
    missing_local.sort();
    plan.missing_local_blobs = missing_local;

    let mut remote_missing: Option<std::collections::HashSet<Hash>> = None;
    if objects.blobs.is_empty() {
        plan.blobs_server_has = Some(0);
        plan.blobs_missing_on_server_count = Some(0);
        remote_missing = Some(std::collections::HashSet::new());
    } else if observed.repo_needs_creation {
        plan.blobs_server_has = Some(0);
        plan.blobs_missing_on_server_count = Some(objects.blobs.len());
        remote_missing = Some(objects.blobs.iter().map(|blob| blob.hash.clone()).collect());
    } else {
        match remote_missing_staged_blobs(
            &client,
            remote_url,
            &endpoint_path,
            api_key,
            &objects.blobs,
        )
        .await
        {
            Ok(missing) => {
                let mut hashes: Vec<String> = missing.iter().map(ToString::to_string).collect();
                hashes.sort();
                plan.blobs_server_has = Some(objects.blobs.len().saturating_sub(missing.len()));
                plan.blobs_missing_on_server_count = Some(missing.len());
                hashes.truncate(PUSH_PLAN_LIST_LIMIT);
                plan.blobs_missing_on_server = hashes;
                remote_missing = Some(missing);
            }
            Err(error) => plan.incomplete.push(PushPlanIncompleteJson {
                reason: "blob_presence_unknown",
                detail: error.to_string(),
            }),
        }
    }
    // The transport push would select for exactly these totals, from the
    // same read-only capability probe. A plan that push would refuse must
    // say so instead of recommending the push.
    if let (Some(missing), false) = (remote_missing.as_ref(), commits.is_empty()) {
        let branch_row = repo
            .get_branch(&branch)?
            .ok_or_else(|| OakError::BranchNotFound(branch.clone()))?;
        let totals = push_operation_totals(
            &refs,
            &objects,
            &[branch_to_push_data(repo, &branch_row)?],
            crate::http::push_body_is_framed(remote_url, &endpoint_path),
        );
        let selected = if staged_protocol_required(totals) {
            select_push_transport_for_missing(
                &client,
                remote_url,
                api_key,
                totals,
                &objects,
                missing,
                FirstPublicationState {
                    pack_order: None,
                    repo_needs_creation: observed.repo_needs_creation,
                    phase_one_ordinary_allowed: no_server_heads
                        && outgoing_operation_is_self_contained(&commits),
                    // The same exclusion push applies. A plan that needs a
                    // `main` bootstrap has already returned `bootstrap_main`
                    // above, so it can never be labelled a preload.
                    blob_preload_excluded: bootstraps_main
                        .then_some(MAIN_BOOTSTRAP_PRELOAD_EXCLUSION),
                },
            )
            .await
        } else {
            Ok(PushTransportDecision::ordinary(totals))
        };
        match selected {
            Ok(decision) => {
                plan.transport = Some(decision.label());
                match decision.transport {
                    PushTransport::OrdinaryBlobPreload => {
                        plan.preload_requests = Some(decision.preload_batches.len());
                    }
                    PushTransport::StagedRequiredUnavailable => {
                        plan.publication_blocked = Some(PushPlanBlockedJson {
                            code: "push_capability_unavailable",
                            message: decision.unavailable_error().to_string(),
                        });
                        plan.recommended_next_commands = Vec::new();
                    }
                    _ => {}
                }
            }
            Err(error) => plan.incomplete.push(PushPlanIncompleteJson {
                reason: "transport_unknown",
                detail: error.to_string(),
            }),
        }
    }
    plan.plan_complete = plan.incomplete.is_empty();
    output::print_json(&plan)
}
