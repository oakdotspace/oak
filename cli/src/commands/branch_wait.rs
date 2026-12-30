//! `oak branch wait`: hold a pushed branch until it needs its author or is
//! finished.
//!
//! An agent that has pushed a branch for review usually stops there, and the
//! branch goes stale as other work lands on `main`. This command is the loop
//! it can run instead: it waits on the server (a long-poll on
//! `GET …/branches/:b/wait`), and every time `main` or the branch moves it
//! asks the server's merge preview whether the branch still merges. It
//! returns one result:
//!
//! - `merged` / `closed`: the branch is finished.
//! - `conflicts` (exit 5): `main` moved and the branch no longer merges.
//!   `oak pull`, resolve, test, `oak push`, then wait again.
//! - `unpublished`: this checkout has commits the server doesn't, so waiting
//!   would watch a stale head. Push first.
//! - `main_moved` (only with `--on-main-move`): `main` moved and the branch
//!   still merges, for agents that re-test on every change of `main`.
//! - `timeout` (only with `--timeout`).
//!
//! A clean move of `main` needs nothing by default: merges are server-side
//! three-way squash merges and don't need the branch to be up to date.
//! Against a server without the wait endpoint it re-reads the branch every
//! [`LEGACY_POLL`] instead.

use std::path::Path;
use std::time::{Duration, Instant};

use oak_core::{Hash, OakError, Repository, Result, SqliteRepository};
use serde::{Deserialize, Serialize};

use crate::commands::branch::{ancestry_distance, RemoteIdentity};
use crate::commands::merge_check::{self, MergeCheckJson, MergeCheckTarget};
use crate::output;

/// Longest one request is held; the server caps it the same way.
const WAIT_REQUEST_SECONDS: u64 = 50;
/// How often an older server (no wait endpoint) is re-read.
const LEGACY_POLL: Duration = Duration::from_secs(15);

pub const EVENT_MERGED: &str = "merged";
pub const EVENT_CLOSED: &str = "closed";
pub const EVENT_CONFLICTS: &str = "conflicts";
pub const EVENT_UNPUBLISHED: &str = "unpublished";
pub const EVENT_MAIN_MOVED: &str = "main_moved";
pub const EVENT_TIMEOUT: &str = "timeout";

pub struct WaitArgs {
    pub branch: Option<String>,
    pub timeout: Option<u64>,
    pub on_main_move: bool,
    pub json: bool,
}

/// The branch as the server sees it (the wait endpoint's answer).
#[derive(Debug, Clone, Deserialize, PartialEq)]
struct Snapshot {
    state: String,
    head: Option<String>,
    target: Option<String>,
    target_head: Option<String>,
    #[serde(default)]
    merge_commit: Option<String>,
}

/// What `oak branch wait --json` prints. Append-only within `schema_version`.
#[derive(Debug, Serialize)]
pub struct BranchWaitJson {
    pub schema_version: u32,
    /// `merged`, `closed`, `conflicts`, `unpublished`, `main_moved` or `timeout`.
    pub event: &'static str,
    pub branch: String,
    pub target: Option<String>,
    pub head: Option<String>,
    pub target_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit: Option<String>,
    /// The latest merge verdict, when one was taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_check: Option<MergeCheckJson>,
    /// How many times `main` moved while waiting.
    pub main_moves: u32,
    pub waited_seconds: u64,
    pub recommended_next_commands: Vec<String>,
}

enum Endpoint {
    Wait,
    Legacy,
}

