//! Shared HTTP plumbing for talking to an Oak remote.
//!
//! API requests must never follow redirects silently: reqwest's default
//! policy rewrites a redirected POST into a GET (per the HTTP spec for
//! 301/302), so when a host moves (oakvcs.com → oak.space) `POST /push`
//! quietly became a GET against the new origin and died with an opaque
//! 405 — while GET-based commands kept working and masked the move.
//! [`api_client`] disables redirect following, and [`server_error`] turns
//! the resulting 3xx into a structured [`OakError::RemoteMoved`]. When the
//! redirect target is a trusted Oak host (see [`is_trusted_origin`]),
//! `oak push` / `oak pull` catch that error, retarget the repo's stored
//! remote, and retry once; for any other target the error's message tells
//! the user to re-run with `--server <origin>`.

use oak_core::OakError;

/// A mutation request may have committed once it was sent. Transport errors,
/// ambiguous statuses, and invalid receipts therefore cannot be reported as
/// rollback. Keep the reason caller-controlled: remote bodies, URLs, and
/// parser diagnostics can contain credentials or private content.
pub(crate) fn publication_unconfirmed(
    operation: impl Into<String>,
    reason: impl Into<String>,
    reconciliation_commands: Vec<String>,
) -> OakError {
    OakError::PublicationUnconfirmed {
        operation: operation.into(),
        reason: reason.into(),
        reconciliation_commands,
    }
}

