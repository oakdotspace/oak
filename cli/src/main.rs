use oak_cli::commands;
use oak_cli::output;

use std::io::Read;
use std::path::PathBuf;

use clap::Parser;

mod cli_args;
mod git_habits;
mod help;
mod run;

use cli_args::*;
use help::*;

fn init_logging(always_enable: bool) {
    // For server: always enable logging
    // For CLI: only enable if OAK_LOG is set
    let should_enable = always_enable || std::env::var("OAK_LOG").is_ok();

    if should_enable {
        let filter = if let Ok(filter_str) = std::env::var("OAK_LOG") {
            tracing_subscriber::EnvFilter::new(filter_str)
        } else {
            tracing_subscriber::EnvFilter::new("info")
        };

        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

/// Whether this invocation asked for JSON: `--json` was given at any level
/// of the command path. Read from the parsed arguments, so it is decided
/// once, by clap, for every command — a command gains the JSON error
/// envelope by declaring a `--json` flag and nothing else. (The contract
/// tests assert every `--json` flag is a boolean with the argument id
/// `json`, which is what this reads.)
fn invocation_requests_json(matches: &clap::ArgMatches) -> bool {
    let mut level = Some(matches);
    while let Some(current) = level {
        if matches!(current.try_get_one::<bool>("json"), Ok(Some(true))) {
            return true;
        }
        level = current.subcommand().map(|(_, sub)| sub);
    }
    false
}

/// The same question when the arguments did not parse (so there are no
/// matches to read): a literal `--json` before any `--` separator. A usage
/// error under `--json` must still produce one JSON document on stdout.
fn argv_requests_json(args: &[String]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| match arg.strip_prefix("--json") {
            Some("") => true,
            // `--json=true` is not accepted by the flag, but it plainly
            // asks for JSON: the usage error it causes must be a document.
            Some(value) => value.starts_with('=') && value != "=false",
            None => false,
        })
}

/// Invocations whose only output is a JSON document. Each used to refuse to
/// run without `--json`; now `--json` is implied, so the first try works and
/// a failure is still one JSON document. Sets the command's `json` flag and
/// says whether it did.
fn imply_json(command: &mut Commands) -> bool {
    match command {
        Commands::Merge(MergeArgs {
            dry_run: true,
            json,
            ..
        })
        | Commands::Close(CloseArgs {
            remote: true, json, ..
        })
        | Commands::Status(StatusArgs {
            compact: true,
            json,
            ..
        })
        | Commands::Push(PushArgs {
            plan: true, json, ..
        }) => {
            *json = true;
            true
        }
        Commands::Log(args) if args.remote && !args.oneline => {
            args.json = true;
            true
        }
        Commands::Branch(BranchArgs {
            json,
            action:
                Some(
                    BranchCommands::List { remote: true, .. }
                    | BranchCommands::List { ready: true, .. }
                    | BranchCommands::Show { remote: true, .. }
                    | BranchCommands::Review { .. }
                    | BranchCommands::Triage { .. },
                ),
            ..
        }) => {
            *json = true;
            true
        }
        _ => false,
    }
}

/// Commands whose stdout is machine-readable rows or a hook protocol without
/// `--json` (`oak status --porcelain`). Like JSON mode they must stay free of
/// progress animation and the daily version notice; unlike JSON mode their
/// failures are reported as text on stderr.
fn command_emits_machine_rows(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Status(StatusArgs {
            porcelain: true,
            ..
        }) | Commands::Status(StatusArgs { short: true, .. })
    )
}

