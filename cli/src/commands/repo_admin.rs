//! `oak repo create|delete|archive|unarchive|transfer|access`: a repository's
//! life on the server, through `/api/repos` and `/api/:owner/:name/...`.

use oak_core::{OakError, Result};
use serde_json::{json, Value};

use super::access::RepoTarget;
use super::api_call::{seg, str_of, Api};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;

/// `OWNER/NAME`, checked.
pub fn split_spec(spec: &str) -> Result<(String, String)> {
    spec.trim()
        .split_once('/')
        .filter(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/'))
        .map(|(o, n)| (o.to_string(), n.to_string()))
        .ok_or_else(|| OakError::InvalidArgument(format!("expected OWNER/NAME, got {spec:?}")))
}

async fn my_username(api: &Api) -> Result<String> {
    let me = api.get("whoami", "asking who you are").await?;
    let name = str_of(&me, "username");
    if name.is_empty() {
        return Err(OakError::AuthRequired {
            remote: api.remote.clone(),
            status: 401,
        });
    }
    Ok(name.to_string())
}

fn done(json_out: bool, value: Value, human: &str) -> Result<()> {
    if json_out {
        return output::print_json(&value);
    }
    output::success(human);
    Ok(())
}

/// `oak repo create OWNER/NAME`.
pub async fn create(
    remote: &str,
    spec: &str,
    public: bool,
    description: Option<&str>,
    folder: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let (owner, name) = split_spec(spec)?;
    let folder = folder
        .map(|value| split_folder(value, &owner))
        .transpose()?;
    let api = Api::new(remote);
    let mine = my_username(&api).await?;
    let mut body = json!({ "name": name, "is_public": public });
    if !owner.eq_ignore_ascii_case(&mine) {
        body["organization_slug"] = json!(owner);
    }
    if let Some(description) = description {
        body["description"] = json!(description);
    }
    if let Some((repo, path)) = &folder {
        body["folder"] = json!({ "repo": repo, "path": path });
    }
    let created = api
        .send(
            api.request(reqwest::Method::POST, "repos").json(&body),
            "creating the repository",
        )
        .await?;
    let slug = format!("{owner}/{name}");
    done(
        json_out,
        json!({
            "schema_version": SCHEMA_VERSION,
            "action": "create",
            "repo": slug,
            "is_public": created["is_public"],
            "folder": folder
                .as_ref()
                .map(|(repo, path)| json!({ "repo": format!("{owner}/{repo}"), "path": path })),
            "web_url": format!("{}/{slug}", api.remote),
            "recommended_next_commands": [format!("oak clone {}", output::shell_quote(&slug))],
        }),
        &format!(
            "Created {slug} ({}{}). Clone it with `oak clone {slug}`",
            if public { "public" } else { "private" },
            folder
                .as_ref()
                .map(|(repo, path)| format!(", {path} of {owner}/{repo}"))
                .unwrap_or_default(),
        ),
    )
}

/// `--folder REPO:PATH`, where REPO may carry the new repo's own owner.
fn split_folder<'a>(value: &'a str, owner: &str) -> Result<(&'a str, &'a str)> {
    let bad = || {
        OakError::InvalidArgument(format!(
            "--folder is REPO:PATH, like company:libs/ui, not '{value}'"
        ))
    };
    let (repo, path) = value.split_once(':').ok_or_else(bad)?;
    let repo = match repo.split_once('/') {
        Some((of, repo)) if of.eq_ignore_ascii_case(owner) => repo,
        Some(_) => {
            return Err(OakError::InvalidArgument(format!(
                "A folder can only be its own repo in the organization that has it, and that \
                 isn't {owner}"
            )))
        }
        None => repo,
    };
    let path = path.trim_matches('/');
    if repo.is_empty() || path.is_empty() {
        return Err(bad());
    }
    Ok((repo, path))
}

/// `oak repo delete OWNER/NAME`.
pub async fn delete(target: RepoTarget, json_out: bool) -> Result<()> {
    let api = target.api();
    let value = api
        .send(
            api.request(
                reqwest::Method::DELETE,
                &format!("{}/{}", seg(&target.owner), seg(&target.repo)),
            ),
            "deleting the repository",
        )
        .await?;
    let message = str_of(&value, "message").to_string();
    done(
        json_out,
        json!({
            "schema_version": SCHEMA_VERSION,
            "action": "delete",
            "repo": target.slug(),
            "message": message,
            "recommended_next_commands": Vec::<String>::new(),
        }),
        &if message.is_empty() {
            format!("Deleted {}", target.slug())
        } else {
            format!("Deleted {}. {message}", target.slug())
        },
    )
}

