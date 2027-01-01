// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! One reader for a relay connection that two owners listen on.
//!
//! A relayed pair starts on its raw WireGuard carrier, and the QUIC handshake that may take
//! its place runs behind it on the same connection. Each of the two had a loop of its own on
//! `recv_from`, and nothing sorted what came: a TURN connection gives its datagrams to
//! whoever waits longest, so of two loops each gets every other one. The raw loop threw the
//! handshake's packets away, and the QUIC socket WireGuard's, for as long as the handshake
//! waited (90 s). The end that accepts was up seconds after the one that dials, or never.
//!
//! [`OneReader`] stands around such a connection, from the moment its link is made:
//!
//! - **While a raw carrier's receive loop runs, that loop is the only reader.** What is
//!   certainly WireGuard it keeps, and the rest it hands to the QUIC side.
//! - **Without one, the QUIC side reads for itself**, after what had been handed to it.
//!
//! What a change here has to keep:
//!
//! - The raw loop pays one look at each datagram for this, no lock and no allocation.
//! - It never waits for the QUIC side. Where [`QUIC_WAITS`] datagrams wait already the
//!   NEWEST is dropped, as a socket with a full buffer does, and counted (`rx_full` in the
//!   carrier's diagnostics).
//! - Each owner gets its datagrams in the order they came in.
//! - There are never two readers, not for a moment: whoever reads has the turn. A raw loop
//!   takes it once, before its first datagram, and has it until it ends. The QUIC side has
//!   it for one datagram at a time, and gives it up as soon as a raw loop wants it. No
//!   datagram is lost on that way: a read that is given up has taken none.
//! - The QUIC side may go at any time, a cancelled task's too. What waited for it goes with
//!   it, the raw loop reads on, and the connection stays open for as long as one of the two
//!   holds it.
//! - All of this belongs to one connection and is keyed by nothing: a pair that is built
//!   anew has another one, with the same peer.
//! - The newest owner has the connection. A raw loop that begins ends the one before it,
//!   and a QUIC side that is asked for takes the place of the one before it.
//! - The standing allocation goes from link to link (`RelayCoordinator::set_warm_leg`), and
//!   the handshake of an earlier link may still wait or try again. It hears nothing more
//!   from the moment the next link is made: a peer that dials would shake hands with a
//!   server whose result is thrown away. The runtime ends that build too (`EpochQueue`),
//!   but only the build of the same pair. Where an org relay's session is offered, the pair
//!   is forgotten while its own relay session still runs, and ANOTHER pair can get the
//!   allocation: the newest owner has it, and the older session is rebuilt elsewhere.
//! - ⚠️ A raw WireGuard packet that comes when no raw carrier is on the connection any more
//!   is dropped, on purpose: the session it belongs to went with that carrier, and the peer
//!   asks again on the carrier that took its place.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::{OwnedMutexGuard, mpsc, watch};
use tokio::task::AbortHandle;

use super::relay::{RelayConn, RelayTransport};

/// How many datagrams wait for a QUIC side that does not read: a second of a handshake's,
/// many times over.
pub(crate) const QUIC_WAITS: usize = 256;

type Datagram = (Vec<u8>, SocketAddr);

struct Shared {
    conn: Arc<dyn RelayConn>,
    /// Whoever holds it reads `conn`.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// The raw receive loops that run on it. Two for a moment, where one carrier takes the
    /// place of another.
    raw_loops: watch::Sender<usize>,
    /// The newest one's task.
    raw_task: Mutex<Option<AbortHandle>>,
    newest: Mutex<Newest>,
}

struct Newest {
    /// The link that was made last on this connection.
    link: u64,
    /// The QUIC side that it asked for last.
    quic: Option<Handed>,
}

/// The way to a QUIC side, and how many datagrams found it full.
struct Handed {
    tx: mpsc::Sender<Datagram>,
    full: Arc<AtomicU64>,
}

/// See the [module's](self) text. Each link has its own, over what the connection has once.
pub struct OneReader {
    shared: Arc<Shared>,
    link: u64,
}

