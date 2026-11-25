//! A repository on the server: marks, pages, access, groups, retention, encrypted paths.

use super::*;

pub(crate) fn repo(cwd: &Path, rt: &Runtime, args: RepoArgs) -> oak_core::Result<()> {
    match args {
        RepoArgs {
            action:
                RepoCommands::List {
                    org,
                    limit,
                    json,
                    remote,
                },
        } => (|| {
            let remote = remote_arg_or_env_or_default(remote.as_deref())?;
            let org = org
                .map(|org| {
                    let org = org.trim().to_string();
                    if org.is_empty()
                        || org
                            .chars()
                            .any(|c| c == '/' || c == '\\' || c.is_whitespace() || c.is_control())
                    {
                        Err(oak_core::OakError::InvalidArgument(format!(
                            "Expected an org slug for --org (e.g. `oak`), got '{org}'"
                        )))
                    } else {
                        Ok(org)
                    }
                })
                .transpose()?;
            if json {
                rt.block_on(commands::repo::list_json(
                    &remote,
                    org.as_deref(),
                    limit as usize,
                ))
                .and_then(|listing| output::print_json(&listing))
            } else {
                rt.block_on(commands::repo::list(
                    &remote,
                    org.as_deref(),
                    limit as usize,
                ))
            }
        })(),
        RepoArgs {
            action:
                RepoCommands::Visibility {
                    visibility,
                    repo,
                    json,
                    remote,
                },
        } => (|| {
            let remote = remote_arg_or_env(remote.as_deref())?;
            let result = rt.block_on(commands::repo_visibility::run(
                cwd,
                repo.as_deref(),
                remote.as_deref(),
                visibility,
            ))?;
            if json {
                output::print_json(&result)
            } else {
                commands::repo_visibility::print_human(&result);
                Ok(())
            }
        })(),
        RepoArgs {
            action:
                RepoCommands::Move {
                    source,
                    into,
                    owner_team,
                    dry_run,
                    no_wait,
                    json,
                    remote,
                },
        } => (|| {
            rt.block_on(commands::repo_move::move_repo(
                remote_arg_or_env_or_default(remote.as_deref())?,
                &source,
                &into,
                &owner_team,
                dry_run,
                !no_wait,
                json,
            ))
        })(),
        RepoArgs {
            action: RepoCommands::Adopt { into, json },
        } => rt.block_on(commands::repo_move::adopt(cwd, into, json)),
    }
}

