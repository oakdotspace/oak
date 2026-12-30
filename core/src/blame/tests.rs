use super::*;
use crate::{Blob, FileChange, ManifestEntry, SqliteRepository};

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split_inclusive(|b| *b == b'\n').collect()
}

/// Repeatable pseudo-random numbers.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 33) % bound
    }

    fn file(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..self.below(12) {
            out.extend(
                ["a\n", "b\n", "ab\n", "\n", "long line here\n"][self.below(5) as usize].bytes(),
            );
        }
        if self.below(2) == 0 {
            out.extend(b"ab");
        }
        out
    }
}

#[test]
fn matches_are_ordered_runs_of_equal_lines() {
    let mut random = Random(7);
    for _ in 0..5000 {
        let (old, new) = (random.file(), random.file());
        let (old_lines, new_lines) = (lines(&old), lines(&new));
        let found = matches(&old, &new);
        let (mut old_at, mut new_at) = (0, 0);
        for run in &found {
            assert!(run.len > 0 && run.old >= old_at && run.new >= new_at);
            assert_eq!(
                old_lines[run.old..run.old + run.len],
                new_lines[run.new..run.new + run.len],
                "{:?} {:?}",
                String::from_utf8_lossy(&old),
                String::from_utf8_lossy(&new)
            );
            (old_at, new_at) = (run.old + run.len, run.new + run.len);
        }
        if old == new {
            assert_eq!(
                found.iter().map(|run| run.len).sum::<usize>(),
                new_lines.len()
            );
        }
    }
}

#[test]
fn split_keeps_every_line_once() {
    let segments = [
        Segment {
            start: 10,
            at: 2,
            len: 5,
        },
        Segment {
            start: 30,
            at: 9,
            len: 3,
        },
    ];
    let runs = [
        Match {
            old: 0,
            new: 0,
            len: 3,
        },
        Match {
            old: 7,
            new: 4,
            len: 1,
        },
        Match {
            old: 8,
            new: 6,
            len: 5,
        },
    ];
    let (passed, kept) = split(&segments, &runs);
    let flat = |segments: &[Segment]| -> Vec<(usize, usize)> {
        segments
            .iter()
            .flat_map(|s| (0..s.len).map(move |i| (s.start + i, s.at + i)))
            .collect()
    };
    assert_eq!(
        flat(&passed),
        [(10, 2), (12, 7), (14, 8), (30, 11), (31, 12)]
    );
    assert_eq!(flat(&kept), [(11, 3), (13, 5), (32, 11)]);
}

struct Repo {
    repo: SqliteRepository,
    time: i64,
}

impl Repo {
    fn new() -> Self {
        Repo {
            repo: SqliteRepository::in_memory().unwrap(),
            time: 1_700_000_000,
        }
    }

    /// Commit a tree of `files`. `index` is the recorded changes.
    fn commit(
        &mut self,
        branch: &str,
        parents: [Option<&Commit>; 2],
        message: Option<&str>,
        files: &[(&str, &str)],
        index: Vec<FileChange>,
    ) -> Commit {
        let entries = files
            .iter()
            .map(|(path, text)| ManifestEntry {
                path: path.to_string(),
                blob_hash: self.repo.put_blob(text.as_bytes().to_vec()).unwrap(),
                mode: FileMode::Regular,
            })
            .collect();
        let root = self.repo.put_tree(entries).unwrap();
        self.time += 60;
        let commit = Commit {
            hash: crate::hash_string(&format!("commit {}", self.time)),
            branch_name: branch.to_string(),
            parent_hash: parents[0].map(|c| c.hash.clone()),
            merge_parent_hash: parents[1].map(|c| c.hash.clone()),
            manifest_hash: root,
            author: "a".to_string(),
            message: message.map(str::to_string),
            timestamp: DateTime::from_timestamp(self.time, 0).unwrap(),
            files: index,
        };
        self.repo.store_commit(&commit).unwrap();
        commit
    }

    fn linear(&mut self, parent: Option<&Commit>, text: &str) -> Commit {
        self.commit("work", [parent, None], None, &[("d/f", text)], vec![])
    }

