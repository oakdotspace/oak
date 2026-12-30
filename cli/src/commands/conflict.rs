use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use oak_core::{FileMode, OakError, Result, SqliteRepository};
use serde::{Deserialize, Serialize};

use crate::output;
use crate::unmarked_conflicts::Unmarked;
use crate::workdir_lock::WorkdirLock;

const SCHEMA_VERSION: u32 = crate::work_state::SCHEMA_VERSION;
const OURS_MARKER: &str = crate::commands::merge::OURS_MARKER;
const BASE_MARKER: &str = crate::commands::merge::BASE_MARKER;
const SEPARATOR_MARKER: &str = "=======";
const THEIRS_MARKER: &str = crate::commands::merge::THEIRS_MARKER;

#[derive(Debug, Clone, Copy)]
pub enum TakeSide {
    Ours,
    Theirs,
}

impl TakeSide {
    fn opposite(self) -> Self {
        match self {
            TakeSide::Ours => TakeSide::Theirs,
            TakeSide::Theirs => TakeSide::Ours,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            TakeSide::Ours => "ours",
            TakeSide::Theirs => "theirs",
        }
    }
}

#[derive(Debug, Serialize)]
struct ConflictStatusJson {
    schema_version: u32,
    context: String,
    in_progress: bool,
    kind: Option<String>,
    conflict_paths: Vec<String>,
    recommended_next_commands: Vec<String>,
    state: ConflictStateFactsJson,
}

#[derive(Debug, Serialize)]
struct ConflictShowJson {
    schema_version: u32,
    context: String,
    in_progress: bool,
    kind: Option<String>,
    conflict_paths: Vec<String>,
    conflicts: Vec<ConflictPathJson>,
    recommended_next_commands: Vec<String>,
    state: ConflictStateFactsJson,
}

