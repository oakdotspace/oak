//! `oak start "<task summary>"` — begin an agent task in one step.
//!
//! 1. Name a branch after the summary (slugified; `-2`, `-3`, ... when the
//!    name is taken locally or on the remote), or use `--name`.
//! 2. Create it from latest available main with `oak switch -c` semantics
//!    (dirty files carried over; `--clean` discards them), at the newest
//!    commit on main that CI passed for the workflows that matter here (see
//!    [`super::ci::last_good`]), or main's head with `--tip` or when CI
//!    can't say.
//! 3. Set the branch description to the summary.
//! 4. Push it immediately so the task is visible on the server (skipped by
//!    `--no-push`, and when the checkout is not linked to a remote yet).
//!
//! A push failure does not undo the branch: the task has started, and the
//! receipt names what to retry.

use std::path::Path;

use oak_core::{MetadataKey, OakError, Repository, Result};
use serde::Serialize;

use crate::output;
use crate::remote_head::RemoteHeadSource;

use super::switch::BranchBase;

/// Longest generated branch name (before any `-N` dedupe suffix).
const MAX_SLUG_LEN: usize = 48;

#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub no_push: bool,
    pub clean: bool,
    /// Start from the newest commit good for these workflows; an empty list
    /// means the workflows covering this checkout. `None` (`--tip`): main's
    /// head.
    pub good: Option<Vec<String>>,
    /// `--good` was given: a good commit that can't be used fails the start
    /// rather than quietly falling back to main's head.
    pub good_asked: bool,
}

