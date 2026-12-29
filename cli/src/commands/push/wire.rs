//! Wire encoding, local object admission, and refusal body handling for push.

use std::sync::Arc;

use oak_core::protocol::{
    BranchPushData as BranchData, CommitData, FileChangeData, PushRequest, TreeData,
};
use oak_core::{hash_bytes, Blob, Hash, OakError, Repository, Result, SqliteRepository};
use serde::Deserialize;

use super::blobs::verify_local_blob_stream;
use super::planning::PlannedBlob;
use crate::transfer::{self, TransferSession};

/// Minimal client-side view of `GET /api/{owner}/{name}` — the push flow only
/// needs the repo head, so it deserializes leniently rather than pulling in the
/// full `protocol::RepoResponse`.
#[derive(Deserialize)]
pub(super) struct RepoResponse {
    pub(super) head: Option<String>,
    /// The version of the encrypted paths this reader is given.
    #[serde(default)]
    pub(super) encrypted_paths: Option<String>,
    #[serde(default)]
    pub(super) push_body: Option<String>,
}

/// Subset of the per-branch GET response we need to compute `remote_head`
/// for a branch-scoped push.
#[derive(Deserialize)]
pub(super) struct BranchHeadResponse {
    pub(super) head: Option<String>,
}

pub(super) fn commit_to_wire(commit: &oak_core::Commit) -> CommitData {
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
            .map(|file| FileChangeData {
                path: file.path.clone(),
                change_type: match file.change_type {
                    oak_core::ChangeType::Added => "added".to_string(),
                    oak_core::ChangeType::Modified => "modified".to_string(),
                    oak_core::ChangeType::Deleted => "deleted".to_string(),
                    oak_core::ChangeType::Renamed => "renamed".to_string(),
                },
                old_blob_hash: file.old_blob_hash.as_ref().map(|h| h.to_string()),
                new_blob_hash: file.new_blob_hash.as_ref().map(|h| h.to_string()),
                old_path: file.old_path.clone(),
                old_mode: file
                    .old_mode
                    .map(|mode| oak_core::protocol::file_mode_to_wire(mode).to_string()),
                new_mode: file
                    .new_mode
                    .map(|mode| oak_core::protocol::file_mode_to_wire(mode).to_string()),
            })
            .collect(),
        account: None,
        merged_by: None,
    }
}

/// Verify the exact DTOs assembled by the outgoing path before any blob/chunk
/// probe, upload, repository creation, or final push. Read-only remote head
/// discovery happens first so already-owned history is not rescanned or made
/// capable of blocking an unrelated incremental push.
pub(super) fn admit_outgoing_wire_objects(
    commits: &[CommitData],
    trees: &[TreeData],
) -> Result<()> {
    for commit in commits {
        oak_core::protocol::commit_data_to_core(commit).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected outgoing commit {}: {error}; no remote state was mutated",
                commit.hash
            ))
        })?;
    }
    for tree in trees {
        oak_core::protocol::tree_data_to_core(tree).map_err(|error| {
            OakError::InvalidArgument(format!(
                "push admission phase rejected outgoing tree {}: {error}; no remote state was mutated",
                tree.hash
            ))
        })?;
    }
    Ok(())
}

pub(super) fn admit_local_blob(blob: &Blob, expected_hash: &Hash) -> Result<()> {
    let actual_size = blob.content.len() as u64;
    if blob.size != actual_size {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected local blob {expected_hash}: stored size {} does not match decoded content size {actual_size}; no remote state was mutated",
            blob.size
        )));
    }
    let actual_hash = hash_bytes(&blob.content);
    if blob.hash != *expected_hash || actual_hash != *expected_hash {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected local blob {expected_hash}: content hash mismatch (decoded bytes hash to {actual_hash}); no remote state was mutated"
        )));
    }
    Ok(())
}

