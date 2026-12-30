//! Roomler patch (#4971): what a peer's channel does once a ChannelBind for it
//! fails, against this crate's own server on loopback.
//!
//! Upstream forgot the channel when the request could not be sent, so the
//! server's ChannelData on it reached no one until the server's channel
//! expired, and the next bind, on another number, was refused. On any other
//! failure, a request no one answered among them, it kept the channel and
//! never tried again, so all it sent that peer went in Send indications for
//! the rest of the allocation. And while a bind waited for its answer, no
//! datagram left the client at all.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

use super::*;
use crate::client::{Client, ClientConfig};
use crate::read_loops_test::{loopback_server, PASS, REALM, USER, WAIT};
use crate::server::Server;

/// Past the five minutes after which a send refreshes a channel.
const REFRESH_DUE: Duration = Duration::from_secs(6 * 60);

/// The client's way to its server, which a cell cuts.
struct Path {
    socket: UdpSocket,
    state: AtomicU8,
    /// The datagrams that carried a peer's data in ChannelData.
    channel_data: AtomicUsize,
    /// The ChannelBind requests the client made, by their transaction ids:
    /// one it sends again is one.
    binds: std::sync::Mutex<HashSet<Vec<u8>>>,
}

const UP: u8 = 0;
/// Every send fails, as while a VPN moves the routes.
const NO_ROUTE: u8 = 1;
/// Every send succeeds and nothing arrives.
const SILENT: u8 = 2;
/// ChannelBind requests are lost, and nothing else is.
const BINDS_LOST: u8 = 3;
/// A ChannelBind is refused, for a reason that is not UTF-8.
const REFUSED: u8 = 4;

/// The server's refusal of the ChannelBind `request`.
fn refusal(request: &[u8]) -> Vec<u8> {
    let mut id = TransactionId::default();
    id.0.copy_from_slice(&request[8..20]);
    let mut msg = Message::new();
    msg.build(&[
        Box::new(id),
        Box::new(MessageType::new(METHOD_CHANNEL_BIND, CLASS_ERROR_RESPONSE)),
        Box::new(ErrorCodeAttribute {
            code: ErrorCode(403),
            reason: vec![b'F', 0xff, 0xfe],
        }),
    ])
    .unwrap();
    msg.raw
}

impl Path {
    fn set(&self, state: u8) {
        self.state.store(state, Ordering::SeqCst);
    }

    fn binds(&self) -> usize {
        self.binds.lock().unwrap().len()
    }
}

