// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3509 — whether a download that failed is worth asking for again, and at which
//! address. The one rule of the server's installer routes, the setup wizard, the
//! CLI and the daemon's updater.
//!
//! Right after a release GitHub's edge kept a 504 for minutes under one asset's
//! exact address, while the same address with any query answered. And a body can
//! end part-way.
//!
//! - **Passing** is a failure that the same request can get past a moment later: a
//!   server's 5xx ([`passes`]), or no whole answer at all ([`is_passing`]).
//! - **Everything else is final.** A 4xx is, a 408 and a 429 with it: a spent quota
//!   is not asked again soon (#1755). So is whatever a caller finds wrong with the
//!   bytes it was given (their digest, signature, publisher, version or size): those
//!   errors are not of a type this crate knows.
//!
//! ⚠️ A failure is judged by its TYPE, never by its text. An address, a server's
//! words or a file's name can hold "504" or "timeout", and an update that is
//! refused for its signature must not be asked for again because its error reads
//! like one that passes.

use std::borrow::Cow;
use std::fmt;
use std::time::{Duration, Instant};

use reqwest::StatusCode;

/// Whether an answer with `status` is one that passes: a 5xx.
pub fn passes(status: StatusCode) -> bool {
    status.is_server_error()
}

/// A server's answer that is not a success, as an error in a chain. Whoever reads
/// the status itself raises it, so [`is_passing`] finds the status by its type.
/// (`Response::error_for_status` carries one too.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    /// The words in front of the status, such as "asset download returned".
    what: Cow<'static, str>,
    status: StatusCode,
}

impl Answered {
    pub fn new(what: impl Into<Cow<'static, str>>, status: StatusCode) -> Self {
        Self {
            what: what.into(),
            status,
        }
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }
}

impl fmt::Display for Answered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.what, self.status)
    }
}

impl std::error::Error for Answered {}

/// The status a server answered with, where that is what failed.
pub fn status_of(e: &anyhow::Error) -> Option<StatusCode> {
    e.chain().find_map(|cause| {
        cause
            .downcast_ref::<Answered>()
            .map(Answered::status)
            .or_else(|| cause.downcast_ref::<reqwest::Error>()?.status())
    })
}

/// Whether what failed can pass: a 5xx, or a request with no whole answer (the name
/// did not resolve, no connection, a time limit, a body that broke off part-way).
pub fn is_passing(e: &anyhow::Error) -> bool {
    if let Some(status) = status_of(e) {
        return passes(status);
    }
    e.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|r| r.is_connect() || r.is_timeout() || r.is_request() || r.is_body())
    })
}

/// `url` under a query that no request had before, so no error that a cache keeps
/// for another address answers it.
///
/// The value is drawn new for each request, and says nothing of who asks. One that
/// every device used, such as the number of the try, would be one more address that
/// the whole fleet asks, and an error is kept for that one as for the first.
///
/// An address that has a query already stays as it is: it can be a signed one, which
/// one more parameter would break.
pub fn another_address(url: &str) -> String {
    if url.contains('?') {
        return url.to_string();
    }
    format!("{url}?retry={:016x}", rand::random::<u64>())
}

/// How long to wait before the second try and before the third, where a person waits
/// for the answer: as `install.sh` and `install.ps1` do.
pub const WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// The tries of one request, for a caller that a person waits for.
///
/// ```ignore
/// let mut tries = Tries::new(&WAITS, bound.total());
/// loop {
///     let e = match ask(&tries.address(url)).await {
///         Ok(answer) => return Ok(answer),
///         Err(e) => e,
///     };
///     let passing = is_passing(&e);
///     let again = tries.again(e, passing)?;
///     tracing::warn!("{again}");
///     tokio::time::sleep(again.wait).await;
/// }
/// ```
#[derive(Debug)]
pub struct Tries {
    waits: &'static [Duration],
    begin_within: Duration,
    began: Instant,
    /// How many failed.
    failed: u32,
}