/// While it lives, the connection is a raw carrier's receive loop's.
pub struct RawLoop {
    shared: Arc<Shared>,
    turn: Option<OwnedMutexGuard<()>>,
}

/// The connection as the QUIC socket has it.
struct QuicSide {
    shared: Arc<Shared>,
    inbox: tokio::sync::Mutex<(mpsc::Receiver<Datagram>, watch::Receiver<usize>)>,
}

/// Is this certainly a WireGuard message: its type, three zero bytes, and a length of that
/// type? QUIC's own mark (the fixed bit) would not do, a peer may leave it out (RFC 9287).
/// A QUIC packet that passes for one needs that and a connection id that begins with three
/// zero bytes: one in 2^24, and QUIC sends it again.
pub fn is_wireguard(datagram: &[u8]) -> bool {
    matches!(
        (datagram, datagram.len()),
        ([1, 0, 0, 0, ..], 148)
            | ([2, 0, 0, 0, ..], 92)
            | ([3, 0, 0, 0, ..], 64)
            | ([4, 0, 0, 0, ..], 32..)
    )
}

/// `conn` for a QUIC socket: its QUIC side, or itself where nothing else reads it. With it
/// the count of datagrams that were dropped because the socket did not read.
pub fn for_quic(conn: Arc<dyn RelayConn>) -> (Arc<dyn RelayConn>, Arc<AtomicU64>) {
    match conn.one_reader() {
        Some(one) => one.quic_side(),
        None => (conn, Arc::default()),
    }
}

impl OneReader {
    fn new(conn: Arc<dyn RelayConn>) -> Self {
        let shared = Arc::new(Shared {
            conn,
            turn: Arc::default(),
            raw_loops: watch::channel(0).0,
            raw_task: Mutex::new(None),
            newest: Mutex::new(Newest {
                link: 0,
                quic: None,
            }),
        });
        Self { shared, link: 0 }
    }

    fn newest(&self) -> MutexGuard<'_, Newest> {
        self.shared.newest.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `conn` with its one reader, for a link that is made now. On a connection that has one
    /// the link before it loses its QUIC side, and gets no other.
    pub fn over(conn: Arc<dyn RelayConn>) -> Arc<dyn RelayConn> {
        let Some(one) = conn.one_reader() else {
            return Arc::new(Self::new(conn));
        };
        let mut newest = one.newest();
        newest.link += 1;
        newest.quic = None;
        Arc::new(Self {
            shared: one.shared.clone(),
            link: newest.link,
        })
    }

    /// For a raw carrier's receive loop, from before it starts until it ends. It
    /// [`begins`](RawLoop::begins) before it reads.
    pub fn raw_loop(&self) -> RawLoop {
        self.shared.raw_loops.send_modify(|n| *n += 1);
        RawLoop {
            shared: self.shared.clone(),
            turn: None,
        }
    }

    /// The task of the raw loop that begins. The one before it ends: a session that nobody
    /// has taken down yet would keep the connection, and the new one would hear nothing.
    /// Never a live session's under a probe that is to take its place: such a probe is on a
    /// TURN connection only while the live session is on `/derp` (`derp_holds`).
    ///
    /// An earlier link's carrier can still be put in after the next link's (its try beside
    /// `/derp` is overdue, and another pair has the allocation). Then `task` itself ends.
    pub fn raw_task(&self, task: AbortHandle) {
        if self.link < self.newest().link {
            return task.abort();
        }
        let mut newest = self
            .shared
            .raw_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(old) = newest.replace(task) {
            old.abort();
        }
    }

    /// Does the raw loop keep this datagram? If not, the QUIC side has it. With no QUIC side
    /// the raw loop keeps everything, as on a connection of its own.
    pub fn keeps(&self, datagram: &[u8], from: SocketAddr) -> bool {
        is_wireguard(datagram) || !self.hand_over(datagram, from)
    }

