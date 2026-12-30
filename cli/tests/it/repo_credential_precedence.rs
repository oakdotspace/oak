//! Repository-scoped commands must all bind the same normalized credential.
//! These process-isolated tests pin the precedence contract without mutating
//! the test runner's HOME or OAK_API_KEY.

use std::path::Path;

use oak_core::{MetadataKey, Repository, SqliteRepository};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REPO_TOKEN: &str = "repo-token-a";
const ACCOUNT_TOKEN: &str = "stored-token-b";

fn write_account_credential(home: &Path, remote: &str) {
    let config_dir = home.join(".config/oak");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("credentials"),
        serde_json::to_vec_pretty(&serde_json::json!([{
            "server": remote,
            "token": ACCOUNT_TOKEN,
            "username": "account-user"
        }]))
        .unwrap(),
    )
    .unwrap();
}

fn fixture_repo(root: &Path, remote: &str) -> SqliteRepository {
    let oak_dir = root.join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    let repo = SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();
    repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
    repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
    repo.set_metadata(MetadataKey::RepoName, "repo").unwrap();
    repo.set_metadata(MetadataKey::ApiKey, REPO_TOKEN).unwrap();
    repo
}

fn oak_command(home: &Path, cwd: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .current_dir(cwd)
        .env("HOME", home)
        // On Windows `HOME` doesn't move the home directory.
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("OAK_API_KEY", " \t ")
        .env("OAK_NO_UPDATE_CHECK", "1");
    command
}

#[tokio::test]
async fn site_request_prefers_repo_token_when_environment_is_blank() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oak/repo/pages/sites"))
        .and(header("authorization", format!("Bearer {REPO_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "sites": [] })))
        .expect(1)
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("repo");
    std::fs::create_dir_all(&checkout).unwrap();
    let _repo = fixture_repo(&checkout, &server.uri());
    write_account_credential(home.path(), &server.uri());

    let output = oak_command(home.path(), &checkout)
        .args(["page", "list", "--server", &server.uri()])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `OAK_API_KEY` may belong to another server, so `oak clone` doesn't send it
/// to one that only the address names. A login saved for that server is still
/// used, and naming the server in `OAK_REMOTE` or `--server`, or cloning from
/// a checkout of it, sends the key.
#[tokio::test]
async fn clone_keeps_the_environment_key_from_a_server_only_the_address_names() {
    const KEY: &str = "oak_environment_key";
    let server = MockServer::start().await;
    let remote = server.uri();
    let address = format!("{remote}/acme/demo");
    let home = tempfile::tempdir().unwrap();
    let outside = home.path().join("outside");
    let checkout = home.path().join("checkout");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&checkout).unwrap();
    let repo = fixture_repo(&checkout, &remote);
    repo.set_metadata(MetadataKey::ApiKey, "").unwrap();

    // Whatever the server answers, what it was sent is what counts.
    let clone = |cwd: &Path, args: Vec<String>, oak_remote: Option<String>| {
        let mut command = oak_command(home.path(), cwd);
        command
            .args(args)
            .env("OAK_API_KEY", KEY)
            .env_remove("OAK_REMOTE");
        if let Some(oak_remote) = oak_remote {
            command.env("OAK_REMOTE", oak_remote);
        }
        let server = &server;
        async move {
            server.reset().await;
            let output = command.output().await.unwrap();
            let sent: Vec<Option<String>> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|request| {
                    let value = request.headers.get("authorization")?;
                    Some(value.to_str().unwrap().to_string())
                })
                .collect();
            assert!(!sent.is_empty(), "nothing was requested: {output:?}");
            (sent, String::from_utf8_lossy(&output.stderr).into_owned())
        }
    };
    let by_address = || vec!["clone".to_string(), address.clone(), "copy".to_string()];
    let with_key = Some(format!("Bearer {KEY}"));

    let (sent, stderr) = clone(&outside, by_address(), None).await;
    assert!(sent.iter().all(Option::is_none), "{sent:?}");
    assert!(
        stderr.contains(&format!("set OAK_REMOTE={remote}")),
        "{stderr}"
    );
    // Another server in OAK_REMOTE is no reason to send it here.
    let (sent, _) = clone(&outside, by_address(), Some("http://127.0.0.1:9".into())).await;
    assert!(sent.iter().all(Option::is_none), "{sent:?}");

    let mut named = by_address();
    named.extend(["--server".to_string(), remote.clone()]);
    for (cwd, args, oak_remote) in [
        (&outside, by_address(), Some(remote.clone())),
        (&outside, named, None),
        (&checkout, by_address(), None),
    ] {
        let (sent, stderr) = clone(cwd, args.clone(), oak_remote).await;
        assert!(sent.contains(&with_key), "{args:?}: {sent:?}");
        assert!(!stderr.contains("isn't sent"), "{stderr}");
    }

    write_account_credential(home.path(), &remote);
    let (sent, _) = clone(&outside, by_address(), None).await;
    assert!(sent.contains(&Some(format!("Bearer {ACCOUNT_TOKEN}"))));
    assert!(!sent.contains(&with_key), "{sent:?}");
}
