//! `oak mark log`: a mark's logs. A mark log is what was done with a mark at
//! one commit (its follower checked it, deployed it, or someone says
//! something about it), as free text whose first line is the headline. One
//! per mark and commit; the next one there replaces it.
//!
//! `oak mark follow` writes its "checking", "passed", "deploying", "live" and
//! "failed" logs through the same code.

use std::path::Path;
use std::time::Duration;

use oak_core::{OakError, Result};
use serde_json::{json, Value};

use super::access::RepoTarget;
use super::mark::send;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// What writing a mark log sends.
#[derive(Debug, Default, Clone)]
pub struct LogArgs {
    /// `main`, a full hash or a unique prefix; empty for the mark's commit.
    pub commit: String,
    pub mark: String,
    /// Free text; its first line is the headline.
    pub body: String,
    pub url: Option<String>,
    pub move_id: Option<i64>,
    /// A follower's run as data (`oak mark follow`): its kind, state and
    /// steps. See `mark_live`.
    pub progress: Option<Value>,
}

fn short(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

// Logs are written through the commit's address, with the mark as `name`:
// every server that has marks takes them there, so a follower keeps working
// against an older server.
fn write_url(target: &RepoTarget, commit: &str) -> String {
    target.url(&format!("commits/{}/reports", urlencoding::encode(commit)))
}

fn mark_url(target: &RepoTarget, mark: &str) -> String {
    target.url(&format!("marks/{}", urlencoding::encode(mark)))
}

/// The log's text from `--body` or `--body-file` (`-` reads stdin).
pub fn read_body(body: Option<String>, body_file: Option<&Path>) -> Result<String> {
    Ok(match (body, body_file) {
        (Some(b), _) => b,
        (None, Some(p)) if p.as_os_str() == "-" => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            s
        }
        (None, Some(p)) => String::from_utf8_lossy(&std::fs::read(p)?).into_owned(),
        (None, None) => String::new(),
    })
}

/// Write a mark log; the server's answer (the log as stored).
pub async fn post_log(target: &RepoTarget, args: &LogArgs) -> Result<Value> {
    post_log_with_timeout(target, args, REQUEST_TIMEOUT).await
}

/// [`post_log`], giving up after `timeout`. `args.commit` must be set.
pub async fn post_log_with_timeout(
    target: &RepoTarget,
    args: &LogArgs,
    timeout: Duration,
) -> Result<Value> {
    let mut body = json!({ "name": args.mark, "body": args.body });
    if let Some(u) = &args.url {
        body["url"] = json!(u);
    }
    if let Some(m) = args.move_id {
        body["move_id"] = json!(m);
    }
    if let Some(p) = &args.progress {
        body["progress"] = p.clone();
    }
    send(
        target,
        target
            .request(
                reqwest::Method::POST,
                write_url(target, &args.commit),
                timeout,
            )
            .json(&body),
    )
    .await
}

/// The commit the mark points at.
async fn mark_commit(target: &RepoTarget, mark: &str) -> Result<String> {
    let value = send(
        target,
        target.request(
            reqwest::Method::GET,
            mark_url(target, mark),
            REQUEST_TIMEOUT,
        ),
    )
    .await?;
    value["mark"]["commit"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .ok_or_else(|| OakError::Server(format!("{mark} points at a commit you can't see")))
}

/// `oak mark log MARK [COMMIT] --body TEXT`: write the mark's log at COMMIT
/// (the mark's commit by default).
pub async fn write(target: RepoTarget, mut args: LogArgs, json: bool) -> Result<()> {
    if args.commit.trim().is_empty() {
        args.commit = mark_commit(&target, &args.mark).await?;
    }
    let value = post_log(&target, &args).await?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "log": value,
            "recommended_next_commands": vec![format!(
                "oak mark log {} --repo {} --json",
                output::shell_quote(&args.mark),
                output::shell_quote(&target.slug())
            )],
        }));
    }
    output::success(&format!(
        "Logged on {} at {}: {}",
        args.mark,
        short(value["commit"].as_str().unwrap_or(&args.commit)),
        value["headline"].as_str().unwrap_or("")
    ));
    Ok(())
}

/// The mark's logs: newest first, or the one at `commit`.
async fn fetch(
    target: &RepoTarget,
    mark: &str,
    commit: Option<&str>,
    limit: u32,
) -> Result<Vec<Value>> {
    let query = match commit {
        Some(c) => format!("commit={}", urlencoding::encode(c)),
        None => format!("limit={}", limit.clamp(1, 200)),
    };
    let url = format!("{}/logs?{query}", mark_url(target, mark));
    let value = send(
        target,
        target.request(reqwest::Method::GET, url, REQUEST_TIMEOUT),
    )
    .await?;
    Ok(value["logs"].as_array().cloned().unwrap_or_default())
}

/// `oak mark log MARK COMMIT`: the mark's log at COMMIT, in full.
pub async fn show(target: RepoTarget, mark: &str, commit: &str, json: bool) -> Result<()> {
    let logs = fetch(&target, mark, Some(commit), 1).await?;
    let entry = logs.first();
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "mark": mark,
            "log": entry,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    let Some(entry) = entry else {
        output::print_line(&format!("{mark} has no log at {}.", short(commit)));
        return Ok(());
    };
    output::print_line(&format!(
        "{} at {}, by {} at {}",
        mark,
        short(entry["commit"].as_str().unwrap_or(commit)),
        entry["author"].as_str().unwrap_or(""),
        entry["updated_at"].as_str().unwrap_or("")
    ));
    if let Some(u) = entry["url"].as_str() {
        output::print_line(u);
    }
    output::print_line("");
    output::print_line(entry["body"].as_str().unwrap_or("").trim_end());
    Ok(())
}

/// `oak mark log MARK`: the mark's logs, newest first.
pub async fn list(target: RepoTarget, mark: &str, limit: u32, json: bool) -> Result<()> {
    let logs = fetch(&target, mark, None, limit).await?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "mark": mark,
            "logs": logs,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    if logs.is_empty() {
        output::print_line(&format!("{mark} has no logs yet."));
        return Ok(());
    }
    for entry in &logs {
        output::print_line(&format!(
            "{}  {}  ({}, {})",
            short(entry["commit"].as_str().unwrap_or("")),
            entry["headline"].as_str().unwrap_or(""),
            entry["author"].as_str().unwrap_or(""),
            entry["updated_at"].as_str().unwrap_or("")
        ));
    }
    Ok(())
}
