//! Wire protocol types for the Oak push/pull/clone sync protocol.
//!
//! These are the request/response DTOs exchanged over HTTP between an Oak
//! client (the `oak` CLI) and an Oak server. They are the **single source of
//! truth** for the wire format, shared by every party that speaks it:
//!
//!   * the `oak` CLI (client), and
//!   * the hosted server (the oak.space product).
//!
//! Keeping them here — rather than copied into each crate — means the
//! implementations cannot silently drift apart, which is the failure mode this
//! module exists to prevent.
//!
//! ## Rules for editing
//!
//! 1. **Every type derives both `Serialize` and `Deserialize`.** A given party
//!    only ever serializes one direction (the client serializes requests and
//!    deserializes responses; a server does the reverse), but because the
//!    parties live in different crates we derive both on everything so each can
//!    use a type in whichever direction it needs.
//! 2. **Preserve the serde attributes exactly.** `#[serde(default)]` and
//!    `skip_serializing_if` encode forward/backward compatibility with older
//!    clients and servers (the comments note which fields older peers omit).
//!    Changing them breaks wire compatibility with already-deployed CLIs.
//! 3. **These DTOs are distinct from the domain model** (`Blob`, `Commit`,
//!    `Tree`, …). Don't merge them — they serialize differently. The
//!    [`crate::protocol::tree_data_to_core`] / [`crate::protocol::tree_to_wire`] helpers convert between the two.

use serde::{Deserialize, Serialize};

use crate::{
    ChangeType, Commit, FileChange, FileMode, Hash, Listing, ListingLimit, Tree, TreeEntry,
    TreeEntryKind,
};

pub const STAGED_ENVELOPE_MAX_COMMITS: usize = 500;
pub const STAGED_OPERATION_MAX_COMMITS: usize = 100_000;
pub const STAGED_MAX_TREE_OBJECTS: usize = 100_000;
pub const STAGED_MAX_DIRECT_TREE_ENTRIES: usize = 1_000_000;
pub const STAGED_MAX_FILE_CHANGES: usize = 250_000;
pub const STAGED_MAX_CANONICAL_METADATA_BYTES: usize = 64 * 1024 * 1024;
/// The chunks one file may have, as the request that publishes it lists them
/// all: about 800 GB. Not a limit on what a push carries.
pub const MAX_BLOB_CHUNK_REFS: usize = 800_000;
pub const STAGED_MAX_BLOBS: usize = 50_000;
pub const STAGED_ABORT_PROTOCOL: &str = "v1";
pub const KNOWN_LOSS_PROTOCOL: &str = "report_v1";
/// `retention_protocol=expired_v1`: the client accepts `missing_content`
/// entries with reason [`RETENTION_EXPIRED_REASON`] — historical file versions
/// whose content the server's retention rules expired. Servers without
/// retention ignore the parameter.
pub const RETENTION_PROTOCOL: &str = "expired_v1";
/// `/pull?compact=v1`: the client rebuilds what the response can leave out
/// ([`expand_compact_pull`]). Servers that predate it ignore the parameter
/// and send everything.
pub const PULL_COMPACT_V1: &str = "v1";
/// `/pull?body=zstd`: the client reads an answer of type
/// [`PULL_ZSTD_CONTENT_TYPE`], the usual JSON compressed with zstd. Asked for
/// in the query and named by its type, not as a `Content-Encoding`, because a
/// proxy in between may take part in those. Servers that predate it ignore the
/// parameter and answer `application/json`.
pub const PULL_BODY_ZSTD: &str = "zstd";
pub const PULL_ZSTD_CONTENT_TYPE: &str = "application/zstd";
/// `missing_content[].reason_code` for content operator adjudication declared
/// permanently unavailable.
pub const OPERATOR_LOSS_REASON: &str = "operator_adjudicated_loss";
/// `missing_content[].reason_code` for content a retention rule expired.
pub const RETENTION_EXPIRED_REASON: &str = "retention_expired";
pub const ORDINARY_BOOTSTRAP_PROTOCOL: &str = "headless_preload_v1";
pub const MAPPING_PROOF_MAX_BLOBS: usize = 128;
pub const MAPPING_PROOF_MAX_SET_CHUNK_REFS: usize = 131_072;
pub const MAPPING_PROOF_MAX_CHUNK_BYTES: u64 = 64 * 1024 * 1024;
pub const MAPPING_PROOF_PAGE_CHUNK_REFS: usize = 10_000;

pub fn staged_branch_metadata_bytes(branch: &BranchPushData) -> usize {
    branch
        .name
        .len()
        .saturating_add(branch.description.as_ref().map_or(0, String::len))
        .saturating_add(branch.parent_branch.as_ref().map_or(0, String::len))
        .saturating_add(branch.created_at.len())
        .saturating_add(branch.status.len())
        .saturating_add(branch.close_reason.as_ref().map_or(0, String::len))
}

pub fn staged_commit_metadata_bytes(commit: &CommitData) -> usize {
    commit
        .hash
        .len()
        .saturating_add(commit.branch_name.len())
        .saturating_add(commit.manifest_hash.len())
        .saturating_add(commit.author.len())
        .saturating_add(commit.message.as_ref().map_or(0, String::len))
        .saturating_add(commit.files.iter().fold(0usize, |total, file| {
            total
                .saturating_add(file.path.len())
                .saturating_add(file.old_path.as_ref().map_or(0, String::len))
                .saturating_add(160)
        }))
}

pub fn staged_tree_metadata_bytes(tree: &TreeData) -> usize {
    tree.entries.iter().fold(0usize, |total, entry| {
        total
            .saturating_add(entry.name.len())
            .saturating_add(entry.hash.len())
            .saturating_add(16)
    })
}

// ---------------------------------------------------------------------------
// Repository metadata
// ---------------------------------------------------------------------------

/// Repository info response.
#[derive(Serialize, Deserialize)]
pub struct RepoResponse {
    pub name: String,
    pub description: Option<String>,
    pub head: Option<String>,
    pub is_public: bool,
    pub owner: Option<String>,
    pub emoji: Option<String>,
    pub updated_at: Option<String>,
    /// Content-addressing format of the repository (`"v2"` when upgraded;
    /// omitted for `"v1"` repositories for backwards compatibility).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_format: Option<String>,
}

/// List of repositories response.
#[derive(Serialize, Deserialize)]
pub struct RepoListResponse {
    pub repos: Vec<RepoResponse>,
}

