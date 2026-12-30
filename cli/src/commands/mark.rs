//! `oak mark`: named pointers to a commit on `main`, one per thing you
//! deploy or release (`server-prod`, `cli`), that target machines follow
//! (`oak mark follow`).
//!
//! Marks live on the server (`/api/:owner/:name/marks`). A mark moves
//! forward along `main`'s first-parent history; moving it back is a
//! rollback, which whoever may move the mark can do.
//! `oak mark follow` runs its `--run` script for each move with
//! `OAK_COMMIT`, `OAK_MOVE_ID` and the rest. What was done with the mark at a
//! commit (checked it, deployed it) is the mark's log there
//! (`oak mark log`).
//!
//! A mark can name folders (`--path`). A follower with `--check` hears when
//! `main`'s head changes what is under them (a change event): it checks the
//! head out and runs the check. When the check passes it moves the mark
//! there and runs `--run` for that move, as for any move; a failing check is
//! reported and the mark stays where it was.
//! When the deploy of a move the follower made itself fails, it rolls the
//! mark back to where it was (which pauses it) or, if it may not, pauses it,
//! so the mark always points at the last commit that passed and went out.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::access::RepoTarget;
use super::api_call::follow_pages;
use super::mark_live::{LineSplitter, Live, Reporter, RunTimes};
use super::mark_log::{post_log, LogArgs};
use crate::http::bounded_body;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// The most of a script's output a mark log carries, from its end.
const LOG_TAIL_BYTES: usize = 64 * 1024;

/// The variables a follower's script may get from the server, besides the
/// ones `oak` sets itself: `OAK_REPO_ID`, the repo's numeric id. Anything
/// else a server sends is ignored.
pub const FOLLOW_ENV_NAMES: [&str; 1] = ["OAK_REPO_ID"];

/// Names `oak mark follow` sets itself.
const OWN_FOLLOW_ENV_NAMES: [&str; 10] = [
    "OAK_COMMIT",
    "OAK_MARK",
    "OAK_MOVE_ID",
    "OAK_MOVE_KIND",
    "OAK_LINE",
    "OAK_REPO",
    "OAK_REMOTE",
    "OAK_EVENT",
    "OAK_INPUTS",
    "OAK_MARK_PATHS",
];

/// One mark, as the server describes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkWire {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_group: Option<String>,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_out: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_move_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub followers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub commit_hidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub paused_note: String,
    #[serde(default)]
    pub can_move: bool,
    #[serde(default)]
    pub can_edit: bool,
}

/// One move.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveWire {
    pub id: i64,
    pub mark: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub to: String,
    pub mover: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub created_at: String,
    /// The mark's log at the move.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<Value>,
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
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
    match message {
        // A bare "Not found" doesn't say where.
        Some(message)
            if status == reqwest::StatusCode::NOT_FOUND
                && message.eq_ignore_ascii_case("not found") =>
        {
            OakError::Refused(format!("not found on {}", target.slug()))
        }
        Some(message) if status.is_client_error() => OakError::Refused(message),
        Some(message) => OakError::Server(message),
        None if status == reqwest::StatusCode::NOT_FOUND => {
            OakError::Server(format!("not found on {} (HTTP 404)", target.slug()))
        }
        None => OakError::Server(format!("HTTP {status}")),
    }
}

pub(crate) async fn send(target: &RepoTarget, req: reqwest::RequestBuilder) -> Result<Value> {
    let response = req
        .send()
        .await
        .map_err(|e| OakError::Http(format!("marks on {}: {e}", target.slug())))?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if !status.is_success() {
        return Err(error_for(target, status, &body));
    }
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&body)
        .map_err(|e| OakError::Server(format!("unreadable marks response: {e}")))
}

/// A move a follower asked for: it happened, or the mark had been moved or
/// paused since, and why.
enum FollowerMove {
    Moved(Value),
    Overtaken(String),
}

/// `move` or `rollback` (`tail`) for a follower, refused when the mark isn't
/// where the follower last saw it.
async fn follower_move(
    target: &RepoTarget,
    mark: &str,
    tail: &str,
    body: &Value,
) -> Result<FollowerMove> {
    let response = target
        .request(
            reqwest::Method::POST,
            target.url(&mark_path(mark, tail)),
            REQUEST_TIMEOUT,
        )
        .json(body)
        .send()
        .await
        .map_err(|e| OakError::Http(format!("marks on {}: {e}", target.slug())))?;
    let status = response.status();
    let bytes = bounded_body(response).await?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(FollowerMove::Moved(value));
    }
    match value["code"].as_str() {
        Some("mark_moved" | "mark_paused") => Ok(FollowerMove::Overtaken(
            value["error"]
                .as_str()
                .unwrap_or("the mark moved")
                .to_string(),
        )),
        _ => Err(error_for(target, status, &bytes)),
    }
}

fn mark_path(mark: &str, tail: &str) -> String {
    let base = format!("marks/{}", oak_core::urlencoding::encode(mark));
    if tail.is_empty() {
        base
    } else {
        format!("{base}/{tail}")
    }
}

pub(super) fn short(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

fn short8(hash: &str) -> &str {
    &hash[..hash.len().min(8)]
}

fn behind_text(m: &MarkWire) -> String {
    let words = |text: String| match m.paused {
        true => format!("{text}, paused"),
        false => text,
    };
    // Only the commits that touch its paths, which is what it's waiting for.
    match (m.not_out, m.behind) {
        (Some(_), Some(0)) => return words("at main".to_string()),
        (Some(0), _) => return words("up to date".to_string()),
        (Some(n), _) => return words(format!("{n} behind")),
        (None, _) => {}
    }
    let mut text = match m.behind {
        Some(0) => "at main".to_string(),
        Some(n) => format!("{n} behind"),
        None => "far behind".to_string(),
    };
    // For a mark with paths, what matters is whether they changed.
    match m.changed {
        Some(false) if m.behind != Some(0) => text.push_str(", its paths unchanged"),
        Some(true) => text.push_str(", its paths changed"),
        _ => {}
    }
    words(text)
}

fn parse<T: for<'de> Deserialize<'de>>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|e| OakError::Server(format!("unreadable {what} from the server: {e}")))
}

/// `oak mark list`; with `changed`, only marks whose paths hold something
/// different at main's head than at the mark's commit.
pub async fn list(target: RepoTarget, changed: bool, json: bool) -> Result<()> {
    let value = follow_pages(Some("marks"), |query| {
        let url = format!("{}?{query}", target.url("marks"));
        let page = target.request(reqwest::Method::GET, url, REQUEST_TIMEOUT);
        let target = &target;
        async move { Ok((send(target, page).await?, None)) }
    })
    .await?;
    let mut marks: Vec<MarkWire> = parse(value["marks"].clone(), "marks")?;
    if changed {
        marks.retain(|m| m.changed == Some(true));
    }
    let slug = target.slug();
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": slug,
            "marks": marks,
            "recommended_next_commands": marks.first().map(|m| vec![format!(
                "oak mark log {} --repo {} --json",
                output::shell_quote(&m.name),
                output::shell_quote(&slug)
            )]).unwrap_or_default(),
        }));
    }
    if marks.is_empty() {
        if changed {
            output::print_line(&format!(
                "No mark of {slug} has changed paths at main's head."
            ));
        } else {
            output::print_line(&format!("{slug} has no marks yet."));
        }
        return Ok(());
    }
    for m in &marks {
        let owner = match (&m.owner_group, m.owner.as_str()) {
            (Some(g), _) => format!("@group/{g}"),
            (None, "group") if target.signed_out() => "a group".to_string(),
            (None, "group") => "admins only".to_string(),
            _ => "writers".to_string(),
        };
        output::print_line(&format!(
            "{:<24} {}  {}  {owner}",
            m.name,
            short(&m.commit),
            behind_text(m)
        ));
    }
    Ok(())
}

