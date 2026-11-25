//! `oak split` — split a branch's commits into independent branches.
//!
//! This is Oak's answer to `git rebase -i`, plus a split step.
//! You take the commits a branch has accumulated on top of `main` and:
//!
//!   * **split** the sequence into several branches,
//!   * **reorder** them, and
//!   * **drop** ones you don't want.
//!
//! A split produces **independent branches off `main`** (every branch
//! parents onto `main`). Each resulting branch is the chosen
//! commits replayed onto the branch's original base. Because the segments are
//! independent, a later segment that actually depends on an earlier one (it
//! edits a file the earlier segment introduced) will **conflict** on replay;
//! split reports the conflicting paths and changes nothing rather than
//! producing a branch that can't stand on its own.
//!
//! The edit is a `rebase -i`-style todo list, `oak split --plan <file|->`.
//! `--dry-run` prints the resulting structure without writing anything.

use std::io::Read;
use std::path::Path;

use std::collections::HashMap;

use oak_core::{Branch, Commit, Hash, OakError, Repository, Result, Tree, DEFAULT_BRANCH};

use super::switch::{WorkingDirMove, WorktreeHolds};
use crate::output;

// ---------------------------------------------------------------------------
// Plan model
// ---------------------------------------------------------------------------

/// A parsed, validated plan: an ordered list of segments. Segment 0 is the
/// source branch (rewritten in place); each later segment becomes a new branch
/// off `main`.
struct Plan {
    segments: Vec<Segment>,
}

struct Segment {
    /// `None` for the first segment (the source branch); `Some(name)` for a
    /// split target — a fresh branch off `main`.
    branch: Option<String>,
    /// Commit hashes to replay, in order.
    picks: Vec<Hash>,
}

// ---------------------------------------------------------------------------
// Branch history
// ---------------------------------------------------------------------------

/// The slice of history `split` operates on: the branch's own commits
/// (oldest first) and the commit/root tree they fork from on `main`.
struct BranchHistory {
    /// The commit on `main` this branch forked from, if any. `None` for a root
    /// branch with no parent commit.
    base_commit: Option<Hash>,
    base_root: Hash,
    /// The branch's own commits, oldest first.
    commits: Vec<Commit>,
}

/// Walk back from a branch's head, collecting the commits that belong to it
/// (`branch_name == branch`) until we reach the base commit on the trunk.
fn load_history(repo: &dyn Repository, branch: &str) -> Result<BranchHistory> {
    let head = repo.get_branch_head(branch)?.ok_or_else(|| {
        OakError::InvalidArgument(format!("branch '{branch}' has no head commit"))
    })?;

    let mut chain: Vec<Commit> = Vec::new();
    let mut base_commit: Option<Hash> = None;
    let mut cur = Some(head);
    while let Some(h) = cur {
        let commit = repo
            .get_commit(&h)?
            .ok_or_else(|| OakError::CommitNotFound(h.to_string()))?;
        if commit.branch_name == branch {
            cur = commit.parent_hash.clone();
            chain.push(commit);
        } else {
            // First commit not on this branch is the base on the trunk.
            base_commit = Some(h);
            break;
        }
    }
    chain.reverse(); // oldest first

    if chain.is_empty() {
        return Err(OakError::InvalidArgument(format!(
            "branch '{branch}' has no commits of its own to edit"
        )));
    }

    let base_root = match &base_commit {
        Some(h) => {
            let base = repo
                .get_commit(h)?
                .ok_or_else(|| OakError::CommitNotFound(h.to_string()))?;
            stored_root_or_empty(repo, base.manifest_hash)?
        }
        None => Tree::empty_hash(),
    };

    Ok(BranchHistory {
        base_commit,
        base_root,
        commits: chain,
    })
}

/// `root` when its tree is stored, else the empty tree — a snapshot missing
/// locally replays as empty, as it always has.
fn stored_root_or_empty(repo: &dyn Repository, root: Hash) -> Result<Hash> {
    Ok(if repo.has_tree(&root)? {
        root
    } else {
        Tree::empty_hash()
    })
}