pub(super) fn admit_local_blob_descriptor(
    repo: &SqliteRepository,
    expected_hash: &Hash,
) -> Result<Option<PlannedBlob>> {
    if *expected_hash == Blob::empty_hash() {
        oak_core::ensure_empty_blob(repo, expected_hash)?;
    }
    let Some(size) = repo.get_blob_size(expected_hash)? else {
        return Ok(None);
    };
    if let Some(mut chunks) = repo.get_blob_chunks(expected_hash)? {
        if !chunks.is_empty() {
            chunks.sort_by_key(|chunk| chunk.offset);
            let mut expected_offset = 0u64;
            let mut hasher = blake3::Hasher::new();
            let chunk_refs = chunks.len();
            for chunk in chunks {
                if chunk.offset != expected_offset {
                    return Err(OakError::InvalidArgument(format!(
                        "push admission phase rejected local blob {expected_hash}: chunk mapping starts at {}, expected {expected_offset}; no remote state was mutated",
                        chunk.offset
                    )));
                }
                let bytes = repo.get_chunk(&chunk.hash)?.ok_or_else(|| {
                    OakError::InvalidArgument(format!(
                        "push admission phase rejected local blob {expected_hash}: chunk {} is missing; no remote state was mutated",
                        chunk.hash
                    ))
                })?;
                if bytes.len() != chunk.length as usize || hash_bytes(&bytes) != chunk.hash {
                    return Err(OakError::InvalidArgument(format!(
                        "push admission phase rejected local blob {expected_hash}: chunk {} fails size/hash verification; no remote state was mutated",
                        chunk.hash
                    )));
                }
                hasher.update(&bytes);
                expected_offset = expected_offset
                    .checked_add(chunk.length as u64)
                    .ok_or_else(|| {
                        OakError::InvalidArgument(format!(
                            "push admission phase rejected local blob {expected_hash}: chunk offsets overflow; no remote state was mutated"
                        ))
                    })?;
            }
            let actual = Hash(hasher.finalize().to_hex().to_string());
            if expected_offset != size || &actual != expected_hash {
                return Err(OakError::InvalidArgument(format!(
                    "push admission phase rejected local blob {expected_hash}: streamed chunk chain is {expected_offset} bytes and hashes to {actual}, expected {size} bytes; no remote state was mutated"
                )));
            }
            return Ok(Some(PlannedBlob {
                hash: expected_hash.clone(),
                size,
                chunk_refs,
            }));
        }
    }
    // A small blob is read and hashed once, when it is loaded to be sent.
    if transfer::is_content_defined(size) {
        // Stream and hash; a large blob is never held whole.
        verify_local_blob_stream(repo, expected_hash, size)?;
    }
    Ok(Some(PlannedBlob {
        hash: expected_hash.clone(),
        size,
        chunk_refs: 0,
    }))
}

