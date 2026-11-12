//! A working-tree update killed part-way must be detectable, must not be
//! committable, and must recover with the command Oak names.
//!
//! Regression: `kill -9` of `oak pull` while it wrote files left a tree
//! holding part of the incoming snapshot (plus a `.oak.tmp-<uuid>` sibling of
//! the file being written). `oak status`, `oak agent state` and `oak conflict
//! status` reported nothing in progress, `agent state` recommended `oak
//! commit`, and following that advice put the torn tree — temp files
//! included, and on 0.112.0 the not-yet-written files as deletions — on the
//! branch and then on main.
//!
//! Runs the real binary against a real loopback `oak serve`. The kill is
//! `OAK_TEST_CRASH_AT` (debug builds only), which makes the process die as
//! `kill -9` would at a named point of the materialization.
//!
//! The tests named `review_N_*` pin the numbered findings of the independent
//! review of the first version of this fix.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use oak_core::{Hash, Repository, SqliteRepository};
use serde_json::Value;

const SERVE_TOKEN: &str = "interrupted-update-token";
const TEMP_NAME: &str = ".oak.tmp-0b0e7c7e-3f0a-4c55-9d5c-2f6c1a0d9e11";
const PAYLOAD_FILES: usize = 20;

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

fn oak_env(home: &Path, cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    oak_cmd(home, cwd, args)
        .envs(envs.iter().copied())
        .output()
        .unwrap()
}

/// Run `oak` so that it dies at `point`, as an agent harness's `kill -9`
/// would.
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