// ---------------------------------------------------------------------------
// Plan parsing
// ---------------------------------------------------------------------------

/// A one-line, human-facing label for a commit (commits carry no message in
/// Oak, so fall back to author + first changed path).
fn summarize(c: &Commit) -> String {
    let first = c.files.first().map(|f| f.path.as_str()).unwrap_or("");
    let n = c.files.len();
    if n == 0 {
        "(empty)".to_string()
    } else if n == 1 {
        first.to_string()
    } else {
        format!("{first} (+{} more)", n - 1)
    }
}

/// Parse a todo-list plan against a branch's history.
fn parse_plan(text: &str, history: &BranchHistory) -> Result<Plan> {
    let resolve = |prefix: &str| -> Result<Hash> {
        let matches: Vec<&Commit> = history
            .commits
            .iter()
            .filter(|c| c.hash.to_string().starts_with(prefix))
            .collect();
        match matches.as_slice() {
            [c] => Ok(c.hash.clone()),
            [] => Err(OakError::InvalidArgument(format!(
                "no commit on this branch matches '{prefix}'"
            ))),
            _ => Err(OakError::InvalidArgument(format!(
                "commit prefix '{prefix}' is ambiguous"
            ))),
        }
    };

    let mut segments: Vec<Segment> = vec![Segment {
        branch: None,
        picks: Vec::new(),
    }];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (i, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let kw = parts.next().unwrap_or("");
        let arg = parts.next();
        let lineno = i + 1;
        match kw {
            "pick" | "p" => {
                let hash = resolve(arg.ok_or_else(|| {
                    OakError::InvalidArgument(format!("line {lineno}: `pick` needs a commit"))
                })?)?;
                if !seen.insert(hash.to_string()) {
                    return Err(OakError::InvalidArgument(format!(
                        "line {lineno}: commit {} listed more than once",
                        hash.short()
                    )));
                }
                segments.last_mut().unwrap().picks.push(hash);
            }
            "drop" | "d" => {
                let hash = resolve(arg.ok_or_else(|| {
                    OakError::InvalidArgument(format!("line {lineno}: `drop` needs a commit"))
                })?)?;
                if !seen.insert(hash.to_string()) {
                    return Err(OakError::InvalidArgument(format!(
                        "line {lineno}: commit {} listed more than once",
                        hash.short()
                    )));
                }
                // Dropped: recorded as accounted-for, but not replayed.
            }
            "split" | "s" => {
                let name = arg
                    .ok_or_else(|| {
                        OakError::InvalidArgument(format!(
                            "line {lineno}: `split` needs a branch name"
                        ))
                    })?
                    .to_string();
                segments.push(Segment {
                    branch: Some(name),
                    picks: Vec::new(),
                });
            }
            other => {
                return Err(OakError::InvalidArgument(format!(
                    "line {lineno}: unknown plan keyword '{other}' (expected pick/drop/split)"
                )));
            }
        }
    }

    // Every original commit must be accounted for, so nothing is silently lost.
    for c in &history.commits {
        if !seen.contains(&c.hash.to_string()) {
            return Err(OakError::InvalidArgument(format!(
                "commit {} is missing from the plan — `pick` or `drop` it explicitly",
                c.hash.short()
            )));
        }
    }
    if segments.iter().all(|s| s.picks.is_empty()) {
        return Err(OakError::InvalidArgument(
            "plan drops every commit — nothing left to keep".to_string(),
        ));
    }
    Ok(Plan { segments })
}

// ---------------------------------------------------------------------------
// Replay engine (pure)
// ---------------------------------------------------------------------------

/// A replay conflict: the commit being replayed and the paths it collided on.
#[derive(Debug)]
struct ReplayConflict {
    paths: Vec<String>,
}

/// The result of [`replay_onto`]: the root after each step, and the trees
/// the replay created (not stored yet).
struct Replay {
    roots: Vec<Hash>,
    trees: Vec<Tree>,
}

