//! What only a Windows checkout can show: files whose mode the disk can't
//! hold, names that reach another place, hooks without an executable bit, and
//! paths in the spelling other programs take.
#![cfg(windows)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use oak_core::{FileMode, ManifestEntry, Repository, SqliteRepository};
use tempfile::TempDir;

fn oak(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("oak binary should run")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = oak(dir, args);
    assert!(out.status.success(), "oak {args:?}: {}", text(&out));
    text(&out)
}

fn json(dir: &Path, args: &[&str]) -> serde_json::Value {
    let out = oak(dir, args);
    assert!(out.status.success(), "oak {args:?}: {}", text(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn open(dir: &Path) -> SqliteRepository {
    SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap()
}

/// A repository on branch `work`, one commit in.
fn repo() -> TempDir {
    let temp = TempDir::new().unwrap();
    ok(temp.path(), &["init", "."]);
    fs::write(temp.path().join("base.txt"), "base\n").unwrap();
    ok(temp.path(), &["commit"]);
    temp
}

fn head_modes(dir: &Path) -> Vec<(String, FileMode)> {
    let repo = open(dir);
    let branch = repo.get_current_branch_name().unwrap().unwrap();
    let head = repo.get_branch_head(&branch).unwrap().unwrap();
    let commit = repo.get_commit(&head).unwrap().unwrap();
    let manifest = repo.get_manifest(&commit.manifest_hash).unwrap().unwrap();
    let mut modes: Vec<_> = manifest
        .entries
        .into_iter()
        .map(|entry| (entry.path, entry.mode))
        .collect();
    modes.sort_by(|a, b| a.0.cmp(&b.0));
    modes
}

/// Commit `files` straight into the store on a new branch `made`, as a clone
/// from a Mac would have brought them.
fn branch_with(dir: &Path, files: &[(&str, &str, FileMode)]) {
    let repo = open(dir);
    let from = repo.get_current_branch_name().unwrap().unwrap();
    let entries = files
        .iter()
        .map(|(path, content, mode)| ManifestEntry {
            path: path.to_string(),
            blob_hash: repo.put_blob(content.as_bytes().to_vec()).unwrap(),
            mode: *mode,
        })
        .collect();
    let root = repo.put_manifest(entries).unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "made".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    let hash = repo
        .put_commit(
            "made".to_string(),
            repo.get_branch_head(&from).unwrap(),
            None,
            root,
            "tester".to_string(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_branch_head("made", &hash).unwrap();
}

#[test]
fn scripts_and_symlinks_keep_their_mode_through_a_checkout_and_a_commit() {
    let temp = repo();
    let dir = temp.path();
    branch_with(
        dir,
        &[
            ("base.txt", "base\n", FileMode::Regular),
            ("run.sh", "#!/bin/sh\n", FileMode::Executable),
            ("link", "base.txt", FileMode::Symlink),
        ],
    );
    ok(dir, &["switch", "made"]);
    assert_eq!(fs::read_to_string(dir.join("link")).unwrap(), "base.txt");
    assert_eq!(
        json(dir, &["status", "--json", "--compact"])["dirty"],
        false
    );

    fs::write(dir.join("run.sh"), "#!/bin/sh\necho edited\n").unwrap();
    ok(dir, &["commit"]);
    assert_eq!(
        head_modes(dir),
        [
            ("base.txt".to_string(), FileMode::Regular),
            ("link".to_string(), FileMode::Symlink),
            ("run.sh".to_string(), FileMode::Executable),
        ]
    );
    assert_eq!(
        json(dir, &["status", "--json", "--compact"])["dirty"],
        false
    );
}

#[test]
fn a_tree_with_a_name_that_reaches_another_place_is_not_checked_out() {
    for name in ["nul.txt", "OAK~1/hooks/pre-commit.cmd", "file.txt:stream"] {
        let temp = repo();
        let dir = temp.path();
        branch_with(
            dir,
            &[
                ("base.txt", "base\n", FileMode::Regular),
                (name, "@echo owned\r\n", FileMode::Regular),
            ],
        );
        let out = oak(dir, &["switch", "made"]);
        assert!(!out.status.success(), "{name} was checked out");
        assert!(text(&out).contains("refusing to write"), "{}", text(&out));
        assert!(!dir.join(".oak/hooks/pre-commit.cmd").exists());
        assert_eq!(fs::read_to_string(dir.join("base.txt")).unwrap(), "base\n");
    }
}

#[test]
fn paths_are_printed_without_the_verbatim_prefix() {
    let temp = repo();
    fs::create_dir(temp.path().join("sub")).unwrap();
    for args in [
        &["status"][..],
        &["status", "--json"],
        &["worktree", "list"],
    ] {
        let out = ok(&temp.path().join("sub"), args);
        assert!(!out.contains(r"\\?\"), "oak {args:?}: {out}");
        assert!(!out.contains(r"\\\\?\\"), "oak {args:?}: {out}");
    }
}

#[test]
fn a_new_folder_is_committed_with_forward_slashes() {
    let temp = repo();
    let dir = temp.path();
    fs::create_dir_all(dir.join(r"a\b")).unwrap();
    fs::write(dir.join(r"a\b\c.txt"), "c\r\n").unwrap();
    // The path the way cmd's Tab completes it.
    ok(dir, &["commit", r"a\b\c.txt"]);
    let paths: Vec<_> = head_modes(dir).into_iter().map(|(path, _)| path).collect();
    assert_eq!(paths, ["a/b/c.txt", "base.txt"]);
}

#[test]
fn a_file_deeper_than_260_characters_can_be_committed_and_restored() {
    let temp = repo();
    let dir = temp.path();
    let deep = ["long-folder-name-number"; 14].join("/");
    fs::create_dir_all(dir.join(&deep)).unwrap();
    let file = dir.join(&deep).join("file.txt");
    fs::write(&file, "deep\n").unwrap();
    ok(dir, &["commit"]);
    fs::write(&file, "edited\n").unwrap();
    ok(dir, &["restore", "-f", &format!("{deep}/file.txt")]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "deep\n");
}

fn install_hook(dir: &Path, name: &str, script: &str) {
    let hooks = dir.join(".oak").join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join(name), script).unwrap();
}

#[test]
fn hooks_run_as_cmd_powershell_and_shell_scripts() {
    for (name, pass, fail) in [
        (
            "pre-commit.cmd",
            "@echo %OAK_HOOK%> ran\r\n",
            "@exit /b 3\r\n",
        ),
        (
            "pre-commit.ps1",
            "$env:OAK_HOOK | Out-File -Encoding ascii ran\r\n",
            "exit 3\r\n",
        ),
        (
            "pre-commit",
            "#!/bin/sh\necho \"$OAK_HOOK\" > ran\n",
            "#!/bin/sh\nexit 3\n",
        ),
    ] {
        let temp = repo();
        let dir = temp.path();
        install_hook(dir, name, pass);
        fs::write(dir.join("one.txt"), "1").unwrap();
        ok(dir, &["commit"]);
        let ran = fs::read_to_string(dir.join("ran")).unwrap();
        assert_eq!(ran.trim(), "pre-commit", "{name}");

        install_hook(dir, name, fail);
        fs::write(dir.join("two.txt"), "2").unwrap();
        let out = oak(dir, &["commit"]);
        assert!(!out.status.success(), "{name}: {}", text(&out));
        assert!(text(&out).contains("exit 3"), "{name}: {}", text(&out));
    }
}

/// An editor, an indexer or a virus scanner often has the file open. Windows
/// lets a file be replaced under a reader that shares it, as they do.
#[test]
fn switching_replaces_a_file_another_program_is_reading() {
    let temp = repo();
    let dir = temp.path();
    branch_with(dir, &[("base.txt", "other\n", FileMode::Regular)]);
    let reader = fs::File::open(dir.join("base.txt")).unwrap();
    ok(dir, &["switch", "made"]);
    drop(reader);
    assert_eq!(fs::read_to_string(dir.join("base.txt")).unwrap(), "other\n");
}

/// Folder paths joined with `\` once compared unequal to the tree's own, so
/// every tracked file in a folder looked untracked and was deleted.
#[test]
fn discarding_changes_keeps_the_tracked_files_in_folders() {
    let temp = repo();
    let dir = temp.path();
    fs::create_dir_all(dir.join("src/deep")).unwrap();
    fs::write(dir.join("src/deep/kept.txt"), "kept\n").unwrap();
    ok(dir, &["commit"]);
    for args in [&["reset", "-f"][..], &["restore", "src", "-f"]] {
        fs::write(dir.join("src/deep/kept.txt"), "edited\n").unwrap();
        fs::write(dir.join("src/deep/new.txt"), "new\n").unwrap();
        let out = ok(dir, args);
        assert!(!out.contains("src\\deep"), "{out}");
        assert_eq!(
            fs::read_to_string(dir.join("src/deep/kept.txt")).unwrap(),
            "kept\n",
            "oak {args:?}"
        );
        assert!(!ok(dir, &["status"]).contains("kept.txt"));
    }
}

#[test]
fn a_nested_git_folder_is_never_committed() {
    let temp = repo();
    let dir = temp.path();
    fs::create_dir_all(dir.join("vendor/.git")).unwrap();
    fs::write(dir.join("vendor/.git/config"), "x\n").unwrap();
    fs::write(dir.join("vendor/lib.txt"), "x\n").unwrap();
    ok(dir, &["commit"]);
    let paths: Vec<_> = head_modes(dir).into_iter().map(|(path, _)| path).collect();
    assert_eq!(paths, ["base.txt", "vendor/lib.txt"]);
}
