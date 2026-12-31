// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5459 — the cells of the two limits: the wait by itself on a paused clock,
//! then real peers over a link that loses what the cell names. The test plays
//! the server and the exit.

use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roomler_ai_remote_control::signaling::{ClientMsg, ServerMsg};
use roomler_log_capture::Captured;
use tokio::sync::mpsc;

use super::*;
use crate::driver::{SessionParams, Target, establish_tunnel_session};
use crate::forward::SessionThroughput;
use crate::signaling_link::{TunnelSignalingSink, TunnelSignalingSource};
use crate::transport::TRANSPORT_WEBRTC_DC_V1;
use crate::transport::lossy_link::{self, Link, Lose};
use crate::transport::webrtc_dc::Gather;

const GAVE_UP: &str = "ICE is connected but the data channels did not open in time";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The rule: a flow's first attempt has 12 s, each later one the whole wait.
#[test]
fn the_first_attempt_has_the_short_limit_and_each_later_one_the_whole_wait() {
    let limits = [0, 1, 2, 100, u32::MAX].map(|n| after_failures(n).as_secs());
    assert_eq!(limits, [12, 30, 30, 30, 30]);
    assert_eq!(PEER_READY_TIMEOUT.as_secs(), 30, "the whole wait");
}

/// The wait by itself: when ICE connects (`true`) or loses its path (`false`),
/// the limit, when the pool opens, and how the wait ends.
#[tokio::test(start_paused = true)]
async fn one_deadline_follows_ice() {
    type Row = (
        &'static str,
        &'static [(u64, bool)],
        u64,
        Option<u64>,
        (u64, &'static str),
    );
    let rows: [Row; 9] = [
        (
            "the path is up",
            &[(3_000, true)],
            12_000,
            None,
            (15_000, "after ICE"),
        ),
        (
            "ICE never connects",
            &[],
            12_000,
            None,
            (30_000, "the whole"),
        ),
        (
            "ICE connects late",
            &[(25_000, true)],
            12_000,
            None,
            (30_000, "the whole"),
        ),
        (
            "a later attempt",
            &[(0, true)],
            30_000,
            None,
            (30_000, "the whole"),
        ),
        (
            "the path is lost and stays lost",
            &[(3_000, true), (10_000, false)],
            12_000,
            None,
            (30_000, "the whole"),
        ),
        (
            "the path is lost and comes back",
            &[(3_000, true), (10_000, false), (14_000, true)],
            12_000,
            None,
            (26_000, "after ICE"),
        ),
        (
            "a slow open",
            &[(3_000, true)],
            12_000,
            Some(14_900),
            (14_900, "open"),
        ),
        (
            "an open at the limit itself",
            &[(3_000, true)],
            12_000,
            Some(15_000),
            (15_000, "open"),
        ),
        (
            "a later attempt's slow open",
            &[(3_000, true)],
            30_000,
            Some(29_000),
            (29_000, "open"),
        ),
    ];
    for (name, ice, limit, opens, want) in rows {
        let (tx, rx) = watch::channel(None);
        let began = Instant::now();
        let path = tokio::spawn(async move {
            for &(at, up) in ice {
                tokio::time::sleep_until(began + ms(at)).await;
                tx.send_replace(up.then(Instant::now));
            }
            // The peer holds the sender for as long as it lives.
            std::future::pending::<()>().await;
        });
        let open = async {
            match opens {
                Some(at) => tokio::time::sleep_until(began + ms(at)).await,
                None => std::future::pending().await,
            }
            Ok(())
        };
        let how = match pool_open(open, rx, ms(limit)).await {
            Ok(()) => "open",
            Err(NotOpen::AfterIce(_)) => "after ICE",
            Err(NotOpen::Whole) => "the whole",
            Err(NotOpen::Pool(e)) => panic!("{name}: {e}"),
        };
        path.abort();
        assert_eq!((began.elapsed().as_millis() as u64, how), want, "{name}");
    }
}

struct Sink(mpsc::UnboundedSender<ClientMsg>);

#[async_trait]
impl TunnelSignalingSink for Sink {
    async fn send(&self, msg: ClientMsg) -> anyhow::Result<()> {
        self.0.send(msg).context("the exit listens")
    }
}

struct Source(mpsc::UnboundedReceiver<ServerMsg>);

#[async_trait]
impl TunnelSignalingSource for Source {
    async fn recv(&mut self) -> Option<ServerMsg> {
        self.0.recv().await
    }
}

/// What the exit heard and did, and the UDP addresses both ends gathered on.
#[derive(Clone, Default)]
struct Seen {
    steps: Arc<Mutex<Vec<&'static str>>>,
    ports: Arc<Mutex<Vec<SocketAddr>>>,
}

impl Seen {
    fn step(&self, step: &'static str) {
        self.steps.lock().unwrap().push(step);
    }

    fn steps(&self) -> Vec<&'static str> {
        self.steps.lock().unwrap().clone()
    }

    /// Keep the address of a candidate one end has just found. Its socket is
    /// open now, so nothing else can bind it: what [`left_open`] reads later is
    /// this same question.
    fn port(&self, candidate: &serde_json::Value) {
        let addr = lossy_link::address(candidate).expect("a UDP candidate");
        assert!(UdpSocket::bind(addr).is_err(), "{addr} is in use");
        self.ports.lock().unwrap().push(addr);
    }
}

