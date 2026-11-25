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
/// isn't a terminal (same gate as all command output — see `output`), so the
/// line arrives here already plain or already colored.
pub(crate) fn help_line(s: &str) {
    output::print_line(s);
}

pub(crate) fn print_help() {
    use output::colors::*;

    let version = env!("CARGO_PKG_VERSION");

    // Monochrome wordmark banner. The old green tree-glyph mark is retired
    // — the oak symbol is now the compass mark used on oak.space, which a
    // terminal can't render faithfully, so the banner leads with the
    // wordmark instead.
    help_line(&format!("{BOLD}Oak VCS{RESET}"));
    help_line(&format!("{DIM}v{version}{RESET}\n"));
    help_line(&format!(
        "{WHITE}{BOLD}Usage:{RESET} oak {DIM}[--timings]{RESET} <command> {DIM}[args]{RESET}\n"
    ));

    // The baseline flow — what most people want on day one.
    help_line(&format!("{BRIGHT_GREEN}{BOLD}Getting started{RESET}"));
    for (cmd, desc) in [
        ("oak init", "Create a repository in the current directory"),
        ("oak clone ORG/REPO", "Or clone an existing one"),
        ("oak start \"SUMMARY\"", "Start a task in its own worktree"),
        ("oak commit", "Checkpoint your work locally"),
        ("oak merge", "Squash-merge the task onto main"),
        ("oak push --repo ORG/REPO", "First push of a new repo"),
    ] {
        help_line(&format!("  {BRIGHT_GREEN}{cmd:<26}{RESET}{desc}"));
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

/// The command groups in `oak --help`. Each group is tinted by the domain it
/// acts on, so related commands read as a block:
///   GREEN    the local repository and working tree
///   YELLOW   branches and tasks (moves HEAD around, lands on main)
///   BLUE     talks to the server: sync, account, groups, marks, sites
///   CYAN     read-only inspection (history, refs, remote peeks)
///   WHITE    storage and misc utilities
///
/// Keep this in sync with the clap `Commands` enum: every user-facing
/// top-level command should appear in exactly one group.
pub(crate) fn help_groups() -> Vec<HelpGroup> {
    use output::colors::*;
    let mut groups: Vec<HelpGroup> = vec![
        (
            "Repository & working tree",
            GREEN,
            vec![
                ("init", "Create a repository here"),
                ("clone", "Clone a repository, or pick one interactively"),
                ("status", "Show working tree status"),
                ("diff", "Browse changes vs HEAD, a branch, or a commit"),
                ("commit", "Checkpoint your changes locally"),
                ("restore", "Restore files from HEAD or a commit"),
                ("reset", "Discard uncommitted changes"),
                ("conflict", "Inspect or resolve in-progress conflicts"),
                ("change", "Capture uncommitted changes without committing"),
            ],
        ),
        (
            "Branches & tasks",
            YELLOW,
            vec![
                ("start", "Start a task in a new worktree on a new branch"),
                ("switch", "Switch to or create a branch"),
                ("branch", "List, inspect, review, or rename branches"),
                ("desc", "Set the branch description (the merge message)"),
                (
                    "finish",
                    "Finalize a branch: preflight, push, description sync",
                ),
                (
                    "approve",
                    "Approve a branch's changes in paths your groups own",
                ),
                ("merge", "Squash-merge a branch into main on the server"),
                ("close", "Close a branch without merging"),
                ("worktree", "Make and manage parallel checkouts"),
                (
                    "split",
                    "Split a branch's commits into independent branches",
                ),
            ],
        ),
        (
            "Sync with the server",
            BLUE,
            vec![
                ("push", "Publish the current branch"),
                ("pull", "Update this branch, then merge in main"),
                ("fetch", "Refresh the local copy of main"),
            ],
        ),
        (
            "History & inspection",
            CYAN,
            vec![
                ("log", "Show commit history"),
                ("blame", "Show which commit each line comes from"),
                ("hash", "Print the current HEAD commit hash"),
                ("agent state", "The repo's state and next actions, as JSON"),
                (
                    "ls|cat",
                    "Peek at the remote without widening your checkout",
                ),
                ("sparse", "Manage a partial checkout"),
            ],
        ),
        (
            "Account, groups & access",
            BLUE,
            vec![
                ("login", "Log in to an Oak server"),
                ("logout", "Log out of an Oak server"),
                ("whoami", "Show the logged-in username"),
                ("crypt", "Encrypted files and folders"),
                ("device", "This machine's key for encrypted paths"),
                ("auth", "Show which credential is in use and who you are"),
                ("repo", "List, move, or change the visibility of repos"),
                ("open", "Open the repo or branch in a browser"),
                ("groups", "List the groups you're in"),
                ("group", "Manage an org's groups and their repo access"),
                ("access", "List a repo's path rules and who owns them"),
                (
                    "owners",
                    "Show who owns a path, or what this branch touches",
                ),
            ],
        ),
        (
            "Marks & pages",
            BLUE,
            vec![
                ("mark", "Move and follow marks, and read their logs"),
                ("page", "Oak Pages sites served at https://NAME.oak.page/"),
            ],
        ),
    ];

    groups.extend([
        (
            "Storage & health",
            WHITE,
            vec![
                (
                    "doctor",
                    "Check integrity: remote content, local refs, trees, files",
                ),
                (
                    "retention",
                    "Keep only the newest versions of files in a directory",
                ),
            ],
        ),
        (
            "More",
            WHITE,
            vec![
                (
                    "import",
                    "Publish a git history to a new repo on the server",
                ),
                ("export", "Export history into a git repository"),
                ("docs", "Read Oak's docs, or a repository's"),
                ("environment", "List the environment variables Oak reads"),
                ("skill", "Install the agent skill that teaches agents Oak"),
                ("feedback", "Send feedback to the Oak team"),
                ("completions", "Print or install shell completions"),
                ("upgrade", "Upgrade the Oak CLI"),
            ],
        ),
    ]);
    groups
}
