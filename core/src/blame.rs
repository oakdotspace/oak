//! Line-by-line authorship of one file.
//!
//! The walk starts at a commit and hands each line to the parent that already
//! had it, until a commit is found that introduced it. Commits that left the
//! file alone cost a few tree lookups: only the trees on the file's path are
//! read, and a tree whose hash the parent shares ends the comparison there.
//! File content is read and diffed only where the blob hash changed.
//!
//! A squash merge is where its lines come from; the walk does not go into the
//! merged branch. A branch's own merge of its parent is followed both ways, so
//! lines that arrived from the parent keep the parent's commits.
//!
//! Nothing here reaches the network. Where a parent's commit, tree or content
//! is not stored, the remaining lines stay on the child and are marked as
//! [`boundary`](BlameHunk::boundary).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use similar::{capture_diff_slices, Algorithm, DiffOp};

use crate::{
    ChangeType, Commit, FileMode, Hash, OakError, RenameConfig, Repository, Result, Tree,
    TreeEntryKind, DEFAULT_BRANCH,
};

/// The closed branch a repo move keeps the moved repo's rewritten history on.
/// The merge that moved it in is followed into that history.
pub const IMPORTED_HISTORY_PREFIX: &str = "imported-history-";

/// What a commit's recorded file changes say about one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRecord {
    /// The commit carries no file changes at all (some imports).
    NoIndex,
    /// More changes than were asked to be read, none of them this path's.
    TooMany,
    /// The commit lists changes, and this path is not among them.
    NotListed,
    /// The path's recorded change, with the old path of a rename.
    Listed {
        change_type: ChangeType,
        old_path: Option<String>,
    },
}

impl PathRecord {
    pub(crate) fn find(
        files: impl Iterator<Item = (String, ChangeType, Option<String>)>,
        path: &str,
        limit: usize,
    ) -> Self {
        let mut read = 0;
        for (listed, change_type, old_path) in files {
            if read == limit {
                return PathRecord::TooMany;
            }
            read += 1;
            if listed == path && change_type != ChangeType::Deleted {
                return PathRecord::Listed {
                    change_type,
                    old_path,
                };
            }
        }
        match read {
            0 => PathRecord::NoIndex,
            _ => PathRecord::NotListed,
        }
    }
}

/// A run of consecutive lines from the same commit. Line numbers are 0-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameHunk {
    pub start: usize,
    pub len: usize,
    /// `None` for lines that are not committed.
    pub commit: Option<Hash>,
    /// The line's path and position in that commit.
    pub source_path: String,
    pub source_start: usize,
    /// The commit's parent is not stored here: the lines are from this commit
    /// or an older one.
    pub boundary: bool,
}

#[derive(Debug, Default)]
pub struct Blame {
    /// Ordered, covering exactly the requested lines.
    pub hunks: Vec<BlameHunk>,
    /// Every commit named in `hunks`, without its file list.
    pub commits: HashMap<Hash, Commit>,
}

/// A run of lines equal on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Match {
    old: usize,
    new: usize,
    len: usize,
}

/// Lines `start..start + len` of the result, sitting at `at` in the version
/// being examined.
#[derive(Debug, Clone, Copy)]
struct Segment {
    start: usize,
    at: usize,
    len: usize,
}

/// Number of lines in `bytes`; a last line without a newline counts.
pub fn line_count(bytes: &[u8]) -> usize {
    newlines(bytes) + usize::from(bytes.last().is_some_and(|b| *b != b'\n'))
}

fn newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b == b'\n').count()
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    const STEP: usize = 64;
    let max = a.len().min(b.len());
    let mut at = 0;
    while at + STEP <= max && a[at..at + STEP] == b[at..at + STEP] {
        at += STEP;
    }
    while at < max && a[at] == b[at] {
        at += 1;
    }
    at
}

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    const STEP: usize = 64;
    let max = a.len().min(b.len());
    let (a_len, b_len) = (a.len(), b.len());
    let mut at = 0;
    while at + STEP <= max && a[a_len - at - STEP..a_len - at] == b[b_len - at - STEP..b_len - at] {
        at += STEP;
    }
    while at < max && a[a_len - at - 1] == b[b_len - at - 1] {
        at += 1;
    }
    at
}