fn ok(output: Output, label: &str) -> Output {
    assert!(
        output.status.success(),
        "{label} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .or_else(|_| serde_json::from_slice(&output.stderr))
        .unwrap_or_else(|_| {
            panic!(
                "expected one JSON document: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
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
    panic!(
        "oak serve at {base} did not answer; stderr={}",
        std::fs::read_to_string(&stderr_path).unwrap_or_default()
    );
}

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn payload(i: usize) -> String {
    format!("payload {i}\n").repeat(200 + i)
}

type Tree = BTreeMap<String, (Vec<u8>, &'static str)>;

/// Every file of the working tree (outside `.oak/`), under its exact
/// spelling, with its bytes (a symlink's target) and kind: the exact tree,
/// so a comparison catches a missing file, a stray one, a wrong byte, a lost
/// executable bit and a changed spelling alike.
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
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                walk(root, &path, out);
            } else if file_type.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(
                    relative,
                    (target.to_string_lossy().into_owned().into_bytes(), "link"),
                );
            } else {
                #[cfg(unix)]
                let executable = {
                    use std::os::unix::fs::PermissionsExt;
                    entry.metadata().unwrap().permissions().mode() & 0o111 != 0
                };
                #[cfg(not(unix))]
                let executable = false;
                out.insert(
                    relative,
                    (
                        std::fs::read(&path).unwrap(),
                        if executable { "exe" } else { "file" },
                    ),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn assert_same_tree(actual: &Path, expected: &Tree, label: &str) {
    let actual = tree(actual);
    let names = |t: &Tree| t.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&actual), names(expected), "{label}: file list");
    for (path, content) in expected {
        assert!(actual[path] == *content, "{label}: content of {path}");
    }
}

fn temp_files(dir: &Path) -> Vec<String> {
    tree(dir)
        .into_keys()
        .filter(|path| path.contains(".oak.tmp-"))
        .collect()
}

fn head(dir: &Path) -> Hash {
    let repo = SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap();
    let branch = repo.get_current_branch_name().unwrap().unwrap();
    repo.get_branch_head(&branch).unwrap().unwrap()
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

struct Fixture {
    _temp: tempfile::TempDir,
    serve: Option<ChildGuard>,
    base: String,
    home: PathBuf,
    root: PathBuf,
    /// Checkout on branch `task`, one commit (`mine.txt`) pushed, behind main.
    b: PathBuf,
    /// The checkout that moved main.
    a: PathBuf,
}

impl Fixture {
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

    /// Land one more change on main from checkout `a`.
    fn move_main(&self, file: &str, content: &str) {
        ok(
            oak(
                &self.home,
                &self.a,
                &["start", "more", "--name", "more", "--no-watch"],
            ),
            "start more",
        );
        write(&self.a, file, content);
        ok(oak(&self.home, &self.a, &["commit"]), "commit more");
        ok(oak(&self.home, &self.a, &["merge"]), "merge more");
    }
}

fn plain_base(seed: &Path) {
    write(seed, "a.txt", "a v1\n");
    write(seed, "b.txt", "b v1\n");
    write(seed, "dir/c.txt", "c v1\n");
    write(seed, "gone.txt", "gone\n");
}

fn plain_incoming(a: &Path) {
    write(a, "a.txt", "a v2 from main\n");
    std::fs::remove_file(a.join("gone.txt")).unwrap();
    for i in 0..PAYLOAD_FILES {
        write(a, &format!("big/f{i:03}.bin"), &payload(i));
    }
}

/// `t/r` whose main holds `base`; checkout `b` on pushed branch `task`; then
/// main moves by `incoming`.
async fn fixture_with(base: fn(&Path), incoming: fn(&Path)) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let seed = root.join("seed");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    let (serve, base_url) = start_serve(&root.join("serve-data")).await;

    ok(oak(&home, &seed, &["init", "."]), "init");
    base(&seed);
    ok(oak(&home, &seed, &["commit"]), "seed commit");
    ok(
        oak(&home, &seed, &["push", "--repo", "t/r", "-r", &base_url]),
        "seed push",
    );
    ok(oak(&home, &seed, &["merge"]), "seed merge");

    let f = Fixture {
        _temp: temp,
        serve: Some(serve),
        base: base_url,
        home,
        root,
        b: PathBuf::new(),
        a: PathBuf::new(),
    };
    let b = f.clone("b");
    ok(
        oak(
            &f.home,
            &b,
            &["start", "my task", "--name", "task", "--no-watch"],
        ),
        "start task",
    );
    write(&b, "mine.txt", "mine\n");
    ok(oak(&f.home, &b, &["commit"]), "task commit");
    ok(oak(&f.home, &b, &["push"]), "task push");

    let a = f.clone("a");
    ok(
        oak(
            &f.home,
            &a,
            &["start", "payload", "--name", "payload", "--no-watch"],
        ),
        "start payload",
    );
    incoming(&a);
    ok(oak(&f.home, &a, &["commit"]), "payload commit");
    ok(oak(&f.home, &a, &["merge"]), "payload merge");

    Fixture { b, a, ..f }
}

/// Main: `a.txt` modified, `gone.txt` deleted, `big/` added.
async fn fixture() -> Fixture {
    fixture_with(plain_base, plain_incoming).await
}

/// Uncommitted work that exists before the pull and must survive it: an
/// edited tracked file, an untracked file, and a deleted tracked file.
fn make_user_changes(b: &Path) {
    write(b, "b.txt", "b edited by the user\n");
    write(b, "untracked.txt", "untracked by the user\n");
    std::fs::remove_file(b.join("dir/c.txt")).unwrap();
}

fn user_changes() -> Vec<(String, String)> {
    vec![
        ("b.txt".to_string(), "modified".to_string()),
        ("dir/c.txt".to_string(), "deleted".to_string()),
        ("untracked.txt".to_string(), "added".to_string()),
    ]
}

/// The tree `b` must hold once main is pulled in over the user's changes.
fn expected_after_pull(before: &Tree) -> Tree {
    let mut expected = before.clone();
    expected.insert("a.txt".into(), (b"a v2 from main\n".to_vec(), "file"));
    expected.remove("gone.txt");
    for i in 0..PAYLOAD_FILES {
        expected.insert(
            format!("big/f{i:03}.bin"),
            (payload(i).into_bytes(), "file"),
        );
    }
    expected
}

const PULL_RECOVERY: [&str; 2] = ["oak pull --abort", "oak pull"];
const ABORT_ONLY: [&str; 1] = ["oak pull --abort"];

/// Every report names the interrupted operation and the recovery commands,
/// the non-destructive one first, and none recommends recording the tree.
fn assert_interrupted(f: &Fixture, dir: &Path, operation: &str, commands: &[&str]) {
    let commands: Vec<Value> = commands.iter().map(|c| Value::from(*c)).collect();
    let status = ok_json(&f.home, dir, &["status", "--json"]);
    let progress = &status["progress_state"];
    assert_eq!(progress["in_progress"], true, "status: {status}");
    assert_eq!(progress["kind"], "interrupted_update", "status: {status}");
    assert_eq!(progress["interrupted_operation"], operation, "{status}");
    assert_eq!(
        progress["next_commands"],
        Value::from(commands.clone()),
        "{status}"
    );

    let compact = ok_json(&f.home, dir, &["status", "--json", "--compact"]);
    assert_eq!(compact["progress_state"]["kind"], "interrupted_update");
    assert_eq!(compact["recommended_next_commands"][0], commands[0]);

    let agent = ok_json(&f.home, dir, &["agent", "state", "--json"]);
    assert_eq!(agent["progress_state"]["kind"], "interrupted_update");
    assert_eq!(agent["progress_state"]["interrupted_operation"], operation);
    assert_eq!(
        agent["recommended_next_commands"],
        Value::from(commands.clone()),
        "agent state: {agent}"
    );
    assert_eq!(agent["finish_eligible"], false, "agent state: {agent}");
    assert_eq!(agent["blocking_reason"], "interrupted_update", "{agent}");

    let conflict = ok_json(&f.home, dir, &["conflict", "status", "--json"]);
    assert_eq!(conflict["in_progress"], true, "conflict status: {conflict}");
    assert_eq!(conflict["kind"], "interrupted_update");
    assert_eq!(conflict["recommended_next_commands"], Value::from(commands));

    // Review 8: `oak diff --json` is not a side door to `oak commit`.
    let diff = ok_json(&f.home, dir, &["diff", "--json"]);
    let recommended = diff["recommended_next_commands"].to_string();
    assert!(!recommended.contains("oak commit"), "diff: {recommended}");
}

/// Nothing may record, publish, or rewrite the tree until it is recovered:
/// each attempt fails with the typed error and exit code 4 (the working tree
/// blocked the operation), and moves nothing. `oak fetch`, which leaves the
/// tree alone, still runs.
fn assert_refused(f: &Fixture, dir: &Path) {
    let before_head = head(dir);
    let before_tree = tree(dir);
    let record = std::fs::read(dir.join(".oak/WORKTREE_UPDATE")).unwrap();
    let desc = f.root.join("desc.txt");
    std::fs::write(&desc, "a description\n").unwrap();
    let attempts: [&[&str]; 7] = [
        &["commit", "--json"],
        &["commit", "--push", "--json"],
        &["finish", "--desc-file", desc.to_str().unwrap(), "--json"],
        &["change", "capture", "--json"],
        &["reset", "--force"],
        &["restore", "--force"],
        &["switch", "-c", "elsewhere"],
    ];
    for args in attempts {
        let output = oak(&f.home, dir, args);
        let label = args.join(" ");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.status.code(),
            Some(4),
            "`oak {label}` must be refused: {text}"
        );
        assert!(text.contains("oak pull --abort"), "`oak {label}`: {text}");
        if args.contains(&"--json") {
            assert!(
                text.contains("interrupted_worktree_update"),
                "`oak {label}`: {text}"
            );
        }
    }
    let commit = json(&oak(&f.home, dir, &["commit", "--json"]));
    assert_eq!(commit["error"]["code"], "interrupted_worktree_update");
    assert_eq!(
        commit["error"]["recommended_next_commands"][0],
        "oak pull --abort"
    );
    if f.serve.is_some() {
        ok(oak(&f.home, dir, &["fetch"]), "fetch while interrupted");
    }
    assert_eq!(head(dir), before_head, "a refused command moved the branch");
    assert_same_tree(dir, &before_tree, "a refused command changed the tree");
    assert_eq!(
        std::fs::read(dir.join(".oak/WORKTREE_UPDATE")).unwrap(),
        record,
        "a refused command changed the record"
    );
}

fn run_verbatim(f: &Fixture, dir: &Path, command: &str) -> Output {
    let mut words = command.split_whitespace();
    assert_eq!(words.next(), Some("oak"));
    let args: Vec<&str> = words.collect();
    ok(oak(&f.home, dir, &args), command)
}

fn assert_recovered(f: &Fixture, dir: &Path) {
    assert!(!dir.join(".oak/WORKTREE_UPDATE").exists());
    assert_eq!(temp_files(dir), Vec::<String>::new());
    assert_eq!(staged_files(dir), 0);
    let status = ok_json(&f.home, dir, &["status", "--json"]);
    assert_eq!(status["progress_state"]["in_progress"], false, "{status}");
    let conflict = ok_json(&f.home, dir, &["conflict", "status", "--json"]);
    assert_eq!(conflict["in_progress"], false, "{conflict}");
}

/// Files in the staging directory under `.oak/`.
fn staged_files(dir: &Path) -> usize {
    std::fs::read_dir(dir.join(".oak/worktree-tmp"))
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// The whole incident, at one kill point: kill the pull, check every report,
/// check nothing can record the tree, recover with one of the recommended
/// commands verbatim, check the exact tree, then land the branch and check
/// main.
async fn pull_killed_at(point: &str, recover_with: usize) {
    let f = fixture().await;
    make_user_changes(&f.b);
    let before = tree(&f.b);
    let before_head = head(&f.b);

    oak_killed_at(&f.home, &f.b, &["pull", "--json"], point);

    assert_eq!(head(&f.b), before_head, "refs are published after the tree");
    assert_eq!(temp_files(&f.b), Vec::<String>::new());
    assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);
    assert_refused(&f, &f.b);

    run_verbatim(&f, &f.b, PULL_RECOVERY[recover_with]);
    assert_recovered(&f, &f.b);
    if recover_with == 0 {
        // `--abort` only recovers: exactly the tree from before the pull.
        assert_same_tree(&f.b, &before, "after --abort");
        assert_eq!(head(&f.b), before_head);
        assert_eq!(status_changes(&f.home, &f.b), user_changes());
        ok(oak(&f.home, &f.b, &["pull"]), "pull after abort");
    }
    let expected = expected_after_pull(&before);
    assert_same_tree(&f.b, &expected, "after recovery and pull");
    assert_eq!(status_changes(&f.home, &f.b), user_changes());
    assert_ne!(head(&f.b), before_head, "the pull synced main in");

    // The path that damaged main: commit, pull, merge. Main must hold
    // exactly the payload plus this branch's real work.
    ok(oak(&f.home, &f.b, &["commit", "--json"]), "commit");
    let pull = ok_json(&f.home, &f.b, &["pull", "--json"]);
    assert_eq!(pull["parent_sync"], "up_to_date", "{pull}");
    ok(oak(&f.home, &f.b, &["merge", "--json"]), "merge");
    let verify = f.clone("verify");
    assert_same_tree(&verify, &expected, "main after merge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_killed_before_the_first_file_is_detected_and_recovers() {
    pull_killed_at("materialize:before", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_killed_midway_is_detected_and_recovers() {
    pull_killed_at("materialize:7", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_killed_midway_recovers_with_plain_pull_too() {
    pull_killed_at("materialize:7", 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_killed_after_the_last_file_before_refs_is_detected_and_recovers() {
    pull_killed_at("materialize:after", 0).await;
}

/// A file being written lives under `.oak/` until its rename, so a process
/// killed mid-file leaves nothing in the working tree to see or commit, and
/// recovery clears the staging directory. (Review 9: no ignore rule hides
/// such names, so a file the user has under one stays visible.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_killed_mid_file_leaves_no_temp_file_in_the_tree() {
    let f = fixture().await;
    let before = tree(&f.b);
    oak_killed_at(&f.home, &f.b, &["pull"], "write:staged");
    assert_eq!(
        staged_files(&f.b),
        1,
        "the half-written file is under .oak/"
    );
    assert_same_tree(&f.b, &before, "nothing reached the tree");
    assert_eq!(status_changes(&f.home, &f.b), Vec::new());
    assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);

    ok(oak(&f.home, &f.b, &["pull", "--abort"]), "abort");
    assert_recovered(&f, &f.b);

    write(&f.b, TEMP_NAME, "a file the user really has\n");
    assert_eq!(
        status_changes(&f.home, &f.b),
        vec![(TEMP_NAME.to_string(), "added".to_string())]
    );
}

/// A recovery that is itself killed is still recoverable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_recovery_recovers_on_the_next_try() {
    let f = fixture().await;
    let before = tree(&f.b);
    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:12");
    // The abort dies while putting files back.
    oak_killed_at(&f.home, &f.b, &["pull", "--abort"], "materialize:before");
    assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);
    // A recovering pull rolls back, then dies part-way through its own update.
    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:3");
    assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);
    ok(oak(&f.home, &f.b, &["pull", "--abort"]), "abort");
    assert_recovered(&f, &f.b);
    assert_same_tree(&f.b, &before, "after three kills");
    assert_eq!(status_changes(&f.home, &f.b), Vec::new());
    // Nothing left to abort: the same command now says so.
    assert!(!oak(&f.home, &f.b, &["pull", "--abort"]).status.success());
    ok(oak(&f.home, &f.b, &["pull"]), "pull");
    assert_same_tree(&f.b, &expected_after_pull(&before), "pulled");
}

/// The branch's own fast-forward (a peer pushed to it) refuses a dirty tree,
/// so without recovery the files a killed pull had written would block every
/// retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_branch_fast_forward_recovers_with_pull() {
    let f = fixture().await;
    let peer = f.root.join("peer");
    ok(
        oak(
            &f.home,
            &f.root,
            &[
                "clone",
                "t/r",
                peer.to_str().unwrap(),
                "-r",
                &f.base,
                "--branch",
                "task",
            ],
        ),
        "clone peer",
    );
    // `b` moves the branch: it syncs main in and pushes.
    ok(oak(&f.home, &f.b, &["pull"]), "pull");
    write(&f.b, "mine.txt", "mine v2\n");
    ok(oak(&f.home, &f.b, &["commit"]), "commit");
    ok(oak(&f.home, &f.b, &["push"]), "push");
    let expected = tree(&f.b);
    let before_head = head(&peer);

    for point in ["materialize:5", "materialize:after"] {
        oak_killed_at(&f.home, &peer, &["pull", "--branch-only"], point);
        assert_eq!(head(&peer), before_head);
        assert_interrupted(&f, &peer, "pull", &PULL_RECOVERY);
        assert_refused(&f, &peer);
    }
    ok(oak(&f.home, &peer, &["pull"]), "recovering pull");
    assert_recovered(&f, &peer);
    assert_same_tree(&peer, &expected, "fast-forwarded peer");
    assert_eq!(head(&peer), head(&f.b));
    assert_eq!(status_changes(&f.home, &peer), Vec::new());
}

/// `oak reset` and `oak restore` write toward the head the refs named all
/// along, so a killed one leaves ordinary uncommitted state — but it is
/// still reported, still blocks a commit, and is only ever cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_reset_and_restore_are_detected_and_cleared() {
    let f = fixture().await;
    for (operation, args) in [
        ("reset", vec!["reset", "--force"]),
        ("restore", vec!["restore", "--force"]),
    ] {
        write(&f.b, "a.txt", "edited a\n");
        write(&f.b, "b.txt", "edited b\n");
        write(&f.b, "dir/c.txt", "edited c\n");
        oak_killed_at(&f.home, &f.b, &args, "materialize:1");

        assert_interrupted(&f, &f.b, operation, &ABORT_ONLY);
        assert_refused(&f, &f.b);
        let receipt = ok_json(&f.home, &f.b, &["pull", "--abort", "--json"]);
        assert_eq!(receipt["recovered"]["action"], "cleared", "{receipt}");
        assert_recovered(&f, &f.b);
        // The files it had not reached are still the user's edits, to keep
        // or to discard by running the command again.
        assert!(!status_changes(&f.home, &f.b).is_empty());
        ok(oak(&f.home, &f.b, &args), operation);
        assert_eq!(status_changes(&f.home, &f.b), Vec::new());
    }
}

/// A sparse-cone change stores the new cone before its files are on disk, so
/// a killed one would leave in-cone files reading as deleted. Recovery puts
/// back both the files and the cone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_sparse_change_rolls_back_files_and_cone() {
    let f = fixture().await;
    let sparse = f.root.join("sparse");
    ok(
        oak(
            &f.home,
            &f.root,
            &[
                "clone",
                "t/r",
                sparse.to_str().unwrap(),
                "-r",
                &f.base,
                "--path",
                "dir",
            ],
        ),
        "sparse clone",
    );
    let cone = |dir: &Path| ok_json(&f.home, dir, &["sparse", "show", "--json"]);

    for (args, point) in [
        // Widening, killed with some of the new files written.
        (["sparse", "add", "big"], "materialize:5"),
        // Narrowing, killed after the leaving files were removed.
        (["sparse", "remove", "dir"], "materialize:before"),
    ] {
        let before = tree(&sparse);
        let cone_before = cone(&sparse);
        oak_killed_at(&f.home, &sparse, &args, point);
        assert_ne!(tree(&sparse), before, "{args:?}: the kill left a torn tree");

        assert_interrupted(&f, &sparse, "sparse", &ABORT_ONLY);
        assert_refused(&f, &sparse);
        run_verbatim(&f, &sparse, ABORT_ONLY[0]);

        assert_recovered(&f, &sparse);
        assert_same_tree(&sparse, &before, "sparse rollback");
        assert_eq!(cone(&sparse), cone_before, "{args:?}: the cone is back");
        assert_eq!(status_changes(&f.home, &sparse), Vec::new(), "{args:?}");

        ok(oak(&f.home, &sparse, &args), "sparse change, rerun");
        assert_eq!(status_changes(&f.home, &sparse), Vec::new(), "{args:?}");
    }
    assert!(sparse.join("big/f000.bin").exists());
    assert!(!sparse.join("dir/c.txt").exists());
}

/// A pull that stops on a conflict writes the conflicted tree and only then
/// `SYNC_HEAD`. Killed in between, there is no sync to continue or abort —
/// only a half-written tree — so it is rolled back and the retry reaches the
/// ordinary conflict flow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_conflict_write_out_recovers_into_the_normal_conflict_flow() {
    let f = fixture().await;
    write(&f.b, "a.txt", "a changed on the branch\n");
    ok(oak(&f.home, &f.b, &["commit"]), "commit");
    let before = tree(&f.b);
    let before_head = head(&f.b);

    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:6");
    assert!(!f.b.join(".oak/SYNC_HEAD").exists());
    assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);
    assert_refused(&f, &f.b);

    let pull = oak(&f.home, &f.b, &["pull"]);
    assert_eq!(
        pull.status.code(),
        Some(5),
        "the retry stops on the conflict"
    );
    assert!(!f.b.join(".oak/WORKTREE_UPDATE").exists());
    let conflict = ok_json(&f.home, &f.b, &["conflict", "status", "--json"]);
    assert_eq!(conflict["kind"], "sync", "{conflict}");
    assert_eq!(conflict["conflict_paths"][0], "a.txt", "{conflict}");
    assert_eq!(temp_files(&f.b), Vec::<String>::new());

    let receipt = ok_json(&f.home, &f.b, &["pull", "--abort", "--json"]);
    assert_eq!(receipt["sync_aborted"], true, "{receipt}");
    assert_same_tree(&f.b, &before, "after aborting the sync");
    assert_eq!(head(&f.b), before_head);
    assert_eq!(status_changes(&f.home, &f.b), Vec::new());
}

