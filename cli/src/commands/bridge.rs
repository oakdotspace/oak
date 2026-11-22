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
const STATE_REF: &str = "refs/oak/bridge";
/// The git remote name the cache uses for the mirror.
const REMOTE_NAME: &str = "mirror";
/// Commit pairs per map segment file. Only the last segment changes on a
/// sync, so a push sends at most one segment's worth of map.
const SEGMENT_RECORDS: usize = 16_384;
/// An Oak hash is 32 bytes.
const OAK_HASH_BYTES: usize = 32;

/// The link between this checkout and a git repository, kept in
/// `.oak/bridge/link.json` so later runs need no arguments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Link {
    /// The git remote: a URL or a path. `None` keeps the mirror in the cache
    /// only.
    git: Option<String>,
    git_branch: String,
    oak_branch: String,
}

/// The cursor stored in `refs/oak/bridge:cursor.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Cursor {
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

/// What `oak bridge push` is asked to do.
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    /// The git remote (URL or path). `None` uses the linked one.
    pub git: Option<String>,
    /// The Oak branch to mirror. `None` uses the linked one, or `main`.
    pub branch: Option<String>,
    /// The git branch to write. `None` uses the linked one, or `main`.
    pub git_branch: Option<String>,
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
    /// Whether this run found nothing new to write.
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
struct GitCache {
    dir: PathBuf,
}

