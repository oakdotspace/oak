#[cfg(test)]
mod refusal_tests {
    use super::super::known_refusal;
    use oak_core::push_refusal::PushRefusal;

    fn said(error: &str, sent: &[&str]) -> Option<String> {
        let body = serde_json::json!({ "error": error }).to_string();
        known_refusal(body.as_bytes(), sent.iter().copied())
    }

    #[test]
    fn a_forgotten_file_is_named_by_its_path() {
        let hash = "ab".repeat(32);
        let body = serde_json::json!({
            "error": PushRefusal::Forgotten { file: hash.clone() }.message()
        })
        .to_string();
        let sent = [("a.txt", "00"), ("prod.env", hash.as_str())];
        let said = super::super::wire::forgotten_refusal(body.as_bytes(), sent.into_iter())
            .unwrap()
            .to_string();
        assert!(
            said.contains("prod.env") && !said.contains("a.txt"),
            "{said}"
        );
        let said = super::super::wire::forgotten_refusal(body.as_bytes(), std::iter::empty())
            .unwrap()
            .to_string();
        assert!(said.contains(&hash), "{said}");
        assert!(super::super::wire::forgotten_refusal(b"{}", std::iter::empty()).is_none());
    }

    #[test]
    fn only_known_refusals_and_sent_paths_are_repeated() {
        assert!(said(&PushRefusal::ContributionsOff.message(), &[])
            .unwrap()
            .contains("External contributions"));
        assert_eq!(said("token abc123 is bad", &[]), None);
        assert_eq!(known_refusal(b"<html>no</html>", std::iter::empty()), None);

        let key = PushRefusal::GrantedKey {
            org: "token abc123".to_string(),
        };
        let key = said(&key.message(), &[]).unwrap();
        assert!(key.contains("This key can read and push"), "{key}");
        assert!(!key.contains("abc123"), "{key}");
        let scope = PushRefusal::MissingScope {
            scope: "abc123".to_string(),
            held: "read".to_string(),
        };
        assert!(!said(&scope.message(), &[]).unwrap().contains("abc123"));

        let rule = PushRefusal::PathRestricted {
            path: "secret/key".to_string(),
        }
        .message();
        assert!(said(&rule, &["secret/key"]).unwrap().contains("secret/key"));
        assert!(!said(&rule, &["README.md"]).unwrap().contains("secret"));
        let outside = "secret is outside this view";
        assert!(said(outside, &["secret/key"]).unwrap().contains("'secret'"));
        assert!(!said(outside, &["README.md"]).unwrap().contains("secret"));
    }
}

use super::{
    admit_local_blob_descriptor, admit_outgoing_blob, collect_planned_objects, commit_to_wire,
    local_blob_mapping, map_outgoing_blobs, materialize_planned_blob_batch, parse_remote_identity,
    plan_outgoing_commits, prepare_staged_mapping_proofs, publication_reconciliation_context,
    server_push_capability, split_staged_blob_batches, split_staged_tree_batches_with_limits,
    staged_protocol_required, validate_blob_check_missing, validate_external_edge_proofs,
    validate_push_operation_caps, validate_successful_publication_ack, PlannedBlob, PreparedChunk,
    PushOperationTotals, ServerPushCapability, BOOTSTRAP_BATCH_SIZE,
};

#[test]
fn a_bootstrap_over_the_commit_cap_is_refused_with_oak_import() {
    let limit = oak_core::protocol::STAGED_OPERATION_MAX_COMMITS;
    assert!(super::refuse_oversized_bootstrap(limit).is_ok());
    let error = super::refuse_oversized_bootstrap(limit + 1)
        .unwrap_err()
        .to_string();
    assert!(error.contains("oak import"), "{error}");
    assert!(error.contains("No remote state was mutated"), "{error}");
}
use oak_core::OakError;
use oak_core::{
    hash_bytes,
    protocol::{tree_to_wire, BlobData, PushResponse},
    Blob, Branch, ChunkInfo, Commit, FileMode, Hash, ManifestEntry, MetadataKey, Repository,
    SqliteRepository, Tree, TreeEntry, TreeEntryKind,
};

fn temp_repo() -> (tempfile::TempDir, SqliteRepository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = SqliteRepository::open(&dir.path().join("oak.db")).unwrap();
    (dir, repo)
}

#[tokio::test]
async fn inherited_head_requires_exact_capability_and_exact_open_receipt() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let (_dir, repo) = temp_repo();
    repo.store_branch(&Branch::new(
        "task".into(),
        Some("work".into()),
        Some("main".into()),
    ))
    .unwrap();
    let head = hash_bytes(b"published parent");
    let valid = serde_json::json!({"name":"task","head":head.as_str(),"description":"work","parent_branch":"main","status":"open"});
    for capability in [
        serde_json::json!({}),
        serde_json::json!({"branch_seed_protocol":"parent_head_v1"}),
        serde_json::json!({"branch_seed_protocol":"future_v2"}),
        serde_json::json!({"branch_seed_protocol":true}),
        serde_json::json!([]),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/api/capabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_json(capability))
            .mount(&server)
            .await;
        let result = super::publish_inherited_branch_head(
            &repo,
            &crate::http::api_client(),
            &server.uri(),
            "acme/demo",
            "task",
            &head,
            None,
            None,
        )
        .await;
        assert!(matches!(result, Err(OakError::InvalidArgument(_))));
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == "GET"));
        assert_eq!(repo.get_branch_head("task").unwrap(), None);
    }
    for key in ["name", "head", "description", "parent_branch", "status"] {
        let server = MockServer::start().await;
        Mock::given(path("/api/capabilities"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"branch_seed_protocol":"parent_head_cas_v1"}),
                ),
            )
            .mount(&server)
            .await;
        let mut receipt = valid.clone();
        receipt[key] = "wrong".into();
        Mock::given(method("POST"))
            .and(path("/api/acme/demo/branches"))
            .respond_with(ResponseTemplate::new(200).set_body_json(receipt))
            .expect(1)
            .mount(&server)
            .await;
        let result = super::publish_inherited_branch_head(
            &repo,
            &crate::http::api_client(),
            &server.uri(),
            "acme/demo",
            "task",
            &head,
            None,
            None,
        )
        .await;
        match result {
            Err(OakError::PublicationUnconfirmed {
                reconciliation_commands,
                ..
            }) => {
                assert!(!reconciliation_commands.is_empty());
                assert!(reconciliation_commands
                    .iter()
                    .all(|s| !s.starts_with("oak push")));
            }
            other => panic!("expected unconfirmed: {other:?}"),
        }
        assert_eq!(repo.get_branch_head("task").unwrap(), None);
    }
}

