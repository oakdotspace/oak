//! Git import (`oak init --import-git`, `oak clone <git-url>`) and
//! `oak export`, end to end through the real binary and the real `git`.
//!
//! The strongest check is the round trip: a git history imported into Oak and
//! exported again comes back as the same git commits, ids and all.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

/// A sandbox with its own HOME, so neither git nor oak reads the developer's
/// config, credentials or hooks.
struct Sandbox {
    temp: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("home")).unwrap();
        Sandbox { temp }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn home(&self) -> PathBuf {
        self.path("home")
    }

    fn oak(&self, dir: &Path, args: &[&str]) -> Output {
        self.oak_env(dir, args, &[])
    }

    fn oak_env(&self, dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_oak"));
        cmd.args(args)
            .current_dir(dir)
            .env("HOME", self.home())
            .env("OAK_NO_UPDATE_CHECK", "1")
            .env("USER", "tester")
            .env("GIT_CONFIG_GLOBAL", self.home().join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("OAK_API_KEY")
            .env_remove("OAK_REMOTE")
            .stdin(std::process::Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("run oak")
    }

    fn oak_ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.oak(dir, args);
        assert!(
            out.status.success(),
            "oak {args:?} failed ({}):\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn oak_json(&self, dir: &Path, args: &[&str]) -> Value {
        let stdout = self.oak_ok(dir, args);
        serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{e}: {stdout}"))
    }

    /// `git` with a fixed identity and clock: every commit made through here
    /// has the same author and committer, at `date` seconds, in UTC.
    fn git_at(&self, dir: &Path, date: i64, args: &[&str]) -> String {
        let stamp = format!("{date} +0000");
        let out = Command::new("git")
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("HOME", self.home())
            .env("GIT_CONFIG_GLOBAL", self.home().join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ada Lovelace")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_NAME", "Ada Lovelace")
            .env("GIT_COMMITTER_EMAIL", "ada@example.com")
            .env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        self.git_at(dir, 1_700_000_000, args)
    }
}

fn write(dir: &Path, path: &str, content: &str) {
    let full = dir.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, content).unwrap();
}

#[cfg(unix)]
fn make_executable(dir: &Path, path: &str) {
    use std::os::unix::fs::PermissionsExt;
    let full = dir.join(path);
    let mut perms = fs::metadata(&full).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(full, perms).unwrap();
}

