use chrono::Utc;
use oak_cli::output;
use oak_core::{
    Branch, ChangeType, FileChange, FileMode, ManifestEntry, MetadataKey, OakError, Repository,
    SqliteRepository,
};
use tempfile::TempDir;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn seed_one_commit(repo: &SqliteRepository, branch_name: &str) {
    let branch = Branch::new(
        branch_name.to_string(),
        Some("Test branch".to_string()),
        Some("main".to_string()),
    );
    repo.store_branch(&branch).unwrap();
    repo.set_current_branch(branch_name).unwrap();

    let blob_hash = repo.put_blob(b"hello world\n".to_vec()).unwrap();
    let manifest_hash = repo
        .put_manifest(vec![ManifestEntry {
            path: "hello.txt".to_string(),
            blob_hash: blob_hash.clone(),
            mode: FileMode::Regular,
        }])
        .unwrap();
    let commit_hash = repo
        .put_commit(
            branch_name.to_string(),
            None,
            None,
            manifest_hash,
            "tester".to_string(),
            None,
            Utc::now(),
            vec![FileChange {
                path: "hello.txt".to_string(),
                change_type: ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(blob_hash),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head(branch_name, &commit_hash).unwrap();
    repo.set_head(&commit_hash).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn push_repo_flag_links_and_creates_repo_non_interactively() {
    let temp = TempDir::new().unwrap();
    oak_cli::commands::init::run(temp.path(), false).unwrap();
    std::fs::write(temp.path().join("hello.txt"), "hello agents\n").unwrap();
    oak_cli::commands::commit::run(temp.path()).unwrap();

    let repo = SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    let branch_name = repo.get_current_branch_name().unwrap().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/agents/widget"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/agents/widget/branches/{branch_name}")))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/repos"))
        .and(body_json(serde_json::json!({
            "name": "widget",
            "description": null,
            "organization_slug": "agents"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "widget"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/agents/widget/blobs/check"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "missing": []
        })))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/agents/widget/push"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "new_head": null,
            "message": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;

    output::begin_capture();
    oak_cli::commands::push::run(temp.path(), &server.uri(), false, Some("agents/widget"))
        .await
        .unwrap();
    let captured = output::end_capture();

    assert!(
        captured.contains(&format!("Pushed to {}", server.uri())),
        "expected push result, got: {captured:?}"
    );
    assert!(
        captured.contains("Run `oak merge` to land this on main"),
        "expected headless next-step guidance after creating a remote repo, got: {captured:?}"
    );

    let repo = SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    assert_eq!(
        repo.get_metadata(MetadataKey::RepoOwner)
            .unwrap()
            .as_deref(),
        Some("agents")
    );
    assert_eq!(
        repo.get_metadata(MetadataKey::RepoName).unwrap().as_deref(),
        Some("widget")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn push_success_output_includes_branch_url() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let branch_name = "tester-a71b16";
    seed_one_commit(&repo, branch_name);

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/oak/oak/branches/{branch_name}")))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    // A tiny all-inline payload skips the blobs/check round trip entirely —
    // the dedup probe costs more latency than just sending the bytes.
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/blobs/check"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "missing": []
        })))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/push"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "new_head": null,
            "message": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;

    output::begin_capture();
    oak_cli::commands::push::push_async(
        &repo,
        temp.path(),
        &server.uri(),
        "oak",
        "oak",
        Some(branch_name),
        false,
        None,
    )
    .await
    .unwrap();
    let captured = output::end_capture();

    // Piped/captured push prints a single result line — the step-by-step
    // narration (Pushing/Checking/Uploaded/Push complete) is terminal-only.
    assert!(
        captured.contains(&format!("Pushed to {}", server.uri())),
        "expected single piped result line, got: {captured:?}"
    );
    assert!(!captured.contains("Pushing"), "got: {captured:?}");
    assert!(!captured.contains("Push complete"), "got: {captured:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn push_encodes_branch_name_in_api_path() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let branch_name = "feature/foo bar";
    seed_one_commit(&repo, branch_name);

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/branches/feature%2Ffoo%20bar"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/push"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "new_head": null,
            "message": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;

    output::begin_capture();
    oak_cli::commands::push::push_async(
        &repo,
        temp.path(),
        &server.uri(),
        "oak",
        "oak",
        Some(branch_name),
        false,
        None,
    )
    .await
    .unwrap();
    output::end_capture();
}

#[tokio::test(flavor = "current_thread")]
async fn push_success_without_branch_keeps_plain_output() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    seed_one_commit(&repo, "tester-a71b16");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null
        })))
        .expect(1)
        .mount(&server)
        .await;
    // Tiny all-inline payload: the blobs/check dedup round trip is skipped
    // (sending the bytes is cheaper than the probe).
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/blobs/check"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "missing": []
        })))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/push"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "new_head": null,
            "message": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;

    output::begin_capture();
    oak_cli::commands::push::push_async(
        &repo,
        temp.path(),
        &server.uri(),
        "oak",
        "oak",
        None,
        false,
        None,
    )
    .await
    .unwrap();
    let captured = output::end_capture();

    assert!(
        captured.contains(&format!("Pushed to {}", server.uri())),
        "expected single piped result line, got: {captured:?}"
    );
    assert!(!captured.contains("/branches/"));
}

#[tokio::test(flavor = "current_thread")]
async fn push_remote_commit_conflict_returns_one_actionable_error_without_preprinting() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let branch_name = "tester-a71b16";
    seed_one_commit(&repo, branch_name);

    let remote_head = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": null
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/oak/oak/branches/{branch_name}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": remote_head
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/blobs/check"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "missing": []
        })))
        .expect(0)
        .mount(&server)
        .await;

    output::begin_capture();
    let err = oak_cli::commands::push::push_async(
        &repo,
        temp.path(),
        &server.uri(),
        "oak",
        "oak",
        Some(branch_name),
        false,
        None,
    )
    .await
    .expect_err("push should reject a remote branch head missing locally");
    let captured = output::end_capture();

    assert!(
        captured.is_empty(),
        "push_async should return the user-facing error and leave printing to the CLI entry point, got: {captured:?}"
    );
    assert!(
        matches!(err, OakError::RemoteCommitsNotInLocalHistory),
        "expected a specific push conflict variant, got: {err:?}"
    );
    assert_eq!(
        err.to_string(),
        "Conflict detected: remote has commits not in local history.\n\
         Run 'oak pull' to bring remote commits into this branch before pushing, or 'oak push --force' to overwrite remote history."
    );
}
