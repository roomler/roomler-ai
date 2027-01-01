// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-171 — what an exit node's default route leaves out follows the server's name.
//!
//! A start can stand on one address of the server before any lookup has answered, and
//! the overlay begins with that one alone. Each cell here is the gate's own pass
//! (`reconcile_exit_routing`), as the sweep makes it every few seconds, over a device
//! that writes down every route call and changes nothing.

use super::route_guard::{
    ExitRoutingState, SERVER_ADDRESS_KEPT, SERVER_ADDRESSES, SPLIT_DEFAULT_V4, SPLIT_DEFAULT_V6,
};
use super::tests::{ExemptionTun, exit_np, exit_oid};
use super::*;
use crate::ctl_dns;

/// The server's address that a start stands on, and two that a lookup names. A cell whose
/// connection stands on the first has one of its own there: what is in use is known to the
/// whole process, and the other cells run beside it.
const KEPT: &str = "203.0.113.7";
const ONE: &str = "203.0.113.21";
const TWO: &str = "203.0.113.22";

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

fn at(address: &str) -> SocketAddr {
    SocketAddr::new(ip(address), 8443)
}

/// What a start writes whose list is `address`: its pin, and then the halves of the
/// exit's default route.
fn first_writes(address: &str) -> Vec<String> {
    let halves = SPLIT_DEFAULT_V4.iter().chain(SPLIT_DEFAULT_V6.iter());
    let halves = halves.map(|half| format!("add {half}"));
    std::iter::once(format!("pin {address}"))
        .chain(halves)
        .collect()
}

/// A host that uses an exit node, and its server is `name`.
struct Host {
    name: &'static str,
    rt: OverlayRuntime,
    wg: WgDevice,
    tun: Arc<ExemptionTun>,
    exit: ObjectId,
    peers: HashMap<ObjectId, NetmapPeer>,
    by_node: HashMap<ObjectId, Installed>,
    state: ExitRoutingState,
}

impl Host {
    /// `first` is the list that the overlay starts with.
    fn started_with(first: &[&str], name: &'static str) -> Self {
        let keys = WgKeypair::generate();
        let (out, _) = mpsc::channel::<ClientMsg>(16);
        let tun = ExemptionTun::new();
        let device: TunFactory = {
            let tun = tun.clone();
            Box::new(move |_, _, _| Ok(tun.clone() as Arc<dyn TunIo>))
        };
        let exit = exit_oid(0x71);
        let first = first.iter().map(|a| ip(a)).collect();
        let rt = OverlayRuntime::new_relay(keys.clone(), out, device, 1280)
            .with_exit_node(Some(exit.to_hex()), first)
            .with_exit_server_names(vec![name.to_string()]);
        let direct = Installed::base(
            [7u8; 32],
            Ipv4Addr::new(100, 64, 0, 1),
            DirectTier::Lan,
            Instant::now(),
        );
        Self {
            name,
            rt,
            wg: WgDevice::new(keys.secret.clone()).0,
            tun,
            exit,
            peers: HashMap::from([(exit, exit_np(exit, "exit-a", vec!["0.0.0.0/0".into()]))]),
            by_node: HashMap::from([(exit, direct)]),
            state: ExitRoutingState::default(),
        }
    }

    /// Another peer's link goes over a relay at `address`.
    fn relay_at(&mut self, address: &str) {
        let by_relay = Installed {
            relay_dst: Some(at(address)),
            ..Installed::base(
                [8u8; 32],
                Ipv4Addr::new(100, 64, 0, 2),
                DirectTier::Relay,
                Instant::now(),
            )
        };
        self.by_node.insert(exit_oid(0x72), by_relay);
    }

    /// One pass, and what it wrote, in its order. The pins of one pass have none among
    /// them, so they are sorted.
    async fn pass(&mut self) -> Vec<String> {
        let device: Arc<dyn TunIo> = self.tun.clone();
        self.rt
            .reconcile_exit_routing(
                &mut self.wg,
                &device,
                &self.by_node,
                &self.peers,
                &mut self.state,
            )
            .await;
        let mut wrote = self.tun.take_calls();
        wrote.retain(|call| !call.starts_with("recheck"));
        let pins = wrote.iter().take_while(|c| c.starts_with("pin")).count();
        wrote[..pins].sort();
        wrote
    }

