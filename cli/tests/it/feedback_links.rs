//! `oak feedback link` / `oak feedback unlink` — the CLI surface over the
//! admin-only feedback-links API.
//!
//! These endpoints are not deployed, so nothing here talks to a real server
//! and none of it is evidence that the production API behaves this way. What
//! it *does* prove is everything the CLI controls: the exact request it
//! constructs, the credential it is willing to attach and to whom, how each
//! failure reads, and what it exits with.
//!
//! Every probe points at a `127.0.0.1` wiremock server — `oak feedback`'s
//! submit path is rate-limited and its queue is real, so no test may send
//! anything to oak.space.
//!
//! The commands run as subprocesses rather than as library calls. That costs
//! a process spawn per case and buys three things a direct call cannot give:
//! real clap parsing (so flag *placement* is under test), real exit codes,
//! and a private `HOME` and environment per case — which is what lets the
//! credential-isolation tests below be meaningful.

use std::path::Path;
use std::process::{Command, Output};

use oak_core::{Branch, MetadataKey, Repository, SqliteRepository};
use wiremock::matchers::{body_json, body_partial_json, method, path as path_matcher, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The 28-hex feedback id `fb-165` resolves to.
const ITEM_ID: &str = "0123456789abcdef0123456789ab";

/// The token the *checkout's* origin issued. It must never leave for any
/// other host; several tests below grep the wire for exactly this string.
const CHECKOUT_KEY: &str = "checkout-key-for-the-origin-only";

fn inventory_item() -> serde_json::Value {
    serde_json::json!({"id":ITEM_ID,"number":165,"title":"Inventory","body":"A report",
        "status":"planned","source":"cli","surface":null,"cli_version":null,
        "created_at":"2026-09-07T00:00:00Z","updated_at":"2026-09-07T00:00:00Z",
        "email":"PRIVATE-CONTACT", "admin_notes":"PRIVATE-NOTES"})
}

fn inventory_page() -> serde_json::Value {
    serde_json::json!({"schema_version":1,"scope":{"kind":"platform_admin","email":"PRIVATE-SCOPE"},
        "consistency":"live_keyset","redaction":"reporter_metadata_omitted",
        "items":[inventory_item()],"next_cursor":"abcd","email":"PRIVATE-TOP",
        "recommended_next_commands":["echo PRIVATE-COMMAND"]})
}

#[tokio::test]
async fn shared_feedback_json_errors_are_envelopes_without_extra_requests() {
    for verb in ["list", "show"] {
        for status in [503, 401, 200] {
            let server = MockServer::start().await;
            let (work, home) = scene(&server);
            let path = if verb == "list" {
                "/api/feedback/inventory"
            } else {
                "/api/feedback/fb-165"
            };
            Mock::given(method("GET"))
                .and(path_matcher(path))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_string("PRIVATE-ERROR admin-token-for-this-server"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let mut args = vec!["feedback", verb];
            if verb == "show" {
                args.push("fb-165");
            }
            args.push("--json");
            let out = oak(work.path(), home.path(), &args);
            assert_eq!(code(&out), 1, "{verb}/{status}: {}", stderr(&out));
            let error: serde_json::Value =
                serde_json::from_str(&stdout(&out)).unwrap_or_else(|_| {
                    panic!(
                        "{verb}/{status} must emit one JSON error; stdout={:?}, stderr={:?}",
                        stdout(&out),
                        stderr(&out)
                    )
                });
            assert_eq!(error["schema_version"], 1);
            assert!(error["error"]["code"].is_string());
            assert!(error["error"]["message"].is_string());
            assert!(error["error"].get("retryable").is_none());
            assert!(error["error"].get("feedback_transition").is_none());
            assert!(stderr(&out).is_empty());
            assert!(!stdout(&out).contains("PRIVATE-ERROR"));
            assert!(!stdout(&out).contains("admin-token-for-this-server"));
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "GET");
        }
    }
}

#[tokio::test]
async fn shared_feedback_mutation_errors_do_not_invent_a_sent_or_retry_outcome() {
    for (verb, status) in [("link", 503), ("unlink", 503), ("link", 200)] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        let (http_method, path) = if verb == "link" {
            ("POST", format!("/api/feedback/{ITEM_ID}/links"))
        } else {
            mount_links(&server, vec![link_json("lnk-1", Some("tester-fb"), None)]).await;
            ("DELETE", format!("/api/feedback/{ITEM_ID}/links/lnk-1"))
        };
        Mock::given(method(http_method))
            .and(path_matcher(path))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_string("upstream failed; admin-token-for-this-server"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut args = vec!["feedback", verb, ITEM_ID, "--json"];
        if verb == "unlink" {
            args.extend(["--link-id", "lnk-1"]);
        }
        let out = oak(work.path(), home.path(), &args);
        assert_eq!(code(&out), 1);
        let error: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(error["schema_version"], 1);
        assert!(error["error"]["message"]
            .as_str()
            .unwrap()
            .contains(if status == 503 {
                "503"
            } else {
                "could not parse"
            }));
        assert!(error["error"].get("feedback_transition").is_none());
        assert!(error["error"].get("transition_sent").is_none());
        assert_eq!(error["error"]["retryable"], false);
        assert_eq!(
            error["error"]["recommended_next_commands"],
            serde_json::json!([])
        );
        assert!(stderr(&out).is_empty());
        assert!(!stdout(&out).contains("admin-token-for-this-server"));
        assert!(!stdout(&out).contains("not sent"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.iter().filter(|r| r.method == http_method).count(),
            1
        );
    }
}

#[tokio::test]
async fn shared_feedback_human_errors_and_json_usage_keep_numeric_exits() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback/fb-165"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let human = oak(work.path(), home.path(), &["feedback", "show", "fb-165"]);
    assert_eq!(code(&human), 1);
    assert!(stdout(&human).is_empty());
    assert!(stderr(&human).contains("HTTP 503"));
    let usage = oak(
        work.path(),
        home.path(),
        &["feedback", "show", "invalid-item", "--json"],
    );
    assert_eq!(code(&usage), 2);
    let error: serde_json::Value = serde_json::from_str(&stdout(&usage)).unwrap();
    assert_eq!(error["error"]["code"], "invalid_argument");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn transition_preserves_supplied_revision_and_prints_only_confirmed_receipt() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback/capabilities"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"schema_version":1,"feedback_transition_v1":1,"future_capability":true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut item = inventory_item();
    item["revision"] = serde_json::json!("newer-observation");
    Mock::given(method("GET")).and(path_matcher("/api/feedback/fb-165"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"schema_version":1,"scope":{"kind":"platform_admin"},"consistency":"live_keyset","redaction":"reporter_metadata_omitted","item":item}))).expect(1).mount(&server).await;
    item["revision"] = serde_json::json!("result-token");
    item["status"] = serde_json::json!("in_progress");
    Mock::given(method("POST")).and(path_matcher(format!("/api/feedback/{ITEM_ID}/transition")))
        .and(body_json(serde_json::json!({"protocol":"feedback_transition_v1","expected_revision":"user-token","status":"in_progress","admin_notes":"PRIVATE-NOTE"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"schema_version":1,"protocol":"feedback_transition_v1","changed":true,"previous_revision":"user-token","revision":"result-token","item":item,"admin_notes":"PRIVATE-NOTE","reporter":"PRIVATE-REPORTER"}))).expect(1).mount(&server).await;
    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
            "--status",
            "in_progress",
            "--notes",
            "PRIVATE-NOTE",
            "--json",
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains("PRIVATE"));
    assert!(!stderr(&out).contains("PRIVATE"));
    let receipt: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(receipt["confirmed"], true);
    assert_eq!(receipt["changed"], true);
    assert_eq!(receipt["feedback_id"], ITEM_ID);
    assert_eq!(receipt["previous_revision"], "user-token");
    assert_eq!(receipt["revision"], "result-token");
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.url.query().is_none()));
}