/// The server and the exit of one session. Its peer is a real one, and it is
/// closed when the client's terminate says so, as every released daemon does.
/// Without a `link` no candidate passes, so ICE never connects.
async fn an_exit(
    mut from_client: mpsc::UnboundedReceiver<ClientMsg>,
    say: mpsc::UnboundedSender<ServerMsg>,
    link: Option<Arc<Link>>,
    seen: Seen,
) {
    let mut peer: Option<TunnelPeer> = None;
    while let Some(msg) = from_client.recv().await {
        match msg {
            ClientMsg::TunnelOpen { .. } => {
                let _ = say.send(ServerMsg::TunnelOpened {
                    session_id: ObjectId::new(),
                    transport: TRANSPORT_WEBRTC_DC_V1.into(),
                    dc_pool_size: 8,
                    sctp_rwnd_bytes: 8 * 1024 * 1024,
                    ice_servers: vec![],
                    quic_auth_token: None,
                    open_nonce: None,
                });
            }
            ClientMsg::TunnelSdpOffer { session_id, sdp } => {
                seen.step("offer");
                let exit = TunnelPeer::new(vec![]).await.expect("the exit's peer");
                let (found, mut candidates) = mpsc::unbounded_channel();
                exit.on_local_ice_candidate(move |c| {
                    if let Some(init) = c.and_then(|c| c.to_json().ok()) {
                        let _ = found.send(serde_json::to_value(init).expect("as JSON"));
                    }
                    Box::pin(async {})
                });
                let answer = exit.accept_offer(&sdp).await.expect("the answer");
                peer = Some(exit);
                let _ = say.send(ServerMsg::TunnelSdpAnswer {
                    session_id,
                    sdp: answer.sdp,
                });
                let (say, link, seen) = (say.clone(), link.clone(), seen.clone());
                tokio::spawn(async move {
                    while let Some(found) = candidates.recv().await {
                        seen.port(&found);
                        if let Some(candidate) = link.as_ref().and_then(|l| l.for_client(&found)) {
                            let _ = say.send(ServerMsg::TunnelIce {
                                session_id,
                                candidate,
                            });
                        }
                    }
                });
            }
            ClientMsg::TunnelIce { candidate, .. } => {
                seen.port(&candidate);
                if let Some(candidate) = link.as_ref().and_then(|l| l.for_exit(&candidate))
                    && let Some(peer) = &peer
                {
                    let init = serde_json::from_value(candidate).expect("a candidate");
                    peer.add_remote_ice_candidate(init).await.expect("added");
                }
            }
            ClientMsg::TunnelTerminate { .. } => {
                seen.step("terminate");
                if let Some(peer) = peer.take() {
                    peer.close().await;
                    seen.step("closed");
                }
            }
            _ => {}
        }
    }
}

/// How one attempt went.
struct Attempt {
    /// `Err` with the error's text when it was given up.
    open: Result<(), String>,
    took: Duration,
    seen: Seen,
}

/// One attempt with the limit `after_ice`, watched for `patience`, and then its
/// end: the exit has heard of it, and has had time to hear of it twice.
async fn attempt(after_ice: Duration, link: Option<Arc<Link>>, patience: Duration) -> Attempt {
    let (to_exit, from_client) = mpsc::unbounded_channel();
    let (say, answers) = mpsc::unbounded_channel();
    let seen = Seen::default();
    let exit = tokio::spawn(an_exit(from_client, say, link, seen.clone()));
    let began = Instant::now();
    let session = establish_tunnel_session(
        Arc::new(Sink(to_exit)),
        Box::new(Source(answers)),
        SessionParams {
            agent_id: ObjectId::new(),
            target: Target::Socks5,
            client_version: "test".into(),
            derp: None,
            on_listening: None,
            gather: Gather::LoopbackOnly,
            after_ice,
        },
        vec![TRANSPORT_WEBRTC_DC_V1.to_string()],
        TRANSPORT_WEBRTC_DC_V1,
        Arc::new(SessionThroughput::default()),
    );
    let open = match tokio::time::timeout(patience, session).await {
        Ok(Ok(_carrier)) => Ok(()),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(_) => Err(format!("still waiting after {patience:?}")),
    };
    let took = began.elapsed();
    for _ in 0..250 {
        if seen.steps().contains(&"closed") {
            break;
        }
        tokio::time::sleep(ms(20)).await;
    }
    tokio::time::sleep(ms(200)).await;
    exit.abort();
    Attempt { open, took, seen }
}

