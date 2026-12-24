//! New worktrees are filled by cloning the source checkout's unchanged files
//! and removed ones are deleted in the background. Whatever the file system
//! can clone, the result must be what writing every file would give.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use oak_core::{Repository, SqliteRepository};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    src: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = oak_cli::pathutil::canonicalize(temp.path()).unwrap();
        let src = root.join("src");
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(&src).unwrap();
        let fx = Fixture {
            _temp: temp,
            root,
            src,
        };
        fx.ok(&fx.src, &["init"]);
        fx.write(".oakignore", ".env\nbuild/\n");
        fx.write("top.txt", "top\n");
        fx.write("clean/a.txt", "a\n");
        fx.write("clean/deep/b.txt", "b\n");
        fx.write("clean/deep/run.sh", "#!/bin/sh\n");
        fx.chmod("clean/deep/run.sh", 0o755);
        fx.write("mixed/one.txt", "one\n");
        fx.write("mixed/two.txt", "two\n");
        fx.write("mixed/sub/three.txt", "three\n");
        std::os::unix::fs::symlink("a.txt", fx.src.join("clean/link")).unwrap();
        std::os::unix::fs::symlink("deep", fx.src.join("clean/dirlink")).unwrap();
        std::os::unix::fs::symlink("one.txt", fx.src.join("mixed/link")).unwrap();
        fx.ok(&fx.src, &["commit"]);
        // Commit the files' own rows to the stat cache.
        fx.ok(&fx.src, &["status"]);
        fx
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oak"));
        command
            .args(args)
            .current_dir(dir)
            .env("HOME", self.root.join("home"))
            .env_remove("XDG_CONFIG_HOME")
            .env("OAK_REMOTE", "http://127.0.0.1:9")
            .env("USER", "worktree-seed-test")
            .env("OAK_NO_UPDATE_CHECK", "1")
            .stdin(Stdio::null());
        command
    }

    fn oak(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.oak(dir, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        out
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.src.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn chmod(&self, path: &str, mode: u32) {
        fs::set_permissions(self.src.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }

    fn add(&self, name: &str) -> PathBuf {
        self.ok(
            &self.src,
            &["worktree", "add", &format!("../{name}"), "--json"],
        );
        self.root.join(name)
    }

    /// Nothing to commit, by the cache and by re-reading every file.
    fn assert_clean(&self, worktree: &Path) {
        for forget in [false, true] {
            if forget {
                let conn = rusqlite::Connection::open(worktree.join(".oak/oak.db")).unwrap();
                conn.execute("DELETE FROM stat_cache", []).unwrap();
            }
            let out = self.ok(worktree, &["status", "--json"]);
            let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                status["working_changes"]["changes"],
                serde_json::json!([]),
                "forget={forget}: {status}"
            );
        }
    }

    /// What the worktree records as checked out, with the stat cache agreeing
    /// with what is on disk.
    fn assert_cached(&self, worktree: &Path) {
        let repo = SqliteRepository::open(&worktree.join(".oak/oak.db")).unwrap();
        let rows = repo.load_stat_cache().unwrap();
        for (path, row) in &rows {
            let md = fs::symlink_metadata(worktree.join(path)).unwrap();
            // -1 when it was copied in the file system's current tick.
            assert!([md.size() as i64, -1].contains(&row.size), "{path}");
            assert_eq!(
                md.ctime() * 1_000_000_000 + md.ctime_nsec(),
                row.ctime_ns,
                "{path}"
            );
            assert_eq!(md.nlink(), 1, "{path}");
        }
        assert!(rows.contains_key("clean/a.txt"), "{:?}", rows.keys());
    }
}

/// Every path under `root` but `.oak`: folders, links and their targets,
/// files with their permissions and content.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            let md = fs::symlink_metadata(&path).unwrap();
            if rel == ".oak" {
                continue;
            } else if md.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.push(format!("{rel} -> {}", target.display()));
            } else if md.is_dir() {
                out.push(format!("{rel}/"));
                walk(root, &path, out);
            } else {
                let content = fs::read_to_string(&path).unwrap();
                out.push(format!("{rel} {:o} {content:?}", md.mode() & 0o7777));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn wait_gone(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while path.symlink_metadata().is_ok() {
        assert!(Instant::now() < deadline, "{} remains", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn set_aside_folders(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".oak-removed-")
        })
        .collect()
}

#[test]
fn an_unchanged_checkout_is_reproduced_exactly() {
    let fx = Fixture::new();
    let wt = fx.add("wt");
    assert_eq!(tree(&wt), tree(&fx.src));
    fx.assert_cached(&wt);
    fx.assert_clean(&wt);
    // Copies, not shared files: an edit in one is not seen in the other.
    fs::write(wt.join("clean/a.txt"), "edited\n").unwrap();
    assert_eq!(
        fs::read_to_string(fx.src.join("clean/a.txt")).unwrap(),
        "a\n"
    );
}

#[test]
fn only_committed_content_is_copied() {
    let fx = Fixture::new();
    let committed = tree(&fx.src);
    // Dirty, same size and restored mtime included.
    fx.write("mixed/one.txt", "edited longer\n");
    let two = fx.src.join("mixed/two.txt");
    let mtime = fs::metadata(&two).unwrap().modified().unwrap();
    fs::write(&two, "owt\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&two)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    // Untracked and ignored, at the root, in a folder of tracked files, and
    // in folders of their own.
    fx.write(".env", "SECRET=1\n");
    fx.write("clean/deep/.env", "SECRET=2\n");
    fx.write("clean/new.txt", "untracked\n");
    fx.write("build/out.o", "object\n");
    fx.write("mixed/sub/build/out.o", "object\n");
    fx.write("scratch/notes.txt", "untracked\n");
    fs::create_dir_all(fx.src.join("clean/empty")).unwrap();
    // Nested repositories.
    fx.write("mixed/sub/.git/config", "git\n");
    fx.write("clean/nested/.oak/oak.db", "not a database\n");
    // Deleted and replaced.
    fs::remove_file(fx.src.join("top.txt")).unwrap();
    fs::remove_file(fx.src.join("mixed/link")).unwrap();
    std::os::unix::fs::symlink("two.txt", fx.src.join("mixed/link")).unwrap();
    fs::remove_file(fx.src.join("clean/link")).unwrap();
    fx.write("clean/link", "now a file\n");
    fs::remove_dir_all(fx.src.join("mixed/sub")).unwrap();
    std::os::unix::fs::symlink("/", fx.src.join("mixed/sub")).unwrap();

    let wt = fx.add("wt");
    assert_eq!(tree(&wt), committed);
    fx.assert_cached(&wt);
    fx.assert_clean(&wt);
    // And the source still has its own work.
    assert_eq!(fs::read_to_string(&two).unwrap(), "owt\n");
    assert!(fx.src.join(".env").exists());
}

#[test]
fn unusual_permissions_and_hard_links_are_not_carried_over() {
    let fx = Fixture::new();
    let committed = tree(&fx.src);
    fx.chmod("clean/a.txt", 0o600);
    fx.chmod("clean/deep/b.txt", 0o444);
    fx.chmod("clean/deep", 0o700);
    fs::hard_link(fx.src.join("mixed/one.txt"), fx.root.join("outside")).unwrap();
    // The cache now knows these files as unchanged, as they are.
    fx.ok(&fx.src, &["status"]);
    let wt = fx.add("wt");
    assert_eq!(tree(&wt), committed);
    let folder = |dir: &Path| fs::metadata(dir).unwrap().mode() & 0o7777;
    assert_eq!(folder(&wt.join("clean/deep")), folder(&wt.join("mixed")));
    fx.assert_cached(&wt);
    fx.assert_clean(&wt);
}

#[cfg(target_os = "macos")]
#[test]
fn file_flags_and_attributes_are_not_carried_over() {
    let fx = Fixture::new();
    let run = |program: &str, args: &[&str]| {
        assert!(Command::new(program)
            .args(args)
            .current_dir(&fx.src)
            .status()
            .unwrap()
            .success());
    };
    run("xattr", &["-w", "user.note", "private", "clean/a.txt"]);
    run("chflags", &["uchg", "mixed/one.txt"]);
    fx.ok(&fx.src, &["status"]);
    let wt = fx.add("wt");
    run("chflags", &["nouchg", "mixed/one.txt"]);
    assert_eq!(tree(&wt), tree(&fx.src));
    let attributes = Command::new("xattr")
        .arg(wt.join("clean/a.txt"))
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&attributes.stdout).contains("user.note"));
    fs::write(wt.join("mixed/one.txt"), "writable\n").unwrap();
}

