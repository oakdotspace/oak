use std::fs;

use super::conflicts::SyncState;
use super::parent_fetch::{reconcile_synthetic_main, RAW_FETCH_MAX_FILES};
use super::reparent::ReparentPlan;
use super::*;
use oak_core::{
    Commit, FileChange, FileMode, ManifestEntry, MetadataKey, Repository, SqliteRepository,
};
use tempfile::TempDir;
use wiremock::matchers::{method, path as urlpath};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn open_linked_repo(temp: &TempDir, remote: &str) -> SqliteRepository {
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
    repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
    repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
    repo
}

fn open_linked_worktree_repo(temp: &TempDir, remote: &str) -> SqliteRepository {
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let repo = SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
    repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
    repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
    repo
}

/// Real content-addressed tree fixture: root hash + wire-shaped trees.
fn tree_fixture(
    repo: &SqliteRepository,
    entries: Vec<ManifestEntry>,
) -> (Hash, Vec<serde_json::Value>) {
    let built = oak_core::build_tree(&entries).unwrap();
    let root = repo.put_manifest(entries).unwrap();
    assert_eq!(root, built.root_hash);
    let wire = built
        .trees
        .iter()
        .map(|t| serde_json::to_value(oak_core::protocol::tree_to_wire(t)).unwrap())
        .collect();
    (root, wire)
}

/// The hydration check reads a head's snapshot once: a verified head is
/// trusted afterwards (blobs are never deleted), any other head is still
/// checked in full, and a missing blob fails that check.
#[test]
fn parent_hydration_is_verified_once_per_head() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_repo(&temp, "http://127.0.0.1:9");
    let a = repo.put_blob(b"a\n".to_vec()).unwrap();
    let entry = |path: &str, hash: &Hash| ManifestEntry {
        path: path.to_string(),
        blob_hash: hash.clone(),
        mode: FileMode::Regular,
    };
    let root = repo.put_manifest(vec![entry("a.txt", &a)]).unwrap();
    let head = main_commit_with_manifest(root, None, "one");
    repo.store_commit(&head).unwrap();

    assert!(parent_snapshot_is_hydrated(&repo, &head.hash).unwrap());
    assert_eq!(
        repo.get_metadata(MetadataKey::MainHydratedHead).unwrap(),
        Some(head.hash.to_string())
    );

    let absent = oak_core::hash_bytes(b"absent\n");
    let other_root = repo
        .put_manifest(vec![entry("a.txt", &a), entry("b.txt", &absent)])
        .unwrap();
    let other = main_commit_with_manifest(other_root, Some(head.hash.clone()), "two");
    repo.store_commit(&other).unwrap();
    assert!(!parent_snapshot_is_hydrated(&repo, &other.hash).unwrap());
    assert_eq!(
        repo.get_metadata(MetadataKey::MainHydratedHead).unwrap(),
        Some(head.hash.to_string()),
        "a failed check records nothing"
    );
    assert!(parent_snapshot_is_hydrated(&repo, &head.hash).unwrap());
}

/// A moved head checks only the files that changed since the last
/// verified head, reading the new trees from the server's response.
#[test]
fn moved_parent_head_checks_only_files_changed_since_hydrated_head() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_repo(&temp, "http://127.0.0.1:9");
    let entry = |path: &str, content: &str| ManifestEntry {
        path: path.to_string(),
        blob_hash: oak_core::hash_bytes(content.as_bytes()),
        mode: FileMode::Regular,
    };
    let mut entries = Vec::new();
    for d in 0..4 {
        for f in 0..4 {
            entries.push(entry(&format!("d{d}/f{f}.txt"), &format!("{d}{f}")));
        }
    }
    let old_root = repo.put_manifest(entries.clone()).unwrap();
    let old = main_commit_with_manifest(old_root, None, "old");
    repo.store_commit(&old).unwrap();

    entries[5] = entry("d1/f1.txt", "changed");
    entries.push(entry("d4/new.txt", "new"));
    let built = oak_core::build_tree(&entries).unwrap();
    assert!(trees_complete(
        &built.root_hash,
        &built.trees,
        &Default::default()
    ));
    assert!(!trees_complete(
        &built.root_hash,
        &built.trees[1..],
        &Default::default()
    ));

    assert!(
        changed_since_hydrated_head(&repo, &built.root_hash, &built.trees)
            .unwrap()
            .is_none(),
        "no verified head yet: every file is checked"
    );
    record_hydrated_head(&repo, &old.hash);
    let changed = changed_since_hydrated_head(&repo, &built.root_hash, &built.trees)
        .unwrap()
        .unwrap();
    let mut paths: Vec<&str> = changed.iter().map(|e| e.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["d1/f1.txt", "d4/new.txt"]);
}

fn main_commit_with_manifest(
    manifest_hash: Hash,
    parent_hash: Option<Hash>,
    message: &str,
) -> Commit {
    Commit::with_timestamp(
        "main".to_string(),
        parent_hash,
        None,
        manifest_hash,
        "<remote>".to_string(),
        Some(message.to_string()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
    )
    .unwrap()
}

fn commit_info_json(commit: &Commit) -> serde_json::Value {
    serde_json::json!({
        "hash": commit.hash.to_string(),
        "branch_name": commit.branch_name.clone(),
        "parent_hash": commit.parent_hash.as_ref().map(|h| h.to_string()),
        "merge_parent_hash": commit.merge_parent_hash.as_ref().map(|h| h.to_string()),
        "manifest_hash": commit.manifest_hash.to_string(),
        "author": commit.author.clone(),
        "message": commit.message.clone(),
        "timestamp": commit.timestamp.to_rfc3339(),
        "files": []
    })
}

async fn mount_main_head(
    server: &MockServer,
    head_commit: &Commit,
    wire_trees: Vec<serde_json::Value>,
) {
    mount_main_head_with_commits(server, head_commit, vec![head_commit], wire_trees).await;
}

async fn mount_main_head_with_commits(
    server: &MockServer,
    head_commit: &Commit,
    commits: Vec<&Commit>,
    wire_trees: Vec<serde_json::Value>,
) {
    let commit_entries: Vec<serde_json::Value> =
        commits.into_iter().map(commit_info_json).collect();
    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head_commit.hash.to_string()
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": commit_entries,
            "trees": wire_trees
        })))
        .mount(server)
        .await;
}

fn seed_empty_topic_at_old_main(repo: &SqliteRepository, worktree: &std::path::Path) -> Hash {
    let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
    let old_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: old_blob.clone(),
            mode: FileMode::Regular,
        }])
        .unwrap();
    let old_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            old_manifest,
            "tester".to_string(),
            Some("old main".to_string()),
            chrono::Utc::now(),
            vec![FileChange {
                path: "tracked.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(old_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &old_head).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_branch_head("topic", &old_head).unwrap();
    repo.set_head(&old_head).unwrap();
    std::fs::write(worktree.join("tracked.txt"), "old\n").unwrap();
    old_head
}

#[tokio::test]
async fn sync_without_a_parent_branch_fails() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://127.0.0.1:9");
    // New branches are always parented onto `main`, so store a parentless
    // one directly.
    repo.store_branch(&oak_core::Branch::new("orphan".to_string(), None, None))
        .unwrap();
    repo.set_current_branch("orphan").unwrap();
    drop(repo);

    let error = sync_from_parent(temp.path(), None, None)
        .await
        .err()
        .expect("a branch with no parent has nothing to sync from");
    assert!(
        matches!(&error, OakError::BranchNotFound(message) if message.contains("no parent to sync from")),
        "{error}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sync_reseeds_clean_empty_branch_to_latest_parent_without_conflict() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let old_head = seed_empty_topic_at_old_main(&repo, temp.path());

    let new_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
    let (new_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: new_blob,
            mode: FileMode::Regular,
        }],
    );
    let parent_commit = main_commit_with_manifest(new_manifest, Some(old_head.clone()), "new main");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    sync_from_parent(temp.path(), Some("topic"), Some(&server.uri()))
        .await
        .expect("empty branch should reseed to latest parent");
    let captured = output::end_capture();

    assert!(
        captured.contains("Updated empty branch 'topic' to parent 'main'"),
        "expected reseed message, got {captured:?}"
    );
    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(parent_commit.hash.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(parent_commit.hash.clone()));
    assert_eq!(repo.count_commits_for_branch("topic").unwrap(), 0);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "new\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
    assert_ne!(repo.get_branch_head("topic").unwrap(), Some(old_head));
}