pub(crate) fn mark(cwd: &Path, rt: &Runtime, args: MarkArgs) -> oak_core::Result<()> {
    let MarkArgs {
        action,
        repo,
        remote,
        json,
    } = args;

    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    use commands::mark;
    match action {
        MarkCommands::List { changed } => rt.block_on(mark::list(target, changed, json)),
        MarkCommands::Show { mark: m } => rt.block_on(mark::show(target, &m, json)),
        MarkCommands::Create {
            name,
            commit,
            owner_group,
            allow_group_rollback,
            description,
            followers,
            paths,
        } => rt.block_on(mark::create(
            target,
            mark::CreateArgs {
                name,
                commit,
                owner_group,
                allow_group_rollback,
                description,
                followers,
                paths,
            },
            json,
        )),
        MarkCommands::Paths {
            mark: m,
            paths,
            clear,
        } => rt.block_on(mark::set_paths(
            target,
            &m,
            if clear { Vec::new() } else { paths },
            json,
        )),
        MarkCommands::Pause { mark: m, note } => {
            rt.block_on(mark::set_paused(target, &m, true, note.as_deref(), json))
        }
        MarkCommands::Resume { mark: m } => {
            rt.block_on(mark::set_paused(target, &m, false, None, json))
        }
        MarkCommands::Move {
            mark: m,
            commit,
            note,
        } => rt.block_on(mark::move_to(
            target,
            &m,
            &commit,
            note.as_deref(),
            false,
            json,
        )),
        MarkCommands::Rollback {
            mark: m,
            commit,
            note,
        } => rt.block_on(mark::move_to(
            target,
            &m,
            &commit,
            note.as_deref(),
            true,
            json,
        )),
        MarkCommands::Watch {
            mark: m,
            log,
            timeout,
            wait,
        } => rt.block_on(commands::mark_live::watch(
            target,
            commands::mark_live::WatchArgs {
                mark: m,
                log,
                timeout: timeout.unwrap_or(0),
                wait_seconds: wait.clamp(1, 55),
            },
            json,
        )),
        MarkCommands::Moves { mark: m, limit } => rt.block_on(mark::moves(target, &m, limit, json)),
        MarkCommands::Delete { mark: m, yes } => {
            if !yes {
                if json || !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    return Err(oak_core::OakError::InvalidArgument(format!(
                        "deleting {m} drops its moves too; pass --yes"
                    )));
                }
                let ok = dialoguer::Confirm::new()
                    .with_prompt(format!("Delete {m} and its moves?"))
                    .default(false)
                    .interact()
                    .unwrap_or(false);
                if !ok {
                    return Ok(());
                }
            }
            rt.block_on(mark::delete(target, &m, json))
        }
        MarkCommands::Log {
            mark: m,
            commit,
            body,
            body_file,
            url,
            move_id,
            limit,
        } => {
            use commands::mark_log;
            if body.is_none() && body_file.is_none() {
                return match commit {
                    Some(c) => rt.block_on(mark_log::show(target, &m, &c, json)),
                    None => rt.block_on(mark_log::list(target, &m, limit, json)),
                };
            }
            let body = mark_log::read_body(body, body_file.as_deref())?;
            rt.block_on(mark_log::write(
                target,
                mark_log::LogArgs {
                    commit: commit.unwrap_or_default(),
                    mark: m,
                    body,
                    url,
                    move_id,
                    progress: None,
                },
                json,
            ))
        }
        MarkCommands::Follow {
            mark: m,
            pattern,
            jobs,
            check,
            run,
            script_args,
            dir,
            state_file,
            once,
            no_checkout,
            no_grant: _,
            wait,
        } => rt.block_on(mark::follow(
            target,
            mark::FollowArgs {
                mark: m.unwrap_or_default(),
                pattern,
                jobs: jobs.clamp(1, 64),
                run: run.into_iter().chain(script_args).collect(),
                check,
                dir,
                state_file,
                once,
                checkout: !no_checkout,
                // With `--once`, 0 looks without waiting.
                wait_seconds: wait.clamp(u64::from(!once), 55),
            },
            json,
        )),
    }
}

pub(crate) fn page(cwd: &Path, rt: &Runtime, args: PageArgs) -> oak_core::Result<()> {
    let PageArgs { action } = args;

    let (target, action, confirmed) = action.into_action()?;
    if let commands::site::SiteAction::DomainRm { name, domain } = &action {
        if !confirmed {
            if target.json || !output::can_prompt() {
                return Err(oak_core::OakError::InvalidArgument(format!(
                            "removing a domain stops it serving the site; re-run with --yes to remove {domain} from '{name}'"
                        )));
            }
            output::print_raw(&format!(
                        "Remove {domain} from {name}? It stops serving the site, and adding it back needs a new TXT record. [y/N] "
                    ));
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                output::info("Cancelled; nothing was removed.");
                return Ok(());
            }
        }
    }
    if let commands::site::SiteAction::Rm { name } = &action {
        if !confirmed {
            if target.json || !output::can_prompt() {
                return Err(oak_core::OakError::InvalidArgument(format!(
                    "deleting a site takes its URL offline; re-run with --yes to delete '{name}'"
                )));
            }
            output::print_raw(&format!(
                "Delete site {name}? Its URL stops working and the name can be taken. [y/N] "
            ));
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                output::info("Cancelled; nothing was deleted.");
                return Ok(());
            }
        }
    }
    let remote = remote_arg_or_env(target.remote.as_deref())?;
    match rt.block_on(commands::site::run(
        cwd,
        target.repo.as_deref(),
        remote.as_deref(),
        target.json,
        action,
    ))? {
        0 => Ok(()),
        code => {
            output::set_exit_status(code);
            Ok(())
        }
    }
}