pub async fn run(path: &Path, args: WaitArgs) -> Result<()> {
    let ctx = crate::resolve::resolve(path)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let remote = RemoteIdentity::from_repo(&repo)?;
    let current = repo.get_current_branch_name()?;
    let branch = match args.branch.clone().or_else(|| current.clone()) {
        Some(b) => b,
        None => {
            return Err(OakError::InvalidArgument(
                "not on a branch; name the branch to wait on".to_string(),
            ))
        }
    };
    let go_there = checkout_commands(&repo, &ctx.work_tree, &branch);
    let started = Instant::now();
    let deadline = args.timeout.map(|s| started + Duration::from_secs(s));

    let first = match wait_once(&remote, &branch, None, 0).await {
        Ok(Some(snap)) => Ok((Endpoint::Wait, snap)),
        Ok(None) => legacy_snapshot(&remote, &branch)
            .await
            .map(|snap| (Endpoint::Legacy, snap)),
        Err(e) => Err(e),
    };
    let (mut endpoint, mut snap) = match first {
        Ok(found) => found,
        // Never pushed: the same answer as commits the server doesn't have.
        Err(OakError::BranchNotFound(_)) if repo.get_branch(&branch)?.is_some() => {
            let unpushed = Snapshot {
                state: "open".to_string(),
                head: None,
                target: repo.get_branch(&branch)?.and_then(|b| b.parent_branch),
                target_head: None,
                merge_commit: None,
            };
            let local = repo.get_branch_head(&branch)?.map(|h| h.to_string());
            return report(
                &args,
                &branch,
                &go_there,
                EVENT_UNPUBLISHED,
                &unpushed,
                None,
                local,
                0,
                started,
            );
        }
        Err(e) => return Err(e),
    };
    let mut main_moves = 0u32;
    let finish = |event: &'static str,
                  snap: &Snapshot,
                  check: Option<MergeCheckJson>,
                  local_head: Option<String>,
                  main_moves: u32| {
        report(
            &args, &branch, &go_there, event, snap, check, local_head, main_moves, started,
        )
    };

    if snap.state == "open" {
        if let Some(local) = unpublished_head(&repo, &branch, snap.head.as_deref())? {
            return finish(EVENT_UNPUBLISHED, &snap, None, Some(local), 0);
        }
    }

    let mut check_due = true;
    let mut last_check = None;
    let mut backoff = Duration::from_secs(2);
    loop {
        match snap.state.as_str() {
            "merged" => return finish(EVENT_MERGED, &snap, None, None, main_moves),
            "closed" => {
                let event = match endpoint {
                    Endpoint::Legacy if landed(&ctx, &repo, &branch).await => EVENT_MERGED,
                    _ => EVENT_CLOSED,
                };
                return finish(event, &snap, None, None, main_moves);
            }
            _ => {}
        }
        if check_due {
            last_check = verdict(&remote, &branch, &snap).await;
            if let Some(check) = last_check.clone() {
                if check.has_conflicts() {
                    return finish(EVENT_CONFLICTS, &snap, Some(check), None, main_moves);
                }
                if args.on_main_move && main_moves > 0 {
                    return finish(EVENT_MAIN_MOVED, &snap, Some(check), None, main_moves);
                }
            }
        }
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|r| r.is_zero()) {
            // With no check in the answer, the branch merges cleanly.
            let unclean = last_check.filter(|check| check.status != merge_check::STATUS_CLEAN);
            return finish(EVENT_TIMEOUT, &snap, unclean, None, main_moves);
        }
        let hold = remaining
            .map(|r| r.as_secs().max(1))
            .unwrap_or(WAIT_REQUEST_SECONDS)
            .min(WAIT_REQUEST_SECONDS);
        let next = match endpoint {
            Endpoint::Wait => match wait_once(&remote, &branch, Some(&snap), hold).await {
                Ok(Some(next)) => Ok(next),
                Ok(None) => {
                    endpoint = Endpoint::Legacy;
                    continue;
                }
                Err(e) => Err(e),
            },
            Endpoint::Legacy => {
                tokio::time::sleep(LEGACY_POLL.min(Duration::from_secs(hold))).await;
                legacy_snapshot(&remote, &branch).await
            }
        };
        let next = match next {
            Ok(next) => {
                backoff = Duration::from_secs(2);
                next
            }
            Err(e) if transient(&e) => {
                output::warning(&format!("waiting on '{branch}': {e}; retrying"));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
            Err(e) => return Err(e),
        };
        if next.target_head != snap.target_head {
            main_moves += 1;
            if !args.json {
                output::info(&format!(
                    "{} moved; checking '{branch}' again",
                    next.target.as_deref().unwrap_or("main")
                ));
            }
        }
        // A check that failed is made again, or a conflict it would have
        // found is never told.
        check_due = next.target_head != snap.target_head
            || next.head != snap.head
            || last_check
                .as_ref()
                .is_some_and(MergeCheckJson::worth_asking_again);
        snap = next;
    }
}

