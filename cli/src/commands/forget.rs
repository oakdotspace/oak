//! `oak forget PATH`: erase a file's contents from every commit.
//!
//! The server does the work (`/api/:owner/:name/retention/forget`). Commits
//! keep their hashes, so nobody has to clone again; from then on the server
//! has no content for those versions, and says so with the same
//! `retention_expired` code as an expired one (see [`super::known_loss`]).
//!
//! There is no undo, so the command first shows what would go, then asks for
//! the path to be typed. Scripts pass `--yes`.

use std::time::Duration;

use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::access::RepoTarget;
use crate::http::bounded_body;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
/// The server reads every commit's tree first, which takes a while in a repo
/// with a long history.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// Paths and branches named before "and N more".
const MAX_NAMED: usize = 10;

/// What the server says would go, or went.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Found {
    pub path: String,
    /// Contents to erase, or erased.
    pub versions: usize,
    /// Contents of this path forgotten before.
    #[serde(default)]
    pub already_forgotten: usize,
    /// `main` has one of the path's contents now, which stays.
    #[serde(default)]
    pub on_main: bool,
    /// Other paths that have had one of the same contents.
    #[serde(default)]
    pub other_paths: Vec<String>,
    /// Open branches whose head has one of them.
    #[serde(default)]
    pub branches: Vec<String>,
    /// The repo is linked to a git repository.
    #[serde(default)]
    pub git_linked: bool,
    /// Whether the stored bytes are deleted already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erased: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ForgetJson {
    schema_version: u32,
    repo: String,
    #[serde(flatten)]
    found: Found,
}

/// Trim a leading `./` and slashes the way people write paths. Spaces stay:
/// without them the path is another file's.
fn normalize(path: &str) -> String {
    path.strip_prefix("./")
        .unwrap_or(path)
        .trim_matches('/')
        .to_string()
}

fn count(n: usize) -> String {
    match n {
        1 => "1 version".to_string(),
        n => format!("{n} versions"),
    }
}

fn named(items: &[String]) -> String {
    let mut out = items
        .iter()
        .take(MAX_NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > MAX_NAMED {
        out.push_str(&format!(" and {} more", items.len() - MAX_NAMED));
    }
    out
}

/// What to know before saying yes, a line each.
fn before(slug: &str, found: &Found) -> Vec<String> {
    let mut lines = vec![format!(
        "This erases {} of {} from every commit in {slug}. It can't be undone.",
        count(found.versions),
        found.path
    )];
    if found.on_main {
        lines.push(
            "The version on main now stays. To erase it too, first merge a change that removes \
             or replaces it."
                .to_string(),
        );
    }
    if !found.other_paths.is_empty() {
        lines.push(format!(
            "The same content is erased at: {}",
            named(&found.other_paths)
        ));
    }
    if !found.branches.is_empty() {
        lines.push(format!(
            "Open branches that have it (one that added it can't merge until it removes the file): {}",
            named(&found.branches)
        ));
    }
    if found.git_linked {
        lines.push(
            "The linked git repository keeps its copy, and syncing stops while its history needs \
             this file."
                .to_string(),
        );
    }
    lines.push(
        "Copies people already have stay with them. If the file held a password or a key, \
         change it."
            .to_string(),
    );
    lines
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
        .unwrap_or_else(|| {
            format!(
                "{} can't forget a file: the server doesn't know how, or the repository isn't \
                 visible to you (HTTP {status})",
                target.slug()
            )
        });
    OakError::Server(message)
}

async fn send(target: &RepoTarget, req: reqwest::RequestBuilder) -> Result<Found> {
    let response = req
        .send()
        .await
        .map_err(|e| OakError::Http(format!("forget on {}: {e}", target.slug())))?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if !status.is_success() {
        return Err(error_for(target, status, &body));
    }
    serde_json::from_slice(&body)
        .map_err(|e| OakError::Server(format!("unreadable forget response: {e}")))
}

/// Ask for the path to be typed. Anything else cancels.
fn confirmed(path: &str) -> Result<bool> {
    output::print_raw(&format!("Type {path} to erase it: "));
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim_end_matches(['\r', '\n']) == path)
}

/// `oak forget PATH [--yes]`.
pub async fn run(target: RepoTarget, path: &str, yes: bool, json: bool) -> Result<()> {
    let path = normalize(path);
    if path.is_empty() {
        return Err(OakError::InvalidArgument("name a file".to_string()));
    }
    let slug = target.slug();
    let url = target.url("retention/forget");
    let query = format!("{url}?path={}", oak_core::urlencoding::encode(&path));
    let found = send(
        &target,
        target.request(reqwest::Method::GET, query, REQUEST_TIMEOUT),
    )
    .await?;
    if found.versions == 0 {
        if json {
            return output::print_json(&ForgetJson {
                schema_version: SCHEMA_VERSION,
                repo: slug,
                found,
            });
        }
        output::info(&if found.on_main {
            format!(
                "Nothing to erase: {} has only had the version on main. Merge a change that \
                 removes or replaces it, then run this again.",
                found.path
            )
        } else if found.already_forgotten > 0 {
            format!("{} is already forgotten.", found.path)
        } else {
            format!("{} has only ever been empty.", found.path)
        });
        return Ok(());
    }
    if !yes {
        if json || !output::can_prompt() {
            return Err(OakError::InvalidArgument(format!(
                "{} Re-run with --yes to erase it",
                before(&slug, &found).join(" ")
            )));
        }
        for line in before(&slug, &found) {
            output::print_line(&line);
        }
        if !confirmed(&found.path)? {
            output::info("Cancelled; nothing was erased.");
            return Ok(());
        }
    }
    let done = send(
        &target,
        target
            .request(reqwest::Method::POST, url, REQUEST_TIMEOUT)
            .json(&serde_json::json!({ "path": found.path, "versions": found.versions })),
    )
    .await?;
    if json {
        return output::print_json(&ForgetJson {
            schema_version: SCHEMA_VERSION,
            repo: slug,
            found: done,
        });
    }
    output::success(&format!(
        "Forgot {} of {}. Every commit keeps its hash.",
        count(done.versions),
        done.path
    ));
    if yes {
        // The prompt said all this already.
        for line in before(&slug, &done).iter().skip(1) {
            output::print_line(line);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_trimmed() {
        assert_eq!(normalize("./config/prod.env"), "config/prod.env");
        assert_eq!(normalize("/config/prod.env"), "config/prod.env");
        assert_eq!(normalize("/"), "");
        assert_eq!(normalize("notes.txt "), "notes.txt ");
    }

    #[test]
    fn says_what_goes_and_what_stays() {
        let found = Found {
            path: "prod.env".to_string(),
            versions: 2,
            on_main: true,
            other_paths: (0..12).map(|n| format!("copy{n}")).collect(),
            branches: vec!["old-work".to_string()],
            git_linked: true,
            ..Found::default()
        };
        let text = before("acme/widgets", &found).join("\n");
        for part in [
            "2 versions of prod.env",
            "can't be undone",
            "main now stays",
            "copy9 and 2 more",
            "old-work",
            "git repository keeps its copy",
            "change it",
        ] {
            assert!(text.contains(part), "missing {part:?} in:\n{text}");
        }
        let plain = Found {
            path: "prod.env".to_string(),
            versions: 1,
            ..Found::default()
        };
        let text = before("acme/widgets", &plain);
        assert_eq!(text.len(), 2, "{text:?}");
        assert!(text[0].contains("1 version of prod.env"));
    }
}