/// The single failure epilogue: every failing invocation leaves through
/// here, whether the arguments never parsed or the command ran and failed.
///
/// In JSON mode it writes exactly one JSON error document to stdout and
/// nothing about the error to stderr — unless a JSON document already
/// landed on stdout (`output::print_json` records that; a document that
/// reports a failing verdict embeds this error, see
/// `output::print_json_with_error`), in which case stdout is left alone, and
/// the error goes to stderr unless that document embeds it. Otherwise the
/// error goes to stderr. The exit code, the code, and the advice all come
/// from the one contract mapping (`oak_cli::contract::classify_in`), given
/// the context gathered here.
fn exit_with_error(
    e: &oak_core::OakError,
    json_mode: bool,
    cwd: Option<&std::path::Path>,
    remote_retry: Option<oak_cli::contract::RemoteRetry>,
) -> ! {
    use oak_cli::contract::NextCommand;
    // SQLite reports a full disk as an error of its own; it reads the same as
    // one hit while writing files.
    let disk_full;
    let e = match e {
        oak_core::OakError::Database(message) if message == "database or disk is full" => {
            disk_full = oak_core::OakError::DiskFull {
                path: cwd
                    .unwrap_or(std::path::Path::new("."))
                    .display()
                    .to_string(),
            };
            &disk_full
        }
        e => e,
    };
    // The `--remote` form of a branch command is only worth offering where
    // there is a remote to ask.
    let remote_retry = remote_retry.filter(|_| cwd.is_some_and(checkout_has_configured_remote));
    let context =
        oak_cli::contract::AdviceContext::for_process(cwd).with_remote_retry(remote_retry);
    let contract = oak_cli::contract::classify_in(e, &context);
    let code = contract.exit.code();
    // fb-83: when the mapping led with the `--remote` form (the branch asked
    // for is missing locally), say so in the message as well.
    let remote_form = context
        .remote_retry
        .as_ref()
        .filter(|retry| contract.next.first() == Some(&retry.command))
        .map(|retry| retry.command.render());
    let lists_remote = contract.next.first() == Some(&NextCommand::BranchListRemote);
    if json_mode && output::error_reported_in_json() {
        // The document on stdout already carries this error.
        exit_with_json_envelope(None, code);
    }
    if json_mode && !output::json_payload_emitted() {
        let mut envelope = output::JsonErrorEnvelope::from_error_in(e, &context, cwd);
        if let Some(command) = &remote_form {
            envelope.error.message.push_str(&if lists_remote {
                format!(" (`{command}` lists the branches on the server)")
            } else {
                format!(" (not found locally; it may exist only on the remote: `{command}`)")
            });
        }
        // The envelope IS the error report, and it goes to *stdout*. If
        // stdout was genuinely unwritable the caller received nothing at
        // all, so leave through the checked exit: it reports the loss on
        // stderr (where a JSON consumer can still see it) and keeps the
        // error's own nonzero code. A vanished pipe reader records nothing
        // and is unaffected.
        exit_with_json_envelope(Some(&envelope), code);
    }
    // The non-JSON error report itself is stderr-only, so it cannot be lost
    // here. What makes skipping the stdout-health check safe is the exit
    // code, not an absence of earlier stdout writes: the contract's exit
    // table has no 0, so this path cannot claim success and an unreported
    // stdout loss can never be mistaken for a clean run. (Plenty of commands
    // do write stdout before failing into this branch — `oak reset` prints
    // the whole discard list, then can fail materializing it. The report the
    // user is entitled to is the error, and that is on stderr.) Re-reporting
    // a recorded stdout error here would also print it twice whenever `e`
    // *is* that error, arriving from the epilogue chain.
    match &remote_form {
        Some(command) if lists_remote => output::error(&format!(
            "{e} (`{command}` lists the branches on the server)"
        )),
        Some(command) => output::error(&format!(
            "{e} (not found locally; it may exist only on the remote). Try: {command}"
        )),
        None => output::error(&output::plain_error_message(e)),
    }
    if matches!(e, oak_core::OakError::RepoNotFound) {
        if let Some(root) = cwd.and_then(oak_cli::resolve::git_checkout_root) {
            output::info(&git_checkout_hint(&root));
        }
    }
    std::process::exit(code);
}

/// What to do in a plain git checkout, which Oak does not open as a
/// repository: `oak init --import-git` there imports its history.
fn git_checkout_hint(root: &std::path::Path) -> String {
    format!(
        "{} is a git repository. Run `oak init --import-git` there to import its history into Oak.",
        root.display()
    )
}

