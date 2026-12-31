// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-129 C2b — the client a release-asset proxy streams through.
//!
//! Three routes hand a person a GitHub release asset as the bytes arrive
//! (`Body::from_stream`), so the upstream body is read at the person's own pace:
//! `/api/setup/{platform}` (the wizard; since FR-129 C2 the ~16 MB EXE),
//! `/api/agent/installer/{flavour}` (a ~22.5 MB MSI) and
//! `/api/tunnel/installer/{platform}`. Each built its client with reqwest's
//! `timeout(60 s)`, which is a TOTAL deadline — "from when the request starts
//! connecting until the response body has finished" — so every download that
//! took longer than a minute was cut mid-body: the MSI below about 375 KB/s,
//! the EXE below about 270 KB/s. That is a hotel, a phone or a throttled
//! corporate link, exactly where an install has to work.
//!
//! So the bounds are a connect deadline and an idle bound on each read
//! (reqwest's `read_timeout`, which runs only while the body is being read and
//! resets with every chunk), and no total: a slow reader is never cut, an
//! upstream that stops sending is, after a minute of silence. The release-list
//! fetch (`releases.rs`, `FETCH_TIMEOUT`) reads a small JSON body at once and
//! keeps its total deadline.
//!
//! #3509 — and [`open`] is how each of them asks: under a query of its own,
//! because GitHub's edge had kept a 504 for one exact address and failed every
//! install for as long as it was kept, while the same address with any query
//! answered.
//!
//! How often it asks depends on who asks the route ([`Asker`]). The scripts and the
//! wizard ask again themselves, and tries here as well would multiply with theirs,
//! at an address the whole server shares: one. A browser on the download page asks
//! once, so there the tries are the server's: three.
//!
//! And what the caller is answered says whether to ask again ([`NotFetched::answer`]):
//! the host's own 4xx, which every caller takes for final, and a 503 for all else.
//!
//! A body that breaks off part-way is taken up again where it stopped, whoever
//! asked ([`Asset::into_body`]): that asks for the rest, not for the file again.

use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_RANGE, ETAG, HeaderValue, RANGE, RETRY_AFTER};
use axum::response::{IntoResponse, Response};
use roomler_core::ApiError;
use roomler_fetch::{Answered, Tries, WAITS, is_passing, status_of};

/// How long the TCP + TLS connect to the asset host may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long one read may wait for the next bytes from the asset host.
pub const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long after its first request [`open`] may still begin another. A person looks at
/// an empty page meanwhile, and the edge in front of the server waits only so long: a host
/// that says nothing for [`READ_IDLE_TIMEOUT`] is not asked again.
const BEGIN_WITHIN: Duration = Duration::from_secs(30);

/// How often the rest of one body that broke off is asked for.
const RESTS: u32 = 2;

/// How long to wait before that.
const REST_AFTER: Duration = Duration::from_secs(2);

/// The client every asset proxy streams through.
pub fn client() -> Result<reqwest::Client, ApiError> {
    client_with(CONNECT_TIMEOUT, READ_IDLE_TIMEOUT)
}

/// Who asks a route for its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    /// A program that asks again itself, as `install.sh`, `install.ps1` and the wizard do.
    AsksAgain,
    /// A browser, or a command typed by hand.
    AsksOnce,
}

/// A release asset the asset host did not give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFetched {
    /// The file, as a person knows it: "the installer".
    what: &'static str,
    /// What the host answered; `None` where it did not answer.
    status: Option<StatusCode>,
    /// The `Retry-After` of a host that had too many requests, where it named one.
    after: Option<HeaderValue>,
}

