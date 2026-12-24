//! `oak blame` against the real binary.
use std::path::Path;
use std::process::{Command, Output};

pub(crate) struct Fixture {
    dir: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let fixture = Fixture {
            dir: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        };
        fixture.ok(&["init"]);
        fixture
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn write(&self, path: &str, text: impl AsRef<[u8]>) {
        let path = self.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub(crate) fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(args)
            .current_dir(dir)
            .env("HOME", self.home.path())
            .env("USER", "tester")
            .env("OAK_NO_UPDATE_CHECK", "1")
            // Nothing may be fetched.
            .env("OAK_REMOTE", "http://127.0.0.1:1")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    pub(crate) fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.path(), args)
    }

    pub(crate) fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub(crate) fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    pub(crate) fn refused(&self, args: &[&str]) -> (i32, String) {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} succeeded");
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (
            out.status.code().unwrap(),
            doc["error"]["message"].as_str().unwrap().to_string(),
        )
    }

    pub(crate) fn commit(&self, path: &str, text: &str) -> String {
        self.write(path, text);
        self.ok(&["commit"]);
        self.ok(&["hash"]).trim().to_string()
    }
}

/// The first column of each line.
fn column(text: &str) -> Vec<&str> {
    text.lines().map(|l| l.split(' ').next().unwrap()).collect()
}

#[test]
fn lines_show_commit_author_date_number_and_text() {
    let f = Fixture::new();
    let a = f.commit("src/f.txt", "one\ntwo\n");
    let b = f.commit("src/f.txt", "one\nnew\ntwo\n");
    let text = f.ok(&["blame", "src/f.txt"]);
    assert_eq!(column(&text), [&a[..8], &b[..8], &a[..8]], "{text}");
    let line = text.lines().nth(1).unwrap();
    let shape = regex::Regex::new(r"^[0-9a-f]{8} \(\d{4}-\d\d-\d\d \d\d:\d\d 2\) new$").unwrap();
    assert!(shape.is_match(line), "{line}");

    // Paths are relative to the folder the command runs in.
    let out = f.run_in(&f.path().join("src"), &["blame", "f.txt"]);
    assert_eq!(String::from_utf8(out.stdout).unwrap(), text);

    for rev in [&a[..], &a[..10]] {
        let old = f.ok(&["blame", "src/f.txt", "--rev", rev]);
        assert_eq!(column(&old), [&a[..8], &a[..8]]);
    }
    assert_eq!(
        f.refused(&["blame", "src/f.txt", "--rev", "zzzz", "--json"])
            .0,
        1
    );
}

#[test]
fn uncommitted_lines_are_marked() {
    let f = Fixture::new();
    let a = f.commit("f.txt", "one\ntwo\n");
    f.write("f.txt", "one\nmine\ntwo\n");
    let text = f.ok(&["blame", "f.txt"]);
    assert_eq!(column(&text), [&a[..8], "00000000", &a[..8]]);
    assert!(text.lines().nth(1).unwrap().contains("(Not committed"));
    let json = f.json(&["blame", "f.txt", "--json"]);
    assert_eq!(json["working_tree_modified"], true);
    assert_eq!(json["hunks"][1]["commit"], serde_json::Value::Null);
    // A commit's version has no uncommitted lines.
    assert_eq!(column(&f.ok(&["blame", "f.txt", "--rev", "HEAD"])).len(), 2);
    // Nor does a file deleted from disk, which is shown as committed.
    std::fs::remove_file(f.path().join("f.txt")).unwrap();
    assert_eq!(column(&f.ok(&["blame", "f.txt"])), [&a[..8], &a[..8]]);
    f.write("new.txt", "x\n");
    assert_eq!(column(&f.ok(&["blame", "new.txt"])), ["00000000"]);
}

#[test]
fn a_renamed_file_keeps_its_lines() {
    let f = Fixture::new();
    let a = f.commit("old.txt", "one\ntwo\nthree\n");
    std::fs::remove_file(f.path().join("old.txt")).unwrap();
    let b = f.commit("dir/new.txt", "one\ntwo\nthree\nfour\n");
    let text = f.ok(&["blame", "dir/new.txt"]);
    assert_eq!(column(&text), [&a[..8], &a[..8], &a[..8], &b[..8]]);
    assert!(text.lines().next().unwrap().contains(" old.txt "), "{text}");
    let json = f.json(&["blame", "dir/new.txt", "--json"]);
    assert_eq!(json["hunks"][0]["source_path"], "old.txt");
}

