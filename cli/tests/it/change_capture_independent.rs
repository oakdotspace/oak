// Shares `change_capture.rs`'s fixture and helpers (it used to
// `include!` the whole file, which ran every one of its tests again here).
use super::change_capture::*;
use oak_core::{FileMode, ManifestEntry, Repository, SqliteRepository};

#[test]
fn independent_capture_never_certifies_wrong_existing_blob_bytes() {
    let (dir, _) = fixture();
    let captured_hash = oak_core::hash_bytes(b"captured bytes\n");
    let repo = SqliteRepository::open(&dir.path().join(".oak/oak.db")).unwrap();
    repo.store_blob(&oak_core::Blob {
        hash: captured_hash.clone(),
        content: b"wrong bytes".to_vec(),
        size: 11,
    })
    .unwrap();
    drop(repo);
    let (output, _) = capture(dir.path(), &[]);
    if output.status.success() {
        let repo = SqliteRepository::open(&dir.path().join(".oak/oak.db")).unwrap();
        assert_eq!(
            repo.get_blob(&captured_hash).unwrap().unwrap().content,
            b"captured bytes\n",
            "receipt certified bytes that were not persisted"
        );
    }
}

#[test]
fn independent_rejects_changes_outside_declared_scope() {
    let result = oak_core::Manifest::new(vec![ManifestEntry {
        path: "b".into(),
        blob_hash: oak_core::hash_bytes(b"b"),
        mode: FileMode::Regular,
    }]);
    let rejected: Vec<_> = [vec![], vec!["a".into()]]
        .into_iter()
        .map(|paths| {
            oak_core::CanonicalChangeSetV1::from_manifests(
                &oak_core::Manifest::empty(),
                &result,
                oak_core::ChangeScopeV1::Paths { paths },
            )
            .is_err()
        })
        .collect();
    assert_eq!(
        rejected,
        vec![true, true],
        "certified changes outside declared scope"
    );
}

#[test]
fn independent_rename_does_not_delete_unselected_old_path() {
    let (dir, _) = fixture();
    std::fs::remove_file(dir.path().join("tracked.txt")).unwrap();
    std::fs::write(dir.path().join("new.txt"), b"base bytes\n").unwrap();
    let (output, receipt) = capture(dir.path(), &["new.txt"]);
    assert!(output.status.success(), "{receipt}");
    let changed_paths: Vec<_> = receipt["change_set"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap())
        .collect();
    assert_eq!(changed_paths, vec!["new.txt"]);
}

#[test]
fn independent_rejects_invalid_blob_identity() {
    let result = oak_core::Manifest::new(vec![ManifestEntry {
        path: "a".into(),
        blob_hash: oak_core::Hash("not-a-hash".into()),
        mode: FileMode::Regular,
    }]);
    assert!(
        oak_core::CanonicalChangeSetV1::from_manifests(
            &oak_core::Manifest::empty(),
            &result,
            oak_core::ChangeScopeV1::Full
        )
        .is_err(),
        "certified an invalid blob identity"
    );
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS fixture filesystem rejects non-UTF8 filename bytes before Oak runs"
)]
fn independent_rejects_unrepresentable_filename() {
    use std::os::unix::ffi::OsStringExt;
    let (dir, _) = fixture();
    let filename = std::ffi::OsString::from_vec(vec![b'f', 0xff]);
    std::fs::write(dir.path().join(filename), b"unrepresentable path bytes").unwrap();
    let (output, receipt) = capture(dir.path(), &[]);
    assert!(
        !output.status.success(),
        "certified lossy path {}",
        receipt["change_set"]["changes"]
    );
}

#[test]
fn independent_scoped_capture_does_not_persist_unselected_bytes() {
    let (dir, _) = fixture();
    let bytes = b"unselected unique bytes";
    std::fs::write(dir.path().join("unselected.txt"), bytes).unwrap();
    let (output, receipt) = capture(dir.path(), &["tracked.txt"]);
    assert!(output.status.success(), "{receipt}");
    let repo = SqliteRepository::open(&dir.path().join(".oak/oak.db")).unwrap();
    assert!(
        !repo.has_blob(&oak_core::hash_bytes(bytes)).unwrap(),
        "persisted outside requested scope"
    );
}
