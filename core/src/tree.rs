//! Tree-structured manifests.
//!
//! Each Tree contains its DIRECT children (subtrees + blobs), keyed by name.
//! A commit references the root tree's hash; subtrees that don't change between
//! commits are shared by hash reference, giving O(changes × depth) writes
//! instead of O(files) per commit.

use crate::error::{OakError, Result};
use crate::hash::Hash;
#[cfg(test)]
use crate::hash::{hash_bytes, hash_string};
use crate::{FileChange, FileMode, Manifest, ManifestEntry, RenameConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a tree entry refers to: another tree (subdirectory) or a blob (file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TreeEntryKind {
    Tree,
    Blob,
}

impl TreeEntryKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TreeEntryKind::Tree => "tree",
            TreeEntryKind::Blob => "blob",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tree" => Some(TreeEntryKind::Tree),
            "blob" => Some(TreeEntryKind::Blob),
            _ => None,
        }
    }
}

/// A single entry in a tree: one direct child (file or subdirectory).
/// `mode` is meaningful only when `kind == Blob`; for trees it is canonicalized
/// to `Regular` and serialized as `"tree"` in the hash recipe.
///
/// `size` is a blob entry's length in bytes when it is known. It rides beside
/// the hash recipe, never in it: a tree's hash is the same with or without
/// sizes, so trees written before sizes existed keep their identity. Whoever
/// stores a tree decides which sizes to trust (the server fills them in from
/// the blobs it holds). Always `None` for a tree entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeEntry {
    pub name: String,
    pub kind: TreeEntryKind,
    pub hash: Hash,
    #[serde(default)]
    pub mode: FileMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// A content-addressed tree object. `entries` are sorted by `name`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tree {
    pub hash: Hash,
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    /// Build a tree from its direct children, sorting and computing the hash.
    /// Rejects entry names that would corrupt the canonical preimage (see
    /// [`validate_entry_name`]).
    pub fn new(entries: Vec<TreeEntry>) -> Result<Self> {
        Self::new_with_format(crate::HashFormat::V1, entries)
    }

    /// Build a tree under an explicit [`crate::HashFormat`].
    pub fn new_with_format(format: crate::HashFormat, mut entries: Vec<TreeEntry>) -> Result<Self> {
        for e in &entries {
            validate_entry_name(&e.name)?;
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(duplicate) = entries
            .windows(2)
            .find(|pair| pair[0].name == pair[1].name)
            .map(|pair| pair[0].name.as_str())
        {
            return Err(OakError::InvalidPath(format!(
                "duplicate tree entry name {duplicate:?}"
            )));
        }
        Ok(Self::new_sorted_unchecked_with_format(format, entries))
    }

    /// [`Tree::new`] without name validation. Only for callers whose entries
    /// were already validated ([`build_tree`]) or whose result is never
    /// stored ([`build_tree_unchecked`] for `Manifest::new`'s hash-only use).
    fn new_unchecked(mut entries: Vec<TreeEntry>) -> Self {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Self::new_sorted_unchecked(entries)
    }

    fn new_sorted_unchecked(entries: Vec<TreeEntry>) -> Self {
        Self::new_sorted_unchecked_with_format(crate::HashFormat::V1, entries)
    }

    fn new_sorted_unchecked_with_format(
        format: crate::HashFormat,
        entries: Vec<TreeEntry>,
    ) -> Self {
        let hash = crate::hash_format::hash_tree(format, &serialize_entries(&entries));
        Tree { hash, entries }
    }

    /// The canonical byte preimage this tree's hash is computed over: one line
    /// per entry (sorted by name), `kind\tname\thash\tmode`, joined by `\n`.
    ///
    /// This is also the on-disk serialized form stored (compressed) in the
    /// `trees.content` column — keeping the stored bytes identical to the hash
    /// recipe means integrity is a single `hash_bytes(content) == hash` check.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serialize_entries(&self.entries)
    }

    /// Reconstruct a tree from its canonical byte form (the inverse of
    /// [`Tree::canonical_bytes`]). `hash` is taken as the storage key; callers
    /// that want integrity should compare `hash_bytes(bytes)` against it.
    ///
    /// Parsing is strict: names must pass [`validate_entry_name`], hashes must
    /// be valid hex, and the mode field must round-trip through
    /// [`mode_string`] exactly. Anything [`serialize_entries`] could not have
    /// produced is rejected rather than silently mis-parsed — defense against
    /// malicious wire or database bytes.
    pub fn from_canonical_bytes(hash: Hash, bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| OakError::Database(format!("tree content not utf-8: {e}")))?;
        let mut entries = Vec::new();
        if !text.is_empty() {
            let mut rest = Some(text);
            while let Some(text) = rest {
                let line;
                (line, rest) = split_entry(text);
                let malformed = || OakError::Database(format!("malformed tree entry: {line:?}"));
                let mut parts = line.splitn(4, '\t');
                let kind = parts
                    .next()
                    .and_then(TreeEntryKind::parse)
                    .ok_or_else(malformed)?;
                let name = parts.next().ok_or_else(malformed)?;
                validate_entry_name(name)
                    .map_err(|e| OakError::Database(format!("malformed tree entry: {e}")))?;
                let entry_hash =
                    Hash::from_hex(parts.next().ok_or_else(malformed)?).map_err(|_| malformed())?;
                // The mode field is the final `splitn` segment, so crafted
                // trailing `\t...` bytes land here and fail the exact match.
                let mode = match (kind, parts.next().ok_or_else(malformed)?) {
                    (TreeEntryKind::Tree, "tree") => FileMode::Regular,
                    (TreeEntryKind::Blob, "regular") => FileMode::Regular,
                    (TreeEntryKind::Blob, "executable") => FileMode::Executable,
                    (TreeEntryKind::Blob, "symlink") => FileMode::Symlink,
                    _ => return Err(malformed()),
                };
                entries.push(TreeEntry {
                    name: name.to_string(),
                    kind,
                    hash: entry_hash,
                    mode,
                    size: None,
                });
            }
        }
        Ok(Tree { hash, entries })
    }

    /// The hash of an empty tree (no entries). Equal to `hash_string("")`.
    pub fn empty() -> Self {
        Self::empty_for(crate::HashFormat::V1)
    }

    /// The empty tree under an explicit [`crate::HashFormat`].
    pub fn empty_for(format: crate::HashFormat) -> Self {
        Tree {
            hash: Self::empty_hash_for(format),
            entries: Vec::new(),
        }
    }

    /// Hash that represents an empty tree. Useful as a sentinel.
    pub fn empty_hash() -> Hash {
        Self::empty_hash_for(crate::HashFormat::V1)
    }

    /// Hash that represents an empty tree under `format`.
    pub fn empty_hash_for(format: crate::HashFormat) -> Hash {
        crate::hash_format::hash_tree(format, b"")
    }

    /// Find a direct child by name.
    pub fn get(&self, name: &str) -> Option<&TreeEntry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// The blob entries' sizes in the compact form stored beside a tree's
    /// canonical bytes: one LEB128 varint per blob entry, in entry order
    /// (entries are kept sorted by name). `None` unless every blob entry has a
    /// size, and for a tree with no blob entries, so a stored value always
    /// covers the whole tree. See [`Tree::apply_entry_sizes`].
    pub fn encode_entry_sizes(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut any = false;
        for entry in &self.entries {
            if entry.kind != TreeEntryKind::Blob {
                continue;
            }
            write_varint(&mut out, entry.size?);
            any = true;
        }
        any.then_some(out)
    }

    /// Set the blob entries' sizes from [`Tree::encode_entry_sizes`]'s form.
    /// Rejects bytes that don't hold exactly one size per blob entry, leaving
    /// the entries untouched.
    pub fn apply_entry_sizes(&mut self, bytes: &[u8]) -> Result<()> {
        let mut sizes = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (value, used) = read_varint(rest)
                .ok_or_else(|| OakError::Database("malformed tree entry sizes".to_string()))?;
            sizes.push(value);
            rest = &rest[used..];
        }
        let blobs = self
            .entries
            .iter()
            .filter(|entry| entry.kind == TreeEntryKind::Blob)
            .count();
        if sizes.len() != blobs {
            return Err(OakError::Database(format!(
                "tree entry sizes cover {} entries, the tree has {blobs} files",
                sizes.len()
            )));
        }
        let mut sizes = sizes.into_iter();
        for entry in &mut self.entries {
            if entry.kind == TreeEntryKind::Blob {
                entry.size = sizes.next();
            }
        }
        Ok(())
    }
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// One LEB128 value and the bytes it used, or `None` when it's truncated,
/// longer than ten bytes, overflows, or isn't minimal (so each list of sizes
/// has exactly one encoding).
fn read_varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    for (index, byte) in bytes.iter().enumerate().take(10) {
        let part = u64::from(byte & 0x7f);
        if index == 9 && part > 1 {
            return None;
        }
        value |= part << (7 * index);
        if byte & 0x80 == 0 {
            if index > 0 && *byte == 0 {
                return None;
            }
            return Some((value, index + 1));
        }
    }
    None
}

/// Why `name` can't be a tree entry name, or `None` if it's fine.
///
/// The canonical tree preimage ([`serialize_entries`]) uses `\t` as its field
/// separator and `\n` as its line separator, so a name containing either
/// would let distinct trees serialize to identical bytes (hash collision) and
/// stored bytes parse back into different entries (round-trip corruption).
/// `\0`, `/`, empty names, and the reserved `.`/`..` components were never
/// representable as single path components; rejecting `.`/`..` also closes
/// path traversal out of the working-tree root on materialization.
fn entry_name_problem(name: &str) -> Option<&'static str> {
    // Nearly every name is plain.
    let plain = |byte: u8| matches!(byte, b' '..=b'~') && byte != b'/';
    if !matches!(name, "" | "." | "..") && name.bytes().fold(true, |ok, b| ok & plain(b)) {
        return None;
    }
    if name.is_empty() {
        Some("empty filename")
    } else if name == "." || name == ".." {
        Some("'.' and '..' are reserved names")
    } else if name.contains('\n') {
        Some("newline in filename")
    } else if name.contains('\t') {
        Some("tab in filename")
    } else if name.contains('\0') {
        Some("NUL byte in filename")
    } else if name.chars().any(char::is_control) {
        Some("control character in filename")
    } else if name.contains('/') {
        Some("'/' in filename")
    } else {
        None
    }
}

