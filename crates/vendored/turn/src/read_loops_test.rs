//! Roomler patch (#4964): the cells of turn's three receive loops, the
//! client's (`ClientInternal::listen`), the server's (`Server::read_loop`) and
//! an allocation's (`Allocation::packet_handler`).
//!
//! On Windows an unconnected UDP socket reports an ICMP port-unreachable that
//! an EARLIER datagram drew as WSAECONNRESET (10054) on its NEXT receive.
//! Upstream's loops ended on the first receive error of any kind: the client
//! then heard nothing more from its server, the server answered no one, and
//! the allocation relayed nothing. The Windows cells draw the port-unreachable
//! from a real socket on loopback, as #4964 measured it.
//!
//! Upstream's client loop also ended on the first datagram it could not
//! handle, on every platform; its cell sends three such datagrams.
//!
//! A conn that is not an OS UDP socket still ends the client's loop on a
//! receive error. The TURNS/TCP adapter is one, and its errors report the
//! connection, which every later receive would report again. The cell here
//! drives the client with a stand-in conn; the workspace's `tcp-turn-conn`
//! drives it over the real adapter (`a_reset_ends_the_turn_clients_read_loop`).

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::UdpSocket;
use tokio::time::{timeout, Instant};
use util::vnet::net::Net;
use util::Conn;

use crate::auth::{generate_auth_key, AuthHandler};
use crate::client::{Client, ClientConfig};
use crate::relay::relay_static::RelayAddressGeneratorStatic;
use crate::server::config::{ConnConfig, ServerConfig};
use crate::server::Server;
use crate::Error;

const REALM: &str = "roomler.test";
const USER: &str = "cell";
const PASS: &str = "cell-secret";

/// How long a cell waits for what should come.
const WAIT: Duration = Duration::from_secs(3);

/// How long a Windows cell lets the ICMP message come back, after the
/// datagram that draws it.
#[cfg(windows)]
const SETTLE: Duration = Duration::from_millis(300);

struct StaticAuth;

impl AuthHandler for StaticAuth {
    fn auth_handle(
        &self,
        _username: &str,
        realm: &str,
        _src_addr: SocketAddr,
    ) -> Result<Vec<u8>, Error> {
        Ok(generate_auth_key(USER, realm, PASS))
    }
}

/// A TURN server on its own loopback socket, whose allocations relay on
/// loopback sockets too.
async fn loopback_server() -> (Server, SocketAddr) {
    let conn = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = conn.local_addr().unwrap();
    let server = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn,
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                address: "127.0.0.1".to_owned(),
                net: Arc::new(Net::new(None)),
            }),
        }],
        realm: REALM.to_owned(),
        auth_handler: Arc::new(StaticAuth),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await
    .unwrap();
    (server, addr)
}

/// A client with a relay at a loopback server, and a peer on loopback that
/// the relay reaches both ways.
struct Relayed {
    _server: Server,
    client: Client,
    /// The client's own socket, which its loop reads.
    underlay: Arc<UdpSocket>,
    /// The client's relay conn.
    relay: Box<dyn Conn + Send + Sync>,
    /// The relay's address at the server.
    relayed: SocketAddr,
    peer: UdpSocket,
}

impl Relayed {
    async fn new() -> Self {
        let (server, turn_addr) = loopback_server().await;
        let underlay = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client = Client::new(ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: turn_addr.to_string(),
            username: USER.to_owned(),
            password: PASS.to_owned(),
            realm: REALM.to_owned(),
            software: String::new(),
            rto_in_ms: 0,
            conn: underlay.clone(),
            vnet: None,
        })
        .await
        .unwrap();
        client.listen().await.unwrap();
        let relay = client.allocate().await.unwrap();
        let relayed = relay.local_addr().unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // The relay's first datagram to the peer makes its permission.
        relay
            .send_to(b"perm", peer.local_addr().unwrap())
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let (n, from) = timeout(WAIT, peer.recv_from(&mut buf))
            .await
            .expect("the peer hears the relay")
            .unwrap();
        assert_eq!((&buf[..n], from), (&b"perm"[..], relayed));

        Relayed {
            _server: server,
            client,
            underlay,
            relay: Box::new(relay),
            relayed,
            peer,
        }
    }

    /// The peer's datagram reaches the client through the relay.
    async fn hears(&self, what: &[u8]) -> Result<(), String> {
        self.peer.send_to(what, self.relayed).await.unwrap();
        let mut buf = [0u8; 64];
        match timeout(WAIT, self.relay.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) if &buf[..n] == what => Ok(()),
            Ok(Ok((n, _))) => Err(format!("it heard {:?}", &buf[..n])),
            Ok(Err(e)) => Err(format!("the relay conn failed: {e}")),
            Err(_) => Err(format!("nothing came in {WAIT:?}")),
        }
    }
}

/// A STUN Binding request: type 0x0001, no attributes, the magic cookie and
/// a transaction id of twelve `tid` bytes.
fn binding_request(tid: u8) -> [u8; 20] {
    let mut m = [tid; 20];
    m[..4].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
    m[4..8].copy_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
    m
}

