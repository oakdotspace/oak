//! `oak workflow` — read and change a repo's CI workflows.
//!
//! Workflows live on the server, not in the repo: each is a name and a
//! GitHub Actions YAML definition, with every saved version kept
//! (`/api/{owner}/{repo}/ci/workflows...`). The repo defaults to the cwd's
//! linked checkout and `--repo OWNER/NAME` overrides it.
//!
//! `show` prints the YAML itself (so `oak workflow show ci > ci.yml` works),
//! `set` saves a file as the next version, and `edit` round-trips through
//! `$VISUAL`/`$EDITOR`. `--json` prints the server's JSON document.

use std::path::{Path, PathBuf};
use std::process::Command;

use oak_core::{OakError, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::output;

use super::credentials::effective_token_for_worktree;

/// One `oak workflow` action.
pub enum WorkflowAction {
    List,
    Show {
        name: String,
        version: Option<i64>,
    },
    Set {
        name: String,
        /// A file, or `-` for stdin.
        file: PathBuf,
        expected_version: Option<i64>,
        create_only: bool,
    },
    Edit {
        name: String,
    },
    Try {
        name: String,
        file: PathBuf,
        branch: Option<String>,
        expected_commit: Option<String>,
    },
    History {
        name: String,
        limit: Option<i64>,
    },
    Diff {
        name: String,
        from: Option<i64>,
        to: Option<i64>,
    },
    Rm {
        name: String,
    },
    Rename {
        name: String,
        new_name: String,
    },
    Export {
        dir: PathBuf,
    },
}

#[derive(Deserialize)]
struct SummaryWire {
    name: String,
    version: i64,
    #[serde(default)]
    protected: bool,
    #[serde(default)]
    triggers: Vec<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    updated_by: Option<String>,
}

#[derive(Deserialize)]
struct ListWire {
    workflows: Vec<SummaryWire>,
}

#[derive(Deserialize)]
struct WorkflowWire {
    #[serde(flatten)]
    summary: SummaryWire,
    #[serde(default)]
    definition: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
}

#[derive(Deserialize)]
struct VersionWire {
    version: i64,
    #[serde(default)]
    created_by: Option<String>,
    created_at: String,
    #[serde(default)]
    definition: Option<String>,
}

#[derive(Deserialize)]
struct TryWire {
    run_id: i64,
    workflow: String,
    branch: String,
    commit: String,
    #[serde(default)]
    awaiting_approval: bool,
}

#[derive(Deserialize)]
struct VersionListWire {
    versions: Vec<VersionWire>,
}

fn decode<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|e| {
        OakError::Server(format!(
            "the server returned an unreadable workflow response: {e}"
        ))
    })
}

/// A workflow name as the server accepts it: a lowercase letter, then
/// lowercase letters, digits and `-`, at most 63 characters.
pub fn validate_workflow_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(OakError::InvalidArgument(format!(
            "'{name}' isn't a workflow name: use a lowercase letter, then lowercase letters, digits and '-'"
        )))
    }
}

/// A workflow file an agent or person committed out of habit
/// (`.oak/workflows/*.yml` or `.github/workflows/*.yml`), and the command
/// that saves it as a workflow, since Oak doesn't read either folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowFileHint {
    pub path: String,
    pub command: String,
}

