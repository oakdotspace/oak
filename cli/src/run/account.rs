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

/// The completion script for `shell`. Rendered to a buffer and emitted
/// through the broken-pipe-safe funnel: clap_complete writes stdout directly
/// and panics if the reader has gone away (e.g. `oak completions zsh | head`).
pub(crate) fn completion_script(shell: clap_complete::Shell) -> String {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    let bin_name = cmd.get_name().to_string();
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut cmd, bin_name, &mut script);
    String::from_utf8_lossy(&script).into_owned()
}
