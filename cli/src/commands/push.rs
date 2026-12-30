use std::path::Path;

use oak_core::{MetadataKey, OakError, Result};
use oak_core::{Repository, SqliteRepository};

use super::merge_check::{self, MergeCheckJson, MergeCheckTarget};
use crate::output;

mod blobs;
mod execute;
mod planning;
mod preload;
mod publication;
#[cfg(test)]
mod tests;
mod transport;
mod wire;

#[cfg(test)]
use blobs::{
    admit_outgoing_blob, local_blob_mapping, map_outgoing_blobs, materialize_planned_blob_batch,
    preflight_staged_blob_batches, prepare_staged_mapping_proofs, split_staged_blob_batches,
    split_staged_tree_batches_with_limits,
};
pub(crate) use execute::ask_capabilities_ahead;
use execute::push_async_with_endpoint_outcome;
pub use execute::push_branch_metadata;
#[cfg(test)]
use execute::{publish_inherited_branch_head, PreparedChunk};
pub(crate) use planning::ask_push_boundaries_ahead;
#[cfg(test)]
use planning::{
    collect_planned_objects, collect_planned_objects_with_known, plan_outgoing_commits,
    server_known_objects, validate_external_edge_proofs, PlannedBlob,
};
pub use planning::{
    plan_json, PushPlanBlockedJson, PushPlanCommitJson, PushPlanIncompleteJson, PushPlanJson,
};
#[cfg(test)]
use preload::refuse_oversized_bootstrap;
pub(crate) use preload::{
    publish_import_window, upload_import_blobs, ImportWindow, ImportWindowSent,
};
pub(crate) use publication::{
    create_remote_repo, fetch_remote_branch_head, hidden_repo_error, preflight_remote_repo,
    publication_branch_reconciliation_command, refuse_missing_linked_repo, renamed_on_server,
    RemoteRepoPreflight,
};
use publication::{
    offer_land_on_main_after_first_push, parse_remote_identity, push_success,
    setup_remote_identity, EndpointPushOutcome, PushCommandOutcome, PushJson, PushMergeIntent,
};
#[cfg(test)]
use publication::{publication_reconciliation_context, validate_successful_publication_ack};
#[cfg(test)]
use transport::{
    select_staged_protocol, server_push_capability, split_ordinary_preload_batches,
    staged_protocol_required, staged_required_unavailable_error, validate_blob_check_missing,
    validate_push_operation_caps, PushOperationTotals, ServerPushCapability, BOOTSTRAP_BATCH_SIZE,
};
#[cfg(test)]
use wire::{admit_local_blob_descriptor, commit_to_wire};
pub(crate) use wire::{folder_taken, known_refusal};

pub const DEFAULT_REMOTE: &str = "https://oak.space";
pub const PUSH_REPO_PLACEHOLDER_COMMAND: &str = "oak push --repo <org>/<repo>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushRemoteSource {
    Explicit,
    Env,
    Stored,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPushRemote {
    pub(crate) url: String,
    pub(crate) persist: bool,
    pub(crate) source: PushRemoteSource,
}

pub fn normalize_remote_url(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches('/');
    if remote.is_empty() {
        return None;
    }
    let mut url = reqwest::Url::parse(remote).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    // Remote identity and every public rendering are origin-like, never a
    // credential container. Bearer credentials have their own store; URL
    // userinfo, query strings and fragments must not reach receipts, JSON or
    // logs (and are not meaningful parts of an Oak API base URL).
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.as_str().trim_end_matches('/').to_string())
}

/// [`normalize_remote_url`] for a server URL somebody typed: `source` names
/// where (`--server`, `OAK_REMOTE`) in the usage error.
pub fn parse_remote_url(source: &str, remote: &str) -> Result<String> {
    normalize_remote_url(remote).ok_or_else(|| {
        let remote = remote.trim();
        OakError::InvalidArgument(if remote.is_empty() {
            format!("{source} needs a server URL, such as {DEFAULT_REMOTE}")
        } else if remote.contains("://") || remote.contains('@') {
            format!("{source} is not a server URL; use one such as {DEFAULT_REMOTE}")
        } else {
            format!("{source} is '{remote}'; it needs http:// or https:// in front")
        })
    })
}

