// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! A router's subnet may have the number of a network that this computer is in itself.
//!
//! * It IS that network: the computer is in the router's office. A route of ours would
//!   take the office away from it, and the router too, whose connection would go into
//!   itself. So it is left out.
//! * It is another one with the same number: the computer is at home. The route is the
//!   only way to the router's network then, so it goes in, and the computers at home are
//!   not reached as long as it is in.
//!
//! The addresses do not say which it is, but the view from outside does: behind the same
//! internet connection both have the same public address (what each learns by STUN, which
//! the netmap carries for a router). Where neither has one, as behind a firewall that
//! lets no UDP out, it is the same network as well. Two connections to the internet in
//! one office, or a VPN that takes this computer's traffic elsewhere, look like two
//! places: [`OwnLan`] is for them.
//!
//! A wrong route is worse than a late one: it takes the office away. So two different
//! addresses count only once the router, online, has said its own for [`UNSURE_FOR`]: after
//! a power cut the server may still have the one of before. It waits as long where only one
//! side's address is known, or ours may still be that of the place before. An address that
//! is lost for a moment, ours while the sockets are bound anew, a router's with each of its
//! joins, counts on until there is a new one or the computer has moved.
//!
//! What was found out stays until the computer's networks change: a line that gets a new
//! address each night shows it to the two ends some seconds apart. Only a computer that
//! has moved between two looks, into a network with the same number, is not seen to move,
//! and [`MOVED_UNSEEN`] is for it.
//!
//! Which networks the computer is in is in the one list of its adapters
//! ([`adapters::HERE`]). On a Windows PC under full load that takes many seconds, and the
//! loop does not wait for it: what was seen last counts until the list is there. Before
//! the first one no subnet goes in, for [`UNSURE_FOR`] at most.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::NetmapPeer;
use tokio::time::Instant;
use tracing::info;

use crate::overlay::adapters;
use crate::overlay::router::Cidr;

/// How long it takes before the addresses count as two places. Both ends have learnt a new
/// one by then: the sockets are bound anew every 30 s at most, and that takes some seconds.
pub(super) const UNSURE_FOR: Duration = Duration::from_secs(45);

/// The same where the router was in our own network, and the computer was not seen to move.
const MOVED_UNSEEN: Duration = Duration::from_secs(5 * 60);

/// The oldest list of the adapters. Only Windows says when it has changed. Elsewhere a
/// reading takes no time, and each look has one of its own.
pub(super) const LISTED: Duration = if cfg!(windows) {
    adapters::YOUNG
} else {
    Duration::from_millis(100)
};

/// `ROOMLERD_OVERLAY_OWN_LAN`: which network wins where both have the same number.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum OwnLan {
    /// As the view from outside says.
    #[default]
    Auto,
    /// `own`: always this computer's own.
    Own,
    /// `overlay`: always the router's.
    Overlay,
}

impl OwnLan {
    pub(super) fn from_env() -> Self {
        Self::parse(crate::env::node_env("OVERLAY_OWN_LAN").as_deref())
    }

    fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("own") => Self::Own,
            Some("overlay") => Self::Overlay,
            _ => Self::Auto,
        }
    }
}

/// What a subnet with our own network's number is. Of several routers that have it, the
/// last of these counts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Answer {
    Another,
    /// This computer has not said its networks yet.
    Unread,
    Unsure,
    Ours,
}

/// The public IPv4 addresses of these endpoints, sorted and without their ports.
fn public_v4s(endpoints: &[String]) -> Vec<Ipv4Addr> {
    let v4 = |e: &String| match e.parse() {
        Ok(SocketAddr::V4(at)) => Some(*at.ip()),
        _ => None,
    };
    let mut ips: Vec<_> = endpoints.iter().filter_map(v4).collect();
    ips.sort_unstable();
    ips.dedup();
    ips
}

/// What the netmap says of one peer's view from outside.
#[derive(Default)]
struct Said {
    /// Its last addresses. They count on while it says none.
    at: Vec<Ipv4Addr>,
    /// Since when it says them without a break, and is online.
    since: Option<Instant>,
    online: bool,
}

