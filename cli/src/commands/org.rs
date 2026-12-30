//! `oak org`: organizations (`/api/orgs`), their members, audit log and
//! storage, and the org's own agents (`/api/orgs/:org/agents`).
//!
//! Who reaches which repo is decided by groups (`oak group`); this is the
//! org itself. An agent is a non-human account owned by the org. It reaches
//! what the groups it's on reach (`oak group agent add`), and its keys carry
//! a subset of `read`, `write` and `release`.

use oak_core::{OakError, Result};
use serde_json::{json, Value};

use super::api_call::{seg, str_of, Api};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

/// What `oak org` does. Mirrors the clap subcommands in `cli_args.rs`.
pub enum OrgAction {
    List,
    Show,
    Create {
        slug: String,
        description: Option<String>,
    },
    Set {
        description: String,
    },
    Members,
    Role {
        username: String,
        role: String,
    },
    Audit {
        action: Option<String>,
        limit: u32,
        before: Option<i64>,
    },
    AgentList,
    AgentCreate {
        name: String,
        display_name: Option<String>,
        repo: Option<String>,
    },
    AgentEnable {
        name: String,
        enabled: bool,
    },
    AgentDelete {
        name: String,
    },
    AgentKeys {
        name: String,
    },
    AgentKeyCreate {
        name: String,
        key_name: String,
        scopes: String,
    },
    AgentKeyRemove {
        name: String,
        id: i64,
    },
}

fn org_path(org: &str, tail: &str) -> String {
    let base = format!("orgs/{}", seg(org));
    if tail.is_empty() {
        base
    } else {
        format!("{base}/{tail}")
    }
}

fn print(json_out: bool, value: Value, human: impl FnOnce()) -> Result<()> {
    if json_out {
        let mut value = value;
        value["schema_version"] = json!(SCHEMA_VERSION);
        if value.get("recommended_next_commands").is_none() {
            value["recommended_next_commands"] = json!([]);
        }
        return output::print_json(&value);
    }
    human();
    Ok(())
}

fn day(v: &Value, key: &str) -> String {
    let t = str_of(v, key);
    t[..t.len().min(10)].to_string()
}

