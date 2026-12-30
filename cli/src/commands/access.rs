//! `oak access` and `oak owners`: a repo's ownership boundaries.
//!
//! Boundaries live on the server (`/api/:owner/:name/boundaries`): a path (a
//! directory, or a single file), the group that owns it, and
//! who may read and write it. Nothing about them is in the repo, so these
//! commands always ask the server, with the caller's own credentials: a
//! boundary over a path the caller can't read isn't listed.
//!
//! `oak owners --branch` is the impact block: the boundaries the current
//! branch touches, with their owner group. The same
//! block rides on `oak finish --json` and `oak merge --json`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use oak_core::{Hash, OakError, Repository, Result, SqliteRepository};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::bounded_body;
use crate::output;

/// 2: `path_rules` / `path_rule` and `owner_group` (were `boundaries` /
/// `boundary` and `owner_team`).
pub const SCHEMA_VERSION: u32 = 2;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Most boundaries read from one response.
const MAX_BOUNDARIES: usize = 10_000;

/// One ownership boundary, as the server describes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Boundary {
    pub id: i64,
    /// The directory or file it covers (`""` is the whole repo).
    pub path: String,
    /// The owning group; empty when signed out, as the server then names no
    /// group or person. Older servers send `owner_team`.
    #[serde(rename = "owner_group", alias = "owner_team")]
    pub owner_team: String,
    /// `None`: everyone who can read the repo (and the boundary above).
    #[serde(default)]
    pub readers: Option<Vec<String>>,
    /// `None`: everyone who can read the path.
    #[serde(default)]
    pub writers: Option<Vec<String>>,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub can_edit: bool,
    /// Only one open branch at a time may change what it covers.
    #[serde(default)]
    pub one_branch: bool,
    /// Spans of the path's history read by their own readers, not the
    /// rule's: `{from, to, readers}`, each end `{commit?, at}`. Empty when
    /// every commit is read by `readers`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HistorySpan>,
}

/// One span of a path rule's history, as the server describes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistorySpan {
    #[serde(default)]
    pub from: Option<SpanBound>,
    #[serde(default)]
    pub to: Option<SpanBound>,
    /// `None`: everyone who can read the repo.
    #[serde(default)]
    pub readers: Option<Vec<String>>,
}

/// One end of a [`HistorySpan`]: a commit on `main` (with when it landed)
/// or a time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpanBound {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub at: String,
}

impl HistorySpan {
    fn label(&self, rule: &Boundary) -> String {
        let end = |b: &Option<SpanBound>| match b {
            None => String::new(),
            Some(SpanBound {
                commit: Some(c), ..
            }) => c.chars().take(12).collect(),
            Some(b) => b.at.clone(),
        };
        format!(
            "{}..{} read: {}",
            end(&self.from),
            end(&self.to),
            rule.access_label(&self.readers, "everyone who can read the repo")
        )
    }
}

/// The `history` of a `PATCH`, from `oak access set --history` or
/// `--history-span`. `None` leaves the spans as they are.
pub fn history_change(mode: Option<&str>, spans: &[String]) -> Option<Value> {
    match mode {
        Some("from-now") => return Some(Value::from("from_now")),
        Some(_) => return Some(Value::Array(Vec::new())),
        None => {}
    }
    if spans.is_empty() {
        return None;
    }
    Some(Value::Array(
        spans.iter().map(|span| history_span_json(span)).collect(),
    ))
}

/// `FROM..TO [WHO,...]` as the API's `{from, to, readers}`.
fn history_span_json(span: &str) -> Value {
    let span = span.trim();
    let (range, who) = span.split_once(char::is_whitespace).unwrap_or((span, ""));
    let (from, to) = range.split_once("..").unwrap_or((range, ""));
    let mut out = serde_json::Map::new();
    for (key, end) in [("from", from.trim()), ("to", to.trim())] {
        if !end.is_empty() {
            out.insert(key.into(), end.into());
        }
    }
    let who = who.trim();
    if who.eq_ignore_ascii_case("everyone") {
        out.insert("readers".into(), Value::Null);
    } else if !who.is_empty() {
        out.insert(
            "readers".into(),
            serde_json::json!(principals(&[who.replace(char::is_whitespace, ",")])),
        );
    }
    Value::Object(out)
}

