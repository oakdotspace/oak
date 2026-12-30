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
                    up_to,
                    all,
                    repo,
                    json,
                    remote,
                },
        } => (|| {
            let remote = remote_arg_or_env(remote.as_deref())?;
            let public_mark = match (&up_to, all) {
                (Some(mark), _) if mark.trim().is_empty() => {
                    return Err(oak_core::OakError::InvalidArgument(
                        "--up-to needs the name of a mark".to_string(),
                    ));
                }
                (Some(mark), _) => Some(mark.trim()),
                (None, true) => Some(""),
                (None, false) => None,
            };
            if public_mark.is_some()
                && visibility != Some(commands::repo_visibility::Visibility::Public)
            {
                return Err(oak_core::OakError::InvalidArgument(
                    "--up-to and --all go with `public`".to_string(),
                ));
            }
            let result = rt.block_on(commands::repo_visibility::run(
                cwd,
                repo.as_deref(),
                remote.as_deref(),
                visibility,
                public_mark,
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
                RepoCommands::Create {
                    name,
                    public,
                    description,
                    folder,
                    server,
                },
        } => {
            let remote = remote_arg_or_env_or_default(server.remote.as_deref())?;
            rt.block_on(commands::repo_admin::create(
                &remote,
                &name,
                public,
                description.as_deref(),
                folder.as_deref(),
                server.json,
            ))
        }
        RepoArgs {
            action: RepoCommands::Delete { name, yes, server },
        } => {
            commands::repo_admin::split_spec(&name)?;
            let target =
                commands::access::RepoTarget::resolve(cwd, Some(&name), server.remote.as_deref())?;
            if !commands::api_call::confirm(
                &format!("Delete {name}?"),
                yes,
                server.json,
                &format!("deleting {name} takes it off the server"),
            )? {
                return Ok(());
            }
            rt.block_on(commands::repo_admin::delete(target, server.json))
        }
        RepoArgs {
            action: RepoCommands::Archive { target },
        } => {
            let json = target.json;
            let target = repo_target(cwd, &target)?;
            rt.block_on(commands::repo_admin::set_archived(target, true, json))
        }
        RepoArgs {
            action: RepoCommands::Unarchive { target },
        } => {
            let json = target.json;
            let target = repo_target(cwd, &target)?;
            rt.block_on(commands::repo_admin::set_archived(target, false, json))
        }
        RepoArgs {
            action: RepoCommands::Transfer { to, target },
        } => {
            let json = target.json;
            let target = repo_target(cwd, &target)?;
            rt.block_on(commands::repo_admin::transfer(target, &to, json))
        }
        RepoArgs {
            action: RepoCommands::Access { action, target },
        } => {
            let json = target.json;
            let target = repo_target(cwd, &target)?;
            match action.unwrap_or(RepoAccessCommands::List) {
                RepoAccessCommands::List => {
                    rt.block_on(commands::repo_admin::access_list(target, json))
                }
                RepoAccessCommands::Grant { user, role } => {
                    let role = if role.starts_with("read") {
                        "reader"
                    } else {
                        "writer"
                    };
                    rt.block_on(commands::repo_admin::access_user(
                        target,
                        &user,
                        Some(role),
                        json,
                    ))
                }
                RepoAccessCommands::Revoke { user } => {
                    rt.block_on(commands::repo_admin::access_user(target, &user, None, json))
                }
            }
        }
    }
}

fn repo_target(
    cwd: &Path,
    args: &RepoTargetArgs,
) -> oak_core::Result<commands::access::RepoTarget> {
    commands::access::RepoTarget::resolve(cwd, args.repo.as_deref(), args.remote.as_deref())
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
            description,
            followers,
            paths,
        } => rt.block_on(mark::create(
            target,
            mark::CreateArgs {
                name,
                commit,
                owner_group,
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
        MarkCommands::Set {
            mark: m,
            description,
            owner_group,
            writers,
            followers,
            no_followers,
        } => rt.block_on(mark::set(
            target,
            &m,
            mark::MarkChanges {
                description,
                owner_group: if writers {
                    Some(String::new())
                } else {
                    owner_group
                },
                followers: if no_followers {
                    Some(Vec::new())
                } else {
                    followers
                },
            },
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
                    ..Default::default()
                },
                json,
            ))
        }
        MarkCommands::Note {
            mark: m,
            text,
            commit,
            url,
        } => {
            use commands::mark_log;
            let body = if text == "-" {
                mark_log::read_body(None, Some(std::path::Path::new("-")))?
            } else {
                text
            };
            rt.block_on(mark_log::write(
                target,
                mark_log::LogArgs {
                    commit: commit.unwrap_or_default(),
                    mark: m,
                    body,
                    url,
                    note: true,
                    ..Default::default()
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
                "Delete site {name}? Its URL stops working, and the organization keeps the name for 30 days. [y/N] "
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
    let AccessArgs {
        action,
        repo,
        remote,
        json,
    } = args;

    use commands::access::RuleAccess;
    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    match action.unwrap_or(AccessCommands::List) {
        AccessCommands::List => rt.block_on(commands::access::access(target, json)),
        AccessCommands::Add {
            path,
            owner,
            readers,
            writers,
            one_branch,
        } => rt.block_on(commands::access::add_rule(
            target,
            &path,
            &owner,
            RuleAccess {
                readers: readers.map(Some),
                writers: writers.map(Some),
                one_branch: one_branch.then_some(true),
                history: None,
            },
            json,
        )),
        AccessCommands::Set {
            path,
            owner,
            readers,
            writers,
            read_default,
            write_default,
            one_branch,
            any_branches,
            history,
            history_spans,
        } => rt.block_on(commands::access::set_rule(
            target,
            &path,
            owner.as_deref(),
            RuleAccess {
                readers: if read_default {
                    Some(None)
                } else {
                    readers.map(Some)
                },
                writers: if write_default {
                    Some(None)
                } else {
                    writers.map(Some)
                },
                one_branch: (one_branch || any_branches).then_some(one_branch),
                history: commands::access::history_change(history.as_deref(), &history_spans),
            },
            json,
        )),
        AccessCommands::Rm { path } => {
            rt.block_on(commands::access::remove_rule(target, &path, json))
        }
    }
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
    rt.block_on(commands::group::mine(remote, org.as_deref(), json))
}

pub(crate) fn group(cwd: &Path, rt: &Runtime, args: GroupArgs) -> oak_core::Result<()> {
    let GroupArgs {
        action,
        org,
        remote,
        json,
    } = args;

    use commands::group::GroupAction;
    // `grant` and `revoke` take the org from ORG/REPO.
    let org = org.or_else(|| match &action {
        GroupCommands::Grant { repo, .. } | GroupCommands::Revoke { repo, .. } => repo
            .split_once('/')
            .map(|(org, _)| org.trim().to_string())
            .filter(|org| !org.is_empty()),
        _ => None,
    });
    let (org, remote) = match org {
        Some(org) => (org, remote_here_or_default(cwd, remote.as_deref())?),
        None => {
            let target = commands::access::RepoTarget::resolve(cwd, None, None).map_err(|_| {
                oak_core::OakError::InvalidArgument(
                    "name the org with --org ORG (or run this in a checkout)".to_string(),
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
        GroupCommands::Grant { slug, repo, role } => GroupAction::Grant { slug, repo, role },
        GroupCommands::Revoke { slug, repo } => GroupAction::Revoke { slug, repo },
        GroupCommands::Set {
            slug,
            parent,
            description,
        } => GroupAction::Set {
            slug,
            parent,
            description,
        },
        GroupCommands::Delete { slug } => GroupAction::Delete { slug },
        GroupCommands::Agent { action } => match action {
            GroupAgentCommands::List => GroupAction::AgentList,
            GroupAgentCommands::Add { slug, agent } => GroupAction::AgentAdd { slug, agent },
            GroupAgentCommands::Remove { slug, agent } => GroupAction::AgentRemove { slug, agent },
        },
    };
    rt.block_on(commands::group::run(remote, &org, action, json))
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
        RetentionCommands::Run => rt.block_on(commands::retention::run(target, json)),
    }
}

pub(crate) fn forget(cwd: &Path, rt: &Runtime, args: ForgetArgs) -> oak_core::Result<()> {
    let target =
        commands::access::RepoTarget::resolve(cwd, args.repo.as_deref(), args.remote.as_deref())?;
    rt.block_on(commands::forget::run(
        target, &args.path, args.yes, args.json,
    ))
}

pub(crate) fn crypt(cwd: &Path, rt: &Runtime, args: CryptArgs) -> oak_core::Result<()> {
    let CryptArgs { action, json } = args;
    match action {
        CryptCommands::Init => rt.block_on(commands::device::init(
            &device_remote(cwd, None)?,
            None,
            json,
        )),
        CryptCommands::Add {
            path,
            owner,
            readers,
            recovery,
        } => rt.block_on(commands::crypt::add(
            cwd,
            &path,
            &owner,
            readers,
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
            let remote = device_remote(cwd, None)?;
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

    let remote = device_remote(cwd, remote.as_deref())?;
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
pub(crate) fn device_remote(
    cwd: &std::path::Path,
    remote: Option<&str>,
) -> oak_core::Result<String> {
    if remote.is_none() {
        if let Some(target) = oak_cli::resolve::resolve(cwd)
            .and_then(|ctx| ctx.open())
            .ok()
            .and_then(|repo| commands::access::RepoTarget::of_checkout(repo.as_ref()))
        {
            return Ok(target.remote);
        }
    }
    remote_arg_or_env_or_default(remote)
}

/// The org a command names with --org, or this checkout's, and the server.
fn org_and_remote(
    cwd: &Path,
    org: Option<String>,
    remote: Option<&str>,
) -> oak_core::Result<(Option<String>, String)> {
    match org {
        Some(org) => Ok((Some(org), remote_here_or_default(cwd, remote)?)),
        None => match commands::access::RepoTarget::resolve(cwd, None, None) {
            Ok(target) => {
                let remote = match remote {
                    Some(_) => remote_arg_or_env_or_default(remote)?,
                    None => target.remote.clone(),
                };
                Ok((Some(target.owner), remote))
            }
            Err(_) => Ok((None, remote_arg_or_env_or_default(remote)?)),
        },
    }
}

pub(crate) fn org(cwd: &Path, rt: &Runtime, args: OrgArgs) -> oak_core::Result<()> {
    let OrgArgs {
        action,
        org,
        remote,
        json,
    } = args;
    use commands::org::OrgAction;
    let (org, remote) = org_and_remote(cwd, org, remote.as_deref())?;
    let action = match action {
        OrgCommands::List => OrgAction::List,
        OrgCommands::Show => OrgAction::Show,
        OrgCommands::Create { slug, description } => OrgAction::Create { slug, description },
        OrgCommands::Set { description } => OrgAction::Set { description },
        OrgCommands::Members => OrgAction::Members,
        OrgCommands::Role { username, role } => OrgAction::Role { username, role },
        OrgCommands::Audit {
            action,
            limit,
            before,
        } => OrgAction::Audit {
            action,
            limit,
            before,
        },
        OrgCommands::Agent { action } => match action {
            OrgAgentCommands::List => OrgAction::AgentList,
            OrgAgentCommands::Create {
                name,
                display_name,
                repo,
            } => OrgAction::AgentCreate {
                name,
                display_name,
                repo,
            },
            OrgAgentCommands::Disable { name } => OrgAction::AgentEnable {
                name,
                enabled: false,
            },
            OrgAgentCommands::Enable { name } => OrgAction::AgentEnable {
                name,
                enabled: true,
            },
            OrgAgentCommands::Delete { name, yes } => {
                if !commands::api_call::confirm(
                    &format!("Delete the agent {name} and its keys?"),
                    yes,
                    json,
                    &format!("deleting {name} revokes its keys"),
                )? {
                    return Ok(());
                }
                OrgAction::AgentDelete { name }
            }
            OrgAgentCommands::Keys { name } => OrgAction::AgentKeys { name },
            OrgAgentCommands::KeyCreate {
                name,
                key_name,
                scopes,
            } => OrgAction::AgentKeyCreate {
                name,
                key_name,
                scopes,
            },
            OrgAgentCommands::KeyRm { name, id } => OrgAction::AgentKeyRemove { name, id },
        },
    };
    rt.block_on(commands::org::run(&remote, org.as_deref(), action, json))
}

pub(crate) fn webhook(cwd: &Path, rt: &Runtime, args: WebhookArgs) -> oak_core::Result<()> {
    let WebhookArgs {
        action,
        repo,
        remote,
        json,
    } = args;
    use commands::webhook;
    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    match action.unwrap_or(WebhookCommands::List) {
        WebhookCommands::List => rt.block_on(webhook::list(target, json)),
        WebhookCommands::Add {
            url,
            events,
            secret_file,
            audience,
        } => {
            let secret = secret_file
                .map(|f| commands::api_call::read_secret_file(&f, "the webhook secret"))
                .transpose()?;
            rt.block_on(webhook::add(
                target,
                &url,
                secret,
                events,
                audience.as_deref(),
                json,
            ))
        }
        WebhookCommands::Set {
            id,
            audience,
            everyone,
        } => rt.block_on(webhook::set_audience(
            target,
            id,
            if everyone { None } else { audience.as_deref() },
            json,
        )),
        WebhookCommands::Rm { id } => rt.block_on(webhook::remove(target, id, json)),
    }
}

pub(crate) fn revert(cwd: &Path, rt: &Runtime, args: RevertArgs) -> oak_core::Result<()> {
    let RevertArgs {
        commit,
        branch,
        repo,
        remote,
        json,
    } = args;
    if let Some(branch) = branch {
        return commands::revert::on_branch(cwd, &commit, &branch, json);
    }
    let in_checkout = repo.is_none();
    let target = commands::access::RepoTarget::resolve(cwd, repo.as_deref(), remote.as_deref())?;
    rt.block_on(commands::revert::run(
        target,
        cwd,
        &commit,
        in_checkout,
        json,
    ))
}

/// `--server`, then OAK_REMOTE, then this checkout's server, then oak.space.
pub(crate) fn remote_here_or_default(cwd: &Path, remote: Option<&str>) -> oak_core::Result<String> {
    if let Some(remote) = remote_arg_or_env(remote)? {
        return Ok(remote);
    }
    Ok(commands::access::RepoTarget::resolve(cwd, None, None)
        .map(|target| target.remote)
        .unwrap_or_else(|_| commands::push::DEFAULT_REMOTE.to_string()))
}