/// `oak mark show MARK`.
pub async fn show(target: RepoTarget, mark: &str, json: bool) -> Result<()> {
    let value = send(
        &target,
        target.request(
            reqwest::Method::GET,
            target.url(&mark_path(mark, "")),
            REQUEST_TIMEOUT,
        ),
    )
    .await?;
    if json {
        let mut doc = value.clone();
        doc["schema_version"] = json!(SCHEMA_VERSION);
        doc["repo"] = json!(target.slug());
        return output::print_json(&doc);
    }
    let m: MarkWire = parse(value["mark"].clone(), "mark")?;
    output::print_line(&format!("{}  {}  {}", m.name, m.commit, behind_text(&m)));
    if !m.description.is_empty() {
        output::print_line(&m.description);
    }
    output::print_line(&format!(
        "Moved (forward or back) by: {}",
        match &m.owner_group {
            Some(g) => format!("@group/{g} (and repo admins)"),
            None if m.owner == "group" && target.signed_out() => {
                "a group (sign in to see it)".to_string()
            }
            None if m.owner == "group" => "repo admins (its group was deleted)".to_string(),
            None => "anyone who can write the repo".to_string(),
        }
    ));
    if !m.followers.is_empty() {
        output::print_line(&format!("Followers: {}", m.followers.join(", ")));
    }
    if !m.paths.is_empty() {
        output::print_line(&format!("Paths: {}", m.paths.join(", ")));
    }
    if m.paused {
        output::print_line(&format!(
            "Paused: no change events{}",
            if m.paused_note.is_empty() {
                String::new()
            } else {
                format!(" ({})", m.paused_note)
            }
        ));
    }
    if let Ok(now) = serde_json::from_value::<super::mark_live::NowWire>(value["now"].clone()) {
        match (&now.run, &now.waiting) {
            (Some(run), _) if run.running() => {
                output::print_line(&format!("Now: {}", run.headline))
            }
            (_, Some(w)) => output::print_line(&format!("Now: {}", w.text)),
            (Some(run), None) if !run.headline.is_empty() => {
                output::print_line(&format!("Last run: {}", run.headline))
            }
            _ => {}
        }
    }
    if let Ok(mv) = serde_json::from_value::<MoveWire>(value["current_move"].clone()) {
        output::print_line(&format!(
            "{} by {}, {}{}",
            match mv.kind.as_str() {
                "create" => "Created",
                "rollback" => "Moved back",
                _ => "Moved",
            },
            mv.mover,
            super::mark_log::local_time(&mv.created_at),
            if mv.note.is_empty() {
                String::new()
            } else {
                format!(" ({})", mv.note)
            }
        ));
    }
    Ok(())
}

/// What `oak mark create` sends.
#[derive(Debug, Default)]
pub struct CreateArgs {
    pub name: String,
    pub commit: Option<String>,
    pub owner_group: Option<String>,
    pub description: Option<String>,
    pub followers: Vec<String>,
    pub paths: Vec<String>,
}

/// `oak mark create NAME`.
pub async fn create(target: RepoTarget, args: CreateArgs, json: bool) -> Result<()> {
    let mut body = json!({ "name": args.name });
    if let Some(c) = &args.commit {
        body["commit"] = json!(c);
    }
    if let Some(g) = &args.owner_group {
        body["owner_group"] = json!(g);
    }
    if let Some(d) = &args.description {
        body["description"] = json!(d);
    }
    if !args.followers.is_empty() {
        body["followers"] = json!(args.followers);
    }
    if !args.paths.is_empty() {
        body["paths"] = json!(args.paths);
    }
    let value = send(
        &target,
        target
            .request(reqwest::Method::POST, target.url("marks"), REQUEST_TIMEOUT)
            .json(&body),
    )
    .await?;
    report_move(&target, value, "create", json)
}

fn report_move(target: &RepoTarget, value: Value, action: &str, json: bool) -> Result<()> {
    let m: MarkWire = parse(value["mark"].clone(), "mark")?;
    let mv: MoveWire = parse(value["move"].clone(), "move")?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": action,
            "mark": m,
            "move": mv,
            "recommended_next_commands": [format!(
                "oak mark log {} --repo {} --json",
                output::shell_quote(&m.name),
                output::shell_quote(&target.slug())
            )],
        }));
    }
    let verb = match mv.kind.as_str() {
        "create" => "Created",
        "rollback" => "Moved back",
        _ => "Moved",
    };
    let prep = if mv.kind == "create" { "at" } else { "to" };
    output::success(&format!(
        "{verb} {} {prep} {} ({})",
        m.name,
        short(&mv.to),
        behind_text(&m)
    ));
    Ok(())
}

/// `oak mark move MARK COMMIT` / `oak mark rollback MARK COMMIT`.
pub async fn move_to(
    target: RepoTarget,
    mark: &str,
    commit: &str,
    note: Option<&str>,
    rollback: bool,
    json: bool,
) -> Result<()> {
    let tail = if rollback { "rollback" } else { "move" };
    let mut body = json!({ "commit": commit });
    if let Some(n) = note {
        body["note"] = json!(n);
    }
    let value = send(
        &target,
        target
            .request(
                reqwest::Method::POST,
                target.url(&mark_path(mark, tail)),
                REQUEST_TIMEOUT,
            )
            .json(&body),
    )
    .await?;
    report_move(&target, value, tail, json)
}

/// `oak mark pause MARK` / `oak mark resume MARK`.
pub async fn set_paused(
    target: RepoTarget,
    mark: &str,
    paused: bool,
    note: Option<&str>,
    json: bool,
) -> Result<()> {
    let tail = if paused { "pause" } else { "resume" };
    let mut req = target.request(
        reqwest::Method::POST,
        target.url(&mark_path(mark, tail)),
        REQUEST_TIMEOUT,
    );
    if let Some(n) = note {
        req = req.json(&json!({ "note": n }));
    }
    let value = send(&target, req).await?;
    let m: MarkWire = parse(value, "mark")?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": tail,
            "mark": m,
            "recommended_next_commands": [format!(
                "oak mark show {} --repo {} --json",
                output::shell_quote(&m.name),
                output::shell_quote(&target.slug())
            )],
        }));
    }
    if paused {
        output::success(&format!(
            "Paused {}: its followers won't hear about changes until it's resumed",
            m.name
        ));
    } else {
        output::success(&format!("Resumed {} ({})", m.name, behind_text(&m)));
    }
    Ok(())
}

/// `oak mark paths MARK [PATH...]`: replace a mark's paths (repo admins);
/// with `clear`, make it a whole-repo mark again.
pub async fn set_paths(
    target: RepoTarget,
    mark: &str,
    paths: Vec<String>,
    json: bool,
) -> Result<()> {
    let value = send(
        &target,
        target
            .request(
                reqwest::Method::PATCH,
                target.url(&mark_path(mark, "")),
                REQUEST_TIMEOUT,
            )
            .json(&json!({ "paths": paths })),
    )
    .await?;
    let m: MarkWire = parse(value, "mark")?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "paths",
            "mark": m,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    if m.paths.is_empty() {
        output::success(&format!(
            "{} has no folders: its followers hear of its moves only",
            m.name
        ));
    } else {
        output::success(&format!("{} covers {}", m.name, m.paths.join(", ")));
    }
    Ok(())
}

