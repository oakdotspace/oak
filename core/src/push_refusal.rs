//! Why a server refuses a push or a merge, in words both ends know.
//!
//! The CLI doesn't print the body of a refused publication, since a server
//! or a proxy can put anything in one. These refusals are the exception: the
//! server sends one of the messages below as its `error`, and the CLI, having
//! recognised it, says the same thing in its own copy of the words.

/// A refusal of a push or of a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushRefusal {
    /// The caller may not write to the repository.
    NoWriteAccess,
    /// The caller may not write to the repository, and it doesn't take
    /// external contributions.
    ContributionsOff,
    /// A contributor pushed without naming a branch.
    BranchUnnamed,
    /// A contributor pushed to `main`, or commits of another branch.
    NotOwnBranch,
    /// A contributor's branch isn't parented on `main`.
    NotFromMain,
    /// A contributor pushed to a branch someone else opened.
    BranchTaken,
    /// A contributor has as many open branches as they may hold.
    BranchLimit,
    /// A commit changes a path the caller may not write.
    PathRestricted { path: String },
    /// A push from a partial checkout changes a path outside it
    /// ([`crate::view`] says so).
    OutsideView { path: String },
    /// The account hasn't verified its email address.
    EmailUnverified,
    /// The repository is archived.
    Archived,
    /// The path rules this was checked against changed before it landed.
    RulesChanged,
    /// The key was made for an agent working in `org`: it reads and pushes
    /// there, and the request takes the person's own credential.
    GrantedKey { org: String },
    /// The key belongs to one of `org`'s agents, and the request takes a
    /// person's credential.
    OrgAgentKey { org: String },
    /// The key lacks a scope the request takes. `held` lists what it has.
    MissingScope { scope: String, held: String },
    /// The key can only read.
    ReadOnlyKey,
    /// The branch being merged changes nothing on its target.
    NothingToMerge { branch: String, target: String },
    /// The branch being merged has no commits.
    NoCommitsToMerge { branch: String },
    /// The merge changes a path the caller may not write.
    MergePathRestricted { path: String },
    /// It has the content `file` (a hash), which `oak forget` removed.
    Forgotten { file: String },
    /// The push or merge changes a folder that one open branch at a time may
    /// change, and another has it. `branch` is `None` when the caller can't
    /// see that branch.
    FolderTaken {
        path: String,
        branch: Option<String>,
    },
}

const NO_WRITE_ACCESS: &str = "You don't have write access to this repository";
const CONTRIBUTIONS_OFF: &str = "You don't have write access to this repository, and it isn't \
     open to external contributions. An owner can give you access, or turn on External \
     contributions in its Settings.";
const BRANCH_UNNAMED: &str =
    "External contributions must name the branch they push. Upgrade oak and push again.";
const NOT_OWN_BRANCH: &str = "External contributors can only push to their own branches, not main.";
const NOT_FROM_MAIN: &str = "External contributions must branch from main.";
const BRANCH_TAKEN: &str = "This branch belongs to someone else. Push your work to a new branch \
     name (oak switch -c NAME).";
const BRANCH_LIMIT: &str = "You already have as many open branches in this repository as an \
     external contributor can hold. Close one (oak close NAME --remote) before opening another.";
const PATH_RESTRICTED: &str = "You can't change ";
const PATH_RESTRICTED_END: &str = ": a path rule restricts it.";
pub(crate) const OUTSIDE_VIEW_END: &str = " is outside this view";
pub const EMAIL_UNVERIFIED: &str = "Please verify your email address first: open the link we sent \
     you. Settings can send a new one.";
const ARCHIVED: &str = "This repository has been archived and is read-only";
const RULES_CHANGED: &str =
    "This repository's path rules changed while this was being checked, so \
     nothing was changed. Try again.";
const GRANTED_KEY: &str = "This API key carries a grant for '";
const GRANTED_KEY_END: &str = "': it reads and pushes to that organization's repositories, and \
     this endpoint takes your own credential";
const ORG_AGENT_KEY: &str = "This API key belongs to an agent of '";
const ORG_AGENT_KEY_END: &str = "': it reads and pushes to the repositories its groups can \
     reach, and this endpoint takes a person's credential";
const MISSING_SCOPE: &str = "This API key does not carry the '";
const MISSING_SCOPE_HELD: &str = "' scope (it has: ";
const MISSING_SCOPE_END: &str = ")";
const READ_ONLY_KEY: &str = "This API key is read-only and cannot perform mutating requests";
const MERGED_BRANCH: &str = "Branch '";
const NOTHING_TO_MERGE_TARGET: &str = "' has no changes relative to '";
const NOTHING_TO_MERGE_END: &str = "'; close it instead of merging.";
const NO_COMMITS_TO_MERGE_END: &str = "' has no commits to merge";
const MERGE_PATH_RESTRICTED: &str = "Merge rejected: it would modify '";
const MERGE_PATH_RESTRICTED_END: &str =
    "', which is under a restricted path you don't have access to.";