#[tokio::test]
async fn inherited_head_lost_success_is_unconfirmed_and_not_retried() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let (_dir, repo) = temp_repo();
    repo.store_branch(&Branch::new(
        "task".into(),
        Some("work".into()),
        Some("main".into()),
    ))
    .unwrap();
    let head = hash_bytes(b"published parent");
    for response in [
        ResponseTemplate::new(503),
        ResponseTemplate::new(200).set_body_string("truncated{"),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/api/capabilities"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"branch_seed_protocol":"parent_head_cas_v1"}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/acme/demo/branches"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let result = super::publish_inherited_branch_head(
            &repo,
            &crate::http::api_client(),
            &server.uri(),
            "acme/demo",
            "task",
            &head,
            None,
            None,
        )
        .await;
        assert!(matches!(
            result,
            Err(OakError::PublicationUnconfirmed { .. })
        ));
        assert_eq!(repo.get_branch_head("task").unwrap(), None);
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST")
                .count(),
            1
        );
    }
}

#[test]
fn push_admission_synthesizes_the_canonical_empty_blob() {
    let (_dir, repo) = temp_repo();
    let empty = Blob::empty_hash();

    assert!(!repo.has_blob(&empty).unwrap());
    let descriptor = admit_local_blob_descriptor(&repo, &empty)
        .unwrap()
        .expect("canonical empty blob must be derivable during admission");

    assert_eq!(descriptor.hash, empty);
    assert_eq!(descriptor.size, 0);
    assert_eq!(descriptor.chunk_refs, 0);
    assert!(repo.has_blob(&empty).unwrap());
}

#[test]
fn external_edge_proof_requires_the_exact_requested_set() {
    let timestamp = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let requested = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        Tree::empty_hash(),
        "tester".to_string(),
        None,
        Vec::new(),
        timestamp,
    )
    .unwrap();
    let extra = Commit::with_timestamp(
        "main".to_string(),
        Some(requested.hash.clone()),
        None,
        Tree::empty_hash(),
        "tester".to_string(),
        None,
        Vec::new(),
        timestamp + chrono::Duration::seconds(1),
    )
    .unwrap();
    let expected = std::collections::HashSet::from([requested.hash.clone()]);

    let unknown = validate_external_edge_proofs(
        &expected,
        vec![commit_to_wire(&requested), commit_to_wire(&extra)],
    )
    .unwrap_err();
    assert!(unknown
        .to_string()
        .contains("unrequested remote commit proof"));
    assert!(unknown.to_string().contains(extra.hash.as_str()));

    let duplicate = validate_external_edge_proofs(
        &expected,
        vec![commit_to_wire(&requested), commit_to_wire(&requested)],
    )
    .unwrap_err();
    assert!(duplicate
        .to_string()
        .contains("duplicate remote commit proof"));
    assert!(duplicate.to_string().contains(requested.hash.as_str()));

    let missing = validate_external_edge_proofs(&expected, Vec::new()).unwrap_err();
    assert!(missing
        .to_string()
        .contains("could not prove older remote commit edge"));
    assert!(missing.to_string().contains(requested.hash.as_str()));

    validate_external_edge_proofs(&expected, vec![commit_to_wire(&requested)]).unwrap();
}

#[test]
fn blob_check_missing_must_be_a_unique_subset_of_the_request() {
    let requested = vec!["aa".repeat(32), "bb".repeat(32)];
    let unknown =
        validate_blob_check_missing(&requested, vec!["cc".repeat(32)], "blob presence check")
            .unwrap_err();
    assert!(unknown.to_string().contains("unrequested hash"));

    let duplicate = validate_blob_check_missing(
        &requested,
        vec![requested[0].clone(), requested[0].clone()],
        "blob presence check",
    )
    .unwrap_err();
    assert!(duplicate.to_string().contains("duplicate hash"));

    let missing = validate_blob_check_missing(
        &requested,
        vec![requested[1].clone()],
        "blob presence check",
    )
    .unwrap();
    assert_eq!(
        missing,
        std::collections::HashSet::from([requested[1].clone()])
    );
}

