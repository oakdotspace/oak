//! Merge-base resolution, ancestry certification, and virtual merge bases.

use oak_core::diff::MAX_MERGE_BYTES;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use oak_core::{
    Commit, FileMode, Hash, Manifest, ManifestEntry, MergeConflict, MetadataKey, OakError,
    Repository, Result,
};

use super::conflicts::create_conflict_content;
use crate::commands::{known_loss, merge_tree, restricted};

/// The merge base's root tree for a tree-level merge of `branch_a` into
/// `branch_b`, found by walking commit parent chains. When `branch_b` is
/// `main` (which has no local branch row), pass its head explicitly so its
/// ancestors are collected. Only the base's root tree is required: the merge
/// reads the base's subtrees and blobs as it needs them and fails on the
/// first one missing.
pub(crate) fn find_lca_root_with_parent(
    repo: &dyn Repository,
    branch_a: &str,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
) -> Result<Hash> {
    let left = repo.get_branch_head(branch_a)?;
    let right = match branch_b_head {
        Some(head) => Some(head.clone()),
        None => repo.get_branch_head(branch_b)?,
    };
    if let Some(base) = virtual_merge_base(repo, left.as_ref(), right.as_ref())? {
        for bytes in base.blobs.into_values() {
            repo.put_blob(bytes)?;
        }
        return repo.put_manifest(base.manifest.entries);
    }
    match resolve_merge_base_identity(repo, branch_a, branch_b, branch_b_head)? {
        MergeBaseIdentity::Commit(hash) => {
            let commit = repo.get_commit(&hash)?.ok_or_else(|| {
                incomplete_ancestry_error(branch_a, branch_b, std::slice::from_ref(&hash))
            })?;
            merge_tree::require_root(repo, &commit.manifest_hash, branch_a, branch_b)?;
            Ok(commit.manifest_hash)
        }
        MergeBaseIdentity::DeclaredRoot => Ok(oak_core::Tree::empty_hash()),
        MergeBaseIdentity::Unavailable(reason) => Err(reason.to_error(branch_a, branch_b)),
    }
}

pub(crate) enum MergeBaseResolution {
    CommonAncestor(Manifest),
    Virtual(VirtualMergeBase),
    DeclaredRoot(Manifest),
    Unavailable(MergeBaseUnavailable),
}

#[derive(Debug, Clone)]
pub(crate) enum MergeBaseUnavailable {
    /// `missing`: the gaps that prevent certification (what an error names).
    IncompleteAncestry {
        missing: Vec<Hash>,
    },
    IncompleteManifestData {
        missing: Vec<Hash>,
    },
    IncompleteBlobData {
        missing: Vec<Hash>,
    },
    NoVerifiedCommonAncestor,
}

impl MergeBaseUnavailable {
    pub(crate) fn to_error(&self, left: &str, right: &str) -> OakError {
        match self {
            MergeBaseUnavailable::IncompleteAncestry { missing, .. } => {
                incomplete_ancestry_error(left, right, missing)
            }
            MergeBaseUnavailable::IncompleteManifestData { missing } => {
                incomplete_manifest_error(left, right, missing)
            }
            MergeBaseUnavailable::IncompleteBlobData { missing } => incomplete_blob_error(
                &format!("merge base between '{left}' and '{right}'"),
                missing,
            ),
            MergeBaseUnavailable::NoVerifiedCommonAncestor => OakError::NoVerifiedCommonAncestor {
                left: left.to_string(),
                right: right.to_string(),
            },
        }
    }
}

/// Resolve the merge base between two branches.
///
/// This is the central contract for merge-base availability:
/// - mutating callers convert [`MergeBaseUnavailable`] into a hard error;
/// - read-only prediction callers can degrade to "prediction unavailable";
/// - the only virtual base is the narrow, metadata-declared root-seeded branch
///   shape where Oak historically created a branch before its parent was
///   materialized locally.
///
/// Takes both heads and the source's declared parent from an immutable
/// remote snapshot rather than local branch refs.
pub(crate) fn resolve_merge_base_from_heads(
    repo: &dyn Repository,
    branch_a: &str,
    branch_a_head: Option<&Hash>,
    branch_a_parent: Option<&str>,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
) -> Result<MergeBaseResolution> {
    if let Some(base) = virtual_merge_base(repo, branch_a_head, branch_b_head)? {
        return Ok(MergeBaseResolution::Virtual(base));
    }
    let hash = match resolve_merge_base_identity_from_heads(
        repo,
        branch_a,
        branch_a_head,
        branch_a_parent,
        branch_b,
        branch_b_head,
    )? {
        MergeBaseIdentity::Commit(hash) => hash,
        MergeBaseIdentity::DeclaredRoot => {
            return Ok(MergeBaseResolution::DeclaredRoot(Manifest::empty()))
        }
        MergeBaseIdentity::Unavailable(reason) => {
            return Ok(MergeBaseResolution::Unavailable(reason))
        }
    };
    let commit = repo.get_commit_links(&hash)?.ok_or_else(|| {
        incomplete_ancestry_error(branch_a, branch_b, std::slice::from_ref(&hash))
    })?;
    let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? else {
        return Ok(MergeBaseResolution::Unavailable(
            MergeBaseUnavailable::IncompleteManifestData {
                missing: vec![commit.manifest_hash],
            },
        ));
    };
    let missing = missing_blobs_in_manifest(repo, &manifest, None)?;
    if !missing.is_empty() {
        return Ok(MergeBaseResolution::Unavailable(
            MergeBaseUnavailable::IncompleteBlobData { missing },
        ));
    }
    Ok(MergeBaseResolution::CommonAncestor(manifest))
}

