// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — whole runtimes that begin beside a daemon Windows has not finished ending, and
//! beside none. What they say to the server is read as the server reads it, by its name on
//! the wire.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::tests::{IdleTun, net};
use super::*;
use crate::leaving::Gate;
use crate::look::Look;

/// Longer than anything here takes on a busy runner.
const LONG: Duration = Duration::from_secs(20);
/// As long as nothing is to happen.
const QUIET: Duration = Duration::from_millis(500);

struct NoLinks;

#[async_trait]
impl LinkFactory for NoLinks {
    async fn build_carrier(&self, _peer: &PeerConfig) -> Option<Arc<Carrier>> {
        None
    }
}

/// One control connection, as the server's end of it.
struct Connection(mpsc::Receiver<ClientMsg>);

impl Connection {
    fn new() -> (mpsc::Sender<ClientMsg>, Self) {
        let (out, said) = mpsc::channel(64);
        (out, Self(said))
    }

    /// The next thing it hears.
    async fn hears(&mut self) -> ClientMsg {
        let next = tokio::time::timeout(LONG, self.0.recv()).await;
        next.expect("nothing was said").expect("the runtime ended")
    }

    /// The names of the next `n` things it hears, and then of whatever follows soon.
    async fn names(&mut self, n: usize) -> Vec<&'static str> {
        let mut names = Vec::new();
        while names.len() < n {
            names.push(self.hears().await.wire_tag());
        }
        while let Ok(Some(msg)) = tokio::time::timeout(QUIET, self.0.recv()).await {
            names.push(msg.wire_tag());
        }
        names
    }
}

const JOIN: &str = "rc:overlay.join";
const LEAVE: &str = "rc:overlay.leave";

/// One organisation's overlay with no sockets of its own.
struct Org {
    events: mpsc::Sender<OverlayEvent>,
    adapters: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Org {
    /// Begins at `gate`, with `out` as its first control connection.
    fn begin(gate: Gate, out: mpsc::Sender<ClientMsg>) -> Self {
        Self::begin_beside(gate, out, Arc::default())
    }

    /// [`Self::begin`], refused the adapter for as long as it is `taken`.
    fn begin_beside(gate: Gate, out: mpsc::Sender<ClientMsg>, taken: Arc<AtomicBool>) -> Self {
        let adapters = Arc::new(AtomicUsize::new(0));
        let asked = adapters.clone();
        let tun: TunFactory = Box::new(move |_, _, _| {
            asked.fetch_add(1, Ordering::SeqCst);
            if taken.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("the old daemon has it"));
            }
            Ok(Arc::new(IdleTun) as Arc<dyn TunIo>)
        });
        let own = WgKeypair::generate();
        let mut runtime = OverlayRuntime::new(own, out, Arc::new(NoLinks), tun, 1280);
        runtime.leaving = gate;
        let (events, for_it) = mpsc::channel(16);
        let task = tokio::spawn(runtime.run(for_it, vec![]));
        Self {
            events,
            adapters,
            task,
        }
    }

    async fn gets_its_netmap(&self) {
        self.events.send(netmap()).await.unwrap();
    }

    fn adapters(&self) -> usize {
        self.adapters.load(Ordering::SeqCst)
    }

    async fn has_its_adapter(&self) {
        until("the adapter", || self.adapters() > 0).await;
    }
}

fn netmap() -> OverlayEvent {
    OverlayEvent::Netmap {
        self_ip: "198.51.100.1".into(),
        network: OverlayNetworkInfo {
            cidr: "198.51.100.0/24".into(),
            ..net()
        },
        peers: vec![],
    }
}