#[tokio::test(flavor = "current_thread")]
async fn phase_one_bootstrap_requires_its_explicit_capability() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn capability(extra: serde_json::Value) -> ServerPushCapability {
        let server = MockServer::start().await;
        let mut value = serde_json::json!({
            "push_protocol": "legacy",
            "staged_session_protocol": "opaque_v1",
            "staged_capabilities_ready": false,
            "staged_abort_protocol": "v1",
            "known_loss_protocol": "report_v1"
        });
        if let Some(extra) = extra.as_object() {
            value.as_object_mut().unwrap().extend(extra.clone());
        }
        Mock::given(method("GET"))
            .and(path("/api/capabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_json(value))
            .expect(1)
            .mount(&server)
            .await;
        server_push_capability(&crate::http::api_client(), &server.uri(), None)
            .await
            .unwrap()
    }

    assert_eq!(
        capability(serde_json::json!({
            "chunk_batch_protocol": oak_core::protocol::CHUNK_BATCH_PROTOCOL
        }))
        .await,
        ServerPushCapability::Legacy,
        "an unrelated transport capability must not authorize headless preload"
    );
    assert_eq!(
        capability(serde_json::json!({
            "ordinary_bootstrap_protocol": oak_core::protocol::ORDINARY_BOOTSTRAP_PROTOCOL
        }))
        .await,
        ServerPushCapability::PhaseOneOrdinaryBootstrap
    );
}

#[test]
fn publication_ack_requires_a_native_lowercase_hash_when_non_null() {
    let response = PushResponse {
        success: true,
        new_head: Some("a".repeat(40)),
        message: String::new(),
        view: None,
    };
    assert!(validate_successful_publication_ack(&response, None, "metadata", &[]).is_err());

    let response = PushResponse {
        success: true,
        new_head: Some("A".repeat(64)),
        message: String::new(),
        view: None,
    };
    assert!(validate_successful_publication_ack(&response, None, "metadata", &[]).is_err());

    let response = PushResponse {
        success: true,
        new_head: Some("a".repeat(64)),
        message: String::new(),
        view: None,
    };
    validate_successful_publication_ack(&response, None, "metadata", &[]).unwrap();
}

#[test]
fn publication_reconciliation_quotes_unsafe_branch_names_and_fences_remote_overrides() {
    let (_dir, repo) = temp_repo();
    repo.set_metadata(MetadataKey::RemoteUrl, "https://configured.example")
        .unwrap();

    let (commands, note) = publication_reconciliation_context(
        &repo,
        "https://configured.example",
        Some("topic; printf private"),
    )
    .unwrap();
    assert_eq!(
        commands,
        ["oak branch show --remote --json -- 'topic; printf private'"]
    );
    assert!(note.is_none());

    let (commands, note) =
        publication_reconciliation_context(&repo, "https://override.example", Some("feature"))
            .unwrap();
    assert_eq!(commands, ["oak status --json"]);
    let note = note.expect("a non-persisted override needs an explicit warning");
    assert!(note.contains("different server"));
    assert!(!note.contains("configured.example"));
    assert!(!note.contains("override.example"));
}

#[test]
fn parse_remote_identity_returns_valid_owner_and_repo() {
    let linked = parse_remote_identity("oak/benchmarks").unwrap();
    assert_eq!(linked, ("oak".to_string(), "benchmarks".to_string()));
}

#[test]
fn parse_remote_identity_rejects_unsafe_specs() {
    for spec in [
        "oak",
        "/repo",
        "oak/",
        "./repo",
        "../repo",
        "oak/.",
        "oak/..",
        "oak\\team/repo",
        "oak/repo\\path",
        "oak team/repo",
        "oak/repo name",
        "oak/repo/subtree",
    ] {
        assert!(
            parse_remote_identity(spec).is_err(),
            "expected {spec:?} to be rejected"
        );
    }
}

fn planned_blob(index: u32, size: u64, chunk_refs: usize) -> super::PlannedBlob {
    super::PlannedBlob {
        hash: oak_core::hash_bytes(&index.to_be_bytes()),
        size,
        chunk_refs,
    }
}

/// A tree goes with its files only when one request has them all. Any other
/// is left for the commits, in the order it had.
#[test]
fn a_tree_goes_with_its_files_only_when_they_are_together() {
    let (_dir, repo) = temp_repo();
    let tree = |files: &[&Hash], folder: Option<&Hash>| {
        let mut entries: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(index, hash)| oak_core::TreeEntry {
                name: format!("f{index}"),
                kind: oak_core::TreeEntryKind::Blob,
                hash: (*hash).clone(),
                mode: FileMode::Regular,
                size: None,
            })
            .collect();
        if let Some(folder) = folder {
            entries.push(oak_core::TreeEntry {
                name: "folder".to_string(),
                kind: oak_core::TreeEntryKind::Tree,
                hash: folder.clone(),
                mode: FileMode::Regular,
                size: None,
            });
        }
        let tree = oak_core::Tree::new(entries).unwrap();
        repo.store_tree(&tree).unwrap();
        tree.hash
    };
    let files: Vec<_> = (0..4).map(|index| planned_blob(index, 1, 0)).collect();
    let file = |index: usize| &files[index].hash;
    let together = tree(&[file(0), file(1)], None);
    let with_folder = tree(&[file(2), file(3)], Some(&together));
    let apart = tree(&[file(1), file(2)], None);
    let stored_before = oak_core::hash_bytes(b"not in this push");
    let partly_stored = tree(&[file(0), &stored_before], None);
    let only_folders = tree(&[], Some(&apart));
    let mut trees = vec![
        together.clone(),
        apart.clone(),
        partly_stored.clone(),
        with_folder.clone(),
        only_folders.clone(),
    ];
    let batches = vec![files[..2].to_vec(), files[2..].to_vec()];
    let with_files = super::preload::trees_with_their_files(&repo, &batches, &mut trees).unwrap();
    assert_eq!(with_files, vec![vec![together], vec![with_folder]]);
    assert_eq!(trees, vec![apart, partly_stored, only_folders]);
}

#[test]
fn ordinary_preload_batches_stay_inside_the_ordinary_envelope() {
    let sizes = |batches: &[Vec<super::PlannedBlob>]| -> Vec<usize> {
        batches.iter().map(Vec::len).collect()
    };
    let small: Vec<_> = (0..1000).map(|index| planned_blob(index, 50, 0)).collect();
    let batches = super::split_ordinary_preload_batches(small, false).unwrap();
    assert_eq!(sizes(&batches), [128, 128, 128, 128, 128, 128, 128, 104]);

    // 60 MiB + 60 MiB + 60 MiB: never two in one 64 MiB request.
    let sixty = 60 * 1024 * 1024;
    let batches = super::split_ordinary_preload_batches(
        (0..3).map(|index| planned_blob(index, sixty, 12)).collect(),
        false,
    )
    .unwrap();
    assert_eq!(sizes(&batches), [1, 1, 1]);

    // One blob above 64 MiB travels alone; its neighbours do not join it.
    let batches = super::split_ordinary_preload_batches(
        vec![
            planned_blob(0, 10, 0),
            planned_blob(1, 200 * 1024 * 1024, 40),
            planned_blob(2, 10, 0),
        ],
        false,
    )
    .unwrap();
    assert_eq!(sizes(&batches), [1, 1, 1]);
    assert_eq!(batches[1][0].size, 200 * 1024 * 1024);

    // Chunk references are bounded per request too, and one blob over that
    // travels alone: 50 GB here.
    let batches = super::split_ordinary_preload_batches(
        vec![planned_blob(0, 1, 6_000), planned_blob(1, 1, 6_000)],
        false,
    )
    .unwrap();
    assert_eq!(sizes(&batches), [1, 1]);
    let batches = super::split_ordinary_preload_batches(
        vec![
            planned_blob(0, 1, 1),
            planned_blob(1, 50_000_000_000, 50_000),
            planned_blob(2, 1, 1),
        ],
        false,
    )
    .unwrap();
    assert_eq!(sizes(&batches), [1, 1, 1]);
}

/// A push's size is never a reason to refuse it.
#[test]
fn a_push_may_carry_any_number_of_bytes() {
    validate_push_operation_caps(PushOperationTotals {
        commits: 1,
        blobs: 40,
        declared_blob_bytes: 40_000_000_000_000,
        chunk_refs: 40_000_000,
        ..PushOperationTotals::default()
    })
    .unwrap();
}