impl Tries {
    /// One try, and one more after each of `waits`. None begins later than
    /// `begin_within` after the first: a request that used up its whole time limit is
    /// not asked again, or three of them would keep the person three times as long.
    pub fn new(waits: &'static [Duration], begin_within: Duration) -> Self {
        Self {
            waits,
            begin_within,
            began: Instant::now(),
            failed: 0,
        }
    }

    /// The address the next try asks: `url` itself the first time, and one that no
    /// request had before after that ([`another_address`]).
    pub fn address(&self, url: &str) -> String {
        if self.failed == 0 {
            url.to_string()
        } else {
            another_address(url)
        }
    }

    /// A try failed with `e`: how long to wait before the next one, or `e` where there
    /// is none, with how often was asked ([`Tried`]) where that was more than once.
    pub fn again(&mut self, e: anyhow::Error, passing: bool) -> anyhow::Result<Again> {
        let wait = self.waits.get(self.failed as usize).copied();
        self.failed += 1;
        match wait {
            Some(wait) if passing && self.began.elapsed() + wait <= self.begin_within => {
                Ok(Again {
                    wait,
                    next: self.failed + 1,
                    of: self.waits.len() as u32 + 1,
                    why: format!("{e:#}"),
                })
            }
            _ if self.failed > 1 => Err(e.context(Tried(self.failed))),
            _ => Err(e),
        }
    }
}

/// The next try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Again {
    pub wait: Duration,
    /// Its number: 2 for the second.
    pub next: u32,
    /// How many there are at most.
    pub of: u32,
    /// Why the last one failed.
    pub why: String,
}

impl fmt::Display for Again {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}; try {} of {} in {} s",
            self.why,
            self.next,
            self.of,
            self.wait.as_secs()
        )
    }
}

/// How often was asked, on the error of the last try. Found with
/// `anyhow::Error::downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tried(pub u32);

impl fmt::Display for Tried {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "asked {} times", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const LONG: Duration = Duration::from_secs(3600);

