//! `oak mark log`: what happened to a mark, newest first (its moves, checks,
//! deploys, pauses and notes), as the server puts it together; and what was
//! written at one commit, in full. `oak mark note` adds a note.
//!
//! `oak mark follow` writes its "checking", "passed", "deploying", "live" and
//! "failed" entries through the same code. Each is free text whose first line
//! is the headline. A run's entry changes while it runs and is kept after.

use std::path::Path;
use std::time::Duration;

use oak_core::{OakError, Result};
use serde_json::{json, Value};

use super::access::RepoTarget;
use super::mark::{send, short};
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
    /// Something said about the mark (`oak mark note`), whatever its words.
    pub note: bool,
}

/// A server time in this machine's timezone, to the minute.
pub fn local_time(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| at.to_string())
}

fn mark_url(target: &RepoTarget, mark: &str) -> String {
    target.url(&format!("marks/{}", oak_core::urlencoding::encode(mark)))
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
    let mut body = json!({ "commit": args.commit, "body": args.body });
    if let Some(u) = &args.url {
        body["url"] = json!(u);
    }
    if let Some(m) = args.move_id {
        body["move_id"] = json!(m);
    }
    if let Some(p) = &args.progress {
        body["progress"] = p.clone();
    }
    if args.note {
        body["kind"] = json!("note");
    }
    send(
        target,
        target
            .request(
                reqwest::Method::POST,
                format!("{}/logs", mark_url(target, &args.mark)),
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

/// `oak mark note MARK TEXT` and `oak mark log MARK [COMMIT] --body TEXT`:
/// write to the mark's log about COMMIT (the mark's commit by default).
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
        "{} {} at {}: {}",
        if args.note { "Noted on" } else { "Logged on" },
        args.mark,
        short(value["commit"].as_str().unwrap_or(&args.commit)),
        value["headline"].as_str().unwrap_or("")
    ));
    Ok(())
}

/// `GET marks/:mark/{tail}`.
async fn get(target: &RepoTarget, mark: &str, tail: &str) -> Result<Value> {
    send(
        target,
        target.request(
            reqwest::Method::GET,
            format!("{}/{tail}", mark_url(target, mark)),
            REQUEST_TIMEOUT,
        ),
    )
    .await
}

fn items(value: &Value, key: &str) -> Vec<Value> {
    value[key].as_array().cloned().unwrap_or_default()
}

/// `oak mark log MARK COMMIT`: what was written at COMMIT, in full.
pub async fn show(target: RepoTarget, mark: &str, commit: &str, json: bool) -> Result<()> {
    let query = format!("logs?commit={}", oak_core::urlencoding::encode(commit));
    let logs = items(&get(&target, mark, &query).await?, "logs");
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "mark": mark,
            "log": logs.first(),
            "logs": logs,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    if logs.is_empty() {
        output::print_line(&format!(
            "Nothing was written about {mark} at {}.",
            short(commit)
        ));
        return Ok(());
    }
    for (i, entry) in logs.iter().enumerate() {
        if i > 0 {
            output::print_line("");
        }
        output::print_line(&format!(
            "{} at {}, by {}, {}",
            mark,
            short(entry["commit"].as_str().unwrap_or(commit)),
            entry["author"].as_str().unwrap_or(""),
            local_time(entry["updated_at"].as_str().unwrap_or(""))
        ));
        if let Some(u) = entry["url"].as_str() {
            output::print_line(u);
        }
        output::print_line("");
        output::print_line(entry["body"].as_str().unwrap_or("").trim_end());
    }
    Ok(())
}

/// One line of `oak mark log MARK`.
fn history_line(row: &Value) -> String {
    let word = |key: &str| row[key].as_str().unwrap_or("").to_string();
    let status = word("status").replace('_', " ");
    let mut said = vec![word("text")];
    if let Some(n) = row["commits"].as_u64().filter(|n| *n > 0) {
        said.push(format!("{n} commit{}", if n == 1 { "" } else { "s" }));
    }
    said.push(word("by"));
    said.retain(|part| !part.is_empty());
    let commit = word("commit");
    format!(
        "{}  {status:<12}  {:<8}  {}",
        local_time(&word("at")),
        &commit[..commit.len().min(8)],
        said.join("  ")
    )
    .trim_end()
    .to_string()
}

/// `oak mark log MARK`: everything that happened to it, newest first.
pub async fn list(target: RepoTarget, mark: &str, limit: u32, json: bool) -> Result<()> {
    let limit = limit.clamp(1, 200);
    let history = get(&target, mark, &format!("history?limit={limit}")).await;
    if json || history.is_err() {
        // `logs` is what this printed before servers had `history`, and all
        // an older server has. A mark that isn't there fails here too.
        let logs = items(
            &get(&target, mark, &format!("logs?limit={limit}")).await?,
            "logs",
        );
        if json {
            let mut doc = json!({
                "schema_version": SCHEMA_VERSION,
                "repo": target.slug(),
                "mark": mark,
                "logs": logs,
                "recommended_next_commands": Vec::<String>::new(),
            });
            if let Ok(history) = &history {
                doc["history"] = history["history"].clone();
                doc["next_before"] = history["next_before"].clone();
            }
            return output::print_json(&doc);
        }
        for entry in &logs {
            output::print_line(&format!(
                "{}  {:<8}  {}  {}",
                local_time(entry["updated_at"].as_str().unwrap_or("")),
                entry["commit"]
                    .as_str()
                    .unwrap_or("")
                    .get(..8)
                    .unwrap_or(""),
                entry["headline"].as_str().unwrap_or(""),
                entry["author"].as_str().unwrap_or(""),
            ));
        }
        return Ok(());
    }
    for row in items(&history?, "history") {
        output::print_line(&history_line(&row));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_line_says_when_what_and_who() {
        let line = history_line(&json!({
            "at": "2026-12-24T21:16:00Z", "status": "check_failed",
            "commit": "3f2a8b1c9d00", "text": "2 tests failed", "commits": 1, "by": "web-deploy",
        }));
        assert!(
            line.ends_with("  check failed  3f2a8b1c  2 tests failed  1 commit  web-deploy"),
            "{line}"
        );
        let paused = history_line(&json!({ "at": "x", "status": "resumed", "by": "zach" }));
        assert_eq!(paused, "x  resumed                 zach");
    }
}
