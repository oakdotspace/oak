use crate::content::{large_change_notice, Version};
use std::collections::HashSet;
use std::io::{self, IsTerminal};
use std::path::Path;

use oak_core::Repository;
use oak_core::{Commit, DiffLine, FileChange, FileDiff, Hash, Result};
use regex::Regex;

use crate::output;
use crate::resolve::RepoContext;

// Re-use switch logic
use super::switch;

/// Default number of commits shown when stdout is a pipe and no `-n` was
/// given. Piped output is read by agents and scripts; an unbounded history
/// dump wastes their context, and the trailing "more" hint says how to widen
/// the window when 20 isn't enough.
pub(crate) const DEFAULT_PIPED_LIMIT: usize = 20;

/// Show the commit history for the current branch
pub fn run(
    path: &Path,
    limit: Option<usize>,
    verbose: bool,
    oneline: bool,
    paths: &[String],
    search: Option<&str>,
    search_regex: Option<&str>,
) -> Result<()> {
    let work_path = path.to_path_buf();
    let ctx = super::diff::DiffWorkspace::resolve(path)?;
    let repo = ctx.open_history()?;

    // Compile the -G pattern once for the whole walk (and fail fast on a bad
    // pattern, before any history is loaded).
    let regex = search_regex.map(compile_search_regex).transpose()?;
    let regex = regex.as_ref();

    // Get current branch name
    let branch_name = repo.get_current_branch_name().ok().flatten();

    let piped = !io::stdout().is_terminal();

    let path_filters = normalized_path_filters(&work_path, &ctx.work_tree, paths)?;
    let searching = search.is_some() || regex.is_some();
    let filtering = !path_filters.is_empty() || searching;

    // Effective limit: explicit `-n` always wins; piped output defaults to
    // a window; `--oneline` uses the same compact-script window; the
    // interactive TUI browses everything.
    let effective_limit = match limit {
        Some(n) => Some(n),
        None if piped || oneline => Some(DEFAULT_PIPED_LIMIT),
        None => None,
    };

    // Cap the walk so "is there more?" is answerable without walking (or
    // loading) the entire history: one commit past an *implicit*
    // piped/oneline window (the extra commit feeds the "more" hint), exactly
    // the window for an explicit `-n`. The cap counts *matches* — filters
    // and pickaxes are evaluated per commit as the walk streams newest to
    // oldest, so `-n 1 -G pat` stops diffing at the first match instead of
    // paying to diff the entire history first (limit-after-filter semantics,
    // as in git, are unchanged — only the evaluation order is).
    let implicit_window = limit.is_none() && (piped || oneline);
    let cap = match (effective_limit, implicit_window) {
        (Some(n), true) => Some(n.saturating_add(1)),
        (Some(n), false) => Some(n),
        (None, _) => None,
    };

    let mut pickaxe =
        searching.then(|| Pickaxe::new(repo.as_ref(), search, regex, &path_filters, false));
    // A compact row says how many files a commit without a message changed,
    // and nothing else about them, so the walk doesn't load the lists. With
    // encrypted paths, names and messages have to be decrypted to be read.
    let compact = (piped || oneline) && !verbose;
    let counts_only = compact && !searching && repo.codec()?.is_none();
    let mut file_counts: HashMap<Hash, usize> = HashMap::new();
    let mut filter_entries = FilterEntries::new(repo.as_ref(), &path_filters)?;
    let mut keep = |commit: &mut Commit| -> Result<bool> {
        if counts_only && branch_name.is_some() {
            if output::commit_subject(commit).is_some() && path_filters.is_empty() {
                return Ok(true);
            }
            let count = repo.count_commit_files(&commit.hash)?;
            if count > 0 {
                file_counts.insert(commit.hash.clone(), count);
                return Ok(path_filters.is_empty()
                    || repo.commit_lists_path(&commit.hash, &path_filters)?);
            }
            // The row of a commit with a message says nothing about its files,
            // so it needn't be known which others it changed.
            if output::commit_subject(commit).is_some() {
                if let Some(changed) = filter_entries.changed(repo.as_ref(), commit)? {
                    return Ok(changed);
                }
                list_changes(repo.as_ref(), commit)?;
                return Ok(touches_paths(commit, &path_filters));
            }
        }
        let derived = derive_display_files(repo.as_ref(), commit, &mut filter_entries)?;
        if !touches_paths(commit, &path_filters) {
            return Ok(false);
        }
        match pickaxe.as_mut() {
            Some(pickaxe) => Ok(pickaxe.evaluate(commit, derived)?.is_some()),
            None => Ok(true),
        }
    };

    // Walk the commit graph from the branch's effective head via parent_hash.
    // Filtering by `commits.branch_name` would miss reachable history on a
    // personal branch created off another branch's tip, since the older
    // commits carry their original branch_name. This walk matches what
    // `oak status` and `oak commit` see at HEAD.
    let commits = match &branch_name {
        Some(name) => {
            let walk = walk_history_from_branch_filtered(
                repo.as_ref(),
                name,
                cap,
                !counts_only,
                &mut keep,
            )?;
            warn_if_history_missing(&walk);
            walk.commits
        }
        None => {
            let mut kept = Vec::new();
            for hash in repo.get_all_commit_hashes()?.into_iter().rev() {
                if cap.is_some_and(|cap| kept.len() >= cap) {
                    break;
                }
                let Some(mut commit) = repo.get_commit(&hash)? else {
                    continue;
                };
                if keep(&mut commit)? {
                    kept.push(commit);
                }
            }
            kept
        }
    };

    if let Some(caveat) = pickaxe.as_ref().and_then(Pickaxe::hydration_caveat) {
        output::warning(&caveat);
    }

    if commits.is_empty() {
        if limit != Some(0) {
            refuse_unknown_path_filters(
                &work_path,
                &ctx.work_tree,
                repo.as_ref(),
                paths,
                searching,
            )?;
        }
        if filtering {
            output::info("No matching commits");
        } else {
            output::info("No commits yet");
        }
        return Ok(());
    }

    // If stdout is not a TTY, fall back to plain-text output: compact
    // one-line-per-commit by default, the detailed block with `-v`.
    // `--oneline` requests the same compact rows even on a TTY.
    if piped || oneline {
        let shown = effective_limit.unwrap_or(commits.len());
        // The "more" hint exists to teach readers that the *implicit* piped
        // window truncated their history and how to widen it. An explicit
        // `-n` is the reader choosing the window — echoing a hint back at
        // them (as git also doesn't) only costs context.
        let truncated = limit.is_none() && (piped || oneline) && commits.len() > shown;
        // The branch being logged is implicit context for every row, so the
        // formatter omits it on rows that match and parenthesizes the rest
        // (e.g. parent-branch history reachable from this branch's tip).
        let current = branch_name.as_deref();
        if verbose {
            for commit in commits.iter().take(shown) {
                output::print_line(&output::format_commit_compact_verbose(commit, current));
            }
        } else {
            for commit in commits.iter().take(shown) {
                let files = file_counts
                    .get(&commit.hash)
                    .copied()
                    .unwrap_or(commit.files.len());
                output::print_line(&output::format_commit_compact_counted(
                    commit, files, current,
                ));
            }
        }
        if truncated {
            // The hint must reproduce the reader's *exact* query — the
            // original cwd-relative `paths` arguments and any `-S`/`-G`
            // filter — with a doubled window. A hint that dropped the
            // filters would send whoever follows it to unrelated commits.
            output::print_line(&output::format_log_more_hint(
                shown,
                oneline,
                paths,
                search,
                search_regex,
            ));
        }
        return Ok(());
    }

    // TTY: apply an explicit `-n` to the TUI's list as before.
    let commits: Vec<_> = if let Some(n) = effective_limit {
        commits.into_iter().take(n).collect()
    } else {
        commits
    };

    // Browsing can take a while: don't keep the walk's snapshot open.
    drop(repo);

    // Launch TUI
    let action = run_tui(commits, branch_name, ctx.checkout_context().clone())?;

    // Handle post-TUI actions
    match action {
        TuiAction::Checkout(hash) => {
            switch::run(&work_path, Some(&hash), true)?;
        }
        TuiAction::CheckoutHead => {
            let ctx = crate::resolve::resolve(&work_path)?;
            let repo = ctx.open()?;
            if let Some(branch) = repo.get_current_branch_name()?.filter(|s| !s.is_empty()) {
                switch::run(&work_path, Some(&branch), false)?;
            } else {
                output::error("No branch to return to");
            }
        }
        TuiAction::None => {}
    }

    Ok(())
}

/// Show commit history as one JSON document on stdout.
pub fn run_json(
    path: &Path,
    limit: Option<usize>,
    paths: &[String],
    search: Option<&str>,
    search_regex: Option<&str>,
) -> Result<()> {
    let ctx = super::diff::DiffWorkspace::resolve(path)?;
    let repo = ctx.open_history()?;
    let branch_name = repo.get_current_branch_name().ok().flatten();

    // Compile the -G pattern once for the whole walk (and fail fast on a bad
    // pattern, before any history is loaded).
    let regex = search_regex.map(compile_search_regex).transpose()?;
    let regex = regex.as_ref();

    let path_filters = normalized_path_filters(path, &ctx.work_tree, paths)?;
    let searching = search.is_some() || regex.is_some();

    // `-n` caps *matches*, evaluated as the walk streams newest to oldest —
    // see `run`. With a pickaxe active the evaluator also records which
    // paths matched per commit, so the JSON rows can carry them without the
    // reader paying for a follow-up diff per commit.
    let mut pickaxe =
        searching.then(|| Pickaxe::new(repo.as_ref(), search, regex, &path_filters, true));
    let mut matched_paths: HashMap<String, Vec<String>> = HashMap::new();
    let mut filter_entries = FilterEntries::new(repo.as_ref(), &path_filters)?;
    let mut keep = |commit: &mut Commit| -> Result<bool> {
        let derived = derive_display_files(repo.as_ref(), commit, &mut filter_entries)?;
        if !touches_paths(commit, &path_filters) {
            return Ok(false);
        }
        match pickaxe.as_mut() {
            Some(pickaxe) => match pickaxe.evaluate(commit, derived)? {
                Some(paths) => {
                    matched_paths.insert(commit.hash.to_string(), paths);
                    Ok(true)
                }
                None => Ok(false),
            },
            None => Ok(true),
        }
    };

    let commits = match &branch_name {
        Some(name) => {
            let walk =
                walk_history_from_branch_filtered(repo.as_ref(), name, limit, true, &mut keep)?;
            warn_if_history_missing(&walk);
            walk.commits
        }
        None => {
            let mut kept = Vec::new();
            for hash in repo.get_all_commit_hashes()?.into_iter().rev() {
                if limit.is_some_and(|cap| kept.len() >= cap) {
                    break;
                }
                let Some(mut commit) = repo.get_commit(&hash)? else {
                    continue;
                };
                if keep(&mut commit)? {
                    kept.push(commit);
                }
            }
            kept
        }
    };

    // Diagnostics stay off the data channel: the honesty caveat goes to
    // stderr like every other warning.
    if let Some(caveat) = pickaxe.as_ref().and_then(Pickaxe::hydration_caveat) {
        output::warning(&caveat);
    }
    if commits.is_empty() && limit != Some(0) {
        refuse_unknown_path_filters(path, &ctx.work_tree, repo.as_ref(), paths, searching)?;
    }

    let json: Vec<output::LogCommitJson> = commits
        .iter()
        .map(|commit| output::LogCommitJson {
            hash: commit.hash.to_string(),
            timestamp: commit.timestamp.to_rfc3339(),
            branch: commit.branch_name.clone(),
            description: output::commit_description_or_subject(commit),
            files_changed: commit.files.len(),
            pickaxe_matched_paths: matched_paths
                .remove(&commit.hash.to_string())
                .unwrap_or_default(),
        })
        .collect();

    output::print_json(&output::LogJson {
        schema_version: output::LOG_SCHEMA_VERSION,
        kind: "log",
        commits: json,
    })
}

