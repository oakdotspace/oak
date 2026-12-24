//! A checkout's repository API key is only valid for the origin that issued
//! it. Every command family that can be pointed at another server
//! (`OAK_REMOTE`, `-r/--remote`, a persisted `push -r`, a cross-origin
//! redirect) must reach that other
//! server without an `Authorization` header carrying this checkout's key,
//! while the issuing origin keeps authenticating.
//!
//! Each test runs the real binary in an isolated HOME with a blank
//! `OAK_API_KEY`, against wiremock servers that answer everything with a
//! non-success status; commands are expected to fail, the assertions are
//! about what the servers received.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use oak_core::{MetadataKey, Repository, SqliteRepository};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const REPO_TOKEN: &str = "repo-key-SECRET-issued-by-origin-a";
const ACCOUNT_TOKEN_A: &str = "account-token-for-origin-a";
const ACCOUNT_TOKEN_B: &str = "account-token-for-origin-b";

struct Fixture {
    home: tempfile::TempDir,
    checkout: PathBuf,
}

impl Fixture {
    fn db(&self) -> SqliteRepository {
        SqliteRepository::open(&self.checkout.join(".oak/oak.db")).unwrap()
    }

    /// `args` with `@branch` replaced by the checkout's current branch.
    fn args(&self, args: &[&str]) -> Vec<String> {
        let branch = self.db().get_current_branch_name().unwrap().unwrap();
        args.iter()
            .map(|arg| {
                if *arg == "@branch" {
                    branch.clone()
                } else {
                    arg.to_string()
                }
            })
            .collect()
    }
}

/// How the repository key was stored.
#[derive(Clone, Copy)]
enum KeyBinding {
    /// Written by a current client: `ApiKeyOrigin` recorded.
    Bound,
    /// Written by an older client: only `RemoteUrl` identifies the origin.
    Legacy,
}

fn write_credentials(home: &Path, entries: &[(&str, &str)]) {
    let oak_dir = home.join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    let rows: Vec<_> = entries
        .iter()
        .map(|(server, token)| {
            serde_json::json!({"server": server, "token": token, "username": "tester"})
        })
        .collect();
    std::fs::write(
        oak_dir.join("credentials"),
        serde_json::to_vec_pretty(&rows).unwrap(),
    )
    .unwrap();
}

fn oak_command(home: &Path, cwd: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env("OAK_API_KEY", " ")
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_REPO")
        .env_remove("OAK_TRUSTED_REMOTES")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("USER", "tester")
        .kill_on_drop(true);
    command
}

async fn run(command: &mut tokio::process::Command) -> Output {
    tokio::time::timeout(Duration::from_secs(90), command.output())
        .await
        .expect("command timed out")
        .unwrap()
}

/// A linked checkout at `origin_a` holding a repository key, one committed
/// file, and an account login for origin A only.
async fn fixture(origin_a: &str, binding: KeyBinding) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("repo");
    std::fs::create_dir_all(&checkout).unwrap();
    let init = run(oak_command(home.path(), &checkout).args(["init", "."])).await;
    assert!(init.status.success(), "{init:?}");
    std::fs::write(checkout.join("file.txt"), "content\n").unwrap();
    let commit = run(oak_command(home.path(), &checkout).args(["commit"])).await;
    assert!(commit.status.success(), "{commit:?}");
    {
        let repo = SqliteRepository::open(&checkout.join(".oak/oak.db")).unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, origin_a).unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "repo").unwrap();
        match binding {
            KeyBinding::Bound => {
                oak_cli::commands::credentials::store_repository_key(&repo, origin_a, REPO_TOKEN)
                    .unwrap()
            }
            KeyBinding::Legacy => repo.set_metadata(MetadataKey::ApiKey, REPO_TOKEN).unwrap(),
        }
    }
    write_credentials(home.path(), &[(origin_a, ACCOUNT_TOKEN_A)]);
    Fixture { home, checkout }
}

/// A server that answers every request with `status`.
async fn server_answering(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status))
        .mount(&server)
        .await;
    server
}

/// A server that redirects every request to the same path on `target`.
async fn redirecting_server(target: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", format!("{target}/api/moved")),
        )
        .mount(&server)
        .await;
    server
}

async fn authorizations(server: &MockServer) -> (usize, Vec<String>) {
    let requests = server.received_requests().await.unwrap();
    let auth = requests
        .iter()
        .filter_map(|request| request.headers.get("authorization"))
        .map(|value| value.to_str().unwrap_or("<non-utf8>").to_string())
        .collect();
    (requests.len(), auth)
}