/// A loopback address whose port closed: a datagram sent to it draws an
/// ICMP port-unreachable.
#[cfg(windows)]
fn closed_port() -> SocketAddr {
    let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    gone.local_addr().unwrap()
}

/// The server answers a new client's Binding request.
#[cfg(windows)]
async fn answers(turn_addr: SocketAddr) -> Result<(), String> {
    let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    c.send_to(&binding_request(1), turn_addr).await.unwrap();
    let mut buf = [0u8; 256];
    match timeout(WAIT, c.recv_from(&mut buf)).await {
        // A Binding success response.
        Ok(Ok((n, _))) if n >= 20 && buf[..2] == [0x01, 0x01] => Ok(()),
        Ok(Ok((n, _))) => Err(format!("it answered {:02x?}", &buf[..n.min(4)])),
        Ok(Err(e)) => Err(format!("the request drew {e}")),
        Err(_) => Err(format!("no answer in {WAIT:?}")),
    }
}

/// The precondition of the Windows cells, which fail to prove anything
/// without it: Windows reports the port-unreachable that a datagram drew as
/// WSAECONNRESET on the socket's next receive, and that receive consumes it.
#[cfg(windows)]
#[tokio::test]
async fn windows_reports_a_port_unreachable_on_the_next_receive() {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    s.send_to(b"to nobody", closed_port()).await.unwrap();
    let mut buf = [0u8; 16];
    let err = timeout(WAIT, s.recv_from(&mut buf))
        .await
        .expect("the receive returns")
        .expect_err("the receive reports the port-unreachable");
    assert_eq!(err.kind(), io::ErrorKind::ConnectionReset, "{err}");
    assert_eq!(err.raw_os_error(), Some(10054), "{err}");
    assert!(
        timeout(SETTLE, s.recv_from(&mut buf)).await.is_err(),
        "the receive that reported it consumed it"
    );
}

/// #4964's first probe: the client's loop reads on past a port-unreachable
/// that a datagram of its own socket drew.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_client_reads_on_past_a_port_unreachable() {
    let r = Relayed::new().await;
    r.hears(b"before")
        .await
        .expect("control: the relay carries");
    r.underlay
        .send_to(b"to nobody", closed_port())
        .await
        .unwrap();
    tokio::time::sleep(SETTLE).await;
    r.hears(b"after")
        .await
        .expect("the client hears its relay after the port-unreachable");
    r.client.close().await.unwrap();
}

/// #4964's second probe: the server's loop reads on past a port-unreachable
/// that its answer drew, to a Binding request from a port that closed before
/// the answer came. A current-thread runtime, so the server reads that
/// request only after the port closed.
#[cfg(windows)]
#[tokio::test]
async fn the_server_reads_on_past_a_port_unreachable() {
    let (_server, turn_addr) = loopback_server().await;
    answers(turn_addr)
        .await
        .expect("control: the server answers");
    {
        let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        gone.send_to(&binding_request(2), turn_addr).unwrap();
    }
    tokio::time::sleep(SETTLE).await;
    answers(turn_addr)
        .await
        .expect("the server answers after the port-unreachable");
}

/// An allocation's loop reads on past a port-unreachable that a datagram it
/// relayed drew, to a peer port that had closed.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_allocation_reads_on_past_a_port_unreachable() {
    let r = Relayed::new().await;
    r.hears(b"before")
        .await
        .expect("control: the relay carries");
    r.relay.send_to(b"to nobody", closed_port()).await.unwrap();
    tokio::time::sleep(SETTLE).await;
    r.hears(b"after")
        .await
        .expect("the allocation relays after the port-unreachable");
    r.client.close().await.unwrap();
}

/// The client's loop drops a datagram it cannot handle and reads on: a STUN
/// request, a STUN message cut short, and ChannelData on a channel it never
/// bound. Each reaches its own socket from a stranger on loopback, before a
/// datagram its peer relays.
#[tokio::test]
async fn the_client_reads_on_past_datagrams_it_cannot_handle() {
    let r = Relayed::new().await;
    r.hears(b"before")
        .await
        .expect("control: the relay carries");
    let mut cut_short = binding_request(3).to_vec();
    cut_short[3] = 8; // eight bytes of attributes, which never come
    let unbound = vec![0x7F, 0xFE, 0x00, 0x04, b'd', b'a', b't', b'a'];
    let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_addr = r.underlay.local_addr().unwrap();
    for (what, datagram) in [
        ("a STUN request", binding_request(4).to_vec()),
        ("a STUN message cut short", cut_short),
        ("ChannelData on a channel never bound", unbound),
    ] {
        stranger.send_to(&datagram, client_addr).await.unwrap();
        r.hears(what.as_bytes())
            .await
            .unwrap_or_else(|e| panic!("after {what}: {e}"));
    }
    r.client.close().await.unwrap();
}

/// A stand-in conn that is no OS socket: each receive fails with
/// `ConnectionReset`, an error an OS UDP socket's loop reads past.
struct Failing {
    receives: AtomicUsize,
}

/// The receives after which the stand-in stops answering, so that a loop
/// that reads on past its errors does not spin for the rest of the suite.
const FAILING_CAP: usize = 100;

