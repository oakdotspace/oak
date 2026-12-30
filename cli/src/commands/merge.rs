use std::path::Path;

use oak_core::{Branch, MergeRefusal, OakError, Repository, Result};
#[cfg(test)]
use oak_core::{BranchStatus, Hash, Manifest, ManifestEntry, MergeConflict, MetadataKey};
#[cfg(test)]
use std::fs;

use crate::output;
use crate::workdir_lock::WorkdirLock;

#[cfg(test)]
pub(crate) mod merge_base_fixtures;

mod conflicts;
mod merge_base;
mod reconcile;
mod server;
#[cfg(test)]
mod tests;

pub(crate) use conflicts::{
    abort_recorded_merge_state, content_has_conflict_marker_delimiter,
    content_has_conflict_markers, create_conflict_content, find_conflict_marker_delimiters,
    find_conflict_marker_delimiters_in_paths, find_conflict_markers, refuse_conflicts_outside_cone,
    resolve_conflicts_with_markers, respell_dropped_paths, AbortRestoreStatus, ConflictResolution,
    MergedText, BASE_MARKER, OURS_MARKER, THEIRS_MARKER,
};
pub(crate) use merge_base::{
    active_cone, ambiguous_merge_base_conflicts, certify_common_ancestor,
    find_lca_root_with_parent, incomplete_blob_error, incomplete_manifest_error,
    manifest_for_commit_or_unavailable_in_cone, manifest_for_root_or_unavailable,
    merge_base_commits, missing_blobs, open_stored, resolve_merge_base_from_heads,
    resolve_merge_base_identity_from_heads, single_merge_base, virtual_merge_base,
    CommonAncestorCertificate, MergeBaseIdentity, MergeBaseResolution, MergeBaseUnavailable,
};
#[cfg(test)]
use merge_base::{nearby_ancestor_base, recent_merge_base};
pub(crate) use reconcile::{
    apply_remote_merge_reconcile, plan_remote_merge_reconcile, print_pruned_branches,
    print_remote_merge_reconcile, prune_merged_branches, RemoteMergeReconcile,
    RemoteMergeReconcileScope,
};
use server::push_branch_for_merge;
#[cfg(test)]
use server::{
    compact_merge_message_subject, merge_publication_reconciliation_commands,
    recover_already_closed_branch, server_merge_conflict_error, switch_to_fresh_main_branch,
    switch_to_fresh_main_branch_with_output, try_ingest_merged_main, validate_merge_receipt,
    MergeResponse,
};
pub(crate) use server::{
    landed_on_main, merge_refusal, merge_to_main_via_server, merge_to_main_with_reply,
    next_open_personal_branch_name, MergeReply,
};

/// Merge the current branch into `main`.
///
/// The merge can't happen locally — `main` only exists on the server, and
/// the canonical merge is a squash-merge whose commit message is the
/// branch's description (see CLAUDE.md). We call the server's
/// `POST /api/:owner/:name/branches/:brname/merge` endpoint and
/// mirror the resulting closed state into the local repo.
///
/// The remote comes from the repo's stored `RemoteUrl`; when that host
/// answers with a redirect to a trusted Oak host, the stored remote is
/// updated and the merge retried once — see `follow_remote_move`. The
/// first attempt fails on its first request (the pre-merge push's HEAD
/// GET), before anything is mutated, so the retry re-runs the whole flow
/// safely.
pub async fn run(path: &Path, branch: Option<&str>, json: bool) -> Result<()> {
    match run_once(path, branch, json).await {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            let old = super::stored_remote_url(path)?.unwrap_or_default();
            super::follow_remote_move(path, &old, &origin)?;
            run_once(path, branch, json).await
        }
        result => result,
    }
}