#[tokio::test(flavor = "current_thread")]
async fn sync_empty_branch_with_untracked_file_fails_without_deleting_it() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let old_head = seed_empty_topic_at_old_main(&repo, temp.path());
    std::fs::write(temp.path().join("untracked.txt"), "keep me\n").unwrap();

    let new_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
    let (new_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: new_blob,
            mode: FileMode::Regular,
        }],
    );
    let parent_commit = main_commit_with_manifest(new_manifest, Some(old_head.clone()), "new main");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    let err = match sync_from_parent(temp.path(), Some("topic"), Some(&server.uri())).await {
        Ok(_) => panic!("untracked file must block empty branch reseed"),
        Err(err) => err,
    };
    let _ = output::end_capture();

    assert!(
        matches!(err, OakError::DirtyWorkingTree(ref msg) if msg.contains("has no commits")),
        "expected dirty empty-branch error, got {err:?}"
    );
    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(old_head.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(old_head));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("untracked.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn sync_empty_branch_reseed_preserves_ignored_untracked_files() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let old_head = seed_empty_topic_at_old_main(&repo, temp.path());
    std::fs::write(temp.path().join(".DS_Store"), "ignore me\n").unwrap();

    let (parent_manifest, wire_trees) = tree_fixture(&repo, Vec::new());
    let parent_commit =
        main_commit_with_manifest(parent_manifest, Some(old_head.clone()), "empty parent");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    sync_from_parent(temp.path(), Some("topic"), Some(&server.uri()))
        .await
        .expect("ignored untracked files must not block or be deleted by reseed");
    let _ = output::end_capture();

    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(parent_commit.hash.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(parent_commit.hash));
    assert!(
        !temp.path().join("tracked.txt").exists(),
        "tracked file removed by parent should be deleted"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".DS_Store")).unwrap(),
        "ignore me\n",
        "ignored untracked file should be structurally preserved"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sync_reseeds_headless_empty_branch_to_latest_parent() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();

    let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
    let (parent_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: parent_blob,
            mode: FileMode::Regular,
        }],
    );
    let parent_commit = main_commit_with_manifest(parent_manifest, None, "parent");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    sync_from_parent(temp.path(), Some("topic"), Some(&server.uri()))
        .await
        .expect("headless empty branch should seed from parent");
    let _ = output::end_capture();

    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(parent_commit.hash.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(parent_commit.hash));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "parent\n"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sync_zero_count_branch_does_not_reseed_from_an_unrelated_main_commit() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());

    // `topic` sits on a `main` commit that the server's main history doesn't
    // contain. Branch membership follows first-parent lineage up to the first
    // `main` commit, so `topic` has no commits of its own, and the empty-branch
    // reseed must refuse rather than move it. (A head committed under any
    // other name would count as the branch's own work and take the merge path.)
    let foreign_blob = repo.put_blob(b"foreign\n".to_vec()).unwrap();
    let foreign_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: foreign_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let foreign_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            foreign_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_branch_head("topic", &foreign_head).unwrap();
    repo.set_head(&foreign_head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "foreign\n").unwrap();

    let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
    let (parent_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: parent_blob,
            mode: FileMode::Regular,
        }],
    );
    let parent_commit = main_commit_with_manifest(parent_manifest, None, "parent");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    let err = match sync_from_parent(temp.path(), Some("topic"), Some(&server.uri())).await {
        Ok(_) => panic!("foreign branch work must not be silently reseeded away"),
        Err(err) => err,
    };
    let _ = output::end_capture();

    assert!(
        matches!(err, OakError::IncompleteAncestry { .. }),
        "expected fail-closed ancestry error, got {err:?}"
    );
    assert_eq!(repo.get_branch_head("topic").unwrap(), Some(foreign_head));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "foreign\n"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sync_zero_count_branch_with_missing_head_fails_without_reseed() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());

    let missing_head = Hash("56".repeat(32));
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_foreign_keys(false).unwrap();
    repo.set_branch_head("topic", &missing_head).unwrap();
    repo.set_foreign_keys(true).unwrap();
    repo.set_head(&missing_head).unwrap();

    let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
    let (parent_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: parent_blob,
            mode: FileMode::Regular,
        }],
    );
    let parent_commit = main_commit_with_manifest(parent_manifest, None, "parent");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    let err = match sync_from_parent(temp.path(), Some("topic"), Some(&server.uri())).await {
        Ok(_) => panic!("missing branch head row must fail closed"),
        Err(err) => err,
    };
    let _ = output::end_capture();

    assert!(
        matches!(
            err,
            OakError::IncompleteAncestry {
                ref left,
                ref right,
                ref missing
            } if left == "topic" && right == "main" && missing.contains(missing_head.short())
        ),
        "expected typed missing-head ancestry error, got {err:?}"
    );
    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(missing_head.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(missing_head));
    assert!(!temp.path().join("tracked.txt").exists());
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn sync_real_branch_work_fails_closed_on_incomplete_parent_ancestry() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let old_head = seed_empty_topic_at_old_main(&repo, temp.path());

    let work_blob = repo.put_blob(b"work\n".to_vec()).unwrap();
    let work_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: work_blob.clone(),
            mode: FileMode::Regular,
        }])
        .unwrap();
    let topic_head = repo
        .put_commit(
            "topic".to_string(),
            Some(old_head),
            None,
            work_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "tracked.txt".to_string(),
                change_type: oak_core::ChangeType::Modified,
                old_blob_hash: None,
                new_blob_hash: Some(work_blob.clone()),
                old_path: None,
                old_mode: Some(FileMode::Regular),
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
    repo.set_branch_head("topic", &topic_head).unwrap();
    repo.set_head(&topic_head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

    let parent_blob = repo.put_blob(b"parent\n".to_vec()).unwrap();
    let (parent_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: parent_blob,
            mode: FileMode::Regular,
        }],
    );
    let missing_parent = Hash("34".repeat(32));
    let parent_commit =
        main_commit_with_manifest(parent_manifest, Some(missing_parent), "parent moved");
    mount_main_head(&server, &parent_commit, wire_trees).await;

    output::begin_capture();
    let err = match sync_from_parent(temp.path(), Some("topic"), Some(&server.uri())).await {
        Ok(_) => panic!("real branch work must fail closed when parent ancestry is incomplete"),
        Err(err) => err,
    };
    let _ = output::end_capture();

    assert!(
        matches!(err, OakError::IncompleteAncestry { .. }),
        "expected incomplete ancestry error, got {err:?}"
    );
    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(topic_head.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(topic_head));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "work\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn sync_real_branch_work_fails_closed_when_parent_manifest_is_missing() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://unused.example");

    let missing_parent_manifest = Hash("78".repeat(32));
    let parent_commit = Commit::with_timestamp(
        "parent".to_string(),
        None,
        None,
        missing_parent_manifest.clone(),
        "tester".to_string(),
        None,
        Vec::new(),
        chrono::Utc::now(),
    )
    .unwrap();
    let parent_head = parent_commit.hash.clone();
    repo.store_commit(&parent_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("parent".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("parent", &parent_head).unwrap();

    let work_blob = repo.put_blob(b"work\n".to_vec()).unwrap();
    let work_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: work_blob.clone(),
            mode: FileMode::Regular,
        }])
        .unwrap();
    let topic_head = repo
        .put_commit(
            "topic".to_string(),
            None,
            None,
            work_manifest,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "tracked.txt".to_string(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(work_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".to_string(),
        None,
        Some("parent".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_branch_head("topic", &topic_head).unwrap();
    repo.set_head(&topic_head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

    output::begin_capture();
    let err = match sync_from(
        temp.path(),
        Some("topic"),
        SyncParent::LocalBranch("parent"),
    )
    .await
    {
        Ok(_) => panic!("missing parent manifest must fail closed"),
        Err(err) => err,
    };
    let _ = output::end_capture();

    assert!(
        matches!(
            err,
            OakError::IncompleteManifestData {
                ref left,
                ref right,
                ref missing
            } if left == "topic" && right == "parent" && missing.contains(missing_parent_manifest.short())
        ),
        "expected typed missing-manifest error, got {err:?}"
    );
    assert_eq!(repo.get_branch_head("topic").unwrap(), Some(topic_head));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "work\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
}

#[test]
fn sync_continue_fails_closed_when_recorded_merge_manifest_is_missing() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://unused.example");

    let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
    let manifest_hash = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let topic_head = repo
        .put_commit(
            "topic".to_string(),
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
        "topic".to_string(),
        None,
        Some("parent".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_branch_head("topic", &topic_head).unwrap();
    repo.set_head(&topic_head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();

    let missing_merged_manifest = Hash("91".repeat(32));
    std::fs::write(
        temp.path().join(".oak/SYNC_HEAD"),
        format!("parent\ntopic\n{}\n", topic_head),
    )
    .unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
    std::fs::write(
        temp.path().join(".oak/SYNC_STATE"),
        serde_json::to_string(&SyncState {
            merged_manifest_hash: missing_merged_manifest.to_string(),
            conflict_paths: Vec::new(),
            branch_head: None,
            unmarked: Some(Default::default()),
            decided: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();

    output::begin_capture();
    let err = sync_continue(temp.path()).expect_err("missing recorded manifest must abort");
    let _ = output::end_capture();

    assert!(
        matches!(
            err,
            OakError::IncompleteManifestData {
                ref left,
                ref right,
                ref missing
            } if left == "topic" && right == "parent" && missing.contains(missing_merged_manifest.short())
        ),
        "expected typed missing-manifest error, got {err:?}"
    );
    assert_eq!(repo.get_branch_head("topic").unwrap(), Some(topic_head));
    assert!(temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(temp.path().join(".oak/SYNC_STATE").exists());
}

#[test]
fn sync_continue_fails_closed_when_sync_state_is_corrupt() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://unused.example");

    let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
    let manifest_hash = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let topic_head = repo
        .put_commit(
            "topic".to_string(),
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
        "topic".to_string(),
        None,
        Some("parent".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_branch_head("topic", &topic_head).unwrap();
    repo.set_head(&topic_head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "work\n").unwrap();
    std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();

    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "parent\ntopic\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_STATE"), "{not json").unwrap();

    output::begin_capture();
    let err = sync_continue(temp.path()).expect_err("corrupt sync state must fail closed");
    let _ = output::end_capture();

    assert!(
        matches!(err, OakError::MergeFailed(ref msg) if msg.contains("invalid sync state")),
        "expected invalid sync state error, got {err:?}"
    );
    assert_eq!(repo.get_branch_head("topic").unwrap(), Some(topic_head));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
        "keep me\n"
    );
    assert!(temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(temp.path().join(".oak/SYNC_STATE").exists());
}

#[test]
fn sync_abort_preserves_untracked_files_and_removes_recorded_merge_additions() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://unused.example");

    let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let topic_head = repo
        .put_commit(
            "topic".to_string(),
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
        "topic".to_string(),
        None,
        Some("parent".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_branch_head("topic", &topic_head).unwrap();
    repo.set_head(&topic_head).unwrap();

    let merged_blob = repo.put_blob(b"merged\n".to_vec()).unwrap();
    let parent_added_blob = repo.put_blob(b"from parent\n".to_vec()).unwrap();
    let merged_manifest = repo
        .put_manifest(vec![
            ManifestEntry {
                path: "tracked.txt".to_string(),
                blob_hash: merged_blob,
                mode: FileMode::Regular,
            },
            ManifestEntry {
                path: "parent-added.txt".to_string(),
                blob_hash: parent_added_blob,
                mode: FileMode::Regular,
            },
        ])
        .unwrap();

    std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
    std::fs::write(temp.path().join("parent-added.txt"), "from parent\n").unwrap();
    std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "parent\ntopic\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
    std::fs::write(
        temp.path().join(".oak/SYNC_STATE"),
        serde_json::to_string(&SyncState {
            merged_manifest_hash: merged_manifest.to_string(),
            conflict_paths: vec!["tracked.txt".to_string()],
            branch_head: None,
            unmarked: Some(Default::default()),
            decided: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();

    output::begin_capture();
    sync_abort(temp.path()).expect("sync abort should restore without deleting scratch files");
    let _ = output::end_capture();

    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "head\n"
    );
    assert!(
        !temp.path().join("parent-added.txt").exists(),
        "tracked sync addition should be removed"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
}

#[test]
fn sync_abort_keeps_state_when_head_manifest_is_missing() {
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
    repo.set_current_branch("feature").unwrap();
    repo.set_head(&head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
    std::fs::write(
        temp.path().join(".oak/SYNC_STATE"),
        serde_json::to_string(&SyncState {
            merged_manifest_hash: Hash("56".repeat(32)).to_string(),
            conflict_paths: Vec::new(),
            branch_head: None,
            unmarked: Some(Default::default()),
            decided: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();

    // Running it again, once the commit can be downloaded, can still go back;
    // without the record, the merge would be left as ordinary edits.
    let error = sync_abort(temp.path()).unwrap_err();
    assert!(matches!(&error, OakError::PullPaused { next_commands, .. }
        if next_commands == &["oak pull --abort"]));
    assert!(error.to_string().contains("changed nothing"), "{error}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(temp.path().join(".oak/SYNC_MSG").exists());
    assert!(temp.path().join(".oak/SYNC_STATE").exists());
}

#[test]
fn sync_abort_keeps_state_when_head_commit_row_is_missing() {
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
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();

    // Running it again, once the commit can be downloaded, can still go back;
    // without the record, the merge would be left as ordinary edits.
    let error = sync_abort(temp.path()).unwrap_err();
    assert!(matches!(&error, OakError::PullPaused { next_commands, .. }
        if next_commands == &["oak pull --abort"]));
    assert!(error.to_string().contains("changed nothing"), "{error}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(temp.path().join(".oak/SYNC_MSG").exists());
}

#[test]
fn sync_abort_keeps_state_when_head_blob_is_missing() {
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
    repo.set_current_branch("feature").unwrap();
    repo.set_head(&head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();

    // Running it again, once the commit can be downloaded, can still go back;
    // without the record, the merge would be left as ordinary edits.
    let error = sync_abort(temp.path()).unwrap_err();
    assert!(matches!(&error, OakError::PullPaused { next_commands, .. }
        if next_commands == &["oak pull --abort"]));
    assert!(error.to_string().contains("changed nothing"), "{error}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(temp.path().join(".oak/SYNC_MSG").exists());
}

#[test]
fn sync_abort_clears_truncated_sync_head() {
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
    let _repo = oak_core::SqliteRepository::open(&temp.path().join(".oak/oak.db")).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "conflict markers stay\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "main\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();

    output::begin_capture();
    sync_abort(temp.path()).expect("abort should clear corrupt sync state");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected honest unchanged-worktree message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "conflict markers stay\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_MSG").exists());
}

#[test]
fn sync_abort_with_corrupt_sync_state_reports_partial_restore() {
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
    repo.set_current_branch("feature").unwrap();
    repo.set_head(&head).unwrap();

    std::fs::write(temp.path().join("tracked.txt"), "conflicted\n").unwrap();
    std::fs::write(
        temp.path().join("parent-added.txt"),
        format!(
            "{}\nours\n=======\ntheirs\n{}\n",
            crate::commands::merge::OURS_MARKER,
            crate::commands::merge::THEIRS_MARKER
        ),
    )
    .unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "main\nfeature\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_STATE"), "{not json").unwrap();

    output::begin_capture();
    sync_abort(temp.path()).expect("abort should clear corrupt sync state");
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
        "without recorded sync state, merge-added paths must be preserved"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_STATE").exists());
}

#[test]
fn sync_abort_without_head_reports_worktree_left_unchanged() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://unused.example");
    repo.store_branch(&oak_core::Branch::new(
        "topic".to_string(),
        None,
        Some("parent".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("topic").unwrap();
    std::fs::write(temp.path().join("scratch.txt"), "keep me\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_HEAD"), "parent\ntopic\n").unwrap();
    std::fs::write(temp.path().join(".oak/SYNC_MSG"), "sync\n").unwrap();

    output::begin_capture();
    sync_abort(temp.path()).expect("headless sync abort should still clear state");
    let captured = output::end_capture();

    assert!(
        captured.contains("working directory left unchanged"),
        "expected honest unchanged-worktree message, got {captured:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!temp.path().join(".oak/SYNC_HEAD").exists());
    assert!(!temp.path().join(".oak/SYNC_MSG").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_repairs_history_beyond_a_cached_shallow_boundary() {
    check_fetch_repairs_cached_boundary(false, false, true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_repairs_merge_parent_history_beyond_a_cached_shallow_boundary() {
    check_fetch_repairs_cached_boundary(true, false, true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_repairs_cached_boundary_when_main_head_is_already_hydrated() {
    check_fetch_repairs_cached_boundary(false, true, true).await;
    check_fetch_repairs_cached_boundary(true, true, true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_keeps_missing_remote_ancestry_beyond_cached_boundary_incomplete() {
    check_fetch_repairs_cached_boundary(false, true, false).await;
}

async fn check_fetch_repairs_cached_boundary(
    merge_parent: bool,
    head_cached: bool,
    remote_has_ancestor: bool,
) {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let (manifest, trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".into(),
            blob_hash: repo.put_blob(b"new main\n".to_vec()).unwrap(),
            mode: FileMode::Regular,
        }],
    );
    let boundary_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".into(),
            blob_hash: repo.put_blob(b"shallow boundary\n".to_vec()).unwrap(),
            mode: FileMode::Regular,
        }])
        .unwrap();
    let ancestor = main_commit_with_manifest(Manifest::empty().hash, None, "ancestor");
    let boundary = Commit::with_timestamp(
        "main".into(),
        (!merge_parent).then(|| ancestor.hash.clone()),
        merge_parent.then(|| ancestor.hash.clone()),
        boundary_manifest,
        "<remote>".into(),
        Some("shallow boundary".into()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
    )
    .unwrap();
    let head = main_commit_with_manifest(manifest, Some(boundary.hash.clone()), "new main");
    repo.store_commit(&boundary).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
        .unwrap();
    if head_cached {
        repo.store_commit(&head).unwrap();
    }
    repo.set_branch_head(
        "main",
        if head_cached {
            &head.hash
        } else {
            &boundary.hash
        },
    )
    .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".into(),
        None,
        Some("main".into()),
    ))
    .unwrap();
    repo.set_branch_head("topic", &boundary.hash).unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_head(&boundary.hash).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "shallow boundary\n").unwrap();
    std::fs::write(temp.path().join("scratch.txt"), "keep local work\n").unwrap();
    let remote_commits = if remote_has_ancestor {
        vec![&head, &ancestor]
    } else {
        vec![&head]
    };
    mount_main_head_with_commits(&server, &head, remote_commits, trees).await;

    output::begin_capture();
    super::super::fetch::run(temp.path(), Some(&server.uri()))
        .await
        .unwrap();
    let captured = output::end_capture();

    assert_eq!(
        repo.get_commit(&ancestor.hash).unwrap().is_some(),
        remote_has_ancestor,
        "fetch must repair a cached boundary only with verified remote evidence"
    );
    assert_eq!(repo.get_branch_head("main").unwrap(), Some(head.hash));
    assert_eq!(repo.get_head().unwrap(), Some(boundary.hash.clone()));
    assert_eq!(repo.get_branch_head("topic").unwrap(), Some(boundary.hash));
    assert_eq!(
        repo.get_current_branch_name().unwrap().as_deref(),
        Some("topic")
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("scratch.txt")).unwrap(),
        "keep local work\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("tracked.txt")).unwrap(),
        "shallow boundary\n"
    );
    if !remote_has_ancestor {
        assert!(
            captured.contains("still incomplete"),
            "a remote omission must remain explicit: {captured}"
        );
        return;
    }

    let metadata_requests = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path().ends_with("/commits/info"))
        .count();
    super::super::fetch::run(temp.path(), Some(&server.uri()))
        .await
        .unwrap();
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path().ends_with("/commits/info"))
            .count(),
        metadata_requests,
        "a fully repaired cached graph must need no additional commit metadata request"
    );
}

/// A change to a few files is one request per file; a change to many is
/// a batch, whatever its number of files.
#[tokio::test(flavor = "current_thread")]
async fn fetching_main_asks_for_many_changed_files_in_one_batch() {
    for (files, raw, batches) in [
        (RAW_FETCH_MAX_FILES, RAW_FETCH_MAX_FILES, 0),
        (RAW_FETCH_MAX_FILES + 1, 0, 1),
        (500, 0, 1),
    ] {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());
        // The server's copy of the snapshot: its blobs aren't local.
        let upstream = SqliteRepository::open(&temp.path().join("upstream.db")).unwrap();
        let contents: Vec<Vec<u8>> = (0..files).map(|i| format!("{i}\n").into_bytes()).collect();
        let manifest = Manifest::new(
            contents
                .iter()
                .enumerate()
                .map(|(i, content)| ManifestEntry {
                    path: format!("f{i}.txt"),
                    blob_hash: upstream.put_blob(content.clone()).unwrap(),
                    mode: FileMode::Regular,
                })
                .collect(),
        );
        let root = upstream.put_manifest(manifest.entries.clone()).unwrap();
        let trees = vec![serde_json::to_value(oak_core::protocol::tree_to_wire(
            &upstream.get_tree(&root).unwrap().unwrap(),
        ))
        .unwrap()];
        let head = main_commit_with_manifest(root.clone(), None, "new main");
        mount_main_head_with_commits(&server, &head, vec![&head], trees).await;
        for (i, content) in contents.iter().enumerate() {
            Mock::given(method("GET"))
                .and(urlpath(format!("/api/oak/oak/raw/{}/f{i}.txt", head.hash)))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(content.clone()))
                .mount(&server)
                .await;
        }
        let blobs: Vec<serde_json::Value> = contents
            .iter()
            .map(|content| {
                serde_json::json!({
                    "hash": oak_core::hash_bytes(content).to_string(),
                    "content": content,
                    "size": content.len(),
                    "chunks": [],
                })
            })
            .collect();
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/blobs/info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"blobs": blobs})),
            )
            .mount(&server)
            .await;

        let fetched = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .unwrap();

        assert_eq!(fetched, Some(head.hash.clone()));
        for content in &contents {
            assert!(repo.has_blob(&oak_core::hash_bytes(content)).unwrap());
        }
        let requests = server.received_requests().await.unwrap();
        let count = |part: &str| {
            requests
                .iter()
                .filter(|request| request.url.path().contains(part))
                .count()
        };
        assert_eq!((count("/raw/"), count("/blobs/info")), (raw, batches));
    }
}

/// Many changed files and main's missing history are fetched side by side.
/// The files' chunks are asked for only when the server doesn't have a file
/// as the one chunk its size implies, and the history is linked either way.
#[tokio::test(flavor = "current_thread")]
async fn a_batch_of_small_files_skips_a_request_and_still_links_history() {
    for one_chunk_each in [true, false] {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());
        let upstream = SqliteRepository::open(&temp.path().join("upstream.db")).unwrap();
        let contents: Vec<Vec<u8>> = (0..40).map(|i| format!("{i}\n").into_bytes()).collect();
        let entries: Vec<oak_core::TreeEntry> = contents
            .iter()
            .enumerate()
            .map(|(i, content)| oak_core::TreeEntry {
                name: format!("f{i}.txt"),
                kind: oak_core::TreeEntryKind::Blob,
                hash: upstream.put_blob(content.clone()).unwrap(),
                mode: FileMode::Regular,
                size: Some(content.len() as u64),
            })
            .collect();
        let tree = oak_core::Tree::new(entries).unwrap();
        let old = main_commit_with_manifest(oak_core::Tree::empty_hash(), None, "old main");
        let head = main_commit_with_manifest(tree.hash.clone(), Some(old.hash.clone()), "new main");
        let trees = vec![serde_json::to_value(oak_core::protocol::tree_to_wire(&tree)).unwrap()];
        mount_main_head_with_commits(&server, &head, vec![&head, &old], trees).await;
        let hash = |content: &Vec<u8>| oak_core::hash_bytes(content).to_string();
        if one_chunk_each {
            let chunks: Vec<_> = contents
                .iter()
                .map(|content| serde_json::json!({"hash": hash(content), "content": content}))
                .collect();
            Mock::given(method("POST"))
                .and(urlpath("/api/oak/oak/chunks/download"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"chunks": chunks})),
                )
                .mount(&server)
                .await;
        }
        let blobs: Vec<_> = contents
            .iter()
            .map(|content| {
                serde_json::json!({
                    "hash": hash(content), "content": content, "size": content.len(), "chunks": [],
                })
            })
            .collect();
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/blobs/info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"blobs": blobs})),
            )
            .mount(&server)
            .await;

        fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .unwrap();

        for content in &contents {
            assert!(repo.has_blob(&oak_core::hash_bytes(content)).unwrap());
        }
        assert!(repo.get_commit(&old.hash).unwrap().is_some());
        let asked = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path().ends_with("/blobs/info"))
            .count();
        assert_eq!(asked, usize::from(!one_chunk_each));
    }
}

/// `main`'s head asked for ahead is used once, and not at all once forgotten.
#[tokio::test(flavor = "current_thread")]
async fn main_asked_for_ahead_is_used_once_unless_forgotten() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let head = main_commit_with_manifest(oak_core::Tree::empty_hash(), None, "main");
    mount_main_head(&server, &head, vec![]).await;
    let asked = || async {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/api/oak/oak")
            .count()
    };
    for (forget, total) in [(false, 1), (true, 3)] {
        ask_remote_head_ahead(&repo, None);
        while asked().await < total.min(2) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        if forget {
            forget_remote_head(&repo, None);
        }
        let fetched = fetch_parent_from_server(&repo, "main", AncestryNeed::HeadOnly)
            .await
            .unwrap();
        assert_eq!(fetched, Some(head.hash.clone()));
        assert_eq!(asked().await, total);
    }
}

/// Names that mean something in a URL are still names.
#[tokio::test(flavor = "current_thread")]
async fn fetching_main_reads_files_whatever_their_names() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let upstream = SqliteRepository::open(&temp.path().join("upstream.db")).unwrap();
    let paths = [
        "a-{closure#0}.mir",
        "d#1/what?.txt",
        "d#1/100%25.txt",
        "sp ace/é+&=.txt",
        "plain/a.txt",
    ];
    let root = upstream
        .put_manifest(
            paths
                .iter()
                .map(|path| ManifestEntry {
                    path: path.to_string(),
                    blob_hash: upstream.put_blob(path.as_bytes().to_vec()).unwrap(),
                    mode: FileMode::Regular,
                })
                .collect(),
        )
        .unwrap();
    let mut trees = Vec::new();
    let mut next = vec![root.clone()];
    while let Some(hash) = next.pop() {
        let tree = upstream.get_tree(&hash).unwrap().unwrap();
        next.extend(
            tree.entries
                .iter()
                .filter(|entry| entry.kind == oak_core::TreeEntryKind::Tree)
                .map(|entry| entry.hash.clone()),
        );
        trees.push(serde_json::to_value(oak_core::protocol::tree_to_wire(&tree)).unwrap());
    }
    let head = main_commit_with_manifest(root, None, "new main");
    mount_main_head_with_commits(&server, &head, vec![&head], trees).await;
    // Answers with the path it was asked for, which is each file's content.
    let prefix = format!("/api/oak/oak/raw/{}/", head.hash);
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex("/raw/"))
        .respond_with(move |request: &wiremock::Request| {
            let path = request.url.path().strip_prefix(prefix.as_str()).unwrap();
            let path = oak_core::urlencoding::decode(path).unwrap().into_owned();
            ResponseTemplate::new(200).set_body_bytes(path.into_bytes())
        })
        .mount(&server)
        .await;

    fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
        .await
        .unwrap();

    for path in paths {
        assert!(
            repo.has_blob(&oak_core::hash_bytes(path.as_bytes()))
                .unwrap(),
            "{path}"
        );
    }
}