/// Those of `ports` that still cannot be bound 5 s from now: their sockets live.
async fn left_open(ports: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut left = ports.to_vec();
    for _ in 0..250 {
        left.retain(|&addr| UdpSocket::bind(addr).is_err());
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(ms(20)).await;
    }
    left
}

/// Run `cell`, and hand back with its result what it logged.
async fn logged<T>(cell: impl Future<Output = T>) -> (T, String) {
    let log = Captured::default();
    let subscriber = roomler_log_capture::fmt(log.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let out = roomler_log_capture::with_default_async(subscriber, cell).await;
    // The positive control of every cell that reads an absence.
    (out, log.saw("rc:tunnel.opened"))
}

fn gave_up(log: &str) -> Vec<&str> {
    log.lines().filter(|l| l.contains(GAVE_UP)).collect()
}

/// #5459 — the last packet of the handshake never arrives. ICE is connected and
/// the client's own DTLS is done, so nothing else would end this before the
/// 30 s. It ends at the limit, says why in one line, and leaves nothing: the
/// exit is told once and closes its peer, and every UDP port of both ends can be
/// bound again.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_whose_last_packet_never_arrives_ends_at_the_limit_and_leaves_nothing() {
    let link = Arc::new(Link::new(ms(2), Lose::LastFlight).await.unwrap());
    let (attempt, log) = logged(attempt(ms(2_000), Some(link.clone()), ms(12_000))).await;
    assert!(link.lost() > 0, "the packet was lost");
    assert_eq!(
        attempt.open,
        Err("waiting for DC pool to open: not open 2s after ICE connected".into())
    );
    assert!(attempt.took >= ms(2_000), "{:?}", attempt.took);

    let lines = gave_up(&log);
    assert_eq!(lines.len(), 1, "{log}");
    for field in [
        "session_id=",
        "ice_connected_ms=2",
        "limit_ms=2000",
        "dtls=connected",
        "sctp=connecting",
    ] {
        assert!(lines[0].contains(field), "{field}: {}", lines[0]);
    }

    assert_eq!(attempt.seen.steps(), ["offer", "terminate", "closed"]);
    let ports = attempt.seen.ports.lock().unwrap().clone();
    assert!(ports.len() >= 2, "one at each end: {ports:?}");
    assert_eq!(left_open(&ports).await, [], "of {ports:?}");
}

/// #5459 — the same loss at each dial, four times over: no attempt leaves a peer
/// or a port behind, at either end, and each has its own line.
#[tokio::test(flavor = "multi_thread")]
async fn attempts_given_up_collect_no_peers_and_no_ports() {
    let cell = async {
        let mut ports = vec![];
        for n in 1..=4 {
            let link = Link::new(ms(2), Lose::LastFlight).await.unwrap();
            let one = attempt(ms(500), Some(Arc::new(link)), ms(8_000)).await;
            assert_eq!(
                one.open,
                Err("waiting for DC pool to open: not open 500ms after ICE connected".into()),
                "attempt {n}"
            );
            assert_eq!(one.seen.steps(), ["offer", "terminate", "closed"], "{n}");
            ports.extend(one.seen.ports.lock().unwrap().iter().copied());
        }
        ports
    };
    let (ports, log) = logged(cell).await;
    assert_eq!(gave_up(&log).len(), 4, "{log}");
    assert!(ports.len() >= 8, "one at each end, four times: {ports:?}");
    assert_eq!(left_open(&ports).await, [], "of {ports:?}");
}

/// #5459 — an exit whose network answers and which never says a word of DTLS:
/// the attempt ends at the limit too, the line tells it apart by `dtls`, and the
/// exit closes its peer. Both ends' ports can be bound again: this end's peer is
/// closed inside its handshake, which the webrtc fork then ends (#5467).
#[tokio::test(flavor = "multi_thread")]
async fn an_exit_that_never_answers_ends_at_the_limit_and_the_line_says_so() {
    let link = Arc::new(
        Link::new(ms(2), Lose::DtlsFor(Duration::MAX))
            .await
            .unwrap(),
    );
    let (attempt, log) = logged(attempt(ms(500), Some(link), ms(8_000))).await;
    assert_eq!(
        attempt.open,
        Err("waiting for DC pool to open: not open 500ms after ICE connected".into())
    );
    assert_eq!(attempt.seen.steps(), ["offer", "terminate", "closed"]);
    let lines = gave_up(&log);
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains("dtls=connecting"), "{}", lines[0]);
    let ports = attempt.seen.ports.lock().unwrap().clone();
    assert!(ports.len() >= 2, "one at each end: {ports:?}");
    assert_eq!(left_open(&ports).await, [], "of {ports:?}");
}

