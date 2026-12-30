//! Work on a git repository from a checkout `oak clone <git-url>` made.
//!
//! The clone keeps its `.git`, with the list of which git commit became which
//! Oak commit in `.git/oak-commits`. `oak pull` fetches with git and converts
//! what is new onto `main`. `oak push` sends the branch as one git commit per
//! push and opens a pull request for it where the remote is on GitHub and
//! `gh` is installed. Both use the person's own git and gh logins, and no Oak
//! server is involved.
//!
//! A checkout linked to an Oak repository is never in this mode: publishing
//! the import with `oak push --repo ORG/REPO` ends it.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use oak_core::{FileMode, Hash, MetadataKey, OakError, Repository, Result, SqliteRepository};
use serde::{Deserialize, Serialize};

use super::git_clone::{convert_new_commits, ImportCheckpoint};
use crate::content::Content;
use crate::output;
use crate::resolve::RepoContext;

/// In the git directory: which git commit each Oak commit on `main` is.
const COMMITS_FILE: &str = "oak-commits";
/// In the git directory: what was last pushed of each branch.
const BRANCHES_FILE: &str = "oak-branches.json";
/// In a worktree's `.oak`: the git directory of the clone it was made from.
const POINTER_FILE: &str = "git-remote";
const ORIGIN: &str = "origin";

pub struct GitRemote {
    git_dir: PathBuf,
    work_tree: PathBuf,
}

/// What the last push of a branch left on the remote.
#[derive(Clone, Serialize, Deserialize)]
struct PushedBranch {
    git_commit: String,
    oak_head: String,
    description: String,
}

#[derive(Debug, Serialize)]
pub struct GitPushJson {
    pub schema_version: u32,
    pub kind: &'static str,
    pub remote: String,
    pub branch: String,
    /// `false` when the remote already had everything.
    pub pushed: bool,
    pub git_commit: Option<String>,
    pub pull_request: Option<String>,
    /// `merged` or `closed`, when the pull request ended with everything
    /// that is on the branch here. No other one is opened then.
    pub pull_request_state: Option<String>,
    /// Where to open the pull request, when Oak didn't.
    pub open_pull_request_url: Option<String>,
    pub recommended_next_commands: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct GitPullJson {
    pub schema_version: u32,
    pub kind: &'static str,
    pub remote: String,
    pub branch: String,
    /// New git commits converted onto `main`.
    pub commits: usize,
    /// `main` now holds all of the branch's work, so the branch starts over
    /// from there.
    pub merged: bool,
    pub main_head: Option<String>,
    pub head_after: Option<String>,
    pub recommended_next_commands: Vec<String>,
}

/// Keep the clone at `work_tree` in step with where it came from: called
/// with the finished conversion's checkpoint, which becomes the commit list.
pub(crate) fn keep(work_tree: &Path, checkpoint: &Path) -> Result<()> {
    fs::rename(checkpoint, work_tree.join(".git").join(COMMITS_FILE))?;
    Ok(())
}

/// Give a new worktree at `target_oak` the git remote of the checkout it is
/// made from.
pub(crate) fn share(source: &RepoContext, target_oak: &Path) -> Result<()> {
    if let Some(git_dir) = git_dir_of(source) {
        fs::write(
            target_oak.join(POINTER_FILE),
            git_dir.to_string_lossy().as_bytes(),
        )?;
    }
    Ok(())
}

fn git_dir_of(ctx: &RepoContext) -> Option<PathBuf> {
    let git_dir = match fs::read_to_string(ctx.oak_dir.join(POINTER_FILE)) {
        Ok(path) => PathBuf::from(path),
        Err(_) => ctx.work_tree.join(".git"),
    };
    git_dir.join(COMMITS_FILE).is_file().then_some(git_dir)
}

/// The git remote of the checkout at `cwd`, unless it is linked to an Oak
/// repository.
pub fn of(cwd: &Path) -> Option<GitRemote> {
    let ctx = crate::resolve::resolve(cwd).ok()?;
    let git_dir = git_dir_of(&ctx)?;
    let repo = ctx.open().ok()?;
    if repo.get_metadata(MetadataKey::RepoOwner).ok()?.is_some() {
        return None;
    }
    Some(GitRemote {
        git_dir,
        work_tree: ctx.work_tree,
    })
}

/// `oak merge` and other commands that need an Oak server.
pub fn refuse(cwd: &Path, instead: &str) -> Result<()> {
    match of(cwd) {
        Some(_) => Err(OakError::InvalidArgument(format!(
            "this checkout follows a git repository, not an Oak one. {instead}"
        ))),
        None => Ok(()),
    }
}

impl GitRemote {
    fn git(&self) -> Command {
        let mut git = Command::new("git");
        git.arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            .current_dir(&self.work_tree);
        git
    }