async fn transition_reads(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback/capabilities"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"schema_version":1,"feedback_transition_v1":1})),
        )
        .mount(server)
        .await;
    let mut item = inventory_item();
    item["revision"] = serde_json::json!("observed-token");
    Mock::given(method("GET")).and(path_matcher("/api/feedback/fb-165"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"schema_version":1,"scope":{"kind":"platform_admin"},"consistency":"live_keyset","redaction":"reporter_metadata_omitted","item":item}))).mount(server).await;
}

fn transition_receipt(changed: bool) -> serde_json::Value {
    let revision = if changed {
        "result-token"
    } else {
        "user-token"
    };
    let mut item = inventory_item();
    item["revision"] = serde_json::json!(revision);
    serde_json::json!({"schema_version":1,"protocol":"feedback_transition_v1","changed":changed,"previous_revision":"user-token","revision":revision,"item":item,"admin_notes":null})
}

#[tokio::test]
async fn transition_capability_refusals_are_typed_and_never_send_a_mutation() {
    for (body, expected_code) in [
        (
            serde_json::json!({"schema_version":1}),
            "feedback_transition_unavailable",
        ),
        (
            serde_json::json!({"schema_version":1,"feedback_transition_v1":0}),
            "feedback_transition_unavailable",
        ),
        (
            serde_json::json!({"schema_version":2,"feedback_transition_v1":1}),
            "feedback_capability_unsupported",
        ),
        (
            serde_json::json!({"schema_version":1,"feedback_transition_v1":2}),
            "feedback_capability_unsupported",
        ),
        (
            serde_json::json!({"schema_version":1,"feedback_transition_v1":"1"}),
            "feedback_capability_invalid",
        ),
        (
            serde_json::json!({"schema_version":1,"feedback_transition_v1":null}),
            "feedback_capability_invalid",
        ),
        (
            serde_json::json!({"feedback_transition_v1":1}),
            "feedback_capability_invalid",
        ),
        (serde_json::json!([1, 1]), "feedback_capability_invalid"),
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        Mock::given(method("GET"))
            .and(path_matcher("/api/feedback/capabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let out = oak(
            work.path(),
            home.path(),
            &[
                "feedback",
                "transition",
                "fb-165",
                "--expected-revision",
                "user-token",
                "--status",
                "planned",
                "--notes",
                "PRIVATE-NOTE",
                "--json",
            ],
        );
        assert_eq!(code(&out), 1, "{}", stderr(&out));
        let receipt: serde_json::Value = serde_json::from_str(&stdout(&out))
            .unwrap_or_else(|_| panic!("missing JSON error for {body}: {}", stderr(&out)));
        assert_eq!(receipt["schema_version"], 1);
        assert_eq!(receipt["error"]["code"], expected_code);
        assert_eq!(
            receipt["error"]["feedback_transition"]["transition_sent"],
            false
        );
        assert_eq!(
            receipt["error"]["feedback_transition"]["outcome"],
            "not_sent"
        );
        assert!(!stdout(&out).contains("PRIVATE"));
        assert!(!stderr(&out).contains("PRIVATE"));
        if expected_code == "feedback_transition_unavailable" {
            assert!(receipt["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not advertised"));
            assert!(!receipt["error"]["message"]
                .as_str()
                .unwrap()
                .contains("invalid"));
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn transition_capability_transport_failures_are_distinct_from_disabled() {
    for (status, body, expected_code) in [
        (404, "PRIVATE".into(), "feedback_capability_unavailable"),
        (405, "PRIVATE".into(), "feedback_capability_unavailable"),
        (401, "PRIVATE".into(), "feedback_capability_unauthorized"),
        (403, "PRIVATE".into(), "feedback_capability_unauthorized"),
        (302, "PRIVATE".into(), "feedback_capability_redirect"),
        (503, "PRIVATE".into(), "feedback_capability_request_failed"),
        (
            200,
            "<html>PRIVATE</html>".into(),
            "feedback_capability_invalid",
        ),
        (
            200,
            "x".repeat(1024 * 1024 + 1),
            "feedback_capability_invalid",
        ),
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        Mock::given(method("GET"))
            .and(path_matcher("/api/feedback/capabilities"))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_string(body)
                    .insert_header("Location", format!("{}/PRIVATE-REDIRECT", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        let out = oak(
            work.path(),
            home.path(),
            &[
                "feedback",
                "transition",
                "fb-165",
                "--expected-revision",
                "user-token",
                "--status",
                "planned",
                "--json",
            ],
        );
        assert_eq!(code(&out), 1);
        let error: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(error["error"]["code"], expected_code);
        assert_eq!(
            error["error"]["feedback_transition"]["transition_sent"],
            false
        );
        assert_eq!(error["error"]["feedback_transition"]["outcome"], "not_sent");
        assert!(!stdout(&out).contains("PRIVATE"));
        assert!(!stderr(&out).contains("PRIVATE"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn transition_disabled_human_guidance_does_not_call_valid_omission_malformed() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback/capabilities"))
        // This is the exact server response while global transitions are off.
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"schema_version":1})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
            "--status",
            "planned",
        ],
    );
    assert_eq!(code(&out), 1);
    assert!(stdout(&out).is_empty());
    assert!(stderr(&out).contains("not advertised"));
    assert!(stderr(&out).contains("server operator"));
    assert!(!stderr(&out).contains("invalid"));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn transition_unsupported_capability_never_resolves_or_posts() {
    for (status, body) in [
        (404, serde_json::json!({"error":"PRIVATE"})),
        (403, serde_json::json!({"error":"PRIVATE"})),
        (200, serde_json::json!({"schema_version":1})),
        (
            200,
            serde_json::json!({"schema_version":1,"feedback_transition_v1":0}),
        ),
        (
            200,
            serde_json::json!({"schema_version":1,"feedback_transition_v1":"1"}),
        ),
        (
            200,
            serde_json::json!({"schema_version":2,"feedback_transition_v1":1}),
        ),
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        Mock::given(method("GET"))
            .and(path_matcher("/api/feedback/capabilities"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let out = oak(
            work.path(),
            home.path(),
            &[
                "feedback",
                "transition",
                "fb-165",
                "--expected-revision",
                "user-token",
                "--status",
                "planned",
                "--json",
            ],
        );
        assert_eq!(code(&out), 1, "{}", stderr(&out));
        assert!(!stdout(&out).contains("PRIVATE"));
        assert!(!stderr(&out).contains("PRIVATE"));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "unsupported must not fall back or resolve"
        );
    }
}

#[tokio::test]
async fn transition_noop_and_clear_notes_keep_distinct_payloads_and_parent_flags() {
    for clear in [false, true] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        transition_reads(&server).await;
        let mut expected = serde_json::json!({"protocol":"feedback_transition_v1","expected_revision":"user-token"});
        if clear {
            expected["admin_notes"] = serde_json::Value::Null;
        } else {
            expected["status"] = serde_json::json!("planned");
        }
        Mock::given(method("POST"))
            .and(path_matcher(format!("/api/feedback/{ITEM_ID}/transition")))
            .and(body_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(transition_receipt(false)))
            .expect(1)
            .mount(&server)
            .await;
        let remote = server.uri();
        let mut args = vec![
            "feedback",
            "--json",
            "--server",
            &remote,
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
        ];
        if clear {
            args.push("--clear-notes");
        } else {
            args.extend(["--status", "planned"]);
        }
        let out = oak(work.path(), home.path(), &args);
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        let receipt: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(receipt["changed"], false);
        assert_eq!(receipt["revision"], "user-token");
        assert!(!stdout(&out).contains("PRIVATE"));
    }
}

#[tokio::test]
async fn transition_mismatched_or_ambiguous_receipts_are_unconfirmed_without_retry() {
    for fault in [
        "identity",
        "number",
        "previous",
        "revision",
        "changed",
        "status",
        "protocol",
        "schema",
        "notes",
        "malformed",
        "oversized",
        "server_error",
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        transition_reads(&server).await;
        let mut receipt = transition_receipt(true);
        match fault {
            "identity" => receipt["item"]["id"] = serde_json::json!("wrong-id"),
            "number" => receipt["item"]["number"] = serde_json::json!(166),
            "previous" => receipt["previous_revision"] = serde_json::json!("newer-observation"),
            "revision" => receipt["item"]["revision"] = serde_json::json!("different"),
            "changed" => receipt["changed"] = serde_json::json!(false),
            "status" => receipt["item"]["status"] = serde_json::json!("done"),
            "protocol" => receipt["protocol"] = serde_json::json!("other"),
            "schema" => receipt["schema_version"] = serde_json::json!(2),
            "notes" => receipt["admin_notes"] = serde_json::json!("PRIVATE-NOT-CLEARED"),
            _ => {}
        }
        let response = match fault {
            "malformed" => ResponseTemplate::new(200).set_body_string("PRIVATE-MALFORMED"),
            "oversized" => ResponseTemplate::new(200).set_body_string("x".repeat(1024 * 1024 + 1)),
            "server_error" => ResponseTemplate::new(503).set_body_string("PRIVATE-SERVER"),
            _ => ResponseTemplate::new(200).set_body_json(receipt),
        };
        Mock::given(method("POST"))
            .and(path_matcher(format!("/api/feedback/{ITEM_ID}/transition")))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let out = oak(
            work.path(),
            home.path(),
            &[
                "feedback",
                "transition",
                "fb-165",
                "--expected-revision",
                "user-token",
                "--status",
                "planned",
                "--clear-notes",
                "--json",
            ],
        );
        assert_eq!(code(&out), 1, "fault={fault}: {}", stderr(&out));
        let error: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(error["error"]["code"], "feedback_transition_unconfirmed");
        assert_eq!(
            error["error"]["feedback_transition"]["transition_sent"],
            true
        );
        assert_eq!(
            error["error"]["feedback_transition"]["outcome"],
            "unconfirmed"
        );
        assert!(error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UNCONFIRMED"));
        assert!(error["error"]["recommended_next_commands"][0]
            .as_str()
            .unwrap()
            .contains("feedback show"));
        assert!(!stderr(&out).contains("PRIVATE"));
        assert!(!stdout(&out).contains("PRIVATE"));
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "POST")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn competing_transitions_keep_the_original_token_and_do_not_retry_conflict() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    transition_reads(&server).await;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    Mock::given(method("POST")).and(path_matcher(format!("/api/feedback/{ITEM_ID}/transition")))
        .and(body_json(serde_json::json!({"protocol":"feedback_transition_v1","expected_revision":"user-token","status":"planned"})))
        .respond_with(move |_: &wiremock::Request| {
            if observed.fetch_add(1,std::sync::atomic::Ordering::SeqCst)==0 {
                ResponseTemplate::new(200).set_body_json(transition_receipt(true))
            } else {ResponseTemplate::new(412).set_body_json(serde_json::json!({"error":"revision_conflict","revision":"result-token","admin_notes":"PRIVATE-CONFLICT"}))}
        }).expect(2).mount(&server).await;
    let outputs = std::thread::scope(|scope| {
        let run = || {
            oak(
                work.path(),
                home.path(),
                &[
                    "feedback",
                    "transition",
                    "fb-165",
                    "--expected-revision",
                    "user-token",
                    "--status",
                    "planned",
                    "--json",
                ],
            )
        };
        let a = scope.spawn(run);
        let b = scope.spawn(run);
        [a.join().unwrap(), b.join().unwrap()]
    });
    let mut codes = outputs.iter().map(code).collect::<Vec<_>>();
    codes.sort();
    assert_eq!(codes, vec![0, 1]);
    let failed = outputs.iter().find(|output| code(output) == 1).unwrap();
    let error: serde_json::Value = serde_json::from_str(&stdout(failed)).unwrap();
    assert_eq!(error["error"]["code"], "revision_conflict");
    assert_eq!(
        error["error"]["feedback_transition"]["transition_sent"],
        true
    );
    assert_eq!(error["error"]["feedback_transition"]["outcome"], "rejected");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("reconcile"));
    assert!(!stderr(failed).contains("PRIVATE"));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn transition_invalid_arguments_are_rejected_before_any_request() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    let long_notes = "x".repeat(20_001);
    let long_revision = "r".repeat(129);
    for args in [
        vec![
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
        ],
        vec![
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
            "--status",
            "all",
        ],
        vec![
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            &long_revision,
            "--clear-notes",
        ],
        vec![
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
            "--notes",
            &long_notes,
        ],
        vec![
            "feedback",
            "transition",
            "fb-165",
            "--expected-revision",
            "user-token",
            "--notes",
            "PRIVATE",
            "--clear-notes",
        ],
    ] {
        let out = oak(work.path(), home.path(), &args);
        assert_eq!(code(&out), 2, "{}", stderr(&out));
        assert!(!stderr(&out).contains("PRIVATE"));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn inventory_revision_is_optional_but_validated_for_show_and_list() {
    for revision in [
        None,
        Some(serde_json::json!("opaque-token")),
        Some(serde_json::json!("bad\nrevision")),
        Some(serde_json::json!(12)),
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        let mut item = inventory_item();
        if let Some(revision) = &revision {
            item["revision"] = revision.clone();
        }
        let mut page = inventory_page();
        page["items"] = serde_json::json!([item]);
        page["next_cursor"] = serde_json::Value::Null;
        Mock::given(method("GET"))
            .and(path_matcher("/api/feedback/inventory"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path_matcher("/api/feedback/fb-165"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"schema_version":1,"scope":{"kind":"platform_admin"},"consistency":"live_keyset","redaction":"reporter_metadata_omitted","item":item}))).mount(&server).await;
        for args in [
            vec!["feedback", "list", "--json"],
            vec!["feedback", "show", "fb-165", "--json"],
        ] {
            let out = oak(work.path(), home.path(), &args);
            let valid = revision.is_none() || revision == Some(serde_json::json!("opaque-token"));
            assert_eq!(code(&out), if valid { 0 } else { 1 }, "{}", stderr(&out));
            if valid {
                assert_eq!(stdout(&out).contains("opaque-token"), revision.is_some());
            }
            assert!(!stdout(&out).contains("PRIVATE"));
        }
    }
}

#[tokio::test]
async fn inventory_list_preserves_flag_placement_and_omits_unknown_fields() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback/inventory"))
        .and(query_param("status", "planned"))
        .and(query_param("limit", "2"))
        .and(query_param("cursor", "beef"))
        .respond_with(ResponseTemplate::new(200).set_body_json(inventory_page()))
        .expect(2)
        .mount(&server)
        .await;
    for args in [
        vec![
            "feedback",
            "--json",
            "--server",
            &server.uri(),
            "list",
            "--status",
            "planned",
            "--limit",
            "2",
            "--cursor",
            "beef",
        ],
        vec![
            "feedback",
            "list",
            "--json",
            "--server",
            &server.uri(),
            "--status",
            "planned",
            "--limit",
            "2",
            "--cursor",
            "beef",
        ],
    ] {
        let out = oak(work.path(), home.path(), &args);
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        let text = stdout(&out);
        assert!(!text.contains("PRIVATE"));
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["items"][0]["number"], 165);
        assert!(value["recommended_next_commands"][0]
            .as_str()
            .unwrap()
            .contains(&server.uri()));
        assert!(value["recommended_next_commands"][0]
            .as_str()
            .unwrap()
            .contains("--cursor abcd"));
    }
}

#[tokio::test]
async fn inventory_show_uses_direct_reference_and_effective_remote() {
    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    let (work, home) = scene(&origin);
    login(home.path(), &target.uri(), "target-token");
    let mut detail = inventory_page();
    detail.as_object_mut().unwrap().remove("items");
    detail["item"] = inventory_item();
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback/fb-165"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer target-token",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(detail))
        .expect(1)
        .mount(&target)
        .await;
    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "--server",
            &origin.uri(),
            "show",
            "165",
            "--server",
            &target.uri(),
            "--json",
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!stdout(&out).contains("PRIVATE"));
    assert!(origin.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn inventory_method_rejection_is_specific_without_disclosing_server_data() {
    for (args, endpoint) in [
        (
            vec!["feedback", "list", "--json"],
            "/api/feedback/inventory",
        ),
        (
            vec!["feedback", "show", "fb-165", "--json"],
            "/api/feedback/fb-165",
        ),
    ] {
        // Classification uses only405, never inferred route age, auth status,
        // or Allow parsing. Even contradictory or malformed headers stay inert.
        for allow in [
            Some("PATCH"),
            Some("GET, PATCH"),
            Some("PRIVATE-MALFORMED;??"),
            None,
        ] {
            let server = MockServer::start().await;
            let (work, home) = scene(&server);
            let mut response = ResponseTemplate::new(405)
                .insert_header("X-Private", "PRIVATE-HEADER")
                .set_body_string("PRIVATE-BODY admin-token-for-this-server");
            if let Some(value) = allow {
                response = response.insert_header("Allow", value);
            }
            Mock::given(method("GET"))
                .and(path_matcher(endpoint))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let out = oak(work.path(), home.path(), &args);
            assert_eq!(code(&out), 1);
            let envelope: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
            let error = envelope["error"]["message"].as_str().unwrap();
            assert!(stderr(&out).is_empty());
            assert!(error.contains("feedback GET request rejected (HTTP 405 Method Not Allowed)"));
            assert!(error.contains("does not establish whether credentials are valid"));
            assert!(error.contains("No legacy fallback was attempted"));
            for secret in [
                "PRIVATE",
                "admin-token-for-this-server",
                CHECKOUT_KEY,
                "PATCH",
            ] {
                assert!(!error.contains(secret));
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method.as_str(), "GET");
            assert_eq!(requests[0].url.path(), endpoint);
        }
    }
}

#[tokio::test]
async fn inventory_failure_diagnostics_never_echo_response_or_fall_back() {
    for (status, body) in [
        (404, "PRIVATE-TEXT"),
        (500, "PRIVATE-TEXT"),
        (200, "{\"items\":\"PRIVATE-TEXT\"}"),
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        Mock::given(method("GET"))
            .and(path_matcher("/api/feedback/inventory"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let out = oak(work.path(), home.path(), &["feedback", "list", "--json"]);
        assert_eq!(code(&out), 1, "{}", stderr(&out));
        let envelope: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        let error = envelope["error"]["message"].as_str().unwrap();
        assert!(stderr(&out).is_empty());
        assert!(!error.contains("PRIVATE"));
        if status == 404 {
            assert!(error.contains("unsupported or unauthorized"));
            assert!(!error.contains("GET request rejected"));
        }
        if status == 500 {
            assert!(error.contains("feedback inventory request failed: HTTP 500"));
            assert!(!error.contains("GET request rejected"));
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn inventory_rejects_usage_and_never_uses_checkout_credentials() {
    let server = MockServer::start().await;
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fixture_repo(work.path(), &server.uri());
    for args in [
        vec!["feedback", "list", "--limit", "101"],
        vec!["feedback", "list", "--status", "nope"],
        vec!["feedback", "list", "--cursor", "invalid"],
        vec!["feedback", "show", "0"],
        vec!["feedback", "list"],
    ] {
        let out = oak(work.path(), home.path(), &args);
        assert_eq!(code(&out), 2, "{}", stderr(&out));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

// --- harness ---------------------------------------------------------------

/// Run `oak` in `dir` with a private `HOME`, no ambient Oak credentials, and
/// no update check. Returns the finished process, never panicking on a
/// non-zero exit — failure paths are the point of half these tests.
fn oak(dir: &Path, home: &Path, args: &[&str]) -> Output {
    oak_env(dir, home, args, &[])
}

fn oak_env(dir: &Path, home: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oak"));
    command
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_AUTHOR", "tester")
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .env_remove("OAK_EMAIL")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .stdin(std::process::Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("oak binary should run")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn code(out: &Output) -> i32 {
    out.status
        .code()
        .expect("oak should exit, not be signalled")
}

/// A minimal on-disk repo `resolve::resolve` can find, on branch
/// `tester-fb`, linked to `remote` as `oak/oak` — **and carrying a
/// repository `ApiKey`**. That key is deliberate: the link/unlink path must
/// never reach for it, and it can only be proven not to if it is there.
fn fixture_repo(dir: &Path, remote: &str) {
    let oak_dir = dir.join(".oak");
    std::fs::create_dir_all(&oak_dir).unwrap();
    let repo = SqliteRepository::open(&oak_dir.join("oak.db")).unwrap();
    repo.store_branch(&Branch::new(
        "tester-fb".to_string(),
        None,
        Some("main".to_string()),
    ))
    .unwrap();
    repo.set_current_branch("tester-fb").unwrap();
    repo.set_metadata(MetadataKey::RemoteUrl, remote).unwrap();
    repo.set_metadata(MetadataKey::RepoOwner, "oak").unwrap();
    repo.set_metadata(MetadataKey::RepoName, "oak").unwrap();
    repo.set_metadata(MetadataKey::ApiKey, CHECKOUT_KEY)
        .unwrap();
}

/// Write `~/.config/oak/credentials` for `server` — what `oak login --server
/// <server>` would have left behind.
fn login(home: &Path, server: &str, token: &str) {
    let dir = home.join(".config/oak");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("credentials"),
        serde_json::json!([{"server": server, "token": token, "username": "tester"}]).to_string(),
    )
    .unwrap();
}

/// A checkout plus a logged-in home for one server — the ordinary setup.
fn scene(server: &MockServer) -> (tempfile::TempDir, tempfile::TempDir) {
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    fixture_repo(work.path(), &server.uri());
    login(home.path(), &server.uri(), "admin-token-for-this-server");
    (work, home)
}

/// The `GET /api/feedback?status=all` payload. Rows carry a `links` array
/// the CLI ignores while resolving `fb-N`, and one row is spam-marked — the
/// server hides those from the default export, so an item only appears here
/// at all because the CLI asked for every status.
fn feedback_list() -> serde_json::Value {
    serde_json::json!([
        {"id": "aaaabbbbccccddddeeeeffff0000", "number": 164, "ref": "fb-164", "links": []},
        {"id": ITEM_ID, "number": 165, "ref": "fb-165", "title": "link feedback to branches",
         "status": "spam", "links": []},
    ])
}

/// Mount the `fb-N` lookup — and require `status=all` on it. Every test that
/// names an item by number therefore also asserts that query, because a
/// request without it matches no mock and the command fails.
async fn mount_lookup(server: &MockServer, times: u64) {
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback"))
        .and(query_param("status", "all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feedback_list()))
        .expect(times)
        .mount(server)
        .await;
}

fn link_json(id: &str, branch: Option<&str>, commit: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "feedback_id": ITEM_ID,
        "repo_owner": "oak",
        "repo_name": "oak",
        "branch": branch,
        "commit_hash": commit,
        "link_type": if branch.is_some() { "branch" } else { "commit" },
        "created_at": "2026-07-31T12:00:00Z",
        "created_by": "tester",
    })
}

/// Mount `GET /api/feedback/{id}/links` returning exactly these links.
async fn mount_links(server: &MockServer, links: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(links)))
        .mount(server)
        .await;
}

async fn mount_delete(server: &MockServer, link_id: &str, times: u64) {
    Mock::given(method("DELETE"))
        .and(path_matcher(format!(
            "/api/feedback/{ITEM_ID}/links/{link_id}"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "ok"})))
        .expect(times)
        .mount(server)
        .await;
}

/// Every `Authorization` header value the server was sent, across all
/// requests — the wire, as the server saw it.
async fn authorizations(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|req| req.headers.get("authorization").cloned())
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect()
}

/// A 127.0.0.1 port with nothing listening on it — a connection there fails
/// at the transport, without any risk of reaching a real host.
fn dead_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

// --- link: every request shape ---------------------------------------------

#[tokio::test]
async fn link_defaults_repo_and_branch_to_the_current_checkout() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .and(body_json(serde_json::json!({
            "repo_owner": "oak",
            "repo_name": "oak",
            "branch": "tester-fb",
            "link_type": "branch",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-1",
            Some("tester-fb"),
            None,
        )))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(work.path(), home.path(), &["feedback", "link", "fb-165"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "fb-165 linked to oak/oak@tester-fb.");
}

#[tokio::test]
async fn link_by_raw_id_skips_the_lookup() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 0).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-9",
            Some("other"),
            None,
        )))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "link", ITEM_ID, "--branch", "other"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), format!("{ITEM_ID} linked to oak/oak@other."));
}

#[tokio::test]
async fn link_with_commit_only_files_a_commit_link() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    // Exact body: `--commit` alone must not pick up the current branch.
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .and(body_json(serde_json::json!({
            "repo_owner": "acme",
            "repo_name": "widgets",
            "commit_hash": "ec1d378a00",
            "link_type": "commit",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-2",
            None,
            Some("ec1d378a00"),
        )))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "link",
            "fb-165",
            "--commit",
            "ec1d378a00",
            "--repo",
            "acme/widgets",
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "fb-165 linked to acme/widgets commit ec1d378a00."
    );
}

#[tokio::test]
async fn link_with_branch_and_commit_records_both() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .and(body_json(serde_json::json!({
            "repo_owner": "oak",
            "repo_name": "oak",
            "branch": "tester-fb",
            "commit_hash": "ec1d378a00",
            "link_type": "branch",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-3",
            Some("tester-fb"),
            Some("ec1d378a00"),
        )))
        .expect(1)
        .mount(&server)
        .await;

    // `--commit` alone would file a commit-only link; naming the branch too
    // is what records both on one `branch` link.
    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "link",
            "fb-165",
            "--branch",
            "tester-fb",
            "--commit",
            "ec1d378a00",
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "fb-165 linked to oak/oak@tester-fb (ec1d378a00)."
    );
}

#[tokio::test]
async fn explicit_repo_flag_overrides_the_checkout() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .and(body_partial_json(serde_json::json!({
            "repo_owner": "acme",
            "repo_name": "widgets",
            "branch": "release",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-4",
            Some("release"),
            None,
        )))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "link",
            "fb-165",
            "--repo",
            "acme/widgets",
            "--branch",
            "release",
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "fb-165 linked to acme/widgets@release.");
}

