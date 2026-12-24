//! `oak why` against the real binary.
use crate::blame::Fixture;
use serde_json::Value;

const V1: &str = "fn main() {\n    let ttl = 60;\n}\n";
const V2: &str = "fn main() {\n    let ttl = 30;\n}\n";
const V3: &str = "// Sessions\nfn main() {\n    let ttl = 30 * MINUTE;\n}\n";

/// `main` with a commit per task, as the server writes them.
fn describe(f: &Fixture, hash: &str, text: &str) {
    let db = rusqlite::Connection::open(f.path().join(".oak/oak.db")).unwrap();
    let changed = db
        .execute(
            "UPDATE commits SET branch_name = 'main', message = ?2, author = 'ana' WHERE hash = ?1",
            [hash, text],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

fn column(json: &Value, name: &str) -> Vec<Value> {
    json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task[name].clone())
        .collect()
}

#[test]
fn every_task_that_changed_the_line_is_shown() {
    let f = Fixture::new();
    let a = f.commit("src/auth.rs", V1);
    let b = f.commit("src/auth.rs", V2);
    let c = f.commit("src/auth.rs", V3);
    describe(&f, &a, "Add sign-in\n\nSessions last an hour.");
    describe(&f, &b, "Shorten sessions\n\nAn hour was too long.");
    describe(&f, &c, "Name the unit");

    let json = f.json(&["why", "src/auth.rs:3", "--json"]);
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["kind"], "why");
    assert_eq!(json["path"], "src/auth.rs");
    assert_eq!(json["commit"], c);
    assert_eq!(json["lines"][0]["line"], 3);
    assert_eq!(json["lines"][0]["text"], "    let ttl = 30 * MINUTE;");
    assert_eq!(column(&json, "commit"), [&c[..], &b[..], &a[..]]);
    assert_eq!(json["tasks"][1]["author"], "ana");
    assert_eq!(
        json["tasks"][1]["description"],
        "Shorten sessions\n\nAn hour was too long."
    );
    assert_eq!(json["tasks"][2]["lines"][0]["line"], 2);
    assert_eq!(json["tasks"][2]["lines"][0]["text"], "    let ttl = 60;");
    assert_eq!(json["truncated"], false);
    assert_eq!(json["history_incomplete"], false);

    let text = f.ok(&["why", "src/auth.rs:3"]);
    for part in [
        "src/auth.rs\n3     let ttl = 30 * MINUTE;\n",
        " ana\n",
        "  An hour was too long.\n",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    // Paths are relative to the folder the command runs in.
    let out = f.run_in(&f.path().join("src"), &["why", "auth.rs:3"]);
    assert_eq!(String::from_utf8(out.stdout).unwrap(), text);

    let first = f.json(&["why", "src/auth.rs:3", "-n", "1", "--json"]);
    assert_eq!(column(&first, "commit"), [&c[..]]);
    assert_eq!(first["truncated"], true);
    let next = first["recommended_next_commands"][0].as_str().unwrap();
    assert_eq!(next, "oak why src/auth.rs:3 -n 2 --json");
    // Exactly as many as asked for is not cut short.
    let all = f.json(&["why", "src/auth.rs:3", "-n", "3", "--json"]);
    assert_eq!(all["truncated"], false);
}

/// A branch's checkpoints and uncommitted edits are one task, described by
/// the branch.
#[test]
fn an_unmerged_branch_is_one_task() {
    let f = Fixture::new();
    let a = f.commit("auth.rs", V1);
    describe(&f, &a, "Add sign-in");
    f.ok(&["switch", "-c", "shorter"]);
    f.ok(&["desc", "Shorten sessions"]);
    f.commit("auth.rs", V2);
    let c = f.commit("auth.rs", V3);
    let json = f.json(&["why", "auth.rs:3", "--json"]);
    assert_eq!(column(&json, "commit"), [&c[..], &a[..]]);
    assert_eq!(column(&json, "branch"), ["shorter", "main"]);
    assert_eq!(
        column(&json, "description"),
        ["Shorten sessions", "Add sign-in"]
    );

    f.write("auth.rs", V3.replace("30", "20"));
    let json = f.json(&["why", "auth.rs:3", "--json"]);
    assert_eq!(column(&json, "commit"), [Value::Null, a.into()]);
    assert_eq!(json["tasks"][0]["description"], "Shorten sessions");
    assert!(f
        .ok(&["why", "auth.rs:3"])
        .contains("Not committed (shorter)"));
}

#[test]
fn questions_that_make_no_sense_are_refused() {
    let f = Fixture::new();
    f.commit("f.txt", "1\n");
    f.write("bin", b"a\0b\n");
    f.ok(&["commit"]);
    for (target, reason) in [
        ("f.txt", "name a line"),
        ("f.txt:9", "no line 9"),
        ("bin:1", "binary"),
        ("missing.txt:1", "not a file in commit"),
        (".:1", "not a regular file"),
    ] {
        let (code, message) = f.refused(&["why", target, "--json"]);
        assert_eq!(code, 2, "{target}: {message}");
        assert!(message.contains(reason), "{target}: {message}");
    }
}

#[test]
fn history_that_is_not_stored_is_said_to_be_missing() {
    let f = Fixture::new();
    let a = f.commit("auth.rs", V1);
    let b = f.commit("auth.rs", V2);
    f.commit("auth.rs", V3);
    let db = rusqlite::Connection::open(f.path().join(".oak/oak.db")).unwrap();
    db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    db.execute("DELETE FROM commit_files WHERE commit_hash = ?1", [&a])
        .unwrap();
    db.execute("DELETE FROM commits WHERE hash = ?1", [&a])
        .unwrap();
    drop(db);
    describe(&f, &b, "Shorten sessions");
    let json = f.json(&["why", "auth.rs:3", "--json"]);
    assert_eq!(json["history_incomplete"], true);
    // `b` may only have passed the line on.
    assert_eq!(json["tasks"].as_array().unwrap().len(), 1);
    let out = f.run(&["why", "auth.rs:3"]);
    let hint = String::from_utf8(out.stderr).unwrap();
    assert!(hint.contains("oak pull"), "{hint}");
}