/// The first line of a tree's canonical text, and what follows it. Most of a
/// line is its hash, which is skipped rather than searched for the line's end:
/// a break inside it stays in the line, which then doesn't parse.
fn split_entry(text: &str) -> (&str, Option<&str>) {
    const SHORTEST_HASH: usize = 40;
    let bytes = text.as_bytes();
    let find = |from: usize, byte: u8| {
        let found = bytes.get(from..)?.iter().position(|b| *b == byte)?;
        Some(from + found)
    };
    let end = find(0, b'\t')
        .and_then(|tab| find(tab + 1, b'\t'))
        .and_then(|tab| find(tab + 1 + SHORTEST_HASH, b'\n'));
    match end {
        Some(end) => (&text[..end], Some(&text[end + 1..])),
        None => (text, None),
    }
}

/// Validate a single tree entry name (one path component). See
/// [`entry_name_problem`] for what's rejected and why.
pub fn validate_entry_name(name: &str) -> Result<()> {
    match entry_name_problem(name) {
        Some(problem) => Err(OakError::InvalidPath(format!(
            "invalid tree entry name {name:?}: {problem}"
        ))),
        None => Ok(()),
    }
}

/// Validate every component of a manifest path (normalized first, so leading/
/// trailing/duplicate slashes and backslashes are fine). Rejects components
/// that can't be tree entry names — including `..`, which would otherwise
/// escape the root when the path is materialized.
pub fn validate_tree_path(path: &str) -> Result<()> {
    // Nearly every path is plain, and a scan checks each file of a tree.
    let plain = |byte: u8| matches!(byte, b' '..=b'~') && byte != b'\\';
    if path.bytes().all(plain) && path.split('/').all(|c| !matches!(c, "" | "." | "..")) {
        return Ok(());
    }
    let normalized = normalize_path(path);
    if normalized.is_empty() {
        return Err(OakError::InvalidPath(format!(
            "cannot track {path:?}: path is empty"
        )));
    }
    for component in normalized.split('/').filter(|c| !c.is_empty()) {
        if let Some(problem) = entry_name_problem(component) {
            return Err(OakError::InvalidPath(format!(
                "cannot track {path:?}: {problem}"
            )));
        }
    }
    Ok(())
}

/// Whether `component` names the metadata directory `dir` (`.oak` or `.git`)
/// on some filesystem a working tree can live on. Case-insensitive, and
/// ignoring the trailing dots and spaces Windows strips, because `.OAK` and
/// `.oak.` open the same directory on default macOS and Windows volumes. So
/// do characters those filesystems fold to ASCII (the Kelvin sign is a `k` on
/// APFS) and, on HFS+, invisible characters, which it ignores.
pub fn is_metadata_dir_component(component: &str, dir: &str) -> bool {
    component
        .chars()
        .filter(|c| {
            !matches!(c,
                '\u{200c}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'
                | '\u{206a}'..='\u{206f}'
                | '\u{feff}')
        })
        // The only non-ASCII character that lowercases to an ASCII one.
        .map(|c| if c == '\u{212a}' { 'k' } else { c })
        .collect::<String>()
        .trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(dir)
}

/// Why Windows can't hold a file or directory called `component` under exactly
/// that name, or `None` when it can. Some of these only fail, but others reach
/// a different place than the path says: `\` is a separator, `:` starts a
/// drive or an alternate data stream, trailing dots and spaces are dropped,
/// `NUL` is a device in every directory, and `OAK~1` is the short name NTFS
/// gives `.oak`.
pub fn windows_name_problem(component: &str) -> Option<&'static str> {
    if component.contains(['\\', ':']) || component.ends_with(['.', ' ']) {
        return Some(
            "'\\', ':', or a trailing '.' or space in a path component is unsafe on Windows",
        );
    }
    if component
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*') || c < ' ')
    {
        return Some("Windows file names can't contain <, >, \", |, ?, * or control characters");
    }
    let upper = component.to_ascii_uppercase();
    // A device name keeps its meaning with an extension (`nul.txt`), and
    // with spaces before it.
    let stem = upper.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches(' ');
    let port = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            let mut n = n.chars();
            matches!(n.next(), Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'))
                && n.next().is_none()
        })
    };
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || port("COM")
        || port("LPT")
    {
        return Some("this is a reserved device name on Windows");
    }
    let short_name_of_metadata = ["OAK~", "GIT~", "OAKROO~"].iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    });
    if short_name_of_metadata {
        return Some("this can be the Windows short name of .oak, .git or .oakroot");
    }
    None
}

/// Why a manifest path must not be written into a working tree, or `None`
/// when it's safe. Trees arrive from servers and other users, so this is the
/// boundary between repository content and the machine it's checked out on:
///
/// - Nothing may land inside `.oak/` except the tracked files Oak defines
///   (`.oak/attributes`, and the retired but still trackable
///   `.oak/PERMISSIONS`), plus `.oak/workflows/**`, which Oak no longer
///   tracks but older history holds (Oak CI's workflow files). The rest of
///   that directory is the local database, in-progress markers, and
///   executable hooks, so a tree that could write `.oak/hooks/pre-commit`
///   would run code on the next `oak commit`.
/// - No component may be `.git` (git refuses these too) or a nested `.oak`,
///   which would also change which repository a subdirectory resolves to.
/// - No component may be `.oakroot`, a local state file older CLIs read
///   to decide where a root directory pulls from and pushes to.
/// - On Windows, no component may be a name Windows reads as something else
///   (see [`windows_name_problem`]).
pub fn worktree_path_problem(path: &str) -> Option<String> {
    worktree_path_problem_on(path, cfg!(windows))
}

/// [`worktree_path_problem`] for a working tree on Windows, or on anything
/// else, so either answer can be tested anywhere.
fn worktree_path_problem_on(path: &str, windows: bool) -> Option<String> {
    let components: Vec<&str> = path.split('/').collect();
    for (index, component) in components.iter().enumerate() {
        if let Some(problem) = entry_name_problem(component) {
            return Some(problem.to_string());
        }
        if windows {
            if let Some(problem) = windows_name_problem(component) {
                return Some(problem.to_string());
            }
        }
        if is_metadata_dir_component(component, ".git") {
            return Some("'.git' path component is reserved".to_string());
        }
        if is_metadata_dir_component(component, crate::ignore::ROOT_STATE_FILE) {
            // An older `oak root` trusts the nearest `.oakroot` above the current
            // directory (which server, repo and root a directory holds), so
            // repository content must never be able to plant one.
            return Some("'.oakroot' path component is reserved".to_string());
        }
        if is_metadata_dir_component(component, ".oak") {
            // Only at the repo root, so a tree can't plant a nested repo.
            // `.oak/workflows/` isn't tracked any more (Oak CI kept its
            // workflow files there), but older commits hold it and nothing
            // reads it, so checking one out still writes it.
            let tracked = *component == ".oak"
                && index == 0
                && (crate::ignore::TRACKED_OAK_FILES.contains(&path)
                    || (components.len() > 2 && components[1] == "workflows"));
            if !tracked {
                return Some(
                    "only .oak/attributes and .oak/PERMISSIONS may be tracked inside .oak"
                        .to_string(),
                );
            }
        }
    }
    None
}

/// [`worktree_path_problem`] as an error.
pub fn validate_worktree_path(path: &str) -> Result<()> {
    match worktree_path_problem(path) {
        Some(problem) => Err(OakError::InvalidPath(format!(
            "refusing to write {path:?} into the working tree: {problem}"
        ))),
        None => Ok(()),
    }
}

fn mode_string(kind: TreeEntryKind, mode: FileMode) -> &'static str {
    match (kind, mode) {
        (TreeEntryKind::Tree, _) => "tree",
        (TreeEntryKind::Blob, FileMode::Regular) => "regular",
        (TreeEntryKind::Blob, FileMode::Executable) => "executable",
        (TreeEntryKind::Blob, FileMode::Symlink) => "symlink",
    }
}

/// Serialize a tree's entries into the canonical byte preimage used both for
/// hashing ([`Tree::new`]) and for on-disk storage ([`Tree::canonical_bytes`]).
/// Entries are expected to already be sorted by name.
fn serialize_entries(entries: &[TreeEntry]) -> Vec<u8> {
    let mut out = String::new();
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(e.kind.as_str());
        out.push('\t');
        out.push_str(&e.name);
        out.push('\t');
        out.push_str(e.hash.as_str());
        out.push('\t');
        out.push_str(mode_string(e.kind, e.mode));
    }
    out.into_bytes()
}

/// Output of [`build_tree`]. `root_hash` is the commit-referenced hash;
/// `trees` contains every tree object produced (root + intermediates) in
/// arbitrary order. The caller is responsible for storing them all.
#[derive(Debug)]
pub struct BuiltTree {
    pub root_hash: Hash,
    pub trees: Vec<Tree>,
}

/// Normalize a path string for use as a tree-keyed lookup:
/// - replace backslashes with forward slashes
/// - collapse repeated slashes
/// - strip leading and trailing slashes
pub fn normalize_path(path: &str) -> String {
    let s = path.replace('\\', "/");
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for c in s.chars() {
        if c == '/' {
            if prev_slash || out.is_empty() {
                continue;
            }
            prev_slash = true;
            out.push(c);
        } else {
            prev_slash = false;
            out.push(c);
        }
    }
    while out.ends_with('/') {
        out.pop();
    }
    out
}

/// Build a tree from a flat list of (path, blob_hash, mode) entries.
///
/// Paths are normalized (forward slashes, no leading/trailing/duplicate slashes)
/// and grouped by directory recursively. Returns the root tree hash and every
/// intermediate tree object that was produced.
///
/// Every path component must pass [`validate_tree_path`]; a path that would
/// corrupt the canonical preimage or escape the root is rejected before any
/// tree object is built.
pub fn build_tree(entries: &[ManifestEntry]) -> Result<BuiltTree> {
    for e in entries {
        validate_tree_path(&e.path)?;
    }
    validate_tree_path_conflicts(entries)?;
    Ok(build_tree_unchecked(entries))
}

