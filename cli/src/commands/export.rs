//! `oak export` — replay an oak branch's history into a git repository.
//!
//! The inverse of `oak clone <git-url>` / `oak init --import-git`, and Oak's
//! escape hatch: code and history are never trapped.
//!
//! The history is streamed into `git fast-import` rather than replayed through
//! a working tree. That keeps every file exactly as Oak stores it: nothing a
//! working-tree replay would apply gets a say — not `.gitignore` (a tracked
//! file that an ignore pattern matches would silently drop out of `git add`),
//! not `.gitattributes` filters or line-ending conversion, not the user's
//! hooks or signing config. It is also one pass over the history instead of
//! rewriting every file at every commit.
//!
//! What comes across:
//!   - Every commit on the branch's first-parent line, oldest first, with its
//!     author, message and timestamp. Locally imported Git commits retain
//!     their original bytes when the tree and parents are unchanged.
//!   - Merge parents that belong to the same branch, which is what an
//!     imported git merge looks like. A squash-merge's link to the branch it
//!     merged (a commit on another branch) is left out, so `main` exports as
//!     the straight line of squash commits it is.
//!   - File modes: regular, executable and symlink.
//!
//! What can't come across is reported, not guessed at: a commit whose parent
//! isn't stored locally (a shallow clone) starts the git history there, a file
//! version nobody has any more (`oak forget`, retention) is left out of its
//! commits, and any other blob that isn't stored locally (sparse or
//! restricted) fails the export with the path that needs it.

use crate::content::Content;
use crate::git_index::git_command;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Component, Path};
use std::process::{Command, Stdio};

use indicatif::{ProgressBar, ProgressStyle};
use oak_core::{Commit, FileMode, Hash, ManifestEntry, OakError, Result};
use oak_core::{Repository, SqliteRepository};

use crate::output;

/// What `oak export` wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    /// Git commits written.
    pub commits: usize,
    /// The git branch they're on.
    pub git_branch: String,
    /// Same-branch merge parents carried across.
    pub merges: usize,
    /// Commits whose parent isn't stored locally, so their git commit has
    /// none (a shallow clone's oldest commits).
    pub cut_parents: usize,
    /// Whether the destination was a new repository whose working tree was
    /// checked out from the exported branch.
    pub checked_out: bool,
}

pub fn run(
    cwd: &Path,
    dest: &Path,
    branch_override: Option<&str>,
    branch_name_override: Option<&str>,
    force: bool,
    decrypt: &[String],
) -> Result<()> {
    let outcome = export_decrypting(
        cwd,
        dest,
        branch_override,
        branch_name_override,
        force,
        decrypt,
    )?;
    let dest = absolute(cwd, dest);
    output::success(&format!(
        "Exported {} commit(s) to git branch '{}' at {}",
        outcome.commits,
        outcome.git_branch,
        dest.display(),
    ));
    if outcome.merges > 0 {
        output::item(&format!(
            "{} merge commit(s) kept both parents",
            outcome.merges
        ));
    }
    if outcome.cut_parents > 0 {
        output::warning(&format!(
            "{} commit(s) have a parent this clone doesn't store, so the git history starts there. Export from a full clone (`oak clone` without --shallow) for all of it.",
            outcome.cut_parents
        ));
    }
    if !outcome.checked_out {
        output::info(&format!(
            "The working tree in {} was left as it was; check out '{}' there to see the files.",
            dest.display(),
            outcome.git_branch
        ));
    }
    Ok(())
}

