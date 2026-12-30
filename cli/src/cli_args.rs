//! The `oak` command line: clap's definitions of every command, subcommand
//! and argument. `main.rs` parses these and dispatches.

use super::*;

use clap::builder::styling::{AnsiColor, Styles};
use clap::{Args, Subcommand};

/// Green-on-default styling for clap's auto-generated help, so
/// `oak <command> --help` matches the hand-rolled `oak --help` banner:
/// bold-white section headers, green command/flag literals and value
/// placeholders. clap only emits these when its `color` feature is on and
/// the stream is a TTY (ColorChoice::Auto), so piped output stays clean.
pub(super) fn help_styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::White.on_default().bold())
        .usage(AnsiColor::White.on_default().bold())
        .literal(AnsiColor::Green.on_default())
        .placeholder(AnsiColor::Green.on_default())
}

pub(super) const EXIT_CODE_HELP: &str = "\
Exit codes:
  0 success
  1 generic error
  2 usage error
  3 repository locked (retryable)
  4 the working tree blocked the operation: uncommitted changes, or an
    interrupted update to recover first (`oak status --json` names how)
  5 merge/sync conflicts or in-progress conflict state
  6 network, server, or auth failure
  7 merge prediction uncertified (no authoritative target head, or no
    prediction ran at all; run `oak fetch`)
  8 integrity proof inconclusive (the server's proof ran out of budget; not
    evidence of missing content; narrow the scope, e.g. `--shallow`/`--depth`)

Partial clones:
  oak clone <org>/<repo> --path <prefix>   clone only these directories
  oak sparse                               show or change them
  OAK_ALLOW_PARTIAL_CLONE=1                 recovery: skip blobs a broken server
                                           failed to ship (instead of erroring)";

#[derive(Parser)]
#[command(name = "oak")]
// Not the file name, which is `oak.exe` on Windows.
#[command(bin_name = "oak")]
#[command(about = "Oak: a version control system")]
#[command(version)]
#[command(styles = help_styles())]
// Wrap help to the terminal, but no wider than this: long lines are hard to
// read on a wide terminal. clap propagates it to every subcommand.
#[command(max_term_width = 100)]
#[command(after_help = EXIT_CODE_HELP)]
pub(super) struct Cli {
    /// Print timing for each phase to stderr (also via `OAK_TIMINGS=1`).
    /// Goes before the subcommand: `oak --timings push`.
    #[arg(long)]
    pub(super) timings: bool,

    #[command(subcommand)]
    pub(super) command: Commands,
}

#[derive(Subcommand)]
pub(super) enum Commands {
    /// Create a repository here, or in PATH
    ///
    /// In a folder with a `.git`, offers to import its history.
    Init(InitArgs),

    /// Checkpoint your changes on this branch
    ///
    /// Commits every change, or only the PATHS given; there is no staging
    /// area. Commits carry no message: the branch description says what the
    /// branch does (`oak desc`). They stay local until `oak push`.
    Commit(CommitArgs),

    /// Squash-merge a branch into main on the server
    ///
    /// This changes the server, not only this checkout: it pushes BRANCH
    /// (default: the current one), then the server squash-merges it into
    /// main, advancing the remote main and closing the branch. The branch
    /// description becomes the commit message on main. There is no push
    /// afterwards. Merging the current branch then switches to a fresh
    /// branch on the new main; merging any other leaves this checkout as
    /// it is.
    /// Nothing runs on the server before or after a merge; marks record what
    /// passed (`oak mark`). `--dry-run --json` predicts the result without
    /// changing anything.
    Merge(MergeArgs),

    /// Switch to a branch, or detach HEAD at a commit
    ///
    /// With no name, pick a branch interactively.
    Switch(SwitchArgs),

    /// Close a branch without merging it
    ///
    /// Closes NAME, or the current branch. `oak branch reopen` opens it
    /// again.
    ///
    /// With `--remote --json`, close several branches without a checkout by
    /// pinning each to its head: `oak close --remote A@FULL_HEAD
    /// B@FULL_HEAD --reason superseded --json`. A branch whose head differs
    /// from its pin is left open. A push that lands between that check and
    /// the close is reported afterwards as `closed_after_head_moved` (exit 5);
    /// `fence_verified: "unchecked"` (exit 6) means the last check couldn't
    /// run. Exits 0 only when every branch closed at its pin.
    Close(CloseArgs),

    /// Mark a branch ready to merge, or clear it with --off
    ///
    /// Ready says the work is done. It holds for the head it was set on:
    /// the next push clears it, and so do closing and merging. `oak finish`
    /// sets it. Merging never asks for it. `oak branch list --ready` lists
    /// ready branches.
    Ready(ReadyArgs),

    /// Set the branch description, which becomes the merge message
    Desc(DescArgs),

    /// Make and manage parallel checkouts of this repository
    ///
    /// A worktree is a separate checkout on its own branch, made from this
    /// one without downloading anything already here. Use one per parallel
    /// task. One branch can be checked out in only one of them.
    Worktree(WorktreeArgs),

    /// Start a task in a new worktree on a new branch
    ///
    /// Makes a worktree (a separate checkout) beside this one, named after
    /// the branch, and creates a branch there named after SUMMARY from
    /// latest main. Sets its description to SUMMARY and pushes it (skipped
    /// by `--no-push`). Build caches (`target/`, `node_modules/`) are
    /// copied in as reflinks where the file system allows. This checkout is
    /// left as it is. Work in the worktree; `oak finish` there removes it.
    // Args live in their own struct so clap builds them in a separate
    // function: `Commands::augment_subcommands` is one huge stack frame in
    // debug builds, and the parse tests run on 2 MiB test threads.
    Start(StartArgs),

    /// Describe, checkpoint and publish a branch in one step
    ///
    /// Checks the branch can publish, saves the description, commits any
    /// changes, pushes, and marks the branch ready. In a worktree made by
    /// `oak start`, it then deletes the worktree (kept when the branch
    /// conflicts with main, in a clone of a git repository, or with
    /// --keep-worktree). If a step fails, the JSON names the command to run
    /// next.
    Finish(FinishArgs),

    /// List, inspect, rename and reopen branches
    Branch(BranchArgs),

    /// Inspect and resolve a merge or pull conflict
    Conflict(ConflictArgs),

    /// Restore files from HEAD or another commit
    Restore(RestoreArgs),

    /// Browse changes vs HEAD, a branch, or a commit
    ///
    /// On a terminal this opens the full-screen browser: arrow keys, vi/less
    /// keys (j/k, Space, f/b, d/u, g/G) and emacs keys (^N/^P, ^V/M-v, M-</M->)
    /// all navigate; `?` lists every binding
    // Args in their own struct: inline, its 20 flags made up a large part of
    // `Commands::augment_subcommands`'s debug stack frame (see `Start`).
    Diff(DiffArgs),

    /// Show the branch and what changed in the working tree
    Status(StatusArgs),

    /// Print the HEAD commit hash, bare, for scripts
    Hash,

    /// Show commit history
    ///
    /// On a terminal this opens the full-screen viewer: arrow keys, vi/less
    /// keys (j/k, Space, f/b, d/u, g/G) and emacs keys (^N/^P, ^V/M-v, M-</M->,
    /// ^S search, ^G cancel) all navigate; `?` lists every binding
    // Args in their own struct, like `Diff` (debug stack frame).
    Log(LogArgs),

    /// Show a commit: its description and what it changed
    ///
    /// Compares the commit with the one before it on its branch. `COMMIT:PATH`
    /// prints a file as that commit has it. Commits and files that aren't
    /// stored here are downloaded.
    Show(ShowArgs),

    /// Show which commit each line of a file comes from
    ///
    /// Shows the working tree's version, with lines that are not committed
    /// marked as such, or a commit's with --rev. Lines that arrived through a
    /// merged branch belong to its squash merge. Renames are followed. Nothing
    /// is fetched: in a shallow clone, a ^ marks lines from that commit or an
    /// older one that isn't stored here.
    // Args in their own struct, like `Diff` (debug stack frame).
    Blame(BlameArgs),

    /// Show the tasks that shaped a line, and why
    ///
    /// Follows a line back through every task that changed it, not only the
    /// last one, and shows each task's description and the line as that task
    /// left it. A line that was rewritten beyond recognition is where the
    /// trail ends. Older versions of the file that aren't stored here are
    /// downloaded.
    Why(WhyArgs),

    /// Publish this branch's commits
    ///
    /// The first push of a new repo names where it goes: `oak push --repo
    /// ORG/REPO`. Pushes to main are refused; merge a branch instead.
    Push(PushArgs),

    /// Update this branch, then merge in main
    ///
    /// Fetches new commits on this branch, then merges in what landed on
    /// main.
    ///
    /// Also the recovery for a working-tree update that was killed part-way
    /// (`oak status --json` reports `progress_state.kind:
    /// "interrupted_update"`, and commit/finish/reset exit 4 with
    /// `interrupted_worktree_update` until it is recovered): `oak pull
    /// --abort` recovers and stops; `oak pull` recovers and then pulls.
    Pull(PullArgs),

    /// Refresh the local copy of main
    ///
    /// Doesn't touch the working tree or merge anything. Use it to see what's
    /// new on main before `oak pull` or `oak merge`.
    Fetch(FetchArgs),

    /// Discard uncommitted changes
    ///
    /// Asks first; `-f` skips the question.
    Reset(ResetArgs),

    /// Bring back uncommitted work a command threw away
    ///
    /// Oak saves uncommitted changes, files never committed included, before
    /// `oak reset`, `oak restore`, `oak switch --clean`, `oak pull --abort`
    /// and `oak conflict take`. `oak undo` puts the files back; run it again
    /// to go further back. What it replaces is saved too, so an undo can be
    /// undone. Commits stay: files from before one come back as uncommitted
    /// changes.
    ///
    /// Saves stay on this machine, in `.oak/undo`, for 14 days. Ignored files
    /// are not saved.
    Undo(UndoArgs),

    /// Clone a repository
    ///
    /// Puts you on a new branch of your own, from the latest main. A git URL
    /// is imported into a new Oak repository instead, and `oak push` opens
    /// pull requests on it. With no repository, pick one interactively.
    // Args in their own struct, like `Diff` (debug stack frame).
    Clone(CloneArgs),

    /// Check that history and file content are intact
    ///
    /// With --repo, check remote content integrity, commits to bytes.
    /// Exits 0 when verified, 6 when the proof found a problem, and 8 when
    /// the proof ran out of budget (inconclusive; narrow it with --depth).
    /// `--json` adds `outcome`: `verified`, `failed`, or `inconclusive`.
    ///
    /// The subcommands are narrower diagnostics: `file` reads one
    /// file at a commit, `blob` inspects one blob on the remote, and
    /// `compact` rewrites an old local database in the current format.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Doctor(DoctorArgs),

    /// List the environment variables Oak reads
    ///
    /// The variables Oak reads, and those its libraries honor (proxies,
    /// HOME, TMPDIR), with their values (secrets only as set or unset), and
    /// what Oak does on the network in the background.
    #[command(alias = "env")]
    Environment(EnvironmentArgs),

    /// Serve a folder of main as a website
    ///
    /// Oak Pages: static sites served at https://NAME.oak.page/, or on your
    /// own domains, from a folder of a repo's main branch.
    #[command(alias = "site")]
    Page(PageArgs),

    /// Choose which folders this checkout holds
    ///
    /// A sparse checkout holds only some directories (the "cone"). Files
    /// outside it aren't written to disk and their content isn't downloaded,
    /// but they stay in the repo and commits leave them as they are. With no
    /// subcommand, prints the cone.
    ///
    /// In a clone made with `--path`, a change fetches the checkout again, so
    /// commit and push first. `disable` is refused there: clone again with
    /// `--path /` for everything.
    Sparse(SparseArgs),

    /// Named pointers to commits on main, for checks and deploys
    ///
    /// One mark per thing you deploy or release (`server-prod`, `cli`). Its
    /// follower (`oak mark follow`) checks each change under the mark's
    /// paths, moves the mark when the check passes, and deploys the move. A
    /// rollback moves it back. Marks live on the server; creating and
    /// changing them takes an org owner or admin.
    Mark(MarkArgs),

    /// Read Oak's docs, or a repository's
    ///
    /// With no PAGE, list the pages: each name and its first sentence. A
    /// page is a Markdown or text file in the repository's docs folder, named
    /// by its path there without the extension (`oak docs merging`). Without
    /// --repo this reads Oak's own docs (oak/oak).
    Docs(DocsArgs),

    /// Keep only the newest versions of files in a directory
    ///
    /// Older versions keep their commits and history, but the server stops
    /// serving their content and reclaims the storage. Content an open branch
    /// head or a file outside the rule still uses is always kept. Rules
    /// live on the server; changing one takes an org owner or admin.
    Retention(RetentionArgs),

    /// Erase a file's contents from every commit, for good
    ///
    /// For a file that should never have been committed. Every version the
    /// path has had goes, on every branch, and can't be added again. Commits
    /// keep their hashes, so nobody has to clone again. The version on main
    /// now stays, so remove or replace the file there first.
    ///
    /// Copies people already have stay with them: change any password or key
    /// the file held. Takes an org owner or admin.
    Forget(ForgetArgs),

    /// Encrypt a folder, and give its readers the key
    ///
    /// Files in an encrypted path, and their names, are encrypted on this
    /// machine before they are sent, so the server can't read them. Everyone
    /// who reads the path needs its key as well as access to it.
    Crypt(CryptArgs),

    /// Manage the keys that open encrypted paths
    ///
    /// Each machine has a device key, and encrypted paths give their keys to
    /// it. Its private half never leaves the machine.
    Device(DeviceArgs),

    /// List and change a repo's path rules
    ///
    /// A path rule puts a folder under a group, and says who may read and
    /// write it. The deepest rule over a path wins. Rules live on the server;
    /// rules over folders you can't read aren't listed.
    Access(AccessArgs),

    /// Show who owns a path, or what this branch touches
    ///
    /// The deepest path rule covering a path says who owns it. With --branch,
    /// the rules the current branch touches, with their owner groups (the
    /// same block is in `oak finish --json` and `oak merge --json`). Read-only.
    Owners(OwnersArgs),

    /// List the groups you're in
    ///
    /// The groups you're in, across your orgs (or in --org).
    Groups(GroupsArgs),

