//! Remote head observation (F3): one answer to "what is the remote `main`
//! head, and how do we know?", against a real loopback `oak serve`.
//!
//! * fb-627 — `oak start` inside the old 60 s "recently fetched" window
//!   branched from a `main` the remote had already moved past, and its
//!   receipt carried no base. Branch creation now always asks the remote, and
//!   the receipt states the base and how it is known.
//! * fb-629 (dry-run half) — `oak merge --dry-run` certified a merge "safe"
//!   and conflict-free against that same stale `main`. The dry-run now
//!   verifies the target head itself; without that verification (`--offline`,
//!   unreachable remote) it is uncertified, exit 7.
//!
//! The last test is the mechanical guard: the persisted observation and the
//! freshness window live only in `cli/src/remote_head.rs`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use oak_core::{MetadataKey, Repository, SqliteRepository};
use serde_json::Value;

const TOKEN: &str = "remote-head-token";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn oak(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    oak_env(home, cwd, args, &[])
}

fn oak_env(home: &Path, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .envs(env.iter().copied())
        .current_dir(cwd)
        .env("HOME", home)
        .env("OAK_API_KEY", TOKEN)
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_REPO")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_WATCH", "0")
        .env("OAK_AUTHOR", "tester")
        .args(args)
        .output()
        .unwrap()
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
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