#[test]
fn a_source_on_an_older_commit_gets_the_branch_base() {
    let fx = Fixture::new();
    let repo = SqliteRepository::open(&fx.src.join(".oak/oak.db")).unwrap();
    let old_branch = repo.get_current_branch_name().unwrap().unwrap();
    // Newer work, which becomes main's head.
    fx.ok(&fx.src, &["switch", "-c", "newer"]);
    fx.write("clean/a.txt", "newer\n");
    fx.write("added/x.txt", "x\n");
    fs::remove_file(fx.src.join("mixed/sub/three.txt")).unwrap();
    fx.chmod("top.txt", 0o755);
    fs::remove_file(fx.src.join("clean/link")).unwrap();
    std::os::unix::fs::symlink("deep/b.txt", fx.src.join("clean/link")).unwrap();
    fx.ok(&fx.src, &["commit"]);
    let newer = tree(&fx.src);
    let head = repo.get_branch_head("newer").unwrap().unwrap();
    fx.ok(&fx.src, &["switch", &old_branch]);
    if repo.get_branch("main").unwrap().is_none() {
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
    }
    repo.set_branch_head("main", &head).unwrap();
    drop(repo);
    fx.write("mixed/two.txt", "dirty\n");

    let wt = fx.add("wt");
    assert_eq!(
        tree(&wt)
            .into_iter()
            .filter(|p| p != "mixed/sub/")
            .collect::<Vec<_>>(),
        newer
            .iter()
            .filter(|p| *p != "mixed/sub/")
            .cloned()
            .collect::<Vec<_>>()
    );
    fx.assert_cached(&wt);
    fx.assert_clean(&wt);

    // An existing branch, checked out in a new worktree.
    fx.ok(
        &fx.src,
        &["worktree", "add", "../on-newer", "--branch", "newer"],
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("on-newer/clean/a.txt")).unwrap(),
        "newer\n"
    );
    fx.assert_clean(&fx.root.join("on-newer"));
}