/// Status codes that do not prove whether a non-idempotent mutation landed.
/// Redirects are ambiguous here because publication requests are never
/// replayed automatically at another origin.
pub(crate) fn publication_status_is_unconfirmed(status: reqwest::StatusCode) -> bool {
    status.is_redirection()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// Longest response-body excerpt included in an error message. Keeps a
/// stray HTML error page from flooding the terminal.
const MAX_BODY_EXCERPT: usize = 500;

const PUBLICATION_RECEIPT_MAX_BYTES: usize = 64 * 1024;
const PUBLICATION_RECEIPT_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const PUBLICATION_REPLY_HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const PUBLICATION_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PublicationReceiptReadError {
    #[error("the publication receipt exceeded 65536 bytes")]
    Oversized,
    #[error("the publication receipt body timed out")]
    TimedOut,
    #[error("the publication receipt stream failed")]
    StreamFailed,
}

#[derive(Debug)]
enum PublicationWaitError<E> {
    Transport(E),
    BodySignalLost,
    ReplyTimedOut,
}

async fn wait_for_publication_response<F, T, E>(
    response: F,
    mut body_consumed: tokio::sync::oneshot::Receiver<()>,
    reply_timeout: std::time::Duration,
) -> std::result::Result<T, PublicationWaitError<E>>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
{
    tokio::pin!(response);
    tokio::select! {
        result = &mut response => return result.map_err(PublicationWaitError::Transport),
        consumed = &mut body_consumed => {
            if consumed.is_err() {
                return Err(PublicationWaitError::BodySignalLost);
            }
        }
    }
    tokio::time::timeout(reply_timeout, &mut response)
        .await
        .map_err(|_| PublicationWaitError::ReplyTimedOut)?
        .map_err(PublicationWaitError::Transport)
}

/// Send one non-idempotent publication request without retrying it. The
/// request-body stream remains unbounded, preserving the existing allowance
/// for slow valid uploads. The fixed reply-header wait starts only after Hyper
/// consumes the last body chunk (which is a transport-consumption boundary,
/// not a server acknowledgement). The caller still owns status and receipt-
/// shape interpretation.
pub(crate) async fn send_publication_request(
    request: reqwest::RequestBuilder,
    body: Vec<u8>,
    operation: &str,
    reconciliation_commands: &[String],
) -> oak_core::Result<reqwest::Response> {
    send_publication_request_with_reply_timeout(
        request,
        body,
        operation,
        reconciliation_commands,
        PUBLICATION_REPLY_HEADER_TIMEOUT,
    )
    .await
}

pub(crate) async fn send_publication_request_with_reply_timeout(
    request: reqwest::RequestBuilder,
    body: Vec<u8>,
    operation: &str,
    reconciliation_commands: &[String],
    reply_timeout: std::time::Duration,
) -> oak_core::Result<reqwest::Response> {
    let body_len = body.len();
    let body = std::sync::Arc::new(body);
    let (body_consumed_tx, body_consumed_rx) = tokio::sync::oneshot::channel();
    let request = if body_len == 0 {
        // Hyper does not poll an empty body stream when Content-Length is
        // zero, so report completion directly for bodyless mutations.
        let _ = body_consumed_tx.send(());
        request.body(Vec::new())
    } else {
        let stream = futures_util::stream::unfold(
            (body, 0usize, Some(body_consumed_tx)),
            |(body, offset, mut body_consumed_tx)| async move {
                if offset >= body.len() {
                    return None;
                }
                let end = offset
                    .saturating_add(PUBLICATION_UPLOAD_CHUNK_BYTES)
                    .min(body.len());
                let chunk = body[offset..end].to_vec();
                if end == body.len() {
                    if let Some(body_consumed_tx) = body_consumed_tx.take() {
                        let _ = body_consumed_tx.send(());
                    }
                }
                Some((
                    Ok::<Vec<u8>, std::io::Error>(chunk),
                    (body, end, body_consumed_tx),
                ))
            },
        );
        request.body(reqwest::Body::wrap_stream(stream))
    };
    let response = request
        .header(reqwest::header::CONTENT_LENGTH, body_len.to_string())
        .send();
    wait_for_publication_response(
        response,
        body_consumed_rx,
        reply_timeout,
    )
    .await
    .map_err(|error| {
        let reason = match error {
            PublicationWaitError::Transport(_) => {
                "the response headers were not received after the request was sent"
            }
            PublicationWaitError::BodySignalLost => {
                "request body transmission could not be tracked"
            }
            PublicationWaitError::ReplyTimedOut => {
                "response headers did not arrive within the bounded wait after the request body was consumed"
            }
        };
        publication_unconfirmed(
            operation,
            reason,
            reconciliation_commands.to_vec(),
        )
    })
}

/// Consume a mutation receipt only after response headers have arrived. The
/// fixed timeout therefore never includes request-body upload time. Both the
/// declared and streamed sizes are bounded, and transport diagnostics are
/// deliberately discarded because they can contain credential-bearing URLs.
pub(crate) async fn bounded_publication_body(
    response: reqwest::Response,
) -> std::result::Result<Vec<u8>, PublicationReceiptReadError> {
    bounded_publication_body_with_timeout(response, PUBLICATION_RECEIPT_BODY_TIMEOUT).await
}

async fn bounded_publication_body_with_timeout(
    mut response: reqwest::Response,
    timeout: std::time::Duration,
) -> std::result::Result<Vec<u8>, PublicationReceiptReadError> {
    if response
        .content_length()
        .is_some_and(|length| length > PUBLICATION_RECEIPT_MAX_BYTES as u64)
    {
        return Err(PublicationReceiptReadError::Oversized);
    }
    tokio::time::timeout(timeout, async move {
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| PublicationReceiptReadError::StreamFailed)?
        {
            if chunk.len() > PUBLICATION_RECEIPT_MAX_BYTES.saturating_sub(body.len()) {
                return Err(PublicationReceiptReadError::Oversized);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| PublicationReceiptReadError::TimedOut)?
}

/// Read a download's body, refusing one larger than `max` bytes — by its
/// declared Content-Length before reading, or as it streams — so a server
/// can't make the client buffer more than the object it asked for.
pub(crate) async fn bytes_capped(
    mut response: reqwest::Response,
    max: u64,
    what: &str,
) -> oak_core::Result<Vec<u8>> {
    let oversized = || {
        OakError::Server(format!(
            "{what} is larger than the {max} bytes expected; refusing to download it"
        ))
    };
    if response.content_length().is_some_and(|length| length > max) {
        return Err(oversized());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?
    {
        if chunk.len() as u64 > max.saturating_sub(body.len() as u64) {
            return Err(oversized());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The most bytes a stored chunk's download may carry: a chunk's plaintext
/// is at most [`oak_core::chunking::MAX_CHUNK_SIZE`] (or its declared length,
/// if larger), and the stored zstd form is only ever smaller; the slack
/// covers framing.
pub(crate) fn chunk_download_cap(declared: u64) -> u64 {
    declared.max(oak_core::chunking::MAX_CHUNK_SIZE as u64) + 64 * 1024
}

/// Default total time bound for read-only diagnostic requests (`oak auth
/// status`, `oak repo list`). The shared [`api_client`] has no total request
/// timeout so long transfers are never cut off (only connect and per-read
/// stall bounds, see [`stall_bounds`]); these small reads opt in per request
/// instead, so a stalled server yields a quick typed "timed out" answer.
pub const READ_ONLY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The per-request bound for read-only diagnostics. `OAK_PROBE_TIMEOUT_SECS`
/// (1..=300) overrides the default for slow links and tests.
pub fn read_only_probe_timeout() -> std::time::Duration {
    probe_timeout_override().unwrap_or(READ_ONLY_PROBE_TIMEOUT)
}

/// Total deadline for the one small request that verifies a remote head on
/// the way to something else (branch creation, `oak merge --dry-run`).
/// Short, because the caller is waiting to do
/// local work and has a truthful fallback ("not verified").
pub const HEAD_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// [`HEAD_PROBE_TIMEOUT`], or a valid `OAK_PROBE_TIMEOUT_SECS` (1..=300). An
/// invalid value is ignored: the documented default applies.
pub fn head_probe_timeout() -> std::time::Duration {
    probe_timeout_override().unwrap_or(HEAD_PROBE_TIMEOUT)
}

fn probe_timeout_override() -> Option<std::time::Duration> {
    std::env::var("OAK_PROBE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| (1..=300).contains(secs))
        .map(std::time::Duration::from_secs)
        .map(crate::test_waits::scaled_in_child)
}

/// An API client for requests that follow a head probe: connecting and each
/// read are bounded, so a stalled or blackholed server fails the request
/// instead of hanging the command, while a transfer that keeps delivering
/// bytes is never cut off (there is no total deadline).
pub fn stall_bounded_api_client() -> reqwest::Client {
    ensure_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(head_probe_timeout())
        .read_timeout(read_only_probe_timeout());
    if let Some(view) = active_view() {
        builder = builder.default_headers(view_headers(&view));
    }
    builder
        .build()
        .expect("building a reqwest client with timeouts cannot fail")
}

/// How long connecting to the server may take before the request fails.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Default bound on a single stalled read (no bytes at all for this long).
/// It resets on every read, so a transfer that keeps delivering bytes is never
/// cut off; it only ends requests whose server or connection went silent
/// (a half-open connection after sleep or a network change, a stalled server).
pub const STALL_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// [`STALL_READ_TIMEOUT`], or a valid `OAK_HTTP_READ_TIMEOUT_SECS` (1..=3600).
pub fn stall_read_timeout() -> std::time::Duration {
    std::env::var("OAK_HTTP_READ_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| (1..=3600).contains(secs))
        .map(std::time::Duration::from_secs)
        .map(crate::test_waits::scaled_in_child)
        .unwrap_or(STALL_READ_TIMEOUT)
}

/// Connection-level bounds every long-lived client carries: a connect
/// timeout, a per-read stall timeout and TCP keepalive. Requests that need a
/// tighter total deadline still set `.timeout(..)` per request.
pub(crate) fn stall_bounds(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(stall_read_timeout())
        .tcp_keepalive(std::time::Duration::from_secs(30))
}

const NO_CONNECTION: &str = "could not connect";

/// Coarse, secret-free description of a transport failure. reqwest's own
/// messages can embed URLs, so only the failure class is reported.
pub fn transport_failure_reason(error: &reqwest::Error, timeout: std::time::Duration) -> String {
    if error.is_timeout() {
        format!("timed out after {timeout:?}")
    } else if error.is_connect() {
        NO_CONNECTION.to_string()
    } else if error.is_body() || error.is_decode() {
        "the response body could not be read".to_string()
    } else {
        "request failed".to_string()
    }
}

/// A request that got no answer, found in the HTTP client's own message for
/// it (`error sending request for url (URL)`), which names the full URL.
pub(crate) struct UnansweredRequest {
    /// The server's origin, or what to call it when it is file storage.
    pub server: String,
    /// The request went to Oak's API, not to file storage.
    pub is_api: bool,
    /// Where the client's message sits in the text.
    span: std::ops::Range<usize>,
}

/// The first [`UnansweredRequest`] in `text`.
pub(crate) fn unanswered_request(text: &str) -> Option<UnansweredRequest> {
    const MESSAGE: &str = "error sending request for url (";
    let start = text.find(MESSAGE)?;
    let url_start = start + MESSAGE.len();
    // A bounded message can have lost the closing parenthesis.
    let url_end = text[url_start..]
        .find([')', '…'])
        .map_or(text.len(), |len| url_start + len);
    let url = reqwest::Url::parse(&text[url_start..url_end]).ok()?;
    let is_api = url.path().contains("/api/");
    Some(UnansweredRequest {
        server: if is_api {
            url.origin().ascii_serialization()
        } else {
            "the server's file storage".to_string()
        },
        is_api,
        span: start..(url_end + 1).min(text.len()),
    })
}

/// The server in a message that ends `URL: could not connect`
/// ([`transport_failure_reason`]'s words after the server asked).
pub(crate) fn refused_connection(text: &str) -> Option<&str> {
    let url = text
        .strip_suffix(NO_CONNECTION)?
        .strip_suffix(": ")?
        .rsplit(' ')
        .next()?;
    url.contains("://").then_some(url)
}

/// `text` with the client's message for an [`UnansweredRequest`] replaced by
/// `can't reach SERVER`, for errors carried inside another sentence.
pub(crate) fn name_unreachable_server(text: &str) -> String {
    let Some(failed) = unanswered_request(text) else {
        return text.to_string();
    };
    let before = &text[..failed.span.start];
    format!(
        "{}can't reach {}{}",
        before.strip_suffix("HTTP error: ").unwrap_or(before),
        failed.server,
        text.get(failed.span.end..).unwrap_or_default()
    )
}

/// A URL safe to print: any `user:password@` userinfo is removed. A URL
/// without userinfo is returned byte-for-byte unchanged. Text that does not
/// parse as a URL is returned with everything up to the last `@` in its
/// authority dropped, so a credential never survives either way.
pub fn redact_url_userinfo(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if parsed.username().is_empty() && parsed.password().is_none() {
            return url.to_string();
        }
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if scheme.is_empty() {
        format!("{host}{path}")
    } else {
        format!("{scheme}://{host}{path}")
    }
}

/// User-Agent sent on every request the CLI makes. reqwest sends no
/// User-Agent by default, and bot rules in front of a server discriminate against
/// UA-less requests (a byte-identical request with a UA succeeds where the
/// bare one 404s) — so every client the CLI constructs must set this.
pub const USER_AGENT: &str = concat!("oak-cli/", env!("CARGO_PKG_VERSION"));

/// Install the process-default rustls [`CryptoProvider`] exactly once.
///
/// The provider is aws-lc-rs, whose key exchange groups put X25519MLKEM768
/// (hybrid post-quantum) first, from the `prefer-post-quantum` feature (see
/// the workspace Cargo.toml). reqwest is built on `rustls-no-provider`, so
/// constructing *any* `reqwest::Client` panics with "no process-level
/// CryptoProvider available" unless a provider was installed first. `main()` installs it at
/// startup, but library code paths and tests build clients without going
/// through `main`, so every client constructor calls this first. Idempotent
/// and cheap after the first call.
///
/// [`CryptoProvider`]: rustls::crypto::CryptoProvider
pub fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Err means a provider is already installed — fine, that's the goal.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// The view a view checkout holds. While one is active every API
/// request carries it as `oak-view-*` headers, scoped by `oak-view-repo` to
/// this checkout's repo (the server ignores them on requests for any other
/// repo), so pull, push, commits/info, the clone preflight and the branch
/// list all answer in view commits without each call site knowing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveView {
    /// `owner/name` of the repo the view is of.
    pub repo: String,
    /// The view in `ViewSpec` canonical form.
    pub spec: String,
}

static ACTIVE_VIEW: std::sync::RwLock<Option<ActiveView>> = std::sync::RwLock::new(None);

/// Where [`active_view`] still has to look for the checkout's view, set by
/// [`read_view_on_first_request`].
static PENDING_VIEW: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Select (or clear) the view every later [`api_client`] carries.
pub fn set_active_view(view: Option<ActiveView>) {
    *PENDING_VIEW.lock().unwrap_or_else(|p| p.into_inner()) = None;
    *ACTIVE_VIEW.write().unwrap_or_else(|p| p.into_inner()) = view;
}

/// Like `set_active_view(checkout_view(dir))`, but the checkout is only read
/// when something asks for the view, i.e. builds an API client. Commands that
/// stay local never open the database a second time. Only for commands that
/// leave the checkout where it is: a checkout gone by the first request would
/// read as one without a view.
pub fn read_view_on_first_request(dir: &std::path::Path) {
    set_active_view(None);
    *PENDING_VIEW.lock().unwrap_or_else(|p| p.into_inner()) = Some(dir.to_path_buf());
}

/// The view the checkout at or above `dir` holds, if it is a view checkout.
pub fn checkout_view(dir: &std::path::Path) -> Option<ActiveView> {
    let ctx = crate::resolve::resolve(dir).ok()?;
    // Not `ctx.db_path()`: an update in progress (this command's own switch,
    // say) doesn't change which view the checkout holds.
    let db = ctx.oak_dir.join("oak.db");
    let repo = oak_core::SqliteRepository::open_read_only(&db).ok()?;
    view_of_checkout(&repo)
}

pub fn active_view() -> Option<ActiveView> {
    {
        // Held across the read, so a concurrent request waits for the view
        // instead of going out without it.
        let mut pending = PENDING_VIEW.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dir) = pending.take() {
            *ACTIVE_VIEW.write().unwrap_or_else(|p| p.into_inner()) = checkout_view(&dir);
        }
    }
    ACTIVE_VIEW
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// The view `repo` (a checkout) holds, if it is a view checkout.
pub fn view_of_checkout(repo: &dyn oak_core::Repository) -> Option<ActiveView> {
    use oak_core::MetadataKey;
    let spec = repo
        .get_metadata(MetadataKey::ViewSpec)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())?;
    let owner = repo.get_metadata(MetadataKey::RepoOwner).ok().flatten()?;
    let name = repo.get_metadata(MetadataKey::RepoName).ok().flatten()?;
    Some(ActiveView {
        repo: format!("{owner}/{name}"),
        spec,
    })
}

/// Client for Oak API requests. Never follows redirects — a 3xx response
/// reaches the caller's status check, where [`server_error`] reports the
/// moved remote instead of replaying the request (as a GET) elsewhere.
///
/// One process-wide client: constructing a fresh `reqwest::Client` per call
/// gave every logical phase its own empty connection pool, so a multi-step
/// flow (clone's resolve-HEAD → manifest → blob-metadata, push's
/// head-check → dedup → upload) paid a new TCP+TLS+h2 handshake (~70-90ms
/// against oak.space) per step and closed the old connection behind it.
/// `reqwest::Client` is an `Arc` around its pool, so cloning the shared one
/// is cheap and every step reuses the warm connection. A pooled connection
/// whose driver task died (e.g. its tokio runtime ended — the CLI builds
/// more than one) is evicted on checkout and replaced with a fresh dial,
/// the same cost as the old per-call behavior.
pub fn api_client() -> reqwest::Client {
    #[cfg(debug_assertions)]
    {
        runtime_scoped_api_client()
    }
    #[cfg(not(debug_assertions))]
    {
        use std::sync::Mutex;
        static CLIENTS: Mutex<Vec<(Option<ActiveView>, reqwest::Client)>> = Mutex::new(Vec::new());
        let view = active_view();
        let mut clients = CLIENTS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, client)) = clients.iter().find(|(v, _)| *v == view) {
            return client.clone();
        }
        let client = build_api_client(view.as_ref());
        clients.push((view, client.clone()));
        client
    }
}

fn build_api_client(view: Option<&ActiveView>) -> reqwest::Client {
    api_client_builder(view)
        .build()
        .expect("building a reqwest client with a redirect policy cannot fail")
}

fn api_client_builder(view: Option<&ActiveView>) -> reqwest::ClientBuilder {
    ensure_crypto_provider();
    let mut builder = stall_bounds(
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none()),
    );
    // Every request says this client understands encrypted paths, so a server
    // knows it won't write plaintext under one.
    let mut headers = view.map(view_headers).unwrap_or_default();
    headers.insert(
        reqwest::header::HeaderName::from_static(oak_core::crypt::CLIENT_SUPPORT_HEADER),
        reqwest::header::HeaderValue::from_static(oak_core::crypt::CLIENT_SUPPORT_VALUE),
    );
    builder = builder.default_headers(headers);
    builder
}

/// `builder` with the API key, when there is one, as its bearer token.
pub(crate) fn with_auth(
    builder: reqwest::RequestBuilder,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    match api_key {
        Some(key) => builder.header("authorization", format!("Bearer {key}")),
        None => builder,
    }
}

/// An API client (same identity, redirect policy and view headers as
/// [`api_client`]) on its own HTTP/1.1 connections. For small control
/// requests that must not queue behind large request bodies multiplexed on
/// the shared HTTP/2 API connection.
pub(crate) fn dedicated_http1_api_client(connections: usize) -> reqwest::Client {
    api_client_builder(active_view().as_ref())
        .http1_only()
        .pool_max_idle_per_host(connections)
        .tcp_nodelay(true)
        .build()
        .unwrap_or_else(|_| api_client())
}

/// The `oak-view-*` headers for `view`.
fn view_headers(view: &ActiveView) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderName, HeaderValue};
    let mut headers = reqwest::header::HeaderMap::new();
    let encoded = oak_core::urlencoding::encode(&view.spec).into_owned();
    for (name, value) in [
        ("oak-view-repo", view.repo.as_str()),
        ("oak-view-protocol", oak_core::VIEW_PROTOCOL),
        ("oak-view", encoded.as_str()),
    ] {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    headers
}

/// Debug-build (tests: `cargo test`'s default profile) variant of the shared
/// client: one pool per Tokio runtime instead of one per process.
///
/// Under `cargo test` many `#[tokio::test]` runtimes live and die inside one
/// process and wiremock recycles listener addresses between tests. With a
/// process-wide pool, a test can check out a keep-alive connection whose
/// dispatch task belongs to another test's runtime that is shutting down, and
/// the request fails with hyper's "runtime dropped the dispatch task" before
/// reaching its fixture. Keying the pool by runtime makes that impossible
/// while keeping connection reuse within a runtime (i.e. within a command).
/// Release builds keep the single process-wide client above unchanged; `cfg(test)`
/// is not used because integration tests link this crate compiled without it.
/// Outside any runtime a fresh, uncached client is returned, since it cannot be
/// attributed to one runtime. A bounded cache is enough: evicting a live
/// runtime's entry only costs that runtime a fresh pool.
#[cfg(debug_assertions)]
fn runtime_scoped_api_client() -> reqwest::Client {
    use std::sync::Mutex;
    const MAX_RUNTIMES: usize = 64;
    type Key = (tokio::runtime::Id, Option<ActiveView>);
    static CLIENTS: Mutex<Vec<(Key, reqwest::Client)>> = Mutex::new(Vec::new());

    let view = active_view();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return build_api_client(view.as_ref());
    };
    let key = (handle.id(), view);
    let mut clients = CLIENTS.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some((_, client)) = clients.iter().find(|(k, _)| *k == key) {
        return client.clone();
    }
    let client = build_api_client(key.1.as_ref());
    if clients.len() == MAX_RUNTIMES {
        clients.remove(0);
    }
    clients.push((key, client.clone()));
    client
}

pub(crate) mod ahead;

const IDEMPOTENT_MAX_ATTEMPTS: usize = 5;
const IDEMPOTENT_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);

pub fn retryable_idempotent_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::REQUEST_TIMEOUT
            | reqwest::StatusCode::TOO_MANY_REQUESTS
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

fn retry_after(response: &reqwest::Response) -> std::time::Duration {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .unwrap_or_default()
}

/// Replay an idempotent API request across transient admission/upstream
/// failures. The caller owns the overall deadline so a retry can never make a
/// clone, pull, or push wait forever. Mutating publication requests must not
/// use this helper.
pub async fn send_idempotent_with_retry_until(
    request: reqwest::RequestBuilder,
    context: &str,
    deadline: tokio::time::Instant,
) -> oak_core::Result<reqwest::Response> {
    let template = request.try_clone().ok_or_else(|| {
        OakError::InvalidArgument(format!("{context} request body cannot be replayed safely"))
    })?;
    let mut backoff = std::time::Duration::from_millis(100);
    let mut last_error = String::new();
    for attempt_index in 0..IDEMPOTENT_MAX_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let attempt = template.try_clone().ok_or_else(|| {
            OakError::InvalidArgument(format!("{context} request body cannot be replayed safely"))
        })?;
        match attempt.timeout(remaining).send().await {
            Ok(response) if retryable_idempotent_status(response.status()) => {
                last_error = format!("HTTP {}", response.status());
                if attempt_index + 1 == IDEMPOTENT_MAX_ATTEMPTS {
                    break;
                }
                let wait = retry_after(&response)
                    .max(backoff)
                    .min(IDEMPOTENT_MAX_BACKOFF);
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if wait >= remaining {
                    break;
                }
                tokio::time::sleep(crate::test_waits::scaled(wait)).await;
                backoff = (backoff * 2).min(IDEMPOTENT_MAX_BACKOFF);
            }
            Ok(response) => return Ok(response),
            Err(error) => {
                last_error = error.to_string();
                if attempt_index + 1 == IDEMPOTENT_MAX_ATTEMPTS {
                    break;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if backoff >= remaining {
                    break;
                }
                tokio::time::sleep(crate::test_waits::scaled(backoff)).await;
                backoff = (backoff * 2).min(IDEMPOTENT_MAX_BACKOFF);
            }
        }
    }
    Err(OakError::Server(format!(
        "{context} exhausted its bounded idempotent retry budget: {last_error}"
    )))
}

const DOWNLOAD_ATTEMPTS: u32 = 3;

/// Download one stored object of at most `max` bytes, with its response
/// headers. An overloaded server, and a connection that is refused or cut
/// part-way, get another try: a transfer of thousands of objects would
/// otherwise fail over one of them. One that went silent doesn't, having
/// already been waited for.
pub(crate) async fn download(
    client: &reqwest::Client,
    url: &str,
    max: u64,
    what: &str,
) -> oak_core::Result<(Vec<u8>, reqwest::header::HeaderMap)> {
    let mut attempt = 1;
    loop {
        let started = std::time::Instant::now();
        let mut wait = std::time::Duration::from_millis(200) * attempt;
        let error = match client.get(url).send().await {
            Ok(response) if response.status().is_success() => {
                let headers = response.headers().clone();
                match bytes_capped(response, max, what).await {
                    Ok(bytes) => return Ok((bytes, headers)),
                    Err(error @ OakError::Http(_)) => error,
                    Err(error) => return Err(error),
                }
            }
            Ok(response) => {
                let again = retryable_idempotent_status(response.status());
                wait = wait.max(retry_after(&response)).min(IDEMPOTENT_MAX_BACKOFF);
                let error = OakError::Server(format!(
                    "Failed to download {what}: {}",
                    error_text(response).await
                ));
                if !again {
                    return Err(error);
                }
                error
            }
            Err(error) => OakError::Http(error.to_string()),
        };
        if attempt == DOWNLOAD_ATTEMPTS || started.elapsed() >= stall_read_timeout() {
            return Err(error);
        }
        crate::output::vlog(&format!(
            "downloading {what} failed ({error}); trying again"
        ));
        tokio::time::sleep(crate::test_waits::scaled(wait)).await;
        attempt += 1;
    }
}

/// Built-in origins the CLI may retarget a repo's remote to automatically
/// when the old host redirects there. Anything else requires an explicit
/// `oak push --server <origin>` from the user.
const TRUSTED_ORIGINS: &[&str] = &["https://oak.space"];

/// Whether `origin` (`scheme://host[:port]`) is a known Oak host that a
/// moved remote may be auto-updated to. `OAK_TRUSTED_REMOTES` — a
/// comma-separated list of origins — extends the built-in list; it exists
/// for tests, where the "new" host is a local mock server.
pub fn is_trusted_origin(origin: &str) -> bool {
    let origin = origin.trim_end_matches('/');
    if TRUSTED_ORIGINS
        .iter()
        .any(|t| t.eq_ignore_ascii_case(origin))
    {
        return true;
    }
    std::env::var("OAK_TRUSTED_REMOTES").is_ok_and(|extra| {
        extra
            .split(',')
            .map(|t| t.trim().trim_end_matches('/'))
            .any(|t| !t.is_empty() && t.eq_ignore_ascii_case(origin))
    })
}

/// Convert a non-success response into an `OakError`, always naming the
/// HTTP status (and body, when present) — `Server error:` with nothing
/// after the colon must never happen. A redirect to another origin becomes
/// the structured [`OakError::RemoteMoved`] so callers can follow a
/// trusted host move instead of just printing it.
pub async fn server_error(resp: reqwest::Response) -> OakError {
    if resp.status().is_redirection() {
        let origin = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(origin_from_location);
        if let Some(origin) = origin {
            return OakError::RemoteMoved { origin };
        }
    }
    if let Some(error) = credential_refusal(&resp) {
        return error;
    }
    let text = error_text(resp).await;
    // What every `/api/:owner/:name/...` route answers for a repository that
    // is gone, or that this credential isn't shown.
    let missing = text
        .strip_prefix("HTTP 404 Not Found: Repository '")
        .and_then(|rest| rest.strip_suffix("' not found"));
    match missing {
        Some(repo) => OakError::RemoteRepoNotFound(repo.to_string()),
        None => OakError::Server(text),
    }
}

/// The error for a 401: no credential was sent, or it has ended.
pub(crate) fn credential_refusal(resp: &reqwest::Response) -> Option<OakError> {
    (resp.status() == reqwest::StatusCode::UNAUTHORIZED).then(|| OakError::AuthRequired {
        remote: resp.url().origin().ascii_serialization(),
        status: 401,
    })
}

/// The most of a JSON API response the CLI reads.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// A response body, refused past [`MAX_RESPONSE_BYTES`].
pub(crate) async fn bounded_body(mut response: reqwest::Response) -> oak_core::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(OakError::Server(
            "server response exceeds the 4 MiB budget".to_string(),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?
    {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(bytes.len()) {
            return Err(OakError::Server(
                "server response exceeds the 4 MiB budget".to_string(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The message body for [`server_error`], for call sites that wrap it in
/// their own context (`format!("Failed to check chunks: {}", ...)`).
pub async fn error_text(resp: reqwest::Response) -> String {
    let status = resp.status();
    if status.is_redirection() {
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        if let Some(origin) = location.and_then(origin_from_location) {
            return OakError::RemoteMoved { origin }.to_string();
        }
        return match location {
            Some(loc) => format!("HTTP {status} (unexpected redirect to {loc})"),
            None => format!("HTTP {status} (redirect with no Location header)"),
        };
    }
    let body = resp.text().await.unwrap_or_default();
    let body = match json_error_message(body.trim()) {
        Some(msg) => msg,
        None => body.trim().to_string(),
    };
    let body = body.as_str();
    if body.is_empty() {
        format!("HTTP {status}")
    } else if body.len() > MAX_BODY_EXCERPT {
        let cut = body
            .char_indices()
            .take_while(|(i, _)| *i < MAX_BODY_EXCERPT)
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        format!("HTTP {status}: {}…", &body[..cut])
    } else {
        format!("HTTP {status}: {body}")
    }
}

/// The `error` field of a JSON `{"error":"..."}` body, when that's what the
/// body is. The server wraps every error in that envelope; unwrapping it
/// here keeps raw JSON out of user-facing messages.
pub fn json_error_message(body: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct ErrorBody {
        error: String,
    }
    serde_json::from_str::<ErrorBody>(body)
        .ok()
        .map(|b| b.error)
        .filter(|msg| !msg.trim().is_empty())
}

/// Extract `scheme://host[:port]` from a `Location` header value. Returns
/// `None` for relative redirects — those don't indicate a host move.
fn origin_from_location(location: &str) -> Option<String> {
    let url = reqwest::Url::parse(location).ok()?;
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{}://{host}:{port}", url.scheme())),
        None => Some(format!("{}://{host}", url.scheme())),
    }
}

#[cfg(test)]
mod view_header_tests {
    use super::*;

    #[test]
    fn view_headers_scope_the_view_to_its_repo() {
        let headers = view_headers(&ActiveView {
            repo: "acme/company".to_string(),
            spec: "+apps/web\n+libs/ui\n=AGENTS.md".to_string(),
        });
        assert_eq!(headers["oak-view-repo"], "acme/company");
        assert_eq!(headers["oak-view-protocol"], oak_core::VIEW_PROTOCOL);
        assert_eq!(
            headers["oak-view"], "%2Bapps%2Fweb%0A%2Blibs%2Fui%0A%3DAGENTS.md",
            "the spec's newlines are percent-encoded"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{origin_from_location, redact_url_userinfo};

    /// The provider every client uses offers hybrid post-quantum key
    /// exchange first, so a server that supports it never falls back to a
    /// classical-only handshake.
    #[test]
    fn the_crypto_provider_prefers_post_quantum_key_exchange() {
        super::ensure_crypto_provider();
        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("ensure_crypto_provider installs a provider");
        let first = provider.kx_groups.first().expect("some key exchange group");
        assert_eq!(first.name(), rustls::NamedGroup::X25519MLKEM768);
    }

    /// A view checkout's view is read by the first thing that asks for it,
    /// from anywhere in the checkout, and an explicit choice replaces it.
    #[test]
    fn the_checkout_view_is_read_on_first_request() {
        use oak_core::{MetadataKey, Repository, SqliteRepository};

        let temp = tempfile::TempDir::new().unwrap();
        let inside = temp.path().join("sub");
        std::fs::create_dir_all(temp.path().join(".oak")).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        let repo = SqliteRepository::open(&temp.path().join(".oak").join("oak.db")).unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "acme").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "web").unwrap();

        super::read_view_on_first_request(&inside);
        assert_eq!(super::active_view(), None);

        super::read_view_on_first_request(&inside);
        repo.set_metadata(MetadataKey::ViewSpec, "spec").unwrap();
        let view = super::ActiveView {
            repo: "acme/web".to_string(),
            spec: "spec".to_string(),
        };
        assert_eq!(super::active_view(), Some(view.clone()));
        // Read once: later changes to the checkout don't reach this command.
        repo.set_metadata(MetadataKey::ViewSpec, "other").unwrap();
        assert_eq!(super::active_view(), Some(view));

        super::read_view_on_first_request(&inside);
        super::set_active_view(None);
        assert_eq!(super::active_view(), None);
    }

    #[test]
    fn redact_url_userinfo_drops_credentials() {
        assert_eq!(
            redact_url_userinfo("https://user:s3cret@oak.example/"),
            "https://oak.example"
        );
        assert_eq!(
            redact_url_userinfo("http://tok@127.0.0.1:9"),
            "http://127.0.0.1:9"
        );
        assert_eq!(
            redact_url_userinfo("https://oak.example"),
            "https://oak.example"
        );
        let unparsable = redact_url_userinfo("weird://a:b@[bad/path");
        assert!(!unparsable.contains("a:b"), "{unparsable}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn publication_reply_timeout_starts_after_body_consumption() {
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            let _ = consumed_tx.send(());
        });
        let response = async {
            tokio::time::sleep(std::time::Duration::from_millis(65)).await;
            Ok::<_, ()>("receipt")
        };
        assert_eq!(
            super::wait_for_publication_response(
                response,
                consumed_rx,
                std::time::Duration::from_millis(40),
            )
            .await
            .unwrap(),
            "receipt"
        );

        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel();
        consumed_tx.send(()).unwrap();
        let stalled = async {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            Ok::<_, ()>("late")
        };
        assert!(matches!(
            super::wait_for_publication_response(
                stalled,
                consumed_rx,
                std::time::Duration::from_millis(20),
            )
            .await,
            Err(super::PublicationWaitError::ReplyTimedOut)
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_request_reader_does_not_spend_the_reply_header_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let header_end = loop {
                let mut chunk = vec![0u8; 64 * 1024];
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                received.extend_from_slice(&chunk[..read]);
                if let Some(offset) = received.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break offset + 4;
                }
            };
            let headers = String::from_utf8_lossy(&received[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(str::trim)
                        .and_then(|value| value.parse::<usize>().ok())
                })
                .unwrap();

            // Hold back reads longer than the reply-header budget. A timer
            // that starts before body-stream backpressure clears will fire.
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            let mut body_read = received.len() - header_end;
            let mut chunk = vec![0u8; 64 * 1024];
            while body_read < content_length {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                body_read += read;
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
        });

        let body = vec![b'x'; 16 * 1024 * 1024];
        let response = super::send_publication_request_with_reply_timeout(
            super::api_client().post(format!("http://{address}/publish")),
            body,
            "test publication",
            &[],
            // Well under the hold above, yet room for the server to drain
            // the buffered rest of the body and reply on a loaded machine.
            std::time::Duration::from_millis(300),
        )
        .await
        .expect("slow body transmission must not consume the reply-header budget");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accepted_request_with_lost_reply_is_unconfirmed_and_not_replayed() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let header_end = loop {
                let mut chunk = vec![0u8; 4096];
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                received.extend_from_slice(&chunk[..read]);
                if let Some(offset) = received.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break offset + 4;
                }
            };
            let headers = String::from_utf8_lossy(&received[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap();
            while received.len() - header_end < content_length {
                let mut chunk = vec![0u8; 4096];
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                received.extend_from_slice(&chunk[..read]);
            }
            accepted_tx
                .send(received[header_end..header_end + content_length].to_vec())
                .unwrap();
            // Drop the connection after accepting the full request and before
            // sending response headers: the client cannot infer rollback.
        });

        let body = br#"{"target":"abc"}"#.to_vec();
        let result = super::send_publication_request(
            super::api_client().post(format!("http://{address}/publish")),
            body.clone(),
            "test publication",
            &["oak branch show feature --remote --json".to_string()],
        )
        .await;
        assert_eq!(accepted_rx.await.unwrap(), body);
        assert!(matches!(
            result,
            Err(oak_core::OakError::PublicationUnconfirmed { .. })
        ));
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_never_accepted_is_still_reported_as_unconfirmed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);

        let result = super::send_publication_request(
            super::api_client().post(format!("http://{address}/publish")),
            b"request".to_vec(),
            "test publication",
            &["oak branch show feature --remote --json".to_string()],
        )
        .await;
        assert!(matches!(
            result,
            Err(oak_core::OakError::PublicationUnconfirmed { .. })
        ));
    }

    #[test]
    fn origin_extracted_from_absolute_location() {
        assert_eq!(
            origin_from_location("https://oak.space/api/acme/blog/push").as_deref(),
            Some("https://oak.space")
        );
    }

    #[test]
    fn origin_keeps_explicit_port() {
        assert_eq!(
            origin_from_location("http://localhost:8080/api").as_deref(),
            Some("http://localhost:8080")
        );
    }

    #[test]
    fn relative_location_is_not_a_host_move() {
        assert_eq!(origin_from_location("/login"), None);
    }

    #[test]
    fn json_error_envelope_is_unwrapped() {
        assert_eq!(
            super::json_error_message(r#"{"error":"Merge conflict: 1 file(s)"}"#).as_deref(),
            Some("Merge conflict: 1 file(s)")
        );
    }

    #[test]
    fn non_json_and_empty_error_bodies_pass_through() {
        assert_eq!(super::json_error_message("<html>502</html>"), None);
        assert_eq!(super::json_error_message(r#"{"error":""}"#), None);
        assert_eq!(super::json_error_message(r#"{"detail":"x"}"#), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idempotent_request_replays_exact_body_after_rate_limit() {
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = serde_json::json!({"hashes": ["a".repeat(64)]});
        Mock::given(method("POST"))
            .and(path("/chunks/download"))
            .and(body_json(body.clone()))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "0")
                    .set_body_string("busy"),
            )
            .with_priority(1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chunks/download"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "chunks": []
            })))
            .with_priority(2)
            .expect(1)
            .mount(&server)
            .await;

        let response = super::send_idempotent_with_retry_until(
            super::api_client()
                .post(format!("{}/chunks/download", server.uri()))
                .json(&body),
            "chunk download",
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idempotent_request_never_retries_auth_failure() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/private"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let response = super::send_idempotent_with_retry_until(
            super::api_client().post(format!("{}/private", server.uri())),
            "private read",
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    }

    /// Answers one connection per entry of `replies`, then closes it. Returns
    /// the address and, when done, how many were asked for.
    async fn raw_server(
        replies: Vec<&'static [u8]>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/object", listener.local_addr().unwrap());
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut chunk = [0; 1024];
                    let read = socket.read(&mut chunk).await.unwrap();
                    request.extend_from_slice(&chunk[..read]);
                }
                socket.write_all(reply).await.unwrap();
            }
        });
        (url, asked)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_download_that_is_cut_or_refused_for_now_is_tried_again() {
        let (url, _) = raw_server(vec![
            b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            // Half of what it promised, which must never pass for all of it.
            b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nhalf",
            b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nall here",
        ])
        .await;
        let (bytes, _) = super::download(&super::api_client(), &url, 8, "a chunk")
            .await
            .unwrap();
        assert_eq!(bytes, b"all here");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_download_that_cannot_work_is_not_tried_again() {
        let refused: [(&'static [u8], &str); 3] = [
            (
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "404",
            ),
            (
                b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "403",
            ),
            (
                b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\nconnection: close\r\n\r\ntoo large",
                "larger than the 8 bytes expected",
            ),
        ];
        for (reply, why) in refused {
            let (url, asked) = raw_server(vec![reply; 3]).await;
            let error = super::download(&super::api_client(), &url, 8, "a chunk")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(why), "{error}");
            assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1, "{why}");
        }
        // And one that keeps failing gives up.
        let busy = b"HTTP/1.1 503 Busy\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let (url, asked) = raw_server(vec![busy; 9]).await;
        let error = super::download(&super::api_client(), &url, 8, "a chunk")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("503"), "{error}");
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// Test builds must never hand one runtime a keep-alive connection whose
    /// dispatch task lives on another runtime: under `cargo test` that other
    /// runtime may be a finishing test, and the checkout then fails with
    /// "runtime dropped the dispatch task". Within one runtime the connection
    /// is still reused. Release builds keep the process-wide client.
    #[cfg(debug_assertions)]
    #[test]
    fn debug_api_client_does_not_share_connections_across_runtimes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let accepted = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/ping", listener.local_addr().unwrap());
        let server_accepted = Arc::clone(&accepted);
        let server = tokio::runtime::Runtime::new().unwrap();
        server.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                server_accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        while let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            buffer.drain(..end + 4);
                            if socket
                                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                });
            }
        });

        let get_twice = |runtime: &tokio::runtime::Runtime| {
            runtime.block_on(async {
                for _ in 0..2 {
                    let response = super::api_client().get(&url).send().await.unwrap();
                    assert_eq!(response.status(), reqwest::StatusCode::OK);
                    drop(response);
                    // The connection task returns the socket to the idle pool
                    // after `send` resolves. Without this wait, the next request
                    // can win that race and dial a new connection.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
        };
        // Both client runtimes stay alive, so a process-wide pool would hand
        // the first runtime's idle connection to the second runtime.
        // Multi-thread runtimes keep driving their connection tasks between
        // `block_on` calls, so reuse would succeed rather than hang.
        let runtime = || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap()
        };
        let (first, second) = (runtime(), runtime());
        get_twice(&first);
        assert_eq!(accepted.load(Ordering::SeqCst), 1, "reuse within a runtime");
        get_twice(&second);
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            2,
            "a second runtime must dial its own connection"
        );
    }
}