/// Older Git imports deliberately omitted the per-commit file index. Derive
/// that display data from the verified trees, including for repositories
/// imported before this fix. Never rewrite stored commits or their hashes.
/// A commit that changed nothing under the path filters keeps an empty list.
/// Whether the list came from the trees.
fn derive_display_files(
    repo: &dyn Repository,
    commit: &mut Commit,
    filters: &mut FilterEntries,
) -> Result<bool> {
    crate::crypt_state::readable_commit(repo, commit)?;
    if !commit.files.is_empty() {
        return Ok(false);
    }
    if filters.changed(repo, commit)? != Some(false) {
        list_changes(repo, commit)?;
    }
    Ok(true)
}

/// Fill in the file changes of a commit that has none recorded.
fn list_changes(repo: &dyn Repository, commit: &mut Commit) -> Result<()> {
    let parent_root = match &commit.parent_hash {
        Some(hash) => match repo.get_commit_links(hash)? {
            Some(parent) => Some(parent.manifest_hash),
            None => {
                output::warning(&format!(
                    "File changes for {} are unavailable: parent {} is not local",
                    commit.hash.short(),
                    hash.short()
                ));
                return Ok(());
            }
        },
        None => None,
    };
    let changes = oak_core::diff_trees(
        parent_root.as_ref(),
        Some(&commit.manifest_hash),
        &mut |hash| super::merge_tree::fetch_tree(repo, hash, "log parent", "log commit"),
        &oak_core::RenameConfig::default(),
    );
    match changes {
        Ok(files) => commit.files = repo.decode_changes(files)?,
        Err(oak_core::OakError::IncompleteManifestData { .. }) => {
            output::warning(&format!(
                "File changes for {} are unavailable: required history trees are not local",
                commit.hash.short()
            ));
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

/// What a tree holds at each of the log's path filters. Two trees that hold
/// the same there differ in nothing the filters match, which is far cheaper
/// to learn than everything two commits differ in.
struct FilterEntries<'a> {
    /// Empty when the filters can't tell: there are none, or the repository
    /// has encrypted paths.
    filters: &'a [String],
    /// The trees last looked up. A walk asks about each parent again as the
    /// next commit.
    seen: Vec<(Hash, Vec<FilterEntry>)>,
    /// One for each filter. Most commits leave most of these trees alone.
    trails: Vec<Trail>,
    /// The commit that comes next if the walk goes on from parent to parent.
    next: Option<Hash>,
    /// How many commits in a row came that way before the first read-ahead.
    walked: usize,
    /// How many commits the next read-ahead covers.
    window: usize,
    /// How many of the commits that come next were read ahead.
    covered: usize,
    /// Whether each of them changed anything at the filters, where known.
    compared: HashMap<Hash, bool>,
}

/// The trees last read on the way to one filter, by depth, and what each held
/// under the next name.
type Trail = Vec<(Hash, Option<oak_core::TreeEntry>)>;

type FilterEntry = Option<(oak_core::TreeEntryKind, oak_core::FileMode, Hash)>;

impl<'a> FilterEntries<'a> {
    fn new(repo: &dyn Repository, filters: &'a [String]) -> Result<Self> {
        Ok(Self {
            filters: if repo.codec()?.is_none() {
                filters
            } else {
                &[]
            },
            seen: Vec::new(),
            trails: vec![Vec::new(); filters.len()],
            next: None,
            walked: 0,
            window: Self::FIRST_WINDOW,
            covered: 0,
            compared: HashMap::new(),
        })
    }

    /// Commits a walk passes one by one before it reads ahead: a short log
    /// shouldn't pay for history it never shows.
    const WALK_FIRST: usize = 64;
    const FIRST_WINDOW: usize = 256;
    const MAX_WINDOW: usize = 4096;
    const THREADS: usize = 8;

    /// Whether `commit` changed anything at the filters. `None` when there's
    /// no telling, such as when a tree isn't stored locally. To be asked once
    /// for each commit of a walk, in order.
    fn changed(&mut self, repo: &dyn Repository, commit: &Commit) -> Result<Option<bool>> {
        if self.filters.is_empty() {
            return Ok(None);
        }
        if let Some(changed) = self.read_ahead(repo, commit)? {
            return Ok(Some(changed));
        }
        let parent = match &commit.parent_hash {
            Some(hash) => match repo.get_commit_links(hash)? {
                Some(parent) => Some(parent.manifest_hash),
                None => return Ok(None),
            },
            None => None,
        };
        let Some(new) = self.look_up(repo, &commit.manifest_hash) else {
            return Ok(None);
        };
        Ok(match parent {
            Some(parent) => self.look_up(repo, &parent).map(|old| old != new),
            None => Some(new.iter().any(Option::is_some)),
        })
    }

    /// Once a walk has gone on for a while, the commits it comes to next are
    /// compared on several threads: unpacking their trees is most of its
    /// time. Where that can't tell, the walk looks for itself.
    fn read_ahead(&mut self, repo: &dyn Repository, commit: &Commit) -> Result<Option<bool>> {
        let expected = std::mem::replace(&mut self.next, commit.parent_hash.clone());
        if expected.as_ref() != Some(&commit.hash) {
            self.walked = 0;
            self.window = Self::FIRST_WINDOW;
            self.covered = 0;
        }
        if self.covered == 0 {
            if self.walked < Self::WALK_FIRST {
                self.walked += 1;
                return Ok(None);
            }
            self.compare_ahead(repo, commit)?;
        }
        self.covered = self.covered.saturating_sub(1);
        Ok(self.compared.get(&commit.hash).copied())
    }

    /// Compare `commit` and the commits before it, each with its parent.
    fn compare_ahead(&mut self, repo: &dyn Repository, commit: &Commit) -> Result<()> {
        self.compared.clear();
        // Only a history snapshot can be read by more threads.
        let Some(sqlite) = repo.as_sqlite() else {
            return Ok(());
        };
        let filters = self.filters;
        let compare = |commits: Vec<(Hash, Hash)>| {
            let mut compared = Vec::new();
            let Some(repo) = sqlite.another_history() else {
                return compared;
            };
            let mut trails = vec![Trail::new(); filters.len()];
            let mut newer = None;
            for (hash, root) in commits {
                let entries = entries_at(&repo, &root, filters, &mut trails);
                if let Some((child, there)) = newer {
                    if let (Some(old), Some(new)) = (&entries, there) {
                        compared.push((child, *old != new));
                    }
                }
                newer = Some((hash, entries));
            }
            compared
        };
        let mut last = (commit.hash.clone(), commit.manifest_hash.clone());
        let mut parent = commit.parent_hash.clone();
        let window = self.window;
        self.window = (window * 4).min(Self::MAX_WINDOW);
        let share = window / Self::THREADS;
        std::thread::scope(|scope| {
            // Each thread starts while the commits for the one after it are
            // still being read.
            let mut threads = Vec::new();
            while self.covered < window && parent.is_some() {
                let mut commits = vec![last.clone()];
                while commits.len() <= share {
                    let Some(hash) = parent.take() else { break };
                    let Some(links) = repo.get_commit_links(&hash)? else {
                        break;
                    };
                    last = (hash, links.manifest_hash);
                    parent = links.parent_hash;
                    commits.push(last.clone());
                }
                self.covered += commits.len() - 1;
                threads.push(scope.spawn(move || compare(commits)));
            }
            for thread in threads {
                self.compared.extend(thread.join().unwrap_or_default());
            }
            Ok(())
        })
    }

    fn look_up(&mut self, repo: &dyn Repository, root: &Hash) -> Option<Vec<FilterEntry>> {
        if let Some((_, entries)) = self.seen.iter().find(|(seen, _)| seen == root) {
            return Some(entries.clone());
        }
        let entries = entries_at(repo, root, self.filters, &mut self.trails)?;
        self.seen.truncate(1);
        self.seen.insert(0, (root.clone(), entries.clone()));
        Some(entries)
    }
}

/// [`entry_at`] for each of `paths`, each with its own trail.
fn entries_at(
    repo: &dyn Repository,
    root: &Hash,
    paths: &[String],
    trails: &mut [Trail],
) -> Option<Vec<FilterEntry>> {
    paths
        .iter()
        .zip(trails)
        .map(|(path, trail)| entry_at(repo, root, path, trail))
        .collect()
}

/// What the tree `root` holds at `path`, or `None` when a tree on the way
/// isn't stored locally. `trail` is where the last lookup of `path` went.
fn entry_at(
    repo: &dyn Repository,
    root: &Hash,
    path: &str,
    trail: &mut Trail,
) -> Option<FilterEntry> {
    let mut tree = root.clone();
    let mut names = path.split('/').enumerate().peekable();
    while let Some((depth, name)) = names.next() {
        if trail.get(depth).is_none_or(|(known, _)| *known != tree) {
            let entry = repo.get_tree_entry(&tree, name).ok()??;
            // What's deeper stays: it holds for whichever tree it names.
            match trail.get_mut(depth) {
                Some(step) => *step = (tree, entry),
                None => trail.push((tree, entry)),
            }
        }
        let Some(entry) = &trail[depth].1 else {
            return Some(None);
        };
        if names.peek().is_none() {
            return Some(Some((entry.kind, entry.mode, entry.hash.clone())));
        }
        if entry.kind != oak_core::TreeEntryKind::Tree {
            return Some(None);
        }
        tree = entry.hash.clone();
    }
    Some(None)
}

/// `oak log` positionals are path filters, not revisions (fb-246). When
/// nothing matched, refuse one that names no file here, in HEAD, or (as
/// nothing matched) in the history before it: a mistyped path, a range or a
/// revision must not look like an empty answer.
fn refuse_unknown_path_filters(
    cwd: &Path,
    work_tree: &Path,
    repo: &dyn Repository,
    paths: &[String],
    searching: bool,
) -> Result<()> {
    let Some(head) = super::hash::head(repo)? else {
        return Ok(());
    };
    let Some(manifest) = repo
        .get_commit_links(&head)?
        .map(|commit| repo.get_manifest(&commit.manifest_hash))
        .transpose()?
        .flatten()
    else {
        return Ok(());
    };
    for arg in paths {
        let target = crate::pathutil::repo_relative_str(cwd, work_tree, arg)?;
        if super::restore::names_a_path(work_tree, &manifest, &target) {
            continue;
        }
        let problem = if looks_like_commit_hash(arg) {
            format!(
                "`oak log` takes path filters, not revisions: there is no file named `{arg}`. \
                 To find that commit use `oak log --oneline` or `oak log -v` (files per commit); \
                 to see its content use `oak diff {arg}` (vs working tree) or `oak show {arg}` (what it changed)."
            )
        } else if looks_like_revision(repo, arg)? {
            format!(
                "`oak log` takes path filters, not revisions: there is no file named `{arg}`. \
                 It shows the current branch; for another one use `oak log --remote --branch NAME`, \
                 and to compare two use `oak diff OLD NEW`."
            )
        } else if searching {
            // The search may be what matched nothing.
            continue;
        } else {
            format!("no file or folder '{arg}' here or in the history stored here")
        };
        return Err(oak_core::OakError::InvalidArgument(problem));
    }
    Ok(())
}

/// `HEAD`, `HEAD~2`, a range such as `main..feature`, or a branch name.
fn looks_like_revision(repo: &dyn Repository, arg: &str) -> Result<bool> {
    let range = arg
        .split('/')
        .any(|part| part.contains("..") && part != "..");
    Ok(range
        || switch::steps_before_head(arg).is_some()
        || arg == oak_core::DEFAULT_BRANCH
        || repo.get_branch(arg)?.is_some())
}

fn looks_like_commit_hash(arg: &str) -> bool {
    (7..=64).contains(&arg.len()) && arg.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Walk the commit graph backward from a branch's effective head, returning
/// commits in newest-first order. The effective head falls back through
/// `parent_branch` when the branch itself has no head yet, mirroring
/// `commit::resolve_effective_head`. Cycle-guarded via a seen set.
///
/// `cap` bounds how many commits are collected — callers that only display
/// `n` commits pass `n + 1` so they learn whether more history exists without
/// paying for a full walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HistoryWalkStop {
    Complete,
    CapReached,
    MissingCommit(Hash),
}

pub(crate) struct HistoryWalk {
    pub(crate) commits: Vec<Commit>,
    pub(crate) stop: HistoryWalkStop,
}

/// Walk a branch's history with a filter: only commits `keep` accepts
/// are collected, and `cap` bounds the *matches*. Because `keep` runs while
/// the walk streams newest→oldest, an expensive predicate (the `-S`/`-G`
/// pickaxe loads and diffs blobs) is evaluated only until the window fills,
/// never over the history behind it.
fn walk_history_from_branch_filtered(
    repo: &dyn Repository,
    branch_name: &str,
    cap: Option<usize>,
    load_files: bool,
    keep: impl FnMut(&mut Commit) -> Result<bool>,
) -> Result<HistoryWalk> {
    let head = resolve_effective_head(repo, branch_name)?;
    walk_ancestry_filtered(repo, head, cap, load_files, keep)
}

/// Walk `head`'s parent chain newest-first, collecting commits `keep`
/// accepts, until `cap` matches are found or the chain ends. Cycle-guarded
/// via a seen set. The early exit is a contract, not an optimization:
/// callers pass predicates that read blobs, so "stop at the cap" is what
/// keeps `oak log -n 1 -G pat` from diffing an entire history. Without
/// `load_files` the commits come with empty file lists.
fn walk_ancestry_filtered(
    repo: &dyn Repository,
    head: Option<Hash>,
    cap: Option<usize>,
    load_files: bool,
    mut keep: impl FnMut(&mut Commit) -> Result<bool>,
) -> Result<HistoryWalk> {
    let mut commits = Vec::new();
    let mut seen: HashSet<Hash> = HashSet::new();
    let mut cur = head;
    let mut stop = HistoryWalkStop::Complete;
    while let Some(hash) = cur.take() {
        if cap.is_some_and(|cap| commits.len() >= cap) {
            stop = HistoryWalkStop::CapReached;
            break;
        }
        if !seen.insert(hash.clone()) {
            continue;
        }
        let commit = if load_files {
            repo.get_commit(&hash)?
        } else {
            repo.get_commit_without_files(&hash)?
        };
        match commit {
            Some(mut commit) => {
                cur = commit.parent_hash.clone();
                if keep(&mut commit)? {
                    commits.push(commit);
                }
            }
            None => {
                stop = HistoryWalkStop::MissingCommit(hash);
                break;
            }
        }
    }
    Ok(HistoryWalk { commits, stop })
}

pub(crate) fn warn_if_history_missing(walk: &HistoryWalk) {
    let HistoryWalkStop::MissingCommit(hash) = &walk.stop else {
        return;
    };
    // Commit in parent chain is missing from local storage — stop the walk
    // rather than erroring. This can happen when the branch head was pinned to
    // a server commit that was never downloaded (e.g. after a clone of an empty
    // repo that later received pushes before the first `oak pull`). Run
    // `oak pull` to bring local storage up to date.
    output::warning(&format!(
        "History truncated: commit {} not in local storage (run 'oak pull' to sync)",
        hash.short()
    ));
}

/// Normalize CLI path filters to repo-root-relative paths so arguments remain
/// cwd-relative when `oak log` is invoked from a subdirectory.
fn normalized_path_filters(cwd: &Path, work_tree: &Path, paths: &[String]) -> Result<Vec<String>> {
    paths
        .iter()
        .map(|p| crate::pathutil::repo_relative_str(cwd, work_tree, p))
        .map(|r| r.map(|p| p.trim_end_matches('/').to_string()))
        .filter(|r| !matches!(r, Ok(p) if p.is_empty()))
        .collect()
}

/// Does this change touch any of the path filters? A filter matches the path
/// exactly or as a directory prefix; renames match on either side.
fn change_matches_paths(change: &FileChange, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let hit = |path: &str| {
        filters.iter().any(|f| {
            path == f
                || (path.starts_with(f.as_str()) && path.as_bytes().get(f.len()) == Some(&b'/'))
        })
    };
    hit(&change.path) || change.old_path.as_deref().is_some_and(hit)
}

/// Does this commit list a change that touches any of the path filters?
fn touches_paths(commit: &Commit, filters: &[String]) -> bool {
    filters.is_empty()
        || commit
            .files
            .iter()
            .any(|change| change_matches_paths(change, filters))
}

/// Compile a `-G` pattern, mapping a bad pattern to a usage error (exit
/// code 2) that carries the regex crate's own diagnostic.
pub(crate) fn compile_search_regex(pattern: &str) -> Result<Regex> {
    Regex::new(pattern).map_err(|e| {
        oak_core::OakError::InvalidArgument(format!("invalid regex for -G/--search-regex: {e}"))
    })
}

/// Streaming pickaxe evaluator for `-S` (term-count delta) and `-G` (regex
/// over added/removed diff lines) — `git log -S` / `git log -G` semantics,
/// composed with `oak log <path>` filters. `search` and `regex` are mutually
/// exclusive (enforced at the CLI boundary).
///
/// Blob hashes come from the commit's and parent's trees, so the pickaxe works
/// even when the recorded `FileChange` rows carry none. Only the changed paths
/// are looked up; a commit that changed many has both manifests indexed
/// instead. On a newest→oldest walk commit N's parent manifest *is* the
/// next-older commit's own, so its index is kept for that.
///
/// Binary and oversized blobs are skipped by *both* pickaxes with the same
/// gate every diff-rendering path uses ([`oak_core::is_binary`] via
/// [`oak_core::binary_or_large_notice`], bounded by
/// `oak_core::MAX_TEXT_DIFF_BYTES`) — matching against them is useless, and
/// running the line differ over them is pathologically slow. This matches
/// `git log -S/-G`, which also ignores binary files.
struct Pickaxe<'a> {
    repo: &'a dyn Repository,
    search: Option<&'a str>,
    regex: Option<&'a Regex>,
    filters: &'a [String],
    /// Collect *every* matched path in a commit (for `--json` rows) instead
    /// of short-circuiting at the first matching file.
    collect_paths: bool,
    /// Files skipped because a recorded blob is not hydrated locally. The
    /// diff of such a file is unknowable, so skipping is the only honest
    /// move — but silently skipping would turn lazy clones into silent
    /// false negatives, so the count feeds [`Pickaxe::hydration_caveat`].
    skipped_unhydrated: usize,
    /// The most recently loaded parent-manifest index, keyed by its
    /// manifest hash; becomes the *commit* index of the next-older commit
    /// in a newest→oldest walk.
    cached_index: Option<(Hash, HashMap<String, Hash>)>,
    /// For `-S`, what was found in each blob: a walk comes to most of them
    /// twice, as the new side of one commit and the old side of a later one.
    counts: HashMap<Hash, TermCount>,
}

/// How often the searched term is in a blob.
#[derive(Clone, Copy)]
enum TermCount {
    /// The blob isn't stored locally.
    Unknown,
    /// Binary or too large, which is never searched.
    Skipped,
    Times(usize),
}

/// The blobs on both sides of a change, old first. `None` where the file isn't
/// there.
type BlobPair = (Option<Hash>, Option<Hash>);

impl<'a> Pickaxe<'a> {
    fn new(
        repo: &'a dyn Repository,
        search: Option<&'a str>,
        regex: Option<&'a Regex>,
        filters: &'a [String],
        collect_paths: bool,
    ) -> Self {
        Pickaxe {
            repo,
            search,
            regex,
            filters,
            collect_paths,
            skipped_unhydrated: 0,
            cached_index: None,
            counts: HashMap::new(),
        }
    }

    /// Does the diff between `commit` and its parent match the pickaxe?
    /// Returns the matched (path-filtered) paths, or `None` for no match.
    /// Unless `collect_paths` is set, the first matching file
    /// short-circuits and the vec holds just that path.
    /// `derived` says that the commit's file list came from its trees.
    fn evaluate(&mut self, commit: &Commit, derived: bool) -> Result<Option<Vec<String>>> {
        let changes: Vec<&FileChange> = commit
            .files
            .iter()
            .filter(|change| change_matches_paths(change, self.filters))
            .collect();
        let blobs: Vec<BlobPair> = if derived {
            changes
                .iter()
                .map(|change| (change.old_blob_hash.clone(), change.new_blob_hash.clone()))
                .collect()
        } else {
            self.recorded_blobs(commit, &changes)?
        };

        let mut matched = Vec::new();
        for (change, (old, new)) in changes.into_iter().zip(blobs) {
            // Either blob unhydrated → the diff is unknowable; skip the
            // file (counted, so the caller can say so) rather than diff
            // real content against phantom emptiness.
            let matches = match self.search {
                Some(term) => match (self.count(term, old)?, self.count(term, new)?) {
                    (TermCount::Unknown, _) | (_, TermCount::Unknown) => None,
                    (TermCount::Times(old), TermCount::Times(new)) => Some(old != new),
                    _ => Some(false),
                },
                None => match (blob_bytes(self.repo, old)?, blob_bytes(self.repo, new)?) {
                    (Some(old), Some(new)) => Some(self.lines_match(&change.path, &old, &new)),
                    _ => None,
                },
            };
            match matches {
                None => self.skipped_unhydrated += 1,
                Some(false) => {}
                Some(true) => {
                    matched.push(change.path.clone());
                    if !self.collect_paths {
                        break;
                    }
                }
            }
        }
        Ok((!matched.is_empty()).then_some(matched))
    }

    /// The blobs of changes as the trees of `commit` and its parent have them.
    fn recorded_blobs(
        &mut self,
        commit: &Commit,
        changes: &[&FileChange],
    ) -> Result<Vec<BlobPair>> {
        /// More changes than this are cheaper to look up in an index.
        const FEW: usize = 16;
        let parent = match &commit.parent_hash {
            Some(hash) => self.repo.get_commit_links(hash)?,
            None => None,
        };
        let parent = parent.map(|parent| parent.manifest_hash);
        fn old_path(change: &FileChange) -> &str {
            change.old_path.as_deref().unwrap_or(&change.path)
        }
        // Encrypted paths can't be looked up by name.
        if changes.len() <= FEW && self.repo.codec()?.is_none() {
            let blob_at = |root: &Hash, path: &str| {
                let entry = entry_at(self.repo, root, path, &mut Trail::new())?;
                Some(entry.and_then(|(kind, _, hash)| {
                    (kind == oak_core::TreeEntryKind::Blob).then_some(hash)
                }))
            };
            let blobs: Option<Vec<BlobPair>> = changes
                .iter()
                .map(|change| {
                    let old = match &parent {
                        Some(root) => blob_at(root, old_path(change))?,
                        None => None,
                    };
                    Some((old, blob_at(&commit.manifest_hash, &change.path)?))
                })
                .collect();
            if let Some(blobs) = blobs {
                return Ok(blobs);
            }
        }
        let new = self.commit_index(commit)?;
        let old = match &parent {
            Some(root) => self.load_index(root)?,
            None => HashMap::new(),
        };
        let blobs = changes
            .iter()
            .map(|change| {
                (
                    old.get(old_path(change)).cloned(),
                    new.get(&change.path).cloned(),
                )
            })
            .collect();
        // Hand the parent's index to the next (older) step of the walk.
        self.cached_index = parent.map(|root| (root, old));
        Ok(blobs)
    }

    /// One warning-worthy sentence when unhydrated blobs were skipped, so a
    /// lazy clone's incomplete answer is never presented as a complete one.
    fn hydration_caveat(&self) -> Option<String> {
        (self.skipped_unhydrated > 0).then(|| {
            format!(
                "{} file(s) skipped: content not downloaded here, \
                 so results may be incomplete",
                self.skipped_unhydrated
            )
        })
    }

    /// `-S`: a changed file matches when the term's occurrence count differs
    /// between the two sides. This is one side's.
    fn count(&mut self, term: &str, blob: Option<Hash>) -> Result<TermCount> {
        if let Some(count) = blob.as_ref().and_then(|hash| self.counts.get(hash)) {
            return Ok(*count);
        }
        let count = match blob_bytes(self.repo, blob.clone())? {
            None => TermCount::Unknown,
            Some(bytes) if oak_core::binary_or_large_notice("", &[], &bytes).is_some() => {
                TermCount::Skipped
            }
            Some(bytes) => TermCount::Times(text(&bytes).matches(term).count()),
        };
        if let Some(hash) = blob {
            self.counts.insert(hash, count);
        }
        Ok(count)
    }

    /// `-G`: a changed file matches when an added or removed diff line matches
    /// the regex — unlike `-S`, a term that merely *moves* (same total count)
    /// still matches, because the move shows up as removed + added lines.
    fn lines_match(&self, path: &str, old_bytes: &[u8], new_bytes: &[u8]) -> bool {
        let Some(regex) = self.regex else {
            return false;
        };
        if old_bytes == new_bytes
            || oak_core::binary_or_large_notice(path, old_bytes, new_bytes).is_some()
        {
            return false;
        }
        FileDiff::new(path, &text(old_bytes), &text(new_bytes))
            .lines
            .iter()
            .any(|line| match line {
                DiffLine::Added(s) | DiffLine::Removed(s) => regex.is_match(s),
                DiffLine::Context(_) => false,
            })
    }

    /// The commit's own manifest index: reused from the previous walk step
    /// when the hashes line up, loaded otherwise.
    fn commit_index(&mut self, commit: &Commit) -> Result<HashMap<String, Hash>> {
        if let Some((hash, index)) = self.cached_index.take() {
            if hash == commit.manifest_hash {
                return Ok(index);
            }
        }
        self.load_index(&commit.manifest_hash)
    }

    /// Load a manifest and index it by path. A missing manifest (root
    /// commits, unfetched history) indexes as empty.
    fn load_index(&self, manifest_hash: &Hash) -> Result<HashMap<String, Hash>> {
        Ok(match self.repo.get_manifest(manifest_hash)? {
            Some(manifest) => manifest
                .entries
                .into_iter()
                .map(|entry| (entry.path, entry.blob_hash))
                .collect(),
            None => HashMap::new(),
        })
    }
}

/// Content as text. Nearly all of it is valid, which is quicker to check than
/// to convert.
fn text(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.into(),
        Err(_) => String::from_utf8_lossy(bytes),
    }
}