/// Fetching main names the last head verified local, and takes an answer
/// that leaves out what is the same in it. An answer that leaves out
/// anything else is asked for again, whole. A server may give it along with
/// the head; then there is nothing left to ask.
#[tokio::test(flavor = "current_thread")]
async fn fetching_main_takes_only_the_directories_that_changed() {
    for (leaves_out_too_much, with_the_head) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let temp = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let repo = open_linked_repo(&temp, &server.uri());
        let entries = |changed: &[u8]| -> Vec<ManifestEntry> {
            (0..40)
                .map(|i| ManifestEntry {
                    path: format!("d{}/s{}/f{i}", i % 5, i % 2),
                    blob_hash: repo
                        .put_blob(if i == 7 { changed.to_vec() } else { vec![i] })
                        .unwrap(),
                    mode: FileMode::Regular,
                })
                .collect()
        };
        let old_root = repo.put_manifest(entries(b"old")).unwrap();
        let old = main_commit_with_manifest(old_root, None, "old main");
        repo.store_commit(&old).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
        repo.set_branch_head("main", &old.hash).unwrap();
        assert!(parent_snapshot_is_hydrated(&repo, &old.hash).unwrap());

        let upstream = SqliteRepository::open(&temp.path().join("upstream.db")).unwrap();
        let root = upstream.put_manifest(entries(b"new")).unwrap();
        let head = main_commit_with_manifest(root.clone(), Some(old.hash.clone()), "new main");
        let all = oak_core::build_tree(&entries(b"new")).unwrap().trees;
        let changed: Vec<_> = all
            .iter()
            .filter(|tree| repo.get_tree(&tree.hash).unwrap().is_none())
            .cloned()
            .collect();
        assert_eq!(changed.len(), 3, "the root, d2 and d2/s1");
        let wire = |trees: &[oak_core::Tree]| -> Vec<serde_json::Value> {
            trees
                .iter()
                .map(|tree| serde_json::to_value(oak_core::protocol::tree_to_wire(tree)).unwrap())
                .collect()
        };
        let partial = if leaves_out_too_much {
            let without: Vec<_> = changed.iter().filter(|t| t.hash == root).cloned().collect();
            wire(&without)
        } else {
            wire(&changed)
        };
        let whole = wire(&all);
        Mock::given(method("GET"))
            .and(urlpath("/api/oak/oak"))
            .and(wiremock::matchers::query_param("since", old.hash.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(if with_the_head {
                serde_json::json!({
                    "head": head.hash.to_string(),
                    "head_info": {"commits": [commit_info_json(&head)], "trees": partial},
                })
            } else {
                serde_json::json!({"head": head.hash.to_string()})
            }))
            .mount(&server)
            .await;
        let (info, base) = (commit_info_json(&head), old.hash.to_string());
        Mock::given(method("POST"))
            .and(urlpath("/api/oak/oak/commits/info"))
            .respond_with(move |request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let trees = if body["base"] == base.as_str() {
                    &partial
                } else {
                    &whole
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "commits": [info.clone()], "trees": trees
                }))
            })
            .mount(&server)
            .await;

        let fetched = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
            .await
            .unwrap();

        assert_eq!(fetched, Some(head.hash.clone()));
        let manifest = repo.get_manifest(&root).unwrap().unwrap();
        assert_eq!(manifest.entries.len(), 40);
        let infos = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path().ends_with("/commits/info"))
            .count();
        let expected = usize::from(!with_the_head) + usize::from(leaves_out_too_much);
        assert_eq!(infos, expected);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_backfills_ancestors_when_head_snapshot_already_hydrated() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
    let old_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: old_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let old_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            old_manifest,
            "tester".to_string(),
            Some("old main".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();

    let ancestor_blob = repo.put_blob(b"ancestor\n".to_vec()).unwrap();
    let ancestor_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: ancestor_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let ancestor_commit =
        main_commit_with_manifest(ancestor_manifest, Some(old_head), "ancestor main");

    let head_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
    let (head_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: FileMode::Regular,
        }],
    );
    let head_commit = main_commit_with_manifest(
        head_manifest,
        Some(ancestor_commit.hash.clone()),
        "new main",
    );
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head_commit.hash).unwrap();
    assert!(
        repo.get_commit(&ancestor_commit.hash).unwrap().is_none(),
        "test setup should leave the parent chain incomplete"
    );

    mount_main_head_with_commits(
        &server,
        &head_commit,
        vec![&head_commit, &ancestor_commit],
        wire_trees,
    )
    .await;

    // A head-only caller gets the verified hydrated head as-is: no
    // metadata request, and the gap is left for the next merge-base
    // caller to repair.
    output::begin_capture();
    let head_only = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::HeadOnly,
    )
    .await
    .expect("head-only refresh of a hydrated head");
    let _ = output::end_capture();
    assert_eq!(head_only, Some(head_commit.hash.clone()));
    assert_eq!(commit_info_request_count(&server).await, 0);
    assert!(repo.get_commit(&ancestor_commit.hash).unwrap().is_none());

    output::begin_capture();
    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect("hydrated fast path should still repair missing ancestry");
    let captured = output::end_capture();

    assert_eq!(fetched, Some(head_commit.hash));
    assert!(
        repo.get_commit(&ancestor_commit.hash).unwrap().is_some(),
        "fetch should backfill the missing ancestor row"
    );
    assert!(
        captured.contains("linked 1 ancestor commit(s) of 'main'"),
        "expected backfill message, got {captured:?}"
    );
}

