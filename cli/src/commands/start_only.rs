//! `oak start "<task summary>" --only DIR`: begin a task whose checkout and
//! key reach only some folders.
//!
//! 1. Make the branch on the server, at main's head, with the summary as its
//!    description.
//! 2. Make an API key for it that reads and writes only those folders and
//!    pushes only that branch. The server holds it to that, and ends it when
//!    the branch is merged or closed.
//! 3. Clone the branch with that key. The checkout keeps the key as its own
//!    and holds nothing but those folders: unlike an ordinary worktree it
//!    isn't made from this checkout, whose database has the rest.
//!
//! The key protects the rest of the repository only where the agent can't
//! reach this account's own login: in a container, or on another machine.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use oak_core::{MetadataKey, OakError, Result};
use serde::Serialize;
use serde_json::json;

use super::api_call::{seg, str_of, Api};
use crate::output;

#[derive(Serialize)]
struct StartOnlyJson {
    /// The checkout the task runs in. First, as in `oak start`'s receipt.
    worktree: String,
    schema_version: u32,
    kind: &'static str,
    branch: String,
    description: String,
    pushed: bool,
    pushed_head: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_url: Option<String>,
    /// The folders the checkout and the key reach.
    only: Vec<String>,
    key: TaskKeyJson,
    recommended_next_commands: Vec<String>,
}

#[derive(Serialize)]
struct TaskKeyJson {
    id: i64,
    /// The key itself, shown only here. The checkout already has it.
    secret: String,
    /// Clones the same checkout somewhere else, with `OAK_API_KEY` set to
    /// `secret`.
    clone_command: String,
}

/// The folders named by `--only`, each once, with `/` separators.
fn folders(only: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for path in only.iter().flat_map(|value| value.split(',')) {
        let path = path.trim().replace('\\', "/");
        let path = path.trim_start_matches("./").trim_matches('/').to_string();
        if path.is_empty() || path == "." {
            return Err(OakError::InvalidArgument(
                "--only names folders of the repository, not all of it".to_string(),
            ));
        }
        if !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

/// The arguments of the clone that makes the checkout, after `oak`.
fn clone_args(remote: &str, repo: &str, branch: &str, only: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["clone", repo, "--server", remote, "--branch", branch]
        .map(str::to_string)
        .to_vec();
    args.push("--shallow".to_string());
    for path in only {
        args.extend(["--path".to_string(), path.clone()]);
    }
    args
}

pub async fn run(
    path: &Path,
    summary: &str,
    name: Option<&str>,
    dir: Option<PathBuf>,
    only: &[String],
    json: bool,
) -> Result<()> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(OakError::InvalidArgument(
            "oak start needs a task summary, e.g. `oak start \"fix the login redirect\"`"
                .to_string(),
        ));
    }
    if json {
        output::route_narration_to_stderr();
    }
    let only = folders(only)?;

    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    if repo.get_metadata(MetadataKey::RemoteUrl)?.is_none() {
        return Err(OakError::InvalidArgument(
            "--only needs a repository that is on a server: the server holds the key to its \
             folders. Run `oak push` first"
                .to_string(),
        ));
    }
    let (owner, repo_name) = super::read_repo_identity(repo.as_ref())?;
    let slug = format!("{owner}/{repo_name}");
    let remote = super::push::resolve_push_remote(path, None)?.url;
    let remote = remote.trim_end_matches('/').to_string();

    let branch = match name {
        Some(name) => {
            super::branch::validate_branch_name(name)?;
            if repo.get_branch(name)?.is_some()
                || super::start::remote_branch_exists(repo.as_ref(), name).await
            {
                return Err(OakError::BranchAlreadyExists(name.to_string()));
            }
            name.to_string()
        }
        None => {
            let wanted = super::start::slugify(summary);
            let base = if wanted.is_empty() || wanted == oak_core::DEFAULT_BRANCH {
                super::init::default_local_branch_name()
            } else {
                super::branch::validate_branch_name(&wanted)?;
                wanted
            };
            super::start::dedupe(repo.as_ref(), &ctx.work_tree, &base).await?
        }
    };
    let dest = match dir {
        Some(dir) if dir.is_absolute() => dir,
        Some(dir) => path.join(dir),
        None => {
            super::worktree::default_dir(&super::worktree::home_checkout(&ctx.work_tree), &branch)
        }
    };
    // Before anything is made on the server.
    if dest.exists() && std::fs::read_dir(&dest).map_or(true, |mut files| files.next().is_some()) {
        return Err(OakError::InvalidArgument(format!(
            "{} already exists; pick another folder with --dir",
            dest.display()
        )));
    }

    // This account's own request, whatever part of the repository the
    // checkout it is made from holds.
    crate::http::set_active_view(None);
    let token = super::credentials::effective_token_for_repository(&remote, repo.as_ref());
    drop(repo);
    let head = super::push::fetch_remote_branch_head(
        &crate::http::api_client(),
        &remote,
        &slug,
        oak_core::DEFAULT_BRANCH,
        token.as_deref(),
    )
    .await?
    .ok_or_else(|| {
        OakError::InvalidArgument("main has no commits yet, so it has no folders".to_string())
    })?;
    let api = Api::with_token(&remote, token);
    let repo_path = format!("{}/{}", seg(&owner), seg(&repo_name));
    api.send(
        api.request(reqwest::Method::POST, &format!("{repo_path}/branches"))
            .json(&json!({
                "name": branch,
                "description": summary,
                "parent_branch": oak_core::DEFAULT_BRANCH,
                "initial_head": head.to_string(),
            })),
        "making the branch",
    )
    .await?;

    let made = async {
        let key = api
            .send(
                api.request(reqwest::Method::POST, "api-keys").json(&json!({
                    "name": branch.chars().take(80).collect::<String>(),
                    "scope": "full",
                    "repo": slug,
                    "branch": branch,
                    "paths": only,
                })),
                "making the task's key",
            )
            .await?;
        // A server that doesn't know these keys ignores the fields and makes
        // one that reaches the whole repository.
        if key["branch"] != json!(branch) || !key["paths"].is_array() {
            if let Some(id) = key["id"].as_i64() {
                api.send(
                    api.request(reqwest::Method::DELETE, &format!("api-keys/{id}")),
                    "revoking the key",
                )
                .await?;
            }
            return Err(OakError::Server(
                "this server can't make a key for one task yet".to_string(),
            ));
        }
        clone_with_key(&remote, &slug, &branch, &only, &dest, str_of(&key, "key"))?;
        Ok(key)
    }
    .await;
    let key = match made {
        Ok(key) => key,
        Err(error) => {
            // Closing the branch also ends a key made for it.
            let closed = api
                .send(
                    api.request(
                        reqwest::Method::POST,
                        &format!("{repo_path}/branches/{}/close", seg(&branch)),
                    ),
                    "closing the branch",
                )
                .await;
            if let Err(close_error) = closed {
                output::warning(&format!(
                    "branch '{branch}' is still open on the server, and so is any key made for \
                     it: {close_error}"
                ));
            }
            return Err(error);
        }
    };

    let secret = str_of(&key, "key").to_string();
    let worktree = dest.display().to_string();
    let clone_command = std::iter::once("oak".to_string())
        .chain(
            clone_args(&remote, &slug, &branch, &only)
                .iter()
                .map(|arg| output::shell_quote(arg).to_string()),
        )
        .collect::<Vec<_>>()
        .join(" ");
    let receipt = StartOnlyJson {
        worktree: worktree.clone(),
        schema_version: 1,
        kind: "start",
        branch: branch.clone(),
        description: summary.to_string(),
        pushed: true,
        pushed_head: head.to_string(),
        branch_url: Some(super::branch_web_url(&remote, &slug, &branch)),
        only: only.clone(),
        key: TaskKeyJson {
            id: key["id"].as_i64().unwrap_or_default(),
            secret: secret.clone(),
            clone_command: clone_command.clone(),
        },
        recommended_next_commands: vec![
            format!("cd {}", output::shell_quote(&worktree)),
            "oak status --json --compact".to_string(),
        ],
    };
    if json {
        return output::print_json(&receipt);
    }
    output::success(&format!("Started task on branch '{branch}': {summary}"));
    output::item(&format!("In a new checkout: {worktree}"));
    output::item(&format!("It holds only {}", only.join(", ")));
    output::item(
        "Its key reads and writes only that, pushes only this branch, and ends when the branch is \
         merged or closed",
    );
    output::item("To work on it in a container or on another machine:");
    output::item(&format!("  OAK_API_KEY={secret} {clone_command}"));
    output::item(&format!("Next: cd {}", output::shell_quote(&worktree)));
    Ok(())
}

