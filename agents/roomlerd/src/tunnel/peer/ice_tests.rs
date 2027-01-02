// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5578 — the exit's peer with the session's ICE servers: what it offers, that
//! its answer waits for none of them, that a session comes up by the exit's
//! relay alone, that an exit without a list comes up as before, that a list the
//! library refuses costs the list and not the session, how many places one
//! session can hold, that a close leaves no port and no place at the relay, and
//! that the relay account's password stands in no line.
//!
//! The server of every cell is one in-process STUN and TURN server on loopback,
//! which counts what it gives out. All binds are loopback (#4500).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use roomler_ai_remote_control::turn_url::{VariantCaps, expand_turn_url};
use serde_json::Value;
use tunnel_core::transport::lossy_link::{Link, Lose, address};
use tunnel_core::transport::webrtc_dc::TunnelPeer as CoreTunnelPeer;
use webrtc::ice_transport::ice_gathering_state::RTCIceGatheringState;
use webrtc::turn;
use webrtc::util::Conn;

use super::*;

const USER: &str = "1700000600:a-session";
const PASSWORD: &str = "a-password";

/// The one account the cells' relay knows.
struct Auth;

impl turn::auth::AuthHandler for Auth {
    fn auth_handle(
        &self,
        _username: &str,
        realm: &str,
        _src: SocketAddr,
    ) -> Result<Vec<u8>, turn::Error> {
        Ok(turn::auth::generate_auth_key(USER, realm, PASSWORD))
    }
}

/// Gives places out on loopback, each after `delay`, and counts them.
struct Places {
    delay: Duration,
    given: Arc<AtomicU32>,
}

#[async_trait::async_trait]
impl turn::relay::RelayAddressGenerator for Places {
    fn validate(&self) -> Result<(), turn::Error> {
        Ok(())
    }

    async fn allocate_conn(
        &self,
        _use_ipv4: bool,
        _requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        tokio::time::sleep(self.delay).await;
        let conn = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let at = conn.local_addr()?;
        self.given.fetch_add(1, Ordering::SeqCst);
        Ok((Arc::new(conn), at))
    }
}

/// The STUN and TURN server of a cell.
struct Relay {
    server: turn::server::Server,
    at: SocketAddr,
    given: Arc<AtomicU32>,
}

impl Relay {
    async fn new(delay: Duration) -> Self {
        let conn = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("the relay's socket");
        let at = conn.local_addr().expect("its address");
        let given = Arc::new(AtomicU32::new(0));
        let server = turn::server::Server::new(turn::server::config::ServerConfig {
            realm: "roomler.test".to_owned(),
            auth_handler: Arc::new(Auth),
            conn_configs: vec![turn::server::config::ConnConfig {
                conn: Arc::new(conn),
                relay_addr_generator: Box::new(Places {
                    delay,
                    given: Arc::clone(&given),
                }),
            }],
            channel_bind_timeout: Duration::from_secs(0),
            alloc_close_notify: None,
        })
        .await
        .expect("the relay");
        Self { server, at, given }
    }

    /// The places held at the relay now.
    async fn held(&self) -> usize {
        self.server
            .get_allocations_info(None)
            .await
            .expect("the relay answers")
            .len()
    }

    /// Whether the relay holds no place, asked for up to 5 s.
    async fn lets_go(&self) -> bool {
        within(Duration::from_secs(5), async || self.held().await == 0).await
    }
}

