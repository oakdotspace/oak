//! The working tree: commit, status, diff, restore, reset, conflicts.

use super::*;

pub(crate) fn commit(cwd: &Path, args: CommitArgs) -> oak_core::Result<()> {
    let CommitArgs {
        paths,
        json,
        message,
        no_verify,
        allow_decrypt,
        push,
        quiet,
    } = args;

    if message.is_some() {
        Err(oak_core::OakError::InvalidArgument(commit_message_refusal(
            cwd,
            "oak commit does not take a message.",
            "",
        )))
    } else if commit_positional_looks_like_message(cwd, &paths) {
        Err(oak_core::OakError::InvalidArgument(commit_message_refusal(
            cwd,
            "oak commit takes path filters, not a message.",
            " Use `oak commit -- <path>` for a deleted path that no longer exists.",
        )))
    } else {
        commands::commit::run_with_options(
            cwd,
            commands::commit::CommitOptions {
                no_verify,
                allow_decrypt,
                paths,
                push,
                json,
                quiet,
            },
        )
    }
}

pub(crate) fn status(cwd: &Path, args: StatusArgs) -> oak_core::Result<()> {
    let StatusArgs {
        json,
        compact,
        porcelain,
        short,
        reconcile,
    } = args;

    if json && reconcile {
        // Reconcile first (its narration goes to stderr), then print
        // the one status document, which reflects the result.
        output::route_narration_to_stderr();
        oak_cli::resolve::resolve(cwd)
            .and_then(|_| commands::status::run(cwd, true))
            .and_then(|()| commands::status::run_json(cwd, compact))
    } else if json {
        commands::status::run_json(cwd, compact)
    } else if porcelain || short {
        commands::status::run_porcelain(cwd)
    } else {
        commands::status::run(cwd, reconcile)
    }
}