/// The one-line refusal for a command that was removed or moved, when that
/// is what `args` invoke (flags skipped), else `None`. None
/// of these are in the command tree, so they appear in neither help nor
/// completions; any invocation says where the command went and exits 2.
fn removed_command_message(args: &[String]) -> Option<String> {
    let mut words = args.iter().skip(1).filter(|arg| !arg.starts_with('-'));
    let command = words.next()?.as_str();
    let message = match command {
        "ci" | "workflow" => format!(
            "`oak {command}` was removed with Oak CI. Marks replaced it: see `oak mark --help` and https://oak.space/oak/oak/docs/marks"
        ),
        "root" => "`oak root` was removed with roots".to_string(),
        "rev-parse" => "`oak rev-parse` was removed. Use `oak hash`".to_string(),
        "info" | "agent" => format!("`oak {command}` was removed. Use `oak status --json`"),
        "archive" => {
            "`oak archive` was removed. Use `oak export <dir>`".to_string()
        }
        "change" => "`oak change` was removed. Save uncommitted work with `oak commit`".to_string(),
        "refs" | "tree" => format!("`oak {command}` was removed"),
        "doctor" if matches!(words.next().map(String::as_str), Some("refs" | "tree")) => {
            "`oak doctor refs` and `oak doctor tree` were removed. Use `oak branch list` and `oak doctor file`".to_string()
        }
        "file" => "`oak file inspect` moved. Use `oak doctor file`".to_string(),
        "blob" => "`oak blob info` moved. Use `oak doctor blob`".to_string(),
        "maintenance" => {
            "`oak maintenance compact` moved. Use `oak doctor compact`".to_string()
        }
        "branch" if words.next().map(String::as_str) == Some("close") => {
            "`oak branch close` was removed. Use `oak close`".to_string()
        }
        "group" | "team" if words.next().map(String::as_str) == Some("switch") => {
            "`oak group switch` was removed. To leave a group this checkout was switched to, clone the repo again".to_string()
        }
        "mount" => "`oak mount` was removed. For a parallel task, use `oak worktree add DIR` or `oak start \"summary\"`".to_string(),
        "grep" => "`oak grep --remote` was removed. Search a clone instead: `oak clone ORG/REPO --shallow DIR`, then grep there".to_string(),
        "mcp" => "`oak mcp` was removed. Agents with a shell use the CLI and `oak skill install`; others connect to https://oak.space/mcp".to_string(),
        "split" | "histedit" => format!("`oak {command}` was removed. Do each part of the work in its own worktree: `oak worktree add DIR`"),
        "watch" => "`oak watch` was removed. Commit with `oak commit` and publish with `oak push`".to_string(),
        "report" => "`oak report` moved: what was done with a mark is its log. Use `oak mark log MARK [COMMIT]`".to_string(),
        "mark" if words.next().map(String::as_str) == Some("report") => {
            "`oak mark report` is now `oak mark log MARK [COMMIT]`".to_string()
        }
        _ => return None,
    };
    Some(message)
}

/// A clap usage error, through the same epilogue as every other failure.
/// JSON mode: one `invalid_argument` document on stdout, exit 2. Otherwise
/// clap's own rendering on stderr, exit 2.
fn exit_with_usage_error(mut err: clap::Error, args: &[String], json_mode: bool) -> ! {
    git_habits::drop_misleading_tips(args, &mut err);
    if let Some(habit) = git_habits::argument(args, &err) {
        exit_with_git_habit(habit, json_mode);
    }
    if !json_mode {
        let _ = err.print();
        std::process::exit(oak_core::ExitCode::Usage.code());
    }
    let rendered = err.render().to_string();
    let message = rendered.trim();
    let message = message.strip_prefix("error: ").unwrap_or(message);
    exit_with_error(
        &oak_core::OakError::Usage(message.to_string()),
        true,
        None,
        None,
    )
}

/// A git command or flag Oak doesn't have: what to do instead, in one line,
/// exit 2. JSON mode also recommends the exact command, when there is one.
fn exit_with_git_habit(habit: git_habits::Habit, json_mode: bool) -> ! {
    let error = oak_core::OakError::Usage(habit.message);
    if !json_mode {
        exit_with_error(&error, false, None, None);
    }
    let context = oak_cli::contract::AdviceContext::for_process(None);
    let mut envelope = output::JsonErrorEnvelope::from_error_in(&error, &context, None);
    envelope.error.recommended_next_commands = habit.next.into_iter().collect();
    exit_with_json_envelope(Some(&envelope), oak_core::ExitCode::Usage.code())
}

/// Print `envelope` as the command's one JSON document and exit with `code`.
fn exit_with_json_envelope(envelope: Option<&output::JsonErrorEnvelope>, code: i32) -> ! {
    if let Some(Err(print_err)) = envelope.map(output::print_json_error_envelope) {
        output::error(&print_err.to_string());
    }
    output::exit_process(code)
}

