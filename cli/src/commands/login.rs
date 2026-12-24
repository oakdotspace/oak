//! `oak login` — browser-based device authorization.
//!
//! Two flows share a single web endpoint at `/cli-auth`:
//!
//! - **Loopback** (default): bind a one-shot HTTP listener on a free
//!   loopback port, open the user's browser at
//!   `{remote}/cli-auth?callback=…&state=…`, wait for the 302 back with
//!   `?token=…&username=…&state=…`, validate the state, save the credential.
//! - **Manual paste fallback**: if `system_open::that` errors (typical on a
//!   headless VM / SSH session / container with no browser launcher), drop
//!   the loopback listener and print the bare `{remote}/cli-auth` URL.
//!   The user opens it on any other device, authorizes, and the web shows
//!   a one-time `username:token` code to paste back into this prompt.
//!
//! `OAK_BROWSER`, when set, names the command that opens the URL (run as
//! `$OAK_BROWSER <url>`, split on whitespace) instead of the system opener;
//! a command that fails counts as "no browser" and takes the manual path.
//!
//! There's no username/password prompt anymore — the browser owns the
//! authentication step (password, GitHub OAuth, MFA, whatever the web
//! supports). The CLI just trades a one-time loopback callback (or a
//! manual paste) for an API token.

use std::io::{BufRead, IsTerminal};
use std::time::Duration;

use oak_core::{OakError, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::output;

use super::credentials::{save_credential, Credential};

/// Hard upper bound on how long we'll wait for the browser callback before
/// giving up. Long enough for a user to read the page, click through, and
/// even sign in from scratch — short enough that a stranded CLI eventually
/// dies on its own.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

pub fn run(remote: &str) -> Result<()> {
    let remote = remote.trim_end_matches('/').to_string();

    let rt = tokio::runtime::Runtime::new().map_err(|e| OakError::Io(std::io::Error::other(e)))?;
    rt.block_on(login_and_save(&remote))?;
    Ok(())
}

/// Run the browser login flow for `remote`, persist the credential, and
/// report success. Returns the logged-in username. Callers already inside a
/// tokio runtime (e.g. the interactive push flow) use this directly instead
/// of [`run`], which spins up its own runtime and would panic if nested.
pub async fn login_and_save(remote: &str) -> Result<String> {
    let remote = remote.trim_end_matches('/').to_string();
    let (token, username) = run_browser_login(&remote).await?;

    save_credential(Credential {
        server: remote.clone(),
        token,
        username: username.clone(),
    })?;

    output::success(&format!("Logged in as '{username}' on {remote}"));
    Ok(username)
}

async fn run_browser_login(remote: &str) -> Result<(String, String)> {
    // Bind first so we have a real port to put in the URL we ship to the
    // browser. 127.0.0.1 (not 0.0.0.0) — we don't want anything off this
    // machine reaching the listener while it's open.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| OakError::Io(std::io::Error::other(format!("bind loopback: {e}"))))?;
    let port = listener
        .local_addr()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))?
        .port();

    let csrf = uuid::Uuid::new_v4().simple().to_string();
    let callback = format!("http://127.0.0.1:{port}");
    let url = format!(
        "{remote}/cli-auth?callback={cb}&state={st}",
        cb = oak_core::urlencoding::encode(&callback),
        st = oak_core::urlencoding::encode(&csrf),
    );

    output::info(&format!("Opening browser to authorize this device: {url}"));
    if let Err(e) = open_browser(&url) {
        // Headless box: drop the loopback listener and fall through to a
        // manual paste flow. We tear down the listener explicitly so the
        // port doesn't linger while the user is off authorizing on
        // another device.
        drop(listener);
        output::warning(&format!(
            "Could not open a browser on this machine ({e}). Switching to manual mode."
        ));
        return run_manual_login(remote);
    }
    output::info("Waiting for browser authorization (Ctrl-C to cancel)…");
    if !std::io::stdin().is_terminal() {
        output::info(&needs_a_person(remote));
    }

    let accept = listener.accept();
    let (stream, _addr) = tokio::time::timeout(CALLBACK_TIMEOUT, accept)
        .await
        .map_err(|_| {
            OakError::Server(format!(
                "Timed out waiting for browser authorization. Re-run `oak login` to try again. {}",
                needs_a_person(remote)
            ))
        })?
        .map_err(|e| OakError::Io(std::io::Error::other(format!("accept: {e}"))))?;

    handle_callback(stream, &csrf, remote).await
}

