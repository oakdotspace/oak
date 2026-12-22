//! Command-aware construction for agent-facing recommended action metadata.
//!
//! Callers pass the concrete command and the facts they know about the work
//! context. This module owns the action contract so branch review and
//! branch triage do not reimplement mutability, network, freshness,
//! confidence, or risk-note rules.

use crate::output::{AgentRecommendedActionJson, AgentRecommendedActionKindJson as ActionKind};

#[derive(Debug, Clone, Copy, Default)]
pub struct AgentActionState {
    pub dirty: bool,
    pub needs_pull: bool,
    pub needs_push: bool,
    pub unpushed_commit_count: usize,
    pub progress_in_progress: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct RemoteFreshnessInput<'a> {
    pub remote_configured: bool,
    pub refresh_requested: bool,
    pub refresh_supported: bool,
    pub refresh_errors: &'a [String],
    pub remote_parent_fetched_at: Option<&'a str>,
    pub current_branch_push_checked: bool,
}

#[derive(Debug)]
pub struct AgentActionDetailInput<'a> {
    /// The action is about a branch listed from the remote, not a local one.
    pub remote_branch: bool,
    pub command: String,
    pub kind: Option<ActionKind>,
    pub state: AgentActionState,
    pub remote: RemoteFreshnessInput<'a>,
    pub blocking_reason: Option<String>,
    pub risk_hints: Vec<String>,
    pub confidence_hint: Option<&'a str>,
}

pub fn build(input: AgentActionDetailInput<'_>) -> AgentRecommendedActionJson {
    let remote_freshness = remote_freshness(input.remote);
    let kind = if input.state.progress_in_progress {
        ActionKind::ResolveConflict
    } else if noop_candidate(
        &input.command,
        &input.state,
        input.blocking_reason.as_deref(),
        &remote_freshness,
    ) {
        ActionKind::Noop
    } else {
        input
            .kind
            .unwrap_or_else(|| kind_for_command(&input.command))
    };
    let mutates = mutates(&input.command, kind);
    let needs_network = needs_network(&input.command, kind, input.remote_branch, input.remote);
    let confidence = confidence(
        input.confidence_hint,
        needs_network,
        input.remote,
        &remote_freshness,
    );
    let risk_notes = risk_notes(&input, kind);

    AgentRecommendedActionJson {
        kind,
        command: input.command,
        mutates,
        needs_network,
        confidence,
        remote_freshness,
        blocking_reason: input.blocking_reason,
        risk_notes,
    }
}

pub fn remote_freshness(input: RemoteFreshnessInput<'_>) -> String {
    if !input.remote_configured {
        "not_configured".to_string()
    } else if !input.refresh_supported {
        "unsupported".to_string()
    } else if input.refresh_requested && input.refresh_errors.is_empty() {
        "fresh".to_string()
    } else if input.refresh_requested {
        "degraded".to_string()
    } else if input.current_branch_push_checked {
        "fresh".to_string()
    } else if input.remote_parent_fetched_at.is_some() {
        "cached".to_string()
    } else {
        "unknown".to_string()
    }
}

fn kind_for_command(command: &str) -> ActionKind {
    let command = command.trim();
    match command {
        "oak commit" => ActionKind::Commit,
        "oak commit --push" => ActionKind::CommitPush,
        "oak push" => ActionKind::Push,
        _ if command.starts_with("oak push ") => ActionKind::Push,
        "oak pull" | "oak pull --continue" | "oak pull --abort" => ActionKind::Pull,
        "oak merge" | "oak merge --continue" | "oak merge --abort" => ActionKind::Merge,
        "oak status --json" | "oak status --porcelain" => ActionKind::Inspect,
        _ if command.starts_with("oak merge ") => ActionKind::Merge,
        _ if command.starts_with("oak switch ") => ActionKind::ResolveConflict,
        _ if command.starts_with("oak finish ") => ActionKind::Finish,
        _ if command.starts_with("oak start ") => ActionKind::Start,
        _ if command.starts_with("oak close ") => ActionKind::CloseBranch,
        _ if command.starts_with("oak branch review ") => ActionKind::ReviewBranch,
        _ => ActionKind::Inspect,
    }
}