    fn read(&self, args: &[&str]) -> Result<String> {
        let out = self.git().args(args).output().map_err(spawn_error)?;
        if !out.status.success() {
            return Err(OakError::Git(format!(
                "`git {}` failed: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    /// Run git with its messages and prompts in front of the person.
    fn show(&self, args: &[&str]) -> Result<()> {
        let status = self
            .git()
            .args(args)
            .stdout(Stdio::null())
            .status()
            .map_err(spawn_error)?;
        if status.success() {
            return Ok(());
        }
        Err(OakError::Git(format!("`git {}` failed", args[0])))
    }

    fn pipe(&self, args: &[&str], envs: &[(&str, &Path)], input: &[u8]) -> Result<String> {
        self.pipe_from(args, envs, &mut &input[..])
    }

    fn pipe_from(
        &self,
        args: &[&str],
        envs: &[(&str, &Path)],
        input: &mut dyn std::io::Read,
    ) -> Result<String> {
        let mut child = self
            .git()
            .args(args)
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(spawn_error)?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let sent = std::io::copy(input, &mut stdin).and_then(|_| stdin.flush());
        drop(stdin);
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(OakError::Git(format!("`git {}` failed", args[0])));
        }
        sent?;
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    pub fn url(&self) -> Result<String> {
        self.read(&["config", "--get", "remote.origin.url"])
    }

    /// The branch `main` follows.
    fn default_branch(&self) -> Result<String> {
        let name = self.read(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])?;
        Ok(name.trim_start_matches("origin/").to_string())
    }

    /// The git remote branches go to: git's own `remote.pushDefault`, which
    /// is how a fork is set up, or the origin.
    fn push_remote(&self) -> String {
        self.read(&["config", "--get", "remote.pushDefault"])
            .ok()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| ORIGIN.to_string())
    }

    fn commits(&self) -> Result<ImportCheckpoint> {
        ImportCheckpoint::open(&self.git_dir.join(COMMITS_FILE))
    }

    fn branches(&self) -> BTreeMap<String, PushedBranch> {
        fs::read(self.git_dir.join(BRANCHES_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Is `branch` on the remote as it is here at `head`?
    pub(crate) fn has_pushed(&self, branch: &str, head: &Hash) -> bool {
        self.branches()
            .get(branch)
            .is_some_and(|pushed| pushed.oak_head == head.as_str())
    }

    /// The head `branch` was last pushed at, by a push from here.
    pub(crate) fn pushed_head(&self, branch: &str) -> Option<String> {
        self.branches().remove(branch).map(|pushed| pushed.oak_head)
    }

    /// `oak fetch`: bring the remote's new commits onto the local `main`.
    /// Returns how many there were.
    pub fn fetch(&self) -> Result<usize> {
        let ctx = crate::resolve::resolve(&self.work_tree)?;
        let repo = SqliteRepository::open(&ctx.db_path()?)?;
        let branch = self.default_branch()?;
        self.show(&[
            "fetch",
            "--quiet",
            ORIGIN,
            &format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
        ])?;
        let tip = self.read(&["rev-parse", &format!("refs/remotes/origin/{branch}")])?;
        let mut commits = self.commits()?;
        let main = repo.get_branch_head(oak_core::DEFAULT_BRANCH)?;
        let known = main
            .as_ref()
            .and_then(|main| commits.git_commit_of(main))
            .ok_or_else(|| {
                OakError::Git(
                    "main here is not a commit of the git repository; clone it again".to_string(),
                )
            })?;
        if known == tip {
            return Ok(0);
        }
        if !self.contains(&tip, &known)? {
            return Err(OakError::Git(format!(
                "the history of {branch} was rewritten on the remote, so it no longer continues \
                 main here. Clone it again: `oak clone {}`",
                self.url()?
            )));
        }
        let new = self.read(&[
            "rev-list",
            "--topo-order",
            "--reverse",
            &tip,
            &format!("^{known}"),
        ])?;
        let new: Vec<&str> = new.lines().collect();
        convert_new_commits(&self.git_dir, &repo, &new, &mut commits)?;
        Ok(new.len())
    }

    /// Is `ancestor` in the history of `commit`?
    fn contains(&self, commit: &str, ancestor: &str) -> Result<bool> {
        let status = self
            .git()
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .status()
            .map_err(spawn_error)?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(OakError::Git("`git merge-base` failed".to_string())),
        }
    }

    /// `oak pull`: [`Self::fetch`], then merge `main` into the branch.
    pub async fn pull(&self) -> Result<GitPullJson> {
        let ctx = crate::resolve::resolve(&self.work_tree)?;
        crate::paused_pull::refuse(&ctx.oak_dir)?;
        crate::worktree_update::refuse_if_pending(&ctx.oak_dir)?;
        let branch = current_branch(&ctx)?;
        let commits = self.fetch()?;
        super::sync::sync_from_local_branch(&ctx.work_tree, oak_core::DEFAULT_BRANCH).await?;
        let merged = self.start_over_if_merged(&ctx, &branch)?;
        let repo = ctx.open()?;
        let hex = |head: Option<Hash>| head.map(|head| head.to_string());
        Ok(GitPullJson {
            schema_version: 1,
            kind: "git_pull",
            remote: crate::http::redact_url_userinfo(&self.url()?),
            main_head: hex(repo.get_branch_head(oak_core::DEFAULT_BRANCH)?),
            head_after: hex(super::commit::resolve_effective_head(
                repo.as_ref(),
                &branch,
            )?),
            branch,
            commits,
            merged,
            recommended_next_commands: vec!["oak status --json".to_string()],
        })
    }

    /// Once a pushed branch is merged, `main` holds the same files. Put the
    /// branch there, so its next change isn't sent along with the old ones.
    fn start_over_if_merged(&self, ctx: &RepoContext, branch: &str) -> Result<bool> {
        let mut branches = self.branches();
        if branches.remove(branch).is_none() {
            return Ok(false);
        }
        let repo = SqliteRepository::open(&ctx.db_path()?)?;
        let _lock = crate::workdir_lock::WorkdirLock::acquire(&ctx.oak_dir)?;
        let (Some(main), Some(head)) = (
            repo.get_branch_head(oak_core::DEFAULT_BRANCH)?,
            repo.get_branch_head(branch)?,
        ) else {
            return Ok(false);
        };
        if main == head || root_of(&repo, &main)? != root_of(&repo, &head)? {
            return Ok(false);
        }
        repo.set_branch_head(branch, &main)?;
        repo.set_head(&main)?;
        self.save_branches(&branches)?;
        Ok(true)
    }

    fn save_branches(&self, branches: &BTreeMap<String, PushedBranch>) -> Result<()> {
        crate::atomic_file::write_atomic(
            &self.git_dir.join(BRANCHES_FILE),
            serde_json::to_vec_pretty(branches)?,
        )
    }

    /// `oak push`: the branch's changes as one git commit on top of what was
    /// pushed before, or of the commit on `main` they are based on.
    pub fn push(&self, force: bool) -> Result<GitPushJson> {
        let ctx = crate::resolve::resolve(&self.work_tree)?;
        crate::paused_pull::refuse(&ctx.oak_dir)?;
        let repo = SqliteRepository::open(&ctx.db_path()?)?;
        let branch = current_branch(&ctx)?;
        let target = self.default_branch()?;
        if branch == oak_core::DEFAULT_BRANCH || branch == target {
            return Err(OakError::InvalidArgument(format!(
                "{branch} isn't pushed to directly. Move your work to a branch with \
                 `oak switch -c NAME`, then push"
            )));
        }
        let (Some(head), Some(main)) = (
            super::commit::resolve_effective_head(&repo, &branch)?,
            repo.get_branch_head(oak_core::DEFAULT_BRANCH)?,
        ) else {
            return Err(OakError::InvalidArgument("nothing to push".to_string()));
        };
        let base = super::merge::merge_base_commits(&repo, &head, &main)?
            .into_iter()
            .next()
            .ok_or_else(|| OakError::NoVerifiedCommonAncestor {
                left: branch.clone(),
                right: oak_core::DEFAULT_BRANCH.to_string(),
            })?;
        let git_base = self.commits()?.git_commit_of(&base).ok_or_else(|| {
            OakError::Git(format!("{} is not a commit of {target}", base.short()))
        })?;
        let url = self.url()?;
        let mut receipt = GitPushJson {
            schema_version: 1,
            kind: "git_push",
            remote: crate::http::redact_url_userinfo(&url),
            branch: branch.clone(),
            pushed: false,
            git_commit: None,
            pull_request: None,
            pull_request_state: None,
            open_pull_request_url: None,
            recommended_next_commands: Vec::new(),
        };
        let Some(tree) = self.write_tree(&repo, &git_base, &base, &head)? else {
            receipt.recommended_next_commands = vec!["oak commit".to_string()];
            return Ok(receipt);
        };

        let to = self.push_remote();
        let refname = format!("refs/heads/{branch}");
        let fork = (to != ORIGIN)
            .then(|| self.read(&["config", "--get", &format!("remote.{to}.url")]))
            .transpose()?
            .and_then(|url| github_repository(&url))
            .and_then(|name| name.split('/').next().map(str::to_string));
        let repository = github_repository(&url);
        let description = description(&repo, &branch)?;
        let pull_request = repository.as_deref().map(|repository| PullRequest {
            repository,
            fork: fork.as_deref(),
            branch: &branch,
            target: &target,
            description: &description,
        });
        // Nothing new since the last push, and its pull request is over: a
        // push now would only open the same one again.
        let sent = self
            .branches()
            .remove(&branch)
            .filter(|last| last.oak_head == head.as_str());
        if let (Some(pull_request), Some(sent), false) = (&pull_request, sent, force) {
            let ended = pull_request.ended(&self.work_tree, &sent.git_commit);
            if let Some(ended) = ended.unwrap_or_default() {
                let state = ended.state.to_ascii_lowercase();
                receipt.recommended_next_commands = match state.as_str() {
                    "merged" => vec!["oak pull --json".to_string()],
                    _ => vec![format!("gh pr reopen {}", ended.url)],
                };
                receipt.git_commit = Some(sent.git_commit);
                receipt.pull_request = Some(ended.url);
                receipt.pull_request_state = Some(state);
                return Ok(receipt);
            }
        }
        let there = self.read(&["ls-remote", &to, &refname])?;
        let there = there.split_whitespace().next().map(str::to_string);
        let mut branches = self.branches();
        // A branch deleted there, as after a merge, starts over. What another
        // branch of this name pushed isn't built on: that would undo it.
        let last = match branches.get(&branch) {
            Some(last)
                if there.as_deref() == Some(last.git_commit.as_str())
                    && holds(&repo, &head, &last.oak_head)? =>
            {
                Some(last.clone())
            }
            _ => None,
        };
        if let (Some(there), None, false) = (&there, &last, force) {
            return Err(OakError::Git(format!(
                "{branch} on the remote is at {}, which isn't in this branch. Use another \
                 branch name (`oak branch rename`), or replace it with `oak push --force`",
                &there[..there.len().min(10)]
            )));
        }
        let commit = match &last {
            Some(last)
                if self.read(&["rev-parse", &format!("{}^{{tree}}", last.git_commit)])? == tree
                    && self.contains(&last.git_commit, &git_base)? =>
            {
                last.git_commit.clone()
            }
            _ => {
                let mut args = vec!["commit-tree", tree.as_str(), "-F", "-"];
                if let Some(last) = &last {
                    args.extend(["-p", last.git_commit.as_str()]);
                }
                if match &last {
                    Some(last) => !self.contains(&last.git_commit, &git_base)?,
                    None => true,
                } {
                    args.extend(["-p", git_base.as_str()]);
                }
                let message = match &last {
                    Some(_) => description.lines().next().unwrap_or_default(),
                    None => description.as_str(),
                };
                self.pipe(&args, &[], message.as_bytes())?
            }
        };
        receipt.pushed = last.as_ref().is_none_or(|last| last.git_commit != commit);
        if receipt.pushed {
            let lease = format!(
                "--force-with-lease={refname}:{}",
                there.as_deref().unwrap_or_default()
            );
            self.show(&[
                "push",
                "--quiet",
                &lease,
                &to,
                &format!("{commit}:{refname}"),
            ])
            .map_err(|_| {
                OakError::Git(format!(
                    "git couldn't push {branch} to {}. If you can't write to that \
                         repository, fork it: `gh repo fork --remote --remote-name fork`, then \
                         `git config remote.pushDefault fork`",
                    crate::http::redact_url_userinfo(&url)
                ))
            })?;
        }
        receipt.git_commit = Some(commit.clone());
        let described = last.is_some_and(|last| last.description == description);
        branches.insert(
            branch.clone(),
            PushedBranch {
                git_commit: commit,
                oak_head: head.to_string(),
                description: description.clone(),
            },
        );
        self.save_branches(&branches)?;

        if let Some(pull_request) = pull_request {
            match pull_request.open_or_update(&self.work_tree, described) {
                Ok(link) => receipt.pull_request = Some(link),
                Err(why) => {
                    output::vlog(&format!("pull request: {why}"));
                    receipt.open_pull_request_url = Some(pull_request.compare_url());
                }
            }
        }
        Ok(receipt)
    }

    /// Write the git tree of the branch at `head`: the tree of `git_base`
    /// with what changed since `base`, which it was converted to. Going by
    /// the changes keeps what Oak can't hold, such as submodules. `None` when
    /// nothing changed.
    fn write_tree(
        &self,
        repo: &SqliteRepository,
        git_base: &str,
        base: &Hash,
        head: &Hash,
    ) -> Result<Option<String>> {
        let files = |commit: &Hash| -> Result<BTreeMap<String, (Hash, FileMode)>> {
            Ok(manifest_of(repo, commit)?
                .entries
                .into_iter()
                .map(|e| (e.path, (e.blob_hash, e.mode)))
                .collect())
        };
        let (before, after) = (files(base)?, files(head)?);
        let mut changes = Vec::new();
        for path in before.keys().filter(|path| !after.contains_key(*path)) {
            changes.extend(format!("0 {}\t{path}\0", "0".repeat(40)).into_bytes());
        }
        for (path, (hash, mode)) in &after {
            if before.get(path) == Some(&(hash.clone(), *mode)) {
                continue;
            }
            let content = Content::of_entry(repo, path, hash)?
                .ok_or_else(|| OakError::BlobNotFound(hash.to_string()))?;
            let filtered = format!("--path={path}");
            // `--path` runs what `git add` would: line endings, Git LFS.
            let filter = match mode {
                FileMode::Symlink => "--no-filters",
                _ => filtered.as_str(),
            };
            let id = self.pipe_from(
                &["hash-object", "-w", "--stdin", filter],
                &[],
                &mut content.reader()?,
            )?;
            let mode = super::export::git_mode(*mode);
            changes.extend(format!("{mode} {id}\t{path}\0").into_bytes());
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let scratch = tempfile::tempdir()?;
        let index = scratch.path().join("index");
        let index = [("GIT_INDEX_FILE", index.as_path())];
        self.pipe(&["read-tree", git_base], &index, b"")?;
        self.pipe(&["update-index", "-z", "--index-info"], &index, &changes)?;
        self.pipe(&["write-tree"], &index, b"").map(Some)
    }
}

fn spawn_error(e: std::io::Error) -> OakError {
    OakError::Git(format!(
        "failed to run git (is git installed and on PATH?): {e}"
    ))
}

fn current_branch(ctx: &RepoContext) -> Result<String> {
    ctx.open()?
        .get_current_branch_name()?
        .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))
}

fn root_of(repo: &SqliteRepository, commit: &Hash) -> Result<Hash> {
    let commit = repo
        .get_commit(commit)?
        .ok_or_else(|| OakError::CommitNotFound(commit.to_string()))?;
    Ok(commit.manifest_hash)
}

fn manifest_of(repo: &SqliteRepository, commit: &Hash) -> Result<oak_core::Manifest> {
    let root = root_of(repo, commit)?;
    repo.get_manifest(&root)?
        .ok_or_else(|| OakError::ManifestNotFound(root.to_string()))
}

/// Is the commit named `old` in the history of `head`?
fn holds(repo: &SqliteRepository, head: &Hash, old: &str) -> Result<bool> {
    let old = Hash(old.to_string());
    Ok(repo.get_commit(&old)?.is_some()
        && super::merge::merge_base_commits(repo, head, &old)?.contains(&old))
}

/// What the branch says of itself, without private notes, or its name.
fn description(repo: &dyn Repository, branch: &str) -> Result<String> {
    let text = repo
        .get_branch(branch)?
        .and_then(|branch| branch.description)
        .map(|text| oak_core::crypt::notes::split(&text).0.trim().to_string())
        .filter(|text| !text.is_empty());
    Ok(text.unwrap_or_else(|| branch.to_string()))
}

/// `owner/name` when `url` is a GitHub repository.
fn github_repository(url: &str) -> Option<String> {
    let rest = [
        "https://github.com/",
        "http://github.com/",
        "ssh://git@github.com/",
        "git://github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))?;
    let name = rest.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = name.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/')).then(|| name.to_string())
}

/// A pull request as `gh pr list` tells of it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Found {
    url: String,
    /// `OPEN`, `MERGED` or `CLOSED`.
    state: String,
    head_ref_oid: String,
    head_repository_owner: Option<Owner>,
}

#[derive(Deserialize)]
struct Owner {
    login: String,
}

impl Found {
    fn is_open(&self) -> bool {
        self.state == "OPEN"
    }
}

struct PullRequest<'a> {
    repository: &'a str,
    /// Who owns the fork the branch is in.
    fork: Option<&'a str>,
    branch: &'a str,
    target: &'a str,
    description: &'a str,
}

impl PullRequest<'_> {
    fn compare_url(&self) -> String {
        let head = self.head();
        format!(
            "https://github.com/{}/compare/{}...{head}?expand=1",
            self.repository, self.target
        )
    }

    fn head(&self) -> String {
        match self.fork {
            Some(owner) => format!("{owner}:{}", self.branch),
            None => self.branch.to_string(),
        }
    }

    /// The branch's pull requests on GitHub, open or not.
    fn all(&self, dir: &Path) -> Result<Vec<Found>> {
        let owner = self
            .fork
            .or_else(|| self.repository.split('/').next())
            .unwrap_or_default();
        let found = gh(
            dir,
            &[
                "pr",
                "list",
                "--repo",
                self.repository,
                "--head",
                self.branch,
                "--state",
                "all",
                "--json",
                "url,state,headRefOid,headRepositoryOwner",
            ],
            "",
        )?;
        let mut found: Vec<Found> = serde_json::from_str(&found)?;
        found.retain(|found| {
            found
                .head_repository_owner
                .as_ref()
                .is_none_or(|o| o.login.eq_ignore_ascii_case(owner))
        });
        Ok(found)
    }

    /// The pull request that ended at `git_commit`, merged rather than closed,
    /// unless one is open.
    fn ended(&self, dir: &Path, git_commit: &str) -> Result<Option<Found>> {
        let all = self.all(dir)?;
        if all.iter().any(Found::is_open) {
            return Ok(None);
        }
        Ok(all
            .into_iter()
            .filter(|one| one.head_ref_oid == git_commit)
            .max_by_key(|one| one.state == "MERGED"))
    }

    /// The link of the branch's open pull request, opening one if there is
    /// none. `described`: it already carries the description.
    fn open_or_update(&self, dir: &Path, described: bool) -> Result<String> {
        let (title, body) = match self.description.split_once('\n') {
            Some((title, body)) => (title.trim(), body.trim()),
            None => (self.description, ""),
        };
        if let Some(open) = self.all(dir)?.into_iter().find(Found::is_open) {
            if !described {
                gh(
                    dir,
                    &[
                        "pr",
                        "edit",
                        &open.url,
                        "--title",
                        title,
                        "--body-file",
                        "-",
                    ],
                    body,
                )?;
            }
            return Ok(open.url);
        }
        let said = gh(
            dir,
            &[
                "pr",
                "create",
                "--repo",
                self.repository,
                "--base",
                self.target,
                "--head",
                &self.head(),
                "--title",
                title,
                "--body-file",
                "-",
            ],
            body,
        )?;
        said.lines()
            .rev()
            .find(|line| line.starts_with("https://"))
            .map(str::to_string)
            .ok_or_else(|| OakError::Git("gh gave no link".to_string()))
    }
}

/// Run GitHub's own CLI, as the person signed in to it.
fn gh(dir: &Path, args: &[&str], input: &str) -> Result<String> {
    let failed = |why: String| OakError::Git(format!("gh: {why}"));
    let mut child = Command::new("gh")
        .args(args)
        .current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed(e.to_string()))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // A gh that doesn't read it says why on its own.
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What a person sees after a push.
pub fn report_push(receipt: &GitPushJson) {
    if receipt.git_commit.is_none() {
        output::info("Nothing to push: the branch has no committed changes");
        return;
    }
    if receipt.pushed {
        output::success(&format!("Pushed {} to {}", receipt.branch, receipt.remote));
    } else {
        output::info(&format!("{} is already pushed", receipt.branch));
    }
    if let Some(link) = &receipt.pull_request {
        match receipt.pull_request_state.as_deref() {
            Some("merged") => {
                output::item(&format!("Its pull request is merged: {link}"));
                output::item("`oak pull` brings it in");
            }
            Some(_) => {
                output::item(&format!("Its pull request was closed: {link}"));
                output::item(&format!("Open it again with `gh pr reopen {link}`"));
            }
            None => output::item(&format!("Pull request: {link}")),
        }
    } else if let Some(link) = &receipt.open_pull_request_url {
        output::item(&format!("Open a pull request: {link}"));
    }
}

/// What a person sees after a pull.
pub fn report_pull(receipt: &GitPullJson) {
    match receipt.commits {
        0 => output::info("main is up to date"),
        1 => output::success("Brought in 1 commit"),
        n => output::success(&format!("Brought in {n} commits")),
    }
    if receipt.merged {
        output::info(&format!(
            "The work on {} is merged; the branch starts over from main",
            receipt.branch
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::github_repository;

    #[test]
    fn github_urls_name_their_repository() {
        for url in [
            "https://github.com/acme/web",
            "https://github.com/acme/web.git",
            "git@github.com:acme/web.git",
            "ssh://git@github.com/acme/web/",
        ] {
            assert_eq!(github_repository(url).as_deref(), Some("acme/web"), "{url}");
        }
        for url in [
            "https://gitlab.com/acme/web",
            "../web",
            "https://github.com/acme",
        ] {
            assert_eq!(github_repository(url), None, "{url}");
        }
    }
}