/// The workflow name a file would get: its stem, lowercased, other runs of
/// characters turned into `-`, starting with a letter. The server's import
/// uses the same rule.
pub fn workflow_name_for_file(path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?;
    let stem = file
        .strip_suffix(".yml")
        .or_else(|| file.strip_suffix(".yaml"))
        .filter(|stem| !stem.is_empty())?;
    let mut out = String::with_capacity(stem.len());
    for c in stem.chars() {
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut out = out.trim_matches('-').to_string();
    if !out.starts_with(|c: char| c.is_ascii_lowercase()) {
        out = format!("w-{out}");
    }
    out.truncate(56);
    Some(out.trim_end_matches('-').to_string())
}

/// Hints for the workflow files among `paths` (repo-relative, `/`-separated).
pub fn workflow_file_hints<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<WorkflowFileHint> {
    paths
        .into_iter()
        .filter(|path| {
            let rest = path
                .strip_prefix(".oak/workflows/")
                .or_else(|| path.strip_prefix(".github/workflows/"));
            rest.is_some_and(|rest| {
                !rest.contains('/') && (rest.ends_with(".yml") || rest.ends_with(".yaml"))
            })
        })
        .filter_map(|path| {
            let name = workflow_name_for_file(path)?;
            Some(WorkflowFileHint {
                path: path.to_string(),
                command: format!(
                    "oak workflow set {} -f {}",
                    output::shell_quote(&name),
                    output::shell_quote(path)
                ),
            })
        })
        .collect()
}

struct Api {
    remote: String,
    token: Option<String>,
    client: reqwest::Client,
    base: String,
}

impl Api {
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut req = self
            .client
            .request(method, format!("{}{}{path}", self.remote, self.base));
        if let Some(body) = body {
            req = req.json(body);
        }
        if let Some(token) = &self.token {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        let status = resp.status();
        if status.as_u16() == 401 {
            return Err(OakError::AuthRequired {
                remote: crate::http::redact_url_userinfo(&self.remote),
                status: 401,
            });
        }
        if status.as_u16() == 404 && path.is_empty() {
            return Err(OakError::Server(
                "this server doesn't keep workflows yet (or the repository isn't visible to you)"
                    .to_string(),
            ));
        }
        if !status.is_success() {
            return Err(crate::http::server_error(resp).await);
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| OakError::Http(e.to_string()))?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|_| {
            OakError::Server(format!(
                "the server returned a non-JSON response (HTTP {status})"
            ))
        })
    }

    async fn get_workflow(&self, name: &str) -> Result<WorkflowWire> {
        decode(
            &self
                .send(reqwest::Method::GET, &format!("/{name}"), None)
                .await?,
        )
    }

    async fn get_version(&self, name: &str, version: i64) -> Result<VersionWire> {
        decode(
            &self
                .send(
                    reqwest::Method::GET,
                    &format!("/{name}/versions/{version}"),
                    None,
                )
                .await?,
        )
    }

    async fn put(
        &self,
        name: &str,
        definition: &str,
        expected_version: Option<i64>,
    ) -> Result<Value> {
        let mut body = json!({ "definition": definition });
        if let Some(v) = expected_version {
            body["expected_version"] = json!(v);
        }
        self.send(reqwest::Method::PUT, &format!("/{name}"), Some(&body))
            .await
    }
}

