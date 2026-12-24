//! `oak why FILE:LINE`: the descriptions of the tasks that wrote and changed a
//! line. Reads local history, and downloads older versions of the file that
//! aren't stored here.
use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;

use oak_core::blame::{file_at, line_count, line_history, LineChange, LineVisitor};
use oak_core::{Commit, FileMode, Hash, OakError, Repository, Result, SqliteRepository};
use serde::Serialize;
use tokio::runtime::Runtime;

use super::hydrate::{self, FetchSource};
use crate::output::{self, shell_quote};

pub const SCHEMA_VERSION: u32 = 1;
/// Most lines one question can be about.
const MAX_LINES: usize = 100;
/// Most text shown of one line, and of one description.
const MAX_LINE_BYTES: usize = 2000;
const MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
/// Lines shown under each task without `--json`.
const SHOWN_LINES: usize = 5;

/// `FILE:LINE` or `FILE:START-END`, 1-based and inclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    path: String,
    start: usize,
    end: usize,
}

impl std::str::FromStr for Target {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, String> {
        let usage = || {
            format!(
                "'{value}': name a line, as in src/auth.rs:40, or lines, as in src/auth.rs:40-45"
            )
        };
        let (path, lines) = value.rsplit_once(':').ok_or_else(usage)?;
        let (start, end) = lines.split_once(['-', ',']).unwrap_or((lines, lines));
        let (Ok(start), Ok(end)) = (start.parse::<usize>(), end.parse::<usize>()) else {
            return Err(usage());
        };
        if path.is_empty() || start == 0 {
            return Err(usage());
        }
        if end < start {
            return Err(format!("'{value}': the end is before the start"));
        }
        if end - start >= MAX_LINES {
            return Err(format!("'{value}': ask about at most {MAX_LINES} lines"));
        }
        Ok(Target {
            path: path.to_string(),
            start,
            end,
        })
    }
}

/// A commit on `main`, or a branch that isn't merged.
struct Task {
    commit: Option<Commit>,
    branch: String,
    description: Option<String>,
    path: String,
    lines: Vec<(usize, String)>,
}

struct Tasks<'a> {
    repo: &'a SqliteRepository,
    rt: &'a Runtime,
    current_branch: String,
    limit: usize,
    found: Vec<Task>,
    /// There are more than `limit`.
    more: bool,
    incomplete: bool,
    source: Option<FetchSource>,
    fetch_error: Option<OakError>,
}

impl Tasks<'_> {
    fn download(&self, source: &FetchSource, blobs: &[Hash]) -> Result<()> {
        let _activity = output::activity("Downloading older versions");
        self.rt
            .block_on(hydrate::fetch_blobs(self.repo, source, blobs))
            .map(|_| ())
    }
}

impl LineVisitor for Tasks<'_> {
    fn fetch(&mut self, blobs: &[Hash]) {
        let Some(source) = &self.source else {
            self.incomplete = true;
            return;
        };
        let mut result = self.download(source, blobs);
        // One version that retention deleted fails the whole request.
        if blobs.len() > 1 && matches!(&result, Err(error) if !matches!(error, OakError::Http(_))) {
            result = self.download(source, &blobs[..1]);
        }
        if let Err(error) = result {
            if matches!(error, OakError::Http(_)) {
                self.source = None;
            }
            self.fetch_error = Some(error);
            self.incomplete = true;
        }
    }

    fn visit(&mut self, change: LineChange) -> bool {
        if change.boundary {
            self.incomplete = true;
            return true;
        }
        let branch = match &change.commit {
            Some(commit) => commit.branch_name.clone(),
            None => self.current_branch.clone(),
        };
        let message = change.commit.as_ref().and_then(|c| c.message.clone());
        // A branch's own commits carry no message: together they are one task.
        let whole_branch = message.is_none() && branch != oak_core::DEFAULT_BRANCH;
        let same = |task: &Task| match (&task.commit, &change.commit) {
            (Some(a), Some(b)) if a.hash == b.hash => true,
            (Some(a), _) if a.message.is_some() => false,
            _ => whole_branch && task.branch == branch,
        };
        if self.found.iter().any(same) {
            return true;
        }
        if self.found.len() == self.limit {
            self.more = true;
            return false;
        }
        let description = match whole_branch {
            true => self
                .repo
                .get_branch(&branch)
                .ok()
                .flatten()
                .and_then(|branch| branch.description),
            false => message,
        };
        self.found.push(Task {
            commit: change.commit,
            branch,
            description: crate::crypt_state::readable(self.repo, description)
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            path: self.repo.decode_path(&change.path).unwrap_or(change.path),
            lines: change.lines,
        });
        true
    }
}

