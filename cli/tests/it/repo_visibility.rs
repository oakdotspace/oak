//! `oak repo visibility`: reads via `GET /api/{owner}/{name}`, writes via
//! `PATCH /api/{owner}/{name}/visibility`, never echoes server error bodies.

use std::path::Path;
use std::process::{Command, Output};

use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DIAG: &str = "PRIVATE_REMOTE_DIAGNOSTIC sk_live_abc123";

async fn oak(home: &Path, args: &[&str]) -> Output {
    let home = home.to_path_buf();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(&args)
            .current_dir(&home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("OAK_NO_UPDATE_CHECK", "1")
            .env("OAK_API_KEY", "test-key")
            .env_remove("OAK_REMOTE")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("oak binary should run")
    })
    .await
    .unwrap()
}

async fn repo_is(server: &MockServer, is_public: bool) {
    Mock::given(method("GET"))
        .and(path("/api/acme/widgets"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "widgets", "owner": "acme", "is_public": is_public,
        })))
        .mount(server)
        .await;
}

fn json(output: &Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn shows_visibility_without_writing() {
    let server = MockServer::start().await;
    repo_is(&server, false).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let home = tempfile::TempDir::new().unwrap();

    let out = json(
        &oak(
            home.path(),
            &[
                "repo",
                "visibility",
                "--repo",
                "acme/widgets",
                "--json",
                "--server",
                &server.uri(),
            ],
        )
        .await,
    );
    assert_eq!(out["visibility"], "private");
    assert_eq!(out["is_public"], false);
    assert!(out.get("changed").is_none());
    assert_eq!(
        out["recommended_next_commands"][0],
        "oak repo visibility public --repo acme/widgets"
    );
}

#[tokio::test]
async fn makes_a_repo_public() {
    let server = MockServer::start().await;
    repo_is(&server, false).await;
    Mock::given(method("PATCH"))
        .and(path("/api/acme/widgets/visibility"))
        .and(body_json(serde_json::json!({ "is_public": true })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "widgets", "is_public": true,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let home = tempfile::TempDir::new().unwrap();

    let out = json(
        &oak(
            home.path(),
            &[
                "repo",
                "visibility",
                "public",
                "--repo",
                "acme/widgets",
                "--json",
                "--server",
                &server.uri(),
            ],
        )
        .await,
    );
    assert_eq!(out["visibility"], "public");
    assert_eq!(out["changed"], true);
}

#[tokio::test]
async fn setting_the_current_visibility_is_a_no_op() {
    let server = MockServer::start().await;
    repo_is(&server, true).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let home = tempfile::TempDir::new().unwrap();

    let out = json(
        &oak(
            home.path(),
            &[
                "repo",
                "visibility",
                "public",
                "--repo",
                "acme/widgets",
                "--json",
                "--server",
                &server.uri(),
            ],
        )
        .await,
    );
    assert_eq!(out["changed"], false);
}

#[tokio::test]
async fn non_admin_gets_a_clear_refusal() {
    let server = MockServer::start().await;
    repo_is(&server, true).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(403).set_body_string(DIAG))
        .mount(&server)
        .await;
    let home = tempfile::TempDir::new().unwrap();

    let out = oak(
        home.path(),
        &[
            "repo",
            "visibility",
            "private",
            "--repo",
            "acme/widgets",
            "--server",
            &server.uri(),
        ],
    )
    .await;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("owners and admins"), "{stderr}");
    assert!(!stderr.contains("PRIVATE_REMOTE_DIAGNOSTIC"), "{stderr}");
}

#[tokio::test]
async fn never_echoes_server_error_bodies() {
    for status in [404u16, 500, 502] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_string(DIAG))
            .mount(&server)
            .await;
        let home = tempfile::TempDir::new().unwrap();
        for args in [
            vec!["repo", "visibility", "--repo", "acme/widgets", "--json"],
            vec!["repo", "visibility", "public", "--repo", "acme/widgets"],
        ] {
            let mut args = args;
            let uri = server.uri();
            args.extend(["--server", &uri]);
            let out = oak(home.path(), &args).await;
            assert!(!out.status.success());
            let all = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !all.contains("PRIVATE_REMOTE_DIAGNOSTIC"),
                "HTTP {status} body echoed: {all}"
            );
        }
        // Both commands failed on the server's answer, not before asking.
        let asked = server.received_requests().await.unwrap().len();
        assert!(asked >= 2, "HTTP {status}: {asked} requests");
    }
}