/// Whether `ask` says yes within `limit`, asked every 20 ms.
async fn within(limit: Duration, mut ask: impl AsyncFnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    loop {
        if ask().await {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The list as the server makes it: a STUN server with no account, and a relay
/// with one.
fn list(at: SocketAddr) -> Vec<IceServer> {
    list_of(at, vec![format!("turn:{at}?transport=udp")])
}

fn list_of(at: SocketAddr, relays: Vec<String>) -> Vec<IceServer> {
    vec![
        IceServer {
            urls: vec![format!("stun:{at}")],
            username: None,
            credential: None,
        },
        IceServer {
            urls: relays,
            username: Some(USER.into()),
            credential: Some(PASSWORD.into()),
        },
    ]
}

/// An exit that took a client's offer, and what it says.
struct Exit {
    session_id: ObjectId,
    peer: AgentTunnelPeer,
    client: CoreTunnelPeer,
    /// The client's own candidates, as it finds them.
    clients: mpsc::UnboundedReceiver<Value>,
    said: mpsc::Receiver<ClientMsg>,
    /// How long the offer took the exit, its answer said.
    took: Duration,
    _reap: mpsc::Receiver<TunnelReap>,
}

/// The exit's answer to a client that has no ICE server itself.
async fn exit_with(ice_servers: Vec<IceServer>) -> Result<Exit, PeerError> {
    exit_between(Vec::new(), ice_servers).await
}

/// The exit's answer to a client that gathers with `clients`.
async fn exit_between(
    clients: Vec<IceServer>,
    ice_servers: Vec<IceServer>,
) -> Result<Exit, PeerError> {
    let session_id = ObjectId::new();
    let clients = clients
        .into_iter()
        .map(|s| RTCIceServer {
            urls: s.urls,
            username: s.username.unwrap_or_default(),
            credential: s.credential.unwrap_or_default(),
        })
        .collect();
    let client = CoreTunnelPeer::new_with(clients, Gather::LoopbackOnly).await?;
    let (found, clients) = mpsc::unbounded_channel();
    client.on_local_ice_candidate(move |c| {
        if let Some(Ok(init)) = c.map(|c| c.to_json()) {
            let _ = found.send(serde_json::to_value(init).expect("a candidate"));
        }
        Box::pin(async {})
    });
    let offer = client.create_offer().await?;
    let (say, said) = mpsc::channel(64);
    let (reap, _reap) = mpsc::channel(reap::TUNNEL_REAP_CAP);
    let from = Instant::now();
    let (peer, _) = AgentTunnelPeer::accept_offer(
        session_id,
        &offer.sdp,
        ice_servers,
        say,
        reap,
        Gather::LoopbackOnly,
    )
    .await?;
    Ok(Exit {
        session_id,
        peer,
        client,
        clients,
        said,
        took: from.elapsed(),
        _reap,
    })
}

/// One candidate the exit offered: what it is, where it is, and the exit's own
/// port behind it.
#[derive(Debug)]
struct Offered {
    kind: String,
    at: SocketAddr,
    own_port: u16,
    json: Value,
}

fn offered(json: Value) -> Offered {
    let line = json["candidate"].as_str().expect("a line").to_owned();
    let after = |word: &str| {
        let mut words = line.split_whitespace();
        words.find(|w| *w == word).and(words.next())
    };
    let at = address(&json).unwrap_or_else(|| panic!("an address in {line}"));
    Offered {
        kind: after("typ").expect("a kind").to_owned(),
        at,
        own_port: after("rport").map_or(at.port(), |p| p.parse().expect("a port")),
        json,
    }
}

impl Exit {
    /// The client takes the exit's answer, which goes first.
    async fn answered(&mut self) {
        let answer = match self.said.recv().await.expect("the exit answers") {
            ClientMsg::TunnelSdpAnswer { sdp, .. } => sdp,
            other => panic!("the answer goes first: {other:?}"),
        };
        self.client.accept_answer(&answer).await.unwrap();
    }

    /// The client's candidates so far go to the exit, each as `how` says.
    async fn hears_the_client(&mut self, how: impl Fn(&Value) -> Option<Value>) {
        let wait = Duration::from_secs(1);
        while let Ok(Some(c)) = tokio::time::timeout(wait, self.clients.recv()).await {
            if let Some(c) = how(&c) {
                self.peer.add_remote_ice(c).await.unwrap();
            }
        }
    }

    /// The next candidate the exit says within `limit`. Its answer is skipped.
    async fn candidate(&mut self, limit: Duration) -> Option<Offered> {
        tokio::time::timeout(limit, async {
            loop {
                match self.said.recv().await? {
                    ClientMsg::TunnelIce {
                        session_id,
                        candidate,
                    } => {
                        assert_eq!(session_id, self.session_id);
                        return Some(offered(candidate));
                    }
                    ClientMsg::TunnelSdpAnswer { .. } => {}
                    other => panic!("neither an answer nor a candidate: {other:?}"),
                }
            }
        })
        .await
        .ok()?
    }

    fn gathering(&self) -> RTCIceGatheringState {
        self.peer.peer.peer_connection().ice_gathering_state()
    }

    /// Every candidate of the exit, once it has asked all its servers.
    async fn all(&mut self) -> Vec<Offered> {
        let mut all = Vec::new();
        let done = within(Duration::from_secs(15), async || {
            self.gathering() == RTCIceGatheringState::Complete
        });
        assert!(done.await, "the exit asked its servers to the end");
        while let Some(c) = self.candidate(Duration::from_millis(300)).await {
            all.push(c);
        }
        all
    }

    async fn close(&self) {
        self.peer.close().await;
        self.client.close().await;
    }
}

/// The kinds of `all`, each once.
fn kinds(all: &[Offered]) -> Vec<&str> {
    let mut kinds: Vec<&str> = all.iter().map(|c| c.kind.as_str()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
}

/// The exit offers what its servers give it: beside its own addresses the one
/// the STUN server sees it at, and a place at the relay, which holds that one
/// place for it.
#[tokio::test(flavor = "multi_thread")]
async fn the_exit_offers_its_own_its_public_and_its_relays_address() {
    let relay = Relay::new(Duration::ZERO).await;
    let mut exit = exit_with(list(relay.at)).await.expect("an exit");
    let all = exit.all().await;
    assert_eq!(kinds(&all), ["host", "relay", "srflx"], "{all:#?}");
    let given = all.iter().find(|c| c.kind == "relay").expect("a relay");
    assert_ne!(given.at.port(), given.own_port, "a place at the relay");
    assert_eq!(relay.held().await, 1);
    exit.close().await;
}

/// The relay takes the packet and never answers. The exit's answer waits for
/// nothing of it, and its own address follows at once, while it still asks.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_and_the_exits_own_address_wait_for_no_server() {
    let silent = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mut exit = exit_with(list(silent.local_addr().unwrap()))
        .await
        .expect("an exit");
    assert!(exit.took < Duration::from_secs(1), "took {:?}", exit.took);
    let first = exit.candidate(Duration::from_secs(1)).await;
    assert_eq!(first.expect("an address").kind, "host");
    let mut asked = [0u8; 1500];
    tokio::time::timeout(Duration::from_secs(1), silent.recv_from(&mut asked))
        .await
        .expect("the servers are asked")
        .unwrap();
    assert_eq!(exit.gathering(), RTCIceGatheringState::Gathering);
    exit.close().await;
}

/// The library refuses a whole peer for one entry it cannot read. The exit then
/// goes on without the list: it answers, offers its own addresses, and says so
/// in one line, which names no account.
#[tokio::test]
async fn a_list_the_library_refuses_costs_the_list_and_not_the_session() {
    let relay = Relay::new(Duration::ZERO).await;
    let no_account = IceServer {
        username: None,
        ..list(relay.at).remove(1)
    };
    let no_url = IceServer {
        urls: vec!["relay.example".into()],
        ..list(relay.at).remove(1)
    };
    for entry in [no_account, no_url] {
        let mut refused = list(relay.at);
        refused.push(entry);
        let log = roomler_log_capture::Captured::default();
        let lines = roomler_log_capture::fmt(log.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let mut exit = roomler_log_capture::with_default_async(lines, exit_with(refused))
            .await
            .expect("a refused list ends no session");
        let all = exit.all().await;
        assert_eq!(kinds(&all), ["host"], "{all:#?}");
        let said = log.text();
        let line = "the session's ICE servers were refused";
        assert_eq!(said.matches(line).count(), 1, "{said}");
        assert!(said.contains("listed=3"), "{said}");
        assert!(!said.contains(PASSWORD) && !said.contains(USER), "{said}");
        exit.close().await;
    }
    assert_eq!(relay.given.load(Ordering::SeqCst), 0);
}

/// What an exit does that got no list (an older server, no policy, a repeated
/// offer): it offers its own addresses and nothing else, and the session comes
/// up on them as it always did.
#[tokio::test(flavor = "multi_thread")]
async fn an_exit_without_a_list_comes_up_on_its_own_addresses() {
    let mut exit = exit_with(Vec::new()).await.expect("an exit");
    exit.answered().await;
    let all = exit.all().await;
    assert_eq!(kinds(&all), ["host"], "{all:#?}");
    for c in all {
        let init = serde_json::from_value(c.json).unwrap();
        exit.client.add_remote_ice_candidate(init).await.unwrap();
    }
    exit.hears_the_client(|c| Some(c.clone())).await;
    assert!(exit.peer.wait_pool_ready(Duration::from_secs(10)).await);
    exit.close().await;
}

/// How many places one session can hold: the server's list names six roads to
/// one relay, and the library takes four of them, two by UDP and two by TLS. So
/// four an end and eight a session, where the relay answers on every one. This
/// relay gives the UDP ones out and counts the TLS ones, which find nobody
/// behind the connection. Nothing in this transport asks a second time: a
/// session makes one offer.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_asks_for_at_most_four_places_at_each_end() {
    let (relay, tls) = loop {
        let relay = Relay::new(Duration::ZERO).await;
        if let Ok(tls) = tokio::net::TcpListener::bind(relay.at).await {
            break (relay, tls);
        }
    };
    let by_tls = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&by_tls);
    let door = tokio::spawn(async move {
        while let Ok((road, _)) = tls.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(road);
        }
    });
    let here = format!(":{}?", relay.at.port());
    let roads: Vec<String> =
        expand_turn_url(&format!("turn:{}", relay.at), &VariantCaps::default())
            .into_iter()
            .map(|url| url.replace(":443?", &here).replace(":5349?", &here))
            .collect();
    assert_eq!(roads.len(), 6, "{roads:?}");
    let full = || list_of(relay.at, roads.clone());

    for (clients, ends) in [(Vec::new(), 1), (full(), 2)] {
        by_tls.store(0, Ordering::SeqCst);
        let mut exit = exit_between(clients, full()).await.expect("an exit");
        exit.all().await;
        let client = exit.client.peer_connection();
        let done = within(Duration::from_secs(15), async || {
            client.ice_gathering_state() == RTCIceGatheringState::Complete
        });
        assert!(done.await, "the client asked its servers to the end");
        assert_eq!(relay.held().await, 2 * ends, "by UDP, {ends} end(s)");
        assert_eq!(by_tls.load(Ordering::SeqCst), 2 * ends as u32, "by TLS");
        exit.close().await;
        assert!(relay.lets_go().await, "{} places held", relay.held().await);
    }
    door.abort();
}

/// No address of the exit's own reaches the client, and no address of the
/// client's the exit: each gets the link's in place of the other's, and the one
/// candidate of the exit that is handed on is its relay's. The session comes up
/// through it. The client settles for a relay after 2 s.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_comes_up_by_the_exits_relay_alone() {
    let relay = Relay::new(Duration::ZERO).await;
    let link = Arc::new(Link::new(Duration::ZERO, Lose::Nothing).await.unwrap());
    let mut exit = exit_with(list(relay.at)).await.expect("an exit");
    let from = Instant::now();

    exit.answered().await;
    while let Some(c) = exit.candidate(Duration::from_secs(5)).await {
        if c.kind != "relay" {
            continue;
        }
        let swapped = link.for_client(&c.json).expect("the relay's address");
        let init = serde_json::from_value(swapped).unwrap();
        exit.client.add_remote_ice_candidate(init).await.unwrap();
        break;
    }
    exit.hears_the_client(|c| link.for_exit(c)).await;

    let up = exit.peer.wait_pool_ready(Duration::from_secs(10)).await;
    assert!(up, "not up {:?} after the answer", from.elapsed());
    assert_eq!(relay.held().await, 1);
    exit.close().await;
    assert!(relay.lets_go().await, "{} places held", relay.held().await);
}

