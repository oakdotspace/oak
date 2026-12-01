//! Signing in, and tools around the CLI: login, open, feedback, completions, skill.

use super::*;

pub(crate) fn login(args: LoginArgs) -> oak_core::Result<()> {
    let LoginArgs { remote } = args;

    let remote = remote_arg_or_env_or_default(remote.as_deref())?;
    commands::login::run(&remote)
}

pub(crate) fn logout(args: LogoutArgs) -> oak_core::Result<()> {
    let LogoutArgs { remote } = args;

    let remote = remote_arg_or_env_or_default(remote.as_deref())?;
    commands::logout::run(&remote)
}

pub(crate) fn whoami(rt: &Runtime, args: WhoamiArgs) -> oak_core::Result<()> {
    let WhoamiArgs { remote, json } = args;

    let remote = remote_arg_or_env_or_default(remote.as_deref())?;
    rt.block_on(commands::whoami::run(&remote, json))
}

pub(crate) fn auth(cwd: &Path, rt: &Runtime, args: AuthArgs) -> oak_core::Result<()> {
    let (json, remote) = match args.action {
        AuthCommands::Status { json, remote } => (json, remote),
        AuthCommands::Key {
            action,
            json,
            remote,
        } => {
            let remote = remote_arg_or_env_or_default(remote.as_deref())?;
            return match action {
                AuthKeyCommands::List => rt.block_on(commands::api_keys::list(&remote, json)),
                AuthKeyCommands::Create {
                    name,
                    read_only,
                    repo,
                    org,
                    groups,
                    expires,
                } => rt.block_on(commands::api_keys::create(
                    &remote,
                    commands::api_keys::NewKey {
                        name,
                        read_only,
                        repo,
                        org,
                        groups,
                        expires_days: expires,
                    },
                    json,
                )),
                AuthKeyCommands::Rm { id } => {
                    rt.block_on(commands::api_keys::remove(&remote, id, json))
                }
            };
        }
    };

    let explicit = match remote.as_deref() {
        Some(remote) => Some((
            commands::push::normalize_remote_url(remote).ok_or_else(|| {
                oak_core::OakError::InvalidArgument("remote URL cannot be empty".to_string())
            })?,
            "argument",
        )),
        None => commands::push::env_remote_override().map(|remote| (remote, "env")),
    };
    let (remote, source) = commands::auth_status::resolve_remote(explicit, cwd);
    let status = rt.block_on(commands::auth_status::status(&remote, &source, cwd))?;
    if json {
        output::print_json(&status)
    } else {
        commands::auth_status::print_human(&status);
        Ok(())
    }
}

pub(crate) fn open(cwd: &Path, args: OpenArgs) -> oak_core::Result<()> {
    let OpenArgs { print, json, page } = args;

    let page = page.as_deref();
    if json {
        commands::open::run_json(cwd, page)
    } else if print {
        commands::open::run_print(cwd, page)
    } else {
        commands::open::run(cwd, page)
    }
}

pub(crate) fn feedback(cwd: &Path, rt: &Runtime, args: FeedbackArgs) -> oak_core::Result<()> {
    let FeedbackArgs {
        message,
        file,
        email,
        name,
        title,
        remote,
        json,
    } = args;
    rt.block_on(commands::feedback::run(
        cwd,
        commands::feedback::FeedbackOptions {
            message,
            file,
            email,
            name,
            title,
            remote,
            json,
        },
    ))
}

pub(crate) fn completions(args: CompletionsArgs) -> oak_core::Result<()> {
    let CompletionsArgs { shell, install } = args;
    match (install, shell) {
        (true, shell) => commands::completions::install(shell, completion_script),
        (false, Some(shell)) => {
            output::print_raw(&completion_script(shell));
            Ok(())
        }
        (false, None) => unreachable!("clap requires SHELL without --install"),
    }
}

pub(crate) fn skill(cwd: &Path, args: SkillArgs) -> oak_core::Result<()> {
    let SkillArgs { action } = args;
    match action {
        SkillCommands::Install { global, json } => commands::skill::install(global, json, cwd),
        SkillCommands::Status { json } => commands::skill::status(json, cwd),
        SkillCommands::Show { file } => commands::skill::show(file.as_deref()),
    }
}

