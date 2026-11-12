//! Moving the working tree from one snapshot to another keeps exactly the
//! user's own uncommitted work, or refuses before the first write.
//!
//! Two regressions, one missing primitive:
//!
//! - fb-653: `oak start` / `oak switch -c` in a checkout with one unrelated
//!   dirty file, after main moved, created the branch at the new main and
//!   left every working file at the old main's content. The next `oak
//!   commit` recorded each file main had changed as a modification, and
//!   merging that branch silently reverted main.
//! - fb-637: `oak pull` (parent sync, and its conflict write-out) overwrote an
//!   uncommitted tracked edit, an untracked file, or a local deletion at a
//!   path the incoming update wrote.
//!
//! The rule under test (`worktree_update::classify`): for base -> target,
//! a path whose disk content equals base is written, one that equals target
//! is left, one the snapshots agree on keeps the local edit, and one where
//! all three differ refuses the whole transition (exit 4,
//! `local_changes_would_be_overwritten`) with nothing written.
//!
//! Runs the real binary against a real loopback `oak serve`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use oak_core::{Repository, SqliteRepository};
use serde_json::Value;

const SERVE_TOKEN: &str = "worktree-transition-token";

const BASE_LANDED: &str = "landed v1\nline two\nline three\n";
const MAIN_LANDED: &str = "landed v1\nline two\nline three\nlanded on main\n";
const MAIN_NEW: &str = "new from main\n";
const LOCAL_MINE: &str = "mine v1\nmy local line\n";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn oak_cmd(home: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env("OAK_API_KEY", SERVE_TOKEN)
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_REPO")
        .env_remove("OAK_TOKEN")
        .env_remove("OAK_TEST_CRASH_AT")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_WATCH", "0")
        .env("OAK_AUTHOR", "tester")
        .stdin(Stdio::null())
        .args(args);
    command
}

fn oak(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    oak_cmd(home, cwd, args).output().unwrap()
}

fn oak_killed_at(home: &Path, cwd: &Path, args: &[&str], point: &str) {
    let output = oak_cmd(home, cwd, args)
        .env("OAK_TEST_CRASH_AT", point)
        .output()
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            output.status.signal(),
            Some(9),
            "`oak {}` should have been killed at {point}: stdout={} stderr={}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!output.status.success());
}

fn text(output: &Output) -> String {
    format!(
        "status={:?} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn ok(output: Output, label: &str) -> Output {
    assert!(output.status.success(), "{label} failed: {}", text(&output));
    output
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("expected one JSON document on stdout: {}", text(output)))
}

fn ok_json(home: &Path, cwd: &Path, args: &[&str]) -> Value {
    json(&ok(oak(home, cwd, args), &args.join(" ")))
}

async fn start_serve(dir: &Path) -> (ChildGuard, String) {
    use std::io::{BufRead, BufReader};
    oak_cli::http::ensure_crypto_provider();
    let stderr_path = dir.with_extension("serve-stderr.log");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args([
            "serve",
            "--dir",
            dir.to_str().unwrap(),
            "--port",
            "0",
            "--token",
            SERVE_TOKEN,
        ])
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
    std::thread::spawn(move || {
        let mut seen = String::new();
        for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
            if let Some(rest) = line.strip_prefix("listening on ") {
                let url = rest.split_whitespace().next().unwrap_or("").to_string();
                let _ = tx.send(Ok(url));
                return;
            }
            seen.push_str(&line);
            seen.push('\n');
        }
        let _ = tx.send(Err(seen));
    });
    let guard = ChildGuard(child);
    let base = match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(base)) => base,
        other => {
            drop(guard);
            let err = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("oak serve did not report a listening address: {other:?}; stderr={err}");
        }
    };
    let client = reqwest::Client::new();
    for _ in 0..400 {
        if client
            .get(format!("{base}/api/capabilities"))
            .send()
            .await
            .is_ok()
        {
            return (guard, base);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("oak serve at {base} did not answer");
}

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn read(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(name)).ok()
}

type Tree = BTreeMap<String, (Vec<u8>, &'static str)>;

/// Every file of the working tree outside `.oak/`: bytes (a symlink's
/// target) and kind.
fn tree(dir: &Path) -> Tree {
    fn walk(root: &Path, dir: &Path, out: &mut Tree) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if relative == ".oak" {
                continue;
            }
            let md = std::fs::symlink_metadata(&path).unwrap();
            if md.file_type().is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(
                    relative,
                    (target.to_string_lossy().into_owned().into_bytes(), "link"),
                );
            } else if md.is_dir() {
                walk(root, &path, out);
            } else {
                #[cfg(unix)]
                let kind = {
                    use std::os::unix::fs::PermissionsExt;
                    if md.permissions().mode() & 0o111 != 0 {
                        "exec"
                    } else {
                        "file"
                    }
                };
                #[cfg(not(unix))]
                let kind = "file";
                out.insert(relative, (std::fs::read(&path).unwrap(), kind));
            }
        }
    }
    let mut out = Tree::new();
    walk(dir, dir, &mut out);
    out
}

fn refs(dir: &Path) -> (Option<String>, Option<String>) {
    let repo = SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap();
    let branch = repo.get_current_branch_name().unwrap();
    let head = repo.get_head().unwrap().map(|h| h.to_string());
    (branch, head)
}

fn main_head(dir: &Path) -> String {
    let repo = SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap();
    repo.get_branch_head("main").unwrap().unwrap().to_string()
}

