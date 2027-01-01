// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — whole runtimes on a computer that does not say its addresses in time, as a
//! Windows PC under full load. The addresses are loopback ones, which Linux and Windows
//! bind without being asked.

use std::sync::{Condvar, Mutex, MutexGuard};

use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::PublicKey;

use super::super::carrier_plane::CarrierPlane;
use super::super::direct::tests::fake_stun_server;
use super::super::netstate::{NetDelta, Severity};
use super::tests::{IdleTun, net, peer};
use super::*;
use crate::env;
use crate::look::Look;

const A: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const B: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
const C: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 4);
/// Longer than a rebuild on a busy runner: 3 s for the acknowledgements, a tick of 5 s,
/// and room.
const LONG: Duration = Duration::from_secs(20);

/// The computer. A question reads its address at once, and says it when it is let go.
struct Computer {
    state: Mutex<State>,
    moved: Condvar,
}

struct State {
    lan: Ipv4Addr,
    held: bool,
    /// So many of the next questions fail.
    fails: usize,
    asked: usize,
    out: usize,
    most_out: usize,
}

impl Computer {
    const fn new() -> Self {
        let state = State {
            lan: A,
            held: false,
            fails: 0,
            asked: 0,
            out: 0,
            most_out: 0,
        };
        Self {
            state: Mutex::new(state),
            moved: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn says(&self) -> Option<Arc<Adapters>> {
        let mut state = self.state();
        let ip = state.lan;
        state.asked += 1;
        if state.fails > 0 {
            state.fails -= 1;
            return None;
        }
        state.out += 1;
        state.most_out = state.most_out.max(state.out);
        self.moved.notify_all();
        let held = |s: &mut State| s.held;
        state = self
            .moved
            .wait_timeout_while(state, LONG * 3, held)
            .unwrap()
            .0;
        state.out -= 1;
        Some(Arc::new(Adapters {
            lan: vec![(ip, None)],
            prefixes: vec![(ip, 24)],
            own: Default::default(),
        }))
    }

    fn hold(&self) {
        self.state().held = true;
    }

    fn let_go(&self) {
        self.state().held = false;
        self.moved.notify_all();
    }
}

/// The sockets that every interface has are off: a test binds loopback only.
pub(super) fn on_loopback() -> env::Switched {
    env::switched(&[("OVERLAY_PUBLIC_DIRECT", "0"), ("OVERLAY_SRFLX", "0")])
}

/// One of the two is on, as it is outside of a test: this computer looks for its public
/// address, and takes a handshake from an address it does not know.
fn on_loopback_and_public() -> env::Switched {
    env::switched(&[("OVERLAY_PUBLIC_DIRECT", "0"), ("OVERLAY_SRFLX", "1")])
}

/// A computer of the cell's own, and the question about it.
macro_rules! computer {
    ($pc:ident, $look:ident) => {
        static $pc: Computer = Computer::new();
        static $look: Look<Arc<Adapters>> = Look::new("the network adapters", || $pc.says());
    };
}

/// Waits on the test's own thread, which is none of a runtime's.
fn until(what: &str, there: impl Fn() -> bool) {
    let began = Instant::now();
    while !there() {
        assert!(began.elapsed() < LONG, "{what}: not in {LONG:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One thread, where a call that waits on it stops everything there is; or more.
fn workers(n: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(n)
        .enable_all()
        .build()
        .unwrap()
}

/// What an overlay tells its server it listens on, one entry a join, and when. Its public
/// address is an entry of its own.
type Told = Arc<Mutex<Vec<(Instant, Vec<String>)>>>;

fn joins(on: &tokio::runtime::Runtime) -> (mpsc::Sender<ClientMsg>, Told) {
    let (out, mut said) = mpsc::channel(1024);
    let told = Told::default();
    let writes = told.clone();
    on.spawn(async move {
        while let Some(msg) = said.recv().await {
            if let ClientMsg::OverlayJoin { endpoints, .. }
            | ClientMsg::OverlaySrflx {
                candidates: endpoints,
                ..
            } = msg
            {
                writes.lock().unwrap().push((Instant::now(), endpoints));
            }
        }
    });
    (out, told)
}

fn told(told: &Told, ip: Ipv4Addr) -> usize {
    let has = |(_, endpoints): &&(Instant, Vec<String>)| {
        endpoints.iter().any(|e| e.starts_with(&format!("{ip}:")))
    };
    told.lock().unwrap().iter().filter(has).count()
}

/// The last entry.
fn told_last(told: &Told) -> Option<Vec<String>> {
    let told = told.lock().unwrap();
    told.last().map(|(_, endpoints)| endpoints.clone())
}

/// One organisation's overlay on the computer that `look` asks about.
struct Org {
    key: PublicKey,
    events: mpsc::Sender<OverlayEvent>,
    told: Told,
    task: tokio::task::JoinHandle<()>,
}

impl Org {
    fn start(
        on: &tokio::runtime::Runtime,
        look: &'static Look<Arc<Adapters>>,
        plane: Option<&Arc<CarrierPlane>>,
        network: &tokio::sync::broadcast::Sender<NetDelta>,
    ) -> Self {
        Self::start_with(on, look, plane, network, vec![], vec![])
    }

    /// Its netmap names these STUN servers and peers.
    fn start_with(
        on: &tokio::runtime::Runtime,
        look: &'static Look<Arc<Adapters>>,
        plane: Option<&Arc<CarrierPlane>>,
        network: &tokio::sync::broadcast::Sender<NetDelta>,
        stun_urls: Vec<String>,
        peers: Vec<NetmapPeer>,
    ) -> Self {
        let (out, told) = joins(on);
        let tun: TunFactory = Box::new(|_, _, _| Ok(Arc::new(IdleTun) as Arc<dyn TunIo>));
        let keys = WgKeypair::generate();
        let key = keys.public;
        let mut runtime = OverlayRuntime::new_relay(keys, out, tun, 1280);
        runtime.adapters = look;
        runtime.test_net_watch = Some(network.subscribe());
        let (events, for_it) = mpsc::channel(16);
        let runtime = runtime.with_carrier_plane(plane.cloned());
        let task = on.spawn(runtime.run(for_it, vec![]));
        let netmap = OverlayEvent::Netmap {
            self_ip: "198.51.100.1".into(),
            network: OverlayNetworkInfo {
                cidr: "198.51.100.0/24".into(),
                stun_urls,
                ..net()
            },
            peers,
        };
        events.blocking_send(netmap).unwrap();
        Self {
            key,
            events,
            told,
            task,
        }
    }

    /// The same on the shared sockets of a computer that does not say its address in time.
    /// It says it once the overlay runs without one.
    fn starts_late(
        on: &tokio::runtime::Runtime,
        (pc, look): (&Computer, &'static Look<Arc<Adapters>>),
        network: &tokio::sync::broadcast::Sender<NetDelta>,
        stun_urls: Vec<String>,
        peers: Vec<NetmapPeer>,
    ) -> Self {
        let plane = CarrierPlane::asking(look);
        pc.hold();
        let org = Self::start_with(on, look, Some(&plane), network, stun_urls, peers);
        until("a join", || told_last(&org.told).is_some());
        // Its loop runs behind the first search for a public address.
        until("the loop", || org.serves(on));
        assert!(!plane.is_bound(), "there is no address yet");
        pc.let_go();
        org
    }

    /// Whether its loop does what comes in: a new control connection is told where the
    /// overlay listens, within a second.
    fn serves(&self, on: &tokio::runtime::Runtime) -> bool {
        let (outbound, told) = joins(on);
        let sent = self.events.try_send(OverlayEvent::Reattach { outbound });
        assert!(sent.is_ok(), "the overlay's channel is full");
        let began = Instant::now();
        let answered = || !told.lock().unwrap().is_empty();
        while !answered() && began.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let serves = answered();
        // From here on the joins go there.
        let (from, to) = (told, self.told.clone());
        on.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                to.lock().unwrap().append(&mut from.lock().unwrap());
            }
        });
        serves
    }
}

/// The computer's address is `now`, and Windows says so: the callback counts it, and the
/// monitor tells every overlay.
fn moves(
    pc: &Computer,
    look: &Look<Arc<Adapters>>,
    network: &tokio::sync::broadcast::Sender<NetDelta>,
    now: Ipv4Addr,
) {
    pc.state().lan = now;
    look.changed();
    let delta = NetDelta {
        severity: Severity::Minor,
        material: true,
        default_route_moved: false,
        addrs_added: 1,
        addrs_removed: 1,
        saw_addr_signal: true,
        saw_iface_signal: false,
        own_capture_only: false,
        control_path_moved: false,
        server_route_moved: false,
        lan: Default::default(),
        summary: format!("a test moved it to {now}"),
    };
    assert!(network.send(delta).is_ok(), "nobody listens");
}

/// How often a timer of 20 ms woke in the second before the call returns.
fn wakes_in_a_second(on: &tokio::runtime::Runtime) -> u32 {
    let wakes = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counts = wakes.clone();
    let timer = on.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            counts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
    std::thread::sleep(Duration::from_secs(1));
    timer.abort();
    wakes.load(std::sync::atomic::Ordering::Relaxed)
}

/// Both ways to have sockets: the shared plane's, and a runtime's own.
fn plane(shared: bool, look: &'static Look<Arc<Adapters>>) -> Option<Arc<CarrierPlane>> {
    shared.then(|| CarrierPlane::asking(look))
}

/// The computer is asked where it is after a change of the network, and does not answer.
/// Meanwhile the daemon's timers go on, and so does the overlay: a new control connection
/// is told at once. The old sockets stay. Once the answer is there, the server is told the
/// new address, in one join.
#[test]
fn a_loop_that_asks_after_a_change_goes_on() {
    let _switches = on_loopback();
    computer!(PC, LOOK);
    let mut stood = Vec::new();
    for shared in [true, false] {
        let on = workers(1);
        let (network, _) = tokio::sync::broadcast::channel(16);
        let plane = plane(shared, &LOOK);
        PC.state().lan = A;
        let org = Org::start(&on, &LOOK, plane.as_ref(), &network);
        until("the first join", || told(&org.told, A) == 1);
        // The loop runs once a second control connection is told.
        until("the loop", || org.serves(&on));

        PC.hold();
        let before = PC.state().asked;
        moves(&PC, &LOOK, &network, B);
        until("the question", || PC.state().asked > before);
        let (wakes, serves) = (wakes_in_a_second(&on), org.serves(&on));
        let bound = plane.as_ref().is_none_or(|p| p.is_bound());
        println!(
            "shared {shared}: a timer of 20 ms woke {wakes} times in 1 s, the overlay serves \
             {serves}, the old sockets are there {bound}"
        );
        if wakes < 10 || !serves || !bound {
            stood.push(shared);
        }
        PC.let_go();
        until("the new address", || told(&org.told, B) > 0);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(told(&org.told, B), 1, "one join for one change");
        drop(org);
        on.shutdown_timeout(Duration::from_secs(5));
    }
    assert!(stood.is_empty(), "stood still (above), shared: {stood:?}");
}

/// The overlay starts on a computer that does not say its addresses. It joins without
/// them, and the timers go on. The answer brings the sockets, and the server is told.
#[test]
fn a_start_does_not_wait_for_good() {
    let _switches = on_loopback();
    computer!(PC, LOOK);
    let mut stood = Vec::new();
    for shared in [true, false] {
        let on = workers(1);
        let (network, _) = tokio::sync::broadcast::channel(16);
        let plane = plane(shared, &LOOK);
        PC.hold();
        let before = PC.state().asked;
        let org = Org::start(&on, &LOOK, plane.as_ref(), &network);
        until("the question", || PC.state().asked > before);
        let wakes = wakes_in_a_second(&on);
        std::thread::sleep(adapters::WAITS + Duration::from_secs(1));
        let joined = org.told.lock().unwrap().len();
        println!(
            "shared {shared}: a timer of 20 ms woke {wakes} times in 1 s, joins without an \
             address: {joined}"
        );
        if wakes < 10 || joined != 1 {
            stood.push(shared);
        }
        PC.let_go();
        until("its address", || told(&org.told, A) > 0);
        drop(org);
        on.shutdown_timeout(Duration::from_secs(5));
    }
    assert!(stood.is_empty(), "stood still (above), shared: {stood:?}");
}

/// #5346 — a computer that cannot list its addresses is not one without any. It fails once
/// at the start, and later three times in a row while everything is bound anew: for the
/// shared sockets twice, and for the overlay that has not got any. Its network does not
/// change, and it is asked again.
#[test]
fn a_list_that_failed_is_asked_for_again() {
    let _switches = on_loopback();
    computer!(PC, LOOK);
    let on = workers(4);
    let (network, _) = tokio::sync::broadcast::channel(16);
    let plane = CarrierPlane::asking(&LOOK);
    PC.state().fails = 1;
    let org = Org::start(&on, &LOOK, Some(&plane), &network);
    let has_it = || told_last(&org.told).is_some_and(|e| !e.is_empty());
    let has_none = || told_last(&org.told).is_some_and(|e| e.is_empty());
    until("a join without an address", has_none);
    until("its address", has_it);
    until("the loop", || org.serves(&on));

    PC.state().fails = 3;
    on.block_on(async { plane.request_rebuild("resume", true) });
    until("a join without an address, again", has_none);
    until("its address, again", has_it);
    assert_eq!(PC.state().fails, 0);
    drop(org);
    on.shutdown_timeout(Duration::from_secs(5));
}

/// #5346 — the sockets of a late start come behind the first search for a public address,
/// which found none to ask through. The next one was 20 s later, then a minute.
#[test]
fn a_late_start_looks_for_its_public_address_at_once() {
    let _switches = on_loopback_and_public();
    computer!(PC, LOOK);
    let on = workers(2);
    let (network, _) = tokio::sync::broadcast::channel(16);
    let (stun, _answers) = on.block_on(fake_stun_server([203, 0, 113, 9], 5000));
    let stun_urls = vec![format!("stun:{stun}")];
    let org = Org::starts_late(&on, (&PC, &LOOK), &network, stun_urls, vec![]);
    let began = Instant::now();
    // Behind the join with the sockets: the server forgets with a join what it had.
    let public = Some(vec!["203.0.113.9:5000".to_string()]);
    let is_told = || told(&org.told, A) > 0 && told_last(&org.told) == public;
    while !is_told() && began.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (is_told, after) = (is_told(), began.elapsed());
    println!("the public address is told {is_told}, after {after:.1?}");
    drop(org);
    on.shutdown_timeout(Duration::from_secs(5));
    assert!(is_told, "not in {after:?}");
}

/// #5346 — a late start had no sockets as its loop began. A peer that dials in from an
/// address nobody knows, behind a NAT or on another port than before, is answered all the
/// same once there are.
#[test]
fn a_late_start_answers_a_peer_from_an_address_it_does_not_know() {
    let _switches = on_loopback_and_public();
    computer!(PC, LOOK);
    let on = workers(2);
    let (network, _) = tokio::sync::broadcast::channel(16);
    let keys = WgKeypair::generate();
    let peers = vec![peer(&keys, "198.51.100.2")];
    let org = Org::starts_late(&on, (&PC, &LOOK), &network, vec![], peers);
    until("its address", || told(&org.told, A) > 0);

    let from = std::net::UdpSocket::bind((C, 0)).unwrap();
    from.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut session = Tunn::new(keys.secret, org.key, None, None, 1, None);
    let (mut knocks, mut answered) = (0, false);
    while !answered && knocks < 10 {
        let mut buf = [0u8; 256];
        let TunnResult::WriteToNetwork(knock) = session.format_handshake_initiation(&mut buf, true)
        else {
            panic!("no handshake");
        };
        from.send_to(knock, (A, direct::direct_port())).unwrap();
        knocks += 1;
        // The answer to a handshake is a message of the type 2.
        answered = from.recv(&mut buf).is_ok() && buf[0] == 2;
    }
    println!("answered {answered}, after {knocks} handshakes");
    drop(org);
    on.shutdown_timeout(Duration::from_secs(5));
    assert!(answered, "nobody answers");
}

/// The network changes a second time while the computer is asked after the first change:
/// in the first question, or in the second where there is one. What is read by then is an
/// address the computer no longer has. The server is never told it after the change, and
/// it is told the one there is now. Where one question was enough for the first change
/// its rebuild is over by then, and the next one is a matter of `REBUILD_COOLDOWN`.
#[test]
fn an_address_from_before_a_change_is_not_told_after_it() {
    let _switches = on_loopback();
    computer!(PC, LOOK);
    let mut stale = Vec::new();
    for (shared, held) in [(true, 1), (true, 2), (false, 1), (false, 2)] {
        let on = workers(4);
        let (network, _) = tokio::sync::broadcast::channel(16);
        let plane = plane(shared, &LOOK);
        PC.state().lan = A;
        let org = Org::start(&on, &LOOK, plane.as_ref(), &network);
        until("the first join", || told(&org.told, A) == 1);
        until("the loop", || org.serves(&on));

        let before = PC.state().asked;
        if held == 1 {
            PC.hold();
        }
        moves(&PC, &LOOK, &network, B);
        if held == 2 {
            until("the first question", || PC.state().asked > before);
            PC.hold();
        }
        let out = || PC.state().out > 0 || told(&org.told, B) > 0;
        until("a question that is out", out);
        std::thread::sleep(Duration::from_millis(200));
        let (changed, over) = (Instant::now(), told(&org.told, B) > 0);
        moves(&PC, &LOOK, &network, C);
        std::thread::sleep(Duration::from_millis(300));
        PC.let_go();
        // The change cut the control connection too, and the next one looks at the LAN.
        let found = OverlayEvent::LanFound { lan_ips: vec![C] };
        org.events.blocking_send(found).unwrap();

        let began = Instant::now();
        while !over && told(&org.told, C) == 0 && began.elapsed() < LONG {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        let all = org.told.lock().unwrap().clone();
        let late = |(at, e): &&(Instant, Vec<String>)| {
            *at > changed && e.iter().any(|e| e.starts_with(&format!("{B}:")))
        };
        let (late, now) = (all.iter().filter(late).count(), told(&org.told, C));
        println!(
            "shared {shared}, question {held} held: told the old address {late} times after \
             the change (before it: {over}), the new one {now} times"
        );
        if late > 0 || (now == 0 && !over) {
            stale.push((shared, held));
        }
        drop(org);
        on.shutdown_timeout(Duration::from_secs(5));
    }
    assert!(stale.is_empty(), "a stale address (above): {stale:?}");
}

/// Eight organisations hear of one change, on a computer that never answers. It is asked
/// once: one thread waits, whatever else comes in, and all eight go on. They end while
/// the question is out.
#[test]
fn eight_organisations_ask_once() {
    let _switches = on_loopback();
    computer!(PC, LOOK);
    let on = workers(4);
    let (network, _) = tokio::sync::broadcast::channel(16);
    let plane = plane(true, &LOOK);
    let start = |_| Org::start(&on, &LOOK, plane.as_ref(), &network);
    let orgs: Vec<_> = (0..8).map(start).collect();
    for org in &orgs {
        until("a join", || told(&org.told, A) == 1);
        until("a loop", || org.serves(&on));
    }
    PC.hold();
    let before = PC.state().asked;
    moves(&PC, &LOOK, &network, B);
    until("the question", || PC.state().asked > before);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(300));
        moves(&PC, &LOOK, &network, B);
        for org in &orgs {
            let found = OverlayEvent::LanFound { lan_ips: vec![B] };
            org.events.try_send(found).expect("room in the channel");
        }
    }
    let serve = orgs.iter().filter(|org| org.serves(&on)).count();
    let (asked, most_out) = {
        let state = PC.state();
        (state.asked - before, state.most_out)
    };
    println!("eight organisations: {asked} questions, {most_out} at a time, {serve} serve");
    let began = Instant::now();
    let tasks: Vec<_> = orgs.into_iter().map(|org| org.task).collect();
    let ended = on.block_on(async {
        let ends = futures::future::join_all(tasks);
        tokio::time::timeout(Duration::from_secs(10), ends).await
    });
    println!("they ended: {} after {:?}", ended.is_ok(), began.elapsed());
    on.shutdown_timeout(Duration::from_secs(1));
    let all = began.elapsed();
    PC.let_go();
    assert_eq!((asked, most_out, serve, ended.is_ok()), (1, 1, 8, true));
    assert!(all < Duration::from_secs(8), "the end took {all:?}");
}
