//! `oak start "<task summary>"` — begin an agent task in one step.
//!
//! 1. Name a branch after the summary (slugified; `-2`, `-3`, ... when the
//!    name is taken locally, on the remote, or in another worktree), or use
//!    `--name`.
//! 2. Make a worktree for it beside this checkout (`--dir` picks another
//!    folder) and create the branch there from latest main, at main's head.
//!    There is no in-place mode: this checkout's files and branch are left
//!    as they are, so parallel tasks never share a working tree.
//! 3. Copy this checkout's build caches into the worktree as reflinks.
//! 4. Set the branch description to the summary.
//! 5. Push it immediately so the task is visible on the server (skipped by
//!    `--no-push`, and when the checkout is not linked to a remote yet).
//!
//! A push failure does not undo the branch or the worktree: the task has
//! started, and the receipt names what to retry. `oak finish` in the
//! worktree removes it once everything is published.

use std::path::Path;

use oak_core::{MetadataKey, OakError, Repository, Result};
use serde::Serialize;

use crate::output;
use crate::remote_head::RemoteHeadSource;

use super::switch::BranchBase;
use super::worktree::{Prepare, Prepared};

/// Longest generated branch name (before any `-N` dedupe suffix).
const MAX_SLUG_LEN: usize = 48;

#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub no_push: bool,
    /// Folder for the worktree; `None` for the default beside this checkout.
    pub dir: Option<std::path::PathBuf>,
    /// Copy build caches into the worktree.
    pub build_cache: bool,
    /// The encrypted path the summary is a note of. The branch name and the
    /// public description then say nothing of it.
    pub private: Option<String>,
    /// The encrypted paths to check out. The others are left out.
    pub unlock: Vec<String>,
}

#[derive(Serialize)]
pub struct StartJson {
    /// The worktree the task runs in. First, because the agent's next step
    /// is to `cd` there: every later command for this task runs in it.
    pub worktree: String,
    pub schema_version: u32,
    pub kind: &'static str,
    pub branch: String,
    pub description: String,
    pub pushed: bool,
    pub metadata_synced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pushed_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_skipped_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_url: Option<String>,
    /// The branch whose head the new branch starts at: `main`, or — only
    /// when `main` has no commits yet — the branch that was current.
    pub base_branch: Option<String>,
    /// The commit the new branch starts at; `null` only when it starts
    /// empty (no commit anywhere to start from).
    pub base_head: Option<String>,
    /// How `base_head` is known: `"verified_remote"` (the remote was asked
    /// during this start and this is its `main` head), `"unverified"` (the
    /// remote check failed, see `base_head_error`; local `main` was used
    /// and may be behind), `"cached"` (no check was possible; verified
    /// earlier), or `"local_only"` (a local head
    /// no remote ever vouched for: not linked, or seeded from the current
    /// branch because `main` is empty).
    pub base_head_source: &'static str,
    /// When `base_head` was last verified against the remote (RFC 3339);
    /// `null` when it never was.
    pub base_head_observed_at: Option<String>,
    /// Why `base_head` could not be verified, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_head_error: Option<String>,
    /// Encrypted paths checked out in the worktree (`--unlock`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unlocked: Vec<String>,
    /// Encrypted paths left out of it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    /// Build caches copied into the worktree from this checkout.
    pub build_caches: Vec<super::worktree::BuildCacheJson>,
    pub recommended_next_commands: Vec<String>,
}

/// Turn a task summary into a branch-name slug: lowercase ASCII
/// alphanumerics separated by single dashes, cut at a word boundary.
pub fn slugify(summary: &str) -> String {
    let mut slug = String::new();
    for c in summary.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.len() <= MAX_SLUG_LEN {
        return slug.to_string();
    }
    let cut = &slug[..MAX_SLUG_LEN];
    match cut.rfind('-') {
        Some(at) if at >= MAX_SLUG_LEN / 2 => cut[..at].to_string(),
        _ => cut.trim_end_matches('-').to_string(),
    }
}

