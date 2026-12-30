use std::path::Path;

use oak_core::{BranchStatus, MetadataKey, OakError, Repository, Result};
use serde::Serialize;

use crate::output;

#[derive(Debug, Serialize)]
pub struct FinishJson {
    pub schema_version: u32,
    pub context: String,
    pub branch: String,
    pub branch_description: String,
    pub phase: String,
    pub completed_phases: Vec<String>,
    pub pending_phases: Vec<String>,
    pub retry_command: Option<String>,
    pub manual_recovery_commands: Vec<String>,
    pub branch_url: Option<String>,
    pub head_before: Option<String>,
    pub head_after: Option<String>,
    pub committed: bool,
    pub pushed: bool,
    pub description_synced: bool,
    pub unpushed_before: usize,
    pub unpushed_after: usize,
    /// Whether the branch is now marked ready to merge at `head_after`
    /// (`oak ready`). False when the server couldn't mark it; the reason is
    /// in `ready_error` and `oak ready` retries.
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_error: Option<String>,
    /// The ownership boundaries the branch touches. Absent when the repo has no boundaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact: Option<super::access::ImpactJson>,
    /// Whether the finished branch still merges into its parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_check: Option<super::merge_check::MergeCheckJson>,
    /// Finishing in a worktree made by `oak start` deletes it once
    /// everything is published; this says whether it did. Absent in an
    /// ordinary checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<super::worktree::FinishedWorktreeJson>,
    pub recommended_next_commands: Vec<String>,
}

/// `description` is the new one; without it the branch keeps its own.
pub async fn run(path: &Path, description: Option<&str>, keep_worktree: bool) -> Result<()> {
    let root = crate::resolve::resolve(path)?.work_tree;
    let on_git = super::git_remote::of(path).is_some();
    let mut finished = run_inner(path, description).await?;
    if let Some(check) = &finished.merge_check {
        check.report(&finished.branch);
    }
    clean_up_worktree(&root, &mut finished, keep_worktree).await;
    if let Some(worktree) = &finished.worktree {
        if worktree.removed {
            output::item(&format!("Removed the worktree {}", worktree.path));
        } else if let Some(reason) = &worktree.kept_reason {
            output::item(&format!("Kept the worktree {} ({reason})", worktree.path));
        }
    }
    if let Some(next) = next_step(&finished, on_git) {
        output::item(&format!("Next: {next}"));
    }
    Ok(())
}

/// What to run after a finish: back to the checkout the worktree was made
/// from, when it is gone, and the merge, when the branch has work to land.
/// Conflicts have their own advice, already printed, and a pull request on a
/// git host is merged there.
fn next_step(finished: &FinishJson, on_git: bool) -> Option<String> {
    let removed = finished.worktree.as_ref().filter(|w| w.removed);
    let home = removed.and_then(|worktree| worktree.home.as_ref());
    let conflicts = finished
        .merge_check
        .as_ref()
        .is_some_and(|check| check.has_conflicts());
    let to_merge = !on_git
        && finished.head_after.is_some()
        && (finished.committed || finished.unpushed_before > 0)
        && !conflicts;
    let merge = to_merge.then(|| match removed {
        Some(_) => format!("oak merge {}", output::shell_quote(&finished.branch)),
        None => "oak merge".to_string(),
    });
    let cd = home.map(|home| format!("cd {}", output::shell_quote(home)));
    match (cd, merge) {
        (Some(cd), Some(merge)) => Some(format!("{cd} && {merge}")),
        (cd, merge) => cd.or(merge),
    }
}

pub async fn run_json(
    path: &Path,
    description: Option<&str>,
    keep_worktree: bool,
) -> Result<FinishJson> {
    let root = crate::resolve::resolve(path)?.work_tree;
    output::begin_capture();
    let result = run_inner(path, description).await;
    let _captured = output::end_capture();
    let mut finished = result?;
    clean_up_worktree(&root, &mut finished, keep_worktree).await;
    Ok(finished)
}

