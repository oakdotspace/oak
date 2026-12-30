//! Fetching the remote parent (`main`) snapshot, trees, blobs, and ancestor chain.

use futures_util::StreamExt;
use oak_core::{Blob, Commit, Hash, ManifestEntry, MetadataKey, OakError, Repository, Result};
use serde::{Deserialize, Serialize};

use super::commit_meta::{
    commit_metadata, fetch_commit_metadata, fetch_verified_commit, file_change_from_wire,
    files_for_remote_commit, store_verified_commit, CommitInfoEntry, CommitInfoResp,
    RemoteCommitMeta,
};
use crate::commands::{self, access, blob_fetch, credentials};
use crate::http::with_auth;
use crate::output;

// ---------------------------------------------------------------------------
// Server fetch path (used when the parent branch isn't materialized locally,
// or its local head is stale — both are true for `main` in practice).
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RepoInfoResponse {
    #[serde(default)]
    head: Option<String>,
    #[serde(default)]
    encrypted_paths: Option<String>,
    /// What `/commits/info` says about `head`, but for the directories it
    /// shares with the commit named in `since`. Servers that predate it, and
    /// ones that can't answer, leave it out.
    #[serde(default)]
    head_info: Option<CommitInfoResp>,
}

/// Fetch the parent branch's HEAD commit + manifest + missing blobs from
/// the remote, materialize them in local storage, and return the head
/// hash. Always re-reads from the server — local state for `main` is
/// unreliable (no branch row by design; the `branch_heads` row, if
/// present at all, may be from a prior orphaned pull and lag the real
/// remote HEAD).
///
/// The synthesized local commit copies `parent_hash` and
/// `merge_parent_hash` from the server's commit (via `/commits/info`) so
/// the LCA finder can walk back through the chain on later merges/syncs
/// — without that linkage, every multi-merge cycle drops the LCA to an
/// empty manifest and surfaces a full-file conflict on every changed
/// path.
///
/// Cost: one HTTP call to resolve the head, one to fetch commit
/// metadata, plus one tree-listing call per directory under it, plus
/// one raw-blob fetch for every file whose hash isn't already in our
/// blobs table. Repos that have been clone / pull'd recently will hit
/// the blob fast-path for most files.
pub(crate) async fn fetch_parent_from_server(
    repo: &dyn Repository,
    parent_name: &str,
    need: AncestryNeed,
) -> Result<Option<Hash>> {
    match fetch_parent_from_server_with_remote(repo, parent_name, None, need).await {
        Ok(head) => Ok(head),
        Err(err) => {
            record_parent_integrity_failure_if_any(repo, parent_name, &err);
            Err(err)
        }
    }
}

pub(crate) async fn fetch_parent_from_server_with_remote(
    repo: &dyn Repository,
    parent_name: &str,
    remote_override: Option<&str>,
    need: AncestryNeed,
) -> Result<Option<Hash>> {
    fetch_parent_from_server_with_remote_quiet(repo, parent_name, remote_override, false, need)
        .await
}

/// How much of the parent's commit graph a `fetch_parent_*` caller needs.
///
/// Either way the parent's head commit row is stored only after
/// `Commit::rehydrate_verified` reproduces the server's hash, its snapshot is
/// hydrated, and the branch/head pointers end up identical. The variants
/// differ only in how much *ancestry* is linked below that head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AncestryNeed {
    /// The caller only uses the parent's head (`oak switch -c`,
    /// remote-branch seed lookup). The only
    /// difference from `Complete`: when the server's head is *already* the
    /// local, hydrated parent head, pre-existing gaps below it (a shallow
    /// clone's boundary, partial state from older binaries) are not walked
    /// and repaired here — the local graph is untouched, so every reader sees
    /// exactly what it saw before the call, and the next `Complete` caller
    /// repairs before any merge-base use. A *moved* head always links the
    /// complete ancestry, exactly like `Complete`: advancing the shared local
    /// ref must never leave other local branches' fork points less resolvable
    /// than a complete refresh would. The legacy parentless-head repair also
    /// still runs.
    HeadOnly,
    /// The caller computes a merge base, re-parents, or decides containment
    /// (sync/pull, push re-parent, merge finish/recovery, `oak fetch` as the
    /// advertised history repair): link the complete ancestry closure and
    /// repair gaps left by shallow clones or older binaries.
    Complete,
}

pub(crate) async fn fetch_parent_from_server_with_remote_quiet(
    repo: &dyn Repository,
    parent_name: &str,
    remote_override: Option<&str>,
    quiet: bool,
    need: AncestryNeed,
) -> Result<Option<Hash>> {
    fetch_parent_with_bounds(
        repo,
        parent_name,
        remote_override,
        quiet,
        need,
        FetchBounds::Unbounded,
    )
    .await
}

/// How long a parent fetch may wait on the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchBounds {
    /// The transfer commands (`oak fetch`, `oak pull`, merge): no deadline,
    /// so a slow link never cuts a long transfer off.
    Unbounded,
    /// A head verification made on the way to something else (branch
    /// creation, `oak merge --dry-run`): the head
    /// request has a short total deadline, and every later request fails
    /// when the server stalls (connect and per-read idle deadlines) instead
    /// of hanging the command. A transfer that keeps making progress is
    /// never cut off.
    HeadProbe,
}

