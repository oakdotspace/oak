//! Server-side squash-merge execution, receipt validation, and post-merge branch rotation.

use std::path::Path;

use oak_core::push_refusal::PushRefusal;
use oak_core::{
    BranchStatus, Hash, MergeRefusal, MetadataKey, OakError, Repository, Result, SqliteRepository,
};
use serde::{Deserialize, Serialize};

use super::reconcile::{
    apply_remote_merge_reconcile, main_history_contains_merge_parent, plan_remote_merge_reconcile,
    print_remote_merge_reconcile, RemoteMergeReconcileScope,
};
use crate::commands::{self, access, credentials, init, merge_tree, push, sync};
use crate::output;
use crate::workdir_lock::WorkdirLock;

/// Push the current branch before a server-side squash-merge, so the server
/// merges the tip we actually have. Pushing also guarantees the server's
/// branch head equals the local one on return: the push protocol CAS-checks
/// the expected branch head and errors on divergence, and that error aborts
/// the merge.
/// Push the branch for `oak merge`, asking the server to merge it in the
/// same request. `Some` is the merge's answer; `None` means the caller
/// still has to merge (see [`push::push_and_merge_async`]).
pub(super) async fn push_branch_for_merge(
    ctx: &crate::resolve::RepoContext,
    branch_name: &str,
    suppress_result: bool,
) -> Result<Option<MergeReply>> {
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let remote = repo.get_metadata(MetadataKey::RemoteUrl)?.ok_or_else(|| {
        OakError::Server(
            "Repository has no remote configured. Run `oak push` to link it to a server."
                .to_string(),
        )
    })?;
    let owner = repo.get_metadata(MetadataKey::RepoOwner)?.ok_or_else(|| {
        OakError::Server(
            "Repository isn't linked to an organization yet. Run `oak push` first.".to_string(),
        )
    })?;
    let repo_name = repo.get_metadata(MetadataKey::RepoName)?.ok_or_else(|| {
        OakError::Server(
            "Repository metadata missing repo name; re-clone with `oak clone <org>/<repo>`."
                .to_string(),
        )
    })?;
    let api_key = credentials::effective_token_for_repository(&remote, &repo);
    push::push_and_merge_async(
        &repo,
        &ctx.work_tree,
        &remote,
        &owner,
        &repo_name,
        branch_name,
        api_key.as_deref(),
        !suppress_result,
    )
    .await
}

#[derive(Deserialize, Serialize)]
pub(super) struct MergeResponse {
    pub(super) message: String,
    pub(super) commit_hash: String,
    // Shape of the squash commit the server just landed on `main`. Present
    // on current servers; absent (defaulted to None) when talking to an
    // older server, in which case the caller falls back to fetching main's
    // tree. See `try_ingest_merged_main`.
    #[serde(default)]
    pub(super) manifest_hash: Option<String>,
    #[serde(default)]
    pub(super) parent_hash: Option<String>,
    #[serde(default)]
    pub(super) merge_parent_hash: Option<String>,
    // The commit's other hashed fields, on servers that send them: with all
    // of them the commit is stored without asking `/commits/info`.
    #[serde(default)]
    pub(super) branch_name: Option<String>,
    #[serde(default)]
    pub(super) author: Option<String>,
    #[serde(default)]
    pub(super) timestamp: Option<chrono::DateTime<chrono::Utc>>,
}

/// The landed commit, rebuilt from the merge reply's fields and checked
/// against its hash. `None` when the reply lacks a field (an older server)
/// or the fields don't reproduce the hash.
pub(super) fn commit_from_merge_reply(
    merged: &MergeResponse,
    head_hash: &Hash,
) -> Option<oak_core::Commit> {
    oak_core::Commit::rehydrate_verified(
        head_hash,
        merged.branch_name.clone()?,
        merged.parent_hash.clone().map(Hash),
        merged.merge_parent_hash.clone().map(Hash),
        Hash(merged.manifest_hash.clone()?),
        merged.author.clone()?,
        Some(merged.message.clone()),
        Vec::new(),
        merged.timestamp?,
    )
    .ok()
}

#[derive(Serialize)]
struct MergeSuccessJson<'a> {
    schema_version: u32,
    branch: &'a str,
    merged: bool,
    parent: &'static str,
    #[serde(skip_serializing_if = "is_false")]
    recovered_already_closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_branch: Option<&'a str>,
    message: &'a str,
    commit_hash: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest_hash: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_hash: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_parent_hash: Option<&'a str>,
    /// The ownership boundaries the merged branch touched. Absent when the repo has no boundaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    impact: Option<access::ImpactJson>,
    recommended_next_commands: Vec<String>,
}

