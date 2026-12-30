//! Remote commit metadata fetching, verification, and wire conversion.

use oak_core::{Commit, FileChange, Hash, Manifest, OakError, Repository, Result};
use serde::{Deserialize, Serialize};

use crate::output;

/// Rebuild display-only file-change metadata for a commit whose authoritative
/// row came from the server.
///
/// The server hash is already fixed; these file rows are not part of the
/// current v1 hash preimage. They keep `oak log`, branch review, and agents'
/// history inspection honest when a remote commit can be compared against
/// local manifests, such as a just-landed merge.
///
/// This is a conservative best-effort fallback. Fetch/backfill paths should
/// prefer server-provided file rows because ancestor manifests are often not
/// hydrated locally. If either side is missing, return an empty list rather
/// than pretending the whole tree changed.
pub(crate) fn files_for_remote_commit(
    repo: &dyn Repository,
    parent_hash: Option<&Hash>,
    manifest_hash: &Hash,
) -> Result<Vec<FileChange>> {
    let Some(new_manifest) = repo.get_manifest(manifest_hash)? else {
        return Ok(Vec::new());
    };
    let old_manifest = match parent_hash {
        Some(parent_hash) => {
            let Some(parent_commit) = repo.get_commit(parent_hash)? else {
                return Ok(Vec::new());
            };
            let Some(parent_manifest) = repo.get_manifest(&parent_commit.manifest_hash)? else {
                return Ok(Vec::new());
            };
            parent_manifest
        }
        None => Manifest::empty(),
    };
    // A commit's file list is in repository paths.
    repo.encode_changes(old_manifest.diff(&new_manifest))
}

#[derive(Serialize)]
pub(super) struct CommitInfoReq<'a> {
    pub(super) hashes: Vec<&'a str>,
    /// Existing `CommitInfoRequest` field: skip the tree walk. Omitted when
    /// false so the request body is byte-identical to earlier clients.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) metadata_only: bool,
    /// A commit whose whole tree is local: the server may leave out the
    /// directories that are the same in it. Older servers ignore this and
    /// send every directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<&'a str>,
}

#[derive(Deserialize)]
pub(super) struct CommitInfoResp {
    #[serde(default)]
    pub(super) commits: Vec<CommitInfoEntry>,
    /// Tree objects reachable from the returned commits' root trees.
    /// Present on current servers; older servers omit the field.
    #[serde(default)]
    pub(super) trees: Vec<oak_core::protocol::TreeData>,
}

#[derive(Deserialize)]
pub(super) struct CommitInfoEntry {
    pub(super) hash: String,
    /// The branch the commit was created on. Part of the commit hash
    /// preimage, so a backfilled ancestor can only verify under this exact
    /// name — a merge-parent ancestor from a feature branch never verifies
    /// under the parent branch's name.
    #[serde(default)]
    pub(super) branch_name: Option<String>,
    #[serde(default)]
    pub(super) parent_hash: Option<String>,
    #[serde(default)]
    pub(super) merge_parent_hash: Option<String>,
    #[serde(default)]
    pub(super) manifest_hash: Option<String>,
    #[serde(default)]
    pub(super) author: Option<String>,
    #[serde(default)]
    pub(super) message: Option<String>,
    #[serde(default)]
    pub(super) timestamp: Option<String>,
    pub(super) files: Option<Vec<oak_core::protocol::FileChangeData>>,
}

/// Subset of a commit's server-side metadata used to synthesize a
/// faithful local row for a `main` commit we fetched but didn't author.
/// Every field is optional so a metadata-fetch failure degrades at the call
/// site (no row is synthesized) rather than erroring.
#[derive(Default)]
pub(super) struct RemoteCommitMeta {
    /// The branch the commit was created on — part of the commit hash
    /// preimage (see `Commit::rehydrate_verified`), so synthesized rows must
    /// carry this exact name for verification to succeed. `None` if the
    /// server didn't return it or the fetch failed.
    pub(super) branch_name: Option<String>,
    pub(super) parent_hash: Option<Hash>,
    pub(super) merge_parent_hash: Option<Hash>,
    /// The commit's manifest hash. Needed to synthesize a faithful local row
    /// for an ancestor we backfill (the commit's content hash derives from
    /// it). `None` if the server didn't return it or the fetch failed.
    pub(super) manifest_hash: Option<Hash>,
    pub(super) author: Option<String>,
    pub(super) message: Option<String>,
    pub(super) timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub(super) files: Option<Vec<FileChange>>,
    /// Tree objects for the commit, when the server shipped them with
    /// `/commits/info`. Storing these (instead of re-walking the `tree`
    /// endpoint) preserves file modes and — critically — makes the local
    /// manifest hash equal the server's verbatim, so commit identity stays
    /// canonical (Invariant 1).
    pub(super) trees: Vec<oak_core::Tree>,
}

