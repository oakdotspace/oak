use similar::{ChangeTag, TextDiff};

/// Default number of context lines to show around changes
pub const DEFAULT_CONTEXT_LINES: usize = 3;

/// Maximum byte length for either side of a text diff. Past this, content is
/// treated as non-text: the line differ's cost grows superlinearly and the
/// result is unreadable, so callers emit a notice instead of diffing. Mirrors
/// the spirit of git's `core.bigFileThreshold`.
pub const MAX_TEXT_DIFF_BYTES: usize = 16 * 1024 * 1024;

/// The largest file merged by line. Two changes to a larger one conflict, as
/// they do for a binary file, so that a merge's memory is bounded on the
/// server and in the CLI alike.
pub const MAX_MERGE_BYTES: usize = 64 * 1024 * 1024;

/// A file is treated as binary if it contains a NUL byte — the same heuristic
/// git uses to decide whether to print a textual diff or "Binary files differ".
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

/// A file's content for a line merge, or `None` if it must not be merged by
/// line: binary, over [`MAX_MERGE_BYTES`], or not UTF-8. The merge prediction and the server decide with
/// this for the base and for both sides, as `oak pull` does, so they agree on
/// which files merge.
pub fn mergeable_text(bytes: Vec<u8>) -> Option<String> {
    if bytes.len() > MAX_MERGE_BYTES || is_binary(&bytes) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Returns a stand-in notice when two blobs should not be rendered as a text
/// diff — either side is binary, or either exceeds [`MAX_TEXT_DIFF_BYTES`].
/// `None` means it's safe (and worthwhile) to run [`FileDiff::new`].
///
/// Every diff-rendering path should gate on this *before* reading blobs into
/// strings and calling the line differ: a NUL-laden or multi-megabyte blob (an
/// asset, a packfile, a binary in an import commit) makes `TextDiff` both
/// useless and pathologically slow, which is what otherwise freezes `oak log`
/// on large repos.
pub fn binary_or_large_notice(path: &str, old_bytes: &[u8], new_bytes: &[u8]) -> Option<String> {
    binary_or_oversize_notice(path, old_bytes, new_bytes, Some(MAX_TEXT_DIFF_BYTES))
}

/// Like [`binary_or_large_notice`], but callers may pass `None` to force a
/// text diff for oversized blobs while preserving the NUL-byte binary guard.
pub fn binary_or_oversize_notice(
    path: &str,
    old_bytes: &[u8],
    new_bytes: &[u8],
    max_text_bytes: Option<usize>,
) -> Option<String> {
    notice_for(
        path,
        is_binary(old_bytes) || is_binary(new_bytes),
        old_bytes.len() as u64,
        new_bytes.len() as u64,
        max_text_bytes,
    )
}

/// [`binary_or_oversize_notice`] of files whose content is not at hand.
pub fn notice_for(
    path: &str,
    binary: bool,
    old_size: u64,
    new_size: u64,
    max_text_bytes: Option<usize>,
) -> Option<String> {
    if binary {
        return Some(format!("Binary files a/{path} and b/{path} differ"));
    }
    if max_text_bytes.is_some_and(|limit| old_size.max(new_size) > limit as u64) {
        return Some(format!(
            "Binary files a/{path} and b/{path} differ ({old_size} -> {new_size} bytes; text diff omitted, use --text to force)"
        ));
    }
    None
}

/// Byte ranges of intra-line changes, one list per side of a paired line.
pub type InlineRanges = Vec<std::ops::Range<usize>>;

/// Maximum byte length of either side of a paired line eligible for word-level
/// inline diffing. Minified bundles and generated data files can carry
/// multi-megabyte single lines where word-level Myers diffing is quadratic and
/// unreadable; callers fall back to plain whole-line coloring.
pub const MAX_INLINE_DIFF_LINE_BYTES: usize = 4096;

/// Byte ranges that differ between a paired removed/added line, computed
/// with a word-level diff: `(ranges_in_old, ranges_in_new)`.
///
/// Powers word-level emphasis — the diff browser's intra-line highlights
/// and `oak diff --word-diff`. Returns `None` when the pair is mostly
/// different (similarity below 0.4): highlighting nearly everything reads
/// worse than a plain replaced line.
pub fn inline_diff_ranges(old: &str, new: &str) -> Option<(InlineRanges, InlineRanges)> {
    if old.len() > MAX_INLINE_DIFF_LINE_BYTES || new.len() > MAX_INLINE_DIFF_LINE_BYTES {
        return None;
    }
    if old.is_empty() || new.is_empty() {
        return None;
    }
    // Word tokens (whitespace runs are their own tokens, so values
    // concatenate back to the exact input and byte offsets stay honest).
    let diff = TextDiff::from_words(old, new);
    if diff.ratio() < 0.4 {
        return None;
    }
    let mut old_ranges: InlineRanges = Vec::new();
    let mut new_ranges: InlineRanges = Vec::new();
    let (mut old_pos, mut new_pos) = (0usize, 0usize);
    for change in diff.iter_all_changes() {
        let len = change.value().len();
        match change.tag() {
            ChangeTag::Equal => {
                old_pos += len;
                new_pos += len;
            }
            ChangeTag::Delete => {
                match old_ranges.last_mut() {
                    // Coalesce adjacent changed chars into one range.
                    Some(last) if last.end == old_pos => last.end = old_pos + len,
                    _ => old_ranges.push(old_pos..old_pos + len),
                }
                old_pos += len;
            }
            ChangeTag::Insert => {
                match new_ranges.last_mut() {
                    Some(last) if last.end == new_pos => last.end = new_pos + len,
                    _ => new_ranges.push(new_pos..new_pos + len),
                }
                new_pos += len;
            }
        }
    }
    Some((old_ranges, new_ranges))
}

/// Represents a line change in a diff
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    /// Context line (unchanged)
    Context(String),
    /// Added line
    Added(String),
    /// Removed line
    Removed(String),
}