    fn hand_over(&self, datagram: &[u8], from: SocketAddr) -> bool {
        let mut newest = self.newest();
        let Some(to) = newest.quic.as_ref() else {
            return false;
        };
        match to.tx.try_send((datagram.to_vec(), from)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                to.full.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                newest.quic = None;
                false
            }
        }
    }

    /// The connection for a QUIC socket. One asked for earlier reads nothing any more.
    fn quic_side(&self) -> (Arc<dyn RelayConn>, Arc<AtomicU64>) {
        let (tx, rx) = mpsc::channel(QUIC_WAITS);
        let full = Arc::<AtomicU64>::default();
        let mut newest = self.newest();
        if newest.link == self.link {
            newest.quic = Some(Handed {
                tx,
                full: full.clone(),
            });
        }
        drop(newest);
        let side = QuicSide {
            shared: self.shared.clone(),
            inbox: tokio::sync::Mutex::new((rx, self.shared.raw_loops.subscribe())),
        };
        (Arc::new(side), full)
    }
}

impl RawLoop {
    /// Wait until nobody else reads. Once for a loop, before its first datagram.
    pub async fn begins(&mut self) {
        self.turn = Some(self.shared.turn.clone().lock_owned().await);
    }
}

impl Drop for RawLoop {
    fn drop(&mut self) {
        self.turn = None;
        self.shared.raw_loops.send_modify(|n| *n -= 1);
    }
}

impl Drop for QuicSide {
    fn drop(&mut self) {
        self.inbox.get_mut().0.close();
        let newest = self.shared.newest.lock();
        let mut newest = newest.unwrap_or_else(|e| e.into_inner());
        // Not a newer side's.
        if newest.quic.as_ref().is_some_and(|to| to.tx.is_closed()) {
            newest.quic = None;
        }
    }
}

// Written out where `#[async_trait]` would put a second allocation around every packet: the
// inner connection's future is handed on as it is.
impl RelayConn for OneReader {
    fn send_to<'a, 'b, 'f>(
        &'a self,
        buf: &'b [u8],
        dst: SocketAddr,
    ) -> BoxFuture<'f, io::Result<usize>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        self.shared.conn.send_to(buf, dst)
    }

    /// Not sorted: the raw loop asks [`OneReader::keeps`] about what it gets.
    fn recv_from<'a, 'b, 'f>(
        &'a self,
        buf: &'b mut [u8],
    ) -> BoxFuture<'f, io::Result<(usize, SocketAddr)>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        self.shared.conn.recv_from(buf)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.shared.conn.local_addr()
    }
    fn relay_transport(&self) -> RelayTransport {
        self.shared.conn.relay_transport()
    }
    fn relay_server(&self) -> Option<String> {
        self.shared.conn.relay_server()
    }
    fn one_reader(&self) -> Option<&OneReader> {
        Some(self)
    }
}

