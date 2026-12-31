// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5346 — whole runtimes on a computer whose addresses change, with packets on the
//! pairs all the while. The addresses are loopback ones, one subnet a card, which Linux
//! and Windows bind without being asked.

use std::sync::{Mutex, MutexGuard};

use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::PublicKey;

use super::super::carrier_plane::CarrierPlane;
use super::super::netstate::{NetDelta, Severity};
use super::own_addresses_tests::on_loopback;
use super::tests::{MockTun, net, peer};
use super::*;
use crate::look::Look;

/// A packet each way on each pair, this often.
const EVERY: Duration = Duration::from_millis(20);
/// Longer than a rebuild and the handshakes behind it on a busy runner.
const LONG: Duration = Duration::from_secs(40);
/// The two organisations of a computer.
const ORGS: usize = 2;

fn locked<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(|e| e.into_inner())
}

/// The card `n` of the computer in question, and the one of the computer beside it there.
/// On the subnets that [`direct`] takes for a LAN in a test.
fn card(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(127, 53, n, 1)
}
fn beside(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(127, 53, n, 2)
}

/// A computer, with the shared sockets that its organisations are on.
struct Computer {
    lan: &'static Mutex<Vec<Ipv4Addr>>,
    look: &'static Look<Arc<Adapters>>,
    plane: Arc<CarrierPlane>,
    network: tokio::sync::broadcast::Sender<NetDelta>,
    /// By organisation.
    overlays: Vec<Overlay>,
}

macro_rules! computer {
    ($orgs:expr, $lan:expr) => {{
        static LAN: Mutex<Vec<Ipv4Addr>> = Mutex::new(Vec::new());
        static LOOK: Look<Arc<Adapters>> = Look::new("the network adapters", || {
            let lan = locked(&LAN).clone();
            Some(Arc::new(Adapters {
                lan: lan.iter().map(|ip| (*ip, None)).collect(),
                prefixes: lan.iter().map(|ip| (*ip, 24)).collect(),
                own: Default::default(),
            }))
        });
        Computer::new(&LAN, &LOOK, $orgs, $lan)
    }};
}

impl Computer {
    fn new(
        lan: &'static Mutex<Vec<Ipv4Addr>>,
        look: &'static Look<Arc<Adapters>>,
        orgs: &[Org],
        has: &[Ipv4Addr],
    ) -> Self {
        *locked(lan) = has.to_vec();
        look.changed();
        let plane = CarrierPlane::asking(look);
        plane.test_route_moves(0);
        let (network, _) = tokio::sync::broadcast::channel(16);
        let overlays = orgs.iter();
        let overlays = overlays.map(|org| Overlay::start(org, look, &plane, &network));
        Self {
            overlays: overlays.collect(),
            lan,
            look,
            plane,
            network,
        }
    }

    /// Its addresses are these now, and the monitor tells every overlay.
    fn has_now(&self, lan: &[Ipv4Addr]) {
        *locked(self.lan) = lan.to_vec();
        self.look.changed();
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
            summary: format!("a test: {lan:?}"),
        };
        assert!(self.network.send(delta).is_ok(), "nobody listens");
    }

    /// The sockets it has, each with a way to see whether it is still open.
    fn sockets(&self) -> Vec<(Ipv4Addr, std::sync::Weak<tokio::net::UdpSocket>)> {
        let socks = self.plane.view().map_or_else(Vec::new, |v| v.socks);
        let weak = |(ip, s): &(Ipv4Addr, Arc<_>)| (*ip, Arc::downgrade(s));
        socks.iter().map(weak).collect()
    }
}

type Member = (NetmapPeer, mpsc::Sender<OverlayEvent>);
/// An organisation: the server, which tells every member where the others listen.
#[derive(Clone, Default)]
struct Org {
    members: Arc<Mutex<Vec<Member>>>,
    /// One join at a time. A runtime passes over what it hears of a member before its first
    /// netmap, so no netmap may leave after something newer than itself.
    turn: Arc<tokio::sync::Mutex<()>>,
}

/// A packet that came out of an overlay: from whom, and its number.
type Came = (Ipv4Addr, u32);

/// One organisation's overlay on a computer.
struct Overlay {
    ip: Ipv4Addr,
    key: PublicKey,
    /// What it told its server it listens on, one entry a join.
    told: Arc<Mutex<Vec<Vec<String>>>>,
    sends: mpsc::UnboundedSender<Vec<u8>>,
    got: Arc<Mutex<Vec<Came>>>,
}

