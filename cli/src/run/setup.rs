//! Making and leaving a checkout: init, start, worktree, clone, import, export, upgrade.

use super::*;

pub(crate) fn init(cwd: &Path, args: InitArgs) -> oak_core::Result<()> {
    let InitArgs {
        path,
        json,
        import_git,
        no_import_git,
        agents_md,
    } = args;

    let named_path = path.clone();
    let target = path
        .map(|p| if p.is_absolute() { p } else { cwd.join(p) })
        .unwrap_or_else(|| cwd.to_path_buf());
    let git = if import_git {
        commands::init::GitHistory::Import
    } else if no_import_git {
        commands::init::GitHistory::Skip
    } else {
        commands::init::GitHistory::Ask
    };
    if json {
        output::route_narration_to_stderr();
    }
    if agents_md
        && !import_git
        && !no_import_git
        && commands::init::oak_dir_holds_repository(&target.join(".oak"))
    {
        let written = commands::init::write_agents_md(&target)?;
        if json {
            return print_receipt(
                "init",
                serde_json::json!({
                    "path": commands::absolute_path_string(&target),
                    "agents_md_written": written,
                    "recommended_next_commands": [
                        oak_cli::contract::NextCommand::StatusJsonCompact.render()
                    ],
                }),
            );
        }
        return Ok(());
    }
    if json {
        // Never interactive under --json: no prompts, narration on
        // stderr, one receipt of what was created.
        commands::init::run_reporting(&target, false, git, agents_md).and_then(|outcome| {
            let mut next = vec![oak_cli::contract::NextCommand::StatusJsonCompact.render()];
            if !target.join("AGENTS.md").exists() {
                next.push(match &named_path {
                    Some(path) => format!(
                        "oak init --agents-md --json -- {}",
                        output::shell_quote(&path.display().to_string())
                    ),
                    None => "oak init --agents-md --json".to_string(),
                });
            }
            let mut receipt = serde_json::json!({
                "path": commands::absolute_path_string(&target),
                "branch": outcome.branch,
                "imported_commit_count": outcome.imported_commits,
                "agents_md_written": outcome.agents_md_written,
                "recommended_next_commands": next,
            });
            if let Some(import) = &outcome.import {
                receipt["git_import"] = import.to_json();
            }
            print_receipt("init", receipt)
        })
    } else {
        commands::init::run_reporting(
            &target,
            std::io::IsTerminal::is_terminal(&std::io::stdin()),
            git,
            agents_md,
        )
        .map(|_| ())
    }
}

pub(crate) fn start(cwd: &Path, rt: &Runtime, args: StartArgs) -> oak_core::Result<()> {
    let StartArgs {
        summary,
        name,
        private,
        unlock,
        only,
        no_push,
        dir,
        no_build_cache,
        worktree,
        clean: _,
        good: _,
        tip: _,
        json,
    } = args;
    if !only.is_empty() {
        return rt.block_on(commands::start_only::run(
            cwd,
            &summary,
            name.as_deref(),
            dir.or(worktree.flatten()),
            &only,
            json,
        ));
    }
    rt.block_on(commands::start::run(
        cwd,
        &summary,
        name.as_deref(),
        commands::start::StartOptions {
            no_push,
            dir: dir.or(worktree.flatten()),
            build_cache: !no_build_cache,
            private,
            unlock,
        },
        json,
    ))
}

pub(crate) fn worktree(cwd: &Path, rt: &Runtime, args: WorktreeArgs) -> oak_core::Result<()> {
    let WorktreeArgs { action } = args;
    match action {
        WorktreeCommands::Add {
            dir,
            branch,
            no_build_cache,
            json,
        } => rt.block_on(commands::worktree::add(
            cwd,
            &dir,
            branch.as_deref(),
            !no_build_cache,
            json,
        )),
        WorktreeCommands::List { json } => commands::worktree::list(cwd, json),
        WorktreeCommands::Remove { dir, force, json } => {
            rt.block_on(commands::worktree::remove(cwd, &dir, force, json))
        }
        WorktreeCommands::Prune { json } => commands::worktree::prune(json),
    }
}

