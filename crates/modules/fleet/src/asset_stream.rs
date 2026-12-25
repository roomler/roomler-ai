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
//! #3509 — and [`open`] is how each of them asks: once, under a query of its
//! own, because GitHub's edge had kept a 504 for one exact address and failed
//! every install for as long as it was kept, while the same address with any
//! query answered. The tries are the caller's (`fetch` in `install.sh`,
//! `Get-Remote` in `install.ps1`): only the caller can heal a body cut part-way,
//! and tries here as well would multiply with its own, at an address the whole
//! server shares.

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

/// Ask the asset host for `url`, once, and hand back its answer, a success, with
/// the body unread. `what` names the asset in the error.
pub async fn open(url: &str, what: &str) -> Result<reqwest::Response, ApiError> {
    open_with(&client()?, url, what).await
}

/// [`open`] with its client as an argument, so a test can shrink the bounds.
///
/// The query makes each request's address new, so no error kept for another one
/// answers it. GitHub ignores it, and the caller holds the bytes against the
/// release's own digest.
async fn open_with(
    client: &reqwest::Client,
    url: &str,
    what: &str,
) -> Result<reqwest::Response, ApiError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let and = if url.contains('?') { '&' } else { '?' };
    let why = match client.get(format!("{url}{and}at={now}")).send().await {
        Ok(answer) if answer.status().is_success() => return Ok(answer),
        Ok(answer) => format!("returned {}", answer.status()),
        Err(e) => format!("failed: {}", e.without_url()),
    };
    tracing::warn!(%url, %why, "release asset fetch failed");
    Err(ApiError::Internal(format!("upstream {what} fetch {why}")))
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

    /// #3509 — an error kept for the exact address is never met: the one request
    /// carries a query, and its answer is the file.
    #[tokio::test]
    async fn an_error_kept_for_one_address_is_not_met() {
        let (url, seen) = edge("504 Gateway Timeout").await;
        let answer = open(&url, "MSI").await.expect("the file");
        assert_eq!(answer.bytes().await.unwrap(), "bytes");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].starts_with("/asset?at="), "{seen:?}");
    }

    /// Whatever else the host answers, a 5xx and a 429 too, is one request: the
    /// caller asks again, and tries here would multiply with its own.
    #[tokio::test]
    async fn an_error_is_one_request() {
        for status in ["404 Not Found", "429 Too Many Requests", "502 Bad Gateway"] {
            let (url, seen) = edge_with(status, status).await;
            let e = open(&format!("{url}?v=1"), "wizard")
                .await
                .expect_err("never a success")
                .to_string();
            let words = format!("upstream wizard fetch returned {status}");
            assert!(e.contains(&words), "{e}");
            let seen = seen.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert!(seen[0].starts_with("/asset?v=1&at="), "{seen:?}");
        }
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
        let asked = open_with(&fixed, &url, "archive");
        let e = tokio::time::timeout(Duration::from_secs(10), asked)
            .await
            .expect("the bound ends it")
            .expect_err("no answer")
            .to_string();
        assert!(e.contains("upstream archive fetch failed: "), "{e}");
    }

    /// A client built right proves nothing about a proxy that builds its own.
    /// Each of the three streams through this one, and has no other client with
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
            "open_with(&client()?, url, what)",
        ] {
            assert_eq!(own.matches(once).count(), 1, "{once}");
        }
        assert!(!own.contains("Client::new("));
    }
}