fn mutates(command: &str, kind: ActionKind) -> bool {
    let command = command.trim();
    if matches!(kind, ActionKind::Noop) {
        return false;
    }
    // A dry run predicts; it never changes the branch or the working tree
    // (it may refresh the local copy of main, as `oak fetch` does).
    if command.starts_with("oak merge ") && has_flag(command, "--dry-run") {
        return false;
    }
    if command.starts_with("oak branch review ")
        || command.starts_with("oak branch diff ")
        || command.starts_with("oak branch triage ")
        || command.starts_with("oak status ")
    {
        return false;
    }
    !matches!(kind, ActionKind::Inspect | ActionKind::ReviewBranch)
}

fn needs_network(
    command: &str,
    kind: ActionKind,
    remote_branch: bool,
    remote: RemoteFreshnessInput<'_>,
) -> bool {
    let command = command.trim();
    if command.starts_with("oak branch review ") {
        return remote_branch || has_flag(command, "--remote");
    }
    if command.starts_with("oak close ") {
        return remote_branch || has_flag(command, "--remote") || remote.remote_configured;
    }
    if command.starts_with("oak switch ") {
        // Creating a branch verifies main's head against the remote; moving
        // between existing local branches does not.
        return (has_flag(command, "-c") || has_flag(command, "--create"))
            && remote.remote_configured;
    }
    if command.starts_with("oak login ") {
        return true;
    }
    if command.starts_with("oak merge ") && has_flag(command, "--offline") {
        return false;
    }
    // A read of the remote (`oak branch show NAME --remote`, `oak log --remote`).
    if has_flag(command, "--remote") {
        return true;
    }
    matches!(
        kind,
        ActionKind::CommitPush
            | ActionKind::Push
            | ActionKind::Finish
            | ActionKind::Start
            | ActionKind::Pull
            | ActionKind::Merge
    )
}

fn has_flag(command: &str, flag: &str) -> bool {
    command.split_whitespace().any(|part| part == flag)
}

fn confidence(
    hint: Option<&str>,
    needs_network: bool,
    remote: RemoteFreshnessInput<'_>,
    remote_freshness: &str,
) -> String {
    if !remote.refresh_errors.is_empty() {
        return "low".to_string();
    }
    if let Some(hint) = hint {
        if needs_network && !matches!(remote_freshness, "fresh") && hint == "high" {
            return "medium".to_string();
        }
        return hint.to_string();
    }
    "high".to_string()
}

fn noop_candidate(
    command: &str,
    state: &AgentActionState,
    blocking_reason: Option<&str>,
    remote_freshness: &str,
) -> bool {
    !state.dirty
        && !state.needs_pull
        && !state.needs_push
        && state.unpushed_commit_count == 0
        && blocking_reason.is_none()
        && remote_freshness == "fresh"
        && matches!(command, "oak status --json" | "oak status --porcelain")
}