/// The other server was contacted (so the assertion is not vacuous) and
/// never saw any Authorization header.
async fn assert_contacted_without_auth(server: &MockServer, label: &str, output: &Output) {
    let (count, auth) = authorizations(server).await;
    assert!(
        count > 0,
        "{label}: the other server was never contacted, test is vacuous; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        auth.is_empty(),
        "{label}: another origin received Authorization {auth:?}"
    );
    let transcript = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!transcript.contains(REPO_TOKEN), "{label}: key echoed");
}

async fn assert_never_contacted(server: &MockServer, label: &str) {
    let (count, _) = authorizations(server).await;
    assert_eq!(count, 0, "{label}: redirect target was contacted");
}

async fn assert_authenticated_with(server: &MockServer, token: &str, label: &str, output: &Output) {
    let (count, auth) = authorizations(server).await;
    assert!(
        count > 0,
        "{label}: server never contacted; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = format!("Bearer {token}");
    assert!(
        auth.iter().any(|value| value == &expected),
        "{label}: expected {expected:?}, got {auth:?}"
    );
    assert!(
        auth.iter().all(|value| value == &expected),
        "{label}: unexpected credential among {auth:?}"
    );
}

// ---------------------------------------------------------------------------
// push

#[tokio::test]
async fn push_with_oak_remote_override_never_sends_repository_key() {
    for binding in [KeyBinding::Bound, KeyBinding::Legacy] {
        let origin_a = server_answering(404).await;
        let other = server_answering(404).await;
        let fx = fixture(&origin_a.uri(), binding).await;
        let output = run(oak_command(fx.home.path(), &fx.checkout)
            .env("OAK_REMOTE", other.uri())
            .args(["push", "--json"]))
        .await;
        assert_contacted_without_auth(&other, "OAK_REMOTE push", &output).await;
        assert_eq!(authorizations(&origin_a).await.0, 0);
    }
}

#[tokio::test]
async fn refused_explicit_push_preserves_remote_and_never_sends_repository_key() {
    for binding in [KeyBinding::Bound, KeyBinding::Legacy] {
        let origin_a = server_answering(404).await;
        let other = server_answering(404).await;
        let fx = fixture(&origin_a.uri(), binding).await;
        let output = run(oak_command(fx.home.path(), &fx.checkout).args([
            "push",
            "--server",
            &other.uri(),
            "--json",
        ]))
        .await;
        assert_contacted_without_auth(&other, "push -r", &output).await;

        // The server refused this push: neither the remote nor the legacy
        // origin binding may change. The provisional destination received no key.
        assert!(!output.status.success());
        assert_eq!(authorizations(&origin_a).await.0, 0);
        let repo = fx.db();
        assert_eq!(
            repo.get_metadata(MetadataKey::RemoteUrl)
                .unwrap()
                .as_deref(),
            Some(origin_a.uri().as_str())
        );
        let expected_binding = match binding {
            KeyBinding::Bound => Some(origin_a.uri()),
            KeyBinding::Legacy => None,
        };
        assert_eq!(
            repo.get_metadata(MetadataKey::ApiKeyOrigin).unwrap(),
            expected_binding
        );
    }
}

#[tokio::test]
async fn persisted_foreign_remote_never_receives_repository_key_from_any_family() {
    // The state a legacy `oak push --server <other>` leaves behind: RemoteUrl now
    // names another server while the key was issued by origin A.
    let origin_a = server_answering(404).await;
    let fx = fixture(&origin_a.uri(), KeyBinding::Bound).await;
    let families: &[(&str, &[&str])] = &[
        ("push", &["push", "--json"]),
        ("pull", &["pull"]),
        ("fetch", &["fetch"]),
        ("desc sync", &["desc", "new description"]),
        ("mark list", &["mark", "list", "--json"]),
        (
            "branch show --remote",
            &["branch", "show", "@branch", "--remote", "--json"],
        ),
        ("merge", &["merge", "--json"]),
        ("finish", &["finish", "--desc", "done", "--json"]),
    ];
    for (label, args) in families {
        let other = server_answering(404).await;
        fx.db()
            .set_metadata(MetadataKey::RemoteUrl, &other.uri())
            .unwrap();
        let output = run(oak_command(fx.home.path(), &fx.checkout).args(fx.args(args))).await;
        if *label == "finish" {
            // finish has no credential for the effective remote (the key does
            // not count), so it refuses before contacting anyone.
            assert!(!output.status.success(), "finish succeeded anonymously");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("auth_missing"),
                "finish: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_never_contacted(&other, label).await;
            let transcript = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!transcript.contains(REPO_TOKEN), "{label}: key echoed");
        } else {
            assert_contacted_without_auth(&other, label, &output).await;
        }
    }
    assert_eq!(authorizations(&origin_a).await.0, 0);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "HOME doesn't move the home folder on Windows")]
