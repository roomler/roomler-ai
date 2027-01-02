// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5578 — the exit's peer with the session's ICE servers: what it asks each of
//! them for, what it offers, that its answer waits for none of them, that a
//! session comes up by the exit's relay alone, that an exit without a list comes
//! up as before, that a list the library refuses costs the list and not the
//! session, how many places one session can hold, that the exit asks no server
//! where a path works without one, and when it asks them where none does, that a
//! close leaves no port and no place at the relay, and that the relay account's
//! password stands in no line.
//!
//! The server of every cell is one in-process STUN and TURN server on loopback,
//! which answers over UDP and over TLS at one port and counts what it gives out.
//! All binds are loopback (#4500). The library reads the roots it trusts once a
//! process, so a cell that asks for a relay over TLS runs in a process of its
//! own ([`trusting`]).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use roomler_ai_remote_control::turn_url::{VariantCaps, expand_turn_url};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::{TlsAcceptor, rustls};
use tunnel_core::transport::lossy_link::{Link, Lose, address};
use tunnel_core::transport::webrtc_dc::{EXIT_SERVER_WAITS, TunnelPeer as CoreTunnelPeer};
use webrtc::ice_transport::ice_gathering_state::RTCIceGatheringState;
use webrtc::turn;
use webrtc::util::Conn;

use super::*;

const USER: &str = "1700000600:a-session";
const PASSWORD: &str = "a-password";

/// Set in a cell's own process: the folder with its relay's certificate.
const CERTIFICATE: &str = "ROOMLER_TEST_RELAY_CERTIFICATE";

/// Runs the cell `name` in a process of its own, where the library trusts the
/// certificate that the cell's relay shows.
fn trusting(name: &str, cell: impl Future<Output = ()>) {
    if std::env::var_os(CERTIFICATE).is_some() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        return runtime.block_on(cell);
    }
    let folder = tempfile::tempdir().expect("a folder");
    let at = |file: &str| folder.path().join(file);
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca.self_signed(&ca_key).unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    std::fs::write(at("ca.pem"), ca.pem()).unwrap();
    std::fs::write(at("cert.pem"), cert.pem()).unwrap();
    std::fs::write(at("key.pem"), key.serialize_pem()).unwrap();

    let module = module_path!();
    let module = module.split_once("::").map_or(module, |(_, rest)| rest);
    let ran = std::process::Command::new(std::env::current_exe().unwrap())
        .args([&format!("{module}::{name}"), "--exact", "--nocapture"])
        .env(CERTIFICATE, folder.path())
        .env("SSL_CERT_FILE", at("ca.pem"))
        .env_remove("SSL_CERT_DIR")
        .output()
        .expect("the cell's own process");
    let said = String::from_utf8_lossy(&ran.stdout);
    let passed = ran.status.success() && said.contains("1 passed");
    assert!(passed, "{said}\n{}", String::from_utf8_lossy(&ran.stderr));
}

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
        Ok((Arc::new(Socket::new(conn)), at))
    }
}

/// An address that a place at the relay alone reaches: what is at a port of it is
/// at that port of loopback. A socket on loopback cannot send there.
const BEYOND: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 9);

/// A socket of the relay's. It counts the STUN questions that come in, and keeps
/// the ports it sent to at [`BEYOND`].
struct Socket {
    conn: UdpSocket,
    asked: Arc<AtomicU32>,
    beyond: StdMutex<Vec<u16>>,
}

impl Socket {
    fn new(conn: UdpSocket) -> Self {
        Self {
            conn,
            asked: Arc::default(),
            beyond: StdMutex::default(),
        }
    }
}

type Done<T> = Result<T, webrtc::util::Error>;

#[async_trait::async_trait]
impl Conn for Socket {
    async fn connect(&self, addr: SocketAddr) -> Done<()> {
        Ok(self.conn.connect(addr).await?)
    }

