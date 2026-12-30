use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use dialoguer::Confirm;
use oak_core::{Branch, MetadataKey, OakError, Result};
use oak_core::{Repository, SqliteRepository};

use crate::output;

/// Whether `oak_dir` already holds a repository that must not be overwritten.
///
/// A `.oak/` without its database is an incomplete repository, or just tracked
/// content such as `.oak/attributes`,
/// so it may be completed in place. A database or an interrupted clone means
/// there is already something to keep, and a `.oak` that isn't a directory
/// can't hold one.
pub fn oak_dir_holds_repository(oak_dir: &Path) -> bool {
    oak_dir.join("oak.db").exists()
        || oak_dir.join("CLONE_IN_PROGRESS").exists()
        || (oak_dir.exists() && !oak_dir.is_dir())
}

/// Initialize a new local-only Oak repository.
///
/// `interactive` controls the optional setup prompts (git-history import,
/// `AGENTS.md`). The caller decides — rather
/// than this function probing the TTY itself — so in-process callers like
/// tests can force a non-interactive init even when stdin happens to be a
/// terminal. The real CLI passes `std::io::stdin().is_terminal()`.
/// What `oak init` created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOutcome {
    /// The branch the new repository starts on.
    pub branch: String,
    /// Commits imported from an existing git repository (0 when none).
    pub imported_commits: usize,
    /// What the git import brought across and left out, when one ran.
    pub import: Option<crate::commands::git_clone::ImportReport>,
    /// Whether `AGENTS.md` was written.
    pub agents_md_written: bool,
}

/// Undo a repository `oak init` just created: its database files, and the
/// `.oak/` directory itself when init made it and nothing else is in it.
fn remove_new_repository(oak_dir: &Path, oak_dir_existed: bool) {
    for name in ["oak.db", "oak.db-wal", "oak.db-shm", "oak.db-journal"] {
        let _ = fs::remove_file(oak_dir.join(name));
    }
    if !oak_dir_existed {
        let _ = fs::remove_dir(oak_dir);
    }
}

/// The git repository `path` is a subfolder of. A git repository in the home
/// directory (dotfiles) isn't about the projects under it.
fn enclosing_git_repository(path: &Path) -> Option<PathBuf> {
    let path = crate::pathutil::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    path.ancestors()
        .skip(1)
        .take_while(|dir| {
            !oak_dir_holds_repository(&dir.join(".oak"))
                && crate::resolve::global_state_reason(dir).is_none()
        })
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// What `oak init` does with an existing `.git` directory in the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHistory {
    /// Ask on a terminal. Without one, refuse rather than guess: starting
    /// empty beside a git history would make the first `oak commit` one
    /// commit holding every file, with the history left behind.
    Ask,
    /// Import the git history (`--import-git`).
    Import,
    /// Start empty and leave `.git` alone (`--no-import-git`).
    Skip,
}

pub fn run(path: &Path, interactive: bool) -> Result<()> {
    run_reporting(path, interactive, GitHistory::Ask, false).map(|_| ())
}