/// Clone the branch as whoever holds the key would: in a process of its own,
/// which has the key as its credential and keeps it in the checkout.
fn clone_with_key(
    remote: &str,
    repo: &str,
    branch: &str,
    only: &[String],
    dest: &Path,
    key: &str,
) -> Result<()> {
    let output = Command::new(std::env::current_exe()?)
        .args(clone_args(remote, repo, branch, only))
        .arg("--json")
        .arg("--")
        .arg(dest)
        .env("OAK_API_KEY", key)
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let why = answer["error"]["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).trim().to_string());
    Err(OakError::Server(format!(
        "making the checkout with the task's key: {why}"
    )))
}

#[cfg(test)]
mod tests {
    use super::{clone_args, folders};

    #[test]
    fn only_names_folders_and_never_the_whole_repository() {
        let named =
            |values: &[&str]| folders(&values.iter().map(|v| v.to_string()).collect::<Vec<_>>());
        assert_eq!(
            named(&["./apps/web/", "docs,apps/web", "a\\b"]).unwrap(),
            ["apps/web", "docs", "a/b"]
        );
        for whole in [".", "/", "", "./", "apps,"] {
            assert!(named(&[whole]).is_err(), "{whole:?}");
        }
    }

    #[test]
    fn the_clone_names_the_branch_and_every_folder() {
        let args = clone_args(
            "https://oak.space",
            "acme/web",
            "fix",
            &["apps/web".to_string(), "docs".to_string()],
        );
        assert_eq!(
            args.join(" "),
            "clone acme/web --server https://oak.space --branch fix --shallow --path apps/web \
             --path docs"
        );
    }
}
