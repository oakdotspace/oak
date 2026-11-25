//! `oak bridge branches` — Oak branches as git branches and pull requests.
//!
//! Each open Oak branch becomes the git branch `oak/<name>`, and on GitHub a
//! pull request into the linked branch, so a team's existing checks and
//! review run on work made in Oak.
//!
//! A branch is sent as the files at its head, not commit for commit: each
//! sync writes one git commit holding the branch's changes against the
//! commit on `main` it is based on. That commit's parents are that base and
//! the git branch's previous tip, so the git branch only ever moves forward
//! and a pull request shows exactly the branch's own changes.
//!
//! It also keeps the two sides' idea of "open" in step: a pull request that
//! was merged or closed closes its Oak branch, and an Oak branch that was
//! merged or closed closes its pull request and removes its git branch.
//!
//! Changes made on the git branch itself (a teammate pushing to the pull
//! request) aren't brought into Oak yet. Such a branch is left alone and
//! reported.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use oak_core::{Hash, OakError, Repository, Result};
use serde_json::{json, Value};

use super::branch::{fetch_remote_branches_with_status, RemoteBranchData, RemoteWorkspace};
use super::bridge::{
    github_api, github_repo, load_files, open_mirror, short, write_one_commit, write_state,
    BranchState, Cursor, Mirror, PushOptions, BRANCH_PREFIX, REMOTE_NAME, STATE_REF,
};
use super::export::check_git_branch_name;

/// One branch the run touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchOutcome {
    pub name: String,
    /// `written`, `brought_in` (git's commits went into the Oak branch),
    /// `created_in_oak` (a pull request opened in git got an Oak branch),
    /// `merged_in_git` (a merge asked for in Oak merged the pull request),
    /// `unchanged`, `skipped`, `closed_in_oak` or `closed_in_git`.
    pub action: &'static str,
    /// Why, for `skipped` and the two closes.
    pub reason: Option<String>,
    pub git_branch: String,
    pub git_tip: Option<String>,
    pub pull_request: Option<u64>,
    pub pull_request_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchesOutcome {
    pub git: Option<String>,
    /// Whether pull requests were handled (a GitHub repository and a token).
    pub pull_requests: bool,
    /// Why not, when they weren't.
    pub pull_requests_note: Option<String>,
    pub pushed: bool,
    pub branches: Vec<BranchOutcome>,
}

impl BranchesOutcome {
    pub fn to_json(&self) -> Value {
        json!({
            "git": self.git,
            "pull_requests": self.pull_requests,
            "pull_requests_note": self.pull_requests_note,
            "pushed": self.pushed,
            "branches": self.branches.iter().map(|b| json!({
                "name": b.name,
                "action": b.action,
                "reason": b.reason,
                "git_branch": b.git_branch,
                "git_tip": b.git_tip,
                "pull_request": b.pull_request,
                "pull_request_url": b.pull_request_url,
            })).collect::<Vec<_>>(),
            "recommended_next_commands": ["oak bridge status --json"],
        })
    }
}

/// The GitHub REST API for one repository.
struct GitHub {
    client: reqwest::Client,
    /// `https://api.github.com` unless overridden for tests.
    api: String,
    /// `owner/name`.
    repo: String,
    token: String,
}

impl GitHub {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}/repos/{}{path}", self.api, self.repo))
            .header("authorization", format!("Bearer {}", self.token))
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<(u16, Value)> {
        let response = request
            .send()
            .await
            .map_err(|e| OakError::Http(format!("GitHub couldn't be reached: {e}")))?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        Ok((status, body))
    }

    fn refusal(what: &str, status: u16, body: &Value) -> OakError {
        let message = body["message"].as_str().unwrap_or("no message");
        let detail = body["errors"][0]["message"]
            .as_str()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        OakError::Server(format!(
            "GitHub refused to {what}: {status} {message}{detail}"
        ))
    }

    /// The open pull request from `head` (a branch of this repository).
    async fn find_open(&self, head: &str) -> Result<Option<Value>> {
        let owner = self.repo.split('/').next().unwrap_or_default();
        let (status, body) = self
            .send(
                self.request(reqwest::Method::GET, "/pulls")
                    .query(&[("state", "open"), ("head", &format!("{owner}:{head}"))]),
            )
            .await?;
        if status != 200 {
            return Err(Self::refusal("list pull requests", status, &body));
        }
        Ok(body.as_array().and_then(|list| list.first().cloned()))
    }

    /// The open pull requests into `base` (the first hundred).
    async fn list_open(&self, base: &str) -> Result<Vec<Value>> {
        let (status, body) = self
            .send(self.request(reqwest::Method::GET, "/pulls").query(&[
                ("state", "open"),
                ("base", base),
                ("per_page", "100"),
            ]))
            .await?;
        if status != 200 {
            return Err(Self::refusal("list pull requests", status, &body));
        }
        Ok(body.as_array().cloned().unwrap_or_default())
    }

    async fn get(&self, number: u64) -> Result<Value> {
        let (status, body) = self
            .send(self.request(reqwest::Method::GET, &format!("/pulls/{number}")))
            .await?;
        if status != 200 {
            return Err(Self::refusal("read a pull request", status, &body));
        }
        Ok(body)
    }

    /// Open a pull request, or find the one already open from `head`.
    /// `Ok(None)` when GitHub has nothing to open one for (no changes).
    async fn open(&self, head: &str, base: &str, title: &str, body: &str) -> Result<Option<Value>> {
        let (status, response) = self
            .send(
                self.request(reqwest::Method::POST, "/pulls")
                    .json(&json!({ "title": title, "head": head, "base": base, "body": body })),
            )
            .await?;
        match status {
            201 => Ok(Some(response)),
            422 => {
                let detail = response["errors"][0]["message"]
                    .as_str()
                    .unwrap_or_default();
                if detail.contains("already exists") {
                    self.find_open(head).await
                } else if detail.contains("No commits between") {
                    Ok(None)
                } else {
                    Err(Self::refusal("open a pull request", status, &response))
                }
            }
            _ => Err(Self::refusal("open a pull request", status, &response)),
        }
    }

    /// Squash-merge a pull request at `sha`. `Ok(Err(why))` is GitHub
    /// declining (not mergeable, a required check, a rule).
    async fn merge(
        &self,
        number: u64,
        sha: &str,
        title: Option<&str>,
        body: Option<&str>,
    ) -> Result<std::result::Result<String, String>> {
        let mut request = json!({ "merge_method": "squash", "sha": sha });
        if let Some(title) = title {
            request["commit_title"] = json!(format!("{title} (#{number})"));
        }
        if let Some(body) = body {
            request["commit_message"] = json!(body);
        }
        let (status, response) = self
            .send(
                self.request(reqwest::Method::PUT, &format!("/pulls/{number}/merge"))
                    .json(&request),
            )
            .await?;
        if status == 200 && response["merged"].as_bool() == Some(true) {
            return Ok(Ok(response["sha"].as_str().unwrap_or_default().to_string()));
        }
        Ok(Err(format!(
            "{status} {}",
            response["message"]
                .as_str()
                .unwrap_or("no reason was given")
        )))
    }

    async fn update(&self, number: u64, patch: Value) -> Result<()> {
        let (status, body) = self
            .send(
                self.request(reqwest::Method::PATCH, &format!("/pulls/{number}"))
                    .json(&patch),
            )
            .await?;
        if status != 200 {
            return Err(Self::refusal("update a pull request", status, &body));
        }
        Ok(())
    }

    async fn comment(&self, number: u64, text: &str) -> Result<()> {
        let (status, body) = self
            .send(
                self.request(reqwest::Method::POST, &format!("/issues/{number}/comments"))
                    .json(&json!({ "body": text })),
            )
            .await?;
        if status != 201 {
            return Err(Self::refusal("comment on a pull request", status, &body));
        }
        Ok(())
    }
}