    /// This one address cannot be pinned, or can again.
    fn refuses(&self, address: Option<&str>) {
        *self.tun.refused.lock().unwrap() = address.map(ip).into_iter().collect();
    }

    /// A lookup of the server's name has answered.
    fn answered(&self, addresses: &[&str]) {
        let addresses: Vec<_> = addresses.iter().map(|a| at(a)).collect();
        ctl_dns::remember(self.name, &addresses);
    }
}

/// The time passes that an address is kept for after its last use.
async fn later() {
    tokio::time::advance(SERVER_ADDRESS_KEPT).await;
}

/// The start of #3473 on a busy computer: the connection stands on the address of
/// before, and the lookup answers later with two others. All three are left out of the
/// exit's route from then on, and the one of before for as long as the connection stands
/// on it.
#[tokio::test(start_paused = true)]
async fn a_later_lookup_s_addresses_are_left_out_too() {
    const NAME: &str = "server.t5576follow.invalid:8443";
    const KEPT: &str = "203.0.113.8";
    ctl_dns::reached(NAME, at(KEPT));
    let connection = ctl_dns::stands_on(ip(KEPT));
    let relay = ctl_dns::stands_on(ip(KEPT));
    let mut host = Host::started_with(&[KEPT], NAME);
    assert_eq!(host.pass().await, first_writes(KEPT));

    host.answered(&[TWO, ONE]);
    let wrote = host.pass().await;
    assert_eq!(wrote, [format!("pin {ONE}"), format!("pin {TWO}")]);
    assert_eq!(
        host.state.exemptions,
        HashSet::from([ip(KEPT), ip(ONE), ip(TWO)])
    );

    // However long the connection stands there, and `/derp` after it.
    for in_use in [connection, relay] {
        for _ in 0..3 {
            later().await;
            assert!(host.pass().await.is_empty(), "a connection stands on it");
        }
        drop(in_use);
    }
    assert!(
        host.pass().await.is_empty(),
        "a dial can be on its way there"
    );
    later().await;
    assert_eq!(host.pass().await, [format!("unpin {KEPT}")]);
    assert_eq!(host.state.exemptions, HashSet::from([ip(ONE), ip(TWO)]));
    later().await;
    assert!(host.pass().await.is_empty(), "and that is the end of it");
}

/// The new addresses go in before the old one comes out, and while one of them cannot go
/// in, the old one stays. The exit stands all the while.
#[tokio::test(start_paused = true)]
async fn an_address_is_taken_out_last() {
    const NAME: &str = "server.t5576order.invalid:8443";
    for refused in [None, Some(TWO)] {
        ctl_dns::remember(NAME, &[at(KEPT)]);
        let mut host = Host::started_with(&[KEPT], NAME);
        host.pass().await;
        later().await;
        host.answered(&[ONE, TWO]);
        host.refuses(refused);
        let (one, two) = (format!("pin {ONE}"), format!("pin {TWO}"));
        let mut wanted = vec![one, two.clone()];
        if refused.is_some() {
            assert_eq!(host.pass().await, wanted);
            later().await;
            assert_eq!(
                host.pass().await,
                std::slice::from_ref(&two),
                "the old one stays"
            );
            assert!(host.state.exemptions.contains(&ip(KEPT)));
            host.refuses(None);
            wanted = vec![two];
        }
        wanted.push(format!("unpin {KEPT}"));
        assert_eq!(host.pass().await, wanted);
        assert!(host.state.split_default_installed);
    }
}

/// An address that only a lookup has named cannot be pinned: the exit goes in without it,
/// and one that stands stays, for a person's traffic would leave by the uplink. The
/// address is tried again at every pass and goes in once it can. The log says it once.
#[tokio::test(start_paused = true)]
async fn an_address_that_only_a_lookup_named_never_holds_the_exit_back() {
    const NAME: &str = "server.t5576refused.invalid:8443";
    let (said, _guard) = crate::overlay::said::Lines::start();
    for stands in [true, false] {
        ctl_dns::remember(NAME, &[at(KEPT)]);
        let mut host = Host::started_with(&[KEPT], NAME);
        if stands {
            host.pass().await;
        }
        host.answered(&[ONE, TWO]);
        host.refuses(Some(ONE));
        for _ in 0..3 {
            let wrote = host.pass().await;
            assert!(
                !wrote.iter().any(|call| call.starts_with("del")),
                "{wrote:?}"
            );
            assert!(wrote.contains(&format!("pin {ONE}")), "{wrote:?}");
            assert!(host.state.split_default_installed, "stood before: {stands}");
            assert_eq!(host.state.withheld_reason, None);
        }
        assert_eq!(host.state.exemptions, HashSet::from([ip(KEPT), ip(TWO)]));
        host.refuses(None);
        assert_eq!(host.pass().await, [format!("pin {ONE}")]);
        assert!(host.pass().await.is_empty());
    }
    assert_eq!(
        said.with("could not pin an address").len(),
        2,
        "once for each"
    );
    assert!(said.with("withholding").is_empty());
}

