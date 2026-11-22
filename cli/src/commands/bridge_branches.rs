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
    /// `written`, `unchanged`, `skipped`, `closed_in_oak` or `closed_in_git`.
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
    let exe = std::env::current_exe()?;
    let out = Command::new(exe)
        .args(args)
        .current_dir(cwd)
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

fn git_branch_of(name: &str) -> String {
    format!("{BRANCH_PREFIX}{name}")
}

/// `oak bridge branches`.
pub async fn sync(cwd: &Path, options: &PushOptions) -> Result<BranchesOutcome> {
    let Mirror {
        repo,
        link,
        cache,
        mut state,
        head,
        ..
    } = open_mirror(cwd, options)?;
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
                git_branch: git_branch_of(name),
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
        let git_branch = git_branch_of(&name);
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
        if cache
            .resolve(&format!("refs/heads/{git_branch}"))?
            .is_some()
        {
            push_specs.push(format!(":refs/heads/{git_branch}"));
        }
        outcomes.push(outcome(&name, "closed_in_git", Some(reason), Some(&st)));
    }

    // 3. Open Oak branches go out as git branches.
    for branch in &open {
        let name = branch.name.as_str();
        if ended.contains_key(name) {
            continue;
        }
        let Some(oak_head) = branch.head.as_deref() else {
            continue;
        };
        let git_branch = git_branch_of(name);
        let git_ref = format!("refs/heads/{git_branch}");
        let previous = state.branches.get(name).cloned();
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
        match (&previous, &git_tip) {
            // The git branch moved without the bridge: someone pushed to it.
            (Some(st), Some(tip)) if *tip != st.git_tip => {
                outcomes.push(outcome(
                    name,
                    "skipped",
                    Some(format!(
                        "the git branch {git_branch} has commits made in git ({}), which aren't brought into Oak yet",
                        short(tip)
                    )),
                    previous.as_ref(),
                ));
                continue;
            }
            // A git branch of that name the bridge has no record of.
            (None, Some(tip)) => {
                outcomes.push(outcome(
                    name,
                    "skipped",
                    Some(format!(
                        "a git branch {git_branch} already exists ({}) and the bridge didn't write it",
                        short(tip)
                    )),
                    None,
                ));
                continue;
            }
            (Some(st), Some(_)) if st.oak_head == oak_head => {
                outcomes.push(outcome(name, "unchanged", None, previous.as_ref()));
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
        let fork = match fork_point(cwd, name, oak_head)? {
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
            repo.get_commit(&Hash(oak_head.to_string()))?,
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
            oak_head: oak_head.to_string(),
            git_tip: written,
            pull_request: previous.as_ref().and_then(|p| p.pull_request),
            description: previous.as_ref().and_then(|p| p.description.clone()),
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
            let (title, body) = title_and_body(name, branch.description.as_deref());
            let wanted = format!("{title}\n{body}");
            let git_branch = git_branch_of(name);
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
