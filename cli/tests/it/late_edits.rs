//! A file saved after a command checked the working tree, and before the
//! command got to it, is never overwritten or deleted. `OAK_TEST_SAVE_AT`
//! (debug builds only) saves the files at a named point, so nothing here
//! depends on timing: `materialize:before` is after the checks and before the
//! first change; `write:staged` is while the first file is being written.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const LATE: &str = "saved late\n";

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .args(args)
        .current_dir(root)
        .env("USER", "late-edits-test")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null());
    command
}

fn success(root: &Path, args: &[&str]) -> Output {
    let out = command(root, args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    out
}

fn saving(root: &Path, args: &[&str], point: &str, paths: &[&str]) -> Output {
    let paths: Vec<String> = paths
        .iter()
        .map(|path| root.join(path).to_str().unwrap().to_string())
        .collect();
    command(root, args)
        .env("OAK_TEST_SAVE_AT", point)
        .env("OAK_TEST_SAVE_PATHS", paths.join("\n"))
        .output()
        .unwrap()
}

/// `args` stops, exit 4, naming exactly `paths` as saved late.
fn refused(root: &Path, args: &[&str], point: &str, saved: &[&str], named: &str) {
    let out = saving(root, args, point, saved);
    assert_eq!(out.status.code(), Some(4), "{args:?} {point}: {out:?}");
    let error: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(error["error"]["code"], "local_changes_would_be_overwritten");
    assert_eq!(
        error["error"]["local_changes"]["paths"],
        serde_json::json!([{"path": named, "state": "saved while the command was running"}])
    );
}

fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|name| name == ".oak") {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                out.insert(name.to_string(), fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn head(root: &Path) -> String {
    let out = success(root, &["log", "--json", "-n", "1"]);
    let log: Value = serde_json::from_slice(&out.stdout).unwrap();
    log["commits"][0]["hash"].as_str().unwrap().to_string()
}

fn no_operation_state(root: &Path) {
    for name in ["WORKTREE_UPDATE", "switch-journal.json"] {
        assert!(!root.join(".oak").join(name).exists(), "{name}");
    }
}

/// Two commits. From the second to the first: `a`, `b` and `z` change,
/// `gone` comes back, `dropped` goes, and the folder `kind/` becomes a file.
fn two_commits(root: &Path) -> (String, String) {
    success(root, &["init"]);
    write(
        root,
        &[
            ("a", "a one\n"),
            ("b", "b one\n"),
            ("gone", "gone one\n"),
            ("kind", "a file\n"),
            ("z", "z one\n"),
        ],
    );
    success(root, &["commit"]);
    let one = head(root);
    fs::remove_file(root.join("gone")).unwrap();
    fs::remove_file(root.join("kind")).unwrap();
    write(
        root,
        &[
            ("a", "a two\n"),
            ("b", "b two\n"),
            ("dropped", "dropped two\n"),
            ("kind/inner", "inner two\n"),
            ("z", "z two\n"),
        ],
    );
    success(root, &["commit"]);
    let two = head(root);
    assert_ne!(one, two);
    (one, two)
}

#[test]
fn a_switch_stops_at_a_late_save_and_goes_back() {
    for point in ["materialize:before", "write:staged"] {
        for (saved, named) in [
            ("z", "z"),             // replaced
            ("gone", "gone"),       // new in the target
            ("dropped", "dropped"), // removed by the target
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let (one, two) = two_commits(root);
            let mut expected = tree(root);

            refused(root, &["switch", &one, "--json"], point, &[saved], named);

            expected.insert(saved.to_string(), LATE.to_string());
            assert_eq!(tree(root), expected, "{point} {saved}");
            assert_eq!(head(root), two);
            no_operation_state(root);

            // Commit it, as the message says, and the same switch works.
            success(root, &["commit"]);
            success(root, &["switch", &one]);
            assert_eq!(tree(root)["z"], "z one\n");
            assert_eq!(tree(root)["kind"], "a file\n");
            assert!(!root.join("dropped").exists());
        }
    }
}

#[test]
fn a_folder_replaced_by_a_file_keeps_late_saves_inside_it() {
    for saved in ["kind/inner", "kind/added"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (one, two) = two_commits(root);
        let mut expected = tree(root);

        let out = saving(root, &["switch", &one], "materialize:before", &[saved]);

        assert_eq!(out.status.code(), Some(4), "{saved}: {out:?}");
        expected.insert(saved.to_string(), LATE.to_string());
        assert_eq!(tree(root), expected, "{saved}");
        assert_eq!(head(root), two);
        no_operation_state(root);
    }
}

/// Only what was there when the command started is discarded: a file saved
/// since is kept and named, everything else is reset.
#[test]
fn a_discard_keeps_and_names_late_saves() {
    for command in ["reset", "restore"] {
        for saved in ["z", "gone", "scratch"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            success(root, &["init"]);
            write(root, &[("a", "a\n"), ("gone", "gone\n"), ("z", "z\n")]);
            success(root, &["commit"]);
            let mut expected = tree(root);
            write(
                root,
                &[("a", "edit\n"), ("scratch", "s\n"), ("z", "edit\n")],
            );
            fs::remove_file(root.join("gone")).unwrap();

            let args = [command, "--force"];
            let out = saving(root, &args, "materialize:before", &[saved]);

            assert_eq!(out.status.code(), Some(4), "{command} {saved}: {out:?}");
            let message = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(message.contains(&format!("Kept '{saved}'")), "{message}");
            let clean = expected.clone();
            expected.insert(saved.to_string(), LATE.to_string());
            assert_eq!(tree(root), expected, "{command} {saved}");
            no_operation_state(root);

            // Running it again discards that one too, as the message says.
            success(root, &args);
            assert_eq!(tree(root), clean, "{command} {saved}");
        }
    }
}

/// Replacing one name of a hard-linked file changes the times of the others.
#[test]
fn hard_links_are_not_late_saves() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (one, _) = two_commits(root);
    success(root, &["switch", &one]);
    write(root, &[("a", "same\n")]);
    for name in ["b", "z"] {
        fs::remove_file(root.join(name)).unwrap();
        fs::hard_link(root.join("a"), root.join(name)).unwrap();
    }
    success(root, &["reset", "--force"]);
    assert_eq!(tree(root)["b"], "b one\n");
    assert_eq!(tree(root)["z"], "z one\n");
}

/// A file whose times are ahead of the clock isn't one saved just now.
#[test]
fn a_time_in_the_future_does_not_stop_a_command() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (one, _) = two_commits(root);
    fs::File::options()
        .write(true)
        .open(root.join("z"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(86_400))
        .unwrap();
    success(root, &["switch", &one]);
    assert_eq!(tree(root)["z"], "z one\n");
}

/// A write that fails says which file it was about.
#[test]
fn a_failed_write_names_the_file() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    success(root, &["init"]);
    write(root, &[("d/file", "one\n")]);
    success(root, &["commit"]);
    write(root, &[("d/file", "two\n")]);
    let mode = |mode| {
        fs::set_permissions(root.join("d"), fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o555);
    let out = command(root, &["reset", "--force"]).output().unwrap();
    mode(0o755);
    assert!(!out.status.success(), "{out:?}");
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(message.contains("could not write 'd/file'"), "{message}");
}