    /// Per line: the commit, or `None`, and whether it is a boundary.
    fn blame(&self, head: &Commit, path: &str, text: &str) -> Vec<(Option<Hash>, bool)> {
        let blame = blame_file(&self.repo, head, path, None, 0..line_count(text.as_bytes()))
            .unwrap()
            .unwrap();
        flat(&blame)
    }
}

fn flat(blame: &Blame) -> Vec<(Option<Hash>, bool)> {
    blame
        .hunks
        .iter()
        .flat_map(|h| std::iter::repeat_n((h.commit.clone(), h.boundary), h.len))
        .collect()
}

fn by(commits: &[&Commit]) -> Vec<(Option<Hash>, bool)> {
    commits
        .iter()
        .map(|c| (Some(c.hash.clone()), false))
        .collect()
}

fn change(path: &str, change_type: ChangeType, old_path: Option<&str>) -> FileChange {
    FileChange {
        path: path.to_string(),
        change_type,
        old_blob_hash: None,
        new_blob_hash: None,
        old_path: old_path.map(str::to_string),
        old_mode: None,
        new_mode: None,
    }
}

#[test]
fn lines_belong_to_the_commit_that_introduced_them() {
    let mut r = Repo::new();
    let a = r.linear(None, "1\n2\n3\n");
    let b = r.linear(Some(&a), "1\nnew\n2\n3\n");
    let c = r.linear(Some(&b), "1\nnew\n2\n3\nend");
    assert_eq!(
        r.blame(&c, "d/f", "1\nnew\n2\n3\nend"),
        by(&[&a, &b, &a, &a, &c])
    );
    let part = blame_file(&r.repo, &c, "d/f", None, 1..3).unwrap().unwrap();
    assert_eq!(flat(&part), by(&[&b, &a]));
    assert_eq!((part.hunks[1].start, part.hunks[1].source_start), (2, 1));
}

#[test]
fn uncommitted_lines_have_no_commit() {
    let mut r = Repo::new();
    let a = r.linear(None, "1\n2\n");
    let blame = blame_file(&r.repo, &a, "d/f", Some(b"1\nx\n2\n"), 0..3)
        .unwrap()
        .unwrap();
    let some = Some(a.hash.clone());
    assert_eq!(
        flat(&blame),
        [(some.clone(), false), (None, false), (some, false)]
    );
    let untracked = blame_file(&r.repo, &a, "other", Some(b"1\n"), 0..1)
        .unwrap()
        .unwrap();
    assert_eq!(flat(&untracked), [(None, false)]);
    assert!(blame_file(&r.repo, &a, "other", None, 0..1)
        .unwrap()
        .is_none());
}

#[test]
fn a_squash_merge_keeps_its_lines_and_a_pull_merge_does_not() {
    let mut r = Repo::new();
    let base = r.commit(
        "main",
        [None, None],
        None,
        &[("f", "1\n2\n3\n4\n5\n")],
        vec![],
    );
    let side = r.commit(
        "side",
        [Some(&base), None],
        None,
        &[("f", "S\n2\n3\n4\n5\n")],
        vec![],
    );
    let squash = r.commit(
        "main",
        [Some(&base), Some(&side)],
        Some("the side work"),
        &[("f", "S\n2\n3\n4\n5\n")],
        vec![],
    );
    let work = r.commit(
        "work",
        [Some(&base), None],
        None,
        &[("f", "1\n2\n3\n4\nW\n")],
        vec![],
    );
    let pulled = r.commit(
        "work",
        [Some(&work), Some(&squash)],
        None,
        &[("f", "S\n2\nmerged\n4\nW\n")],
        vec![],
    );
    assert_eq!(
        r.blame(&squash, "f", "S\n2\n3\n4\n5\n"),
        by(&[&squash, &base, &base, &base, &base])
    );
    assert_eq!(
        r.blame(&pulled, "f", "S\n2\nmerged\n4\nW\n"),
        by(&[&squash, &base, &pulled, &base, &work])
    );
}