/// Create repository request.
#[derive(Serialize, Deserialize)]
pub struct CreateRepoRequest {
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub is_public: bool,
    /// Slug of the organization to create the repo under. When provided, the repo
    /// is owned by the organization and the caller must have write access to it.
    /// Mutually exclusive with personal ownership — if omitted, the repo is
    /// owned by the authenticated user. (Ignored by org-less servers.)
    #[serde(default)]
    pub organization_slug: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared object carriers
// ---------------------------------------------------------------------------

/// Commit data for transfer.
#[derive(Serialize, Deserialize, Clone)]
pub struct CommitData {
    pub hash: String,
    pub branch_name: String,
    pub parent_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_parent_hash: Option<String>,
    pub manifest_hash: String,
    pub author: String,
    /// Nullable on the wire: only present for main-branch squash-merge
    /// commits, where it's the merged branch's description. Every other
    /// commit has `None` here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub timestamp: String,
    pub files: Vec<FileChangeData>,
    /// Sent by a server with commit metadata: the account that pushed the
    /// commit. `author` is part of the hash and only what a client wrote.
    #[serde(default, skip_serializing)]
    pub account: Option<String>,
    /// The account that had the server make it (a merge).
    #[serde(default, skip_serializing)]
    pub merged_by: Option<String>,
}

/// File change data.
#[derive(Serialize, Deserialize, Clone)]
pub struct FileChangeData {
    pub path: String,
    pub change_type: String,
    pub old_blob_hash: Option<String>,
    pub new_blob_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_mode: Option<String>,
}

/// Chunk reference for chunked blob transfer.
#[derive(Serialize, Deserialize, Clone)]
pub struct ChunkRefData {
    pub hash: String,
    pub offset: u64,
    pub size: u32,
}

/// Blob data for transfer.
#[derive(Serialize, Deserialize, Clone)]
pub struct BlobData {
    pub hash: String,
    pub content: Vec<u8>,
    pub size: u64,
    /// Chunk metadata for large/chunked blobs (empty for small blobs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkRefData>,
}

/// Tree object for wire transfer. One row per directory; entries are the
/// tree's direct children (sub-trees + blobs). The receiver stores via
/// `store_tree`, which computes the hash and persists the entries.
#[derive(Serialize, Deserialize, Clone)]
pub struct TreeData {
    pub hash: String,
    pub entries: Vec<TreeEntryData>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct TreeEntryData {
    pub name: String,
    /// "tree" or "blob".
    pub kind: String,
    /// Hash of the child tree (when kind=="tree") or blob (when kind=="blob").
    pub hash: String,
    /// "regular" | "executable" | "symlink" for blobs; "tree" for trees.
    pub mode: String,
    /// A blob entry's size in bytes, when the sender knows it. Not part of
    /// the tree's hash; peers that predate it leave it out and ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

// ---------------------------------------------------------------------------
// Push
// ---------------------------------------------------------------------------

/// Push request.
#[derive(Serialize, Deserialize)]
pub struct PushRequest {
    pub expected_head: Option<String>,
    /// The client's last-known head for the branch being pushed. When set,
    /// the server uses this for conflict detection on the branch (instead of
    /// or in addition to the global `expected_head`). Older clients omit
    /// this field; the server falls back to the legacy global-head check.
    #[serde(default)]
    pub expected_branch_head: Option<String>,
    #[serde(default)]
    pub force: bool,
    pub branch: Option<BranchPushData>,
    pub commits: Vec<CommitData>,
    pub blobs: Vec<BlobData>,
    /// Tree objects reachable from each commit's root tree. Replaces the
    /// pre-trees `manifests` field. Sent in arbitrary order — no FK between
    /// trees, so the server can store them as a batch.
    #[serde(default)]
    pub trees: Vec<TreeData>,
    /// Content-addressing format of the objects in this push (`"v2"` when
    /// pushing to a v2 repository; omitted for `"v1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_format: Option<String>,
}

/// Branch push data (branch-like container metadata).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct BranchPushData {
    pub name: String,
    pub description: Option<String>,
    pub parent_branch: Option<String>,
    pub status: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
    /// The description hasn't been edited here since it last matched the
    /// server's, so one the branch already has there stays: it may have been
    /// written elsewhere since. Peers that predate this leave it out and
    /// ignore it, and the description sent replaces the stored one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub description_unedited: bool,
}

/// Push response.
#[derive(Serialize, Deserialize)]
pub struct PushResponse {
    pub success: bool,
    pub new_head: Option<String>,
    pub message: String,
    /// Present when the push was made from a view (`view_protocol=view_v1`):
    /// `new_head` is then the *view* head, and `view.commits` maps each
    /// pushed view commit to the full commit the server grafted it into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<ViewResponseData>,
}

// ---------------------------------------------------------------------------
// Pull
// ---------------------------------------------------------------------------

/// Pull query parameters.
#[derive(Serialize, Deserialize)]
pub struct PullQuery {
    pub since: Option<String>,
    pub branch_name: Option<String>,
    /// Force pull: skip conflict check and return all commits from remote HEAD.
    #[serde(default)]
    pub force: bool,
    /// Highest branch_renames.id the client has already applied. Server
    /// returns events with id > since_rename_id so the client can replay
    /// any renames performed by other clones since its last pull.
    #[serde(default)]
    pub since_rename_id: i64,
    /// Shallow-clone depth. When set (and no `branch_name` is given — i.e. the
    /// clone case), the server returns only the most recent `depth` commits on
    /// the default branch instead of the full reachable history. `oak clone`
    /// fetches the full history by default (no `depth`); `oak clone --shallow`
    /// sends `depth=1`. Ignored on branch-scoped pulls. A value of `0` is
    /// treated as "no limit" (same as unset).
    pub depth: Option<u32>,
    /// Explicit opt-in to structured operator-adjudicated known-loss reports.
    /// Omitted for legacy peers so adding the protocol does not change their
    /// pull behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_loss_protocol: Option<String>,
    /// Explicit opt-in to retention-expired reports
    /// ([`RETENTION_PROTOCOL`]). Omitted for legacy peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_protocol: Option<String>,
}

/// Branch pull data (branch-like container metadata).
#[derive(Serialize, Deserialize)]
pub struct BranchPullData {
    pub name: String,
    pub description: Option<String>,
    pub parent_branch: Option<String>,
    pub status: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
    /// Authoritative head commit hash for this branch when that commit is
    /// included in the response. Allows clients to resolve branch heads even
    /// after a branch rename where commits retain their immutable origin
    /// `branch_name`. Omitted when absent or excluded by a shallow response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// Branch rename event included in pull responses so other clones can
/// replay renames against their local repos. Ordered by `id` ASC.
#[derive(Serialize, Deserialize)]
pub struct BranchRenameData {
    pub id: i64,
    pub old_name: String,
    pub new_name: String,
    pub renamed_at: String,
}

/// Content deliberately omitted: an operator adjudicated legacy bytes as
/// permanently unavailable ([`OPERATOR_LOSS_REASON`], under
/// [`KNOWN_LOSS_PROTOCOL`]), or a retention rule expired a historical version
/// ([`RETENTION_EXPIRED_REASON`], only to clients that sent
/// [`RETENTION_PROTOCOL`]). This is distinct from access-restricted content and
/// from unexpected corruption, both of which retain their existing behavior.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct MissingContentData {
    pub kind: String,
    pub hash: String,
    pub reason_code: String,
}

/// Pull response.
#[derive(Serialize, Deserialize)]
pub struct PullResponse {
    pub head: Option<String>,
    pub branch: Option<BranchPullData>,
    pub branches: Vec<BranchPullData>,
    pub commits: Vec<CommitData>,
    pub blobs: Vec<BlobData>,
    /// Tree objects reachable from each returned commit's root tree.
    /// Replaces the pre-trees `manifests` field.
    pub trees: Vec<TreeData>,
    /// Rename events with id > the client's `since_rename_id`. Older
    /// servers omit this field; clients should default it to an empty
    /// list when missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renames: Vec<BranchRenameData>,
    /// Blob hashes whose content was withheld from `blobs` because path-based
    /// permissions deny this caller. Distinguishes "an admin restricted this
    /// path" from "the server is missing data" so clients can skip the files
    /// with an access message instead of failing the pull as corrupt.
    /// Sparse-clone (out-of-cone) withholding is not listed — the client asked
    /// for that itself. Older servers omit the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted_blobs: Vec<String>,
    /// Operator-adjudicated historical content that the server cannot return.
    /// Older servers omit the field; clients request this behavior explicitly
    /// through the versioned known-loss protocol.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_content: Vec<MissingContentData>,
    /// The tag snapshot for clients that send `tags=v1`. Per-repo releases are
    /// gone, so current servers answer with an empty snapshot, which tells
    /// older CLIs to drop any tags they cached. Absent when not requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<TagData>>,
    /// Present when the server answered from a view. `commits` and `trees`
    /// are then view commits and pruned trees; older servers (and requests
    /// without `view_protocol`) omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<ViewResponseData>,
    /// Present when the caller can read encrypted paths: what
    /// `/encrypted-paths` would answer, as [`crate::crypt::EncryptedPaths::version`].
    /// A client whose stored version differs asks for them again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_paths: Option<String>,
    /// Content-addressing format of the repository (`"v2"` for v2 repos;
    /// omitted for `"v1"` repos).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_format: Option<String>,
    /// `compact=v1` only: files that are their own single chunk, as
    /// `[hash, size]`, left out of `blobs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub single_chunk_blobs: Vec<(String, u64)>,
    /// `compact=v1` only: commits sent with an empty `files` because the list
    /// is every file of their tree, added ([`files_added_from_trees`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_from_trees: Vec<String>,
}

/// Every file of the tree `root`, as added, in path order: the file list of
/// a commit that starts from nothing. `None` when a tree under `root` isn't
/// in `trees`, or when it lists more than [`ListingLimit::WHOLE_TREE`]: the
/// trees aren't checked yet, and a few that name each other could list more
/// files than memory holds.
pub fn files_added_from_trees(root: &str, trees: &[TreeData]) -> Option<Vec<FileChangeData>> {
    let by_hash: std::collections::HashMap<&str, &TreeData> = trees
        .iter()
        .map(|tree| (tree.hash.as_str(), tree))
        .collect();
    let mut listing = Listing::new(ListingLimit::WHOLE_TREE);
    let mut files = Vec::new();
    let mut stack = vec![(by_hash.get(root)?, String::new())];
    while let Some((tree, prefix)) = stack.pop() {
        for entry in &tree.entries {
            let path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            listing.add(&path).ok()?;
            if entry.kind == "tree" {
                stack.push((by_hash.get(entry.hash.as_str())?, path));
            } else {
                files.push(FileChangeData {
                    path,
                    change_type: "added".to_string(),
                    old_blob_hash: None,
                    new_blob_hash: Some(entry.hash.clone()),
                    old_path: None,
                    old_mode: None,
                    new_mode: None,
                });
            }
        }
    }
    files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Some(files)
}

/// Whether `files` is exactly what [`files_added_from_trees`] rebuilds.
pub fn files_are_added_tree(files: &[FileChangeData], rebuilt: &[FileChangeData]) -> bool {
    files.len() == rebuilt.len()
        && files.iter().zip(rebuilt).all(|(file, built)| {
            file.path == built.path
                && file.change_type == built.change_type
                && file.old_blob_hash.is_none()
                && file.new_blob_hash == built.new_blob_hash
                && file.old_path.is_none()
                && file.old_mode.is_none()
                && file.new_mode.is_none()
        })
}

/// Undo what `compact=v1` left out of a pull response: single-chunk files
/// back into `blobs`, and the file lists of `files_from_trees` commits from
/// their trees. Commit hashes cover the file lists, so a wrong rebuild fails
/// when the commits are checked.
pub fn expand_compact_pull(response: &mut PullResponse) -> Result<(), String> {
    for (hash, size) in std::mem::take(&mut response.single_chunk_blobs) {
        let length =
            u32::try_from(size).map_err(|_| format!("single-chunk file {hash} is too large"))?;
        response.blobs.push(BlobData {
            chunks: vec![ChunkRefData {
                hash: hash.clone(),
                offset: 0,
                size: length,
            }],
            hash,
            content: Vec::new(),
            size,
        });
    }
    let derived = std::mem::take(&mut response.files_from_trees);
    if derived.is_empty() {
        return Ok(());
    }
    let derived: std::collections::HashSet<String> = derived.into_iter().collect();
    for commit in &mut response.commits {
        if !derived.contains(&commit.hash) {
            continue;
        }
        if !commit.files.is_empty() {
            return Err(format!(
                "commit {} has a file list and is also marked as rebuilt from its tree",
                commit.hash
            ));
        }
        commit.files =
            files_added_from_trees(&commit.manifest_hash, &response.trees).ok_or_else(|| {
                format!(
                    "the trees of commit {} needed to rebuild its file list are missing or too large",
                    commit.hash
                )
            })?;
    }
    Ok(())
}

/// Query value for `/pull?tags=` and the `release_protocol` capability.
pub const RELEASE_PROTOCOL_V1: &str = "v1";

/// One tag as `/pull?tags=v1` shipped it while per-repo releases existed.
/// Kept for wire compatibility; current servers send none.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct TagData {
    pub name: String,
    pub commit: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub finalized: bool,
    #[serde(default)]
    pub created_by: String,
    pub created_at: String,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub revision: i64,
    #[serde(default)]
    pub assets: Vec<TagAssetData>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct TagAssetData {
    pub name: String,
    pub blob_hash: String,
    pub size: u64,
    #[serde(default = "default_asset_content_type")]
    pub content_type: String,
}

fn default_asset_content_type() -> String {
    "application/octet-stream".to_string()
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

/// View selection for `pull`, `commits/info` and `push`, sent as **query
/// parameters** (`?view_protocol=view_v1&view=...`) next to each endpoint's
/// own query or body. Keeping it out of the request bodies means servers and
/// clients that predate views build those DTOs unchanged, and a server that
/// ignores the parameters answers with full trees and no
/// [`ViewResponseData`] — which is how a client detects it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewQuery {
    /// [`crate::view::VIEW_PROTOCOL`] to opt in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_protocol: Option<String>,
    /// The requested view in [`crate::ViewSpec::to_canonical`] form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
}

impl ViewQuery {
    /// A `view_v1` request for `view`.
    pub fn new(view: Option<&crate::ViewSpec>) -> Self {
        ViewQuery {
            view_protocol: Some(crate::view::VIEW_PROTOCOL.to_string()),
            view: view.map(|v| v.to_canonical()),
        }
    }

