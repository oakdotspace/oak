//! `oak undo`: uncommitted work comes back after each command that throws it
//! away, files never committed included, and nothing it replaces is lost.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use oak_core::{Repository, SqliteRepository};
use serde_json::Value;
use tempfile::TempDir;

fn oak(dir: &Path, args: &[&str]) -> Output {
    oak_env(dir, args, &[])
}

fn oak_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("USER", "undo-test")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_REMOTE", "http://127.0.0.1:9")
        .envs(env.iter().copied())
        .env_remove("OAK_API_KEY")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Output {
    let out = oak(dir, args);
    assert!(out.status.success(), "oak {args:?}: {out:?}");
    out
}

fn json(dir: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&ok(dir, args).stdout).unwrap()
}

fn refused(dir: &Path, args: &[&str]) -> String {
    let before = files(dir);
    let out = oak(dir, args);
    assert!(!out.status.success(), "oak {args:?}: {out:?}");
    assert_eq!(files(dir), before, "oak {args:?} changed files");
    String::from_utf8(out.stderr).unwrap()
}

/// Every file outside `.oak` by its path with `/`, links as `-> target`.
fn files(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path == root.join(".oak") {
                continue;
            }
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            let name = name.replace(std::path::MAIN_SEPARATOR, "/");
            let md = fs::symlink_metadata(&path).unwrap();
            if md.is_dir() {
                walk(root, &path, out);
            } else if md.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(name, format!("-> {}", target.display()));
            } else {
                out.insert(name, fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// A repository with one commit, and uncommitted work of every kind.
fn dirty() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    ok(root, &["init"]);
    fs::create_dir(root.join("src")).unwrap();
    for (path, text) in [
        ("edited.txt", "committed\n"),
        ("deleted.txt", "committed\n"),
        ("same.txt", "committed\n"),
        ("src/moved.txt", "a file long enough to be seen as moved\n"),
        (".oakignore", "*.log\n"),
    ] {
        fs::write(root.join(path), text).unwrap();
    }
    ok(root, &["commit"]);
    fs::write(root.join("edited.txt"), "work\n").unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();
    fs::rename(root.join("src/moved.txt"), root.join("moved.txt")).unwrap();
    fs::create_dir_all(root.join("new/deep")).unwrap();
    fs::write(root.join("new/deep/never-committed.txt"), "work\n").unwrap();
    fs::write(root.join("run.log"), "ignored\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("edited.txt", root.join("link")).unwrap();
    temp
}

#[test]
fn undo_brings_back_everything_a_discard_threw_away() {
    for command in [
        &["reset", "-f"][..],
        &["restore", "-f"],
        &["switch", "-c", "other", "--clean"],
    ] {
        let temp = dirty();
        let root = temp.path();
        let work = files(root);
        let branch = json(root, &["status", "--json"])["branch"].clone();

        ok(root, command);
        let clean = files(root);
        assert_ne!(clean, work, "{command:?}");

        let undone = json(root, &["undo", "--json"]);
        assert_eq!(files(root), work, "{command:?}");
        assert_eq!(undone["changed"], true);
        assert_eq!(undone["branch"], branch, "{command:?}");

        // And forward again.
        let back = undone["previous_state_save_id"].to_string();
        ok(root, &["undo", "--to", &back]);
        assert_eq!(files(root), clean, "{command:?}");
    }
}

#[test]
fn one_path_can_be_brought_back() {
    let temp = dirty();
    let root = temp.path();
    ok(root, &["reset", "-f"]);
    let mut expected = files(root);
    ok(&root.join("src"), &["undo", "../edited.txt", "../new"]);
    expected.insert("edited.txt".into(), "work\n".into());
    expected.insert("new/deep/never-committed.txt".into(), "work\n".into());
    assert_eq!(files(root), expected);
}

#[test]
fn undo_again_goes_further_back_through_hook_saves_and_commits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let write = |text: &str| fs::write(root.join("a.txt"), text).unwrap();
    let read = || fs::read_to_string(root.join("a.txt")).unwrap();
    ok(root, &["init"]);
    write("zero");
    ok(root, &["commit"]);
    for step in ["one", "two", "three"] {
        assert_eq!(json(root, &["undo", "--save", "--json"])["saved"], true);
        // Nothing changed since: nothing to save.
        assert_eq!(json(root, &["undo", "--save", "--json"])["saved"], false);
        write(step);
        if step == "two" {
            ok(root, &["commit"]);
        }
    }
    let head = json(root, &["status", "--json"])["head"].clone();

    ok(root, &["undo"]);
    assert_eq!(read(), "two");
    // A hook between two undos doesn't get in the way.
    assert_eq!(json(root, &["undo", "--save", "--json"])["saved"], false);
    ok(root, &["undo"]);
    assert_eq!(read(), "one");
    ok(root, &["undo"]);
    assert_eq!(read(), "zero");
    let nothing = json(root, &["undo", "--json"]);
    assert_eq!(nothing["changed"], false);
    assert_eq!(read(), "zero");
    // No commit was undone.
    assert_eq!(json(root, &["status", "--json"])["head"], head);
}

#[test]
fn undo_never_writes_over_a_file_it_did_not_save() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    ok(root, &["init"]);
    fs::write(root.join("a.txt"), "a").unwrap();
    ok(root, &["commit"]);
    fs::write(root.join("notes"), "saved").unwrap();
    ok(root, &["reset", "-f"]);

    // Ignored since, so a save doesn't hold what is there now.
    fs::write(root.join(".oakignore"), "notes\n").unwrap();
    fs::write(root.join("notes"), "only copy").unwrap();
    let error = refused(root, &["undo"]);
    assert!(error.contains("'notes' is in the way"), "{error}");

    // Nor a folder with something ignored in it.
    fs::remove_file(root.join("notes")).unwrap();
    fs::write(root.join(".oakignore"), "*.log\n").unwrap();
    fs::create_dir(root.join("notes")).unwrap();
    fs::write(root.join("notes/x.log"), "only copy").unwrap();
    let error = refused(root, &["undo"]);
    assert!(error.contains("'notes/x.log' is in the way"), "{error}");
}