fn absolute(cwd: &Path, path: &Path) -> std::path::PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// [`run`] without the narration, writing the encrypted paths in `decrypt` as plaintext.
fn export_decrypting(
    cwd: &Path,
    dest: &Path,
    branch_override: Option<&str>,
    branch_name_override: Option<&str>,
    force: bool,
    decrypt: &[String],
) -> Result<ExportOutcome> {
    let ctx = crate::resolve::resolve(cwd)?;
    let oak_repo = SqliteRepository::open(&ctx.db_path()?)?;
    let encrypted = crate::crypt_state::paths(&oak_repo)?;
    let decrypt: Vec<String> = decrypt
        .iter()
        .map(|p| p.trim_matches('/').to_string())
        .collect();
    for path in &decrypt {
        match encrypted.iter().find(|e| e.path == *path) {
            None => {
                return Err(OakError::InvalidArgument(format!(
                    "{path} is not an encrypted path here; `oak crypt status` lists them"
                )))
            }
            Some(state) if !state.unlocked => {
                return Err(OakError::EncryptedPathLocked { path: path.clone() })
            }
            Some(_) => {}
        }
    }
    for path in encrypted.iter().filter(|e| !decrypt.contains(&e.path)) {
        output::info(&format!(
            "{} is encrypted and is left out (--decrypt {} writes it as plaintext)",
            path.path, path.path
        ));
    }

    let branch_name = match branch_override {
        Some(n) => n.to_string(),
        None => oak_repo.get_current_branch_name()?.ok_or_else(|| {
            OakError::InvalidArgument(
                "No current branch set; pass --branch <NAME> to choose one explicitly.".into(),
            )
        })?,
    };
    let head = oak_repo.get_branch_head(&branch_name)?.ok_or_else(|| {
        OakError::InvalidArgument(format!("Branch '{branch_name}' has no commits to export"))
    })?;
    let git_branch = branch_name_override.unwrap_or(&branch_name).to_string();
    check_git_branch_name(&git_branch)?;

    let history = collect_history(&oak_repo, &head)?;

    // Destination: a new repository in an absent or empty directory, or
    // (with --force) anything else, including an existing git repository,
    // whose branch is then overwritten and whose working tree is left alone.
    let dest = absolute(cwd, dest);
    let non_empty = dest
        .read_dir()
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if non_empty && !force {
        return Err(OakError::InvalidArgument(format!(
            "Destination '{}' already exists and is not empty (pass --force to write into it anyway)",
            dest.display()
        )));
    }
    let fresh = !non_empty;
    if !dest.join(".git").exists() {
        fs::create_dir_all(&dest)?;
        run_git(
            git_command()
                .arg("init")
                .arg("--quiet")
                .arg(format!("--initial-branch={git_branch}"))
                .arg("--")
                .arg(&dest),
            "git init",
        )?;
    }

    output::info(&format!(
        "Exporting {} commit(s) from oak branch '{}' to {}...",
        history.order.len(),
        branch_name,
        dest.display()
    ));
    if oak_repo.has_git_originals()? {
        let staging = format!("refs/oak-export/{}", uuid::Uuid::new_v4());
        let result = stream_to_fast_import(&oak_repo, &history, &dest, &staging, false, &decrypt)
            .and_then(|()| restore_originals(&oak_repo, &history, &dest, &staging, &git_branch));
        let cleanup = run_git(
            git_command()
                .arg("-C")
                .arg(&dest)
                .args(["update-ref", "-d", &staging]),
            "git update-ref",
        );
        result?;
        cleanup?;
    } else {
        stream_to_fast_import(
            &oak_repo,
            &history,
            &dest,
            &format!("refs/heads/{git_branch}"),
            force,
            &decrypt,
        )?;
    }

    if fresh {
        // Fill the new repository's index and working tree from the branch
        // HEAD already names (`--initial-branch`).
        run_git(
            git_command()
                .arg("-C")
                .arg(&dest)
                .args(["reset", "--hard", "--quiet"]),
            "git reset --hard",
        )?;
    }

    Ok(ExportOutcome {
        commits: history.order.len(),
        git_branch,
        merges: history.merges,
        cut_parents: history.cut_parents,
        checked_out: fresh,
    })
}