/// The server `OAK_REMOTE` names, if it's set. A value that isn't a URL is a
/// usage error, never a quiet fall back to another server.
pub fn env_remote_override() -> Result<Option<String>> {
    match std::env::var("OAK_REMOTE") {
        Ok(remote) if !remote.trim().is_empty() => {
            parse_remote_url("OAK_REMOTE", &remote).map(Some)
        }
        _ => Ok(None),
    }
}

/// Push commits to remote server. When the remote answers with a redirect
/// to a trusted Oak host (the old origin has moved), the repo's stored
/// remote is updated and the push retried once against the new origin —
/// see `follow_remote_move`. An untrusted target surfaces as the
/// `RemoteMoved` error's "re-run with `-r`" message instead.
pub async fn run(
    path: &Path,
    remote_url: Option<&str>,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<()> {
    let remote = resolve_push_remote(path, remote_url)?;
    run_resolved_with_outcome(path, &remote.url, remote.persist, force, repo_spec).await?;
    Ok(())
}

/// Publication evidence for multi-step commands such as `start`. A successful
/// call alone is not proof that a branch has a remotely readable head.
pub(crate) async fn run_for_start(path: &Path) -> Result<Option<String>> {
    let remote = resolve_push_remote(path, None)?;
    Ok(
        run_resolved_with_outcome(path, &remote.url, remote.persist, false, None)
            .await?
            .current_branch_pushed_head,
    )
}

/// `oak push`: [`run`], then say whether the branch just published conflicts
/// with its parent. Background pushers keep plain [`run`]: nobody is there to
/// act on the answer, and the check spends review quota.
pub async fn run_with_merge_check(
    path: &Path,
    remote_url: Option<&str>,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<()> {
    let remote = resolve_push_remote(path, remote_url)?;
    let outcome =
        run_resolved_with_outcome(path, &remote.url, remote.persist, force, repo_spec).await?;
    if let Some(check) = merge_check_for_outcome(path, &outcome).await {
        check.report(&outcome.branch);
    }
    Ok(())
}

/// The post-push verdict for a checkout push, or `None` when there is nothing
/// to judge.
async fn merge_check_for_outcome(
    path: &Path,
    outcome: &PushCommandOutcome,
) -> Option<MergeCheckJson> {
    merge_check_for_head(
        path,
        &outcome.remote,
        &outcome.owner,
        &outcome.repo_name,
        &outcome.branch,
        outcome.current_branch_pushed_head.as_deref()?,
    )
    .await
}

/// The post-push verdict for `branch` at `head`, authenticated the way a push
/// from the checkout at `path` is. Advisory: see [`super::merge_check`].
pub(crate) async fn merge_check_for_head(
    path: &Path,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch: &str,
    head: &str,
) -> Option<MergeCheckJson> {
    let db_path = crate::resolve::resolve(path).ok()?.db_path().ok()?;
    let repo = SqliteRepository::open(&db_path).ok()?;
    let target = merge_check::merge_target(&repo, branch)?;
    let token = super::credentials::effective_token_for_repository(remote, &repo);
    Some(
        merge_check::check(MergeCheckTarget {
            remote_url: remote,
            owner,
            repo_name,
            token,
            branch,
            target: &target,
            head,
        })
        .await,
    )
}

/// Structured wrapper over the ordinary push protocol. The protocol and
/// old-server compatibility remain exactly those of [`run`]; this suppresses
/// narration and emits one append-only outcome only after publication
/// succeeds. `pushed_head` is the immutable local head included in that
/// successful publication request, so callers do not need a second status
/// parse to identify what was pushed.
pub async fn run_json(
    path: &Path,
    remote_url: Option<&str>,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<()> {
    let remote = resolve_push_remote(path, remote_url)?;
    // Resolve every local preflight before capture begins. If resolution
    // fails, main can still emit the single JSON error envelope; starting a
    // capture first would swallow that envelope when `?` returns early.
    output::begin_capture();
    let result =
        run_resolved_with_outcome(path, &remote.url, remote.persist, force, repo_spec).await;
    let _narration = output::end_capture();
    let outcome = result?;
    let check = merge_check_for_outcome(path, &outcome).await;
    print_push_receipt(outcome, check)
}

/// Emit the `oak push --json` receipt for a successful publication.
fn print_push_receipt(
    outcome: PushCommandOutcome,
    merge_check: Option<MergeCheckJson>,
) -> Result<()> {
    let review_url = super::branch_web_url(&outcome.remote, &outcome.repo, &outcome.branch);
    // Conflicts come first. Nothing runs on the server after a push, so
    // there is no check to point at here.
    let mut recommended_next_commands = merge_check
        .as_ref()
        .filter(|check| check.has_conflicts())
        .map(|check| check.recommended_next_commands.clone())
        .unwrap_or_default();
    recommended_next_commands.push(if outcome.current_branch_pushed_head.is_some() {
        format!(
            "oak branch review {} --merge-preview --json",
            output::shell_quote(&outcome.branch)
        )
    } else {
        "oak commit --push --json".to_string()
    });

    output::print_json(&PushJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        pushed: outcome.published,
        published: outcome.published,
        remote_contacted: true,
        remote: outcome.remote,
        repo: outcome.repo,
        branch: outcome.branch.clone(),
        pushed_head: outcome
            .published
            .then(|| outcome.current_branch_pushed_head.clone())
            .flatten(),
        current_branch_pushed_head: outcome.current_branch_pushed_head,
        current_branch_push_checked: true,
        review_url,
        merge_check,
        transfer: outcome.transfer,
        recommended_next_commands,
    })
}

pub(crate) async fn run_resolved(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<()> {
    run_resolved_with_outcome(path, remote_url, persist_remote, force, repo_spec)
        .await
        .map(|_| ())
}

/// [`run_resolved`] plus the post-push verdict, for `oak commit --push`.
pub(crate) async fn run_resolved_checked(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
) -> Result<Option<MergeCheckJson>> {
    let outcome = run_resolved_with_outcome(path, remote_url, persist_remote, false, None).await?;
    Ok(merge_check_for_outcome(path, &outcome).await)
}

async fn run_resolved_with_outcome(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<PushCommandOutcome> {
    let outcome = match run_once(path, remote_url, persist_remote, force, repo_spec).await {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            if persist_remote {
                super::follow_remote_move(path, remote_url, &origin)?;
            } else {
                output::info(&format!(
                    "Remote {remote_url} has moved to {origin}; retrying for this command"
                ));
            }
            run_once(path, &origin, persist_remote, force, repo_spec).await
        }
        result => result,
    }?;

    // Publication succeeded. Cache only the exact branch/head that the push
    // implementation returned, never a later database reread. A local commit,
    // branch switch, remote-configuration change, or `--refresh` invalidates
    // or supersedes this receipt naturally.
    if persist_remote {
        if let (Ok(ctx), Some(head)) = (
            crate::resolve::resolve(path),
            outcome.current_branch_pushed_head.as_deref(),
        ) {
            if let Err(error) = crate::work_state::record_checkout_push_success(
                &ctx.oak_dir,
                &outcome.remote,
                &outcome.owner,
                &outcome.repo_name,
                &outcome.branch,
                head,
            ) {
                output::vlog(&format!(
                    "push: could not persist local pushed-head receipt: {error}"
                ));
            }
        }
    }
    Ok(outcome)
}

pub(crate) fn resolve_push_remote(
    path: &Path,
    explicit_remote: Option<&str>,
) -> Result<ResolvedPushRemote> {
    if let Some(remote) = explicit_remote {
        return Ok(ResolvedPushRemote {
            url: parse_remote_url("--server", remote)?,
            persist: true,
            source: PushRemoteSource::Explicit,
        });
    }

    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let stored_remote = repo
        .get_metadata(MetadataKey::RemoteUrl)?
        .and_then(|remote| normalize_remote_url(&remote));

    if let Some(remote) = env_remote_override()? {
        return Ok(ResolvedPushRemote {
            url: remote,
            persist: stored_remote.is_none(),
            source: PushRemoteSource::Env,
        });
    }

    if let Some(remote) = stored_remote {
        return Ok(ResolvedPushRemote {
            url: remote,
            persist: true,
            source: PushRemoteSource::Stored,
        });
    }

    Ok(ResolvedPushRemote {
        url: DEFAULT_REMOTE.to_string(),
        persist: true,
        source: PushRemoteSource::Default,
    })
}

async fn run_once(
    path: &Path,
    remote_url: &str,
    persist_remote: bool,
    force: bool,
    repo_spec: Option<&str>,
) -> Result<PushCommandOutcome> {
    let ctx = crate::resolve::resolve(path)?;
    let db_path = ctx.db_path()?;
    let work_tree = ctx.work_tree.clone();
    let repo = SqliteRepository::open(&db_path)?;

    // Get current branch name
    let branch_name = repo.get_current_branch_name().ok().flatten();

    // Get API key from env var, per-repo metadata, or global credentials
    let api_key = super::credentials::effective_token_for_repository(remote_url, &repo);

    let owner_meta = repo.get_metadata(MetadataKey::RepoOwner)?;
    let was_linked = owner_meta.is_some();
    let (owner, repo_name) = if let Some(owner) = owner_meta {
        let name = repo.get_metadata(MetadataKey::RepoName)?.ok_or_else(|| {
            OakError::Config(
                "Repository metadata missing repo name; re-clone with `oak clone <org>/<repo>`"
                    .to_string(),
            )
        })?;
        (owner, name)
    } else if let Some(spec) = repo_spec {
        // `--repo org/repo` (or OAK_REPO): link non-interactively. The repo
        // is auto-created on the server when the push 404s; ORG must be an
        // existing org slug.
        parse_remote_identity(spec)?
    } else {
        setup_remote_identity(&repo, remote_url, api_key.as_deref()).await?
    };
    let publication = push_async_with_outcome(
        &repo,
        &work_tree,
        remote_url,
        &owner,
        &repo_name,
        branch_name.as_deref(),
        force,
        api_key.as_deref(),
    )
    .await?;
    // A requested destination is provisional until the push succeeds. Failed
    // first pushes and refused remote overrides must preserve existing linkage
    // (including the credential's original origin binding).
    if persist_remote {
        super::credentials::set_repository_remote(&repo, remote_url)?;
    }
    if !was_linked {
        repo.set_metadata(MetadataKey::RepoOwner, &owner)?;
        repo.set_metadata(MetadataKey::RepoName, &repo_name)?;
        if persist_remote {
            super::worktree::link_other_checkouts(&repo, &work_tree);
        }
        push_success(&format!("Linked to {owner}/{repo_name} on {remote_url}"));
    }
    // Only now is the link saved, which the merge behind this offer reads.
    // A remote override that isn't persisted would merge against the stored
    // remote instead of the one just pushed to, so skip the offer then.
    if publication.repo_created && persist_remote {
        if let Some(name) = branch_name.as_deref() {
            offer_land_on_main_after_first_push(&repo, &work_tree, name).await?;
        }
    }
    let branch =
        branch_name.ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?;
    Ok(PushCommandOutcome {
        remote: remote_url.to_string(),
        repo: format!("{owner}/{repo_name}"),
        owner,
        repo_name,
        branch,
        published: publication.published,
        current_branch_pushed_head: publication
            .current_branch_pushed_head
            .map(|hash| hash.to_string()),
        transfer: publication.transfer,
    })
}

/// Async push implementation
#[allow(clippy::too_many_arguments)]
pub async fn push_async(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch_name: Option<&str>,
    force: bool,
    api_key: Option<&str>,
) -> Result<()> {
    push_async_with_outcome(
        repo,
        work_tree,
        remote,
        owner,
        repo_name,
        branch_name,
        force,
        api_key,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn push_async_with_outcome(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch_name: Option<&str>,
    force: bool,
    api_key: Option<&str>,
) -> Result<EndpointPushOutcome> {
    let repo_path = format!("{owner}/{repo_name}");
    push_async_with_endpoint_outcome(
        repo,
        work_tree,
        remote,
        &repo_path,
        branch_name,
        force,
        api_key,
        None,
        Some(&repo_path),
        true,
        None,
    )
    .await
}

/// Push `branch_name` and, where the server takes push-merges, merge it in
/// the same request. `Some(reply)` is the merge's answer, for
/// [`super::merge::merge_to_main_with_reply`]; `None` means nothing merged
/// yet (an older server, nothing new to push, or a push sent in batches), so
/// the caller merges as before.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn push_and_merge_async(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch_name: &str,
    api_key: Option<&str>,
    emit_result: bool,
) -> Result<Option<super::merge::MergeReply>> {
    let repo_path = format!("{owner}/{repo_name}");
    let outcome = push_async_with_endpoint_outcome(
        repo,
        work_tree,
        remote,
        &repo_path,
        Some(branch_name),
        false,
        api_key,
        None,
        Some(&repo_path),
        emit_result,
        Some(&PushMergeIntent),
    )
    .await?;
    Ok(outcome.merge_reply)
}