#[async_trait]
impl Conn for Failing {
    async fn connect(&self, _addr: SocketAddr) -> util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        self.recv_from(buf).await.map(|(n, _)| n)
    }

    async fn recv_from(&self, _buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        let n = self.receives.fetch_add(1, Ordering::SeqCst) + 1;
        tokio::task::yield_now().await;
        if n > FAILING_CAP {
            std::future::pending::<()>().await;
        }
        Err(io::Error::from(io::ErrorKind::ConnectionReset).into())
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        Ok(buf.len())
    }

    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> util::Result<usize> {
        Ok(buf.len())
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, 1)))
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A client over a conn that is not an OS UDP socket ends its loop on the
/// first receive error, even one an OS socket's loop reads past.
#[tokio::test]
async fn a_client_over_another_conn_ends_its_loop_on_a_receive_error() {
    let conn = Arc::new(Failing {
        receives: AtomicUsize::new(0),
    });
    let client = Client::new(ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: String::new(),
        username: String::new(),
        password: String::new(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn: conn.clone(),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();

    // The loop's task holds a clone of the conn until the loop ends.
    let deadline = Instant::now() + WAIT;
    while Arc::strong_count(&conn) > 2 {
        assert!(
            Instant::now() < deadline,
            "the loop still runs after {} receives",
            conn.receives.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(conn.receives.load(Ordering::SeqCst), 1);
    client.close().await.unwrap();
}

/// The set an OS socket's loop reads past is the overlay's and the ICE
/// candidates' readers' (#4965, #4946): each error in it, and none of these
/// others.
#[test]
fn the_set_read_past_is_the_siblings() {
    use crate::read_past::recv_error_is_transient;

    let io_err = |e: io::Error| util::Error::from(e);
    for kind in [
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionRefused,
        io::ErrorKind::Interrupted,
        io::ErrorKind::WouldBlock,
    ] {
        assert!(recv_error_is_transient(&io_err(kind.into())), "{kind:?}");
    }
    for code in [10040, 10052] {
        let e = io::Error::from_raw_os_error(code);
        assert!(recv_error_is_transient(&io_err(e)), "{code}");
    }
    #[cfg(windows)]
    assert!(recv_error_is_transient(&io_err(
        io::Error::from_raw_os_error(10054)
    )));

    for kind in [
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::NotConnected,
        io::ErrorKind::TimedOut,
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::Other,
    ] {
        assert!(!recv_error_is_transient(&io_err(kind.into())), "{kind:?}");
    }
    // What the TURNS/TCP adapter returns: never an io error.
    for err in [
        util::Error::Other("tcp-turn read: connection reset".to_owned()),
        util::Error::Other("tcp-turn peer closed connection".to_owned()),
        util::Error::ErrBufferShort,
    ] {
        assert!(!recv_error_is_transient(&err), "{err}");
    }
}

/// Only an OS UDP socket reads on: tokio's, which `util`'s `Net` binds
/// outside a virtual net.
#[tokio::test]
async fn only_an_os_udp_socket_reads_on() {
    use crate::read_past::is_os_udp_socket;

    let bound = Net::new(None)
        .bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    assert!(is_os_udp_socket(bound.as_ref()));
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    assert!(is_os_udp_socket(&socket));
    let stand_in = Failing {
        receives: AtomicUsize::new(0),
    };
    assert!(!is_os_udp_socket(&stand_in));
}

/// A loop reads on past an error in the set on an OS UDP socket, and ends on
/// any other error there, and on any error on another conn.
#[tokio::test]
async fn a_loop_reads_on_only_on_an_os_socket_and_only_past_the_set() {
    use crate::read_past::ReadPast;

    let reset = util::Error::from(io::Error::from(io::ErrorKind::ConnectionReset));
    let aborted = util::Error::from(io::Error::from(io::ErrorKind::ConnectionAborted));
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut os = ReadPast::new(&socket);
    assert!(os.read_on(&reset, "cell"));
    assert!(os.read_on(&reset, "cell"));
    assert!(!os.read_on(&aborted, "cell"));
    let stand_in = Failing {
        receives: AtomicUsize::new(0),
    };
    let mut other = ReadPast::new(&stand_in);
    assert!(!other.read_on(&reset, "cell"));
}

/// What a loop says about what it reads past or drops: the first at WARN,
/// then each of the first 64 of a run at DEBUG and the rest of the run
/// nothing. A good datagram ends a run.
#[test]
fn a_loop_says_the_first_at_warn_and_64_of_a_run_at_debug() {
    use crate::read_past::{Said, Saying, READ_PAST_SAID};

    assert_eq!(READ_PAST_SAID, 64);
    let mut said = Said::default();
    assert_eq!(said.one(), Saying::Warn);
    for _ in 2..=READ_PAST_SAID {
        assert_eq!(said.one(), Saying::Debug);
    }
    assert_eq!(said.one(), Saying::Quiet);
    assert_eq!(said.one(), Saying::Quiet);
    said.reset();
    for _ in 1..=READ_PAST_SAID {
        assert_eq!(said.one(), Saying::Debug);
    }
    assert_eq!(said.one(), Saying::Quiet);
}