/// What is left to do once the branch is on main. The checkout is on a fresh
/// branch and ready for the next task; a worktree made for the merged one can
/// go.
fn after_merge_commands(root: &Path) -> Vec<String> {
    if !commands::worktree::is_worktree(root) {
        return Vec::new();
    }
    let quoted = |path: &Path| output::shell_quote(&path.display().to_string());
    vec![
        format!("cd {}", quoted(&commands::worktree::home_checkout(root))),
        format!("oak worktree remove {}", quoted(root)),
    ]
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub(super) fn validate_merge_receipt(
    merged: &MergeResponse,
    submitted_branch_head: Option<&Hash>,
    reconciliation_commands: &[String],
) -> Result<()> {
    let is_native_hash = |hash: &str| hash.len() == 64 && Hash::from_hex(hash).is_ok();
    let invalid = !is_native_hash(&merged.commit_hash)
        || merged
            .manifest_hash
            .as_deref()
            .is_some_and(|hash| !is_native_hash(hash))
        || merged
            .parent_hash
            .as_deref()
            .is_some_and(|hash| !is_native_hash(hash))
        || merged
            .merge_parent_hash
            .as_deref()
            .is_some_and(|hash| !is_native_hash(hash));
    let wrong_merge_parent = merged
        .merge_parent_hash
        .as_deref()
        .and_then(|hash| Hash::from_hex(hash).ok())
        .is_some_and(|acknowledged| {
            submitted_branch_head.is_some_and(|submitted| acknowledged != *submitted)
        });
    if invalid || wrong_merge_parent {
        return Err(crate::http::publication_unconfirmed(
            "merge publication",
            "the server returned a malformed or contradictory publication acknowledgement",
            reconciliation_commands.to_vec(),
        ));
    }
    Ok(())
}

pub(super) fn merge_publication_reconciliation_commands(branch_name: &str) -> Vec<String> {
    vec![push::publication_branch_reconciliation_command(branch_name)]
}

/// Squash-merge a branch onto `main` by delegating to the server. The
/// server is the only place `main` exists and is the only writer that
/// uses the branch description as the merge commit's message.
///
/// After the server merge lands, this also auto-syncs the new personal
/// branch to main's fresh HEAD: it pulls the squash commit and manifest
/// into local storage, points the new branch at that head, and resets
/// the working tree to match. Without this, the new local branch would
/// sit on the old branch tip — out of sync with main, unreachable from
/// `oak pull`, and effectively guaranteed to "conflict on the entire
/// file" on the next `oak sync` because the LCA finder couldn't locate
/// a common ancestor.
pub(crate) async fn merge_to_main_via_server(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    json: bool,
) -> Result<()> {
    merge_to_main_with_reply(lock, repo, root, branch_name, json, None).await
}

/// What the merge endpoint answered: read off the wire, or relayed by a
/// push-merge (`POST …/push-merge`), which merged in the same request as
/// the push.
#[derive(Debug)]
pub(crate) struct MergeReply {
    pub status: reqwest::StatusCode,
    /// The body, or why it couldn't be read.
    pub body: std::result::Result<Vec<u8>, String>,
}

/// [`merge_to_main_via_server`], or, with `relayed`, the rest of it once a
/// push-merge already merged: the reply is handled exactly as the merge
/// endpoint's own. `impact` is the blast radius when the caller already
/// read it (`--json`).
pub(crate) async fn merge_to_main_with_reply(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    json: bool,
    relayed: Option<(MergeReply, Option<access::ImpactJson>)>,
) -> Result<()> {
    let remote = repo.get_metadata(MetadataKey::RemoteUrl)?.ok_or_else(|| {
        OakError::Server(
            "Repository has no remote configured. Run `oak push` to link it to a server."
                .to_string(),
        )
    })?;
    let owner = repo.get_metadata(MetadataKey::RepoOwner)?.ok_or_else(|| {
        OakError::Server(
            "Repository isn't linked to an organization yet. Run `oak push` first.".to_string(),
        )
    })?;
    let repo_name = repo.get_metadata(MetadataKey::RepoName)?.ok_or_else(|| {
        OakError::Server(
            "Repository metadata missing repo name; re-clone with `oak clone <org>/<repo>`."
                .to_string(),
        )
    })?;

    let token = credentials::effective_token_for_repository(&remote, repo);

    // The server mounts repo routes directly under `/api` (no `repos/`
    // prefix). The trailing-slash trim
    // keeps a `https://oak.space/` remote from producing a `//api/...` URL.
    let url = format!(
        "{remote}/api/{owner}/{repo_name}/branches/{}/merge",
        commands::branch_api_segment(branch_name),
        remote = remote.trim_end_matches('/'),
    );

    let submitted_branch_head = repo.get_branch_head(branch_name)?;
    let reconciliation_commands = merge_publication_reconciliation_commands(branch_name);
    let (reply, impact) = match relayed {
        Some((reply, impact)) => (reply, impact),
        None => {
            // The blast radius, read before the merge retires the branch.
            let impact = if json {
                let paths =
                    access::merge_changed_paths(repo, root, branch_name).unwrap_or_default();
                access::impact_for(repo, &paths).await
            } else {
                None
            };
            // Nothing on the server holds a merge back, so the merge is a
            // single POST.
            let client = crate::http::api_client();
            let mut req = client.post(&url);
            if let Some(t) = &token {
                req = req.header("authorization", format!("Bearer {t}"));
            }
            let resp = crate::http::send_publication_request(
                req,
                Vec::new(),
                "merge publication",
                &reconciliation_commands,
            )
            .await?;
            let status = resp.status();
            let body = crate::http::bounded_publication_body(resp)
                .await
                .map_err(|error| error.to_string());
            (MergeReply { status, body }, impact)
        }
    };
    let status = reply.status;
    let on_branch = repo.get_current_branch_name()?.as_deref() == Some(branch_name);
    if status == reqwest::StatusCode::PRECONDITION_FAILED {
        // A refusal, not an ambiguous mutation outcome. Never render the
        // remote body: proxies and custom servers
        // may include private diagnostics in it.
        return Err(OakError::Server(format!(
            "Merge refused by the server: HTTP 412 Precondition Failed. Nothing was merged; \
             run `oak merge --dry-run --json` to see where '{branch_name}' stands, then retry `oak merge`."
        )));
    }

    if crate::http::publication_status_is_unconfirmed(status) {
        return Err(crate::http::publication_unconfirmed(
            "merge publication",
            format!("the server returned {status}"),
            reconciliation_commands,
        ));
    }
    if status == reqwest::StatusCode::CONFLICT {
        let body = reply.body.unwrap_or_default();
        let body = String::from_utf8_lossy(&body);
        // Git leads this repository's main: the server recorded the merge
        // for its git sync, which merges the branch's pull request in git.
        // Only the typed code is read, never the server's text.
        let requested_in_git = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("code")
                    .and_then(|c| c.as_str().map(str::to_string))
            })
            .as_deref()
            == Some("merge_requested_in_git");
        if requested_in_git {
            let wait = format!(
                "oak branch wait {} --json",
                output::shell_quote(branch_name)
            );
            if json {
                return output::print_json(&serde_json::json!({
                    "schema_version": 1,
                    "kind": "merge",
                    "branch": branch_name,
                    "merged": false,
                    "merge_requested": true,
                    "lands_through": "git",
                    "recommended_next_commands": [wait],
                }));
            }
            output::success(&format!(
                "Merge requested for '{branch_name}'. This repository's main follows a git repository, so the branch lands when its pull request is merged there; git's own checks and rules apply"
            ));
            output::item(&format!("To wait for it: {wait}"));
            return Ok(());
        }
        return Err(server_merge_conflict_error(
            branch_name,
            &body,
            on_branch,
            path_known_here(repo, branch_name),
        ));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(OakError::AuthRequired {
            remote: remote.to_string(),
            status: 401,
        });
    }
    if !status.is_success() {
        let body = reply.body.unwrap_or_default();
        let body = String::from_utf8_lossy(&body);
        // The server refuses to merge a branch it has already closed — merged
        // here earlier but the local row never caught up, merged in the web UI,
        // or landed by another agent — with `400 … is already closed`. The work
        // is already on main, so don't dead-end the user with an error: recover
        // the way `oak pull` does and switch them onto a fresh branch.
        if status == reqwest::StatusCode::BAD_REQUEST
            && body.to_lowercase().contains("already closed")
        {
            return recover_already_closed_branch(lock, repo, root, branch_name, json).await;
        }
        if let Some(refused) = merge_refusal(body.as_bytes(), branch_name, on_branch) {
            return Err(refused);
        }
        let changed = access::branch_changed_paths(repo, root).unwrap_or_default();
        let changed = changed.iter().map(String::as_str).filter(|_| on_branch);
        if let Some(reason) = push::known_refusal(body.as_bytes(), changed) {
            return Err(OakError::Server(format!(
                "Merge publication was rejected with {status}: {reason}"
            )));
        }
        return Err(OakError::Server(format!(
            "Merge publication was rejected with {status}; response body omitted to protect remote diagnostics"
        )));
    }

    let receipt = reply.body.map_err(|error| {
        crate::http::publication_unconfirmed(
            "merge publication",
            error,
            reconciliation_commands.clone(),
        )
    })?;
    let merged: MergeResponse = serde_json::from_slice(&receipt).map_err(|_| {
        crate::http::publication_unconfirmed(
            "merge publication",
            "the server returned a malformed publication receipt",
            reconciliation_commands.clone(),
        )
    })?;
    validate_merge_receipt(
        &merged,
        submitted_branch_head.as_ref(),
        &reconciliation_commands,
    )?;

    if !json {
        output::success(&format!("Merged '{branch_name}' onto main"));
        output::detail("commit", &merged.commit_hash);
        if let Some(subject) = compact_merge_message_subject(&merged.message) {
            output::detail("message", &subject);
        }
    }

    // The server closed the branch as part of the merge — mirror that
    // locally so `oak switch` matches server state.
    if let Err(e) = repo.update_branch_status(branch_name, BranchStatus::Closed) {
        output::warning(&format!(
            "Local branch state not updated (merge still succeeded on server): {e}"
        ));
    }

    // Bring the local copy of `main` up to the squash commit the server
    // just landed. The working tree we're holding is stale the moment the
    // merge returns, and storing the squash commit locally is what lets
    // the LCA finder behave correctly the next time a descendant runs
    // `oak pull`.
    //
    // Fast path: a clean merge of a branch that was up to date with main
    // produces a merged tree that is byte-for-byte the manifest this
    // branch already holds (content-addressing). When that manifest is
    // already in local storage we reconstruct main's new HEAD from the
    // merge response plus one metadata-only request for the fields the
    // server hashed — no blob fetches, no re-walking main's whole tree.
    //
    // Slow path: only when the merged manifest is new to us (main moved
    // under the branch, so the 3-way merge produced a tree we've never
    // stored) do we fetch it from the server. If that fetch fails (network
    // blip, server glitch), the merge still succeeded on the server, so we
    // warn and fall back to pinning the new branch at the old branch tip;
    // `oak pull` recovers once connectivity returns.
    let ingested =
        try_ingest_merged_main(repo, &merged, &remote, &owner, &repo_name, token.as_deref())
            .await?;
    let new_main_head = match ingested {
        Some(h) => Some(h),
        None => {
            match sync::fetch_parent_from_server(repo, "main", sync::AncestryNeed::Complete).await {
                Ok(Some(h)) => Some(h),
                Ok(None) => None,
                Err(e) => {
                    output::warning(&format!(
                        "Couldn't refresh main locally (merge succeeded on server): {e}"
                    ));
                    None
                }
            }
        }
    };

    // The branch's work is now on main, so retire it. Merging the branch
    // checked out here moves the user onto a fresh branch parented on main —
    // seeded at main's new HEAD when auto-sync produced one, otherwise at the
    // just-merged branch's tip (worktree left as-is). See
    // `switch_to_fresh_main_branch`.
    //
    // Merging any other branch leaves this checkout alone: its files belong to
    // the branch it is on. Moving it to main without them would show the merge
    // reversed as uncommitted edits, and the next commit would undo it on main.
    let new_branch_name = if repo.get_current_branch_name()?.as_deref() == Some(branch_name) {
        Some(switch_to_fresh_main_branch_with_output(
            lock,
            repo,
            root,
            branch_name,
            new_main_head,
            !json,
        )?)
    } else {
        let removed = repo.delete_branch(branch_name).is_ok();
        if !json {
            output::item(&format!(
                "branch '{branch_name}' {}; this checkout is unchanged",
                if removed { "removed" } else { "closed" },
            ));
        }
        None
    };

    if json {
        output::print_json(&MergeSuccessJson {
            schema_version: crate::work_state::SCHEMA_VERSION,
            branch: branch_name,
            merged: true,
            parent: oak_core::DEFAULT_BRANCH,
            recovered_already_closed: false,
            new_branch: new_branch_name.as_deref(),
            message: &merged.message,
            commit_hash: &merged.commit_hash,
            manifest_hash: merged.manifest_hash.as_deref(),
            parent_hash: merged.parent_hash.as_deref(),
            merge_parent_hash: merged.merge_parent_hash.as_deref(),
            impact,
            recommended_next_commands: if new_branch_name.is_some() {
                after_merge_commands(root)
            } else {
                Vec::new()
            },
        })?;
    }

    Ok(())
}

