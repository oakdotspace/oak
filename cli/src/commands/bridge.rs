//! `oak bridge` — keep a git repository following an Oak branch.
//!
//! `oak bridge push` appends the commits of an Oak branch (`main` unless told
//! otherwise) to a branch of a git repository, one git commit per Oak commit,
//! and pushes it to a git remote. Running it again sends only what is new.
//! Existing tools that read git (CI, deploy scripts, a forge) can then follow
//! a repository whose history is made in Oak.
//!
//! How it works:
//!
//!   - The bridge reads the local Oak store, like `oak export`, and writes
//!     commits through the same code, so the same Oak commit on the same git
//!     parent is the same git commit whoever runs the bridge, and a mirror
//!     written by the bridge has the commit ids `oak export` gives.
//!   - It keeps a bare git repository under `.oak/bridge/git` as a cache. With
//!     a remote, the cache is fetched without file contents: writing a new
//!     commit needs only the files that commit changed.
//!   - What has been mirrored is recorded in the git repository itself, under
//!     `refs/oak/bridge`: a cursor (the last Oak commit and its git commit)
//!     and the git-to-Oak commit map. The ref travels with every push, so a
//!     new checkout picks up where the last run stopped.
//!   - The bridge only ever moves the git branch forward. If the git branch
//!     holds commits the bridge didn't write, or Oak's history no longer
//!     contains the last mirrored commit, it stops and says so.
//!
//! It mirrors what the local store holds. A clone made by someone who can't
//! read every folder holds only what they can read, so that is all the git
//! repository gets.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use oak_core::{Commit, FileMode, Hash, OakError, Result};
use oak_core::{Repository, SqliteRepository};
use serde::{Deserialize, Serialize};

use super::export::{
    check_git_branch_name, file_map, git_spawn_error, reject_git_internal_paths, write_commit,
    FastImportMarks, FileMap, GitParent,
};

/// Where the bridge keeps its state in the git repository.
pub(crate) const STATE_REF: &str = "refs/oak/bridge";
/// Where Oak branches go in the git repository: Oak branch `x` is git branch
/// `oak/x`.
pub(crate) const BRANCH_PREFIX: &str = "oak/";
const BRANCH_PREFIX_REF: &str = "refs/heads/oak/";
/// The git remote name the cache uses for the mirror.
pub(crate) const REMOTE_NAME: &str = "mirror";
/// Commit pairs per map segment file. Only the last segment changes on a
/// sync, so a push sends at most one segment's worth of map.
const SEGMENT_RECORDS: usize = 16_384;
/// An Oak hash is 32 bytes.
const OAK_HASH_BYTES: usize = 32;

/// The link between this checkout and a git repository, kept in
/// `.oak/bridge/link.json` so later runs need no arguments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Link {
    /// The git remote: a URL or a path. `None` keeps the mirror in the cache
    /// only.
    pub git: Option<String>,
    pub git_branch: String,
    pub oak_branch: String,
}

/// The cursor stored in `refs/oak/bridge:cursor.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Cursor {
    version: u32,
    oak_branch: String,
    oak_head: String,
    git_branch: String,
    git_head: String,
    /// `sha1` or `sha256`: the width of the git ids in the map.
    git_object_format: String,
    /// Oak commits in the map.
    commits: u64,
}

impl Cursor {
    /// The cursor for the state as it stands, with `oak_head` mirrored as
    /// `git_head`.
    pub(crate) fn for_state(
        link: &Link,
        oak_head: &Hash,
        git_head: &str,
        cache: &GitCache,
        state: &State,
    ) -> Result<Self> {
        Ok(Cursor {
            version: 1,
            oak_branch: link.oak_branch.clone(),
            oak_head: oak_head.as_str().to_string(),
            git_branch: link.git_branch.clone(),
            git_head: git_head.to_string(),
            git_object_format: cache.object_format()?,
            commits: state.git_of.len() as u64,
        })
    }
}

/// What `oak bridge push` is asked to do.
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    /// The git remote (URL or path). `None` uses the linked one.
    pub git: Option<String>,
    /// The Oak branch to mirror. `None` uses the linked one, or `main`.
    pub branch: Option<String>,
    /// The git branch to write. `None` uses the linked one, or `main`.
    pub git_branch: Option<String>,
    /// A GitHub token for git over HTTPS and the API, from
    /// [`github_token_for`].
    pub github_token: Option<String>,
    /// Read every file of the head and check its content against git's
    /// before anything is pushed.
    pub verify: bool,
}

/// What `oak bridge push` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    pub oak_branch: String,
    pub oak_head: Hash,
    pub git_branch: String,
    pub git_head: String,
    /// Git commits written by this run.
    pub commits_written: usize,
    /// Oak commits that change no file the bridge can see: they get no git
    /// commit and map to their parent's.
    pub commits_unchanged: usize,
    /// Oak commits mirrored so far, this run included.
    pub commits_mapped: u64,
    /// Git commits that were already there and were paired with the Oak
    /// commits imported from them, on the first run against such a branch.
    pub commits_adopted: u64,
    /// With `--verify`: how many files had their content checked against
    /// git's.
    pub files_verified: Option<usize>,
    /// The git branch has commits Oak's branch doesn't have yet. Nothing was
    /// written to it; `oak bridge pull` brings them in when git leads.
    pub git_ahead: bool,
    /// Whether the two branches are at the same commit with nothing to do.
    pub up_to_date: bool,
    /// The git remote, when there is one.
    pub git: Option<String>,
    /// Whether the remote was pushed to.
    pub pushed: bool,
    /// The bare git repository the bridge keeps.
    pub cache: PathBuf,
}

impl PushOutcome {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "oak_branch": self.oak_branch,
            "oak_head": self.oak_head.as_str(),
            "git_branch": self.git_branch,
            "git_head": self.git_head,
            "commits_written": self.commits_written,
            "commits_unchanged": self.commits_unchanged,
            "commits_mapped": self.commits_mapped,
            "commits_adopted": self.commits_adopted,
            "files_verified": self.files_verified,
            "git_ahead": self.git_ahead,
            "up_to_date": self.up_to_date,
            "git": self.git,
            "pushed": self.pushed,
            "cache": self.cache.display().to_string(),
            "state_ref": STATE_REF,
            "recommended_next_commands": ["oak bridge status --json"],
        })
    }
}

/// What `oak bridge status` found, without touching the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusOutcome {
    pub linked: bool,
    pub git: Option<String>,
    pub oak_branch: String,
    pub git_branch: String,
    pub oak_head: Option<Hash>,
    /// The last mirrored pair, when anything has been mirrored.
    pub mirrored_oak_head: Option<String>,
    pub mirrored_git_head: Option<String>,
    pub commits_mapped: u64,
    /// Oak commits not yet mirrored. `None` when it can't be worked out (the
    /// reason is in `problem`).
    pub commits_pending: Option<usize>,
    pub problem: Option<String>,
    pub cache: PathBuf,
}

impl StatusOutcome {
    pub fn to_json(&self) -> serde_json::Value {
        let next: Vec<&str> = if self.linked {
            vec!["oak bridge push --json"]
        } else {
            vec![]
        };
        serde_json::json!({
            "linked": self.linked,
            "git": self.git,
            "oak_branch": self.oak_branch,
            "git_branch": self.git_branch,
            "oak_head": self.oak_head.as_ref().map(|h| h.as_str()),
            "mirrored_oak_head": self.mirrored_oak_head,
            "mirrored_git_head": self.mirrored_git_head,
            "commits_mapped": self.commits_mapped,
            "commits_pending": self.commits_pending,
            "problem": self.problem,
            "cache": self.cache.display().to_string(),
            "state_ref": STATE_REF,
            "recommended_next_commands": next,
        })
    }
}

fn bridge_dir(oak_dir: &Path) -> PathBuf {
    oak_dir.join("bridge")
}

