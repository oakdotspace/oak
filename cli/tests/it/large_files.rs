//! Files of 10 MiB and over, which are stored as chunks and never held whole.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use oak_core::{hash_bytes, Repository, SqliteRepository};
use rusqlite::Connection;

struct Fixture {
    temp: tempfile::TempDir,
}

/// Bytes that don't compress, the same for the same seed.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    blake3::Hasher::new()
        .update(&seed.to_le_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

impl Fixture {
    fn new() -> Self {
        let fx = Fixture {
            temp: tempfile::TempDir::new().unwrap(),
        };
        fs::create_dir_all(fx.temp.path().join("home")).unwrap();
        fs::create_dir_all(fx.repo()).unwrap();
        fx.ok(&["init"]);
        fx.ok(&["switch", "-c", "topic"]);
        fx
    }

    fn repo(&self) -> PathBuf {
        self.temp.path().join("repo")
    }

    fn file(&self) -> PathBuf {
        self.repo().join("big.bin")
    }

    fn oak(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(args)
            .current_dir(self.repo())
            .env("HOME", self.temp.path().join("home"))
            .env("USER", "large-files")
            .env("OAK_NO_UPDATE_CHECK", "1")
            .env("OAK_REMOTE", "http://127.0.0.1:9")
            .env_remove("OAK_API_KEY")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.oak(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn db(&self) -> Connection {
        Connection::open(self.repo().join(".oak/oak.db")).unwrap()
    }

    /// Bytes stored for file content, whole or in chunks.
    fn stored(&self) -> i64 {
        self.db()
            .query_row(
                "SELECT (SELECT COALESCE(SUM(length(content)), 0) FROM blobs)
                      + (SELECT COALESCE(SUM(length(content)), 0) FROM chunks)",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

/// Every version comes back as it was, and one that changes a few bytes adds
/// about what changed.
#[test]
fn a_small_edit_to_a_large_file_stores_only_what_changed() {
    let fx = Fixture::new();
    let first = noise(1, 24 * 1024 * 1024);
    fs::write(fx.file(), &first).unwrap();
    fx.ok(&["commit"]);
    let whole = fx.stored();
    assert!(whole >= first.len() as i64);

    let mut second = first.clone();
    second.splice(12_000_000..12_000_010, *b"an edit that is longer");
    fs::write(fx.file(), &second).unwrap();
    fx.ok(&["switch", "-c", "edited"]);
    fx.ok(&["commit"]);
    let added = fx.stored() - whole;
    assert!(added < 9 * 1024 * 1024, "{added} bytes for a small edit");
    assert!(fx.ok(&["status", "--porcelain"]).trim().is_empty());

    fx.ok(&["switch", "topic"]);
    assert!(read(&fx.file()) == first);
    fx.ok(&["switch", "edited"]);
    assert!(read(&fx.file()) == second);
    fs::remove_file(fx.file()).unwrap();
    fx.ok(&["restore", "--force", "big.bin"]);
    assert!(read(&fx.file()) == second);

    let store = SqliteRepository::open(&fx.repo().join(".oak/oak.db")).unwrap();
    for version in [&first, &second] {
        let blob = store.get_blob(&hash_bytes(version)).unwrap().unwrap();
        assert!(&blob.content == version);
    }
}

/// A commit killed while it stores a large file leaves chunks and no file.
/// The next one finishes the job.
#[test]
fn a_commit_interrupted_in_a_large_file_is_finished_by_the_next() {
    let fx = Fixture::new();
    let content = noise(2, 24 * 1024 * 1024);
    let hash = hash_bytes(&content);
    {
        let store = SqliteRepository::open(&fx.repo().join(".oak/oak.db")).unwrap();
        struct Stops<'a>(&'a [u8]);
        impl std::io::Read for Stops<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.read(buf)? {
                    0 => Err(std::io::Error::other("killed")),
                    n => Ok(n),
                }
            }
        }
        let error = store
            .put_blob_reader(&mut Stops(&content[..22 * 1024 * 1024]))
            .unwrap_err();
        assert!(error.to_string().contains("killed"), "{error}");
        assert!(!store.has_blob(&hash).unwrap());
    }

    fs::write(fx.file(), &content).unwrap();
    fx.ok(&["commit"]);
    fs::remove_file(fx.file()).unwrap();
    fx.ok(&["restore", "--force", "big.bin"]);
    assert!(read(&fx.file()) == content);
}

/// A repository that holds a large file whole, as versions before 0.141
/// stored it, keeps it so, and stores the next version as chunks.
#[test]
fn large_files_stored_whole_before_still_open() {
    let fx = Fixture::new();
    let first = noise(3, 12 * 1024 * 1024);
    fs::write(fx.file(), &first).unwrap();
    fx.ok(&["commit"]);
    let hash = hash_bytes(&first);
    let db = fx.db();
    db.execute(
        "UPDATE blobs SET content = ?1, codec = 0 WHERE hash = ?2",
        rusqlite::params![first, hash.as_str()],
    )
    .unwrap();
    db.execute_batch("DELETE FROM blob_chunks; DELETE FROM chunks;")
        .unwrap();
    drop(db);

    let mut second = first.clone();
    second[0] ^= 1;
    fs::write(fx.file(), &second).unwrap();
    fx.ok(&["switch", "-c", "edited"]);
    fx.ok(&["commit"]);
    fx.ok(&["switch", "topic"]);
    assert!(read(&fx.file()) == first);
    fx.ok(&["switch", "edited"]);
    assert!(read(&fx.file()) == second);
}

/// A lost chunk is an error that names the problem, never a short file.
#[test]
fn a_missing_chunk_is_an_error_not_a_short_file() {
    let fx = Fixture::new();
    fs::write(fx.file(), noise(4, 12 * 1024 * 1024)).unwrap();
    fx.ok(&["commit"]);
    fs::remove_file(fx.file()).unwrap();
    fx.db()
        .execute(
            "DELETE FROM chunks WHERE hash = (SELECT chunk_hash FROM blob_chunks
             ORDER BY chunk_index DESC LIMIT 1)",
            [],
        )
        .unwrap();
    let out = fx.oak(&["restore", "--force", "big.bin"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(!fx.file().exists());
}

/// Diffs, exports and merges of a large file.
#[test]
fn a_large_file_diffs_and_exports() {
    let fx = Fixture::new();
    let first = noise(5, 20 * 1024 * 1024);
    fs::write(fx.file(), &first).unwrap();
    fx.ok(&["commit"]);
    let mut second = first.clone();
    second.truncate(18 * 1024 * 1024);
    fs::write(fx.file(), &second).unwrap();
    let shown = fx.ok(&["diff", "--print"]);
    assert!(shown.contains("big.bin"), "{shown}");
    assert!(shown.to_lowercase().contains("binary"), "{shown}");
    assert!(shown.len() < 2_000);
    fx.ok(&["commit"]);

    let dest = fx.temp.path().join("export");
    fx.ok(&["export", "--branch", "topic", dest.to_str().unwrap()]);
    let shown = Command::new("git")
        .args(["cat-file", "blob", "HEAD:big.bin"])
        .current_dir(&dest)
        .output()
        .unwrap();
    assert!(shown.status.success(), "{shown:?}");
    assert!(shown.stdout == second);
}

/// Every size next to one where files start being handled another way: kept
/// for a diff, stored as chunks. Alone in a commit and with others.
#[test]
fn files_at_each_size_limit_come_back_as_they_were() {
    const TEXT: usize = oak_core::MAX_TEXT_DIFF_BYTES;
    const LARGE: usize = oak_core::LARGE_FILE_THRESHOLD as usize;
    let fx = Fixture::new();
    let mut files: Vec<(String, Vec<u8>)> = [0, 1, TEXT, TEXT + 1, LARGE - 1, LARGE, LARGE + 1]
        .into_iter()
        .map(|len| (format!("{len}.bin"), noise(len as u64, len)))
        .collect();
    // The same chunk over and over.
    files.push(("zeros.bin".to_string(), vec![0; 3 * LARGE + 1]));
    let check = |what: &str| {
        for (name, content) in &files {
            assert!(read(&fx.repo().join(name)) == *content, "{what}: {name}");
        }
        assert_eq!(fx.ok(&["status", "--porcelain"]).trim(), "", "{what}");
    };
    for (name, content) in &files {
        fs::write(fx.repo().join(name), content).unwrap();
    }
    fx.ok(&["commit"]);
    check("committed together");
    let store = SqliteRepository::open(&fx.repo().join(".oak/oak.db")).unwrap();
    for (name, content) in &files {
        let (size, mut reader) = store.blob_reader(&hash_bytes(content)).unwrap().unwrap();
        assert_eq!(size, content.len() as u64, "{name}");
        let mut stored = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut stored).unwrap();
        assert!(stored == *content, "{name}");
    }

    // Each grows or shrinks over its limit, in a commit of its own.
    fx.ok(&["switch", "-c", "resized"]);
    for (name, content) in &files {
        let path = fx.repo().join(name);
        let mut resized = content.clone();
        match resized.len() {
            0 | TEXT | LARGE => resized.push(7),
            len if len == LARGE - 1 => resized.push(7),
            len => resized.truncate(len - 1),
        }
        fs::write(&path, &resized).unwrap();
        fx.ok(&["commit"]);
        fs::remove_file(&path).unwrap();
        fx.ok(&["restore", "--force", name]);
        assert!(read(&path) == resized, "{name} resized");
    }
    fx.ok(&["switch", "topic"]);
    check("switched back");
}
