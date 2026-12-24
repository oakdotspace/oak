//! Remote content-integrity diagnostics and clone preflight.
//!
//! The server owns the reachability proof. This module is the single client
//! Adapter for its append-only JSON Interface, keeping doctor, blob inspection,
//! and clone from drifting into subtly different definitions of "complete".

use oak_core::{Hash, OakError, Result};
use serde::{Deserialize, Serialize};

use crate::output;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    Metadata,
    Existence,
    Bytes,
}

impl Verification {
    fn as_str(self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Existence => "existence",
            Self::Bytes => "bytes",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IntegrityLocation {
    pub commit: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IntegrityFinding {
    pub code: String,
    #[serde(default)]
    pub commit_hash: Option<String>,
    #[serde(default)]
    pub tree_hash: Option<String>,
    #[serde(default)]
    pub manifest_hash: Option<String>,
    #[serde(default)]
    pub blob_hash: Option<String>,
    #[serde(default)]
    pub chunk_hash: Option<String>,
    #[serde(default)]
    pub affected: Vec<IntegrityLocation>,
    pub recoverability: String,
    pub detail: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IntegrityAdvisory {
    pub code: String,
    pub tree_hash: String,
    pub detail: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IntegrityScope {
    #[serde(default)]
    pub depth: Option<u32>,
    pub commit_count: usize,
    pub manifest_count: usize,
    pub blob_count: usize,
    pub chunk_count: usize,
    #[serde(default)]
    pub verified_chunk_count: usize,
    #[serde(default)]
    pub verified_byte_count: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChunkEvidence {
    pub hash: String,
    pub offset: u64,
    pub size: u32,
    pub metadata_present: bool,
    #[serde(default)]
    pub object_present: Option<bool>,
    #[serde(default)]
    pub hash_verified: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BlobEvidence {
    pub hash: String,
    pub metadata_present: bool,
    pub mapping_present: bool,
    #[serde(default)]
    pub chunks: Vec<ChunkEvidence>,
    #[serde(default)]
    pub affected: Vec<IntegrityLocation>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct IntegrityReport {
    pub schema_version: u32,
    pub repo: String,
    pub status: String,
    pub healthy: bool,
    #[serde(default = "bool_true")]
    pub complete: bool,
    #[serde(default)]
    pub truncated: bool,
    pub verification: Verification,
    /// Echo of the bounded server execution profile requested by clone.
    /// Older diagnostic responses omit it.
    #[serde(default)]
    pub proof_profile: Option<String>,
    /// Echo of the sparse worktree contract explicitly selected for clone.
    #[serde(default)]
    pub sparse_materialization_protocol: Option<String>,
    /// Authorized selected-branch identity bound into a clone snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_branch: Option<SelectedBranchEvidence>,
    /// Echo of the explicitly requested operator-adjudicated known-loss wire
    /// protocol. A client must not degrade without this exact acknowledgement.
    #[serde(default)]
    pub known_loss_protocol: Option<String>,
    #[serde(default)]
    pub snapshot_token: Option<String>,
    pub scope: IntegrityScope,
    #[serde(default)]
    pub findings: Vec<IntegrityFinding>,
    #[serde(default)]
    pub advisories: Vec<IntegrityAdvisory>,
    #[serde(default)]
    pub blob_evidence: Vec<BlobEvidence>,
    #[serde(default)]
    pub head_affected: bool,
    #[serde(default)]
    pub shallow_recovery_available: bool,
    #[serde(default)]
    pub recommended_next_commands: Vec<String>,
    /// The view a view preflight answered from. Its heads (and
    /// `selected_branch.head`) are then view commits, and `commits` maps each
    /// back to its full commit. Read only to check `--expected-head`.
    #[serde(default, skip_serializing)]
    pub view: Option<oak_core::protocol::ViewResponseData>,
    /// Client-derived doctor classification (`verified`, `inconclusive`, or
    /// `failed`), added only to `oak doctor --json` output. Servers never
    /// send it; it is ignored if one ever does.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct SelectedBranchEvidence {
    pub name: String,
    pub head: String,
    pub status: String,
}

fn bool_true() -> bool {
    true
}

/// Render one data argument in a copyable POSIX-shell command. Every dynamic
/// acquisition value crosses this boundary so paths, remotes, and future
/// branch-name syntax can never become shell operators.
fn shell_argument(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Which retry a generated clone command offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloneRetry {
    /// The independently proved depth-one clone of the same selection.
    Shallow,
    /// The same selection with the explicit budget waiver.
    Waiver,
}

/// The caller's clone selection, preserved verbatim by every generated retry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CloneRetrySelection<'a> {
    pub shallow: bool,
    pub branch: Option<&'a str>,
    /// `--detached`: the retry must stay a detached acquisition. A pinned
    /// detached clone selects `main` on the wire, but `--branch main` is
    /// refused by the CLI, so the hint carries `--detached` instead.
    pub detached: bool,
    pub expected_head: Option<&'a str>,
    pub paths: Option<&'a [String]>,
}

/// Exact, shell-quoted clone retry that keeps the caller's full selection
/// (branch, pin, sparse cone) and differs only in the flag it adds.
pub(crate) fn clone_retry_command(
    remote: &str,
    repo: &str,
    selection: CloneRetrySelection<'_>,
    retry: CloneRetry,
) -> String {
    let mut arguments = vec!["oak".to_string(), "clone".to_string(), repo.to_string()];
    if selection.shallow || retry == CloneRetry::Shallow {
        arguments.push("--shallow".to_string());
    }
    if let Some(branch) = selection.branch.filter(|_| !selection.detached) {
        arguments.extend(["--branch".to_string(), branch.to_string()]);
    }
    if selection.detached {
        arguments.push("--detached".to_string());
    }
    if let Some(head) = selection.expected_head {
        arguments.extend(["--expected-head".to_string(), head.to_string()]);
    }
    if let Some(paths) = selection.paths {
        for path in paths {
            arguments.extend(["--path".to_string(), path.clone()]);
        }
    }
    if retry == CloneRetry::Waiver {
        arguments.push("--allow-unverified-integrity".to_string());
    }
    arguments.extend([
        "--server".to_string(),
        crate::http::redact_url_userinfo(remote),
    ]);
    arguments
        .iter()
        .map(|argument| shell_argument(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

fn proves_complete_health(report: &IntegrityReport) -> bool {
    report.healthy
        && report.status == "healthy"
        && report.complete
        && !report.truncated
        && report.findings.is_empty()
}

fn proves_bounded_blob_history(report: &IntegrityReport) -> bool {
    !report.healthy
        && !report.complete
        && report.status == "content_incomplete"
        && !report.findings.is_empty()
        && report
            .findings
            .iter()
            .all(|finding| finding.code == "target_history_budget_exhausted")
}

/// The exact findings `--allow-unverified-integrity` may waive. This set is
/// deliberately closed: it never grows from a server-supplied label, so a new
/// or relabelled server finding can never widen what the override permits.
fn is_clone_budget_finding(finding: &IntegrityFinding) -> bool {
    matches!(
        finding.code.as_str(),
        "clone_preflight_history_budget_exhausted"
            | "clone_preflight_traversal_budget_exhausted"
            | "clone_preflight_wall_budget_exhausted"
    )
}

/// Whether a finding only says the proof stopped early. The decision is by
/// the closed set of known budget codes, never by the server's label alone:
/// current servers label these `inconclusive`, older servers mislabelled them
/// `requires_authoritative_bytes`, and a label on any other code (such as a
/// missing mapping) must never turn a content failure into "inconclusive".
fn is_inconclusive_finding(finding: &IntegrityFinding) -> bool {
    is_clone_budget_finding(finding)
        || matches!(
            finding.code.as_str(),
            "integrity_wall_budget_exhausted"
                | "target_wall_budget_exhausted"
                | "target_history_budget_exhausted"
                | "target_traversal_budget_exhausted"
                | "mapping_budget_exhausted"
                | "verification_budget_exhausted"
                | "finding_budget_exhausted"
                | "target_evidence_budget_exhausted"
        )
}

/// A report whose every finding is budget exhaustion: the server neither
/// proved the content healthy nor found anything wrong with it.
fn proves_inconclusive(report: &IntegrityReport) -> bool {
    !report.healthy
        && !report.complete
        && !report.head_affected
        && report.status == "content_incomplete"
        && !report.findings.is_empty()
        && report.findings.iter().all(is_inconclusive_finding)
}

/// A clean report for `--verify existence` or `bytes` from a server that never
/// looked at a stored file: older ones only check the history and the folders.
fn skipped_stored_files(report: &IntegrityReport) -> bool {
    proves_complete_health(report)
        && report.verification != Verification::Metadata
        && report.scope.blob_count > 0
        && report.scope.verified_chunk_count == 0
}

/// Doctor's three-way outcome: `verified`, `inconclusive` (the proof ran out
/// of budget, or the server didn't do what was asked), or `failed` (the proof found a content/structure problem).
fn diagnostic_outcome(report: &IntegrityReport) -> &'static str {
    if skipped_stored_files(report) {
        "inconclusive"
    } else if proves_complete_health(report) {
        "verified"
    } else if proves_inconclusive(report) {
        "inconclusive"
    } else {
        "failed"
    }
}

fn adjudicated_known_loss_hashes(
    report: &IntegrityReport,
) -> Result<Option<std::collections::HashSet<String>>> {
    // Negotiation support alone is not an adjudicated-loss disposition. The
    // server also echoes this protocol on healthy and budget-limited reports.
    if report.known_loss_protocol.as_deref() != Some(oak_core::protocol::KNOWN_LOSS_PROTOCOL)
        || !report
            .findings
            .iter()
            .any(|finding| finding.code == "known_lost_blob")
    {
        return Ok(None);
    }
    let disposition_shape = !report.healthy
        && report.status == "content_incomplete"
        && report.complete
        && !report.truncated
        && !report.head_affected
        && report.verification == Verification::Metadata
        && !report.findings.is_empty();
    if !disposition_shape {
        return Err(OakError::Server(
            "invalid known-loss proof: report_v1 requires a complete, non-truncated historical-only metadata report whose current heads are unaffected"
                .to_string(),
        ));
    }
    let mut hashes = std::collections::HashSet::with_capacity(report.findings.len());
    for finding in &report.findings {
        if finding.code != "known_lost_blob"
            || finding.recoverability != "operator_adjudicated_loss"
            || finding.commit_hash.is_some()
            || finding.tree_hash.is_some()
            || finding.manifest_hash.is_some()
            || finding.chunk_hash.is_some()
        {
            return Err(OakError::Server(format!(
                "content_incomplete: clone stopped before download because report_v1 included non-adjudicated finding {}",
                finding.code
            )));
        }
        let hash = finding.blob_hash.as_deref().ok_or_else(|| {
            OakError::Server(
                "invalid known-loss proof: known_lost_blob omitted blob_hash".to_string(),
            )
        })?;
        Hash::from_hex(hash).map_err(|error| {
            OakError::Server(format!("invalid known-loss blob hash {hash:?}: {error}"))
        })?;
        hashes.insert(hash.to_string());
    }
    Ok(Some(hashes))
}

enum FetchResult {
    Report(Box<IntegrityReport>),
    UnsupportedOrHidden,
}

struct FetchRequest<'a> {
    verification: Verification,
    depth: Option<u32>,
    blob: Option<&'a str>,
    branch: Option<&'a str>,
    selected_branch: Option<&'a str>,
    expected_head: Option<&'a str>,
    paths: Option<&'a [String]>,
    max_chunks: Option<usize>,
    max_bytes: Option<u64>,
    proof_profile: Option<&'a str>,
    sparse_materialization_protocol: Option<&'a str>,
    known_loss_protocol: Option<&'a str>,
    /// Bound on the total time spent waiting for the server to admit the
    /// proof (HTTP 429 + Retry-After). The proof's own run time is bounded by
    /// the server's request wall budget and is not counted here.
    admission_wait: std::time::Duration,
}

/// Default bound on waiting for integrity-proof admission. A busy repository
/// frees within the server's 45-second proof wall budget, so this covers one
/// full proof plus Retry-After slack without letting clone or doctor wait
/// indefinitely behind a saturated server.
pub(crate) const INTEGRITY_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) const SPARSE_MATERIALIZATION_PROTOCOL: &str = "cone_v1";
pub(crate) const SELECTED_BRANCH_ACQUISITION: &str = "exact_head_v1";

pub(crate) fn effective_token(remote: &str) -> Option<String> {
    super::credentials::effective_token(remote)
}

fn report_request(
    remote: &str,
    repo: &str,
    options: &FetchRequest<'_>,
    auth_token: Option<&str>,
) -> Result<reqwest::RequestBuilder> {
    let (owner, name) = super::parse_owner_repo(repo)?;
    let url = format!("{remote}/api/{owner}/{name}/integrity");
    let client = crate::http::api_client();
    let mut query = vec![("verify", options.verification.as_str().to_string())];
    if let Some(depth) = options.depth {
        query.push(("depth", depth.to_string()));
    }
    if let Some(blob) = options.blob {
        query.push(("blob", blob.to_string()));
    }
    if let Some(branch) = options.branch {
        query.push(("branch", branch.to_string()));
    }
    if let Some(branch) = options.selected_branch {
        query.push(("selected_branch", branch.to_string()));
    }
    if let Some(head) = options.expected_head {
        query.push(("expected_head", head.to_string()));
    }
    if let Some(paths) = options.paths.filter(|paths| !paths.is_empty()) {
        query.push(("paths", paths.join(",")));
    }
    if let Some(max_chunks) = options.max_chunks {
        query.push(("max_chunks", max_chunks.to_string()));
    }
    if let Some(max_bytes) = options.max_bytes {
        query.push(("max_bytes", max_bytes.to_string()));
    }
    if let Some(profile) = options.proof_profile {
        query.push(("proof_profile", profile.to_string()));
    }
    if let Some(protocol) = options.sparse_materialization_protocol {
        query.push(("sparse_materialization_protocol", protocol.to_string()));
    }
    if let Some(protocol) = options.known_loss_protocol {
        query.push(("known_loss_protocol", protocol.to_string()));
    }
    // Retention-expired content is policy, not damage: a server that has it
    // leaves it out of the findings (older servers ignore the parameter).
    query.push((
        "retention_protocol",
        oak_core::protocol::RETENTION_PROTOCOL.to_string(),
    ));
    let mut request = client.get(url).query(&query);
    if let Some(token) = auth_token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    Ok(request)
}

async fn fetch_report(
    remote: &str,
    repo: &str,
    options: FetchRequest<'_>,
    auth_token: Option<&str>,
) -> Result<FetchResult> {
    let (owner, name) = super::parse_owner_repo(repo)?;
    let request = report_request(remote, repo, &options, auth_token)?;
    let response = send_with_bounded_admission(request, options.admission_wait).await?;
    if response.status().as_u16() == 404 {
        return Ok(FetchResult::UnsupportedOrHidden);
    }
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    let mut report = response
        .json::<IntegrityReport>()
        .await
        .map_err(|error| OakError::Http(format!("invalid integrity response: {error}")))?;
    if report.repo != format!("{owner}/{name}") {
        return Err(OakError::Server(
            "invalid integrity response: repository identity did not match the request".to_string(),
        ));
    }
    if let Some(hash) = options.blob {
        if report.blob_evidence.iter().any(|blob| blob.hash != hash) {
            return Err(OakError::Server(
                "invalid integrity response: blob identity did not match the request".to_string(),
            ));
        }
        if report.blob_evidence.len() > 1
            || ((proves_complete_health(&report) || proves_bounded_blob_history(&report))
                && report.blob_evidence.len() != 1)
        {
            return Err(OakError::Server(
                "invalid integrity response: expected exactly one requested blob evidence record"
                    .to_string(),
            ));
        }
        if (proves_complete_health(&report) || proves_bounded_blob_history(&report))
            && report.blob_evidence.iter().any(|blob| {
                !blob.metadata_present
                    || !blob.mapping_present
                    || blob.chunks.iter().any(|chunk| {
                        !chunk.metadata_present
                            || chunk.object_present == Some(false)
                            || chunk.hash_verified == Some(false)
                    })
            })
        {
            return Err(OakError::Server(
                "invalid integrity response: successful blob proof contains negative evidence"
                    .to_string(),
            ));
        }
    }
    if report.verification != options.verification {
        return Err(OakError::Server(format!(
            "invalid integrity response: server returned {:?} proof for requested {:?} verification",
            report.verification, options.verification
        )));
    }
    if (proves_complete_health(&report)
        || (options.blob.is_some() && proves_bounded_blob_history(&report)))
        && report.scope.depth != options.depth
    {
        return Err(OakError::Server(
            "invalid integrity scope: proved history depth did not match the request".to_string(),
        ));
    }
    for command in &mut report.recommended_next_commands {
        let quoted = crate::output::shell_quote(remote);
        *command = command.replace("<url>", &quoted);
        if command.starts_with("oak clone ") && !command.contains(" --server ") {
            command.push_str(&format!(" --server {quoted}"));
        }
    }
    Ok(FetchResult::Report(Box::new(report)))
}

/// How long a busy server asked the client to wait before retrying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryAfter {
    /// A usable delay (delta-seconds, or an HTTP-date converted to a delay).
    Wait(std::time::Duration),
    /// Present but unusable (garbled, negative, or beyond any budget). The
    /// client cannot honour it, so it stops instead of guessing an interval.
    Unusable,
}

fn parse_retry_after(value: &str) -> RetryAfter {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value
            .parse::<u64>()
            .map(|seconds| RetryAfter::Wait(std::time::Duration::from_secs(seconds.max(1))))
            .unwrap_or(RetryAfter::Unusable);
    }
    match chrono::DateTime::parse_from_rfc2822(value) {
        Ok(at) => {
            let delta = at.with_timezone(&chrono::Utc) - chrono::Utc::now();
            let seconds = u64::try_from(delta.num_seconds()).unwrap_or(0).max(1);
            RetryAfter::Wait(std::time::Duration::from_secs(seconds))
        }
        Err(_) => RetryAfter::Unusable,
    }
}

/// Bound and sanitize untrusted server text before it reaches a terminal:
/// control characters (including ANSI escape introducers) are dropped and
/// the result is capped like `http::error_text` excerpts.
fn sanitize_server_text(text: &str) -> String {
    const MAX_EXCERPT_BYTES: usize = 500;
    let clean: String = text
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    if clean.len() <= MAX_EXCERPT_BYTES {
        return clean;
    }
    let mut cut = MAX_EXCERPT_BYTES;
    while !clean.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &clean[..cut])
}

/// A 429 from the integrity endpoint that is an *admission* refusal: the
/// server declined to start a proof and said when to come back.
struct AdmissionRefusal {
    retry_after: RetryAfter,
    reason: String,
}

/// Classify a 429. Only an admission refusal is retried: it always carries
/// `Retry-After` (typed and legacy servers alike). Any other 429, such as the
/// hourly physical-verification rate limit whose refused requests still
/// count against the caller, is returned unchanged so it fails at once.
async fn admission_refusal(
    response: reqwest::Response,
) -> std::result::Result<AdmissionRefusal, reqwest::Response> {
    let Some(header) = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .map(|value| value.to_str().map(str::to_string).unwrap_or_default())
    else {
        return Err(response);
    };
    let retry_after = parse_retry_after(&header);
    let body = response.text().await.unwrap_or_default();
    let value = serde_json::from_str::<serde_json::Value>(&body).ok();
    let code = value
        .as_ref()
        .and_then(|value| value.get("code"))
        .and_then(|value| value.as_str());
    let message = value
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(|value| value.as_str())
        .map(sanitize_server_text)
        .unwrap_or_else(|| sanitize_server_text(&body));
    // Current servers type the refusal. Older servers send one untyped
    // message for every case, so it is quoted (bounded) rather than guessed.
    let reason = match code {
        Some("integrity_busy_repository") => {
            "another integrity proof for this repository is already running".to_string()
        }
        Some("integrity_busy_server") => "the server is at its integrity proof capacity".to_string(),
        Some("integrity_busy_diagnostic") => {
            "the server is running its maximum number of diagnostic integrity proofs (doctor / doctor blob)"
                .to_string()
        }
        _ if message.is_empty() => "the server is busy (HTTP 429)".to_string(),
        _ => format!("the server is busy: {message}"),
    };
    Ok(AdmissionRefusal {
        retry_after,
        reason,
    })
}

/// Send an integrity GET, honouring the server's admission Retry-After until
/// `admission_wait` is spent. The request is a read-only GET, so replay is
/// safe. Anything other than an admission 429 is returned unchanged.
async fn send_with_bounded_admission(
    request: reqwest::RequestBuilder,
    admission_wait: std::time::Duration,
) -> Result<reqwest::Response> {
    let started = tokio::time::Instant::now();
    let deadline = started + admission_wait;
    loop {
        let attempt = request.try_clone().ok_or_else(|| {
            OakError::InvalidArgument("integrity request cannot be replayed safely".to_string())
        })?;
        let response = crate::http::ahead::send(attempt)
            .await
            .map_err(|error| OakError::Http(error.to_string()))?;
        if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Ok(response);
        }
        let refusal = match admission_refusal(response).await {
            Ok(refusal) => refusal,
            Err(response) => return Err(crate::http::server_error(response).await),
        };
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        let elapsed = now.saturating_duration_since(started).as_secs();
        let budget = admission_wait.as_secs();
        let wait = match refusal.retry_after {
            RetryAfter::Wait(wait) if wait <= remaining => wait,
            RetryAfter::Wait(wait) => {
                return Err(OakError::IntegrityAdmissionBusy(format!(
                    "{}. The server asked to retry after {}s, which exceeds the {}s left of the {budget}s admission-wait budget ({elapsed}s elapsed, including request time). Nothing was downloaded or created; retry the same command later.",
                    refusal.reason,
                    wait.as_secs(),
                    remaining.as_secs(),
                )));
            }
            RetryAfter::Unusable => {
                return Err(OakError::IntegrityAdmissionBusy(format!(
                    "{}. The server's Retry-After could not be interpreted, so no retry was attempted ({elapsed}s elapsed). Nothing was downloaded or created; retry the same command later.",
                    refusal.reason,
                )));
            }
        };
        output::warning(&format!(
            "{}; retrying integrity proof in {}s ({}s of admission budget left)",
            refusal.reason,
            wait.as_secs(),
            remaining.as_secs(),
        ));
        tokio::time::sleep(crate::test_waits::scaled(wait)).await;
    }
}

fn print_report(report: &IntegrityReport, json: bool) -> Result<()> {
    if json {
        output::print_json(report)?;
        output::mark_json_payload_emitted();
        return Ok(());
    }
    if skipped_stored_files(report) {
        // The error that follows says so.
    } else if proves_complete_health(report) {
        let checked = format!(
            "{} ({} commits, {} files",
            report.repo, report.scope.commit_count, report.scope.blob_count
        );
        output::success(&match report.verification {
            Verification::Metadata => format!(
                "History and folders verified for {checked}). Stored files were not looked for; use --verify existence or bytes"
            ),
            Verification::Existence => format!(
                "Every file is stored for {checked} in {} objects)",
                report.scope.verified_chunk_count
            ),
            Verification::Bytes => format!(
                "Every file's bytes verified for {checked} in {} objects, {} bytes)",
                report.scope.verified_chunk_count, report.scope.verified_byte_count
            ),
        });
        for advisory in &report.advisories {
            output::warning(&format!("{}: {}", advisory.code, advisory.detail));
        }
    } else if proves_inconclusive(report) {
        output::warning(&format!(
            "inconclusive: the integrity proof for {} ran out of budget before concluding ({} finding(s)); this is not evidence of missing content",
            report.repo,
            report.findings.len()
        ));
        for finding in &report.findings {
            output::item(&format!("{}: {}", finding.code, finding.detail));
        }
        for command in &report.recommended_next_commands {
            output::item(&format!("Next: {command}"));
        }
    } else {
        output::error(&format!(
            "{}: {} integrity finding(s)",
            report.status,
            report.findings.len()
        ));
        for finding in &report.findings {
            output::item(&format!("{}: {}", finding.code, finding.detail));
        }
        for command in &report.recommended_next_commands {
            output::item(&format!("Next: {command}"));
        }
    }
    Ok(())
}

fn finish_diagnostic(report: IntegrityReport, json: bool) -> Result<()> {
    print_report(&report, json)?;
    if skipped_stored_files(&report) {
        Err(OakError::IntegrityInconclusive {
            detail: format!(
                "the server checked the history and folders of {}, but it runs an older Oak that doesn't look for stored files",
                report.repo
            ),
            recommended_next_commands: Vec::new(),
        })
    } else if proves_complete_health(&report) {
        Ok(())
    } else if proves_inconclusive(&report) {
        let codes = report
            .findings
            .iter()
            .map(|finding| finding.code.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        let next = if report.recommended_next_commands.is_empty() {
            String::new()
        } else {
            format!(" Next: {}", report.recommended_next_commands.join("; "))
        };
        Err(OakError::IntegrityInconclusive {
            detail: format!(
                "the proof for {} ran out of budget before concluding ({codes}); nothing is known to be missing, and nothing was proved healthy. Narrow the proof with --depth to get a conclusive answer.{next}",
                report.repo
            ),
            recommended_next_commands: report.recommended_next_commands.clone(),
        })
    } else {
        Err(OakError::Server(format!(
            "content_incomplete: {} integrity finding(s) for {}",
            report.findings.len(),
            report.repo
        )))
    }
}

pub async fn doctor(
    remote: &str,
    repo: &str,
    verification: Verification,
    depth: Option<u32>,
    max_chunks: Option<usize>,
    max_bytes: Option<u64>,
    json: bool,
) -> Result<()> {
    if depth == Some(0) {
        return Err(OakError::InvalidArgument(
            "doctor --depth must be greater than zero".to_string(),
        ));
    }
    if verification == Verification::Bytes
        && (depth.is_none() || (max_chunks.is_none() && max_bytes.is_none()))
    {
        return Err(OakError::InvalidArgument(
            "doctor --verify bytes requires --depth and an explicit --max-chunks or --max-bytes budget"
                .to_string(),
        ));
    }
    let auth_token = effective_token(remote);
    match fetch_report(
        remote,
        repo,
        FetchRequest {
            verification,
            depth,
            blob: None,
            branch: None,
            selected_branch: None,
            expected_head: None,
            paths: None,
            max_chunks,
            max_bytes,
            proof_profile: None,
            sparse_materialization_protocol: None,
            known_loss_protocol: None,
            admission_wait: INTEGRITY_ADMISSION_WAIT,
        },
        auth_token.as_deref(),
    )
    .await?
    {
        FetchResult::Report(mut report) => {
            report.outcome = Some(diagnostic_outcome(&report).to_string());
            finish_diagnostic(*report, json)
        }
        FetchResult::UnsupportedOrHidden => Err(OakError::RemoteRepoNotFound(repo.to_string())),
    }
}

pub async fn blob_info_scoped(
    remote: &str,
    repo: &str,
    hash: &str,
    depth: Option<u32>,
    branch: Option<&str>,
    json: bool,
) -> Result<()> {
    let auth_token = effective_token(remote);
    match fetch_report(
        remote,
        repo,
        FetchRequest {
            verification: Verification::Bytes,
            depth,
            blob: Some(hash),
            branch,
            selected_branch: None,
            expected_head: None,
            paths: None,
            max_chunks: Some(100_000),
            max_bytes: Some(256 * 1024 * 1024),
            proof_profile: None,
            sparse_materialization_protocol: None,
            known_loss_protocol: None,
            admission_wait: INTEGRITY_ADMISSION_WAIT,
        },
        auth_token.as_deref(),
    )
    .await?
    {
        FetchResult::Report(report) => {
            if proves_bounded_blob_history(&report) {
                print_report(&report, json)?;
                if !json {
                    output::warning(&format!(
                        "Blob evidence was verified across the newest {} commits; pass --depth with --branch when needed to select a wider bounded scope",
                        report.scope.commit_count
                    ));
                }
                Ok(())
            } else {
                finish_diagnostic(*report, json)
            }
        }
        FetchResult::UnsupportedOrHidden => Err(OakError::Server(
            "blob integrity evidence is unavailable or requires platform-admin access".to_string(),
        )),
    }
}

/// Fail a clone before destination creation and before the bulk pull download
/// when the current server can prove reachable content is incomplete.
///
/// A 404 retains compatibility with pre-integrity servers: the ordinary pull
/// remains authoritative and will distinguish an absent repo. Truncation is
/// never automatic; a historical-only failure merely recommends an explicit
/// `--shallow` retry.
#[cfg(test)]
async fn preflight_clone(
    remote: &str,
    repo: &str,
    shallow: bool,
    branch: Option<&str>,
    paths: Option<&[String]>,
) -> Result<()> {
    preflight_clone_with_policy(
        remote,
        repo,
        shallow,
        branch,
        paths,
        CloneIntegrityPolicy::default(),
    )
    .await
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CloneIntegrityPolicy {
    /// Permit a scoped clone against a pre-integrity server. The server may
    /// ignore depth/branch/path query parameters, so this is deliberately an
    /// explicit compatibility escape hatch rather than an automatic fallback.
    pub allow_legacy_scope: bool,
    /// Permit clone when the only finding is bounded proof exhaustion. This
    /// never overrides corruption, missing content, or contradictory reports.
    pub allow_unverified_budget: bool,
}

#[cfg(test)]
async fn preflight_clone_with_policy(
    remote: &str,
    repo: &str,
    shallow: bool,
    branch: Option<&str>,
    paths: Option<&[String]>,
    policy: CloneIntegrityPolicy,
) -> Result<()> {
    let auth_token = effective_token(remote);
    preflight_clone_with_policy_and_token(
        remote,
        repo,
        shallow,
        branch,
        paths,
        policy,
        auth_token.as_deref(),
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
async fn preflight_clone_with_policy_and_token(
    remote: &str,
    repo: &str,
    shallow: bool,
    branch: Option<&str>,
    paths: Option<&[String]>,
    policy: CloneIntegrityPolicy,
    auth_token: Option<&str>,
) -> Result<ClonePreflightEvidence> {
    preflight_clone_acquisition_with_policy_and_token(
        remote, repo, shallow, branch, None, None, false, paths, policy, auth_token,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn preflight_clone_acquisition_with_policy_and_token(
    remote: &str,
    repo: &str,
    shallow: bool,
    branch: Option<&str>,
    selected_branch: Option<&str>,
    expected_head: Option<&str>,
    detached: bool,
    paths: Option<&[String]>,
    policy: CloneIntegrityPolicy,
    auth_token: Option<&str>,
) -> Result<ClonePreflightEvidence> {
    if selected_branch.is_none() && expected_head.is_some() {
        return Err(OakError::InvalidArgument(
            "an expected clone head requires a selected branch".to_string(),
        ));
    }
    if let Some(expected) = expected_head {
        if expected.len() != 64 || Hash::from_hex(expected).is_err() {
            return Err(OakError::InvalidArgument(
                "clone --expected-head requires a full lowercase 64-character Oak commit hash"
                    .to_string(),
            ));
        }
    }
    let ordinary =
        branch.is_none() && selected_branch.is_none() && paths.is_none_or(|paths| paths.is_empty());
    ask_clone_preflight_ahead(remote, repo, shallow, ordinary, auth_token);
    let (credential_accepted, sparse_materialization_v1, selected_branch_acquisition) =
        match probe_clone_preflight_capability(remote, repo, auth_token).await? {
            ClonePreflightCapability::BoundedV1 {
                credential_accepted,
                sparse_materialization_v1,
                selected_branch_acquisition,
            } => {
                if expected_head.is_some() && !selected_branch_acquisition {
                    return Err(OakError::Server(
                    "this server does not support exact selected-branch acquisition; upgrade the server before using --expected-head"
                        .to_string(),
                ));
                }
                (
                    credential_accepted,
                    sparse_materialization_v1,
                    selected_branch_acquisition,
                )
            }
            ClonePreflightCapability::LegacyAccessible => {
                if expected_head.is_some() {
                    return Err(OakError::Server(
                    "this server does not support exact selected-branch acquisition; --expected-head never falls back to legacy clone behavior"
                        .to_string(),
                ));
                }
                let scoped =
                    shallow || branch.is_some() || paths.is_some_and(|paths| !paths.is_empty());
                if !scoped || policy.allow_legacy_scope {
                    // Old servers cannot prove whether a presented credential was
                    // accepted. Pull may still use the bound token, but never
                    // persist it as valid without positive same-credential proof.
                    return Ok(ClonePreflightEvidence {
                        credential_accepted: false,
                        snapshot_token: None,
                        known_lost_blob_hashes: std::collections::HashSet::new(),
                        sparse_materialization_v1: false,
                        selected_branch: None,
                        disposition: ClonePreflightDisposition::LegacyUnverified,
                    });
                }
                return Err(OakError::Server(
                "this accessible server does not advertise bounded scoped integrity preflight; its pull endpoint may still honor depth, branch, and sparse paths, but Oak cannot prove that scope before download. Upgrade the server or retry with --allow-legacy-scope to waive only the preflight proof (downloaded objects remain hash-verified)"
                    .to_string(),
            ));
            }
        };
    let selected_branch = selected_branch.filter(|_| selected_branch_acquisition);
    let verification = clone_preflight_verification();
    let (snapshot_token, known_lost_blob_hashes, selected_branch, disposition) =
        preflight_clone_with_policy_and_verification(
            remote,
            repo,
            shallow,
            branch,
            selected_branch,
            expected_head,
            detached,
            paths,
            policy,
            (
                verification,
                auth_token,
                sparse_materialization_v1 && paths.is_some_and(|paths| !paths.is_empty()),
            ),
        )
        .await?;
    Ok(ClonePreflightEvidence {
        credential_accepted,
        snapshot_token: Some(snapshot_token),
        known_lost_blob_hashes,
        sparse_materialization_v1: sparse_materialization_v1
            && paths.is_some_and(|paths| !paths.is_empty()),
        selected_branch,
        disposition,
    })
}

fn clone_preflight_request<'a>(
    verification: Verification,
    shallow: bool,
    branch: Option<&'a str>,
    selected_branch: Option<&'a str>,
    expected_head: Option<&'a str>,
    paths: Option<&'a [String]>,
    sparse_materialization_v1: bool,
) -> FetchRequest<'a> {
    FetchRequest {
        verification,
        depth: shallow.then_some(1),
        blob: None,
        branch,
        selected_branch,
        expected_head,
        paths,
        max_chunks: None,
        max_bytes: None,
        proof_profile: Some("bounded_v1"),
        sparse_materialization_protocol: sparse_materialization_v1
            .then_some(SPARSE_MATERIALIZATION_PROTOCOL),
        known_loss_protocol: Some(oak_core::protocol::KNOWN_LOSS_PROTOCOL),
        admission_wait: INTEGRITY_ADMISSION_WAIT,
    }
}

fn capability_request(
    remote: &str,
    owner: &str,
    name: &str,
    auth_token: Option<&str>,
) -> reqwest::RequestBuilder {
    let request = crate::http::api_client().get(format!(
        "{remote}/api/{owner}/{name}/integrity/capabilities"
    ));
    match auth_token {
        Some(token) => request.header("authorization", format!("Bearer {token}")),
        None => request,
    }
}

/// Send a clone's first requests now ([`crate::http::ahead`]): what the server
/// can prove, and for an `ordinary` clone the proof itself. One that names a
/// branch or paths waits, because how it is asked for depends on the first
/// answer.
pub(crate) fn ask_clone_preflight_ahead(
    remote: &str,
    repo: &str,
    shallow: bool,
    ordinary: bool,
    auth_token: Option<&str>,
) {
    let Ok((owner, name)) = super::parse_owner_repo(repo) else {
        return;
    };
    crate::http::ahead::start(capability_request(remote, &owner, &name, auth_token));
    if !ordinary {
        return;
    }
    let verification = clone_preflight_verification();
    let proof = clone_preflight_request(verification, shallow, None, None, None, None, false);
    if let Ok(proof) = report_request(remote, repo, &proof, auth_token) {
        crate::http::ahead::start(proof);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClonePreflightDisposition {
    Verified,
    BudgetOverride,
    AdjudicatedKnownLoss,
    LegacyUnverified,
}

impl ClonePreflightDisposition {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "bounded_v1",
            Self::BudgetOverride => "bounded_v1_budget_override",
            Self::AdjudicatedKnownLoss => "bounded_v1_known_loss",
            Self::LegacyUnverified => "legacy_unverified",
        }
    }

    pub(crate) fn proof_scope(self) -> &'static str {
        match self {
            Self::Verified => "requested_history_and_materialization",
            Self::BudgetOverride => "snapshot_bound_budget_incomplete",
            Self::AdjudicatedKnownLoss => "requested_history_with_adjudicated_historical_loss",
            Self::LegacyUnverified => "downloaded_objects_only",
        }
    }
}

pub(crate) struct ClonePreflightEvidence {
    pub credential_accepted: bool,
    pub snapshot_token: Option<String>,
    pub known_lost_blob_hashes: std::collections::HashSet<String>,
    pub sparse_materialization_v1: bool,
    pub selected_branch: Option<SelectedBranchEvidence>,
    pub disposition: ClonePreflightDisposition,
}

fn clone_preflight_verification() -> Verification {
    // Authentication grants repository access; it must not silently select a
    // more expensive proof. Pull independently verifies downloaded hashes.
    Verification::Metadata
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClonePreflightCapability {
    BoundedV1 {
        credential_accepted: bool,
        sparse_materialization_v1: bool,
        selected_branch_acquisition: bool,
    },
    LegacyAccessible,
}

async fn probe_clone_preflight_capability(
    remote: &str,
    repo: &str,
    auth_token: Option<&str>,
) -> Result<ClonePreflightCapability> {
    let (owner, name) = super::parse_owner_repo(repo)?;
    let client = crate::http::api_client();
    let authorize = |request: reqwest::RequestBuilder| match auth_token {
        Some(token) => request.header("authorization", format!("Bearer {token}")),
        None => request,
    };
    let capability =
        crate::http::ahead::send(capability_request(remote, &owner, &name, auth_token))
            .await
            .map_err(|error| OakError::Http(error.to_string()))?;
    if capability.status().is_success() {
        let value = capability
            .json::<serde_json::Value>()
            .await
            .map_err(|error| {
                OakError::Http(format!("invalid integrity capability response: {error}"))
            })?;
        if value
            .get("clone_preflight_profile")
            .and_then(|value| value.as_str())
            == Some("bounded_v1")
        {
            return Ok(ClonePreflightCapability::BoundedV1 {
                credential_accepted: value
                    .get("credential_accepted")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
                sparse_materialization_v1: value
                    .get("sparse_materialization_protocol")
                    .and_then(|value| value.as_str())
                    == Some(SPARSE_MATERIALIZATION_PROTOCOL),
                selected_branch_acquisition: value
                    .get("selected_branch_acquisition")
                    .and_then(|value| value.as_str())
                    == Some(SELECTED_BRANCH_ACQUISITION),
            });
        }
        return Err(OakError::Server(
            "server returned an unsupported integrity preflight capability".to_string(),
        ));
    }
    if capability.status().as_u16() != 404 {
        return Err(crate::http::server_error(capability).await);
    }

    // A capability 404 alone is ambiguous: old endpoint, hidden private repo,
    // or bad credentials. Probe the longstanding repo-info route with the same
    // effective credential before deciding legacy fallback is safe.
    let repo_info = authorize(client.get(format!("{remote}/api/{owner}/{name}")))
        .send()
        .await
        .map_err(|error| OakError::Http(error.to_string()))?;
    if repo_info.status().is_success() {
        return Ok(ClonePreflightCapability::LegacyAccessible);
    }
    if repo_info.status().as_u16() == 404 {
        // The server gives the same answer for a repo that isn't there and
        // one this credential can't see, so this doesn't say which.
        return Err(OakError::Refused(match auth_token {
            Some(_) => format!(
                "There is no repository '{repo}' that you can see on {remote}. `oak repo list` shows the ones you can, and `oak auth status` checks your login."
            ),
            None if super::credentials::environment_key_withheld(remote) => format!(
                "There is no public repository '{repo}' on {remote}. If it's private and OAK_API_KEY is a key for that server, set OAK_REMOTE={remote} too, or run `oak login --server {remote}`."
            ),
            None => format!(
                "There is no public repository '{repo}' on {remote}. If it's private, run `oak login --server {remote}` first."
            ),
        }));
    }
    Err(crate::http::server_error(repo_info).await)
}

#[allow(clippy::too_many_arguments)]
async fn preflight_clone_with_policy_and_verification(
    remote: &str,
    repo: &str,
    shallow: bool,
    branch: Option<&str>,
    selected_branch: Option<&str>,
    expected_head: Option<&str>,
    detached: bool,
    paths: Option<&[String]>,
    policy: CloneIntegrityPolicy,
    proof: (Verification, Option<&str>, bool),
) -> Result<(
    String,
    std::collections::HashSet<String>,
    Option<SelectedBranchEvidence>,
    ClonePreflightDisposition,
)> {
    let (verification, auth_token, sparse_materialization_v1) = proof;
    let result = fetch_report(
        remote,
        repo,
        clone_preflight_request(
            verification,
            shallow,
            branch,
            selected_branch,
            expected_head,
            paths,
            sparse_materialization_v1,
        ),
        auth_token,
    )
    .await?;
    let report = match result {
        FetchResult::Report(report) => *report,
        FetchResult::UnsupportedOrHidden => {
            return Err(OakError::Server(
                format!("repository access changed after bounded integrity capability was confirmed; verify the remote and run `oak login --server {remote}` before retrying"),
            ));
        }
    };
    if report.proof_profile.as_deref() != Some("bounded_v1") {
        return Err(OakError::Server(
            "invalid integrity response: server did not echo the requested bounded clone preflight profile"
                .to_string(),
        ));
    }
    if sparse_materialization_v1
        && report.sparse_materialization_protocol.as_deref()
            != Some(SPARSE_MATERIALIZATION_PROTOCOL)
    {
        return Err(OakError::Server(
            "invalid integrity response: server did not acknowledge the requested sparse materialization protocol"
                .to_string(),
        ));
    }
    let selected_evidence = match selected_branch {
        Some(name) => {
            if let Some(evidence) = report.selected_branch.as_ref() {
                // A view preflight names the view commit; `--expected-head`
                // may name either it or the full commit it was derived from.
                let head_matches = expected_head.is_none_or(|head| {
                    evidence.head == head
                        || report.view.as_ref().is_some_and(|view| {
                            view.commits
                                .iter()
                                .any(|m| m.view_hash == evidence.head && m.full_hash == head)
                        })
                });
                if evidence.name != name
                    || !head_matches
                    || evidence.status != "open"
                    || evidence.head.len() != 64
                    || Hash::from_hex(&evidence.head).is_err()
                {
                    return Err(OakError::Server(
                    "invalid integrity response: selected branch identity did not match the requested open branch and optional exact head"
                        .to_string(),
                    ));
                }
            }
            report.selected_branch.clone()
        }
        None => {
            if report.selected_branch.is_some() {
                return Err(OakError::Server(
                    "invalid integrity response: server returned unrequested selected branch identity"
                        .to_string(),
                ));
            }
            None
        }
    };
    // Inconclusive diagnostics need not have completed admission evidence.
    // Every path that actually permits pull still requires both the snapshot
    // and any requested selected-branch identity, including explicit overrides.
    let admission_token = || {
        let token = report.snapshot_token.clone().ok_or_else(|| {
            OakError::Server(
                "invalid integrity response: bounded preflight omitted its snapshot token"
                    .to_string(),
            )
        })?;
        if selected_branch.is_some() && selected_evidence.is_none() {
            return Err(OakError::Server(
                "invalid integrity response: clone proof omitted selected branch identity"
                    .to_string(),
            ));
        }
        Ok(token)
    };
    if proves_complete_health(&report) {
        return Ok((
            admission_token()?,
            std::collections::HashSet::new(),
            selected_evidence,
            ClonePreflightDisposition::Verified,
        ));
    }
    // A partial report can include loss findings without establishing the
    // complete historical-only disposition required to admit degraded clone.
    let known_loss = if report.complete && !report.truncated {
        adjudicated_known_loss_hashes(&report)?
    } else {
        None
    };
    if let Some(hashes) = known_loss {
        let snapshot_token = admission_token()?;
        output::warning(&format!(
            "Server reports {} operator-adjudicated historical blob(s) as permanently unavailable; clone will preserve the history metadata and report omitted content",
            hashes.len()
        ));
        return Ok((
            snapshot_token,
            hashes,
            selected_evidence,
            ClonePreflightDisposition::AdjudicatedKnownLoss,
        ));
    }
    let budget_only = !report.healthy
        && report.status == "content_incomplete"
        && !report.complete
        && report.truncated
        && report.verification == Verification::Metadata
        && !report.findings.is_empty()
        && report.findings.iter().all(is_clone_budget_finding);
    let retry_command = |retry: CloneRetry| {
        clone_retry_command(
            remote,
            repo,
            CloneRetrySelection {
                shallow,
                branch: selected_branch.or(branch),
                detached,
                expected_head,
                paths,
            },
            retry,
        )
    };
    let first_budget_finding = || {
        report
            .findings
            .first()
            .map(|finding| format!("{}: {}", finding.code, finding.detail))
            .unwrap_or_else(|| "bounded proof exhausted its budget".to_string())
    };
    if policy.allow_unverified_budget && budget_only {
        // The explicit override may only pin what the server captured. A
        // server that predates inconclusive admission issues no pin, and
        // without one the download could drift to an unobserved snapshot.
        if report.snapshot_token.is_none() {
            let recommended_next_commands = if shallow {
                Vec::new()
            } else {
                vec![retry_command(CloneRetry::Shallow)]
            };
            let shallow_hint = if recommended_next_commands.is_empty() {
                String::new()
            } else {
                format!(" Next: {}", recommended_next_commands.join("; "))
            };
            return Err(OakError::IntegrityInconclusive {
                detail: format!(
                    "clone stopped before download. {}. This server issued no snapshot token for its inconclusive proof, so --allow-unverified-integrity cannot bind the download to the captured branch roots (upgrade the server). Nothing is known to be missing.{shallow_hint}",
                    first_budget_finding()
                ),
                recommended_next_commands,
            });
        }
        let snapshot_token = admission_token()?;
        output::warning(
            "Clone integrity proof was inconclusive (it exhausted its bounded metadata budget); proceeding because --allow-unverified-integrity was explicitly supplied. Content completeness was NOT proved; the download stays pinned to the proof's captured branch roots and every downloaded object is still hash-verified",
        );
        return Ok((
            snapshot_token,
            std::collections::HashSet::new(),
            selected_evidence,
            ClonePreflightDisposition::BudgetOverride,
        ));
    }
    if budget_only {
        // Inconclusive is not failure: recommend the explicit, independently
        // proved narrower scope first, and the waiver only when the server
        // actually issued the pin it needs. Never retry automatically.
        let mut recommended_next_commands = Vec::new();
        if !shallow {
            recommended_next_commands.push(retry_command(CloneRetry::Shallow));
        }
        if admission_token().is_ok() {
            recommended_next_commands.push(retry_command(CloneRetry::Waiver));
        }
        for command in &report.recommended_next_commands {
            // Either we already offered the shallow retry, or the request
            // was shallow and the hint would repeat the failed command.
            let duplicate_shallow = command.starts_with("oak clone ")
                && command.split_whitespace().any(|word| word == "--shallow");
            if !duplicate_shallow && !recommended_next_commands.contains(command) {
                recommended_next_commands.push(command.clone());
            }
        }
        let guidance = if recommended_next_commands.is_empty() {
            String::new()
        } else {
            format!(" Next: {}", recommended_next_commands.join("; "))
        };
        return Err(OakError::IntegrityInconclusive {
            detail: format!(
                "clone stopped before download. {}. The server's proof ran out of budget before concluding; nothing is known to be missing, and nothing was proved complete.{guidance}",
                first_budget_finding()
            ),
            recommended_next_commands,
        });
    }
    let first = report
        .findings
        .iter()
        .find(|finding| !is_clone_budget_finding(finding))
        .or_else(|| report.findings.first())
        .map(|finding| format!("{}: {}", finding.code, finding.detail))
        .unwrap_or_else(|| "server reported incomplete content".to_string());
    let guidance = if report.recommended_next_commands.is_empty() {
        String::new()
    } else {
        format!(" Next: {}", report.recommended_next_commands.join("; "))
    };
    Err(OakError::Server(format!(
        "content_incomplete: clone stopped before download. {first}.{guidance}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_accepts_only_complete_operator_adjudicated_known_loss() {
        let report: IntegrityReport = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "repo": "acme/widgets",
            "status": "content_incomplete",
            "healthy": false,
            "complete": true,
            "truncated": false,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "known_loss_protocol": "report_v1",
            "snapshot_token": "snapshot",
            "scope": {"commit_count":1,"manifest_count":1,"blob_count":1,"chunk_count":0},
            "findings": [{
                "code": "known_lost_blob",
                "blob_hash": "ab".repeat(32),
                "recoverability": "operator_adjudicated_loss",
                "detail": "legacy bytes unavailable"
            }]
        }))
        .unwrap();

        let hashes = adjudicated_known_loss_hashes(&report)
            .expect("valid report")
            .expect("known loss disposition");
        assert_eq!(hashes, std::collections::HashSet::from(["ab".repeat(32)]));

        let mut current_loss = report.clone();
        current_loss.head_affected = true;
        assert!(
            adjudicated_known_loss_hashes(&current_loss).is_err(),
            "report_v1 must never authorize an incomplete current checkout"
        );

        let mut mixed = report;
        mixed.findings.push(IntegrityFinding {
            code: "missing_chunk_object".to_string(),
            commit_hash: None,
            tree_hash: None,
            manifest_hash: None,
            blob_hash: None,
            chunk_hash: Some("cd".repeat(32)),
            affected: Vec::new(),
            recoverability: "reupload".to_string(),
            detail: "unexpected loss".to_string(),
        });
        assert!(adjudicated_known_loss_hashes(&mixed).is_err());
    }

    async fn mount_bounded_clone_capability(server: &wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity/capabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "clone_preflight_profile": "bounded_v1",
                "credential_presented": true,
                "credential_accepted": true
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[test]
    fn server_wire_fixture_accepts_future_fields_and_defaulted_arrays() {
        let fixture = serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "healthy",
            "healthy": true,
            "verification": "metadata",
            "scope": {"depth": 1, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
            "future_server_field": {"append_only": true}
        });
        let report: IntegrityReport = serde_json::from_value(fixture).unwrap();
        assert!(report.healthy);
        assert!(report.findings.is_empty());
        assert!(report.blob_evidence.is_empty());
    }

    #[tokio::test]
    async fn blob_info_requests_the_bounded_admin_target_budget() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let hash = "a".repeat(64);
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .and(query_param("verify", "bytes"))
            .and(query_param("blob", hash.as_str()))
            .and(query_param("depth", "1024"))
            .and(query_param("branch", "main"))
            .and(query_param("max_chunks", "100000"))
            .and(query_param("max_bytes", "268435456"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "bytes",
                "scope": {
                    "depth": 1024,
                    "commit_count": 1,
                    "manifest_count": 1,
                    "blob_count": 1,
                    "chunk_count": 1,
                    "verified_chunk_count": 1,
                    "verified_byte_count": 12
                },
                "blob_evidence": [{
                    "hash": hash,
                    "metadata_present": true,
                    "mapping_present": true,
                    "chunks": [],
                    "affected": []
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        blob_info_scoped(
            &server.uri(),
            "oak/repo",
            &hash,
            Some(1024),
            Some("main"),
            true,
        )
        .await
        .expect("bounded target inspection succeeds");
    }

    #[tokio::test]
    async fn blob_info_treats_target_history_window_as_verified_scope_not_corruption() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "complete": false,
                "truncated": true,
                "verification": "bytes",
                "scope": {"commit_count": 256, "manifest_count": 256, "blob_count": 1, "chunk_count": 1},
                "blob_evidence": [{
                    "hash": "a".repeat(64), "metadata_present": true, "mapping_present": true
                }],
                "findings": [{
                    "code": "target_history_budget_exhausted",
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "bounded at 256"
                }]
            })))
            .mount(&server)
            .await;

        blob_info_scoped(
            &server.uri(),
            "oak/repo",
            &"a".repeat(64),
            None,
            None,
            false,
        )
        .await
        .expect("history-only truncation is a successful bounded inspection");
    }

    #[tokio::test]
    async fn preflight_stops_before_download_and_preserves_shallow_guidance() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .and(query_param("verify", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 2, "manifest_count": 2, "blob_count": 1, "chunk_count": 0},
                "findings": [{
                    "code": "missing_blob_mapping",
                    "blob_hash": "deadbeef",
                    "affected": [{"commit": "old", "path": "legacy.bin"}],
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "reachable blob deadbeef has no chunk mapping"
                }],
                "head_affected": false,
                "shallow_recovery_available": true,
                "recommended_next_commands": ["oak clone oak/repo --shallow"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let error = preflight_clone(&server.uri(), "oak/repo", false, None, None)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("content_incomplete"));
        assert!(message.contains("stopped before download"));
        assert!(message.contains("oak clone oak/repo --shallow"));
    }

    /// Asked ahead or not, a proof is asked for once, and names a branch only
    /// when the server said it can.
    #[tokio::test]
    async fn preflight_asks_for_one_proof() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (branch, acquires, names_branch) in [
            (None, true, false),
            (None, false, false),
            (Some("task"), true, true),
            (Some("task"), false, false),
        ] {
            let server = MockServer::start().await;
            let mut capability = serde_json::json!({
                "schema_version": 1,
                "clone_preflight_profile": "bounded_v1",
                "credential_accepted": true,
            });
            if acquires {
                capability["selected_branch_acquisition"] = SELECTED_BRANCH_ACQUISITION.into();
            }
            Mock::given(method("GET"))
                .and(path("/api/oak/repo/integrity/capabilities"))
                .respond_with(ResponseTemplate::new(200).set_body_json(capability))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/oak/repo/integrity"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
            ask_clone_preflight_ahead(
                &server.uri(),
                "oak/repo",
                false,
                branch.is_none(),
                Some("key"),
            );
            preflight_clone_acquisition_with_policy_and_token(
                &server.uri(),
                "oak/repo",
                false,
                None,
                branch,
                None,
                false,
                None,
                CloneIntegrityPolicy::default(),
                Some("key"),
            )
            .await
            .err()
            .expect("the server refused the proof");
            let proofs: Vec<bool> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path().ends_with("/integrity"))
                .map(|request| {
                    let query = request.url.query().unwrap();
                    query.contains("selected_branch=task")
                })
                .collect();
            assert_eq!(proofs, [names_branch], "{branch:?} {acquires}");
        }
    }

    #[tokio::test]
    async fn preflight_capability_404_falls_back_only_after_repo_access_is_proven() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity/capabilities"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "repo"
            })))
            .expect(1)
            .mount(&server)
            .await;
        preflight_clone(&server.uri(), "oak/repo", false, None, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn preflight_capability_404_does_not_hide_private_or_unauthorized_repo() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/private/integrity/capabilities"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/oak/private"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let error = preflight_clone(&server.uri(), "oak/private", false, None, None)
            .await
            .expect_err("a hidden repo must not be treated as an old server");
        assert!(error
            .to_string()
            .contains("no public repository 'oak/private'"));
        assert!(error
            .to_string()
            .contains(&format!("oak login --server {}", server.uri())));
    }

    #[tokio::test]
    async fn integrity_404_after_confirmed_capability_is_never_legacy_fallback() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let error = preflight_clone_with_policy(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            CloneIntegrityPolicy {
                allow_legacy_scope: true,
                allow_unverified_budget: false,
            },
        )
        .await
        .expect_err("a modern capability cannot downgrade after access changes");
        assert!(error.to_string().contains("access changed"));
        assert!(error
            .to_string()
            .contains(&format!("oak login --server {}", server.uri())));
    }

    #[tokio::test]
    async fn scoped_clone_requires_explicit_legacy_server_override() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity/capabilities"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "repo"})),
            )
            .mount(&server)
            .await;
        let error = preflight_clone(&server.uri(), "oak/repo", true, Some("feature"), None)
            .await
            .expect_err("scoped legacy clone must not silently widen scope");
        assert!(error.to_string().contains("--allow-legacy-scope"));
        assert!(error
            .to_string()
            .contains("downloaded objects remain hash-verified"));

        preflight_clone_with_policy(
            &server.uri(),
            "oak/repo",
            true,
            Some("feature"),
            None,
            CloneIntegrityPolicy {
                allow_legacy_scope: true,
                allow_unverified_budget: false,
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn legacy_access_never_claims_an_unverifiable_credential_was_accepted() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity/capabilities"))
            .and(header("authorization", "Bearer rejected-token"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo"))
            .and(header("authorization", "Bearer rejected-token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "repo"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let evidence = preflight_clone_with_policy_and_token(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            CloneIntegrityPolicy::default(),
            Some("rejected-token"),
        )
        .await
        .expect("unscoped legacy clone remains compatible");
        assert!(!evidence.credential_accepted);
        assert!(evidence.snapshot_token.is_none());
    }

    #[tokio::test]
    async fn branch_only_clone_requires_explicit_legacy_server_override() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity/capabilities"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "repo"})),
            )
            .mount(&server)
            .await;

        let error = preflight_clone(&server.uri(), "oak/repo", false, Some("feature"), None)
            .await
            .expect_err("branch-only legacy clone must not silently widen scope");
        assert!(error.to_string().contains("--allow-legacy-scope"));
    }

    #[tokio::test]
    async fn explicit_budget_override_never_overrides_corruption_findings() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "complete": false,
                "truncated": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 100001},
                "findings": [{
                    "code": "missing_chunk_object",
                    "blob_hash": "deadbeef",
                    "affected": [],
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "missing object"
                }, {
                    "code": "clone_preflight_traversal_budget_exhausted",
                    "affected": [],
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "100000 probes attempted"
                }]
            })))
            .mount(&server)
            .await;

        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            None,
            false,
            None,
            CloneIntegrityPolicy {
                allow_legacy_scope: false,
                allow_unverified_budget: true,
            },
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("real corruption cannot be bypassed");
        assert!(error.to_string().contains("missing_chunk_object"));
    }

    #[tokio::test]
    async fn explicit_budget_override_allows_only_bounded_proof_exhaustion() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "complete": false,
                "truncated": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 100001},
                "findings": [{
                    "code": "clone_preflight_history_budget_exhausted",
                    "affected": [],
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "100000 probes attempted"
                }]
            })))
            .mount(&server)
            .await;

        preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            None,
            false,
            None,
            CloneIntegrityPolicy {
                allow_legacy_scope: false,
                allow_unverified_budget: true,
            },
            (Verification::Metadata, None, false),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn clone_budget_exhaustion_recommends_the_safe_explicit_override() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "complete": false,
                "truncated": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 100001},
                "findings": [{
                    "code": "clone_preflight_history_budget_exhausted",
                    "affected": [],
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "100000 probes attempted"
                }],
                "recommended_next_commands": [
                    "oak doctor --repo oak/repo --verify bytes --depth 1 --max-bytes 67108864"
                ]
            })))
            .mount(&server)
            .await;

        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            None,
            false,
            None,
            CloneIntegrityPolicy::default(),
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("budget exhaustion remains fail closed by default");
        assert!(
            error.to_string().contains(&format!(
                "oak clone oak/repo --allow-unverified-integrity --server {}",
                server.uri()
            )),
            "{error}"
        );
    }

    #[tokio::test]
    async fn pinned_clone_budget_guidance_preserves_full_selection_and_pin() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let expected = "a".repeat(64);
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "complete": false,
                "truncated": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "selected_branch": {"name": "feature", "head": expected, "status": "open"},
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "findings": [{
                    "code": "clone_preflight_wall_budget_exhausted",
                    "affected": [],
                    "recoverability": "unknown",
                    "detail": "synthetic bounded proof budget"
                }],
                "recommended_next_commands": []
            })))
            .mount(&server)
            .await;

        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            Some("feature"),
            Some(&expected),
            false,
            None,
            CloneIntegrityPolicy::default(),
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("budget exhaustion remains fail closed by default");
        assert!(
            matches!(error, OakError::IntegrityInconclusive { .. }),
            "{error:?}"
        );
        let message = error.to_string();
        // The waiver keeps the full-history selection and the exact pin;
        // narrowing is offered only as its own, separately proved command.
        let remote = server.uri();
        let waiver = format!(
            "oak clone oak/repo --branch feature --expected-head {expected} --allow-unverified-integrity --server {remote}"
        );
        let narrower = format!(
            "oak clone oak/repo --shallow --branch feature --expected-head {expected} --server {remote}"
        );
        assert!(message.contains(&waiver), "{message}");
        assert!(message.contains(&narrower), "{message}");
        assert!(
            message.find(&narrower) < message.find(&waiver),
            "the verifiable narrower scope is recommended before the waiver: {message}"
        );
    }

    #[tokio::test]
    async fn clone_budget_guidance_shell_quotes_every_dynamic_argument() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let expected = "b".repeat(64);
        let selected = "feature; printf QA_MARKER";
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": false,
                "complete": false,
                "truncated": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "selected_branch": {"name": selected, "head": expected, "status": "open"},
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "findings": [{
                    "code": "clone_preflight_history_budget_exhausted",
                    "affected": [],
                    "recoverability": "unknown",
                    "detail": "synthetic bounded proof budget"
                }],
                "recommended_next_commands": []
            })))
            .mount(&server)
            .await;

        let path_with_quote = "docs/it's $(data)".to_string();
        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            true,
            Some(selected),
            Some(selected),
            Some(&expected),
            false,
            Some(std::slice::from_ref(&path_with_quote)),
            CloneIntegrityPolicy::default(),
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("budget exhaustion remains fail closed by default");
        let message = error.to_string();
        assert!(
            message.contains("--branch 'feature; printf QA_MARKER'"),
            "{message}"
        );
        assert!(
            message.contains("--path 'docs/it'\\''s $(data)'"),
            "{message}"
        );
        assert!(message.contains("--shallow"), "{message}");
        assert!(
            message.contains(&format!("--expected-head {expected}")),
            "{message}"
        );
    }

    #[tokio::test]
    async fn doctor_rejects_a_weaker_verification_mode_than_requested() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"depth": 1, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "findings": []
            })))
            .mount(&server)
            .await;

        let error = doctor(
            &server.uri(),
            "oak/repo",
            Verification::Existence,
            Some(1),
            Some(1),
            None,
            true,
        )
        .await
        .expect_err("metadata cannot satisfy an existence request");
        assert!(error.to_string().contains("invalid integrity response"));
    }

    #[tokio::test]
    async fn blob_info_rejects_a_weaker_verification_mode_than_requested() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 1},
                "findings": []
            })))
            .mount(&server)
            .await;

        let error = blob_info_scoped(&server.uri(), "oak/repo", &"a".repeat(64), None, None, true)
            .await
            .expect_err("metadata cannot satisfy a byte-verification request");
        assert!(error.to_string().contains("invalid integrity response"));
    }

    #[tokio::test]
    async fn anonymous_public_clone_requests_the_cheap_metadata_proof() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .and(query_param("verify", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 1},
                "findings": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        preflight_clone(&server.uri(), "oak/repo", false, None, None)
            .await
            .expect("metadata proof is sufficient before byte-verified pull");
    }

    #[test]
    fn authentication_never_silently_strengthens_clone_preflight() {
        assert_eq!(clone_preflight_verification(), Verification::Metadata);
    }

    #[tokio::test]
    async fn doctor_rejects_silently_clamped_depth_report() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "verification": "existence",
                "scope": {"depth": 10000, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0}
            })))
            .mount(&server)
            .await;
        let error = doctor(
            &server.uri(),
            "oak/repo",
            Verification::Existence,
            Some(10001),
            None,
            None,
            true,
        )
        .await
        .expect_err("client must reject a silently narrowed proof");
        assert!(error.to_string().contains("invalid integrity scope"));
    }

    #[tokio::test]
    async fn preflight_proves_selected_branch_and_sparse_cone() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .and(query_param("verify", "metadata"))
            .and(query_param("depth", "1"))
            .and(query_param("branch", "feature"))
            .and(query_param("paths", "src,docs/api"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"depth": 1, "commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "head_affected": false,
                "shallow_recovery_available": false
            })))
            .expect(1)
            .mount(&server)
            .await;

        preflight_clone(
            &server.uri(),
            "oak/repo",
            true,
            Some("feature"),
            Some(&["src".to_string(), "docs/api".to_string()]),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unpinned_selected_branch_proof_rejects_non_native_head_length() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "selected",
                "selected_branch": {"name": "feature", "head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "status": "open"},
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "findings": []
            })))
            .mount(&server)
            .await;

        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            Some("feature"),
            None,
            false,
            None,
            CloneIntegrityPolicy::default(),
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("selected head must use Oak's native full identity");
        assert!(error.to_string().contains("selected branch identity"));
    }

    #[tokio::test]
    async fn byte_doctor_requires_explicit_depth_and_budget() {
        let error = doctor(
            "http://unused.invalid",
            "oak/repo",
            Verification::Bytes,
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("requires --depth"));
    }

    #[tokio::test]
    async fn doctor_rejects_contradictory_incomplete_healthy_report() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": false,
                "verification": "existence",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0}
            })))
            .mount(&server)
            .await;

        let error = doctor(
            &server.uri(),
            "oak/repo",
            Verification::Existence,
            Some(1),
            None,
            None,
            true,
        )
        .await
        .expect_err("incomplete report cannot be accepted as healthy");
        assert!(error.to_string().contains("content_incomplete"));
    }

    #[tokio::test]
    async fn clone_rejects_contradictory_truncated_healthy_report() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": true,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0}
            })))
            .mount(&server)
            .await;

        let error = preflight_clone(&server.uri(), "oak/repo", false, None, None)
            .await
            .expect_err("truncated report cannot authorize clone");
        assert!(error.to_string().contains("content_incomplete"));
    }

    #[tokio::test]
    async fn clone_rejects_integrity_report_for_a_different_repository() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/different",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "wrong-repository-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0},
                "findings": []
            })))
            .mount(&server)
            .await;

        let error = preflight_clone(&server.uri(), "oak/repo", false, None, None)
            .await
            .expect_err("wrong-repository evidence must not authorize clone");
        assert!(error
            .to_string()
            .contains("repository identity did not match"));
        assert!(!error.to_string().contains("oak/different"));
    }

    #[tokio::test]
    async fn doctor_rejects_contradictory_status_on_healthy_report() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "content_incomplete",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "existence",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0}
            })))
            .mount(&server)
            .await;

        let error = doctor(
            &server.uri(),
            "oak/repo",
            Verification::Existence,
            Some(1),
            None,
            None,
            true,
        )
        .await
        .expect_err("non-healthy status cannot authorize doctor success");
        assert!(error.to_string().contains("content_incomplete"));
    }

    #[tokio::test]
    async fn clone_rejects_healthy_report_with_findings() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_bounded_clone_capability(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "schema_version": 1,
                "repo": "oak/repo",
                "status": "healthy",
                "healthy": true,
                "complete": true,
                "truncated": false,
                "verification": "metadata",
                "proof_profile": "bounded_v1",
                "snapshot_token": "test-snapshot",
                "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 1, "chunk_count": 0},
                "findings": [{
                    "code": "missing_blob_mapping",
                    "blob_hash": "deadbeef",
                    "affected": [],
                    "recoverability": "requires_authoritative_bytes",
                    "detail": "contradictory finding"
                }]
            })))
            .mount(&server)
            .await;

        let error = preflight_clone(&server.uri(), "oak/repo", false, None, None)
            .await
            .expect_err("findings cannot authorize clone");
        assert!(error.to_string().contains("content_incomplete"));
    }

    #[tokio::test]
    async fn doctor_rejects_zero_depth_before_network() {
        let error = doctor(
            "http://unused.invalid",
            "oak/repo",
            Verification::Existence,
            Some(0),
            None,
            None,
            true,
        )
        .await
        .expect_err("zero depth must be invalid");
        assert!(error.to_string().contains("greater than zero"));
    }

    /// Wall-budget report exactly as a given server generation emits it.
    /// `with_pin` is the post-A1 server (inconclusive label + snapshot pin);
    /// without it, the currently deployed server (legacy label, no pin).
    fn wall_budget_clone_report(with_pin: bool) -> serde_json::Value {
        let mut report = serde_json::json!({
            "schema_version": 1,
            "repo": "oak/repo",
            "status": "content_incomplete",
            "healthy": false,
            "complete": false,
            "truncated": true,
            "verification": "metadata",
            "proof_profile": "bounded_v1",
            "known_loss_protocol": "report_v1",
            "scope": {"commit_count": 0, "manifest_count": 0, "blob_count": 0, "chunk_count": 0},
            "findings": [{
                "code": "clone_preflight_wall_budget_exhausted",
                "recoverability": "requires_authoritative_bytes",
                "detail": "integrity inspection exceeded its 45-second request wall budget"
            }],
            "head_affected": false,
            "shallow_recovery_available": false
        });
        if with_pin {
            report["snapshot_token"] = serde_json::json!("inconclusive-pin");
            report["findings"][0]["recoverability"] = serde_json::json!("inconclusive");
        }
        report
    }

    async fn wall_budget_clone(
        with_pin: bool,
        policy: CloneIntegrityPolicy,
    ) -> Result<(
        String,
        std::collections::HashSet<String>,
        Option<SelectedBranchEvidence>,
        ClonePreflightDisposition,
    )> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(wall_budget_clone_report(with_pin)),
            )
            .expect(1)
            .mount(&server)
            .await;
        preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            None,
            false,
            None,
            policy,
            (Verification::Metadata, None, false),
        )
        .await
    }

    #[tokio::test]
    async fn plain_full_clone_refuses_an_inconclusive_proof_even_with_a_pin() {
        for with_pin in [false, true] {
            let error = wall_budget_clone(with_pin, CloneIntegrityPolicy::default())
                .await
                .expect_err("an inconclusive proof never admits a plain full clone");
            assert!(
                matches!(error, OakError::IntegrityInconclusive { .. }),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(message.contains("--shallow"), "{message}");
            assert!(
                message.contains("nothing is known to be missing"),
                "{message}"
            );
            assert!(!message.starts_with("Server error"), "{message}");
            // The waiver is only offered when the server issued the pin it
            // needs; otherwise it would be dead advice.
            assert_eq!(
                message.contains("--allow-unverified-integrity"),
                with_pin,
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn explicit_waiver_uses_an_inconclusive_pin_and_is_labelled_as_such() {
        let (token, lost, _, disposition) = wall_budget_clone(
            true,
            CloneIntegrityPolicy {
                allow_legacy_scope: false,
                allow_unverified_budget: true,
            },
        )
        .await
        .expect("explicit waiver admits an inconclusive, pinned proof");
        assert_eq!(token, "inconclusive-pin");
        assert!(lost.is_empty());
        assert_eq!(disposition, ClonePreflightDisposition::BudgetOverride);
        assert_eq!(
            disposition.proof_scope(),
            "snapshot_bound_budget_incomplete"
        );
    }

    #[tokio::test]
    async fn explicit_waiver_against_a_server_without_pins_fails_honestly() {
        // Currently deployed servers (pre-A1) return no pin on wall budget.
        let error = wall_budget_clone(
            false,
            CloneIntegrityPolicy {
                allow_legacy_scope: false,
                allow_unverified_budget: true,
            },
        )
        .await
        .expect_err("a waiver cannot proceed without a snapshot pin");
        assert!(
            matches!(error, OakError::IntegrityInconclusive { .. }),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("snapshot token"), "{message}");
        assert!(message.contains("upgrade the server"), "{message}");
        assert!(
            message.contains("oak clone oak/repo --shallow --server"),
            "{message}"
        );
        assert!(!message.contains("invalid integrity response"), "{message}");
    }

    #[tokio::test]
    async fn waiver_scope_never_widens_to_server_labelled_inconclusive_codes() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let mut report = wall_budget_clone_report(true);
        report["findings"][0]["code"] =
            serde_json::json!("clone_preflight_future_budget_exhausted");
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(report))
            .mount(&server)
            .await;
        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            None,
            false,
            None,
            CloneIntegrityPolicy {
                allow_legacy_scope: false,
                allow_unverified_budget: true,
            },
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("only the fixed budget codes can be waived");
        assert!(
            matches!(error, OakError::Server(_)),
            "an unknown finding stays a hard content_incomplete refusal: {error:?}"
        );
    }

    #[tokio::test]
    async fn shallow_budget_refusal_does_not_recommend_itself() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let mut report = wall_budget_clone_report(false);
        report["scope"]["depth"] = serde_json::json!(1);
        report["recommended_next_commands"] =
            serde_json::json!(["oak clone oak/repo --shallow --server https://oak.space"]);
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(report))
            .mount(&server)
            .await;
        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            true,
            None,
            None,
            None,
            false,
            None,
            CloneIntegrityPolicy::default(),
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("inconclusive shallow proof still refuses");
        let message = error.to_string();
        assert!(!message.contains("Next:"), "{message}");
    }

    #[tokio::test]
    async fn server_shallow_recommendation_is_not_duplicated() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let mut report = wall_budget_clone_report(true);
        report["recommended_next_commands"] =
            serde_json::json!(["oak clone oak/repo --shallow --server https://oak.space"]);
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(report))
            .mount(&server)
            .await;
        let error = preflight_clone_with_policy_and_verification(
            &server.uri(),
            "oak/repo",
            false,
            None,
            None,
            None,
            false,
            None,
            CloneIntegrityPolicy::default(),
            (Verification::Metadata, None, false),
        )
        .await
        .expect_err("inconclusive proof refuses");
        let message = error.to_string();
        assert_eq!(message.matches("--shallow").count(), 1, "{message}");
    }

    async fn busy_then(
        busy: ResponseTemplateSpec,
        busy_times: u64,
        then_healthy: bool,
    ) -> (Result<()>, std::time::Duration, usize) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        let mut template = ResponseTemplate::new(429).set_body_json(busy.body);
        if let Some(retry_after) = busy.retry_after {
            template = template.insert_header("retry-after", retry_after);
        }
        Mock::given(method("GET"))
            .and(path("/api/oak/repo/integrity"))
            .respond_with(template)
            .up_to_n_times(busy_times)
            .with_priority(1)
            .mount(&server)
            .await;
        if then_healthy {
            Mock::given(method("GET"))
                .and(path("/api/oak/repo/integrity"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "schema_version": 1,
                    "repo": "oak/repo",
                    "status": "healthy",
                    "healthy": true,
                    "verification": "metadata",
                    "scope": {"commit_count": 1, "manifest_count": 1, "blob_count": 0, "chunk_count": 0}
                })))
                .with_priority(2)
                .mount(&server)
                .await;
        }
        let started = std::time::Instant::now();
        let result = doctor(
            &server.uri(),
            "oak/repo",
            Verification::Metadata,
            None,
            None,
            None,
            true,
        )
        .await;
        let requests = server.received_requests().await.unwrap_or_default().len();
        (result, started.elapsed(), requests)
    }

    struct ResponseTemplateSpec {
        body: serde_json::Value,
        retry_after: Option<&'static str>,
    }

    #[tokio::test]
    async fn legacy_untyped_busy_response_is_retried_after_its_retry_after() {
        // Exact shape of the currently deployed server's 429.
        let (result, elapsed, requests) = busy_then(
            ResponseTemplateSpec {
                body: serde_json::json!({
                    "error": "an integrity proof for this repository is already running; retry after 2 seconds"
                }),
                retry_after: Some("2"),
            },
            1,
            true,
        )
        .await;
        result.expect("admitted after one Retry-After interval");
        assert_eq!(requests, 2);
        let asked = std::time::Duration::from_secs(2);
        assert!(elapsed >= crate::test_waits::scaled(asked), "{elapsed:?}");
    }

    #[tokio::test]
    async fn typed_busy_beyond_the_admission_budget_fails_fast_and_typed() {
        let (result, elapsed, requests) = busy_then(
            ResponseTemplateSpec {
                body: serde_json::json!({
                    "error": "the server is at its integrity proof capacity; retry after 3 seconds",
                    "code": "integrity_busy_server",
                    "retry_after_seconds": 600
                }),
                retry_after: Some("600"),
            },
            u64::MAX,
            false,
        )
        .await;
        let error = result.expect_err("a wait past the budget is not attempted");
        assert!(
            matches!(error, OakError::IntegrityAdmissionBusy(_)),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("capacity"), "{message}");
        assert!(!message.contains("this repository"), "{message}");
        assert!(message.contains("600s"), "{message}");
        assert!(message.contains("Nothing was downloaded"), "{message}");
        assert_eq!(requests, 1);
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    }

    #[test]
    fn doctor_outcome_distinguishes_inconclusive_from_failure() {
        let mut report: IntegrityReport =
            serde_json::from_value(wall_budget_clone_report(false)).unwrap();
        // Legacy servers mislabel budget exhaustion; the code still decides.
        report.findings[0].code = "integrity_wall_budget_exhausted".to_string();
        assert_eq!(diagnostic_outcome(&report), "inconclusive");
        report.findings[0].recoverability = "inconclusive".to_string();
        assert_eq!(diagnostic_outcome(&report), "inconclusive");

        let mut mixed = report.clone();
        mixed.findings.push(IntegrityFinding {
            code: "missing_blob_mapping".to_string(),
            commit_hash: None,
            tree_hash: None,
            manifest_hash: None,
            blob_hash: Some("ab".repeat(32)),
            chunk_hash: None,
            affected: Vec::new(),
            recoverability: "requires_authoritative_bytes".to_string(),
            detail: "missing".to_string(),
        });
        assert_eq!(diagnostic_outcome(&mixed), "failed");

        let error = finish_diagnostic(report, true).expect_err("inconclusive is not success");
        assert!(
            matches!(error, OakError::IntegrityInconclusive { .. }),
            "{error:?}"
        );
        let error = finish_diagnostic(mixed, true).expect_err("failure");
        assert!(matches!(error, OakError::Server(_)), "{error:?}");
    }

    #[tokio::test]
    async fn non_admission_429_fails_at_once_without_retry() {
        // The hourly physical-verification limiter sends no Retry-After and
        // counts refused requests; retrying it would lock the caller out.
        let (result, elapsed, requests) = busy_then(
            ResponseTemplateSpec {
                body: serde_json::json!({
                    "error": "physical integrity verification rate limit exceeded; retry later or use verify=metadata"
                }),
                retry_after: None,
            },
            u64::MAX,
            false,
        )
        .await;
        let error = result.expect_err("rate limit is not an admission refusal");
        assert!(matches!(error, OakError::Server(_)), "{error:?}");
        assert!(error.to_string().contains("rate limit exceeded"), "{error}");
        assert_eq!(requests, 1);
        // `requests` proves there was no retry; this only catches a sleep
        // before failing, so leave room for a slow round trip on a busy box.
        assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");
    }

    #[tokio::test]
    async fn busy_body_is_bounded_and_stripped_of_terminal_controls() {
        let huge = format!("\u{1b}[31m{}", "x".repeat(1024 * 1024));
        let (result, _, requests) = busy_then(
            ResponseTemplateSpec {
                body: serde_json::json!({ "error": huge }),
                retry_after: Some("600"),
            },
            u64::MAX,
            false,
        )
        .await;
        let message = result.expect_err("beyond budget").to_string();
        assert_eq!(requests, 1);
        assert!(message.len() < 2048, "{} bytes", message.len());
        assert!(
            !message.contains('\u{1b}'),
            "escape codes must not reach the terminal"
        );
    }

    #[tokio::test]
    async fn unusable_or_distant_retry_after_is_not_replaced_by_polling() {
        for header in [
            "Wed, 21 Oct 2099 07:28:00 GMT",
            "soon",
            "99999999999999999999999",
        ] {
            let (result, elapsed, requests) = busy_then(
                ResponseTemplateSpec {
                    body: serde_json::json!({"error": "busy", "code": "integrity_busy_server"}),
                    retry_after: Some(header),
                },
                u64::MAX,
                false,
            )
            .await;
            let error = result.expect_err("cannot honour this Retry-After within budget");
            assert!(
                matches!(error, OakError::IntegrityAdmissionBusy(_)),
                "{header}: {error:?}"
            );
            assert_eq!(requests, 1, "{header}");
            assert!(
                elapsed < std::time::Duration::from_secs(10),
                "{header}: {elapsed:?}"
            );
        }
    }

    #[test]
    fn retry_after_parses_delta_seconds_and_http_dates() {
        assert_eq!(
            parse_retry_after("5"),
            RetryAfter::Wait(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            parse_retry_after("0"),
            RetryAfter::Wait(std::time::Duration::from_secs(1))
        );
        assert_eq!(parse_retry_after("-5"), RetryAfter::Unusable);
        assert_eq!(parse_retry_after(""), RetryAfter::Unusable);
        let soon = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        match parse_retry_after(&soon) {
            RetryAfter::Wait(wait) => assert!(wait.as_secs() >= 25 && wait.as_secs() <= 31),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn doctor_classification_uses_known_budget_codes_not_labels() {
        let mut report: IntegrityReport =
            serde_json::from_value(wall_budget_clone_report(false)).unwrap();
        report.findings[0].code = "missing_blob_mapping".to_string();
        report.findings[0].recoverability = "inconclusive".to_string();
        assert_eq!(
            diagnostic_outcome(&report),
            "failed",
            "a server label cannot make a content failure inconclusive"
        );
        for code in [
            "finding_budget_exhausted",
            "target_evidence_budget_exhausted",
        ] {
            report.findings[0].code = code.to_string();
            report.findings[0].recoverability = "requires_authoritative_bytes".to_string();
            assert_eq!(diagnostic_outcome(&report), "inconclusive", "{code}");
        }
    }

    #[test]
    fn detached_retry_commands_carry_detached_and_never_branch_main() {
        let pin = "a".repeat(64);
        let pinned = clone_retry_command(
            "https://oak.example",
            "oak/repo",
            CloneRetrySelection {
                shallow: false,
                // A pinned detached clone selects main on the wire.
                branch: Some("main"),
                detached: true,
                expected_head: Some(&pin),
                paths: None,
            },
            CloneRetry::Shallow,
        );
        assert_eq!(
            pinned,
            format!(
                "oak clone oak/repo --shallow --detached --expected-head {pin} --server https://oak.example"
            )
        );
        assert!(!pinned.contains("--branch"));
        let unpinned = clone_retry_command(
            "https://oak.example",
            "oak/repo",
            CloneRetrySelection {
                shallow: false,
                branch: None,
                detached: true,
                expected_head: None,
                paths: None,
            },
            CloneRetry::Waiver,
        );
        assert!(unpinned.contains(" --detached "), "{unpinned}");
    }

    #[test]
    fn clone_retry_commands_redact_remote_credentials() {
        let command = clone_retry_command(
            "https://agent:s3cret@oak.example",
            "oak/repo",
            CloneRetrySelection {
                shallow: false,
                branch: None,
                detached: false,
                expected_head: None,
                paths: None,
            },
            CloneRetry::Shallow,
        );
        assert_eq!(
            command,
            "oak clone oak/repo --shallow --server https://oak.example"
        );
    }
}