/// Replay a sequence of patches onto the tree `base`. Each patch is
/// `(original_parent_root, commit_root)`: the change a commit introduced
/// relative to *its* parent. We carry that change onto the running tree with a
/// tree-level 3-way merge, so reordered / partial sequences compose correctly
/// and a dependency that isn't present surfaces as a conflict. Each step reads
/// only the directories the commit changed.
///
/// `stored` loads trees that already exist. Returns the root after each step
/// (same length as `patches`), or the first conflict encountered.
fn replay_onto<F>(
    base: &Hash,
    patches: &[(Hash, Hash)],
    stored: F,
) -> Result<std::result::Result<Replay, ReplayConflict>>
where
    F: Fn(&Hash) -> Result<Option<Tree>>,
{
    let mut created: HashMap<Hash, Tree> = HashMap::new();
    let mut running = base.clone();
    let mut roots = Vec::with_capacity(patches.len());
    for (parent_root, commit_root) in patches {
        let outcome = {
            let mut fetch = |hash: &Hash| match created.get(hash) {
                Some(tree) => Ok(tree.clone()),
                None => stored(hash)?.ok_or_else(|| OakError::ManifestNotFound(hash.to_string())),
            };
            oak_core::three_way_merge_trees(parent_root, commit_root, &running, &mut fetch)?
        };
        if !outcome.conflicts.is_empty() {
            let paths: Vec<String> = outcome.conflicts.into_iter().map(|c| c.path).collect();
            return Ok(Err(ReplayConflict { paths }));
        }
        created.extend(outcome.trees.into_iter().map(|t| (t.hash.clone(), t)));
        running = outcome.root;
        roots.push(running.clone());
    }
    Ok(Ok(Replay {
        roots,
        trees: created.into_values().collect(),
    }))
}

// ---------------------------------------------------------------------------
// Apply
// ---------------------------------------------------------------------------