/// The view from outside on this computer and on its routers, and what follows from it.
#[derive(Default)]
pub(super) struct Outside {
    rule: OwnLan,
    /// The networks of ours at the last look that knew them. `None` while no router has a
    /// subnet.
    own: Option<Vec<Cidr>>,
    /// The first look that did not.
    unread: Option<Instant>,
    mine: Vec<Ipv4Addr>,
    /// The computer has moved, and `mine` may still be the address of before.
    moved: bool,
    /// Our exit node has our traffic, and what STUN says through it is its address.
    pub(super) on_exit: bool,
    /// Of every peer: one may offer its first subnet long after it came.
    peers: HashMap<ObjectId, Said>,
    /// What was found out of a router, until the computer moves. Never `Unsure`.
    found: HashMap<ObjectId, Answer>,
    /// Since when it looks otherwise than found out, or is not found out yet.
    doubt: HashMap<ObjectId, Instant>,
    answers: Vec<(Cidr, Answer)>,
}

impl Outside {
    pub(super) fn new(rule: OwnLan) -> Self {
        Self {
            rule,
            ..Self::default()
        }
    }

    /// Our own addresses have been asked for: this is what was learnt. Nothing is an
    /// address that is lost for a moment, unless the computer has moved.
    pub(super) fn seen_as(&mut self, endpoints: &[String]) {
        let mine = public_v4s(endpoints);
        if self.moved || !mine.is_empty() {
            self.mine = mine;
            self.moved = false;
        }
    }

    /// Is this subnet, a network of ours by its number, left out?
    pub(super) fn leaves_out(&self, cidr: &Cidr) -> bool {
        let answer = self.answers.iter().find(|(c, _)| c == cidr);
        answer.is_some_and(|(_, a)| *a != Answer::Another)
    }

    /// Look again: `own` are our networks now, and without them what was seen last counts.
    /// `None` where the same subnets are left out as before, else those that were not.
    pub(super) fn look(
        &mut self,
        own: Option<Vec<Cidr>>,
        peers: &HashMap<ObjectId, NetmapPeer>,
    ) -> Option<Vec<Cidr>> {
        let mut offered: Vec<(ObjectId, Cidr)> = Vec::new();
        for (id, peer) in peers {
            let routes = peer.routes.iter().filter_map(|r| Cidr::parse(r));
            let subnets = routes.filter(|c| !c.is_default_route());
            offered.extend(subnets.map(|c| (*id, c)));
        }
        let own = own.or_else(|| self.own.take());
        let unread = own.is_none() && !offered.is_empty() && self.rule != OwnLan::Overlay;
        let unread = unread.then(|| *self.unread.get_or_insert_with(Instant::now));
        self.unread = unread;
        let unread = unread.is_some_and(|since| since.elapsed() < UNSURE_FOR);
        let shared = |own: &[Cidr]| -> Vec<(ObjectId, Cidr)> {
            let both = offered.iter().filter(|(_, c)| own.contains(c));
            both.copied().collect()
        };
        let now = shared(own.as_deref().unwrap_or_default());
        // Only a network that a router has as well counts as a move: others come and go,
        // those of containers for one.
        if self
            .own
            .as_ref()
            .is_some_and(|before| shared(before) != now)
        {
            self.moved = true;
            self.peers.retain(|_, said| said.since.is_some());
            self.found.clear();
            self.doubt.clear();
        }
        self.own = own.filter(|_| !offered.is_empty());
        self.hear(peers);
        let shared_now = |id: &ObjectId| now.iter().any(|(n, _)| n == id);
        self.found.retain(|id, _| shared_now(id));
        self.doubt.retain(|id, _| shared_now(id));
        let mut answers: Vec<(Cidr, Answer)> = Vec::new();
        // Any subnet may be a network of ours then.
        for (router, cidr) in if unread { offered } else { now } {
            let answer = if unread {
                Answer::Unread
            } else {
                self.answer(router)
            };
            match answers.iter_mut().find(|(c, _)| *c == cidr) {
                Some((_, a)) => *a = answer.max(*a),
                None => answers.push((cidr, answer)),
            }
        }
        let before = std::mem::replace(&mut self.answers, answers);
        for (cidr, answer) in &self.answers {
            if !before.contains(&(*cidr, *answer)) {
                say(cidr, *answer);
            }
        }
        let out = |answers: &[(Cidr, Answer)]| -> Vec<Cidr> {
            let out = answers.iter().filter(|(_, a)| *a != Answer::Another);
            out.map(|(c, _)| *c).collect()
        };
        let (before, now) = (out(&before), out(&self.answers));
        let new: Vec<Cidr> = now
            .iter()
            .filter(|c| !before.contains(c))
            .copied()
            .collect();
        (!new.is_empty() || before.iter().any(|c| !now.contains(c))).then_some(new)
    }

