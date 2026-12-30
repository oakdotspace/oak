//! `oak whoami` — print the username for a server.
//!
//! With `OAK_API_KEY` set, that key is the credential every command sends,
//! so the server is asked whose it is (`GET /api/whoami`). Otherwise the
//! stored login for `--remote` in `~/.config/oak/credentials` answers,
//! without a request. Prints just the username on stdout (so it's
//! scriptable). Exits non-zero when there's no credential for that server.

use oak_core::crypt::keylist::display_fingerprint;
use oak_core::{OakError, Result};

use crate::output;

use super::auth_status::KeyGrant;
use super::credentials::get_username_for_server;

pub async fn run(remote: &str, json: bool) -> Result<()> {
    let remote = remote.trim_end_matches('/').to_string();
    let env_key = std::env::var("OAK_API_KEY")
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty());
    let (username, grant) = match env_key {
        Some(key) => {
            let who = server_identity(&remote, &key).await?;
            (Some(who.username), who.grant)
        }
        None => (get_username_for_server(&remote), None),
    };
    // This machine's device identity, when it has one.
    let device = crate::crypt_state::device()
        .ok()
        .flatten()
        .map(|device| device.public().clone());
    match username {
        Some(username) if json => {
            let mut receipt = serde_json::json!({
                "schema_version": 1,
                "kind": "whoami",
                "remote": crate::http::redact_url_userinfo(&remote),
                "username": username,
                "device": device.map(|device| serde_json::json!({
                    "name": device.name,
                    "fingerprint": device.fingerprint(),
                })),
            });
            if let Some(grant) = grant {
                receipt["grant"] = serde_json::json!(grant);
            }
            output::print_json(&receipt)
        }
        Some(username) => {
            output::info(&username);
            // Not on stdout, which is the username alone for scripts.
            if let Some(grant) = grant {
                output::diagnostic(&grant.describe());
            }
            if let Some(device) = device {
                output::diagnostic(&format!(
                    "device {} ({})",
                    display_fingerprint(&device.fingerprint()),
                    device.name
                ));
            }
            Ok(())
        }
        None => Err(OakError::NotLoggedIn { remote }),
    }
}

#[derive(serde::Deserialize)]
struct Whoami {
    username: String,
    #[serde(default)]
    grant: Option<KeyGrant>,
}

/// Who the server resolves `key` to, and what the key is limited to.
async fn server_identity(remote: &str, key: &str) -> Result<Whoami> {
    let timeout = crate::http::read_only_probe_timeout();
    let response = crate::http::api_client()
        .get(format!("{remote}/api/whoami"))
        .timeout(timeout)
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .map_err(|error| {
            OakError::Http(format!(
                "could not reach {}: {}",
                crate::http::redact_url_userinfo(remote),
                crate::http::transport_failure_reason(&error, timeout)
            ))
        })?;
    let status = response.status().as_u16();
    match status {
        200 => response
            .json::<Whoami>()
            .await
            .map_err(|_| OakError::Server("the server's identity reply was unreadable".into())),
        401 | 403 => Err(OakError::AuthRequired {
            remote: remote.to_string(),
            status,
        }),
        _ => Err(OakError::Server(format!(
            "unexpected HTTP {status} from the identity endpoint"
        ))),
    }
}