/// Whether `line` is an `oak ...` command line the real argument parser
/// accepts. Installed as the debug-build check on every recommended command
/// a JSON document carries (`output::install_command_validator`), and used
/// by the contract tests.
fn recommended_command_parses(line: &str) -> Result<(), String> {
    let words = oak_cli::contract::split_command_line(line)
        .ok_or_else(|| format!("`{line}` is not a well-formed command line"))?;
    if words.first().map(String::as_str) != Some("oak") {
        return Err(format!("`{line}` does not start with `oak`"));
    }
    match Cli::try_parse_from(&words) {
        Ok(_) => Ok(()),
        // `oak <command> --help` and `oak --version` are valid invocations
        // that clap reports as an "error" carrying the text to print.
        Err(err)
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(format!("`{line}` does not parse: {}", err.render())),
    }
}

/// A small JSON receipt for a command whose human output is narration: the
/// command ran with its narration routed to stderr, succeeded, and this is
/// its one document. `facts` are values observed after it finished.
fn print_receipt(kind: &str, facts: serde_json::Value) -> oak_core::Result<()> {
    let mut receipt = serde_json::Map::new();
    receipt.insert("schema_version".to_string(), serde_json::json!(1));
    receipt.insert("kind".to_string(), serde_json::json!(kind));
    if let serde_json::Value::Object(facts) = facts {
        receipt.extend(facts);
    }
    output::print_json(&serde_json::Value::Object(receipt))
}

/// How many paths a reset/restore receipt lists before it truncates.
const DISCARD_RECEIPT_PATH_LIMIT: usize = 200;

/// The checkout's current branch name and head, read back from the
/// repository (read-only). `None` fields mean "not known", never a guess.
fn observed_branch_and_head(cwd: &std::path::Path) -> (Option<String>, Option<String>) {
    use oak_core::Repository;
    let Some(repo) = open_repo_read_only(cwd) else {
        return (None, None);
    };
    let branch = repo.get_current_branch_name().ok().flatten();
    // The checked-out branch's own head, as `oak status` reports it. The
    // repository-wide head record is only the answer for a detached
    // checkout: it can name another branch's commit (a parent sync
    // completed for a branch that is no longer checked out).
    let head = match &branch {
        Some(name) => repo.get_branch_head(name).ok().flatten(),
        None => repo.get_head().ok().flatten(),
    }
    .map(|hash| hash.to_string());
    (branch, head)
}

/// The local head of `branch`, read back from the repository (read-only).
fn observed_branch_head(cwd: &std::path::Path, branch: &str) -> Option<String> {
    use oak_core::Repository;
    open_repo_read_only(cwd)?
        .get_branch_head(branch)
        .ok()
        .flatten()
        .map(|hash| hash.to_string())
}

/// Whether a literal `--` appeared on the command line, and how many
/// arguments followed it. Clap folds them into the positional list without
/// recording the separator, but `oak diff` needs both facts: positionals
/// after `--` are always paths, and the presence of `--` itself is the
/// user's disambiguation that everything before it is a revision.
fn positionals_after_double_dash() -> Option<usize> {
    let mut seen = false;
    let mut count = 0usize;
    for arg in std::env::args_os().skip(1) {
        if seen {
            count += 1;
        } else if arg == "--" {
            seen = true;
        }
    }
    seen.then_some(count)
}

/// The `--server` this command line gives, at whatever level.
fn named_servers(matches: &clap::ArgMatches) -> Vec<String> {
    let mut servers = Vec::new();
    let mut level = Some(matches);
    while let Some(matches) = level {
        // Not every command has one, and in some `remote` is a switch.
        if let Ok(Some(server)) = matches.try_get_one::<String>("remote") {
            servers.push(server.clone());
        }
        level = matches.subcommand().map(|(_, matches)| matches);
    }
    servers
}

/// Best-effort, strictly read-only open of the native repo at `cwd`, for
/// diagnostics that must never create or migrate `.oak/oak.db`.
fn open_repo_read_only(cwd: &std::path::Path) -> Option<oak_core::SqliteRepository> {
    let ctx = oak_cli::resolve::resolve(cwd).ok()?;
    let db_path = ctx.db_path().ok()?;
    oak_core::SqliteRepository::open_read_only(&db_path).ok()
}

fn current_branch_has_description(cwd: &std::path::Path) -> bool {
    use oak_core::Repository;
    let Some(repo) = open_repo_read_only(cwd) else {
        return false;
    };
    repo.get_current_branch_name()
        .ok()
        .flatten()
        .and_then(|name| repo.get_branch(&name).ok().flatten())
        .and_then(|branch| branch.description)
        .is_some_and(|description| !description.trim().is_empty())
}