/// [`run`], returning what was created (for the `--json` receipt).
/// `agents_md` writes `AGENTS.md` without asking (`--agents-md`).
pub fn run_reporting(
    path: &Path,
    interactive: bool,
    git: GitHistory,
    agents_md: bool,
) -> Result<InitOutcome> {
    let oak_dir = path.join(".oak");

    // `<home>/.oak` is Oak's global state directory (credentials),
    // never a repository — the same predicate discovery uses, so init never
    // creates a repository that `oak status` would then refuse to open.
    match crate::resolve::global_state_reason(path) {
        Some(None) => {
            return Err(OakError::InvalidArgument(format!(
                "refusing to initialize a repository in your home directory ({}): its .oak/ is Oak's global state directory. Run `oak init` in a project directory instead.",
                path.display()
            )));
        }
        Some(Some(marker)) => {
            return Err(OakError::InvalidArgument(format!(
                "refusing to initialize a repository in {}: its .oak/ contains `{marker}`, which only the per-user ~/.oak directory of Oak before 0.118 holds. If this is not that directory, remove {} and re-run `oak init`; otherwise run `oak init` in a project directory instead.",
                path.display(),
                path.join(".oak").join(marker).display()
            )));
        }
        None => {}
    }
    if fs::symlink_metadata(&oak_dir).is_ok() {
        // Discovery would refuse what this made.
        crate::resolve::refuse_state_from_git(&crate::pathutil::canonicalize(path)?)?;
    }
    if oak_dir_holds_repository(&oak_dir) {
        return Err(OakError::RepoAlreadyExists);
    }

    // If this is a git working tree, offer to import its
    // history rather than starting from an empty oak repo. Same pipeline that
    // `oak clone <git-url>` uses — we just point it at the local work tree
    // instead of cloning first.
    let git_dir = path.join(".git");
    let import_git = if !git_dir.exists() {
        let around = enclosing_git_repository(path);
        match (git, around) {
            (GitHistory::Import, Some(root)) => {
                return Err(OakError::InvalidArgument(format!(
                    "--import-git: {} has no .git to import; it is inside the git repository at {}. Run `oak init --import-git` there.",
                    path.display(),
                    root.display()
                )));
            }
            (GitHistory::Import, None) => {
                return Err(OakError::InvalidArgument(format!(
                    "--import-git: {} has no .git to import",
                    path.display()
                )));
            }
            (GitHistory::Ask, Some(root)) => {
                let start_empty = interactive
                    && Confirm::new()
                        .with_prompt(format!(
                            "This folder is inside the git repository at {}. Start an empty Oak repository here, without its history?",
                            root.display()
                        ))
                        .default(false)
                        .interact()
                        .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
                if !start_empty {
                    return Err(OakError::InvalidArgument(format!(
                        "{} is inside the git repository at {}. Run `oak init --import-git` there to bring its history into Oak, or `oak init --no-import-git` here to start an empty repository.",
                        path.display(),
                        root.display()
                    )));
                }
            }
            (GitHistory::Ask, None) | (GitHistory::Skip, _) => {}
        }
        false
    } else {
        match git {
            GitHistory::Import => true,
            GitHistory::Skip => false,
            GitHistory::Ask if interactive => Confirm::new()
                .with_prompt(
                    "Detected an existing git repository here. Import its history into oak?",
                )
                .default(true)
                .interact()
                .map_err(|e| OakError::Io(std::io::Error::other(e)))?,
            GitHistory::Ask => {
                return Err(OakError::InvalidArgument(format!(
                    "{} is a git repository. Run `oak init --import-git` to bring its history into Oak, or `oak init --no-import-git` to start an empty repository beside it.",
                    path.display()
                )));
            }
        }
    };
    // Read the git history before creating anything, so a repository Oak
    // can't open (or a corrupt one) leaves no half-made `.oak/` behind. What
    // git has checked out becomes `main`, so don't take a side branch or an
    // old commit for it unasked.
    if import_git {
        let head = crate::commands::git_clone::check_importable(path)?;
        if let Some(default) = &head.unexpected {
            let expected = match default {
                Some(name) => format!("not {name}"),
                None => "not a branch".to_string(),
            };
            let import_anyway = interactive
                && Confirm::new()
                    .with_prompt(format!(
                        "Git has {} checked out, {expected}. Import it as Oak's main?",
                        head.source
                    ))
                    .default(false)
                    .interact()
                    .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
            if !import_anyway {
                let switch = match default {
                    Some(name) => format!("Run `git switch {name}`"),
                    None => "Switch git to the branch you want".to_string(),
                };
                return Err(OakError::InvalidArgument(format!(
                    "git has {} checked out, {expected}, and an import makes what is checked out Oak's main. Nothing was imported. {switch}, then run `oak init --import-git` again. To import {} as main, run it on a terminal and say yes.",
                    head.source, head.source
                )));
            }
        }
    }

    // Create .oak directory
    let oak_dir_existed = oak_dir.exists();
    fs::create_dir_all(&oak_dir)?;

    // Initialize SQLite database
    let db_path = oak_dir.join("oak.db");
    let repo = SqliteRepository::open(&db_path)?;

    // Set repo name from directory name
    let repo_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unnamed".to_string());
    repo.set_metadata(MetadataKey::RepoName, &repo_name)?;

    // `main` exists only on the server. Locally the user always works on a
    // branch (parented onto main conceptually). Default to a personal branch
    // named after the author. Falls back to "work" when we can't get a name.
    let branch_name = default_local_branch_name();
    let default_branch = Branch::new(branch_name.clone(), None, Some("main".to_string()));
    repo.store_branch(&default_branch)?;
    repo.set_current_branch(&branch_name)?;

    let report = if import_git {
        // Create the local `main` row that `convert_history` writes into, then
        // replay every git commit onto it, and point the personal branch at
        // the same tip so work starts where git left off.
        //
        // The working tree is left as it is: this is the user's own
        // checkout, and rewriting it from the imported tip would discard
        // uncommitted git changes and delete untracked files. Anything that
        // differs from the last git commit shows up in `oak status` instead.
        // The one exception is files git never checked out at all (see
        // `write_files_git_never_checked_out`), which are written.
        let imported = (|| -> Result<crate::commands::git_clone::ImportReport> {
            let main_branch = Branch::new("main".to_string(), None, None);
            repo.store_branch(&main_branch)?;
            let mut report = crate::commands::git_clone::convert_history(path, &repo, None)?;
            if let Some(tip) = repo.get_branch_head("main")? {
                repo.set_branch_head(&branch_name, &tip)?;
                repo.set_head(&tip)?;
                // Files git never checked out would otherwise read as
                // deleted, and the next `oak commit` would delete them.
                report.checked_out_files =
                    crate::commands::git_clone::write_files_git_never_checked_out(
                        path, &oak_dir, &repo, &tip,
                    )?
                    .len();
            }
            Ok(report)
        })();
        match imported {
            Ok(report) => Some(report),
            Err(e) => {
                // Leave no half-imported repository behind: a retry of
                // `oak init` would otherwise refuse it as already existing.
                drop(repo);
                remove_new_repository(&oak_dir, oak_dir_existed);
                return Err(e);
            }
        }
    } else {
        None
    };
    let imported = report.as_ref().map_or(0, |r| r.commits);

    // An import always says what it did.
    let quiet_stdout = !import_git && !std::io::stdout().is_terminal();

    if !quiet_stdout {
        if imported > 0 {
            output::success(&format!(
                "Initialized repository in {}{}{} with {} commit(s) from git {} as main",
                output::colors::CYAN,
                oak_dir.display(),
                output::colors::RESET,
                imported,
                report.as_ref().map(|r| r.source()).unwrap_or_default(),
            ));
        } else {
            if import_git {
                output::info("Git repository has no commits; oak repo initialized empty.");
            }
            output::success(&format!(
                "Initialized empty repository in {}{}{}",
                output::colors::CYAN,
                oak_dir.display(),
                output::colors::RESET,
            ));
        }
        output::item(&format!(
            "Working on branch {}{}{} (parented onto main)",
            output::colors::CYAN,
            branch_name,
            output::colors::RESET,
        ));
    }
    if let Some(report) = &report {
        report.warn_about_skips();
        // `.git` is the user's own, and may be all that holds this work.
        output::info(&match report.not_imported() {
            Some(left) => {
                format!("Not imported: {left}. They are still in .git, which Oak leaves alone.")
            }
            None => "Your .git is still here. Oak no longer reads it.".to_string(),
        });
    }

    // Offer to write an AGENTS.md so coding agents know this is an Oak repo.
    // AGENTS.md holds the content (Codex, Cursor, … read it directly); a
    // one-line CLAUDE.md `@AGENTS.md` import makes Claude Code — which loads
    // CLAUDE.md, not AGENTS.md — pick up the same instructions without
    // duplicating them.
    let mut agents_md_written = false;
    if !path.join("AGENTS.md").exists() {
        let write = agents_md
            || (interactive
                && Confirm::new()
                    .with_prompt(
                        "Write AGENTS.md so AI coding agents know this is an Oak repository?",
                    )
                    .default(true)
                    .interact()
                    .map_err(|e| OakError::Io(std::io::Error::other(e)))?);
        if write {
            agents_md_written = write_agents_md(path)?;
        } else if !interactive {
            output::info(
                "AGENTS.md, which tells coding agents to use Oak here, wasn't written. `oak init --agents-md` adds it.",
            );
        }
    }

    Ok(InitOutcome {
        branch: branch_name,
        imported_commits: imported,
        import: report,
        agents_md_written,
    })
}