fn gib(bytes: i64) -> String {
    format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// Run `action` on `org` (ignored by `list` and `create`).
pub async fn run(remote: &str, org: Option<&str>, action: OrgAction, json_out: bool) -> Result<()> {
    let api = Api::new(remote);
    let need_org = || {
        org.ok_or_else(|| {
            OakError::InvalidArgument(
                "name the org with --org ORG (or run this in a checkout)".to_string(),
            )
        })
    };
    match action {
        OrgAction::List => {
            let value = api.get("orgs", "listing your orgs").await?;
            let orgs = value["organizations"].clone();
            print(json_out, json!({ "organizations": orgs }), || {
                let orgs = orgs.as_array().cloned().unwrap_or_default();
                if orgs.is_empty() {
                    output::print_line("You aren't in any org.");
                }
                for o in &orgs {
                    output::print_line(&format!(
                        "{:<24} {:<8} {}",
                        str_of(o, "slug"),
                        str_of(o, "role"),
                        str_of(o, "description")
                    ));
                }
            })
        }
        OrgAction::Show => {
            let org = need_org()?;
            let info = api.get(&org_path(org, ""), "reading the org").await?;
            // Storage is for members; leave it out when it can't be read.
            let storage = api
                .get(&org_path(org, "storage"), "reading storage")
                .await
                .ok();
            print(
                json_out,
                json!({ "organization": info, "storage": storage }),
                || {
                    output::print_line(&format!(
                        "{}{}",
                        str_of(&info, "slug"),
                        match str_of(&info, "description") {
                            "" => String::new(),
                            d => format!(": {d}"),
                        }
                    ));
                    if let Some(role) = info["role"].as_str() {
                        output::print_line(&format!("  your role  {role}"));
                    }
                    output::print_line(&format!("  created    {}", day(&info, "created_at")));
                    if let Some(s) = &storage {
                        output::print_line(&format!(
                            "  storage    {} of {} ({:.1}%)",
                            gib(s["bytes_used"].as_i64().unwrap_or(0)),
                            gib(s["quota_bytes"].as_i64().unwrap_or(0)),
                            s["percent_used"].as_f64().unwrap_or(0.0)
                        ));
                    }
                },
            )
        }
        OrgAction::Create { slug, description } => {
            let created = api
                .send(
                    api.request(reqwest::Method::POST, "orgs")
                        .json(&json!({ "slug": slug, "description": description })),
                    "creating the org",
                )
                .await?;
            let slug = str_of(&created, "slug").to_string();
            print(
                json_out,
                json!({
                    "action": "create",
                    "organization": created,
                    "recommended_next_commands": [format!("oak repo create {slug}/NAME")],
                }),
                || output::success(&format!("Created the org {slug}. You own it")),
            )
        }
        OrgAction::Set { description } => {
            let org = need_org()?;
            let info = api
                .send(
                    api.request(reqwest::Method::PATCH, &org_path(org, ""))
                        .json(&json!({ "description": description })),
                    "changing the org",
                )
                .await?;
            print(
                json_out,
                json!({ "action": "set", "organization": info }),
                || output::success(&format!("Changed {org}'s description")),
            )
        }
        OrgAction::Members => {
            let org = need_org()?;
            let value = api
                .get_all(
                    &org_path(org, "members"),
                    Some("members"),
                    "listing members",
                )
                .await?;
            let members = value["members"].clone();
            print(json_out, json!({ "org": org, "members": members }), || {
                for m in members.as_array().into_iter().flatten() {
                    output::print_line(&format!(
                        "{:<24} {}",
                        str_of(m, "username"),
                        str_of(m, "role")
                    ));
                }
            })
        }
        OrgAction::Role { username, role } => {
            let org = need_org()?;
            let username = username.trim_start_matches('@').to_string();
            api.send(
                api.request(
                    reqwest::Method::PATCH,
                    &org_path(org, &format!("members/{}", seg(&username))),
                )
                .json(&json!({ "role": role })),
                "changing the role",
            )
            .await?;
            print(
                json_out,
                json!({ "action": "role", "org": org, "username": username, "role": role }),
                || output::success(&format!("@{username} is now {role} in {org}")),
            )
        }
        OrgAction::Audit {
            action,
            limit,
            before,
        } => {
            let org = need_org()?;
            let mut query = vec![format!("limit={limit}")];
            if let Some(action) = &action {
                query.push(format!("action_prefix={}", seg(action)));
            }
            if let Some(before) = before {
                query.push(format!("before_id={before}"));
            }
            let value = api
                .get(
                    &format!("{}?{}", org_path(org, "audit"), query.join("&")),
                    "reading the audit log",
                )
                .await?;
            let events = value["events"].clone();
            let next = (value["has_more"] == true)
                .then(|| {
                    events
                        .as_array()
                        .and_then(|e| e.last())
                        .map(|e| e["id"].clone())
                })
                .flatten();
            print(
                json_out,
                json!({
                    "org": org,
                    "events": events,
                    "has_more": value["has_more"],
                    "recommended_next_commands": next.as_ref().map(|id| vec![format!(
                        "oak org audit --org {} --before {id} --json",
                        output::shell_quote(org)
                    )]).unwrap_or_default(),
                }),
                || {
                    for e in events.as_array().into_iter().flatten() {
                        output::print_line(&format!(
                            "{:<8} {}  {:<28} {:<16} {}",
                            e["id"],
                            day(e, "created_at"),
                            str_of(e, "action"),
                            e["actor_username"].as_str().unwrap_or("-"),
                            e["resource_id"].as_str().unwrap_or("")
                        ));
                    }
                    if let Some(id) = &next {
                        output::print_line(&format!("More: oak org audit --before {id}"));
                    }
                },
            )
        }
        OrgAction::AgentList => {
            let org = need_org()?;
            let agents = api
                .get_all(&org_path(org, "agents"), None, "listing agents")
                .await?;
            print(json_out, json!({ "org": org, "agents": agents }), || {
                let agents = agents.as_array().cloned().unwrap_or_default();
                if agents.is_empty() {
                    output::print_line(&format!("{org} has no agents."));
                }
                for a in &agents {
                    let groups: Vec<&str> = a["groups"]
                        .as_array()
                        .map(|g| g.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    output::print_line(&format!(
                        "{:<24} {}{}{}",
                        str_of(a, "name"),
                        if groups.is_empty() {
                            "on no group".to_string()
                        } else {
                            format!("on {}", groups.join(", "))
                        },
                        a["repo"]
                            .as_str()
                            .map(|r| format!(", only {r}"))
                            .unwrap_or_default(),
                        if a["disabled"] == true {
                            ", disabled"
                        } else {
                            ""
                        }
                    ));
                }
            })
        }
        OrgAction::AgentCreate {
            name,
            display_name,
            repo,
        } => {
            let org = need_org()?;
            let agent = api
                .send(
                    api.request(reqwest::Method::POST, &org_path(org, "agents"))
                        .json(&json!({ "name": name, "display_name": display_name, "repo": repo })),
                    "creating the agent",
                )
                .await?;
            print(
                json_out,
                json!({
                    "action": "agent_create",
                    "org": org,
                    "agent": agent,
                    "recommended_next_commands": [
                        format!("oak group agent add GROUP {} --org {}", output::shell_quote(&name), output::shell_quote(org)),
                        format!("oak org agent key-create {} KEY_NAME --org {}", output::shell_quote(&name), output::shell_quote(org)),
                    ],
                }),
                || {
                    output::success(&format!(
                        "Created the agent {name} in {org}. It reaches nothing until it's on a group: \
                         oak group agent add GROUP {name}"
                    ))
                },
            )
        }
        OrgAction::AgentEnable { name, enabled } => {
            let org = need_org()?;
            let agent = api
                .send(
                    api.request(
                        reqwest::Method::PATCH,
                        &org_path(org, &format!("agents/{}", seg(&name))),
                    )
                    .json(&json!({ "disabled": !enabled })),
                    "changing the agent",
                )
                .await?;
            print(
                json_out,
                json!({ "action": if enabled { "agent_enable" } else { "agent_disable" }, "org": org, "agent": agent }),
                || {
                    output::success(&if enabled {
                        format!("Enabled {name}: its keys work again")
                    } else {
                        format!("Disabled {name}: its keys stop working until it's enabled")
                    })
                },
            )
        }
        OrgAction::AgentDelete { name } => {
            let org = need_org()?;
            api.send(
                api.request(
                    reqwest::Method::DELETE,
                    &org_path(org, &format!("agents/{}", seg(&name))),
                ),
                "deleting the agent",
            )
            .await?;
            print(
                json_out,
                json!({ "action": "agent_delete", "org": org, "agent": name }),
                || output::success(&format!("Deleted the agent {name} and its keys")),
            )
        }
        OrgAction::AgentKeys { name } => {
            let org = need_org()?;
            let keys = api
                .get_all(
                    &org_path(org, &format!("agents/{}/keys", seg(&name))),
                    None,
                    "listing the agent's keys",
                )
                .await?;
            print(
                json_out,
                json!({ "org": org, "agent": name, "keys": keys }),
                || {
                    let keys = keys.as_array().cloned().unwrap_or_default();
                    if keys.is_empty() {
                        output::print_line(&format!("{name} has no keys."));
                    }
                    for k in &keys {
                        let scopes: Vec<&str> = k["scopes"]
                            .as_array()
                            .map(|s| s.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        output::print_line(&format!(
                            "{:<6} {:<24} {}…  {}",
                            k["id"],
                            str_of(k, "name"),
                            str_of(k, "key_prefix"),
                            scopes.join(",")
                        ));
                    }
                },
            )
        }
        OrgAction::AgentKeyCreate {
            name,
            key_name,
            scopes,
        } => {
            let org = need_org()?;
            let key = api
                .send(
                    api.request(
                        reqwest::Method::POST,
                        &org_path(org, &format!("agents/{}/keys", seg(&name))),
                    )
                    .json(&json!({ "name": key_name, "scopes": scopes })),
                    "creating the agent's key",
                )
                .await?;
            if json_out {
                return print(
                    true,
                    json!({ "action": "agent_key_create", "org": org, "agent": name, "key": key }),
                    || {},
                );
            }
            // Narration on stderr: stdout is the secret alone.
            output::diagnostic(&format!(
                "Made key {key_name} for {name} ({scopes}). This is the only time it is shown:"
            ));
            output::print_line(str_of(&key, "key"));
            Ok(())
        }
        OrgAction::AgentKeyRemove { name, id } => {
            let org = need_org()?;
            api.send(
                api.request(
                    reqwest::Method::DELETE,
                    &org_path(org, &format!("agents/{}/keys/{id}", seg(&name))),
                ),
                "revoking the agent's key",
            )
            .await?;
            print(
                json_out,
                json!({ "action": "agent_key_rm", "org": org, "agent": name, "id": id }),
                || output::success(&format!("Revoked key {id} of {name}")),
            )
        }
    }
}
