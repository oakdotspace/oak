#[test]
fn ancestor_tip_proof_bounds_irrelevant_history_scans() {
    use oak_core::{Commit, Repository, SqliteRepository, Tree};
    let temp = tempfile::TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let mut parent = None;
    for _ in 0..160 {
        let commit = Commit::new(
            "main".into(),
            parent,
            None,
            Tree::empty_hash(),
            "test".into(),
            None,
            vec![],
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        parent = Some(commit.hash);
    }
    let target = parent.unwrap();
    let child = Commit::new(
        "feature".into(),
        Some(target.clone()),
        None,
        Tree::empty_hash(),
        "test".into(),
        None,
        vec![],
    )
    .unwrap();
    repo.store_commit(&child).unwrap();
    let (certificate, left, right) =
        super::certify_common_ancestor(&repo, &child.hash, &target).unwrap();
    assert_eq!(
        certificate,
        super::CommonAncestorCertificate::Certified(target)
    );
    assert!(
        left.ancestors.len() <= 64 && right.ancestors.len() <= 64,
        "a verified ancestor tip needs no unbounded residual scan"
    );
    assert!(!left.residual_scan_complete() && !right.residual_scan_complete());
    let sibling = Commit::new(
        "other".into(),
        child.parent_hash.clone(),
        None,
        Tree::empty_hash(),
        "other".into(),
        None,
        vec![],
    )
    .unwrap();
    repo.store_commit(&sibling).unwrap();
    assert_eq!(
        super::nearby_ancestor_base(&repo, &child.hash, &sibling.hash).unwrap(),
        None
    );
    let (_, left, right) =
        super::certify_common_ancestor(&repo, &child.hash, &sibling.hash).unwrap();
    assert!(left.residual_scan_complete() && right.residual_scan_complete());
    assert!(left.ancestors.len() > 64 && right.ancestors.len() > 64);
}

use super::*;
use oak_core::FileChange;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "current_thread")]
async fn a_412_is_one_refusal_and_never_polls_ci() {
    let temp = tempfile::TempDir::new().unwrap();
    let oak_dir = temp.path().join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    let repo = oak_core::SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();

    let manifest = repo.put_manifest(Vec::new()).unwrap();
    let main = oak_core::Commit::new(
        "main".to_string(),
        None,
        None,
        manifest.clone(),
        "tester".to_string(),
        Some("main".to_string()),
        Vec::new(),
    )
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.store_commit(&main).unwrap();
    repo.set_branch_head("main", &main.hash).unwrap();
    let feature = oak_core::Commit::new(
        "feature".to_string(),
        Some(main.hash.clone()),
        None,
        manifest.clone(),
        "tester".to_string(),
        Some("feature".to_string()),
        Vec::new(),
    )
    .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.store_commit(&feature).unwrap();
    repo.set_branch_head("feature", &feature.hash).unwrap();
    repo.set_current_branch("feature").unwrap();

    let server = MockServer::start().await;
    repo.set_metadata(MetadataKey::RemoteUrl, &server.uri())
        .unwrap();
    repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
    repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
    // A 412 is one refusal, with no polling and no second POST.
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/branches/feature/merge"))
        .respond_with(ResponseTemplate::new(412).set_body_string("CI delivery is still in flight"))
        .expect(1)
        .mount(&server)
        .await;

    let lock = crate::workdir_lock::WorkdirLock::acquire(&oak_dir).unwrap();
    let error = merge_to_main_via_server(&lock, &repo, temp.path(), "feature", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("HTTP 412"), "{error}");
    assert!(!error.contains("CI"), "{error}");
    assert!(!error.contains("still in flight"), "{error}");
    assert!(!error.contains("--wait"), "{error}");
    assert_eq!(
        repo.get_branch_head("main").unwrap(),
        Some(main.hash.clone())
    );
}

#[test]
fn server_conflict_paths_parsed_from_message() {
    let body = r#"{"error":"Merge conflict: 2 file(s) have overlapping edits on both branches: src/a.rs, src/b.rs"}"#;
    match server_merge_conflict_error("feature", body) {
        OakError::MergeConflict(n) => assert_eq!(n, 2),
        other => panic!("expected MergeConflict, got: {other}"),
    }
}

#[test]
fn server_conflict_structured_paths_win_over_message() {
    let body =
        r#"{"error":"Merge conflict: stale message","conflict_paths":["x.rs","y.rs","z.rs"]}"#;
    match server_merge_conflict_error("feature", body) {
        OakError::MergeConflict(n) => assert_eq!(n, 3),
        other => panic!("expected MergeConflict, got: {other}"),
    }
}

#[test]
fn server_conflict_without_paths_omits_server_message() {
    let body = r#"{"error":"Merge conflict: branch is read-only"}"#;
    match server_merge_conflict_error("feature", body) {
        OakError::Server(msg) => {
            assert_eq!(msg, "Merge failed: HTTP 409 Conflict")
        }
        other => panic!("expected Server, got: {other}"),
    }
}

#[test]
fn server_conflict_non_json_body_falls_back_to_generic() {
    match server_merge_conflict_error("feature", "<html>oops</html>") {
        OakError::Server(msg) => {
            assert_eq!(msg, "Merge failed: HTTP 409 Conflict")
        }
        other => panic!("expected Server, got: {other}"),
    }
    match server_merge_conflict_error("feature", "  ") {
        OakError::Server(msg) => assert_eq!(msg, "Merge failed: HTTP 409 Conflict"),
        other => panic!("expected Server, got: {other}"),
    }
}

#[test]
fn malformed_merge_acknowledgement_is_unconfirmed_without_echoing_value() {
    let marker = "SYNTHETIC_PRIVATE_ERROR_MARKER";
    let merged = MergeResponse {
        message: "merged".to_string(),
        commit_hash: marker.to_string(),
        manifest_hash: None,
        parent_hash: None,
        merge_parent_hash: None,
        branch_name: None,
        author: None,
        timestamp: None,
    };
    let error = validate_merge_receipt(
        &merged,
        Some(&Hash("a".repeat(64))),
        &["oak branch show feature --remote --json".to_string()],
    )
    .expect_err("malformed successful acknowledgement must remain unconfirmed");
    assert!(matches!(error, OakError::PublicationUnconfirmed { .. }));
    assert!(!error.to_string().contains(marker));
}

#[test]
fn merge_reconciliation_shell_quotes_valid_unsafe_branch_names() {
    assert_eq!(
        merge_publication_reconciliation_commands("qa;:"),
        ["oak branch show --remote --json -- 'qa;:'"]
    );
}

#[test]
fn merge_acknowledgement_must_name_the_submitted_branch_head_when_present() {
    let submitted = Hash("a".repeat(64));
    let merged = MergeResponse {
        message: "merged".to_string(),
        commit_hash: "b".repeat(64),
        manifest_hash: None,
        parent_hash: None,
        merge_parent_hash: Some("c".repeat(64)),
        branch_name: None,
        author: None,
        timestamp: None,
    };
    assert!(matches!(
        validate_merge_receipt(
            &merged,
            Some(&submitted),
            &["oak branch show feature --remote --json".to_string()],
        ),
        Err(OakError::PublicationUnconfirmed { .. })
    ));
}

#[test]
fn compact_merge_message_subject_uses_first_line_and_bounds_length() {
    let long = format!("{}\n\nbody", "x".repeat(160));
    let subject = compact_merge_message_subject(&long).unwrap();
    assert!(subject.ends_with("..."));
    assert!(subject.len() <= 123);
    assert_eq!(
        compact_merge_message_subject("\n  short subject  \nbody").as_deref(),
        Some("short subject")
    );
    assert!(compact_merge_message_subject(" \n\t").is_none());
}