pub(crate) async fn fetch_parent_with_bounds(
    repo: &dyn Repository,
    parent_name: &str,
    remote_override: Option<&str>,
    quiet: bool,
    need: AncestryNeed,
    bounds: FetchBounds,
) -> Result<Option<Hash>> {
    // This path resolves `main`'s head through the repo info endpoint;
    // refuse rather than silently fetching main's head under another name.
    if parent_name != "main" {
        return Err(OakError::BranchNotFound(format!(
            "Parent branch '{parent_name}' is not 'main'; branches parent onto 'main'."
        )));
    }

    let remote = if let Some(remote) = remote_override {
        remote.trim_end_matches('/').to_string()
    } else {
        repo.get_metadata(MetadataKey::RemoteUrl)?.ok_or_else(|| {
            OakError::Server("Repository has no remote configured. Run `oak push` first.".into())
        })?
    };
    let remote = remote.trim_end_matches('/').to_string();
    let (owner, repo_name) = commands::read_repo_identity(repo)?;
    let api_key = credentials::effective_token_for_repository(&remote, repo);

    let client = match bounds {
        FetchBounds::Unbounded => crate::http::api_client(),
        FetchBounds::HeadProbe => crate::http::stall_bounded_api_client(),
    };

    if quiet {
        output::vlog(&format!("Updating '{parent_name}' from {remote}…"));
    } else {
        output::info(&format!("Updating '{parent_name}' from {remote}…"));
    }

    // 1. Resolve parent's HEAD via the repo info endpoint. Non-success goes
    // through `server_error` rather than `error_for_status`: the latter
    // passes 3xx through (redirects are disabled on `api_client`), so a
    // moved host would surface as a JSON decode error instead of the
    // structured `RemoteMoved` that `oak fetch` / `oak pull` know how to
    // follow.
    // It names the commit the checkout has all of, for `head_info`.
    let asked_since = hydrated_base(repo)?.map(|(commit, _)| commit);
    let info_url = head_url(&remote, &owner, &repo_name, asked_since.as_ref());
    let head_request = with_auth(client.get(&info_url), api_key.as_deref());
    let resp = match bounds {
        FetchBounds::Unbounded => crate::http::ahead::send(head_request)
            .await
            .map_err(|e| OakError::Http(e.to_string()))?,
        FetchBounds::HeadProbe => {
            let timeout = crate::http::head_probe_timeout();
            crate::http::ahead::send(head_request.timeout(timeout))
                .await
                .map_err(|e| OakError::Http(crate::http::transport_failure_reason(&e, timeout)))?
        }
    };
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let info: RepoInfoResponse = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if let Some(target) = access::RepoTarget::for_endpoint(
        &remote,
        &format!("{owner}/{repo_name}"),
        api_key.as_deref(),
    ) {
        crate::crypt_state::refresh(
            repo,
            &target,
            info.encrypted_paths.as_deref(),
            crate::crypt_state::WhenLocked::Refuse,
        )
        .await?;
    }
    // No HEAD means the parent branch (`main`) hasn't been bootstrapped by
    // any squash-merge yet. That's a legitimate state — a repo where peers
    // have only pushed feature branches — not an error. Report "no parent
    // head" so the caller can treat the sync as a no-op.
    let Some(head_str) = info.head else {
        record_parent_checked(repo, parent_name, None);
        return Ok(None);
    };
    let head_hash = Hash(head_str.clone());

    // If we already have this commit, the local branch_heads row already
    // points at it, AND the manifest's blobs are all present, nothing to
    // fetch. The hydration check matters because older binaries could publish
    // `main`'s commit/manifest before every blob was local; trusting only the
    // commit row leaves the next sync/reset to fail with a bare "Blob not
    // found" during materialization.
    let local_head = repo.get_branch_head(parent_name)?;
    if local_head.as_ref() == Some(&head_hash) && parent_snapshot_is_hydrated(repo, &head_hash)? {
        let local_commit =
            repo.get_commit(&head_hash)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("parent head for '{parent_name}'"),
                    missing: head_hash.short().to_string(),
                })?;
        // Older `oak merge` binaries stored the server's squash commit under
        // its hash with a placeholder author and the client's clock, so the
        // row can't reproduce that hash (`oak doctor file` reports it
        // corrupt). Re-derive it from the server; the repair never touches
        // edges, so the reads below are unaffected.
        if local_commit.verify_fields().is_err() {
            if let Some(verified) = fetch_verified_commit(
                &client,
                &remote,
                &owner,
                &repo_name,
                &head_hash,
                api_key.as_deref(),
            )
            .await
            {
                store_verified_commit(repo, &verified)?;
            }
        }
        let local_parent = local_commit.parent_hash.clone();
        let local_merge_parent = local_commit.merge_parent_hash.clone();
        let parentless_head_with_other_main_commits = local_parent.is_none()
            && local_merge_parent.is_none()
            && repo
                .get_commits_for_branch(parent_name)?
                .into_iter()
                .any(|commit| commit.hash != head_hash);
        // The head didn't move, so the local graph readers see is unchanged.
        // A head-only caller therefore skips the (history-sized) walk for
        // gaps below it — a shallow clone's boundary or older binaries'
        // partial state — which the next `Complete` caller repairs before any
        // merge-base use. A parentless legacy head row is repaired either way:
        // it would read as a root, not as a gap.
        if parentless_head_with_other_main_commits
            || (need == AncestryNeed::Complete
                && local_ancestry_has_missing_edges(
                    repo,
                    [local_parent.clone(), local_merge_parent.clone()],
                )?)
        {
            // Only the head's parent edges are read here, never its trees.
            let head_meta = fetch_commit_metadata(
                &client,
                &remote,
                &owner,
                &repo_name,
                &head_hash,
                api_key.as_deref(),
                true,
                None,
            )
            .await?;
            let report = backfill_parent_ancestor_chain(
                repo,
                &client,
                &remote,
                &owner,
                &repo_name,
                vec![
                    local_parent,
                    local_merge_parent,
                    head_meta.parent_hash,
                    head_meta.merge_parent_hash,
                ],
                api_key.as_deref(),
            )
            .await?;
            report_parent_backfill(parent_name, &report);
        }
        reconcile_synthetic_main(repo, &head_hash)?;
        ensure_branch_row(repo, parent_name)?;
        record_parent_checked(repo, parent_name, Some(&head_hash));
        return Ok(Some(head_hash));
    }

    // 2. Fetch the head commit's metadata first. Current servers ship the
    //    commit's manifest hash plus its tree objects with `/commits/info`,
    //    which lets us reconstruct the manifest with file modes intact and —
    //    critically for Invariant 1 — store it under the server's manifest
    //    hash verbatim instead of a locally recomputed one.
    //    The directories of the last head verified hydrated are local, so
    //    only the ones that differ are asked for: a small change to a large
    //    repository is a small answer.
    // A checkout that has never recorded one (a fresh clone, or one made
    // by an older binary) checks its local head once, which records it.
    if hydrated_base(repo)?.is_none() {
        if let Some(local) = local_head.as_ref() {
            parent_snapshot_is_hydrated(repo, local)?;
        }
    }
    let base = hydrated_base(repo)?.filter(|(commit, _)| *commit != head_hash);
    let fetch_meta = |base: Option<Hash>| {
        let (client, remote) = (&client, &remote);
        let (owner, repo_name, head_hash) = (&owner, &repo_name, &head_hash);
        let api_key = api_key.as_deref();
        async move {
            fetch_commit_metadata(
                client,
                remote,
                owner,
                repo_name,
                head_hash,
                api_key,
                false,
                base.as_ref(),
            )
            .await
        }
    };
    // The answer that named the head may have brought this too.
    let brought = match (&asked_since, &base, info.head_info) {
        (Some(asked), Some((commit, _)), Some(answer)) if asked == commit => {
            Some(commit_metadata(answer, &head_hash)).filter(|meta| meta.manifest_hash.is_some())
        }
        _ => None,
    };
    let mut meta = match brought {
        Some(meta) => meta,
        None => fetch_meta(base.as_ref().map(|(commit, _)| commit.clone())).await?,
    };

    // 3. Check the server shipped the head's canonical tree objects. Older
    //    servers that omit `/commits/info` trees cannot provide enough data
    //    to preserve file modes or the server's manifest hash, so fail
    //    instead of publishing a guessed local main.
    //
    //    The files whose blobs must be local: those that changed since the
    //    last head verified hydrated (its other blobs are local, and blobs are
    //    never deleted), or every file when there is none.
    let base_root = base.as_ref().map(|(_, root)| root);
    let mut snapshot = head_snapshot(repo, &meta, base_root)?;
    if snapshot.is_none() && base_root.is_some() {
        // What was left out could not be read here after all.
        meta = fetch_meta(None).await?;
        snapshot = head_snapshot(repo, &meta, None)?;
    }
    let Some((head_manifest_hash, entries)) = snapshot else {
        return Err(OakError::Server(
            "remote commit metadata did not include canonical tree objects; update the server before syncing this parent branch".to_string(),
        ));
    };

    // 4. Fetch any blob we don't already have, and the commits below the head
    //    (6b), which wait on nothing the blobs do.
    let mut wanted: Vec<&ManifestEntry> = Vec::new();
    let mut unique = std::collections::HashSet::new();
    for entry in &entries {
        if unique.insert(&entry.blob_hash)
            && !repo.has_blob(&entry.blob_hash)?
            && !oak_core::ensure_empty_blob(repo, &entry.blob_hash)?
        {
            wanted.push(entry);
        }
    }
    let ancestors = || {
        backfill_parent_ancestor_chain(
            repo,
            &client,
            &remote,
            &owner,
            &repo_name,
            vec![meta.parent_hash.clone(), meta.merge_parent_hash.clone()],
            api_key.as_deref(),
        )
    };
    let batched = repo
        .as_sqlite()
        .filter(|_| wanted.len() > RAW_FETCH_MAX_FILES);
    let report = if let Some(sqlite) = batched {
        let hashes: Vec<Hash> = wanted.iter().map(|entry| entry.blob_hash.clone()).collect();
        // The trees the server sent carry each file's size.
        let sizes: blob_fetch::BlobSizes = meta
            .trees
            .iter()
            .flat_map(|tree| tree.entries.iter())
            .filter(|entry| entry.kind == oak_core::TreeEntryKind::Blob)
            .filter_map(|entry| Some((entry.hash.clone(), entry.size?)))
            .collect();
        let (remote, owner, name) = (remote.as_str(), owner.as_str(), repo_name.as_str());
        let key = api_key.as_deref();
        let blobs = async {
            for page in hashes.chunks(BATCH_FETCH_PAGE_FILES) {
                blob_fetch::ensure_single_chunk_blobs_local(
                    sqlite, remote, owner, name, key, page, &sizes,
                )
                .await?;
            }
            Ok(())
        };
        match tokio::join!(blobs, ancestors()) {
            (Ok(()), report) => report?,
            (Err(error @ OakError::Http(_)), _) => return Err(error),
            // Not every file is stored the way its size says, or something is
            // withheld: ask first. The ancestors' own answer may have failed
            // too; what they stored is not asked for again.
            (Err(error), _) => {
                output::vlog(&format!("asking for the files' chunks after all: {error}"));
                for page in hashes.chunks(BATCH_FETCH_PAGE_FILES) {
                    blob_fetch::ensure_blobs_local_sized(
                        sqlite, remote, owner, name, key, page, &sizes,
                    )
                    .await?;
                }
                ancestors().await?
            }
        }
    } else {
        let files = fetch_raw_files(
            &client,
            format!("{remote}/api/{owner}/{repo_name}/raw/{head_str}"),
            &wanted,
            api_key.as_deref(),
        );
        let (files, report) = tokio::join!(files, ancestors());
        for blob in files? {
            repo.store_blob(&blob)?;
        }
        report?
    };
    if !wanted.is_empty() {
        output::info(&format!("  downloaded {} new file(s)", wanted.len()));
    }

    // 5. Store the server's own tree objects so `get_manifest(head_manifest_hash)`
    //    resolves the exact tree the server has, including file modes.
    for tree in &meta.trees {
        repo.store_tree(tree)?;
    }

    // 6. Synthesize a local commit row for the parent's HEAD only after the
    //    server provides every field needed to recompute its content address.
    //    Storing a row under the server's hash with placeholder metadata breaks
    //    the content-addressed invariant and corrupts later ancestry walks.
    let head_parent = meta.parent_hash.clone();
    let files = if let Some(files) = meta.files {
        files
    } else {
        // Best effort only: fetch paths prefer server-provided file rows.
        // The manifest diff can only succeed when both sides are already
        // local; otherwise it returns empty rather than inventing changes.
        files_for_remote_commit(repo, head_parent.as_ref(), &head_manifest_hash)?
    };
    let author = meta.author.ok_or_else(|| {
        OakError::Server("remote commit metadata omitted author for parent head".to_string())
    })?;
    let timestamp = meta.timestamp.ok_or_else(|| {
        OakError::Server("remote commit metadata omitted timestamp for parent head".to_string())
    })?;
    // The head of the parent branch was committed *on* the parent branch, so
    // its own branch name and `parent_name` agree; still prefer the server's
    // field when present since branch_name is part of the hash preimage.
    let head_branch_name = meta.branch_name.unwrap_or_else(|| parent_name.to_string());
    // `rehydrate_verified` proves the metadata reproduces the server's hash,
    // tolerating the microsecond truncation Postgres applied to commits that
    // hashed nanosecond timestamps (every pre-truncation squash merge).
    let commit = Commit::rehydrate_verified(
        &head_hash,
        head_branch_name,
        meta.parent_hash,
        meta.merge_parent_hash,
        head_manifest_hash,
        author,
        meta.message,
        files,
        timestamp,
    )
    .map_err(|e| {
        OakError::InvalidHash(format!(
            "remote commit metadata for parent head does not reproduce its hash: {e}"
        ))
    })?;
    store_verified_commit(repo, &commit)?;

    // 6b. The parent commit chain, backfilled above. That runs for every caller,
    //     `HeadOnly` included: the head moved, and the local `main` ref is
    //     shared by every local branch whose fork point lies below the new
    //     segment (squash-merge parents included).
    report_parent_backfill(parent_name, &report);

    // 6c. Reconcile swap (Invariant 1): a local synthetic `main` commit
    //     whose manifest equals this canonical head's is the same snapshot
    //     under a non-canonical identity. Repoint anything still anchored
    //     on it (branch heads, HEAD) to the canonical hash. The synthetic
    //     rows themselves are kept — commits are never deleted.
    reconcile_synthetic_main(repo, &head_hash)?;

    // 7. Branch row + head pointer.
    ensure_branch_row(repo, parent_name)?;
    repo.set_branch_head(parent_name, &head_hash)?;
    record_parent_checked(repo, parent_name, Some(&head_hash));
    record_hydrated_head(repo, &head_hash);

    Ok(Some(head_hash))
}