/// Remotes that refused a compressed push body: servers from before
/// `Content-Encoding: zstd` was accepted on `/push`. Kept for the process.
static PLAIN_PUSH_BODY_REMOTES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

/// Push bodies smaller than this go uncompressed: the saving is too small to
/// matter, and small pushes stay readable on the wire for debugging.
const COMPRESS_PUSH_BODY_MIN_BYTES: usize = 64 * 1024;

/// The zstd form of a push request body, or `None` to send it as it is.
///
/// A push is JSON that carries small files' content as arrays of numbers,
/// about 3.3 bytes per content byte for source code. Compressed at level 3,
/// a batch of kernel sources came to 0.27 bytes per content byte, so a large
/// upload that is bound by the uplink sends about a twelfth of the bytes.
/// `OAK_PUSH_COMPRESSION=off` turns it off.
pub(crate) fn compress_push_body(remote: &str, body: &[u8]) -> Option<Vec<u8>> {
    if !may_compress_push_body(remote, body) {
        return None;
    }
    zstd::bulk::compress(body, 3).ok()
}

fn may_compress_push_body(remote: &str, body: &[u8]) -> bool {
    body.len() >= COMPRESS_PUSH_BODY_MIN_BYTES
        && !std::env::var("OAK_PUSH_COMPRESSION").is_ok_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        })
        && !PLAIN_PUSH_BODY_REMOTES
            .lock()
            .expect("push body compression set poisoned")
            .contains(remote)
}

