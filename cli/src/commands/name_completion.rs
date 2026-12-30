//! Tab completion of org and repo names: `oak clone <Tab>` lists orgs,
//! `oak clone zach/<Tab>` lists zach's repos.
//!
//! The names come from `GET /api/repos`, the repos you can see, so the orgs
//! offered are the owners in that list. The answer is kept in
//! `<config dir>/completion-cache.json` for [`FRESH_FOR`] so Tab stays fast,
//! and a fetch gets [`FETCH_TIMEOUT`]. Offline, or on any error, completion
//! uses whatever is cached (possibly nothing) and prints nothing. After a
//! failed fetch it waits [`RETRY_AFTER_FAILURE`] before asking again, so each
//! Tab doesn't sit out the timeout.
//!
//! The remote is `OAK_REMOTE`, else this checkout's, else oak.space. A
//! `--server` typed on the same line isn't seen: completers only get the word
//! being completed.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const CACHE_FILE: &str = "completion-cache.json";
/// How long a fetched list is used without asking again.
const FRESH_FOR: Duration = Duration::from_secs(300);
/// How long to wait after a failed fetch before trying again.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60);
/// The whole fetch, connect included. Tab must not hang.
const FETCH_TIMEOUT: Duration = Duration::from_millis(1500);

/// A repo name as completion offers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoName {
    pub owner: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// One completion: the value the shell inserts and an optional description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub value: String,
    pub help: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    entries: Vec<Entry>,
}

/// The list for one remote, as one account sees it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    remote: String,
    /// A short hash of the credential the list was fetched with (empty when
    /// signed out), so another login never sees this one's repos.
    account: String,
    /// Unix seconds of the last successful fetch.
    fetched_at: u64,
    /// Unix seconds of the last failed fetch, if after `fetched_at`.
    #[serde(default)]
    failed_at: u64,
    repos: Vec<RepoName>,
}

/// What to do with the cached entry, if any, at `now`.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    UseCache,
    Fetch,
}

fn plan(entry: Option<&Entry>, now: u64) -> Plan {
    let Some(entry) = entry else {
        return Plan::Fetch;
    };
    let age = now.saturating_sub(entry.fetched_at);
    let since_failure = now.saturating_sub(entry.failed_at);
    if age < FRESH_FOR.as_secs() || since_failure < RETRY_AFTER_FAILURE.as_secs() {
        Plan::UseCache
    } else {
        Plan::Fetch
    }
}

/// Values for an `ORG/REPO` argument. Without a `/` the orgs are offered as
/// `org/`, which shells complete without a trailing space; with one, that
/// org's repos.
pub fn repo_candidates(current: &str, repos: &[RepoName]) -> Vec<Candidate> {
    match current.split_once('/') {
        None => org_names(current, repos)
            .into_iter()
            .map(|org| Candidate {
                value: format!("{org}/"),
                help: None,
            })
            .collect(),
        Some((org, partial)) => {
            let mut out: Vec<Candidate> = repos
                .iter()
                .filter(|repo| plain(&repo.owner) && plain(&repo.name))
                .filter(|repo| repo.owner.eq_ignore_ascii_case(org))
                .filter(|repo| starts_with_ignore_case(&repo.name, partial))
                .map(|repo| Candidate {
                    // Keep the org as typed so the shell's prefix match holds.
                    value: format!("{org}/{}", repo.name),
                    help: (!repo.description.is_empty())
                        .then(|| crate::visible::visible(&repo.description).into_owned()),
                })
                .collect();
            out.sort_by(|a, b| a.value.cmp(&b.value));
            out
        }
    }
}

/// Values for an `ORG` argument.
pub fn org_candidates(current: &str, repos: &[RepoName]) -> Vec<Candidate> {
    org_names(current, repos)
        .into_iter()
        .map(|org| Candidate {
            value: org,
            help: None,
        })
        .collect()
}

/// Whether a name can go on a command line as it is. The names are the
/// server's, and bash inserts them unquoted: `x/$(command)` would run with the
/// next Enter.
fn plain(name: &str) -> bool {
    name.starts_with(char::is_alphanumeric)
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "._-".contains(c))
}

