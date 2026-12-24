// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! How a Roomler SSH session ends: at its set time, as its access ends, or with
//! its connection ([`SessionEnd`]).
//!
//! ⚠️ **A session ends with what hangs on it.** That ends at once, the client
//! is told why, and the connection is dropped [`GOODBYE_WITHIN`] later at most. A
//! new way to end a session goes through [`SessionEnd::fire`] too.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// How long a connection outlives its session: time for the goodbye to reach
/// the client.
pub(crate) const GOODBYE_WITHIN: Duration = Duration::from_secs(3);

/// The end of one session. Its clones are the same session's.
#[derive(Clone, Default)]
pub(crate) struct SessionEnd {
    /// Fired by [`fire`](Self::fire): the person's access is over.
    access: CancellationToken,
    /// Fired with `access`, and as the connection goes: everything the session
    /// runs hangs on it ([`part`](Self::part)).
    work: CancellationToken,
    /// Fired last: the connection is dropped, or it has gone by itself.
    connection: CancellationToken,
}

impl SessionEnd {
    /// The abort of one thing the session runs. It fires as the session ends,
    /// and whoever holds it may fire it sooner, for that thing alone. One made
    /// after the end has fired already.
    pub(crate) fn part(&self) -> CancellationToken {
        self.work.child_token()
    }

    /// The session ended, by whichever way.
    pub(crate) async fn ended(&self) {
        self.work.cancelled().await;
    }

    /// The person's access is over.
    pub(crate) async fn access_over(&self) {
        self.access.cancelled().await;
    }

    /// Whether the person's access is over. Known by the time any part of the
    /// session hears of that end.
    pub(crate) fn access_is_over(&self) -> bool {
        self.access.is_cancelled()
    }

    /// The connection has gone, and the session with it.
    pub(crate) fn connection_gone(&self) {
        self.connection.cancel();
        self.work.cancel();
    }

    /// End the session: what it runs now, and its connection within
    /// [`GOODBYE_WITHIN`]. `goodbye` tells the client why in that time.
    pub(crate) async fn fire(self, goodbye: impl Future) {
        let access_over = async {
            self.access.cancel();
            self.work.cancel();
        };
        // The goodbye is polled first, so that it goes out first.
        let said = futures::future::join(goodbye, access_over);
        let closed = futures::future::join(said, self.connection.cancelled());
        let _ = tokio::time::timeout(GOODBYE_WITHIN, closed).await;
        self.connection.cancel();
    }

    /// `stream`, as the transport of this session's connection.
    pub(crate) fn transport<S>(&self, stream: S) -> Transport<S> {
        Transport {
            inner: stream,
            read_end: Box::pin(self.connection.clone().cancelled_owned()),
            write_end: Box::pin(self.connection.clone().cancelled_owned()),
            closing: None,
        }
    }
}

/// The transport under a session's connection. Every read and write fails once
/// that connection is to be dropped. After this side has closed, the connection
/// is over within [`GOODBYE_WITHIN`].
pub(crate) struct Transport<S> {
    inner: S,
    /// The connection's end, waited for once a direction: each has a waker of
    /// its own.
    read_end: Pin<Box<WaitForCancellationFutureOwned>>,
    write_end: Pin<Box<WaitForCancellationFutureOwned>>,
    /// Set as this side closes: when the connection is over.
    closing: Option<Pin<Box<tokio::time::Sleep>>>,
}

/// `Ready` with an error once `end` has fired; else its waker is set.
fn dropped(
    end: &mut Pin<Box<WaitForCancellationFutureOwned>>,
    cx: &mut Context<'_>,
) -> Option<std::io::Error> {
    end.as_mut().poll(cx).is_ready().then(|| {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "the session was ended",
        )
    })
}