impl NotFetched {
    /// What the caller is answered. A 4xx of the host is final, and a caller knows that
    /// only from a 4xx: a 5xx is asked for again (`roomler_fetch::passes`), and a spent
    /// quota would be asked for three times as often. All else is a 503: the host did not
    /// deliver, and nothing here is broken.
    ///
    /// A 401 and a 407 are between the host and this server. Handed on, they would ask the
    /// caller for a password of its own.
    pub fn answer(&self) -> StatusCode {
        match self.status {
            Some(StatusCode::UNAUTHORIZED | StatusCode::PROXY_AUTHENTICATION_REQUIRED) => {
                StatusCode::FORBIDDEN
            }
            Some(status) if status.is_client_error() => status,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// `body` as that answer. Nothing on the way may keep it: a cache can keep a 404 that
    /// says nothing of how long, and an error that was kept is what #3509 began with.
    pub fn with(&self, body: impl IntoResponse) -> Response {
        let mut answer = body.into_response();
        *answer.status_mut() = self.answer();
        let headers = answer.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(after) = &self.after {
            headers.insert(RETRY_AFTER, after.clone());
        }
        answer
    }
}

/// For a program: the words in the shape of every error of this server ([`ApiError`]).
impl IntoResponse for NotFetched {
    fn into_response(self) -> Response {
        let error = match self.answer() {
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
            _ => "not_fetched",
        };
        self.with(Json(
            serde_json::json!({ "error": error, "message": self.to_string() }),
        ))
    }
}

impl std::fmt::Display for NotFetched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Could not fetch {} from GitHub, which ", self.what)?;
        match self.status {
            Some(status) => write!(f, "answered {}.", status.as_u16())?,
            None => f.write_str("did not answer.")?,
        }
        match self.answer() {
            StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS => f.write_str(" Try again in a few minutes."),
            _ => Ok(()),
        }
    }
}

/// On the error of a 429: the host's `Retry-After`.
#[derive(Debug)]
struct RetryAfter(HeaderValue);

impl std::fmt::Display for RetryAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Retry-After {:?}", self.0)
    }
}

/// Ask the asset host for `url` and hand back its answer, a success, with the body
/// unread. `what` names the asset in the error.
pub async fn open(url: &str, what: &'static str, asker: Asker) -> Result<Asset, NotFetched> {
    match client() {
        Ok(client) => open_with(&client, url, what, asker, &WAITS).await,
        Err(e) => {
            tracing::error!(error = %e, "no client for the release assets");
            Err(NotFetched {
                what,
                status: None,
                after: None,
            })
        }
    }
}

/// [`open`] with its client and its waits as arguments, so a test can shrink them.
async fn open_with(
    client: &reqwest::Client,
    url: &str,
    what: &'static str,
    asker: Asker,
    waits: &'static [Duration],
) -> Result<Asset, NotFetched> {
    let waits: &'static [Duration] = match asker {
        Asker::AsksAgain => &[],
        Asker::AsksOnce => waits,
    };
    let mut tries = Tries::new(waits, BEGIN_WITHIN);
    loop {
        let e = match ask(client, url, None).await {
            Ok(answer) => return Ok(Asset::new(client.clone(), url, answer)),
            Err(e) => e,
        };
        let passing = is_passing(&e);
        match tries.again(e, passing) {
            Ok(again) => {
                tracing::warn!(%url, "release asset fetch failed: {again}");
                tokio::time::sleep(again.wait).await;
            }
            Err(e) => {
                tracing::warn!(%url, why = %format!("{e:#}"), "release asset fetch failed");
                let status = status_of(&e);
                let after = e.downcast_ref::<RetryAfter>().map(|after| after.0.clone());
                return Err(NotFetched {
                    what,
                    status,
                    after,
                });
            }
        }
    }
}

/// One request for `url`, the whole of it or from the byte `from` on.
///
/// The query makes each request's address new, so no error kept for another one
/// answers it. GitHub ignores it, and the caller holds the bytes against the
/// release's own digest.
async fn ask(
    client: &reqwest::Client,
    url: &str,
    from: Option<u64>,
) -> anyhow::Result<reqwest::Response> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let and = if url.contains('?') { '&' } else { '?' };
    let mut request = client.get(format!("{url}{and}at={now}"));
    if let Some(from) = from {
        request = request.header(RANGE, format!("bytes={from}-"));
    }
    match request.send().await {
        Ok(answer) if answer.status().is_success() => Ok(answer),
        Ok(answer) => {
            let e = anyhow::Error::from(Answered::new("the asset host returned", answer.status()));
            let after = answer.headers().get(RETRY_AFTER).cloned();
            Err(match after {
                Some(after) if answer.status() == StatusCode::TOO_MANY_REQUESTS => {
                    e.context(RetryAfter(after))
                }
                _ => e,
            })
        }
        Err(e) => Err(e.without_url().into()),
    }
}