fn validate_tree_path_conflicts(entries: &[ManifestEntry]) -> Result<()> {
    let mut paths: Vec<String> = entries
        .iter()
        .map(|e| normalize_path(&e.path))
        .filter(|p| !p.is_empty())
        .collect();
    paths.sort();

    // What starts with a path follows it, but not always at once: `a-b` sorts
    // between the file `a` and `a/c`. `open` holds the earlier paths that the
    // next one starts with, each a start of the one after it.
    let mut open: Vec<&str> = Vec::new();
    for next in &paths {
        while open.last().is_some_and(|prev| !next.starts_with(prev)) {
            open.pop();
        }
        for prev in &open {
            if *prev == next {
                return Err(OakError::InvalidPath(format!(
                    "cannot build tree with duplicate path {prev:?}"
                )));
            }
            if next.as_bytes()[prev.len()] == b'/' {
                return Err(OakError::InvalidPath(format!(
                    "cannot build tree with both file {prev:?} and child path {next:?}"
                )));
            }
        }
        open.push(next);
    }

    Ok(())
}

/// [`build_tree`] without path validation. For `Manifest::new`, which only
/// needs the root hash as a diff identity and never stores the tree objects —
/// it must stay infallible. Storage paths go through [`build_tree`].
pub(crate) fn build_tree_unchecked(entries: &[ManifestEntry]) -> BuiltTree {
    let normalized: Vec<ManifestEntry> = entries
        .iter()
        .map(|e| ManifestEntry {
            path: normalize_path(&e.path),
            blob_hash: e.blob_hash.clone(),
            mode: e.mode,
        })
        .filter(|e| !e.path.is_empty())
        .collect();

    let mut trees = Vec::new();
    let root = build_subtree(normalized, &mut trees);
    let root_hash = root.hash.clone();
    trees.push(root);
    BuiltTree { root_hash, trees }
}

fn build_subtree(entries: Vec<ManifestEntry>, trees: &mut Vec<Tree>) -> Tree {
    let mut groups: BTreeMap<String, Vec<ManifestEntry>> = BTreeMap::new();
    let mut tree_entries: Vec<TreeEntry> = Vec::new();

    for e in entries {
        match e.path.find('/') {
            Some(slash) => {
                let component = e.path[..slash].to_string();
                let rest = e.path[slash + 1..].to_string();
                groups.entry(component).or_default().push(ManifestEntry {
                    path: rest,
                    blob_hash: e.blob_hash,
                    mode: e.mode,
                });
            }
            None => {
                tree_entries.push(TreeEntry {
                    name: e.path,
                    kind: TreeEntryKind::Blob,
                    hash: e.blob_hash,
                    mode: e.mode,
                    size: None,
                });
            }
        }
    }

    for (name, sub_entries) in groups {
        let subtree = build_subtree(sub_entries, trees);
        let sub_hash = subtree.hash.clone();
        trees.push(subtree);
        tree_entries.push(TreeEntry {
            name,
            kind: TreeEntryKind::Tree,
            hash: sub_hash,
            mode: FileMode::Regular,
            size: None,
        });
    }

    // Names were validated path-component-wise by `build_tree` (or the caller
    // accepted unchecked hashing via `build_tree_unchecked`).
    Tree::new_unchecked(tree_entries)
}

/// The deepest folder a walk follows. The walks recurse, so a chain of folders
/// without an end would run them out of stack.
pub const MAX_TREE_DEPTH: usize = 256;

/// The most a walk that lists a tree's files may list. Trees are
/// content-addressed, so one can name the same subtree many times over, and a
/// few dozen small trees can stand for more files than fit in memory. A server
/// lists trees other people pushed, so it always sets a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListingLimit {
    /// Files and folders passed.
    pub entries: usize,
    /// Bytes of their paths.
    pub path_bytes: usize,
}

impl ListingLimit {
    /// For trees of one's own.
    pub const NONE: Self = Self {
        entries: usize::MAX,
        path_bytes: usize::MAX,
    };
    /// Everything in one tree somebody else made.
    pub const WHOLE_TREE: Self = Self {
        entries: 1_000_000,
        path_bytes: 256 * 1024 * 1024,
    };
}

/// What a walk may still list of its [`ListingLimit`].
#[derive(Debug)]
pub struct Listing {
    left: ListingLimit,
}

impl Listing {
    pub fn new(limit: ListingLimit) -> Self {
        Self { left: limit }
    }

    /// Count the file or folder at `path`; an error once past the limit.
    pub fn add(&mut self, path: &str) -> Result<()> {
        match (
            self.left.entries.checked_sub(1),
            self.left.path_bytes.checked_sub(path.len()),
        ) {
            (Some(entries), Some(path_bytes)) => {
                self.left = ListingLimit {
                    entries,
                    path_bytes,
                };
                Ok(())
            }
            _ => Err(OakError::InvalidArgument(
                "too many files to list at once".to_string(),
            )),
        }
    }
}

/// Refuse to follow the folder at `path` when it is nested too deeply.
pub fn check_depth(path: &str) -> Result<()> {
    if path.bytes().filter(|byte| *byte == b'/').count() >= MAX_TREE_DEPTH {
        return Err(OakError::InvalidArgument(format!(
            "folders are nested more than {MAX_TREE_DEPTH} deep"
        )));
    }
    Ok(())
}

/// Walk a tree depth-first, producing the equivalent flat list of entries
/// (with full paths). Subtrees are fetched via the provided closure.
///
/// The closure typically reads from a Repository; the closure indirection
/// keeps oak-core dependency-free.
pub fn flatten_tree<F>(root: &Hash, fetch: &mut F) -> Result<Vec<ManifestEntry>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    flatten_tree_within(root, ListingLimit::NONE, fetch)
}

/// [`flatten_tree`], failing on a tree with more than `limit` in it.
pub fn flatten_tree_within<F>(
    root: &Hash,
    limit: ListingLimit,
    fetch: &mut F,
) -> Result<Vec<ManifestEntry>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let mut out = Vec::new();
    flatten_subtree_into(root, "", fetch, &mut out, &mut Listing::new(limit))?;
    Ok(out)
}

/// `prefix/name`, allocated at exactly its final length. `format!` reserves
/// about twice the prefix length here, and a flattened manifest keeps one of
/// these per file.
pub(crate) fn child_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        return name.to_string();
    }
    let mut path = String::with_capacity(prefix.len() + 1 + name.len());
    path.push_str(prefix);
    path.push('/');
    path.push_str(name);
    path
}

/// Append every blob under the tree `root` to `out`, with paths prefixed by
/// `prefix` (the tree's own path; empty for a root).
pub(crate) fn flatten_subtree_into<F>(
    root: &Hash,
    prefix: &str,
    fetch: &mut F,
    out: &mut Vec<ManifestEntry>,
    listing: &mut Listing,
) -> Result<()>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    if root == &Tree::empty_hash() {
        return Ok(());
    }
    check_depth(prefix)?;
    let tree = fetch(root)?;
    flatten_recursive(&tree, prefix, fetch, out, listing)
}

fn flatten_recursive<F>(
    tree: &Tree,
    prefix: &str,
    fetch: &mut F,
    out: &mut Vec<ManifestEntry>,
    listing: &mut Listing,
) -> Result<()>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    for entry in &tree.entries {
        let path = child_path(prefix, &entry.name);
        listing.add(&path)?;
        match entry.kind {
            TreeEntryKind::Blob => {
                out.push(ManifestEntry {
                    path,
                    blob_hash: entry.hash.clone(),
                    mode: entry.mode,
                });
            }
            TreeEntryKind::Tree => {
                check_depth(&path)?;
                let sub = fetch(&entry.hash)?;
                flatten_recursive(&sub, &path, fetch, out, listing)?;
            }
        }
    }
    Ok(())
}

/// Resolve a slash-separated path within the tree rooted at `root`.
/// Returns the final TreeEntry, or None if any component is missing.
pub fn resolve_path<F>(root: &Hash, path: &str, fetch: &mut F) -> Result<Option<TreeEntry>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let path = normalize_path(path);
    if path.is_empty() {
        return Ok(None);
    }
    if root == &Tree::empty_hash() {
        return Ok(None);
    }
    let mut current = fetch(root)?;
    let mut iter = path.split('/').peekable();
    while let Some(component) = iter.next() {
        let entry = match current.entries.iter().find(|e| e.name == component) {
            Some(e) => e.clone(),
            None => return Ok(None),
        };
        if iter.peek().is_none() {
            return Ok(Some(entry));
        }
        if entry.kind != TreeEntryKind::Tree {
            return Ok(None);
        }
        current = fetch(&entry.hash)?;
    }
    Ok(None)
}

/// Find the subtree rooted at `path` (a directory). Returns `Some(hash)` if the
/// path exists and is a tree, `None` otherwise. An empty path returns the
/// original `root`.
pub fn subtree_at_path<F>(root: &Hash, path: &str, fetch: &mut F) -> Result<Option<Hash>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let path = normalize_path(path);
    if path.is_empty() {
        return Ok(Some(root.clone()));
    }
    match resolve_path(root, &path, fetch)? {
        Some(entry) if entry.kind == TreeEntryKind::Tree => Ok(Some(entry.hash)),
        _ => Ok(None),
    }
}

/// Diff two trees, returning file-level changes with exact-hash rename
/// detection.
///
/// Walks both trees together and descends only into subtrees whose hashes
/// differ, so a change touching `k` paths fetches O(k × depth) trees instead
/// of flattening both sides. The changed entries are then classified by
/// [`Manifest::diff_entries_with_renames`], so the result — rename pairing
/// included — is exactly what flattening both trees in name order and
/// diffing those manifests produces.
pub fn diff_trees<F>(
    a_root: Option<&Hash>,
    b_root: Option<&Hash>,
    fetch: &mut F,
    config: &RenameConfig,
) -> Result<Vec<FileChange>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    diff_trees_within(a_root, b_root, ListingLimit::NONE, fetch, config)
}

/// [`diff_trees`], failing on a change with more than `limit` in it.
pub fn diff_trees_within<F>(
    a_root: Option<&Hash>,
    b_root: Option<&Hash>,
    limit: ListingLimit,
    fetch: &mut F,
    _config: &RenameConfig,
) -> Result<Vec<FileChange>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let (old_side, new_side) = diff_tree_entries_within(a_root, b_root, limit, fetch)?;
    let old = Manifest {
        hash: a_root.cloned().unwrap_or_else(Tree::empty_hash),
        entries: old_side,
    };
    Ok(old.diff_entries_with_renames(&new_side))
}