#[test]
fn a_sparse_checkout_stays_sparse() {
    let fx = Fixture::new();
    fx.ok(&fx.src, &["sparse", "set", "clean/deep", "top.txt"]);
    // Out of the cone, whatever is on disk there is not the checkout's.
    fx.write("mixed/one.txt", "one\n");
    let wt = fx.add("wt");
    assert!(wt.join("clean/deep/b.txt").exists());
    assert!(wt.join("top.txt").exists());
    assert!(!wt.join("clean/a.txt").exists());
    assert!(!wt.join("mixed").exists());
    fx.assert_clean(&wt);
}

#[test]
fn without_file_clones_the_files_are_written() {
    let fx = Fixture::new();
    fx.write("clean/a.txt", "dirty\n");
    fx.write("clean/.env", "SECRET\n");
    let out = fx
        .command(&fx.src, &["worktree", "add", "../wt", "--json"])
        .env("OAK_TEST_NO_FILE_CLONES", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let wt = fx.root.join("wt");
    assert_eq!(fs::read_to_string(wt.join("clean/a.txt")).unwrap(), "a\n");
    assert!(!wt.join("clean/.env").exists());
    fx.assert_cached(&wt);
    fx.assert_clean(&wt);
}

#[test]
fn a_source_the_cache_knows_nothing_about_still_works() {
    let fx = Fixture::new();
    let conn = rusqlite::Connection::open(fx.src.join(".oak/oak.db")).unwrap();
    conn.execute("DELETE FROM stat_cache", []).unwrap();
    drop(conn);
    let wt = fx.add("wt");
    assert_eq!(tree(&wt), tree(&fx.src));
    fx.assert_clean(&wt);
}

#[test]
fn a_seed_that_fails_falls_back_and_leaves_nothing_behind() {
    let fx = Fixture::new();
    // HEAD's content for this dirty file is gone from the store, so HEAD
    // can't be reproduced; main's version of the file can.
    let repo = SqliteRepository::open(&fx.src.join(".oak/oak.db")).unwrap();
    let old_branch = repo.get_current_branch_name().unwrap().unwrap();
    fx.ok(&fx.src, &["switch", "-c", "newer"]);
    fx.write("mixed/two.txt", "from main\n");
    fs::remove_file(fx.src.join("top.txt")).unwrap();
    fx.ok(&fx.src, &["commit"]);
    let newer = tree(&fx.src);
    let head = repo.get_branch_head("newer").unwrap().unwrap();
    fx.ok(&fx.src, &["switch", &old_branch]);
    if repo.get_branch("main").unwrap().is_none() {
        repo.store_branch(&oak_core::Branch::new("main".into(), None, None))
            .unwrap();
    }
    repo.set_branch_head("main", &head).unwrap();
    let lost = repo.hash_blob_content(b"two\n");
    drop(repo);
    fx.write("mixed/two.txt", "dirty\n");
    let conn = rusqlite::Connection::open(fx.src.join(".oak/oak.db")).unwrap();
    conn.execute("DELETE FROM blobs WHERE hash = ?1", [lost.as_str()])
        .unwrap();
    drop(conn);

    let out = fx
        .command(&fx.src, &["worktree", "add", "../wt", "--json"])
        .env("OAK_LOG", "oak_cli=debug")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = format!("{out:?}");
    assert!(log.contains("couldn't seed the worktree"), "{log}");
    let wt = fx.root.join("wt");
    assert_eq!(tree(&wt), newer);
    fx.assert_clean(&wt);
}

#[test]
fn a_killed_seed_is_refused_not_committed() {
    let fx = Fixture::new();
    let out = fx
        .command(&fx.src, &["worktree", "add", "../wt", "--json"])
        .env("OAK_TEST_CRASH_AT", "seed:cloned")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let wt = fx.root.join("wt");
    let commit = fx.oak(&wt, &["commit"]);
    assert!(!commit.status.success(), "{commit:?}");
    // Listed only as unfinished, which `--force` deletes.
    let listed = fx.ok(&fx.src, &["worktree", "list", "--json"]);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let row = &listed["checkouts"][1];
    assert_eq!(row["path"], wt.display().to_string(), "{listed}");
    assert_eq!(row["interrupted"], true, "{listed}");
    fx.ok(&fx.src, &["worktree", "remove", "--force", "../wt"]);
    assert!(!wt.exists());
    // The source is unaffected, and another worktree can be made.
    fx.assert_clean(&fx.src);
    fx.assert_clean(&fx.add("wt2"));
}

#[test]
fn an_existing_empty_folder_is_filled_too() {
    let fx = Fixture::new();
    fs::create_dir(fx.root.join("wt")).unwrap();
    let wt = fx.add("wt");
    assert_eq!(tree(&wt), tree(&fx.src));
}

#[test]
fn removing_returns_with_the_folder_gone_and_deletes_in_the_background() {
    let fx = Fixture::new();
    let wt = fx.add("wt");
    fs::create_dir_all(fx.root.join("keep")).unwrap();
    fs::write(fx.root.join("keep/file"), "keep").unwrap();
    std::os::unix::fs::symlink(fx.root.join("keep"), wt.join("outside")).unwrap();

    // Refused while it has uncommitted work, with nothing moved.
    let refused = fx.oak(&fx.src, &["worktree", "remove", "../wt"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(wt.join("clean/a.txt").exists());

    fx.ok(&fx.src, &["worktree", "remove", "../wt", "--force"]);
    assert!(!wt.exists());
    for left in set_aside_folders(&fx.root) {
        wait_gone(&left);
    }
    assert!(fx.root.join("keep/file").exists());
    assert_eq!(tree(&fx.src).len(), tree(&fx.add("wt")).len());
}

#[test]
fn leftovers_of_a_killed_removal_are_swept_later() {
    let fx = Fixture::new();
    // As a removal killed right after its rename leaves things.
    let wt = fx.add("wt");
    let id = "0123456789abcdef0123456789abcdef";
    let aside = fx.root.join(format!(".oak-removed-{id}"));
    fs::rename(&wt, &aside).unwrap();
    let records = fx.root.join("home/.config/oak/removed-worktrees");
    fs::create_dir_all(&records).unwrap();
    let record = records.join(format!("{id}.json"));
    fs::write(
        &record,
        serde_json::json!({"path": aside, "ino": fs::metadata(&aside).unwrap().ino()}).to_string(),
    )
    .unwrap();
    // A folder that only looks like one is not the sweep's.
    let lookalike = fx
        .root
        .join(".oak-removed-11111111111111111111111111111111");
    fs::create_dir(&lookalike).unwrap();

    fx.ok(&fx.src, &["worktree", "list"]);
    wait_gone(&aside);
    wait_gone(&record);
    assert!(lookalike.exists());
    fx.assert_clean(&fx.src);
}