async fn until(what: &str, there: impl Fn() -> bool) {
    let began = Instant::now();
    while !there() {
        assert!(began.elapsed() < LONG, "{what}: not in {LONG:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// With nobody to wait for the server hears what it always heard, one join, and the
/// adapter is there with the netmap. A new connection hears a join too.
#[tokio::test]
async fn with_nobody_leaving_the_server_hears_what_it_always_did() {
    let (out, mut server) = Connection::new();
    let org = Org::begin(Gate::open(), out);
    assert_eq!(server.names(1).await, [JOIN]);
    let (out, mut again) = Connection::new();
    let reattach = OverlayEvent::Reattach { outbound: out };
    org.events.send(reattach).await.unwrap();
    assert_eq!(again.names(1).await, [JOIN]);
    assert_eq!(org.adapters(), 0, "no adapter before the netmap");
    org.gets_its_netmap().await;
    org.has_its_adapter().await;
    org.task.abort();
}

/// The daemon before this one is not gone. The server hears that this device left the
/// mesh, so that no peer goes on calling where nobody answers, and hears no more. No
/// adapter is asked for, whatever comes in. The join comes with that daemon's end.
#[tokio::test]
async fn an_overlay_begins_once_the_daemon_before_it_is_gone() {
    let (holder, gate) = Gate::held(vec![4711]);
    let (out, mut server) = Connection::new();
    let org = Org::begin(gate, out);
    assert_eq!(server.names(1).await, [LEAVE]);
    org.gets_its_netmap().await;
    let lan_ips = vec![Ipv4Addr::new(192, 0, 2, 7)];
    let found = OverlayEvent::LanFound { lan_ips };
    org.events.send(found).await.unwrap();
    assert_eq!(server.names(0).await, [] as [&str; 0]);
    assert_eq!(org.adapters(), 0, "an adapter beside the old daemon's");
    holder.still_there(Vec::new());
    assert_eq!(server.names(1).await, [JOIN]);
    org.gets_its_netmap().await;
    org.has_its_adapter().await;
    org.task.abort();
}

/// On the server the later of a leave and a join counts, so both go over one connection
/// and in this order. Each new connection hears the leave first. The join goes to the last
/// one alone, also when that one came at the very moment the wait ended.
#[tokio::test]
async fn the_leave_and_the_join_go_over_one_connection_in_this_order() {
    let (holder, gate) = Gate::held(vec![4711]);
    let (out, mut first) = Connection::new();
    let org = Org::begin(gate, out);
    assert_eq!(first.names(1).await, [LEAVE]);

    let (out, mut second) = Connection::new();
    let reattach = OverlayEvent::Reattach { outbound: out };
    org.events.send(reattach).await.unwrap();
    assert_eq!(second.names(1).await, [LEAVE]);

    // Both at once, for this test and the runtime share one thread.
    let (out, mut third) = Connection::new();
    let reattach = OverlayEvent::Reattach { outbound: out };
    org.events.try_send(reattach).expect("room for it");
    holder.still_there(Vec::new());

    assert_eq!(third.names(2).await, [LEAVE, JOIN]);
    assert_eq!(second.names(0).await, [] as [&str; 0]);
    assert_eq!(first.names(0).await, [] as [&str; 0]);
    org.task.abort();
}

/// The daemon before this one is never gone, but its adapter is free: the mesh comes up
/// beside it once it has waited long enough.
#[tokio::test]
async fn an_overlay_does_not_wait_for_ever() {
    let (_holder, gate) = Gate::held_for(vec![4711], 2 * QUIET);
    let (out, mut server) = Connection::new();
    let org = Org::begin(gate.clone(), out);
    assert_eq!(server.hears().await.wire_tag(), LEAVE);
    assert_eq!(server.hears().await.wire_tag(), JOIN);
    assert!(gate.waiting().is_some(), "it is gone");
    org.gets_its_netmap().await;
    org.has_its_adapter().await;
    org.task.abort();
}

/// The wait was long enough and the old daemon has the adapter still. Then it is as it
/// always was: each overlay asks once, is refused and ends, which is what the control
/// connection looks for to start the next one. That one waits for nothing and says no
/// leave. The one that starts after the old daemon's end is up.
#[tokio::test]
async fn an_adapter_that_stays_taken_is_asked_for_as_it_always_was() {
    let (holder, gate) = Gate::held_for(vec![4711], QUIET);
    let taken = Arc::new(AtomicBool::new(true));
    for says in [&[LEAVE, JOIN][..], &[JOIN], &[JOIN]] {
        let (out, mut server) = Connection::new();
        let org = Org::begin_beside(gate.clone(), out, taken.clone());
        for one in says {
            assert_eq!(server.hears().await.wire_tag(), *one);
        }
        org.gets_its_netmap().await;
        until("its end", || org.events.is_closed()).await;
        assert_eq!(org.adapters(), 1, "one ask each");
        org.task.await.unwrap();
    }
    taken.store(false, Ordering::SeqCst);
    holder.still_there(Vec::new());
    let (out, mut server) = Connection::new();
    let org = Org::begin_beside(gate, out, taken);
    assert_eq!(server.names(1).await, [JOIN]);
    org.gets_its_netmap().await;
    org.has_its_adapter().await;
    // It is up: a new connection is told.
    let (out, mut again) = Connection::new();
    let reattach = OverlayEvent::Reattach { outbound: out };
    org.events.send(reattach).await.unwrap();
    assert_eq!(again.hears().await.wire_tag(), JOIN);
    org.task.abort();
}

/// A connection that is lost before it hears the leave is no end of the wait.
#[tokio::test]
async fn a_lost_connection_does_not_end_the_wait() {
    let (holder, gate) = Gate::held(vec![4711]);
    let (out, lost) = Connection::new();
    drop(lost);
    let org = Org::begin(gate, out);
    tokio::time::sleep(QUIET).await;
    assert!(!org.task.is_finished());
    let (out, mut server) = Connection::new();
    let reattach = OverlayEvent::Reattach { outbound: out };
    org.events.send(reattach).await.unwrap();
    assert_eq!(server.names(1).await, [LEAVE]);
    holder.still_there(Vec::new());
    assert_eq!(server.names(1).await, [JOIN]);
    org.task.abort();
}

/// An organisation that is left while its overlay waits needs no overlay any more.
#[tokio::test]
async fn an_overlay_that_nobody_wants_ends_while_it_waits() {
    let (_holder, gate) = Gate::held(vec![4711]);
    let (out, mut server) = Connection::new();
    let org = Org::begin(gate, out);
    assert_eq!(server.names(1).await, [LEAVE]);
    drop(org.events);
    let ended = tokio::time::timeout(LONG, org.task).await;
    ended.expect("it still waits").unwrap();
    assert_eq!(org.adapters.load(Ordering::SeqCst), 0);
}

/// The old daemon has the UDP port that every firewall on the way knows. This one asks for
/// it when it is free, so the server hears the same port as before, not the next one.
#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn the_port_is_the_one_the_old_daemon_had() {
    /// A loopback address of this test's own.
    const HERE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 9);
    static LOOK: Look<Arc<Adapters>> = Look::new("the network adapters", || {
        Some(Arc::new(Adapters {
            lan: vec![(HERE, None)],
            prefixes: vec![(HERE, 24)],
            own: Default::default(),
        }))
    });
    let _switches = own_addresses_tests::on_loopback();
    let mut ports = direct::direct_port_candidates(direct::direct_port());
    let old = ports.find_map(|port| std::net::UdpSocket::bind((HERE, port)).ok());
    let old = old.expect("one of the usual ports is free");
    let usual = old.local_addr().unwrap().to_string();

    let (holder, gate) = Gate::held(vec![4711]);
    let (out, mut server) = Connection::new();
    let tun: TunFactory = Box::new(|_, _, _| Ok(Arc::new(IdleTun) as Arc<dyn TunIo>));
    let mut runtime = OverlayRuntime::new_relay(WgKeypair::generate(), out, tun, 1280);
    (runtime.adapters, runtime.leaving) = (&LOOK, gate);
    let (_events, for_it) = mpsc::channel(16);
    let task = tokio::spawn(runtime.run(for_it, vec![]));

    // As long as a start that waits for nobody needs to take a port.
    tokio::time::sleep(QUIET).await;
    drop(old);
    holder.still_there(Vec::new());
    let endpoints = loop {
        if let ClientMsg::OverlayJoin { endpoints, .. } = server.hears().await {
            break endpoints;
        }
    };
    assert_eq!(endpoints, [usual]);
    task.abort();
}

/// Windows takes its time for an adapter. Meanwhile every other work of the daemon goes on,
/// here on the one thread there is, and what the adapter starts belongs to the runtime.
#[tokio::test]
async fn nothing_waits_while_the_adapter_is_made() {
    let (goes_on, waits) = std::sync::mpsc::channel::<()>();
    let waits = std::sync::Mutex::new(waits);
    let asked = Arc::new(AtomicUsize::new(0));
    let asks = asked.clone();
    let tun: TunFactory = Box::new(move |_, _, _| {
        tokio::spawn(async {});
        asks.fetch_add(1, Ordering::SeqCst);
        // Not for good: on the runtime's thread nobody would be there to say it.
        let _ = waits.lock().unwrap().recv_timeout(LONG / 2);
        asks.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(IdleTun) as Arc<dyn TunIo>)
    });
    let (out, mut server) = Connection::new();
    let own = WgKeypair::generate();
    let runtime = OverlayRuntime::new(own, out, Arc::new(NoLinks), tun, 1280);
    let (events, for_it) = mpsc::channel(16);
    let task = tokio::spawn(runtime.run(for_it, vec![]));
    assert_eq!(server.names(1).await, [JOIN]);
    events.send(netmap()).await.unwrap();

    until("the adapter", || asked.load(Ordering::SeqCst) > 0).await;
    let began = Instant::now();
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (made, took) = (asked.load(Ordering::SeqCst), began.elapsed());
    assert_eq!(made, 1, "the adapter was made first, and the rest waited");
    assert!(took < LONG / 4, "ten sleeps of 20 ms took {took:?}");
    goes_on.send(()).unwrap();
    until("its end", || asked.load(Ordering::SeqCst) == 2).await;
    // It is up: a new connection is told.
    let (out, mut again) = Connection::new();
    let reattach = OverlayEvent::Reattach { outbound: out };
    events.send(reattach).await.unwrap();
    assert_eq!(again.hears().await.wire_tag(), JOIN);
    task.abort();
}