#[derive(Debug, Serialize, Clone)]
struct ConflictPathJson {
    path: String,
    recorded: bool,
    exists: bool,
    has_conflict_markers: bool,
    /// Any column-0 `<<<<<<<`, `|||||||`, `=======` or `>>>>>>>` line — what
    /// `oak pull --continue` refuses to commit. Can be true while
    /// `has_conflict_markers` is false (e.g. a stray separator or a leftover
    /// diff3 base section).
    has_marker_lines: bool,
    resolution_state: String,
    can_take: bool,
    /// `content`, or why the conflict has no markers: `binary`, `symlink`,
    /// `deleted_by_ours`, `deleted_by_theirs`, `mode`, `file_or_folder`,
    /// `other`.
    conflict_kind: String,
    /// `oak pull --continue` refuses until a side is taken, or the file is
    /// declared resolved.
    needs_decision: bool,
    /// The commands that settle it: run one.
    choices: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ConflictResolvedJson {
    schema_version: u32,
    context: String,
    paths: Vec<String>,
    remaining_conflict_count: usize,
    remaining_conflict_paths: Vec<String>,
    recommended_next_commands: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ConflictTakeJson {
    schema_version: u32,
    context: String,
    path: String,
    side: String,
    remaining_conflict_count: usize,
    remaining_conflict_paths: Vec<String>,
    recommended_next_commands: Vec<String>,
}

#[derive(Debug, Default, Serialize, Clone)]
struct ConflictStateFactsJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_head: Option<SyncHeadJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_state: Option<SyncStateFactsJson>,
}

#[derive(Debug, Serialize, Clone)]
struct SyncHeadJson {
    parent_branch: String,
    branch: String,
    parent_head: Option<String>,
    reseed_old_tip: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CheckoutSyncState {
    merged_manifest_hash: String,
    conflict_paths: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
struct SyncStateFactsJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    merged_manifest_hash: Option<String>,
}

pub fn status_checkout(path: &Path) -> Result<()> {
    let snapshot = checkout_snapshot(path)?;
    print_status_json(&snapshot, "checkout")
}

pub fn status_checkout_human(path: &Path) -> Result<()> {
    let snapshot = checkout_snapshot(path)?;
    print_status_human(&snapshot, "checkout");
    Ok(())
}

pub fn show_checkout(path: &Path) -> Result<()> {
    let snapshot = checkout_snapshot(path)?;
    print_show_json(&snapshot, "checkout")
}

pub fn show_checkout_human(path: &Path) -> Result<()> {
    let snapshot = checkout_snapshot(path)?;
    print_show_human(&snapshot, "checkout");
    Ok(())
}

pub fn take_checkout(cwd: &Path, input_path: &Path, side: TakeSide) -> Result<()> {
    let result = take_checkout_inner(cwd, input_path, side)?;
    output::success(&format!(
        "Resolved '{}' by taking {}.",
        result.path,
        side.as_str()
    ));
    print_next(
        result.remaining_conflict_count,
        &result.recommended_next_commands,
    );
    Ok(())
}

pub fn take_checkout_json(cwd: &Path, input_path: &Path, side: TakeSide) -> Result<()> {
    output::print_json(&take_checkout_inner(cwd, input_path, side)?)
}

/// The conflicted path `input` names. Printed commands use repo-relative
/// paths, so those work from any folder; a path relative to `cwd` comes first.
fn conflicted_path(
    cwd: &Path,
    ctx: &crate::resolve::RepoContext,
    snapshot: &ConflictSnapshot,
    input: &Path,
) -> Result<String> {
    if !snapshot.in_progress {
        return Err(OakError::MergeFailed(
            "no checkout conflict is in progress; run `oak conflict status --json` to inspect state"
                .to_string(),
        ));
    }
    let slashed = |path: &Path| path.to_string_lossy().replace('\\', "/");
    let rel = slashed(&crate::pathutil::repo_relative(cwd, &ctx.work_tree, input));
    // The leaf unresolved: a conflicted symlink is itself, not its target.
    let folder = input.parent().unwrap_or(Path::new(""));
    let unresolved = input.file_name().map(|name| {
        let folder = crate::pathutil::repo_relative(cwd, &ctx.work_tree, folder);
        slashed(&folder.join(name))
    });
    let as_printed = slashed(input.strip_prefix("./").unwrap_or(input));
    let known = |path: &String| snapshot.conflict_paths.contains(path);
    if let Some(path) = [unresolved, Some(rel.clone()), Some(as_printed)]
        .into_iter()
        .flatten()
        .find(known)
    {
        return Ok(path);
    }
    if rel.starts_with("../") || rel == ".." || Path::new(&rel).is_absolute() {
        return Err(OakError::InvalidPath(format!(
            "path '{}' is not inside this checkout",
            input.display()
        )));
    }
    Err(OakError::MergeFailed(format!(
        "'{rel}' is not recorded as part of the current conflict; run `oak conflict show --json`"
    )))
}

/// The conflicts `oak pull --continue` would still refuse, and what to run
/// next.
fn remaining(cwd: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let snapshot = checkout_snapshot(cwd)?;
    // A path still counts while `--continue` would refuse it, not only while
    // it has a takeable block.
    let paths: Vec<String> = snapshot
        .conflicts
        .iter()
        .filter(|c| c.has_conflict_markers || c.has_marker_lines || c.needs_decision)
        .map(|conflict| conflict.path.clone())
        .collect();
    let next = if paths.is_empty() {
        snapshot.next_commands
    } else {
        vec!["oak conflict show --json".to_string()]
    };
    Ok((paths, next))
}

/// Resolve one recorded conflict path by keeping one side: of every marker
/// block, or of the whole file where there are no markers.
fn take_checkout_inner(cwd: &Path, input_path: &Path, side: TakeSide) -> Result<ConflictTakeJson> {
    let ctx = crate::resolve::resolve(cwd)?;
    let lock = WorkdirLock::acquire_during_paused_pull(&ctx.oak_dir)?;
    let snapshot = checkout_snapshot(cwd)?;
    let rel = conflicted_path(cwd, &ctx, &snapshot, input_path)?;
    let root = &ctx.work_tree;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let why = crate::unmarked_conflicts::all(root, &repo)?
        .get(&rel)
        .copied();
    let marked = snapshot
        .conflicts
        .iter()
        .any(|conflict| conflict.path == rel && conflict.has_conflict_markers);

    let command = format!("oak conflict take {}", crate::output::shell_quote(&rel));
    crate::undo::before_discard(&lock, root, &repo, &command, None);
    if marked || why.is_none() {
        take_marker_blocks(root, &rel, side)?;
    }
    if why.is_some() {
        crate::paused_pull::ensure_can_continue(&ctx.oak_dir, root, &repo)?;
        let entries = crate::unmarked_conflicts::side_entries(root, &repo, side, &rel)?;
        if !marked {
            let other =
                crate::unmarked_conflicts::side_entries(root, &repo, side.opposite(), &rel)?;
            crate::unmarked_conflicts::write_side(&lock, root, &repo, &rel, entries, &other)?;
        } else if let Some(entry) = entries.first() {
            set_executable(&root.join(&rel), entry.mode == FileMode::Executable)?;
        }
        crate::unmarked_conflicts::decide(root, std::slice::from_ref(&rel))?;
    }

    let (remaining_conflict_paths, recommended_next_commands) = remaining(cwd)?;
    Ok(ConflictTakeJson {
        schema_version: SCHEMA_VERSION,
        context: "checkout".to_string(),
        path: rel,
        side: side.as_str().to_string(),
        remaining_conflict_count: remaining_conflict_paths.len(),
        remaining_conflict_paths,
        recommended_next_commands,
    })
}

fn take_marker_blocks(root: &Path, rel: &str, side: TakeSide) -> Result<()> {
    let file_path = root.join(rel);
    let content = fs::read_to_string(&file_path).map_err(|e| {
        OakError::Io(std::io::Error::new(
            e.kind(),
            format!("cannot read conflicted file '{}': {e}", file_path.display()),
        ))
    })?;
    if !crate::commands::merge::content_has_conflict_markers(&content) {
        return Err(OakError::MergeFailed(format!(
            "'{rel}' no longer has conflict markers; run `oak pull --continue`"
        )));
    }
    let Some(resolved_content) = take_side_from_markers(&content, side) else {
        return Err(OakError::MergeFailed(format!(
            "'{rel}' has malformed conflict markers; edit it manually before continuing"
        )));
    };
    fs::write(&file_path, &resolved_content)?;
    warn_if_unbalanced_delimiters(rel, &resolved_content);
    warn_if_marker_lines_remain(rel, &resolved_content);
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)?.permissions();
    let mode = permissions.mode();
    let mode = if executable {
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    };
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

/// `oak conflict resolved PATH...`: what is on disk now, a missing file
/// included, is the resolution.
pub fn resolved_checkout(cwd: &Path, inputs: &[PathBuf], json: bool) -> Result<()> {
    let ctx = crate::resolve::resolve(cwd)?;
    let _lock = WorkdirLock::acquire_during_paused_pull(&ctx.oak_dir)?;
    let snapshot = checkout_snapshot(cwd)?;
    let paths: Vec<String> = inputs
        .iter()
        .map(|input| conflicted_path(cwd, &ctx, &snapshot, input))
        .collect::<Result<_>>()?;
    for conflict in &snapshot.conflicts {
        if conflict.has_marker_lines && paths.contains(&conflict.path) {
            return Err(OakError::MergeFailed(format!(
                "'{}' still has conflict marker lines. Remove them, then run `oak pull --continue`. \
                 If they belong in the file, run `oak pull --continue --allow-markers`",
                conflict.path
            )));
        }
    }
    let repo = ctx.open()?;
    crate::paused_pull::ensure_can_continue(&ctx.oak_dir, &ctx.work_tree, repo.as_ref())?;
    crate::unmarked_conflicts::decide(&ctx.work_tree, &paths)?;

    let (remaining_conflict_paths, recommended_next_commands) = remaining(cwd)?;
    if json {
        return output::print_json(&ConflictResolvedJson {
            schema_version: SCHEMA_VERSION,
            context: "checkout".to_string(),
            paths,
            remaining_conflict_count: remaining_conflict_paths.len(),
            remaining_conflict_paths,
            recommended_next_commands,
        });
    }
    for path in &paths {
        let kept = if ctx.work_tree.join(path).symlink_metadata().is_ok() {
            "keeping the file on disk"
        } else {
            "leaving it deleted"
        };
        output::success(&format!("Resolved '{path}' by {kept}."));
    }
    print_next(remaining_conflict_paths.len(), &recommended_next_commands);
    Ok(())
}

fn print_next(remaining: usize, next_commands: &[String]) {
    if remaining > 0 {
        output::info("Run `oak conflict show` to inspect remaining conflicts.");
    } else if let Some(next) = next_commands.first() {
        output::info(&format!("Run `{next}` to continue."));
    }
}

/// Sidecar state files: the work tree's `.oak/` when present, else the
/// repo's oak_dir.
fn state_file_path(ctx: &crate::resolve::RepoContext, name: &str) -> std::path::PathBuf {
    let in_tree = ctx.work_tree.join(".oak").join(name);
    if in_tree.exists() {
        in_tree
    } else {
        ctx.oak_dir.join(name)
    }
}

struct ConflictSnapshot {
    in_progress: bool,
    kind: Option<String>,
    conflict_paths: Vec<String>,
    conflicts: Vec<ConflictPathJson>,
    next_commands: Vec<String>,
    state: ConflictStateFactsJson,
}

fn checkout_snapshot(path: &Path) -> Result<ConflictSnapshot> {
    let ctx = crate::resolve::resolve(path)?;
    let sync_head_path = state_file_path(&ctx, "SYNC_HEAD");
    let sync_state_path = state_file_path(&ctx, "SYNC_STATE");

    let mut state = ConflictStateFactsJson::default();
    let mut kind = None;
    let mut conflict_paths = Vec::new();
    let mut next_commands = Vec::new();
    let mut recorded_conflict_paths = false;

    if let Some(interrupted) = crate::worktree_update::pending(&ctx.oak_dir) {
        // Not a conflict, but the same question — "is an operation half
        // done here?" — and until it is recovered nothing else can proceed.
        kind = Some("interrupted_update".to_string());
        next_commands = interrupted.next_commands;
    } else if sync_head_path.exists() {
        let sync_head = read_sync_head(&sync_head_path)?;
        state.sync_head = Some(sync_head);
        let sync_state = read_checkout_sync_state(&sync_state_path)?;
        if let Some(sync_state) = sync_state {
            conflict_paths = sync_state.conflict_paths.clone();
            recorded_conflict_paths = true;
            state.sync_state = Some(SyncStateFactsJson {
                merged_manifest_hash: Some(sync_state.merged_manifest_hash),
            });
        } else {
            let ignore = oak_core::IgnorePatterns::new(&ctx.work_tree)?;
            conflict_paths = crate::commands::merge::find_conflict_markers(
                &ctx.work_tree,
                &ctx.work_tree,
                &ignore,
            )?;
        }
        kind = Some("sync".to_string());
        next_commands = crate::work_state::checkout_progress_state(&ctx)
            .json
            .next_commands;
    }

    conflict_paths.sort();
    conflict_paths.dedup();
    let (unmarked, undecided) = if recorded_conflict_paths {
        let repo = ctx.open()?;
        (
            crate::unmarked_conflicts::all(&ctx.work_tree, repo.as_ref())?,
            crate::unmarked_conflicts::undecided(&ctx.work_tree, repo.as_ref())?,
        )
    } else {
        Default::default()
    };
    let mut conflicts = conflict_facts(&ctx.work_tree, &conflict_paths, recorded_conflict_paths);
    for conflict in &mut conflicts {
        note_unmarked(conflict, &unmarked, &undecided);
    }
    // `--continue` would refuse; `show` has each file's `choices`.
    if !undecided.is_empty() && next_commands.iter().any(|c| c == "oak pull --continue") {
        next_commands = vec![
            "oak conflict show --json".to_string(),
            "oak pull --abort".to_string(),
        ];
    }

    Ok(ConflictSnapshot {
        in_progress: kind.is_some(),
        kind,
        conflict_paths,
        conflicts,
        next_commands,
        state,
    })
}

fn read_sync_head(path: &Path) -> Result<SyncHeadJson> {
    let raw = fs::read_to_string(path)?;
    let mut lines = raw.lines();
    let parent_branch = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt SYNC_HEAD".to_string()))?
        .to_string();
    let branch = lines
        .next()
        .ok_or_else(|| OakError::MergeFailed("corrupt SYNC_HEAD".to_string()))?
        .to_string();
    let parent_head = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let reseed_old_tip = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok(SyncHeadJson {
        parent_branch,
        branch,
        parent_head,
        reseed_old_tip,
    })
}

fn read_checkout_sync_state(path: &Path) -> Result<Option<CheckoutSyncState>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    serde_json::from_str(&raw).map(Some).map_err(|e| {
        OakError::Io(std::io::Error::other(format!(
            "invalid checkout sync state: {e}"
        )))
    })
}

fn conflict_facts(root: &Path, paths: &[String], recorded: bool) -> Vec<ConflictPathJson> {
    paths
        .iter()
        .map(|path| {
            let file_path = root.join(path);
            let content = fs::read_to_string(&file_path).ok();
            let exists = file_path.exists();
            let has_conflict_markers = content
                .as_deref()
                .is_some_and(crate::commands::merge::content_has_conflict_markers);
            let has_marker_lines = content
                .as_deref()
                .is_some_and(crate::commands::merge::content_has_conflict_marker_delimiter);
            ConflictPathJson {
                path: path.clone(),
                recorded,
                exists,
                has_conflict_markers,
                has_marker_lines,
                resolution_state: if has_conflict_markers {
                    "unresolved".to_string()
                } else if exists {
                    "resolved_or_binary".to_string()
                } else {
                    "missing".to_string()
                },
                can_take: has_conflict_markers,
                conflict_kind: "content".to_string(),
                needs_decision: false,
                choices: Vec::new(),
            }
        })
        .collect()
}

fn note_unmarked(
    conflict: &mut ConflictPathJson,
    unmarked: &BTreeMap<String, Unmarked>,
    undecided: &BTreeMap<String, Unmarked>,
) {
    let Some(why) = unmarked.get(&conflict.path) else {
        return;
    };
    conflict.conflict_kind = why.as_str().to_string();
    conflict.can_take = true;
    if !why.has_markers() {
        // Oak wrote none into this file: such a line is the file's own.
        conflict.has_conflict_markers = false;
        conflict.has_marker_lines = false;
    }
    conflict.choices = crate::unmarked_conflicts::choices(&conflict.path).to_vec();
    conflict.needs_decision = undecided.contains_key(&conflict.path);
    if conflict.needs_decision {
        conflict.resolution_state = "unresolved".to_string();
    } else if !conflict.has_conflict_markers {
        conflict.resolution_state = "resolved".to_string();
    }
}

fn take_side_from_markers(content: &str, side: TakeSide) -> Option<String> {
    take_side_from_markers_with_markers(
        content,
        side,
        OURS_MARKER,
        BASE_MARKER,
        SEPARATOR_MARKER,
        THEIRS_MARKER,
    )
}

/// Keep one side of every conflict block. Blocks may be two-way
/// (`<<<<<<<` / `=======` / `>>>>>>>`) or diff3 — diffy's default, which adds
/// a `|||||||` base section before the separator. The base section belongs to
/// neither side and is always dropped. Any marker that could be read as more
/// than one block boundary makes the whole file malformed (`None`).
fn take_side_from_markers_with_markers(
    content: &str,
    side: TakeSide,
    ours_marker: &str,
    base_marker: &str,
    separator_marker: &str,
    theirs_marker: &str,
) -> Option<String> {
    enum State {
        Normal,
        Ours,
        SkipOurs,
        Base,
        Theirs,
        SkipTheirs,
    }

    let mut state = State::Normal;
    let mut out = String::with_capacity(content.len());
    let mut saw_conflict = false;
    let mut closed_block = false;

    for line in split_lines_keep_endings(content) {
        match (&state, side) {
            (State::Normal, _) if line.starts_with(ours_marker) => {
                saw_conflict = true;
                closed_block = false;
                state = match side {
                    TakeSide::Ours => State::Ours,
                    TakeSide::Theirs => State::SkipOurs,
                };
            }
            (State::Normal, _)
                if closed_block
                    && (line.starts_with(theirs_marker)
                        || line.starts_with(base_marker)
                        || is_separator_line(line, separator_marker)) =>
            {
                return None;
            }
            (State::Normal, _) => out.push_str(line),
            (State::Ours, TakeSide::Ours) if is_separator_line(line, separator_marker) => {
                state = State::SkipTheirs;
            }
            (State::Ours, TakeSide::Ours) | (State::SkipOurs, TakeSide::Theirs)
                if line.starts_with(base_marker) =>
            {
                state = State::Base;
            }
            (State::Ours, TakeSide::Ours) => out.push_str(line),
            (State::SkipOurs, TakeSide::Theirs) if is_separator_line(line, separator_marker) => {
                state = State::Theirs;
            }
            (State::SkipOurs, TakeSide::Theirs) => {}
            (State::Base, _) if is_separator_line(line, separator_marker) => {
                state = match side {
                    TakeSide::Ours => State::SkipTheirs,
                    TakeSide::Theirs => State::Theirs,
                };
            }
            (State::Base, _)
                if line.starts_with(base_marker) || line.starts_with(theirs_marker) =>
            {
                return None;
            }
            (State::Base, _) => {}
            (State::Theirs, TakeSide::Theirs) if line.starts_with(theirs_marker) => {
                closed_block = true;
                state = State::Normal;
            }
            (State::Theirs, TakeSide::Theirs)
                if line.starts_with(base_marker) || is_separator_line(line, separator_marker) =>
            {
                return None;
            }
            (State::Theirs, TakeSide::Theirs) => out.push_str(line),
            (State::SkipTheirs, TakeSide::Ours) if line.starts_with(theirs_marker) => {
                closed_block = true;
                state = State::Normal;
            }
            (State::SkipTheirs, TakeSide::Ours)
                if line.starts_with(base_marker) || is_separator_line(line, separator_marker) =>
            {
                return None;
            }
            (State::SkipTheirs, TakeSide::Ours) => {}
            _ => return None,
        }
    }

    match state {
        State::Normal if saw_conflict => Some(out),
        _ => None,
    }
}

fn is_separator_line(line: &str, separator_marker: &str) -> bool {
    line.trim_end_matches(['\r', '\n']) == separator_marker
}

fn split_lines_keep_endings(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = s.split_inclusive('\n').collect();
    let consumed: usize = lines.iter().map(|l| l.len()).sum();
    if consumed < s.len() {
        lines.push(&s[consumed..]);
    }
    lines
}

fn print_status_json(snapshot: &ConflictSnapshot, context: &str) -> Result<()> {
    output::print_json(&ConflictStatusJson {
        schema_version: SCHEMA_VERSION,
        context: context.to_string(),
        in_progress: snapshot.in_progress,
        kind: snapshot.kind.clone(),
        conflict_paths: snapshot.conflict_paths.clone(),
        recommended_next_commands: snapshot.next_commands.clone(),
        state: snapshot.state.clone(),
    })
}

fn print_show_json(snapshot: &ConflictSnapshot, context: &str) -> Result<()> {
    output::print_json(&ConflictShowJson {
        schema_version: SCHEMA_VERSION,
        context: context.to_string(),
        in_progress: snapshot.in_progress,
        kind: snapshot.kind.clone(),
        conflict_paths: snapshot.conflict_paths.clone(),
        conflicts: snapshot.conflicts.clone(),
        recommended_next_commands: snapshot.next_commands.clone(),
        state: snapshot.state.clone(),
    })
}

fn print_status_human(snapshot: &ConflictSnapshot, context: &str) {
    output::print_line(&format!("Context: {context}"));
    output::print_line(&format!(
        "In progress: {}",
        if snapshot.in_progress { "yes" } else { "no" }
    ));
    if let Some(kind) = snapshot.kind.as_deref() {
        output::print_line(&format!("Kind: {kind}"));
    }
    if snapshot.conflict_paths.is_empty() {
        output::print_line("Conflict paths: none");
    } else {
        output::print_line(&format!(
            "Conflict paths ({}):",
            snapshot.conflict_paths.len()
        ));
        for path in &snapshot.conflict_paths {
            output::print_line(&format!("  {path}"));
        }
    }
    if !snapshot.next_commands.is_empty() {
        output::print_line("Recommended:");
        for cmd in &snapshot.next_commands {
            output::print_line(&format!("  {cmd}"));
        }
    }
}

fn print_show_human(snapshot: &ConflictSnapshot, context: &str) {
    output::print_line(&format!("Context: {context}"));
    output::print_line(&format!(
        "In progress: {}",
        if snapshot.in_progress { "yes" } else { "no" }
    ));
    if let Some(kind) = snapshot.kind.as_deref() {
        output::print_line(&format!("Kind: {kind}"));
    }
    if snapshot.conflicts.is_empty() {
        output::print_line("Conflicts: none");
    } else {
        output::print_line(&format!("Conflicts ({}):", snapshot.conflicts.len()));
        for conflict in &snapshot.conflicts {
            output::print_line(&format!("  {}", conflict.path));
            output::print_line(&format!("    resolution: {}", conflict.resolution_state));
            output::print_line(&format!(
                "    conflict markers: {}",
                yes_no(conflict.has_conflict_markers)
            ));
            if conflict.has_marker_lines && !conflict.has_conflict_markers {
                output::print_line("    stray marker lines: yes (--continue will refuse)");
            }
            output::print_line(&format!("    can take: {}", yes_no(conflict.can_take)));
            if conflict.needs_decision {
                output::print_line(&format!(
                    "    no markers to edit ({}); run one of:",
                    conflict.conflict_kind.replace('_', " ")
                ));
                for choice in &conflict.choices {
                    output::print_line(&format!("      {choice}"));
                }
            }
        }
    }
    if !snapshot.next_commands.is_empty() {
        output::print_line("Recommended:");
        for cmd in &snapshot.next_commands {
            output::print_line(&format!("  {cmd}"));
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn warn_if_unbalanced_delimiters(path: &str, content: &str) {
    let imbalances = unbalanced_delimiter_pairs(content);
    if imbalances.is_empty() {
        return;
    }
    let details: Vec<String> = imbalances
        .into_iter()
        .map(|(open, close, opens, closes)| {
            format!("'{open}{close}' ({opens} open, {closes} close)")
        })
        .collect();
    output::warning(&format!(
        "'{path}' may have unbalanced delimiters after take: {}",
        details.join(", ")
    ));
}

/// `take` only rewrites the blocks it can parse, so marker lines outside them
/// (or nested inside a kept side) survive and would block `--continue`.
fn warn_if_marker_lines_remain(path: &str, content: &str) {
    if crate::commands::merge::content_has_conflict_marker_delimiter(content) {
        output::warning(&format!(
            "'{path}' still has column-0 conflict marker lines after take; remove them before continuing"
        ));
    }
}

fn unbalanced_delimiter_pairs(content: &str) -> Vec<(char, char, usize, usize)> {
    const PAIRS: &[(char, char)] = &[('(', ')'), ('[', ']'), ('{', '}')];
    PAIRS
        .iter()
        .filter_map(|&(open, close)| {
            let opens = content.chars().filter(|c| *c == open).count();
            let closes = content.chars().filter(|c| *c == close).count();
            (opens != closes).then_some((open, close, opens, closes))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{take_side_from_markers, unbalanced_delimiter_pairs, TakeSide, BASE_MARKER};

    #[test]
    fn takes_ours_from_multiple_marker_blocks() {
        let input = "a\n<<<<<<< ours\nours1\n=======\ntheirs1\n>>>>>>> theirs\nb\n<<<<<<< ours\nours2\n=======\ntheirs2\n>>>>>>> theirs\n";
        assert_eq!(
            take_side_from_markers(input, TakeSide::Ours).unwrap(),
            "a\nours1\nb\nours2\n"
        );
    }

    #[test]
    fn takes_theirs_from_multiple_marker_blocks() {
        let input = "a\n<<<<<<< ours\nours1\n=======\ntheirs1\n>>>>>>> theirs\nb\n";
        assert_eq!(
            take_side_from_markers(input, TakeSide::Theirs).unwrap(),
            "a\ntheirs1\nb\n"
        );
    }

    #[test]
    fn rejects_ambiguous_theirs_marker_inside_theirs_content() {
        let input =
            "<<<<<<< ours\nours\n=======\n>>>>>>> weird content\nmore theirs\n>>>>>>> main\n";
        assert!(take_side_from_markers(input, TakeSide::Ours).is_none());
        assert!(take_side_from_markers(input, TakeSide::Theirs).is_none());
    }

    /// diffy's default conflict style is diff3, so every block the CLI
    /// writes carries a `||||||| original` base section. Neither side may
    /// keep the base marker or the base lines.
    #[test]
    fn takes_each_side_from_diff3_block_dropping_base_section() {
        let input =
            "a\n<<<<<<< feature\nours\n||||||| original\nbase\n=======\ntheirs\n>>>>>>> main\nb\n";
        assert_eq!(
            take_side_from_markers(input, TakeSide::Ours).unwrap(),
            "a\nours\nb\n"
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Theirs).unwrap(),
            "a\ntheirs\nb\n"
        );
    }

    #[test]
    fn takes_each_side_from_multiple_diff3_blocks() {
        let input = concat!(
            "a\n",
            "<<<<<<< feature\nours1\nours1b\n||||||| original\nbase1\nbase1b\n=======\ntheirs1\n>>>>>>> main\n",
            "b\n",
            "<<<<<<< feature\nours2\n||||||| original\nbase2\n=======\ntheirs2\ntheirs2b\n>>>>>>> main\n",
            "c\n",
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Ours).unwrap(),
            "a\nours1\nours1b\nb\nours2\nc\n"
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Theirs).unwrap(),
            "a\ntheirs1\nb\ntheirs2\ntheirs2b\nc\n"
        );
    }

    #[test]
    fn takes_each_side_from_crlf_diff3_block() {
        let input = "a\r\n<<<<<<< feature\r\nours\r\n||||||| original\r\nbase\r\n=======\r\ntheirs\r\n>>>>>>> main\r\nb\r\n";
        assert_eq!(
            take_side_from_markers(input, TakeSide::Ours).unwrap(),
            "a\r\nours\r\nb\r\n"
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Theirs).unwrap(),
            "a\r\ntheirs\r\nb\r\n"
        );
    }

    /// Both sides added lines where the base had none: diffy still writes
    /// the base marker, followed directly by the separator.
    #[test]
    fn takes_each_side_from_diff3_block_with_empty_base_section() {
        let input =
            "a\n<<<<<<< feature\nours\n||||||| original\n=======\ntheirs\n>>>>>>> main\nb\n";
        assert_eq!(
            take_side_from_markers(input, TakeSide::Ours).unwrap(),
            "a\nours\nb\n"
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Theirs).unwrap(),
            "a\ntheirs\nb\n"
        );
    }

    #[test]
    fn takes_each_side_from_mixed_diff3_and_two_way_blocks() {
        let input = concat!(
            "<<<<<<< feature\nours1\n||||||| original\nbase1\n=======\ntheirs1\n>>>>>>> main\n",
            "mid\n",
            "<<<<<<< feature\nours2\n=======\ntheirs2\n>>>>>>> main\n",
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Ours).unwrap(),
            "ours1\nmid\nours2\n"
        );
        assert_eq!(
            take_side_from_markers(input, TakeSide::Theirs).unwrap(),
            "theirs1\nmid\ntheirs2\n"
        );
    }