/// The content on one side of a change, or the start of one too large to
/// compare.
///
/// Distinguishes two very different absences: no blob is a *real* empty side
/// (the added/deleted half of a change) and yields `Some(empty)`; a blob that
/// is recorded but not hydrated locally yields `None` — its content is
/// unknown, and treating it as empty would make every line of the other side
/// look changed (pickaxe false positives on lazily-hydrated clones).
fn blob_bytes(repo: &dyn Repository, blob: Option<Hash>) -> Result<Option<Vec<u8>>> {
    match blob {
        None => Ok(Some(Vec::new())),
        Some(hash) => repo.readable_start(&hash, oak_core::MAX_TEXT_DIFF_BYTES),
    }
}

fn resolve_effective_head(repo: &dyn Repository, name: &str) -> Result<Option<Hash>> {
    let mut seen = HashSet::new();
    let mut current = name.to_string();
    loop {
        if !seen.insert(current.clone()) {
            return Ok(None);
        }
        if let Some(h) = repo.get_branch_head(&current)? {
            return Ok(Some(h));
        }
        match repo.get_branch(&current)? {
            Some(b) => match b.parent_branch {
                Some(p) => current = p,
                None => return Ok(None),
            },
            None => return Ok(None),
        }
    }
}

// ---------------------------------------------------------------------------
// TUI implementation
// ---------------------------------------------------------------------------