    /// Manage an org's groups and what they can reach
    ///
    /// An org's groups: who can reach which repos, and who path rules name
    /// (`@group/web`). Give a group Read or Write on a repo and everyone in it
    /// gets that. A member of a sub-group counts as a member of every group
    /// above it; a group's maintainers run it and every group below it. Every
    /// org has the built-in `public` (anyone) and `members` (everyone in the
    /// org). `oak team` is the old name.
    #[command(alias = "team")]
    Group(GroupArgs),

    /// Manage organizations, their members and agents
    ///
    /// The org itself: its members and their roles, the audit log, storage,
    /// and the org's agents and their keys. Who reaches which repo is set
    /// with `oak group`.
    Org(OrgArgs),

    /// Manage a repo's webhooks
    ///
    /// A webhook POSTs a JSON event to a URL when a branch is created or
    /// closed, on a push or merge, and when a mark moves or is checked.
    /// Takes write access to the repo.
    Webhook(WebhookArgs),

    /// Undo a commit on the server
    ///
    /// The server writes a commit that undoes COMMIT and lands it on
    /// COMMIT's own branch, usually main. It refuses when files the commit
    /// touched have changed since. Run `oak pull` afterwards to get it.
    ///
    /// With --branch, it takes COMMIT's changes out on a new branch here,
    /// around what later work did to the same files, for you to test and
    /// merge.
    Revert(RevertArgs),

    /// List a folder on the server without checking it out
    ///
    /// Reads a folder of a branch or commit on the server, such as one
    /// outside a partial checkout. Changes nothing here. Folders you can't
    /// read are left out.
    Ls(LsArgs),

    /// Print a file from the server without checking it out
    ///
    /// The bytes are checked against the commit's hash before they're
    /// printed. Changes nothing here.
    Cat(CatArgs),

    /// Publish a git history to a new repo on the server
    ///
    /// Reads the history straight from git and publishes it to ORG/REPO one
    /// window at a time, so even a very large repository never needs a full
    /// local Oak copy: disk use stays at about one window, and file content
    /// is dropped locally once the server has it. Each window moves the new
    /// repository's main forward, and running the same command again after
    /// an interruption resumes where main stopped.
    ///
    /// When it finishes, `oak clone ORG/REPO --shallow` gives you a checkout.
    /// To convert a git checkout in place instead, use `oak init --import-git`.
    Import(ImportArgs),

    /// Export history into a git repository
    ///
    /// Write a branch's history into a new git repository and check it out.
    ///
    /// Every commit keeps its author, message and timestamp, and merges within
    /// the branch keep both parents. Local Git imports retain original IDs
    /// when trees and parents match. Every tracked file is written, whatever
    /// .gitignore or your git hooks say.
    Export(ExportArgs),

    /// Upgrade the Oak CLI
    ///
    /// Downloads the latest release from oak.space and checks its signature
    /// before replacing this binary.
    Upgrade(UpgradeArgs),

    /// Log in to an Oak server
    ///
    /// Opens your browser to approve this device; you can sign up there too.
    /// Where no browser can open, it prints a URL to open elsewhere and asks
    /// for the code shown there. With nobody to approve it, set OAK_API_KEY to
    /// an API key instead.
    Login(LoginArgs),

    /// Log out of an Oak server
    Logout(LogoutArgs),

    /// Print the username you're logged in as
    Whoami(WhoamiArgs),

    /// Create, list, archive, transfer and delete repositories
    Repo(RepoArgs),

    /// Show which credential is in use, and manage API keys
    Auth(AuthArgs),

    /// Open the repo or a Pages site in a browser
    Open(OpenArgs),

    /// Send feedback or a feature request to the Oak team
    ///
    /// With no -m/--file on an interactive terminal, opens $VISUAL/$EDITOR
    /// with a git-style commented template. Non-interactive callers must
    /// pass -m or --file ('-' for stdin); otherwise the command exits 2
    /// immediately instead of blocking on an editor. A contact email is
    /// optional: pass --email, set OAK_EMAIL, or answer the one-time
    /// interactive prompt (cached in ~/.config/oak/feedback.json).
    #[command(alias = "feature-request")]
    Feedback(FeedbackArgs),

    /// Print or install shell completions
    ///
    /// With a shell name, print the script to stdout:
    ///
    ///   source <(oak completions bash)
    ///
    /// With --install, write it where your shell loads completions from
    /// (zsh: ~/.zfunc/_oak, bash: ~/.local/share/bash-completion/completions/oak,
    /// fish: ~/.config/fish/completions/oak.fish), creating directories as
    /// needed. The shell comes from $SHELL unless you name it. If your startup
    /// file is missing a line the shell needs to load the script, Oak prints
    /// that line; it never edits startup files itself.
    ///
    /// The script asks oak itself what to offer, so org and repo names
    /// (`oak clone zach/<Tab>`) come from the server, cached for five
    /// minutes in ~/.config/oak/completion-cache.json.
    ///
    /// elvish and powershell can be printed but not installed.
    #[command(verbatim_doc_comment)]
    Completions(CompletionsArgs),

    /// Install the skill that teaches agents to use Oak
    ///
    /// A `SKILL.md` and reference files in the Agent Skills format, for
    /// coding agents such as Claude Code. They're built into this binary, so
    /// an installed skill describes the CLI that wrote it.
    Skill(SkillArgs),
    /// Ask who else is changing the same files, for the next `oak status`
    #[command(name = commands::others::REFRESH_COMMAND, hide = true)]
    RefreshOthers,
}

#[derive(Args)]
pub(super) struct InitArgs {
    /// Directory to initialize (defaults to current directory)
    pub(super) path: Option<PathBuf>,

    /// Emit one JSON receipt on stdout (never prompts): the repository
    /// path, the branch it starts on, and commits imported from git.
    #[arg(long)]
    pub(super) json: bool,

    /// Import the history of the git repository in this directory
    /// without asking. Required to import when there is no terminal.
    #[arg(long, conflicts_with = "no_import_git")]
    pub(super) import_git: bool,

    /// Start an empty repository beside an existing `.git` without asking.
    #[arg(long)]
    pub(super) no_import_git: bool,

    /// Write AGENTS.md, which tells coding agents to use Oak here, without
    /// asking. In a directory that is already a repository, only that.
    #[arg(long)]
    pub(super) agents_md: bool,
}

#[derive(Args)]
pub(super) struct CommitArgs {
    /// Commit only changes under these paths (files or directories).
    /// With no paths, every change in the working tree is committed.
    pub(super) paths: Vec<PathBuf>,

    /// Refused compatibility flag: Oak commits are messageless; use `oak desc "..."` (or `oak desc --file`).
    #[arg(short = 'm', long = "message", value_name = "TEXT")]
    pub(super) message: Option<String>,

    /// Skip pre-commit and post-commit hooks for this commit
    #[arg(long)]
    pub(super) no_verify: bool,

    /// Commit files that leave an encrypted path, which stores them in
    /// plaintext
    #[arg(long)]
    pub(super) allow_decrypt: bool,

    /// After checkpointing locally, explicitly publish pending branch commits
    #[arg(long)]
    pub(super) push: bool,

    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,

    /// Suppress human success/no-op text
    #[arg(long)]
    pub(super) quiet: bool,
}

#[derive(Args)]
pub(super) struct MergeArgs {
    /// Preview the merge without pushing or changing files or branches.
    /// Verifies main's head against the remote first (one request; main
    /// is fetched only when it moved) so the verdict is certified
    /// against the main this merge would land on.
    #[arg(long)]
    pub(super) dry_run: bool,

    /// With --dry-run: make no network request. The prediction then
    /// uses local main as it is and is reported uncertified (exit 7).
    #[arg(long, requires = "dry_run")]
    pub(super) offline: bool,

    /// Branch to merge (defaults to current branch)
    pub(super) branch: Option<String>,

    /// Emit machine-readable JSON. With --dry-run this emits the merge
    /// prediction; otherwise it emits the actual server merge result.
    #[arg(long)]
    pub(super) json: bool,

    /// Accepted so older scripts keep working; it changes nothing.
    #[arg(long, hide = true)]
    pub(super) force: bool,

    /// Accepted so older scripts keep working; it changes nothing: no
    /// check holds a merge back, so there is nothing to wait for. (It still takes an optional number of
    /// minutes: put BRANCH before it, `oak merge BRANCH --wait`.)
    #[arg(
        long,
        hide = true,
        value_name = "MINUTES",
        num_args = 0..=1,
        default_missing_value = "30",
        value_parser = parse_merge_wait_minutes
    )]
    pub(super) wait: Option<u64>,
}

#[derive(Args)]
pub(super) struct SwitchArgs {
    /// Branch name or commit hash. Omit to pick a branch interactively.
    pub(super) name: Option<String>,

    /// Create a new branch and switch to it. Omit NAME to generate one.
    #[arg(short = 'c', long = "create")]
    pub(super) create: bool,

    /// Start from latest available main cleanly, discarding current working-tree changes
    #[arg(long)]
    pub(super) clean: bool,

    /// Deprecated alias for --clean when creating a branch.
    #[arg(long, hide = true)]
    pub(super) discard: bool,

    /// Detach HEAD at the given commit (treat name as commit hash)
    #[arg(short, long)]
    pub(super) detach: bool,

    /// Accepted for symmetry with `oak branch ... --remote`; behaves
    /// exactly like plain `oak switch NAME`, which already fetches NAME
    /// from the configured remote when it is not available locally.
    #[arg(long, requires = "name", conflicts_with_all = ["create", "detach"])]
    pub(super) remote: bool,

