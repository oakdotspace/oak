//! `oak revert COMMIT`: undo a commit on the server.
//!
//! The server writes a commit that undoes COMMIT and lands it on COMMIT's
//! own branch, usually `main`, as the web's Revert button does. It refuses
//! when files the commit touched have changed since. Use it when main is
//! broken and the fix is to take a merge back out.

use std::path::Path;

use oak_core::{Hash, OakError, Result};
use serde_json::json;

use super::access::RepoTarget;
use super::api_call::{seg, str_of};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

/// The full hash `commit` names: a unique prefix resolves in the checkout;
/// with `--repo` it must be the full 64-character hash.
fn full_hash(cwd: &Path, commit: &str, in_checkout: bool) -> Result<String> {
    let commit = commit.trim().to_ascii_lowercase();
    if commit.len() == 64 && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(commit);
    }
    if !in_checkout {
        return Err(OakError::InvalidArgument(format!(
            "{commit}: with --repo, pass the full 64-character commit hash"
        )));
    }
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = ctx.open()?;
    let hash: Hash = super::switch::resolve_commit_ref(repo.as_ref(), &commit)?;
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
        .await?;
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