#[test]
fn a_save_from_a_branch_that_is_gone_still_gives_its_files() {
    let temp = dirty();
    let root = temp.path();
    let branch = json(root, &["status", "--json"])["branch"]
        .as_str()
        .unwrap()
        .to_string();
    ok(root, &["switch", "-c", "other", "--clean"]);
    let repo = SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
    repo.delete_branch(&branch).unwrap();
    drop(repo);

    let error = refused(root, &["undo"]);
    assert!(error.contains("is gone"), "{error}");
    ok(root, &["undo", "new"]);
    assert!(root.join("new/deep/never-committed.txt").exists());
}

#[cfg(unix)]
#[test]
fn saves_are_private_and_keep_a_files_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let temp = dirty();
    let root = temp.path();
    let secret = root.join("secret.env");
    fs::write(&secret, "KEY=1").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let script = root.join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    ok(root, &["reset", "-f"]);

    let saves = root.join(".oak/undo");
    assert_eq!(mode(&saves), 0o700);
    assert_eq!(mode(&saves.join("1.json")), 0o600);
    let files: Vec<_> = fs::read_dir(saves.join("files")).unwrap().collect();
    assert!(!files.is_empty());
    for file in files {
        assert_eq!(mode(&file.unwrap().path()), 0o600);
    }

    ok(root, &["undo"]);
    assert_eq!(mode(&secret), 0o600);
    assert_eq!(mode(&script), 0o755);
}

#[test]
fn saves_are_listed_and_can_be_deleted() {
    let temp = dirty();
    let root = temp.path();
    assert_eq!(
        json(root, &["undo", "--list", "--json"])["saves"],
        serde_json::json!([])
    );
    ok(root, &["reset", "-f"]);
    let list = json(root, &["undo", "--list", "--json"]);
    assert_eq!(list["saves"][0]["id"], 1);
    assert_eq!(list["saves"][0]["before"], "oak reset");
    let text = String::from_utf8(ok(root, &["undo", "--list"]).stdout).unwrap();
    assert!(text.contains("before `oak reset`"), "{text}");

    assert_eq!(
        json(root, &["undo", "--clear", "--json"])["deleted_saves"],
        1
    );
    assert!(!root.join(".oak/undo").exists());
    assert_eq!(json(root, &["undo", "--json"])["changed"], false);
    refused(root, &["undo", "--to", "1"]);
}

/// A pull of `dev` into `feature`, paused on a conflict in `both.txt`.
async fn paused_pull() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    ok(root, &["init"]);
    fs::write(root.join("both.txt"), "base\n").unwrap();
    ok(root, &["switch", "-c", "dev"]);
    ok(root, &["commit"]);
    ok(root, &["switch", "-c", "feature"]);
    fs::write(root.join("both.txt"), "ours\n").unwrap();
    ok(root, &["commit"]);
    ok(root, &["switch", "dev"]);
    fs::write(root.join("both.txt"), "theirs\n").unwrap();
    fs::write(root.join("theirs.txt"), "theirs\n").unwrap();
    ok(root, &["commit"]);
    ok(root, &["switch", "feature"]);
    let err = oak_cli::commands::sync::sync_from_local_branch(root, "dev")
        .await
        .unwrap_err();
    assert!(matches!(err, oak_core::OakError::MergeConflict(_)), "{err}");
    temp
}

