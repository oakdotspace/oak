//! Branches: switch, describe, review, finish, merge, close.

use super::*;
use commands::switch::FetchCopies;

pub(crate) fn switch(cwd: &Path, args: SwitchArgs) -> oak_core::Result<()> {
    let SwitchArgs {
        name,
        create,
        clean,
        discard,
        detach,
        // fb-116: `--remote` is an explicit spelling of the default
        // resolution (local branch, else fetched from the remote).
        remote: _,
        json,
    } = args;

    let before = json.then(|| {
        output::route_narration_to_stderr();
        observed_branch_and_head(cwd)
    });
    let switched = if json && name.is_none() && !create {
        Err(oak_core::OakError::InvalidArgument(
                    "`oak switch --json` needs a branch name (or -c): the interactive picker cannot run under --json"
                        .to_string(),
                ))
    } else if create {
        if detach {
            Err(oak_core::OakError::Io(std::io::Error::other(
                "switch -c cannot be combined with --detach",
            )))
        } else {
            let policy = commands::switch::WorktreePolicy::from_clean_flag(clean || discard);
            match name {
                Some(name) => commands::switch::create(cwd, &name, policy),
                None => commands::switch::fresh(cwd, policy),
            }
            .map(|_created| ())
        }
    } else if discard {
        Err(oak_core::OakError::Io(std::io::Error::other(
                    "switch --discard requires -c; use `oak switch NAME --clean` to require a clean switch to an existing branch",
                )))
    } else {
        let policy = commands::switch::WorktreePolicy::from_clean_flag(clean);
        commands::switch::run_with_policy(cwd, name.as_deref(), detach, policy)
    };
    match (switched, before) {
        (Ok(()), Some((previous_branch, previous_head))) => {
            let (branch, head) = observed_branch_and_head(cwd);
            print_receipt(
                "switch",
                serde_json::json!({
                    "branch": branch,
                    "head": head,
                    "previous_branch": previous_branch,
                    "previous_head": previous_head,
                    "recommended_next_commands": [
                        oak_cli::contract::NextCommand::StatusJsonCompact.render()
                    ],
                }),
            )
        }
        (outcome, _) => outcome,
    }
}