    /// What the netmap says of the peers' addresses now.
    fn hear(&mut self, peers: &HashMap<ObjectId, NetmapPeer>) {
        self.peers.retain(|id, _| peers.contains_key(id));
        for (id, peer) in peers {
            let at = public_v4s(&peer.srflx_endpoints);
            let said = self.peers.entry(*id).or_default();
            said.online = peer.reachable;
            if at.is_empty() || !said.online {
                said.since = None;
            } else if said.since.is_none() || said.at != at {
                said.since = Some(Instant::now());
            }
            if !at.is_empty() {
                said.at = at;
            }
        }
    }

    /// Is this router in the network that we are in?
    fn answer(&mut self, router: ObjectId) -> Answer {
        match self.rule {
            OwnLan::Own => return Answer::Ours,
            OwnLan::Overlay => return Answer::Another,
            OwnLan::Auto => {}
        }
        let (mine, said) = (&self.mine, self.peers.entry(router).or_default());
        let same = mine.iter().any(|ip| said.at.contains(ip));
        if same || (mine.is_empty() && said.at.is_empty()) {
            self.doubt.remove(&router);
            // Ours may still be that of the place before.
            if same && !self.moved {
                self.found.insert(router, Answer::Ours);
            }
            return Answer::Ours;
        }
        let found = self.found.get(&router).copied();
        if found == Some(Answer::Another) {
            return Answer::Another;
        }
        // Our address of this place is not to be learnt then, and no time proves anything.
        if self.on_exit && (self.moved || mine.is_empty() || found.is_some()) {
            self.doubt.remove(&router);
            return found.unwrap_or(Answer::Unsure);
        }
        // Both are known, and ours is of this place.
        let two = !mine.is_empty() && !said.at.is_empty() && !self.moved;
        if !said.online || (found.is_some() && !two) {
            self.doubt.remove(&router);
            return found.unwrap_or(Answer::Unsure);
        }
        let doubt = *self.doubt.entry(router).or_insert_with(Instant::now);
        let (since, lasts) = match said.since {
            _ if found.is_some() => (doubt, MOVED_UNSEEN),
            Some(since) if two => (since, UNSURE_FOR),
            _ => (doubt, UNSURE_FOR),
        };
        if since.elapsed() < lasts {
            return found.unwrap_or(Answer::Unsure);
        }
        self.doubt.remove(&router);
        self.found.insert(router, Answer::Another);
        Answer::Another
    }
}