/// Up to this many files come one request each, all at once: one wait on the
/// server, against the three it takes to ask where a batch's content is and
/// fetch it. More than this are fetched as a batch, so that a large change
/// upstream costs its size and not its number of files.
pub(super) const RAW_FETCH_MAX_FILES: usize = 16;

/// Files per batch, so an interrupted fetch keeps the ones before.
const BATCH_FETCH_PAGE_FILES: usize = 4096;

/// Ask for the remote's `main` head now, for a parent fetch that will want it
/// soon ([`crate::http::ahead`]). The caller makes sure it is still the answer
/// by then, or calls [`forget_remote_head`].
pub(crate) fn ask_remote_head_ahead(repo: &dyn Repository, remote_override: Option<&str>) {
    if let Some((url, api_key)) = remote_head_url(repo, remote_override) {
        crate::http::ahead::start(with_auth(
            crate::http::api_client().get(url),
            api_key.as_deref(),
        ));
    }
}

/// Drop an answer to [`ask_remote_head_ahead`]: the next fetch asks again.
pub(crate) fn forget_remote_head(repo: &dyn Repository, remote_override: Option<&str>) {
    if let Some((url, _)) = remote_head_url(repo, remote_override) {
        crate::http::ahead::forget(&url);
    }
}

fn remote_head_url(
    repo: &dyn Repository,
    remote_override: Option<&str>,
) -> Option<(String, Option<String>)> {
    let remote = match remote_override {
        Some(remote) => remote.to_string(),
        None => repo.get_metadata(MetadataKey::RemoteUrl).ok()??,
    };
    let remote = remote.trim_end_matches('/');
    let (owner, name) = commands::read_repo_identity(repo).ok()?;
    let api_key = credentials::effective_token_for_repository(remote, repo);
    let since = hydrated_base(repo).ok()?.map(|(commit, _)| commit);
    Some((head_url(remote, &owner, &name, since.as_ref()), api_key))
}