/// What `oak mark set` changes; `None` leaves it.
#[derive(Default)]
pub struct MarkChanges {
    pub description: Option<String>,
    /// A group slug, or `""` for every writer of the repo.
    pub owner_group: Option<String>,
    pub followers: Option<Vec<String>>,
}

/// `oak mark set MARK`: change a mark's description, owner or followers
/// (repo admins).
pub async fn set(target: RepoTarget, mark: &str, changes: MarkChanges, json: bool) -> Result<()> {
    let mut body = serde_json::Map::new();
    if let Some(d) = changes.description {
        body.insert("description".into(), json!(d));
    }
    if let Some(o) = changes.owner_group {
        body.insert(
            "owner_group".into(),
            json!(o.trim().trim_start_matches("@group/")),
        );
    }
    if let Some(f) = changes.followers {
        let f: Vec<String> = f
            .iter()
            .flat_map(|x| x.split(','))
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(str::to_string)
            .collect();
        body.insert("followers".into(), json!(f));
    }
    if body.is_empty() {
        return Err(OakError::InvalidArgument(
            "nothing to change: pass --description, --owner-group, --writers, --follower or --no-followers"
                .to_string(),
        ));
    }
    let value = send(
        &target,
        target
            .request(
                reqwest::Method::PATCH,
                target.url(&mark_path(mark, "")),
                REQUEST_TIMEOUT,
            )
            .json(&Value::Object(body)),
    )
    .await?;
    let m: MarkWire = parse(value, "mark")?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "set",
            "mark": m,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    output::success(&format!(
        "Changed {}: moved by {}{}",
        m.name,
        m.owner_group
            .as_deref()
            .map(|g| format!("@group/{g}"))
            .unwrap_or_else(|| "every writer".to_string()),
        if m.followers.is_empty() {
            String::new()
        } else {
            format!(", followed by {}", m.followers.join(", "))
        }
    ));
    Ok(())
}

/// `oak mark delete MARK`.
pub async fn delete(target: RepoTarget, mark: &str, json: bool) -> Result<()> {
    send(
        &target,
        target.request(
            reqwest::Method::DELETE,
            target.url(&mark_path(mark, "")),
            REQUEST_TIMEOUT,
        ),
    )
    .await?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "delete",
            "mark": mark,
            "recommended_next_commands": [format!("oak mark list --repo {} --json", output::shell_quote(&target.slug()))],
        }));
    }
    output::success(&format!("Deleted {mark} and its moves"));
    Ok(())
}

/// `oak mark moves MARK`, kept for scripts; `oak mark log` shows more.
pub async fn moves(target: RepoTarget, mark: &str, limit: u32, json: bool) -> Result<()> {
    let url = format!(
        "{}?limit={}",
        target.url(&mark_path(mark, "moves")),
        limit.clamp(1, 200)
    );
    let value = send(
        &target,
        target.request(reqwest::Method::GET, url, REQUEST_TIMEOUT),
    )
    .await?;
    let moves: Vec<MoveWire> = parse(value["moves"].clone(), "moves")?;
    if json {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "mark": mark,
            "moves": moves,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    for mv in &moves {
        let from = mv
            .from
            .as_deref()
            .map(|f| format!("{} -> ", short(f)))
            .unwrap_or_default();
        let logs: Vec<String> = mv
            .logs
            .iter()
            .filter_map(|r| {
                // Older servers sent a state instead of a headline.
                let said = r
                    .get("headline")
                    .or_else(|| r.get("state"))
                    .and_then(Value::as_str)?;
                (!said.is_empty()).then(|| said.to_string())
            })
            .collect();
        output::print_line(&format!(
            "#{:<6} {:<8} {from}{}  {}  {}{}{}",
            mv.id,
            mv.kind,
            short(&mv.to),
            mv.mover,
            mv.created_at,
            if mv.note.is_empty() {
                String::new()
            } else {
                format!("  \"{}\"", mv.note)
            },
            if logs.is_empty() {
                String::new()
            } else {
                format!("  [{}]", logs.join(", "))
            }
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Following
// ---------------------------------------------------------------------------

/// What `oak mark follow` was asked to do.
#[derive(Debug, Clone)]
pub struct FollowArgs {
    /// One mark, or empty with `pattern`.
    pub mark: String,
    /// Follow every mark whose name matches.
    pub pattern: Option<String>,
    /// With `pattern`, how many scripts run at once.
    pub jobs: usize,
    /// The deploy script, relative to the work dir or absolute, then its
    /// arguments; empty for a follower that only checks and moves.
    pub run: Vec<String>,
    /// The check script for change events (build and test). Without one the
    /// follower acts only on moves.
    pub check: Option<String>,
    pub dir: Option<PathBuf>,
    pub state_file: Option<PathBuf>,
    pub once: bool,
    pub checkout: bool,
    /// Seconds each request waits (tests shorten it).
    pub wait_seconds: u64,
}

impl FollowArgs {
    /// Runs a deploy for moves (`--run`).
    fn moves(&self) -> bool {
        !self.run.is_empty()
    }
    /// Checks changes under the mark's paths (`--check`).
    fn changes(&self) -> bool {
        self.check.is_some()
    }
}

/// The follower's memory: the last move it handled, and the one it is
/// running (so a restart can say that one was interrupted).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FollowState {
    pub mark: String,
    #[serde(default)]
    pub last_move_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_move_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_commit: Option<String>,
    /// The last commit a change was handled for (built and moved to, or
    /// reported failing). The server compares main's head with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change_commit: Option<String>,
    /// The change being handled, so a restart can say it was interrupted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_change: Option<String>,
    /// The times of the last run of each kind (`check`, `deploy`) that
    /// passed: the estimates progress reports give for the next one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub estimates: BTreeMap<String, RunTimes>,
}

impl FollowState {
    pub fn load(path: &Path, mark: &str) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let state: FollowState = serde_json::from_slice(&bytes).map_err(|e| {
                    OakError::InvalidArgument(format!(
                        "{} isn't a follower state file ({e}); move it away to start over",
                        path.display()
                    ))
                })?;
                if state.mark != mark {
                    return Err(OakError::InvalidArgument(format!(
                        "{} belongs to mark {}, not {mark}",
                        path.display(),
                        state.mark
                    )));
                }
                Ok(state)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FollowState {
                mark: mark.to_string(),
                ..FollowState::default()
            }),
            Err(e) => Err(OakError::Io(e)),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// An exclusive lock on the state file, held while following, so two
/// followers never run moves of the same mark at once.
struct FollowLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

impl FollowLock {
    fn acquire(path: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: flock on a descriptor this struct owns.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return Err(OakError::InvalidArgument(format!(
                    "another `oak mark follow` holds {}; one follower per state file",
                    path.display()
                )));
            }
        }
        Ok(FollowLock { file })
    }
}

/// The follower's answer from the server.
#[derive(Debug, Clone, Deserialize)]
pub struct FollowWire {
    pub mark: String,
    #[serde(rename = "move", default)]
    pub mv: Option<MoveWire>,
    /// The mark's newest move when the server answered.
    #[serde(default)]
    pub current_move_id: Option<i64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub line: Option<String>,
    /// A change under the mark's paths (never with a move).
    #[serde(default)]
    pub change: Option<ChangeWire>,
}

/// `main`'s head changed what is under a mark's paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeWire {
    pub commit: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub inputs: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// The environment a follower's script runs with: `OAK_COMMIT`,
/// `OAK_MARK`, `OAK_MOVE_ID`, `OAK_MOVE_KIND`, `OAK_LINE`, `OAK_REPO`,
/// `OAK_REMOTE`, and `OAK_REPO_ID` when the server sent it.
pub fn follow_env(
    target: &RepoTarget,
    wire: &FollowWire,
    mv: &MoveWire,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = wire
        .env
        .iter()
        .filter(|(k, v)| FOLLOW_ENV_NAMES.contains(&k.as_str()) && !v.contains('\0'))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.insert("OAK_COMMIT".into(), mv.to.clone());
    env.insert("OAK_MARK".into(), wire.mark.clone());
    env.insert("OAK_MOVE_ID".into(), mv.id.to_string());
    env.insert("OAK_MOVE_KIND".into(), mv.kind.clone());
    env.insert(
        "OAK_LINE".into(),
        wire.line.clone().unwrap_or_else(|| "main".to_string()),
    );
    env.insert("OAK_REPO".into(), target.slug());
    env.insert("OAK_REMOTE".into(), target.remote.clone());
    env.insert("OAK_EVENT".into(), "move".into());
    env
}

/// The environment for a change event: `OAK_COMMIT` (main's head),
/// `OAK_EVENT=change`, `OAK_INPUTS`, `OAK_MARK_PATHS` (one per line),
/// `OAK_MARK`, `OAK_LINE`, `OAK_REPO`, `OAK_REMOTE` and `OAK_REPO_ID` when
/// the server sent it. No move, so no `OAK_MOVE_ID`.
pub fn change_env(
    target: &RepoTarget,
    wire: &FollowWire,
    change: &ChangeWire,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = wire
        .env
        .iter()
        .filter(|(k, v)| k.as_str() == "OAK_REPO_ID" && !v.contains('\0'))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.insert("OAK_COMMIT".into(), change.commit.clone());
    env.insert("OAK_MARK".into(), wire.mark.clone());
    env.insert("OAK_EVENT".into(), "change".into());
    env.insert("OAK_INPUTS".into(), change.inputs.clone());
    env.insert("OAK_MARK_PATHS".into(), change.paths.join("\n"));
    env.insert("OAK_LINE".into(), "main".into());
    env.insert("OAK_REPO".into(), target.slug());
    env.insert("OAK_REMOTE".into(), target.remote.clone());
    env
}

/// Keeps the end of a script's output while it streams through.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > LOG_TAIL_BYTES * 2 {
            let cut = self.bytes.len() - LOG_TAIL_BYTES;
            self.bytes.drain(..cut);
        }
    }

    fn text(&self) -> String {
        let start = self.bytes.len().saturating_sub(LOG_TAIL_BYTES);
        String::from_utf8_lossy(&self.bytes[start..]).into_owned()
    }
}