/// The lookup asks for `?status=all`, so an item the server marks as spam is
/// still addressable by an administrator. Only a `status=all` request
/// matches the mounted mock; anything else 404s and the command fails.
#[tokio::test]
async fn a_spam_marked_item_is_still_reachable_by_number() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback"))
        .and(query_param("status", "all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feedback_list()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-1",
            Some("tester-fb"),
            None,
        )))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(work.path(), home.path(), &["feedback", "link", "fb-165"]);
    assert_eq!(
        code(&out),
        0,
        "fb-165 is spam-marked; without status=all it would be unaddressable: {}",
        stderr(&out)
    );
}

// --- --json envelopes -------------------------------------------------------

#[tokio::test]
async fn link_json_is_self_describing_and_its_undo_command_is_runnable() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 2).await;
    let mut created = link_json("lnk-1", Some("tester-fb"), None);
    created["source"] = serde_json::json!("manual");
    created["a_field_this_cli_predates"] = serde_json::json!("kept");
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(created))
        .mount(&server)
        .await;
    mount_links(
        &server,
        vec![
            link_json("lnk-1", Some("tester-fb"), None),
            link_json("lnk-2", Some("tester-fb"), None),
        ],
    )
    .await;
    mount_delete(&server, "lnk-1", 1).await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "link", "fb-165", "--json"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let payload: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(payload["schema_version"], 1);
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["feedback_id"], ITEM_ID);
    assert_eq!(payload["feedback_ref"], "fb-165");
    assert_eq!(payload["link"]["link_type"], "branch");
    assert_eq!(
        payload["link"]["source"], "manual",
        "the server's `source` is surfaced verbatim"
    );
    assert_eq!(
        payload["link"]["a_field_this_cli_predates"], "kept",
        "unknown server fields pass through untouched"
    );

    // The promise is not that the string looks right — it is that running it
    // undoes the link. Note the item now has *two* links to that same
    // branch, so a repo+branch undo would be ambiguous; --link-id is not.
    let undo = payload["recommended_next_commands"][0].as_str().unwrap();
    assert_eq!(
        undo,
        format!(
            "oak feedback unlink fb-165 --link-id lnk-1 --server {}",
            server.uri()
        )
    );
    let args: Vec<&str> = undo.split_whitespace().skip(1).collect();
    let replay = oak(work.path(), home.path(), &args);
    assert_eq!(
        code(&replay),
        0,
        "the undo command must work verbatim: {}",
        stderr(&replay)
    );
    assert_eq!(stdout(&replay), "fb-165 unlinked from link lnk-1.");
}