async fn commit_info_request_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path().ends_with("/commits/info"))
        .count()
}

/// `count` remote-only first-parent `main` commits on top of `base`, all
/// sharing `manifest` (oldest first).
fn main_chain(base: Option<Hash>, manifest: &Hash, count: usize, tag: &str) -> Vec<Commit> {
    let mut parent = base;
    (0..count)
        .map(|i| {
            let commit =
                main_commit_with_manifest(manifest.clone(), parent.clone(), &format!("{tag} {i}"));
            parent = Some(commit.hash.clone());
            commit
        })
        .collect()
}

/// A `commits/info` server that answers what it is asked: the requested
/// hashes, or a first-parent walk of at most 200 commits.
struct HonestCommitInfo {
    commits: std::collections::HashMap<String, Commit>,
    /// Refuse first-parent walks, as a view of the repo does.
    refuse_walk: bool,
}

impl wiremock::Respond for HonestCommitInfo {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let hashes: Vec<String> = body["hashes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hash| hash.as_str().unwrap().to_string())
            .collect();
        assert!(hashes.len() <= 256, "over the server's per-request cap");
        let mut out = Vec::new();
        if let Some(limit) = body["first_parent"].as_u64() {
            if self.refuse_walk {
                return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": "first_parent isn't available in a view"
                }));
            }
            assert_eq!(hashes.len(), 1);
            let mut cursor = Some(hashes[0].clone());
            while let Some(hash) = cursor {
                if out.len() >= (limit as usize).min(200) {
                    break;
                }
                let Some(commit) = self.commits.get(&hash) else {
                    break;
                };
                out.push(commit_info_json(commit));
                cursor = commit.parent_hash.as_ref().map(|h| h.to_string());
            }
        } else {
            for hash in &hashes {
                if let Some(commit) = self.commits.get(hash) {
                    out.push(commit_info_json(commit));
                }
            }
        }
        ResponseTemplate::new(200).set_body_json(serde_json::json!({ "commits": out }))
    }
}

/// A deep squash-merged history backfills in a few rounds, not one
/// request per commit, and links every commit.
#[tokio::test(flavor = "current_thread")]
async fn backfill_fetches_deep_history_in_a_few_rounds() {
    let requests = backfill_deep_history(500, false).await;
    assert!(requests <= 16, "{requests} requests");
}

/// A server that refuses the first-parent walk still gets the whole
/// history, asked for by hash.
#[tokio::test(flavor = "current_thread")]
async fn backfill_without_first_parent_walks_still_links_everything() {
    backfill_deep_history(20, true).await;
}

/// An incremental pull: the new head's first parent is local, and only the
/// merged branch's tip is missing. It is asked for by hash, not walked, so
/// the answer doesn't carry local commits (and their file lists) back.
#[tokio::test(flavor = "current_thread")]
async fn backfill_asks_for_a_merged_tip_by_hash_when_main_is_local() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let manifest = Manifest::empty().hash;
    let local_main = main_chain(None, &manifest, 5, "local");
    for commit in &local_main {
        repo.store_commit(commit).unwrap();
    }
    let old_head = local_main.last().unwrap().hash.clone();
    let tip = Commit::with_timestamp(
        "topic".into(),
        Some(old_head.clone()),
        None,
        manifest.clone(),
        "tester".into(),
        Some("work".into()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_100, 0).unwrap(),
    )
    .unwrap();
    let mut all: Vec<Commit> = local_main.clone();
    all.push(tip.clone());
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(HonestCommitInfo {
            commits: all
                .iter()
                .map(|commit| (commit.hash.to_string(), commit.clone()))
                .collect(),
            refuse_walk: false,
        })
        .mount(&server)
        .await;

    let report = backfill_parent_ancestor_chain(
        &repo,
        &crate::http::api_client(),
        &server.uri(),
        "oak",
        "oak",
        vec![Some(old_head), Some(tip.hash.clone())],
        None,
    )
    .await
    .unwrap();

    assert!(!report.incomplete);
    assert_eq!(report.linked, 1);
    assert!(repo.get_commit(&tip.hash).unwrap().is_some());
    let requests = server.received_requests().await.unwrap();
    let infos: Vec<serde_json::Value> = requests
        .iter()
        .filter(|request| request.url.path().ends_with("/commits/info"))
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(infos.len(), 1, "{infos:?}");
    assert!(infos[0].get("first_parent").is_none(), "{infos:?}");
    assert_eq!(
        infos[0]["hashes"],
        serde_json::json!([tip.hash.to_string()])
    );
}

/// Completing a branch's history follows both parents of its commits and
/// stops at the first `main` commit on each path: a shallow clone doesn't
/// download all of `main` to open a branch. A failed request is an error, not
/// history the server doesn't have.
#[tokio::test(flavor = "current_thread")]
async fn linking_a_branch_stops_at_main_and_reports_a_failed_request() {
    use crate::commands::sync::history_repair::{link_branch_history, HistoryRemote};

    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let manifest = Manifest::empty().hash;
    let main = main_chain(None, &manifest, 5, "remote");
    let topic = |parent: &Commit, merge_parent: Option<&Commit>, text: &str| {
        Commit::with_timestamp(
            "topic".into(),
            Some(parent.hash.clone()),
            merge_parent.map(|commit| commit.hash.clone()),
            manifest.clone(),
            "tester".into(),
            Some(text.into()),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_100, 0).unwrap(),
        )
        .unwrap()
    };
    let first = topic(&main[2], None, "first");
    let second = topic(&first, None, "second");
    let tip = topic(&main[4], Some(&second), "re-parented");
    repo.store_commit(&tip).unwrap();
    let from = HistoryRemote::new(&server.uri(), "oak", "oak", None);
    let heads = [tip.hash.clone()];

    let failing = Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(503))
        .mount_as_scoped(&server)
        .await;
    let error = link_branch_history(&repo, &from, &heads).await.unwrap_err();
    assert!(
        matches!(error, OakError::Http(_) | OakError::Server(_)),
        "{error:?}"
    );
    drop(failing);

    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(HonestCommitInfo {
            commits: main
                .iter()
                .chain([&first, &second, &tip])
                .map(|commit| (commit.hash.to_string(), commit.clone()))
                .collect(),
            refuse_walk: true,
        })
        .mount(&server)
        .await;
    link_branch_history(&repo, &from, &heads).await.unwrap();
    for commit in [&first, &second, &main[2], &main[4]] {
        assert!(repo.get_commit(&commit.hash).unwrap().is_some());
    }
    for commit in [&main[0], &main[1], &main[3]] {
        assert!(repo.get_commit(&commit.hash).unwrap().is_none());
    }

    // Nothing is missing now, so nothing is asked for.
    let before = commit_info_request_count(&server).await;
    link_branch_history(&repo, &from, &heads).await.unwrap();
    assert_eq!(commit_info_request_count(&server).await, before);
}

/// Backfills `main_commits` squash merges of two-commit branches and
/// returns how many `commits/info` requests it took.
async fn backfill_deep_history(main_commits: i64, refuse_walk: bool) -> usize {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let manifest = Manifest::empty().hash;
    // 500 main commits, each squash-merging a two-commit branch that
    // started from the main commit before it.
    let mut all = Vec::new();
    let mut main_parent: Option<Hash> = None;
    for i in 0..main_commits {
        let mut branch_parent = main_parent.clone();
        for j in 0..2 {
            let branch_commit = Commit::with_timestamp(
                format!("topic-{i}"),
                branch_parent.clone(),
                None,
                manifest.clone(),
                "tester".into(),
                Some(format!("work {i}.{j}")),
                Vec::new(),
                chrono::DateTime::from_timestamp(1_700_000_000 + i, 0).unwrap(),
            )
            .unwrap();
            branch_parent = Some(branch_commit.hash.clone());
            all.push(branch_commit);
        }
        let squash = Commit::with_timestamp(
            "main".into(),
            main_parent.clone(),
            branch_parent,
            manifest.clone(),
            "<remote>".into(),
            Some(format!("merge {i}")),
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_000 + i, 0).unwrap(),
        )
        .unwrap();
        main_parent = Some(squash.hash.clone());
        all.push(squash);
    }
    let head = all.last().unwrap().clone();
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(HonestCommitInfo {
            commits: all
                .iter()
                .map(|commit| (commit.hash.to_string(), commit.clone()))
                .collect(),
            refuse_walk,
        })
        .mount(&server)
        .await;
    repo.store_commit(&head).unwrap();

    let report = backfill_parent_ancestor_chain(
        &repo,
        &crate::http::api_client(),
        &server.uri(),
        "oak",
        "oak",
        vec![head.parent_hash.clone(), head.merge_parent_hash.clone()],
        None,
    )
    .await
    .unwrap();

    assert!(!report.incomplete);
    assert_eq!(report.linked, all.len() - 1);
    for commit in &all {
        assert!(repo.get_commit(&commit.hash).unwrap().is_some());
    }
    commit_info_request_count(&server).await
}