pub fn run(cwd: &Path, rt: &Runtime, target: &Target, limit: usize, json: bool) -> Result<()> {
    let ctx = crate::resolve::resolve(cwd)?;
    // Not `open_history`: that reads one snapshot, which wouldn't show what
    // is downloaded on the way.
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let path = crate::pathutil::repo_relative_str(cwd, &ctx.work_tree, &target.path)?;
    let head = super::hash::head(&repo)?.ok_or(OakError::NoCommits)?;
    let head = repo
        .get_commit_header(&head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    let stored_path = repo.encode_path(&path)?;
    let committed = file_at(&repo, &head, &stored_path)?;
    if path.is_empty() || matches!(&committed, Some((_, FileMode::Symlink))) {
        return Err(super::blame::not_a_file(&target.path));
    }
    let working = super::blame::read_working(&ctx.work_tree, &path)?;
    let text = match (&working, &committed) {
        (Some(working), _) => working.clone(),
        (None, Some((blob, _))) => super::diff::read_blob_bytes(&repo, blob)?,
        (None, None) => {
            return Err(OakError::InvalidArgument(format!(
                "'{path}' is not a file in commit {}",
                head.hash.short()
            )))
        }
    };
    if oak_core::is_binary(&text) {
        return Err(OakError::InvalidArgument(format!(
            "'{path}' is a binary file; `oak why` works on text files"
        )));
    }
    let total = line_count(&text);
    if target.start > total {
        return Err(OakError::InvalidArgument(format!(
            "'{path}' has {total} line(s), so there is no line {}",
            target.start
        )));
    }
    let range = target.start - 1..target.end.min(total);

    let mut tasks = Tasks {
        repo: &repo,
        rt,
        current_branch: repo.get_current_branch_name()?.unwrap_or_default(),
        limit: limit.max(1),
        found: Vec::new(),
        more: false,
        incomplete: false,
        source: FetchSource::linked(&repo).unwrap_or(None),
        fetch_error: None,
    };
    line_history(
        &repo,
        &head,
        &stored_path,
        working.as_deref(),
        range.clone(),
        &mut tasks,
    )?;
    let lines: Vec<String> = text
        .split_inclusive(|b| *b == b'\n')
        .skip(range.start)
        .take(range.len())
        .map(|line| String::from_utf8_lossy(line.trim_ascii_end()).into_owned())
        .collect();
    let more_command = tasks.more.then(|| {
        let at = match target.start == target.end {
            true => target.start.to_string(),
            false => format!("{}-{}", target.start, target.end),
        };
        let file = match target.path.starts_with('-') {
            true => format!("./{}", target.path),
            false => target.path.clone(),
        };
        format!(
            "oak why {} -n {}{}",
            shell_quote(&format!("{file}:{at}")),
            limit.max(1) * 2,
            if json { " --json" } else { "" }
        )
    });
    if json {
        return print_json(&path, &head, range, &lines, &tasks, more_command);
    }
    print_text(&path, range, &lines, &tasks, more_command);
    if tasks.incomplete {
        output::warning(&match &tasks.fetch_error {
            Some(error) => format!("older changes are missing: {error}"),
            None => "older changes aren't stored here; `oak pull` downloads the history a \
                     shallow clone leaves out"
                .to_string(),
        });
    }
    Ok(())
}

fn print_text(
    path: &str,
    range: Range<usize>,
    lines: &[String],
    tasks: &Tasks,
    more: Option<String>,
) {
    use output::colors::{BOLD, CYAN, DIM, RESET, YELLOW};
    let mut out = String::new();
    let show = |out: &mut String, lines: &[(usize, &str)], indent: &str| {
        let width = lines.last().map_or(0, |(n, _)| (n + 1).to_string().len());
        for (number, text) in lines.iter().take(SHOWN_LINES) {
            let row = format!(
                "{indent}{DIM}{:width$}{RESET} {}",
                number + 1,
                cut(text, MAX_LINE_BYTES)
            );
            let _ = writeln!(out, "{}", row.trim_end());
        }
        if lines.len() > SHOWN_LINES {
            let _ = writeln!(
                out,
                "{indent}{DIM}... {} more lines{RESET}",
                lines.len() - SHOWN_LINES
            );
        }
    };
    let _ = writeln!(out, "{BOLD}{path}{RESET}");
    let now: Vec<_> = range.zip(lines.iter().map(String::as_str)).collect();
    show(&mut out, &now, "");
    for task in &tasks.found {
        out.push('\n');
        let _ = match &task.commit {
            Some(commit) => write!(
                out,
                "{YELLOW}{}{RESET} {}",
                &commit.hash.as_str()[..8],
                commit.timestamp.format("%Y-%m-%d")
            ),
            None => write!(out, "{CYAN}Not committed{RESET}"),
        };
        if task.branch != oak_core::DEFAULT_BRANCH && !task.branch.is_empty() {
            let _ = write!(out, " {DIM}({}){RESET}", task.branch);
        }
        let author = task.commit.as_ref().map_or("", super::authorship::local);
        if !author.is_empty() {
            let _ = write!(out, " {author}");
        }
        if task.path != path {
            let _ = write!(out, " {DIM}{}{RESET}", task.path);
        }
        out.push('\n');
        let then: Vec<_> = task
            .lines
            .iter()
            .map(|(n, text)| (*n, text.as_str()))
            .collect();
        show(&mut out, &then, "  ");
        out.push('\n');
        match &task.description {
            Some(text) => {
                for line in cut(text, MAX_DESCRIPTION_BYTES).lines() {
                    let _ = writeln!(out, "{}", format!("  {line}").trim_end());
                }
            }
            None => {
                let _ = writeln!(out, "  {DIM}No description{RESET}");
            }
        }
    }
    if let Some(command) = more {
        let _ = writeln!(out, "\n{DIM}Older changes: {command}{RESET}");
    }
    output::print_raw(&out);
}

fn cut(text: &str, most: usize) -> &str {
    &text[..text.floor_char_boundary(most.min(text.len()))]
}

fn print_json(
    path: &str,
    head: &Commit,
    range: Range<usize>,
    lines: &[String],
    tasks: &Tasks,
    more: Option<String>,
) -> Result<()> {
    #[derive(Serialize)]
    struct LineJson<'a> {
        line: usize,
        text: &'a str,
    }
    #[derive(Serialize)]
    struct TaskJson<'a> {
        /// `null` for changes that are not committed.
        commit: Option<&'a str>,
        timestamp: Option<String>,
        author: &'a str,
        branch: &'a str,
        description: Option<&'a str>,
        description_truncated: bool,
        path: &'a str,
        /// The lines this task wrote or changed, as it left them.
        lines: Vec<LineJson<'a>>,
    }
    #[derive(Serialize)]
    struct WhyJson<'a> {
        schema_version: u32,
        kind: &'static str,
        path: &'a str,
        /// The path is encrypted: the server holds only its ciphertext.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        encrypted: bool,
        commit: &'a str,
        lines: Vec<LineJson<'a>>,
        /// Newest first.
        tasks: Vec<TaskJson<'a>>,
        /// Older tasks were left out by `-n`.
        truncated: bool,
        /// Older changes could not be read.
        history_incomplete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        fetch_error: Option<String>,
        recommended_next_commands: Vec<String>,
    }
    fn line(number: usize, text: &str) -> LineJson<'_> {
        LineJson {
            line: number + 1,
            text: cut(text, MAX_LINE_BYTES),
        }
    }
    output::print_json(&WhyJson {
        schema_version: SCHEMA_VERSION,
        kind: "why",
        path,
        encrypted: crate::crypt_state::is_encrypted(path),
        commit: head.hash.as_str(),
        lines: range.zip(lines).map(|(n, text)| line(n, text)).collect(),
        tasks: tasks
            .found
            .iter()
            .map(|task| TaskJson {
                commit: task.commit.as_ref().map(|c| c.hash.as_str()),
                timestamp: task.commit.as_ref().map(|c| c.timestamp.to_rfc3339()),
                author: task.commit.as_ref().map_or("", super::authorship::local),
                branch: &task.branch,
                description: task
                    .description
                    .as_deref()
                    .map(|d| cut(d, MAX_DESCRIPTION_BYTES)),
                description_truncated: task
                    .description
                    .as_ref()
                    .is_some_and(|d| d.len() > MAX_DESCRIPTION_BYTES),
                path: &task.path,
                lines: task.lines.iter().map(|(n, text)| line(*n, text)).collect(),
            })
            .collect(),
        truncated: tasks.more,
        history_incomplete: tasks.incomplete,
        fetch_error: tasks
            .fetch_error
            .as_ref()
            .filter(|_| tasks.incomplete)
            .map(ToString::to_string),
        recommended_next_commands: more.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_name_a_file_and_lines() {
        let parse = |value: &str| value.parse::<Target>().map(|t| (t.path, t.start, t.end));
        assert_eq!(parse("src/a.rs:40"), Ok(("src/a.rs".into(), 40, 40)));
        assert_eq!(parse("a:b.rs:4-9"), Ok(("a:b.rs".into(), 4, 9)));
        assert_eq!(parse("a.rs:4,9"), Ok(("a.rs".into(), 4, 9)));
        assert_eq!(parse("a.rs:1-100"), Ok(("a.rs".into(), 1, 100)));
        for bad in [
            "a.rs",
            "a.rs:",
            "a.rs:0",
            ":4",
            "a.rs:9-4",
            "a.rs:x",
            "a.rs:1-101",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