/// Who has to act, and what to do when nobody can.
fn needs_a_person(remote: &str) -> String {
    format!(
        "A person has to approve this in the browser. Without one, set OAK_API_KEY to an API key, made at {remote}/settings#api-keys or with `oak auth key create NAME` on a machine that is logged in."
    )
}

/// Open `url` with `$OAK_BROWSER` when set, else the system default browser.
/// Like the system opener, the command should return once it has handed the
/// URL off; a non-zero exit is an error.
fn open_browser(url: &str) -> std::io::Result<()> {
    let browser = std::env::var("OAK_BROWSER").unwrap_or_default();
    let mut words = browser.split_whitespace();
    let Some(program) = words.next() else {
        return crate::system_open::that(url);
    };
    let status = crate::programs::command(program)
        .args(words)
        .arg(url)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "OAK_BROWSER `{browser}` exited with {status}"
        )))
    }
}

/// Headless fallback: print the bare /cli-auth URL, ask the user to open
/// it on any browser, and read the `username:token` code they paste back.
fn run_manual_login(remote: &str) -> Result<(String, String)> {
    let url = format!("{remote}/cli-auth");
    output::info(&format!("Open this URL on any device and sign in: {url}"));

    output::print_raw("Paste the code shown in the browser: ");

    let stdin = std::io::stdin();
    let mut line = String::new();
    stdin
        .lock()
        .read_line(&mut line)
        .map_err(|e| OakError::Io(std::io::Error::other(format!("read code: {e}"))))?;
    let raw = line.trim();
    if raw.is_empty() {
        return Err(OakError::Server(format!(
            "No code was pasted. Re-run `oak login` to try again. {}",
            needs_a_person(remote)
        )));
    }

    let (username, token) = raw.split_once(':').ok_or_else(|| {
        OakError::Server(
            "Code wasn't in `username:token` form. Copy the whole code shown in the browser."
                .to_string(),
        )
    })?;
    let username = username.trim();
    let token = token.trim();
    if username.is_empty() || token.is_empty() {
        return Err(OakError::Server(
            "Code was malformed (empty username or token). Re-run `oak login`.".to_string(),
        ));
    }
    Ok((token.to_string(), username.to_string()))
}

