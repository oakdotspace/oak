//! The curated `oak --help` overview.

use super::*;

/// Width of the command-name column in `oak --help`. With a two-space
/// indent, a description of up to 62 characters keeps a row within 80.
pub(crate) const HELP_NAME_WIDTH: usize = 14;

pub(crate) const HELP_FOOTER: &[&str] = &[
    "Exit codes  0 ok · 1 error · 2 usage · 3 locked · 4 dirty tree · 5 conflicts",
    "            6 network/server/auth · 7 merge uncertified · 8 integrity unproven",
    "With --json, any failure is one JSON document on stdout with an \"error\" key.",
];

pub(crate) type HelpGroup = (
    &'static str,
    output::colors::Color,
    Vec<(&'static str, &'static str)>,
);

/// Print one help line. The `colors` constants render as nothing when stdout
/// isn't a terminal (same gate as all command output; see `output`), so the
/// line arrives here already plain or already colored.
pub(crate) fn help_line(s: &str) {
    output::print_line(s);
}

pub(crate) fn print_help() {
    use output::colors::*;

    let version = env!("CARGO_PKG_VERSION");

    // Plain wordmark banner: the Oak mark is an SVG a terminal can't
    // render, so the banner leads with the name.
    help_line(&format!("{BOLD}Oak{RESET}  a version control system"));
    help_line(&format!("{DIM}v{version}{RESET}\n"));
    help_line(&format!(
        "{WHITE}{BOLD}Usage:{RESET} oak {DIM}[--timings]{RESET} <command> {DIM}[args]{RESET}\n"
    ));

    // A task from start to finish.
    help_line(&format!("{BRIGHT_GREEN}{BOLD}Getting started{RESET}"));
    for (cmd, desc) in [
        (
            "oak clone ORG/REPO",
            "Clone a repository (or `oak init` for a new one)",
        ),
        (
            "oak start \"SUMMARY\"",
            "Start a task on its own branch and worktree",
        ),
        ("oak commit", "Checkpoint your work"),
        ("oak finish", "Describe the branch and publish it"),
        ("oak merge", "Squash-merge it onto main"),
    ] {
        help_line(&format!("  {BRIGHT_GREEN}{cmd:<22}{RESET}{desc}"));
    }

    // The full command list: names and one-line descriptions only. Flags
    // live in `oak <command> --help`, so every row fits in 80 columns.
    for (label, color, commands) in help_groups() {
        help_line(&format!("\n{color}{BOLD}{label}{RESET}"));
        for (name, desc) in commands {
            help_line(&format!("  {color}{name:<HELP_NAME_WIDTH$}{RESET}{desc}"));
        }
    }

    help_line(&format!(
        "\nRun {GREEN}oak <command> --help{RESET} for a command's flags and details.\n"
    ));
    for line in HELP_FOOTER {
        help_line(line);
    }
    help_line("");
    help_line(&format!(
        "{WHITE}{BOLD}Docs{RESET}        {GREEN}{UNDERLINE}https://oak.space/oak/oak/docs{RESET}"
    ));
    help_line(&format!(
        "{WHITE}{BOLD}Discord{RESET}     {GREEN}{UNDERLINE}https://oak.space/discord{RESET}"
    ));
}

/// The command groups in `oak --help`. Each group is tinted by what it acts
/// on, so related commands read as a block:
///   GREEN    the working tree
///   YELLOW   branches and tasks
///   BLUE     the server: syncing, access, and what's set up there
///   CYAN     history
///   WHITE    accounts and tools
///
/// Keep this in sync with the clap `Commands` enum: every user-facing
/// top-level command should appear in exactly one group.
pub(crate) fn help_groups() -> Vec<HelpGroup> {
    use output::colors::*;
    vec![
        (
            "Working tree",
            GREEN,
            vec![
                ("init", "Create a repository here"),
                ("clone", "Clone a repository"),
                ("status", "Show what changed"),
                ("diff", "Show changes against HEAD, a branch or a commit"),
                ("commit", "Checkpoint your changes on this branch"),
                ("restore", "Restore files from HEAD or another commit"),
                ("reset", "Discard uncommitted changes"),
                ("undo", "Bring back uncommitted work a command threw away"),
                ("conflict", "Inspect and resolve a conflict"),
                ("sparse", "Choose which folders this checkout holds"),
            ],
        ),
        (
            "Branches",
            YELLOW,
            vec![
                ("start", "Start a task on a new branch in a new worktree"),
                ("switch", "Switch to a branch, or create one"),
                ("branch", "List, inspect, rename and reopen branches"),
                ("desc", "Set the branch description (the merge message)"),
                ("ready", "Mark a branch ready to merge"),
                ("finish", "Describe, checkpoint and publish a branch"),
                ("merge", "Squash-merge a branch onto main"),
                ("close", "Close a branch without merging it"),
                ("worktree", "Make and manage parallel checkouts"),
            ],
        ),
        (
            "Syncing",
            BLUE,
            vec![
                ("push", "Publish this branch"),
                ("pull", "Update this branch, then merge in main"),
                ("fetch", "Refresh the local copy of main"),
            ],
        ),
        (
            "History",
            CYAN,
            vec![
                ("log", "Show commit history"),
                ("show", "Show a commit and what it changed"),
                ("blame", "Show which commit each line comes from"),
                ("why", "Show the tasks that shaped a line, and why"),
                ("hash", "Print the HEAD commit hash"),
                (
                    "ls, cat",
                    "Read the server's files without checking them out",
                ),
                ("revert", "Undo a commit, on the server"),
            ],
        ),
        (
            "Access",
            BLUE,
            vec![
                ("group", "Manage an org's groups and what they can reach"),
                ("groups", "List the groups you're in"),
                ("access", "List and change a repo's path rules"),
                ("owners", "Show who owns a path, or what a branch touches"),
                ("crypt", "Encrypt a folder, and give its readers the key"),
                ("device", "Manage the keys that open encrypted paths"),
            ],
        ),
        (
            "On the server",
            BLUE,
            vec![
                ("repo", "Create, list, archive, transfer and delete repos"),
                ("org", "Manage orgs, their members and agents"),
                (
                    "mark",
                    "Pointers to commits on main, for checks and deploys",
                ),
                ("page", "Serve a folder of main as a website"),
                ("webhook", "Manage a repo's webhooks"),
                ("retention", "Keep only the newest versions of files"),
                ("forget", "Erase a file's contents from every commit"),
                ("open", "Open the repo in a browser"),
            ],
        ),
        (
            "Account",
            WHITE,
            vec![
                ("login", "Log in to an Oak server"),
                ("logout", "Log out of an Oak server"),
                ("whoami", "Print the username you're logged in as"),
                ("auth", "Show your credential, and manage API keys"),
            ],
        ),
        (
            "Tools",
            WHITE,
            vec![
                ("import", "Publish a git history to a new repo"),
                ("export", "Write history into a git repository"),
                ("doctor", "Check that history and file content are intact"),
                ("docs", "Read Oak's docs, or a repository's"),
                ("environment", "List the environment variables Oak reads"),
                ("skill", "Install the skill that teaches agents Oak"),
                ("completions", "Print or install shell completions"),
                ("feedback", "Send feedback to the Oak team"),
                ("upgrade", "Upgrade the Oak CLI"),
            ],
        ),
    ]
}
