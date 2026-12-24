//! A pull paused on conflicts (`.oak/SYNC_HEAD`): which branch it belongs to,
//! and what may run until it is continued or aborted.
//!
//! The files on disk hold the unfinished merge, and only for the branch that
//! was being pulled. So while that branch is checked out, whatever would
//! record those files, replace them, or move the branch refuses
//! ([`refuse_if_here`], called by every ordinary
//! [`WorkdirLock`](crate::workdir_lock::WorkdirLock) acquisition), and
//! `--continue` / `--abort` refuse everywhere else ([`ensure_can_continue`],
//! [`how_to_abort`]).
//! Older versions let the checkout leave the branch; [`ended_by_switch`] and
//! the refusals' own advice get such a checkout out.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use chrono::{DateTime, Utc};
use oak_core::{Hash, OakError, Repository, Result, SqliteRepository};

use crate::output::shell_quote;

/// Written by `oak pull --abort` before it changes a file: a copy of the
/// `SYNC_HEAD` it is undoing. From then on the files are part merge, part
/// branch, and only finishing the abort makes sense of them.
const ABORTING: &str = "SYNC_ABORT";

const STATE_FILES: [&str; 4] = ["SYNC_HEAD", "SYNC_MSG", "SYNC_STATE", ABORTING];

/// The branch a paused pull belongs to and where it started from.
struct PausedPull {
    /// `None` when the record is too short to name it.
    branch: Option<String>,
    /// The branch's head when the pull paused. `None` in a record written by
    /// a version that did not note it.
    started_from: Option<Hash>,
    paused_at: Option<DateTime<Utc>>,
    aborting: bool,
}

/// Where the checkout stands relative to a paused pull.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    /// On its branch, which has not moved: it can be continued or aborted.
    Here,
    /// On its branch, which has commits made since. Continuing would leave
    /// them out.
    Moved,
    /// Another branch (or a detached commit) is checked out: the files on
    /// disk are not the paused merge's.
    Elsewhere,
}

/// What to tell someone who can't go on until a paused pull is dealt with.
pub(crate) struct Advice {
    pub(crate) message: String,
    pub(crate) next_commands: Vec<String>,
}

impl Advice {
    fn into_error(self) -> OakError {
        OakError::PullPaused {
            message: self.message,
            next_commands: self.next_commands,
        }
    }
}

fn read(oak_dir: &Path) -> Result<Option<PausedPull>> {
    let path = oak_dir.join("SYNC_HEAD");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let line = |n: usize| {
        raw.lines()
            .nth(n)
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
    };
    // A re-parenting pull has always noted the old tip, on the fourth line.
    let started_from = line(3).or_else(|| branch_head_in_state(oak_dir)).map(Hash);
    Ok(Some(PausedPull {
        branch: line(1),
        started_from,
        paused_at: fs::metadata(&path)
            .and_then(|md| md.modified())
            .ok()
            .map(DateTime::from),
        aborting: fs::read_to_string(oak_dir.join(ABORTING)).is_ok_and(|copy| copy == raw),
    }))
}

fn branch_head_in_state(oak_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(oak_dir.join("SYNC_STATE")).ok()?;
    let state: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(state.get("branch_head")?.as_str()?.to_string())
}

impl PausedPull {
    fn standing(&self, repo: &dyn Repository) -> Result<Standing> {
        // A record that names no branch can only be cleared, by `--abort`.
        let Some(branch) = &self.branch else {
            return Ok(Standing::Here);
        };
        if repo.get_current_branch_name()?.as_ref() != Some(branch) {
            return Ok(Standing::Elsewhere);
        }
        let head = repo.get_branch_head(branch)?;
        let moved = match (&self.started_from, &head, self.paused_at) {
            (Some(start), head, _) => head.as_ref() != Some(start),
            (None, Some(head), Some(paused_at)) => repo
                .get_commit(head)?
                .is_some_and(|commit| commit.timestamp > paused_at),
            _ => false,
        };
        Ok(if moved {
            Standing::Moved
        } else {
            Standing::Here
        })
    }

