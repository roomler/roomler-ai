// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5459 — a test's network path between the two ends of a `webrtc-dc-v1`
//! session, which delays every packet and loses the ones the test names.
//!
//! The link is a UDP proxy on loopback. Each end is told the link's address in
//! place of the other's ([`Link::for_exit`], [`Link::for_client`]), so the
//! pair's ICE, DTLS and SCTP all pass here. A packet is told by its first byte,
//! which nothing encrypts (RFC 7983): 20 to 63 is DTLS, and within it 20 is a
//! ChangeCipherSpec and 23 application data.
//!
//! Only for tests: this crate's own, and another crate's through the feature
//! `test-fixtures`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// What a [`Link`] loses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lose {
    #[default]
    Nothing,
    /// The last flight of the DTLS handshake, whenever it is sent. The client
    /// offers, so it is the DTLS server, and the server sends that flight.
    LastFlight,
    /// The first packets that carry data, once in each direction: SCTP's own
    /// handshake, which waits 3 s before it asks again.
    FirstData,
    /// All of DTLS in both directions, for this long from its first packet on.
    /// ICE is up all the while. With [`Duration::MAX`] the far end never says
    /// a word of DTLS.
    DtlsFor(Duration),
}

/// Packets of one burst are closer together than this, so
/// [`Lose::FirstData`] loses what leaves at once and lets the repeat through.
const BURST: Duration = Duration::from_millis(700);

/// One session's path. Its tasks and its two sockets end with it.
pub struct Link {
    /// Where the client sends, and where the exit does.
    at_client: SocketAddr,
    at_exit: SocketAddr,
    client: watch::Sender<Option<SocketAddr>>,
    exit: watch::Sender<Option<SocketAddr>>,
    cut: Arc<AtomicBool>,
    lost: Arc<AtomicU64>,
    tasks: Vec<JoinHandle<()>>,
}

impl Link {
    /// A link that holds each packet for half of `round_trip` and loses `lose`.
    pub async fn new(round_trip: Duration, lose: Lose) -> std::io::Result<Self> {
        let from_client = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let from_exit = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let (at_client, at_exit) = (from_client.local_addr()?, from_exit.local_addr()?);
        let (client, to_client) = watch::channel(None);
        let (exit, to_exit) = watch::channel(None);
        let cut = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(AtomicU64::new(0));
        let first_dtls = Arc::new(OnceLock::new());
        let mut tasks = Vec::new();
        // What the client sends leaves from the socket the exit knows as the
        // client, and the other way round.
        for (from, out, to, is_client) in [
            (from_client.clone(), from_exit.clone(), to_exit, true),
            (from_exit, from_client, to_client, false),
        ] {
            let (tx, rx) = mpsc::unbounded_channel();
            let half = round_trip / 2;
            let loses = Loses {
                lose,
                from_client: is_client,
                first_dtls: first_dtls.clone(),
                last: None,
                over: false,
                cut: cut.clone(),
                lost: lost.clone(),
            };
            tasks.push(tokio::spawn(take(from, loses, half, tx)));
            tasks.push(tokio::spawn(deliver(rx, out, to)));
        }
        Ok(Self {
            at_client,
            at_exit,
            client,
            exit,
            cut,
            lost,
            tasks,
        })
    }

    /// The client's `candidate` as the exit gets it, with the link's address in
    /// it. `None` for one to withhold: the pair has one path, over IPv4.
    pub fn for_exit(&self, candidate: &Value) -> Option<Value> {
        Self::swap(candidate, &self.client, self.at_exit)
    }

    /// [`Self::for_exit`], for the exit's candidate and the client.
    pub fn for_client(&self, candidate: &Value) -> Option<Value> {
        Self::swap(candidate, &self.exit, self.at_client)
    }