/// After a complete finish in a worktree: delete it, unless asked to keep
/// it, the branch conflicts with main (resolving that needs the checkout),
/// or it went to a git host. Runs once `run_inner` has dropped its database handles.
async fn clean_up_worktree(root: &Path, finished: &mut FinishJson, keep_worktree: bool) {
    let conflicts = finished
        .merge_check
        .as_ref()
        .is_some_and(|check| check.status == super::merge_check::STATUS_CONFLICTS);
    let keep = if keep_worktree {
        Some("keep_worktree")
    } else if conflicts {
        Some("merge_conflicts")
    } else if finished.description_synced && super::git_remote::of(root).is_some() {
        // The branch is on a git host, which can't give the Oak branch back
        // for changes a review asks for.
        Some(match finished.branch_url {
            Some(_) => "pull_request_open",
            None => "pushed_to_git",
        })
    } else {
        None
    };
    finished.worktree = super::worktree::finish_cleanup(root, &finished.branch, keep).await;
    if let Some(worktree) = &finished.worktree {
        if worktree.removed {
            if let Some(home) = &worktree.home {
                finished
                    .recommended_next_commands
                    .push(format!("cd {}", output::shell_quote(home)));
            }
        }
    }
}

struct FinishRemotePreflight {
    remote: String,
    owner: String,
    repo_name: String,
    persist_remote: bool,
}