#[test]
fn capability_refusal_names_each_measured_total_and_its_limit() {
    let refusal = |totals, capability| match super::staged_required_unavailable_error(
        totals, capability, None,
    ) {
        OakError::PushCapabilityUnavailable {
            message,
            recommended_next_commands,
        } => {
            assert_eq!(recommended_next_commands, ["oak push --plan --json"]);
            assert!(
                message.contains("larger than the server takes in one push"),
                "{message}"
            );
            assert!(
                message.contains("nothing changed on the server"),
                "{message}"
            );
            message
        }
        other => panic!("{other:?}"),
    };
    let message = refusal(
        PushOperationTotals {
            commits: 501,
            blobs: 129,
            chunk_refs: 10_001,
            declared_blob_bytes: 64 * 1024 * 1024 + 1,
            ..Default::default()
        },
        Some(super::ServerPushCapability::PhaseOneOrdinaryBootstrap),
    );
    for needle in [
        "501 outgoing commits > 500",
        "129 new blobs > 128",
        "67108865 new blob bytes > 67108864 (64 MiB)",
        "10001 new chunk references > 10000",
        "lifts only the new-blob count and byte limits",
    ] {
        assert!(message.contains(needle), "missing {needle:?}: {message}");
    }
    let message = refusal(
        PushOperationTotals {
            blobs: 129,
            ..Default::default()
        },
        Some(super::ServerPushCapability::Legacy),
    );
    assert!(message.contains("does not advertise ordinary_bootstrap_protocol=headless_preload_v1"));
}

#[test]
fn whole_operation_caps_reject_every_dimension_before_protocol_selection() {
    let cases = [
        (
            "commits",
            PushOperationTotals {
                commits: oak_core::protocol::STAGED_OPERATION_MAX_COMMITS + 1,
                ..PushOperationTotals::default()
            },
        ),
        (
            "tree objects",
            PushOperationTotals {
                trees: oak_core::protocol::STAGED_MAX_TREE_OBJECTS + 1,
                ..PushOperationTotals::default()
            },
        ),
        (
            "direct tree entries",
            PushOperationTotals {
                direct_tree_entries: oak_core::protocol::STAGED_MAX_DIRECT_TREE_ENTRIES + 1,
                ..PushOperationTotals::default()
            },
        ),
        (
            "file changes",
            PushOperationTotals {
                file_changes: oak_core::protocol::STAGED_MAX_FILE_CHANGES + 1,
                ..PushOperationTotals::default()
            },
        ),
        (
            "canonical metadata bytes",
            PushOperationTotals {
                canonical_metadata_bytes: oak_core::protocol::STAGED_MAX_CANONICAL_METADATA_BYTES
                    + 1,
                ..PushOperationTotals::default()
            },
        ),
    ];
    for (dimension, totals) in cases {
        let error = validate_push_operation_caps(totals)
            .expect_err("cap+1 must fail admission before remote work");
        assert!(error.to_string().contains(dimension), "{error}");
        assert!(error.to_string().contains("No remote state was mutated"));
    }

    let operation_overflow = PushOperationTotals {
        trees: oak_core::protocol::STAGED_MAX_TREE_OBJECTS + 1,
        ..PushOperationTotals::default()
    };
    assert!(
        !staged_protocol_required(operation_overflow),
        "operation overflow must not be mistaken for an envelope requiring staging"
    );
    assert!(staged_protocol_required(PushOperationTotals {
        commits: oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS + 1,
        ..PushOperationTotals::default()
    }));
}