fn say(cidr: &Cidr, answer: Answer) {
    match answer {
        Answer::Ours => info!(
            %cidr,
            "overlay: subnet route left out: this computer is in that network itself and \
             reaches it directly"
        ),
        Answer::Unread => info!(
            %cidr,
            "overlay: subnet route waits: this computer has not said yet which networks it is in"
        ),
        Answer::Unsure => info!(
            %cidr,
            "overlay: subnet route waits: this computer's own network has the same number, \
             and whether it is the same one is not known yet"
        ),
        Answer::Another => info!(
            %cidr,
            "overlay: this computer's own network has the same number as the router's: the \
             router's is reached, and the computers in its own one are not as long as the \
             route is in (ROOMLERD_OVERLAY_OWN_LAN=own turns it round)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFICE: &str = "203.0.113.20:4711";
    const HOME: &str = "203.0.113.30:4711";
    const LAN: &str = "10.77.0.0/24";

    fn nets(nets: &[&str]) -> Vec<Cidr> {
        nets.iter().map(|c| Cidr::parse(c).unwrap()).collect()
    }

    /// Routers with the subnet, each with what it is seen as.
    fn routers(seen: &[&[&str]]) -> HashMap<ObjectId, NetmapPeer> {
        let one = |(n, seen): (usize, &&[&str])| {
            let id = ObjectId::from_bytes([n as u8 + 1; 12]);
            let peer = serde_json::json!({
                "node_id": id.to_hex(),
                "overlay_ip": "192.0.2.1",
                "name": "router",
                "wg_public_key": "",
                "endpoints": [],
                "srflx_endpoints": seen,
                "routes": [LAN],
                "reachable": true,
            });
            (id, serde_json::from_value::<NetmapPeer>(peer).unwrap())
        };
        seen.iter().enumerate().map(one).collect()
    }

    fn seen(endpoints: &[&str]) -> Vec<String> {
        endpoints.iter().map(|e| e.to_string()).collect()
    }

    /// One computer, and what it is told. `true`: the subnet is left out.
    struct Seen(Outside);

    impl Seen {
        fn new(mine: &[&str]) -> Self {
            let mut view = Outside::new(OwnLan::Auto);
            view.seen_as(&seen(mine));
            Self(view)
        }
        fn is_in(&mut self, own: &[&str], router: &[&str]) -> bool {
            self.look(own, router, true)
        }
        /// At home or in the office, and the router is not online.
        fn without_it(&mut self, router: &[&str]) -> bool {
            self.look(&[LAN], router, false)
        }
        fn look(&mut self, own: &[&str], router: &[&str], online: bool) -> bool {
            let mut peers = routers(&[router]);
            peers.values_mut().for_each(|p| p.reachable = online);
            self.0.look(Some(nets(own)), &peers);
            self.0.leaves_out(&nets(&[LAN])[0])
        }
    }

    async fn passes() {
        tokio::time::advance(UNSURE_FOR).await;
    }

    async fn almost(time: Duration) {
        tokio::time::advance(time - Duration::from_secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_view_from_outside_is_the_same_network() {
        // At once, and once the addresses had time to be known.
        for (what, mine, router, at_once, later) in [
            ("the same", &[OFFICE][..], &[OFFICE][..], true, true),
            (
                "another port",
                &["203.0.113.20:5"][..],
                &[OFFICE][..],
                true,
                true,
            ),
            ("one of two", &[HOME, OFFICE][..], &[OFFICE][..], true, true),
            ("another one", &[HOME][..], &[OFFICE][..], true, false),
            ("neither has one", &[][..], &[][..], true, true),
            ("only ours", &[HOME][..], &[][..], true, false),
            ("only the router's", &[][..], &[OFFICE][..], true, false),
        ] {
            let mut pc = Seen::new(mine);
            assert_eq!(pc.is_in(&[LAN], router), at_once, "{what}");
            passes().await;
            assert_eq!(pc.is_in(&[LAN], router), later, "{what}, later");
            assert!(!pc.is_in(&["192.168.7.0/24"], router), "{what}: elsewhere");
            for (rule, out) in [(OwnLan::Own, true), (OwnLan::Overlay, false)] {
                let mut view = Outside::new(rule);
                view.seen_as(&seen(mine));
                view.look(Some(nets(&[LAN])), &routers(&[router]));
                assert_eq!(view.leaves_out(&nets(&[LAN])[0]), out, "{what}: {rule:?}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_that_is_lost_for_a_moment_changes_nothing() {
        for (what, mine, out) in [("the office", OFFICE, true), ("home", HOME, false)] {
            let mut pc = Seen::new(&[mine]);
            pc.is_in(&[LAN], &[OFFICE]);
            passes().await;
            assert_eq!(pc.is_in(&[LAN], &[OFFICE]), out, "{what}");
            pc.0.seen_as(&[]);
            assert_eq!(pc.is_in(&[LAN], &[OFFICE]), out, "{what}: ours is lost");
            assert_eq!(pc.is_in(&[LAN], &[]), out, "{what}: both are");
            assert_eq!(pc.without_it(&[]), out, "{what}: the router is");
            passes().await;
            assert_eq!(pc.is_in(&[LAN], &[]), out, "{what}: for long");
            // Networks that no router has come and go.
            assert_eq!(
                pc.is_in(&[LAN, "198.51.100.0/24"], &[]),
                out,
                "{what}: a bridge"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn from_the_office_to_home_and_back() {
        let mut pc = Seen::new(&[OFFICE]);
        assert!(pc.is_in(&[LAN], &[OFFICE]), "the office");
        passes().await;
        assert!(!pc.is_in(&[], &[OFFICE]), "under way");
        assert!(
            pc.is_in(&[LAN], &[OFFICE]),
            "home, the address is still the office's"
        );
        pc.0.seen_as(&seen(&[HOME]));
        assert!(!pc.is_in(&[LAN], &[OFFICE]), "home");
        assert!(!pc.is_in(&[], &[OFFICE]), "under way again");
        assert!(
            pc.is_in(&[LAN], &[OFFICE]),
            "the office, the address is still home's"
        );
        pc.0.seen_as(&seen(&[OFFICE]));
        passes().await;
        assert!(pc.is_in(&[LAN], &[OFFICE]), "the office again");

        // Home again, where no UDP goes out: nothing new is learnt.
        pc.is_in(&[], &[OFFICE]);
        pc.0.seen_as(&[]);
        assert!(pc.is_in(&[LAN], &[OFFICE]), "home without an address");
        passes().await;
        assert!(
            !pc.is_in(&[LAN], &[OFFICE]),
            "home without an address, later"
        );
    }

    /// An exit node is in use and our address of this place is not known: nothing is found
    /// out until it is off, and then as ever.
    #[tokio::test(start_paused = true)]
    async fn a_move_on_an_exit_is_not_found_out() {
        for (what, before, now, out) in [
            ("home to the office", HOME, OFFICE, true),
            ("the office to home", OFFICE, HOME, false),
        ] {
            let on_it = async || {
                let mut pc = Seen::new(&[before]);
                pc.is_in(&[LAN], &[OFFICE]);
                passes().await;
                pc.0.on_exit = true;
                assert_eq!(pc.is_in(&[LAN], &[OFFICE]), !out, "{what}: before");
                pc.is_in(&[], &[OFFICE]);
                for minute in 0..10 {
                    assert!(pc.is_in(&[LAN], &[OFFICE]), "{what}: {minute} min");
                    tokio::time::advance(Duration::from_secs(60)).await;
                }
                pc.0.on_exit = false;
                assert!(pc.is_in(&[LAN], &[OFFICE]), "{what}: the exit is off");
                pc
            };
            let mut pc = on_it().await;
            pc.0.seen_as(&seen(&[now]));
            assert_eq!(pc.is_in(&[LAN], &[OFFICE]), out, "{what}: ours is learnt");
            passes().await;
            assert_eq!(pc.is_in(&[LAN], &[OFFICE]), out, "{what}: later");

            let mut pc = on_it().await;
            almost(UNSURE_FOR).await;
            assert!(
                pc.is_in(&[LAN], &[OFFICE]),
                "{what}: it may still be learnt"
            );
        }
        // Nobody moves: our own was not known before, or the office's line has a new one.
        for (what, mine, router) in [("none", &[][..], OFFICE), ("a new one", &[OFFICE], HOME)] {
            let mut pc = Seen::new(mine);
            pc.is_in(&[LAN], mine);
            pc.0.on_exit = true;
            for minute in 0..10 {
                assert!(pc.is_in(&[LAN], &[router]), "{what}: {minute} min");
                tokio::time::advance(Duration::from_secs(60)).await;
            }
            pc.0.on_exit = false;
            pc.0.seen_as(&seen(&[router]));
            assert!(pc.is_in(&[LAN], &[router]), "{what}: the office");
        }
    }

    /// The office's line gets a new address, and the two ends learn it one after the other.
    #[tokio::test(start_paused = true)]
    async fn a_new_address_of_the_office_is_still_the_office() {
        for (what, mine, router) in [("we are first", HOME, OFFICE), ("it is", OFFICE, HOME)] {
            let mut pc = Seen::new(&[OFFICE]);
            assert!(pc.is_in(&[LAN], &[OFFICE]), "{what}");
            pc.0.seen_as(&seen(&[mine]));
            assert!(pc.is_in(&[LAN], &[router]), "{what}: at once");
            almost(MOVED_UNSEEN).await;
            assert!(pc.is_in(&[LAN], &[router]), "{what}: for minutes");
            pc.0.seen_as(&seen(&[HOME]));
            assert!(pc.is_in(&[LAN], &[HOME]), "{what}: both have it");

            // The router's word is what was there before, and it is not online.
            pc.0.seen_as(&seen(&[OFFICE]));
            for _ in 0..3 {
                almost(MOVED_UNSEEN).await;
                assert!(pc.without_it(&[HOME]), "{what}: the router is off");
            }
            // Nobody saw the computer move: two addresses for long are two places.
            assert!(pc.is_in(&[LAN], &[HOME]), "{what}: it is on again");
            almost(MOVED_UNSEEN).await;
            assert!(pc.is_in(&[LAN], &[HOME]), "{what}: it may be the office's");
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(!pc.is_in(&[LAN], &[HOME]), "{what}: two places");
        }
    }

    /// The office after a power cut: the computer is on first, and the server says of the
    /// router what was true before.
    #[tokio::test(start_paused = true)]
    async fn a_routers_address_counts_once_it_has_stood() {
        let mut pc = Seen::new(&[HOME]);
        for _ in 0..3 {
            assert!(pc.without_it(&[OFFICE]), "the router is off");
            passes().await;
        }
        assert!(pc.is_in(&[LAN], &[OFFICE]), "it comes");
        almost(UNSURE_FOR).await;
        assert!(pc.is_in(&[LAN], &[]), "it is on, and has not asked yet");
        assert!(pc.is_in(&[LAN], &["203.0.113.40:5"]), "another one");
        almost(UNSURE_FOR).await;
        assert!(pc.is_in(&[LAN], &["203.0.113.40:5"]), "not for long enough");
        assert!(pc.is_in(&[LAN], &[HOME]), "the office's");
        passes().await;
        assert!(pc.is_in(&[LAN], &[HOME]), "and it stays");
    }

    /// A subnet that is offered for the first time by a router we have known for a while:
    /// its address has stood already.
    #[tokio::test(start_paused = true)]
    async fn an_address_is_known_before_the_first_subnet() {
        let mut view = Outside::new(OwnLan::Auto);
        view.seen_as(&seen(&[HOME]));
        let (lan, offers) = (nets(&[LAN]), routers(&[&[OFFICE]]));
        let in_it = || Some(lan.clone());
        let mut none = offers.clone();
        none.values_mut().for_each(|p| p.routes.clear());
        assert_eq!(view.look(Some(vec![]), &none), None);
        passes().await;
        assert_eq!(view.look(in_it(), &offers), None, "never left out");
        assert!(!view.leaves_out(&lan[0]));
    }

    #[tokio::test(start_paused = true)]
    async fn one_router_in_our_network_is_enough() {
        let mut view = Outside::new(OwnLan::Auto);
        view.seen_as(&seen(&[OFFICE]));
        let lan = nets(&[LAN]);
        let in_it = || Some(lan.clone());
        let both = routers(&[&[HOME], &[OFFICE]]);
        assert_eq!(view.look(in_it(), &both), Some(lan.clone()));
        assert!(view.leaves_out(&lan[0]));
        assert_eq!(view.look(in_it(), &both), None, "nothing new");
        let other = routers(&[&[HOME]]);
        assert_eq!(view.look(in_it(), &other), None, "it waits");
        passes().await;
        assert_eq!(view.look(in_it(), &other), Some(vec![]), "it goes in");
        assert_eq!(
            view.look(in_it(), &HashMap::new()),
            None,
            "no subnet at all"
        );
    }

    /// A computer that does not say which networks it is in: what it said last counts, and
    /// before the first time nothing goes in, but not for good.
    #[tokio::test(start_paused = true)]
    async fn networks_that_are_not_read_yet() {
        let (lan, far) = (nets(&[LAN])[0], nets(&["10.9.0.0/16"])[0]);
        let mut offers = routers(&[&[OFFICE]]);
        let all = ["0.0.0.0/0".to_string(), LAN.into(), far.to_string()];
        offers.values_mut().for_each(|p| p.routes = all.to_vec());
        for (what, home) in [("the office", OFFICE), ("another place", HOME)] {
            let mut view = Outside::new(OwnLan::Auto);
            view.seen_as(&seen(&[home]));
            assert_eq!(view.look(None, &offers).map(|new| new.len()), Some(2));
            assert!(view.leaves_out(&lan) && view.leaves_out(&far), "{what}");
            assert_eq!(view.look(Some(vec![lan]), &offers), Some(vec![]), "{what}");
            assert!(view.leaves_out(&lan) && !view.leaves_out(&far), "{what}");
            // Not again: what it said stays, for the same subnets and for new ones.
            assert_eq!(view.look(None, &offers), None, "{what}");
            let mut more = routers(&[&[OFFICE], &[OFFICE]]);
            more.values_mut().for_each(|p| p.routes = all.to_vec());
            assert_eq!(view.look(None, &more), None, "{what}");
            assert!(view.leaves_out(&lan) && !view.leaves_out(&far), "{what}");

            let mut view = Outside::new(OwnLan::Auto);
            view.look(None, &offers);
            almost(UNSURE_FOR).await;
            assert_eq!(
                view.look(None, &offers),
                None,
                "{what}: it may still say it"
            );
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(
                view.look(None, &offers),
                Some(vec![]),
                "{what}: it never does"
            );
        }
        let mut view = Outside::new(OwnLan::Overlay);
        assert_eq!(view.look(None, &offers), None, "the router's in any case");
    }

    #[test]
    fn the_switch_has_three_meanings() {
        for (value, rule) in [
            (None, OwnLan::Auto),
            (Some("auto"), OwnLan::Auto),
            (Some("yes?"), OwnLan::Auto),
            (Some(" Own "), OwnLan::Own),
            (Some("overlay"), OwnLan::Overlay),
        ] {
            assert_eq!(OwnLan::parse(value), rule, "{value:?}");
        }
    }
}