#[tokio::test]
async fn unlink_json_reports_the_link_it_removed() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    mount_links(&server, vec![link_json("lnk-1", Some("tester-fb"), None)]).await;
    mount_delete(&server, "lnk-1", 1).await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--json"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let payload: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(payload["schema_version"], 1);
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["removed_link_id"], "lnk-1");
    assert_eq!(payload["removed"]["branch"], "tester-fb");
    assert_eq!(
        payload["recommended_next_commands"][0],
        format!(
            "oak feedback link fb-165 --repo oak/oak --branch tester-fb --server {}",
            server.uri()
        )
    );
}

// --- argument placement -----------------------------------------------------

/// `--remote` and `--json` are declared on both the parent and the
/// subcommand and combined at dispatch, so where they are typed cannot
/// change what happens.
#[tokio::test]
async fn remote_and_json_are_identical_before_or_after_the_subcommand() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    // No checkout remote at all: --remote is the only thing pointing at the
    // server, so a dropped flag cannot accidentally still work.
    fixture_repo(work.path(), "https://unused.example");
    login(home.path(), &server.uri(), "admin-token-for-this-server");
    mount_lookup(&server, 2).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-1",
            Some("tester-fb"),
            None,
        )))
        .expect(2)
        .mount(&server)
        .await;

    let uri = server.uri();
    let before = oak(
        work.path(),
        home.path(),
        &["feedback", "--json", "--server", &uri, "link", "fb-165"],
    );
    let after = oak(
        work.path(),
        home.path(),
        &["feedback", "link", "fb-165", "--json", "--server", &uri],
    );

    assert_eq!(code(&before), 0, "{}", stderr(&before));
    assert_eq!(code(&after), 0, "{}", stderr(&after));
    assert_eq!(
        stdout(&before),
        stdout(&after),
        "flag placement must not change the output"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdout(&before)).unwrap()["schema_version"],
        1
    );
}