/// Hashes lines eight bytes at a time. Interning every line is most of a
/// diff's cost, and the standard hasher most of interning.
#[derive(Default)]
struct LineHasher(u64);

impl Hasher for LineHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.write_u64(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut last = [0; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.write_u64(u64::from_le_bytes(last));
        }
    }

    fn write_u64(&mut self, value: u64) {
        let mixed = u128::from(self.0.rotate_left(5) ^ value) * 0x9e37_79b9_7f4a_7c15;
        self.0 = mixed as u64 ^ (mixed >> 64) as u64;
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// The line runs `old` and `new` share, in order. Only the part between the
/// common first and last lines is split and diffed.
fn matches(old: &[u8], new: &[u8]) -> Vec<Match> {
    let mut prefix = common_prefix(old, new);
    if prefix < old.len() || prefix < new.len() {
        prefix = old[..prefix]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
    }
    let (old_rest, new_rest) = (&old[prefix..], &new[prefix..]);
    let mut suffix = common_suffix(old_rest, new_rest);
    if suffix > 0 {
        let line_start = |rest: &[u8]| {
            let at = rest.len() - suffix;
            at == 0 || rest[at - 1] == b'\n'
        };
        if !(line_start(old_rest) && line_start(new_rest)) {
            let tail = &old_rest[old_rest.len() - suffix..];
            suffix = tail
                .iter()
                .position(|b| *b == b'\n')
                .map_or(0, |at| tail.len() - at - 1);
        }
    }
    let prefix_lines = line_count(&old[..prefix]);
    let (old_mid, new_mid) = (
        &old_rest[..old_rest.len() - suffix],
        &new_rest[..new_rest.len() - suffix],
    );

    let mut out = Vec::new();
    if prefix_lines > 0 {
        out.push(Match {
            old: 0,
            new: 0,
            len: prefix_lines,
        });
    }
    let (old_lines, new_lines);
    if old_mid.is_empty() || new_mid.is_empty() {
        old_lines = line_count(old_mid);
        new_lines = line_count(new_mid);
    } else {
        // Compare small integers instead of line bytes while diffing.
        let mut ids: HashMap<&[u8], u32, BuildHasherDefault<LineHasher>> = HashMap::default();
        let mut intern = |line| {
            let next = ids.len() as u32;
            *ids.entry(line).or_insert(next)
        };
        let old_ids: Vec<u32> = old_mid
            .split_inclusive(|b| *b == b'\n')
            .map(&mut intern)
            .collect();
        let new_ids: Vec<u32> = new_mid
            .split_inclusive(|b| *b == b'\n')
            .map(&mut intern)
            .collect();
        (old_lines, new_lines) = (old_ids.len(), new_ids.len());
        for op in capture_diff_slices(Algorithm::Myers, &old_ids, &new_ids) {
            if let DiffOp::Equal {
                old_index,
                new_index,
                len,
            } = op
            {
                out.push(Match {
                    old: prefix_lines + old_index,
                    new: prefix_lines + new_index,
                    len,
                });
            }
        }
    }
    if suffix > 0 {
        out.push(Match {
            old: prefix_lines + old_lines,
            new: prefix_lines + new_lines,
            len: line_count(&old_rest[old_rest.len() - suffix..]),
        });
    }
    out
}

/// Split `segments` (sorted by `at`) into the parts inside `matches`, moved to
/// their old position, and the rest.
fn split(segments: &[Segment], matches: &[Match]) -> (Vec<Segment>, Vec<Segment>) {
    let (mut passed, mut kept) = (Vec::new(), Vec::new());
    let mut next = 0;
    for segment in segments {
        let mut segment = *segment;
        while next < matches.len() && matches[next].new + matches[next].len <= segment.at {
            next += 1;
        }
        let mut index = next;
        while segment.len > 0 {
            let Some(found) = matches.get(index) else {
                kept.push(segment);
                break;
            };
            let end = segment.at + segment.len;
            if found.new >= end {
                kept.push(segment);
                break;
            }
            if found.new > segment.at {
                let len = found.new - segment.at;
                kept.push(segment.take(len));
            }
            let len = (found.new + found.len).min(end) - segment.at;
            let mut part = segment.take(len);
            part.at = found.old + (part.at - found.new);
            passed.push(part);
            index += 1;
        }
    }
    (passed, kept)
}

impl Segment {
    /// Cut `len` lines off the front and return them.
    fn take(&mut self, len: usize) -> Segment {
        let front = Segment { len, ..*self };
        self.start += len;
        self.at += len;
        self.len -= len;
        front
    }
}

/// The tree hashes on the way to a path, root first, then its blob.
#[derive(Debug, Clone)]
struct Located {
    trees: Vec<Hash>,
    blob: Hash,
    mode: FileMode,
}

enum Lookup {
    Found(Located),
    Absent,
    /// A tree on the path is not stored.
    Missing,
}

/// Find `path` under `root`. `known` is where a neighbouring commit has it;
/// the walk stops at the first tree the two share.
fn locate(
    repo: &dyn Repository,
    root: &Hash,
    path: &str,
    known: Option<&Located>,
) -> Result<Lookup> {
    let mut trees = Vec::new();
    let mut current = root.clone();
    let mut components = path.split('/').peekable();
    while let Some(name) = components.next() {
        if let Some(known) = known {
            if known.trees.get(trees.len()) == Some(&current) {
                trees.extend_from_slice(&known.trees[trees.len()..]);
                return Ok(Lookup::Found(Located {
                    trees,
                    blob: known.blob.clone(),
                    mode: known.mode,
                }));
            }
        }
        let Some(entry) = repo.get_tree_entry(&current, name)? else {
            return Ok(Lookup::Missing);
        };
        let Some(entry) = entry else {
            return Ok(Lookup::Absent);
        };
        trees.push(current);
        match (entry.kind, components.peek().is_none()) {
            (TreeEntryKind::Blob, true) => {
                return Ok(Lookup::Found(Located {
                    trees,
                    blob: entry.hash,
                    mode: entry.mode,
                }))
            }
            (TreeEntryKind::Tree, false) => current = entry.hash,
            _ => return Ok(Lookup::Absent),
        }
    }
    Ok(Lookup::Absent)
}

/// The file at `path` in `commit`: its blob and mode, or `None` when there is
/// no file there. An unreadable tree is an error.
pub fn file_at(
    repo: &dyn Repository,
    commit: &Commit,
    path: &str,
) -> Result<Option<(Hash, FileMode)>> {
    match locate(repo, &commit.manifest_hash, path, None)? {
        Lookup::Found(found) => Ok(Some((found.blob, found.mode))),
        Lookup::Absent => Ok(None),
        Lookup::Missing => Err(OakError::ManifestNotFound(commit.manifest_hash.to_string())),
    }
}

fn content(repo: &dyn Repository, blob: &Hash) -> Result<Option<Arc<Vec<u8>>>> {
    if crate::Blob::is_empty_hash(blob) {
        return Ok(Some(Arc::new(Vec::new())));
    }
    Ok(repo.get_blob(blob)?.map(|blob| Arc::new(blob.content)))
}

/// Lines waiting at one path of one commit.
struct Pending {
    commit: Commit,
    path: String,
    located: Located,
    content: Option<Arc<Vec<u8>>>,
    segments: Vec<Segment>,
}

/// Commits passed on their recorded file changes before the trees are checked.
const SKIP: usize = 512;
/// A commit with more recorded changes than this is looked up in its trees.
const SKIP_RECORDS: usize = 64;
/// The same when telling a first commit from a cut in a partial clone.
const FIRST_COMMIT_RECORDS: usize = 2000;

struct Walk<'a> {
    repo: &'a dyn Repository,
    /// Whether recorded file changes have agreed with the trees so far.
    trust_records: bool,
    /// Newest first, so lines reaching a commit by several routes are usually
    /// examined together. The order never changes the answer.
    queue: BinaryHeap<(DateTime<Utc>, Reverse<u64>, String, String)>,
    queued: u64,
    pending: HashMap<(String, String), Pending>,
    blame: Blame,
}

