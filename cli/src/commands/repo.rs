use crate::content::Content;
use std::fs;
use std::path::{Path, PathBuf};

use oak_core::protocol::{BranchPullData, PullResponse};
use oak_core::{
    Branch, BranchStatus, FileMode, Hash, ManifestEntry, MetadataKey, OakError, Result, SparseCone,
};
use oak_core::{Repository, SqliteRepository};
use serde::{Deserialize, Serialize};

use crate::output;

#[derive(Deserialize)]
struct RepoListResponse {
    repos: Vec<RepoInfo>,
}

#[derive(Deserialize)]
struct RepoInfo {
    name: String,
    description: Option<String>,
    owner: Option<String>,
}

/// Format a relative time string from an RFC3339 timestamp
fn format_relative_time(timestamp: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(timestamp) else {
        return String::new();
    };
    format_time_ago(dt.to_utc())
}

pub(crate) fn format_time_ago(at: chrono::DateTime<chrono::Utc>) -> String {
    let duration = chrono::Utc::now().signed_duration_since(at);

    if duration.num_days() > 365 {
        format!("{} year(s) ago", duration.num_days() / 365)
    } else if duration.num_days() > 30 {
        format!("{} month(s) ago", duration.num_days() / 30)
    } else if duration.num_days() > 0 {
        format!("{} day(s) ago", duration.num_days())
    } else if duration.num_hours() > 0 {
        format!("{} hour(s) ago", duration.num_hours())
    } else if duration.num_minutes() > 0 {
        format!("{} minute(s) ago", duration.num_minutes())
    } else {
        "just now".to_string()
    }
}

/// Upper bound on the `/api/repos` response body the listing will read.
const REPO_LIST_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Maximum rows `oak repo list` emits.
pub const REPO_LIST_MAX_LIMIT: usize = 5000;

#[derive(Deserialize)]
struct RepoListWireResponse {
    repos: Vec<RepoListWireRow>,
}

#[derive(Deserialize)]
struct RepoListWireRow {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    head: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    is_public: Option<bool>,
    #[serde(default)]
    updated_at: Option<String>,
}

/// One row of `oak repo list --json`.
#[derive(Debug, Serialize)]
pub struct RepoListEntryJson {
    /// Null when the server did not report an owner for this row.
    pub owner: Option<String>,
    pub name: String,
    /// `owner/name`, ready for `oak clone`; null when the owner is unknown.
    pub full_name: Option<String>,
    /// Head of the repository's default branch as reported by the server.
    pub default_branch_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_public: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub web_url: Option<String>,
}

/// `oak repo list --json`: read-only listing of the repositories the caller
/// can see on a remote (fb-165).
#[derive(Debug, Serialize)]
pub struct RepoListJson {
    pub schema_version: u32,
    pub remote: String,
    /// Org filter applied client-side; null lists every visible org.
    pub org: Option<String>,
    /// Whether a credential was sent. Without one the server lists only
    /// public repositories.
    pub authenticated: bool,
    pub repos: Vec<RepoListEntryJson>,
    pub count: usize,
    /// Rows matching the filter before `limit` was applied.
    pub total_count: usize,
    pub limit: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recommended_next_commands: Vec<String>,
}

/// One repository the caller can see, as Tab completion keeps it.
pub(crate) struct VisibleRepo {
    /// The owning org; `None` from servers that leave it out for your own.
    pub owner: Option<String>,
    pub name: String,
    pub description: Option<String>,
}