/// A pull request's title and body from a branch description: the first
/// line, then the rest.
fn title_and_body(name: &str, description: Option<&str>) -> (String, String) {
    let description = description.unwrap_or_default().trim();
    let (first, rest) = description.split_once('\n').unwrap_or((description, ""));
    let mut title: String = first.trim().chars().take(240).collect();
    if title.is_empty() {
        title = name.to_string();
    }
    let rest = rest.trim();
    let footer = format!("This pull request follows the Oak branch `{name}`.");
    let body = if rest.is_empty() {
        footer
    } else {
        format!("{rest}\n\n{footer}")
    };
    (title, body)
}

/// Run this same `oak` in the checkout and read its JSON.
fn oak_json(cwd: &Path, args: &[&str]) -> Result<Value> {
    oak_json_env(cwd, args, &[])
}

fn oak_json_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<Value> {
    let exe = std::env::current_exe()?;
    let out = Command::new(exe)
        .args(args)
        .current_dir(cwd)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or_default();
    let value: Value = serde_json::from_str(last).unwrap_or(Value::Null);
    if !out.status.success() {
        let message = value["error"]["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).trim().to_string());
        return Err(OakError::Server(message));
    }
    Ok(value)
}

/// Where a branch forks from `main`, as the checkout works it out. Fetches
/// the branch's commits and the files it changed along the way.
fn fork_point(cwd: &Path, name: &str, head: &str) -> Result<std::result::Result<Hash, String>> {
    let review = match oak_json(cwd, &["branch", "review", name, "--json"]) {
        Ok(review) => review,
        Err(e) => return Ok(Err(format!("it couldn't be read: {e}"))),
    };
    let lineage = &review["merge_lineage_evidence"];
    if lineage["branch_effective_head"].as_str() != Some(head) {
        return Ok(Err("it moved while the bridge was running".to_string()));
    }
    match lineage["fork_point"].as_str() {
        Some(fork) => Ok(Ok(Hash(fork.to_string()))),
        None => Ok(Err(
            "where it forks from main couldn't be worked out".to_string()
        )),
    }
}

/// Bring a branch's commits from the server into this clone's store. The
/// working tree is left alone.
async fn fetch_branch(cwd: &Path, name: &str) -> Result<()> {
    let ctx = crate::resolve::resolve(cwd)?;
    let lock = crate::workdir_lock::WorkdirLock::acquire_leaving_worktree(&ctx.oak_dir)?;
    let repo = oak_core::SqliteRepository::open(&ctx.db_path()?)?;
    let remote = repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .map(|r| r.trim_end_matches('/').to_string())
        .filter(|r| !r.is_empty())
        .ok_or_else(|| {
            OakError::InvalidArgument("this checkout isn't linked to a server".to_string())
        })?;
    let (owner, repo_name) = super::read_repo_identity(&repo)?;
    let api_key = super::credentials::effective_token_for_repository(&remote, &repo);
    super::pull::pull_async_with_stats(
        &lock,
        &repo,
        &remote,
        &format!("{owner}/{repo_name}/pull"),
        Some(name),
        None,
        false,
        &ctx.work_tree,
        api_key.as_deref(),
        false,
        super::pull::PullWorktreeMode::DeferToSwitch,
    )
    .await?;
    Ok(())
}

/// A git branch that moved without the bridge, and the Oak branch it goes
/// with.
struct Incoming<'a> {
    cwd: &'a Path,
    cache: &'a super::bridge::GitCache,
    repo: &'a oak_core::SqliteRepository,
    name: &'a str,
    /// The Oak branch's head on the server.
    oak_head: &'a str,
    /// What the bridge last sent.
    state: &'a BranchState,
    /// Where the git branch is now.
    git_tip: &'a str,
    /// The git branch that goes with `main`, as a ref in the cache.
    main_ref: &'a str,
    /// The git commit of Oak's `main` head.
    main_git: &'a str,
    /// Take Oak's files and keep the git commits only as history.
    prefer_oak: bool,
}

struct BroughtIn {
    /// The Oak branch's head now.
    oak_head: String,
    /// Whether that head's files are exactly the git tip's files.
    same_files: bool,
}

/// One file the git commits changed.
struct GitChange {
    path: String,
    /// `None` when the file was deleted.
    mode_and_blob: Option<(String, String)>,
}

/// The files that differ between two git commits.
fn git_changes(cache: &super::bridge::GitCache, from: &str, to: &str) -> Result<Vec<GitChange>> {
    let raw = cache.run(
        "diff",
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            from,
            to,
        ],
    )?;
    let mut changes = Vec::new();
    let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(meta) = fields.next() {
        // ":<old mode> <new mode> <old blob> <new blob> <status>"
        let meta = String::from_utf8_lossy(meta);
        let Some(path) = fields.next() else {
            break;
        };
        let path = String::from_utf8_lossy(path).into_owned();
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let (Some(mode), Some(blob), Some(status)) = (parts.get(1), parts.get(3), parts.get(4))
        else {
            continue;
        };
        changes.push(GitChange {
            path,
            mode_and_blob: (!status.starts_with('D')).then(|| (mode.to_string(), blob.to_string())),
        });
    }
    Ok(changes)
}

