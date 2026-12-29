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
            done => done,
        })
    }
}

pub(crate) fn fetch(cwd: &Path, rt: &Runtime, args: FetchArgs) -> oak_core::Result<()> {
    let FetchArgs { remote, json } = args;

    let before = json.then(|| {
        output::route_narration_to_stderr();
        observed_branch_head(cwd, "main")
    });
    match (
        rt.block_on(commands::fetch::run(cwd, remote.as_deref())),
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