/// Shallow-clone state with a deep remote main: a head-only refresh of a
/// local, hydrated head makes no metadata request and stores nothing.
#[tokio::test(flavor = "current_thread")]
async fn head_only_refresh_of_hydrated_shallow_head_skips_ancestry() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let blob = repo.put_blob(b"main\n".to_vec()).unwrap();
    let (manifest, trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".into(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }],
    );
    let ancestors = main_chain(None, &manifest, 60, "ancestor");
    let head = main_commit_with_manifest(
        manifest,
        Some(ancestors.last().unwrap().hash.clone()),
        "head",
    );
    repo.store_commit(&head).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head.hash).unwrap();
    let mut remote: Vec<&Commit> = ancestors.iter().collect();
    remote.push(&head);
    mount_main_head_with_commits(&server, &head, remote, trees).await;

    output::begin_capture();
    let got = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::HeadOnly,
    )
    .await
    .unwrap();
    let _ = output::end_capture();

    assert_eq!(got, Some(head.hash.clone()));
    assert_eq!(repo.get_branch_head("main").unwrap(), Some(head.hash));
    assert_eq!(commit_info_request_count(&server).await, 0);
    assert!(ancestors
        .iter()
        .all(|c| repo.get_commit(&c.hash).unwrap().is_none()));
    assert!(
        crate::remote_head::on_record(&repo)
            .unwrap()
            .observed_at
            .is_some(),
        "a verified head refresh is still recorded"
    );
}

/// QA-1 Low #1: a parentless legacy row stored by an older binary under
/// main's head hash reads as a root, not as a gap, so even a head-only
/// refresh still repairs it from the server's verified parent edges.
#[tokio::test(flavor = "current_thread")]
async fn head_only_refresh_still_repairs_parentless_legacy_head_row() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let blob = repo.put_blob(b"main\n".to_vec()).unwrap();
    let (manifest, trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".into(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }],
    );
    let ancestors = main_chain(None, &manifest, 3, "ancestor");
    let head = main_commit_with_manifest(
        manifest.clone(),
        Some(ancestors.last().unwrap().hash.clone()),
        "head",
    );
    let older_local_main = main_commit_with_manifest(manifest, None, "older local main");
    let mut legacy = head.clone();
    legacy.parent_hash = None;
    legacy.merge_parent_hash = None;
    repo.store_commit(&older_local_main).unwrap();
    repo.store_commit(&legacy).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head.hash).unwrap();
    let mut remote: Vec<&Commit> = ancestors.iter().collect();
    remote.push(&head);
    mount_main_head_with_commits(&server, &head, remote, trees).await;

    output::begin_capture();
    let got = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::HeadOnly,
    )
    .await
    .unwrap();
    let _ = output::end_capture();

    assert_eq!(got, Some(head.hash));
    assert!(
        ancestors
            .iter()
            .all(|c| repo.get_commit(&c.hash).unwrap().is_some()),
        "the verified ancestry behind a parentless legacy head is linked"
    );
}

/// A moved head in a shallow worker behaves exactly as 0.103.0's complete
/// refresh, even for a head-only caller: the new segment, the squash
/// merge parents it names and the history below the shallow boundary are
/// all linked (QA-1 High on 6fa4a09b), so no local branch's fork point
/// becomes less resolvable. Every stored row passes `rehydrate_verified`;
/// ancestor requests skip trees.
#[tokio::test(flavor = "current_thread")]
async fn head_only_refresh_of_moved_head_links_complete_ancestry() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let blob = repo.put_blob(b"main\n".to_vec()).unwrap();
    let (manifest, trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".into(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }],
    );
    // Below the shallow boundary: remote only.
    let below = main_chain(None, &manifest, 40, "below");
    let boundary = main_commit_with_manifest(
        manifest.clone(),
        Some(below.last().unwrap().hash.clone()),
        "boundary",
    );
    repo.store_commit(&boundary).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
        .unwrap();
    repo.set_branch_head("main", &boundary.hash).unwrap();

    // The current branch, since squash-merged on the server.
    let topic_tip = Commit::with_timestamp(
        "topic".into(),
        Some(boundary.hash.clone()),
        None,
        manifest.clone(),
        "tester".into(),
        Some("topic work".into()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_400, 0).unwrap(),
    )
    .unwrap();
    repo.store_commit(&topic_tip).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".into(),
        None,
        Some("main".into()),
    ))
    .unwrap();
    repo.set_branch_head("topic", &topic_tip.hash).unwrap();
    repo.set_current_branch("topic").unwrap();

    // Remote-only feature tip merged by another squash commit: its own
    // ancestry reaches below the boundary.
    let foreign_tip = Commit::with_timestamp(
        "foreign".into(),
        Some(below[3].hash.clone()),
        None,
        manifest.clone(),
        "other".into(),
        None,
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_500, 0).unwrap(),
    )
    .unwrap();
    let squash = Commit::with_timestamp(
        "main".into(),
        Some(boundary.hash.clone()),
        Some(topic_tip.hash.clone()),
        manifest.clone(),
        "<remote>".into(),
        Some("merge topic".into()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_600, 0).unwrap(),
    )
    .unwrap();
    let foreign_squash = Commit::with_timestamp(
        "main".into(),
        Some(squash.hash.clone()),
        Some(foreign_tip.hash.clone()),
        manifest.clone(),
        "<remote>".into(),
        Some("merge foreign".into()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_700, 0).unwrap(),
    )
    .unwrap();
    let head = main_commit_with_manifest(manifest, Some(foreign_squash.hash.clone()), "new head");
    let mut remote: Vec<&Commit> = below.iter().collect();
    remote.extend([&boundary, &foreign_tip, &squash, &foreign_squash, &head]);
    mount_main_head_with_commits(&server, &head, remote, trees).await;

    output::begin_capture();
    let got = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::HeadOnly,
    )
    .await
    .unwrap();
    let _ = output::end_capture();

    assert_eq!(got, Some(head.hash.clone()));
    assert_eq!(repo.get_branch_head("main").unwrap(), Some(head.hash));
    // Head (with trees), then the backfill in rounds rather than one
    // request per ancestor: this mock answers every request with the
    // whole history, so the first round links all of it.
    assert_eq!(commit_info_request_count(&server).await, 2);
    for linked in [&squash, &foreign_squash, &foreign_tip]
        .into_iter()
        .chain(below.iter())
    {
        assert_eq!(
            repo.get_commit(&linked.hash).unwrap().map(|c| c.hash),
            Some(linked.hash.clone()),
            "linked row must be the verified server commit"
        );
    }
    // Merged-branch detection reads main's first-parent squash record.
    assert!(super::super::merge::plan_remote_merge_reconcile(
        &repo,
        super::super::merge::RemoteMergeReconcileScope::CurrentBranch,
    )
    .unwrap()
    .is_some());
    let bodies: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/commits/info"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        bodies[0].get("metadata_only"),
        None,
        "the head request needs trees"
    );
    assert!(bodies[1..].iter().all(|b| b["metadata_only"] == true));
}

/// Invariant: a gap a head-only refresh leaves between an old fork point
/// and main's head (plus the shallow history below it) is repaired by the
/// merge-base caller before it computes the base, exactly as before.
#[tokio::test(flavor = "current_thread")]
async fn sync_backfills_gap_left_by_head_only_refresh_before_merge_base_use() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_worktree_repo(&temp, &server.uri());
    let base_blob = repo.put_blob(b"base\n".to_vec()).unwrap();
    let tracked = ManifestEntry {
        path: "tracked.txt".into(),
        blob_hash: base_blob,
        mode: FileMode::Regular,
    };
    let base_manifest = repo.put_manifest(vec![tracked.clone()]).unwrap();

    let below = main_chain(None, &base_manifest, 10, "below");
    let fork = main_commit_with_manifest(
        base_manifest.clone(),
        Some(below.last().unwrap().hash.clone()),
        "fork point",
    );
    let gap = main_chain(Some(fork.hash.clone()), &base_manifest, 49, "gap");
    let head = main_commit_with_manifest(
        base_manifest.clone(),
        Some(gap.last().unwrap().hash.clone()),
        "head-only refreshed head",
    );
    repo.store_commit(&fork).unwrap();
    repo.store_commit(&head).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head.hash).unwrap();

    let topic_blob = repo.put_blob(b"topic\n".to_vec()).unwrap();
    let topic_entry = ManifestEntry {
        path: "topic.txt".into(),
        blob_hash: topic_blob.clone(),
        mode: FileMode::Regular,
    };
    let topic_manifest = repo
        .put_manifest(vec![tracked.clone(), topic_entry])
        .unwrap();
    let topic_head = repo
        .put_commit(
            "topic".into(),
            Some(fork.hash.clone()),
            None,
            topic_manifest,
            "tester".into(),
            None,
            chrono::Utc::now(),
            vec![FileChange {
                path: "topic.txt".into(),
                change_type: oak_core::ChangeType::Added,
                old_blob_hash: None,
                new_blob_hash: Some(topic_blob),
                old_path: None,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
            }],
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "topic".into(),
        None,
        Some("main".into()),
    ))
    .unwrap();
    repo.set_branch_head("topic", &topic_head).unwrap();
    repo.set_current_branch("topic").unwrap();
    repo.set_head(&topic_head).unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "base\n").unwrap();
    std::fs::write(temp.path().join("topic.txt"), "topic\n").unwrap();

    let main_blob = repo.put_blob(b"main\n".to_vec()).unwrap();
    let (new_manifest, trees) = tree_fixture(
        &repo,
        vec![
            tracked,
            ManifestEntry {
                path: "main.txt".into(),
                blob_hash: main_blob,
                mode: FileMode::Regular,
            },
        ],
    );
    let new_head = main_commit_with_manifest(new_manifest, Some(head.hash.clone()), "moved");
    let mut remote: Vec<&Commit> = below.iter().chain(gap.iter()).collect();
    remote.extend([&fork, &head, &new_head]);
    mount_main_head_with_commits(&server, &new_head, remote, trees).await;

    output::begin_capture();
    let result = sync_from_parent(temp.path(), Some("topic"), Some(&server.uri())).await;
    let captured = output::end_capture();
    result.unwrap_or_else(|e| panic!("sync must repair the gap and merge: {e:?}\n{captured}"));

    assert!(
        below
            .iter()
            .chain(gap.iter())
            .all(|c| repo.get_commit(&c.hash).unwrap().is_some()),
        "the merge-base caller links the complete ancestry"
    );
    // The head, then one backfill round: the mock answers every
    // request with the whole history.
    assert_eq!(commit_info_request_count(&server).await, 2);
    let synced = repo.get_branch_head("topic").unwrap().unwrap();
    assert_ne!(synced, topic_head);
    assert_eq!(
        repo.get_commit(&synced).unwrap().unwrap().merge_parent_hash,
        Some(new_head.hash)
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("main.txt")).unwrap(),
        "main\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("topic.txt")).unwrap(),
        "topic\n"
    );
}