/// A release asset whose bytes are still to come.
pub struct Asset {
    client: reqwest::Client,
    url: String,
    answer: reqwest::Response,
    /// The length the host announced, and its mark for these very bytes: what the rest
    /// of a body that broke off has to match.
    whole: Option<u64>,
    mark: Option<HeaderValue>,
    /// How many bytes were handed on.
    given: u64,
    rests: u32,
    rest_after: Duration,
}

impl Asset {
    fn new(client: reqwest::Client, url: &str, answer: reqwest::Response) -> Self {
        Self {
            client,
            url: url.to_string(),
            whole: answer.content_length(),
            mark: answer.headers().get(ETAG).cloned(),
            answer,
            given: 0,
            rests: RESTS,
            rest_after: REST_AFTER,
        }
    }

    /// The length the host announced.
    pub fn length(&self) -> Option<u64> {
        self.whole
    }

    /// The bytes as they come, at the pace they are read.
    pub fn into_body(self) -> Body {
        Body::from_stream(futures::stream::try_unfold(self, |mut asset| async move {
            let next = asset.next().await?;
            Ok::<_, anyhow::Error>(next.map(|bytes| (bytes, asset)))
        }))
    }

    /// The next bytes, or `None` at the end. Where the body breaks off, the rest of it is
    /// asked for; where that is not to be had, the caller gets the error, and so a short
    /// body, as before.
    async fn next(&mut self) -> anyhow::Result<Option<Bytes>> {
        loop {
            let e = match self.answer.chunk().await {
                Ok(Some(bytes)) => {
                    self.given += bytes.len() as u64;
                    return Ok(Some(bytes));
                }
                Ok(None) => return Ok(None),
                Err(e) => anyhow::Error::new(e.without_url()),
            };
            let rest = self.rest().await;
            tracing::warn!(
                url = %self.url,
                given = self.given,
                whole = self.whole,
                error = %format!("{e:#}"),
                goes_on = rest.is_some(),
                "a release asset's body broke off"
            );
            match rest {
                Some(rest) => self.answer = rest,
                None => return Err(e),
            }
        }
    }