/// For a command that names a branch, the one to recommend if NAME turns out
/// not to exist locally (fb-83): `oak branch show`'s own `--remote` form, or
/// the server's list for `oak merge` and `oak branch diff|review`.
fn branch_remote_retry_command(command: &Commands) -> Option<oak_cli::contract::RemoteRetry> {
    use oak_cli::contract::{NextCommand, RemoteRetry};
    if let Commands::Merge(MergeArgs {
        branch: Some(branch),
        ..
    }) = command
    {
        return Some(RemoteRetry {
            branch: branch.clone(),
            command: NextCommand::BranchListRemote,
        });
    }
    let Commands::Branch(BranchArgs {
        action: Some(action),
        ..
    }) = command
    else {
        return None;
    };
    let (branch, command) = match action {
        BranchCommands::Show {
            name: Some(name),
            remote: false,
            ..
        } => (name, NextCommand::BranchShowRemote { name: name.clone() }),
        // These fetch a branch that is only on the server, so a missing one
        // is misspelled, already merged, or out of reach.
        BranchCommands::Diff { name, .. } | BranchCommands::Review { name, .. } => {
            (name, NextCommand::BranchListRemote)
        }
        _ => return None,
    };
    Some(RemoteRetry {
        branch: branch.clone(),
        command,
    })
}

/// Whether this checkout has a remote to retry against: `OAK_REMOTE` or a
/// stored remote URL (read-only probe).
fn checkout_has_configured_remote(cwd: &std::path::Path) -> bool {
    use oak_core::Repository;
    if matches!(commands::push::env_remote_override(), Ok(Some(_))) {
        return true;
    }
    open_repo_read_only(cwd)
        .and_then(|repo| {
            repo.get_metadata(oak_core::MetadataKey::RemoteUrl)
                .ok()
                .flatten()
        })
        .is_some_and(|url| !url.trim().is_empty())
}

/// `oak --help commit` asks for commit's help: move the flag behind the
/// command, where clap reads it that way.
fn help_flag_last(mut args: Vec<String>) -> Vec<String> {
    if args.len() > 2 && matches!(args[1].as_str(), "--help" | "-h") {
        let flag = args.remove(1);
        args.push(flag);
    }
    args
}