#[tokio::test]
async fn unlink_remote_and_json_are_identical_before_or_after_the_subcommand() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    fixture_repo(work.path(), "https://unused.example");
    login(home.path(), &server.uri(), "admin-token-for-this-server");
    mount_lookup(&server, 2).await;
    mount_links(&server, vec![link_json("lnk-1", Some("tester-fb"), None)]).await;
    mount_delete(&server, "lnk-1", 2).await;

    let uri = server.uri();
    let before = oak(
        work.path(),
        home.path(),
        &["feedback", "--json", "--server", &uri, "unlink", "fb-165"],
    );
    let after = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--json", "--server", &uri],
    );
    assert_eq!(code(&before), 0, "{}", stderr(&before));
    assert_eq!(code(&after), 0, "{}", stderr(&after));
    assert_eq!(stdout(&before), stdout(&after));
}

/// The submit path is load-bearing: agent instructions tell agents to run
/// `oak feedback -m "..."`. Adding subcommands must not have
/// changed one byte of what that sends.
#[tokio::test]
async fn bare_feedback_still_submits_unchanged() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    Mock::given(method("POST"))
        .and(path_matcher("/api/feature-requests/cli"))
        .and(body_partial_json(serde_json::json!({
            "body": "the editor flow is great",
            "name": "tester",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "abc", "ref": "fb-900", "status": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "-m",
            "the editor flow is great",
            "--server",
            &server.uri(),
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "Feedback sent — filed as fb-900. Thank you!");
}

#[tokio::test]
async fn the_feature_request_alias_and_json_flag_still_work() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    Mock::given(method("POST"))
        .and(path_matcher("/api/feature-requests/cli"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "abc", "ref": "fb-901", "status": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &[
            "feature-request",
            "-m",
            "dark mode",
            "--json",
            "--server",
            &server.uri(),
        ],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let payload: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(payload["ref"], "fb-901");
}

/// The other half of the old contract: a non-interactive caller with no
/// message exits 2 rather than blocking on an editor.
#[tokio::test]
async fn bare_feedback_without_a_message_still_exits_two() {
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    let out = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "--server",
            &format!("http://127.0.0.1:{}", dead_port()),
        ],
    );
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("No message provided"),
        "{}",
        stderr(&out)
    );
}

