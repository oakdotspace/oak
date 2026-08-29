use oak_cli::commands::repo;
use oak_core::{MetadataKey, Repository, SqliteRepository};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn mount_capability(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity/capabilities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "credential_presented": true,
            "credential_accepted": true
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn incomplete_history_stops_before_destination_creation_or_pull() {
    let server = MockServer::start().await;
    mount_capability(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "content_incomplete",
            "healthy": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "snapshot_token": "test-snapshot",
            "scope": {"commit_count": 2, "manifest_count": 2, "blob_count": 1, "chunk_count": 0},
            "findings": [{
                "code": "missing_blob_mapping",
                "blob_hash": "deadbeef",
                "affected": [{"commit": "old", "path": "legacy.bin"}],
                "recoverability": "requires_authoritative_bytes",
                "detail": "reachable blob deadbeef has no chunk mapping"
            }],
            "head_affected": false,
            "shallow_recovery_available": true,
            "recommended_next_commands": ["oak clone oak/repo --shallow"]
        })))
        .expect(1)
        .mount(&server)
        .await;

    // No /pull mock is mounted. Reaching the bulk-download phase would fail
    // with a different request and make the mock server expose the regression.
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("repo");
    let error = repo::clone_repo(&server.uri(), "oak/repo", &destination, false)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("content_incomplete"));
    assert!(error.to_string().contains("--shallow"));
    assert!(!destination.exists());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn selected_branch_and_cone_are_proved_before_shallow_pull() {
    let server = MockServer::start().await;
    mount_capability(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .and(query_param("depth", "1"))
        .and(query_param("branch", "feature"))
        .and(query_param("paths", "docs/api,src"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "content_incomplete",
            "healthy": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "snapshot_token": "test-snapshot",
            "scope": {"depth": 1, "commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 0},
            "findings": [{
                "code": "missing_blob_mapping",
                "blob_hash": "deadbeef",
                "affected": [{"commit": "feature-head", "path": "src/main.rs"}],
                "recoverability": "requires_authoritative_bytes",
                "detail": "selected content is unavailable"
            }],
            "head_affected": true,
            "shallow_recovery_available": false
        })))
        .expect(1)
        .mount(&server)
        .await;

    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("repo");
    let cone = oak_core::SparseCone::new(["src", "docs/api"]);
    let error = repo::clone_repo_sparse_on_branch(
        &server.uri(),
        "oak/repo",
        &destination,
        true,
        cone,
        Some("feature"),
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("content_incomplete"));
    assert!(!destination.exists());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn complete_depth_one_squash_proof_allows_clone_to_reach_pull() {
    let server = MockServer::start().await;
    mount_capability(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .and(query_param("depth", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "healthy",
            "healthy": true,
            "complete": true,
            "truncated": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "snapshot_token": "test-snapshot",
            "scope": {"depth": 1, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
            "omitted_parent_edges": ["primary-parent", "merge-parent"]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("depth", "1"))
        .respond_with(ResponseTemplate::new(503).set_body_string("pull sentinel"))
        .expect(1)
        .mount(&server)
        .await;

    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("repo");
    let error = repo::clone_repo(&server.uri(), "oak/repo", &destination, true)
        .await
        .expect_err("sentinel pull intentionally fails after preflight");
    assert!(!error.to_string().contains("content_incomplete"), "{error}");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn api_key_environment_selects_and_sends_the_authenticated_clone_proof() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity/capabilities"))
        .and(header("authorization", "Bearer process-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "credential_presented": true,
            "credential_accepted": true
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .and(header("authorization", "Bearer process-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "content_incomplete",
            "healthy": false,
            "complete": true,
            "truncated": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "snapshot_token": "test-snapshot",
            "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 1},
            "findings": [{
                "code": "missing_chunk_object",
                "affected": [],
                "recoverability": "requires_authoritative_bytes",
                "detail": "authenticated proof sentinel"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("repo");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"))
        .args([
            "clone",
            "--remote",
            &server.uri(),
            "oak/repo",
            destination.to_str().unwrap(),
        ])
        .env("OAK_API_KEY", "process-api-key")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .output()
        .await
        .expect("run isolated oak process");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("authenticated proof sentinel"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!destination.exists());
}

#[tokio::test]
async fn blank_api_key_environment_falls_back_to_the_stored_remote_credential() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity/capabilities"))
        .and(header("authorization", "Bearer stored-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "credential_presented": true,
            "credential_accepted": true
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .and(header("authorization", "Bearer stored-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "healthy",
            "healthy": true,
            "complete": true,
            "truncated": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "snapshot_token": "test-snapshot",
            "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
            "findings": []
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("integrity_snapshot", "test-snapshot"))
        .and(header("authorization", "Bearer stored-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null,
            "branch": null,
            "branches": [],
            "commits": [],
            "blobs": [],
            "trees": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let oak_dir = home.path().join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    std::fs::write(
        oak_dir.join("credentials"),
        serde_json::to_vec(&serde_json::json!([{
            "server": server.uri(),
            "token": "stored-api-key",
            "username": "stored-user"
        }]))
        .unwrap(),
    )
    .unwrap();
    let destination = home.path().join("repo");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"))
        .args([
            "clone",
            "--remote",
            &server.uri(),
            "oak/repo",
            destination.to_str().unwrap(),
        ])
        .env("HOME", home.path())
        .env("OAK_API_KEY", " \t ")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .output()
        .await
        .expect("run isolated oak process");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cloned = SqliteRepository::open(&destination.join(".oak/oak.db")).unwrap();
    assert_eq!(
        cloned.get_metadata(MetadataKey::ApiKey).unwrap().as_deref(),
        Some("stored-api-key")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn clone_does_not_persist_a_credential_the_server_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity/capabilities"))
        .and(header("authorization", "Bearer rejected-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "credential_presented": true,
            "credential_accepted": false
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .and(header("authorization", "Bearer rejected-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "healthy",
            "healthy": true,
            "complete": true,
            "truncated": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "snapshot_token": "public-snapshot",
            "scope": {"commit_count": 0, "manifest_count": 0, "blob_count": 0, "chunk_count": 0},
            "findings": []
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("integrity_snapshot", "public-snapshot"))
        .and(header("authorization", "Bearer rejected-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null,
            "branch": null,
            "branches": [],
            "commits": [],
            "blobs": [],
            "trees": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("repo");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"))
        .args([
            "clone",
            "--remote",
            &server.uri(),
            "oak/repo",
            destination.to_str().unwrap(),
        ])
        .env("HOME", home.path())
        .env("OAK_API_KEY", "rejected-api-key")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .output()
        .await
        .expect("run isolated oak process");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cloned = SqliteRepository::open(&destination.join(".oak/oak.db")).unwrap();
    assert_eq!(cloned.get_metadata(MetadataKey::ApiKey).unwrap(), None);
    assert!(String::from_utf8_lossy(&output.stderr).contains("not persisted"));
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn clone_repreflights_once_on_snapshot_race_and_binds_nondefault_branch() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity/capabilities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "schema_version": 1,
            "clone_preflight_profile": "bounded_v1",
            "credential_presented": false,
            "credential_accepted": false
        })))
        .expect(2)
        .mount(&server)
        .await;

    let proof_attempt = Arc::new(AtomicUsize::new(0));
    let proof_attempt_for_response = proof_attempt.clone();
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/integrity"))
        .and(query_param("verify", "metadata"))
        .and(query_param("depth", "1"))
        .and(query_param("branch", "feature"))
        .respond_with(move |_request: &wiremock::Request| {
            let attempt = proof_attempt_for_response.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": if attempt == 0 { "snapshot-a" } else { "snapshot-b" },
                "scope": {"depth": 1, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "findings": []
            }))
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("depth", "1"))
        .and(query_param("branch_name", "feature"))
        .and(query_param("integrity_snapshot", "snapshot-a"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pull"))
        .and(query_param("depth", "1"))
        .and(query_param("branch_name", "feature"))
        .and(query_param("integrity_snapshot", "snapshot-b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null,
            "branch": {
                "name": "feature",
                "description": null,
                "parent_branch": "main",
                "status": "open",
                "created_at": "2026-01-01T00:00:00Z"
            },
            "branches": [{
                "name": "feature",
                "description": null,
                "parent_branch": "main",
                "status": "open",
                "created_at": "2026-01-01T00:00:00Z"
            }],
            "commits": [],
            "blobs": [],
            "trees": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("repo");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"))
        .args([
            "clone",
            "--remote",
            &server.uri(),
            "--shallow",
            "--branch",
            "feature",
            "oak/repo",
            destination.to_str().unwrap(),
        ])
        .env("HOME", home.path())
        .env_remove("OAK_API_KEY")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .output()
        .await
        .expect("run isolated oak process");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(proof_attempt.load(Ordering::SeqCst), 2);
}