fn main() {
    // A shell asking for completions (`COMPLETE=zsh oak -- oak clone za`):
    // answer and exit before anything else runs, so Tab stays fast.
    clap_complete::CompleteEnv::with_factory(run::account::completion_command)
        .var(run::account::COMPLETE_VAR)
        .shells(run::account::completion_shells())
        .complete();

    let args = help_flag_last(std::env::args().collect());
    // Internal: the background half of removing a worktree.
    if oak_cli::removed_worktrees::sweep_requested(&args) {
        return;
    }
    // Bare `oak`, `oak --help`/`-h`, and `oak help` all show the curated
    // overview below; `oak help <command>` falls through to clap's
    // per-command help.
    if args.len() <= 1
        || args[1..]
            .iter()
            .all(|arg| matches!(arg.as_str(), "--help" | "-h" | "help"))
    {
        print_help();
        // Help exits without reaching the result epilogue below, so it must
        // do its own stdout-health check: a genuine write failure means the
        // help never arrived and cannot exit 0.
        output::exit_process(0);
    }

    // Debug builds (what the test suites run) check every recommended
    // command of every JSON document against this parser.
    output::install_command_validator(recommended_command_parses);

    // Removed and moved commands (`oak ci`, `oak refs inspect`, ...) and
    // git's verbs are not in the command tree; any invocation of them says
    // what to use instead in one line and exits 2.
    if let Some(message) = removed_command_message(&args) {
        exit_with_error(
            &oak_core::OakError::InvalidArgument(message),
            argv_requests_json(&args),
            None,
            None,
        );
    }
    if let Some(habit) = git_habits::verb(&args) {
        exit_with_git_habit(habit, argv_requests_json(&args));
    }

    // Intercept clap's own stdout rendering (subcommand `--help`/`help`,
    // `--version`): `Cli::parse()` would print directly to stdout and exit,
    // bypassing both the broken-pipe-safe output funnel and the stdout-health
    // check — a vanished pipe reader would panic inside clap and a genuine
    // write failure would be silently dropped. Render through the funnel and
    // exit through the checked path instead; the ANSI-vs-plain choice comes
    // from the repository's one color policy (see `output::clap_message_text`).
    // Usage errors keep clap's stderr rendering and exit code 2 (or, under
    // `--json`, become one `invalid_argument` document on stdout).
    // Usage errors leave through the failure epilogue like any other error.
    use clap::{CommandFactory, FromArgMatches};
    let matches = match Cli::command().try_get_matches_from(&args) {
        Ok(matches) => matches,
        Err(err) => match err.kind() {
            clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                output::print_raw(&output::clap_message_text(
                    &err.render(),
                    output::stdout_colors_enabled(),
                ));
                output::exit_process(0);
            }
            _ => exit_with_usage_error(err, &args, argv_requests_json(&args)),
        },
    };
    // JSON mode is a property of the invocation, decided here, once.
    let json_mode = invocation_requests_json(&matches);
    let mut cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(err) => exit_with_usage_error(err.format(&mut Cli::command()), &args, json_mode),
    };
    let json_mode = imply_json(&mut cli.command) || json_mode;

    // reqwest uses rustls with no built-in crypto provider. Install aws-lc-rs
    // (hybrid post-quantum key exchange first, see Cargo.toml) as the
    // process-default CryptoProvider before any TLS happens. Every client constructor also does
    // this, so library/test paths are covered too.
    oak_cli::http::ensure_crypto_provider();
    oak_cli::crypt_state::install();
    commands::others::enable();

    // CLI commands only log when OAK_LOG is set; there's no long-running
    // process here that wants always-on logging.
    init_logging(false);

    // Phase timings: --timings or OAK_TIMINGS.
    if cli.timings || std::env::var_os("OAK_TIMINGS").is_some() {
        output::enable_verbose();
        output::vlog("verbose mode enabled");
    }

    // The shell's directory can vanish underneath it (deleted, or replaced by
    // a fresh clone at the same path). That is a user-environment
    // problem, not a bug, so report it plainly instead of panicking.
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        // The root folder is in no repository.
        Err(_) if runs_without_a_folder(&cli.command) => PathBuf::from("/"),
        Err(e) => exit_without_a_folder(&e, json_mode),
    };

    // In a clone of a server nobody chose, `OAK_API_KEY` stays here too.
    if commands::credentials::environment_key().is_some() {
        if let Some(repo) = open_repo_read_only(&cwd) {
            let mut named = named_servers(&matches);
            named.extend(commands::push::env_remote_override().ok().flatten());
            commands::credentials::withhold_from_unchosen_server(&repo, &named);
        }
    }

    // One tokio runtime for all async commands, started (a thread per core)
    // when the first one needs it.
    let rt: run::Runtime = std::cell::LazyCell::new(|| {
        tokio::runtime::Runtime::new().expect("Failed to create tokio runtime")
    });

    // `oak upgrade` already does its own version check; skip the daily notice
    // for it to avoid a redundant prompt.
    let skip_version_notice = matches!(
        cli.command,
        Commands::Upgrade(_)
            | Commands::Completions(_)
            | Commands::RefreshOthers
            | Commands::Doctor(DoctorArgs {
                action: Some(DoctorCommands::File { .. }),
                ..
            })
            | Commands::Environment(_)
    );
    let structured_output = json_mode || command_emits_machine_rows(&cli.command);
    let skip_version_notice = skip_version_notice || structured_output;
    // Its JSON names a newer release, so it keeps the answer fresh itself:
    // agents may never run a command that prints the notice.
    let reports_updates = json_mode && matches!(cli.command, Commands::Status(_));
    let branch_remote_retry = branch_remote_retry_command(&cli.command);
    output::configure_activity(structured_output);

    // A view checkout sends its view on every request, so the
    // server answers in the view commits it holds. Commands that create a
    // checkout start from no view: cloning the same repo in full from inside
    // a view checkout must not inherit it.
    let creates_checkout = matches!(cli.command, Commands::Clone(_) | Commands::Init(_));
    if !creates_checkout {
        // These normally finish without a request and never remove the
        // checkout, so they read the view only if they end up sending one.
        let usually_local = matches!(
            cli.command,
            Commands::Status(_)
                | Commands::Diff(_)
                | Commands::Log(_)
                | Commands::Show(_)
                | Commands::Commit(_)
                | Commands::Restore(_)
                | Commands::Reset(_)
                | Commands::Undo(_)
                | Commands::Switch(_)
                | Commands::Branch(_)
                | Commands::Blame(_)
                | Commands::Why(_)
        );
        if usually_local {
            oak_cli::http::read_view_on_first_request(&cwd);
        } else {
            oak_cli::http::set_active_view(oak_cli::http::checkout_view(&cwd));
        }
    }

    let result = match cli.command {
        Commands::Init(args) => run::setup::init(&cwd, args),
        Commands::Commit(args) => run::work::commit(&cwd, args),
        Commands::Merge(args) => run::branches::merge(&cwd, &rt, args),
        Commands::Switch(args) => run::branches::switch(&cwd, args),
        Commands::Close(args) => run::branches::close(&cwd, &rt, args),
        Commands::Ready(args) => rt.block_on(commands::ready::run(
            &cwd,
            args.name.as_deref(),
            args.off,
            args.json,
        )),
        Commands::Desc(args) => run::branches::desc(&cwd, &rt, args),
        Commands::Finish(args) => run::branches::finish(&cwd, &rt, args),
        Commands::Branch(args) => run::branches::branch(&cwd, &rt, args),
        Commands::Conflict(args) => run::work::conflict(&cwd, args),
        Commands::Restore(args) => run::work::restore(&cwd, args),
        Commands::Diff(args) => run::work::diff(&cwd, &rt, args),
        Commands::Status(args) => run::work::status(&cwd, args),
        Commands::Hash => run::inspect::hash(&cwd),
        Commands::Log(args) => run::inspect::log(&cwd, &rt, args),
        Commands::Show(args) => run::inspect::show(&cwd, args),
        Commands::Blame(args) => run::inspect::blame(&cwd, args),
        Commands::Why(args) => commands::why::run(&cwd, &rt, &args.target, args.limit, args.json),
        Commands::Push(args) => run::sync::push(&cwd, &rt, args),
        Commands::Pull(args) => run::sync::pull(&cwd, &rt, args),
        Commands::Fetch(args) => run::sync::fetch(&cwd, &rt, args),
        Commands::Reset(args) => run::work::reset(&cwd, args),
        Commands::Undo(args) => run::work::undo(&cwd, args),
        Commands::Clone(args) => run::setup::clone(&cwd, &rt, args),
        Commands::Doctor(args) => run::inspect::doctor(&cwd, &rt, args),
        Commands::Environment(args) => run::inspect::environment(args),
        Commands::Page(args) => run::hosting::page(&cwd, &rt, args),
        Commands::Sparse(args) => run::work::sparse(&cwd, &rt, json_mode, args),
        Commands::Mark(args) => run::hosting::mark(&cwd, &rt, args),
        Commands::Docs(args) => run::hosting::docs(&cwd, &rt, args),
        Commands::Retention(args) => run::hosting::retention(&cwd, &rt, args),
        Commands::Forget(args) => run::hosting::forget(&cwd, &rt, args),
        Commands::Crypt(args) => run::hosting::crypt(&cwd, &rt, args),
        Commands::Device(args) => run::hosting::device(&cwd, &rt, args),
        Commands::Access(args) => run::hosting::access(&cwd, &rt, args),
        Commands::Owners(args) => run::hosting::owners(&cwd, &rt, args),
        Commands::Groups(args) => run::hosting::groups(&cwd, &rt, args),
        Commands::Group(args) => run::hosting::group(&cwd, &rt, args),
        Commands::Org(args) => run::hosting::org(&cwd, &rt, args),
        Commands::Webhook(args) => run::hosting::webhook(&cwd, &rt, args),
        Commands::Revert(args) => run::hosting::revert(&cwd, &rt, args),
        Commands::Ls(args) => run::inspect::ls(&cwd, &rt, args),
        Commands::Cat(args) => run::inspect::cat(&cwd, &rt, args),
        Commands::Export(args) => run::setup::export(&cwd, args),
        Commands::Import(args) => run::setup::import(&cwd, &rt, args),
        Commands::Upgrade(args) => run::setup::upgrade(&rt, args),
        Commands::Login(args) => run::account::login(args),
        Commands::Logout(args) => run::account::logout(&cwd, &rt, args),
        Commands::Whoami(args) => run::account::whoami(&rt, args),
        Commands::Repo(args) => run::hosting::repo(&cwd, &rt, args),
        Commands::Auth(args) => run::account::auth(&cwd, &rt, args),
        Commands::Open(args) => run::account::open(&cwd, args),
        Commands::Feedback(args) => run::account::feedback(&cwd, &rt, args),
        Commands::Completions(args) => run::account::completions(args),
        Commands::Skill(args) => run::account::skill(&cwd, args),
        Commands::Start(args) => run::setup::start(&cwd, &rt, args),
        Commands::Worktree(args) => run::setup::worktree(&cwd, &rt, args),
        Commands::RefreshOthers => rt.block_on(commands::others::refresh(&cwd)),
    };

    // A command that succeeded but answers through its exit code (`oak diff
    // --exit-code`) asked for that code with
    // `output::set_exit_status`. Leave through the checked exit: a recorded
    // stdout loss is reported, and the nonzero code keeps its meaning.
    if result.is_ok() && output::exit_status() != 0 {
        output::exit_process(output::exit_status());
    }

    // A non-BrokenPipe stdout write failure (EIO, disk full behind a
    // redirect) means output was lost even if the operation succeeded;
    // surface it through the normal error path. A vanished pipe reader is
    // NOT an error — see `output::write_stdout`.
    let result = result.and_then(|()| output::stdout_write_result());

    if let Err(e) = result {
        exit_with_error(&e, json_mode, Some(&cwd), branch_remote_retry);
    }

    // On the success path, opportunistically check (at most once a day) whether
    // a newer oak is available and, if so, prompt the user to run `oak upgrade`.
    if !skip_version_notice {
        commands::version_check::maybe_notify(&rt);
    } else if reports_updates {
        commands::version_check::refresh(&rt);
    }
}

