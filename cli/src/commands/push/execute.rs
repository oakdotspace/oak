//! Core push execution: metadata pushes, inherited head publication, and full endpoint push flow.

use std::path::Path;
use std::sync::Arc;

use oak_core::protocol::{
    BlobCheckRequest, BlobCheckResponse, BlobData, ChunkRefData as ChunkRef, CommitData,
    PushRequest, PushResponse, TreeData,
};
use oak_core::{Hash, OakError, Repository, Result, SqliteRepository};

use super::blobs::{admit_outgoing_blob, is_deferred, map_outgoing_blobs};
use super::planning::{
    collect_planned_objects, collect_planned_objects_with_known, fetch_push_boundaries,
    plan_ordinary_branch_commits, plan_outgoing_commits, plan_target_with_remote_proofs,
    push_needs_main_bootstrap, push_target_diverged, server_known_objects, ObservedPushBoundaries,
    PlannedObjects, PushBoundaries, ServerKnownObjects,
};
use super::preload::{
    preload_blobs_headless, publish_phase_one_ordinary_bootstrap, refuse_oversized_bootstrap,
    upload_outgoing_chunks,
};
use super::publication::{
    annotate_publication_error, create_remote_repo, fetch_remote_branch_head, publication_reason,
    publication_reconciliation_context, push_info, push_success, quiet_stdout,
    record_publication_receipt, refuse_missing_linked_repo, refuse_renamed_branch,
    self_heal_diverged_push, validate_successful_publication_ack, EndpointPushOutcome,
    PushMergeIntent, RelayedMerge,
};
use super::transport::{
    outgoing_boundary_parents, outgoing_operation_is_self_contained, publication_max_blobs,
    push_operation_totals, select_push_transport_for_plan, server_push_capability,
    validate_blob_check_missing, FirstPublicationState, PushTransport, ServerPushCapability,
    BLOB_CHECK_PAGE_HASHES, BOOTSTRAP_BATCH_SIZE, MAIN_BOOTSTRAP_PRELOAD_EXCLUSION,
    STAGED_CLIENT_BLOB_BATCH_BYTES,
};
use super::wire::{
    admit_commit_file_changes, admit_outgoing_wire_objects, branch_to_push_data, commit_to_wire,
    forgotten_refusal, push_wire_body, refusal, refusal_from, refused_by_status, WireBody,
    JSON_CONTENT_TYPE,
};
use crate::http::with_auth;
use crate::output;
use crate::transfer::{self, ChunkBusyRetryState, ChunkUploader, TransferSession};

pub(super) fn acknowledge_published_description(
    repo: &dyn Repository,
    name: &str,
    description: Option<&str>,
    generation: Option<i64>,
) {
    if let Err(error) = repo.acknowledge_branch_description(name, description, generation) {
        output::warning(&format!("Description published, but local synchronization tracking could not be saved: {error}. A later pull may retain the local description until it matches the remote."));
    }
}

/// Send a branch-metadata-only push — no commits, no blobs, no trees,
/// just the `BranchPushData` payload so the server upserts the branch
/// row with the current description / parent / status. Used by
/// `oak desc`, where we want
/// the new description to land on the server immediately rather than
/// waiting for the next push with real commits — a commit-less
/// `oak push` returns "Already up to date" before sending the branch
/// row, so a desc-only change would otherwise never sync.
///
/// Returns `Ok(())` when the server accepts the update. The caller is
/// responsible for translating network / auth failures into a friendly
/// "saved locally, retry with `oak push`" message — we want the local
/// description change to be durable even if this round-trip fails.
pub async fn push_branch_metadata(
    repo: &dyn Repository,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch_name: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let description_generation = repo.description_publication_generation()?;
    let branch = repo
        .get_branch(branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.to_string()))?;

    let push_req = PushRequest {
        expected_head: None,
        expected_branch_head: None,
        force: false,
        branch: Some(branch_to_push_data(repo, &branch)?),
        commits: Vec::new(),
        blobs: Vec::new(),
        trees: Vec::new(),
        hash_format: oak_core::HashFormat::from_metadata(
            repo.get_metadata(oak_core::MetadataKey::HashFormat)
                .ok()
                .flatten()
                .as_deref(),
        )
        .ok()
        .filter(|f| f.is_v2())
        .map(|f| f.as_str().to_string()),
    };

    let client = crate::http::api_client();
    let (reconciliation_commands, reconciliation_note) =
        publication_reconciliation_context(repo, remote, Some(branch_name))?;
    let body = serde_json::to_vec(&push_req).map_err(|_| {
        OakError::InvalidArgument(
            "could not encode branch metadata publication; no remote state was mutated".to_string(),
        )
    })?;
    let request = with_auth(
        client
            .post(format!("{remote}/api/{owner}/{repo_name}/push"))
            .header(reqwest::header::CONTENT_TYPE, "application/json"),
        api_key,
    );
    let resp = crate::http::send_publication_request(
        request,
        body,
        "branch metadata publication",
        &reconciliation_commands,
    )
    .await
    .map_err(|error| annotate_publication_error(error, reconciliation_note))?;

    if !resp.status().is_success() {
        let status = resp.status();
        if crate::http::publication_status_is_unconfirmed(status) {
            return Err(crate::http::publication_unconfirmed(
                "branch metadata publication",
                publication_reason(
                    format!("the server returned HTTP {status}"),
                    reconciliation_note,
                ),
                reconciliation_commands,
            ));
        }
        return Err(refusal(
            resp,
            &format!("{owner}/{repo_name}"),
            std::iter::empty(),
            "Branch metadata publication",
        )
        .await);
    }
    // The push endpoint signals rejection as HTTP 200 + `success: false`
    // (e.g. the conflict check), so an OK status alone doesn't mean the
    // branch row landed.
    let receipt = crate::http::bounded_publication_body(resp)
        .await
        .map_err(|reason| {
            crate::http::publication_unconfirmed(
                "branch metadata publication",
                publication_reason(reason.to_string(), reconciliation_note),
                reconciliation_commands.clone(),
            )
        })?;
    let body: PushResponse = serde_json::from_slice(&receipt).map_err(|_| {
        crate::http::publication_unconfirmed(
            "branch metadata publication",
            publication_reason(
                "the successful response did not contain a valid receipt",
                reconciliation_note,
            ),
            reconciliation_commands.clone(),
        )
    })?;
    validate_successful_publication_ack(
        &body,
        None,
        "branch metadata publication",
        &reconciliation_commands,
    )
    .map_err(|error| annotate_publication_error(error, reconciliation_note))?;
    if !body.success {
        return Err(OakError::Server(
            "Branch metadata publication was explicitly rejected; the remote message was omitted because it may contain secrets"
                .to_string(),
        ));
    }
    if let Some(branch) = &push_req.branch {
        acknowledge_published_description(
            repo,
            &branch.name,
            branch.description.as_deref(),
            description_generation,
        );
    }
    Ok(())
}

/// Ask what `remote` supports now, for a [`publish_inherited_branch_head`]
/// soon to follow.
pub(crate) fn ask_capabilities_ahead(repo: &dyn Repository, remote: &str) {
    let api_key = crate::commands::credentials::effective_token_for_repository(remote, repo);
    crate::http::ahead::start(with_auth(
        crate::http::api_client().get(format!("{remote}/api/capabilities")),
        api_key.as_deref(),
    ));
}