/// Where the head of `main` is asked for, by a checkout that has all of the
/// commit `since`.
fn head_url(remote: &str, owner: &str, name: &str, since: Option<&Hash>) -> String {
    let mut url = format!("{remote}/api/{owner}/{name}");
    if let Some(since) = since {
        url.push_str(&format!("?since={since}"));
    }
    url
}

/// The files of `entries`, read from a commit's raw endpoint and checked
/// against the hashes the server named.
async fn fetch_raw_files(
    client: &reqwest::Client,
    raw_url: String,
    entries: &[&ManifestEntry],
    api_key: Option<&str>,
) -> Result<Vec<Blob>> {
    use futures_util::stream::{StreamExt, TryStreamExt};

    futures_util::stream::iter(entries.iter().map(|entry| {
        // Encoded: a `#`, `?` or `%` in a name isn't part of the URL's syntax.
        let path: Vec<_> = entry
            .path
            .split('/')
            .map(oak_core::urlencoding::encode)
            .collect();
        let url = format!("{raw_url}/{}", path.join("/"));
        let request = with_auth(client.get(url), api_key);
        async move {
            let resp = request
                .send()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            if !resp.status().is_success() {
                // Same rationale as the info GET above: `server_error` (not
                // `error_for_status`) so a moved host is reported as such.
                return Err(crate::http::server_error(resp).await);
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            let blob = Blob::new(bytes.to_vec());
            // Sanity check: the hash we computed locally has to match the
            // hash the server told us about. Mismatch implies content
            // corruption in flight or a server bug — bail rather than
            // silently storing garbage under the wrong key.
            if blob.hash != entry.blob_hash {
                return Err(OakError::Server(format!(
                    "Blob hash mismatch for {}: server said {}, local computed {}",
                    entry.path, entry.blob_hash, blob.hash
                )));
            }
            Ok(blob)
        }
    }))
    .buffer_unordered(RAW_FETCH_MAX_FILES)
    .try_collect()
    .await
}

/// Backfill missing ancestor rows for a server-only parent branch.
///
/// Fetching a parent head without its ancestors leaves the LCA walk unable to
/// connect that head back to a local fork point. This helper stores faithful
/// content-addressed rows for any missing parent or merge-parent edge the
/// server can describe. It intentionally does not invent placeholder rows: if
/// the server omits fields required by the commit hash, the remaining gap stays
/// missing and the merge path reports `IncompleteAncestry` instead of
/// fabricating a base.
///
/// A request that fails is an error, so an unreachable server is never
/// reported as history the server doesn't have.
pub(super) async fn backfill_parent_ancestor_chain(
    repo: &dyn Repository,
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    roots: Vec<Option<Hash>>,
    api_key: Option<&str>,
) -> Result<BackfillReport> {
    backfill_ancestors(
        repo,
        client,
        remote,
        owner,
        repo_name,
        roots,
        api_key,
        BackfillScope::Everything,
    )
    .await
}

/// How far back [`backfill_ancestors`] follows history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BackfillScope {
    /// To the first commit of the repository.
    Everything,
    /// A branch's own commits, down to the `main` commits they start from or
    /// merged. `main`'s history has its own refresh, and a shallow clone
    /// shouldn't download all of it to open a branch.
    Branch,
}