use std::collections::HashMap;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use crate::commands::keys::{self, Nav, SpaceKey};

/// Which pane currently owns the keyboard: the commit list on the left, or the
/// scrollable detail/diff pane on the right. Mirrors the `Focus` model in the
/// `oak diff` file-tree browser so the two TUIs feel the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    List,
    Detail,
}

enum TuiAction {
    None,
    Checkout(String), // commit hash string
    CheckoutHead,     // return to branch HEAD
}

struct App {
    commits: Vec<Commit>,
    branch_name: Option<String>,
    ctx: RepoContext,
    /// Cursor position *within* `filtered_indices` (not into `commits`).
    selected: usize,
    filtered_indices: Vec<usize>,
    focus: Focus,
    /// Scroll offset into the rendered detail pane for the current commit.
    detail_scroll: usize,
    /// Lazily-built detail+diff line blocks, keyed by index into `commits`.
    /// Computing a diff opens the repo and reads blobs, so we build a commit's
    /// detail once on first view and reuse it as the cursor moves around.
    detail_cache: HashMap<usize, Vec<Line<'static>>>,
    detail_layouts: HashMap<usize, layout::DetailLayout>,
    search_active: bool,
    search_query: String,
    quit: bool,
    action: TuiAction,
    /// Visible rows in each pane, recorded at draw time so paging follows the
    /// window like `less` instead of a hard-coded 20 lines.
    list_rows: usize,
    detail_rows: usize,
    /// Whether the `?` key-binding overlay is up.
    show_help: bool,
}

impl App {
    fn new(commits: Vec<Commit>, branch_name: Option<String>, ctx: RepoContext) -> Self {
        let filtered_indices: Vec<usize> = (0..commits.len()).collect();
        App {
            commits,
            branch_name,
            ctx,
            selected: 0,
            filtered_indices,
            focus: Focus::List,
            detail_scroll: 0,
            detail_cache: HashMap::new(),
            detail_layouts: HashMap::new(),
            search_active: false,
            search_query: String::new(),
            quit: false,
            action: TuiAction::None,
            // Sensible pre-first-draw defaults; `draw` overwrites both with
            // the real pane heights before any key can be pressed.
            list_rows: 20,
            detail_rows: 20,
            show_help: false,
        }
    }