pub(super) fn compact_merge_message_subject(message: &str) -> Option<String> {
    let subject = message.lines().find(|line| !line.trim().is_empty())?.trim();
    const MAX_SUBJECT: usize = 120;
    if subject.len() <= MAX_SUBJECT {
        return Some(subject.to_string());
    }
    let mut end = MAX_SUBJECT;
    while !subject.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}...", &subject[..end]))
}

/// Retire `branch_name` and move the user onto a fresh personal branch
/// parented on main.
///
/// With `new_main_head` known (auto-sync after a server merge, or a successful
/// main refresh during recovery) the new branch seeds there and the working
/// tree is reset to match — a clean start in perfect sync with main. Without
/// it, the new branch seeds at the retired branch's own tip and the working
/// tree is left untouched, so nothing is silently discarded on the fallback
/// path.
#[cfg(test)]
pub(super) fn switch_to_fresh_main_branch(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    new_main_head: Option<Hash>,
) -> Result<String> {
    switch_to_fresh_main_branch_with_output(lock, repo, root, branch_name, new_main_head, true)
}

pub(super) fn switch_to_fresh_main_branch_with_output(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    new_main_head: Option<Hash>,
    human_output: bool,
) -> Result<String> {
    let new_branch_name = next_open_personal_branch_name(repo)?;
    let new_br = oak_core::Branch::new(new_branch_name.clone(), None, Some("main".to_string()));
    repo.store_branch(&new_br)?;

    let seed_head = if let Some(ref h) = new_main_head {
        Some(h.clone())
    } else {
        repo.get_branch_head(branch_name)?
    };
    // The reset below runs after the refs move to main's new head, so it is
    // recorded before they move: a process killed anywhere from here on
    // leaves a tree that recovery finishes (or, if the refs never moved,
    // leaves alone) instead of one that reads as edits reverting main.
    let reset_to = match &new_main_head {
        Some(head) => match repo.get_commit(head)? {
            Some(commit) => repo.get_manifest(&commit.manifest_hash)?,
            None => None,
        },
        None => None,
    };
    let worktree_update = match (&reset_to, &new_main_head) {
        (Some(manifest), Some(head)) => {
            let held_root = match repo.get_branch_head(branch_name)? {
                Some(old) => repo.get_commit(&old)?.map(|commit| commit.manifest_hash),
                None => None,
            };
            Some(merge_tree::begin_reset_after_refs(
                lock,
                root,
                repo,
                held_root.as_ref(),
                &manifest.hash,
                crate::worktree_update::Refs::on_branch(&new_branch_name, head),
            )?)
        }
        _ => None,
    };
    if let Some(ref head) = seed_head {
        repo.set_branch_head(&new_branch_name, head)?;
        // Move HEAD onto the new branch's tip too. `set_current_branch`
        // alone leaves HEAD pointing at the just-closed feature branch's
        // commit, so the next `oak commit` would parent off the wrong
        // commit (and `oak hash` would lie). Mirror `oak switch`, which
        // always pairs the current-branch update with a `set_head`.
        repo.set_head(head)?;
    }
    repo.set_current_branch(&new_branch_name)?;

    // Reset the working tree to main's new manifest, but only when
    // auto-sync gave us a head whose commit + manifest are now in
    // local storage. The reset writes every file in the manifest and
    // deletes anything outside it, so we must skip it on the fallback
    // path — otherwise we'd blow away the user's working tree based on
    // an unknown manifest.
    if let (Some(manifest), Some(reset)) = (&reset_to, worktree_update) {
        // A failure here leaves the record: the refs have moved, so the
        // tree must be finished before anything records it.
        reset.write(lock, root, repo, manifest)?;
    }

    // The branch's work landed on main — drop the local row entirely (the
    // server keeps the authoritative closed record; local commits stay,
    // branch_name is a soft label). Backends without delete support keep
    // the closed row from above.
    let removed = repo.delete_branch(branch_name).is_ok();

    if human_output {
        output::item(&format!(
            "branch '{branch_name}' {}, switched to new branch '{}{}{}'  (parented onto main)",
            if removed { "removed" } else { "closed" },
            output::colors::BOLD,
            new_branch_name,
            output::colors::RESET,
        ));
    }

    Ok(new_branch_name)
}