/// A local `main` at a base commit, plus a merged manifest (base +
/// feature.txt) already in storage: the fast path's precondition.
fn repo_with_merged_manifest(temp: &tempfile::TempDir) -> (oak_core::SqliteRepository, Hash, Hash) {
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "README.md".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(base_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &base_head).unwrap();

    let (feature_entry, _feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
    let merged_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
    (repo, base_head, merged_manifest_hash)
}

/// The squash commit as the server mints it: hashed over the server's
/// author and clock, neither of which the merge receipt carries.
fn server_squash_commit(manifest_hash: Hash, parent_hash: Hash) -> oak_core::Commit {
    oak_core::Commit::with_timestamp(
        "main".to_string(),
        Some(parent_hash),
        Some(Hash("cd".repeat(32))),
        manifest_hash,
        "zach".to_string(),
        Some("ship feature".to_string()),
        Vec::new(),
        chrono::DateTime::parse_from_rfc3339("2026-10-22T02:14:31.185316+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc),
    )
    .unwrap()
}

fn merge_receipt(commit: &oak_core::Commit) -> MergeResponse {
    MergeResponse {
        message: commit.message.clone().unwrap(),
        commit_hash: commit.hash.to_string(),
        manifest_hash: Some(commit.manifest_hash.to_string()),
        parent_hash: commit.parent_hash.as_ref().map(Hash::to_string),
        merge_parent_hash: commit.merge_parent_hash.as_ref().map(Hash::to_string),
        branch_name: None,
        author: None,
        timestamp: None,
    }
}

async fn mount_commit_info(server: &MockServer, commit: &oak_core::Commit, author: &str) {
    Mock::given(method("POST"))
        .and(path("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [{
                "hash": commit.hash.to_string(),
                "branch_name": commit.branch_name,
                "parent_hash": commit.parent_hash.as_ref().map(Hash::to_string),
                "merge_parent_hash": commit.merge_parent_hash.as_ref().map(Hash::to_string),
                "manifest_hash": commit.manifest_hash.to_string(),
                "author": author,
                "message": commit.message,
                "timestamp": commit.timestamp.to_rfc3339(),
            }],
            "trees": [],
        })))
        .mount(server)
        .await;
}

async fn ingest(
    repo: &dyn Repository,
    merged: &MergeResponse,
    server: &MockServer,
) -> Option<Hash> {
    try_ingest_merged_main(repo, merged, &server.uri(), "oak", "oak", None)
        .await
        .unwrap()
}

/// zach/nas-monitoring 0b40b5ee: the fast path stored the server's hash
/// over a placeholder author and the client's clock, and `oak file
/// inspect` then reported main's head as corrupt.
#[tokio::test(flavor = "current_thread")]
async fn ingested_main_row_reproduces_the_server_hash() {
    let temp = tempfile::TempDir::new().unwrap();
    let (repo, base_head, merged_manifest) = repo_with_merged_manifest(&temp);
    let squash = server_squash_commit(merged_manifest.clone(), base_head);
    let server = MockServer::start().await;
    mount_commit_info(&server, &squash, "zach").await;

    let ingested = ingest(&repo, &merge_receipt(&squash), &server).await;
    assert_eq!(ingested.as_ref(), Some(&squash.hash));
    let stored = repo.get_commit(&squash.hash).unwrap().unwrap();
    stored.verify_fields().unwrap();
    assert_eq!(stored.author, "zach");
    assert_eq!(stored.timestamp, squash.timestamp);
    assert_eq!(stored.message.as_deref(), Some("ship feature"));
    // No server file rows: the display rows come from the local diff.
    assert_eq!(stored.files.len(), 1);
    assert_eq!(stored.files[0].path, "feature.txt");
    assert_eq!(stored.files[0].change_type, oak_core::ChangeType::Added);
    assert_eq!(
        repo.get_branch_head("main").unwrap(),
        Some(squash.hash.clone())
    );

    let snapshot = oak_core::SqliteRepository::open_read_only(&temp.path().join("oak.db")).unwrap();
    let inspection = snapshot
        .inspect_pinned_file(squash.hash.as_str(), "feature.txt", 1 << 20)
        .unwrap();
    let json = serde_json::to_value(&inspection).unwrap();
    assert_eq!(json["status"], "verified", "{json}");
}

#[tokio::test(flavor = "current_thread")]
async fn ingest_falls_back_when_the_server_cannot_prove_the_commit() {
    let temp = tempfile::TempDir::new().unwrap();
    let (repo, base_head, merged_manifest) = repo_with_merged_manifest(&temp);
    let squash = server_squash_commit(merged_manifest, base_head.clone());
    let merged = merge_receipt(&squash);

    // No `/commits/info` (older server, network blip): store nothing.
    let silent = MockServer::start().await;
    assert_eq!(ingest(&repo, &merged, &silent).await, None);

    // Metadata whose fields don't reproduce the hash: store nothing.
    let wrong = MockServer::start().await;
    mount_commit_info(&wrong, &squash, "<remote>").await;
    assert_eq!(ingest(&repo, &merged, &wrong).await, None);

    assert!(repo.get_commit(&squash.hash).unwrap().is_none());
    assert_eq!(repo.get_branch_head("main").unwrap(), Some(base_head));
}

#[tokio::test(flavor = "current_thread")]
async fn ingest_repairs_a_placeholder_row_from_an_older_binary() {
    let temp = tempfile::TempDir::new().unwrap();
    let (repo, base_head, merged_manifest) = repo_with_merged_manifest(&temp);
    let squash = server_squash_commit(merged_manifest, base_head);
    repo.store_commit(&oak_core::Commit {
        author: "<remote>".to_string(),
        timestamp: chrono::Utc::now(),
        ..squash.clone()
    })
    .unwrap();
    let server = MockServer::start().await;
    mount_commit_info(&server, &squash, "zach").await;

    let ingested = ingest(&repo, &merge_receipt(&squash), &server).await;
    assert_eq!(ingested.as_ref(), Some(&squash.hash));
    let stored = repo.get_commit(&squash.hash).unwrap().unwrap();
    stored.verify_fields().unwrap();
    assert_eq!(stored.author, "zach");
}

fn manifest_entry(repo: &dyn Repository, path: &str, content: &str) -> (ManifestEntry, Hash) {
    let blob_hash = repo.put_blob(content.as_bytes().to_vec()).unwrap();
    (
        ManifestEntry {
            path: path.to_string(),
            blob_hash: blob_hash.clone(),
            mode: oak_core::FileMode::Regular,
        },
        blob_hash,
    )
}