pub(crate) enum MergeBaseIdentity {
    Commit(Hash),
    DeclaredRoot,
    Unavailable(MergeBaseUnavailable),
}

/// Select the same proven base as merge without requiring its object closure.
/// Preparation may hydrate this identity, never invent one from missing ancestry.
pub(crate) fn resolve_merge_base_identity(
    repo: &dyn Repository,
    branch_a: &str,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
) -> Result<MergeBaseIdentity> {
    let branch_a_head = repo.get_branch_head(branch_a)?;
    let branch_a_parent = repo
        .get_branch(branch_a)?
        .and_then(|branch| branch.parent_branch);
    let branch_b_head_owned = match branch_b_head {
        Some(head) => Some(head.clone()),
        None => repo.get_branch_head(branch_b)?,
    };
    resolve_merge_base_identity_from_heads(
        repo,
        branch_a,
        branch_a_head.as_ref(),
        branch_a_parent.as_deref(),
        branch_b,
        branch_b_head_owned.as_ref(),
    )
}

/// Resolve a merge-base identity using immutable caller-supplied branch
/// evidence. Read-only remote analysis must use this instead of installing
/// remote branch rows or heads into the caller's repository.
pub(crate) fn resolve_merge_base_identity_from_heads(
    repo: &dyn Repository,
    branch_a: &str,
    branch_a_head: Option<&Hash>,
    branch_a_parent: Option<&str>,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
) -> Result<MergeBaseIdentity> {
    if let (Some(left), Some(right)) = (branch_a_head, branch_b_head) {
        if let Some(base) = single_merge_base(repo, left, right)? {
            return Ok(MergeBaseIdentity::Commit(base));
        }
    }
    // Collect ancestor hashes for both branches
    let a_walk = match branch_a_head {
        Some(head) => collect_ancestors_from_head(repo, head)?,
        None => AncestorWalk::default(),
    };
    let b_walk = match branch_b_head {
        Some(head) => collect_ancestors_from_head(repo, head)?,
        // This is an immutable-evidence resolver. An absent remote target
        // head is unavailable, never permission to consult a local ref.
        None => AncestorWalk::default(),
    };
    match certify_common_ancestor_from_walks(&a_walk, &b_walk) {
        CommonAncestorCertificate::Certified(hash) => {
            if repo.get_commit(&hash)?.is_none() {
                return Ok(MergeBaseIdentity::Unavailable(
                    MergeBaseUnavailable::IncompleteAncestry {
                        missing: vec![hash],
                    },
                ));
            }
            return Ok(MergeBaseIdentity::Commit(hash));
        }
        CommonAncestorCertificate::Uncertified { missing, .. } => {
            return Ok(MergeBaseIdentity::Unavailable(
                MergeBaseUnavailable::IncompleteAncestry { missing },
            ));
        }
        CommonAncestorCertificate::NoCommonAncestor => {}
    }

    // Oak can have a branch whose metadata says it is parented to `branch_b`,
    // while its first local commit has no parent because the parent branch
    // (usually remote-only `main`) was not materialized locally when the
    // branch was created. In that narrow root-seeded shape, the empty
    // repository tree is the declared fork point. Keep this explicit and
    // metadata-gated so unrelated disjoint histories still fail clearly.
    if declared_root_base_with_parent(branch_a, branch_a_parent, branch_b, &a_walk.ancestors, repo)?
    {
        return Ok(MergeBaseIdentity::DeclaredRoot);
    }

    let missing_edges = all_missing_edges(&a_walk, &b_walk);
    if !missing_edges.is_empty() {
        return Ok(MergeBaseIdentity::Unavailable(
            MergeBaseUnavailable::IncompleteAncestry {
                missing: missing_edges,
            },
        ));
    }

    Ok(MergeBaseIdentity::Unavailable(
        MergeBaseUnavailable::NoVerifiedCommonAncestor,
    ))
}

fn incomplete_ancestry_error(left: &str, right: &str, missing_edges: &[Hash]) -> OakError {
    let missing = format_missing_hashes(missing_edges);
    OakError::IncompleteAncestry {
        left: left.to_string(),
        right: right.to_string(),
        missing,
    }
}

pub(crate) fn incomplete_manifest_error(
    left: &str,
    right: &str,
    missing_manifests: &[Hash],
) -> OakError {
    let missing = format_missing_hashes(missing_manifests);
    OakError::IncompleteManifestData {
        left: left.to_string(),
        right: right.to_string(),
        missing,
    }
}

pub(crate) fn incomplete_blob_error(context: &str, missing_blobs: &[Hash]) -> OakError {
    let missing = format_missing_hashes(missing_blobs);
    OakError::IncompleteBlobData {
        context: context.to_string(),
        missing,
    }
}

fn format_missing_hashes(hashes: &[Hash]) -> String {
    let mut missing: Vec<String> = hashes.iter().map(|h| h.short().to_string()).collect();
    missing.sort();
    missing.dedup();
    missing.join(", ")
}