impl Overlay {
    fn start(
        org: &Org,
        look: &'static Look<Arc<Adapters>>,
        plane: &Arc<CarrierPlane>,
        network: &tokio::sync::broadcast::Sender<NetDelta>,
    ) -> Self {
        let (out, mut said) = mpsc::channel(1024);
        let (events, for_it) = mpsc::channel(64);
        let (tun, sends, mut comes) = MockTun::new();
        let tun: TunFactory = Box::new(move |_, _, _| Ok(tun.clone() as Arc<dyn TunIo>));
        let keys = WgKeypair::generate();
        let key = keys.public;
        let mut members = locked(&org.members);
        let (me, ip) = (
            members.len(),
            Ipv4Addr::new(198, 51, 100, 1 + members.len() as u8),
        );
        members.push((peer(&keys, &ip.to_string()), events));
        drop(members);

        let mut runtime = OverlayRuntime::new_relay(keys, out, tun, 1280);
        runtime.adapters = look;
        runtime.test_net_watch = Some(network.subscribe());
        let runtime = runtime.with_carrier_plane(Some(plane.clone()));
        tokio::spawn(runtime.run(for_it, vec![]));

        let (told, server) = (Arc::new(Mutex::new(Vec::new())), org.clone());
        let writes = told.clone();
        tokio::spawn(async move {
            while let Some(msg) = said.recv().await {
                let ClientMsg::OverlayJoin { endpoints, .. } = msg else {
                    continue;
                };
                locked(&writes).push(endpoints.clone());
                let _turn = server.turn.lock().await;
                let (row, others, mine) = {
                    let mut all = locked(&server.members);
                    all[me].0.lan_endpoints = endpoints;
                    let others = all.iter().enumerate().filter(|(n, _)| *n != me);
                    let others: Vec<_> = others.map(|(_, m)| m.clone()).collect();
                    (all[me].0.clone(), others, all[me].1.clone())
                };
                let netmap = OverlayEvent::Netmap {
                    self_ip: ip.to_string(),
                    network: OverlayNetworkInfo {
                        cidr: "198.51.100.0/24".into(),
                        ..net()
                    },
                    peers: others.iter().map(|(row, _)| row.clone()).collect(),
                };
                let _ = mine.send(netmap).await;
                for (_, member) in others {
                    let upserts = vec![row.clone()];
                    let removes = vec![];
                    let _ = member
                        .send(OverlayEvent::NetmapDelta { upserts, removes })
                        .await;
                }
            }
        });
        let got = Arc::new(Mutex::new(Vec::new()));
        let writes = got.clone();
        tokio::spawn(async move {
            while let Some(p) = comes.recv().await {
                let from = Ipv4Addr::new(p[12], p[13], p[14], p[15]);
                let n = u32::from_be_bytes([p[28], p[29], p[30], p[31]]);
                locked(&writes).push((from, n));
            }
        });
        Self {
            ip,
            key,
            told,
            sends,
            got,
        }
    }

    /// One UDP packet to `to`, with the number `n` in it.
    fn send(&self, to: &Overlay, n: u32) {
        let mut p = vec![0x45, 0, 0, 32, 0, 0, 0, 0, 64, 17, 0, 0];
        p.extend(self.ip.octets());
        p.extend(to.ip.octets());
        p.extend([0x13, 0x88, 0x13, 0x88, 0, 12, 0, 0]);
        p.extend(n.to_be_bytes());
        let _ = self.sends.send(p);
    }

    /// A handshake for it from an address nobody knows, to its socket on the card `n`. The
    /// socket's loop hands it on with the socket it came in on.
    async fn a_stranger_knocks(&self, n: u8) {
        let its_own = WgKeypair::generate().secret;
        let mut session = Tunn::new(its_own, self.key, None, None, 1, None);
        let mut buf = [0u8; 256];
        let TunnResult::WriteToNetwork(knock) =
            session.format_handshake_initiation(&mut buf, false)
        else {
            panic!("no handshake");
        };
        let from = tokio::net::UdpSocket::bind((beside(n), 0)).await.unwrap();
        let to = (card(n), direct::direct_port());
        from.send_to(knock, to).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    fn has_got(&self, from: &Overlay, n: u32) -> bool {
        let got = locked(&self.got);
        got.contains(&(from.ip, n))
    }

    fn told_last(&self) -> Vec<String> {
        locked(&self.told).last().cloned().unwrap_or_default()
    }
}

/// The computer in question, and one beside it in each of its networks, all of them in
/// two organisations.
struct Town {
    here: Computer,
    /// With the number of the card it is beside.
    near: Vec<(u8, Computer)>,
    /// How many packets went each way on each pair.
    sent: Arc<std::sync::atomic::AtomicU32>,
}

impl Town {
    fn new(cards: &[u8]) -> Self {
        let orgs: Vec<Org> = (0..ORGS).map(|_| Org::default()).collect();
        let near = vec![
            (1, computer!(&orgs, &[beside(1)])),
            (2, computer!(&orgs, &[beside(2)])),
            (3, computer!(&orgs, &[beside(3)])),
        ];
        let has: Vec<_> = cards.iter().map(|n| card(*n)).collect();
        let here = computer!(&orgs, &has);
        Self {
            here,
            near,
            sent: Arc::default(),
        }
    }