impl<S: AsyncRead + Unpin> AsyncRead for Transport<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if let Some(e) = dropped(&mut this.read_end, cx) {
            return Poll::Ready(Err(e));
        }
        if let Some(closing) = &mut this.closing
            && closing.as_mut().poll(cx).is_ready()
        {
            // The end of what is read.
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Transport<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        match dropped(&mut this.write_end, cx) {
            Some(e) => Poll::Ready(Err(e)),
            None => Pin::new(&mut this.inner).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match dropped(&mut this.write_end, cx) {
            Some(e) => Poll::Ready(Err(e)),
            None => Pin::new(&mut this.inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        this.closing
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(GOODBYE_WITHIN)));
        match dropped(&mut this.write_end, cx) {
            Some(e) => Poll::Ready(Err(e)),
            None => Pin::new(&mut this.inner).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::Instant;

    use super::*;

    /// `waited`, which has to come: ten minutes of the paused clock are long
    /// past every time here.
    async fn comes<T>(what: &str, waited: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(600), waited)
            .await
            .unwrap_or_else(|_| panic!("{what} never comes"))
    }

    /// What a session runs ends at once, a part made after the end as well, and
    /// its connection when the time for the goodbye is up: a read and a write
    /// fail then.
    #[tokio::test(start_paused = true)]
    async fn the_end_comes_at_its_time() {
        let (server, _client) = tokio::io::duplex(8);
        let end = SessionEnd::default();
        let part = end.part();
        let (mut read, mut write) = tokio::io::split(end.transport(server));
        let reading = tokio::spawn(async move { read.read(&mut [0u8; 8]).await });
        let writing = tokio::spawn(async move { write.write_all(&[0u8; 64]).await });
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!reading.is_finished() && !writing.is_finished() && !part.is_cancelled());

        let started = Instant::now();
        assert!(!end.access_is_over());
        // The time is the same whatever the goodbye takes.
        let ending = tokio::spawn(end.clone().fire(std::future::pending::<()>()));
        comes("the end of a part", part.cancelled()).await;
        assert!(end.access_is_over(), "a part that hears its end can tell");
        comes("the end of the access", end.access_over()).await;
        assert!(end.part().is_cancelled(), "nothing starts after the end");
        assert_eq!(started.elapsed(), Duration::ZERO);

        for error in [
            comes("the read's end", reading).await.unwrap().unwrap_err(),
            comes("the write's end", writing)
                .await
                .unwrap()
                .unwrap_err(),
        ] {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        }
        comes("the end's own end", ending).await.unwrap();
        let took = started.elapsed();
        assert!(
            took >= GOODBYE_WITHIN && took < GOODBYE_WITHIN + Duration::from_secs(1),
            "{took:?}"
        );
    }

    /// Once the client has closed, the end is over.
    #[tokio::test(start_paused = true)]
    async fn the_end_is_over_once_the_client_has_closed() {
        let end = SessionEnd::default();
        let started = Instant::now();
        let ending = tokio::spawn(end.clone().fire(std::future::ready(())));
        comes("the end", end.ended()).await;
        end.connection_gone();
        comes("the end's own end", ending).await.unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// A connection that goes by itself ends what its session ran, and says
    /// nothing of the person's access.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_goes_ends_its_session() {
        let end = SessionEnd::default();
        let part = end.part();
        end.connection_gone();
        assert!(part.is_cancelled());
        assert!(!end.access_is_over());
        comes("the end", end.ended()).await;
        let over = tokio::time::timeout(Duration::from_secs(60), end.access_over()).await;
        assert!(over.is_err());
    }

    /// Once this side has closed, the connection is over within the time of a
    /// goodbye. What still arrives in that time is read.
    #[tokio::test(start_paused = true)]
    async fn a_closing_connection_is_over_in_a_known_time() {
        let (server, mut client) = tokio::io::duplex(64);
        let mut server = SessionEnd::default().transport(server);
        client.write_all(b"late").await.unwrap();
        let started = Instant::now();
        server.shutdown().await.unwrap();
        let mut said = Vec::new();
        let read = server.read_to_end(&mut said);
        comes("the end of what is read", read).await.unwrap();
        assert_eq!(said, b"late");
        let took = started.elapsed();
        assert!(
            took >= GOODBYE_WITHIN && took < GOODBYE_WITHIN + Duration::from_secs(1),
            "{took:?}"
        );
    }
}