/// Regression: backfilled merge-parent ancestors live on *other*
/// branches, and branch_name is part of the commit hash preimage.
/// Stamping the parent branch's name on them (the old behavior) made
/// every merged feature-branch tip fail verification with "commit
/// metadata does not reproduce its hash", aborting the whole fetch.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_backfills_merge_parent_ancestor_under_its_own_branch_name() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    // Local history: the old main head both sides fork from.
    let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
    let old_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: old_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let old_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            old_manifest,
            "tester".to_string(),
            Some("old main".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();

    // Server-only: a feature-branch tip whose hash was sealed under its
    // own branch name, reachable from main's head via merge_parent.
    let feature_blob = repo.put_blob(b"feature\n".to_vec()).unwrap();
    let feature_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: feature_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let feature_tip = Commit::with_timestamp(
        "feature-x".to_string(),
        Some(old_head.clone()),
        None,
        feature_manifest,
        "<remote>".to_string(),
        None,
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_200, 0).unwrap(),
    )
    .unwrap();

    // The squash-merge head on main carrying the merge_parent edge.
    let head_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
    let (head_manifest, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: FileMode::Regular,
        }],
    );
    let head_commit = Commit::with_timestamp(
        "main".to_string(),
        Some(old_head),
        Some(feature_tip.hash.clone()),
        head_manifest,
        "<remote>".to_string(),
        Some("merge feature-x".to_string()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
    )
    .unwrap();
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head_commit.hash).unwrap();
    assert!(
        repo.get_commit(&feature_tip.hash).unwrap().is_none(),
        "test setup should leave the merge-parent edge dangling"
    );

    mount_main_head_with_commits(
        &server,
        &head_commit,
        vec![&head_commit, &feature_tip],
        wire_trees,
    )
    .await;

    output::begin_capture();
    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect("merged feature tip must verify under its own branch name");
    let captured = output::end_capture();

    assert_eq!(fetched, Some(head_commit.hash));
    let stored = repo
        .get_commit(&feature_tip.hash)
        .unwrap()
        .expect("fetch should backfill the merged feature-branch tip");
    assert_eq!(
        stored.branch_name, "feature-x",
        "backfilled ancestor must keep the branch name its hash was sealed under"
    );
    assert_eq!(stored.hash, feature_tip.hash);
    assert!(
        captured.contains("linked 1 ancestor commit(s) of 'main'"),
        "expected backfill message, got {captured:?}"
    );
}

/// Local history plus a squash-merge head whose `merge_parent_hash` edge
/// dangles at a server-only feature-branch tip — the exact shape every
/// remote squash-merge leaves an existing clone in. The tip's timestamp
/// is parameterized so tests can seal its hash on a nanosecond clock.
struct MergeParentFixture {
    feature_tip: Commit,
    head_commit: Commit,
}

fn seed_dangling_merge_parent(
    repo: &SqliteRepository,
    feature_tip_timestamp: chrono::DateTime<chrono::Utc>,
) -> MergeParentFixture {
    // Local history: the old main head both sides fork from.
    let old_blob = repo.put_blob(b"old\n".to_vec()).unwrap();
    let old_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: old_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let old_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            old_manifest,
            "tester".to_string(),
            Some("old main".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();

    // Server-only: a feature-branch tip whose hash was sealed under its
    // own branch name, reachable from main's head via merge_parent.
    let feature_blob = repo.put_blob(b"feature\n".to_vec()).unwrap();
    let feature_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: feature_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let feature_tip = Commit::with_timestamp(
        "feature-x".to_string(),
        Some(old_head.clone()),
        None,
        feature_manifest,
        "<remote>".to_string(),
        None,
        Vec::new(),
        feature_tip_timestamp,
    )
    .unwrap();

    // The squash-merge head on main carrying the merge_parent edge.
    let head_blob = repo.put_blob(b"new\n".to_vec()).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let head_commit = Commit::with_timestamp(
        "main".to_string(),
        Some(old_head),
        Some(feature_tip.hash.clone()),
        head_manifest,
        "<remote>".to_string(),
        Some("merge feature-x".to_string()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
    )
    .unwrap();
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head_commit.hash).unwrap();
    assert!(
        repo.get_commit(&feature_tip.hash).unwrap().is_none(),
        "test setup should leave the merge-parent edge dangling"
    );

    MergeParentFixture {
        feature_tip,
        head_commit,
    }
}

async fn mount_main_head_with_commit_entries(
    server: &MockServer,
    head_commit: &Commit,
    commit_entries: Vec<serde_json::Value>,
) {
    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head_commit.hash.to_string()
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": commit_entries,
            "trees": []
        })))
        .mount(server)
        .await;
}

/// Regression for the fb-84 / fb-103 family, second acceptance rule: a
/// merge-parent ancestor whose hash was sealed on a nanosecond clock but
/// whose served timestamp round-tripped through Postgres `TIMESTAMPTZ`
/// (microseconds) must verify via nanosecond-tail recovery — under its
/// own branch name — and the stored row must carry the *recovered*
/// nanosecond timestamp so it is exactly self-verifying when re-read.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_backfills_ns_truncated_merge_parent_ancestor() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    // Sealed with a nanosecond tail (…228) that a microsecond store drops.
    let nano_ts = chrono::DateTime::from_timestamp(1_700_000_200, 778_307_228).unwrap();
    let fixture = seed_dangling_merge_parent(&repo, nano_ts);

    // Serve the tip the way Postgres stores it: microsecond-truncated.
    let truncated = oak_core::truncate_to_micros(nano_ts);
    assert_ne!(truncated, nano_ts, "fixture must actually lose precision");
    let mut tip_entry = commit_info_json(&fixture.feature_tip);
    tip_entry["timestamp"] = serde_json::json!(truncated.to_rfc3339());
    mount_main_head_with_commit_entries(
        &server,
        &fixture.head_commit,
        vec![commit_info_json(&fixture.head_commit), tip_entry],
    )
    .await;

    output::begin_capture();
    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect("µs-truncated merged tip must verify via ns-tail recovery");
    let captured = output::end_capture();

    assert_eq!(fetched, Some(fixture.head_commit.hash));
    let stored = repo
        .get_commit(&fixture.feature_tip.hash)
        .unwrap()
        .expect("fetch should backfill the merged feature-branch tip");
    assert_eq!(stored.hash, fixture.feature_tip.hash);
    assert_eq!(stored.branch_name, "feature-x");
    assert_eq!(
        stored.timestamp, nano_ts,
        "stored row must carry the recovered nanosecond timestamp, not the truncated one"
    );
    assert!(
        captured.contains("linked 1 ancestor commit(s) of 'main'"),
        "expected backfill message, got {captured:?}"
    );
}

/// Truncation tolerance must not swallow genuine corruption: a served
/// ancestor whose non-timestamp fields were tampered with still hard-fails
/// the fetch with the "does not reproduce its hash" integrity error.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_rejects_tampered_merge_parent_ancestor() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let nano_ts = chrono::DateTime::from_timestamp(1_700_000_200, 778_307_228).unwrap();
    let fixture = seed_dangling_merge_parent(&repo, nano_ts);

    let truncated = oak_core::truncate_to_micros(nano_ts);
    let mut tip_entry = commit_info_json(&fixture.feature_tip);
    tip_entry["timestamp"] = serde_json::json!(truncated.to_rfc3339());
    tip_entry["author"] = serde_json::json!("someone-else");
    mount_main_head_with_commit_entries(
        &server,
        &fixture.head_commit,
        vec![commit_info_json(&fixture.head_commit), tip_entry],
    )
    .await;

    output::begin_capture();
    let err = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect_err("tampered ancestor fields must abort the fetch");
    let _ = output::end_capture();

    assert!(
        err.to_string()
            .contains("remote ancestor commit metadata does not reproduce its hash"),
        "expected the ancestor integrity error, got: {err}"
    );
    assert!(
        repo.get_commit(&fixture.feature_tip.hash)
            .unwrap()
            .is_none(),
        "a tampered ancestor must never be stored"
    );
}

/// A server that omits `branch_name` can't prove which name the ancestor
/// hash was sealed under; the backfill must leave the gap (reported as
/// incomplete) rather than guess a name and hard-fail verification.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_leaves_gap_when_ancestor_branch_name_is_missing() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let ancestor_manifest = repo.put_manifest(Vec::new()).unwrap();
    let ancestor_commit =
        main_commit_with_manifest(ancestor_manifest, None, "ancestor without branch_name");
    let head_manifest = repo.put_manifest(Vec::new()).unwrap();
    let head_commit =
        main_commit_with_manifest(head_manifest, Some(ancestor_commit.hash.clone()), "head");
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head_commit.hash).unwrap();

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head_commit.hash.to_string()
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [
                commit_info_json(&head_commit),
                {
                    "hash": ancestor_commit.hash.to_string(),
                    "parent_hash": null,
                    "merge_parent_hash": null,
                    "manifest_hash": ancestor_commit.manifest_hash.to_string(),
                    "author": ancestor_commit.author.clone(),
                    "message": ancestor_commit.message.clone(),
                    "timestamp": ancestor_commit.timestamp.to_rfc3339(),
                    "files": []
                }
            ],
            "trees": []
        })))
        .mount(&server)
        .await;

    output::begin_capture();
    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect("missing branch_name should leave the gap, not abort fetch");
    let captured = output::end_capture();

    assert_eq!(fetched, Some(head_commit.hash));
    assert!(
        repo.get_commit(&ancestor_commit.hash).unwrap().is_none(),
        "ancestor without a provable branch name must not be stored"
    );
    assert!(
        captured.contains("Parent ancestry for 'main' is still incomplete"),
        "should report the remaining ancestry gap: {captured:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_skips_unverifiable_ancestor_without_failing() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let ancestor_manifest = repo.put_manifest(Vec::new()).unwrap();
    let ancestor_commit =
        main_commit_with_manifest(ancestor_manifest, None, "ancestor without files field");
    let head_manifest = repo.put_manifest(Vec::new()).unwrap();
    let head_commit =
        main_commit_with_manifest(head_manifest, Some(ancestor_commit.hash.clone()), "head");
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head_commit.hash).unwrap();

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head_commit.hash.to_string()
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [
                commit_info_json(&head_commit),
                {
                    "hash": ancestor_commit.hash.to_string(),
                    "branch_name": "main",
                    "parent_hash": null,
                    "merge_parent_hash": null,
                    "manifest_hash": ancestor_commit.manifest_hash.to_string(),
                    "author": ancestor_commit.author.clone(),
                    "message": ancestor_commit.message.clone(),
                    "timestamp": ancestor_commit.timestamp.to_rfc3339()
                }
            ],
            "trees": []
        })))
        .mount(&server)
        .await;

    output::begin_capture();
    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect("unverifiable ancestor should leave the gap, not abort fetch");
    let captured = output::end_capture();

    assert_eq!(fetched, Some(head_commit.hash));
    assert!(
        repo.get_commit(&ancestor_commit.hash).unwrap().is_none(),
        "ancestor without file rows must not be stored as canonical"
    );
    assert!(
        !captured.contains("linked"),
        "should not claim a backfill when no ancestor was stored: {captured:?}"
    );
    assert!(
        captured.contains("Parent ancestry for 'main' is still incomplete"),
        "should report the remaining ancestry gap: {captured:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_hydrated_complete_chain_skips_commit_info_request() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let root_blob = repo.put_blob(b"root\n".to_vec()).unwrap();
    let root_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: root_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let root_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            root_manifest,
            "tester".to_string(),
            Some("root main".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();

    let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let head = repo
        .put_commit(
            "main".to_string(),
            Some(root_head),
            None,
            head_manifest,
            "tester".to_string(),
            Some("head main".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &head).unwrap();

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head.to_string()
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .expect("complete local chain should not need commit metadata");

    assert_eq!(fetched, Some(head));
}

/// Older `oak merge` binaries stored the server's squash commit with a
/// placeholder author and the client's clock. With main
/// already at that head, a refresh re-derives the
/// row from `/commits/info` and repairs it in place.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_repairs_a_placeholder_head_row_without_moving_main() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let root_blob = repo.put_blob(b"root\n".to_vec()).unwrap();
    let root_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: root_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let root_head = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            root_manifest,
            "tester".to_string(),
            Some("root main".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    let head_blob = repo.put_blob(b"head\n".to_vec()).unwrap();
    let head_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "tracked.txt".to_string(),
            blob_hash: head_blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let squash = Commit::with_timestamp(
        "main".to_string(),
        Some(root_head),
        None,
        head_manifest,
        "zach".to_string(),
        Some("land feature".to_string()),
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_300, 185_316_000).unwrap(),
    )
    .unwrap();
    repo.store_commit(&Commit {
        author: "<remote>".to_string(),
        timestamp: chrono::Utc::now(),
        ..squash.clone()
    })
    .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &squash.hash).unwrap();
    assert!(repo
        .get_commit(&squash.hash)
        .unwrap()
        .unwrap()
        .verify_fields()
        .is_err());

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": squash.hash.to_string()
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [commit_info_json(&squash)],
            "trees": [],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fetched = fetch_parent_from_server_with_remote(
        &repo,
        "main",
        Some(&server.uri()),
        AncestryNeed::Complete,
    )
    .await
    .unwrap();

    assert_eq!(fetched.as_ref(), Some(&squash.hash));
    let repaired = repo.get_commit(&squash.hash).unwrap().unwrap();
    repaired.verify_fields().unwrap();
    assert_eq!(repaired.author, "zach");
    assert_eq!(repaired.timestamp, squash.timestamp);
    assert_eq!(repo.get_branch_head("main").unwrap(), Some(squash.hash));
}

