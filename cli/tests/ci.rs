//! `oak ci` — the CLI surface over the server's CI runs API.
//!
//! Exercises the real reqwest client against wiremock-served responses:
//! listing runs, the merge-gate status for the current branch head (and its
//! script-facing exit codes), step logs (including the fb-30 shape where the
//! server embeds raw control characters in `logs` — invalid strict JSON that
//! the CLI must parse defensively rather than crash on), and manual re-runs.

use std::path::Path;

use oak_core::{Branch, MetadataKey, Repository, SqliteRepository};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn ci_command(dir: &Path, args: &[&str]) -> std::process::Output {
    let dir = dir.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_oak"))
            .current_dir(dir)
            .arg("ci")
            .args(args)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ci_trigger_uses_exact_capability_and_returns_all_receipt_ids() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    let (_, head) = fixture_repo(temp.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/capabilities"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ordinary_trigger_v1":1})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST")).and(path("/api/oak/oak/ci/trigger"))
        .and(body_partial_json(serde_json::json!({"protocol":"ordinary_trigger_v1","branch":"tester-ci","expected_commit":head,"idempotency_key":"review-1","workflow":"ci"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"protocol":"ordinary_trigger_v1","branch":"tester-ci","commit_hash":head,"run_ids":[910,911],"replayed":false})))
        .expect(1).mount(&server).await;
    let output = ci_command(
        temp.path(),
        &[
            "trigger",
            "--expected-commit",
            &head,
            "--idempotency-key",
            "review-1",
            "--workflow",
            "ci",
            "--json",
        ],
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["run_ids"], serde_json::json!([910, 911]));
    assert_eq!(receipt["commit_hash"], head);
    assert_eq!(receipt["branch"], "tester-ci");
    assert_eq!(receipt["replayed"], false);
}

#[tokio::test]
async fn ci_trigger_unsupported_capability_never_posts() {
    for response in [
        ResponseTemplate::new(404),
        ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"ordinary_trigger_v1":2})),
        ResponseTemplate::new(200).set_body_string("invalid"),
        ResponseTemplate::new(200).set_body_string("x".repeat(1024 * 1024 + 1)),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/oak/ci/capabilities"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let api = oak_cli::commands::ci::CiClient {
            remote: server.uri(),
            owner: "oak".into(),
            repo: "oak".into(),
            token: None,
        };
        assert!(api
            .trigger_exact("main", &"a".repeat(64), "stable", None)
            .await
            .is_err());
    }
}

#[tokio::test]
async fn ci_trigger_replay_and_rejections_never_retry_or_downgrade() {
    let head = "a".repeat(64);
    for status in [200, 409, 412, 503] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/oak/ci/capabilities"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ordinary_trigger_v1":1})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(path("/api/oak/oak/ci/trigger")).and(body_partial_json(serde_json::json!({"expected_commit":head,"idempotency_key":"stable"}))).respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!({"protocol":"ordinary_trigger_v1","branch":"main","commit_hash":head,"run_ids":[12],"replayed":true}))).expect(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/api/oak/oak/ci/runs"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let api = oak_cli::commands::ci::CiClient {
            remote: server.uri(),
            owner: "oak".into(),
            repo: "oak".into(),
            token: None,
        };
        let result = api.trigger_exact("main", &head, "stable", None).await;
        if status == 200 {
            assert!(result.unwrap().replayed);
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(&status.to_string()), "{error}");
            assert!(error.contains("same idempotency key"));
        }
    }
}

#[tokio::test]
async fn ci_trigger_malformed_receipt_is_uncertain_not_success() {
    let head = "a".repeat(64);
    let valid = serde_json::json!({"protocol":"ordinary_trigger_v1","branch":"main","commit_hash":head,"run_ids":[12],"replayed":false});
    for (field, bad) in [
        ("protocol", serde_json::json!("v2")),
        ("branch", serde_json::json!("other")),
        ("commit_hash", serde_json::json!("b".repeat(64))),
        ("run_ids", serde_json::json!([])),
        ("run_ids", serde_json::json!([0])),
        ("run_ids", serde_json::json!([12, 12])),
        ("replayed", serde_json::Value::Null),
    ] {
        let server = MockServer::start().await;
        let mut receipt = valid.clone();
        receipt[field] = bad;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ordinary_trigger_v1":1})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/oak/oak/ci/trigger"))
            .respond_with(ResponseTemplate::new(200).set_body_json(receipt))
            .expect(1)
            .mount(&server)
            .await;
        let api = oak_cli::commands::ci::CiClient {
            remote: server.uri(),
            owner: "oak".into(),
            repo: "oak".into(),
            token: None,
        };
        let error = api
            .trigger_exact("main", &head, "stable", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("same idempotency key"), "{error}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn ci_rerun_preserves_every_id_without_claiming_requested_commit_was_verified() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/153"))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
            153,
            "main",
            "aabbcc",
            "completed",
            Some("failure"),
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/ci/runs"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"run_ids":[910,911]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    oak_cli::output::begin_capture();
    let result = oak_cli::commands::ci::rerun(temp.path(), 153, true).await;
    let output = oak_cli::output::end_capture();
    result.unwrap();
    let value: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(value["run_ids"], serde_json::json!([910, 911]));
    assert_eq!(value["run"]["id"], 910);
    assert_eq!(value["requested_commit"], "aabbcc");
    assert_eq!(value["requested_commit_confirmed"], false);
    assert!(!output.contains("logs 0"));
}