/// The repo (and server) a command talks to.
#[derive(Clone)]
pub struct RepoTarget {
    pub remote: String,
    pub owner: String,
    pub repo: String,
    token: Option<String>,
}

impl RepoTarget {
    /// Is there no credential to send? The server then names no groups.
    pub(crate) fn signed_out(&self) -> bool {
        self.token.is_none()
    }

    /// `--repo OWNER/NAME` (with `--remote`), or the checkout at `cwd`.
    pub fn resolve(cwd: &Path, repo: Option<&str>, remote: Option<&str>) -> Result<Self> {
        if let Some(slug) = repo {
            let (owner, name) = slug
                .split_once('/')
                .filter(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/'))
                .ok_or_else(|| {
                    OakError::InvalidArgument(format!("--repo must be OWNER/NAME, got {slug:?}"))
                })?;
            let remote = match remote {
                Some(r) => super::push::parse_remote_url("--server", r)?,
                None => super::push::env_remote_override()?
                    .unwrap_or_else(|| super::push::DEFAULT_REMOTE.to_string()),
            };
            let remote = remote.trim_end_matches('/').to_string();
            return Ok(Self {
                token: super::credentials::effective_token(&remote),
                remote,
                owner: owner.to_string(),
                repo: name.to_string(),
            });
        }
        if remote.is_some() {
            return Err(OakError::InvalidArgument(
                "--server applies with --repo; in a checkout the checkout's remote is used"
                    .to_string(),
            ));
        }
        let workspace = super::branch::RemoteWorkspace::open(cwd)?;
        let remote = workspace.remote;
        Ok(Self {
            remote: remote.remote_url.trim_end_matches('/').to_string(),
            owner: remote.owner,
            repo: remote.repo_name,
            token: remote.token,
        })
    }

    /// The checkout's repo, without failing: `None` when it has no remote.
    pub fn of_checkout(repo: &dyn Repository) -> Option<Self> {
        use oak_core::MetadataKey;
        let remote = repo
            .get_metadata(MetadataKey::RemoteUrl)
            .ok()
            .flatten()?
            .trim_end_matches('/')
            .to_string();
        Some(Self {
            token: super::credentials::effective_token(&remote),
            owner: repo.get_metadata(MetadataKey::RepoOwner).ok().flatten()?,
            repo: repo.get_metadata(MetadataKey::RepoName).ok().flatten()?,
            remote,
        })
    }

    /// `ORG/REPO` on `remote`; `None` when `spec` isn't one.
    pub fn for_spec(remote: &str, spec: &str) -> Option<Self> {
        let (owner, repo) = spec
            .trim()
            .split_once('/')
            .filter(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/'))?;
        let remote = remote.trim_end_matches('/').to_string();
        Some(Self {
            token: super::credentials::effective_token(&remote),
            remote,
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    }

    /// The repo of an `owner/name` endpoint path, with an explicit token.
    pub fn for_endpoint(remote: &str, endpoint: &str, token: Option<&str>) -> Option<Self> {
        let (owner, rest) = endpoint.split_once('/')?;
        let repo = rest.split('/').next().filter(|name| !name.is_empty())?;
        Some(Self {
            remote: remote.trim_end_matches('/').to_string(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            token: token
                .map(str::to_string)
                .or_else(|| super::credentials::effective_token(remote)),
        })
    }

    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    pub(crate) fn url(&self, tail: &str) -> String {
        format!(
            "{}/api/{}/{}/{tail}",
            self.remote,
            oak_core::urlencoding::encode(&self.owner),
            oak_core::urlencoding::encode(&self.repo),
        )
    }

    fn get(&self, url: String, timeout: Duration) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, url, timeout)
    }

    /// A request to `url` carrying the caller's credentials.
    pub(crate) fn request(
        &self,
        method: reqwest::Method,
        url: String,
        timeout: Duration,
    ) -> reqwest::RequestBuilder {
        let req = crate::http::api_client()
            .request(method, url)
            .timeout(timeout);
        match &self.token {
            Some(token) => req.header("authorization", format!("Bearer {token}")),
            None => req,
        }
    }
}

fn server_error(target: &RepoTarget, status: reqwest::StatusCode, body: &[u8]) -> OakError {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return OakError::AuthRequired {
            remote: target.remote.clone(),
            status: status.as_u16(),
        };
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return OakError::Server(format!(
            "{} has no path rules you can see: path rules aren't on for it, or it isn't visible \
             to you (HTTP 404)",
            target.slug()
        ));
    }
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| format!("HTTP {status}"));
    OakError::Server(message)
}

/// Every boundary the caller can see. `Ok(None)` when the server has none to
/// offer (path rules off for the repo, or an older server).
pub async fn fetch_boundaries(
    target: &RepoTarget,
    timeout: Duration,
) -> Result<Option<Vec<Boundary>>> {
    let response = target
        .get(target.url("boundaries"), timeout)
        .send()
        .await
        .map_err(|e| OakError::Http(format!("reading path rules: {e}")))?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(server_error(target, status, &body));
    }
    #[derive(Deserialize)]
    struct List {
        boundaries: Vec<Boundary>,
    }
    // The server sends the owner under both of its names; serde takes an alias
    // beside the name it stands for as one field given twice.
    let mut value: Value = serde_json::from_slice(&body)
        .map_err(|_| OakError::Server("invalid path rules response".to_string()))?;
    for rule in value["boundaries"].as_array_mut().into_iter().flatten() {
        if let Some(rule) = rule.as_object_mut() {
            if rule.contains_key("owner_group") {
                rule.remove("owner_team");
            }
        }
    }
    let mut list: List = serde_json::from_value(value)
        .map_err(|_| OakError::Server("invalid path rules response".to_string()))?;
    list.boundaries.truncate(MAX_BOUNDARIES);
    Ok(Some(list.boundaries))
}