/// Invariant 1, canonical path: with `/commits/info` shipping trees, the
/// synthesized main row carries the server's commit AND manifest hashes
/// verbatim, and file modes survive.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_stores_server_hashes_verbatim_via_commit_info_trees() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let content = b"#!/bin/sh\necho hi\n";
    let blob_hash = oak_core::hash_bytes(content);
    // Build the fixture in a scratch repo so the local repo starts
    // without the blob/trees (forcing the full fetch path).
    let scratch_dir = TempDir::new().unwrap();
    let scratch = SqliteRepository::open(&scratch_dir.path().join("s.db")).unwrap();
    let (root, wire_trees) = tree_fixture(
        &scratch,
        vec![ManifestEntry {
            path: "tool.sh".to_string(),
            blob_hash: blob_hash.clone(),
            mode: FileMode::Executable,
        }],
    );
    let parent = Hash("cd".repeat(32));
    let timestamp = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let files = vec![FileChange {
        path: "tool.sh".to_string(),
        change_type: oak_core::ChangeType::Added,
        old_blob_hash: None,
        new_blob_hash: Some(blob_hash.clone()),
        old_path: None,
        old_mode: None,
        new_mode: None,
    }];
    let head_commit = Commit::with_timestamp(
        "main".to_string(),
        Some(parent.clone()),
        None,
        root.clone(),
        "alice".to_string(),
        Some("squash".to_string()),
        files,
        timestamp,
    )
    .unwrap();
    let head = head_commit.hash.to_string();

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [{
                "hash": head,
                "branch_name": "main",
                "parent_hash": parent.to_string(),
                "manifest_hash": root.to_string(),
                "author": "alice",
                "message": "squash",
                "timestamp": timestamp.to_rfc3339(),
                "files": [{
                    "path": "tool.sh",
                    "change_type": "added",
                    "old_blob_hash": null,
                    "new_blob_hash": blob_hash.to_string()
                }]
            }],
            "trees": wire_trees
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(urlpath(format!("/api/oak/oak/raw/{head}/tool.sh")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content.to_vec()))
        .mount(&server)
        .await;

    let got = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
        .await
        .unwrap();
    assert_eq!(got.as_ref().map(|h| h.to_string()), Some(head.clone()));

    let commit = repo.get_commit(&Hash(head.clone())).unwrap().unwrap();
    assert_eq!(
        commit.manifest_hash, root,
        "manifest hash must be the server's, verbatim"
    );
    assert_eq!(commit.author, "alice");
    assert_eq!(commit.message.as_deref(), Some("squash"));
    assert_eq!(
        commit.parent_hash.as_ref().map(|h| h.to_string()),
        Some(parent.to_string())
    );
    assert_eq!(commit.files.len(), 1);
    assert_eq!(commit.files[0].path, "tool.sh");
    assert_eq!(commit.files[0].change_type, oak_core::ChangeType::Added);
    let manifest = repo.get_manifest(&root).unwrap().unwrap();
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(
        manifest.entries[0].mode,
        FileMode::Executable,
        "modes must survive the canonical ingestion path"
    );
    assert_eq!(
        repo.get_branch_head("main").unwrap().map(|h| h.to_string()),
        Some(head)
    );
}

/// A previously interrupted parent refresh can leave `main` with the head
/// commit and manifest present but some manifest blobs absent. Do not
/// trust that as "already fetched"; hydrate the missing blobs before sync
/// tries to merge/materialize from `main`.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_repairs_existing_head_with_missing_manifest_blobs() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let content = b"tree module\n";
    let blob_hash = oak_core::hash_bytes(content);
    let (root, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "core/src/tree.rs".to_string(),
            blob_hash: blob_hash.clone(),
            mode: FileMode::Regular,
        }],
    );
    let timestamp = chrono::DateTime::from_timestamp(1_700_000_100, 0).unwrap();
    let head_commit = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        root.clone(),
        "<remote>".to_string(),
        Some("main head".to_string()),
        Vec::new(),
        timestamp,
    )
    .unwrap();
    let head = head_commit.hash.to_string();
    repo.store_commit(&head_commit).unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &Hash(head.clone())).unwrap();
    assert!(
        !repo.has_blob(&blob_hash).unwrap(),
        "fixture must start with a torn local main snapshot"
    );

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [{
                "hash": head,
                "branch_name": "main",
                "parent_hash": null,
                "manifest_hash": root.to_string(),
                "author": "<remote>",
                "message": "main head",
                "timestamp": timestamp.to_rfc3339(),
                "files": []
            }],
            "trees": wire_trees
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(urlpath(format!("/api/oak/oak/raw/{head}/core/src/tree.rs")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content.to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let got = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
        .await
        .unwrap();

    assert_eq!(got.map(|h| h.to_string()), Some(head.clone()));
    assert!(
        repo.has_blob(&blob_hash).unwrap(),
        "missing parent blob must be repaired from the remote"
    );
    assert_eq!(
        repo.get_branch_head("main").unwrap().map(|h| h.to_string()),
        Some(head)
    );
}

/// Invariant 1: older servers without canonical tree objects cannot safely
/// hydrate `main`, because the legacy tree listing omits file modes and
/// would force a locally recomputed manifest hash.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_without_commit_info_trees_fails_closed() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let head: String = "cd".repeat(32);

    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": head
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [{
                "hash": head,
                "branch_name": "main",
                "parent_hash": null,
                "manifest_hash": "ab".repeat(32),
                "author": "<remote>",
                "message": "main head",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "files": []
            }],
            "trees": []
        })))
        .mount(&server)
        .await;

    let err = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
        .await
        .expect_err("missing canonical tree objects must fail closed");
    assert!(
        err.to_string().contains("canonical tree objects"),
        "unexpected error: {err}"
    );
    let marker = repo
        .get_metadata(MetadataKey::MainLastFetchIntegrityError)
        .unwrap()
        .unwrap();
    assert!(
        marker.contains("canonical tree objects"),
        "integrity marker should preserve the fetch failure, got {marker:?}"
    );
    assert!(repo.get_commit(&Hash(head)).unwrap().is_none());
    assert!(repo.get_branch_head("main").unwrap().is_none());
}

#[test]
fn files_for_remote_commit_diffs_when_parent_and_child_manifests_are_local() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let readme_blob = repo.put_blob(b"base\n".to_vec()).unwrap();
    let readme_entry = ManifestEntry {
        path: "README.md".to_string(),
        blob_hash: readme_blob,
        mode: FileMode::Regular,
    };
    let parent_manifest = repo.put_manifest(vec![readme_entry.clone()]).unwrap();
    let parent = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            parent_manifest,
            "tester".to_string(),
            Some("base".to_string()),
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();

    let feature_blob = repo.put_blob(b"feature\n".to_vec()).unwrap();
    let feature_entry = ManifestEntry {
        path: "feature.txt".to_string(),
        blob_hash: feature_blob.clone(),
        mode: FileMode::Regular,
    };
    let child_manifest = repo
        .put_manifest(vec![readme_entry, feature_entry])
        .unwrap();

    let files = files_for_remote_commit(&repo, Some(&parent), &child_manifest).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "feature.txt");
    assert_eq!(files[0].change_type, oak_core::ChangeType::Added);
    assert_eq!(files[0].old_blob_hash, None);
    assert_eq!(files[0].new_blob_hash, Some(feature_blob));
}

#[test]
fn files_for_remote_commit_returns_empty_when_parent_is_not_local() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let blob = repo.put_blob(b"content\n".to_vec()).unwrap();
    let manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "file.txt".to_string(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let missing_parent = Hash("12".repeat(32));

    let files = files_for_remote_commit(&repo, Some(&missing_parent), &manifest).unwrap();
    assert!(
        files.is_empty(),
        "without the parent manifest, do not invent a whole-tree diff"
    );
}

/// The reconcile swap, pure-local: branch heads sitting on a synthetic
/// main commit (same manifest, different hash) are repointed to the
/// canonical hash; the synthetic row itself is kept.
#[test]
fn reconcile_synthetic_main_repoints_content_equal_heads() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let blob = repo.put_blob(b"hello\n".to_vec()).unwrap();
    let manifest_hash = repo
        .put_manifest(vec![ManifestEntry {
            path: "hello.txt".to_string(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    // Synthetic: locally minted hash for main's snapshot.
    let synthetic = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            manifest_hash.clone(),
            "local".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    // Canonical: the server's row for the same snapshot.
    let canonical = Hash("ef".repeat(32));
    repo.store_commit(&Commit {
        hash: canonical.clone(),
        branch_name: "main".to_string(),
        parent_hash: None,
        merge_parent_hash: None,
        manifest_hash,
        author: "<remote>".to_string(),
        message: None,
        timestamp: chrono::Utc::now(),
        files: Vec::new(),
    })
    .unwrap();

    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &synthetic).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "feature".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("feature", &synthetic).unwrap();
    repo.set_head(&synthetic).unwrap();

    let mut repointed = reconcile_synthetic_main(&repo, &canonical).unwrap();
    repointed.sort();
    assert_eq!(repointed, vec!["feature".to_string(), "main".to_string()]);
    assert_eq!(
        repo.get_branch_head("main").unwrap(),
        Some(canonical.clone())
    );
    assert_eq!(
        repo.get_branch_head("feature").unwrap(),
        Some(canonical.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(canonical));
    assert!(
        repo.get_commit(&synthetic).unwrap().is_some(),
        "synthetic rows are kept — commits are never deleted"
    );
}

/// A branch with its own (different-manifest) head is never touched by
/// the swap.
#[test]
fn reconcile_synthetic_main_leaves_real_branch_work_alone() {
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

    let blob = repo.put_blob(b"work\n".to_vec()).unwrap();
    let work_manifest = repo
        .put_manifest(vec![ManifestEntry {
            path: "work.txt".to_string(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }])
        .unwrap();
    let work_tip = repo
        .put_commit(
            "feature".to_string(),
            None,
            None,
            work_manifest,
            "dev".to_string(),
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
    repo.set_branch_head("feature", &work_tip).unwrap();

    let canonical = Hash("ef".repeat(32));
    let empty_manifest = repo.put_manifest(Vec::new()).unwrap();
    repo.store_commit(&Commit {
        hash: canonical.clone(),
        branch_name: "main".to_string(),
        parent_hash: None,
        merge_parent_hash: None,
        manifest_hash: empty_manifest,
        author: "<remote>".to_string(),
        message: None,
        timestamp: chrono::Utc::now(),
        files: Vec::new(),
    })
    .unwrap();

    let repointed = reconcile_synthetic_main(&repo, &canonical).unwrap();
    assert!(repointed.is_empty());
    assert_eq!(repo.get_branch_head("feature").unwrap(), Some(work_tip));
}

/// End-to-end swap through `fetch_parent_from_server`: a branch seeded
/// at a synthetic local main lands on the canonical hash once the
/// server's head (same content) is fetched.
#[tokio::test(flavor = "current_thread")]
async fn fetch_parent_repoints_branches_off_synthetic_main() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());

    let blob_content = b"shared\n";
    let blob = repo.put_blob(blob_content.to_vec()).unwrap();
    let (root, wire_trees) = tree_fixture(
        &repo,
        vec![ManifestEntry {
            path: "shared.txt".to_string(),
            blob_hash: blob,
            mode: FileMode::Regular,
        }],
    );
    // Synthetic local identity for main's snapshot, with a branch on it.
    let synthetic = repo
        .put_commit(
            "main".to_string(),
            None,
            None,
            root.clone(),
            "local".to_string(),
            None,
            chrono::Utc::now(),
            Vec::new(),
        )
        .unwrap();
    repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
        .unwrap();
    repo.set_branch_head("main", &synthetic).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "fresh".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("fresh", &synthetic).unwrap();

    let timestamp = chrono::DateTime::from_timestamp(1_700_000_200, 0).unwrap();
    let canonical_commit = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        root.clone(),
        "<remote>".to_string(),
        None,
        Vec::new(),
        timestamp,
    )
    .unwrap();
    let canonical = canonical_commit.hash.to_string();
    Mock::given(method("GET"))
        .and(urlpath("/api/oak/oak"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "head": canonical
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "commits": [{
                "hash": canonical,
                "branch_name": "main",
                "parent_hash": null,
                "manifest_hash": root.to_string(),
                "author": "<remote>",
                "timestamp": timestamp.to_rfc3339(),
                "files": []
            }],
            "trees": wire_trees
        })))
        .mount(&server)
        .await;

    let got = fetch_parent_from_server(&repo, "main", AncestryNeed::Complete)
        .await
        .unwrap();
    assert_eq!(got.map(|h| h.to_string()), Some(canonical.clone()));
    assert_eq!(
        repo.get_branch_head("main").unwrap().map(|h| h.to_string()),
        Some(canonical.clone()),
        "main repointed to the canonical hash"
    );
    assert_eq!(
        repo.get_branch_head("fresh")
            .unwrap()
            .map(|h| h.to_string()),
        Some(canonical),
        "branch seeded at the synthetic main follows the swap"
    );
    assert!(
        repo.get_commit(&synthetic).unwrap().is_some(),
        "synthetic row kept"
    );
}