/// The active sparse cone, `None` for a full checkout.
pub(crate) fn active_cone(repo: &dyn Repository) -> Result<Option<oak_core::SparseCone>> {
    Ok(oak_core::SparseCone::from_metadata(
        repo.get_metadata(oak_core::MetadataKey::SparsePaths)?
            .as_deref(),
    ))
}

/// Resolve a commit manifest for a sparse working-tree operation. The manifest
/// itself remains complete; only blob-byte completeness is scoped to the
/// materialized cone (pass the [`active_cone`]; `None` requires every byte).
pub(crate) fn manifest_for_commit_or_unavailable_in_cone(
    repo: &dyn Repository,
    commit: &Commit,
    left: &str,
    right: &str,
    cone: Option<&oak_core::SparseCone>,
) -> Result<Manifest> {
    manifest_for_root_or_unavailable(repo, &commit.manifest_hash, left, right, cone)
}

/// [`manifest_for_commit_or_unavailable_in_cone`] by the commit's root tree.
pub(crate) fn manifest_for_root_or_unavailable(
    repo: &dyn Repository,
    root: &Hash,
    left: &str,
    right: &str,
    cone: Option<&oak_core::SparseCone>,
) -> Result<Manifest> {
    let manifest = repo
        .get_manifest(root)?
        .ok_or_else(|| incomplete_manifest_error(left, right, std::slice::from_ref(root)))?;
    let missing_blobs = missing_blobs_in_manifest(repo, &manifest, cone)?;
    if !missing_blobs.is_empty() {
        return Err(incomplete_blob_error(
            &format!("snapshot for '{left}' while merging with '{right}'"),
            &missing_blobs,
        ));
    }
    Ok(manifest)
}

pub(super) fn missing_blobs_in_manifest(
    repo: &dyn Repository,
    manifest: &Manifest,
    cone: Option<&oak_core::SparseCone>,
) -> Result<Vec<Hash>> {
    // Blobs the server withheld under path-based permissions are absent by
    // design, not a torn snapshot — don't fail HEAD/status/merge resolution
    // over them. (A content merge that actually needs such a blob still fails
    // at its own read, which is correct: you can't merge what you can't read.)
    if repo.get_metadata(MetadataKey::HydratedTree)?.as_deref() == Some(manifest.hash.as_str()) {
        return Ok(Vec::new());
    }
    // The empty blob is reconstructible from its hash, so a snapshot missing
    // only that is not torn — it's a repo whose server never shipped the
    // zero-byte object. Materialize it instead of blocking status/commit/merge
    // with `IncompleteBlobData`, which is what left users unable to commit
    // even after recreating the empty file by hand.
    oak_core::ensure_empty_blobs_in_manifest(repo, manifest)?;
    let (missing, checked_every_entry) = missing_blobs_checked(repo, &manifest.entries, cone)?;
    if missing.is_empty() && checked_every_entry {
        // Best effort: a read-only connection just checks again next time.
        let _ = repo.set_metadata(MetadataKey::HydratedTree, manifest.hash.as_str());
    }
    Ok(missing)
}

/// The blobs of `entries` that should be local and aren't: those outside the
/// sparse cone, withheld by a path rule, or known to be lost are left out.
pub(crate) fn missing_blobs(
    repo: &dyn Repository,
    entries: &[ManifestEntry],
    cone: Option<&oak_core::SparseCone>,
) -> Result<Vec<Hash>> {
    missing_blobs_checked(repo, entries, cone).map(|(missing, _)| missing)
}

/// [`missing_blobs`], and whether no entry was left out.
fn missing_blobs_checked(
    repo: &dyn Repository,
    entries: &[ManifestEntry],
    cone: Option<&oak_core::SparseCone>,
) -> Result<(Vec<Hash>, bool)> {
    let restricted = restricted::load_restricted_blobs(repo);
    let known_lost = known_loss::load_known_lost_blobs(repo);
    let candidates: Vec<&Hash> = entries
        .iter()
        .filter(|entry| {
            !(cone.is_some_and(|cone| !cone.covers(&entry.path))
                || restricted.contains(entry.blob_hash.as_str())
                || known_lost.contains(entry.blob_hash.as_str()))
        })
        .map(|entry| &entry.blob_hash)
        .collect();
    let checked_every_entry = candidates.len() == entries.len();
    let present = repo.has_blobs(&candidates)?;
    let missing: Vec<Hash> = candidates
        .into_iter()
        .zip(present)
        .filter(|(_, present)| !present)
        .map(|(hash, _)| hash.clone())
        .collect();
    Ok((missing, checked_every_entry))
}

fn declared_root_base_with_parent(
    branch_a: &str,
    branch_a_parent: Option<&str>,
    branch_b: &str,
    a_ancestors: &[Hash],
    repo: &dyn Repository,
) -> Result<bool> {
    if branch_a_parent != Some(branch_b) {
        return Ok(false);
    }
    let mut root_count = 0usize;
    let mut branch_owned_root_count = 0usize;
    for hash in a_ancestors {
        let Some(commit) = repo.get_commit_links(hash)? else {
            continue;
        };
        if commit.parent_hash.is_none() && commit.merge_parent_hash.is_none() {
            root_count += 1;
            if commit.branch_name == branch_a {
                branch_owned_root_count += 1;
            }
            if root_count > 1 {
                return Ok(false);
            }
        }
    }
    Ok(root_count == 1 && branch_owned_root_count == 1)
}

