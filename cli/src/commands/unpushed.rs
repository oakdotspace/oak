//! What a checkout holds that the server doesn't: asked before deleting one.
//!
//! Every local branch counts, not only the one checked out, and so does a
//! detached HEAD no branch reaches. The question is always "does the server
//! have this commit", never "does the branch match", so a branch that was
//! pushed and then squash-merged, moved on or closed there has nothing to
//! lose.

use std::collections::HashSet;
use std::path::PathBuf;

use oak_core::{Hash, MetadataKey, OakError, Repository, Result, SqliteRepository};
use serde::Deserialize;

/// The most hashes one `commits/info` request may ask about.
const HASHES_PER_REQUEST: usize = 256;

/// A local branch, or a detached HEAD (`branch: None`), with commits of its
/// own.
#[derive(Debug, Clone)]
pub(crate) struct LocalWork {
    pub branch: Option<String>,
    pub head: Hash,
    /// The commits made on it (or on a branch it is stacked on), newest first.
    commits: Vec<Hash>,
}

/// Commits the server doesn't have.
#[derive(Debug)]
pub(crate) struct Unpushed {
    pub branch: Option<String>,
    pub head: Hash,
    pub commits: usize,
}

/// Every local branch with commits of its own, and a detached HEAD that is on
/// none of them. `main` is left out: only the server makes commits there.
pub(crate) fn local_work(repo: &dyn Repository) -> Result<Vec<LocalWork>> {
    let mut work = Vec::new();
    let mut reached = HashSet::new();
    for row in repo.list_branches_isolated()? {
        // A row whose other columns don't decode still has commits to keep.
        let name = match row {
            Ok(branch) => branch.name,
            Err(unreadable) => unreadable.name,
        };
        if name == oak_core::DEFAULT_BRANCH {
            continue;
        }
        let Some(head) = repo.get_branch_head(&name)? else {
            continue;
        };
        let commits = own_commits(repo, &head)?;
        reached.extend(commits.iter().cloned());
        if !commits.is_empty() {
            work.push(LocalWork {
                branch: Some(name),
                head,
                commits,
            });
        }
    }
    if repo.get_current_branch_name()?.is_none() {
        if let Some(head) = repo.get_head()?.filter(|head| !reached.contains(head)) {
            let commits = own_commits(repo, &head)?;
            if !commits.is_empty() {
                work.push(LocalWork {
                    branch: None,
                    head,
                    commits,
                });
            }
        }
    }
    Ok(work)
}

/// The commits from `head` back to `main`, newest first.
fn own_commits(repo: &dyn Repository, head: &Hash) -> Result<Vec<Hash>> {
    let mut commits = Vec::new();
    let mut seen = HashSet::new();
    let mut next = Some(head.clone());
    while let Some(hash) = next {
        let Some(links) = repo.get_commit_links(&hash)? else {
            break;
        };
        if links.branch_name == oak_core::DEFAULT_BRANCH || !seen.insert(hash.clone()) {
            break;
        }
        commits.push(hash);
        next = links.parent_hash;
    }
    Ok(commits)
}

/// Leave out what another checkout still has on a branch. A worktree's store
/// starts as a copy of the one it was made from, so it holds that checkout's
/// unpushed branches too, and deleting the copy loses nothing.
pub(crate) fn not_held_in(work: Vec<LocalWork>, checkouts: &[PathBuf]) -> Vec<LocalWork> {
    let mut left = work;
    for checkout in checkouts {
        if left.is_empty() {
            break;
        }
        // One that can't be read vouches for nothing.
        let held: HashSet<Hash> =
            SqliteRepository::open_read_only(&checkout.join(".oak").join("oak.db"))
                .and_then(|repo| local_work(&repo))
                .unwrap_or_default()
                .into_iter()
                .flat_map(|work| work.commits)
                .collect();
        left.retain(|work| !held.contains(&work.head));
    }
    left
}