fn status_changes(home: &Path, dir: &Path) -> Vec<(String, String)> {
    let status = ok_json(home, dir, &["status", "--json"]);
    let mut changes: Vec<(String, String)> = status["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["path"].as_str().unwrap().to_string(),
                c["status"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    changes.sort();
    changes
}

/// The paths `oak diff --branch` attributes to the branch (commits plus
/// dirty files).
fn contribution(home: &Path, dir: &Path) -> Vec<String> {
    let diff = ok_json(home, dir, &["diff", "--branch", "--json"]);
    let mut paths: Vec<String> = diff["changed_files"]
        .as_array()
        .unwrap_or_else(|| panic!("diff --branch --json: {diff}"))
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_string())
        .collect();
    paths.sort();
    paths
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// No journal, record or paused state is left behind by a refusal.
fn assert_no_operation_state(dir: &Path) {
    for name in [
        "WORKTREE_UPDATE",
        "switch-journal.json",
        "SYNC_HEAD",
        "SYNC_STATE",
        "MERGE_HEAD",
    ] {
        assert!(
            !dir.join(".oak").join(name).exists(),
            ".oak/{name} must not exist after a refusal"
        );
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    _serve: ChildGuard,
    base: String,
    home: PathBuf,
    root: PathBuf,
    /// A clone made while main was at its first commit.
    b: PathBuf,
}

impl Fixture {
    /// `t/r` with `landed.txt`, `mine.txt`, `gone.txt`, `keep.txt`,
    /// `run.sh` on main, and a clone `b` of it.
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let seed = root.join("seed");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        let (serve, base) = start_serve(&root.join("serve-data")).await;
        ok(oak(&home, &seed, &["init", "."]), "init");
        write(&seed, "landed.txt", BASE_LANDED);
        write(&seed, "mine.txt", "mine v1\n");
        write(&seed, "gone.txt", "gone v1\n");
        write(&seed, "keep.txt", "keep v1\n");
        write(&seed, "run.sh", "#!/bin/sh\necho v1\n");
        write(&seed, ".oakignore", "*.log\n");
        ok(oak(&home, &seed, &["commit"]), "seed commit");
        ok(
            oak(&home, &seed, &["push", "--repo", "t/r", "-r", &base]),
            "seed push",
        );
        ok(oak(&home, &seed, &["merge"]), "seed merge");
        let mut f = Fixture {
            _temp: temp,
            _serve: serve,
            base,
            home,
            root,
            b: PathBuf::new(),
        };
        f.b = f.clone("b");
        f
    }

    fn clone(&self, name: &str) -> PathBuf {
        let dest = self.root.join(name);
        ok(
            oak(
                &self.home,
                &self.root,
                &["clone", "t/r", dest.to_str().unwrap(), "-r", &self.base],
            ),
            "clone",
        );
        dest
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        oak(&self.home, dir, args)
    }

    /// Another checkout lands a change on main: by default `landed.txt`
    /// modified, `new.txt` added, `gone.txt` deleted.
    fn land(&self, name: &str, edit: impl FnOnce(&Path)) -> String {
        let lander = self.root.join(format!("lander-{name}"));
        if !lander.exists() {
            self.clone(&format!("lander-{name}"));
        }
        ok(
            self.run(&lander, &["start", name, "--name", name, "--no-watch"]),
            "lander start",
        );
        edit(&lander);
        ok(self.run(&lander, &["commit"]), "lander commit");
        ok(self.run(&lander, &["merge"]), "lander merge");
        main_head(&lander)
    }

    fn land_default(&self) -> String {
        self.land("landing", |a| {
            write(a, "landed.txt", MAIN_LANDED);
            write(a, "new.txt", MAIN_NEW);
            std::fs::remove_file(a.join("gone.txt")).unwrap();
        })
    }

    /// `b` on pushed branch `task` with one commit of its own (`own.txt`).
    fn start_task(&self) {
        ok(
            self.run(&self.b, &["start", "task", "--name", "task", "--no-watch"]),
            "start task",
        );
        write(&self.b, "own.txt", "own\n");
        ok(self.run(&self.b, &["commit"]), "task commit");
        ok(self.run(&self.b, &["push"]), "task push");
    }
}

/// A refusal: exit 4, the typed code, the path named, and the checkout
/// byte-for-byte and ref-for-ref what it was.
fn assert_refused_untouched(
    f: &Fixture,
    output: &Output,
    before: &Tree,
    refs_before: &(Option<String>, Option<String>),
    path: &str,
    state: &str,
) {
    assert_refused_in(&f.b, output, before, refs_before, path, state);
    let all = text(output);
    assert!(all.contains("oak commit"), "names what to do: {all}");
}

fn assert_refused_in(
    dir: &Path,
    output: &Output,
    before: &Tree,
    refs_before: &(Option<String>, Option<String>),
    path: &str,
    state: &str,
) {
    assert_eq!(output.status.code(), Some(4), "{}", text(output));
    let all = text(output);
    assert!(all.contains(path), "names the path: {all}");
    assert!(all.contains(state), "says why: {all}");
    assert_eq!(&tree(dir), before, "working tree changed by a refusal");
    assert_eq!(&refs(dir), refs_before, "refs changed by a refusal");
    assert_no_operation_state(dir);
}

/// The `recommended_next_commands` of a `--json` refusal: the error
/// envelope's, or a pull receipt's.
fn recommended(output: &Output) -> Vec<String> {
    let document = json(output);
    let list = if document["error"].is_object() {
        &document["error"]["recommended_next_commands"]
    } else {
        &document["recommended_next_commands"]
    };
    list.as_array()
        .unwrap_or_else(|| panic!("no recommended_next_commands: {document}"))
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect()
}

/// Run a recommended command line exactly as rendered.
fn run_verbatim(f: &Fixture, dir: &Path, line: &str) -> Output {
    let words = oak_cli::contract::split_command_line(line)
        .unwrap_or_else(|| panic!("recommendation does not split: {line}"));
    assert_eq!(words[0], "oak", "{line}");
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    f.run(dir, &args)
}

/// The code and the first named path of a `--json` refusal (an error
/// envelope, or a pull receipt's failed parent sync).
fn refusal_code_and_path(output: &Output) -> (String, String, String) {
    let document = json(output);
    let (code, changes) = if document["error"].is_object() {
        (
            &document["error"]["code"],
            &document["error"]["local_changes"],
        )
    } else {
        (
            &document["parent_sync_error_code"],
            &document["parent_sync_local_changes"],
        )
    };
    (
        code.as_str().unwrap_or_default().to_string(),
        changes["paths"][0]["path"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        changes["paths"][0]["state"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
}

/// (the path in the way, how the user made it so, the state the refusal names)
type OverlapCase = (&'static str, fn(&Path), &'static str);

// ---- fb-653: branch creation ----------------------------------------------

const CREATE_COMMANDS: [&[&str]; 2] = [
    &[
        "start",
        "work",
        "--name",
        "work",
        "--no-watch",
        "--no-push",
        "--json",
    ],
    &["switch", "-c", "work"],
];

/// The acceptance test for fb-653: one unrelated dirty file, main moved,
/// create a branch, commit, merge — main's newer change is intact.
#[tokio::test(flavor = "multi_thread")]
async fn creating_a_branch_with_an_unrelated_dirty_file_does_not_revert_main() {
    for command in CREATE_COMMANDS {
        let f = Fixture::new().await;
        write(&f.b, "mine.txt", LOCAL_MINE);
        write(&f.b, "notes.md", "untracked notes\n");
        write(&f.b, "debug.log", "ignored\n");
        let new_main = f.land_default();

        ok(f.run(&f.b, command), "create");

        let (branch, head) = refs(&f.b);
        assert_eq!(branch.as_deref(), Some("work"));
        assert_eq!(
            head.as_deref(),
            Some(new_main.as_str()),
            "starts at new main"
        );
        // Files only main changed hold main's content; the user's files hold
        // the user's.
        assert_eq!(read(&f.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
        assert_eq!(read(&f.b, "new.txt").as_deref(), Some(MAIN_NEW));
        assert_eq!(read(&f.b, "gone.txt"), None);
        assert_eq!(read(&f.b, "mine.txt").as_deref(), Some(LOCAL_MINE));
        assert_eq!(read(&f.b, "notes.md").as_deref(), Some("untracked notes\n"));
        assert_eq!(read(&f.b, "debug.log").as_deref(), Some("ignored\n"));
        // Exactly the user's own edits, never main's inverted.
        let own = pairs(&[("mine.txt", "modified"), ("notes.md", "added")]);
        assert_eq!(status_changes(&f.home, &f.b), own, "{command:?}");
        assert_eq!(contribution(&f.home, &f.b), ["mine.txt", "notes.md"]);
        assert_no_operation_state(&f.b);

        let commit = ok_json(&f.home, &f.b, &["commit", "--json", "--quiet"]);
        assert_eq!(commit["change_counts"]["modified"], 1, "{commit}");
        assert_eq!(commit["change_counts"]["added"], 1, "{commit}");
        assert_eq!(commit["change_counts"]["deleted"], 0, "{commit}");
        ok(f.run(&f.b, &["push"]), "push");
        ok(f.run(&f.b, &["merge"]), "merge");

        let check = f.clone("check");
        assert_eq!(read(&check, "landed.txt").as_deref(), Some(MAIN_LANDED));
        assert_eq!(read(&check, "new.txt").as_deref(), Some(MAIN_NEW));
        assert_eq!(read(&check, "gone.txt"), None, "main's deletion survives");
        assert_eq!(read(&check, "mine.txt").as_deref(), Some(LOCAL_MINE));
    }
}

/// A file both the user and main changed is never resolved silently.
#[tokio::test(flavor = "multi_thread")]
async fn creating_a_branch_refuses_when_main_changed_a_file_the_user_changed() {
    let cases: [OverlapCase; 4] = [
        (
            "landed.txt",
            |b| write(b, "landed.txt", "LOCAL EDIT\n"),
            "modified locally",
        ),
        (
            "new.txt",
            |b| write(b, "new.txt", "LOCAL untracked\n"),
            "untracked file in the way",
        ),
        (
            "landed.txt",
            |b| std::fs::remove_file(b.join("landed.txt")).unwrap(),
            "deleted locally",
        ),
        (
            "gone.txt",
            |b| write(b, "gone.txt", "LOCAL EDIT of gone\n"),
            "modified locally, removed by the update",
        ),
    ];
    for command in CREATE_COMMANDS {
        for (path, dirty, state) in cases {
            let f = Fixture::new().await;
            dirty(&f.b);
            write(&f.b, "mine.txt", LOCAL_MINE);
            f.land_default();
            let before = tree(&f.b);
            let refs_before = refs(&f.b);

            let output = f.run(&f.b, command);

            assert_refused_untouched(&f, &output, &before, &refs_before, path, state);
            if command.contains(&"--json") {
                let envelope = json(&output);
                let error = &envelope["error"];
                assert_eq!(error["code"], "local_changes_would_be_overwritten");
                assert_eq!(error["local_changes"]["total"], 1, "{envelope}");
                assert_eq!(error["local_changes"]["truncated"], false);
                assert_eq!(error["local_changes"]["paths"][0]["path"], path);
                assert_eq!(error["local_changes"]["paths"][0]["state"], state);
                assert_eq!(error["recommended_next_commands"][0], "oak commit");
                assert_eq!(error["recommended_next_commands"][1], "oak pull");
            }
        }
    }
}

/// An ignored file is still a file: one in the way of a path main adds is
/// not overwritten.
#[tokio::test(flavor = "multi_thread")]
async fn an_ignored_file_at_a_path_main_adds_refuses_the_creation() {
    let f = Fixture::new().await;
    write(&f.b, "build.log", "the user's ignored log\n");
    f.land("log", |a| {
        write(a, ".oakignore", "");
        write(a, "build.log", "a log main now tracks\n");
    });
    let before = tree(&f.b);
    let refs_before = refs(&f.b);
    let output = f.run(&f.b, &["switch", "-c", "work", "--json"]);
    assert_refused_in(
        &f.b,
        &output,
        &before,
        &refs_before,
        "build.log",
        "ignored file in the way",
    );
    // A commit would not pick an ignored file up: the advice is to move it.
    assert!(text(&output).contains("Move these out of the way"));
    assert_eq!(recommended(&output), ["oak status --json"]);
}

/// More overlapping paths than a message should carry: a bounded sample and
/// the total.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_lists_a_bounded_number_of_paths_and_the_total() {
    let f = Fixture::new().await;
    for i in 0..30 {
        write(&f.b, &format!("gen/f{i:02}.txt"), "the user's\n");
    }
    f.land("gen", |a| {
        for i in 0..30 {
            write(a, &format!("gen/f{i:02}.txt"), "main's\n");
        }
    });
    let output = f.run(
        &f.b,
        &["start", "work", "--name", "work", "--no-watch", "--json"],
    );
    assert_eq!(output.status.code(), Some(4), "{}", text(&output));
    let envelope = json(&output);
    let changes = &envelope["error"]["local_changes"];
    assert_eq!(changes["total"], 30, "{envelope}");
    assert_eq!(changes["truncated"], true);
    assert_eq!(changes["paths"].as_array().unwrap().len(), 20);
    assert_eq!(changes["paths"][0]["path"], "gen/f00.txt");
}

/// Leaving a branch that has commits of its own: its committed files are
/// not the user's uncommitted work, so they move to main's content, and the
/// dirty file is carried.
#[tokio::test(flavor = "multi_thread")]
async fn creating_a_branch_from_a_branch_with_commits_carries_only_dirty_files() {
    let f = Fixture::new().await;
    ok(f.run(&f.b, &["switch", "-c", "first"]), "first");
    write(&f.b, "keep.txt", "keep changed on first\n");
    write(&f.b, "first-only.txt", "committed on first\n");
    ok(f.run(&f.b, &["commit"]), "commit on first");
    write(&f.b, "mine.txt", LOCAL_MINE);
    let new_main = f.land_default();

    ok(f.run(&f.b, &["switch", "-c", "work"]), "create");

    assert_eq!(refs(&f.b).1.as_deref(), Some(new_main.as_str()));
    assert_eq!(read(&f.b, "keep.txt").as_deref(), Some("keep v1\n"));
    assert_eq!(read(&f.b, "first-only.txt"), None);
    assert_eq!(read(&f.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
    assert_eq!(read(&f.b, "mine.txt").as_deref(), Some(LOCAL_MINE));
    assert_eq!(
        status_changes(&f.home, &f.b),
        pairs(&[("mine.txt", "modified")])
    );
    assert_eq!(contribution(&f.home, &f.b), ["mine.txt"]);
}

/// `--stack` on the current branch moves no file (base == target), so every
/// edit is carried; an existing branch still requires a clean tree; and
/// `--clean` still discards.
#[tokio::test(flavor = "multi_thread")]
async fn stacking_carries_edits_switching_requires_a_clean_tree_and_clean_discards() {
    let f = Fixture::new().await;
    ok(f.run(&f.b, &["switch", "-c", "other"]), "other");
    ok(f.run(&f.b, &["switch", "-c", "first"]), "first");
    write(&f.b, "landed.txt", "LOCAL EDIT\n");
    write(&f.b, "new.txt", "LOCAL untracked\n");
    f.land_default();
    let before = tree(&f.b);

    ok(
        f.run(&f.b, &["switch", "-c", "second", "--stack"]),
        "stack on current",
    );
    assert_eq!(tree(&f.b), before);
    assert_eq!(
        status_changes(&f.home, &f.b),
        pairs(&[("landed.txt", "modified"), ("new.txt", "added")])
    );

    let refs_before = refs(&f.b);
    let output = f.run(&f.b, &["switch", "other"]);
    assert_eq!(output.status.code(), Some(4), "{}", text(&output));
    assert_eq!(tree(&f.b), before);
    assert_eq!(refs(&f.b), refs_before);

    ok(
        f.run(&f.b, &["switch", "-c", "fresh", "--clean"]),
        "create --clean",
    );
    assert_eq!(read(&f.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
    assert_eq!(read(&f.b, "new.txt").as_deref(), Some(MAIN_NEW));
    assert_eq!(
        status_changes(&f.home, &f.b),
        Vec::<(String, String)>::new()
    );
}

/// Mode-only changes, symlinks and file/directory replacement on main, next
/// to an unrelated dirty file.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mode_symlink_and_directory_changes_on_main_are_applied_around_a_dirty_file() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new().await;
    write(&f.b, "mine.txt", LOCAL_MINE);
    f.land("shapes", |a| {
        std::fs::set_permissions(a.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(a.join("keep.txt")).unwrap();
        std::os::unix::fs::symlink("landed.txt", a.join("keep.txt")).unwrap();
        std::fs::remove_file(a.join("gone.txt")).unwrap();
        write(a, "gone.txt/inner.txt", "gone is a directory now\n");
    });

    ok(f.run(&f.b, &["switch", "-c", "work"]), "create");

    let now = tree(&f.b);
    assert_eq!(now["run.sh"].1, "exec");
    assert_eq!(now["keep.txt"], (b"landed.txt".to_vec(), "link"));
    assert_eq!(
        now["gone.txt/inner.txt"],
        (b"gone is a directory now\n".to_vec(), "file")
    );
    assert_eq!(
        status_changes(&f.home, &f.b),
        pairs(&[("mine.txt", "modified")])
    );
    assert_eq!(contribution(&f.home, &f.b), ["mine.txt"]);
}

/// A local chmod of a file main rewrites is the user's change.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_local_mode_change_on_a_file_main_changed_refuses() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new().await;
    std::fs::set_permissions(
        f.b.join("landed.txt"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    f.land_default();
    let before = tree(&f.b);
    let refs_before = refs(&f.b);
    let output = f.run(&f.b, &["switch", "-c", "work"]);
    assert_refused_untouched(
        &f,
        &output,
        &before,
        &refs_before,
        "landed.txt",
        "modified locally",
    );
}

/// Branch creation killed while it moves a dirty tree to the new main: at
/// every phase the next commit is refused, the named recovery finishes the
/// move, and the result is the same as an uninterrupted run — never a branch
/// at the new main over files of the old one.
#[tokio::test(flavor = "multi_thread")]
async fn branch_creation_killed_mid_transition_recovers_without_reverting_main() {
    for point in [
        "materialize:before",
        "materialize:1",
        "materialize:2",
        "materialize:after",
    ] {
        let f = Fixture::new().await;
        write(&f.b, "mine.txt", LOCAL_MINE);
        let new_main = f.land_default();

        oak_killed_at(&f.home, &f.b, &["switch", "-c", "work"], point);

        // Nothing may record the tree in between.
        let commit = f.run(&f.b, &["commit", "--json", "--quiet"]);
        assert_eq!(
            commit.status.code(),
            Some(4),
            "{point}: commit must be refused: {}",
            text(&commit)
        );
        assert!(
            text(&commit).contains("oak switch work"),
            "{point}: names the recovery: {}",
            text(&commit)
        );

        ok(f.run(&f.b, &["switch", "work"]), "recover");

        let (branch, head) = refs(&f.b);
        assert_eq!(branch.as_deref(), Some("work"), "{point}");
        assert_eq!(head.as_deref(), Some(new_main.as_str()), "{point}");
        assert_eq!(read(&f.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
        assert_eq!(read(&f.b, "new.txt").as_deref(), Some(MAIN_NEW));
        assert_eq!(read(&f.b, "gone.txt"), None);
        assert_eq!(read(&f.b, "mine.txt").as_deref(), Some(LOCAL_MINE));
        assert_eq!(
            status_changes(&f.home, &f.b),
            pairs(&[("mine.txt", "modified")]),
            "{point}"
        );
        assert_eq!(contribution(&f.home, &f.b), ["mine.txt"], "{point}");
        assert_no_operation_state(&f.b);
    }
}

// ---- fb-637: pull ----------------------------------------------------------

/// Parent sync over uncommitted work at a path main changed: refused, with
/// the receipt naming the code and the paths; after committing, the same
/// pull merges or reports a conflict, and nothing is lost either way.
#[tokio::test(flavor = "multi_thread")]
async fn parent_sync_refuses_to_overwrite_uncommitted_work() {
    let cases: [OverlapCase; 4] = [
        (
            "landed.txt",
            |b| write(b, "landed.txt", "LOCAL EDIT\n"),
            "modified locally",
        ),
        (
            "new.txt",
            |b| write(b, "new.txt", "LOCAL untracked\n"),
            "untracked file in the way",
        ),
        (
            "landed.txt",
            |b| std::fs::remove_file(b.join("landed.txt")).unwrap(),
            "deleted locally",
        ),
        (
            "gone.txt",
            |b| write(b, "gone.txt", "LOCAL EDIT of gone\n"),
            "modified locally, removed by the update",
        ),
    ];
    for (path, dirty, state) in cases {
        let f = Fixture::new().await;
        f.start_task();
        f.land_default();
        dirty(&f.b);
        write(&f.b, "mine.txt", LOCAL_MINE);
        let before = tree(&f.b);
        let refs_before = refs(&f.b);

        let output = f.run(&f.b, &["pull", "--json"]);

        assert_refused_untouched(&f, &output, &before, &refs_before, path, state);
        let receipt = json(&output);
        assert_eq!(receipt["parent_sync"], "failed", "{receipt}");
        assert_eq!(
            receipt["parent_sync_error_code"],
            "local_changes_would_be_overwritten"
        );
        assert_eq!(receipt["parent_sync_local_changes"]["total"], 1);
        assert_eq!(
            receipt["parent_sync_local_changes"]["paths"][0]["path"],
            path
        );
        let next = recommended(&output);
        assert!(
            next.ends_with(&["oak commit".to_string(), "oak pull".to_string()]),
            "{next:?}"
        );

        // Plain `oak pull` refuses the same way.
        let plain = f.run(&f.b, &["pull"]);
        assert_refused_untouched(&f, &plain, &before, &refs_before, path, state);

        // The advice, verbatim: commit, pull again — main is merged in and
        // the path both sides changed is reported as a conflict, with the
        // user's side kept in it.
        let at = next.len() - 2;
        ok(run_verbatim(&f, &f.b, &next[at]), "advised commit");
        let again = run_verbatim(&f, &f.b, &next[at + 1]);
        assert_eq!(again.status.code(), Some(5), "{}", text(&again));
        assert!(text(&again).contains(path), "{}", text(&again));
        assert_eq!(read(&f.b, "mine.txt").as_deref(), Some(LOCAL_MINE));
    }
}

/// The same refusal on the conflict write-out, which used to put conflict
/// content over the user's unrelated-to-the-conflict edit.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflicted_sync_refuses_to_overwrite_uncommitted_work() {
    let f = Fixture::new().await;
    f.start_task();
    write(&f.b, "keep.txt", "keep BRANCH side\n");
    ok(f.run(&f.b, &["commit"]), "branch side");
    f.land("conflict", |a| {
        write(a, "keep.txt", "keep MAIN side\n");
        write(a, "landed.txt", MAIN_LANDED);
    });
    write(&f.b, "landed.txt", "LOCAL EDIT\n");
    let before = tree(&f.b);
    let refs_before = refs(&f.b);

    let output = f.run(&f.b, &["pull", "--json"]);

    assert_refused_untouched(
        &f,
        &output,
        &before,
        &refs_before,
        "landed.txt",
        "modified locally",
    );
}

/// Uncommitted work at paths the sync does not write is carried through a
/// clean sync, through a conflicted one, and through its abort.
#[tokio::test(flavor = "multi_thread")]
async fn unrelated_uncommitted_work_is_carried_through_sync_conflict_and_abort() {
    let f = Fixture::new().await;
    f.start_task();
    write(&f.b, "keep.txt", "keep BRANCH side\n");
    ok(f.run(&f.b, &["commit"]), "branch side");
    f.land("conflict", |a| {
        write(a, "keep.txt", "keep MAIN side\n");
        write(a, "landed.txt", MAIN_LANDED);
        write(a, "new.txt", MAIN_NEW);
        std::fs::remove_file(a.join("gone.txt")).unwrap();
    });
    write(&f.b, "mine.txt", LOCAL_MINE);
    write(&f.b, "notes.md", "untracked notes\n");
    let before = tree(&f.b);

    let output = f.run(&f.b, &["pull"]);
    assert_eq!(output.status.code(), Some(5), "{}", text(&output));
    assert_eq!(read(&f.b, "mine.txt").as_deref(), Some(LOCAL_MINE));
    assert_eq!(read(&f.b, "notes.md").as_deref(), Some("untracked notes\n"));
    assert_eq!(read(&f.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
    assert!(read(&f.b, "keep.txt").unwrap().contains("<<<<<<<"));

    // The abort undoes what the write-out wrote, and only that.
    ok(f.run(&f.b, &["pull", "--abort"]), "abort");
    assert_eq!(tree(&f.b), before, "abort restores the pre-pull tree");
    assert_eq!(
        status_changes(&f.home, &f.b),
        pairs(&[("mine.txt", "modified"), ("notes.md", "added")])
    );

    // And a clean sync carries them too.
    let g = Fixture::new().await;
    g.start_task();
    g.land_default();
    write(&g.b, "mine.txt", LOCAL_MINE);
    write(&g.b, "notes.md", "untracked notes\n");
    ok(g.run(&g.b, &["pull"]), "pull");
    assert_eq!(read(&g.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
    assert_eq!(read(&g.b, "gone.txt"), None);
    assert_eq!(
        status_changes(&g.home, &g.b),
        pairs(&[("mine.txt", "modified"), ("notes.md", "added")])
    );
    assert_eq!(
        contribution(&g.home, &g.b),
        ["mine.txt", "notes.md", "own.txt"]
    );
}

/// The paths that already refused a dirty tree still do, with the code they
/// always had: a fast-forward of the branch itself and an empty branch
/// re-seeded from its parent.
#[tokio::test(flavor = "multi_thread")]
async fn fast_forward_and_reseed_still_refuse_a_dirty_tree() {
    // Fast-forward: a peer pushes to the same branch.
    let f = Fixture::new().await;
    f.start_task();
    let peer = f.clone("peer");
    ok(f.run(&peer, &["switch", "task"]), "peer switch");
    write(&peer, "landed.txt", MAIN_LANDED);
    ok(f.run(&peer, &["commit"]), "peer commit");
    ok(f.run(&peer, &["push"]), "peer push");
    write(&f.b, "landed.txt", "LOCAL EDIT\n");
    let before = tree(&f.b);
    let output = f.run(&f.b, &["pull", "--json"]);
    assert_eq!(output.status.code(), Some(4), "{}", text(&output));
    assert_eq!(json(&output)["error"]["code"], "dirty_worktree");
    assert_eq!(tree(&f.b), before);

    // Re-seed: a branch with no commits of its own, main moved.
    let g = Fixture::new().await;
    ok(
        g.run(&g.b, &["start", "task", "--name", "task", "--no-watch"]),
        "start",
    );
    g.land_default();
    write(&g.b, "landed.txt", "LOCAL EDIT\n");
    let before = tree(&g.b);
    let output = g.run(&g.b, &["pull"]);
    assert_eq!(output.status.code(), Some(4), "{}", text(&output));
    assert_eq!(tree(&g.b), before);
}

/// A sync killed while writing next to unrelated dirty work recovers to the
/// pre-pull tree with that work intact, and the retried pull completes.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_sync_over_a_dirty_tree_recovers_and_keeps_the_dirty_files() {
    for point in ["materialize:before", "materialize:1", "materialize:after"] {
        let f = Fixture::new().await;
        f.start_task();
        f.land_default();
        write(&f.b, "mine.txt", LOCAL_MINE);
        let before = tree(&f.b);

        oak_killed_at(&f.home, &f.b, &["pull"], point);
        let commit = f.run(&f.b, &["commit", "--json", "--quiet"]);
        assert_eq!(commit.status.code(), Some(4), "{point}: {}", text(&commit));
        assert_eq!(
            json(&commit)["error"]["code"],
            "interrupted_worktree_update"
        );

        ok(f.run(&f.b, &["pull", "--abort"]), "recover");
        assert_eq!(tree(&f.b), before, "{point}: rolled back");
        ok(f.run(&f.b, &["pull"]), "pull again");
        assert_eq!(read(&f.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
        assert_eq!(
            status_changes(&f.home, &f.b),
            pairs(&[("mine.txt", "modified")]),
            "{point}"
        );
        assert_eq!(contribution(&f.home, &f.b), ["mine.txt", "own.txt"]);
    }
}

// ---- refusal advice is true per operation ------------------------------------

/// The branch-creation commands, in their `--json` form, and how each is
/// echoed back in advice.
const CREATE_COMMANDS_JSON: [(&[&str], &str); 2] = [
    (
        &[
            "start",
            "work",
            "--name",
            "work",
            "--no-watch",
            "--no-push",
            "--json",
        ],
        "oak start work --name work --no-watch --no-push --json",
    ),
    (
        &["switch", "-c", "work", "--json"],
        "oak switch -c work --json",
    ),
];

/// Branch creation refused over a file main also changed. Every recommended
/// command, run verbatim, does what the refusal says it does: `oak commit`
/// then `oak pull` keeps the edit on the CURRENT branch and merges main into
/// it, surfacing the conflict; the `--clean` form of the exact command the
/// user ran creates the branch at main and discards the edit. (The old
/// advice — commit, run the creation again — left the edit stranded on the
/// old branch with no merge and no conflict.)
#[tokio::test(flavor = "multi_thread")]
async fn branch_creation_refusal_advice_is_true_when_followed_verbatim() {
    for (command, echoed) in CREATE_COMMANDS_JSON {
        let clean = format!("{echoed} --clean");

        // Keep the edit: commit, then pull on the current branch.
        let f = Fixture::new().await;
        write(&f.b, "landed.txt", "LOCAL EDIT\n");
        f.land_default();
        let branch_before = refs(&f.b).0;
        let output = f.run(&f.b, command);
        assert_eq!(output.status.code(), Some(4), "{}", text(&output));
        let next = recommended(&output);
        assert_eq!(next, ["oak commit", "oak pull", clean.as_str()], "{echoed}");
        let message = json(&output)["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(message.contains(&format!("`{echoed}`")), "{message}");
        assert!(message.contains(&format!("`{clean}`")), "{message}");
        assert!(message.contains("DISCARDS"), "{message}");

        ok(run_verbatim(&f, &f.b, &next[0]), "advised commit");
        let pull = run_verbatim(&f, &f.b, &next[1]);
        assert_eq!(
            pull.status.code(),
            Some(5),
            "conflict surfaced: {}",
            text(&pull)
        );
        let landed = read(&f.b, "landed.txt").unwrap();
        assert!(landed.contains("<<<<<<<"), "{landed}");
        assert!(landed.contains("LOCAL EDIT"), "the edit is kept: {landed}");
        assert!(
            landed.contains("landed on main"),
            "main is merged: {landed}"
        );
        assert_eq!(refs(&f.b).0, branch_before, "still the current branch");

        // Discard the edit: the `--clean` form of the same command.
        let g = Fixture::new().await;
        write(&g.b, "landed.txt", "LOCAL EDIT\n");
        let new_main = g.land_default();
        let output = g.run(&g.b, command);
        assert_eq!(output.status.code(), Some(4), "{}", text(&output));
        assert_eq!(recommended(&output)[2], clean);
        ok(run_verbatim(&g, &g.b, &clean), "advised --clean");
        let (branch, head) = refs(&g.b);
        assert_eq!(branch.as_deref(), Some("work"));
        assert_eq!(head.as_deref(), Some(new_main.as_str()));
        assert_eq!(read(&g.b, "landed.txt").as_deref(), Some(MAIN_LANDED));
        assert_eq!(
            status_changes(&g.home, &g.b),
            Vec::<(String, String)>::new(),
            "the edit was discarded"
        );
    }
}

// ---- fb-657: file/directory obstructions -------------------------------------

/// (what main lands, what the user has, the path named, the state named)
type ObstructionCase = (fn(&Path), fn(&Path), &'static str, &'static str);

const DIRECTORY_IN_THE_WAY: &str =
    "directory with untracked or ignored content where the update writes a file";
const IN_THE_WAY_OF_DIRECTORY: &str = "file or symlink where the update creates a directory";

fn obstruction_cases() -> Vec<ObstructionCase> {
    let mut cases: Vec<ObstructionCase> = vec![
        // An untracked directory where main adds a file.
        (
            |a| write(a, "nd", "main's nd\n"),
            |b| write(b, "nd/mine", "the user's\n"),
            "nd",
            DIRECTORY_IN_THE_WAY,
        ),
        // An ignored one (`*.log`): never deleted implicitly either.
        (
            |a| write(a, "build", "main's build file\n"),
            |b| write(b, "build/out.log", "the user's build output\n"),
            "build",
            DIRECTORY_IN_THE_WAY,
        ),
        // An untracked file where main adds a directory.
        (
            |a| write(a, "nf/x", "main's x\n"),
            |b| write(b, "nf", "the user's nf\n"),
            "nf",
            IN_THE_WAY_OF_DIRECTORY,
        ),
        // An untracked file inside a directory main turns into a file.
        (
            |a| {
                std::fs::remove_dir_all(a.join("df")).unwrap();
                write(a, "df", "df is a file now\n");
            },
            |b| write(b, "df/mine-untracked", "the user's\n"),
            "df",
            DIRECTORY_IN_THE_WAY,
        ),
    ];
    // An untracked symlink where main adds a directory.
    #[cfg(unix)]
    cases.push((
        |a| write(a, "sd/x", "main's x\n"),
        |b| {
            std::fs::create_dir_all(b.join("../outside")).unwrap();
            std::os::unix::fs::symlink("../outside", b.join("sd")).unwrap();
        },
        "sd",
        IN_THE_WAY_OF_DIRECTORY,
    ));
    cases
}

/// A checkout `c` whose tree tracks `df/a` (for the case main turns `df`
/// into a file), optionally on a pushed task branch for `oak pull`.
fn obstruction_checkout(f: &Fixture, for_pull: bool) -> PathBuf {
    f.land("df", |a| write(a, "df/a", "a\n"));
    let c = f.clone("c");
    if for_pull {
        ok(
            f.run(&c, &["start", "task", "--name", "task", "--no-watch"]),
            "start task",
        );
        write(&c, "own.txt", "own\n");
        ok(f.run(&c, &["commit"]), "task commit");
        ok(f.run(&c, &["push"]), "task push");
    }
    c
}

/// fb-657: an obstruction refuses `switch -c`, `start` and `pull` before any
/// journal or record exists, with the typed code and the path; nothing is
/// wedged — status and commit work — and the advice (move it aside, run the
/// same command again) works verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn obstructions_refuse_before_any_journal_and_nothing_is_wedged() {
    let commands: [&[&str]; 3] = [
        &["switch", "-c", "work", "--json"],
        &[
            "start",
            "work",
            "--name",
            "work",
            "--no-watch",
            "--no-push",
            "--json",
        ],
        &["pull", "--json"],
    ];
    for command in commands {
        for (land, local, path, state) in obstruction_cases() {
            let f = Fixture::new().await;
            let c = obstruction_checkout(&f, command[0] == "pull");
            local(&c);
            f.land("obstruct", land);
            let before = tree(&c);
            let refs_before = refs(&c);

            let output = f.run(&c, command);

            assert_refused_in(&c, &output, &before, &refs_before, path, state);
            assert_eq!(
                refusal_code_and_path(&output),
                (
                    "local_changes_would_be_overwritten".to_string(),
                    path.to_string(),
                    state.to_string()
                ),
                "{command:?} {path}"
            );
            assert!(text(&output).contains("Move these out of the way"));
            let next = recommended(&output);
            assert!(next.contains(&"oak status --json".to_string()), "{next:?}");
            assert!(!next.contains(&"oak commit".to_string()), "{next:?}");

            // Not wedged.
            ok(f.run(&c, &["status", "--json"]), "status after refusal");
            // (Only the unrelated edit: committing the obstruction itself
            // would make it a file/directory conflict for the merge.)
            write(&c, "mine.txt", LOCAL_MINE);
            ok(
                f.run(&c, &["commit", "mine.txt", "--json", "--quiet"]),
                "commit after refusal",
            );
            assert_no_operation_state(&c);

            // Move it aside, run the same command again: it goes through.
            std::fs::rename(c.join(path), f.root.join(format!("moved-{path}"))).unwrap();
            ok(f.run(&c, command), "the same command after moving it aside");
            assert_no_operation_state(&c);
        }
    }
}

// ---- fb-656: a name differing only in case -----------------------------------

/// fb-656: an untracked `case.txt` where main adds `Case.txt`. On a
/// case-insensitive filesystem the two names are one file: `pull`,
/// `switch -c` and `start` refuse before any write, naming the file under its
/// own spelling, and its bytes survive. On a case-sensitive one they are two
/// files and both survive the update.
#[tokio::test(flavor = "multi_thread")]
async fn an_untracked_case_twin_of_a_path_main_adds_is_never_overwritten() {
    let commands: [&[&str]; 3] = [
        &["pull", "--json"],
        &["switch", "-c", "work", "--json"],
        &[
            "start",
            "work",
            "--name",
            "work",
            "--no-watch",
            "--no-push",
            "--json",
        ],
    ];
    for command in commands {
        let f = Fixture::new().await;
        if command[0] == "pull" {
            f.start_task();
        }
        write(&f.b, "case.txt", "the user's lower case\n");
        let folds = f.b.join("CASE.TXT").exists();
        f.land("upper", |a| write(a, "Case.txt", "main's upper Case\n"));
        let before = tree(&f.b);
        let refs_before = refs(&f.b);

        let output = f.run(&f.b, command);

        if folds {
            assert_refused_in(
                &f.b,
                &output,
                &before,
                &refs_before,
                "case.txt",
                "untracked file whose name differs only in case or Unicode form from one the update creates",
            );
            assert_eq!(
                refusal_code_and_path(&output).0,
                "local_changes_would_be_overwritten"
            );
            assert!(recommended(&output).contains(&"oak status --json".to_string()));
            // Renamed out of the way, the same command goes through.
            std::fs::rename(f.b.join("case.txt"), f.b.join("mine-case.txt")).unwrap();
            ok(f.run(&f.b, command), "after renaming it");
            assert_eq!(
                read(&f.b, "mine-case.txt").as_deref(),
                Some("the user's lower case\n")
            );
        } else {
            ok(output, "case-sensitive: two files");
            assert_eq!(
                read(&f.b, "case.txt").as_deref(),
                Some("the user's lower case\n")
            );
            assert_eq!(
                read(&f.b, "Case.txt").as_deref(),
                Some("main's upper Case\n")
            );
        }
        assert_no_operation_state(&f.b);
    }
}

// ---- fb-661: a name differing only in Unicode normalization form ------------

/// `s` with its accented letters in NFC (precomposed) form.
fn nfc(s: &str) -> String {
    s.replace("e\u{301}", "\u{e9}")
        .replace("i\u{308}", "\u{ef}")
}

/// `s` with its accented letters in NFD (decomposed) form.
fn nfd(s: &str) -> String {
    s.replace('\u{e9}', "e\u{301}")
        .replace('\u{ef}', "i\u{308}")
}

/// Whether the filesystem under `dir` treats NFC and NFD spellings of a name
/// as one entry (APFS and HFS+ do, case-sensitive APFS included).
fn folds_normalization(dir: &Path) -> bool {
    let probe = dir.join(nfc("probe-caf\u{e9}"));
    std::fs::write(&probe, "").unwrap();
    let folds = dir.join(nfd("probe-caf\u{e9}")).exists();
    std::fs::remove_file(probe).unwrap();
    folds
}

/// Whether renaming an entry between its NFC and NFD spellings changes the
/// listed name (case-insensitive APFS does; case-sensitive APFS keeps the old
/// one, a successful no-op).
fn respells_in_place(dir: &Path) -> bool {
    let probe = dir.join(nfc("respell-caf\u{e9}"));
    std::fs::write(&probe, "").unwrap();
    let _ = std::fs::rename(&probe, dir.join(nfd("respell-caf\u{e9}")));
    let listed = std::fs::read_dir(dir)
        .unwrap()
        .any(|e| e.unwrap().file_name() == std::ffi::OsString::from(nfd("respell-caf\u{e9}")));
    for name in [nfc("respell-caf\u{e9}"), nfd("respell-caf\u{e9}")] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    listed
}

/// The tracked files a normalization rename moves, in spelling `form`:
/// a file, an executable, a symlink and a file in a directory, every name
/// with an accented letter.
fn accented_files(dir: &Path, form: fn(&str) -> String) {
    write(dir, &form("caf\u{e9}.txt"), "caf\u{e9} v1\n");
    write(dir, &form("r\u{e9}sum\u{e9}/cv.txt"), "cv v1\n");
    write(dir, &form("na\u{ef}ve.sh"), "#!/bin/sh\necho na\u{ef}ve\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join(form("na\u{ef}ve.sh"));
        std::fs::set_permissions(exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("keep.txt", dir.join(form("l\u{ef}nk"))).unwrap();
    }
}

/// Rename every accented path `from` -> `to` spelling through a temporary
/// name (renaming onto an alias directly keeps the old name), and edit the
/// file when `edit`.
fn rename_accented(dir: &Path, from: fn(&str) -> String, to: fn(&str) -> String, edit: bool) {
    let mv = |a: String, b: String| {
        let tmp = dir.join("rename-tmp");
        std::fs::rename(dir.join(a), &tmp).unwrap();
        std::fs::rename(&tmp, dir.join(b)).unwrap();
    };
    mv(from("caf\u{e9}.txt"), to("caf\u{e9}.txt"));
    mv(from("na\u{ef}ve.sh"), to("na\u{ef}ve.sh"));
    mv(from("l\u{ef}nk"), to("l\u{ef}nk"));
    mv(from("r\u{e9}sum\u{e9}"), to("r\u{e9}sum\u{e9}"));
    if edit {
        write(dir, &to("caf\u{e9}.txt"), "caf\u{e9} v2 from main\n");
    }
}

type Form = fn(&str) -> String;

const SWITCH_COMMANDS: [&[&str]; 3] = [
    &["pull", "--json"],
    &["switch", "-c", "work", "--json"],
    &[
        "start",
        "work",
        "--name",
        "work",
        "--no-watch",
        "--no-push",
        "--json",
    ],
];

/// A fixture whose checkout `b` holds the accented files in spelling `from`
/// (on pushed branch `task` with `own.txt` for `pull`, on branch `pre`
/// otherwise), then main renames them to spelling `to`. Returns it with the
/// checkout that landed the rename, whose tree is the oracle.
async fn normalization_rename_fixture(
    command: &[&str],
    from: Form,
    to: Form,
    edit: bool,
) -> (Fixture, PathBuf) {
    let f = Fixture::new().await;
    f.land("accented", |a| accented_files(a, from));
    if command[0] == "pull" {
        f.start_task();
    } else {
        ok(f.run(&f.b, &["switch", "-c", "pre"]), "switch -c pre");
    }
    f.land("respell", |a| rename_accented(a, from, to, edit));
    let lander = f.root.join("lander-respell");
    (f, lander)
}

/// fb-661: main renames tracked files between Unicode normalization forms
/// (NFC `café.txt` -> NFD `café.txt` and back; a file, an executable, a
/// symlink and a directory). On a filesystem that folds normalization the
/// two spellings are one entry, and `pull`, `switch -c` and `start` deleted
/// the dropped spelling after writing the new one into it: exit 0, no file at
/// either spelling, `oak status` reporting a deletion that the next commit
/// would land on main. Each now leaves exactly main's tree, under main's
/// spelling byte for byte, with modes, a clean status, the expected refs,
/// and nothing but the branch's own work in its contribution.
#[tokio::test(flavor = "multi_thread")]
async fn a_unicode_normalization_rename_on_main_keeps_the_files() {
    let directions: [(Form, Form, &str); 2] = [(nfc, nfd, "NFC->NFD"), (nfd, nfc, "NFD->NFC")];
    for (from, to, direction) in directions {
        for command in SWITCH_COMMANDS {
            // Renamed and edited for `pull` (the parent sync's three-way
            // path), renamed only otherwise (the ticket's reproduction).
            let edit = command[0] == "pull";
            let (f, lander) = normalization_rename_fixture(command, from, to, edit).await;
            let folds = folds_normalization(&f.b);
            let respells = respells_in_place(&f.b);
            let label = format!(
                "{direction} {} folds={folds} respells={respells}",
                command.join(" ")
            );
            let mut expected = tree(&lander);
            assert!(
                expected.contains_key(&to("caf\u{e9}.txt"))
                    && !expected.contains_key(&from("caf\u{e9}.txt")),
                "{label}: the oracle holds main's spelling only"
            );
            if command[0] == "pull" {
                expected.insert("own.txt".into(), (b"own\n".to_vec(), "file"));
            }

            let output = ok(f.run(&f.b, command), &label);

            if folds && !respells {
                // The filesystem would not respell in place: every file is
                // there with main's bytes and mode under its old spelling,
                // the command says so, and status reports the spelling
                // difference as renames (no `.oak.tmp-*` is ever created).
                let mut held: Vec<_> = tree(&f.b).into_values().collect();
                let mut wanted: Vec<_> = expected.into_values().collect();
                held.sort();
                wanted.sort();
                assert_eq!(held, wanted, "{label}: main's bytes, old spelling");
                assert!(
                    tree(&f.b).keys().all(|p| !p.contains(".oak.tmp-")),
                    "{label}"
                );
                assert!(
                    text(&output).contains("keeps its spelling on disk"),
                    "{label}: warned: {}",
                    text(&output)
                );
                let changes = status_changes(&f.home, &f.b);
                assert!(
                    !changes.is_empty() && changes.iter().all(|(_, s)| s == "renamed"),
                    "{label}: {changes:?}"
                );
                assert_no_operation_state(&f.b);
                continue;
            }
            assert_eq!(tree(&f.b), expected, "{label}: names, bytes and modes");
            assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{label}");
            let (branch, head) = refs(&f.b);
            if command[0] == "pull" {
                assert_eq!(branch.as_deref(), Some("task"), "{label}");
                assert_eq!(contribution(&f.home, &f.b), ["own.txt"], "{label}");
            } else {
                assert_eq!(branch.as_deref(), Some("work"), "{label}");
                assert_eq!(head, Some(main_head(&f.b)), "{label}: {}", text(&output));
                assert_eq!(contribution(&f.home, &f.b), Vec::<String>::new(), "{label}");
            }
            assert_no_operation_state(&f.b);
        }
    }
}

/// The renamed file edited locally: the update would overwrite the edit, so
/// every command refuses before any write, as it already did (fb-661's
/// control), and the edit survives under its own spelling.
#[tokio::test(flavor = "multi_thread")]
async fn a_dirty_file_main_renames_between_normalization_forms_is_never_overwritten() {
    for command in SWITCH_COMMANDS {
        let (f, _) = normalization_rename_fixture(command, nfc, nfd, false).await;
        write(&f.b, &nfc("caf\u{e9}.txt"), "my local edit\n");
        let before = tree(&f.b);
        let refs_before = refs(&f.b);

        let output = f.run(&f.b, command);

        assert_eq!(output.status.code(), Some(4), "{}", text(&output));
        assert_eq!(
            refusal_code_and_path(&output).0,
            "local_changes_would_be_overwritten"
        );
        assert_eq!(tree(&f.b), before, "working tree changed by a refusal");
        assert_eq!(refs(&f.b), refs_before, "refs changed by a refusal");
        assert_no_operation_state(&f.b);
    }
}

/// An untracked NFD `naïve.txt` where main adds NFC `naïve.txt`: one file
/// where normalization folds, so the update refuses before any write and the
/// user's bytes survive; two files elsewhere, and both survive.
#[tokio::test(flavor = "multi_thread")]
async fn an_untracked_normalization_twin_of_a_path_main_adds_is_never_overwritten() {
    for command in SWITCH_COMMANDS {
        let f = Fixture::new().await;
        if command[0] == "pull" {
            f.start_task();
        }
        let folds = folds_normalization(&f.b);
        write(&f.b, &nfd("na\u{ef}ve.txt"), "the user's NFD file\n");
        f.land("nfc", |a| {
            write(a, &nfc("na\u{ef}ve.txt"), "main's NFC file\n")
        });
        let before = tree(&f.b);
        let refs_before = refs(&f.b);

        let output = f.run(&f.b, command);

        if folds {
            assert_refused_in(
                &f.b,
                &output,
                &before,
                &refs_before,
                &nfd("na\u{ef}ve.txt"),
                "untracked file whose name differs only in case or Unicode form from one the update creates",
            );
        } else {
            ok(output, "two files");
            assert_eq!(
                read(&f.b, &nfd("na\u{ef}ve.txt")).as_deref(),
                Some("the user's NFD file\n")
            );
            assert_eq!(
                read(&f.b, &nfc("na\u{ef}ve.txt")).as_deref(),
                Some("main's NFC file\n")
            );
        }
        assert_no_operation_state(&f.b);
    }
}

/// A sparse checkout whose cone is `dir` (one spelling) while main respells
/// that directory (NFC -> NFD, or case only) and edits a file in it. The new
/// spelling is outside the cone, so the update never writes it; on a folding
/// filesystem it still resolves to the in-cone directory. It must not be
/// taken for a renamed in-cone entry: that renamed the cone's directory out
/// of the cone, the branch's own `own.txt` read as deleted and the next
/// commit dropped it (QA H1 on the first fb-661 fix; the case-only variant
/// already failed before it).
#[tokio::test(flavor = "multi_thread")]
async fn a_respelling_outside_a_sparse_cone_never_moves_the_cone() {
    let renames: [(String, String); 2] = [
        (nfc("r\u{e9}sum\u{e9}"), nfd("r\u{e9}sum\u{e9}")),
        ("Docs".to_string(), "docs".to_string()),
    ];
    for (old, new) in renames {
        for pull in [true, false] {
            let label = format!("{old:?} -> {new:?} pull={pull}");
            let f = Fixture::new().await;
            f.land("dir", |a| write(a, &format!("{old}/a.txt"), "old\n"));
            let b = f.root.join("sparse");
            ok(
                f.run(
                    &f.root,
                    &[
                        "clone",
                        "t/r",
                        b.to_str().unwrap(),
                        "-r",
                        &f.base,
                        "--path",
                        &old,
                    ],
                ),
                "sparse clone",
            );
            let own = format!("{old}/own.txt");
            if pull {
                ok(
                    f.run(&b, &["start", "task", "--name", "task", "--no-watch"]),
                    "start",
                );
                write(&b, &own, "own\n");
                ok(f.run(&b, &["commit"]), "commit own");
                ok(f.run(&b, &["push"]), "push own");
            }
            f.land("respell", |a| {
                std::fs::rename(a.join(&old), a.join("respell-tmp")).unwrap();
                std::fs::rename(a.join("respell-tmp"), a.join(&new)).unwrap();
                write(a, &format!("{new}/a.txt"), "main edit\n");
            });

            let command: &[&str] = if pull {
                &["pull", "--json"]
            } else {
                &["switch", "-c", "work", "--json"]
            };
            ok(f.run(&b, command), &label);

            let mut expected = Tree::new();
            if pull {
                expected.insert(own.clone(), (b"own\n".to_vec(), "file"));
            }
            assert_eq!(tree(&b), expected, "{label}: only the cone's own files");
            assert_eq!(status_changes(&f.home, &b), Vec::new(), "{label}");
            let head = refs(&b).1;
            let _ = f.run(&b, &["commit", "--json"]);
            assert_eq!(refs(&b).1, head, "{label}: nothing to commit");
            let expected_contribution = if pull { vec![own.clone()] } else { vec![] };
            assert_eq!(contribution(&f.home, &b), expected_contribution, "{label}");
            assert_no_operation_state(&b);
        }
    }
}
