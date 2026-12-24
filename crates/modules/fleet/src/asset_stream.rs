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
//! #3509 — and [`open`] is how each of them asks: a server's error (5xx) that
//! GitHub's edge had kept for one exact address failed every install for as long
//! as it was kept, so it asks again, a few times, under another query. Once the
//! body has started nothing here can start it over: a body cut part-way reaches
//! the caller cut, with the whole length announced, and the caller's retry is
//! what heals it (`fetch` in `install.sh`, `Get-Remote` in `install.ps1`).

use std::time::Duration;

use roomler_core::ApiError;

/// How long the TCP + TLS connect to the asset host may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long one read may wait for the next bytes from the asset host.
pub const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// The client every asset proxy streams through.
pub fn client() -> Result<reqwest::Client, ApiError> {
    client_with(CONNECT_TIMEOUT, READ_IDLE_TIMEOUT)
}

/// The waits before the second and the third try of one asset.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// No try starts later than this after the first: somebody waits for the bytes.
const RETRY_WITHIN: Duration = Duration::from_secs(30);

/// Ask the asset host for `url` and hand back its answer, a success, with the
/// body unread. `what` names the asset in the error, which says how often it was
/// asked and what the last answer was.
pub async fn open(url: &str, what: &str) -> Result<reqwest::Response, ApiError> {
    open_with(&client()?, url, what, &RETRY_WAITS).await
}

/// [`open`] with its client and waits as arguments, so a test can shrink them.
///
/// Asked again: a 5xx, a 408, a 429, and a request that got no answer. Any other
/// answer is final at once, a 404 above all. A later try of an address with no
/// query of its own gets one, because the error was the exact address's. GitHub
/// ignores it, and the caller holds the bytes against the release's own digest.
async fn open_with(
    client: &reqwest::Client,
    url: &str,
    what: &str,
    waits: &[Duration],
) -> Result<reqwest::Response, ApiError> {
    let started = std::time::Instant::now();
    let mut from = url.to_string();
    let mut tries = 1;
    loop {
        let (why, again) = match client.get(&from).send().await {
            Ok(answer) if answer.status().is_success() => return Ok(answer),
            Ok(answer) => {
                let status = answer.status();
                let again = status.is_server_error() || matches!(status.as_u16(), 408 | 429);
                (format!("the last answer was {status}"), again)
            }
            Err(e) => {
                let again = !e.is_builder() && !e.is_redirect();
                (e.without_url().to_string(), again)
            }
        };
        let wait = waits.get(tries - 1).copied();
        let Some(wait) = wait.filter(|w| again && started.elapsed() + *w < RETRY_WITHIN) else {
            return Err(ApiError::Internal(format!(
                "upstream {what} fetch failed (tries: {tries}): {why}"
            )));
        };
        tracing::warn!(%url, tries, %why, "release asset fetch failed; asking again");
        tokio::time::sleep(wait).await;
        tries += 1;
        if !url.contains('?') {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            from = format!("{url}?retry={now}-{tries}");
        }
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

    /// Read the whole body the way a proxy does (`bytes_stream`), stopping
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
                let status = if path.contains('?') { "200 OK" } else { kept };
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

    const NO_WAIT: [Duration; 2] = [Duration::ZERO; 2];

    /// #3509 — an error kept for the exact address costs one more try, not the
    /// download: the second carries a query, and its answer is the file.
    #[tokio::test]
    async fn an_error_kept_for_one_address_is_asked_past() {
        let (url, seen) = edge("504 Gateway Timeout").await;
        let answer = open_with(&client().unwrap(), &url, "MSI", &NO_WAIT)
            .await
            .expect("the second try is the file");
        assert_eq!(answer.bytes().await.unwrap(), "bytes");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], "/asset");
        assert!(seen[1].starts_with("/asset?retry="), "{seen:?}");
    }

    /// Bounded: three tries, and the error says so and what came last. An
    /// address with a query of its own is asked again as it is.
    #[tokio::test]
    async fn an_error_every_time_ends_after_three_tries() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/asset?v=1", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let mut asked = Vec::new();
            while asked.len() < 3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 2048];
                let n = sock.read(&mut req).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&req[..n]).to_string();
                asked.push(head.split(' ').nth(1).unwrap_or_default().to_string());
                let _ = sock
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
            asked
        });
        let e = open_with(&client().unwrap(), &url, "wizard", &NO_WAIT)
            .await
            .expect_err("never a success")
            .to_string();
        assert!(
            e.contains("upstream wizard fetch failed (tries: 3): the last answer was 502"),
            "{e}"
        );
        assert_eq!(asked.await.unwrap(), ["/asset?v=1"; 3]);
    }

    /// A 404 is the answer, not a moment's error: one request.
    #[tokio::test]
    async fn a_404_is_final_at_once() {
        let (url, seen) = edge("404 Not Found").await;
        let e = open_with(&client().unwrap(), &url, "archive", &NO_WAIT)
            .await
            .expect_err("a 404")
            .to_string();
        assert!(e.contains("(tries: 1): the last answer was 404"), "{e}");
        assert_eq!(*seen.lock().unwrap(), ["/asset"]);
    }

    /// The waits a person sits through, before any answer: 4 s in all.
    #[test]
    fn the_production_waits() {
        assert_eq!(RETRY_WAITS.iter().sum::<Duration>(), Duration::from_secs(4));
        assert!(RETRY_WITHIN <= Duration::from_secs(30));
    }

    /// A client built right proves nothing about a proxy that builds its own.
    /// Each of the three streams through this one, and has no other client with
    /// a total deadline to cut a download with (the release-list fetch has its
    /// own, in `releases.rs`, and reads a small JSON body at once).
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
            for other in ["Client::new(", "Client::builder(", ".timeout("] {
                assert!(!body.contains(other), "{file} has its own {other}");
            }
        }
    }
}