/// The commits in `work` the server doesn't have. An error means it couldn't
/// be asked.
pub(crate) async fn not_on_server(
    repo: &dyn Repository,
    work: &[LocalWork],
) -> Result<Vec<Unpushed>> {
    if work.is_empty() {
        return Ok(Vec::new());
    }
    let server = Server::of(repo)?;
    let heads: Vec<Hash> = work.iter().map(|work| work.head.clone()).collect();
    let answer = server.known(&heads).await;
    let mut unpushed = Vec::new();
    for work in work {
        if matches!(&answer, Ok(known) if known.contains(work.head.as_str())) {
            continue;
        }
        // The server can hold a branch at this very commit and still not list
        // the commit to someone who can't read every folder in it.
        match &work.branch {
            Some(branch) => {
                if server.branch_head(branch).await?.as_ref() == Some(&work.head) {
                    continue;
                }
            }
            None => {
                if let Err(error) = &answer {
                    return Err(OakError::Server(error.to_string()));
                }
            }
        }
        unpushed.push(Unpushed {
            branch: work.branch.clone(),
            head: work.head.clone(),
            commits: server.count_unknown(&work.commits).await,
        });
    }
    Ok(unpushed)
}

/// Does the server know the commit `hash`, as it serves the repo here?
pub(crate) async fn on_server(repo: &dyn Repository, hash: &Hash) -> Result<bool> {
    let known = Server::of(repo)?.known(std::slice::from_ref(hash)).await?;
    Ok(known.contains(hash.as_str()))
}

struct Server {
    client: reqwest::Client,
    remote: String,
    endpoint: String,
    token: Option<String>,
}

#[derive(Deserialize)]
struct KnownCommits {
    commits: Vec<KnownCommit>,
}

#[derive(Deserialize)]
struct KnownCommit {
    hash: String,
}

impl Server {
    fn of(repo: &dyn Repository) -> Result<Self> {
        let remote = repo
            .get_metadata(MetadataKey::RemoteUrl)?
            .and_then(|url| super::push::normalize_remote_url(&url))
            .ok_or(OakError::RemoteNotConfigured)?;
        let (owner, name) = super::read_repo_identity(repo)?;
        let token = super::credentials::effective_token_for_repository(&remote, repo);
        Ok(Self {
            client: crate::http::api_client(),
            remote,
            endpoint: format!("{owner}/{name}"),
            token,
        })
    }

    async fn branch_head(&self, branch: &str) -> Result<Option<Hash>> {
        super::push::fetch_remote_branch_head(
            &self.client,
            &self.remote,
            &self.endpoint,
            branch,
            self.token.as_deref(),
        )
        .await
    }

    /// Which of `hashes` the server has.
    async fn known(&self, hashes: &[Hash]) -> Result<HashSet<String>> {
        let mut known = HashSet::new();
        for hashes in hashes.chunks(HASHES_PER_REQUEST) {
            let mut request = self
                .client
                .post(format!(
                    "{}/api/{}/commits/info",
                    self.remote, self.endpoint
                ))
                .json(&oak_core::protocol::CommitInfoRequest {
                    hashes: hashes.iter().map(ToString::to_string).collect(),
                    metadata_only: true,
                });
            if let Some(token) = &self.token {
                request = request.bearer_auth(token);
            }
            let response = request
                .send()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            if !response.status().is_success() {
                return Err(crate::http::server_error(response).await);
            }
            let answer: KnownCommits = response
                .json()
                .await
                .map_err(|e| OakError::Http(e.to_string()))?;
            known.extend(answer.commits.into_iter().map(|commit| commit.hash));
        }
        Ok(known)
    }

    /// How many of `commits` (newest first) the server doesn't have. It has
    /// every ancestor of a commit it has, so counting stops at the first.
    async fn count_unknown(&self, commits: &[Hash]) -> usize {
        let mut counted = 0;
        for chunk in commits.chunks(HASHES_PER_REQUEST) {
            let Ok(known) = self.known(chunk).await else {
                return commits.len();
            };
            match chunk.iter().position(|hash| known.contains(hash.as_str())) {
                Some(at) => return counted + at,
                None => counted += chunk.len(),
            }
        }
        counted
    }
}

/// `'fix-login' (2 commits), 'draft' (1 commit)`.
pub(crate) fn describe(unpushed: &[Unpushed]) -> String {
    let named: Vec<String> = unpushed
        .iter()
        .map(|work| {
            let name = match &work.branch {
                Some(branch) => format!("'{branch}'"),
                None => format!("no branch at {}", work.head.short()),
            };
            let s = if work.commits == 1 { "" } else { "s" };
            format!("{name} ({} commit{s})", work.commits)
        })
        .collect();
    named.join(", ")
}