    /// Both ends of the pair over the card `n`, by organisation.
    fn pairs(&self, n: u8) -> impl Iterator<Item = (&Overlay, &Overlay)> {
        let near = self.near.iter().find(|(m, _)| *m == n);
        let near = &near.expect("one computer a card").1.overlays;
        self.here.overlays.iter().zip(near)
    }

    /// Sends on every pair until `done` says so, at most [`LONG`].
    async fn talks_until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let began = Instant::now();
        let mut tick = tokio::time::interval(EVERY);
        while !done(self) {
            assert!(began.elapsed() < LONG, "{what}: not in {LONG:?}");
            tick.tick().await;
            let n = self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            for card in [1, 2, 3] {
                for (a, b) in self.pairs(card) {
                    a.send(b, n);
                    b.send(a, n);
                }
            }
        }
    }

    fn sent(&self) -> u32 {
        self.sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether one of the packets since `n` came through each way over the card.
    fn works(&self, over: u8, since: u32) -> bool {
        let one = |a: &Overlay, b: &Overlay| (since..self.sent()).any(|n| b.has_got(a, n));
        self.pairs(over).all(|(a, b)| one(a, b) && one(b, a))
    }

    /// The packets from `from` to `to` that did not come through over the card, a number
    /// for each end of each organisation's pair.
    fn lost(&self, over: u8, from: u32, to: u32) -> Vec<usize> {
        let lost = |a: &Overlay, b: &Overlay| (from..to).filter(|n| !b.has_got(a, *n)).count();
        let ends = self.pairs(over).flat_map(|(a, b)| [lost(a, b), lost(b, a)]);
        ends.collect()
    }

    /// The carriers over the card, as the sockets of both computers know them.
    fn carriers(&self, over: u8) -> Vec<u32> {
        let near = &self.near.iter().find(|(m, _)| *m == over).unwrap().1;
        let to = |plane: &CarrierPlane, ip| {
            let all = plane.test_carriers();
            let here = all.into_iter().filter(move |(_, src)| src.ip() == ip);
            here.map(|(index, _)| index).collect::<Vec<_>>()
        };
        let mut all = to(&self.here.plane, IpAddr::V4(beside(over)));
        all.extend(to(&near.plane, IpAddr::V4(card(over))));
        all.sort_unstable();
        all
    }
}

/// Runs a cell on loopback, with threads of its own. When it is over, nothing of it goes on.
/// One at a time in a process: every town has the same addresses, and the same port.
fn alone<T>(cell: impl Future<Output = T>) -> T {
    static TOWN: Mutex<()> = Mutex::new(());
    let _town = locked(&TOWN);
    let _switches = on_loopback();
    let mut threads = tokio::runtime::Builder::new_multi_thread();
    let on = threads.worker_threads(4).enable_all().build().unwrap();
    let out = on.block_on(cell);
    on.shutdown_timeout(Duration::from_secs(5));
    out
}

/// The endpoints of these cards, as every organisation's server is to hear them.
fn listens_on(cards: &[u8]) -> Vec<String> {
    let port = direct::DEFAULT_DIRECT_PORT;
    cards
        .iter()
        .map(|n| format!("{}:{port}", card(*n)))
        .collect()
}

/// A computer with a pair over one card, whose other addresses change: it loses one, it
/// gains one, one of the two becomes another. The pair loses no packet either way, and
/// both ends keep its carrier. The new address is told, and has a pair, within seconds;
/// the one that went is no longer told. All of it for both organisations.
#[test]
fn a_pair_goes_on_while_another_address_changes() {
    // What it has, one step after another, a second apart.
    let cells: [(&str, &[&[u8]]); 4] = [
        ("loses one", &[&[1, 2], &[1]]),
        ("gains one", &[&[1], &[1, 2]]),
        ("one becomes another", &[&[1, 2], &[1, 3]]),
        (
            "one goes, and then another comes",
            &[&[1, 2], &[1], &[1, 3]],
        ),
    ];
    let mut bad = Vec::new();
    for (what, has) in cells {
        if !alone(goes_on(what, has)) {
            bad.push(what);
        }
    }
    assert!(bad.is_empty(), "it did not go on (above): {bad:?}");
}

/// Whether the pair over the card 1 did.
async fn goes_on(what: &str, has: &[&[u8]]) -> bool {
    let (before, after) = (has[0], has[has.len() - 1]);
    let town = Town::new(before);
    let all = |t: &Town| before.iter().all(|n| t.works(*n, 0));
    town.talks_until("the pairs", all).await;
    // Handshakes at both ends at once settle on one carrier.
    let (from, quiet) = (town.sent(), 100);
    town.talks_until("some quiet", |t| t.sent() >= from + quiet)
        .await;
    let (carriers, from) = (town.carriers(1), town.sent());
    assert_eq!(
        town.lost(1, from - quiet / 2, from - 10),
        [0; 4],
        "{what}: before"
    );
    assert_eq!(carriers.len(), 2 * ORGS, "{what}: before");

    let changed = Instant::now();
    for (n, step) in has[1..].iter().enumerate() {
        let second = |_: &Town| changed.elapsed() >= Duration::from_secs(n as u64);
        town.talks_until("a second", second).await;
        let step: Vec<_> = step.iter().map(|n| card(*n)).collect();
        town.here.has_now(&step);
    }
    let wants = listens_on(after);
    let is_told = |t: &Town| t.here.overlays.iter().all(|o| o.told_last() == wants);
    town.talks_until("the new addresses are told", is_told)
        .await;
    let told_after = changed.elapsed();
    let since = town.sent();
    let all = |t: &Town| after.iter().all(|n| t.works(*n, since));
    town.talks_until("the pairs after it", all).await;
    let paired_after = changed.elapsed();
    let to = town.sent();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let (lost, now) = (town.lost(1, from, to), town.carriers(1));
    println!(
        "{what}: of {} packets each way the pair that stays lost {lost:?}; its carriers \
         {carriers:?}, then {now:?}; told after {told_after:.1?}, every pair after \
         {paired_after:.1?}",
        to - from
    );
    lost == [0; 4] && now == carriers && told_after < Duration::from_secs(15)
}

/// What none of the sockets may survive, on the computer with two cards.
#[derive(Clone, Copy, Debug, PartialEq)]
enum All {
    /// It woke from sleep.
    Woke,
    /// It wakes while a rebuild for a changed address runs.
    WokeMeanwhile,
    /// An address goes, and the default route has moved.
    RouteMoved,
}

/// Every socket is closed and bound anew, the address in question kept its place or not,
/// and the pair over it comes back.
#[test]
fn every_socket_is_bound_anew_after_a_sleep_or_on_another_route() {
    let all = [All::Woke, All::WokeMeanwhile, All::RouteMoved];
    let bad: Vec<_> = all.into_iter().filter(|how| !alone(anew(*how))).collect();
    assert!(bad.is_empty(), "a socket was kept (above): {bad:?}");
}

/// Whether none of the sockets is left.
async fn anew(how: All) -> bool {
    let town = Town::new(&[1, 2]);
    town.talks_until("the pairs", |t| t.works(1, 0) && t.works(2, 0))
        .await;
    let (old, plane) = (town.here.sockets(), &town.here.plane);
    assert_eq!(old.len(), 2);
    town.here.overlays[0].a_stranger_knocks(1).await;
    let after: &[u8] = match how {
        All::Woke => {
            plane.request_rebuild("resume", true);
            &[1, 2]
        }
        All::WokeMeanwhile => {
            town.here.has_now(&[card(1)]);
            let began = Instant::now();
            while !plane.test_rebuilding() {
                assert!(began.elapsed() < LONG, "no rebuild");
                tokio::task::yield_now().await;
            }
            plane.request_rebuild("resume", true);
            &[1]
        }
        All::RouteMoved => {
            plane.test_route_moves(1);
            town.here.has_now(&[card(1)]);
            &[1]
        }
    };
    let closed = |_: &Town| old.iter().all(|(_, s)| s.strong_count() == 0);
    let began = Instant::now();
    while !closed(&town) && began.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(EVERY).await;
    }
    let open: Vec<_> = old.iter().filter(|(_, s)| s.strong_count() > 0).collect();
    println!("{how:?}: still open {open:?}");
    if !open.is_empty() {
        return false;
    }
    let since = town.sent();
    town.talks_until("the pair again", |t| t.works(1, since))
        .await;
    assert_eq!(
        town.here.overlays[0].told_last(),
        listens_on(after),
        "{how:?}"
    );
    true
}