pub(crate) fn docs(cwd: &Path, rt: &Runtime, args: DocsArgs) -> oak_core::Result<()> {
    let DocsArgs {
        page,
        search,
        repo,
        remote,
        json,
    } = args;

    let target = commands::access::RepoTarget::resolve(
        cwd,
        Some(repo.as_deref().unwrap_or(commands::docs::OAK_DOCS_REPO)),
        remote.as_deref(),
    )?;
    match page {
        Some(page) => rt.block_on(commands::docs::page(target, &page, json)),
        None => rt.block_on(commands::docs::index(target, search.as_deref(), json)),
    }
}

pub(crate) fn access(cwd: &Path, rt: &Runtime, args: AccessArgs) -> oak_core::Result<()> {
    let AccessArgs { repo, remote, json } = args;

    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    rt.block_on(commands::access::access(target, json))
}

pub(crate) fn owners(cwd: &Path, rt: &Runtime, args: OwnersArgs) -> oak_core::Result<()> {
    let OwnersArgs {
        path,
        branch,
        repo,
        remote,
        json,
    } = args;

    if branch {
        return rt.block_on(commands::access::branch_impact(cwd, json));
    }
    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    rt.block_on(commands::access::owners(
        target,
        path.as_deref().unwrap_or_default(),
        json,
    ))
}

pub(crate) fn groups(cwd: &Path, rt: &Runtime, args: GroupsArgs) -> oak_core::Result<()> {
    let GroupsArgs { org, remote, json } = args;

    let remote = match remote.as_deref() {
        Some(_) => remote_arg_or_env_or_default(remote.as_deref())?,
        None => commands::access::RepoTarget::resolve(cwd, None, None)
            .map(|t| t.remote)
            .or_else(|_| remote_arg_or_env_or_default(None))?,
    };
    rt.block_on(commands::group::mine(remote, org.as_deref(), cwd, json))
}

pub(crate) fn group(cwd: &Path, rt: &Runtime, args: GroupArgs) -> oak_core::Result<()> {
    match args {
        GroupArgs {
            action: GroupCommands::Switch { slug, clear },
            json,
            ..
        } => rt.block_on(commands::group::switch(cwd, slug, clear, json)),
        GroupArgs {
            action,
            org,
            remote,
            json,
        } => (|| {
            use commands::group::GroupAction;
            let (org, remote) = match org {
                Some(org) => (org, remote_arg_or_env_or_default(remote.as_deref())?),
                None => {
                    let target =
                        commands::access::RepoTarget::resolve(cwd, None, None).map_err(|_| {
                            oak_core::OakError::InvalidArgument(
                                "name the org with --org ORG (or run this in a checkout)"
                                    .to_string(),
                            )
                        })?;
                    let remote = match remote.as_deref() {
                        Some(_) => remote_arg_or_env_or_default(remote.as_deref())?,
                        None => target.remote.clone(),
                    };
                    (target.owner, remote)
                }
            };
            let action = match action {
                GroupCommands::List => GroupAction::List,
                GroupCommands::Show { slug } => GroupAction::Show { slug },
                GroupCommands::Create {
                    slug,
                    parent,
                    description,
                } => GroupAction::Create {
                    slug,
                    parent,
                    description,
                },
                GroupCommands::Add {
                    slug,
                    username,
                    maintainer,
                } => GroupAction::Add {
                    slug,
                    username,
                    maintainer,
                },
                GroupCommands::Remove { slug, username } => GroupAction::Remove { slug, username },
                GroupCommands::Invite {
                    slug,
                    username,
                    maintainer,
                } => GroupAction::Invite {
                    slug,
                    username,
                    maintainer,
                },
                GroupCommands::Grant { slug, repo, role } => {
                    GroupAction::Grant { slug, repo, role }
                }
                GroupCommands::Revoke { slug, repo } => GroupAction::Revoke { slug, repo },
                GroupCommands::Agent { action } => match action {
                    GroupAgentCommands::List => GroupAction::AgentList,
                    GroupAgentCommands::Add { slug, agent } => {
                        GroupAction::AgentAdd { slug, agent }
                    }
                    GroupAgentCommands::Remove { slug, agent } => {
                        GroupAction::AgentRemove { slug, agent }
                    }
                },
                GroupCommands::Switch { .. } => unreachable!("handled above"),
            };
            rt.block_on(commands::group::run(remote, &org, action, json))
        })(),
    }
}