async fn run_inner(path: &Path, new_description: Option<&str>) -> Result<FinishJson> {
    if new_description.is_some_and(|description| description.trim().is_empty()) {
        return Err(finish_preflight_error(
            oak_core::FinishBlocker::InvalidDescription,
            "oak finish requires a non-empty --desc or --desc-file",
            Some("oak finish --desc-file <file> --json".to_string()),
            &["oak status --json"],
        ));
    }

    let ctx = crate::resolve::resolve(path)?;
    // Before the description is staged: finishing would commit a tree an
    // interrupted update left half-written.
    crate::worktree_update::refuse_if_pending(&ctx.oak_dir)?;
    if crate::paused_pull::is_here(&ctx.oak_dir)? {
        return Err(finish_preflight_error(
            oak_core::FinishBlocker::SyncInProgress,
            "sync is in progress; run `oak pull --continue` after resolving conflicts, \
             or `oak pull --abort`, before `oak finish`",
            None,
            &["oak pull --continue", "oak pull --abort"],
        ));
    }

    let repo = ctx.open()?;
    let branch_name = repo
        .get_current_branch_name()?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            finish_preflight_error(
                oak_core::FinishBlocker::NoCurrentBranch,
                "oak finish requires a current branch",
                Some("oak status --json".to_string()),
                &[],
            )
        })?;
    let branch = repo.get_branch(&branch_name)?.ok_or_else(|| {
        finish_preflight_error(
            oak_core::FinishBlocker::BranchNotFound,
            format!("Branch not found: {branch_name}"),
            Some("oak status --json".to_string()),
            &[],
        )
    })?;
    if branch.status == BranchStatus::Closed {
        return Err(finish_preflight_error(
            oak_core::FinishBlocker::BranchClosed,
            format!("Branch '{branch_name}' is closed"),
            Some("oak status --json".to_string()),
            &[],
        ));
    }
    let kept_description = crate::crypt_state::readable(repo.as_ref(), branch.description.clone())
        .filter(|text| !text.trim().is_empty());
    if let Some(git) = super::git_remote::of(path) {
        let description = new_description.map(str::to_string).or(kept_description);
        return finish_to_git(&git, &ctx, &branch_name, description);
    }
    let mut remote_preflight = require_finish_remote_preconditions(&ctx.work_tree, repo.as_ref())?;
    let head_before = crate::commands::commit::resolve_effective_head(repo.as_ref(), &branch_name)?
        .map(|h| h.to_string());
    let (changes, _, _) = crate::commands::commit::compute_changes(repo.as_ref(), &ctx.work_tree)?;
    let was_dirty = !changes.is_empty();
    let unpushed_before =
        crate::commands::commit::unmerged_commit_count(repo.as_ref(), &branch_name)?;
    if new_description.is_none() && !was_dirty && unpushed_before == 0 {
        // The fresh branch a merge leaves behind, or a task never started:
        // publishing it would only put an empty branch on the server.
        output::info(&format!(
            "Nothing to publish: branch '{branch_name}' has no commits"
        ));
        return Ok(FinishJson {
            schema_version: crate::work_state::SCHEMA_VERSION,
            context: "checkout".to_string(),
            branch_url: branch_web_url(repo.as_ref(), &branch_name)?,
            branch: branch_name,
            branch_description: kept_description.unwrap_or_default(),
            phase: "complete".to_string(),
            completed_phases: vec!["preflight".to_string()],
            pending_phases: Vec::new(),
            retry_command: None,
            manual_recovery_commands: Vec::new(),
            head_after: head_before.clone(),
            head_before,
            committed: false,
            pushed: false,
            description_synced: false,
            unpushed_before,
            unpushed_after: 0,
            ready: false,
            ready_error: None,
            impact: None,
            merge_check: None,
            worktree: None,
            recommended_next_commands: Vec::new(),
        });
    }
    let Some(description) = new_description
        .map(str::to_string)
        .or_else(|| kept_description.clone())
    else {
        return Err(finish_preflight_error(
            oak_core::FinishBlocker::InvalidDescription,
            format!(
                "branch '{branch_name}' has no description. Give it one with `oak finish --desc \"...\"`"
            ),
            Some("oak finish --desc-file <file> --json".to_string()),
            &["oak status --json"],
        ));
    };
    preflight_finish_remote_status(
        &ctx.work_tree,
        repo.as_ref(),
        &mut remote_preflight,
        was_dirty || unpushed_before > 0,
    )
    .await?;

    if was_dirty || unpushed_before > 0 {
        // The push below asks for these first; the commit can go on meanwhile.
        crate::commands::push::ask_push_boundaries_ahead(
            repo.as_ref(),
            &remote_preflight.remote,
            &format!("{}/{}", remote_preflight.owner, remote_preflight.repo_name),
            &branch_name,
        );
    }

    let mut completed_phases = vec!["preflight".to_string()];

    if let Some(new_description) = new_description {
        let stored = crate::crypt_state::seal_description(
            repo.as_ref(),
            &ctx.work_tree,
            &branch_name,
            new_description,
        )?;
        repo.edit_branch_description(&branch_name, &stored)
            .map_err(|e| {
                finish_phase_failed(
                    "description",
                    &completed_phases,
                    &["description", "commit", "push", "metadata_sync"],
                    format!("finish could not stage branch description: {e}"),
                    Some("oak finish --desc-file <file> --json".to_string()),
                    &["oak desc --file <file>"],
                )
            })?;
    }
    completed_phases.push("description".to_string());

    let mut committed = false;
    if was_dirty {
        crate::commands::commit::run(&ctx.work_tree).map_err(|e| {
            let commands = crate::contract::classify(&e).rendered_next_commands();
            if !commands.is_empty() {
                return finish_phase_failed_owned(
                    "commit",
                    &completed_phases,
                    &["commit", "push", "metadata_sync"],
                    format!(
                        "finish could not commit dirty work: {}",
                        crate::contract::sentence(&e)
                    ),
                    None,
                    commands,
                )
                .caused_by(e);
            }
            finish_phase_failed(
                "commit",
                &completed_phases,
                &["commit", "push", "metadata_sync"],
                format!(
                    "finish could not commit dirty work: {e}. Run `oak commit`, then `oak push`."
                ),
                Some("oak commit".to_string()),
                &["oak status --json"],
            )
            .caused_by(e)
        })?;
        committed = true;
        completed_phases.push("commit".to_string());

        let (remaining, _, _) =
            crate::commands::commit::compute_changes(repo.as_ref(), &ctx.work_tree)?;
        if !remaining.is_empty() {
            return Err(finish_phase_failed(
                "commit",
                &completed_phases,
                &["push", "metadata_sync"],
                format!(
                    "finish could not save all dirty work ({} change(s) remain). \
                     Run `oak status`, then `oak commit`.",
                    remaining.len()
                ),
                Some("oak status --json".to_string()),
                &["oak commit"],
            ));
        }
    }

    let unpushed = crate::commands::commit::unmerged_commit_count(repo.as_ref(), &branch_name)?;
    let mut pushed = false;
    if unpushed > 0 {
        crate::commands::push::run_resolved(
            &ctx.work_tree,
            &remote_preflight.remote,
            remote_preflight.persist_remote,
        )
        .await
        .map_err(|e| {
            if let OakError::PublicationUnconfirmed {
                reconciliation_commands,
                ..
            } = &e
            {
                let mut commands = reconciliation_commands.clone();
                commands.push("oak status --json".to_string());
                finish_phase_failed_owned(
                    "push",
                    &completed_phases,
                    &["push", "metadata_sync"],
                    format!(
                        "finish could not confirm whether {unpushed} commit(s) on '{branch_name}' were published: {e}"
                    ),
                    None,
                    commands,
                )
            } else if let OakError::PushCapabilityUnavailable {
                recommended_next_commands,
                ..
            } = &e
            {
                let mut commands = recommended_next_commands.clone();
                commands.push("oak status --json".to_string());
                finish_phase_failed_owned(
                    "push",
                    &completed_phases,
                    &["push", "metadata_sync"],
                    format!(
                        "finish cannot publish {unpushed} commit(s) on '{branch_name}' yet: {e}"
                    ),
                    None,
                    commands,
                )
            } else {
                let (hint, retry, commands) = crate::contract::after_failed_push(&e);
                let message = format!(
                    "finish could not push {unpushed} unpushed commit(s) on '{branch_name}': {}{hint}",
                    crate::contract::sentence(&e)
                );
                finish_phase_failed_owned(
                    "push",
                    &completed_phases,
                    &["push", "metadata_sync"],
                    message,
                    retry,
                    commands,
                )
                .caused_by(e)
            }
        })?;
        pushed = true;
        completed_phases.push("push".to_string());
        // A push that followed a trusted host move re-targeted the stored
        // remote; publish the metadata to where the commits went.
        if remote_preflight.persist_remote {
            if let Some(moved) = repo
                .get_metadata(MetadataKey::RemoteUrl)?
                .and_then(|remote| crate::commands::push::normalize_remote_url(&remote))
            {
                remote_preflight.remote = moved;
            }
        }
    }

    // `description_synced` must mean a *confirmed* metadata publication of
    // the description finish just staged. A push leg is not that proof by
    // itself: the unmerged-commit count above also counts commits that are
    // already on the server, and a commit-less push returns "Already up to
    // date" before it ever sends the branch row. The push counts only when
    // its receipt acknowledged the staged description (local sync tracking
    // cleared); otherwise publish the branch metadata explicitly and report
    // only that receipt.
    let confirmed_by_push = pushed && description_acknowledged(&ctx, &branch_name);
    let description_synced = if confirmed_by_push {
        true
    } else {
        let synced = sync_description_to_server(
            repo.as_ref(),
            &remote_preflight.remote,
            &remote_preflight.owner,
            &remote_preflight.repo_name,
            &branch_name,
        )
        .await
        .map_err(|e| {
            if let OakError::PublicationUnconfirmed {
                reconciliation_commands,
                ..
            } = &e
            {
                let mut commands = reconciliation_commands.clone();
                commands.push("oak status --json".to_string());
                finish_phase_failed_owned(
                    "metadata_sync",
                    &completed_phases,
                    &["metadata_sync"],
                    format!(
                        "description saved locally, but finish could not confirm whether it synced to the server: {e}"
                    ),
                    None,
                    commands,
                )
            } else {
                finish_phase_failed(
                    "metadata_sync",
                    &completed_phases,
                    &["metadata_sync"],
                    format!(
                        "description saved locally but could not sync to the server: {e}. \
                         Run `oak desc --file <file>` to retry."
                    ),
                    Some("oak finish --desc-file <file> --json".to_string()),
                    &["oak desc --file <file>"],
                )
                .caused_by(e)
            }
        })?;
        completed_phases.push("metadata_sync".to_string());
        synced
    };

    let unpushed_after = if pushed {
        0
    } else {
        crate::commands::commit::unmerged_commit_count(repo.as_ref(), &branch_name)?
    };
    if unpushed_after > 0 {
        return Err(finish_phase_failed(
            "push",
            &completed_phases,
            &["push", "metadata_sync"],
            format!(
                "finish pushed but still sees {unpushed_after} unpushed commit(s) on '{branch_name}'. \
                 Run `oak push` to retry."
            ),
            Some("oak push".to_string()),
            &["oak status --json"],
        ));
    }

    let head_after = crate::commands::commit::resolve_effective_head(repo.as_ref(), &branch_name)?
        .map(|h| h.to_string());
    let branch_url = branch_web_url(repo.as_ref(), &branch_name)?;
    // Everything is published: say the branch is ready, at the head just
    // published. Best effort: the work is safe either way, and `oak ready`
    // retries.
    let mark_ready = async {
        match head_after.as_deref() {
            // A branch with no commits has nothing to merge.
            Some(head) if unpushed > 0 => {
                let remote = super::branch::RemoteIdentity {
                    remote_url: remote_preflight.remote.trim_end_matches('/').to_string(),
                    owner: remote_preflight.owner.clone(),
                    repo_name: remote_preflight.repo_name.clone(),
                    token: finish_auth_token(repo.as_ref(), &remote_preflight.remote),
                };
                match super::ready::mark_remote(&remote, &branch_name, true, Some(head)).await {
                    Ok(Some(receipt)) => (receipt.ready, None),
                    // An older server has no ready marks: nothing to say.
                    Ok(None) => (false, None),
                    Err(e) => (false, Some(e.to_string())),
                }
            }
            _ => (false, None),
        }
    };
    let impact = async {
        let paths = super::access::branch_changed_paths(repo.as_ref(), &ctx.work_tree).ok()?;
        super::access::impact_for(repo.as_ref(), &paths).await
    };
    let merge_check = async {
        crate::commands::push::merge_check_for_head(
            &ctx.work_tree,
            &remote_preflight.remote,
            &remote_preflight.owner,
            &remote_preflight.repo_name,
            &branch_name,
            head_after.as_deref()?,
        )
        .await
    };
    // None of the three depends on another's answer. `impact` reads the
    // checkout before it asks, so it goes last: the others are on their way.
    let ((ready, ready_error), merge_check, impact) = tokio::join!(mark_ready, merge_check, impact);
    let mut recommended_next_commands = Vec::new();
    if ready_error.is_some() {
        recommended_next_commands.push("oak ready --json".to_string());
    }
    output::success(&format!("Finished branch '{branch_name}'"));
    if ready {
        output::item("Marked it ready to merge");
    } else if let Some(error) = &ready_error {
        output::item(&format!(
            "Couldn't mark it ready ({error}); run `oak ready` to retry"
        ));
    }
    Ok(FinishJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        context: "checkout".to_string(),
        branch: branch_name,
        branch_description: description,
        phase: "complete".to_string(),
        completed_phases,
        pending_phases: Vec::new(),
        retry_command: None,
        manual_recovery_commands: Vec::new(),
        branch_url,
        head_before,
        head_after,
        committed,
        pushed,
        description_synced,
        unpushed_before,
        unpushed_after,
        ready,
        ready_error,
        impact,
        merge_check,
        worktree: None,
        recommended_next_commands,
    })
}