/// A path the bridge will write inside a checkout: relative, with no `..`,
/// and not Oak's or git's own folder.
fn safe_path(path: &str) -> bool {
    let p = Path::new(path);
    !path.is_empty()
        && p.components().all(|c| match c {
            std::path::Component::Normal(part) => {
                let part = part.to_string_lossy();
                !oak_core::is_metadata_dir_component(&part, ".oak")
                    && !oak_core::is_metadata_dir_component(&part, ".git")
            }
            _ => false,
        })
}

/// Write git's version of each changed file into a checkout.
///
/// Deletions go first, with the folders they empty, so a folder that became
/// a file (or a file that became a folder) finds its place free.
fn apply_changes(
    cache: &super::bridge::GitCache,
    checkout: &Path,
    changes: &[GitChange],
) -> Result<()> {
    for change in changes.iter().filter(|c| c.mode_and_blob.is_none()) {
        let target = checkout.join(&change.path);
        let _ = std::fs::remove_file(&target);
        let mut parent = target.parent();
        while let Some(dir) = parent.filter(|dir| *dir != checkout) {
            // Stops at the first folder that still holds something.
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            parent = dir.parent();
        }
    }
    for change in changes {
        let Some((mode, blob)) = &change.mode_and_blob else {
            continue;
        };
        let target = checkout.join(&change.path);
        let content = cache.run("cat-file", &["cat-file", "blob", blob])?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&target)?,
            Ok(_) => std::fs::remove_file(&target)?,
            Err(_) => {}
        }
        if mode == "120000" {
            #[cfg(unix)]
            std::os::unix::fs::symlink(String::from_utf8_lossy(&content).into_owned(), &target)?;
            #[cfg(not(unix))]
            std::fs::write(&target, &content)?;
        } else {
            std::fs::write(&target, &content)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let bits = if mode == "100755" { 0o755 } else { 0o644 };
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(bits))?;
            }
        }
    }
    Ok(())
}

/// Bring the commits a git branch gained into its Oak branch: the files they
/// changed are written over the Oak branch's head as one Oak commit, by the
/// last git commit's author. `Err(reason)` leaves both sides as they are.
async fn bring_in(incoming: Incoming<'_>) -> Result<std::result::Result<BroughtIn, String>> {
    let Incoming {
        cwd,
        cache,
        repo,
        name,
        oak_head,
        state,
        git_tip,
        main_ref,
        main_git,
        prefer_oak,
    } = incoming;
    let git_branch = git_branch_of(name, Some(state));
    if prefer_oak {
        // The git commits stay as history; Oak's files go on top of them.
        return Ok(Ok(BroughtIn {
            oak_head: oak_head.to_string(),
            same_files: false,
        }));
    }
    let take_oak = format!(
        "To put Oak's version on top instead, run `oak bridge branches --prefer-oak {name}`"
    );
    if !cache.is_ancestor(&state.git_tip, git_tip)? {
        return Ok(Err(format!(
            "the git branch {git_branch} was rewritten (it no longer contains {}). {take_oak}",
            short(&state.git_tip)
        )));
    }
    // If main was merged into the git branch, its commits carry main's
    // changes as well as the branch's own.
    let base_before = cache.run_text("merge-base", &["merge-base", &state.git_tip, main_ref])?;
    let base_after = cache.run_text("merge-base", &["merge-base", git_tip, main_ref])?;
    // Then Oak merges the same main into the Oak branch, and the branch's
    // files are made the git tip's. That needs Oak's main to be the commit
    // git merged, and the Oak branch not to have moved as well.
    let main_merged = base_before != base_after;
    if main_merged && oak_head != state.oak_head {
        return Ok(Err(format!(
            "main was merged into the git branch {git_branch} and the Oak branch changed too. {take_oak}"
        )));
    }
    if main_merged && base_after != main_git {
        return Ok(Err(format!(
            "main was merged into the git branch {git_branch} at {}, and Oak's main is at {} there. It will be brought in once both mains are at the same commit",
            short(&base_after),
            short(main_git)
        )));
    }
    // What the branch holds that main doesn't, or what the new commits
    // changed.
    let mut changes = if main_merged {
        git_changes(cache, &base_after, git_tip)?
    } else {
        git_changes(cache, &state.git_tip, git_tip)?
    };
    if let Some(bad) = changes.iter().find(|c| {
        !safe_path(&c.path) || matches!(&c.mode_and_blob, Some((mode, _)) if mode == "160000")
    }) {
        return Ok(Err(format!(
            "the git branch {git_branch} changed '{}', which Oak can't hold. {take_oak}",
            bad.path
        )));
    }

    // Both sides moved: fine when they changed different files.
    if oak_head != state.oak_head {
        if let Err(e) = fetch_branch(cwd, name).await {
            return Ok(Err(format!("it couldn't be fetched: {e}")));
        }
        let commits = (
            repo.get_commit(&Hash(state.oak_head.clone()))?,
            repo.get_commit(&Hash(oak_head.to_string()))?,
        );
        let (Some(before), Some(after)) = commits else {
            return Ok(Err(format!(
                "it changed in Oak and in git, and the Oak commit last sent isn't in this clone to compare. {take_oak}"
            )));
        };
        let (before, after) = (load_files(repo, &before)?, load_files(repo, &after)?);
        let both: Vec<&str> = changes
            .iter()
            .map(|c| c.path.as_str())
            .filter(|path| before.get(*path) != after.get(*path))
            .take(3)
            .collect();
        if !both.is_empty() {
            return Ok(Err(format!(
                "it changed in Oak and in git in the same file(s): {}. Bring git's commits in by hand, or: {take_oak}",
                both.join(", ")
            )));
        }
    }

    // A checkout of the Oak branch to write git's files into.
    let remote = repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .map(|r| r.trim_end_matches('/').to_string())
        .filter(|r| !r.is_empty())
        .ok_or_else(|| {
            OakError::InvalidArgument("this checkout isn't linked to a server".to_string())
        })?;
    let (owner, repo_name) = super::read_repo_identity(repo)?;
    let temp = tempfile::Builder::new().prefix("oak-bridge-").tempdir()?;
    let checkout = temp.path().join("branch");
    let url = format!("{remote}/{owner}/{repo_name}");
    let seed = cwd.to_string_lossy();
    // Merging main needs the branch's history, which this checkout's store
    // can supply; writing files over the head doesn't.
    let depth: &[&str] = if main_merged {
        &["--from", seed.as_ref()]
    } else {
        &["--shallow"]
    };
    let mut clone_args = vec!["clone", url.as_str(), "branch", "--branch", name];
    clone_args.extend_from_slice(depth);
    clone_args.push("--json");
    match oak_json(temp.path(), &clone_args) {
        Ok(receipt) if receipt["result"]["head"].as_str() == Some(oak_head) => {}
        Ok(_) => return Ok(Err("it moved while the bridge was running".to_string())),
        Err(e) => return Ok(Err(format!("the Oak branch couldn't be checked out: {e}"))),
    }
    if main_merged {
        if let Err(e) = oak_json(&checkout, &["pull", "--json"]) {
            return Ok(Err(format!(
                "main was merged into the git branch {git_branch}, and merging main into the Oak branch didn't go through cleanly ({e}). Merge main into the Oak branch by hand. {take_oak}"
            )));
        }
        // A file the Oak branch changed and the git tip no longer does goes
        // back to main's version.
        let exe = std::env::current_exe()?;
        let listed = Command::new(exe)
            .args(["diff", "--branch", "--name-only"])
            .current_dir(&checkout)
            .stdin(Stdio::null())
            .output()?;
        let branch_paths: Vec<String> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty() && safe_path(line))
            .collect();
        for path in branch_paths {
            if changes.iter().any(|c| c.path == path) {
                continue;
            }
            // "<mode> blob <id>\t<path>", or nothing when main has no such
            // file.
            let entry = cache.run_text("ls-tree", &["ls-tree", &base_after, "--", &path])?;
            let mode_and_blob = entry.split_once('\t').and_then(|(meta, _)| {
                let mut parts = meta.split(' ');
                Some((parts.next()?.to_string(), parts.nth(1)?.to_string()))
            });
            changes.push(GitChange {
                path,
                mode_and_blob,
            });
        }
    }
    apply_changes(cache, &checkout, &changes)?;
    // The Oak commit is by whoever made the last git commit.
    let author = cache.run_text("log", &["log", "-1", "--format=%an <%ae>", git_tip])?;
    // With nothing left to commit (the merge of main was all there was),
    // only the push remains.
    let dirty = oak_json(&checkout, &["status", "--json"])?["working_changes"]["changes"]
        .as_array()
        .is_some_and(|changes| !changes.is_empty());
    let publish: &[&str] = if dirty {
        &["commit", "--push", "--json"]
    } else {
        &["push", "--json"]
    };
    if let Err(e) = oak_json_env(
        &checkout,
        publish,
        &[super::authorship::bridge_env(&author)],
    ) {
        return Ok(Err(format!(
            "git's commits couldn't be published to the Oak branch: {e}"
        )));
    }
    let status = oak_json(&checkout, &["status", "--json"])?;
    let Some(new_head) = status["head"].as_str() else {
        return Ok(Err("the Oak branch's new head couldn't be read".to_string()));
    };
    Ok(Ok(BroughtIn {
        oak_head: new_head.to_string(),
        same_files: oak_head == state.oak_head,
    }))
}

