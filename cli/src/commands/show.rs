//! `oak show [COMMIT]`: a commit's description and what it changed, or with
//! `COMMIT:PATH` a file as that commit has it. Downloads what isn't stored
//! here, as the older commits a pull brings come without their files.
use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::path::{Path, PathBuf};

use oak_core::{Commit, FileChange, Hash, OakError, Repository, Result, SqliteRepository};
use serde::Serialize;

use super::diff::{self, Endpoint, RenderOptions};
use super::hydrate::{self, FetchSource};
use super::review::DiffJsonOptions;
use crate::output;
use crate::resolve::RepoContext;

pub struct Request {
    pub revision: Option<String>,
    pub paths: Vec<PathBuf>,
    pub stat: bool,
    pub name_only: bool,
    pub print: bool,
    pub json: bool,
    pub json_options: DiffJsonOptions,
}

/// The commit in `oak show --json`.
#[derive(Debug, Serialize)]
pub(crate) struct ShownCommitJson {
    hash: String,
    parent: Option<String>,
    merge_parent: Option<String>,
    branch: String,
    timestamp: String,
    author: String,
    description: Option<String>,
}

impl ShownCommitJson {
    pub(crate) fn of(commit: &Commit) -> Self {
        Self {
            hash: commit.hash.to_string(),
            parent: commit.parent_hash.as_ref().map(Hash::to_string),
            merge_parent: commit.merge_parent_hash.as_ref().map(Hash::to_string),
            branch: commit.branch_name.clone(),
            timestamp: commit.timestamp.to_rfc3339(),
            author: super::authorship::local(commit).to_string(),
            description: description(commit).map(str::to_string),
        }
    }
}

