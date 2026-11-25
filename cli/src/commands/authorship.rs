//! Who made a commit. The server knows: it is the account that pushed it. The
//! `author` in a commit is part of its hash, so it stays, but this CLI leaves
//! it empty in the commits it makes, and only shows the ones on `main`, which
//! the server writes (the account that pushed the merged branch) or an import
//! carried over from git.

use std::collections::HashMap;

use oak_core::{Commit, DEFAULT_BRANCH};

/// The address the server writes beside an account's name.
const NOREPLY_DOMAIN: &str = "users.noreply.oak.space";

/// The git author of the commit being made, which only the git bridge sets:
/// it keeps who made a git commit it brings into Oak.
const BRIDGE_AUTHOR_VAR: &str = "OAK_BRIDGE_GIT_AUTHOR";

/// What goes into a new commit's author field: nothing, except a git author
/// the bridge carries over.
pub fn new_commit_author() -> String {
    std::env::var(BRIDGE_AUTHOR_VAR).unwrap_or_default()
}

/// The environment that makes a child `oak` keep a git commit's author.
pub fn bridge_env(author: &str) -> (&'static str, &str) {
    (BRIDGE_AUTHOR_VAR, author)
}

/// What the local history can say of a commit's author; often nothing.
pub fn local(commit: &Commit) -> &str {
    if commit.branch_name == DEFAULT_BRANCH {
        name(&commit.author)
    } else {
        ""
    }
}

/// The account in an author the server wrote, or the author as it is.
pub fn name(author: &str) -> &str {
    match author.split_once(" <") {
        Some((name, rest)) if rest == format!("{name}@{NOREPLY_DOMAIN}>") => name,
        _ => author,
    }
}

/// A git author for an account.
pub fn git_author(account: &str) -> String {
    format!("{account} <{account}@{NOREPLY_DOMAIN}>")
}

/// The accounts the server recorded for commits, by hash: who pushed each and
/// who had the server make it. Commits without one aren't in the answer, nor
/// is anything from a server that doesn't say, or can't be reached.
pub async fn fetch(
    client: &reqwest::Client,
    repo_url: &str,
    token: Option<&str>,
    hashes: &[String],
) -> HashMap<String, (String, Option<String>)> {
    #[derive(serde::Deserialize)]
    struct Info {
        commits: Vec<Row>,
    }
    #[derive(serde::Deserialize)]
    struct Row {
        hash: String,
        #[serde(default)]
        account: Option<String>,
        #[serde(default)]
        merged_by: Option<String>,
    }
    let mut found = HashMap::new();
    for page in hashes.chunks(200) {
        let mut request = client
            .post(format!("{repo_url}/commits/info"))
            .timeout(std::time::Duration::from_secs(30))
            .json(&serde_json::json!({ "hashes": page, "metadata_only": true }));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let Ok(response) = request.send().await else {
            break;
        };
        let Ok(info) = response.json::<Info>().await else {
            break;
        };
        found.extend(
            info.commits
                .into_iter()
                .filter_map(|row| Some((row.hash, (row.account?, row.merged_by)))),
        );
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_authors_the_server_wrote_lose_their_address() {
        assert_eq!(name("ana <ana@users.noreply.oak.space>"), "ana");
        assert_eq!(name(&git_author("ana")), "ana");
        assert_eq!(name("Ada <ada@example.com>"), "Ada <ada@example.com>");
        assert_eq!(
            name("bo <ana@users.noreply.oak.space>"),
            "bo <ana@users.noreply.oak.space>"
        );
        assert_eq!(name("zach"), "zach");
    }
}
