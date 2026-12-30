//! Reading history and state: log, blame, ls, cat, hash, agent, doctor.

use super::*;

pub(crate) fn log(cwd: &Path, rt: &Runtime, args: LogArgs) -> oak_core::Result<()> {
    let LogArgs {
        limit,
        verbose,
        oneline,
        json,
        paths,
        search,
        search_regex,
        remote,
        branch,
        from,
    } = args;

    if remote && oneline {
        rt.block_on(commands::log_remote::run_oneline(
            cwd,
            branch.as_deref(),
            from.as_deref(),
            limit,
        ))
    } else if remote {
        rt.block_on(commands::log_remote::run_json(
            cwd,
            branch.as_deref(),
            from.as_deref(),
            limit,
        ))
    } else if json {
        commands::log::run_json(
            cwd,
            limit,
            &paths,
            search.as_deref(),
            search_regex.as_deref(),
        )
    } else {
        commands::log::run(
            cwd,
            limit,
            verbose,
            oneline,
            &paths,
            search.as_deref(),
            search_regex.as_deref(),
        )
    }
}

pub(crate) fn show(cwd: &Path, args: ShowArgs) -> oak_core::Result<()> {
    let ShowArgs {
        revision,
        paths,
        stat,
        name_only,
        print,
        json,
        hunks,
        max_bytes,
        changed_files_limit,
        changed_files_offset,
        unified,
        text,
    } = args;
    commands::show::run(
        cwd,
        commands::show::Request {
            revision,
            paths,
            stat,
            name_only,
            print,
            json,
            json_options: commands::review::DiffJsonOptions {
                changed_files_limit,
                changed_files_offset,
                hunks,
                max_bytes,
                context: unified.unwrap_or(oak_core::DEFAULT_CONTEXT_LINES),
                force_text: text,
                line_numbers: false,
            },
        },
    )
}

pub(crate) fn blame(cwd: &Path, args: BlameArgs) -> oak_core::Result<()> {
    let BlameArgs {
        path,
        rev,
        lines,
        json,
    } = args;
    commands::blame::run(
        cwd,
        &commands::blame::Request {
            path: &path,
            rev: rev.as_deref(),
            lines,
            json,
        },
    )
}

pub(crate) fn ls(cwd: &Path, rt: &Runtime, args: LsArgs) -> oak_core::Result<()> {
    let LsArgs {
        path,
        remote,
        rev,
        max_entries,
        json,
    } = args;
    require_remote_flag("ls", remote).and_then(|()| {
        rt.block_on(commands::remote_read::ls_remote(
            cwd,
            &rev,
            &path,
            max_entries.max(1),
            json,
        ))
    })
}

pub(crate) fn cat(cwd: &Path, rt: &Runtime, args: CatArgs) -> oak_core::Result<()> {
    let CatArgs {
        path,
        remote,
        rev,
        max_bytes,
        json,
    } = args;
    match require_remote_flag("cat", remote).and_then(|()| {
        rt.block_on(commands::file::inspect_remote(
            cwd, &rev, &path, max_bytes, json,
        ))
    }) {
        Ok(true) => Ok(()),
        Ok(false) => {
            output::set_exit_status(1);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn hash(cwd: &Path) -> oak_core::Result<()> {
    commands::hash::run(cwd)
}

pub(crate) fn doctor(cwd: &Path, rt: &Runtime, args: DoctorArgs) -> oak_core::Result<()> {
    match args {
        DoctorArgs {
            action: None,
            repo,
            remote,
            verify,
            depth,
            max_chunks,
            max_bytes,
            json,
        } => (|| {
            let remote = hosting::remote_here_or_default(cwd, remote.as_deref())?;
            // clap requires --repo when no subcommand is given.
            let repo = repo.unwrap_or_default();
            rt.block_on(commands::integrity::doctor(
                &remote, &repo, verify, depth, max_chunks, max_bytes, json,
            ))
        })(),
        DoctorArgs {
            action: Some(action),
            ..
        } => run_doctor_subcommand(cwd, rt, action),
    }
}

pub(crate) fn environment(args: EnvironmentArgs) -> oak_core::Result<()> {
    let EnvironmentArgs { json } = args;
    commands::environment::run(json)
}

/// `oak doctor file|blob|compact`. A file check that finds a problem prints
/// its report and exits 1.
pub(crate) fn run_doctor_subcommand(
    cwd: &std::path::Path,
    rt: &tokio::runtime::Runtime,
    action: DoctorCommands,
) -> oak_core::Result<()> {
    let verdict = match action {
        DoctorCommands::Blob {
            hash,
            repo,
            remote,
            depth,
            branch,
            json,
        } => {
            let remote = hosting::remote_here_or_default(cwd, remote.as_deref())?;
            return rt.block_on(commands::integrity::blob_info_scoped(
                &remote,
                &repo,
                &hash,
                depth,
                branch.as_deref(),
                json,
            ));
        }
        DoctorCommands::Compact => return commands::maintenance::compact(cwd),
        DoctorCommands::File {
            at,
            path,
            max_bytes,
            json,
            remote,
            output: output_file,
        } => {
            if remote {
                rt.block_on(commands::file::inspect_remote(
                    cwd, &at, &path, max_bytes, json,
                ))
            } else {
                commands::file::inspect(cwd, &at, &path, max_bytes, output_file.as_deref(), json)
            }
        }
    };
    if !verdict? {
        output::set_exit_status(1);
    }
    Ok(())
}

/// `oak ls|cat` only read the remote for now; say so instead of
/// silently doing a remote read the caller didn't ask for.
pub(crate) fn require_remote_flag(command: &str, remote: bool) -> oak_core::Result<()> {
    if remote {
        Ok(())
    } else {
        Err(oak_core::OakError::InvalidArgument(format!(
            "`oak {command}` reads the remote: pass --remote (for the working tree, use your shell's {command})"
        )))
    }
}