#[tokio::test]
async fn ci_rerun_invalid_receipts_never_report_run_zero_or_retry() {
    for receipt in [
        serde_json::json!({}),
        serde_json::json!({"run_ids":[]}),
        serde_json::json!({"id":0}),
        serde_json::json!({"run_ids":[910,910]}),
        serde_json::json!({"id":12,"run_ids":[910]}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/oak/oak/ci/runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(receipt))
            .expect(1)
            .mount(&server)
            .await;
        let api = oak_cli::commands::ci::CiClient {
            remote: server.uri(),
            owner: "oak".into(),
            repo: "oak".into(),
            token: None,
        };
        match api.dispatch_run("ci", "main", "aabbcc").await {
            Ok(_) => panic!("invalid receipt accepted"),
            Err(error) => assert!(error.to_string().contains("inspect oak ci runs")),
        }
    }
}

#[tokio::test]
async fn ci_rerun_source_identity_mismatch_never_posts() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/153"))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
            999,
            "main",
            "aabbcc",
            "completed",
            Some("failure"),
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    assert!(oak_cli::commands::ci::rerun(temp.path(), 153, false)
        .await
        .is_err());
}

#[tokio::test]
async fn ci_trigger_error_json_and_post_response_budget_are_truthful() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    let (_, head) = fixture_repo(temp.path(), &server.uri());
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ordinary_trigger_v1":1})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/ci/trigger"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(1024 * 1024 + 1)))
        .expect(1)
        .mount(&server)
        .await;
    let output = ci_command(
        temp.path(),
        &[
            "trigger",
            "--expected-commit",
            &head,
            "--idempotency-key",
            "unchanged",
            "--json",
        ],
    )
    .await;
    assert!(!output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(payload.to_string().contains("same idempotency key"));
    assert!(payload.get("run_ids").is_none());
}

fn assert_native_ci_build_budget(workflow: &str) {
    let cache = workflow
        .split("    cache:\n")
        .nth(1)
        .unwrap()
        .split("    steps:\n")
        .next()
        .unwrap();
    // Restore extracts the complete archive, not the current paths list.
    // An explicit new key must isolate this from the old default `check`
    // cache, including its main-branch fallback.
    assert!(cache.contains("key: cargo-sources-v2"));
    let paths: Vec<_> = cache
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- "))
        .collect();
    assert_eq!(paths, ["~/.cargo/registry", "~/.cargo/git"]);
    for setting in [
        "CARGO_INCREMENTAL: '0'",
        "CARGO_PROFILE_DEV_DEBUG: '0'",
        "CARGO_PROFILE_TEST_DEBUG: '0'",
    ] {
        assert!(
            workflow.contains(setting),
            "missing native-CI-only setting: {setting}"
        );
    }
    for command in [
        "cargo fmt --all -- --check",
        "cargo clippy --workspace --all-targets -- -D warnings",
        "cargo nextest run --workspace",
        "cargo test --workspace --doc",
    ] {
        assert!(
            workflow
                .lines()
                .any(|line| line.trim() == format!("run: . \"$HOME/.cargo/env\" && {command}")),
            "coverage command changed: {command}"
        );
    }
}

const NATIVE_CI_BUDGET_FIXTURE: &str = r#"on: [push, manual]
env:
  CARGO_INCREMENTAL: '0'
  CARGO_PROFILE_DEV_DEBUG: '0'
  CARGO_PROFILE_TEST_DEBUG: '0'
jobs:
  check:
    cache:
      key: cargo-sources-v2
      paths:
        - ~/.cargo/registry
        - ~/.cargo/git
    steps:
      - name: fmt
        run: . "$HOME/.cargo/env" && cargo fmt --all -- --check
      - name: clippy
        run: . "$HOME/.cargo/env" && cargo clippy --workspace --all-targets -- -D warnings
      - name: test
        run: . "$HOME/.cargo/env" && cargo nextest run --workspace
      - name: doctests
        run: . "$HOME/.cargo/env" && cargo test --workspace --doc