/// The unified-diff marker that follows a line whose side of the file ended
/// without a newline terminator. Applicators (`git apply`, `patch`) need it
/// to reproduce the exact final bytes; without it they either reject the
/// hunk or silently add a newline the intended content never had.
pub const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file";

/// Split text into lines that keep their `\n` terminator, splitting on `\n`
/// only. `similar`'s own line tokenizer also ends a line at a lone `\r`,
/// which git does not: a file `a\rb` is one line to `git apply`, and a side
/// ending in `c\r` has no newline. Only the final line can lack a `\n`.
fn split_lines_keep_newline(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find('\n') {
        lines.push(&rest[..=idx]);
        rest = &rest[idx + 1..];
    }
    if !rest.is_empty() {
        lines.push(rest);
    }
    lines
}

/// The `--- `/`+++ ` file-header pair of a unified diff for `path`.
///
/// A side that does not exist is `/dev/null` — `--- /dev/null` for an added
/// file, `+++ /dev/null` for a deleted one — which is how `git apply` and
/// `patch` tell a creation or deletion from an edit that empties a file.
/// Without it, applying a deletion leaves a 0-byte file behind.
pub fn unified_side_headers(path: &str, old_exists: bool, new_exists: bool) -> [String; 2] {
    [
        if old_exists {
            format!("--- a/{path}")
        } else {
            "--- /dev/null".to_string()
        },
        if new_exists {
            format!("+++ b/{path}")
        } else {
            "+++ /dev/null".to_string()
        },
    ]
}

/// Result of diffing two files
///
/// Construct with [`FileDiff::new`]; the struct is `#[non_exhaustive]` so
/// fields can be added without breaking downstream crates again.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FileDiff {
    pub path: String,
    pub lines: Vec<DiffLine>,
    pub has_changes: bool,
    /// Indices into `lines` whose content was the final line of its side and
    /// carried no newline terminator (at most one per side, so at most two).
    /// The line strings themselves are always terminator-free, so this is the
    /// only record of that information; a faithful renderer emits
    /// [`NO_NEWLINE_MARKER`] right after each of these lines.
    pub missing_newline_at: Vec<usize>,
}

impl FileDiff {
    /// Create a diff between two text contents
    pub fn new(path: &str, old: &str, new: &str) -> Self {
        let old_lines = split_lines_keep_newline(old);
        let new_lines = split_lines_keep_newline(new);
        let diff = TextDiff::configure().diff_slices(&old_lines, &new_lines);
        let mut lines = Vec::new();
        let mut has_changes = false;
        let mut missing_newline_at = Vec::new();

        for change in diff.iter_all_changes() {
            // Line tokens keep their terminator, so a final `c` and a final
            // `c\n` are different tokens and never pair up as one Equal.
            // Record the missing terminator before stripping it.
            let value: &str = change.value();
            if !value.ends_with('\n') {
                missing_newline_at.push(lines.len());
            }
            let line = value.strip_suffix('\n').unwrap_or(value).to_string();
            match change.tag() {
                ChangeTag::Equal => {
                    lines.push(DiffLine::Context(line));
                }
                ChangeTag::Delete => {
                    lines.push(DiffLine::Removed(line));
                    has_changes = true;
                }
                ChangeTag::Insert => {
                    lines.push(DiffLine::Added(line));
                    has_changes = true;
                }
            }
        }

        FileDiff {
            path: path.to_string(),
            lines,
            has_changes,
            missing_newline_at,
        }
    }

    /// Format the diff as a unified diff string with `context` lines around
    /// each change (like git diff), naming a side that does not exist (an added file's old side, a deleted file's new side)
    /// as `/dev/null`, so applicators create or delete the file instead of
    /// leaving an empty one behind. See [`unified_side_headers`].
    pub fn to_unified_with_sides(
        &self,
        context: usize,
        old_exists: bool,
        new_exists: bool,
    ) -> String {
        let mut output = String::new();

        if !self.has_changes {
            return output;
        }

        output.push_str(&format!("diff --oak a/{} b/{}\n", self.path, self.path));
        for header in unified_side_headers(&self.path, old_exists, new_exists) {
            output.push_str(&header);
            output.push('\n');
        }

        // Find hunks: groups of changes with their surrounding context
        let hunks = self.compute_hunks(context);

        for hunk in hunks {
            for line in hunk.unified_lines() {
                output.push_str(&line);
                output.push('\n');
            }
        }

        output
    }

