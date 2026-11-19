//! Repo tasks for the CLI workspace, run as `cargo xtask <task>` (the alias
//! is in `.cargo/config.toml`). Tasks run from the repo root.
//!
//! The release steps are internal: `cargo xtask release <step>` runs
//! `server/ops/release/release.sh`, which only checkouts that can read
//! `server/ops/` have.

// cli/clippy.toml routes the CLI's prints through its broken-pipe-safe
// writer; this tool prints one usage text and has no such writer.
#![allow(clippy::disallowed_macros)]

use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const USAGE: &str = "\
Usage: cargo xtask <task>

  ci               cargo fmt --check, clippy -D warnings, then nextest
                   (needs `cargo install cargo-nextest`)
  release <step>   a CLI release step (internal: server/ops/release/release.sh;
                   `cargo xtask release help` lists the steps)
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = repo_root();
    let status = match args.first().map(String::as_str) {
        Some("ci") => ci(&root),
        Some("release") => release(&root, &args[1..]),
        Some("help" | "-h" | "--help") | None => {
            print!("{USAGE}");
            0
        }
        Some(other) => {
            eprint!("xtask: unknown task '{other}'\n\n{USAGE}");
            2
        }
    };
    exit(status);
}

/// The repo root: two levels above this crate (`cli/xtask`).
fn repo_root() -> PathBuf {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    here.ancestors()
        .nth(2)
        .expect("cli/xtask sits two levels below the repo root")
        .to_path_buf()
}

fn ci(root: &Path) -> i32 {
    let steps: [&[&str]; 3] = [
        &["fmt", "--all", "--check"],
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
        &["nextest", "run", "--workspace"],
    ];
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    for step in steps {
        let code = run(Command::new(&cargo).args(step).current_dir(root));
        if code != 0 {
            return code;
        }
    }
    0
}

fn release(root: &Path, args: &[String]) -> i32 {
    let script = root.join("server/ops/release/release.sh");
    if !script.is_file() {
        eprintln!(
            "xtask: the release steps are internal (server/ops/release/release.sh isn't in this checkout)"
        );
        return 1;
    }
    run(Command::new("bash")
        .arg(script)
        .args(args)
        .current_dir(root))
}

fn run(cmd: &mut Command) -> i32 {
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("xtask: couldn't run {:?}: {err}", cmd.get_program());
            1
        }
    }
}