/// A small push to a large repository plans only what it changes: the
/// untouched folders are neither opened nor counted.
#[test]
fn planning_leaves_out_the_subtrees_the_server_holds() {
    let temp = tempfile::tempdir().unwrap();
    let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
    let commit = |parent: Option<Hash>, changed: &str| {
        let manifest = oak_core::Manifest::new(
            (0..400)
                .map(|i| {
                    let path = format!("d{}/s{}/f{i}", i % 20, i % 4);
                    let content = if path == changed { "new" } else { "old" };
                    oak_core::ManifestEntry {
                        blob_hash: repo
                            .put_blob(format!("{content} {i}").into_bytes())
                            .unwrap(),
                        path,
                        mode: oak_core::FileMode::Regular,
                    }
                })
                .collect(),
        );
        repo.store_manifest(&manifest).unwrap();
        let commit = oak_core::Commit::new(
            "topic".into(),
            parent,
            None,
            manifest.hash,
            "test".into(),
            None,
            Vec::new(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        commit
    };
    let base = commit(None, "");
    let tip = commit(Some(base.hash.clone()), "d3/s3/f3");
    let known = super::server_known_objects(&repo, [&tip.manifest_hash], &[&base.hash]).unwrap();
    let planned = super::collect_planned_objects_with_known(&repo, &[&tip], Some(&known)).unwrap();
    // The root, d3 and d3/s3.
    assert_eq!(planned.tree_hashes.len(), 3);
    let unproven: Vec<_> = planned
        .blobs
        .iter()
        .filter(|blob| !planned.server_has_blobs.contains(&blob.hash))
        .collect();
    assert_eq!(unproven.len(), 1);
    assert_eq!(unproven[0].hash, oak_core::hash_bytes(b"new 3"));
    assert!(planned.missing_blobs.is_empty());
    // Nothing known: everything is planned.
    let all = super::collect_planned_objects(&repo, &[&tip]).unwrap();
    assert_eq!(all.blobs.len(), 400);
}

#[test]
fn staged_blob_plan_splits_before_the_129th_async_proof_header() {
    let blobs = (0..129)
        .map(|index| PlannedBlob {
            hash: Hash(format!("{index:064x}")),
            size: 1,
            chunk_refs: 1,
        })
        .collect();

    let sets = split_staged_blob_batches(blobs).unwrap();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[0].len(), 128);
    assert_eq!(sets[1].len(), 1);
}

#[test]
fn ordinary_push_is_not_rejected_by_staged_operation_aggregate_caps() {
    let legacy_ordinary = PushOperationTotals {
        commits: 1,
        trees: oak_core::protocol::STAGED_MAX_TREE_OBJECTS + 1,
        ..PushOperationTotals::default()
    };
    assert!(!staged_protocol_required(legacy_ordinary));

    let staged = PushOperationTotals {
        commits: oak_core::protocol::STAGED_ENVELOPE_MAX_COMMITS + 1,
        ..legacy_ordinary
    };
    assert!(staged_protocol_required(staged));
    assert!(validate_push_operation_caps(staged).is_err());
}

#[test]
fn one_commit_multi_gib_or_paged_mapping_selects_staged_async_proof() {
    let large = PushOperationTotals {
        commits: 1,
        blobs: 1,
        declared_blob_bytes: 5 * 1024 * 1024 * 1024,
        chunk_refs: 2_048,
        ..PushOperationTotals::default()
    };
    assert!(staged_protocol_required(large));
    validate_push_operation_caps(large).unwrap();

    let small_chunked = PushOperationTotals {
        commits: 1,
        blobs: 1,
        declared_blob_bytes: 1024,
        chunk_refs: 1,
        ..PushOperationTotals::default()
    };
    assert!(!staged_protocol_required(small_chunked));

    let small_inline = PushOperationTotals {
        commits: 1,
        blobs: 1,
        declared_blob_bytes: 1024,
        chunk_refs: 0,
        ..PushOperationTotals::default()
    };
    assert!(!staged_protocol_required(small_inline));

    let paged_mapping = PushOperationTotals {
        commits: 1,
        blobs: 1,
        declared_blob_bytes: 32 * 1024 * 1024,
        chunk_refs: oak_core::protocol::MAPPING_PROOF_PAGE_CHUNK_REFS + 1,
        ..PushOperationTotals::default()
    };
    assert!(staged_protocol_required(paged_mapping));
    validate_push_operation_caps(paged_mapping).unwrap();
}

#[test]
fn outgoing_plan_is_topological_across_batch_boundary_despite_skewed_timestamps() {
    let (_dir, repo) = temp_repo();
    repo.store_branch(&Branch::new("main".to_string(), None, None))
        .unwrap();
    let base = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let mut parent = None;
    for index in 0..=BOOTSTRAP_BATCH_SIZE {
        let commit = Commit::with_timestamp(
            "main".to_string(),
            parent,
            None,
            oak_core::Tree::empty_hash(),
            "importer".to_string(),
            None,
            Vec::new(),
            base - chrono::Duration::seconds(index as i64),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        parent = Some(commit.hash);
    }
    repo.set_branch_head("main", parent.as_ref().unwrap())
        .unwrap();

    let plan = plan_outgoing_commits(
        &repo,
        "main",
        parent.as_ref(),
        None,
        &std::collections::HashSet::new(),
    )
    .unwrap();
    assert_eq!(plan.len(), BOOTSTRAP_BATCH_SIZE + 1);
    for pair in plan.windows(2) {
        assert_eq!(pair[1].parent_hash.as_ref(), Some(&pair[0].hash));
    }
    assert_eq!(
        plan[BOOTSTRAP_BATCH_SIZE].parent_hash.as_ref(),
        Some(&plan[BOOTSTRAP_BATCH_SIZE - 1].hash),
        "batch two must begin by extending batch one's published head"
    );
}

#[test]
fn planned_objects_share_one_tree_scan_across_many_commits() {
    const FILES: usize = 5_000;
    const COMMITS: usize = 200;
    let (_dir, repo) = temp_repo();
    repo.store_branch(&Branch::new("main".to_string(), None, None))
        .unwrap();
    let blob_hash = repo.put_blob(b"shared\n".to_vec()).unwrap();
    let root = repo
        .put_manifest(
            (0..FILES)
                .map(|index| ManifestEntry {
                    path: format!("files/{index:05}.txt"),
                    blob_hash: blob_hash.clone(),
                    mode: FileMode::Regular,
                })
                .collect(),
        )
        .unwrap();
    let base = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let mut parent = None;
    for index in 0..COMMITS {
        let commit = Commit::with_timestamp(
            "main".to_string(),
            parent,
            None,
            root.clone(),
            "importer".to_string(),
            None,
            Vec::new(),
            base + chrono::Duration::seconds(index as i64),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        parent = Some(commit.hash);
    }
    repo.set_branch_head("main", parent.as_ref().unwrap())
        .unwrap();

    let started = std::time::Instant::now();
    let plan = plan_outgoing_commits(
        &repo,
        "main",
        parent.as_ref(),
        None,
        &std::collections::HashSet::new(),
    )
    .unwrap();
    let plan_refs: Vec<&Commit> = plan.iter().collect();
    let objects = collect_planned_objects(&repo, &plan_refs).unwrap();
    eprintln!(
        "admitted {COMMITS} commits sharing {FILES} paths in {:?}",
        started.elapsed()
    );
    assert_eq!(plan.len(), COMMITS);
    assert!(objects.missing_blobs.is_empty());
}

fn pseudo_random(len: usize, mut state: u32) -> Vec<u8> {
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state & 0xFF) as u8
        })
        .collect()
}

/// The one mapping of `content`, as wire references.
fn one_mapping(content: &[u8]) -> Vec<(String, u64, u32)> {
    crate::transfer::map_blob(content)
        .unwrap()
        .into_iter()
        .map(|(chunk, _)| (chunk.hash, chunk.offset, chunk.size))
        .collect()
}

fn wire_mapping(blob: &BlobData) -> Vec<(String, u64, u32)> {
    blob.chunks
        .iter()
        .map(|chunk| (chunk.hash.clone(), chunk.offset, chunk.size))
        .collect()
}

/// Store `content` as a blob whose bytes live only in `parts`-shaped
/// local chunks (how a pulled or legacy-pushed blob is held).
fn store_blob_as_chunks(repo: &SqliteRepository, content: &[u8], cuts: &[usize]) -> Hash {
    let blob_hash = hash_bytes(content);
    let mut mapping = Vec::new();
    let mut offset = 0usize;
    for &length in cuts {
        let bytes = &content[offset..offset + length];
        let hash = hash_bytes(bytes);
        repo.store_chunk(&hash, bytes).unwrap();
        mapping.push(ChunkInfo {
            hash,
            offset: offset as u64,
            length: length as u32,
        });
        offset += length;
    }
    assert_eq!(offset, content.len());
    repo.store_blob(&Blob {
        hash: blob_hash.clone(),
        content: Vec::new(),
        size: content.len() as u64,
    })
    .unwrap();
    repo.store_blob_chunks(&blob_hash, &mapping).unwrap();
    blob_hash
}

fn planned(hash: &Hash, size: usize) -> PlannedBlob {
    PlannedBlob {
        hash: hash.clone(),
        size: size as u64,
        chunk_refs: 0,
    }
}

/// A plan sizes its files together, and still says which are missing and
/// brings back an empty file the store has lost.
#[test]
fn a_plan_checks_small_empty_and_missing_files() {
    let (_dir, repo) = temp_repo();
    repo.store_branch(&Branch::new("main".to_string(), None, None))
        .unwrap();
    let small = repo.put_blob(b"small\n".to_vec()).unwrap();
    let missing = oak_core::hash_bytes(b"never stored");
    let entry = |path: &str, blob_hash: &Hash| ManifestEntry {
        path: path.to_string(),
        blob_hash: blob_hash.clone(),
        mode: FileMode::Regular,
    };
    let root = repo
        .put_manifest(vec![
            entry("a/small.txt", &small),
            entry("b/again.txt", &small),
            entry("b/empty.txt", &Blob::empty_hash()),
            entry("b/missing.txt", &missing),
        ])
        .unwrap();
    let commit = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        root,
        "importer".to_string(),
        None,
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    )
    .unwrap();
    let planned = collect_planned_objects(&repo, &[&commit]).unwrap();
    let mut files: Vec<_> = planned
        .blobs
        .iter()
        .map(|blob| (blob.hash.clone(), blob.size, blob.chunk_refs))
        .collect();
    files.sort_by_key(|file| file.1);
    assert_eq!(files, vec![(Blob::empty_hash(), 0, 0), (small, 6, 0)]);
    assert_eq!(planned.missing_blobs, [missing].into_iter().collect());
    assert_eq!(planned.tree_hashes.len(), 3);
}