/// A breadth-first walk of the *local* ancestry of one head.
///
/// `ancestors` is in BFS order (parent before merge parent at each step);
/// `parents` records the parent edges of every present commit so the resolver
/// can reason about the local graph without re-reading rows; `missing_edges`
/// are parent hashes the walk reached whose commit rows are not local (shallow
/// boundaries, backfill holes, unfetched merge parents).
#[derive(Debug, Default)]
pub(crate) struct AncestorWalk {
    pub(super) ancestors: Vec<Hash>,
    parents: HashMap<String, Vec<Hash>>,
    first_parents: HashMap<String, Hash>,
    missing_edges: Vec<Hash>,
    residual_scan_incomplete: bool,
}

impl AncestorWalk {
    pub(crate) fn missing_edges(&self) -> &[Hash] {
        &self.missing_edges
    }

    pub(crate) fn residual_scan_complete(&self) -> bool {
        !self.residual_scan_incomplete
    }
}

/// Outcome of certifying a merge base / fork point on the local graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommonAncestorCertificate {
    /// The base the complete graph would select.
    Certified(Hash),
    /// A local candidate exists, but the gaps in `missing` could hide a
    /// better one. `link_gaps` is the candidate's first-parent gap: hydrating
    /// it (alongside `missing`) lets a retry link deep blocking gaps into the
    /// candidate's ancestry rather than walking them to the root.
    Uncertified {
        missing: Vec<Hash>,
        link_gaps: Vec<Hash>,
    },
    /// No common ancestor is visible locally.
    NoCommonAncestor,
}

/// A recursive merge base is display/merge data, never a commit. Synthesized
/// bytes stay in memory for prediction; mutating callers may store their
/// content-addressed blobs and tree without inventing history.
pub(crate) struct VirtualMergeBase {
    pub manifest: Manifest,
    pub blobs: HashMap<Hash, Vec<u8>>,
    pub conflicts: HashSet<String>,
}

pub(super) fn base_manifest(repo: &dyn Repository, head: &Hash) -> Result<Manifest> {
    let commit = repo.get_commit_links(head)?.ok_or_else(|| {
        incomplete_ancestry_error("merge bases", "ancestor", std::slice::from_ref(head))
    })?;
    repo.get_manifest(&commit.manifest_hash)?.ok_or_else(|| {
        incomplete_manifest_error("merge bases", "ancestor", &[commit.manifest_hash])
    })
}

fn union_ancestors(repo: &dyn Repository, heads: &[Hash]) -> Result<AncestorWalk> {
    let mut out = AncestorWalk::default();
    let mut seen = HashSet::new();
    for head in heads {
        let walk = collect_ancestors_from_head(repo, head)?;
        out.ancestors.extend(
            walk.ancestors
                .into_iter()
                .filter(|h| seen.insert(h.clone())),
        );
        out.parents.extend(walk.parents);
        out.first_parents.extend(walk.first_parents);
        out.missing_edges.extend(walk.missing_edges);
    }
    Ok(out)
}

fn best_base_set(a: &AncestorWalk, b: &AncestorWalk) -> Vec<Hash> {
    let b_set: HashSet<&Hash> = b.ancestors.iter().collect();
    let common: HashSet<&Hash> = a.ancestors.iter().filter(|h| b_set.contains(h)).collect();
    let dominated: HashSet<&Hash> = common
        .iter()
        .flat_map(|h| a.parents.get(h.as_str()).into_iter().flatten())
        .filter(|h| common.contains(h))
        .collect();
    let mut best: Vec<Hash> = common
        .iter()
        .filter(|h| !dominated.contains(**h))
        .map(|h| (*h).clone())
        .collect();
    best.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    best
}

/// The commits whose snapshots the merge base of two heads is read from: the
/// base itself, or for a criss-cross history every base merged into the
/// virtual one. Empty while missing commits keep the base from being certain.
pub(crate) fn merge_base_commits(
    repo: &dyn Repository,
    left: &Hash,
    right: &Hash,
) -> Result<Vec<Hash>> {
    if let Some(base) = single_merge_base(repo, left, right)? {
        return Ok(vec![base]);
    }
    let a = collect_ancestors_from_head(repo, left)?;
    let b = collect_ancestors_from_head(repo, right)?;
    let best = best_base_set(&a, &b);
    if best.len() < 2 {
        return Ok(match certify_common_ancestor_from_walks(&a, &b) {
            CommonAncestorCertificate::Certified(base) => vec![base],
            CommonAncestorCertificate::Uncertified { .. }
            | CommonAncestorCertificate::NoCommonAncestor => Vec::new(),
        });
    }
    if !a.missing_edges.is_empty() || !b.missing_edges.is_empty() {
        return Ok(Vec::new());
    }
    // The base sets `combine_base_set` reads, each merged one at a time.
    let mut commits = Vec::new();
    let mut groups = vec![best];
    let mut seen = HashSet::new();
    while let Some(heads) = groups.pop() {
        if !seen.insert(heads.iter().map(ToString::to_string).collect::<Vec<_>>()) {
            continue;
        }
        for (i, head) in heads.iter().enumerate() {
            if !commits.contains(head) {
                commits.push(head.clone());
            }
            if i > 0 {
                groups.push(best_base_set(
                    &union_ancestors(repo, &heads[..i])?,
                    &union_ancestors(repo, std::slice::from_ref(head))?,
                ));
            }
        }
    }
    Ok(commits)
}