async fn start_serve(dir: &Path) -> (ChildGuard, String) {
    oak_cli::http::ensure_crypto_provider();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args([
            "serve",
            "--dir",
            dir.to_str().unwrap(),
            "--port",
            &port.to_string(),
            "--token",
            TOKEN,
        ])
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = ChildGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    for _ in 0..200 {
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
    panic!("oak serve did not become ready");
}

async fn remote_main(base: &str) -> String {
    let body: Value = reqwest::Client::new()
        .get(format!("{base}/api/acme/app/branches/main"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    body["head"].as_str().expect("remote main head").to_string()
}

struct World {
    _temp: tempfile::TempDir,
    serve: Option<ChildGuard>,
    base: String,
    home: PathBuf,
    a: PathBuf,
    b: PathBuf,
}

impl World {
    /// `acme/app` with a `main` holding `a.txt` and `b.txt`, cloned twice.
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let seed = temp.path().join("seed");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        let (serve, base) = start_serve(&temp.path().join("serve-data")).await;

        ok(oak(&home, &seed, &["init", "."]), "init");
        std::fs::write(seed.join("a.txt"), "hello\n").unwrap();
        std::fs::write(seed.join("b.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
        ok(oak(&home, &seed, &["commit"]), "seed commit");
        ok(
            oak(
                &home,
                &seed,
                &["push", "--repo", "acme/app", "-r", &base, "--json"],
            ),
            "seed push",
        );
        ok(oak(&home, &seed, &["merge", "--json"]), "seed merge");

        let url = format!("{base}/acme/app");
        for name in ["A", "B"] {
            ok(
                oak(&home, temp.path(), &["clone", &url, name, "--json"]),
                "clone",
            );
        }
        Self {
            a: temp.path().join("A"),
            b: temp.path().join("B"),
            home,
            base,
            serve: Some(serve),
            _temp: temp,
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        oak(&self.home, dir, args)
    }

    /// From clone B: land `path = content` on `main`.
    fn land_from_b(&self, branch: &str, path: &str, content: &str) {
        ok(
            self.run(
                &self.b,
                &["start", branch, "--name", branch, "--no-watch", "--json"],
            ),
            "B start",
        );
        std::fs::write(self.b.join(path), content).unwrap();
        ok(self.run(&self.b, &["commit"]), "B commit");
        ok(self.run(&self.b, &["merge", "--json"]), "B merge");
    }

    fn stop_server(&mut self) {
        self.serve.take();
    }
}

fn db(dir: &Path) -> SqliteRepository {
    SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap()
}

fn local_head(dir: &Path, branch: &str) -> Option<String> {
    db(dir)
        .get_branch_head(branch)
        .unwrap()
        .map(|head| head.to_string())
}

/// fb-627: A fetched a moment ago; B then landed on main; A starts a task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_right_after_a_fetch_still_branches_from_the_moved_remote_main() {
    let world = World::new().await;
    ok(world.run(&world.a, &["fetch"]), "A fetch");
    let old_main = remote_main(&world.base).await;
    assert_eq!(local_head(&world.a, "main").as_deref(), Some(&*old_main));

    world.land_from_b("b-1", "new-on-main.txt", "from B\n");
    let new_main = remote_main(&world.base).await;
    assert_ne!(new_main, old_main);

    // Well inside the old 60 s "recently refreshed" window.
    let out = ok(
        world.run(
            &world.a,
            &[
                "start",
                "a work",
                "--name",
                "a-1",
                "--no-push",
                "--no-watch",
                "--json",
            ],
        ),
        "A start",
    );
    let receipt = json(&out);
    assert_eq!(
        local_head(&world.a, "a-1").as_deref(),
        Some(&*new_main),
        "the new branch starts at the remote's current main, not the fetched-a-moment-ago one"
    );
    assert!(
        world.a.join("new-on-main.txt").exists(),
        "the working tree holds the new main"
    );
    assert_eq!(receipt["base_branch"], "main");
    assert_eq!(receipt["base_head"], new_main.as_str());
    assert_eq!(receipt["base_head_source"], "verified_remote");
    let observed_at = receipt["base_head_observed_at"]
        .as_str()
        .expect("base_head_observed_at");
    assert!(chrono::DateTime::parse_from_rfc3339(observed_at).is_ok());
    assert!(receipt.get("base_head_error").is_none());
    // Append-only: the pre-existing receipt fields are all still there.
    for field in [
        "schema_version",
        "kind",
        "branch",
        "description",
        "pushed",
        "watch_running",
        "recommended_next_commands",
    ] {
        assert!(receipt.get(field).is_some(), "receipt lost {field}");
    }
}

/// `oak switch -c` is the same creation path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_create_right_after_a_fetch_branches_from_the_moved_remote_main() {
    let world = World::new().await;
    ok(world.run(&world.a, &["fetch"]), "A fetch");
    world.land_from_b("b-1", "new-on-main.txt", "from B\n");
    let new_main = remote_main(&world.base).await;

    ok(world.run(&world.a, &["switch", "-c", "a-1"]), "switch -c");
    assert_eq!(local_head(&world.a, "a-1").as_deref(), Some(&*new_main));
}

/// Offline, a task can still start — from local main, and the receipt says
/// the base was not verified instead of implying "latest".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_with_the_remote_down_uses_local_main_and_says_so() {
    let mut world = World::new().await;
    ok(world.run(&world.a, &["fetch"]), "A fetch");
    let local_main = local_head(&world.a, "main").unwrap();
    world.stop_server();

    let out = ok(
        world.run(
            &world.a,
            &[
                "start",
                "offline work",
                "--name",
                "off-1",
                "--no-push",
                "--no-watch",
                "--json",
            ],
        ),
        "offline start",
    );
    let receipt = json(&out);
    assert_eq!(receipt["base_head"], local_main.as_str());
    assert_eq!(receipt["base_head_source"], "unverified");
    assert!(receipt["base_head_error"].as_str().is_some(), "{receipt}");
    assert!(
        receipt["base_head_observed_at"].as_str().is_some(),
        "the earlier fetch's verification time is still reported: {receipt}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("branching from local main"),
        "stderr: {stderr}"
    );
}

/// fb-629 (dry-run half): A's local main was verified a moment ago; B then
/// landed a conflicting change. The dry-run must classify against the real
/// main: no `clean: true`, no `oak merge` recommendation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dry_run_sees_a_conflicting_main_that_moved_after_the_last_fetch() {
    let world = World::new().await;
    ok(
        world.run(
            &world.a,
            &["start", "a", "--name", "a-1", "--no-push", "--no-watch"],
        ),
        "A start",
    );
    std::fs::write(world.a.join("b.txt"), "l1\nl2\nA-EDIT\nl4\nl5\n").unwrap();
    ok(world.run(&world.a, &["commit"]), "A commit");
    ok(world.run(&world.a, &["fetch"]), "A fetch");

    world.land_from_b("b-1", "b.txt", "l1\nl2\nB-EDIT\nl4\nl5\n");
    let new_main = remote_main(&world.base).await;

    let out = world.run(&world.a, &["merge", "--dry-run", "--json"]);
    let preview = json(&out);
    let safety = &preview["merge_safety"];
    assert_eq!(preview["clean"], false, "{preview}");
    assert_eq!(preview["conflict_file_count"], 1, "{preview}");
    assert_eq!(
        preview["merge_would_succeed"], false,
        "the plain answer: this merge would not land as it stands"
    );
    assert_eq!(
        preview["recommended_next_commands"][0], "oak pull",
        "lead with the command that brings the conflict in to resolve"
    );
    assert_eq!(preview["conflict_files"][0]["path"], "b.txt");
    assert_eq!(safety["target_head"], new_main.as_str());
    assert_eq!(safety["target_head_source"], "live_remote_fetch");
    assert!(safety["target_head_observed_at"].as_str().is_some());
    assert_ne!(
        preview["recommended_next_commands"][0], "oak merge",
        "a conflicted prediction never leads with merge: {preview}"
    );
    // The dry-run changed no branch and no file of A's.
    assert_eq!(
        std::fs::read_to_string(world.a.join("b.txt")).unwrap(),
        "l1\nl2\nA-EDIT\nl4\nl5\n"
    );
    assert_eq!(
        db(&world.a).get_current_branch_name().unwrap().as_deref(),
        Some("a-1")
    );
}

/// The ordinary case: main did not move. One request certifies, and the
/// payload says when and how.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dry_run_certifies_against_a_verified_unchanged_main() {
    let world = World::new().await;
    ok(
        world.run(
            &world.a,
            &["start", "a", "--name", "a-1", "--no-push", "--no-watch"],
        ),
        "A start",
    );
    std::fs::write(world.a.join("c.txt"), "c\n").unwrap();
    ok(world.run(&world.a, &["commit"]), "A commit");
    // No verified observation on record at all: certification must not
    // depend on an earlier fetch.
    db(&world.a)
        .set_metadata(MetadataKey::MainLastObservedHead, "")
        .unwrap();

    let out = ok(
        world.run(&world.a, &["merge", "--dry-run", "--json"]),
        "dry-run",
    );
    let preview = json(&out);
    let safety = &preview["merge_safety"];
    assert_eq!(preview["clean"], true);
    assert_eq!(safety["certified"], true);
    assert_eq!(safety["verdict"], "safe");
    assert_eq!(safety["target_head_source"], "live_remote_fetch");
    assert!(safety["target_head_observed_at"].as_str().is_some());
    assert_eq!(
        preview["recommended_next_commands"],
        serde_json::json!(["oak merge a-1"])
    );
}

