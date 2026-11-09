use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use oak_core::{
    BranchStatus, Commit, FileMode, Hash, IgnorePatterns, Manifest, ManifestEntry, MergeConflict,
    MetadataKey, OakError, Result,
};
use oak_core::{Repository, SqliteRepository};
use serde::{Deserialize, Serialize};

use super::merge_tree::{self, MergedTree};
use crate::materialize::{apply_manifest, ApplyOpts, CaseRenames, DeleteScope};
use crate::output;
use crate::workdir_lock::WorkdirLock;

#[cfg(test)]
pub(crate) mod merge_base_fixtures;

/// Merge the current branch into its parent branch.
///
/// When the parent is `main` the merge can't happen locally — `main` only
/// exists on the server, and the canonical merge is a squash-merge whose
/// commit message is the branch's description (see CLAUDE.md). In that
/// case we call the server's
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
    wait: Option<std::time::Duration>,
    force: bool,
    json: bool,
) -> Result<()> {
    run_with_stack_policy(
        path,
        continue_merge,
        abort_merge,
        branch,
        wait,
        force,
        json,
        StackedMerge::FoldIntoParent,
    )
    .await
}

/// What `oak merge` does with a branch stacked on another feature branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackedMerge {
    /// Refuse and explain the bottom-up landing flow (the CLI default).
    Refuse,
    /// Merge it into its parent branch locally (`oak merge --into-parent`).
    FoldIntoParent,
}

#[allow(clippy::too_many_arguments)]
pub async fn run_with_stack_policy(
    path: &Path,
    continue_merge: bool,
    abort_merge: bool,
    branch: Option<&str>,
    wait: Option<std::time::Duration>,
    force: bool,
    json: bool,
    stacked: StackedMerge,
) -> Result<()> {
    if !continue_merge && !abort_merge {
        if let Some(ctx) = super::git_remote::git_backend(path) {
            return super::git_remote::merge(&ctx);
        }
    }
    match run_once(
        path,
        continue_merge,
        abort_merge,
        branch,
        wait,
        force,
        json,
        stacked,
    )
    .await
    {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            let old = super::stored_remote_url(path)?.unwrap_or_default();
            super::follow_remote_move(path, &old, &origin)?;
            run_once(
                path,
                continue_merge,
                abort_merge,
                branch,
                wait,
                force,
                json,
                stacked,
            )
            .await
        }
        result => result,
    }
}

/// The refusal for `oak merge` on a stacked branch: names the stack and the
/// branch to land first.
fn stacked_merge_refusal(repo: &dyn Repository, branch_name: &str, parent: &str) -> OakError {
    let mut chain = super::switch::stack_chain(repo, branch_name);
    chain.reverse();
    // chain = [main, bottom, ..., parent, branch]; the bottom is what lands first.
    let bottom = chain
        .iter()
        .find(|b| b.as_str() != oak_core::DEFAULT_BRANCH)
        .cloned()
        .unwrap_or_else(|| parent.to_string());
    OakError::InvalidArgument(format!(
        "'{branch_name}' is stacked on '{parent}' ({stack}). Stacks land bottom-up: \
         merge '{bottom}' first (`oak switch {bottom} && oak merge`); the server then \
         restacks the branches above it, and `oak pull` here brings '{branch_name}' up to \
         date with its new parent. To fold '{branch_name}' into '{parent}' instead, run \
         `oak merge --into-parent`.",
        stack = chain.join(" <- "),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_once(
    path: &Path,
    continue_merge: bool,
    abort_merge: bool,
    branch: Option<&str>,
    wait: Option<std::time::Duration>,
    force: bool,
    json: bool,
    stacked: StackedMerge,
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
    // the backend's sidecar dir (`.oak/` for sqlite, `.git/oak/` for git).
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
    let explicit_branch = branch.is_some();

    // Get the branch and verify it has a parent
    let branch = repo
        .get_branch(&branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.clone()))?;

    let parent_name = branch.parent_branch.ok_or_else(|| {
        OakError::BranchNotFound(format!(
            "branch '{branch_name}' has no parent to merge into"
        ))
    })?;

    // `main` only exists on the server. Landing a branch onto main goes
    // through the server's squash-merge endpoint, where the branch's
    // description becomes the (single) commit message.
    if parent_name == "main" {
        // Push the branch first: the server merges *its* copy of the branch,
        // so `oak commit && oak merge` without a push used to squash-merge a
        // stale server-side tip and then reset the worktree over the
        // unpushed commits. A successful push leaves the server's branch
        // head equal to the local one (the server CAS-checks the expected
        // head); any push failure aborts the merge. The git backend can't
        // push (sqlite-only), so it keeps the old behavior.
        if matches!(ctx.backend, crate::resolve::Backend::Sqlite) {
            push_branch_for_merge(&ctx, &branch_name, json).await?;
        }
        return merge_to_main_via_server(
            &lock,
            repo.as_ref(),
            root,
            &branch_name,
            wait,
            force,
            json,
        )
        .await;
    }

    if stacked == StackedMerge::Refuse {
        return Err(stacked_merge_refusal(
            repo.as_ref(),
            &branch_name,
            &parent_name,
        ));
    }

    if force || json {
        return Err(OakError::InvalidArgument(
            "`oak merge --force` and actual `oak merge --json` apply only to server-side merges onto main"
                .to_string(),
        ));
    }

    if explicit_branch {
        return Err(OakError::InvalidArgument(format!(
            "`oak merge {branch_name}` is currently supported only for branches parented to main; run `oak switch {branch_name} --clean` then `oak merge` for local-parent merges"
        )));
    }

    // Get the current branch's head commit
    let branch_head = repo
        .get_branch_head(&branch_name)?
        .ok_or(OakError::NoCommits)?;

    let branch_commit =
        repo.get_commit(&branch_head)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: branch_head.short().to_string(),
            })?;

    // Get the parent branch's head commit (if any)
    let parent_head = repo.get_branch_head(&parent_name)?;

    let parent_commit = if let Some(ref ph) = parent_head {
        Some(
            repo.get_commit(ph)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("parent head for '{parent_name}'"),
                    missing: ph.short().to_string(),
                })?,
        )
    } else {
        None
    };

    // Merge the root trees. Only the directories the three sides disagree
    // on, and the blobs of conflicting paths, are read; the resolver turns
    // conflicts into markers (text), the branch side (binary), or the
    // surviving side (modify/delete).
    let branch_root = branch_commit.manifest_hash.clone();
    let parent_root = parent_commit
        .as_ref()
        .map(|c| c.manifest_hash.clone())
        .unwrap_or_else(oak_core::Tree::empty_hash);
    merge_tree::require_root(repo.as_ref(), &branch_root, &branch_name, &parent_name)?;
    merge_tree::require_root(repo.as_ref(), &parent_root, &branch_name, &parent_name)?;
    let base_root = find_lca_root_with_parent(
        repo.as_ref(),
        &branch_name,
        &parent_name,
        parent_head.as_ref(),
    )?;
    let merge = merge_tree::merge_roots(
        repo.as_ref(),
        &base_root,
        &branch_root,
        &parent_root,
        &branch_name,
        &parent_name,
        (Some(&branch_head), parent_head.as_ref()),
    )?;
    let total_conflicts = merge.conflict_count();
    refuse_conflicts_outside_cone(
        repo.as_ref(),
        merge
            .conflict_paths
            .iter()
            .chain(merge.binary_conflict_paths.iter()),
    )?;

    if total_conflicts > 0 {
        // Record the merge result, then write the files it changed. The
        // merge's deletions land at `--continue`.
        merge.merged.store(repo.as_ref())?;
        merge_tree::apply_tree_diff(
            &lock,
            root,
            repo.as_ref(),
            &[],
            &branch_root,
            &merge.merged.root,
            merge_tree::Removed::Keep,
            &branch_name,
            &parent_name,
        )?;

        // Save merge state in the backend's sidecar dir.
        let merge_head_path = ctx.oak_dir.join("MERGE_HEAD");
        let merge_msg_path = ctx.oak_dir.join("MERGE_MSG");
        let merge_state_path = ctx.oak_dir.join("MERGE_STATE");
        let state = MergeState {
            merged_manifest_hash: merge.merged.root.0.clone(),
            conflict_paths: merge
                .conflict_paths
                .iter()
                .chain(merge.binary_conflict_paths.iter())
                .cloned()
                .collect(),
        };
        let state_json = serde_json::to_string_pretty(&state)
            .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
        crate::atomic_file::write_atomic(&merge_state_path, state_json)?;
        fs::write(&merge_head_path, format!("{parent_name}\n{branch_name}"))?;
        fs::write(
            &merge_msg_path,
            format!("Merge branch '{branch_name}' into '{parent_name}'"),
        )?;

        output::warning(&format!(
            "Merge conflict: {total_conflicts} file(s) need manual resolution"
        ));
        for p in &merge.conflict_paths {
            output::info(&format!("  CONFLICT (content): {p}"));
        }
        for p in &merge.binary_conflict_paths {
            output::info(&format!("  CONFLICT (binary): {p} - kept branch version"));
        }
        output::info("");
        output::info("Fix the conflicts and then run 'oak merge --continue'");
        output::info("To abort the merge, run 'oak merge --abort'");

        return Err(OakError::MergeConflict(total_conflicts));
    }

    // No conflicts - complete the merge. The working tree holds the branch
    // head (it was checked clean above), so it moves by the tree diff.
    complete_merge(
        &lock,
        repo.as_ref(),
        root,
        &branch_name,
        &parent_name,
        parent_head,
        Some(branch_head.clone()),
        &merge.merged,
        Some(&branch_root),
    )?;

    Ok(())
}

/// Resolution of the per-path conflicts a manifest-level 3-way merge emitted,
/// using the CLI's policy: text conflicts get conflict markers (and only count
/// as conflicts when the line-level merge actually conflicts — non-overlapping
/// edits merge clean), binary conflicts keep the branch version, modify/delete
/// keeps the surviving side. Shared by `oak merge` and `oak pull`'s sync phase
/// so the two can't drift.
pub(crate) struct ConflictResolution {
    pub entries: Vec<ManifestEntry>,
    pub conflict_paths: Vec<String>,
    pub binary_conflict_paths: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct MergeState {
    merged_manifest_hash: String,
    conflict_paths: Vec<String>,
}

/// `base_entry` looks up a conflicting path's entry in the merge base.
pub(crate) fn resolve_conflicts_with_markers(
    repo: &dyn Repository,
    base_entry: &mut dyn FnMut(&str) -> Result<Option<ManifestEntry>>,
    conflicts: Vec<MergeConflict>,
    branch_name: &str,
    parent_name: &str,
) -> Result<ConflictResolution> {
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut conflict_paths: Vec<String> = Vec::new();
    let mut binary_conflict_paths: Vec<String> = Vec::new();

    for MergeConflict {
        path,
        branch_entry,
        parent_entry,
    } in conflicts
    {
        match (branch_entry, parent_entry) {
            (Some(be), Some(pe)) => {
                // A symlink's bytes name one target. Never feed them into a
                // line merge (including regular-file/symlink type conflicts).
                // Keep the branch object intact until the user picks a side.
                if be.mode == oak_core::FileMode::Symlink || pe.mode == oak_core::FileMode::Symlink
                {
                    entries.push(be);
                    conflict_paths.push(path);
                    continue;
                }
                // Both modified differently
                let bb = conflict_blob(repo, &path, &be.blob_hash)?;
                let pb = conflict_blob(repo, &path, &pe.blob_hash)?;
                // The base (LCA) version is what makes diffy's 3-way merge
                // pinpoint just the diverging hunks. If the path didn't
                // exist in the LCA — added on both sides with different
                // content — there's no base to diff against, so feed an
                // empty string and let diffy treat the whole file as the
                // conflict.
                let base = base_entry(&path)?;
                // Content and mode are independent three-way values. A
                // branch content edit must not discard the parent's chmod.
                // A symlink is a different object type, not a permission bit.
                let regular = |mode| {
                    matches!(
                        mode,
                        oak_core::FileMode::Regular | oak_core::FileMode::Executable
                    )
                };
                let chmod_only = regular(be.mode)
                    && regular(pe.mode)
                    && base.as_ref().is_some_and(|e| regular(e.mode));
                let mode = if be.mode == pe.mode {
                    Some(be.mode)
                } else if chmod_only && base.as_ref().is_some_and(|e| e.mode == be.mode) {
                    Some(pe.mode)
                } else if chmod_only && base.as_ref().is_some_and(|e| e.mode == pe.mode) {
                    Some(be.mode)
                } else {
                    None
                };
                let base_bytes = match base {
                    Some(entry) => {
                        let blob = conflict_blob(repo, &path, &entry.blob_hash)?;
                        blob.content
                    }
                    None => Vec::new(),
                };

                // NUL-containing bytes are binary even when valid UTF-8.
                // The merge base is also an input: invalid base bytes must
                // not silently become an empty text ancestor.
                if [&base_bytes, &bb.content, &pb.content]
                    .iter()
                    .any(|bytes| oak_core::diff::is_binary(bytes))
                {
                    entries.push(be);
                    binary_conflict_paths.push(path);
                    continue;
                }

                let base_text = String::from_utf8(base_bytes);
                let branch_text = String::from_utf8(bb.content.clone());
                let parent_text = String::from_utf8(pb.content.clone());

                match (base_text, branch_text, parent_text) {
                    (Ok(base_text), Ok(bt), Ok(pt)) => {
                        let merged =
                            create_conflict_content(&base_text, &bt, &pt, branch_name, parent_name);
                        // Both sides editing the same file only means the
                        // manifest hashes diverge — NOT that the edits collide.
                        // Non-overlapping hunks merge cleanly; only the merge's
                        // own conflict verdict makes this a conflict. (Scanning
                        // the output for markers instead once missed markers
                        // glued onto an unterminated last line, and the sync
                        // committed the markered file as clean.)
                        let blob_hash = repo.put_blob(merged.content.into_bytes())?;
                        entries.push(ManifestEntry {
                            path: path.clone(),
                            blob_hash,
                            mode: mode.unwrap_or(be.mode),
                        });
                        if merged.conflicted || mode.is_none() {
                            conflict_paths.push(path);
                        }
                    }
                    _ => {
                        // Binary: keep branch version
                        entries.push(be);
                        binary_conflict_paths.push(path);
                    }
                }
            }
            (Some(be), None) => {
                // Parent deleted, branch modified
                entries.push(be);
                conflict_paths.push(path);
            }
            (None, Some(pe)) => {
                // Branch deleted, parent modified
                entries.push(pe);
                conflict_paths.push(path);
            }
            (None, None) => {
                // Both deleted — nothing to add (shouldn't appear in conflicts)
            }
        }
    }

    Ok(ConflictResolution {
        entries,
        conflict_paths,
        binary_conflict_paths,
    })
}

/// A blob a conflict resolution reads. The empty blob is implied by its hash,
/// so it is materialized rather than reported missing (a server once shipped
/// manifests without it).
fn conflict_blob(repo: &dyn Repository, path: &str, hash: &Hash) -> Result<oak_core::Blob> {
    oak_core::ensure_empty_blob(repo, hash)?;
    if let Some(blob) = repo.get_blob(hash)? {
        return Ok(blob);
    }
    Err(unreadable_conflict_error(repo, path, hash)?)
}

/// Why a conflicting file's content is absent, as the error the user can act
/// on: content withheld under path permissions needs an access grant, and a
/// conflict outside the sparse cone needs the cone widened (so the content is
/// downloaded and the conflict can be written and resolved). Anything else is
/// genuinely incomplete local data.
fn unreadable_conflict_error(repo: &dyn Repository, path: &str, hash: &Hash) -> Result<OakError> {
    if super::restricted::load_restricted_blobs(repo).contains(hash.as_str()) {
        return Ok(OakError::RestrictedContent(format!(
            "merge conflict on '{path}', whose content is under a restricted path and withheld by the server; it can't be merged locally ({})",
            super::restricted::ACCESS_HINT
        )));
    }
    if active_cone(repo)?.is_some_and(|cone| !cone.covers(path)) {
        return Ok(sparse_conflict_error(&[path]));
    }
    Ok(incomplete_blob_error(
        &format!("conflict resolution for '{path}'"),
        std::slice::from_ref(hash),
    ))
}

/// Conflicts outside the sparse cone can't be written to the working tree.
pub(crate) fn sparse_conflict_error(paths: &[&str]) -> OakError {
    let first = paths.first().copied().unwrap_or_default();
    OakError::MergeFailed(format!(
        "merge conflict outside the active sparse cone: {}. Widen the cone with `oak sparse add {first}` and retry so the conflict can be materialized and resolved",
        paths.join(", ")
    ))
}

/// Refuse a conflicted merge whose conflicts lie outside the sparse cone:
/// the conflict write-out skips them, so they could never be resolved.
pub(crate) fn refuse_conflicts_outside_cone<'a>(
    repo: &dyn Repository,
    conflicts: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    let Some(cone) = active_cone(repo)? else {
        return Ok(());
    };
    let mut hidden: Vec<&str> = conflicts
        .into_iter()
        .map(String::as_str)
        .filter(|path| !cone.covers(path))
        .collect();
    if hidden.is_empty() {
        return Ok(());
    }
    hidden.sort_unstable();
    hidden.dedup();
    Err(sparse_conflict_error(&hidden))
}

/// Push the current branch before a server-side squash-merge, so the server
/// merges the tip we actually have. Pushing also guarantees the server's
/// branch head equals the local one on return: the push protocol CAS-checks
/// the expected branch head and errors on divergence, and that error aborts
/// the merge.
async fn push_branch_for_merge(
    ctx: &crate::resolve::RepoContext,
    branch_name: &str,
    suppress_result: bool,
) -> Result<()> {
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
    let api_key = super::credentials::effective_token_for_repository(&remote, &repo);

    if suppress_result {
        return super::push::push_async_suppressing_result(
            &repo,
            &ctx.work_tree,
            &remote,
            &owner,
            &repo_name,
            Some(branch_name),
            false,
            api_key.as_deref(),
        )
        .await;
    }

    super::push::push_async(
        &repo,
        &ctx.work_tree,
        &remote,
        &owner,
        &repo_name,
        Some(branch_name),
        false,
        api_key.as_deref(),
    )
    .await
}

/// Output of [`create_conflict_content`].
pub(crate) struct MergedText {
    /// The whole merged file: clean, or with conflict markers around the
    /// diverging hunks.
    pub content: String,
    /// Whether the 3-way merge conflicted. This is the merge's own verdict —
    /// never re-derive it by scanning `content` for markers: a clean merge of
    /// a file that legitimately contains marker lines is still clean.
    pub conflicted: bool,
}

