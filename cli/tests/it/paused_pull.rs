//! While `oak pull` is paused on conflicts, the files on disk are an
//! unfinished merge of one branch. Nothing else may record them, replace
//! them, move that branch, or finish the merge from another branch.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use oak_core::{Hash, Repository, SqliteRepository};
use serde_json::Value;

use crate::materialize::setup_conflicted_sync;

const STATE: [&str; 3] = ["SYNC_HEAD", "SYNC_MSG", "SYNC_STATE"];

fn oak(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("HOME", dir.join(".oak/test-home"))
        .env("XDG_CONFIG_HOME", dir.join(".oak/test-home/.config"))
        .env("USER", "tester")
        .env("OAK_REMOTE", "http://127.0.0.1:9")
        .env_remove("OAK_API_KEY")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ok(dir: &Path, args: &[&str]) -> Output {
    let out = oak(dir, args);
    assert!(out.status.success(), "oak {args:?}: {}", text(&out));
    out
}

/// `oak ARGS --json` must be refused as `pull_paused` (exit 5), change
/// nothing, and recommend exactly `next`; the text form must name the same
/// commands.
fn refused(dir: &Path, args: &[&str], next: &[&str]) {
    let before = (files(dir), refs(dir));
    let mut json_args = args.to_vec();
    json_args.push("--json");
    let out = oak(dir, &json_args);
    assert_eq!(out.status.code(), Some(5), "oak {args:?}: {}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], "pull_paused", "oak {args:?}: {json}");
    assert_eq!(
        json["error"]["recommended_next_commands"],
        serde_json::json!(next),
        "oak {args:?}"
    );
    let plain = oak(dir, args);
    assert_eq!(plain.status.code(), Some(5), "{}", text(&plain));
    for command in next {
        assert!(
            text(&plain).contains(&format!("`{command}`")),
            "oak {args:?} must name `{command}`: {}",
            text(&plain)
        );
    }
    assert_eq!(
        before,
        (files(dir), refs(dir)),
        "oak {args:?} changed something"
    );
    assert!(dir.join(".oak/SYNC_HEAD").exists(), "oak {args:?}");
}

/// Run a printed command as printed.
fn run_line(dir: &Path, line: &str) -> Output {
    let words = oak_cli::contract::split_command_line(line).unwrap();
    let args: Vec<&str> = words.iter().skip(1).map(String::as_str).collect();
    oak(dir, &args)
}

fn files(dir: &Path) -> BTreeMap<String, String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .map(|entry| {
            (
                entry.file_name().into_string().unwrap(),
                fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn repo(dir: &Path) -> SqliteRepository {
    SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap()
}

fn head(dir: &Path, branch: &str) -> Hash {
    repo(dir).get_branch_head(branch).unwrap().unwrap()
}

fn refs(dir: &Path) -> (Option<String>, Vec<(String, Option<Hash>)>) {
    let repo = repo(dir);
    let branches = repo
        .list_branches()
        .unwrap()
        .into_iter()
        .map(|b| (b.name.clone(), repo.get_branch_head(&b.name).unwrap()))
        .collect();
    (repo.get_current_branch_name().unwrap(), branches)
}

fn committed(dir: &Path, branch: &str, path: &str) -> Option<String> {
    let repo = repo(dir);
    let commit = repo.get_commit(&head(dir, branch)).unwrap().unwrap();
    let manifest = repo.get_manifest(&commit.manifest_hash).unwrap().unwrap();
    let entry = manifest.get(path)?;
    let blob = repo.get_blob(&entry.blob_hash).unwrap().unwrap();
    Some(String::from_utf8(blob.content.to_vec()).unwrap())
}

/// Versions up to 0.139 let these commands run during a paused pull. Run
/// them with the record out of sight to reach the states they left.
fn as_older_version(dir: &Path, commands: &[&[&str]]) {
    let oak_dir = dir.join(".oak");
    for name in STATE {
        fs::rename(oak_dir.join(name), oak_dir.join(format!("{name}.aside"))).unwrap();
    }
    for args in commands {
        ok(dir, args);
    }
    for name in STATE {
        fs::rename(oak_dir.join(format!("{name}.aside")), oak_dir.join(name)).unwrap();
    }
}

/// Another branch to leave to, at the base commit.
fn add_other_branch(dir: &Path) {
    let repo = repo(dir);
    let feature = repo.get_commit(&head(dir, "feature")).unwrap().unwrap();
    repo.store_branch(&oak_core::Branch::new(
        "other".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_branch_head("other", &feature.parent_hash.unwrap())
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn nothing_records_replaces_or_leaves_a_paused_merge() {
    let temp = setup_conflicted_sync().await;
    let dir = temp.path();
    add_other_branch(dir);
    let commands: &[&[&str]] = &[
        &["commit"],
        &["commit", "conflict.txt"],
        &["switch", "other"],
        &["switch", "other", "--clean"],
        &["switch", "-c", "next"],
        &["switch", "-c", "next", "--clean"],
        &["reset", "-f"],
        &["restore", "-f"],
        &["restore", "clean.txt", "-f"],
        &["merge"],
        &["pull"],
        &["pull", "--force"],
        &["pull", "--branch-only"],
    ];
    for args in commands {
        refused(dir, args, &["oak pull --continue", "oak pull --abort"]);
    }
    // Not `--json`-capable in the same shape, but refused all the same.
    let out = oak(dir, &["branch", "rename", "feature", "renamed"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    assert!(repo(dir).get_branch("feature").unwrap().is_some());

    let status = text(&ok(dir, &["status"]));
    assert!(
        status.contains("paused on conflicts in 'feature'"),
        "{status}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn restoring_a_conflicted_file_resolves_it() {
    let temp = setup_conflicted_sync().await;
    let dir = temp.path();
    ok(dir, &["restore", "conflict.txt", "-f"]);
    ok(dir, &["pull", "--continue"]);
    assert_eq!(
        committed(dir, "feature", "conflict.txt").as_deref(),
        Some("feature\n")
    );
    assert_eq!(
        files(dir)["clean.txt"],
        committed(dir, "feature", "clean.txt").unwrap()
    );
    assert!(!dir.join("gone.txt").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn a_pull_left_behind_is_not_finished_from_another_branch() {
    let temp = setup_conflicted_sync().await;
    let dir = temp.path();
    add_other_branch(dir);
    fs::write(dir.join("conflict.txt"), "resolved\n").unwrap();
    fs::write(dir.join("work.txt"), "work\n").unwrap();
    as_older_version(dir, &[&["commit"], &["switch", "other"]]);
    let made = head(dir, "feature");

    refused(
        dir,
        &["pull", "--continue"],
        &["oak switch feature", "oak pull"],
    );
    refused(
        dir,
        &["pull", "--abort"],
        &["oak switch feature", "oak pull"],
    );

    // Work goes on there, and uncommitted files are kept by the advice.
    fs::write(dir.join("new.txt"), "new\n").unwrap();
    let next = ["oak commit", "oak switch feature", "oak pull"];
    refused(dir, &["pull", "--abort"], &next);
    for line in &next[..2] {
        let out = run_line(dir, line);
        assert!(out.status.success(), "{line}: {}", text(&out));
    }
    assert_eq!(committed(dir, "other", "new.txt").as_deref(), Some("new\n"));
    assert_eq!(head(dir, "feature"), made);
    assert_eq!(files(dir)["conflict.txt"], "resolved\n");
    assert_eq!(files(dir)["work.txt"], "work\n");
    for name in STATE {
        assert!(!dir.join(".oak").join(name).exists(), "{name}");
    }
}

/// The merge was thrown away with `--clean`, so returning must not look like
/// a resolved merge: that would drop main's side of every file.
#[tokio::test(flavor = "current_thread")]
async fn returning_after_discarding_the_merge_does_not_resume_it() {
    let temp = setup_conflicted_sync().await;
    let dir = temp.path();
    add_other_branch(dir);
    let before = head(dir, "feature");
    as_older_version(dir, &[&["switch", "other", "--clean"]]);
    ok(dir, &["switch", "feature"]);
    assert_eq!(oak(dir, &["pull", "--continue"]).status.code(), Some(1));
    assert_eq!(head(dir, "feature"), before);
    assert_eq!(files(dir)["conflict.txt"], "feature\n");
}

#[tokio::test(flavor = "current_thread")]
async fn a_pull_whose_branch_is_gone_can_be_forgotten() {
    let temp = setup_conflicted_sync().await;
    let dir = temp.path();
    add_other_branch(dir);
    as_older_version(dir, &[&["switch", "other", "--clean"]]);
    repo(dir).delete_branch("feature").unwrap();
    refused(dir, &["pull", "--continue"], &["oak pull --abort"]);
    let before = files(dir);
    ok(dir, &["pull", "--abort"]);
    assert_eq!(files(dir), before);
    assert!(!dir.join(".oak/SYNC_HEAD").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn commits_made_since_the_pull_paused_are_kept() {
    for note_the_start in [true, false] {
        let temp = setup_conflicted_sync().await;
        let dir = temp.path();
        if !note_the_start {
            // A record from a version that did not note the branch's head.
            let path = dir.join(".oak/SYNC_STATE");
            let mut state: Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            state
                .as_object_mut()
                .unwrap()
                .remove("branch_head")
                .unwrap();
            fs::write(&path, state.to_string()).unwrap();
        }
        fs::write(dir.join("conflict.txt"), "resolved\n").unwrap();
        fs::write(dir.join("during.txt"), "during\n").unwrap();
        as_older_version(dir, &[&["commit"]]);
        let made = head(dir, "feature");
        fs::write(dir.join("conflict.txt"), "edited again\n").unwrap();

        refused(
            dir,
            &["pull", "--continue"],
            &["oak pull --abort", "oak pull"],
        );
        ok(dir, &["pull", "--abort"]);
        assert_eq!(head(dir, "feature"), made);
        assert_eq!(files(dir)["conflict.txt"], "edited again\n");
        assert_eq!(files(dir)["during.txt"], "during\n");
        assert!(!dir.join(".oak/SYNC_HEAD").exists());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn text_that_looks_like_a_marker_needs_a_yes() {
    let temp = setup_conflicted_sync().await;
    let dir = temp.path();
    let title = "Title\n=======\nbody\n";
    fs::write(dir.join("conflict.txt"), title).unwrap();
    let out = oak(dir, &["pull", "--continue"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    assert!(text(&out).contains("oak pull --continue --allow-markers"));
    ok(dir, &["pull", "--continue", "--allow-markers", "--json"]);
    assert_eq!(
        committed(dir, "feature", "conflict.txt").as_deref(),
        Some(title)
    );

    // A longer rule is no marker: Oak writes exactly seven.
    let temp = setup_conflicted_sync().await;
    let title = "A title\n=========\nbody\n";
    fs::write(temp.path().join("conflict.txt"), title).unwrap();
    ok(temp.path(), &["pull", "--continue"]);
    assert_eq!(
        committed(temp.path(), "feature", "conflict.txt").as_deref(),
        Some(title)
    );
}
