//! Helpers more than one test file uses.

use std::fs;
use std::path::Path;
use std::process::Output;

use oak_core::{FileMode, Hash, ManifestEntry, Repository, SqliteRepository};

/// Helper: open the repo at the given path
pub(crate) fn open_repo(dir: &Path) -> SqliteRepository {
    SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap()
}

/// Helper: write a file relative to the directory
pub(crate) fn write_file(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

pub(crate) fn commit(
    repo: &SqliteRepository,
    branch: &str,
    parent: Option<&Hash>,
    entries: Vec<ManifestEntry>,
) -> Hash {
    let root = repo.put_manifest(entries).unwrap();
    let hash = repo
        .put_commit(
            branch.to_string(),
            parent.cloned(),
            None,
            root,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head(branch, &hash).unwrap();
    hash
}

pub(crate) fn entry(path: &str, blob: &Hash) -> ManifestEntry {
    ManifestEntry {
        path: path.to_string(),
        blob_hash: blob.clone(),
        mode: FileMode::Regular,
    }
}

pub(crate) fn blob(repo: &SqliteRepository, content: &str) -> Hash {
    repo.put_blob(content.as_bytes().to_vec()).unwrap()
}

/// Replace (or add) `path` in `entries`.
pub(crate) fn with(entries: &[ManifestEntry], path: &str, blob: &Hash) -> Vec<ManifestEntry> {
    let mut out: Vec<ManifestEntry> = entries.iter().filter(|e| e.path != path).cloned().collect();
    out.push(entry(path, blob));
    out
}

pub(crate) fn without(entries: &[ManifestEntry], path: &str) -> Vec<ManifestEntry> {
    entries.iter().filter(|e| e.path != path).cloned().collect()
}

pub(crate) fn delete_rows(dir: &Path, table: &str, hashes: &[Hash]) {
    let db = rusqlite::Connection::open(dir.join(".oak/oak.db")).unwrap();
    for hash in hashes {
        let deleted = db
            .execute(
                &format!("DELETE FROM {table} WHERE hash = ?1"),
                [hash.as_str()],
            )
            .unwrap();
        assert_eq!(deleted, 1, "{table} row {hash} should exist");
    }
}

/// Point the checkout at `feature`'s head and write its tree to disk.
pub(crate) fn check_out_feature(dir: &Path, repo: &SqliteRepository) {
    let head = repo.get_branch_head("feature").unwrap().unwrap();
    repo.set_head(&head).unwrap();
    let root = repo.get_commit(&head).unwrap().unwrap().manifest_hash;
    let manifest = repo.get_manifest(&root).unwrap().unwrap();
    let lock = oak_cli::workdir_lock::WorkdirLock::acquire(&dir.join(".oak")).unwrap();
    oak_cli::commands::switch::update_working_dir(&lock, dir, repo, &manifest).unwrap();
}

pub(crate) fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub(crate) fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub(crate) fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