/// The local head when this checkout has commits the server's head doesn't
/// (or the branch was never pushed).
fn unpublished_head(
    repo: &SqliteRepository,
    branch: &str,
    remote_head: Option<&str>,
) -> Result<Option<String>> {
    let Some(local) = repo.get_branch_head(branch)? else {
        return Ok(None);
    };
    let ahead = match remote_head {
        None => true,
        Some(remote) if remote == local.0 => false,
        Some(remote) => {
            ancestry_distance(repo, &local, &Hash(remote.to_string())).is_some_and(|d| d > 0)
        }
    };
    Ok(ahead.then(|| local.to_string()))
}

/// The server's merge verdict for the branch as it stands, or `None` when
/// there is nothing to judge (no head or no target).
async fn verdict(remote: &RemoteIdentity, branch: &str, snap: &Snapshot) -> Option<MergeCheckJson> {
    let (Some(head), Some(target)) = (snap.head.as_deref(), snap.target.as_deref()) else {
        return None;
    };
    Some(
        merge_check::check(MergeCheckTarget {
            remote_url: &remote.remote_url,
            owner: &remote.owner,
            repo_name: &remote.repo_name,
            token: remote.token.clone(),
            branch,
            target,
            head,
        })
        .await,
    )
}

fn transient(e: &OakError) -> bool {
    matches!(e, OakError::Http(_))
        || matches!(e, OakError::Server(m) if m.contains("502") || m.contains("503") || m.contains("504"))
}

fn api_url(remote: &RemoteIdentity, rest: &str) -> String {
    format!(
        "{}/api/{}/{}/{rest}",
        remote.remote_url, remote.owner, remote.repo_name
    )
}

fn request(remote: &RemoteIdentity, url: String, timeout: Duration) -> reqwest::RequestBuilder {
    let mut req = crate::http::api_client().get(url).timeout(timeout);
    if let Some(token) = remote.token.as_deref() {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    req
}

/// One long-poll. `None` when the server has no wait endpoint.
async fn wait_once(
    remote: &RemoteIdentity,
    branch: &str,
    seen: Option<&Snapshot>,
    hold: u64,
) -> Result<Option<Snapshot>> {
    let mut url = api_url(
        remote,
        &format!(
            "branches/{}/wait?timeout={hold}",
            oak_core::urlencoding::encode(branch)
        ),
    );
    if let Some(seen) = seen {
        // Compare the target even when it has no head yet: an empty value
        // still differs from the head it gets.
        url.push_str(&format!("&head={}", seen.head.as_deref().unwrap_or("")));
        url.push_str(&format!(
            "&target_head={}",
            seen.target_head.as_deref().unwrap_or("")
        ));
    }
    let resp = request(remote, url, Duration::from_secs(hold + 30))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        let body = resp.text().await.unwrap_or_default();
        return match crate::http::json_error_message(&body) {
            Some(message) if message.starts_with("Branch ") => {
                Err(OakError::BranchNotFound(branch.to_string()))
            }
            Some(message) => Err(OakError::Server(message)),
            None => Ok(None),
        };
    }
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    resp.json()
        .await
        .map(Some)
        .map_err(|e| OakError::Http(format!("unexpected wait answer: {e}")))
}

#[derive(Deserialize)]
struct BranchRow {
    status: String,
    head: Option<String>,
    parent_branch: Option<String>,
}

async fn get_branch(remote: &RemoteIdentity, branch: &str) -> Result<BranchRow> {
    let url = api_url(
        remote,
        &format!("branches/{}", oak_core::urlencoding::encode(branch)),
    );
    let resp = request(remote, url, Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(OakError::BranchNotFound(branch.to_string()));
    }
    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }
    resp.json()
        .await
        .map_err(|e| OakError::Http(format!("unexpected branch answer: {e}")))
}

