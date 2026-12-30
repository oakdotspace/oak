//! `oak revert COMMIT`: undo a commit on the server.
//!
//! The server writes a commit that undoes COMMIT and lands it on COMMIT's
//! own branch, usually `main`, as the web's Revert button does. It refuses
//! when files the commit touched have changed since. Use it when main is
//! broken and the fix is to take a merge back out.
//!
//! `oak revert COMMIT --branch NAME` does it here instead, on a new branch
//! off latest `main`: a merge whose base is COMMIT and whose other side is
//! the commit before it, so later work on the same files stays, and what
//! can't be told apart is a conflict to resolve.

use std::path::Path;

use oak_core::{Hash, OakError, Result};
use serde_json::json;

use super::access::RepoTarget;
use super::api_call::{seg, str_of};
use super::diff::Endpoint;
use super::show::{download_contents, with_history};
use super::switch::WorktreePolicy;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

/// The full hash `commit` names: a unique prefix resolves in the checkout;
/// with `--repo` it must be the full 64-character hash.
fn full_hash(cwd: &Path, commit: &str, in_checkout: bool) -> Result<String> {
    let commit = commit.trim();
    if commit.len() == 64 && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(commit.to_ascii_lowercase());
    }
    if !in_checkout {
        return Err(OakError::InvalidArgument(format!(
            "{commit}: with --repo, pass the full 64-character commit hash"
        )));
    }
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = ctx.open()?;
    let hash: Hash = super::switch::resolve_commit_ref(repo.as_ref(), commit)?;
    Ok(hash.to_string())
}

pub async fn run(
    target: RepoTarget,
    cwd: &Path,
    commit: &str,
    in_checkout: bool,
    json_out: bool,
) -> Result<()> {
    let hash = full_hash(cwd, commit, in_checkout)?;
    let api = target.api();
    let value = api
        .send(
            api.request(
                reqwest::Method::POST,
                &format!(
                    "{}/{}/commits/{}/revert",
                    seg(&target.owner),
                    seg(&target.repo),
                    hash
                ),
            ),
            "reverting the commit",
        )
        .await
        .map_err(|error| match error {
            // Later work touched the same files.
            OakError::Refused(why) if in_checkout && why.contains("changed since") => {
                OakError::Refused(format!(
                    "{why}. Take it out on a branch instead: `oak revert {} --branch revert-{}`",
                    &hash[..12],
                    &hash[..8]
                ))
            }
            error => error,
        })?;
    let new_commit = str_of(&value, "commit_hash").to_string();
    let branch = str_of(&value, "branch_name").to_string();
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "reverted": hash,
            "commit": new_commit,
            "branch": branch,
            "recommended_next_commands": ["oak pull --json"],
        }));
    }
    output::success(&format!(
        "Reverted {} on {branch} with {}",
        &hash[..12],
        &new_commit[..new_commit.len().min(12)]
    ));
    Ok(())
}

/// Undo `commit` on the new branch `name`.
pub fn on_branch(cwd: &Path, commit: &str, name: &str, json_out: bool) -> Result<()> {
    if json_out {
        output::route_narration_to_stderr();
    }
    let ctx = crate::resolve::resolve(cwd)?;
    let hash = Hash::from_hex(&full_hash(cwd, commit, true)?)?;
    let endpoints = [Endpoint::Commit(hash.clone())];
    let read = |hash: &Hash| {
        ctx.open()?
            .get_commit(hash)?
            .ok_or_else(|| OakError::CommitNotFound(hash.to_string()))
    };
    let undone = with_history(&ctx, &endpoints, || read(&hash))?;
    let parent = undone.parent_hash.clone().ok_or_else(|| {
        OakError::InvalidArgument(format!(
            "{} is the first commit; there is nothing before it to go back to",
            hash.short()
        ))
    })?;
    let endpoints = [
        Endpoint::Commit(hash.clone()),
        Endpoint::Commit(parent.clone()),
    ];
    // Everything the merge reads, before the branch is made.
    let changes = with_history(&ctx, &endpoints, || {
        let repo = ctx.open()?;
        let files = |commit: &oak_core::Commit| {
            repo.get_manifest(&commit.manifest_hash)?
                .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))
        };
        Ok(files(&read(&parent)?)?.diff(&files(&undone)?))
    })?;
    download_contents(&ctx, &changes)?;
    {
        let repo = ctx.open()?;
        if !super::commit::worktree_is_clean_without_storing_blobs(repo.as_ref(), &ctx.work_tree)? {
            return Err(OakError::DirtyWorkingTree(
                "commit or discard your changes before taking a commit out".to_string(),
            ));
        }
    }

    super::switch::create(cwd, name, WorktreePolicy::Carry)?;
    let what = undone
        .message
        .as_deref()
        .and_then(|message| message.lines().next())
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .unwrap_or_else(|| hash.short().to_string());
    ctx.open()?
        .edit_branch_description(name, &format!("Revert \"{what}\""))?;
    let head = super::sync::take_out(cwd, &undone, &read(&parent)?)?;
    let Some(head) = head else {
        output::info(&format!(
            "main holds nothing of {} any more; {name} is empty",
            hash.short()
        ));
        return receipt(json_out, name, &hash, None);
    };
    output::success(&format!("Took {} out on branch {name}", hash.short()));
    output::item(if super::git_remote::of(cwd).is_some() {
        "Test it, then `oak push`"
    } else {
        "Test it, then `oak push` and `oak merge`"
    });
    receipt(json_out, name, &hash, Some(&head))
}

fn receipt(json_out: bool, branch: &str, reverted: &Hash, commit: Option<&Hash>) -> Result<()> {
    if !json_out {
        return Ok(());
    }
    let next: &[&str] = match commit {
        Some(_) => &["oak diff --branch --print", "oak push --json"],
        None => &[],
    };
    output::print_json(&json!({
        "schema_version": SCHEMA_VERSION,
        "reverted": reverted.to_string(),
        "commit": commit.map(Hash::to_string),
        "branch": branch,
        "recommended_next_commands": next,
    }))
}