    fn swap(
        candidate: &Value,
        found: &watch::Sender<Option<SocketAddr>>,
        ours: SocketAddr,
    ) -> Option<Value> {
        let addr = address(candidate).filter(SocketAddr::is_ipv4)?;
        let first = found.send_if_modified(|known| {
            let first = known.is_none();
            if first {
                *known = Some(addr);
            }
            first
        });
        if !first {
            return None;
        }
        let mut swapped = candidate.clone();
        let line = swapped["candidate"].as_str()?.replacen(
            &format!(" {} {} ", addr.ip(), addr.port()),
            &format!(" {} {} ", ours.ip(), ours.port()),
            1,
        );
        swapped["candidate"] = line.into();
        Some(swapped)
    }

    /// Lose every packet of both directions from now on, or none but what the
    /// link was made to lose.
    pub fn cut(&self, cut: bool) {
        self.cut.store(cut, Ordering::SeqCst);
    }

    /// How many packets the link has lost. A test reads that its loss happened.
    pub fn lost(&self) -> u64 {
        self.lost.load(Ordering::SeqCst)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// The address of a trickled candidate (`RTCIceCandidateInit` as JSON), when
/// it is a UDP one: `candidate:<foundation> <component> udp <priority> <address>
/// <port> typ …`.
pub fn address(candidate: &Value) -> Option<SocketAddr> {
    let fields: Vec<&str> = candidate["candidate"]
        .as_str()?
        .split_whitespace()
        .collect();
    let [_, _, protocol, _, ip, port, ..] = fields[..] else {
        return None;
    };
    protocol
        .eq_ignore_ascii_case("udp")
        .then(|| Some(SocketAddr::new(ip.parse().ok()?, port.parse().ok()?)))?
}

/// What one direction of a link loses.
struct Loses {
    lose: Lose,
    from_client: bool,
    /// When DTLS began, in either direction.
    first_dtls: Arc<OnceLock<Instant>>,
    /// The last packet of the burst that is lost.
    last: Option<Instant>,
    /// Whether the burst that is lost is over.
    over: bool,
    cut: Arc<AtomicBool>,
    lost: Arc<AtomicU64>,
}

impl Loses {
    /// Whether `packet` is lost, and counted as that.
    fn it(&mut self, packet: &[u8]) -> bool {
        let Some(&kind) = packet.first() else {
            return false;
        };
        if self.cut.load(Ordering::SeqCst) {
            self.lost.fetch_add(1, Ordering::SeqCst);
            return true;
        }
        let now = Instant::now();
        let lost = match self.lose {
            Lose::Nothing => false,
            Lose::LastFlight => self.from_client && kind == 20,
            Lose::FirstData => {
                if kind != 23 || self.over {
                    return false;
                }
                self.over = self.last.is_some_and(|last| now - last > BURST);
                self.last = Some(now);
                !self.over
            }
            Lose::DtlsFor(time) => {
                (20..64).contains(&kind)
                    && now.duration_since(*self.first_dtls.get_or_init(|| now)) < time
            }
        };
        if lost {
            self.lost.fetch_add(1, Ordering::SeqCst);
        }
        lost
    }
}

/// Take what arrives at `from`, and hand on what is not lost with the time it
/// is due.
async fn take(
    from: Arc<UdpSocket>,
    mut loses: Loses,
    half: Duration,
    on: mpsc::UnboundedSender<(Instant, Vec<u8>)>,
) {
    let mut buf = vec![0u8; 2048];
    loop {
        // An error here is the last send's: on Windows, a port that has closed.
        let Ok((n, _)) = from.recv_from(&mut buf).await else {
            continue;
        };
        if !loses.it(&buf[..n]) && on.send((Instant::now() + half, buf[..n].to_vec())).is_err() {
            return;
        }
    }
}

/// Send each packet when it is due, in the order they came.
async fn deliver(
    mut packets: mpsc::UnboundedReceiver<(Instant, Vec<u8>)>,
    out: Arc<UdpSocket>,
    to: watch::Receiver<Option<SocketAddr>>,
) {
    while let Some((due, packet)) = packets.recv().await {
        tokio::time::sleep_until(due).await;
        let to = *to.borrow();
        if let Some(to) = to {
            let _ = out.send_to(&packet, to).await;
        }
    }
}
