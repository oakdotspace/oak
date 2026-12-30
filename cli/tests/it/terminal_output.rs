//! What other people wrote can't do more than be read on a terminal. The real
//! binary runs on a pseudo-terminal here; piped, it still gives exact bytes.

use crate::blame::Fixture;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::{Command, Stdio};

/// Clears the screen, hides what follows, sets the clipboard, goes back over
/// the line and turns the text around.
const HOSTILE: &str = "x\x1b[2J\x1b[8m\x1b]52;c;ZXZpbA==\x07\rfake\u{9b}1A\u{202e}y";

/// Everything `oak args` writes to a terminal it has as stdout and stderr.
fn on_a_terminal(f: &Fixture, args: &[&str]) -> String {
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: both descriptors are out-parameters; the rest may be null.
    let opened = unsafe {
        libc::openpty(
            &mut ours,
            &mut theirs,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: just opened, and owned by nothing else.
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(f.path())
        .env("HOME", home.path())
        .env("OAK_REMOTE", "http://127.0.0.1:1")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_PROGRESS", "never")
        .env("PAGER", "cat")
        .env("TERM", "xterm")
        .env_remove("NO_COLOR")
        .stdin(Stdio::null())
        .stdout(theirs.try_clone().unwrap())
        .stderr(theirs)
        .spawn()
        .unwrap();
    let mut output = Vec::new();
    let mut terminal = std::fs::File::from(ours);
    let mut buffer = [0; 4096];
    // Linux answers EIO once the other end is closed, macOS an empty read.
    while let Ok(read @ 1..) = terminal.read(&mut buffer) {
        output.extend_from_slice(&buffer[..read]);
    }
    child.wait().unwrap();
    String::from_utf8(output).unwrap()
}

fn assert_only_text(output: &str, what: &str) {
    for raw in [
        "\x1b[2J", "\x1b[8m", "\x1b]", "\x07", "\rfake", "\u{9b}", "\u{202e}",
    ] {
        assert!(!output.contains(raw), "{what} sent {raw:?}: {output:?}");
    }
}

#[test]
fn escape_sequences_in_a_repository_never_reach_the_terminal() {
    let f = Fixture::new();
    f.commit("file.txt", &format!("{HOSTILE}\n"));
    f.write("file.txt", format!("{HOSTILE}!\n"));
    let shown = "x^[[2J^[[8m^[]52;c;ZXZpbA==^G^Mfake<U+009B>1A<U+202E>y";
    for args in [
        &["blame", "file.txt"][..],
        &["why", "file.txt:1"],
        &["diff", "--print"],
    ] {
        let output = on_a_terminal(&f, args);
        assert_only_text(&output, &format!("{args:?}"));
        assert!(output.contains(shown), "{args:?}: {output:?}");
    }
    // Oak's own colors do.
    assert!(on_a_terminal(&f, &["diff", "--print"]).contains("\x1b[32m"));

    // JSON says the same thing on a terminal as in a pipe.
    let args = ["why", "file.txt:1", "--json"];
    let output = on_a_terminal(&f, &args);
    assert_only_text(&output, "--json");
    let on_terminal: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
    assert_eq!(on_terminal, f.json(&args));

    // A pipe gets what the file holds.
    assert!(f
        .ok(&["diff", "--print"])
        .contains(&format!("+{HOSTILE}!\n")));
}

#[test]
fn an_error_is_only_text_too() {
    let f = Fixture::new();
    let output = on_a_terminal(&f, &["switch", "no-such-\x1b]0;title\x07branch"]);
    assert_only_text(&output, "an error");
}