"#;

#[test]
fn native_ci_budget_contract_fixture_accepts_sources_and_rejects_regressions() {
    assert_native_ci_build_budget(NATIVE_CI_BUDGET_FIXTURE);
    for (before, after) in [
        ("key: cargo-sources-v2", "key: check"),
        (
            "        - ~/.cargo/git",
            "        - ~/.cargo/git\n        - target",
        ),
        ("CARGO_INCREMENTAL: '0'", "CARGO_INCREMENTAL: '1'"),
        (
            "CARGO_PROFILE_DEV_DEBUG: '0'",
            "CARGO_PROFILE_DEV_DEBUG: '2'",
        ),
        (
            "CARGO_PROFILE_TEST_DEBUG: '0'",
            "CARGO_PROFILE_TEST_DEBUG: '2'",
        ),
        (
            "cargo nextest run --workspace",
            "cargo nextest run -p oakvcs-core",
        ),
        (
            "cargo test --workspace --doc",
            "cargo test --doc -p oakvcs-core",
        ),
    ] {
        let changed = NATIVE_CI_BUDGET_FIXTURE.replace(before, after);
        assert!(
            std::panic::catch_unwind(|| assert_native_ci_build_budget(&changed)).is_err(),
            "contract accepted regression: {after}"
        );
    }
}

#[test]
fn native_ci_build_budget_preserves_coverage_without_restoring_target() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.oak/workflows/ci.yml");
    match std::fs::read_to_string(&path) {
        Ok(workflow) => assert_native_ci_build_budget(&workflow),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Hosted Git snapshots and Cargo packages omit .oak metadata.
            // The fixture contract above always runs; the actual workflow is
            // additionally checked in a native Oak checkout, never embedded
            // into a test binary built from a source distribution.
            eprintln!("workflow source check unavailable: source distribution omits {}; fixture contract still runs", path.display());
        }
        Err(error) => panic!("could not read {}: {error}", path.display()),
    }
}

/// A minimal on-disk repo that `resolve::resolve` can find (`.oak/oak.db`),
/// on a current branch with one commit, linked to `remote`.
fn fixture_repo(dir: &Path, remote: &str) -> (SqliteRepository, String) {
    let oak_dir = dir.join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    let repo = SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();
    repo.store_branch(&Branch::new(
        "tester-ci".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("tester-ci").unwrap();
    let head = repo
        .put_commit_and_advance_refs(
            "tester-ci".to_string(),
            None,
            None,
            Vec::new(),
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
    repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
    repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
    (repo, head.to_string())
}

fn run_json(
    id: u64,
    branch: &str,
    commit: &str,
    status: &str,
    conclusion: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "workflow_name": "ci",
        "workflow_path": ".oak/workflows/ci.yml",
        "event": "push",
        "branch": branch,
        "commit_hash": commit,
        "triggered_by": "tester",
        "backend": "sandbox",
        "status": status,
        "conclusion": conclusion,
        "queued_at": "2026-07-07T23:30:27+00:00",
        "started_at": "2026-07-07T23:30:28+00:00",
        "finished_at": if conclusion.is_some() { serde_json::json!("2026-07-07T23:36:50+00:00") } else { serde_json::Value::Null },
    })
}

#[tokio::test(flavor = "current_thread")]
async fn ci_runs_lists_recent_runs() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            run_json(170, "main", "0417051147", "completed", Some("success")),
            run_json(
                153,
                "diff-rename-parity",
                "ec1d378a00",
                "completed",
                Some("failure")
            ),
        ])))
        .expect(1)
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    oak_cli::commands::ci::runs(temp.path(), 20, false)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();

    assert!(captured.contains("#170"), "got: {captured}");
    assert!(captured.contains("success"), "got: {captured}");
    assert!(captured.contains("#153"), "got: {captured}");
    assert!(captured.contains("failure"), "got: {captured}");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_status_exit_codes_track_the_merge_gate() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    let (_repo, head) = fixture_repo(temp.path(), &server.uri());

    // Success run for the branch head, plus noise for other commits — the
    // status must pick the head's run (the merge gate's subject), and among
    // several for the head, the newest.
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            run_json(171, "tester-ci", &head, "completed", Some("success")),
            run_json(170, "tester-ci", &head, "completed", Some("failure")),
            run_json(169, "other", "ffffffffffff", "completed", Some("failure")),
        ])))
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    let code = oak_cli::commands::ci::status(temp.path(), false)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();
    assert_eq!(code, 0, "newest head run concluded success: {captured}");
    assert!(captured.contains("#171"), "got: {captured}");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_status_running_and_failure_are_distinct_nonzero() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    let (_repo, head) = fixture_repo(temp.path(), &server.uri());

    let running = ResponseTemplate::new(200).set_body_json(serde_json::json!([run_json(
        172,
        "tester-ci",
        &head,
        "running",
        None
    )]));
    let scope = server
        .register_as_scoped(
            Mock::given(method("GET"))
                .and(path("/api/oak/oak/ci/runs"))
                .respond_with(running),
        )
        .await;
    oak_cli::output::begin_capture();
    let code = oak_cli::commands::ci::status(temp.path(), false)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();
    assert_eq!(code, 3, "running CI is exit 3 (retryable): {captured}");
    assert!(
        captured.contains(&format!("oak ci wait 172 --commit {head}")),
        "got: {captured}"
    );
    drop(scope);

    let failed = ResponseTemplate::new(200).set_body_json(serde_json::json!([{
        "id": 153, "workflow_name": "ci", "event": "push", "branch": "tester-ci",
        "commit_hash": head, "status": "completed", "conclusion": "failure",
        "error": "sandbox died (worker redeploy or eviction)",
    }]));
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs"))
        .respond_with(failed)
        .mount(&server)
        .await;
    oak_cli::output::begin_capture();
    let code = oak_cli::commands::ci::status(temp.path(), false)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();
    assert_eq!(code, 1, "failed CI is exit 1: {captured}");
    assert!(captured.contains("oak ci logs 153"), "got: {captured}");
    assert!(captured.contains("oak ci rerun 153"), "got: {captured}");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_status_json_names_state_and_next_commands() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    let (_repo, head) = fixture_repo(temp.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([run_json(
                171,
                "tester-ci",
                &head,
                "completed",
                Some("success")
            )])),
        )
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    let code = oak_cli::commands::ci::status(temp.path(), true)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(captured.trim()).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["state"], "success");
    assert_eq!(v["branch"], "tester-ci");
    assert_eq!(v["commit"], head);
    assert_eq!(v["run"]["id"], 171);
    assert_eq!(v["recommended_next_commands"][0], "oak merge");
}