/// Fetch `hash`'s metadata (no trees) from `/commits/info` and return it as a
/// commit only when its fields reproduce `hash`
/// (`Commit::rehydrate_verified`). `None` when the server can't describe the
/// commit or its fields don't verify. `files` is empty when the server sent
/// no file rows.
pub(crate) async fn fetch_verified_commit(
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    hash: &Hash,
    api_key: Option<&str>,
) -> Option<Commit> {
    let meta = fetch_commit_metadata(client, remote, owner, repo_name, hash, api_key, true, None)
        .await
        .ok()?;
    let verified = Commit::rehydrate_verified(
        hash,
        meta.branch_name?,
        meta.parent_hash,
        meta.merge_parent_hash,
        meta.manifest_hash?,
        meta.author?,
        meta.message,
        meta.files.unwrap_or_default(),
        meta.timestamp?,
    );
    verified
        .map_err(|e| output::vlog(&format!("remote metadata for {}: {e}", hash.short())))
        .ok()
}

/// Store a commit `rehydrate_verified` just proved, and repair a row an older
/// binary already stored under the same hash with fields that can't
/// reproduce it (`store_commit` keeps the first row it sees). A refused
/// repair is logged and leaves the stored row as it was.
pub(crate) fn store_verified_commit(repo: &dyn Repository, commit: &Commit) -> Result<()> {
    repo.store_commit(commit)?;
    match repo.repair_commit_fields(commit) {
        Ok(_) | Err(OakError::Unsupported { .. }) => {}
        Err(e) => output::vlog(&format!(
            "left local commit {} unrepaired: {e}",
            commit.hash.short()
        )),
    }
    Ok(())
}

/// Best-effort fetch of a single commit's metadata from the server.
/// Returns `parent_hash` / `merge_parent_hash` (needed by the LCA finder)
/// plus `branch_name` / `author` / `message` / `timestamp` — all of which are
/// inputs to the commit content hash (see `Commit::with_timestamp`), so the caller
/// needs them to synthesize a local row that matches the commit it claims
/// to be. Returns `RemoteCommitMeta::default()` (all `None`) on any
/// failure; the caller then stores nothing for that commit, never a
/// placeholder row. Transport failures and non-success statuses are `Err`
/// (an HTTP failure, never an integrity failure); best-effort callers
/// degrade with `unwrap_or_default()`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_commit_metadata(
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    head: &Hash,
    api_key: Option<&str>,
    metadata_only: bool,
    base: Option<&Hash>,
) -> Result<RemoteCommitMeta> {
    let url = format!("{remote}/api/{owner}/{repo_name}/commits/info");
    let body = CommitInfoReq {
        hashes: vec![head.0.as_str()],
        metadata_only,
        base: base.map(Hash::as_str),
    };
    // A transport failure or a non-success status is an HTTP failure, not
    // "the server shipped a commit without trees": callers must be able to
    // tell an unreachable or refusing server from bad data (fb-648).
    let resp = with_auth(client.post(&url).json(&body), api_key)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        // A server that predates `/commits/info`.
        return Err(OakError::Server(
            "the remote does not serve commit metadata (/commits/info returned 404); update \
             the server before syncing this parent branch"
                .to_string(),
        ));
    }
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let parsed: CommitInfoResp = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    Ok(commit_metadata(parsed, head))
}

/// What an answer says about the commit `head`; nothing when it isn't there.
pub(super) fn commit_metadata(parsed: CommitInfoResp, head: &Hash) -> RemoteCommitMeta {
    let trees: Vec<oak_core::Tree> = parsed
        .trees
        .iter()
        .filter_map(|td| oak_core::protocol::tree_data_to_core(td).ok())
        .collect();
    let entry = match parsed.commits.into_iter().find(|c| c.hash == head.0) {
        Some(e) => e,
        None => return RemoteCommitMeta::default(),
    };
    let files = entry
        .files
        .map(|files| files.into_iter().map(file_change_from_wire).collect());
    RemoteCommitMeta {
        branch_name: entry.branch_name,
        parent_hash: entry.parent_hash.map(Hash),
        merge_parent_hash: entry.merge_parent_hash.map(Hash),
        manifest_hash: entry.manifest_hash.map(Hash),
        author: entry.author,
        message: entry.message,
        timestamp: entry
            .timestamp
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
        files,
        trees,
    }
}

pub(super) fn file_change_from_wire(file: oak_core::protocol::FileChangeData) -> FileChange {
    FileChange {
        path: file.path,
        change_type: match file.change_type.as_str() {
            "deleted" => oak_core::ChangeType::Deleted,
            "renamed" => oak_core::ChangeType::Renamed,
            "modified" => oak_core::ChangeType::Modified,
            _ => oak_core::ChangeType::Added,
        },
        old_blob_hash: file.old_blob_hash.map(Hash),
        new_blob_hash: file.new_blob_hash.map(Hash),
        old_path: file.old_path,
        old_mode: None,
        new_mode: None,
    }
}

pub(super) fn with_auth(
    builder: reqwest::RequestBuilder,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    if let Some(key) = api_key {
        builder.header("authorization", format!("Bearer {key}"))
    } else {
        builder
    }
}