/// The mapping a prepared batch will put on the wire for `hash`: the
/// batch must carry the blob as exactly one deferred source with no
/// inline bytes, and that source is cut by `local_blob_mapping` — the
/// same stream `upload_outgoing_chunks` uploads from.
fn deferred_wire_mapping(
    repo: &SqliteRepository,
    blobs: &[BlobData],
    sources: &[PreparedChunk],
    hash: &Hash,
) -> Vec<(String, u64, u32)> {
    let blob = blobs
        .iter()
        .find(|blob| blob.hash == hash.as_str())
        .expect("the blob is part of the batch");
    assert!(blob.content.is_empty(), "a large blob never travels inline");
    let deferred: Vec<u64> = sources
        .iter()
        .filter_map(|source| match source {
            PreparedChunk::Blob { hash: source, size } if source == hash => Some(*size),
            _ => None,
        })
        .collect();
    assert_eq!(deferred, vec![blob.size], "exactly one deferred source");
    local_blob_mapping(repo, hash, blob.size)
        .unwrap()
        .into_iter()
        .map(|chunk| (chunk.hash, chunk.offset, chunk.size))
        .collect()
}

/// The invariant: a blob's chunk mapping is a pure function of its
/// bytes. Every transport's blob preparation — ordinary collection,
/// headless preload, phase-one bootstrap, staged — and a blob held
/// locally in any earlier shape must put exactly `transfer::map_blob`'s
/// mapping on the wire. The wire itself is pinned per transport in
/// `push_blob_preload::a_large_file_has_one_chunk_mapping_on_every_ordinary_wire_transport`.
#[test]
fn every_transport_sends_the_one_chunk_mapping_for_the_same_bytes() {
    let large = pseudo_random(
        oak_core::LARGE_FILE_THRESHOLD as usize + 1_234_567,
        0xC0FFEE,
    );
    let expected = one_mapping(&large);
    assert!(expected.len() > 1, "a large blob is never one chunk");
    assert!(expected.iter().all(|(_, _, size)| *size <= 4 * 1024 * 1024));

    // Ordinary push: collection admits the blob without loading it and
    // `map_outgoing_blobs` shapes whatever the server still lacks.
    let (_ordinary_dir, ordinary_repo) = temp_repo();
    let hash = ordinary_repo.put_blob(large.clone()).unwrap();
    let mut ordinary = vec![admit_outgoing_blob(&ordinary_repo, &hash, false)
        .unwrap()
        .unwrap()];
    let mut ordinary_sources = Vec::new();
    map_outgoing_blobs(&mut ordinary, &mut ordinary_sources, false).unwrap();
    assert_eq!(
        deferred_wire_mapping(&ordinary_repo, &ordinary, &ordinary_sources, &hash),
        expected,
        "ordinary"
    );

    // Headless preload: the blob is committed locally as whole content.
    let (_preload_dir, preload_repo) = temp_repo();
    let hash = preload_repo.put_blob(large.clone()).unwrap();
    let mut preload =
        materialize_planned_blob_batch(&preload_repo, vec![planned(&hash, large.len())]).unwrap();
    map_outgoing_blobs(&mut preload.blobs, &mut preload.chunks, false).unwrap();
    assert_eq!(
        deferred_wire_mapping(&preload_repo, &preload.blobs, &preload.chunks, &hash),
        expected,
        "headless preload"
    );

    // Phase-one bootstrap and staged: operation-wide preflight, then each
    // batch is rematerialized for execution; staged additionally proves
    // the mapping it is about to send.
    let (_staged_dir, staged_repo) = temp_repo();
    let hash = staged_repo.put_blob(large.clone()).unwrap();
    let batches =
        super::preflight_staged_blob_batches(&staged_repo, vec![planned(&hash, large.len())])
            .unwrap();
    assert_eq!(batches.len(), 1);
    let mut bootstrap = materialize_planned_blob_batch(&staged_repo, batches[0].clone()).unwrap();
    map_outgoing_blobs(&mut bootstrap.blobs, &mut bootstrap.chunks, false).unwrap();
    assert_eq!(
        deferred_wire_mapping(&staged_repo, &bootstrap.blobs, &bootstrap.chunks, &hash),
        expected,
        "bootstrap"
    );
    prepare_staged_mapping_proofs(&staged_repo, &mut bootstrap.blobs).unwrap();
    assert_eq!(wire_mapping(&bootstrap.blobs[0]), expected, "staged");
    for (name, repo) in [("preload", &preload_repo), ("staged", &staged_repo)] {
        let stored = repo.get_blob_chunks(&hash).unwrap().unwrap();
        let stored: Vec<_> = stored
            .into_iter()
            .map(|chunk| (chunk.hash.to_string(), chunk.offset, chunk.length))
            .collect();
        assert_eq!(stored, expected, "{name} sends the chunks as stored");
    }

    // A blob held locally in the legacy whole-blob shape (what older
    // clients' preplanned transports stored) or in arbitrary cuts (a
    // server's advertisement) still goes out as the one mapping, and
    // the local store is left exactly as it was.
    for cuts in [
        vec![large.len()],
        vec![5_000_000, 5_000_000, large.len() - 10_000_000],
    ] {
        let (_dir, repo) = temp_repo();
        let hash = store_blob_as_chunks(&repo, &large, &cuts);
        assert!(admit_local_blob_descriptor(&repo, &hash).unwrap().is_some());
        let mut legacy =
            materialize_planned_blob_batch(&repo, vec![planned(&hash, large.len())]).unwrap();
        map_outgoing_blobs(&mut legacy.blobs, &mut legacy.chunks, false).unwrap();
        assert_eq!(
            deferred_wire_mapping(&repo, &legacy.blobs, &legacy.chunks, &hash),
            expected,
            "stored as {cuts:?}"
        );
        prepare_staged_mapping_proofs(&repo, &mut legacy.blobs).unwrap();
        assert_eq!(
            wire_mapping(&legacy.blobs[0]),
            expected,
            "staged, stored as {cuts:?}"
        );
        let stored: Vec<usize> = repo
            .get_blob_chunks(&hash)
            .unwrap()
            .unwrap()
            .iter()
            .map(|chunk| chunk.length as usize)
            .collect();
        assert_eq!(stored, cuts, "the local mapping is not rewritten");
    }

    // Below the threshold the one mapping is the blob itself: inline in
    // the request, or — when the inline total would approach the request
    // envelope — the same single chunk through the chunk endpoints.
    let inline = |content: &[u8]| BlobData {
        hash: hash_bytes(content).to_string(),
        content: content.to_vec(),
        size: content.len() as u64,
        chunks: Vec::new(),
    };
    let small: Vec<Vec<u8>> = (0..4)
        .map(|index| pseudo_random(4 * 1024 * 1024 + index, 77 + index as u32))
        .collect();
    let mut alone = vec![inline(&small[0])];
    map_outgoing_blobs(&mut alone, &mut Vec::new(), false).unwrap();
    assert!(alone[0].chunks.is_empty());
    assert_eq!(alone[0].content, small[0]);
    let mut together: Vec<BlobData> = small.iter().map(|content| inline(content)).collect();
    let mut sources = Vec::new();
    map_outgoing_blobs(&mut together, &mut sources, false).unwrap();
    for (blob, content) in together.iter().zip(&small) {
        assert!(blob.content.is_empty());
        assert_eq!(wire_mapping(blob), one_mapping(content));
        assert_eq!(blob.chunks.len(), 1);
        assert_eq!(
            blob.chunks[0].hash, blob.hash,
            "a small blob is its own chunk"
        );
    }
    assert_eq!(sources.len(), small.len());
    assert!(sources
        .iter()
        .all(|source| matches!(source, PreparedChunk::Buffered(..))));
}