    /// True when the request opts in to the view protocol this crate speaks.
    pub fn is_view_request(&self) -> bool {
        self.view_protocol.as_deref() == Some(crate::view::VIEW_PROTOCOL)
    }
}

/// One full commit and the view commit it maps to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewCommitMapping {
    pub full_hash: String,
    pub view_hash: String,
}

/// What the server says about the view it answered from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewResponseData {
    /// The view actually served, canonical form: the request intersected
    /// with what the caller may read. Clients persist this, not the request.
    pub effective_view: String,
    /// `ViewSpec::id` of `effective_view`.
    pub view_id: String,
    /// Mappings for the commits in this response (and, for push, the full
    /// commits the server created).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<ViewCommitMapping>,
    /// How many requested prefixes were dropped or narrowed because the
    /// caller can't read them. Names are never listed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub excluded_by_permission: u32,
    /// The server honoured the pull's `have_view`: it left out the trees,
    /// and the blobs under them, of every directory both that view and this
    /// one hold whole, so the client must supply those from its own store.
    /// Older servers never set it (and send everything).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held_view_applied: bool,
}

/// Query parameter on a view `pull`: the view the client already holds, in
/// canonical form. See [`ViewResponseData::held_view_applied`].
pub const HAVE_VIEW_PARAM: &str = "have_view";