pub(crate) fn branch(cwd: &Path, rt: &Runtime, args: BranchArgs) -> oak_core::Result<()> {
    let BranchArgs {
        json,
        show_current,
        action,
    } = args;

    if show_current {
        if json || action.is_some() {
            Err(oak_core::OakError::InvalidArgument(
                "`oak branch --show-current` cannot be combined with --json or branch subcommands"
                    .to_string(),
            ))
        } else {
            commands::branch::show_current_branch(cwd)
        }
    } else {
        match action {
            None => {
                if json {
                    commands::branch::list_branches_json(cwd, None)
                } else {
                    commands::branch::list_branches(cwd, None)
                }
            }
            Some(BranchCommands::List {
                json: list_json,
                remote,
                status,
                limit,
                after,
                all,
                ready,
            }) => {
                if remote || ready {
                    // `--remote` implies `--json` (see `imply_json`).
                    rt.block_on(commands::branch::list_remote_branches_json(
                        cwd,
                        status.as_deref(),
                        commands::branch::RemoteListPage {
                            limit: if all {
                                None
                            } else {
                                Some(limit.unwrap_or(1000))
                            },
                            after,
                        },
                        ready,
                    ))
                } else if json || list_json {
                    commands::branch::list_branches_json(cwd, status.as_deref())
                } else {
                    commands::branch::list_branches(cwd, status.as_deref())
                }
            }
            Some(BranchCommands::Show {
                name,
                json: show_json,
                remote,
            }) => {
                let name = match name {
                    Some(name) => name,
                    None => commands::branch::current_name(cwd)?,
                };
                if remote {
                    // `--remote` implies `--json` (see `imply_json`).
                    rt.block_on(commands::branch::show_remote_branch_json(cwd, &name))
                } else if json || show_json {
                    commands::branch::show_branch_json(cwd, &name)
                } else {
                    commands::branch::show_branch(cwd, &name)
                }
            }
            Some(BranchCommands::Diff {
                name,
                against,
                diff_mode,
                changed_files_limit,
                changed_files_offset,
                json: diff_json,
                hunks,
                max_bytes,
                unified,
                text,
                line_numbers,
                paths,
            }) => match commands::review::DiffMode::parse(&diff_mode) {
                Err(err) => Err(err),
                Ok(_)
                    if !hunks
                        && (max_bytes.is_some() || unified.is_some() || text || line_numbers) =>
                {
                    Err(oak_core::OakError::InvalidArgument(
                        "--max-bytes, -U/--unified, -a/--text and --line-numbers require --hunks"
                            .to_string(),
                    ))
                }
                Ok(diff_mode) => {
                    commands::switch::make_branch_local(cwd, &name, FetchCopies::Untouched)?;
                    let options = commands::review::DiffJsonOptions {
                        changed_files_limit,
                        changed_files_offset,
                        hunks,
                        max_bytes,
                        context: unified.unwrap_or(oak_core::DEFAULT_CONTEXT_LINES),
                        force_text: text,
                        line_numbers,
                    };
                    if json || diff_json {
                        commands::review::branch_diff_json(
                            cwd, &name, &against, diff_mode, &paths, options,
                        )
                    } else {
                        // Human-readable branch diff: same endpoint
                        // presentation `oak diff <branch>` uses —
                        // stat table on a pipe, browser on a TTY.
                        commands::diff::branch_diff_human(cwd, &name, &against, diff_mode, &paths)
                            .map(|_| ())
                    }
                }
            },
            Some(BranchCommands::Review {
                name,
                merge_preview,
                changed_files_limit,
                changed_files_offset,
                json: _,
            }) => {
                commands::switch::make_branch_local(cwd, &name, FetchCopies::Untouched)?;
                // Output is JSON (see `imply_json`).
                commands::review::branch_review_json(
                    cwd,
                    &name,
                    merge_preview,
                    "main",
                    changed_files_limit,
                    changed_files_offset,
                )
            }
            Some(BranchCommands::Reopen {
                name,
                repo,
                remote,
                json: reopen_json,
            }) => {
                let in_checkout = repo.is_none();
                let target =
                    commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
                rt.block_on(commands::branch_close::reopen(
                    cwd,
                    target,
                    &name,
                    in_checkout,
                    json || reopen_json,
                ))
            }
            Some(BranchCommands::Rename { old_name, new_name }) => {
                if json {
                    Err(oak_core::OakError::InvalidArgument(
                        "`oak branch rename` does not support --json".to_string(),
                    ))
                } else {
                    commands::branch::rename_branch(cwd, &old_name, &new_name)
                }
            }
            Some(BranchCommands::Wait {
                name,
                timeout,
                on_main_move,
                json: wait_json,
            }) => rt.block_on(commands::branch_wait::run(
                cwd,
                commands::branch_wait::WaitArgs {
                    branch: name,
                    timeout,
                    on_main_move,
                    json: json || wait_json,
                },
            )),
            Some(BranchCommands::Triage {
                remote,
                against,
                status,
                analysis_depth,
                only,
                limit,
                json: _,
            }) => {
                // Output is JSON (see `imply_json`).
                commands::triage::run_branch_triage_command(
                    cwd,
                    rt,
                    remote,
                    &against,
                    status.as_deref(),
                    &analysis_depth,
                    only.as_deref(),
                    limit,
                )
            }
        }
    }
}