/// Review 1. `oak merge` moves the checkout to a fresh branch at main's new
/// head and only then resets the tree. Killed in that reset, the refs
/// already name the new snapshot, so "recover" must mean "finish writing
/// it": clearing the record would leave the unwritten files reading as
/// edits that revert main, and the next commit and merge would land them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1_merge_killed_in_its_post_merge_reset_is_completed_not_cleared() {
    for point in ["materialize:before", "materialize:3", "materialize:after"] {
        let f = fixture().await;
        let mut expected = expected_after_pull(&tree(&f.b));
        expected.insert("mine.txt".into(), (b"mine\n".to_vec(), "file"));

        oak_killed_at(&f.home, &f.b, &["merge", "--json"], point);
        assert_interrupted(&f, &f.b, "merge", &ABORT_ONLY);
        assert_refused(&f, &f.b);

        let receipt = ok_json(&f.home, &f.b, &["pull", "--abort", "--json"]);
        assert_eq!(
            receipt["recovered"]["action"], "completed",
            "{point}: {receipt}"
        );
        assert_eq!(
            receipt["recovered"]["preserved"],
            Value::from(Vec::<Value>::new())
        );
        assert_recovered(&f, &f.b);
        assert_same_tree(&f.b, &expected, &format!("{point}: tree after recovery"));
        assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{point}");

        // Following every recommendation from here cannot damage main.
        let _ = oak(&f.home, &f.b, &["commit", "--json"]);
        ok(oak(&f.home, &f.b, &["pull", "--json"]), "pull");
        let verify = f.clone("verify");
        assert_same_tree(&verify, &expected, &format!("{point}: main"));
    }
}