    /// Emit one JSON receipt on stdout (progress on stderr): the branch
    /// and head now checked out, and the ones before. Needs NAME or -c
    /// (the interactive picker cannot run under --json).
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct CloseArgs {
    /// Branch name, or BRANCH@FULL_HEAD (repeatable with --remote --json)
    #[arg(value_name = "NAME")]
    pub(super) names: Vec<String>,

    /// Close the branch on the configured remote without switching to it
    #[arg(long)]
    pub(super) remote: bool,

    /// Explicit audit reason for closing the branch
    #[arg(long, value_name = "REASON")]
    pub(super) reason: Option<String>,

    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct ReadyArgs {
    /// Branch name (default: the current branch)
    pub(super) name: Option<String>,

    /// Clear the mark instead
    #[arg(long)]
    pub(super) off: bool,

    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct DescArgs {
    /// New description
    #[arg(conflicts_with = "file")]
    pub(super) description: Option<String>,

    /// Read description from a UTF-8 file, or '-' for stdin
    #[arg(long, value_name = "FILE")]
    pub(super) file: Option<String>,

    /// Emit a JSON receipt: branch, description, local_saved, and
    /// remote_synced (true/false/"unknown"/"not_linked") with retry guidance
    #[arg(long)]
    pub(super) json: bool,

    /// Append the text (inline or --file) to the current description,
    /// after a blank line (the existing text is kept byte for byte).
    /// Refuses (`description_stale`, with a machine `state`) instead of
    /// overwriting when the local description is pending or differs from
    /// the remote one (exit 5), or when the remote copy cannot be read
    /// (`remote_unverified`, exit 6, retryable); the error names the
    /// exact refresh command.
    #[arg(long)]
    pub(super) append: bool,

    /// Set the note only key holders of the encrypted path PATH can read.
    /// The rest of the description stays
    #[arg(long, value_name = "PATH", conflicts_with = "append")]
    pub(super) private: Option<String>,
}

#[derive(Args)]
pub(super) struct WorktreeArgs {
    #[command(subcommand)]
    pub(super) action: WorktreeCommands,
}

#[derive(Args)]
pub(super) struct FinishArgs {
    /// Branch description to save before finishing. Without this or
    /// `--desc-file`, the branch keeps the one it has.
    #[arg(long, conflicts_with = "desc_file")]
    pub(super) desc: Option<String>,

    /// Read branch description from a UTF-8 file, or '-' for stdin.
    #[arg(long = "desc-file", value_name = "FILE")]
    pub(super) desc_file: Option<String>,

    /// Keep the worktree after finishing.
    #[arg(long)]
    pub(super) keep_worktree: bool,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct BranchArgs {
    /// Emit machine-readable JSON. With no subcommand, lists branches.
    #[arg(long)]
    pub(super) json: bool,

    /// Print the current branch name, compatible with git branch --show-current
    #[arg(long)]
    pub(super) show_current: bool,

    #[command(subcommand)]
    pub(super) action: Option<BranchCommands>,
}

#[derive(Args)]
pub(super) struct ConflictArgs {
    #[command(subcommand)]
    pub(super) action: ConflictCommands,
}

#[derive(Args)]
pub(super) struct RestoreArgs {
    /// Paths to restore (restores everything if omitted)
    pub(super) paths: Vec<PathBuf>,

    /// Commit to restore from: a hash, a unique prefix, HEAD or HEAD~N
    /// (defaults to HEAD)
    #[arg(short, long)]
    pub(super) source: Option<String>,

    /// Skip confirmation prompt (also -y/--yes)
    #[arg(short, long, visible_short_alias = 'y', visible_alias = "yes")]
    pub(super) force: bool,

    /// Emit one JSON receipt on stdout (the discard list goes to
    /// stderr). Cannot prompt, so it requires --force.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct StatusArgs {
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,

    /// Emit bounded machine-readable JSON with recall metadata (implies
    /// --json)
    #[arg(long, conflicts_with_all = ["porcelain", "short"])]
    pub(super) compact: bool,

    /// Emit stable compact changed-path rows for scripts
    #[arg(long, conflicts_with = "json")]
    pub(super) porcelain: bool,

    /// Alias for --porcelain, compatible with git status --short
    #[arg(short = 's', long = "short", conflicts_with = "json")]
    pub(super) short: bool,

    /// Apply pending remote-merge branch reconciliation before printing
    #[arg(long, conflicts_with_all = ["porcelain", "short"])]
    pub(super) reconcile: bool,
}

#[derive(Args)]
pub(super) struct PushArgs {
    /// Server URL. If omitted, OAK_REMOTE overrides the stored remote for this invocation.
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Force push: overwrite remote history even when diverged
    #[arg(short, long)]
    pub(super) force: bool,

    /// Link a not-yet-linked repo to ORG/REPO without the interactive
    /// org picker. ORG must be an existing organization slug; the repo
    /// is created on the server if it doesn't exist. Lets scripted /
    /// agent pushes (no TTY) link a fresh repo on first push.
    #[arg(long = "repo", value_name = "ORG/REPO", env = "OAK_REPO")]
    pub(super) repo: Option<String>,

    /// Emit one machine-readable result after publication succeeds.
    #[arg(long)]
    pub(super) json: bool,

    /// Read-only: report what push would send (outgoing commits with
    /// parent/merge-parent edges, trees, and which referenced blobs the
    /// server already has) using push's own planner, bound to the local
    /// head and the observed server heads. The blob fields report server
    /// presence, not the upload set: push may still send present blobs
    /// inline (small operations) or re-upload blobs lacking verified
    /// receipts. `transport` names how push would publish the plan and
    /// `publication_blocked` is set when push would refuse it. Sends no
    /// mutating request. Output is JSON. Before a first push, pass
    /// --repo ORG/REPO for the destination; nothing is linked or created.
    #[arg(long)]
    pub(super) plan: bool,
}

#[derive(Args)]
pub(super) struct PullArgs {
    /// Server URL. If omitted, OAK_REMOTE overrides the stored remote for this invocation.
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Match the remote branch: local commits not on the remote move to a
    /// `<branch>.orphaned-<timestamp>` branch. Refuses uncommitted changes
    #[arg(short, long)]
    pub(super) force: bool,

    /// Continue a parent-sync after resolving conflicts
    #[arg(long)]
    pub(super) r#continue: bool,

    /// Abort a parent-sync in progress, or recover from an interrupted
    /// working-tree update without pulling (with --json: one receipt of
    /// what was written back, removed, and left untouched)
    #[arg(long)]
    pub(super) abort: bool,

    /// Emit one JSON receipt on stdout (progress on stderr): branch,
    /// head_before/after, parent, parent_head_before/after,
    /// commits_fetched, description outcome, convergence, and unknowns.
    /// Exit codes are unchanged (a parent-sync conflict still exits 5
    /// after printing the receipt). With --continue: a small receipt
    /// (branch and head after the sync completed).
    #[arg(long)]
    pub(super) json: bool,

    /// Refresh only the current branch head and metadata from the
    /// remote; skip the parent sync. Reports `parent_synced: false`, and
    /// `oak status` keeps showing that the branch still needs `oak pull`.
    #[arg(long, conflicts_with_all = ["continue", "abort"])]
    pub(super) branch_only: bool,

    /// With --continue: commit the resolved files even if a line in them
    /// looks like a conflict marker. For files that really contain such text.
    #[arg(long, requires = "continue")]
    pub(super) allow_markers: bool,
}

#[derive(Args)]
pub(super) struct FetchArgs {
    /// Server URL. If omitted, OAK_REMOTE overrides the stored remote for this invocation.
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit one JSON receipt on stdout (progress on stderr): local
    /// `main` head before and after, and whether it moved.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct ResetArgs {
    /// Specific path to reset (file or directory). If omitted, resets entire working directory.
    pub(super) path: Option<PathBuf>,

    /// Skip confirmation prompt (also -y/--yes)
    #[arg(short, long, visible_short_alias = 'y', visible_alias = "yes")]
    pub(super) force: bool,

    /// Emit one JSON receipt on stdout (the discard list goes to
    /// stderr). Cannot prompt, so it requires --force.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct UndoArgs {
    /// Only these files or folders. If omitted, everything.
    #[arg(conflicts_with_all = ["list", "save", "clear"])]
    pub(super) paths: Vec<PathBuf>,

    /// The save to go back to, by its number in --list
    #[arg(long, value_name = "SAVE", conflicts_with_all = ["list", "save", "clear"])]
    pub(super) to: Option<u64>,

    /// List the saves, newest first
    #[arg(long, conflicts_with_all = ["save", "clear"])]
    pub(super) list: bool,

    /// Save the files as they are now (for an agent's hooks)
    #[arg(long, conflicts_with = "clear")]
    pub(super) save: bool,

    /// Delete every save
    #[arg(long)]
    pub(super) clear: bool,

    /// Emit one JSON receipt on stdout
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct DoctorArgs {
    #[command(subcommand)]
    pub(super) action: Option<DoctorCommands>,

    /// Repository in ORG/REPO form
    #[arg(long, value_name = "ORG/REPO", required = true)]
    pub(super) repo: Option<String>,

    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// How much to check. Metadata checks history and folders. Existence also
    /// looks for every file in storage, and bytes reads and hashes them; both
    /// need you to be signed in, and bytes needs --depth plus --max-chunks or
    /// --max-bytes.
    #[arg(long, value_enum, default_value = "metadata")]
    pub(super) verify: commands::integrity::Verification,

    /// Limit verification to the newest N commits.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub(super) depth: Option<u32>,

    /// Stop after checking this many stored objects (existence and bytes).
    #[arg(long, value_name = "N")]
    pub(super) max_chunks: Option<usize>,

    /// Stop once this many bytes have been read (bytes).
    #[arg(long, value_name = "BYTES")]
    pub(super) max_bytes: Option<u64>,

    /// Emit the structured content-integrity report
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct EnvironmentArgs {
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct PageArgs {
    #[command(subcommand)]
    pub(super) action: SiteCommands,
}

#[derive(Args)]
pub(super) struct SparseArgs {
    #[command(subcommand)]
    pub(super) action: Option<SparseCommands>,

    /// Emit machine-readable JSON (for the default list view).
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct MarkArgs {
    #[command(subcommand)]
    pub(super) action: MarkCommands,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME", global = true)]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct DocsArgs {
    /// The page to print, such as `merging` or `cli`.
    pub(super) page: Option<String>,

    /// List the pages that contain every one of these words.
    #[arg(long, short = 's', value_name = "WORDS", conflicts_with = "page")]
    pub(super) search: Option<String>,

    /// The repository as OWNER/NAME (default: oak/oak).
    #[arg(long, value_name = "OWNER/NAME")]
    pub(super) repo: Option<String>,

    /// Server URL.
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct RetentionArgs {
    #[command(subcommand)]
    pub(super) action: Option<RetentionCommands>,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME", global = true)]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct ForgetArgs {
    /// The file, from the root of the repository.
    #[arg(value_name = "PATH")]
    pub(super) path: String,

    /// Erase it without asking for the path to be typed.
    #[arg(short = 'y', long)]
    pub(super) yes: bool,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME")]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct CryptArgs {
    #[command(subcommand)]
    pub(super) action: CryptCommands,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct DeviceArgs {
    #[command(subcommand)]
    pub(super) action: DeviceCommands,

    /// Server URL.
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct AccessArgs {
    #[command(subcommand)]
    pub(super) action: Option<AccessCommands>,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME", global = true)]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Subcommand)]
pub(super) enum AccessCommands {
    /// List the path rules (the default)
    List,
    /// Add a path rule to a folder
    ///
    /// The folder's owner group runs the rule. Readers and writers default
    /// to everyone who can read the repo; name people (`@user`) or groups
    /// (`@group/web`, `@public`) to narrow them. An empty `--read ""` leaves
    /// only the owner group and org owners and admins. Takes an org owner or
    /// admin, or, inside a folder a group owns, a maintainer of that group.
    Add {
        /// The folder, relative to the repo root (`/` for the whole repo).
        path: String,
        /// The group that owns it.
        #[arg(long, value_name = "GROUP")]
        owner: String,
        /// Who may read it (repeatable or comma-separated).
        #[arg(long = "read", value_name = "WHO")]
        readers: Option<Vec<String>>,
        /// Who may write it (repeatable or comma-separated).
        #[arg(long = "write", value_name = "WHO")]
        writers: Option<Vec<String>>,
        /// Let only one open branch at a time change it, for files that
        /// can't be merged. The first branch pushed has it until it is
        /// merged or closed.
        #[arg(long)]
        one_branch: bool,
    },
    /// Change a path rule's owner, readers or writers
    Set {
        /// The folder the rule is on.
        path: String,
        /// A new owner group.
        #[arg(long, value_name = "GROUP")]
        owner: Option<String>,
        /// Replace who may read it (repeatable or comma-separated).
        #[arg(long = "read", value_name = "WHO", conflicts_with = "read_default")]
        readers: Option<Vec<String>>,
        /// Replace who may write it (repeatable or comma-separated).
        #[arg(long = "write", value_name = "WHO", conflicts_with = "write_default")]
        writers: Option<Vec<String>>,
        /// Let everyone who can read the repo read it again.
        #[arg(long)]
        read_default: bool,
        /// Let everyone who can read it write it again.
        #[arg(long)]
        write_default: bool,
        /// Let only one open branch at a time change it, for files that
        /// can't be merged. The first branch pushed has it until it is
        /// merged or closed.
        #[arg(long, conflicts_with = "any_branches")]
        one_branch: bool,
        /// Let any number of branches change it again.
        #[arg(long)]
        any_branches: bool,
        /// `from-now` keeps every commit so far with the readers the rule
        /// had until now, so a wider `--read` opens only what comes next;
        /// `shown` removes the rule's history spans.
        #[arg(
            long,
            value_name = "MODE",
            value_parser = ["from-now", "shown"],
            conflicts_with = "history_spans"
        )]
        history: Option<String>,
        /// Replace the rule's history spans with these (repeatable):
        /// `FROM..TO [WHO,...]`. Each end is a commit on main, a date
        /// (YYYY-MM-DD, UTC) or an RFC 3339 time, and an empty end is open.
        /// WHO defaults to the readers the rule had before this change;
        /// `everyone` is the default readers.
        #[arg(long = "history-span", value_name = "SPAN")]
        history_spans: Vec<String>,
    },
    /// Remove a path rule; repo access applies to the folder again
    #[command(alias = "remove")]
    Rm {
        /// The folder the rule is on.
        path: String,
    },
}

#[derive(Args)]
pub(super) struct OwnersArgs {
    /// A repo-relative path.
    #[arg(
        value_name = "PATH",
        required_unless_present = "branch",
        conflicts_with = "branch"
    )]
    pub(super) path: Option<String>,

    /// The path rules the current branch touches.
    #[arg(long)]
    pub(super) branch: bool,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME", conflicts_with = "branch")]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct GroupsArgs {
    /// Only this org's groups (default: all of yours).
    #[arg(long, value_name = "ORG")]
    pub(super) org: Option<String>,

    /// Server URL (defaults to OAK_REMOTE, then oak.space).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct GroupArgs {
    #[command(subcommand)]
    pub(super) action: GroupCommands,

    /// The org (default: this checkout's).
    #[arg(long, global = true, value_name = "ORG")]
    pub(super) org: Option<String>,

    /// Server URL (default: this checkout's, or with --org, OAK_REMOTE
    /// first; then oak.space).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct OrgArgs {
    #[command(subcommand)]
    pub(super) action: OrgCommands,

    /// The org to act on (default: this checkout's). `list` and `create`
    /// don't use it.
    #[arg(long, global = true, value_name = "ORG")]
    pub(super) org: Option<String>,

    /// Server URL (default: this checkout's, or with --org, OAK_REMOTE
    /// first; then oak.space).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Subcommand)]
pub(super) enum OrgCommands {
    /// List the orgs you're in
    List,
    /// Show an org, your role in it, and its storage
    Show,
    /// Create an org; you own it
    Create {
        /// Its slug: lowercase letters, digits and `-`.
        slug: String,
        /// A line saying what it is.
        #[arg(long)]
        description: Option<String>,
    },
    /// Change an org's description (org owners and admins)
    Set {
        /// The new description.
        #[arg(long)]
        description: String,
    },
    /// List an org's members and their roles
    ///
    /// Add and remove people with `oak group add members USER` and `oak
    /// group remove members USER`.
    Members,
    /// Change someone's role in an org (org owners and admins)
    Role {
        /// Username.
        username: String,
        /// owner, admin or member.
        #[arg(value_parser = ["owner", "admin", "member"])]
        role: String,
    },
    /// Read an org's audit log, newest first
    ///
    /// Takes an org owner or admin.
    Audit {
        /// Only actions starting with this, such as `repo` or `group.deleted`.
        #[arg(long)]
        action: Option<String>,
        /// How many events.
        #[arg(short = 'n', long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: u32,
        /// Only events older than this id (the next page).
        #[arg(long, value_name = "ID")]
        before: Option<i64>,
    },
    /// Create, disable and delete the org's agents, and their keys
    ///
    /// An agent is a non-human account owned by the org. It reaches what the
    /// groups it's on reach (`oak group agent add GROUP AGENT`), never its
    /// creator's access.
    Agent {
        #[command(subcommand)]
        action: OrgAgentCommands,
    },
}

#[derive(Subcommand)]
pub(super) enum OrgAgentCommands {
    /// List the org's agents and their groups
    List,
    /// Create an agent
    Create {
        /// Its name, such as `deploy-bot`.
        name: String,
        /// A display name.
        #[arg(long)]
        display_name: Option<String>,
        /// Confine it to this repository of the org, whatever groups it's on.
        #[arg(long = "only-repo", value_name = "REPO")]
        repo: Option<String>,
    },
    /// Stop an agent's keys working, keeping its history
    Disable {
        /// The agent.
        name: String,
    },
    /// Let a disabled agent's keys work again
    Enable {
        /// The agent.
        name: String,
    },
    /// Delete an agent and its keys
    Delete {
        /// The agent.
        name: String,
        /// Don't ask.
        #[arg(long)]
        yes: bool,
    },
    /// List an agent's keys
    Keys {
        /// The agent.
        name: String,
    },
    /// Make a key for an agent and print it once
    ///
    /// The key goes to stdout alone, so it can be piped into a secret store.
    KeyCreate {
        /// The agent.
        name: String,
        /// A name for the key.
        key_name: String,
        /// What it may do: a comma-separated subset of read, write, release.
        #[arg(long, default_value = "read,write")]
        scopes: String,
    },
    /// Revoke one of an agent's keys
    KeyRm {
        /// The agent.
        name: String,
        /// The key's id, from `oak org agent keys`.
        id: i64,
    },
}

#[derive(Args)]
pub(super) struct WebhookArgs {
    #[command(subcommand)]
    pub(super) action: Option<WebhookCommands>,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME", global = true)]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub(super) json: bool,
}

#[derive(Subcommand)]
pub(super) enum WebhookCommands {
    /// List the repo's webhooks (the default)
    List,
    /// Add a webhook
    ///
    /// Without --event it hears every event. With --audience it hears only
    /// what that group can read; without, what every reader of the repo can.
    /// A secret signs each delivery (`X-Oak-Signature-256`).
    Add {
        /// Where to POST events.
        url: String,
        /// An event to hear (repeatable): branch.created, push, merge,
        /// branch.closed, branch.reopened, mark.moved, mark.checked.
        #[arg(long = "event", value_name = "EVENT", value_parser = commands::webhook::EVENTS)]
        events: Vec<String>,
        /// A file holding the signing secret (`-` for stdin).
        #[arg(long, value_name = "FILE")]
        secret_file: Option<String>,
        /// The group whose reads it hears.
        #[arg(long, value_name = "GROUP")]
        audience: Option<String>,
    },
    /// Change whose reads a webhook hears
    Set {
        /// Its id, from `oak webhook list`.
        id: i64,
        /// Hear what this group can read.
        #[arg(
            long,
            value_name = "GROUP",
            required_unless_present = "everyone",
            conflicts_with = "everyone"
        )]
        audience: Option<String>,
        /// Hear what every reader of the repo can.
        #[arg(long)]
        everyone: bool,
    },
    /// Remove a webhook
    #[command(alias = "remove")]
    Rm {
        /// Its id, from `oak webhook list`.
        id: i64,
    },
}

#[derive(Args)]
pub(super) struct RevertArgs {
    /// The commit: a full hash, or in a checkout a unique prefix, HEAD or HEAD~N.
    pub(super) commit: String,

    /// Undo it on a new branch NAME in this checkout, not on the server.
    #[arg(short, long, value_name = "NAME", conflicts_with_all = ["repo", "remote"])]
    pub(super) branch: Option<String>,

    /// The repository as OWNER/NAME, instead of this checkout's.
    #[arg(long, value_name = "OWNER/NAME")]
    pub(super) repo: Option<String>,

    /// Server URL (with --repo).
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct LsArgs {
    /// Repo-relative directory (default: the repo root).
    #[arg(default_value = "")]
    pub(super) path: String,
    /// Required: list the remote (there is no local `oak ls`).
    #[arg(long)]
    pub(super) remote: bool,
    /// Remote branch name or full commit hash.
    #[arg(long, default_value = "main")]
    pub(super) rev: String,
    /// Stop after this many entries (the JSON says `truncated`).
    #[arg(long, default_value_t = 1000)]
    pub(super) max_entries: usize,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct CatArgs {
    /// Repo-relative file path.
    pub(super) path: String,
    /// Required: read from the remote.
    #[arg(long)]
    pub(super) remote: bool,
    /// Remote branch name or full commit hash.
    #[arg(long, default_value = "main")]
    pub(super) rev: String,
    /// Maximum bytes to read; a larger file is reported, not printed.
    #[arg(long, default_value_t = 16 * 1024 * 1024, value_parser = clap::value_parser!(u64).range(1..=268435456))]
    pub(super) max_bytes: u64,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct ImportArgs {
    /// The git repository to import (a working tree or a bare repository).
    pub(super) path: PathBuf,

    /// The new repository on the server, as ORG/REPO. It's created if it
    /// doesn't exist, and must not already have history.
    #[arg(long, value_name = "ORG/REPO")]
    pub(super) repo: String,

    /// Server URL.
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Where to keep the import's scratch store and resume state
    /// (default: a directory under your cache directory). Removed when
    /// the import finishes.
    #[arg(long, value_name = "DIR")]
    pub(super) scratch: Option<PathBuf>,

    /// Close a window once it holds this many commits.
    #[arg(long, default_value_t = crate::commands::import::DEFAULT_WINDOW_COMMITS,
          value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=100_000))]
    pub(super) window_commits: usize,

    /// Close a window once it holds this many megabytes of new file content.
    #[arg(long, default_value_t = 1024,
          value_parser = clap::value_parser!(u64).range(1..=25_600))]
    pub(super) window_mb: u64,

    /// Convert the history and report what would be uploaded, with the
    /// time each phase took, without contacting the server.
    #[arg(long)]
    pub(super) dry_run: bool,

    /// With --dry-run, stop after this many commits (for measuring).
    #[arg(long, hide = true, requires = "dry_run")]
    pub(super) max_commits: Option<usize>,

    /// Emit one JSON receipt on stdout; progress goes to stderr.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct ExportArgs {
    /// Destination directory for the new git repo (created if missing).
    pub(super) dest: PathBuf,

    /// Oak branch to export (default: current branch).
    #[arg(short, long)]
    pub(super) branch: Option<String>,

    /// Name to use for the resulting git branch (default: same as the
    /// oak branch). Pass `main` if you want the export to land on
    /// git's conventional default.
    #[arg(long = "git-branch")]
    pub(super) git_branch: Option<String>,

    /// Write into a destination that isn't empty. In an existing git
    /// repository this overwrites the branch and leaves its files alone.
    #[arg(short, long)]
    pub(super) force: bool,

    /// Write this encrypted path as plaintext (encrypted paths are left
    /// out otherwise). Needs its key here. Repeatable
    #[arg(long, value_name = "PATH")]
    pub(super) decrypt: Vec<String>,
}

#[derive(Args)]
pub(super) struct UpgradeArgs {
    /// Skip confirmation prompt (also -y/--yes)
    #[arg(short, long, visible_short_alias = 'y', visible_alias = "yes")]
    pub(super) force: bool,
    /// Ignored: there is one release line now. Accepted so scripts that
    /// still pass it keep working.
    #[arg(long, hide = true, value_name = "CHANNEL")]
    pub(super) channel: Option<String>,
    /// Ignored, like `--channel`.
    #[arg(long, hide = true)]
    pub(super) canary: bool,
}

#[derive(Args)]
pub(super) struct LoginArgs {
    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,
}

#[derive(Args)]
pub(super) struct LogoutArgs {
    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,
}

#[derive(Args)]
pub(super) struct WhoamiArgs {
    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit machine-readable JSON (`remote`, `username`, `device`, and
    /// `grant` for a limited key).
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct RepoArgs {
    #[command(subcommand)]
    pub(super) action: RepoCommands,
}

#[derive(Args)]
pub(super) struct AuthArgs {
    #[command(subcommand)]
    pub(super) action: AuthCommands,
}

#[derive(Args)]
pub(super) struct OpenArgs {
    /// Print the URL instead of launching a browser
    #[arg(long, conflicts_with = "json")]
    pub(super) print: bool,

    /// Emit the URL and repository identity as JSON without launching a browser
    #[arg(long)]
    pub(super) json: bool,

    /// Open the Oak Pages site NAME (https://NAME.oak.page/) instead
    #[arg(long, value_name = "NAME", alias = "site")]
    pub(super) page: Option<String>,
}

#[derive(Args)]
pub(super) struct FeedbackArgs {
    /// Feedback text to send
    #[arg(
        short = 'm',
        long = "message",
        value_name = "TEXT",
        conflicts_with = "file"
    )]
    pub(super) message: Option<String>,

    /// Read the feedback text from a UTF-8 file, or '-' for stdin
    #[arg(long, value_name = "FILE")]
    pub(super) file: Option<String>,

    /// Contact email so the team can follow up (optional; defaults to
    /// OAK_EMAIL, then the cached address in ~/.config/oak/feedback.json)
    #[arg(long, value_name = "EMAIL")]
    pub(super) email: Option<String>,

    /// Name to attribute the feedback to (defaults to your Oak identity)
    #[arg(long, value_name = "NAME")]
    pub(super) name: Option<String>,

    /// Short title for the request
    #[arg(long, value_name = "TITLE")]
    pub(super) title: Option<String>,

    /// Server base URL (default: OAK_REMOTE, then the current repo's
    /// remote, then https://oak.space)
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Emit a machine-readable JSON result:
    /// {"status": "ok"}
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args)]
pub(super) struct CompletionsArgs {
    /// Shell to generate completions for.
    #[arg(value_name = "SHELL", required_unless_present = "install")]
    pub(super) shell: Option<clap_complete::Shell>,

    /// Write the script to your shell's completions directory instead of
    /// printing it.
    #[arg(long)]
    pub(super) install: bool,
}

#[derive(Args)]
pub(super) struct SkillArgs {
    #[command(subcommand)]
    pub(super) action: SkillCommands,
}

#[derive(Subcommand)]
pub(super) enum DoctorCommands {
    /// Verify one committed file's bytes
    ///
    /// Verify one committed file's logical bytes in a pinned local SQLite
    /// snapshot (or, with --remote, read it from one exact remote commit,
    /// hash-verified)
    File {
        /// HEAD or a full 64-character commit hash (resolved once); with
        /// --remote, a remote branch name (head pinned once) or a full hash
        #[arg(long)]
        at: String,
        /// Repository-relative file path; symlinks are not followed
        path: String,
        /// Maximum logical file bytes to verify; exhausted budgets are inconclusive
        #[arg(long, default_value_t = 16 * 1024 * 1024, value_parser = clap::value_parser!(u64).range(1..=268435456))]
        max_bytes: u64,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Read the file from the configured remote without a clone or
        /// checkout: bounded, permission-checked, verified against the
        /// pinned commit's manifest hash; prints exact bytes without --json.
        /// Local refs never change.
        #[arg(long)]
        remote: bool,
        /// Also write the verified logical bytes to this NEW file (owner-only
        /// permissions). Bytes are staged beside it and published with a
        /// no-clobber rename only after hash verification; an existing path
        /// is never overwritten and nothing is created on failure.
        #[arg(long, value_name = "FILE", conflicts_with = "remote")]
        output: Option<PathBuf>,
    },

    /// Inspect one blob's metadata, chunks, and paths
    ///
    /// Prove one blob's metadata, mapping, chunks, objects, and affected paths
    Blob {
        /// Blob content hash
        hash: String,

        /// Repository in ORG/REPO form
        #[arg(long, value_name = "ORG/REPO")]
        repo: String,

        /// Server URL
        #[arg(
            long = "server",
            short_alias = 'r',
            alias = "remote",
            value_name = "URL"
        )]
        remote: Option<String>,

        /// Inspect at most this many newest commits on the selected branch
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        depth: Option<u32>,

        /// Select a branch for a bounded --depth inspection
        #[arg(long, requires = "depth")]
        branch: Option<String>,

        /// Emit the structured content-integrity report
        #[arg(long)]
        json: bool,
    },

    /// Compact the local database and reclaim space
    ///
    /// Compact the local database: convert to the compact tree/blob storage
    /// format, drop the legacy tree_entries table, and VACUUM to reclaim space.
    Compact,
}

#[derive(Subcommand)]
pub(super) enum BranchCommands {
    /// List branches
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Read branch metadata from the configured remote (output is JSON)
        #[arg(long)]
        remote: bool,

        /// Filter by branch status: open, closed or all. With --remote the
        /// default is open
        #[arg(long)]
        status: Option<String>,

        /// With --remote: list at most this many branches, most recently
        /// active first (default 1000). The JSON names the next page's
        /// cursor when there are more
        #[arg(long, requires = "remote", conflicts_with = "all")]
        limit: Option<usize>,

        /// With --remote: continue from a `next_cursor` an earlier list gave
        #[arg(long, requires = "remote", conflicts_with = "all")]
        after: Option<String>,

        /// With --remote: list every branch, however many pages that takes
        #[arg(long, requires = "remote")]
        all: bool,

        /// Only branches marked ready (`oak ready`, `oak finish`). Reads the
        /// remote, like --remote
        #[arg(long)]
        ready: bool,
    },

    /// Show one branch
    Show {
        /// Branch name [default: the current branch]
        name: Option<String>,

        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Read branch metadata from the configured remote (output is JSON)
        #[arg(long)]
        remote: bool,
    },

    /// Summarize a branch's changes without checking it out
    Diff {
        /// Branch name
        name: String,

        /// Branch to compare against
        #[arg(long, default_value = "main")]
        against: String,

        /// Diff perspective: tree (target head vs branch), contribution (fork vs branch), or net-merge (target vs predicted merge)
        #[arg(long = "diff-mode", default_value = "tree")]
        diff_mode: String,

        /// Limit the number of changed file summaries in JSON output
        #[arg(long = "changed-files-limit")]
        changed_files_limit: Option<usize>,

        /// Start changed-file JSON output at this zero-based offset
        #[arg(long = "changed-files-offset", default_value_t = 0)]
        changed_files_offset: usize,

        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Include unified hunks per file in --json output
        #[arg(long, requires = "json")]
        hunks: bool,

        /// Byte budget across all --hunks patches
        #[arg(long)]
        max_bytes: Option<usize>,

        /// Number of context lines around hunks
        #[arg(short = 'U', long = "unified", value_name = "N")]
        unified: Option<usize>,

        /// Treat oversized text files as text in --hunks output.
        /// NUL-containing binary files still stay binary.
        #[arg(short = 'a', long = "text")]
        text: bool,

        /// Number hunk lines: structured `hunks` per file with --hunks
        #[arg(long)]
        line_numbers: bool,

        /// Limit the diff to these files or directories
        paths: Vec<PathBuf>,
    },

    /// Show a branch for review, as JSON, without checking it out
    Review {
        /// Branch name
        name: String,

        /// Include local merge conflict prediction
        #[arg(long)]
        merge_preview: bool,

        /// Limit the number of changed file summaries in JSON output
        #[arg(long = "changed-files-limit")]
        changed_files_limit: Option<usize>,

        /// Start changed-file JSON output at this zero-based offset
        #[arg(long = "changed-files-offset", default_value_t = 0)]
        changed_files_offset: usize,

        /// Accepted for scripts; output is always JSON
        #[arg(long)]
        json: bool,
    },

    /// Wait until a pushed branch is merged or needs updating
    ///
    /// Holds until the branch is merged or closed, or until main moves and
    /// the branch no longer merges cleanly (exit 5, with the conflicting
    /// files and the commands that fix it: `oak pull`, resolve, test,
    /// `oak push`, then wait again). A clean move of main needs nothing, so
    /// it keeps waiting. Refuses to wait on a stale head: if this checkout has
    /// commits the server doesn't, it says to push first.
    Wait {
        /// Branch to wait on (default: the current branch)
        name: Option<String>,

        /// Give up after this many seconds (prints event "timeout", exit 0)
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,

        /// Also return when main moves and the branch still merges
        #[arg(long)]
        on_main_move: bool,

        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Triage many branches without switching
    Triage {
        /// Read branch metadata from the configured remote
        #[arg(long)]
        remote: bool,

        /// Branch to compare against
        #[arg(long, default_value = "main")]
        against: String,

        /// Filter by branch status: open (the default), closed or all
        #[arg(long)]
        status: Option<String>,

        /// How deeply to analyze each branch: summary, manifest or full
        #[arg(long = "analysis-depth", default_value = "manifest")]
        analysis_depth: String,

        /// Return only these rows: closable, mergeable or ambiguous
        #[arg(long)]
        only: Option<String>,

        /// Maximum number of branches to analyze in depth
        #[arg(short = 'n', long)]
        limit: Option<usize>,

        /// Accepted for scripts; output is always JSON
        #[arg(long)]
        json: bool,
    },

    /// Rename a branch
    Rename {
        /// Existing branch name
        old_name: String,

        /// New branch name
        new_name: String,
    },

    /// Open a closed branch again
    Reopen {
        /// The branch
        name: String,

        /// Repository as OWNER/NAME (default: this checkout's repo)
        #[arg(long, value_name = "OWNER/NAME")]
        repo: Option<String>,

        /// Server URL (with --repo)
        #[arg(long = "server", alias = "remote", value_name = "URL")]
        remote: Option<String>,

        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum ConflictCommands {
    /// Summarize any in-progress conflict
    ///
    /// Summarize any in-progress merge or pull sync conflict.
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Show per-path facts for any in-progress conflict.
    Show {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Resolve a conflicted file by taking one side
    ///
    /// Where the file has conflict markers, that side of every block is kept.
    /// Otherwise (a binary, a symlink, a file one side deleted) the whole
    /// file becomes that side's, or is deleted if that side deleted it.
    Take {
        /// Repo-relative, cwd-relative, or absolute path to a conflicted file.
        path: PathBuf,

        /// Keep this branch's side.
        #[arg(long, conflicts_with = "theirs")]
        ours: bool,

        /// Keep the parent/remote side.
        #[arg(long)]
        theirs: bool,

        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Say that a conflicted file is resolved as it is on disk
    ///
    /// For a conflict without markers (a binary, a symlink, a file one side
    /// deleted) you resolved by hand: `oak pull --continue` then commits what
    /// is on disk. A file you deleted stays deleted.
    Resolved {
        /// Repo-relative, cwd-relative, or absolute paths of conflicted files.
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum RepoCommands {
    /// List repositories visible to you
    ///
    /// List the repositories visible to you on the remote. Without a login only
    /// public repositories are listed.
    List {
        /// Only list repositories owned by this org
        #[arg(long, value_name = "ORG")]
        org: Option<String>,

        /// Maximum rows to emit (the payload reports `truncated`)
        #[arg(short = 'n', long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..=5000))]
        limit: u32,

        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Server URL
        #[arg(
            long = "server",
            short_alias = 'r',
            alias = "remote",
            value_name = "URL"
        )]
        remote: Option<String>,
    },

    /// Show or change whether a repo is public
    ///
    /// With no argument, prints the current visibility. `public` or
    /// `private` changes it; only owners and admins of the repo's
    /// organization may. `public --up-to MARK` shows the public `main` only
    /// as of the commit MARK is at: move the mark to show them more.
    /// Defaults to this checkout's repo.
    Visibility {
        /// New visibility; omit to show the current one
        #[arg(value_enum)]
        visibility: Option<commands::repo_visibility::Visibility>,

        /// Show the public `main` only up to this mark
        #[arg(
            long,
            value_name = "MARK",
            requires = "visibility",
            conflicts_with = "all"
        )]
        up_to: Option<String>,

        /// Show the public all of `main` again
        #[arg(long, requires = "visibility")]
        all: bool,

        /// Repository as OWNER/NAME (default: this checkout's repo)
        #[arg(long, value_name = "OWNER/NAME")]
        repo: Option<String>,

        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Server URL
        #[arg(
            long = "server",
            short_alias = 'r',
            alias = "remote",
            value_name = "URL"
        )]
        remote: Option<String>,
    },

    /// Create a repository on the server
    ///
    /// OWNER is an org you can create repos in, or your username. Private
    /// unless --public. `oak push --repo OWNER/NAME` from a checkout also
    /// creates one.
    ///
    /// With --folder it isn't empty: it shows that folder of another of the
    /// org's repos, live. A clone holds only the folder, and a merge is a
    /// commit in the repo the folder is in. Takes an owner or admin of the
    /// org.
    Create {
        /// The new repository, as OWNER/NAME.
        #[arg(value_name = "OWNER/NAME")]
        name: String,
        /// Make it public.
        #[arg(long)]
        public: bool,
        /// A line saying what it is.
        #[arg(long)]
        description: Option<String>,
        /// Show this folder of another repo of the same org.
        #[arg(long, value_name = "REPO:PATH")]
        folder: Option<String>,
        #[command(flatten)]
        server: RepoServerArgs,
    },

    /// Delete a repository
    ///
    /// Its org's Settings page can bring it back for 30 days. Takes an
    /// owner of the repo.
    Delete {
        /// The repository, as OWNER/NAME.
        #[arg(value_name = "OWNER/NAME")]
        name: String,
        /// Don't ask.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        server: RepoServerArgs,
    },

    /// Make a repository read-only
    Archive {
        #[command(flatten)]
        target: RepoTargetArgs,
    },

    /// Make an archived repository writable again
    Unarchive {
        #[command(flatten)]
        target: RepoTargetArgs,
    },

    /// Give a repository to another org, or to yourself
    ///
    /// The repo keeps its name; only the owner changes. Takes an owner of
    /// the repo, and an owner or admin of the org it goes to.
    Transfer {
        /// The org, or your username.
        #[arg(value_name = "NEW_OWNER")]
        to: String,
        #[command(flatten)]
        target: RepoTargetArgs,
    },

    /// Show who can reach a repository, or grant one person access
    ///
    /// Lists the groups and people with Read or Write. Prefer groups (`oak
    /// group grant`); a grant to one person is for an outside collaborator.
    Access {
        #[command(subcommand)]
        action: Option<RepoAccessCommands>,
        #[command(flatten)]
        target: RepoTargetArgs,
    },
}

/// `--repo` and `--server` for `oak repo` subcommands that act on one repo.
#[derive(clap::Args)]
pub(super) struct RepoTargetArgs {
    /// Repository as OWNER/NAME (default: this checkout's repo)
    #[arg(long, value_name = "OWNER/NAME", global = true)]
    pub(super) repo: Option<String>,

    /// Emit machine-readable JSON
    #[arg(long, global = true)]
    pub(super) json: bool,

    /// Server URL (with --repo)
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        global = true,
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,
}

/// `--server` and `--json` for `oak repo` subcommands that name the repo.
#[derive(clap::Args)]
pub(super) struct RepoServerArgs {
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,

    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,
}

#[derive(Subcommand)]
pub(super) enum RepoAccessCommands {
    /// List the grants (the default)
    List,
    /// Give one person Read or Write (org owners and admins)
    Grant {
        /// Username.
        user: String,
        /// read or write.
        #[arg(value_parser = ["read", "write", "reader", "writer"])]
        role: String,
    },
    /// Take away one person's own grant
    Revoke {
        /// Username.
        user: String,
    },
}

#[derive(Subcommand)]
pub(super) enum AuthKeyCommands {
    /// List your API keys
    List,
    /// Make an API key and print it once
    ///
    /// The key goes to stdout alone, so it can be piped into a secret store.
    Create {
        /// A name to tell it apart.
        name: String,
        /// The key can read but not push or change anything.
        #[arg(long)]
        read_only: bool,
        /// Confine it to one repository (OWNER/NAME).
        #[arg(long = "only-repo", value_name = "OWNER/NAME")]
        repo: Option<String>,
        /// Work only in this org's repos, as the groups named by --group.
        #[arg(long)]
        org: Option<String>,
        /// A group of --org that the key reaches as (repeatable). None: a
        /// reader on no group.
        #[arg(long = "group", value_name = "GROUP", requires = "org")]
        groups: Vec<String>,
        /// Stop working after this many days (1 to 366).
        #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(u32).range(1..=366))]
        expires: Option<u32>,
    },
    /// Revoke an API key
    #[command(alias = "remove", alias = "revoke")]
    Rm {
        /// Its id, from `oak auth key list`.
        id: i64,
    },
}

#[derive(Subcommand)]
pub(super) enum AuthCommands {
    /// Show which credential is in use and who you are
    ///
    /// Report the credential source (never the secret), the remote, and
    /// the server-resolved identity.
    /// Exits 0 whenever a report was produced, even when unauthenticated.
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Server URL (default: OAK_REMOTE, then this checkout's
        /// remote, then https://oak.space)
        #[arg(
            long = "server",
            short_alias = 'r',
            alias = "remote",
            value_name = "URL"
        )]
        remote: Option<String>,
    },