/// Recover from a server merge rejected because the branch is already closed.
///
/// A `400 … is already closed` means the branch's work is already on main: it
/// was merged here earlier (and the local row never caught up), merged in the
/// web UI, or landed by another agent. Rather than surface a hard error,
/// mirror `oak pull` — refresh main, retire the closed branch, and switch the
/// user onto a fresh branch parented on main.
///
/// Only the *current* branch triggers the switch; an explicit
/// `oak merge <other-branch>` for an already-closed branch just reports the
/// fact, since yanking the working tree out from under a branch the user isn't
/// standing on would be surprising. Closed also covers a branch abandoned
/// without merging, so "already merged" is said only when main shows it, and
/// otherwise the local branch and its commits stay.
pub(super) async fn recover_already_closed_branch(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    json: bool,
) -> Result<()> {
    let current_branch = repo.get_current_branch_name()?;
    if current_branch.as_deref() != Some(branch_name) {
        if !landed_on_main(repo, branch_name).await? {
            return Err(OakError::ClosedWithoutMerge(branch_name.to_string()));
        }
        // Best-effort: mirror the server's closed state and drop the stale row
        // so it stops cluttering `oak switch`. Don't move the user.
        let _ = repo.update_branch_status(branch_name, BranchStatus::Closed);
        let _ = repo.delete_branch(branch_name);
        if json {
            output::print_json(&MergeSuccessJson {
                schema_version: crate::work_state::SCHEMA_VERSION,
                branch: branch_name,
                merged: false,
                parent: oak_core::DEFAULT_BRANCH,
                recovered_already_closed: true,
                new_branch: None,
                message: "Branch is already merged onto main.",
                commit_hash: "",
                manifest_hash: None,
                parent_hash: None,
                merge_parent_hash: None,
                impact: None,
                recommended_next_commands: after_merge_commands(root),
            })?;
        } else {
            output::success(&format!(
                "Branch '{branch_name}' is already merged onto main; nothing to do."
            ));
        }
        return Ok(());
    }

    // Refresh main so its history carries the squash commit whose
    // `merge_parent_hash` points at this branch's tip — the ancestry the
    // reconcile uses to prove the branch landed and to reset the worktree. We
    // want the side effect (main's commits in local storage), not the returned
    // head. (Don't mark the branch closed yet: the reconcile plan treats a
    // closed current branch as a no-op.)
    if let Err(e) = sync::fetch_parent_from_server(repo, "main", sync::AncestryNeed::Complete).await
    {
        if !json {
            output::warning(&format!("Couldn't refresh main locally: {e}"));
        }
    }

    // Preferred path: reconcile exactly like `oak pull`. It only resets the
    // working tree to main once it can prove from main's history that this
    // branch landed there, so it's safe even if the branch was closed without
    // merging. The merge flow already rejected a dirty tree, so a reset here
    // can't clobber uncommitted work.
    if let Some(plan) = plan_remote_merge_reconcile(repo, RemoteMergeReconcileScope::CurrentBranch)?
    {
        if let Some(reconciled) = apply_remote_merge_reconcile(lock, repo, root, true, plan)? {
            if json {
                output::print_json(&MergeSuccessJson {
                    schema_version: crate::work_state::SCHEMA_VERSION,
                    branch: branch_name,
                    merged: false,
                    parent: oak_core::DEFAULT_BRANCH,
                    recovered_already_closed: true,
                    new_branch: Some(&reconciled.new_branch),
                    message: "Branch was already merged onto main.",
                    commit_hash: "",
                    manifest_hash: None,
                    parent_hash: None,
                    merge_parent_hash: None,
                    impact: None,
                    recommended_next_commands: after_merge_commands(root),
                })?;
            } else {
                print_remote_merge_reconcile(&reconciled);
            }
            return Ok(());
        }
    }

    // Fallback: main's local history doesn't prove the squash landed (an older
    // server, a closed-but-unmerged branch, or the refresh above failed). Still
    // honor the intent — get the user off the dead branch onto a fresh one
    // parented on main — but seed at the branch's own tip and leave the working
    // tree untouched so nothing is discarded.
    let _ = repo.update_branch_status(branch_name, BranchStatus::Closed);
    if !json {
        output::info(&format!(
            "Branch '{branch_name}' is already closed on the server; switching you to a fresh branch."
        ));
    }
    let new_branch_name =
        switch_to_fresh_main_branch_with_output(lock, repo, root, branch_name, None, !json)?;
    if json {
        output::print_json(&MergeSuccessJson {
            schema_version: crate::work_state::SCHEMA_VERSION,
            branch: branch_name,
            merged: false,
            parent: oak_core::DEFAULT_BRANCH,
            recovered_already_closed: true,
            new_branch: Some(&new_branch_name),
            message: "Branch is already closed on the server.",
            commit_hash: "",
            manifest_hash: None,
            parent_hash: None,
            merge_parent_hash: None,
            impact: None,
            recommended_next_commands: after_merge_commands(root),
        })?;
    }
    Ok(())
}