pub(crate) fn virtual_merge_base(
    repo: &dyn Repository,
    left: Option<&Hash>,
    right: Option<&Hash>,
) -> Result<Option<VirtualMergeBase>> {
    let (Some(left), Some(right)) = (left, right) else {
        return Ok(None);
    };
    if single_merge_base(repo, left, right)?.is_some() {
        return Ok(None);
    }
    let a = collect_ancestors_from_head(repo, left)?;
    let b = collect_ancestors_from_head(repo, right)?;
    let best = best_base_set(&a, &b);
    if best.len() < 2 {
        return Ok(None);
    }
    if !a.missing_edges.is_empty() || !b.missing_edges.is_empty() {
        return Err(incomplete_ancestry_error(
            "criss-cross branch",
            "parent",
            &all_missing_edges(&a, &b),
        ));
    }
    combine_base_set(repo, &best, 0).map(Some)
}

fn base_for_groups(
    repo: &dyn Repository,
    left: &[Hash],
    right: &[Hash],
    depth: usize,
) -> Result<VirtualMergeBase> {
    let a = union_ancestors(repo, left)?;
    let b = union_ancestors(repo, right)?;
    if !a.missing_edges.is_empty() || !b.missing_edges.is_empty() {
        return Err(incomplete_ancestry_error(
            "criss-cross bases",
            "ancestor",
            &all_missing_edges(&a, &b),
        ));
    }
    combine_base_set(repo, &best_base_set(&a, &b), depth)
}

fn combine_base_set(
    repo: &dyn Repository,
    heads: &[Hash],
    depth: usize,
) -> Result<VirtualMergeBase> {
    if depth > 64 {
        return Err(OakError::InvalidArgument(
            "criss-cross merge-base recursion exceeds 64 levels".into(),
        ));
    }
    let Some(first) = heads.first() else {
        return Ok(VirtualMergeBase {
            manifest: Manifest::empty(),
            blobs: HashMap::new(),
            conflicts: HashSet::new(),
        });
    };
    let mut merged = VirtualMergeBase {
        manifest: base_manifest(repo, first)?,
        blobs: HashMap::new(),
        conflicts: HashSet::new(),
    };
    for (i, head) in heads.iter().enumerate().skip(1) {
        // An in-memory merge of the first i bases has those commits as its
        // parents. Its ancestry is their union, not whichever base came first.
        let ancestor = base_for_groups(repo, &heads[..i], std::slice::from_ref(head), depth + 1)?;
        let next = VirtualMergeBase {
            manifest: base_manifest(repo, head)?,
            blobs: HashMap::new(),
            conflicts: HashSet::new(),
        };
        merged = merge_virtual_bases(repo, ancestor, merged, next)?;
    }
    Ok(merged)
}

fn same_entry(a: Option<&ManifestEntry>, b: Option<&ManifestEntry>) -> bool {
    a.map(|e| (&e.blob_hash, e.mode)) == b.map(|e| (&e.blob_hash, e.mode))
}

fn merge_virtual_bases(
    repo: &dyn Repository,
    base: VirtualMergeBase,
    left: VirtualMergeBase,
    right: VirtualMergeBase,
) -> Result<VirtualMergeBase> {
    let mut blobs = base.blobs;
    blobs.extend(left.blobs);
    blobs.extend(right.blobs);
    let outcome = merge_tree::merge_manifests(
        repo,
        &HashMap::new(),
        &base.manifest,
        &left.manifest,
        &right.manifest,
    );
    let mut entries = outcome.clean_entries;
    let mut conflicts = left.conflicts;
    conflicts.extend(right.conflicts);
    conflicts.extend(
        base.conflicts
            .into_iter()
            .filter(|p| !same_entry(left.manifest.get(p), right.manifest.get(p))),
    );
    for conflict in outcome.conflicts {
        let mut clean = None;
        if !conflicts.contains(&conflict.path) {
            if let (Some(ours), Some(theirs)) = (&conflict.branch_entry, &conflict.parent_entry) {
                let ancestor = base.manifest.get(&conflict.path);
                let mode = if ours.mode == theirs.mode {
                    Some(ours.mode)
                } else if ancestor.map(|e| e.mode) == Some(ours.mode) {
                    Some(theirs.mode)
                } else if ancestor.map(|e| e.mode) == Some(theirs.mode) {
                    Some(ours.mode)
                } else {
                    None
                };
                if let Some(mode) = mode.filter(|_| {
                    [Some(ours), Some(theirs), ancestor]
                        .into_iter()
                        .flatten()
                        .all(|e| e.mode != FileMode::Symlink)
                }) {
                    let bytes = |entry: Option<&ManifestEntry>| -> Result<Vec<u8>> {
                        let Some(entry) = entry else {
                            return Ok(Vec::new());
                        };
                        if let Some(bytes) = blobs.get(&entry.blob_hash) {
                            return open_stored(repo, bytes);
                        }
                        let content = if repo.encrypts(&entry.path)? {
                            repo.worktree_content(&entry.path, &entry.blob_hash)?
                        } else {
                            repo.readable_start(&entry.blob_hash, MAX_MERGE_BYTES)?
                        };
                        content.ok_or_else(|| {
                            incomplete_blob_error(
                                "virtual merge base",
                                std::slice::from_ref(&entry.blob_hash),
                            )
                        })
                    };
                    let (a, b, c) = (bytes(ancestor)?, bytes(Some(ours))?, bytes(Some(theirs))?);
                    if ![&a, &b, &c]
                        .iter()
                        .any(|b| b.len() > MAX_MERGE_BYTES || oak_core::diff::is_binary(b))
                    {
                        if let (Ok(a), Ok(b), Ok(c)) = (
                            std::str::from_utf8(&a),
                            std::str::from_utf8(&b),
                            std::str::from_utf8(&c),
                        ) {
                            let merged = create_conflict_content(a, b, c, "base-a", "base-b");
                            if !merged.conflicted {
                                let content = repo
                                    .worktree_blob(&conflict.path, merged.content.into_bytes())?;
                                let hash = oak_core::hash_bytes(&content);
                                blobs.insert(hash.clone(), content);
                                clean = Some(ManifestEntry {
                                    path: conflict.path.clone(),
                                    blob_hash: hash,
                                    mode,
                                });
                            }
                        }
                    }
                }
            }
        }
        if let Some(entry) = clean {
            entries.push(entry);
        } else {
            conflicts.insert(conflict.path);
            if let Some(entry) = conflict.branch_entry.or(conflict.parent_entry) {
                entries.push(entry);
            }
        }
    }
    Ok(VirtualMergeBase {
        manifest: repo.manifest_of(entries)?,
        blobs,
        conflicts,
    })
}

