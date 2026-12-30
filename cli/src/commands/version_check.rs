//! Once-a-day "a new version is available" check.
//!
//! This runs opportunistically after a successful command (see `main`). It is
//! deliberately best-effort: any failure — no network, server down, malformed
//! state file — is swallowed so it can never break or slow down the command the
//! user actually ran. The network request is only made at most once per
//! [`CHECK_INTERVAL_SECS`]; in between, the cached timestamp short-circuits it.
//!
//! There is one release line: the check compares this binary's version with
//! `/api/releases/latest` and only prints a notice; `oak upgrade` installs.
//!
//! Set `OAK_NO_UPDATE_CHECK` to disable it. `oak environment --json` reports
//! the effective state.

use std::cell::LazyCell;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;

use crate::commands::upgrade::{fetch_latest_version, is_newer_version};
use crate::output::colors;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long to wait between network checks (24 hours).
pub(crate) const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Network timeout for the check (it runs synchronously after the command).
pub(crate) const TIMEOUT_SECS: u64 = 2;

/// Persisted state at `~/.config/oak/version_check`. `last_check` is a Unix timestamp
/// (seconds) of the last *attempt* — written even when the attempt failed, so a
/// flaky or offline server doesn't trigger a network hit on every command.
#[derive(Serialize, Deserialize, Default)]
struct State {
    last_check: u64,
    /// Latest version the last successful check saw, if any.
    latest_known: Option<String>,
}

fn state_path() -> Option<PathBuf> {
    crate::config_dir::file("version_check")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_state(path: &PathBuf) -> Option<State> {
    let contents = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&contents).ok()
}

fn save_state(path: &PathBuf, state: &State) {
    if let Some(parent) = path.parent() {
        if crate::config_dir::ensure_dir(parent).is_err() {
            return;
        }
    }
    if let Ok(json) = serde_json::to_string(state) {
        let _ = std::fs::write(path, json);
    }
}

/// Ask oak.space for the latest release. Short timeout; returns `None`
/// on any error or if nothing is released. Shares the lookup with
/// `oak upgrade` (see [`fetch_latest_version`]) so the daily notifier and the
/// upgrade command always agree on "latest".
async fn fetch_latest() -> Option<String> {
    crate::http::ensure_crypto_provider();
    let client = reqwest::Client::builder()
        .user_agent(crate::http::USER_AGENT)
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .build()
        .ok()?;
    fetch_latest_version(&client).await.ok().flatten()
}

/// Print the upgrade prompt to stderr (never stdout, so piped command output
/// like `oak hash` stays clean).
fn notify(headline: &str, current: &str, latest: &str) {
    // This prints to stderr, so gate the colors on stderr's decision (the
    // `Display` impl on `Color` gates on stdout's).
    let bold = colors::BOLD.for_stderr();
    let dim = colors::DIM.for_stderr();
    let green = colors::GREEN.for_stderr();
    let yellow = colors::YELLOW.for_stderr();
    let reset = colors::RESET.for_stderr();
    eprintln!();
    crate::output::diagnostic(&format!(
        "{yellow}{bold}{headline}:{reset} \
         {dim}{current}{reset} → {green}{bold}{latest}{reset}"
    ));
    eprintln!("Run {bold}oak upgrade{reset} to update.");
}

/// Check for a newer version at most once per day and, if one exists, prompt
/// the user to run `oak upgrade`. Best-effort: silent on any failure. `rt` is
/// started only when there is a request to make: that is a thread per core.
pub fn maybe_notify(rt: &LazyCell<Runtime>) {
    if std::env::var_os("OAK_NO_UPDATE_CHECK").is_some() {
        return;
    }

    let current = format!("v{VERSION}");
    if let Some(latest) = check(rt).filter(|latest| is_newer_version(&current, latest)) {
        notify("A new version of oak is available", &current, &latest);
    }
}

/// The same check without the notice, for `oak status --json`, whose next
/// run reports it (see [`available`]).
pub fn refresh(rt: &LazyCell<Runtime>) {
    if std::env::var_os("OAK_NO_UPDATE_CHECK").is_none() {
        check(rt);
    }
}

/// A newer release, in `oak status --json`.
#[derive(Debug, Serialize)]
pub struct UpdateJson {
    pub current: String,
    pub latest: String,
    pub command: &'static str,
}

/// The newer release the last check found, if any. Never asks the server.
pub fn available() -> Option<UpdateJson> {
    if std::env::var_os("OAK_NO_UPDATE_CHECK").is_some() {
        return None;
    }
    newer(load_state(&state_path()?)?, format!("v{VERSION}"))
}

fn newer(state: State, current: String) -> Option<UpdateJson> {
    let latest = state
        .latest_known
        .filter(|latest| is_newer_version(&current, latest))?;
    Some(UpdateJson {
        current,
        latest,
        command: "oak upgrade",
    })
}

/// The latest release, asked for at most once a day. `None` between checks
/// and when the server couldn't say.
fn check(rt: &LazyCell<Runtime>) -> Option<String> {
    let path = state_path()?;
    let now = now_secs();

    // Within the check window: don't touch the network.
    let before = load_state(&path).unwrap_or_default();
    if now.saturating_sub(before.last_check) < CHECK_INTERVAL_SECS {
        return None;
    }

    let latest = rt.block_on(fetch_latest());

    // Record the attempt regardless of outcome so we don't re-check until the
    // window elapses again.
    save_state(
        &path,
        &State {
            last_check: now,
            latest_known: latest.clone().or(before.latest_known),
        },
    );
    latest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_runtime_is_started_when_there_is_nothing_to_ask() {
        std::env::set_var("OAK_NO_UPDATE_CHECK", "1");
        let rt: LazyCell<Runtime> = LazyCell::new(|| panic!("started a runtime"));
        maybe_notify(&rt);
        refresh(&rt);
        assert!(available().is_none());
    }

    #[test]
    fn only_a_newer_release_is_reported() {
        let seen = |latest: Option<&str>| {
            let state = State {
                last_check: 0,
                latest_known: latest.map(str::to_string),
            };
            newer(state, "v0.140.0".to_string()).map(|update| update.latest)
        };
        assert_eq!(seen(Some("v0.141.0")).as_deref(), Some("v0.141.0"));
        assert_eq!(seen(Some("v0.140.0")), None);
        assert_eq!(seen(Some("v0.139.0")), None);
        assert_eq!(seen(None), None);
    }
}
