//! Publication attempt tracking, remote repo preflight/creation, divergence self-heal, and interactive setup.

use std::path::Path;

use dialoguer::{Confirm, Input, Select};
use oak_core::protocol::PushResponse;
use oak_core::{Hash, MetadataKey, OakError, Repository, Result, SqliteRepository};
use serde::Deserialize;

use super::normalize_remote_url;
use super::wire::{BranchHeadResponse, RepoResponse};
use crate::commands::merge_check::MergeCheckJson;
use crate::http::with_auth;
use crate::output;
use crate::transfer::TransferCounts;

pub(crate) async fn create_remote_repo(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
) -> Result<bool> {
    let Some((owner, repo_name)) = endpoint_path.split_once('/') else {
        return Ok(false);
    };
    push_info(&format!(
        "Creating repository '{owner}/{repo_name}' on server..."
    ));
    let response = with_auth(
        client
            .post(format!("{remote}/api/repos"))
            .json(&serde_json::json!({
                "name": repo_name,
                "description": null,
                "organization_slug": owner,
            })),
        api_key,
    )
    .send()
    .await
    .map_err(|error| OakError::Http(error.to_string()))?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(match api_key {
            Some(_) => OakError::AuthRequired {
                remote: remote.to_string(),
                status: 401,
            },
            None => OakError::NotLoggedIn {
                remote: remote.to_string(),
            },
        });
    }
    if response.status() == reqwest::StatusCode::CONFLICT {
        // Every caller has just been told the repository isn't there, so one
        // that exists is one this account can't see.
        return Err(OakError::Refused(format!(
            "{owner}/{repo_name} already exists, and you don't have access to it. Ask an owner \
             of {owner} for access, or pick another name"
        )));
    }
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    if let Ok(created) = response.json::<RepoResponse>().await {
        crate::http::note_push_body(remote, endpoint_path, created.push_body.as_deref());
    }
    Ok(true)
}

/// The server says the repository isn't there. For the one this checkout is
/// already linked to, that means the credential can't see it (or the
/// repository was deleted): creating it would be wrong, so stop here.
pub(crate) fn refuse_missing_linked_repo(
    repo: &dyn Repository,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let linked_remote = repo
        .get_metadata(MetadataKey::RemoteUrl)?
        .and_then(|value| normalize_remote_url(&value));
    let linked = linked_remote.is_some()
        && linked_remote == normalize_remote_url(remote)
        && crate::commands::read_repo_identity(repo)
            .is_ok_and(|(owner, name)| format!("{owner}/{name}") == endpoint_path);
    if linked {
        return Err(hidden_repo_error(remote, endpoint_path, api_key));
    }
    Ok(())
}

