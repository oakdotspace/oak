//! Git habits and typos get the Oak way, and nothing pretends to have worked.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("USER", "tester")
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .stdin(std::process::Stdio::null());
    command
}

fn oak(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().expect("oak binary should run")
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = oak(dir, args);
    assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    String::from_utf8(out.stdout).unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A command that must exit 2 with one line on stderr: that line.
fn refusal(dir: &Path, args: &[&str]) -> String {
    let out = oak(dir, args);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
    assert!(out.stdout.is_empty(), "{args:?}");
    assert_eq!(err.trim().lines().count(), 1, "{args:?}: {err}");
    err
}

fn error_document(dir: &Path, args: &[&str]) -> Value {
    let out = oak(dir, args);
    assert!(!out.status.success(), "{args:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    doc["error"].clone()
}

/// Three commits of `a.txt` (one, two, three), and `gone.txt`, which only
/// the first commit holds.
fn repo() -> tempfile::TempDir {
    let temp = tempfile::TempDir::new().unwrap();
    let dir = temp.path();
    ok(dir, &["init", "."]);
    std::fs::write(dir.join("gone.txt"), "gone\n").unwrap();
    for text in ["one\n", "two\n", "three\n"] {
        std::fs::write(dir.join("a.txt"), text).unwrap();
        ok(dir, &["commit"]);
        let _ = std::fs::remove_file(dir.join("gone.txt"));
    }
    temp
}

#[test]
fn git_verbs_and_flags_name_the_oak_way() {
    let temp = tempfile::TempDir::new().unwrap();
    for (args, expected, next) in [
        (&["add", "."][..], "no staging area", Some("oak commit")),
        (&["stash"], "oak switch -c", Some("oak commit")),
        (&["rebase", "main"], "oak pull", Some("oak pull")),
        (&["show", "HEAD"], "oak diff OLD NEW", None),
        (&["tag", "v1"], "oak mark", Some("oak mark --help")),
        (
            &["remote", "-v"],
            "oak auth status",
            Some("oak auth status --json"),
        ),
        (&["checkout", "main"], "oak switch NAME", None),
        (
            &["checkout", "-b", "x y"],
            "oak switch NAME",
            Some("oak switch -c 'x y'"),
        ),
        (
            &["checkout", "--", "a.txt"],
            "oak restore PATH",
            Some("oak restore -- a.txt"),
        ),
        (&["commit", "-am", "msg"], "oak desc", Some("oak commit")),
        (&["commit", "--amend"], "aren't rewritten", None),
        (&["commit", "--allow-empty"], "no empty commits", None),
        (
            &["push", "-u", "origin", "x"],
            "publishes the current branch",
            Some("oak push"),
        ),
        (
            &["push", "origin", "main"],
            "publishes the current branch",
            Some("oak push"),
        ),
        (&["pull", "--rebase"], "never rebases", Some("oak pull")),
        (
            &["pull", "origin", "main"],
            "no remote or branch name",
            Some("oak pull"),
        ),
        (
            &["fetch", "origin"],
            "refreshes the local copy of main",
            Some("oak fetch"),
        ),
        (
            &["diff", "--staged"],
            "no staging area",
            Some("oak diff --print"),
        ),
        (&["reset", "--hard"], "discards uncommitted changes", None),
        (
            &["reset", "--hard", "HEAD~1"],
            "never moves the branch",
            None,
        ),
        (&["restore", "--staged", "a"], "no staging area", None),
        (
            &["merge", "--abort"],
            "oak pull --abort",
            Some("oak pull --abort"),
        ),
        (&["clone", "--depth", "1", "a/b"], "--shallow", None),
        (&["branch", "-d", "x"], "oak close", Some("oak close x")),
        (
            &["branch", "-m", "x", "y"],
            "rename",
            Some("oak branch rename x y"),
        ),
        (
            &["branch", "-a"],
            "--remote",
            Some("oak branch list --remote"),
        ),
        (&["branch", "x"], "oak switch -c x", None),
    ] {
        let err = refusal(temp.path(), args);
        assert!(err.contains(expected), "{args:?}: {err}");

        // `--json` first, so it is before any `--`.
        let mut json = vec![args[0], "--json"];
        json.extend(&args[1..]);
        let error = error_document(temp.path(), &json);
        assert_eq!(error["code"], "invalid_argument", "{args:?}");
        assert!(
            error["message"].as_str().unwrap().contains(expected),
            "{args:?}: {error}"
        );
        assert_eq!(
            error["recommended_next_commands"],
            serde_json::json!(Vec::from_iter(next)),
            "{args:?}"
        );
    }
}

#[test]
fn typo_tips_leave_out_hidden_names_and_the_double_dash() {
    let temp = tempfile::TempDir::new().unwrap();
    let run = |args: &[&str]| {
        let out = oak(temp.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        stderr(&out)
    };
    // `team` is a hidden old name of `group`.
    let err = run(&["teams"]);
    assert!(err.contains("unrecognized subcommand"), "{err}");
    assert!(!err.contains("'team'"), "{err}");
    assert!(run(&["psuh"]).contains("'push'"));
    let err = run(&["branch", "lst"]);
    assert!(err.contains("'list'"), "{err}");
    let err = run(&["reset", "--hrd"]);
    assert!(!err.contains("as a value"), "{err}");
    // A description can start with a dash.
    assert!(run(&["desc", "-fix it"]).contains("as a value"));
}

#[test]
fn help_before_the_command_is_that_commands_help() {
    let temp = tempfile::TempDir::new().unwrap();
    let help = ok(temp.path(), &["commit", "--help"]);
    assert_eq!(ok(temp.path(), &["--help", "commit"]), help);
    let overview = ok(temp.path(), &["--help"]);
    assert_eq!(ok(temp.path(), &["help", "-h"]), overview);
}

#[test]
fn only_org_help_says_which_commands_ignore_the_org_flag() {
    let temp = tempfile::TempDir::new().unwrap();
    let ignored = "`list` and `create` don't use it";
    let help = |args: &[&str]| {
        let text = ok(temp.path(), args);
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    assert!(help(&["org", "create", "--help"]).contains(ignored));
    assert!(!help(&["group", "create", "--help"]).contains(ignored));
}

#[test]
fn a_path_that_is_nowhere_is_an_error() {
    let temp = repo();
    let dir = temp.path();
    for args in [
        &["log", "nope"][..],
        &["reset", "nope"],
        &["restore", "nope"],
        &["restore", "a.txt", "nope", "-f"],
        &["restore", "nope", "-s", "HEAD~1"],
    ] {
        let err = refusal(dir, args);
        assert!(err.contains("no file or folder 'nope'"), "{args:?}: {err}");
    }
    let error = error_document(dir, &["log", "nope", "--json"]);
    assert_eq!(error["code"], "invalid_argument");

    // Revisions where a path belongs.
    for arg in ["HEAD", "HEAD~1", "main", "main..feature", "main...feature"] {
        let err = refusal(dir, &["log", arg]);
        assert!(err.contains("not revisions"), "{arg}: {err}");
    }
    let err = refusal(dir, &["reset", "HEAD~1"]);
    assert!(err.contains("oak restore -s HEAD~1"), "{err}");
    let err = refusal(dir, &["restore", "HEAD~1"]);
    assert!(err.contains("oak restore -s HEAD~1"), "{err}");
}

#[test]
fn a_known_path_that_is_gone_from_disk_is_not_an_error() {
    let temp = repo();
    let dir = temp.path();
    // Only an old commit holds it.
    assert_ne!(ok(dir, &["log", "gone.txt"]), "No matching commits\n");
    ok(dir, &["restore", "gone.txt", "-s", "HEAD~2", "-f"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("gone.txt")).unwrap(),
        "gone\n"
    );
    // On disk, in no commit.
    std::fs::create_dir(dir.join("new")).unwrap();
    ok(dir, &["restore", "new"]);
    ok(dir, &["reset", "new"]);
    ok(dir, &["log", "new"]);
    // Tracked, deleted from disk.
    std::fs::remove_file(dir.join("a.txt")).unwrap();
    ok(dir, &["log", "a.txt"]);
    ok(dir, &["reset", "a.txt", "-f"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "three\n"
    );
    // `-n 0` asks for nothing, so nothing is missing.
    ok(dir, &["log", "-n", "0", "a.txt"]);
}

#[test]
fn head_and_the_commits_before_it_name_commits() {
    let temp = repo();
    let dir = temp.path();
    let head = ok(dir, &["hash"]);

    ok(dir, &["restore", "a.txt", "-s", "HEAD~1", "-f"]);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
    let diff = ok(dir, &["diff", "HEAD", "--print"]);
    assert!(diff.contains("-three") && diff.contains("+two"), "{diff}");
    let diff = ok(dir, &["diff", "HEAD~2", "HEAD^", "--print", "--", "a.txt"]);
    assert!(diff.contains("-one") && diff.contains("+two"), "{diff}");
    ok(dir, &["reset", "-f"]);

    let blame = ok(dir, &["blame", "a.txt", "--rev", "HEAD~1"]);
    assert!(blame.contains("two"), "{blame}");

    let out = oak(dir, &["restore", "-s", "HEAD~9", "-f"]);
    assert!(stderr(&out).contains("further back"), "{}", stderr(&out));
    assert_eq!(out.status.code(), Some(1));

    let err = refusal(dir, &["switch", "HEAD~1"]);
    assert!(err.contains("oak switch -d HEAD~1"), "{err}");
    ok(dir, &["switch", "-d", "HEAD~1"]);
    assert_ne!(ok(dir, &["hash"]), head);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
}

#[test]
fn switch_says_what_to_do_instead() {
    let temp = repo();
    let dir = temp.path();
    assert!(refusal(dir, &["switch", "-"]).contains("oak switch NAME"));

    std::fs::write(dir.join("a.txt"), "edited\n").unwrap();
    let out = oak(dir, &["switch", "other"]);
    assert_eq!(out.status.code(), Some(4));
    let err = stderr(&out);
    assert!(
        err.contains("`oak commit`") && err.contains("`oak reset`"),
        "{err}"
    );
    let error = error_document(dir, &["switch", "other", "--json"]);
    assert_eq!(error["code"], "dirty_worktree");
    assert_eq!(
        error["recommended_next_commands"],
        serde_json::json!(["oak status --json", "oak commit"])
    );
}

#[test]
fn main_is_never_closed() {
    let temp = repo();
    let dir = temp.path();
    for args in [
        &["close", "main"][..],
        &["close", "main", "--remote", "--json"],
    ] {
        let out = oak(dir, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let said = format!("{}{}", stderr(&out), String::from_utf8_lossy(&out.stdout));
        assert!(said.contains("the main branch is never closed"), "{said}");
    }
    assert!(!ok(dir, &["branch", "list"]).contains("closed"));
}

#[test]
fn branch_list_filters_text_output_too() {
    let temp = repo();
    let dir = temp.path();
    let first = ok(dir, &["branch", "--show-current"]);
    let first = first.trim();
    ok(dir, &["switch", "-c", "second"]);
    ok(dir, &["close", first]);
    let open = ok(dir, &["branch", "list", "--status", "open"]);
    assert!(open.contains("second") && !open.contains(first), "{open}");
    let closed = ok(dir, &["branch", "list", "--status", "closed"]);
    assert!(
        closed.contains(first) && !closed.contains("second"),
        "{closed}"
    );
}

#[test]
fn finish_without_a_description_names_the_command() {
    let temp = repo();
    let err = refusal(temp.path(), &["finish"]);
    assert!(
        err.contains("oak finish --desc \"What this branch does\""),
        "{err}"
    );
    let err = refusal(temp.path(), &["desc"]);
    assert!(err.contains("oak desc \"What this branch does\""), "{err}");
}

#[test]
fn an_unreachable_server_is_one_plain_line() {
    // Bound and dropped, so nothing listens there.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let server = format!("http://127.0.0.1:{port}");
    let temp = repo();
    let dir = temp.path();
    ok(dir, &["switch", "-c", "work"]);
    {
        use oak_core::{MetadataKey, Repository};
        let repo = oak_core::SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap();
        for (key, value) in [
            (MetadataKey::RemoteUrl, server.as_str()),
            (MetadataKey::RepoOwner, "acme"),
            (MetadataKey::RepoName, "app"),
        ] {
            repo.set_metadata(key, value).unwrap();
        }
    }
    for args in [
        &["clone", "acme/other", "elsewhere"][..],
        &["push"],
        &["pull"],
        &["fetch"],
        &["page", "list"],
        &["docs"],
        &["mark", "list"],
        &["org", "list"],
        &["repo", "list"],
        &["whoami"],
    ] {
        let out = command(dir, args)
            .env("OAK_REMOTE", &server)
            .env("OAK_API_KEY", "oak_test")
            .output()
            .unwrap();
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(6), "{args:?}: {err}");
        assert!(
            err.contains(&format!("Can't reach {server}. ")),
            "{args:?}: {err}"
        );
        assert!(!err.contains("/api/"), "{args:?}: {err}");
    }
}

#[cfg(unix)]
#[test]
fn a_deleted_folder_only_stops_commands_that_need_one() {
    let temp = tempfile::TempDir::new().unwrap();
    let home = temp.path().join("home");
    let gone = temp.path().join("task");
    std::fs::create_dir(&home).unwrap();
    let run = |args: &[&str]| {
        std::fs::create_dir_all(&gone).unwrap();
        Command::new("sh")
            .args(["-c", "rmdir \"$PWD\" && exec \"$@\"", "sh"])
            .arg(env!("CARGO_BIN_EXE_oak"))
            .args(args)
            .current_dir(&gone)
            .env("PWD", &gone)
            .env("HOME", &home)
            .env("OAK_NO_UPDATE_CHECK", "1")
            .env_remove("OAK_API_KEY")
            .output()
            .unwrap()
    };
    for args in [
        &["skill", "show"][..],
        &["environment"],
        &["completions", "bash"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    }
    let out = run(&["status", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let above = temp.path().display().to_string();
    assert_eq!(doc["error"]["code"], "io_error");
    assert_eq!(
        doc["error"]["recommended_next_commands"],
        serde_json::json!([format!("cd {above}")])
    );
    assert!(stderr(&run(&["status"])).contains(&format!("cd {above}")));
}