/// Finish in a checkout that follows a git repository: describe, commit and
/// push, which opens the pull request.
fn finish_to_git(
    git: &super::git_remote::GitRemote,
    ctx: &crate::resolve::RepoContext,
    branch_name: &str,
    description: Option<String>,
) -> Result<FinishJson> {
    let repo = ctx.open()?;
    let Some(description) = description else {
        return Err(finish_preflight_error(
            oak_core::FinishBlocker::InvalidDescription,
            format!(
                "branch '{branch_name}' has no description. Give it one with `oak finish --desc \"...\"`"
            ),
            Some("oak finish --desc-file <file> --json".to_string()),
            &["oak status --json"],
        ));
    };
    let head = || -> Result<Option<String>> {
        let head = crate::commands::commit::resolve_effective_head(repo.as_ref(), branch_name)?;
        Ok(head.map(|head| head.to_string()))
    };
    let head_before = head()?;
    let unpushed_before =
        crate::commands::commit::unmerged_commit_count(repo.as_ref(), branch_name)?;
    repo.edit_branch_description(branch_name, &description)?;
    let (changes, _, _) = crate::commands::commit::compute_changes(repo.as_ref(), &ctx.work_tree)?;
    let committed = !changes.is_empty();
    if committed {
        crate::commands::commit::run(&ctx.work_tree)?;
    }
    let receipt = git.push(false)?;
    super::git_remote::report_push(&receipt);
    let pushed = receipt.pushed;
    let mut completed_phases = vec!["preflight", "description"];
    if committed {
        completed_phases.push("commit");
    }
    if pushed {
        completed_phases.push("push");
    }
    Ok(FinishJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        context: "checkout".to_string(),
        branch: branch_name.to_string(),
        branch_description: description,
        phase: "complete".to_string(),
        completed_phases: completed_phases.into_iter().map(str::to_string).collect(),
        pending_phases: Vec::new(),
        retry_command: None,
        manual_recovery_commands: Vec::new(),
        branch_url: receipt.pull_request.or(receipt.open_pull_request_url),
        head_before,
        head_after: head()?,
        committed,
        pushed,
        description_synced: receipt.git_commit.is_some(),
        unpushed_before,
        unpushed_after: 0,
        ready: false,
        ready_error: None,
        impact: None,
        merge_check: None,
        worktree: None,
        recommended_next_commands: Vec::new(),
    })
}