async fn run_once(path: &Path, branch: Option<&str>, json: bool) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;

    let repo = ctx.open()?;

    let current_branch_name = repo
        .get_current_branch_name()?
        .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?;
    let branch_name = branch.unwrap_or(&current_branch_name).to_string();
    if branch_name == oak_core::DEFAULT_BRANCH {
        return Err(merge_main_refusal());
    }

    // Refuse to merge the current branch over uncommitted work: afterwards
    // the working tree is reset to main's new head, which would silently
    // overwrite uncommitted edits. The clean check proves a clean tree by
    // tree hash, without flattening HEAD. Merging another branch leaves the
    // working tree alone, so edits here don't matter to it.
    if branch_name == current_branch_name
        && !super::commit::worktree_is_clean_without_storing_blobs(repo.as_ref(), root)?
    {
        return Err(OakError::DirtyWorkingTree(
            "working tree has uncommitted changes. Run `oak commit` to keep them \
             (or `oak reset` to discard them) before merging"
                .to_string(),
        ));
    }

    // Get the branch and verify it has a parent
    let branch = repo
        .get_branch(&branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.clone()))?;

    let parent_name = branch.parent_branch.clone().ok_or_else(|| {
        OakError::BranchNotFound(format!(
            "branch '{branch_name}' has no parent to merge into"
        ))
    })?;

    // Branches are flat: every branch lands on `main`, which only exists on
    // the server. Landing goes through the server's squash-merge endpoint,
    // where the branch's description becomes the (single) commit message.
    if parent_name != oak_core::DEFAULT_BRANCH {
        return Err(OakError::BranchNotFound(format!(
            "branch '{branch_name}' has no parent to merge into"
        )));
    }

    let on_branch = branch_name == current_branch_name;
    ensure_described(path, repo.as_ref(), &branch, on_branch, json).await?;

    // Push the branch first: the server merges *its* copy of the branch, so
    // `oak commit && oak merge` without a push used to squash-merge a stale
    // server-side tip and then reset the worktree over the unpushed commits.
    // A successful push leaves the server's branch head equal to the local
    // one (the server CAS-checks the expected head); any push failure aborts
    // the merge.
    //
    // Where the server takes push-merges, the push carries the merge and
    // the server answers both at once; otherwise it merges afterwards.
    // The blast radius `--json` reports is read meanwhile.
    let impact = async {
        if json {
            let paths = super::access::merge_changed_paths(repo.as_ref(), root, &branch_name)
                .unwrap_or_default();
            super::access::impact_for(repo.as_ref(), &paths).await
        } else {
            None
        }
    };
    let (merged, impact) = tokio::join!(push_branch_for_merge(&ctx, &branch_name, json), impact);
    let merged = merged.map_err(|error| match error {
        OakError::RemoteCommitsNotInLocalHistory if !on_branch => {
            branch_behind_refusal(repo.as_ref(), &branch_name)
        }
        error => error,
    })?;
    match merged {
        Some(reply) => {
            merge_to_main_with_reply(
                &lock,
                repo.as_ref(),
                root,
                &branch_name,
                json,
                Some((reply, impact)),
            )
            .await?;
        }
        None => {
            merge_to_main_via_server(&lock, repo.as_ref(), root, &branch_name, json).await?;
        }
    }
    if !json && branch_name == current_branch_name {
        super::worktree::suggest_removal(root);
    }
    Ok(())
}

/// `oak merge main`. Someone after main's changes wants `oak pull`.
pub(crate) fn merge_main_refusal() -> OakError {
    OakError::MergeRefused {
        reason: MergeRefusal::IntoItself,
        message: "`oak merge` lands a branch on main, so there is no merging main itself. \
                  To bring main's changes into this branch, run `oak pull`."
            .to_string(),
        paths: Vec::new(),
        next_commands: vec!["oak pull --json".to_string()],
    }
}

/// The server has commits on `branch`, which isn't checked out, that aren't
/// here. Landing them unseen is refused; `oak diff` refreshes a fetched copy,
/// and a branch with work of its own here is pulled.
fn branch_behind_refusal(repo: &dyn Repository, branch: &str) -> OakError {
    let quoted = output::shell_quote(branch);
    let untouched = super::switch::is_untouched_copy(repo, branch).unwrap_or(false);
    let (then, next_commands) = if untouched {
        (
            format!("See them with `oak diff {quoted}`, then run `oak merge {quoted}` again."),
            vec![
                format!("oak diff {quoted} --json"),
                format!("oak merge {quoted} --json"),
            ],
        )
    } else {
        (
            format!("Run `oak switch {quoted}`, then `oak pull`, then `oak merge` again."),
            vec![
                format!("oak switch {quoted}"),
                "oak pull --json".to_string(),
                "oak merge --json".to_string(),
            ],
        )
    };
    OakError::MergeRefused {
        reason: MergeRefusal::BranchBehind,
        message: format!(
            "Nothing was merged: the server has commits on '{branch}' that aren't here. {then}"
        ),
        paths: Vec::new(),
        next_commands,
    }
}

/// A branch lands under its description, or under its own name when it has
/// none. Before that happens, ask for one on a terminal, and say so
/// elsewhere. Never refuses the merge.
async fn ensure_described(
    path: &Path,
    repo: &dyn Repository,
    branch: &Branch,
    on_branch: bool,
    json: bool,
) -> Result<()> {
    let described = |text: Option<&str>| text.is_some_and(|text| !text.trim().is_empty());
    if described(branch.description.as_deref()) || repo.count_commits_for_branch(&branch.name)? == 0
    {
        return Ok(());
    }
    // It may have been described on the server. If that can't be read, the
    // merge itself says what is wrong.
    let remote = super::branch::RemoteIdentity::from_repo(repo)?;
    match super::branch::fetch_remote_branch(&remote, &branch.name).await {
        Ok(Some(there)) if described(there.description.as_deref()) => return Ok(()),
        Err(_) => return Ok(()),
        Ok(_) => {}
    }

    if on_branch && !json && output::can_prompt() {
        let description: String = dialoguer::Input::new()
            .with_prompt("Description")
            .allow_empty(true)
            .interact_text()
            .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
        if described(Some(&description)) {
            return super::branch::edit_current_branch(path, description.trim()).await;
        }
    }
    output::warning(&format!(
        "'{0}' has no description, so its commit on main is titled '{0}'. {1}",
        branch.name,
        if on_branch {
            "Next time, set one first: `oak desc \"What this branch does\"`."
        } else {
            "Next time, set one first with `oak desc`, on that branch."
        }
    ));
    Ok(())
}