impl Walk<'_> {
    fn enqueue(&mut self, item: Pending) {
        if item.segments.is_empty() {
            return;
        }
        let key = (item.commit.hash.0.clone(), item.path.clone());
        if let Some(waiting) = self.pending.get_mut(&key) {
            waiting.segments.extend(item.segments);
            if waiting.content.is_none() {
                waiting.content = item.content;
            }
            return;
        }
        self.queued += 1;
        self.queue.push((
            item.commit.timestamp,
            Reverse(self.queued),
            key.0.clone(),
            key.1.clone(),
        ));
        self.pending.insert(key, item);
    }

    fn settle(&mut self, item: &Pending, segments: &[Segment], boundary: bool) {
        for segment in segments {
            self.blame.hunks.push(BlameHunk {
                start: segment.start,
                len: segment.len,
                commit: Some(item.commit.hash.clone()),
                source_path: item.path.clone(),
                source_start: segment.at,
                boundary,
            });
        }
        if !segments.is_empty() {
            self.blame
                .commits
                .entry(item.commit.hash.clone())
                .or_insert_with(|| item.commit.clone());
        }
    }

    /// Pass over a run of commits whose recorded changes leave the file out,
    /// which costs less than reading their trees. The trees at both ends must
    /// agree that nothing changed; otherwise no records are used any more.
    fn skip(&mut self, item: &mut Pending) -> Result<()> {
        let mut passed = 0;
        let mut end: Option<Commit> = None;
        while self.trust_records && passed < SKIP {
            let commit = end.as_ref().unwrap_or(&item.commit);
            match self
                .repo
                .get_path_record(&commit.hash, &item.path, SKIP_RECORDS)?
            {
                PathRecord::NotListed => {}
                PathRecord::TooMany | PathRecord::Listed { .. } => break,
                // Imported history records nothing, all the way down.
                PathRecord::NoIndex => {
                    self.trust_records = false;
                    break;
                }
            }
            let (mut parents, missing) = self.parents(commit)?;
            if missing || parents.len() != 1 || commit.parent_hash.is_none() {
                break;
            }
            end = parents.pop();
            passed += 1;
        }
        let Some(end) = end else {
            return Ok(());
        };
        match locate(
            self.repo,
            &end.manifest_hash,
            &item.path,
            Some(&item.located),
        )? {
            Lookup::Found(located) if located.blob == item.located.blob => {
                item.commit = end;
                item.located = located;
            }
            _ => self.trust_records = false,
        }
        Ok(())
    }

    /// The commits whose versions may hold this commit's lines. The flag is
    /// true when one that counts is not stored.
    fn parents(&self, commit: &Commit) -> Result<(Vec<Commit>, bool)> {
        let mut parents = Vec::new();
        let mut missing = false;
        if let Some(hash) = &commit.parent_hash {
            match self.repo.get_commit_header(hash)? {
                Some(parent) => parents.push(parent),
                None => missing = true,
            }
        }
        if let Some(hash) = &commit.merge_parent_hash {
            let merged = self.repo.get_commit_header(hash)?;
            // Only merges into a trunk carry a message, apart from imported
            // ones, whose sides share a branch.
            let into_trunk = commit.branch_name == DEFAULT_BRANCH || commit.message.is_some();
            match merged {
                Some(merged) => {
                    if !into_trunk
                        || merged.branch_name == commit.branch_name
                        || merged.branch_name.starts_with(IMPORTED_HISTORY_PREFIX)
                    {
                        parents.push(merged);
                    }
                }
                None => missing |= !into_trunk,
            }
        }
        Ok((parents, missing))
    }

    /// Where `item`'s file was in `parent`, if it had another name there.
    /// `None` when that needs a tree that is not stored.
    fn renamed_from(&self, item: &Pending, parent: &Commit) -> Result<Option<Option<String>>> {
        if item.commit.parent_hash.as_ref() == Some(&parent.hash) {
            if let PathRecord::Listed {
                change_type,
                old_path,
            } = self
                .repo
                .get_path_record(&item.commit.hash, &item.path, usize::MAX)?
            {
                if old_path.is_some() || change_type == ChangeType::Added {
                    return Ok(Some(old_path));
                }
            }
        }
        let config = RenameConfig::default();
        let mut missing = false;
        let mut fetch = |hash: &Hash| -> Result<Tree> {
            match self.repo.get_tree(hash)? {
                Some(tree) => Ok(tree),
                None => {
                    missing = true;
                    Err(OakError::ManifestNotFound(hash.to_string()))
                }
            }
        };
        let changes = crate::diff_trees(
            Some(&parent.manifest_hash),
            Some(&item.commit.manifest_hash),
            &mut fetch,
            &config,
        );
        if missing {
            return Ok(None);
        }
        let mut changes = changes?;
        changes
            .retain(|change| change.path == item.path || change.change_type == ChangeType::Deleted);
        crate::detect_renames_by_content(
            &mut changes,
            |hash| Ok(self.repo.get_blob(hash)?.map(|blob| blob.content)),
            &config,
        )?;
        Ok(Some(
            changes
                .into_iter()
                .find(|change| change.path == item.path)
                .and_then(|change| change.old_path),
        ))
    }

    fn step(&mut self, mut item: Pending) -> Result<()> {
        item.segments.sort_unstable_by_key(|segment| segment.at);
        self.skip(&mut item)?;
        let (parents, mut boundary) = self.parents(&item.commit)?;
        if parents.is_empty() && !boundary {
            // The oldest commit of a shallow partial clone has no parent at
            // all, but its recorded changes show the file was there before.
            // A first commit proper adds every file, so a long list is one.
            let record =
                self.repo
                    .get_path_record(&item.commit.hash, &item.path, FIRST_COMMIT_RECORDS)?;
            boundary = match record {
                PathRecord::NoIndex | PathRecord::TooMany => false,
                PathRecord::NotListed => true,
                PathRecord::Listed { change_type, .. } => change_type != ChangeType::Added,
            };
        }

        let mut origins = Vec::new();
        for parent in parents {
            let mut path = item.path.clone();
            let root = &parent.manifest_hash;
            let mut found = locate(self.repo, root, &path, Some(&item.located))?;
            if matches!(found, Lookup::Absent) {
                match self.renamed_from(&item, &parent)? {
                    Some(Some(old)) => {
                        found = locate(self.repo, root, &old, None)?;
                        path = old;
                    }
                    Some(None) => {}
                    None => found = Lookup::Missing,
                }
            }
            match found {
                Lookup::Found(located) => origins.push((parent, path, located)),
                Lookup::Absent => {}
                Lookup::Missing => boundary = true,
            }
        }

        // A parent with the very same file has every line.
        if let Some(at) = origins
            .iter()
            .position(|(_, _, located)| located.blob == item.located.blob)
        {
            let (commit, path, located) = origins.swap_remove(at);
            self.enqueue(Pending {
                commit,
                path,
                located,
                content: item.content,
                segments: item.segments,
            });
            return Ok(());
        }

        let mut remaining = std::mem::take(&mut item.segments);
        for (commit, path, located) in origins {
            if remaining.is_empty() {
                break;
            }
            if located.mode == FileMode::Symlink {
                continue;
            }
            let Some(old) = content(self.repo, &located.blob)? else {
                boundary = true;
                continue;
            };
            let new = match &item.content {
                Some(new) => new.clone(),
                None => match content(self.repo, &item.located.blob)? {
                    Some(new) => new,
                    None => {
                        boundary = true;
                        continue;
                    }
                },
            };
            item.content = Some(new.clone());
            let (passed, kept) = split(&remaining, &matches(&old, &new));
            remaining = kept;
            self.enqueue(Pending {
                commit,
                path,
                located,
                content: Some(old),
                segments: passed,
            });
        }
        self.settle(&item, &remaining, boundary);
        Ok(())
    }
}