#[async_trait]
impl Conn for Path {
    async fn connect(&self, addr: SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(self.socket.connect(addr).await?)
    }

    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        Ok(self.socket.recv(buf).await?)
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        Ok(self.socket.recv_from(buf).await?)
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        Ok(self.socket.send(buf).await?)
    }

    async fn send_to(
        &self,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        let a_bind = buf.starts_with(&[0x00, 0x09]);
        if a_bind {
            self.binds.lock().unwrap().insert(buf[8..20].to_vec());
        }
        match self.state.load(Ordering::SeqCst) {
            NO_ROUTE => {
                return Err(io::Error::from(io::ErrorKind::NetworkUnreachable).into());
            }
            SILENT => return Ok(buf.len()),
            BINDS_LOST if a_bind => return Ok(buf.len()),
            REFUSED if a_bind => {
                let client = self.socket.local_addr()?;
                self.socket.send_to(&refusal(buf), client).await?;
                return Ok(buf.len());
            }
            _ => {}
        }
        if proto::chandata::ChannelData::is_channel_data(buf) {
            self.channel_data.fetch_add(1, Ordering::SeqCst);
        }
        Ok(self.socket.send_to(buf, target).await?)
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        Ok(self.socket.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A client with a relay at a loopback server, and a peer whose channel is
/// bound.
struct Bound {
    server: Server,
    client: Client,
    path: Arc<Path>,
    bindings: Arc<Mutex<BindingManager>>,
    relay: Box<dyn Conn + Send + Sync>,
    relayed: SocketAddr,
    peer: UdpSocket,
    /// The peer's channel, which must stay its channel.
    number: u16,
}

impl Bound {
    /// `rto_in_ms`: the first wait for an answer. A transaction gives up
    /// after 7.8 s with the default (0), and after 1.3 s with 10.
    async fn new(rto_in_ms: u16) -> Self {
        // tokio's clock starts far enough from its origin that
        // `refresh_is_due` can set a time back, on a host that just booted.
        tokio::time::pause();
        tokio::time::advance(REFRESH_DUE * 2).await;
        tokio::time::resume();

        let (server, turn_addr) = loopback_server().await;
        let path = Arc::new(Path {
            socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            state: AtomicU8::new(UP),
            channel_data: AtomicUsize::new(0),
            binds: Default::default(),
        });
        let client = Client::new(ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: turn_addr.to_string(),
            username: USER.to_owned(),
            password: PASS.to_owned(),
            realm: REALM.to_owned(),
            software: String::new(),
            rto_in_ms,
            conn: path.clone(),
            vnet: None,
        })
        .await
        .unwrap();
        client.listen().await.unwrap();
        let relay = client.allocate().await.unwrap();
        let bindings = Arc::clone(&client.client_internal.lock().await.binding_mgr);
        let mut cell = Bound {
            server,
            client,
            path,
            bindings,
            relayed: relay.local_addr().unwrap(),
            relay: Box::new(relay),
            peer: UdpSocket::bind((IpAddr::from([127, 0, 0, 1]), 0))
                .await
                .unwrap(),
            number: 0,
        };
        cell.says(b"first").await.expect("control: the relay sends");
        cell.until(BindingState::Ready)
            .await
            .expect("control: the channel binds");
        cell.number = cell.binding().await.unwrap().number;
        cell.hears(b"before")
            .await
            .expect("control: the relay hears");
        cell
    }

    fn peer_addr(&self) -> SocketAddr {
        self.peer.local_addr().unwrap()
    }

    async fn binding(&self) -> Option<Binding> {
        let bm = self.bindings.lock().await;
        bm.find_by_addr(&self.peer_addr()).copied()
    }

    /// The next send refreshes the peer's channel.
    async fn refresh_is_due(&self) {
        let mut bm = self.bindings.lock().await;
        let b = bm.get_by_addr(&self.peer_addr()).unwrap();
        b.set_refreshed_at(Instant::now() - REFRESH_DUE);
    }

    /// The bind or the refresh a send started has ended, whichever way.
    async fn refresh_ended(&self) {
        let ended = async {
            while matches!(
                self.binding().await.map(|b| b.state()),
                Some(BindingState::Request | BindingState::Refresh)
            ) {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(WAIT, ended).await.expect("the bind ends");
    }

    /// The client has sent a ChannelBind since it had sent `before` of them.
    async fn bind_is_out(&self, before: usize) {
        let out = async {
            while self.path.binds() == before {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(WAIT, out).await.expect("the bind is sent");
    }

    /// No bind of a closed client still runs: the bindings are held by the
    /// client, its relay and this cell alone. Its read loop held them too, and
    /// so does each bind until it has said how it ended.
    async fn no_bind_runs(&self) {
        let ended = async {
            while Arc::strong_count(&self.bindings) > 3 {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(WAIT, ended).await.expect("the bind ends");
    }

    /// The client's datagram reaches the peer through the relay.
    async fn says(&self, what: &[u8]) -> std::result::Result<(), String> {
        self.relay
            .send_to(what, self.peer_addr())
            .await
            .map_err(|e| format!("the send failed: {e}"))?;
        let mut buf = [0u8; 64];
        match timeout(WAIT, self.peer.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if &buf[..n] == what && from == self.relayed => Ok(()),
            Ok(other) => Err(format!("the peer got {other:?}: {:?}", &buf[..8])),
            Err(_) => Err(format!("nothing came in {WAIT:?}")),
        }
    }

    /// The peer's datagram reaches the client through the relay.
    async fn hears(&self, what: &[u8]) -> std::result::Result<(), String> {
        self.peer.send_to(what, self.relayed).await.unwrap();
        let mut buf = [0u8; 64];
        match timeout(WAIT, self.relay.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if &buf[..n] == what && from == self.peer_addr() => Ok(()),
            Ok(other) => Err(format!("it heard {other:?}: {:?}", &buf[..8])),
            Err(_) => Err(format!("nothing came in {WAIT:?}")),
        }
    }

    /// The peer's channel comes to `state` while the client keeps sending.
    async fn until(&self, state: BindingState) -> std::result::Result<(), String> {
        let deadline = Instant::now() + 2 * WAIT;
        loop {
            let now = self.binding().await.map(|b| b.state());
            if now == Some(state) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("it is {now:?} after {:?}", 2 * WAIT));
            }
            self.says(b"more").await?;
            sleep(Duration::from_millis(50)).await;
        }
    }

    /// The peer has its own channel again, and data for it goes there.
    async fn is_bound_again(&self) {
        self.until(BindingState::Ready)
            .await
            .expect("the bind is tried again and succeeds");
        assert_eq!(self.binding().await.unwrap().number, self.number);
        let before = self.path.channel_data.load(Ordering::SeqCst);
        self.says(b"channel").await.expect("the relay sends");
        assert_eq!(
            self.path.channel_data.load(Ordering::SeqCst),
            before + 1,
            "data goes in ChannelData again"
        );
        self.hears(b"both ways").await.expect("the relay hears");
    }
}

/// A refresh whose request cannot be sent keeps the channel: what the peer
/// sends on it still arrives, and the channel is bound again.
#[tokio::test]
async fn a_refresh_that_cannot_be_sent_keeps_the_peers_channel() {
    let c = Bound::new(0).await;
    c.refresh_is_due().await;
    c.path.set(NO_ROUTE);
    // The data's own send fails too, as the overlay's does.
    assert!(c.relay.send_to(b"lost", c.peer_addr()).await.is_err());
    c.refresh_ended().await;
    c.path.set(UP);

    c.says(b"back").await.expect("the relay sends");
    c.hears(b"after")
        .await
        .expect("the peer's data arrives on its channel");
    c.is_bound_again().await;
    c.client.close().await.unwrap();
}

/// A refresh no one answers, over an outage that swallows what is sent, is
/// tried again, and the channel carries the peer's data as before.
#[tokio::test]
async fn a_refresh_no_one_answers_is_tried_again() {
    let c = Bound::new(10).await;
    c.refresh_is_due().await;
    c.path.set(SILENT);
    c.relay.send_to(b"lost", c.peer_addr()).await.unwrap();
    c.refresh_ended().await;
    c.path.set(UP);

    c.hears(b"after")
        .await
        .expect("the peer's data arrives on its channel");
    c.is_bound_again().await;
    c.client.close().await.unwrap();
}

/// A refusal whose reason is not UTF-8 is a refusal like any other: the bind
/// ends as failed, and is tried again.
#[tokio::test]
async fn a_refusal_whose_reason_is_not_utf8_is_tried_again() {
    let c = Bound::new(0).await;
    c.refresh_is_due().await;
    c.path.set(REFUSED);
    c.says(b"starts the refresh")
        .await
        .expect("the relay sends");
    c.refresh_ended().await;
    assert_eq!(c.binding().await.unwrap().state(), BindingState::Failed);
    c.path.set(UP);

    c.is_bound_again().await;
    c.client.close().await.unwrap();
}

/// A peer's FIRST bind that fails, by a send that fails or by silence, is
/// tried again on its own number.
#[tokio::test]
async fn a_first_bind_that_fails_is_tried_again_on_its_number() {
    // Where the bind alone is lost, the send's own data arrives.
    for (state, arrives) in [(NO_ROUTE, false), (BINDS_LOST, true)] {
        let mut c = Bound::new(10).await;
        // Another peer at the same address, so its permission stands.
        c.peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        c.path.set(state);
        assert_eq!(c.says(b"first").await.is_ok(), arrives, "path {state}");
        c.refresh_ended().await;
        let first = c.binding().await.expect("the channel is kept");
        assert_eq!(first.state(), BindingState::Failed, "path {state}");
        assert_ne!(first.number, c.number, "two peers, two numbers");
        c.number = first.number;
        c.path.set(UP);

        c.is_bound_again().await;
        c.client.close().await.unwrap();
    }
}

/// However many sends ask while a bind is tried again, it is one bind.
#[tokio::test]
async fn a_retry_is_one_bind_however_many_sends_ask() {
    let c = Bound::new(0).await;
    c.refresh_is_due().await;
    c.path.set(NO_ROUTE);
    let _ = c.relay.send_to(b"lost", c.peer_addr()).await;
    c.refresh_ended().await;
    c.path.set(BINDS_LOST);
    // The wait after the first failure, 2 s, is over.
    sleep(Duration::from_millis(2_100)).await;
    let before = c.path.binds();
    for _ in 0..20 {
        c.relay.send_to(b"many", c.peer_addr()).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    assert_eq!(c.path.binds() - before, 1, "binds in flight");
    c.client.close().await.unwrap();
}

/// A refresh that succeeded counts from its answer: the sends after it ask for
/// none until the next is due.
#[tokio::test]
async fn a_refreshed_channel_is_not_refreshed_by_the_next_send() {
    let c = Bound::new(0).await;
    c.refresh_is_due().await;
    let before = c.path.binds();
    for _ in 0..5 {
        c.says(b"more").await.expect("the relay sends");
        c.refresh_ended().await;
    }
    assert_eq!(c.binding().await.unwrap().state(), BindingState::Ready);
    assert_eq!(c.path.binds() - before, 1, "refreshes");
    c.client.close().await.unwrap();
}

/// A refresh the server answers with 438 and its next nonce is asked again
/// with that one at once, and the channel is never without its bind.
#[tokio::test]
async fn a_stale_nonce_costs_a_refresh_one_round_trip() {
    let c = Bound::new(0).await;
    c.server.nonces.lock().await.clear();
    c.refresh_is_due().await;
    let before = c.path.binds();
    c.says(b"starts the refresh")
        .await
        .expect("the relay sends");
    c.refresh_ended().await;
    let b = c.binding().await.unwrap();
    assert_eq!((b.state(), b.failures), (BindingState::Ready, 0));
    assert_eq!(c.path.binds() - before, 2, "the 438 and the one after it");
    c.client.close().await.unwrap();
}

/// The relay's datagrams go on leaving while a bind waits for its answer.
/// The overlay sends every peer's packets from one task, so one that waits
/// here holds them all.
#[tokio::test]
async fn sends_go_on_while_a_bind_waits_for_its_answer() {
    let c = Bound::new(0).await;
    c.refresh_is_due().await;
    c.path.set(BINDS_LOST);
    c.says(b"starts the refresh").await.unwrap();
    // The request is out, and its answer never comes.
    sleep(Duration::from_millis(50)).await;
    for _ in 0..3 {
        timeout(Duration::from_secs(1), c.says(b"meanwhile"))
            .await
            .expect("a send waits for the bind's answer")
            .unwrap();
    }
    assert_eq!(
        c.binding().await.unwrap().state(),
        BindingState::Refresh,
        "the bind still waits"
    );
    timeout(Duration::from_secs(1), c.client.close())
        .await
        .expect("a close waits for the bind's answer")
        .unwrap();
}

/// A bind the client's own close cuts short is no failure: the channel goes
/// with the client, and no data of its peer is left to go another way. The
/// overlay's relay-band probe closes its allocation so, about 20 minutes
/// apart, and each of its binds was logged as a channel that stays without
/// one. A bind that starts as the client closes is no failure either, and it
/// ends another way: its request goes out and no one reads the answer.
#[tokio::test]
async fn a_bind_the_clients_own_close_cuts_is_no_failure() {
    let mut failed = vec![];
    for bind in ["first", "refresh", "after the close"] {
        // The last bind has to run out of tries. The others must not.
        let after = bind == "after the close";
        let mut c = Bound::new(if after { 10 } else { 0 }).await;
        if bind == "refresh" {
            c.refresh_is_due().await;
        } else {
            // Another peer at the same address, so its permission stands.
            c.peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        }
        c.path.set(BINDS_LOST);
        let before = c.path.binds();
        if after {
            c.client.close().await.unwrap();
        }
        c.relay
            .send_to(b"starts the bind", c.peer_addr())
            .await
            .unwrap();
        c.bind_is_out(before).await;
        if !after {
            c.client.close().await.unwrap();
        }
        c.no_bind_runs().await;

        let b = c.binding().await.unwrap();
        if b.failures > 0 || b.state() == BindingState::Failed {
            failed.push(bind);
        }
    }
    // The first failure in a row is the one that is logged.
    assert!(failed.is_empty(), "counted, so logged: {failed:?}");
}

/// A bind cut in the same way on a client that lives on is a failure like any
/// other: it is counted, so logged, and the channel is bound again.
#[tokio::test]
async fn a_bind_cut_on_a_client_that_lives_is_a_failure() {
    let c = Bound::new(0).await;
    c.refresh_is_due().await;
    c.path.set(BINDS_LOST);
    let before = c.path.binds();
    c.says(b"starts the refresh")
        .await
        .expect("the relay sends");
    c.bind_is_out(before).await;
    {
        let client = c.client.client_internal.lock().await;
        client.tr_map.lock().await.close_and_delete_all();
    }
    c.refresh_ended().await;
    let b = c.binding().await.unwrap();
    assert_eq!((b.state(), b.failures), (BindingState::Failed, 1));
    c.path.set(UP);

    c.is_bound_again().await;
    assert_eq!(c.binding().await.unwrap().failures, 0);
    c.client.close().await.unwrap();
}

/// A request that cannot be sent leaves no transaction behind, so a bind
/// tried again for as long as an outage lasts keeps nothing.
#[tokio::test]
async fn a_request_that_cannot_be_sent_leaves_no_transaction() {
    let c = Bound::new(0).await;
    let tr_map = Arc::clone(&c.client.client_internal.lock().await.tr_map);
    assert_eq!(tr_map.lock().await.size(), 0, "control");
    c.refresh_is_due().await;
    c.path.set(NO_ROUTE);
    assert!(c.relay.send_to(b"lost", c.peer_addr()).await.is_err());
    c.refresh_ended().await;
    assert_eq!(tr_map.lock().await.size(), 0);
    c.client.close().await.unwrap();
}

/// A failed bind is tried again after 2 s, then after twice as long each time,
/// up to a minute, for as long as it fails; and from 2 s again once a channel
/// was bound. A send a second for ten minutes, on a clock of the cell's own.
#[test]
fn a_failed_bind_waits_longer_each_time_up_to_a_minute() {
    let mut bm = BindingManager::new();
    let peer = SocketAddr::from(([127, 0, 0, 1], 1234));
    bm.create(peer).unwrap();
    let b = bm.get_by_addr(&peer).unwrap();
    let t0 = Instant::now();
    let at = |second: u64| t0 + Duration::from_secs(second);

    let mut asked = vec![];
    for second in 0..600 {
        if b.bind_is_due(at(second)) {
            asked.push(second);
            b.bind_failed(at(second), &Error::ErrUnexpectedResponse);
        }
    }
    assert_eq!(
        asked,
        [0, 2, 6, 14, 30, 62, 122, 182, 242, 302, 362, 422, 482, 542]
    );

    b.bound(at(600));
    assert!(!b.bind_is_due(at(700)), "a bound channel asks for no bind");
    b.bind_failed(at(900), &Error::ErrUnexpectedResponse);
    assert!(!b.bind_is_due(at(901)));
    assert!(b.bind_is_due(at(902)));
}