    /// Get hunks for rendering diffs with the given number of context lines
    pub fn hunks(&self, context: usize) -> Vec<Hunk> {
        self.compute_hunks(context)
    }

    /// Compute hunks for unified diff output
    fn compute_hunks(&self, context: usize) -> Vec<Hunk> {
        if self.lines.is_empty() {
            return vec![];
        }

        // First, find all indices where there are changes
        let change_indices: Vec<usize> = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| !matches!(line, DiffLine::Context(_)))
            .map(|(i, _)| i)
            .collect();

        if change_indices.is_empty() {
            return vec![];
        }

        // Group changes into hunks - changes are in the same hunk if they're
        // within 2*context lines of each other. Track `(cursor, old_line, new_line)`
        // monotonically across hunks so line-number calculation is O(L) total
        // rather than O(H * L).
        let mut hunks = Vec::new();
        let mut hunk_start = change_indices[0];
        let mut hunk_end = change_indices[0];
        let mut cursor = 0usize;
        let mut old_line = 1usize;
        let mut new_line = 1usize;

        let mut push_hunk = |first_change: usize, last_change: usize| {
            let start = first_change.saturating_sub(context);
            for line in &self.lines[cursor..start] {
                match line {
                    DiffLine::Context(_) => {
                        old_line += 1;
                        new_line += 1;
                    }
                    DiffLine::Removed(_) => old_line += 1,
                    DiffLine::Added(_) => new_line += 1,
                }
            }
            cursor = start;
            hunks.push(self.create_hunk(start, last_change, context, old_line, new_line));
        };

        for &idx in &change_indices[1..] {
            // If this change is close enough to the previous one, extend the hunk
            if idx <= hunk_end + 2 * context + 1 {
                hunk_end = idx;
            } else {
                // Start a new hunk
                push_hunk(hunk_start, hunk_end);
                hunk_start = idx;
                hunk_end = idx;
            }
        }
        // Don't forget the last hunk
        push_hunk(hunk_start, hunk_end);

        hunks
    }

    /// Create a hunk from a context-adjusted start index and last change index,
    /// using precomputed 1-based `(old_start, new_start)` line numbers at `start`.
    fn create_hunk(
        &self,
        start: usize,
        last_change: usize,
        context: usize,
        old_start: usize,
        new_start: usize,
    ) -> Hunk {
        let end = (last_change + context + 1).min(self.lines.len());

        // Collect the lines for this hunk
        let lines: Vec<DiffLine> = self.lines[start..end].to_vec();
        // Re-base the missing-terminator record onto the hunk's own indices;
        // a final line that falls outside this hunk's context needs no marker
        // here (the hunk never mentions it), exactly as git renders it.
        let missing_newline_at: Vec<usize> = self
            .missing_newline_at
            .iter()
            .filter(|&&idx| idx >= start && idx < end)
            .map(|&idx| idx - start)
            .collect();

        // Count lines in the hunk
        let mut old_count = 0;
        let mut new_count = 0;
        for line in &lines {
            match line {
                DiffLine::Context(_) => {
                    old_count += 1;
                    new_count += 1;
                }
                DiffLine::Removed(_) => {
                    old_count += 1;
                }
                DiffLine::Added(_) => {
                    new_count += 1;
                }
            }
        }

        Hunk::new(
            old_start,
            old_count,
            new_start,
            new_count,
            lines,
            missing_newline_at,
        )
    }
}

/// A hunk in a unified diff
///
/// Produced by [`FileDiff::hunks`]; build one by hand with [`Hunk::new`].
/// `#[non_exhaustive]` so fields can be added without breaking downstream
/// crates again.
#[non_exhaustive]
pub struct Hunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<DiffLine>,
    /// Indices into `lines` that must be followed by [`NO_NEWLINE_MARKER`];
    /// see [`FileDiff::missing_newline_at`].
    pub missing_newline_at: Vec<usize>,
}

impl Hunk {
    /// Assemble a hunk. `missing_newline_at` indexes `lines`.
    pub fn new(
        old_start: usize,
        old_count: usize,
        new_start: usize,
        new_count: usize,
        lines: Vec<DiffLine>,
        missing_newline_at: Vec<usize>,
    ) -> Self {
        Hunk {
            old_start,
            old_count,
            new_start,
            new_count,
            lines,
            missing_newline_at,
        }
    }

    /// The `@@ -a,b +c,d @@` header line (no trailing newline).
    ///
    /// An empty range is numbered the way `diff -u` and `git diff` number
    /// it: by the line *after which* it sits, so an added file's old side
    /// is `-0,0` and a zero-context insertion after line 3 is `-3,0`. The
    /// struct fields keep the 1-based position of the next line.
    pub fn header(&self) -> String {
        let range = |start: usize, count: usize| {
            let start = if count == 0 {
                start.saturating_sub(1)
            } else {
                start
            };
            format!("{start},{count}")
        };
        format!(
            "@@ -{} +{} @@",
            range(self.old_start, self.old_count),
            range(self.new_start, self.new_count)
        )
    }