/// The content of a blob in stored form that isn't in the store yet.
pub(crate) fn open_stored(repo: &dyn Repository, bytes: &[u8]) -> Result<Vec<u8>> {
    if let Some(codec) = repo.codec()? {
        if let Some(content) = codec.open(bytes)? {
            return Ok(content);
        }
    }
    Ok(bytes.to_vec())
}

/// Unresolved virtual-base conflicts require an explicit final resolution;
/// an identical decision on both final tips is already a resolution.
pub(crate) fn ambiguous_merge_base_conflicts(
    repo: &dyn Repository,
    left: Option<&Hash>,
    right: Option<&Hash>,
) -> Result<Vec<MergeConflict>> {
    let Some(base) = virtual_merge_base(repo, left, right)? else {
        return Ok(Vec::new());
    };
    let ours = base_manifest(repo, left.expect("virtual base has both heads"))?;
    let theirs = base_manifest(repo, right.expect("virtual base has both heads"))?;
    let mut paths: Vec<String> = base
        .conflicts
        .into_iter()
        .filter(|p| !same_entry(ours.get(p), theirs.get(p)))
        .collect();
    paths.sort();
    Ok(paths
        .into_iter()
        .map(|path| MergeConflict {
            branch_entry: ours.get(&path).cloned(),
            parent_entry: theirs.get(&path).cloned(),
            file_or_folder: false,
            path,
        })
        .collect())
}