    /// An answer that goes on where this one broke off. Only one that says so counts: a
    /// 206 from exactly that byte, of a file as long as this one, under the same mark. (The
    /// host's edge ignores `If-Range`, read on 2026-12-30, so the mark is compared here.)
    async fn rest(&mut self) -> Option<reqwest::Response> {
        let whole = self.whole.filter(|whole| self.given < *whole)?;
        let mark = self.mark.clone()?;
        let place = format!("bytes {}-{}/{whole}", self.given, whole - 1);
        while self.rests > 0 {
            self.rests -= 1;
            tokio::time::sleep(self.rest_after).await;
            match ask(&self.client, &self.url, Some(self.given)).await {
                Ok(answer) => {
                    let headers = answer.headers();
                    let goes_on = answer.status() == StatusCode::PARTIAL_CONTENT
                        && headers.get(ETAG) == Some(&mark)
                        && headers.get(CONTENT_RANGE).is_some_and(|at| *at == *place);
                    return goes_on.then_some(answer);
                }
                Err(e) if is_passing(&e) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

/// [`client`] with its two bounds as arguments, so a test can shrink them.
/// Deliberately no `.timeout(…)`: a total deadline cuts a slow reader.
fn client_with(connect: Duration, read_idle: Duration) -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .user_agent(concat!("roomler-ai-api/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect)
        .read_timeout(read_idle)
        .build()
        .map_err(|e| ApiError::Internal(format!("reqwest client build: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BODY: usize = 256 * 1024;

    /// A local stand-in for the asset host: one HTTP/1.1 response of `BODY`
    /// bytes with a Content-Length, the first half at once, then `pause`, then
    /// the rest. Returns the URL.
    async fn upstream(pause: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {BODY}\r\nConnection: close\r\n\r\n"
            );
            let body = vec![7u8; BODY];
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body[..BODY / 2]).await;
            tokio::time::sleep(pause).await;
            let _ = sock.write_all(&body[BODY / 2..]).await;
            let _ = sock.shutdown().await;
        });
        format!("http://{addr}/asset")
    }

    /// Read the whole body as it comes, the way a proxy does, stopping
    /// for `reader_pause` after the first chunk — a person on a slow link, whom
    /// the proxy's response makes the upstream wait for. Ok(bytes) or the
    /// error the stream ended with.
    async fn read_slowly(
        client: &reqwest::Client,
        url: &str,
        reader_pause: Duration,
    ) -> Result<usize, reqwest::Error> {
        let mut stream = client.get(url).send().await?.bytes_stream();
        let mut got = 0;
        let mut first = true;
        while let Some(chunk) = stream.next().await {
            got += chunk?.len();
            if first {
                first = false;
                tokio::time::sleep(reader_pause).await;
            }
        }
        Ok(got)
    }

    /// The defect and the fix side by side, with the bounds shrunk to 400 ms:
    /// a reader that stops for 1.2 s mid-body is cut by a total deadline
    /// (what every proxy had: `.timeout(60 s)`), and reads the whole body
    /// through `client_with`, whose bounds only run while a read waits.
    #[tokio::test]
    async fn a_slow_reader_is_not_cut() {
        let bound = Duration::from_millis(400);
        let pause = Duration::from_millis(1200);

        let total_deadline = reqwest::Client::builder().timeout(bound).build().unwrap();
        let url = upstream(Duration::ZERO).await;
        let cut = read_slowly(&total_deadline, &url, pause).await;
        assert!(
            cut.as_ref().is_err_and(|e| e.is_timeout()),
            "a total deadline must cut the body (it is the defect): {cut:?}"
        );

        let fixed = client_with(bound, bound).unwrap();
        let url = upstream(Duration::ZERO).await;
        assert_eq!(read_slowly(&fixed, &url, pause).await.unwrap(), BODY);
    }

    /// The idle bound still holds: an upstream that goes silent mid-body for
    /// longer than it ends the download with a timeout, rather than holding
    /// the request open for good.
    #[tokio::test]
    async fn a_silent_upstream_is_cut_by_the_idle_bound() {
        let bound = Duration::from_millis(400);
        let fixed = client_with(bound, bound).unwrap();
        let url = upstream(Duration::from_secs(3)).await;
        let started = std::time::Instant::now();
        let cut = read_slowly(&fixed, &url, Duration::ZERO).await;
        assert!(cut.as_ref().is_err_and(|e| e.is_timeout()), "{cut:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cut by the idle bound, not by the upstream's own end: {:?}",
            started.elapsed()
        );
    }

    /// The production client is the tested shape with the production bounds.
    #[test]
    fn the_production_bounds() {
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(15));
        assert_eq!(READ_IDLE_TIMEOUT, Duration::from_secs(60));
        assert!(client().is_ok());
    }

    /// The asset host on 2026-11-05: `kept` is what the exact address answers,
    /// as its edge had kept it, and any query on it reaches the file. Returns the
    /// address and the request lines seen.
    async fn edge(kept: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        edge_with(kept, "200 OK").await
    }

    /// [`edge`] with what an address with a query is answered.
    async fn edge_with(
        kept: &'static str,
        asked: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 2048];
                let n = sock.read(&mut req).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&req[..n]).to_string();
                let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                let status = if path.contains('?') { asked } else { kept };
                log.lock().unwrap().push(path);
                let answer = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 5\r\nConnection: close\r\n\r\nbytes"
                );
                let _ = sock.write_all(answer.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/asset"), seen)
    }

    async fn whole_of(asset: Asset) -> Result<Bytes, axum::Error> {
        axum::body::to_bytes(asset.into_body(), usize::MAX).await
    }

    /// #3509 — an error kept for the exact address is never met: the one request
    /// carries a query, and its answer is the file.
    #[tokio::test]
    async fn an_error_kept_for_one_address_is_not_met() {
        let (url, seen) = edge("504 Gateway Timeout").await;
        let asset = open(&url, "the installer", Asker::AsksAgain)
            .await
            .expect("the file");
        assert_eq!(asset.length(), Some(5));
        assert_eq!(whole_of(asset).await.unwrap(), "bytes");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].starts_with("/asset?at="), "{seen:?}");
    }

    const QUICK: [Duration; 2] = [Duration::from_millis(5), Duration::from_millis(5)];

    /// How often each caller's request is asked of the host. A caller that asks again
    /// itself gets one try, whatever the answer: tries here would multiply with its own. A
    /// browser gets three, after a 5xx only.
    #[tokio::test]
    async fn how_often_the_host_is_asked() {
        for (status, for_a_browser) in [
            ("404 Not Found", 1),
            ("429 Too Many Requests", 1),
            ("502 Bad Gateway", 3),
        ] {
            for (asker, times) in [(Asker::AsksAgain, 1), (Asker::AsksOnce, for_a_browser)] {
                let (url, seen) = edge_with(status, status).await;
                let url = format!("{url}?v=1");
                let failed = open_with(&client().unwrap(), &url, "Roomler Setup", asker, &QUICK)
                    .await
                    .err()
                    .expect("never a success");
                assert!(
                    failed.to_string().starts_with(&format!(
                        "Could not fetch Roomler Setup from GitHub, which answered {}.",
                        &status[..3]
                    )),
                    "{failed}"
                );
                let seen = seen.lock().unwrap().clone();
                assert_eq!(seen.len(), times, "{status} {asker:?}: {seen:?}");
                let asked: std::collections::HashSet<_> = seen.iter().collect();
                assert_eq!(asked.len(), times, "never one address twice: {seen:?}");
                assert!(
                    seen.iter().all(|p| p.starts_with("/asset?v=1&at=")),
                    "{seen:?}"
                );
            }
        }
    }

    /// What the caller is answered, by what the host answered, as a program reads it. A 4xx
    /// stays one, so that a caller which asks again after a 5xx does not ask for what is
    /// final; all else is a 503. No cache keeps any of them, and only a 429 hands on when to
    /// come back.
    #[tokio::test]
    async fn the_caller_is_answered_a_4xx_where_the_host_answered_one() {
        const LATER: &str = " Try again in a few minutes.";
        for (host, status, error, advice, after) in [
            ("404 Not Found", 404, "not_found", "", None),
            ("410 Gone", 410, "not_fetched", "", None),
            ("403 Forbidden", 403, "not_fetched", "", None),
            // Never a question for a password of the caller's.
            ("401 Unauthorized", 403, "not_fetched", "", None),
            (
                "407 Proxy Authentication Required",
                403,
                "not_fetched",
                "",
                None,
            ),
            ("408 Request Timeout", 408, "not_fetched", LATER, None),
            ("429 Too Many Requests", 429, "not_fetched", LATER, None),
            (
                "429 Too Many Requests\r\nRetry-After: 120",
                429,
                "not_fetched",
                LATER,
                Some("120"),
            ),
            (
                "503 Service Unavailable\r\nRetry-After: 120",
                503,
                "service_unavailable",
                LATER,
                None,
            ),
            (
                "500 Internal Server Error",
                503,
                "service_unavailable",
                LATER,
                None,
            ),
            (
                "504 Gateway Timeout",
                503,
                "service_unavailable",
                LATER,
                None,
            ),
            // With no place to go to, an answer like any other, and none of a file's.
            ("302 Found", 503, "service_unavailable", LATER, None),
        ] {
            let (url, _) = edge_with(host, host).await;
            let failed = open(&url, "the installer", Asker::AsksAgain)
                .await
                .err()
                .expect("never a success");
            let answer = failed.into_response();
            assert_eq!(answer.status().as_u16(), status, "{host}");
            let header = |name| answer.headers().get(name).map(|v| v.to_str().unwrap());
            assert_eq!(header("cache-control"), Some("no-store"), "{host}");
            assert_eq!(header("content-type"), Some("application/json"), "{host}");
            assert_eq!(header("retry-after"), after, "{host}");
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX);
            let body: serde_json::Value = serde_json::from_slice(&body.await.unwrap()).unwrap();
            let message = format!(
                "Could not fetch the installer from GitHub, which answered {}.{advice}",
                &host[..3]
            );
            assert_eq!(
                body,
                serde_json::json!({ "error": error, "message": message }),
                "{host}"
            );
        }
    }

    /// What an asset host answers a request for the rest of a file whose body it broke off.
    #[derive(Clone, Copy)]
    enum Rest {
        /// The rest, under the same mark.
        Goes,
        /// A 503 first, then the rest.
        GoesLater,
        /// The rest of another file.
        OtherMark,
        /// Under the same mark, but from one byte later.
        OtherPlace,
        /// Under the same mark, but of a file one byte longer.
        OtherLength,
        /// The file from its start, a 200.
        FromTheStart,
        /// It breaks off again each time, after a tenth of the file.
        BreaksOff,
        /// A 404.
        Gone,
    }

    fn the_file() -> Vec<u8> {
        (0..100_000u32).map(|n| (n % 251) as u8).collect()
    }

    /// An asset host that breaks a file off after 40 000 bytes, and what it was asked for.
    async fn breaking(how: Rest) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let file = the_file();
            let mut asked = 0;
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 2048];
                let n = sock.read(&mut req).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&req[..n]).to_ascii_lowercase();
                let from = head
                    .split("range: bytes=")
                    .nth(1)
                    .and_then(|r| r.split('-').next()?.parse::<usize>().ok());
                log.lock()
                    .unwrap()
                    .push(from.map_or("whole".to_string(), |from| format!("from {from}")));
                asked += 1;
                let at = from.unwrap_or(0);
                let place = format!(
                    "Content-Range: bytes {at}-{}/{}\r\n",
                    file.len() - 1,
                    file.len()
                );
                let (status, mark, place, bytes) = match (from, how) {
                    (None, _) => ("200 OK", "a", String::new(), &file[..40_000]),
                    (_, Rest::GoesLater) if asked == 2 => {
                        ("503 Service Unavailable", "a", String::new(), &file[..0])
                    }
                    (_, Rest::Goes | Rest::GoesLater) => {
                        ("206 Partial Content", "a", place, &file[at..])
                    }
                    (_, Rest::OtherMark) => ("206 Partial Content", "b", place, &file[at..]),
                    (_, Rest::OtherPlace) => (
                        "206 Partial Content",
                        "a",
                        place.replace(&format!(" {at}-"), &format!(" {}-", at + 1)),
                        &file[at..],
                    ),
                    (_, Rest::OtherLength) => (
                        "206 Partial Content",
                        "a",
                        place.replace("/100000", "/100001"),
                        &file[at..],
                    ),
                    (_, Rest::FromTheStart) => ("200 OK", "a", String::new(), &file[..]),
                    (_, Rest::BreaksOff) => {
                        ("206 Partial Content", "a", place, &file[at..at + 10_000])
                    }
                    (_, Rest::Gone) => ("404 Not Found", "a", String::new(), &file[..0]),
                };
                let announced = if status.starts_with('2') {
                    file.len() - at
                } else {
                    0
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nETag: \"{mark}\"\r\n{place}Content-Length: {announced}\r\n\
                     Connection: close\r\n\r\n"
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(bytes).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/asset"), seen)
    }

    /// #3509 — a body that breaks off is taken up again where it stopped, and only by an
    /// answer that is the rest of the same file. In every other case the caller sees a short
    /// body, as before, and never the bytes of two files.
    #[tokio::test]
    async fn a_body_that_breaks_off_goes_on_where_it_stopped() {
        for (how, whole, asked) in [
            (Rest::Goes, true, vec!["whole", "from 40000"]),
            (
                Rest::GoesLater,
                true,
                vec!["whole", "from 40000", "from 40000"],
            ),
            (Rest::OtherMark, false, vec!["whole", "from 40000"]),
            (Rest::OtherPlace, false, vec!["whole", "from 40000"]),
            (Rest::OtherLength, false, vec!["whole", "from 40000"]),
            (Rest::FromTheStart, false, vec!["whole", "from 40000"]),
            (
                Rest::BreaksOff,
                false,
                vec!["whole", "from 40000", "from 50000"],
            ),
            (Rest::Gone, false, vec!["whole", "from 40000"]),
        ] {
            let (url, seen) = breaking(how).await;
            let mut asset = open(&url, "the installer", Asker::AsksAgain).await.unwrap();
            asset.rest_after = Duration::from_millis(5);
            assert_eq!(asset.length(), Some(100_000));
            let got = whole_of(asset).await;
            assert_eq!(got.is_ok(), whole, "{asked:?}");
            if let Ok(got) = got {
                assert!(got == the_file(), "the file's own bytes, each once");
            }
            assert_eq!(*seen.lock().unwrap(), asked);
        }
    }

    /// The three tries fit in the time they have, and a host that is silent for the whole
    /// idle bound is not asked again.
    #[test]
    fn the_bounds_of_the_tries() {
        let waits: Duration = WAITS.iter().sum();
        assert!(waits < BEGIN_WITHIN && BEGIN_WITHIN < READ_IDLE_TIMEOUT);
        assert_eq!((RESTS, REST_AFTER), (2, Duration::from_secs(2)));
    }

    /// A host that takes the request and says nothing ends it by the idle bound,
    /// before any answer too.
    #[tokio::test]
    async fn a_host_that_never_answers_is_cut_by_the_idle_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/asset", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let held = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(held);
        });
        let bound = Duration::from_millis(400);
        let fixed = client_with(bound, bound).unwrap();
        let asked = open_with(&fixed, &url, "the installer", Asker::AsksAgain, &QUICK);
        let failed = tokio::time::timeout(Duration::from_secs(10), asked)
            .await
            .expect("the bound ends it")
            .err()
            .expect("no answer");
        assert_eq!(failed.status, None);
        assert!(
            failed.to_string().contains("which did not answer."),
            "{failed}"
        );
    }

    /// A client built right proves nothing about a proxy that builds its own.
    /// Each of the three streams through this one, answers what it could not fetch as
    /// [`NotFetched`] says, and has no other client with
    /// a total deadline to cut a download with (the release-list fetch has its
    /// own, in `releases.rs`, and reads a small JSON body at once). And this one
    /// is the bounded one: `open` takes it, and nothing else here builds another.
    #[test]
    fn the_three_proxies_stream_through_this_client() {
        for (file, source) in [
            ("agent_release.rs", include_str!("agent_release.rs")),
            ("setup_release.rs", include_str!("setup_release.rs")),
            ("tunnel_release.rs", include_str!("tunnel_release.rs")),
        ] {
            let body = source.split("#[cfg(test)]").next().unwrap();
            assert_eq!(
                body.matches("crate::asset_stream::open(").count(),
                1,
                "{file}"
            );
            assert_eq!(body.matches("failed.into_response()").count(), 1, "{file}");
            for other in ["Client::new(", "Client::builder(", ".timeout("] {
                assert!(!body.contains(other), "{file} has its own {other}");
            }
        }
        let own = include_str!("asset_stream.rs");
        let own = own.split("#[cfg(test)]").next().unwrap();
        for once in [
            "Client::builder()",
            ".connect_timeout(connect)",
            ".read_timeout(read_idle)",
            "client_with(CONNECT_TIMEOUT, READ_IDLE_TIMEOUT)",
            "open_with(&client, url, what, asker, &WAITS)",
        ] {
            assert_eq!(own.matches(once).count(), 1, "{once}");
        }
        assert!(!own.contains("Client::new("));
    }
}
