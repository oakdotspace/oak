//! Whether a git repository beside `.oak/` tracks a path, read from its index
//! file (`.git/index`) instead of asking `git ls-files`.
//!
//! [`crate::resolve`] asks this on every command in a checkout that has both
//! `.git` and `.oak/`, which `oak init` in a git checkout leaves behind.
//! Starting `git` for it cost several milliseconds a command, more than many
//! commands take on their own.
//!
//! Only the plain cases are read here: index versions 2 to 4, SHA-1 object
//! names, no split or sparse index, no settings that move the work tree or
//! the index. Anything else, or anything that doesn't parse exactly, answers
//! `None` and the caller asks git as before.

use std::path::Path;

/// Length of a SHA-1 object name. A SHA-256 repository says so in its
/// config, which sends it to git.
const HASH_LEN: usize = 20;

/// Whether the git repository at `<dir>/.git` tracks what `path` (inside
/// `.oak/`) opens, by any spelling (see [`covers`]). Read from the index file
/// in the plain cases, otherwise asked of git. `None` when neither can tell.
pub(crate) fn tracked(dir: &Path, path: &str) -> Option<bool> {
    if let Some(tracked) = tracks(dir, path) {
        return Some(tracked);
    }
    // Every spelling of `.oak` starts with a dot, or is its short name. git
    // compares what it's asked for exactly, so the names are compared here.
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "-z", "--", ":(glob).*", ":(glob).*/**"])
        .args([":(glob,icase)oak~*", ":(glob,icase)oak~*/**"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| {
        out.stdout
            .split(|byte| *byte == 0)
            .any(|name| !name.is_empty() && covers(path.as_bytes(), name))
    })
}