/// Refuse a branch name git can't hold, before anything is written.
fn check_git_branch_name(name: &str) -> Result<()> {
    let ok = git_command()
        .args(["check-ref-format", "--branch", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(git_spawn_error)?
        .success();
    if ok {
        Ok(())
    } else {
        Err(OakError::InvalidArgument(format!(
            "'{name}' is not a valid git branch name; pass --git-branch <NAME>"
        )))
    }
}

fn git_spawn_error(e: std::io::Error) -> OakError {
    OakError::Git(format!(
        "failed to run git (is git installed and on PATH?): {e}"
    ))
}

fn run_git(cmd: &mut Command, what: &str) -> Result<()> {
    let out = cmd.output().map_err(git_spawn_error)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(OakError::Git(format!(
            "`{what}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// The commits to export, parents before children.
struct History {
    /// Oldest first; every commit's exported parents come before it.
    order: Vec<Commit>,
    /// Commits kept as merges (two exported parents).
    merges: usize,
    /// Commits whose first parent isn't stored locally.
    cut_parents: usize,
}

impl History {
    /// The parents a commit is exported with: its first parent, and its merge
    /// parent when that is on the same branch. Only parents present in the
    /// export count.
    fn parents<'a>(&self, commit: &'a Commit, kept: &HashSet<Hash>) -> Vec<&'a Hash> {
        let mut parents = Vec::with_capacity(2);
        if let Some(p) = commit.parent_hash.as_ref().filter(|p| kept.contains(*p)) {
            parents.push(p);
        }
        if let Some(m) = commit
            .merge_parent_hash
            .as_ref()
            .filter(|m| kept.contains(*m))
        {
            parents.push(m);
        }
        parents
    }
}

/// Walk back from `head`: the first-parent line, plus merge parents on the
/// same branch (and their ancestry), skipping anything not stored locally.
fn collect_history(repo: &SqliteRepository, head: &Hash) -> Result<History> {
    let mut commits: HashMap<Hash, Commit> = HashMap::new();
    let mut cut_parents = 0;
    let mut stack = vec![head.clone()];
    while let Some(hash) = stack.pop() {
        if commits.contains_key(&hash) {
            continue;
        }
        let commit = repo.get_commit(&hash)?.ok_or_else(|| {
            OakError::Server(format!("commit {} isn't stored locally", hash.short()))
        })?;
        if let Some(parent) = &commit.parent_hash {
            if repo.get_commit(parent)?.is_some() {
                stack.push(parent.clone());
            } else {
                cut_parents += 1;
            }
        }
        if let Some(merge) = &commit.merge_parent_hash {
            if let Some(m) = repo.get_commit(merge)? {
                if m.branch_name == commit.branch_name {
                    stack.push(merge.clone());
                }
            }
        }
        commits.insert(hash, commit);
    }

    // Which merge parents made it in: a merge parent is kept only when the
    // walk above followed it.
    let mut merge_kept: HashSet<Hash> = HashSet::new();
    for commit in commits.values() {
        if let Some(m) = &commit.merge_parent_hash {
            if commits
                .get(m)
                .is_some_and(|mc| mc.branch_name == commit.branch_name)
            {
                merge_kept.insert(commit.hash.clone());
            }
        }
    }

    // Parents-before-children: iterative post-order DFS from head, first
    // parent before merge parent, so a linear history comes out in order.
    let mut order: Vec<Commit> = Vec::with_capacity(commits.len());
    let mut done: HashSet<Hash> = HashSet::new();
    let mut stack: Vec<(Hash, bool)> = vec![(head.clone(), false)];
    while let Some((hash, expanded)) = stack.pop() {
        if done.contains(&hash) {
            continue;
        }
        let commit = &commits[&hash];
        if expanded {
            done.insert(hash.clone());
            order.push(commit.clone());
            continue;
        }
        stack.push((hash.clone(), true));
        if merge_kept.contains(&hash) {
            let m = commit.merge_parent_hash.clone().expect("kept merge parent");
            if !done.contains(&m) {
                stack.push((m, false));
            }
        }
        if let Some(p) = commit
            .parent_hash
            .clone()
            .filter(|p| commits.contains_key(p))
        {
            if !done.contains(&p) {
                stack.push((p, false));
            }
        }
    }

    Ok(History {
        merges: merge_kept.len(),
        order,
        cut_parents,
    })
}

type FileMap = HashMap<String, (Hash, FileMode)>;

/// fast-import builds trees from exactly the files Oak can export. Replay
/// only commit headers afterwards: fast-import can't express arbitrary
/// headers (notably gpgsig), raw message bytes or all date formats.
fn restore_originals(
    repo: &SqliteRepository,
    history: &History,
    dest: &Path,
    staging: &str,
    branch: &str,
) -> Result<()> {
    use gix::objs::Write as _;
    let git = super::git_clone::open_git(dest)?;
    let err = |e: gix::Error| OakError::Git(e.to_string());
    let tip = git
        .find_reference(staging)
        .map_err(err)?
        .peel_to_id()
        .map_err(err)?
        .detach();
    let head = &history.order.last().expect("export has a head").hash;
    let kept = history.order.iter().map(|c| c.hash.clone()).collect();
    // Walk the generated graph backwards to pair Git ids with Oak hashes.
    let mut ids = HashMap::from([(head, tip)]);
    for c in history.order.iter().rev() {
        let generated = git.find_commit(ids[&c.hash]).map_err(err)?;
        for (parent, id) in history
            .parents(c, &kept)
            .into_iter()
            .zip(generated.parent_ids())
        {
            ids.insert(parent, id.detach());
        }
    }
    for c in &history.order {
        let generated = git.find_commit(ids[&c.hash]).map_err(err)?;
        let mut prefix = format!("tree {}\n", generated.tree_id().map_err(err)?);
        for parent in history.parents(c, &kept) {
            prefix.push_str(&format!("parent {}\n", ids[parent]));
        }
        // Never restore a dropped file or parent (e.g. a shallow boundary).
        // Native descendants must refer to the restored parent ids too.
        let original = repo.git_original(&c.hash)?;
        let raw = match original {
            Some(bytes)
                if bytes
                    .strip_prefix(prefix.as_bytes())
                    .is_some_and(|tail| tail.starts_with(b"author ")) =>
            {
                if bytes == generated.data {
                    continue;
                }
                bytes
            }
            _ if generated.data.starts_with(prefix.as_bytes()) => continue,
            _ => {
                let offset = generated
                    .data
                    .windows(8)
                    .position(|s| s == b"\nauthor ")
                    .ok_or_else(|| OakError::Git("missing generated author".into()))?
                    + 1;
                let mut bytes = prefix.into_bytes();
                bytes.extend_from_slice(&generated.data[offset..]);
                bytes
            }
        };
        let id = git
            .objects
            .write_buf(gix::objs::Kind::Commit, &raw)
            .map_err(|e| OakError::Git(e.to_string()))?;
        ids.insert(&c.hash, id);
    }
    run_git(
        git_command().arg("-C").arg(dest).args([
            "update-ref",
            &format!("refs/heads/{branch}"),
            &ids[head].to_string(),
        ]),
        "git update-ref",
    )
}

/// Write `history` to the specified full Git ref in `dest`.
fn stream_to_fast_import(
    repo: &SqliteRepository,
    history: &History,
    dest: &Path,
    refname: &str,
    force: bool,
    decrypt: &[String],
) -> Result<()> {
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(dest)
        .args(["fast-import", "--quiet", "--done"]);
    if force {
        cmd.arg("--force");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(git_spawn_error)?;
    let stdin = child.stdin.take().expect("piped stdin");

    let written = write_stream(repo, history, refname, decrypt, BufWriter::new(stdin));
    let out = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    match written {
        // A broken pipe means fast-import stopped reading; its stderr says why.
        Err(OakError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(OakError::Git(
            format!("`git fast-import` stopped: {stderr}"),
        )),
        Err(e) => Err(e),
        Ok(()) if !out.status.success() => {
            Err(OakError::Git(format!("`git fast-import` failed: {stderr}")))
        }
        Ok(()) => Ok(()),
    }
}

fn write_stream(
    repo: &SqliteRepository,
    history: &History,
    refname: &str,
    decrypt: &[String],
    mut w: impl Write,
) -> Result<()> {
    let kept: HashSet<Hash> = history.order.iter().map(|c| c.hash.clone()).collect();

    let pb = ProgressBar::new(history.order.len() as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("  Exporting [{bar:30.cyan/dim}] {pos}/{len} commits")
            .unwrap()
            .progress_chars("━╸─"),
    );

    let mut marks = FastImportMarks::default();
    let mut commit_marks: HashMap<Hash, u64> = HashMap::new();
    let mut roots: HashMap<&Hash, &Hash> = HashMap::new();
    let mut left_out = BTreeSet::new();
    let mut gone = super::known_loss::load_known_lost_blobs(repo);
    for hash in gone.clone() {
        if repo.has_blob(&Hash(hash.clone()))? {
            gone.remove(&hash);
        }
    }
    let mut gone_paths = BTreeSet::new();

    for commit in &history.order {
        let parents = history.parents(commit, &kept);
        let base = parents.first().map(|first| roots[*first]);
        let mut fetch = |hash: &Hash| {
            repo.get_tree(hash)?.ok_or_else(|| {
                OakError::Server(format!(
                    "the tree of commit {} isn't stored locally",
                    commit.hash.short()
                ))
            })
        };
        // Only the folders that changed are read: most commits touch a few
        // files of many.
        let (old, new) =
            oak_core::diff_tree_entries(base, Some(&commit.manifest_hash), &mut fetch)?;
        let old = exported_files(repo, old, decrypt, &gone, &mut left_out, &mut gone_paths)?;
        let new = exported_files(repo, new, decrypt, &gone, &mut left_out, &mut gone_paths)?;
        let git_parents: Vec<u64> = parents.iter().map(|p| commit_marks[*p]).collect();
        let mark = write_commit(
            repo,
            &mut w,
            &mut marks,
            refname,
            commit,
            &git_parents,
            &old,
            &new,
        )?;

        commit_marks.insert(commit.hash.clone(), mark);
        roots.insert(&commit.hash, &commit.manifest_hash);
        pb.inc(1);
    }
    writeln!(w, "done")?;
    w.flush()?;
    pb.finish_and_clear();
    if !left_out.is_empty() {
        output::warning(&format!(
            "Left out {} path(s) git can't hold: {}",
            left_out.len(),
            Vec::from_iter(left_out).join(", ")
        ));
    }
    if !gone_paths.is_empty() {
        const NAMED: usize = 20;
        let more = gone_paths.len().saturating_sub(NAMED);
        let named: Vec<String> = gone_paths.into_iter().take(NAMED).collect();
        output::warning(&format!(
            "Left out versions the server no longer stores (removed with `oak forget`, expired or lost) of: {}{}. The commits that had them are exported without the file",
            named.join(", "),
            if more > 0 { format!(" and {more} more") } else { String::new() },
        ));
    }
    Ok(())
}

/// The files a commit is exported with, of `entries` as stored: without its
/// encrypted paths except those in `decrypt`, without what git can't hold, and
/// without the versions in `gone`, whose paths it adds to `gone_paths`.
fn exported_files(
    repo: &dyn Repository,
    entries: Vec<ManifestEntry>,
    decrypt: &[String],
    gone: &HashSet<String>,
    left_out: &mut BTreeSet<String>,
    gone_paths: &mut BTreeSet<String>,
) -> Result<FileMap> {
    let codec = repo.codec()?;
    let mut entries = repo.decode_entries(entries)?;
    leave_out_git_internal_paths(&mut entries, left_out);
    Ok(entries
        .into_iter()
        .filter(|e| match codec.as_ref().and_then(|c| c.covering(&e.path)) {
            Some(state) => decrypt.contains(&state.path),
            None => true,
        })
        .filter(|e| {
            let keep = !gone.contains(e.blob_hash.as_str());
            if !keep {
                gone_paths.insert(e.path.clone());
            }
            keep
        })
        .map(|e| (e.path, (e.blob_hash, e.mode)))
        .collect())
}

/// The marks handed out so far in one fast-import stream.
struct FastImportMarks {
    next: u64,
    blobs: HashMap<Hash, u64>,
}

impl Default for FastImportMarks {
    fn default() -> Self {
        FastImportMarks {
            next: 1,
            blobs: HashMap::new(),
        }
    }
}

/// Write one commit to a fast-import stream: the blobs it adds or changes
/// against its first parent, then the commit on `refname` with `parents`, as
/// deletions and modifications of the first one's files. `old` holds that
/// parent's side of every path the two differ in, `new` this commit's.
/// Returns the commit's mark.
///
/// The server's git sync writes the same git commits so a change to what
/// is written here changes the ids it has to match.
#[allow(clippy::too_many_arguments)]
fn write_commit(
    repo: &SqliteRepository,
    w: &mut impl Write,
    marks: &mut FastImportMarks,
    refname: &str,
    commit: &Commit,
    parents: &[u64],
    old: &FileMap,
    new: &FileMap,
) -> Result<u64> {
    // Blobs this commit adds or changes, written before the commit that
    // names them.
    let mut changed: Vec<&String> = new.keys().collect();
    changed.sort();
    for path in &changed {
        let (hash, _) = &new[*path];
        if marks.blobs.contains_key(hash) {
            continue;
        }
        let content = Content::of_entry(repo, path, hash)?.ok_or_else(|| {
            OakError::BlobNotFound(format!(
                "the content of '{path}' (commit {}) isn't stored locally, so it can't be exported. Widen a sparse checkout with `oak sparse add`, or export from a full clone.",
                commit.hash.short()
            ))
        })?;
        writeln!(w, "blob\nmark :{}\ndata {}", marks.next, content.len())?;
        content.write_to(w)?;
        w.write_all(b"\n")?;
        marks.blobs.insert(hash.clone(), marks.next);
        marks.next += 1;
    }

    // A commit with no exported parent starts from nothing: `reset`
    // clears the ref, or fast-import would parent it on the ref's tip.
    if parents.is_empty() {
        writeln!(w, "reset {refname}")?;
    }
    let mark = marks.next;
    marks.next += 1;
    let (name, email) = parse_author(&commit.author);
    let when = format!("{} +0000", commit.timestamp.timestamp());
    let mut message = commit
        .message
        .as_deref()
        // What only key holders read isn't exported.
        .map(|m| oak_core::crypt::notes::split(m).0)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| format!("oak: {}", commit.hash.short()));
    if !message.ends_with('\n') {
        message.push('\n');
    }
    writeln!(w, "commit {refname}\nmark :{mark}")?;
    writeln!(w, "author {name} <{email}> {when}")?;
    writeln!(w, "committer {name} <{email}> {when}")?;
    writeln!(w, "data {}", message.len())?;
    w.write_all(message.as_bytes())?;
    if let Some(first) = parents.first() {
        writeln!(w, "from :{first}")?;
    }
    if let Some(merge) = parents.get(1) {
        writeln!(w, "merge :{merge}")?;
    }
    let mut removed: Vec<&String> = old.keys().filter(|p| !new.contains_key(*p)).collect();
    removed.sort();
    for path in removed {
        writeln!(w, "D {}", quote_path(path))?;
    }
    for path in &changed {
        let (hash, mode) = &new[*path];
        writeln!(
            w,
            "M {} :{} {}",
            git_mode(*mode),
            marks.blobs[hash],
            quote_path(path)
        )?;
    }
    writeln!(w)?;
    Ok(mark)
}

pub(crate) fn git_mode(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Regular => "100644",
        FileMode::Executable => "100755",
        FileMode::Symlink => "120000",
    }
}

/// A path as fast-import reads it. Oak paths never hold a newline or other
/// control character, so only a leading `"` needs C-style quoting (it would
/// otherwise start a quoted path).
fn quote_path(path: &str) -> String {
    if path.starts_with('"') {
        let mut quoted = String::with_capacity(path.len() + 4);
        quoted.push('"');
        for c in path.chars() {
            if c == '"' || c == '\\' {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        quoted.push('"');
        quoted
    } else {
        path.to_string()
    }
}

/// Drop what git can't hold, paths inside a `.git`, adding them to
/// `left_out`. Older versions of Oak could commit the `.git` file a git
/// worktree or submodule has, and one such commit must not keep the rest of
/// the history here.
fn leave_out_git_internal_paths(entries: &mut Vec<ManifestEntry>, left_out: &mut BTreeSet<String>) {
    entries.retain(|entry| {
        let internal = is_git_internal_path(&entry.path);
        if internal {
            left_out.insert(entry.path.clone());
        }
        !internal
    });
}

fn is_git_internal_path(path: &str) -> bool {
    let mut components = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                components.pop();
            }
            Component::Normal(part) => components.push(part),
            Component::Prefix(_) | Component::RootDir => return true,
        }
    }
    // Any `.git` component, in any case: `.GIT/config` is `.git/config` on
    // default macOS and Windows volumes, and a nested one is an embedded repo.
    components.iter().any(|part| {
        part.to_str()
            .is_some_and(|part| oak_core::is_metadata_dir_component(part, ".git"))
    })
}

/// Split oak's freeform `author` string into (name, email) git accepts.
/// Accepts:
///   - "Name <email>"        → (Name, email)
///   - "<email>"             → (email, email)
///   - "Name"                → (Name, name-slug@oak.local)
///
/// Git needs an email in every commit, so one is made up when the author has
/// none. Neither part may hold `<`, `>` or a line break.
fn parse_author(s: &str) -> (String, String) {
    let clean = |v: &str| -> String {
        v.chars()
            .filter(|c| !matches!(c, '<' | '>') && !c.is_control())
            .collect::<String>()
            .trim()
            .to_string()
    };
    let trimmed = s.trim();
    if let Some(open) = trimmed.rfind('<') {
        if let Some(rel_close) = trimmed[open..].find('>') {
            let email = clean(&trimmed[open + 1..open + rel_close]);
            let name = clean(&trimmed[..open]);
            if !email.is_empty() {
                let name = if name.is_empty() { email.clone() } else { name };
                return (name, email);
            }
        }
    }
    let name = clean(trimmed);
    if name.is_empty() {
        return ("Oak User".to_string(), "user@oak.local".to_string());
    }
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '.'
            }
        })
        .collect();
    let slug = collapse_dots(&slug);
    let slug = if slug.is_empty() {
        "user".to_string()
    } else {
        slug
    };
    (name, format!("{slug}@oak.local"))
}

