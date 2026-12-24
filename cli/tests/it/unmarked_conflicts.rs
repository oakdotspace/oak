//! Conflicts `oak pull` can't show with markers: binaries, symlinks, files
//! one side deleted, modes. Each needs a decision before the pull finishes.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use oak_core::{FileMode, ManifestEntry, Repository, SqliteRepository};
use serde_json::Value;
use tempfile::TempDir;

type Files = Vec<(&'static str, FileMode, &'static [u8])>;

const FILE: FileMode = FileMode::Regular;
const EXEC: FileMode = FileMode::Executable;

/// A pull of `dev` into `feature`, paused on the conflicts between them.
async fn paused(base: Files, ours: Files, theirs: Files) -> TempDir {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".oak")).unwrap();
    let repo = open(temp.path());
    for (name, parent) in [("dev", None), ("feature", Some("main"))] {
        let parent = parent.map(str::to_string);
        repo.store_branch(&oak_core::Branch::new(name.to_string(), None, parent))
            .unwrap();
    }
    repo.set_current_branch("feature").unwrap();
    let commit = |branch: &str, parent: Option<&oak_core::Hash>, files: &Files| {
        let entries = files
            .iter()
            .map(|(path, mode, content)| ManifestEntry {
                path: path.to_string(),
                blob_hash: repo.put_blob(content.to_vec()).unwrap(),
                mode: *mode,
            })
            .collect();
        let root = repo.put_manifest(entries).unwrap();
        let head = repo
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
        repo.set_branch_head(branch, &head).unwrap();
        head
    };
    let start = commit("dev", None, &base);
    let head = commit("feature", Some(&start), &ours);
    commit("dev", Some(&start), &theirs);
    repo.set_head(&head).unwrap();
    {
        let lock = oak_cli::workdir_lock::WorkdirLock::acquire(&temp.path().join(".oak")).unwrap();
        let root = repo.get_commit(&head).unwrap().unwrap().manifest_hash;
        let manifest = repo.get_manifest(&root).unwrap().unwrap();
        oak_cli::commands::switch::update_working_dir(&lock, temp.path(), &repo, &manifest)
            .unwrap();
    }
    drop(repo);
    let err = oak_cli::commands::sync::sync_from_local_branch(temp.path(), "dev")
        .await
        .unwrap_err();
    assert!(matches!(err, oak_core::OakError::MergeConflict(_)), "{err}");
    temp
}

fn open(dir: &Path) -> SqliteRepository {
    SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap()
}