/// Certify the merge base of two local ancestry walks.
///
/// Selection (complete or partial graph): the common ancestors are
/// `A ∩ B`; a *best* common ancestor is one that is not a parent of another
/// common ancestor (no common descendant). The result is the first best common
/// ancestor in `a`'s BFS order — for criss-cross histories with several best
/// common ancestors that order is the deterministic tie-break.
///
/// Certification on a partial graph: let `C` be the local selection and
/// `gaps(C)` the missing edges reached walking `C`'s own local ancestry. `C`
/// is certified only when every missing edge of *both* walks is in `gaps(C)`.
/// Proof sketch (G = complete graph, L = local rows):
/// 1. Every commit reachable in G from `a`/`b` but not in L lies behind some
///    walk gap `m` (the first absent commit on any path), so it is an
///    ancestor of `m`, hence a proper ancestor of `C`, hence not a best
///    common ancestor in G (`C` is common and descends from it).
/// 2. If two local common ancestors are related in G but not in L, the G path
///    between them crosses a gap, so the older one is a proper ancestor of `C`.
///    Therefore every best common ancestor of G is locally visible and locally
///    best, `C` itself is best in G, and any locally-best-but-not-G-best
///    commit is a proper ancestor of `C` (it would fail this check if chosen).
/// 3. Commits that are not ancestors of a gap keep their BFS depth and
///    discovery order in G, so G's first best common ancestor is `C`.
///
/// A depth filter is not sound here: a better base can hide behind a target
/// gap at any depth (its BFS depth is bounded by the longest path, not the
/// candidate's shortest one), so gaps are never dismissed as "too deep".
/// Shallow checkouts stay certifiable because their boundary gaps are below
/// the base: reached from the base's own walk.
pub(crate) fn certify_common_ancestor_from_walks(
    a_walk: &AncestorWalk,
    b_walk: &AncestorWalk,
) -> CommonAncestorCertificate {
    let b_ancestor_set: HashSet<&str> = b_walk.ancestors.iter().map(|h| h.as_str()).collect();
    let common: Vec<&Hash> = a_walk
        .ancestors
        .iter()
        .filter(|hash| b_ancestor_set.contains(hash.as_str()))
        .collect();
    if common.is_empty() {
        return CommonAncestorCertificate::NoCommonAncestor;
    }
    // Common ancestry is ancestor-closed within the local graph, so a common
    // ancestor is dominated exactly when it is a parent of another one.
    let common_set: HashSet<&str> = common.iter().map(|h| h.as_str()).collect();
    let mut dominated: HashSet<&str> = HashSet::new();
    for hash in &common {
        for parent in a_walk
            .parents
            .get(hash.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            if common_set.contains(parent.as_str()) {
                dominated.insert(parent.as_str());
            }
        }
    }
    let candidate = common
        .iter()
        .find(|hash| !dominated.contains(hash.as_str()))
        .copied()
        .expect("a finite DAG has an undominated common ancestor")
        .clone();

    if a_walk.missing_edges.is_empty() && b_walk.missing_edges.is_empty() {
        return CommonAncestorCertificate::Certified(candidate);
    }

    // gaps(C): walk C's local ancestry over the edges already recorded by
    // `a_walk` (C's ancestry is a subset of it).
    let mut candidate_gap_set: HashSet<&str> = HashSet::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&Hash> = VecDeque::from([&candidate]);
    while let Some(hash) = queue.pop_front() {
        if !seen.insert(hash.as_str()) {
            continue;
        }
        match a_walk.parents.get(hash.as_str()) {
            Some(parents) => queue.extend(parents.iter()),
            None => {
                candidate_gap_set.insert(hash.as_str());
            }
        }
    }

    let mut offending: Vec<Hash> = Vec::new();
    let mut offending_set: HashSet<&str> = HashSet::new();
    for gap in a_walk
        .missing_edges
        .iter()
        .chain(b_walk.missing_edges.iter())
    {
        if !candidate_gap_set.contains(gap.as_str()) && offending_set.insert(gap.as_str()) {
            offending.push(gap.clone());
        }
    }
    if offending.is_empty() {
        return CommonAncestorCertificate::Certified(candidate);
    }
    // First-parent gap below the candidate (main's history in Oak shapes).
    let mut link_gaps = Vec::new();
    let mut cursor = &candidate;
    let mut first_parent_seen: HashSet<&str> = HashSet::new();
    while first_parent_seen.insert(cursor.as_str()) {
        match a_walk.first_parents.get(cursor.as_str()) {
            Some(parent) if a_walk.parents.contains_key(parent.as_str()) => cursor = parent,
            Some(parent) => {
                link_gaps.push(parent.clone());
                break;
            }
            None => break,
        }
    }
    CommonAncestorCertificate::Uncertified {
        missing: offending,
        link_gaps,
    }
}

/// The merge base of two heads, when it is the only best one, read from the
/// commits made since it: the history behind it is as long as the repository
/// is old. `None` says nothing; the full walks decide then.
///
/// The answer is the one [`certify_common_ancestor_from_walks`] gives. Every
/// commit that only one head reaches is visited before the walk ends, and so
/// is every best common ancestor, since the commits on the way to one are not
/// common themselves. A visited commit that isn't stored and isn't known to be
/// behind a common ancestor could hide a better base, so it ends the search
/// without an answer. What is never visited is behind the base.
pub(crate) fn single_merge_base(
    repo: &dyn Repository,
    left: &Hash,
    right: &Hash,
) -> Result<Option<Hash>> {
    if let Some(base) = nearby_ancestor_base(repo, left, right)? {
        return Ok(Some(base));
    }
    Ok(recent_merge_base(repo, left, right)?.map(|(base, _)| base))
}

/// [`single_merge_base`] by walking both histories together, newest commit
/// first, with the number of commits it read. Timestamps only decide how soon
/// it ends, never the answer.
pub(super) fn recent_merge_base(
    repo: &dyn Repository,
    left: &Hash,
    right: &Hash,
) -> Result<Option<(Hash, usize)>> {
    const LEFT: u8 = 1;
    const RIGHT: u8 = 2;
    const COMMON: u8 = LEFT | RIGHT;
    /// Behind a common ancestor.
    const BEHIND: u8 = 4;

    struct Seen {
        reached: u8,
        queued: bool,
        /// Its time and parents.
        commit: Option<(DateTime<Utc>, Vec<Hash>)>,
    }

    let mut seen: HashMap<Hash, Seen> = HashMap::new();
    // A commit that isn't stored has no time and comes out first.
    let mut queue: BinaryHeap<(DateTime<Utc>, Hash)> = BinaryHeap::new();
    // Queued commits not known to be behind a common ancestor.
    let mut open = 0usize;
    let mut candidates: Vec<Hash> = Vec::new();
    let mut reach = vec![(left.clone(), LEFT), (right.clone(), RIGHT)];
    loop {
        for (hash, from) in reach.drain(..) {
            if !seen.contains_key(&hash) {
                let commit = repo.get_commit_header(&hash)?.map(|commit| {
                    let parents = [commit.parent_hash, commit.merge_parent_hash];
                    (commit.timestamp, parents.into_iter().flatten().collect())
                });
                seen.insert(
                    hash.clone(),
                    Seen {
                        reached: 0,
                        queued: false,
                        commit,
                    },
                );
            }
            let entry = seen.get_mut(&hash).expect("inserted above");
            let before = entry.reached;
            entry.reached |= from;
            if entry.reached == before {
                continue;
            }
            if entry.queued {
                if before & BEHIND == 0 && entry.reached & BEHIND != 0 {
                    open -= 1;
                }
                continue;
            }
            entry.queued = true;
            if entry.reached & BEHIND == 0 {
                open += 1;
            }
            let at = entry
                .commit
                .as_ref()
                .map_or(DateTime::<Utc>::MAX_UTC, |(at, _)| *at);
            queue.push((at, hash));
        }
        if open == 0 {
            break;
        }
        let (_, hash) = queue.pop().expect("open commits are queued");
        let entry = seen.get_mut(&hash).expect("queued commits are seen");
        entry.queued = false;
        let mut pass_on = entry.reached;
        if pass_on & BEHIND == 0 {
            open -= 1;
            if pass_on == COMMON {
                candidates.push(hash.clone());
                pass_on |= BEHIND;
            }
        }
        let Some((_, parents)) = &entry.commit else {
            if pass_on & BEHIND == 0 || candidates.last() == Some(&hash) {
                return Ok(None);
            }
            continue;
        };
        reach.extend(parents.iter().map(|parent| (parent.clone(), pass_on)));
    }
    candidates.retain(|hash| seen[hash].reached & BEHIND == 0);
    Ok(match candidates.as_slice() {
        [base] => Some((base.clone(), seen.len())),
        _ => None,
    })
}