/// Commands that ask nothing of the folder they run in, so they still work
/// from a folder that was deleted (a worktree `oak finish` removed, say).
fn runs_without_a_folder(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Login(_)
            | Commands::Logout(_)
            | Commands::Whoami(_)
            | Commands::Auth(_)
            | Commands::Environment(_)
            | Commands::Completions(_)
            | Commands::Upgrade(_)
            | Commands::Docs(_)
            | Commands::Repo(RepoArgs {
                action: RepoCommands::List { .. }
            })
            | Commands::Skill(SkillArgs {
                action: SkillCommands::Show { .. }
            })
    )
}

/// The folder the command was run in can't be read, usually because it is
/// gone. Names the nearest folder above it that still exists.
fn exit_without_a_folder(error: &std::io::Error, json_mode: bool) -> ! {
    let gone = error.kind() == std::io::ErrorKind::NotFound;
    let go_to = std::env::var_os("PWD").map(PathBuf::from).and_then(|pwd| {
        pwd.ancestors()
            .skip(1)
            .find(|folder| folder.is_absolute() && folder.is_dir())
            .map(|folder| format!("cd {}", output::shell_quote(&folder.display().to_string())))
    });
    let detail = match &go_to {
        _ if !gone => format!("cannot read the current directory: {error}"),
        Some(cd) => format!(
            "the current directory no longer exists (it may have been deleted or replaced). \
             Run `{cd}`, or go to a checkout, and try again."
        ),
        None => "the current directory no longer exists (it may have been deleted or replaced). \
                 Run `cd` to a valid directory and try again."
            .to_string(),
    };
    let error = oak_core::OakError::Io(std::io::Error::new(error.kind(), detail));
    if !json_mode {
        exit_with_error(&error, false, None, None);
    }
    let context = oak_cli::contract::AdviceContext::for_process(None);
    let mut envelope = output::JsonErrorEnvelope::from_error_in(&error, &context, None);
    if gone {
        envelope.error.recommended_next_commands.extend(go_to);
    }
    exit_with_json_envelope(Some(&envelope), oak_core::ExitCode::Failure.code())
}

fn remote_arg_or_env(remote: Option<&str>) -> oak_core::Result<Option<String>> {
    match remote {
        Some(remote) => commands::push::parse_remote_url("--server", remote).map(Some),
        None => commands::push::env_remote_override(),
    }
}

fn remote_arg_or_env_or_default(remote: Option<&str>) -> oak_core::Result<String> {
    Ok(remote_arg_or_env(remote)?.unwrap_or_else(|| commands::push::DEFAULT_REMOTE.to_string()))
}

#[cfg(test)]
mod contract_tests;

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