/// Whether the index of the git repository at `<dir>/.git` lists `path`, or
/// anything that can stand in for it (see [`covers`]). `None` when the index
/// alone can't tell: ask git.
fn tracks(dir: &Path, path: &str) -> Option<bool> {
    // These point git somewhere other than `<dir>/.git`.
    for var in [
        "GIT_DIR",
        "GIT_INDEX_FILE",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
    ] {
        if std::env::var_os(var).is_some() {
            return None;
        }
    }
    let git = dir.join(".git");
    // A `.git` file (a linked worktree or a submodule) points elsewhere.
    if !std::fs::symlink_metadata(&git).ok()?.is_dir() {
        return None;
    }
    // What git needs to take a folder for a repository; without them it
    // would look further up.
    if !git.join("HEAD").is_file() || !git.join("objects").is_dir() || !git.join("refs").is_dir() {
        return None;
    }
    let config = std::fs::read(git.join("config")).ok()?.to_ascii_lowercase();
    // A SHA-256 repository, a work tree elsewhere (paths would be relative to
    // it), or settings from another file.
    for word in ["objectformat", "worktree", "include"] {
        if config
            .windows(word.len())
            .any(|window| window == word.as_bytes())
        {
            return None;
        }
    }
    match std::fs::read(git.join("index")) {
        Ok(index) => index_lists(&index, path.as_bytes()),
        // No index yet: nothing is tracked.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Whether the index file `index` lists `path` (see [`covers`]). `None`
/// for a format this doesn't read, and for anything that doesn't parse to
/// exactly the end of the file.
fn index_lists(index: &[u8], path: &[u8]) -> Option<bool> {
    if index.len() < 12 + HASH_LEN || &index[..4] != b"DIRC" {
        return None;
    }
    let version = be32(index, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = be32(index, 8)?;
    // The checksum of everything before it closes the file.
    let body = &index[..index.len() - HASH_LEN];
    let mut at = 12;
    let mut name: Vec<u8> = Vec::new();
    let mut found = false;
    for _ in 0..count {
        let start = at;
        // ctime, mtime (8 bytes each), dev, ino, mode, uid, gid, size (4
        // each), the object name, then 16 bits of flags.
        let mode = be32(body, start + 24)?;
        let flags = be16(body, start + 40 + HASH_LEN)?;
        at = start + 40 + HASH_LEN + 2;
        if flags & 0x4000 != 0 {
            // Extended flags, which only version 3 and later have.
            if version < 3 {
                return None;
            }
            at += 2;
        }
        // A sparse index keeps a whole folder as one entry.
        if mode & 0o170000 == 0o040000 {
            return None;
        }
        if version == 4 {
            // How much of the previous name to drop, then the rest of this
            // one, NUL-terminated.
            let (strip, used) = varint(body.get(at..)?)?;
            at += used;
            let keep = name.len().checked_sub(usize::try_from(strip).ok()?)?;
            let end = at + memchr(body.get(at..)?)?;
            name.truncate(keep);
            name.extend_from_slice(&body[at..end]);
            at = end + 1;
        } else {
            let end = at + memchr(body.get(at..)?)?;
            name.clear();
            name.extend_from_slice(&body[at..end]);
            // NUL-padded to a multiple of eight bytes, with at least one NUL.
            at = start + (end - start + 8) / 8 * 8;
            if at > body.len() {
                return None;
            }
        }
        found |= covers(path, &name);
    }
    // Extensions: a four-byte signature and a 32-bit length each.
    while at < body.len() {
        let signature = body.get(at..at + 4)?;
        let len = usize::try_from(be32(body, at + 4)?).ok()?;
        // A split index keeps most entries in another file, and a sparse
        // index has folder entries (refused above, but say so here too).
        if signature == b"link" || signature == b"sdir" {
            return None;
        }
        at = at.checked_add(8)?.checked_add(len)?;
    }
    (at == body.len()).then_some(found)
}

/// Whether git's entry `name` can put something at `path`: it is `path`, is
/// below it, or is a folder above it (git lists no folders, so that is a
/// symlink or a submodule, and what `path` opens is inside it). Compared as
/// file systems that fold names do, so `.OAK` is `.oak`.
fn covers(path: &[u8], name: &[u8]) -> bool {
    // Every command in such a checkout looks at every name, and hardly any
    // can be `.oak`: that starts with its dot, with a character that file
    // systems ignore (none is ASCII), or with the `o` of its short name.
    let can_be_dot_name = |first: &u8| matches!(first, b'.' | b'o' | b'O') || !first.is_ascii();
    if path.first() == Some(&b'.') && !name.first().is_some_and(can_be_dot_name) {
        return false;
    }
    let (path, name) = (String::from_utf8_lossy(path), String::from_utf8_lossy(name));
    path.split('/').zip(name.split('/')).all(|(ours, theirs)| {
        oak_core::is_metadata_dir_component(theirs, ours)
            // The short name Windows gives `.oak`.
            || (ours == ".oak"
                && theirs.len() > 4
                && theirs.as_bytes()[..4].eq_ignore_ascii_case(b"oak~"))
    })
}

fn memchr(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|byte| *byte == 0)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// Git's offset varint (`varint.c`): seven bits a byte, most significant
/// first, each continuation adding one. Returns the value and its length.
fn varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut iter = bytes.iter();
    let mut byte = *iter.next()?;
    let mut value = u64::from(byte & 0x7f);
    let mut used = 1;
    while byte & 0x80 != 0 {
        byte = *iter.next()?;
        used += 1;
        value = value
            .checked_add(1)?
            .checked_mul(128)?
            .checked_add(u64::from(byte & 0x7f))?;
    }
    Some((value, used))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn ls_files(dir: &Path, path: &str) -> bool {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "--", path])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        !out.stdout.is_empty()
    }

    fn repo_with(files: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path().to_path_buf();
        git(&dir, &["init", "-q"]);
        for file in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, file.as_bytes()).unwrap();
        }
        (temp, dir)
    }

    /// Our answer for every index version, next to git's own.
    fn assert_agrees_with_git(dir: &Path, tracked: bool) {
        for version in ["2", "3", "4"] {
            git(dir, &["update-index", "--index-version", version]);
            assert_eq!(
                ls_files(dir, ".oak/oak.db"),
                tracked,
                "git, version {version}"
            );
            assert_eq!(
                tracks(dir, ".oak/oak.db"),
                Some(tracked),
                "index version {version}"
            );
        }
    }

    #[test]
    fn no_index_tracks_nothing() {
        let (_temp, dir) = repo_with(&[]);
        assert_eq!(tracks(&dir, ".oak/oak.db"), Some(false));
    }

    #[test]
    fn reads_every_index_version_like_git() {
        // Names around `.oak/oak.db` in sort order, so version 4 shares
        // prefixes with it on both sides, plus some long and odd names.
        let mut files = vec![
            ".gitignore",
            ".oak/attributes",
            ".oak/oak.d",
            ".oak/oak.db-wal",
            ".oak/oak.dbx",
            ".oakish/oak.db",
            "README.md",
            "src/a/b/c/d/e/f/g/very-long-name-to-make-the-entry-several-words-long.rs",
            "unicode/snowman \u{2603}.txt",
        ];
        let many: Vec<String> = (0..300)
            .map(|i| format!("pad/{}{i}", "x".repeat(i % 9)))
            .collect();
        files.extend(many.iter().map(String::as_str));
        let (_temp, dir) = repo_with(&files);
        std::fs::write(dir.join(".oak/oak.db"), "db").unwrap();
        git(&dir, &["add", "-f", "--", "."]);
        git(&dir, &["rm", "-q", "--cached", "--", ".oak/oak.db"]);
        assert_agrees_with_git(&dir, false);

        git(&dir, &["add", "-f", "--", ".oak/oak.db"]);
        assert_agrees_with_git(&dir, true);

        // Extended flags (version 3 and later): intent-to-add.
        git(&dir, &["rm", "-q", "--cached", "--", ".oak/oak.db"]);
        git(&dir, &["add", "-f", "-N", "--", ".oak/oak.db"]);
        for version in ["3", "4"] {
            git(&dir, &["update-index", "--index-version", version]);
            assert!(ls_files(&dir, ".oak/oak.db"));
            assert_eq!(tracks(&dir, ".oak/oak.db"), Some(true));
        }
    }

    #[test]
    fn a_folder_of_that_name_counts() {
        let (_temp, dir) = repo_with(&[".oak/oak.db/inside"]);
        git(&dir, &["add", "-f", "--", "."]);
        assert_agrees_with_git(&dir, true);
    }

    #[test]
    fn case_does_not_hide_it() {
        let (_temp, dir) = repo_with(&[]);
        let blob = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        git(
            &dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},.OAK/Oak.DB"),
            ],
        );
        assert_eq!(tracks(&dir, ".oak/oak.db"), Some(true));
    }

    /// What a name starts with rules out only names that can't be `.oak`.
    #[test]
    fn the_first_character_rules_out_no_spelling() {
        for first in (0..=0x2fff).chain([0xfeff]).filter_map(char::from_u32) {
            for rest in [".oak", "oak", "oak~1", "ak~1", "ak"] {
                let name = format!("{first}{rest}");
                let spelling = oak_core::is_metadata_dir_component(&name, ".oak")
                    || name.len() > 4 && name.as_bytes()[..4].eq_ignore_ascii_case(b"oak~");
                assert_eq!(covers(b".oak/x", name.as_bytes()), spelling, "{name:?}");
            }
        }
        assert!(covers(b".oak/x", "\u{feff}.oak/x".as_bytes()));
        assert!(!covers(b".oak/x", b""));
    }

    /// A git repository can bring its own `.oak` under a name that only opens
    /// as `.oak`, or as a symlink to another folder it tracks.
    #[test]
    fn no_other_spelling_or_symlink_hides_it() {
        let blob = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        for (mode, name, tracked) in [
            ("100755", ".OAK/hooks/pre-commit", true),
            ("100755", ".oa\u{212a}/hoo\u{212a}s/pre-commit", true),
            ("100755", "OAK~1/HOOKS/Pre-Commit", true),
            ("120000", ".oak", true),
            ("120000", ".oak/hooks", true),
            ("160000", ".Oak", true),
            ("100755", ".oak/hooks/pre-commit.sample", false),
            ("100755", ".oak/attributes", false),
            ("100755", "sub/.oak/hooks/pre-commit", false),
            ("120000", ".oakish", false),
        ] {
            let (_temp, dir) = repo_with(&[]);
            let info = format!("{mode},{blob},{name}");
            git(&dir, &["update-index", "--add", "--cacheinfo", &info]);
            let path = ".oak/hooks/pre-commit";
            assert_eq!(tracks(&dir, path), Some(tracked), "index, {name}");
            // What git itself is asked in a linked worktree.
            std::fs::rename(dir.join(".git"), dir.join("moved.git")).unwrap();
            std::fs::write(dir.join(".git"), "gitdir: moved.git\n").unwrap();
            assert_eq!(tracks(&dir, path), None);
            assert_eq!(super::tracked(&dir, path), Some(tracked), "git, {name}");
        }
    }

    #[test]
    fn split_index_and_odd_repositories_go_to_git() {
        let (_temp, dir) = repo_with(&["a", ".oak/oak.db"]);
        git(&dir, &["add", "-f", "--", "."]);
        git(&dir, &["update-index", "--split-index"]);
        assert_eq!(tracks(&dir, ".oak/oak.db"), None);
        git(&dir, &["update-index", "--no-split-index"]);
        assert_eq!(tracks(&dir, ".oak/oak.db"), Some(true));

        git(&dir, &["config", "core.worktree", "/elsewhere"]);
        assert_eq!(tracks(&dir, ".oak/oak.db"), None);

        let (_temp, plain) = repo_with(&[]);
        std::fs::remove_dir_all(plain.join(".git")).unwrap();
        std::fs::write(plain.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(tracks(&plain, ".oak/oak.db"), None);
    }

    #[test]
    fn damaged_indexes_are_not_read() {
        let (_temp, dir) = repo_with(&["a", "b/c", ".oak/oak.db"]);
        git(&dir, &["add", "-f", "--", "."]);
        let index = std::fs::read(dir.join(".git/index")).unwrap();
        assert_eq!(index_lists(&index, b".oak/oak.db"), Some(true));
        // Every truncation either still parses to the end or is refused;
        // none reads as "not tracked" by accident of a short file.
        for len in 0..index.len() {
            let answer = index_lists(&index[..len], b".oak/oak.db");
            assert_ne!(answer, Some(false), "truncated to {len}");
        }
        let mut wrong = index.clone();
        wrong[7] = 9;
        assert_eq!(index_lists(&wrong, b".oak/oak.db"), None);
    }

    #[test]
    fn varints_match_git() {
        assert_eq!(varint(&[0x00]), Some((0, 1)));
        assert_eq!(varint(&[0x7f]), Some((127, 1)));
        assert_eq!(varint(&[0x80, 0x00]), Some((128, 2)));
        assert_eq!(varint(&[0x80, 0x7f]), Some((255, 2)));
        assert_eq!(varint(&[0x81, 0x00]), Some((256, 2)));
        assert_eq!(varint(&[0x80]), None);
    }
}