/// 3-way line merge of `branch_text` and `parent_text` against the common
/// ancestor `base_text`. Non-conflicting hunks come through clean; only the
/// diverging regions get wrapped in standard conflict markers (each on a
/// line of its own) labelled with the branch names.
///
/// Callers must NOT assume the result is conflicted just because both sides
/// touched the file: diverging manifest hashes only mean both edited it, and
/// non-overlapping edits merge into clean, marker-free output. Use
/// [`MergedText::conflicted`] to decide whether the path is a conflict.
pub(crate) fn create_conflict_content(
    base_text: &str,
    branch_text: &str,
    parent_text: &str,
    branch_name: &str,
    parent_name: &str,
) -> MergedText {
    let conflicted = match oak_core::three_way_merge_text(base_text, branch_text, parent_text) {
        oak_core::TextMerge::Clean(content) => {
            return MergedText {
                content,
                conflicted: false,
            }
        }
        oak_core::TextMerge::Conflicted(content) => content,
    };
    // diffy hardcodes the marker labels "ours" / "theirs" (and "original"
    // for the base section of its default diff3 conflict style). Rewrite the
    // side labels to the actual branch names so the user can tell which
    // side is which.
    let ours_line = format!("{OURS_MARKER} ours");
    let theirs_line = format!("{THEIRS_MARKER} theirs");
    let mut content = String::with_capacity(conflicted.len());
    for line in conflicted.split_inclusive('\n') {
        match line.strip_suffix('\n') {
            Some(marker) if marker == ours_line => {
                content.push_str(&format!("{OURS_MARKER} {branch_name}\n"));
            }
            Some(marker) if marker == theirs_line => {
                content.push_str(&format!("{THEIRS_MARKER} {parent_name}\n"));
            }
            _ => content.push_str(line),
        }
    }
    MergedText {
        content,
        conflicted: true,
    }
}

// Conflict markers — kept as concat!() of two halves so that this very file
// (which contains the find_conflict_markers scanner below) doesn't trip its
// own naive substring check. The compiler still folds these to constants.
pub(crate) const OURS_MARKER: &str = concat!("<<<<", "<<<");
/// Opens the base section of a diff3-style block (diffy's default style):
/// `<<<<<<< ours` / `||||||| original` / `=======` / `>>>>>>> theirs`.
pub(crate) const BASE_MARKER: &str = concat!("||||", "|||");
pub(crate) const THEIRS_MARKER: &str = concat!(">>>>", ">>>");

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