/// The files that differ between trees `a_root` and `b_root`, unpaired: the
/// first list holds each differing path's `a`-side entry, the second its
/// `b`-side entry, so a path present on only one side appears in only one
/// list and a content or mode change appears in both. Walks only subtrees
/// whose hashes differ, like [`diff_trees`].
pub fn diff_tree_entries<F>(
    a_root: Option<&Hash>,
    b_root: Option<&Hash>,
    fetch: &mut F,
) -> Result<(Vec<ManifestEntry>, Vec<ManifestEntry>)>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    diff_tree_entries_within(a_root, b_root, ListingLimit::NONE, fetch)
}

/// [`diff_tree_entries`], failing on a change with more than `limit` in it.
pub fn diff_tree_entries_within<F>(
    a_root: Option<&Hash>,
    b_root: Option<&Hash>,
    limit: ListingLimit,
    fetch: &mut F,
) -> Result<(Vec<ManifestEntry>, Vec<ManifestEntry>)>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let empty = Tree::empty_hash();
    let mut old_side = Vec::new();
    let mut new_side = Vec::new();
    diff_subtrees(
        a_root.unwrap_or(&empty),
        b_root.unwrap_or(&empty),
        "",
        fetch,
        &mut old_side,
        &mut new_side,
        &mut Listing::new(limit),
    )?;
    Ok((old_side, new_side))
}

/// Apply file-level edits to the tree at `root` without flattening it: each
/// path in `removals` drops the file there (a path that holds no file is left
/// alone), then each entry in `upserts` adds or replaces the file at its path.
/// Only the directories on edited paths are fetched and rebuilt —
/// O(edits × depth) instead of O(files).
///
/// The root equals [`build_tree`] over the flattened `root` with the same
/// edits applied, and fails where that would: a file and a child path at one
/// path, or two upserts of one path, are an [`OakError::InvalidPath`] error.
/// `trees` holds only the directories the edits created; unchanged subtrees
/// are referenced by hash.
pub fn edit_tree<F>(
    root: &Hash,
    upserts: &[ManifestEntry],
    removals: &[String],
    fetch: &mut F,
) -> Result<BuiltTree>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    if upserts.is_empty() && removals.is_empty() {
        return Ok(BuiltTree {
            root_hash: root.clone(),
            trees: Vec::new(),
        });
    }
    let mut edits: Vec<(String, Option<&ManifestEntry>)> = Vec::new();
    for path in removals {
        let path = normalize_path(path);
        if !path.is_empty() {
            edits.push((path, None));
        }
    }
    for entry in upserts {
        validate_tree_path(&entry.path)?;
        edits.push((normalize_path(&entry.path), Some(entry)));
    }
    let edits: Vec<(&str, Option<&ManifestEntry>)> = edits
        .iter()
        .map(|(path, edit)| (path.as_str(), *edit))
        .collect();
    let mut trees = Vec::new();
    let root_hash =
        edit_dir(dir_hash(root), edits, "", fetch, &mut trees)?.unwrap_or_else(Tree::empty_hash);
    Ok(BuiltTree { root_hash, trees })
}

/// A directory hash, with the empty tree normalized to "no directory".
pub(crate) fn dir_hash(hash: &Hash) -> Option<&Hash> {
    (hash != &Tree::empty_hash()).then_some(hash)
}

/// Apply `edits` (paths relative to this directory; `None` removes) to the
/// directory `dir` at `prefix`. Returns the new directory's hash, or `None`
/// when it ends up empty.
fn edit_dir<F>(
    dir: Option<&Hash>,
    edits: Vec<(&str, Option<&ManifestEntry>)>,
    prefix: &str,
    fetch: &mut F,
    trees: &mut Vec<Tree>,
) -> Result<Option<Hash>>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let tree = match dir {
        Some(hash) => load_tree(hash, fetch)?,
        None => Tree::empty(),
    };
    let mut entries: BTreeMap<String, TreeEntry> = tree
        .entries
        .into_iter()
        .map(|e| (e.name.clone(), e))
        .collect();
    let mut here: BTreeMap<&str, Vec<Option<&ManifestEntry>>> = BTreeMap::new();
    let mut below: BTreeMap<&str, Vec<(&str, Option<&ManifestEntry>)>> = BTreeMap::new();
    for (path, edit) in edits {
        match path.split_once('/') {
            None => here.entry(path).or_default().push(edit),
            Some((name, rest)) => below.entry(name).or_default().push((rest, edit)),
        }
    }
    let mut names: Vec<&str> = here.keys().chain(below.keys()).copied().collect();
    names.sort_unstable();
    names.dedup();

    for name in names {
        let path = child_path(prefix, name);
        let direct = here.remove(name).unwrap_or_default();
        let puts: Vec<&ManifestEntry> = direct.iter().flatten().copied().collect();
        if puts.len() > 1 {
            return Err(OakError::InvalidPath(format!(
                "cannot build tree with duplicate path {path:?}"
            )));
        }
        let mut node = entries.remove(name);
        if direct.iter().any(Option::is_none)
            && node.as_ref().is_some_and(|e| e.kind == TreeEntryKind::Blob)
        {
            node = None;
        }
        if let Some(nested) = below.remove(name) {
            match node.as_ref() {
                // Removing files beneath a file is a no-op; adding one clashes.
                Some(file) if file.kind == TreeEntryKind::Blob => {
                    if let Some(child) = nested.iter().find_map(|(_, edit)| *edit) {
                        return Err(OakError::InvalidPath(format!(
                            "cannot build tree with both file {path:?} and child path {:?}",
                            normalize_path(&child.path)
                        )));
                    }
                }
                _ => {
                    let sub = node.as_ref().map(|e| e.hash.clone());
                    node = edit_dir(sub.as_ref().and_then(dir_hash), nested, &path, fetch, trees)?
                        .map(|hash| TreeEntry {
                            name: name.to_string(),
                            kind: TreeEntryKind::Tree,
                            hash,
                            mode: FileMode::Regular,
                            size: None,
                        });
                }
            }
        }
        if let Some(file) = puts.first() {
            if let Some(dir) = node
                .as_ref()
                .filter(|e| e.kind == TreeEntryKind::Tree && e.hash != Tree::empty_hash())
            {
                let child = first_file_under(&dir.hash, &path, trees, fetch)?;
                return Err(OakError::InvalidPath(format!(
                    "cannot build tree with both file {path:?} and child path {child:?}"
                )));
            }
            node = Some(TreeEntry {
                name: name.to_string(),
                kind: TreeEntryKind::Blob,
                hash: file.blob_hash.clone(),
                mode: file.mode,
                size: None,
            });
        }
        if let Some(node) = node {
            entries.insert(name.to_string(), node);
        }
    }

    if entries.is_empty() {
        return Ok(None);
    }
    let tree = Tree::new(entries.into_values().collect())?;
    let hash = tree.hash.clone();
    if Some(&hash) != dir {
        trees.push(tree);
    }
    Ok(Some(hash))
}

/// Some file path beneath the directory `dir` at `prefix`, for error messages.
/// `created` holds directories the edit built and hasn't stored.
fn first_file_under<F>(dir: &Hash, prefix: &str, created: &[Tree], fetch: &mut F) -> Result<String>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let mut load = |hash: &Hash| match created.iter().find(|t| &t.hash == hash) {
        Some(tree) => Ok(tree.clone()),
        None => load_tree(hash, fetch),
    };
    let mut path = prefix.to_string();
    let mut current = load(dir)?;
    while let Some(entry) = entries_by_name(&current).first().copied().cloned() {
        path = child_path(&path, &entry.name);
        if entry.kind == TreeEntryKind::Blob {
            break;
        }
        current = load(&entry.hash)?;
    }
    Ok(path)
}

/// Fetch a tree, answering the empty-tree sentinel without a lookup (it is
/// never stored).
pub(crate) fn load_tree<F>(hash: &Hash, fetch: &mut F) -> Result<Tree>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    if hash == &Tree::empty_hash() {
        Ok(Tree::empty())
    } else {
        fetch(hash)
    }
}

/// A tree's entries in name order. Oak trees are stored sorted, but other
/// backends (git sorts directories as `name/`) need not be.
pub(crate) fn entries_by_name(tree: &Tree) -> Vec<&TreeEntry> {
    let mut entries: Vec<&TreeEntry> = tree.entries.iter().collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Collect the entries that differ between trees `a` and `b` (both rooted at
/// `prefix`): `old` gets the `a`-side files, `new` the `b`-side files.
/// Subtrees with equal hashes are skipped without being fetched.
fn diff_subtrees<F>(
    a: &Hash,
    b: &Hash,
    prefix: &str,
    fetch: &mut F,
    old: &mut Vec<ManifestEntry>,
    new: &mut Vec<ManifestEntry>,
    listing: &mut Listing,
) -> Result<()>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    if a == b {
        return Ok(());
    }
    listing.add(prefix)?;
    check_depth(prefix)?;
    let a_tree = load_tree(a, fetch)?;
    let b_tree = load_tree(b, fetch)?;
    let a_entries = entries_by_name(&a_tree);
    let b_entries = entries_by_name(&b_tree);
    let (mut i, mut j) = (0, 0);
    while i < a_entries.len() || j < b_entries.len() {
        let order = match (a_entries.get(i), b_entries.get(j)) {
            (Some(x), Some(y)) => x.name.cmp(&y.name),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, _) => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                push_entry_files(a_entries[i], prefix, fetch, old, listing)?;
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                push_entry_files(b_entries[j], prefix, fetch, new, listing)?;
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                let (x, y) = (a_entries[i], b_entries[j]);
                i += 1;
                j += 1;
                if x.kind == y.kind && x.hash == y.hash && x.mode == y.mode {
                    continue;
                }
                if x.kind == TreeEntryKind::Tree && y.kind == TreeEntryKind::Tree {
                    let path = child_path(prefix, &x.name);
                    diff_subtrees(&x.hash, &y.hash, &path, fetch, old, new, listing)?;
                } else {
                    push_entry_files(x, prefix, fetch, old, listing)?;
                    push_entry_files(y, prefix, fetch, new, listing)?;
                }
            }
        }
    }
    Ok(())
}