/// Set a new branch's head to its already-published parent snapshot. This is
/// separate from object ingestion: commit identity includes its original branch.
#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_inherited_branch_head(
    repo: &dyn Repository,
    client: &reqwest::Client,
    remote: &str,
    endpoint: &str,
    name: &str,
    target: &Hash,
    expected_head: Option<&Hash>,
    api_key: Option<&str>,
) -> Result<()> {
    let description_generation = repo.description_publication_generation()?;
    let branch = repo
        .get_branch(name)?
        .ok_or_else(|| OakError::BranchNotFound(name.to_string()))?;
    if branch.status == oak_core::BranchStatus::Closed {
        return Err(OakError::BranchClosed(name.to_string()));
    }
    let parent = branch.parent_branch.as_deref().ok_or_else(|| {
        OakError::InvalidArgument(
            "publishing an inherited head requires a parent branch; no head publication was sent"
                .to_string(),
        )
    })?;
    let request = with_auth(client.get(format!("{remote}/api/capabilities")), api_key)
        .timeout(std::time::Duration::from_secs(10));
    let response = crate::http::ahead::send(request)
        .await
        .map_err(|error| OakError::Http(error.without_url().to_string()))?;
    if !response.status().is_success() {
        return Err(OakError::InvalidArgument(format!(
            "initial branch-head publication capability is unavailable (HTTP {}); no head publication was sent. Metadata may already be synchronized; inspect the branch before retrying",
            response.status(),
        )));
    }
    let bytes = crate::http::bounded_publication_body(response)
        .await
        .map_err(|_| {
            OakError::InvalidArgument(
                "invalid branch-head capability response; no head publication was sent".to_string(),
            )
        })?;
    let capability: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
        OakError::InvalidArgument(
            "invalid branch-head capability response; no head publication was sent".to_string(),
        )
    })?;
    if !capability.is_object() || capability["branch_seed_protocol"] != "parent_head_cas_v1" {
        return Err(OakError::InvalidArgument(
            "server does not advertise branch_seed_protocol=parent_head_cas_v1; the inherited branch head is not published. Metadata may already be synchronized. Retry `oak push --json` after server support is available, or publish an actual work checkpoint".to_string(),
        ));
    }
    // A first head older than the parent's (the branch started from a local
    // `main` that has since moved) needs the server to accept a head on the
    // parent's first-parent line; older servers refuse it either way.
    let behind_parent = expected_head.is_none()
        && repo
            .get_branch_head(parent)?
            .is_some_and(|parent_head| &parent_head != target);
    if behind_parent && capability["branch_seed_behind_parent"] != "behind_parent_v1" {
        return Err(OakError::InvalidArgument(
            "this branch starts at an older commit than its parent's head, and the server can't publish that (no branch_seed_behind_parent=behind_parent_v1); no head publication was sent. Start the task again from main's head with `oak start`".to_string(),
        ));
    }
    let mut request_body = serde_json::json!({
        "name": name, "description": branch.description, "parent_branch": parent,
        "initial_head": target.as_str(), "expected_head": expected_head.map(Hash::as_str),
    });
    if behind_parent {
        request_body["initial_head_behind_parent"] = serde_json::Value::Bool(true);
    }
    let body = serde_json::to_vec(&request_body)?;
    let (reconciliation, note) = publication_reconciliation_context(repo, remote, Some(name))?;
    let request = with_auth(
        client
            .post(format!("{remote}/api/{endpoint}/branches"))
            .header(reqwest::header::CONTENT_TYPE, "application/json"),
        api_key,
    );
    let response = crate::http::send_publication_request(
        request,
        body,
        "initial branch-head publication",
        &reconciliation,
    )
    .await
    .map_err(|error| annotate_publication_error(error, note))?;
    let status = response.status();
    if !status.is_success() {
        if crate::http::publication_status_is_unconfirmed(status) {
            return Err(crate::http::publication_unconfirmed(
                "initial branch-head publication",
                format!("server returned HTTP {status}"),
                reconciliation,
            ));
        }
        return Err(OakError::InvalidArgument(format!(
            "initial branch-head publication was refused (HTTP {status}); inspect the branch and synchronize its parent before retrying. A moved/closed target is never overwritten; an absent or inaccessible endpoint is not proof of server support",
        )));
    }
    let bytes = crate::http::bounded_publication_body(response)
        .await
        .map_err(|reason| {
            crate::http::publication_unconfirmed(
                "initial branch-head publication",
                reason.to_string(),
                reconciliation.clone(),
            )
        })?;
    let receipt: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
        crate::http::publication_unconfirmed(
            "initial branch-head publication",
            "invalid success receipt",
            reconciliation.clone(),
        )
    })?;
    if receipt["name"] != name
        || receipt["head"] != target.as_str()
        || receipt["parent_branch"] != parent
        || receipt["status"] != "open"
        || receipt.get("description") != Some(&serde_json::to_value(&branch.description)?)
    {
        return Err(crate::http::publication_unconfirmed("initial branch-head publication", "success receipt did not match the exact requested open branch, parent, head and description", reconciliation));
    }
    acknowledge_published_description(
        repo,
        name,
        branch.description.as_deref(),
        description_generation,
    );
    Ok(())
}

pub(super) struct PreplannedObjects {
    pub(super) trees: Vec<TreeData>,
    pub(super) blobs: Vec<BlobData>,
    pub(super) chunks: Vec<PreparedChunk>,
}

pub(super) enum PreparedChunk {
    /// A small blob travelling as its own single chunk; its bytes are
    /// resident (it was loaded to be sent inline).
    Buffered(ChunkRef, Vec<u8>),
    /// A content-defined blob held in the local store. Its chunks are cut
    /// from there, one negotiation page at a time, while they upload.
    Blob { hash: Hash, size: u64 },
}

pub(super) struct PreplannedBatch {
    pub(super) expected_head: Option<Hash>,
    pub(super) commits: Vec<oak_core::Commit>,
    pub(super) objects: Option<PreplannedObjects>,
    /// The operation's content-transfer session: every batch of one push
    /// shares its upload slots, observed counts and progress.
    pub(super) transfer: Arc<TransferSession>,
}