/// A git history with most of what real repositories hold: nested files,
/// an executable, a symlink, names with spaces, quotes and non-ASCII, a
/// rename, a delete, a tracked file an ignore pattern matches, line-ending
/// attributes, and a merge of two lines of work.
#[cfg(unix)]
fn rich_git_repo(sb: &Sandbox, dir: &Path) {
    let clock = std::cell::Cell::new(1_700_000_000i64);
    let tick = || {
        clock.set(clock.get() + 60);
        clock.get()
    };
    let commit = |sb: &Sandbox, msg: &str| {
        let t = tick();
        sb.git_at(dir, t, &["add", "-A", "-f"]);
        sb.git_at(dir, t, &["commit", "-q", "-m", msg]);
    };
    fs::create_dir_all(dir).unwrap();
    sb.git(dir, &["init", "-q"]);
    write(dir, "README.md", "# demo\n");
    write(dir, "src/lib.rs", "pub fn a() {}\n");
    write(dir, "scripts/run.sh", "#!/bin/sh\necho hi\n");
    make_executable(dir, "scripts/run.sh");
    std::os::unix::fs::symlink("README.md", dir.join("link-to-readme")).unwrap();
    // Include a commit that fast-import cannot reconstruct from Oak's
    // normalized author, committer time and message alone.
    sb.git(dir, &["add", "-A"]);
    let status = Command::new("git")
        .current_dir(dir)
        .env("HOME", sb.home())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Grace Hopper")
        .env("GIT_AUTHOR_EMAIL", "grace@example.com")
        .env("GIT_AUTHOR_DATE", "1699900000 +0530")
        .env("GIT_COMMITTER_NAME", "Merge Bot")
        .env("GIT_COMMITTER_EMAIL", "bot@example.com")
        .env("GIT_COMMITTER_DATE", "1700000000 -0800")
        .args(["commit", "-q", "--allow-empty-message", "-m", ""])
        .status()
        .unwrap();
    assert!(status.success());

    write(dir, "docs/a file with spaces.md", "spaces\n");
    write(dir, "docs/\"quoted\".txt", "quotes\n");
    write(dir, "docs/日本語.txt", "unicode\n");
    write(dir, ".gitignore", "build/\n");
    write(dir, "build/keep.txt", "tracked though ignored\n");
    write(dir, ".gitattributes", "*.bat text eol=crlf\n");
    write(dir, "win.bat", "echo one\necho two\n");
    commit(sb, "second\n\nwith a body\n");

    sb.git(dir, &["checkout", "-q", "-b", "side"]);
    write(dir, "side.txt", "from side\n");
    commit(sb, "side work");
    sb.git(dir, &["checkout", "-q", "main"]);
    fs::rename(dir.join("src/lib.rs"), dir.join("src/core.rs")).unwrap();
    fs::remove_file(dir.join("docs/\"quoted\".txt")).unwrap();
    commit(sb, "rename and delete");
    sb.git_at(
        dir,
        tick(),
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    write(dir, "after.txt", "after merge\n");
    commit(sb, "after merge");
}

fn git_log(sb: &Sandbox, dir: &Path) -> Vec<String> {
    sb.git(dir, &["log", "--format=%H", "--topo-order", "HEAD"])
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(unix)]
#[test]
fn import_then_export_reproduces_the_same_git_commits() {
    let sb = Sandbox::new();
    let source = sb.path("source");
    rich_git_repo(&sb, &source);
    let original = git_log(&sb, &source);

    // Import a copy, so the source stays a reference.
    let work = sb.path("work");
    sb.git(
        sb.temp.path(),
        &[
            "clone",
            "-q",
            source.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    let receipt = sb.oak_json(&work, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], original.len());
    assert_eq!(
        receipt["git_import"]["skipped_paths"],
        serde_json::json!([])
    );
    assert_eq!(receipt["git_import"]["shallow_git_history"], false);

    let out = sb.path("out");
    sb.oak_ok(
        &work,
        &["export", out.to_str().unwrap(), "--git-branch", "main"],
    );
    assert_eq!(git_log(&sb, &out), original, "same commits, same ids");
    assert_eq!(
        sb.git(&out, &["rev-parse", "HEAD^{tree}"]),
        sb.git(&source, &["rev-parse", "HEAD^{tree}"])
    );
    // The export's working tree is checked out and clean.
    assert_eq!(sb.git(&out, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(out.join("build/keep.txt")).unwrap(),
        "tracked though ignored\n"
    );
    assert!(fs::symlink_metadata(out.join("link-to-readme"))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Git wrote these files with CRLF itself; nobody edited them.
#[test]
#[ignore = "BUG: an import from a git checkout with core.autocrlf shows every text file as modified"]
fn importing_a_checkout_git_wrote_with_crlf_starts_clean() {
    let sb = Sandbox::new();
    let work = sb.path("work");
    fs::create_dir(&work).unwrap();
    sb.git(&work, &["init", "-q", "-b", "main"]);
    write(&work, "a.txt", "one\ntwo\n");
    sb.git(&work, &["add", "a.txt"]);
    sb.git(&work, &["commit", "-q", "-m", "a"]);
    sb.git(&work, &["config", "core.autocrlf", "true"]);
    fs::remove_file(work.join("a.txt")).unwrap();
    sb.git(&work, &["checkout", "-q", "--", "a.txt"]);
    assert_eq!(fs::read(work.join("a.txt")).unwrap(), b"one\r\ntwo\r\n");

    sb.oak_json(&work, &["init", "--import-git", "--json"]);
    let status = sb.oak_json(&work, &["status", "--json"]);
    assert_eq!(
        status["working_changes"]["changes"],
        serde_json::json!([]),
        "{status}"
    );
}

#[test]
fn oak_checkpoint_descends_from_original_raw_git_commit() {
    let sb = Sandbox::new();
    let work = sb.path("work");
    fs::create_dir(&work).unwrap();
    sb.git(&work, &["init", "-q"]);
    write(&work, "a", "before");
    sb.git(&work, &["add", "a"]);
    let tree = sb.git(&work, &["write-tree"]);
    // An extra header and no trailing newline cannot be expressed by the
    // normal fast-import writer. The original .git must not be required.
    let raw = format!("tree {tree}\nauthor A <a@example.com> 1700000000 +0000\ncommitter B <b@example.com> 1700000001 +0100\nx-custom hello\n continuation\n\nno newline");
    write(sb.temp.path(), "raw", &raw);
    let id = sb.git(&work, &["hash-object", "-w", "-t", "commit", "../raw"]);
    sb.git(&work, &["update-ref", "HEAD", &id]);
    sb.oak_json(&work, &["init", "--import-git", "--json"]);
    fs::rename(work.join(".git"), sb.path("original.git")).unwrap();
    write(&work, "a", "after");
    sb.oak_ok(&work, &["commit"]);
    let out = sb.path("out");
    sb.oak_ok(&work, &["export", out.to_str().unwrap()]);
    assert_eq!(sb.git(&out, &["rev-parse", "HEAD^"]), id);
    assert_eq!(sb.git(&out, &["show", "HEAD:a"]), "after");
    assert_eq!(sb.git(&out, &["for-each-ref", "refs/oak-export"]), "");
    sb.git(&out, &["fsck", "--no-dangling"]);
}

#[cfg(unix)]
#[test]
fn import_leaves_the_working_tree_and_uncommitted_work_alone() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "a.txt", "committed\n");
    sb.git(&dir, &["add", "-A"]);
    sb.git(&dir, &["commit", "-q", "-m", "one"]);
    write(&dir, "a.txt", "edited, not committed\n");
    write(&dir, "new.txt", "untracked\n");

    sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(
        fs::read_to_string(dir.join("a.txt")).unwrap(),
        "edited, not committed\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("new.txt")).unwrap(),
        "untracked\n"
    );
    let status = sb.oak_json(&dir, &["status", "--json"]);
    let changed: Vec<&str> = status["working_changes"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert!(changed.contains(&"a.txt"), "{status}");
    assert!(changed.contains(&"new.txt"), "{status}");
}

/// Paths `oak status --json` reports changed, with their status.
fn status_changes(sb: &Sandbox, dir: &Path) -> Vec<(String, String)> {
    let status = sb.oak_json(dir, &["status", "--json"]);
    status["working_changes"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["path"].as_str().unwrap().to_string(),
                c["status"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// A `git clone --no-checkout` has history but no files on disk. Importing it
/// must not leave every file reading as deleted, or the next `oak commit`
/// would delete the whole tree.
#[cfg(unix)]
#[test]
fn import_of_a_no_checkout_clone_writes_the_tip_and_status_is_clean() {
    let sb = Sandbox::new();
    let src = sb.path("src");
    fs::create_dir_all(&src).unwrap();
    sb.git(&src, &["init", "-q"]);
    write(&src, "a.txt", "a\n");
    write(&src, "dir/nested/b.txt", "b\n");
    write(&src, "run.sh", "#!/bin/sh\n");
    make_executable(&src, "run.sh");
    std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
    sb.git(&src, &["add", "-A"]);
    sb.git(&src, &["commit", "-q", "-m", "one"]);

    let dir = sb.path("copy");
    sb.git(
        sb.temp.path(),
        &[
            "clone",
            "-q",
            "--no-checkout",
            src.to_str().unwrap(),
            "copy",
        ],
    );
    assert!(!dir.join("a.txt").exists());

    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(
        receipt["git_import"]["checked_out_file_count"], 4,
        "{receipt}"
    );
    assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");
    assert_eq!(
        fs::read_to_string(dir.join("dir/nested/b.txt")).unwrap(),
        "b\n"
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(dir.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "run.sh stays executable");
    assert_eq!(
        fs::read_link(dir.join("link")).unwrap(),
        PathBuf::from("a.txt")
    );
    assert_eq!(status_changes(&sb, &dir), Vec::<(String, String)>::new());
}

/// In a sparse checkout, the files git skipped are written, while a file the
/// user deleted (`rm`) or removed with `git rm` stays deleted, and edits stay.
#[cfg(unix)]
#[test]
fn import_of_a_sparse_checkout_writes_skipped_files_and_keeps_user_deletions() {
    let sb = Sandbox::new();
    let src = sb.path("src");
    fs::create_dir_all(&src).unwrap();
    sb.git(&src, &["init", "-q"]);
    write(&src, "keep/a.txt", "a\n");
    write(&src, "keep/gone.txt", "gone\n");
    write(&src, "keep/unstaged-rm.txt", "rm\n");
    write(&src, "keep/edited.txt", "original\n");
    write(&src, "skipped/b.txt", "b\n");
    sb.git(&src, &["add", "-A"]);
    sb.git(&src, &["commit", "-q", "-m", "one"]);

    let dir = sb.path("copy");
    sb.git(
        sb.temp.path(),
        &[
            "clone",
            "-q",
            "--no-checkout",
            src.to_str().unwrap(),
            "copy",
        ],
    );
    sb.git(&dir, &["sparse-checkout", "set", "--cone", "keep"]);
    sb.git(&dir, &["checkout", "-q", "main"]);
    assert!(dir.join("keep/a.txt").exists());
    assert!(!dir.join("skipped/b.txt").exists(), "git skipped it");
    sb.git(&dir, &["rm", "-q", "keep/gone.txt"]);
    fs::remove_file(dir.join("keep/unstaged-rm.txt")).unwrap();
    write(&dir, "keep/edited.txt", "edited\n");

    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(
        receipt["git_import"]["checked_out_file_count"], 1,
        "{receipt}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("skipped/b.txt")).unwrap(),
        "b\n"
    );
    assert!(!dir.join("keep/gone.txt").exists());
    assert!(!dir.join("keep/unstaged-rm.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.join("keep/edited.txt")).unwrap(),
        "edited\n"
    );
    let mut changes = status_changes(&sb, &dir);
    changes.sort();
    assert_eq!(
        changes,
        vec![
            ("keep/edited.txt".to_string(), "modified".to_string()),
            ("keep/gone.txt".to_string(), "deleted".to_string()),
            ("keep/unstaged-rm.txt".to_string(), "deleted".to_string()),
        ]
    );
}

/// A normal checkout has nothing git never checked out: nothing is written.
#[test]
fn import_of_a_full_checkout_writes_nothing() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "a.txt", "a\n");
    sb.git(&dir, &["add", "-A"]);
    sb.git(&dir, &["commit", "-q", "-m", "one"]);
    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(
        receipt["git_import"]["checked_out_file_count"], 0,
        "{receipt}"
    );
}

#[test]
fn init_without_a_terminal_asks_for_a_decision_about_git_history() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "a.txt", "a\n");
    sb.git(&dir, &["add", "-A"]);
    sb.git(&dir, &["commit", "-q", "-m", "one"]);

    let out = sb.oak(&dir, &["init", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"]["code"], "invalid_argument");
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--import-git"));
    assert!(!dir.join(".oak").exists(), "nothing created");

    // Starting empty beside git is an explicit choice.
    let receipt = sb.oak_json(&dir, &["init", "--no-import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], 0);
    assert!(dir.join(".git").exists());
}

#[test]
fn import_git_needs_a_git_repository() {
    let sb = Sandbox::new();
    let dir = sb.path("plain");
    fs::create_dir_all(&dir).unwrap();
    let out = sb.oak(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!dir.join(".oak").exists());
}

/// A git repository at `name` with one commit on `main`.
fn one_commit_repo(sb: &Sandbox, name: &str) -> PathBuf {
    let dir = sb.path(name);
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    commit_file(sb, &dir, "a.txt", "a\n");
    dir
}

fn commit_file(sb: &Sandbox, dir: &Path, path: &str, content: &str) {
    write(dir, path, content);
    sb.git(dir, &["add", "-A"]);
    sb.git(dir, &["commit", "-q", "-m", path]);
}

/// What `oak` printed, after checking how it exited.
fn said(out: &Output, code: i32) -> String {
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(code), "{said}");
    said
}

#[test]
fn an_import_lists_what_stays_in_git_and_leaves_it_there() {
    let sb = Sandbox::new();
    let dir = one_commit_repo(&sb, "repo");
    sb.git(&dir, &["tag", "v1"]);
    sb.git(&dir, &["branch", "merged"]);
    sb.git(&dir, &["switch", "-q", "-c", "wip"]);
    commit_file(&sb, &dir, "wip.txt", "wip\n");
    write(&dir, "wip.txt", "later\n");
    sb.git(&dir, &["stash", "-q"]);
    sb.git(&dir, &["switch", "-q", "main"]);

    // Piped, so an agent reads the same thing a person does.
    let text = said(&sb.oak(&dir, &["init", "--import-git"]), 0);
    assert!(
        text.contains("1 commit(s) from git branch main as main"),
        "{text}"
    );
    assert!(
        text.contains("Not imported: branches with other commits (wip), 1 tag(s), 1 stash(es)."),
        "{text}"
    );
    assert_eq!(sb.git(&dir, &["stash", "list"]).lines().count(), 1);

    fs::remove_dir_all(dir.join(".oak")).unwrap();
    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    let import = &receipt["git_import"];
    assert_eq!(import["git_branch"], "main");
    assert_eq!(import["git_commit"], sb.git(&dir, &["rev-parse", "HEAD"]));
    assert_eq!(
        import["not_imported"],
        serde_json::json!({"branches": ["wip"], "tag_count": 1, "stash_count": 1})
    );
}

/// What git has checked out becomes `main`, so a side branch or an old
/// commit isn't taken for it unasked.
#[test]
fn an_import_refuses_a_checkout_that_isnt_the_default_branch() {
    let sb = Sandbox::new();
    let dir = one_commit_repo(&sb, "repo");
    // At the same commit there is nothing to mix up.
    sb.git(&dir, &["switch", "-q", "-c", "wip"]);
    sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    fs::remove_dir_all(dir.join(".oak")).unwrap();

    commit_file(&sb, &dir, "wip.txt", "wip\n");
    let refused = |dir: &Path, what: &str| {
        let text = said(&sb.oak(dir, &["init", "--import-git"]), 2);
        assert!(text.contains(what), "{text}");
        assert!(!dir.join(".oak").exists(), "nothing created");
    };
    refused(&dir, "branch wip checked out, not main");
    sb.git(&dir, &["switch", "-q", "main"]);
    commit_file(&sb, &dir, "b.txt", "b\n");
    sb.git(&dir, &["switch", "-q", "--detach", "HEAD~1"]);
    refused(&dir, "checked out, not main");

    // A clone knows its remote's default branch, whatever it's called.
    sb.git(&dir, &["switch", "-q", "wip"]);
    let clone = sb.path("clone");
    sb.git(
        sb.temp.path(),
        &[
            "clone",
            "-q",
            dir.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    sb.git(&clone, &["switch", "-q", "main"]);
    refused(&clone, "branch main checked out, not wip");
    sb.git(&clone, &["switch", "-q", "wip"]);
    let receipt = sb.oak_json(&clone, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["git_import"]["git_branch"], "wip");
    fs::remove_dir_all(clone.join(".oak")).unwrap();

    // Until the remote renames it, and the old name is pruned.
    sb.git(&clone, &["switch", "-q", "main"]);
    sb.git(&clone, &["update-ref", "-d", "refs/remotes/origin/wip"]);
    sb.oak_json(&clone, &["init", "--import-git", "--json"]);
}

#[test]
fn init_in_a_folder_of_a_git_repository_names_the_repository() {
    let sb = Sandbox::new();
    let dir = one_commit_repo(&sb, "repo");
    let sub = dir.join("src");
    fs::create_dir_all(&sub).unwrap();
    let root = dir.canonicalize().unwrap().display().to_string();
    // Windows' own spelling of it, which Oak doesn't print.
    let root = root.trim_start_matches(r"\\?\");
    for args in [&["init"][..], &["init", "--import-git"]] {
        let text = said(&sb.oak(&sub, args), 2);
        assert!(
            text.contains(&format!("inside the git repository at {root}")),
            "{text}"
        );
        assert!(!sub.join(".oak").exists(), "nothing created");
    }
    sb.oak_json(&sub, &["init", "--no-import-git", "--json"]);
}

/// Dotfiles kept in git in the home directory say nothing about projects.
/// Unix only: on Windows a test can't move the home directory.
#[cfg(unix)]
#[test]
fn init_under_a_home_directory_kept_in_git_starts_a_repository() {
    let sb = Sandbox::new();
    sb.git(&sb.home(), &["init", "-q"]);
    let project = sb.home().join("project");
    fs::create_dir_all(&project).unwrap();
    sb.oak_json(&project, &["init", "--json"]);
}

/// A submodule or a linked worktree has a `.git` file, which no tree holds.
#[test]
fn a_submodules_git_file_is_never_committed() {
    let sb = Sandbox::new();
    let dir = one_commit_repo(&sb, "repo");
    sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    write(&dir, "vendor/sub/.git", "gitdir: ../../.git/modules/sub\n");
    write(&dir, "vendor/sub/s.txt", "s\n");
    assert_eq!(
        status_changes(&sb, &dir)
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["vendor/sub/s.txt"]
    );
    sb.oak_ok(&dir, &["commit"]);
    let out = sb.path("out");
    sb.oak_ok(&dir, &["export", out.to_str().unwrap()]);
    assert!(out.join("vendor/sub/s.txt").exists());
}

#[test]
fn git_lfs_pointers_are_reported() {
    let sb = Sandbox::new();
    let dir = one_commit_repo(&sb, "repo");
    write(&dir, "art/.gitattributes", "*.bin filter=lfs -text\n");
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 12345\n",
        "4d".repeat(32)
    );
    write(&dir, "art/big.bin", &pointer);
    write(&dir, "art/small.txt", "small\n");
    // Stored as it is, whether or not git-lfs is installed here.
    sb.git(&dir, &["-c", "filter.lfs.clean=cat", "add", "-A"]);
    sb.git(&dir, &["commit", "-q", "-m", "lfs"]);

    let out = sb.oak(&dir, &["init", "--import-git", "--json"]);
    let text = said(&out, 0);
    assert!(text.contains("1 file(s) are Git LFS pointers"), "{text}");
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        receipt["git_import"]["lfs_pointers"],
        serde_json::json!(["art/big.bin"])
    );
}

#[test]
fn importing_an_empty_git_repository_makes_an_empty_oak_repository() {
    let sb = Sandbox::new();
    let dir = sb.path("empty");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], 0);
    sb.oak_json(&dir, &["status", "--json"]);
}

#[test]
fn a_shallow_git_clone_imports_from_its_oldest_fetched_commit() {
    let sb = Sandbox::new();
    let source = sb.path("source");
    fs::create_dir_all(&source).unwrap();
    sb.git(&source, &["init", "-q"]);
    for i in 0..5 {
        write(&source, "n.txt", &format!("{i}\n"));
        sb.git_at(&source, 1_700_000_000 + i, &["add", "-A"]);
        sb.git_at(
            &source,
            1_700_000_000 + i,
            &["commit", "-q", "-m", &format!("c{i}")],
        );
    }
    let shallow = sb.path("shallow");
    let url = format!("file://{}", source.display());
    sb.git(
        sb.temp.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "2",
            &url,
            shallow.to_str().unwrap(),
        ],
    );

    let receipt = sb.oak_json(&shallow, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], 2);
    assert_eq!(receipt["git_import"]["shallow_git_history"], true);

    let out = sb.path("out");
    sb.oak_ok(
        &shallow,
        &["export", out.to_str().unwrap(), "--git-branch", "main"],
    );
    // The oldest commit has no parent in the export (git's shallow commit
    // still names one), so ids differ from there on; the content doesn't.
    assert_eq!(git_log(&sb, &out).len(), 2);
    assert_eq!(
        sb.git(&out, &["rev-parse", "HEAD^{tree}"]),
        sb.git(&shallow, &["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(
        sb.git(&out, &["log", "--format=%s"]),
        sb.git(&shallow, &["log", "--format=%s"])
    );
}

/// Paths git allows but Oak can't track are left out of every commit, listed
/// in the receipt, and the rest of the history still imports and exports.
#[test]
fn untrackable_paths_are_left_out_and_reported() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "ok.txt", "fine\n");
    write(&dir, ".oak/hooks/pre-commit", "#!/bin/sh\nexit 1\n");
    write(&dir, ".oak/attributes", "*.bin binary\n");
    write(&dir, "nested/.oak/oak.db", "not a repository\n");
    write(&dir, "deep/.oakroot", "x\n");
    sb.git(&dir, &["add", "-A", "-f"]);
    sb.git(&dir, &["commit", "-q", "-m", "plants things"]);
    // Gone from the checkout before import, still in the history.
    sb.git(&dir, &["rm", "-q", "-r", ".oak/hooks", "nested", "deep"]);
    sb.git(&dir, &["commit", "-q", "-m", "removes them"]);
    fs::remove_dir_all(dir.join(".oak")).ok();
    sb.git(&dir, &["checkout", "-q", "--", ".oak/attributes"]);

    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], 2);
    let skipped: Vec<&str> = receipt["git_import"]["skipped_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["path"].as_str().unwrap())
        .collect();
    assert!(skipped.contains(&".oak/hooks"), "{skipped:?}");
    assert!(skipped.contains(&"nested/.oak"), "{skipped:?}");
    assert!(skipped.contains(&"deep/.oakroot"), "{skipped:?}");
    assert!(!skipped.contains(&".oak/attributes"), "{skipped:?}");

    let out = sb.path("out");
    sb.oak_ok(&dir, &["export", out.to_str().unwrap()]);
    let first = sb.git(&out, &["ls-tree", "-r", "--name-only", "HEAD~1"]);
    assert_eq!(
        first.lines().collect::<Vec<_>>(),
        [".oak/attributes", "ok.txt"],
        "the first commit keeps what Oak can track"
    );
}

/// A backslash is a separator to Oak. Files and folders with one in their name
/// are left out of an import at any depth, also when only history has them, and
/// the rest is as usable as any other import.
#[cfg(unix)]
#[test]
fn names_with_a_backslash_are_left_out_and_listed() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "ok.txt", "one\n");
    write(&dir, "deep/er/back\\slash", "x\n");
    write(&dir, "fold\\er/inside", "x\n");
    sb.git(&dir, &["add", "-A"]);
    sb.git(&dir, &["commit", "-q", "-m", "odd names"]);
    sb.git(&dir, &["rm", "-q", "-r", "deep", "fold\\er"]);
    write(&dir, "at\\tip", "x\n");
    sb.git(&dir, &["add", "-A"]);
    sb.git(&dir, &["commit", "-q", "-m", "only one left"]);

    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    let skipped: Vec<&str> = receipt["git_import"]["skipped_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["path"].as_str().unwrap())
        .collect();
    assert_eq!(skipped, ["at\\tip", "deep/er/back\\slash", "fold\\er"]);

    // What is still on disk is named, with what to do about it.
    let out = sb.oak(&dir, &["status"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("at\\\\tip") && stderr.contains(".oakignore"),
        "{stderr}"
    );
    fs::rename(dir.join("at\\tip"), dir.join("renamed")).unwrap();
    assert_eq!(sb.oak_ok(&dir, &["status"]), "A renamed\n");

    let out = sb.path("out");
    sb.oak_ok(&dir, &["export", out.to_str().unwrap()]);
    for commit in ["HEAD", "HEAD~1"] {
        let files = sb.git(&out, &["ls-tree", "-r", "--name-only", commit]);
        assert_eq!(files, "ok.txt", "{commit}");
    }
}

/// `oak clone <git-url>` refuses a repository whose checkout would plant a
/// hook Oak runs, and leaves nothing behind.
#[test]
fn clone_refuses_a_planted_hook_and_cleans_up() {
    let sb = Sandbox::new();
    let source = sb.path("source");
    fs::create_dir_all(&source).unwrap();
    sb.git(&source, &["init", "-q"]);
    write(&source, ".oak/hooks/pre-commit", "#!/bin/sh\n");
    write(&source, "a.txt", "a\n");
    sb.git(&source, &["add", "-A", "-f"]);
    sb.git(&source, &["commit", "-q", "-m", "hook"]);

    let dest = sb.path("dest");
    let url = format!("file://{}/.git", source.display());
    let out = sb.oak(sb.temp.path(), &["clone", &url, dest.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains(".oak/hooks"));
    assert!(!dest.exists(), "the destination is removed");
}

#[test]
fn clone_imports_a_git_url() {
    let sb = Sandbox::new();
    let source = sb.path("source");
    fs::create_dir_all(&source).unwrap();
    sb.git(&source, &["init", "-q"]);
    write(&source, "a.txt", "a\n");
    sb.git(&source, &["add", "-A"]);
    sb.git(&source, &["commit", "-q", "-m", "one"]);

    let dest = sb.path("dest");
    let url = format!("file://{}/.git", source.display());
    sb.oak_ok(sb.temp.path(), &["clone", &url, dest.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "a\n");
    let status = sb.oak_json(&dest, &["status", "--json", "--compact"]);
    assert_eq!(status["dirty"], false, "{status}");

    let out = sb.path("out");
    sb.oak_ok(
        &dest,
        &["export", out.to_str().unwrap(), "--git-branch", "main"],
    );
    assert_eq!(git_log(&sb, &out), git_log(&sb, &source));
}

/// A local git folder is cloned from its path, or from its `.git`, and
/// flags that would be ignored are refused.
#[test]
fn clone_takes_a_local_git_folder() {
    let sb = Sandbox::new();
    one_commit_repo(&sb, "source");
    let here = sb.path("here");
    fs::create_dir_all(&here).unwrap();
    for (name, dest) in [("../source", "source"), ("../source/.git", "again")] {
        let mut args = vec!["clone", name];
        if dest == "again" {
            args.push(dest);
        }
        let text = said(&sb.oak(&here, &args), 0);
        assert!(text.contains("from git branch main as main"), "{text}");
        assert!(here.join(dest).join("a.txt").exists());
    }
    for flag in [
        &["--shallow"][..],
        &["--server", "http://127.0.0.1:9"],
        &["--allow-legacy-scope"],
    ] {
        let args = [&["clone", "../source", "third"][..], flag].concat();
        let text = said(&sb.oak(&here, &args), 2);
        assert!(
            text.contains("only supported for Oak repositories"),
            "{text}"
        );
    }
    assert!(!here.join("third").exists());
}

/// Oak's own history (checkpoints with no message, deletes, mode changes)
/// exports commit for commit, and exporting twice gives the same ids.
#[cfg(unix)]
#[test]
fn export_of_oak_history_is_faithful_and_deterministic() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.oak_json(&dir, &["init", "--json"]);
    write(&dir, "a.txt", "one\n");
    write(&dir, "dir/b.txt", "b\n");
    sb.oak_ok(&dir, &["commit"]);
    make_executable(&dir, "a.txt");
    fs::remove_file(dir.join("dir/b.txt")).unwrap();
    write(&dir, "c.txt", "c\n");
    sb.oak_ok(&dir, &["commit"]);

    let one = sb.path("one");
    let two = sb.path("two");
    sb.oak_ok(&dir, &["export", one.to_str().unwrap()]);
    sb.oak_ok(&dir, &["export", two.to_str().unwrap()]);
    assert_eq!(git_log(&sb, &one).len(), 2);
    assert_eq!(git_log(&sb, &one), git_log(&sb, &two), "deterministic");

    let tip = sb.git(&one, &["ls-tree", "-r", "HEAD"]);
    assert!(
        tip.contains("100755 blob") && tip.contains("\ta.txt"),
        "{tip}"
    );
    assert!(tip.contains("\tc.txt"), "{tip}");
    assert!(!tip.contains("dir/b.txt"), "{tip}");
    let first = sb.git(&one, &["ls-tree", "-r", "--name-only", "HEAD~1"]);
    assert_eq!(first.lines().collect::<Vec<_>>(), ["a.txt", "dir/b.txt"]);
    // A checkpoint has no message; git gets a placeholder naming it.
    assert!(sb
        .git(&one, &["log", "-1", "--format=%s"])
        .starts_with("oak: "));
}

/// Older versions of Oak committed the `.git` file of a git worktree or
/// submodule, which no checkout writes and git can't hold. The next commit
/// takes it off the branch, leaves the file, and nothing is stuck after that.
#[test]
fn a_branch_with_a_git_link_file_heals_with_the_next_commit() {
    use oak_core::{Commit, FileMode, Manifest, ManifestEntry, Repository, SqliteRepository};

    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(dir.join("lib")).unwrap();
    sb.oak_json(&dir, &["init", "--json"]);
    write(&dir, "lib/a.txt", "a\n");
    write(&dir, "lib/.git", "gitdir: ../elsewhere\n");
    assert_eq!(sb.oak_ok(&dir, &["status"]), "A lib/a.txt\n");
    {
        let repo = SqliteRepository::open(&dir.join(".oak/oak.db")).unwrap();
        let branch = repo.get_current_branch_name().unwrap().unwrap();
        let entry = |path: &str| ManifestEntry {
            path: path.to_string(),
            blob_hash: repo.put_blob(fs::read(dir.join(path)).unwrap()).unwrap(),
            mode: FileMode::Regular,
        };
        let manifest = Manifest::new(vec![entry("lib/.git"), entry("lib/a.txt")]);
        repo.store_manifest(&manifest).unwrap();
        let commit = Commit::new(
            branch.clone(),
            None,
            None,
            manifest.hash.clone(),
            "tester".to_string(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.set_branch_head(&branch, &commit.hash).unwrap();
        repo.set_head(&commit.hash).unwrap();
    }

    assert_eq!(sb.oak_ok(&dir, &["status"]), "D lib/.git\n");
    sb.oak_ok(&dir, &["commit"]);
    assert_eq!(sb.oak_ok(&dir, &["status"]), "");
    assert!(dir.join("lib/.git").exists());

    sb.oak_ok(&dir, &["switch", "-c", "other"]);
    write(&dir, "lib/a.txt", "b\n");
    sb.oak_ok(&dir, &["commit"]);
    let git = sb.path("git");
    let out = sb.oak(&dir, &["export", git.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("git can't hold: lib/.git"), "{stderr}");
    for commit in sb.git(&git, &["rev-list", "HEAD"]).lines() {
        let files = sb.git(&git, &["ls-tree", "-r", "--name-only", commit]);
        assert_eq!(files, "lib/a.txt");
    }
}

/// Export writes every tracked file, whatever the user's git setup says:
/// ignore patterns, a global hook that would fail every commit, signing.
#[test]
fn export_is_not_swayed_by_ignore_rules_hooks_or_signing() {
    let sb = Sandbox::new();
    let hooks = sb.path("hooks");
    write(&hooks, "pre-commit", "#!/bin/sh\nexit 1\n");
    #[cfg(unix)]
    make_executable(&hooks, "pre-commit");
    fs::write(
        sb.home().join(".gitconfig"),
        format!(
            "[core]\n\thooksPath = {}\n[commit]\n\tgpgsign = true\n",
            // Git reads `\` in a config value as an escape.
            hooks.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();

    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.oak_json(&dir, &["init", "--json"]);
    write(&dir, ".gitignore", "*.log\nout/\n");
    write(&dir, "debug.log", "tracked\n");
    write(&dir, ".oakignore", "");
    write(&dir, "out/artifact.txt", "tracked\n");
    sb.oak_ok(&dir, &["commit"]);

    let out = sb.path("out");
    sb.oak_ok(&dir, &["export", out.to_str().unwrap()]);
    let files = sb.git(&out, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert!(files.lines().any(|l| l == "debug.log"), "{files}");
    assert!(files.lines().any(|l| l == "out/artifact.txt"), "{files}");
}

#[test]
fn export_refuses_a_non_empty_destination_and_a_bad_branch_name() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.oak_json(&dir, &["init", "--json"]);
    write(&dir, "a.txt", "a\n");
    sb.oak_ok(&dir, &["commit"]);

    let busy = sb.path("busy");
    write(&busy, "keep.txt", "mine\n");
    let out = sb.oak(&dir, &["export", busy.to_str().unwrap()]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(busy.join("keep.txt")).unwrap(), "mine\n");
    assert!(!busy.join(".git").exists());

    let fresh = sb.path("fresh");
    let out = sb.oak(
        &dir,
        &[
            "export",
            fresh.to_str().unwrap(),
            "--git-branch",
            "bad..name",
        ],
    );
    assert!(!out.status.success());
    assert!(!fresh.exists(), "nothing written for a bad branch name");
}

/// `--force` into an existing git repository rewrites the branch and leaves
/// that repository's working tree alone.
#[test]
fn export_force_overwrites_the_branch_in_an_existing_repository() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.oak_json(&dir, &["init", "--json"]);
    write(&dir, "a.txt", "a\n");
    sb.oak_ok(&dir, &["commit"]);

    let target = sb.path("target");
    fs::create_dir_all(&target).unwrap();
    sb.git(&target, &["init", "-q"]);
    write(&target, "theirs.txt", "theirs\n");
    sb.git(&target, &["add", "-A"]);
    sb.git(&target, &["commit", "-q", "-m", "theirs"]);
    sb.git(&target, &["branch", "exported"]);

    sb.oak_ok(
        &dir,
        &[
            "export",
            target.to_str().unwrap(),
            "--git-branch",
            "exported",
            "--force",
        ],
    );
    assert_eq!(
        sb.git(&target, &["ls-tree", "-r", "--name-only", "exported"]),
        "a.txt"
    );
    assert_eq!(sb.git(&target, &["rev-list", "--count", "exported"]), "1");
    assert_eq!(
        fs::read_to_string(target.join("theirs.txt")).unwrap(),
        "theirs\n"
    );
}

/// Run from a git hook or `git rebase --exec`, which name their own repository
/// in the environment, an export or an import still leaves that one alone.
#[test]
fn a_repository_named_in_the_environment_is_not_touched() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.oak_json(&dir, &["init", "--json"]);
    write(&dir, "a.txt", "a\n");
    sb.oak_ok(&dir, &["commit"]);

    let theirs = one_commit_repo(&sb, "theirs");
    write(&theirs, "uncommitted.txt", "only copy\n");
    sb.git(&theirs, &["add", "uncommitted.txt"]);
    let state = || {
        let refs = sb.git(&theirs, &["for-each-ref"]);
        let status = sb.git(&theirs, &["status", "--porcelain", "--branch"]);
        (
            refs,
            status,
            fs::read_to_string(theirs.join("uncommitted.txt")).ok(),
        )
    };
    let before = state();
    let git_dir = theirs.join(".git");
    let envs = [
        ("GIT_DIR", git_dir.to_str().unwrap()),
        ("GIT_WORK_TREE", theirs.to_str().unwrap()),
        (
            "GIT_INDEX_FILE",
            &git_dir.join("index").display().to_string(),
        ),
    ];

    let out = sb.oak_env(&dir, &["export", "../exported"], &envs);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(state(), before);
    assert_eq!(
        fs::read_to_string(sb.path("exported").join("a.txt")).unwrap(),
        "a\n"
    );

    let url = format!("file://{}", sb.path("exported").display());
    let out = sb.oak_env(&sb.path("home"), &["clone", &url, "../imported"], &envs);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(state(), before);
    assert_eq!(
        fs::read_to_string(sb.path("imported").join("a.txt")).unwrap(),
        "a\n"
    );
}

/// Commit everything in `dir` as an identity and clock `git fast-import`
/// can't rebuild from what Oak keeps (a separate committer, non-UTC offsets,
/// different author and committer times), so an export only reproduces the
/// commit's id when it restores the original bytes.
fn commit_unrebuildable(sb: &Sandbox, dir: &Path, n: i64, message: &str) -> String {
    sb.git(dir, &["add", "-A", "-f"]);
    let msg_file = sb.path(&format!("msg-{n}"));
    fs::write(&msg_file, message).unwrap();
    let out = Command::new("git")
        .current_dir(dir)
        .env("HOME", sb.home())
        .env("GIT_CONFIG_GLOBAL", sb.home().join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Grace Hopper")
        .env("GIT_AUTHOR_EMAIL", "grace@example.com")
        .env("GIT_AUTHOR_DATE", format!("{} +0530", 1_699_900_000 + n))
        .env("GIT_COMMITTER_NAME", "Merge Bot")
        .env("GIT_COMMITTER_EMAIL", "bot@example.com")
        .env("GIT_COMMITTER_DATE", format!("{} -0800", 1_700_000_000 + n))
        .args([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--cleanup=verbatim",
        ])
        .arg("-F")
        .arg(&msg_file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    sb.git(dir, &["rev-parse", "HEAD"])
}

/// The export holds a complete, consistent history: every object reachable,
/// and no staging ref left behind by the restore pass.
fn assert_clean_export(sb: &Sandbox, out: &Path) {
    sb.git(out, &["fsck", "--no-dangling", "--strict"]);
    assert_eq!(sb.git(out, &["for-each-ref", "refs/oak-export"]), "");
}

/// A line only key holders can read, in the stored form a branch description
/// carries it (a sealed blob header is all `notes::split` needs).
fn sealed_note_line() -> String {
    use oak_core::crypt::{notes::SealedNote, BlobHeader, FolderId, BLOB_FORMAT_V2};
    let header = BlobHeader {
        format: BLOB_FORMAT_V2,
        folder: FolderId([7; 16]),
        key_version: 1,
        file_id: [9; 32],
    };
    let mut sealed = header.to_bytes().to_vec();
    sealed.extend_from_slice(b"ciphertext that only key holders open");
    SealedNote(sealed).to_line()
}

/// An imported Git commit whose message carries an encrypted note keeps no
/// original bytes, so export writes it without the note instead of restoring
/// it verbatim. Its descendants then name a new parent, so they are rebuilt
/// too; the commits before it keep their ids.
#[test]
fn export_never_restores_an_imported_commit_carrying_a_private_note() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "a.txt", "a\n");
    let first = commit_unrebuildable(&sb, &dir, 1, "first\n");
    write(&dir, "b.txt", "b\n");
    let note = sealed_note_line();
    let noted = commit_unrebuildable(&sb, &dir, 2, &format!("public text\n\n{note}\n"));
    write(&dir, "c.txt", "c\n");
    let third = commit_unrebuildable(&sb, &dir, 3, "third\n");

    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], 3);

    let out = sb.path("out");
    sb.oak_ok(
        &dir,
        &["export", out.to_str().unwrap(), "--git-branch", "main"],
    );
    let ids = git_log(&sb, &out);
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert_eq!(ids[2], first, "the commit before the note keeps its id");
    assert_ne!(ids[1], noted, "the noted commit is not restored verbatim");
    assert_ne!(ids[0], third, "its descendant names the rebuilt parent");
    assert_eq!(sb.git(&out, &["rev-parse", "HEAD~1^"]), first);

    let message = sb.git(&out, &["log", "-1", "--format=%B", "HEAD~1"]);
    assert!(message.starts_with("public text"), "{message:?}");
    assert!(!message.contains("oak-encrypted-note"), "{message:?}");
    let everything = sb.git(&out, &["log", "--format=%B", "--all"]);
    assert!(!everything.contains("oak-encrypted-note"), "{everything:?}");
    // No object in the export, reachable or not, holds the note.
    let objects = sb.git(&out, &["cat-file", "--batch-all-objects", "--batch"]);
    assert!(!objects.contains("oak-encrypted-note"));
    assert_eq!(sb.git(&out, &["log", "-1", "--format=%s"]), "third");
    assert_eq!(
        sb.git(&out, &["rev-parse", "HEAD^{tree}"]),
        sb.git(&dir, &["rev-parse", "HEAD^{tree}"])
    );
    assert_clean_export(&sb, &out);
}

/// A commit whose tree Oak couldn't keep whole (a path Oak can't track) is
/// rebuilt from what Oak has, never restored. A later commit with the very
/// same tree as its original still names the rebuilt parent, so it is
/// rebuilt too, and the export never points at an object it doesn't hold.
#[test]
fn a_commit_whose_tree_changed_on_import_is_rebuilt_with_its_descendants() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "ok.txt", "fine\n");
    write(&dir, "nested/.oak/oak.db", "not a repository\n");
    let first = commit_unrebuildable(&sb, &dir, 1, "plants a store\n");
    sb.git(&dir, &["rm", "-q", "-r", "nested"]);
    let second = commit_unrebuildable(&sb, &dir, 2, "removes it\n");
    write(&dir, "more.txt", "more\n");
    let third = commit_unrebuildable(&sb, &dir, 3, "more\n");

    let receipt = sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    assert_eq!(receipt["imported_commit_count"], 3);

    let out = sb.path("out");
    sb.oak_ok(
        &dir,
        &["export", out.to_str().unwrap(), "--git-branch", "main"],
    );
    let ids = git_log(&sb, &out);
    assert_eq!(ids.len(), 3, "{ids:?}");
    for (exported, original) in ids.iter().zip([&third, &second, &first]) {
        assert_ne!(exported, original, "{ids:?}");
    }
    assert_eq!(
        sb.git(&out, &["ls-tree", "-r", "--name-only", "HEAD~2"]),
        "ok.txt"
    );
    for rev in ["HEAD", "HEAD~1"] {
        assert_eq!(
            sb.git(&out, &["rev-parse", &format!("{rev}^{{tree}}")]),
            sb.git(&dir, &["rev-parse", &format!("{rev}^{{tree}}")]),
            "{rev} has the original tree"
        );
    }
    assert_eq!(
        sb.git(&out, &["log", "--format=%s"]),
        "more\nremoves it\nplants a store"
    );
    assert_clean_export(&sb, &out);
}

/// `oak clone <git-url>` keeps the original commit bytes as
/// `oak init --import-git` does, so commits fast-import can't rebuild come
/// back with their ids.
#[test]
fn clone_of_a_git_url_keeps_ids_fast_import_cannot_rebuild() {
    let sb = Sandbox::new();
    let source = sb.path("source");
    fs::create_dir_all(&source).unwrap();
    sb.git(&source, &["init", "-q"]);
    write(&source, "a.txt", "a\n");
    commit_unrebuildable(&sb, &source, 1, "one\n");
    write(&source, "b.txt", "b\n");
    commit_unrebuildable(&sb, &source, 2, "two\n\nwith a body");

    let dest = sb.path("dest");
    let url = format!("file://{}/.git", source.display());
    sb.oak_ok(sb.temp.path(), &["clone", &url, dest.to_str().unwrap()]);

    let out = sb.path("out");
    sb.oak_ok(
        &dest,
        &["export", out.to_str().unwrap(), "--git-branch", "main"],
    );
    assert_eq!(git_log(&sb, &out), git_log(&sb, &source));
    assert_clean_export(&sb, &out);
}

/// Restored history plus Oak checkpoints on top exports to the same ids every
/// time, and `--force` over an earlier export leaves its branch where it was.
#[test]
fn exports_of_restored_history_with_checkpoints_are_deterministic() {
    let sb = Sandbox::new();
    let dir = sb.path("repo");
    fs::create_dir_all(&dir).unwrap();
    sb.git(&dir, &["init", "-q"]);
    write(&dir, "a.txt", "a\n");
    commit_unrebuildable(&sb, &dir, 1, "one\n");
    write(&dir, "b.txt", "b\n");
    let imported_tip = commit_unrebuildable(&sb, &dir, 2, "two\n");
    sb.oak_json(&dir, &["init", "--import-git", "--json"]);
    write(&dir, "a.txt", "changed in oak\n");
    sb.oak_ok(&dir, &["commit"]);
    write(&dir, "c.txt", "c\n");
    sb.oak_ok(&dir, &["commit"]);

    let one = sb.path("one");
    let two = sb.path("two");
    sb.oak_ok(
        &dir,
        &["export", one.to_str().unwrap(), "--git-branch", "main"],
    );
    sb.oak_ok(
        &dir,
        &["export", two.to_str().unwrap(), "--git-branch", "main"],
    );
    let ids = git_log(&sb, &one);
    assert_eq!(ids.len(), 4, "{ids:?}");
    assert_eq!(ids, git_log(&sb, &two), "deterministic");
    assert_eq!(
        ids[2], imported_tip,
        "checkpoints descend from the original"
    );

    sb.oak_ok(
        &dir,
        &[
            "export",
            one.to_str().unwrap(),
            "--git-branch",
            "main",
            "--force",
        ],
    );
    assert_eq!(
        git_log(&sb, &one),
        ids,
        "a forced re-export changes nothing"
    );
    assert_clean_export(&sb, &one);
    assert_clean_export(&sb, &two);
}
