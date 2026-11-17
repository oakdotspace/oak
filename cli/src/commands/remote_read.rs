//! `oak ls --remote`: look at paths outside this checkout (a directory
//! outside a partial checkout, say) without widening it.
//!
//! It is read-only and never touches refs, branch rows or working files.
//! It goes through the server's permission-checked routes, so a path the
//! caller can't read is simply absent. `oak cat --remote` lives with
//! `oak doctor file --remote`, whose bytes are verified against the pinned
//! manifest; a listing is something the server redacts rather than proves, so
//! its JSON says `verified: false`.

use std::path::Path;

use oak_core::{Hash, OakError, Result};
use serde::{Deserialize, Serialize};

use crate::commands::branch::{RemoteIdentity, RemoteWorkspace};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
/// Bound on one listing response.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// The commit `revision` names on the remote: a full hash as is, otherwise a
/// branch name resolved through the branch list. Returns how it was found.
async fn resolve_revision(remote: &RemoteIdentity, revision: &str) -> Result<(Hash, &'static str)> {
    if revision.len() == 64 && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok((
            Hash::from_hex(&revision.to_ascii_lowercase())?,
            "explicit_commit",
        ));
    }
    if revision.len() >= 4 && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OakError::InvalidArgument(format!(
            "--rev {revision}: abbreviated hashes are ambiguous remotely; pass a branch name or the full 64-character commit hash"
        )));
    }
    let branches = crate::commands::branch::fetch_remote_branches(remote).await?;
    let branch = branches
        .iter()
        .find(|b| b.name == revision)
        .ok_or_else(|| OakError::BranchNotFound(revision.to_string()))?;
    let head = branch
        .head
        .as_deref()
        .ok_or_else(|| OakError::Server(format!("remote branch '{revision}' has no head")))?;
    Ok((Hash::from_hex(head)?, "remote_branch_list"))
}

/// `{remote}/api/{owner}/{repo}/{segments...}`, each segment encoded.
fn api_url(remote: &RemoteIdentity, segments: &[&str]) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&remote.remote_url)
        .map_err(|e| OakError::InvalidArgument(format!("remote URL: {e}")))?;
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .map_err(|()| OakError::InvalidArgument("remote URL can't take a path".into()))?
        .pop_if_empty()
        .extend(["api", remote.owner.as_str(), remote.repo_name.as_str()])
        .extend(segments);
    Ok(url)
}

/// GET `url` with the remote's credential, bounded; 404 becomes `None`.
async fn get_bounded(
    remote: &RemoteIdentity,
    url: reqwest::Url,
    what: &str,
) -> Result<Option<Vec<u8>>> {
    let client = crate::http::api_client();
    let timeout = crate::http::read_only_probe_timeout();
    let mut request = client.get(url).timeout(timeout);
    if let Some(token) = remote.token.as_deref() {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let shown = crate::http::redact_url_userinfo(&remote.remote_url);
    let transport = |error: reqwest::Error| {
        OakError::Http(format!(
            "{what} from {shown}: {}",
            crate::http::transport_failure_reason(&error, timeout)
        ))
    };
    let mut resp = request.send().await.map_err(transport)?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(OakError::AuthRequired {
            remote: shown.clone(),
            status: status.as_u16(),
        });
    }
    if !status.is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
            return Err(OakError::Server(format!(
                "{what} exceeds the {MAX_RESPONSE_BYTES}-byte client bound"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

fn normalize_dir(dir: &str) -> Result<String> {
    let dir = dir.replace('\\', "/");
    let dir = dir.trim_matches('/');
    if dir
        .split('/')
        .any(|part| part == "." || part == ".." || (part.is_empty() && !dir.is_empty()))
    {
        return Err(OakError::InvalidArgument(format!(
            "'{dir}': use a repo-relative path without `.` or `..`"
        )));
    }
    Ok(dir.to_string())
}

// ---------------------------------------------------------------------------
// oak ls --remote
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize, Clone)]
pub struct ListedEntry {
    pub name: String,
    pub path: String,
    /// `blob` or `tree`.
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub blob_hash: String,
}

#[derive(Serialize)]
struct LsJson {
    schema_version: u32,
    kind: &'static str,
    remote: String,
    revision: String,
    head_source: &'static str,
    commit: String,
    path: String,
    /// Listings are redacted by the server, not hash-verified.
    verified: bool,
    entries: Vec<ListedEntry>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    recommended_next_commands: Vec<String>,
}

pub async fn ls_remote(
    cwd: &Path,
    revision: &str,
    dir: &str,
    max_entries: usize,
    json: bool,
) -> Result<()> {
    let workspace = RemoteWorkspace::open(cwd)?;
    let remote = &workspace.remote;
    let dir = normalize_dir(dir)?;
    let (commit, head_source) = resolve_revision(remote, revision).await?;
    let mut segments = vec!["tree", commit.as_str()];
    segments.extend(dir.split('/').filter(|s| !s.is_empty()));
    let body = get_bounded(remote, api_url(remote, &segments)?, "remote listing")
        .await?
        .ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "'{}' is not a directory you can read at {revision}",
                if dir.is_empty() { "." } else { &dir }
            ))
        })?;
    let mut entries: Vec<ListedEntry> = serde_json::from_slice(&body)
        .map_err(|_| OakError::Server("the server returned an unreadable listing".into()))?;
    entries.sort_by(|a, b| (a.kind != "tree", &a.name).cmp(&(b.kind != "tree", &b.name)));
    let truncated = entries.len() > max_entries;
    entries.truncate(max_entries);
    if !json {
        for e in &entries {
            if e.kind == "tree" {
                output::print_line(&format!("{}/", e.name));
            } else {
                output::print_line(&e.name);
            }
        }
        if truncated {
            output::info(&format!(
                "(first {max_entries} entries; raise --max-entries)"
            ));
        }
        return Ok(());
    }
    let mut recommended_next_commands = Vec::new();
    if let Some(file) = entries.iter().find(|e| e.kind == "blob") {
        recommended_next_commands.push(format!(
            "oak cat --remote {} --rev {} --json",
            crate::commands::review::shell_quote_path(&file.path),
            crate::output::shell_quote(revision)
        ));
    }
    if !dir.is_empty() {
        recommended_next_commands.push(format!(
            "oak owners {} --json",
            crate::commands::review::shell_quote_path(&dir)
        ));
    }
    output::print_json(&LsJson {
        schema_version: SCHEMA_VERSION,
        kind: "remote_listing",
        remote: format!("{}/{}", remote.owner, remote.repo_name),
        revision: revision.to_string(),
        head_source,
        commit: commit.to_string(),
        path: dir,
        verified: false,
        entries,
        truncated,
        recommended_next_commands,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirs_are_normalized_and_dot_parts_refused() {
        assert_eq!(normalize_dir("/libs/auth/").unwrap(), "libs/auth");
        assert_eq!(normalize_dir("").unwrap(), "");
        assert!(normalize_dir("libs/../secret").is_err());
        assert!(normalize_dir("./libs").is_err());
        assert!(normalize_dir("libs//auth").is_err());
    }

    #[test]
    fn api_urls_encode_each_segment() {
        let remote = RemoteIdentity {
            remote_url: "https://oak.space/".to_string(),
            owner: "acme".to_string(),
            repo_name: "co".to_string(),
            token: None,
        };
        let url = api_url(&remote, &["tree", "abc", "a b", "c#d"]).unwrap();
        assert_eq!(
            url.as_str(),
            "https://oak.space/api/acme/co/tree/abc/a%20b/c%23d"
        );
    }
}
