//! Repositories written by older versions of Oak, opened with this one.
//!
//! Each repository is made with this `oak`, then its database is rewritten
//! as the schema of an older migration level held it: same rows, only the
//! tables and columns there were, trees and files in the older encodings.
//! Everything the user had must still be there afterwards.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use oak_core::chunking::chunk_content;
use oak_core::hash::hash_bytes;
use oak_core::{FileMode, Hash, Repository, SqliteRepository};
use rusqlite::Connection;

struct Fixture {
    temp: tempfile::TempDir,
    big: Vec<u8>,
}

impl Fixture {
    /// A repository with two branches of work that was never pushed, a large
    /// file with its chunks, an empty one, a script and a symlink, and
    /// uncommitted edits on top.
    fn new() -> Self {
        let mut state = 1u64;
        let big: Vec<u8> = std::iter::repeat_with(|| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 56) as u8
        })
        .take(3_000_000)
        .collect();
        let fx = Fixture {
            temp: tempfile::TempDir::new().unwrap(),
            big,
        };
        fs::create_dir_all(fx.path("home")).unwrap();
        let repo = fx.path("repo");
        fs::create_dir_all(repo.join("dir/deep")).unwrap();
        fx.ok(&repo, &["init"]);
        fx.ok(&repo, &["switch", "-c", "first"]);
        fs::write(repo.join("notes.txt"), "one\n".repeat(200)).unwrap();
        fs::write(repo.join("empty"), "").unwrap();
        fs::write(repo.join("dir/big.bin"), &fx.big).unwrap();
        fs::write(repo.join("dir/deep/run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            repo.join("dir/deep/run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("notes.txt", repo.join("link")).unwrap();
        fx.ok(&repo, &["commit"]);
        fs::write(repo.join("notes.txt"), "two\n".repeat(200)).unwrap();
        fx.ok(&repo, &["commit"]);
        fx.ok(&repo, &["desc", "first's description"]);
        fx.ok(&repo, &["switch", "-c", "second"]);
        fs::remove_file(repo.join("empty")).unwrap();
        fs::write(repo.join("only-second.txt"), "second\n").unwrap();
        fx.ok(&repo, &["commit"]);
        fx.ok(&repo, &["desc", "second's description"]);
        fs::write(repo.join("notes.txt"), "uncommitted\n").unwrap();
        fs::write(repo.join("untracked.txt"), "untracked\n").unwrap();
        fx.store_chunks(&repo);
        fx
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn oak(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(args)
            .current_dir(dir)
            .env("HOME", self.path("home"))
            .env("USER", "older-stores")
            .env("OAK_NO_UPDATE_CHECK", "1")
            .env("OAK_REMOTE", "http://127.0.0.1:9")
            .env_remove("OAK_API_KEY")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.oak(dir, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// Keep the large file's chunks beside it, as a pull does.
    fn store_chunks(&self, repo: &Path) {
        let store = SqliteRepository::open(&repo.join(".oak/oak.db")).unwrap();
        let chunks = chunk_content(&self.big);
        assert!(chunks.len() > 1);
        for (info, bytes) in &chunks {
            store.store_chunk(&info.hash, bytes).unwrap();
        }
        let infos: Vec<_> = chunks.into_iter().map(|(info, _)| info).collect();
        store
            .store_blob_chunks(&hash_bytes(&self.big), &infos)
            .unwrap();
    }

    /// The large file, put together from the chunks stored in `repo`.
    fn chunked_file(&self, repo: &Path) -> Vec<u8> {
        let store = SqliteRepository::open(&repo.join(".oak/oak.db")).unwrap();
        let chunks = store.get_blob_chunks(&hash_bytes(&self.big)).unwrap();
        chunks
            .expect("the file's chunks are listed")
            .iter()
            .flat_map(|chunk| store.get_chunk(&chunk.hash).unwrap().unwrap())
            .collect()
    }

    /// A copy of the repository whose database is at migration `level`.
    fn at_level(&self, level: usize) -> PathBuf {
        let from = self.path("repo");
        let to = self.path(&format!("level-{level}"));
        let copied = Command::new("cp")
            .arg("-Rp")
            .args([&from, &to])
            .status()
            .unwrap();
        assert!(copied.success());
        for name in ["oak.db", "oak.db-wal", "oak.db-shm"] {
            let _ = fs::remove_file(to.join(".oak").join(name));
        }
        write_store(&from.join(".oak/oak.db"), &to.join(".oak/oak.db"), level);
        to
    }

    /// What a user can see of a repository, leaving it as it was.
    fn view(&self, repo: &Path) -> BTreeMap<&'static str, String> {
        let status = self.ok(repo, &["status", "--json"]);
        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        let export = |branch: &str| {
            let name = repo.file_name().unwrap().to_str().unwrap();
            let dest = self.path(&format!("export-{name}-{branch}"));
            self.ok(
                repo,
                &["export", "--branch", branch, dest.to_str().unwrap()],
            );
            let out = Command::new("git")
                .args(["log", "--format=%H %T %an %B"])
                .current_dir(&dest)
                .env("HOME", self.path("home"))
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            fs::remove_dir_all(&dest).unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        BTreeMap::from([
            ("branch", status["branch"].to_string()),
            ("head", status["head"].to_string()),
            ("changes", status["working_changes"]["changes"].to_string()),
            ("log", self.ok(repo, &["log", "--json"])),
            ("diff", self.ok(repo, &["diff", "--print"])),
            ("blame", self.ok(repo, &["blame", "only-second.txt"])),
            ("first", export("first")),
            ("second", export("second")),
        ])
    }
}

/// The migrations up to `level`, in order: (version, SQL).
fn migrations(level: usize) -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/src/migrations/sqlite");
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files.truncate(level + 1);
    files
        .into_iter()
        .map(|file| {
            (
                file.file_stem().unwrap().to_str().unwrap().to_string(),
                fs::read_to_string(&file).unwrap(),
            )
        })
        .collect()
}

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare(&format!("PRAGMA {table}"))
        .unwrap()
        .query_map([], |row| row.get(1))
        .unwrap()
        .map(|name| name.unwrap())
        .collect()
}

/// Copy the database at `from` into a new one at `to` with an older schema.
fn write_store(from: &Path, to: &Path, level: usize) {
    let conn = Connection::open(to).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = OFF;
         PRAGMA legacy_alter_table = ON;
         CREATE TABLE schema_migrations (
             version TEXT PRIMARY KEY,
             applied_at TEXT NOT NULL DEFAULT (datetime('now')),
             succeeded INTEGER NOT NULL DEFAULT 1
         );",
    )
    .unwrap();
    for (version, sql) in migrations(level) {
        conn.execute_batch(&sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [version],
        )
        .unwrap();
    }

    conn.execute("ATTACH ?1 AS today", [from.to_str().unwrap()])
        .unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM main.sqlite_master WHERE type = 'table'
             AND name NOT IN ('migrations', 'schema_migrations', 'sqlite_sequence', 'stat_cache')
             AND name IN (SELECT name FROM today.sqlite_master)",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(|name| name.unwrap())
        .collect();
    for table in tables {
        let now = columns(&conn, &format!("today.table_info({table})"));
        let shared: Vec<String> = columns(&conn, &format!("main.table_info({table})"))
            .into_iter()
            .filter(|column| now.contains(column))
            .collect();
        let shared = shared.join(", ");
        conn.execute_batch(&format!(
            "INSERT OR REPLACE INTO main.{table} ({shared}) SELECT {shared} FROM today.{table}"
        ))
        .unwrap();
    }

    let store = SqliteRepository::open(from).unwrap();
    let hashes = |table: &str| -> Vec<Hash> {
        conn.prepare(&format!("SELECT hash FROM main.{table}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|hash| Hash::from_hex(&hash.unwrap()).unwrap())
            .collect()
    };
    // Before 0007 files were stored as they are, and before 0008 a tree was
    // a row for each of its entries.
    if level < 7 {
        for hash in hashes("blobs") {
            let content = store.get_blob(&hash).unwrap().unwrap().content;
            conn.execute(
                "UPDATE main.blobs SET content = ?1 WHERE hash = ?2",
                rusqlite::params![content, hash.as_str()],
            )
            .unwrap();
        }
    }
    if level < 8 {
        for hash in hashes("trees") {
            for entry in store.get_tree(&hash).unwrap().unwrap().entries {
                let mode = match entry.mode {
                    FileMode::Regular => "regular",
                    FileMode::Executable => "executable",
                    FileMode::Symlink => "symlink",
                };
                conn.execute(
                    "INSERT INTO main.tree_entries (tree_hash, name, kind, hash, mode)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        hash.as_str(),
                        entry.name,
                        entry.kind.as_str(),
                        entry.hash.as_str(),
                        mode
                    ],
                )
                .unwrap();
            }
        }
    }
    conn.execute_batch("DETACH today").unwrap();
    fs::set_permissions(to, fs::Permissions::from_mode(0o600)).unwrap();
}

/// The same history, branches, content and uncommitted work, and the work goes
/// on. One level for each change to how anything the user has is stored; core's
/// `upgrade_tests` go through them all.
#[test]
fn nothing_is_lost_opening_a_repository_from_an_earlier_schema() {
    let fx = Fixture::new();
    let expected = fx.view(&fx.path("repo"));
    assert!(expected["changes"].contains("untracked.txt"));
    for level in [0, 7, 11, 17] {
        let repo = fx.at_level(level);
        assert_eq!(fx.view(&repo), expected, "level {level}");

        fx.ok(&repo, &["commit"]);
        fx.ok(&repo, &["switch", "first"]);
        assert!(!repo.join("only-second.txt").exists());
        assert_eq!(
            fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "two\n".repeat(200)
        );
        assert_eq!(fs::read(repo.join("empty")).unwrap(), b"");
        fs::remove_file(repo.join("dir/big.bin")).unwrap();
        fx.ok(&repo, &["restore", "--force", "dir/big.bin"]);
        assert!(fs::read(repo.join("dir/big.bin")).unwrap() == fx.big);
        assert!(fx.chunked_file(&repo) == fx.big);
        fx.ok(&repo, &["switch", "second"]);
        assert_eq!(
            fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "uncommitted\n"
        );
        for branch in ["first", "second"] {
            let store = SqliteRepository::open(&repo.join(".oak/oak.db")).unwrap();
            let row = store.get_branch(branch).unwrap().unwrap();
            assert_eq!(row.description, Some(format!("{branch}'s description")));
            // Never published, so a pull must not replace it.
            assert!(store.branch_description_pending(branch).unwrap());
        }

        // The oldest encodings go only when asked, and nothing with them.
        let head = fx.view(&repo);
        fx.ok(&repo, &["doctor", "compact"]);
        assert_eq!(fx.view(&repo), head, "level {level} compacted");
        fs::remove_dir_all(&repo).unwrap();
    }
}

/// The first command after upgrading Oak may be one that only reads.
#[test]
fn reading_a_repository_from_an_earlier_schema_first_works_or_says_how() {
    let fx = Fixture::new();
    let expected = fx.ok(&fx.path("repo"), &["blame", "only-second.txt"]);
    for level in [0, 7, 11, 13] {
        let repo = fx.at_level(level);
        let inspect = ["doctor", "file", "--at", "HEAD", "only-second.txt"];
        let first = fx.oak(&repo, &inspect);
        if !first.status.success() {
            let said = String::from_utf8_lossy(&first.stderr);
            assert!(said.contains("Run `oak status`"), "level {level}: {said}");
            fx.ok(&repo, &["status"]);
            fx.ok(&repo, &inspect);
        }

        let repo = {
            fs::remove_dir_all(&repo).unwrap();
            fx.at_level(level)
        };
        assert_eq!(
            fx.ok(&repo, &["blame", "only-second.txt"]),
            expected,
            "level {level}"
        );
    }
}

/// `oak` from before an upgrade, run on a repository a newer one has used.
#[test]
fn a_repository_from_a_newer_version_says_to_upgrade_and_keeps_its_work() {
    let fx = Fixture::new();
    let repo = fx.path("repo");
    let db = repo.join(".oak/oak.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "INSERT INTO migrations (version) VALUES ('9999_from_the_future');
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    drop(conn);
    let before = fs::read(&db).unwrap();

    for args in [
        &["status"][..],
        &["commit"],
        &["switch", "first"],
        &["reset"],
        &["log"],
        &["blame", "notes.txt"],
        &["desc", "new words"],
    ] {
        let out = fx.oak(&repo, args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(said.contains("oak upgrade"), "{args:?}: {said}");
    }
    assert!(fs::read(&db).unwrap() == before);
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "uncommitted\n"
    );
    assert!(repo.join("only-second.txt").exists());
}

/// Oak is upgraded after a command was killed while it rewrote the working
/// tree. The record it left, as 0.134 wrote it, still puts the files back.
#[test]
fn an_update_an_older_version_left_unfinished_is_rolled_back() {
    let fx = Fixture::new();
    let repo = fx.at_level(17);
    fx.ok(&repo, &["commit"]);
    let before = fx.view(&repo);
    let head = before["head"].trim_matches('"');

    // One file replaced, one added, and one the update hadn't reached.
    let kept = fs::read(repo.join("notes.txt")).unwrap();
    fs::write(repo.join("notes.txt"), "incoming\n").unwrap();
    fs::write(repo.join("incoming.txt"), "incoming\n").unwrap();
    let side = |content: &[u8]| {
        let hash = hash_bytes(content);
        format!(
            r#"{{"file":{{"hash":"{}","mode":"Regular"}}}}"#,
            hash.as_str()
        )
    };
    let (kept_side, incoming) = (side(&kept), side(b"incoming\n"));
    let second = side(b"second\n");
    fs::write(
        repo.join(".oak/WORKTREE_UPDATE"),
        format!(
            r#"{{"version":1,"operation":"switch","pid":2147483000,
            "started_at":"2026-12-10T09:00:00+00:00",
            "branch":"second","head":"{head}","branch_head":"{head}","recovery":"rollback",
            "paths":[
                {{"path":"incoming.txt","before":"missing","after":{incoming}}},
                {{"path":"notes.txt","before":{kept_side},"after":{incoming}}},
                {{"path":"only-second.txt","before":{second},"after":"missing"}}
            ],"id":"0123456789abcdef0123456789abcdef","sibling_temps":false}}"#
        ),
    )
    .unwrap();

    let refused = fx.oak(&repo, &["commit"]);
    assert!(!refused.status.success(), "{refused:?}");
    fx.ok(&repo, &["pull", "--abort"]);
    assert!(!repo.join(".oak/WORKTREE_UPDATE").exists());
    assert!(!repo.join("incoming.txt").exists());
    assert_eq!(fx.view(&repo), before);
}