fn transitions_base(seed: &Path) {
    write(seed, "keep.txt", "keep\n");
    write(seed, "dir2file/x.txt", "x\n");
    write(seed, "file2dir", "f2d\n");
    write(seed, "mod.txt", "old\n");
    write(seed, "exe.sh", "#!/bin/sh\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("keep.txt", seed.join("link")).unwrap();
}

fn transitions_incoming(a: &Path) {
    std::fs::remove_dir_all(a.join("dir2file")).unwrap();
    write(a, "dir2file", "now a file\n");
    std::fs::remove_file(a.join("file2dir")).unwrap();
    write(a, "file2dir/y.txt", "y\n");
    write(a, "file2dir/z.txt", "z\n");
    write(a, "mod.txt", "NEW\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(a.join("exe.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(a.join("link")).unwrap();
        std::os::unix::fs::symlink("mod.txt", a.join("link")).unwrap();
    }
    write(a, "newdir/n.txt", "n\n");
}

/// Review 2. A tracked file the update replaced with a directory (and the
/// reverse), a mode change and a retargeted symlink all come back, at every
/// kill point, including when the recovery itself is killed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_2_file_and_directory_swaps_are_rolled_back() {
    for point in [
        "materialize:1",
        "materialize:3",
        "materialize:5",
        "materialize:after",
    ] {
        let f = fixture_with(transitions_base, transitions_incoming).await;
        let before = tree(&f.b);
        oak_killed_at(&f.home, &f.b, &["pull"], point);
        assert_ne!(tree(&f.b), before, "{point}: torn");
        // A recovery killed after it removed the update's files.
        oak_killed_at(&f.home, &f.b, &["pull", "--abort"], "materialize:after");
        assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);

        let receipt = ok_json(&f.home, &f.b, &["pull", "--abort", "--json"]);
        assert_eq!(
            receipt["recovered"]["preserved"],
            Value::from(Vec::<Value>::new()),
            "{point}: {receipt}"
        );
        assert_recovered(&f, &f.b);
        assert_same_tree(&f.b, &before, &format!("{point}: rolled back"));
        assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{point}");

        ok(oak(&f.home, &f.b, &["pull"]), "pull");
        let mut expected = tree(&f.a);
        expected.insert("mine.txt".into(), (b"mine\n".to_vec(), "file"));
        assert_same_tree(&f.b, &expected, &format!("{point}: pulled"));
    }
}