impl GitCache {
    fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.dir)
            // Never wait on a terminal for credentials: a bridge run is
            // unattended, and a missing credential should be an error.
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        cmd
    }

    /// Run git, returning stdout. A failure carries git's own words.
    fn run(&self, what: &str, args: &[&str]) -> Result<Vec<u8>> {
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

    fn run_text(&self, what: &str, args: &[&str]) -> Result<String> {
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
    fn resolve(&self, rev: &str) -> Result<Option<String>> {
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

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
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
    Ok(GitCache { dir })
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
    if specs.is_empty() {
        return Ok(());
    }
    // File contents aren't needed to append commits, so they aren't fetched
    // where the remote allows that. The bridge's own state is always whole.
    let mut args = vec!["fetch", "--quiet", "--no-tags", "--filter=blob:none"];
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

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(12)]
}

/// The error for "the two sides no longer line up". The bridge never
/// rewrites either side, so a person decides what happens next.
fn diverged(what: String) -> OakError {
    OakError::Git(format!(
        "{what}. The bridge only moves the git branch forward and has changed nothing. To start a new mirror, point `oak bridge push` at an empty git repository or another --git-branch."
    ))
}

/// The bridge's stored state: the cursor and the commit map.
#[derive(Default)]
struct State {
    cursor: Option<Cursor>,
    /// Oak commit to git commit, for every mirrored Oak commit.
    git_of: HashMap<Hash, String>,
    /// The map in the order it was written, as raw records.
    records: Vec<u8>,
    /// The git blob of every full segment already stored, by file name.
    stored_segments: Vec<(String, String)>,
    oid_bytes: usize,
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
    Ok(state)
}

/// Write the cursor and the map to `refs/oak/bridge` as one parentless
/// commit. Full segments already stored are reused by id.
fn write_state(cache: &GitCache, state: &State, cursor: &Cursor) -> Result<()> {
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
    let root = format!("100644 blob {cursor_oid}\tcursor.json\n040000 tree {map_oid}\tmap\n");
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
            reached_cursor |= cursor_head == Some(hash.as_str());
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

fn load_files(repo: &SqliteRepository, commit: &Commit) -> Result<FileMap> {
    let manifest = repo.get_manifest(&commit.manifest_hash)?.ok_or_else(|| {
        OakError::Server(format!(
            "the tree of commit {} isn't stored locally",
            commit.hash.short()
        ))
    })?;
    reject_git_internal_paths(&manifest)?;
    Ok(file_map(&manifest))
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
fn read_git_history(cache: &GitCache, tip: &str) -> Result<HashMap<String, GitCommitFacts>> {
    // One NUL-terminated record per commit: id, parents, committer time,
    // then the raw message.
    let out = cache.run("log", &["log", "-z", "--format=%H%n%P%n%ct%n%B", tip])?;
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
        .map(str::trim)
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
/// exactly as it is. Returns whether the branch was adopted.
fn adopt_git_history(
    repo: &SqliteRepository,
    cache: &GitCache,
    head: &Hash,
    git_tip: &str,
    state: &mut State,
) -> Result<bool> {
    let history = read_git_history(cache, git_tip)?;
    let Some(tip_facts) = history.get(git_tip) else {
        return Ok(false);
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
    let Some(start) = start else {
        return Ok(false);
    };
    if check_trees(repo, cache, &start, git_tip).is_err() {
        return Ok(false);
    }

    let mut pairs: Vec<(Hash, String)> = Vec::new();
    let mut seen: HashMap<Hash, String> = HashMap::new();
    let mut stack: Vec<(Hash, String)> = vec![(start.hash.clone(), git_tip.to_string())];
    while let Some((oak_hash, git_oid)) = stack.pop() {
        if let Some(paired) = seen.get(&oak_hash) {
            if *paired != git_oid {
                return Ok(false);
            }
            continue;
        }
        // An Oak clone that starts later than the git history (a shallow
        // import) pairs what it holds.
        let Some(oak) = repo.get_commit(&oak_hash)? else {
            continue;
        };
        let Some(git) = history.get(&git_oid) else {
            return Ok(false);
        };
        if !same_commit(&oak, git) {
            return Ok(false);
        }
        seen.insert(oak_hash.clone(), git_oid.clone());
        pairs.push((oak_hash, git_oid));

        match (&oak.parent_hash, git.parents.first()) {
            (Some(oak_parent), Some(git_parent)) => {
                stack.push((oak_parent.clone(), git_parent.clone()));
            }
            // Oak's history is cut here; git's goes on.
            (None, _) => {}
            (Some(_), None) => return Ok(false),
        }
        match (mirrored_merge_parent(repo, &oak)?, git.parents.get(1)) {
            (Some(oak_merge), Some(git_merge)) => stack.push((oak_merge, git_merge.clone())),
            (None, None) => {}
            // A second git parent the Oak commit doesn't have is fine only
            // where Oak's history is cut.
            (None, Some(_)) if oak.parent_hash.is_none() => {}
            _ => return Ok(false),
        }
    }

    // Parents first, like the rest of the map.
    for (oak, git) in pairs.into_iter().rev() {
        state.records.extend_from_slice(&unhex(&git)?);
        state.records.extend_from_slice(&unhex(oak.as_str())?);
        state.git_of.insert(oak, git);
    }
    Ok(true)
}

/// `oak bridge push`: append what is new on the Oak branch to the git branch
/// and push it.
pub fn push(cwd: &Path, options: &PushOptions) -> Result<PushOutcome> {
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

    let cache = open_cache(&ctx.oak_dir, &link.git_branch)?;
    if let Some(url) = &link.git {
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
    // A git branch with history and no bridge state: it may be the history
    // this Oak branch was imported from.
    let mut adopted = 0u64;
    if state.cursor.is_none() {
        if let Some(tip) = cache.resolve(&branch_ref)? {
            if !adopt_git_history(&repo, &cache, &head, &tip, &mut state)? {
                return Err(diverged(format!(
                    "the git branch '{}' holds commits that didn't come from this Oak branch",
                    link.git_branch
                )));
            }
            adopted = state.git_of.len() as u64;
        }
    }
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
    match cache.resolve(&branch_ref)? {
        Some(tip) if tip == git_head => {}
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

    let mut pushed = false;
    if link.git.is_some() {
        // The branch moves forward only; the state ref is replaced. Both or
        // neither.
        let state_spec = format!("+{STATE_REF}:{STATE_REF}");
        let branch_spec = format!("{branch_ref}:{branch_ref}");
        // `--no-thin`: a thin pack is built against objects the remote has,
        // and in a cache without file contents git would fetch those just to
        // use them as delta bases.
        cache
            .run(
                "push",
                &[
                    "push",
                    "--quiet",
                    "--atomic",
                    "--no-thin",
                    REMOTE_NAME,
                    &branch_spec,
                    &state_spec,
                ],
            )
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
        up_to_date,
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
    let cache = GitCache { dir: cache_dir };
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
    let Some(leader) = leader else {
        return Ok(current);
    };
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
    let body = serde_json::json!({
        "git_url": git_url,
        "git_branch": git_branch,
        "leader": leader,
    });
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
