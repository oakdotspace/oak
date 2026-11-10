use thiserror::Error;

#[derive(Debug)]
pub struct FinishPreflightError {
    pub blocker: String,
    pub message: String,
    pub pending_phases: Vec<String>,
    pub retry_command: Option<String>,
    pub manual_recovery_commands: Vec<String>,
}

impl std::fmt::Display for FinishPreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug)]
pub struct FinishPhaseError {
    pub phase: String,
    pub completed_phases: Vec<String>,
    pub pending_phases: Vec<String>,
    pub message: String,
    pub retry_command: Option<String>,
    pub manual_recovery_commands: Vec<String>,
}

impl std::fmt::Display for FinishPhaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug)]
pub struct CommitPhaseError {
    pub phase: String,
    pub committed: bool,
    pub pushed: bool,
    pub published: bool,
    pub remote_contacted: bool,
    pub branch: String,
    pub head_before: Option<String>,
    pub head_after: Option<String>,
    pub unpushed_commit_count: usize,
    pub message: String,
    pub retry_command: Option<String>,
    pub manual_recovery_commands: Vec<String>,
}

impl std::fmt::Display for CommitPhaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Error, Debug)]
pub enum OakError {
    #[error("Disk full at '{path}': no free storage is available for the repository database or its journal")]
    DiskFull { path: String },