async fn foreign_remote_uses_its_own_account_login_not_the_repository_key() {
    let origin_a = server_answering(404).await;
    let other = server_answering(404).await;
    let fx = fixture(&origin_a.uri(), KeyBinding::Bound).await;
    write_credentials(
        fx.home.path(),
        &[
            (&origin_a.uri(), ACCOUNT_TOKEN_A),
            (&other.uri(), ACCOUNT_TOKEN_B),
        ],
    );
    let output = run(oak_command(fx.home.path(), &fx.checkout)
        .env("OAK_REMOTE", other.uri())
        .args(["push", "--json"]))
    .await;
    assert_authenticated_with(&other, ACCOUNT_TOKEN_B, "OAK_REMOTE push w/ login", &output).await;
}

#[tokio::test]
async fn issuing_origin_still_receives_repository_key() {
    for binding in [KeyBinding::Bound, KeyBinding::Legacy] {
        let families: &[(&str, &[&str])] = &[
            ("push", &["push", "--json"]),
            ("fetch", &["fetch"]),
            ("mark list", &["mark", "list", "--json"]),
            ("desc sync", &["desc", "new description"]),
        ];
        for (label, args) in families {
            let origin_a = server_answering(404).await;
            let fx = fixture(&origin_a.uri(), binding).await;
            let output = run(oak_command(fx.home.path(), &fx.checkout).args(*args)).await;
            assert_authenticated_with(&origin_a, REPO_TOKEN, label, &output).await;
        }
    }
}

#[tokio::test]
async fn origin_comparison_is_normalized_not_textual() {
    // Same origin spelled with a trailing slash and upper-case scheme/host:
    // still the issuing origin.
    let origin_a = server_answering(404).await;
    let fx = fixture(&origin_a.uri(), KeyBinding::Bound).await;
    let spelled = format!(
        "{}/",
        origin_a
            .uri()
            .replace("http://127.0.0.1", "HTTP://127.0.0.1")
    );
    let output = run(oak_command(fx.home.path(), &fx.checkout)
        .env("OAK_REMOTE", &spelled)
        .args(["fetch"]))
    .await;
    assert_authenticated_with(&origin_a, REPO_TOKEN, "normalized fetch", &output).await;
}

// ---------------------------------------------------------------------------
// pull / fetch