/// How far back [`compress_hashes`] finds a repeat. The server holds this much
/// more while it decodes a body at least this long.
const HASHES_WINDOW_LOG: u32 = 24;
/// Places [`compress_hashes`] remembers: enough for every hash in that window.
const HASHES_TABLE_LOG: u32 = 22;

/// Compress a body that is mostly hashes in hex. A hash can't be compressed,
/// but most of them are there twice: a new file's in its commit and in its
/// folder's tree, megabytes apart. The ordinary levels look too near, or
/// remember too few places, to find the second one.
fn compress_hashes(body: &[u8]) -> std::io::Result<Vec<u8>> {
    use zstd::zstd_safe::CParameter;
    let mut compressor = zstd::bulk::Compressor::new(1)?;
    compressor.set_parameter(CParameter::WindowLog(HASHES_WINDOW_LOG))?;
    compressor.set_parameter(CParameter::HashLog(HASHES_TABLE_LOG))?;
    compressor.compress(body)
}

/// Remotes that answered a compressed push body with a push receipt.
static COMPRESSED_PUSH_BODY_REMOTES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

/// Remember that `remote` read a compressed push body.
pub(crate) fn confirm_push_body_compression(remote: &str) {
    COMPRESSED_PUSH_BODY_REMOTES
        .lock()
        .expect("push body compression set poisoned")
        .insert(remote.to_string());
}