/// Branches that pull `main` over and over: whatever way a line came, it
/// belongs to the commit that wrote it.
#[test]
fn lines_keep_their_commit_through_any_number_of_merges() {
    use crate::TextMerge;
    let mut random = Random(11);
    let mut merges = 0;
    for round in 0..150 {
        let mut r = Repo::new();
        let first = "0 0\n0 1\n0 2\n0 3\n0 4\n0 5\n";
        let mut commits = vec![r.commit("main", [None, None], None, &[("d/f", first)], vec![])];
        // Where `main` and the branch are, and the last text both had.
        let mut heads = [(0, first.to_string()), (0, first.to_string())];
        let mut base = first.to_string();
        for _ in 0..12 {
            let number = commits.len();
            let side = random.below(3) as usize;
            let (text, parents) = if side < 2 {
                let mut lines: Vec<String> = heads[side].1.lines().map(str::to_string).collect();
                for i in 0..1 + random.below(2) {
                    let at = random.below(lines.len() as u64 + 1) as usize;
                    if random.below(3) == 0 && at < lines.len() {
                        lines.remove(at);
                    }
                    let at = at.min(lines.len());
                    lines.insert(at, format!("{number} {i}"));
                }
                (lines.join("\n") + "\n", [Some(heads[side].0), None])
            } else {
                let merged = crate::three_way_merge_text(&base, &heads[1].1, &heads[0].1);
                let TextMerge::Clean(text) = merged else {
                    continue;
                };
                merges += 1;
                base = heads[0].1.clone();
                (text, [Some(heads[1].0), Some(heads[0].0)])
            };
            let parents = parents.map(|p| p.map(|p: usize| commits[p].clone()));
            let on_main = side == 0;
            let commit = r.commit(
                if on_main { "main" } else { "work" },
                [parents[0].as_ref(), parents[1].as_ref()],
                on_main.then_some("landed"),
                &[("d/f", &text)],
                vec![],
            );
            commits.push(commit);
            heads[usize::from(!on_main)] = (number, text);
        }
        for (head, text) in &heads {
            let wrote: Vec<&Commit> = text
                .lines()
                .map(|line| &commits[line.split(' ').next().unwrap().parse::<usize>().unwrap()])
                .collect();
            let blame = r.blame(&commits[*head], "d/f", text);
            assert_eq!(blame, by(&wrote), "round {round}:\n{text}");
        }
    }
    assert!(merges > 200, "{merges}");
}

#[test]
fn renames_are_followed_from_records_and_from_content() {
    for recorded in [true, false] {
        let mut r = Repo::new();
        let text = "one\ntwo\nthree\nfour\n";
        let index = |changes| if recorded { changes } else { vec![] };
        let a = r.commit(
            "w",
            [None, None],
            None,
            &[("old", text)],
            index(vec![change("old", ChangeType::Added, None)]),
        );
        let edited = "one\ntwo\nthree\nfour\nfive\n";
        let b = r.commit(
            "w",
            [Some(&a), None],
            None,
            &[("new/f", edited)],
            index(vec![change("new/f", ChangeType::Renamed, Some("old"))]),
        );
        let blame = blame_file(&r.repo, &b, "new/f", None, 0..5)
            .unwrap()
            .unwrap();
        assert_eq!(flat(&blame), by(&[&a, &a, &a, &a, &b]));
        assert_eq!(blame.hunks[0].source_path, "old");
        assert_eq!(blame.hunks[1].source_path, "new/f");
    }
}

#[test]
fn a_recorded_add_is_not_a_rename() {
    let mut r = Repo::new();
    let a = r.commit("w", [None, None], None, &[("old", "1\n")], vec![]);
    let b = r.commit(
        "w",
        [Some(&a), None],
        None,
        &[("new", "1\n")],
        vec![
            change("new", ChangeType::Added, None),
            change("old", ChangeType::Deleted, None),
        ],
    );
    assert_eq!(r.blame(&b, "new", "1\n"), by(&[&b]));
}

#[test]
fn missing_history_is_marked() {
    let mut r = Repo::new();
    let gone = Commit {
        hash: crate::hash_string("gone"),
        ..r.linear(None, "0\n")
    };
    let a = r.linear(Some(&gone), "1\n2\n");
    let b = r.linear(Some(&a), "1\n2\n3\n");
    let at = |c: &Commit, boundary| (Some(c.hash.clone()), boundary);
    assert_eq!(
        r.blame(&b, "d/f", "1\n2\n3\n"),
        [at(&a, true), at(&a, true), at(&b, false)]
    );
    // The parent is stored, its version of the file is not.
    r.repo
        .delete_blob_rows(&[Blob::new(b"1\n2\n".to_vec()).hash])
        .unwrap();
    assert_eq!(
        r.blame(&b, "d/f", "1\n2\n3\n"),
        [at(&b, true), at(&b, true), at(&b, true)]
    );
    // Nor its trees.
    r.repo
        .delete_tree_rows(std::slice::from_ref(&a.manifest_hash))
        .unwrap();
    assert_eq!(r.blame(&b, "d/f", "1\n2\n3\n")[0], at(&b, true));
}

