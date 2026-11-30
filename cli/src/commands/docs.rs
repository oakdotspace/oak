//! `oak docs`: read a repository's docs from the terminal.
//!
//! A repository's docs are the Markdown and text files in the folder its
//! settings name as its docs folder (Settings → General → Docs folder). The
//! server lists and serves them (`/api/:owner/:name/docs`), hiding anything
//! the caller's path rules hide. With no `--repo` this reads Oak's own docs
//! (`oak/oak`), so `oak docs merging` works anywhere.

use std::time::Duration;

use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::access::RepoTarget;
use super::branch_target::bounded_body;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Whose docs `oak docs` reads without `--repo`.
pub const OAK_DOCS_REPO: &str = "oak/oak";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageJson {
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub raw_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IndexWire {
    #[serde(default)]
    folder: String,
    pages: Vec<PageJson>,
}

#[derive(Debug, Serialize)]
pub struct IndexJson {
    pub schema_version: u32,
    pub repo: String,
    pub folder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub pages: Vec<PageJson>,
    pub recommended_next_commands: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PageTextJson {
    pub schema_version: u32,
    pub repo: String,
    pub name: String,
    pub text: String,
    pub recommended_next_commands: Vec<String>,
}

fn error_for(target: &RepoTarget, status: reqwest::StatusCode, body: &[u8]) -> OakError {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return OakError::AuthRequired {
            remote: target.remote.clone(),
            status: status.as_u16(),
        };
    }
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| match status {
            reqwest::StatusCode::NOT_FOUND => {
                format!("{} has no docs you can see (HTTP 404)", target.slug())
            }
            _ => format!("HTTP {status}"),
        });
    OakError::Server(message)
}

async fn get(target: &RepoTarget, url: String) -> Result<Vec<u8>> {
    let response = target
        .request(reqwest::Method::GET, url, REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| OakError::Http(format!("docs of {}: {e}", target.slug())))?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if !status.is_success() {
        return Err(error_for(target, status, &body));
    }
    Ok(body)
}

/// The `--repo` part of a command for `target`, empty for Oak's own docs.
fn repo_flag(target: &RepoTarget) -> String {
    let slug = target.slug();
    if slug == OAK_DOCS_REPO {
        String::new()
    } else {
        format!(" --repo {}", output::shell_quote(&slug))
    }
}

/// `oak docs` and `oak docs --search WORDS`: the pages, or the ones that
/// match every word.
pub async fn index(target: RepoTarget, search: Option<&str>, json: bool) -> Result<()> {
    let query = search.map(str::trim).filter(|q| !q.is_empty());
    let mut url = target.url("docs");
    if let Some(q) = query {
        url.push_str(&format!("?q={}", oak_core::urlencoding::encode(q)));
    }
    let body = get(&target, url).await?;
    let wire: IndexWire = serde_json::from_slice(&body)
        .map_err(|e| OakError::Server(format!("unreadable docs response: {e}")))?;
    let flag = repo_flag(&target);
    if json {
        let recommended_next_commands = wire
            .pages
            .first()
            .map(|p| vec![format!("oak docs {}{flag}", output::shell_quote(&p.name))])
            .unwrap_or_default();
        return output::print_json(&IndexJson {
            schema_version: SCHEMA_VERSION,
            repo: target.slug(),
            folder: wire.folder,
            query: query.map(str::to_string),
            pages: wire.pages,
            recommended_next_commands,
        });
    }
    if wire.pages.is_empty() {
        output::print_line("No pages match.");
        return Ok(());
    }
    let width = wire
        .pages
        .iter()
        .map(|p| p.name.chars().count())
        .max()
        .unwrap_or(0)
        .min(32);
    for page in &wire.pages {
        let about = match &page.line {
            Some(line) if !line.is_empty() => line.as_str(),
            _ => page.description.as_str(),
        };
        output::print_line(format!("{:<width$}  {about}", page.name).trim_end());
    }
    output::info(&format!("Read a page with: oak docs PAGE{flag}"));
    Ok(())
}

/// `oak docs PAGE`: a page's text as it is.
pub async fn page(target: RepoTarget, name: &str, json: bool) -> Result<()> {
    let name = name.trim().trim_matches('/');
    let encoded: Vec<String> = name
        .split('/')
        .map(|s| oak_core::urlencoding::encode(s).into_owned())
        .collect();
    let url = format!("{}/{}", target.url("docs"), encoded.join("/"));
    let body = get(&target, url).await?;
    let text = String::from_utf8_lossy(&body).into_owned();
    if json {
        return output::print_json(&PageTextJson {
            schema_version: SCHEMA_VERSION,
            repo: target.slug(),
            name: name.to_string(),
            text,
            recommended_next_commands: vec![format!("oak docs{}", repo_flag(&target))],
        });
    }
    output::print_line(text.trim_end());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_server_listing() {
        let wire: IndexWire = serde_json::from_value(serde_json::json!({
            "folder": "docs",
            "commit": "ab",
            "pages": [{"name": "marks", "path": "docs/marks.md", "title": "Marks",
                       "description": "Named pointers.", "url": "u", "raw_url": "r"}]
        }))
        .unwrap();
        assert_eq!(wire.folder, "docs");
        assert_eq!(wire.pages[0].name, "marks");
        assert!(wire.pages[0].line.is_none());
    }
}
