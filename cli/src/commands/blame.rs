//! `oak blame FILE`: which commit each line comes from. Reads only what is
//! stored locally.
use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;

use oak_core::blame::{blame_file, file_at, line_count, Blame};
use oak_core::{Commit, FileMode, Hash, OakError, Repository, Result, SqliteRepository};
use serde::Serialize;

use crate::output::{self, shell_quote};

pub const SCHEMA_VERSION: u32 = 1;
/// Most lines one JSON document carries; a larger file is paged with `-L`.
const MAX_JSON_LINES: usize = 2000;
/// Most text bytes one JSON document carries. A single line over this is cut.
const MAX_JSON_TEXT_BYTES: usize = 512 * 1024;
const NOT_COMMITTED: &str = "Not committed";
/// Hash digits shown, as in `oak log`.
const SHORT: usize = 8;

/// A `-L` value: 1-based and inclusive, either end optional.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    start: Option<usize>,
    end: LineEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Last,
    Line(usize),
    Count(usize),
}

impl std::str::FromStr for LineRange {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, String> {
        let number = |text: &str| match text.parse::<usize>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(format!(
                "'{value}': use START,END (or START, or ,END or START,+COUNT), counting from 1"
            )),
        };
        let (start, end) = value.split_once(',').unwrap_or((value, ""));
        let parsed = LineRange {
            start: match start {
                "" if !end.is_empty() && !end.starts_with('+') => None,
                start => Some(number(start)?),
            },
            end: match end.strip_prefix('+') {
                Some(count) => LineEnd::Count(number(count)?),
                None if end.is_empty() => LineEnd::Last,
                None => LineEnd::Line(number(end)?),
            },
        };
        match (parsed.start, parsed.end) {
            (Some(start), LineEnd::Line(end)) if end < start => {
                Err(format!("'{value}': the end is before the start"))
            }
            _ => Ok(parsed),
        }
    }
}

impl LineRange {
    /// 0-based, within a file of `total` lines.
    fn within(&self, total: usize, path: &str) -> Result<Range<usize>> {
        let start = self.start.unwrap_or(1);
        if start > total {
            return Err(OakError::InvalidArgument(format!(
                "-L starts at line {start}, but '{path}' has {total} line(s)"
            )));
        }
        let end = match self.end {
            LineEnd::Last => total,
            LineEnd::Line(end) => end.min(total),
            LineEnd::Count(count) => start.saturating_add(count - 1).min(total),
        };
        Ok(start - 1..end)
    }
}

pub struct Request<'a> {
    pub path: &'a str,
    pub rev: Option<&'a str>,
    pub lines: Option<LineRange>,
    pub json: bool,
}

pub fn run(cwd: &Path, request: &Request) -> Result<()> {
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = open(&ctx)?;
    let repo = repo.as_ref();
    let path = crate::pathutil::repo_relative_str(cwd, &ctx.work_tree, request.path)?;
    if path.is_empty() {
        return Err(not_a_file(request.path));
    }

    let head = match request.rev {
        None | Some("HEAD") => super::hash::head(repo)?.ok_or(OakError::NoCommits)?,
        Some(rev) => resolve_rev(repo, rev)?,
    };
    let head = repo
        .get_commit_header(&head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    // The walk is over stored trees, which spell an encrypted path their way.
    let stored_path = repo.encode_path(&path)?;
    let committed = file_at(repo, &head, &stored_path)?;
    if committed
        .as_ref()
        .is_some_and(|(_, mode)| *mode == FileMode::Symlink)
    {
        return Err(not_a_file(&path));
    }
    // A file that is not on disk (deleted, or outside a partial checkout) is
    // shown as committed.
    let working = match request.rev {
        Some(_) => None,
        None => read_working(&ctx.work_tree, &path)?,
    };
    let committed = match committed {
        Some((blob, _)) => Some(super::diff::read_blob_bytes(repo, &blob)?),
        None => None,
    };
    let modified = working.is_some() && working != committed;
    let Some(text) = working.as_ref().or(committed.as_ref()) else {
        return Err(OakError::InvalidArgument(format!(
            "'{path}' is not a file in commit {}",
            head.hash.short()
        )));
    };
    if oak_core::is_binary(text) {
        return Err(OakError::InvalidArgument(format!(
            "'{path}' is a binary file; blame works on text files"
        )));
    }

    let total = line_count(text);
    let mut range = match request.lines {
        Some(lines) => lines.within(total, &path)?,
        None => 0..total,
    };
    let wanted_end = range.end;
    let lines: Vec<&[u8]> = text
        .split_inclusive(|b| *b == b'\n')
        .skip(range.start)
        .take(range.len())
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
        .collect();
    if request.json {
        let mut bytes = 0;
        let fits = lines
            .iter()
            .take(MAX_JSON_LINES)
            .take_while(|line| {
                bytes += line.len();
                bytes <= MAX_JSON_TEXT_BYTES
            })
            .count();
        range.end = range.start + fits.max(1).min(lines.len());
    }

    let mut blame = blame_file(
        repo,
        &head,
        &stored_path,
        working.as_deref().filter(|_| modified),
        range.clone(),
    )?
    .expect("the file is in HEAD or the working tree");
    for hunk in &mut blame.hunks {
        hunk.source_path = repo.decode_path(&hunk.source_path)?;
    }
    for commit in blame.commits.values_mut() {
        commit.message = crate::crypt_state::readable(repo, commit.message.take());
    }
    let view = View {
        path: &path,
        arg: request.path,
        rev: request.rev,
        head: &head,
        modified,
        total,
        range,
        wanted_end,
        lines: &lines,
        blame: &blame,
    };
    if request.json {
        return view.print_json();
    }
    view.print_text();
    if blame.hunks.iter().any(|hunk| hunk.boundary) {
        output::warning(
            "lines marked ^ are from that commit or an older one that isn't stored here; \
             a clone without `--shallow` has the rest",
        );
    }
    Ok(())
}

/// One read transaction for the whole walk, which spares every small lookup a
/// lock of its own. A database that can't be read that way (one an older
/// version wrote, say) is opened normally.
fn open(ctx: &crate::resolve::RepoContext) -> Result<Box<dyn Repository>> {
    match SqliteRepository::open_history(&ctx.db_path()?) {
        Ok(repo) => Ok(Box::new(repo)),
        Err(_) => ctx.open(),
    }
}

fn not_a_file(path: &str) -> OakError {
    OakError::InvalidArgument(format!("'{path}' is not a regular file"))
}

fn resolve_rev(repo: &dyn Repository, rev: &str) -> Result<Hash> {
    if repo.get_branch(rev)?.is_some() || repo.get_branch_head(rev)?.is_some() {
        return super::commit::resolve_effective_head(repo, rev)?.ok_or(OakError::NoCommits);
    }
    super::switch::resolve_commit_ref(repo, rev)
}

/// The file's bytes on disk, or `None` when it is not there.
fn read_working(work_tree: &Path, path: &str) -> Result<Option<Vec<u8>>> {
    let full = work_tree.join(path);
    let metadata = match std::fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Err(not_a_file(path));
    }
    Ok(Some(std::fs::read(full)?))
}