#[test]
fn a_parentless_commit_that_did_not_add_the_file_is_a_boundary() {
    let mut r = Repo::new();
    for (index, boundary) in [
        (vec![change("f", ChangeType::Added, None)], false),
        (vec![change("f", ChangeType::Modified, None)], true),
        (vec![change("g", ChangeType::Modified, None)], true),
        (vec![], false),
    ] {
        let a = r.commit("w", [None, None], None, &[("f", "1\n")], index);
        assert_eq!(r.blame(&a, "f", "1\n"), [(Some(a.hash.clone()), boundary)]);
    }
}

#[test]
fn recorded_changes_shorten_the_walk_but_the_trees_decide() {
    let other = || vec![change("other", ChangeType::Modified, None)];
    let mut r = Repo::new();
    let first = r.commit(
        "w",
        [None, None],
        None,
        &[("d/f", "1\n")],
        vec![change("d/f", ChangeType::Added, None)],
    );
    let mut head = first.clone();
    for n in 0..200 {
        let text = n.to_string();
        head = r.commit(
            "w",
            [Some(&head), None],
            None,
            &[("d/f", "1\n"), ("other", &text)],
            other(),
        );
    }
    let before = r.repo.tree_read_count();
    assert_eq!(r.blame(&head, "d/f", "1\n"), by(&[&first]));
    assert!(r.repo.tree_read_count() - before < 10);

    // A change the record leaves out is still found.
    let silent = r.commit(
        "w",
        [Some(&head), None],
        None,
        &[("d/f", "1\n2\n")],
        other(),
    );
    let mut head = silent.clone();
    for n in 0..5 {
        let text = n.to_string();
        head = r.commit(
            "w",
            [Some(&head), None],
            None,
            &[("d/f", "1\n2\n"), ("other", &text)],
            other(),
        );
    }
    assert_eq!(r.blame(&head, "d/f", "1\n2\n"), by(&[&first, &silent]));
}

#[test]
fn unrecorded_history_reads_only_the_trees_on_the_path() {
    let mut r = Repo::new();
    let mut head = r.commit(
        "w",
        [None, None],
        None,
        &[("a/b/c/f", "1\n"), ("z/g", "0")],
        vec![],
    );
    let first = head.clone();
    for n in 0..100 {
        let text = n.to_string();
        head = r.commit(
            "w",
            [Some(&head), None],
            None,
            &[("a/b/c/f", "1\n"), ("z/g", &text)],
            vec![],
        );
    }
    let before = r.repo.tree_read_count();
    assert_eq!(r.blame(&head, "a/b/c/f", "1\n"), by(&[&first]));
    // The root once per commit; `a` is shared throughout.
    assert!(r.repo.tree_read_count() - before <= 105);
}

#[test]
fn tree_entries_are_found_by_name_in_any_order() {
    let r = Repo::new();
    let names = ["a", "a-b", "a.b", "ab", "b", "c c", "é", "zz"];
    let files: Vec<ManifestEntry> = names
        .iter()
        .flat_map(|name| [name.to_string(), format!("dir-{name}/{name}")])
        .map(|path| ManifestEntry {
            path,
            blob_hash: crate::hash_string("x"),
            mode: FileMode::Executable,
        })
        .collect();
    let root = r.repo.put_tree(files).unwrap();
    let tree = r.repo.get_tree(&root).unwrap().unwrap();
    for entry in &tree.entries {
        let found = r
            .repo
            .get_tree_entry(&root, &entry.name)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            (found.hash, found.kind, found.mode),
            (entry.hash.clone(), entry.kind, entry.mode)
        );
    }
    for absent in ["", "0", "aa", "blob", "regular", "zzz", &"x".repeat(64)] {
        assert!(matches!(
            r.repo.get_tree_entry(&root, absent).unwrap(),
            Some(None)
        ));
    }
    assert!(r
        .repo
        .get_tree_entry(&crate::hash_string("no"), "a")
        .unwrap()
        .is_none());
    assert!(matches!(
        r.repo.get_tree_entry(&Tree::empty_hash(), "a").unwrap(),
        Some(None)
    ));
}