    #[error(
        "Repository not found. Run 'oak init' to create a repository here, or 'oak clone <repo>' to clone an existing one."
    )]
    RepoNotFound,

    #[error("Repository already exists at this location")]
    RepoAlreadyExists,

    #[error("No commits yet")]
    NoCommits,

    #[error("Invalid hash: {0}")]
    InvalidHash(String),

    #[error("{0}")]
    InvalidPath(String),

    #[error("Blob not found: {0}")]
    BlobNotFound(String),

    #[error("Commit not found: {0}")]
    CommitNotFound(String),

    #[error("Branch not found: {0}")]
    BranchNotFound(String),

    #[error("Branch '{0}' already exists")]
    BranchAlreadyExists(String),

    #[error("Branch '{0}' is closed")]
    BranchClosed(String),

    #[error("No commits in branch")]
    NoEdits,

    #[error("Manifest not found: {0}")]
    ManifestNotFound(String),

    #[error("Working directory has uncommitted changes")]
    UncommittedChanges,

    #[error("Working tree changed while capture was in progress: {detail}. Retry the capture.")]
    WorktreeCaptureRaced { detail: String },

    #[error("Change capture does not support repository hash format {0:?}")]
    UnsupportedChangeCaptureFormat(String),

    #[error("Change capture excluded requested path {path:?}: {reason}. {remedy}")]
    ChangeCaptureScopeExcluded {
        path: String,
        reason: String,
        remedy: String,
    },

    #[error("Captured blob integrity check failed for {path:?} ({hash}): {detail}")]
    CapturedBlobIntegrity {
        path: String,
        hash: String,
        detail: String,
    },

    #[error("Captured tree integrity check failed for {hash}: {detail}")]
    CapturedTreeIntegrity { hash: String, detail: String },

    #[error("Change capture {capture_id:?} was not found. Rerun `oak change capture --json` to create a durable local lookup record.")]
    ChangeCaptureNotFound { capture_id: String },

    #[error("Change capture {capture_id:?} failed durable lookup validation: {detail}")]
    ChangeCaptureIntegrity { capture_id: String, detail: String },

    #[error("{0}")]
    DirtyWorkingTree(String),

    #[error("Conflict detected: remote has diverged. Pull changes first.")]
    ConflictDetected,

    #[error(
        "This branch's local history isn't anchored on the remote's.\nRun 'oak pull' to converge: it re-parents the branch onto the remote and keeps your local commits (overlapping edits open the normal conflict flow).\nIf you want the remote's state instead, 'oak pull --force' re-syncs after parking local commits as '<branch>.orphaned-<timestamp>' — nothing is deleted."
    )]
    LocalCommitsNotInRemoteHistory,

    #[error(
        "The remote branch has commits this clone doesn't have.\nRun 'oak pull' to bring them in and converge (your local commits are kept), then push again."
    )]
    RemoteCommitsNotInLocalHistory,

    #[error("Remote repository not configured")]
    RemoteNotConfigured,

    #[error(
        "remote has moved to {origin} — run `oak push -r {origin}` to update this repo's remote"
    )]
    RemoteMoved { origin: String },

    #[error("Repository '{0}' not found on server")]
    RemoteRepoNotFound(String),

    #[error("Repository '{0}' already exists on server")]
    RemoteRepoAlreadyExists(String),

    #[error("Merge failed: {0}")]
    MergeFailed(String),

    #[error(
        "Incomplete ancestry while finding common ancestor between '{left}' and '{right}'. Missing commit(s): {missing}. Run 'oak fetch' or 'oak pull --force' to repair local history."
    )]
    IncompleteAncestry {
        left: String,
        right: String,
        missing: String,
    },

    #[error(
        "Incomplete manifest data while merging '{left}' with '{right}'. Missing manifest(s): {missing}. Run 'oak fetch' or 'oak pull --force' to repair local history."
    )]
    IncompleteManifestData {
        left: String,
        right: String,
        missing: String,
    },

    #[error(
        "Incomplete commit data while reading {context}. Missing commit(s): {missing}. Run 'oak fetch' or 'oak pull --force' to repair local history."
    )]
    IncompleteCommitData { context: String, missing: String },

    #[error(
        "Incomplete blob data while reading {context}. Missing blob(s): {missing}. Run 'oak fetch' or 'oak pull --force' to repair local history."
    )]
    IncompleteBlobData { context: String, missing: String },

    #[error(
        "No verified common ancestor found between '{left}' and '{right}'. Run 'oak fetch' or 'oak pull --force' to repair local history."
    )]
    NoVerifiedCommonAncestor { left: String, right: String },

    #[error("Merge conflict: {0} file(s) modified on both branches since fork")]
    MergeConflict(usize),

    #[error("Merge invariant violation: {0}")]
    MergeInvariantViolation(String),

    #[error("Merge prediction uncertified: {0}")]
    MergePredictionUncertified(String),

    /// A remote content-integrity proof ran out of budget before it could
    /// conclude. This is neither proof of health nor evidence of missing
    /// content; callers must not treat it as either.
    #[error("Integrity proof inconclusive: {detail}")]
    IntegrityInconclusive {
        detail: String,
        /// Exact, shell-quoted invocations for the natural next step, in
        /// preference order (e.g. the narrower `--shallow` clone first).
        recommended_next_commands: Vec<String>,
    },

    /// The server's clone admission (integrity snapshot) token is too large to
    /// send back in the pull request URL. Raised before the pull request is
    /// sent; nothing was downloaded. The token itself is never echoed.
    #[error("Clone admission token too large: {detail}")]
    CloneAdmissionTokenTooLarge {
        detail: String,
        /// Exact, shell-quoted invocations that work from the caller's
        /// working directory (the same clone with `--shallow`), or empty
        /// when no narrower retry of this invocation exists.
        recommended_next_commands: Vec<String>,
    },

    /// The server refused to start an integrity proof because it was busy
    /// and the client's bounded wait for admission ran out. Nothing was
    /// downloaded or created.
    #[error("Integrity proof not admitted: {0}")]
    IntegrityAdmissionBusy(String),

    #[error("A merge is already in progress. Use 'oak merge --continue' or 'oak merge --abort'.")]
    MergeInProgress,

    /// A working-tree update (pull, sync, reset, ...) was killed part-way and
    /// its record is still in `.oak/WORKTREE_UPDATE`. `next_commands` are the
    /// exact recovery invocations.
    #[error("{message}")]
    InterruptedWorktreeUpdate {
        message: String,
        next_commands: Vec<String>,
    },

    #[error("No merge in progress.")]
    NoMergeInProgress,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Database error: {0}")]
    Database(String),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("HTTP error: {0}")]
    Http(String),

    #[error("Server error: {0}")]
    Server(String),

    #[error(
        "{operation} outcome is unconfirmed: {reason}. No automatic mutation retry was attempted; inspect remote state read-only before deciding whether to retry."
    )]
    PublicationUnconfirmed {
        operation: String,
        reason: String,
        reconciliation_commands: Vec<String>,
    },

    #[error(
        "The server at {remote} refused the request with HTTP {status}: {}",
        if *status == 403 {
            "the credential is not allowed to do this"
        } else {
            "authentication is required. Run `oak login` (or set OAK_API_KEY) and retry"
        }
    )]
    AuthRequired { remote: String, status: u16 },

    #[error("R2 storage error: {0}")]
    R2(String),

    #[error("Git operation error: {0}")]
    Git(String),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("{0}")]
    FinishPreflight(Box<FinishPreflightError>),

    #[error("{0}")]
    FinishPhaseFailed(Box<FinishPhaseError>),

    #[error("{0}")]
    CommitPhaseFailed(Box<CommitPhaseError>),

    #[error(
        "Repository is locked by another process. If no other oak process is running, remove the lock file (.oak/wdlock, or .oak/publication-attempts/wdlock while publishing)"
    )]
    RepoLocked,

    #[error("Operation '{op}' is not supported by the {backend} backend")]
    Unsupported {
        backend: &'static str,
        op: &'static str,
    },

    #[error("Group '{0}' not found in this organization")]
    GroupNotFound(String),

    #[error("{0}")]
    InvalidArgument(String),

    /// The server withheld content because a path-based permission rule
    /// denies this user (an access boundary on the server). Not a data gap —
    /// the fix is an access grant, not a re-pull. The message names what was
    /// withheld (paths when known, blob hashes otherwise).
    #[error("{0}")]
    RestrictedContent(String),

    /// A read-modify-write of the branch description (`oak desc --append`)
    /// was refused because the local copy is not a verified image of the
    /// remote one. Nothing was written locally or remotely. `state` is a
    /// stable machine label (`pending_local_edit`, `remote_changed`,
    /// `remote_unverified`); `refresh_commands` are exact commands that bring
    /// the local copy up to date or let the caller inspect both sides.
    #[error("{message}")]
    DescriptionStale {
        branch: String,
        state: String,
        message: String,
        refresh_commands: Vec<String>,
    },

    /// The approvals gate or `oak approve` refused (`code` says why). Waiting
    /// never clears it.
    #[error("{message}")]
    ApprovalRefused {
        code: String,
        message: String,
        missing: Vec<MissingApproval>,
        /// Other boundaries missing an approval, which the caller can't read.
        hidden: usize,
        recommended_next_commands: Vec<String>,
    },

    /// Publication is impossible with the protocols the server advertises
    /// (for example the push needs `staged_v1` and the server has not
    /// activated it). A deterministic server-capability refusal, not a usage
    /// error: retrying unchanged cannot succeed until the server's
    /// capabilities or the outgoing history change. `message` names the
    /// measured totals and the limits they exceed and says whether remote
    /// state was mutated.
    #[error("{message}")]
    PushCapabilityUnavailable {
        message: String,
        recommended_next_commands: Vec<String>,
    },

    /// A partial checkout (a view) holds work outside its directories: the
    /// server would refuse the push, so it's caught before the commit.
    #[error("{} path(s) outside this checkout's directories (first: {}); add them (`oak sparse add DIR`), or remove them", paths.len(), paths.first().map(String::as_str).unwrap_or_default())]
    PathOutsideView {
        paths: Vec<String>,
        recommended_next_commands: Vec<String>,
    },
}

/// An ownership boundary a merge still needs an approval for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MissingApproval {
    /// The boundary's directory (`""` is the repo root).
    pub path: String,
    /// The team that owns it.
    pub owner_team: String,
    /// Who can approve (principals such as `@team/web`); empty when no one can.
    pub approvers: Vec<String>,
}

pub type Result<T> = std::result::Result<T, OakError>;