/// Those of `ports` that cannot be bound on loopback within `limit`.
async fn still_bound(mut ports: Vec<(String, u16)>, limit: Duration) -> Vec<(String, u16)> {
    within(limit, async || {
        ports.retain(|(_, port)| std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, *port)).is_err());
        ports.is_empty()
    })
    .await;
    ports
}

/// A close once the exit has all its addresses: the relay lets its place go at
/// once, and every port can be bound again, the ones the servers were asked from
/// too. The one behind the place is the last: the library says for 6 s, seven
/// times, that it gives the place back, and hears no answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_exit_holds_no_port_and_no_place() {
    let relay = Relay::new(Duration::ZERO).await;
    let mut exit = exit_with(list(relay.at)).await.expect("an exit");
    let all = exit.all().await;
    assert_eq!(kinds(&all), ["host", "relay", "srflx"], "{all:#?}");
    let ports: Vec<(String, u16)> = all
        .into_iter()
        .filter(|c| c.at.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST))
        .map(|c| (c.kind, c.own_port))
        .collect();
    let bound = still_bound(ports.clone(), Duration::ZERO).await;
    assert_eq!(bound, ports, "the exit holds its ports while it is open");
    assert_eq!(relay.held().await, 1);
    exit.close().await;
    // The daemon's table has let the peer go by then.
    drop(exit);
    assert!(relay.lets_go().await, "{} places held", relay.held().await);
    let bound = still_bound(ports, Duration::from_secs(12)).await;
    assert!(bound.is_empty(), "still bound: {bound:?}");
}