#[tokio::test]
async fn pull_and_fetch_remote_overrides_never_send_repository_key() {
    for binding in [KeyBinding::Bound, KeyBinding::Legacy] {
        let cases: &[(&str, bool, &[&str])] = &[
            ("pull -r", false, &["pull", "--server"]),
            ("fetch -r", false, &["fetch", "--server"]),
            ("OAK_REMOTE pull", true, &["pull"]),
            ("OAK_REMOTE fetch", true, &["fetch"]),
        ];
        for (label, via_env, args) in cases {
            let origin_a = server_answering(404).await;
            let other = server_answering(404).await;
            let fx = fixture(&origin_a.uri(), binding).await;
            let mut command = oak_command(fx.home.path(), &fx.checkout);
            command.args(*args);
            if *via_env {
                command.env("OAK_REMOTE", other.uri());
            } else {
                command.arg(other.uri());
            }
            let output = run(&mut command).await;
            assert_contacted_without_auth(&other, label, &output).await;
            // The anonymous call to the other origin must not look like success.
            assert!(
                !output.status.success(),
                "{label}: exited 0 against an origin that rejected everything"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// account-scoped families invoked from inside a keyed checkout

#[tokio::test]
async fn remote_flag_families_inside_checkout_never_send_repository_key() {
    let cases: &[(&str, &[&str])] = &[
        (
            "feedback --remote",
            &["feedback", "-m", "hello", "--remote"],
        ),
        ("page show --remote", &["page", "show", "docs", "--remote"]),
        ("clone -r", &["clone", "oak/other", "cloned", "--server"]),
    ];
    for (label, args) in cases {
        let origin_a = server_answering(404).await;
        let other = server_answering(404).await;
        let fx = fixture(&origin_a.uri(), KeyBinding::Bound).await;
        let output = run(oak_command(fx.home.path(), &fx.checkout)
            .args(*args)
            .arg(other.uri()))
        .await;
        assert_contacted_without_auth(&other, label, &output).await;
    }
}

// ---------------------------------------------------------------------------
// redirects

#[tokio::test]
async fn authenticated_requests_never_follow_cross_origin_redirects() {
    let families: &[(&str, &[&str])] = &[
        ("push", &["push", "--json"]),
        ("pull", &["pull"]),
        ("fetch", &["fetch"]),
        ("desc sync", &["desc", "new description"]),
        ("mark list", &["mark", "list", "--json"]),
        (
            "branch show --remote",
            &["branch", "show", "@branch", "--remote", "--json"],
        ),
    ];
    for (label, args) in families {
        let target = server_answering(200).await;
        let origin_a = redirecting_server(&target.uri()).await;
        let fx = fixture(&origin_a.uri(), KeyBinding::Bound).await;
        let output = run(oak_command(fx.home.path(), &fx.checkout).args(fx.args(args))).await;
        // The issuing origin authenticated; the redirect was not followed.
        assert_authenticated_with(&origin_a, REPO_TOKEN, label, &output).await;
        assert_never_contacted(&target, label).await;
    }
}

// ---------------------------------------------------------------------------
// auth status (reports the credential it would use, then probes /api/whoami)

fn auth_source(output: &Output) -> String {
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "auth status JSON: {} / {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    json["credential"]["source"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn auth_status_follows_origin_binding_after_retarget() {
    for binding in [KeyBinding::Bound, KeyBinding::Legacy] {
        let origin_a = server_answering(404).await;
        let other = server_answering(401).await;
        let fx = fixture(&origin_a.uri(), binding).await;

        // Issuing origin: the repository key is reported and sent.
        let output =
            run(oak_command(fx.home.path(), &fx.checkout).args(["auth", "status", "--json"])).await;
        assert_eq!(auth_source(&output), "repository");
        assert_authenticated_with(&origin_a, REPO_TOKEN, "auth status (own origin)", &output).await;

        // A refused override contacts B without A's key and keeps A linked.
        let refused = run(oak_command(fx.home.path(), &fx.checkout).args([
            "push",
            "--server",
            &other.uri(),
            "--json",
        ]))
        .await;
        assert!(!refused.status.success());
        assert_contacted_without_auth(&other, "refused retarget", &refused).await;
        assert_eq!(
            fx.db().get_metadata(MetadataKey::RemoteUrl).unwrap(),
            Some(origin_a.uri())
        );
        // Model the successful-push persistence step explicitly. Auth status
        // must still withhold A's key from the newly stored destination B.
        oak_cli::commands::credentials::set_repository_remote(&fx.db(), &other.uri()).unwrap();
        other.reset().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(401))
            .mount(&other)
            .await;
        let output =
            run(oak_command(fx.home.path(), &fx.checkout).args(["auth", "status", "--json"])).await;
        assert_contacted_without_auth(&other, "auth status after push -r", &output).await;
        assert_eq!(auth_source(&output), "none");
    }
}

#[tokio::test]
async fn auth_status_never_sends_an_unbound_legacy_key() {
    for stored in [None, Some("oak.space")] {
        let origin_a = server_answering(404).await;
        let other = server_answering(401).await;
        let fx = fixture(&origin_a.uri(), KeyBinding::Legacy).await;
        {
            let repo = fx.db();
            match stored {
                // Older `oak create` stored an un-normalized OAK_REMOTE.
                Some(raw) => repo.set_metadata(MetadataKey::RemoteUrl, raw).unwrap(),
                None => {
                    // Remove the RemoteUrl row by overwriting with the
                    // un-parseable empty value older clients could leave.
                    repo.set_metadata(MetadataKey::RemoteUrl, "").unwrap()
                }
            }
        }
        // A refused retarget must not mutate even the legacy origin marker.
        let refused = run(oak_command(fx.home.path(), &fx.checkout).args([
            "push",
            "--server",
            &other.uri(),
            "--json",
        ]))
        .await;
        assert!(!refused.status.success());
        assert_contacted_without_auth(&other, "unbound refused retarget", &refused).await;
        assert_eq!(
            fx.db().get_metadata(MetadataKey::ApiKeyOrigin).unwrap(),
            None
        );
        assert_eq!(
            fx.db()
                .get_metadata(MetadataKey::RemoteUrl)
                .unwrap()
                .as_deref(),
            Some(stored.unwrap_or(""))
        );
        // A successful retarget pins this previously unbound key before
        // storing B; retain the downstream wire-level non-disclosure check.
        oak_cli::commands::credentials::set_repository_remote(&fx.db(), &other.uri()).unwrap();
        assert_eq!(
            fx.db()
                .get_metadata(MetadataKey::ApiKeyOrigin)
                .unwrap()
                .as_deref(),
            Some(oak_cli::commands::credentials::UNBOUND_REPOSITORY_KEY_ORIGIN)
        );
        other.reset().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(401))
            .mount(&other)
            .await;
        let output =
            run(oak_command(fx.home.path(), &fx.checkout).args(["auth", "status", "--json"])).await;
        assert_contacted_without_auth(&other, "auth status (unbound key)", &output).await;
        assert_eq!(auth_source(&output), "none");
        assert_eq!(authorizations(&origin_a).await.0, 0);
    }
}

// ---------------------------------------------------------------------------
// a login copied into the checkout, logging out, and a credential the server
// won't take

/// 64 letters and digits: the shape of an `oak login` token.
fn login_token(fill: char) -> String {
    fill.to_string().repeat(64)
}

fn error_document(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

#[tokio::test]
#[cfg_attr(windows, ignore = "HOME doesn't move the home folder on Windows")]
async fn saved_login_goes_before_an_older_login_kept_in_the_checkout() {
    let server = server_answering(404).await;
    let fx = fixture(&server.uri(), KeyBinding::Bound).await;
    let copied = login_token('a');
    oak_cli::commands::credentials::store_repository_key(&fx.db(), &server.uri(), &copied).unwrap();
    let newer = login_token('b');
    write_credentials(fx.home.path(), &[(&server.uri(), &newer)]);
    let output = run(oak_command(fx.home.path(), &fx.checkout).args(["push", "--json"])).await;
    assert_authenticated_with(&server, &newer, "push", &output).await;
    let status =
        run(oak_command(fx.home.path(), &fx.checkout).args(["auth", "status", "--json"])).await;
    assert_eq!(auth_source(&status), "credentials_file");

    // With no login saved for the server, the copy still works.
    std::fs::remove_file(fx.home.path().join(".config/oak/credentials")).ok();
    std::fs::remove_file(fx.home.path().join(".oak/credentials")).ok();
    let status =
        run(oak_command(fx.home.path(), &fx.checkout).args(["auth", "status", "--json"])).await;
    assert_eq!(auth_source(&status), "repository");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "HOME doesn't move the home folder on Windows")]
async fn logout_ends_logins_on_the_server_but_never_an_api_key() {
    // The checkout's key is an API key: forgotten here, never sent anywhere.
    let server = server_answering(303).await;
    let fx = fixture(&server.uri(), KeyBinding::Bound).await;
    let login = login_token('c');
    write_credentials(fx.home.path(), &[(&server.uri(), &login)]);
    let output =
        run(oak_command(fx.home.path(), &fx.checkout).args(["logout", "--server", &server.uri()]))
            .await;
    assert!(output.status.success(), "{output:?}");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].method.as_str(), "POST");
    assert_eq!(requests[0].url.path(), "/logout");
    assert_eq!(
        requests[0].headers["cookie"].to_str().unwrap(),
        format!("oak_token={login}")
    );
    let status =
        run(oak_command(fx.home.path(), &fx.checkout).args(["auth", "status", "--json"])).await;
    assert_eq!(auth_source(&status), "none");

    // A key bound to another server is not this logout's business.
    let other = server_answering(303).await;
    let fx = fixture(&server.uri(), KeyBinding::Bound).await;
    let output =
        run(oak_command(fx.home.path(), &fx.checkout).args(["logout", "--server", &other.uri()]))
            .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(authorizations(&other).await.0, 0);
    assert_eq!(
        fx.db()
            .get_metadata(MetadataKey::ApiKey)
            .unwrap()
            .as_deref(),
        Some(REPO_TOKEN)
    );
}

