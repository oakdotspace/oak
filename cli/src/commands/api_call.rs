//! One small client for the server's JSON API, shared by the commands that
//! manage things on the server: path rules, repos, webhooks, API keys, orgs
//! and their agents.
//!
//! Every request carries the caller's own credential. A 401 becomes
//! [`OakError::AuthRequired`]; any other failure becomes the server's
//! `error` message, or the HTTP status when it sent none.

use std::time::Duration;

use oak_core::{OakError, Result};
use serde_json::Value;

use crate::http::bounded_body;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A server and the credential to use on it.
#[derive(Clone)]
pub struct Api {
    pub remote: String,
    token: Option<String>,
}

impl Api {
    /// `remote` with the credential stored for it (or `OAK_API_KEY`).
    pub fn new(remote: &str) -> Self {
        let remote = remote.trim_end_matches('/').to_string();
        Self {
            token: super::credentials::effective_token(&remote),
            remote,
        }
    }

    pub(crate) fn with_token(remote: &str, token: Option<String>) -> Self {
        Self {
            remote: remote.trim_end_matches('/').to_string(),
            token,
        }
    }

    /// `path` is everything after `/api/`, already encoded.
    pub fn url(&self, path: &str) -> String {
        format!("{}/api/{}", self.remote, path.trim_start_matches('/'))
    }

    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let req = crate::http::api_client()
            .request(method, self.url(path))
            .timeout(REQUEST_TIMEOUT);
        match &self.token {
            Some(token) => req.header("authorization", format!("Bearer {token}")),
            None => req,
        }
    }

    /// Send `req` and return its JSON body (`Null` when it had none).
    /// `what` names the request in errors, like "creating the webhook".
    pub async fn send(&self, req: reqwest::RequestBuilder, what: &str) -> Result<Value> {
        let response = req
            .send()
            .await
            .map_err(|e| OakError::Http(format!("{what}: {e}")))?;
        let status = response.status();
        let body = bounded_body(response).await?;
        if !status.is_success() {
            return Err(self.error(status, &body, what));
        }
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&body)
            .map_err(|e| OakError::Server(format!("{what}: unreadable response: {e}")))
    }

    pub async fn get(&self, path: &str, what: &str) -> Result<Value> {
        self.send(self.request(reqwest::Method::GET, path), what)
            .await
    }

    fn error(&self, status: reqwest::StatusCode, body: &[u8], what: &str) -> OakError {
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return OakError::AuthRequired {
                remote: self.remote.clone(),
                status: status.as_u16(),
            };
        }
        let message = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
        match message {
            // The server read the request and says what is wrong with it.
            Some(message) if status.is_client_error() => {
                OakError::Refused(format!("{what}: {message}"))
            }
            Some(message) => OakError::Server(format!("{what}: {message}")),
            None => OakError::Server(format!("{what}: HTTP {status}")),
        }
    }
}

/// One path segment, percent-encoded.
pub fn seg(value: &str) -> String {
    oak_core::urlencoding::encode(value).into_owned()
}

/// Ask before something that can't be undone. Without a terminal (or with
/// `--json`) the caller must have passed `--yes`; this refuses instead of
/// blocking on a prompt.
pub fn confirm(prompt: &str, yes: bool, json: bool, refusal: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if json || !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return Err(OakError::InvalidArgument(format!("{refusal}; pass --yes")));
    }
    Ok(dialoguer::Confirm::new()
        .with_prompt(prompt)
        .default(false)
        .interact()
        .unwrap_or(false))
}

/// A secret read from a file, or from stdin with `-`, without its trailing
/// newline. Secrets never go on the command line, where `ps` and shell
/// history keep them.
pub fn read_secret_file(path: &str, what: &str) -> Result<String> {
    let raw = if path == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
            .map_err(|e| OakError::InvalidArgument(format!("reading {what} from stdin: {e}")))?;
        s
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| OakError::InvalidArgument(format!("reading {what} from {path}: {e}")))?
    };
    let secret = raw.trim_end_matches(['\r', '\n']).to_string();
    if secret.is_empty() {
        return Err(OakError::InvalidArgument(format!("{what} is empty")));
    }
    Ok(secret)
}

/// A string field of `v`, or `""`.
pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