/// Without a verification by this command there is no certification —
/// however recently an earlier command fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dry_run_without_verification_is_uncertified_exit_7() {
    let mut world = World::new().await;
    ok(
        world.run(
            &world.a,
            &["start", "a", "--name", "a-1", "--no-push", "--no-watch"],
        ),
        "A start",
    );
    std::fs::write(world.a.join("c.txt"), "c\n").unwrap();
    ok(world.run(&world.a, &["commit"]), "A commit");
    ok(world.run(&world.a, &["fetch"]), "A fetch");

    // --offline: no request, cached observation, not certified.
    let out = world.run(&world.a, &["merge", "--dry-run", "--offline", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let preview = json(&out);
    let safety = &preview["merge_safety"];
    assert_eq!(safety["certified"], false);
    assert_eq!(safety["verdict"], "uncertified");
    assert_eq!(safety["target_head_source"], "fresh_local");
    assert_eq!(safety["uncertified_cause"], "cached_local_target");
    assert!(safety["target_head_observed_at"].as_str().is_some());
    assert!(
        preview.get("merge_would_succeed").is_none(),
        "clean but uncertified: nothing vouches for the answer, so none is given"
    );
    assert_eq!(
        preview["recommended_next_commands"],
        serde_json::json!(["oak merge --dry-run a-1 --json"]),
        "the recommendation is the command that verifies"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("without --offline"), "stderr: {stderr}");
    assert!(
        stderr.contains("'a-1'"),
        "stderr names the branch: {stderr}"
    );

    // The recommended command, run verbatim, works: online, it certifies.
    let recommended = preview["recommended_next_commands"][0].as_str().unwrap();
    let args: Vec<&str> = recommended.split_whitespace().skip(1).collect();
    let out = ok(world.run(&world.a, &args), "recommended dry-run");
    let online = json(&out);
    assert_eq!(online["merge_safety"]["certified"], true);
    assert_eq!(online["merge_would_succeed"], true);

    // Remote unreachable: same fail-closed result, with the reason.
    world.stop_server();
    let out = world.run(&world.a, &["merge", "--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(7));
    let preview = json(&out);
    let safety = &preview["merge_safety"];
    assert_eq!(safety["certified"], false);
    assert_eq!(safety["verdict"], "uncertified");
    assert_ne!(safety["target_head_source"], "live_remote_fetch");
    assert!(
        safety["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason
                .as_str()
                .unwrap()
                .contains("could not be verified against the remote")),
        "{safety}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("could not be verified against the remote"),
        "stderr: {stderr}"
    );
}

/// Read-only commands stay read-only: a local `branch review` and `branch
/// triage` make no request for main, never advance the local ref, and never
/// certify — they say what is on record and name the command that verifies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_review_and_triage_make_no_main_request_and_never_certify() {
    let world = World::new().await;
    ok(
        world.run(
            &world.a,
            &["start", "a", "--name", "a-1", "--no-push", "--no-watch"],
        ),
        "A start",
    );
    std::fs::write(world.a.join("c.txt"), "c\n").unwrap();
    ok(world.run(&world.a, &["commit"]), "A commit");
    ok(world.run(&world.a, &["fetch"]), "A fetch");
    let main_before = local_head(&world.a, "main").unwrap();

    // Every request A makes from here on is logged by a stub that knows a
    // *different* main head: asking it would be visible twice over.
    let (stub, log) = crate::main_head_stub::serve(|_method, path| {
        if path == "/api/stub/repo" {
            (200, serde_json::json!({ "head": "f".repeat(64) }))
        } else {
            (404, serde_json::json!({ "error": "not found" }))
        }
    });
    crate::main_head_stub::link(&world.a, &stub);
    // The record made by the fetch above still describes local main.
    let review = json(&ok(
        world.run(
            &world.a,
            &["branch", "review", "a-1", "--merge-preview", "--json"],
        ),
        "review",
    ));
    let triage = json(&ok(
        world.run(&world.a, &["branch", "triage", "--json"]),
        "triage",
    ));

    let requests = log.lock().unwrap().clone();
    assert!(
        !requests
            .iter()
            .any(|request| request.ends_with(" /api/stub/repo") || request.contains("/commits/")),
        "review/triage must not ask the remote for main: {requests:?}"
    );
    assert_eq!(
        local_head(&world.a, "main").unwrap(),
        main_before,
        "local main is not advanced by a read-only command"
    );

    let safety = &review["merge_preview"]["merge_safety"];
    assert_eq!(safety["certified"], false, "{review}");
    assert_eq!(safety["verdict"], "uncertified");
    assert_eq!(safety["target_head_source"], "fresh_local");
    assert_eq!(safety["uncertified_cause"], "cached_local_target");
    assert!(safety["target_head_observed_at"].as_str().is_some());
    assert_eq!(review["vcs_merge_safe"], false);
    assert_eq!(review["merge_allowed"], false);
    assert_ne!(review["recommended_action"], "validate_then_merge");
    assert_eq!(
        review["recommended_action_detail"]["remote_freshness"],
        "cached"
    );
    assert!(
        review["merge_preview"]["recommended_next_commands"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("oak merge --dry-run a-1 --json")),
        "{review}"
    );
    let row = triage["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["branch"] == "a-1")
        .expect("triage row");
    assert_ne!(row["recommended_action"], "validate_then_merge", "{row}");
    assert_eq!(row["merge_allowed"], false);
}

/// fb-650: advice computed for a branch must act on that branch. From `w-2`,
/// follow the chain for `w-1` verbatim — review -> dry run -> merge — and
/// `w-1` is what lands; the current branch is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_advice_chain_for_a_non_current_branch_lands_that_branch() {
    let world = World::new().await;
    for (branch, file) in [("w-1", "one.txt"), ("w-2", "two.txt")] {
        ok(
            world.run(
                &world.a,
                &["start", branch, "--name", branch, "--no-watch", "--json"],
            ),
            "start",
        );
        std::fs::write(world.a.join(file), format!("{branch}\n")).unwrap();
        ok(world.run(&world.a, &["commit"]), "commit");
        ok(world.run(&world.a, &["push", "--json"]), "push");
    }
    assert_eq!(
        db(&world.a).get_current_branch_name().unwrap().as_deref(),
        Some("w-2")
    );
    let run_verbatim = |command: &str| {
        let args: Vec<&str> = command.split_whitespace().skip(1).collect();
        assert!(command.starts_with("oak "), "{command}");
        world.run(&world.a, &args)
    };

    let review = json(&ok(
        world.run(&world.a, &["branch", "review", "w-1", "--json"]),
        "review",
    ));
    let step = review["recommended_action_detail"]["command"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(step, "oak merge --dry-run w-1 --json", "not a self-loop");
    assert_eq!(review["recommended_next_commands"][0], step.as_str());
    assert!(
        review["reason"].as_str().unwrap().contains("w-1"),
        "{review}"
    );

    let dry_run = json(&ok(run_verbatim(&step), "dry run"));
    assert_eq!(dry_run["branch"], "w-1");
    assert_eq!(dry_run["merge_would_succeed"], true);
    let commands = dry_run["recommended_next_commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1, "{dry_run}");
    let merge = commands[0].as_str().unwrap().to_string();
    assert_eq!(merge, "oak merge w-1");

    ok(run_verbatim(&merge), "merge");

    // What landed on main is w-1's work, not the current branch's.
    let verify = world.a.parent().unwrap().join("V");
    ok(
        world.run(
            world.a.parent().unwrap(),
            &[
                "clone",
                &format!("{}/acme/app", world.base),
                "V",
                "--detached",
                "--json",
            ],
        ),
        "verify clone",
    );
    assert!(verify.join("one.txt").exists(), "w-1 landed");
    assert!(!verify.join("two.txt").exists(), "w-2 did not land");
    let store = db(&world.a);
    assert_eq!(
        store.get_branch("w-2").unwrap().unwrap().status,
        oak_core::BranchStatus::Open
    );
    assert!(
        store
            .get_branch("w-1")
            .unwrap()
            .is_none_or(|branch| branch.status != oak_core::BranchStatus::Open),
        "the named branch is the one that was merged"
    );
}

/// A server that accepts the connection and never answers must not hang
/// branch creation or the dry-run: the head probe has a short deadline and a
/// timeout is an honest "not verified".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_or_blackholed_remote_cannot_hang_start_or_dry_run() {
    let world = World::new().await;
    ok(
        world.run(
            &world.a,
            &["start", "a", "--name", "a-1", "--no-push", "--no-watch"],
        ),
        "A start",
    );
    std::fs::write(world.a.join("c.txt"), "c\n").unwrap();
    ok(world.run(&world.a, &["commit"]), "A commit");
    let local_main = local_head(&world.a, "main").unwrap();
    let probe = [("OAK_PROBE_TIMEOUT_SECS", "1")];

    // 10.255.255.1 is unroutable: the connect itself never completes (or is
    // refused outright on networks that reject it — also a bounded failure).
    for (label, remote) in [
        ("stalled", crate::main_head_stub::stall()),
        ("blackholed", "http://10.255.255.1:81".to_string()),
    ] {
        crate::main_head_stub::link(&world.a, &remote);

        let started = std::time::Instant::now();
        let out = oak_env(
            &world.home,
            &world.a,
            &["merge", "--dry-run", "a-1", "--json"],
            &probe,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "{label}: dry-run took {elapsed:?}"
        );
        assert_eq!(out.status.code(), Some(7), "{label}");
        let preview = json(&out);
        assert_eq!(preview["merge_safety"]["certified"], false, "{label}");
        assert_ne!(
            preview["merge_safety"]["target_head_source"], "live_remote_fetch",
            "{label}"
        );

        let name = format!("after-{label}");
        let started = std::time::Instant::now();
        let out = ok(
            oak_env(
                &world.home,
                &world.a,
                &[
                    "start",
                    "t",
                    "--name",
                    &name,
                    "--no-push",
                    "--no-watch",
                    "--json",
                ],
                &probe,
            ),
            "start",
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "{label}: start took {elapsed:?}"
        );
        let receipt = json(&out);
        assert_eq!(receipt["base_head_source"], "unverified", "{label}");
        assert_eq!(receipt["base_head"], local_main.as_str(), "{label}");
        let error = receipt["base_head_error"].as_str().unwrap();
        if label == "stalled" {
            assert!(error.contains("timed out"), "{label}: {error}");
        }
        ok(world.run(&world.a, &["switch", "a-1"]), "back to a-1");
    }
}

/// fb-648: the server answers the head request (main moved) and then fails
/// the fetch of that head. That is an HTTP failure — "not verified", exit 7
/// — not an integrity failure, and it leaves nothing behind that changes
/// what `--offline` (or a later `oak fetch`) reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_fetch_of_a_moved_main_is_unverified_not_an_integrity_failure() {
    let world = World::new().await;
    ok(
        world.run(
            &world.a,
            &["start", "a", "--name", "a-1", "--no-push", "--no-watch"],
        ),
        "A start",
    );
    std::fs::write(world.a.join("c.txt"), "c\n").unwrap();
    ok(world.run(&world.a, &["commit"]), "A commit");
    ok(world.run(&world.a, &["fetch"]), "A fetch");

    for status in [500u16, 401, 404, 429] {
        let (stub, _log) = crate::main_head_stub::serve(move |method, path| {
            if method == "GET" && path == "/api/stub/repo" {
                (200, serde_json::json!({ "head": "e".repeat(64) }))
            } else {
                (status, serde_json::json!({ "error": "injected" }))
            }
        });
        crate::main_head_stub::link(&world.a, &stub);

        let out = world.run(&world.a, &["merge", "--dry-run", "--json"]);
        assert_eq!(
            out.status.code(),
            Some(7),
            "status {status}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let preview = json(&out);
        assert_eq!(preview["merge_safety"]["certified"], false);
        assert_eq!(preview["merge_safety"]["verdict"], "uncertified");

        let fetch = world.run(&world.a, &["fetch"]);
        assert!(!fetch.status.success(), "status {status}");
        assert!(
            db(&world.a)
                .get_metadata(MetadataKey::MainLastFetchIntegrityError)
                .unwrap()
                .is_none_or(|flag| flag.is_empty()),
            "status {status}: an HTTP failure is not an integrity failure"
        );

        let offline = world.run(&world.a, &["merge", "--dry-run", "--offline", "--json"]);
        assert_eq!(offline.status.code(), Some(7), "status {status}");
        let preview = json(&offline);
        assert_eq!(
            preview["merge_safety"]["target_head_source"], "fresh_local",
            "status {status}: --offline reports the record, untouched by the failure"
        );
    }
}

/// A repo whose `main` has no commits seeds the new branch at the current
/// head; the receipt names that commit instead of `base_head: null`.
#[test]
fn start_on_an_empty_main_reports_the_commit_the_branch_starts_from() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    ok(oak(&home, &repo, &["init", "."]), "init");
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    ok(oak(&home, &repo, &["commit"]), "commit");
    let store = db(&repo);
    let current = store.get_current_branch_name().unwrap().unwrap();
    let head = store
        .get_branch_head(&current)
        .unwrap()
        .unwrap()
        .to_string();
    drop(store);

    let receipt = json(&ok(
        oak(
            &home,
            &repo,
            &["start", "next", "--name", "next", "--no-watch", "--json"],
        ),
        "start",
    ));
    assert_eq!(local_head(&repo, "next").as_deref(), Some(head.as_str()));
    assert_eq!(receipt["base_head"], head.as_str(), "{receipt}");
    assert_eq!(receipt["base_branch"], current.as_str());
    assert_eq!(receipt["base_head_source"], "local_only");
    assert!(receipt["base_head_observed_at"].is_null());
}

/// `--offline` only means something for the dry-run.
#[test]
fn offline_requires_dry_run() {
    let temp = tempfile::tempdir().unwrap();
    let out = oak(temp.path(), temp.path(), &["merge", "--offline", "--json"]);
    assert_eq!(out.status.code(), Some(2));
}

/// Mechanical guard (DESIGN principle 6): the persisted observation and the
/// freshness window have exactly one home. A second reader of the raw
/// metadata, or a second TTL, is how fb-117/fb-627/fb-629 happened.
#[test]
fn the_remote_head_record_and_ttl_live_only_in_remote_head_rs() {
    fn visit(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    visit(&src, &mut files);
    assert!(files.len() > 50, "scanned {} files", files.len());

    let home = src.join("remote_head.rs");
    let mut offenders = Vec::new();
    for file in &files {
        if *file == home {
            continue;
        }
        let text = std::fs::read_to_string(file).unwrap();
        for (number, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            if code.contains("MetadataKey::MainLastCheckedAt")
                || code.contains("MetadataKey::MainLastObservedHead")
                || code.contains("FRESHNESS_TTL_SECS")
                || code.contains("REFRESH_CACHE_TTL_SECS")
            {
                offenders.push(format!(
                    "{}:{}: {}",
                    file.strip_prefix(&src).unwrap().display(),
                    number + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "remote-head freshness must go through cli/src/remote_head.rs \
         (observe / on_record / record_verified):\n{}",
        offenders.join("\n")
    );
    let home_text = std::fs::read_to_string(&home).unwrap();
    assert_eq!(
        home_text.matches("_TTL_SECS: u64 =").count(),
        1,
        "exactly one remote-head TTL constant"
    );
}