/// What the exit cannot do without holds it back when it cannot be pinned: an address that
/// a connection stands on, although only a lookup has named it; one of the list that the
/// overlay started with; and a relay's.
#[tokio::test(start_paused = true)]
async fn an_address_the_exit_cannot_do_without_holds_it_back() {
    const NAME: &str = "server.t5576must.invalid:8443";
    const STOOD_ON: &str = "203.0.113.10";
    ctl_dns::remember(NAME, &[at(KEPT), at(STOOD_ON)]);
    let mut host = Host::started_with(&[KEPT], NAME);
    host.refuses(Some(STOOD_ON));
    host.pass().await;
    assert!(host.state.split_default_installed, "nobody stands there");
    let connection = ctl_dns::stands_on(ip(STOOD_ON));
    let wrote = host.pass().await;
    let half = format!("del {}", SPLIT_DEFAULT_V4[0]);
    assert!(wrote.contains(&half), "{wrote:?}");
    assert!(!host.state.split_default_installed);
    let why = host.state.withheld_reason.clone().unwrap();
    assert!(why.contains(STOOD_ON), "{why}");
    drop(connection);
    host.pass().await;
    assert!(host.state.split_default_installed);

    for (refused, of) in [(KEPT, "the start's list"), (TWO, "a relay")] {
        let mut host = Host::started_with(&[KEPT], NAME);
        host.relay_at(TWO);
        host.refuses(Some(refused));
        host.pass().await;
        assert!(!host.state.split_default_installed, "{of}");
        let why = host.state.withheld_reason.clone().unwrap();
        assert!(why.contains(refused), "{why}");
        host.refuses(None);
        host.pass().await;
        assert!(host.state.split_default_installed, "{of}");
    }
}

/// Nobody ever answers for the name: the list stays what it was, and nothing is written.
#[tokio::test(start_paused = true)]
async fn a_lookup_that_never_answers_leaves_the_list_as_it_is() {
    const NAME: &str = "server.t5576silent.invalid:8443";
    // One start stands on an address of before. The other's name is not known at all.
    for known in [false, true] {
        if known {
            ctl_dns::reached(NAME, at(KEPT));
        }
        let mut host = Host::started_with(&[KEPT], NAME);
        assert_eq!(host.pass().await, first_writes(KEPT));
        for _ in 0..5 {
            later().await;
            assert!(host.pass().await.is_empty());
        }
        assert_eq!(host.state.exemptions, HashSet::from([ip(KEPT)]));
    }
}

/// A server with one address: its route is written once, however often a lookup names it.
#[tokio::test(start_paused = true)]
async fn a_name_with_one_address_is_written_once() {
    const NAME: &str = "server.t5576one.invalid:8443";
    ctl_dns::reached(NAME, at(ONE));
    let mut host = Host::started_with(&[ONE], NAME);
    let mut wrote = Vec::new();
    for _ in 0..20 {
        host.answered(&[ONE]);
        wrote.extend(host.pass().await);
        later().await;
    }
    assert_eq!(wrote, first_writes(ONE));
}

/// A name server that gives another part of a longer list each time: ten answers of two
/// addresses out of three, as far apart as lookups are at most often. Each address is
/// written once, and none comes and goes.
#[tokio::test(start_paused = true)]
async fn answers_in_turn_write_each_address_once() {
    const NAME: &str = "server.t5576turns.invalid:8443";
    ctl_dns::reached(NAME, at(KEPT));
    let mut host = Host::started_with(&[KEPT], NAME);
    let mut wrote = Vec::new();
    for turn in 0..10 {
        let all = [KEPT, ONE, TWO];
        host.answered(&[all[turn % 3], all[(turn + 1) % 3]]);
        for _ in 0..3 {
            wrote.extend(host.pass().await);
            tokio::time::advance(ctl_dns::TTL / 3).await;
        }
    }
    wrote.retain(|call| call.contains("pin"));
    wrote.sort();
    assert_eq!(wrote, [ONE, TWO, KEPT].map(|a| format!("pin {a}")));
}