#[test]
fn lca_manifest_errors_without_verified_common_ancestor() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new("left".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
        .unwrap();

    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            None,
            None,
            left_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();

    let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
    let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
    let right_head = repo
        .put_commit(
            "right".to_string(),
            None,
            None,
            right_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("right", &right_head).unwrap();

    let err = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap_err();
    assert!(
        matches!(
            err,
            OakError::NoVerifiedCommonAncestor {
                ref left,
                ref right
            } if left == "left" && right == "right"
        ),
        "expected clear no-common-ancestor error, got {err}"
    );
}

#[test]
fn lca_manifest_allows_declared_root_base_despite_branch_side_gap() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new(
        "left".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();

    let missing_parent = Hash("ab".repeat(32));
    let (root_entry, _) = manifest_entry(&repo, "root.txt", "root\n");
    let root_manifest_hash = repo.put_manifest(vec![root_entry]).unwrap();
    let root_head = repo
        .put_commit(
            "left".to_string(),
            None,
            None,
            root_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();

    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            Some(root_head),
            Some(missing_parent.clone()),
            left_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();

    let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
    let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
    let right_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            right_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("main", &right_head).unwrap();

    let root = find_lca_root_with_parent(&repo, "left", "main", Some(&right_head)).unwrap();
    assert_eq!(
        root,
        oak_core::Tree::empty_hash(),
        "declared root-seeded branch should use the empty repository tree"
    );
}

#[test]
fn lca_manifest_reports_incomplete_ancestry_without_verified_root() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new(
        "left".to_string(),
        None,
        Some("right".to_string()),
    ))
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
        .unwrap();

    let missing_parent = Hash("ab".repeat(32));
    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            Some(missing_parent.clone()),
            None,
            left_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();

    let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
    let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
    let right_head = repo
        .put_commit(
            "right".to_string(),
            None,
            None,
            right_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("right", &right_head).unwrap();

    let err = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap_err();
    assert!(
        matches!(
            err,
            OakError::IncompleteAncestry {
                ref left,
                ref right,
                ref missing
            } if left == "left" && right == "right" && missing.contains(missing_parent.short())
        ),
        "expected incomplete-ancestry error, got {err}"
    );
}

#[test]
fn lca_manifest_reports_incomplete_ancestry_before_stale_common_base() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new("left".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
        .unwrap();

    let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();

    let missing_merge_parent = Hash("cd".repeat(32));
    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            Some(base_head.clone()),
            Some(missing_merge_parent.clone()),
            left_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();
    repo.set_branch_head("right", &base_head).unwrap();

    let err = find_lca_root_with_parent(&repo, "left", "right", Some(&base_head)).unwrap_err();
    assert!(
        matches!(
            err,
            OakError::IncompleteAncestry {
                ref left,
                ref right,
                ref missing
            } if left == "left" && right == "right" && missing.contains(missing_merge_parent.short())
        ),
        "expected incomplete-ancestry error instead of stale base, got {err}"
    );
}

#[test]
fn lca_manifest_allows_missing_history_older_than_selected_base() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new("left".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
        .unwrap();

    let missing_older_parent = Hash("ef".repeat(32));
    let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            Some(missing_older_parent),
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();

    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest_hash = repo
        .put_manifest(vec![base_entry.clone(), left_entry])
        .unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            Some(base_head.clone()),
            None,
            left_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();
    repo.set_branch_head("right", &base_head).unwrap();

    let root = find_lca_root_with_parent(&repo, "left", "right", Some(&base_head)).unwrap();
    assert_eq!(root, oak_core::build_tree(&[base_entry]).unwrap().root_hash);
}

#[test]
fn lca_manifest_allows_declared_root_base_despite_parent_side_gap() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new(
        "left".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();

    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest_hash = repo.put_manifest(vec![left_entry]).unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            None,
            None,
            left_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();

    let missing_right_parent = Hash("98".repeat(32));
    let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
    let right_manifest_hash = repo.put_manifest(vec![right_entry]).unwrap();
    let right_head = repo
        .put_commit(
            "main".to_string(),
            Some(missing_right_parent),
            None,
            right_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("main", &right_head).unwrap();

    let root = find_lca_root_with_parent(&repo, "left", "main", Some(&right_head)).unwrap();
    assert_eq!(
        root,
        oak_core::Tree::empty_hash(),
        "declared root-seeded branch should use the empty repository tree"
    );
}

#[test]
fn lca_manifest_does_not_use_merge_parent_root_as_declared_empty_base() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new(
        "left".to_string(),
        None,
        Some("right".to_string()),
    ))
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("right".to_string(), None, None))
        .unwrap();

    let (left_root_entry, _) = manifest_entry(&repo, "left-root.txt", "left root\n");
    let left_root_manifest = repo.put_manifest(vec![left_root_entry]).unwrap();
    let left_root = repo
        .put_commit(
            "left".to_string(),
            None,
            None,
            left_root_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();

    let (foreign_root_entry, _) = manifest_entry(&repo, "foreign-root.txt", "foreign root\n");
    let foreign_root_manifest = repo.put_manifest(vec![foreign_root_entry]).unwrap();
    let foreign_root = repo
        .put_commit(
            "other".to_string(),
            None,
            None,
            foreign_root_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();

    let (left_entry, _) = manifest_entry(&repo, "left.txt", "left\n");
    let left_manifest = repo.put_manifest(vec![left_entry]).unwrap();
    let left_head = repo
        .put_commit(
            "left".to_string(),
            Some(left_root),
            Some(foreign_root),
            left_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("left", &left_head).unwrap();

    let (right_entry, _) = manifest_entry(&repo, "right.txt", "right\n");
    let right_manifest = repo.put_manifest(vec![right_entry]).unwrap();
    let right_head = repo
        .put_commit(
            "right".to_string(),
            None,
            None,
            right_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("right", &right_head).unwrap();

    let err = find_lca_root_with_parent(&repo, "left", "right", Some(&right_head)).unwrap_err();
    assert!(
        matches!(
            err,
            OakError::NoVerifiedCommonAncestor {
                ref left,
                ref right
            } if left == "left" && right == "right"
        ),
        "merge-parent root must not trigger empty-base fallback, got {err}"
    );
}

#[test]
fn merge_continue_preserves_incomplete_ancestry_when_recomputing_state() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();

    let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("main", &base_head).unwrap();

    let missing_edge = Hash("12".repeat(32));
    let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(base_head),
            Some(missing_edge),
            feature_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();
    repo.set_current_branch("feature").unwrap();
    repo.set_head(&feature_head).unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();

    let err = merge_continue(temp.path()).unwrap_err();
    assert!(
        matches!(err, OakError::IncompleteAncestry { .. }),
        "expected typed incomplete ancestry error, got {err:?}"
    );
}

#[test]
fn recompute_merge_state_fails_when_parent_manifest_is_missing() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();

    let missing_manifest = Hash("44".repeat(32));
    let parent_commit = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        missing_manifest.clone(),
        "tester".to_string(),
        None,
        Vec::new(),
        chrono::Utc::now(),
    )
    .unwrap();
    let parent_head = parent_commit.hash.clone();
    repo.store_commit(&parent_commit).unwrap();
    repo.set_branch_head("main", &parent_head).unwrap();

    let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(parent_head),
            None,
            feature_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();

    let err = recompute_merge_state(&repo, "feature", "main").unwrap_err();
    assert!(
        matches!(
            err,
            OakError::IncompleteManifestData {
                ref left,
                ref right,
                ref missing
            } if left == "feature" && right == "main" && missing.contains(missing_manifest.short())
        ),
        "expected typed missing-manifest error, got {err:?}"
    );
}