/// #5459 — ICE never connects: the short limit does not start, and the attempt
/// ends as it always did, with the whole wait and without the line. The clock is
/// paused, so the 30 s pass at once.
#[tokio::test(start_paused = true)]
async fn an_open_without_a_path_has_the_whole_wait_and_no_line() {
    let (attempt, log) = logged(attempt(ms(1_000), None, ms(60_000))).await;
    assert_eq!(
        attempt.open,
        Err("waiting for DC pool to open: deadline has elapsed".into())
    );
    let took = attempt.took.as_secs();
    assert!((30..32).contains(&took), "{:?}", attempt.took);
    assert!(gave_up(&log).is_empty(), "{log}");
}

/// #5459 — a slow network is not cut: a round trip of 600 ms, and the first
/// packet of data lost, for which SCTP waits 3 s. The limit is the real one.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_open_is_up_within_the_first_attempts_limit() {
    let link = Arc::new(Link::new(ms(600), Lose::FirstData).await.unwrap());
    let (attempt, log) = logged(attempt(after_failures(0), Some(link.clone()), ms(40_000))).await;
    assert_eq!(attempt.open, Ok(()), "{log}");
    assert!(link.lost() > 0, "the packet was lost");
    assert!(attempt.took > ms(4_000), "slow: {:?}", attempt.took);
    assert!(gave_up(&log).is_empty(), "{log}");
}

/// #5459 — the clock of the second limit is a real peer's: it starts when ICE
/// connects, there is none while the path is lost, and it starts anew when the
/// path is back. ICE calls a path lost after 5 s without a packet.
#[tokio::test(flavor = "multi_thread")]
async fn a_peers_clock_stops_with_its_path_and_starts_anew() {
    async fn becomes(ice: &mut watch::Receiver<Option<Instant>>, up: bool) -> Option<Instant> {
        tokio::time::timeout(ms(20_000), ice.wait_for(|since| since.is_some() == up))
            .await
            .unwrap_or_else(|_| panic!("ICE does not say up = {up} within 20 s"))
            .map(|since| *since)
            .expect("the peer lives")
    }
    let link = Arc::new(Link::new(ms(2), Lose::Nothing).await.unwrap());
    let (to_exit, from_client) = mpsc::unbounded_channel();
    let (say, mut answers) = mpsc::unbounded_channel();
    let exit = tokio::spawn(an_exit(
        from_client,
        say,
        Some(link.clone()),
        Seen::default(),
    ));

    let client = Arc::new(TunnelPeer::new(vec![]).await.expect("the client's peer"));
    let mut ice = client.watch_ice();
    assert_eq!(*ice.borrow(), None, "no path yet");
    let session_id = ObjectId::new();
    let (found, mut candidates) = mpsc::unbounded_channel();
    client.on_local_ice_candidate(move |c| {
        if let Some(init) = c.and_then(|c| c.to_json().ok()) {
            let _ = found.send(serde_json::to_value(init).expect("as JSON"));
        }
        Box::pin(async {})
    });
    let offer = client.create_offer().await.expect("the offer");
    let sdp = offer.sdp;
    to_exit
        .send(ClientMsg::TunnelSdpOffer { session_id, sdp })
        .expect("the exit listens");
    // Behind the offer: ahead of it, the exit has no peer to add one to.
    let theirs = client.clone();
    let talk = tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(candidate) = candidates.recv() => {
                    let _ = to_exit.send(ClientMsg::TunnelIce { session_id, candidate });
                }
                Some(answer) = answers.recv() => match answer {
                    ServerMsg::TunnelSdpAnswer { sdp, .. } => {
                        theirs.accept_answer(&sdp).await.expect("the answer");
                    }
                    ServerMsg::TunnelIce { candidate, .. } => {
                        let init = serde_json::from_value(candidate).expect("a candidate");
                        theirs.add_remote_ice_candidate(init).await.expect("added");
                    }
                    _ => {}
                },
                else => return,
            }
        }
    });

    let first = becomes(&mut ice, true).await;
    link.cut(true);
    becomes(&mut ice, false).await;
    link.cut(false);
    let again = becomes(&mut ice, true).await;
    assert!(again > first, "from zero: {first:?}, then {again:?}");
    talk.abort();
    exit.abort();
}