fn case_base(seed: &Path) {
    write(seed, "Case.txt", "case old\n");
    write(seed, "Dir/inner.txt", "inner old\n");
    write(seed, "z.txt", "z old\n");
}

fn case_incoming(a: &Path) {
    std::fs::rename(a.join("Case.txt"), a.join("case.tmp")).unwrap();
    std::fs::rename(a.join("case.tmp"), a.join("case.txt")).unwrap();
    write(a, "case.txt", "case NEW\n");
    std::fs::rename(a.join("Dir"), a.join("dirtmp")).unwrap();
    std::fs::rename(a.join("dirtmp"), a.join("dir")).unwrap();
    write(a, "z.txt", "z NEW\n");
}

/// Review 3. On a case-insensitive filesystem the incoming spelling reaches
/// the old file; a rollback must leave the old spelling with the old bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_3_a_case_only_rename_is_rolled_back() {
    let probe = tempfile::tempdir().unwrap();
    std::fs::write(probe.path().join("Probe"), "").unwrap();
    if !probe.path().join("probe").exists() {
        return; // case-sensitive filesystem: nothing aliases
    }
    for point in ["materialize:1", "materialize:2", "materialize:after"] {
        let f = fixture_with(case_base, case_incoming).await;
        let before = tree(&f.b);
        oak_killed_at(&f.home, &f.b, &["pull"], point);
        ok(oak(&f.home, &f.b, &["pull", "--abort"]), "abort");
        assert_recovered(&f, &f.b);
        assert_same_tree(&f.b, &before, &format!("{point}: spelling and bytes"));
        assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{point}");
        let before_head = head(&f.b);
        let _ = oak(&f.home, &f.b, &["commit", "--json"]);
        assert_eq!(head(&f.b), before_head, "{point}: nothing to commit");
    }
}

/// `s` with its accented letters in NFC (precomposed) form.
fn nfc(s: &str) -> String {
    s.replace("e\u{301}", "\u{e9}")
}

/// `s` with its accented letters in NFD (decomposed) form.
fn nfd(s: &str) -> String {
    s.replace('\u{e9}', "e\u{301}")
}

fn normalization_base(seed: &Path) {
    write(seed, &nfc("caf\u{e9}.txt"), "caf\u{e9} old\n");
    write(seed, &nfc("r\u{e9}sum\u{e9}/cv.txt"), "cv old\n");
    write(seed, "z.txt", "z old\n");
}

fn normalization_incoming(a: &Path) {
    for name in ["caf\u{e9}.txt", "r\u{e9}sum\u{e9}"] {
        std::fs::rename(a.join(nfc(name)), a.join("respell.tmp")).unwrap();
        std::fs::rename(a.join("respell.tmp"), a.join(nfd(name))).unwrap();
    }
    write(a, &nfd("caf\u{e9}.txt"), "caf\u{e9} NEW\n");
    write(a, "z.txt", "z NEW\n");
}