/// Write `AGENTS.md`, and a `CLAUDE.md` that imports it, where they are
/// missing. Returns whether `AGENTS.md` was written.
pub fn write_agents_md(path: &Path) -> Result<bool> {
    let agents_md_path = path.join("AGENTS.md");
    if agents_md_path.exists() {
        output::info("AGENTS.md is already there; left as it is");
        return Ok(false);
    }
    fs::write(&agents_md_path, OAK_AGENTS_MD)?;
    let claude_md_path = path.join("CLAUDE.md");
    if !claude_md_path.exists() {
        fs::write(&claude_md_path, "@AGENTS.md\n")?;
    }
    if std::io::stdout().is_terminal() {
        output::success(
            "Created AGENTS.md (+ CLAUDE.md import) with Oak context for AI coding agents",
        );
    }
    Ok(true)
}

const OAK_AGENTS_MD: &str = r#"# Oak repository

This project uses [Oak](https://oak.space), not Git. Do not run `git` commands here; use `oak`.
Full guide: `oak skill install` or `oak skill show`.

## Task workflow

```bash
oak start "<one-line task summary>" --json  # new sibling worktree + branch from main, described & pushed
cd <worktree>                               # run all task commands inside the worktree
oak commit                                  # checkpoint working progress before a risky change
oak push                                    # publish coherent milestones
oak pull                                    # merge latest main; on CONFLICT: oak conflict status, fix, oak pull --continue
oak diff --branch --stat                    # verify only your files changed
oak diff --branch --print                   # review the full change before testing
```

## Key differences from Git

- **No staging area:** `oak commit [PATHS]` checkpoints everything (or given paths).
- **No commit messages:** `-m` is refused; `oak desc "..."` is the branch narrative and squash-merge message.
- **Local until published:** use `oak push`, `oak commit --push`, or `oak finish`.
- **No stash:** `oak switch -c NAME` carries dirty files; `oak switch -c --clean` discards them from fresh `main`.
- **Prefer `--json`:** responses include `recommended_next_commands`.
- **Non-interactive forms:** use `oak diff --print`/`--stat`/`--json` (bare `oak diff` opens a full-screen viewer in a terminal) and always pass a name to `oak switch`.

## Common commands

```bash
oak status --json --compact # what changed, and what to run next
oak diff --print            # changes vs HEAD
oak log -n 10               # history
oak switch my-feature       # switch branch
```

Merge your own routine, completed changes by default unless the user or repo requires review or a branch-only handoff.
Set the description, test locally after pulling, and check `oak merge --dry-run --json` from a clean worktree.
Only proceed with passing checks, `merge_would_succeed: true`, and no unresolved risk.
An agent's key can push but not merge: push, then run `oak ready` instead.
```bash
oak merge --json            # push and squash into main, then verify the result
```
For review, use `oak finish --desc-file <file> --json` instead. It publishes and removes the worktree.

Run `oak --help` for all commands.
"#;

/// Pick a default name for the user's local branch on this clone.
///
/// Format: `<author>-<rand6hex>` (e.g. `alice-3f2a8b`). The random suffix
/// makes each clone of the same repo get its own server-side branch — two
/// clones by the same user no longer collide on push. Each new branch is
/// cheap (branch-per-session is the expected workflow), so we don't bother
/// trying to recycle prior names.
///
/// Where the name comes from: the locally stored `oak whoami`
/// username for the default remote, then `USER`, then `USERNAME`, falling back
/// to `"work"`. Whitespace, slashes, and uppercase are sanitized.
pub fn default_local_branch_name() -> String {
    format!("{}-{}", author_slug(), random_branch_suffix())
}

/// Sanitize the user name into a branch-safe slug. Public so callers
/// that want the un-suffixed author component (display, search) can reuse
/// the exact same derivation.
pub fn author_slug() -> String {
    let raw = super::credentials::preferred_user_name("work");

    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            'A'..='Z' => c.to_ascii_lowercase(),
            'a'..='z' | '0'..='9' | '-' | '_' => c,
            _ => '-',
        })
        .collect();

    if cleaned.is_empty() || cleaned == "main" {
        "work".to_string()
    } else {
        cleaned
    }
}

/// 6 hex chars from a fresh uuid v4. ~16M combinations is plenty for a
/// per-user, per-server uniqueness check — collisions are vanishingly rare,
/// and a stray collision just surfaces as a regular push conflict the user
/// can resolve by renaming.
pub fn random_branch_suffix() -> String {
    let id = uuid::Uuid::new_v4();
    let bytes = id.as_bytes();
    format!("{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2])
}

#[cfg(test)]
mod tests {
    use super::OAK_AGENTS_MD;

    #[test]
    fn agents_md_uses_surfaced_clean_flag_not_hidden_discard_alias() {
        let contents = OAK_AGENTS_MD;

        assert!(contents.contains("oak switch -c --clean"));
        assert!(!contents.contains("oak switch -c --discard"));
        assert_eq!(contents.matches("\noak merge ").count(), 1);
        // The file is tracked, so it can't name one checkout's branch.
        assert!(!contents.contains("Current branch"));
    }
}
