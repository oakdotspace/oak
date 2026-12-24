//! Local reconciliation and pruning for branches already squash-merged on the server.

use std::collections::HashSet;
use std::path::Path;

use oak_core::{BranchStatus, Hash, OakError, Repository, Result};

use super::server::next_open_personal_branch_name;
use crate::commands::merge_tree;
use crate::output;
use crate::workdir_lock::WorkdirLock;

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
        let behind_main = branch_commit.manifest_hash != main_commit.manifest_hash;
        // The plan only runs with the branch's head at a merged tip. A tip
        // committed under another branch's name means an earlier reconcile
        // seeded this branch there, so it has no commits of its own to retire.
        // Its first-parent lineage can't tell: it includes the merged branch's
        // commits. A renamed branch's commits keep their old name too, so it
        // also waits until the tree is clean.
        if behind_main && branch_commit.branch_name != plan.branch_name {
            return Ok(None);
        }
        behind_main
    };

    let held_root = repo
        .get_commit(&plan.branch_head)?
        .map(|commit| commit.manifest_hash);
    let branch_name = plan.branch_name;
    let seed_head = if behind_main {
        plan.branch_head
    } else {
        plan.main_head
    };

    let new_branch_name = next_open_personal_branch_name(repo)?;
    let new_br = oak_core::Branch::new(new_branch_name.clone(), None, Some("main".to_string()));
    // Recorded before the refs move; see `switch_to_fresh_main_branch`.
    let worktree_update = match &main_manifest {
        Some(main_manifest) => Some(merge_tree::begin_reset_after_refs(
            lock,
            root,
            repo,
            held_root.as_ref(),
            &main_manifest.hash,
            crate::worktree_update::Refs::on_branch(&new_branch_name, &seed_head),
        )?),
        None => None,
    };
    repo.reconcile_remote_merge_branch_state(&branch_name, &new_br, &seed_head)?;
    // The merged branch's work is on main now — drop the closed tombstone
    // the reconcile transaction left behind (best-effort; backends without
    // delete support keep the closed row).
    let _ = repo.delete_branch(&branch_name);

    if let (Some(main_manifest), Some(reset)) = (main_manifest, worktree_update) {
        reset.write(lock, root, repo, &main_manifest)?;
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

pub(super) fn main_history_contains_merge_parent(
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
            // An open branch with no commits of its own sits at main's head,
            // which is often a merge tip, but it is unmerged work-to-be, not a
            // merged branch. Keep it.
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
