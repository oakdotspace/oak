//! `oak auth key`: your API keys (`/api/api-keys`).
//!
//! A key signs in as you, for scripts and agents. It can be read-only,
//! confined to one repo, given an expiry, or carry a grant: then it works
//! only in one org's repos and reaches only what the named groups reach,
//! never your own access. The secret is shown once, when the key is made.

use oak_core::Result;
use serde_json::{json, Value};

use super::api_call::{str_of, Api};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

/// What `oak auth key create` asks for.
pub struct NewKey {
    pub name: String,
    pub read_only: bool,
    pub repo: Option<String>,
    pub org: Option<String>,
    pub groups: Vec<String>,
    pub expires_days: Option<u32>,
}

fn reach(key: &Value) -> String {
    let mut parts = vec![if str_of(key, "scope") == "read" {
        "read-only".to_string()
    } else {
        "read-write".to_string()
    }];
    if let Some(repo) = key["repo"].as_str() {
        parts.push(format!("only {repo}"));
    }
    if let Some(org) = key["org"].as_str() {
        let groups: Vec<&str> = key["groups"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        parts.push(if groups.is_empty() {
            format!("{org} as a reader on no group")
        } else {
            format!("{org} as {}", groups.join(", "))
        });
    }
    if let (Some(branch), Some(paths)) = (key["branch"].as_str(), key["paths"].as_array()) {
        let paths: Vec<&str> = paths.iter().filter_map(Value::as_str).collect();
        parts.push(format!(
            "only {} on branch {branch}, until it is merged or closed",
            paths.join(", ")
        ));
    }
    if let Some(expires) = key["expires_at"].as_str() {
        parts.push(format!("until {}", &expires[..expires.len().min(10)]));
    }
    parts.join(", ")
}

/// `oak auth key list`.
pub async fn list(remote: &str, json_out: bool) -> Result<()> {
    let api = Api::new(remote);
    let keys = api.get("api-keys", "reading your API keys").await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "keys": keys,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    let keys = keys.as_array().cloned().unwrap_or_default();
    if keys.is_empty() {
        output::print_line("You have no API keys.");
        return Ok(());
    }
    for key in &keys {
        let used = key["last_used_at"]
            .as_str()
            .map(|t| format!("last used {}", &t[..t.len().min(10)]))
            .unwrap_or_else(|| "never used".to_string());
        output::print_line(&format!(
            "{:<6} {:<24} {}…  {}; {used}",
            key["id"],
            str_of(key, "name"),
            str_of(key, "key_prefix"),
            reach(key)
        ));
    }
    Ok(())
}

/// `oak auth key create NAME`. The secret goes to stdout alone, so it can
/// be piped into a file or a secret store.
pub async fn create(remote: &str, new: NewKey, json_out: bool) -> Result<()> {
    let api = Api::new(remote);
    let mut body = json!({
        "name": new.name,
        "scope": if new.read_only { "read" } else { "full" },
    });
    if let Some(repo) = &new.repo {
        body["repo"] = json!(repo);
    }
    if let Some(org) = &new.org {
        body["org"] = json!(org);
        body["groups"] = json!(new
            .groups
            .iter()
            .map(|g| g.trim_start_matches("@group/"))
            .collect::<Vec<_>>());
    }
    if let Some(days) = new.expires_days {
        body["expires_in"] = json!(i64::from(days) * 24 * 60 * 60);
    }
    let key = api
        .send(
            api.request(reqwest::Method::POST, "api-keys").json(&body),
            "creating the API key",
        )
        .await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "action": "create",
            "key": key,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    // The narration goes to stderr: stdout is the secret alone.
    output::diagnostic(&format!(
        "Made API key {} ({}). This is the only time it is shown:",
        str_of(&key, "name"),
        reach(&key)
    ));
    output::print_line(str_of(&key, "key"));
    Ok(())
}

/// `oak auth key rm ID`.
pub async fn remove(remote: &str, id: i64, json_out: bool) -> Result<()> {
    let api = Api::new(remote);
    api.send(
        api.request(reqwest::Method::DELETE, &format!("api-keys/{id}")),
        "revoking the API key",
    )
    .await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "action": "rm",
            "id": id,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    output::success(&format!("Revoked API key {id}"));
    Ok(())
}