pub(crate) fn diff(cwd: &Path, rt: &Runtime, args: DiffArgs) -> oak_core::Result<()> {
    let DiffArgs {
        paths,
        against,
        mode,
        json,
        changed_files_limit,
        changed_files_offset,
        hunks,
        max_bytes,
        print,
        stat,
        name_only,
        branch,
        exit_code,
        unified,
        word_diff,
        text,
        check,
        line_numbers,
        remote,
    } = args;

    if line_numbers && !(print || hunks) {
        Err(oak_core::OakError::InvalidArgument(
            "--line-numbers requires --print or --json --hunks".to_string(),
        ))
    } else if remote {
        if !(json || print) {
            Err(oak_core::OakError::InvalidArgument(
                "`oak diff --remote OLD NEW` requires --json or --print".to_string(),
            ))
        } else {
            let options = commands::review::DiffJsonOptions {
                changed_files_limit,
                changed_files_offset,
                hunks: hunks || print,
                max_bytes,
                context: unified.unwrap_or(oak_core::DEFAULT_CONTEXT_LINES),
                force_text: text,
                line_numbers,
            };
            match rt.block_on(commands::review::remote_endpoint_diff(
                cwd,
                &paths,
                positionals_after_double_dash(),
                json,
                options,
            )) {
                Ok(true) if exit_code => {
                    output::set_exit_status(1);
                    Ok(())
                }
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            }
        }
    } else {
        let request = commands::diff::DiffRequest {
            args: paths,
            forced_path_count: positionals_after_double_dash(),
            json,
            json_options: commands::review::DiffJsonOptions {
                changed_files_limit,
                changed_files_offset,
                hunks,
                max_bytes,
                context: unified.unwrap_or(oak_core::DEFAULT_CONTEXT_LINES),
                force_text: text,
                line_numbers,
            },
            print,
            stat,
            name_only,
            branch,
            against,
            mode,
            unified,
            word_diff,
            force_text: text,
            check,
            line_numbers,
        };
        // `--exit-code`: report "differences exist" as exit 1 without
        // making callers parse any output, matching git's convention.
        // `--check` repurposes the flag as "problems found" (also exit 1).
        let checked_exit = exit_code || request.check;
        match commands::diff::dispatch(cwd, request) {
            // Checked exit: report any recorded stdout loss first.
            Ok(true) if checked_exit => {
                output::set_exit_status(1);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn restore(cwd: &Path, args: RestoreArgs) -> oak_core::Result<()> {
    let RestoreArgs {
        paths,
        source,
        force,
        json,
    } = args;

    if json && !force {
        Err(oak_core::OakError::InvalidArgument(
            "`oak restore --json` cannot prompt for confirmation; pass --force".to_string(),
        ))
    } else {
        if json {
            output::route_narration_to_stderr();
        }
        commands::restore::run_reporting(cwd, &paths, source.as_deref(), force).and_then(
            |outcome| {
                if json {
                    print_receipt("restore", discard_receipt(&outcome))
                } else {
                    Ok(())
                }
            },
        )
    }
}

pub(crate) fn reset(cwd: &Path, args: ResetArgs) -> oak_core::Result<()> {
    let ResetArgs { path, force, json } = args;

    if json && !force {
        Err(oak_core::OakError::InvalidArgument(
            "`oak reset --json` cannot prompt for confirmation; pass --force".to_string(),
        ))
    } else {
        if json {
            output::route_narration_to_stderr();
        }
        commands::reset::run_reporting(cwd, path.as_deref(), force).and_then(|outcome| {
            if json {
                print_receipt("reset", discard_receipt(&outcome))
            } else {
                Ok(())
            }
        })
    }
}

pub(crate) fn undo(cwd: &Path, args: UndoArgs) -> oak_core::Result<()> {
    let UndoArgs {
        paths,
        to,
        list,
        save,
        clear,
        json,
    } = args;
    if json {
        output::route_narration_to_stderr();
    }
    if list {
        let saves = commands::undo::list(cwd)?;
        if json {
            return print_receipt("undo_list", serde_json::json!({ "saves": saves }));
        }
        commands::undo::print_list(&saves);
        return Ok(());
    }
    if save {
        let id = commands::undo::save(cwd)?;
        if json {
            let facts = serde_json::json!({ "saved": id.is_some(), "id": id });
            return print_receipt("undo_save", facts);
        }
        match id {
            Some(id) => output::success(&format!("Save {id}")),
            None => output::info("Nothing new to save"),
        }
        return Ok(());
    }
    if clear {
        let count = commands::undo::clear(cwd)?;
        if json {
            return print_receipt("undo_clear", serde_json::json!({ "deleted_saves": count }));
        }
        output::success(&format!("Deleted {count} save(s)"));
        return Ok(());
    }

    let undone = commands::undo::run(cwd, &paths, to)?;
    if json {
        return print_receipt("undo", undo_receipt(&undone));
    }
    let Some(save) = &undone.to else {
        return Ok(());
    };
    for path in &undone.restored {
        output::print_line(&format!("  restored:  {path}"));
    }
    for path in &undone.deleted {
        output::print_line(&format!("  deleted:   {path}"));
    }
    for path in &undone.left_alone {
        output::warning(&format!("{path} isn't in the save, so undo left it alone"));
    }
    output::success(&format!("Back to save {}, made {}", save.id, save.made()));
    if let Some(from) = undone.from {
        output::info(&format!("To undo this: `oak undo --to {from}`"));
    }
    Ok(())
}

fn undo_receipt(undone: &commands::undo::Undone) -> serde_json::Value {
    let bounded = |paths: &[String]| paths[..paths.len().min(DISCARD_RECEIPT_PATH_LIMIT)].to_vec();
    let mut next = vec![oak_cli::contract::NextCommand::StatusJsonCompact.render()];
    next.extend(
        undone
            .from
            .map(|from| format!("oak undo --to {from} --json")),
    );
    serde_json::json!({
        "changed": undone.to.is_some(),
        "save": undone.to,
        "previous_state_save_id": undone.from,
        "branch": undone.branch,
        "restored_count": undone.restored.len(),
        "deleted_count": undone.deleted.len(),
        "restored": bounded(&undone.restored),
        "deleted": bounded(&undone.deleted),
        "left_alone": bounded(&undone.left_alone),
        "paths_truncated": undone.restored.len() > DISCARD_RECEIPT_PATH_LIMIT
            || undone.deleted.len() > DISCARD_RECEIPT_PATH_LIMIT,
        "recommended_next_commands": next,
    })
}

pub(crate) fn conflict(cwd: &Path, args: ConflictArgs) -> oak_core::Result<()> {
    let ConflictArgs { action } = args;
    match action {
        ConflictCommands::Status { json } => {
            if json {
                commands::conflict::status_checkout(cwd)
            } else {
                commands::conflict::status_checkout_human(cwd)
            }
        }
        ConflictCommands::Show { json } => {
            if json {
                commands::conflict::show_checkout(cwd)
            } else {
                commands::conflict::show_checkout_human(cwd)
            }
        }
        ConflictCommands::Resolved { paths, json } => {
            commands::conflict::resolved_checkout(cwd, &paths, json)
        }
        ConflictCommands::Take {
            path,
            ours,
            theirs,
            json,
        } => {
            let side = match (ours, theirs) {
                (true, false) => Some(commands::conflict::TakeSide::Ours),
                (false, true) => Some(commands::conflict::TakeSide::Theirs),
                _ => None,
            };
            match side {
                Some(side) if json => commands::conflict::take_checkout_json(cwd, &path, side),
                Some(side) => commands::conflict::take_checkout(cwd, &path, side),
                None => Err(oak_core::OakError::InvalidArgument(
                    "`oak conflict take` requires exactly one of --ours or --theirs".to_string(),
                )),
            }
        }
    }
}

pub(crate) fn sparse(
    cwd: &Path,
    rt: &Runtime,
    json_mode: bool,
    args: SparseArgs,
) -> oak_core::Result<()> {
    let SparseArgs { action, json } = args;

    use commands::sparse::SparseAction;
    let action = match action {
        None => SparseAction::List { json },
        Some(SparseCommands::List { json: sub }) => SparseAction::List { json: json || sub },
        Some(SparseCommands::Set { paths, .. }) => SparseAction::Set { paths },
        Some(SparseCommands::Add { paths, .. }) => SparseAction::Add { paths },
        Some(SparseCommands::Remove { paths, .. }) => SparseAction::Remove { paths },
        Some(SparseCommands::Disable { .. }) => SparseAction::Disable,
    };
    // `--json` on the subcommand or on `oak sparse` itself; decided
    // once for the invocation.
    let json = json_mode;
    // A view is this server's sparse checkout: act on it.
    if commands::view::is_view_checkout(cwd) {
        use commands::view::ViewAction;
        let split = |paths: Vec<String>| -> Vec<String> {
            paths
                .iter()
                .flat_map(|p| p.split(','))
                .filter(|p| !p.trim().is_empty())
                .map(str::to_string)
                .collect()
        };
        let (action, json) = match action {
            SparseAction::List { json } => (ViewAction::Show, json),
            SparseAction::Add { paths } => (
                ViewAction::Add {
                    paths: split(paths),
                },
                json,
            ),
            SparseAction::Remove { paths } => (
                ViewAction::Remove {
                    paths: split(paths),
                },
                json,
            ),
            SparseAction::Set { paths } => (ViewAction::Set { paths }, json),
            SparseAction::Disable => {
                return Err(oak_core::OakError::InvalidArgument(
                    "this is a partial checkout from the server: add directories with \
                             `oak sparse add`, or `oak clone` the repo without --path for a \
                             full checkout"
                        .to_string(),
                ))
            }
        };
        return commands::view::run(cwd, rt, action, json);
    }
    if json && !matches!(action, SparseAction::List { .. }) {
        // A change to the cone: narrate on stderr, then report the
        // cone as stored — the same document `oak sparse list --json`
        // prints.
        output::route_narration_to_stderr();
        commands::sparse::run(cwd, action)?;
        return commands::sparse::run(cwd, SparseAction::List { json: true });
    }
    commands::sparse::run(cwd, action)
}

/// Usage-error text for `oak commit -m`/message-like positionals (fb-98).
/// Leads with the inline `oak desc "..."` form and says when the current
/// branch already carries a description (so `oak desc` would replace it).
/// The description probe is best-effort and strictly read-only.
pub(crate) fn commit_message_refusal(cwd: &std::path::Path, lead: &str, tail: &str) -> String {
    let existing = if current_branch_has_description(cwd) {
        " This branch already has a description; `oak desc` replaces it."
    } else {
        ""
    };
    format!(
        "{lead} Oak commits are messageless; write the branch narrative with `oak desc \"<summary>\"` (or `oak desc --file <file>`) before finishing.{existing}{tail}"
    )
}

pub(crate) fn commit_positional_looks_like_message(
    cwd: &std::path::Path,
    paths: &[PathBuf],
) -> bool {
    if positionals_after_double_dash().is_some() || paths.len() != 1 {
        return false;
    }
    let arg = paths[0].as_os_str().to_string_lossy();
    !cwd.join(&paths[0]).exists() && arg.chars().any(char::is_whitespace)
}

/// The receipt body of `oak reset|restore --json`: what the command itself
/// reverted and deleted (nothing, when there was nothing to do), not the
/// arguments it was given.
pub(crate) fn discard_receipt(outcome: &commands::restore::DiscardOutcome) -> serde_json::Value {
    let bounded = |paths: &[String]| -> Vec<String> {
        paths
            .iter()
            .take(DISCARD_RECEIPT_PATH_LIMIT)
            .cloned()
            .collect()
    };
    serde_json::json!({
        "changed": !(outcome.reverted.is_empty() && outcome.deleted.is_empty()),
        "reverted_count": outcome.reverted.len(),
        "deleted_count": outcome.deleted.len(),
        "reverted": bounded(&outcome.reverted),
        "deleted": bounded(&outcome.deleted),
        "paths_truncated": outcome.reverted.len() > DISCARD_RECEIPT_PATH_LIMIT
            || outcome.deleted.len() > DISCARD_RECEIPT_PATH_LIMIT,
        "recommended_next_commands": [
            oak_cli::contract::NextCommand::StatusJsonCompact.render()
        ],
    })
}
