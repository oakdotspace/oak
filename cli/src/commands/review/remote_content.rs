//! Bounded content preparation for one immutable remote review pair.
//! The shared local/batch merge resolver deliberately retains its strict guard.
use super::*;
use crate::commands::blob_fetch::ReviewPreparationBudget;
use crate::commands::branch::RemoteIdentity;
use futures_util::StreamExt;
use std::collections::BTreeMap;

/// Constructed only after all content read by the remote preview is present.
pub(super) struct VerifiedContent {
    base: Manifest,
}

impl VerifiedContent {
    pub(super) fn base(&self) -> &Manifest {
        &self.base
    }
}

fn snapshot_requirements(comparison: &BranchComparison) -> BTreeMap<String, (Hash, String)> {
    let branch = &comparison.branch_manifest;
    let parent = &comparison.comparison_manifest;
    let branch_paths: HashMap<_, _> = branch.entries.iter().map(|e| (&e.path, e)).collect();
    let parent_paths: HashMap<_, _> = parent.entries.iter().map(|e| (&e.path, e)).collect();
    let mut required = BTreeMap::new();
    for (manifest, other, head) in [
        (branch, &parent_paths, comparison.branch_head.as_ref()),
        (parent, &branch_paths, comparison.against_head.as_ref()),
    ] {
        for entry in &manifest.entries {
            if entry_changed(other.get(&entry.path).copied(), Some(entry)) {
                if let Some(head) = head {
                    required
                        .entry(entry.blob_hash.to_string())
                        .or_insert_with(|| (head.clone(), entry.path.clone()));
                }
            }
        }
    }
    required
}

/// Snapshot summary evidence is independent of merge-base availability.
/// This fallback only validates cached M/F bytes; it never fetches or certifies.
pub(super) fn snapshot_content_verified(
    repo: &dyn Repository,
    comparison: &BranchComparison,
) -> Result<bool> {
    if !comparison.branch_snapshot_available || !comparison.comparison_snapshot_available {
        return Ok(false);
    }
    for hash in snapshot_requirements(comparison).keys() {
        oak_core::ensure_empty_blob(repo, &Hash(hash.clone()))?;
        let Some((_, mut reader)) = repo.blob_reader(&Hash(hash.clone()))? else {
            return Ok(false);
        };
        if !oak_core::hash_reader(&mut reader).is_ok_and(|(found, _)| found.as_str() == hash) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn raw_url(remote: &RemoteIdentity, head: &Hash, path: &str) -> Option<reqwest::Url> {
    // Reject dot components before Url can normalize them into another route.
    // Segment encoding preserves literal ?, #, %, slashes in identities, and UTF-8.
    let segments: Vec<_> = path.split('/').collect();
    if segments
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == "..")
        || [remote.owner.as_str(), remote.repo_name.as_str()]
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return None;
    }
    let mut url = reqwest::Url::parse(&remote.remote_url).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend([
            "api",
            &remote.owner,
            &remote.repo_name,
            "raw",
            head.as_str(),
        ])
        .extend(segments);
    Some(url)
}

/// Why a verified raw read produced no bytes. Never carries response bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawReadFailure {
    /// The path cannot be expressed as a raw route without normalization.
    InvalidPath,
    /// The shared byte budget or deadline ran out.
    Budget,
    /// The server refused access (401/403).
    Denied,
    /// The server has no such commit/path (404).
    NotFound,
    /// Any other non-success status or transport failure.
    Unavailable,
    /// Bytes arrived but did not hash to the frozen manifest hash.
    HashMismatch,
}

impl RawReadFailure {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InvalidPath => "invalid_path",
            Self::Budget => "budget_exhausted",
            Self::Denied => "access_denied",
            Self::NotFound => "not_found",
            Self::Unavailable => "unavailable",
            Self::HashMismatch => "hash_mismatch",
        }
    }
}