    fn update_filter(&mut self) {
        let query = self.search_query.to_lowercase();
        if query.is_empty() {
            self.filtered_indices = (0..self.commits.len()).collect();
        } else {
            self.filtered_indices = self
                .commits
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    c.hash.short().to_lowercase().contains(&query)
                        || super::authorship::local(c).to_lowercase().contains(&query)
                        || c.message
                            .as_deref()
                            .map(|m| m.to_lowercase().contains(&query))
                            .unwrap_or(false)
                })
                .map(|(i, _)| i)
                .collect();
        }
        self.selected = 0;
        self.detail_scroll = 0;
    }

    fn selected_commit_index(&self) -> Option<usize> {
        self.filtered_indices.get(self.selected).copied()
    }

    fn move_selection(&mut self, delta: i32) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let len = self.filtered_indices.len() as i32;
        let next = (self.selected as i32)
            .saturating_add(delta)
            .clamp(0, len - 1) as usize;
        if next != self.selected {
            self.selected = next;
            self.detail_scroll = 0;
        }
    }

    fn select_first(&mut self) {
        if !self.filtered_indices.is_empty() {
            self.selected = 0;
            self.detail_scroll = 0;
        }
    }

    fn select_last(&mut self) {
        if !self.filtered_indices.is_empty() {
            self.selected = self.filtered_indices.len() - 1;
            self.detail_scroll = 0;
        }
    }

    fn scroll_detail(&mut self, delta: i32) {
        self.detail_scroll = self.detail_scroll.saturating_add_signed(delta as isize);
    }

    /// Build (and memoize) the right-pane content for a commit: metadata header,
    /// message, changed-file list, then the unified diff against its parent.
    fn detail_lines(&mut self, commit_idx: usize) -> &Vec<Line<'static>> {
        if !self.detail_cache.contains_key(&commit_idx) {
            let lines = build_detail(&self.commits, &self.ctx, commit_idx);
            self.detail_cache.insert(commit_idx, lines);
        }
        &self.detail_cache[&commit_idx]
    }
}

/// Compute the right-pane content for one commit. Pulled out as a free function
/// (rather than an `&self` method) so the caller can hold `&mut self.detail_cache`
/// while building, avoiding a partial-borrow conflict.
fn build_detail(commits: &[Commit], ctx: &RepoContext, commit_idx: usize) -> Vec<Line<'static>> {
    let commit = &commits[commit_idx];
    let label = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled("commit  ", label),
            Span::raw(commit.hash.to_string()),
        ]),
        Line::from(vec![
            Span::styled("branch  ", label),
            Span::raw(commit.branch_name.clone()),
        ]),
        Line::from(vec![
            Span::styled("author  ", label),
            Span::raw(super::authorship::local(commit).to_string()),
        ]),
        Line::from(vec![
            Span::styled("date    ", label),
            Span::raw(commit.timestamp.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
        ]),
        Line::from(""),
    ];

    if let Some(msg) = commit.message.as_deref().filter(|m| !m.is_empty()) {
        for l in msg.lines() {
            lines.push(Line::from(l.to_string()));
        }
    }

    if !commit.files.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Files changed:",
            Style::default().add_modifier(Modifier::BOLD),
        )));
        for file in &commit.files {
            let (prefix, color) = match file.change_type {
                oak_core::ChangeType::Added => ("A", Color::Green),
                oak_core::ChangeType::Modified => ("M", Color::Yellow),
                oak_core::ChangeType::Deleted => ("D", Color::Red),
                oak_core::ChangeType::Renamed => ("R", Color::Cyan),
            };
            let display_path = match (file.change_type, &file.old_path) {
                (oak_core::ChangeType::Renamed, Some(old)) => format!("{old} -> {}", file.path),
                _ => format!("{}{}", file.path, crate::crypt_state::mark(&file.path)),
            };
            lines.push(Line::from(vec![
                Span::styled(format!("  {prefix} "), Style::default().fg(color)),
                Span::raw(display_path),
            ]));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "──── diff ────",
        Style::default().fg(Color::DarkGray),
    )));

    match compute_diff_lines(ctx, commit) {
        Ok(diff) => lines.extend(diff),
        Err(e) => lines.push(Line::from(Span::styled(
            format!("Error computing diff: {e}"),
            Style::default().fg(Color::Red),
        ))),
    }

    lines
}

/// Compute the unified diff of a commit against its parent, as styled lines.
fn compute_diff_lines(ctx: &RepoContext, commit: &Commit) -> Result<Vec<Line<'static>>> {
    let repo = ctx.open()?;

    let manifest = repo
        .get_manifest(&commit.manifest_hash)?
        .unwrap_or_else(oak_core::Manifest::empty);

    let parent_manifest = if let Some(ref parent_hash) = commit.parent_hash {
        if let Some(parent_commit) = repo.get_commit(parent_hash)? {
            repo.get_manifest(&parent_commit.manifest_hash)?
                .unwrap_or_else(oak_core::Manifest::empty)
        } else {
            oak_core::Manifest::empty()
        }
    } else {
        oak_core::Manifest::empty()
    };

    let old_entries: HashMap<&str, &oak_core::ManifestEntry> = parent_manifest
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    let new_entries: HashMap<&str, &oak_core::ManifestEntry> = manifest
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();

    let mut all_paths: Vec<&str> = old_entries
        .keys()
        .chain(new_entries.keys())
        .copied()
        .collect();
    all_paths.sort();
    all_paths.dedup();

    // A changed file is rendered either as a textual unified diff or, when it's
    // binary or too large, as a one-line notice. Diffing a NUL-laden or
    // multi-megabyte blob (assets, packfiles, the binaries in an import commit)
    // is both useless and pathologically slow — running the line differ over a
    // whole tree of them is what otherwise freezes `oak log` on large repos.
    enum FileBlock {
        /// The diff, and whether the old / new side exists (`/dev/null`
        /// headers for added and deleted files).
        Text(FileDiff, bool, bool),
        Notice {
            path: String,
            notice: String,
        },
    }

    let read_bytes = |hash: Option<&Hash>| -> Result<Vec<u8>> {
        match hash {
            Some(hash) => Ok(repo.readable_content(hash)?.unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    };

    let mut blocks = Vec::new();
    for path in all_paths {
        let old_hash = old_entries.get(path).map(|e| &e.blob_hash);
        let new_hash = new_entries.get(path).map(|e| &e.blob_hash);
        if old_hash == new_hash {
            continue;
        }
        if let Some(notice) = large_change_notice(
            &*repo,
            path,
            &Version::of(old_hash),
            &Version::of(new_hash),
            false,
        )? {
            blocks.push(FileBlock::Notice {
                path: path.to_string(),
                notice,
            });
            continue;
        }
        let old_bytes = read_bytes(old_hash)?;
        let new_bytes = read_bytes(new_hash)?;
        if let Some(notice) = oak_core::binary_or_large_notice(path, &old_bytes, &new_bytes) {
            blocks.push(FileBlock::Notice {
                path: path.to_string(),
                notice,
            });
            continue;
        }
        let old_content = String::from_utf8_lossy(&old_bytes);
        let new_content = String::from_utf8_lossy(&new_bytes);
        let diff = FileDiff::new(path, &old_content, &new_content);
        if diff.has_changes {
            blocks.push(FileBlock::Text(
                diff,
                old_hash.is_some(),
                new_hash.is_some(),
            ));
        }
    }

    let mut lines = Vec::new();
    if blocks.is_empty() {
        lines.push(Line::from(Span::styled(
            "No differences to display",
            Style::default().fg(Color::DarkGray),
        )));
        return Ok(lines);
    }

    for block in &blocks {
        match block {
            FileBlock::Text(diff, old_exists, new_exists) => {
                for line in diff
                    .to_unified_with_sides(
                        oak_core::DEFAULT_CONTEXT_LINES,
                        *old_exists,
                        *new_exists,
                    )
                    .lines()
                {
                    lines.push(Line::from(Span::styled(
                        line.to_string(),
                        style_diff_line(line),
                    )));
                }
            }
            FileBlock::Notice { path, notice } => {
                lines.push(Line::from(Span::styled(
                    format!("diff --oak a/{path} b/{path}"),
                    style_diff_line("diff --oak"),
                )));
                lines.push(Line::from(Span::styled(
                    notice.clone(),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        lines.push(Line::from(""));
    }
    Ok(lines)
}

/// Style a unified-diff line by its prefix — matches the `oak diff` browser.
fn style_diff_line(line: &str) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(Color::Green)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::default().fg(Color::Cyan)
    } else if line.starts_with("diff ") || line.starts_with("--- ") || line.starts_with("+++ ") {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    }
}

mod layout;

use super::tui::TerminalGuard;

fn run_tui(
    commits: Vec<Commit>,
    branch_name: Option<String>,
    ctx: RepoContext,
) -> Result<TuiAction> {
    let _guard = TerminalGuard::enter()?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(commits, branch_name, ctx);

    let mut redraw = true;
    while !app.quit {
        if redraw {
            terminal.draw(|f| draw(f, &mut app))?;
            redraw = false;
        }
        if event::poll(std::time::Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key);
                    redraw = true;
                }
                Event::Resize(_, _) => redraw = true,
                _ => {}
            }
        }
    }

    Ok(app.action)
    // `_guard` drops here and restores the terminal; it also covers `?`,
    // panics and termination signals (see `commands::tui`).
}

fn handle_key(app: &mut App, event: KeyEvent) {
    let key = event.code;

    // The `?` overlay swallows everything: any key dismisses it.
    if app.show_help {
        app.show_help = false;
        return;
    }

    if app.search_active {
        // `C-g` (and `Esc`) back out of the search; `Enter` keeps the filter
        // and returns to the list. Chorded keys must never land in the query
        // as bare letters, which is what `keys::text_input` guards.
        if keys::is_cancel(&event) {
            app.search_active = false;
            app.search_query.clear();
            app.update_filter();
            return;
        }
        match key {
            KeyCode::Enter => app.search_active = false,
            KeyCode::Backspace => {
                app.search_query.pop();
                app.update_filter();
            }
            _ => {
                if let Some(c) = keys::text_input(&event) {
                    app.search_query.push(c);
                    app.update_filter();
                }
            }
        }
        return;
    }

    if keys::is_help(&event) {
        app.show_help = true;
        return;
    }
    if keys::is_search(&event) {
        app.search_active = true;
        return;
    }

    // Motions first, in every dialect (arrows / vi+less / emacs); pane-specific
    // keys below. `Space` pages in both panes here — neither has a competing
    // meaning for it.
    if let Some(motion) = keys::nav(&event, SpaceKey::Pages) {
        match app.focus {
            Focus::List => match motion {
                Nav::Top => app.select_first(),
                Nav::Bottom => app.select_last(),
                other => {
                    if let Some(d) = keys::delta(other, app.list_rows) {
                        app.move_selection(d);
                    }
                }
            },
            Focus::Detail => match motion {
                Nav::Top => app.detail_scroll = 0,
                Nav::Bottom => app.detail_scroll = usize::MAX,
                other => {
                    if let Some(d) = keys::delta(other, app.detail_rows) {
                        app.scroll_detail(d);
                    }
                }
            },
        }
        return;
    }

    match app.focus {
        Focus::List => match key {
            KeyCode::Char('q') | KeyCode::Esc => app.quit = true,
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                if app.selected_commit_index().is_some() {
                    app.focus = Focus::Detail;
                }
            }
            KeyCode::Char('c') => {
                if let Some(idx) = app.selected_commit_index() {
                    app.action = TuiAction::Checkout(app.commits[idx].hash.to_string());
                    app.quit = true;
                }
            }
            KeyCode::Char('r') => {
                app.action = TuiAction::CheckoutHead;
                app.quit = true;
            }
            _ => {}
        },
        Focus::Detail => match key {
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Tab => {
                app.focus = Focus::List;
            }
            KeyCode::Char('c') => {
                if let Some(idx) = app.selected_commit_index() {
                    app.action = TuiAction::Checkout(app.commits[idx].hash.to_string());
                    app.quit = true;
                }
            }
            KeyCode::Char('r') => {
                app.action = TuiAction::CheckoutHead;
                app.quit = true;
            }
            _ => {}
        },
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(f.area());

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(52), Constraint::Min(30)])
        .split(outer[0]);

    draw_list(f, app, panes[0]);
    draw_detail(f, app, panes[1]);

    let help = if app.focus == Focus::List {
        " ↑↓/jk/^P^N move · Space/PgDn page · Enter/→/Tab details · c switch · r HEAD · / search · ? keys · q quit"
    } else {
        " ↑↓/jk/^P^N scroll · Space/PgDn/^V page · ^U^D half · g/G top/bottom · ←/Esc/Tab back · ? keys · q quit"
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            help,
            Style::default().fg(Color::DarkGray),
        ))),
        outer[1],
    );

    if app.show_help {
        super::tui::draw_help_overlay(f, f.area(), keys::HELP_ROWS);
    }
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect) {
    let list_focused = app.focus == Focus::List;

    // When searching, carve a 3-line search box off the top of the left pane.
    let show_search = app.search_active || !app.search_query.is_empty();
    let (list_area, search_area) = if show_search {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(1)])
            .split(area);
        (chunks[1], Some(chunks[0]))
    } else {
        (area, None)
    };

    // Remember the visible row count so a page key advances one screenful, the
    // way `less` does, instead of a fixed 20 rows. Measured after the search
    // box is carved off, so paging shrinks with the list.
    app.list_rows = list_area.height.saturating_sub(2) as usize;

    if let Some(search_area) = search_area {
        let style = if app.search_active {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let search = Paragraph::new(format!("/{}", app.search_query))
            .style(style)
            .block(Block::default().borders(Borders::ALL).title(" Search "));
        f.render_widget(search, search_area);
    }

    let selected_pos = if app.filtered_indices.is_empty() {
        0
    } else {
        app.selected + 1
    };
    let total = app.filtered_indices.len();
    let title = match &app.branch_name {
        Some(name) => format!(" log · {name} · {selected_pos}/{total} "),
        None => format!(" log · {selected_pos}/{total} "),
    };

    let items: Vec<ListItem> = app
        .filtered_indices
        .iter()
        .map(|&i| {
            let c = &app.commits[i];
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{} ", c.hash.short()),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled(
                    super::authorship::local(c).to_string(),
                    Style::default().fg(Color::DarkGray),
                ),
            ]))
        })
        .collect();

    let border_style = if list_focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let highlight = if list_focused {
        Style::default()
            .bg(Color::DarkGray)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        )
        .highlight_style(highlight)
        .highlight_symbol("\u{25b8} ");

    let mut state = ListState::default();
    if !app.filtered_indices.is_empty() {
        state.select(Some(app.selected));
    }
    f.render_stateful_widget(list, list_area, &mut state);
}