/// [`backfill_parent_ancestor_chain`] over `scope`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn backfill_ancestors(
    repo: &dyn Repository,
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    roots: Vec<Option<Hash>>,
    api_key: Option<&str>,
    scope: BackfillScope,
) -> Result<BackfillReport> {
    let ends_scope = |commit: &Commit| {
        scope == BackfillScope::Branch && commit.branch_name == oak_core::DEFAULT_BRANCH
    };
    const MAX_CHAIN_BACKFILL: usize = 100_000;
    // The server's per-request caps: `hashes` per `commits/info`, and
    // commits per `first_parent` walk.
    const MAX_HASHES_PER_REQUEST: usize = 256;
    const MAX_SPINE_WALK: usize = 200;
    // Batches sent at once in one round.
    const MAX_BATCHES_IN_FLIGHT: usize = 4;

    // The walk goes in rounds, and each round is one wait on the server
    // however many commits it fetches. Every missing commit at the frontier
    // is asked for in batches, all at once, and the first one is instead
    // asked for as a first-parent walk, which brings back a stretch of the
    // main line in one answer. The walk starts short and doubles, so an
    // incremental pull that is only a few commits behind fetches little it
    // already has, and a fresh shallow clone reaches its whole history in a
    // handful of rounds instead of one request per commit.
    let mut seen = std::collections::HashSet::new();
    let mut complete = CompleteHistory::load(repo)?;
    // The first root is the first parent: the main line to walk.
    let mut next_spine: Option<Hash> = roots.first().cloned().flatten();
    let first_root = next_spine.clone();
    let roots: Vec<Hash> = roots.into_iter().flatten().collect();
    let mut frontier = roots.clone();
    let mut report = BackfillReport::default();
    let mut spine_walk = 8usize;
    // A server can refuse the walk (a view of the repo answers only for the
    // hashes asked); then every commit is asked for by hash.
    let mut walk_refused = false;

    loop {
        // Follow everything already stored locally without asking the server.
        let mut wanted: Vec<Hash> = Vec::new();
        while let Some(ancestor_hash) = frontier.pop() {
            if !seen.insert(ancestor_hash.to_string()) {
                continue;
            }
            // A cached commit may itself be the boundary of a shallow clone.
            // Its presence proves this row, not the closure of either parent edge.
            if let Some(commit) = repo.get_commit_header(&ancestor_hash)? {
                if ends_scope(&commit) || complete.contains(repo, &commit)? {
                    continue;
                }
                frontier.extend(
                    [commit.parent_hash, commit.merge_parent_hash]
                        .into_iter()
                        .flatten(),
                );
                continue;
            }
            wanted.push(ancestor_hash);
        }
        if complete.has_gap {
            // It vouched for commits it shouldn't have: start over without it.
            complete = CompleteHistory::default();
            seen.clear();
            frontier.clone_from(&roots);
            continue;
        }
        if wanted.is_empty() {
            break;
        }
        // Bounds what one command downloads, not the history stored here: the
        // next one goes on from where this one stopped.
        if report.linked >= MAX_CHAIN_BACKFILL {
            report.incomplete = true;
            break;
        }

        // Ancestor rows never store trees, so don't ask the server to walk
        // them (servers that predate `metadata_only` ignore the field).
        // The walk follows the main line only while it is missing here. When
        // the first parent is already local (an incremental pull), what's
        // missing is usually a merged branch's tip, whose first parents are
        // local too: a walk from it would bring back commits this repository
        // has, with their file lists, so it is asked for by hash.
        let spine_at = next_spine
            .take()
            .and_then(|next| wanted.iter().position(|hash| *hash == next));
        let walk = spine_at.is_some() && !walk_refused;
        let spine = wanted.remove(spine_at.unwrap_or(0));
        let spine_request = fetch_ancestor_metadata(
            client,
            remote,
            owner,
            repo_name,
            vec![spine.clone()],
            walk.then_some(spine_walk),
            api_key,
        );
        let batch_requests = futures_util::stream::iter(
            wanted
                .chunks(MAX_HASHES_PER_REQUEST)
                .map(|batch| {
                    fetch_ancestor_metadata(
                        client,
                        remote,
                        owner,
                        repo_name,
                        batch.to_vec(),
                        None,
                        api_key,
                    )
                })
                .collect::<Vec<_>>(),
        )
        .buffer_unordered(MAX_BATCHES_IN_FLIGHT)
        .collect::<Vec<_>>();
        let (mut spine_answer, batch_answers) = tokio::join!(spine_request, batch_requests);
        if spine_answer.is_err() && walk {
            walk_refused = true;
            spine_answer = fetch_ancestor_metadata(
                client,
                remote,
                owner,
                repo_name,
                vec![spine.clone()],
                None,
                api_key,
            )
            .await;
        }
        if walk {
            spine_walk = (spine_walk * 4).min(MAX_SPINE_WALK);
        }
        // Where the main line continues: the first parent of the oldest
        // commit returned (answers are newest first). If it's missing, the
        // next round walks from it.
        let spine_answer = spine_answer?;
        next_spine = spine_answer
            .last()
            .and_then(|oldest| oldest.parent_hash.clone())
            .map(Hash);
        let batch_answers = batch_answers.into_iter().collect::<Result<Vec<_>>>()?;

        let mut returned = std::collections::HashSet::new();
        for entry in std::iter::once(spine_answer).chain(batch_answers).flatten() {
            let ancestor_hash = Hash(entry.hash.clone());
            if !returned.insert(entry.hash.clone()) {
                continue;
            }
            // A first-parent walk can run on into commits this repository
            // already has, and another command can have stored this one since
            // it was found missing. Neither says that its parents are here.
            if let Some(stored) = repo.get_commit_header(&ancestor_hash)? {
                if !ends_scope(&stored) {
                    frontier.extend(
                        [stored.parent_hash, stored.merge_parent_hash]
                            .into_iter()
                            .flatten(),
                    );
                }
                continue;
            }
            seen.insert(entry.hash.clone());
            match rehydrate_ancestor(&ancestor_hash, entry)? {
                Some(ancestor_commit) => {
                    let parents = [
                        ancestor_commit.parent_hash.clone(),
                        ancestor_commit.merge_parent_hash.clone(),
                    ];
                    repo.store_commit(&ancestor_commit)?;
                    report.linked += 1;
                    if !ends_scope(&ancestor_commit) {
                        frontier.extend(parents.into_iter().flatten());
                    }
                }
                // Without every field of the hash preimage the row can't be
                // stored faithfully; leave this edge missing rather than
                // corrupt the chain with a placeholder.
                None => report.incomplete = true,
            }
        }
        // A commit asked for and not returned (unknown or hidden) stays
        // missing.
        if std::iter::once(&spine)
            .chain(wanted.iter())
            .any(|hash| !returned.contains(hash.as_str()))
        {
            report.incomplete = true;
        }
    }

    if report.incomplete {
        forget_complete_history(repo);
    } else if scope == BackfillScope::Everything {
        CompleteHistory::record(repo, first_root.as_ref());
    }
    Ok(report)
}