#[test]
fn a_planned_large_blob_is_never_loaded_whole() {
    let (_dir, repo) = temp_repo();
    let content = pseudo_random(12 * 1024 * 1024, 0xABCD_EF01);
    let expected = one_mapping(&content);
    let blob_hash = repo.put_blob(content).unwrap();
    let tree = Tree::new(vec![TreeEntry {
        name: "large.bin".to_string(),
        kind: TreeEntryKind::Blob,
        hash: blob_hash.clone(),
        mode: FileMode::Regular,
        size: None,
    }])
    .unwrap();
    repo.store_tree(&tree).unwrap();
    let commit = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        tree.hash,
        "tester".to_string(),
        None,
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    )
    .unwrap();

    let plan = collect_planned_objects(&repo, &[&commit]).unwrap();
    assert_eq!(plan.blobs.len(), 1);
    let mut materialized = materialize_planned_blob_batch(&repo, plan.blobs).unwrap();
    assert!(materialized.blobs[0].content.is_empty());
    map_outgoing_blobs(&mut materialized.blobs, &mut materialized.chunks, false).unwrap();
    // The whole batch retains one descriptor for the 12 MiB blob: no
    // bytes, no per-chunk entries.
    assert!(matches!(
        materialized.chunks.as_slice(),
        [PreparedChunk::Blob { hash, size }] if *hash == blob_hash && *size == 12 * 1024 * 1024
    ));
    assert!(materialized.blobs[0].content.is_empty());
    assert!(materialized.blobs[0].chunks.is_empty());
    assert_eq!(
        deferred_wire_mapping(&repo, &materialized.blobs, &materialized.chunks, &blob_hash),
        expected
    );
}

#[test]
fn a_corrupt_large_blob_is_rejected_by_the_stream_without_loading_it() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("oak.db");
    let repo = SqliteRepository::open(&db_path).unwrap();
    let size = oak_core::LARGE_FILE_THRESHOLD as usize + 4096;
    let hash = repo.put_blob(pseudo_random(size, 9)).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE blobs SET content = ?1, codec = 0 WHERE hash = ?2",
        rusqlite::params![pseudo_random(size, 10), hash.as_str()],
    )
    .unwrap();
    // Stored whole, as versions before 0.141 did.
    conn.execute_batch("DELETE FROM blob_chunks; DELETE FROM chunks;")
        .unwrap();
    drop(conn);

    for error in [
        admit_local_blob_descriptor(&repo, &hash).unwrap_err(),
        admit_outgoing_blob(&repo, &hash, false).err().unwrap(),
        local_blob_mapping(&repo, &hash, size as u64).err().unwrap(),
    ] {
        let message = error.to_string();
        assert!(
            message.contains("push admission phase rejected local blob")
                && message.contains("hash mismatch"),
            "got: {message}"
        );
    }
}

#[test]
fn a_corrupt_chunk_of_a_large_blob_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("oak.db");
    let repo = SqliteRepository::open(&db_path).unwrap();
    let size = oak_core::LARGE_FILE_THRESHOLD as usize + 4096;
    let hash = repo.put_blob(pseudo_random(size, 9)).unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch("UPDATE chunks SET content = zeroblob(size), codec = 0;")
        .unwrap();
    for error in [
        admit_local_blob_descriptor(&repo, &hash).unwrap_err(),
        admit_outgoing_blob(&repo, &hash, false).err().unwrap(),
        local_blob_mapping(&repo, &hash, size as u64).err().unwrap(),
    ] {
        let message = error.to_string();
        assert!(
            message.contains("push admission phase rejected local blob"),
            "got: {message}"
        );
    }
}

#[test]
fn a_small_blob_held_as_chunks_is_sent_as_itself_and_left_as_stored() {
    let (_dir, repo) = temp_repo();
    let parts = [
        vec![b'a'; 300_000],
        vec![b'b'; 300_000],
        vec![b'c'; 300_000],
    ];
    let content: Vec<u8> = parts.iter().flatten().copied().collect();
    let blob_hash = store_blob_as_chunks(&repo, &content, &[300_000, 300_000, 300_000]);

    let mut objects =
        materialize_planned_blob_batch(&repo, vec![planned(&blob_hash, content.len())]).unwrap();
    map_outgoing_blobs(&mut objects.blobs, &mut objects.chunks, false).unwrap();

    // Below the large-file threshold the one mapping is the blob itself:
    // inline here, with nothing to prove and nothing written locally.
    assert_eq!(objects.blobs[0].content, content);
    assert!(objects.blobs[0].chunks.is_empty());
    assert!(objects.chunks.is_empty());
    prepare_staged_mapping_proofs(&repo, &mut objects.blobs).unwrap();
    assert_eq!(repo.get_blob_chunks(&blob_hash).unwrap().unwrap().len(), 3);
}