/// fb-661, interrupted. Main renames `café.txt` and `résumé/` from NFC to
/// NFD (the file edited too). Where normalization folds, the incoming
/// spelling reaches the old file: killed after any write, after the dropped
/// paths are deleted but before the renamed ones are respelled, or at the
/// end, the file is never lost — some spelling holds the old or the new
/// bytes — and both recoveries end exactly right: `--abort` puts back the
/// old spelling and bytes, a resumed `pull` lands main's (under main's
/// spelling where the filesystem respells in place; elsewhere under the old
/// one, every byte present, and no temporary name ever created).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_unicode_normalization_rename_is_never_lost_when_interrupted() {
    let probe = tempfile::tempdir().unwrap();
    std::fs::write(probe.path().join(nfc("probe-\u{e9}")), "").unwrap();
    let folds = probe.path().join(nfd("probe-\u{e9}")).exists();
    // Where renaming one spelling onto the other is a no-op (case-sensitive
    // APFS) the file keeps its old spelling, with main's bytes.
    std::fs::rename(
        probe.path().join(nfc("probe-\u{e9}")),
        probe.path().join(nfd("probe-\u{e9}")),
    )
    .unwrap();
    let respells = std::fs::read_dir(probe.path())
        .unwrap()
        .any(|e| e.unwrap().file_name() == std::ffi::OsString::from(nfd("probe-\u{e9}")));
    let points = [
        "materialize:1",
        "materialize:2",
        "materialize:deleted",
        "materialize:after",
    ];
    for point in points {
        for (recover_with, recovery) in PULL_RECOVERY.iter().enumerate() {
            let label = format!("{point} {recovery} folds={folds} respells={respells}");
            let f = fixture_with(normalization_base, normalization_incoming).await;
            let before = tree(&f.b);
            let before_head = head(&f.b);
            oak_killed_at(&f.home, &f.b, &["pull"], point);
            let torn = tree(&f.b);
            // Under one spelling or the other, never gone.
            assert!(
                torn.values().any(|(bytes, _)| {
                    bytes == "caf\u{e9} old\n".as_bytes() || bytes == "caf\u{e9} NEW\n".as_bytes()
                }),
                "{label}: the only copy was lost: {:?}",
                torn.keys().collect::<Vec<_>>()
            );
            assert_eq!(temp_files(&f.b), Vec::<String>::new(), "{label}");
            assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);

            run_verbatim(&f, &f.b, recovery);
            assert_recovered(&f, &f.b);
            if recover_with == 0 {
                assert_same_tree(&f.b, &before, &format!("{label}: spelling and bytes"));
                assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{label}");
                assert_eq!(head(&f.b), before_head, "{label}");
                ok(oak(&f.home, &f.b, &["pull"]), "pull after abort");
            }
            let mut expected = tree(&f.a);
            expected.insert("mine.txt".into(), (b"mine\n".to_vec(), "file"));
            if respells {
                assert_same_tree(&f.b, &expected, &format!("{label}: main's spelling"));
                assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{label}");
            } else {
                // Every byte of main's tree, the renamed paths still under
                // their old (NFC) spelling, which status reports as renamed.
                let mut held: Vec<_> = tree(&f.b).into_values().collect();
                let mut wanted: Vec<_> = expected.into_values().collect();
                held.sort();
                wanted.sort();
                assert_eq!(held, wanted, "{label}: main's bytes, old spelling");
                assert!(tree(&f.b).contains_key(&nfc("caf\u{e9}.txt")), "{label}");
            }
            assert_eq!(temp_files(&f.b), Vec::<String>::new(), "{label}");
            assert_ne!(head(&f.b), before_head, "{label}: main synced in");
        }
    }
}

/// Review 4. A record that cannot be read (empty, truncated, not JSON) or
/// that a newer oak wrote is never treated as "nothing to recover": every
/// report still shows it, every command is still refused, `--abort` fails
/// with the typed error, and neither the record nor the tree changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_4_an_unreadable_record_stays_blocking() {
    let f = fixture().await;
    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:7");
    let record_path = f.b.join(".oak/WORKTREE_UPDATE");
    let record = std::fs::read(&record_path).unwrap();
    let mut newer: Value = serde_json::from_slice(&record).unwrap();
    newer["version"] = Value::from(99);
    let cases: [(Vec<u8>, &str); 4] = [
        (Vec::new(), "oak diff --json"),
        (record[..record.len() / 2].to_vec(), "oak diff --json"),
        (b"\x00\xff not json".to_vec(), "oak diff --json"),
        (serde_json::to_vec(&newer).unwrap(), "oak upgrade"),
    ];
    for (damaged, next) in cases {
        std::fs::write(&record_path, &damaged).unwrap();
        let torn = tree(&f.b);
        let before_head = head(&f.b);

        let status = ok_json(&f.home, &f.b, &["status", "--json"]);
        assert_eq!(status["progress_state"]["kind"], "interrupted_update");
        assert_eq!(status["progress_state"]["next_commands"][0], next);
        let agent = ok_json(&f.home, &f.b, &["agent", "state", "--json"]);
        assert_eq!(agent["recommended_next_commands"][0], next, "{agent}");

        for args in [
            &["pull", "--abort", "--json"][..],
            &["pull", "--json"],
            &["commit", "--json"],
        ] {
            let output = oak(&f.home, &f.b, args);
            assert_eq!(output.status.code(), Some(4), "{args:?}");
            let body = json(&output);
            assert_eq!(
                body["error"]["code"], "interrupted_worktree_update",
                "{body}"
            );
            assert_eq!(body["error"]["recommended_next_commands"][0], next);
        }
        assert_eq!(std::fs::read(&record_path).unwrap(), damaged, "record kept");
        assert_same_tree(&f.b, &torn, "tree untouched");
        assert_eq!(head(&f.b), before_head);
    }
    // The intact record still recovers.
    std::fs::write(&record_path, &record).unwrap();
    ok(oak(&f.home, &f.b, &["pull", "--abort"]), "abort");
    assert_recovered(&f, &f.b);
}

fn forget_blob(dir: &Path, content: &[u8]) {
    let repo = SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap();
    let hash = repo.hash_blob_content(content);
    drop(repo);
    let db = rusqlite::Connection::open(dir.join(".oak/oak.db")).unwrap();
    let deleted = db
        .execute("DELETE FROM blobs WHERE hash = ?1", [hash.as_str()])
        .unwrap();
    assert_eq!(deleted, 1, "the blob should have been stored");
}

