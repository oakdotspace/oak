//! Moving commits: push, pull, fetch.

use super::*;

pub(crate) fn push(cwd: &Path, rt: &Runtime, args: PushArgs) -> oak_core::Result<()> {
    let PushArgs {
        remote,
        force,
        repo,
        json,
        plan,
    } = args;

    if repo.is_none() && remote.is_none() {
        if let Some(git) = commands::git_remote::of(cwd) {
            if plan {
                return commands::git_remote::refuse(
                    cwd,
                    "`oak diff --branch` shows what a push sends",
                );
            }
            let receipt = git.push(force)?;
            if json {
                return output::print_json(&receipt);
            }
            commands::git_remote::report_push(&receipt);
            return Ok(());
        }
    }
    if plan {
        rt.block_on(commands::push::plan_json(
            cwd,
            remote.as_deref(),
            force,
            repo.as_deref(),
        ))
    } else if json {
        rt.block_on(commands::push::run_json(
            cwd,
            remote.as_deref(),
            force,
            repo.as_deref(),
        ))
    } else {
        let asked = commands::others::before_push(cwd, remote.as_deref());
        rt.block_on(commands::push::run_with_merge_check(
            cwd,
            remote.as_deref(),
            force,
            repo.as_deref(),
        ))?;
        commands::others::after_push(cwd, asked);
        Ok(())
    }
}

pub(crate) fn pull(cwd: &Path, rt: &Runtime, args: PullArgs) -> oak_core::Result<()> {
    let PullArgs {
        remote,
        force,
        r#continue,
        abort,
        json,
        branch_only,
        allow_markers,
    } = args;

    let options = commands::pull::PullOptions {
        force,
        branch_only,
        allow_markers,
    };
    if json && abort {
        rt.block_on(commands::pull::run_abort_json(cwd))
    } else if json && r#continue {
        rt.block_on(commands::pull::run_continue_json(cwd, allow_markers))
    } else if abort || r#continue {
        rt.block_on(commands::pull::run_with_options(
            cwd,
            remote.as_deref(),
            options,
            r#continue,
            abort,
        ))
    } else {
        if json {
            output::route_narration_to_stderr();
        }
        if let Some(git) = remote
            .is_none()
            .then(|| commands::git_remote::of(cwd))
            .flatten()
        {
            let receipt = rt.block_on(git.pull())?;
            if json {
                return output::print_json(&receipt);
            }
            commands::git_remote::report_pull(&receipt);
            return Ok(());
        }
        let pull = || {
            if json {
                rt.block_on(commands::pull::run_json(cwd, remote.as_deref(), options))
            } else {
                rt.block_on(commands::pull::run_with_options(
                    cwd,
                    remote.as_deref(),
                    options,
                    false,
                    false,
                ))
            }
        };
        commands::crypt::before_pull(rt, cwd, false).and_then(|()| match pull() {
            // It met an encrypted path it holds no key to, and
            // stopped before changing anything.
            Err(oak_core::OakError::EncryptedPathLocked { .. }) => {
                commands::crypt::before_pull(rt, cwd, true).and_then(|()| pull())
            }
            // The server may have stopped serving the checkout as it is.
            Err(error) if may_be_stale(&error) => {
                match commands::view::renew(rt, cwd, remote.as_deref()) {
                    Ok(true) => {
                        output::info(
                        "Which folders you can read has changed, so this checkout was made again.",
                    );
                        pull()
                    }
                    Err(why @ oak_core::OakError::DirtyWorkingTree(_)) => Err(why),
                    _ => Err(error),
                }
            }
            done => done,
        })
    }
}

/// Is this how a pull fails in a checkout that a new path rule made stale?
fn may_be_stale(error: &oak_core::OakError) -> bool {
    use oak_core::OakError as E;
    matches!(
        error,
        E::Server(_)
            | E::NoVerifiedCommonAncestor { .. }
            | E::IncompleteAncestry { .. }
            | E::IncompleteCommitData { .. }
            | E::IncompleteManifestData { .. }
            | E::CommitNotFound(_)
            | E::ManifestNotFound(_)
    )
}

pub(crate) fn fetch(cwd: &Path, rt: &Runtime, args: FetchArgs) -> oak_core::Result<()> {
    let FetchArgs { remote, json } = args;

    let before = json.then(|| {
        output::route_narration_to_stderr();
        observed_branch_head(cwd, "main")
    });
    let git = remote
        .is_none()
        .then(|| commands::git_remote::of(cwd))
        .flatten();
    match (
        match git {
            Some(git) => git.fetch().map(|_| ()),
            None => rt.block_on(commands::fetch::run(cwd, remote.as_deref())),
        },
        before,
    ) {
        (Ok(()), Some(head_before)) => {
            let head_after = observed_branch_head(cwd, "main");
            let (checkout_branch, _) = observed_branch_and_head(cwd);
            print_receipt(
                "fetch",
                serde_json::json!({
                    "branch": "main",
                    "updated": head_before != head_after,
                    "head_before": head_before,
                    "head_after": head_after,
                    "checkout_branch": checkout_branch,
                    "recommended_next_commands": [
                        oak_cli::contract::NextCommand::StatusJsonCompact.render()
                    ],
                }),
            )
        }
        (outcome, _) => outcome,
    }
}