fn is_zero(value: &u32) -> bool {
    *value == 0
}

// ---------------------------------------------------------------------------
// Blob existence / metadata
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
pub struct BlobCheckRequest {
    pub hashes: Vec<String>,
    /// Ask the server to physically read and content-hash every requested
    /// blob it reports as present. This expensive operation is reserved for
    /// explicit diagnosis/repair; routine push planning uses receipt metadata.
    /// Older servers ignore this append-only field, so explicit verifiers must
    /// require [`BlobCheckResponse::verified_content`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub verify_content: bool,
}

#[derive(Serialize, Deserialize)]
pub struct BlobCheckResponse {
    /// Subset of the request's `hashes` the server does NOT have. The
    /// client should send only these in the push payload.
    pub missing: Vec<String>,
    /// True only when every requested hash omitted from `missing` was
    /// physically read and reproduced its declared content hash and size.
    /// Absent on legacy servers and therefore false/fail-closed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub verified_content: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Deserialize)]
pub struct BlobInfoRequest {
    pub hashes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct BlobInfoResponse {
    /// One entry per hash that the server has. Missing hashes are
    /// silently omitted — callers should diff the returned set against
    /// the requested set to detect unknown hashes.
    pub blobs: Vec<BlobData>,
    /// Requested hashes withheld because path-based permissions deny this
    /// caller their content — as opposed to hashes the server doesn't know.
    /// Older servers omit the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct CommitInfoRequest {
    pub hashes: Vec<String>,
    /// Return only verified commit DTOs, without recursively materializing
    /// their tree DAG. Used for small read-only remote existence proofs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub metadata_only: bool,
}

#[derive(Serialize, Deserialize)]
pub struct CommitInfoResponse {
    /// One entry per hash the server has. Missing hashes are omitted.
    pub commits: Vec<CommitData>,
    /// Tree objects reachable from the returned commits' root trees,
    /// deduplicated by hash.
    pub trees: Vec<TreeData>,
    /// Present when the server answered from a view; see [`PullResponse::view`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<ViewResponseData>,
}

// ---------------------------------------------------------------------------
// Chunk transfer
// ---------------------------------------------------------------------------

pub const CHUNK_BATCH_PROTOCOL: &str = "bounded_v1";
pub const CHUNK_BATCH_MAX_HASHES: usize = 10_000;

#[derive(Serialize, Deserialize)]
pub struct ChunkCheckRequest {
    pub hashes: Vec<String>,
    /// Sizes of each chunk in `hashes`, in parallel order. When provided, the
    /// server enforces the organization storage quota up front by summing the
    /// sizes of chunks the organization doesn't already have. Older clients
    /// that omit this field skip the up-front check (the server-mediated
    /// `upload_chunk` path still enforces the quota on receipt).
    #[serde(default)]
    pub sizes: Option<Vec<u64>>,
    /// Opt in to the bounded batch contract. New clients page requests to the
    /// advertised limit and send the exact `bounded_v1` token; old clients
    /// omit the field so a compatibility server can retain its legacy limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_batch_protocol: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ChunkUploadInfo {
    pub hash: String,
    /// Presigned PUT URL for direct upload (None without object storage, in
    /// which case the client uploads via the server-mediated `PUT
    /// /chunks/{hash}` path).
    pub upload_url: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ChunkCheckServerResponse {
    pub missing: Vec<ChunkUploadInfo>,
}

#[derive(Serialize, Deserialize)]
pub struct ChunkDownloadRequest {
    pub hashes: Vec<String>,
    /// See [`ChunkCheckRequest::chunk_batch_protocol`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_batch_protocol: Option<String>,
    /// [`PACK_RANGES_PROTOCOL`] from a client that reads
    /// [`ChunkDownloadResponse::pack_ranges`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_ranges: Option<String>,
}

/// What a client sends as `pack_ranges` in a chunk download request to say it
/// downloads packed files as byte ranges.
pub const PACK_RANGES_PROTOCOL: &str = "v1";

/// One download that carries several files: a byte range of an object in
/// which the server keeps many small files end to end.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackRange {
    pub download_url: String,
    /// Bytes the URL answers with.
    pub len: u64,
    pub files: Vec<PackRangeFile>,
}

/// One file's stored bytes inside a [`PackRange`]: what a chunk's own
/// download would answer with, to be decoded and checked the same way.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackRangeFile {
    pub hash: String,
    /// From the start of the range.
    pub offset: u64,
    pub len: u32,
}

#[derive(Serialize, Deserialize)]
pub struct ChunkDownloadInfo {
    pub hash: String,
    /// Presigned GET URL for direct download (None if content is inline).
    pub download_url: Option<String>,
    /// Chunk content (only when the server has no object storage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
pub struct ChunkDownloadResponse {
    pub chunks: Vec<ChunkDownloadInfo>,
    /// Batch-download endpoint (CDN Worker) carrying a capability token, set
    /// only when the chunk CDN is configured. Clients may POST a
    /// `{ "hashes": [...] }` body here to fetch many small chunks in one
    /// length-framed response instead of one GET per chunk. `None` → fall back
    /// to per-chunk `download_url`/`content`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_url: Option<String>,
    /// Requested chunk hashes withheld because they belong exclusively to
    /// blobs that path-based permissions deny this caller. Older servers omit
    /// the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted: Vec<String>,
    /// Requested chunks the server keeps packed with others, as ranges to
    /// download once each. Only sent to a client that asked
    /// ([`ChunkDownloadRequest::pack_ranges`]); those chunks are then not in
    /// `chunks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pack_ranges: Vec<PackRange>,
    /// Where several `pack_ranges` URLs can be fetched with one request: POST
    /// `{"urls": [...]}` (at most 64 URLs and 8 MiB), answered as each
    /// range's place in the list, its length (both u32 BE) and its bytes.
    /// Ranges that couldn't be read are left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_batch_url: Option<String>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Generic JSON error body.
#[derive(Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

// ---------------------------------------------------------------------------
// Conversions between wire DTOs and the core domain model
// ---------------------------------------------------------------------------

/// Convert a wire [`TreeData`] to a core [`Tree`]. Validates `kind` and
/// `mode`, plus entry names and hashes — wire data is untrusted, and a name
/// containing the canonical format's `\t`/`\n` separators (or a hash that
/// isn't hex) would corrupt the stored preimage.
///
/// Crucially, this also **verifies the tree's content-address**: blobs are
/// hash-checked before storage, but trees were not — so a malicious or buggy
/// peer (the pull endpoint) could store a tree under a hash whose
/// entries point at arbitrary blobs, silently breaking the content-addressing
/// invariant. We rebuild the tree through [`Tree::new`] (which canonicalizes
/// entry order and recomputes the hash) and reject any payload whose claimed
/// hash doesn't match the content.
pub fn tree_data_to_core(td: &TreeData) -> Result<Tree, String> {
    tree_data_to_core_with_format(crate::HashFormat::V1, td)
}

/// Convert a wire [`TreeData`] to a core [`Tree`] under an explicit [`crate::HashFormat`].
pub fn tree_data_to_core_with_format(
    format: crate::HashFormat,
    td: &TreeData,
) -> Result<Tree, String> {
    let tree_hash = Hash::from_hex(&td.hash).map_err(|e| e.to_string())?;
    let mut entries = Vec::with_capacity(td.entries.len());
    for e in &td.entries {
        crate::tree::validate_entry_name(&e.name).map_err(|err| err.to_string())?;
        let kind = match e.kind.as_str() {
            "tree" => TreeEntryKind::Tree,
            "blob" => TreeEntryKind::Blob,
            other => return Err(format!("invalid tree entry kind: {other}")),
        };
        let mode = match (kind, e.mode.as_str()) {
            (TreeEntryKind::Tree, "tree") => FileMode::Regular,
            (TreeEntryKind::Blob, "regular") => FileMode::Regular,
            (TreeEntryKind::Blob, "executable") => FileMode::Executable,
            (TreeEntryKind::Blob, "symlink") => FileMode::Symlink,
            _ => {
                return Err(format!(
                    "invalid tree entry mode {:?} for kind {}",
                    e.mode,
                    e.kind.as_str()
                ))
            }
        };
        entries.push(TreeEntry {
            name: e.name.clone(),
            kind,
            hash: Hash::from_hex(&e.hash).map_err(|err| err.to_string())?,
            mode,
            // Only a file has a size.
            size: e.size.filter(|_| kind == TreeEntryKind::Blob),
        });
    }
    let tree = Tree::new_with_format(format, entries).map_err(|e| e.to_string())?;
    if tree.hash != tree_hash {
        return Err(format!(
            "tree hash mismatch: peer claimed {}, content hashes to {}",
            td.hash, tree.hash
        ));
    }
    Ok(tree)
}

fn wire_hash(field: &str, value: &str) -> Result<Hash, String> {
    Hash::from_hex(value).map_err(|e| format!("invalid {field} hash {value:?}: {e}"))
}

fn wire_optional_hash(field: &str, value: Option<&String>) -> Result<Option<Hash>, String> {
    value.map(|s| wire_hash(field, s)).transpose()
}

fn file_change_data_to_core(f: &FileChangeData, index: usize) -> Result<FileChange, String> {
    crate::tree::validate_tree_path(&f.path)
        .map_err(|e| format!("invalid file change #{index} path: {e}"))?;
    if let Some(old_path) = &f.old_path {
        crate::tree::validate_tree_path(old_path)
            .map_err(|e| format!("invalid file change #{index} old_path: {e}"))?;
    }

    let change_type = match f.change_type.as_str() {
        "added" => ChangeType::Added,
        "modified" => ChangeType::Modified,
        "deleted" => ChangeType::Deleted,
        "renamed" => ChangeType::Renamed,
        other => return Err(format!("invalid file change #{index} type: {other}")),
    };
    let parse_mode = |field: &str, mode: Option<&String>| {
        mode.map(|mode| match mode.as_str() {
            "regular" => Ok(FileMode::Regular),
            "executable" => Ok(FileMode::Executable),
            "symlink" => Ok(FileMode::Symlink),
            other => Err(format!("invalid file change #{index} {field}: {other}")),
        })
        .transpose()
    };

    Ok(FileChange {
        path: f.path.clone(),
        change_type,
        old_blob_hash: wire_optional_hash("old blob", f.old_blob_hash.as_ref())?,
        new_blob_hash: wire_optional_hash("new blob", f.new_blob_hash.as_ref())?,
        old_path: f.old_path.clone(),
        old_mode: parse_mode("old_mode", f.old_mode.as_ref())?,
        new_mode: parse_mode("new_mode", f.new_mode.as_ref())?,
    })
}

pub fn file_mode_to_wire(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Regular => "regular",
        FileMode::Executable => "executable",
        FileMode::Symlink => "symlink",
    }
}

/// Convert a wire [`CommitData`] to a core [`Commit`].
///
/// The wire claim is untrusted: validate every hash-position string, validate
/// commit fields through [`Commit::rehydrate_verified`], recompute the current
/// Oak commit hash from canonical fields, and reject any payload whose claimed
/// hash cannot be reproduced from them.
pub fn commit_data_to_core(cd: &CommitData) -> Result<Commit, String> {
    commit_data_to_core_with_format(crate::HashFormat::V1, cd)
}

/// Convert a wire [`CommitData`] to a core [`Commit`] under an explicit [`crate::HashFormat`].
pub fn commit_data_to_core_with_format(
    format: crate::HashFormat,
    cd: &CommitData,
) -> Result<Commit, String> {
    let claimed_hash = wire_hash("commit", &cd.hash)?;
    let parent_hash = wire_optional_hash("parent", cd.parent_hash.as_ref())?;
    let merge_parent_hash = wire_optional_hash("merge parent", cd.merge_parent_hash.as_ref())?;
    let manifest_hash = wire_hash("manifest", &cd.manifest_hash)?;
    let timestamp = chrono::DateTime::parse_from_rfc3339(&cd.timestamp)
        .map_err(|e| format!("invalid commit timestamp {:?}: {e}", cd.timestamp))?
        .with_timezone(&chrono::Utc);
    let files: Vec<FileChange> = cd
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| file_change_data_to_core(f, i))
        .collect::<Result<_, _>>()?;