/// One bounded GET of `raw/{head}/{path}`, admitted only when the bytes hash
/// to `hash` (taken from a frozen manifest, never from the response).
pub(crate) async fn read_raw_verified(
    client: &reqwest::Client,
    remote: &RemoteIdentity,
    head: &Hash,
    path: &str,
    hash: &Hash,
    budget: &mut ReviewPreparationBudget,
) -> std::result::Result<Vec<u8>, RawReadFailure> {
    let url = raw_url(remote, head, path).ok_or(RawReadFailure::InvalidPath)?;
    let mut request = client.get(url);
    if let Some(token) = remote.token.as_deref() {
        request = request.bearer_auth(token);
    }
    budget.record_raw_request();
    // Both response headers and every body frame share the original preparation
    // deadline. No retry, error-body reflection, or ordinary-fetch fallback.
    let response = match tokio::time::timeout(budget.remaining(), request.send()).await {
        Ok(response) => response.map_err(|_| RawReadFailure::Unavailable)?,
        Err(_) => {
            budget.record_exhaustion("time");
            return Err(RawReadFailure::Budget);
        }
    };
    match response.status().as_u16() {
        200..=299 => {}
        401 | 403 => return Err(RawReadFailure::Denied),
        404 => return Err(RawReadFailure::NotFound),
        _ => return Err(RawReadFailure::Unavailable),
    }
    if response
        .content_length()
        .is_some_and(|n| n > budget.bytes_left as u64)
    {
        budget.record_exhaustion("bytes");
        return Err(RawReadFailure::Budget);
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let Ok(next) = tokio::time::timeout(budget.remaining(), stream.next()).await else {
            budget.record_exhaustion("time");
            return Err(RawReadFailure::Budget);
        };
        let Some(frame) = next else {
            break;
        };
        let frame = frame.map_err(|_| RawReadFailure::Unavailable)?;
        if frame.len() > budget.bytes_left {
            budget.record_exhaustion("bytes");
            return Err(RawReadFailure::Budget);
        }
        budget.bytes_left -= frame.len();
        budget.record_downloaded_bytes(frame.len());
        bytes.extend_from_slice(&frame);
    }
    if oak_core::hash_bytes(&bytes) != *hash {
        return Err(RawReadFailure::HashMismatch);
    }
    budget.record_verified_object();
    Ok(bytes)
}

/// Upper bound on raw reads one remote diff may issue; matches the review
/// preparation's content cap.
const MAX_DIFF_HYDRATION_OBJECTS: usize = 256;

/// Per-file outcome of bounded remote diff hydration (fb-197).
#[derive(Debug, Default)]
pub(super) struct DiffHydration {
    /// Display path -> why that file's bytes stayed unavailable
    /// (`remote_content_budget` or `remote_content_unavailable`).
    pub(super) unavailable: HashMap<String, &'static str>,
    /// Objects already present locally (no request issued).
    pub(super) reused_objects: usize,
    /// Objects fetched and admitted after hash verification.
    pub(super) downloaded_objects: usize,
}

/// One pinned side of a remote diff: an exact commit and its frozen manifest.
pub(super) struct DiffSide<'a> {
    pub(super) head: &'a Hash,
    pub(super) manifest: &'a Manifest,
}

