//! `oak ready [BRANCH] [--off]`: mark a branch ready to merge, or clear it.
//!
//! Ready says the branch's work is done. It holds for the head it was set
//! on: the next push clears it, and so do closing and merging. `oak finish`
//! sets it. Merging never asks for it. `oak branch list --ready` lists the
//! branches that have it.

use std::path::Path;

use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};

use super::branch::{RemoteIdentity, RemoteWorkspace};
use crate::output;

/// The server's answer to marking a branch.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReadyReceipt {
    pub ready: bool,
    #[serde(default)]
    pub ready_at: Option<String>,
    #[serde(default)]
    pub head: Option<String>,
}

#[derive(Serialize)]
struct ReadyJson {
    schema_version: u32,
    kind: &'static str,
    branch: String,
    ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ready_at: Option<String>,
    head: Option<String>,
    recommended_next_commands: Vec<String>,
}

/// Mark `branch` on the remote ready (or clear it). With `head`, the server
/// refuses when the branch is at another commit there. `None` when the
/// server predates ready marks.
pub(crate) async fn mark_remote(
    remote: &RemoteIdentity,
    branch: &str,
    ready: bool,
    head: Option<&str>,
) -> Result<Option<ReadyReceipt>> {
    let url = format!(
        "{}/api/{}/{}/branches/{}/ready",
        remote.remote_url.trim_end_matches('/'),
        remote.owner,
        remote.repo_name,
        oak_core::urlencoding::encode(branch)
    );
    let mut body = serde_json::json!({ "ready": ready });
    if let Some(head) = head {
        body["head"] = serde_json::json!(head);
    }
    let mut req = crate::http::api_client().post(&url).json(&body);
    if let Some(token) = remote.token.as_deref() {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
        return Ok(None);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        // An unknown route answers with an empty body; a missing branch
        // says so in the JSON error.
        let body = resp.text().await.unwrap_or_default();
        return match crate::http::json_error_message(body.trim()) {
            Some(message) => Err(OakError::Server(format!("HTTP {status}: {message}"))),
            None => Ok(None),
        };
    }
    if !status.is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    resp.json()
        .await
        .map(Some)
        .map_err(|e| OakError::Http(e.to_string()))
}

pub async fn run(path: &Path, branch: Option<&str>, off: bool, json: bool) -> Result<()> {
    let workspace = RemoteWorkspace::open(path)?;
    let repo = &workspace.repo;
    let current = oak_core::Repository::get_current_branch_name(repo)?.filter(|n| !n.is_empty());
    let branch = match branch.or(current.as_deref()) {
        Some(name) => name.to_string(),
        None => {
            return Err(OakError::InvalidArgument(
                "no current branch: name the branch, as in `oak ready NAME`".to_string(),
            ))
        }
    };
    if branch == oak_core::DEFAULT_BRANCH {
        return Err(OakError::InvalidArgument(
            "main is never marked ready; mark the branch you're working on".to_string(),
        ));
    }
    // Mark the head this checkout has, so a push someone else made since is
    // not marked ready by mistake, and unpushed work is refused.
    let head = if off {
        None
    } else {
        super::commit::resolve_effective_head(repo, &branch)?.map(|h| h.to_string())
    };
    let receipt = mark_remote(&workspace.remote, &branch, !off, head.as_deref())
        .await?
        .ok_or_else(|| {
            OakError::Server(
                "this server doesn't support ready marks yet; please update it".to_string(),
            )
        })?;
    if json {
        output::print_json(&ReadyJson {
            schema_version: crate::work_state::SCHEMA_VERSION,
            kind: "branch_ready",
            branch,
            ready: receipt.ready,
            ready_at: receipt.ready_at,
            head: receipt.head,
            recommended_next_commands: Vec::new(),
        })
    } else {
        if receipt.ready {
            output::success(&format!("Marked '{branch}' ready"));
        } else {
            output::success(&format!("'{branch}' is not marked ready"));
        }
        Ok(())
    }
}