#[tokio::test]
async fn an_aborted_pull_comes_back_with_its_resolutions_and_can_be_finished() {
    let temp = paused_pull().await;
    let root = temp.path();
    fs::write(root.join("both.txt"), "both, by hand\n").unwrap();
    let resolved = files(root);

    ok(root, &["pull", "--abort"]);
    assert_eq!(files(root)["both.txt"], "ours\n");
    ok(root, &["undo"]);
    assert_eq!(files(root), resolved);

    ok(root, &["pull", "--continue"]);
    let repo = SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
    let head = repo.get_branch_head("feature").unwrap().unwrap();
    let dev = repo.get_branch_head("dev").unwrap().unwrap();
    let commit = repo.get_commit(&head).unwrap().unwrap();
    assert_eq!(commit.merge_parent_hash, Some(dev));

    // The branch has moved on: that merge can't be resumed any more.
    let error = refused(root, &["undo"]);
    assert!(error.contains("made during a pull"), "{error}");
}

#[tokio::test]
async fn taking_a_side_can_be_undone_while_the_pull_is_paused() {
    let temp = paused_pull().await;
    let root = temp.path();
    let conflicted = files(root);
    ok(root, &["conflict", "take", "both.txt", "--theirs"]);
    assert_eq!(files(root)["both.txt"], "theirs\n");
    ok(root, &["undo"]);
    assert_eq!(files(root), conflicted);
    let status = json(root, &["conflict", "status", "--json"]);
    assert!(status.to_string().contains("both.txt"), "{status}");
}

/// A file system that can't clone files, where a save is a real copy.
fn oak_without_clones(dir: &Path, args: &[&str]) -> Output {
    oak_env(dir, args, &[("OAK_TEST_NO_FILE_CLONES", "1")])
}

#[test]
fn undo_leaves_a_file_too_large_to_save_where_it_is() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    ok(root, &["init"]);
    fs::write(root.join("a.txt"), "a").unwrap();
    ok(root, &["commit"]);
    fs::write(root.join("a.txt"), "work").unwrap();
    ok(root, &["undo", "--save"]);
    fs::write(root.join("a.txt"), "more work").unwrap();
    // Made since the save, so going back to it would remove it.
    let large = root.join("large.bin");
    let size = (100 << 20) + 1;
    fs::File::create(&large).unwrap().set_len(size).unwrap();

    let out = oak_without_clones(root, &["undo", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "work");
    assert_eq!(fs::metadata(&large).unwrap().len(), size);
    let undone: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(undone["left_alone"], serde_json::json!(["large.bin"]));
    assert!(!undone["deleted"].to_string().contains("large.bin"));
}

#[test]
fn a_file_left_out_of_one_save_is_in_the_next_when_it_can_be() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    ok(root, &["init"]);
    fs::write(root.join("a.txt"), "a").unwrap();
    ok(root, &["commit"]);
    let grown = root.join("grown.bin");
    fs::File::create(&grown)
        .unwrap()
        .set_len((100 << 20) + 1)
        .unwrap();
    let save = || {
        let out = oak_without_clones(root, &["undo", "--save", "--json"]);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["saved"].clone()
    };
    assert_eq!(save(), true);
    // A hook doesn't pile up saves that leave out the same file.
    assert_eq!(save(), false);

    fs::write(&grown, "the only copy").unwrap();
    let out = oak_without_clones(root, &["reset", "-f"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!grown.exists());
    ok(root, &["undo"]);
    assert_eq!(fs::read_to_string(&grown).unwrap(), "the only copy");
}

#[test]
fn undo_refuses_before_it_touches_anything_when_a_folder_is_now_an_ignored_file() {
    let temp = dirty();
    let root = temp.path();
    ok(root, &["reset", "-f"]);
    fs::write(root.join("new.txt"), "made since").unwrap();
    // `new` was a folder in the save.
    fs::write(root.join(".oakignore"), "*.log\nnew\n").unwrap();
    fs::write(root.join("new"), "only copy").unwrap();
    let error = refused(root, &["undo"]);
    assert!(error.contains("'new' is in the way"), "{error}");
}

#[test]
fn a_save_that_lost_a_file_is_refused_before_anything_changes() {
    let temp = dirty();
    let root = temp.path();
    ok(root, &["reset", "-f"]);
    for file in fs::read_dir(root.join(".oak/undo/files")).unwrap() {
        fs::remove_file(file.unwrap().path()).unwrap();
    }
    let error = refused(root, &["undo"]);
    assert!(error.contains("is missing its copy of"), "{error}");
}

