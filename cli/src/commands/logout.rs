//! `oak logout` — end the login for a server.
//!
//! Removes the server's entry from `~/.config/oak/credentials` (other
//! servers' logins stay) and the key this checkout stored for it, then ends
//! the login on the server, so copies of the token in older clones stop
//! working too. API keys are never revoked here. Logging out of a server you
//! aren't logged in to is a no-op, not an error.

use std::path::Path;

use oak_core::Result;

use crate::output;

use super::credentials;

pub async fn run(cwd: &Path, remote: &str) -> Result<()> {
    let remote = remote.trim_end_matches('/').to_string();

    let login = credentials::stored_login(&remote)?;
    let logged_in = credentials::remove_credential(&remote)?;
    let checkout_key = match crate::resolve::resolve(cwd).and_then(|ctx| ctx.open()) {
        Ok(repo) => credentials::forget_repository_key(repo.as_ref(), &remote)?,
        Err(_) => None,
    };

    if logged_in || checkout_key.is_some() {
        output::success(&format!("Logged out of {remote}"));
    } else {
        output::info(&format!("Not logged in to {remote}"));
    }

    let mut tokens: Vec<String> = login
        .into_iter()
        .chain(checkout_key)
        .map(|token| token.trim().to_string())
        .filter(|token| credentials::is_login_token(token))
        .collect();
    tokens.dedup();
    for token in &tokens {
        if let Err(reason) = end_session(&remote, token).await {
            output::warning(&format!(
                "The login was removed from this machine, but {remote} couldn't end it ({reason}). Any other copy of it, such as in an older clone, works until it expires."
            ));
            break;
        }
    }
    if credentials::environment_key().is_some() {
        output::warning("OAK_API_KEY is still set, so commands keep using that key");
    }
    Ok(())
}

/// Sign the session out the way the web app's Log out does.
async fn end_session(remote: &str, token: &str) -> std::result::Result<(), String> {
    let timeout = crate::http::read_only_probe_timeout();
    let status = crate::http::api_client()
        .post(format!("{remote}/logout"))
        .header("cookie", format!("oak_token={token}"))
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| crate::http::transport_failure_reason(&error, timeout))?
        .status();
    // The page answers by sending a browser home. Any other redirect is a
    // server that has moved.
    if status.is_success() || status == reqwest::StatusCode::SEE_OTHER {
        Ok(())
    } else {
        Err(format!("HTTP {status}"))
    }
}