/// Whether main has the branch's merge, for a server that only says it is
/// closed.
async fn landed(ctx: &crate::resolve::RepoContext, repo: &dyn Repository, branch: &str) -> bool {
    let landed = match crate::workdir_lock::WorkdirLock::acquire_leaving_worktree(&ctx.oak_dir) {
        Ok(_lock) => super::merge::landed_on_main(repo, branch).await,
        Err(error) => Err(error),
    };
    landed.unwrap_or_else(|error| {
        output::warning(&format!(
            "'{branch}' is closed, but main couldn't be checked for its merge: {error}"
        ));
        false
    })
}

/// The same picture from plain branch reads, for a server without the wait
/// endpoint. It can't tell merged from closed, so both read as `closed`
/// (see [`landed`]).
async fn legacy_snapshot(remote: &RemoteIdentity, branch: &str) -> Result<Snapshot> {
    let row = get_branch(remote, branch).await?;
    let target = row.parent_branch.filter(|p| p != branch);
    let target_head = match &target {
        Some(t) => get_branch(remote, t).await?.head,
        None => None,
    };
    Ok(Snapshot {
        state: if row.status == "open" {
            "open"
        } else {
            "closed"
        }
        .to_string(),
        head: row.head,
        target,
        target_head,
        merge_commit: None,
    })
}

/// Commands that put the agent in a checkout of `branch`, from the
/// checkout `oak branch wait` ran in: nothing when it is the current
/// branch, a `cd` when another worktree has it, else a new worktree for it
/// (never `oak switch`, which would move this checkout under other work).
fn checkout_commands(repo: &dyn Repository, here: &Path, branch: &str) -> Vec<String> {
    if repo.get_current_branch_name().ok().flatten().as_deref() == Some(branch) {
        return Vec::new();
    }
    let cd = |path: &Path| format!("cd {}", output::shell_quote(&path.display().to_string()));
    if let Some(path) = super::worktree::checked_out_elsewhere(repo, here, branch) {
        return vec![cd(&path)];
    }
    let dir = super::worktree::default_dir(&super::worktree::home_checkout(here), branch);
    vec![
        format!(
            "oak worktree add {} --branch {} --json",
            output::shell_quote(&dir.display().to_string()),
            output::shell_quote(branch)
        ),
        cd(&dir),
    ]
}

