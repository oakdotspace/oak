//! `.oak/attributes`: files whose merges keep both sides.
//!
//! A line `CHANGELOG.md merge=union` says that when a branch and `main` both
//! add lines at the same place in that file, the merge keeps them all instead
//! of reporting a conflict. The CLI and the server both decide it here, from
//! the copy of `.oak/attributes` on the side being merged into (`main`), so
//! they agree, and a branch can't change how it is merged.
//!
//! The rule only ever answers what [`crate::three_way_merge_text`] called a
//! conflict. A merge that is clean without the rule is the same with it, and
//! a CLI that predates the rule reports the conflict.

use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// The versioned file that holds the rules.
pub const ATTRIBUTES_FILE: &str = ".oak/attributes";

/// A longer file has no effect: every merge conflict reads it.
const MAX_ATTRIBUTES_BYTES: usize = 64 * 1024;

/// The most conflict markers may add to a merge while it is worked out.
const MAX_MARKER_BYTES: usize = 256 * 1024 * 1024;

/// The files `.oak/attributes` marks `merge=union`.
#[derive(Debug, Clone, Default)]
pub struct MergeRules {
    keep_both: Option<Gitignore>,
}

impl MergeRules {
    /// Read the content of an `.oak/attributes` file: on each line a pattern
    /// in `.oakignore` syntax, then attributes. Everything but `merge=union`
    /// is ignored, and so is a pattern that doesn't parse, which leaves its
    /// files conflicting as they would without a rule.
    pub fn parse(text: &str) -> Self {
        if text.len() > MAX_ATTRIBUTES_BYTES {
            return Self::default();
        }
        let mut builder = GitignoreBuilder::new("");
        let mut any = false;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let (pattern, attributes) = split_pattern(line);
            if attributes.split_whitespace().any(|a| a == "merge=union") {
                any |= builder.add_line(None, pattern).is_ok();
            }
        }
        Self {
            keep_both: any.then(|| builder.build().ok()).flatten(),
        }
    }

    /// Does a merge of `path` keep both sides' added lines?
    pub fn keeps_both(&self, path: &str) -> bool {
        self.keep_both.as_ref().is_some_and(|rules| {
            rules
                .matched_path_or_any_parents(path.trim_start_matches('/'), false)
                .is_ignore()
        })
    }
}

/// Split a line after its pattern: at the first blank not escaped with `\`.
fn split_pattern(line: &str) -> (&str, &str) {
    let mut escaped = false;
    for (at, c) in line.char_indices() {
        if c.is_whitespace() && !escaped {
            return line.split_at(at);
        }
        escaped = c == '\\' && !escaped;
    }
    (line, "")
}

/// Merge a text file that [`crate::three_way_merge_text`] found conflicting by
/// keeping both sides: where both added lines at one place, the branch's come
/// first, then the parent's, each exactly as written.
///
/// `None` where that isn't what happened, and the conflict stands: a side
/// changed or removed lines the other side's edit touches, or there is no base
/// to tell what was added (a file both sides created).
pub fn keep_both_sides(base: &str, branch: &str, parent: &str) -> Option<String> {
    if base.is_empty() || !crate::merge::can_merge_lines(base, branch, parent) {
        return None;
    }
    // A last line without a newline differs from the same line with one, which
    // would make appending to such a file look like changing its last line.
    let eol = [base, branch, parent]
        .into_iter()
        .find_map(line_ending)
        .unwrap_or("\n");
    let unterminated = |text: &str| !text.is_empty() && !text.ends_with('\n');
    let terminate = |text: &str| {
        let end = if unterminated(text) { eol } else { "" };
        format!("{text}{end}")
    };
    let sides = [terminate(base), terminate(branch), terminate(parent)];

    // Markers longer than any run of marker characters in the files can't be
    // mistaken for their content.
    let marker = sides.iter().map(|s| longest_marker_run(s)).max()? + 1;
    // Every conflict gets four of them: a file with one very long run and
    // very many conflicts would need far more memory than it is long.
    let most = sides.iter().map(|s| s.lines().count()).max()?;
    if marker.saturating_mul(most).saturating_mul(4) > MAX_MARKER_BYTES {
        return None;
    }
    let mut options = diffy::MergeOptions::new();
    options
        .set_conflict_style(diffy::ConflictStyle::Diff3)
        .set_conflict_marker_length(marker);
    let mut merged = match options.merge(&sides[0], &sides[1], &sides[2]) {
        Ok(clean) => clean,
        Err(conflicted) => join_additions(&conflicted, marker)?,
    };
    if unterminated(branch) && unterminated(parent) && merged.ends_with(eol) {
        merged.truncate(merged.len() - eol.len());
    }
    Some(merged)
}