const FORGOTTEN: &str = "The content of file ";
const FORGOTTEN_END: &str = " was removed from this repository with `oak forget`, and can't be \
     added again. Remove the file, or start a new branch from main if an earlier commit has it.";
const FOLDER_TAKEN_START: &str = "Only one open branch at a time can change '";
const FOLDER_TAKEN_NAMED: &str = "', and for now that is '";
const FOLDER_TAKEN_NAMED_END: &str = "'. It is free again once that branch is merged or closed.";
const FOLDER_TAKEN_UNNAMED_END: &str =
    "', and another branch has it. It is free again once that branch is merged or closed.";

/// What stands between `start` and `end` in `text`.
fn between(text: &str, start: &str, end: &str) -> Option<String> {
    Some(text.strip_prefix(start)?.strip_suffix(end)?.to_string())
}

/// The two values in `{start}A{middle}B{end}`.
fn between_two(text: &str, start: &str, middle: &str, end: &str) -> Option<(String, String)> {
    let inner = between(text, start, end)?;
    let (first, second) = inner.split_once(middle)?;
    Some((first.to_string(), second.to_string()))
}

impl PushRefusal {
    /// The server's `error` text.
    pub fn message(&self) -> String {
        match self {
            Self::NoWriteAccess => NO_WRITE_ACCESS,
            Self::ContributionsOff => CONTRIBUTIONS_OFF,
            Self::BranchUnnamed => BRANCH_UNNAMED,
            Self::NotOwnBranch => NOT_OWN_BRANCH,
            Self::NotFromMain => NOT_FROM_MAIN,
            Self::BranchTaken => BRANCH_TAKEN,
            Self::BranchLimit => BRANCH_LIMIT,
            Self::PathRestricted { path } => {
                return format!("{PATH_RESTRICTED}{path}{PATH_RESTRICTED_END}")
            }
            Self::OutsideView { path } => return format!("{path}{OUTSIDE_VIEW_END}"),
            Self::GrantedKey { org } => return format!("{GRANTED_KEY}{org}{GRANTED_KEY_END}"),
            Self::OrgAgentKey { org } => return format!("{ORG_AGENT_KEY}{org}{ORG_AGENT_KEY_END}"),
            Self::MissingScope { scope, held } => {
                return format!(
                    "{MISSING_SCOPE}{scope}{MISSING_SCOPE_HELD}{held}{MISSING_SCOPE_END}"
                )
            }
            Self::NothingToMerge { branch, target } => {
                return format!(
                    "{MERGED_BRANCH}{branch}{NOTHING_TO_MERGE_TARGET}{target}{NOTHING_TO_MERGE_END}"
                )
            }
            Self::NoCommitsToMerge { branch } => {
                return format!("{MERGED_BRANCH}{branch}{NO_COMMITS_TO_MERGE_END}")
            }
            Self::MergePathRestricted { path } => {
                return format!("{MERGE_PATH_RESTRICTED}{path}{MERGE_PATH_RESTRICTED_END}")
            }
            Self::Forgotten { file } => return format!("{FORGOTTEN}{file}{FORGOTTEN_END}"),
            Self::FolderTaken { path, branch } => {
                return match branch {
                    Some(branch) => format!(
                        "{FOLDER_TAKEN_START}{path}{FOLDER_TAKEN_NAMED}{branch}{FOLDER_TAKEN_NAMED_END}"
                    ),
                    None => format!("{FOLDER_TAKEN_START}{path}{FOLDER_TAKEN_UNNAMED_END}"),
                }
            }
            Self::ReadOnlyKey => READ_ONLY_KEY,
            Self::EmailUnverified => EMAIL_UNVERIFIED,
            Self::Archived => ARCHIVED,
            Self::RulesChanged => RULES_CHANGED,
        }
        .to_string()
    }

    /// The refusal inside `error` that storage makes under its lock, when the
    /// repository or its rules changed since the request was checked.
    pub fn overtaken_in(error: &str) -> Option<Self> {
        [Self::Archived, Self::RulesChanged]
            .into_iter()
            .find(|refusal| error.ends_with(&refusal.message()))
    }

    /// The [`Self::Forgotten`] refusal inside `error`, which storage can wrap
    /// in words of its own.
    pub fn forgotten_in(error: &str) -> Option<Self> {
        let (before, _) = error.split_once(FORGOTTEN_END)?;
        let (_, file) = before.rsplit_once(FORGOTTEN)?;
        crate::Hash::from_hex(file).ok()?;
        Some(Self::Forgotten {
            file: file.to_string(),
        })
    }