/// Follows lines, fetching from `kept` what was deleted from the store.
struct Follower<'a> {
    repo: &'a SqliteRepository,
    kept: Vec<&'a str>,
    fetches: Vec<usize>,
    limit: usize,
    seen: Vec<LineChange>,
}

impl LineVisitor for Follower<'_> {
    fn fetch(&mut self, blobs: &[Hash]) {
        self.fetches.push(blobs.len());
        for text in &self.kept {
            let blob = Blob::new(text.as_bytes().to_vec());
            if blobs.contains(&blob.hash) {
                self.repo.put_blob(blob.content).unwrap();
            }
        }
    }

    fn visit(&mut self, change: LineChange) -> bool {
        self.seen.push(change);
        self.seen.len() < self.limit
    }
}

fn follow<'a>(
    r: &'a Repo,
    head: &Commit,
    path: &str,
    working: Option<&str>,
    range: Range<usize>,
    kept: Vec<&'a str>,
    limit: usize,
) -> Follower<'a> {
    let mut follower = Follower {
        repo: &r.repo,
        kept,
        fetches: Vec::new(),
        limit,
        seen: Vec::new(),
    };
    let working = working.map(str::as_bytes);
    assert!(line_history(&r.repo, head, path, working, range, &mut follower).unwrap());
    follower
}

fn commits(follower: &Follower) -> Vec<Option<Hash>> {
    follower
        .seen
        .iter()
        .map(|s| s.commit.as_ref().map(|c| c.hash.clone()))
        .collect()
}

fn hashes(commits: &[&Commit]) -> Vec<Option<Hash>> {
    commits.iter().map(|c| Some(c.hash.clone())).collect()
}

#[test]
fn a_line_is_followed_through_every_change_to_it() {
    let mut r = Repo::new();
    let a = r.linear(None, "fn main() {\n    let ttl = 60;\n}\n");
    let b = r.linear(Some(&a), "use x;\nfn main() {\n    let ttl = 60;\n}\n");
    let c = r.linear(Some(&b), "use x;\nfn main() {\n    let ttl = 30;\n}\n");
    // Wrapped in a block, with new lines around it.
    let d_text =
        "use x;\nfn main() {\n    if short {\n        let ttl = 30;\n        go();\n    }\n}\n";
    let d = r.linear(Some(&c), d_text);
    let found = follow(&r, &d, "d/f", None, 3..4, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&d, &c, &a]));
    assert_eq!(found.seen[1].lines, [(2, "    let ttl = 30;".to_string())]);
    assert_eq!(found.seen[2].lines, [(1, "    let ttl = 60;".to_string())]);
    // A line that replaced nothing starts where it was added.
    let found = follow(&r, &d, "d/f", None, 4..5, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&d]));
    // The walk ends when told to.
    let found = follow(&r, &d, "d/f", None, 3..4, vec![], 2);
    assert_eq!(commits(&found), hashes(&[&d, &c]));
    // An edit that isn't committed comes first.
    let working = d_text.replace("30", "15");
    let found = follow(&r, &d, "d/f", Some(&working), 3..4, vec![], 10);
    let mut expected = hashes(&[&d, &c, &a]);
    expected.insert(0, None);
    assert_eq!(commits(&found), expected);
}

#[test]
fn a_moved_line_is_followed() {
    let mut r = Repo::new();
    let filler = "one\ntwo\nthree\nfour\n";
    let line = "the_line_to_follow();\n";
    let a = r.linear(None, &format!("{line}{filler}"));
    let b = r.linear(Some(&a), &format!("{filler}{line}"));
    let found = follow(&r, &b, "d/f", None, 4..5, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&b, &a]));
}

#[test]
fn unrelated_replacements_end_the_trail() {
    let mut r = Repo::new();
    let a = r.linear(None, "a\nprintln!(\"hello there\");\nz\n");
    let b = r.linear(Some(&a), "a\nlet config = load(path)?;\nz\n");
    let found = follow(&r, &b, "d/f", None, 1..2, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&b]));
}