// --- unlink: every selector -------------------------------------------------

#[tokio::test]
async fn unlink_by_link_id_deletes_exactly_that_row() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    // Two identical branch links: only the named id may go.
    mount_links(
        &server,
        vec![
            link_json("lnk-1", Some("tester-fb"), None),
            link_json("lnk-2", Some("tester-fb"), None),
        ],
    )
    .await;
    mount_delete(&server, "lnk-2", 1).await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--link-id", "lnk-2"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "fb-165 unlinked from link lnk-2.");
}

#[tokio::test]
async fn unlink_by_commit_reaches_a_commit_only_link() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    mount_links(
        &server,
        vec![
            link_json("lnk-1", Some("tester-fb"), None),
            link_json("lnk-2", None, Some("ec1d378a00")),
        ],
    )
    .await;
    mount_delete(&server, "lnk-2", 1).await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--commit", "ec1d378a00"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "fb-165 unlinked from oak/oak commit ec1d378a00."
    );
}

#[tokio::test]
async fn unlink_by_commit_also_reaches_a_branch_plus_commit_link() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    mount_links(
        &server,
        vec![
            link_json("lnk-1", Some("other"), None),
            link_json("lnk-2", Some("tester-fb"), Some("ec1d378a00")),
        ],
    )
    .await;
    mount_delete(&server, "lnk-2", 1).await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--commit", "EC1D378A00"],
    );
    assert_eq!(
        code(&out),
        0,
        "a branch link filed with a commit must still be reachable by that commit: {}",
        stderr(&out)
    );
}

#[tokio::test]
async fn unlink_by_branch_resolves_the_link_id() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    mount_links(
        &server,
        vec![
            link_json("lnk-7", Some("some-other-branch"), None),
            link_json("lnk-1", Some("tester-fb"), None),
        ],
    )
    .await;
    mount_delete(&server, "lnk-1", 1).await;

    let out = oak(work.path(), home.path(), &["feedback", "unlink", "fb-165"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "fb-165 unlinked from oak/oak@tester-fb.");
}

/// Ambiguity is a dead end only if the error is a dead end. It must name the
/// candidates' link ids and hand back commands that resolve them — and it
/// must delete nothing in the meantime.
#[tokio::test]
async fn unlink_ambiguity_lists_link_ids_and_runnable_commands() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 2).await;
    mount_links(
        &server,
        vec![
            link_json("lnk-1", Some("tester-fb"), None),
            link_json("lnk-2", Some("tester-fb"), Some("ec1d378a00")),
        ],
    )
    .await;
    mount_delete(&server, "lnk-2", 1).await;

    let out = oak(work.path(), home.path(), &["feedback", "unlink", "fb-165"]);
    assert_eq!(code(&out), 1, "ambiguity must not be guessed at");
    let err = stderr(&out);
    assert!(err.contains("has 2 links to oak/oak@tester-fb"), "{err}");
    assert!(err.contains("lnk-1"), "{err}");
    assert!(err.contains("lnk-2"), "{err}");
    assert!(
        err.contains("oak feedback unlink fb-165 --link-id lnk-2"),
        "the way out must be spelled as a command: {err}"
    );
    assert!(stdout(&out).is_empty(), "--json stdout stays clean");

    // And the offered command actually resolves it (the DELETE mock above
    // expects exactly this one call).
    let replay = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--link-id", "lnk-2"],
    );
    assert_eq!(code(&replay), 0, "{}", stderr(&replay));
}

#[tokio::test]
async fn unlink_with_no_match_names_what_the_item_is_linked_to() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    mount_links(
        &server,
        vec![link_json("lnk-7", Some("other-branch"), None)],
    )
    .await;
    mount_delete(&server, "lnk-7", 0).await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--branch", "nope"],
    );
    assert_eq!(code(&out), 1);
    let err = stderr(&out);
    assert!(err.contains("has no link to oak/oak@nope"), "{err}");
    assert!(err.contains("It is linked to:"), "{err}");
    assert!(err.contains("other-branch"), "{err}");
}

#[tokio::test]
async fn unlink_with_an_unknown_link_id_deletes_nothing() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;
    mount_links(&server, vec![link_json("lnk-1", Some("tester-fb"), None)]).await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "unlink", "fb-165", "--link-id", "lnk-404"],
    );
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("has no link to link lnk-404"),
        "{}",
        stderr(&out)
    );
}

/// The three selectors are mutually exclusive — clap rejects the
/// combination before anything is sent.
#[tokio::test]
async fn unlink_rejects_two_selectors_at_once() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);

    for args in [
        vec![
            "feedback",
            "unlink",
            "fb-165",
            "--link-id",
            "lnk-1",
            "--branch",
            "x",
        ],
        vec![
            "feedback",
            "unlink",
            "fb-165",
            "--link-id",
            "lnk-1",
            "--commit",
            "abc",
        ],
        vec![
            "feedback", "unlink", "fb-165", "--branch", "x", "--commit", "abc",
        ],
    ] {
        let out = oak(work.path(), home.path(), &args);
        assert_ne!(code(&out), 0, "{args:?} should be rejected");
    }
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "a rejected invocation must not talk to the server"
    );
}

// --- failure paths ----------------------------------------------------------

#[tokio::test]
async fn a_non_admin_404_reads_as_not_authorized() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    // The links API answers everyone who is not an admin with a quiet 404.
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let out = oak(work.path(), home.path(), &["feedback", "link", "fb-165"]);
    assert_eq!(code(&out), 1);
    let err = stderr(&out);
    assert!(err.contains("not authorized (or unknown item)"), "{err}");
    assert!(err.contains("admin-only"), "{err}");
}