/// Attribute lines `range` (0-based) of the file at `path`.
///
/// `head` is the commit to start from. With `working`, the lines are those of
/// `working`, and the ones `head`'s version lacks have no commit. Returns
/// `None` when neither `head` nor `working` has the file. The content of
/// `head`'s version must be stored; older versions need not be.
pub fn blame_file(
    repo: &dyn Repository,
    head: &Commit,
    path: &str,
    working: Option<&[u8]>,
    range: Range<usize>,
) -> Result<Option<Blame>> {
    let located = match locate(repo, &head.manifest_hash, path, None)? {
        Lookup::Found(located) => Some(located),
        Lookup::Absent if working.is_some() => None,
        Lookup::Absent => return Ok(None),
        Lookup::Missing => return Err(OakError::ManifestNotFound(head.manifest_hash.to_string())),
    };
    let mut walk = Walk {
        repo,
        trust_records: true,
        queue: BinaryHeap::new(),
        queued: 0,
        pending: HashMap::new(),
        blame: Blame::default(),
    };
    let all = vec![Segment {
        start: range.start,
        at: range.start,
        len: range.len(),
    }];
    let all = if range.is_empty() { Vec::new() } else { all };
    let mut uncommitted = Vec::new();
    match located {
        None => uncommitted = all,
        Some(located) => {
            let committed =
                content(repo, &located.blob)?.ok_or_else(|| OakError::IncompleteBlobData {
                    context: format!("blame of '{path}'"),
                    missing: located.blob.to_string(),
                })?;
            let segments = match working {
                Some(working) if working != committed.as_slice() => {
                    let (passed, kept) = split(&all, &matches(&committed, working));
                    uncommitted = kept;
                    passed
                }
                _ => all,
            };
            let mut commit = head.clone();
            commit.files = Vec::new();
            walk.enqueue(Pending {
                commit,
                path: path.to_string(),
                located,
                content: Some(committed),
                segments,
            });
        }
    }
    for segment in uncommitted {
        walk.blame.hunks.push(BlameHunk {
            start: segment.start,
            len: segment.len,
            commit: None,
            source_path: path.to_string(),
            source_start: segment.at,
            boundary: false,
        });
    }
    while let Some((_, _, hash, path)) = walk.queue.pop() {
        if let Some(item) = walk.pending.remove(&(hash, path)) {
            walk.step(item)?;
        }
    }

    let mut blame = walk.blame;
    blame.hunks.sort_unstable_by_key(|hunk| hunk.start);
    let mut hunks: Vec<BlameHunk> = Vec::with_capacity(blame.hunks.len());
    for hunk in blame.hunks {
        match hunks.last_mut() {
            Some(last)
                if last.start + last.len == hunk.start
                    && last.commit == hunk.commit
                    && last.boundary == hunk.boundary
                    && last.source_path == hunk.source_path
                    && last.source_start + last.len == hunk.source_start =>
            {
                last.len += hunk.len;
            }
            _ => hunks.push(hunk),
        }
    }
    blame.hunks = hunks;
    Ok(Some(blame))
}

#[cfg(test)]
mod tests;