fn draw_detail(f: &mut Frame, app: &mut App, area: Rect) {
    let detail_focused = app.focus == Focus::Detail;
    app.detail_rows = area.height.saturating_sub(2) as usize;
    let border_style = if detail_focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let Some(commit_idx) = app.selected_commit_index() else {
        let para = Paragraph::new(Line::from(Span::styled(
            "No commit selected",
            Style::default().fg(Color::DarkGray),
        )))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(" detail "),
        );
        f.render_widget(para, area);
        return;
    };

    let title = {
        let c = &app.commits[commit_idx];
        match c.message.as_deref().and_then(|m| m.lines().next()) {
            Some(msg) if !msg.is_empty() => format!(" {} · {} ", c.hash.short(), msg),
            _ => format!(" {} ", c.hash.short()),
        }
    };

    app.detail_lines(commit_idx);
    let inner_width = area.width.saturating_sub(2);
    let content_height = usize::from(area.height.saturating_sub(2));
    let lines = &app.detail_cache[&commit_idx];
    let layout = app
        .detail_layouts
        .entry(commit_idx)
        .or_insert_with(|| layout::DetailLayout::new(lines, inner_width));
    if layout.width != inner_width {
        *layout = layout::DetailLayout::new(lines, inner_width);
    }
    app.detail_scroll = app
        .detail_scroll
        .min(layout.row_count().saturating_sub(content_height));
    let visible = layout.visible(lines, app.detail_scroll, content_height);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    layout::render_rows(&visible, inner, f.buffer_mut());
}

#[cfg(test)]
mod pickaxe_tests {
    use super::*;
    use oak_core::{ChangeType, FileChange, FileMode, ManifestEntry, SqliteRepository};
    use tempfile::TempDir;

    fn entry(path: &str, blob_hash: Hash) -> ManifestEntry {
        ManifestEntry {
            path: path.to_string(),
            blob_hash,
            mode: FileMode::Regular,
        }
    }

    fn modified(path: &str) -> FileChange {
        FileChange {
            path: path.to_string(),
            change_type: ChangeType::Modified,
            old_path: None,
            old_blob_hash: None,
            new_blob_hash: None,
            old_mode: None,
            new_mode: None,
        }
    }

    fn regex_matches(repo: &dyn Repository, commit: &Commit, regex: &Regex) -> bool {
        Pickaxe::new(repo, None, Some(regex), &[], false)
            .evaluate(commit, false)
            .unwrap()
            .is_some()
    }

    fn term_matches(repo: &dyn Repository, commit: &Commit, term: &str) -> bool {
        Pickaxe::new(repo, Some(term), None, &[], false)
            .evaluate(commit, false)
            .unwrap()
            .is_some()
    }

    /// A parent whose blob is recorded in the manifest but not hydrated
    /// locally must be *skipped* by both pickaxes — diffing real content
    /// against phantom emptiness would make every pattern in the file
    /// match — and the skip must be counted so the caller can warn instead
    /// of presenting an incomplete answer as a complete one. Hydrating the
    /// blob flips the same commit to a match.
    #[test]
    fn pickaxes_skip_and_count_files_whose_blobs_are_not_hydrated_locally() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let old_content = b"fn hidden_original() {}\n".to_vec();
        let old_hash = oak_core::hash_bytes(&old_content); // NOT stored
        let parent_manifest = repo.put_manifest(vec![entry("code.rs", old_hash)]).unwrap();
        let parent_hash = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                parent_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();

        let new_hash = repo.put_blob(b"fn visible_now() {}\n".to_vec()).unwrap();
        let child_manifest = repo.put_manifest(vec![entry("code.rs", new_hash)]).unwrap();
        let child_hash = repo
            .put_commit(
                "main".to_string(),
                Some(parent_hash),
                None,
                child_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![modified("code.rs")],
            )
            .unwrap();
        let commit = repo.get_commit(&child_hash).unwrap().unwrap();

        let regex = Regex::new("visible_now").unwrap();
        let mut pickaxe = Pickaxe::new(&repo, None, Some(&regex), &[], false);
        assert!(
            pickaxe.evaluate(&commit, false).unwrap().is_none(),
            "-G must skip a file whose old blob is unhydrated, not match everything in it"
        );
        assert_eq!(
            pickaxe.skipped_unhydrated, 1,
            "the skip must be counted, not silent"
        );
        let caveat = pickaxe.hydration_caveat().expect("caveat for skipped file");
        assert!(
            caveat.contains("1 file(s) skipped") && caveat.contains("not downloaded"),
            "caveat should say what was skipped and why: {caveat}"
        );
        assert!(
            !term_matches(&repo, &commit, "visible_now"),
            "-S must skip a file whose old blob is unhydrated"
        );