    /// List, create or revoke your API keys
    ///
    /// A key signs in as you, for scripts and agents. Give an agent a key
    /// with a grant (`--org` and `--group`): it then reaches only what those
    /// groups reach in that org, never your own access.
    Key {
        #[command(subcommand)]
        action: AuthKeyCommands,

        /// Emit machine-readable JSON
        #[arg(long, global = true)]
        json: bool,

        /// Server URL (default: OAK_REMOTE, then https://oak.space)
        #[arg(
            long = "server",
            short_alias = 'r',
            alias = "remote",
            global = true,
            value_name = "URL"
        )]
        remote: Option<String>,
    },
}

#[derive(clap::Args)]
pub(super) struct DiffArgs {
    /// Revisions and/or path filters. Up to two leading arguments that
    /// name a branch or commit (unique hash prefix, ≥ 4 hex chars)
    /// select the diff endpoints: `oak diff <branch>` shows the
    /// branch's contribution checkout-free, `oak diff <commit>` compares
    /// it to the working tree, `oak diff <rev> <rev>` diffs two
    /// revisions, and so does `oak diff <rev>..<rev>`. `oak diff
    /// <rev>...<branch>` is what the branch did since it left <rev>.
    /// `<rev>~N` is N commits before. `oak diff main` is `oak diff --branch`. A branch that
    /// is only on the server is fetched. Remaining arguments (or everything after `--`) limit
    /// the diff to those files or directories
    pub(super) paths: Vec<PathBuf>,