pub(crate) fn retention(cwd: &Path, rt: &Runtime, args: RetentionArgs) -> oak_core::Result<()> {
    let RetentionArgs {
        action,
        repo,
        remote,
        json,
    } = args;

    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    match action.unwrap_or(RetentionCommands::List) {
        RetentionCommands::List => rt.block_on(commands::retention::list(target, json)),
        RetentionCommands::Set { path, keep } => {
            rt.block_on(commands::retention::set(target, &path, keep, json))
        }
        RetentionCommands::Remove { path } => {
            rt.block_on(commands::retention::remove(target, &path, json))
        }
    }
}

pub(crate) fn crypt(cwd: &Path, rt: &Runtime, args: CryptArgs) -> oak_core::Result<()> {
    let CryptArgs { action, json } = args;
    match action {
        CryptCommands::Init => rt.block_on(commands::device::init(
            &device_remote(cwd, None),
            None,
            json,
        )),
        CryptCommands::Add {
            path,
            owner,
            readers,
            recovery,
            approval,
        } => rt.block_on(commands::crypt::add(
            cwd,
            &path,
            &owner,
            readers,
            &approval,
            recovery.as_deref(),
            json,
        )),
        CryptCommands::Grant {
            path,
            users,
            fingerprints,
            yes,
            recipient,
            recovery,
            name,
        } => rt.block_on(commands::crypt::grant(
            cwd,
            &path,
            commands::crypt::GrantOptions {
                users,
                fingerprints,
                yes,
                recipient,
                recovery,
                name,
            },
            json,
        )),
        CryptCommands::Revoke { path, who } => {
            rt.block_on(commands::crypt::revoke(cwd, &path, &who, json))
        }
        CryptCommands::Rotate { path, rewrite } => {
            rt.block_on(commands::crypt::rotate(cwd, &path, rewrite, json))
        }
        CryptCommands::Recovery { action } => {
            let remote = device_remote(cwd, None);
            match action {
                RecoveryCommands::Show { org } => {
                    rt.block_on(commands::crypt::recovery_show(&remote, &org, json))
                }
                RecoveryCommands::Set { file, org } => {
                    rt.block_on(commands::crypt::recovery_set(&remote, &org, &file, json))
                }
                RecoveryCommands::Clear { org } => {
                    rt.block_on(commands::crypt::recovery_clear(&remote, &org, json))
                }
            }
        }
        CryptCommands::Status => rt.block_on(commands::crypt::status(cwd, json)),
    }
}

pub(crate) fn device(cwd: &Path, rt: &Runtime, args: DeviceArgs) -> oak_core::Result<()> {
    let DeviceArgs {
        action,
        remote,
        json,
    } = args;

    let remote = device_remote(cwd, remote.as_deref());
    match action {
        DeviceCommands::Init { name } => {
            rt.block_on(commands::device::init(&remote, name.as_deref(), json))
        }
        DeviceCommands::List => rt.block_on(commands::device::list(&remote, json)),
        DeviceCommands::New { out, name } => commands::device::new(&out, &name, json),
        DeviceCommands::Use { file } => commands::device::use_file(cwd, &file, json),
        DeviceCommands::Forget { file } => commands::device::forget(cwd, &file, json),
        DeviceCommands::Remove { device } => {
            rt.block_on(commands::device::remove(&remote, &device, json))
        }
    }
}

/// The server a device is registered with: `--server`, else the checkout's,
/// else the default.
pub(crate) fn device_remote(cwd: &std::path::Path, remote: Option<&str>) -> String {
    if remote.is_none() {
        if let Some(target) = oak_cli::resolve::resolve(cwd)
            .and_then(|ctx| ctx.open())
            .ok()
            .and_then(|repo| commands::access::RepoTarget::of_checkout(repo.as_ref()))
        {
            return target.remote;
        }
    }
    remote_arg_or_env_or_default(remote)
        .unwrap_or_else(|_| commands::push::DEFAULT_REMOTE.to_string())
}
