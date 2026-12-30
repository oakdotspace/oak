//! Shared work state for checkouts: progress, conflict paths, and the
//! next commands `oak status --json` recommends.

use std::collections::BTreeMap;
use std::path::Path;

use oak_core::{BranchStatus, Result};
use serde::Deserialize;
use serde::Serialize;

use crate::commands;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

const FINISH_COMMAND: &str = "oak finish --desc-file <file> --json";
const START_COMMAND: &str = "oak start \"<summary>\"";
const CHECKOUT_PUSH_RECEIPT_FILE: &str = "LAST_PUSHED_HEAD.json";

#[derive(Serialize, Deserialize)]
struct CheckoutPushReceipt {
    schema_version: u32,
    remote: String,
    owner: String,
    repo: String,
    branch: String,
    head: Option<String>,
    source: String,
    /// The heads of the other branches pushed from here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    earlier: BTreeMap<String, String>,
}

/// Whether a branch's head is on the server, as far as this checkout knows.
#[derive(Debug, PartialEq)]
pub(crate) enum BranchPublication {
    Pushed,
    NotPushed,
    /// This checkout never pushed the branch; another one may have.
    NotPushedFromHere,
}

/// Remember the exact branch/head accepted by a successful push. This is a
/// local receipt, not a claim that the remote can never move afterward.
pub(crate) fn record_checkout_push_success(
    oak_dir: &Path,
    remote: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    head: &str,
) -> Result<()> {
    let remote = commands::push::normalize_remote_url(remote).ok_or_else(|| {
        oak_core::OakError::InvalidArgument(
            "cannot persist pushed-head receipt for an invalid remote URL".to_string(),
        )
    })?;
    let mut earlier = BTreeMap::new();
    if let Some(last) = read_checkout_push_receipt(oak_dir, &remote, owner, repo) {
        earlier = last.earlier;
        earlier.extend(last.head.map(|head| (last.branch, head)));
        earlier.remove(branch);
    }
    let bytes = serde_json::to_vec(&CheckoutPushReceipt {
        schema_version: 2,
        remote,
        owner: owner.to_string(),
        repo: repo.to_string(),
        branch: branch.to_string(),
        head: Some(head.to_string()),
        source: "local_push_receipt".to_string(),
        earlier,
    })
    .map_err(|error| oak_core::OakError::Database(error.to_string()))?;
    crate::atomic_file::write_atomic(&oak_dir.join(CHECKOUT_PUSH_RECEIPT_FILE), bytes)
}