    /// Base to compare a branch endpoint against (defaults to the
    /// branch's parent)
    #[arg(long)]
    pub(super) against: Option<String>,

    /// Diff perspective for branch endpoints: contribution (fork point
    /// vs branch, what the branch did; default for `oak diff
    /// <branch>`), tree (base head vs branch head; default for two
    /// revisions), or net-merge (base vs predicted merge result)
    #[arg(long)]
    pub(super) mode: Option<String>,

    /// Emit machine-readable JSON summary
    #[arg(long)]
    pub(super) json: bool,

    /// Return at most N changed-file summaries in --json output
    #[arg(long, requires = "json")]
    pub(super) changed_files_limit: Option<usize>,

    /// Start --json changed-file summaries at this offset
    #[arg(long, requires = "json", default_value_t = 0)]
    pub(super) changed_files_offset: usize,

    /// Include unified hunks per file in --json output (summary
    /// first, then hunks; scope with path filters to fetch one file's
    /// patch)
    #[arg(long, requires = "json")]
    pub(super) hunks: bool,

    /// Byte budget across all --hunks patches; files past the budget
    /// carry "patch_omitted": true and can be fetched individually
    #[arg(long, requires = "hunks")]
    pub(super) max_bytes: Option<usize>,

    /// Print the diff to stdout instead of opening the interactive
    /// browser. Combines with --name-only / --stat, which are already
    /// non-interactive and take precedence over full hunks
    #[arg(long)]
    pub(super) print: bool,

    /// Show per-file +added/-removed line counts instead of full hunks
    #[arg(long, conflicts_with = "name_only")]
    pub(super) stat: bool,

    /// Show only changed file paths
    #[arg(long, conflicts_with = "json")]
    pub(super) name_only: bool,

    /// Diff the whole branch (its commits plus uncommitted changes)
    /// against its fork point on the parent branch, instead of only
    /// uncommitted changes vs HEAD
    #[arg(long)]
    pub(super) branch: bool,

    /// Exit with code 1 when differences exist and 0 when there are
    /// none (like `git diff --exit-code`), for scripting without
    /// parsing output
    #[arg(long)]
    pub(super) exit_code: bool,

    /// Number of context lines around hunks in printed/browsed diffs
    #[arg(short = 'U', long = "unified", value_name = "N")]
    pub(super) unified: Option<usize>,

    /// Mark intra-line changes in printed hunks with [-old-] / {+new+}
    #[arg(long, requires = "print")]
    pub(super) word_diff: bool,

    /// Treat oversized text files as text instead of showing the
    /// large-file notice. NUL-containing binary files still stay binary.
    #[arg(short = 'a', long = "text")]
    pub(super) text: bool,

    /// Check added lines for whitespace errors (trailing whitespace,
    /// space before tab in indent, new blank lines at EOF) and
    /// unresolved conflict markers instead of showing the diff. Prints
    /// `path:line: problem`, or with --json one document listing
    /// {path, line, kind}. Exits 1 when problems are found, 0 when clean
    #[arg(
        long,
        conflicts_with_all = ["name_only", "stat", "hunks", "word_diff", "exit_code"]
    )]
    pub(super) check: bool,

    /// Number hunk lines. With --json --hunks, each file with a
    /// patch also gets structured `hunks`:
    /// [{old_start, old_len, new_start, new_len, lines: [{kind,
    /// old_line, new_line, text}]}], bounded by the same --max-bytes
    /// budget. With --print, hunk lines are prefixed with their old/new
    /// line numbers (the output is then for reading, not `apply`)
    #[arg(long, conflicts_with_all = ["check", "stat", "name_only"])]
    pub(super) line_numbers: bool,

    /// Diff two exact commits read from the configured remote without
    /// checking them out: `oak diff --remote OLD NEW` with full
    /// commit hashes. Fetches only those two commits' manifests and, with
    /// --hunks/--print, the returned files' content (bounded,
    /// hash-verified) into the object cache. Local refs never change.
    /// Requires --json or --print
    #[arg(
        long,
        conflicts_with_all = ["branch", "against", "mode", "check", "stat", "name_only", "word_diff"]
    )]
    pub(super) remote: bool,
}