/// The error for a repository the server answers 404 about: with no
/// credential to send, signing in is the first thing to try.
pub(crate) fn hidden_repo_error(remote: &str, repo: &str, api_key: Option<&str>) -> OakError {
    match api_key {
        Some(_) => OakError::RemoteRepoNotFound(repo.to_string()),
        None => OakError::NotLoggedIn {
            remote: remote.to_string(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteRepoPreflight {
    Exists,
    MissingWillCreate,
}

pub(crate) async fn preflight_remote_repo(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    api_key: Option<&str>,
) -> Result<RemoteRepoPreflight> {
    let remote = remote.trim_end_matches('/');
    let resp = with_auth(client.get(format!("{remote}/api/{endpoint_path}")), api_key)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    if resp.status().is_success() {
        let _repo_info: RepoResponse = resp
            .json()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        Ok(RemoteRepoPreflight::Exists)
    } else if resp.status().as_u16() == 404 {
        Ok(RemoteRepoPreflight::MissingWillCreate)
    } else {
        Err(crate::http::server_error(resp).await)
    }
}

/// Piped stdout gets one result line instead of the step-by-step push
/// narration; an interactive terminal keeps the full progress story.
pub(super) fn quiet_stdout() -> bool {
    use std::io::IsTerminal;
    !std::io::stdout().is_terminal()
}

pub(super) fn push_info(msg: &str) {
    if !quiet_stdout() {
        output::info(msg);
    }
}

pub(super) fn push_success(msg: &str) {
    if !quiet_stdout() {
        output::success(msg);
    }
}

#[derive(Debug, serde::Serialize)]
pub(super) struct PushJson {
    pub(super) schema_version: u32,
    pub(super) pushed: bool,
    pub(super) published: bool,
    pub(super) remote_contacted: bool,
    pub(super) remote: String,
    pub(super) repo: String,
    pub(super) branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pushed_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch_pushed_head: Option<String>,
    pub(super) current_branch_push_checked: bool,
    pub(super) review_url: String,
    /// Whether the pushed branch still merges into its parent. Absent when
    /// the branch has no merge target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) merge_check: Option<MergeCheckJson>,
    /// What this push transferred, from server acknowledgements:
    /// `chunks_required`, `chunks_already_present`, `chunks_uploaded`,
    /// `bytes_uploaded` (see [`TransferCounts`]).
    #[serde(flatten)]
    pub(super) transfer: TransferCounts,
    pub(super) recommended_next_commands: Vec<String>,
}

#[derive(Debug)]
pub(super) struct PushCommandOutcome {
    pub(super) remote: String,
    pub(super) repo: String,
    pub(super) owner: String,
    pub(super) repo_name: String,
    pub(super) branch: String,
    pub(super) published: bool,
    pub(super) current_branch_pushed_head: Option<String>,
    pub(super) transfer: TransferCounts,
}

#[derive(Debug)]
pub(super) struct EndpointPushOutcome {
    pub(super) published: bool,
    pub(super) current_branch_pushed_head: Option<Hash>,
    pub(super) transfer: TransferCounts,
    /// The server repo didn't exist and this push created it. The caller
    /// offers to land the branch on main once the checkout is linked (see
    /// [`offer_land_on_main_after_first_push`]).
    pub(super) repo_created: bool,
    /// What the merge answered, when the push went as a push-merge
    /// (`POST …/branches/:b/push-merge`) and the server merged.
    pub(super) merge_reply: Option<crate::commands::merge::MergeReply>,
}

/// Ask the push to merge the branch in the same request, where the server
/// takes push-merges; the caller then handles [`EndpointPushOutcome::merge_reply`].
pub(crate) struct PushMergeIntent;

/// The `merge` half of a push-merge reply.
#[derive(Deserialize)]
pub(super) struct RelayedMerge {
    #[serde(default)]
    pub(super) merge: Option<RelayedMergeReply>,
}

#[derive(Deserialize)]
pub(super) struct RelayedMergeReply {
    pub(super) status: u16,
    pub(super) body: serde_json::Value,
}

pub(super) const REMOTE_OVERRIDE_RECONCILIATION_NOTE: &str = "the mutation used a remote override that is not the checkout's configured remote, so `oak branch show --remote` would inspect a different server; `oak status --json` only identifies the configured local context";

pub(super) fn shell_quote_recommendation_arg(value: &str) -> String {
    let plain = !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if plain {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

pub(crate) fn publication_branch_reconciliation_command(branch: &str) -> String {
    let quoted = shell_quote_recommendation_arg(branch);
    if quoted == branch {
        format!("oak branch show {branch} --remote --json")
    } else {
        format!("oak branch show --remote --json -- {quoted}")
    }
}

pub(super) fn publication_reconciliation_context(
    repo: &dyn Repository,
    remote: &str,
    branch_name: Option<&str>,
) -> Result<(Vec<String>, Option<&'static str>)> {
    let actual_remote = normalize_remote_url(remote);
    let configured_remote = repo
        .get_metadata(MetadataKey::RemoteUrl)?
        .and_then(|value| normalize_remote_url(&value));
    if actual_remote != configured_remote {
        return Ok((
            vec!["oak status --json".to_string()],
            Some(REMOTE_OVERRIDE_RECONCILIATION_NOTE),
        ));
    }
    Ok((
        branch_name
            .map(|branch| vec![publication_branch_reconciliation_command(branch)])
            .unwrap_or_else(|| vec!["oak status --json".to_string()]),
        None,
    ))
}

pub(super) fn publication_reason(reason: impl Into<String>, note: Option<&str>) -> String {
    let reason = reason.into();
    note.map_or(reason.clone(), |note| format!("{reason}; {note}"))
}

pub(super) fn annotate_publication_error(error: OakError, note: Option<&str>) -> OakError {
    match (error, note) {
        (
            OakError::PublicationUnconfirmed {
                operation,
                reason,
                reconciliation_commands,
            },
            Some(note),
        ) => OakError::PublicationUnconfirmed {
            operation,
            reason: publication_reason(reason, Some(note)),
            reconciliation_commands,
        },
        (error, _) => error,
    }
}

pub(super) fn validate_successful_publication_ack(
    response: &PushResponse,
    submitted_target: Option<&Hash>,
    operation: &str,
    reconciliation_commands: &[String],
) -> Result<()> {
    if !response.success {
        return Ok(());
    }
    let Some(acknowledged) = response.new_head.as_deref() else {
        // Released servers use null for compatible metadata-only and legacy
        // success receipts. It confirms the operation-level response but is
        // not independent exact-head evidence.
        return Ok(());
    };
    let native_hash = acknowledged.len() == 64
        && acknowledged
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'));
    let matches_target = native_hash
        && Hash::from_hex(acknowledged)
            .ok()
            .is_some_and(|acknowledged| {
                submitted_target.is_none_or(|target| acknowledged == *target)
            });
    if !matches_target {
        return Err(crate::http::publication_unconfirmed(
            operation,
            "the acknowledged head did not match the submitted target",
            reconciliation_commands.to_vec(),
        ));
    }
    Ok(())
}

pub(super) fn publication_identity(endpoint_path: &str) -> Option<(&str, &str)> {
    let (owner, repo) = endpoint_path.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/')).then_some((owner, repo))
}

/// Remember the head this checkout just published, so `oak status --json`
/// can tell whether the branch still needs a push. Best-effort: the push
/// itself has already succeeded.
pub(super) fn record_publication_receipt(
    work_tree: &Path,
    remote: &str,
    endpoint_path: &str,
    branch_name: Option<&str>,
    target: Option<&Hash>,
) {
    let (Some((owner, repo)), Some(branch), Some(target)) =
        (publication_identity(endpoint_path), branch_name, target)
    else {
        return;
    };
    let Ok(ctx) = crate::resolve::resolve(work_tree) else {
        return;
    };
    if let Err(error) = crate::work_state::record_checkout_push_success(
        &ctx.oak_dir,
        remote,
        owner,
        repo,
        branch,
        target.as_str(),
    ) {
        output::vlog(&format!(
            "push: could not save the pushed-head receipt: {error}"
        ));
    }
}

/// First push to a freshly-created repo: the push lands on the user's
/// personal/feature branch, but `main` stays empty. The web UI's Code tab and
/// any Pages site then look empty — which reads like the push silently
/// failed. Offer to land the work on main right here so the user doesn't have
/// to discover the squash-merge step on their own.
///
/// Call only after the checkout's remote, owner and repo name are saved: the
/// merge reads them from local metadata, and a first push saves them only
/// once it succeeds.
pub(super) async fn offer_land_on_main_after_first_push(
    repo: &SqliteRepository,
    work_tree: &Path,
    name: &str,
) -> Result<()> {
    let Some(branch) = repo
        .get_branch(name)
        .ok()
        .flatten()
        .filter(|branch| branch.parent_branch.as_deref() == Some("main"))
    else {
        return Ok(());
    };
    // Without a description the merge is named after the branch, and the
    // first line of the repository's history can't be changed later.
    let described = crate::crypt_state::readable(repo, branch.description)
        .is_some_and(|text| !text.trim().is_empty());
    // The merge resets the working tree, so it needs the workdir lock. If
    // another oak process already owns it — typically an `oak merge` that
    // initiated this very push — that process is about to merge itself, so
    // skip the offer entirely.
    let lock = crate::resolve::resolve(work_tree)
        .ok()
        .and_then(|ctx| crate::workdir_lock::WorkdirLock::acquire(&ctx.oak_dir).ok());
    if let Some(lock) = lock.filter(|_| is_interactive()) {
        let prompt = format!(
            "Land '{name}' on main now? Otherwise the repo will look empty in the web UI until you run `oak merge`."
        );
        let confirm = Confirm::new()
            .with_prompt(prompt)
            .default(true)
            .interact()
            .unwrap_or(false);
        if confirm {
            if !described {
                let text: String = Input::new()
                    .with_prompt("Describe it (the first line of main's history)")
                    .default("Initial commit".to_string())
                    .interact_text()
                    .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
                crate::commands::branch::edit_current_branch(work_tree, &text).await?;
            }
            crate::commands::merge::merge_to_main_via_server(&lock, repo, work_tree, name, false)
                .await?;
            crate::commands::worktree::suggest_removal(work_tree);
        }
    } else if !is_interactive() {
        if !described {
            output::info(
                "Describe this branch with `oak desc \"...\"`: that becomes its line in main's history.",
            );
        }
        output::info(
            "Run `oak merge` to land this on main, or the repo will look empty in the web UI.",
        );
    }
    Ok(())
}

/// Whether stdin is a TTY — used to skip interactive prompts in scripted
/// pushes so they don't hang waiting for input.
pub(super) fn is_interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// The name the server now has for `branch`, which it no longer knows, when
/// someone renamed it since this checkout last pulled.
pub(crate) async fn renamed_on_server(
    repo: &SqliteRepository,
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    branch: &str,
    api_key: Option<&str>,
) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Renames {
        #[serde(default)]
        renames: Vec<oak_core::protocol::BranchRenameData>,
    }
    let applied = repo
        .get_metadata(MetadataKey::LastRenameId)?
        .unwrap_or_else(|| "0".to_string());
    // A pull of a branch the server doesn't have carries only the renames.
    let response = with_auth(
        client
            .get(format!("{remote}/api/{endpoint_path}/pull"))
            .query(&[("branch_name", branch), ("since_rename_id", &applied)]),
        api_key,
    )
    .send()
    .await
    .map_err(|e| OakError::Http(e.to_string()))?;
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    let body: Renames = response
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    let mut name = branch;
    for rename in &body.renames {
        if rename.old_name == name {
            name = &rename.new_name;
        }
    }
    Ok((name != branch).then(|| name.to_string()))
}

/// Refuse to push a branch the server no longer has because it was renamed:
/// the push would bring the old name back beside the new one, and the next
/// pull would then rename this branch onto a head it doesn't extend.
///
/// Asked only of a branch with more than one commit of its own, so the first
/// push of an ordinary new branch costs no extra request, and nor do the first
/// pushes of a new repository. A failed lookup never blocks the push.
pub(super) async fn refuse_renamed_branch(
    repo: &SqliteRepository,
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    branch: &str,
    api_key: Option<&str>,
) -> Result<()> {
    // A repository with nothing on main yet: its first pushes.
    if repo.get_branch_head(oak_core::DEFAULT_BRANCH)?.is_none() {
        return Ok(());
    }
    let Some(tip) = repo.get_branch_head(branch)? else {
        return Ok(());
    };
    let Some(parent) = repo
        .get_commit_links(&tip)?
        .and_then(|commit| commit.parent_hash)
    else {
        return Ok(());
    };
    if repo
        .get_commit(&parent)?
        .is_some_and(|commit| commit.branch_name == oak_core::DEFAULT_BRANCH)
    {
        return Ok(());
    }
    match renamed_on_server(repo, client, remote, endpoint_path, branch, api_key).await {
        Ok(Some(new_name)) if repo.get_branch(&new_name)?.is_none() => {
            Err(OakError::BranchRenamedOnServer {
                old_name: branch.to_string(),
                new_name,
            })
        }
        Ok(_) => Ok(()),
        Err(error) => {
            output::vlog(&format!("push: could not check for a rename: {error}"));
            Ok(())
        }
    }
}

/// Invariant 3: the server's branch head isn't in local history. Fetch it;
/// when it's just a moved seed (a `main` commit — the remote branch has no
/// real work of its own), re-parent the branch onto it and let the push
/// continue in this same invocation, printing exactly one info line. When
/// the remote branch holds real foreign commits — or anything about the
/// self-heal can't be established — fail with `oak pull` as the single
/// instruction (pull now converges instead of dead-ending).
pub(super) async fn self_heal_diverged_push(
    repo: &SqliteRepository,
    work_tree: &Path,
    remote: &str,
    endpoint_path: &str,
    branch_name: Option<&str>,
    api_key: Option<&str>,
) -> Result<()> {
    let Some(branch) = branch_name.filter(|b| *b != "main") else {
        return Err(OakError::RemoteCommitsNotInLocalHistory);
    };
    let Some((owner, repo_name)) = endpoint_path.split_once('/') else {
        return Err(OakError::RemoteCommitsNotInLocalHistory);
    };

    // Probe dirtiness BEFORE any pointer moves: the probe compares the
    // working tree against the current head.
    let worktree_clean =
        crate::commands::commit::worktree_is_clean_without_storing_blobs(repo, work_tree)
            .unwrap_or(false);
    if !worktree_clean {
        // A re-parent changes the base of every working-tree file. Carrying
        // dirty bytes unchanged can make the next commit revert main's work.
        return Err(OakError::RemoteCommitsNotInLocalHistory);
    }

    let check = match crate::commands::sync::prepare_reparent(
        repo, remote, owner, repo_name, branch, api_key,
    )
    .await
    {
        Ok(check) => check,
        Err(e) => {
            // Older server without /commits/info, network blip, …: we
            // can't establish that the heal is safe. Keep the actionable
            // error; `oak pull` converges.
            output::vlog(&format!("push: re-parent self-heal unavailable ({e})"));
            return Err(OakError::RemoteCommitsNotInLocalHistory);
        }
    };

    match check {
        // Raced: the head landed locally in the meantime — push proceeds.
        crate::commands::sync::ReparentCheck::AlreadyAnchored => Ok(()),
        // The remote is simply ahead of this checkout: nothing to heal on
        // push; `oak pull` fast-forwards.
        crate::commands::sync::ReparentCheck::RemoteContainsTip { .. } => {
            Err(OakError::RemoteCommitsNotInLocalHistory)
        }
        crate::commands::sync::ReparentCheck::Ready(plan) => {
            // Real foreign commits on the remote branch, or overlapping
            // edits: not trivially safe — one instruction, `oak pull`.
            if plan.seed_branch_name == branch || plan.conflict_count() > 0 {
                return Err(OakError::RemoteCommitsNotInLocalHistory);
            }
            // The overlay can change worktree content (paths main changed),
            // so a CLEAN tree must be reset to it — which needs the workdir
            // lock. When someone else holds it (e.g. the commit or merge
            // flow that initiated this push), bail with the actionable
            // error rather than leave a clean tree silently out of sync
            // with its new head; the next standalone `oak push` or
            // `oak pull` heals fully. Dirty trees were deferred above.
            let lock = crate::resolve::resolve(work_tree)
                .ok()
                .and_then(|ctx| crate::workdir_lock::WorkdirLock::acquire(&ctx.oak_dir).ok());
            if lock.is_none()
                || !crate::commands::commit::worktree_is_clean_without_storing_blobs(
                    repo, work_tree,
                )
                .unwrap_or(false)
            {
                // Preparation awaits network I/O. Recheck while holding the
                // lock so work saved during that wait is never reset away.
                output::vlog("push: self-heal needs a locked, still-clean worktree; deferring");
                return Err(OakError::RemoteCommitsNotInLocalHistory);
            }
            crate::commands::sync::complete_reparent(
                lock.as_ref(),
                repo,
                work_tree,
                branch,
                &plan,
                worktree_clean,
            )?;
            let line = format!(
                "re-parented onto {}@{} (main advanced since this branch was created)",
                plan.seed_branch_name,
                plan.seed.short()
            );
            if quiet_stdout() {
                output::print_line(&line);
            } else {
                output::info(&line);
            }
            Ok(())
        }
    }
}

/// GET `/api/{endpoint}/branches/{branch}` and pull out the head hash.
/// Returns `None` on 404 (branch doesn't exist on the server yet).
/// Used by the bootstrap loop to drive iteration progress without
/// duplicating the per-branch GET that `push_async_with_endpoint`
/// already does internally, and by `oak switch` to resolve the head of a
/// remote branch that has no commits of its own.
pub(crate) async fn fetch_remote_branch_head(
    client: &reqwest::Client,
    remote: &str,
    endpoint_path: &str,
    branch: &str,
    api_key: Option<&str>,
) -> Result<Option<Hash>> {
    let resp = with_auth(
        client.get(format!(
            "{remote}/api/{endpoint_path}/branches/{}",
            crate::commands::branch_api_segment(branch)
        )),
        api_key,
    )
    .send()
    .await
    .map_err(|e| OakError::Http(e.to_string()))?;

    if resp.status().is_success() {
        let body: BranchHeadResponse = resp
            .json()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        Ok(body.head.map(Hash))
    } else if resp.status().as_u16() == 404 {
        Ok(None)
    } else {
        Err(crate::http::server_error(resp).await)
    }
}

#[derive(Deserialize)]
pub(super) struct OrganizationItem {
    pub(super) slug: String,
    pub(super) role: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct OrganizationListResp {
    pub(super) organizations: Vec<OrganizationItem>,
}

/// Non-interactive first-push linking from `--repo ORG/REPO` (or `OAK_REPO`).
/// Parses and validates the provisional spec without changing local linkage. Lets
/// the downstream push auto-create the repo on the server when it 404s. ORG
/// must already be an organization slug you can push to.
pub(super) fn parse_remote_identity(spec: &str) -> Result<(String, String)> {
    let (owner, name) = crate::commands::parse_owner_repo(spec).map_err(|err| {
        OakError::InvalidArgument(format!(
            "Invalid --repo value '{spec}'. Use ORG/REPO. {err}"
        ))
    })?;

    Ok((owner, name))
}

/// Interactive first-push setup: pick or create an organization, choose a repo
/// name, returning a provisional identity without changing local linkage. The downstream
/// push flow auto-creates the repo on the server when it 404s.
pub(super) async fn setup_remote_identity(
    repo: &SqliteRepository,
    remote: &str,
    api_key: Option<&str>,
) -> Result<(String, String)> {
    // No TTY → the org picker below would hang. Fail with the exact flag to
    // re-run with, so scripted / agent pushes get an actionable error instead
    // of a stuck prompt.
    if !is_interactive() {
        return Err(OakError::RepoNotLinked(format!(
            "This repository isn't linked to a remote, and there's no terminal for the \
             interactive org picker. Re-run with `oak push --repo <org>/<repo>` (or set \
             OAK_REPO=<org>/<repo>), where <org> is an existing organization slug on \
             {remote}. Create the org first on {remote} if you don't have one yet."
        )));
    }

    output::blank();
    output::header("This repository isn't linked to a remote yet");
    output::info(&format!(
        "Pick an organization on {remote} to push to. The repository will be created there."
    ));
    output::blank();

    let proceed = Confirm::new()
        .with_prompt("Configure remote organization and repo name?")
        .default(true)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    if !proceed {
        return Err(OakError::Server(
            "Push cancelled. Run `oak push` again to configure the remote, or `oak clone` to pick an existing repo.".to_string(),
        ));
    }

    // `api_key` was already resolved for this remote (process override, then
    // the origin-bound repository key, then the stored login).
    let token = api_key
        .map(String::from)
        .or_else(|| crate::commands::credentials::effective_token(remote));
    let token = match token {
        Some(t) => t,
        None => {
            output::blank();
            output::info(&format!("You're not logged in to {remote}."));
            let login_now = Confirm::new()
                .with_prompt("Log in now?")
                .default(true)
                .interact()
                .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
            if !login_now {
                return Err(OakError::Server(format!(
                    "Authentication required to push a new repo. Run `oak login --server {remote}` and try again."
                )));
            }
            crate::commands::login::login_and_save(remote).await?;
            crate::commands::credentials::effective_token(remote).ok_or_else(|| {
                OakError::Server(
                    "Login completed but no credential was saved. Try `oak login` again."
                        .to_string(),
                )
            })?
        }
    };

    let client = crate::http::api_client();
    let resp = client
        .get(format!("{remote}/api/orgs"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(OakError::Server(format!(
            "Failed to fetch organizations: {}",
            crate::http::error_text(resp).await
        )));
    }
    let list: OrganizationListResp = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    let owner = if list.organizations.is_empty() {
        output::info("You don't belong to any organizations yet. Let's create one.");
        create_organization_interactive(&client, remote, &token).await?
    } else {
        let mut items: Vec<String> = list
            .organizations
            .iter()
            .map(|ws| {
                let role = ws
                    .role
                    .as_deref()
                    .map(|r| format!(" [{r}]"))
                    .unwrap_or_default();
                format!("{}{}", ws.slug, role)
            })
            .collect();
        items.push("+ Create new organization…".to_string());

        let idx = Select::new()
            .with_prompt("Organization")
            .items(&items)
            .default(0)
            .interact()
            .map_err(|e| OakError::Io(std::io::Error::other(e)))?;

        if idx == list.organizations.len() {
            create_organization_interactive(&client, remote, &token).await?
        } else {
            list.organizations[idx].slug.clone()
        }
    };

    let default_name = repo
        .get_metadata(MetadataKey::RepoName)?
        .unwrap_or_default();
    let name: String = Input::new()
        .with_prompt(format!("Repo name (under {owner})"))
        .with_initial_text(&default_name)
        .interact_text()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    let name = name.trim().to_string();
    if name.is_empty() || name.contains('/') || name.contains(' ') || name.contains('\\') {
        return Err(OakError::Server(
            "Repo name cannot be empty or contain spaces, '/', or '\\'".to_string(),
        ));
    }

    Ok((owner, name))
}

pub(super) async fn create_organization_interactive(
    client: &reqwest::Client,
    remote: &str,
    token: &str,
) -> Result<String> {
    let slug: String = Input::new()
        .with_prompt("New organization slug (lowercase, no spaces)")
        .interact_text()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    let slug = slug.trim().to_string();
    if slug.is_empty() || slug.contains('/') || slug.contains(' ') {
        return Err(OakError::Server(
            "Organization slug cannot be empty or contain spaces or '/'".to_string(),
        ));
    }

    let resp = client
        .post(format!("{remote}/api/orgs"))
        .header("authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({ "slug": slug }))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(OakError::Server(format!(
            "Failed to create organization: {}",
            crate::http::error_text(resp).await
        )));
    }

    output::success(&format!("Created organization '{slug}'"));
    Ok(slug)
}