/// Whether main's history, refreshed from the server, has the squash commit of
/// `branch_name`, by its head there or here.
async fn landed_on_main(repo: &dyn Repository, branch_name: &str) -> Result<bool> {
    let Some(main) =
        sync::fetch_parent_from_server(repo, "main", sync::AncestryNeed::Complete).await?
    else {
        return Ok(false);
    };
    let mut heads: Vec<Hash> = repo.get_branch_head(branch_name)?.into_iter().collect();
    if let Some(remote) = repo.get_metadata(MetadataKey::RemoteUrl)? {
        let (owner, repo_name) = commands::read_repo_identity(repo)?;
        let token = credentials::effective_token_for_repository(&remote, repo);
        heads.extend(
            push::fetch_remote_branch_head(
                &crate::http::api_client(),
                remote.trim_end_matches('/'),
                &format!("{owner}/{repo_name}"),
                branch_name,
                token.as_deref(),
            )
            .await?,
        );
    }
    for head in heads {
        if main_history_contains_merge_parent(repo, &main, &head)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The refusal of a merge the server gave a reason for, when it has its own
/// next step: a key that can't merge, or nothing to merge. Read from the
/// known reasons only ([`PushRefusal`]), and said in our own words.
/// `on_branch`: the checkout is on `branch`.
pub(crate) fn merge_refusal(body: &[u8], branch: &str, on_branch: bool) -> Option<OakError> {
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    match PushRefusal::from_message(body.get("error")?.as_str()?)? {
        PushRefusal::GrantedKey { .. } | PushRefusal::OrgAgentKey { .. } => {}
        PushRefusal::MissingScope { scope, .. } if scope == "merge" => {}
        PushRefusal::NothingToMerge { .. } | PushRefusal::NoCommitsToMerge { .. } => {
            return Some(OakError::MergeRefused {
                reason: MergeRefusal::NothingToMerge,
                message: format!(
                    "Nothing to merge: '{branch}' has no changes from main. \
                     Commit some with `oak commit` first."
                ),
                paths: Vec::new(),
                next_commands: vec!["oak status --json".to_string()],
            });
        }
        _ => return None,
    }
    // The other branch is on the server already.
    let (how, next_commands) = if on_branch {
        (
            "run `oak push`, then `oak ready`".to_string(),
            vec![
                "oak push --json".to_string(),
                "oak ready --json".to_string(),
            ],
        )
    } else {
        let ready = format!("oak ready {}", output::shell_quote(branch));
        (format!("run `{ready}`"), vec![format!("{ready} --json")])
    };
    Some(OakError::MergeRefused {
        reason: MergeRefusal::KeyCannotMerge,
        message: format!(
            "This key can push but not merge, so '{branch}' was not merged. \
             To leave it for a person to merge, {how}."
        ),
        paths: Vec::new(),
        next_commands,
    })
}

/// A squash merge the server refused over its state (HTTP 409): a conflict,
/// or `main` or the branch moving meanwhile. The server lists a conflict's
/// paths in `conflict_paths`, or in its message ("… on both branches: a, b").
/// Only a path `known` here is repeated, since the rest of the response isn't
/// checked against anything local.
/// Anything that doesn't match the server's envelope (a proxy error page,
/// an older server) falls back to status-only rendering so arbitrary remote
/// text cannot disclose private diagnostics.
pub(super) fn server_merge_conflict_error(
    branch_name: &str,
    body: &str,
    on_branch: bool,
    known: impl Fn(&str) -> bool,
) -> OakError {
    #[derive(serde::Deserialize)]
    struct ConflictBody {
        error: String,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        conflict_paths: Vec<String>,
    }

    let Ok(parsed) = serde_json::from_str::<ConflictBody>(body.trim()) else {
        return OakError::Server("Merge failed: HTTP 409 Conflict".to_string());
    };

    if let Some(PushRefusal::FolderTaken { path, branch }) =
        PushRefusal::from_message(&parsed.error)
    {
        let folder = if path == "/" {
            "this repository".to_string()
        } else if known(&path) {
            format!("'{path}'")
        } else {
            "a folder in this branch".to_string()
        };
        return OakError::Server(format!(
            "Not merged. {}",
            crate::commands::push::folder_taken(&folder, branch.as_deref())
        ));
    }

    let paths = if parsed.conflict_paths.is_empty() {
        parsed
            .error
            .rsplit_once("both branches: ")
            .map(|(_, list)| list.split(", ").map(str::to_string).collect())
            .unwrap_or_default()
    } else {
        parsed.conflict_paths
    };
    if paths.is_empty() {
        let moved = match parsed.code.as_deref() {
            Some("main_moved") => "main",
            Some("branch_moved") => branch_name,
            _ => return OakError::Server("Merge failed: HTTP 409 Conflict".to_string()),
        };
        return OakError::Server(format!(
            "'{moved}' got new commits while this was merging, and nothing was merged. \
             Run the merge again"
        ));
    }

    let count = paths.len();
    let paths: Vec<String> = paths.into_iter().filter(|path| known(path)).collect();
    let named = if paths.is_empty() {
        String::new()
    } else {
        format!(
            ": {}",
            super::super::merge_safety::bounded_path_list(&paths)
        )
    };
    let mut next_commands = vec![
        "oak pull --json".to_string(),
        "oak conflict status --json".to_string(),
        "oak pull --continue".to_string(),
        "oak merge --json".to_string(),
    ];
    let switch = if on_branch {
        String::new()
    } else {
        let switch = format!("oak switch {}", output::shell_quote(branch_name));
        next_commands.insert(0, switch.clone());
        format!("`{switch}`, then ")
    };
    OakError::MergeRefused {
        reason: MergeRefusal::Conflicts,
        message: format!(
            "Merge conflict: '{branch_name}' and main both changed {count} file(s){named}. \
             Nothing was merged. Run {switch}`oak pull` to merge main into the branch and \
             resolve them, then `oak merge` again."
        ),
        paths,
        next_commands,
    }
}

/// Whether `branch`'s snapshot or main's, as stored here, has the path.
fn path_known_here(repo: &dyn Repository, branch: &str) -> impl Fn(&str) -> bool {
    let snapshots: Vec<_> = [branch, oak_core::DEFAULT_BRANCH]
        .into_iter()
        .filter_map(|name| {
            let head = repo.get_branch_head(name).ok()??;
            commands::review::manifest_for_head(repo, Some(&head)).ok()
        })
        .collect();
    move |path| {
        snapshots
            .iter()
            .any(|manifest| manifest.entries.iter().any(|entry| entry.path == path))
    }
}

/// Reconstruct `main`'s new HEAD locally from a merge response, without
/// re-walking main's tree, when we already have the merged snapshot.
///
/// The merge response carries the squash commit's hashes. When its
/// manifest is already in local storage — true whenever the merged tree
/// equals a manifest we've stored, i.e. the usual clean merge of an
/// up-to-date branch — we can store the `main` commit row, ensure the
/// `main` branch row, and point it at the new head. By our storage
/// invariant a manifest is only ever stored after the blobs it references,
/// so holding the manifest means we hold the content too: no blob fetch,
/// no tree walk.
///
/// The response does not carry the author or timestamp the server hashed,
/// so the row comes from one metadata-only `/commits/info` request and is
/// stored only after `Commit::rehydrate_verified` proves it reproduces the
/// server's hash, as [`sync::fetch_parent_from_server`] does. Older
/// binaries stored a placeholder author and the client's clock here, which
/// left a row `oak doctor file` reports as corrupt.
///
/// Returns `Some(head)` when the fast path applied, or `None` when the
/// caller should fall back to fetching main from the server: the merged
/// manifest is new to us (main moved under the branch), the response came
/// from an older server that didn't send the manifest hash, or the server
/// couldn't describe the commit with fields that verify.
pub(super) async fn try_ingest_merged_main(
    repo: &dyn Repository,
    merged: &MergeResponse,
    remote: &str,
    owner: &str,
    repo_name: &str,
    api_key: Option<&str>,
) -> Result<Option<Hash>> {
    let Some(manifest_hash) = merged.manifest_hash.as_ref() else {
        return Ok(None);
    };
    let manifest_hash = Hash(manifest_hash.clone());
    if !repo.has_manifest(&manifest_hash)? {
        return Ok(None);
    }

    let head_hash = Hash(merged.commit_hash.clone());
    // Idempotent: a retry that already stored a verifying row just re-points
    // the branch row below.
    let stored = repo.get_commit(&head_hash)?;
    if stored.is_none_or(|commit| commit.verify_fields().is_err()) {
        let mut commit = match commit_from_merge_reply(merged, &head_hash) {
            Some(commit) => commit,
            None => {
                let client = crate::http::api_client();
                let Some(commit) = sync::fetch_verified_commit(
                    &client,
                    remote.trim_end_matches('/'),
                    owner,
                    repo_name,
                    &head_hash,
                    api_key,
                )
                .await
                else {
                    return Ok(None);
                };
                commit
            }
        };
        if commit.manifest_hash != manifest_hash {
            return Ok(None);
        }
        if commit.files.is_empty() {
            commit.files =
                sync::files_for_remote_commit(repo, commit.parent_hash.as_ref(), &manifest_hash)?;
        }
        sync::store_verified_commit(repo, &commit)?;
    }

    if repo.get_branch("main")?.is_none() {
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))?;
    }
    repo.set_branch_head("main", &head_hash)?;
    Ok(Some(head_hash))
}

/// Pick a name for a fresh personal branch that doesn't collide with any
/// existing branch row. Tries the author-derived default first, then
/// appends `-2`, `-3`, ... If everything up to `-99` is taken (vanishingly
/// unlikely), falls back to a timestamp suffix.
pub(crate) fn next_open_personal_branch_name(repo: &dyn Repository) -> Result<String> {
    let base = init::default_local_branch_name();
    if repo.get_branch(&base)?.is_none() {
        return Ok(base);
    }
    for n in 2..100 {
        let candidate = format!("{base}-{n}");
        if repo.get_branch(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    Ok(format!("{base}-{}", chrono::Utc::now().timestamp()))
}