pub(crate) fn admit_commit_file_changes(
    repo: &SqliteRepository,
    commit: &oak_core::Commit,
) -> Result<()> {
    // Git imports intentionally omit per-commit file records. Their tree is
    // still authoritative and admitted separately; a non-empty file list,
    // however, must close over the parent/current manifests it claims.
    if commit.files.is_empty() {
        return Ok(());
    }
    let fail = |detail: String| {
        OakError::InvalidArgument(format!(
            "push admission phase rejected outgoing commit {}: file-change closure {detail}; no remote state was mutated",
            commit.hash
        ))
    };
    let parent_root = match &commit.parent_hash {
        Some(parent_hash) => Some(
            repo.get_commit(parent_hash)?
                .ok_or_else(|| {
                    fail(format!(
                        "cannot validate old-side references because parent {parent_hash} is not materialized locally"
                    ))
                })?
                .manifest_hash,
        ),
        None => None,
    };
    // Only what differs between the two trees can be claimed, so only the
    // directories on the way to it are read.
    let mut missing: Option<Hash> = None;
    let mut unreadable: Option<(Hash, String)> = None;
    let mut fetch = |hash: &Hash| -> Result<oak_core::Tree> {
        match repo.get_tree(hash) {
            Ok(Some(tree)) => Ok(tree),
            Ok(None) => {
                missing.get_or_insert_with(|| hash.clone());
                Err(OakError::ManifestNotFound(hash.to_string()))
            }
            Err(error) => {
                unreadable.get_or_insert_with(|| (hash.clone(), error.to_string()));
                Err(error)
            }
        }
    };
    let sides = oak_core::diff_tree_entries(
        parent_root.as_ref(),
        Some(&commit.manifest_hash),
        &mut fetch,
    );
    if let Some((hash, error)) = unreadable {
        return Err(OakError::InvalidArgument(format!(
            "push admission phase rejected local tree {hash}: {error}; no remote state was mutated"
        )));
    }
    if let Some(hash) = missing {
        let which = if parent_root.as_ref() == Some(&hash) {
            "parent manifest"
        } else {
            "current manifest"
        };
        return Err(fail(format!("{which} {hash} is not materialized locally")));
    }
    let (old, new) = sides?;
    let side = |entries| oak_core::Manifest {
        hash: oak_core::Tree::empty_hash(),
        entries,
    };
    oak_core::validate_manifest_transition(&side(old), &side(new), &commit.files).map_err(fail)
}

pub(super) struct PreloadRequestContext<'a> {
    pub(super) client: &'a reqwest::Client,
    pub(super) repo: &'a SqliteRepository,
    pub(super) remote: &'a str,
    pub(super) endpoint_path: &'a str,
    pub(super) api_key: Option<&'a str>,
    pub(super) request_path: String,
    pub(super) repo_head: std::sync::Mutex<Option<Hash>>,
    pub(super) total_requests: usize,
    /// Ask the server to keep the batch's small files together as packs
    /// (an import's history-only files). A server that doesn't know the
    /// field stores them as objects of their own.
    pub(super) pack_blobs: bool,
    pub(super) framed: bool,
    pub(super) transfer: &'a Arc<TransferSession>,
}

/// A blob-only push request with the `pack_blobs` field set.
#[derive(serde::Serialize)]
pub(super) struct PackedPushRequest<'a> {
    #[serde(flatten)]
    pub(super) request: &'a PushRequest,
    pub(super) pack_blobs: bool,
}

pub(super) const JSON_CONTENT_TYPE: &str = "application/json";

/// The error for a refused publication to `endpoint_path`: the credential when
/// that is what the server wouldn't take, else the status, and the reason if
/// it is one Oak knows ([`oak_core::push_refusal`]), said in our own words.
/// The body itself isn't printed.
pub(super) async fn refusal<'a>(
    response: reqwest::Response,
    endpoint_path: &str,
    sent_paths: impl Iterator<Item = &'a str>,
    what: &str,
) -> OakError {
    let status = response.status();
    if let Some(error) = refused_by_status(&response, endpoint_path) {
        return error;
    }
    let body = crate::http::bounded_publication_body(response)
        .await
        .unwrap_or_default();
    refusal_from(status, &body, sent_paths, what)
}

/// The refusals the status alone tells: a credential the server won't take,
/// or a repository it doesn't show.
pub(super) fn refused_by_status(
    response: &reqwest::Response,
    endpoint_path: &str,
) -> Option<OakError> {
    crate::http::credential_refusal(response).or_else(|| {
        (response.status() == reqwest::StatusCode::NOT_FOUND)
            .then(|| OakError::RemoteRepoNotFound(endpoint_path.to_string()))
    })
}

/// The rest of [`refusal`], of a body already read.
pub(super) fn refusal_from<'a>(
    status: reqwest::StatusCode,
    body: &[u8],
    sent_paths: impl Iterator<Item = &'a str>,
    what: &str,
) -> OakError {
    OakError::Server(known_refusal(body, sent_paths).map_or_else(
        || {
            format!(
                "{what} was rejected with HTTP {status}; the response body was omitted because remote diagnostics may contain secrets"
            )
        },
        |reason| format!("{what} was rejected with HTTP {status}: {reason}"),
    ))
}