/// What a clone needs to know of a repo's path rules.
pub struct CloneRules {
    /// How many directories the caller can't read.
    pub hidden: u64,
    /// Some path the caller can read is encrypted.
    pub encrypted: bool,
}

/// `None` when the repo has no path rules to offer. Partial checkouts (views)
/// come with path rules, so it doesn't serve those either.
pub async fn clone_rules(target: &RepoTarget) -> Result<Option<CloneRules>> {
    let response = target
        .get(target.url("boundaries"), REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| OakError::Http(format!("reading path rules: {e}")))?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(server_error(target, status, &body));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| OakError::Server("invalid path rules response".to_string()))?;
    Ok(Some(CloneRules {
        hidden: value["hidden_directories"].as_u64().unwrap_or(0),
        encrypted: value["boundaries"]
            .as_array()
            .is_some_and(|rules| rules.iter().any(|rule| rule["encrypted"] == true)),
    }))
}

fn covers(prefix: &str, path: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || (path.len() > prefix.len()
            && path.as_bytes()[prefix.len()] == b'/'
            && path.starts_with(prefix))
}

/// The deepest boundary covering `path`.
pub fn owner_of<'a>(boundaries: &'a [Boundary], path: &str) -> Option<&'a Boundary> {
    boundaries
        .iter()
        .filter(|b| covers(&b.path, path))
        .max_by_key(|b| b.path.len())
}

fn normalize(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_string()
}

/// A path as people read it: `/` for the whole repo, otherwise as is (a
/// boundary may be a file, so no trailing `/` is added).
fn display_path(path: &str) -> String {
    if path.is_empty() {
        "/".to_string()
    } else {
        path.to_string()
    }
}

/// `@group/web`, or a word when the server didn't name it.
fn owner_label(owner: &str) -> String {
    if owner.is_empty() {
        "a group (sign in to see it)".to_string()
    } else {
        format!("@group/{owner}")
    }
}

impl Boundary {
    /// [`access_label`], without reading a list the server took names out of
    /// as one that never had any.
    fn access_label(&self, list: &Option<Vec<String>>, default: &str) -> String {
        if self.owner_team.is_empty() && list.as_ref().is_some_and(Vec::is_empty) {
            return "some people (sign in to see them)".to_string();
        }
        access_label(list, default)
    }
}

fn access_label(list: &Option<Vec<String>>, default: &str) -> String {
    match list {
        None => default.to_string(),
        Some(list) if list.is_empty() => "the owner group, org owners and admins".to_string(),
        Some(list) => list.join(", "),
    }
}

#[derive(Serialize)]
struct AccessJson<'a> {
    schema_version: u32,
    repo: String,
    #[serde(rename = "path_rules")]
    boundaries: &'a [Boundary],
    recommended_next_commands: Vec<String>,
}