fn require_finish_remote_preconditions(
    path: &Path,
    repo: &dyn Repository,
) -> Result<FinishRemotePreflight> {
    let remote = crate::commands::push::resolve_push_remote(path, None)?;
    if remote.source == crate::commands::push::PushRemoteSource::Default {
        return Err(finish_preflight_error(
            oak_core::FinishBlocker::RemoteNotConfigured,
            "oak finish requires a linked remote before it can finalize. Run `oak push --repo <org>/<repo>` once to link this checkout, or run `oak push` if it is already configured.",
            Some(crate::commands::push::PUSH_REPO_PLACEHOLDER_COMMAND.to_string()),
            &["oak status --json"],
        ));
    }
    let remote_url = remote.url.trim_end_matches('/').to_string();
    let owner = repo.get_metadata(MetadataKey::RepoOwner)?.ok_or_else(|| {
        finish_preflight_error(
            oak_core::FinishBlocker::RemoteIdentityMissing,
            "oak finish requires a linked remote owner before it can finalize. Run `oak push --repo <org>/<repo>` once to link this checkout.",
            Some(crate::commands::push::PUSH_REPO_PLACEHOLDER_COMMAND.to_string()),
            &["oak status --json"],
        )
    })?;
    let repo_name = repo.get_metadata(MetadataKey::RepoName)?.ok_or_else(|| {
        finish_preflight_error(
            oak_core::FinishBlocker::RemoteIdentityMissing,
            "oak finish requires a linked remote repository name before it can finalize. Run `oak push --repo <org>/<repo>` once to link this checkout.",
            Some(crate::commands::push::PUSH_REPO_PLACEHOLDER_COMMAND.to_string()),
            &["oak status --json"],
        )
    })?;
    // Credentials are checked in `preflight_finish_remote_status`, before any
    // local mutation or server write. A credential-free finish is refused: a
    // server may answer anonymous reads of a public repo, so a read proves
    // nothing about write access (fb-64 / D2).
    Ok(FinishRemotePreflight {
        remote: remote_url,
        owner,
        repo_name,
        persist_remote: remote.persist,
    })
}