#[derive(clap::Args)]
pub(super) struct CloneArgs {
    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Repository spec in `org/repo` form (e.g. `oak/oak`), its URL, or a
    /// git URL. A bare `repo` is allowed when logged in and uses your
    /// personal organization (your username as org). Omit to search and pick.
    #[arg(value_name = "ORG/REPO")]
    pub(super) name: Option<String>,

    /// Destination directory. Defaults to the repo name in the current
    /// directory (`oak clone oak/foo` clones into `./foo`).
    pub(super) dest: Option<PathBuf>,

    /// After cloning, switch to this remote branch.
    #[arg(long, value_name = "NAME")]
    pub(super) branch: Option<String>,

    /// Require the selected branch to be open at this exact full Oak
    /// commit hash. The server verifies the pin before any clone files
    /// are created and revalidates it when serving the snapshot. Requires
    /// --branch NAME, or --detached to pin the default branch (main).
    #[arg(long, value_name = "FULL")]
    pub(super) expected_head: Option<String>,

    /// Clone only the newest commit on the selected branch (the default
    /// branch when --branch is omitted), like `git clone --depth=1`.
    /// This narrows local history plus preflight/recovery scope; the
    /// selected commit's working tree remains complete. By default `oak
    /// clone` downloads the full reachable history.
    #[arg(long)]
    pub(super) shallow: bool,

    /// Proceed when the server's bounded metadata preflight is inconclusive
    /// because it exhausted only its history/tree/path or wall-time
    /// budget. Completeness is then not proved; the download stays pinned
    /// to the proof's snapshot and pull still hash-verifies objects.
    /// Corruption findings are never overridden. Without this flag such a
    /// clone exits 8 and recommends the exact `--shallow` retry.
    #[arg(long)]
    pub(super) allow_unverified_integrity: bool,

    /// Permit a scoped clone when an accessible legacy server lacks the
    /// bounded proof capability. Pull may honor the requested scope and
    /// still verifies hashes; this waives only proof before download.
    #[arg(long)]
    pub(super) allow_legacy_scope: bool,

    /// Path checkout: check out only the files under these directories (or
    /// files). Repeatable (`--path src --path docs/api`) or comma-separated.
    /// Status and commit then cost only what is checked out, and commits
    /// carry the rest forward untouched. Change it later with `oak sparse`.
    /// `--path /` checks out everything.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(super) paths: Vec<String>,

    /// Deprecated no-op: full history is now the default. Accepted so
    /// existing `oak clone --full` invocations keep working.
    #[arg(long, hide = true, conflicts_with = "shallow")]
    pub(super) full: bool,

    /// Emit one bounded machine-readable acquisition receipt on success
    #[arg(long)]
    pub(super) json: bool,

    /// Read-only acquisition: land on a detached HEAD at the default
    /// branch's head instead of creating a personal branch. `oak commit`
    /// refuses until you run `oak switch -c`. With --expected-head FULL the
    /// default branch must be open at that exact head, and the clone lands
    /// there.
    #[arg(long, conflicts_with = "branch")]
    pub(super) detached: bool,

    /// Seed content from an existing local checkout of the same repository
    /// (same owner/name and remote origin) instead of downloading it. Only
    /// content chunks are reused, each re-hashed against the server's
    /// descriptors; commits, trees, refs and the head still come from the
    /// server, and no credentials, locks, refs or dirty files are copied.
    /// The receipt's `seed` block reports reuse counts.
    #[arg(long = "from", value_name = "LOCAL_CHECKOUT")]
    pub(super) from: Option<PathBuf>,
}

#[derive(clap::Args)]
pub(super) struct LogArgs {
    /// Maximum number of commits to show
    #[arg(short = 'n', long)]
    pub(super) limit: Option<usize>,

    /// Show verbose output including changed files
    #[arg(short, long, conflicts_with = "oneline")]
    pub(super) verbose: bool,

    /// Show one compact commit per line
    #[arg(long, conflicts_with = "json")]
    pub(super) oneline: bool,

    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,

    /// Only show commits touching these paths (files or directories)
    #[arg(value_name = "PATH")]
    pub(super) paths: Vec<String>,

    /// Only show commits whose changes add or remove occurrences of TERM
    /// (like `git log -S`). -S counts literal occurrences; use -G to match
    /// a regex against changed lines instead
    #[arg(short = 'S', long = "search", value_name = "TERM")]
    pub(super) search: Option<String>,

    /// Only show commits whose diff has an added or removed line matching
    /// PATTERN (like `git log -G`). -G matches a regex against changed
    /// lines; -S counts literal occurrences
    #[arg(
        short = 'G',
        long = "search-regex",
        value_name = "PATTERN",
        conflicts_with = "search"
    )]
    pub(super) search_regex: Option<String>,

    /// Read the history of a remote branch without fetching it: a
    /// bounded, read-only first-parent walk from a head pinned by one
    /// branch listing. Each row is hash-verified and carries
    /// merge_source_branch (the merge parent's branch); truncation is explicit, with
    /// a --from continuation. Output is JSON unless --oneline; -n defaults to 20 (max 200)
    #[arg(
        long,
        conflicts_with_all = ["verbose", "paths", "search", "search_regex"]
    )]
    pub(super) remote: bool,

    /// With --remote: the branch to walk (default main)
    #[arg(long, requires = "remote")]
    pub(super) branch: Option<String>,

    /// With --remote: start from this exact full commit hash instead of
    /// the listed branch head (continuation from next_command)
    #[arg(long, requires = "remote")]
    pub(super) from: Option<String>,
}

#[derive(clap::Args)]
pub(super) struct ShowArgs {
    /// A commit (hash or unique prefix), a branch for its newest commit, or
    /// either with ~N for N commits before. COMMIT:PATH prints a file
    /// [default: HEAD]
    #[arg(value_name = "COMMIT")]
    pub(super) revision: Option<String>,

    /// Only show changes to these files or directories
    #[arg(value_name = "PATH")]
    pub(super) paths: Vec<PathBuf>,

    /// Show per-file +added/-removed line counts instead of full hunks. This
    /// is the default when the output isn't a terminal
    #[arg(long, conflicts_with_all = ["name_only", "print", "json"])]
    pub(super) stat: bool,

    /// Show only changed file paths
    #[arg(long, conflicts_with_all = ["print", "json"])]
    pub(super) name_only: bool,

    /// Print the full hunks when the output isn't a terminal
    #[arg(long, conflicts_with = "json")]
    pub(super) print: bool,

    /// Emit machine-readable JSON: the `oak diff --json` document, plus
    /// `commit`
    #[arg(long)]
    pub(super) json: bool,

    /// Include unified hunks per file in --json output
    #[arg(long, requires = "json")]
    pub(super) hunks: bool,

    /// Byte budget across all --hunks patches
    #[arg(long, requires = "hunks")]
    pub(super) max_bytes: Option<usize>,

    /// Return at most N changed-file summaries in --json output
    #[arg(long, requires = "json")]
    pub(super) changed_files_limit: Option<usize>,

    /// Start --json changed-file summaries at this offset
    #[arg(long, requires = "json", default_value_t = 0)]
    pub(super) changed_files_offset: usize,

    /// Number of context lines around hunks
    #[arg(short = 'U', long = "unified", value_name = "N")]
    pub(super) unified: Option<usize>,

    /// Treat oversized text files as text instead of showing the
    /// large-file notice
    #[arg(short = 'a', long = "text")]
    pub(super) text: bool,
}

#[derive(clap::Args)]
pub(super) struct BlameArgs {
    /// The file to annotate
    #[arg(value_name = "FILE")]
    pub(super) path: String,

    /// Annotate the file as of this commit (hash or unique prefix) or branch
    #[arg(long, value_name = "HASH")]
    pub(super) rev: Option<String>,

    /// Only these lines, counting from 1: START,END or START,+COUNT. Either
    /// end may be left out
    #[arg(short = 'L', long = "lines", value_name = "START,END")]
    pub(super) lines: Option<oak_cli::commands::blame::LineRange>,

    /// Emit machine-readable JSON: at most 2000 lines, with the command for
    /// the rest in recommended_next_commands
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(clap::Args)]
pub(super) struct WhyArgs {
    /// The file and line: src/auth.rs:40, or src/auth.rs:40-45 (at most 100)
    #[arg(value_name = "FILE:LINE")]
    pub(super) target: oak_cli::commands::why::Target,

    /// Show at most this many tasks, newest first
    #[arg(short = 'n', long, default_value_t = 10)]
    pub(super) limit: usize,

    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(clap::Args)]
pub(super) struct StartArgs {
    /// One-line task summary; becomes the branch name (slugified) and
    /// description.
    pub(super) summary: String,

    /// Branch name to use instead of the slugified summary.
    #[arg(long)]
    pub(super) name: Option<String>,

    /// Keep the summary as the encrypted note of this encrypted path, and
    /// give the branch a generated name.
    #[arg(long, value_name = "PATH")]
    pub(super) private: Option<String>,

    /// Check out this encrypted path in the worktree. Without it, encrypted
    /// paths are left out. Repeatable.
    #[arg(long, value_name = "PATH", conflicts_with = "no_push")]
    pub(super) unlock: Vec<String>,

    /// Give the task a key and a checkout that reach only this folder. The
    /// key pushes only the new branch, and ends when it is merged or closed.
    /// Repeatable.
    #[arg(
        long,
        value_name = "FOLDER",
        conflicts_with_all = ["no_push", "private", "unlock"]
    )]
    pub(super) only: Vec<String>,

    /// Do not push the new branch.
    #[arg(long)]
    pub(super) no_push: bool,

    /// Folder for the new worktree (default: beside this checkout, named
    /// after the branch).
    #[arg(long, value_name = "DIR")]
    pub(super) dir: Option<std::path::PathBuf>,

    /// Don't copy build caches (`target/`, `node_modules/`) into the
    /// worktree.
    #[arg(long)]
    pub(super) no_build_cache: bool,

    /// Accepted for older scripts: a task always starts in a new worktree,
    /// from clean latest main. `--worktree DIR` is `--dir DIR`.
    #[arg(
        long,
        hide = true,
        value_name = "DIR",
        num_args = 0..=1,
        conflicts_with = "dir"
    )]
    pub(super) worktree: Option<Option<std::path::PathBuf>>,

    /// Accepted for older scripts: a task always starts from clean main.
    #[arg(long, hide = true)]
    pub(super) clean: bool,

    /// Accepted for older scripts and skill copies: a task always starts
    /// from main's head, so the workflows named here are ignored.
    #[arg(
        long,
        hide = true,
        value_name = "WORKFLOWS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub(super) good: Option<String>,

    /// Accepted for older scripts: a task always starts from main's head.
    #[arg(long, hide = true)]
    pub(super) tip: bool,

    /// Emit a machine-readable receipt.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Subcommand)]