#[tokio::test]
async fn an_unknown_item_number_says_which_number() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    mount_lookup(&server, 1).await;

    let out = oak(work.path(), home.path(), &["feedback", "link", "fb-999"]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("no feedback item fb-999"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test]
async fn a_transport_failure_names_the_remote() {
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    let remote = format!("http://127.0.0.1:{}", dead_port());
    fixture_repo(work.path(), &remote);
    login(home.path(), &remote, "admin-token-for-this-server");

    let out = oak(work.path(), home.path(), &["feedback", "link", "fb-165"]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains(&format!("could not reach {remote}")),
        "{}",
        stderr(&out)
    );
}

#[tokio::test]
async fn a_garbled_response_body_is_reported_not_panicked_on() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>not json</html>"))
        .mount(&server)
        .await;

    let out = oak(work.path(), home.path(), &["feedback", "link", "fb-165"]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("could not parse the server's response"),
        "{}",
        stderr(&out)
    );
}

// --- credential isolation ---------------------------------------------------

/// With no credential for the effective remote, both commands fail *before*
/// opening a connection — the server sees nothing at all.
#[tokio::test]
async fn a_missing_credential_fails_before_any_request_is_sent() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    fixture_repo(work.path(), &server.uri());
    // No ~/.config/oak/credentials, no OAK_API_KEY — only the checkout's ApiKey,
    // which this path is not allowed to use.

    for verb in ["link", "unlink"] {
        let out = oak(work.path(), home.path(), &["feedback", verb, "fb-165"]);
        assert_eq!(code(&out), 2, "{verb}: {}", stderr(&out));
        let err = stderr(&out);
        assert!(err.contains("no credential for"), "{verb}: {err}");
        assert!(err.contains("oak login"), "{verb}: {err}");
    }
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "nothing may be sent before a credential for this remote is in hand"
    );
}

/// The positive control for the test below: when a credential *is* stored
/// for the remote being called, that is the token that goes out.
#[tokio::test]
async fn the_effective_remotes_own_credential_is_the_one_sent() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    fixture_repo(work.path(), "https://origin.example");
    login(home.path(), &server.uri(), "token-for-this-server");
    mount_lookup(&server, 1).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-1",
            Some("tester-fb"),
            None,
        )))
        .mount(&server)
        .await;

    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "link", "fb-165", "--server", &server.uri()],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let sent = authorizations(&server).await;
    assert!(!sent.is_empty());
    assert!(
        sent.iter().all(|h| h == "Bearer token-for-this-server"),
        "{sent:?}"
    );
    assert!(
        !sent.iter().any(|h| h.contains(CHECKOUT_KEY)),
        "the checkout's own key is never what identifies you to a remote: {sent:?}"
    );
}

/// **The hostile-server case.** A checkout holds an `ApiKey` minted by its
/// origin (server A), and the operator is logged in to A. They then point
/// `--remote` at a server they do not control (server B) — a typo, a copied
/// command, a malicious suggestion.
///
/// B is set up to accept and answer *anything*, so if the CLI were willing
/// to send A's token the command would appear to succeed and B would walk
/// away with it. The assertions are that it does not: B receives **zero**
/// requests, A's secret appears nowhere on B's wire, and the command fails
/// closed with exit 2 before a connection is opened. Both `link` and
/// `unlink` are checked, because they take different paths to the network.
#[tokio::test]
async fn a_checkout_credential_is_never_sent_to_an_overridden_remote() {
    let origin = MockServer::start().await; // server A — the checkout's own
    let hostile = MockServer::start().await; // server B — someone else's

    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    fixture_repo(work.path(), &origin.uri()); // repo ApiKey = CHECKOUT_KEY
    login(home.path(), &origin.uri(), CHECKOUT_KEY); // and a login for A

    // B answers everything, so nothing but the CLI's own refusal can stop a
    // request from succeeding there.
    Mock::given(|_: &wiremock::Request| true)
        .respond_with(ResponseTemplate::new(200).set_body_json(feedback_list()))
        .mount(&hostile)
        .await;

    for verb in ["link", "unlink"] {
        let out = oak(
            work.path(),
            home.path(),
            &["feedback", verb, "fb-165", "--server", &hostile.uri()],
        );
        assert_eq!(
            code(&out),
            2,
            "{verb} must fail closed against an unknown remote: {}",
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("no credential for"),
            "{verb}: {}",
            stderr(&out)
        );
    }

    let seen = hostile.received_requests().await.unwrap_or_default();
    assert!(
        seen.is_empty(),
        "the hostile server must not have been contacted at all, got {} request(s)",
        seen.len()
    );

    // Belt and braces: the secret appears nowhere on B's wire — not in a
    // header, not in a body, not in a URL.
    let wire: String = seen
        .iter()
        .map(|req| {
            format!(
                "{} {:?} {}",
                req.url,
                req.headers,
                String::from_utf8_lossy(&req.body)
            )
        })
        .collect();
    assert!(
        !wire.contains(CHECKOUT_KEY),
        "the checkout's credential reached an unrelated host"
    );

    // The origin was never called either — an overridden remote must not
    // fan out to the checkout's own server.
    assert!(origin
        .received_requests()
        .await
        .unwrap_or_default()
        .is_empty());
}

/// `OAK_API_KEY` is the one explicit override, and it is the caller's own
/// decision — so it applies to whatever remote they named.
#[tokio::test]
async fn an_explicit_oak_api_key_is_honored_for_the_named_remote() {
    let server = MockServer::start().await;
    let work = tempfile::TempDir::new().unwrap();
    let home = tempfile::TempDir::new().unwrap();
    fixture_repo(work.path(), "https://origin.example");
    mount_lookup(&server, 1).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-1",
            Some("tester-fb"),
            None,
        )))
        .mount(&server)
        .await;

    let out = oak_env(
        work.path(),
        home.path(),
        &["feedback", "link", "fb-165", "--server", &server.uri()],
        &[("OAK_API_KEY", "explicit-key")],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(authorizations(&server)
        .await
        .iter()
        .all(|h| h == "Bearer explicit-key"));
}

#[tokio::test]
async fn older_status_all_rejection_is_explicit_and_never_mutates() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback"))
        .and(query_param("status", "all"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error":"invalid status"})),
        )
        .mount(&server)
        .await;
    for verb in ["link", "unlink"] {
        let out = oak(
            work.path(),
            home.path(),
            &["feedback", verb, "fb-165", "--json"],
        );
        assert_eq!(code(&out), 1);
        let envelope: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        let error = envelope["error"]["message"].as_str().unwrap();
        assert!(error.contains("status=all"));
        assert!(error.contains("updated feedback API"));
        assert!(stderr(&out).is_empty());
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.method == "GET"));
}

#[tokio::test]
async fn raw_item_id_does_not_require_status_all_lookup() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-raw",
            Some("tester-fb"),
            None,
        )))
        .mount(&server)
        .await;
    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "link", ITEM_ID, "--json"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn legacy_remote_url_secrets_are_not_auth_or_output_material() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    let raw = format!(
        "{}?QA_QUERY#QA_FRAGMENT",
        server
            .uri()
            .replacen("http://", "http://QA_USER:QA_PASSWORD@", 1)
    );
    fixture_repo(work.path(), &raw);
    mount_lookup(&server, 1).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-safe",
            Some("tester-fb"),
            None,
        )))
        .mount(&server)
        .await;
    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "link", "fb-165", "--json"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    for secret in [
        "QA_USER",
        "QA_PASSWORD",
        "QA_QUERY",
        "QA_FRAGMENT",
        "admin-token-for-this-server",
        CHECKOUT_KEY,
    ] {
        assert!(!format!("{}{}", stdout(&out), stderr(&out)).contains(secret));
    }
    assert!(authorizations(&server)
        .await
        .iter()
        .all(|header| header == "Bearer admin-token-for-this-server"));
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| !request.url.as_str().contains("QA_")));
}