/// The completion script for `shell`. It registers `oak` itself as the
/// completer (clap_complete's dynamic engine, run with `COMPLETE=<shell>`), so
/// values such as org and repo names can come from the server; see
/// [`completion_command`]. Rendered to a buffer and emitted through the
/// broken-pipe-safe funnel.
pub(crate) fn completion_script(shell: clap_complete::Shell) -> String {
    let shells = completion_shells();
    let Some(completer) = shells.completer(&shell.to_string()) else {
        return String::new();
    };
    let mut script = Vec::new();
    // Writing to a Vec cannot fail.
    let _ = completer.write_registration(COMPLETE_VAR, "oak", "oak", "oak", &mut script);
    let mut script = String::from_utf8_lossy(&script).into_owned();
    if shell == clap_complete::Shell::Zsh {
        // Loaded from $fpath, this file becomes the body of `_oak`, which
        // the first Tab runs: it only defines the completer, so call it too.
        script.push_str(
            "\nif [ \"$funcstack[1]\" = \"_oak\" ]; then\n    _clap_dynamic_completer_oak \"$@\"\nfi\n",
        );
    }
    script
}

/// The shells `oak` completes for: clap_complete's own, each wrapped in
/// [`ValuesFirst`].
pub(crate) fn completion_shells() -> clap_complete::env::Shells<'static> {
    use clap_complete::env::{Bash, Elvish, EnvCompleter, Fish, Powershell, Zsh};
    const SHELLS: &[&dyn EnvCompleter] = &[
        &ValuesFirst(&Bash),
        &ValuesFirst(&Elvish),
        &ValuesFirst(&Fish),
        &ValuesFirst(&Powershell),
        &ValuesFirst(&Zsh),
    ];
    clap_complete::env::Shells(SHELLS)
}