pub(super) enum WorktreeCommands {
    /// Make a worktree at DIR on a new branch off latest main
    ///
    /// The branch is named after DIR's folder unless --branch names one. An
    /// existing branch is checked out instead of created.
    Add {
        /// Folder for the new checkout. It must not exist, or be empty.
        dir: std::path::PathBuf,

        /// Branch to check out or create.
        #[arg(long)]
        branch: Option<String>,

        /// Don't copy build caches (`target/`, `node_modules/`) into it.
        #[arg(long)]
        no_build_cache: bool,

        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// List this repository's checkouts and their branches
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Delete a worktree made by `oak worktree add`
    ///
    /// Refuses when it has uncommitted changes or commits the server
    /// doesn't have.
    Remove {
        /// The worktree's folder.
        dir: std::path::PathBuf,

        /// Delete it even if work would be lost.
        #[arg(long)]
        force: bool,

        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Forget worktrees whose folder is gone
    Prune {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum SkillCommands {
    /// Install the agent skill in this repo or globally
    ///
    /// Install the `oak-vcs` agent skill into the current repo's
    /// `.claude/skills/` (commit it so every collaborator's agent picks
    /// it up), or with `--global` into `~/.claude/skills/` for
    /// every project on this machine. Re-running refreshes stale files after an
    /// `oak upgrade`; up-to-date files are left untouched.
    Install {
        /// Install user-wide (~/.claude/skills) instead of into the current repo.
        #[arg(long)]
        global: bool,
        /// Print one receipt: path, files written, and the next command.
        #[arg(long)]
        json: bool,
    },
    /// Show whether installed copies match this CLI
    ///
    /// Reports the copy in this repo's `.claude/skills/` (when run inside a
    /// repo) and the user-wide one in `~/.claude/skills/`, each as `current`,
    /// `stale` or `missing`. A copy goes stale when the CLI is upgraded; the
    /// output names the install command that refreshes it.
    Status {
        /// Print one JSON document with every copy and its state.
        #[arg(long)]
        json: bool,
    },
    /// Print a bundled skill file to stdout
    ///
    /// Prints SKILL.md by default, or a reference file such as
    /// `references/commands.md` (or just `commands.md`). Useful for agents
    /// that don't load skills from disk: they read the copy that matches this
    /// binary without installing anything.
    Show {
        /// The file to print (default: SKILL.md).
        file: Option<String>,
    },
}

/// Flags shared by every `oak page` subcommand.
#[derive(clap::Args, Clone, Default)]
pub(super) struct SiteTargetArgs {
    /// Repository as OWNER/NAME (default: this checkout's repo)
    #[arg(long, value_name = "OWNER/NAME")]
    pub(super) repo: Option<String>,

    /// Server URL
    #[arg(
        long = "server",
        short_alias = 'r',
        alias = "remote",
        value_name = "URL"
    )]
    pub(super) remote: Option<String>,

    /// Print the server's JSON response
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Subcommand)]
pub(super) enum SiteCommands {
    /// List this repo's sites (or an organization's, with --org)
    List {
        /// List every site of this organization instead of this repo's
        #[arg(long, value_name = "ORG")]
        org: Option<String>,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Create a site from a folder of main
    ///
    /// Create a site serving a folder of this repo's main branch at
    /// https://NAME.oak.page/
    Create {
        /// Globally unique site name (lowercase letters, digits, '-')
        name: String,

        /// Repo-relative folder to serve (default: /)
        #[arg(long, value_name = "PATH")]
        dir: Option<String>,

        /// Serve /index.html for paths that match no file (single-page apps)
        #[arg(long)]
        spa: bool,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Show a site's settings and live deployment
    Show {
        /// The site
        name: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Rename a site (its URL changes to https://NEW.oak.page/)
    Rename {
        /// The site
        name: String,

        /// The new site name
        new_name: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Change a site's folder, SPA fallback, or password
    Set {
        /// The site
        name: String,

        /// Repo-relative folder to serve
        #[arg(long, value_name = "PATH")]
        dir: Option<String>,

        /// Turn the single-page-app fallback on
        #[arg(long, conflicts_with = "no_spa")]
        spa: bool,

        /// Turn the single-page-app fallback off
        #[arg(long)]
        no_spa: bool,

        /// Require HTTP basic auth with this username (needs --password-file)
        #[arg(
            long,
            value_name = "USER",
            requires = "password_file",
            conflicts_with = "no_password"
        )]
        password_user: Option<String>,

        /// File holding the basic-auth password ('-' for stdin; needs --password-user)
        #[arg(
            long,
            value_name = "FILE",
            requires = "password_user",
            conflicts_with = "no_password"
        )]
        password_file: Option<PathBuf>,

        /// Remove password protection
        #[arg(long)]
        no_password: bool,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Delete a site; its organization keeps the name for 30 days
    #[command(alias = "delete")]
    Rm {
        /// The site
        name: String,

        /// Confirm the deletion
        #[arg(long, short = 'y')]
        yes: bool,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// List a site's deployments (newest first)
    Deploys {
        /// The site
        name: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Deploy the current main again (exit 1 if the deploy fails)
    Redeploy {
        /// The site
        name: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Make an earlier deployment live again
    ///
    /// Make an earlier deployment live again (default: the previous one)
    Rollback {
        /// The site
        name: String,

        /// Deployment ID to roll back to
        #[arg(long, value_name = "ID")]
        to: Option<i64>,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Check whether a site name is available (exit 1 if it is not)
    Check {
        /// The name to check
        name: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Serve a site on your own domains
    #[command(subcommand)]
    Domain(SiteDomainCommands),
}

#[derive(Subcommand)]
pub(super) enum SiteDomainCommands {
    /// List a site's domains and their DNS records
    List {
        /// The site
        site: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Add a domain to a site and print the DNS records to create
    Add {
        /// The site
        site: String,

        /// A domain you own, like www.example.com
        domain: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Verify a domain's TXT record and start serving
    ///
    /// Check a domain's TXT record and start serving the site there (exit 1 if
    /// the record isn't found yet)
    Verify {
        /// The site
        site: String,

        /// The domain to verify
        domain: String,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Make a verified domain the site's main address
    ///
    /// Its other addresses redirect there
    Primary {
        /// The site
        site: String,

        /// The domain
        domain: String,

        /// Stop redirecting to this domain
        #[arg(long)]
        off: bool,

        #[command(flatten)]
        target: SiteTargetArgs,
    },

    /// Remove a domain from a site
    #[command(alias = "remove")]
    Rm {
        /// The site
        site: String,

        /// The domain to remove
        domain: String,

        /// Confirm the removal
        #[arg(long, short = 'y')]
        yes: bool,

        #[command(flatten)]
        target: SiteTargetArgs,
    },
}

impl SiteCommands {
    #[cfg(test)]
    pub(super) fn target(&self) -> &SiteTargetArgs {
        match self {
            SiteCommands::List { target, .. }
            | SiteCommands::Create { target, .. }
            | SiteCommands::Show { target, .. }
            | SiteCommands::Rename { target, .. }
            | SiteCommands::Set { target, .. }
            | SiteCommands::Rm { target, .. }
            | SiteCommands::Deploys { target, .. }
            | SiteCommands::Redeploy { target, .. }
            | SiteCommands::Rollback { target, .. }
            | SiteCommands::Check { target, .. } => target,
            SiteCommands::Domain(d) => match d {
                SiteDomainCommands::List { target, .. }
                | SiteDomainCommands::Add { target, .. }
                | SiteDomainCommands::Verify { target, .. }
                | SiteDomainCommands::Primary { target, .. }
                | SiteDomainCommands::Rm { target, .. } => target,
            },
        }
    }

    /// Split into the shared target flags and the action `commands::site`
    /// runs. Reads `--password-file` here, so a bad file is a usage error.
    pub(super) fn into_action(
        self,
    ) -> oak_core::Result<(SiteTargetArgs, commands::site::SiteAction, bool)> {
        use commands::site::{PasswordChange, SiteAction};
        let mut confirmed = true;
        let (target, action) = match self {
            SiteCommands::List { org, target } => (target, SiteAction::List { org }),
            SiteCommands::Create {
                name,
                dir,
                spa,
                target,
            } => (target, SiteAction::Create { name, dir, spa }),
            SiteCommands::Show { name, target } => (target, SiteAction::Show { name }),
            SiteCommands::Rename {
                name,
                new_name,
                target,
            } => (target, SiteAction::Rename { name, new_name }),
            SiteCommands::Set {
                name,
                dir,
                spa,
                no_spa,
                password_user,
                password_file,
                no_password,
                target,
            } => {
                let spa = match (spa, no_spa) {
                    (true, _) => Some(true),
                    (_, true) => Some(false),
                    _ => None,
                };
                let password = match (password_user, password_file) {
                    (Some(username), Some(file)) => Some(PasswordChange::Set {
                        username,
                        password: commands::site::read_password_file(&file)?,
                    }),
                    _ if no_password => Some(PasswordChange::Remove),
                    _ => None,
                };
                (
                    target,
                    SiteAction::Set {
                        name,
                        dir,
                        spa,
                        password,
                    },
                )
            }
            SiteCommands::Rm { name, yes, target } => {
                confirmed = yes;
                (target, SiteAction::Rm { name })
            }
            SiteCommands::Deploys { name, target } => (target, SiteAction::Deploys { name }),
            SiteCommands::Redeploy { name, target } => (target, SiteAction::Redeploy { name }),
            SiteCommands::Rollback { name, to, target } => {
                (target, SiteAction::Rollback { name, to })
            }
            SiteCommands::Check { name, target } => (target, SiteAction::Check { name }),
            SiteCommands::Domain(d) => match d {
                SiteDomainCommands::List { site, target } => {
                    (target, SiteAction::DomainList { name: site })
                }
                SiteDomainCommands::Add {
                    site,
                    domain,
                    target,
                } => (target, SiteAction::DomainAdd { name: site, domain }),
                SiteDomainCommands::Verify {
                    site,
                    domain,
                    target,
                } => (target, SiteAction::DomainVerify { name: site, domain }),
                SiteDomainCommands::Primary {
                    site,
                    domain,
                    off,
                    target,
                } => (
                    target,
                    SiteAction::DomainPrimary {
                        name: site,
                        domain,
                        primary: !off,
                    },
                ),
                SiteDomainCommands::Rm {
                    site,
                    domain,
                    yes,
                    target,
                } => {
                    confirmed = yes;
                    (target, SiteAction::DomainRm { name: site, domain })
                }
            },
        };
        Ok((target, action, confirmed))
    }
}

#[derive(Subcommand)]
pub(super) enum MarkCommands {
    /// List the repo's marks and how far behind main each is
    List {
        /// Only marks whose paths hold something different at main's head
        /// than at the mark's commit.
        #[arg(long)]
        changed: bool,
    },
    /// Show a mark: its commit, owners, paths, last move
    Show {
        /// The mark's name.
        mark: String,
    },
    /// Create a mark at a commit on main (repo admins)
    ///
    /// Create a mark. It starts at `--commit` (main's head by default).
    /// Without `--owner-group` anyone who can write the repo moves it.
    Create {
        /// The name: lowercase letters, digits, `.`, `_` and `-`, such as
        /// `server-prod` or `cli` (name the thing it deploys).
        name: String,
        /// Where it starts: `main`, a full hash or a unique prefix.
        #[arg(long)]
        commit: Option<String>,
        /// The group whose members move it (org agents on it count).
        #[arg(long, value_name = "GROUP")]
        owner_group: Option<String>,
        /// A line saying what the mark means.
        #[arg(long)]
        description: Option<String>,
        /// An org agent that follows it: gets its moves and changes and
        /// writes its logs, but can't move it (repeatable).
        #[arg(long = "follower", value_name = "AGENT")]
        followers: Vec<String>,
        /// A folder (or file) of main the mark is about; its followers hear
        /// when main's head changes it (repeatable or comma-separated).
        /// Without any, they hear of its moves only.
        #[arg(long = "path", value_delimiter = ',', value_name = "PATH")]
        paths: Vec<String>,
    },
    /// Set the folders a mark is about (repo admins)
    ///
    /// Replace the paths a mark covers. Its followers hear when main's head
    /// changes what is under them. After `--clear` they hear of its moves only.
    Paths {
        /// The mark's name.
        mark: String,
        /// The folders (or files); repeatable or comma-separated.
        #[arg(
            value_delimiter = ',',
            value_name = "PATH",
            required_unless_present = "clear"
        )]
        paths: Vec<String>,
        /// Remove its folders.
        #[arg(long, conflicts_with = "paths")]
        clear: bool,
    },
    /// Change a mark's description, owner or followers
    ///
    /// Takes an org owner or admin.
    Set {
        /// The mark's name.
        mark: String,
        /// A line saying what the mark means.
        #[arg(long)]
        description: Option<String>,
        /// The group whose members move it.
        #[arg(long, value_name = "GROUP", conflicts_with = "writers")]
        owner_group: Option<String>,
        /// Let everyone who can write the repo move it.
        #[arg(long)]
        writers: bool,
        /// The org agents that follow it; replaces the list (repeatable or
        /// comma-separated).
        #[arg(
            long = "follower",
            value_name = "AGENT",
            conflicts_with = "no_followers"
        )]
        followers: Option<Vec<String>>,
        /// Remove every follower.
        #[arg(long)]
        no_followers: bool,
    },
    /// Stop a mark's followers hearing about changes
    ///
    /// Pause a mark with paths: its followers stop getting change events,
    /// so nothing new deploys until it's resumed. Moving or rolling it back
    /// by hand still works. A rollback pauses it too.
    Pause {
        /// The mark's name.
        mark: String,
        /// Why, shown on the mark.
        #[arg(long)]
        note: Option<String>,
    },
    /// Let a paused mark's followers hear about changes again
    Resume {
        /// The mark's name.
        mark: String,
    },
    /// Move a mark forward to a commit on main
    ///
    /// Move a mark to COMMIT, which must be its current commit or after it
    /// on main.
    Move {
        /// The mark's name.
        mark: String,
        /// `main`, a full hash or a unique prefix.
        commit: String,
        /// Why, shown in its log.
        #[arg(long)]
        note: Option<String>,
    },
    /// Move a mark back to an earlier commit
    ///
    /// Move a mark back to COMMIT, before its current one. Takes one of
    /// its owners, or a repo admin.
    Rollback {
        /// The mark's name.
        mark: String,
        /// A full hash or a unique prefix.
        commit: String,
        /// Why, shown in its log.
        #[arg(long)]
        note: Option<String>,
    },
    /// Follow a mark's check or deploy as it runs
    ///
    /// Print each step of the mark's current run (or, when none is running,
    /// the next one) as it starts, and exit when the run ends: 0 when it
    /// passed or went live, 1 when it failed. Steps come from the follower's
    /// script (`::step <name>` lines). While a change at main's head waits,
    /// it says why (the follower is offline, or busy with another commit).
    ///
    /// `--log` also prints the script's output as it arrives. Under `--json`
    /// each event is a JSON line on stderr and stdout gets one document when
    /// the run ends.
    Watch {
        /// The mark's name.
        mark: String,
        /// Print the script's output too.
        #[arg(long)]
        log: bool,
        /// Give up after this many seconds (exit 1).
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// Seconds each request waits.
        #[arg(long, default_value_t = 50, hide = true)]
        wait: u64,
    },
    /// Show a mark's moves, newest first (`oak mark log` shows more)
    #[command(hide = true)]
    Moves {
        /// The mark's name.
        mark: String,
        /// How many moves.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Delete a mark and its log (repo admins)
    Delete {
        /// The mark's name.
        mark: String,
        /// Don't ask.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Show what happened to a mark, newest first
    ///
    /// Every move, check, deploy, pause and note, one line each. With COMMIT,
    /// show what was written at that commit in full, output included.
    ///
    /// Scripts that deploy without `oak mark follow` record how it went with
    /// --body (or --body-file): free text whose first line is the headline.
    /// To say something yourself, use `oak mark note`.
    #[command(group(clap::ArgGroup::new("content").args(["body", "body_file"])))]
    Log {
        /// The mark's name.
        mark: String,
        /// `main`, a full hash or a unique prefix.
        commit: Option<String>,
        /// What was done. Over 64 KiB, its start and end are kept.
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read it from a file (`-` for stdin).
        #[arg(long, value_name = "FILE")]
        body_file: Option<PathBuf>,
        /// A link to more.
        #[arg(long, requires = "content")]
        url: Option<String>,
        /// The move it is about.
        #[arg(long, requires = "content")]
        move_id: Option<i64>,
        /// How many lines to list.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Add a note to a mark's log
    ///
    /// Such as why a deploy is held back. It shows in `oak mark log` and on
    /// the mark's page.
    Note {
        /// The mark's name.
        mark: String,
        /// What to say (`-` reads stdin).
        text: String,
        /// The commit it is about (default: the mark's commit): `main`, a
        /// full hash or a unique prefix.
        #[arg(long)]
        commit: Option<String>,
        /// A link to more.
        #[arg(long)]
        url: Option<String>,
    },
    /// Check, move and deploy a mark
    ///
    /// With `--check`, act when main's head changes what is under the mark's
    /// paths (OAK_EVENT=change): check the head out into a work dir (a clone
    /// of the repo, made the first time), run the check there (build and
    /// test), and move the mark to that commit when it passes. A failing
    /// check is reported and the mark stays at its last good commit. Moving
    /// the mark takes a credential that may move it.
    ///
    /// With `--run`, deploy each move of the mark (the follower's own and
    /// anyone's by hand or rollback): check the commit out and run the
    /// script with OAK_COMMIT, OAK_MARK, OAK_MOVE_ID and OAK_REPO_ID. When
    /// the deploy of a move the follower made fails, it rolls the mark back
    /// (which pauses it), or pauses it when it may not roll back.
    ///
    /// What it does is the mark's log at each commit (see `oak mark log`):
    /// "checking", "passed" or "failed", then "deploying", "live" or
    /// "failed" with the end of the output.
    ///
    /// One event at a time; when several land meanwhile, only the newest
    /// runs. What it handled is kept in a state file, so a restart picks up
    /// where it stopped.
    ///
    /// `--match PATTERN` follows every mark whose name matches (`*` is any
    /// run of characters) in one long-poll, each in its own work dir under
    /// `--dir` (default `./oak-marks/<MARK>`), running up to `--jobs` at a
    /// time. A mark it starts following isn't deployed until it moves or
    /// changes again.
    Follow {
        /// The mark's name (or use --match).
        #[arg(required_unless_present = "pattern", conflicts_with = "pattern")]
        mark: Option<String>,
        /// Follow every mark whose name matches, such as `web-*`.
        #[arg(long = "match", value_name = "PATTERN")]
        pattern: Option<String>,
        /// With --match, how many marks' scripts run at once.
        #[arg(long, default_value_t = 4, requires = "pattern")]
        jobs: usize,
        /// The check for changes under the mark's paths (build and test),
        /// relative to the work dir or absolute. Without it, changes are
        /// ignored and only moves are deployed.
        #[arg(long, value_name = "SCRIPT")]
        check: Option<String>,
        /// The deploy for each move, relative to the work dir or absolute
        /// (its arguments go after `--`). Without it, a passing check only
        /// moves the mark.
        #[arg(long, value_name = "SCRIPT", required_unless_present = "check")]
        run: Option<String>,
        /// Arguments for the deploy script.
        #[arg(last = true, value_name = "ARGS", requires = "run")]
        script_args: Vec<String>,
        /// The work dir (default `./oak-mark-<MARK>`).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Where to remember the last move (default `<DIR>.follow.json`).
        #[arg(long, value_name = "FILE")]
        state_file: Option<PathBuf>,
        /// Handle at most one move, then exit (0 when none came).
        #[arg(long)]
        once: bool,
        /// Run the script in the work dir without checking anything out.
        #[arg(long)]
        no_checkout: bool,
        /// Accepted and ignored (moves no longer carry a grant).
        #[arg(long, hide = true)]
        no_grant: bool,
        /// Seconds each request waits for a move.
        #[arg(long, default_value_t = 50, hide = true)]
        wait: u64,
    },
}

#[derive(Subcommand)]
pub(super) enum CryptCommands {
    /// Make this machine's device key, like `oak device init`
    Init,
    /// Make a path encrypted
    ///
    /// Creates the path's rule and its key, held by this device. The path
    /// must not be on main yet, and can be a folder or a single file. Only
    /// its owner group can read it unless you name readers.
    Add {
        /// The folder or file.
        path: String,
        /// The group that owns it.
        #[arg(long, value_name = "GROUP")]
        owner: String,
        /// Someone else who may read it (`@user`, `@group/name`). They still
        /// need its key. Repeatable.
        #[arg(long = "reader", value_name = "WHO")]
        readers: Vec<String>,
        /// Give the organization's recovery key, with this fingerprint, the
        /// key too.
        #[arg(long, value_name = "FINGERPRINT")]
        recovery: Option<String>,
    },
    /// Give waiting readers the key
    ///
    /// Readers are people the path's rule lets in who don't hold its key.
    /// Each is shown with their device's fingerprint; check it with them
    /// before you confirm. Without a terminal, name the fingerprints you
    /// checked.
    Grant {
        /// The encrypted path.
        path: String,
        /// Only these people (`@user`).
        #[arg(value_name = "@USER")]
        users: Vec<String>,
        /// Grant the device with this fingerprint. Repeatable.
        #[arg(long = "fingerprint", value_name = "FINGERPRINT")]
        fingerprints: Vec<String>,
        /// Grant everyone waiting (or named) without checking fingerprints.
        #[arg(long)]
        yes: bool,
        /// Grant an age recipient instead: an SSH public key, a hardware key,
        /// or an age key kept offline. It can read, and can't grant.
        #[arg(long, value_name = "RECIPIENT", conflicts_with_all = ["users", "fingerprints", "yes"])]
        recipient: Option<String>,
        /// Grant the organization's recovery key.
        #[arg(long, conflicts_with_all = ["users", "recipient"])]
        recovery: bool,
        /// What to call that recipient.
        #[arg(
            long,
            value_name = "NAME",
            requires = "recipient",
            default_value = "recovery key"
        )]
        name: String,
    },
    /// Take the key from a reader, and make a new one
    ///
    /// Files written from here on use the new key. The reader keeps what they
    /// already had.
    Revoke {
        /// The encrypted path.
        path: String,
        /// Who: `@user`, or a device or recipient by fingerprint.
        #[arg(value_name = "WHO", required = true)]
        who: Vec<String>,
    },
    /// Make a new key for a path
    ///
    /// New writes use it. Files move to it as they are next changed.
    Rotate {
        /// The encrypted path.
        path: String,
        /// Also commit every file under the path again with the new key.
        #[arg(long)]
        rewrite: bool,
    },
    /// Show, set or clear an org's recovery key
    ///
    /// The public half of a device key kept offline. Key holders add it to
    /// each encrypted path (`oak crypt grant PATH --recovery`), and whoever
    /// has its file can then read the path and grant others again.
    Recovery {
        #[command(subcommand)]
        action: RecoveryCommands,
    },
    /// Show encrypted paths and whether they are unlocked here
    Status,
}

#[derive(Subcommand)]
pub(super) enum RecoveryCommands {
    /// Show it
    Show {
        /// The organization.
        #[arg(long, value_name = "ORG")]
        org: String,
    },
    /// Set it, from a key `oak device new` made
    Set {
        /// The key's file. Only its public half is sent.
        file: std::path::PathBuf,
        /// The organization.
        #[arg(long, value_name = "ORG")]
        org: String,
    },
    /// Remove it. Paths it was added to keep it until it is revoked.
    Clear {
        /// The organization.
        #[arg(long, value_name = "ORG")]
        org: String,
    },
}

#[derive(Subcommand)]
pub(super) enum DeviceCommands {
    /// Make this machine's device key and register it
    Init {
        /// A name for this machine (default: its hostname).
        #[arg(long)]
        name: Option<String>,
    },
    /// List your devices
    List,
    /// Make a key for an agent, or to keep offline
    ///
    /// Writes it to a file and stores nothing else. An agent uses it through
    /// `OAK_DEVICE_KEY` or `OAK_DEVICE_KEY_FILE`, and registers it with its
    /// own API key by running `oak device init`.
    New {
        /// The file to write. It must not exist.
        #[arg(long, value_name = "FILE")]
        out: std::path::PathBuf,
        /// A name for it.
        #[arg(long)]
        name: String,
    },
    /// Open keys with an SSH or hardware key too
    ///
    /// The file is an SSH private key, or an age identity file
    /// (`age-plugin-yubikey` writes one). Someone who holds a path's key
    /// grants it with `oak crypt grant PATH --recipient`.
    Use {
        /// The key's file.
        file: std::path::PathBuf,
    },
    /// Stop using a key file
    Forget {
        /// The key's file.
        file: std::path::PathBuf,
    },
    /// Remove one of your devices
    Remove {
        /// Its number, name or fingerprint.
        device: String,
    },
}

#[derive(Subcommand)]
pub(super) enum RetentionCommands {
    /// List the rules and what they have expired (the default)
    List,
    /// Create or change a directory's retention rule
    ///
    /// Create or change the rule for a directory (`/` or `""` for the whole
    /// repo). The deepest matching rule wins.
    Set {
        /// The directory.
        path: String,
        /// How many versions of each file keep their content (at least 1).
        #[arg(long, value_name = "N")]
        keep: i64,
    },
    /// Remove a directory's retention rule
    ///
    /// Remove the rule for a directory. Versions it expired come back unless
    /// their storage has been reclaimed.
    Remove {
        /// The directory.
        path: String,
    },
    /// Apply the rules now instead of on the server's next pass
    Run,
}

#[derive(Subcommand)]
pub(super) enum SparseCommands {
    /// Show the folders this checkout holds (the default)
    #[command(alias = "show")]
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Replace the sparse checkout's paths
    ///
    /// Replace the cone with exactly these path prefixes, then re-sync the
    /// working tree. Repeatable or comma-separated.
    Set {
        /// Path prefixes to scope the checkout to (e.g. `src docs/api`).
        #[arg(value_name = "PREFIX", required = true)]
        paths: Vec<String>,

        /// Emit the resulting checkout scope as JSON (progress on stderr).
        #[arg(long)]
        json: bool,
    },

    /// Add paths to the sparse checkout
    ///
    /// Add path prefixes to the existing cone, then re-sync the working tree,
    /// downloading the files that enter it. Refuses (changing nothing) while
    /// uncommitted or untracked files sit in the old or new cone.
    Add {
        /// Path prefixes to include (e.g. `libs/shared`).
        #[arg(value_name = "PREFIX", required = true)]
        paths: Vec<String>,

        /// Emit the resulting checkout scope as JSON (progress on stderr).
        #[arg(long)]
        json: bool,
    },

    /// Remove paths from the sparse checkout
    ///
    /// Remove path prefixes from the cone, then re-sync the working tree,
    /// deleting the files that leave it. Refuses (changing nothing) while
    /// uncommitted or untracked files sit in the old cone.
    Remove {
        /// Path prefixes to drop (e.g. `libs/shared`).
        #[arg(value_name = "PREFIX", required = true)]
        paths: Vec<String>,

        /// Emit the resulting checkout scope as JSON (progress on stderr).
        #[arg(long)]
        json: bool,
    },

    /// Return to a full checkout
    ///
    /// Drop the cone and return to a full checkout, downloading every file that
    /// was outside it. Refuses (changing nothing) while uncommitted or
    /// untracked files sit anywhere in the working tree.
    Disable {
        /// Emit the resulting checkout scope as JSON (progress on stderr).
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum GroupCommands {
    /// List the org's groups as a tree
    ///
    /// Every group in the org, as a tree, with how many people and repos.
    List,
    /// Show a group: its parent, maintainers, members and repos
    Show {
        /// Group name (e.g. `web`).
        slug: String,
    },
    /// Create a group
    ///
    /// A top-level group needs an org owner or admin; a sub-group needs a
    /// maintainer of the group above it.
    Create {
        /// Group name (e.g. `web`).
        slug: String,
        /// Make it a sub-group of this group.
        #[arg(long, value_name = "GROUP")]
        parent: Option<String>,
        /// What the group is for.
        #[arg(long)]
        description: Option<String>,
    },
    /// Add someone to a group
    ///
    /// Add someone in the org to a group (or change whether they maintain it).
    /// `oak group add members USER` adds them to the org itself.
    Add {
        /// Group name.
        slug: String,
        /// Username.
        username: String,
        /// Make them a maintainer: they run this group and its sub-groups.
        #[arg(long)]
        maintainer: bool,
    },
    /// Remove someone from a group
    ///
    /// `oak group remove members USER` takes them out of the org (and every
    /// group); anyone may take themselves out of the org that way.
    Remove {
        /// Group name.
        slug: String,
        /// Username.
        username: String,
    },
    /// Add someone to a group, inviting them to the org
    ///
    /// Put someone in a group, adding them to the org first if they aren't in
    /// it yet (that part takes an org owner or admin).
    Invite {
        /// Group name.
        slug: String,
        /// Username.
        username: String,
        /// Make them a maintainer.
        #[arg(long)]
        maintainer: bool,
    },
    /// Change a group's description or parent
    ///
    /// `--parent ""` makes it a top-level group.
    Set {
        /// Group name.
        slug: String,
        /// Move it under this group.
        #[arg(long)]
        parent: Option<String>,
        /// What the group is for.
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a group
    ///
    /// Takes an org owner or admin, or a maintainer of a group above it. A
    /// group that still owns a path rule can't be deleted.
    Delete {
        /// Group name.
        slug: String,
    },
    /// Give a group read or write access to a repo
    ///
    /// Give a group Read or Write on a repo (org owners and admins). `oak group
    /// grant public REPO` makes the repo public.
    Grant {
        /// Group name.
        slug: String,
        /// The repo, as REPO or ORG/REPO.
        repo: String,
        /// read or write.
        #[arg(long, default_value = "read", value_name = "read|write")]
        role: String,
    },
    /// Take away a group's access to a repo
    ///
    /// `oak group revoke public REPO` makes the repo private.
    Revoke {
        /// Group name.
        slug: String,
        /// The repo, as REPO or ORG/REPO.
        repo: String,
    },
    /// Put the org's agents on groups
    ///
    /// The org's own agents (non-human accounts) on groups. An agent reaches what the
    /// groups it's on reach, never its creator's access.
    Agent {
        #[command(subcommand)]
        action: GroupAgentCommands,
    },
}

#[derive(Subcommand)]
pub(super) enum GroupAgentCommands {
    /// List the org's agents and their groups
    ///
    /// The org's agents and the groups each is on (org owners and admins).
    List,
    /// Put an org agent on a group
    ///
    /// Put one of the org's agents on a group. It then reaches what the group
    /// reaches. Takes being a maintainer of the group (or an org owner or
    /// admin); built-in groups don't take agents.
    Add {
        /// Group name (e.g. `web`).
        slug: String,
        /// Agent name (e.g. `deploy-bot`).
        agent: String,
    },
    /// Take an agent off a group.
    Remove {
        /// Group name.
        slug: String,
        /// Agent name.
        agent: String,
    },
}

/// `--wait` takes an optional value, so `oak merge --wait my-branch` reads
/// the branch name as the timeout (fb-363). Keep `--wait 15` / `--wait=15`
/// working, but turn a non-numeric value into a usage error that names the
/// intended invocation instead of a bare "invalid digit".
fn parse_merge_wait_minutes(value: &str) -> Result<u64, String> {
    value.parse::<u64>().map_err(|_| {
        if value.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '+') {
            format!("`{value}` is not a whole number of minutes")
        } else {
            format!(
                "`--wait` takes an optional timeout in minutes, so `{value}` was read as the timeout. \
                 To merge branch `{value}`, put the branch first: `oak merge {value} --wait` \
                 (or `oak merge {value} --wait=N` for an N-minute timeout)"
            )
        }
    })
}