        // Hydrate the parent blob: now the comparison is knowable and the
        // commit genuinely adds the pattern.
        repo.put_blob(old_content).unwrap();
        assert!(regex_matches(&repo, &commit, &regex));
        assert!(term_matches(&repo, &commit, "visible_now"));
        let mut hydrated = Pickaxe::new(&repo, None, Some(&regex), &[], false);
        hydrated.evaluate(&commit, false).unwrap();
        assert_eq!(hydrated.skipped_unhydrated, 0);
        assert!(hydrated.hydration_caveat().is_none());
    }

    /// However a change's blobs are found, the answer is the same, and a
    /// commit that changed one file doesn't have the whole tree read.
    #[test]
    fn a_search_reads_only_the_folders_a_commit_changed() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let commit = |text: &str, parent: Option<Hash>, files: Vec<FileChange>| {
            let mut entries: Vec<_> = (0..40)
                .map(|i| {
                    let content = format!("file {i}").into_bytes();
                    entry(&format!("d{i}/f.txt"), repo.put_blob(content).unwrap())
                })
                .collect();
            entries[7].blob_hash = repo.put_blob(text.as_bytes().to_vec()).unwrap();
            let manifest = repo.put_manifest(entries).unwrap();
            let hash = repo
                .put_commit(
                    "main".to_string(),
                    parent,
                    None,
                    manifest,
                    "tester".to_string(),
                    None,
                    chrono::Utc::now(),
                    files,
                )
                .unwrap();
            repo.get_commit(&hash).unwrap().unwrap()
        };
        let parent = commit("one", None, Vec::new());
        let child = commit(
            "one two",
            Some(parent.hash.clone()),
            vec![modified("d7/f.txt")],
        );
        let mut listed = child.clone();
        listed.files.clear();
        list_changes(&repo, &mut listed).unwrap();
        // Enough changes to have the manifests indexed.
        let mut many = child.clone();
        many.files = (0..40).map(|i| modified(&format!("d{i}/f.txt"))).collect();

        for (term, matches) in [("two", true), ("one", false)] {
            let regex = Regex::new(term).unwrap();
            for (search, regex) in [(Some(term), None), (None, Some(&regex))] {
                // The line with "two" is a changed one, and holds "one" too.
                let matches = matches || regex.is_some();
                let expected = matches.then(|| vec!["d7/f.txt".to_string()]);
                for (commit, derived) in [(&child, false), (&listed, true), (&many, false)] {
                    let before = repo.tree_read_count();
                    let found = Pickaxe::new(&repo, search, regex, &[], true)
                        .evaluate(commit, derived)
                        .unwrap();
                    assert_eq!(found, expected, "{term}");
                    let reads = repo.tree_read_count() - before;
                    match (commit.files.len(), derived) {
                        (1, false) => assert_eq!(reads, 4),
                        (1, true) => assert_eq!(reads, 0),
                        _ => assert!(reads >= 40, "{reads}"),
                    }
                }
            }
        }
    }

    /// A path absent from the parent manifest is a *real* empty side (the
    /// file was added); the pickaxes must still match those.
    #[test]
    fn pickaxes_match_added_files_against_a_true_empty_side() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let parent_manifest = repo.put_manifest(Vec::new()).unwrap();
        let parent_hash = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                parent_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        let new_hash = repo.put_blob(b"fn brand_new() {}\n".to_vec()).unwrap();
        let child_manifest = repo.put_manifest(vec![entry("new.rs", new_hash)]).unwrap();
        let child_hash = repo
            .put_commit(
                "main".to_string(),
                Some(parent_hash),
                None,
                child_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![modified("new.rs")],
            )
            .unwrap();
        let commit = repo.get_commit(&child_hash).unwrap().unwrap();

        let regex = Regex::new("brand_new").unwrap();
        assert!(regex_matches(&repo, &commit, &regex));
        assert!(term_matches(&repo, &commit, "brand_new"));
    }

    /// Both pickaxes skip binary blobs with the diff renderers' shared gate:
    /// a term "added" inside a binary file matches neither `-S` nor `-G`,
    /// exactly as in git.
    #[test]
    fn pickaxes_skip_binary_blobs_with_the_shared_gate() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let parent_manifest = repo.put_manifest(Vec::new()).unwrap();
        let parent_hash = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                parent_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        let adding = |content: &[u8]| {
            let new_hash = repo.put_blob(content.to_vec()).unwrap();
            let child_manifest = repo
                .put_manifest(vec![entry("asset.bin", new_hash)])
                .unwrap();
            let child_hash = repo
                .put_commit(
                    "main".to_string(),
                    Some(parent_hash.clone()),
                    None,
                    child_manifest,
                    "tester".to_string(),
                    None,
                    chrono::Utc::now(),
                    vec![modified("asset.bin")],
                )
                .unwrap();
            repo.get_commit(&child_hash).unwrap().unwrap()
        };
        let regex = Regex::new("needle").unwrap();

        // The same file as text matches both, so only the bytes decide.
        let text = adding(b"needle and text payload\n");
        assert!(regex_matches(&repo, &text, &regex));
        assert!(term_matches(&repo, &text, "needle"));

        // NUL bytes make the blob binary for `oak_core::is_binary`.
        let binary = adding(b"needle\x00\x01\x02binary payload\n");
        assert!(
            !regex_matches(&repo, &binary, &regex),
            "-G must not match inside binary blobs"
        );
        assert!(
            !term_matches(&repo, &binary, "needle"),
            "-S must apply the same binary gate as -G"
        );
    }

    /// With `collect_paths` the evaluator reports *every* matched path in
    /// the commit (the `--json` contract), not just the first hit.
    #[test]
    fn pickaxe_collects_all_matched_paths_when_asked() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let parent_manifest = repo.put_manifest(Vec::new()).unwrap();
        let parent_hash = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                parent_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                Vec::new(),
            )
            .unwrap();
        let a = repo.put_blob(b"alpha needle\n".to_vec()).unwrap();
        let b = repo.put_blob(b"no match here\n".to_vec()).unwrap();
        let c = repo.put_blob(b"another needle\n".to_vec()).unwrap();
        let child_manifest = repo
            .put_manifest(vec![
                entry("a.txt", a),
                entry("b.txt", b),
                entry("c.txt", c),
            ])
            .unwrap();
        let child_hash = repo
            .put_commit(
                "main".to_string(),
                Some(parent_hash),
                None,
                child_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![modified("a.txt"), modified("b.txt"), modified("c.txt")],
            )
            .unwrap();
        let commit = repo.get_commit(&child_hash).unwrap().unwrap();

        let regex = Regex::new("needle").unwrap();
        let mut collecting = Pickaxe::new(&repo, None, Some(&regex), &[], true);
        assert_eq!(
            collecting.evaluate(&commit, false).unwrap().unwrap(),
            vec!["a.txt".to_string(), "c.txt".to_string()],
            "--json rows list every matched path"
        );

        let mut short_circuiting = Pickaxe::new(&repo, None, Some(&regex), &[], false);
        assert_eq!(
            short_circuiting.evaluate(&commit, false).unwrap().unwrap(),
            vec!["a.txt".to_string()],
            "without collect_paths the first hit short-circuits"
        );
    }

    /// The filtered walk stops loading history the moment the cap is
    /// reached: the predicate — which for a pickaxe means loading and
    /// diffing blobs — must never run against commits older than the
    /// requested window's last match.
    #[test]
    fn filtered_walk_stops_evaluating_once_the_match_cap_is_reached() {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let manifest = repo.put_manifest(Vec::new()).unwrap();
        let mut parent: Option<Hash> = None;
        let mut heads = Vec::new();
        for _ in 0..5 {
            let hash = repo
                .put_commit(
                    "main".to_string(),
                    parent.clone(),
                    None,
                    manifest.clone(),
                    "tester".to_string(),
                    None,
                    chrono::Utc::now(),
                    Vec::new(),
                )
                .unwrap();
            parent = Some(hash.clone());
            heads.push(hash);
        }
        let head = heads.last().cloned();

        // Every commit matches: cap 2 → exactly 2 evaluations, walk stops.
        let mut evaluated = 0;
        let walk = walk_ancestry_filtered(&repo, head.clone(), Some(2), true, |_| {
            evaluated += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(walk.commits.len(), 2);
        assert_eq!(
            evaluated, 2,
            "predicate must not run past the filled window"
        );
        assert_eq!(walk.stop, HistoryWalkStop::CapReached);

        // Sparse matches: the walk keeps going until the cap is *matched*,
        // then stops — here the 4th-newest commit fills a cap of 2.
        let mut evaluated = 0;
        let walk = walk_ancestry_filtered(&repo, head, Some(2), true, |_| {
            evaluated += 1;
            Ok(evaluated % 2 == 0)
        })
        .unwrap();
        assert_eq!(walk.commits.len(), 2);
        assert_eq!(evaluated, 4, "walk stops at the second match, not before");
        assert_eq!(walk.stop, HistoryWalkStop::CapReached);
    }
}

/// `oak log PATH` over commits that carry no file lists, where the walk
/// compares trees and reads ahead.
#[cfg(test)]
mod path_filter_tests {
    use super::*;
    use oak_core::{Blob, FileMode, ManifestEntry, SqliteRepository};
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    /// More commits than the first two read-aheads cover.
    const COMMITS: usize = 1500;

    struct History {
        temp: TempDir,
        commits: Vec<Commit>,
        /// Paths each commit changed.
        changed: Vec<Vec<&'static str>>,
    }

    fn history() -> History {
        let temp = TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        repo.write_txn_begin().unwrap();
        let mut files: BTreeMap<&'static str, String> = BTreeMap::new();
        let (mut commits, mut changed) = (Vec::<Commit>::new(), Vec::new());
        for i in 0..COMMITS {
            let mut paths = vec!["busy.txt"];
            files.insert("busy.txt", format!("{i}"));
            if i % 7 == 0 {
                files.insert("a/b/deep.txt", format!("deep {i}"));
                paths.push("a/b/deep.txt");
            }
            // Comes, goes, and comes back with the same content.
            if i % 100 == 50 {
                files.insert("a/there.txt", "same".to_string());
                paths.push("a/there.txt");
            } else if i % 100 == 90 {
                files.remove("a/there.txt");
                paths.push("a/there.txt");
            }
            // Moves between two names.
            if i % 200 == 20 {
                if files.remove("new-name.txt").is_some() {
                    paths.push("new-name.txt");
                }
                files.insert("old-name.txt", "moved".to_string());
                paths.push("old-name.txt");
            } else if i % 200 == 120 {
                files.remove("old-name.txt");
                files.insert("new-name.txt", "moved".to_string());
                paths.extend(["old-name.txt", "new-name.txt"]);
            }
            let entries = files
                .iter()
                .map(|(path, text)| {
                    let blob = Blob::new(text.clone().into_bytes());
                    repo.store_blob(&blob).unwrap();
                    ManifestEntry {
                        path: path.to_string(),
                        blob_hash: blob.hash,
                        mode: FileMode::Regular,
                    }
                })
                .collect();
            let commit = Commit::with_timestamp(
                "main".to_string(),
                commits.last().map(|parent| parent.hash.clone()),
                None,
                repo.put_manifest(entries).unwrap(),
                "tester".to_string(),
                None,
                Vec::new(),
                chrono::DateTime::from_timestamp(1_700_000_000 + i as i64, 0).unwrap(),
            )
            .unwrap();
            repo.store_commit(&commit).unwrap();
            commits.push(commit);
            changed.push(paths);
        }
        repo.write_txn_commit().unwrap();
        History {
            temp,
            commits,
            changed,
        }
    }

    impl History {
        fn open(&self) -> SqliteRepository {
            SqliteRepository::open_history(&self.temp.path().join("oak.db")).unwrap()
        }

        /// The commits a log of `filters` lists, by position, newest first.
        fn log(&self, repo: &dyn Repository, filters: &[&str], cap: Option<usize>) -> Vec<usize> {
            let filters: Vec<String> = filters.iter().map(|path| path.to_string()).collect();
            let mut entries = FilterEntries::new(repo, &filters).unwrap();
            let head = self.commits.last().map(|commit| commit.hash.clone());
            let walk = walk_ancestry_filtered(repo, head, cap, false, |commit| {
                derive_display_files(repo, commit, &mut entries)?;
                Ok(commit
                    .files
                    .iter()
                    .any(|change| change_matches_paths(change, &filters)))
            })
            .unwrap();
            walk.commits
                .iter()
                .map(|commit| {
                    self.commits
                        .iter()
                        .position(|known| known.hash == commit.hash)
                        .unwrap()
                })
                .collect()
        }

        fn expected(&self, touches: impl Fn(&str) -> bool) -> Vec<usize> {
            (0..COMMITS)
                .rev()
                .filter(|i| self.changed[*i].iter().any(|path| touches(path)))
                .collect()
        }
    }

    #[test]
    fn a_long_walk_lists_exactly_the_commits_that_changed_the_path() {
        let history = history();
        let repo = history.open();
        for path in [
            "busy.txt",
            "a/b/deep.txt",
            "a/there.txt",
            "old-name.txt",
            "new-name.txt",
        ] {
            assert_eq!(
                history.log(&repo, &[path], None),
                history.expected(|changed| changed == path),
                "{path}"
            );
        }
        assert_eq!(
            history.log(&repo, &["a"], None),
            history.expected(|changed| changed.starts_with("a/"))
        );
        assert_eq!(
            history.log(&repo, &["a/b", "old-name.txt"], None),
            history.expected(|changed| changed.starts_with("a/b/") || changed == "old-name.txt")
        );
        assert_eq!(
            history.log(&repo, &["nothing/here"], None),
            Vec::<usize>::new()
        );
        // A file is not a folder.
        assert_eq!(
            history.log(&repo, &["busy.txt/x"], None),
            Vec::<usize>::new()
        );
    }

    /// A compact log needs no more than whether a commit changed the path, which
    /// takes no diff of the trees.
    #[test]
    fn whether_a_path_changed_is_told_without_listing_changes() {
        let history = history();
        let repo = history.open();
        let filters = ["a/b/deep.txt".to_string()];
        let mut entries = FilterEntries::new(&repo, &filters).unwrap();
        let head = history.commits.last().map(|commit| commit.hash.clone());
        let mut told = Vec::new();
        walk_ancestry_filtered(&repo, head, None, false, |commit| {
            told.push(entries.changed(&repo, commit)?);
            Ok(false)
        })
        .unwrap();
        let expected: Vec<_> = (0..COMMITS)
            .rev()
            .map(|i| Some(history.changed[i].contains(&"a/b/deep.txt")))
            .collect();
        assert_eq!(told, expected);
        // At most one root for each commit, and the folders that changed.
        let reads = repo.tree_read_count() as usize;
        assert!(reads < COMMITS * 3 / 2, "{reads}");
    }

    /// A commit whose trees aren't stored can't be judged, nor can its child.
    /// The rest of the history still can.
    #[test]
    fn trees_that_are_not_stored_leave_out_only_their_own_commits() {
        let history = history();
        let gone = [0, 3, 700, 701, 1200];
        SqliteRepository::open(&history.temp.path().join("oak.db"))
            .unwrap()
            .delete_tree_rows(&gone.map(|i| history.commits[i].manifest_hash.clone()))
            .unwrap();
        let repo = history.open();
        let mut expected = history.expected(|changed| changed == "a/b/deep.txt");
        expected.retain(|i| !gone.iter().any(|gone| *i == *gone || *i == gone + 1));
        assert_eq!(history.log(&repo, &["a/b/deep.txt"], None), expected);
    }

    #[test]
    fn a_short_walk_reads_no_further_than_it_goes() {
        let history = history();
        let repo = history.open();
        assert_eq!(
            history.log(&repo, &["busy.txt"], Some(3)),
            [COMMITS - 1, COMMITS - 2, COMMITS - 3]
        );
        assert!(repo.tree_read_count() < 30, "{}", repo.tree_read_count());
    }
}

/// Key-binding wiring for the log viewer: the shared table in
/// [`crate::commands::keys`] is unit-tested there, so these cover what only
/// this viewer can get wrong — which pane a motion lands in, that paging
/// follows the pane height, and that search mode doesn't swallow chords.
#[cfg(test)]
mod key_tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use std::path::PathBuf;

    fn app_with(n: usize) -> App {
        let commits: Vec<Commit> = (0..n)
            .map(|i| {
                Commit::with_timestamp(
                    "main".to_string(),
                    None,
                    None,
                    oak_core::hash_bytes(format!("m{i}").as_bytes()),
                    format!("author-{i}"),
                    Some(format!("commit {i}")),
                    Vec::new(),
                    chrono::DateTime::from_timestamp(1_700_000_000 + i as i64, 0).unwrap(),
                )
                .unwrap()
            })
            .collect();
        let ctx = RepoContext {
            oak_dir: PathBuf::from("/nonexistent/.oak"),
            work_tree: PathBuf::from("/nonexistent"),
        };
        App::new(commits, Some("main".to_string()), ctx)
    }

    fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
        handle_key(app, KeyEvent::new(code, mods));
    }

    fn plain(app: &mut App, c: char) {
        press(app, KeyCode::Char(c), KeyModifiers::NONE);
    }

    fn ctrl(app: &mut App, c: char) {
        press(app, KeyCode::Char(c), KeyModifiers::CONTROL);
    }

    #[test]
    fn detail_bottom_reaches_rows_beyond_u16() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = app_with(1);
        let mut lines: Vec<Line<'static>> = (0..70_000)
            .map(|i| Line::from(format!("row {i}")))
            .collect();
        lines.push(Line::from("END OF LARGE DIFF"));
        app.detail_cache.insert(0, lines);
        app.detail_scroll = usize::MAX;
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|f| draw_detail(f, &mut app, f.area()))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(
            screen.contains("END OF LARGE DIFF"),
            "bottom must show the last row"
        );
    }

    #[test]
    fn detail_layout_rebuilds_for_resize_and_keeps_focus_style() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = app_with(1);
        app.focus = Focus::Detail;
        app.detail_cache.insert(
            0,
            vec![
                Line::from("long words that wrap on resize"),
                Line::from("END"),
            ],
        );
        for width in [40, 9, 1, 40] {
            app.detail_scroll = usize::MAX;
            let mut terminal = Terminal::new(TestBackend::new(width, 8)).unwrap();
            terminal
                .draw(|f| draw_detail(f, &mut app, f.area()))
                .unwrap();
            assert_eq!(app.detail_layouts[&0].width, width.saturating_sub(2));
            if width > 2 {
                assert_eq!(terminal.backend().buffer()[(0, 1)].fg, Color::Cyan);
                let screen: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(screen.contains("END"));
            }
        }
    }

    /// Space advances by a screenful of the *current* pane height, so the
    /// viewer behaves like `less` on a tall terminal and a short one alike.
    #[test]
    fn space_advances_one_screenful_of_the_current_pane() {
        let mut app = app_with(200);
        app.list_rows = 30;
        plain(&mut app, ' ');
        assert_eq!(app.selected, 28, "one page = pane height minus the overlap");
        plain(&mut app, 'b');
        assert_eq!(app.selected, 0, "b pages back the same distance");

        app.list_rows = 10;
        plain(&mut app, ' ');
        assert_eq!(app.selected, 8, "paging shrinks with the pane");
    }

    /// The emacs dialect drives the same motions as vi and the arrow keys.
    #[test]
    fn emacs_motions_move_the_focused_pane() {
        let mut app = app_with(100);
        ctrl(&mut app, 'n');
        assert_eq!(app.selected, 1);
        ctrl(&mut app, 'p');
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::Char('>'), KeyModifiers::ALT);
        assert_eq!(app.selected, 99, "M-> jumps to the last commit");
        press(&mut app, KeyCode::Char('<'), KeyModifiers::ALT);
        assert_eq!(app.selected, 0, "M-< jumps back to the first");

        // Move to the detail pane; the same keys now scroll it.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.focus, Focus::Detail);
        app.detail_rows = 40;
        ctrl(&mut app, 'v');
        assert_eq!(app.detail_scroll, 38);
        press(&mut app, KeyCode::Char('v'), KeyModifiers::ALT);
        assert_eq!(app.detail_scroll, 0, "M-v pages back");
    }

    /// `C-s` opens the search, typing filters, and `C-g` backs out — without
    /// the chord itself being typed into the query (the bug bare
    /// `KeyCode::Char(c)` matching used to have).
    #[test]
    fn search_opens_on_ctrl_s_and_ctrl_g_cancels_without_typing_a_g() {
        let mut app = app_with(20);
        ctrl(&mut app, 's');
        assert!(app.search_active);

        plain(&mut app, 'a');
        plain(&mut app, 'u');
        assert_eq!(app.search_query, "au");
        assert!(!app.filtered_indices.is_empty(), "matches author-N");

        ctrl(&mut app, 'g');
        assert!(!app.search_active);
        assert_eq!(app.search_query, "", "C-g clears rather than typing 'g'");
        assert_eq!(app.filtered_indices.len(), 20, "and restores the full list");
    }

    /// `?` raises the binding overlay and any key dismisses it — including one
    /// that would otherwise move the cursor.
    #[test]
    fn help_overlay_opens_on_question_mark_and_swallows_the_next_key() {
        let mut app = app_with(20);
        plain(&mut app, '?');
        assert!(app.show_help);
        plain(&mut app, 'j');
        assert!(!app.show_help);
        assert_eq!(app.selected, 0, "the dismissing key doesn't also move");
    }

    /// The overlay is a centered box sized against the terminal, so a window
    /// smaller than the box must clamp rather than draw out of bounds — a
    /// panic here would take down a viewer someone opened in a split pane.
    /// Drawing also records the pane heights paging depends on.
    #[test]
    fn help_overlay_renders_at_any_terminal_size() {
        use ratatui::{backend::TestBackend, Terminal};

        for (w, h) in [(120u16, 40u16), (60, 20), (20, 6), (8, 3), (1, 1)] {
            let mut app = app_with(20);
            app.show_help = true;
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
        }
    }
}