    async fn recv(&self, buf: &mut [u8]) -> Done<usize> {
        Ok(self.conn.recv(buf).await?)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> Done<(usize, SocketAddr)> {
        let (n, mut from) = self.conn.recv_from(buf).await?;
        // A binding request, which asks for the address it comes from.
        if buf[..n].starts_with(&[0, 1]) {
            self.asked.fetch_add(1, Ordering::SeqCst);
        }
        if self.beyond.lock().unwrap().contains(&from.port()) {
            from.set_ip(BEYOND.into());
        }
        Ok((n, from))
    }

    async fn send(&self, buf: &[u8]) -> Done<usize> {
        Ok(self.conn.send(buf).await?)
    }

    async fn send_to(&self, buf: &[u8], mut to: SocketAddr) -> Done<usize> {
        if to.ip() == BEYOND {
            self.beyond.lock().unwrap().push(to.port());
            to.set_ip(Ipv4Addr::LOCALHOST.into());
        }
        Ok(self.conn.send_to(buf, to).await?)
    }

    fn local_addr(&self) -> Done<SocketAddr> {
        Ok(self.conn.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> Done<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// The STUN and TURN server of a cell.
struct Relay {
    server: turn::server::Server,
    at: SocketAddr,
    given: Arc<AtomicU32>,
    /// How often it was asked for a public address.
    asked: Arc<AtomicU32>,
    /// The streams over TLS that are open now.
    streams: Arc<AtomicU32>,
    door: tokio::task::JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.door.abort();
    }
}

/// Carries the messages of one stream over TLS to the relay, each as a datagram,
/// and the relay's back, until one side ends it.
async fn carry(tcp: TcpStream, tls: TlsAcceptor, relay: SocketAddr) -> std::io::Result<()> {
    let (mut from, mut to) = tokio::io::split(tls.accept(tcp).await?);
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    udp.connect(relay).await?;
    let up = async {
        let mut message = vec![0u8; 4];
        loop {
            message.resize(4, 0);
            from.read_exact(&mut message).await?;
            // A STUN message, or the data of a channel, which a stream pads.
            let head = if message[0] >> 6 == 0 { 20 } else { 4 };
            let whole = head + usize::from(u16::from_be_bytes([message[2], message[3]]));
            message.resize(whole.next_multiple_of(4), 0);
            from.read_exact(&mut message[4..]).await?;
            udp.send(&message[..whole]).await?;
        }
    };
    let down = async {
        let mut message = vec![0u8; 2048];
        loop {
            let n = udp.recv(&mut message).await?;
            let padded = n.next_multiple_of(4);
            message[n..padded].fill(0);
            to.write_all(&message[..padded]).await?;
            to.flush().await?;
        }
    };
    tokio::select! {
        ended = up => ended,
        ended = down => ended,
    }
}

/// The relay's door for streams over TLS. Without a certificate it is shut: each
/// stream is counted and dropped.
async fn door(tcp: TcpListener, tls: Option<TlsAcceptor>, streams: Arc<AtomicU32>) {
    let relay = tcp.local_addr().expect("its address");
    while let Ok((stream, _)) = tcp.accept().await {
        let Some(tls) = tls.clone() else { continue };
        let streams = Arc::clone(&streams);
        streams.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let _ = carry(stream, tls, relay).await;
            streams.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// The certificate that this process was given for its relay.
fn certificate() -> Option<TlsAcceptor> {
    let folder = std::env::var_os(CERTIFICATE)?;
    let at = |file: &str| Path::new(&folder).join(file);
    let cert = CertificateDer::from_pem_file(at("cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(at("key.pem")).unwrap();
    let ring = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(ring)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    Some(TlsAcceptor::from(Arc::new(config)))
}

impl Relay {
    async fn new(delay: Duration) -> Self {
        // One port for both, as a relay has: another try where the other
        // protocol's is taken.
        let (conn, tcp) = loop {
            let conn = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("the relay's socket");
            let at = conn.local_addr().expect("its address");
            if let Ok(tcp) = TcpListener::bind(at).await {
                break (conn, tcp);
            }
        };
        let at = conn.local_addr().expect("its address");
        let streams = Arc::new(AtomicU32::new(0));
        let door = tokio::spawn(door(tcp, certificate(), Arc::clone(&streams)));
        let given = Arc::new(AtomicU32::new(0));
        let conn = Socket::new(conn);
        let asked = Arc::clone(&conn.asked);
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
        Self {
            server,
            at,
            given,
            asked,
            streams,
            door,
        }
    }

    /// The places held at the relay now.
    async fn held(&self) -> usize {
        self.server
            .get_allocations_info(None)
            .await
            .expect("the relay answers")
            .len()
    }

    /// Asserts that nobody asked it for anything.
    fn was_not_asked(&self) {
        assert_eq!(self.asked.load(Ordering::SeqCst), 0, "public addresses");
        assert_eq!(self.streams.load(Ordering::SeqCst), 0, "streams over TLS");
        assert_eq!(self.given.load(Ordering::SeqCst), 0, "places given");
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
/// with one, over TLS.
fn list(at: SocketAddr) -> Vec<IceServer> {
    list_of(at, vec![format!("turns:{at}?transport=tcp")])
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
    exit_for(Client::new(clients).await?, ice_servers).await
}

/// A client that made its offer, and its candidates as it finds them.
struct Client {
    peer: CoreTunnelPeer,
    offer: String,
    found: mpsc::UnboundedReceiver<Value>,
}

impl Client {
    async fn new(servers: Vec<IceServer>) -> Result<Self, PeerError> {
        let servers = servers
            .into_iter()
            .map(|s| RTCIceServer {
                urls: s.urls,
                username: s.username.unwrap_or_default(),
                credential: s.credential.unwrap_or_default(),
            })
            .collect();
        let peer = CoreTunnelPeer::new_with(servers, Gather::LoopbackOnly).await?;
        let (say, found) = mpsc::unbounded_channel();
        peer.on_local_ice_candidate(move |c| {
            if let Some(Ok(init)) = c.map(|c| c.to_json()) {
                let _ = say.send(serde_json::to_value(init).expect("a candidate"));
            }
            Box::pin(async {})
        });
        let offer = peer.create_offer().await?.sdp;
        Ok(Self { peer, offer, found })
    }
}

/// Waits until `client` has asked all its servers.
async fn has_all(client: &CoreTunnelPeer) {
    let client = client.peer_connection();
    let done = within(Duration::from_secs(15), async || {
        client.ice_gathering_state() == RTCIceGatheringState::Complete
    });
    assert!(done.await, "the client asked its servers to the end");
}

/// The exit's answer to `client`.
async fn exit_for(client: Client, ice_servers: Vec<IceServer>) -> Result<Exit, PeerError> {
    let session_id = ObjectId::new();
    let (say, said) = mpsc::channel(64);
    let (reap, _reap) = mpsc::channel(reap::TUNNEL_REAP_CAP);
    let from = Instant::now();
    let (peer, _) = AgentTunnelPeer::accept_offer(
        session_id,
        &client.offer,
        ice_servers,
        say,
        reap,
        Gather::LoopbackOnly,
    )
    .await?;
    Ok(Exit {
        session_id,
        peer,
        client: client.peer,
        clients: client.found,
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

    /// The first candidate of that kind that the exit says on IPv4's loopback.
    async fn on_loopback(&mut self, kind: &str) -> Offered {
        loop {
            let c = self.candidate(Duration::from_secs(5)).await.expect(kind);
            if c.kind == kind && c.at.is_ipv4() {
                return c;
            }
        }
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

    /// Waits until the client has asked all its servers too.
    async fn client_has_all(&self) {
        has_all(&self.client).await;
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
#[test]
fn the_exit_offers_its_own_its_public_and_its_relays_address() {
    trusting(
        "the_exit_offers_its_own_its_public_and_its_relays_address",
        async {
            let relay = Relay::new(Duration::ZERO).await;
            let mut exit = exit_with(list(relay.at)).await.expect("an exit");
            let all = exit.all().await;
            assert_eq!(kinds(&all), ["host", "relay", "srflx"], "{all:#?}");
            let given = all.iter().find(|c| c.kind == "relay").expect("a relay");
            assert_ne!(given.at.port(), given.own_port, "a place at the relay");
            assert_eq!(relay.held().await, 1);
            exit.close().await;
        },
    );
}

/// The relay takes the packet and never answers. The exit's answer waits for
/// nothing of it, and its own address follows at once. Where no path works by
/// then, it asks its STUN server after the first of its waits.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_and_the_exits_own_address_wait_for_no_server() {
    let silent = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let from = Instant::now();
    let mut exit = exit_with(list(silent.local_addr().unwrap()))
        .await
        .expect("an exit");
    assert!(exit.took < Duration::from_secs(1), "took {:?}", exit.took);
    let first = exit.candidate(Duration::from_secs(1)).await;
    assert_eq!(first.expect("an address").kind, "host");
    let mut asked = [0u8; 1500];
    tokio::time::timeout(Duration::from_secs(5), silent.recv_from(&mut asked))
        .await
        .expect("the STUN server is asked")
        .unwrap();
    let after = from.elapsed();
    assert!(after > EXIT_SERVER_WAITS.stun, "asked after {after:?}");
    assert!(after < EXIT_SERVER_WAITS.turn, "asked after {after:?}");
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
/// one relay. The client's end takes the four the library has, two over UDP and
/// two over TLS, and the exit the two over TLS. Nothing in this transport asks a
/// second time: a session makes one offer.
#[test]
fn a_session_holds_at_most_two_places_for_the_exit_and_four_for_the_client() {
    trusting(
        "a_session_holds_at_most_two_places_for_the_exit_and_four_for_the_client",
        async {
            for (client_asks, over_tls, held) in [(false, 2, 2), (true, 4, 6)] {
                // One of its own: a stream ends some seconds after its place.
                let relay = Relay::new(Duration::ZERO).await;
                let full = || list_of(relay.at, roads_to(relay.at));
                let clients = if client_asks { full() } else { Vec::new() };
                let mut exit = exit_between(clients, full()).await.expect("an exit");
                exit.all().await;
                exit.client_has_all().await;
                assert_eq!(relay.held().await, held, "places");
                assert_eq!(relay.streams.load(Ordering::SeqCst), over_tls, "over TLS");
                exit.close().await;
                assert!(relay.lets_go().await, "{} places held", relay.held().await);
            }
        },
    );
}

/// No address of the exit's own reaches the client, and no address of the
/// client's the exit: each gets the link's in place of the other's, and the one
/// candidate of the exit that is handed on is its relay's. The session comes up
/// through it. No check of the exit's is answered before, so it asks its relay,
/// after the wait and not sooner. The client settles for a relay after 2 s.
#[test]
fn a_session_comes_up_by_the_exits_relay_alone() {
    trusting("a_session_comes_up_by_the_exits_relay_alone", async {
        let relay = Relay::new(Duration::ZERO).await;
        let link = Arc::new(Link::new(Duration::ZERO, Lose::Nothing).await.unwrap());
        let mut exit = exit_with(list(relay.at)).await.expect("an exit");
        let from = Instant::now();

        exit.answered().await;
        while let Some(c) = exit.candidate(Duration::from_secs(5)).await {
            if c.kind != "relay" {
                continue;
            }
            let took = from.elapsed() + Duration::from_millis(100);
            assert!(took > EXIT_SERVER_WAITS.turn, "a place after {took:?}");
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
    });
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
/// once, every port can be bound again, the ones the servers were asked from
/// too, and the stream to the relay ends. That one is the last: the library says
/// for 6 s, seven times, that it gives the place back, and hears no answer.
#[test]
fn a_closed_exit_holds_no_port_and_no_place() {
    trusting("a_closed_exit_holds_no_port_and_no_place", async {
        let relay = Relay::new(Duration::ZERO).await;
        let mut exit = exit_with(list(relay.at)).await.expect("an exit");
        let all = exit.all().await;
        assert_eq!(kinds(&all), ["host", "relay", "srflx"], "{all:#?}");
        let ports: Vec<(String, u16)> = all
            .into_iter()
            .filter(|c| c.at.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) && c.kind != "relay")
            .map(|c| (c.kind, c.own_port))
            .collect();
        let bound = still_bound(ports.clone(), Duration::ZERO).await;
        assert_eq!(bound, ports, "the exit holds its ports while it is open");
        assert_eq!(relay.held().await, 1);
        assert_eq!(relay.streams.load(Ordering::SeqCst), 1);
        exit.close().await;
        // The daemon's table has let the peer go by then.
        drop(exit);
        assert!(relay.lets_go().await, "{} places held", relay.held().await);
        let bound = still_bound(ports, Duration::from_secs(12)).await;
        assert!(bound.is_empty(), "still bound: {bound:?}");
        let ended = within(Duration::from_secs(12), async || {
            relay.streams.load(Ordering::SeqCst) == 0
        });
        assert!(ended.await, "the stream to the relay is still open");
    });
}

/// A close while the relay is still being asked: the place it gives after the
/// close is let go too.
#[test]
fn an_exit_closed_while_it_asks_holds_no_place_it_gets_later() {
    trusting(
        "an_exit_closed_while_it_asks_holds_no_place_it_gets_later",
        async {
            let relay = Relay::new(Duration::from_secs(1)).await;
            let exit = exit_with(list(relay.at)).await.expect("an exit");
            let asks = within(Duration::from_secs(5), async || {
                relay.streams.load(Ordering::SeqCst) > 0
            });
            assert!(asks.await, "the exit asks its relay");
            exit.peer.close().await;
            assert_eq!(relay.given.load(Ordering::SeqCst), 0, "closed before it");
            let given = within(Duration::from_secs(5), async || {
                relay.given.load(Ordering::SeqCst) > 0
            });
            assert!(given.await, "the relay gave a place after the close");
            assert!(relay.lets_go().await, "{} places held", relay.held().await);
            exit.client.close().await;
        },
    );
}

/// A close inside the first wait: the exit never asks its servers, and it holds no
/// port.
#[test]
fn an_exit_closed_before_it_asks_its_servers_never_asks() {
    trusting(
        "an_exit_closed_before_it_asks_its_servers_never_asks",
        async {
            let relay = Relay::new(Duration::ZERO).await;
            let mut exit = exit_with(list(relay.at)).await.expect("an exit");
            let own = exit.on_loopback("host").await.own_port;
            exit.close().await;
            drop(exit);
            tokio::time::sleep(EXIT_SERVER_WAITS.turn).await;
            let own = vec![("host".to_owned(), own)];
            let bound = still_bound(own, Duration::from_secs(5)).await;
            assert!(bound.is_empty(), "still bound: {bound:?}");
            relay.was_not_asked();
        },
    );
}

/// No path works: the exit asks for its public address after the first wait, and
/// for a place after the second.
#[test]
fn an_exit_without_a_path_asks_for_its_public_address_first_and_for_a_place_later() {
    trusting(
        "an_exit_without_a_path_asks_for_its_public_address_first_and_for_a_place_later",
        async {
            let relay = Relay::new(Duration::ZERO).await;
            let from = Instant::now();
            let mut exit = exit_with(list(relay.at)).await.expect("an exit");
            let mut next = async |kind: &str| {
                loop {
                    let c = exit.candidate(Duration::from_secs(5)).await;
                    if c.expect("a candidate").kind == kind {
                        break from.elapsed();
                    }
                }
            };
            let public = next("srflx").await;
            assert_eq!(relay.streams.load(Ordering::SeqCst), 0, "asked over TLS");
            let place = next("relay").await;
            let waits = EXIT_SERVER_WAITS;
            assert!(waits.stun < public && public < waits.turn, "{public:?}");
            assert!(waits.turn < place, "{place:?}");
            exit.close().await;
        },
    );
}

/// The client hears of the exit's public address alone, and the exit nothing of
/// the client. The session comes up on it.
#[test]
fn a_session_comes_up_by_the_exits_public_address_alone() {
    trusting(
        "a_session_comes_up_by_the_exits_public_address_alone",
        async {
            let relay = Relay::new(Duration::ZERO).await;
            let mut exit = exit_with(list(relay.at)).await.expect("an exit");
            exit.answered().await;
            let public = exit.on_loopback("srflx").await;
            let init = serde_json::from_value(public.json).unwrap();
            exit.client.add_remote_ice_candidate(init).await.unwrap();
            assert!(exit.peer.wait_pool_ready(Duration::from_secs(10)).await);
            exit.close().await;
        },
    );
}

/// The ends reach each other on their own addresses: the exit asks no server, and
/// its gathering ends as soon as a check of its own was answered. The client
/// takes its place at once, as it always did.
#[test]
fn an_exit_with_a_path_asks_no_server_and_its_client_does_as_before() {
    trusting(
        "an_exit_with_a_path_asks_no_server_and_its_client_does_as_before",
        async {
            // One relay an end, to tell their questions apart.
            let relay = Relay::new(Duration::ZERO).await;
            let clients = Relay::new(Duration::ZERO).await;
            let from = Instant::now();
            let client = Client::new(list(clients.at)).await.expect("a client");
            has_all(&client.peer).await;
            assert_eq!(clients.held().await, 1, "the client's place");
            assert!(from.elapsed() < EXIT_SERVER_WAITS.turn, "the client waited");

            let mut exit = exit_for(client, list(relay.at)).await.expect("an exit");
            exit.answered().await;
            let host = exit.on_loopback("host").await;
            let init = serde_json::from_value(host.json).unwrap();
            exit.client.add_remote_ice_candidate(init).await.unwrap();
            let ended = within(Duration::from_secs(5), async || {
                exit.gathering() == RTCIceGatheringState::Complete
            });
            assert!(ended.await, "the exit still gathers");

            assert!(exit.peer.wait_pool_ready(Duration::from_secs(10)).await);
            tokio::time::sleep(EXIT_SERVER_WAITS.turn).await;
            relay.was_not_asked();
            exit.close().await;
        },
    );
}

/// The ends reach each other by the client's place alone: the client hears of the
/// exit at an address that only a place at the relay reaches, and the exit hears
/// of that place alone. The client chooses a relay after 2 s at the soonest, so no
/// path is chosen when the exit's gathering ends. But a check of the exit's was
/// answered, and it asks no server.
#[test]
fn an_exit_reached_by_the_clients_place_alone_asks_no_server() {
    trusting(
        "an_exit_reached_by_the_clients_place_alone_asks_no_server",
        async {
            let relay = Relay::new(Duration::ZERO).await;
            let clients = Relay::new(Duration::ZERO).await;
            let client = Client::new(list(clients.at)).await.expect("a client");
            has_all(&client.peer).await;
            let mut exit = exit_for(client, list(relay.at)).await.expect("an exit");
            exit.answered().await;
            let mut host = exit.on_loopback("host").await;
            let line = host.json["candidate"].as_str().expect("a line");
            let far = line.replace(&format!(" {} ", host.at.ip()), &format!(" {BEYOND} "));
            assert_ne!(far, line);
            host.json["candidate"] = far.into();
            let init = serde_json::from_value(host.json).unwrap();
            exit.client.add_remote_ice_candidate(init).await.unwrap();

            loop {
                let c = exit.clients.recv().await.expect("the client's place");
                if offered(c.clone()).kind == "relay" {
                    exit.peer.add_remote_ice(c).await.unwrap();
                    break;
                }
            }
            let ended = within(Duration::from_secs(5), async || {
                exit.gathering() == RTCIceGatheringState::Complete
            });
            assert!(ended.await, "the exit still gathers");
            let ready = exit.peer.wait_pool_ready(Duration::ZERO).await;
            assert!(!ready, "the client has chosen already");

            assert!(exit.peer.wait_pool_ready(Duration::from_secs(10)).await);
            relay.was_not_asked();
            exit.close().await;
        },
    );
}

/// What the library says of the relays' accounts and of a URL it cannot use,
/// from any cell's tasks.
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
        if [PASSWORD, UNKNOWN, NO_ROAD]
            .iter()
            .any(|of| line.contains(of))
        {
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

/// How the library's warning about a URL that it cannot use begins.
const NO_ROAD: &str = "Unable to handle URL in gather_candidates_relay ";

/// The six URLs that the server makes of one relay, each at `at`'s own port.
fn roads_to(at: SocketAddr) -> Vec<String> {
    let here = format!(":{}?", at.port());
    let roads: Vec<String> = expand_turn_url(&format!("turn:{at}"), &VariantCaps::default())
        .into_iter()
        .map(|url| url.replace(":443?", &here).replace(":5349?", &here))
        .collect();
    assert_eq!(roads.len(), 6, "{roads:?}");
    roads
}

/// What the exit asks of each URL that the server makes of one relay: its public
/// address over UDP, and a place over TLS alone. So it learns its public address
/// where the relay is the only server of the list, and it holds no place that it
/// got over UDP. The two URLs it leaves out are the two that the library itself,
/// asked with each URL alone, warns it cannot use.
#[test]
fn the_exit_asks_a_relay_for_its_public_address_and_for_a_place_over_tls() {
    trusting(
        "the_exit_asks_a_relay_for_its_public_address_and_for_a_place_over_tls",
        async {
            let _ = log::set_logger(&LIBRARY);
            let _loud = Loud::new();
            let own = roomler_log_capture::Captured::default();
            let lines = roomler_log_capture::fmt(own.clone())
                .with_max_level(tracing::Level::WARN)
                .finish();
            let _lines = roomler_log_capture::set_default(lines);
            let warned = |url: &str| {
                let said = [vec![own.text()], LIBRARY.said()].concat().join("\n");
                said.split(NO_ROAD)
                    .skip(1)
                    .any(|of| of.split_whitespace().next() == Some(url))
            };

            let relay = Relay::new(Duration::ZERO).await;
            let roads = roads_to(relay.at);
            let asked: Vec<Option<String>> = roads.iter().cloned().map(asked_by_the_exit).collect();
            let stun = Some(format!("stun:{}", relay.at));
            let tls = Some(format!("turns:{}?transport=tcp", relay.at));
            let expected = [stun.clone(), stun, None, tls.clone(), None, tls];
            assert_eq!(asked, expected, "of {roads:?}");
            for (url, asked) in [
                ("stun:stun.example:19302", "stun:stun.example:19302"),
                (
                    "turn:[2001:db8::1]:3478?transport=udp",
                    "stun:[2001:db8::1]:3478",
                ),
                ("turn:relay.example", "stun:relay.example"),
                ("relay.example", "relay.example"),
            ] {
                assert_eq!(asked_by_the_exit(url.into()).as_deref(), Some(asked));
            }

            // The exit first: the library has warned of no URL yet.
            let alone = || list_of(relay.at, roads.clone()).split_off(1);
            let mut exit = exit_with(alone()).await.expect("an exit");
            let all = exit.all().await;
            assert_eq!(kinds(&all), ["host", "relay", "srflx"], "{all:#?}");
            assert_eq!(relay.held().await, 2, "its places");
            assert_eq!(relay.streams.load(Ordering::SeqCst), 2, "each over TLS");
            let told: Vec<&String> = roads.iter().filter(|url| warned(url)).collect();
            assert!(told.is_empty(), "{told:?}");
            exit.close().await;

            for (url, asked) in roads.iter().zip(asked) {
                let alone = list_of(relay.at, vec![url.clone()]);
                let exit = exit_between(alone, Vec::new()).await.expect("an exit");
                exit.client_has_all().await;
                assert_eq!(asked.is_none(), warned(url), "the library on {url}");
                exit.close().await;
            }
        },
    );
}

/// A remote-desktop session's peer is no exit's: it asks its servers at once, for
/// its public address and for a place.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_desktop_peer_asks_its_servers_at_once() {
    let relay = Relay::new(Duration::ZERO).await;
    let viewer = CoreTunnelPeer::new_with(Vec::new(), Gather::LoopbackOnly)
        .await
        .expect("a viewer");
    let offer = viewer.create_offer().await.unwrap();
    let (say, _said) = mpsc::channel(64);
    let device = crate::peer::AgentPeer::new(
        ObjectId::new(),
        &list_of(relay.at, vec![format!("turn:{}?transport=udp", relay.at)]),
        say,
        crate::encode::EncoderPreference::Software,
        "h264".into(),
        "h264".into(),
        None,
        None,
        false,
        false,
        roomler_ai_remote_control::permissions::Permissions::VIEW,
        "a cell".into(),
        None,
        crate::rc_overlay::RcOverlay::default(),
        crate::rc_sessions::RcSessionRegistry::new(),
        mpsc::channel(1).0,
        crate::media_paths::MediaPaths::default(),
        None,
        Gather::LoopbackOnly,
    )
    .await
    .expect("a device");
    // A peer that waits would ask after the first wait, and have a place after
    // the second.
    let from = Instant::now();
    let rest = |wait: Duration| wait.saturating_sub(from.elapsed());
    device.handle_offer(offer.sdp).await.unwrap();
    let asked = within(rest(EXIT_SERVER_WAITS.stun), async || {
        relay.asked.load(Ordering::SeqCst) > 0
    });
    assert!(asked.await, "it waits with its question");
    let held = within(rest(EXIT_SERVER_WAITS.turn), async || {
        relay.held().await == 1
    });
    assert!(held.await, "it waits for its place");
    device.close().await;
    viewer.close().await;
}

/// An account that the cells' relay refuses.
const UNKNOWN: &str = "1700000600:an-unknown-session";

/// The account's password stands in no line of the exit or of the library, at
/// any level: not where the relay gives a place, not where it refuses the
/// account, and not where the library refuses the list. The library names the
/// account where a relay refuses it, which is how this cell knows that it hears
/// the library.
#[test]
fn no_line_at_any_level_holds_the_accounts_password() {
    trusting("no_line_at_any_level_holds_the_accounts_password", async {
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
    });
}