    /// The hunk as unified-diff lines without trailing newlines: the header,
    /// then each ` `/`+`/`-` prefixed line, with [`NO_NEWLINE_MARKER`] after
    /// any line whose side of the file ended there without a terminator.
    ///
    /// Every renderer that prints hunk bodies should go through this so the
    /// applicator-facing details (prefixes, markers) cannot drift apart.
    pub fn unified_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.lines.len() + 1 + self.missing_newline_at.len());
        out.push(self.header());
        for (idx, line) in self.lines.iter().enumerate() {
            out.push(match line {
                DiffLine::Context(s) => format!(" {s}"),
                DiffLine::Added(s) => format!("+{s}"),
                DiffLine::Removed(s) => format!("-{s}"),
            });
            if self.missing_newline_at.contains(&idx) {
                out.push(NO_NEWLINE_MARKER.to_string());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diff_no_changes() {
        let content = "line1\nline2\nline3\n";
        let diff = FileDiff::new("test.txt", content, content);
        assert!(!diff.has_changes);
    }

    #[test]
    fn test_diff_added_lines() {
        let old = "line1\nline2\n";
        let new = "line1\nline2\nline3\n";
        let diff = FileDiff::new("test.txt", old, new);
        assert!(diff.has_changes);
        assert!(diff.lines.iter().any(|l| matches!(l, DiffLine::Added(_))));
    }

    #[test]
    fn test_diff_removed_lines() {
        let old = "line1\nline2\nline3\n";
        let new = "line1\nline2\n";
        let diff = FileDiff::new("test.txt", old, new);
        assert!(diff.has_changes);
        assert!(diff.lines.iter().any(|l| matches!(l, DiffLine::Removed(_))));
    }

    #[test]
    fn test_diff_modified_lines() {
        let old = "line1\nline2\nline3\n";
        let new = "line1\nmodified\nline3\n";
        let diff = FileDiff::new("test.txt", old, new);
        assert!(diff.has_changes);
    }

    #[test]
    fn test_unified_output() {
        let old = "line1\nline2\n";
        let new = "line1\nline2\nline3\n";
        let diff = FileDiff::new("test.txt", old, new);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);
        assert!(output.contains("diff --oak"));
        assert!(output.contains("@@"));
        assert!(output.contains("+line3"));
    }

    #[test]
    fn test_unified_shows_limited_context() {
        // Create a file with many lines, change one in the middle
        let old = (1..=20)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let new = (1..=20)
            .map(|i| {
                if i == 10 {
                    "modified".to_string()
                } else {
                    format!("line{i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        let diff = FileDiff::new("test.txt", &old, &new);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);

        // Should have hunk header
        assert!(output.contains("@@"));

        // Should NOT contain line1 (too far from change at line 10)
        assert!(
            !output.contains(" line1\n"),
            "Should not show line1 (too far from change)"
        );
        assert!(
            !output.contains(" line2\n"),
            "Should not show line2 (too far from change)"
        );
        assert!(
            !output.contains(" line3\n"),
            "Should not show line3 (too far from change)"
        );
        assert!(
            !output.contains(" line4\n"),
            "Should not show line4 (too far from change)"
        );
        assert!(
            !output.contains(" line5\n"),
            "Should not show line5 (too far from change)"
        );
        assert!(
            !output.contains(" line6\n"),
            "Should not show line6 (too far from change)"
        );

        // Should contain lines near the change (line 7, 8, 9 as context before)
        assert!(
            output.contains(" line7\n"),
            "Should show line7 (context before)"
        );
        assert!(
            output.contains(" line8\n"),
            "Should show line8 (context before)"
        );
        assert!(
            output.contains(" line9\n"),
            "Should show line9 (context before)"
        );

        // Should contain the change
        assert!(output.contains("-line10\n"), "Should show removed line10");
        assert!(output.contains("+modified\n"), "Should show added modified");

        // Should contain lines after (line 11, 12, 13 as context after)
        assert!(
            output.contains(" line11\n"),
            "Should show line11 (context after)"
        );
        assert!(
            output.contains(" line12\n"),
            "Should show line12 (context after)"
        );
        assert!(
            output.contains(" line13\n"),
            "Should show line13 (context after)"
        );

        // Should NOT contain line20 (too far from change)
        assert!(
            !output.contains(" line20\n"),
            "Should not show line20 (too far from change)"
        );
    }

    #[test]
    fn test_multiple_hunks() {
        // Changes at line 2 and line 15 should create two separate hunks
        let old = (1..=20)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let new = (1..=20)
            .map(|i| {
                if i == 2 {
                    "change1".to_string()
                } else if i == 15 {
                    "change2".to_string()
                } else {
                    format!("line{i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        let diff = FileDiff::new("test.txt", &old, &new);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);

        // Should have two hunk headers (changes are far enough apart)
        let hunk_count = output.matches("@@").count() / 2; // Each @@ appears twice per hunk header
        assert!(
            hunk_count >= 2,
            "Should have at least 2 hunks, got {hunk_count}"
        );
    }

    #[test]
    fn test_diff_empty_files() {
        let diff = FileDiff::new("empty.txt", "", "");
        assert!(!diff.has_changes);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);
        assert!(output.is_empty());
    }

    #[test]
    fn test_diff_new_file_from_empty() {
        let diff = FileDiff::new("new.txt", "", "hello\nworld\n");
        assert!(diff.has_changes);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);
        assert!(output.contains("+hello"));
        assert!(output.contains("+world"));
    }

    #[test]
    fn test_diff_delete_entire_file() {
        let diff = FileDiff::new("gone.txt", "hello\nworld\n", "");
        assert!(diff.has_changes);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);
        assert!(output.contains("-hello"));
        assert!(output.contains("-world"));
    }

    #[test]
    fn test_diff_single_line_change() {
        let diff = FileDiff::new("f.txt", "one line\n", "different line\n");
        assert!(diff.has_changes);
        let output = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);
        assert!(output.contains("-one line"));
        assert!(output.contains("+different line"));
    }

    #[test]
    fn test_diff_no_trailing_newline() {
        let diff = FileDiff::new("f.txt", "no newline", "no newline");
        assert!(!diff.has_changes);
    }

    #[test]
    fn test_diff_crlf_vs_lf() {
        // CRLF and LF should be treated as different content
        let diff = FileDiff::new("f.txt", "line\r\n", "line\n");
        assert!(diff.has_changes);
    }

    // --- terminal-newline fidelity (fb521) -------------------------------
    //
    // Unified output must carry `\ No newline at end of file` exactly where
    // git puts it, so `git apply`/`patch` reproduce the intended bytes.
    // These compare whole strings: substring checks cannot catch a marker
    // that is missing, duplicated, or attached to the wrong line.

    fn hunk_body(path: &str, old: &str, new: &str, context: usize) -> String {
        let unified = FileDiff::new(path, old, new).to_unified_with_sides(context, true, true);
        let header = format!("diff --oak a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n");
        unified
            .strip_prefix(&header)
            .unwrap_or_else(|| panic!("unexpected file header in {unified:?}"))
            .to_string()
    }

    #[test]
    fn missing_newline_on_both_sides_marks_removed_and_added_final_lines() {
        // The retained fb521 reproduction: `a\nb\nc` -> `a\nB\nc`.
        let diff = FileDiff::new("f.txt", "a\nb\nc", "a\nB\nc");
        // `c` is one Context line shared by both sides, so one record.
        assert_eq!(diff.missing_newline_at, vec![3]);
        assert_eq!(
            hunk_body("f.txt", "a\nb\nc", "a\nB\nc", 3),
            "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn newline_only_transitions_render_as_a_marked_replace() {
        // Old side lacks the terminator, new side gains it.
        assert_eq!(
            hunk_body("f.txt", "a\nb\nc", "a\nb\nc\n", 3),
            "@@ -1,3 +1,3 @@\n a\n b\n-c\n\\ No newline at end of file\n+c\n"
        );
        // And the reverse: the marker moves to the added line.
        assert_eq!(
            hunk_body("f.txt", "a\nb\nc\n", "a\nb\nc", 3),
            "@@ -1,3 +1,3 @@\n a\n b\n-c\n+c\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn unterminated_final_line_that_changes_gets_a_marker_on_each_side() {
        let diff = FileDiff::new("f.txt", "a\nb\nc", "a\nb\nC");
        assert_eq!(diff.missing_newline_at, vec![2, 3]);
        assert_eq!(
            hunk_body("f.txt", "a\nb\nc", "a\nb\nC", 3),
            "@@ -1,3 +1,3 @@\n a\n b\n-c\n\\ No newline at end of file\n+C\n\\ No newline at end of file\n"
        );
        // Growing past an unterminated line: the old `c` is replaced by a
        // terminated `c` and a new unterminated `d`.
        assert_eq!(
            hunk_body("f.txt", "a\nb\nc", "a\nb\nc\nd", 3),
            "@@ -1,3 +1,4 @@\n a\n b\n-c\n\\ No newline at end of file\n+c\n+d\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn marker_follows_the_final_line_only_when_the_hunk_reaches_it() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh";
        let new = "a\nX\nc\nd\ne\nf\ng\nh";
        // Default context stops at `e`; the unterminated `h` is not in the
        // hunk, so no marker (git does the same).
        assert_eq!(
            hunk_body("f.txt", old, new, 3),
            "@@ -1,5 +1,5 @@\n a\n-b\n+X\n c\n d\n e\n"
        );
        // Wide context reaches `h`: marker after that context line, once.
        assert_eq!(
            hunk_body("f.txt", old, new, 10),
            "@@ -1,8 +1,8 @@\n a\n-b\n+X\n c\n d\n e\n f\n g\n h\n\\ No newline at end of file\n"
        );
        // Hunk indices are re-based: the marker index refers to the hunk's
        // own `lines`, not the whole diff.
        let diff = FileDiff::new("f.txt", old, new);
        let hunks = diff.hunks(10);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].missing_newline_at, vec![hunks[0].lines.len() - 1]);
        assert!(diff.hunks(3)[0].missing_newline_at.is_empty());
    }

    #[test]
    fn multiple_hunks_keep_their_count_and_only_the_last_can_carry_a_marker() {
        let old = (1..=20)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = old
            .replace("line2\n", "change1\n")
            .replace("line20", "change2");
        let diff = FileDiff::new("f.txt", &old, &new);
        let hunks = diff.hunks(3);
        assert_eq!(hunks.len(), 2, "two far-apart edits stay two hunks");
        assert!(hunks[0].missing_newline_at.is_empty());
        assert_eq!(hunks[1].missing_newline_at.len(), 2);
        let rendered = diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true);
        assert_eq!(rendered.matches("\n@@ ").count(), 2);
        assert!(rendered.ends_with(
            "-line20\n\\ No newline at end of file\n+change2\n\\ No newline at end of file\n"
        ));
    }

    #[test]
    fn added_and_deleted_unterminated_files_are_marked() {
        // Empty ranges are numbered `0,0`, as git numbers them.
        assert_eq!(
            hunk_body("new.txt", "", "hello\nworld", 3),
            "@@ -0,0 +1,2 @@\n+hello\n+world\n\\ No newline at end of file\n"
        );
        assert_eq!(
            hunk_body("gone.txt", "hello\nworld", "", 3),
            "@@ -1,2 +0,0 @@\n-hello\n-world\n\\ No newline at end of file\n"
        );
        // Terminated content stays marker-free.
        assert_eq!(
            hunk_body("new.txt", "", "hello\nworld\n", 3),
            "@@ -0,0 +1,2 @@\n+hello\n+world\n"
        );
    }

    #[test]
    fn crlf_content_keeps_its_carriage_returns_and_marks_the_missing_lf() {
        assert_eq!(
            hunk_body("f.txt", "a\r\nb\r\nc", "a\r\nB\r\nc", 3),
            "@@ -1,3 +1,3 @@\n a\r\n-b\r\n+B\r\n c\n\\ No newline at end of file\n"
        );
        assert_eq!(
            hunk_body("f.txt", "a\r\nb", "a\r\nb\r\n", 3),
            "@@ -1,2 +1,2 @@\n a\r\n-b\n\\ No newline at end of file\n+b\r\n"
        );
    }

    #[test]
    fn lone_carriage_return_is_content_not_a_line_terminator() {
        // git sees `a\rb` as one line; so must the patch, or it cannot apply.
        let diff = FileDiff::new("f.txt", "a\rb", "a\rB");
        assert_eq!(
            diff.lines,
            vec![
                DiffLine::Removed("a\rb".to_string()),
                DiffLine::Added("a\rB".to_string())
            ]
        );
        assert_eq!(
            hunk_body("f.txt", "a\rb", "a\rB", 3),
            "@@ -1,1 +1,1 @@\n-a\rb\n\\ No newline at end of file\n+a\rB\n\\ No newline at end of file\n"
        );
        // A side ending in `c\r` has no LF: it must be marked, not silently
        // given one.
        assert_eq!(
            hunk_body("f.txt", "a\nc\r", "a\nc\r\n", 3),
            "@@ -1,2 +1,2 @@\n a\n-c\r\n\\ No newline at end of file\n+c\r\n"
        );
        // Mid-file lone `\r` stays inside its line on both sides.
        assert!(!FileDiff::new("f.txt", "x\ry\nz\n", "x\ry\nz\n").has_changes);
    }

    #[test]
    fn split_lines_keep_newline_splits_on_lf_only() {
        assert_eq!(split_lines_keep_newline(""), Vec::<&str>::new());
        assert_eq!(split_lines_keep_newline("\n"), vec!["\n"]);
        assert_eq!(split_lines_keep_newline("a"), vec!["a"]);
        assert_eq!(split_lines_keep_newline("a\nb"), vec!["a\n", "b"]);
        assert_eq!(
            split_lines_keep_newline("a\r\nb\r\n"),
            vec!["a\r\n", "b\r\n"]
        );
        assert_eq!(split_lines_keep_newline("a\rb\n"), vec!["a\rb\n"]);
        assert_eq!(split_lines_keep_newline("a\n\n"), vec!["a\n", "\n"]);
    }

    #[test]
    fn terminated_content_never_carries_a_marker() {
        for (old, new) in [
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("", "\n"),
            ("\n", ""),
            ("a\n\n", "a\n"),
        ] {
            let diff = FileDiff::new("f.txt", old, new);
            assert!(diff.missing_newline_at.is_empty(), "{old:?} -> {new:?}");
            assert!(!diff
                .to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true)
                .contains(NO_NEWLINE_MARKER));
        }
    }

    #[test]
    fn hunk_unified_lines_match_the_unified_string() {
        let diff = FileDiff::new("f.txt", "a\nb\nc", "a\nB\nc\nd");
        let mut from_hunks = String::from("diff --oak a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n");
        for hunk in diff.hunks(3) {
            for line in hunk.unified_lines() {
                from_hunks.push_str(&line);
                from_hunks.push('\n');
            }
        }
        assert_eq!(
            from_hunks,
            diff.to_unified_with_sides(DEFAULT_CONTEXT_LINES, true, true)
        );
    }

    #[test]
    fn test_is_binary_detects_nul() {
        assert!(is_binary(b"abc\0def"));
        assert!(!is_binary(b"plain text\n"));
        assert!(!is_binary(b""));
    }

    #[test]
    fn test_binary_notice_for_nul_content() {
        let notice = binary_or_large_notice("a.bin", b"\0\0", b"\0\x01");
        assert_eq!(
            notice.as_deref(),
            Some("Binary files a/a.bin and b/a.bin differ")
        );
    }

    #[test]
    fn test_large_text_gets_notice() {
        let big = vec![b'a'; MAX_TEXT_DIFF_BYTES + 1];
        let notice = binary_or_large_notice("big.txt", b"small", &big);
        assert!(notice.is_some());
        assert!(notice.unwrap().contains("text diff omitted"));
    }

    #[test]
    fn test_force_text_keeps_binary_guard_but_overrides_size_guard() {
        let big = vec![b'a'; MAX_TEXT_DIFF_BYTES + 1];
        assert!(binary_or_oversize_notice("big.txt", b"small", &big, None).is_none());
        assert!(binary_or_oversize_notice("bin.dat", b"\0", &big, None).is_some());
    }

    #[test]
    fn test_normal_text_no_notice() {
        assert!(binary_or_large_notice("f.txt", b"old\n", b"new\n").is_none());
    }

    #[test]
    fn test_diff_with_custom_context() {
        let old = "line1\nline2\nline3\nline4\nline5\n";
        let new = "line1\nline2\nchanged\nline4\nline5\n";
        let diff = FileDiff::new("f.txt", old, new);
        let output = diff.to_unified_with_sides(1, true, true);
        // With context of 1, should show line2 and line4 as context
        assert!(output.contains(" line2"));
        assert!(output.contains("-line3"));
        assert!(output.contains("+changed"));
        assert!(output.contains(" line4"));
        // Should NOT show line1 with context=1
        assert!(!output.contains(" line1"));
    }

    #[test]
    fn inline_diff_ranges_marks_changed_words_with_exact_byte_offsets() {
        let old = "the quick brown fox jumps";
        let new = "the quick red fox leaps";
        let (old_ranges, new_ranges) = inline_diff_ranges(old, new).expect("similar enough");
        let old_words: Vec<&str> = old_ranges.iter().map(|r| &old[r.clone()]).collect();
        let new_words: Vec<&str> = new_ranges.iter().map(|r| &new[r.clone()]).collect();
        assert_eq!(old_words, vec!["brown", "jumps"]);
        assert_eq!(new_words, vec!["red", "leaps"]);
    }

    #[test]
    fn inline_diff_ranges_declines_mostly_different_lines() {
        assert!(inline_diff_ranges("AAA", "BBB").is_none());
    }

    #[test]
    fn inline_diff_ranges_handles_multibyte_content() {
        let old = "prefix héllo suffix";
        let new = "prefix wörld suffix";
        let (old_ranges, new_ranges) = inline_diff_ranges(old, new).expect("similar enough");
        // Ranges must be valid char boundaries — slicing panics otherwise.
        let old_words: Vec<&str> = old_ranges.iter().map(|r| &old[r.clone()]).collect();
        let new_words: Vec<&str> = new_ranges.iter().map(|r| &new[r.clone()]).collect();
        assert_eq!(old_words, vec!["héllo"]);
        assert_eq!(new_words, vec!["wörld"]);
    }

    #[test]
    fn empty_ranges_are_numbered_like_git() {
        // Zero-context insertion after line 2: git prints `-2,0 +3,1`.
        let diff = FileDiff::new("f.txt", "a\nb\nc\n", "a\nb\nX\nc\n");
        let hunks = diff.hunks(0);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].header(), "@@ -2,0 +3,1 @@");
        // Zero-context deletion of line 2: `-2,1 +1,0`.
        let diff = FileDiff::new("f.txt", "a\nb\nc\n", "a\nc\n");
        assert_eq!(diff.hunks(0)[0].header(), "@@ -2,1 +1,0 @@");
    }

    #[test]
    fn side_headers_name_dev_null_for_absent_sides() {
        assert_eq!(
            unified_side_headers("p", true, true),
            ["--- a/p".to_string(), "+++ b/p".to_string()]
        );
        assert_eq!(
            unified_side_headers("p", false, true),
            ["--- /dev/null".to_string(), "+++ b/p".to_string()]
        );
        assert_eq!(
            unified_side_headers("p", true, false),
            ["--- a/p".to_string(), "+++ /dev/null".to_string()]
        );
        let added = FileDiff::new("n.txt", "", "hi\n").to_unified_with_sides(3, false, true);
        assert_eq!(
            added,
            "diff --oak a/n.txt b/n.txt\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,1 @@\n+hi\n"
        );
    }

    #[test]
    fn inline_diff_skips_oversized_lines() {
        let big_old = format!("{}a", "x ".repeat(MAX_INLINE_DIFF_LINE_BYTES));
        let big_new = format!("{}b", "x ".repeat(MAX_INLINE_DIFF_LINE_BYTES));
        assert!(inline_diff_ranges(&big_old, &big_new).is_none());
        assert!(inline_diff_ranges("", "hello").is_none());
    }

    #[test]
    fn incremental_hunk_line_numbers_stay_accurate_across_many_hunks() {
        let old = (1..=200).map(|i| format!("line{i}\n")).collect::<String>();
        let mut new = String::new();
        for i in 1..=200 {
            if i % 20 == 5 {
                new.push_str(&format!("line{i}_a\nline{i}_b\n"));
            } else if i % 20 == 15 {
                // delete line
            } else {
                new.push_str(&format!("line{i}\n"));
            }
        }
        let hunks = FileDiff::new("big.txt", &old, &new).hunks(2);
        assert_eq!(hunks.len(), 20);
        // After each 20-line block (+1 net line from replace-with-2, -1 from delete),
        // old_start and new_start stay aligned at every even-indexed hunk.
        for block in 0..10 {
            let add_hunk = &hunks[block * 2];
            assert_eq!(add_hunk.old_start, block * 20 + 3);
            assert_eq!(add_hunk.new_start, block * 20 + 3);
            let del_hunk = &hunks[block * 2 + 1];
            assert_eq!(del_hunk.old_start, block * 20 + 13);
            assert_eq!(del_hunk.new_start, block * 20 + 14);
        }
    }

    /// Apply a unified diff the way `patch` does with no fuzz: every line it
    /// says was there must be there, at the line number it gives.
    fn apply(old: &str, patch: &str, reverse: bool) -> String {
        let old = split_lines_keep_newline(old);
        let (mut out, mut at) = (String::new(), 0);
        let mut patch = patch.split_terminator('\n').skip(3).peekable();
        let (gone, new) = if reverse { ('+', '-') } else { ('-', '+') };
        let mut left = (0, 0);
        while let Some(line) = patch.next() {
            if let Some(header) = line.strip_prefix("@@ -") {
                assert_eq!(left, (0, 0), "a hunk is shorter than it says");
                let (a, b) = header
                    .strip_suffix(" @@")
                    .unwrap()
                    .split_once(" +")
                    .unwrap();
                let range = |text: &str| -> (usize, usize) {
                    let (start, count) = text.split_once(',').unwrap();
                    (start.parse().unwrap(), count.parse().unwrap())
                };
                let ((start, count), (new_start, new_count)) = match reverse {
                    false => (range(a), range(b)),
                    true => (range(b), range(a)),
                };
                // An empty range names the line before it.
                let from = start - usize::from(count > 0);
                out.extend(old[at..from].iter().copied());
                at = from;
                let written = split_lines_keep_newline(&out).len();
                assert_eq!(written, new_start - usize::from(new_count > 0));
                left = (count, new_count);
                continue;
            }
            let mut content = line[1..].to_string();
            if patch.next_if(|next| *next == NO_NEWLINE_MARKER).is_none() {
                content.push('\n');
            }
            let kind = line.chars().next().unwrap();
            if kind == ' ' || kind == gone {
                assert_eq!(old[at], content);
                at += 1;
                left.0 -= 1;
            }
            if kind == ' ' || kind == new {
                out.push_str(&content);
                left.1 -= 1;
            }
        }
        assert_eq!(left, (0, 0));
        out.extend(old[at..].iter().copied());
        out
    }

    /// A diff is only right if applying it to the old file gives the new one,
    /// and backwards, byte for byte.
    #[test]
    fn applying_a_diff_gives_the_new_file_and_undoing_it_the_old() {
        let mut rng = crate::tree::test_support::Rng(0xD1FF);
        // Lines that look like the format, or like another line ending.
        const LINES: [&str; 8] = ["a", "b", "", "-a", "+b", "@@ -1,1 +1,1 @@", "a\r", "x\ry"];
        let mut changed = 0;
        for _ in 0..5000 {
            let mut old: Vec<&str> = Vec::new();
            for _ in 0..rng.below(16) {
                old.push(LINES[rng.below(8) as usize]);
            }
            let mut new = old.clone();
            for _ in 0..rng.below(4) {
                let at = rng.below(new.len() as u64 + 1) as usize;
                if rng.below(2) == 0 && at < new.len() {
                    new.remove(at);
                } else {
                    new.insert(at, LINES[rng.below(8) as usize]);
                }
            }
            let mut text = |lines: &[&str]| {
                let mut text = lines.join("\n");
                if !lines.is_empty() && rng.below(3) != 0 {
                    text.push('\n');
                }
                text
            };
            let (old, new) = (text(&old), text(&new));
            let diff = FileDiff::new("f", &old, &new);
            assert_eq!(diff.has_changes, old != new, "{old:?} {new:?}");
            if old == new {
                continue;
            }
            changed += 1;
            for context in 0..4 {
                let patch = diff.to_unified_with_sides(context, true, true);
                assert_eq!(apply(&old, &patch, false), new, "{old:?}\n{patch}");
                assert_eq!(apply(&new, &patch, true), old, "{new:?}\n{patch}");
            }
        }
        assert!(changed > 3000);
    }
}