pub(crate) fn desc(cwd: &Path, rt: &Runtime, args: DescArgs) -> oak_core::Result<()> {
    let DescArgs {
        description,
        file,
        json,
        append,
        private,
    } = args;

    let retry_command = desc_retry_command(description.as_deref(), file.as_deref(), cwd);
    read_desc_input("oak desc", description, file).and_then(|description| {
        if let Some(path) = private {
            rt.block_on(commands::branch::set_note_current_branch(
                cwd,
                &path,
                &description,
                json,
            ))
        } else if append {
            if json {
                rt.block_on(commands::branch::append_current_branch_json(
                    cwd,
                    &description,
                ))
                .and_then(|receipt| output::print_json(&receipt))
            } else {
                rt.block_on(commands::branch::append_current_branch(cwd, &description))
            }
        } else if json {
            rt.block_on(commands::branch::edit_current_branch_json(
                cwd,
                &description,
                retry_command,
            ))
            .and_then(|receipt| output::print_json(&receipt))
        } else {
            rt.block_on(commands::branch::edit_current_branch(cwd, &description))
        }
    })
}

pub(crate) fn finish(cwd: &Path, rt: &Runtime, args: FinishArgs) -> oak_core::Result<()> {
    let FinishArgs {
        desc,
        desc_file,
        keep_worktree,
        json,
    } = args;
    let description = match (&desc, &desc_file) {
        (None, None) => None,
        _ => Some(read_desc_input("oak finish", desc, desc_file)?),
    };
    let description = description.as_deref();
    if json {
        rt.block_on(commands::finish::run_json(cwd, description, keep_worktree))
            .and_then(|result| output::print_json(&result))
    } else {
        rt.block_on(commands::finish::run(cwd, description, keep_worktree))
    }
}

pub(crate) fn merge(cwd: &Path, rt: &Runtime, args: MergeArgs) -> oak_core::Result<()> {
    let MergeArgs {
        dry_run,
        offline,
        branch,
        json,
        force: _,
        wait,
    } = args;

    commands::git_remote::refuse(
        cwd,
        "Push the branch and merge its pull request there, then `oak pull`",
    )?;
    if dry_run {
        // `--dry-run` implies `--json` (see `imply_json`).
        debug_assert!(json);
        if wait.is_some() {
            Err(oak_core::OakError::InvalidArgument(
                "`oak merge --wait` cannot be combined with --dry-run".to_string(),
            ))
        } else {
            if let Some(name) = branch.as_deref().filter(|_| !offline) {
                commands::switch::make_branch_local(cwd, name, FetchCopies::Untouched)?;
            }
            commands::review::merge_preview_branch_json(cwd, branch.as_deref(), offline, rt)
        }
    } else {
        if let Some(name) = branch.as_deref() {
            commands::switch::make_branch_local(cwd, name, FetchCopies::Missing)?;
        }
        rt.block_on(commands::merge::run(cwd, branch.as_deref(), json))
    }
}