pub(crate) fn clone(cwd: &Path, rt: &Runtime, args: CloneArgs) -> oak_core::Result<()> {
    let CloneArgs {
        remote,
        name,
        dest,
        branch,
        expected_head,
        shallow,
        allow_unverified_integrity,
        allow_legacy_scope,
        paths,
        json,
        detached,
        from,
        // `--full` is a deprecated no-op now that full history is the
        // default; accepted only so old invocations keep parsing.
        full: _,
    } = args;

    // `oak clone git@oak.space:acme/demo.git`: an Oak address written the
    // way git writes them.
    let configured = remote_arg_or_env_or_default(remote.as_deref())?;
    let name = name.map(|name| oak_url_from_git_form(&name, &configured).unwrap_or(name));
    // A git repository goes to the git converter instead of being treated as
    // an Oak `owner/repo` spec.
    let git_source = name
        .as_deref()
        .and_then(|name| commands::git_clone::git_source(name, cwd));
    if git_source.is_some()
        && (shallow || remote.is_some() || allow_unverified_integrity || allow_legacy_scope)
    {
        return Err(oak_core::OakError::InvalidArgument(
            "clone --shallow, --server, --allow-unverified-integrity and --allow-legacy-scope are only supported for Oak repositories: a git repository is imported with its whole history"
                .to_string(),
        ));
    }

    if from.is_some() && (name.is_none() || git_source.is_some()) {
        return Err(oak_core::OakError::InvalidArgument(
            "clone --from requires an ORG/REPO Oak spec (not the interactive picker or a git URL)"
                .to_string(),
        ));
    }
    let from = from.map(|from| {
        if from.is_absolute() {
            from
        } else {
            cwd.join(from)
        }
    });
    // `oak clone http://host:8080/acme/demo`: the URL carries both the
    // server and the spec. An explicit `--server` must agree with it.
    let (remote, name) = match name.as_deref().map(split_oak_repo_url).transpose()? {
        Some(Some((url_remote, spec))) => {
            if remote.is_some() && configured != url_remote {
                return Err(oak_core::OakError::InvalidArgument(format!(
                    "--server {configured} conflicts with the server in the repo URL ({url_remote})"
                )));
            }
            if !server_is_chosen(&url_remote, &configured, cwd) {
                commands::credentials::withhold_environment_key(&url_remote);
                if commands::credentials::environment_key_withheld(&url_remote) {
                    output::warning(&format!(
                        "OAK_API_KEY isn't sent to {url_remote}, which only this address names. If the key is for that server, set OAK_REMOTE={url_remote} too."
                    ));
                }
            }
            (url_remote, Some(spec))
        }
        _ => (configured, name),
    };
    // A `--path a,b --path c` flatten: split each value on commas so
    // both repeatable and comma-separated forms work.
    // `--path /` (or `.`) is the whole repo: a full checkout.
    let sparse = oak_core::SparseCone::new(
        paths
            .iter()
            .flat_map(|p| p.split(','))
            .filter(|p| !matches!(p.trim(), "." | "./")),
    );
    if sparse.is_some() && (name.is_none() || git_source.is_some()) {
        return Err(oak_core::OakError::InvalidArgument(
            "clone --path requires an ORG/REPO Oak spec (not the interactive picker or a git URL)"
                .to_string(),
        ));
    }
    validate_clone_integrity_override_target(
        name.as_deref(),
        allow_unverified_integrity,
        allow_legacy_scope,
    )?;
    validate_expected_clone_head(branch.as_deref(), detached, expected_head.as_deref())?;
    match name {
        None => {
            if branch.is_some() {
                Err(oak_core::OakError::InvalidArgument(
                    "clone --branch requires ORG/REPO".to_string(),
                ))
            } else {
                if dest.is_some() {
                    output::warning(
                        "Destination is ignored when using the interactive clone picker",
                    );
                }
                if json || detached {
                    Err(oak_core::OakError::InvalidArgument(
                                "clone --json/--detached requires ORG/REPO; the interactive picker is not a machine-readable acquisition target"
                                    .to_string(),
                            ))
                } else {
                    rt.block_on(commands::repo::clone_interactive_with_policy(
                        &remote,
                        cwd,
                        shallow,
                        commands::integrity::CloneIntegrityPolicy {
                            allow_legacy_scope,
                            allow_unverified_budget: allow_unverified_integrity,
                        },
                    ))
                }
            }
        }
        Some(name) => {
            if let Some(git_source) = git_source {
                if json {
                    Err(oak_core::OakError::InvalidArgument(
                        "clone --json is only supported for Oak repositories".to_string(),
                    ))
                } else if branch.is_some() || detached {
                    Err(oak_core::OakError::Io(std::io::Error::other(
                        "clone --branch/--detached is only supported for Oak repositories",
                    )))
                } else {
                    commands::git_clone::run(&git_source, dest, cwd)
                }
            } else {
                // If no destination is given, derive it from the repo name (the
                // segment after `/` in the spec). Falls back to the spec verbatim
                // if it doesn't contain a `/` — `repo::clone_repo` will then reject the
                // spec with a clearer error than a path-related one.
                let dest = dest.unwrap_or_else(|| {
                    let leaf = name.rsplit('/').next().unwrap_or(&name);
                    PathBuf::from(leaf)
                });
                let full_dest = if dest.is_absolute() {
                    dest
                } else {
                    cwd.join(dest)
                };
                let clone = |target: &str, cone: Option<oak_core::SparseCone>| {
                    rt.block_on(commands::repo::clone_repo_with_seed(
                        &remote,
                        target,
                        &full_dest,
                        shallow,
                        cone,
                        branch.as_deref(),
                        expected_head.as_deref(),
                        commands::integrity::CloneIntegrityPolicy {
                            allow_legacy_scope,
                            allow_unverified_budget: allow_unverified_integrity,
                        },
                        json,
                        detached,
                        from.as_deref(),
                    ))
                };
                // `--path` against a server that serves partial
                // checkouts of this repo: a view, which leaves the
                // other directories out of the tree entirely rather
                // than only withholding their content.
                // A view leaves directories out of the tree entirely
                // rather than only withholding their content. It
                // serves `--path`, directories this caller can't
                // read, and encrypted paths whose key this machine
                // doesn't hold.
                let view = (|| {
                    let Some(target) = commands::access::RepoTarget::for_spec(&remote, &name)
                    else {
                        return Ok(None);
                    };
                    if sparse.is_none() {
                        // Most repos have no path rules to change the clone:
                        // ask for its first answers along with the rules.
                        let _runtime = rt.enter();
                        commands::repo::ask_clone_ahead(
                            &remote,
                            &target.slug(),
                            shallow,
                            branch.is_none() && expected_head.is_none(),
                        );
                    }
                    let Some(rules) = rt
                        .block_on(commands::access::clone_rules(&target))
                        .ok()
                        .flatten()
                    else {
                        return Ok(None);
                    };
                    let locked = if rules.encrypted {
                        rt.block_on(commands::crypt::locked_paths(&target))?
                    } else {
                        Vec::new()
                    };
                    let include: &[String] = match sparse.as_ref() {
                        Some(cone) => cone.prefixes(),
                        None if rules.hidden == 0 && locked.is_empty() => return Ok(None),
                        None => &[String::new()],
                    };
                    // Only locked paths were asked for.
                    if include
                        .iter()
                        .all(|dir| locked.iter().any(|l| oak_core::crypt::covers(l, dir)))
                    {
                        return Err(oak_core::OakError::EncryptedPathLocked {
                            path: include[0].clone(),
                        });
                    }
                    let spec = oak_core::ViewSpec::new(
                        include,
                        &locked,
                        oak_core::view::DEFAULT_SPINE_FILES,
                    )?;
                    Ok(Some(oak_cli::http::ActiveView {
                        repo: target.slug(),
                        spec: spec.to_canonical(),
                    }))
                })()?;
                match view {
                    Some(view) => {
                        oak_cli::http::set_active_view(Some(view.clone()));
                        clone(&name, None)
                            .and_then(|()| commands::view::record_view(&full_dest, &view))
                    }
                    None => clone(&name, sparse.clone()),
                }?;
                if let Some(cone) = &sparse {
                    commands::view::warn_about_empty_dirs(&full_dest, cone.prefixes())?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn import(cwd: &Path, rt: &Runtime, args: ImportArgs) -> oak_core::Result<()> {
    let ImportArgs {
        path,
        repo,
        remote,
        scratch,
        window_commits,
        window_mb,
        dry_run,
        max_commits,
        json,
    } = args;

    if json {
        output::route_narration_to_stderr();
    }
    let remote = remote_arg_or_env_or_default(remote.as_deref())?;
    let options = commands::import::ImportOptions {
        git_path: if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        },
        repo,
        remote,
        scratch,
        window_commits,
        window_bytes: window_mb * 1024 * 1024,
        window_trees: commands::import::DEFAULT_WINDOW_TREES,
        dry_run,
        max_commits,
    };
    let mut attempt = 0;
    let outcome = loop {
        match rt.block_on(commands::import::run(&options)) {
            Ok(outcome) => break outcome,
            Err(error)
                if !options.dry_run
                    && attempt < commands::import::AUTO_RESUME_ATTEMPTS
                    && commands::import::is_resumable(&error) =>
            {
                attempt += 1;
                let wait = 10 * u64::from(attempt);
                output::warning(&format!(
                    "The import stopped ({error}). Resuming in {wait}s ({attempt}/{}).",
                    commands::import::AUTO_RESUME_ATTEMPTS
                ));
                std::thread::sleep(std::time::Duration::from_secs(wait));
            }
            Err(error) => return Err(error),
        }
    };
    if json {
        print_receipt("import", outcome.to_json())
    } else {
        outcome.report.warn_about_skips();
        if outcome.dry_run {
            output::success(&format!(
                        "Dry run: converted {} commit(s) in {:.0}s; {} blob(s) ({} bytes) and {} tree(s) would be uploaded",
                        outcome.published_commits,
                        outcome.elapsed_secs,
                        outcome.blobs,
                        outcome.blob_bytes,
                        outcome.trees
                    ));
        } else {
            output::success(&format!(
                "Imported {} commit(s) into {} in {:.0}s",
                outcome.total_commits, outcome.repo, outcome.elapsed_secs
            ));
            if let Some(map) = &outcome.commit_map {
                output::item(&format!("Git-to-Oak commit map: {}", map.display()));
            }
            output::item(&format!("Next: oak clone {} --shallow", outcome.repo));
        }
        Ok(())
    }
}

pub(crate) fn export(cwd: &Path, args: ExportArgs) -> oak_core::Result<()> {
    let ExportArgs {
        dest,
        branch,
        git_branch,
        force,
        decrypt,
    } = args;

    commands::export::run(
        cwd,
        &dest,
        branch.as_deref(),
        git_branch.as_deref(),
        force,
        &decrypt,
    )
}

pub(crate) fn upgrade(rt: &Runtime, args: UpgradeArgs) -> oak_core::Result<()> {
    let UpgradeArgs {
        force,
        channel,
        canary,
    } = args;

    if channel.is_some() || canary {
        output::info("There is one release line now, so --channel and --canary are ignored.");
    }
    rt.block_on(commands::upgrade::run(force))
}

/// Split a full Oak repo URL (`http://host:8080/acme/demo`, the form `oak
/// serve` prints) into its server base and `owner/name` spec. The last two
/// path segments are the spec; anything before them stays on the base, so a
/// server behind a path-prefixing proxy still works. Returns `Ok(None)` for
/// anything that isn't an http(s) URL so ordinary specs pass through.
pub(crate) fn split_oak_repo_url(name: &str) -> oak_core::Result<Option<(String, String)>> {
    let trimmed = name.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        || commands::git_clone::looks_like_git_url(trimmed)
    {
        return Ok(None);
    }
    let invalid = |why: &str| {
        oak_core::OakError::InvalidArgument(format!(
            "Invalid Oak repo URL: {why} (expected http(s)://HOST/ORG/REPO)"
        ))
    };
    let mut url = reqwest::Url::parse(trimmed).map_err(|_| invalid("not a valid URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            "credentials do not belong in the URL; use OAK_API_KEY or `oak login`",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid("query strings and fragments are not allowed"));
    }
    let segments: Vec<String> = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let [prefix @ .., owner, repo] = segments.as_slice() else {
        return Err(invalid("the path must end in ORG/REPO"));
    };
    let spec = format!("{owner}/{repo}");
    commands::parse_owner_repo(&spec)?;
    url.set_path(&prefix.join("/"));
    let base = commands::push::normalize_remote_url(url.as_str())
        .ok_or_else(|| invalid("not an http(s) server URL"))?;
    Ok(Some((base, spec)))
}

/// Whether `server`, taken from an address given to `oak clone`, is one the
/// person uses anyway: oak.space, `configured` (`--server` or `OAK_REMOTE`),
/// or the server of the checkout around `cwd`.
fn server_is_chosen(server: &str, configured: &str, cwd: &Path) -> bool {
    use commands::credentials::same_remote_origin;
    let of_checkout = || -> Option<String> {
        let repo = oak_cli::resolve::resolve(cwd).ok()?.open().ok()?;
        repo.get_metadata(oak_core::MetadataKey::RemoteUrl).ok()?
    };
    same_remote_origin(server, commands::push::DEFAULT_REMOTE)
        || same_remote_origin(server, configured)
        || of_checkout().is_some_and(|own| same_remote_origin(server, &own))
}

/// The URL of an Oak repository written as git writes addresses
/// (`git@oak.space:o/r.git`, `ssh://git@oak.space/o/r`,
/// `https://oak.space/o/r.git`), when the host is oak.space or `configured`,
/// the server this command would use. `None` for anything else.
pub(crate) fn oak_url_from_git_form(address: &str, configured: &str) -> Option<String> {
    let address = address.trim().trim_end_matches('/');
    let host_of = |url: &reqwest::Url| url.host_str().map(str::to_ascii_lowercase);
    let servers = [configured, commands::push::DEFAULT_REMOTE]
        .into_iter()
        .filter_map(|server| Some((server, reqwest::Url::parse(server).ok()?)));
    if address.starts_with("http://") || address.starts_with("https://") {
        let url = reqwest::Url::parse(address).ok()?;
        let repo = address.strip_suffix(".git")?;
        return servers
            .into_iter()
            .any(|(_, server)| {
                host_of(&server) == host_of(&url)
                    && server.port_or_known_default() == url.port_or_known_default()
            })
            .then(|| repo.to_string());
    }
    // Oak serves no ssh, so only the host has to match.
    let (host, path) = match address.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/')?,
        None => address
            .split_once(':')
            .filter(|(host, _)| host.contains('@'))?,
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.split(':').next()?.to_ascii_lowercase();
    let path = path.trim_start_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    servers
        .into_iter()
        .find(|(_, server)| host_of(server).as_deref() == Some(host.as_str()))
        .map(|(server, _)| format!("{}/{path}", server.trim_end_matches('/')))
}

pub(crate) fn validate_clone_integrity_override_target(
    name: Option<&str>,
    allow_unverified_integrity: bool,
    allow_legacy_scope: bool,
) -> oak_core::Result<()> {
    if (allow_unverified_integrity || allow_legacy_scope)
        && name.is_some_and(commands::git_clone::looks_like_git_url)
    {
        return Err(oak_core::OakError::InvalidArgument(
            "clone integrity overrides require an ORG/REPO Oak spec".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_expected_clone_head(
    branch: Option<&str>,
    detached: bool,
    expected_head: Option<&str>,
) -> oak_core::Result<()> {
    let Some(expected) = expected_head else {
        return Ok(());
    };
    if branch.is_none() && !detached {
        return Err(oak_core::OakError::InvalidArgument(
            "clone --expected-head requires --branch NAME or --detached".to_string(),
        ));
    }
    if expected.len() != 64 || oak_core::Hash::from_hex(expected).is_err() {
        return Err(oak_core::OakError::InvalidArgument(
            "clone --expected-head requires a full lowercase 64-character Oak commit hash"
                .to_string(),
        ));
    }
    Ok(())
}