    /// The refusal `error` is, if it is one of these.
    pub fn from_message(error: &str) -> Option<Self> {
        [
            Self::NoWriteAccess,
            Self::ContributionsOff,
            Self::BranchUnnamed,
            Self::NotOwnBranch,
            Self::NotFromMain,
            Self::BranchTaken,
            Self::BranchLimit,
            Self::EmailUnverified,
            Self::Archived,
            Self::RulesChanged,
            Self::ReadOnlyKey,
        ]
        .into_iter()
        .find(|refusal| refusal.message() == error)
        .or_else(|| {
            let path = between(error, PATH_RESTRICTED, PATH_RESTRICTED_END)?;
            Some(Self::PathRestricted { path })
        })
        .or_else(|| {
            let org = between(error, GRANTED_KEY, GRANTED_KEY_END)?;
            Some(Self::GrantedKey { org })
        })
        .or_else(|| {
            let org = between(error, ORG_AGENT_KEY, ORG_AGENT_KEY_END)?;
            Some(Self::OrgAgentKey { org })
        })
        .or_else(|| {
            let (scope, held) =
                between_two(error, MISSING_SCOPE, MISSING_SCOPE_HELD, MISSING_SCOPE_END)?;
            Some(Self::MissingScope { scope, held })
        })
        .or_else(|| {
            let (branch, target) = between_two(
                error,
                MERGED_BRANCH,
                NOTHING_TO_MERGE_TARGET,
                NOTHING_TO_MERGE_END,
            )?;
            Some(Self::NothingToMerge { branch, target })
        })
        .or_else(|| {
            let branch = between(error, MERGED_BRANCH, NO_COMMITS_TO_MERGE_END)?;
            Some(Self::NoCommitsToMerge { branch })
        })
        .or_else(|| {
            let path = between(error, MERGE_PATH_RESTRICTED, MERGE_PATH_RESTRICTED_END)?;
            Some(Self::MergePathRestricted { path })
        })
        .or_else(|| Self::forgotten_in(error).filter(|refusal| refusal.message() == error))
        .or_else(|| {
            let path = between(error, FOLDER_TAKEN_START, FOLDER_TAKEN_UNNAMED_END)?;
            Some(Self::FolderTaken { path, branch: None })
        })
        .or_else(|| {
            let (path, branch) = between_two(
                error,
                FOLDER_TAKEN_START,
                FOLDER_TAKEN_NAMED,
                FOLDER_TAKEN_NAMED_END,
            )?;
            Some(Self::FolderTaken {
                path,
                branch: Some(branch),
            })
        })
        .or_else(|| {
            let path = error.strip_suffix(OUTSIDE_VIEW_END)?.to_string();
            Some(Self::OutsideView { path })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_is_recognised_from_its_own_message() {
        for refusal in [
            PushRefusal::NoWriteAccess,
            PushRefusal::ContributionsOff,
            PushRefusal::BranchUnnamed,
            PushRefusal::NotOwnBranch,
            PushRefusal::NotFromMain,
            PushRefusal::BranchTaken,
            PushRefusal::BranchLimit,
            PushRefusal::PathRestricted {
                path: "secret/key.pem".to_string(),
            },
            PushRefusal::OutsideView {
                path: "secret".to_string(),
            },
            PushRefusal::EmailUnverified,
            PushRefusal::Archived,
            PushRefusal::RulesChanged,
            PushRefusal::GrantedKey {
                org: "acme".to_string(),
            },
            PushRefusal::OrgAgentKey {
                org: "acme".to_string(),
            },
            PushRefusal::MissingScope {
                scope: "merge".to_string(),
                held: "read, write".to_string(),
            },
            PushRefusal::ReadOnlyKey,
            PushRefusal::NothingToMerge {
                branch: "fix".to_string(),
                target: "main".to_string(),
            },
            PushRefusal::NoCommitsToMerge {
                branch: "fix".to_string(),
            },
            PushRefusal::MergePathRestricted {
                path: "secret/key.pem".to_string(),
            },
            PushRefusal::Forgotten {
                file: "ab".repeat(32),
            },
            PushRefusal::FolderTaken {
                path: "art".to_string(),
                branch: Some("new-logo".to_string()),
            },
            PushRefusal::FolderTaken {
                path: "art".to_string(),
                branch: None,
            },
        ] {
            assert_eq!(
                PushRefusal::from_message(&refusal.message()),
                Some(refusal.clone())
            );
        }
        assert_eq!(PushRefusal::from_message("something else"), None);
    }

    #[test]
    fn a_forgotten_file_is_found_in_a_wrapped_error() {
        let refusal = PushRefusal::Forgotten {
            file: "ab".repeat(32),
        };
        let wrapped = format!("Database error: {}", refusal.message());
        assert_eq!(PushRefusal::forgotten_in(&wrapped), Some(refusal));
        assert_eq!(PushRefusal::from_message(&wrapped), None);
        // Only a hash is taken for one.
        let other = PushRefusal::Forgotten {
            file: "some words".to_string(),
        };
        assert_eq!(PushRefusal::forgotten_in(&other.message()), None);
    }
}