/// Review 5. Recovery that cannot get a file's content says so, changes
/// nothing, and keeps the record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5_a_missing_restore_blob_keeps_the_record() {
    let mut f = fixture().await;
    let before = tree(&f.b);
    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:after");
    // The record names content for `a.txt` that exists nowhere: not locally,
    // and (the server being gone) not remotely either.
    let record_path = f.b.join(".oak/WORKTREE_UPDATE");
    let record = std::fs::read(&record_path).unwrap();
    let mut damaged: Value = serde_json::from_slice(&record).unwrap();
    let change = damaged["paths"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|change| change["path"] == "a.txt")
        .unwrap();
    change["before"]["file"]["hash"] = Value::from("ab".repeat(32));
    std::fs::write(&record_path, serde_json::to_vec(&damaged).unwrap()).unwrap();
    let torn = tree(&f.b);
    drop(f.serve.take());

    let output = oak(&f.home, &f.b, &["pull", "--abort", "--json"]);
    let body = json(&output);
    assert_eq!(output.status.code(), Some(4), "{body}");
    assert_eq!(
        body["error"]["code"], "interrupted_worktree_update",
        "{body}"
    );
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("a.txt"), "{message}");
    assert!(message.contains("not in local storage"), "{message}");
    assert!(record_path.exists());
    assert_same_tree(&f.b, &torn, "nothing was changed");
    assert_interrupted(&f, &f.b, "pull", &PULL_RECOVERY);
    assert_refused(&f, &f.b);

    // With the content available again, the same command recovers.
    std::fs::write(&record_path, &record).unwrap();
    ok(oak(&f.home, &f.b, &["pull", "--abort"]), "abort");
    assert_same_tree(&f.b, &before, "rolled back");
}

/// ...and fetches the content when it can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5_recovery_fetches_a_missing_restore_blob_from_the_remote() {
    let f = fixture().await;
    let before = tree(&f.b);
    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:after");
    forget_blob(&f.b, b"a v1\n");
    assert!(!SqliteRepository::open(&f.b.join(".oak/oak.db"))
        .unwrap()
        .has_blob(&oak_core::hash_bytes(b"a v1\n"))
        .unwrap());
    ok(oak(&f.home, &f.b, &["pull", "--abort"]), "abort");
    assert_recovered(&f, &f.b);
    assert_same_tree(&f.b, &before, "rolled back with fetched content");
}

/// Review 6 and 8. Content that is neither what the update replaced nor
/// what it wrote — here, edits made after the kill — is never overwritten or
/// removed by recovery; the receipt names each such path. The receipt is the
/// machine-readable answer to "what did recovery do".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_6_edits_made_after_the_kill_are_preserved_and_reported() {
    let f = fixture().await;
    make_user_changes(&f.b);
    let before = tree(&f.b);
    oak_killed_at(&f.home, &f.b, &["pull"], "materialize:7");
    // After the kill: a file the pull had written, one it had not reached,
    // one at a path it was going to add, and one it was going to delete.
    write(&f.b, "a.txt", "edited after the kill (already written)\n");
    write(
        &f.b,
        "big/f015.bin",
        "created after the kill at an incoming path\n",
    );
    write(&f.b, "gone.txt", "edited after the kill (to be deleted)\n");
    write(&f.b, "brandnew.txt", "created after the kill\n");
    let edited = tree(&f.b);

    let receipt = ok_json(&f.home, &f.b, &["pull", "--abort", "--json"]);
    assert_eq!(receipt["kind"], "pull_abort");
    assert_eq!(receipt["sync_aborted"], false);
    assert_eq!(receipt["progress_state"]["in_progress"], false, "{receipt}");
    let recovered = &receipt["recovered"];
    assert_eq!(recovered["operation"], "pull");
    assert_eq!(recovered["action"], "rolled_back");
    let mut preserved: Vec<&str> = recovered["preserved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kept| kept["path"].as_str().unwrap())
        .collect();
    preserved.sort();
    assert_eq!(
        preserved,
        vec!["a.txt", "big/f015.bin", "gone.txt"],
        "{receipt}"
    );
    let removed = recovered["removed"].as_array().unwrap();
    assert!(removed
        .iter()
        .all(|p| p.as_str().unwrap().starts_with("big/")));
    assert!(!removed.is_empty(), "{receipt}");

    // Exactly the pre-pull tree plus the four edits, byte for byte.
    let mut expected = before.clone();
    for path in ["a.txt", "big/f015.bin", "gone.txt", "brandnew.txt"] {
        expected.insert(path.to_string(), edited[path].clone());
    }
    assert_recovered(&f, &f.b);
    assert_same_tree(&f.b, &expected, "after --abort");
}

/// Review N1. A file of the user's that merely has the `.oak.tmp-<uuid>`
/// shape — tracked or untracked, in a directory the update writes to or
/// created after the kill — survives recovery. That holds with normal
/// staging and when every write is forced onto the sibling fallback, where
/// recovery removes the update's own sibling and nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_n1_user_files_shaped_like_temp_files_survive_recovery() {
    const TRACKED: &str = ".oak.tmp-11111111-2222-4333-8444-555555555555";
    for fallback in [false, true] {
        let f = fixture().await;
        write(&f.b, TRACKED, "tracked, committed on the branch\n");
        ok(oak(&f.home, &f.b, &["commit"]), "commit");
        write(&f.b, TEMP_NAME, "untracked, at the root\n");
        let before = tree(&f.b);
        let envs: &[(&str, &str)] = if fallback {
            &[
                ("OAK_TEST_NO_STAGING", "1"),
                ("OAK_TEST_CRASH_AT", "write:staged"),
            ]
        } else {
            &[("OAK_TEST_CRASH_AT", "write:staged")]
        };
        assert!(!oak_env(&f.home, &f.b, &["pull"], envs).status.success());

        let torn = tree(&f.b);
        let left: Vec<&String> = torn
            .keys()
            .filter(|path| !before.contains_key(*path))
            .collect();
        if fallback {
            assert_eq!(staged_files(&f.b), 0);
            assert_eq!(left.len(), 1, "the update's own sibling: {left:?}");
            assert!(left[0].contains(".oak.tmp-"), "{left:?}");
        } else {
            assert_eq!(staged_files(&f.b), 1);
            assert!(left.is_empty(), "{left:?}");
        }
        write(&f.b, &format!("dir/{TEMP_NAME}"), "made after the kill\n");

        // Recover on the same kind of filesystem.
        let recover_envs = &envs[..envs.len() - 1];
        ok(
            oak_env(&f.home, &f.b, &["pull", "--abort"], recover_envs),
            "abort",
        );
        assert!(!f.b.join(".oak/WORKTREE_UPDATE").exists());
        assert_eq!(staged_files(&f.b), 0);
        let mut expected = before.clone();
        expected.insert(
            format!("dir/{TEMP_NAME}"),
            (b"made after the kill\n".to_vec(), "file"),
        );
        assert_same_tree(&f.b, &expected, &format!("fallback={fallback}"));
        assert_eq!(
            status_changes(&f.home, &f.b),
            vec![
                (TEMP_NAME.to_string(), "added".to_string()),
                (format!("dir/{TEMP_NAME}"), "added".to_string()),
            ],
            "fallback={fallback}: the tracked one is clean, the untracked ones visible"
        );

        // And a whole pull over the fallback leaves nothing behind either.
        ok(oak_env(&f.home, &f.b, &["pull"], recover_envs), "pull");
        let pulled = tree(&f.b);
        let strays: Vec<&String> = pulled
            .keys()
            .filter(|path| path.contains(".oak.tmp-") && !expected.contains_key(*path))
            .collect();
        assert!(strays.is_empty(), "fallback={fallback}: {strays:?}");
    }
}