/// `conflicted` without its markers, or `None` if a conflict has base lines.
fn join_additions(conflicted: &str, marker: usize) -> Option<String> {
    let opens = |line: &str, c: char| {
        line.len() >= marker && line.as_bytes()[..marker].iter().all(|b| *b == c as u8)
    };
    let mut out = String::with_capacity(conflicted.len());
    let mut in_base = false;
    for line in conflicted.split_inclusive('\n') {
        if opens(line, '|') {
            in_base = true;
        } else if opens(line, '=') {
            in_base = false;
        } else if opens(line, '<') || opens(line, '>') {
        } else if in_base {
            return None;
        } else {
            out.push_str(line);
        }
    }
    Some(out)
}

/// The ending of `text`'s first line, if it has one.
fn line_ending(text: &str) -> Option<&'static str> {
    let at = text.find('\n')?;
    Some(if text[..at].ends_with('\r') {
        "\r\n"
    } else {
        "\n"
    })
}

/// The longest run of one conflict-marker character in `text`.
fn longest_marker_run(text: &str) -> usize {
    let (mut longest, mut run, mut last) = (0, 0, 0u8);
    for &byte in text.as_bytes() {
        run = match byte {
            b'<' | b'|' | b'=' | b'>' if byte == last => run + 1,
            b'<' | b'|' | b'=' | b'>' => 1,
            _ => 0,
        };
        last = byte;
        longest = longest.max(run);
    }
    longest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{three_way_merge_text, TextMerge};

    #[test]
    fn rules_match_files_and_folders() {
        let rules = MergeRules::parse(
            "# lists people add to\n\
             CHANGELOG.md merge=union\n\
             /docs/notes/   text merge=union\n\
             release\\ notes.txt merge=union\n\
             *.lock merge=binary\n\
             other.md\n\
             \n",
        );
        for path in [
            "CHANGELOG.md",
            "packages/ui/CHANGELOG.md",
            "docs/notes/a.md",
            "docs/notes/2026/b.md",
            "release notes.txt",
        ] {
            assert!(rules.keeps_both(path), "{path}");
        }
        for path in [
            "changelog.md",
            "docs/a.md",
            "x/docs/notes/a.md",
            "Cargo.lock",
            "other.md",
            "release",
        ] {
            assert!(!rules.keeps_both(path), "{path}");
        }
    }

    #[test]
    fn no_rules_match_nothing() {
        let long = format!("* merge=union\n#{}", "x".repeat(MAX_ATTRIBUTES_BYTES));
        for text in ["", "# *.md merge=union\n", "merge=union\n", &long] {
            assert!(!MergeRules::parse(text).keeps_both("a.md"), "{text:.40}");
        }
    }

    #[test]
    fn both_additions_are_kept_branch_first() {
        assert_eq!(
            keep_both_sides(
                "# Changes\n\n- old\n",
                "# Changes\n\n- mine\n- old\n",
                "# Changes\n\n- theirs 1\n- theirs 2\n- old\n",
            )
            .as_deref(),
            Some("# Changes\n\n- mine\n- theirs 1\n- theirs 2\n- old\n")
        );
    }

    #[test]
    fn edits_elsewhere_in_the_file_still_merge() {
        assert_eq!(
            keep_both_sides("t\n1\n2\n3\n", "T\n1\n2\n3\nmine\n", "t\n1\n3\ntheirs\n").as_deref(),
            Some("T\n1\n3\nmine\ntheirs\n")
        );
    }

    #[test]
    fn changed_or_removed_lines_stay_a_conflict() {
        for (branch, parent) in [
            ("a\nB1\nc\n", "a\nB2\nc\n"),
            ("a\nc\n", "a\nB2\nc\n"),
            ("a\nb\nmine\nc\n", "a\nB2\nc\n"),
        ] {
            let merged = three_way_merge_text("a\nb\nc\n", branch, parent);
            assert!(matches!(merged, TextMerge::Conflicted(_)), "{branch:?}");
            assert_eq!(keep_both_sides("a\nb\nc\n", branch, parent), None);
        }
        // One place to keep both at, and one to decide.
        assert_eq!(
            keep_both_sides("a\nb\nc\n", "A1\nb\nc\nx\n", "A2\nb\nc\ny\n"),
            None
        );
    }

    #[test]
    fn a_long_marker_run_cannot_multiply_into_memory() {
        // 1 MB of `=` and 2,000 conflicts: 8 GB of markers.
        let run = "=".repeat(1024 * 1024);
        let side = |word: &str| -> String {
            (0..2_000)
                .map(|i| format!("line {i}\n{word} {i}\n"))
                .chain([format!("{run}\n")])
                .collect()
        };
        let base: String = (0..2_000)
            .map(|i| format!("line {i}\n"))
            .chain([format!("{run}\n")])
            .collect();
        assert_eq!(keep_both_sides(&base, &side("mine"), &side("theirs")), None);
    }

    #[test]
    fn a_file_both_sides_created_stays_a_conflict() {
        assert_eq!(keep_both_sides("", "a\n", "b\n"), None);
    }

    #[test]
    fn a_missing_last_newline_does_not_get_in_the_way() {
        assert_eq!(
            keep_both_sides("a", "a\nmine", "a\ntheirs").as_deref(),
            Some("a\nmine\ntheirs")
        );
        assert_eq!(
            keep_both_sides("a\n", "a\nmine", "a\ntheirs\n").as_deref(),
            Some("a\nmine\ntheirs\n")
        );
        assert_eq!(
            keep_both_sides("a\r\nb", "a\r\nb\r\nmine", "a\r\nb\r\ntheirs").as_deref(),
            Some("a\r\nb\r\nmine\r\ntheirs")
        );
    }

    #[test]
    fn marker_lines_in_the_file_are_content() {
        let block = "<<<<<<< ours\nx\n||||||| original\n=======\ny\n>>>>>>> theirs\n";
        let merged = keep_both_sides("a\n", &format!("a\n{block}"), "a\n==============\ntheirs\n");
        assert_eq!(merged, Some(format!("a\n{block}==============\ntheirs\n")));
    }

    /// Keeping both sides never brings back a line one side took out, drops
    /// one it added, or changes the order either side had.
    #[test]
    fn what_a_side_removed_stays_removed() {
        use crate::merge::test_support::{assert_merged, edit, lines, text};
        let mut rng = crate::tree::test_support::Rng(0x70_1D);
        let (mut kept, mut refused) = (0, 0);
        for round in 0..20_000 {
            let base = lines(&mut rng);
            let ours = edit(&mut rng, &base, "ours");
            let theirs = edit(&mut rng, &base, "theirs");
            let (b, o, t) = (
                text(&mut rng, &base),
                text(&mut rng, &ours),
                text(&mut rng, &theirs),
            );
            if let TextMerge::Clean(_) = three_way_merge_text(&b, &o, &t) {
                continue;
            }
            match keep_both_sides(&b, &o, &t) {
                Some(merged) => {
                    let why = format!("round {round}: {b:?} {o:?} {t:?}");
                    assert_merged(&merged, &base, [&ours, &theirs], &why);
                    kept += 1;
                }
                None => refused += 1,
            }
        }
        assert!(kept > 500 && refused > 500, "{kept} {refused}");
    }

    /// When both sides only add, nothing conflicts and every line of either
    /// side is there, in that side's order.
    #[test]
    fn additions_never_conflict_and_never_lose_a_line() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let contains_in_order = |all: &str, side: &str| {
            let mut all = all.lines();
            side.lines().all(|line| all.any(|l| l == line))
        };
        let mut kept = 0;
        for _ in 0..5_000 {
            // Few distinct lines, so that repeats make the diffs ambiguous.
            let base: Vec<u64> = (0..1 + below(6)).map(|_| below(4)).collect();
            let mut add = || {
                let mut side = base.clone();
                for _ in 0..below(4) {
                    let at = below(side.len() as u64 + 1) as usize;
                    side.insert(at, below(6));
                }
                side
            };
            let text = |lines: &[u64]| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            let (branch, parent) = (text(&add()), text(&add()));
            let base = text(&base);
            let merged = match three_way_merge_text(&base, &branch, &parent) {
                TextMerge::Clean(merged) => merged,
                TextMerge::Conflicted(_) => {
                    kept += 1;
                    keep_both_sides(&base, &branch, &parent)
                        .unwrap_or_else(|| panic!("{base:?} {branch:?} {parent:?}"))
                }
            };
            assert!(
                contains_in_order(&merged, &branch),
                "{base:?} {branch:?} {parent:?}"
            );
            assert!(
                contains_in_order(&merged, &parent),
                "{base:?} {branch:?} {parent:?}"
            );
        }
        assert!(kept > 100, "only {kept} conflicts tried");
    }
}