/// Every file at or under `entry` (a direct child of the tree at `prefix`).
fn push_entry_files<F>(
    entry: &TreeEntry,
    prefix: &str,
    fetch: &mut F,
    out: &mut Vec<ManifestEntry>,
    listing: &mut Listing,
) -> Result<()>
where
    F: FnMut(&Hash) -> Result<Tree>,
{
    let path = child_path(prefix, &entry.name);
    listing.add(&path)?;
    match entry.kind {
        TreeEntryKind::Blob => {
            out.push(ManifestEntry {
                path,
                blob_hash: entry.hash.clone(),
                mode: entry.mode,
            });
            Ok(())
        }
        TreeEntryKind::Tree => flatten_subtree_into(&entry.hash, &path, fetch, out, listing),
    }
}

/// Random small repos for checking tree-level walks against their flat
/// equivalents.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::HashMap;

    pub(crate) struct Rng(pub(crate) u64);

    impl Rng {
        pub(crate) fn below(&mut self, n: u64) -> u64 {
            // xorshift64*
            let mut x = self.0 | 1;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        }
    }

    // A tiny alphabet and shallow depth make sides collide on names and on
    // file-vs-directory positions.
    const NAMES: [&str; 4] = ["a", "b", "c", "d"];

    fn random_path(rng: &mut Rng) -> String {
        let depth = 1 + rng.below(3);
        (0..depth)
            .map(|_| NAMES[rng.below(NAMES.len() as u64) as usize])
            .collect::<Vec<_>>()
            .join("/")
    }

    // Few distinct contents, so exact-hash renames and duplicate blobs occur.
    fn random_blob(rng: &mut Rng) -> Hash {
        hash_string(&format!("content-{}", rng.below(6)))
    }

    fn random_mode(rng: &mut Rng) -> FileMode {
        match rng.below(8) {
            0 => FileMode::Executable,
            1 => FileMode::Symlink,
            _ => FileMode::Regular,
        }
    }

    fn is_under(path: &str, dir: &str) -> bool {
        path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
    }

    /// Add `entry`, dropping whatever it would clash with: the same path, a
    /// file at one of its ancestor directories, or files beneath it.
    fn put(entries: &mut Vec<ManifestEntry>, entry: ManifestEntry) {
        entries.retain(|e| {
            e.path != entry.path
                && !is_under(&entry.path, &e.path)
                && !is_under(&e.path, &entry.path)
        });
        entries.push(entry);
    }

    pub(crate) fn random_entries(rng: &mut Rng, files: u64) -> Vec<ManifestEntry> {
        let mut entries = Vec::new();
        for _ in 0..files {
            let entry = ManifestEntry {
                path: random_path(rng),
                blob_hash: random_blob(rng),
                mode: random_mode(rng),
            };
            put(&mut entries, entry);
        }
        entries
    }

    /// Apply `edits` random edits: content changes, mode flips, deletes,
    /// adds, renames, and file/directory replacements.
    pub(crate) fn mutate(rng: &mut Rng, base: &[ManifestEntry], edits: u64) -> Vec<ManifestEntry> {
        let mut entries = base.to_vec();
        for _ in 0..edits {
            let pick = |rng: &mut Rng, entries: &[ManifestEntry]| {
                (!entries.is_empty()).then(|| rng.below(entries.len() as u64) as usize)
            };
            match rng.below(6) {
                0 => {
                    if let Some(i) = pick(rng, &entries) {
                        entries[i].blob_hash = random_blob(rng);
                    }
                }
                1 => {
                    if let Some(i) = pick(rng, &entries) {
                        entries[i].mode = random_mode(rng);
                    }
                }
                2 => {
                    if let Some(i) = pick(rng, &entries) {
                        entries.remove(i);
                    }
                }
                3 => {
                    if let Some(i) = pick(rng, &entries) {
                        let moved = entries.remove(i);
                        let path = random_path(rng);
                        put(&mut entries, ManifestEntry { path, ..moved });
                    }
                }
                4 => {
                    // Replace a directory with a file (or a file with a dir).
                    if let Some(i) = pick(rng, &entries) {
                        let path = entries[i].path.clone();
                        let target = match rng.below(2) {
                            0 => path.rsplit_once('/').map(|(dir, _)| dir.to_string()),
                            _ => Some(format!("{path}/{}", NAMES[rng.below(4) as usize])),
                        };
                        if let Some(path) = target {
                            let entry = ManifestEntry {
                                path,
                                blob_hash: random_blob(rng),
                                mode: random_mode(rng),
                            };
                            put(&mut entries, entry);
                        }
                    }
                }
                _ => {
                    let entry = ManifestEntry {
                        path: random_path(rng),
                        blob_hash: random_blob(rng),
                        mode: random_mode(rng),
                    };
                    put(&mut entries, entry);
                }
            }
        }
        entries
    }

    /// An in-memory tree store.
    #[derive(Default)]
    pub(crate) struct Store {
        pub(crate) trees: HashMap<Hash, Tree>,
    }

    impl Store {
        pub(crate) fn add_entries(&mut self, entries: &[ManifestEntry]) -> Hash {
            let built = build_tree(entries).expect("random entries are clash-free");
            for tree in built.trees {
                self.trees.insert(tree.hash.clone(), tree);
            }
            built.root_hash
        }

        pub(crate) fn add_trees(&mut self, trees: Vec<Tree>) {
            for tree in trees {
                self.trees.insert(tree.hash.clone(), tree);
            }
        }

        pub(crate) fn fetch(&self, hash: &Hash) -> Result<Tree> {
            self.trees
                .get(hash)
                .cloned()
                .ok_or_else(|| OakError::Database(format!("tree not found: {hash}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn entry(path: &str, content: &str) -> ManifestEntry {
        ManifestEntry {
            path: path.to_string(),
            blob_hash: hash_string(content),
            mode: FileMode::Regular,
        }
    }

    fn fetcher(trees: Vec<Tree>) -> impl FnMut(&Hash) -> Result<Tree> {
        let map: HashMap<String, Tree> = trees.into_iter().map(|t| (t.hash.0.clone(), t)).collect();
        move |h: &Hash| {
            map.get(&h.0)
                .cloned()
                .ok_or_else(|| crate::error::OakError::Database(format!("tree not found: {h}")))
        }
    }

    #[test]
    fn empty_tree_hash_matches_sentinel() {
        let t = Tree::empty();
        assert_eq!(t.hash, Tree::empty_hash());
        assert_eq!(t.hash, hash_string(""));
    }

    #[test]
    fn tree_hash_is_deterministic() {
        let entries = vec![
            TreeEntry {
                name: "a".to_string(),
                kind: TreeEntryKind::Blob,
                hash: hash_string("a"),
                mode: FileMode::Regular,
                size: None,
            },
            TreeEntry {
                name: "b".to_string(),
                kind: TreeEntryKind::Blob,
                hash: hash_string("b"),
                mode: FileMode::Regular,
                size: None,
            },
        ];
        let t1 = Tree::new(entries.clone()).unwrap();
        // Reverse order — should produce the same hash because Tree::new sorts.
        let t2 = Tree::new(entries.into_iter().rev().collect()).unwrap();
        assert_eq!(t1.hash, t2.hash);
    }

    #[test]
    fn canonical_bytes_is_hash_preimage() {
        let entries = vec![
            TreeEntry {
                name: "a.txt".to_string(),
                kind: TreeEntryKind::Blob,
                hash: hash_string("a"),
                mode: FileMode::Executable,
                size: None,
            },
            TreeEntry {
                name: "sub".to_string(),
                kind: TreeEntryKind::Tree,
                hash: hash_string("sub"),
                mode: FileMode::Regular,
                size: None,
            },
            TreeEntry {
                name: "link".to_string(),
                kind: TreeEntryKind::Blob,
                hash: hash_string("l"),
                mode: FileMode::Symlink,
                size: None,
            },
        ];
        let t = Tree::new(entries).unwrap();
        // The stored bytes are exactly what the hash is computed over.
        assert_eq!(hash_bytes(&t.canonical_bytes()), t.hash);
    }

    #[test]
    fn canonical_bytes_round_trips() {
        let entries = vec![
            TreeEntry {
                name: "a.txt".to_string(),
                kind: TreeEntryKind::Blob,
                hash: hash_string("a"),
                mode: FileMode::Executable,
                size: None,
            },
            TreeEntry {
                name: "sub".to_string(),
                kind: TreeEntryKind::Tree,
                hash: hash_string("sub"),
                mode: FileMode::Regular,
                size: None,
            },
        ];
        let t = Tree::new(entries).unwrap();
        let bytes = t.canonical_bytes();
        let t2 = Tree::from_canonical_bytes(t.hash.clone(), &bytes).unwrap();
        assert_eq!(t2.hash, t.hash);
        // Equal canonical bytes ⇒ identical names/kinds/hashes/modes and order.
        assert_eq!(t2.canonical_bytes(), bytes);
    }

    #[test]
    fn from_canonical_bytes_empty_is_empty_tree() {
        let t = Tree::from_canonical_bytes(Tree::empty_hash(), b"").unwrap();
        assert!(t.entries.is_empty());
    }

    #[test]
    fn build_tree_groups_by_directory() {
        let entries = vec![
            entry("src/lib.rs", "lib"),
            entry("src/bin/main.rs", "main"),
            entry("README.md", "readme"),
        ];
        let built = build_tree(&entries).unwrap();

        let mut fetch = fetcher(built.trees);
        let flat = flatten_tree(&built.root_hash, &mut fetch).unwrap();
        let paths: Vec<&str> = flat.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"src/lib.rs"));
        assert!(paths.contains(&"src/bin/main.rs"));
        assert!(paths.contains(&"README.md"));
        assert_eq!(flat.len(), 3);
    }

    #[test]
    fn build_tree_rejects_file_directory_collision() {
        let entries = vec![entry("src", "file"), entry("src/main.rs", "main")];
        let err = build_tree(&entries).unwrap_err();
        assert!(
            err.to_string().contains("both file"),
            "expected file/directory collision error, got {err}"
        );
        // Names that sort between a file and what is under it don't hide it.
        for between in ["src-gen/a", "src.rs", "src b"] {
            let entries = vec![
                entry("src/main.rs", "main"),
                entry(between, "other"),
                entry("src", "file"),
            ];
            let err = build_tree(&entries).expect_err(between);
            assert!(err.to_string().contains("both file"), "{between}: {err}");
        }
    }

    /// Whatever the names, a tree is built exactly when no file is also a
    /// folder and no path is there twice, and it lists back what went in.
    #[test]
    fn build_tree_takes_a_file_list_or_refuses_it_like_a_plain_map() {
        use super::test_support::{Rng, Store};
        let mut rng = Rng(0x5EED);
        // `-`, `.` and a space sort before `/`; the rest after it.
        const NAMES: [&str; 7] = ["a", "a-", "a.b", "a b", "ab", "A", "\u{e9}"];
        let (mut built_some, mut refused_some) = (0, 0);
        for round in 0..4000 {
            let entries: Vec<ManifestEntry> = (0..rng.below(7))
                .map(|_| {
                    let parts: Vec<&str> = (0..1 + rng.below(3))
                        .map(|_| NAMES[rng.below(NAMES.len() as u64) as usize])
                        .collect();
                    entry(&parts.join("/"), &rng.below(3).to_string())
                })
                .collect();
            let paths: std::collections::BTreeSet<&str> =
                entries.iter().map(|e| e.path.as_str()).collect();
            let clash = paths.len() != entries.len()
                || paths.iter().any(|path| {
                    path.match_indices('/')
                        .any(|(at, _)| paths.contains(&path[..at]))
                });
            match build_tree(&entries) {
                Err(_) => {
                    assert!(clash, "round {round}: refused {paths:?}");
                    refused_some += 1;
                }
                Ok(built) => {
                    assert!(!clash, "round {round}: built {paths:?}");
                    let mut store = Store::default();
                    let root = built.root_hash.clone();
                    store.add_trees(built.trees);
                    let flat = flatten_tree(&root, &mut |h: &Hash| store.fetch(h)).unwrap();
                    let key = |e: &ManifestEntry| (e.path.clone(), e.blob_hash.to_string());
                    let mut got: Vec<_> = flat.iter().map(key).collect();
                    let mut want: Vec<_> = entries.iter().map(key).collect();
                    got.sort();
                    want.sort();
                    assert_eq!(got, want, "round {round}");
                    built_some += 1;
                }
            }
        }
        assert!(built_some > 500 && refused_some > 500);
    }

    #[test]
    fn build_tree_rejects_duplicate_paths() {
        let entries = vec![entry("src/main.rs", "one"), entry("src/main.rs", "two")];
        let err = build_tree(&entries).unwrap_err();
        assert!(
            err.to_string().contains("duplicate path"),
            "expected duplicate path error, got {err}"
        );
    }

    #[test]
    fn build_tree_dedup_subtrees() {
        // Same subtree content in two places should produce identical sub-hashes.
        let entries_a = vec![entry("dir/a.txt", "same"), entry("dir/b.txt", "same2")];
        let entries_b = vec![
            entry("other/dir/a.txt", "same"),
            entry("other/dir/b.txt", "same2"),
        ];
        let built_a = build_tree(&entries_a).unwrap();
        let built_b = build_tree(&entries_b).unwrap();

        let dir_hash_a = {
            let mut fetch = fetcher(built_a.trees.clone());
            subtree_at_path(&built_a.root_hash, "dir", &mut fetch).unwrap()
        };
        let dir_hash_b = {
            let mut fetch = fetcher(built_b.trees.clone());
            subtree_at_path(&built_b.root_hash, "other/dir", &mut fetch).unwrap()
        };
        assert!(dir_hash_a.is_some());
        assert_eq!(dir_hash_a, dir_hash_b);
    }

    #[test]
    fn build_tree_normalizes_paths() {
        let entries = vec![
            ManifestEntry {
                path: "src\\lib.rs".to_string(),
                blob_hash: hash_string("lib"),
                mode: FileMode::Regular,
            },
            entry("/leading/slash.txt", "x"),
            entry("double//slash.txt", "y"),
        ];
        let built = build_tree(&entries).unwrap();
        let mut fetch = fetcher(built.trees);
        let flat = flatten_tree(&built.root_hash, &mut fetch).unwrap();
        let paths: Vec<&str> = flat.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"src/lib.rs"));
        assert!(paths.contains(&"leading/slash.txt"));
        assert!(paths.contains(&"double/slash.txt"));
    }

    #[test]
    fn flatten_round_trips_through_manifest_hash() {
        let entries = vec![
            entry("a/b/c.txt", "c"),
            entry("a/d.txt", "d"),
            entry("e.txt", "e"),
        ];
        let original = Manifest::new(entries.clone());
        let built = build_tree(&entries).unwrap();
        let mut fetch = fetcher(built.trees);
        let flat = flatten_tree(&built.root_hash, &mut fetch).unwrap();
        let round_tripped = Manifest::new(flat);
        assert_eq!(original.hash, round_tripped.hash);
    }

    /// `levels` trees over one file, each naming the one below `copies` times.
    fn nested(levels: usize, copies: usize) -> (Hash, Vec<Tree>) {
        let mut trees = vec![build_tree(&[entry("f", "x")]).unwrap().trees.remove(0)];
        for _ in 0..levels {
            let below = trees.last().unwrap().hash.clone();
            let entries = (0..copies).map(|i| TreeEntry {
                name: format!("d{i}"),
                kind: TreeEntryKind::Tree,
                hash: below.clone(),
                mode: FileMode::Regular,
                size: None,
            });
            trees.push(Tree::new(entries.collect()).unwrap());
        }
        (trees.last().unwrap().hash.clone(), trees)
    }

    #[test]
    fn listing_a_tree_that_repeats_itself_stops_at_the_limit() {
        let limit = |entries, path_bytes| ListingLimit {
            entries,
            path_bytes,
        };
        let (root, trees) = nested(60, 2);
        let mut fetch = fetcher(trees);
        for limit in [limit(1_000, usize::MAX), limit(usize::MAX, 100_000)] {
            assert!(flatten_tree_within(&root, limit, &mut fetch).is_err());
            let config = RenameConfig::default();
            assert!(diff_trees_within(None, Some(&root), limit, &mut fetch, &config).is_err());
            assert!(diff_trees_within(Some(&root), None, limit, &mut fetch, &config).is_err());
        }
        // Six folders and four files.
        let (root, trees) = nested(2, 2);
        let mut fetch = fetcher(trees);
        let listed = flatten_tree_within(&root, limit(10, 1_000), &mut fetch).unwrap();
        assert_eq!(listed.len(), 4);
        assert!(flatten_tree_within(&root, limit(9, 1_000), &mut fetch).is_err());
    }

    #[test]
    fn folders_are_followed_to_a_depth() {
        let none = ListingLimit::NONE;
        let (root, trees) = nested(MAX_TREE_DEPTH, 1);
        let mut fetch = fetcher(trees);
        assert_eq!(flatten_tree(&root, &mut fetch).unwrap().len(), 1);
        let (root, trees) = nested(5_000, 1);
        let mut fetch = fetcher(trees);
        assert!(flatten_tree(&root, &mut fetch).is_err());
        assert!(diff_tree_entries_within(None, Some(&root), none, &mut fetch).is_err());
    }

    #[test]
    fn resolve_path_finds_blob_and_tree() {
        let entries = vec![entry("a/b/c.txt", "c"), entry("a/d.txt", "d")];
        let built = build_tree(&entries).unwrap();
        let mut fetch = fetcher(built.trees);

        let blob = resolve_path(&built.root_hash, "a/b/c.txt", &mut fetch).unwrap();
        assert!(matches!(
            blob.as_ref().map(|e| e.kind),
            Some(TreeEntryKind::Blob)
        ));

        let dir = resolve_path(&built.root_hash, "a/b", &mut fetch).unwrap();
        assert!(matches!(
            dir.as_ref().map(|e| e.kind),
            Some(TreeEntryKind::Tree)
        ));

        let missing = resolve_path(&built.root_hash, "a/zzz.txt", &mut fetch).unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn resolve_path_empty_tree_returns_missing_without_fetch() {
        let mut fetched = false;
        let mut fetch = |_h: &Hash| {
            fetched = true;
            Err(crate::error::OakError::Database(
                "empty tree should not be fetched".to_string(),
            ))
        };

        let missing = resolve_path(&Tree::empty_hash(), "anything.txt", &mut fetch).unwrap();
        assert!(missing.is_none());
        assert!(!fetched);
    }

    #[test]
    fn subtree_at_path_returns_root_for_empty() {
        let entries = vec![entry("x.txt", "x")];
        let built = build_tree(&entries).unwrap();
        let mut fetch = fetcher(built.trees);
        let sub = subtree_at_path(&built.root_hash, "", &mut fetch).unwrap();
        assert_eq!(sub.as_ref(), Some(&built.root_hash));
    }

    #[test]
    fn diff_trees_matches_manifest_diff() {
        let a_entries = vec![entry("a.txt", "a"), entry("b.txt", "b")];
        let b_entries = vec![entry("a.txt", "a-modified"), entry("c.txt", "c")];

        let a_built = build_tree(&a_entries).unwrap();
        let b_built = build_tree(&b_entries).unwrap();

        let mut all = Vec::new();
        all.extend(a_built.trees.clone());
        all.extend(b_built.trees.clone());
        let mut fetch = fetcher(all);

        let tree_changes = diff_trees(
            Some(&a_built.root_hash),
            Some(&b_built.root_hash),
            &mut fetch,
            &RenameConfig::default(),
        )
        .unwrap();

        let manifest_changes = Manifest::new(a_entries)
            .diff_with_renames(&Manifest::new(b_entries), &RenameConfig::default());

        assert_eq!(tree_changes.len(), manifest_changes.len());
    }

    fn change_keys(changes: &[FileChange]) -> Vec<String> {
        changes.iter().map(|c| format!("{c:?}")).collect()
    }

    #[test]
    fn diff_trees_matches_flat_diff_on_random_trees() {
        use super::test_support::{mutate, random_entries, Rng, Store};
        for seed in 0..2000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let files = 1 + rng.below(12);
            let base = random_entries(&mut rng, files);
            let edits = rng.below(5);
            let other = mutate(&mut rng, &base, edits);
            let mut store = Store::default();
            let a = store.add_entries(&base);
            let b = store.add_entries(&other);
            let mut fetch = |h: &Hash| store.fetch(h);

            let walked =
                diff_trees(Some(&a), Some(&b), &mut fetch, &RenameConfig::default()).unwrap();
            let a_flat = flatten_tree(&a, &mut fetch).unwrap();
            let b_flat = flatten_tree(&b, &mut fetch).unwrap();
            let flat = Manifest {
                hash: a.clone(),
                entries: a_flat,
            }
            .diff_entries_with_renames(&b_flat);
            assert_eq!(change_keys(&walked), change_keys(&flat), "seed {seed}");

            let from_nothing = diff_trees(None, Some(&b), &mut fetch, &RenameConfig::default());
            assert_eq!(from_nothing.unwrap().len(), b_flat.len(), "seed {seed}");
        }
    }

    #[test]
    fn edit_tree_matches_flat_rebuild_on_random_trees() {
        use super::test_support::{mutate, random_entries, Rng, Store};
        let (mut built, mut rejected) = (0, 0);
        for seed in 0..2000u64 {
            let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) ^ 0xed17);
            let files = 1 + rng.below(12);
            let base = random_entries(&mut rng, files);
            let mut store = Store::default();
            let root = store.add_entries(&base);
            // Upserts from a random mutation (some clash with what stays),
            // removals from base paths plus a few that hold no file.
            let edits = rng.below(5);
            let upserts: Vec<ManifestEntry> = mutate(&mut rng, &base, edits)
                .into_iter()
                .filter(|_| rng.below(3) == 0)
                .collect();
            let mut removals: Vec<String> = base
                .iter()
                .filter(|_| rng.below(4) == 0)
                .map(|e| e.path.clone())
                .collect();
            if rng.below(2) == 0 {
                removals.push(["a", "b/c", "d/a/b"][rng.below(3) as usize].to_string());
            }

            let mut flat: Vec<ManifestEntry> = base
                .iter()
                .filter(|e| !removals.contains(&e.path))
                .cloned()
                .collect();
            flat.retain(|e| !upserts.iter().any(|u| u.path == e.path));
            flat.extend(upserts.iter().cloned());
            let expected = build_tree(&flat);
            let edited = {
                let mut fetch = |h: &Hash| store.fetch(h);
                edit_tree(&root, &upserts, &removals, &mut fetch)
            };
            match (expected, edited) {
                (Ok(expected), Ok(edited)) => {
                    assert_eq!(edited.root_hash, expected.root_hash, "seed {seed}");
                    store.add_trees(edited.trees);
                    let mut fetch = |h: &Hash| store.fetch(h);
                    let walked = flatten_tree(&edited.root_hash, &mut fetch).unwrap();
                    assert_eq!(walked.len(), flat.len(), "seed {seed}");
                    built += 1;
                }
                (Err(_), Err(OakError::InvalidPath(_))) => rejected += 1,
                (expected, edited) => panic!(
                    "seed {seed}: flat build {:?} vs edit {:?}",
                    expected.map(|b| b.root_hash),
                    edited.map(|b| b.root_hash)
                ),
            }
        }
        assert!(built > 1000, "{built} built");
        assert!(rejected > 0, "no file/directory clash cases generated");
    }

    #[test]
    fn edit_tree_rebuilds_only_the_edited_directories() {
        let mut entries = Vec::new();
        for d in 0..8 {
            for f in 0..8 {
                entries.push(entry(&format!("d{d}/f{f}.txt"), &format!("{d}{f}")));
            }
        }
        let base = build_tree(&entries).unwrap();
        let mut inner = fetcher(base.trees);
        let mut fetches = 0;
        let mut fetch = |h: &Hash| {
            fetches += 1;
            inner(h)
        };
        let edited = edit_tree(
            &base.root_hash,
            &[entry("d3/f1.txt", "edited"), entry("new/file.txt", "new")],
            &["d5/f0.txt".to_string(), "d9/missing.txt".to_string()],
            &mut fetch,
        )
        .unwrap();
        // The root plus d3 and d5; `new/` and `d9/` don't exist yet.
        assert_eq!(fetches, 3);
        // New root, d3, d5 and new/.
        assert_eq!(edited.trees.len(), 4);
        entries[25].blob_hash = hash_string("edited");
        entries.remove(40);
        entries.push(entry("new/file.txt", "new"));
        assert_eq!(edited.root_hash, build_tree(&entries).unwrap().root_hash);

        let mut no_fetch = |h: &Hash| -> Result<Tree> { panic!("unexpected fetch of {h}") };
        let unchanged = edit_tree(&edited.root_hash, &[], &[], &mut no_fetch).unwrap();
        assert_eq!(unchanged.root_hash, edited.root_hash);
        assert!(unchanged.trees.is_empty());
    }

    #[test]
    fn diff_trees_fetches_only_the_changed_path() {
        // 8 top-level dirs × 8 subdirs × 8 files; change one file.
        let mut entries = Vec::new();
        for d in 0..8 {
            for s in 0..8 {
                for f in 0..8 {
                    entries.push(entry(&format!("d{d}/s{s}/f{f}.txt"), &format!("{d}{s}{f}")));
                }
            }
        }
        let a = build_tree(&entries).unwrap();
        entries[200].blob_hash = hash_string("changed");
        let changed_path = entries[200].path.clone();
        let b = build_tree(&entries).unwrap();
        let mut all = a.trees;
        all.extend(b.trees);
        let mut inner = fetcher(all);
        let mut fetches = 0;
        let mut fetch = |h: &Hash| {
            fetches += 1;
            inner(h)
        };
        let changes = diff_trees(
            Some(&a.root_hash),
            Some(&b.root_hash),
            &mut fetch,
            &RenameConfig::default(),
        )
        .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, changed_path);
        assert_eq!(changes[0].change_type, crate::ChangeType::Modified);
        // root, d*, s* on each side.
        assert_eq!(fetches, 6);
    }

    #[test]
    fn child_paths_are_allocated_exactly() {
        let entries = vec![entry("some/long/directory/name/file.txt", "x")];
        let built = build_tree(&entries).unwrap();
        let mut fetch = fetcher(built.trees);
        let flat = flatten_tree(&built.root_hash, &mut fetch).unwrap();
        assert_eq!(flat[0].path.capacity(), flat[0].path.len());
    }

    #[test]
    fn empty_root_returns_empty_flatten() {
        let mut fetch = |_: &Hash| -> Result<Tree> { Ok(Tree::empty()) };
        let flat = flatten_tree(&Tree::empty_hash(), &mut fetch).unwrap();
        assert!(flat.is_empty());
    }

    #[test]
    fn build_tree_rejects_empty_paths_without_silently_dropping_entries() {
        let entries = vec![
            ManifestEntry {
                path: "".to_string(),
                blob_hash: hash_string("nothing"),
                mode: FileMode::Regular,
            },
            entry("real.txt", "real"),
        ];

        let err = build_tree(&entries).unwrap_err();

        assert!(
            err.to_string().contains("path is empty"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn normalize_path_idempotent() {
        let s = "a/b/c";
        assert_eq!(normalize_path(s), s);
        assert_eq!(normalize_path("/a//b/"), "a/b");
        assert_eq!(normalize_path("a\\b\\c"), "a/b/c");
    }

    fn blob_named(name: &str) -> TreeEntry {
        TreeEntry {
            name: name.to_string(),
            kind: TreeEntryKind::Blob,
            hash: hash_string("content"),
            mode: FileMode::Regular,
            size: None,
        }
    }

    #[test]
    fn entry_sizes_round_trip_and_stay_out_of_the_hash() {
        let mut big = blob_named("b.bin");
        big.size = Some(u64::MAX);
        let mut small = blob_named("a.txt");
        small.size = Some(0);
        let mut dir = blob_named("dir");
        dir.kind = TreeEntryKind::Tree;
        let tree = Tree::new(vec![big, dir, small]).unwrap();
        let bare: Vec<TreeEntry> = tree
            .entries
            .iter()
            .cloned()
            .map(|mut entry| {
                entry.size = None;
                entry
            })
            .collect();
        assert_eq!(Tree::new(bare.clone()).unwrap().hash, tree.hash);

        let encoded = tree.encode_entry_sizes().unwrap();
        let mut decoded = Tree::new(bare).unwrap();
        assert!(decoded.entries.iter().all(|entry| entry.size.is_none()));
        decoded.apply_entry_sizes(&encoded).unwrap();
        let sizes: Vec<Option<u64>> = decoded.entries.iter().map(|entry| entry.size).collect();
        assert_eq!(sizes, vec![Some(0), Some(u64::MAX), None]);
    }

    #[test]
    fn entry_sizes_need_every_file_and_exactly_one_value_each() {
        let mut sized = blob_named("a");
        sized.size = Some(5);
        let unsized_entry = blob_named("b");
        let partial = Tree::new(vec![sized.clone(), unsized_entry]).unwrap();
        assert_eq!(partial.encode_entry_sizes(), None);
        assert_eq!(Tree::empty().encode_entry_sizes(), None);

        let mut tree = Tree::new(vec![blob_named("a"), blob_named("b")]).unwrap();
        // The largest size, and one bit more.
        let most = [&[0xff_u8; 9][..], &[0x01][..]].concat();
        let too_large = [&[5_u8][..], &[0xff; 9][..], &[0x02][..]].concat();
        // One value for two files, three for two, a truncated value, a
        // non-minimal value, a value that doesn't fit.
        for bad in [
            &[5_u8][..],
            &[5, 6, 7][..],
            &[5, 0x80][..],
            &[5, 0x80, 0x00][..],
            &too_large,
        ] {
            assert!(tree.apply_entry_sizes(bad).is_err(), "{bad:?}");
            assert!(tree.entries.iter().all(|entry| entry.size.is_none()));
        }
        tree.apply_entry_sizes(&[5, 0x80, 0x01]).unwrap();
        assert_eq!(tree.entries[1].size, Some(128));
        tree.apply_entry_sizes(&[&[5][..], &most].concat()).unwrap();
        assert_eq!(tree.entries[1].size, Some(u64::MAX));
    }

    #[test]
    fn tree_new_rejects_forbidden_names() {
        for name in [
            "a\nb.txt",
            "a\tb.txt",
            "a\0b.txt",
            "a\u{1b}b.txt",
            "a\u{7f}b.txt",
            "a/b.txt",
            "",
            ".",
            "..",
        ] {
            let err = Tree::new(vec![blob_named(name)]).unwrap_err();
            assert!(
                matches!(err, OakError::InvalidPath(_)),
                "{name:?} should be InvalidPath, got {err:?}"
            );
        }
        // A name that merely *contains* dots is fine.
        assert!(Tree::new(vec![blob_named("..gitignore-ish")]).is_ok());
        assert!(Tree::new(vec![blob_named("a.b")]).is_ok());
    }

    #[test]
    fn tree_new_rejects_duplicate_names() {
        let mut first = blob_named("same.txt");
        first.hash = hash_string("first");
        let mut second = blob_named("same.txt");
        second.hash = hash_string("second");

        let err = Tree::new(vec![first, second]).unwrap_err();
        assert!(
            err.to_string().contains("duplicate tree entry name"),
            "expected duplicate entry error, got {err}"
        );
    }

    #[test]
    fn build_tree_rejects_forbidden_components() {
        for path in [
            "",
            "/",
            "///",
            "dir/a\nb.txt",
            "a\tb/file.txt",
            "a\0b",
            "a\u{1b}b",
            "a\u{7f}b",
            "../escape.txt",
            "dir/../escape.txt",
            "dir/..",
            "./self.txt",
            "a/./b.txt",
        ] {
            let err = build_tree(&[entry(path, "x")]).unwrap_err();
            assert!(
                matches!(err, OakError::InvalidPath(_)),
                "{path:?} should be InvalidPath, got {err:?}"
            );
        }
        // Normalization quirks that were always accepted stay accepted.
        assert!(build_tree(&[entry("/leading/slash.txt", "x")]).is_ok());
        assert!(build_tree(&[entry("double//slash.txt", "x")]).is_ok());
    }

    #[test]
    fn validate_tree_path_accepts_and_rejects_the_same_paths_plain_or_not() {
        for good in [
            "a", "a/b.txt", "a b/~c", "...", "a/.b", "\u{e9}/x", "/a", "a//b", "a\\b",
        ] {
            assert!(validate_tree_path(good).is_ok(), "{good:?}");
        }
        for bad in [
            "", "/", "//", ".", "..", "a/..", "../a", "a/./b", "a\\..\\b", "a\tb", "a/\n", "a\0",
            "a\u{7f}", "a\u{85}",
        ] {
            assert!(validate_tree_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn validate_tree_path_messages_name_the_file() {
        let err = validate_tree_path("a\nb.txt").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("a\\nb.txt"), "got: {msg}");
        assert!(msg.contains("newline"), "got: {msg}");
    }

    #[test]
    fn from_canonical_bytes_rejects_malicious_names() {
        let h = hash_string("x");
        let hex = h.as_str();
        // Forbidden parsed names: '/', '.', '..', empty, NUL.
        for name in ["a/b", ".", "..", "", "a\0b"] {
            let line = format!("blob\t{name}\t{hex}\tregular");
            assert!(
                Tree::from_canonical_bytes(hash_string("k"), line.as_bytes()).is_err(),
                "name {name:?} should be rejected"
            );
        }
    }

    /// Lines are told apart whichever length their hashes have, and a break in
    /// the wrong place is never read over.
    #[test]
    fn from_canonical_bytes_splits_lines() {
        let (short, long) = ("a".repeat(40), "b".repeat(64));
        let lines = [
            format!("blob\ta\t{short}\tregular"),
            format!("blob\tb c\t{long}\texecutable"),
            format!("tree\tc\u{e9}\t{short}\ttree"),
            format!("blob\tz\t{long}\tsymlink"),
        ];
        let parse = |text: &str| Tree::from_canonical_bytes(hash_string("k"), text.as_bytes());
        let tree = parse(&lines.join("\n")).unwrap();
        let names: Vec<&str> = tree.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a", "b c", "c\u{e9}", "z"]);
        assert_eq!(
            String::from_utf8(tree.canonical_bytes()).unwrap(),
            lines.join("\n")
        );

        for at in 0..lines[0].len() + 1 {
            let mut broken = lines.join("\n");
            broken.insert(at, '\n');
            assert!(parse(&broken).is_err(), "a break at {at}");
        }
        for text in [
            format!("{}\n", lines[0]),
            format!("\n{}", lines[0]),
            format!("{}\n\n{}", lines[0], lines[1]),
            format!("blob\ta\n{}", lines[0]),
            format!("blob\ta\t{}\n{}", &short[..10], lines[1]),
        ] {
            assert!(parse(&text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn from_canonical_bytes_rejects_bad_hashes_and_modes() {
        let h = hash_string("x");
        let hex = h.as_str();
        let cases = [
            // hash position isn't hex / wrong length / uppercase
            "blob\tf.txt\tnot-a-hash\tregular".to_string(),
            format!("blob\tf.txt\t{}\tregular", "A".repeat(64)),
            format!("blob\tf.txt\t{}\tregular", "a".repeat(63)),
            // unknown or kind-mismatched mode
            format!("blob\tf.txt\t{hex}\ttree"),
            format!("tree\td\t{hex}\tregular"),
            format!("blob\tf.txt\t{hex}\tweird"),
            // trailing injected field hides in the final splitn segment
            format!("blob\tf.txt\t{hex}\tregular\textra"),
            // missing mode field entirely
            format!("blob\tf.txt\t{hex}"),
            // unknown kind
            format!("link\tf.txt\t{hex}\tregular"),
        ];
        for bytes in &cases {
            assert!(
                Tree::from_canonical_bytes(hash_string("k"), bytes.as_bytes()).is_err(),
                "should reject {bytes:?}"
            );
        }
        // The exact lines serialize_entries produces still parse.
        for good in [
            format!("blob\tf.txt\t{hex}\tregular"),
            format!("blob\tf.txt\t{hex}\texecutable"),
            format!("blob\tf.txt\t{hex}\tsymlink"),
            format!("tree\td\t{hex}\ttree"),
        ] {
            assert!(
                Tree::from_canonical_bytes(hash_string("k"), good.as_bytes()).is_ok(),
                "should accept {good:?}"
            );
        }
    }

    #[test]
    fn windows_names_that_reach_another_place_are_refused() {
        for bad in [
            "a\\b",
            "c:",
            "file.txt:stream",
            "dot.",
            "space ",
            "what?",
            "a|b",
            "bell\u{7}",
            "NUL",
            "nul.txt",
            "Aux.c",
            "con .log",
            "com1",
            "LPT9.tar.gz",
            "com\u{b2}",
            "conin$",
            "OAK~1",
            "oak~12",
            "git~1",
            "OAKROO~1",
        ] {
            assert!(windows_name_problem(bad).is_some(), "should refuse {bad:?}");
        }
        for good in [
            "null",
            "console.rs",
            "com",
            "com10",
            "common",
            "auxiliary",
            "lpt",
            "oak~",
            "oak~x",
            "oak",
            ".gitignore",
            "caf\u{e9}.txt",
            "a b.c",
        ] {
            assert_eq!(windows_name_problem(good), None, "should accept {good:?}");
        }
    }

    /// Every folder of a path counts, not only the file, and the same names are
    /// fine on a system where they mean themselves.
    #[test]
    fn a_windows_checkout_refuses_names_anywhere_in_a_path() {
        for bad in [
            "C:/Windows/x",
            "C:x",
            "src/aux/mod.rs",
            "src/aux.c",
            "nul/a",
            "docs /a",
            "docs./a",
            "a/b\\..\\..\\c",
            "\\\\server\\share/x",
            "OAK~1/hooks/pre-commit.cmd",
            "vendor/GIT~1/config",
            "a/com\u{b9}.txt",
            "a/CONOUT$",
            ".oak/workflows/nul.yml",
        ] {
            assert!(
                worktree_path_problem_on(bad, true).is_some(),
                "Windows should refuse {bad:?}"
            );
            assert_eq!(worktree_path_problem_on(bad, false), None, "{bad:?}");
        }
        // What is refused everywhere, Windows refuses too.
        for bad in [
            "../x",
            "/etc/x",
            "//server/share/x",
            ".oak/hooks/pre-commit",
            "x/.GIT/config",
        ] {
            for windows in [true, false] {
                assert!(worktree_path_problem_on(bad, windows).is_some(), "{bad:?}");
            }
        }
        for good in ["src/main.rs", ".oak/attributes", "a b/auxiliary/con-text"] {
            assert_eq!(worktree_path_problem_on(good, true), None, "{good:?}");
        }
    }

    #[test]
    fn worktree_path_allows_tracked_oak_files_only() {
        for good in [
            "src/main.rs",
            ".oak/attributes",
            ".oak/PERMISSIONS",
            ".oak/workflows/ci.yml",
            ".oakignore",
            "docs/.oak-notes",
            ".github/workflows/ci.yml",
            ".oakroots",
            "docs/oakroot",
        ] {
            assert!(
                worktree_path_problem(good).is_none(),
                "should accept {good:?}"
            );
        }
        for bad in [
            ".oak/hooks/pre-commit",
            ".oak/oak.db",
            ".oak/workflows",
            ".OAK/hooks/pre-commit",
            ".Oak/attributes",
            ".oak./hooks/pre-commit",
            "sub/.oak/oak.db",
            "apps/web/.oak/workflows/ci.yml",
            ".oak/workflows/.oak/x",
            ".oak/workflows/.oak/workflows/x",
            "sub/.oak/workflows",
            "sub/.oak/workflows/nested/x.yml",
            "sub/.oak/hooks/x",
            "a/.oak/workflows/.oak/workflows/x",
            ".git/config",
            ".GIT/config",
            "vendor/.git/hooks/post-checkout",
            "a/../b",
            ".oakroot",
            ".OakRoot",
            ".oakroot.",
            ".oakroot ",
            "roots/stable/.oakroot",
            ".oakroot/x",
            ".oa\u{212a}/hooks/pre-commit",
            ".OA\u{212a}/attributes",
            ".oa\u{212a}root",
            "sub/.oa\u{212a}/oak.db",
            ".o\u{200c}ak/hooks/pre-commit",
            ".g\u{200d}it/config",
        ] {
            assert!(
                worktree_path_problem(bad).is_some(),
                "should reject {bad:?}"
            );
        }
    }
}