/// The refusal of a push that has a forgotten file, naming the file: the
/// server says only its hash. `sent` is `(path, content hash)`.
pub(super) fn forgotten_refusal<'a>(
    body: &[u8],
    sent: impl Iterator<Item = (&'a str, &'a str)>,
) -> Option<OakError> {
    use oak_core::push_refusal::PushRefusal;
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let PushRefusal::Forgotten { file } = PushRefusal::from_message(body.get("error")?.as_str()?)?
    else {
        return None;
    };
    let mut paths: Vec<&str> = sent
        .filter(|(_, hash)| *hash == file)
        .map(|(path, _)| path)
        .collect();
    paths.sort_unstable();
    paths.dedup();
    let named = match paths.as_slice() {
        [] => format!("a file whose content (hash {file})"),
        paths => format!("{}, whose content", paths.join(", ")),
    };
    Some(OakError::Server(format!(
        "This push has {named} was removed from the repository with `oak forget` and can't be \
         added again. Nothing was published. Every commit in the push has to be without it: \
         start a new branch from main and bring over your other changes"
    )))
}

/// `path`, if it or something under it is among `sent`.
pub(super) fn sent_path<'a>(path: &str, mut sent: impl Iterator<Item = &'a str>) -> String {
    let under = format!("{path}/");
    if sent.any(|s| s == path || s.starts_with(&under)) {
        format!("'{path}'")
    } else {
        "a path in this push".to_string()
    }
}

/// The scopes a key can lack, as the server names them.
const SCOPES: [&str; 5] = ["read", "write", "merge", "admin", "release"];

/// What to say of a folder another branch has. The branch is named only if
/// what the server sent reads as a branch's name.
pub(crate) fn folder_taken(folder: &str, branch: Option<&str>) -> String {
    let holder = branch
        .filter(|name| crate::commands::others::plain_branch_name(name))
        .map_or("another branch".to_string(), |name| format!("'{name}'"));
    format!(
        "Only one open branch at a time can change {folder}, and {holder} has it. \
         It is free again once that branch is merged or closed"
    )
}

/// The reason in a refusal's body, if it is one Oak knows. A path is repeated
/// only if this push sent it.
pub(crate) fn known_refusal<'a>(
    body: &[u8],
    sent_paths: impl Iterator<Item = &'a str>,
) -> Option<String> {
    use oak_core::push_refusal::PushRefusal;
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let refusal = PushRefusal::from_message(body.get("error")?.as_str()?)?;
    let text = match refusal {
        PushRefusal::PathRestricted { path } => format!(
            "You can't change {}: a path rule restricts it",
            sent_path(&path, sent_paths)
        ),
        PushRefusal::OutsideView { path } => format!(
            "{} is outside this partial checkout: you can't read it, or didn't clone it",
            sent_path(&path, sent_paths)
        ),
        PushRefusal::MergePathRestricted { path } => {
            let named = sent_path(&path, sent_paths);
            let named = if named.starts_with('\'') {
                &named
            } else {
                "a path"
            };
            format!("This merge changes {named} that a path rule keeps you from writing")
        }
        PushRefusal::FolderTaken { path, branch } => {
            let folder = if path == "/" {
                "this repository".to_string()
            } else {
                sent_path(&path, sent_paths)
            };
            folder_taken(&folder, branch.as_deref())
        }
        PushRefusal::GrantedKey { .. } | PushRefusal::OrgAgentKey { .. } => {
            "This key can read and push, and no more. This takes a person's sign-in".to_string()
        }
        PushRefusal::ReadOnlyKey => "This key can only read".to_string(),
        PushRefusal::MissingScope { scope, .. } => {
            match SCOPES.iter().find(|known| **known == scope) {
                Some(scope) => format!("This key doesn't have the '{scope}' scope"),
                None => "This key's scopes don't cover this".to_string(),
            }
        }
        PushRefusal::NothingToMerge { .. } => "The branch has no changes from main".to_string(),
        PushRefusal::NoCommitsToMerge { .. } => "The branch has no commits".to_string(),
        known => known.message(),
    };
    Some(text.trim_end_matches('.').to_string())
}