fn finish_auth_missing_error(remote: &str) -> OakError {
    finish_preflight_error(
        oak_core::FinishBlocker::AuthMissing,
        format!(
            "oak finish requires credentials for {remote} before it can finalize. Run `oak login --server {remote}` and retry."
        ),
        Some(format!("oak login --server {}", output::shell_quote(remote))),
        &["oak status --json"],
    )
}

fn finish_missing_remote_repo_error(remote: &str, endpoint: &str) -> OakError {
    finish_preflight_error(
        oak_core::FinishBlocker::RemoteRepoMissing,
        format!(
            "Repository '{endpoint}' wasn't found on {remote}, or this credential can't see it. Nothing was changed."
        ),
        None,
        &["oak auth status --json", "oak status --json"],
    )
}

async fn preflight_finish_remote_status(
    path: &Path,
    repo: &dyn Repository,
    remote_preflight: &mut FinishRemotePreflight,
    push_phase_will_create_missing_repo: bool,
) -> Result<()> {
    let client = crate::http::api_client();
    let endpoint = format!("{}/{}", remote_preflight.owner, remote_preflight.repo_name);
    let token = finish_auth_token(repo, &remote_preflight.remote);
    if token.is_none() {
        return Err(finish_auth_missing_error(&remote_preflight.remote));
    }
    match crate::commands::push::preflight_remote_repo(
        &client,
        &remote_preflight.remote,
        &endpoint,
        token.as_deref(),
    )
    .await
    {
        Ok(crate::commands::push::RemoteRepoPreflight::Exists) => Ok(()),
        Ok(crate::commands::push::RemoteRepoPreflight::MissingWillCreate)
            if push_phase_will_create_missing_repo
                && crate::commands::push::refuse_missing_linked_repo(
                    repo,
                    &remote_preflight.remote,
                    &endpoint,
                    token.as_deref(),
                )
                .is_ok() =>
        {
            Ok(())
        }
        Ok(crate::commands::push::RemoteRepoPreflight::MissingWillCreate) => Err(
            finish_missing_remote_repo_error(&remote_preflight.remote, &endpoint),
        ),
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            let old_remote = remote_preflight.remote.clone();
            if remote_preflight.persist_remote {
                crate::commands::follow_remote_move(path, &old_remote, &origin)?;
            } else {
                output::info(&format!(
                    "Remote {old_remote} has moved to {origin}; retrying for this command"
                ));
            }
            remote_preflight.remote = origin.trim_end_matches('/').to_string();
            let token = finish_auth_token(repo, &remote_preflight.remote);
            if token.is_none() {
                return Err(finish_auth_missing_error(&remote_preflight.remote));
            }
            match crate::commands::push::preflight_remote_repo(
                &client,
                &remote_preflight.remote,
                &endpoint,
                token.as_deref(),
            )
            .await
            {
                Ok(crate::commands::push::RemoteRepoPreflight::Exists) => Ok(()),
                Ok(crate::commands::push::RemoteRepoPreflight::MissingWillCreate)
                    if push_phase_will_create_missing_repo =>
                {
                    Ok(())
                }
                Ok(crate::commands::push::RemoteRepoPreflight::MissingWillCreate) => Err(
                    finish_missing_remote_repo_error(&remote_preflight.remote, &endpoint),
                ),
                Err(e) => Err(finish_remote_preflight_error(
                    &remote_preflight.remote,
                    &endpoint,
                    e,
                )),
            }
        }
        Err(e) => Err(finish_remote_preflight_error(
            &remote_preflight.remote,
            &endpoint,
            e,
        )),
    }
}