    /// End to end against the merge that actually writes conflict files:
    /// taking a side of a fully conflicting edit restores that side's text.
    #[test]
    fn takes_each_side_from_real_conflict_content() {
        let base = "head\nshared\nline\ntail\n";
        let ours = "head\nours edit\ntail\n";
        let theirs = "head\ntheirs edit\nmore theirs\ntail\n";
        let merged =
            crate::commands::merge::create_conflict_content(base, ours, theirs, "feature", "main");
        assert!(merged.conflicted, "{}", merged.content);
        assert!(
            merged.content.lines().any(|l| l.starts_with(BASE_MARKER)),
            "expected a diff3 base section:\n{}",
            merged.content
        );
        assert_eq!(
            take_side_from_markers(&merged.content, TakeSide::Ours).unwrap(),
            ours
        );
        assert_eq!(
            take_side_from_markers(&merged.content, TakeSide::Theirs).unwrap(),
            theirs
        );
    }

    #[test]
    fn rejects_out_of_place_base_markers() {
        let malformed = [
            // A second base marker inside the base section.
            "<<<<<<< feature\nours\n||||||| original\nbase\n||||||| again\n=======\ntheirs\n>>>>>>> main\n",
            // A base marker inside the theirs section.
            "<<<<<<< feature\nours\n=======\ntheirs\n||||||| original\nbase\n>>>>>>> main\n",
            // A base marker in plain content after a closed block.
            "<<<<<<< feature\nours\n||||||| original\nbase\n=======\ntheirs\n>>>>>>> main\n||||||| original\n",
            // A block closed from the base section, with no separator.
            "<<<<<<< feature\nours\n||||||| original\nbase\n>>>>>>> main\nafter\n",
            // A file that ends inside the base section.
            "<<<<<<< feature\nours\n||||||| original\nbase\n",
        ];
        for input in malformed {
            assert!(
                take_side_from_markers(input, TakeSide::Ours).is_none(),
                "ours should be rejected:\n{input}"
            );
            assert!(
                take_side_from_markers(input, TakeSide::Theirs).is_none(),
                "theirs should be rejected:\n{input}"
            );
        }
    }

    #[test]
    fn detects_unbalanced_delimiter_pairs() {
        assert_eq!(
            unbalanced_delimiter_pairs("fn open() {"),
            vec![('{', '}', 1, 0)]
        );
        assert_eq!(unbalanced_delimiter_pairs("(open"), vec![('(', ')', 1, 0)]);
        assert!(unbalanced_delimiter_pairs("balanced () and [] and {}").is_empty());
    }
}
