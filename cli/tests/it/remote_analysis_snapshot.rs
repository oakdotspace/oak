use oak_core::{
    Branch, BranchStatus, Commit, FileMode, Manifest, ManifestEntry, MetadataKey, Repository,
    SqliteRepository,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn commit(
    repo: &SqliteRepository,
    branch: &str,
    parent: Option<oak_core::Hash>,
    body: &[u8],
) -> Commit {
    let blob = repo.put_blob(body.to_vec()).unwrap();
    let manifest = Manifest::new(vec![ManifestEntry {
        path: "proof.txt".into(),
        blob_hash: blob,
        mode: FileMode::Regular,
    }]);
    repo.store_manifest(&manifest).unwrap();
    let commit = Commit::with_timestamp(
        branch.into(),
        parent,
        None,
        manifest.hash,
        "qa".into(),
        None,
        vec![],
        chrono::Utc::now(),
    )
    .unwrap();
    repo.store_commit(&commit).unwrap();
    commit
}

async fn fixture(
    headless_target: bool,
) -> (
    tempfile::TempDir,
    SqliteRepository,
    Commit,
    Commit,
    Commit,
    MockServer,
) {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(temp.path().join(".oak")).unwrap();
    let repo = SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    let main = commit(&repo, "main", None, b"main");
    let remote = commit(&repo, "feature", Some(main.hash.clone()), b"remote");
    let local = commit(
        &repo,
        "feature",
        Some(remote.hash.clone()),
        b"local-unpushed",
    );
    let mut feature = Branch::new(
        "feature".into(),
        Some("local description".into()),
        Some("main".into()),
    );
    feature.status = BranchStatus::Open;
    repo.store_branch(&feature).unwrap();
    repo.set_branch_head("feature", &local.hash).unwrap();
    repo.store_branch(&Branch::new(
        "main".into(),
        Some("local main description".into()),
        None,
    ))
    .unwrap();
    repo.set_branch_head("main", &main.hash).unwrap();
    repo.set_current_branch("feature").unwrap();
    let server = MockServer::start().await;
    for (key, value) in [
        (MetadataKey::RemoteUrl, server.uri()),
        (MetadataKey::RepoOwner, "oak".into()),
        (MetadataKey::RepoName, "oak".into()),
    ] {
        repo.set_metadata(key, &value).unwrap();
    }
    let target = if headless_target {
        serde_json::json!({"name":"main"})
    } else {
        serde_json::json!({"name":"main","head":main.hash.to_string()})
    };
    Mock::given(method("GET")).and(path("/api/oak/oak/branches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"branches":[
            {"name":"feature","head":remote.hash.to_string(),"parent_branch":"main","description":"remote description","status":"closed"}, target
        ]}))).mount(&server).await;
    (temp, repo, main, remote, local, server)
}

fn assert_local_metadata_unchanged(repo: &SqliteRepository, local: &Commit) {
    assert_eq!(
        repo.get_branch_head("feature").unwrap().as_ref(),
        Some(&local.hash)
    );
    let branch = repo.get_branch("feature").unwrap().unwrap();
    assert_eq!(branch.description.as_deref(), Some("local description"));
    assert_eq!(branch.status, BranchStatus::Open);
    assert_eq!(branch.parent_branch.as_deref(), Some("main"));
}

#[tokio::test]
async fn remote_triage_preserves_local_metadata_and_uses_remote_head() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (temp, repo, _main, remote, local, _server) = fixture(false).await;
    oak_cli::output::begin_capture();
    oak_cli::commands::triage::remote_branch_triage_json(
        temp.path(),
        "main",
        // The fixture's remote branch is closed; triage covers open
        // branches unless asked for all.
        Some("all"),
        oak_cli::commands::triage::AnalysisDepth::Summary,
        None,
        None,
    )
    .await
    .unwrap();
    let json: serde_json::Value =
        serde_json::from_str(oak_cli::output::end_capture().trim()).unwrap();
    assert_eq!(json["rows"][0]["branch_head"], remote.hash.to_string());
    assert_local_metadata_unchanged(&repo, &local);
}