fn oak(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_REMOTE", "http://127.0.0.1:9")
        .env("USER", "tester")
        .env_remove("OAK_API_KEY")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn json(dir: &Path, code: i32, args: &[&str]) -> Value {
    let out = oak(dir, args);
    assert_eq!(out.status.code(), Some(code), "oak {args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The branch's committed files, each `mode:content`.
fn committed(dir: &Path) -> Vec<(String, String)> {
    let repo = open(dir);
    let head = repo.get_branch_head("feature").unwrap().unwrap();
    let root = repo.get_commit(&head).unwrap().unwrap().manifest_hash;
    let entries = repo.get_manifest(&root).unwrap().unwrap().entries;
    entries
        .into_iter()
        .map(|e| {
            let content = repo.get_blob(&e.blob_hash).unwrap().unwrap().content;
            let text = String::from_utf8(content).unwrap();
            (e.path, format!("{:?}:{text}", e.mode))
        })
        .collect()
}

fn expected(files: Files) -> Vec<(String, String)> {
    let mut files: Vec<_> = files
        .into_iter()
        .map(|(path, mode, content)| {
            let text = String::from_utf8(content.to_vec()).unwrap();
            (path.to_string(), format!("{mode:?}:{text}"))
        })
        .collect();
    files.sort();
    files
}

fn base() -> Files {
    let mut files: Files = vec![
        ("img.bin", FILE, b"\0base"),
        ("main dropped/it.txt", FILE, b"base\n"),
        ("we-dropped-it.txt", FILE, b"base\n"),
    ];
    if cfg!(unix) {
        files.push(("link", FileMode::Symlink, b"base"));
    }
    files
}

/// A deleted file whose text has a line like a marker: it is the file's own.
fn ours() -> Files {
    let mut files: Files = vec![
        ("img.bin", FILE, b"\0ours"),
        ("main dropped/it.txt", FILE, b"Title\n=======\nours\n"),
    ];
    if cfg!(unix) {
        files.push(("link", FileMode::Symlink, b"ours"));
        files.push(("tool.sh", EXEC, b"same\n"));
    }
    files
}

fn theirs() -> Files {
    let mut files: Files = vec![
        ("img.bin", FILE, b"\0theirs"),
        ("we-dropped-it.txt", FILE, b"theirs\n"),
    ];
    if cfg!(unix) {
        files.push(("link", FileMode::Symlink, b"theirs"));
        files.push(("tool.sh", FILE, b"same\n"));
    }
    files
}

#[tokio::test(flavor = "current_thread")]
async fn continue_refuses_until_every_conflict_is_decided() {
    let temp = paused(base(), ours(), theirs()).await;
    let dir = temp.path();
    let shown = json(dir, 0, &["conflict", "show", "--json"]);
    let conflicts = shown["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), if cfg!(unix) { 5 } else { 3 }, "{shown}");

    for (left, conflict) in conflicts.iter().enumerate() {
        assert_eq!(conflict["needs_decision"], true, "{conflict}");
        for args in [
            &["pull", "--continue", "--json"][..],
            &["pull", "--continue", "--allow-markers", "--json"],
        ] {
            let refused = json(dir, 5, args);
            assert_eq!(refused["error"]["code"], "conflict_undecided");
            let message = refused["error"]["message"].as_str().unwrap();
            for (at, other) in conflicts.iter().enumerate() {
                for choice in other["choices"].as_array().unwrap() {
                    let named = message.contains(choice.as_str().unwrap());
                    assert_eq!(named, at >= left, "{choice} in {message}");
                }
            }
        }
        let path = conflict["path"].as_str().unwrap();
        json(dir, 0, &["conflict", "resolved", path, "--json"]);
    }
    json(dir, 0, &["pull", "--continue", "--json"]);
}

#[tokio::test(flavor = "current_thread")]
async fn either_side_can_be_taken_with_the_printed_commands() {
    for (side, files) in [("--ours", ours()), ("--theirs", theirs())] {
        let temp = paused(base(), ours(), theirs()).await;
        let dir = temp.path();
        fs::create_dir(dir.join("elsewhere")).unwrap();
        let shown = json(dir, 0, &["conflict", "show", "--json"]);
        for conflict in shown["conflicts"].as_array().unwrap() {
            // Taken twice: a decision can be changed.
            for side in ["--theirs", "--ours", side] {
                let choices = conflict["choices"].as_array().unwrap();
                let line = choices
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|line| line.ends_with(side))
                    .unwrap();
                let words = oak_cli::contract::split_command_line(line).unwrap();
                let args: Vec<&str> = words.iter().skip(1).map(String::as_str).collect();
                let out = oak(&dir.join("elsewhere"), &args);
                assert!(out.status.success(), "{line}: {out:?}");
            }
        }
        json(dir, 0, &["pull", "--continue", "--json"]);
        assert_eq!(committed(dir), expected(files), "{side}");
        let status = json(dir, 0, &["status", "--json"]);
        assert_eq!(
            status["working_changes"]["changes"],
            serde_json::json!([]),
            "{side}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn what_is_on_disk_can_be_the_resolution() {
    let temp = paused(base(), ours(), theirs()).await;
    let dir = temp.path();
    fs::write(dir.join("img.bin"), b"\0both").unwrap();
    fs::remove_file(dir.join("we-dropped-it.txt")).unwrap();
    // `oak restore` picks the branch's side.
    fs::write(dir.join("main dropped/it.txt"), "edited\n").unwrap();
    let restored = oak(dir, &["restore", "main dropped/it.txt", "-f"]);
    assert!(restored.status.success(), "{restored:?}");
    for path in ["img.bin", "we-dropped-it.txt", "link", "tool.sh"] {
        if cfg!(unix) || path.contains(".b") || path.contains(".txt") {
            json(dir, 0, &["conflict", "resolved", path, "--json"]);
        }
    }
    json(dir, 0, &["pull", "--continue", "--json"]);
    let mut files = ours();
    files[0].2 = b"\0both";
    assert_eq!(committed(dir), expected(files));
}

#[tokio::test(flavor = "current_thread")]
async fn abort_puts_back_the_branch_after_a_side_was_taken() {
    let temp = paused(base(), ours(), theirs()).await;
    let dir = temp.path();
    for path in ["img.bin", "main dropped/it.txt", "we-dropped-it.txt"] {
        json(dir, 0, &["conflict", "take", path, "--theirs", "--json"]);
    }
    json(dir, 0, &["pull", "--abort", "--json"]);
    let status = json(dir, 0, &["status", "--json"]);
    assert_eq!(status["working_changes"]["changes"], serde_json::json!([]));
    assert_eq!(fs::read(dir.join("img.bin")).unwrap(), b"\0ours");
}

/// A pull paused by an older version did not record which conflicts have no
/// markers.
#[tokio::test(flavor = "current_thread")]
async fn a_pull_paused_by_an_older_version_needs_the_same_decisions() {
    let mut mixed = (base(), ours(), theirs());
    mixed.0.push(("text.txt", FILE, b"base\n"));
    mixed.1.push(("text.txt", FILE, b"ours\n"));
    mixed.2.push(("text.txt", FILE, b"theirs\n"));
    let temp = paused(mixed.0, mixed.1, mixed.2).await;
    let dir = temp.path();
    let path = dir.join(".oak/SYNC_STATE");
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for field in ["unmarked", "decided"] {
        state.as_object_mut().unwrap().remove(field).unwrap();
    }
    fs::write(&path, state.to_string()).unwrap();

    fs::write(dir.join("text.txt"), "both\n").unwrap();
    let refused = json(dir, 5, &["pull", "--continue", "--json"]);
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("img.bin"), "{message}");
    assert!(!message.contains("text.txt"), "{message}");
    json(
        dir,
        0,
        &["conflict", "take", "img.bin", "--theirs", "--json"],
    );
    let left = json(dir, 5, &["pull", "--continue", "--json"]);
    assert!(!left["error"]["message"]
        .as_str()
        .unwrap()
        .contains("img.bin"));
}

/// `a` is a file on one side and a folder on the other. The whole of it is
/// one conflict, and either side, or what is on disk, can be the result.
#[tokio::test(flavor = "current_thread")]
async fn a_file_against_a_folder_is_a_conflict_to_decide() {
    let file: Files = vec![("a", FILE, b"file\n"), ("k", FILE, b"k\n")];
    let folder: Files = vec![
        ("a/deep/y", FILE, b"y\n"),
        ("a/x", FILE, b"x edited\n"),
        ("k", FILE, b"k\n"),
    ];
    let bases: [Files; 3] = [
        vec![("k", FILE, b"k\n")],
        vec![("a", FILE, b"base\n"), ("k", FILE, b"k\n")],
        vec![("a/x", FILE, b"x\n"), ("k", FILE, b"k\n")],
    ];
    for base in bases {
        for (ours, theirs) in [(&file, &folder), (&folder, &file)] {
            let temp = paused(base.clone(), ours.clone(), theirs.clone()).await;
            let dir = temp.path();
            let shown = json(dir, 0, &["conflict", "show", "--json"]);
            assert_eq!(shown["conflict_paths"], serde_json::json!(["a"]));
            assert_eq!(shown["conflicts"][0]["conflict_kind"], "file_or_folder");
            json(dir, 5, &["pull", "--continue", "--json"]);

            // Back and forth, then back out: nothing of theirs stays.
            for side in ["--theirs", "--ours", "--theirs"] {
                json(dir, 0, &["conflict", "take", "a", side, "--json"]);
            }
            json(dir, 0, &["pull", "--abort", "--json"]);
            let status = json(dir, 0, &["status", "--json"]);
            assert_eq!(status["working_changes"]["changes"], serde_json::json!([]));

            for (side, files) in [("--ours", ours), ("--theirs", theirs)] {
                let temp = paused(base.clone(), ours.clone(), theirs.clone()).await;
                let dir = temp.path();
                json(dir, 0, &["conflict", "take", "a", side, "--json"]);
                json(dir, 0, &["pull", "--continue", "--json"]);
                assert_eq!(committed(dir), expected(files.clone()), "{side}");
                let status = json(dir, 0, &["status", "--json"]);
                assert_eq!(status["working_changes"]["changes"], serde_json::json!([]));
            }
        }
    }

    // By hand, keeping both: the folder, with the file inside it.
    let temp = paused(vec![("k", FILE, b"k\n")], file, folder.clone()).await;
    let dir = temp.path();
    json(dir, 0, &["conflict", "take", "a", "--theirs", "--json"]);
    fs::write(dir.join("a/mod"), "file\n").unwrap();
    // Taking the file again would lose the file only the user knows about.
    let refused = json(dir, 1, &["conflict", "take", "a", "--ours", "--json"]);
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("a/mod"), "{message}");
    json(dir, 0, &["conflict", "resolved", "a", "--json"]);
    json(dir, 0, &["pull", "--continue", "--json"]);
    let mut both = folder;
    both.push(("a/mod", FILE, b"file\n"));
    assert_eq!(committed(dir), expected(both));
}
