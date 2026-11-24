//! Why a server refuses a push, in words both ends know.
//!
//! The CLI doesn't print the body of a refused publication, since a server
//! or a proxy can put anything in one. These refusals are the exception: the
//! server sends one of the messages below as its `error`, and the CLI, having
//! recognised it, says the same thing in its own copy of the words.

/// A refusal of a push (or of a merge, for [`PushRefusal::NoWriteAccess`]).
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
            Self::EmailUnverified => EMAIL_UNVERIFIED,
            Self::Archived => ARCHIVED,
        }
        .to_string()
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
        ]
        .into_iter()
        .find(|refusal| refusal.message() == error)
        .or_else(|| {
            let path = error
                .strip_prefix(PATH_RESTRICTED)?
                .strip_suffix(PATH_RESTRICTED_END)?
                .to_string();
            Some(Self::PathRestricted { path })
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
        ] {
            assert_eq!(
                PushRefusal::from_message(&refusal.message()),
                Some(refusal.clone())
            );
        }
        assert_eq!(PushRefusal::from_message("something else"), None);
    }
}