/// The zstd form of a publication body (a push that moves a head or stores
/// trees) or of a framed one, whose files are compressed already but whose
/// JSON isn't. `None` when that isn't smaller, and unless the server is
/// already known to read compressed push bodies.
/// A publication is never resent automatically, so it can't use the
/// refuse-then-resend fallback that blob preloads use; it waits until a
/// preload has shown the server reads them.
pub(crate) fn compress_publication_body(remote: &str, body: &[u8]) -> Option<Vec<u8>> {
    if !COMPRESSED_PUSH_BODY_REMOTES
        .lock()
        .expect("push body compression set poisoned")
        .contains(remote)
    {
        return None;
    }
    if !may_compress_push_body(remote, body) {
        return None;
    }
    compress_hashes(body)
        .ok()
        .filter(|compressed| compressed.len() < body.len())
}

/// Remember that `remote` reads only uncompressed push bodies.
pub(crate) fn disable_push_body_compression(remote: &str) {
    PLAIN_PUSH_BODY_REMOTES
        .lock()
        .expect("push body compression set poisoned")
        .insert(remote.to_string());
}

/// Whether a 400 body is the JSON extractor refusing what it was sent, which
/// is how a server that predates compressed push bodies answers one.
pub(crate) fn is_json_body_refusal(body: &str) -> bool {
    body.contains("Failed to parse the request body as JSON")
        || body.contains("Failed to deserialize the JSON body")
}