/// A shell adapter that leaves flags out when there is anything else to
/// offer. clap's engine lists every flag beside the values on an empty word,
/// so `oak clone <Tab>` would bury the orgs under a dozen flags; with this,
/// flags show once a `-` is typed (or when nothing else fits).
struct ValuesFirst(&'static dyn clap_complete::env::EnvCompleter);

impl clap_complete::env::EnvCompleter for ValuesFirst {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn is(&self, name: &str) -> bool {
        self.0.is(name)
    }
    fn write_registration(
        &self,
        var: &str,
        name: &str,
        bin: &str,
        completer: &str,
        buf: &mut dyn std::io::Write,
    ) -> std::io::Result<()> {
        self.0.write_registration(var, name, bin, completer, buf)
    }
    fn write_complete(
        &self,
        cmd: &mut clap::Command,
        args: Vec<std::ffi::OsString>,
        current_dir: Option<&std::path::Path>,
        buf: &mut dyn std::io::Write,
    ) -> std::io::Result<()> {
        let mut out = Vec::new();
        self.0.write_complete(cmd, args, current_dir, &mut out)?;
        // Every adapter separates entries with `_CLAP_IFS` when the script
        // sets it, else a newline, and starts each entry with its value.
        let sep = std::env::var("_CLAP_IFS").unwrap_or_else(|_| "\n".to_string());
        let out = String::from_utf8_lossy(&out);
        buf.write_all(drop_flags_beside_values(&out, &sep).as_bytes())
    }
}

/// `entries` (joined by `sep`) without the ones starting with `-`, unless
/// those are all there is.
fn drop_flags_beside_values(entries: &str, sep: &str) -> String {
    let is_flag = |entry: &&str| entry.starts_with('-');
    let parts: Vec<&str> = entries.split(sep).collect();
    if !parts.iter().any(|e| !e.is_empty() && !is_flag(e)) {
        return entries.to_string();
    }
    parts
        .into_iter()
        .filter(|e| !is_flag(e))
        .collect::<Vec<_>>()
        .join(sep)
}

/// The variable the shell scripts set when they ask `oak` for completions.
pub(crate) const COMPLETE_VAR: &str = "COMPLETE";

/// The command tree Tab completion walks: [`Cli`] with server-backed
/// completers on every argument named `ORG/REPO`, `OWNER/NAME` or `ORG`.
/// Matching on the value name keeps the completers out of the argument
/// definitions and covers new arguments that use the same names.
pub(crate) fn completion_command() -> clap::Command {
    use clap::CommandFactory;
    attach_name_completers(Cli::command())
}

fn attach_name_completers(cmd: clap::Command) -> clap::Command {
    use clap_complete::engine::ArgValueCompleter;
    cmd.mut_args(|arg| {
        let names: Vec<String> = arg
            .get_value_names()
            .unwrap_or_default()
            .iter()
            .map(|n| n.to_string())
            .collect();
        match names.as_slice() {
            [n] if n == "ORG/REPO" || n == "OWNER/NAME" => {
                arg.add(ArgValueCompleter::new(complete_repo))
            }
            [n] if n == "ORG" => arg.add(ArgValueCompleter::new(complete_org)),
            _ => arg,
        }
    })
    .mut_subcommands(attach_name_completers)
}

fn complete_repo(current: &std::ffi::OsStr) -> Vec<clap_complete::CompletionCandidate> {
    name_candidates(current, commands::name_completion::repo_candidates)
}

fn complete_org(current: &std::ffi::OsStr) -> Vec<clap_complete::CompletionCandidate> {
    name_candidates(current, commands::name_completion::org_candidates)
}

fn name_candidates(
    current: &std::ffi::OsStr,
    pick: fn(
        &str,
        &[commands::name_completion::RepoName],
    ) -> Vec<commands::name_completion::Candidate>,
) -> Vec<clap_complete::CompletionCandidate> {
    let Some(current) = current.to_str() else {
        return Vec::new();
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let repos = commands::name_completion::visible_repos(&cwd);
    pick(current, &repos)
        .into_iter()
        .map(|c| clap_complete::CompletionCandidate::new(c.value).help(c.help.map(Into::into)))
        .collect()
}

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[test]
    fn flags_drop_out_beside_values_only() {
        assert_eq!(
            drop_flags_beside_values("oak/\n--json\nzach/\n", "\n"),
            "oak/\nzach/\n"
        );
        assert_eq!(
            drop_flags_beside_values("--json\n--help\n", "\n"),
            "--json\n--help\n"
        );
        assert_eq!(
            drop_flags_beside_values("a\u{b}--x\u{b}b", "\u{b}"),
            "a\u{b}b"
        );
        assert_eq!(drop_flags_beside_values("", "\n"), "");
    }

    /// Every argument that takes an org or repo name gets a completer.
    #[test]
    fn name_arguments_get_completers() {
        use clap_complete::engine::ArgValueCompleter;
        let mut cmd = completion_command();
        cmd.build();
        let mut named = 0;
        fn walk(cmd: &clap::Command, named: &mut usize) {
            for arg in cmd.get_arguments() {
                let takes_name = arg.get_value_names().is_some_and(|names| {
                    matches!(
                        names
                            .iter()
                            .map(|n| n.as_str())
                            .collect::<Vec<_>>()
                            .as_slice(),
                        ["ORG/REPO"] | ["OWNER/NAME"] | ["ORG"]
                    )
                });
                assert_eq!(
                    takes_name,
                    arg.get::<ArgValueCompleter>().is_some(),
                    "{} {}",
                    cmd.get_name(),
                    arg.get_id()
                );
                *named += usize::from(takes_name);
            }
            for sub in cmd.get_subcommands() {
                walk(sub, named);
            }
        }
        walk(&cmd, &mut named);
        assert!(named > 10, "only {named} name arguments found");
        let clone = cmd.find_subcommand("clone").unwrap();
        let name = clone
            .get_arguments()
            .find(|a| a.get_id() == "name")
            .unwrap();
        assert!(name.get::<ArgValueCompleter>().is_some());
    }
}