/// A push as it goes on the wire.
pub(super) struct WireBody {
    pub(super) bytes: Vec<u8>,
    pub(super) content_type: &'static str,
}

/// A file as a framed body carries it and the server keeps it: like
/// [`oak_core::chunk_encode`], at a higher level. Small files take little of
/// either, and what this saves is saved again on every download.
fn encode_file(content: &[u8]) -> Vec<u8> {
    const LEVEL: i32 = 6;
    match zstd::bulk::compress(content, LEVEL) {
        Ok(stored) if stored.len() < content.len() => stored,
        _ => content.to_vec(),
    }
}

/// Encode `request`: framed, with its inline files' bytes after the JSON, when
/// the server reads that and there are files to carry; JSON otherwise. The
/// request is left as it was. `pack` sets `pack_blobs` in the JSON form; the
/// server packs the files of a framed one anyway.
pub(super) fn push_wire_body(
    request: &mut PushRequest,
    pack: Option<bool>,
    framed: bool,
) -> Result<WireBody> {
    use rayon::prelude::*;

    let inline: Vec<usize> = request
        .blobs
        .iter()
        .enumerate()
        .filter(|(_, blob)| !blob.content.is_empty())
        .map(|(index, _)| index)
        .collect();
    let stored: Vec<(usize, Vec<u8>)> = if framed {
        inline
            .par_iter()
            .map(|&index| (index, encode_file(&request.blobs[index].content)))
            .collect()
    } else {
        Vec::new()
    };
    let fits = stored.len() <= oak_core::push_body::MAX_FILES
        && stored.iter().map(|(_, bytes)| bytes.len()).sum::<usize>()
            <= oak_core::push_body::MAX_STORED_BYTES
        && inline
            .iter()
            .map(|&index| request.blobs[index].content.len())
            .sum::<usize>()
            <= oak_core::push_body::MAX_CONTENT_BYTES;
    if !stored.is_empty() && fits {
        let contents: Vec<(usize, Vec<u8>)> = stored
            .iter()
            .map(|(index, _)| (*index, std::mem::take(&mut request.blobs[*index].content)))
            .collect();
        let bytes = oak_core::push_body::encode(request, &stored);
        for (index, content) in contents {
            request.blobs[index].content = content;
        }
        return Ok(WireBody {
            bytes: bytes?,
            content_type: oak_core::push_body::CONTENT_TYPE,
        });
    }
    let bytes = if pack == Some(true) {
        serde_json::to_vec(&PackedPushRequest {
            request,
            pack_blobs: true,
        })
    } else {
        serde_json::to_vec(request)
    }
    .map_err(|e| OakError::InvalidArgument(format!("could not encode the push: {e}")))?;
    Ok(WireBody {
        bytes,
        content_type: JSON_CONTENT_TYPE,
    })
}

/// Helper to add auth header to a request builder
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

pub(super) fn branch_to_push_data(
    repo: &dyn oak_core::Repository,
    branch: &oak_core::Branch,
) -> oak_core::Result<BranchData> {
    Ok(BranchData {
        name: branch.name.clone(),
        description: branch.description.clone(),
        parent_branch: branch.parent_branch.clone(),
        status: branch.status.to_string(),
        created_at: branch.created_at.to_rfc3339(),
        close_reason: branch
            .close_reason
            .as_ref()
            .map(|reason| reason.as_str().to_string()),
        description_unedited: !repo.branch_description_pending(&branch.name)?,
    })
}