/// Repos (`{remote}/{owner}/{name}`) whose server said it reads framed push
/// bodies ([`oak_core::push_body`]).
static FRAMED_PUSH_REPOS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Remember what a repo's info said about push bodies.
pub(crate) fn note_push_body(remote: &str, endpoint_path: &str, push_body: Option<&str>) {
    let key = format!("{remote}/{endpoint_path}");
    let mut repos = FRAMED_PUSH_REPOS.lock().expect("framed push set poisoned");
    if push_body == Some(oak_core::push_body::PROTOCOL) {
        repos.insert(key);
        // Every such server reads a compressed JSON body too, which is what a
        // push without files of its own still is.
        confirm_push_body_compression(remote);
    } else {
        repos.remove(&key);
    }
}

/// Whether this repo's server reads framed push bodies.
pub(crate) fn push_body_is_framed(remote: &str, endpoint_path: &str) -> bool {
    let repos = FRAMED_PUSH_REPOS.lock().expect("framed push set poisoned");
    // What the server said about this repo, or (for one that isn't there
    // yet) about itself.
    repos.contains(&format!("{remote}/{endpoint_path}")) || repos.contains(&format!("{remote}/"))
}

#[cfg(test)]
mod push_body_compression_tests {
    use super::*;

    #[test]
    fn small_bodies_stay_plain() {
        assert!(compress_push_body("https://small.example", b"{}").is_none());
    }