/// Result of applying a plan: `(branch_name, new_tip)` per non-empty segment.
/// `worktree` is what the working tree holds when it's on the source branch
/// and moves to the rewritten tip; `None` leaves it alone.
fn apply_plan(
    lock: &crate::workdir_lock::WorkdirLock,
    repo: &dyn Repository,
    root: &Path,
    source_branch: &str,
    history: &BranchHistory,
    plan: &Plan,
    worktree: Option<&WorktreeHolds>,
) -> Result<Vec<(String, Hash)>> {
    // Validate split targets up front so we fail before writing anything.
    for seg in &plan.segments {
        if let Some(name) = &seg.branch {
            if name == DEFAULT_BRANCH {
                return Err(OakError::InvalidArgument(
                    "a split branch can't be named 'main'".to_string(),
                ));
            }
            if name == source_branch || repo.get_branch(name)?.is_some() {
                return Err(OakError::BranchAlreadyExists(name.clone()));
            }
            if seg.picks.is_empty() {
                return Err(OakError::InvalidArgument(format!(
                    "split branch '{name}' would have no commits"
                )));
            }
        }
    }

    // Replay every segment before writing anything: replay is pure, so a
    // later segment's conflict must not leave earlier ones half-applied (the
    // source branch rewritten, or some split branches created).
    let mut replays: Vec<(usize, &Segment, String, Replay)> = Vec::new();
    for (idx, seg) in plan.segments.iter().enumerate() {
        if seg.picks.is_empty() {
            continue;
        }
        let target = seg
            .branch
            .clone()
            .unwrap_or_else(|| source_branch.to_string());

        // Build the patch list for this segment from stored root trees.
        let mut patches: Vec<(Hash, Hash)> = Vec::with_capacity(seg.picks.len());
        for h in &seg.picks {
            let commit = repo
                .get_commit(h)?
                .ok_or_else(|| OakError::CommitNotFound(h.to_string()))?;
            let commit_root = stored_root_or_empty(repo, commit.manifest_hash)?;
            let parent_root = match &commit.parent_hash {
                Some(ph) => {
                    let p = repo
                        .get_commit(ph)?
                        .ok_or_else(|| OakError::CommitNotFound(ph.to_string()))?;
                    stored_root_or_empty(repo, p.manifest_hash)?
                }
                None => Tree::empty_hash(),
            };
            patches.push((parent_root, commit_root));
        }

        // Replay onto the branch's original base — independent of other segments.
        let replay =
            replay_onto(&history.base_root, &patches, |h| repo.get_tree(h))?.map_err(|c| {
                OakError::InvalidArgument(format!(
                    "branch '{target}' can't be built independently: replay conflicts on {}. \
                     These commits depend on changes in another segment — keep dependent commits \
                     in the same branch, or order them so each builds on its own segment.",
                    c.paths.join(", ")
                ))
            })?;
        replays.push((idx, seg, target, replay));
    }

    let mut results: Vec<(String, Hash)> = Vec::new();
    let mut source_tip: Option<Hash> = None;
    let mut source_move: Option<WorkingDirMove> = None;

    for (idx, seg, target, replay) in replays {
        // Create the branch row for split targets (parented on the trunk).
        if seg.branch.is_some() {
            let description = format!("Split from {source_branch}");
            let b = Branch::new(
                target.clone(),
                Some(description),
                Some(DEFAULT_BRANCH.to_string()),
            );
            repo.store_branch(&b)?;
        }

        // Write the rewritten commits, preserving author + timestamp.
        for tree in &replay.trees {
            repo.store_tree(tree)?;
        }
        // The source branch is the first segment, so no ref has moved yet:
        // plan the working-tree move now and check that it can't stop on a
        // missing blob after the refs move.
        if let (Some(holds), 0, None) = (worktree, idx, &seg.branch) {
            let new_root = replay.roots.last().expect("segment had >=1 pick");
            let move_plan = WorkingDirMove::plan(repo, holds, new_root)?;
            move_plan.require_blobs(repo)?;
            source_move = Some(move_plan);
        }
        let mut fetch = |h: &Hash| {
            repo.get_tree(h)?
                .ok_or_else(|| OakError::ManifestNotFound(h.to_string()))
        };
        let mut running = history.base_root.clone();
        let mut parent = history.base_commit.clone();
        for (h, new_root) in seg.picks.iter().zip(replay.roots.iter()) {
            let original = repo
                .get_commit(h)?
                .ok_or_else(|| OakError::CommitNotFound(h.to_string()))?;
            let files = oak_core::diff_trees(
                Some(&running),
                Some(new_root),
                &mut fetch,
                &oak_core::RenameConfig::default(),
            )?;
            let commit = Commit::with_timestamp(
                target.clone(),
                parent.clone(),
                None,
                new_root.clone(),
                original.author.clone(),
                None,
                files,
                original.timestamp,
            )?;
            repo.store_commit(&commit)?;
            parent = Some(commit.hash.clone());
            running = new_root.clone();
        }

        let tip = parent.expect("segment had >=1 pick, so a tip exists");
        let rewrites_checkout = idx == 0 && seg.branch.is_none();
        if rewrites_checkout {
            source_tip = Some(tip.clone());
        }
        // The checked-out branch moves only after its tree did (below), so
        // a process killed while the tree is rewritten leaves refs that
        // still name the snapshot recovery rolls the tree back to.
        if !(rewrites_checkout && source_move.is_some()) {
            repo.set_branch_head(&target, &tip)?;
        }
        results.push((target, tip));
    }

    // If we rewrote the branch the working tree is on, move the tree to the new
    // tip so it isn't left pointing at orphaned history.
    if let (Some(tip), Some(move_plan)) = (&source_tip, &source_move) {
        let worktree_update = move_plan.apply(lock, root, repo)?;
        repo.set_branch_head(&results[0].0, tip)?;
        repo.set_head(tip)?;
        worktree_update.finish();
    }

    Ok(results)
}