/// The list has a bound, whatever a name server says: those that were named longest ago
/// go first. The address that a connection stands on is not among them. An answer that
/// names all of them again moves nothing.
#[tokio::test(start_paused = true)]
async fn a_name_with_ever_new_addresses_has_a_bound() {
    const NAME: &str = "server.t5576many.invalid:8443";
    const KEPT: &str = "203.0.113.9";
    ctl_dns::reached(NAME, at(KEPT));
    let _connection = ctl_dns::stands_on(ip(KEPT));
    let mut host = Host::started_with(&[KEPT], NAME);
    let many = many(1..=30);
    for (n, address) in many.iter().enumerate() {
        host.answered(&[address]);
        host.pass().await;
        assert_eq!(host.state.exemptions.len(), SERVER_ADDRESSES.min(n + 2));
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    let mut last: HashSet<_> = many[30 - (SERVER_ADDRESSES - 1)..]
        .iter()
        .map(|a| ip(a))
        .collect();
    last.insert(ip(KEPT));
    assert_eq!(host.state.exemptions, last);

    host.answered(&many.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(host.pass().await.is_empty());
    assert_eq!(host.state.exemptions, last);
}

/// Many addresses of the server's. Each cell has its own, as one of them stands on some.
fn many(which: std::ops::RangeInclusive<usize>) -> Vec<String> {
    which.map(|n| format!("198.51.100.{n}")).collect()
}

/// One answer with more addresses than the bound: the first ones of it are pinned, and
/// the same answer in another order moves no route. The log says once how many are left
/// out. What a connection stands on is pinned in every case, for one that goes then, and
/// also where these alone are more than the bound.
#[tokio::test(start_paused = true)]
async fn one_long_answer_has_the_bound_too() {
    const NAME: &str = "server.t5576long.invalid:8443";
    let (said, _guard) = crate::overlay::said::Lines::start();
    let many = many(41..=60);
    let mut order: Vec<&str> = many.iter().rev().map(String::as_str).collect();
    let first: HashSet<_> = order[..SERVER_ADDRESSES].iter().map(|a| ip(a)).collect();
    ctl_dns::remember(NAME, &[at(order[0])]);
    let mut host = Host::started_with(&[order[0]], NAME);
    for turn in 0..20 {
        host.answered(&order);
        let wrote = host.pass().await;
        assert!(turn == 0 || wrote.is_empty(), "{turn}: {wrote:?}");
        assert_eq!(host.state.exemptions, first);
        order.rotate_left(7);
        tokio::time::advance(ctl_dns::TTL).await;
    }
    let left_out = said.with("more addresses than are exempted");
    assert_eq!(left_out.len(), 1, "{left_out:?}");
    assert!(left_out[0].text.contains("left_out=4"), "{left_out:?}");

    // A dial went to one that was left out, and stands there.
    let late = order.iter().find(|a| !first.contains(&ip(a))).unwrap();
    let connection = ctl_dns::stands_on(ip(late));
    let wrote = host.pass().await;
    assert_eq!(wrote[0], format!("pin {late}"));
    assert!(
        wrote.len() == 2 && wrote[1].starts_with("unpin"),
        "{wrote:?}"
    );
    assert_eq!(host.state.exemptions.len(), SERVER_ADDRESSES);

    let mut all: Vec<_> = order[..=SERVER_ADDRESSES].iter().map(|a| ip(a)).collect();
    all.push(ip(late));
    let connections: Vec<_> = all.iter().map(|a| ctl_dns::stands_on(*a)).collect();
    host.pass().await;
    let in_use: HashSet<_> = all.into_iter().collect();
    assert!(in_use.len() > SERVER_ADDRESSES);
    assert_eq!(host.state.exemptions, in_use);
    host.answered(&[ONE]);
    for _ in 0..3 {
        later().await;
        assert!(host.pass().await.is_empty(), "named or not");
    }
    drop((connection, connections));
    host.pass().await;
    assert_eq!(host.state.exemptions.len(), SERVER_ADDRESSES);
    assert!(host.state.exemptions.contains(&ip(ONE)));
}

/// The bound holds while a new address cannot go in, too: the old ones stay as far as
/// there is room for them.
#[tokio::test(start_paused = true)]
async fn the_bound_holds_while_a_new_address_cannot_go_in() {
    const NAME: &str = "server.t5576room.invalid:8443";
    let many = many(81..=80 + SERVER_ADDRESSES);
    let all: Vec<&str> = many.iter().map(String::as_str).collect();
    ctl_dns::remember(NAME, &[at(all[0])]);
    let mut host = Host::started_with(&all[..1], NAME);
    host.answered(&all);
    host.pass().await;
    assert_eq!(host.state.exemptions.len(), SERVER_ADDRESSES);
    host.refuses(Some(ONE));
    host.answered(&[ONE]);
    later().await;
    assert_eq!(host.pass().await, [format!("pin {ONE}")], "all have room");
    host.answered(&[ONE, TWO]);
    host.pass().await;
    assert_eq!(host.state.exemptions.len(), SERVER_ADDRESSES);
    assert!(host.state.exemptions.contains(&ip(TWO)));
    host.refuses(None);
    host.pass().await;
    assert_eq!(host.state.exemptions, HashSet::from([ip(ONE), ip(TWO)]));
}

/// A lookup that went through the exit can be answered there by a name server of the
/// organisation's, with an address of the exit's own network. Pinned to this host's
/// uplink it would lead nowhere, for the server as for everything else at that address,
/// so it is not taken and nothing gives way to it. Not after the exit was away either.
/// A public address is the same machine from everywhere.
#[tokio::test(start_paused = true)]
async fn an_address_of_the_exit_s_own_network_is_not_taken() {
    const NAME: &str = "server.t5576inside.invalid:8443";
    ctl_dns::reached(NAME, at(KEPT));
    let mut host = Host::started_with(&[KEPT], NAME);
    host.pass().await;
    for inside in ["10.0.0.7", "100.64.0.9", "fd00:9::7", "0.0.0.0"] {
        host.answered(&[inside]);
        for _ in 0..2 {
            assert!(host.pass().await.is_empty(), "{inside}");
            later().await;
        }
    }
    host.answered(&["10.0.0.7"]);
    let exit = host.peers.remove(&host.exit).unwrap();
    host.pass().await;
    assert!(!host.state.split_default_installed && host.state.through_exit.is_none());
    host.peers.insert(host.exit, exit);
    later().await;
    host.pass().await;
    assert!(host.state.split_default_installed);
    assert_eq!(host.state.exemptions, HashSet::from([ip(KEPT)]));

    host.answered(&["10.0.0.7", ONE]);
    assert_eq!(host.pass().await, [format!("pin {ONE}")]);
}

/// A server on a private network, looked up before any exit had the default route: this
/// host's own name server has answered, and its addresses are taken like any other. But
/// for the one that some name servers give for "none".
#[tokio::test(start_paused = true)]
async fn an_address_of_this_host_s_own_network_is_taken() {
    const NAME: &str = "server.t5576lan.invalid:8443";
    ctl_dns::reached(NAME, at("10.0.0.6"));
    let mut host = Host::started_with(&["10.0.0.6"], NAME);
    // Another cell of this process can have its exit in just now.
    let since = Instant::now();
    loop {
        host.answered(&["10.0.0.6", "10.0.0.7", "0.0.0.0"]);
        if !ctl_dns::addresses(NAME).through_exit {
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    host.pass().await;
    let both = HashSet::from([ip("10.0.0.6"), ip("10.0.0.7")]);
    assert_eq!(host.state.exemptions, both);
}

/// The server has left an address that a relay's link still goes to.
#[tokio::test(start_paused = true)]
async fn a_relay_s_address_stays_when_the_server_leaves_it() {
    const NAME: &str = "server.t5576relay.invalid:8443";
    ctl_dns::reached(NAME, at(KEPT));
    let mut host = Host::started_with(&[KEPT], NAME);
    host.relay_at(KEPT);
    host.pass().await;
    later().await;
    host.answered(&[ONE]);
    assert_eq!(host.pass().await, [format!("pin {ONE}")]);
    later().await;
    assert!(host.pass().await.is_empty());
    assert!(host.state.exemptions.contains(&ip(KEPT)));
}