pub(crate) async fn remote_branch_exists(repo: &dyn Repository, name: &str) -> bool {
    let (Some(remote), Some(owner), Some(repo_name)) = (
        repo.get_metadata(MetadataKey::RemoteUrl)
            .ok()
            .flatten()
            .and_then(|url| super::push::normalize_remote_url(&url)),
        repo.get_metadata(MetadataKey::RepoOwner).ok().flatten(),
        repo.get_metadata(MetadataKey::RepoName).ok().flatten(),
    ) else {
        return false;
    };
    let api_key = super::credentials::effective_token_for_repository(&remote, repo);
    let client = crate::http::api_client();
    let repo_path = format!("{owner}/{repo_name}");
    let lookup = super::push::fetch_remote_branch_head(
        &client,
        &remote,
        &repo_path,
        name,
        api_key.as_deref(),
    );
    // Best-effort: offline or slow servers just skip the remote check (a
    // real collision then surfaces as an ordinary push error).
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), lookup).await,
        Ok(Ok(Some(_)))
    )
}

/// Pick a free branch name for `base`: itself, then `base-2`, `base-3`, ...
/// A name checked out in another worktree of this repository counts as
/// taken even when it exists only there.
pub(crate) async fn dedupe(repo: &dyn Repository, here: &Path, base: &str) -> Result<String> {
    let elsewhere = super::worktree::branches_checked_out_elsewhere(repo, here);
    for n in 1..100 {
        let candidate = if n == 1 {
            base.to_string()
        } else {
            format!("{base}-{n}")
        };
        if repo.get_branch(&candidate)?.is_none()
            && !elsewhere.contains(&candidate)
            && !remote_branch_exists(repo, &candidate).await
        {
            return Ok(candidate);
        }
    }
    Ok(format!("{base}-{}", chrono::Utc::now().timestamp()))
}

/// Prepare a worktree for the first free name `base` gives. Another command
/// can take a name between its being found free and the worktree being
/// claimed for it; the next one is tried then.
pub(crate) async fn prepare_named(
    ctx: &crate::resolve::RepoContext,
    repo: &dyn Repository,
    base: &str,
    prepare: impl Fn(&str) -> Result<Prepare>,
) -> Result<(String, Box<Prepared>)> {
    loop {
        let name = dedupe(repo, &ctx.work_tree, base).await?;
        if let Prepare::Ready(prepared) = prepare(&name)? {
            return Ok((name, prepared));
        }
    }
}

fn linked(repo: &dyn Repository) -> bool {
    [
        MetadataKey::RemoteUrl,
        MetadataKey::RepoOwner,
        MetadataKey::RepoName,
    ]
    .iter()
    .all(|key| repo.get_metadata(*key).ok().flatten().is_some())
}

/// The encrypted paths a worktree holds that `unlock` doesn't name, and the
/// ones it names that the worktree doesn't hold.
fn encrypted_choice(
    ctx: &crate::resolve::RepoContext,
    unlock: &[String],
) -> Result<(Vec<String>, Vec<String>)> {
    let repo = ctx.open()?;
    let named = |path: &str| unlock.iter().any(|u| u.trim_matches('/') == path);
    let paths = crate::crypt_state::paths(repo.as_ref())?;
    let left_out = super::view::left_out(repo.as_ref());
    let outside = super::view::outside_view(repo.as_ref(), paths.iter().map(|p| p.path.as_str()));
    let leave = paths
        .iter()
        .map(|p| p.path.clone())
        .filter(|p| !named(p) && !outside.contains(p))
        .collect();
    let bring = paths
        .iter()
        .map(|p| p.path.clone())
        .filter(|p| named(p) && left_out.contains(p))
        .collect();
    Ok((leave, bring))
}