fn description(commit: &Commit) -> Option<&str> {
    commit
        .message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub fn run(cwd: &Path, request: Request) -> Result<()> {
    let ctx = crate::resolve::resolve(cwd)?;
    let revision = request.revision.as_deref().unwrap_or("HEAD");
    if let Some((commit, path)) = revision.split_once(':') {
        return show_file(cwd, &ctx, commit, path, &request);
    }
    let hash = resolve(cwd, &ctx, revision)?;
    let repo = ctx.open()?;
    let mut commit = repo
        .get_commit(&hash)?
        .ok_or_else(|| OakError::CommitNotFound(hash.to_string()))?;
    crate::crypt_state::readable_commit(repo.as_ref(), &mut commit)?;
    let base = match &commit.parent_hash {
        Some(parent) => Endpoint::Commit(parent.clone()),
        None => Endpoint::Nothing,
    };
    let endpoints = [base, Endpoint::Commit(hash)];
    if request.json {
        drop(repo);
        with_history(&ctx, &endpoints, || {
            super::review::endpoint_diff_json(
                cwd,
                &endpoints,
                &request.paths,
                None,
                None,
                request.json_options,
                Some(&commit),
            )
        })?;
        return Ok(());
    }
    diff::show_commit(
        cwd,
        &ctx,
        repo.as_ref(),
        &endpoints,
        diff::ShownCommit {
            header: header(&commit),
            paths: &request.paths,
            stat: request.stat,
            name_only: request.name_only,
            print: request.print || std::io::stdout().is_terminal(),
            options: RenderOptions {
                context: request.json_options.context,
                force_text: request.json_options.force_text,
                ..RenderOptions::default()
            },
        },
    )
}

/// The commit `revision` names: a branch's newest, or one by its hash, which
/// may be only on the server.
fn resolve(cwd: &Path, ctx: &RepoContext, revision: &str) -> Result<Hash> {
    let repo = ctx.open()?;
    if diff::resolve_revision(repo.as_ref(), revision)?.is_none() {
        super::switch::make_branch_local(cwd, revision, super::switch::FetchCopies::Missing)?;
    }
    match diff::resolve_revision(repo.as_ref(), revision)? {
        Some(Endpoint::Commit(hash)) => return Ok(hash),
        Some(Endpoint::Branch(name)) => {
            return super::commit::resolve_effective_head(repo.as_ref(), &name)?
                .ok_or(OakError::NoCommits)
        }
        Some(Endpoint::Nothing) | None => {}
    }
    if let Ok(hash) = Hash::from_hex(revision) {
        if download_commits(ctx, std::slice::from_ref(&hash))? {
            return Ok(hash);
        }
    }
    let hex = revision.len() >= 4 && revision.bytes().all(|b| b.is_ascii_hexdigit());
    Err(OakError::InvalidArgument(if hex {
        format!(
            "no commit '{revision}' is stored here. `oak fetch` brings in main's newest, \
             and a full hash is looked up on the server."
        )
    } else {
        format!("'{revision}' is not a branch or commit")
    }))
}

fn header(commit: &Commit) -> String {
    use output::colors::{DIM, RESET, YELLOW};
    let mut out = format!(
        "{YELLOW}{}{RESET} {}",
        commit.hash,
        commit.timestamp.format("%Y-%m-%d")
    );
    if commit.branch_name != oak_core::DEFAULT_BRANCH && !commit.branch_name.is_empty() {
        let _ = write!(out, " {DIM}({}){RESET}", commit.branch_name);
    }
    let author = super::authorship::local(commit);
    if !author.is_empty() {
        let _ = write!(out, " {author}");
    }
    out.push_str("\n\n");
    if let Some(text) = description(commit) {
        for line in text.lines() {
            let _ = writeln!(out, "{}", format!("  {line}").trim_end());
        }
        out.push('\n');
    }
    out
}

fn show_file(
    cwd: &Path,
    ctx: &RepoContext,
    revision: &str,
    path: &str,
    request: &Request,
) -> Result<()> {
    let revision = if revision.is_empty() {
        "HEAD"
    } else {
        revision
    };
    if request.json || request.stat || request.name_only || !request.paths.is_empty() {
        return Err(OakError::InvalidArgument(
            "`oak show COMMIT:PATH` prints one file, and takes nothing else".to_string(),
        ));
    }
    let hash = resolve(cwd, ctx, revision)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let path = crate::pathutil::repo_relative_str(&ctx.work_tree, &ctx.work_tree, path)?;
    let endpoints = [Endpoint::Commit(hash.clone())];
    let found = with_history(ctx, &endpoints, || {
        let commit = repo
            .get_commit_header(&hash)?
            .ok_or_else(|| OakError::CommitNotFound(hash.to_string()))?;
        oak_core::blame::file_at(&repo, &commit, &repo.encode_path(&path)?)
    })?;
    let Some((blob, _)) = found else {
        return Err(OakError::InvalidArgument(format!(
            "'{path}' is not a file in commit {}",
            hash.short()
        )));
    };
    download_blobs(&repo, vec![blob.clone()])?;
    let content = diff::read_blob_bytes(&repo, &blob)?;
    let mut stdout = std::io::stdout().lock();
    match stdout.write_all(&content).and_then(|()| stdout.flush()) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}

/// Run `read`, and once more with the files of `endpoints`' commits
/// downloaded if it found them missing.
pub(crate) fn with_history<T>(
    ctx: &RepoContext,
    endpoints: &[Endpoint],
    read: impl Fn() -> Result<T>,
) -> Result<T> {
    let error = match read() {
        Err(error) if super::review::is_local_merge_data_unavailable(&error) => error,
        result => return result,
    };
    let commits: Vec<Hash> = endpoints
        .iter()
        .filter_map(|endpoint| match endpoint {
            Endpoint::Commit(hash) => Some(hash.clone()),
            Endpoint::Branch(_) | Endpoint::Nothing => None,
        })
        .collect();
    if commits.is_empty() || !download_commits(ctx, &commits)? {
        return Err(error);
    }
    read()
}

/// Download `commits` with their trees. False when this repository has no
/// server to ask.
fn download_commits(ctx: &RepoContext, commits: &[Hash]) -> Result<bool> {
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let Some(source) = FetchSource::linked(&repo)? else {
        return Ok(false);
    };
    let _activity = output::activity("Downloading older commits");
    runtime()?.block_on(super::blob_fetch::ensure_commits_local(
        &repo,
        &source.remote,
        &source.owner,
        &source.name,
        source.api_key.as_deref(),
        commits,
    ))?;
    Ok(true)
}

/// Download the contents `changes` need that aren't stored here. What can't
/// be had is left for the diff to report file by file.
pub(crate) fn download_contents(ctx: &RepoContext, changes: &[FileChange]) -> Result<()> {
    let blobs = changes
        .iter()
        .flat_map(|change| [&change.old_blob_hash, &change.new_blob_hash])
        .flatten()
        .cloned()
        .collect();
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    if let Err(error) = download_blobs(&repo, blobs) {
        output::warning(&format!("some older files are missing here: {error}"));
    }
    Ok(())
}

fn download_blobs(repo: &SqliteRepository, mut blobs: Vec<Hash>) -> Result<()> {
    let known_lost = super::known_loss::load_known_lost_blobs(repo);
    blobs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    blobs.dedup();
    let mut missing = Vec::new();
    for blob in blobs {
        if !oak_core::Blob::is_empty_hash(&blob)
            && !known_lost.contains(blob.as_str())
            && !repo.has_blob(&blob)?
        {
            missing.push(blob);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let Some(source) = FetchSource::linked(repo)? else {
        return Ok(());
    };
    let _activity = output::activity("Downloading older versions");
    runtime()?.block_on(hydrate::fetch_blobs(repo, &source, &missing))?;
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Runtime::new().map_err(|error| OakError::Http(error.to_string()))
}
