use oak_cli::output;
use oak_core::{Hash, OakError, SqliteRepository};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "current_thread")]
async fn pull_409_returns_one_actionable_conflict_error_without_preprinting() {
    let temp = TempDir::new().unwrap();
    let oak_dir = temp.path().join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    let repo = SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();
    let lock = oak_cli::workdir_lock::WorkdirLock::acquire(&oak_dir).unwrap();
    let local_head =
        Hash::from_hex("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef").unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/pull"))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&server)
        .await;

    output::begin_capture();
    let err = oak_cli::commands::pull::pull_async(
        &lock,
        &repo,
        &server.uri(),
        "oak/oak/pull",
        Some("tester"),
        Some(&local_head),
        false,
        temp.path(),
        None,
    )
    .await
    .expect_err("409 pull response must be surfaced as a conflict");
    let captured = output::end_capture();

    assert!(
        captured.is_empty(),
        "pull_async should return the user-facing error and leave printing to the CLI entry point, got: {captured:?}"
    );
    assert!(
        matches!(err, OakError::LocalCommitsNotInRemoteHistory),
        "expected a specific pull conflict variant, got: {err:?}"
    );
    assert_eq!(
        err.to_string(),
        "Conflict detected: local has commits not in remote history.\n\
         Use 'oak pull --force' to discard local commits and sync with remote."
    );
}