/// `oak repo archive` / `oak repo unarchive`.
pub async fn set_archived(target: RepoTarget, archived: bool, json_out: bool) -> Result<()> {
    let api = target.api();
    let verb = if archived { "archive" } else { "unarchive" };
    api.send(
        api.request(
            reqwest::Method::POST,
            &format!("{}/{}/{verb}", seg(&target.owner), seg(&target.repo)),
        ),
        &format!("{verb} {}", target.slug()),
    )
    .await?;
    done(
        json_out,
        json!({
            "schema_version": SCHEMA_VERSION,
            "action": verb,
            "repo": target.slug(),
            "archived": archived,
            "recommended_next_commands": Vec::<String>::new(),
        }),
        &if archived {
            format!("Archived {}: it is read-only now", target.slug())
        } else {
            format!("Unarchived {}: it takes pushes again", target.slug())
        },
    )
}

/// `oak repo transfer NEW_OWNER`: give the repo to an org, or to yourself.
pub async fn transfer(target: RepoTarget, to: &str, json_out: bool) -> Result<()> {
    let api = target.api();
    let to = to.trim().trim_start_matches('@');
    let mine = my_username(&api).await?;
    let body = if to.eq_ignore_ascii_case(&mine) {
        json!({ "to_user": mine })
    } else {
        json!({ "to_organization": to })
    };
    api.send(
        api.request(
            reqwest::Method::POST,
            &format!("{}/{}/transfer", seg(&target.owner), seg(&target.repo)),
        )
        .json(&body),
        "transferring the repository",
    )
    .await?;
    let new_slug = format!("{to}/{}", target.repo);
    done(
        json_out,
        json!({
            "schema_version": SCHEMA_VERSION,
            "action": "transfer",
            "from": target.slug(),
            "repo": new_slug,
            "recommended_next_commands": Vec::<String>::new(),
        }),
        &format!("Transferred {} to {new_slug}", target.slug()),
    )
}

/// `oak repo access`: every grant on the repo.
pub async fn access_list(target: RepoTarget, json_out: bool) -> Result<()> {
    let api = target.api();
    let value = api
        .get_all(
            &format!("{}/{}/access", seg(&target.owner), seg(&target.repo)),
            Some("grants"),
            "reading the repository's access",
        )
        .await?;
    if json_out {
        return output::print_json(&json!({
            "schema_version": SCHEMA_VERSION,
            "repo": target.slug(),
            "is_public": value["is_public"],
            "grants": value["grants"],
            "recommended_next_commands": [format!(
                "oak access --repo {} --json",
                output::shell_quote(&target.slug())
            )],
        }));
    }
    let grants = value["grants"].as_array().cloned().unwrap_or_default();
    output::print_line(&format!(
        "{} is {}. Org owners and admins can always read and write it.",
        target.slug(),
        if value["is_public"] == true {
            "public"
        } else {
            "private"
        }
    ));
    for grant in &grants {
        let who = match grant["group"].as_str() {
            Some(group) => format!("@group/{group}"),
            None => format!("@{}", str_of(grant, "user")),
        };
        output::print_line(&format!("  {who:<32} {}", str_of(grant, "role")));
    }
    Ok(())
}

/// `oak repo access grant USER ROLE` / `oak repo access revoke USER`.
pub async fn access_user(
    target: RepoTarget,
    user: &str,
    role: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let api = target.api();
    let user = user.trim().trim_start_matches('@');
    let path = format!(
        "{}/{}/access/users/{}",
        seg(&target.owner),
        seg(&target.repo),
        seg(user)
    );
    let (req, what) = match role {
        Some(role) => (
            api.request(reqwest::Method::PUT, &path)
                .json(&json!({ "role": role })),
            "granting access",
        ),
        None => (
            api.request(reqwest::Method::DELETE, &path),
            "revoking access",
        ),
    };
    api.send(req, what).await?;
    done(
        json_out,
        json!({
            "schema_version": SCHEMA_VERSION,
            "action": if role.is_some() { "grant" } else { "revoke" },
            "repo": target.slug(),
            "user": user,
            "role": role,
            "recommended_next_commands": [format!(
                "oak repo access --repo {} --json",
                output::shell_quote(&target.slug())
            )],
        }),
        &match role {
            Some(role) => format!("@{user} is a {role} of {}", target.slug()),
            None => format!("@{user} no longer has their own grant on {}", target.slug()),
        },
    )
}