/// The history behind the commit recorded in
/// [`MetadataKey::CompleteHistoryHead`], all of it stored here. Commits are
/// never deleted, so a walk looking for missing ones can stop where it meets
/// this, instead of following the whole history again on every pull. Whoever
/// finds a commit missing calls [`forget_complete_history`], so that the next
/// pull looks everywhere.
#[derive(Default)]
struct CompleteHistory {
    /// Known to be in it; grows as [`Self::contains`] is asked about older
    /// commits.
    seen: std::collections::HashSet<Hash>,
    /// Commits whose parents aren't in `seen` yet, newest first.
    queue: std::collections::BinaryHeap<(chrono::DateTime<chrono::Utc>, Hash)>,
    /// A commit in it turned out to be missing: no answer so far counts.
    has_gap: bool,
}

/// Make the next pull follow the whole history: a commit is missing.
pub(crate) fn forget_complete_history(repo: &dyn Repository) {
    let recorded = repo.get_metadata(MetadataKey::CompleteHistoryHead);
    if recorded.is_ok_and(|head| head.is_some_and(|head| !head.is_empty())) {
        let _ = repo.set_metadata(MetadataKey::CompleteHistoryHead, "");
    }
}

impl CompleteHistory {
    fn load(repo: &dyn Repository) -> Result<Self> {
        let mut history = Self::default();
        let recorded = repo.get_metadata(MetadataKey::CompleteHistoryHead)?;
        if let Some(head) = recorded.filter(|head| !head.is_empty()) {
            history.reach(repo, Hash(head))?;
        }
        Ok(history)
    }

    /// Whether `commit` is in it. A "no" can be wrong when a commit is older
    /// than its parents; the caller then walks further than it had to.
    fn contains(&mut self, repo: &dyn Repository, commit: &Commit) -> Result<bool> {
        while self
            .queue
            .peek()
            .is_some_and(|(at, _)| *at >= commit.timestamp)
        {
            let Some((_, hash)) = self.queue.pop() else {
                break;
            };
            if let Some(links) = repo.get_commit_links(&hash)? {
                for parent in [links.parent_hash, links.merge_parent_hash]
                    .into_iter()
                    .flatten()
                {
                    self.reach(repo, parent)?;
                }
            }
        }
        Ok(self.seen.contains(&commit.hash))
    }

    fn reach(&mut self, repo: &dyn Repository, hash: Hash) -> Result<()> {
        if self.seen.contains(&hash) {
            return Ok(());
        }
        if let Some(commit) = repo.get_commit_header(&hash)? {
            self.queue.push((commit.timestamp, hash.clone()));
            self.seen.insert(hash);
        } else {
            self.has_gap = true;
            forget_complete_history(repo);
        }
        Ok(())
    }

    /// Record that everything behind `head` is stored. Not being able to only
    /// means the next walk is longer.
    fn record(repo: &dyn Repository, head: Option<&Hash>) {
        if let Some(head) = head {
            let _ = repo.set_metadata(MetadataKey::CompleteHistoryHead, head.as_str());
        }
    }
}

/// One `commits/info` round for the ancestor backfill: metadata only for
/// `hashes`, or with `first_parent` a walk of up to that many commits back
/// from the one hash. A server that predates `first_parent` ignores it and
/// answers for the one hash.
async fn fetch_ancestor_metadata(
    client: &reqwest::Client,
    remote: &str,
    owner: &str,
    repo_name: &str,
    hashes: Vec<Hash>,
    first_parent: Option<usize>,
    api_key: Option<&str>,
) -> Result<Vec<CommitInfoEntry>> {
    #[derive(Serialize)]
    struct AncestorInfoReq<'a> {
        hashes: Vec<&'a str>,
        metadata_only: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        first_parent: Option<usize>,
    }
    let url = format!("{remote}/api/{owner}/{repo_name}/commits/info");
    let body = AncestorInfoReq {
        hashes: hashes.iter().map(|hash| hash.as_str()).collect(),
        metadata_only: true,
        first_parent,
    };
    let resp = with_auth(client.post(&url).json(&body), api_key)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let parsed: CommitInfoResp = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    Ok(parsed.commits)
}

/// A backfilled ancestor row from its `commits/info` entry: `None` when the
/// server left out a field of the hash preimage, an error when the fields
/// don't reproduce the hash.
pub(super) fn rehydrate_ancestor(
    ancestor_hash: &Hash,
    entry: CommitInfoEntry,
) -> Result<Option<Commit>> {
    let (Some(manifest_hash), Some(files), Some(author), Some(timestamp)) = (
        entry.manifest_hash,
        entry.files,
        entry.author,
        entry
            .timestamp
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
    ) else {
        return Ok(None);
    };
    // The ancestor's own branch name is required: branch_name is part of
    // the commit hash preimage, and merge-parent edges reach tips of
    // *other* branches. Stamping the parent branch's name here would make
    // every merged feature-branch tip fail verification, so when the server
    // omits the field the gap is left instead of guessed at.
    let Some(branch_name) = entry.branch_name else {
        return Ok(None);
    };
    Commit::rehydrate_verified(
        ancestor_hash,
        branch_name,
        entry.parent_hash.map(Hash),
        entry.merge_parent_hash.map(Hash),
        Hash(manifest_hash),
        author,
        entry.message,
        files.into_iter().map(file_change_from_wire).collect(),
        timestamp,
    )
    .map(Some)
    .map_err(|e| {
        OakError::InvalidHash(format!(
            "remote ancestor commit metadata does not reproduce its hash: {e}"
        ))
    })
}

