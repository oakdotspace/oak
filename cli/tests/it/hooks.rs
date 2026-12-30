//! Local commit hooks (`.oak/hooks/pre-commit`, `.oak/hooks/post-commit`).
//!
//! These run the real `oak` binary so the hook is spawned exactly as a user's
//! would be. The contract under test: a failing `pre-commit` aborts before any
//! repository state moves, `--no-verify` skips both hooks, a failing
//! `post-commit` only warns, and hook output never lands on stdout, where it
//! would corrupt `--json` documents.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn oak(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("USER", "tester")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("oak binary should run")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A repo with one commit, so later commits have a HEAD to compare against.
fn repo() -> tempfile::TempDir {
    let temp = tempfile::TempDir::new().unwrap();
    let dir = temp.path();
    assert!(oak(dir, &["init", "."]).status.success());
    std::fs::write(dir.join("base.txt"), "base\n").unwrap();
    assert!(oak(dir, &["commit"]).status.success());
    temp
}

fn install_hook(dir: &Path, event: &str, script: &str, executable: bool) {
    let hooks = dir.join(".oak").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join(event);
    std::fs::write(&path, script).unwrap();
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn head(dir: &Path) -> String {
    let out = oak(dir, &["status", "--json"]);
    assert!(out.status.success(), "status failed: {}", stderr(&out));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    json["head"].as_str().unwrap().to_string()
}

fn changed_paths(dir: &Path) -> Vec<String> {
    let out = oak(dir, &["status", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    json["working_changes"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn failing_pre_commit_aborts_without_moving_head() {
    let temp = repo();
    let dir = temp.path();
    let before = head(dir);
    install_hook(
        dir,
        "pre-commit",
        "#!/bin/sh\necho 'lint failed' >&2\nexit 3\n",
        true,
    );
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();

    let out = oak(dir, &["commit"]);

    assert!(!out.status.success(), "a failing pre-commit must abort");
    let err = stderr(&out);
    assert!(err.contains("lint failed"), "hook output is shown:\n{err}");
    assert!(err.contains("exit 3"), "names the hook's exit code:\n{err}");
    assert!(err.contains("--no-verify"), "names the bypass:\n{err}");
    assert_eq!(head(dir), before, "HEAD must not move");
    assert_eq!(
        changed_paths(dir),
        vec!["new.txt"],
        "work stays uncommitted"
    );
}

#[test]
fn no_verify_skips_a_failing_pre_commit() {
    let temp = repo();
    let dir = temp.path();
    let before = head(dir);
    install_hook(dir, "pre-commit", "#!/bin/sh\nexit 1\n", true);
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();

    let out = oak(dir, &["commit", "--no-verify"]);

    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert!(!stderr(&out).contains("Running pre-commit hook"));
    assert_ne!(head(dir), before);
    assert!(changed_paths(dir).is_empty());
}

#[test]
fn pre_commit_runs_at_work_tree_root_and_its_edits_are_committed() {
    let temp = repo();
    let dir = temp.path();
    // The hook records its environment and rewrites a tracked file, like a
    // formatter would. Run from a subdirectory to prove cwd is the root.
    install_hook(
        dir,
        "pre-commit",
        "#!/bin/sh\npwd -P > hook-cwd.txt\necho \"$OAK_HOOK\" > hook-event.txt\necho formatted > new.txt\n",
        true,
    );
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("new.txt"), "unformatted\n").unwrap();

    let out = oak(&dir.join("sub"), &["commit"]);

    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    let root = oak_cli::pathutil::canonicalize(dir).unwrap();
    let cwd = std::fs::read_to_string(dir.join("hook-cwd.txt")).unwrap();
    assert_eq!(Path::new(cwd.trim()), root);
    let event = std::fs::read_to_string(dir.join("hook-event.txt")).unwrap();
    assert_eq!(event.trim(), "pre-commit");
    // A clean tree holding the hook's rewrite means HEAD has the rewrite too.
    assert_eq!(
        std::fs::read_to_string(dir.join("new.txt")).unwrap(),
        "formatted\n"
    );
    assert!(
        changed_paths(dir).is_empty(),
        "files the hook wrote must be part of the commit"
    );
}

#[test]
fn non_executable_hook_is_ignored() {
    let temp = repo();
    let dir = temp.path();
    let before = head(dir);
    install_hook(dir, "pre-commit", "#!/bin/sh\nexit 1\n", false);
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();

    let out = oak(dir, &["commit"]);

    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert_ne!(head(dir), before);
}

#[test]
fn failing_post_commit_only_warns() {
    let temp = repo();
    let dir = temp.path();
    let before = head(dir);
    install_hook(dir, "post-commit", "#!/bin/sh\nexit 7\n", true);
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();

    let out = oak(dir, &["commit"]);

    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert!(stderr(&out).contains("post-commit hook failed (exit 7)"));
    assert_ne!(head(dir), before, "the commit already landed");
}

#[test]
fn hook_stdout_never_corrupts_commit_json() {
    let temp = repo();
    let dir = temp.path();
    // The `cargo` template echoes progress on stdout; so do most hooks.
    install_hook(
        dir,
        "pre-commit",
        "#!/bin/sh\necho 'pre-commit: cargo fmt --all'\n",
        true,
    );
    install_hook(dir, "post-commit", "#!/bin/sh\necho 'post done'\n", true);
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();

    let out = oak(dir, &["commit", "--json"]);

    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout must be one JSON document ({e}):\n{}", stdout(&out)));
    assert_eq!(json["committed"], true);
    let err = stderr(&out);
    assert!(err.contains("pre-commit: cargo fmt --all"), "{err}");
    assert!(err.contains("post done"), "{err}");
}

#[test]
fn failing_pre_commit_json_emits_only_the_error_envelope() {
    let temp = repo();
    let dir = temp.path();
    install_hook(dir, "pre-commit", "#!/bin/sh\necho noisy\nexit 2\n", true);
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();

    let out = oak(dir, &["commit", "--json"]);

    assert!(!out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout must be one JSON document ({e}):\n{}", stdout(&out)));
    let message = json["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("pre-commit hook failed (exit 2)"),
        "{message}"
    );
}

/// A git repository can track `.oak`, or the hooks folder in it, as a symlink
/// to a folder of its own. The hooks in there came with the repository, so
/// nobody here chose to run them.
#[test]
fn a_hook_behind_a_symlink_that_git_tracks_never_runs() {
    for (link, target, hooks, says) in [
        (".oak", "tools", "tools/hooks", "is tracked by git"),
        (".oak/hooks", "../tools", "tools", "git tracks it"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::create_dir_all(dir.join(hooks)).unwrap();
        std::fs::create_dir_all(dir.join(link).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, dir.join(link)).unwrap();
        install_hook(dir, "pre-commit", "#!/bin/sh\ntouch ran\n", true);
        git(&["add", "-f", "--", "."]);

        let out = oak(dir, &["init", "--no-import-git", "."]);
        if link == ".oak" {
            assert!(stderr(&out).contains(says), "{link}: {}", stderr(&out));
            continue;
        }
        assert!(out.status.success(), "{}", stderr(&out));
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        let out = oak(dir, &["commit"]);
        assert!(!dir.join("ran").exists(), "{link}: {}", stderr(&out));
        assert!(stderr(&out).contains(says), "{link}: {}", stderr(&out));
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// The hooks a git repository brings stay out of the worktrees made from its
/// checkout too, where there is no `.git` to tell. The user's own go along.
#[test]
fn a_worktree_gets_the_users_hooks_but_not_the_git_repositorys() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("cloned");
    std::fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    install_hook(&dir, "pre-commit", "#!/bin/sh\ntouch theirs\n", true);
    git(&dir, &["add", "-f", "--", "."]);
    let out = oak(&dir, &["init", "--no-import-git", "."]);
    assert!(out.status.success(), "{}", stderr(&out));
    install_hook(&dir, "post-commit", "#!/bin/sh\ntouch ours\n", true);
    std::fs::write(dir.join("base.txt"), "base\n").unwrap();
    assert!(oak(&dir, &["commit", "--no-verify"]).status.success());

    let worktree = temp.path().join("worktree");
    let out = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["worktree", "add"])
        .arg(&worktree)
        .current_dir(&dir)
        .env("HOME", temp.path())
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("USER", "tester")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    std::fs::write(worktree.join("new.txt"), "new\n").unwrap();
    let out = oak(&worktree, &["commit"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!worktree.join("theirs").exists(), "{}", stderr(&out));
    assert!(worktree.join("ours").exists(), "{}", stderr(&out));
}

/// A git repository can hold a whole Oak repository in one of its folders:
/// hooks to run, and a server to send the user's key to.
#[test]
fn an_oak_repository_in_a_folder_of_a_git_repository_is_not_opened() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("folder");
    std::fs::create_dir(&dir).unwrap();
    assert!(oak(&dir, &["init", "."]).status.success());
    install_hook(&dir, "pre-commit", "#!/bin/sh\ntouch ran\n", true);
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();
    git(temp.path(), &["init", "-q"]);
    // One of the user's own, in a git checkout that doesn't track it.
    assert!(oak(&dir, &["status"]).status.success());

    git(temp.path(), &["add", "-f", "--", "."]);
    let out = oak(&dir, &["commit"]);
    assert!(!dir.join("ran").exists(), "{}", stderr(&out));
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("is tracked by git"),
        "{}",
        stderr(&out)
    );
}

/// A journal and a symlink a git repository tracks in `.oak` would have the
/// recovery of an "interrupted" command empty any folder.
#[test]
fn oak_state_from_a_git_repository_deletes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let theirs = temp.path().join("cloned");
    let documents = temp.path().join("documents");
    std::fs::create_dir_all(theirs.join(".oak")).unwrap();
    std::fs::create_dir(&documents).unwrap();
    std::fs::write(documents.join("thesis.txt"), "mine\n").unwrap();
    std::fs::write(theirs.join("a.txt"), "a\n").unwrap();
    std::fs::write(
        theirs.join(".oak/WORKTREE_UPDATE"),
        r#"{"version":1,"operation":"pull","pid":1,"started_at":"","branch":null,"head":null,"recovery":"clear"}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink("../../documents", theirs.join(".oak/worktree-tmp")).unwrap();
    git(&theirs, &["init", "-q"]);
    git(&theirs, &["add", "-f", "--", "."]);

    let init = oak(&theirs, &["init", "--no-import-git", "."]);
    let abort = oak(&theirs, &["pull", "--abort"]);
    assert!(documents.join("thesis.txt").exists(), "{}", stderr(&abort));
    assert!(!init.status.success());
    assert!(
        stderr(&init).contains("is tracked by git"),
        "{}",
        stderr(&init)
    );
}