    Commit::rehydrate_verified_with_format(
        format,
        &claimed_hash,
        cd.branch_name.clone(),
        parent_hash,
        merge_parent_hash,
        manifest_hash,
        cd.author.clone(),
        cd.message.clone(),
        files,
        timestamp,
    )
    .map_err(|e| e.to_string())
}

/// Convert a core [`Tree`] to wire [`TreeData`].
pub fn tree_to_wire(tree: &Tree) -> TreeData {
    TreeData {
        hash: tree.hash.to_string(),
        entries: tree
            .entries
            .iter()
            .map(|e| TreeEntryData {
                name: e.name.clone(),
                kind: e.kind.as_str().to_string(),
                hash: e.hash.to_string(),
                mode: match (e.kind, e.mode) {
                    (TreeEntryKind::Tree, _) => "tree".to_string(),
                    (TreeEntryKind::Blob, FileMode::Regular) => "regular".to_string(),
                    (TreeEntryKind::Blob, FileMode::Executable) => "executable".to_string(),
                    (TreeEntryKind::Blob, FileMode::Symlink) => "symlink".to_string(),
                },
                size: e.size.filter(|_| e.kind == TreeEntryKind::Blob),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: &str, hash: &str) -> TreeEntryData {
        TreeEntryData {
            name: name.to_string(),
            kind: kind.to_string(),
            hash: hash.to_string(),
            mode: if kind == "tree" { "tree" } else { "regular" }.to_string(),
            size: (kind == "blob").then_some(3),
        }
    }

    /// `a/` sorts after `a-b` by path though it comes first in the tree.
    fn compact_trees() -> Vec<TreeData> {
        vec![
            TreeData {
                hash: "root".into(),
                entries: vec![
                    entry("a", "tree", "sub"),
                    entry("a-b", "blob", "b2"),
                    entry("z", "blob", "b3"),
                ],
            },
            TreeData {
                hash: "sub".into(),
                entries: vec![entry("x", "blob", "b1")],
            },
        ]
    }

    #[test]
    fn files_added_from_trees_lists_every_file_in_path_order() {
        let files = files_added_from_trees("root", &compact_trees()).unwrap();
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a-b", "a/x", "z"]);
        assert!(files.iter().all(|file| file.change_type == "added"));
        assert_eq!(files[1].new_blob_hash.as_deref(), Some("b1"));
        assert!(files_are_added_tree(&files, &files));
        assert!(files_added_from_trees("missing", &compact_trees()).is_none());
        let mut trees = compact_trees();
        trees.pop();
        assert!(files_added_from_trees("root", &trees).is_none());
        // A tree that names itself has no end.
        let mut trees = compact_trees();
        let mut own = trees[0].entries[0].clone();
        own.kind = "tree".to_string();
        own.hash = trees[0].hash.clone();
        trees[0].entries = vec![own];
        let root = trees[0].hash.clone();
        assert!(files_added_from_trees(&root, &trees).is_none());
    }

    /// A list that differs anywhere from the one the trees give has to be
    /// sent in full: left out, it would be rebuilt as something else.
    #[test]
    fn a_file_list_the_trees_do_not_give_is_never_left_out() {
        let rebuilt = files_added_from_trees("root", &compact_trees()).unwrap();
        assert!(files_are_added_tree(&rebuilt, &rebuilt));
        assert!(!files_are_added_tree(&rebuilt[1..], &rebuilt));
        type Edit = fn(&mut FileChangeData);
        let changes: [(&str, Edit); 7] = [
            ("path", |f| f.path = "other".into()),
            ("change type", |f| f.change_type = "modified".into()),
            ("old content", |f| f.old_blob_hash = Some("b0".into())),
            ("new content", |f| f.new_blob_hash = Some("b0".into())),
            ("old path", |f| f.old_path = Some("before".into())),
            ("old mode", |f| f.old_mode = Some("regular".into())),
            ("new mode", |f| f.new_mode = Some("executable".into())),
        ];
        for (what, change) in changes {
            let mut files = rebuilt.clone();
            change(&mut files[1]);
            assert!(!files_are_added_tree(&files, &rebuilt), "{what}");
        }
    }

    fn compact_response() -> PullResponse {
        PullResponse {
            head: None,
            branch: None,
            branches: Vec::new(),
            commits: vec![CommitData {
                hash: "c1".into(),
                branch_name: "main".into(),
                parent_hash: None,
                merge_parent_hash: None,
                manifest_hash: "root".into(),
                author: "a".into(),
                message: None,
                timestamp: "2026-01-01T00:00:00Z".into(),
                files: Vec::new(),
                account: None,
                merged_by: None,
            }],
            blobs: Vec::new(),
            trees: compact_trees(),
            renames: Vec::new(),
            restricted_blobs: Vec::new(),
            missing_content: Vec::new(),
            tags: None,
            view: None,
            encrypted_paths: None,
            hash_format: None,
            single_chunk_blobs: vec![("b1".into(), 3)],
            files_from_trees: vec!["c1".into()],
        }
    }

    #[test]
    fn expand_compact_pull_restores_blobs_and_root_file_lists() {
        let mut response = compact_response();
        expand_compact_pull(&mut response).unwrap();
        assert!(response.single_chunk_blobs.is_empty());
        assert!(response.files_from_trees.is_empty());
        assert_eq!(response.blobs.len(), 1);
        let blob = &response.blobs[0];
        assert_eq!((blob.hash.as_str(), blob.size), ("b1", 3));
        assert_eq!(blob.chunks.len(), 1);
        assert_eq!(
            (
                blob.chunks[0].hash.as_str(),
                blob.chunks[0].offset,
                blob.chunks[0].size
            ),
            ("b1", 0, 3)
        );
        assert_eq!(response.commits[0].files.len(), 3);
    }

    #[test]
    fn expand_compact_pull_refuses_what_it_cannot_rebuild() {
        let mut response = compact_response();
        response.trees.pop();
        assert!(expand_compact_pull(&mut response).is_err());

        let mut response = compact_response();
        response.commits[0].files = files_added_from_trees("root", &compact_trees()).unwrap();
        assert!(expand_compact_pull(&mut response).is_err());

        let mut response = compact_response();
        response.single_chunk_blobs = vec![("big".into(), u64::from(u32::MAX) + 1)];
        assert!(expand_compact_pull(&mut response).is_err());
    }

    #[test]
    fn view_query_is_opt_in_and_url_encodable() {
        let view = crate::ViewSpec::new(["apps/web"], ["apps/web/config"], ["AGENTS.md"]).unwrap();
        let query = ViewQuery::new(Some(&view));
        assert!(query.is_view_request());
        assert_eq!(
            serde_json::to_value(&query).unwrap(),
            serde_json::json!({
                "view_protocol": "view_v1",
                "view": "+apps/web\n-apps/web/config\n=AGENTS.md",
            })
        );
        let parsed = crate::ViewSpec::parse(query.view.as_deref().unwrap()).unwrap();
        assert_eq!(parsed, view);
        assert_eq!(
            serde_json::to_value(ViewQuery::default()).unwrap(),
            serde_json::json!({})
        );
        assert!(!ViewQuery::default().is_view_request());
    }

    #[test]
    fn responses_without_view_data_still_parse_and_omit_the_field() {
        let pull: PullResponse = serde_json::from_value(serde_json::json!({
            "head": null, "branch": null, "branches": [], "commits": [], "blobs": [], "trees": [],
        }))
        .unwrap();
        assert!(pull.view.is_none());
        assert!(serde_json::to_value(&pull).unwrap().get("view").is_none());

        let push: PushResponse = serde_json::from_value(serde_json::json!({
            "success": true, "new_head": "h", "message": "ok",
        }))
        .unwrap();
        assert!(push.view.is_none());

        let info = CommitInfoResponse {
            commits: vec![],
            trees: vec![],
            view: Some(ViewResponseData {
                effective_view: "+apps/web".to_string(),
                view_id: "id".to_string(),
                commits: vec![ViewCommitMapping {
                    full_hash: "f".to_string(),
                    view_hash: "v".to_string(),
                }],
                excluded_by_permission: 0,
                held_view_applied: false,
            }),
        };
        assert_eq!(
            serde_json::to_value(&info).unwrap()["view"],
            serde_json::json!({
                "effective_view": "+apps/web",
                "view_id": "id",
                "commits": [{ "full_hash": "f", "view_hash": "v" }],
            })
        );
    }

    #[test]
    fn blob_check_verified_content_is_append_only_and_fail_closed() {
        let legacy: BlobCheckResponse =
            serde_json::from_value(serde_json::json!({ "missing": [] })).unwrap();
        assert!(!legacy.verified_content);

        let ordinary = serde_json::to_value(BlobCheckRequest {
            hashes: vec!["ab".repeat(32)],
            verify_content: false,
        })
        .unwrap();
        assert!(ordinary.get("verify_content").is_none());

        let verified = serde_json::to_value(BlobCheckRequest {
            hashes: vec!["ab".repeat(32)],
            verify_content: true,
        })
        .unwrap();
        assert_eq!(verified["verify_content"], true);
    }

    #[test]
    fn push_and_commit_info_fields_are_append_only() {
        let ordinary: PushRequest = serde_json::from_value(serde_json::json!({
            "expected_head": null,
            "branch": null,
            "commits": [],
            "blobs": [],
            "trees": []
        }))
        .unwrap();
        let ordinary = serde_json::to_value(&ordinary).unwrap();
        assert!(ordinary.get("finalize").is_none());

        let legacy_branch: BranchPushData = serde_json::from_value(serde_json::json!({
            "name": "main",
            "description": null,
            "parent_branch": null,
            "status": "open",
            "created_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(legacy_branch.close_reason, None);
        let ordinary_info = serde_json::to_value(CommitInfoRequest {
            hashes: vec!["cd".repeat(32)],
            metadata_only: false,
        })
        .unwrap();
        assert!(ordinary_info.get("metadata_only").is_none());
        let metadata_info = serde_json::to_value(CommitInfoRequest {
            hashes: vec!["cd".repeat(32)],
            metadata_only: true,
        })
        .unwrap();
        assert_eq!(metadata_info["metadata_only"], true);
    }

    #[test]
    fn pull_missing_content_is_append_only_and_operator_adjudicated() {
        let legacy: PullResponse = serde_json::from_value(serde_json::json!({
            "head": null,
            "branch": null,
            "branches": [],
            "commits": [],
            "blobs": [],
            "trees": []
        }))
        .unwrap();
        assert!(legacy.missing_content.is_empty());

        let response: PullResponse = serde_json::from_value(serde_json::json!({
            "head": null,
            "branch": null,
            "branches": [],
            "commits": [],
            "blobs": [],
            "trees": [],
            "missing_content": [{
                "kind": "blob",
                "hash": "ab".repeat(32),
                "reason_code": "operator_adjudicated_loss"
            }]
        }))
        .unwrap();
        assert_eq!(response.missing_content.len(), 1);
        assert_eq!(response.missing_content[0].kind, "blob");
        assert_eq!(
            response.missing_content[0].reason_code,
            "operator_adjudicated_loss"
        );
    }

    #[test]
    fn pull_known_loss_protocol_is_explicit_and_omitted_for_legacy_requests() {
        let mut query = PullQuery {
            since: None,
            branch_name: None,
            force: false,
            since_rename_id: 0,
            depth: None,
            known_loss_protocol: None,
            retention_protocol: None,
        };
        let legacy = serde_json::to_value(&query).unwrap();
        assert!(legacy.get("known_loss_protocol").is_none());
        assert!(legacy.get("retention_protocol").is_none());

        query.known_loss_protocol = Some("report_v1".to_string());
        query.retention_protocol = Some(RETENTION_PROTOCOL.to_string());
        let opted_in = serde_json::to_value(&query).unwrap();
        assert_eq!(opted_in["known_loss_protocol"], "report_v1");
        assert_eq!(opted_in["retention_protocol"], "expired_v1");
    }

    #[test]
    fn chunk_batch_protocol_is_append_only_and_explicit() {
        let legacy_check: ChunkCheckRequest = serde_json::from_value(serde_json::json!({
            "hashes": [],
            "sizes": []
        }))
        .unwrap();
        assert_eq!(legacy_check.chunk_batch_protocol, None);
        let legacy_download: ChunkDownloadRequest =
            serde_json::from_value(serde_json::json!({ "hashes": [] })).unwrap();
        assert_eq!(legacy_download.chunk_batch_protocol, None);

        let check = serde_json::to_value(ChunkCheckRequest {
            hashes: vec!["ab".repeat(32)],
            sizes: Some(vec![1]),
            chunk_batch_protocol: Some("bounded_v1".to_string()),
        })
        .unwrap();
        assert_eq!(check["chunk_batch_protocol"], "bounded_v1");
        let download = serde_json::to_value(ChunkDownloadRequest {
            hashes: vec!["ab".repeat(32)],
            chunk_batch_protocol: Some("bounded_v1".to_string()),
            pack_ranges: Some(PACK_RANGES_PROTOCOL.to_string()),
        })
        .unwrap();
        assert_eq!(download["chunk_batch_protocol"], "bounded_v1");
        assert_eq!(download["pack_ranges"], "v1");
    }

    fn sample_tree() -> Tree {
        Tree::new(vec![
            TreeEntry {
                name: "a.txt".to_string(),
                kind: TreeEntryKind::Blob,
                hash: Hash::from_hex(&"11".repeat(32)).unwrap(),
                mode: FileMode::Regular,
                size: None,
            },
            TreeEntry {
                name: "b.txt".to_string(),
                kind: TreeEntryKind::Blob,
                hash: Hash::from_hex(&"22".repeat(32)).unwrap(),
                mode: FileMode::Regular,
                size: None,
            },
        ])
        .unwrap()
    }

    #[test]
    fn tree_data_to_core_round_trips_a_valid_tree() {
        let tree = sample_tree();
        let wire = tree_to_wire(&tree);
        let back = tree_data_to_core(&wire).expect("valid tree must convert");
        assert_eq!(back.hash, tree.hash);
        assert_eq!(back.entries.len(), 2);
    }

    #[test]
    fn tree_data_to_core_rejects_tampered_entry_under_claimed_hash() {
        // A peer keeps the legitimate tree hash but swaps an entry's blob hash
        // to point at arbitrary content. This must be rejected, not stored.
        let tree = sample_tree();
        let mut wire = tree_to_wire(&tree);
        wire.entries[0].hash = "99".repeat(32); // different blob, same tree hash claimed
        let err = tree_data_to_core(&wire)
            .expect_err("a tree whose content doesn't match its hash must be rejected");
        assert!(
            err.contains("hash mismatch"),
            "expected a hash-mismatch error, got: {err}"
        );
    }

    #[test]
    fn tree_data_to_core_canonicalizes_entry_order() {
        // Even if a peer sends entries out of canonical order, the verified
        // tree comes back sorted and still matches the claimed hash.
        let tree = sample_tree();
        let mut wire = tree_to_wire(&tree);
        wire.entries.reverse();
        let back = tree_data_to_core(&wire).expect("order must not affect validity");
        assert_eq!(back.hash, tree.hash);
        assert_eq!(back.entries[0].name, "a.txt");
    }

    /// A folder's size isn't covered by the tree's hash, so one a peer sends
    /// must not be believed.
    #[test]
    fn tree_data_to_core_takes_sizes_for_files_only() {
        let mut tree = sample_tree();
        tree.entries[1].kind = TreeEntryKind::Tree;
        let mut wire = tree_to_wire(&Tree::new(tree.entries).unwrap());
        for entry in &mut wire.entries {
            entry.size = Some(7);
        }
        let tree = tree_data_to_core(&wire).unwrap();
        let sizes: Vec<_> = tree.entries.iter().map(|e| (e.kind, e.size)).collect();
        assert_eq!(
            sizes,
            [(TreeEntryKind::Blob, Some(7)), (TreeEntryKind::Tree, None)]
        );
    }

    #[test]
    fn tree_data_to_core_rejects_invalid_mode() {
        let tree = sample_tree();
        let mut wire = tree_to_wire(&tree);
        wire.entries[0].mode = "mystery".to_string();
        let err = tree_data_to_core(&wire).expect_err("invalid mode must be rejected");
        assert!(
            err.contains("invalid tree entry mode"),
            "unexpected error: {err}"
        );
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
                    old_mode: f.old_mode.map(|mode| file_mode_to_wire(mode).to_string()),
                    new_mode: f.new_mode.map(|mode| file_mode_to_wire(mode).to_string()),
                })
                .collect(),
            account: None,
            merged_by: None,
        }
    }

    fn sample_commit() -> CommitData {
        let timestamp = chrono::DateTime::parse_from_rfc3339("2026-06-24T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            None,
            vec![FileChange {
                path: "src/lib.rs".to_string(),
                change_type: ChangeType::Modified,
                old_blob_hash: Some(Hash::from_hex(&"11".repeat(32)).unwrap()),
                new_blob_hash: Some(Hash::from_hex(&"22".repeat(32)).unwrap()),
                old_path: None,
                old_mode: None,
                new_mode: None,
            }],
            timestamp,
        )
        .unwrap();
        commit_to_wire(&commit)
    }

    #[test]
    fn commit_data_to_core_round_trips_valid_commit() {
        let wire = sample_commit();
        let commit = commit_data_to_core(&wire).expect("valid commit must convert");
        assert_eq!(commit.hash.to_string(), wire.hash);
        assert_eq!(commit.branch_name, "main");
        assert_eq!(commit.files.len(), 1);
    }

    /// Pin the actual commit hash produced for `sample_commit`'s fixed inputs.
    ///
    /// `commit_data_to_core_round_trips_valid_commit` only proves the wire hash
    /// and the recomputed hash agree — but both are produced by the same code,
    /// so a change to the commit hash format moves them together and that test
    /// stays green. This freezes the concrete value, so any drift in the v1
    /// commit preimage is caught at the exact boundary where it would otherwise
    /// surface in production: a server commit failing `commit hash mismatch`
    /// against a client that hashes differently.
    #[test]
    fn commit_data_to_core_hash_is_stable() {
        let wire = sample_commit();
        assert_eq!(
            wire.hash,
            "93dd864faf6f23324fa2010c7f6d51b5aa456686586a2b65c132575661866b0a"
        );
    }

    #[test]
    fn commit_data_to_core_rejects_hash_mismatch() {
        let mut wire = sample_commit();
        wire.hash = "99".repeat(32);
        let err = commit_data_to_core(&wire).expect_err("tampered commit hash must be rejected");
        assert!(
            err.contains("commit hash mismatch"),
            "expected a commit hash mismatch, got: {err}"
        );
    }

    /// A commit hashed with a nanosecond timestamp whose stored/wire timestamp
    /// was truncated to microseconds (Postgres `TIMESTAMPTZ`) must still
    /// verify — with the lost digits provably recovered, not trusted. Every
    /// squash-merge the server created before `Commit::new` truncated is in
    /// this state.
    #[test]
    fn commit_data_to_core_recovers_micro_truncated_timestamp() {
        let nano_ts = chrono::DateTime::parse_from_rfc3339("2026-07-04T08:25:15.778307228Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            Tree::empty_hash(),
            "tester".to_string(),
            Some("squash message".to_string()),
            Vec::new(),
            nano_ts,
        )
        .unwrap();

        let mut wire = commit_to_wire(&commit);
        // Simulate the microsecond truncation the server's store applied.
        wire.timestamp = "2026-07-04T08:25:15.778307+00:00".to_string();

        let back = commit_data_to_core(&wire).expect("truncated timestamp must be recovered");
        assert_eq!(back.hash, commit.hash);
        // The recovered timestamp is the original nanosecond one, so the
        // returned commit is exactly self-verifying when re-stored.
        assert_eq!(back.timestamp, nano_ts);

        // Truncation tolerance must not accept genuinely wrong fields.
        let mut tampered = commit_to_wire(&commit);
        tampered.timestamp = "2026-07-04T08:25:15.778307+00:00".to_string();
        tampered.author = "someone-else".to_string();
        let err = commit_data_to_core(&tampered).expect_err("tampered fields must be rejected");
        assert!(
            err.contains("commit hash mismatch"),
            "expected a commit hash mismatch, got: {err}"
        );
    }

    #[test]
    fn commit_data_to_core_rejects_invalid_hash_fields_and_change_types() {
        let mut wire = sample_commit();
        wire.parent_hash = Some("not-a-hash".to_string());
        let err = commit_data_to_core(&wire).expect_err("invalid parent hash must be rejected");
        assert!(
            err.contains("invalid parent hash"),
            "unexpected error: {err}"
        );

        let mut wire = sample_commit();
        wire.files[0].change_type = "rewritten".to_string();
        let err = commit_data_to_core(&wire).expect_err("invalid change type must be rejected");
        assert!(
            err.contains("invalid file change #0 type"),
            "unexpected error: {err}"
        );
    }

    /// Both paths of a change end up joined to a folder on disk.
    #[test]
    fn commit_data_to_core_rejects_paths_outside_the_tree() {
        for bad in ["../outside", "a/../../b", "a/./b", ""] {
            let mut wire = sample_commit();
            wire.files[0].path = bad.to_string();
            let err = commit_data_to_core(&wire).expect_err(bad);
            assert!(err.contains("invalid file change #0 path"), "{bad}: {err}");

            let mut wire = sample_commit();
            wire.files[0].old_path = Some(bad.to_string());
            let err = commit_data_to_core(&wire).expect_err(bad);
            assert!(
                err.contains("invalid file change #0 old_path"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn branch_pull_head_and_hash_format_wire_fields_are_append_only() {
        // Legacy payloads without `head` or `hash_format` parse cleanly.
        let legacy_pull: PullResponse = serde_json::from_value(serde_json::json!({
            "head": null,
            "branch": {
                "name": "main",
                "description": null,
                "parent_branch": null,
                "status": "open",
                "created_at": "2026-01-01T00:00:00Z"
            },
            "branches": [],
            "commits": [],
            "blobs": [],
            "trees": []
        }))
        .unwrap();
        assert!(legacy_pull.hash_format.is_none());
        assert!(legacy_pull.branch.as_ref().unwrap().head.is_none());
        let serialized = serde_json::to_value(&legacy_pull).unwrap();
        assert!(serialized.get("hash_format").is_none());
        assert!(serialized["branch"].get("head").is_none());

        // v2 commit & tree round-trip through format-aware wire helpers.
        let v2_blob = crate::Blob::new_with_format(crate::HashFormat::V2, b"hello v2".to_vec());
        let v2_tree = Tree::new_with_format(
            crate::HashFormat::V2,
            vec![TreeEntry {
                name: "a.txt".to_string(),
                kind: TreeEntryKind::Blob,
                hash: v2_blob.hash.clone(),
                mode: FileMode::Regular,
                size: Some(8),
            }],
        )
        .unwrap();
        let wire_tree = tree_to_wire(&v2_tree);
        assert!(tree_data_to_core(&wire_tree).is_err());
        let parsed_tree = tree_data_to_core_with_format(crate::HashFormat::V2, &wire_tree).unwrap();
        assert_eq!(parsed_tree.hash, v2_tree.hash);

        let ts = chrono::DateTime::parse_from_rfc3339("2026-07-04T08:25:15.778307Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let v2_commit = Commit::with_timestamp_and_format(
            crate::HashFormat::V2,
            "feature".to_string(),
            None,
            None,
            v2_tree.hash.clone(),
            "alice".to_string(),
            None,
            vec![FileChange {
                path: "a.txt".to_string(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(v2_blob.hash),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
            ts,
        )
        .unwrap();
        let wire_commit = commit_to_wire(&v2_commit);
        assert!(commit_data_to_core(&wire_commit).is_err());
        let parsed_commit =
            commit_data_to_core_with_format(crate::HashFormat::V2, &wire_commit).unwrap();
        assert_eq!(parsed_commit.hash, v2_commit.hash);
    }
}