#[derive(Default)]
pub(super) struct BackfillReport {
    pub(super) linked: usize,
    pub(super) incomplete: bool,
}

fn report_parent_backfill(parent_name: &str, report: &BackfillReport) {
    if report.linked > 0 {
        output::info(&format!(
            "  linked {} ancestor commit(s) of '{parent_name}'",
            report.linked
        ));
    }
    if report.incomplete {
        output::warning(&format!(
            "Parent ancestry for '{parent_name}' is still incomplete: the server didn't send every commit."
        ));
    }
}

/// Whether every blob of `head`'s snapshot is local. The head last verified
/// ([`MetadataKey::MainHydratedHead`]) is answered without reading its
/// snapshot — so a pull whose parent didn't move stays O(1) — and any other
/// head is checked in full once, recording a pass.
pub(super) fn parent_snapshot_is_hydrated(repo: &dyn Repository, head: &Hash) -> Result<bool> {
    if repo.get_metadata(MetadataKey::MainHydratedHead)?.as_deref() == Some(head.as_str()) {
        return Ok(true);
    }
    let Some(commit) = repo.get_commit(head)? else {
        return Ok(false);
    };
    let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? else {
        return Ok(false);
    };
    for entry in &manifest.entries {
        if !repo.has_blob(&entry.blob_hash)? {
            return Ok(false);
        }
    }
    record_hydrated_head(repo, head);
    Ok(true)
}

/// Record that every blob of `head`'s snapshot is local. Best effort: a
/// missing record only costs the next pull a full check.
pub(super) fn record_hydrated_head(repo: &dyn Repository, head: &Hash) {
    let _ = repo.set_metadata(MetadataKey::MainHydratedHead, head.as_str());
}

/// The files of the snapshot `root` that differ from the last snapshot
/// verified hydrated, read from the server's `trees` and local trees. `None`
/// when there is no such snapshot or the diff can't be read locally — the
/// caller then checks every file.
pub(super) fn changed_since_hydrated_head(
    repo: &dyn Repository,
    root: &Hash,
    trees: &[oak_core::Tree],
) -> Result<Option<Vec<ManifestEntry>>> {
    let Some(hydrated) = repo.get_metadata(MetadataKey::MainHydratedHead)? else {
        return Ok(None);
    };
    let Some(commit) = repo.get_commit(&Hash(hydrated))? else {
        return Ok(None);
    };
    let by_hash: std::collections::HashMap<&Hash, &oak_core::Tree> =
        trees.iter().map(|t| (&t.hash, t)).collect();
    let mut fetch = |hash: &Hash| match by_hash.get(hash) {
        Some(tree) => Ok((*tree).clone()),
        None => repo
            .get_tree(hash)?
            .ok_or_else(|| OakError::ManifestNotFound(hash.to_string())),
    };
    Ok(
        oak_core::diff_tree_entries(Some(&commit.manifest_hash), Some(root), &mut fetch)
            .ok()
            .map(|(_, changed)| changed),
    )
}

/// The last head whose snapshot was verified hydrated, and its root tree.
pub(super) fn hydrated_base(repo: &dyn Repository) -> Result<Option<(Hash, Hash)>> {
    let Some(hydrated) = repo.get_metadata(MetadataKey::MainHydratedHead)? else {
        return Ok(None);
    };
    Ok(repo
        .get_commit(&Hash(hydrated))?
        .map(|commit| (commit.hash, commit.manifest_hash)))
}

/// The root of the fetched head and the files of it to look for, or `None`
/// when its directories don't all come from the answer or from the local
/// tree `base`.
pub(super) fn head_snapshot(
    repo: &dyn Repository,
    meta: &RemoteCommitMeta,
    base: Option<&Hash>,
) -> Result<Option<(Hash, Vec<ManifestEntry>)>> {
    let Some(root) = meta.manifest_hash.clone() else {
        return Ok(None);
    };
    let held = match base {
        Some(base) => same_directories(repo, &root, base, &meta.trees)?,
        None => Default::default(),
    };
    if !trees_complete(&root, &meta.trees, &held) {
        return Ok(None);
    }
    let entries = match changed_since_hydrated_head(repo, &root, &meta.trees)? {
        Some(changed) => Some(changed),
        None => entries_from_trees(&root, &meta.trees),
    };
    Ok(entries.map(|entries| (root, entries)))
}

/// The directories of the tree `root` (in `trees`) that are the same, at the
/// same path, in the local tree `base`. Reads only the ones that differ.
pub(super) fn same_directories(
    repo: &dyn Repository,
    root: &Hash,
    base: &Hash,
    trees: &[oak_core::Tree],
) -> Result<std::collections::HashSet<Hash>> {
    let by_hash: std::collections::HashMap<&Hash, &oak_core::Tree> =
        trees.iter().map(|t| (&t.hash, t)).collect();
    let mut same = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    let mut pairs = vec![(root.clone(), base.clone())];
    while let Some((new, old)) = pairs.pop() {
        if new == old {
            same.insert(new);
            continue;
        }
        if !seen.insert((new.clone(), old.clone())) {
            continue;
        }
        let (Some(new), Some(old)) = (by_hash.get(&new), repo.get_tree(&old)?) else {
            continue;
        };
        for entry in &new.entries {
            if entry.kind != oak_core::TreeEntryKind::Tree {
                continue;
            }
            if let Some(old) = old
                .get(&entry.name)
                .filter(|old| old.kind == oak_core::TreeEntryKind::Tree)
            {
                pairs.push((entry.hash.clone(), old.hash.clone()));
            }
        }
    }
    Ok(same)
}

/// Whether `trees` holds the tree `root` and every tree beneath it, other
/// than the ones `held` elsewhere.
pub(super) fn trees_complete(
    root: &Hash,
    trees: &[oak_core::Tree],
    held: &std::collections::HashSet<Hash>,
) -> bool {
    if *root == oak_core::Tree::empty_hash() {
        return true;
    }
    let by_hash: std::collections::HashMap<&Hash, &oak_core::Tree> =
        trees.iter().map(|t| (&t.hash, t)).collect();
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![root];
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) || held.contains(hash) {
            continue;
        }
        let Some(tree) = by_hash.get(hash) else {
            return false;
        };
        stack.extend(
            tree.entries
                .iter()
                .filter(|e| e.kind == oak_core::TreeEntryKind::Tree)
                .map(|e| &e.hash),
        );
    }
    true
}