#[test]
fn a_tracked_file_that_is_ignored_now_comes_back_too() {
    for committed_rule in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        ok(root, &["init"]);
        for name in ["local.env", "same.env"] {
            fs::write(root.join(name), "committed").unwrap();
        }
        ok(root, &["commit"]);
        fs::write(root.join(".oakignore"), "*.env\n").unwrap();
        if committed_rule {
            ok(root, &["commit", ".oakignore"]);
        }
        fs::write(root.join("local.env"), "only copy").unwrap();
        let work = files(root);

        ok(root, &["reset", "-f"]);
        assert_eq!(files(root)["local.env"], "committed");
        let undone = json(root, &["undo", "--json"]);
        assert_eq!(files(root), work, "rule committed: {committed_rule}");
        assert!(!undone.to_string().contains("same.env"), "{undone}");
    }
}

#[test]
fn undo_goes_further_back_past_a_file_it_can_not_save() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let undo = |args: &[&str]| {
        let out = oak_without_clones(root, args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    ok(root, &["init"]);
    fs::write(root.join("a.txt"), "zero").unwrap();
    ok(root, &["commit"]);
    for step in ["one", "two", "three"] {
        undo(&["undo", "--save"]);
        fs::write(root.join("a.txt"), step).unwrap();
    }
    let large = root.join("large.bin");
    let size = (100 << 20) + 1;
    fs::File::create(&large).unwrap().set_len(size).unwrap();
    for step in ["two", "one", "zero"] {
        undo(&["undo"]);
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), step);
        assert!(large.exists());
    }

    // A discard that throws it away says, each time, that it is gone for good.
    for _ in 0..2 {
        fs::File::create(&large).unwrap().set_len(size).unwrap();
        let said = undo(&["reset", "-f"]);
        assert!(
            said.contains("Not saved for `oak undo`: large.bin"),
            "{said}"
        );
        assert!(!large.exists());
    }
}

/// Killed at any point, a discard or an undo loses nothing: the commands the
/// error recommends lead back to where `oak undo` works.
#[cfg(unix)]
#[test]
fn a_command_killed_part_way_can_still_be_undone() {
    /// `oak undo`, after what its refusal says to run first.
    fn undo_to(root: &Path, save: &str) {
        for _ in 0..3 {
            let out = oak(root, &["undo", "--to", save, "--json"]);
            if out.status.success() {
                return;
            }
            let error: Value = serde_json::from_slice(&out.stdout).unwrap();
            let next = &error["error"]["recommended_next_commands"][0];
            let next: Vec<&str> = next.as_str().unwrap().split(' ').skip(1).collect();
            ok(root, &next);
        }
        panic!("`oak undo --to {save}` still can't run");
    }

    for command in [
        &["reset", "-f"][..],
        &["switch", "-c", "other", "--clean"],
        &["undo", "--to", "1"],
        &["undo", "--to", "2"],
    ] {
        for point in ["materialize:before", "materialize:1", "materialize:after"] {
            if (command, point) == (&["undo", "--to", "1"], "materialize:1") {
                continue; // It writes only what the save holds.
            }
            let temp = dirty();
            let root = temp.path();
            let work = files(root);
            let mut clean = None;
            if command[0] == "undo" {
                ok(root, &["switch", "-c", "other", "--clean"]);
                clean = Some(files(root));
                // Save 2 is what `oak undo` replaced.
                if command[2] == "2" {
                    ok(root, &["undo"]);
                }
            }
            let out = oak_env(root, command, &[("OAK_TEST_CRASH_AT", point)]);
            assert_eq!(out.status.code(), None, "{command:?} {point}: {out:?}");

            undo_to(root, "1");
            assert_eq!(files(root), work, "{command:?} {point}");
            if let Some(clean) = clean {
                undo_to(root, "2");
                assert_eq!(files(root), clean, "{command:?} {point}");
            }
        }
    }
}

/// What another program saves while an undo runs stays.
#[cfg(unix)]
#[test]
fn undo_keeps_a_file_saved_while_it_runs() {
    // One the undo takes from the save, and one from the commit.
    for saved in ["edited.txt", "same.txt"] {
        let temp = dirty();
        let root = temp.path();
        let mut expected = files(root);
        ok(root, &["reset", "-f"]);
        fs::write(root.join("same.txt"), "changed since\n").unwrap();
        let path = root.join(saved);
        let env = [
            ("OAK_TEST_SAVE_AT", "materialize:before"),
            ("OAK_TEST_SAVE_PATHS", path.to_str().unwrap()),
        ];
        let out = oak_env(root, &["undo", "--json"], &env);
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(said.contains(&format!("Kept '{saved}'")), "{said}");
        let undone: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!undone["restored"].to_string().contains(saved), "{undone}");
        expected.insert(saved.to_string(), "saved late\n".to_string());
        assert_eq!(files(root), expected);
    }
}
