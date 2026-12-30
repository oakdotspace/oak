//! `oak reset` and `oak restore` rewrite only the files found to differ, plus
//! any tracked file an untracked name could be another spelling of; `oak
//! status` remembers a file whose times changed but whose content didn't.
//! Both save work by visiting fewer files, so these tests pin down what must
//! still happen: every difference is undone, files that already match are left
//! alone, and a remembered file is never taken for unchanged once it is edited.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

fn oak(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(root)
        .env("USER", "discard-cache-test")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn success(root: &Path, args: &[&str]) -> Output {
    let out = oak(root, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    out
}

/// `oak status --json`'s working changes, as `(status, path)` pairs.
fn working_changes(root: &Path) -> Vec<(String, String)> {
    let out = success(root, &["status", "--json"]);
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut changes: Vec<(String, String)> = value["working_changes"]["changes"]
        .as_array()
        .unwrap_or_else(|| panic!("no working changes in {value}"))
        .iter()
        .map(|c| {
            (
                c["status"].as_str().unwrap().to_string(),
                c["path"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    changes.sort();
    changes
}

/// The names directly in `dir`, sorted, `.oak` left out.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".oak")
        .collect();
    names.sort();
    names
}

fn set_mtime(path: &Path, when: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

/// The stat-cache row's modification time for `path`, read straight from the
/// checkout's database.
fn cached_mtime_ns(root: &Path, path: &str) -> Option<i64> {
    let conn = rusqlite::Connection::open_with_flags(
        root.join(".oak/oak.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    conn.query_row(
        "SELECT mtime_ns FROM stat_cache WHERE path = ?1",
        [path],
        |row| row.get(0),
    )
    .ok()
}

fn mtime_ns(path: &Path) -> i64 {
    let meta = fs::metadata(path).unwrap();
    meta.mtime() * 1_000_000_000 + meta.mtime_nsec()
}

/// A file renamed by case alone, same content, is the shape the narrowed
/// discard could get wrong: the tracked spelling still stats (on a
/// case-insensitive file system it is the same entry), so it isn't found to
/// differ, while the new spelling is untracked and gets deleted, taking the
/// tracked file's only copy with it. Both commands must bring the tracked
/// spelling back, delete the untracked files, and leave matching files
/// untouched. The assertions hold on a case-sensitive file system too, where
/// the two spellings are two files.
#[test]
fn discard_brings_back_a_file_renamed_by_case_and_leaves_matching_files_alone() {
    for command in ["reset", "restore"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        success(root, &["init"]);
        fs::write(root.join("Notes.txt"), b"notes\n").unwrap();
        fs::write(root.join("edited.txt"), b"before\n").unwrap();
        fs::write(root.join("keep.txt"), b"keep\n").unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/Main.rs"), b"fn main() {}\n").unwrap();
        success(root, &["commit"]);
        let keep_inode = fs::metadata(root.join("keep.txt")).unwrap().ino();
        let keep_mtime = mtime_ns(&root.join("keep.txt"));

        fs::rename(root.join("Notes.txt"), root.join("notes.tmp")).unwrap();
        fs::rename(root.join("notes.tmp"), root.join("notes.txt")).unwrap();
        fs::rename(root.join("src/Main.rs"), root.join("src/main.tmp")).unwrap();
        fs::rename(root.join("src/main.tmp"), root.join("src/MAIN.rs")).unwrap();
        fs::write(root.join("edited.txt"), b"after\n").unwrap();
        fs::create_dir(root.join("scratch")).unwrap();
        fs::write(root.join("scratch/untracked.txt"), b"u\n").unwrap();

        success(root, &[command, "--force"]);

        assert_eq!(
            names(root),
            ["Notes.txt", "edited.txt", "keep.txt", "src"],
            "{command}"
        );
        assert_eq!(names(&root.join("src")), ["Main.rs"], "{command}");
        assert_eq!(fs::read(root.join("Notes.txt")).unwrap(), b"notes\n");
        assert_eq!(
            fs::read(root.join("src/Main.rs")).unwrap(),
            b"fn main() {}\n"
        );
        assert_eq!(fs::read(root.join("edited.txt")).unwrap(), b"before\n");
        let keep = fs::metadata(root.join("keep.txt")).unwrap();
        assert_eq!(keep.ino(), keep_inode, "{command} rewrote a matching file");
        assert_eq!(mtime_ns(&root.join("keep.txt")), keep_mtime, "{command}");
        assert_eq!(working_changes(root), [], "{command}");
    }
}

/// Which names a non-ASCII one is the same as depends on the file system
/// (macOS treats NFC and NFD spellings as one name), so an untracked
/// non-ASCII name makes the discard visit every file. A tracked NFC name
/// replaced by its NFD spelling with other content must come back as the
/// tracked bytes, with exactly one entry left on disk.
#[test]
fn discard_brings_back_a_file_replaced_by_another_unicode_spelling() {
    let nfc = "caf\u{e9}.txt";
    let nfd = "cafe\u{301}.txt";
    for command in ["reset", "restore"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        success(root, &["init"]);
        fs::write(root.join(nfc), b"tracked\n").unwrap();
        fs::write(root.join("other.txt"), b"other\n").unwrap();
        success(root, &["commit"]);

        fs::remove_file(root.join(nfc)).unwrap();
        fs::write(root.join(nfd), b"untracked spelling\n").unwrap();

        success(root, &[command, "--force"]);

        let cafe: Vec<String> = names(root)
            .into_iter()
            .filter(|n| n.starts_with("caf"))
            .collect();
        assert_eq!(cafe.len(), 1, "{command}: {cafe:?}");
        assert_eq!(fs::read(root.join(nfc)).unwrap(), b"tracked\n", "{command}");
        assert_eq!(working_changes(root), [], "{command}");
    }
}

/// A reset with nothing untracked to delete leaves empty folders where they
/// are (as `oak restore` does); one that deletes untracked files removes the
/// folders their deletion empties.
#[test]
fn reset_removes_only_the_folders_its_deletions_empty() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    success(root, &["init"]);
    fs::write(root.join("a.txt"), b"a\n").unwrap();
    success(root, &["commit"]);

    fs::create_dir(root.join("empty")).unwrap();
    fs::write(root.join("a.txt"), b"edited\n").unwrap();
    success(root, &["reset", "--force"]);
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"a\n");
    assert!(root.join("empty").is_dir(), "an empty folder was removed");

    fs::remove_dir(root.join("empty")).unwrap();
    fs::create_dir_all(root.join("scratch/deep")).unwrap();
    fs::write(root.join("scratch/deep/u.txt"), b"u\n").unwrap();
    success(root, &["reset", "--force"]);
    assert_eq!(names(root), ["a.txt"]);
    assert_eq!(working_changes(root), []);
}

/// A touched file (new times, same bytes) is recorded by the status that
/// reads it, so the next status needn't read it again. Once recorded, an edit
/// that keeps the file's size and restores that same modification time is
/// still reported: the remembered row must not vouch for new bytes.
#[test]
fn status_remembers_a_touched_file_but_still_sees_a_later_edit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    success(root, &["init"]);
    fs::write(root.join("touched.txt"), b"same bytes\n").unwrap();
    fs::write(root.join("edited.txt"), b"before\n").unwrap();
    success(root, &["commit"]);
    let committed = cached_mtime_ns(root, "touched.txt").expect("committed row");

    let earlier = SystemTime::now() - Duration::from_secs(3 * 86_400);
    set_mtime(&root.join("touched.txt"), earlier);
    fs::write(root.join("edited.txt"), b"after!!\n").unwrap();
    let edited_row = cached_mtime_ns(root, "edited.txt");

    assert_eq!(
        working_changes(root),
        [("modified".to_string(), "edited.txt".to_string())]
    );
    let touched = mtime_ns(&root.join("touched.txt"));
    assert_ne!(touched, committed);
    assert_eq!(cached_mtime_ns(root, "touched.txt"), Some(touched));
    // A file whose bytes aren't stored is never remembered.
    assert_eq!(cached_mtime_ns(root, "edited.txt"), edited_row);
    assert_eq!(
        working_changes(root),
        [("modified".to_string(), "edited.txt".to_string())]
    );

    fs::write(root.join("touched.txt"), b"SAME BYTES\n").unwrap();
    set_mtime(&root.join("touched.txt"), earlier);
    assert_eq!(mtime_ns(&root.join("touched.txt")), touched);
    assert_eq!(
        working_changes(root),
        [
            ("modified".to_string(), "edited.txt".to_string()),
            ("modified".to_string(), "touched.txt".to_string()),
        ]
    );
}

/// Remembering is only a saving, so a status that can't write its stat cache,
/// because another command holds the database's write lock, still answers,
/// and answers correctly. The file is remembered by a later status.
#[test]
fn status_answers_while_another_command_holds_the_write_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    success(root, &["init"]);
    fs::write(root.join("touched.txt"), b"same bytes\n").unwrap();
    fs::write(root.join("edited.txt"), b"before\n").unwrap();
    success(root, &["commit"]);
    let committed = cached_mtime_ns(root, "touched.txt").expect("committed row");

    set_mtime(
        &root.join("touched.txt"),
        SystemTime::now() - Duration::from_secs(3 * 86_400),
    );
    fs::write(root.join("edited.txt"), b"after!!\n").unwrap();

    let writer = rusqlite::Connection::open(root.join(".oak/oak.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["status", "--json"])
        .current_dir(root)
        .env("USER", "discard-cache-test")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_with_timeout(out, Duration::from_secs(60));
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);

    assert!(out.status.success(), "status under a held lock: {out:?}");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let changes = value["working_changes"]["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1, "{value}");
    assert_eq!(changes[0]["path"], "edited.txt");
    assert_eq!(changes[0]["status"], "modified");
    assert_eq!(cached_mtime_ns(root, "touched.txt"), Some(committed));

    assert_eq!(
        working_changes(root),
        [("modified".to_string(), "edited.txt".to_string())]
    );
    assert_eq!(
        cached_mtime_ns(root, "touched.txt"),
        Some(mtime_ns(&root.join("touched.txt")))
    );
}

/// Wait for `child`, killing it and failing the test after `limit`.
fn wait_with_timeout(mut child: std::process::Child, limit: Duration) -> Output {
    let start = std::time::Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("oak status did not finish within {limit:?}: {out:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// SQLite can't make its own files beside the database here, as on a full
/// disk.
#[test]
fn status_answers_in_a_checkout_that_cannot_be_written_to() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::TempDir::new().unwrap();
    // Characters a database address would give a meaning of its own.
    let root = temp.path().join("100%25 done? #1");
    fs::create_dir(&root).unwrap();
    success(&root, &["init", "--json"]);
    fs::write(root.join("kept.txt"), "kept\n").unwrap();
    fs::write(root.join("edited.txt"), "before\n").unwrap();
    success(&root, &["commit"]);
    fs::write(root.join("edited.txt"), "after\n").unwrap();

    let mode = |mode| {
        fs::set_permissions(root.join(".oak"), fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o555);
    // Permissions don't stop root.
    let writable = fs::write(root.join(".oak/probe"), "").is_ok();
    let short = oak(&root, &["status"]);
    let json = oak(&root, &["status", "--json"]);
    let commit = oak(&root, &["commit", "--json"]);
    mode(0o755);

    assert!(short.status.success(), "{short:?}");
    let short = String::from_utf8_lossy(&short.stdout).into_owned();
    assert!(short.contains("edited.txt"), "{short}");
    assert!(!short.contains("kept.txt"), "{short}");
    assert!(json.status.success(), "{json:?}");
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        json["working_changes"]["changes"],
        serde_json::json!([{"path": "edited.txt", "status": "modified"}])
    );
    // Only looking works.
    assert_eq!(commit.status.success(), writable, "{commit:?}");
    success(&root, &["commit"]);
    assert_eq!(working_changes(&root), []);
}

/// Files that took a folder's place, folders that took a file's or a link's,
/// and a folder replaced by a link to where it was moved.
#[test]
fn a_discard_puts_back_folders_and_files_that_replaced_each_other() {
    let undone: &[&[&str]] = &[
        &["reset", "-f"],
        &["restore", "-f"],
        &["restore", "-f", "folder", "file", "link", "moved"],
    ];
    for args in undone {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("repo");
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir_all(root.join("folder/deep")).unwrap();
        fs::create_dir(root.join("moved")).unwrap();
        success(&root, &["init"]);
        for path in ["folder/deep/a", "folder/b", "file", "moved/c"] {
            fs::write(root.join(path), path).unwrap();
        }
        std::os::unix::fs::symlink("file", root.join("link")).unwrap();
        success(&root, &["commit"]);

        fs::remove_dir_all(root.join("folder")).unwrap();
        fs::write(root.join("folder"), "a file now").unwrap();
        for path in ["file", "link"] {
            fs::remove_file(root.join(path)).unwrap();
            fs::create_dir_all(root.join(path).join("deep")).unwrap();
            fs::write(root.join(path).join("deep/new"), "new").unwrap();
        }
        fs::rename(root.join("moved"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("moved")).unwrap();
        fs::write(elsewhere.join("c"), "edited elsewhere").unwrap();

        success(&root, args);

        assert_eq!(working_changes(&root), [], "{args:?}");
        for path in ["folder/deep/a", "folder/b", "file", "moved/c"] {
            assert_eq!(fs::read_to_string(root.join(path)).unwrap(), path);
        }
        assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("file"));
        assert!(!root.join("moved").is_symlink(), "{args:?}");
        // What the link led to was never this checkout's.
        assert_eq!(
            fs::read_to_string(elsewhere.join("c")).unwrap(),
            "edited elsewhere"
        );

        success(&root, &["undo"]);
        assert_eq!(
            fs::read_to_string(root.join("folder")).unwrap(),
            "a file now"
        );
        for path in ["file", "link"] {
            assert_eq!(
                fs::read_to_string(root.join(path).join("deep/new")).unwrap(),
                "new"
            );
        }
        assert_eq!(fs::read_link(root.join("moved")).unwrap(), elsewhere);
    }
}

/// `oak status` doesn't mention an ignored file, so nobody agreed to lose it.
#[test]
fn a_discard_stops_at_an_ignored_file_where_a_tracked_one_was() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path();
    success(root, &["init"]);
    fs::write(root.join(".oakignore"), "*.log\n").unwrap();
    fs::write(root.join("file"), "file").unwrap();
    success(root, &["commit"]);
    fs::remove_file(root.join("file")).unwrap();
    fs::create_dir(root.join("file")).unwrap();
    fs::write(root.join("file/new"), "new").unwrap();
    fs::write(root.join("file/kept.log"), "kept").unwrap();

    for command in ["reset", "restore"] {
        let out = oak(root, &[command, "-f"]);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert_eq!(names(&root.join("file")), ["kept.log", "new"]);
    }
}

#[test]
fn naming_a_symlink_never_means_the_file_it_points_at() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path();
    success(root, &["init"]);
    fs::write(root.join("file"), "file").unwrap();
    std::os::unix::fs::symlink("file", root.join("link")).unwrap();
    success(root, &["commit"]);
    let relink = |to: &str| {
        fs::remove_file(root.join("link")).unwrap();
        std::os::unix::fs::symlink(to, root.join("link")).unwrap();
    };

    fs::write(root.join("file"), "my edit").unwrap();
    for command in ["reset", "restore"] {
        success(root, &[command, "-f", "link"]);
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "my edit");
        relink("nowhere");
        success(root, &[command, "-f", "link"]);
        assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("file"));
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "my edit");
    }

    relink("nowhere");
    success(root, &["commit", "link"]);
    assert_eq!(
        working_changes(root),
        [("modified".to_string(), "file".to_string())]
    );
}