#[test]
fn line_ranges_select_and_validate() {
    let f = Fixture::new();
    f.commit("f.txt", "1\n2\n3\n4\n");
    for (range, expected) in [
        ("2,3", vec!["2", "3"]),
        ("2,+1", vec!["2"]),
        ("3", vec!["3", "4"]),
        (",1", vec!["1"]),
    ] {
        let text = f.ok(&["blame", "f.txt", "-L", range]);
        let last: Vec<&str> = text
            .lines()
            .map(|l| l.rsplit(' ').next().unwrap())
            .collect();
        assert_eq!(last, expected, "{range}");
    }
    for range in ["5,6", "3,2", "0,1", "x"] {
        let (code, message) = f.refused(&["blame", "f.txt", "-L", range, "--json"]);
        assert_eq!(code, 2, "{range}: {message}");
    }
}

#[test]
fn json_is_one_bounded_document() {
    let f = Fixture::new();
    let text: String = (0..2500).map(|n| format!("line {n}\n")).collect();
    let a = f.commit("a file.txt", &text);
    let json = f.json(&["blame", "a file.txt", "--json"]);
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["kind"], "blame");
    assert_eq!(json["path"], "a file.txt");
    assert_eq!(json["commit"], a);
    assert_eq!(json["total_lines"], 2500);
    assert_eq!(
        (&json["start_line"], &json["end_line"]),
        (&1.into(), &2000.into())
    );
    assert_eq!(json["truncated"], true);
    assert_eq!(json["history_incomplete"], false);
    assert_eq!(json["commits"][0]["hash"], a);
    assert_eq!(json["commits"][0]["author"], "");
    assert_eq!(json["hunks"][0]["line_count"], 2000);
    assert_eq!(json["hunks"][0]["lines"][1999], "line 1999");
    assert_eq!(
        json["recommended_next_commands"][0],
        "oak blame 'a file.txt' -L 2001,2500 --json"
    );
    let rest = f.json(&["blame", "a file.txt", "-L", "2001,2500", "--json"]);
    assert_eq!(rest["truncated"], false);
    assert_eq!(rest["hunks"][0]["lines"][499], "line 2499");
    // Text without --json is whole.
    assert_eq!(f.ok(&["blame", "a file.txt"]).lines().count(), 2500);

    f.commit("wide.txt", &format!("{}\n{}\n", "é".repeat(400_000), "x"));
    let wide = f.json(&["blame", "wide.txt", "--json"]);
    assert_eq!(wide["text_truncated"], true);
    assert_eq!(wide["end_line"], 1);

    f.commit("empty.txt", "");
    let empty = f.json(&["blame", "empty.txt", "--json"]);
    assert_eq!(
        (&empty["total_lines"], &empty["start_line"]),
        (&0.into(), &0.into())
    );
    assert_eq!(f.ok(&["blame", "empty.txt"]), "");
}

#[test]
fn files_that_cannot_be_blamed_are_refused() {
    let f = Fixture::new();
    f.commit("dir/f.txt", "1\n");
    f.write("bin", b"a\0b\n");
    f.ok(&["commit"]);
    for (path, reason) in [
        ("bin", "binary"),
        ("missing.txt", "not a file in commit"),
        ("missing/dir.txt", "not a file in commit"),
        ("dir", "not a regular file"),
        (".", "not a regular file"),
    ] {
        let (code, message) = f.refused(&["blame", path, "--json"]);
        assert_eq!(code, 2, "{path}: {message}");
        assert!(message.contains(reason), "{path}: {message}");
    }
}

/// What a shallow clone stores: commits with the parent's row missing.
#[test]
fn lines_older_than_local_history_are_marked() {
    let f = Fixture::new();
    let a = f.commit("f.txt", "one\n");
    let b = f.commit("f.txt", "one\ntwo\n");
    let c = f.commit("f.txt", "one\ntwo\nthree\n");
    let db = rusqlite::Connection::open(f.path().join(".oak/oak.db")).unwrap();
    db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    db.execute("DELETE FROM commit_files WHERE commit_hash = ?1", [&a])
        .unwrap();
    db.execute("DELETE FROM commits WHERE hash = ?1", [&a])
        .unwrap();
    drop(db);
    let out = f.run(&["blame", "f.txt"]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let boundary = format!("^{}", &b[..8]);
    assert_eq!(
        column(&text),
        [boundary.as_str(), boundary.as_str(), ""],
        "{text}"
    );
    assert!(text
        .lines()
        .nth(2)
        .unwrap()
        .starts_with(&format!(" {}", &c[..8])));
    let hint = String::from_utf8(out.stderr).unwrap();
    assert!(hint.contains("--shallow"), "{hint}");
    let json = f.json(&["blame", "f.txt", "--json"]);
    assert_eq!(json["history_incomplete"], true);
    assert_eq!(json["hunks"][0]["boundary"], true);
    assert_eq!(json["hunks"][1]["boundary"], false);
}