#[test]
fn planned_many_unique_trees_retain_only_hash_descriptors() {
    const LEAVES: usize = 2_000;
    let (_dir, repo) = temp_repo();
    let blob_hash = repo.put_blob(b"shared leaf bytes\n".to_vec()).unwrap();
    let mut root_entries = Vec::with_capacity(LEAVES);
    for index in 0..LEAVES {
        let leaf = Tree::new(vec![TreeEntry {
            name: format!("file-{index:05}.txt"),
            kind: TreeEntryKind::Blob,
            hash: blob_hash.clone(),
            mode: FileMode::Regular,
            size: None,
        }])
        .unwrap();
        repo.store_tree(&leaf).unwrap();
        root_entries.push(TreeEntry {
            name: format!("dir-{index:05}"),
            kind: TreeEntryKind::Tree,
            hash: leaf.hash,
            mode: FileMode::Regular,
            size: None,
        });
    }
    let root = Tree::new(root_entries).unwrap();
    repo.store_tree(&root).unwrap();
    let commit = Commit::with_timestamp(
        "main".to_string(),
        None,
        None,
        root.hash,
        "tester".to_string(),
        None,
        Vec::new(),
        chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    )
    .unwrap();

    let plan = collect_planned_objects(&repo, &[&commit]).unwrap();
    assert_eq!(plan.tree_hashes.len(), LEAVES + 1);
    let descriptor_bytes = plan
        .tree_hashes
        .capacity()
        .saturating_mul(std::mem::size_of::<oak_core::Hash>());
    let wire_bytes = plan.tree_hashes.iter().fold(0usize, |total, hash| {
        let tree = repo.get_tree(hash).unwrap().unwrap();
        total.saturating_add(serde_json::to_vec(&tree_to_wire(&tree)).unwrap().len())
    });
    eprintln!(
        "planned {} unique trees: descriptor array {} bytes vs {} bytes of tree DTOs",
        plan.tree_hashes.len(),
        descriptor_bytes,
        wire_bytes
    );
    assert!(
        descriptor_bytes.saturating_mul(4) < wire_bytes,
        "whole-operation planning must not retain full TreeData payloads"
    );
}

#[test]
fn trees_over_the_batch_cap_split_into_batches() {
    let blob_hash = hash_bytes(b"bounded object staging");
    let leaf = Tree::new(vec![TreeEntry {
        name: "file.txt".to_string(),
        kind: TreeEntryKind::Blob,
        hash: blob_hash.clone(),
        mode: FileMode::Regular,
        size: None,
    }])
    .unwrap();
    let middle = Tree::new(vec![TreeEntry {
        name: "leaf".to_string(),
        kind: TreeEntryKind::Tree,
        hash: leaf.hash.clone(),
        mode: FileMode::Regular,
        size: None,
    }])
    .unwrap();
    let root = Tree::new(vec![TreeEntry {
        name: "middle".to_string(),
        kind: TreeEntryKind::Tree,
        hash: middle.hash.clone(),
        mode: FileMode::Regular,
        size: None,
    }])
    .unwrap();
    let tree_batches = split_staged_tree_batches_with_limits(
        vec![
            tree_to_wire(&leaf),
            tree_to_wire(&middle),
            tree_to_wire(&root),
        ],
        2,
        10,
        1024 * 1024,
    )
    .unwrap();
    assert_eq!(
        tree_batches.len(),
        2,
        "three trees exceed the test cap of two"
    );
}

/// Oak once committed the `.git` file of a submodule. The commit that did is
/// named here, since the server refuses it without saying which one it was.
#[test]
fn a_commit_that_adds_a_git_file_is_named_before_anything_is_sent() {
    let (_dir, repo) = temp_repo();
    let blob_hash = repo.put_blob(b"gitdir: elsewhere\n".to_vec()).unwrap();
    let file = ManifestEntry {
        path: "vendor/sub/.git".to_string(),
        blob_hash,
        mode: FileMode::Regular,
    };
    let with = oak_core::Manifest::new(vec![file]);
    let without = oak_core::Manifest::new(Vec::new());
    let commit = |changes| {
        Commit::with_timestamp(
            "work".to_string(),
            None,
            None,
            oak_core::Tree::empty_hash(),
            "ada".to_string(),
            None,
            changes,
            chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        )
        .unwrap()
    };
    let adds = commit(without.diff(&with));
    let error = collect_planned_objects(&repo, &[&adds]).err().unwrap();
    let said = error.to_string();
    assert!(
        said.contains(adds.hash.short()) && said.contains("vendor/sub/.git"),
        "{said}"
    );
    // The commit that takes it out again is fine.
    let removes = commit(with.diff(&without));
    assert_eq!(removes.files.len(), 1);
    collect_planned_objects(&repo, &[&removes]).unwrap();
}

/// Oak once imported file names with a backslash from git, and servers refuse
/// them. The file and its commit are named here, also when a later commit
/// removed it.
#[test]
fn a_name_with_a_backslash_is_named_before_anything_is_sent() {
    let (_dir, repo) = temp_repo();
    let blob = repo.put_blob(b"x\n".to_vec()).unwrap();
    // Trees built by hand: a manifest takes a backslash for a slash.
    let tree = |entries: &[(&str, TreeEntryKind, &Hash)]| {
        let entries = entries.iter().map(|(name, kind, hash)| TreeEntry {
            name: name.to_string(),
            kind: *kind,
            hash: (*hash).clone(),
            mode: FileMode::Regular,
            size: None,
        });
        let tree = Tree::new(entries.collect()).unwrap();
        repo.store_tree(&tree).unwrap();
        tree.hash
    };
    let commit = |files: &[&str], parent: Option<&Commit>| {
        let files: Vec<_> = files
            .iter()
            .map(|name| (*name, TreeEntryKind::Blob, &blob))
            .collect();
        let folder = tree(&files);
        Commit::with_timestamp(
            "main".to_string(),
            parent.map(|parent| parent.hash.clone()),
            None,
            tree(&[("dir", TreeEntryKind::Tree, &folder)]),
            "ada".to_string(),
            None,
            Vec::new(),
            chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        )
        .unwrap()
    };
    let plain = commit(&["ok"], None);
    let adds = commit(&["ok", "back\\slash"], Some(&plain));
    let removes = commit(&["ok"], Some(&adds));
    let error = collect_planned_objects(&repo, &[&plain, &adds, &removes])
        .err()
        .unwrap();
    let said = error.to_string();
    assert!(
        said.contains(adds.hash.short()) && said.contains("'dir/back\\slash'"),
        "{said}"
    );
    collect_planned_objects(&repo, &[&plain]).unwrap();
}