/// fb-30: the single-run endpoint may embed raw control characters (ANSI
/// escapes, bare newlines) in step `logs` — invalid strict JSON. `oak ci
/// logs` must recover, not crash.
#[tokio::test(flavor = "current_thread")]
async fn ci_logs_survives_raw_control_chars_in_step_logs() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());

    // Hand-built body with a raw ESC (0x1b) and raw newline inside the
    // `logs` string — serde_json rejects this outright.
    let body = "{\"id\":153,\"workflow_name\":\"ci\",\"event\":\"push\",\"branch\":\"b\",\
                \"commit_hash\":\"ec1d378a\",\"status\":\"completed\",\"conclusion\":\"failure\",\
                \"error\":\"sandbox died (worker redeploy or eviction)\",\
                \"jobs\":[{\"id\":1,\"name\":\"check\",\"status\":\"completed\",\"conclusion\":\"failure\",\
                \"steps\":[{\"id\":9,\"name\":\"test\",\"status\":\"completed\",\"conclusion\":\"failure\",\
                \"exit_code\":101,\"logs\":\"\u{1b}[31merror[E0308]\u{1b}[0m\nmismatched types\"}]}]}";
    assert!(
        serde_json::from_str::<serde_json::Value>(body).is_err(),
        "fixture must reproduce the invalid-JSON server bug"
    );
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/153"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    oak_cli::commands::ci::logs(temp.path(), 153, false)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();

    assert!(captured.contains("sandbox died"), "got: {captured}");
    assert!(captured.contains("check / test"), "got: {captured}");
    assert!(captured.contains("mismatched types"), "got: {captured}");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_rerun_dispatches_manual_run_and_reports_new_id() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/153"))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
            153,
            "diff-rename-parity",
            "ec1d378a00",
            "completed",
            Some("failure"),
        )))
        .expect(1)
        .mount(&server)
        .await;
    // The re-dispatch must carry the old run's coordinates and event=manual.
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/ci/runs"))
        .and(body_partial_json(serde_json::json!({
            "workflow": "ci",
            "branch": "diff-rename-parity",
            "commit": "ec1d378a00",
            "event": "manual",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 171})))
        .expect(1)
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    oak_cli::commands::ci::rerun(temp.path(), 153, false)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();

    assert!(captured.contains("#171"), "got: {captured}");
    assert!(captured.contains("oak ci logs 171"), "got: {captured}");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_rerun_reports_id_from_hosted_run_ids_response() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/673"))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
            673,
            "main",
            "ec1d378a00",
            "completed",
            Some("failure"),
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/ci/runs"))
        .and(body_partial_json(serde_json::json!({
            "workflow": "ci",
            "branch": "main",
            "commit": "ec1d378a00",
            "event": "manual",
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"run_ids": [677]})),
        )
        .expect(1)
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    oak_cli::commands::ci::rerun(temp.path(), 673, true)
        .await
        .unwrap();
    let captured = oak_cli::output::end_capture();
    let output: serde_json::Value = serde_json::from_str(&captured).unwrap();

    assert_eq!(output["run"]["id"], 677);
    assert_eq!(output["recommended_next_commands"][1], "oak ci logs 677");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_wait_reports_terminal_state_for_the_requested_run_and_head() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());
    let commit = "ec1d378a00";

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/677"))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
            677,
            "main",
            commit,
            "completed",
            Some("success"),
        )))
        .expect(1)
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    let exit = oak_cli::commands::ci::wait(
        temp.path(),
        &[677],
        Some(commit),
        std::time::Duration::from_secs(1),
        true,
    )
    .await
    .unwrap();
    let captured = oak_cli::output::end_capture();
    let output: serde_json::Value = serde_json::from_str(&captured).unwrap();

    assert_eq!(exit, 0);
    assert_eq!(output["state"], "success");
    assert_eq!(output["expected_commit"], commit);
    assert_eq!(output["observations"][0]["requested_run_id"], 677);
    assert_eq!(output["observations"][0]["observed_run_id"], 677);
    assert_eq!(output["observations"][0]["observed_commit"], commit);
}