    /// The paused pull's branch can be checked out here.
    fn can_return(&self, repo: &dyn Repository, root: &Path) -> bool {
        self.branch.as_deref().is_some_and(|branch| {
            matches!(repo.get_branch(branch), Ok(Some(_)))
                && crate::commands::worktree::ensure_branch_free(repo, root, branch).is_ok()
        })
    }

    fn advice(&self, repo: &dyn Repository, root: &Path, standing: Standing) -> Advice {
        let branch = self.branch.as_deref().unwrap_or("this branch");
        let commands = |list: &[&str]| list.iter().map(ToString::to_string).collect();
        match standing {
            Standing::Here if self.aborting => Advice {
                message: format!(
                    "`oak pull --abort` in '{branch}' did not finish, so some files are still the \
                     pull's. Run it again"
                ),
                next_commands: commands(&["oak pull --abort"]),
            },
            Standing::Here => Advice {
                message: format!(
                    "`oak pull` is paused on conflicts in '{branch}'. Resolve them and run \
                     `oak pull --continue`, or run `oak pull --abort` to go back to before it"
                ),
                next_commands: commands(&["oak pull --continue", "oak pull --abort"]),
            },
            Standing::Moved => Advice {
                message: format!(
                    "'{branch}' has commits made after its `oak pull` paused on conflicts, and \
                     finishing that pull would leave them out. Run `oak pull --abort` (it changes \
                     no file or commit now), then `oak pull` to merge main again"
                ),
                next_commands: commands(&["oak pull --abort", "oak pull"]),
            },
            Standing::Elsewhere if self.can_return(repo, root) => {
                let switch = format!("oak switch {}", shell_quote(branch));
                let dirty =
                    !crate::commands::commit::worktree_is_clean_without_storing_blobs(repo, root)
                        .unwrap_or(true);
                let mut next_commands = Vec::new();
                let mut first = "";
                if dirty && repo.get_current_branch_name().ok().flatten().is_some() {
                    next_commands.push("oak commit".to_string());
                    first = "`oak commit`, then ";
                }
                next_commands.push(switch.clone());
                next_commands.push("oak pull".to_string());
                Advice {
                    message: format!(
                        "A pull paused on conflicts belongs to '{branch}', which is not checked \
                         out here. Run {first}`{switch}`, which ends it and keeps every commit, \
                         then `oak pull` to merge main again"
                    ),
                    next_commands,
                }
            }
            Standing::Elsewhere => Advice {
                message: format!(
                    "A pull paused on conflicts belongs to '{branch}', which can't be checked out \
                     here any more. Run `oak pull --abort` to forget it; no file changes"
                ),
                next_commands: commands(&["oak pull --abort"]),
            },
        }
    }
}

/// The paused pull recorded in `oak_dir`: where the checkout stands, and what
/// to do about it.
pub(crate) fn pending(
    oak_dir: &Path,
    root: &Path,
    repo: &dyn Repository,
) -> Result<Option<(Standing, Advice)>> {
    let Some(paused) = read(oak_dir)? else {
        return Ok(None);
    };
    let standing = paused.standing(repo)?;
    let advice = paused.advice(repo, root, standing);
    Ok(Some((standing, advice)))
}

fn standing_of(oak_dir: &Path) -> Result<Option<Standing>> {
    let Some(paused) = read(oak_dir)? else {
        return Ok(None);
    };
    let repo = SqliteRepository::open(&oak_dir.join("oak.db"))?;
    paused.standing(&repo).map(Some)
}

/// Whether the files on disk belong to a paused pull. One left behind by
/// switching away does not count.
pub(crate) fn is_here(oak_dir: &Path) -> Result<bool> {
    Ok(standing_of(oak_dir)?.is_some_and(|standing| standing != Standing::Elsewhere))
}