/// Print what a plan would do, for `--dry-run`.
fn print_plan_summary(source_branch: &str, history: &BranchHistory, plan: &Plan) {
    output::info(&format!(
        "split of '{source_branch}' ({} commit(s) on base {})",
        history.commits.len(),
        history
            .base_commit
            .as_ref()
            .map(|h| h.short())
            .unwrap_or("<root>"),
    ));
    for (idx, seg) in plan.segments.iter().enumerate() {
        if seg.picks.is_empty() {
            continue;
        }
        let name = seg
            .branch
            .clone()
            .unwrap_or_else(|| format!("{source_branch} (rewritten)"));
        let kind = if idx == 0 {
            "branch"
        } else {
            "new branch off main"
        };
        output::print_line(&format!("  {kind}: {name}"));
        for h in &seg.picks {
            if let Some(c) = history.commits.iter().find(|c| &c.hash == h) {
                output::print_line(&format!("      pick {} {}", c.hash.short(), summarize(c)));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// `oak split` — see module docs.
/// What `oak split` did: the branch it edited, whether anything was written,
/// and each branch the plan wrote with its new head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitOutcome {
    pub branch: String,
    pub written: bool,
    pub branches: Vec<(String, String)>,
}

pub fn run(path: &Path, from: Option<&str>, plan_path: Option<&str>, dry_run: bool) -> Result<()> {
    run_reporting(path, from, plan_path, dry_run).map(|_| ())
}

/// [`run`], returning what was written (for the `--json` receipt).
pub fn run_reporting(
    path: &Path,
    from: Option<&str>,
    plan_path: Option<&str>,
    dry_run: bool,
) -> Result<SplitOutcome> {
    let Some(plan_path) = plan_path else {
        return Err(OakError::InvalidArgument(
            "oak split needs a plan: pass `--plan <file|->` (`oak split --help` has the format, `oak log --oneline` lists the branch's commits)".to_string(),
        ));
    };

    let ctx = crate::resolve::resolve(path)?;
    let root = ctx.work_tree.clone();
    let repo = ctx.open()?;
    let repo_ref = repo.as_ref();

    let editing_current = from.is_none();
    let branch = match from {
        Some(b) => b.to_string(),
        None => repo_ref.get_current_branch_name()?.ok_or_else(|| {
            OakError::InvalidArgument(
                "not on a branch (detached HEAD) — pass --from <branch>".to_string(),
            )
        })?,
    };
    if branch == DEFAULT_BRANCH {
        return Err(OakError::InvalidArgument(
            "'main' has no editable local history".to_string(),
        ));
    }

    // History rewrite + working-tree move: refuse to clobber uncommitted work.
    // The clean check proves a clean tree by tree hash, without flattening
    // HEAD. The tree then holds the branch's snapshot, so moving it to the
    // rewritten tip writes only what differs; `apply_plan` checks the blobs
    // that move needs.
    if !super::commit::worktree_is_clean_without_storing_blobs(repo_ref, &root)? {
        return Err(OakError::UncommittedChanges);
    }
    let worktree = if editing_current {
        Some(WorktreeHolds::after_clean_guard(repo_ref)?)
    } else {
        None
    };

    let history = load_history(repo_ref, &branch)?;

    let plan_text = match plan_path {
        "-" => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(OakError::Io)?;
            s
        }
        p => std::fs::read_to_string(p).map_err(OakError::Io)?,
    };

    let plan = parse_plan(&plan_text, &history)?;

    if dry_run {
        print_plan_summary(&branch, &history, &plan);
        output::info("(dry run — nothing written)");
        return Ok(SplitOutcome {
            branch,
            written: false,
            branches: Vec::new(),
        });
    }

    let lock = crate::workdir_lock::WorkdirLock::acquire(&ctx.oak_dir)?;
    // The plan is read (perhaps from stdin) between the dirty check and the
    // lock. If another Oak writer moved the branch meanwhile, the tree may no longer hold the
    // snapshot the check proved, so rewrite it whole, as before.
    let worktree = match worktree {
        Some(holds) if WorktreeHolds::after_clean_guard(repo_ref)? != holds => {
            Some(WorktreeHolds::Unknown)
        }
        worktree => worktree,
    };
    let results = apply_plan(
        &lock,
        repo_ref,
        &root,
        &branch,
        &history,
        &plan,
        worktree.as_ref(),
    )?;
    let split_count = results.len().saturating_sub(1);
    output::success(&format!(
        "Rewrote '{branch}'{}.",
        if split_count > 0 {
            format!(" and created {split_count} split branch(es)")
        } else {
            String::new()
        }
    ));
    for (name, tip) in &results {
        output::item(&format!("{name} → {}", tip.short()));
    }
    output::info(
        "Review with `oak log`. The source branch was rewritten — push it with `oak push --force`.",
    );
    Ok(SplitOutcome {
        branch,
        written: true,
        branches: results
            .iter()
            .map(|(name, tip)| (name.clone(), tip.to_string()))
            .collect(),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use oak_core::{FileMode, Manifest, ManifestEntry};

    /// Stores `files` as a tree in `store` and returns its root.
    fn tree(store: &mut HashMap<Hash, Tree>, files: &[(&str, &str)]) -> Hash {
        let entries: Vec<ManifestEntry> = files
            .iter()
            .map(|(p, h)| ManifestEntry {
                path: p.to_string(),
                blob_hash: oak_core::hash_string(h),
                mode: FileMode::Regular,
            })
            .collect();
        let built = oak_core::build_tree(&entries).unwrap();
        store.extend(built.trees.into_iter().map(|t| (t.hash.clone(), t)));
        built.root_hash
    }

    fn replay(
        store: &HashMap<Hash, Tree>,
        base: &Hash,
        patches: &[(Hash, Hash)],
    ) -> std::result::Result<Vec<Manifest>, ReplayConflict> {
        let replay = replay_onto(base, patches, |h| Ok(store.get(h).cloned())).unwrap()?;
        let mut all = store.clone();
        all.extend(replay.trees.into_iter().map(|t| (t.hash.clone(), t)));
        let mut fetch = |h: &Hash| Ok(all[h].clone());
        Ok(replay
            .roots
            .iter()
            .map(|root| Manifest {
                hash: root.clone(),
                entries: oak_core::flatten_tree(root, &mut fetch).unwrap(),
            })
            .collect())
    }

    #[test]
    fn replay_disjoint_segments_compose() {
        let mut store = HashMap::new();
        let base = tree(&mut store, &[("a", "1")]);
        // commit1 adds b; commit2 adds c — independent.
        let patches = [
            (
                tree(&mut store, &[("a", "1")]),
                tree(&mut store, &[("a", "1"), ("b", "1")]),
            ),
            (
                tree(&mut store, &[("a", "1"), ("b", "1")]),
                tree(&mut store, &[("a", "1"), ("b", "1"), ("c", "1")]),
            ),
        ];
        let out = replay(&store, &base, &patches).expect("disjoint patches replay cleanly");
        let last = out.last().unwrap();
        assert!(last.get("b").is_some());
        assert!(last.get("c").is_some());
    }

    #[test]
    fn replay_reorder_independent_changes() {
        let mut store = HashMap::new();
        let base = tree(&mut store, &[]);
        // Apply commit2 (adds y) before commit1 (adds x): order-independent adds.
        let patches = [
            (tree(&mut store, &[]), tree(&mut store, &[("y", "1")])),
            (tree(&mut store, &[]), tree(&mut store, &[("x", "1")])),
        ];
        let out = replay(&store, &base, &patches).expect("independent adds reorder cleanly");
        let last = out.last().unwrap();
        assert!(last.get("x").is_some() && last.get("y").is_some());
    }

    #[test]
    fn replay_dependent_segment_conflicts() {
        // A segment that modifies `b` (parent had b=1 → b=2) replayed onto a base
        // where `b` doesn't exist must conflict: it isn't independent off main.
        let mut store = HashMap::new();
        let base = tree(&mut store, &[("a", "1")]);
        let patches = [(
            tree(&mut store, &[("a", "1"), ("b", "1")]),
            tree(&mut store, &[("a", "1"), ("b", "2")]),
        )];
        let err = replay(&store, &base, &patches).expect_err("dependent change conflicts");
        assert!(err.paths.contains(&"b".to_string()));
    }
}