fn org_names(current: &str, repos: &[RepoName]) -> Vec<String> {
    let mut orgs: Vec<String> = repos
        .iter()
        .filter(|repo| plain(&repo.owner))
        .filter(|repo| starts_with_ignore_case(&repo.owner, current))
        .map(|repo| repo.owner.clone())
        .collect();
    orgs.sort();
    orgs.dedup();
    orgs
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.is_char_boundary(prefix.len())
        && text[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// The repos visible from `cwd`'s remote: cached, fetched, or empty. Never
/// fails and never prints.
pub fn visible_repos(cwd: &Path) -> Vec<RepoName> {
    let remote = super::push::env_remote_override()
        .ok()
        .flatten()
        .unwrap_or_else(|| super::repo_visibility::resolve_remote(cwd, None));
    let token = super::credentials::effective_token_for_worktree(&remote, cwd);
    let account = token.as_deref().map(account_key).unwrap_or_default();
    let Some(path) = crate::config_dir::dir().map(|dir| dir.join(CACHE_FILE)) else {
        return Vec::new();
    };
    let mut cache = read_cache(&path);
    let now = unix_now();
    let index = cache
        .entries
        .iter()
        .position(|e| e.remote == remote && e.account == account);
    if plan(index.map(|i| &cache.entries[i]), now) == Plan::UseCache {
        return index
            .map(|i| cache.entries[i].repos.clone())
            .unwrap_or_default();
    }

    let fetched = fetch(&remote, token.as_deref());
    let entry = match (fetched, index) {
        (Some(repos), _) => Entry {
            remote,
            account,
            fetched_at: now,
            failed_at: 0,
            repos,
        },
        (None, Some(i)) => Entry {
            failed_at: now,
            ..cache.entries[i].clone()
        },
        (None, None) => Entry {
            remote,
            account,
            fetched_at: 0,
            failed_at: now,
            repos: Vec::new(),
        },
    };
    let repos = entry.repos.clone();
    if let Some(i) = index {
        cache.entries.remove(i);
    }
    cache.entries.push(entry);
    write_cache(&path, &cache);
    repos
}

fn fetch(remote: &str, token: Option<&str>) -> Option<Vec<RepoName>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let rows = runtime
        .block_on(async {
            tokio::time::timeout(
                FETCH_TIMEOUT,
                super::repo::fetch_visible_repos(remote, token, FETCH_TIMEOUT),
            )
            .await
        })
        .ok()?
        .ok()?;
    // Servers leave the owner out of your own repos' rows: that's your
    // personal org, named after you.
    let me = super::credentials::get_username_for_server(remote).unwrap_or_default();
    Some(
        rows.into_iter()
            .filter_map(|row| {
                let owner = row.owner.unwrap_or_else(|| me.clone());
                (!owner.is_empty()).then(|| RepoName {
                    owner,
                    name: row.name,
                    description: row
                        .description
                        .map(|d| d.lines().next().unwrap_or_default().trim().to_string())
                        .unwrap_or_default(),
                })
            })
            .collect(),
    )
}

/// A short, one-way name for a credential.
fn account_key(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex()[..16].to_string()
}

fn read_cache(path: &Path) -> Cache {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_cache(path: &Path, cache: &Cache) {
    if let Some(parent) = path.parent() {
        if crate::config_dir::ensure_dir(parent).is_err() {
            return;
        }
    }
    if let Ok(bytes) = serde_json::to_vec(cache) {
        // Private: the list can name private repos.
        let _ = crate::atomic_file::write_atomic_private(path, bytes);
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(owner: &str, name: &str, description: &str) -> RepoName {
        RepoName {
            owner: owner.to_string(),
            name: name.to_string(),
            description: description.to_string(),
        }
    }

    fn values(candidates: Vec<Candidate>) -> Vec<String> {
        candidates.into_iter().map(|c| c.value).collect()
    }

    fn sample() -> Vec<RepoName> {
        vec![
            repo("zach", "site", "My site"),
            repo("oak", "oak", ""),
            repo("zach", "notes", ""),
            repo("zoo", "keeper", ""),
            repo("oak", "docs", ""),
        ]
    }

    #[test]
    fn no_slash_offers_orgs_with_a_slash() {
        assert_eq!(
            values(repo_candidates("", &sample())),
            ["oak/", "zach/", "zoo/"]
        );
        assert_eq!(values(repo_candidates("z", &sample())), ["zach/", "zoo/"]);
        assert_eq!(values(repo_candidates("Za", &sample())), ["zach/"]);
        assert!(repo_candidates("nope", &sample()).is_empty());
    }

    #[test]
    fn after_the_slash_offers_that_orgs_repos() {
        let got = repo_candidates("zach/", &sample());
        assert_eq!(
            got,
            [
                Candidate {
                    value: "zach/notes".to_string(),
                    help: None
                },
                Candidate {
                    value: "zach/site".to_string(),
                    help: Some("My site".to_string())
                },
            ]
        );
        assert_eq!(values(repo_candidates("zach/s", &sample())), ["zach/site"]);
        assert_eq!(values(repo_candidates("ZACH/s", &sample())), ["ZACH/site"]);
        assert!(repo_candidates("zach/x", &sample()).is_empty());
        assert!(repo_candidates("zac/", &sample()).is_empty());
    }

    #[test]
    fn names_a_shell_would_act_on_are_not_offered() {
        let repos = [
            repo("zach", "$(touch${IFS}ran)", ""),
            repo("zach", "a;b", ""),
            repo("zach", "--server=x", ""),
            repo("`id`", "site", ""),
            repo("zach", "site", "\u{1b}[2Jmine"),
        ];
        let got = repo_candidates("zach/", &repos);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].value, "zach/site");
        assert_eq!(got[0].help.as_deref(), Some("^[[2Jmine"));
        assert_eq!(values(org_candidates("", &repos)), ["zach"]);
        assert_eq!(values(repo_candidates("", &repos)), ["zach/"]);
    }

    #[test]
    fn org_arguments_get_bare_org_names() {
        assert_eq!(
            values(org_candidates("", &sample())),
            ["oak", "zach", "zoo"]
        );
        assert_eq!(values(org_candidates("o", &sample())), ["oak"]);
    }

    #[test]
    fn prefix_match_is_safe_on_multibyte_names() {
        let repos = [repo("é", "r", "")];
        assert_eq!(values(org_candidates("é", &repos)), ["é"]);
        assert!(org_candidates("\u{301}", &repos).is_empty());
    }

    fn entry(fetched_at: u64, failed_at: u64) -> Entry {
        Entry {
            remote: "https://oak.space".to_string(),
            account: String::new(),
            fetched_at,
            failed_at,
            repos: Vec::new(),
        }
    }

    #[test]
    fn fresh_lists_are_used_and_stale_ones_refetched() {
        assert_eq!(plan(None, 1_000), Plan::Fetch);
        assert_eq!(plan(Some(&entry(1_000, 0)), 1_100), Plan::UseCache);
        assert_eq!(plan(Some(&entry(1_000, 0)), 1_000 + 300), Plan::Fetch);
    }

    #[test]
    fn a_recent_failure_holds_off_the_next_fetch() {
        assert_eq!(plan(Some(&entry(0, 5_000)), 5_030), Plan::UseCache);
        assert_eq!(plan(Some(&entry(0, 5_000)), 5_060), Plan::Fetch);
    }

    #[test]
    fn cache_round_trips_and_ignores_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oak").join(CACHE_FILE);
        assert!(read_cache(&path).entries.is_empty());
        let mut e = entry(42, 0);
        e.repos = sample();
        write_cache(&path, &Cache { entries: vec![e] });
        let back = read_cache(&path);
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.entries[0].repos, sample());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "cache must be owner-only");
        }
        std::fs::write(&path, b"not json").unwrap();
        assert!(read_cache(&path).entries.is_empty());
    }

    #[test]
    fn account_key_is_short_and_not_the_token() {
        let key = account_key("oak_secret_token");
        assert_eq!(key.len(), 16);
        assert!(!key.contains("secret"));
        assert_ne!(key, account_key("another"));
    }
}