/// `go_there` is what [`checkout_commands`] returned: empty when the branch
/// is current here.
fn next_commands(
    event: &str,
    branch: &str,
    go_there: &[String],
    on_main_move: bool,
) -> Vec<String> {
    let quoted = output::shell_quote(branch);
    let flag = if on_main_move { " --on-main-move" } else { "" };
    // After `go_there` the branch is current, so the wait names no branch.
    let wait_there = format!("oak branch wait --json{flag}");
    let wait_here = if go_there.is_empty() {
        wait_there.clone()
    } else {
        format!("oak branch wait {quoted} --json{flag}")
    };
    let mut out: Vec<String> = Vec::new();
    match event {
        EVENT_CONFLICTS => {
            out.extend_from_slice(go_there);
            out.push("oak pull --json".to_string());
            out.push("oak conflict status --json".to_string());
            out.push("oak pull --continue".to_string());
            out.push("oak push --json".to_string());
            out.push(wait_there);
        }
        EVENT_MAIN_MOVED => {
            out.extend_from_slice(go_there);
            out.push("oak pull --json".to_string());
            out.push("oak push --json".to_string());
            out.push(wait_there);
        }
        EVENT_UNPUBLISHED => {
            out.extend_from_slice(go_there);
            out.push("oak push --json".to_string());
            out.push(wait_there);
        }
        EVENT_TIMEOUT => out.push(wait_here),
        EVENT_MERGED => out.push("oak log --remote --json -n 5".to_string()),
        EVENT_CLOSED => out.push(format!("oak branch show {quoted} --remote --json")),
        _ => {}
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn report(
    args: &WaitArgs,
    branch: &str,
    go_there: &[String],
    event: &'static str,
    snap: &Snapshot,
    check: Option<MergeCheckJson>,
    local_head: Option<String>,
    main_moves: u32,
    started: Instant,
) -> Result<()> {
    if event == EVENT_CONFLICTS {
        output::set_exit_status(oak_core::ExitCode::Conflict.code());
    }
    let out = BranchWaitJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        event,
        branch: branch.to_string(),
        target: snap.target.clone(),
        head: snap.head.clone(),
        target_head: snap.target_head.clone(),
        local_head,
        merge_commit: snap.merge_commit.clone(),
        merge_check: check,
        main_moves,
        waited_seconds: started.elapsed().as_secs(),
        recommended_next_commands: next_commands(event, branch, go_there, args.on_main_move),
    };
    if args.json {
        return output::print_json(&out);
    }
    let target = out.target.as_deref().unwrap_or("main");
    let unknown = out
        .merge_check
        .as_ref()
        .is_some_and(|check| check.status == merge_check::STATUS_UNKNOWN);
    match event {
        EVENT_MERGED => output::print_line(&format!("'{branch}' was merged into {target}")),
        EVENT_CLOSED => output::print_line(&format!("'{branch}' was closed without merging")),
        EVENT_CONFLICTS => {
            if let Some(check) = &out.merge_check {
                check.report(branch);
            }
        }
        EVENT_UNPUBLISHED => output::print_line(&format!(
            "'{branch}' has commits here that the server doesn't. Push them first: `oak push`"
        )),
        EVENT_MAIN_MOVED if unknown => output::print_line(&format!(
            "{target} moved, and the server couldn't say whether '{branch}' still merges. Run `oak pull` to test against it"
        )),
        EVENT_MAIN_MOVED => output::print_line(&format!(
            "{target} moved and '{branch}' still merges cleanly. Run `oak pull` to test against it"
        )),
        EVENT_TIMEOUT if unknown => output::print_line(&format!(
            "'{branch}' is still open. The server couldn't say whether it merges into {target}"
        )),
        EVENT_TIMEOUT => output::print_line(&format!(
            "'{branch}' is still open and merges cleanly into {target}"
        )),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_lead_back_to_waiting() {
        let cmds = next_commands(EVENT_CONFLICTS, "feat", &[], false);
        assert_eq!(cmds.first().map(String::as_str), Some("oak pull --json"));
        assert_eq!(
            cmds.last().map(String::as_str),
            Some("oak branch wait --json")
        );
    }

    #[test]
    fn another_branch_is_fixed_in_its_own_checkout() {
        let go_there = ["cd /w/app-feat".to_string()];
        let cmds = next_commands(EVENT_CONFLICTS, "feat", &go_there, true);
        assert_eq!(cmds[0], "cd /w/app-feat");
        assert!(cmds.iter().all(|c| !c.starts_with("oak switch")));
        assert_eq!(
            cmds.last().map(String::as_str),
            Some("oak branch wait --json --on-main-move")
        );
        let cmds = next_commands(EVENT_TIMEOUT, "feat", &go_there, false);
        assert_eq!(cmds, ["oak branch wait feat --json"]);
    }

    #[test]
    fn finished_branches_have_nothing_to_wait_on() {
        for event in [EVENT_MERGED, EVENT_CLOSED] {
            let cmds = next_commands(event, "feat", &[], false);
            assert!(cmds.iter().all(|c| !c.starts_with("oak branch wait")));
        }
    }

    #[test]
    fn a_wait_answer_parses() {
        let snap: Snapshot = serde_json::from_value(serde_json::json!({
            "branch": "feat",
            "state": "merged",
            "head": "h",
            "target": "main",
            "target_head": "m",
            "merge_commit": "s",
            "timed_out": false,
        }))
        .unwrap();
        assert_eq!(snap.state, "merged");
        assert_eq!(snap.merge_commit.as_deref(), Some("s"));
    }
}