/// A close while the relay is still being asked: the place it gives after the
/// close is let go too.
#[tokio::test(flavor = "multi_thread")]
async fn an_exit_closed_while_it_asks_holds_no_place_it_gets_later() {
    let relay = Relay::new(Duration::from_millis(400)).await;
    let exit = exit_with(list(relay.at)).await.expect("an exit");
    exit.peer.close().await;
    assert_eq!(relay.given.load(Ordering::SeqCst), 0, "closed before it");
    let given = within(Duration::from_secs(5), async || {
        relay.given.load(Ordering::SeqCst) > 0
    });
    assert!(given.await, "the relay gave a place after the close");
    assert!(relay.lets_go().await, "{} places held", relay.held().await);
    exit.client.close().await;
}

/// What the library says of the relays' accounts, from any cell's tasks.
struct Library(StdMutex<Vec<String>>);

static LIBRARY: Library = Library(StdMutex::new(Vec::new()));

impl Library {
    fn said(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl log::Log for Library {
    fn enabled(&self, of: &log::Metadata<'_>) -> bool {
        let of = of.target();
        ["webrtc::", "webrtc_ice::", "turn::", "stun::"]
            .iter()
            .any(|crate_| of.starts_with(crate_))
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = record.args().to_string();
        if line.contains(PASSWORD) || line.contains(UNKNOWN) {
            let mut said = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            said.push(line);
        }
    }

    fn flush(&self) {}
}

/// The library speaks at every level while this lives.
struct Loud(log::LevelFilter);

impl Loud {
    fn new() -> Self {
        let before = log::max_level();
        log::set_max_level(log::LevelFilter::Trace);
        Self(before)
    }
}

impl Drop for Loud {
    fn drop(&mut self) {
        log::set_max_level(self.0);
    }
}

/// An account that the cells' relay refuses.
const UNKNOWN: &str = "1700000600:an-unknown-session";

/// The account's password stands in no line of the exit or of the library, at
/// any level: not where the relay gives a place, not where it refuses the
/// account, and not where the library refuses the list. The library names the
/// account where a relay refuses it, which is how this cell knows that it hears
/// the library.
#[tokio::test]
async fn no_line_at_any_level_holds_the_accounts_password() {
    // Refused where another test of this process installed a subscriber. That
    // one hands the library's lines on to the subscriber of this thread.
    let _ = log::set_logger(&LIBRARY);
    let _loud = Loud::new();
    let own = roomler_log_capture::Captured::default();
    let lines = roomler_log_capture::fmt(own.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _lines = roomler_log_capture::set_default(lines);

    let relay = Relay::new(Duration::ZERO).await;
    let mut unknown = list(relay.at);
    unknown[1].username = Some(UNKNOWN.into());
    unknown[1].credential = Some(format!("not-{PASSWORD}"));
    let mut refused = list(relay.at);
    refused[1].urls = vec!["relay.example".into()];
    for (servers, offers) in [
        (list(relay.at), vec!["host", "relay", "srflx"]),
        (unknown, vec!["host", "srflx"]),
        (refused, vec!["host"]),
    ] {
        let mut exit = exit_with(servers).await.expect("an exit");
        let all = exit.all().await;
        assert_eq!(kinds(&all), offers, "{all:#?}");
        exit.close().await;
    }

    let said = [vec![own.text()], LIBRARY.said()].concat().join("\n");
    let refused = |line: &str| line.contains("TURN allocate failed") && line.contains(UNKNOWN);
    assert!(said.lines().any(refused), "the library is heard: {said}");
    assert!(said.contains("ICE servers were refused"), "{said}");
    let told: Vec<&str> = said.lines().filter(|l| l.contains(PASSWORD)).collect();
    assert!(told.is_empty(), "{told:#?}");
}
