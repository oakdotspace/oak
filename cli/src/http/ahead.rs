//! Asking for something before it is needed.
//!
//! A command often knows its next request while it still waits for the answer
//! to this one, or while it works locally. [`start`] sends such a read right
//! away, and the code that needs it calls [`send`] as if nothing had
//! happened: it gets the answer already on its way when the request is the
//! same one, and sends the request itself otherwise. A wrong guess costs a
//! request and changes nothing else.
//!
//! An answer is handed out once, and is as old as its request. Where
//! something in between could have made it stale, call [`forget`].

use std::sync::Mutex;
use std::time::Instant;

use reqwest::{Request, RequestBuilder, Response, ResponseBuilderExt};
use tokio::task::JoinHandle;

use super::{active_view, ActiveView};

struct Ahead {
    request: Request,
    view: Option<ActiveView>,
    started: Instant,
    answer: JoinHandle<reqwest::Result<Response>>,
}

impl Ahead {
    /// Whether this is the read `request` would be, down to who asks and
    /// through which view.
    fn answers(&self, request: &Request, view: &Option<ActiveView>) -> bool {
        self.request.method() == request.method()
            && self.request.url() == request.url()
            && self.request.headers() == request.headers()
            && self.view == *view
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.answer.abort();
    }
}

static AHEAD: Mutex<Vec<Ahead>> = Mutex::new(Vec::new());

fn ahead() -> std::sync::MutexGuard<'static, Vec<Ahead>> {
    AHEAD.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Send `request`, a GET, now. Needs a runtime, which must outlive the
/// matching [`send`]; without one, nothing is sent.
pub(crate) fn start(request: RequestBuilder) {
    let (client, request) = request.build_split();
    let (Ok(runtime), Ok(request)) = (tokio::runtime::Handle::try_current(), request) else {
        return;
    };
    let Some(copy) = request
        .try_clone()
        .filter(|request| request.method() == reqwest::Method::GET)
    else {
        return;
    };
    let view = active_view();
    let mut ahead = ahead();
    if ahead.iter().any(|sent| sent.answers(&request, &view)) {
        return;
    }
    ahead.push(Ahead {
        request,
        view,
        started: Instant::now(),
        answer: runtime.spawn(async move { read(client.execute(copy).await?).await }),
    });
}

/// `response` with its whole body read, so that nothing is left to wait for
/// when it is handed out. These answers are small.
async fn read(mut response: Response) -> reqwest::Result<Response> {
    let mut whole = http::Response::builder()
        .status(response.status())
        .version(response.version())
        .url(response.url().clone());
    if let Some(headers) = whole.headers_mut() {
        *headers = std::mem::take(response.headers_mut());
    }
    let body = response.bytes().await?;
    Ok(whole
        .body(body)
        .expect("the parts of a response make a response")
        .into())
}

/// The answer to `request`: the one [`start`] asked for, or, when there is
/// none or it failed or overran the request's own timeout, a new one.
pub(crate) async fn send(request: RequestBuilder) -> reqwest::Result<Response> {
    let (client, request) = request.build_split();
    let request = request?;
    let view = active_view();
    let sent = {
        let mut ahead = ahead();
        let place = ahead.iter().position(|sent| sent.answers(&request, &view));
        place.map(|place| ahead.swap_remove(place))
    };
    if let Some(mut sent) = sent {
        let answer = &mut sent.answer;
        let answer = match request.timeout() {
            Some(timeout) => {
                let left = timeout.saturating_sub(sent.started.elapsed());
                tokio::time::timeout(left, answer).await.ok()
            }
            None => Some(answer.await),
        };
        if let Some(Ok(Ok(response))) = answer {
            return Ok(response);
        }
    }
    client.execute(request).await
}

/// Drop any answer to a GET of exactly `url` that hasn't been handed out.
pub(crate) fn forget(url: &str) {
    // Parsed, as the request's was: a host's case or a default port is no
    // difference.
    if let Ok(url) = reqwest::Url::parse(url) {
        ahead().retain(|sent| *sent.request.url() != url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn server(answer: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/head"))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    fn get(server: &MockServer, key: &str) -> RequestBuilder {
        crate::http::api_client()
            .get(format!("{}/head", server.uri()))
            .header("authorization", key)
    }

    async fn asked(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn an_answer_is_handed_out_once_and_only_to_the_same_request() {
        let server = server(ResponseTemplate::new(200).set_body_string("x")).await;
        start(get(&server, "alice"));
        start(get(&server, "alice"));
        // Someone else's request never gets this one's answer.
        send(get(&server, "bob")).await.unwrap();
        let answer = send(get(&server, "alice")).await.unwrap();
        assert_eq!(answer.text().await.unwrap(), "x");
        assert_eq!(asked(&server).await, 2);
        send(get(&server, "alice")).await.unwrap();
        assert_eq!(asked(&server).await, 3);
    }

    #[tokio::test]
    async fn a_forgotten_answer_is_asked_for_again() {
        let server = server(ResponseTemplate::new(200)).await;
        start(get(&server, "k"));
        while asked(&server).await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The same address, spelled another way.
        forget(&format!("{}/head", server.uri().replace("http:", "HTTP:")));
        send(get(&server, "k")).await.unwrap();
        assert_eq!(asked(&server).await, 2);
    }

    #[tokio::test]
    async fn an_answer_slower_than_the_timeout_is_not_waited_for() {
        let server = server(ResponseTemplate::new(200).set_delay(Duration::from_secs(60))).await;
        start(get(&server, "k"));
        let began = Instant::now();
        let limit = Duration::from_millis(200);
        let error = send(get(&server, "k").timeout(limit)).await.unwrap_err();
        assert!(error.is_timeout());
        assert!(began.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn without_a_runtime_nothing_is_sent() {
        start(crate::http::api_client().get("http://127.0.0.1:9/head"));
        assert!(!ahead()
            .iter()
            .any(|sent| sent.request.url().as_str() == "http://127.0.0.1:9/head"));
    }
}