#[async_trait]
impl RelayConn for QuicSide {
    async fn send_to(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
        self.shared.conn.send_to(buf, dst).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut inbox = self.inbox.lock().await;
        let (handed, raw_loops) = &mut *inbox;
        loop {
            let alone = *raw_loops.borrow_and_update() == 0;
            let reads = async {
                let _turn = self.shared.turn.lock().await;
                self.shared.conn.recv_from(&mut *buf).await
            };
            tokio::select! {
                // In this order: what was handed over came first, and a raw loop that has
                // just begun is the reader.
                biased;
                got = handed.recv() => {
                    // Closed: another QUIC side took this one's place, or another link.
                    let (d, from) = got.ok_or(io::ErrorKind::ConnectionAborted)?;
                    let n = d.len().min(buf.len());
                    buf[..n].copy_from_slice(&d[..n]);
                    return Ok((n, from));
                }
                _ = raw_loops.changed() => {}
                got = reads, if alone => {
                    let (n, from) = got?;
                    if !is_wireguard(&buf[..n]) {
                        return Ok((n, from));
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.shared.conn.local_addr()
    }
    fn relay_transport(&self) -> RelayTransport {
        self.shared.conn.relay_transport()
    }
    fn relay_server(&self) -> Option<String> {
        self.shared.conn.relay_server()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A connection that nothing comes in on.
    struct Silent;

    #[async_trait]
    impl RelayConn for Silent {
        async fn send_to(&self, buf: &[u8], _dst: SocketAddr) -> io::Result<usize> {
            Ok(buf.len())
        }
        async fn recv_from(&self, _buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            std::future::pending().await
        }
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(SocketAddr::from(([198, 51, 100, 1], 49_200)))
        }
    }

    /// A cancelled handshake says nothing when it goes. What waited for it goes with it, and
    /// the next one begins with nothing.
    #[tokio::test]
    async fn a_quic_side_leaves_nothing_behind() {
        let one = OneReader::new(Arc::new(Silent));
        let from = one.local_addr().unwrap();
        let (first, full) = one.quic_side();
        for _ in 0..QUIC_WAITS + 3 {
            assert!(!one.keeps(&[0xC0; 1200], from));
        }
        assert_eq!(full.load(Ordering::Relaxed), 3);
        drop(first);
        assert!(
            one.shared.newest.lock().unwrap().quic.is_none(),
            "its queue is held"
        );
        assert!(one.keeps(&[0xC0; 1200], from), "handed to nobody");

        let (older, _) = one.quic_side();
        let (newer, _) = one.quic_side();
        drop(older);
        assert!(!one.keeps(&[0xC1; 1200], from), "the newer one went too");
        let mut buf = [0u8; 2048];
        assert_eq!(newer.recv_from(&mut buf).await.unwrap(), (1200, from));
        assert_eq!(buf[0], 0xC1);
        let more = newer.recv_from(&mut buf);
        let wait = Duration::from_millis(50);
        assert!(tokio::time::timeout(wait, more).await.is_err());
    }

    /// The standing allocation: an earlier link's server hears nothing from the moment the
    /// next link is made, and cannot take that one's packets when it tries again.
    #[tokio::test]
    async fn an_earlier_link_hears_nothing_more() {
        let first = OneReader::over(Arc::new(Silent));
        let from = first.local_addr().unwrap();
        let mut buf = [0u8; 2048];
        let (waits, _) = for_quic(first.clone());
        let next = OneReader::over(first.clone());
        let (kind, wait) = (io::ErrorKind::ConnectionAborted, Duration::from_secs(1));
        let ends = tokio::time::timeout(wait, waits.recv_from(&mut buf)).await;
        assert_eq!(ends.expect("it still waits").unwrap_err().kind(), kind);

        let (server, _) = for_quic(next.clone());
        let (again, _) = for_quic(first);
        let ends = tokio::time::timeout(wait, again.recv_from(&mut buf)).await;
        assert_eq!(ends.expect("it waits again").unwrap_err().kind(), kind);
        let one = next.one_reader().unwrap();
        assert!(!one.keeps(&[0xC0; 1200], from), "handed to nobody");
        assert_eq!(server.recv_from(&mut buf).await.unwrap(), (1200, from));
    }

    #[test]
    fn only_what_is_certainly_wireguard_is() {
        let of = |head: [u8; 4], len: usize| {
            let mut d = vec![0xAB; len];
            let n = len.min(4);
            d[..n].copy_from_slice(&head[..n]);
            is_wireguard(&d)
        };
        // An initiation, its answer, a cookie, a keepalive, the largest data packet.
        for (kind, len) in [(1, 148), (2, 92), (3, 64), (4, 32), (4, 1312)] {
            assert!(of([kind, 0, 0, 0], len), "type {kind}, {len} bytes");
        }
        // QUIC, with and without its fixed bit, whose first byte can be any of these.
        for first in [0xC0, 0xE3, 0x40, 0x5F, 0x01, 0x02, 0x04, 0x1C] {
            assert!(!of([first, 0x9C, 0x12, 0x55], 1200), "{first:#x}");
            assert!(!of([first, 0, 0, 0x55], 1200), "{first:#x}");
        }
        // The type of one, and no length it comes in; the permission's byte; nothing.
        for (head, len) in [
            ([1, 0, 0, 0], 1200),
            ([2, 0, 0, 0], 148),
            ([4, 0, 0, 0], 31),
            ([5, 0, 0, 0], 148),
            ([0, 0, 0, 0], 148),
            ([0; 4], 1),
            ([0; 4], 0),
        ] {
            assert!(!of(head, len), "{head:?}, {len} bytes");
        }
    }
}