    /// A server that gives every request `answer`, as written, and closes.
    async fn answering(answer: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 2048];
                let _ = sock.read(&mut req).await;
                let _ = sock.write_all(answer.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}/file")
    }

    /// What a download of `url` fails with, read as each caller reads one.
    async fn failure_of(url: &str) -> anyhow::Error {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(1500))
            .build()
            .unwrap();
        let asked = async {
            let answer = client.get(url).send().await.context("GET the file")?;
            if !answer.status().is_success() {
                return Err(Answered::new("the download returned", answer.status()).into());
            }
            answer.bytes().await.context("reading the body")
        };
        asked.await.expect_err("it fails")
    }

    fn whole(status: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    /// The statuses a download can end with, read off the wire. A 302 with no place to
    /// go to is an answer like any other; one with a place is followed.
    #[tokio::test]
    async fn a_5xx_passes_and_every_other_answer_is_final() {
        for (status, passing) in [
            ("302 Found", false),
            ("404 Not Found", false),
            ("408 Request Timeout", false),
            ("416 Range Not Satisfiable", false),
            ("429 Too Many Requests", false),
            ("500 Internal Server Error", true),
            ("502 Bad Gateway", true),
            ("503 Service Unavailable", true),
            ("504 Gateway Timeout", true),
            ("599 Anything", true),
        ] {
            let e = failure_of(&answering(whole(status)).await).await;
            assert_eq!(is_passing(&e), passing, "{status}: {e:#}");
            let code: u16 = status[..3].parse().unwrap();
            assert_eq!(status_of(&e).map(|s| s.as_u16()), Some(code), "{e:#}");
            let deeper = e.context("the update");
            assert_eq!(is_passing(&deeper), passing, "{status}, under a context");
        }
    }

    /// `error_for_status` carries the status in reqwest's own error, and it counts the
    /// same: the CLI reads its answers so.
    #[tokio::test]
    async fn reqwests_own_status_counts_the_same() {
        for (status, passing) in [("504 Gateway Timeout", true), ("404 Not Found", false)] {
            let url = answering(whole(status)).await;
            let answer = reqwest::get(&url).await.unwrap();
            let e = anyhow::Error::new(answer.error_for_status().unwrap_err());
            assert_eq!(is_passing(&e), passing, "{e:#}");
        }
    }

    #[tokio::test]
    async fn no_whole_answer_passes() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let refused = failure_of(&format!("http://127.0.0.1:{port}/file")).await;
        assert!(is_passing(&refused), "{refused:#}");

        let unknown = failure_of("http://roomler-fetch-test.invalid/file").await;
        assert!(is_passing(&unknown), "{unknown:#}");

        let half = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhalf";
        let cut = failure_of(&answering(half.into()).await).await;
        assert!(is_passing(&cut), "{cut:#}");
        assert_eq!(status_of(&cut), None);

        // Takes the connection and says nothing.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let silent = failure_of(&url).await;
        assert!(is_passing(&silent), "{silent:#}");
    }

    /// A refusal of the bytes is final, whatever its words are.
    #[test]
    fn words_never_make_a_failure_pass() {
        for words in [
            "refusing to install x.deb: 504 Gateway Timeout",
            "sha256 mismatch: connection timed out",
            "asset download returned 503",
        ] {
            let e = anyhow::anyhow!(words.to_string()).context("download");
            assert!(!is_passing(&e), "{words}");
        }
    }

    /// Two requests never have one address: a value that repeats is one more address
    /// that an error can be kept for.
    #[test]
    fn no_two_requests_have_one_address() {
        let url = "https://example.com/a/file.deb";
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            let asked = another_address(url);
            let value = asked.strip_prefix(&format!("{url}?retry=")).expect(&asked);
            assert!(
                value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit()),
                "{asked}"
            );
            assert!(seen.insert(asked), "an address twice");
        }
        let signed = "https://example.com/file?signature=x";
        assert_eq!(another_address(signed), signed);
    }

    #[test]
    fn the_first_try_asks_the_address_itself() {
        let mut tries = Tries::new(&WAITS, LONG);
        let url = "https://example.com/file";
        assert_eq!(tries.address(url), url);
        tries.again(anyhow::anyhow!("no"), true).unwrap();
        let second = tries.address(url);
        assert!(second.starts_with(&format!("{url}?retry=")), "{second}");
        assert_ne!(second, tries.address(url));
    }

    #[test]
    fn three_tries_and_the_last_error_says_how_many() {
        let mut tries = Tries::new(&WAITS, LONG);
        let first = tries.again(anyhow::anyhow!("it broke"), true).unwrap();
        assert_eq!(first.to_string(), "it broke; try 2 of 3 in 2 s");
        let second = tries.again(anyhow::anyhow!("it broke"), true).unwrap();
        assert_eq!(second.to_string(), "it broke; try 3 of 3 in 5 s");
        let last = tries.again(anyhow::anyhow!("it broke"), true).unwrap_err();
        assert_eq!(last.downcast_ref::<Tried>(), Some(&Tried(3)));
        assert_eq!(format!("{last:#}"), "asked 3 times: it broke");
    }

    /// A final failure ends the tries, and one on the first try is left as it is.
    #[test]
    fn a_final_failure_is_the_last() {
        let mut tries = Tries::new(&WAITS, LONG);
        let e = tries.again(anyhow::anyhow!("404"), false).unwrap_err();
        assert_eq!(format!("{e:#}"), "404");
        assert!(e.downcast_ref::<Tried>().is_none());

        let mut tries = Tries::new(&WAITS, LONG);
        tries.again(anyhow::anyhow!("504"), true).unwrap();
        let e = tries.again(anyhow::anyhow!("404"), false).unwrap_err();
        assert_eq!(e.downcast_ref::<Tried>(), Some(&Tried(2)));
    }

    /// A request that used up its whole time limit is not asked again.
    #[test]
    fn no_try_begins_after_the_time_one_may_take() {
        let mut tries = Tries::new(&WAITS, Duration::from_secs(1));
        let e = tries.again(anyhow::anyhow!("slow"), true).unwrap_err();
        assert_eq!(format!("{e:#}"), "slow");
    }
}