/// `GET /api/repos` reduced to names, bounded by `timeout`, for Tab
/// completion.
pub(crate) async fn fetch_visible_repos(
    remote: &str,
    token: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Vec<VisibleRepo>> {
    Ok(fetch_repo_rows(remote, token, timeout)
        .await?
        .into_iter()
        .map(|row| VisibleRepo {
            owner: row.owner,
            name: row.name,
            description: row.description,
        })
        .collect())
}

/// Fetch `GET /api/repos` with the caller's effective credential. The body is
/// bounded; 401/403 surface as the typed [`OakError::AuthRequired`].
async fn fetch_repo_rows(
    remote: &str,
    token: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Vec<RepoListWireRow>> {
    let client = crate::http::api_client();
    let mut request = client
        .get(format!("{remote}/api/repos"))
        .query(&[("sort", "name")])
        .timeout(timeout);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let transport = |error: reqwest::Error| {
        OakError::Http(format!(
            "repository listing from {}: {}",
            crate::http::redact_url_userinfo(remote),
            crate::http::transport_failure_reason(&error, timeout)
        ))
    };
    let mut resp = request.send().await.map_err(transport)?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(OakError::AuthRequired {
            remote: crate::http::redact_url_userinfo(remote),
            status: status.as_u16(),
        });
    }
    if status.is_redirection() {
        // A trusted host move is typed from the Location header alone.
        return Err(crate::http::server_error(resp).await);
    }
    if !status.is_success() {
        // Never echo the body: error pages can carry server diagnostics.
        return Err(OakError::Server(format!(
            "repository listing failed with HTTP {status}; the response body was omitted because remote diagnostics may contain secrets"
        )));
    }
    if resp
        .content_length()
        .is_some_and(|length| length > REPO_LIST_MAX_BYTES as u64)
    {
        return Err(OakError::Server(format!(
            "repository listing exceeds the {REPO_LIST_MAX_BYTES}-byte client bound"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        if chunk.len() > REPO_LIST_MAX_BYTES.saturating_sub(body.len()) {
            return Err(OakError::Server(format!(
                "repository listing exceeds the {REPO_LIST_MAX_BYTES}-byte client bound"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let list: RepoListWireResponse = serde_json::from_slice(&body).map_err(|_| {
        OakError::Server("the server returned an unreadable repository listing".to_string())
    })?;
    Ok(list.repos)
}

/// Build the `oak repo list` payload: fetch, filter to `org`, and bound to
/// `limit` rows (explicitly marked `truncated`).
pub async fn list_json(remote: &str, org: Option<&str>, limit: usize) -> Result<RepoListJson> {
    let remote = remote.trim_end_matches('/').to_string();
    let limit = limit.clamp(1, REPO_LIST_MAX_LIMIT);
    let token = super::credentials::effective_token(&remote);
    let rows = fetch_repo_rows(
        &remote,
        token.as_deref(),
        crate::http::read_only_probe_timeout(),
    )
    .await?;
    // Everything printed uses the remote without any URL userinfo.
    let remote = crate::http::redact_url_userinfo(&remote);
    let mut repos: Vec<RepoListEntryJson> = rows
        .into_iter()
        .map(|row| {
            let owner = row.owner.filter(|owner| !owner.is_empty());
            let full_name = owner.as_ref().map(|owner| format!("{owner}/{}", row.name));
            let web_url = full_name
                .as_deref()
                .map(|full_name| super::repo_web_url(&remote, full_name));
            RepoListEntryJson {
                owner,
                name: row.name,
                full_name,
                default_branch_head: row.head,
                description: row.description.filter(|d| !d.is_empty()),
                is_public: row.is_public,
                updated_at: row.updated_at,
                web_url,
            }
        })
        .filter(|row| org.is_none_or(|org| row.owner.as_deref() == Some(org)))
        .collect();
    let total_count = repos.len();
    let truncated = total_count > limit;
    repos.truncate(limit);
    let mut recommended_next_commands = Vec::new();
    if truncated {
        let mut command = format!(
            "oak repo list --json --server={} --limit {}",
            crate::output::shell_quote(&remote),
            total_count.min(REPO_LIST_MAX_LIMIT)
        );
        if let Some(org) = org {
            command.push_str(&format!(" --org={}", crate::output::shell_quote(org)));
        }
        recommended_next_commands.push(command);
    }
    if let Some(first) = repos.iter().find_map(|row| row.full_name.as_deref()) {
        // Name the listed remote: without it the clone would target the
        // default remote (and its credential), not the one listed here.
        recommended_next_commands.push(format!(
            "oak clone --shallow --server={} -- {}",
            crate::output::shell_quote(&remote),
            crate::output::shell_quote(first)
        ));
    }
    Ok(RepoListJson {
        schema_version: crate::work_state::SCHEMA_VERSION,
        remote,
        org: org.map(str::to_string),
        authenticated: token.is_some(),
        count: repos.len(),
        repos,
        total_count,
        limit,
        truncated,
        recommended_next_commands,
    })
}

/// List repositories on the server (human-readable).
pub async fn list(remote: &str, org: Option<&str>, limit: usize) -> Result<()> {
    let listing = list_json(remote, org, limit).await?;

    if listing.repos.is_empty() {
        output::info("No repositories found");
        if !listing.authenticated {
            output::info("Not logged in: only public repositories are listed. Run `oak login`.");
        }
        return Ok(());
    }

    for repo in &listing.repos {
        let label = repo.full_name.clone().unwrap_or_else(|| repo.name.clone());
        let head = repo
            .default_branch_head
            .as_deref()
            .map(|h| format!(" ({})", &h[..12.min(h.len())]))
            .unwrap_or_default();
        let updated = repo
            .updated_at
            .as_deref()
            .map(|t| format!(" [{}]", format_relative_time(t)))
            .unwrap_or_default();
        match repo.description.as_deref() {
            Some(desc) => output::print_line(&format!("{label}{head} - {desc}{updated}")),
            None => output::print_line(&format!("{label}{head}{updated}")),
        }
    }
    if listing.truncated {
        output::info(&format!(
            "Showing {} of {} repositories; pass --limit to see more.",
            listing.count, listing.total_count
        ));
    }

    Ok(())
}

#[derive(Clone)]
struct CloneChoice {
    owner: String,
    repo: String,
    label: String,
    detail: String,
}

/// A trusted host move hit during clone: there's no local repo to retarget
/// yet (the clone stores whichever remote it ends up using), so just carry
/// the old origin's login over — `get_token_for_server` keys off the server
/// URL — and let the caller retry against `origin`.
fn note_clone_remote_move(old_remote: &str, origin: &str) -> Result<()> {
    output::info(&format!(
        "Remote {old_remote} has moved to {origin}; retrying against the new origin"
    ));
    if super::credentials::migrate_server_credential(old_remote, origin)? {
        output::info(&format!("Carried your {old_remote} login over to {origin}"));
    }
    Ok(())
}

/// Interactive clone picker with the same explicit integrity policy accepted
/// by named Oak clones. The picker chooses an Oak repository before this
/// policy reaches preflight, so overrides do not need a positional repo name.
pub async fn clone_interactive_with_policy(
    remote: &str,
    cwd: &Path,
    shallow: bool,
    integrity_policy: super::integrity::CloneIntegrityPolicy,
) -> Result<()> {
    // The picker draws on stderr. Without a terminal, say what to pass
    // before asking the server for anything.
    if !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        return Err(OakError::InvalidArgument(
            "oak clone needs ORG/REPO without a terminal: `oak clone ORG/REPO [DIR]`. `oak repo list --json` lists the repositories you can read".to_string(),
        ));
    }
    // Follow a trusted host move before the picker, so both the repo list
    // and the clone below run against the new origin.
    let (remote, choices) = match fetch_clone_choices(remote).await {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            note_clone_remote_move(remote, &origin)?;
            let choices = fetch_clone_choices(&origin).await?;
            (origin, choices)
        }
        other => (remote.to_string(), other?),
    };
    let remote = remote.as_str();
    if choices.is_empty() {
        output::info("No repositories found.");
        return Ok(());
    }

    let items: Vec<super::repo_picker::PickerItem> = choices
        .iter()
        .map(|c| super::repo_picker::PickerItem {
            label: c.label.clone(),
            detail: c.detail.clone(),
            default_dest: cwd.join(&c.repo),
        })
        .collect();
    let (choice, dest) = match super::repo_picker::pick(&items, cwd)? {
        super::repo_picker::Outcome::Picked { index, dest } => (&choices[index], dest),
        super::repo_picker::Outcome::Quit => return Ok(()),
        // The terminal is already restored; exit the way an interrupted
        // shell command does (128 + SIGINT).
        super::repo_picker::Outcome::Interrupted => {
            output::set_exit_status(130);
            return Ok(());
        }
    };

    let spec = format!("{}/{}", choice.owner, choice.repo);
    clone_repo_sparse_on_branch_with_policy(
        remote,
        &spec,
        &dest,
        shallow,
        None,
        None,
        None,
        integrity_policy,
    )
    .await
}

async fn fetch_clone_choices(remote: &str) -> Result<Vec<CloneChoice>> {
    let client = crate::http::api_client();
    let token = super::credentials::effective_token(remote);

    let mut req = client
        .get(format!("{remote}/api/repos"))
        .query(&[("sort", "updated")]);
    if let Some(ref t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    if !resp.status().is_success() {
        return Err(crate::http::server_error(resp).await);
    }

    let list: RepoListResponse = resp
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    let mut choices = Vec::new();
    for repo in list.repos {
        let owner = repo.owner.clone().unwrap_or_else(|| {
            super::credentials::get_username_for_server(remote).unwrap_or_default()
        });
        if owner.is_empty() {
            continue;
        }
        let detail = repo
            .description
            .as_deref()
            .filter(|d| !d.is_empty())
            .unwrap_or_default()
            .to_string();
        choices.push(CloneChoice {
            owner: owner.clone(),
            repo: repo.name.clone(),
            label: format!("{}/{}", owner, repo.name),
            detail,
        });
    }
    Ok(choices)
}

/// Clone a repository from the server. `spec` is `owner/name`, or a bare
/// `name` — in which case the logged-in user's username (from credentials for
/// `remote`) is used as the owner, so `oak clone foo` works for repos in your
/// personal organization.
pub async fn clone_repo(remote: &str, spec: &str, dest: &Path, shallow: bool) -> Result<()> {
    clone_repo_sparse_on_branch(remote, spec, dest, shallow, None, None).await
}

/// Clone, optionally scoping the working tree to a [`SparseCone`] (a
/// Perforce-style partial clone; `None` is a full checkout), with an optional
/// branch selection. Capable servers bind and
/// materialize that branch directly; legacy servers retain the original
/// clone-then-fetch behavior. For shallow clones it also selects the single
/// history root fetched from the server.
pub async fn clone_repo_sparse_on_branch(
    remote: &str,
    spec: &str,
    dest: &Path,
    shallow: bool,
    sparse: Option<SparseCone>,
    branch: Option<&str>,
) -> Result<()> {
    clone_repo_sparse_on_branch_with_policy(
        remote,
        spec,
        dest,
        shallow,
        sparse,
        branch,
        None,
        super::integrity::CloneIntegrityPolicy::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn clone_repo_sparse_on_branch_with_policy(
    remote: &str,
    spec: &str,
    dest: &Path,
    shallow: bool,
    sparse: Option<SparseCone>,
    branch: Option<&str>,
    expected_head: Option<&str>,
    integrity_policy: super::integrity::CloneIntegrityPolicy,
) -> Result<()> {
    clone_repo_with_seed(
        remote,
        spec,
        dest,
        shallow,
        sparse,
        branch,
        expected_head,
        integrity_policy,
        false,
        false,
        None,
    )
    .await
}

/// Clone, optionally seeding verified content chunks from a local checkout
/// of the same repository (`--from`, fb-448). See [`super::clone_seed`].
#[allow(clippy::too_many_arguments)]
pub async fn clone_repo_with_seed(
    remote: &str,
    spec: &str,
    dest: &Path,
    shallow: bool,
    sparse: Option<SparseCone>,
    branch: Option<&str>,
    expected_head: Option<&str>,
    integrity_policy: super::integrity::CloneIntegrityPolicy,
    json: bool,
    detached: bool,
    seed_from: Option<&Path>,
) -> Result<()> {
    if detached && branch.is_some() {
        return Err(OakError::InvalidArgument(
            "clone --detached cannot be combined with --branch".to_string(),
        ));
    }
    // `--branch` means "switch to this working branch after clone". Main is
    // intentionally server-only, so reject it before credentials, network,
    // destination creation, or personal-branch initialization can happen.
    // A read-only main snapshot is the explicit detached mode with
    // `--expected-head`, which selects main on the wire only.
    if branch == Some("main") {
        return Err(OakError::InvalidArgument(
            "`main` only exists on the server. Omit `--branch main` to clone its current tree onto a fresh personal branch"
                .to_string(),
        ));
    }

    let username = super::credentials::get_username_for_server(remote);
    let (owner, name) = resolve_clone_spec(remote, spec, username.as_deref())?;
    // Validate the seed before any network request or destination mutation.
    let seed = seed_from
        .map(|from| super::clone_seed::CloneSeedSource::open(from, remote, &owner, &name, dest))
        .transpose()?;

    // A redirect to a trusted Oak host means the remote has moved; retry
    // once against the new origin. Safe to re-run from scratch: the failed
    // attempt's cleanup already removed the `.oak` dir it created.
    let options = CloneOptions {
        shallow,
        sparse,
        branch,
        // Proof and pull selection. A pinned `--detached` clone selects the
        // default branch on the wire while the local checkout stays detached
        // (`branch` remains the local working branch: none).
        selected_branch: branch
            .or((detached && expected_head.is_some()).then_some(oak_core::DEFAULT_BRANCH)),
        expected_head,
        integrity_policy,
        auth_token: super::integrity::effective_token(remote),
        json,
        detached,
        seed: seed.as_ref(),
    };
    match get_single_repo(remote, &owner, &name, dest, options.clone()).await {
        Err(OakError::RemoteMoved { origin }) if crate::http::is_trusted_origin(&origin) => {
            note_clone_remote_move(remote, &origin)?;
            let mut redirected_options = options;
            redirected_options.auth_token = super::integrity::effective_token(&origin);
            get_single_repo(&origin, &owner, &name, dest, redirected_options).await
        }
        result => result,
    }
}

/// Ask now for what [`clone_repo_with_seed`] asks for first. `repo` is
/// `owner/name`; an `ordinary` clone names no branch, head or paths. If the
/// clone turns out to go through a view, these answers are not used.
pub fn ask_clone_ahead(remote: &str, repo: &str, shallow: bool, ordinary: bool) {
    let token = super::integrity::effective_token(remote);
    super::integrity::ask_clone_preflight_ahead(remote, repo, shallow, ordinary, token.as_deref());
}

#[derive(Clone)]
struct CloneOptions<'a> {
    shallow: bool,
    sparse: Option<SparseCone>,
    branch: Option<&'a str>,
    selected_branch: Option<&'a str>,
    expected_head: Option<&'a str>,
    integrity_policy: super::integrity::CloneIntegrityPolicy,
    /// One normalized credential is bound to capability, proof, pull, and
    /// persisted metadata for the entire clone attempt.
    auth_token: Option<String>,
    json: bool,
    /// fb-68: land on a detached HEAD (no personal branch is created).
    detached: bool,
    /// fb-448: verified local content seed (`--from`).
    seed: Option<&'a super::clone_seed::CloneSeedSource>,
}

#[derive(Debug, Default, Serialize)]
struct CloneObjectCounts {
    commits: u64,
    trees: u64,
    blob_descriptors: u64,
}

#[derive(Debug, Default, Serialize)]
struct CloneChunkCounts {
    required_unique: u64,
    downloaded_unique: u64,
    downloaded_logical_bytes: u64,
    present_at_clone_start_unique: u64,
    reused_from_prior_phase_unique: u64,
    /// `--from` only: chunks stored from the local seed (hash-verified).
    seeded_from_local_unique: u64,
}

#[derive(Debug, Serialize)]
struct CloneMaterializationCounts {
    passes_observed: u64,
    path_counters_scope: &'static str,
    observed_eligible_paths: u64,
    written_paths: u64,
    logical_bytes: u64,
    restricted_paths: u64,
    known_lost_paths: u64,
    missing_required_paths: u64,
    observed_out_of_cone_paths: u64,
}

impl Default for CloneMaterializationCounts {
    fn default() -> Self {
        Self {
            passes_observed: 0,
            path_counters_scope: "final_clone_materialization",
            observed_eligible_paths: 0,
            written_paths: 0,
            logical_bytes: 0,
            restricted_paths: 0,
            known_lost_paths: 0,
            missing_required_paths: 0,
            observed_out_of_cone_paths: 0,
        }
    }
}

#[derive(Debug, Default, Serialize)]
struct ClonePhaseChunkCounts {
    required_unique: u64,
    downloaded_unique: u64,
    downloaded_logical_bytes: u64,
    valid_before_phase_fetch_unique: u64,
}

#[derive(Debug, Serialize)]
struct ClonePullPhase {
    name: &'static str,
    response_body_bytes: Option<u64>,
    counters_complete: bool,
    object_entries_received: CloneObjectCounts,
    chunks: ClonePhaseChunkCounts,
    materialization_passes: u64,
}

#[derive(Debug, Serialize)]
struct CloneHistoryRequest {
    mode: &'static str,
    depth: Option<u8>,
}

#[derive(Debug, Serialize)]
struct CloneMaterializationRequest {
    mode: &'static str,
    prefix_count: usize,
}

#[derive(Debug, Serialize)]
struct CloneReceiptRequest<'a> {
    history: CloneHistoryRequest,
    selected_branch: Option<&'a str>,
    expected_head: Option<&'a str>,
    materialization: CloneMaterializationRequest,
}

#[derive(Debug, Serialize)]
struct CloneReceiptRepository<'a> {
    origin: Option<String>,
    owner: &'a str,
    name: &'a str,
}

#[derive(Debug, Serialize)]
struct CloneReceiptResult {
    /// `null` for `--detached` (no branch was created; HEAD is detached).
    local_branch: Option<String>,
    detached: bool,
    head: Option<Hash>,
    manifest: Option<Hash>,
    acquisition_profile: &'static str,
    preflight_profile: &'static str,
    proof_scope: &'static str,
    snapshot_bound: bool,
    initial_pull_snapshot_bound: bool,
    selected_branch_snapshot_bound: Option<bool>,
    preflight_credential_disposition: &'static str,
}

#[derive(Debug, Serialize)]
struct CloneReceiptObserved {
    elapsed_ms: f64,
    pull_response_body_bytes_observed: u64,
    pull_phase_counters_complete: bool,
    pull_phases: Vec<ClonePullPhase>,
    object_entries_received: CloneObjectCounts,
    chunks: CloneChunkCounts,
    materialization: CloneMaterializationCounts,
}

#[derive(Debug, Serialize)]
struct CloneReceiptUnknown {
    field: &'static str,
    reason: &'static str,
}

#[derive(Debug, Serialize)]
struct CloneReceipt<'a> {
    schema_version: u8,
    operation: &'static str,
    repository: CloneReceiptRepository<'a>,
    request: CloneReceiptRequest<'a>,
    result: CloneReceiptResult,
    observed: CloneReceiptObserved,
    unknown: Vec<CloneReceiptUnknown>,
    /// `--from` only: what was reused from the local seed checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<super::clone_seed::CloneSeedReceipt>,
}

struct ClonePullRequest<'a> {
    remote: &'a str,
    owner: &'a str,
    name: &'a str,
    shallow: bool,
    branch: Option<&'a str>,
    selected_branch: Option<&'a str>,
    expected_head: Option<&'a str>,
    sparse: Option<&'a SparseCone>,
    auth_token: Option<&'a str>,
    snapshot_token: Option<&'a str>,
    known_loss_protocol: bool,
    sparse_materialization_v1: bool,
}

struct CloneDestinationGuard {
    repo_dir: PathBuf,
    oak_dir: PathBuf,
    remove_repo_dir: bool,
    armed: std::cell::Cell<bool>,
}

impl CloneDestinationGuard {
    fn new(repo_dir: PathBuf, oak_dir: PathBuf, remove_repo_dir: bool) -> Self {
        Self {
            repo_dir,
            oak_dir,
            remove_repo_dir,
            armed: std::cell::Cell::new(true),
        }
    }

    fn cleanup(&self) {
        if !self.armed.get() {
            return;
        }
        let result = if self.remove_repo_dir {
            fs::remove_dir_all(&self.repo_dir)
        } else {
            fs::remove_dir_all(&self.oak_dir)
        };
        if result.is_ok()
            || matches!(result, Err(ref error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            self.armed.set(false);
        }
    }

    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for CloneDestinationGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn validate_pull_missing_content(
    preflight: &std::collections::HashSet<String>,
    declared: &[oak_core::protocol::MissingContentData],
) -> Result<Vec<String>> {
    let (operator, retention) = split_pull_missing_content(declared)?;
    // Operator-adjudicated loss is bound into the preflight snapshot and has
    // to match it exactly. Retention-expired versions are policy the server
    // reports at pull time, and the selected head never needs them
    // (`validate_known_loss_absent_from_selected_head` checks).
    if &operator != preflight {
        return Err(OakError::Server(
            "pull missing_content did not exactly match the snapshot-bound integrity preflight; retry clone"
                .to_string(),
        ));
    }
    let mut ordered: Vec<String> = operator.into_iter().chain(retention).collect();
    ordered.sort();
    Ok(ordered)
}

fn validate_pinned_pull_selection(
    pull: &PullResponse,
    selected: Option<&super::integrity::SelectedBranchEvidence>,
) -> Result<Option<(String, oak_core::Hash)>> {
    let Some(selected) = selected else {
        return Ok(None);
    };
    let branches: Vec<_> = pull
        .branches
        .iter()
        .filter(|branch| branch.name == selected.name)
        .chain(
            pull.branch
                .iter()
                .filter(|branch| branch.name == selected.name),
        )
        .collect();
    let branch = branches.first().copied().ok_or_else(|| {
        OakError::Server(
            "pull omitted the snapshot-bound selected branch; clone was not created".to_string(),
        )
    })?;
    if branch.status != "open" {
        return Err(OakError::Server(
            "pull returned the snapshot-bound selected branch as non-open; clone was not created"
                .to_string(),
        ));
    }
    let head = oak_core::Hash::from_hex(&selected.head).map_err(|error| {
        OakError::Server(format!(
            "invalid snapshot-bound selected branch head: {error}"
        ))
    })?;
    if branches.iter().skip(1).any(|candidate| {
        candidate.description != branch.description
            || candidate.parent_branch != branch.parent_branch
            || candidate.status != branch.status
            || candidate.created_at != branch.created_at
            || candidate.close_reason != branch.close_reason
    }) {
        return Err(OakError::Server(
            "pull returned conflicting metadata for the snapshot-bound selected branch; clone was not created"
                .to_string(),
        ));
    }
    let matching_commits: Vec<_> = pull
        .commits
        .iter()
        .filter(|commit| commit.hash == selected.head)
        .collect();
    if matching_commits.len() != 1 {
        return Err(OakError::Server(format!(
            "pull omitted or duplicated selected branch '{}' exact head {}; clone was not created",
            selected.name, selected.head
        )));
    }
    let commit = super::pull::commit_from_pull_data(matching_commits[0]).map_err(|error| {
        OakError::Server(format!(
            "pull returned an invalid selected branch exact-head commit: {error}; clone was not created"
        ))
    })?;
    let root_matches = commit.manifest_hash == oak_core::Tree::empty_hash()
        || pull.trees.iter().any(|tree| {
            tree.hash == commit.manifest_hash.0
                && super::pull::wire_to_core_tree(tree)
                    .is_ok_and(|decoded| decoded.hash == commit.manifest_hash)
        });
    if !root_matches {
        return Err(OakError::Server(format!(
            "pull omitted selected branch '{}' exact-head manifest {}; clone was not created",
            selected.name, commit.manifest_hash
        )));
    }
    Ok(Some((selected.name.clone(), head)))
}

/// Every hash a pull declared missing, whatever the reason.
pub(super) fn parse_pull_missing_content(
    declared: &[oak_core::protocol::MissingContentData],
) -> Result<std::collections::HashSet<String>> {
    let (operator, retention) = split_pull_missing_content(declared)?;
    Ok(operator.into_iter().chain(retention).collect())
}

/// A pull's missing content as `(operator-adjudicated, retention-expired)`.
/// Any other reason, kind or a duplicate fails the pull.
pub(super) fn split_pull_missing_content(
    declared: &[oak_core::protocol::MissingContentData],
) -> Result<(
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
)> {
    let mut seen = std::collections::HashSet::with_capacity(declared.len());
    let mut operator = std::collections::HashSet::new();
    let mut retention = std::collections::HashSet::new();
    for item in declared {
        let bucket = match item.reason_code.as_str() {
            oak_core::protocol::OPERATOR_LOSS_REASON => &mut operator,
            oak_core::protocol::RETENTION_EXPIRED_REASON => &mut retention,
            _ => {
                return Err(OakError::Server(
                    "pull returned an invalid or duplicate missing_content item".to_string(),
                ))
            }
        };
        if item.kind != "blob"
            || oak_core::Hash::from_hex(&item.hash).is_err()
            || !seen.insert(item.hash.clone())
        {
            return Err(OakError::Server(
                "pull returned an invalid or duplicate missing_content item".to_string(),
            ));
        }
        bucket.insert(item.hash.clone());
    }
    Ok((operator, retention))
}

/// Whether a pull's answer came compressed as `body=zstd` asked.
fn pull_body_is_zstd(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .is_some_and(|kind| kind == oak_core::protocol::PULL_ZSTD_CONTENT_TYPE)
}

/// The JSON in a pull's zstd body.
fn decode_pull_body(body: &[u8]) -> Result<Vec<u8>> {
    zstd::decode_all(body)
        .map_err(|e| OakError::Http(format!("Failed to decompress server response: {e}")))
}

async fn request_clone_pull(
    client: &reqwest::Client,
    request: ClonePullRequest<'_>,
) -> Result<reqwest::Response> {
    let pull_url = if request.shallow {
        format!(
            "{}/api/{}/{}/pull?depth=1",
            request.remote, request.owner, request.name
        )
    } else {
        format!(
            "{}/api/{}/{}/pull",
            request.remote, request.owner, request.name
        )
    };
    let mut req = client.get(pull_url);
    if request.shallow {
        if let Some(branch) = request.branch {
            req = req.query(&[("branch_name", branch)]);
        }
    }
    if let Some(selected_branch) = request.selected_branch {
        req = req.query(&[("selected_branch", selected_branch)]);
    }
    if let Some(expected_head) = request.expected_head {
        req = req.query(&[("expected_head", expected_head)]);
    }
    if let Some(token) = request.auth_token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    if let Some(cone) = request.sparse {
        req = req.query(&[("paths", cone.prefixes().join(","))]);
    }
    if let (Some(held), Some(_)) = (held_view(), crate::http::active_view()) {
        req = req.query(&[(oak_core::protocol::HAVE_VIEW_PARAM, held)]);
    }
    if let Some(snapshot) = request.snapshot_token {
        req = req.query(&[("integrity_snapshot", snapshot)]);
    }
    if request.known_loss_protocol {
        req = req.query(&[(
            "known_loss_protocol",
            super::known_loss::KNOWN_LOSS_PROTOCOL,
        )]);
    }
    if request.sparse_materialization_v1 {
        req = req.query(&[(
            "sparse_materialization_protocol",
            super::integrity::SPARSE_MATERIALIZATION_PROTOCOL,
        )]);
    }
    // Retention-expired history is reported, not refused; older servers
    // ignore the parameter.
    req = req.query(&[("retention_protocol", oak_core::protocol::RETENTION_PROTOCOL)]);
    // What the client can rebuild is left out; older servers ignore it.
    req = req.query(&[("compact", oak_core::protocol::PULL_COMPACT_V1)]);
    req = req.query(&[("body", oak_core::protocol::PULL_BODY_ZSTD)]);
    // The request URL carries the server-issued admission token, so it is
    // never echoed: not when it is too large to send, and not in a transport
    // error (the HTTP client would otherwise name the whole URL).
    let http_error = |error: reqwest::Error| {
        OakError::Http(format!(
            "{} (GET {}/api/{}/{}/pull)",
            error.without_url(),
            crate::http::redact_url_userinfo(request.remote),
            request.owner,
            request.name
        ))
    };
    let pull = req.build().map_err(http_error)?;
    if let Some(snapshot) = request.snapshot_token {
        let url_bytes = pull.url().as_str().len();
        if url_bytes > MAX_REQUEST_URL_BYTES {
            return Err(clone_admission_token_too_large(
                &format!("{}/{}", request.owner, request.name),
                snapshot.len(),
                url_bytes,
                request.shallow,
            ));
        }
    }
    client.execute(pull).await.map_err(http_error)
}

/// The longest request URL the HTTP client can send (the `http` crate's
/// `Uri` limit). A longer one fails inside the client with an error that
/// names the whole URL.
const MAX_REQUEST_URL_BYTES: usize = u16::MAX as usize - 1;

/// The typed refusal for a clone whose server-issued admission token cannot
/// be sent back in the pull URL (fb-621: servers that encode every branch
/// head into the token). Never echoes the token, and never downgrades the
/// clone: the shallow form is only recommended, as the caller's own
/// invocation plus `--shallow`.
fn clone_admission_token_too_large(
    repo: &str,
    token_bytes: usize,
    url_bytes: usize,
    shallow: bool,
) -> OakError {
    let recommended_next_commands: Vec<String> = if shallow {
        Vec::new()
    } else {
        crate::output::invoked_clone_shallow_retry()
            .into_iter()
            .collect()
    };
    // Agents run `recommended_next_commands` verbatim, so the message must
    // say that the retry is a different, smaller result.
    const SHALLOW_IS_NOT_FULL: &str = "it fetches only the newest commit with no earlier history, so it is NOT equivalent to the full clone that was requested, and it is never attempted automatically";
    let next = match recommended_next_commands.first() {
        Some(command) => format!(
            " The only clone this server can currently admit is a shallow one: {SHALLOW_IS_NOT_FULL}. If a clone without history is acceptable: {command}"
        ),
        None if shallow => String::new(),
        None => format!(
            " The only clone this server can currently admit is a shallow one (`oak clone --shallow`): {SHALLOW_IS_NOT_FULL}."
        ),
    };
    OakError::CloneAdmissionTokenTooLarge {
        detail: format!(
            "the server's clone admission token for '{repo}' is {token_bytes} bytes, which makes the pull request URL {url_bytes} bytes (limit {MAX_REQUEST_URL_BYTES}). The token grows with the repository's branch count on this server; a full clone needs a server that issues compact admission tokens (upgrade the server). Nothing was downloaded and no clone was created.{next}"
        ),
        recommended_next_commands,
    }
}

fn resolve_clone_spec(
    remote: &str,
    spec: &str,
    username: Option<&str>,
) -> Result<(String, String)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(OakError::Server(
            "Repository spec is empty; expected '<repo>' or '<org>/<repo>'".to_string(),
        ));
    }

    let resolved = if spec.contains('/') {
        spec.to_string()
    } else {
        match username {
            Some(username) => format!("{username}/{spec}"),
            None => {
                return Err(OakError::Server(format!(
                    "No login for {remote}; run `oak login` first, or specify the org explicitly (e.g. `<org>/{spec}`)"
                )));
            }
        }
    };

    super::parse_owner_repo(&resolved)
}

/// Clone a single repo from the server.
///
/// `shallow` selects between a full clone (the default — the entire history)
/// and a shallow clone that fetches only the newest commit on the selected
/// branch (the default branch when none is selected), like `git clone
/// --depth=1`. The selected commit's manifest is complete, but local history
/// plus preflight and recovery scope are intentionally narrower.
async fn get_single_repo(
    remote: &str,
    owner: &str,
    name: &str,
    dest: &Path,
    options: CloneOptions<'_>,
) -> Result<()> {
    let started = std::time::Instant::now();
    let CloneOptions {
        shallow,
        sparse,
        branch,
        selected_branch: selection,
        expected_head,
        integrity_policy,
        auth_token,
        json,
        detached,
        seed,
    } = options;
    let client = crate::http::api_client();

    // Prove the requested history is servable before creating any destination
    // state or beginning the bulk pull download. Older servers return 404 for
    // this append-only endpoint and retain the legacy pull behavior.
    // Full clone downloads the all-history snapshot. Only a shallow clone
    // narrows the server-side history root to the selected branch, so its
    // history proof must use the same scope. Capable servers independently
    // bind either shape to the requested selected-branch identity.
    let preflight_branch = shallow.then_some(selection).flatten();
    let mut preflight = super::integrity::preflight_clone_acquisition_with_policy_and_token(
        remote,
        &format!("{owner}/{name}"),
        shallow,
        preflight_branch,
        selection,
        expected_head,
        detached,
        sparse.as_ref().map(SparseCone::prefixes),
        integrity_policy,
        auth_token.as_deref(),
    )
    .await?;

    // Create destination directory
    let repo_dir = dest.to_path_buf();
    let oak_dir = repo_dir.join(".oak");

    // Check if a repository already exists at this location
    if oak_dir.exists() {
        return Err(OakError::RepoAlreadyExists);
    }

    // If we created the destination, we'll remove it on failure. If it was
    // already there (e.g. the user passed `.`), leave it alone — removing the
    // user's existing directory is rarely what they want and on some platforms
    // fails outright (e.g. removing the current working directory).
    let we_created_dest = !repo_dir.exists();
    if !we_created_dest {
        let metadata = fs::symlink_metadata(&repo_dir)?;
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || fs::read_dir(&repo_dir)?.next().transpose()?.is_some()
        {
            return Err(OakError::InvalidArgument(format!(
                "clone destination '{}' is not empty or is not a plain directory (files and symlinks are refused)",
                repo_dir.display()
            )));
        }
    }
    fs::create_dir_all(&repo_dir)?;
    let destination_guard =
        CloneDestinationGuard::new(repo_dir.clone(), oak_dir.clone(), we_created_dest);
    let cleanup = || destination_guard.cleanup();

    // Initialize local repo
    fs::create_dir_all(&oak_dir)?;
    let clone_marker = oak_dir.join("CLONE_IN_PROGRESS");
    fs::write(
        &clone_marker,
        "clone has not finished publishing refs and working tree\n",
    )?;

    let db_path = oak_dir.join("oak.db");
    let repo = SqliteRepository::open(&db_path)?;

    // Save remote URL, owner, and repo name
    super::credentials::set_repository_remote(&repo, remote)?;
    super::credentials::remember_withheld_server(&repo, remote)?;
    repo.set_metadata(MetadataKey::RepoOwner, owner)?;
    repo.set_metadata(MetadataKey::RepoName, name)?;

    // Persist the sparse cone before materializing so `write_working_directory`
    // (and every later command) scopes the working tree to it.
    if let Some(ref cone) = sparse {
        repo.set_metadata(MetadataKey::SparsePaths, &cone.to_metadata())?;
    }

    if !json {
        output::info(&format!("Cloning '{owner}/{name}' from {remote}..."));
    }

    // Full clone by default: omit `depth` so the server returns the entire
    // history. `--shallow` asks for just the newest commit on the selected
    // branch (or the default branch when none was selected).
    let mut resp = request_clone_pull(
        &client,
        ClonePullRequest {
            remote,
            owner,
            name,
            shallow,
            branch: selection,
            selected_branch: preflight
                .selected_branch
                .as_ref()
                .map(|selected| selected.name.as_str()),
            expected_head,
            sparse: sparse.as_ref(),
            auth_token: auth_token.as_deref(),
            snapshot_token: preflight.snapshot_token.as_deref(),
            known_loss_protocol: preflight.snapshot_token.is_some(),
            sparse_materialization_v1: preflight.sparse_materialization_v1,
        },
    )
    .await?;

    if resp.status().as_u16() == 404 {
        cleanup();
        return Err(OakError::RemoteRepoNotFound(format!("{owner}/{name}")));
    }

    // A branch moved between proof and pull. Re-prove once with the exact
    // bound credential and requested scope; never reuse or weaken the stale
    // snapshot. A second race is surfaced so clone work remains finite.
    if resp.status().as_u16() == 412 {
        if expected_head.is_some() {
            cleanup();
            return Err(OakError::Server(
                "repository snapshot or selected branch changed after exact-head preflight; the exact pinned clone was not acquired"
                    .to_string(),
            ));
        }
        preflight = super::integrity::preflight_clone_acquisition_with_policy_and_token(
            remote,
            &format!("{owner}/{name}"),
            shallow,
            preflight_branch,
            selection,
            None,
            detached,
            sparse.as_ref().map(SparseCone::prefixes),
            integrity_policy,
            auth_token.as_deref(),
        )
        .await
        .inspect_err(|_| cleanup())?;
        resp = request_clone_pull(
            &client,
            ClonePullRequest {
                remote,
                owner,
                name,
                shallow,
                branch: selection,
                selected_branch: preflight
                    .selected_branch
                    .as_ref()
                    .map(|selected| selected.name.as_str()),
                expected_head: None,
                sparse: sparse.as_ref(),
                auth_token: auth_token.as_deref(),
                snapshot_token: preflight.snapshot_token.as_deref(),
                known_loss_protocol: preflight.snapshot_token.is_some(),
                sparse_materialization_v1: preflight.sparse_materialization_v1,
            },
        )
        .await
        .inspect_err(|_| cleanup())?;
        if resp.status().as_u16() == 412 {
            cleanup();
            return Err(OakError::Server(
                "repository branches changed again during clone; retry to prove a stable snapshot"
                    .to_string(),
            ));
        }
    }

    if !resp.status().is_success() {
        cleanup();
        // A waived (inconclusive) preflight cannot carry an operator-
        // adjudicated loss disposition; capable servers refuse that pull with
        // a truthful 409 instead of a retry-inviting 412. It is the same
        // inconclusive outcome as the preflight itself, so it keeps exit 8.
        if resp.status() == reqwest::StatusCode::CONFLICT
            && preflight.disposition == super::integrity::ClonePreflightDisposition::BudgetOverride
        {
            let text = crate::http::error_text(resp).await;
            if text.contains("inconclusive integrity proof") {
                let shallow_retry = super::integrity::clone_retry_command(
                    remote,
                    &format!("{owner}/{name}"),
                    super::integrity::CloneRetrySelection {
                        shallow,
                        branch: selection,
                        detached,
                        expected_head,
                        paths: sparse.as_ref().map(SparseCone::prefixes),
                    },
                    super::integrity::CloneRetry::Shallow,
                );
                return Err(OakError::IntegrityInconclusive {
                    detail: format!(
                        "clone stopped before materializing anything: {text}. Next: {shallow_retry}"
                    ),
                    recommended_next_commands: vec![shallow_retry],
                });
            }
            return Err(OakError::Server(text));
        }
        return Err(crate::http::server_error(resp).await);
    }

    if preflight.credential_accepted {
        // Only a key somebody passed is the checkout's own. A login stays in
        // the credentials file, so logging out, or in as someone else,
        // reaches every checkout.
        if let Some(token) = super::credentials::environment_key_for(remote) {
            super::credentials::store_repository_key(&repo, remote, &token)?;
        }
    } else if auth_token.is_some() {
        output::warning(
            "The presented credential was not accepted; clone proceeded anonymously and the rejected credential was not persisted",
        );
    }

    // Stream the response body with a progress bar. The server may or may not
    // send Content-Length — fall back to a byte-counting spinner when unknown.
    let total_bytes = resp.content_length();
    let zstd = pull_body_is_zstd(&resp);
    let download_pb = match total_bytes {
        Some(total) => {
            let pb = indicatif::ProgressBar::new(total);
            pb.set_style(
                indicatif::ProgressStyle::default_bar()
                    .template(
                        "  Downloading [{bar:30.cyan/dim}] {bytes}/{total_bytes} ({bytes_per_sec})",
                    )
                    .unwrap()
                    .progress_chars("━╸─"),
            );
            pb
        }
        None => {
            let pb = indicatif::ProgressBar::new_spinner();
            pb.set_style(
                indicatif::ProgressStyle::default_spinner()
                    .template("  Downloading {spinner} {bytes} ({bytes_per_sec})")
                    .unwrap(),
            );
            pb.enable_steady_tick(std::time::Duration::from_millis(80));
            pb
        }
    };

    // Cap initial preallocation so an untrusted or corrupted Content-Length
    // header cannot OOM-abort the process before bytes arrive.
    const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;
    let mut body_buf: Vec<u8> = match total_bytes {
        Some(t) => Vec::with_capacity(t.min(MAX_PREALLOC_BYTES) as usize),
        None => Vec::new(),
    };
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                body_buf.extend_from_slice(&chunk);
                download_pb.inc(chunk.len() as u64);
            }
            Ok(None) => break,
            Err(e) => {
                download_pb.finish_and_clear();
                cleanup();
                return Err(OakError::Http(e.to_string()));
            }
        }
    }
    download_pb.finish_and_clear();

    if zstd {
        body_buf = decode_pull_body(&body_buf).inspect_err(|_| cleanup())?;
    }
    let pull_response_body_bytes = body_buf.len() as u64;
    let mut pull_resp: PullResponse = serde_json::from_slice(&body_buf)
        .map_err(|e| OakError::Http(format!("Failed to parse server response: {e}")))
        .inspect_err(|_| cleanup())?;
    oak_core::protocol::expand_compact_pull(&mut pull_resp)
        .map_err(|e| OakError::Server(format!("invalid compact pull response: {e}")))
        .inspect_err(|_| cleanup())?;
    drop(body_buf);
    if let Some(target) = super::access::RepoTarget::for_endpoint(
        remote,
        &format!("{owner}/{name}"),
        auth_token.as_deref(),
    ) {
        crate::crypt_state::refresh(
            &repo,
            &target,
            pull_resp.encrypted_paths.as_deref(),
            crate::crypt_state::WhenLocked::Store,
        )
        .await
        .inspect_err(|_| cleanup())?;
    }

    let pinned_selection =
        validate_pinned_pull_selection(&pull_resp, preflight.selected_branch.as_ref())
            .inspect_err(|_| cleanup())?;

    let known_lost = validate_pull_missing_content(
        &preflight.known_lost_blob_hashes,
        &pull_resp.missing_content,
    )
    .inspect_err(|_| cleanup())?;
    let response_head = pull_resp
        .head
        .as_deref()
        .map(oak_core::Hash::from_hex)
        .transpose()
        .map_err(|error| OakError::Server(format!("invalid pull response head: {error}")))?;
    let content_head = pinned_selection
        .as_ref()
        .map(|(_, head)| head)
        .or(response_head.as_ref());
    let never_at_head = super::pull::never_at_head(
        &pull_resp.missing_content,
        pinned_selection.as_ref().map(|(name, _)| name.as_str()),
    )
    .inspect_err(|_| cleanup())?;
    super::pull::validate_known_loss_absent_from_selected_head(
        &repo,
        &pull_resp,
        content_head,
        &never_at_head,
    )
    .inspect_err(|_| cleanup())?;
    super::known_loss::record_known_lost_blobs(&repo, &known_lost).inspect_err(|_| cleanup())?;
    super::known_loss::report_history(&pull_resp.missing_content);

    // Path permissions: remember which blobs the server withheld as
    // restricted BEFORE materializing, so `write_working_directory` (and
    // later status/commit) can skip those files with an access message
    // instead of failing the clone as corrupt.
    super::restricted::record_restricted_blobs(&repo, &pull_resp.restricted_blobs)
        .inspect_err(|_| cleanup())?;

    // Fetch blob bytes (chunks → R2) and write `blobs` + `blob_chunks`
    // rows. Shared with `oak pull` via `pull::fetch_and_store_blobs`.
    // FK enforcement is off for the whole import (see `FkGuard` in
    // `store_pull_response`) — re-acquire that guard here for the blob
    // phase too, since chunks → blob_chunks references rely on rows in
    // an order the bulk import doesn't guarantee.
    repo.set_foreign_keys(false)?;
    let _fk_guard = super::FkGuard { repo: &repo };
    // The server left out what the replaced checkout holds: copy it over
    // before anything reads the trees. Without a seed there is nowhere to
    // copy from, which only a server ignoring our request could cause.
    if pull_resp
        .view
        .as_ref()
        .is_some_and(|view| view.held_view_applied)
    {
        let filled = match seed {
            Some(seed) => seed.fill_held_objects(&repo, &pull_resp),
            None => Err(OakError::Server(
                "the server left out held objects, but there is no checkout to copy them from"
                    .to_string(),
            )),
        }
        .inspect_err(|_| cleanup())?;
        output::vlog(&format!(
            "clone: copied {} tree(s) and {} blob(s) ({} bytes) from the replaced checkout",
            filled.trees, filled.blobs, filled.bytes
        ));
    }
    let seed_receipt = match seed {
        Some(seed) => {
            let mut receipt = seed.receipt();
            seed.seed_chunks(&repo, &pull_resp.blobs, &mut receipt)
                .inspect_err(|_| cleanup())?;
            Some(receipt)
        }
        None => None,
    };
    // The tree this clone will check out is known already, so its files are
    // written as they arrive.
    let early = plan_early_files(&repo, &repo_dir, &pull_resp, content_head)
        .inspect_err(|_| cleanup())?
        .map(std::sync::Arc::new);
    let initial_blob_stats = super::pull::fetch_and_store_blobs_with_stats(
        &repo,
        &pull_resp.blobs,
        super::pull::BlobFetchContext {
            client: &client,
            remote,
            owner,
            name,
            api_key: auth_token.as_deref(),
            emit_human_output: !json,
            early: early.as_ref(),
        },
    )
    .await
    .inspect_err(|_| cleanup())?;
    drop(_fk_guard);

    let mut objects_received = CloneObjectCounts {
        commits: pull_resp.commits.len() as u64,
        trees: pull_resp.trees.len() as u64,
        blob_descriptors: pull_resp.blobs.len() as u64,
    };
    let commit_count = store_pull_response(&repo, &pull_resp)
        .await
        .inspect_err(|_| cleanup())?;
    let mut legacy_pull_stats: Option<super::pull::PullAcquisitionStats> = None;
    let mut legacy_additional_fetch_unmeasured = false;

    // A negotiated selected-branch acquisition publishes that server branch
    // directly. Unselected and legacy clones retain the longstanding local
    // branch behavior.
    if let Some(expected) = expected_head {
        // An exact pin must have produced snapshot-bound selected-branch
        // evidence that names that very head; never fall back to whatever
        // head the pull happened to serve.
        // A view clone holds view commits; its pull maps each to the full
        // commit it was derived from, which `--expected-head` may name.
        let bound = pinned_selection.as_ref().is_some_and(|(_, head)| {
            let head = head.to_string();
            head == expected
                || pull_resp.view.as_ref().is_some_and(|view| {
                    view.commits
                        .iter()
                        .any(|m| m.view_hash == head && m.full_hash == expected)
                })
        });
        if !bound {
            cleanup();
            return Err(OakError::Server(
                "pull did not prove the pinned --expected-head as the selected branch head; clone was not created"
                    .to_string(),
            ));
        }
    }
    let chosen_head = if let Some((branch, head)) = pinned_selection {
        if repo.get_commit(&head).inspect_err(|_| cleanup())?.is_none() {
            cleanup();
            return Err(OakError::Server(format!(
                "selected branch '{branch}' exact head {head} was not imported"
            )));
        }
        repo.set_branch_head(&branch, &head)
            .inspect_err(|_| cleanup())?;
        if detached {
            // Pinned detached: the server's default branch is mirrored as a
            // ref, but HEAD stays detached at the proof's exact head and no
            // personal or working branch exists.
            repo.set_current_branch("").inspect_err(|_| cleanup())?;
        } else {
            repo.set_current_branch(&branch)
                .inspect_err(|_| cleanup())?;
        }
        Some(head)
    } else if let Some(branch) = branch {
        let branch_data = repo.get_branch(branch).inspect_err(|_| cleanup())?;
        if branch_data
            .as_ref()
            .is_none_or(|branch| branch.status != BranchStatus::Open)
        {
            return Err(OakError::Server(format!(
                "legacy pull omitted open selected branch '{branch}'; clone was not created"
            )));
        }
        let head = match repo.get_branch_head(branch).inspect_err(|_| cleanup())? {
            Some(head) => Some(head),
            None => {
                // Pre-acquisition servers expose branch-specific content
                // through the ordinary pull endpoint. Preserve the old
                // clone-then-switch behavior inside the guarded destination:
                // pull the selected branch before consulting its head
                // endpoint (a branch with its own commit is resolved by this
                // pull and never needs the latter request).
                let lock = crate::workdir_lock::WorkdirLock::acquire(&oak_dir)
                    .inspect_err(|_| cleanup())?;
                legacy_pull_stats = Some(
                    super::pull::pull_async_with_stats(
                        &lock,
                        &repo,
                        remote,
                        &format!("{owner}/{name}/pull"),
                        Some(branch),
                        None,
                        false,
                        &repo_dir,
                        auth_token.as_deref(),
                        !json,
                        super::pull::PullWorktreeMode::DeferToClone,
                    )
                    .await
                    .inspect_err(|_| cleanup())?,
                );
                drop(lock);

                let refreshed = repo.get_branch(branch).inspect_err(|_| cleanup())?;
                if refreshed
                    .as_ref()
                    .is_none_or(|branch| branch.status != BranchStatus::Open)
                {
                    return Err(OakError::Server(format!(
                        "legacy selected branch '{branch}' is no longer open; clone was not created"
                    )));
                }

                if let Some(head) = repo.get_branch_head(branch).inspect_err(|_| cleanup())? {
                    Some(head)
                } else {
                    let endpoint = format!("{owner}/{name}");
                    let head = super::push::fetch_remote_branch_head(
                    &client,
                    remote,
                    &endpoint,
                    branch,
                    auth_token.as_deref(),
                )
                .await
                .inspect_err(|_| cleanup())?
                .ok_or_else(|| {
                    OakError::Server(format!(
                        "legacy selected branch '{branch}' has no remote head; clone was not created"
                    ))
                })?;
                    if repo.get_commit(&head).inspect_err(|_| cleanup())?.is_none() {
                        // A branch with no commits of its own points at its main
                        // seed. The branch pull can name that head without
                        // carrying the main commit, matching the longstanding
                        // switch fallback.
                        legacy_additional_fetch_unmeasured = true;
                        // Head-only first (the seed is normally main's head);
                        // an older seed is only reachable through main's
                        // ancestry, so fall back to the complete backfill.
                        for need in [
                            super::sync::AncestryNeed::HeadOnly,
                            super::sync::AncestryNeed::Complete,
                        ] {
                            super::sync::fetch_parent_from_server_with_remote_quiet(
                                &repo,
                                oak_core::DEFAULT_BRANCH,
                                Some(remote),
                                json,
                                need,
                            )
                            .await
                            .inspect_err(|_| cleanup())?;
                            if repo.get_commit(&head).inspect_err(|_| cleanup())?.is_some() {
                                break;
                            }
                        }
                    }
                    if repo.get_commit(&head).inspect_err(|_| cleanup())?.is_none() {
                        return Err(OakError::Server(format!(
                        "legacy selected branch '{branch}' moved to unavailable head {head}; clone was not created"
                    )));
                    }
                    repo.set_branch_head(branch, &head)
                        .inspect_err(|_| cleanup())?;
                    Some(head)
                }
            }
        };
        repo.set_current_branch(branch).inspect_err(|_| cleanup())?;
        head
    } else if detached {
        let head = detached_clone_head(&repo).inspect_err(|_| cleanup())?;
        repo.set_current_branch("").inspect_err(|_| cleanup())?;
        Some(head)
    } else {
        let chosen_name = super::init::default_local_branch_name();
        let branch = prepare_personal_branch(&repo, &chosen_name).inspect_err(|_| {
            cleanup();
        })?;
        repo.get_branch_head(&branch).inspect_err(|_| cleanup())?
    };

    // Materialize the working tree from the chosen branch's head. This
    // happens AFTER `prepare_personal_branch` so the on-disk files reflect
    // the branch the user actually landed on — not whichever branch
    // happened to be picked by `store_pull_response`'s scan.
    let mut materialization = if let Some(ref head) = chosen_head {
        repo.set_head(head).inspect_err(|_| cleanup())?;
        let mut stats = write_working_directory(&repo, head, &repo_dir, early.as_deref())
            .inspect_err(|_| {
                cleanup();
            })?;
        stats.passes_observed += 1;
        stats
    } else {
        CloneMaterializationCounts::default()
    };
    fs::remove_file(&clone_marker).inspect_err(|_| cleanup())?;
    destination_guard.disarm();

    if !json {
        crate::crypt_state::announce(&repo);
    }
    let active = repo.get_current_branch_name()?;
    if active.is_none() && !detached {
        return Err(OakError::Server(
            "clone completed without a current branch".to_string(),
        ));
    }
    if json {
        let mut pull_response_body_bytes_observed = pull_response_body_bytes;
        let mut pull_phase_counters_complete = !legacy_additional_fetch_unmeasured;
        let mut required = initial_blob_stats.required.clone();
        let mut downloaded = initial_blob_stats.downloaded.clone();
        let mut downloaded_logical_bytes = initial_blob_stats.downloaded_logical_bytes;
        // Seeded chunks were verified before the fetch but were not present
        // when the clone started; report them separately.
        let seeded_from_local_unique = seed_receipt
            .as_ref()
            .map_or(0, |seed| seed.seeded.len() as u64);
        let present_at_clone_start_unique = initial_blob_stats
            .valid_before_fetch
            .iter()
            .filter(|hash| {
                seed_receipt
                    .as_ref()
                    .is_none_or(|seed| !seed.seeded.contains(*hash))
            })
            .count() as u64;
        let mut reused_from_prior_phase = std::collections::HashSet::new();
        let mut pull_phases = vec![ClonePullPhase {
            name: "initial",
            response_body_bytes: Some(pull_response_body_bytes),
            counters_complete: true,
            object_entries_received: CloneObjectCounts {
                commits: objects_received.commits,
                trees: objects_received.trees,
                blob_descriptors: objects_received.blob_descriptors,
            },
            chunks: ClonePhaseChunkCounts {
                required_unique: initial_blob_stats.required.len() as u64,
                downloaded_unique: initial_blob_stats.downloaded.len() as u64,
                downloaded_logical_bytes: initial_blob_stats.downloaded_logical_bytes,
                valid_before_phase_fetch_unique: initial_blob_stats.valid_before_fetch.len() as u64,
            },
            materialization_passes: 0,
        }];
        if let Some(ref legacy) = legacy_pull_stats {
            if let Some(bytes) = legacy.response_body_bytes {
                pull_response_body_bytes_observed =
                    pull_response_body_bytes_observed.saturating_add(bytes);
            } else {
                pull_phase_counters_complete = false;
            }
            pull_phase_counters_complete &= legacy.counters_complete;
            objects_received.commits = objects_received
                .commits
                .saturating_add(legacy.commits_received);
            objects_received.trees = objects_received.trees.saturating_add(legacy.trees_received);
            objects_received.blob_descriptors = objects_received
                .blob_descriptors
                .saturating_add(legacy.blob_descriptors_received);
            reused_from_prior_phase.extend(
                legacy
                    .blob_fetch
                    .valid_before_fetch
                    .intersection(&downloaded)
                    .cloned(),
            );
            required.extend(legacy.blob_fetch.required.iter().cloned());
            downloaded.extend(legacy.blob_fetch.downloaded.iter().cloned());
            downloaded_logical_bytes =
                downloaded_logical_bytes.saturating_add(legacy.blob_fetch.downloaded_logical_bytes);
            materialization.passes_observed = materialization
                .passes_observed
                .saturating_add(legacy.materialization_passes);
            pull_phases.push(ClonePullPhase {
                name: "legacy_selected_branch",
                response_body_bytes: legacy.response_body_bytes,
                counters_complete: legacy.counters_complete,
                object_entries_received: CloneObjectCounts {
                    commits: legacy.commits_received,
                    trees: legacy.trees_received,
                    blob_descriptors: legacy.blob_descriptors_received,
                },
                chunks: ClonePhaseChunkCounts {
                    required_unique: legacy.blob_fetch.required.len() as u64,
                    downloaded_unique: legacy.blob_fetch.downloaded.len() as u64,
                    downloaded_logical_bytes: legacy.blob_fetch.downloaded_logical_bytes,
                    valid_before_phase_fetch_unique: legacy.blob_fetch.valid_before_fetch.len()
                        as u64,
                },
                materialization_passes: legacy.materialization_passes,
            });
        }
        let mut unknown = vec![
            CloneReceiptUnknown {
                field: "http_header_and_tls_bytes",
                reason: "transport stack does not expose it",
            },
            CloneReceiptUnknown {
                field: "final_allocated_disk_bytes",
                reason: "would require an additional filesystem traversal",
            },
            CloneReceiptUnknown {
                field: "chunk_transfer_response_body_bytes",
                reason: "existing download helpers expose verified logical content, not every encoded response body",
            },
        ];
        if legacy_additional_fetch_unmeasured {
            unknown.push(CloneReceiptUnknown {
                field: "legacy_parent_hydration",
                reason: "legacy headless-branch fallback may fetch parent objects outside the instrumented pull seam",
            });
        }
        let head = repo.get_head()?;
        let manifest = head
            .as_ref()
            .map(|head| {
                repo.get_commit(head)?
                    .map(|commit| commit.manifest_hash)
                    .ok_or_else(|| OakError::Server(format!("clone HEAD {head} is unavailable")))
            })
            .transpose()?;
        let initial_pull_snapshot_bound = preflight.snapshot_token.is_some();
        let selected_branch_snapshot_bound = selection.map(|_| preflight.selected_branch.is_some());
        let snapshot_bound = initial_pull_snapshot_bound
            && selected_branch_snapshot_bound.is_none_or(std::convert::identity);
        let (acquisition_profile, proof_scope) = if snapshot_bound {
            (
                preflight.disposition.as_str(),
                preflight.disposition.proof_scope(),
            )
        } else if initial_pull_snapshot_bound {
            (
                "bounded_v1_selected_branch_unbound",
                "initial_pull_only_selected_branch_unbound",
            )
        } else {
            ("legacy_unverified", "downloaded_objects_only")
        };
        let preflight_credential_disposition = match (
            auth_token.is_some(),
            preflight.snapshot_token.is_some(),
            preflight.credential_accepted,
        ) {
            (false, _, _) => "not_present",
            (true, false, _) => "not_proven",
            (true, true, true) => "server_reported_accepted",
            (true, true, false) => "server_reported_not_accepted",
        };
        output::print_json(&CloneReceipt {
            schema_version: 1,
            operation: "clone",
            repository: CloneReceiptRepository {
                origin: super::push::normalize_remote_url(remote),
                owner,
                name,
            },
            request: CloneReceiptRequest {
                history: CloneHistoryRequest {
                    mode: if shallow { "shallow" } else { "full" },
                    depth: shallow.then_some(1),
                },
                selected_branch: selection,
                expected_head,
                materialization: CloneMaterializationRequest {
                    mode: if sparse.is_some() { "sparse" } else { "full" },
                    prefix_count: sparse.as_ref().map_or(0, |cone| cone.prefixes().len()),
                },
            },
            result: CloneReceiptResult {
                local_branch: active,
                detached,
                head,
                manifest,
                acquisition_profile,
                preflight_profile: preflight.disposition.as_str(),
                proof_scope,
                snapshot_bound,
                initial_pull_snapshot_bound,
                selected_branch_snapshot_bound,
                preflight_credential_disposition,
            },
            observed: CloneReceiptObserved {
                elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                pull_response_body_bytes_observed,
                pull_phase_counters_complete,
                pull_phases,
                object_entries_received: objects_received,
                chunks: CloneChunkCounts {
                    required_unique: required.len() as u64,
                    downloaded_unique: downloaded.len() as u64,
                    downloaded_logical_bytes,
                    present_at_clone_start_unique,
                    reused_from_prior_phase_unique: reused_from_prior_phase.len() as u64,
                    seeded_from_local_unique,
                },
                materialization,
            },
            unknown,
            seed: seed_receipt,
        })?;
    } else {
        if let Some(seed) = &seed_receipt {
            output::item(&format!(
                "Reused {} of {} content chunk(s) from {} (hash-verified; everything else came from the server)",
                seed.reused_unique(),
                seed.chunks_considered_unique,
                seed.source
            ));
        }
        output::success(&format!(
            "Cloned '{}/{}' with {} commit(s) into {}",
            owner,
            name,
            commit_count,
            repo_dir.display(),
        ));
        match active {
            Some(active) => output::item(&format!(
                "Working on branch {}{}{}",
                output::colors::CYAN,
                active,
                output::colors::RESET,
            )),
            None => output::item(
                "HEAD is detached at the default branch's head (read-only); run `oak switch -c` before committing",
            ),
        }
        if shallow {
            output::item("Shallow clone (newest commit only). Re-run without `--shallow` for the complete history");
        }
    }

    Ok(())
}

/// Create the personal branch for this clone and switch to it.
///
/// `proposed_name` is expected to already be unique (from
/// `init::default_local_branch_name()`, which suffixes a random 6-hex tag).
/// If the name does collide with an existing local row (extremely rare —
/// would require a uuid prefix collision plus the prior branch having been
/// stored under the same DB), we regenerate with a fresh suffix until we
/// find a free name. This is intentionally simpler than the old
/// `-1`/`-2`/`-3` walk that tried to recycle author-base names: branches
/// are cheap, branch-per-clone is the model.
///
/// `main` exists only on the server, so the new branch's head is pinned
/// explicitly to whatever the server reports as main's head — without it,
/// `resolve_effective_head` (used by commit / log / diff) has no parent row
/// to walk to find the starting commit. If main has no local head record
/// (empty repo, or the server hadn't yet bootstrapped main), the new branch
/// is left head-less, matching `oak init` on a fresh local repo.
pub fn prepare_personal_branch(repo: &SqliteRepository, proposed_name: &str) -> Result<String> {
    // Defensive: regenerate on the off chance the proposed name is taken.
    let mut name = proposed_name.to_string();
    while repo.get_branch(&name)?.is_some() {
        name = regenerate_personal_branch_name(proposed_name);
    }
    let new_branch = oak_core::Branch::new(name.clone(), None, Some("main".to_string()));
    repo.store_branch(&new_branch)?;

    // Pin the new branch's head to main's. Fall back to any open branch
    // that has a head — e.g. a server where main hasn't been bootstrapped
    // yet but a `default` branch carries the initial commits. Without a
    // pinned head, `resolve_effective_head` can't walk parent_branch to
    // find a starting commit.
    let head_to_pin = match repo.get_branch_head("main")? {
        Some(h) => Some(h),
        None => repo
            .list_branches()?
            .into_iter()
            .filter(|b| b.status == BranchStatus::Open && b.name != name)
            .find_map(|b| repo.get_branch_head(&b.name).ok().flatten()),
    };
    if let Some(head) = head_to_pin {
        repo.set_branch_head(&name, &head)?;
    }
    repo.set_current_branch(&name)?;
    Ok(name)
}

/// The commit a `--detached` clone lands on: main's head, else (like
/// `prepare_personal_branch`) the first open branch with a head.
fn detached_clone_head(repo: &SqliteRepository) -> Result<Hash> {
    if let Some(head) = repo.get_branch_head("main")? {
        return Ok(head);
    }
    repo.list_branches()?
        .into_iter()
        .filter(|b| b.status == BranchStatus::Open)
        .find_map(|b| repo.get_branch_head(&b.name).ok().flatten())
        .ok_or_else(|| {
            OakError::InvalidArgument(
                "clone --detached needs a commit to detach at; the repository has none".to_string(),
            )
        })
}

fn regenerate_personal_branch_name(proposed_name: &str) -> String {
    let base = proposed_name
        .rsplit_once('-')
        .and_then(|(base, suffix)| {
            let looks_like_generated_suffix =
                suffix.len() == 6 && suffix.chars().all(|c| c.is_ascii_hexdigit());
            if !base.is_empty() && looks_like_generated_suffix {
                Some(base)
            } else {
                None
            }
        })
        .unwrap_or(proposed_name);
    format!("{base}-{}", super::init::random_branch_suffix())
}

/// Commit the bulk-import transaction every this many tree/commit rows, to
/// bound WAL growth on a repo with a large history or many files. These rows
/// are small (no blob content), so the threshold is in rows, not bytes.
const BULK_FLUSH_ROWS: usize = 10_000;

/// The files of `head`'s tree, to write while the clone downloads them.
fn plan_early_files(
    repo: &SqliteRepository,
    repo_dir: &Path,
    pull_resp: &PullResponse,
    head: Option<&Hash>,
) -> Result<Option<crate::early_files::EarlyFiles>> {
    let Some(root) = head.and_then(|head| {
        pull_resp
            .commits
            .iter()
            .find(|commit| commit.hash == head.as_str())
            .map(|commit| Hash(commit.manifest_hash.to_string()))
    }) else {
        return Ok(None);
    };
    let trees: Vec<oak_core::Tree> = pull_resp
        .trees
        .iter()
        .map(super::pull::wire_to_core_tree)
        .collect::<Result<_>>()?;
    let Some(entries) = super::sync::entries_from_trees(&root, &trees) else {
        return Ok(None);
    };
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    );
    let codec = repo.codec()?;
    let encrypted = |path: &str| {
        codec
            .as_ref()
            .is_some_and(|codec| codec.covering(path).is_some())
    };
    crate::early_files::EarlyFiles::plan(repo_dir, entries, cone.as_ref(), &encrypted)
}

/// Store the data side of a clone's pull response into local SQLite:
/// blobs, trees, branches, commits, and per-branch heads. Returns the
/// number of commits stored.
///
/// This intentionally does NOT pick a current branch, set the global head,
/// or materialize the working tree — `clone_repo` does that explicitly
/// after `prepare_personal_branch` decides which branch the user is
/// actually landing on. Doing it here would race that decision and could
/// leave the on-disk files written from a different branch than the one
/// the user lands on (a stale-WD bug under random HashSet iteration order
/// in `pull_resp.branches`).
async fn store_pull_response(repo: &SqliteRepository, pull_resp: &PullResponse) -> Result<usize> {
    repo.set_foreign_keys(false)?;
    let _fk_guard = super::FkGuard { repo };

    // Batch the per-object metadata writes (trees, branches, commits, heads)
    // into one relaxed-durability transaction. As with the blob phase, each
    // store_* would otherwise be its own fsync'd commit — and a many-file
    // repo can have tens of thousands of tree and commit rows. `bulk_commit`
    // is called explicitly below; the guard rolls back if any step errors.
    // The FK toggle above happens before `bulk_begin` (PRAGMA foreign_keys is
    // a no-op inside a transaction) and the `_fk_guard` drops after the
    // commit, so both pragmas always fire outside the transaction.
    let bulk = super::BulkTxn::begin(repo)?;
    let mut rows_since_flush: usize = 0;

    // Blobs are fetched + stored separately via `pull::fetch_and_store_blobs`
    // before this runs — it owns the chunked-download dance and the
    // `blobs` + `blob_chunks` writes. This function handles trees,
    // branches, commits, etc.

    // Store tree objects
    for tree_data in &pull_resp.trees {
        let tree = super::pull::wire_to_core_tree(tree_data)?;
        repo.store_tree(&tree)?;
        rows_since_flush += 1;
        if rows_since_flush >= BULK_FLUSH_ROWS {
            bulk.flush()?;
            rows_since_flush = 0;
        }
    }

    // Store all branches referenced by commits. Sort parent-before-child so
    // the self-referential FK on branches(parent_branch) is satisfied.
    let sorted_branches = super::sort_branches_topologically(
        pull_resp.branches.iter().collect::<Vec<_>>(),
        |b: &&BranchPullData| b.name.as_str(),
        |b: &&BranchPullData| b.parent_branch.as_deref(),
    );
    for br_data in sorted_branches {
        let status = BranchStatus::from_db_str(&br_data.status);
        // A branch that's already closed on the server is finished history
        // (merged or abandoned) — a fresh clone shouldn't materialize
        // tombstones for it. Their commits still land below; branch_name on
        // commits is a soft label.
        if status == BranchStatus::Closed {
            continue;
        }
        let created_at = chrono::DateTime::parse_from_rfc3339(&br_data.created_at)
            .map_err(|e| OakError::Database(e.to_string()))?
            .with_timezone(&chrono::Utc);

        let br = Branch {
            name: br_data.name.clone(),
            description: br_data.description.clone(),
            parent_branch: br_data.parent_branch.clone(),
            status,
            close_reason: br_data
                .close_reason
                .as_deref()
                .map(oak_core::CloseReason::parse)
                .transpose()?,
            created_at,
        };
        repo.store_branch(&br)?;
    }
    // The singular `branch` field is set by pull requests that asked for
    // a specific branch; clone never sets it. Still store the row if
    // present so the local repo's branch set is complete.
    if let Some(br_data) = &pull_resp.branch {
        let status = BranchStatus::from_db_str(&br_data.status);
        let created_at = chrono::DateTime::parse_from_rfc3339(&br_data.created_at)
            .map_err(|e| OakError::Database(e.to_string()))?
            .with_timezone(&chrono::Utc);

        let br = Branch {
            name: br_data.name.clone(),
            description: br_data.description.clone(),
            parent_branch: br_data.parent_branch.clone(),
            status,
            close_reason: br_data
                .close_reason
                .as_deref()
                .map(oak_core::CloseReason::parse)
                .transpose()?,
            created_at,
        };
        repo.store_branch(&br)?;
    }

    // Store commits — track the last commit hash per branch (commits are ordered ASC by timestamp)
    let mut branch_heads: std::collections::HashMap<String, Hash> =
        std::collections::HashMap::new();
    for commit_data in &pull_resp.commits {
        let commit = super::pull::commit_from_pull_data(commit_data)?;

        // Track latest commit per branch (last one written wins, list is ASC order)
        branch_heads.insert(commit.branch_name.clone(), commit.hash.clone());
        repo.store_commit(&commit)?;
        rows_since_flush += 1;
        if rows_since_flush >= BULK_FLUSH_ROWS {
            bulk.flush()?;
            rows_since_flush = 0;
        }
    }

    let commit_count = pull_resp.commits.len();

    // Set branch heads for every branch we received commits for
    for (branch_name, head_hash) in &branch_heads {
        repo.set_branch_head(branch_name, head_hash)?;
    }
    if let Some((branch_name, head_hash)) = super::pull::response_head_for_branch(pull_resp, None)?
    {
        if repo.get_commit(&head_hash)?.is_none() {
            return Err(OakError::Server(format!(
                "response head for branch '{branch_name}' points at missing commit {head_hash}"
            )));
        }
        repo.set_branch_head(&branch_name, &head_hash)?;
    }

    bulk.commit()?;
    Ok(commit_count)
}

/// Materialize the commit at `head`'s manifest into the working tree at
/// `repo_dir`. Used by `clone_repo` after the personal branch is chosen.
/// Files a clone leaves unwritten because the checkout it will replace
/// already holds them, by path: `oak sparse add` in a view checkout clones
/// the new view next to the old one and moves over only what differs.
static KEEP_EXISTING: std::sync::Mutex<
    Option<std::collections::HashMap<String, (Hash, oak_core::FileMode)>>,
> = std::sync::Mutex::new(None);

/// While alive, clones in this process skip writing the files in `keep` (a
/// path with the same blob and mode is taken as already in place).
pub(crate) struct KeepExistingFiles(());

impl KeepExistingFiles {
    pub(crate) fn install(
        keep: std::collections::HashMap<String, (Hash, oak_core::FileMode)>,
    ) -> Self {
        *KEEP_EXISTING.lock().unwrap_or_else(|p| p.into_inner()) = Some(keep);
        KeepExistingFiles(())
    }
}

impl Drop for KeepExistingFiles {
    fn drop(&mut self) {
        KEEP_EXISTING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    }
}

/// The view the checkout a clone will replace holds (canonical form), sent
/// as the view pull's `have_view` so the server leaves out what it already
/// has. The clone then copies those objects from its `--from` seed.
static HELD_VIEW: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// While alive, view clones in this process send `have_view`.
pub(crate) struct HeldView(());

impl HeldView {
    pub(crate) fn install(view: String) -> Self {
        *HELD_VIEW.lock().unwrap_or_else(|p| p.into_inner()) = Some(view);
        HeldView(())
    }
}

impl Drop for HeldView {
    fn drop(&mut self) {
        HELD_VIEW.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

fn held_view() -> Option<String> {
    HELD_VIEW.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn write_working_directory(
    repo: &SqliteRepository,
    head: &Hash,
    repo_dir: &Path,
    early: Option<&crate::early_files::EarlyFiles>,
) -> Result<CloneMaterializationCounts> {
    let commit = repo.get_commit(head)?.ok_or_else(|| {
        OakError::Server(format!(
            "the server did not send commit {} needed for the working tree",
            head.short()
        ))
    })?;
    let manifest = repo.get_manifest(&commit.manifest_hash)?.ok_or_else(|| {
        OakError::Server(format!(
            "the server did not send the file list for commit {}",
            head.short()
        ))
    })?;

    // A sparse clone scopes the working tree to the active cone: out-of-cone
    // blobs were never shipped by the server, so we neither write them nor
    // treat their absence as a broken clone.
    let cone = oak_core::SparseCone::from_metadata(
        repo.get_metadata(MetadataKey::SparsePaths)?.as_deref(),
    );
    let keep = KEEP_EXISTING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let entries_to_write: Vec<&ManifestEntry> = manifest
        .entries
        .iter()
        .filter(|e| cone.as_ref().is_none_or(|c| c.covers(&e.path)))
        .filter(|e| {
            keep.as_ref()
                .and_then(|k| k.get(&e.path))
                .is_none_or(|(hash, mode)| *hash != e.blob_hash || *mode != e.mode)
        })
        .collect();
    let observed_eligible = entries_to_write.len() as u64;
    // Files written as they downloaded are this tree's if it names them with
    // the same content and mode; anything else there goes.
    let mut early = early.map(|early| early.finish()).unwrap_or_default();
    let mut early_rows = Vec::new();
    let mut early_bytes = 0u64;
    let entries_to_write: Vec<&ManifestEntry> = entries_to_write
        .into_iter()
        .filter(|entry| match early.remove(&entry.path) {
            Some(written)
                if written.mode == entry.mode && written.row.blob_hash == entry.blob_hash =>
            {
                early_bytes += u64::try_from(written.row.size).unwrap_or(0);
                early_rows.push((entry.path.clone(), written.row));
                false
            }
            // Written over below.
            Some(_) | None => true,
        })
        .collect();
    for path in early.keys() {
        let _ = fs::remove_file(repo_dir.join(path));
    }
    let mut stats = CloneMaterializationCounts {
        written_paths: early_rows.len() as u64,
        logical_bytes: early_bytes,
        observed_eligible_paths: observed_eligible,
        observed_out_of_cone_paths: manifest.entries.len() as u64 - observed_eligible,
        ..CloneMaterializationCounts::default()
    };

    // Reconstruct the empty blob before the missing-blob check below. Its
    // bytes follow from its hash, so a pull response that omits it (servers
    // whose blob migration filtered on `octet_length(content) > 0` have a
    // metadata-only row and no chunks) is recoverable client-side instead of
    // being a clone-blocking corruption report.
    oak_core::ensure_empty_blobs_in_manifest(repo, &manifest)?;

    let write_pb = indicatif::ProgressBar::new(entries_to_write.len() as u64);
    write_pb.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("  Writing files [{bar:30.cyan/dim}] {pos}/{len}")
            .unwrap()
            .progress_chars("━╸─"),
    );
    // Escape hatch for recovering from a server in a broken state: set
    // OAK_ALLOW_PARTIAL_CLONE=1 to skip missing blobs instead of failing.
    // Each skipped file is reported so the user knows the working tree
    // is incomplete.
    let allow_partial = std::env::var("OAK_ALLOW_PARTIAL_CLONE")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
    let mut skipped: Vec<String> = Vec::new();

    // Files the server withheld under path-based permissions (recorded from
    // the pull response's `restricted_blobs`) can never materialize — skip
    // them with an access message instead of failing the clone as corrupt.
    let restricted: std::collections::HashSet<String> =
        super::restricted::restricted_paths_in_manifest(repo, &manifest)
            .into_iter()
            .collect();
    let mut restricted_skipped: Vec<String> = Vec::new();
    let known_lost: std::collections::HashSet<String> =
        super::known_loss::known_lost_paths_in_manifest(repo, &manifest)
            .into_iter()
            .collect();
    let mut known_lost_skipped: Vec<String> = Vec::new();
    let mut cache_upserts = early_rows;

    // Validate availability before touching the working tree. This keeps a
    // malformed or incomplete pull from partially overwriting an existing
    // destination before a later entry exposes the missing content.
    for entry in &entries_to_write {
        if !repo.has_blob(&entry.blob_hash)?
            && !restricted.contains(&entry.path)
            && !known_lost.contains(&entry.path)
            && !allow_partial
        {
            return Err(OakError::Server(format!(
                "clone is missing blob {} for '{}'. The server didn't send its content. Refusing to write a partial working tree. Set OAK_ALLOW_PARTIAL_CLONE=1 to skip missing files instead.",
                entry.blob_hash, entry.path,
            )));
        }
    }

    for entry in &entries_to_write {
        oak_core::validate_worktree_path(&entry.path)?;
    }

    // A symlink, and a name this filesystem could take for another one (by
    // case or Unicode form), are written after the rest and one at a time.
    // Written at the same time as a folder it folds onto, a symlink could
    // replace the folder just before a file lands in it, which would then be
    // written wherever the link points.
    let mut spellings = crate::materialize::Spellings::default();
    let alone: std::collections::HashSet<&str> = manifest
        .entries
        .iter()
        .filter(|entry| !spellings.tells_apart(&entry.path) || entry.mode == FileMode::Symlink)
        .map(|entry| entry.path.as_str())
        .collect();
    let (entries_alone, entries_to_write): (Vec<_>, Vec<_>) = entries_to_write
        .into_iter()
        .partition(|entry| alone.contains(entry.path.as_str()));

    // Directories first, once each and serially: `create_parent_dirs` may
    // replace a symlink in the way, which must not race.
    let mut made_dirs: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for entry in &entries_to_write {
        let parent = entry.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        if made_dirs.insert(parent) {
            crate::materialize::create_parent_dirs(repo_dir, &entry.path)?;
        }
    }

    // Then file contents. Blobs come off the one SQLite connection serially,
    // in batches bounded by count and bytes; each batch is written across
    // threads, since checkout is dominated by per-file open/rename syscalls.
    const WRITE_BATCH_FILES: usize = 1024;
    const WRITE_BATCH_BYTES: u64 = 64 * 1024 * 1024;
    let mut pending = entries_to_write.iter().chain(&entries_alone).peekable();
    while pending.peek().is_some() {
        let mut batch: Vec<(&ManifestEntry, Content<'_>)> = Vec::new();
        let mut batch_bytes = 0u64;
        let mut batch_held = 0u64;
        while batch.len() < WRITE_BATCH_FILES && batch_held < WRITE_BATCH_BYTES {
            let Some(next) = pending.peek() else {
                break;
            };
            let is_alone = alone.contains(next.path.as_str());
            if is_alone && !batch.is_empty() {
                break;
            }
            let entry = pending.next().expect("just peeked");
            // Fail loudly when a manifest entry's blob isn't locally available:
            // a silent skip leaves the working tree with missing files and
            // makes `oak status` show the gap as "modified," which is the
            // exact failure mode that masked broken-blob and partial-pull
            // bugs on real clones. The pull endpoint either ships every blob
            // it needs or it shouldn't have advertised the commit at all, so
            // a missing blob here is a real corruption / wire-format
            // mismatch that the user needs to see. (Permission-withheld blobs
            // are the deliberate exception, split out above.)
            let content = match Content::of_entry(repo, &entry.path, &entry.blob_hash)? {
                Some(content) => content,
                None if restricted.contains(&entry.path) => {
                    restricted_skipped.push(entry.path.clone());
                    stats.restricted_paths += 1;
                    write_pb.inc(1);
                    continue;
                }
                None if known_lost.contains(&entry.path) => {
                    known_lost_skipped.push(entry.path.clone());
                    stats.known_lost_paths += 1;
                    write_pb.inc(1);
                    continue;
                }
                None if allow_partial => {
                    skipped.push(entry.path.clone());
                    stats.missing_required_paths += 1;
                    write_pb.inc(1);
                    continue;
                }
                None => {
                    return Err(OakError::Server(format!(
                        "clone is missing blob {} for '{}'. The server didn't \
                         send its content. Refusing to write a partial working \
                         tree. Set OAK_ALLOW_PARTIAL_CLONE=1 to skip missing \
                         files instead.",
                        entry.blob_hash, entry.path,
                    )));
                }
            };
            batch_bytes = batch_bytes.saturating_add(content.len());
            batch_held += content.held() as u64;
            batch.push((entry, content));
            if is_alone {
                // Its folders are looked at now: an entry before it may have
                // put a symlink there.
                crate::materialize::create_parent_dirs(repo_dir, &entry.path)?;
                break;
            }
        }
        use rayon::prelude::*;
        let written: Vec<Option<(String, oak_core::StatCacheEntry)>> = batch
            .par_iter()
            .map(|(entry, content)| {
                let write_path = repo_dir.join(&entry.path);
                crate::materialize::materialize_path(&write_path, entry.mode, content)?;
                write_pb.inc(1);
                Ok(if entry.mode != FileMode::Symlink {
                    crate::commands::commit::stat_cache_upsert(
                        &entry.path,
                        &write_path,
                        &entry.blob_hash,
                    )
                } else {
                    None
                })
            })
            .collect::<Result<_>>()?;
        cache_upserts.extend(written.into_iter().flatten());
        stats.written_paths += batch.len() as u64;
        stats.logical_bytes = stats.logical_bytes.saturating_add(batch_bytes);
    }
    write_pb.finish_and_clear();

    // This is the clone's final materialization, so cache the metadata from
    // the files as they exist after their last write/chmod and discard any
    // rows left by an earlier legacy pull pass. Without this refresh the
    // optimized path had no rows, while the old two-pass path kept rows made
    // stale by the final rewrite; either state forces the first scan to hash
    // every file again.
    crate::commands::commit::refresh_stat_cache_after_materialize(repo, cache_upserts)?;

    crate::folded::warn_sharing_a_name(&crate::folded::sharing_a_name(
        repo_dir,
        manifest.entries.iter().map(|entry| entry.path.as_str()),
        &alone,
    ));
    if !restricted_skipped.is_empty() {
        output::warning(&super::restricted::withheld_summary(
            restricted_skipped.len(),
        ));
        for p in &restricted_skipped {
            output::warning(&format!("  - {p}"));
        }
    }
    if !known_lost_skipped.is_empty() {
        output::warning(&super::known_loss::warning(known_lost_skipped.len()));
        for path in &known_lost_skipped {
            output::warning(&format!("  - {path}"));
        }
    }
    if !skipped.is_empty() {
        output::warning(&format!(
            "OAK_ALLOW_PARTIAL_CLONE: skipped {} missing file(s):",
            skipped.len()
        ));
        for p in &skipped {
            output::warning(&format!("  - {p}"));
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::write_working_directory;
    use super::{resolve_clone_spec, validate_pull_missing_content};
    use oak_core::protocol::MissingContentData;
    #[cfg(unix)]
    use oak_core::{FileMode, ManifestEntry, Repository, SqliteRepository};

    /// A repository in `root` with one commit of `files`, not checked out.
    #[cfg(unix)]
    fn unwritten_clone(
        root: &std::path::Path,
        files: &[(&str, &str, FileMode)],
    ) -> (SqliteRepository, oak_core::Hash) {
        std::fs::create_dir_all(root.join(".oak")).unwrap();
        let repo = SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
        let entries = files
            .iter()
            .map(|(path, content, mode)| ManifestEntry {
                path: path.to_string(),
                blob_hash: repo.put_blob(content.as_bytes().to_vec()).unwrap(),
                mode: *mode,
            })
            .collect();
        let tree = repo.put_manifest(entries).unwrap();
        let head = repo
            .put_commit(
                "main".into(),
                None,
                None,
                tree,
                "tester".into(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        (repo, head)
    }

    /// Where names fold, `Link` and `link/` are one name, and the folder's
    /// files must not land where the symlink points. The files around them
    /// make the checkout use several threads.
    #[cfg(unix)]
    #[test]
    fn a_clone_never_writes_through_a_symlink_that_folds_onto_a_folder() {
        let padding: Vec<String> = (0..64).map(|i| format!("pad/{i}")).collect();
        for (link, file) in [
            ("Link", "link/planted"),
            ("link", "LINK/planted"),
            ("caf\u{e9}", "cafe\u{301}/planted"),
            ("a/Link", "a/link/deep/planted"),
        ] {
            for _ in 0..3 {
                let temp = tempfile::TempDir::new().unwrap();
                let outside = temp.path().join("outside");
                std::fs::create_dir(&outside).unwrap();
                let root = temp.path().join("work");
                let mut files = vec![
                    (link, outside.to_str().unwrap(), FileMode::Symlink),
                    (file, "planted", FileMode::Executable),
                ];
                files.extend(padding.iter().map(|p| (p.as_str(), "x", FileMode::Regular)));
                let (repo, head) = unwritten_clone(&root, &files);
                // Refusing the checkout is fine, and so is replacing the link.
                let result = write_working_directory(&repo, &head, &root, None);
                assert_eq!(
                    std::fs::read_dir(&outside).unwrap().count(),
                    0,
                    "{file} was written through {link}: {result:?}"
                );
            }
        }
    }

    /// What the clone's warning lists: files, and only where one of them
    /// really is missing.
    #[cfg(unix)]
    #[test]
    fn a_clone_names_the_files_that_share_a_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        let paths = ["Docs/a", "README", "docs/a", "docs/b", "plain", "readme"];
        let files = paths.map(|path| (path, path, FileMode::Regular));
        let (repo, head) = unwritten_clone(&root, &files);
        write_working_directory(&repo, &head, &root, None).unwrap();
        let unclear = std::collections::HashSet::from(["docs/a", "docs/b", "readme"]);
        let pairs = crate::folded::sharing_a_name(&root, paths.into_iter(), &unclear);
        let folds = !std::fs::read_dir(&root)
            .unwrap()
            .any(|entry| entry.unwrap().file_name() == "readme");
        let both = [("Docs/a", "docs/a"), ("README", "readme")];
        assert_eq!(pairs, if folds { &both[..] } else { &[] });
    }

    /// The branch moved between the file list a clone wrote from and the
    /// commit it ends on.
    #[cfg(unix)]
    #[test]
    fn files_written_early_for_another_tree_do_not_stay() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        let (repo, head) = unwritten_clone(
            &root,
            &[
                ("content", "new", FileMode::Regular),
                ("mode", "same", FileMode::Executable),
                ("same", "same", FileMode::Regular),
            ],
        );
        let was = [
            ("content", "old"),
            ("gone", "old"),
            ("mode", "same"),
            ("same", "same"),
        ];
        let entries = was
            .iter()
            .map(|(path, content)| ManifestEntry {
                path: path.to_string(),
                blob_hash: oak_core::hash_bytes(content.as_bytes()),
                mode: FileMode::Regular,
            })
            .collect();
        let early = crate::early_files::EarlyFiles::plan(&root, entries, None, &|_| false)
            .unwrap()
            .unwrap();
        for content in ["old", "same"] {
            early.write(
                &oak_core::hash_bytes(content.as_bytes()),
                content.as_bytes(),
            );
        }
        assert!(root.join("gone").exists());

        write_working_directory(&repo, &head, &root, Some(&early)).unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("content")).unwrap(),
            "new"
        );
        assert!(!root.join("gone").exists());
        let executable = |path: &str| {
            let mode = std::fs::metadata(root.join(path)).unwrap().permissions();
            mode.mode() & 0o111 != 0
        };
        assert!(executable("mode"));
        assert!(!executable("same"));
        // The rows recorded for them are the final files'.
        repo.set_head(&head).unwrap();
        assert!(
            crate::commands::commit::worktree_is_clean_without_storing_blobs(&repo, &root).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_writes_symlinks_and_odd_names_like_any_other_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("work");
        let (repo, head) = unwritten_clone(
            &root,
            &[
                ("a/one", "1", FileMode::Regular),
                ("a/caf\u{e9}/two", "2", FileMode::Executable),
                ("links/to-one", "../a/one", FileMode::Symlink),
                ("only-links/to-a", "../a", FileMode::Symlink),
                ("z", "26", FileMode::Regular),
            ],
        );
        let stats = write_working_directory(&repo, &head, &root, None).unwrap();
        assert_eq!(stats.written_paths, 5);
        for (path, content) in [
            ("a/one", "1"),
            ("a/caf\u{e9}/two", "2"),
            ("links/to-one", "1"),
            ("only-links/to-a/one", "1"),
            ("z", "26"),
        ] {
            let read = std::fs::read_to_string(root.join(path));
            assert_eq!(read.unwrap(), content, "{path}");
        }
    }

    #[test]
    fn resolve_clone_spec_accepts_owner_repo() {
        assert_eq!(
            resolve_clone_spec("https://oak.space", "oak/benchmarks", None).unwrap(),
            ("oak".to_string(), "benchmarks".to_string())
        );
    }

    #[test]
    fn resolve_clone_spec_uses_username_for_bare_repo() {
        assert_eq!(
            resolve_clone_spec("https://oak.space", "benchmarks", Some("oak")).unwrap(),
            ("oak".to_string(), "benchmarks".to_string())
        );
    }

    #[test]
    fn resolve_clone_spec_rejects_unsafe_owner_repo_segments() {
        for spec in [
            "../repo",
            "./repo",
            "owner/..",
            "owner/.",
            "owner\\path/repo",
            "owner/repo\\path",
            "owner name/repo",
            "owner/repo name",
            "owner/repo/subtree",
        ] {
            assert!(
                resolve_clone_spec("https://oak.space", spec, None).is_err(),
                "expected {spec:?} to be rejected"
            );
        }
    }

    #[test]
    fn resolve_clone_spec_rejects_unsafe_bare_repo_segments() {
        for spec in ["..", ".", "repo\\path", "repo name"] {
            assert!(
                resolve_clone_spec("https://oak.space", spec, Some("owner")).is_err(),
                "expected {spec:?} to be rejected"
            );
        }
    }

    #[test]
    fn pull_known_loss_must_exactly_match_preflight_disposition() {
        let hash = "ab".repeat(32);
        let expected = std::collections::HashSet::from([hash.clone()]);
        let declared = vec![MissingContentData {
            kind: "blob".to_string(),
            hash: hash.clone(),
            reason_code: "operator_adjudicated_loss".to_string(),
        }];
        assert_eq!(
            validate_pull_missing_content(&expected, &declared).unwrap(),
            vec![hash]
        );

        let unknown = vec![MissingContentData {
            kind: "blob".to_string(),
            hash: "cd".repeat(32),
            reason_code: "operator_adjudicated_loss".to_string(),
        }];
        assert!(validate_pull_missing_content(&expected, &unknown).is_err());
        assert!(validate_pull_missing_content(&expected, &[]).is_err());
    }

    #[test]
    fn retention_expired_content_rides_alongside_the_preflight_disposition() {
        let lost = "ab".repeat(32);
        let expired = "cd".repeat(32);
        let item = |hash: &str, reason: &str| MissingContentData {
            kind: "blob".to_string(),
            hash: hash.to_string(),
            reason_code: reason.to_string(),
        };
        let expected = std::collections::HashSet::from([lost.clone()]);
        let declared = vec![
            item(&lost, "operator_adjudicated_loss"),
            item(&expired, "retention_expired"),
        ];
        // Retention entries aren't in the preflight's loss set, and don't
        // need to be; operator loss still has to match it exactly.
        assert_eq!(
            validate_pull_missing_content(&expected, &declared).unwrap(),
            vec![lost.clone(), expired.clone()]
        );
        assert!(validate_pull_missing_content(
            &std::collections::HashSet::new(),
            &[item(&expired, "retention_expired")]
        )
        .is_ok());
        assert!(
            validate_pull_missing_content(&expected, &[item(&expired, "retention_expired")])
                .is_err()
        );
        // Unknown reasons and duplicates still fail.
        assert!(validate_pull_missing_content(
            &std::collections::HashSet::new(),
            &[item(&expired, "something_else")]
        )
        .is_err());
        assert!(validate_pull_missing_content(
            &expected,
            &[
                item(&lost, "operator_adjudicated_loss"),
                item(&lost, "retention_expired")
            ]
        )
        .is_err());
    }
}