fn pump<R: Read + Send + 'static>(
    mut from: R,
    to_stderr: bool,
    tail: Arc<Mutex<Tail>>,
    live: Option<Live>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut lines = LineSplitter::default();
        loop {
            match from.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_stderr {
                        let _ = std::io::stderr().write_all(&buf[..n]);
                    } else {
                        let _ = std::io::stdout().write_all(&buf[..n]);
                    }
                    if let Ok(mut t) = tail.lock() {
                        t.push(&buf[..n]);
                    }
                    if let Some(live) = &live {
                        lines.push(&buf[..n], live);
                    }
                }
            }
        }
        if let Some(live) = &live {
            lines.finish(live);
        }
    })
}

/// What a follower says when a move's script ends: `live` or `failed` with
/// the move, then the end of the script's output.
fn follow_report_body(state: &str, move_id: i64, output: &str) -> String {
    let output = output.trim_end();
    if output.is_empty() {
        format!("{state} (move #{move_id})")
    } else {
        format!("{state} (move #{move_id})\n\n{output}")
    }
}

/// Run `run` in `dir` with `env`, streaming its output; `(success, tail)`.
/// With `quiet_stdout` (under `--json`) the script's stdout goes to stderr,
/// so stdout carries only the receipt. With `live`, its lines (and the
/// `::step` lines among them) go to the run's progress too.
fn run_script(
    dir: &Path,
    run: &[String],
    env: &BTreeMap<String, String>,
    quiet_stdout: bool,
    live: Option<Live>,
) -> Result<(bool, String)> {
    let (program, args) = run
        .split_first()
        .ok_or_else(|| OakError::InvalidArgument("--run needs a script".to_string()))?;
    let program_path = Path::new(program);
    let resolved = if program_path.is_absolute() || !program.contains('/') {
        program_path.to_path_buf()
    } else {
        dir.join(program_path)
    };
    let mut cmd = crate::programs::command(&resolved);
    cmd.args(args).current_dir(dir);
    // Never let a stale value from the follower's own environment through.
    for name in FOLLOW_ENV_NAMES.iter().chain(OWN_FOLLOW_ENV_NAMES.iter()) {
        cmd.env_remove(name);
    }
    cmd.envs(env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        OakError::InvalidArgument(format!("couldn't run {}: {e}", resolved.display()))
    })?;
    let tail = Arc::new(Mutex::new(Tail::default()));
    let out = child
        .stdout
        .take()
        .map(|s| pump(s, quiet_stdout, tail.clone(), live.clone()));
    let err = child
        .stderr
        .take()
        .map(|s| pump(s, true, tail.clone(), live.clone()));
    let status = child.wait()?;
    for t in [out, err].into_iter().flatten() {
        let _ = t.join();
    }
    let mut text = tail.lock().map(|t| t.text()).unwrap_or_default();
    if !status.success() {
        text.push_str(&format!(
            "\n[oak mark follow] script exited with {status}\n"
        ));
    }
    Ok((status.success(), text))
}

