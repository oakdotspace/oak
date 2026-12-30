//! `oak show`, git's ways of naming commits, and the other first guesses
//! that used to be refused.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn oak(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("USER", "tester")
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("oak binary should run")
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = oak(dir, args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    String::from_utf8(out.stdout).unwrap()
}

fn refused(dir: &Path, args: &[&str]) -> String {
    let out = oak(dir, args);
    assert_eq!(out.status.code(), Some(2), "{args:?}");
    String::from_utf8(out.stderr).unwrap()
}

/// Three commits on `work`, each its own `a.txt`, the last also adding
/// `src/b.txt`. Returns the hashes, oldest first.
fn repo() -> (tempfile::TempDir, Vec<String>) {
    let temp = tempfile::TempDir::new().unwrap();
    let dir = temp.path();
    ok(dir, &["init", "."]);
    ok(dir, &["switch", "-c", "work"]);
    std::fs::create_dir(dir.join("src")).unwrap();
    let mut hashes = Vec::new();
    for text in ["one\n", "two\n", "three\n"] {
        std::fs::write(dir.join("a.txt"), text).unwrap();
        if text == "three\n" {
            std::fs::write(dir.join("src/b.txt"), "b\n").unwrap();
        }
        ok(dir, &["commit"]);
        hashes.push(ok(dir, &["hash"]).trim().to_string());
    }
    (temp, hashes)
}

#[test]
fn shows_a_commit_and_what_it_changed() {
    let (temp, hashes) = repo();
    let dir = temp.path();
    let head = ok(dir, &["show"]);
    assert!(head.starts_with(&hashes[2]), "{head}");
    assert!(head.contains("M a.txt  +1 -1\n"), "{head}");
    assert!(head.contains("A src/b.txt  +1 -0\n"), "{head}");
    assert!(
        head.contains("oak show"),
        "names the way to the hunks: {head}"
    );
    for same in ["HEAD", "work", &hashes[2], &hashes[2][..8]] {
        assert_eq!(ok(dir, &["show", same]), head, "{same}");
    }

    let printed = ok(dir, &["show", "--print"]);
    assert!(printed.starts_with(&hashes[2]), "{printed}");
    assert!(printed.contains("-two\n+three\n"), "{printed}");

    let one_file = ok(dir, &["show", "HEAD", "src", "--name-only"]);
    assert!(one_file.ends_with("\nsrc/b.txt\n"), "{one_file}");
    assert!(!one_file.contains("a.txt"), "{one_file}");

    // The first commit adds everything.
    let first = ok(dir, &["show", &hashes[0], "--stat"]);
    assert!(first.contains("A a.txt  +1 -0\n"), "{first}");
}

#[test]
fn json_carries_the_commit_and_its_changes() {
    let (temp, hashes) = repo();
    let show = |args: &[&str]| -> Value {
        serde_json::from_str(&ok(temp.path(), args)).expect("one JSON document")
    };
    let doc = show(&["show", "HEAD~1", "--json", "--hunks"]);
    assert_eq!(doc["kind"], "show");
    assert_eq!(doc["commit"]["hash"], hashes[1].as_str());
    assert_eq!(doc["commit"]["parent"], hashes[0].as_str());
    assert_eq!(doc["commit"]["branch"], "work");
    assert_eq!(doc["changed_file_count"], 1);
    let patch = doc["changed_files"][0]["patch"].as_str().unwrap();
    assert!(patch.contains("-one\n+two"), "{patch}");

    let first = show(&["show", &hashes[0], "--json"]);
    assert_eq!(first["commit"]["hash"], hashes[0].as_str());
    assert_eq!(first["changed_files"][0]["status"], "added");
}

#[test]
fn prints_a_file_as_a_commit_has_it() {
    let (temp, hashes) = repo();
    let dir = temp.path();
    assert_eq!(ok(dir, &["show", "HEAD:a.txt"]), "three\n");
    assert_eq!(ok(dir, &["show", ":src/b.txt"]), "b\n");
    let old = format!("{}:a.txt", &hashes[0][..8]);
    assert_eq!(ok(dir, &["show", &old]), "one\n");
    let err = refused(dir, &["show", "HEAD~1:src/b.txt"]);
    assert!(err.contains("is not a file in commit"), "{err}");
}

#[test]
fn names_commits_the_way_git_does() {
    let (temp, hashes) = repo();
    let dir = temp.path();
    for back in ["HEAD~2", "HEAD^^", "work~2", &format!("{}^", &hashes[1])] {
        let shown = ok(dir, &["show", back]);
        assert!(shown.starts_with(&hashes[0]), "{back}: {shown}");
    }
    let two = ok(dir, &["diff", &hashes[0], &hashes[2], "--print"]);
    assert!(two.contains("-one\n+three\n"), "{two}");
    for range in ["work~2..work", "HEAD~2..", "HEAD~2..HEAD"] {
        assert_eq!(ok(dir, &["diff", range, "--print"]), two, "{range}");
    }
    // Only the third commit's change, and only under src/.
    let limited = ok(dir, &["diff", "work^..work", "src", "--name-only"]);
    assert_eq!(limited, "src/b.txt\n");

    let whole = ok(dir, &["diff", "main...work", "--name-only"]);
    assert_eq!(whole, ok(dir, &["diff", "work", "--name-only"]));

    // A file whose name has two dots is still a file.
    std::fs::write(dir.join("v1..v2"), "x\n").unwrap();
    assert_eq!(ok(dir, &["diff", "v1..v2", "--name-only"]), "v1..v2\n");

    for wrong in ["nosuch", "HEAD~9", "deadbeef"] {
        let out = oak(dir, &["show", wrong]);
        assert!(!out.status.success(), "{wrong}");
        assert!(out.stdout.is_empty(), "{wrong}");
    }
}

#[test]
fn branch_show_means_the_current_branch() {
    let (temp, _) = repo();
    let dir = temp.path();
    assert_eq!(
        ok(dir, &["branch", "show"]),
        ok(dir, &["branch", "show", "work"])
    );
}