struct View<'a> {
    path: &'a str,
    /// The path as it was given, for commands to run from the same folder.
    arg: &'a str,
    rev: Option<&'a str>,
    head: &'a Commit,
    modified: bool,
    total: usize,
    /// Lines shown, 0-based.
    range: Range<usize>,
    /// Where the requested lines end.
    wanted_end: usize,
    /// The requested lines' text, from `range.start`.
    lines: &'a [&'a [u8]],
    blame: &'a Blame,
}

impl View<'_> {
    fn commit(&self, hash: &Hash) -> &Commit {
        &self.blame.commits[hash]
    }

    fn text(&self, line: usize) -> String {
        String::from_utf8_lossy(self.lines[line - self.range.start]).into_owned()
    }

    fn print_text(&self) {
        use output::colors::{CYAN, DIM, RESET, YELLOW};
        let author = |hash: &Option<Hash>| match hash {
            Some(hash) => super::authorship::local(self.commit(hash)).to_string(),
            None => NOT_COMMITTED.to_string(),
        };
        let hunks = &self.blame.hunks;
        let author_width = hunks
            .iter()
            .map(|hunk| author(&hunk.commit).chars().count())
            .max()
            .unwrap_or(0);
        let path_width = hunks
            .iter()
            .any(|hunk| hunk.source_path != self.path)
            .then(|| {
                hunks
                    .iter()
                    .map(|hunk| hunk.source_path.chars().count())
                    .max()
                    .unwrap_or(0)
            });
        let number_width = self.range.end.to_string().len();
        let any_boundary = hunks.iter().any(|hunk| hunk.boundary);
        let mut out = String::new();
        for hunk in hunks {
            let (hash, date) = match &hunk.commit {
                Some(hash) => (
                    hash.as_str()[..SHORT].to_string(),
                    self.commit(hash)
                        .timestamp
                        .format("%Y-%m-%d %H:%M")
                        .to_string(),
                ),
                None => ("0".repeat(SHORT), "-".repeat(16)),
            };
            let mark = match (any_boundary, hunk.boundary) {
                (_, true) => "^",
                (true, false) => " ",
                (false, false) => "",
            };
            let color = if hunk.commit.is_some() { YELLOW } else { CYAN };
            let mut head = format!("{color}{mark}{hash}{RESET} ");
            if let Some(width) = path_width {
                let _ = write!(head, "{DIM}{:width$}{RESET} ", hunk.source_path);
            }
            // Commits that aren't on `main` yet name nobody.
            let _ = match author_width {
                0 => write!(head, "{DIM}({date}{RESET}"),
                _ => write!(
                    head,
                    "{DIM}({:author_width$} {date}{RESET}",
                    author(&hunk.commit)
                ),
            };
            for line in hunk.start..hunk.start + hunk.len {
                let _ = write!(out, "{head} {DIM}{:number_width$}){RESET}", line + 1);
                let text = String::from_utf8_lossy(self.lines[line - self.range.start]);
                if !text.is_empty() {
                    out.push(' ');
                    out.push_str(&text);
                }
                out.push('\n');
            }
        }
        output::print_raw(&out);
    }

    fn print_json(&self) -> Result<()> {
        #[derive(Serialize)]
        struct CommitJson<'a> {
            hash: &'a str,
            author: &'a str,
            timestamp: String,
            branch: &'a str,
            /// First line of a merged branch's description.
            #[serde(skip_serializing_if = "Option::is_none")]
            summary: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct HunkJson<'a> {
            start_line: usize,
            line_count: usize,
            /// `null` for lines that are not committed.
            commit: Option<&'a str>,
            boundary: bool,
            source_path: &'a str,
            source_line: usize,
            lines: Vec<String>,
        }
        #[derive(Serialize)]
        struct BlameJson<'a> {
            schema_version: u32,
            kind: &'static str,
            path: &'a str,
            /// The path is encrypted: the server holds only its ciphertext.
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            encrypted: bool,
            commit: &'a str,
            /// The lines are the working tree's, with uncommitted edits.
            working_tree_modified: bool,
            total_lines: usize,
            /// 1-based and inclusive; both 0 for an empty file.
            start_line: usize,
            end_line: usize,
            /// More of the requested lines follow `end_line`.
            truncated: bool,
            /// A line's text was cut to fit.
            text_truncated: bool,
            /// Some lines stop at a commit whose parent is not stored here.
            history_incomplete: bool,
            commits: Vec<CommitJson<'a>>,
            hunks: Vec<HunkJson<'a>>,
            recommended_next_commands: Vec<String>,
        }
        let truncated = self.range.end < self.wanted_end;
        let mut text_truncated = false;
        let hunks = self
            .blame
            .hunks
            .iter()
            .map(|hunk| HunkJson {
                start_line: hunk.start + 1,
                line_count: hunk.len,
                commit: hunk.commit.as_ref().map(Hash::as_str),
                boundary: hunk.boundary,
                source_path: &hunk.source_path,
                source_line: hunk.source_start + 1,
                lines: (hunk.start..hunk.start + hunk.len)
                    .map(|line| {
                        let mut text = self.text(line);
                        if text.len() > MAX_JSON_TEXT_BYTES {
                            text_truncated = true;
                            text.truncate(text.floor_char_boundary(MAX_JSON_TEXT_BYTES));
                        }
                        text
                    })
                    .collect(),
            })
            .collect();
        let mut commits: Vec<&Commit> = self.blame.commits.values().collect();
        commits.sort_by(|a, b| (b.timestamp, &a.hash.0).cmp(&(a.timestamp, &b.hash.0)));
        let mut next = Vec::new();
        let file = if self.arg.starts_with('-') {
            shell_quote(&format!("./{}", self.arg))
        } else {
            shell_quote(self.arg)
        };
        if truncated {
            let rev = self
                .rev
                .map(|rev| format!(" --rev {}", shell_quote(rev)))
                .unwrap_or_default();
            next.push(format!(
                "oak blame {file}{rev} -L {},{} --json",
                self.range.end + 1,
                self.wanted_end
            ));
        }
        if self.modified {
            next.push(format!("oak diff --json -- {file}"));
        }
        next.push(format!("oak log --json {file}"));
        output::print_json(&BlameJson {
            schema_version: SCHEMA_VERSION,
            kind: "blame",
            path: self.path,
            encrypted: crate::crypt_state::is_encrypted(self.path),
            commit: self.head.hash.as_str(),
            working_tree_modified: self.modified,
            total_lines: self.total,
            start_line: if self.range.is_empty() {
                0
            } else {
                self.range.start + 1
            },
            end_line: self.range.end,
            truncated,
            text_truncated,
            history_incomplete: self.blame.hunks.iter().any(|hunk| hunk.boundary),
            commits: commits
                .into_iter()
                .map(|commit| CommitJson {
                    hash: commit.hash.as_str(),
                    author: super::authorship::local(commit),
                    timestamp: commit.timestamp.to_rfc3339(),
                    branch: &commit.branch_name,
                    summary: commit
                        .message
                        .as_deref()
                        .and_then(|message| message.lines().find(|line| !line.trim().is_empty())),
                })
                .collect(),
            hunks,
            recommended_next_commands: next,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(value: &str) -> Range<usize> {
        value.parse::<LineRange>().unwrap().within(10, "f").unwrap()
    }

    #[test]
    fn line_ranges_are_one_based_and_clamped() {
        assert_eq!(range("2,4"), 1..4);
        assert_eq!(range("3,+2"), 2..4);
        assert_eq!(range("9"), 8..10);
        assert_eq!(range("9,"), 8..10);
        assert_eq!(range(",3"), 0..3);
        assert_eq!(range("8,99"), 7..10);
        assert_eq!(range("9,+99"), 8..10);
    }

    #[test]
    fn bad_line_ranges_are_refused() {
        for value in ["", ",", "0,3", "4,2", "a,b", "1,+0", ",+3", "-1,3", "1,2,3"] {
            assert!(value.parse::<LineRange>().is_err(), "{value}");
        }
        let past = "11".parse::<LineRange>().unwrap();
        assert!(past.within(10, "f").is_err());
    }
}
