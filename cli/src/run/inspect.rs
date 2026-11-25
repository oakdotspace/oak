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

    if remote {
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

pub(crate) fn agent(cwd: &Path, rt: &Runtime, args: AgentArgs) -> oak_core::Result<()> {
    let AgentArgs { action } = args;
    match action {
        AgentCommands::State {
            json: _,
            refresh,
            compact,
            publication_after,
        } => {
            // Output is JSON (see `imply_json`).
            rt.block_on(commands::status::run_agent_state_json(
                cwd,
                refresh,
                compact,
                publication_after.as_deref(),
            ))
        }
        AgentCommands::Publication { action } => match action {
            AgentPublicationCommands::Forget {
                operation_id,
                acknowledge_unknown,
                json,
            } => {
                if !acknowledge_unknown || !json {
                    Err(oak_core::OakError::InvalidArgument(
                        "`oak agent publication forget` requires --acknowledge-unknown --json"
                            .to_string(),
                    ))
                } else {
                    (|| -> oak_core::Result<()> {
                        let store = oak_cli::publication_state::store_for_work_tree(cwd)?;
                        let forgotten = store.forget(&operation_id)?;
                        output::print_json(&serde_json::json!({
                            "schema_version": 1,
                            "operation_id": forgotten.operation_id,
                            "forgotten": true,
                            "outcome": "unknown_acknowledged_by_user",
                            "remote_contacted": false,
                            "recommended_next_commands": ["oak agent state --json --compact"]
                        }))?;
                        Ok(())
                    })()
                }
            }
        },
    }
}

pub(crate) fn change(cwd: &Path, args: ChangeArgs) -> oak_core::Result<()> {
    let ChangeArgs { action } = args;
    match action {
        ChangeCommands::Capture { paths, json } => commands::change::capture(cwd, &paths, json),
        ChangeCommands::Export {
            capture_id,
            output,
            json,
        } => commands::change::export(cwd, &capture_id, &output, json),
    }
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
            let remote = remote_arg_or_env_or_default(remote.as_deref())?;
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

/// `oak doctor refs|tree|file|blob|compact`. A refs/tree/file check that
/// finds a problem prints its report and exits 1.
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
            let remote = remote_arg_or_env_or_default(remote.as_deref())?;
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
        DoctorCommands::Refs { max_branches, json } => {
            commands::refs::inspect(cwd, max_branches, json)
        }
        DoctorCommands::Tree {
            at,
            max_files,
            max_bytes,
            json,
        } => commands::tree::inspect(
            cwd,
            &at,
            oak_core::sqlite::tree_inspect::TreeInspectionLimits {
                max_files,
                max_bytes,
            },
            json,
        ),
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