/// Review N2. An uncommitted edit that keeps a tracked file's exact size is
/// read (not assumed committed) before the update would overwrite it. It
/// used to be captured so a rollback could put it back; now the update never
/// starts: the pull refuses before the first write, so there is nothing to
/// interrupt and nothing to restore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_n2_a_same_size_uncommitted_edit_refuses_the_update() {
    let f = fixture().await;
    write(&f.b, "a.txt", "a vX\n"); // committed: "a v1\n"
    let before = tree(&f.b);
    let head_before = head(&f.b);

    let pulled = oak_env(
        &f.home,
        &f.b,
        &["pull", "--json"],
        &[("OAK_TEST_CRASH_AT", "materialize:before")],
    );
    assert_eq!(pulled.status.code(), Some(4), "refused, not killed");
    let receipt = json(&pulled);
    assert_eq!(
        receipt["parent_sync_error_code"],
        "local_changes_would_be_overwritten"
    );
    assert_eq!(
        receipt["parent_sync_local_changes"]["paths"][0]["path"],
        "a.txt"
    );
    assert_same_tree(&f.b, &before, "the edit, untouched");
    assert_eq!(head(&f.b), head_before);
    assert!(!f.b.join(".oak/WORKTREE_UPDATE").exists());
    assert_eq!(
        status_changes(&f.home, &f.b),
        vec![("a.txt".to_string(), "modified".to_string())]
    );
}

/// The watch daemon checkpoints uncommitted work before it pulls. It must
/// never do that over an interrupted update, and it recovers one itself only
/// when that leaves nothing for a person to decide.
mod watch {
    use super::*;

    const WATCH_ENV: [(&str, &str); 2] = [("OAK_WATCH", "1"), ("OAK_WATCH_POLL_SECS", "1")];

    struct StopWatch<'a>(&'a Fixture, PathBuf);

    impl Drop for StopWatch<'_> {
        fn drop(&mut self) {
            let _ = oak_env(
                &self.0.home,
                &self.1,
                &["watch", "stop", "--json"],
                &WATCH_ENV,
            );
        }
    }

    fn start<'a>(f: &'a Fixture, dir: &Path) -> StopWatch<'a> {
        let guard = StopWatch(f, dir.to_path_buf());
        ok(
            oak_env(&f.home, dir, &["watch", "start", "--json"], &WATCH_ENV),
            "watch start",
        );
        guard
    }

    fn watch_status(f: &Fixture, dir: &Path) -> Value {
        json(&oak_env(
            &f.home,
            dir,
            &["watch", "status", "--json"],
            &WATCH_ENV,
        ))
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// A killed pull (rollback) and a killed post-merge reset (complete)
    /// are recovered by the daemon, which then pulls; nothing torn is ever
    /// checkpointed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_daemon_recovers_what_needs_no_decision_and_never_commits_a_torn_tree() {
        for killed in [&["pull"][..], &["merge", "--json"]] {
            let f = fixture().await;
            let mut expected = expected_after_pull(&tree(&f.b));
            expected.insert("later.txt".into(), (b"later\n".to_vec(), "file"));
            oak_killed_at(&f.home, &f.b, killed, "materialize:3");
            f.move_main("later.txt", "later\n");

            let _watch = start(&f, &f.b);
            wait_for("the daemon to recover and pull", || {
                !f.b.join(".oak/WORKTREE_UPDATE").exists() && f.b.join("later.txt").exists()
            })
            .await;
            wait_for("the pull to settle", || {
                watch_status(&f, &f.b)["last_pull_result"].is_string()
            })
            .await;
            assert_same_tree(&f.b, &expected, &format!("{killed:?}: tree"));
            assert_eq!(status_changes(&f.home, &f.b), Vec::new(), "{killed:?}");
            // The branch carries nothing but its own work: no checkpoint of
            // half-written files.
            let diff = ok_json(&f.home, &f.b, &["diff", "--branch", "--json"]);
            let changed: Vec<&str> = diff["changed_files"]
                .as_array()
                .map(|files| files.iter().filter_map(|f| f["path"].as_str()).collect())
                .unwrap_or_default();
            let own: &[&str] = if killed[0] == "pull" {
                &["mine.txt"]
            } else {
                &[]
            };
            assert_eq!(changed, own, "{killed:?}: {diff}");
        }
    }

    /// A record the daemon cannot fully recover — one that only clears, or
    /// one with a path edited since the kill — is left alone: no checkpoint,
    /// no pull, the record intact, and the reason reported.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_daemon_leaves_a_record_it_cannot_fully_recover() {
        for kind in ["clear", "edited"] {
            let f = fixture().await;
            if kind == "clear" {
                write(&f.b, "a.txt", "edited a\n");
                write(&f.b, "b.txt", "edited b\n");
                oak_killed_at(&f.home, &f.b, &["reset", "--force"], "materialize:1");
            } else {
                oak_killed_at(&f.home, &f.b, &["pull"], "materialize:7");
                write(&f.b, "a.txt", "edited after the kill\n");
            }
            let record = std::fs::read(f.b.join(".oak/WORKTREE_UPDATE")).unwrap();
            let torn = tree(&f.b);
            let before_head = head(&f.b);
            f.move_main("later.txt", "later\n");

            let _watch = start(&f, &f.b);
            wait_for("the daemon to report the interrupted update", || {
                watch_status(&f, &f.b)["last_error"]
                    .as_str()
                    .is_some_and(|error| error.contains("oak pull --abort"))
            })
            .await;
            // Give it time to do the wrong thing.
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(
                std::fs::read(f.b.join(".oak/WORKTREE_UPDATE")).unwrap(),
                record,
                "{kind}: record intact"
            );
            assert_eq!(head(&f.b), before_head, "{kind}: no checkpoint commit");
            assert_same_tree(&f.b, &torn, &format!("{kind}: tree untouched"));
        }
    }
}