fn read_link(oak_dir: &Path) -> Result<Option<Link>> {
    let path = bridge_dir(oak_dir).join("link.json");
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            OakError::InvalidArgument(format!("{} can't be read: {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_link(oak_dir: &Path, link: &Link) -> Result<()> {
    let dir = bridge_dir(oak_dir);
    fs::create_dir_all(&dir)?;
    let body = serde_json::to_vec_pretty(link)
        .map_err(|e| OakError::Server(format!("link.json can't be written: {e}")))?;
    crate::atomic_file::write_atomic(&dir.join("link.json"), &body)?;
    Ok(())
}

/// The Oak branch `oak bridge push` would mirror from `cwd` with these
/// options, so the caller can refresh it first.
pub fn planned_oak_branch(cwd: &Path, options: &PushOptions) -> Result<String> {
    let ctx = crate::resolve::resolve(cwd)?;
    Ok(resolve_link(&ctx.oak_dir, options)?.oak_branch)
}

fn resolve_link(oak_dir: &Path, options: &PushOptions) -> Result<Link> {
    let stored = read_link(oak_dir)?;
    Ok(Link {
        git: options
            .git
            .clone()
            .or_else(|| stored.as_ref().and_then(|l| l.git.clone())),
        git_branch: options
            .git_branch
            .clone()
            .or_else(|| stored.as_ref().map(|l| l.git_branch.clone()))
            .unwrap_or_else(|| "main".to_string()),
        oak_branch: options
            .branch
            .clone()
            .or_else(|| stored.as_ref().map(|l| l.oak_branch.clone()))
            .unwrap_or_else(|| "main".to_string()),
    })
}

/// A bare git repository the bridge owns.
pub(crate) struct GitCache {
    pub dir: PathBuf,
    /// Environment for every git run: how a GitHub token reaches git
    /// without appearing in a command line.
    pub env: Vec<(String, String)>,
}

impl GitCache {
    pub(crate) fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.dir)
            // Never wait on a terminal for credentials: a bridge run is
            // unattended, and a missing credential should be an error.
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null());
        cmd
    }

    /// Run git, returning stdout. A failure carries git's own words.
    pub(crate) fn run(&self, what: &str, args: &[&str]) -> Result<Vec<u8>> {
        let out = self
            .command()
            .args(args)
            .output()
            .map_err(git_spawn_error)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(OakError::Git(format!(
                "`git {what}` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    pub(crate) fn run_text(&self, what: &str, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run(what, args)?)
            .trim()
            .to_string())
    }

    /// Run git with `input` on stdin, returning stdout.
    fn run_with_input(&self, what: &str, args: &[&str], input: &[u8]) -> Result<String> {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(git_spawn_error)?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let written = stdin.write_all(input);
        drop(stdin);
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(OakError::Git(format!(
                "`git {what}` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        written?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// The commit a ref names, when the ref exists.
    pub(crate) fn resolve(&self, rev: &str) -> Result<Option<String>> {
        let out = self
            .command()
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("{rev}^{{commit}}"))
            .output()
            .map_err(git_spawn_error)?;
        Ok(out
            .status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
    }

    pub(crate) fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let status = self
            .command()
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(git_spawn_error)?;
        Ok(status.success())
    }

    fn object_format(&self) -> Result<String> {
        self.run_text("rev-parse", &["rev-parse", "--show-object-format"])
    }
}

/// Open the cache, creating it on first use.
fn open_cache(oak_dir: &Path, git_branch: &str) -> Result<GitCache> {
    let dir = bridge_dir(oak_dir).join("git");
    if !dir.join("HEAD").exists() {
        fs::create_dir_all(&dir)?;
        // No template: a template directory can carry hooks.
        let out = Command::new("git")
            .args(["init", "--bare", "--quiet", "--template="])
            .arg(format!("--initial-branch={git_branch}"))
            .arg("--")
            .arg(&dir)
            .output()
            .map_err(git_spawn_error)?;
        if !out.status.success() {
            return Err(OakError::Git(format!(
                "`git init` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    Ok(GitCache {
        dir,
        env: Vec::new(),
    })
}

/// Bring the mirror's branch and bridge state into the cache.
fn fetch_mirror(cache: &GitCache, url: &str, git_branch: &str) -> Result<()> {
    // Point the named remote at the URL (it may have changed).
    if cache
        .run("remote", &["remote", "set-url", REMOTE_NAME, url])
        .is_err()
    {
        cache.run("remote", &["remote", "add", REMOTE_NAME, url])?;
    }
    let branch_ref = format!("refs/heads/{git_branch}");
    let listed = cache.run_text(
        "ls-remote",
        &["ls-remote", REMOTE_NAME, &branch_ref, STATE_REF],
    )?;
    let has = |name: &str| {
        listed
            .lines()
            .any(|line| line.split('\t').nth(1) == Some(name))
    };
    let tracking = format!("refs/oak/remote/{git_branch}");
    let mut specs: Vec<String> = Vec::new();
    if has(&branch_ref) {
        specs.push(format!("+{branch_ref}:{tracking}"));
    }
    if has(STATE_REF) {
        specs.push(format!("+{STATE_REF}:{STATE_REF}"));
    }
    // The branches the bridge writes for Oak branches. The remote is the
    // truth for these: one deleted there (a merged pull request) goes here
    // too.
    specs.push(format!("+{BRANCH_PREFIX_REF}*:{BRANCH_PREFIX_REF}*"));
    // File contents aren't needed to append commits, so they aren't fetched
    // where the remote allows that. The bridge's own state is always whole.
    let mut args = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--prune",
        "--filter=blob:none",
    ];
    args.push(REMOTE_NAME);
    args.extend(specs.iter().map(String::as_str));
    cache.run("fetch", &args)?;

    if !has(&branch_ref) {
        return Ok(());
    }
    let remote_tip = cache
        .resolve(&tracking)?
        .ok_or_else(|| OakError::Git(format!("the fetched {branch_ref} can't be read")))?;
    match cache.resolve(&branch_ref)? {
        Some(local) if local == remote_tip => {}
        // The cache is ahead (an earlier push didn't finish): keep it.
        Some(local) if cache.is_ancestor(&remote_tip, &local)? => {}
        Some(local) if !cache.is_ancestor(&local, &remote_tip)? => {
            return Err(diverged(format!(
                "the git branch '{git_branch}' at {url} and the bridge's copy of it have gone separate ways ({} there, {} here)",
                short(&remote_tip),
                short(&local)
            )));
        }
        _ => {
            cache.run("update-ref", &["update-ref", &branch_ref, &remote_tip])?;
        }
    }
    Ok(())
}

pub(crate) fn short(oid: &str) -> &str {
    &oid[..oid.len().min(12)]
}

/// The error for "the two sides no longer line up". The bridge never
/// rewrites either side, so a person decides what happens next.
pub(crate) fn diverged(what: String) -> OakError {
    OakError::Git(format!(
        "{what}. The bridge only moves the git branch forward and has changed nothing. To start a new mirror, point `oak bridge push` at an empty git repository or another --git-branch."
    ))
}

/// The bridge's stored state: the cursor and the commit map.
#[derive(Default)]
pub(crate) struct State {
    pub cursor: Option<Cursor>,
    /// Oak commit to git commit, for every mirrored Oak commit.
    pub git_of: HashMap<Hash, String>,
    /// The map in the order it was written, as raw records.
    records: Vec<u8>,
    /// The git blob of every full segment already stored, by file name.
    stored_segments: Vec<(String, String)>,
    oid_bytes: usize,
    /// Oak commits known to be on the mirrored line besides the cursor's:
    /// where a pairing with existing git history started.
    anchors: HashSet<Hash>,
    /// Linked branches, from `branches.json`.
    pub branches: std::collections::BTreeMap<String, BranchState>,
}

/// What the bridge last did with one Oak branch (`branches.json` in the
/// state ref).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BranchState {
    /// The Oak head that was written to git.
    pub oak_head: String,
    /// The git commit it was written as.
    pub git_tip: String,
    /// The pull request opened for it, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<u64>,
    /// The title and body last sent to the pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The git branch, for a branch that started as a pull request in git.
    /// `None` is `oak/<name>`, which the bridge made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    let bad = || OakError::InvalidHash(s.to_string());
    if !s.len().is_multiple_of(2) {
        return Err(bad());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2).ok_or_else(bad)?, 16).map_err(|_| bad()))
        .collect()
}

fn oid_bytes_for(format: &str) -> Result<usize> {
    match format {
        "sha1" => Ok(20),
        "sha256" => Ok(32),
        other => Err(OakError::Git(format!(
            "the git repository uses object format '{other}', which the bridge doesn't know"
        ))),
    }
}

/// Read `refs/oak/bridge` from the cache.
fn read_state(cache: &GitCache) -> Result<State> {
    let format = cache.object_format()?;
    let oid_bytes = oid_bytes_for(&format)?;
    let mut state = State {
        oid_bytes,
        ..State::default()
    };
    if cache.resolve(STATE_REF)?.is_none() {
        return Ok(state);
    }
    let cursor_bytes = cache.run(
        "cat-file",
        &["cat-file", "blob", &format!("{STATE_REF}:cursor.json")],
    )?;
    let cursor: Cursor = serde_json::from_slice(&cursor_bytes)
        .map_err(|e| OakError::Git(format!("{STATE_REF}:cursor.json can't be read: {e}")))?;
    if cursor.version != 1 {
        return Err(OakError::Git(format!(
            "{STATE_REF} was written by a newer oak (version {}); upgrade oak to use this mirror",
            cursor.version
        )));
    }
    if cursor.git_object_format != format {
        return Err(OakError::Git(format!(
            "{STATE_REF} records {} git ids but the repository uses {format}",
            cursor.git_object_format
        )));
    }

    let listing = cache.run_text("ls-tree", &["ls-tree", &format!("{STATE_REF}:map")])?;
    let mut segments: Vec<(String, String)> = Vec::new();
    for line in listing.lines() {
        // "<mode> blob <oid>\t<name>"
        let (meta, name) = line
            .split_once('\t')
            .ok_or_else(|| OakError::Git(format!("unexpected ls-tree line: {line}")))?;
        let oid = meta
            .split(' ')
            .nth(2)
            .ok_or_else(|| OakError::Git(format!("unexpected ls-tree line: {line}")))?;
        segments.push((name.to_string(), oid.to_string()));
    }
    segments.sort();
    let record = oid_bytes + OAK_HASH_BYTES;
    for (name, oid) in &segments {
        let bytes = cache.run("cat-file", &["cat-file", "blob", oid])?;
        if bytes.len() % record != 0 {
            return Err(OakError::Git(format!(
                "{STATE_REF}:map/{name} is not a whole number of records"
            )));
        }
        if bytes.len() == SEGMENT_RECORDS * record {
            state.stored_segments.push((name.clone(), oid.clone()));
        }
        state.records.extend_from_slice(&bytes);
    }
    for chunk in state.records.chunks_exact(record) {
        let git = hex(&chunk[..oid_bytes]);
        let oak = Hash(hex(&chunk[oid_bytes..]));
        state.git_of.insert(oak, git);
    }
    if state.git_of.len() as u64 != cursor.commits {
        return Err(OakError::Git(format!(
            "{STATE_REF} names {} commits but its map holds {}",
            cursor.commits,
            state.git_of.len()
        )));
    }
    state.cursor = Some(cursor);
    let branches_spec = format!("{STATE_REF}:branches.json");
    let has_branches = cache
        .command()
        .args(["cat-file", "-e", &branches_spec])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(git_spawn_error)?
        .success();
    if has_branches {
        let bytes = cache.run("cat-file", &["cat-file", "blob", &branches_spec])?;
        state.branches = serde_json::from_slice(&bytes)
            .map_err(|e| OakError::Git(format!("{branches_spec} can't be read: {e}")))?;
    }
    Ok(state)
}

/// Write the cursor and the map to `refs/oak/bridge` as one parentless
/// commit. Full segments already stored are reused by id.
pub(crate) fn write_state(cache: &GitCache, state: &State, cursor: &Cursor) -> Result<()> {
    let record = state.oid_bytes + OAK_HASH_BYTES;
    let segment_bytes = SEGMENT_RECORDS * record;
    let mut map_tree = String::new();
    for (index, chunk) in state.records.chunks(segment_bytes).enumerate() {
        let name = format!("{index:06}");
        let oid = match state.stored_segments.iter().find(|(n, _)| *n == name) {
            Some((_, oid)) if chunk.len() == segment_bytes => oid.clone(),
            _ => cache.run_with_input("hash-object", &["hash-object", "-w", "--stdin"], chunk)?,
        };
        map_tree.push_str(&format!("100644 blob {oid}\t{name}\n"));
    }
    let map_oid = cache.run_with_input("mktree", &["mktree"], map_tree.as_bytes())?;
    let mut cursor_body = serde_json::to_vec_pretty(cursor)
        .map_err(|e| OakError::Server(format!("the bridge cursor can't be written: {e}")))?;
    cursor_body.push(b'\n');
    let cursor_oid = cache.run_with_input(
        "hash-object",
        &["hash-object", "-w", "--stdin"],
        &cursor_body,
    )?;
    let mut root = String::new();
    if !state.branches.is_empty() {
        let mut body = serde_json::to_vec_pretty(&state.branches).map_err(|e| {
            OakError::Server(format!("the bridge's branch list can't be written: {e}"))
        })?;
        body.push(b'\n');
        let oid = cache.run_with_input("hash-object", &["hash-object", "-w", "--stdin"], &body)?;
        root.push_str(&format!("100644 blob {oid}\tbranches.json\n"));
    }
    root.push_str(&format!(
        "100644 blob {cursor_oid}\tcursor.json\n040000 tree {map_oid}\tmap\n"
    ));
    let root_oid = cache.run_with_input("mktree", &["mktree"], root.as_bytes())?;

    // A fixed identity and date: the same state is the same commit.
    let out = cache
        .command()
        .args(["commit-tree", &root_oid, "-m", "Bridge state"])
        .env("GIT_AUTHOR_NAME", "Oak")
        .env("GIT_AUTHOR_EMAIL", "bridge@oak.local")
        .env("GIT_AUTHOR_DATE", "@0 +0000")
        .env("GIT_COMMITTER_NAME", "Oak")
        .env("GIT_COMMITTER_EMAIL", "bridge@oak.local")
        .env("GIT_COMMITTER_DATE", "@0 +0000")
        .output()
        .map_err(git_spawn_error)?;
    if !out.status.success() {
        return Err(OakError::Git(format!(
            "`git commit-tree` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
    cache.run("update-ref", &["update-ref", STATE_REF, &commit])?;
    Ok(())
}

/// The Oak commits still to mirror, parents before children.
struct Pending {
    order: Vec<Commit>,
}

/// The parents a commit is mirrored with, by the same rule `oak export`
/// uses: its first parent, and its merge parent when that is a commit of the
/// same branch (an imported git merge). A squash-merge's link to the branch it
/// merged is left out, so `main` is the straight line it is in Oak.
fn mirrored_merge_parent(repo: &SqliteRepository, commit: &Commit) -> Result<Option<Hash>> {
    let Some(merge) = &commit.merge_parent_hash else {
        return Ok(None);
    };
    Ok(repo
        .get_commit(merge)?
        .filter(|m| m.branch_name == commit.branch_name)
        .map(|m| m.hash))
}

/// Walk back from `head` to the commits already mirrored.
fn collect_pending(repo: &SqliteRepository, head: &Hash, state: &State) -> Result<Pending> {
    let needs_full_clone = |hash: &Hash| {
        OakError::InvalidArgument(format!(
            "commit {} isn't stored in this clone, so the history to mirror is incomplete. Run `oak bridge push` from a full clone (`oak clone` without --shallow).",
            hash.short()
        ))
    };

    let mut commits: HashMap<Hash, Commit> = HashMap::new();
    let mut merge_parent: HashMap<Hash, Hash> = HashMap::new();
    let mut reached_cursor = false;
    let cursor_head = state.cursor.as_ref().map(|c| c.oak_head.as_str());
    let mut stack = vec![head.clone()];
    while let Some(hash) = stack.pop() {
        if state.git_of.contains_key(&hash) {
            reached_cursor |= cursor_head == Some(hash.as_str()) || state.anchors.contains(&hash);
            continue;
        }
        if commits.contains_key(&hash) {
            continue;
        }
        let commit = repo
            .get_commit(&hash)?
            .ok_or_else(|| needs_full_clone(&hash))?;
        if let Some(parent) = &commit.parent_hash {
            stack.push(parent.clone());
        }
        if let Some(merge) = mirrored_merge_parent(repo, &commit)? {
            stack.push(merge.clone());
            merge_parent.insert(hash.clone(), merge);
        }
        commits.insert(hash, commit);
    }
    if let Some(cursor_head) = cursor_head {
        if !reached_cursor {
            return Err(diverged(format!(
                "the Oak branch's history no longer contains {}, the last commit that was mirrored (the history was replaced, or what this clone may read has changed)",
                short(cursor_head)
            )));
        }
    }

    // Parents before children: post-order from the head, first parent first.
    let mut order: Vec<Commit> = Vec::with_capacity(commits.len());
    let mut done: HashSet<Hash> = HashSet::new();
    let mut stack: Vec<(Hash, bool)> = vec![(head.clone(), false)];
    while let Some((hash, expanded)) = stack.pop() {
        if done.contains(&hash) || !commits.contains_key(&hash) {
            continue;
        }
        if expanded {
            done.insert(hash.clone());
            order.push(commits[&hash].clone());
            continue;
        }
        stack.push((hash.clone(), true));
        if let Some(m) = merge_parent.get(&hash) {
            stack.push((m.clone(), false));
        }
        if let Some(p) = &commits[&hash].parent_hash {
            stack.push((p.clone(), false));
        }
    }
    Ok(Pending { order })
}

/// What one fast-import run wrote.
struct Written {
    /// The git commit of every pending Oak commit, in order.
    pairs: Vec<(Hash, String)>,
    commits_written: usize,
    commits_unchanged: usize,
}

pub(crate) fn load_files(repo: &SqliteRepository, commit: &Commit) -> Result<FileMap> {
    let manifest = repo.get_manifest(&commit.manifest_hash)?.ok_or_else(|| {
        OakError::Server(format!(
            "the tree of commit {} isn't stored locally",
            commit.hash.short()
        ))
    })?;
    reject_git_internal_paths(&manifest)?;
    file_map(repo, &manifest, &[])
}

/// Append `pending` to `refs/heads/<git_branch>` in the cache.
fn write_pending(
    repo: &SqliteRepository,
    cache: &GitCache,
    state: &State,
    pending: &Pending,
    git_branch: &str,
) -> Result<Written> {
    let refname = format!("refs/heads/{git_branch}");
    let marks_path = cache.dir.join("oak-bridge-marks");
    let _ = fs::remove_file(&marks_path);

    let mut child = cache
        .command()
        .args(["fast-import", "--quiet", "--done"])
        .arg(format!("--export-marks={}", marks_path.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(git_spawn_error)?;
    let stdin = child.stdin.take().expect("piped stdin");

    let streamed = stream_pending(repo, state, pending, &refname, BufWriter::new(stdin));
    let out = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let (git_parent_of, commits_written, commits_unchanged) = match streamed {
        Err(OakError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            return Err(OakError::Git(format!(
                "`git fast-import` stopped: {stderr}"
            )));
        }
        Err(e) => return Err(e),
        Ok(_) if !out.status.success() => {
            // fast-import refuses to move a ref to a commit that doesn't
            // contain the ref's current one.
            if stderr.contains("does not contain") {
                return Err(diverged(format!(
                    "the git branch '{git_branch}' holds commits that didn't come from this Oak branch"
                )));
            }
            return Err(OakError::Git(format!("`git fast-import` failed: {stderr}")));
        }
        Ok(streamed) => streamed,
    };

    // ":<mark> <oid>" per line.
    let mut oid_of_mark: HashMap<u64, String> = HashMap::new();
    if commits_written > 0 {
        for line in fs::read_to_string(&marks_path)?.lines() {
            if let Some((mark, oid)) = line.split_once(' ') {
                if let Ok(mark) = mark.trim_start_matches(':').parse::<u64>() {
                    oid_of_mark.insert(mark, oid.to_string());
                }
            }
        }
    }
    let _ = fs::remove_file(&marks_path);

    let mut pairs = Vec::with_capacity(pending.order.len());
    for commit in &pending.order {
        let oid = match &git_parent_of[&commit.hash] {
            GitParent::Oid(oid) => oid.clone(),
            GitParent::Mark(mark) => oid_of_mark.get(mark).cloned().ok_or_else(|| {
                OakError::Git(format!(
                    "`git fast-import` didn't report the commit for {}",
                    commit.hash.short()
                ))
            })?,
        };
        pairs.push((commit.hash.clone(), oid));
    }
    Ok(Written {
        pairs,
        commits_written,
        commits_unchanged,
    })
}

type Streamed = (HashMap<Hash, GitParent>, usize, usize);

fn stream_pending(
    repo: &SqliteRepository,
    state: &State,
    pending: &Pending,
    refname: &str,
    mut w: impl Write,
) -> Result<Streamed> {
    // How each Oak commit is named in the stream: mirrored ones by git id,
    // new ones by mark.
    let mut git_of: HashMap<Hash, GitParent> = HashMap::new();
    let name_of = |git_of: &HashMap<Hash, GitParent>, hash: &Hash| -> Option<GitParent> {
        git_of
            .get(hash)
            .cloned()
            .or_else(|| state.git_of.get(hash).cloned().map(GitParent::Oid))
    };
    let pending_set: HashSet<&Hash> = pending.order.iter().map(|c| &c.hash).collect();

    let mut marks = FastImportMarks::default();
    // The files of the commit written last: on a straight line that is the
    // next commit's parent, so each tree is read once.
    let mut last: Option<(Hash, Arc<FileMap>)> = None;
    let mut written = 0usize;
    let mut unchanged = 0usize;

    for commit in &pending.order {
        let first = commit.parent_hash.as_ref();
        if let Some(parent) = first {
            if !pending_set.contains(parent) && !state.git_of.contains_key(parent) {
                // collect_pending walked every parent, so this is a bug.
                return Err(OakError::Server(format!(
                    "parent {} of commit {} was neither mirrored nor pending",
                    parent.short(),
                    commit.hash.short()
                )));
            }
        }
        let merge = mirrored_merge_parent(repo, commit)?;

        let parent_commit = match first {
            Some(parent) => Some(repo.get_commit(parent)?.ok_or_else(|| {
                OakError::Server(format!("commit {} isn't stored locally", parent.short()))
            })?),
            None => None,
        };

        // A commit that changes no file gets no git commit: it is its
        // parent's. That is what a commit looks like when everything it
        // changed is in a folder this clone can't read.
        if let (Some(parent), None) = (&parent_commit, &merge) {
            if parent.manifest_hash == commit.manifest_hash {
                let name = name_of(&git_of, &parent.hash).expect("parent is named");
                git_of.insert(commit.hash.clone(), name);
                unchanged += 1;
                continue;
            }
        }

        let current = Arc::new(load_files(repo, commit)?);
        let base: Arc<FileMap> = match &parent_commit {
            None => Arc::new(HashMap::new()),
            Some(parent) => match &last {
                Some((hash, files)) if *hash == parent.hash => files.clone(),
                _ => Arc::new(load_files(repo, parent)?),
            },
        };
        let mut parents: Vec<GitParent> = Vec::with_capacity(2);
        if let Some(parent) = first {
            parents.push(name_of(&git_of, parent).expect("first parent is named"));
        }
        if let Some(merge) = &merge {
            parents.push(name_of(&git_of, merge).expect("merge parent is named"));
        }
        let mark = write_commit(
            repo, &mut w, &mut marks, refname, commit, &parents, &base, &current,
        )?;
        git_of.insert(commit.hash.clone(), GitParent::Mark(mark));
        last = Some((commit.hash.clone(), current));
        written += 1;
    }
    writeln!(w, "done")?;
    w.flush()?;
    Ok((git_of, written, unchanged))
}

fn git_mode(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Regular => "100644",
        FileMode::Executable => "100755",
        FileMode::Symlink => "120000",
    }
}

/// Check that every file of the Oak commit has the same content in the git
/// commit: the git id of each Oak file's bytes must be the id git's tree
/// names. Reads every file of the Oak commit, so it is asked for
/// (`--verify`), not done on every run. Needs none of git's file contents,
/// only its trees.
pub(crate) fn verify_contents(
    repo: &SqliteRepository,
    cache: &GitCache,
    oak_commit: &Commit,
    git_commit: &str,
) -> Result<usize> {
    let files = load_files(repo, oak_commit)?;
    let kind = match cache.object_format()?.as_str() {
        "sha1" => gix::hash::Kind::Sha1,
        other => {
            return Err(OakError::Git(format!(
                "contents can't be verified in a git repository that uses {other} ids"
            )))
        }
    };
    let listing = cache.run("ls-tree", &["ls-tree", "-r", "-z", git_commit])?;
    let mut checked = 0usize;
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split(' ');
        let (Some(mode), Some(_), Some(git_id)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if mode == "160000" {
            continue;
        }
        let Some((hash, _)) = files.get(path) else {
            return Err(tree_mismatch(
                oak_commit,
                git_commit,
                &format!("'{path}' is in git only"),
            ));
        };
        let blob = repo.get_blob(hash)?.ok_or_else(|| {
            OakError::BlobNotFound(format!(
                "the content of '{path}' isn't stored locally, so it can't be verified"
            ))
        })?;
        let oak_id = gix::objs::compute_hash(kind, gix::objs::Kind::Blob, &blob.content)
            .map_err(|e| OakError::Git(format!("'{path}' couldn't be hashed: {e}")))?
            .to_string();
        if oak_id != git_id {
            return Err(tree_mismatch(
                oak_commit,
                git_commit,
                &format!("'{path}' has different content"),
            ));
        }
        checked += 1;
    }
    if checked != files.len() {
        return Err(tree_mismatch(
            oak_commit,
            git_commit,
            &format!("Oak has {} file(s) and git has {checked}", files.len()),
        ));
    }
    Ok(checked)
}

/// Check that the git commit and the Oak commit hold the same files: the same
/// paths with the same modes. Submodule entries in git are left out, since
/// Oak has none. File contents were written by this run or an earlier one
/// from the same Oak files, so they aren't read again here.
fn check_trees(
    repo: &SqliteRepository,
    cache: &GitCache,
    oak_commit: &Commit,
    git_commit: &str,
) -> Result<()> {
    let files = load_files(repo, oak_commit)?;
    let listing = cache.run("ls-tree", &["ls-tree", "-r", "-z", git_commit])?;
    let mut in_git = 0usize;
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mode = meta.split(' ').next().unwrap_or_default();
        if mode == "160000" {
            continue;
        }
        in_git += 1;
        match files.get(path) {
            Some((_, oak_mode)) if git_mode(*oak_mode) == mode => {}
            Some(_) => {
                return Err(tree_mismatch(
                    oak_commit,
                    git_commit,
                    &format!("'{path}' has a different mode"),
                ));
            }
            None => {
                return Err(tree_mismatch(
                    oak_commit,
                    git_commit,
                    &format!("'{path}' is in git only"),
                ));
            }
        }
    }
    if in_git != files.len() {
        return Err(tree_mismatch(
            oak_commit,
            git_commit,
            &format!("Oak has {} file(s) and git has {in_git}", files.len()),
        ));
    }
    Ok(())
}

fn tree_mismatch(oak_commit: &Commit, git_commit: &str, what: &str) -> OakError {
    OakError::Git(format!(
        "the mirrored trees don't match at Oak {} / git {}: {what}. Nothing was pushed. Please report this; it is a bug in the bridge.",
        oak_commit.hash.short(),
        short(git_commit)
    ))
}

/// One git commit as the pairing reads it.
struct GitCommitFacts {
    parents: Vec<String>,
    committer_time: i64,
    message: String,
}

/// Every commit reachable from `tip`, by id.
fn read_git_history(
    cache: &GitCache,
    tip: &str,
    known: Option<&str>,
) -> Result<HashMap<String, GitCommitFacts>> {
    // One NUL-terminated record per commit: id, parents, committer time,
    // then the raw message. Commits reachable from `known` are already
    // paired and aren't read again.
    let mut args = vec!["log", "-z", "--format=%H%n%P%n%ct%n%B", tip];
    let exclude = known.map(|known| format!("^{known}"));
    if let Some(exclude) = &exclude {
        args.push(exclude);
    }
    let out = cache.run("log", &args)?;
    let mut history = HashMap::new();
    for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        let mut lines = text.splitn(4, '\n');
        let (Some(oid), Some(parents), Some(time)) = (lines.next(), lines.next(), lines.next())
        else {
            continue;
        };
        let message = lines.next().unwrap_or_default();
        history.insert(
            oid.trim().to_string(),
            GitCommitFacts {
                parents: parents.split_whitespace().map(str::to_string).collect(),
                committer_time: time.trim().parse().unwrap_or(i64::MIN),
                message: message.trim().to_string(),
            },
        );
    }
    Ok(history)
}

fn same_commit(oak: &Commit, git: &GitCommitFacts) -> bool {
    if oak.timestamp.timestamp() != git.committer_time {
        return false;
    }
    match oak
        .message
        .as_deref()
        .map(|m| oak_core::crypt::notes::split(m).0.trim().to_string())
        .filter(|m| !m.is_empty())
    {
        Some(message) => message == git.message,
        // A commit with no message: imported from a git commit without one,
        // or written to git by the bridge under the name export gives it.
        None => git.message.is_empty() || git.message == format!("oak: {}", oak.hash.short()),
    }
}

/// Take up a git branch the bridge has no state for, when it is the history
/// this Oak branch was imported from.
///
/// The git tip must be a commit of the Oak branch's first-parent line (the
/// Oak commits after it are the ones still to mirror), and from there back
/// the two histories must be the same shape, commit for commit, with the same
/// times and messages, and the same files at the tip. Then every pair goes in
/// the map and the bridge carries on from the tip, leaving the git history
/// exactly as it is.
///
/// The same pairing keeps the map current when git's branch has moved ahead
/// of the last sync and Oak's has the same commits (they arrived through
/// `oak bridge pull`, or an earlier run stopped before recording them): it
/// stops at commits already in the map. Returns how many pairs were added,
/// or `None` when the histories don't match.
fn adopt_git_history(
    repo: &SqliteRepository,
    cache: &GitCache,
    head: &Hash,
    git_tip: &str,
    state: &mut State,
) -> Result<Option<usize>> {
    // Oak's head is already paired and git has only moved on from there:
    // git is ahead, and there is nothing new to pair.
    if let Some(mapped) = state.git_of.get(head) {
        if cache.is_ancestor(mapped, git_tip)? {
            return Ok(Some(0));
        }
    }
    let known = state.cursor.as_ref().map(|c| c.git_head.clone());
    let history = read_git_history(cache, git_tip, known.as_deref())?;
    let Some(tip_facts) = history.get(git_tip) else {
        return Ok(None);
    };

    // The Oak commit the git tip is: the newest on the first-parent line
    // with its time and message.
    let mut cursor = Some(head.clone());
    let mut start: Option<Commit> = None;
    while let Some(hash) = cursor {
        let Some(commit) = repo.get_commit(&hash)? else {
            break;
        };
        if same_commit(&commit, tip_facts) {
            start = Some(commit);
            break;
        }
        cursor = commit.parent_hash.clone();
    }
    // Or git is ahead: Oak's head is a commit further down git's
    // first-parent line (git leads, and its newest commits haven't been
    // brought in yet). Then the pairing starts there.
    let mut git_start = git_tip.to_string();
    let start = match start {
        Some(start) => start,
        None => {
            let Some(head_commit) = repo.get_commit(head)? else {
                return Ok(None);
            };
            let mut at = Some(git_tip.to_string());
            let mut found = None;
            while let Some(oid) = at {
                let Some(facts) = history.get(&oid) else {
                    break;
                };
                if same_commit(&head_commit, facts) {
                    found = Some(oid);
                    break;
                }
                at = facts.parents.first().cloned();
            }
            let Some(found) = found else {
                return Ok(None);
            };
            git_start = found;
            head_commit
        }
    };
    let git_tip = git_start.as_str();
    if check_trees(repo, cache, &start, git_tip).is_err() {
        return Ok(None);
    }

    let mut pairs: Vec<(Hash, String)> = Vec::new();
    let mut seen: HashMap<Hash, String> = HashMap::new();
    let mut stack: Vec<(Hash, String)> = vec![(start.hash.clone(), git_tip.to_string())];
    while let Some((oak_hash, git_oid)) = stack.pop() {
        if let Some(paired) = seen.get(&oak_hash) {
            if *paired != git_oid {
                return Ok(None);
            }
            continue;
        }
        // Already in the map: the pairing has reached known ground.
        if let Some(mapped) = state.git_of.get(&oak_hash) {
            if *mapped != git_oid {
                return Ok(None);
            }
            continue;
        }
        // An Oak clone that starts later than the git history (a shallow
        // import) pairs what it holds.
        let Some(oak) = repo.get_commit(&oak_hash)? else {
            continue;
        };
        let Some(git) = history.get(&git_oid) else {
            return Ok(None);
        };
        if !same_commit(&oak, git) {
            return Ok(None);
        }
        seen.insert(oak_hash.clone(), git_oid.clone());
        pairs.push((oak_hash, git_oid));

        match (&oak.parent_hash, git.parents.first()) {
            (Some(oak_parent), Some(git_parent)) => {
                stack.push((oak_parent.clone(), git_parent.clone()));
            }
            // Oak's history is cut here; git's goes on.
            (None, _) => {}
            (Some(_), None) => return Ok(None),
        }
        match (mirrored_merge_parent(repo, &oak)?, git.parents.get(1)) {
            (Some(oak_merge), Some(git_merge)) => stack.push((oak_merge, git_merge.clone())),
            (None, None) => {}
            // A second git parent the Oak commit doesn't have is fine only
            // where Oak's history is cut.
            (None, Some(_)) if oak.parent_hash.is_none() => {}
            _ => return Ok(None),
        }
    }

    // Parents first, like the rest of the map.
    let added = pairs.len();
    for (oak, git) in pairs.into_iter().rev() {
        state.records.extend_from_slice(&unhex(&git)?);
        state.records.extend_from_slice(&unhex(oak.as_str())?);
        state.git_of.insert(oak, git);
    }
    state.anchors.insert(start.hash.clone());
    Ok(Some(added))
}

/// The checkout, the git cache and the bridge's state, read and brought up
/// to date with what the git repository holds.
pub(crate) struct Mirror {
    pub repo: SqliteRepository,
    pub link: Link,
    pub cache: GitCache,
    pub state: State,
    /// The Oak branch's head and its commit.
    pub head: Hash,
    pub head_commit: Commit,
    /// Git commits paired with Oak commits by this run.
    pub adopted: u64,
}

pub(crate) fn open_mirror(cwd: &Path, options: &PushOptions) -> Result<Mirror> {
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let link = resolve_link(&ctx.oak_dir, options)?;
    check_git_branch_name(&link.git_branch)?;

    let head = repo.get_branch_head(&link.oak_branch)?.ok_or_else(|| {
        OakError::InvalidArgument(format!(
            "Branch '{}' has no commits to mirror",
            link.oak_branch
        ))
    })?;
    let head_commit = repo
        .get_commit(&head)?
        .ok_or_else(|| OakError::Server(format!("commit {} isn't stored locally", head.short())))?;

    let mut cache = open_cache(&ctx.oak_dir, &link.git_branch)?;
    if let Some(url) = &link.git {
        cache.env = github_git_env(url, options.github_token.as_deref());
        fetch_mirror(&cache, url, &link.git_branch)?;
    }
    let mut state = read_state(&cache)?;
    if let Some(cursor) = &state.cursor {
        if cursor.oak_branch != link.oak_branch || cursor.git_branch != link.git_branch {
            return Err(OakError::InvalidArgument(format!(
                "this git repository mirrors Oak branch '{}' as git branch '{}', not '{}' as '{}'",
                cursor.oak_branch, cursor.git_branch, link.oak_branch, link.git_branch
            )));
        }
    }
    // The link is good enough to remember once the mirror has been read.
    write_link(&ctx.oak_dir, &link)?;

    let branch_ref = format!("refs/heads/{}", link.git_branch);
    // A git branch holding commits the map doesn't have: with no state at
    // all it may be the history this Oak branch was imported from, and with
    // state it may have gained commits Oak has too. Either way they are
    // paired, never written again.
    let mut adopted = 0u64;
    if let Some(tip) = cache.resolve(&branch_ref)? {
        let recorded = state.cursor.as_ref().map(|c| c.git_head.as_str());
        if recorded != Some(tip.as_str()) {
            match adopt_git_history(&repo, &cache, &head, &tip, &mut state)? {
                Some(added) => adopted = added as u64,
                None => {
                    return Err(diverged(format!(
                        "the git branch '{}' holds commits that didn't come from this Oak branch",
                        link.git_branch
                    )));
                }
            }
        }
    }
    Ok(Mirror {
        repo,
        link,
        cache,
        state,
        head,
        head_commit,
        adopted,
    })
}

/// `oak bridge push`: append what is new on the Oak branch to the git branch
/// and push it.
pub fn push(cwd: &Path, options: &PushOptions) -> Result<PushOutcome> {
    let Mirror {
        repo,
        link,
        cache,
        mut state,
        head,
        head_commit,
        adopted,
    } = open_mirror(cwd, options)?;
    let branch_ref = format!("refs/heads/{}", link.git_branch);
    let pending = collect_pending(&repo, &head, &state)?;
    let up_to_date = pending.order.is_empty();
    let (commits_written, commits_unchanged) = if up_to_date {
        (0, 0)
    } else {
        let written = write_pending(&repo, &cache, &state, &pending, &link.git_branch)?;
        let record_start = state.records.len();
        for (oak, git) in &written.pairs {
            state.records.extend_from_slice(&unhex(git)?);
            state.records.extend_from_slice(&unhex(oak.as_str())?);
            state.git_of.insert(oak.clone(), git.clone());
        }
        debug_assert_eq!(
            state.records.len() - record_start,
            written.pairs.len() * (state.oid_bytes + OAK_HASH_BYTES)
        );
        (written.commits_written, written.commits_unchanged)
    };

    let git_head =
        state.git_of.get(&head).cloned().ok_or_else(|| {
            OakError::Server("the Oak head has no git commit after the sync".into())
        })?;
    // The git branch must now be exactly the head's commit. If it is ahead,
    // someone else's commits are on it.
    // Ahead only by commits Oak doesn't have yet is no fault: git leads, or
    // someone merged there. Nothing is written to the branch; the pairing
    // made so far is still recorded.
    let mut git_ahead = false;
    match cache.resolve(&branch_ref)? {
        Some(tip) if tip == git_head => {}
        Some(tip) if cache.is_ancestor(&git_head, &tip)? => git_ahead = true,
        Some(tip) => {
            return Err(diverged(format!(
                "the git branch '{}' is at {}, which isn't the commit of the Oak head ({})",
                link.git_branch,
                short(&tip),
                short(&git_head)
            )));
        }
        None => {
            return Err(OakError::Git(format!(
                "the git branch '{}' wasn't written",
                link.git_branch
            )));
        }
    }
    check_trees(&repo, &cache, &head_commit, &git_head)?;
    let files_verified = if options.verify {
        Some(verify_contents(&repo, &cache, &head_commit, &git_head)?)
    } else {
        None
    };

    let cursor = Cursor {
        version: 1,
        oak_branch: link.oak_branch.clone(),
        oak_head: head.as_str().to_string(),
        git_branch: link.git_branch.clone(),
        git_head: git_head.clone(),
        git_object_format: cache.object_format()?,
        commits: state.git_of.len() as u64,
    };
    if state.cursor.as_ref() != Some(&cursor) {
        write_state(&cache, &state, &cursor)?;
    }
    state.cursor = Some(cursor.clone());

    let mut pushed = false;
    if link.git.is_some() {
        // The branch moves forward only; the state ref is replaced. Both or
        // neither.
        let state_spec = format!("+{STATE_REF}:{STATE_REF}");
        let branch_spec = format!("{branch_ref}:{branch_ref}");
        // `--no-thin`: a thin pack is built against objects the remote has,
        // and in a cache without file contents git would fetch those just to
        // use them as delta bases.
        let mut args = vec!["push", "--quiet", "--atomic", "--no-thin", REMOTE_NAME];
        if !git_ahead {
            args.push(&branch_spec);
        }
        args.push(&state_spec);
        cache
            .run("push", &args)
            .map_err(|e| match e {
                OakError::Git(message)
                    if message.contains("non-fast-forward") || message.contains("fetch first") =>
                {
                    diverged(format!(
                        "the git remote's '{}' moved while the bridge was running, or holds commits that didn't come from Oak",
                        link.git_branch
                    ))
                }
                other => other,
            })?;
        pushed = true;
    }

    Ok(PushOutcome {
        oak_branch: link.oak_branch,
        oak_head: head,
        git_branch: link.git_branch,
        git_head,
        commits_written,
        commits_unchanged,
        commits_mapped: cursor.commits,
        commits_adopted: adopted,
        files_verified,
        git_ahead,
        up_to_date: up_to_date && !git_ahead,
        git: link.git,
        pushed,
        cache: cache.dir,
    })
}

/// `oak bridge status`: the link and how far the mirror is, from local
/// state only.
pub fn status(cwd: &Path) -> Result<StatusOutcome> {
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let stored = read_link(&ctx.oak_dir)?;
    let link = resolve_link(&ctx.oak_dir, &PushOptions::default())?;
    let cache_dir = bridge_dir(&ctx.oak_dir).join("git");
    let oak_head = repo.get_branch_head(&link.oak_branch)?;
    let mut outcome = StatusOutcome {
        linked: stored.is_some(),
        git: link.git.clone(),
        oak_branch: link.oak_branch.clone(),
        git_branch: link.git_branch.clone(),
        oak_head: oak_head.clone(),
        mirrored_oak_head: None,
        mirrored_git_head: None,
        commits_mapped: 0,
        commits_pending: None,
        problem: None,
        cache: cache_dir.clone(),
    };
    if stored.is_none() || !cache_dir.join("HEAD").exists() {
        return Ok(outcome);
    }
    let cache = GitCache {
        dir: cache_dir,
        env: Vec::new(),
    };
    let state = read_state(&cache)?;
    if let Some(cursor) = &state.cursor {
        outcome.mirrored_oak_head = Some(cursor.oak_head.clone());
        outcome.mirrored_git_head = Some(cursor.git_head.clone());
        outcome.commits_mapped = cursor.commits;
    }
    if let Some(head) = &oak_head {
        match collect_pending(&repo, head, &state) {
            Ok(pending) => outcome.commits_pending = Some(pending.order.len()),
            Err(e) => outcome.problem = Some(e.to_string()),
        }
    }
    Ok(outcome)
}

/// `oak bridge lead`: show, set or remove a repository's git link on the
/// server. Returns the link as the server describes it.
pub async fn lead(
    remote: &str,
    repo: &str,
    leader: Option<&str>,
    git: Option<&str>,
    git_branch: Option<&str>,
    hosted: Option<bool>,
) -> Result<serde_json::Value> {
    let (owner, name) = super::parse_owner_repo(repo).map_err(|err| {
        OakError::InvalidArgument(format!(
            "Invalid --repo value '{repo}'. Use ORG/REPO. {err}"
        ))
    })?;
    let remote = remote.trim_end_matches('/');
    let url = format!("{remote}/api/{owner}/{name}/git-link");
    let api_key = super::credentials::effective_token(remote);
    let client = crate::http::api_client();
    let with_auth = |request: reqwest::RequestBuilder| match &api_key {
        Some(key) => request.header("authorization", format!("Bearer {key}")),
        None => request,
    };
    let read = |response: reqwest::Response| async move {
        if !response.status().is_success() {
            return Err(crate::http::server_error(response).await);
        }
        response
            .json::<serde_json::Value>()
            .await
            .map_err(|e| OakError::Http(e.to_string()))
    };
    let send = |request: reqwest::RequestBuilder| async move {
        request
            .send()
            .await
            .map_err(|e| OakError::Http(e.to_string()))
    };

    let current = read(send(with_auth(client.get(&url))).await?).await?;
    // Hosting can be changed on its own, keeping the leader.
    let leader = match (leader, hosted) {
        (Some(leader), _) => leader.to_string(),
        (None, None) => return Ok(current),
        (None, Some(_)) => current["leader"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                OakError::InvalidArgument(
                    "this repository has no git link yet; say which side leads: `oak bridge lead git|oak --git <GIT_URL>`"
                        .to_string(),
                )
            })?,
    };
    let leader = leader.as_str();
    if leader == "off" {
        return read(send(with_auth(client.delete(&url))).await?).await;
    }
    // The URL and branch stay as they are unless given.
    let git_url = git
        .map(str::to_string)
        .or_else(|| current["git_url"].as_str().map(str::to_string))
        .ok_or_else(|| {
            OakError::InvalidArgument(
                "this repository has no git link yet; pass the git repository with --git <GIT_URL>"
                    .to_string(),
            )
        })?;
    let git_branch = git_branch
        .map(str::to_string)
        .or_else(|| current["git_branch"].as_str().map(str::to_string))
        .unwrap_or_else(|| "main".to_string());
    let mut body = serde_json::json!({
        "git_url": git_url,
        "git_branch": git_branch,
        "leader": leader,
    });
    if let Some(hosted) = hosted {
        body["hosted"] = serde_json::json!(hosted);
    }
    read(send(with_auth(client.put(&url)).json(&body)).await?).await
}

/// Reword a failed `oak bridge pull`: the work is import's, so its errors
/// name `oak import`, and a refusal to move `main` usually means the
/// repository isn't following git.
pub fn pull_error(error: OakError, repo: &str) -> OakError {
    let reword = |detail: String| {
        let detail = detail.replace("The import stopped before", "The run stopped before");
        let detail = detail.replace(
            "Run the same `oak import` again to resume",
            "Run the same command again to carry on",
        );
        if detail.contains("403") {
            format!(
                "{detail}. The server takes git's commits onto main only while git leads it and only from an organization owner or admin: see `oak bridge lead --repo {repo}`"
            )
        } else {
            detail
        }
    };
    match error {
        OakError::Server(detail) => OakError::Server(reword(detail)),
        OakError::Http(detail) => OakError::Http(reword(detail)),
        OakError::InvalidArgument(detail) => OakError::InvalidArgument(reword(detail)),
        other => other,
    }
}

/// A GitHub token from the environment, for the API and for git over HTTPS.
fn github_env_token() -> Option<String> {
    ["OAK_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// The GitHub API's address.
pub(crate) fn github_api() -> String {
    std::env::var("OAK_GITHUB_API_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://api.github.com".to_string())
}

/// The GitHub token this run uses for the linked repository, if any: a
/// token from the environment, or one made for a GitHub App
/// (`OAK_GITHUB_APP_ID` and `OAK_GITHUB_APP_KEY`, the app's id and the path
/// of its private key) installed on the repository. An app's token lasts an
/// hour and is never stored.
pub async fn github_token_for(cwd: &Path, options: &PushOptions) -> Result<Option<String>> {
    let ctx = crate::resolve::resolve(cwd)?;
    let link = resolve_link(&ctx.oak_dir, options)?;
    github_token_for_url(link.git.as_deref()).await
}

/// [`github_token_for`], for a git URL.
pub async fn github_token_for_url(git_url: Option<&str>) -> Result<Option<String>> {
    if let Some(token) = github_env_token() {
        return Ok(Some(token));
    }
    let app_id = std::env::var("OAK_GITHUB_APP_ID")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let key_path = std::env::var("OAK_GITHUB_APP_KEY")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let (app_id, key_path) = match (app_id, key_path) {
        (Some(app_id), Some(key_path)) => (app_id, key_path),
        (None, None) => return Ok(None),
        _ => {
            return Err(OakError::InvalidArgument(
                "set both OAK_GITHUB_APP_ID and OAK_GITHUB_APP_KEY (the path of the app's private key), or neither"
                    .to_string(),
            ))
        }
    };
    let Some(repo) = git_url.and_then(github_repo) else {
        return Ok(None);
    };
    let pem = fs::read_to_string(&key_path).map_err(|e| {
        OakError::InvalidArgument(format!(
            "OAK_GITHUB_APP_KEY ({key_path}) can't be read: {e}"
        ))
    })?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let jwt = github_app_jwt(&app_id, &pem, now)?;

    let api = github_api();
    let client = reqwest::Client::builder()
        .user_agent("oak-cli")
        .build()
        .map_err(|e| OakError::Http(e.to_string()))?;
    let call = |request: reqwest::RequestBuilder| async {
        let response = request
            .header("authorization", format!("Bearer {jwt}"))
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .send()
            .await
            .map_err(|e| OakError::Http(format!("GitHub couldn't be reached: {e}")))?;
        let status = response.status().as_u16();
        let body = response
            .json::<serde_json::Value>()
            .await
            .unwrap_or(serde_json::Value::Null);
        Ok::<_, OakError>((status, body))
    };
    let (status, body) = call(client.get(format!("{api}/repos/{repo}/installation"))).await?;
    let Some(installation) = body["id"].as_u64().filter(|_| status == 200) else {
        return Err(OakError::Server(format!(
            "the GitHub App {app_id} isn't installed on {repo}, or its key was refused ({status} {})",
            body["message"].as_str().unwrap_or("no message")
        )));
    };
    // Only this repository: an installation can cover many, and a run
    // should never hold a token for the others.
    let name = repo.rsplit('/').next().unwrap_or_default();
    let (status, body) = call(
        client
            .post(format!(
                "{api}/app/installations/{installation}/access_tokens"
            ))
            .json(&serde_json::json!({ "repositories": [name] })),
    )
    .await?;
    match body["token"].as_str() {
        Some(token) if status == 201 => Ok(Some(token.to_string())),
        _ => Err(OakError::Server(format!(
            "GitHub didn't give the app a token for {repo} ({status} {})",
            body["message"].as_str().unwrap_or("no message")
        ))),
    }
}

fn base64url(input: &[u8]) -> String {
    base64(input)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u8;
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The token a GitHub App signs in with: a JWT naming the app, good for a
/// few minutes, signed with the app's RSA key (RS256).
fn github_app_jwt(app_id: &str, pem: &str, now: u64) -> Result<String> {
    let bad_key = |why: &str| {
        OakError::InvalidArgument(format!(
            "the GitHub App's private key can't be used ({why}); it should be the .pem file GitHub gave you"
        ))
    };
    let pkcs8 = pem.contains("BEGIN PRIVATE KEY");
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = unbase64(&body).ok_or_else(|| bad_key("it isn't a PEM file"))?;
    let key = if pkcs8 {
        ring::signature::RsaKeyPair::from_pkcs8(&der)
    } else {
        ring::signature::RsaKeyPair::from_der(&der)
    }
    .map_err(|e| bad_key(&e.to_string()))?;

    let header = base64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    // Issued a minute ago, in case this clock runs ahead of GitHub's.
    let claims = serde_json::json!({
        "iat": now.saturating_sub(60),
        "exp": now + 540,
        "iss": app_id,
    });
    let signing_input = format!("{header}.{}", base64url(claims.to_string().as_bytes()));
    let mut signature = vec![0u8; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut signature,
    )
    .map_err(|_| bad_key("signing failed"))?;
    Ok(format!("{signing_input}.{}", base64url(&signature)))
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// `owner/name` for the GitHub API. A github.com URL names it. With
/// `OAK_GITHUB_API_URL` set (GitHub Enterprise Server, or a test), any git
/// URL does, by its last two path segments.
pub(crate) fn github_repo(url: &str) -> Option<String> {
    if let Some(repo) = github_dot_com_repo(url) {
        return Some(repo);
    }
    std::env::var("OAK_GITHUB_API_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    let path = url.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut segments = path.rsplit(['/', ':']);
    let name = segments.next().filter(|s| !s.is_empty())?;
    let owner = segments.next().filter(|s| !s.is_empty())?;
    Some(format!("{owner}/{name}"))
}

/// `owner/name` when `url` is a github.com repository.
fn github_dot_com_repo(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, name) = rest.split_once('/')?;
    // GitHub's own characters only, so the name can't reshape an API path.
    let owner_ok = !owner.is_empty()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let name_ok = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    (owner_ok && name_ok).then(|| format!("{owner}/{name}"))
}

/// The environment that lets git use a GitHub token for an HTTPS GitHub
/// remote. The token travels in git's configuration environment, never on
/// a command line or in the cache's config file.
fn github_git_env(url: &str, token: Option<&str>) -> Vec<(String, String)> {
    if !url.starts_with("https://github.com/") {
        return Vec::new();
    }
    let Some(token) = token else {
        return Vec::new();
    };
    let credential = base64(format!("x-access-token:{token}").as_bytes());
    vec![
        ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
        (
            "GIT_CONFIG_KEY_0".to_string(),
            "http.https://github.com/.extraheader".to_string(),
        ),
        (
            "GIT_CONFIG_VALUE_0".to_string(),
            format!("AUTHORIZATION: basic {credential}"),
        ),
    ]
}

/// Write one commit on `refname` in the cache: `commit`'s files as changes
/// to `base`, on `parents` (git ids). Returns the new git commit.
pub(crate) fn write_one_commit(
    repo: &SqliteRepository,
    cache: &GitCache,
    refname: &str,
    commit: &Commit,
    parents: &[String],
    base: &FileMap,
    current: &FileMap,
) -> Result<String> {
    let marks_path = cache.dir.join("oak-bridge-marks");
    let _ = fs::remove_file(&marks_path);
    let mut child = cache
        .command()
        .args(["fast-import", "--quiet", "--done"])
        .arg(format!("--export-marks={}", marks_path.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(git_spawn_error)?;
    let mut w = BufWriter::new(child.stdin.take().expect("piped stdin"));
    let parents: Vec<GitParent> = parents.iter().cloned().map(GitParent::Oid).collect();
    let mut marks = FastImportMarks::default();
    let written = write_commit(
        repo, &mut w, &mut marks, refname, commit, &parents, base, current,
    )
    .and_then(|mark| {
        writeln!(w, "done")?;
        w.flush()?;
        Ok(mark)
    });
    drop(w);
    let out = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let mark = match written {
        Err(OakError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            return Err(OakError::Git(format!(
                "`git fast-import` stopped: {stderr}"
            )));
        }
        Err(e) => return Err(e),
        Ok(_) if !out.status.success() => {
            return Err(OakError::Git(format!("`git fast-import` failed: {stderr}")));
        }
        Ok(mark) => mark,
    };
    let marks_text = fs::read_to_string(&marks_path)?;
    let _ = fs::remove_file(&marks_path);
    marks_text
        .lines()
        .find_map(|line| {
            let (m, oid) = line.split_once(' ')?;
            (m.trim_start_matches(':').parse::<u64>().ok()? == mark).then(|| oid.to_string())
        })
        .ok_or_else(|| OakError::Git("`git fast-import` didn't report the commit".to_string()))
}

/// Get a git repository ready for `oak bridge pull`.
///
/// With `git_url`, the mirror at `path` is made if it isn't there and
/// fetched if it is, signed in to GitHub the way the rest of the bridge is.
///
/// With `map_from` (a checkout `oak bridge push` has run in) and no commit
/// map of its own yet, the run's map is written from that checkout's bridge
/// state. That is what lets a run start on a machine that didn't do the
/// import: the pairs are the same ones, kept in the git repository.
pub async fn prepare_pull(
    path: &Path,
    git_url: Option<&str>,
    map_from: Option<&Path>,
    scratch: &Path,
) -> Result<()> {
    if let Some(url) = git_url {
        let token = github_token_for_url(Some(url)).await?;
        let env = github_git_env(url, token.as_deref());
        let run = |args: &[&str], cwd: Option<&Path>| -> Result<()> {
            let mut cmd = Command::new("git");
            if let Some(cwd) = cwd {
                cmd.arg("-C").arg(cwd);
            }
            let out = cmd
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .stdin(Stdio::null())
                .output()
                .map_err(git_spawn_error)?;
            if out.status.success() {
                Ok(())
            } else {
                Err(OakError::Git(format!(
                    "`git {}` failed: {}",
                    args.first().copied().unwrap_or_default(),
                    String::from_utf8_lossy(&out.stderr).trim()
                )))
            }
        };
        if path.join("HEAD").exists() || path.join(".git").exists() {
            run(&["remote", "set-url", "origin", url], Some(path))?;
            run(&["fetch", "--quiet", "--prune", "origin"], Some(path))?;
        } else {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let dest = path.to_string_lossy();
            run(&["clone", "--quiet", "--mirror", url, dest.as_ref()], None)?;
        }
    }

    if let Some(checkout) = map_from {
        let kept = super::import::commit_map_path(scratch);
        if !kept.exists() && !scratch.join("import.json").exists() {
            let ctx = crate::resolve::resolve(checkout)?;
            let cache_dir = bridge_dir(&ctx.oak_dir).join("git");
            if cache_dir.join("HEAD").exists() {
                let cache = GitCache {
                    dir: cache_dir,
                    env: Vec::new(),
                };
                let state = read_state(&cache)?;
                let record = state.oid_bytes + OAK_HASH_BYTES;
                let mut lines = String::with_capacity(state.records.len() * 2 + 64);
                for chunk in state.records.chunks_exact(record) {
                    lines.push_str(&hex(&chunk[..state.oid_bytes]));
                    lines.push(' ');
                    lines.push_str(&hex(&chunk[state.oid_bytes..]));
                    lines.push('\n');
                }
                if !lines.is_empty() {
                    if let Some(parent) = kept.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    crate::atomic_file::write_atomic(&kept, lines.as_bytes())?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"x-access-token:abc"), "eC1hY2Nlc3MtdG9rZW46YWJj");
    }

    #[test]
    fn base64_round_trips() {
        for input in [&b""[..], b"f", b"fo", b"foo", b"\x00\xff\x10 binary"] {
            assert_eq!(unbase64(&base64(input)).as_deref(), Some(input));
        }
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(unbase64("not base64!"), None);
    }

    /// The app's sign-in token is three base64url parts, names the app, and
    /// carries a signature its own public key accepts.
    #[cfg(unix)]
    #[test]
    fn a_github_app_jwt_is_signed_with_the_apps_key() {
        let key = std::process::Command::new("openssl")
            .args(["genrsa", "2048"])
            .output();
        let Ok(key) = key else {
            eprintln!("openssl isn't installed; skipping");
            return;
        };
        assert!(key.status.success());
        let pem = String::from_utf8(key.stdout).unwrap();
        let jwt = github_app_jwt("12345", &pem, 1_700_000_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let unurl = |part: &str| unbase64(&part.replace('-', "+").replace('_', "/")).unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&unurl(parts[1])).unwrap();
        assert_eq!(claims["iss"], "12345");
        assert_eq!(claims["iat"], 1_699_999_940u64);
        assert_eq!(claims["exp"], 1_700_000_540u64);

        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = unbase64(&body).unwrap();
        let pair = if pem.contains("BEGIN PRIVATE KEY") {
            ring::signature::RsaKeyPair::from_pkcs8(&der)
        } else {
            ring::signature::RsaKeyPair::from_der(&der)
        }
        .unwrap();
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            pair.public().as_ref().to_vec(),
        );
        public
            .verify(
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &unurl(parts[2]),
            )
            .expect("the signature verifies");

        assert!(github_app_jwt("12345", "not a key", 0).is_err());
    }

    #[test]
    fn github_repositories_are_recognised_from_their_urls() {
        for url in [
            "https://github.com/acme/web.git",
            "https://github.com/acme/web",
            "git@github.com:acme/web.git",
            "ssh://git@github.com/acme/web.git",
        ] {
            assert_eq!(
                github_dot_com_repo(url).as_deref(),
                Some("acme/web"),
                "{url}"
            );
        }
        for url in [
            "https://gitlab.com/acme/web.git",
            "/srv/git/web.git",
            "https://github.com/acme",
            "https://github.com/acme/web/tree/main",
            "https://github.com/acme/..",
            "https://github.com/acme/web%2F..%2F..%2Fother",
            "https://github.com/acme/web?x",
        ] {
            assert_eq!(github_dot_com_repo(url), None, "{url}");
        }
    }
}