/// The head the last push from this checkout left on the server for this
/// branch, or `None` when there is no matching receipt.
fn load_checkout_pushed_head(
    oak_dir: &Path,
    remote: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Option<Option<String>> {
    let mut receipt = read_checkout_push_receipt(oak_dir, remote, owner, repo)?;
    if receipt.branch == branch {
        return Some(receipt.head);
    }
    receipt.earlier.remove(branch).map(Some)
}

fn read_checkout_push_receipt(
    oak_dir: &Path,
    remote: &str,
    owner: &str,
    repo: &str,
) -> Option<CheckoutPushReceipt> {
    let bytes = std::fs::read(oak_dir.join(CHECKOUT_PUSH_RECEIPT_FILE)).ok()?;
    let receipt: CheckoutPushReceipt = serde_json::from_slice(&bytes).ok()?;
    (receipt.schema_version == 2
        && matches!(
            receipt.source.as_str(),
            "local_push_receipt" | "remote_refresh_cache"
        )
        && receipt.remote == remote
        && receipt.owner == owner
        && receipt.repo == repo)
        .then_some(receipt)
}

/// Note that the server holds `branch` at `head`.
pub(crate) fn record_pushed(
    repo: &dyn oak_core::Repository,
    ctx: &crate::resolve::RepoContext,
    branch: &str,
    head: &oak_core::Hash,
) -> Result<()> {
    let Some(remote) = repo.get_metadata(oak_core::MetadataKey::RemoteUrl)? else {
        return Ok(());
    };
    let (owner, name) = commands::read_repo_identity(repo)?;
    record_checkout_push_success(&ctx.oak_dir, &remote, &owner, &name, branch, head.as_str())
}

/// Whether the last push of `branch` from this checkout left it at `head`.
pub(crate) fn pushed_from_here(
    repo: &dyn oak_core::Repository,
    ctx: &crate::resolve::RepoContext,
    branch: &str,
    head: &oak_core::Hash,
) -> Result<bool> {
    let state = branch_publication(repo, ctx, branch, Some(head))?;
    Ok(matches!(state, BranchPublication::Pushed))
}

/// For the human `oak status`: whether `branch`, at `head`, is on the server.
pub(crate) fn branch_publication(
    repo: &dyn oak_core::Repository,
    ctx: &crate::resolve::RepoContext,
    branch: &str,
    head: Option<&oak_core::Hash>,
) -> Result<BranchPublication> {
    if let Some(git) = commands::git_remote::of(&ctx.work_tree) {
        return Ok(match head {
            Some(head) if git.has_pushed(branch, head) => BranchPublication::Pushed,
            _ => BranchPublication::NotPushed,
        });
    }
    let remote = repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .as_deref()
        .and_then(commands::push::normalize_remote_url);
    let (Some(remote), Ok((owner, name))) = (remote, commands::read_repo_identity(repo)) else {
        return Ok(BranchPublication::NotPushed);
    };
    Ok(
        match load_checkout_pushed_head(&ctx.oak_dir, &remote, &owner, &name, branch) {
            Some(pushed) if pushed.as_deref() == head.map(oak_core::Hash::as_str) => {
                BranchPublication::Pushed
            }
            Some(_) => BranchPublication::NotPushed,
            None => BranchPublication::NotPushedFromHere,
        },
    )
}

/// What `oak status --json` recommends doing next, from local state only.
pub fn status_next_commands(
    repo: &dyn oak_core::Repository,
    ctx: &crate::resolve::RepoContext,
    branch_name: Option<&str>,
    branch: Option<&oak_core::Branch>,
    head: Option<&oak_core::Hash>,
    dirty: bool,
    progress: &output::ProgressStateJson,
) -> Result<Vec<String>> {
    let local_work_commit_count = match branch_name {
        Some(name) => commands::commit::unmerged_commit_count(repo, name)?,
        None => 0,
    };
    let branch_closed = branch.is_some_and(|branch| branch.status == BranchStatus::Closed);
    let branch_description_present = branch
        .and_then(|b| crate::crypt_state::readable(repo, b.description.clone()))
        .is_some_and(|d| !d.trim().is_empty());
    let repo_owner = repo.get_metadata(oak_core::MetadataKey::RepoOwner)?;
    let repo_name = repo.get_metadata(oak_core::MetadataKey::RepoName)?;
    let remote_url = repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .as_deref()
        .and_then(commands::push::normalize_remote_url);
    // Git signs in by itself.
    let git = commands::git_remote::of(&ctx.work_tree);
    let remote_configured =
        git.is_some() || repo_owner.is_some() && repo_name.is_some() && remote_url.is_some();
    let remote_auth_configured = git.is_some()
        || remote_url
            .as_deref()
            .is_some_and(|remote| finish_auth_configured(repo, remote));
    let pushed_head = match (branch_name, remote_url.as_deref(), &repo_owner, &repo_name) {
        (Some(branch), Some(remote), Some(owner), Some(name)) => {
            load_checkout_pushed_head(&ctx.oak_dir, remote, owner, name, branch)
        }
        (Some(branch), ..) => git
            .as_ref()
            .and_then(|git| git.pushed_head(branch))
            .map(Some),
        _ => None,
    };
    let local_head = head.map(ToString::to_string);
    let (needs_push, unpushed_commit_count) = match pushed_head {
        None => (local_work_commit_count > 0, local_work_commit_count),
        Some(pushed) => match (local_head.as_deref(), pushed.as_deref(), branch_name) {
            (Some(local), Some(pushed), _) if local == pushed => (false, 0),
            (Some(_), Some(pushed), Some(branch)) => {
                let count = repo
                    .get_commits_since(branch, Some(&oak_core::Hash(pushed.to_string())))
                    .map(|commits| commits.len())?;
                (true, count)
            }
            (Some(_), None, _) => (local_work_commit_count > 0, local_work_commit_count),
            _ => (false, 0),
        },
    };
    let finish_eligible = !progress.in_progress
        && branch_name.is_some()
        && !branch_closed
        && remote_configured
        && remote_auth_configured;
    let mut commands = checkout_next_commands(
        finish_eligible,
        branch_closed,
        progress.in_progress,
        dirty,
        needs_push,
        local_work_commit_count,
        unpushed_commit_count,
        remote_configured,
        remote_auth_configured,
        remote_url.as_deref(),
        &progress.next_commands,
    );
    // A branch with no work and no description is a fresh clone's personal
    // branch, not a task to finish.
    if !dirty
        && local_work_commit_count == 0
        && !branch_description_present
        && commands == [FINISH_COMMAND]
    {
        commands = vec![START_COMMAND.to_string()];
    }
    // A detached HEAD has nothing to commit onto, so the branch comes first.
    if branch_name.is_none() {
        for command in &mut commands {
            if command == "oak commit" {
                *command = "oak switch -c".to_string();
            }
        }
    }
    // Whenever there is local work to review, name the exact diff command.
    commands.extend(diff_evidence_commands(
        progress.in_progress,
        branch_closed,
        dirty,
        local_work_commit_count,
        branch_name,
    ));
    Ok(commands)
}

#[derive(Debug)]
pub struct CheckoutProgressState {
    pub sync_in_progress: bool,
    pub json: output::ProgressStateJson,
}

pub fn checkout_progress_state(ctx: &crate::resolve::RepoContext) -> CheckoutProgressState {
    let sync_in_progress =
        ctx.oak_dir.join("SYNC_HEAD").exists() || ctx.work_tree.join(".oak/SYNC_HEAD").exists();
    let mut json = output::ProgressStateJson::default();
    if let Some(interrupted) = crate::worktree_update::pending(&ctx.oak_dir) {
        // Checked first: until it is recovered, every other next step
        // (commit, continue, abort) is refused.
        json.in_progress = true;
        json.kind = Some("interrupted_update".to_string());
        json.interrupted_operation = Some(interrupted.operation.clone());
        json.detail = Some(interrupted.message);
        json.next_commands = interrupted.next_commands;
    } else if sync_in_progress {
        json.in_progress = true;
        json.kind = Some("sync".to_string());
        json.conflict_paths = sync_conflict_paths(&ctx.work_tree);
        json.next_commands = vec![
            "oak pull --continue".to_string(),
            "oak pull --abort".to_string(),
        ];
        let advice = ctx.open().and_then(|repo| {
            crate::paused_pull::pending(&ctx.oak_dir, &ctx.work_tree, repo.as_ref())
        });
        if let Ok(Some((_, advice))) = advice {
            json.detail = Some(advice.message);
            json.next_commands = advice.next_commands;
        }
    }
    CheckoutProgressState {
        sync_in_progress,
        json,
    }
}

/// Tier-1 diff-evidence commands for a checkout with local work: the
/// worktree diff when the tree is dirty, plus the committed-work branch
/// diff when the branch has commits. Both are named when both kinds of
/// work exist — a dirty tree must never hide committed work.
fn diff_evidence_commands(
    in_progress: bool,
    branch_closed: bool,
    dirty: bool,
    local_work_commit_count: usize,
    branch_name: Option<&str>,
) -> Vec<String> {
    let mut commands = Vec::new();
    if in_progress || branch_closed {
        return commands;
    }
    if dirty {
        commands.push("oak diff --json".to_string());
    }
    if local_work_commit_count > 0 {
        if let Some(branch) = branch_name {
            commands.push(format!(
                "oak diff {} --json",
                crate::output::shell_quote(branch)
            ));
        }
    }
    commands
}

#[allow(clippy::too_many_arguments)]
fn checkout_next_commands(
    finish_eligible: bool,
    branch_closed: bool,
    in_progress: bool,
    dirty: bool,
    needs_push: bool,
    local_work_commit_count: usize,
    unpushed_commit_count: usize,
    remote_configured: bool,
    remote_auth_configured: bool,
    remote_url: Option<&str>,
    progress_next_commands: &[String],
) -> Vec<String> {
    if in_progress {
        progress_next_commands.to_vec()
    } else if branch_closed {
        vec![START_COMMAND.to_string()]
    } else if remote_configured && !remote_auth_configured {
        let mut commands = vec![format!(
            "oak login --server {}",
            crate::output::shell_quote(remote_url.unwrap_or("https://oak.space"))
        )];
        if dirty {
            commands.push("oak commit".to_string());
        }
        commands
    } else if finish_eligible
        && remote_configured
        && (dirty || needs_push || unpushed_commit_count > 0)
    {
        let mut commands = vec![FINISH_COMMAND.to_string()];
        if dirty {
            commands.push("oak commit --push".to_string());
        }
        if needs_push || unpushed_commit_count > 0 {
            commands.push("oak push".to_string());
        }
        commands
    } else if dirty {
        vec!["oak commit".to_string()]
    } else if needs_push || unpushed_commit_count > 0 {
        vec![
            if remote_configured {
                "oak push".to_string()
            } else {
                commands::push::PUSH_REPO_PLACEHOLDER_COMMAND.to_string()
            },
            "oak merge".to_string(),
        ]
    } else if local_work_commit_count > 0 || finish_eligible {
        vec![FINISH_COMMAND.to_string()]
    } else {
        Vec::new()
    }
}

fn finish_auth_configured(repo: &dyn oak_core::Repository, remote: &str) -> bool {
    commands::credentials::effective_token_for_repository(remote, repo).is_some()
}

#[derive(Deserialize)]
struct SyncStateJson {
    #[serde(default)]
    conflict_paths: Vec<String>,
}

pub(crate) fn sync_conflict_paths(work_tree: &Path) -> Vec<String> {
    let path = work_tree.join(".oak/SYNC_STATE");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<SyncStateJson>(&raw)
        .map(|state| state.conflict_paths)
        .unwrap_or_default()
}

pub(crate) fn conflict_paths_for_path(path: &Path) -> Vec<String> {
    let Ok(ctx) = crate::resolve::resolve(path) else {
        return Vec::new();
    };
    if ctx.oak_dir.join("SYNC_HEAD").exists() || ctx.work_tree.join(".oak/SYNC_HEAD").exists() {
        return sync_conflict_paths(&ctx.work_tree);
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use oak_core::Repository;

    use super::*;

    /// What `oak status` says about a branch's commits: a push of another
    /// branch doesn't lose what this checkout knows about the first.
    #[test]
    fn a_branch_is_pushed_only_at_the_head_this_checkout_pushed() {
        let temp = tempfile::TempDir::new().unwrap();
        let oak_dir = temp.path().join(".oak");
        std::fs::create_dir_all(&oak_dir).unwrap();
        let repo = oak_core::SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();
        let ctx = crate::resolve::RepoContext {
            oak_dir: oak_dir.clone(),
            work_tree: temp.path().to_path_buf(),
        };
        let old = oak_core::hash_bytes(b"old");
        let new = oak_core::hash_bytes(b"new");
        let state =
            |branch: &str, head| branch_publication(&repo, &ctx, branch, Some(head)).unwrap();
        assert_eq!(state("one", &old), BranchPublication::NotPushed);

        for (key, value) in [
            (oak_core::MetadataKey::RemoteUrl, "https://oak.example"),
            (oak_core::MetadataKey::RepoOwner, "acme"),
            (oak_core::MetadataKey::RepoName, "demo"),
        ] {
            repo.set_metadata(key, value).unwrap();
        }
        assert_eq!(state("one", &old), BranchPublication::NotPushedFromHere);

        for branch in ["one", "two"] {
            record_checkout_push_success(
                &oak_dir,
                "https://oak.example",
                "acme",
                "demo",
                branch,
                old.as_str(),
            )
            .unwrap();
        }
        assert_eq!(state("one", &old), BranchPublication::Pushed);
        assert_eq!(state("two", &old), BranchPublication::Pushed);
        assert_eq!(state("one", &new), BranchPublication::NotPushed);
        assert_eq!(state("three", &old), BranchPublication::NotPushedFromHere);
    }

    #[test]
    fn diff_evidence_recommends_both_diffs_for_dirty_tree_with_commits() {
        // A dirty tree must not hide the branch's committed work: both the
        // worktree diff and the branch diff are tier-1 evidence.
        let commands = diff_evidence_commands(false, false, true, 2, Some("feature"));
        assert_eq!(commands, vec!["oak diff --json", "oak diff feature --json"]);
    }

    #[test]
    fn diff_evidence_recommends_single_diff_for_single_kind_of_work() {
        assert_eq!(
            diff_evidence_commands(false, false, true, 0, Some("feature")),
            vec!["oak diff --json"]
        );
        assert_eq!(
            diff_evidence_commands(false, false, false, 1, Some("feature")),
            vec!["oak diff feature --json"]
        );
        assert!(diff_evidence_commands(false, false, false, 0, Some("feature")).is_empty());
    }

    #[test]
    fn diff_evidence_stays_quiet_when_in_progress_or_closed() {
        assert!(diff_evidence_commands(true, false, true, 1, Some("feature")).is_empty());
        assert!(diff_evidence_commands(false, true, true, 1, Some("feature")).is_empty());
    }

    #[test]
    fn checkout_next_commands_start_a_new_task_for_closed_branch() {
        let commands =
            checkout_next_commands(false, true, false, false, true, 1, 1, true, true, None, &[]);

        assert_eq!(commands, vec![START_COMMAND]);
    }

    #[test]
    fn checkout_next_commands_preserve_progress_commands_for_closed_branch() {
        let progress_commands = vec![
            "oak pull --continue".to_string(),
            "oak pull --abort".to_string(),
        ];
        let commands = checkout_next_commands(
            false,
            true,
            true,
            false,
            true,
            1,
            1,
            true,
            true,
            None,
            &progress_commands,
        );

        assert_eq!(commands, progress_commands);
    }

    #[test]
    fn checkout_next_commands_stay_empty_when_idle() {
        let commands = checkout_next_commands(
            false,
            false,
            false,
            false,
            false,
            0,
            0,
            false,
            false,
            None,
            &[],
        );

        assert!(commands.is_empty());
    }
}