/// The merge base's flattened manifest, without requiring its blob *content*
/// to be local. Mount pulls run over a lazy cache that holds blob metadata
/// (sizes, chunk refs) without content and hydrates blobs on demand —
/// demanding every base blob up front would force-hydrate the whole repo (and
/// made `oak pull` in a fresh mount fail outright). The mount merge planner
/// fetches exactly the blobs the 3-way merge needs (see
/// `mount::pull::plan_merge`), so manifest-level resolution is enough here.
pub(crate) fn find_lca_manifest_for_lazy_cache(
    repo: &dyn Repository,
    branch_a: &str,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
) -> Result<Manifest> {
    let left = repo.get_branch_head(branch_a)?;
    let right = match branch_b_head {
        Some(head) => Some(head.clone()),
        None => repo.get_branch_head(branch_b)?,
    };
    if let (Some(left), Some(right)) = (&left, &right) {
        if nearby_ancestor_base(repo, left, right)?.is_none() {
            let a = collect_ancestors_from_head(repo, left)?;
            let b = collect_ancestors_from_head(repo, right)?;
            if best_base_set(&a, &b).len() > 1 {
                // The lazy planner cannot carry a synthesized blob overlay or
                // unresolved virtual-base conflicts. Never silently fall back to
                // one arbitrary base. A normal clone uses the shared overlay.
                return Err(OakError::InvalidArgument(
                "criss-cross merge requires a combined base; pull this branch in a regular clone, then refresh the mount".into(),
            ));
            }
        }
    }
    match resolve_merge_base_impl(repo, branch_a, branch_b, branch_b_head, false)? {
        MergeBaseResolution::CommonAncestor(manifest)
        | MergeBaseResolution::DeclaredRoot(manifest) => Ok(manifest),
        MergeBaseResolution::Virtual(base) => Ok(base.manifest),
        MergeBaseResolution::Unavailable(reason) => Err(reason.to_error(branch_a, branch_b)),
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
    /// `link_gaps`: when a local candidate exists, the first-parent gap below
    /// it. Fetching it never certifies anything by itself; a hydrating caller
    /// may add it so later rounds can link deep blocking gaps into the
    /// candidate's ancestry instead of walking them to the root.
    IncompleteAncestry {
        missing: Vec<Hash>,
        link_gaps: Vec<Hash>,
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
    resolve_merge_base_impl_from_heads(
        repo,
        branch_a,
        branch_a_head,
        branch_a_parent,
        branch_b,
        branch_b_head,
        true,
    )
}

fn resolve_merge_base_impl(
    repo: &dyn Repository,
    branch_a: &str,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
    require_blobs: bool,
) -> Result<MergeBaseResolution> {
    let branch_a_head = repo.get_branch_head(branch_a)?;
    let branch_a_parent = repo
        .get_branch(branch_a)?
        .and_then(|branch| branch.parent_branch);
    let branch_b_head_owned = match branch_b_head {
        Some(head) => Some(head.clone()),
        None => repo.get_branch_head(branch_b)?,
    };
    resolve_merge_base_impl_from_heads(
        repo,
        branch_a,
        branch_a_head.as_ref(),
        branch_a_parent.as_deref(),
        branch_b,
        branch_b_head_owned.as_ref(),
        require_blobs,
    )
}

fn resolve_merge_base_impl_from_heads(
    repo: &dyn Repository,
    branch_a: &str,
    branch_a_head: Option<&Hash>,
    branch_a_parent: Option<&str>,
    branch_b: &str,
    branch_b_head: Option<&Hash>,
    require_blobs: bool,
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
    let commit = repo.get_commit(&hash)?.ok_or_else(|| {
        incomplete_ancestry_error(branch_a, branch_b, std::slice::from_ref(&hash))
    })?;
    let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? else {
        return Ok(MergeBaseResolution::Unavailable(
            MergeBaseUnavailable::IncompleteManifestData {
                missing: vec![commit.manifest_hash],
            },
        ));
    };
    if require_blobs {
        let missing = missing_blobs_in_manifest(repo, &manifest, None)?;
        if !missing.is_empty() {
            return Ok(MergeBaseResolution::Unavailable(
                MergeBaseUnavailable::IncompleteBlobData { missing },
            ));
        }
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
        if let Some(base) = nearby_ancestor_base(repo, left, right)? {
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
                        link_gaps: Vec::new(),
                    },
                ));
            }
            return Ok(MergeBaseIdentity::Commit(hash));
        }
        CommonAncestorCertificate::Uncertified { missing, link_gaps } => {
            return Ok(MergeBaseIdentity::Unavailable(
                MergeBaseUnavailable::IncompleteAncestry { missing, link_gaps },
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
                link_gaps: Vec::new(),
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
    let manifest = repo.get_manifest(&commit.manifest_hash)?.ok_or_else(|| {
        incomplete_manifest_error(left, right, std::slice::from_ref(&commit.manifest_hash))
    })?;
    let missing_blobs = missing_blobs_in_manifest(repo, &manifest, cone)?;
    if !missing_blobs.is_empty() {
        return Err(incomplete_blob_error(
            &format!("snapshot for '{left}' while merging with '{right}'"),
            &missing_blobs,
        ));
    }
    Ok(manifest)
}

fn missing_blobs_in_manifest(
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
    let restricted = super::restricted::load_restricted_blobs(repo);
    let known_lost = super::known_loss::load_known_lost_blobs(repo);
    // The empty blob is reconstructible from its hash, so a snapshot missing
    // only that is not torn — it's a repo whose server never shipped the
    // zero-byte object. Materialize it instead of blocking status/commit/merge
    // with `IncompleteBlobData`, which is what left users unable to commit
    // even after recreating the empty file by hand.
    oak_core::ensure_empty_blobs_in_manifest(repo, manifest)?;
    let candidates: Vec<&Hash> = manifest
        .entries
        .iter()
        .filter(|entry| {
            !(cone.is_some_and(|cone| !cone.covers(&entry.path))
                || restricted.contains(entry.blob_hash.as_str())
                || known_lost.contains(entry.blob_hash.as_str()))
        })
        .map(|entry| &entry.blob_hash)
        .collect();
    let checked_every_entry = candidates.len() == manifest.entries.len();
    let present = repo.has_blobs(&candidates)?;
    let missing: Vec<Hash> = candidates
        .into_iter()
        .zip(present)
        .filter(|(_, present)| !present)
        .map(|(hash, _)| hash.clone())
        .collect();
    if missing.is_empty() && checked_every_entry {
        // Best effort: a read-only connection just checks again next time.
        let _ = repo.set_metadata(MetadataKey::HydratedTree, manifest.hash.as_str());
    }
    Ok(missing)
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
        let Some(commit) = repo.get_commit(hash)? else {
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
    ancestors: Vec<Hash>,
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

fn base_manifest(repo: &dyn Repository, head: &Hash) -> Result<Manifest> {
    let commit = repo.get_commit(head)?.ok_or_else(|| {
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

pub(crate) fn virtual_merge_base(
    repo: &dyn Repository,
    left: Option<&Hash>,
    right: Option<&Hash>,
) -> Result<Option<VirtualMergeBase>> {
    let (Some(left), Some(right)) = (left, right) else {
        return Ok(None);
    };
    if nearby_ancestor_base(repo, left, right)?.is_some() {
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
                            return Ok(bytes.clone());
                        }
                        repo.get_blob(&entry.blob_hash)?
                            .map(|b| b.content)
                            .ok_or_else(|| {
                                incomplete_blob_error(
                                    "virtual merge base",
                                    std::slice::from_ref(&entry.blob_hash),
                                )
                            })
                    };
                    let (a, b, c) = (bytes(ancestor)?, bytes(Some(ours))?, bytes(Some(theirs))?);
                    if ![&a, &b, &c].iter().any(|b| oak_core::diff::is_binary(b)) {
                        if let (Ok(a), Ok(b), Ok(c)) = (
                            std::str::from_utf8(&a),
                            std::str::from_utf8(&b),
                            std::str::from_utf8(&c),
                        ) {
                            let merged = create_conflict_content(a, b, c, "base-a", "base-b");
                            if !merged.conflicted {
                                let content = merged.content.into_bytes();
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
        manifest: Manifest::new(entries),
        blobs,
        conflicts,
    })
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
            let Some(commit) = repo.get_commit(&cursor)? else {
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
fn collect_ancestors_from_head(repo: &dyn Repository, head: &Hash) -> Result<AncestorWalk> {
    collect_ancestors_bounded(repo, head, None)
}

fn collect_ancestors_bounded(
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
        let Some(commit) = repo.get_commit(&hash)? else {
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

    Ok(AncestorWalk {
        ancestors,
        parents,
        first_parents,
        missing_edges,
        residual_scan_incomplete: !queue.is_empty(),
    })
}

/// Complete the merge: create commit, update heads, close branch, switch.
///
/// `worktree_from` is the root the working tree holds when it must move to
/// the merge result (by tree diff); `None` leaves it alone — after a
/// conflict resolution it already holds the result.
#[allow(clippy::too_many_arguments)]
fn complete_merge(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    parent_name: &str,
    parent_head: Option<Hash>,
    branch_head: Option<Hash>,
    merged: &MergedTree,
    worktree_from: Option<&Hash>,
) -> Result<()> {
    let parent_root = match &parent_head {
        Some(ph) => {
            repo.get_commit(ph)?
                .ok_or_else(|| OakError::IncompleteCommitData {
                    context: format!("parent head for '{parent_name}'"),
                    missing: ph.short().to_string(),
                })?
                .manifest_hash
        }
        None => oak_core::Tree::empty_hash(),
    };
    let file_changes = merge_tree::commit_file_changes(
        repo,
        &merged.trees,
        &parent_root,
        &merged.root,
        branch_name,
        parent_name,
    )?;
    // Plan the working-tree update, and check its blobs, before any ref
    // moves: a head past the tree on disk would let the next commit revert
    // the merge.
    let worktree = match worktree_from {
        Some(from) => Some(merge_tree::WorktreeDiff::plan(
            repo,
            &merged.trees,
            from,
            &merged.root,
            merge_tree::Removed::Delete,
            branch_name,
            parent_name,
        )?),
        None => None,
    };

    let author = super::commit::get_author();

    // Local merge commits don't carry messages: a real message only gets
    // attached when the server squash-merges a feature branch onto main,
    // and that path uses the source branch's description.
    let commit_hash = repo.put_tree_commit_and_advance_refs(
        parent_name.to_string(),
        parent_head,
        branch_head,
        merged.root.clone(),
        &merged.trees,
        author,
        None,
        chrono::Utc::now(),
        file_changes,
    )?;

    if let Some(worktree) = worktree {
        // Update before removing or closing the source branch. If the worktree
        // update fails, the checkout still points at the branch being resolved.
        worktree.apply(lock, root, repo)?;
    }

    repo.set_current_branch(parent_name)?;
    // The merged-from branch's work now lives on the parent — drop its row
    // so it stops showing up in `oak switch` / `oak branch list`. Backends
    // without delete support (git sidecar) fall back to closing it; both
    // calls are metadata-only and tolerated as best-effort.
    let _ = repo.update_branch_status(branch_name, BranchStatus::Closed);
    let removed = repo.delete_branch(branch_name).is_ok();

    output::success(&format!(
        "Merged '{}{}{}' into '{}{}{}'",
        output::colors::BOLD,
        branch_name,
        output::colors::RESET,
        output::colors::BOLD,
        parent_name,
        output::colors::RESET,
    ));
    output::item(&format!(
        "commit {}{}{}",
        output::colors::CYAN,
        commit_hash.short(),
        output::colors::RESET,
    ));
    output::item(&format!(
        "branch '{}' {}, switched to '{}{}{}'",
        branch_name,
        if removed { "removed" } else { "closed" },
        output::colors::BOLD,
        parent_name,
        output::colors::RESET,
    ));

    Ok(())
}

fn load_merge_state(repo: &dyn Repository, path: &Path) -> Result<Option<MergeState>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    let state: MergeState = serde_json::from_str(&raw).map_err(|e| {
        OakError::Io(std::io::Error::other(format!(
            "invalid merge state '{}': {e}",
            path.display()
        )))
    })?;
    if !repo.has_tree(&Hash(state.merged_manifest_hash.clone()))? {
        return Err(incomplete_manifest_error(
            "merge state",
            "recorded merge",
            std::slice::from_ref(&Hash(state.merged_manifest_hash)),
        ));
    }
    Ok(Some(state))
}

fn recompute_merge_state(
    repo: &dyn Repository,
    branch_name: &str,
    parent_name: &str,
) -> Result<MergeState> {
    let branch_head = repo
        .get_branch_head(branch_name)?
        .ok_or_else(|| OakError::BranchNotFound(branch_name.to_string()))?;
    let parent_head = repo
        .get_branch_head(parent_name)?
        .ok_or_else(|| OakError::BranchNotFound(parent_name.to_string()))?;
    let branch_commit =
        repo.get_commit(&branch_head)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: branch_head.short().to_string(),
            })?;
    let parent_commit =
        repo.get_commit(&parent_head)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("parent head for '{parent_name}'"),
                missing: parent_head.short().to_string(),
            })?;
    let branch_root = branch_commit.manifest_hash;
    let parent_root = parent_commit.manifest_hash;
    merge_tree::require_root(repo, &branch_root, branch_name, parent_name)?;
    merge_tree::require_root(repo, &parent_root, branch_name, parent_name)?;
    let base_root = find_lca_root_with_parent(repo, branch_name, parent_name, Some(&parent_head))?;

    let merge = merge_tree::merge_roots(
        repo,
        &base_root,
        &branch_root,
        &parent_root,
        branch_name,
        parent_name,
        (Some(&branch_head), Some(&parent_head)),
    )?;
    merge.merged.store(repo)?;

    Ok(MergeState {
        merged_manifest_hash: merge.merged.root.0,
        conflict_paths: merge
            .conflict_paths
            .into_iter()
            .chain(merge.binary_conflict_paths)
            .collect(),
    })
}

#[allow(clippy::too_many_arguments)]
fn scope_merge_commit_to_recorded_merge(
    _lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    ignore: &IgnorePatterns,
    merged: &Manifest,
    scanned: &Manifest,
    conflict_paths: &[String],
    branch_name: &str,
    parent_name: &str,
    branch_head: Option<&Hash>,
) -> Result<Manifest> {
    use std::collections::HashMap;

    let conflicts: HashSet<&str> = conflict_paths.iter().map(|s| s.as_str()).collect();
    let mut disk: HashMap<&str, &ManifestEntry> = scanned
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let merged_by_path: HashMap<&str, &ManifestEntry> = merged
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();

    let mut entries = Vec::with_capacity(merged.entries.len());
    for entry in &merged.entries {
        if conflicts.contains(entry.path.as_str()) {
            if let Some(resolved) = disk.get(entry.path.as_str()) {
                entries.push((*resolved).clone());
            }
        } else {
            entries.push(entry.clone());
        }
    }
    let final_manifest = Manifest::new(entries);
    let final_paths: HashSet<&str> = final_manifest
        .entries
        .iter()
        .map(|e| e.path.as_str())
        .collect();

    let mut deleted: HashSet<String> = HashSet::new();
    let mut case_renames = CaseRenames::new(&final_manifest);
    if let Some(bh) = branch_head {
        let branch_commit = repo
            .get_commit(bh)?
            .ok_or_else(|| OakError::IncompleteCommitData {
                context: format!("branch head for '{branch_name}'"),
                missing: bh.short().to_string(),
            })?;
        // Sparse checkouts hold bytes only for the cone; this pass only
        // compares hashes, so out-of-cone content needn't be local.
        let branch_manifest = manifest_for_commit_or_unavailable_in_cone(
            repo,
            &branch_commit,
            branch_name,
            parent_name,
            active_cone(repo)?.as_ref(),
        )?;
        for entry in &branch_manifest.entries {
            if final_paths.contains(entry.path.as_str()) {
                continue;
            }
            let Some(on_disk) = disk.get(entry.path.as_str()) else {
                continue;
            };
            let file_path = root.join(&entry.path);
            match fs::symlink_metadata(&file_path) {
                Ok(md) if !md.is_dir() => {}
                _ => continue,
            }
            // A final file under another case spelling, whatever its
            // content: renamed below instead.
            if case_renames.claims(root, &entry.path) {
                continue;
            }
            if on_disk.blob_hash != entry.blob_hash || on_disk.mode != entry.mode {
                continue;
            }
            fs::remove_file(&file_path)?;
            deleted.insert(entry.path.clone());
        }
    }
    let (respelled, cache_upserts) = respell_dropped_paths(root, case_renames, &mut disk);
    if !deleted.is_empty() || !respelled.is_empty() {
        let deleted_list: Vec<String> = deleted.iter().cloned().collect();
        let pruned = [deleted_list.as_slice(), &respelled].concat();
        repo.update_stat_cache(&cache_upserts, &pruned)?;
        crate::materialize::prune_emptied_dirs(root, ignore, &deleted_list)?;
    }

    let mut dirty = Vec::new();
    for (&path, entry) in &disk {
        if conflicts.contains(path) || deleted.contains(path) {
            continue;
        }
        match merged_by_path.get(path) {
            Some(m) if m.blob_hash == entry.blob_hash && m.mode == entry.mode => {}
            _ => dirty.push(path.to_string()),
        }
    }
    for entry in &merged.entries {
        if !conflicts.contains(entry.path.as_str()) && !disk.contains_key(entry.path.as_str()) {
            dirty.push(format!("{} (locally deleted)", entry.path));
        }
    }

    if !dirty.is_empty() {
        dirty.sort();
        output::warning(&format!(
            "{} file(s) with local changes unrelated to this merge were NOT included in the merge commit and remain uncommitted:",
            dirty.len()
        ));
        const LIST_LIMIT: usize = 10;
        for path in dirty.iter().take(LIST_LIMIT) {
            output::info(&format!("  {path}"));
        }
        if dirty.len() > LIST_LIMIT {
            output::info(&format!("  … and {} more", dirty.len() - LIST_LIMIT));
        }
        output::info("Review them with 'oak status'; a plain 'oak commit' will include them.");
    }

    Ok(final_manifest)
}

/// The conflict write-out deletes nothing, so on a case-insensitive
/// filesystem a file the merge renamed by case alone is still on disk under
/// the branch's spelling at `--continue`. Rename the dropped paths
/// `case_renames` claimed to the final spelling, and re-key `disk` (the scan)
/// to match so the dirty report compares each file with the merge result
/// under its final path. Returns the old spellings, whose stat-cache rows are
/// stale, and fresh rows for the renamed files with their scanned content (a
/// rename changes ctime; symlinks are never cached).
pub(crate) fn respell_dropped_paths<'a>(
    root: &Path,
    case_renames: CaseRenames<'a>,
    disk: &mut HashMap<&'a str, &ManifestEntry>,
) -> (Vec<String>, Vec<(String, oak_core::StatCacheEntry)>) {
    let mut respelled = Vec::new();
    let mut cache_upserts = Vec::new();
    for (from, to) in case_renames.rename_kept(root) {
        if let Some(scanned) = disk.remove(from.as_str()) {
            if scanned.mode != FileMode::Symlink {
                cache_upserts.extend(super::commit::stat_cache_upsert(
                    to,
                    &root.join(to),
                    &scanned.blob_hash,
                ));
            }
            disk.insert(to, scanned);
        }
        respelled.push(from);
    }
    (respelled, cache_upserts)
}

/// Continue a merge after conflicts have been resolved
fn merge_continue(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let repo = ctx.open()?;

    let merge_head_path = ctx.oak_dir.join("MERGE_HEAD");
    let merge_msg_path = ctx.oak_dir.join("MERGE_MSG");
    let merge_state_path = ctx.oak_dir.join("MERGE_STATE");

    if !merge_head_path.exists() {
        return Err(OakError::NoMergeInProgress);
    }

    // Read merge state
    let merge_head_content = fs::read_to_string(&merge_head_path)?;
    let mut lines = merge_head_content.lines();
    let parent_name = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt MERGE_HEAD".to_string()))?
        .to_string();
    let branch_name = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt MERGE_HEAD".to_string()))?
        .to_string();

    let ignore = IgnorePatterns::new(root)?;
    let merge_state = match load_merge_state(repo.as_ref(), &merge_state_path)? {
        Some(state) => state,
        None => match recompute_merge_state(repo.as_ref(), &branch_name, &parent_name) {
            Ok(state) => state,
            Err(
                e @ (OakError::IncompleteAncestry { .. }
                | OakError::IncompleteManifestData { .. }
                | OakError::IncompleteCommitData { .. }
                | OakError::IncompleteBlobData { .. }
                | OakError::NoVerifiedCommonAncestor { .. }),
            ) => return Err(e),
            Err(OakError::MergeFailed(msg)) if msg.contains("no verified common ancestor") => {
                return Err(OakError::MergeFailed(msg));
            }
            Err(e) => {
                return Err(OakError::MergeFailed(format!(
                    "merge state is missing and the merge result could not be reconstructed: {e}"
                )));
            }
        },
    };

    let conflicted = find_conflict_marker_delimiters_in_paths(root, &merge_state.conflict_paths)?;

    if !conflicted.is_empty() {
        output::error(&format!(
            "{} file(s) still have conflict markers:",
            conflicted.len()
        ));
        for p in &conflicted {
            output::info(&format!("  {p}"));
        }
        output::info("Edit these files to resolve conflicts, then run 'oak merge --continue'");
        return Err(OakError::MergeConflict(conflicted.len()));
    }

    // Re-hash the working tree from disk, then scope the merge commit to the
    // recorded merge result plus the user's conflict resolutions.
    let entries =
        crate::commands::commit::scan_working_dir_no_cache(root, root, repo.as_ref(), &ignore)?;
    let scanned = Manifest::new(entries);

    let parent_head = repo.get_branch_head(&parent_name)?;
    let branch_head = repo.get_branch_head(&branch_name)?;
    let recorded = repo
        .get_manifest(&Hash(merge_state.merged_manifest_hash.clone()))?
        .ok_or_else(|| {
            OakError::MergeFailed(format!(
                "merge state references missing manifest {}",
                merge_state.merged_manifest_hash
            ))
        })?;
    let merged_manifest = scope_merge_commit_to_recorded_merge(
        &lock,
        repo.as_ref(),
        root,
        &ignore,
        &recorded,
        &scanned,
        &merge_state.conflict_paths,
        &branch_name,
        &parent_name,
        branch_head.as_ref(),
    )?;

    complete_merge(
        &lock,
        repo.as_ref(),
        root,
        &branch_name,
        &parent_name,
        parent_head,
        branch_head,
        &MergedTree::from_entries(&merged_manifest.entries)?,
        None,
    )?;

    // Clean up merge state files
    fs::remove_file(&merge_head_path)?;
    fs::remove_file(&merge_msg_path)?;
    fs::remove_file(&merge_state_path).ok();

    Ok(())
}

/// Abort a merge in progress
fn merge_abort(path: &Path) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let lock = WorkdirLock::acquire(&ctx.oak_dir)?;
    let root = &ctx.work_tree;
    let repo = ctx.open()?;

    let merge_head_path = ctx.oak_dir.join("MERGE_HEAD");
    let merge_msg_path = ctx.oak_dir.join("MERGE_MSG");
    let merge_state_path = ctx.oak_dir.join("MERGE_STATE");

    if !merge_head_path.exists() {
        return Err(OakError::NoMergeInProgress);
    }

    let restore_status = abort_recorded_merge_state(
        &lock,
        root,
        repo.as_ref(),
        &merge_head_path,
        &merge_msg_path,
        &merge_state_path,
    );

    if restore_status == AbortRestoreStatus::Restored {
        output::success("Merge aborted, working directory restored");
    } else if restore_status == AbortRestoreStatus::PartiallyRestored {
        output::success(
            "Merge aborted; working directory partially restored and untracked files preserved",
        );
    } else {
        output::success("Merge aborted; working directory left unchanged");
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbortRestoreStatus {
    Restored,
    PartiallyRestored,
    LeftUnchanged,
}

pub(crate) fn abort_recorded_merge_state(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    head_path: &Path,
    msg_path: &Path,
    state_path: &Path,
) -> AbortRestoreStatus {
    let head_content = match fs::read_to_string(head_path) {
        Ok(content) => content,
        Err(err) => {
            output::warning(&format!(
                "Could not read in-progress state '{}': {err}; state files will be cleared and the working tree left unchanged.",
                head_path.display()
            ));
            clear_in_progress_state(head_path, msg_path, state_path);
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let mut lines = head_content.lines();
    let parent_name = lines.next().unwrap_or("_abort").to_string();
    let Some(branch_name) = lines.next().map(str::to_string) else {
        output::warning(
            "In-progress state is corrupt; state files will be cleared and the working tree left unchanged.",
        );
        clear_in_progress_state(head_path, msg_path, state_path);
        return AbortRestoreStatus::LeftUnchanged;
    };

    let recorded_manifest = abort_recorded_manifest(repo, state_path);
    let restore_status = restore_abort_worktree(
        lock,
        root,
        repo,
        &branch_name,
        &parent_name,
        recorded_manifest,
    );
    clear_in_progress_state(head_path, msg_path, state_path);
    restore_status
}

fn restore_abort_worktree(
    lock: &WorkdirLock,
    root: &Path,
    repo: &dyn Repository,
    branch_name: &str,
    parent_name: &str,
    recorded_manifest: Option<Manifest>,
) -> AbortRestoreStatus {
    let head_hash = match repo.get_branch_head(branch_name) {
        Ok(head) => head,
        Err(err) => {
            output::warning(&format!(
                "Could not read current branch HEAD; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let Some(head_hash) = head_hash else {
        output::warning(
            "Current branch has no HEAD; state was cleared, but the working tree was left unchanged.",
        );
        return AbortRestoreStatus::LeftUnchanged;
    };
    let commit = match repo.get_commit(&head_hash) {
        Ok(Some(commit)) => commit,
        Ok(None) => {
            output::warning(&format!(
                "Current branch HEAD commit {} is missing locally; state was cleared, but the working tree was left unchanged.",
                head_hash.short()
            ));
            output::warning(
                "Run `oak fetch` or `oak pull --force` to repair local history before committing.",
            );
            return AbortRestoreStatus::LeftUnchanged;
        }
        Err(err) => {
            output::warning(&format!(
                "Could not load current branch HEAD commit; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let cone = match active_cone(repo) {
        Ok(cone) => cone,
        Err(err) => {
            output::warning(&format!(
                "Could not read the sparse cone; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let manifest = match manifest_for_commit_or_unavailable_in_cone(
        repo,
        &commit,
        branch_name,
        parent_name,
        cone.as_ref(),
    ) {
        Ok(manifest) => manifest,
        Err(
            err @ (OakError::IncompleteManifestData { .. }
            | OakError::IncompleteCommitData { .. }
            | OakError::IncompleteBlobData { .. }),
        ) => {
            output::warning(&format!(
                "Current branch snapshot is incomplete locally; state was cleared, but the working tree was left unchanged: {err}"
            ));
            output::warning(
                "Run `oak fetch` or `oak pull --force` to repair local history before committing.",
            );
            return AbortRestoreStatus::LeftUnchanged;
        }
        Err(err) => {
            output::warning(&format!(
                "Could not load current branch snapshot; state was cleared, but the working tree was left unchanged: {err}"
            ));
            return AbortRestoreStatus::LeftUnchanged;
        }
    };
    let delete = recorded_manifest
        .as_ref()
        .map(|old| DeleteScope::TrackedRemoved { old })
        .unwrap_or(DeleteScope::Nothing);
    // Every non-withheld in-cone blob was proved local above; withheld
    // (restricted, declared lost) files are the only ones that may skip.
    let withheld = !super::restricted::restricted_paths_in_manifest(repo, &manifest).is_empty()
        || !super::known_loss::known_lost_paths_in_manifest(repo, &manifest).is_empty();
    match apply_manifest(
        lock,
        root,
        repo,
        &manifest,
        ApplyOpts {
            delete,
            missing_blobs: if withheld {
                crate::materialize::MissingBlobs::Skip
            } else {
                crate::materialize::MissingBlobs::Error
            },
            ..ApplyOpts::default()
        },
    ) {
        Ok(_) if recorded_manifest.is_some() => AbortRestoreStatus::Restored,
        Ok(_) => {
            output::warning(
                "Recorded merge result was unavailable; merge-added paths may remain in the working tree.",
            );
            AbortRestoreStatus::PartiallyRestored
        }
        Err(err) => {
            output::warning(&format!(
                "Could not restore the working tree while aborting; state was cleared, but files may still contain conflict content: {err}"
            ));
            AbortRestoreStatus::PartiallyRestored
        }
    }
}

fn clear_in_progress_state(head_path: &Path, msg_path: &Path, state_path: &Path) {
    fs::remove_file(head_path).ok();
    fs::remove_file(msg_path).ok();
    fs::remove_file(state_path).ok();
}

fn abort_recorded_manifest(repo: &dyn Repository, state_path: &Path) -> Option<Manifest> {
    if !state_path.exists() {
        return None;
    }
    let raw = match fs::read_to_string(state_path) {
        Ok(raw) => raw,
        Err(err) => {
            output::warning(&format!(
                "Could not read merge state for tracked cleanup: {err}"
            ));
            return None;
        }
    };
    #[derive(Deserialize)]
    struct RecordedState {
        merged_manifest_hash: String,
    }
    let state: RecordedState = match serde_json::from_str(&raw) {
        Ok(state) => state,
        Err(err) => {
            output::warning(&format!(
                "Could not parse merge state for tracked cleanup: {err}"
            ));
            return None;
        }
    };
    let manifest_hash = Hash(state.merged_manifest_hash);
    match repo.get_manifest(&manifest_hash) {
        Ok(Some(manifest)) => Some(manifest),
        Ok(None) => {
            output::warning(&format!(
                "Recorded merge manifest {} is missing; preserving untracked and merge-added paths.",
                manifest_hash.short()
            ));
            None
        }
        Err(err) => {
            output::warning(&format!(
                "Could not load merge manifest for tracked cleanup: {err}"
            ));
            None
        }
    }
}

/// Recursively scan for files containing conflict markers
pub(crate) fn find_conflict_markers(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
) -> Result<Vec<String>> {
    let mut conflicted = Vec::new();

    if !dir.exists() {
        return Ok(conflicted);
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();

        if ignore.is_ignored(relative, file_type.is_dir()) {
            continue;
        }

        if file_type.is_dir() {
            conflicted.extend(find_conflict_markers(&path, root, ignore)?);
        } else if file_type.is_file() {
            if let Ok(content) = fs::read_to_string(&path) {
                if content_has_conflict_markers(&content) {
                    conflicted.push(relative.to_string_lossy().to_string());
                }
            }
        }
    }

    Ok(conflicted)
}

pub(crate) fn find_conflict_marker_delimiters(
    dir: &Path,
    root: &Path,
    ignore: &IgnorePatterns,
) -> Result<Vec<String>> {
    let mut conflicted = Vec::new();

    if !dir.exists() {
        return Ok(conflicted);
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();

        if ignore.is_ignored(relative, file_type.is_dir()) {
            continue;
        }

        if file_type.is_dir() {
            conflicted.extend(find_conflict_marker_delimiters(&path, root, ignore)?);
        } else if file_type.is_file() {
            if let Ok(content) = fs::read_to_string(&path) {
                if content_has_conflict_marker_delimiter(&content) {
                    conflicted.push(relative.to_string_lossy().to_string());
                }
            }
        }
    }

    Ok(conflicted)
}

pub(crate) fn find_conflict_marker_delimiters_in_paths(
    root: &Path,
    paths: &[String],
) -> Result<Vec<String>> {
    let mut conflicted = Vec::new();
    for rel in paths {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(OakError::InvalidPath(format!(
                "merge state path '{rel}' is not inside this checkout"
            )));
        }
        let path = root.join(rel_path);
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.file_type().is_file() {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&path) {
            if content_has_conflict_marker_delimiter(&content) {
                conflicted.push(rel.clone());
            }
        }
    }
    Ok(conflicted)
}

/// True if `content` still contains unresolved 3-way conflict markers.
///
/// Real markers are written at column 0 (see `create_conflict_content`), so we
/// anchor the check to line starts. A plain `contains` would false-positive on
/// source that merely mentions the marker strings in doc comments, test
/// fixtures, or user-facing error messages — none of which are at column 0 —
/// and would refuse to complete an otherwise-resolved merge.
pub(crate) fn content_has_conflict_markers(content: &str) -> bool {
    let has_ours = content.lines().any(|l| l.starts_with(OURS_MARKER));
    let has_theirs = content.lines().any(|l| l.starts_with(THEIRS_MARKER));
    has_ours && has_theirs
}

/// True if `content` contains any conflict marker delimiter at column 0.
///
/// Continue paths use this stricter predicate so a hand-edited file with a
/// stray `<<<<<<<`, `|||||||` (diff3 base), `=======`, or `>>>>>>>` line
/// cannot be committed as a supposedly resolved conflict.
pub(crate) fn content_has_conflict_marker_delimiter(content: &str) -> bool {
    content.lines().any(|line| {
        line.starts_with(OURS_MARKER)
            || line.starts_with(BASE_MARKER)
            || line.starts_with("=======")
            || line.starts_with(THEIRS_MARKER)
    })
}

#[derive(Deserialize, Serialize)]
struct MergeResponse {
    message: String,
    commit_hash: String,
    // Shape of the squash commit the server just landed on `main`. Present
    // on current servers; absent (defaulted to None) when talking to an
    // older server, in which case the caller falls back to fetching main's
    // tree. See `try_ingest_merged_main`.
    #[serde(default)]
    manifest_hash: Option<String>,
    #[serde(default)]
    parent_hash: Option<String>,
    #[serde(default)]
    merge_parent_hash: Option<String>,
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
    /// The ownership boundaries the merged branch touched, with their
    /// approval state. Absent when the repo has no boundaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    impact: Option<super::access::ImpactJson>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn validate_merge_receipt(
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

fn merge_publication_reconciliation_commands(branch_name: &str) -> Vec<String> {
    vec![super::push::publication_branch_reconciliation_command(
        branch_name,
    )]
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
    wait: Option<std::time::Duration>,
    force: bool,
    json: bool,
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

    let token = super::credentials::effective_token_for_repository(&remote, repo);

    // Server mounts repo routes directly under `/api` (no `repos/` prefix):
    // see `build_api_routes` in oak-server/src/lib.rs. The trailing-slash trim
    // keeps a `https://oak.space/` remote from producing a `//api/...` URL.
    let url = format!(
        "{remote}/api/{owner}/{repo_name}/branches/{}/merge{}",
        super::branch_api_segment(branch_name),
        if force { "?force=1" } else { "" },
        remote = remote.trim_end_matches('/'),
    );

    let client = crate::http::api_client();
    let submitted_branch_head = repo.get_branch_head(branch_name)?;
    let reconciliation_commands = merge_publication_reconciliation_commands(branch_name);
    // The blast radius, read before the merge retires the branch.
    let impact = if json {
        let paths = super::access::branch_changed_paths(repo, root).unwrap_or_default();
        super::access::impact_for(repo, &paths).await
    } else {
        None
    };
    // Merges are CI-gated server-side: while CI for the branch head is
    // running (or after it failed) the merge endpoint answers 412. Without
    // `--wait` that's a self-describing error; with it we poll the CI runs
    // API until the gate resolves and then retry the merge.
    let deadline = wait.map(|timeout| std::time::Instant::now() + timeout);
    let resp = loop {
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
        if resp.status() != reqwest::StatusCode::PRECONDITION_FAILED {
            break resp;
        }
        // A 412 is a gate refusal, not an ambiguous mutation outcome. The
        // review-findings gate types its refusal (`code: findings_open`);
        // waiting for CI never clears it, so say what does. Only the typed
        // code and count are read — never render the remote body: proxies
        // and custom servers may include private diagnostics in it.
        let body = crate::http::bounded_publication_body(resp)
            .await
            .unwrap_or_default();
        if let Some(open) = findings_gate_refusal(&body) {
            return Err(OakError::Server(findings_gate_message(branch_name, open)));
        }
        if let Some(refused) = super::approve::merge_refusal(branch_name, &body) {
            return Err(refused);
        }
        let gate_msg = "HTTP 412 Precondition Failed".to_string();
        let Some(deadline) = deadline else {
            return Err(OakError::Server(format!(
                "Merge failed: {gate_msg}\nCI gates this merge — check it with `oak ci status`, or run `oak merge --wait` to merge automatically when CI concludes."
            )));
        };
        let api = super::ci::CiClient {
            remote: remote.clone(),
            owner: owner.clone(),
            repo: repo_name.clone(),
            token: token.clone(),
        };
        wait_for_ci_gate(repo, &api, branch_name, deadline, &gate_msg).await?;
        // Recheck the authoritative merge gate after CI success or a paced
        // NoRuns poll; a no-workflow delivery may have drained meanwhile.
    };

    let status = resp.status();
    if crate::http::publication_status_is_unconfirmed(status) {
        return Err(crate::http::publication_unconfirmed(
            "merge publication",
            format!("the server returned {status}"),
            reconciliation_commands,
        ));
    }
    if status == reqwest::StatusCode::CONFLICT {
        let body = crate::http::bounded_publication_body(resp)
            .await
            .unwrap_or_default();
        let body = String::from_utf8_lossy(&body);
        if let Some(refused) = super::approve::merge_refusal(branch_name, body.as_bytes()) {
            return Err(refused);
        }
        return Err(server_merge_conflict_error(branch_name, &body));
    }
    if !status.is_success() {
        let body = crate::http::bounded_publication_body(resp)
            .await
            .unwrap_or_default();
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
        return Err(OakError::Server(format!(
            "Merge publication was rejected with {status}; response body omitted to protect remote diagnostics"
        )));
    }

    let receipt = crate::http::bounded_publication_body(resp)
        .await
        .map_err(|error| {
            crate::http::publication_unconfirmed(
                "merge publication",
                error.to_string(),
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
        None => match super::sync::fetch_parent_from_server(
            repo,
            "main",
            super::sync::AncestryNeed::Complete,
        )
        .await
        {
            Ok(Some(h)) => Some(h),
            Ok(None) => None,
            Err(e) => {
                output::warning(&format!(
                    "Couldn't refresh main locally (merge succeeded on server): {e}"
                ));
                None
            }
        },
    };

    // The branch's work is now on main. Retire it and switch the user onto a
    // fresh branch parented on main — seeded at main's new HEAD when auto-sync
    // produced one, otherwise at the just-merged branch's tip (worktree left
    // as-is). See `switch_to_fresh_main_branch`.
    let new_branch_name = switch_to_fresh_main_branch_with_output(
        lock,
        repo,
        root,
        branch_name,
        new_main_head,
        !json,
    )?;

    if json {
        output::print_json(&MergeSuccessJson {
            schema_version: crate::work_state::SCHEMA_VERSION,
            branch: branch_name,
            merged: true,
            parent: oak_core::DEFAULT_BRANCH,
            recovered_already_closed: false,
            new_branch: Some(&new_branch_name),
            message: &merged.message,
            commit_hash: &merged.commit_hash,
            manifest_hash: merged.manifest_hash.as_deref(),
            parent_hash: merged.parent_hash.as_deref(),
            merge_parent_hash: merged.merge_parent_hash.as_deref(),
            impact,
        })?;
    }

    Ok(())
}

fn compact_merge_message_subject(message: &str) -> Option<String> {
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

/// Poll the CI runs API until CI for `branch_name`'s head commit concludes.
///
/// Returns `Ok(())` on a concluded-success run or after a paced no-run poll so
/// the authoritative merge endpoint can be retried. A concluded failure errors immediately, naming
/// `oak ci logs <id>` and `oak ci rerun <id>` as the next steps; passing
/// `deadline` errors with a timeout. Poll failures (a network blip) are
/// warned about and retried — the deadline still bounds the whole wait.
async fn wait_for_ci_gate(
    repo: &dyn Repository,
    api: &super::ci::CiClient,
    branch_name: &str,
    deadline: std::time::Instant,
    gate_msg: &str,
) -> Result<()> {
    #[cfg(not(test))]
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);
    #[cfg(test)]
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1);

    wait_for_ci_gate_with_interval(repo, api, branch_name, deadline, gate_msg, POLL_INTERVAL).await
}

async fn wait_for_ci_gate_with_interval(
    repo: &dyn Repository,
    api: &super::ci::CiClient,
    branch_name: &str,
    deadline: std::time::Instant,
    gate_msg: &str,
    poll_interval: std::time::Duration,
) -> Result<()> {
    use super::ci::CiGateState;

    // The pre-merge push guarantees the server's branch head equals the
    // local one, so the local head is the commit the merge gate checks.
    let head = repo
        .get_branch_head(branch_name)?
        .ok_or_else(|| OakError::Server(format!("Merge failed: {gate_msg}")))?;
    let head = head.to_string();
    let short = &head[..head.len().min(12)];

    let started = std::time::Instant::now();
    let mut held_run = None;
    loop {
        let mut retry_merge_after_poll = false;
        match api.latest_run_for_commit(&head).await {
            // Held for approval: only another person can release it, so say
            // so once instead of reporting a queue that never moves.
            Ok(Some(run)) if run.is_held() => {
                if held_run != Some(run.id) {
                    output::warning(&format!(
                        "CI run #{id} for {branch_name}@{short} is held for approval: its author can't read every path in this repository. A writer with full read access must approve it (`oak ci approve {id} --commit {head}`, or the run page) — waiting.",
                        id = run.id,
                    ));
                }
                held_run = Some(run.id);
            }
            Ok(Some(run)) => match run.gate_state() {
                CiGateState::Success => {
                    output::info(&format!(
                        "CI passed for {branch_name}@{short} (run #{}) — merging.",
                        run.id
                    ));
                    return Ok(());
                }
                CiGateState::Failure => {
                    let detail = run
                        .error
                        .as_deref()
                        .filter(|e| !e.trim().is_empty())
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default();
                    return Err(OakError::Server(format!(
                        "CI concluded failure for {branch_name}@{short} (run #{id}){detail}.\nInspect it with `oak ci logs {id}`; if it failed for infra reasons, `oak ci rerun {id}` and then `oak merge --wait` again.",
                        id = run.id,
                    )));
                }
                CiGateState::Running => {
                    output::info(&format!(
                        "CI run #{} is {} for {branch_name}@{short} — waiting ({}s elapsed)",
                        run.id,
                        run.status,
                        started.elapsed().as_secs(),
                    ));
                }
            },
            Ok(None) => {
                output::info(&format!(
                    "No CI run visible for {branch_name}@{short} — retrying the merge gate after a paced poll ({}s elapsed)",
                    started.elapsed().as_secs(),
                ));
                retry_merge_after_poll = true;
            }
            Err(e) => {
                output::warning(&format!("Couldn't poll CI runs ({e}) — retrying"));
            }
        }

        if std::time::Instant::now() + poll_interval > deadline {
            if let Some(id) = held_run {
                return Err(OakError::Server(format!(
                    "Timed out waiting for CI on {branch_name}@{short}: run #{id} is still held for approval.\nAsk a writer with full read access to run `oak ci approve {id} --commit {head}` (or approve it on the run page), then retry `oak merge --wait`."
                )));
            }
            return Err(OakError::Server(format!(
                "Timed out waiting for CI on {branch_name}@{short} ({gate_msg}).\nCheck `oak ci status`, then retry `oak merge --wait`."
            )));
        }
        tokio::time::sleep(poll_interval).await;
        if retry_merge_after_poll {
            return Ok(());
        }
    }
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
fn switch_to_fresh_main_branch(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    new_main_head: Option<Hash>,
) -> Result<String> {
    switch_to_fresh_main_branch_with_output(lock, repo, root, branch_name, new_main_head, true)
}

fn switch_to_fresh_main_branch_with_output(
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
    if let Some(ref head) = new_main_head {
        if let Some(commit) = repo.get_commit(head)? {
            if let Some(manifest) = repo.get_manifest(&commit.manifest_hash)? {
                crate::commands::reset::reset_to_manifest(lock, root, repo, &manifest)?;
            }
        }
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
/// standing on would be surprising.
async fn recover_already_closed_branch(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    branch_name: &str,
    json: bool,
) -> Result<()> {
    let current_branch = repo.get_current_branch_name()?;
    if current_branch.as_deref() != Some(branch_name) {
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
            })?;
        } else {
            output::success(&format!(
                "Branch '{branch_name}' is already merged onto main — nothing to do."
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
    if let Err(e) =
        super::sync::fetch_parent_from_server(repo, "main", super::sync::AncestryNeed::Complete)
            .await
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
        })?;
    }
    Ok(())
}

/// The open-finding count from a 412 typed `findings_open` by the server's
/// review-findings gate, or `None` for any other 412 (the CI gate, a proxy).
/// Only the code and the integer are read; no remote text is kept.
fn findings_gate_refusal(body: &[u8]) -> Option<i64> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    if value.get("code").and_then(serde_json::Value::as_str) != Some("findings_open") {
        return None;
    }
    Some(
        value
            .get("open_findings")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
            .max(0),
    )
}

fn findings_gate_message(branch_name: &str, open: i64) -> String {
    let count = if open > 0 {
        format!(
            "{open} open important review finding{}",
            if open == 1 { "" } else { "s" }
        )
    } else {
        "open important review findings".to_string()
    };
    format!(
        "Merge refused: branch '{branch_name}' has {count}. Waiting for CI won't clear this — fix \
         each one (a later review round marks it fixed) or resolve it with a reason. See them with \
         `oak findings list --branch {branch_name} --state open`."
    )
}

/// Render a server-side squash-merge conflict (HTTP 409) with its bounded
/// conflict count and safe recovery advice. The server lists paths in its
/// error message ("… on both branches: a, b"); a structured
/// `conflict_paths` field wins when present. Remote path strings are not
/// echoed because this response is not independently verified against local
/// content.
/// Anything that doesn't match the server's envelope (a proxy error page,
/// an older server) falls back to status-only rendering so arbitrary remote
/// text cannot disclose private diagnostics.
fn server_merge_conflict_error(branch_name: &str, body: &str) -> OakError {
    // A repo whose merge queue is required refuses direct merges onto main
    // with a typed 409. Only the code is read.
    if serde_json::from_str::<serde_json::Value>(body.trim())
        .ok()
        .and_then(|v| {
            v.get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .as_deref()
        == Some("merge_queue_required")
    {
        return OakError::Server(format!(
            "Merge refused: this repository only lands on main through its merge queue. Queue \
             the branch instead with `oak queue add {branch_name}` (add --wait to wait until it \
             lands); `oak merge --force` bypasses the queue."
        ));
    }
    #[derive(serde::Deserialize)]
    struct ConflictBody {
        error: String,
        #[serde(default)]
        conflict_paths: Vec<String>,
    }

    let Ok(parsed) = serde_json::from_str::<ConflictBody>(body.trim()) else {
        return OakError::Server("Merge failed: HTTP 409 Conflict".to_string());
    };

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
        return OakError::Server("Merge failed: HTTP 409 Conflict".to_string());
    }

    output::warning(&format!(
        "Merge conflict: {} file(s) changed on both '{branch_name}' and main",
        paths.len()
    ));
    output::info("Run 'oak pull' to merge main into this branch and resolve the conflicts,");
    output::info("then run 'oak merge' again.");

    OakError::MergeConflict(paths.len())
}

pub(crate) struct RemoteMergeReconcile {
    pub closed_branch: String,
    pub new_branch: String,
    pub reset_worktree: bool,
    /// Uncommitted work kept the new branch on the merged tip, because main
    /// has moved past it and the files on disk still hold the older tree.
    pub behind_main: bool,
}

pub(crate) fn print_remote_merge_reconcile(reconciled: &RemoteMergeReconcile) {
    output::item(&format!(
        "branch '{}' was already merged on main; switched to new branch '{}{}{}'",
        reconciled.closed_branch,
        output::colors::BOLD,
        reconciled.new_branch,
        output::colors::RESET,
    ));
    if reconciled.reset_worktree {
        output::info("Updated working tree to latest main.");
    } else if reconciled.behind_main {
        output::warning(
            "Preserved uncommitted changes on the new branch, which stays at the merged \
             commit because main has moved on. Run `oak commit`, then `oak pull` to bring in \
             main.",
        );
    } else {
        output::warning("Preserved uncommitted changes on the new branch.");
    }
}

pub(crate) struct RemoteMergeReconcilePlan {
    branch_name: String,
    branch_head: Hash,
    main_head: Hash,
}

pub(crate) enum RemoteMergeReconcileScope<'a> {
    CurrentBranch,
    Pull {
        branch_open_at_start: Option<&'a str>,
    },
}

/// Mirror the local post-merge state when another client already squash-merged
/// the current branch onto `main`.
///
/// `oak fetch` / `oak status` can learn that fact after local `main` history is
/// refreshed: the squash commit on `main` carries the merged branch tip in
/// `merge_parent_hash`. When we see that ancestry locally, perform the same
/// branch transition as `oak merge`: close the old branch, create a fresh
/// branch parented onto `main`, and switch to it.
///
/// A clean worktree is reset to main and the new branch starts at main's head.
/// A dirty worktree is never touched, so the new branch has to start at a
/// commit whose tree matches the files on disk: main's head when its tree
/// equals the merged tip's, otherwise the merged tip itself. Starting at main
/// there would show everything main gained since as uncommitted changes, and
/// the next `oak commit` would revert it. A later `oak pull` merges main in
/// from the merged tip, which main's squash commit records as its merge parent.
///
/// That seed is still a merged tip, so the next fetch plans this reconcile
/// again. A dirty branch with no commits of its own has nothing to retire and
/// stays put; once clean it moves to main like any other.
pub(crate) fn apply_remote_merge_reconcile(
    lock: &WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    working_tree_clean: bool,
    plan: RemoteMergeReconcilePlan,
) -> Result<Option<RemoteMergeReconcile>> {
    let Some(current_branch) = repo.get_current_branch_name()? else {
        return Ok(None);
    };
    if current_branch != plan.branch_name {
        return Ok(None);
    }
    if repo.get_branch_head(&plan.branch_name)? != Some(plan.branch_head.clone()) {
        return Ok(None);
    }
    if repo.get_branch_head("main")? != Some(plan.main_head.clone()) {
        return Ok(None);
    }

    let Some(main_commit) = repo.get_commit(&plan.main_head)? else {
        return Ok(None);
    };
    let main_manifest = if working_tree_clean {
        let Some(main_manifest) = repo.get_manifest(&main_commit.manifest_hash)? else {
            return Ok(None);
        };
        Some(main_manifest)
    } else {
        None
    };
    let behind_main = if working_tree_clean {
        false
    } else {
        let Some(branch_commit) = repo.get_commit(&plan.branch_head)? else {
            return Ok(None);
        };
        branch_commit.manifest_hash != main_commit.manifest_hash
    };
    if behind_main && repo.count_commits_for_branch(&plan.branch_name)? == 0 {
        return Ok(None);
    }

    let branch_name = plan.branch_name;
    let seed_head = if behind_main {
        plan.branch_head
    } else {
        plan.main_head
    };

    let new_branch_name = next_open_personal_branch_name(repo)?;
    let new_br = oak_core::Branch::new(new_branch_name.clone(), None, Some("main".to_string()));
    repo.reconcile_remote_merge_branch_state(&branch_name, &new_br, &seed_head)?;
    // The merged branch's work is on main now — drop the closed tombstone
    // the reconcile transaction left behind (best-effort; backends without
    // delete support keep the closed row).
    let _ = repo.delete_branch(&branch_name);

    if let Some(main_manifest) = main_manifest {
        crate::commands::reset::reset_to_manifest(lock, root, repo, &main_manifest)?;
    }

    Ok(Some(RemoteMergeReconcile {
        closed_branch: branch_name,
        new_branch: new_branch_name,
        reset_worktree: working_tree_clean,
        behind_main,
    }))
}

pub(crate) fn plan_remote_merge_reconcile(
    repo: &dyn Repository,
    scope: RemoteMergeReconcileScope<'_>,
) -> Result<Option<RemoteMergeReconcilePlan>> {
    let allow_closed_for_branch = match scope {
        RemoteMergeReconcileScope::CurrentBranch => None,
        RemoteMergeReconcileScope::Pull {
            branch_open_at_start,
        } => match branch_open_at_start {
            Some(branch_name) => Some(branch_name),
            None => return Ok(None),
        },
    };

    let Some(branch_name) = repo.get_current_branch_name()? else {
        return Ok(None);
    };
    if branch_name.is_empty() || branch_name == "main" {
        return Ok(None);
    }

    let Some(branch) = repo.get_branch(&branch_name)? else {
        return Ok(None);
    };
    if branch.parent_branch.as_deref() != Some("main") {
        return Ok(None);
    }
    if let Some(expected_branch) = allow_closed_for_branch {
        if branch_name != expected_branch {
            return Ok(None);
        }
    }
    // Normal reconciliation is an Open -> Closed transition. `oak pull` is the
    // exception: it may fetch server metadata that marks the current branch
    // closed before main is refreshed, so pull passes the exact branch that was
    // open when the command began. Closed branches from any other path remain a
    // no-op to avoid manual-close and switch-back rotations.
    if branch.status == BranchStatus::Closed && allow_closed_for_branch.is_none() {
        return Ok(None);
    }

    let Some(branch_head) = repo.get_branch_head(&branch_name)? else {
        return Ok(None);
    };
    if !repo.merge_child_exists(&branch_head)? {
        return Ok(None);
    }

    let Some(main_head) = repo.get_branch_head("main")? else {
        return Ok(None);
    };

    let merged_into_main = main_history_contains_merge_parent(repo, &main_head, &branch_head)?;
    if !merged_into_main {
        return Ok(None);
    }

    Ok(Some(RemoteMergeReconcilePlan {
        branch_name,
        branch_head,
        main_head,
    }))
}

fn main_history_contains_merge_parent(
    repo: &dyn Repository,
    main_head: &Hash,
    merged_branch_head: &Hash,
) -> Result<bool> {
    const MAX_MAIN_WALK: usize = 100_000;

    let mut seen = HashSet::new();
    let mut current = Some(main_head.clone());
    let mut walked = 0usize;
    while let Some(hash) = current {
        if walked >= MAX_MAIN_WALK || !seen.insert(hash.clone()) {
            break;
        }
        walked += 1;

        let Some(commit) = repo.get_commit(&hash)? else {
            break;
        };
        if commit.merge_parent_hash.as_ref() == Some(merged_branch_head) {
            return Ok(true);
        }
        // Walk the first-parent `main` chain only. `merge_parent_hash` points
        // at merged feature branches; following it would leave main history and
        // turn unrelated feature ancestry into merge proof.
        current = commit.parent_hash;
    }

    Ok(false)
}

/// Collect the tip of every branch that `main`'s first-parent history
/// records as squash-merged: each squash commit carries the merged branch's
/// tip in `merge_parent_hash`. Only main's chain is walked — sync commits on
/// feature branches also carry `merge_parent_hash` (pointing at main), and
/// trusting those would let a fresh branch seeded at main's head look
/// "merged".
fn collect_main_merge_tips(repo: &dyn Repository) -> Result<HashSet<Hash>> {
    const MAX_MAIN_WALK: usize = 100_000;

    let mut tips = HashSet::new();
    let Some(main_head) = repo.get_branch_head("main")? else {
        return Ok(tips);
    };

    let mut seen = HashSet::new();
    let mut current = Some(main_head);
    let mut walked = 0usize;
    while let Some(hash) = current {
        if walked >= MAX_MAIN_WALK || !seen.insert(hash.clone()) {
            break;
        }
        walked += 1;
        let Some(commit) = repo.get_commit(&hash)? else {
            break;
        };
        if let Some(tip) = commit.merge_parent_hash {
            tips.insert(tip);
        }
        current = commit.parent_hash;
    }
    Ok(tips)
}

/// Delete local rows for branches whose work already landed on `main` —
/// merged by this client in an earlier session, by another client, or in the
/// web UI. A branch is pruned when its head appears as a `merge_parent_hash`
/// in main's local history (the squash commit is the proof), or when it is
/// closed with no head at all. A branch with commits past its merged tip
/// keeps its row: the head no longer matches any squash commit, so the
/// unmerged work is never discarded. The current branch is always kept —
/// `apply_remote_merge_reconcile` owns that rotation.
///
/// Returns the pruned branch names. No-ops (returning what was pruned so
/// far) on backends without delete support.
pub(crate) fn prune_merged_branches(repo: &dyn Repository) -> Result<Vec<String>> {
    let merge_tips = collect_main_merge_tips(repo)?;
    let current = repo.get_current_branch_name()?;

    let mut pruned = Vec::new();
    for br in repo.list_branches()? {
        if br.name == oak_core::DEFAULT_BRANCH || current.as_deref() == Some(br.name.as_str()) {
            continue;
        }
        let merged = match repo.get_branch_head(&br.name)? {
            // An open branch with no commits of its own sits at its parent's
            // head. When that parent is a stacked branch that just landed, the
            // head is a merge tip, but the child is unmerged work-to-be (it was
            // restacked onto main, not merged). Keep it.
            Some(_)
                if br.status == BranchStatus::Open
                    && repo.count_commits_for_branch(&br.name)? == 0 =>
            {
                false
            }
            Some(head) => merge_tips.contains(&head),
            // A closed branch with no head has no commits to lose.
            None => br.status == BranchStatus::Closed,
        };
        if !merged {
            continue;
        }
        match repo.delete_branch(&br.name) {
            Ok(()) => pruned.push(br.name),
            Err(OakError::Unsupported { .. }) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(pruned)
}

pub(crate) fn print_pruned_branches(pruned: &[String]) {
    for name in pruned {
        output::item(&format!("removed merged branch '{name}'"));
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
/// server's hash, as [`super::sync::fetch_parent_from_server`] does. Older
/// binaries stored a placeholder author and the client's clock here, which
/// left a row `oak file inspect` reports as corrupt.
///
/// Returns `Some(head)` when the fast path applied, or `None` when the
/// caller should fall back to fetching main from the server: the merged
/// manifest is new to us (main moved under the branch), the response came
/// from an older server that didn't send the manifest hash, or the server
/// couldn't describe the commit with fields that verify.
async fn try_ingest_merged_main(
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
    if repo.get_manifest(&manifest_hash)?.is_none() {
        return Ok(None);
    }

    let head_hash = Hash(merged.commit_hash.clone());
    // Idempotent: a retry that already stored a verifying row just re-points
    // the branch row below.
    let stored = repo.get_commit(&head_hash)?;
    if stored.is_none_or(|commit| commit.verify_fields().is_err()) {
        let client = crate::http::api_client();
        let Some(mut commit) = super::sync::fetch_verified_commit(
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
        if commit.manifest_hash != manifest_hash {
            return Ok(None);
        }
        if commit.files.is_empty() {
            commit.files = super::sync::files_for_remote_commit(
                repo,
                commit.parent_hash.as_ref(),
                &manifest_hash,
            )?;
        }
        super::sync::store_verified_commit(repo, &commit)?;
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
    let base = super::init::default_local_branch_name();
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

#[cfg(test)]
mod tests {
    #[test]
    fn ancestor_tip_proof_bounds_irrelevant_history_scans() {
        use oak_core::{Commit, Repository, SqliteRepository, Tree};
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let mut parent = None;
        for _ in 0..160 {
            let commit = Commit::new(
                "main".into(),
                parent,
                None,
                Tree::empty_hash(),
                "test".into(),
                None,
                vec![],
            )
            .unwrap();
            repo.store_commit(&commit).unwrap();
            parent = Some(commit.hash);
        }
        let target = parent.unwrap();
        let child = Commit::new(
            "feature".into(),
            Some(target.clone()),
            None,
            Tree::empty_hash(),
            "test".into(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&child).unwrap();
        let (certificate, left, right) =
            super::certify_common_ancestor(&repo, &child.hash, &target).unwrap();
        assert_eq!(
            certificate,
            super::CommonAncestorCertificate::Certified(target)
        );
        assert!(
            left.ancestors.len() <= 64 && right.ancestors.len() <= 64,
            "a verified ancestor tip needs no unbounded residual scan"
        );
        assert!(!left.residual_scan_complete() && !right.residual_scan_complete());
        let sibling = Commit::new(
            "other".into(),
            child.parent_hash.clone(),
            None,
            Tree::empty_hash(),
            "other".into(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&sibling).unwrap();
        assert_eq!(
            super::nearby_ancestor_base(&repo, &child.hash, &sibling.hash).unwrap(),
            None
        );
        let (_, left, right) =
            super::certify_common_ancestor(&repo, &child.hash, &sibling.hash).unwrap();
        assert!(left.residual_scan_complete() && right.residual_scan_complete());
        assert!(left.ancestors.len() > 64 && right.ancestors.len() > 64);
    }

    use super::*;
    use oak_core::FileChange;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test(flavor = "current_thread")]
    async fn no_visible_ci_run_yields_to_the_authoritative_merge_retry() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        let commit = oak_core::Commit::new(
            "feature".to_string(),
            None,
            None,
            oak_core::Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head("feature", &commit.hash).unwrap();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/oak/ci/runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let api = super::super::ci::CiClient {
            remote: server.uri(),
            owner: "oak".to_string(),
            repo: "oak".to_string(),
            token: None,
        };

        wait_for_ci_gate_with_interval(
            &repo,
            &api,
            "feature",
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            "delivery pending",
            std::time::Duration::from_millis(1),
        )
        .await
        .expect("NoRuns must return control so the merge endpoint is retried");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_run_times_out_naming_the_approval_it_needs() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        let commit = oak_core::Commit::new(
            "feature".to_string(),
            None,
            None,
            oak_core::Tree::empty_hash(),
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head("feature", &commit.hash).unwrap();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/oak/ci/runs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": 77,
                    "workflow_name": "ci",
                    "event": "push",
                    "branch": "feature",
                    "commit_hash": commit.hash.to_string(),
                    "status": "queued",
                    "awaiting_approval": true,
                }])),
            )
            .mount(&server)
            .await;
        let api = super::super::ci::CiClient {
            remote: server.uri(),
            owner: "oak".to_string(),
            repo: "oak".to_string(),
            token: None,
        };

        let error = wait_for_ci_gate_with_interval(
            &repo,
            &api,
            "feature",
            std::time::Instant::now() + std::time::Duration::from_millis(50),
            "HTTP 412 Precondition Failed",
            std::time::Duration::from_millis(20),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("still held for approval"), "{error}");
        assert!(
            error.contains(&format!("oak ci approve 77 --commit {}", commit.hash)),
            "{error}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn merge_wait_retries_after_no_workflow_delivery_drains() {
        let temp = tempfile::TempDir::new().unwrap();
        let oak_dir = temp.path().join(".oak");
        std::fs::create_dir_all(&oak_dir).unwrap();
        let repo = oak_core::SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();

        let manifest = repo.put_manifest(Vec::new()).unwrap();
        let main = oak_core::Commit::new(
            "main".to_string(),
            None,
            None,
            manifest.clone(),
            "tester".to_string(),
            Some("main".to_string()),
            Vec::new(),
        )
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_commit(&main).unwrap();
        repo.set_branch_head("main", &main.hash).unwrap();
        let feature = oak_core::Commit::new(
            "feature".to_string(),
            Some(main.hash.clone()),
            None,
            manifest.clone(),
            "tester".to_string(),
            Some("feature".to_string()),
            Vec::new(),
        )
        .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.store_commit(&feature).unwrap();
        repo.set_branch_head("feature", &feature.hash).unwrap();
        repo.set_current_branch("feature").unwrap();

        let server = MockServer::start().await;
        repo.set_metadata(MetadataKey::RemoteUrl, &server.uri())
            .unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
        Mock::given(method("GET"))
            .and(path("/api/oak/oak/ci/runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        // The fast path stores main's new head only once `/commits/info`
        // proves it, so the server mints a real squash commit.
        let squash = oak_core::Commit::with_timestamp(
            "main".to_string(),
            Some(main.hash.clone()),
            Some(feature.hash.clone()),
            manifest.clone(),
            "zach".to_string(),
            Some("feature".to_string()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
        )
        .unwrap();
        mount_commit_info(&server, &squash, "zach").await;

        let merge_calls = Arc::new(AtomicUsize::new(0));
        let responder_calls = merge_calls.clone();
        let merged_head = squash.hash.to_string();
        let response_head = merged_head.clone();
        let response_manifest = manifest.to_string();
        let response_parent = main.hash.to_string();
        let response_feature = feature.hash.to_string();
        Mock::given(method("POST"))
            .and(path("/api/oak/oak/branches/feature/merge"))
            .respond_with(move |_request: &wiremock::Request| {
                if responder_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(412).set_body_string("CI delivery is still in flight")
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "message": "feature",
                        "commit_hash": response_head,
                        "manifest_hash": response_manifest,
                        "parent_hash": response_parent,
                        "merge_parent_hash": response_feature
                    }))
                }
            })
            .expect(2)
            .mount(&server)
            .await;

        let lock = crate::workdir_lock::WorkdirLock::acquire(&oak_dir).unwrap();
        merge_to_main_via_server(
            &lock,
            &repo,
            temp.path(),
            "feature",
            Some(std::time::Duration::from_secs(1)),
            false,
            false,
        )
        .await
        .expect("NoRuns must yield to a second authoritative merge POST");

        assert_eq!(merge_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(Hash(merged_head))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn merge_wait_does_not_poll_ci_for_a_findings_refusal() {
        let temp = tempfile::TempDir::new().unwrap();
        let oak_dir = temp.path().join(".oak");
        std::fs::create_dir_all(&oak_dir).unwrap();
        let repo = oak_core::SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();
        let manifest = repo.put_manifest(Vec::new()).unwrap();
        let feature = oak_core::Commit::new(
            "feature".to_string(),
            None,
            None,
            manifest,
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.store_commit(&feature).unwrap();
        repo.set_branch_head("feature", &feature.hash).unwrap();
        repo.set_current_branch("feature").unwrap();

        let server = MockServer::start().await;
        repo.set_metadata(MetadataKey::RemoteUrl, &server.uri())
            .unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
        Mock::given(method("GET"))
            .and(path("/api/oak/oak/ci/runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/oak/oak/branches/feature/merge"))
            .respond_with(ResponseTemplate::new(412).set_body_json(serde_json::json!({
                "error": "private remote text",
                "code": "findings_open",
                "retryable": false,
                "open_findings": 3,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let lock = crate::workdir_lock::WorkdirLock::acquire(&oak_dir).unwrap();
        let error = merge_to_main_via_server(
            &lock,
            &repo,
            temp.path(),
            "feature",
            Some(std::time::Duration::from_secs(30)),
            false,
            false,
        )
        .await
        .expect_err("a findings refusal is not something waiting fixes");
        let message = error.to_string();
        assert!(
            message.contains("3 open important review findings"),
            "{message}"
        );
        assert!(!message.contains("private remote text"), "{message}");
    }

    #[test]
    fn a_refused_force_says_why_without_quoting_the_server() {
        let body = |policy: &str| {
            format!(
                r#"{{"error":"remote text","code":"approvals_required","force_policy":"{policy}"}}"#
            )
        };
        let message = |policy: &str| {
            super::super::approve::merge_refusal("feature", body(policy).as_bytes())
                .unwrap()
                .to_string()
        };
        assert!(message("browser").contains("on the branch page"));
        assert!(message("nobody").contains("doesn't let anyone"));
        assert!(message("any_credential").contains("only an org admin"));
        assert!(!message("<script>").contains("--force"));
    }

    #[test]
    fn approvals_412_never_waits_for_ci() {
        let typed = br#"{"error":"remote text","code":"approvals_required","retryable":false,
            "missing_approvals":[{"path":"apps/web","owner_team":"web","approvers":["@team/web"]},
                                 {"path":"lab","owner_team":"lab","approvers":[]}],
            "hidden_missing_approvals":2}"#;
        let refused = super::super::approve::merge_refusal("feature", typed).unwrap();
        let message = refused.to_string();
        assert!(!message.contains("--force"), "{message}");
        assert!(message.contains("apps/web/ (@team/web)"), "{message}");
        assert!(message.contains("only an org admin"), "{message}");
        assert!(
            message.contains("2 boundary(ies) you can't see"),
            "{message}"
        );
        assert!(!message.contains("remote text"), "{message}");
        let OakError::ApprovalRefused {
            missing, hidden, ..
        } = refused
        else {
            panic!("typed refusal");
        };
        assert_eq!((missing.len(), hidden), (2, 2));

        // Everything else stays with the CI gate's handling.
        for body in [
            &br#"{"error":"CI is running"}"#[..],
            br#"{"code":"findings_open"}"#,
            b"<html>412</html>",
            b"",
        ] {
            assert!(super::super::approve::merge_refusal("feature", body).is_none());
        }
    }

    #[test]
    fn findings_gate_412_is_told_apart_from_the_ci_gate() {
        let typed = br#"{"error":"remote text","code":"findings_open","open_findings":2,"retryable":false}"#;
        assert_eq!(findings_gate_refusal(typed), Some(2));
        // The CI gate's plain 412, a proxy page, and an empty body are not it.
        assert_eq!(findings_gate_refusal(br#"{"error":"CI is running"}"#), None);
        assert_eq!(findings_gate_refusal(b"<html>412</html>"), None);
        assert_eq!(findings_gate_refusal(b""), None);

        let message = findings_gate_message("feature", 2);
        assert!(message.contains("2 open important review findings"));
        assert!(message.contains("oak findings list --branch feature --state open"));
        assert!(
            !message.contains("remote text"),
            "remote text must not be echoed"
        );
        assert!(findings_gate_message("feature", 1).contains("1 open important review finding."));
    }

    #[test]
    fn server_conflict_paths_parsed_from_message() {
        let body = r#"{"error":"Merge conflict: 2 file(s) have overlapping edits on both branches: src/a.rs, src/b.rs"}"#;
        match server_merge_conflict_error("feature", body) {
            OakError::MergeConflict(n) => assert_eq!(n, 2),
            other => panic!("expected MergeConflict, got: {other}"),
        }
    }

    #[test]
    fn server_conflict_structured_paths_win_over_message() {
        let body =
            r#"{"error":"Merge conflict: stale message","conflict_paths":["x.rs","y.rs","z.rs"]}"#;
        match server_merge_conflict_error("feature", body) {
            OakError::MergeConflict(n) => assert_eq!(n, 3),
            other => panic!("expected MergeConflict, got: {other}"),
        }
    }

    #[test]
    fn server_conflict_without_paths_omits_server_message() {
        let body = r#"{"error":"Merge conflict: branch is read-only"}"#;
        match server_merge_conflict_error("feature", body) {
            OakError::Server(msg) => {
                assert_eq!(msg, "Merge failed: HTTP 409 Conflict")
            }
            other => panic!("expected Server, got: {other}"),
        }
    }

    #[test]
    fn merge_queue_required_points_at_oak_queue() {
        match server_merge_conflict_error(
            "feature",
            r#"{"error":"remote text","code":"merge_queue_required","retryable":false,"conflict_paths":[]}"#,
        ) {
            OakError::Server(message) => {
                assert!(message.contains("oak queue add feature"), "{message}");
                assert!(!message.contains("remote text"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn server_conflict_non_json_body_falls_back_to_generic() {
        match server_merge_conflict_error("feature", "<html>oops</html>") {
            OakError::Server(msg) => {
                assert_eq!(msg, "Merge failed: HTTP 409 Conflict")
            }
            other => panic!("expected Server, got: {other}"),
        }
        match server_merge_conflict_error("feature", "  ") {
            OakError::Server(msg) => assert_eq!(msg, "Merge failed: HTTP 409 Conflict"),
            other => panic!("expected Server, got: {other}"),
        }
    }

    #[test]
    fn malformed_merge_acknowledgement_is_unconfirmed_without_echoing_value() {
        let marker = "SYNTHETIC_PRIVATE_ERROR_MARKER";
        let merged = MergeResponse {
            message: "merged".to_string(),
            commit_hash: marker.to_string(),
            manifest_hash: None,
            parent_hash: None,
            merge_parent_hash: None,
        };
        let error = validate_merge_receipt(
            &merged,
            Some(&Hash("a".repeat(64))),
            &["oak branch show feature --remote --json".to_string()],
        )
        .expect_err("malformed successful acknowledgement must remain unconfirmed");
        assert!(matches!(error, OakError::PublicationUnconfirmed { .. }));
        assert!(!error.to_string().contains(marker));
    }

    #[test]
    fn merge_reconciliation_shell_quotes_valid_unsafe_branch_names() {
        assert_eq!(
            merge_publication_reconciliation_commands("qa;:"),
            ["oak branch show --remote --json -- 'qa;:'"]
        );
    }

    #[test]
    fn merge_acknowledgement_must_name_the_submitted_branch_head_when_present() {
        let submitted = Hash("a".repeat(64));
        let merged = MergeResponse {
            message: "merged".to_string(),
            commit_hash: "b".repeat(64),
            manifest_hash: None,
            parent_hash: None,
            merge_parent_hash: Some("c".repeat(64)),
        };
        assert!(matches!(
            validate_merge_receipt(
                &merged,
                Some(&submitted),
                &["oak branch show feature --remote --json".to_string()],
            ),
            Err(OakError::PublicationUnconfirmed { .. })
        ));
    }

    #[test]
    fn compact_merge_message_subject_uses_first_line_and_bounds_length() {
        let long = format!("{}\n\nbody", "x".repeat(160));
        let subject = compact_merge_message_subject(&long).unwrap();
        assert!(subject.ends_with("..."));
        assert!(subject.len() <= 123);
        assert_eq!(
            compact_merge_message_subject("\n  short subject  \nbody").as_deref(),
            Some("short subject")
        );
        assert!(compact_merge_message_subject(" \n\t").is_none());
    }

    /// A local `main` at a base commit, plus a merged manifest (base +
    /// feature.txt) already in storage: the fast path's precondition.
    fn repo_with_merged_manifest(
        temp: &tempfile::TempDir,
    ) -> (oak_core::SqliteRepository, Hash, Hash) {
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "README.md".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(base_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        let (feature_entry, _feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
        let merged_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
        (repo, base_head, merged_manifest_hash)
    }

    /// The squash commit as the server mints it: hashed over the server's
    /// author and clock, neither of which the merge receipt carries.
    fn server_squash_commit(manifest_hash: Hash, parent_hash: Hash) -> oak_core::Commit {
        oak_core::Commit::with_timestamp(
            "main".to_string(),
            Some(parent_hash),
            Some(Hash("cd".repeat(32))),
            manifest_hash,
            "zach".to_string(),
            Some("ship feature".to_string()),
            Vec::new(),
            chrono::DateTime::parse_from_rfc3339("2026-10-22T02:14:31.185316+00:00")
                .unwrap()
                .with_timezone(&chrono::Utc),
        )
        .unwrap()
    }

    fn merge_receipt(commit: &oak_core::Commit) -> MergeResponse {
        MergeResponse {
            message: commit.message.clone().unwrap(),
            commit_hash: commit.hash.to_string(),
            manifest_hash: Some(commit.manifest_hash.to_string()),
            parent_hash: commit.parent_hash.as_ref().map(Hash::to_string),
            merge_parent_hash: commit.merge_parent_hash.as_ref().map(Hash::to_string),
        }
    }

    async fn mount_commit_info(server: &MockServer, commit: &oak_core::Commit, author: &str) {
        Mock::given(method("POST"))
            .and(path("/api/oak/oak/commits/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "commits": [{
                    "hash": commit.hash.to_string(),
                    "branch_name": commit.branch_name,
                    "parent_hash": commit.parent_hash.as_ref().map(Hash::to_string),
                    "merge_parent_hash": commit.merge_parent_hash.as_ref().map(Hash::to_string),
                    "manifest_hash": commit.manifest_hash.to_string(),
                    "author": author,
                    "message": commit.message,
                    "timestamp": commit.timestamp.to_rfc3339(),
                }],
                "trees": [],
            })))
            .mount(server)
            .await;
    }

    async fn ingest(
        repo: &dyn Repository,
        merged: &MergeResponse,
        server: &MockServer,
    ) -> Option<Hash> {
        try_ingest_merged_main(repo, merged, &server.uri(), "oak", "oak", None)
            .await
            .unwrap()
    }

    /// zach/nas-monitoring 0b40b5ee: the fast path stored the server's hash
    /// over a placeholder author and the client's clock, and `oak file
    /// inspect` then reported main's head as corrupt.
    #[tokio::test(flavor = "current_thread")]
    async fn ingested_main_row_reproduces_the_server_hash() {
        let temp = tempfile::TempDir::new().unwrap();
        let (repo, base_head, merged_manifest) = repo_with_merged_manifest(&temp);
        let squash = server_squash_commit(merged_manifest.clone(), base_head);
        let server = MockServer::start().await;
        mount_commit_info(&server, &squash, "zach").await;

        let ingested = ingest(&repo, &merge_receipt(&squash), &server).await;
        assert_eq!(ingested.as_ref(), Some(&squash.hash));
        let stored = repo.get_commit(&squash.hash).unwrap().unwrap();
        stored.verify_fields().unwrap();
        assert_eq!(stored.author, "zach");
        assert_eq!(stored.timestamp, squash.timestamp);
        assert_eq!(stored.message.as_deref(), Some("ship feature"));
        // No server file rows: the display rows come from the local diff.
        assert_eq!(stored.files.len(), 1);
        assert_eq!(stored.files[0].path, "feature.txt");
        assert_eq!(stored.files[0].change_type, oak_core::ChangeType::Added);
        assert_eq!(
            repo.get_branch_head("main").unwrap(),
            Some(squash.hash.clone())
        );

        let snapshot =
            oak_core::SqliteRepository::open_read_only(&temp.path().join("oak.db")).unwrap();
        let inspection = snapshot
            .inspect_pinned_file(squash.hash.as_str(), "feature.txt", 1 << 20)
            .unwrap();
        let json = serde_json::to_value(&inspection).unwrap();
        assert_eq!(json["status"], "verified", "{json}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ingest_falls_back_when_the_server_cannot_prove_the_commit() {
        let temp = tempfile::TempDir::new().unwrap();
        let (repo, base_head, merged_manifest) = repo_with_merged_manifest(&temp);
        let squash = server_squash_commit(merged_manifest, base_head.clone());
        let merged = merge_receipt(&squash);

        // No `/commits/info` (older server, network blip): store nothing.
        let silent = MockServer::start().await;
        assert_eq!(ingest(&repo, &merged, &silent).await, None);

        // Metadata whose fields don't reproduce the hash: store nothing.
        let wrong = MockServer::start().await;
        mount_commit_info(&wrong, &squash, "<remote>").await;
        assert_eq!(ingest(&repo, &merged, &wrong).await, None);

        assert!(repo.get_commit(&squash.hash).unwrap().is_none());
        assert_eq!(repo.get_branch_head("main").unwrap(), Some(base_head));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ingest_repairs_a_placeholder_row_from_an_older_binary() {
        let temp = tempfile::TempDir::new().unwrap();
        let (repo, base_head, merged_manifest) = repo_with_merged_manifest(&temp);
        let squash = server_squash_commit(merged_manifest, base_head);
        repo.store_commit(&oak_core::Commit {
            author: "<remote>".to_string(),
            timestamp: chrono::Utc::now(),
            ..squash.clone()
        })
        .unwrap();
        let server = MockServer::start().await;
        mount_commit_info(&server, &squash, "zach").await;

        let ingested = ingest(&repo, &merge_receipt(&squash), &server).await;
        assert_eq!(ingested.as_ref(), Some(&squash.hash));
        let stored = repo.get_commit(&squash.hash).unwrap().unwrap();
        stored.verify_fields().unwrap();
        assert_eq!(stored.author, "zach");
    }

    fn manifest_entry(repo: &dyn Repository, path: &str, content: &str) -> (ManifestEntry, Hash) {
        let blob_hash = repo.put_blob(content.as_bytes().to_vec()).unwrap();
        (
            ManifestEntry {
                path: path.to_string(),
                blob_hash: blob_hash.clone(),
                mode: oak_core::FileMode::Regular,
            },
            blob_hash,
        )
    }

    #[test]
    fn lazy_cache_refuses_multiple_bases_before_selecting_one() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let root = repo.put_manifest(Vec::new()).unwrap();
        let commit = |branch: &str, parent: Option<Hash>, merge_parent: Option<Hash>| {
            let hash = repo
                .put_commit(
                    branch.into(),
                    parent,
                    merge_parent,
                    root.clone(),
                    "tester".into(),
                    None,
                    chrono::Utc::now(),
                    vec![],
                )
                .unwrap();
            repo.set_branch_head(branch, &hash).unwrap();
            hash
        };
        for name in ["left", "right"] {
            repo.store_branch(&oak_core::Branch::new(name.into(), None, None))
                .unwrap();
        }
        let a = commit("left", None, None);
        let b = commit("left", Some(a.clone()), None);
        let c = commit("right", Some(a), None);
        commit("left", Some(b.clone()), Some(c.clone()));
        let right = commit("right", Some(c), Some(b));
        let error =
            find_lca_manifest_for_lazy_cache(&repo, "left", "right", Some(&right)).unwrap_err();
        assert!(error.to_string().contains("regular clone"), "{error}");
    }

    #[test]
    fn lazy_cache_lca_tolerates_missing_blob_content() {
        // A mount's cache holds the base manifest's structure (trees) but not
        // its blob content — blobs hydrate on demand. The strict resolver must
        // refuse (a working-tree merge would read those blobs), while the
        // lazy-cache resolver returns the manifest for the mount merge
        // planner, which fetches only the blobs it needs.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feat".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();

        // Base manifest references a blob whose content was never stored.
        let unhydrated = ManifestEntry {
            path: "lazy.txt".to_string(),
            blob_hash: Hash("ab".repeat(32)),
            mode: oak_core::FileMode::Regular,
        };
        let base_manifest_hash = repo.put_manifest(vec![unhydrated.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash.clone(),
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        let (feat_entry, _) = manifest_entry(&repo, "feat.txt", "feat\n");
        let feat_manifest_hash = repo.put_manifest(vec![unhydrated, feat_entry]).unwrap();
        let feat_head = repo
            .put_commit(
                "feat".to_string(),
                Some(base_head.clone()),
                None,
                feat_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("feat", &feat_head).unwrap();

        // Review's resolver predicts content merges from the base, so it
        // demands the base's blobs up front.
        let strict = resolve_merge_base_from_heads(
            &repo,
            "feat",
            Some(&feat_head),
            Some("main"),
            "main",
            Some(&base_head),
        )
        .unwrap();
        assert!(
            matches!(
                strict,
                MergeBaseResolution::Unavailable(MergeBaseUnavailable::IncompleteBlobData { .. })
            ),
            "strict resolver should refuse missing blob content"
        );

        // The tree-merge resolver needs only the base's root tree: the merge
        // reads base blobs per conflict, and fails there if one is missing.
        let root = find_lca_root_with_parent(&repo, "feat", "main", Some(&base_head)).unwrap();
        assert_eq!(root, base_manifest_hash);

        let manifest =
            find_lca_manifest_for_lazy_cache(&repo, "feat", "main", Some(&base_head)).unwrap();
        assert_eq!(manifest.hash, base_manifest_hash);
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].path, "lazy.txt");
    }

    #[test]
    fn lca_manifest_errors_without_verified_common_ancestor() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("left".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                None,
                None,
                left_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();

        let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
        let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
        let right_head = repo
            .put_commit(
                "right".to_string(),
                None,
                None,
                right_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("right", &right_head).unwrap();

        let err = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap_err();
        assert!(
            matches!(
                err,
                OakError::NoVerifiedCommonAncestor {
                    ref left,
                    ref right
                } if left == "left" && right == "right"
            ),
            "expected clear no-common-ancestor error, got {err}"
        );
    }

    #[test]
    fn lca_manifest_allows_declared_root_base_despite_branch_side_gap() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "left".to_string(),
            None,
            Some("right".to_string()),
        ))
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let missing_parent = Hash("ab".repeat(32));
        let (root_entry, _) = manifest_entry(&repo, "root.txt", "root\n");
        let root_manifest_hash = repo.put_manifest(vec![root_entry]).unwrap();
        let root_head = repo
            .put_commit(
                "left".to_string(),
                None,
                None,
                root_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                Some(root_head),
                Some(missing_parent.clone()),
                left_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();

        let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
        let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
        let right_head = repo
            .put_commit(
                "right".to_string(),
                None,
                None,
                right_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("right", &right_head).unwrap();

        let root = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap();
        assert_eq!(
            root,
            oak_core::Tree::empty_hash(),
            "declared root-seeded branch should use the empty repository tree"
        );
    }

    #[test]
    fn lca_manifest_reports_incomplete_ancestry_without_verified_root() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "left".to_string(),
            None,
            Some("right".to_string()),
        ))
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let missing_parent = Hash("ab".repeat(32));
        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                Some(missing_parent.clone()),
                None,
                left_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();

        let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
        let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
        let right_head = repo
            .put_commit(
                "right".to_string(),
                None,
                None,
                right_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("right", &right_head).unwrap();

        let err = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap_err();
        assert!(
            matches!(
                err,
                OakError::IncompleteAncestry {
                    ref left,
                    ref right,
                    ref missing
                } if left == "left" && right == "right" && missing.contains(missing_parent.short())
            ),
            "expected incomplete-ancestry error, got {err}"
        );
    }

    #[test]
    fn lca_manifest_reports_incomplete_ancestry_before_stale_common_base() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("left".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_merge_parent = Hash("cd".repeat(32));
        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                Some(base_head.clone()),
                Some(missing_merge_parent.clone()),
                left_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();
        repo.set_branch_head("right", &base_head).unwrap();

        let err = find_lca_root_with_parent(&repo, "left", "right", Some(&base_head)).unwrap_err();
        assert!(
            matches!(
                err,
                OakError::IncompleteAncestry {
                    ref left,
                    ref right,
                    ref missing
                } if left == "left" && right == "right" && missing.contains(missing_merge_parent.short())
            ),
            "expected incomplete-ancestry error instead of stale base, got {err}"
        );
    }

    #[test]
    fn lca_manifest_allows_missing_history_older_than_selected_base() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("left".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let missing_older_parent = Hash("ef".repeat(32));
        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                Some(missing_older_parent),
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest_hash = repo
            .put_manifest(vec![base_entry.clone(), left_entry])
            .unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                Some(base_head.clone()),
                None,
                left_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();
        repo.set_branch_head("right", &base_head).unwrap();

        let root = find_lca_root_with_parent(&repo, "left", "right", Some(&base_head)).unwrap();
        assert_eq!(root, oak_core::build_tree(&[base_entry]).unwrap().root_hash);
    }

    #[test]
    fn lca_manifest_allows_declared_root_base_despite_parent_side_gap() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "left".to_string(),
            None,
            Some("right".to_string()),
        ))
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                None,
                None,
                left_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();

        let missing_right_parent = Hash("98".repeat(32));
        let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
        let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
        let right_head = repo
            .put_commit(
                "right".to_string(),
                Some(missing_right_parent),
                None,
                right_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("right", &right_head).unwrap();

        let root = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap();
        assert_eq!(
            root,
            oak_core::Tree::empty_hash(),
            "declared root-seeded branch should use the empty repository tree"
        );
    }

    #[test]
    fn lca_manifest_does_not_use_merge_parent_root_as_declared_empty_base() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "left".to_string(),
            None,
            Some("right".to_string()),
        ))
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
            .unwrap();

        let (left_root_entry, _) = manifest_entry(&repo, "left-root.txt", "left root\n");
        let left_root_manifest = repo.put_manifest(vec![left_root_entry]).unwrap();
        let left_root = repo
            .put_commit(
                "left".to_string(),
                None,
                None,
                left_root_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (foreign_root_entry, _) = manifest_entry(&repo, "foreign-root.txt", "foreign root\n");
        let foreign_root_manifest = repo.put_manifest(vec![foreign_root_entry]).unwrap();
        let foreign_root = repo
            .put_commit(
                "other".to_string(),
                None,
                None,
                foreign_root_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
        let left_manifest = repo.put_manifest(vec![left_entry]).unwrap();
        let left_head = repo
            .put_commit(
                "left".to_string(),
                Some(left_root),
                Some(foreign_root),
                left_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("left", &left_head).unwrap();

        let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
        let right_manifest = repo.put_manifest(vec![right_entry]).unwrap();
        let right_head = repo
            .put_commit(
                "right".to_string(),
                None,
                None,
                right_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("right", &right_head).unwrap();

        let err = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap_err();
        assert!(
            matches!(
                err,
                OakError::NoVerifiedCommonAncestor {
                    ref left,
                    ref right
                } if left == "left" && right == "right"
            ),
            "merge-parent root must not trigger empty-base fallback, got {err}"
        );
    }

    #[test]
    fn merge_continue_preserves_incomplete_ancestry_when_recomputing_state() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();

        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        let missing_edge = Hash("12".repeat(32));
        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head),
                Some(missing_edge),
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
        repo.set_current_branch("feature").unwrap();
        repo.set_head(&feature_head).unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();

        let err = merge_continue(temp.path()).unwrap_err();
        assert!(
            matches!(err, OakError::IncompleteAncestry { .. }),
            "expected typed incomplete ancestry error, got {err:?}"
        );
    }

    #[test]
    fn recompute_merge_state_fails_when_parent_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();

        let missing_manifest = Hash("44".repeat(32));
        let parent_commit = Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_manifest.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let parent_head = parent_commit.hash.clone();
        repo.store_commit(&parent_commit).unwrap();
        repo.set_branch_head("main", &parent_head).unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(parent_head),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let err = recompute_merge_state(&repo, "feature", "main").unwrap_err();
        assert!(
            matches!(
                err,
                OakError::IncompleteManifestData {
                    ref left,
                    ref right,
                    ref missing
                } if left == "feature" && right == "main" && missing.contains(missing_manifest.short())
            ),
            "expected typed missing-manifest error, got {err:?}"
        );
    }

    #[test]
    fn merge_continue_fails_closed_when_recorded_merge_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
        let manifest_hash = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: blob,
                mode: oak_core::FileMode::Regular,
            }])
            .unwrap();
        let head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

        let missing_merged_manifest = Hash("54".repeat(32));
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
        std::fs::write(
            temp.path().join(".oak/MERGE_STATE"),
            serde_json::to_string(&MergeState {
                merged_manifest_hash: missing_merged_manifest.to_string(),
                conflict_paths: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();

        output::begin_capture();
        let err = merge_continue(temp.path())
            .expect_err("missing recorded merge manifest must fail closed");
        let _ = output::end_capture();

        assert!(
            matches!(
                err,
                OakError::IncompleteManifestData {
                    ref left,
                    ref right,
                    ref missing
                } if left == "merge state"
                    && right == "recorded merge"
                    && missing.contains(missing_merged_manifest.short())
            ),
            "expected typed missing-manifest error, got {err:?}"
        );
        assert!(temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(temp.path().join(".oak/MERGE_STATE").exists());
    }

    #[test]
    fn merge_abort_clears_state_when_head_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let missing_manifest = Hash("55".repeat(32));
        let head_commit = Commit::with_timestamp(
            "feature".to_string(),
            None,
            None,
            missing_manifest,
            "tester".to_string(),
            None,
            Vec::new(),
            chrono::Utc::now(),
        )
        .unwrap();
        let head = head_commit.hash.clone();
        repo.store_commit(&head_commit).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
        std::fs::write(
            temp.path().join(".oak/MERGE_STATE"),
            serde_json::to_string(&MergeState {
                merged_manifest_hash: Hash("56".repeat(32)).to_string(),
                conflict_paths: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();

        output::begin_capture();
        merge_abort(temp.path())
            .expect("abort should clear merge state even if HEAD is incomplete");
        let captured = output::end_capture();

        assert!(
            captured.contains("working directory left unchanged"),
            "expected explicit partial abort message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "conflict markers stay\n"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_MSG").exists());
        assert!(!temp.path().join(".oak/MERGE_STATE").exists());
    }

    #[test]
    fn merge_abort_clears_state_when_head_commit_row_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let head = Hash("57".repeat(32));
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("feature").unwrap();
        repo.set_foreign_keys(false).unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();
        repo.set_foreign_keys(true).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

        output::begin_capture();
        merge_abort(temp.path())
            .expect("abort should clear merge state even if HEAD row is missing");
        let captured = output::end_capture();

        assert!(
            captured.contains("working directory left unchanged"),
            "expected honest unchanged-worktree message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "conflict markers stay\n"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_MSG").exists());
    }

    #[test]
    fn merge_abort_clears_state_when_head_blob_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let missing_blob = Hash("58".repeat(32));
        repo.set_foreign_keys(false).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: missing_blob,
                mode: oak_core::FileMode::Regular,
            }])
            .unwrap();
        repo.set_foreign_keys(true).unwrap();
        let head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                head_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

        output::begin_capture();
        merge_abort(temp.path())
            .expect("abort should clear merge state even if HEAD blob is missing");
        let captured = output::end_capture();

        assert!(
            captured.contains("working directory left unchanged"),
            "expected honest unchanged-worktree message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "conflict markers stay\n"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_MSG").exists());
    }

    #[test]
    fn merge_abort_clears_truncated_merge_head() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let _repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

        output::begin_capture();
        merge_abort(temp.path()).expect("abort should clear corrupt merge state");
        let captured = output::end_capture();

        assert!(
            captured.contains("working directory left unchanged"),
            "expected honest unchanged-worktree message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "conflict markers stay\n"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_MSG").exists());
    }

    #[test]
    fn merge_abort_preserves_untracked_files() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: oak_core::FileMode::Regular,
            }])
            .unwrap();
        let head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                head_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();

        let merged_tracked_blob = repo.put_blob(b"merged\n".to_vec()).unwrap();
        let merge_added_blob = repo.put_blob(b"from parent\n".to_vec()).unwrap();
        let merged_manifest = repo
            .put_manifest(vec![
                ManifestEntry {
                    path: "tracked.txt".to_string(),
                    blob_hash: merged_tracked_blob,
                    mode: oak_core::FileMode::Regular,
                },
                ManifestEntry {
                    path: "parent-added.txt".to_string(),
                    blob_hash: merge_added_blob,
                    mode: oak_core::FileMode::Regular,
                },
            ])
            .unwrap();

        std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
        std::fs::write(temp.path().join("parent-added.txt"), "from parent\n").unwrap();
        std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
        std::fs::write(
            temp.path().join(".oak/MERGE_STATE"),
            serde_json::to_string(&MergeState {
                merged_manifest_hash: merged_manifest.to_string(),
                conflict_paths: vec!["tracked.txt".to_string()],
            })
            .unwrap(),
        )
        .unwrap();

        output::begin_capture();
        merge_abort(temp.path()).expect("abort should restore HEAD without deleting scratch files");
        let _ = output::end_capture();

        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "head\n"
        );
        assert!(
            !temp.path().join("parent-added.txt").exists(),
            "tracked merge addition should be removed"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_STATE").exists());
    }

    #[test]
    fn merge_abort_with_corrupt_merge_state_reports_partial_restore() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

        let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
        let head_manifest = repo
            .put_manifest(vec![ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: head_blob,
                mode: oak_core::FileMode::Regular,
            }])
            .unwrap();
        let head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                head_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &head).unwrap();
        repo.set_head(&head).unwrap();

        std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
        std::fs::write(
            temp.path().join("parent-added.txt"),
            format!("{OURS_MARKER}\nours\n=======\ntheirs\n{THEIRS_MARKER}\n"),
        )
        .unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_STATE"), "{not json").unwrap();

        output::begin_capture();
        merge_abort(temp.path()).expect("abort should clear corrupt merge state");
        let captured = output::end_capture();

        assert!(
            captured.contains("partially restored"),
            "expected partial restore message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
            "head\n"
        );
        assert!(
            temp.path().join("parent-added.txt").exists(),
            "without recorded merge state, merge-added paths must be preserved"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_STATE").exists());
    }

    #[test]
    fn merge_abort_without_head_reports_worktree_left_unchanged() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("feature").unwrap();

        std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
        std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

        output::begin_capture();
        merge_abort(temp.path()).expect("headless abort should still clear merge state");
        let captured = output::end_capture();

        assert!(
            captured.contains("working directory left unchanged"),
            "expected honest unchanged-worktree message, got {captured:?}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
        assert!(!temp.path().join(".oak/MERGE_MSG").exists());
    }

    #[cfg(unix)]
    #[test]
    fn find_conflict_markers_does_not_follow_symlinked_dirs() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(
            outside.path().join("conflicted.txt"),
            format!("{OURS_MARKER} ours\nours\n=======\ntheirs\n{THEIRS_MARKER} theirs\n"),
        )
        .unwrap();
        symlink(outside.path(), temp.path().join("linked-outside")).unwrap();

        let ignore = IgnorePatterns::new(temp.path()).unwrap();
        let conflicted = find_conflict_markers(temp.path(), temp.path(), &ignore).unwrap();
        assert!(
            conflicted.is_empty(),
            "scanner must not follow symlinked dirs outside repo: {conflicted:?}"
        );
    }

    /// Seed `main` (holding README.md) and a current `feature` branch parented
    /// on it (holding README.md + feature.txt). Returns the repo plus the two
    /// heads and feature's manifest so callers can drive the branch-transition
    /// helpers and assert against a known starting point.
    fn seed_main_and_feature(db_dir: &Path) -> (oak_core::SqliteRepository, Hash, Hash, Manifest) {
        let repo = oak_core::SqliteRepository::open(&db_dir.join("oak.db")).unwrap();

        let (readme_entry, readme_blob) = manifest_entry(&repo, "README.md", "base\n");
        let main_manifest_hash = repo.put_manifest(vec![readme_entry.clone()]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "README.md".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(readme_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("feature").unwrap();

        let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest = Manifest::new(vec![readme_entry, feature_entry]);
        let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(main_head.clone()),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "feature.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(feature_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
        repo.set_head(&feature_head).unwrap();

        (repo, main_head, feature_head, feature_manifest)
    }

    #[cfg(unix)]
    #[test]
    fn postmerge_equal_tree_refresh_preserves_regular_files_and_rotates_branch() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let (repo, main_head, feature_head, manifest) = seed_main_and_feature(temp.path());
        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &manifest).unwrap();
        let before = fs::metadata(root.join("README.md")).unwrap();
        let merged = repo
            .put_commit(
                "main".into(),
                Some(main_head),
                Some(feature_head),
                manifest.hash.clone(),
                "tester".into(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.set_branch_head("main", &merged).unwrap();
        let fresh =
            switch_to_fresh_main_branch(&lock, &repo, &root, "feature", Some(merged.clone()))
                .unwrap();
        let after = fs::metadata(root.join("README.md")).unwrap();
        assert_eq!(
            after.ino(),
            before.ino(),
            "equal-tree postmerge refresh must preserve the existing source file"
        );
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(fs::read(root.join("README.md")).unwrap(), b"base\n");
        assert_eq!(fs::read(root.join("feature.txt")).unwrap(), b"feature\n");
        assert_eq!(repo.get_current_branch_name().unwrap(), Some(fresh.clone()));
        assert_eq!(repo.get_branch_head(&fresh).unwrap(), Some(merged));
        assert!(repo.get_branch("feature").unwrap().is_none());
    }

    // The success path (and a successful already-closed recovery) hands the
    // helper main's fresh head: the new branch seeds there and the worktree is
    // reset to main, dropping feature-only files.
    #[test]
    fn switch_to_fresh_main_branch_seeds_at_main_and_resets_worktree() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let (repo, main_head, _feature_head, feature_manifest) = seed_main_and_feature(temp.path());

        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();
        assert!(root.join("feature.txt").exists());

        switch_to_fresh_main_branch(&lock, &repo, &root, "feature", Some(main_head.clone()))
            .unwrap();

        let current = repo.get_current_branch_name().unwrap().unwrap();
        assert_ne!(current, "feature");
        assert_eq!(
            repo.get_branch(&current)
                .unwrap()
                .unwrap()
                .parent_branch
                .as_deref(),
            Some("main")
        );
        assert_eq!(
            repo.get_branch_head(&current).unwrap(),
            Some(main_head.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(main_head));
        assert!(
            repo.get_branch("feature").unwrap().is_none(),
            "retired branch should be removed locally"
        );
        // Worktree was reset to main: the feature-only file is gone.
        assert!(!root.join("feature.txt").exists());
        assert!(root.join("README.md").exists());
    }

    #[test]
    fn switch_to_fresh_main_branch_can_suppress_human_output_for_json_merge() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let (repo, main_head, _feature_head, feature_manifest) = seed_main_and_feature(temp.path());

        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();

        output::begin_capture();
        let new_branch = switch_to_fresh_main_branch_with_output(
            &lock,
            &repo,
            &root,
            "feature",
            Some(main_head),
            false,
        )
        .unwrap();
        let captured = output::end_capture();

        assert_eq!(captured, "");
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some(new_branch.as_str())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recover_already_closed_branch_json_is_single_json_document() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let (repo, _main_head, _feature_head, feature_manifest) =
            seed_main_and_feature(temp.path());

        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();

        output::begin_capture();
        recover_already_closed_branch(&lock, &repo, &root, "feature", true)
            .await
            .unwrap();
        let captured = output::end_capture();

        let json: serde_json::Value =
            serde_json::from_str(&captured).expect("captured output should be JSON only");
        assert_eq!(json["schema_version"], crate::work_state::SCHEMA_VERSION);
        assert_eq!(json["branch"], "feature");
        assert_eq!(json["merged"], false);
        assert_eq!(json["recovered_already_closed"], true);
        assert!(json["new_branch"].as_str().is_some());
    }

    // The fallback path (already-closed recovery that can't prove the squash
    // landed) passes `None`: the new branch seeds at the retired branch's own
    // tip and the worktree is left untouched so nothing is discarded.
    #[test]
    fn switch_to_fresh_main_branch_fallback_seeds_at_branch_tip_without_reset() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let (repo, _main_head, feature_head, feature_manifest) = seed_main_and_feature(temp.path());

        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();
        assert!(root.join("feature.txt").exists());

        switch_to_fresh_main_branch(&lock, &repo, &root, "feature", None).unwrap();

        let current = repo.get_current_branch_name().unwrap().unwrap();
        assert_ne!(current, "feature");
        assert_eq!(
            repo.get_branch(&current)
                .unwrap()
                .unwrap()
                .parent_branch
                .as_deref(),
            Some("main")
        );
        // Seeded at feature's own tip, not main.
        assert_eq!(
            repo.get_branch_head(&current).unwrap(),
            Some(feature_head.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(feature_head));
        assert!(repo.get_branch("feature").unwrap().is_none());
        // Worktree untouched: feature work is preserved on the fresh branch.
        assert!(root.join("feature.txt").exists());
        assert!(root.join("README.md").exists());
    }

    #[test]
    fn reconciles_current_branch_when_main_contains_remote_squash_merge() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "README.md".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(base_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_current_branch("feature").unwrap();

        let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest = Manifest::new(vec![base_entry, feature_entry]);
        let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head.clone()),
                None,
                feature_manifest_hash.clone(),
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "feature.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(feature_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
        repo.set_head(&feature_head).unwrap();

        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();

        let main_after_web_merge = repo
            .put_commit(
                "main".to_string(),
                Some(base_head),
                Some(feature_head),
                feature_manifest_hash,
                "<remote>".to_string(),
                Some("merged feature".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.set_branch_head("main", &main_after_web_merge).unwrap();

        assert_eq!(
            crate::commands::commit::unmerged_commit_count(&repo, "feature").unwrap(),
            1,
            "the old status path reports stale unmerged work"
        );

        let plan = plan_remote_merge_reconcile(&repo, RemoteMergeReconcileScope::CurrentBranch)
            .unwrap()
            .expect("current branch should reconcile after remote merge");
        let reconciled = apply_remote_merge_reconcile(&lock, &repo, &root, true, plan)
            .unwrap()
            .expect("planned reconciliation should rotate branches");

        assert_eq!(reconciled.closed_branch, "feature");
        assert!(reconciled.reset_worktree);
        assert!(
            repo.get_branch("feature").unwrap().is_none(),
            "remotely merged branch should be removed from local history"
        );

        let current = repo.get_current_branch_name().unwrap().unwrap();
        assert_eq!(current, reconciled.new_branch);
        assert_ne!(current, "feature");
        assert_eq!(
            repo.get_branch(&current)
                .unwrap()
                .unwrap()
                .parent_branch
                .as_deref(),
            Some("main")
        );
        assert_eq!(
            repo.get_branch_head(&current).unwrap(),
            Some(main_after_web_merge.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(main_after_web_merge));

        let (changes, _, branch_name) = crate::commands::commit::compute_changes(&repo, &root)
            .expect("status computation should still work");
        assert!(changes.is_empty());
        assert_eq!(branch_name.as_deref(), Some(current.as_str()));
    }

    #[test]
    fn closed_current_branch_without_main_merge_proof_does_not_reconcile() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "README.md".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(base_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();

        let mut feature =
            oak_core::Branch::new("feature".to_string(), None, Some("main".to_string()));
        feature.status = BranchStatus::Closed;
        repo.store_branch(&feature).unwrap();
        repo.set_current_branch("feature").unwrap();

        let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(main_head.clone()),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "feature.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(feature_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
        repo.set_head(&feature_head).unwrap();

        assert!(
            plan_remote_merge_reconcile(&repo, RemoteMergeReconcileScope::CurrentBranch)
                .unwrap()
                .is_none(),
            "closed branch alone is not enough proof of a web merge"
        );
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some("feature")
        );
        assert_eq!(repo.get_head().unwrap(), Some(feature_head));
        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().status,
            BranchStatus::Closed
        );
    }

    #[test]
    fn closed_current_branch_with_main_merge_proof_does_not_reconcile_again() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "README.md".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(base_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        let mut feature =
            oak_core::Branch::new("feature".to_string(), None, Some("main".to_string()));
        feature.status = BranchStatus::Closed;
        repo.store_branch(&feature).unwrap();
        repo.set_current_branch("feature").unwrap();

        let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest = Manifest::new(vec![base_entry, feature_entry]);
        let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head.clone()),
                None,
                feature_manifest_hash.clone(),
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "feature.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(feature_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
        repo.set_head(&feature_head).unwrap();

        let main_after_web_merge = repo
            .put_commit(
                "main".to_string(),
                Some(base_head),
                Some(feature_head.clone()),
                feature_manifest_hash,
                "<remote>".to_string(),
                Some("merged feature".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.set_branch_head("main", &main_after_web_merge).unwrap();

        assert!(
            plan_remote_merge_reconcile(&repo, RemoteMergeReconcileScope::CurrentBranch)
                .unwrap()
                .is_none(),
            "switching back to a closed merged branch should not mint another branch"
        );
        assert_eq!(
            repo.get_current_branch_name().unwrap().as_deref(),
            Some("feature")
        );
        assert_eq!(repo.get_head().unwrap(), Some(feature_head));
        assert_eq!(
            repo.get_branch("feature").unwrap().unwrap().status,
            BranchStatus::Closed
        );
    }

    #[test]
    fn closed_current_branch_with_main_merge_proof_reconciles_when_open_at_pull_start() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        fs::create_dir_all(&root).unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "README.md".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(base_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        let mut feature =
            oak_core::Branch::new("feature".to_string(), None, Some("main".to_string()));
        feature.status = BranchStatus::Closed;
        repo.store_branch(&feature).unwrap();
        repo.set_current_branch("feature").unwrap();

        let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest = Manifest::new(vec![base_entry, feature_entry]);
        let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head.clone()),
                None,
                feature_manifest_hash.clone(),
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![FileChange {
                    path: "feature.txt".to_string(),
                    change_type: oak_core::ChangeType::Added,
                    old_blob_hash: None,
                    new_blob_hash: Some(feature_blob),
                    old_path: None,
                    old_mode: None,
                    new_mode: Some(oak_core::FileMode::Regular),
                }],
            )
            .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
        repo.set_head(&feature_head).unwrap();

        let main_after_web_merge = repo
            .put_commit(
                "main".to_string(),
                Some(base_head),
                Some(feature_head.clone()),
                feature_manifest_hash,
                "<remote>".to_string(),
                Some("merged feature".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.set_branch_head("main", &main_after_web_merge).unwrap();

        let plan = plan_remote_merge_reconcile(
            &repo,
            RemoteMergeReconcileScope::Pull {
                branch_open_at_start: Some("feature"),
            },
        )
        .unwrap()
        .expect("pull should reconcile a branch that was open before server marked it closed");
        let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
        let reconciled = apply_remote_merge_reconcile(&lock, &repo, &root, true, plan)
            .unwrap()
            .expect("planned pull reconciliation should rotate branches");

        assert_eq!(reconciled.closed_branch, "feature");
        assert!(reconciled.reset_worktree);
        assert!(
            repo.get_branch("feature").unwrap().is_none(),
            "remotely merged branch should be removed from local history"
        );
        let current = repo.get_current_branch_name().unwrap().unwrap();
        assert_eq!(current, reconciled.new_branch);
        assert_eq!(
            repo.get_branch_head(&current).unwrap(),
            Some(main_after_web_merge.clone())
        );
        assert_eq!(repo.get_head().unwrap(), Some(main_after_web_merge));
    }

    /// The old `create_conflict_content` wrapped the entire file in one set
    /// of markers, so even a one-line divergence produced a ~50-line
    /// conflict. With diffy's 3-way merge, identical surrounding lines come
    /// through clean and only the diverging hunk is marked.
    #[test]
    fn conflict_content_marks_only_diverging_hunks() {
        let base = "alpha\nshared line\nomega\n";
        let ours = "alpha\nour change\nomega\n";
        let theirs = "alpha\ntheir change\nomega\n";

        let merged = create_conflict_content(base, ours, theirs, "feature", "main");
        assert!(merged.conflicted);
        let out = merged.content;

        // Surrounding unchanged lines stay outside the markers.
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.first().copied(), Some("alpha"));
        assert_eq!(lines.last().copied(), Some("omega"));

        // The marker labels are rewritten to the branch names.
        let feature_marker = format!("{OURS_MARKER} feature");
        let main_marker = format!("{THEIRS_MARKER} main");
        assert!(out.contains(&feature_marker), "actual: {out}");
        assert!(out.contains(&main_marker), "actual: {out}");

        // The unchanged lines are NOT inside the conflict block.
        let inside_conflict = out
            .split(&feature_marker)
            .nth(1)
            .and_then(|s| s.split(&main_marker).next())
            .unwrap_or("");
        assert!(
            !inside_conflict.contains("alpha"),
            "shared `alpha` leaked into conflict block: {inside_conflict}"
        );
        assert!(
            !inside_conflict.contains("omega"),
            "shared `omega` leaked into conflict block: {inside_conflict}"
        );
        assert!(inside_conflict.contains("our change"));
        assert!(inside_conflict.contains("their change"));
    }

    /// When both sides made the exact same change relative to base, diffy
    /// returns a clean merge — no markers in the output.
    #[test]
    fn conflict_content_clean_when_both_sides_agree() {
        let base = "alpha\nbeta\ngamma\n";
        let same = "alpha\nbeta changed\ngamma\n";

        let merged = create_conflict_content(base, same, same, "feature", "main");
        assert!(!merged.conflicted);
        let out = merged.content;
        assert!(!out.contains(OURS_MARKER), "expected clean merge: {out}");
        assert!(!out.contains(THEIRS_MARKER), "expected clean merge: {out}");
        assert_eq!(out.trim_end(), "alpha\nbeta changed\ngamma");
    }

    /// The regression this guards: both sides edit the *same file* but at
    /// distant, non-overlapping lines. diffy reconciles them into one clean
    /// file with no markers, so `conflicted` is false and the merge/sync/
    /// mount-pull call sites must NOT report a conflict. Before the
    /// fix, those sites flagged any both-sides-edited file regardless of
    /// overlap.
    #[test]
    fn conflict_content_clean_when_edits_dont_overlap() {
        let base = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
        let ours = "ALPHA-CHANGED\nbeta\ngamma\ndelta\nepsilon\n";
        let theirs = "alpha\nbeta\ngamma\ndelta\nEPSILON-CHANGED\n";

        let merged = create_conflict_content(base, ours, theirs, "feature", "main");
        let out = merged.content;

        assert!(
            !merged.conflicted && !content_has_conflict_markers(&out),
            "non-overlapping edits must merge clean, got:\n{out}"
        );
        // Both sides' changes survive in the merged result.
        assert!(out.contains("ALPHA-CHANGED"));
        assert!(out.contains("EPSILON-CHANGED"));
    }

    /// The `oak pull` regression (tailwind.css, 2026-10-07): a minified file
    /// whose one long line lacks a trailing newline, edited differently on
    /// both sides. diffy glued `=======` / `>>>>>>>` onto the unterminated
    /// line, the column-0 marker scan found only `<<<<<<<`, and the shared
    /// resolver returned the markered blob as a *clean* merge — which the
    /// pull sync then auto-committed. It must be reported as a conflict, with
    /// every marker (relabelled) on a line of its own.
    #[test]
    fn resolver_flags_single_long_line_conflict_without_trailing_newline() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let header = "/*! tailwindcss v4.1.0 | MIT License | https://tailwindcss.com */\n";
        let css = |tag: &str| format!("{header}.a{{x:0}}{}.z{{y:1}}", tag.repeat(40_000));
        let entry = |content: String| ManifestEntry {
            path: "assets/tailwind.css".to_string(),
            blob_hash: repo.put_blob(content.into_bytes()).unwrap(),
            mode: oak_core::FileMode::Regular,
        };
        let base = Manifest::new(vec![entry(css("b"))]);
        let conflicts = vec![MergeConflict {
            path: "assets/tailwind.css".to_string(),
            branch_entry: Some(entry(css("o"))),
            parent_entry: Some(entry(css("t"))),
        }];

        let resolution = resolve_conflicts_with_markers(
            &repo,
            &mut |path| Ok(base.get(path).cloned()),
            conflicts,
            "pin-button",
            "main",
        )
        .unwrap();

        assert_eq!(resolution.conflict_paths, vec!["assets/tailwind.css"]);
        assert!(resolution.binary_conflict_paths.is_empty());
        let blob = repo
            .get_blob(&resolution.entries[0].blob_hash)
            .unwrap()
            .unwrap();
        let merged = String::from_utf8(blob.content).unwrap();
        let marker_lines: Vec<&str> = merged
            .lines()
            .filter(|l| {
                [OURS_MARKER, "|||||||", "=======", THEIRS_MARKER]
                    .iter()
                    .any(|m| l.contains(m))
            })
            .collect();
        assert_eq!(
            marker_lines,
            vec![
                format!("{OURS_MARKER} pin-button").as_str(),
                "||||||| original",
                "=======",
                format!("{THEIRS_MARKER} main").as_str()
            ],
            "markers must be whole lines, not glued onto the CSS"
        );
        assert!(content_has_conflict_markers(&merged));
        assert!(content_has_conflict_marker_delimiter(&merged));
    }

    /// Conflict-ness comes from the 3-way merge, not from scanning the output:
    /// a clean merge of a file that legitimately contains column-0 marker
    /// lines (a conflict fixture, docs about conflicts) is not a conflict, and
    /// its marker-looking lines are not relabelled.
    #[test]
    fn conflict_content_clean_merge_of_marker_fixture_is_not_a_conflict() {
        let fixture = format!("{OURS_MARKER} ours\nx\n=======\ny\n{THEIRS_MARKER} theirs\n");
        let base = format!("top\n{fixture}bottom\n");
        let ours = format!("TOP\n{fixture}bottom\n");
        let theirs = format!("top\n{fixture}BOTTOM\n");

        let out = create_conflict_content(&base, &ours, &theirs, "feature", "main");

        assert!(
            !out.conflicted,
            "non-overlapping edits are clean: {}",
            out.content
        );
        assert_eq!(out.content, format!("TOP\n{fixture}BOTTOM\n"));
    }

    /// A real unresolved conflict has both markers at column 0 — flag it.
    #[test]
    fn conflict_markers_detected_at_column_zero() {
        let content = format!(
            "alpha\n{OURS_MARKER} feature\nour change\n=======\ntheir change\n{THEIRS_MARKER} main\nomega\n"
        );
        assert!(content_has_conflict_markers(&content));
    }

    /// Markers that appear only inside string literals / mid-line — as they do
    /// in oak's own source (doc comments, test fixtures, error messages) — are
    /// NOT real conflicts and must not be flagged.
    #[test]
    fn conflict_markers_ignored_when_not_at_column_zero() {
        // Indented (mid-line) markers, e.g. inside a string literal in code.
        let indented = format!("    let s = \"{OURS_MARKER} x\";\n    // {THEIRS_MARKER} y\n");
        assert!(!content_has_conflict_markers(&indented));

        // Both markers present but embedded inside a single source line.
        let embedded =
            format!("remove every {OURS_MARKER} / ======= / {THEIRS_MARKER} line before saving\n");
        assert!(!content_has_conflict_markers(&embedded));
    }

    /// Only one marker at column 0 (without its pair) is not a conflict.
    #[test]
    fn conflict_markers_require_both_sides() {
        let only_ours = format!("{OURS_MARKER} feature\nour change\n");
        assert!(!content_has_conflict_markers(&only_ours));
    }

    /// Continue-time checks reject any column-zero delimiter, including
    /// malformed one-sided marker fragments.
    #[test]
    fn conflict_marker_delimiters_detect_stray_column_zero_markers() {
        assert!(content_has_conflict_marker_delimiter(&format!(
            "{OURS_MARKER} feature\nresolved\n"
        )));
        assert!(content_has_conflict_marker_delimiter("resolved\n=======\n"));
        assert!(content_has_conflict_marker_delimiter(&format!(
            "resolved\n{THEIRS_MARKER} main\n"
        )));
        assert!(!content_has_conflict_marker_delimiter(&format!(
            "    {OURS_MARKER} in a string\n    =======\n    {THEIRS_MARKER} in a string\n"
        )));
    }

    /// A diff3 base section left behind by a bad resolution (the old
    /// `oak conflict take --ours` kept `||||||| original` and the base lines)
    /// carries no `<<<<<<<` / `=======` / `>>>>>>>`, so the continue gate
    /// must recognise the base marker on its own.
    #[test]
    fn conflict_marker_delimiters_detect_leftover_diff3_base_section() {
        assert!(content_has_conflict_marker_delimiter(&format!(
            "ours\n{BASE_MARKER} original\nbase\n"
        )));
        assert!(content_has_conflict_marker_delimiter(&format!(
            "ours\r\n{BASE_MARKER} original\r\nbase\r\n"
        )));
        assert!(content_has_conflict_marker_delimiter(&format!(
            "ours\n{BASE_MARKER}\n"
        )));
        assert!(!content_has_conflict_marker_delimiter(&format!(
            "    {BASE_MARKER} in a string\n"
        )));
        assert!(!content_has_conflict_marker_delimiter(
            "| a | b |\n|---|---|\n"
        ));
    }

    /// `prune_merged_branches` removes exactly the branches whose tips main's
    /// history records as squash-merged (plus headless closed rows), and
    /// keeps everything else: the current branch, branches with unmerged
    /// work, and fresh branches seeded at main's head.
    #[test]
    fn prune_removes_merged_branches_only() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, _) = manifest_entry(&repo, "README.md", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();

        let new_branch = |name: &str| {
            repo.store_branch(&oak_core::Branch::new(
                name.to_string(),
                None,
                Some("main".to_string()),
            ))
            .unwrap();
        };
        let commit_on = |name: &str, file: &str, parent: &Hash| {
            let (entry, _) = manifest_entry(&repo, file, file);
            let manifest_hash = repo.put_manifest(vec![base_entry.clone(), entry]).unwrap();
            repo.put_commit(
                name.to_string(),
                Some(parent.clone()),
                None,
                manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap()
        };

        // Merged on main (web UI / another client): tip recorded as the
        // squash commit's merge_parent_hash.
        new_branch("merged");
        let merged_tip = commit_on("merged", "merged.txt", &base_head);
        repo.set_branch_head("merged", &merged_tip).unwrap();
        let squash = repo
            .put_commit(
                "main".to_string(),
                Some(base_head.clone()),
                Some(merged_tip.clone()),
                repo.get_commit(&merged_tip).unwrap().unwrap().manifest_hash,
                "<remote>".to_string(),
                Some("merged".to_string()),
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        repo.set_branch_head("main", &squash).unwrap();

        // Merged, but with a local commit past the merged tip — must be kept.
        new_branch("merged-plus-work");
        repo.set_branch_head("merged-plus-work", &merged_tip)
            .unwrap();
        let extra = commit_on("merged-plus-work", "extra.txt", &merged_tip);
        repo.set_branch_head("merged-plus-work", &extra).unwrap();

        // Fresh branch seeded at main's new head: head is a main commit, not
        // a merged tip — must be kept.
        new_branch("fresh");
        repo.set_branch_head("fresh", &squash).unwrap();

        // Closed tombstone without a head: nothing to lose — pruned.
        let mut headless =
            oak_core::Branch::new("headless".to_string(), None, Some("main".to_string()));
        headless.status = BranchStatus::Closed;
        repo.store_branch(&headless).unwrap();

        // Current branch is never pruned, even at the merged tip.
        new_branch("current");
        repo.set_branch_head("current", &merged_tip).unwrap();
        repo.set_current_branch("current").unwrap();

        let mut pruned = prune_merged_branches(&repo).unwrap();
        pruned.sort();
        assert_eq!(pruned, vec!["headless".to_string(), "merged".to_string()]);

        assert!(repo.get_branch("merged").unwrap().is_none());
        assert!(repo.get_branch("headless").unwrap().is_none());
        assert!(repo.get_branch("merged-plus-work").unwrap().is_some());
        assert!(repo.get_branch("fresh").unwrap().is_some());
        assert!(repo.get_branch("current").unwrap().is_some());
        assert!(repo.get_branch("main").unwrap().is_some());
        assert!(
            repo.get_branch_head("merged").unwrap().is_none(),
            "pruned branch's head pointer should be deleted too"
        );
    }

    // ---- merge-base certification on partial graphs -------------------------
    //
    // Invariant: a merge base computed on a partial local graph equals the
    // complete-graph result, or is reported unavailable. Never a different
    // (stale) base.

    use super::merge_base_fixtures as fx;

    fn identity(repo: &dyn Repository, a: &Hash, b: &Hash) -> MergeBaseIdentity {
        resolve_merge_base_identity_from_heads(repo, "a", Some(a), None, "main", Some(b)).unwrap()
    }

    fn identity_label(identity: &MergeBaseIdentity) -> String {
        match identity {
            MergeBaseIdentity::Commit(hash) => format!("commit {}", hash.short()),
            MergeBaseIdentity::DeclaredRoot => "declared-root".into(),
            MergeBaseIdentity::Unavailable(reason) => format!("unavailable {reason:?}"),
        }
    }

    #[test]
    fn merge_base_squash_revert_full_graph_is_x() {
        let s = fx::squash_revert();
        let (_dir, full) = s.graph.materialize(|_| true);
        match identity(&full, &s.a1, &s.h) {
            MergeBaseIdentity::Commit(base) => assert_eq!(base, s.x, "full graph must resolve X"),
            other => panic!("full graph must resolve X, got {}", identity_label(&other)),
        }
    }

    /// Confirmed Blocker: with main's first-parent history above X missing,
    /// C is reachable at depth 2 through H's merge parent Z1 while X is only
    /// reachable through a missing edge at depth 3. The old depth filter
    /// dismissed that gap and certified C, re-applying X's reverted change.
    #[test]
    fn merge_base_partial_graph_never_certifies_stale_base_behind_target_gap() {
        let s = fx::squash_revert();
        // Each partial shape drops a different slice of main's history.
        let shapes: Vec<(&str, Vec<Hash>)> = vec![
            ("M7 missing", vec![s.m[6].clone()]),
            (
                "R and M1..M7 missing",
                std::iter::once(s.r.clone())
                    .chain(s.m[..7].iter().cloned())
                    .collect(),
            ),
            ("M1 missing", vec![s.m[0].clone()]),
            ("M9 missing", vec![s.m[8].clone()]),
        ];
        for (label, dropped) in shapes {
            let (_dir, partial) = s.graph.materialize(|c| !dropped.contains(&c.hash));
            match identity(&partial, &s.a1, &s.h) {
                MergeBaseIdentity::Commit(base) => {
                    assert_ne!(base, s.c, "{label}: certified stale base C");
                    assert_eq!(base, s.x, "{label}: certified a non-merge-base");
                }
                MergeBaseIdentity::Unavailable(MergeBaseUnavailable::IncompleteAncestry {
                    missing,
                    ..
                }) => assert!(
                    dropped.iter().any(|d| missing.contains(d)),
                    "{label}: unavailable must name the gap that hides X, got {missing:?}"
                ),
                other => panic!("{label}: unexpected {}", identity_label(&other)),
            }
        }
    }

    /// Replays the review preparation loop (fetch exactly the reported gaps,
    /// retry) from an empty local graph: it must converge on X, never C.
    #[test]
    fn merge_base_hydration_loop_converges_on_true_base() {
        let s = fx::squash_revert();
        let (_dir, partial) = s.graph.materialize(|c| c.hash == s.a1 || c.hash == s.h);
        let mut rounds = 0;
        let base = loop {
            rounds += 1;
            assert!(rounds < 32, "hydration did not converge");
            match identity(&partial, &s.a1, &s.h) {
                MergeBaseIdentity::Unavailable(MergeBaseUnavailable::IncompleteAncestry {
                    missing,
                    ..
                }) => {
                    for hash in &missing {
                        partial
                            .store_commit(s.graph.get(hash).expect("reported gap exists"))
                            .unwrap();
                    }
                }
                MergeBaseIdentity::Commit(base) => break base,
                other => panic!("unexpected {}", identity_label(&other)),
            }
        };
        assert_eq!(
            base,
            s.x,
            "hydration certified {} (C = {})",
            base.short(),
            s.c.short()
        );
    }

    /// A merged branch forked far below the candidate leaves a blocking gap
    /// that is really an old main ancestor. The review hydration policy must
    /// link it into the candidate's first-parent history (bounded work) rather
    /// than walk it to the root or give up.
    #[test]
    fn merge_base_hydration_links_deep_merged_branch_fork_into_candidate_history() {
        let mut g = fx::Graph::new();
        let mut main = vec![g.add("main", None, None)];
        for _ in 1..300 {
            let head = main.last().unwrap().clone();
            main.push(g.add("main", Some(&head), None));
        }
        // Branch z forked at main[250], merged after the candidate main[280].
        let z1 = g.add("z", Some(&main[250]), None);
        let z2 = g.add("z", Some(&z1), None);
        let a1 = g.add("a", Some(&main[280]), None);
        let h = g.add("main", Some(&main[299]), Some(&z2));
        // Shallow worker: main[270..] plus the heads' own rows.
        let keep: std::collections::HashSet<Hash> = main[270..]
            .iter()
            .cloned()
            .chain([z1.clone(), z2.clone(), a1.clone(), h.clone()])
            .collect();
        let (_dir, partial) = g.materialize(|c| keep.contains(&c.hash));
        let before = partial.get_all_commits().unwrap().len();
        let (identity, rounds) = fx::hydrate_like_review(&g, &partial, &a1, &h, 64).unwrap();
        let MergeBaseIdentity::Commit(base) = identity else {
            panic!("unexpected {}", identity_label(&identity));
        };
        assert_eq!(base, main[280]);
        let fetched = partial.get_all_commits().unwrap().len() - before;
        eprintln!("rounds={rounds} fetched={fetched}");
        assert!(
            fetched <= 64,
            "linking must stay bounded, fetched {fetched}"
        );
    }

    /// Shallow boundaries below the base stay certifiable (no over-blocking):
    /// only R is missing, and R is below C/X on both sides.
    #[test]
    fn merge_base_shallow_boundary_below_base_is_certified() {
        let s = fx::squash_revert();
        let (_dir, partial) = s.graph.materialize(|c| c.hash != s.r);
        match identity(&partial, &s.a1, &s.h) {
            MergeBaseIdentity::Commit(base) => assert_eq!(base, s.x),
            other => panic!(
                "shallow boundary must not block: {}",
                identity_label(&other)
            ),
        }
        // A branch whose only gap is its fork point's own parent (the fresh
        // shallow worker shape) is certified too.
        let (_dir2, shallow) = s
            .graph
            .materialize(|c| c.hash != s.r && c.hash != s.c && c.hash != s.z1);
        match resolve_merge_base_identity_from_heads(
            &shallow,
            "a",
            Some(&s.a1),
            None,
            "main",
            Some(&s.m[8]),
        )
        .unwrap()
        {
            MergeBaseIdentity::Commit(base) => assert_eq!(base, s.x),
            other => panic!(
                "fresh shallow shape must certify: {}",
                identity_label(&other)
            ),
        }
    }
}