fn collapse_dots(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_dot = false;
    for c in s.chars() {
        if c == '.' {
            if !last_was_dot {
                out.push('.');
            }
            last_was_dot = true;
        } else {
            out.push(c);
            last_was_dot = false;
        }
    }
    out.trim_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use oak_core::hash_string;

    #[test]
    fn parse_author_name_and_email() {
        let (n, e) = parse_author("Ada Lovelace <ada@example.com>");
        assert_eq!(n, "Ada Lovelace");
        assert_eq!(e, "ada@example.com");
    }

    #[test]
    fn parse_author_just_email() {
        let (n, e) = parse_author("<ada@example.com>");
        assert_eq!(n, "ada@example.com");
        assert_eq!(e, "ada@example.com");
    }

    #[test]
    fn parse_author_just_name() {
        let (n, e) = parse_author("Ada Lovelace");
        assert_eq!(n, "Ada Lovelace");
        assert_eq!(e, "ada.lovelace@oak.local");
    }

    #[test]
    fn parse_author_blank() {
        let (n, e) = parse_author("   ");
        assert_eq!(n, "Oak User");
        assert_eq!(e, "user@oak.local");
    }

    #[test]
    fn parse_author_punctuation_collapses() {
        let (_, e) = parse_author("First   Middle    Last");
        assert_eq!(e, "first.middle.last@oak.local");
    }

    // "Name <>" falls through to the made-up email, and the empty angle
    // brackets don't reach git (which refuses `<` and `>` in a name).
    #[test]
    fn parse_author_empty_angles() {
        let (n, e) = parse_author("Ada <>");
        assert_eq!(n, "Ada");
        assert_eq!(e, "ada@oak.local");
    }

    #[test]
    fn parse_author_strips_what_git_refuses() {
        let (n, e) = parse_author("A <b> c <d@example.com>");
        assert_eq!(n, "A b c");
        assert_eq!(e, "d@example.com");
        let (n, e) = parse_author("<<x@example.com>>");
        assert!(!n.contains(['<', '>']), "{n}");
        assert!(!e.contains(['<', '>']), "{e}");
        let (n, e) = parse_author("世界");
        assert_eq!(n, "世界");
        assert_eq!(e, "user@oak.local");
    }

    #[test]
    fn quote_path_only_quotes_a_leading_quote() {
        assert_eq!(quote_path("a b/c.txt"), "a b/c.txt");
        assert_eq!(quote_path("x\"y"), "x\"y");
        assert_eq!(quote_path("back\\slash"), "back\\slash");
        assert_eq!(quote_path("\"q\\"), "\"\\\"q\\\\\"");
    }

    fn entries_with_path(path: &str) -> Vec<ManifestEntry> {
        vec![ManifestEntry {
            path: path.to_string(),
            blob_hash: hash_string("content"),
            mode: FileMode::Regular,
        }]
    }

    #[test]
    fn export_leaves_out_paths_inside_destination_git_dir() {
        for path in [
            ".git",
            ".git/config",
            ".git/hooks/pre-commit",
            "./.git/config",
            "src/../.git/config",
            ".GIT/config",
            ".Git/hooks/pre-commit",
            "vendor/.git/config",
        ] {
            let mut entries = entries_with_path(path);
            let mut left_out = BTreeSet::new();
            leave_out_git_internal_paths(&mut entries, &mut left_out);
            assert!(entries.is_empty(), "{path}");
            assert_eq!(Vec::from_iter(left_out), [path]);
        }
    }

    #[test]
    fn export_allows_git_named_siblings() {
        for path in [".github/workflows/ci.yml", ".gitignore", "src/.gitkeep"] {
            assert!(!is_git_internal_path(path), "{path}");
        }
    }

    /// Each commit is written from what it changed, not from a list of every
    /// file it has.
    #[test]
    fn export_reads_only_what_each_commit_changed() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();
        crate::commands::init::run(root, false).unwrap();
        for i in 0..20 {
            fs::create_dir_all(root.join(format!("dir{i}/sub"))).unwrap();
            fs::write(root.join(format!("dir{i}/sub/file")), format!("{i}")).unwrap();
        }
        fs::write(root.join("becomes-folder"), "file").unwrap();
        crate::commands::commit::run(root).unwrap();
        fs::write(root.join("dir3/sub/file"), "edited").unwrap();
        crate::commands::commit::run(root).unwrap();
        fs::remove_file(root.join("becomes-folder")).unwrap();
        fs::create_dir(root.join("becomes-folder")).unwrap();
        fs::write(root.join("becomes-folder/inside"), "file").unwrap();
        fs::remove_file(root.join("dir4/sub/file")).unwrap();
        crate::commands::commit::run(root).unwrap();

        let repo = SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
        let head = repo.get_head().unwrap().unwrap();
        let history = collect_history(&repo, &head).unwrap();
        let (flattens, reads) = (repo.tree_flatten_count(), repo.tree_read_count());
        let mut stream = Vec::new();
        write_stream(&repo, &history, "refs/heads/main", &[], &mut stream).unwrap();
        assert_eq!(repo.tree_flatten_count(), flattens);
        // The first commit's 41 folders, and then both sides of the changed
        // ones: the root and two below it, then the root, two and the new one.
        let reads = repo.tree_read_count() - reads;
        assert!(reads <= 41 + 6 + 7, "{reads} folders read");

        let stream = String::from_utf8(stream).unwrap();
        let commits: Vec<Vec<&str>> = stream
            .split("\ncommit ")
            .skip(1)
            .map(|commit| {
                let changes = commit.lines().take_while(|line| *line != "blob");
                changes
                    .filter(|line| line.starts_with("M ") || line.starts_with("D "))
                    .map(|line| line.rsplit_once(' ').unwrap().1)
                    .collect()
            })
            .collect();
        assert_eq!(commits.len(), 3);
        assert_eq!(commits[0].len(), 21);
        assert_eq!(commits[1], ["dir3/sub/file"]);
        assert_eq!(
            commits[2],
            ["becomes-folder", "dir4/sub/file", "becomes-folder/inside"]
        );
    }
}