/// The repo as a server that knows `public_mark` tells it.
async fn repo_shows(server: &MockServer, is_public: bool, mark: Option<&str>) {
    Mock::given(method("GET"))
        .and(path("/api/acme/widgets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "widgets", "is_public": is_public, "public_mark": mark,
        })))
        .mount(server)
        .await;
}

async fn visibility(server: &MockServer, args: &[&str]) -> Output {
    let home = tempfile::TempDir::new().unwrap();
    let uri = server.uri();
    let mut all = vec!["repo", "visibility"];
    all.extend(args);
    all.extend(["--repo", "acme/widgets", "--server", &uri]);
    oak(home.path(), &all).await
}

#[tokio::test]
async fn the_public_is_shown_main_up_to_a_mark_and_all_of_it_again() {
    for (now, args, sent) in [
        (None, vec!["public", "--up-to", "shipped"], "shipped"),
        (Some("shipped"), vec!["public", "--all"], ""),
    ] {
        let server = MockServer::start().await;
        repo_shows(&server, true, now).await;
        let then = Some(sent).filter(|mark| !mark.is_empty());
        Mock::given(method("PATCH"))
            .and(path("/api/acme/widgets/visibility"))
            .and(body_json(
                serde_json::json!({ "is_public": true, "public_mark": sent }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "widgets", "is_public": true, "public_mark": then,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let args: Vec<&str> = args.into_iter().chain(["--json"]).collect();
        let out = json(&visibility(&server, &args).await);
        assert_eq!(out["changed"], true);
        assert_eq!(out.get("public_mark").and_then(|m| m.as_str()), then);
    }
}

#[tokio::test]
async fn a_mark_that_is_already_set_is_shown_and_not_sent_again() {
    let server = MockServer::start().await;
    repo_shows(&server, true, Some("shipped")).await;
    let out = visibility(&server, &[]).await;
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(said.contains("public up to the mark shipped"), "{said}");
    for args in [
        vec!["public", "--json"],
        vec!["public", "--up-to", "shipped", "--json"],
    ] {
        let out = json(&visibility(&server, &args).await);
        assert_eq!(out["changed"], false);
        assert_eq!(out["public_mark"], "shipped");
    }
}

/// A server from before the setting would take the request, ignore the mark
/// and make everything public.
#[tokio::test]
async fn a_server_that_cannot_hold_to_a_mark_is_sent_nothing() {
    let server = MockServer::start().await;
    repo_is(&server, false).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let out = visibility(&server, &["public", "--up-to", "shipped"]).await;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nothing was changed"), "{stderr}");
}

#[tokio::test]
async fn refusals_of_a_mark_say_what_to_do() {
    for (status, says) in [
        (404, "no mark named shipped"),
        (409, "let Oak lead main first"),
    ] {
        let server = MockServer::start().await;
        repo_shows(&server, false, None).await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(status).set_body_string(DIAG))
            .mount(&server)
            .await;
        let out = visibility(&server, &["public", "--up-to", "shipped"]).await;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(says), "{stderr}");
        assert!(!stderr.contains("PRIVATE_REMOTE_DIAGNOSTIC"), "{stderr}");
    }
    let server = MockServer::start().await;
    let out = visibility(&server, &["private", "--up-to", "shipped"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("go with `public`"), "{stderr}");
    assert!(server.received_requests().await.unwrap().is_empty());
}