/// Read the single inbound GET request, parse `token`/`username`/`state` out
/// of its query string, send the browser on to the server's "signed in"
/// page (or write a plain one), and return the credentials.
async fn handle_callback(
    mut stream: tokio::net::TcpStream,
    expected_state: &str,
    remote: &str,
) -> Result<(String, String)> {
    // Read just enough bytes to capture the request line + headers. Modern
    // browsers send a GET with no body for a 302 follow-up, so we don't need
    // a full HTTP parser — bound the read so a malicious client can't pin us.
    let mut buf = [0u8; 4096];
    let n = stream
        .read(&mut buf)
        .await
        .map_err(|e| OakError::Io(std::io::Error::other(format!("read callback: {e}"))))?;
    let raw = String::from_utf8_lossy(&buf[..n]);

    // Request line is the first whitespace-separated token after the verb:
    //   GET /?token=…&username=…&state=… HTTP/1.1
    let request_line = raw.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let _method = parts.next();
    let path = parts.next().unwrap_or("");

    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");

    let (mut token, mut username, mut state, mut error, mut done) = (
        None::<String>,
        None::<String>,
        None::<String>,
        None::<String>,
        false,
    );
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let decoded = oak_core::urlencoding::decode(v)
            .map(|c| c.into_owned())
            .ok();
        match k {
            "token" => token = decoded,
            "username" => username = decoded,
            "state" => state = decoded,
            "error" => error = decoded,
            "done" => done = v == "1",
            _ => {}
        }
    }

    if error.as_deref() == Some("cancelled") {
        let _ = respond(
            &mut stream,
            &page("Login cancelled", "You can close this tab."),
        )
        .await;
        return Err(OakError::LoginCancelled {
            remote: remote.to_string(),
        });
    }
    if let Some(err) = error.as_deref() {
        let _ = respond(&mut stream, &fail_page()).await;
        return Err(OakError::Server(format!(
            "Authorization failed in browser: {err}"
        )));
    }

    let state = state.ok_or_else(|| {
        OakError::Server("Callback was missing the state token. Re-run `oak login`.".to_string())
    })?;
    if state != expected_state {
        let _ = respond(&mut stream, &fail_page()).await;
        return Err(OakError::Server(
            "Callback state did not match. Re-run `oak login`.".to_string(),
        ));
    }

    let token = token.ok_or_else(|| {
        OakError::Server("Callback was missing the token. Re-run `oak login`.".to_string())
    })?;
    let username = username.ok_or_else(|| {
        OakError::Server("Callback was missing the username. Re-run `oak login`.".to_string())
    })?;

    // A server that sends `done=1` has a page of its own to finish on, in
    // its own look; send the browser there. Older servers get the plain
    // page below.
    let _ = if done {
        redirect(&mut stream, &format!("{remote}/cli-auth/done")).await
    } else {
        respond(&mut stream, &ok_page(&username)).await
    };
    Ok((token, username))
}

async fn redirect(stream: &mut tokio::net::TcpStream, location: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

async fn respond(stream: &mut tokio::net::TcpStream, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        len = body.len(),
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

// The pages this listener writes itself: only when the server is too old to
// have `/cli-auth/done`, or when the callback is refused. Plain on purpose,
// in the system's fonts, with nothing loaded from anywhere.

const PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{{title}} · Oak</title>
<style>
:root{color-scheme:light dark}
body{margin:0;padding:clamp(1rem,9vh,5.5rem) 1.5rem;font:15px/1.6 system-ui,sans-serif;text-align:center}
h1{margin:0 0 .5rem;font-size:18px;font-weight:500}
p{margin:0;opacity:.7}
code{font-family:ui-monospace,monospace}
</style></head>
<body><h1>{{title}}</h1><p>{{note}}</p></body></html>"##;

fn page(title: &str, note: &str) -> String {
    PAGE.replace("{{title}}", title).replace("{{note}}", note)
}

/// The page for a finished login, naming the account it signed in to.
fn ok_page(username: &str) -> String {
    page(
        &format!("Signed in to the Oak CLI as {}", escape_html(username)),
        "You can close this tab.",
    )
}

fn fail_page() -> String {
    page(
        "Sign in failed",
        "Run <code>oak login</code> again in your terminal.",
    )
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn ok_page_names_the_account_escaped() {
        let html = ok_page("<b>zach</b>");
        assert!(html.contains("as &lt;b&gt;zach&lt;/b&gt;"));
        assert!(!html.contains("{{"));
    }

    #[tokio::test]
    async fn cancelling_in_the_browser_is_said_plainly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut browser = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        browser
            .write_all(b"GET /?error=cancelled&state=s HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let error = handle_callback(stream, "s", "http://127.0.0.1:1")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Login cancelled in the browser");
        let mut answer = String::new();
        browser.read_to_string(&mut answer).await.unwrap();
        assert!(answer.contains("Login cancelled"), "{answer}");
    }

    #[test]
    fn pages_load_nothing_from_elsewhere() {
        for html in [ok_page("zach"), fail_page()] {
            assert!(!html.contains("http"), "{html}");
            assert!(!html.contains("<script"), "{html}");
        }
    }
}