pub(super) fn local_ancestry_has_missing_edges(
    repo: &dyn Repository,
    roots: impl IntoIterator<Item = Option<Hash>>,
) -> Result<bool> {
    let mut queue: std::collections::VecDeque<Hash> = roots.into_iter().flatten().collect();
    let first_root = queue.front().cloned();
    let mut complete = CompleteHistory::load(repo)?;
    let mut seen = std::collections::HashSet::new();
    while let Some(hash) = queue.pop_front() {
        if !seen.insert(hash.to_string()) {
            continue;
        }
        let Some(commit) = repo.get_commit_header(&hash)? else {
            forget_complete_history(repo);
            return Ok(true);
        };
        if complete.contains(repo, &commit)? {
            continue;
        }
        if let Some(parent) = commit.parent_hash {
            queue.push_back(parent);
        }
        if let Some(merge_parent) = commit.merge_parent_hash {
            queue.push_back(merge_parent);
        }
    }
    if complete.has_gap {
        return Ok(true);
    }
    CompleteHistory::record(repo, first_root.as_ref());
    Ok(false)
}

/// Flatten a commit's tree objects (as shipped by `/commits/info`) into flat
/// manifest entries. Returns `None` when the root or any referenced subtree
/// is missing from `trees` — the caller then falls back to walking the remote
/// `tree` endpoint.
pub(crate) fn entries_from_trees(
    root: &Hash,
    trees: &[oak_core::Tree],
) -> Option<Vec<ManifestEntry>> {
    use std::collections::HashMap;
    if *root == oak_core::Tree::empty_hash() {
        return Some(Vec::new());
    }
    let by_hash: HashMap<&str, &oak_core::Tree> =
        trees.iter().map(|t| (t.hash.as_str(), t)).collect();
    let mut out = Vec::new();
    let mut stack: Vec<(String, &oak_core::Tree)> =
        vec![(String::new(), by_hash.get(root.as_str()).copied()?)];
    while let Some((prefix, tree)) = stack.pop() {
        for e in &tree.entries {
            let path = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            match e.kind {
                oak_core::TreeEntryKind::Tree => {
                    stack.push((path, by_hash.get(e.hash.as_str()).copied()?))
                }
                oak_core::TreeEntryKind::Blob => out.push(ManifestEntry {
                    path,
                    blob_hash: e.hash.clone(),
                    mode: e.mode,
                }),
            }
        }
    }
    Some(out)
}

/// Invariant 1's reconcile pass. Local `main` may only ever point at
/// server-minted commit hashes — but older binaries (and ingestion paths that
/// fell back to tree walks) sometimes synthesized a local `main` commit row
/// for the same snapshot under a different hash. Those duplicates are
/// detected by content: a local `main` commit whose manifest hash equals the
/// canonical head's. Every branch head (and HEAD) still pointing at such a
/// duplicate is repointed to the canonical hash — content-addressed equality
/// makes the swap safe and silent. The duplicate rows are kept: commits are
/// never deleted.
///
/// Returns the names of the branches whose heads were repointed.
pub(crate) fn reconcile_synthetic_main(
    repo: &dyn Repository,
    canonical: &Hash,
) -> Result<Vec<String>> {
    let Some(canon) = repo.get_commit_links(canonical)? else {
        return Ok(Vec::new());
    };
    // Only the heads are looked up: `main` is as long as the history.
    let synthetic = |head: &Hash| -> Result<bool> {
        Ok(head != canonical
            && repo.get_commit_links(head)?.is_some_and(|commit| {
                commit.branch_name == oak_core::DEFAULT_BRANCH
                    && commit.manifest_hash == canon.manifest_hash
            }))
    };
    let mut repointed = Vec::new();
    for br in repo.list_branches()? {
        if let Some(head) = repo.get_branch_head(&br.name)? {
            if synthetic(&head)? {
                repo.set_branch_head(&br.name, canonical)?;
                repointed.push(br.name);
            }
        }
    }
    if let Some(h) = repo.get_head()? {
        if synthetic(&h)? {
            repo.set_head(canonical)?;
        }
    }
    if !repointed.is_empty() {
        output::vlog(&format!(
            "reconciled {} branch head(s) from synthetic main commit(s) onto {}",
            repointed.len(),
            canonical.short()
        ));
    }
    Ok(repointed)
}

/// Record a verified read of the parent's remote head. Only `main` has a
/// persisted observation; it goes through [`crate::remote_head`] so the head
/// is stored with its timestamp.
pub(super) fn record_parent_checked(repo: &dyn Repository, parent_name: &str, head: Option<&Hash>) {
    if parent_name != oak_core::DEFAULT_BRANCH {
        return;
    }
    crate::remote_head::record_verified(repo, head);
    let _ = repo.set_metadata(MetadataKey::MainLastFetchIntegrityError, "");
}

pub(crate) fn record_parent_integrity_failure_if_any(
    repo: &dyn Repository,
    parent_name: &str,
    err: &OakError,
) {
    if parent_name != oak_core::DEFAULT_BRANCH || !is_parent_fetch_integrity_failure(err) {
        return;
    }
    let _ = repo.set_metadata(
        MetadataKey::MainLastFetchIntegrityError,
        &format!("{err}; local main may be stale or unsafe until a verified fetch succeeds"),
    );
}

pub(super) fn is_parent_fetch_integrity_failure(err: &OakError) -> bool {
    if matches!(err, OakError::InvalidHash(_)) {
        return true;
    }
    let message = err.to_string().to_ascii_lowercase();
    message.contains("hash mismatch")
        || message.contains("does not reproduce its hash")
        || message.contains("canonical tree objects")
}

pub(crate) fn parent_fetch_integrity_error(
    repo: &dyn Repository,
    parent_name: &str,
) -> Result<Option<String>> {
    if parent_name != oak_core::DEFAULT_BRANCH {
        return Ok(None);
    }
    Ok(repo
        .get_metadata(MetadataKey::MainLastFetchIntegrityError)?
        .filter(|message| !message.trim().is_empty()))
}

pub(super) fn ensure_branch_row(repo: &dyn Repository, name: &str) -> Result<()> {
    if repo.get_branch(name)?.is_none() {
        let branch = oak_core::Branch::new(name.to_string(), None, None);
        repo.store_branch(&branch)?;
    }
    Ok(())
}
