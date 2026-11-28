use std::path::Path;

#[cfg(test)]
use oak_core::{
    BranchStatus, Commit, Hash, IgnorePatterns, Manifest, ManifestEntry, MergeConflict,
    MetadataKey, Repository,
};
use oak_core::{OakError, Result};
#[cfg(test)]
use std::fs;

#[cfg(test)]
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
    BASE_MARKER, OURS_MARKER, THEIRS_MARKER,
};
use conflicts::{merge_abort, merge_continue};
#[cfg(test)]
use conflicts::{recompute_merge_state, MergeState};
#[cfg(test)]
use merge_base::nearby_ancestor_base;
pub(crate) use merge_base::{
    active_cone, ambiguous_merge_base_conflicts, certify_common_ancestor,
    find_lca_root_with_parent, incomplete_blob_error, incomplete_manifest_error,
    manifest_for_commit_or_unavailable_in_cone, manifest_for_root_or_unavailable, open_stored,
    resolve_merge_base_from_heads, resolve_merge_base_identity_from_heads, virtual_merge_base,
    CommonAncestorCertificate, MergeBaseIdentity, MergeBaseResolution, MergeBaseUnavailable,
};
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
    merge_to_main_via_server, merge_to_main_with_reply, next_open_personal_branch_name, MergeReply,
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
pub async fn run(
    path: &Path,
    continue_merge: bool,
    abort_merge: bool,
    branch: Option<&str>,
    json: bool,
) -> Result<()> {
    match run_once(path, continue_merge, abort_merge, branch, json).await {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            let old = super::stored_remote_url(path)?.unwrap_or_default();
            super::follow_remote_move(path, &old, &origin)?;
            run_once(path, continue_merge, abort_merge, branch, json).await
        }
        result => result,
    }
}

async fn run_once(
    path: &Path,
    continue_merge: bool,
    abort_merge: bool,
    branch: Option<&str>,
    json: bool,
) -> Result<()> {
    if branch.is_some() && (continue_merge || abort_merge) {
        return Err(OakError::InvalidArgument(
            "`oak merge <branch>` cannot be combined with --continue or --abort".to_string(),
        ));
    }
    if continue_merge {
        return merge_continue(path);
    }
    if abort_merge {
        return merge_abort(path);
    }

    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;

    // Check if a merge is already in progress. The merge state files live in
    // `.oak/`.
    if ctx.oak_dir.join("MERGE_HEAD").exists() {
        return Err(OakError::MergeInProgress);
    }

    let repo = ctx.open()?;

    // Refuse to merge over uncommitted work. Both merge paths rewrite the
    // working tree — by tree diff to the merged root locally, by a reset to
    // main's new head after a server squash-merge — which would silently
    // overwrite uncommitted edits. The clean check proves a clean tree by
    // tree hash, without flattening HEAD.
    if !super::commit::worktree_is_clean_without_storing_blobs(repo.as_ref(), root)? {
        return Err(OakError::DirtyWorkingTree(
            "working tree has uncommitted changes — run `oak commit` to keep them \
             (or `oak reset` to discard them) before merging"
                .to_string(),
        ));
    }

    let current_branch_name = repo
        .get_current_branch_name()?
        .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?;
    let branch_name = branch.unwrap_or(&current_branch_name).to_string();

    // Get the branch and verify it has a parent
    let branch = repo
        .get_branch(&branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.clone()))?;

    let parent_name = branch.parent_branch.ok_or_else(|| {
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
            let paths =
                super::access::branch_changed_paths(repo.as_ref(), root).unwrap_or_default();
            super::access::impact_for(repo.as_ref(), &paths).await
        } else {
            None
        }
    };
    let (merged, impact) = tokio::join!(push_branch_for_merge(&ctx, &branch_name, json), impact);
    match merged? {
        Some(reply) => {
            merge_to_main_with_reply(
                &lock,
                repo.as_ref(),
                root,
                &branch_name,
                json,
                Some((reply, impact)),
            )
            .await
        }
        None => merge_to_main_via_server(&lock, repo.as_ref(), root, &branch_name, json).await,
    }
}