/// QA-L9-A F3: `complete_reparent` materializes before it publishes the
/// ref. When materialization fails (standing in for a crash mid-write),
/// the branch still points at the old tip — never at a re-parent commit
/// the worktree did not reach.
#[test]
fn complete_sync_keeps_head_and_worktree_when_materialization_is_blocked() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://127.0.0.1:9");
    let old_tip = seed_empty_topic_at_old_main(&repo, temp.path());
    let old_root = repo.get_commit(&old_tip).unwrap().unwrap().manifest_hash;
    let mut entries = repo.get_manifest(&old_root).unwrap().unwrap().entries;
    let blob = repo.put_blob(b"new".to_vec()).unwrap();
    entries.extend([
        ManifestEntry {
            path: "a-new".into(),
            blob_hash: blob.clone(),
            mode: FileMode::Regular,
        },
        ManifestEntry {
            path: "z-obstruction".into(),
            blob_hash: blob,
            mode: FileMode::Regular,
        },
    ]);
    fs::create_dir(temp.path().join("z-obstruction")).unwrap();
    fs::write(temp.path().join("z-obstruction/scratch"), b"keep").unwrap();
    let merged = MergedTree::from_entries(&repo, &entries).unwrap();
    let lock = WorkdirLock::acquire(&temp.path().join(".oak")).unwrap();
    assert!(complete_sync(
        &lock,
        &repo,
        temp.path(),
        "topic",
        "main",
        Some(old_tip.clone()),
        Some(old_tip.clone()),
        &merged,
        SyncWorktree::Diff(&old_root)
    )
    .is_err());
    assert_eq!(repo.get_head().unwrap(), Some(old_tip.clone()));
    assert_eq!(repo.get_branch_head("topic").unwrap(), Some(old_tip));
    assert!(!temp.path().join("a-new").exists());
    assert_eq!(fs::read(temp.path().join("tracked.txt")).unwrap(), b"old\n");
    assert_eq!(
        fs::read(temp.path().join("z-obstruction/scratch")).unwrap(),
        b"keep"
    );
}

#[test]
fn complete_reparent_publishes_ref_only_after_materialization() {
    let temp = TempDir::new().unwrap();
    let repo = open_linked_worktree_repo(&temp, "http://127.0.0.1:9");
    let old_tip = seed_empty_topic_at_old_main(&repo, temp.path());
    let seed_root = repo.get_commit(&old_tip).unwrap().unwrap().manifest_hash;
    // A merged entry whose blob is not local: materialization errors.
    let absent = Hash("cd".repeat(32));
    let merged = MergedTree::from_entries(
        &repo,
        &[ManifestEntry {
            path: "remote.txt".to_string(),
            blob_hash: absent,
            mode: FileMode::Regular,
        }],
    )
    .unwrap();
    let plan = ReparentPlan {
        seed: old_tip.clone(),
        seed_root: seed_root.clone(),
        seed_branch_name: "main".to_string(),
        old_tip: old_tip.clone(),
        old_tip_root: seed_root,
        merge: merge_tree::TreeMerge {
            merged,
            conflict_paths: Vec::new(),
            binary_conflict_paths: Vec::new(),
            unmarked: Default::default(),
            kept_both: Vec::new(),
        },
    };
    let lock = WorkdirLock::acquire(&temp.path().join(".oak")).unwrap();
    crate::output::begin_capture();
    let result = complete_reparent(Some(&lock), &repo, temp.path(), "topic", &plan, true);
    crate::output::end_capture();
    assert!(result.is_err(), "missing content must fail the reparent");
    assert_eq!(
        repo.get_branch_head("topic").unwrap(),
        Some(old_tip.clone())
    );
    assert_eq!(repo.get_head().unwrap(), Some(old_tip));
}

/// A pull at a long history follows it only down to what an earlier one
/// already followed to the start.
#[test]
fn looking_for_missing_history_stops_at_what_is_known_to_be_complete() {
    use super::parent_fetch::local_ancestry_has_missing_edges;
    let commit = |parent: Option<&Hash>, merged: Option<&Hash>, minute: i64| {
        oak_core::Commit::with_timestamp(
            "main".into(),
            parent.cloned(),
            merged.cloned(),
            oak_core::Tree::empty_hash(),
            "test".into(),
            None,
            vec![],
            chrono::DateTime::UNIX_EPOCH + chrono::Duration::minutes(minute),
        )
        .unwrap()
    };
    let temp = TempDir::new().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let absent = commit(None, None, 0);
    let mut line = vec![commit(Some(&absent.hash), None, 1)];
    for minute in 2..10 {
        line.push(commit(line.last().map(|c| &c.hash), None, minute));
    }
    // Merges a branch that started before the last commit known complete.
    let task = commit(Some(&line[4].hash), None, 20);
    let head = commit(line.last().map(|c| &c.hash), Some(&task.hash), 21);
    for commit in line.iter().chain([&task, &head]) {
        repo.store_commit(commit).unwrap();
    }
    let missing = |root: &Hash| local_ancestry_has_missing_edges(&repo, [Some(root.clone())]);
    assert!(missing(&head.hash).unwrap());
    assert_eq!(
        repo.get_metadata(MetadataKey::CompleteHistoryHead).unwrap(),
        None
    );

    // As if an earlier walk had found everything: this one can't tell that
    // the first commit is gone, since it no longer goes there.
    repo.set_metadata(
        MetadataKey::CompleteHistoryHead,
        line.last().unwrap().hash.as_str(),
    )
    .unwrap();
    assert!(!missing(&head.hash).unwrap());
    assert_eq!(
        repo.get_metadata(MetadataKey::CompleteHistoryHead)
            .unwrap()
            .as_deref(),
        Some(head.hash.as_str())
    );

    // A gap that isn't behind it is still found.
    let gap = commit(Some(&head.hash), Some(&Hash("ab".repeat(32))), 22);
    repo.store_commit(&gap).unwrap();
    assert!(missing(&gap.hash).unwrap());
}

/// A `commits/info` server that answers `honest`ly, after another command
/// stored the commits asked for in `db`, or fails from request `fails_at` on.
struct MeddlingCommitInfo {
    honest: HonestCommitInfo,
    db: Option<std::path::PathBuf>,
    fails_at: usize,
    requests: std::sync::atomic::AtomicUsize,
}

impl wiremock::Respond for MeddlingCommitInfo {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let earlier = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if earlier >= self.fails_at {
            return ResponseTemplate::new(503);
        }
        if let Some(db) = &self.db {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let other = SqliteRepository::open(db).unwrap();
            for hash in body["hashes"].as_array().unwrap() {
                let commit = &self.honest.commits[hash.as_str().unwrap()];
                other.store_commit(commit).unwrap();
            }
        }
        self.honest.respond(request)
    }
}

async fn backfill_from(repo: &SqliteRepository, server: &MockServer, root: &Hash) -> Result<bool> {
    backfill_parent_ancestor_chain(
        repo,
        &crate::http::api_client(),
        &server.uri(),
        "oak",
        "oak",
        vec![Some(root.clone())],
        None,
    )
    .await
    .map(|report| !report.incomplete)
}

fn honest(commits: &[Commit]) -> HonestCommitInfo {
    HonestCommitInfo {
        commits: commits
            .iter()
            .map(|commit| (commit.hash.to_string(), commit.clone()))
            .collect(),
        refuse_walk: true,
    }
}

fn complete_history_head(repo: &SqliteRepository) -> Option<String> {
    repo.get_metadata(MetadataKey::CompleteHistoryHead)
        .unwrap()
        .filter(|head| !head.is_empty())
}

/// Another command stores a commit between this one finding it missing and
/// the answer arriving, and stops there. Its parents are still looked for.
#[tokio::test(flavor = "current_thread")]
async fn a_commit_stored_meanwhile_still_has_its_parents_fetched() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let main = main_chain(None, &Manifest::empty().hash, 6, "remote");
    let head = &main.last().unwrap().hash;
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(MeddlingCommitInfo {
            honest: honest(&main),
            db: Some(temp.path().join("oak.db")),
            fails_at: usize::MAX,
            requests: Default::default(),
        })
        .mount(&server)
        .await;
    assert!(backfill_from(&repo, &server, head).await.unwrap());
    for commit in &main {
        assert!(repo.has_commit(&commit.hash).unwrap());
    }
    assert_eq!(complete_history_head(&repo), Some(head.to_string()));
}

/// A backfill that stops part-way doesn't claim the history is complete, and
/// the next one goes on from there.
#[tokio::test(flavor = "current_thread")]
async fn an_interrupted_backfill_is_finished_by_the_next_one() {
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    let main = main_chain(None, &Manifest::empty().hash, 6, "remote");
    let head = &main.last().unwrap().hash;
    let failing = Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(MeddlingCommitInfo {
            honest: honest(&main),
            db: None,
            // A refused walk and the request in its place, then one by hash.
            fails_at: 3,
            requests: Default::default(),
        })
        .mount_as_scoped(&server)
        .await;
    assert!(backfill_from(&repo, &server, head).await.is_err());
    drop(failing);
    assert!(repo.has_commit(head).unwrap());
    assert!(!repo.has_commit(&main[0].hash).unwrap());
    assert_eq!(complete_history_head(&repo), None);

    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(honest(&main))
        .mount(&server)
        .await;
    assert!(backfill_from(&repo, &server, head).await.unwrap());
    assert!(repo.has_commit(&main[0].hash).unwrap());
    assert_eq!(complete_history_head(&repo), Some(head.to_string()));
}

/// History recorded as complete over a gap doesn't stay that way: whoever
/// meets the gap clears the record, and the next pull fills it.
#[tokio::test(flavor = "current_thread")]
async fn a_gap_in_history_recorded_as_complete_is_repaired() {
    use super::parent_fetch::local_ancestry_has_missing_edges;
    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let repo = open_linked_repo(&temp, &server.uri());
    // A minute apart: the record is followed back only as far as is asked.
    let mut main: Vec<Commit> = Vec::new();
    for minute in 0..6 {
        let commit = Commit::with_timestamp(
            "main".into(),
            main.last().map(|commit| commit.hash.clone()),
            None,
            Manifest::empty().hash,
            "tester".into(),
            None,
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_000 + 60 * minute, 0).unwrap(),
        )
        .unwrap();
        main.push(commit);
    }
    let head = &main.last().unwrap().hash;
    for commit in main.iter().filter(|commit| commit.hash != main[2].hash) {
        repo.store_commit(commit).unwrap();
    }
    let record = || {
        repo.set_metadata(MetadataKey::CompleteHistoryHead, head.as_str())
            .unwrap()
    };
    record();
    assert!(!local_ancestry_has_missing_edges(&repo, [Some(head.clone())]).unwrap());
    // What `oak status` and a merge read when there is no quick answer.
    crate::commands::merge::certify_common_ancestor(&repo, head, &Hash("ab".repeat(32))).unwrap();
    assert_eq!(complete_history_head(&repo), None);
    assert!(local_ancestry_has_missing_edges(&repo, [Some(head.clone())]).unwrap());

    // A pull that needs an old commit finds the gap on the way to it.
    record();
    let old = Commit::with_timestamp(
        "topic".into(),
        Some(main[0].hash.clone()),
        None,
        Manifest::empty().hash,
        "tester".into(),
        None,
        Vec::new(),
        main[0].timestamp - chrono::Duration::minutes(1),
    )
    .unwrap();
    repo.store_commit(&old).unwrap();
    Mock::given(method("POST"))
        .and(urlpath("/api/oak/oak/commits/info"))
        .respond_with(honest(&main))
        .mount(&server)
        .await;
    let complete = backfill_parent_ancestor_chain(
        &repo,
        &crate::http::api_client(),
        &server.uri(),
        "oak",
        "oak",
        vec![Some(head.clone()), Some(old.hash.clone())],
        None,
    )
    .await
    .unwrap();
    assert!(!complete.incomplete);
    assert!(repo.has_commit(&main[2].hash).unwrap());
    assert_eq!(complete_history_head(&repo), Some(head.to_string()));
}