/// Hydrate the content of exactly the listed files from the pinned sides,
/// through the same bounded, hash-verified, ref-free raw reads the remote
/// review uses. Unlike review preparation this is per-file best effort: a
/// file whose bytes cannot be acquired is reported, the others still render.
/// `files` is `(display path, lookup paths)`, lookup paths covering renames.
pub(super) async fn hydrate_diff_files(
    repo: &dyn Repository,
    remote: &RemoteIdentity,
    sides: &[DiffSide<'_>],
    files: &[(String, Vec<String>)],
    budget: &mut ReviewPreparationBudget,
) -> Result<DiffHydration> {
    let mut outcome = DiffHydration::default();
    let restricted = crate::commands::restricted::load_restricted_blobs(repo);
    let lost = crate::commands::known_loss::load_known_lost_blobs(repo);
    let client = crate::http::api_client(); // no redirects or credential forwarding
    let mut settled: HashMap<Hash, Option<&'static str>> = HashMap::new();
    let mut requests = 0usize;
    for (display, lookups) in files {
        let mut file_failure: Option<&'static str> = None;
        for side in sides {
            for lookup in lookups {
                let Some(entry) = side.manifest.get(lookup) else {
                    continue;
                };
                let hash = entry.blob_hash.clone();
                let result = match settled.get(&hash) {
                    Some(result) => *result,
                    None => {
                        let result = if repo.has_blob(&hash)?
                            || oak_core::ensure_empty_blob(repo, &hash)?
                        {
                            outcome.reused_objects += 1;
                            budget.record_reused_objects(1);
                            None
                        } else if restricted.contains(hash.as_str()) || lost.contains(hash.as_str())
                        {
                            // Markers never authorize a bypass read.
                            Some(OMITTED_REMOTE_CONTENT_UNAVAILABLE)
                        } else if requests >= MAX_DIFF_HYDRATION_OBJECTS {
                            budget.record_exhaustion("object_count");
                            Some(OMITTED_REMOTE_CONTENT_BUDGET)
                        } else if budget.remaining().is_zero() {
                            budget.record_exhaustion("time");
                            Some(OMITTED_REMOTE_CONTENT_BUDGET)
                        } else {
                            requests += 1;
                            match read_raw_verified(
                                &client,
                                remote,
                                side.head,
                                &repo.encode_path(lookup)?,
                                &hash,
                                budget,
                            )
                            .await
                            {
                                Ok(bytes) => {
                                    // Verified against the frozen manifest hash.
                                    repo.put_blob(bytes)?;
                                    outcome.downloaded_objects += 1;
                                    None
                                }
                                Err(RawReadFailure::Budget) => Some(OMITTED_REMOTE_CONTENT_BUDGET),
                                Err(_) => Some(OMITTED_REMOTE_CONTENT_UNAVAILABLE),
                            }
                        };
                        settled.insert(hash, result);
                        result
                    }
                };
                // An unservable side dominates a budget miss: rerunning alone
                // cannot fix it.
                file_failure = match (file_failure, result) {
                    (Some(OMITTED_REMOTE_CONTENT_UNAVAILABLE), _) => file_failure,
                    (_, Some(reason)) => Some(reason),
                    (current, None) => current,
                };
            }
        }
        if let Some(reason) = file_failure {
            outcome.unavailable.insert(display.clone(), reason);
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn read_request_headers(stream: &mut tokio::net::TcpStream) {
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 8192);
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).await.unwrap();
            headers.push(byte[0]);
        }
    }

    fn remote(url: String) -> RemoteIdentity {
        RemoteIdentity {
            remote_url: url,
            owner: "oak".into(),
            repo_name: "oak".into(),
            token: None,
        }
    }

    #[test]
    fn raw_urls_encode_segments_and_reject_route_traversal() {
        let mut remote = remote("https://oak.space".into());
        remote.owner = "a/b?#%".into();
        remote.repo_name = "répo".into();
        let hash = oak_core::hash_bytes(b"head");
        let url = raw_url(&remote, &hash, "dir/a #?%é.txt").unwrap();
        assert!(url.as_str().contains("/a%2Fb%3F%23%25/r%C3%A9po/raw/"));
        assert!(url.as_str().ends_with("/dir/a%20%23%3F%25%C3%A9.txt"));
        assert!(url.query().is_none());
        assert!(url.fragment().is_none());
        for path in ["../secret", "a/../secret", "./file", "/file", "a//b"] {
            assert!(raw_url(&remote, &hash, path).is_none());
        }
        // An encoded dot sequence in a literal filename must stay literal.
        assert!(raw_url(&remote, &hash, "%2e%2e/file")
            .unwrap()
            .path()
            .ends_with("/%252e%252e/file"));
    }

    #[tokio::test]
    async fn raw_content_uses_one_cumulative_byte_budget() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 32]))
            .mount(&server)
            .await;
        let hash = oak_core::hash_bytes(&[b'x'; 32]);
        let mut budget = ReviewPreparationBudget::new();
        budget.bytes_left = 64;
        let client = crate::http::api_client();
        for _ in 0..2 {
            assert!(read_raw_verified(
                &client,
                &remote(server.uri()),
                &hash,
                "file",
                &hash,
                &mut budget
            )
            .await
            .is_ok());
        }
        assert_eq!(budget.bytes_left, 0);
        assert!(read_raw_verified(
            &client,
            &remote(server.uri()),
            &hash,
            "file",
            &hash,
            &mut budget
        )
        .await
        .is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn raw_stream_without_content_length_enforces_64_byte_boundary() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        for size in [64, 65] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_request_headers(&mut stream).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                stream.write_all(&vec![b'x'; size]).await.unwrap();
                stream.shutdown().await.unwrap();
            });
            let hash = oak_core::hash_bytes(&vec![b'x'; size]);
            let mut budget = ReviewPreparationBudget::new();
            budget.bytes_left = 64;
            let result = read_raw_verified(
                &crate::http::api_client(),
                &remote(format!("http://{address}")),
                &hash,
                "file",
                &hash,
                &mut budget,
            )
            .await;
            assert_eq!(result.is_ok(), size == 64);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn raw_redirect_never_forwards_credentials_or_requests_a_second_endpoint() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/private"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/private", server.uri())),
            )
            .mount(&server)
            .await;
        let mut remote = remote(server.uri());
        remote.token = Some("test-only-credential".into());
        let hash = oak_core::hash_bytes(b"x");
        assert!(read_raw_verified(
            &crate::http::api_client(),
            &remote,
            &hash,
            "file",
            &hash,
            &mut ReviewPreparationBudget::new()
        )
        .await
        .is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn shared_deadline_bounds_headers_and_body() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        for stall_headers in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_request_headers(&mut stream).await;
                if !stall_headers {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n")
                        .await
                        .unwrap();
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            });
            let hash = oak_core::hash_bytes(b"x");
            let mut budget =
                ReviewPreparationBudget::with_limits(64, std::time::Duration::from_millis(50));
            let start = std::time::Instant::now();
            assert!(read_raw_verified(
                &crate::http::api_client(),
                &remote(format!("http://{address}")),
                &hash,
                "file",
                &hash,
                &mut budget
            )
            .await
            .is_err());
            assert!(start.elapsed() < std::time::Duration::from_secs(2));
            server.abort();
        }
    }
}