fn finish_remote_preflight_error(remote: &str, endpoint: &str, error: OakError) -> OakError {
    if is_remote_auth_error(&error) {
        finish_preflight_error(
            oak_core::FinishBlocker::AuthFailed,
            format!(
                "oak finish could not authenticate to remote repo {endpoint} at {remote} before mutating local state: {error}. Run `oak login --server {remote}` and retry."
            ),
            Some(format!("oak login --server {}", output::shell_quote(remote))),
            &["oak status --json"],
        )
    } else {
        finish_preflight_error(
            oak_core::FinishBlocker::RemoteUnreachable,
            format!(
                "oak finish could not reach remote repo {endpoint} at {remote} before mutating local state: {error}",
            ),
            Some("oak finish --desc-file <file> --json".to_string()),
            &["oak status --json", "oak push"],
        )
    }
}

fn is_remote_auth_error(error: &OakError) -> bool {
    match error {
        OakError::AuthRequired { .. } => true,
        OakError::Server(message) => message.contains("HTTP 403"),
        _ => false,
    }
}

async fn sync_description_to_server(
    repo: &dyn Repository,
    remote: &str,
    owner: &str,
    repo_name: &str,
    branch_name: &str,
) -> Result<bool> {
    let remote = remote.trim_end_matches('/').to_string();
    let token = finish_auth_token(repo, &remote);
    crate::commands::push::push_branch_metadata(
        repo,
        &remote,
        owner,
        repo_name,
        branch_name,
        token.as_deref(),
    )
    .await?;
    Ok(true)
}