#[tokio::test]
async fn server_error_cannot_echo_the_bearer_credential() {
    for token in [
        "admin-token-for-this-server".to_string(),
        "QA_LONG_SECRET".repeat(80),
    ] {
        let server = MockServer::start().await;
        let (work, home) = scene(&server);
        login(home.path(), &server.uri(), &token);
        Mock::given(method("GET"))
            .and(path_matcher("/api/feedback"))
            .respond_with(ResponseTemplate::new(500).set_body_string(format!("diagnostic {token}")))
            .mount(&server)
            .await;
        let out = oak(
            work.path(),
            home.path(),
            &["feedback", "link", "fb-165", "--json"],
        );
        assert_eq!(code(&out), 1);
        let output = format!("{}{}", stdout(&out), stderr(&out));
        assert!(!output.contains("admin-token-for-this-server"));
        assert!(!output.contains("QA_LONG_SECRET"));
    }
}

#[tokio::test]
async fn redirect_never_forwards_credentials_or_prints_sensitive_location() {
    let server = MockServer::start().await;
    let hostile = MockServer::start().await;
    let (work, home) = scene(&server);
    let location = format!("{}/?QA_REDIRECT_SECRET", hostile.uri());
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", location))
        .mount(&server)
        .await;
    let out = oak(
        work.path(),
        home.path(),
        &["feedback", "link", "fb-165", "--json"],
    );
    assert_eq!(code(&out), 1);
    let envelope: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(envelope["error"]["message"]
        .as_str()
        .unwrap()
        .contains("do not follow redirects"));
    assert!(!format!("{}{}", stdout(&out), stderr(&out)).contains("QA_REDIRECT_SECRET"));
    assert!(hostile.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn undo_and_relink_keep_the_overridden_remote() {
    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    let (work, home) = scene(&target);
    fixture_repo(work.path(), &origin.uri());
    std::fs::write(
        home.path().join(".config/oak/credentials"),
        serde_json::json!([
            {"server":origin.uri(),"token":"origin-key","username":"tester"},
            {"server":target.uri(),"token":"target-key","username":"tester"}
        ])
        .to_string(),
    )
    .unwrap();
    mount_lookup(&target, 3).await;
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(link_json(
            "lnk-target",
            Some("tester-fb"),
            None,
        )))
        .expect(2)
        .mount(&target)
        .await;
    mount_links(
        &target,
        vec![link_json("lnk-target", Some("tester-fb"), None)],
    )
    .await;
    mount_delete(&target, "lnk-target", 1).await;
    let linked = oak(
        work.path(),
        home.path(),
        &[
            "feedback",
            "link",
            "fb-165",
            "--server",
            &target.uri(),
            "--json",
        ],
    );
    assert_eq!(code(&linked), 0, "{}", stderr(&linked));
    let linked: serde_json::Value = serde_json::from_slice(&linked.stdout).unwrap();
    let undo = linked["recommended_next_commands"][0].as_str().unwrap();
    let mut undo_args: Vec<_> = undo.split_whitespace().skip(1).collect();
    undo_args.push("--json");
    let unlinked = oak(work.path(), home.path(), &undo_args);
    assert_eq!(code(&unlinked), 0, "{}", stderr(&unlinked));
    let unlinked: serde_json::Value = serde_json::from_slice(&unlinked.stdout).unwrap();
    let relink = unlinked["recommended_next_commands"][0].as_str().unwrap();
    let relink_args: Vec<_> = relink.split_whitespace().skip(1).collect();
    let restored = oak(work.path(), home.path(), &relink_args);
    assert_eq!(code(&restored), 0, "{}", stderr(&restored));
    assert!(origin.received_requests().await.unwrap().is_empty());
    assert!(authorizations(&target)
        .await
        .iter()
        .all(|header| header == "Bearer target-key"));
}

#[tokio::test]
async fn malformed_success_json_diagnostics_never_disclose_body_values() {
    for nested in [false, true] {
        for secret in ["QA_PARSE_SECRET".to_string(), "QA_PARSE_SECRET".repeat(100)] {
            let server = MockServer::start().await;
            let (work, home) = scene(&server);
            login(home.path(), &server.uri(), &secret);
            let body = if nested {
                serde_json::json!([{"id": ITEM_ID, "number": secret}])
            } else {
                serde_json::json!(secret)
            }
            .to_string()
            .replace('Q', "\\u0051");
            Mock::given(method("GET"))
                .and(path_matcher("/api/feedback"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let out = oak(
                work.path(),
                home.path(),
                &["feedback", "link", "fb-165", "--json"],
            );
            assert_eq!(code(&out), 1);
            let diagnostic = format!("{}{}", stdout(&out), stderr(&out));
            assert!(
                !diagnostic.contains("QA_PARSE_SECRET"),
                "response value leaked (nested={nested})"
            );
            assert!(!diagnostic.contains("\\u0051"));
            let envelope: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
            assert!(envelope["error"]["message"]
                .as_str()
                .unwrap()
                .contains("could not parse the server's response"));
        }
    }
}

#[tokio::test]
#[cfg(unix)]
async fn json_recommendations_preserve_server_values_through_a_real_shell() {
    let server = MockServer::start().await;
    let (work, home) = scene(&server);
    let hostile = "v;$(touch qa_injected)'\"`touch qa_injected`\nend";
    Mock::given(method("GET"))
        .and(path_matcher("/api/feedback"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": ITEM_ID, "number":165,"ref":hostile}
        ])))
        .mount(&server)
        .await;
    let mut returned = link_json(hostile, Some(hostile), Some(hostile));
    returned["repo_owner"] = serde_json::json!(hostile);
    returned["repo_name"] = serde_json::json!(hostile);
    Mock::given(method("POST"))
        .and(path_matcher(format!("/api/feedback/{ITEM_ID}/links")))
        .respond_with(ResponseTemplate::new(200).set_body_json(returned.clone()))
        .mount(&server)
        .await;
    returned["id"] = serde_json::json!("safe-delete-id");
    mount_links(&server, vec![returned]).await;
    mount_delete(&server, "safe-delete-id", 1).await;
    for (args, expected) in [
        (
            vec!["feedback", "link", "fb-165", "--json"],
            vec!["feedback", "unlink", hostile, "--link-id", hostile],
        ),
        (
            vec![
                "feedback",
                "unlink",
                "fb-165",
                "--link-id",
                "safe-delete-id",
                "--json",
            ],
            vec![
                "feedback", "link", hostile, "--repo", "REPO", "--branch", hostile, "--commit",
                hostile,
            ],
        ),
    ] {
        let out = oak(work.path(), home.path(), &args);
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let command = value["recommended_next_commands"][0].as_str().unwrap();
        let shell = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("oak() {{ printf '%s\\0' \"$@\"; }}\n{command}"))
            .env_remove("ENV")
            .env_remove("BASH_ENV")
            .current_dir(work.path())
            .output()
            .unwrap();
        assert!(shell.status.success());
        assert!(!work.path().join("qa_injected").exists());
        let actual: Vec<_> = shell
            .stdout
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8(arg.to_vec()).unwrap())
            .collect();
        let mut expected: Vec<String> = expected
            .into_iter()
            .map(|arg| {
                if arg == "REPO" {
                    format!("{hostile}/{hostile}")
                } else {
                    arg.to_string()
                }
            })
            .collect();
        expected.extend(["--server".to_string(), server.uri()]);
        assert_eq!(actual, expected);
    }
}