#[test]
fn merge_continue_fails_closed_when_recorded_merge_manifest_is_missing() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
    let manifest_hash = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: blob,
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
    let head = repo
        .put_commit(
            "feature".to_string(),
            None,
            None,
            manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("feature", &head).unwrap();
    repo.set_head(&head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

    let missing_merged_manifest = Hash("54".repeat(32));
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
    std::fs::write(
        temp.path().join(".oak/MERGE_STATE"),
        serde_json::to_string(&MergeState {
            merged_manifest_hash: missing_merged_manifest.to_string(),
            conflict_paths: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();

    output::begin_capture();
    let err =
        merge_continue(temp.path()).expect_err("missing recorded merge manifest must fail closed");
    let _ = output::end_capture();

    assert!(
        matches!(
            err,
            OakError::IncompleteManifestData {
                ref left,
                ref right,
                ref missing
            } if left == "merge state"
                && right == "recorded merge"
                && missing.contains(missing_merged_manifest.short())
        ),
        "expected typed missing-manifest error, got {err:?}"
    );
    assert!(temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(temp.path().join(".oak/MERGE_STATE").exists());
}

#[test]
fn merge_abort_clears_state_when_head_manifest_is_missing() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    let missing_manifest = Hash("55".repeat(32));
    let head_commit = Commit::with_timestamp(
        "feature".to_string(),
        None,
        None,
        missing_manifest,
        "tester".to_string(),
        None,
        Vec::new(),
        chrono::Utc::now(),
    )
    .unwrap();
    let head = head_commit.hash.clone();
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("feature", &head).unwrap();
    repo.set_head(&head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
    std::fs::write(
        temp.path().join(".oak/MERGE_STATE"),
        serde_json::to_string(&MergeState {
            merged_manifest_hash: Hash("56".repeat(32)).to_string(),
            conflict_paths: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("abort should clear merge state even if HEAD is incomplete");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected explicit partial abort message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_MSG").exists());
    assert!(!temp.path().join(".oak/MERGE_STATE").exists());
}

#[test]
fn merge_abort_clears_state_when_head_commit_row_is_missing() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    let head = Hash("57".repeat(32));
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("feature").unwrap();
    repo.set_foreign_keys(false).unwrap();
    repo.set_branch_head("feature", &head).unwrap();
    repo.set_head(&head).unwrap();
    repo.set_foreign_keys(true).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("abort should clear merge state even if HEAD row is missing");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected honest unchanged-worktree message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_MSG").exists());
}

#[test]
fn merge_abort_clears_state_when_head_blob_is_missing() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    let missing_blob = Hash("58".repeat(32));
    repo.set_foreign_keys(false).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: missing_blob,
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
    repo.set_foreign_keys(true).unwrap();
    let head = repo
        .put_commit(
            "feature".to_string(),
            None,
            None,
            head_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("feature", &head).unwrap();
    repo.set_head(&head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("abort should clear merge state even if HEAD blob is missing");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected honest unchanged-worktree message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_MSG").exists());
}

#[test]
fn merge_abort_clears_truncated_merge_head() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let _repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("abort should clear corrupt merge state");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected honest unchanged-worktree message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_MSG").exists());
}

#[test]
fn merge_abort_preserves_untracked_files() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
    let head = repo
        .put_commit(
            "feature".to_string(),
            None,
            None,
            head_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("feature", &head).unwrap();
    repo.set_head(&head).unwrap();

    let merged_tracked_blob = repo.put_blob(b"merged\n".to_vec()).unwrap();
    let merge_added_blob = repo.put_blob(b"from parent\n".to_vec()).unwrap();
    let merged_manifest = repo
        .put_manifest(vec![
            ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: merged_tracked_blob,
                mode: oak_core::FileMode::Regular,
            },
            ManifestEntry {
                path: "parent-added.txt".to_string(),
                blob_hash: merge_added_blob,
                mode: oak_core::FileMode::Regular,
            },
        ])
        .unwrap();

    std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
    std::fs::write(temp.path().join("parent-added.txt"), "from parent\n").unwrap();
    std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
    std::fs::write(
        temp.path().join(".oak/MERGE_STATE"),
        serde_json::to_string(&MergeState {
            merged_manifest_hash: merged_manifest.to_string(),
            conflict_paths: vec!["tracked.txt".to_string()],
        })
        .unwrap(),
    )
    .unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("abort should restore HEAD without deleting scratch files");
    let _ = output::end_capture();

    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "head\n"
    );
    assert!(
        !temp.path().join("parent-added.txt").exists(),
        "tracked merge addition should be removed"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_STATE").exists());
}

#[test]
fn merge_abort_with_corrupt_merge_state_reports_partial_restore() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();

    let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: oak_core::FileMode::Regular,
        }])
        .unwrap();
    let head = repo
        .put_commit(
            "feature".to_string(),
            None,
            None,
            head_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("feature", &head).unwrap();
    repo.set_head(&head).unwrap();

    std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
    std::fs::write(
        temp.path().join("parent-added.txt"),
        format!("{OURS_MARKER}\nours\n=======\ntheirs\n{THEIRS_MARKER}\n"),
    )
    .unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_STATE"), "{not json").unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("abort should clear corrupt merge state");
    let captured = output::end_capture();

    assert!(
        captured.contains("partially restored"),
        "expected partial restore message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "head\n"
    );
    assert!(
        temp.path().join("parent-added.txt").exists(),
        "without recorded merge state, merge-added paths must be preserved"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_STATE").exists());
}

#[test]
fn merge_abort_without_head_reports_worktree_left_unchanged() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("feature").unwrap();

    std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/MERGE_MSG"), "merge\n").unwrap();

    output::begin_capture();
    merge_abort(temp.path()).expect("headless abort should still clear merge state");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected honest unchanged-worktree message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!temp.path().join(".oak/MERGE_HEAD").exists());
    assert!(!temp.path().join(".oak/MERGE_MSG").exists());
}

#[cfg(unix)]
#[test]
fn find_conflict_markers_does_not_follow_symlinked_dirs() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(
        outside.path().join("conflicted.txt"),
        format!("{OURS_MARKER} ours\nours\n=======\ntheirs\n{THEIRS_MARKER} theirs\n"),
    )
    .unwrap();
    symlink(outside.path(), temp.path().join("linked-outside")).unwrap();

    let ignore = oak_core::IgnorePatterns::new(temp.path()).unwrap();
    let conflicted = find_conflict_markers(temp.path(), temp.path(), &ignore).unwrap();
    assert!(
        conflicted.is_empty(),
        "scanner must not follow symlinked dirs outside repo: {conflicted:?}"
    );
}

/// Seed `main` (holding README.md) and a current `feature` branch parented
/// on it (holding README.md + feature.txt). Returns the repo plus the two
/// heads and feature's manifest so callers can drive the branch-transition
/// helpers and assert against a known starting point.
fn seed_main_and_feature(db_dir: &Path) -> (oak_core::SqliteRepository, Hash, Hash, Manifest) {
    let repo = oak_core::SqliteRepository::open(&db_dir.join("oak.db")).unwrap();

    let (readme_entry, readme_blob) = manifest_entry(&repo, "README.md", "base\n");
    let main_manifest_hash = repo.put_manifest(vec![readme_entry.clone()]).unwrap();
    let main_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            main_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "README.md".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(readme_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &main_head).unwrap();

    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("feature").unwrap();

    let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest = Manifest::new(vec![readme_entry, feature_entry]);
    let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(main_head.clone()),
            None,
            feature_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "feature.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(feature_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();
    repo.set_head(&feature_head).unwrap();

    (repo, main_head, feature_head, feature_manifest)
}

#[cfg(unix)]
#[test]
fn postmerge_equal_tree_refresh_preserves_regular_files_and_rotates_branch() {
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let (repo, main_head, feature_head, manifest) = seed_main_and_feature(temp.path());
    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &manifest).unwrap();
    let before = fs::metadata(root.join("README.md")).unwrap();
    let merged = repo
        .put_commit(
            "main".into(),
            Some(main_head),
            Some(feature_head),
            manifest.hash.clone(),
            "tester".into(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.set_branch_head("main", &merged).unwrap();
    let fresh =
        switch_to_fresh_main_branch(&lock, &repo, &root, "feature", Some(merged.clone())).unwrap();
    let after = fs::metadata(root.join("README.md")).unwrap();
    assert_eq!(
        after.ino(),
        before.ino(),
        "equal-tree postmerge refresh must preserve the existing source file"
    );
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_eq!(fs::read(root.join("README.md")).unwrap(), b"base\n");
    assert_eq!(fs::read(root.join("feature.txt")).unwrap(), b"feature\n");
    assert_eq!(repo.get_current_branch_name().unwrap(), Some(fresh.clone()));
    assert_eq!(repo.get_branch_head(&fresh).unwrap(), Some(merged));
    assert!(repo.get_branch("feature").unwrap().is_none());
}

// The success path (and a successful already-closed recovery) hands the
// helper main's fresh head: the new branch seeds there and the worktree is
// reset to main, dropping feature-only files.
#[test]
fn switch_to_fresh_main_branch_seeds_at_main_and_resets_worktree() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let (repo, main_head, _feature_head, feature_manifest) = seed_main_and_feature(temp.path());

    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();
    assert!(root.join("feature.txt").exists());

    switch_to_fresh_main_branch(&lock, &repo, &root, "feature", Some(main_head.clone())).unwrap();

    let current = repo.get_current_branch_name().unwrap().unwrap();
    assert_ne!(current, "feature");
    assert_eq!(
        repo.get_branch(&current)
            .unwrap()
            .unwrap()
            .parent_branch
            .as_deref(),
        Some("main")
    );
    assert_eq!(
        repo.get_branch_head(&current).unwrap(),
        Some(main_head.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(main_head));
    assert!(
        repo.get_branch("feature").unwrap().is_none(),
        "retired branch should be removed locally"
    );
    // Worktree was reset to main: the feature-only file is gone.
    assert!(!root.join("feature.txt").exists());
    assert!(root.join("README.md").exists());
}

#[test]
fn switch_to_fresh_main_branch_can_suppress_human_output_for_json_merge() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let (repo, main_head, _feature_head, feature_manifest) = seed_main_and_feature(temp.path());

    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();

    output::begin_capture();
    let new_branch = switch_to_fresh_main_branch_with_output(
        &lock,
        &repo,
        &root,
        "feature",
        Some(main_head),
        false,
    )
    .unwrap();
    let captured = output::end_capture();

    assert_eq!(captured, "");
    assert_eq!(
        repo.get_current_branch_name().unwrap().as_deref(),
        Some(new_branch.as_str())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn recover_already_closed_branch_json_is_single_json_document() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let (repo, _main_head, _feature_head, feature_manifest) = seed_main_and_feature(temp.path());

    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();

    output::begin_capture();
    recover_already_closed_branch(&lock, &repo, &root, "feature", true)
        .await
        .unwrap();
    let captured = output::end_capture();

    let json: serde_json::Value =
        serde_json::from_str(&captured).expect("captured output should be JSON only");
    assert_eq!(json["schema_version"], crate::work_state::SCHEMA_VERSION);
    assert_eq!(json["branch"], "feature");
    assert_eq!(json["merged"], false);
    assert_eq!(json["recovered_already_closed"], true);
    assert!(json["new_branch"].as_str().is_some());
}

// The fallback path (already-closed recovery that can't prove the squash
// landed) passes `None`: the new branch seeds at the retired branch's own
// tip and the worktree is left untouched so nothing is discarded.
#[test]
fn switch_to_fresh_main_branch_fallback_seeds_at_branch_tip_without_reset() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let (repo, _main_head, feature_head, feature_manifest) = seed_main_and_feature(temp.path());

    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();
    assert!(root.join("feature.txt").exists());

    switch_to_fresh_main_branch(&lock, &repo, &root, "feature", None).unwrap();

    let current = repo.get_current_branch_name().unwrap().unwrap();
    assert_ne!(current, "feature");
    assert_eq!(
        repo.get_branch(&current)
            .unwrap()
            .unwrap()
            .parent_branch
            .as_deref(),
        Some("main")
    );
    // Seeded at feature's own tip, not main.
    assert_eq!(
        repo.get_branch_head(&current).unwrap(),
        Some(feature_head.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(feature_head));
    assert!(repo.get_branch("feature").unwrap().is_none());
    // Worktree untouched: feature work is preserved on the fresh branch.
    assert!(root.join("feature.txt").exists());
    assert!(root.join("README.md").exists());
}

#[test]
fn reconciles_current_branch_when_main_contains_remote_squash_merge() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "README.md".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(base_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &base_head).unwrap();

    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("feature").unwrap();

    let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest = Manifest::new(vec![base_entry, feature_entry]);
    let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(base_head.clone()),
            None,
            feature_manifest_hash.clone(),
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "feature.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(feature_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();
    repo.set_head(&feature_head).unwrap();

    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    crate::commands::reset::reset_to_manifest(&lock, &root, &repo, &feature_manifest).unwrap();

    let main_after_web_merge = repo
        .put_commit(
            "main".to_string(),
            Some(base_head),
            Some(feature_head),
            feature_manifest_hash,
            "<remote>".to_string(),
            Some("merged feature".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.set_branch_head("main", &main_after_web_merge).unwrap();

    assert_eq!(
        crate::commands::commit::unmerged_commit_count(&repo, "feature").unwrap(),
        1,
        "the old status path reports stale unmerged work"
    );

    let plan = plan_remote_merge_reconcile(&repo, RemoteMergeReconcileScope::CurrentBranch)
        .unwrap()
        .expect("current branch should reconcile after remote merge");
    let reconciled = apply_remote_merge_reconcile(&lock, &repo, &root, true, plan)
        .unwrap()
        .expect("planned reconciliation should rotate branches");

    assert_eq!(reconciled.closed_branch, "feature");
    assert!(reconciled.reset_worktree);
    assert!(
        repo.get_branch("feature").unwrap().is_none(),
        "remotely merged branch should be removed from local history"
    );

    let current = repo.get_current_branch_name().unwrap().unwrap();
    assert_eq!(current, reconciled.new_branch);
    assert_ne!(current, "feature");
    assert_eq!(
        repo.get_branch(&current)
            .unwrap()
            .unwrap()
            .parent_branch
            .as_deref(),
        Some("main")
    );
    assert_eq!(
        repo.get_branch_head(&current).unwrap(),
        Some(main_after_web_merge.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(main_after_web_merge));

    let (changes, _, branch_name) = crate::commands::commit::compute_changes(&repo, &root)
        .expect("status computation should still work");
    assert!(changes.is_empty());
    assert_eq!(branch_name.as_deref(), Some(current.as_str()));
}

#[test]
fn closed_current_branch_without_main_merge_proof_does_not_reconcile() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let main_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "README.md".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(base_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &main_head).unwrap();

    let mut feature = oak_core::Branch::new("feature".to_string(), None, Some("main".to_string()));
    feature.status = BranchStatus::Closed;
    repo.store_branch(&feature).unwrap();
    repo.set_current_branch("feature").unwrap();

    let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(main_head.clone()),
            None,
            feature_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "feature.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(feature_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();
    repo.set_head(&feature_head).unwrap();

    assert!(
        plan_remote_merge_reconcile(&repo, RemoteMergeReconcileScope::CurrentBranch)
            .unwrap()
            .is_none(),
        "closed branch alone is not enough proof of a web merge"
    );
    assert_eq!(
        repo.get_current_branch_name().unwrap().as_deref(),
        Some("feature")
    );
    assert_eq!(repo.get_head().unwrap(), Some(feature_head));
    assert_eq!(
        repo.get_branch("feature").unwrap().unwrap().status,
        BranchStatus::Closed
    );
}

#[test]
fn closed_current_branch_with_main_merge_proof_does_not_reconcile_again() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "README.md".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(base_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &base_head).unwrap();

    let mut feature = oak_core::Branch::new("feature".to_string(), None, Some("main".to_string()));
    feature.status = BranchStatus::Closed;
    repo.store_branch(&feature).unwrap();
    repo.set_current_branch("feature").unwrap();

    let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest = Manifest::new(vec![base_entry, feature_entry]);
    let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(base_head.clone()),
            None,
            feature_manifest_hash.clone(),
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "feature.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(feature_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();
    repo.set_head(&feature_head).unwrap();

    let main_after_web_merge = repo
        .put_commit(
            "main".to_string(),
            Some(base_head),
            Some(feature_head.clone()),
            feature_manifest_hash,
            "<remote>".to_string(),
            Some("merged feature".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.set_branch_head("main", &main_after_web_merge).unwrap();

    assert!(
        plan_remote_merge_reconcile(&repo, RemoteMergeReconcileScope::CurrentBranch)
            .unwrap()
            .is_none(),
        "switching back to a closed merged branch should not mint another branch"
    );
    assert_eq!(
        repo.get_current_branch_name().unwrap().as_deref(),
        Some("feature")
    );
    assert_eq!(repo.get_head().unwrap(), Some(feature_head));
    assert_eq!(
        repo.get_branch("feature").unwrap().unwrap().status,
        BranchStatus::Closed
    );
}

#[test]
fn closed_current_branch_with_main_merge_proof_reconciles_when_open_at_pull_start() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let (base_entry, base_blob) = manifest_entry(&repo, "README.md", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "README.md".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(base_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &base_head).unwrap();

    let mut feature = oak_core::Branch::new("feature".to_string(), None, Some("main".to_string()));
    feature.status = BranchStatus::Closed;
    repo.store_branch(&feature).unwrap();
    repo.set_current_branch("feature").unwrap();

    let (feature_entry, feature_blob) = manifest_entry(&repo, "feature.txt", "feature\n");
    let feature_manifest = Manifest::new(vec![base_entry, feature_entry]);
    let feature_manifest_hash = repo.put_manifest(feature_manifest.entries.clone()).unwrap();
    let feature_head = repo
        .put_commit(
            "feature".to_string(),
            Some(base_head.clone()),
            None,
            feature_manifest_hash.clone(),
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "feature.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(feature_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(oak_core::FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head("feature", &feature_head).unwrap();
    repo.set_head(&feature_head).unwrap();

    let main_after_web_merge = repo
        .put_commit(
            "main".to_string(),
            Some(base_head),
            Some(feature_head.clone()),
            feature_manifest_hash,
            "<remote>".to_string(),
            Some("merged feature".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.set_branch_head("main", &main_after_web_merge).unwrap();

    let plan = plan_remote_merge_reconcile(
        &repo,
        RemoteMergeReconcileScope::Pull {
            branch_open_at_start: Some("feature"),
        },
    )
    .unwrap()
    .expect("pull should reconcile a branch that was open before server marked it closed");
    let lock = crate::workdir_lock::WorkdirLock::acquire(temp.path()).unwrap();
    let reconciled = apply_remote_merge_reconcile(&lock, &repo, &root, true, plan)
        .unwrap()
        .expect("planned pull reconciliation should rotate branches");

    assert_eq!(reconciled.closed_branch, "feature");
    assert!(reconciled.reset_worktree);
    assert!(
        repo.get_branch("feature").unwrap().is_none(),
        "remotely merged branch should be removed from local history"
    );
    let current = repo.get_current_branch_name().unwrap().unwrap();
    assert_eq!(current, reconciled.new_branch);
    assert_eq!(
        repo.get_branch_head(&current).unwrap(),
        Some(main_after_web_merge.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(main_after_web_merge));
}

/// The old `create_conflict_content` wrapped the entire file in one set
/// of markers, so even a one-line divergence produced a ~50-line
/// conflict. With diffy's 3-way merge, identical surrounding lines come
/// through clean and only the diverging hunk is marked.
#[test]
fn conflict_content_marks_only_diverging_hunks() {
    let base = "alpha\nshared line\nomega\n";
    let ours = "alpha\nour change\nomega\n";
    let theirs = "alpha\ntheir change\nomega\n";

    let merged = create_conflict_content(base, ours, theirs, "feature", "main");
    assert!(merged.conflicted);
    let out = merged.content;

    // Surrounding unchanged lines stay outside the markers.
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.first().copied(), Some("alpha"));
    assert_eq!(lines.last().copied(), Some("omega"));

    // The marker labels are rewritten to the branch names.
    let feature_marker = format!("{OURS_MARKER} feature");
    let main_marker = format!("{THEIRS_MARKER} main");
    assert!(out.contains(&feature_marker), "actual: {out}");
    assert!(out.contains(&main_marker), "actual: {out}");

    // The unchanged lines are NOT inside the conflict block.
    let inside_conflict = out
        .split(&feature_marker)
        .nth(1)
        .and_then(|s| s.split(&main_marker).next())
        .unwrap_or("");
    assert!(
        !inside_conflict.contains("alpha"),
        "shared `alpha` leaked into conflict block: {inside_conflict}"
    );
    assert!(
        !inside_conflict.contains("omega"),
        "shared `omega` leaked into conflict block: {inside_conflict}"
    );
    assert!(inside_conflict.contains("our change"));
    assert!(inside_conflict.contains("their change"));
}

/// When both sides made the exact same change relative to base, diffy
/// returns a clean merge — no markers in the output.
#[test]
fn conflict_content_clean_when_both_sides_agree() {
    let base = "alpha\nbeta\ngamma\n";
    let same = "alpha\nbeta changed\ngamma\n";

    let merged = create_conflict_content(base, same, same, "feature", "main");
    assert!(!merged.conflicted);
    let out = merged.content;
    assert!(!out.contains(OURS_MARKER), "expected clean merge: {out}");
    assert!(!out.contains(THEIRS_MARKER), "expected clean merge: {out}");
    assert_eq!(out.trim_end(), "alpha\nbeta changed\ngamma");
}

/// The regression this guards: both sides edit the *same file* but at
/// distant, non-overlapping lines. diffy reconciles them into one clean
/// file with no markers, so `conflicted` is false and the merge/sync
/// call sites must NOT report a conflict. Before the
/// fix, those sites flagged any both-sides-edited file regardless of
/// overlap.
#[test]
fn conflict_content_clean_when_edits_dont_overlap() {
    let base = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
    let ours = "ALPHA-CHANGED\nbeta\ngamma\ndelta\nepsilon\n";
    let theirs = "alpha\nbeta\ngamma\ndelta\nEPSILON-CHANGED\n";

    let merged = create_conflict_content(base, ours, theirs, "feature", "main");
    let out = merged.content;

    assert!(
        !merged.conflicted && !content_has_conflict_markers(&out),
        "non-overlapping edits must merge clean, got:\n{out}"
    );
    // Both sides' changes survive in the merged result.
    assert!(out.contains("ALPHA-CHANGED"));
    assert!(out.contains("EPSILON-CHANGED"));
}

/// The `oak pull` regression (tailwind.css, 2026-10-07): a minified file
/// whose one long line lacks a trailing newline, edited differently on
/// both sides. diffy glued `=======` / `>>>>>>>` onto the unterminated
/// line, the column-0 marker scan found only `<<<<<<<`, and the shared
/// resolver returned the markered blob as a *clean* merge — which the
/// pull sync then auto-committed. It must be reported as a conflict, with
/// every marker (relabelled) on a line of its own.
#[test]
fn resolver_flags_single_long_line_conflict_without_trailing_newline() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let header = "/*! tailwindcss v4.1.0 | MIT License | https://tailwindcss.com */\n";
    let css = |tag: &str| format!("{header}.a{{x:0}}{}.z{{y:1}}", tag.repeat(40_000));
    let entry = |content: String| ManifestEntry {
        path: "assets/tailwind.css".to_string(),
        blob_hash: repo.put_blob(content.into_bytes()).unwrap(),
        mode: oak_core::FileMode::Regular,
    };
    let base = Manifest::new(vec![entry(css("b"))]);
    let conflicts = vec![MergeConflict {
        path: "assets/tailwind.css".to_string(),
        branch_entry: Some(entry(css("o"))),
        parent_entry: Some(entry(css("t"))),
    }];

    let resolution = resolve_conflicts_with_markers(
        &repo,
        &mut |path| Ok(base.get(path).cloned()),
        conflicts,
        "pin-button",
        "main",
    )
    .unwrap();

    assert_eq!(resolution.conflict_paths, vec!["assets/tailwind.css"]);
    assert!(resolution.binary_conflict_paths.is_empty());
    let blob = repo
        .get_blob(&resolution.entries[0].blob_hash)
        .unwrap()
        .unwrap();
    let merged = String::from_utf8(blob.content).unwrap();
    let marker_lines: Vec<&str> = merged
        .lines()
        .filter(|l| {
            [OURS_MARKER, "|||||||", "=======", THEIRS_MARKER]
                .iter()
                .any(|m| l.contains(m))
        })
        .collect();
    assert_eq!(
        marker_lines,
        vec![
            format!("{OURS_MARKER} pin-button").as_str(),
            "||||||| original",
            "=======",
            format!("{THEIRS_MARKER} main").as_str()
        ],
        "markers must be whole lines, not glued onto the CSS"
    );
    assert!(content_has_conflict_markers(&merged));
    assert!(content_has_conflict_marker_delimiter(&merged));
}

/// Conflict-ness comes from the 3-way merge, not from scanning the output:
/// a clean merge of a file that legitimately contains column-0 marker
/// lines (a conflict fixture, docs about conflicts) is not a conflict, and
/// its marker-looking lines are not relabelled.
#[test]
fn conflict_content_clean_merge_of_marker_fixture_is_not_a_conflict() {
    let fixture = format!("{OURS_MARKER} ours\nx\n=======\ny\n{THEIRS_MARKER} theirs\n");
    let base = format!("top\n{fixture}bottom\n");
    let ours = format!("TOP\n{fixture}bottom\n");
    let theirs = format!("top\n{fixture}BOTTOM\n");

    let out = create_conflict_content(&base, &ours, &theirs, "feature", "main");

    assert!(
        !out.conflicted,
        "non-overlapping edits are clean: {}",
        out.content
    );
    assert_eq!(out.content, format!("TOP\n{fixture}BOTTOM\n"));
}

/// A real unresolved conflict has both markers at column 0 — flag it.
#[test]
fn conflict_markers_detected_at_column_zero() {
    let content = format!(
        "alpha\n{OURS_MARKER} feature\nour change\n=======\ntheir change\n{THEIRS_MARKER} main\nomega\n"
    );
    assert!(content_has_conflict_markers(&content));
}

/// Markers that appear only inside string literals / mid-line — as they do
/// in oak's own source (doc comments, test fixtures, error messages) — are
/// NOT real conflicts and must not be flagged.
#[test]
fn conflict_markers_ignored_when_not_at_column_zero() {
    // Indented (mid-line) markers, e.g. inside a string literal in code.
    let indented = format!("    let s = \"{OURS_MARKER} x\";\n    // {THEIRS_MARKER} y\n");
    assert!(!content_has_conflict_markers(&indented));

    // Both markers present but embedded inside a single source line.
    let embedded =
        format!("remove every {OURS_MARKER} / ======= / {THEIRS_MARKER} line before saving\n");
    assert!(!content_has_conflict_markers(&embedded));
}

/// Only one marker at column 0 (without its pair) is not a conflict.
#[test]
fn conflict_markers_require_both_sides() {
    let only_ours = format!("{OURS_MARKER} feature\nour change\n");
    assert!(!content_has_conflict_markers(&only_ours));
}

/// Continue-time checks reject any column-zero delimiter, including
/// malformed one-sided marker fragments.
#[test]
fn conflict_marker_delimiters_detect_stray_column_zero_markers() {
    assert!(content_has_conflict_marker_delimiter(&format!(
        "{OURS_MARKER} feature\nresolved\n"
    )));
    assert!(content_has_conflict_marker_delimiter("resolved\n=======\n"));
    assert!(content_has_conflict_marker_delimiter(&format!(
        "resolved\n{THEIRS_MARKER} main\n"
    )));
    assert!(!content_has_conflict_marker_delimiter(&format!(
        "    {OURS_MARKER} in a string\n    =======\n    {THEIRS_MARKER} in a string\n"
    )));
}

/// A diff3 base section left behind by a bad resolution (the old
/// `oak conflict take --ours` kept `||||||| original` and the base lines)
/// carries no `<<<<<<<` / `=======` / `>>>>>>>`, so the continue gate
/// must recognise the base marker on its own.
#[test]
fn conflict_marker_delimiters_detect_leftover_diff3_base_section() {
    assert!(content_has_conflict_marker_delimiter(&format!(
        "ours\n{BASE_MARKER} original\nbase\n"
    )));
    assert!(content_has_conflict_marker_delimiter(&format!(
        "ours\r\n{BASE_MARKER} original\r\nbase\r\n"
    )));
    assert!(content_has_conflict_marker_delimiter(&format!(
        "ours\n{BASE_MARKER}\n"
    )));
    assert!(!content_has_conflict_marker_delimiter(&format!(
        "    {BASE_MARKER} in a string\n"
    )));
    assert!(!content_has_conflict_marker_delimiter(
        "| a | b |\n|---|---|\n"
    ));
}

/// `prune_merged_branches` removes exactly the branches whose tips main's
/// history records as squash-merged (plus headless closed rows), and
/// keeps everything else: the current branch, branches with unmerged
/// work, and fresh branches seeded at main's head.
#[test]
fn prune_removes_merged_branches_only() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = oak_core::SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let (base_entry, _) = manifest_entry(&repo, "README.md", "base\n");
    let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
    let base_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            base_manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &base_head).unwrap();

    let new_branch = |name: &str| {
        repo.store_branch(&oak_core::Branch::new(
            name.to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
    };
    let commit_on = |name: &str, file: &str, parent: &Hash| {
        let (entry, _) = manifest_entry(&repo, file, file);
        let manifest_hash = repo.put_manifest(vec![base_entry.clone(), entry]).unwrap();
        repo.put_commit(
            name.to_string(),
            Some(parent.clone()),
            None,
            manifest_hash,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap()
    };

    // Merged on main (web UI / another client): tip recorded as the
    // squash commit's merge_parent_hash.
    new_branch("merged");
    let merged_tip = commit_on("merged", "merged.txt", &base_head);
    repo.set_branch_head("merged", &merged_tip).unwrap();
    let squash = repo
        .put_commit(
            "main".to_string(),
            Some(base_head.clone()),
            Some(merged_tip.clone()),
            repo.get_commit(&merged_tip).unwrap().unwrap().manifest_hash,
            "<remote>".to_string(),
            Some("merged".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.set_branch_head("main", &squash).unwrap();

    // Merged, but with a local commit past the merged tip — must be kept.
    new_branch("merged-plus-work");
    repo.set_branch_head("merged-plus-work", &merged_tip)
        .unwrap();
    let extra = commit_on("merged-plus-work", "extra.txt", &merged_tip);
    repo.set_branch_head("merged-plus-work", &extra).unwrap();

    // Fresh branch seeded at main's new head: head is a main commit, not
    // a merged tip — must be kept.
    new_branch("fresh");
    repo.set_branch_head("fresh", &squash).unwrap();

    // Closed tombstone without a head: nothing to lose — pruned.
    let mut headless =
        oak_core::Branch::new("headless".to_string(), None, Some("main".to_string()));
    headless.status = BranchStatus::Closed;
    repo.store_branch(&headless).unwrap();

    // Current branch is never pruned, even at the merged tip.
    new_branch("current");
    repo.set_branch_head("current", &merged_tip).unwrap();
    repo.set_current_branch("current").unwrap();

    let mut pruned = prune_merged_branches(&repo).unwrap();
    pruned.sort();
    assert_eq!(pruned, vec!["headless".to_string(), "merged".to_string()]);

    assert!(repo.get_branch("merged").unwrap().is_none());
    assert!(repo.get_branch("headless").unwrap().is_none());
    assert!(repo.get_branch("merged-plus-work").unwrap().is_some());
    assert!(repo.get_branch("fresh").unwrap().is_some());
    assert!(repo.get_branch("current").unwrap().is_some());
    assert!(repo.get_branch("main").unwrap().is_some());
    assert!(
        repo.get_branch_head("merged").unwrap().is_none(),
        "pruned branch's head pointer should be deleted too"
    );
}

// ---- merge-base certification on partial graphs -------------------------
//
// Invariant: a merge base computed on a partial local graph equals the
// complete-graph result, or is reported unavailable. Never a different
// (stale) base.

use super::merge_base_fixtures as fx;

fn identity(repo: &dyn Repository, a: &Hash, b: &Hash) -> MergeBaseIdentity {
    resolve_merge_base_identity_from_heads(repo, "a", Some(a), None, "main", Some(b)).unwrap()
}

fn identity_label(identity: &MergeBaseIdentity) -> String {
    match identity {
        MergeBaseIdentity::Commit(hash) => format!("commit {}", hash.short()),
        MergeBaseIdentity::DeclaredRoot => "declared-root".into(),
        MergeBaseIdentity::Unavailable(reason) => format!("unavailable {reason:?}"),
    }
}

#[test]
fn merge_base_squash_revert_full_graph_is_x() {
    let s = fx::squash_revert();
    let (_dir, full) = s.graph.materialize(|_| true);
    match identity(&full, &s.a1, &s.h) {
        MergeBaseIdentity::Commit(base) => assert_eq!(base, s.x, "full graph must resolve X"),
        other => panic!("full graph must resolve X, got {}", identity_label(&other)),
    }
}

/// Confirmed Blocker: with main's first-parent history above X missing,
/// C is reachable at depth 2 through H's merge parent Z1 while X is only
/// reachable through a missing edge at depth 3. The old depth filter
/// dismissed that gap and certified C, re-applying X's reverted change.
#[test]
fn merge_base_partial_graph_never_certifies_stale_base_behind_target_gap() {
    let s = fx::squash_revert();
    // Each partial shape drops a different slice of main's history.
    let shapes: Vec<(&str, Vec<Hash>)> = vec![
        ("M7 missing", vec![s.m[6].clone()]),
        (
            "R and M1..M7 missing",
            std::iter::once(s.r.clone())
                .chain(s.m[..7].iter().cloned())
                .collect(),
        ),
        ("M1 missing", vec![s.m[0].clone()]),
        ("M9 missing", vec![s.m[8].clone()]),
    ];
    for (label, dropped) in shapes {
        let (_dir, partial) = s.graph.materialize(|c| !dropped.contains(&c.hash));
        match identity(&partial, &s.a1, &s.h) {
            MergeBaseIdentity::Commit(base) => {
                assert_ne!(base, s.c, "{label}: certified stale base C");
                assert_eq!(base, s.x, "{label}: certified a non-merge-base");
            }
            MergeBaseIdentity::Unavailable(MergeBaseUnavailable::IncompleteAncestry {
                missing,
                ..
            }) => assert!(
                dropped.iter().any(|d| missing.contains(d)),
                "{label}: unavailable must name the gap that hides X, got {missing:?}"
            ),
            other => panic!("{label}: unexpected {}", identity_label(&other)),
        }
    }
}

/// Replays the review preparation loop (fetch exactly the reported gaps,
/// retry) from an empty local graph: it must converge on X, never C.
#[test]
fn merge_base_hydration_loop_converges_on_true_base() {
    let s = fx::squash_revert();
    let (_dir, partial) = s.graph.materialize(|c| c.hash == s.a1 || c.hash == s.h);
    let mut rounds = 0;
    let base = loop {
        rounds += 1;
        assert!(rounds < 32, "hydration did not converge");
        match identity(&partial, &s.a1, &s.h) {
            MergeBaseIdentity::Unavailable(MergeBaseUnavailable::IncompleteAncestry {
                missing,
                ..
            }) => {
                for hash in &missing {
                    partial
                        .store_commit(s.graph.get(hash).expect("reported gap exists"))
                        .unwrap();
                }
            }
            MergeBaseIdentity::Commit(base) => break base,
            other => panic!("unexpected {}", identity_label(&other)),
        }
    };
    assert_eq!(
        base,
        s.x,
        "hydration certified {} (C = {})",
        base.short(),
        s.c.short()
    );
}

/// Shallow boundaries below the base stay certifiable (no over-blocking):
/// only R is missing, and R is below C/X on both sides.
#[test]
fn merge_base_shallow_boundary_below_base_is_certified() {
    let s = fx::squash_revert();
    let (_dir, partial) = s.graph.materialize(|c| c.hash != s.r);
    match identity(&partial, &s.a1, &s.h) {
        MergeBaseIdentity::Commit(base) => assert_eq!(base, s.x),
        other => panic!(
            "shallow boundary must not block: {}",
            identity_label(&other)
        ),
    }
    // A branch whose only gap is its fork point's own parent (the fresh
    // shallow worker shape) is certified too.
    let (_dir2, shallow) = s
        .graph
        .materialize(|c| c.hash != s.r && c.hash != s.c && c.hash != s.z1);
    match resolve_merge_base_identity_from_heads(
        &shallow,
        "a",
        Some(&s.a1),
        None,
        "main",
        Some(&s.m[8]),
    )
    .unwrap()
    {
        MergeBaseIdentity::Commit(base) => assert_eq!(base, s.x),
        other => panic!(
            "fresh shallow shape must certify: {}",
            identity_label(&other)
        ),
    }
}