/// Whether local synchronization tracking shows the current description of
/// `branch_name` as acknowledged by the server. Backends without tracking
/// (or any read failure) answer `false`, so finish falls back to an explicit,
/// receipt-checked metadata publication.
fn description_acknowledged(ctx: &crate::resolve::RepoContext, branch_name: &str) -> bool {
    ctx.db_path()
        .and_then(|path| oak_core::SqliteRepository::open(&path))
        .and_then(|repo| repo.branch_description_pending(branch_name))
        .is_ok_and(|pending| !pending)
}

fn finish_auth_token(repo: &dyn Repository, remote: &str) -> Option<String> {
    crate::commands::credentials::effective_token_for_repository(remote, repo)
}

fn finish_preflight_error(
    blocker: oak_core::FinishBlocker,
    message: impl Into<String>,
    retry_command: Option<String>,
    manual_recovery_commands: &[&str],
) -> OakError {
    OakError::FinishPreflight(Box::new(oak_core::FinishPreflightError {
        blocker,
        message: message.into(),
        pending_phases: vec![
            "description".to_string(),
            "commit".to_string(),
            "push".to_string(),
            "metadata_sync".to_string(),
        ],
        retry_command,
        manual_recovery_commands: manual_recovery_commands
            .iter()
            .map(|command| (*command).to_string())
            .collect(),
    }))
}

fn finish_phase_failed(
    phase: impl Into<String>,
    completed_phases: &[String],
    pending_phases: &[&str],
    message: impl Into<String>,
    retry_command: Option<String>,
    manual_recovery_commands: &[&str],
) -> OakError {
    finish_phase_failed_owned(
        phase,
        completed_phases,
        pending_phases,
        message,
        retry_command,
        manual_recovery_commands
            .iter()
            .map(|command| (*command).to_string())
            .collect(),
    )
}

fn finish_phase_failed_owned(
    phase: impl Into<String>,
    completed_phases: &[String],
    pending_phases: &[&str],
    message: impl Into<String>,
    retry_command: Option<String>,
    manual_recovery_commands: Vec<String>,
) -> OakError {
    OakError::FinishPhaseFailed(Box::new(oak_core::FinishPhaseError {
        phase: phase.into(),
        completed_phases: completed_phases.to_vec(),
        pending_phases: pending_phases
            .iter()
            .map(|phase| (*phase).to_string())
            .collect(),
        message: message.into(),
        retry_command,
        manual_recovery_commands,
        cause: None,
    }))
}

fn branch_web_url(repo: &dyn Repository, branch_name: &str) -> Result<Option<String>> {
    let Some(remote) = repo.get_metadata(MetadataKey::RemoteUrl)? else {
        return Ok(None);
    };
    let Some(owner) = repo.get_metadata(MetadataKey::RepoOwner)? else {
        return Ok(None);
    };
    let Some(repo_name) = repo.get_metadata(MetadataKey::RepoName)? else {
        return Ok(None);
    };
    Ok(Some(crate::commands::branch_web_url(
        &remote,
        &format!("{owner}/{repo_name}"),
        branch_name,
    )))
}