/// Async push implementation that works with both repo and space endpoints.
/// `endpoint_path` is e.g. "repos/my-repo".
///
/// `preplanned_batch` is one already-admitted, topologically ordered slice of
/// a larger bootstrap operation plus the exact remote head it was planned to
/// extend. Normal pushes pass `None` and construct their outgoing plan after
/// remote-head discovery.
///
/// `repo_path_for_web` is `Some("owner/repo")` only for repo-shaped web UI
/// routes. Non-repo API endpoints should pass `None` so the CLI does not
/// pretend every push endpoint maps to `/<owner>/<repo>/branches/<branch>`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn push_async_with_endpoint(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    endpoint_path: &str,
    branch_name: Option<&str>,
    force: bool,
    api_key: Option<&str>,
    preplanned_batch: Option<PreplannedBatch>,
    repo_path_for_web: Option<&str>,
    emit_result: bool,
) -> Result<()> {
    push_async_with_endpoint_outcome(
        repo,
        work_tree,
        remote,
        endpoint_path,
        branch_name,
        force,
        api_key,
        preplanned_batch,
        repo_path_for_web,
        emit_result,
        None,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn push_async_with_endpoint_outcome(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    endpoint_path: &str,
    branch_name: Option<&str>,
    force: bool,
    api_key: Option<&str>,
    mut preplanned_batch: Option<PreplannedBatch>,
    repo_path_for_web: Option<&str>,
    emit_result: bool,
    merge: Option<&PushMergeIntent>,
) -> Result<EndpointPushOutcome> {
    let client = crate::http::api_client();
    // One content-transfer session per push operation: the top-level call
    // creates it, every preplanned batch of the operation shares it.
    let owns_transfer_session = preplanned_batch.is_none();
    let transfer_session = preplanned_batch
        .as_ref()
        .map(|batch| batch.transfer.clone())
        .unwrap_or_else(TransferSession::new);
    // The human summary of what was transferred, printed by the top-level
    // call just before its result line.
    let announce_transfer = || {
        if owns_transfer_session && transfer_session.counts().chunks_required > 0 {
            push_success(&transfer_session.summary());
        }
        match transfer_session.counts().encrypted_files {
            0 => {}
            1 => push_success("1 file encrypted"),
            n => push_success(&format!("{n} files encrypted")),
        }
    };
    let finish = |published: bool, head: Option<Hash>| {
        if owns_transfer_session {
            transfer_session.finish_progress();
        }
        EndpointPushOutcome {
            published,
            current_branch_pushed_head: head,
            transfer: transfer_session.counts(),
            repo_created: false,
            merge_reply: None,
        }
    };

    // Get remote head — and, for a branch-scoped push, the branch head in
    // the same network window.
    // (Progress narration in this flow goes through push_info/push_success:
    // piped consumers get a single result line at the end instead.) The two GETs are independent reads and each
    // costs a full server round trip (~100-250ms against oak.space), so
    // sequencing them doubled the fixed latency of every push. A 404 from
    // the branch GET (repo or branch not on the server yet) means "no
    // remote head", same as before.
    // Tracks whether we auto-created the repo on this push. Used after
    // the push succeeds to prompt for a merge — a fresh repo with only a
    // feature-branch push looks empty in the web UI until `main` has a
    // commit, which reads like the push silently failed.
    let mut created_repo = false;
    let ObservedPushBoundaries {
        repo_needs_creation,
        boundaries: PushBoundaries {
            repo_head,
            remote_head,
        },
        encrypted_paths,
    } = fetch_push_boundaries(&client, remote, endpoint_path, branch_name, api_key).await?;
    if repo_needs_creation {
        refuse_missing_linked_repo(repo, remote, endpoint_path, api_key)?;
    }
    if remote_head.is_none() && !repo_needs_creation {
        if let Some(name) = branch_name.filter(|name| *name != oak_core::DEFAULT_BRANCH) {
            refuse_renamed_branch(repo, &client, remote, endpoint_path, name, api_key).await?;
        }
    }
    if let Some(target) =
        crate::commands::access::RepoTarget::for_endpoint(remote, endpoint_path, api_key)
    {
        crate::crypt_state::refresh(
            repo,
            &target,
            encrypted_paths.as_deref(),
            crate::crypt_state::WhenLocked::Skip,
        )
        .await?;
    }
    let mut repo_needs_creation = repo_needs_creation;
    if let Some(batch) = &preplanned_batch {
        if remote_head != batch.expected_head {
            return Err(OakError::RemoteCommitsNotInLocalHistory);
        }
    }

    // Before a potentially batched bootstrap publishes batch one, admit the
    // complete operation suffix (all main batches plus the target branch).
    // This is remote-boundary-specific, not a scan of unrelated local history.
    let mut planned_bootstrap_commits: Option<Vec<oak_core::Commit>> = None;
    let mut planned_bootstrap_start: Option<Option<Hash>> = None;
    let mut planned_bootstrap_objects: Option<PlannedObjects> = None;
    let mut planned_target_commits: Option<Vec<oak_core::Commit>> = None;
    if repo_head.is_none() {
        if let Some(name) = branch_name {
            if push_needs_main_bootstrap(repo, name)? {
                let server_main =
                    fetch_remote_branch_head(&client, remote, endpoint_path, "main", api_key)
                        .await?;
                // Every local `main` commit goes up when the server's is
                // empty. Past the one-operation commit cap that is refused at
                // admission anyway, so say so before planning (which walks
                // every commit and tree) rather than after.
                if server_main.is_none() {
                    refuse_oversized_bootstrap(repo.count_commits_for_branch("main")?)?;
                }
                let required_main = (!force).then_some(server_main.as_ref()).flatten();
                let main_external: std::collections::HashSet<String> =
                    server_main.iter().map(ToString::to_string).collect();
                let main_commits = plan_outgoing_commits(
                    repo,
                    "main",
                    repo.get_branch_head("main")?.as_ref(),
                    required_main,
                    &main_external,
                )?;

                // Direction is intentionally asymmetric: main may close only
                // over its proven server boundary. The target may additionally
                // depend on the just-admitted main plan.
                let mut target_external: std::collections::HashSet<String> = [
                    repo_head.as_ref(),
                    remote_head.as_ref(),
                    server_main.as_ref(),
                ]
                .into_iter()
                .flatten()
                .map(ToString::to_string)
                .collect();
                target_external.extend(main_commits.iter().map(|commit| commit.hash.to_string()));
                let required_branch = (!force).then_some(remote_head.as_ref()).flatten();
                let branch_commits = plan_target_with_remote_proofs(
                    repo,
                    &client,
                    remote,
                    endpoint_path,
                    api_key,
                    name,
                    repo.get_branch_head(name)?.as_ref(),
                    required_branch,
                    target_external,
                )
                .await?;
                let operation_commits: Vec<&oak_core::Commit> =
                    main_commits.iter().chain(&branch_commits).collect();
                // Before `main`'s first batch goes up, not only before its own.
                crate::crypt_state::refuse_plain_commits(repo, operation_commits.iter().copied())?;
                let objects = collect_planned_objects(repo, &operation_commits)?;
                if !objects.missing_blobs.is_empty() {
                    let mut hashes: Vec<String> = objects
                        .missing_blobs
                        .iter()
                        .map(|hash| hash.to_string())
                        .collect();
                    hashes.sort();
                    return Err(OakError::InvalidArgument(format!(
                        "push admission phase is missing local blob(s) {} in the whole bootstrap operation; restore them before retrying. No remote state was mutated",
                        hashes.join(", ")
                    )));
                }
                // This combined plan proves closure only. Staged aggregate
                // caps are applied later to the exact session that uses
                // staged-v1; legacy ordinary pushes retain their deployed
                // compatibility envelope.
                // The combined descriptor plan above is admission-only. Do
                // not claim target-only immutable objects into main's staged
                // session: every session owns exactly the closure it will
                // finalize, while the target slice is re-read lazily later.
                drop(objects);
                let main_refs: Vec<&oak_core::Commit> = main_commits.iter().collect();
                let main_objects = collect_planned_objects(repo, &main_refs)?;
                planned_bootstrap_commits = Some(main_commits);
                planned_bootstrap_start = Some(server_main);
                planned_bootstrap_objects = Some(main_objects);
                planned_target_commits = Some(branch_commits);
            }
        }
    }

    // Bootstrap pass: when the server's repo is brand-new (empty `main`)
    // and the user is on a personal branch parented onto `main` whose
    // local main has imported commits, push those imported commits first
    // with `branch_name = "main"` on the wire. This is what makes
    // `oak clone <git-url>` + `oak push` and `oak init` (with git import)
    // + `oak push` actually transfer the imported history — without it
    // push would walk only the personal branch's own commits (zero right
    // after import) and report "already up to date" while abandoning the
    // imported history on the client.
    //
    // The server's bootstrap exception for pushes to main requires
    // `req.branch.name == "main"`
    // AND at least one commit with `branch_name == "main"`. Both hold
    // for the recursive call because `convert_history` writes imported
    // commits with `branch_name = "main"` and the recursive call sets
    // branch_data from the local `main` row.
    let mut bootstrapped_main = false;
    if repo_head.is_none() {
        if let Some(name) = branch_name {
            if name != "main" {
                let on_main_child = repo
                    .get_branch(name)?
                    .and_then(|b| b.parent_branch)
                    .is_some_and(|p| p == "main");
                let local_main_has_commits = repo.get_branch_head("main")?.is_some();
                if on_main_child && local_main_has_commits {
                    let main_commits = planned_bootstrap_commits.take().ok_or_else(|| {
                        OakError::InvalidArgument(
                            "push admission phase did not produce a bootstrap plan; no remote state was mutated"
                                .to_string(),
                        )
                    })?;
                    let total_main_commits = main_commits.len();
                    push_info(&format!(
                        "Bootstrapping `main` from imported history ({total_main_commits} commits, admitted as one operation)..."
                    ));

                    let pb = indicatif::ProgressBar::new(total_main_commits as u64);
                    pb.set_style(
                        indicatif::ProgressStyle::default_bar()
                            .template(
                                "  Bootstrap [{bar:30.magenta/dim}] {pos}/{len} commits ({elapsed_precise})",
                            )
                            .unwrap()
                            .progress_chars("━╸─"),
                    );

                    // Execute immutable slices from the one whole-operation
                    // plan. No batch re-sorts or re-walks the remaining
                    // history, so later corruption cannot hide behind batch 1.
                    let mut expected_head = planned_bootstrap_start.take().ok_or_else(|| {
                        OakError::InvalidArgument(
                            "push admission phase did not preserve the bootstrap boundary; no remote state was mutated"
                            .to_string(),
                        )
                    })?;
                    let objects = planned_bootstrap_objects.take().ok_or_else(|| {
                        OakError::InvalidArgument(
                            "push admission phase did not preserve the bootstrap object plan; no remote state was mutated"
                                .to_string(),
                        )
                    })?;
                    let main_refs: Vec<&oak_core::Commit> = main_commits.iter().collect();
                    let main_branch = repo
                        .get_branch("main")?
                        .ok_or_else(|| OakError::BranchNotFound("main".to_string()))?;
                    let phase_one_bootstrap = repo_head.is_none()
                        && expected_head.is_none()
                        && outgoing_operation_is_self_contained(&main_commits);
                    let decision = select_push_transport_for_plan(
                        &client,
                        remote,
                        endpoint_path,
                        api_key,
                        push_operation_totals(
                            &main_refs,
                            &objects,
                            &[branch_to_push_data(repo, &main_branch)?],
                            crate::http::push_body_is_framed(remote, endpoint_path),
                        ),
                        &objects,
                        FirstPublicationState {
                            pack_order: None,
                            repo_needs_creation,
                            phase_one_ordinary_allowed: phase_one_bootstrap,
                            // `main` is bootstrapped only into a repository
                            // without one: never as a preload-then-publish.
                            blob_preload_excluded: Some(MAIN_BOOTSTRAP_PRELOAD_EXCLUSION),
                        },
                    )
                    .await?;
                    let transport = decision.transport;
                    if matches!(
                        transport,
                        PushTransport::StagedRequiredUnavailable
                            | PushTransport::OrdinaryBlobPreload
                    ) {
                        return Err(decision.unavailable_error());
                    }
                    if transport == PushTransport::PhaseOneOrdinaryBootstrap {
                        publish_phase_one_ordinary_bootstrap(
                            repo,
                            work_tree,
                            remote,
                            endpoint_path,
                            "main",
                            force,
                            api_key,
                            expected_head,
                            repo_needs_creation,
                            main_commits,
                            objects,
                            Some(&pb),
                            &transfer_session,
                        )
                        .await?;
                    } else {
                        for batch in main_commits.chunks(BOOTSTRAP_BATCH_SIZE) {
                            let batch = batch.to_vec();
                            let batch_len = batch.len();
                            let next_head = batch.last().map(|commit| commit.hash.clone());
                            Box::pin(push_async_with_endpoint(
                                repo,
                                work_tree,
                                remote,
                                endpoint_path,
                                Some("main"),
                                force,
                                api_key,
                                Some(PreplannedBatch {
                                    expected_head: expected_head.clone(),
                                    commits: batch,
                                    objects: None,
                                    transfer: transfer_session.clone(),
                                }),
                                repo_path_for_web,
                                emit_result,
                            ))
                            .await?;
                            pb.inc(batch_len as u64);
                            expected_head = next_head;
                        }
                    }
                    pb.finish_and_clear();
                    push_success(&format!(
                        "Bootstrapped `main` with {total_main_commits} commits"
                    ));
                    bootstrapped_main = true;
                    // The recursive main push created the missing repo after
                    // admitting its first exact batch.
                    repo_needs_creation = false;
                }
            }
        }
    }

    // An empty task follows its parent without inventing a branch-owned
    // checkpoint. Publish that inherited transition through an explicit CAS,
    // before the outgoing-commit planner (there are no own commits to send).
    if preplanned_batch.is_none() && !force && !repo_needs_creation {
        if let Some(name) = branch_name.filter(|name| *name != oak_core::DEFAULT_BRANCH) {
            if repo.get_commits_for_branch(name)?.is_empty() {
                if let (Some(branch), Some(target)) =
                    (repo.get_branch(name)?, repo.get_branch_head(name)?)
                {
                    if let Some(parent) = branch.parent_branch.as_deref() {
                        if repo.get_branch_head(parent)?.as_ref() == Some(&target)
                            && remote_head.as_ref() != Some(&target)
                        {
                            publish_inherited_branch_head(
                                repo,
                                &client,
                                remote,
                                endpoint_path,
                                name,
                                &target,
                                remote_head.as_ref(),
                                api_key,
                            )
                            .await?;
                            return Ok(finish(true, Some(target)));
                        }
                    }
                }
            }
        }
    }

    // Check for divergent history. The server's branch head not being in
    // local history is most often NOT real divergence: the branch's
    // server-side seed moved because `main` advanced under it (no real
    // remote work). That case self-heals here — re-parent onto the moved
    // seed and continue the push in this same invocation (Invariant 3).
    // Only real foreign commits on the remote branch abort, with `oak pull`
    // (which now converges) as the single instruction.
    if !force {
        if let Some(ref rh) = remote_head {
            // For a branch push, divergence means the branch doesn't EXTEND
            // the server's head — ancestry, not mere presence. A full clone
            // holds every server commit (including the moved seed), so
            // `has_commit` alone would wave the push through to a guaranteed
            // server-side rejection. The repo-scoped fallback keeps the
            // legacy presence check.
            let diverged = push_target_diverged(repo, branch_name, rh)?;
            if diverged {
                self_heal_diverged_push(
                    repo,
                    work_tree,
                    remote,
                    endpoint_path,
                    branch_name,
                    api_key,
                )
                .await?;
            }
        }
    } else {
        output::warning("Force push: overwriting remote history");
    }

    // Build (or consume) the exact topological operation slice. Imported
    // timestamps are provenance, never execution order.
    let preplanned_control = preplanned_batch
        .as_ref()
        .map(|batch| batch.expected_head.clone());
    let preplanned_objects = preplanned_batch
        .as_mut()
        .and_then(|batch| batch.objects.take());
    let had_preplanned_payload = preplanned_objects.is_some();
    let has_preplanned_objects = preplanned_objects
        .as_ref()
        .is_some_and(|objects| !objects.trees.is_empty() || !objects.blobs.is_empty());
    let commits = if let Some(batch) = preplanned_batch {
        batch.commits
    } else if let Some(commits) = planned_target_commits.take() {
        commits
    } else if let Some(name) = branch_name {
        let bootstrap_head = bootstrapped_main
            .then(|| repo.get_branch_head("main"))
            .transpose()?
            .flatten();
        plan_ordinary_branch_commits(
            repo,
            &client,
            remote,
            endpoint_path,
            api_key,
            name,
            PushBoundaries {
                repo_head: repo_head.clone(),
                remote_head: remote_head.clone(),
            },
            bootstrap_head.as_ref(),
            force,
        )
        .await?
    } else {
        // Fallback: get all commits
        repo.get_all_commits()?
    };

    if branch_name.is_none() {
        for commit in &commits {
            admit_commit_file_changes(repo, commit)?;
        }
    }
    crate::crypt_state::refuse_plain_commits(repo, commits.iter())?;
    if owns_transfer_session {
        transfer_session
            .record_encrypted(crate::crypt_state::encrypted_files(repo, &commits) as u64);
    }

    // Any outgoing branch can exceed one safe publication envelope. Admit
    // its exact suffix once, then use an isolated staged session rather than
    // exposing a partial feature/main head or relying on timestamp slices.
    // Besides the heads the server reported, every parent of the outgoing
    // suffix that is not itself outgoing is a commit the server holds (the
    // suffix stops exactly there). That is usually the `main` commit the
    // branch started from: unlike the server's current `main` head, which
    // moves on with every merge and is rarely stored locally, it always is.
    let boundary_parents = outgoing_boundary_parents(&commits);
    let server_heads: Vec<&Hash> = [remote_head.as_ref(), repo_head.as_ref()]
        .into_iter()
        .flatten()
        .chain(boundary_parents.iter())
        .collect();
    let mut blob_preload_performed = false;
    let mut plan_admitted: std::collections::HashSet<Hash> = std::collections::HashSet::new();
    let server_known = if branch_name.is_some() && !commits.is_empty() {
        server_known_objects(
            repo,
            commits.iter().map(|commit| &commit.manifest_hash),
            &server_heads,
        )?
    } else {
        ServerKnownObjects::default()
    };
    if preplanned_control.is_none() && !commits.is_empty() {
        if let Some(name) = branch_name {
            let refs: Vec<&oak_core::Commit> = commits.iter().collect();
            let objects = collect_planned_objects_with_known(repo, &refs, Some(&server_known))?;
            // The planner streamed and hashed every blob the server is not
            // known to hold; collection below need not read them again.
            plan_admitted.extend(
                objects
                    .blobs
                    .iter()
                    .filter(|blob| !objects.server_has_blobs.contains(&blob.hash))
                    .map(|blob| blob.hash.clone()),
            );
            let branch = repo
                .get_branch(name)?
                .ok_or_else(|| OakError::BranchNotFound(name.to_string()))?;
            let totals = push_operation_totals(
                &refs,
                &objects,
                &[branch_to_push_data(repo, &branch)?],
                crate::http::push_body_is_framed(remote, endpoint_path),
            );
            let phase_one_bootstrap = repo_head.is_none()
                && remote_head.is_none()
                && outgoing_operation_is_self_contained(&commits);
            let decision = select_push_transport_for_plan(
                &client,
                remote,
                endpoint_path,
                api_key,
                totals,
                &objects,
                FirstPublicationState {
                    pack_order: commits.last().map(|tip| (repo, tip)),
                    repo_needs_creation,
                    phase_one_ordinary_allowed: phase_one_bootstrap,
                    blob_preload_excluded: None,
                },
            )
            .await?;
            let transport = decision.transport;
            if transport == PushTransport::StagedRequiredUnavailable {
                return Err(decision.unavailable_error());
            }
            if transport == PushTransport::OrdinaryBlobPreload {
                // Only immutable blobs leave this machine here. The commits,
                // trees, branch row and head still travel in the one ordinary
                // publication below, with its unchanged admission, CAS and
                // receipt handling.
                preload_blobs_headless(
                    &client,
                    repo,
                    remote,
                    endpoint_path,
                    api_key,
                    repo_head.clone(),
                    decision.preload_batches,
                    Vec::new(),
                    false,
                    false,
                    &transfer_session,
                )
                .await?;
                blob_preload_performed = true;
            }
            if transport == PushTransport::PhaseOneOrdinaryBootstrap {
                let target = commits.last().map(|commit| commit.hash.clone());
                publish_phase_one_ordinary_bootstrap(
                    repo,
                    work_tree,
                    remote,
                    endpoint_path,
                    name,
                    force,
                    api_key,
                    remote_head.clone(),
                    repo_needs_creation,
                    commits,
                    objects,
                    None,
                    &transfer_session,
                )
                .await?;
                if emit_result {
                    announce_transfer();
                    if quiet_stdout() {
                        output::print_line(&format!("Pushed to {remote}"));
                    } else if let Some(repo_path) = repo_path_for_web {
                        output::success(&format!(
                            "Push complete: {}",
                            crate::commands::branch_web_url(remote, repo_path, name)
                        ));
                    } else {
                        output::success("Push complete");
                    }
                }
                return Ok(finish(true, target));
            }
        }
    }

    if commits.is_empty() && !has_preplanned_objects && preplanned_control.is_none() {
        if let Some(name) = branch_name {
            if let Some(target) = repo.get_branch_head(name)? {
                if remote_head.as_ref() != Some(&target) {
                    if remote_head.is_some() {
                        return Err(OakError::InvalidArgument(
                            "the branch has a different published head; inspect and pull before publishing".to_string(),
                        ));
                    }
                    // Started from another branch rather than from `main`
                    // (`main` was empty), with no commit of its own: the
                    // server takes a first head only from the parent, so the
                    // branch goes up with its first commit.
                    if !repo.get_commits_for_branch(name)?.is_empty() {
                        if emit_result {
                            output::info(&format!(
                                "Nothing to push yet: '{name}' has no commits of its own"
                            ));
                        }
                        return Ok(finish(false, None));
                    }
                    publish_inherited_branch_head(
                        repo,
                        &client,
                        remote,
                        endpoint_path,
                        name,
                        &target,
                        None,
                        api_key,
                    )
                    .await?;
                    return Ok(finish(true, Some(target)));
                }
            }
        }
        // Preserve empty-repo auto-creation, but keep even that persistent
        // mutation behind the same (trivially empty) admission boundary.
        admit_outgoing_wire_objects(&[], &[])?;
        if repo_needs_creation {
            create_remote_repo(&client, remote, endpoint_path, api_key).await?;
        }
        if emit_result && !bootstrapped_main {
            if quiet_stdout() {
                output::print_line("Already up to date");
            } else {
                output::info("Already up to date, nothing to push");
            }
        }
        return Ok(finish(false, remote_head));
    }

    push_info(&format!("Pushing {} commit(s)...", commits.len()));
    output::vlog(&format!(
        "push: collecting blobs/manifests for {} commit(s)",
        commits.len()
    ));
    let t_collect = std::time::Instant::now();

    // Collect blobs and tree objects
    let (mut blobs, mut trees, mut all_chunk_data) = match preplanned_objects {
        Some(objects) => (objects.blobs, objects.trees, objects.chunks),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };
    let mut seen_blobs = std::collections::HashSet::new();
    let mut missing_local_blobs = std::collections::HashSet::new();
    let mut seen_trees: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Track all chunk refs for large blobs so we can upload them
    let collect_from_repo = !had_preplanned_payload;

    // Progress bar for the collection phase — silent on tiny pushes (a few
    // commits finish in milliseconds and the bar would flash and disappear)
    // but essential during bootstrap batches, where walking trees + reading
    // blob bytes for hundreds of commits can take a few seconds with no
    // other visible output.
    let collect_pb = if commits.len() >= 50 {
        let pb = indicatif::ProgressBar::new(commits.len() as u64);
        pb.set_style(
            indicatif::ProgressStyle::default_bar()
                .template(
                    "  Collecting [{bar:30.cyan/dim}] {pos}/{len} commits ({elapsed_precise})",
                )
                .unwrap()
                .progress_chars("━╸─"),
        );
        Some(pb)
    } else {
        None
    };

    if collect_from_repo {
        let mut tree_stack = Vec::with_capacity(commits.len());
        for commit in &commits {
            if let Some(pb) = &collect_pb {
                pb.inc(1);
            }
            tree_stack.push(commit.manifest_hash.clone());
        }
        while let Some(tree_hash) = tree_stack.pop() {
            if tree_hash == oak_core::Tree::empty_hash()
                || server_known.trees.contains(&tree_hash)
                || !seen_trees.insert(tree_hash.to_string())
            {
                continue;
            }
            let tree = repo.get_tree(&tree_hash)?.ok_or_else(|| {
                OakError::InvalidArgument(format!(
                    "push admission phase rejected local tree {tree_hash}: object is missing; no remote state was mutated"
                ))
            })?;
            trees.push(oak_core::protocol::tree_to_wire(&tree));
            for entry in tree.entries {
                match entry.kind {
                    oak_core::TreeEntryKind::Tree => tree_stack.push(entry.hash),
                    oak_core::TreeEntryKind::Blob if server_known.has_blob(&entry.hash) => {}
                    oak_core::TreeEntryKind::Blob if seen_blobs.insert(entry.hash.clone()) => {
                        // `map_outgoing_blobs` gives every still-missing
                        // blob its one chunk mapping after the server said
                        // what it lacks.
                        let admitted_by_plan = plan_admitted.contains(&entry.hash);
                        match admit_outgoing_blob(repo, &entry.hash, admitted_by_plan)? {
                            Some(blob) => blobs.push(blob),
                            None => {
                                missing_local_blobs.insert(entry.hash);
                            }
                        }
                    }
                    oak_core::TreeEntryKind::Blob => {}
                }
            }
        }
    }
    if let Some(pb) = collect_pb {
        pb.finish_and_clear();
    }

    let commit_data: Vec<CommitData> = commits.iter().map(commit_to_wire).collect();
    admit_outgoing_wire_objects(&commit_data, &trees)?;
    let intended_published_head = commit_data.last().map(|commit| Hash(commit.hash.clone()));
    let (publication_reconciliation_commands, publication_reconciliation_note) =
        publication_reconciliation_context(repo, remote, branch_name)?;

    if !missing_local_blobs.is_empty() && repo_needs_creation {
        let mut hashes: Vec<String> = missing_local_blobs
            .iter()
            .map(ToString::to_string)
            .collect();
        hashes.sort();
        return Err(OakError::InvalidArgument(format!(
            "push admission phase is missing local blob(s) {} and the remote repository does not exist, so no remote copy can be proven; no remote state was mutated",
            hashes.join(", ")
        )));
    }
    if !missing_local_blobs.is_empty() {
        let mut hashes: Vec<String> = missing_local_blobs
            .iter()
            .map(ToString::to_string)
            .collect();
        hashes.sort();
        let hydrate_from_legacy =
            server_push_capability(&client, remote, api_key).await? == ServerPushCapability::Legacy;
        // This is a metadata-only ownership query. Generic live proof
        // is rate-limited and belongs to explicit repair commands, not routine
        // push planning. Exact legacy servers still hydrate and hash the bytes
        // before mutation.
        for page in hashes.chunks(BLOB_CHECK_PAGE_HASHES) {
            let proof_request = with_auth(
                client
                    .post(format!("{remote}/api/{endpoint_path}/blobs/check"))
                    .json(&BlobCheckRequest {
                        hashes: page.to_vec(),
                        verify_content: false,
                    }),
                api_key,
            );
            let proof_response = crate::http::send_idempotent_with_retry_until(
                proof_request,
                "remote missing-blob proof",
                tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .await
            .map_err(|error| {
                OakError::InvalidArgument(format!(
                    "push admission phase could not prove remote blob ownership for locally missing blob(s): {error}; no remote state was mutated"
                ))
            })?;
            if !proof_response.status().is_success() {
                let status = proof_response.status();
                let detail = crate::http::error_text(proof_response).await;
                return Err(OakError::InvalidArgument(format!(
                    "push admission phase could not prove remote blob ownership for locally missing blob(s): blobs/check returned {status} ({detail}); no remote state was mutated"
                )));
            }
            let proof: BlobCheckResponse = proof_response.json().await.map_err(|error| {
                OakError::InvalidArgument(format!(
                    "push admission phase could not decode remote blob proof: {error}; no remote state was mutated"
                ))
            })?;
            let mut unproven: Vec<String> =
                validate_blob_check_missing(page, proof.missing, "remote missing-blob proof")?
                    .into_iter()
                    .collect();
            unproven.sort();
            if !unproven.is_empty() {
                return Err(OakError::InvalidArgument(format!(
                    "push admission phase could not prove remote blob(s) {} that are missing locally; no remote state was mutated",
                    unproven.join(", ")
                )));
            }
            if hydrate_from_legacy {
                let (owner, name) = endpoint_path.split_once('/').ok_or_else(|| {
                    OakError::InvalidArgument(format!(
                        "invalid remote repository path {endpoint_path}; no remote state was mutated"
                    ))
                })?;
                let missing: Vec<Hash> = page
                    .iter()
                    .map(|hash| Hash::from_hex(hash))
                    .collect::<Result<Vec<_>>>()?;
                let legacy_branch = branch_name.ok_or_else(|| {
                    OakError::InvalidArgument(
                        "push admission phase cannot identify a branch for legacy blob hydration; no remote state was mutated"
                            .to_string(),
                    )
                })?;
                crate::commands::blob_fetch::ensure_blobs_local_for_legacy_push(
                    repo,
                    remote,
                    owner,
                    name,
                    legacy_branch,
                    api_key,
                    &missing,
                )
                .await
                .map_err(|error| {
                    OakError::InvalidArgument(format!(
                        "push admission phase could not restore locally missing blob bytes from the legacy server: {error}; no remote state was mutated"
                    ))
                })?;
                for hash in missing {
                    let blob = admit_outgoing_blob(repo, &hash, false)?.ok_or_else(|| {
                        OakError::InvalidArgument(format!(
                            "push admission phase restored no bytes for blob {hash}; no remote state was mutated"
                        ))
                    })?;
                    blobs.push(blob);
                }
            }
        }
    }

    // Auto-create only after the exact payload's content-addressed metadata
    // has passed admission. A damaged local commit/tree must never leave an
    // empty remote repo behind as a side effect of a rejected push.
    if repo_needs_creation {
        created_repo = create_remote_repo(&client, remote, endpoint_path, api_key).await?;
    }

    // Ask the server which of these blobs it already has so we can drop
    // their content from the push payload. Without this we re-upload every
    // blob reachable from HEAD on every push — for a 1-file commit on a
    // 250-file repo that's ~99% wasted bandwidth and an equal amount of
    // wasted R2 PUTs + Postgres no-op inserts on the server.
    //
    // Best-effort: any non-200 (e.g. older server without /blobs/check)
    // falls through to "send everything," matching the pre-dedup behavior.
    //
    // Skipped entirely when the whole inline payload is smaller than one
    // network round trip is worth: the check exists to save upload bytes,
    // and below ~64 KiB the extra sequential round trip (~100-250ms against
    // oak.space) costs more than just sending the bytes. Chunked (large)
    // blobs always go through the check — their chunk pipeline depends on
    // the server knowing what's missing.
    // A framed body carries a file's bytes compressed, so more of them cost
    // less than the question.
    let framed = crate::http::push_body_is_framed(remote, endpoint_path);
    let blob_check_min_bytes: u64 = if framed { 4 * 1024 * 1024 } else { 64 * 1024 };
    let inline_payload: u64 = blobs.iter().map(|b| b.content.len() as u64).sum();
    let skip_blob_check = !blob_preload_performed
        && !blobs.is_empty()
        // The envelope counts remote-missing blobs; never widen the request
        // past it by resending blobs the server already holds.
        && blobs.len() <= publication_max_blobs(framed, inline_payload)
        && all_chunk_data.is_empty()
        // A content-defined blob always goes through the check: its chunk
        // pipeline is only worth starting for what the server lacks.
        && !blobs.iter().any(is_deferred)
        && inline_payload < blob_check_min_bytes;
    if skip_blob_check {
        output::vlog(&format!(
            "push: skipping blobs/check ({} blob(s), {inline_payload} inline bytes < {blob_check_min_bytes})",
            blobs.len()
        ));
    }
    let mut blob_presence_confirmed = false;
    if blob_preload_performed && framed {
        // The presence check before the preload named what the server lacked,
        // and it has acknowledged every one of those since.
        let empty_hash = oak_core::Blob::empty_hash();
        blobs.retain(|blob| blob.hash == empty_hash.as_str());
        blob_presence_confirmed = true;
    }
    // A repository this push just created holds nothing to leave out.
    if !(blobs.is_empty() || skip_blob_check || blob_presence_confirmed || created_repo) {
        let blob_hashes: Vec<String> = blobs.iter().map(|b| b.hash.clone()).collect();
        let t_check = std::time::Instant::now();
        let mut missing = std::collections::HashSet::new();
        let mut checked_every_page = true;
        for page in blob_hashes.chunks(BLOB_CHECK_PAGE_HASHES) {
            output::vlog(&format!(
                "push: POST {}/api/{}/blobs/check ({} hashes)",
                remote,
                endpoint_path,
                page.len()
            ));
            let request = with_auth(
                client
                    .post(format!("{remote}/api/{endpoint_path}/blobs/check"))
                    .json(&BlobCheckRequest {
                        hashes: page.to_vec(),
                        verify_content: false,
                    }),
                api_key,
            );
            let resp_result = crate::http::send_idempotent_with_retry_until(
                request,
                "blob presence check",
                tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .await;
            match resp_result {
                Ok(resp) if resp.status().is_success() => {
                    let body: BlobCheckResponse = resp
                        .json()
                        .await
                        .map_err(|e| OakError::Http(e.to_string()))?;
                    missing.extend(validate_blob_check_missing(
                        page,
                        body.missing,
                        "blob presence check",
                    )?);
                }
                Ok(resp) if resp.status().is_redirection() => {
                    return Err(crate::http::server_error(resp).await);
                }
                Ok(resp) => {
                    output::vlog(&format!(
                        "push: blobs/check returned {} in {:.3}s; sending all blobs",
                        resp.status(),
                        t_check.elapsed().as_secs_f64()
                    ));
                    checked_every_page = false;
                    break;
                }
                Err(error) => {
                    output::vlog(&format!(
                        "push: blobs/check request failed ({error}); sending all blobs"
                    ));
                    checked_every_page = false;
                    break;
                }
            }
        }
        if checked_every_page {
            blob_presence_confirmed = true;
            let before = blobs.len();
            // Always re-send the empty blob, even when the server claims
            // to have it. A server can hold a metadata-only row for it —
            // present to `blobs/check`, absent from every pull — and then
            // this dedup is precisely what stops a user from repairing
            // their repo by pushing again. It costs zero content bytes to
            // include, so trusting the check here buys nothing.
            let empty_hash = oak_core::Blob::empty_hash();
            blobs.retain(|b| missing.contains(&b.hash) || b.hash == empty_hash.as_str());
            output::vlog(&format!(
                "push: blobs/check kept {}/{} blob(s) in {:.3}s",
                blobs.len(),
                before,
                t_check.elapsed().as_secs_f64()
            ));
        }
    }

    if blob_preload_performed {
        // The publication request must be the ordinary one: it may carry
        // only what fits its envelope. Anything else means the server did
        // not confirm the blobs this push just preloaded.
        let remaining_bytes = blobs
            .iter()
            .fold(0u64, |total, blob| total.saturating_add(blob.size));
        if !blobs.is_empty()
            && (!blob_presence_confirmed
                || blobs.len() > publication_max_blobs(framed, remaining_bytes)
                || remaining_bytes > STAGED_CLIENT_BLOB_BATCH_BYTES)
        {
            return Err(OakError::Server(format!(
                "the server did not confirm the blobs this push preloaded ({} still reported missing); no branch head was moved and nothing was published. Preloaded blobs are content-addressed and are not re-sent; retry `oak push`",
                blobs.len()
            )));
        }
    }

    map_outgoing_blobs(&mut blobs, &mut all_chunk_data, framed)?;

    let inline_blob_count = blobs.iter().filter(|b| !b.content.is_empty()).count() as u64;
    let total_inline_bytes: u64 = blobs.iter().map(|b| b.content.len() as u64).sum();
    output::vlog(&format!(
        "push: collected {} blob(s) ({} inline bytes), {} tree(s), {} chunk source(s) in {:.3}s",
        blobs.len(),
        total_inline_bytes,
        trees.len(),
        all_chunk_data.len(),
        t_collect.elapsed().as_secs_f64()
    ));

    // Upload the chunks the server lacks through the one uploader
    // (`crate::transfer`): bounded negotiation pages, bounded concurrency,
    // acknowledgement as uploads finish. Planned staged pushes carry only
    // content-addressed locations, so even a multi-gigabyte blob retains at
    // most one page of chunk bytes while checking/uploading.
    let chunk_declared_bytes = blobs
        .iter()
        .filter(|blob| !blob.chunks.is_empty() || is_deferred(blob))
        .fold(0u64, |total, blob| total.saturating_add(blob.size));
    let chunk_overall_deadline =
        tokio::time::Instant::now() + transfer::size_aware_timeout(chunk_declared_bytes);
    let uploader = ChunkUploader {
        remote,
        endpoint_path,
        api_key,
        retry: ChunkBusyRetryState::until(chunk_overall_deadline),
        session: transfer_session.clone(),
    };
    upload_outgoing_chunks(&uploader, repo, all_chunk_data, &mut blobs).await?;

    // Build branch data if we have a current branch
    let description_generation = repo.description_publication_generation()?;
    let branch_data = if let Some(name) = branch_name {
        repo.get_branch(name)?
            .map(|branch| branch_to_push_data(repo, &branch))
            .transpose()?
    } else {
        None
    };
    let published_description = branch_data
        .as_ref()
        .map(|branch| (branch.name.clone(), branch.description.clone()));
    let description_is_published = true;
    // A push asked to merge goes to the push-merge route first. A server
    // without it answers 404 or 405 having published nothing, and the same
    // body then goes as an ordinary push (the caller merges afterwards).
    // Only the operation's own request carries the merge: a push sent in
    // batches merges after its last batch, the old way.
    let mut request_paths: Vec<String> = merge
        .filter(|_| owns_transfer_session)
        .zip(branch_name)
        .map(|(_, branch)| {
            format!(
                "{remote}/api/{endpoint_path}/branches/{}/push-merge",
                crate::commands::branch_api_segment(branch),
            )
        })
        .into_iter()
        .collect();
    request_paths.push(format!("{remote}/api/{endpoint_path}/push"));
    let commit_count = commit_data.len();
    let blob_count = blobs.len();
    let tree_count = trees.len();
    let t_push = std::time::Instant::now();
    let mut merge_reply: Option<crate::commands::merge::MergeReply> = None;
    let push_resp: PushResponse = {
        let ordinary_request = PushRequest {
            expected_head: if force {
                None
            } else {
                remote_head.as_ref().map(|hash| hash.to_string())
            },
            expected_branch_head: None,
            force,
            branch: branch_data,
            commits: commit_data,
            blobs,
            trees,
            hash_format: repo
                .hash_format()
                .ok()
                .filter(|f| f.is_v2())
                .map(|f| f.as_str().to_string()),
        };
        let mut ordinary_request = ordinary_request;
        let WireBody {
            bytes: mut body,
            content_type,
        } = push_wire_body(
            &mut ordinary_request,
            None,
            crate::http::push_body_is_framed(remote, endpoint_path),
        )
        .map_err(|_| {
            OakError::InvalidArgument(
                "could not encode ordinary publication request; no remote state was mutated"
                    .to_string(),
            )
        })?;
        let mut request_paths = request_paths.into_iter().peekable();
        loop {
            let Some(request_path) = request_paths.next() else {
                unreachable!("the ordinary push path is always last");
            };
            let is_push_merge = request_paths.peek().is_some();
            output::vlog(&format!(
                "push: POST {request_path} ({commit_count} commit(s), {blob_count} blob(s), {tree_count} tree(s))"
            ));
            let mut request = with_auth(
                client
                    .post(&request_path)
                    .header(reqwest::header::CONTENT_TYPE, content_type),
                api_key,
            );
            // The body stays for an ordinary retry only while one may follow.
            let sent = if is_push_merge {
                body.clone()
            } else {
                std::mem::take(&mut body)
            };
            // Only the wire form is compressed, and only for a server that has
            // already read a compressed push body in this process (every
            // server that reads framed bodies does). A framed body's files
            // are compressed already, but its JSON (the trees above all:
            // 46,868 entries, 7.1 MB, for 1,000 edited files in a 65k-file
            // repo) shrinks to about a third.
            let compressed = (content_type == JSON_CONTENT_TYPE
                || content_type == oak_core::push_body::CONTENT_TYPE)
                .then(|| crate::http::compress_publication_body(remote, &sent))
                .flatten();
            let sent = match compressed {
                Some(compressed) => {
                    output::vlog(&format!(
                        "push: publication body {} bytes zstd from {}",
                        compressed.len(),
                        sent.len()
                    ));
                    request = request.header(reqwest::header::CONTENT_ENCODING, "zstd");
                    compressed
                }
                None => sent,
            };
            let response = match crate::http::send_publication_request(
                request,
                sent,
                "push publication",
                &publication_reconciliation_commands,
            )
            .await
            .map_err(|error| annotate_publication_error(error, publication_reconciliation_note))
            {
                Ok(response) => response,
                Err(error) => return Err(error),
            };
            output::vlog(&format!(
                "push: publication returned {} in {:.3}s",
                response.status(),
                t_push.elapsed().as_secs_f64()
            ));
            if is_push_merge
                && matches!(
                    response.status(),
                    reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
                )
            {
                // A server without push-merges: nothing was published.
                output::vlog("push: the server has no push-merge; pushing, then merging");
                continue;
            }
            if !response.status().is_success() {
                let status = response.status();
                if crate::http::publication_status_is_unconfirmed(status) {
                    return Err(crate::http::publication_unconfirmed(
                        "push publication",
                        publication_reason(
                            format!("the server returned HTTP {status}"),
                            publication_reconciliation_note,
                        ),
                        publication_reconciliation_commands,
                    ));
                }
                if let Some(error) = refused_by_status(&response, endpoint_path) {
                    return Err(error);
                }
                let body = crate::http::bounded_publication_body(response)
                    .await
                    .unwrap_or_default();
                let sent = ordinary_request.commits.iter().flat_map(|c| &c.files);
                let sent = sent
                    .filter_map(|file| Some((file.path.as_str(), file.new_blob_hash.as_deref()?)));
                if let Some(refused) = forgotten_refusal(&body, sent) {
                    return Err(refused);
                }
                if let Some(branch) = branch_name.filter(|_| is_push_merge) {
                    let on_branch = repo.get_current_branch_name()?.as_deref() == Some(branch);
                    if let Some(refused) =
                        crate::commands::merge::merge_refusal(&body, branch, on_branch)
                    {
                        return Err(refused);
                    }
                }
                let sent = ordinary_request.commits.iter().flat_map(|c| &c.files);
                return Err(refusal_from(
                    status,
                    &body,
                    sent.map(|file| file.path.as_str()),
                    "Push publication",
                ));
            }
            let receipt = crate::http::bounded_publication_body(response)
                .await
                .map_err(|reason| {
                    crate::http::publication_unconfirmed(
                        "push publication",
                        publication_reason(reason.to_string(), publication_reconciliation_note),
                        publication_reconciliation_commands.clone(),
                    )
                })?;
            let push_resp: PushResponse = serde_json::from_slice(&receipt).map_err(|_| {
                crate::http::publication_unconfirmed(
                    "push publication",
                    publication_reason(
                        "the successful response did not contain a valid receipt",
                        publication_reconciliation_note,
                    ),
                    publication_reconciliation_commands.clone(),
                )
            })?;
            if is_push_merge {
                if let Ok(RelayedMerge {
                    merge: Some(relayed),
                }) = serde_json::from_slice(&receipt)
                {
                    merge_reply = Some(crate::commands::merge::MergeReply {
                        status: reqwest::StatusCode::from_u16(relayed.status)
                            .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR),
                        body: serde_json::to_vec(&relayed.body).map_err(|error| error.to_string()),
                    });
                }
            }
            break push_resp;
        }
    };
    output::vlog(&format!(
        "push: publication completed in {:.3}s",
        t_push.elapsed().as_secs_f64()
    ));

    validate_successful_publication_ack(
        &push_resp,
        intended_published_head.as_ref(),
        "push publication",
        &publication_reconciliation_commands,
    )
    .map_err(|error| annotate_publication_error(error, publication_reconciliation_note))?;

    if push_resp.success {
        // Inline blobs are their own single chunks, carried by the request
        // the server just acknowledged.
        transfer_session.record_inline_blobs(inline_blob_count, total_inline_bytes);
        record_publication_receipt(
            work_tree,
            remote,
            endpoint_path,
            branch_name,
            intended_published_head.as_ref(),
        );
        if description_is_published {
            if let Some((name, description)) = &published_description {
                acknowledge_published_description(
                    repo,
                    name,
                    description.as_deref(),
                    description_generation,
                );
            }
        }
        if !emit_result {
            return Ok(EndpointPushOutcome {
                merge_reply,
                ..finish(intended_published_head.is_some(), intended_published_head)
            });
        }
        announce_transfer();
        if quiet_stdout() {
            output::print_line(&format!("Pushed to {remote}"));
        } else if let (Some(repo_path), Some(branch)) = (repo_path_for_web, branch_name) {
            let url = crate::commands::branch_web_url(remote, repo_path, branch);
            output::success(&format!("Push complete: {url}"));
        } else {
            output::success("Push complete");
        }
    } else {
        return Err(OakError::ConflictDetected);
    }

    Ok(EndpointPushOutcome {
        repo_created: created_repo,
        merge_reply,
        ..finish(intended_published_head.is_some(), intended_published_head)
    })
}