/// Refuse when a pull is paused on the checked-out branch.
pub(crate) fn refuse_if_here(oak_dir: &Path) -> Result<()> {
    if is_here(oak_dir)? {
        return refuse(oak_dir);
    }
    Ok(())
}

/// Refuse when any pull is paused in this checkout: there is room for one.
pub(crate) fn refuse(oak_dir: &Path) -> Result<()> {
    if !oak_dir.join("SYNC_HEAD").exists() {
        return Ok(());
    }
    let repo = SqliteRepository::open(&oak_dir.join("oak.db"))?;
    let root = oak_dir.parent().unwrap_or(oak_dir);
    match pending(oak_dir, root, &repo)? {
        Some((_, advice)) => Err(advice.into_error()),
        None => Ok(()),
    }
}

/// `oak pull --continue` commits the files on disk to the paused pull's
/// branch, so it runs only where they are that merge's.
pub(crate) fn ensure_can_continue(
    oak_dir: &Path,
    root: &Path,
    repo: &dyn Repository,
) -> Result<()> {
    match pending(oak_dir, root, repo)? {
        Some((Standing::Here, _)) if !aborting(oak_dir)? => Ok(()),
        None => Ok(()),
        Some((_, advice)) => Err(advice.into_error()),
    }
}

/// Whether an `oak pull --abort` began putting files back and did not finish.
pub(crate) fn aborting(oak_dir: &Path) -> Result<bool> {
    Ok(read(oak_dir)?.is_some_and(|paused| paused.aborting))
}

/// Note that `oak pull --abort` is about to change files. [`clear`] forgets it.
pub(crate) fn begin_abort(oak_dir: &Path) -> Result<()> {
    let head = fs::read(oak_dir.join("SYNC_HEAD"))?;
    crate::atomic_file::write_atomic(&oak_dir.join(ABORTING), head)?;
    Ok(())
}

/// A new pull is pausing: an old note is not about it.
pub(crate) fn forget_abort(oak_dir: &Path) -> Result<()> {
    match fs::remove_file(oak_dir.join(ABORTING)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// `oak pull --abort` has to be run again; `message` says why.
pub(crate) fn abort_again(message: String) -> OakError {
    OakError::PullPaused {
        message,
        next_commands: vec!["oak pull --abort".to_string()],
    }
}

/// How `oak pull --abort` ends a paused pull.
pub(crate) enum Abort {
    /// Put back the files the pull changed.
    Restore,
    /// Only forget the pull: its branch has moved on, or is gone, so the
    /// files on disk are not its to change.
    Forget,
}

pub(crate) fn how_to_abort(oak_dir: &Path, root: &Path, repo: &dyn Repository) -> Result<Abort> {
    let Some(paused) = read(oak_dir)? else {
        return Ok(Abort::Restore);
    };
    match paused.standing(repo)? {
        Standing::Here => Ok(Abort::Restore),
        Standing::Moved => Ok(Abort::Forget),
        Standing::Elsewhere if !paused.can_return(repo, root) => Ok(Abort::Forget),
        Standing::Elsewhere => Err(paused.advice(repo, root, Standing::Elsewhere).into_error()),
    }
}

/// Forget the paused pull.
pub(crate) fn clear(oak_dir: &Path) -> Result<()> {
    for name in STATE_FILES {
        match fs::remove_file(oak_dir.join(name)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Called before `oak switch` moves to `target`. A checkout that left the
/// paused pull's branch no longer holds its merge, so coming back can't
/// resume it: forget it, before the move makes the record look current.
pub(crate) fn ended_by_switch(oak_dir: &Path, target: &str) -> Result<bool> {
    let ends = read(oak_dir)?.is_some_and(|paused| paused.branch.as_deref() == Some(target))
        && !is_here(oak_dir)?;
    if ends {
        clear(oak_dir)?;
    }
    Ok(ends)
}