/// Certify the merge base / fork point of two heads on the local graph.
/// Prove a nearby tip-to-tip ancestor relationship without walking older
/// history. A verified path from one tip to the other makes the older tip
/// the unique best common ancestor even if other ancestry edges are absent.
/// Failure to find such a path is not evidence of non-ancestry.
pub(crate) fn nearby_ancestor_base(
    repo: &dyn Repository,
    left: &Hash,
    right: &Hash,
) -> Result<Option<Hash>> {
    for (descendant, ancestor) in [(left, right), (right, left)] {
        let mut cursor = descendant.clone();
        let mut seen = HashSet::new();
        for _ in 0..64 {
            if !seen.insert(cursor.clone()) {
                break;
            }
            let Some(commit) = repo.get_commit_links(&cursor)? else {
                break;
            };
            if &cursor == ancestor {
                return Ok(Some(cursor));
            }
            // Preserve the existing conservative incomplete-merge-ancestry
            // contract. The fast path only covers a simple first-parent
            // chain; any merge before the target uses the full verifier.
            if commit.merge_parent_hash.is_some() {
                break;
            }
            let Some(parent) = commit.parent_hash else {
                break;
            };
            cursor = parent;
        }
    }
    Ok(None)
}

/// Certification is independent of the optional residual-history diagnostic.
pub(crate) fn certify_common_ancestor(
    repo: &dyn Repository,
    a_head: &Hash,
    b_head: &Hash,
) -> Result<(CommonAncestorCertificate, AncestorWalk, AncestorWalk)> {
    if let Some(base) = nearby_ancestor_base(repo, a_head, b_head)? {
        return Ok((
            CommonAncestorCertificate::Certified(base),
            collect_ancestors_bounded(repo, a_head, Some(64))?,
            collect_ancestors_bounded(repo, b_head, Some(64))?,
        ));
    }
    let a_walk = collect_ancestors_from_head(repo, a_head)?;
    let b_walk = collect_ancestors_from_head(repo, b_head)?;
    Ok((
        certify_common_ancestor_from_walks(&a_walk, &b_walk),
        a_walk,
        b_walk,
    ))
}

fn all_missing_edges(a_walk: &AncestorWalk, b_walk: &AncestorWalk) -> Vec<Hash> {
    a_walk
        .missing_edges
        .iter()
        .chain(b_walk.missing_edges.iter())
        .cloned()
        .collect()
}

/// Collect ancestor commit hashes starting from a specific head hash using BFS.
/// Follows both parent_hash and merge_parent_hash to correctly traverse the DAG.
pub(super) fn collect_ancestors_from_head(
    repo: &dyn Repository,
    head: &Hash,
) -> Result<AncestorWalk> {
    collect_ancestors_bounded(repo, head, None)
}

pub(super) fn collect_ancestors_bounded(
    repo: &dyn Repository,
    head: &Hash,
    limit: Option<usize>,
) -> Result<AncestorWalk> {
    let mut ancestors = Vec::new();
    let mut parents = HashMap::new();
    let mut first_parents = HashMap::new();
    let mut missing_edges = Vec::new();
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back(head.clone());

    while let Some(hash) = queue.pop_front() {
        if limit.is_some_and(|limit| visited.len() >= limit) {
            queue.push_front(hash);
            break;
        }
        if !visited.insert(hash.to_string()) {
            continue;
        }
        let Some(commit) = repo.get_commit_links(&hash)? else {
            missing_edges.push(hash);
            continue;
        };
        if let Some(parent) = &commit.parent_hash {
            first_parents.insert(hash.to_string(), parent.clone());
        }
        let edges: Vec<Hash> = [commit.parent_hash, commit.merge_parent_hash]
            .into_iter()
            .flatten()
            .collect();
        queue.extend(edges.iter().cloned());
        parents.insert(hash.to_string(), edges);
        ancestors.push(hash);
    }
    if !missing_edges.is_empty() {
        // What reports this tells its reader to pull, which has to look for it.
        crate::commands::sync::forget_complete_history(repo);
    }

    Ok(AncestorWalk {
        ancestors,
        parents,
        first_parents,
        missing_edges,
        residual_scan_incomplete: !queue.is_empty(),
    })
}