#[tokio::test(flavor = "current_thread")]
async fn ci_wait_rejects_a_run_from_a_different_head() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/677"))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
            677,
            "main",
            "new-head",
            "completed",
            Some("success"),
        )))
        .expect(1)
        .mount(&server)
        .await;

    let error = oak_cli::commands::ci::wait(
        temp.path(),
        &[677],
        Some("expected-head"),
        std::time::Duration::from_secs(1),
        true,
    )
    .await
    .expect_err("a different commit must never satisfy the wait");

    assert!(error.to_string().contains("expected-head"));
    assert!(error.to_string().contains("new-head"));
}

#[tokio::test(flavor = "current_thread")]
async fn ci_wait_aggregates_multiple_exact_runs_and_fails_if_any_failed() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());
    let commit = "ec1d378a00";

    for (id, conclusion) in [(677, "success"), (678, "failure")] {
        Mock::given(method("GET"))
            .and(path(format!("/api/oak/oak/ci/runs/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(run_json(
                id,
                "main",
                commit,
                "completed",
                Some(conclusion),
            )))
            .expect(1)
            .mount(&server)
            .await;
    }

    oak_cli::output::begin_capture();
    let exit = oak_cli::commands::ci::wait(
        temp.path(),
        &[677, 678],
        Some(commit),
        std::time::Duration::from_secs(1),
        true,
    )
    .await
    .unwrap();
    let output: serde_json::Value = serde_json::from_str(&oak_cli::output::end_capture()).unwrap();

    assert_eq!(exit, 1);
    assert_eq!(output["state"], "failure");
    assert_eq!(output["observations"].as_array().unwrap().len(), 2);
    assert_eq!(output["recommended_next_commands"][0], "oak ci logs 678");
}

#[tokio::test(flavor = "current_thread")]
async fn ci_wait_timeout_bounds_network_and_preserves_the_head_fence() {
    let temp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    fixture_repo(temp.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/oak/oak/ci/runs/677"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(2200))
                .set_body_json(run_json(677, "tester-ci", "target", "running", None)),
        )
        .mount(&server)
        .await;

    oak_cli::output::begin_capture();
    let started = std::time::Instant::now();
    let exit = oak_cli::commands::ci::wait(
        temp.path(),
        &[677],
        Some("target"),
        std::time::Duration::from_secs(1),
        true,
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    let output: serde_json::Value = serde_json::from_str(&oak_cli::output::end_capture()).unwrap();

    assert_eq!(exit, 3);
    assert!(
        elapsed < std::time::Duration::from_millis(1700),
        "one-second wait took {elapsed:?}"
    );
    assert_eq!(output["state"], "timeout");
    assert!(output["recommended_next_commands"][0]
        .as_str()
        .unwrap()
        .contains("--commit target"));
}