/// After `oak pull`, the commits in between are stored with their recorded
/// changes, without trees or content.
#[test]
fn versions_that_are_not_stored_are_fetched() {
    let mut r = Repo::new();
    let texts: Vec<String> = (0..12).map(|n| format!("top\nlet ttl = {n};\n")).collect();
    let mut chain: Vec<Commit> = Vec::new();
    for (n, text) in texts.iter().enumerate() {
        let path = if n < 3 { "old" } else { "new" };
        let mut index = change(path, ChangeType::Modified, (n == 3).then_some("old"));
        match n {
            0 => index.change_type = ChangeType::Added,
            _ => index.old_blob_hash = Some(crate::Blob::new(texts[n - 1].clone().into()).hash),
        }
        if n == 3 {
            index.change_type = ChangeType::Renamed;
        }
        let parent = chain.last().cloned();
        let main = Some("task");
        chain.push(r.commit(
            "main",
            [parent.as_ref(), None],
            main,
            &[(path, text)],
            vec![index],
        ));
        // A commit that leaves the file alone.
        let parent = chain.last().cloned();
        let other = vec![change("other", ChangeType::Modified, None)];
        chain.push(r.commit(
            "main",
            [parent.as_ref(), None],
            main,
            &[(path, text)],
            other,
        ));
    }
    let head = chain.last().unwrap().clone();
    let gone: Vec<Hash> = texts[..11]
        .iter()
        .map(|text| Blob::new(text.clone().into()).hash)
        .collect();
    r.repo.delete_blob_rows(&gone).unwrap();
    let trees: Vec<Hash> = chain[..chain.len() - 2]
        .iter()
        .map(|commit| commit.manifest_hash.clone())
        .collect();
    r.repo.delete_tree_rows(&trees).unwrap();

    // Nothing to be had: the last change is all there is, and unproven.
    let found = follow(&r, &head, "new", None, 1..2, vec![], 100);
    assert_eq!(found.seen.len(), 1);
    assert!(found.seen[0].boundary);
    let kept = texts.iter().map(String::as_str).collect();
    let found = follow(&r, &head, "new", None, 1..2, kept, 100);
    let expected: Vec<&Commit> = chain.iter().step_by(2).rev().collect();
    assert_eq!(commits(&found), hashes(&expected));
    assert!(found.seen.iter().all(|s| !s.boundary));
    assert_eq!(found.seen.last().unwrap().path, "old");
    // Several versions at a time.
    assert_eq!(found.fetches, [8, 3]);
}

#[test]
fn lines_moved_from_another_file_are_followed() {
    let mut r = Repo::new();
    let body =
        "fn helper(input: &str) {\n    let ttl = lookup(input);\n    store(ttl, input);\n}\n";
    let rest = "fn main() {\n    helper(\"x\");\n}\n";
    let both = format!("{rest}{body}");
    let a = r.commit(
        "w",
        [None, None],
        None,
        &[("a.rs", &both), ("n.md", &both)],
        vec![],
    );
    let moved = [("a.rs", rest), ("b.rs", body), ("n.md", "")];
    let b = r.commit("w", [Some(&a), None], None, &moved, vec![]);
    let found = follow(&r, &b, "b.rs", None, 1..2, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&b, &a]));
    assert_eq!(found.seen[1].path, "a.rs");
    assert_eq!(found.seen[1].lines[0].0, 4);
    // The first line has changed, but those around it have not.
    let public = format!("pub {body}");
    let moved = [("a.rs", rest), ("b.rs", public.as_str())];
    let c = r.commit("w", [Some(&a), None], None, &moved, vec![]);
    let found = follow(&r, &c, "b.rs", None, 0..1, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&c, &a]));
    // Copied code starts at the copy, and so does code in a file of another
    // type.
    let copied = [("a.rs", both.as_str()), ("b.rs", body), ("n.md", "")];
    let d = r.commit("w", [Some(&a), None], None, &copied, vec![]);
    let found = follow(&r, &d, "b.rs", None, 1..2, vec![], 10);
    assert_eq!(commits(&found), hashes(&[&d]));
}