pub(crate) fn close(cwd: &Path, rt: &Runtime, args: CloseArgs) -> oak_core::Result<()> {
    match args {
        CloseArgs {
            names,
            remote,
            json,
            reason,
        } if names.len() > 1
            || names.iter().any(|arg| {
                commands::branch_close::looks_pinned(arg, |literal| {
                    commands::branch_close::local_branch_exists(cwd, literal)
                })
            }) =>
        {
            // fb-413: exact-head fenced, per-branch atomic close of one or
            // more remote branches.
            if !(remote && json) {
                Err(oak_core::OakError::InvalidArgument(
                    "closing several branches or BRANCH@HEAD targets requires --remote --json"
                        .to_string(),
                ))
            } else {
                match commands::branch_close::parse_targets(&names).and_then(|targets| {
                    let close_reason = reason
                        .as_deref()
                        .map(oak_core::CloseReason::parse)
                        .transpose()?;
                    Ok((targets, close_reason))
                }) {
                    Err(e) => Err(e),
                    Ok((targets, close_reason)) => {
                        match rt.block_on(commands::branch_close::close_many_remote_json(
                            cwd,
                            &targets,
                            close_reason,
                        )) {
                            Ok(code) => {
                                output::set_exit_status(code);
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
            }
        }
        CloseArgs {
            names,
            remote,
            json,
            reason,
        } => {
            // No name: the current branch of the checkout here. Not being in
            // a repository at all is its own failure (`repo_not_found`).
            let resolved: oak_core::Result<String> = match names.into_iter().next() {
                Some(name) => Ok(name),
                None => oak_cli::resolve::resolve(cwd)
                    .and_then(|ctx| ctx.open())
                    .and_then(|repo| repo.get_current_branch_name())
                    .and_then(|current| {
                        current.ok_or_else(|| {
                            oak_core::OakError::BranchNotFound(
                                "no branch name provided and no current branch set".to_string(),
                            )
                        })
                    }),
            };
            let (name, close_reason) = match resolved {
                Err(error) => (String::new(), Err(error)),
                Ok(name) => (
                    name,
                    match reason {
                        None => Ok(None),
                        Some(value) => oak_core::CloseReason::parse(&value).map(Some),
                    },
                ),
            };
            match close_reason {
                Err(e) => Err(e),
                Ok(close_reason) => {
                    if remote {
                        // `--remote` implies `--json` (see `imply_json`).
                        rt.block_on(commands::branch::close_remote_branch_json(
                            cwd,
                            &name,
                            close_reason,
                        ))
                    } else if json {
                        rt.block_on(commands::branch::close_branch_json(
                            cwd,
                            &name,
                            close_reason,
                        ))
                    } else {
                        rt.block_on(commands::branch::close_branch(cwd, &name, close_reason))
                    }
                }
            }
        }
    }
}

/// The exact command that re-sends the same description, or `None` when it
/// can't be replayed verbatim (stdin, or inline text too long to quote into a
/// command line). Never a placeholder: agents may run it literally. User text
/// always follows `--` (or is attached with `=`), so text that looks like a
/// flag (`--file=/etc/hosts`, `--help`) is replayed as the description, not
/// parsed as options.
pub(crate) fn desc_retry_command(
    inline: Option<&str>,
    file: Option<&str>,
    cwd: &std::path::Path,
) -> Option<String> {
    const MAX_INLINE_RETRY_BYTES: usize = 2048;
    if let Some(text) = inline {
        return (text.len() <= MAX_INLINE_RETRY_BYTES)
            .then(|| format!("oak desc --json -- {}", output::shell_quote(text)));
    }
    let file = file.filter(|file| *file != "-")?;
    let path = cwd.join(file);
    Some(format!(
        "oak desc --json --file={}",
        output::shell_quote(&commands::absolute_path_string(&path))
    ))
}

/// Inline descriptions are stored verbatim. Shells do not expand `\n` inside
/// ordinary quotes, so `oak desc "line one\nline two"` stores a literal
/// backslash-n that later lands in the squash-merge message (fb-177). Warn
/// (never rewrite) when the text has escape sequences but no real newline.
pub(crate) fn warn_literal_newline_escapes(command: &str, description: &str) {
    if description.contains("\\n") && !description.contains('\n') {
        output::warning(&format!(
            "{command} description contains literal `\\n` sequences and no real newlines; it is stored verbatim. \
             For multi-line text use `{command} --{flag} <file>` or $'...\\n...' shell quoting.",
            flag = if command == "oak finish" { "desc-file" } else { "file" },
        ));
    }
}

pub(crate) fn read_desc_input(
    command: &str,
    description: Option<String>,
    file: Option<String>,
) -> oak_core::Result<String> {
    match (description, file) {
        (Some(description), None) => {
            warn_literal_newline_escapes(command, &description);
            Ok(description)
        }
        (None, Some(file)) if file == "-" => {
            let mut description = String::new();
            std::io::stdin().read_to_string(&mut description)?;
            Ok(description)
        }
        (None, Some(file)) => std::fs::read_to_string(file).map_err(oak_core::OakError::Io),
        (None, None) => Err(oak_core::OakError::InvalidArgument(format!(
            "{command} needs a description: `{command} {}\"What this branch does\"`",
            if command == "oak finish" {
                "--desc "
            } else {
                ""
            },
        ))),
        (Some(_), Some(_)) => Err(oak_core::OakError::InvalidArgument(format!(
            "{command} accepts either a description or description file, not both"
        ))),
    }
}
