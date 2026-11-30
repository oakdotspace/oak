//! `oak webhook`: a repo's webhooks (`/api/:owner/:name/webhooks`).
//!
//! A webhook POSTs a JSON event to a URL when something happens in the repo:
//! a branch is created or closed, a push, a merge, a mark moves or is
//! checked. Reading and changing them takes write access to the repo, since
//! the URLs often hold secrets.

use oak_core::Result;
use serde_json::{json, Value};

use super::access::RepoTarget;
use super::api_call::{seg, str_of};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

/// The events a webhook can hear, as the server names them.
pub const EVENTS: [&str; 7] = [
    "branch.created",
    "push",
    "merge",
    "branch.closed",
    "branch.reopened",
    "mark.moved",
    "mark.checked",
];

fn path(target: &RepoTarget, tail: &str) -> String {
    let base = format!("{}/{}/webhooks", seg(&target.owner), seg(&target.repo));
    if tail.is_empty() {
        base
    } else {
        format!("{base}/{tail}")
    }
}

fn audience_label(hook: &Value) -> String {
    match hook["audience"].as_str() {
        Some(group) => format!("hears what @group/{group} can read"),
        None => "hears what every reader can".to_string(),
    }
}

fn events_label(hook: &Value) -> String {
    let events: Vec<&str> = hook["events"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if events.is_empty() {
        "every event".to_string()
    } else {
        events.join(", ")
    }
}

fn next(target: &RepoTarget) -> Vec<String> {
    vec![format!(
        "oak webhook list --repo {} --json",
        output::shell_quote(&target.slug())
    )]
}

/// `oak webhook list`.
pub async fn list(target: RepoTarget, json_out: bool) -> Result<()> {
    let api = target.api();
    let hooks = api.get(&path(&target, ""), "reading webhooks").await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "webhooks": hooks,
            "recommended_next_commands": Vec::<String>::new(),
        }));
    }
    let hooks = hooks.as_array().cloned().unwrap_or_default();
    if hooks.is_empty() {
        output::print_line(&format!("{} has no webhooks.", target.slug()));
        return Ok(());
    }
    for hook in &hooks {
        output::print_line(&format!(
            "{:<6} {}{}",
            hook["id"],
            str_of(hook, "url"),
            if hook["active"] == false {
                "  (off)"
            } else {
                ""
            }
        ));
        output::print_line(&format!(
            "{:<6} {}; {}",
            "",
            events_label(hook),
            audience_label(hook)
        ));
    }
    Ok(())
}

/// `oak webhook add URL`.
pub async fn add(
    target: RepoTarget,
    url: &str,
    secret: Option<String>,
    events: Vec<String>,
    audience: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let api = target.api();
    let mut body = json!({ "url": url, "events": events });
    if let Some(secret) = secret {
        body["secret"] = json!(secret);
    }
    if let Some(audience) = audience {
        body["audience"] = json!(audience.trim_start_matches("@group/"));
    }
    let hook = api
        .send(
            api.request(reqwest::Method::POST, &path(&target, ""))
                .json(&body),
            "adding the webhook",
        )
        .await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "add",
            "webhook": hook,
            "recommended_next_commands": next(&target),
        }));
    }
    output::success(&format!(
        "Added webhook {} to {}: {}; {}",
        hook["id"],
        target.slug(),
        events_label(&hook),
        audience_label(&hook)
    ));
    Ok(())
}

/// `oak webhook set ID --audience GROUP|--everyone`.
pub async fn set_audience(
    target: RepoTarget,
    id: i64,
    audience: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let api = target.api();
    let hook = api
        .send(
            api.request(reqwest::Method::PATCH, &path(&target, &id.to_string()))
                .json(&json!({ "audience": audience.map(|a| a.trim_start_matches("@group/")) })),
            "changing the webhook",
        )
        .await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "set",
            "webhook": hook,
            "recommended_next_commands": next(&target),
        }));
    }
    output::success(&format!("Webhook {id} {}", audience_label(&hook)));
    Ok(())
}

/// `oak webhook rm ID`.
pub async fn remove(target: RepoTarget, id: i64, json_out: bool) -> Result<()> {
    let api = target.api();
    api.send(
        api.request(reqwest::Method::DELETE, &path(&target, &id.to_string())),
        "removing the webhook",
    )
    .await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "action": "rm",
            "id": id,
            "recommended_next_commands": next(&target),
        }));
    }
    output::success(&format!("Removed webhook {id}"));
    Ok(())
}