#[tokio::test]
#[cfg_attr(windows, ignore = "HOME doesn't move the home folder on Windows")]
async fn logout_works_here_and_says_so_when_the_server_cannot_be_reached() {
    let unreachable = "http://127.0.0.1:1";
    let fx = fixture(unreachable, KeyBinding::Bound).await;
    write_credentials(fx.home.path(), &[(unreachable, &login_token('d'))]);
    let output =
        run(oak_command(fx.home.path(), &fx.checkout).args(["logout", "--server", unreachable]))
            .await;
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("couldn't end it"), "{stderr}");
    let again =
        run(oak_command(fx.home.path(), &fx.checkout).args(["logout", "--server", unreachable]))
            .await;
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("Not logged in"),
        "{again:?}"
    );
}

#[tokio::test]
#[cfg_attr(windows, ignore = "HOME doesn't move the home folder on Windows")]
async fn a_linked_repository_the_server_hides_is_a_credential_question() {
    let server = server_answering(404).await;
    let fx = fixture(&server.uri(), KeyBinding::Bound).await;
    for args in [&["push", "--json"][..], &["pull", "--json"]] {
        let output = run(oak_command(fx.home.path(), &fx.checkout).args(args)).await;
        assert_eq!(output.status.code(), Some(6), "{args:?}: {output:?}");
        let error = &error_document(&output)["error"];
        assert_eq!(error["code"], "remote_repo_not_found", "{args:?}: {error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("'oak/repo'"), "{args:?}: {message}");
        assert_eq!(
            error["recommended_next_commands"][0], "oak auth status --json",
            "{args:?}"
        );
    }
    let commit = {
        std::fs::write(fx.checkout.join("file.txt"), "changed\n").unwrap();
        run(oak_command(fx.home.path(), &fx.checkout).args(["commit", "--push", "--json"])).await
    };
    assert_eq!(commit.status.code(), Some(6), "{commit:?}");
    assert_eq!(
        error_document(&commit)["error"]["recommended_next_commands"][0],
        "oak auth status --json"
    );
    let finish =
        run(oak_command(fx.home.path(), &fx.checkout).args(["finish", "--desc", "done", "--json"]))
            .await;
    assert_eq!(finish.status.code(), Some(6), "{finish:?}");
    let error = &error_document(&finish)["error"];
    assert!(
        error["message"].as_str().unwrap().contains("credential"),
        "{error}"
    );
    assert_eq!(
        error["recommended_next_commands"][0],
        "oak auth status --json"
    );

    // With no credential at all, the answer is to log in.
    std::fs::remove_file(fx.home.path().join(".config/oak/credentials")).unwrap();
    fx.db().set_metadata(MetadataKey::ApiKey, "").unwrap();
    for args in [&["push", "--json"][..], &["pull", "--json"]] {
        let output = run(oak_command(fx.home.path(), &fx.checkout).args(args)).await;
        assert_eq!(output.status.code(), Some(6), "{args:?}: {output:?}");
        assert_eq!(
            error_document(&output)["error"]["code"],
            "auth_required",
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn a_server_without_a_scheme_is_a_usage_error_not_oak_space() {
    let fx = fixture("http://127.0.0.1:1", KeyBinding::Bound).await;
    let commands: &[&[&str]] = &[
        &["push"],
        &["pull"],
        &["fetch"],
        &["login"],
        &["logout"],
        &["whoami"],
        &["repo", "list"],
        &["auth", "status"],
        &["clone", "oak/repo"],
        &["access", "list", "--repo", "oak/repo"],
    ];
    for args in commands {
        let output = run(oak_command(fx.home.path(), &fx.checkout)
            .env("OAK_REMOTE", "localhost:1")
            .env("OAK_BROWSER", "false")
            .args(*args))
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            stderr.contains("OAK_REMOTE is 'localhost:1'; it needs http:// or https://"),
            "{args:?}: {stderr}"
        );
    }
    // Outside a checkout, where the device's server is the default one.
    let output = run(oak_command(fx.home.path(), fx.home.path())
        .env("OAK_REMOTE", "localhost:1")
        .args(["device", "list"]))
    .await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let output =
        run(oak_command(fx.home.path(), fx.home.path()).args(["login", "--server", "localhost:1"]))
            .await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--server is 'localhost:1'"),
        "{output:?}"
    );
}

#[tokio::test]
async fn login_without_a_terminal_says_who_has_to_act() {
    let home = tempfile::tempdir().unwrap();
    // No browser and nobody to paste a code.
    let output = run(oak_command(home.path(), home.path())
        .env("OAK_BROWSER", "oak-test-no-such-browser")
        .stdin(std::process::Stdio::null())
        .args(["login", "--server", "http://127.0.0.1:1"]))
    .await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("A person has to approve this"), "{stderr}");
    assert!(stderr.contains("OAK_API_KEY"), "{stderr}");
    assert!(
        stderr.contains("http://127.0.0.1:1/settings#api-keys"),
        "{stderr}"
    );
}