/// `oak start "<summary>" [--name NAME] [--dir DIR] [--no-push] [--json]`.
pub async fn run(
    path: &Path,
    summary: &str,
    name: Option<&str>,
    options: StartOptions,
    json: bool,
) -> Result<()> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(OakError::InvalidArgument(
            "oak start needs a task summary, e.g. `oak start \"fix the login redirect\"`"
                .to_string(),
        ));
    }
    if json {
        output::route_narration_to_stderr();
    }

    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    if let Some(private) = &options.private {
        // Before anything is made: the path is encrypted and its key is here.
        crate::crypt_state::set_note(repo.as_ref(), oak_core::DEFAULT_BRANCH, private, summary)?;
    }
    for path in &options.unlock {
        let path = path.trim_matches('/');
        let state = crate::crypt_state::paths(repo.as_ref())?
            .into_iter()
            .find(|p| p.path == path)
            .ok_or_else(|| OakError::InvalidArgument(format!("{path} is not an encrypted path")))?;
        if !state.unlocked {
            return Err(OakError::EncryptedPathLocked { path: state.path });
        }
    }
    // The new branch starts from the remote's `main`, checked below; ask now,
    // while the name is looked up and the worktree is made.
    super::sync::ask_remote_head_ahead(repo.as_ref(), None);
    // Everything below runs in a new checkout made from this one. It starts
    // with no files, so there is nothing to carry. Run inside a worktree,
    // the new one still goes beside the ordinary checkout.
    let home = super::worktree::home_checkout(&ctx.work_tree);
    let prepare = |branch: &str| {
        let dir = options
            .dir
            .clone()
            .unwrap_or_else(|| super::worktree::default_dir(&home, branch));
        super::worktree::prepare(&ctx, path, &dir, branch)
    };
    let (branch, prepared) = match name {
        Some(name) => {
            super::branch::validate_branch_name(name)?;
            if repo.get_branch(name)?.is_some() {
                return Err(OakError::BranchAlreadyExists(name.to_string()));
            }
            super::worktree::ensure_branch_free(repo.as_ref(), &ctx.work_tree, name)?;
            match prepare(name)? {
                Prepare::Ready(prepared) => (name.to_string(), prepared),
                Prepare::BranchTaken(at) => return Err(super::worktree::branch_in_use(name, &at)),
            }
        }
        None => {
            let slug = slugify(summary);
            // Named after the work, the branch would say what a private note
            // hides.
            let base =
                if options.private.is_some() || slug.is_empty() || slug == oak_core::DEFAULT_BRANCH
                {
                    super::init::default_local_branch_name()
                } else {
                    super::branch::validate_branch_name(&slug)?;
                    slug
                };
            prepare_named(&ctx, repo.as_ref(), &base, &prepare).await?
        }
    };
    drop(repo);

    let worktree_root = prepared.root.clone();
    let source_root = ctx.work_tree.clone();
    let path: &Path = &worktree_root;
    let ctx = crate::resolve::resolve(&worktree_root)?;

    let (prepared, created) = {
        let branch = branch.clone();
        prepared
            .check_out(move |root, policy| super::switch::create(root, &branch, policy))
            .await?
    };
    let main_observation = created.base.main();
    // Failing to verify main is reported even when main turned out not to
    // be the base.
    let base_head_error = match &main_observation.source {
        RemoteHeadSource::Unverified { error } => Some(error.clone()),
        RemoteHeadSource::VerifiedRemote
        | RemoteHeadSource::Cached { .. }
        | RemoteHeadSource::LocalOnly => None,
    };
    let (base_branch, base_head, base_head_source, base_head_observed_at) = match &created.base {
        BranchBase::Main(main) => (
            Some(main.branch.clone()),
            main.head.as_ref().map(ToString::to_string),
            main.source.as_str(),
            main.observed_at_rfc3339(),
        ),
        BranchBase::CurrentBranch { branch, head, .. } => (
            branch.clone(),
            Some(head.to_string()),
            RemoteHeadSource::LocalOnly.as_str(),
            None,
        ),
    };
    let base_description = main_observation.describe();
    // `main` had no commits, so the branch starts at another branch's head
    // and has nothing to publish until its first commit.
    let main_empty = matches!(&created.base, BranchBase::CurrentBranch { .. });
    let build_caches = if options.build_cache {
        super::worktree::seed_build_caches(&source_root, &worktree_root)
    } else {
        Vec::new()
    };
    // The branch exists in the worktree now: keep it from here on, even if
    // the push below fails.
    prepared.keep()?;
    let repo = ctx.open()?;
    let description = match &options.private {
        Some(private) => crate::crypt_state::set_note(repo.as_ref(), &branch, private, summary)?,
        None => summary.to_string(),
    };
    repo.edit_branch_description(&branch, &description)?;

    let intended_head = repo.get_branch_head(&branch)?.map(|head| head.to_string());
    let is_linked = linked(repo.as_ref());
    let on_git = super::git_remote::of(path).is_some();
    let mut receipt = StartJson {
        worktree: worktree_root.display().to_string(),
        schema_version: 1,
        kind: "start",
        branch: branch.clone(),
        description: summary.to_string(),
        pushed: false,
        metadata_synced: false,
        pushed_head: None,
        push_skipped_reason: None,
        push_error: None,
        branch_url: None,
        base_branch,
        base_head,
        base_head_source,
        base_head_observed_at,
        base_head_error,
        unlocked: Vec::new(),
        left_out: Vec::new(),
        build_caches,
        recommended_next_commands: vec![format!(
            "cd {}",
            output::shell_quote(&worktree_root.display().to_string())
        )],
    };
    if is_linked {
        if let (Some(remote), Ok((owner, name))) = (
            repo.get_metadata(MetadataKey::RemoteUrl)?,
            super::read_repo_identity(repo.as_ref()),
        ) {
            receipt.branch_url = Some(super::branch_web_url(
                remote.trim_end_matches('/'),
                &format!("{owner}/{name}"),
                &branch,
            ));
        }
    }
    drop(repo);

    if options.no_push {
        receipt.push_skipped_reason = Some("--no-push".to_string());
    } else if on_git {
        receipt.push_skipped_reason = Some("git_remote".to_string());
    } else if !is_linked {
        receipt.push_skipped_reason = Some("not_linked".to_string());
    } else {
        if let (Some(_), Ok(remote)) =
            (&intended_head, super::push::resolve_push_remote(path, None))
        {
            let repo = ctx.open()?;
            super::push::ask_capabilities_ahead(repo.as_ref(), &remote.url);
            // The new branch has no head there, before its description is
            // stored and after.
            if let Ok((owner, name)) = super::read_repo_identity(repo.as_ref()) {
                super::push::ask_push_boundaries_ahead(
                    repo.as_ref(),
                    &remote.url,
                    &format!("{owner}/{name}"),
                    &branch,
                );
            }
        }
        // Metadata visibility and content publication are separate outcomes.
        // A headless row is not a cloneable branch.
        let described = match &options.private {
            Some(private) => super::branch::set_note_receipt(path, private, summary).await,
            None => super::branch::edit_current_branch_json(path, summary, None).await,
        };
        match described {
            Ok(desc) => {
                receipt.metadata_synced = desc.remote_synced == serde_json::Value::Bool(true);
                if receipt.metadata_synced {
                    match super::push::run_for_start(path).await {
                        Ok(Some(head)) if intended_head.as_ref() == Some(&head) => {
                            receipt.pushed = true;
                            receipt.pushed_head = Some(head);
                        }
                        Ok(None) if main_empty => {
                            receipt.push_skipped_reason = Some("main_empty".to_string());
                        }
                        Ok(None) if intended_head.is_none() => {
                            receipt.push_skipped_reason = Some("no_local_head".to_string());
                        }
                        Ok(_) => {
                            receipt.push_error = Some("The remote did not confirm the intended branch head; inspect the remote branch before publishing again.".to_string());
                            receipt.recommended_next_commands.push(format!(
                                "oak branch show --remote --json -- {}",
                                output::shell_quote(&branch)
                            ));
                        }
                        Err(error) => {
                            if let OakError::PublicationUnconfirmed {
                                reconciliation_commands,
                                ..
                            } = &error
                            {
                                receipt
                                    .recommended_next_commands
                                    .extend(reconciliation_commands.clone());
                            }
                            receipt.push_error = Some(error.to_string());
                        }
                    }
                } else {
                    receipt.push_error = Some(desc.remote_error.unwrap_or_else(|| {
                        format!(
                            "branch metadata not confirmed (remote state: {})",
                            desc.remote_state
                        )
                    }));
                    receipt
                        .recommended_next_commands
                        .extend(desc.recommended_next_commands);
                }
            }
            Err(error) => receipt.push_error = Some(error.to_string()),
        }
    }

    // Holding a key is a choice made per task: the worktree an agent works in
    // has only the encrypted paths it was started with. Changing what a
    // checkout holds needs its branch on the server.
    if receipt.pushed {
        let (leave_out, bring_in) = encrypted_choice(&ctx, &options.unlock)?;
        if !leave_out.is_empty() || !bring_in.is_empty() {
            let (root, out, add) = (worktree_root.clone(), leave_out.clone(), bring_in);
            let adjusted = tokio::task::spawn_blocking(move || {
                let rt = tokio::runtime::Runtime::new()?;
                super::view::adjust(&rt, &root, &out, &add)
            })
            .await
            .map_err(|e| OakError::Io(std::io::Error::other(e)))?;
            if let Err(error) = adjusted {
                return Err(OakError::EncryptedPath(format!(
                    "the worktree is ready, but its encrypted paths could not be set up: {error}"
                )));
            }
            // This process goes on working for the checkout it runs in.
            crate::http::set_active_view(None);
            let repo = ctx.open()?;
            receipt.pushed_head = repo.get_branch_head(&branch)?.map(|head| head.to_string());
            receipt.base_head = receipt.pushed_head.clone().or(receipt.base_head);
        }
        receipt.left_out = leave_out;
        receipt.unlocked = options.unlock.clone();
    }

    if receipt.push_error.is_some()
        && !receipt
            .recommended_next_commands
            .iter()
            .any(|command| command.starts_with("oak "))
    {
        receipt
            .recommended_next_commands
            .push("oak push --json".to_string());
    }
    if !is_linked && !on_git {
        receipt
            .recommended_next_commands
            .push(super::push::PUSH_REPO_PLACEHOLDER_COMMAND.to_string());
    }
    receipt
        .recommended_next_commands
        .push("oak status --json --compact".to_string());

    if json {
        return output::print_json(&receipt);
    }
    output::success(&format!("Started task on branch '{branch}': {summary}"));
    output::item(&format!("In a new worktree: {}", receipt.worktree));
    for path in &receipt.left_out {
        output::item(&format!(
            "Encrypted path left out: {path} (`--unlock {path}` starts with it)"
        ));
    }
    match (&created.base, &receipt.base_head) {
        (BranchBase::Main(main), Some(head)) if main.is_verified() => output::item(&format!(
            "Based on main {} (verified against the remote)",
            &head[..head.len().min(8)]
        )),
        (BranchBase::Main(_), Some(head)) => output::item(&format!(
            "Based on local main {}: {base_description}",
            &head[..head.len().min(8)]
        )),
        (BranchBase::CurrentBranch { branch, .. }, Some(head)) => output::item(&format!(
            "Based on {} {} (main has no commits yet)",
            branch.as_deref().unwrap_or("the current head"),
            &head[..head.len().min(8)]
        )),
        (_, None) => {}
    }
    if receipt.pushed {
        output::item(&format!(
            "Pushed{}",
            receipt
                .branch_url
                .as_deref()
                .map_or(String::new(), |url| format!(": {url}"))
        ));
    } else if let Some(error) = &receipt.push_error {
        output::warning(&format!("push not confirmed: {error}"));
    } else if receipt.push_skipped_reason.as_deref() == Some("main_empty") {
        output::item("Not pushed yet: main is empty, so the branch goes up with its first commit");
    } else if let Some(reason) = &receipt.push_skipped_reason {
        output::item(&match reason.as_str() {
            "not_linked" => {
                "Not pushed: this repository isn't on a server yet. Run `oak push` here first"
                    .to_string()
            }
            "git_remote" => "`oak finish` there opens the pull request".to_string(),
            "no_local_head" => "Not pushed: there are no commits yet".to_string(),
            reason => format!("Not pushed ({reason})"),
        });
    }
    super::worktree::report_build_caches(&receipt.build_caches);
    output::item(&format!(
        "Next: cd {}",
        output::shell_quote(&receipt.worktree)
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::slugify;

    #[test]
    fn slugify_makes_short_branch_safe_names() {
        assert_eq!(slugify("Fix the login redirect!"), "fix-the-login-redirect");
        assert_eq!(slugify("  --Add   CSV export (v2)  "), "add-csv-export-v2");
        assert_eq!(slugify("日本語"), "");
        let long = slugify(
            "Refactor the authentication middleware so that sessions expire correctly everywhere",
        );
        assert!(long.len() <= 48, "{long}");
        assert!(!long.ends_with('-'));
        assert!(long.starts_with("refactor-the-authentication-middleware"));
    }
}