fn risk_notes(input: &AgentActionDetailInput<'_>, kind: ActionKind) -> Vec<String> {
    let mut notes = Vec::new();
    if input.state.progress_in_progress {
        notes.push("operation_in_progress".to_string());
    }
    if !input.remote.remote_configured {
        notes.push("no_remote_configured".to_string());
    }
    if !input.remote.refresh_errors.is_empty() {
        notes.push("remote_refresh_degraded".to_string());
    }
    if kind == ActionKind::Commit {
        notes.push("commit_is_local_checkpoint_only".to_string());
    }
    if kind == ActionKind::CommitPush {
        notes.push("commit_push_contacts_remote".to_string());
    }
    if kind == ActionKind::Finish && input.state.dirty {
        notes.push("finish_will_commit_and_push".to_string());
    }
    if kind == ActionKind::Pull {
        notes.push("pull_updates_working_tree".to_string());
    }
    if input.state.needs_pull && kind != ActionKind::Pull {
        notes.push("pull_required_after_checkpoint".to_string());
    }
    if (input.state.needs_push || input.state.unpushed_commit_count > 0)
        && !matches!(
            kind,
            ActionKind::Push | ActionKind::Finish | ActionKind::CommitPush
        )
    {
        notes.push("unpushed_commits_remain".to_string());
    }
    notes.extend(input.risk_hints.iter().cloned());
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_remote() -> RemoteFreshnessInput<'static> {
        RemoteFreshnessInput {
            remote_configured: true,
            refresh_requested: true,
            refresh_supported: true,
            refresh_errors: &[],
            remote_parent_fetched_at: Some("2026-01-01T00:00:00Z"),
            current_branch_push_checked: true,
        }
    }

    fn no_remote() -> RemoteFreshnessInput<'static> {
        RemoteFreshnessInput {
            remote_configured: false,
            refresh_requested: false,
            refresh_supported: true,
            refresh_errors: &[],
            remote_parent_fetched_at: None,
            current_branch_push_checked: false,
        }
    }

    fn detail(command: &str, remote_branch: bool) -> AgentRecommendedActionJson {
        build(AgentActionDetailInput {
            remote_branch,
            command: command.to_string(),
            kind: None,
            state: AgentActionState::default(),
            remote: fresh_remote(),
            blocking_reason: None,
            risk_hints: Vec::new(),
            confidence_hint: None,
        })
    }

    #[test]
    fn named_merge_mutates_and_needs_network() {
        let action = detail("oak merge feature-branch", true);

        assert_eq!(action.kind, ActionKind::Merge);
        assert!(action.mutates);
        assert!(action.needs_network);
    }

    #[test]
    fn switch_mutates_without_network() {
        let action = detail("oak switch feature-branch", true);

        assert_eq!(action.kind, ActionKind::ResolveConflict);
        assert!(action.mutates);
        assert!(!action.needs_network);
    }

    #[test]
    fn remote_review_is_read_only_but_networked() {
        let action = detail("oak branch review feature --merge-preview --json", true);

        assert_eq!(action.kind, ActionKind::ReviewBranch);
        assert!(!action.mutates);
        assert!(action.needs_network);
    }

    #[test]
    fn local_and_remote_close_network_use_depends_on_the_branch() {
        let local = build(AgentActionDetailInput {
            remote_branch: false,
            command: "oak close local-branch --reason stale --json".to_string(),
            kind: Some(ActionKind::CloseBranch),
            state: AgentActionState::default(),
            remote: no_remote(),
            blocking_reason: None,
            risk_hints: Vec::new(),
            confidence_hint: None,
        });
        let remote = build(AgentActionDetailInput {
            remote_branch: true,
            command: "oak close remote-branch --remote --reason stale --json".to_string(),
            kind: Some(ActionKind::CloseBranch),
            state: AgentActionState::default(),
            remote: fresh_remote(),
            blocking_reason: None,
            risk_hints: Vec::new(),
            confidence_hint: None,
        });

        assert!(local.mutates);
        assert!(!local.needs_network);
        assert!(remote.mutates);
        assert!(remote.needs_network);
    }

    #[test]
    fn merge_mutates_over_the_network_and_keeps_the_hinted_confidence() {
        let action = build(AgentActionDetailInput {
            remote_branch: true,
            command: "oak merge feature-branch".to_string(),
            kind: Some(ActionKind::Merge),
            state: AgentActionState::default(),
            remote: fresh_remote(),
            blocking_reason: None,
            risk_hints: Vec::new(),
            confidence_hint: Some("medium"),
        });

        assert_eq!(action.kind, ActionKind::Merge);
        assert!(action.mutates);
        assert!(action.needs_network);
        assert_eq!(action.confidence, "medium");
    }
}
