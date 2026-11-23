//! `oak key`: the SSH keys that sign your commits. `add`, `list` and
//! `remove` manage the ones registered with the server (`/api/signing-keys`);
//! `use` picks the local key pushes are signed with ([`super::signing`]).

use std::path::Path;

use oak_core::{OakError, Result};
use serde_json::{json, Value};

use super::branch_target::bounded_body;
use super::credentials::effective_token;
use super::signing;
use crate::output;

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

async fn call(
    remote: &str,
    method: reqwest::Method,
    tail: &str,
    body: Option<Value>,
) -> Result<Value> {
    let token = effective_token(remote).ok_or_else(|| OakError::NotLoggedIn {
        remote: remote.to_string(),
    })?;
    let mut request = crate::http::api_client()
        .request(method, format!("{remote}/api/signing-keys{tail}"))
        .timeout(REQUEST_TIMEOUT)
        .header("authorization", format!("Bearer {token}"));
    if let Some(body) = &body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| OakError::Http(format!("signing keys request failed: {error}")))?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(OakError::AuthRequired {
            remote: remote.to_string(),
            status: status.as_u16(),
        });
    }
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(value);
    }
    match value.get("error").and_then(Value::as_str) {
        Some(message) if status.is_client_error() => {
            Err(OakError::InvalidArgument(message.to_string()))
        }
        Some(message) => Err(OakError::Server(message.to_string())),
        None if status == reqwest::StatusCode::NOT_FOUND => Err(OakError::Server(
            "this server doesn't keep signing keys; it needs updating".to_string(),
        )),
        None => Err(OakError::Server(format!("HTTP {status}"))),
    }
}

fn text<'a>(key: &'a Value, field: &str) -> &'a str {
    key.get(field).and_then(Value::as_str).unwrap_or("")
}

/// One key, for a terminal.
fn line(key: &Value) -> String {
    let id = key.get("id").and_then(Value::as_i64).unwrap_or_default();
    let removed = if text(key, "revoked_at").is_empty() {
        ""
    } else {
        "  (removed)"
    };
    format!(
        "{id}  {}  {}  {}{removed}",
        text(key, "title"),
        text(key, "key_type"),
        text(key, "fingerprint"),
    )
}

pub async fn add(remote: &str, path: &Path, title: Option<String>, json_out: bool) -> Result<()> {
    let key = signing::read_public_key(&signing::expand(path)?)?;
    let title = title
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| match key.comment() {
            "" => "SSH key".to_string(),
            comment => comment.to_string(),
        });
    let added = call(
        remote,
        reqwest::Method::POST,
        "",
        Some(json!({ "title": title, "public_key": key.to_line() })),
    )
    .await?;
    if json_out {
        return output::print_server_json(&added);
    }
    output::success(&format!("Added {}", key.fingerprint()));
    if signing::signing_key()?.is_none() {
        output::info(&format!(
            "Sign the commits you push with it: oak key use {}",
            output::shell_quote(&path.display().to_string())
        ));
    }
    Ok(())
}

pub async fn list(remote: &str, json_out: bool) -> Result<()> {
    let keys = call(remote, reqwest::Method::GET, "", None).await?;
    if json_out {
        return output::print_server_json(&keys);
    }
    let rows = keys.get("keys").and_then(Value::as_array);
    for key in rows.into_iter().flatten() {
        output::info(&line(key));
    }
    if rows.is_none_or(|rows| rows.is_empty()) {
        output::info("No signing keys. Add one with `oak key add PATH`.");
    }
    match signing::signing_key()? {
        Some((path, signing::KeySource::Setting)) => {
            output::info(&format!("Signing pushes with {}", path.display()))
        }
        Some((path, signing::KeySource::Environment)) => output::info(&format!(
            "Signing pushes with {} (OAK_SIGNING_KEY)",
            path.display()
        )),
        None => output::info("Pushes aren't signed (`oak key use PATH`)."),
    }
    Ok(())
}

pub async fn remove(remote: &str, id: i32, json_out: bool) -> Result<()> {
    let removed = call(remote, reqwest::Method::DELETE, &format!("/{id}"), None).await?;
    if json_out {
        return output::print_server_json(&removed);
    }
    output::success(&format!("Removed {}", text(&removed, "title")));
    Ok(())
}

/// Sign pushes with the key at `path`, or with nothing.
pub fn use_key(path: Option<&Path>, json_out: bool) -> Result<()> {
    let (path, fingerprint) = match path {
        Some(path) => {
            let path = signing::expand(path)?;
            let key = signing::read_public_key(&path)?;
            (Some(path), Some(key.fingerprint()))
        }
        None => (None, None),
    };
    signing::save_key(path.as_deref())?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": 1,
            "kind": "signing_key",
            "key": path,
            "fingerprint": fingerprint,
        }));
    }
    match (path, fingerprint) {
        (Some(path), Some(fingerprint)) => {
            output::success(&format!("Signing pushes with {}", path.display()));
            output::detail("Fingerprint", &fingerprint);
        }
        _ => output::success("Pushes aren't signed"),
    }
    Ok(())
}
