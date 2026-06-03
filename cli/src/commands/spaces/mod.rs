//! `oak space` — scaffold and manage an "Oak space".
//!
//! An Oak space is a directory where an agent mounts a repo once per task.
//! Each subdirectory under the space is a separate `oak mount` of the same
//! repo — a lazy, on-demand view on its own virtual branch. It plays the
//! role git worktrees do for agent workflows, but without a full clone behind
//! each one: mounts hydrate content lazily, so a fresh task is near-instant.
//!
//! `oak space new <owner>/<repo> [path]` lays down the space directory with the
//! agent-facing `AGENTS.md`, a `CLAUDE.md` pointer, and a `.claude/settings.json`
//! that wires Claude Code's `WorktreeCreate` / `WorktreeRemove` hooks to
//! `oak mount` (see <https://code.claude.com/docs/en/worktrees>).
//!
//! `oak space clean [path]` tears down every mount under the space whose
//! working tree is clean — the finished/merged tasks — leaving dirty mounts
//! alone unless `--force` is given.

use std::fs;
use std::path::{Path, PathBuf};

use oak_core::{OakError, Result};

use crate::commands::parse_owner_repo;
use crate::output;

/// Per-space agent instructions. `{{spec}}` is substituted with `owner/repo`.
const AGENTS_MD_TMPL: &str = include_str!("AGENTS.md.tmpl");

/// `.claude/settings.json` wiring the worktree hooks. Also uses `{{spec}}`.
const SETTINGS_JSON_TMPL: &str = include_str!("settings.json.tmpl");

/// `CLAUDE.md` is a thin pointer so Claude Code (which auto-loads `CLAUDE.md`,
/// not `AGENTS.md`) lands on the real instructions.
const CLAUDE_MD_POINTER: &str =
    "# Oak space\n\nThis directory is an Oak space. See [AGENTS.md](AGENTS.md) for how to\nrun tasks here (one `oak mount` subdirectory per task).\n";

/// Resolve a possibly-relative path against `cwd`.
fn abs(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// `oak space new <spec> [dest]` — scaffold an Oak space for `<owner>/<repo>`.
///
/// Creates the space directory (default `./<repo>`), writes the agent
/// instructions and the Claude Code worktree-hook settings, and leaves the
/// directory ready for per-task `oak mount`s. Refuses to write into a
/// non-empty directory so it never clobbers existing work, and never
/// overwrites a file that's already there.
pub fn new(spec: &str, dest: Option<&Path>, cwd: &Path) -> Result<()> {
    let (owner, repo) = parse_owner_repo(spec)?;
    let canonical_spec = format!("{owner}/{repo}");

    let dir = match dest {
        Some(d) => abs(d, cwd),
        None => cwd.join(&repo),
    };

    // Don't scaffold over an existing non-empty directory — that's almost
    // always a mistake (a checkout, another space, unrelated files).
    if dir.exists() {
        let non_empty = fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if non_empty {
            return Err(OakError::Server(format!(
                "{} already exists and isn't empty; pick a different path for the space.",
                dir.display()
            )));
        }
    }

    fs::create_dir_all(&dir)?;
    fs::create_dir_all(dir.join(".claude"))?;

    let agents = AGENTS_MD_TMPL.replace("{{spec}}", &canonical_spec);
    let settings = SETTINGS_JSON_TMPL.replace("{{spec}}", &canonical_spec);

    write_if_absent(&dir.join("AGENTS.md"), &agents)?;
    write_if_absent(&dir.join("CLAUDE.md"), CLAUDE_MD_POINTER)?;
    write_if_absent(&dir.join(".claude").join("settings.json"), &settings)?;

    output::success(&format!(
        "Created Oak space for {canonical_spec} at {}",
        dir.display()
    ));
    output::info("Next: open a coding agent here, then start a task with:");
    println!("  oak mount start {canonical_spec} ./<task-slug>");
    output::info("Or let an agent drive it — see AGENTS.md in the new space.");
    Ok(())
}

/// Write `contents` to `path` only if nothing is there yet. Scaffolding should
/// be additive: re-running `oak space new` on a half-set-up dir fills the gaps
/// without stomping edits the user (or a previous run) made.
fn write_if_absent(path: &Path, contents: &str) -> Result<()> {
    if path.exists() {
        output::info(&format!(
            "{} already exists, leaving it as-is.",
            path.display()
        ));
        return Ok(());
    }
    fs::write(path, contents)?;
    Ok(())
}

/// `oak space clean [dest]` — tear down finished mounts under a space.
///
/// "Finished" = the mount's overlay is clean (no uncommitted changes), which
/// is the state a task is in after `oak commit` + `oak push` (and merge).
/// Dirty mounts are reported and skipped so in-flight work is never lost,
/// unless `force` is set, in which case they're torn down too.
///
/// Note: this keys off the local overlay, not a server-side merge check — a
/// committed-but-unpushed mount also reads as clean. The conservative move is
/// to push before cleaning; `--force` is the escape hatch for the rest.
pub fn clean(dest: Option<&Path>, cwd: &Path, force: bool) -> Result<()> {
    use crate::commands::mount;

    let root = match dest {
        Some(d) => abs(d, cwd),
        None => cwd.to_path_buf(),
    };
    // The mount registry stores canonical absolute paths; canonicalize the
    // space root the same way so the prefix test matches.
    let root_key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());

    let mut targets: Vec<PathBuf> = mount::state::load_index()?
        .mounts
        .keys()
        .map(PathBuf::from)
        .filter(|p| p.starts_with(&root_key))
        .collect();
    targets.sort();

    if targets.is_empty() {
        output::info(&format!("No mounts under {}.", root.display()));
        return Ok(());
    }

    let mut cleaned = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    for dest in &targets {
        if !force && mount_is_dirty(dest) {
            output::warning(&format!(
                "{}: uncommitted changes — skipping (commit + push, or use --force).",
                dest.display()
            ));
            skipped += 1;
            continue;
        }
        match mount::end(dest, force) {
            Ok(()) => cleaned += 1,
            Err(e) => {
                failed += 1;
                output::warning(&format!("{}: {e}", dest.display()));
            }
        }
    }

    output::success(&format!(
        "Cleaned {cleaned} mount(s); {skipped} skipped (dirty), {failed} failed."
    ));
    Ok(())
}

/// Best-effort dirty check for a mount: any uncommitted overlay content. A
/// missing/unreadable config is treated as not-dirty so cleanup can still
/// proceed (and `mount::end` will surface a real error if something's wrong).
fn mount_is_dirty(dest: &Path) -> bool {
    use crate::commands::mount::state::{load_overlay_meta, lookup_id_for, state_dir_for};

    let Ok(Some(id)) = lookup_id_for(dest) else {
        return false;
    };
    let Ok(state_dir) = state_dir_for(&id) else {
        return false;
    };
    let overlay = load_overlay_meta(&state_dir).unwrap_or_default();
    !overlay.dirty.is_empty() || !overlay.deletions.is_empty() || !overlay.renames.is_empty()
}