fn read_definition(file: &Path) -> Result<String> {
    if file == Path::new("-") {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(file)
        .map_err(|e| OakError::InvalidArgument(format!("can't read {}: {e}", file.display())))
}

fn definition_or_hidden(name: &str, definition: Option<String>) -> Result<String> {
    definition.ok_or_else(|| {
        OakError::Server(format!(
            "'{name}' publishes, and only the repository's writers can read its definition"
        ))
    })
}

fn print_saved(saved: &WorkflowWire) {
    let s = &saved.summary;
    match saved.outcome.as_deref() {
        Some("created") => output::success(&format!("Created workflow {} (version 1)", s.name)),
        Some("unchanged") => output::info(&format!(
            "{} is already exactly this (version {}); nothing saved",
            s.name, s.version
        )),
        _ => output::success(&format!("Saved {} as version {}", s.name, s.version)),
    }
    output::info("It runs on main from now on; `oak ci status` shows how it does.");
}

/// Run one `oak workflow` action. Returns the process exit code.
pub async fn run(
    work_path: &Path,
    repo_arg: Option<&str>,
    remote_arg: Option<&str>,
    json: bool,
    action: WorkflowAction,
) -> Result<i32> {
    match &action {
        WorkflowAction::Show { name, .. }
        | WorkflowAction::Edit { name }
        | WorkflowAction::Try { name, .. }
        | WorkflowAction::History { name, .. }
        | WorkflowAction::Diff { name, .. }
        | WorkflowAction::Rm { name } => {
            // Lookups also take a path or an old file stem; only creating
            // needs a strict name.
            if name.is_empty() {
                return Err(OakError::InvalidArgument("name a workflow".to_string()));
            }
        }
        WorkflowAction::Rename { name, new_name } => {
            if name.is_empty() {
                return Err(OakError::InvalidArgument("name a workflow".to_string()));
            }
            validate_workflow_name(new_name)?;
        }
        WorkflowAction::Set { name, .. } => validate_workflow_name(name)?,
        WorkflowAction::List | WorkflowAction::Export { .. } => {}
    }
    let (owner, repo) = super::repo_visibility::resolve_repo(work_path, repo_arg)?;
    let remote = super::repo_visibility::resolve_remote(work_path, remote_arg);
    let api = Api {
        token: effective_token_for_worktree(&remote, work_path),
        remote,
        client: crate::http::api_client(),
        base: format!("/api/{owner}/{repo}/ci/workflows"),
    };
    use reqwest::Method;

    match action {
        WorkflowAction::List => {
            let value = api.send(Method::GET, "", None).await?;
            if json {
                output::print_json(&value)?;
                return Ok(0);
            }
            let list: ListWire = decode(&value)?;
            if list.workflows.is_empty() {
                output::info(&format!(
                    "{owner}/{repo} has no workflows. Add one: oak workflow set NAME -f FILE.yml"
                ));
                return Ok(0);
            }
            let width = list
                .workflows
                .iter()
                .map(|w| w.name.len())
                .max()
                .unwrap_or(0);
            for w in &list.workflows {
                let what = match &w.error {
                    Some(error) => format!("doesn't parse: {error}"),
                    None => format!("runs {}", w.triggers.join(", and ")),
                };
                let by = w
                    .updated_by
                    .as_deref()
                    .map(|by| format!(", by {by}"))
                    .unwrap_or_default();
                output::print_line(&format!(
                    "{:width$}  v{}  {}{}{by}",
                    w.name,
                    w.version,
                    what,
                    if w.protected { " (protected)" } else { "" },
                ));
            }
            Ok(0)
        }
        WorkflowAction::Show { name, version } => {
            if let Some(version) = version {
                let value = api
                    .send(Method::GET, &format!("/{name}/versions/{version}"), None)
                    .await?;
                if json {
                    output::print_json(&value)?;
                } else {
                    let v: VersionWire = decode(&value)?;
                    output::print_raw(&definition_or_hidden(&name, v.definition)?);
                }
                return Ok(0);
            }
            let value = api.send(Method::GET, &format!("/{name}"), None).await?;
            if json {
                output::print_json(&value)?;
            } else {
                let w: WorkflowWire = decode(&value)?;
                output::print_raw(&definition_or_hidden(&name, w.definition)?);
            }
            Ok(0)
        }
        WorkflowAction::Set {
            name,
            file,
            expected_version,
            create_only,
        } => {
            let definition = read_definition(&file)?;
            let expected = if create_only {
                Some(0)
            } else {
                expected_version
            };
            let value = api.put(&name, &definition, expected).await?;
            if json {
                output::print_json(&value)?;
            } else {
                print_saved(&decode(&value)?);
            }
            Ok(0)
        }
        WorkflowAction::Edit { name } => {
            if json || !output::can_prompt() {
                return Err(OakError::InvalidArgument(
                    "`oak workflow edit` opens an editor; without a terminal use `oak workflow show NAME > FILE` and `oak workflow set NAME -f FILE --expected-version N`".to_string(),
                ));
            }
            let current = api.get_workflow(&name).await?;
            let name = current.summary.name.clone();
            let version = current.summary.version;
            let original = definition_or_hidden(&name, current.definition)?;
            let temp = tempfile::Builder::new()
                .prefix(&format!("oak-workflow-{name}-"))
                .suffix(".yml")
                .tempfile()
                .map_err(OakError::Io)?;
            std::fs::write(temp.path(), &original)?;
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".to_string());
            let status = Command::new(&editor)
                .arg(temp.path())
                .status()
                .map_err(|e| {
                    OakError::Config(format!("Failed to launch editor '{editor}': {e}"))
                })?;
            if !status.success() {
                output::info("The editor exited with an error; nothing saved.");
                return Ok(1);
            }
            let edited = std::fs::read_to_string(temp.path())?;
            if edited == original {
                output::info(&format!("No changes; {name} stays at version {version}."));
                return Ok(0);
            }
            match api.put(&name, &edited, Some(version)).await {
                Ok(value) => {
                    print_saved(&decode(&value)?);
                    Ok(0)
                }
                Err(error) => {
                    // Keep the edit: a parse error or a concurrent save
                    // shouldn't throw away what was typed.
                    let (_, kept) = temp.keep().map_err(|e| OakError::Io(e.error))?;
                    output::warning(&format!(
                        "Not saved. Your edit is in {}; fix it and run: oak workflow set {name} -f {} --expected-version {version}",
                        kept.display(),
                        kept.display()
                    ));
                    Err(error)
                }
            }
        }
        WorkflowAction::Try {
            name,
            file,
            branch,
            expected_commit,
        } => {
            let definition = read_definition(&file)?;
            let mut body = json!({ "definition": definition });
            if let Some(branch) = branch {
                body["branch"] = json!(branch);
            }
            if let Some(commit) = expected_commit {
                body["expected_commit"] = json!(commit);
            }
            let value = api
                .send(Method::POST, &format!("/{name}/try"), Some(&body))
                .await?;
            if json {
                output::print_json(&value)?;
                return Ok(0);
            }
            let run: TryWire = decode(&value)?;
            output::success(&format!(
                "Started draft run {} of {} on {} at {}",
                run.run_id,
                run.workflow,
                run.branch,
                &run.commit[..run.commit.len().min(12)]
            ));
            if run.awaiting_approval {
                output::info("It waits for approval: a writer who can read the whole repo approves it on its page.");
            }
            output::info(&format!(
                "Nothing was saved. Follow it with `oak ci wait {} --commit {}`; save the definition with `oak workflow set {} -f {}`.",
                run.run_id,
                run.commit,
                run.workflow,
                file.display()
            ));
            Ok(0)
        }
        WorkflowAction::History { name, limit } => {
            let path = match limit {
                Some(limit) => format!("/{name}/versions?limit={limit}"),
                None => format!("/{name}/versions"),
            };
            let value = api.send(Method::GET, &path, None).await?;
            if json {
                output::print_json(&value)?;
                return Ok(0);
            }
            let list: VersionListWire = decode(&value)?;
            for v in &list.versions {
                output::print_line(&format!(
                    "v{}  {}  {}",
                    v.version,
                    v.created_at,
                    v.created_by.as_deref().unwrap_or("unknown")
                ));
            }
            Ok(0)
        }
        WorkflowAction::Diff { name, from, to } => {
            let current = api.get_workflow(&name).await?;
            let name = current.summary.name.clone();
            let to = to.unwrap_or(current.summary.version);
            let from = from.unwrap_or(to - 1);
            if from < 1 {
                output::info(&format!(
                    "{name} has only version {to}; nothing to compare."
                ));
                return Ok(0);
            }
            let old = definition_or_hidden(&name, api.get_version(&name, from).await?.definition)?;
            let new = definition_or_hidden(&name, api.get_version(&name, to).await?.definition)?;
            let diff = oak_core::diff::FileDiff::new(&format!("{name}@v{to}"), &old, &new);
            if json {
                output::print_json(&json!({
                    "schema_version": 1,
                    "workflow": name,
                    "from": from,
                    "to": to,
                    "has_changes": diff.has_changes,
                    "patch": diff.to_unified(),
                }))?;
            } else if diff.has_changes {
                output::print_raw(&diff.to_unified());
            } else {
                output::info(&format!("v{from} and v{to} are the same."));
            }
            Ok(0)
        }
        WorkflowAction::Rm { name } => {
            api.send(Method::DELETE, &format!("/{name}"), None).await?;
            if json {
                output::print_json(&json!({
                    "schema_version": 1,
                    "workflow": name,
                    "deleted": true,
                }))?;
            } else {
                output::success(&format!("Deleted workflow {name}"));
            }
            Ok(0)
        }
        WorkflowAction::Rename { name, new_name } => {
            let value = api
                .send(
                    Method::POST,
                    &format!("/{name}/rename"),
                    Some(&json!({ "name": new_name })),
                )
                .await?;
            if json {
                output::print_json(&value)?;
            } else {
                output::success(&format!("Renamed workflow {name} to {new_name}"));
                output::info("Its runs, settings and secrets stay with it.");
            }
            Ok(0)
        }
        WorkflowAction::Export { dir } => {
            let list: ListWire = decode(&api.send(Method::GET, "", None).await?)?;
            std::fs::create_dir_all(&dir)?;
            let mut written = Vec::new();
            let mut skipped = Vec::new();
            for w in &list.workflows {
                let full = api.get_workflow(&w.name).await?;
                match full.definition {
                    Some(definition) => {
                        let path = dir.join(format!("{}.yml", w.name));
                        std::fs::write(&path, definition)?;
                        written.push(path.display().to_string());
                    }
                    None => skipped.push(w.name.clone()),
                }
            }
            if json {
                output::print_json(&json!({
                    "schema_version": 1,
                    "written": written,
                    "skipped": skipped,
                }))?;
            } else {
                for path in &written {
                    output::print_line(path);
                }
                for name in &skipped {
                    output::warning(&format!("{name}: not readable by you, skipped"));
                }
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_for_workflow_files() {
        let hints = workflow_file_hints([
            ".oak/workflows/ci.yml",
            ".github/workflows/Release Build.yaml",
            ".oak/workflows/nested/x.yml",
            ".oak/workflows/notes.md",
            "src/main.rs",
        ]);
        assert_eq!(
            hints,
            vec![
                WorkflowFileHint {
                    path: ".oak/workflows/ci.yml".into(),
                    command: "oak workflow set ci -f .oak/workflows/ci.yml".into(),
                },
                WorkflowFileHint {
                    path: ".github/workflows/Release Build.yaml".into(),
                    command:
                        "oak workflow set release-build -f '.github/workflows/Release Build.yaml'"
                            .into(),
                },
            ]
        );
        assert_eq!(workflow_name_for_file("9.yml").as_deref(), Some("w-9"));
    }

    #[test]
    fn names() {
        assert!(validate_workflow_name("server").is_ok());
        assert!(validate_workflow_name("publish-crates").is_ok());
        assert!(validate_workflow_name("Server").is_err());
        assert!(validate_workflow_name("9x").is_err());
        assert!(validate_workflow_name("a_b").is_err());
    }
}