#[derive(Serialize)]
pub struct StartJson {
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
    /// and may be behind), `"cached"` (no check was possible, e.g. a
    /// git-backed repo; verified earlier), or `"local_only"` (a local head
    /// no remote ever vouched for: not linked, or seeded from the current
    /// branch because `main` is empty).
    pub base_head_source: &'static str,
    /// When `base_head` was last verified against the remote (RFC 3339);
    /// `null` when it never was.
    pub base_head_observed_at: Option<String>,
    /// Why `base_head` could not be verified, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_head_error: Option<String>,
    /// With `--good`: the workflows `base_head` had to be good for, the
    /// commit and how far it is behind main's head, or `fallback` saying why
    /// the task starts from main's head instead (`no_good_commit`,
    /// `no_workflows`, `not_reported`, `unreachable`, `not_linked`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub good: Option<super::ci::last_good::GoodBase>,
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

async fn remote_branch_exists(repo: &dyn Repository, name: &str) -> bool {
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
async fn dedupe(repo: &dyn Repository, base: &str) -> Result<String> {
    for n in 1..100 {
        let candidate = if n == 1 {
            base.to_string()
        } else {
            format!("{base}-{n}")
        };
        if repo.get_branch(&candidate)?.is_none() && !remote_branch_exists(repo, &candidate).await {
            return Ok(candidate);
        }
    }
    Ok(format!("{base}-{}", chrono::Utc::now().timestamp()))
}

/// Ask the remote for the newest commit good for `names`, or for the
/// workflows covering this checkout's directories when none are named (every
/// workflow for a full checkout). Never fails the start over CI: anything
/// but an unknown workflow name falls back to main's head.
async fn choose_good_base(
    repo: &dyn Repository,
    names: &[String],
) -> Result<super::ci::last_good::GoodBase> {
    let fallback = |reason| super::ci::last_good::GoodBase {
        workflows: names.to_vec(),
        commit: None,
        behind: None,
        fallback: Some(reason),
    };
    if !linked(repo) {
        return Ok(fallback("not_linked"));
    }
    // A view checkout holds view commits, not main's own, and the server
    // names a good commit by main's hash.
    if repo
        .get_metadata(MetadataKey::ViewSpec)?
        .is_some_and(|spec| !spec.trim().is_empty())
    {
        return Ok(fallback("view_checkout"));
    }
    let api = match super::ci::CiClient::from_open_repo(repo) {
        Ok(api) => api,
        Err(_) => return Ok(fallback("not_linked")),
    };
    let dirs: Vec<String> = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    )
    .map(|cone| cone.prefixes().to_vec())
    .unwrap_or_default();
    match super::ci::last_good::good_base(&api, names, &dirs).await {
        Ok(good) => Ok(good),
        Err(error @ OakError::InvalidArgument(_)) => Err(error),
        Err(error) => {
            output::vlog(&format!("start: last good commit unavailable ({error})"));
            Ok(fallback("unreachable"))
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

/// `oak start "<summary>" [--name NAME] [--no-push] [--clean] [--json]`.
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
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if super::mount::mount_dest_for(path).ok().flatten().is_some() {
        return Err(OakError::InvalidArgument(
            "a mount already has its own task branch; describe it with `oak desc \"<summary>\"` instead of `oak start`"
                .to_string(),
        ));
    }
    if json {
        output::route_narration_to_stderr();
    }

    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let branch = match name {
        Some(name) => {
            super::branch::validate_branch_name(name)?;
            if repo.get_branch(name)?.is_some() {
                return Err(OakError::BranchAlreadyExists(name.to_string()));
            }
            name.to_string()
        }
        None => {
            let slug = slugify(summary);
            if slug.is_empty() || slug == oak_core::DEFAULT_BRANCH {
                super::merge::next_open_personal_branch_name(repo.as_ref())?
            } else {
                super::branch::validate_branch_name(&slug)?;
                dedupe(repo.as_ref(), &slug).await?
            }
        }
    };
    let good = match &options.good {
        Some(names) => Some(choose_good_base(repo.as_ref(), names).await?),
        None => None,
    };
    drop(repo);
    let base_commit = good
        .as_ref()
        .and_then(|good| good.commit.as_deref())
        .map(|commit| {
            let commit = oak_core::Hash(commit.to_string());
            if options.good_asked {
                super::switch::BaseRequest::Required(commit)
            } else {
                super::switch::BaseRequest::Preferred(commit)
            }
        });

    // `oak switch -c` runs its own runtime for the main refresh, so it must
    // run off this one's worker threads.
    let policy = super::switch::WorktreePolicy::from_clean_flag(options.clean);
    let created = {
        let (path, branch) = (path.to_path_buf(), branch.clone());
        tokio::task::spawn_blocking(move || {
            super::switch::create_at(&path, &branch, policy, base_commit)
        })
        .await
        .map_err(|e| OakError::Io(std::io::Error::other(e)))??
    };
    let mut good = good;
    if let (Some(good), Some(_)) = (good.as_mut(), &created.base_dropped) {
        good.commit = None;
        good.behind = None;
        good.fallback = Some("base_unavailable");
    }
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
        // The server named this commit on main as good just now.
        BranchBase::Commit { head, main } => (
            Some(main.branch.clone()),
            Some(head.to_string()),
            RemoteHeadSource::VerifiedRemote.as_str(),
            main.observed_at_rfc3339(),
        ),
    };
    let base_description = main_observation.describe();
    let repo = ctx.open()?;
    repo.edit_branch_description(&branch, summary)?;

    let intended_head = repo.get_branch_head(&branch)?.map(|head| head.to_string());
    let is_linked = linked(repo.as_ref());
    let mut receipt = StartJson {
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
        good,
        recommended_next_commands: Vec::new(),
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
    } else if !is_linked {
        receipt.push_skipped_reason = Some("not_linked".to_string());
    } else {
        // Metadata visibility and content publication are separate outcomes.
        // A headless row is not a cloneable branch.
        match super::branch::edit_current_branch_json(path, summary, None).await {
            Ok(desc) => {
                receipt.metadata_synced = desc.remote_synced == serde_json::Value::Bool(true);
                if receipt.metadata_synced {
                    match super::push::run_for_start(path).await {
                        Ok(Some(head)) if intended_head.as_ref() == Some(&head) => {
                            receipt.pushed = true;
                            receipt.pushed_head = Some(head);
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

    if receipt.push_error.is_some() && receipt.recommended_next_commands.is_empty() {
        receipt
            .recommended_next_commands
            .push("oak push --json".to_string());
    }
    if !is_linked {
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
    match (&created.base, &receipt.base_head) {
        (BranchBase::Main(main), Some(head)) if main.is_verified() => output::item(&format!(
            "Based on main {} (verified against the remote)",
            &head[..head.len().min(8)]
        )),
        (BranchBase::Main(_), Some(head)) => output::item(&format!(
            "Based on local main {} — {base_description}",
            &head[..head.len().min(8)]
        )),
        (BranchBase::CurrentBranch { branch, .. }, Some(head)) => output::item(&format!(
            "Based on {} {} (main has no commits yet)",
            branch.as_deref().unwrap_or("the current head"),
            &head[..head.len().min(8)]
        )),
        (BranchBase::Commit { .. }, Some(head)) => {
            let good = receipt.good.as_ref();
            let behind = match good.and_then(|g| g.behind) {
                Some(0) | None => "main's head".to_string(),
                Some(1) => "1 commit behind main".to_string(),
                Some(n) => format!("{n} commits behind main"),
            };
            output::item(&format!(
                "Based on {} ({behind}), the newest commit good for {}",
                &head[..head.len().min(8)],
                good.map(|g| g.workflows.join(", "))
                    .filter(|names| !names.is_empty())
                    .unwrap_or_else(|| "every workflow".to_string())
            ));
        }
        (_, None) => {}
    }
    // By default only the fallbacks that say something about CI are worth a
    // line; without CI, starting from main's head is just what happens.
    if let Some(fallback) = receipt
        .good
        .as_ref()
        .and_then(|g| g.fallback)
        .filter(|f| options.good_asked || matches!(*f, "no_good_commit" | "base_unavailable"))
    {
        let dropped = created.base_dropped.as_deref().unwrap_or_default();
        output::warning(&format!(
            "Started from main's head, not a good commit: {}",
            match fallback {
                "no_good_commit" => "no recent commit on main is good for those workflows",
                "base_unavailable" => dropped,
                "no_workflows" => "no workflow covers this checkout",
                "not_linked" => "this checkout isn't linked to a remote",
                "unreachable" => "the remote couldn't be asked",
                "view_checkout" => "a checkout of chosen directories can't start behind main yet",
                _ => "the remote doesn't report last good commits here",
            }
        ));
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
    } else if let Some(reason) = &receipt.push_skipped_reason {
        output::item(&format!("Not pushed ({reason})"));
    }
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