/// `oak access`.
pub async fn access(target: RepoTarget, json: bool) -> Result<()> {
    let boundaries = fetch_boundaries(&target, REQUEST_TIMEOUT)
        .await?
        .ok_or_else(|| server_error(&target, reqwest::StatusCode::NOT_FOUND, &[]))?;
    if json {
        return output::print_json(&AccessJson {
            schema_version: SCHEMA_VERSION,
            repo: target.slug(),
            boundaries: &boundaries,
            recommended_next_commands: vec!["oak owners PATH --json".to_string()],
        });
    }
    if boundaries.is_empty() {
        output::print_line(&format!(
            "{} has no path rules: repo access applies everywhere.",
            target.slug()
        ));
        return Ok(());
    }
    let mut sorted = boundaries.clone();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    for b in &sorted {
        output::print_line(&format!(
            "{:<32} {}{}",
            display_path(&b.path),
            owner_label(&b.owner_team),
            if b.encrypted { "  encrypted" } else { "" }
        ));
        output::print_line(&format!(
            "{:<32} read: {}  write: {}",
            "",
            if b.encrypted
                && !b.owner_team.is_empty()
                && b.readers.as_ref().is_some_and(Vec::is_empty)
            {
                "its owner group".to_string()
            } else {
                b.access_label(&b.readers, "everyone who can read the repo")
            },
            b.access_label(&b.writers, "everyone who can read it"),
        ));
        if b.one_branch {
            output::print_line(&format!("{:<32} one branch at a time", ""));
        }
        for span in &b.history {
            output::print_line(&format!("{:<32} history {}", "", span.label(b)));
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct OwnersJson {
    schema_version: u32,
    repo: String,
    path: String,
    /// The deepest path rule covering the path; `null` when none does.
    #[serde(rename = "path_rule")]
    boundary: Option<Boundary>,
}

/// `oak owners PATH`.
pub async fn owners(target: RepoTarget, path: &str, json: bool) -> Result<()> {
    let path = normalize(path);
    let boundaries = fetch_boundaries(&target, REQUEST_TIMEOUT)
        .await?
        .ok_or_else(|| server_error(&target, reqwest::StatusCode::NOT_FOUND, &[]))?;
    let boundary = owner_of(&boundaries, &path).cloned();
    if json {
        return output::print_json(&OwnersJson {
            schema_version: SCHEMA_VERSION,
            repo: target.slug(),
            path,
            boundary,
        });
    }
    match boundary {
        Some(b) => output::print_line(&format!(
            "{} is covered by the path rule on {}, owned by {}{}",
            display_path(&path),
            display_path(&b.path),
            owner_label(&b.owner_team),
            if b.encrypted { ". It is encrypted" } else { "" }
        )),
        None => output::print_line(&format!(
            "No path rule covers {}: repo access applies.",
            display_path(&path)
        )),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Changing path rules: `oak access add|set|rm`
// ---------------------------------------------------------------------------

/// Who may read or write a path rule's folder, as `oak access add|set` was
/// told. `None` leaves the side as it is (`set`) or at its default (`add`).
#[derive(Debug, Clone, Default)]
pub struct RuleAccess {
    /// `Some(None)`: back to the default. `Some(Some(list))`: exactly these.
    pub readers: Option<Option<Vec<String>>>,
    pub writers: Option<Option<Vec<String>>>,
    /// Whether only one open branch at a time may change the folder.
    pub one_branch: Option<bool>,
    /// The `history` to send (`oak access set` only), from [`history_change`].
    pub history: Option<Value>,
}

impl RepoTarget {
    pub(crate) fn api(&self) -> super::api_call::Api {
        super::api_call::Api::with_token(&self.remote, self.token.clone())
    }
}

fn principals(list: &[String]) -> Vec<String> {
    list.iter()
        .flat_map(|p| p.split(','))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

async fn rule_at(target: &RepoTarget, path: &str) -> Result<Boundary> {
    let path = normalize(path);
    let rules = fetch_boundaries(target, REQUEST_TIMEOUT)
        .await?
        .ok_or_else(|| server_error(target, reqwest::StatusCode::NOT_FOUND, &[]))?;
    rules.into_iter().find(|b| b.path == path).ok_or_else(|| {
        OakError::InvalidArgument(format!(
            "{} has no path rule on {} (`oak access` lists them)",
            target.slug(),
            display_path(&path)
        ))
    })
}

fn parse_rule(value: Value) -> Result<Boundary> {
    let mut value = value;
    if let Some(rule) = value.as_object_mut() {
        if rule.contains_key("owner_group") {
            rule.remove("owner_team");
        }
    }
    serde_json::from_value(value)
        .map_err(|_| OakError::Server("invalid path rule response".to_string()))
}

fn print_rule_result(target: &RepoTarget, action: &str, rule: &Boundary, json: bool) -> Result<()> {
    if json {
        return output::print_json(&serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": action,
            "path_rule": rule,
            "recommended_next_commands": [format!(
                "oak access --repo {} --json",
                output::shell_quote(&target.slug())
            )],
        }));
    }
    output::success(&format!(
        "{} the path rule on {}: owned by @group/{}, read: {}, write: {}{}",
        action_verb(action),
        display_path(&rule.path),
        rule.owner_team,
        access_label(&rule.readers, "everyone who can read the repo"),
        access_label(&rule.writers, "everyone who can read it"),
        if rule.one_branch {
            ", one branch at a time"
        } else {
            ""
        },
    ));
    Ok(())
}

fn action_verb(action: &str) -> &'static str {
    match action {
        "add" => "Added",
        _ => "Changed",
    }
}

/// `oak access add PATH --owner GROUP`.
pub async fn add_rule(
    target: RepoTarget,
    path: &str,
    owner: &str,
    access: RuleAccess,
    json: bool,
) -> Result<()> {
    let mut body = serde_json::json!({
        "path": normalize(path),
        "owner_group": owner,
    });
    if let Some(Some(readers)) = &access.readers {
        body["readers"] = serde_json::json!(principals(readers));
    }
    if let Some(Some(writers)) = &access.writers {
        body["writers"] = serde_json::json!(principals(writers));
    }
    if let Some(one_branch) = access.one_branch {
        body["one_branch"] = one_branch.into();
    }
    let api = target.api();
    let value = api
        .send(
            target
                .request(
                    reqwest::Method::POST,
                    target.url("boundaries"),
                    REQUEST_TIMEOUT,
                )
                .json(&body),
            "adding the path rule",
        )
        .await?;
    print_rule_result(&target, "add", &parse_rule(value)?, json)
}

/// `oak access set PATH`: change a rule's owner, readers or writers.
pub async fn set_rule(
    target: RepoTarget,
    path: &str,
    owner: Option<&str>,
    access: RuleAccess,
    json: bool,
) -> Result<()> {
    let rule = rule_at(&target, path).await?;
    let mut body = serde_json::Map::new();
    if let Some(owner) = owner {
        body.insert("owner_group".into(), owner.into());
    }
    for (key, side) in [("readers", &access.readers), ("writers", &access.writers)] {
        match side {
            None => {}
            Some(None) => {
                body.insert(key.into(), Value::Null);
            }
            Some(Some(list)) => {
                body.insert(key.into(), serde_json::json!(principals(list)));
            }
        }
    }
    if let Some(one_branch) = access.one_branch {
        body.insert("one_branch".into(), one_branch.into());
    }
    if let Some(history) = access.history {
        body.insert("history".into(), history);
    }
    if body.is_empty() {
        return Err(OakError::InvalidArgument(
            "nothing to change: pass --owner, --read, --write, --read-default, --write-default, \
             --one-branch, --any-branches, --history or --history-span"
                .to_string(),
        ));
    }
    let value = target
        .api()
        .send(
            target
                .request(
                    reqwest::Method::PATCH,
                    target.url(&format!("boundaries/{}", rule.id)),
                    REQUEST_TIMEOUT,
                )
                .json(&Value::Object(body)),
            "changing the path rule",
        )
        .await?;
    print_rule_result(&target, "set", &parse_rule(value)?, json)
}

/// `oak access rm PATH`.
pub async fn remove_rule(target: RepoTarget, path: &str, json: bool) -> Result<()> {
    let rule = rule_at(&target, path).await?;
    target
        .api()
        .send(
            target.request(
                reqwest::Method::DELETE,
                target.url(&format!("boundaries/{}", rule.id)),
                REQUEST_TIMEOUT,
            ),
            "removing the path rule",
        )
        .await?;
    if json {
        return output::print_json(&serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "rm",
            "path": rule.path,
            "recommended_next_commands": [format!(
                "oak access --repo {} --json",
                output::shell_quote(&target.slug())
            )],
        }));
    }
    output::success(&format!(
        "Removed the path rule on {}: repo access applies there now",
        display_path(&rule.path)
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// Impact: the boundaries a branch touches
// ---------------------------------------------------------------------------

/// The boundaries a set of changed paths falls in.
/// The same block rides on `oak finish --json` and `oak merge --json`.
#[derive(Serialize, Debug, Clone, Default)]
pub struct ImpactJson {
    pub touched_boundaries: Vec<TouchedBoundaryJson>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TouchedBoundaryJson {
    pub path: String,
    pub owner_team: String,
    pub changed_files: usize,
}

/// The impact of `paths` over `boundaries`; `None` when the repo has none.
pub fn impact_over<'a>(
    boundaries: &[Boundary],
    paths: impl IntoIterator<Item = &'a str>,
) -> Option<ImpactJson> {
    if boundaries.is_empty() {
        return None;
    }
    let mut touched: BTreeMap<&str, (usize, &Boundary)> = BTreeMap::new();
    for path in paths {
        if let Some(b) = owner_of(boundaries, path) {
            touched.entry(b.path.as_str()).or_insert((0, b)).0 += 1;
        }
    }
    Some(ImpactJson {
        touched_boundaries: touched
            .into_values()
            .map(|(changed_files, b)| TouchedBoundaryJson {
                path: b.path.clone(),
                owner_team: b.owner_team.clone(),
                changed_files,
            })
            .collect(),
    })
}

/// The impact block for `paths` in the checkout `repo`: the boundaries from
/// the server. `None` when the repo has no
/// boundaries (or the server can't say).
pub async fn impact_for(repo: &dyn Repository, paths: &[String]) -> Option<ImpactJson> {
    let target = RepoTarget::of_checkout(repo)?;
    let boundaries = fetch_boundaries(&target, crate::http::read_only_probe_timeout())
        .await
        .ok()
        .flatten()?;
    impact_over(&boundaries, paths.iter().map(String::as_str))
}

/// Every path the current branch changes: its committed contribution since
/// the fork point plus uncommitted work.
pub fn branch_changed_paths(repo: &dyn Repository, work_tree: &Path) -> Result<Vec<String>> {
    let (changes, head, branch_name) =
        crate::commands::commit::compute_changes_for_status(repo, work_tree)?;
    let mut paths: BTreeSet<String> = changes.into_iter().map(|c| c.path).collect();
    if let (Some(branch_name), Some(head)) = (branch_name.as_deref(), head.as_ref()) {
        paths.extend(committed_branch_paths(repo, branch_name, head)?);
    }
    Ok(paths.into_iter().collect())
}

/// The paths merging `branch` would change. For the branch checked out here
/// that is [`branch_changed_paths`]; for any other, what it committed, since
/// this checkout's files have no part in that merge.
pub fn merge_changed_paths(
    repo: &dyn Repository,
    work_tree: &Path,
    branch: &str,
) -> Result<Vec<String>> {
    if repo.get_current_branch_name()?.as_deref() == Some(branch) {
        return branch_changed_paths(repo, work_tree);
    }
    Ok(committed_paths_of(repo, branch)?.into_iter().collect())
}

/// The paths `branch` changed in its commits; none for one that isn't here.
pub(super) fn committed_paths_of(repo: &dyn Repository, branch: &str) -> Result<BTreeSet<String>> {
    match repo.get_branch_head(branch)? {
        Some(head) => committed_branch_paths(repo, branch, &head),
        None => Ok(BTreeSet::new()),
    }
}

/// The paths `branch_name` changed between its fork point and `head`.
fn committed_branch_paths(
    repo: &dyn Repository,
    branch_name: &str,
    head: &Hash,
) -> Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    let Some(branch) = repo.get_branch(branch_name)? else {
        return Ok(paths);
    };
    let against = branch
        .parent_branch
        .as_deref()
        .unwrap_or(oak_core::DEFAULT_BRANCH);
    if branch_name != against {
        let (_, base_root, _) =
            crate::commands::review::branch_fork_base_root(repo, branch_name, against)?;
        let head_root = crate::commands::review::root_for_head(repo, Some(head))?;
        for change in
            crate::commands::review::diff_roots_with_content_renames(repo, &base_root, &head_root)?
        {
            if let Some(old) = change.old_path {
                paths.insert(old);
            }
            paths.insert(change.path);
        }
    }
    Ok(paths)
}

/// `oak owners --branch`.
pub async fn branch_impact(cwd: &Path, json: bool) -> Result<()> {
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let paths = branch_changed_paths(&repo, &ctx.work_tree)?;
    let target = RepoTarget::of_checkout(&repo).ok_or_else(|| {
        OakError::InvalidArgument("this checkout has no remote to ask".to_string())
    })?;
    let boundaries = fetch_boundaries(&target, REQUEST_TIMEOUT).await?;
    let impact = match boundaries {
        Some(boundaries) => impact_over(&boundaries, paths.iter().map(String::as_str)),
        None => None,
    };
    if json {
        #[derive(Serialize)]
        struct BranchImpactJson {
            schema_version: u32,
            changed_paths: usize,
            /// `null` when the repo has no boundaries.
            impact: Option<ImpactJson>,
            recommended_next_commands: Vec<String>,
        }
        return output::print_json(&BranchImpactJson {
            schema_version: SCHEMA_VERSION,
            changed_paths: paths.len(),
            impact,
            recommended_next_commands: Vec::new(),
        });
    }
    let Some(impact) = impact else {
        output::print_line("This repo has no path rules.");
        return Ok(());
    };
    if impact.touched_boundaries.is_empty() {
        output::print_line("The branch touches no path rule.");
    }
    for t in &impact.touched_boundaries {
        output::print_line(&format!(
            "touches {:<28} {} file(s)  {}",
            display_path(&t.path),
            t.changed_files,
            owner_label(&t.owner_team),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boundary(id: i64, path: &str, team: &str) -> Boundary {
        Boundary {
            id,
            path: path.to_string(),
            owner_team: team.to_string(),
            readers: None,
            writers: None,
            can_edit: false,
            one_branch: false,
            encrypted: false,
            history: Vec::new(),
        }
    }

    #[test]
    fn the_deepest_boundary_owns_a_path() {
        let all = [
            boundary(1, "", "platform"),
            boundary(2, "apps", "eng"),
            boundary(3, "apps/web", "web"),
        ];
        assert_eq!(owner_of(&all, "apps/web/src/a.ts").unwrap().id, 3);
        assert_eq!(owner_of(&all, "apps/webby/a.ts").unwrap().id, 2);
        assert_eq!(owner_of(&all, "README.md").unwrap().id, 1);
        assert!(owner_of(&all[1..], "README.md").is_none());
    }

    #[test]
    fn a_rule_without_names_says_so() {
        let mut rule = boundary(1, "apps", "");
        assert!(owner_label(&rule.owner_team).contains("sign in"));
        assert_eq!(owner_label("web"), "@group/web");
        let none = Some(Vec::new());
        assert!(rule.access_label(&none, "all").contains("sign in"));
        assert_eq!(rule.access_label(&None, "all"), "all");
        let public = Some(vec!["@public".to_string()]);
        assert_eq!(rule.access_label(&public, "all"), "@public");
        rule.owner_team = "web".to_string();
        assert_eq!(
            rule.access_label(&none, "all"),
            "the owner group, org owners and admins"
        );
    }

    #[test]
    fn impact_counts_files_per_boundary() {
        let all = [
            boundary(1, "", "platform"),
            boundary(3, "apps/web", "web"),
            boundary(4, "services/billing", "billing"),
        ];
        let impact = impact_over(
            &all,
            [
                "apps/web/a.ts",
                "apps/web/b.ts",
                "services/billing/lib.rs",
                "README.md",
            ],
        )
        .unwrap();
        let touched: Vec<(&str, usize)> = impact
            .touched_boundaries
            .iter()
            .map(|t| (t.path.as_str(), t.changed_files))
            .collect();
        assert_eq!(touched, [("", 1), ("apps/web", 2), ("services/billing", 1)]);
        assert!(impact_over(&[], ["x"]).is_none());
    }

    #[test]
    fn boundaries_parse_with_defaults() {
        let parsed: Boundary = serde_json::from_value(serde_json::json!({
            "id": 12, "path": "services/billing", "owner_team": "billing",
            "readers": null, "writers": ["@team/billing"],
        }))
        .unwrap();
        assert_eq!(parsed.readers, None);
        assert_eq!(
            parsed.writers.as_deref(),
            Some(&["@team/billing".to_string()][..])
        );
        assert!(!parsed.can_edit);
    }
}
