//! `oak ci last-good` — each workflow's last good commit on `main`, from
//! `GET /api/:owner/:repo/ci/last-good`.
//!
//! A workflow's last good commit is the newest commit on `main` where it has
//! a settled pass, carried forward over commits that didn't touch its paths.
//! In a monorepo every workflow has its own. `oak start` starts a task from
//! the newest commit good for a set of them ([`good_base`]).

use std::path::Path;

use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};

use super::CiClient;
use crate::output;

/// A commit on `main` and how far it is behind the head.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GoodCommit {
    pub commit: String,
    pub behind: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkflowLastGood {
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub paths_ignore: Vec<String>,
    pub last_good: Option<GoodCommit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_commit: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Selected {
    pub workflows: Vec<String>,
    pub last_good: Option<GoodCommit>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LastGoodReport {
    pub schema_version: u32,
    #[serde(default)]
    pub branch: String,
    pub head: Option<String>,
    #[serde(default)]
    pub window: usize,
    pub every_workflow: Option<GoodCommit>,
    #[serde(default)]
    pub workflows: Vec<WorkflowLastGood>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<Selected>,
}

/// Why the server gave no report.
#[derive(Debug)]
pub enum Unavailable {
    /// No such endpoint (an older server), or CI isn't visible to this
    /// caller (the same 404).
    NotReported,
    /// A named workflow doesn't run on `main`.
    UnknownWorkflow(String),
}

const MAX_REPORT_BYTES: usize = 1024 * 1024;

impl CiClient {
    /// `GET /ci/last-good`, picking `workflows` by name and the workflows
    /// covering `paths` into `selected`.
    pub async fn last_good(
        &self,
        workflows: &[String],
        paths: &[String],
    ) -> Result<std::result::Result<LastGoodReport, Unavailable>> {
        let url = format!(
            "{}/api/{}/{}/ci/last-good",
            self.remote.trim_end_matches('/'),
            self.owner,
            self.repo,
        );
        let mut query = Vec::new();
        if !workflows.is_empty() {
            query.push(("workflows", workflows.join(",")));
        }
        if !paths.is_empty() {
            query.push(("paths", paths.join(",")));
        }
        // `oak start` asks this before branching and falls back to main's
        // head on any error, so a stalled server must not hang it: bound the
        // request like the head probe that follows it.
        let response = self
            .authed(crate::http::api_client().get(url))
            .query(&query)
            .timeout(crate::http::head_probe_timeout())
            .send()
            .await
            .map_err(|e| OakError::Http(format!("last good request failed: {e}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            let body = response.text().await.unwrap_or_default();
            let code = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("code").and_then(|c| c.as_str()).map(str::to_string));
            if code.as_deref() == Some("workflow_not_found") {
                let unknown = workflows
                    .iter()
                    .find(|name| body.contains(&format!("'{name}'")))
                    .cloned()
                    .unwrap_or_else(|| workflows.join(","));
                return Ok(Err(Unavailable::UnknownWorkflow(unknown)));
            }
            return Ok(Err(Unavailable::NotReported));
        }
        if !status.is_success() {
            return Err(OakError::Server(format!(
                "could not read last good commits: {}",
                crate::http::error_text(response).await
            )));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_REPORT_BYTES as u64)
        {
            return Err(OakError::Server("last good report is too large".into()));
        }
        let body = response
            .text()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        let report: LastGoodReport = serde_json::from_str(&body)
            .map_err(|e| OakError::Server(format!("invalid last good report: {e}")))?;
        if report.schema_version != 1 {
            return Err(OakError::Server(format!(
                "unsupported last good report schema_version {}",
                report.schema_version
            )));
        }
        Ok(Ok(report))
    }
}

/// Split `a,b c` style arguments into names.
pub fn split_names(raw: &[String]) -> Vec<String> {
    let mut names: Vec<String> = raw
        .iter()
        .flat_map(|item| item.split([',', ' ']))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    names.dedup();
    names
}

fn short(hash: &str) -> &str {
    &hash[..hash.len().min(8)]
}

fn behind_words(behind: usize) -> String {
    match behind {
        0 => "main's head".to_string(),
        1 => "1 commit behind".to_string(),
        n => format!("{n} commits behind"),
    }
}

fn good_words(good: Option<&GoodCommit>, window: usize) -> String {
    match good {
        Some(good) if good.behind == 0 => format!("{} (main's head)", short(&good.commit)),
        Some(good) => format!("{} ({})", short(&good.commit), behind_words(good.behind)),
        None => format!("none in the last {window} commits"),
    }
}

#[derive(Serialize)]
struct LastGoodJson<'a> {
    #[serde(flatten)]
    report: &'a LastGoodReport,
    recommended_next_commands: Vec<String>,
}

/// `oak ci last-good [WORKFLOW...] [--json]`.
pub async fn run(path: &Path, workflows: &[String], json: bool) -> Result<()> {
    let names = split_names(workflows);
    let api = CiClient::from_repo(path)?;
    let report =
        match api.last_good(&names, &[]).await? {
            Ok(report) => report,
            Err(Unavailable::UnknownWorkflow(name)) => {
                return Err(OakError::InvalidArgument(format!(
                    "no workflow named '{name}' runs on main; `oak workflow list` shows them"
                )))
            }
            Err(Unavailable::NotReported) => return Err(OakError::Server(
                "this server doesn't report last good commits (or CI isn't visible to you here)"
                    .into(),
            )),
        };

    if json {
        let mut recommended = Vec::new();
        if report.workflows.iter().any(|w| w.state == "failing") {
            recommended.push("oak ci status --json".to_string());
        }
        let selected = report
            .selected
            .as_ref()
            .filter(|s| s.last_good.is_some())
            .map(|s| s.workflows.join(","));
        recommended.push(match selected {
            Some(names) => format!("oak start --good={names} \"<summary>\" --json"),
            None => "oak start \"<summary>\" --json".to_string(),
        });
        return output::print_json(&LastGoodJson {
            report: &report,
            recommended_next_commands: recommended,
        });
    }

    let Some(head) = report.head.as_deref() else {
        output::print_line("Nothing has landed on main yet.");
        return Ok(());
    };
    if report.workflows.is_empty() {
        output::print_line(
            "No workflows run on main yet. Add one with `oak workflow set NAME -f FILE`.",
        );
        return Ok(());
    }
    output::print_line(&format!("Last good on main (head {}):", short(head)));
    let width = report
        .workflows
        .iter()
        .map(|w| w.name.len())
        .max()
        .unwrap_or(0);
    for workflow in &report.workflows {
        let state = workflow.state.replace('_', " ");
        output::print_line(&format!(
            "  {:<width$}  {state:<17} {}",
            workflow.name,
            good_words(workflow.last_good.as_ref(), report.window),
        ));
    }
    match &report.selected {
        Some(selected) => output::print_line(&format!(
            "Good for {}: {}",
            selected.workflows.join(", "),
            good_words(selected.last_good.as_ref(), report.window)
        )),
        None => output::print_line(&format!(
            "Good for every workflow: {}",
            good_words(report.every_workflow.as_ref(), report.window)
        )),
    }
    Ok(())
}

/// What `oak start --good` decided to start from.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GoodBase {
    /// The workflows the commit had to be good for (empty: every workflow,
    /// or none known).
    pub workflows: Vec<String>,
    /// The commit the task starts from; `None` when it falls back to
    /// `main`'s head.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behind: Option<usize>,
    /// Why it starts from `main`'s head instead: `no_good_commit` (nothing in
    /// the window is good for the set), `no_workflows` (no workflow covers
    /// the checkout), `not_reported` (the server doesn't say, or CI isn't
    /// visible to this checkout), `not_linked`, `unreachable`,
    /// `view_checkout` (a view's commits aren't main's own), or
    /// `base_unavailable` (the commit couldn't be fetched, or local edits
    /// conflict with it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<&'static str>,
}

/// The newest commit good for `workflows` (by name), or, with none named,
/// for the workflows covering `dirs` (a partial checkout's directories), or
/// for every workflow when `dirs` is empty too.
pub async fn good_base(api: &CiClient, workflows: &[String], dirs: &[String]) -> Result<GoodBase> {
    let names = split_names(workflows);
    let dirs: Vec<String> = if names.is_empty() {
        dirs.to_vec()
    } else {
        Vec::new()
    };
    let report = match api.last_good(&names, &dirs).await? {
        Ok(report) => report,
        Err(Unavailable::UnknownWorkflow(name)) => {
            return Err(OakError::InvalidArgument(format!(
                "no workflow named '{name}' runs on main; `oak ci last-good` lists them"
            )))
        }
        Err(Unavailable::NotReported) => {
            return Ok(GoodBase {
                workflows: names,
                commit: None,
                behind: None,
                fallback: Some("not_reported"),
            })
        }
    };
    let (workflows, good) = match &report.selected {
        Some(selected) => (selected.workflows.clone(), selected.last_good.clone()),
        None => (
            report.workflows.iter().map(|w| w.name.clone()).collect(),
            report.every_workflow.clone(),
        ),
    };
    let fallback = match (&good, workflows.is_empty()) {
        (Some(_), _) => None,
        (None, true) => Some("no_workflows"),
        (None, false) => Some("no_good_commit"),
    };
    Ok(GoodBase {
        workflows,
        commit: good.as_ref().map(|g| g.commit.clone()),
        behind: good.as_ref().map(|g| g.behind),
        fallback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_split_on_commas_and_spaces() {
        assert_eq!(
            split_names(&["api,web".into(), "docs".into(), " ".into()]),
            ["api", "web", "docs"]
        );
    }

    #[test]
    fn a_report_parses_leniently() {
        let report: LastGoodReport = serde_json::from_str(
            r#"{"schema_version":1,"head":"abc","every_workflow":null,
                "workflows":[{"name":"api","last_good":{"commit":"abc","behind":0},"new_field":1}],
                "selected":{"workflows":["api"],"last_good":null}}"#,
        )
        .unwrap();
        assert_eq!(report.workflows[0].last_good.as_ref().unwrap().behind, 0);
        assert!(report.selected.unwrap().last_good.is_none());
        assert_eq!(good_words(None, 200), "none in the last 200 commits");
        assert_eq!(
            good_words(
                Some(&GoodCommit {
                    commit: "0123456789".into(),
                    behind: 3
                }),
                200
            ),
            "01234567 (3 commits behind)"
        );
    }
}
