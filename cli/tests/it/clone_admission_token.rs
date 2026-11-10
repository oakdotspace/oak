//! fb-621: the clone admission (integrity snapshot) token.
//!
//! `oak serve` used to encode every branch head into the token, so a full
//! clone stopped working once a repository had a few hundred branches: the
//! token no longer fit the pull request URL. These tests drive the real CLI
//! against a real `oak serve` holding 1,500 branches, and against a mock
//! server that still issues an oversized token.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use oak_cli::commands::repo;
use oak_core::{Branch, Commit, Hash, MetadataKey, Repository, SqliteRepository, Tree};
use serde_json::Value;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MANY_BRANCHES: usize = 1_500;
const README: &str = "many branches\n";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn oak(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_REPO")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_AUTHOR", "tester")
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}): {} stderr={}",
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
        ])
        .env_remove("OAK_SERVE_TOKEN")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = ChildGuard(child);
    let base = format!("http://127.0.0.1:{port}");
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
    panic!("oak serve did not become ready");
}

/// Build `oak/many` in an `oak serve` data directory: one real published
/// commit (through the CLI, so its content is stored the way a server holds
/// it), then `branches` open branches written straight into the repository
/// database, each with its own head commit on top of that one. The server is
/// stopped before the direct write and re-indexes on its next start. Returns `(main head, head of topic-0007)`.
async fn seed_many_branches(serve_dir: &Path, scratch: &Path, branches: usize) -> (Hash, Hash) {
    let (home, checkout) = (scratch.join("seed-home"), scratch.join("seed-checkout"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&checkout).unwrap();
    let (serve, base) = start_serve(serve_dir).await;
    for args in [
        vec!["init", "."],
        vec!["commit"],
        vec!["push", "--repo", "oak/many", "-r", &base, "--json"],
    ] {
        if args[0] == "commit" {
            std::fs::write(checkout.join("README.md"), README).unwrap();
        }
        let output = oak(&home, &checkout, &args);
        assert!(
            output.status.success(),
            "seed {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let pulled: Value = reqwest::get(format!("{base}/api/oak/many/pull"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    drop(serve);
    let main = Hash::from_hex(pulled["head"].as_str().expect("published head")).unwrap();
    let default_branch = pulled["branch"]["name"].as_str().unwrap().to_string();

    let repo = SqliteRepository::open(&serve_dir.join("oak/many.oakdb")).unwrap();
    let manifest = repo.get_commit(&main).unwrap().unwrap().manifest_hash;
    let mut seventh = None;
    for index in 0..branches {
        let name = format!("topic-{index:04}");
        repo.store_branch(&Branch::new(
            name.clone(),
            Some("topic".to_string()),
            Some(default_branch.clone()),
        ))
        .unwrap();
        let commit = Commit::new(
            name.clone(),
            Some(main.clone()),
            None,
            manifest.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head(&name, &commit.hash).unwrap();
        if index == 7 {
            seventh = Some(commit.hash);
        }
    }
    // The server indexes what it has published; have it rebuild that index
    // from branch history on its next start so the new heads are servable.
    repo.delete_metadata(MetadataKey::ServePublishedIndex)
        .unwrap();
    (main, seventh.expect("at least eight branches"))
}

struct ManyBranches {
    _temp: tempfile::TempDir,
    _serve: ChildGuard,
    base: String,
    home: PathBuf,
    work: PathBuf,
    main: Hash,
    topic: Hash,
}

async fn serve_many_branches() -> ManyBranches {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let (home, work, data) = (root.join("home"), root.join("work"), root.join("data"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let (main, topic) = seed_many_branches(&data, &root, MANY_BRANCHES).await;
    let (serve, base) = start_serve(&data).await;
    ManyBranches {
        _temp: temp,
        _serve: serve,
        base,
        home,
        work,
        main,
        topic,
    }
}

/// Not a test: seeds an `oak serve` data directory for the fb-621 end-to-end
/// benchmark (`OAK_FB621_SEED_DIR=<dir> [OAK_FB621_BRANCHES=1500] cargo test
/// -p oakvcs-cli --test it -- --ignored seed_fb621_benchmark_fixture`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "fixture generator for the fb-621 benchmark script"]
async fn seed_fb621_benchmark_fixture() {
    let dir =
        PathBuf::from(std::env::var_os("OAK_FB621_SEED_DIR").expect("set OAK_FB621_SEED_DIR"));
    let branches = std::env::var("OAK_FB621_BRANCHES")
        .ok()
        .map(|value| value.parse().expect("OAK_FB621_BRANCHES is a number"))
        .unwrap_or(MANY_BRANCHES);
    let scratch = tempfile::tempdir().unwrap();
    seed_many_branches(&dir, scratch.path(), branches).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_clone_succeeds_against_serve_with_1500_branches() {
    let fixture = serve_many_branches().await;

    // The admission token itself is small and carries no root list.
    let report: Value = reqwest::get(format!(
        "{}/api/oak/many/integrity?verify=metadata&proof_profile=bounded_v1",
        fixture.base
    ))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(report["healthy"], true, "{report}");
    let token = report["snapshot_token"].as_str().unwrap();
    assert!(token.len() < 1024, "token is {} bytes", token.len());

    let output = oak(
        &fixture.home,
        &fixture.work,
        &["clone", "oak/many", "full", "-r", &fixture.base, "--json"],
    );
    assert!(
        output.status.success(),
        "full clone failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = json(&output);
    assert_eq!(receipt["operation"], "clone");
    assert_eq!(receipt["request"]["history"]["mode"], "full");
    assert_eq!(receipt["result"]["head"], fixture.main.to_string());
    assert_eq!(receipt["result"]["snapshot_bound"], true);
    let dest = fixture.work.join("full");
    assert_eq!(
        std::fs::read_to_string(dest.join("README.md")).unwrap(),
        README
    );
    let cloned = SqliteRepository::open(&dest.join(".oak/oak.db")).unwrap();
    assert!(cloned.get_commit(&fixture.main).unwrap().is_some());
    assert!(!dest.join(".oak/CLONE_IN_PROGRESS").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_branch_and_shallow_clones_work_against_serve_with_1500_branches() {
    let fixture = serve_many_branches().await;
    let topic = fixture.topic.to_string();

    let output = oak(
        &fixture.home,
        &fixture.work,
        &[
            "clone",
            "oak/many",
            "pinned",
            "-r",
            &fixture.base,
            "--branch",
            "topic-0007",
            "--expected-head",
            &topic,
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "pinned clone failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = json(&output);
    assert_eq!(receipt["result"]["head"], topic);
    assert_eq!(receipt["result"]["local_branch"], "topic-0007");
    assert_eq!(receipt["result"]["selected_branch_snapshot_bound"], true);

    // A pin on a head the branch is not at is still refused.
    let stale = oak(
        &fixture.home,
        &fixture.work,
        &[
            "clone",
            "oak/many",
            "stale",
            "-r",
            &fixture.base,
            "--branch",
            "topic-0007",
            "--expected-head",
            &fixture.main.to_string(),
            "--json",
        ],
    );
    assert!(!stale.status.success());
    assert!(!fixture.work.join("stale").exists());

    let shallow = oak(
        &fixture.home,
        &fixture.work,
        &[
            "clone",
            "oak/many",
            "shallow",
            "-r",
            &fixture.base,
            "--shallow",
            "--json",
        ],
    );
    assert!(
        shallow.status.success(),
        "shallow clone failed: stderr={}",
        String::from_utf8_lossy(&shallow.stderr)
    );
    let receipt = json(&shallow);
    assert_eq!(receipt["request"]["history"]["mode"], "shallow");
    assert_eq!(receipt["result"]["head"], fixture.main.to_string());
}

// ---------------------------------------------------------------------------
// A server that still issues a list-form (oversized) token
// ---------------------------------------------------------------------------

/// Longer than any URL the HTTP client can send (65,534 bytes).
const OVERSIZED_TOKEN_BYTES: usize = 70_000;

fn oversized_token() -> String {
    "QUJD".repeat(OVERSIZED_TOKEN_BYTES / 4)
}

fn healthy_report(token: &str, depth: Option<u32>) -> Value {
    serde_json::json!({
        "schema_version": 1,
        "repo": "oak/repo",
        "status": "healthy",
        "healthy": true,
        "complete": true,
        "truncated": false,
        "verification": "metadata",
        "proof_profile": "bounded_v1",
        "snapshot_token": token,
        "scope": {"depth": depth, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
        "findings": []
    })
}

async fn mount_capabilities(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity/capabilities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "selected_branch_acquisition": "exact_head_v1",
            "credential_presented": false,
            "credential_accepted": false
        })))
        .mount(server)
        .await;
}

/// Full-history preflights get the oversized token; depth-one preflights get
/// a small one and a servable one-commit pull, like a real list-form server.
async fn mount_list_form_server(server: &MockServer) {
    mount_capabilities(server).await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param_is_missing("depth"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(healthy_report(&oversized_token(), None)),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("depth", "1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(healthy_report("shallow-token", Some(1))),
        )
        .mount(server)
        .await;
    let tree = Tree::new(Vec::new()).unwrap();
    let main = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        tree.hash.clone(),
        "tester".to_string(),
        None,
        Vec::new(),
        chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    )
    .unwrap();
    let branch = serde_json::json!({
        "name": "main",
        "description": null,
        "parent_branch": null,
        "status": "open",
        "created_at": "2026-01-01T00:00:00Z"
    });
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("depth", "1"))
        .and(query_param("integrity_snapshot", "shallow-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": main.hash,
            "branch": branch,
            "branches": [branch],
            "commits": [{
                "hash": main.hash,
                "branch_name": main.branch_name,
                "parent_hash": main.parent_hash,
                "merge_parent_hash": main.merge_parent_hash,
                "manifest_hash": main.manifest_hash,
                "author": main.author,
                "message": main.message,
                "timestamp": main.timestamp.to_rfc3339(),
                "files": []
            }],
            "blobs": [],
            "trees": []
        })))
        .mount(server)
        .await;
}

async fn pull_requests(server: &MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/api/oak/repo/pull")
        .collect()
}

fn oak_async(home: &Path, cwd: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_REPO")
        .env("OAK_NO_UPDATE_CHECK", "1");
    command
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_admission_token_is_a_compact_typed_error_with_a_working_retry() {
    let server = MockServer::start().await;
    mount_list_form_server(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let uri = server.uri();

    let output = oak_async(&home, &work)
        .args(["clone", "oak/repo", "my dest", "--remote", &uri, "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(6),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.len() < 2048,
        "stdout is {} bytes",
        output.stdout.len()
    );
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(!stdout.contains("QUJDQUJD"), "the token is never echoed");
    assert!(output.stderr.len() < 2048);
    let envelope = json(&output);
    let error = &envelope["error"];
    assert_eq!(error["code"], "clone_admission_token_too_large");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("is {OVERSIZED_TOKEN_BYTES} bytes")),
        "{message}"
    );
    assert!(message.contains("'oak/repo'"), "{message}");
    assert!(
        message.contains("NOT equivalent to the full clone")
            && message.contains("no earlier history"),
        "{message}"
    );
    assert!(!message.contains("fb-"), "{message}");
    let retry = format!("oak clone --shallow oak/repo 'my dest' --remote {uri} --json");
    assert_eq!(
        error["recommended_next_commands"],
        serde_json::json!([retry])
    );
    // Refused before the pull request: nothing was sent, nothing created,
    // and the full clone was not silently downgraded to a shallow one.
    assert!(pull_requests(&server).await.is_empty());
    assert!(!work.join("my dest").exists());

    // The recommended command works verbatim from the caller's directory.
    let oak_dir = Path::new(env!("CARGO_BIN_EXE_oak")).parent().unwrap();
    let path_var = std::env::join_paths(
        std::iter::once(oak_dir.to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let retried = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(&retry)
        .current_dir(&work)
        .env("PATH", path_var)
        .env("HOME", &home)
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_REPO")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .output()
        .await
        .unwrap();
    assert!(
        retried.status.success(),
        "retry failed: stdout={} stderr={}",
        String::from_utf8_lossy(&retried.stdout),
        String::from_utf8_lossy(&retried.stderr)
    );
    let receipt = json(&retried);
    assert_eq!(receipt["request"]["history"]["mode"], "shallow");
    assert!(work.join("my dest/.oak/oak.db").exists());
    assert_eq!(pull_requests(&server).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_admission_token_text_error_is_bounded_and_keeps_every_flag() {
    let server = MockServer::start().await;
    mount_list_form_server(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let uri = server.uri();

    // Human output, a deprecated `--full`, and a sparse cone.
    let output = oak_async(&root, &root)
        .args([
            "clone", "--full", "-r", &uri, "oak/repo", "--path", "docs", "--", "dest",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(6));
    assert!(output.stdout.len() < 512, "only the progress line");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.len() < 2048, "stderr is {} bytes", stderr.len());
    assert!(!stderr.contains("QUJDQUJD"));
    assert!(
        stderr.contains(&format!(
            "If a clone without history is acceptable: oak clone --shallow -r {uri} oak/repo --path docs -- dest"
        )),
        "{stderr}"
    );
    assert!(pull_requests(&server).await.is_empty());
    assert!(!root.join("dest").exists());
}

/// The refusal is about what can be sent, not a new size policy: a large
/// token that still fits the URL is passed through unchanged.
#[tokio::test]
async fn large_admission_token_that_fits_the_url_is_still_sent() {
    let server = MockServer::start().await;
    mount_capabilities(&server).await;
    let token = "QUJD".repeat(15_000);
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .respond_with(ResponseTemplate::new(200).set_body_json(healthy_report(&token, None)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("integrity_snapshot", token.as_str()))
        .respond_with(ResponseTemplate::new(503).set_body_string("stop after the request"))
        .expect(1)
        .mount(&server)
        .await;
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("repo");
    let error = repo::clone_repo(&server.uri(), "oak/repo", &destination, false)
        .await
        .expect_err("the mock pull stops the clone");
    assert!(
        !matches!(
            error,
            oak_core::OakError::CloneAdmissionTokenTooLarge { .. }
        ),
        "{error}"
    );
    assert_eq!(pull_requests(&server).await.len(), 1);
    assert!(!destination.exists());
}

/// A library caller (not an `oak clone` process) gets the same typed,
/// bounded error. Its retry command is derived from the process's own
/// arguments, which here are the test runner's, so only its size is checked.
#[tokio::test]
async fn oversized_admission_token_is_typed_for_library_callers() {
    let server = MockServer::start().await;
    mount_list_form_server(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("repo");
    let error = repo::clone_repo(&server.uri(), "oak/repo", &destination, false)
        .await
        .expect_err("an unsendable token stops the clone");
    match &error {
        oak_core::OakError::CloneAdmissionTokenTooLarge {
            detail,
            recommended_next_commands,
        } => {
            assert!(detail.len() < 1024, "{detail}");
            assert!(!detail.contains("QUJDQUJD"));
            assert!(recommended_next_commands.len() <= 1);
            assert!(recommended_next_commands
                .iter()
                .all(|command| command.len() < 1024 && !command.contains("QUJDQUJD")));
        }
        other => panic!("unexpected error: {other}"),
    }
    assert!(pull_requests(&server).await.is_empty());
    assert!(!destination.exists());
}