    #[test]
    fn large_bodies_compress_until_the_remote_refuses() {
        let remote = "https://compress.example";
        let body = serde_json::to_vec(&serde_json::json!({
            "blobs": [{"content": b"int main(void) { return 0; }\n".repeat(4096)}]
        }))
        .unwrap();
        let compressed = compress_push_body(remote, &body).expect("compressed");
        assert!(compressed.len() * 10 < body.len());
        assert_eq!(zstd::decode_all(&compressed[..]).unwrap(), body);
        disable_push_body_compression(remote);
        assert!(compress_push_body(remote, &body).is_none());
    }

    /// Hex that doesn't repeat.
    fn hashes(count: usize) -> Vec<String> {
        (0..count)
            .map(|n| oak_core::hash_bytes(&n.to_le_bytes()).to_string())
            .collect()
    }

    #[test]
    fn a_hash_named_twice_far_apart_costs_little_the_second_time() {
        let remote = "https://hashes.example";
        confirm_push_body_compression(remote);
        // 6.7 MB of hashes, then the same ones in another order: nearly twice
        // the size at the ordinary level.
        let once = hashes(100_000);
        let mut twice = once.clone();
        twice.extend(once.iter().rev().cloned());
        let once = serde_json::to_vec(&once).unwrap();
        let twice = serde_json::to_vec(&twice).unwrap();
        let sent_once = compress_publication_body(remote, &once).expect("compressed");
        let sent_twice = compress_publication_body(remote, &twice).expect("compressed");
        assert!(
            sent_twice.len() < sent_once.len() * 3 / 2,
            "{} bytes once, {} twice",
            sent_once.len(),
            sent_twice.len()
        );
        // Decoded as the server does: streaming, with the default window limit.
        assert_eq!(zstd::decode_all(&sent_twice[..]).unwrap(), twice);
    }

    #[test]
    fn a_publication_that_does_not_shrink_or_has_no_known_reader_stays_plain() {
        let remote = "https://publication.example";
        let noise: Vec<u8> = (0..8_192u32)
            .flat_map(|n| *blake3::hash(&n.to_le_bytes()).as_bytes())
            .collect();
        let body = serde_json::to_vec(&hashes(4_096)).unwrap();
        assert!(compress_publication_body(remote, &body).is_none());
        confirm_push_body_compression(remote);
        assert!(compress_publication_body(remote, &body).is_some());
        assert!(compress_publication_body(remote, &noise).is_none());
        disable_push_body_compression(remote);
        assert!(compress_publication_body(remote, &body).is_none());
    }

    #[test]
    fn recognizes_the_json_extractor_refusal() {
        assert!(is_json_body_refusal(
            "Failed to parse the request body as JSON: expected value at line 1 column 1"
        ));
        assert!(!is_json_body_refusal("repository is archived"));
    }
}