/// Run the `oak` binary itself (clone, fetch, restore) for the checkout.
fn oak(dir: &Path, args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let out = Command::new(exe)
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(OakError::Server(format!(
            "`oak {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Put `commit` of `main` in `dir`: clone the repo there the first time,
/// then fetch `main` and restore the whole tree to the commit. The commit
/// may be behind main's head, whose tree is all `oak fetch` brings down;
/// `oak restore --source` fetches the commit's own tree and blobs.
fn checkout(slug: &str, remote: &str, dir: &Path, commit: &str) -> Result<()> {
    if !dir.join(".oak").exists() {
        let parent = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let dest = dir.to_string_lossy().into_owned();
        // The whole tree, even for a mark with paths: a sparse clone holds
        // commits rebuilt over its folders, whose hashes aren't main's, so
        // it can't restore the exact commit a move or change names.
        oak(parent, &["clone", slug, &dest, "--server", remote])?;
    } else {
        oak(dir, &["fetch"])?;
    }
    oak(dir, &["restore", "--source", commit, "--force"])
}

fn default_dir(mark: &str) -> PathBuf {
    PathBuf::from(format!("oak-mark-{mark}"))
}

/// `oak mark follow MARK --run SCRIPT`, or `--match PATTERN`.
pub async fn follow(target: RepoTarget, args: FollowArgs, json: bool) -> Result<()> {
    if args.pattern.is_some() {
        return follow_many(target, args, json).await;
    }
    let mark = args.mark.trim().to_string();
    let dir = args.dir.clone().unwrap_or_else(|| default_dir(&mark));
    let dir = if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir()?.join(dir)
    };
    let state_path = args.state_file.clone().unwrap_or_else(|| {
        let mut p = dir.clone().into_os_string();
        p.push(".follow.json");
        PathBuf::from(p)
    });
    if let Some(parent) = state_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut lock_path = state_path.clone().into_os_string();
    lock_path.push(".lock");
    let _lock = FollowLock::acquire(Path::new(&lock_path))?;
    let mut state = FollowState::load(&state_path, &mark)?;

    // A move that was running when the follower stopped is not run again:
    // it may have half happened. Say so and wait for the next.
    if let Some(interrupted) = state.running_move_id.take() {
        if let Some(commit) = state.running_commit.take() {
            let _ = post_log(
                &target,
                &LogArgs {
                    commit,
                    mark: mark.clone(),
                    body: format!(
                        "failed (move #{interrupted})\n\nThe follower stopped while running it; move the mark again to retry."
                    ),
                    move_id: Some(interrupted),
                    ..LogArgs::default()
                },
            )
            .await;
        }
        state.last_move_id = state.last_move_id.max(interrupted);
        state.save(&state_path)?;
        output::warning(&format!(
            "Move #{interrupted} of {mark} was interrupted; it won't run again"
        ));
    }
    // Likewise a change: the next change tries again.
    if let Some(commit) = state.running_change.take() {
        let _ = post_log(
            &target,
            &LogArgs {
                commit: commit.clone(),
                mark: mark.clone(),
                body: "failed (change)\n\nThe follower stopped while running it; the next change on main tries again.".to_string(),
                ..LogArgs::default()
            },
        )
        .await;
        state.last_change_commit = Some(commit.clone());
        state.save(&state_path)?;
        output::warning(&format!(
            "The change at {} for {mark} was interrupted; it won't run again",
            short(&commit)
        ));
    }

    let mut backoff = Duration::from_secs(2);
    loop {
        // `doing=idle`: a single follower asks only between runs, so the
        // server can tell an idle follower from one that went away.
        let mut url = format!(
            "{}?after={}&timeout={}&doing=idle",
            target.url(&mark_path(&mark, "follow")),
            state.last_move_id,
            args.wait_seconds
        );
        if args.changes() {
            url.push_str("&changes=true");
            if let Some(since) = &state.last_change_commit {
                url.push_str(&format!("&since={since}"));
            }
        }
        let answer = send(
            &target,
            target.request(
                reqwest::Method::GET,
                url,
                Duration::from_secs(args.wait_seconds + 30),
            ),
        )
        .await;
        let wire: FollowWire = match answer.and_then(|v| parse(v, "follow answer")) {
            Ok(w) => {
                backoff = Duration::from_secs(2);
                w
            }
            Err(e) if args.once => return Err(e),
            Err(e) => {
                output::warning(&format!("following {mark}: {e}; retrying"));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        let event = match (&wire.mv, &wire.change) {
            (Some(mv), _) if mv.id > state.last_move_id => {
                if args.moves() {
                    Some(Event::Move(mv.clone()))
                } else {
                    // A change-only follower notes the move and goes on.
                    state.last_move_id = mv.id;
                    state.save(&state_path)?;
                    None
                }
            }
            (_, Some(change)) if args.changes() => Some(Event::Change(change.clone())),
            _ => None,
        };
        let Some(event) = event else {
            if args.once && wire.mv.is_none() && wire.change.is_none() {
                if json {
                    output::print_json(&json!({
                        "schema_version": SCHEMA_VERSION,
                        "repo": target.slug(),
                        "mark": mark,
                        "handled": Value::Null,
                        "last_move_id": state.last_move_id,
                        "last_change_commit": state.last_change_commit,
                        "recommended_next_commands": Vec::<String>::new(),
                    }))?;
                } else {
                    output::info(&format!("Nothing new for {mark}"));
                }
                return Ok(());
            }
            continue;
        };
        let f = Follower {
            target: &target,
            args: &args,
            dir: &dir,
            mark: &mark,
            json,
        };
        let (ok, handled) = match &event {
            Event::Move(mv) => {
                let ok = handle_move(
                    &f,
                    &mut |s: &FollowState| s.save(&state_path),
                    &mut state,
                    &wire,
                    mv,
                    false,
                )
                .await?;
                (ok, json!(mv))
            }
            Event::Change(change) => {
                let ok = handle_change(
                    &f,
                    &mut |s: &FollowState| s.save(&state_path),
                    &mut state,
                    &wire,
                    change,
                )
                .await?;
                (ok, json!(change))
            }
        };
        if args.once {
            if !ok {
                return Err(OakError::Server(match &event {
                    Event::Move(mv) => format!("the script failed for move #{} of {mark}", mv.id),
                    Event::Change(c) => format!(
                        "the script failed for the change at {} of {mark}",
                        short(&c.commit)
                    ),
                }));
            }
            if json {
                output::print_json(&json!({
                    "schema_version": SCHEMA_VERSION,
                    "repo": target.slug(),
                    "mark": mark,
                    "handled": handled,
                    "event": match &event { Event::Move(_) => "move", Event::Change(_) => "change" },
                    "succeeded": ok,
                    "last_move_id": state.last_move_id,
                    "last_change_commit": state.last_change_commit,
                    "recommended_next_commands": Vec::<String>::new(),
                }))?;
            }
            return Ok(());
        }
    }
}

/// One thing for a follower to act on.
enum Event {
    Move(MoveWire),
    Change(ChangeWire),
}

/// What every event handler needs.
struct Follower<'a> {
    target: &'a RepoTarget,
    args: &'a FollowArgs,
    dir: &'a Path,
    /// The mark: its logs are what the follower writes.
    mark: &'a str,
    json: bool,
}

/// Check `commit` out into the work dir, or just make the dir with
/// `--no-checkout`.
async fn prepare(f: &Follower<'_>, commit: &str) -> Result<()> {
    if !f.args.checkout {
        return std::fs::create_dir_all(f.dir).map_err(OakError::Io);
    }
    let (slug, remote, dir, commit) = (
        f.target.slug(),
        f.target.remote.clone(),
        f.dir.to_path_buf(),
        commit.to_string(),
    );
    tokio::task::spawn_blocking(move || checkout(&slug, &remote, &dir, &commit))
        .await
        .map_err(|e| OakError::Server(format!("checkout task: {e}")))
        .and_then(|r| r)
}

/// Run `run` (the check or the deploy) in the work dir with `env`:
/// `(succeeded, end of output)`. Its output feeds `live`.
async fn run_in_dir(
    f: &Follower<'_>,
    run: Vec<String>,
    env: BTreeMap<String, String>,
    live: &Live,
) -> (bool, String) {
    let dir = f.dir.to_path_buf();
    let json = f.json;
    let live = live.clone();
    match tokio::task::spawn_blocking(move || run_script(&dir, &run, &env, json, Some(live))).await
    {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => (false, format!("[oak mark follow] {e}\n")),
        Err(e) => (false, format!("[oak mark follow] {e}\n")),
    }
}

/// A change under the mark's paths: check main's head out and run the
/// check. When it passes, move the mark there; with `--run`, that move is
/// then deployed like any other, and a failed deploy rolls
/// the mark back. When the check fails, report it and leave the mark where
/// it was. Either way the change is done: the next one is compared with this
/// commit.
async fn handle_change(
    f: &Follower<'_>,
    save: &mut (dyn FnMut(&FollowState) -> Result<()> + Send),
    state: &mut FollowState,
    wire: &FollowWire,
    change: &ChangeWire,
) -> Result<bool> {
    let commit = change.commit.clone();
    output::info(&format!(
        "{}: main's head changed {} ({})",
        wire.mark,
        if change.paths.is_empty() {
            "its paths".to_string()
        } else {
            change.paths.join(", ")
        },
        short(&commit)
    ));
    state.running_change = Some(commit.clone());
    save(state)?;
    let live = Live::new("check", state.estimates.get("check").cloned());
    let report = |body: String, move_id: Option<i64>, progress: &str| LogArgs {
        commit: commit.clone(),
        mark: f.mark.to_string(),
        body,
        url: None,
        move_id,
        progress: Some(live.with(|p| p.wire(progress))),
        note: false,
    };
    if let Err(e) = post_log(
        f.target,
        &report("checking (change)".to_string(), None, "running"),
    )
    .await
    {
        output::warning(&format!("couldn't write the mark log (checking): {e}"));
    }
    let reporter = Reporter::start(
        f.target.clone(),
        commit.clone(),
        f.mark.to_string(),
        None,
        format!("checking {}", short8(&commit)),
        live.clone(),
    );
    let check = vec![f.args.check.clone().unwrap_or_default()];
    if f.args.checkout {
        live.begin_step("checkout");
    }
    let prepared = prepare(f, &commit).await;
    live.end_step();
    let (ok, tail) = match prepared {
        Ok(()) => run_in_dir(f, check, change_env(f.target, wire, change), &live).await,
        Err(e) => (false, format!("[oak mark follow] checkout failed: {e}\n")),
    };
    live.end_step();
    reporter.stop().await;
    if ok {
        state
            .estimates
            .insert("check".to_string(), live.with(|p| p.times()));
    }
    let mut deploy: Option<i64> = None;
    let ok = if ok {
        // It passed: move the mark here, unless someone moved or paused it
        // while the check ran.
        let moved = match follower_move(
            f.target,
            &wire.mark,
            "move",
            &json!({
                "commit": commit,
                "note": format!("checks passed at {}", short(&commit)),
                "expected_move_id": wire.current_move_id,
                "unless_paused": true,
            }),
        )
        .await
        {
            Ok(FollowerMove::Moved(v)) => parse::<MoveWire>(v["move"].clone(), "move").map(Ok),
            Ok(FollowerMove::Overtaken(why)) => Ok(Err(why)),
            Err(e) => Err(e),
        };
        match moved {
            Ok(Err(why)) => {
                let body = format!("passed (change), not moved\n\n{why}\n\n{}", tail.trim_end());
                if let Err(e) = post_log(f.target, &report(body, None, "passed")).await {
                    output::warning(&format!("couldn't write the mark log (passed): {e}"));
                }
                output::warning(&format!(
                    "the check passed at {}, but {} was left alone: {why}",
                    short(&commit),
                    wire.mark
                ));
                // Not handled: the server brings the change again if the mark
                // still needs it.
                state.running_change = None;
                save(state)?;
                return Ok(true);
            }
            Ok(Ok(mv)) => {
                let body = if f.args.moves() {
                    // The deploy reports on the move itself.
                    deploy = Some(mv.id);
                    format!("passed (change), moved (move #{})", mv.id)
                } else {
                    // Nothing to deploy: the move is the whole job.
                    state.last_move_id = state.last_move_id.max(mv.id);
                    follow_report_body("passed", mv.id, &tail)
                };
                if let Err(e) = post_log(f.target, &report(body, Some(mv.id), "passed")).await {
                    output::warning(&format!("couldn't write the mark log (passed): {e}"));
                }
                output::success(&format!(
                    "{} passed at {} (move #{})",
                    wire.mark,
                    short(&commit),
                    mv.id
                ));
                true
            }
            Err(e) => {
                let body = format!(
                    "failed (change)\n\nThe check passed, but moving {} failed: {e}\n\n{}",
                    wire.mark,
                    tail.trim_end()
                );
                let _ = post_log(f.target, &report(body, None, "failed")).await;
                output::warning(&format!(
                    "the check passed at {}, but moving {} failed: {e}",
                    short(&commit),
                    wire.mark
                ));
                false
            }
        }
    } else {
        let tail = tail.trim_end();
        let body = if tail.is_empty() {
            "failed (change)".to_string()
        } else {
            format!("failed (change)\n\n{tail}")
        };
        if let Err(e) = post_log(f.target, &report(body, None, "failed")).await {
            output::warning(&format!("couldn't write the mark log (failed): {e}"));
        }
        output::warning(&format!(
            "{} failed its check at {}; it stays at its last good commit",
            wire.mark,
            short(&commit)
        ));
        false
    };
    state.running_change = None;
    state.last_change_commit = Some(commit);
    save(state)?;
    match deploy {
        Some(id) => deploy_own_move(f, save, state, &wire.mark, id).await,
        None => Ok(ok),
    }
}

/// Deploy move `id`, which this follower just made after a passing check:
/// ask the server for it (with its environment) and run it as
/// a move. When someone moved the mark again meanwhile, the newer move is
/// what the next request brings, so this one is left alone.
async fn deploy_own_move(
    f: &Follower<'_>,
    save: &mut (dyn FnMut(&FollowState) -> Result<()> + Send),
    state: &mut FollowState,
    mark: &str,
    id: i64,
) -> Result<bool> {
    let url = format!(
        "{}?after={}&timeout=1",
        f.target.url(&mark_path(mark, "follow")),
        id - 1
    );
    let answer = send(
        f.target,
        f.target.request(reqwest::Method::GET, url, REQUEST_TIMEOUT),
    )
    .await
    .and_then(|v| parse::<FollowWire>(v, "follow answer"));
    let wire = match answer {
        Ok(w) => w,
        Err(e) => {
            // The move is past this follower's cursor, so the next request
            // brings it and deploys it (as an ordinary move).
            output::warning(&format!(
                "couldn't fetch move #{id} of {mark} to deploy it: {e}; the next request will"
            ));
            return Ok(true);
        }
    };
    match wire.mv.clone() {
        Some(mv) if mv.id == id => handle_move(f, save, state, &wire, &mv, true).await,
        _ => Ok(true),
    }
}

/// A move: check its commit out and run the deploy (`--run`), logging
/// "deploying", then "live" or "failed". `own` is a move
/// this follower made after a passing check; when its deploy fails the mark
/// goes back to where it was (see [`undo_own_move`]).
async fn handle_move(
    f: &Follower<'_>,
    save: &mut (dyn FnMut(&FollowState) -> Result<()> + Send),
    state: &mut FollowState,
    wire: &FollowWire,
    mv: &MoveWire,
    own: bool,
) -> Result<bool> {
    let (target, args) = (f.target, f.args);
    output::info(&format!(
        "{} moved to {} (move #{}, {} by {})",
        wire.mark,
        short(&mv.to),
        mv.id,
        mv.kind,
        mv.mover
    ));
    if wire.env.is_empty() {
        output::warning(&format!(
            "this credential isn't one of {}'s followers: the script gets no OAK_REPO_ID",
            wire.mark
        ));
    }
    state.running_move_id = Some(mv.id);
    state.running_commit = Some(mv.to.clone());
    save(state)?;
    let live = Live::new("deploy", state.estimates.get("deploy").cloned());
    let report = |body: String, progress: &str| LogArgs {
        commit: mv.to.clone(),
        mark: wire.mark.clone(),
        body,
        url: None,
        move_id: Some(mv.id),
        progress: Some(live.with(|p| p.wire(progress))),
        note: false,
    };
    if let Err(e) = post_log(
        target,
        &report(
            format!("deploying (move #{} by {})", mv.id, mv.mover),
            "running",
        ),
    )
    .await
    {
        output::warning(&format!("couldn't write the mark log (deploying): {e}"));
    }
    let reporter = Reporter::start(
        target.clone(),
        mv.to.clone(),
        wire.mark.clone(),
        Some(mv.id),
        format!("deploying {} (move #{})", short8(&mv.to), mv.id),
        live.clone(),
    );
    let on_main = wire.line.as_deref().is_none_or(|l| l == "main");
    let prepared = if args.checkout && !on_main {
        Err(OakError::InvalidArgument(format!(
            "{} points into {}; follow checks out main commits only (use --no-checkout)",
            wire.mark,
            wire.line.as_deref().unwrap_or("main")
        )))
    } else {
        if args.checkout {
            live.begin_step("checkout");
        }
        let prepared = prepare(f, &mv.to).await;
        live.end_step();
        prepared
    };
    let (ok, tail) = match prepared {
        Ok(()) => run_in_dir(f, args.run.clone(), follow_env(target, wire, mv), &live).await,
        Err(e) => (false, format!("[oak mark follow] checkout failed: {e}\n")),
    };
    live.end_step();
    reporter.stop().await;
    let st = if ok { "live" } else { "failed" };
    if ok {
        state
            .estimates
            .insert("deploy".to_string(), live.with(|p| p.times()));
    }
    if let Err(e) = post_log(target, &report(follow_report_body(st, mv.id, &tail), st)).await {
        output::warning(&format!("couldn't write the mark log ({st}): {e}"));
    }
    state.running_move_id = None;
    state.running_commit = None;
    state.last_move_id = mv.id;
    save(state)?;
    if ok {
        output::success(&format!(
            "{} #{} is live at {}",
            wire.mark,
            mv.id,
            short(&mv.to)
        ));
    } else {
        output::warning(&format!(
            "{} #{} failed at {}",
            wire.mark,
            mv.id,
            short(&mv.to)
        ));
        if own {
            undo_own_move(f, &wire.mark, mv).await;
        }
    }
    Ok(ok)
}

/// The deploy of a move this follower made failed: roll the mark back to
/// the commit it came from (the server pauses a rolled-back mark with paths,
/// so the next change doesn't deploy over it, and the rollback is deployed
/// as a move). When this credential may not roll back, pause the mark
/// instead, so nothing new goes out until someone looks.
async fn undo_own_move(f: &Follower<'_>, mark: &str, mv: &MoveWire) {
    let note = format!("deploy of {} failed (move #{})", short(&mv.to), mv.id);
    if let Some(from) = mv.from.as_deref().filter(|c| *c != mv.to) {
        let rolled = follower_move(
            f.target,
            mark,
            "rollback",
            &json!({ "commit": from, "note": note, "expected_move_id": mv.id }),
        )
        .await;
        match rolled {
            Ok(FollowerMove::Overtaken(why)) => {
                output::warning(&format!("left {mark} where it is: {why}"));
                return;
            }
            Ok(FollowerMove::Moved(_)) => {
                output::warning(&format!(
                    "rolled {mark} back to {} and paused it; resume it once the deploy is fixed",
                    short(from)
                ));
                return;
            }
            Err(e) => output::warning(&format!("couldn't roll {mark} back: {e}")),
        }
    }
    let paused = send(
        f.target,
        f.target
            .request(
                reqwest::Method::POST,
                f.target.url(&mark_path(mark, "pause")),
                REQUEST_TIMEOUT,
            )
            .json(&json!({ "note": note })),
    )
    .await;
    match paused {
        Ok(_) => output::warning(&format!(
            "paused {mark} at {}, which didn't deploy; roll it back and resume it",
            short(&mv.to)
        )),
        Err(e) => output::warning(&format!("couldn't pause {mark} either: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Following many marks
// ---------------------------------------------------------------------------

/// A follower of many marks remembers each one as `oak mark follow MARK`
/// would, in one file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManyFollowState {
    pub pattern: String,
    #[serde(default)]
    pub marks: BTreeMap<String, FollowState>,
}

impl ManyFollowState {
    fn load(path: &Path, pattern: &str) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let state: ManyFollowState = serde_json::from_slice(&bytes).map_err(|e| {
                    OakError::InvalidArgument(format!(
                        "{} isn't a follower state file ({e}); move it away to start over",
                        path.display()
                    ))
                })?;
                if state.pattern != pattern {
                    return Err(OakError::InvalidArgument(format!(
                        "{} belongs to --match {}, not {pattern}",
                        path.display(),
                        state.pattern
                    )));
                }
                Ok(state)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ManyFollowState {
                pattern: pattern.to_string(),
                ..ManyFollowState::default()
            }),
            Err(e) => Err(OakError::Io(e)),
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct FollowManyWire {
    #[serde(default)]
    events: Vec<FollowWire>,
    #[serde(default)]
    cursors: BTreeMap<String, Value>,
}

/// Run one event of one mark in its own work dir: `(mark, succeeded)`.
async fn run_event(
    target: RepoTarget,
    args: FollowArgs,
    dir: PathBuf,
    shared: Arc<Mutex<ManyFollowState>>,
    state_path: PathBuf,
    wire: FollowWire,
    json: bool,
) -> (String, Result<bool>) {
    let name = wire.mark.clone();
    let mut state = shared
        .lock()
        .ok()
        .and_then(|s| s.marks.get(&name).cloned())
        .unwrap_or_else(|| FollowState {
            mark: name.clone(),
            ..FollowState::default()
        });
    let mark_dir = dir.join(&name);
    let f = Follower {
        target: &target,
        args: &args,
        dir: &mark_dir,
        mark: &name,
        json,
    };
    let mut save = |st: &FollowState| -> Result<()> {
        let mut all = shared
            .lock()
            .map_err(|_| OakError::Server("follower state lock poisoned".to_string()))?;
        all.marks.insert(st.mark.clone(), st.clone());
        all.save(&state_path)
    };
    let result = match (&wire.mv, &wire.change) {
        (Some(mv), _) => handle_move(&f, &mut save, &mut state, &wire, mv, false).await,
        (None, Some(change)) => handle_change(&f, &mut save, &mut state, &wire, change).await,
        (None, None) => Ok(true),
    };
    (name, result)
}

/// `oak mark follow --match PATTERN --run SCRIPT`.
async fn follow_many(target: RepoTarget, args: FollowArgs, json: bool) -> Result<()> {
    let pattern = args.pattern.clone().unwrap_or_default();
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("oak-marks"));
    let dir = if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir()?.join(dir)
    };
    std::fs::create_dir_all(&dir)?;
    let state_path = args
        .state_file
        .clone()
        .unwrap_or_else(|| dir.join(".follow.json"));
    let mut lock_path = state_path.clone().into_os_string();
    lock_path.push(".lock");
    let _lock = FollowLock::acquire(Path::new(&lock_path))?;
    let shared = Arc::new(Mutex::new(ManyFollowState::load(&state_path, &pattern)?));

    // Anything that was running when the follower stopped isn't run again.
    let interrupted: Vec<FollowState> = shared
        .lock()
        .map(|s| {
            s.marks
                .values()
                .filter(|m| m.running_move_id.is_some() || m.running_change.is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for mut st in interrupted {
        let (commit, move_id) = match (&st.running_move_id, &st.running_commit, &st.running_change)
        {
            (Some(id), Some(c), _) => (c.clone(), Some(*id)),
            (_, _, Some(c)) => (c.clone(), None),
            _ => continue,
        };
        let _ = post_log(
            &target,
            &LogArgs {
                commit: commit.clone(),
                mark: st.mark.clone(),
                body: "failed\n\nThe follower stopped while running it.".to_string(),
                move_id,
                ..LogArgs::default()
            },
        )
        .await;
        if let Some(id) = st.running_move_id.take() {
            st.last_move_id = st.last_move_id.max(id);
        }
        st.running_commit = None;
        if let Some(c) = st.running_change.take() {
            st.last_change_commit = Some(c);
        }
        output::warning(&format!("{}: an interrupted run won't run again", st.mark));
        if let Ok(mut all) = shared.lock() {
            all.marks.insert(st.mark.clone(), st);
            all.save(&state_path)?;
        }
    }

    let mut running: tokio::task::JoinSet<(String, Result<bool>)> = tokio::task::JoinSet::new();
    // The marks running now, and the commit each runs for.
    let mut busy: BTreeMap<String, String> = BTreeMap::new();
    // Marks with an event waiting for a free job (`--jobs`).
    let mut queued: BTreeMap<String, String> = BTreeMap::new();
    let mut handled: Vec<Value> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut backoff = Duration::from_secs(2);
    loop {
        // While scripts run, ask briefly so finished ones are noticed.
        let wait = if running.is_empty() {
            args.wait_seconds
        } else {
            args.wait_seconds.clamp(1, 5)
        };
        let cursors: BTreeMap<String, Value> = shared
            .lock()
            .map(|s| {
                s.marks
                    .iter()
                    .map(|(name, st)| {
                        (
                            name.clone(),
                            json!({ "after": st.last_move_id, "since": st.last_change_commit }),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        // What it's doing with each mark, so the mark's page can say a
        // change is queued or what it's running (idle when absent).
        let doing: BTreeMap<&String, Value> = busy
            .iter()
            .map(|(m, c)| (m, json!({ "state": "running", "commit": c })))
            .chain(
                queued
                    .iter()
                    .filter(|(m, _)| !busy.contains_key(*m))
                    .map(|(m, c)| (m, json!({ "state": "queued", "commit": c }))),
            )
            .collect();
        let body = json!({
            "match": pattern,
            "cursors": cursors,
            "skip": busy.keys().collect::<Vec<_>>(),
            "changes": args.changes(),
            "timeout": wait,
            "doing": doing,
        });
        let request = send(
            &target,
            target
                .request(
                    reqwest::Method::POST,
                    target.url("marks/follow"),
                    Duration::from_secs(wait + 30),
                )
                .json(&body),
        );
        let answer = tokio::select! {
            answer = request => Some(answer),
            Some(done) = running.join_next(), if !running.is_empty() => {
                match done {
                    Ok((name, result)) => {
                        busy.remove(&name);
                        match result {
                            Ok(true) => {}
                            Ok(false) => failed.push(name),
                            Err(e) => {
                                output::warning(&format!("{name}: {e}"));
                                failed.push(name);
                            }
                        }
                    }
                    Err(e) => output::warning(&format!("a follower task failed: {e}")),
                }
                None
            }
        };
        let Some(answer) = answer else {
            continue;
        };
        let wire: FollowManyWire = match answer.and_then(|v| parse(v, "follow answer")) {
            Ok(w) => {
                backoff = Duration::from_secs(2);
                w
            }
            Err(e) if args.once => return Err(e),
            Err(e) => {
                output::warning(&format!("following {pattern}: {e}; retrying"));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        // Marks seen for the first time start where the server says.
        if !wire.cursors.is_empty() {
            if let Ok(mut all) = shared.lock() {
                for (name, c) in &wire.cursors {
                    all.marks
                        .entry(name.clone())
                        .or_insert_with(|| FollowState {
                            mark: name.clone(),
                            last_move_id: c["after"].as_i64().unwrap_or(0),
                            ..FollowState::default()
                        });
                }
                all.save(&state_path)?;
            }
        }
        queued.clear();
        for event in wire.events {
            if busy.contains_key(&event.mark) {
                continue;
            }
            let commit = event
                .mv
                .as_ref()
                .map(|m| m.to.clone())
                .or_else(|| event.change.as_ref().map(|c| c.commit.clone()))
                .unwrap_or_default();
            let last_move = shared
                .lock()
                .ok()
                .and_then(|s| s.marks.get(&event.mark).map(|m| m.last_move_id))
                .unwrap_or(0);
            let event = match (&event.mv, &event.change) {
                (Some(mv), _) if mv.id <= last_move => continue,
                (Some(mv), _) if !args.moves() => {
                    // A change-only follower notes the move and goes on.
                    if let Ok(mut all) = shared.lock() {
                        if let Some(st) = all.marks.get_mut(&event.mark) {
                            st.last_move_id = mv.id;
                        }
                        all.save(&state_path)?;
                    }
                    continue;
                }
                (None, None) => continue,
                _ => event,
            };
            if busy.len() >= args.jobs {
                queued.insert(event.mark.clone(), commit);
                continue;
            }
            handled.push(json!({
                "mark": event.mark,
                "event": if event.mv.is_some() { "move" } else { "change" },
                "commit": event.mv.as_ref().map(|m| m.to.clone())
                    .or_else(|| event.change.as_ref().map(|c| c.commit.clone())),
            }));
            busy.insert(event.mark.clone(), commit);
            running.spawn(run_event(
                target.clone(),
                args.clone(),
                dir.clone(),
                shared.clone(),
                state_path.clone(),
                event,
                json,
            ));
        }
        if args.once && (running.is_empty() || !handled.is_empty()) {
            while let Some(done) = running.join_next().await {
                if let Ok((name, result)) = done {
                    match result {
                        Ok(true) => {}
                        Ok(false) => failed.push(name),
                        Err(e) => {
                            output::warning(&format!("{name}: {e}"));
                            failed.push(name);
                        }
                    }
                }
            }
            if json {
                output::print_json(&json!({
                    "schema_version": SCHEMA_VERSION,
                    "repo": target.slug(),
                    "match": pattern,
                    "handled": handled,
                    "failed": failed,
                    "recommended_next_commands": Vec::<String>::new(),
                }))?;
            } else if handled.is_empty() {
                output::info(&format!("Nothing new for {pattern}"));
            }
            if !failed.is_empty() {
                return Err(OakError::Server(format!(
                    "the script failed for {}",
                    failed.join(", ")
                )));
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> RepoTarget {
        RepoTarget::for_spec("https://oak.example", "acme/demo").unwrap()
    }

    #[test]
    fn follow_env_takes_only_known_names() {
        let wire: FollowWire = serde_json::from_value(json!({
            "mark": "server-prod",
            "move": {"id": 7, "mark": "server-prod", "kind": "forward", "to": "c".repeat(64),
                     "mover": "bot", "created_at": "2026-11-16T00:00:00Z"},
            "env": {"OAK_SOMETHING_NEW": "7", "OAK_REPO_ID": "42",
                    "LD_PRELOAD": "/evil.so", "PATH": "/evil"},
            "line": "main",
        }))
        .unwrap();
        let mv = wire.mv.clone().unwrap();
        let env = follow_env(&target(), &wire, &mv);
        assert_eq!(env["OAK_MOVE_ID"], "7");
        assert_eq!(env["OAK_MARK"], "server-prod");
        assert_eq!(env["OAK_REPO"], "acme/demo");
        assert_eq!(env["OAK_LINE"], "main");
        assert_eq!(env["OAK_REPO_ID"], "42");
        // Names `oak` doesn't know are left out.
        assert!(!env.contains_key("OAK_SOMETHING_NEW"));
        assert!(!env.contains_key("LD_PRELOAD"));
        assert!(!env.contains_key("PATH"));
    }

    #[test]
    fn state_files_round_trip_and_belong_to_one_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let fresh = FollowState::load(&path, "m").unwrap();
        assert_eq!(fresh.last_move_id, 0);
        let s = FollowState {
            mark: "m".into(),
            last_move_id: 4,
            running_move_id: Some(5),
            running_commit: Some("c".into()),
            ..FollowState::default()
        };
        s.save(&path).unwrap();
        assert_eq!(FollowState::load(&path, "m").unwrap(), s);
        assert!(FollowState::load(&path, "other").is_err());
    }

    #[test]
    fn tails_keep_the_end() {
        let mut t = Tail::default();
        for _ in 0..3000 {
            t.push(&[b'x'; 100]);
        }
        t.push(b"END");
        let text = t.text();
        assert!(text.len() <= LOG_TAIL_BYTES);
        assert!(text.ends_with("END"));
    }
}