/// A merge asked for on the server while git leads `main`.
struct MergeRequest {
    id: i64,
    branch: String,
    head: String,
}

/// The merges waiting for the bridge. None when the server has no such
/// list (an older server, or a caller who isn't an owner or admin): then
/// there is nothing for this run to carry out.
async fn pending_merge_requests(remote: &super::branch::RemoteIdentity) -> Vec<MergeRequest> {
    let url = format!(
        "{}/api/{}/{}/git-link/merge-requests",
        remote.remote_url, remote.owner, remote.repo_name
    );
    let mut request = crate::http::api_client().get(&url);
    if let Some(token) = remote.token.as_deref() {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let Ok(response) = request.send().await else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = response.json::<Value>().await else {
        return Vec::new();
    };
    body["merge_requests"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|r| {
                    Some(MergeRequest {
                        id: r["id"].as_i64()?,
                        branch: r["branch"].as_str()?.to_string(),
                        head: r["head"].as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Tell the server what became of a merge request.
async fn answer_merge_request(
    remote: &super::branch::RemoteIdentity,
    id: i64,
    merged: bool,
    detail: &str,
) -> Result<()> {
    let url = format!(
        "{}/api/{}/{}/git-link/merge-requests/{id}",
        remote.remote_url, remote.owner, remote.repo_name
    );
    let mut request = crate::http::api_client()
        .post(&url)
        .json(&json!({ "merged": merged, "detail": detail }));
    if let Some(token) = remote.token.as_deref() {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = request
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    Ok(())
}

/// A pull request that was opened in git, to make an Oak branch for.
struct GitPullRequest<'a> {
    cache: &'a super::bridge::GitCache,
    repo: &'a oak_core::SqliteRepository,
    /// The git branch, which is also the Oak branch's name.
    head_ref: &'a str,
    number: u64,
    title: &'a str,
    body: &'a str,
    main_ref: &'a str,
    main_git: &'a str,
}

/// Make the Oak branch for a pull request opened in git: a branch from
/// main's head holding the pull request's own changes, described by its
/// title and body, by the author of its last commit.
fn adopt_pull_request(pr: GitPullRequest<'_>) -> Result<std::result::Result<BranchState, String>> {
    let GitPullRequest {
        cache,
        repo,
        head_ref,
        number,
        title,
        body,
        main_ref,
        main_git,
    } = pr;
    let Some(tip) = cache.resolve(&format!("refs/heads/{head_ref}"))? else {
        return Ok(Err("its git branch couldn't be fetched".to_string()));
    };
    let base = cache.run_text("merge-base", &["merge-base", &tip, main_ref])?;
    let changes = git_changes(cache, &base, &tip)?;
    if let Some(bad) = changes.iter().find(|c| {
        !safe_path(&c.path) || matches!(&c.mode_and_blob, Some((mode, _)) if mode == "160000")
    }) {
        return Ok(Err(format!(
            "it changes '{}', which Oak can't hold",
            bad.path
        )));
    }
    // The Oak branch starts from main's head. If the pull request is based
    // on an older main, that is only the same thing when main hasn't since
    // changed the files it changes.
    if base != main_git {
        let since = git_changes(cache, &base, main_git)?;
        let both: Vec<&str> = changes
            .iter()
            .map(|c| c.path.as_str())
            .filter(|path| since.iter().any(|c| c.path == *path))
            .take(3)
            .collect();
        if !both.is_empty() {
            return Ok(Err(format!(
                "it is behind main in file(s) it changes ({}). Update it from main in git, and it will be brought in",
                both.join(", ")
            )));
        }
    }

    let remote = repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .map(|r| r.trim_end_matches('/').to_string())
        .filter(|r| !r.is_empty())
        .ok_or_else(|| {
            OakError::InvalidArgument("this checkout isn't linked to a server".to_string())
        })?;
    let (owner, repo_name) = super::read_repo_identity(repo)?;
    let temp = tempfile::Builder::new().prefix("oak-bridge-").tempdir()?;
    let checkout = temp.path().join("branch");
    let url = format!("{remote}/{owner}/{repo_name}");
    if let Err(e) = oak_json(
        temp.path(),
        &["clone", &url, "branch", "--shallow", "--json"],
    ) {
        return Ok(Err(format!("main couldn't be checked out: {e}")));
    }
    if let Err(e) = oak_json(&checkout, &["switch", "-c", head_ref, "--json"]) {
        return Ok(Err(format!(
            "an Oak branch named {head_ref} couldn't be made: {e}"
        )));
    }
    apply_changes(cache, &checkout, &changes)?;
    let description = if body.trim().is_empty() {
        title.trim().to_string()
    } else {
        format!("{}\n\n{}", title.trim(), body.trim())
    };
    let description_file = temp.path().join("description.md");
    std::fs::write(&description_file, &description)?;
    let description_path = description_file.to_string_lossy();
    if let Err(e) = oak_json(
        &checkout,
        &["desc", "--file", description_path.as_ref(), "--json"],
    ) {
        return Ok(Err(format!("its description couldn't be set: {e}")));
    }
    let author = cache.run_text("log", &["log", "-1", "--format=%an <%ae>", &tip])?;
    if let Err(e) = oak_json_env(
        &checkout,
        &["commit", "--push", "--json"],
        &[super::authorship::bridge_env(&author)],
    ) {
        return Ok(Err(format!(
            "it couldn't be published as an Oak branch: {e}"
        )));
    }
    let status = oak_json(&checkout, &["status", "--json"])?;
    let Some(head) = status["head"].as_str() else {
        return Ok(Err("the new Oak branch's head couldn't be read".to_string()));
    };
    Ok(Ok(BranchState {
        oak_head: head.to_string(),
        git_tip: tip,
        pull_request: Some(number),
        description: None,
        git_branch: Some(head_ref.to_string()),
    }))
}

/// Bring the git branches of pull requests into the cache, as they are on
/// the remote. One that is gone there goes here too.
fn fetch_git_branches(cache: &super::bridge::GitCache, branches: &[String]) -> Result<()> {
    if branches.is_empty() {
        return Ok(());
    }
    let mut args = vec!["ls-remote".to_string(), REMOTE_NAME.to_string()];
    args.extend(branches.iter().map(|b| format!("refs/heads/{b}")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let listed = cache.run_text("ls-remote", &args)?;
    let mut specs: Vec<String> = Vec::new();
    for branch in branches {
        let full = format!("refs/heads/{branch}");
        if listed
            .lines()
            .any(|line| line.split('\t').nth(1) == Some(full.as_str()))
        {
            specs.push(format!("+{full}:{full}"));
        } else if cache.resolve(&full)?.is_some() {
            cache.run("update-ref", &["update-ref", "-d", &full])?;
        }
    }
    if specs.is_empty() {
        return Ok(());
    }
    let mut args = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--filter=blob:none",
        REMOTE_NAME,
    ];
    args.extend(specs.iter().map(String::as_str));
    cache.run("fetch", &args)?;
    Ok(())
}

/// The git branch of an Oak branch: the one it started from in git, or
/// `oak/<name>`.
fn git_branch_of(name: &str, st: Option<&BranchState>) -> String {
    st.and_then(|st| st.git_branch.clone())
        .unwrap_or_else(|| format!("{BRANCH_PREFIX}{name}"))
}

/// `oak bridge branches`.
pub async fn sync(
    cwd: &Path,
    options: &PushOptions,
    prefer_oak: &[String],
) -> Result<BranchesOutcome> {
    let Mirror {
        repo,
        link,
        cache,
        mut state,
        head,
        ..
    } = open_mirror(cwd, options)?;
    if !crate::crypt_state::paths(&repo)?.is_empty() {
        return Err(OakError::InvalidArgument(
            "this repository has encrypted paths, so its branches can't be sent to git and back: \
             git holds nothing of them. `oak bridge push` mirrors main without them"
                .to_string(),
        ));
    }
    let main_git = state.git_of.get(&head).cloned().ok_or_else(|| {
        OakError::InvalidArgument(format!(
            "the git repository doesn't have {}'s newest commits yet. Send them with `oak bridge push` first",
            link.oak_branch
        ))
    })?;

    let remote = RemoteWorkspace::open(cwd)?.remote;
    let open: Vec<RemoteBranchData> = fetch_remote_branches_with_status(&remote, "open")
        .await?
        .into_iter()
        .filter(|b| b.name != link.oak_branch)
        .filter(|b| b.parent_branch.as_deref().unwrap_or(&link.oak_branch) == link.oak_branch)
        .collect();

    // Pull requests need a GitHub repository and a token.
    let github = match (&link.git, options.github_token.clone()) {
        (Some(url), Some(token)) => github_repo(url).map(|repo| GitHub {
            client: reqwest::Client::builder()
                .user_agent("oak-cli")
                .build()
                .unwrap_or_default(),
            api: github_api(),
            repo,
            token,
        }),
        _ => None,
    };
    let pull_requests_note = match (&link.git, &github) {
        (_, Some(_)) => None,
        (Some(url), None) if github_repo(url).is_some() => Some(
            "no GitHub token or app is set (OAK_GITHUB_TOKEN, or OAK_GITHUB_APP_ID with OAK_GITHUB_APP_KEY), so branches were sent without pull requests"
                .to_string(),
        ),
        (Some(_), None) => Some(
            "the git repository isn't on github.com, so branches were sent without pull requests"
                .to_string(),
        ),
        (None, None) => Some("no git repository is linked".to_string()),
    };

    // Branches that started in git aren't under `oak/`, so they are fetched
    // by name.
    let linked: Vec<String> = state
        .branches
        .values()
        .filter_map(|st| st.git_branch.clone())
        .collect();
    if link.git.is_some() {
        fetch_git_branches(&cache, &linked)?;
    }

    let mut outcomes: Vec<BranchOutcome> = Vec::new();
    let mut push_specs: Vec<String> = Vec::new();
    let open_names: std::collections::HashSet<&str> =
        open.iter().map(|b| b.name.as_str()).collect();
    let outcome =
        |name: &str, action: &'static str, reason: Option<String>, st: Option<&BranchState>| {
            BranchOutcome {
                name: name.to_string(),
                action,
                reason,
                git_branch: git_branch_of(name, st),
                git_tip: st.map(|s| s.git_tip.clone()),
                pull_request: st.and_then(|s| s.pull_request),
                pull_request_url: None,
            }
        };

    // 1. Pull requests that ended on GitHub close their Oak branch.
    let mut ended: BTreeMap<String, &'static str> = BTreeMap::new();
    if let Some(github) = &github {
        for (name, st) in &state.branches {
            let Some(number) = st.pull_request else {
                continue;
            };
            if !open_names.contains(name.as_str()) {
                continue;
            }
            let pr = github.get(number).await?;
            if pr["state"].as_str() == Some("closed") {
                let merged = pr["merged"].as_bool().unwrap_or(false);
                ended.insert(name.clone(), if merged { "merged" } else { "closed" });
            }
        }
    }
    for (name, how) in &ended {
        let st = state.branches.get(name).cloned();
        let reason = format!("its pull request was {how} in git");
        let pin = open
            .iter()
            .find(|b| &b.name == name)
            .and_then(|b| b.head.clone())
            .map(|h| format!("{name}@{h}"))
            .unwrap_or_else(|| name.clone());
        match oak_json(
            cwd,
            &["close", "--remote", &pin, "--reason", &reason, "--json"],
        ) {
            Ok(_) => {
                outcomes.push(outcome(name, "closed_in_oak", Some(reason), st.as_ref()));
                state.branches.remove(name);
            }
            Err(e) => outcomes.push(outcome(
                name,
                "skipped",
                Some(format!(
                    "{reason}, but the Oak branch couldn't be closed: {e}"
                )),
                st.as_ref(),
            )),
        }
    }

    // 2. Oak branches that are no longer open close their pull request and
    //    give up their git branch.
    let gone: Vec<String> = state
        .branches
        .keys()
        .filter(|name| !open_names.contains(name.as_str()))
        .cloned()
        .collect();
    for name in gone {
        let st = state.branches.remove(&name).expect("listed");
        let git_branch = git_branch_of(&name, Some(&st));
        let reason = "the Oak branch was merged or closed".to_string();
        if let (Some(github), Some(number)) = (&github, st.pull_request) {
            let pr = github.get(number).await?;
            if pr["state"].as_str() == Some("open") {
                github
                    .comment(
                        number,
                        &format!("The Oak branch `{name}` was merged or closed in Oak, so this pull request is closed."),
                    )
                    .await?;
                github.update(number, json!({ "state": "closed" })).await?;
            }
        }
        // Only a git branch the bridge made is removed; one that started
        // in git is its author's.
        if st.git_branch.is_none()
            && cache
                .resolve(&format!("refs/heads/{git_branch}"))?
                .is_some()
        {
            push_specs.push(format!(":refs/heads/{git_branch}"));
        }
        outcomes.push(outcome(&name, "closed_in_git", Some(reason), Some(&st)));
    }

    // Pull requests opened in git become Oak branches.
    if let Some(github) = &github {
        let listed = github.list_open(&link.git_branch).await?;
        let candidates: Vec<&Value> = listed
            .iter()
            .filter(|pr| {
                let head = pr["head"]["ref"].as_str().unwrap_or_default();
                !head.is_empty()
                    && !head.starts_with(BRANCH_PREFIX)
                    && !state
                        .branches
                        .values()
                        .any(|st| st.git_branch.as_deref() == Some(head))
            })
            .collect();
        let refs: Vec<String> = candidates
            .iter()
            .filter_map(|pr| pr["head"]["ref"].as_str().map(str::to_string))
            .collect();
        fetch_git_branches(&cache, &refs)?;
        for pr in candidates {
            let head_ref = pr["head"]["ref"].as_str().unwrap_or_default();
            let number = pr["number"].as_u64().unwrap_or_default();
            let skip = |reason: String| BranchOutcome {
                name: head_ref.to_string(),
                action: "skipped",
                reason: Some(reason),
                git_branch: head_ref.to_string(),
                git_tip: None,
                pull_request: Some(number),
                pull_request_url: pr["html_url"].as_str().map(str::to_string),
            };
            if pr["head"]["repo"]["full_name"].as_str() != Some(github.repo.as_str()) {
                outcomes.push(skip(
                    "its pull request comes from a fork, which isn't brought into Oak yet"
                        .to_string(),
                ));
                continue;
            }
            if open_names.contains(head_ref) {
                outcomes.push(skip(format!(
                    "an Oak branch named {head_ref} already exists and isn't linked to this pull request"
                )));
                continue;
            }
            if super::branch::validate_branch_name(head_ref).is_err() {
                outcomes.push(skip("its name can't be an Oak branch name".to_string()));
                continue;
            }
            let adopted = adopt_pull_request(GitPullRequest {
                cache: &cache,
                repo: &repo,
                head_ref,
                number,
                title: pr["title"].as_str().unwrap_or(head_ref),
                body: pr["body"].as_str().unwrap_or_default(),
                main_ref: &format!("refs/heads/{}", link.git_branch),
                main_git: &main_git,
            })?;
            match adopted {
                Ok(st) => {
                    let mut row = outcome(head_ref, "created_in_oak", None, Some(&st));
                    row.pull_request_url = pr["html_url"].as_str().map(str::to_string);
                    outcomes.push(row);
                    state.branches.insert(head_ref.to_string(), st);
                }
                Err(reason) => outcomes.push(skip(reason)),
            }
        }
    }

    // 3. Open Oak branches go out as git branches.
    for branch in &open {
        let name = branch.name.as_str();
        if ended.contains_key(name) {
            continue;
        }
        let Some(mut oak_head) = branch.head.clone() else {
            continue;
        };
        let mut previous = state.branches.get(name).cloned();
        let git_branch = git_branch_of(name, previous.as_ref());
        let git_ref = format!("refs/heads/{git_branch}");
        if check_git_branch_name(&git_branch).is_err() {
            outcomes.push(outcome(
                name,
                "skipped",
                Some("its name isn't a valid git branch name".to_string()),
                previous.as_ref(),
            ));
            continue;
        }
        let git_tip = cache.resolve(&git_ref)?;
        // The git branch moved without the bridge: someone pushed to it.
        // Their commits go into the Oak branch first.
        let mut brought_in = false;
        if let (Some(st), Some(tip)) = (previous.clone(), &git_tip) {
            if *tip != st.git_tip {
                let incoming = Incoming {
                    cwd,
                    cache: &cache,
                    repo: &repo,
                    name,
                    oak_head: &oak_head,
                    state: &st,
                    git_tip: tip,
                    main_ref: &format!("refs/heads/{}", link.git_branch),
                    main_git: &main_git,
                    prefer_oak: prefer_oak.iter().any(|n| n == name),
                };
                match bring_in(incoming).await? {
                    Ok(result) => {
                        oak_head = result.oak_head;
                        let updated = BranchState {
                            // Empty when Oak's head holds more than the git
                            // tip does: the next step writes it out.
                            oak_head: if result.same_files {
                                oak_head.clone()
                            } else {
                                String::new()
                            },
                            git_tip: tip.clone(),
                            pull_request: st.pull_request,
                            description: st.description.clone(),
                            git_branch: st.git_branch.clone(),
                        };
                        state.branches.insert(name.to_string(), updated.clone());
                        previous = Some(updated);
                        brought_in = result.same_files;
                    }
                    Err(reason) => {
                        outcomes.push(outcome(name, "skipped", Some(reason), Some(&st)));
                        continue;
                    }
                }
            }
        }
        match (&previous, &git_tip) {
            // A git branch of that name the bridge has no record of: its
            // record was lost, or someone else made the branch. If its files
            // are exactly the Oak branch's, it is taken up as it is.
            (None, Some(tip)) => {
                let prefer = prefer_oak.iter().any(|n| n == name);
                let same = !prefer
                    && fetch_branch(cwd, name).await.is_ok()
                    && match repo.get_commit(&Hash(oak_head.clone()))? {
                        Some(head_commit) => {
                            super::bridge::verify_contents(&repo, &cache, &head_commit, tip).is_ok()
                        }
                        None => false,
                    };
                if same {
                    let st = BranchState {
                        oak_head: oak_head.clone(),
                        git_tip: tip.clone(),
                        pull_request: None,
                        description: None,
                        git_branch: None,
                    };
                    outcomes.push(outcome(name, "unchanged", None, Some(&st)));
                    state.branches.insert(name.to_string(), st);
                    continue;
                }
                if !prefer {
                    outcomes.push(outcome(
                        name,
                        "skipped",
                        Some(format!(
                            "a git branch {git_branch} already exists ({}) with different files, and the bridge has no record of writing it. To put Oak's version on top, run `oak bridge branches --prefer-oak {name}`",
                            short(tip)
                        )),
                        None,
                    ));
                    continue;
                }
                // Told that Oak's version wins: it goes on top below.
            }
            (Some(st), Some(_)) if st.oak_head == oak_head => {
                let action = if brought_in {
                    "brought_in"
                } else {
                    "unchanged"
                };
                outcomes.push(outcome(name, action, None, previous.as_ref()));
                continue;
            }
            _ => {}
        }

        if let Err(e) = fetch_branch(cwd, name).await {
            outcomes.push(outcome(
                name,
                "skipped",
                Some(format!("it couldn't be fetched: {e}")),
                previous.as_ref(),
            ));
            continue;
        }
        let fork = match fork_point(cwd, name, &oak_head)? {
            Ok(fork) => fork,
            Err(reason) => {
                outcomes.push(outcome(name, "skipped", Some(reason), previous.as_ref()));
                continue;
            }
        };
        let Some(git_base) = state.git_of.get(&fork).cloned() else {
            outcomes.push(outcome(
                name,
                "skipped",
                Some(format!(
                    "the commit on {} it is based on ({}) isn't in the git repository",
                    link.oak_branch,
                    fork.short()
                )),
                previous.as_ref(),
            ));
            continue;
        };
        let commits = (
            repo.get_commit(&Hash(oak_head.clone()))?,
            repo.get_commit(&fork)?,
        );
        let (Some(head_commit), Some(base_commit)) = commits else {
            outcomes.push(outcome(
                name,
                "skipped",
                Some("its commits aren't stored in this clone".to_string()),
                previous.as_ref(),
            ));
            continue;
        };
        // A branch with nothing on it yet (one just started) waits: an empty
        // git branch would only open an empty pull request.
        if previous.is_none()
            && git_tip.is_none()
            && head_commit.manifest_hash == base_commit.manifest_hash
        {
            outcomes.push(outcome(
                name,
                "skipped",
                Some("it has no changes yet".to_string()),
                None,
            ));
            continue;
        }
        let base_files = load_files(&repo, &base_commit)?;
        let files = match load_files(&repo, &head_commit) {
            Ok(files) => files,
            Err(e) => {
                outcomes.push(outcome(
                    name,
                    "skipped",
                    Some(format!("its files couldn't be read: {e}")),
                    previous.as_ref(),
                ));
                continue;
            }
        };
        let mut parents = vec![git_base];
        if let Some(tip) = &git_tip {
            parents.push(tip.clone());
        }
        // Git gets the account that pushed, not a name written in the commit.
        let mut head_commit = head_commit.clone();
        let pushed = super::authorship::fetch(
            &crate::http::api_client(),
            &format!(
                "{}/api/{}/{}",
                remote.remote_url, remote.owner, remote.repo_name
            ),
            remote.token.as_deref(),
            &[head_commit.hash.to_string()],
        )
        .await;
        if let Some((account, _)) = pushed.get(head_commit.hash.as_str()) {
            head_commit.author = super::authorship::git_author(account);
        }
        let written = match write_one_commit(
            &repo,
            &cache,
            &git_ref,
            &head_commit,
            &parents,
            &base_files,
            &files,
        ) {
            Ok(oid) => oid,
            Err(OakError::BlobNotFound(detail)) => {
                outcomes.push(outcome(name, "skipped", Some(detail), previous.as_ref()));
                continue;
            }
            Err(e) => return Err(e),
        };
        push_specs.push(format!("{git_ref}:{git_ref}"));
        let st = BranchState {
            oak_head: oak_head.clone(),
            git_tip: written,
            pull_request: previous.as_ref().and_then(|p| p.pull_request),
            description: previous.as_ref().and_then(|p| p.description.clone()),
            git_branch: previous.as_ref().and_then(|p| p.git_branch.clone()),
        };
        outcomes.push(outcome(name, "written", None, Some(&st)));
        state.branches.insert(name.to_string(), st);
    }

    // 4. Record and push. The state says which Oak head each git branch
    //    holds, so it travels with the branches.
    let cursor = Cursor::for_state(&link, &head, &main_git, &cache, &state)?;
    write_state(&cache, &state, &cursor)?;
    let mut pushed = false;
    if link.git.is_some() {
        push_refs(&cache, &push_specs)?;
        pushed = true;
    }

    // 5. Pull requests for what is now on GitHub.
    if let (Some(github), true) = (&github, pushed) {
        let mut changed = false;
        for branch in &open {
            let name = branch.name.as_str();
            let Some(st) = state.branches.get(name).cloned() else {
                continue;
            };
            // A pull request that was opened in git is its author's to
            // title and describe.
            if st.git_branch.is_some() {
                if let (Some(o), Some(number)) = (
                    outcomes.iter_mut().find(|o| o.name == name),
                    st.pull_request,
                ) {
                    o.pull_request_url =
                        Some(format!("https://github.com/{}/pull/{number}", github.repo));
                }
                continue;
            }
            let (title, body) = title_and_body(name, branch.description.as_deref());
            let wanted = format!("{title}\n{body}");
            let git_branch = git_branch_of(name, Some(&st));
            let mut st = st;
            let mut url = None;
            match st.pull_request {
                None => match github
                    .open(&git_branch, &link.git_branch, &title, &body)
                    .await?
                {
                    Some(pr) => {
                        st.pull_request = pr["number"].as_u64();
                        st.description = Some(wanted);
                        url = pr["html_url"].as_str().map(str::to_string);
                    }
                    None => {
                        if let Some(o) = outcomes.iter_mut().find(|o| o.name == name) {
                            o.reason = Some(
                                "no pull request yet: the branch has no changes against the git branch"
                                    .to_string(),
                            );
                        }
                    }
                },
                Some(number) if st.description.as_deref() != Some(wanted.as_str()) => {
                    github
                        .update(number, json!({ "title": title, "body": body }))
                        .await?;
                    st.description = Some(wanted);
                }
                Some(_) => {}
            }
            if let Some(o) = outcomes.iter_mut().find(|o| o.name == name) {
                o.pull_request = st.pull_request;
                if let Some(number) = st.pull_request {
                    o.pull_request_url = url.or_else(|| {
                        Some(format!("https://github.com/{}/pull/{number}", github.repo))
                    });
                }
            }
            if state.branches.get(name) != Some(&st) {
                state.branches.insert(name.to_string(), st);
                changed = true;
            }
        }
        if changed {
            write_state(&cache, &state, &cursor)?;
            push_refs(&cache, &[])?;
        }
    }

    // 6. Merges asked for in Oak while git leads main: merge each branch's
    //    pull request, and tell the server what git said.
    if let (Some(github), true) = (&github, pushed) {
        for request in pending_merge_requests(&remote).await {
            let st = state.branches.get(&request.branch).cloned();
            let row = |action: &'static str, reason: Option<String>| {
                let mut row = outcome(&request.branch, action, reason, st.as_ref());
                if let Some(number) = st.as_ref().and_then(|s| s.pull_request) {
                    row.pull_request_url =
                        Some(format!("https://github.com/{}/pull/{number}", github.repo));
                }
                row
            };
            let Some(branch) = open.iter().find(|b| b.name == request.branch) else {
                answer_merge_request(&remote, request.id, false, "the branch is no longer open")
                    .await?;
                continue;
            };
            // Not on GitHub as a pull request yet (it was skipped above):
            // the request waits for a later run.
            let Some((st_now, number)) = st
                .as_ref()
                .and_then(|s| s.pull_request.map(|number| (s, number)))
            else {
                continue;
            };
            if branch.head.as_deref() != Some(request.head.as_str())
                || st_now.oak_head != request.head
            {
                let why = "the branch changed after the merge was asked for; ask again";
                answer_merge_request(&remote, request.id, false, why).await?;
                outcomes.retain(|o| o.name != request.branch);
                outcomes.push(row("skipped", Some(format!("not merged: {why}"))));
                continue;
            }
            let (title, body) = match &st_now.git_branch {
                // The pull request's own title and body.
                Some(_) => (None, None),
                None => {
                    let description = branch.description.as_deref().unwrap_or_default().trim();
                    let (first, rest) = description.split_once('\n').unwrap_or((description, ""));
                    let title = if first.trim().is_empty() {
                        request.branch.clone()
                    } else {
                        first.trim().to_string()
                    };
                    (Some(title), Some(rest.trim().to_string()))
                }
            };
            match github
                .merge(number, &st_now.git_tip, title.as_deref(), body.as_deref())
                .await?
            {
                Ok(sha) => {
                    answer_merge_request(&remote, request.id, true, &sha).await?;
                    outcomes.retain(|o| o.name != request.branch);
                    outcomes.push(row("merged_in_git", None));
                }
                Err(why) => {
                    answer_merge_request(&remote, request.id, false, &why).await?;
                    outcomes.retain(|o| o.name != request.branch);
                    outcomes.push(row(
                        "skipped",
                        Some(format!("GitHub didn't merge its pull request: {why}")),
                    ));
                }
            }
        }
    }

    Ok(BranchesOutcome {
        git: link.git,
        pull_requests: github.is_some(),
        pull_requests_note,
        pushed,
        branches: outcomes,
    })
}

/// Push branch changes and the state ref together.
fn push_refs(cache: &super::bridge::GitCache, specs: &[String]) -> Result<()> {
    let state_spec = format!("+{STATE_REF}:{STATE_REF}");
    let mut args = vec!["push", "--quiet", "--atomic", "--no-thin", REMOTE_NAME];
    args.extend(specs.iter().map(String::as_str));
    args.push(&state_spec);
    cache.run("push", &args)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_description_becomes_a_title_and_a_body() {
        let (title, body) = title_and_body("fix-login", Some("Fix the login loop\n\nIt looped.\n"));
        assert_eq!(title, "Fix the login loop");
        assert_eq!(
            body,
            "It looped.\n\nThis pull request follows the Oak branch `fix-login`."
        );
        let (title, body) = title_and_body("fix-login", None);
        assert_eq!(title, "fix-login");
        assert_eq!(
            body,
            "This pull request follows the Oak branch `fix-login`."
        );
    }
}
