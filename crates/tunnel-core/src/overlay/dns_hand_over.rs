// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5308 — on a Mac the MagicDNS resolver leaves port 53 to macOS.
//!
//! macOS answers the DNS of its virtual machines' shared network from
//! `mDNSResponder`, which takes UDP port 53 on EVERY address as that network
//! starts. It sets no option that shares the port. Refused, it leaves no log
//! line we found, and it does not try again. A resolver of ours on
//! `<overlay address>:53` therefore left every guest without names for as long
//! as its network lived, and with the guests' network first ours could not
//! bind at all. No option on our socket helps while ours is first: the side
//! that is refused is the other one.
//!
//! So on a Mac the resolver has two sockets of its own on the overlay address:
//!
//! * [`RESOLVER_PORT`], which macOS is told in both of our store keys
//!   (`ServerPort`): every lookup of the system resolver arrives there;
//! * [`HANDED_PORT`], which nobody is told. A query to port 53 of the overlay
//!   address, from the Mac itself or from a peer, passes our utun, and the
//!   utun changes its port to this one ([`DnsHandOver::from_mac`],
//!   [`DnsHandOver::from_mesh`]). The answer leaves from this port, so the
//!   utun knows it among the resolver's and puts 53 back. `/etc/resolv.conf`
//!   names an address and no port, so what reads that file under an exit
//!   (`dig`, a program with a resolver of its own) needs this.
//!
//! What the change of port must not change is who may ask. A peer that sees
//! this device may ask on port 53, as before: the port rules of the overlay's
//! ACL do not apply to the device itself. The resolver's own two ports are
//! dropped here for peers, so there is one door.
//!
//! The packets are the business of `SystemTun` on a Mac alone. The rules live
//! here, with no OS call in them, so every CI lane tests them.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// Where macOS' own resolver asks ours: the `ServerPort` of our store keys.
/// Privileged on macOS for a socket on one address, so no program of a person
/// can take it first.
pub const RESOLVER_PORT: u16 = 953;

/// Where the utun hands a query to port 53 of the overlay address.
pub const HANDED_PORT: u16 = 954;

/// The port a DNS client asks when nobody told it another.
pub const DNS_PORT: u16 = 53;

/// Whether a utun can hand port 53 of its address over, or why the resolver
/// has to stay on port 53, as before #5308. Every answer but `Ok` is today's
/// behaviour in every part: one socket on port 53, store keys with no port, no
/// packet changed. That matters most to `/etc/resolv.conf`, which under an
/// exit names our address and always means port 53: whoever is not handed to
/// has to be there.
///
/// * `port` is `ROOMLERD_MACOS_DNS_PORT`: `53` asks for port 53. Any other
///   value is as good as none.
/// * `self_delivery` — the utun hands a packet this Mac sent to its own
///   address back to macOS (`ROOMLERD_OVERLAY_UTUN_SELF_DELIVERY`, #4125).
/// * `own_route` — such a packet enters the utun at all: the address has its
///   host route there (`…_UTUN_BLOCK_ROUTE`, #4117). `None`: it was not read.
pub fn gate(
    port: Option<&str>,
    self_delivery: bool,
    own_route: Option<bool>,
) -> Result<(), &'static str> {
    if port.is_some_and(|p| p.trim() == "53") {
        return Err("ROOMLERD_MACOS_DNS_PORT=53");
    }
    if !self_delivery {
        return Err("ROOMLERD_OVERLAY_UTUN_SELF_DELIVERY=0");
    }
    match own_route {
        Some(true) => Ok(()),
        Some(false) => Err("a packet to the address does not pass the utun"),
        None => Err("the route to the address could not be read"),
    }
}

/// The resolver has no socket: every packet passes as it came.
const DOWN: u8 = 0;
/// The resolver is on [`RESOLVER_PORT`] alone; port 53 is not ours.
const SYSTEM_ONLY: u8 = 1;
/// The resolver is on both ports, and port 53 is handed over.
const HANDS_53: u8 = 2;

/// One utun's hand-over of port 53, shared by the utun, which changes the
/// packets, and the resolver, which says when its sockets are there to take
/// them ([`DnsHandOver::resolver_up`]).
#[derive(Debug)]
pub struct DnsHandOver {
    /// The utun's address.
    own: Ipv4Addr,
    state: AtomicU8,
    handed: AtomicU64,
    refused: AtomicU64,
}

/// What becomes of a packet from the mesh.
#[derive(Debug, PartialEq, Eq)]
pub enum FromMesh {
    /// It is not the resolver's: written into the utun as it came.
    AsItCame,
    /// A query to port 53, now for [`HANDED_PORT`]: written instead.
    Handed(Vec<u8>),
    /// For one of the resolver's own two ports on this utun's address: lost.
    Refused,
}

impl DnsHandOver {
    /// The hand-over of a utun whose address is `own`. It changes nothing
    /// until the resolver has its sockets.
    pub fn new(own: Ipv4Addr) -> Arc<Self> {
        Arc::new(Self {
            own,
            state: AtomicU8::new(DOWN),
            handed: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        })
    }

    /// The resolver has its sockets, on [`RESOLVER_PORT`] and, with
    /// `hands_53`, on [`HANDED_PORT`]. Held beside them, and let go before
    /// them, so port 53 is never handed to a port nobody listens on.
    pub fn resolver_up(self: &Arc<Self>, hands_53: bool) -> ResolverUp {
        let state = if hands_53 { HANDS_53 } else { SYSTEM_ONLY };
        self.state.store(state, Ordering::Release);
        ResolverUp(self.clone())
    }

    /// Whether port 53 is handed over right now, and whether the resolver is
    /// there at all.
    #[cfg(all(test, unix))]
    pub(crate) fn hands_53_and_is_up(&self) -> (bool, bool) {
        let state = self.state.load(Ordering::Acquire);
        (state == HANDS_53, state != DOWN)
    }

    /// How many queries were handed over, and how many packets of peers to
    /// the resolver's own ports were refused.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.handed.load(Ordering::Relaxed),
            self.refused.load(Ordering::Relaxed),
        )
    }

    /// A packet the utun read: one this Mac sent, a program of its own or the
    /// resolver. Its ports are changed in place; `true` when they were.
    ///
    /// * The resolver's answer from [`HANDED_PORT`] leaves from port 53, to
    ///   whomever it goes. This comes first: a client may itself have asked
    ///   from port 53, and its answer is not another query. An answer longer
    ///   than the utun's MTU comes in fragments, and only the first has the
    ///   port and the checksum, which is the whole datagram's.
    /// * A query to port 53 of our own address goes to [`HANDED_PORT`].
    pub fn from_mac(&self, packet: &mut [u8]) -> bool {
        if self.state.load(Ordering::Acquire) != HANDS_53 {
            return false;
        }
        let Some(udp) = first_udp4(packet) else {
            return false;
        };
        if addr_at(packet, 12) == self.own && port_at(packet, udp) == HANDED_PORT {
            set_port(packet, udp, udp, DNS_PORT);
            return true;
        }
        whole_udp4(packet).is_some() && self.hand_over(packet, udp)
    }

    /// A packet of a peer, on its way into the utun, past the ingress checks.
    /// Those judge the port of a packet that goes THROUGH this device, and of
    /// none that is for the device itself.
    pub fn from_mesh(&self, packet: &[u8]) -> FromMesh {
        let state = self.state.load(Ordering::Acquire);
        if state == DOWN {
            return FromMesh::AsItCame;
        }
        if let Some(port) = first_udp4_dport_to(packet, self.own)
            && (port == RESOLVER_PORT || port == HANDED_PORT)
        {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return FromMesh::Refused;
        }
        if state != HANDS_53 {
            return FromMesh::AsItCame;
        }
        let Some(udp) = whole_udp4(packet) else {
            return FromMesh::AsItCame;
        };
        if addr_at(packet, 16) != self.own || port_at(packet, udp + 2) != DNS_PORT {
            return FromMesh::AsItCame;
        }
        let mut handed = packet.to_vec();
        self.hand_over(&mut handed, udp);
        FromMesh::Handed(handed)
    }

    /// `packet`, whose UDP header is at `udp`, to [`HANDED_PORT`] if it is a
    /// query to port 53 of our address.
    fn hand_over(&self, packet: &mut [u8], udp: usize) -> bool {
        if addr_at(packet, 16) != self.own || port_at(packet, udp + 2) != DNS_PORT {
            return false;
        }
        set_port(packet, udp, udp + 2, HANDED_PORT);
        self.handed.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// The resolver's sockets are there ([`DnsHandOver::resolver_up`]). Dropped,
/// the utun passes every packet as it came.
#[derive(Debug)]
pub struct ResolverUp(Arc<DnsHandOver>);

impl Drop for ResolverUp {
    fn drop(&mut self) {
        self.0.state.store(DOWN, Ordering::Release);
    }
}

/// Where the UDP header of `packet` starts, if `packet` is one whole UDP
/// datagram over IPv4: no fragment, first or later, and both length fields
/// those of the bytes that are there. `None` for everything else, which is
/// passed on as it came. Total: a peer's bytes are authenticated, not trusted.
fn whole_udp4(packet: &[u8]) -> Option<usize> {
    let udp = udp4_header(packet)?;
    // The "more fragments" bit and the offset.
    if u16_at(packet, 6) & 0x3fff != 0 {
        return None;
    }
    let total = usize::from(u16_at(packet, 2));
    if total != packet.len() || packet.len() < udp + 8 {
        return None;
    }
    (usize::from(u16_at(packet, udp + 4)) == total - udp).then_some(udp)
}

/// Where the UDP header of `packet` starts, if `packet` is the start of a UDP
/// datagram over IPv4 with that header in it: a whole one or a first fragment.
fn first_udp4(packet: &[u8]) -> Option<usize> {
    let udp = udp4_header(packet)?;
    (u16_at(packet, 6) & 0x1fff == 0 && packet.len() >= udp + 8).then_some(udp)
}

/// The UDP destination port of a packet to `own` that starts a datagram: a
/// whole one, or a first fragment, whatever its length fields say. Wider than
/// [`whole_udp4`] on purpose: this one keeps peers out, and without its first
/// fragment a datagram is never put together.
fn first_udp4_dport_to(packet: &[u8], own: Ipv4Addr) -> Option<u16> {
    let udp = udp4_header(packet)?;
    if u16_at(packet, 6) & 0x1fff != 0 || addr_at(packet, 16) != own || packet.len() < udp + 4 {
        return None;
    }
    Some(port_at(packet, udp + 2))
}

/// The length of the IPv4 header of a UDP packet.
fn udp4_header(packet: &[u8]) -> Option<usize> {
    if packet.len() < 20 || packet[0] >> 4 != 4 || packet[9] != 17 {
        return None;
    }
    let ihl = usize::from(packet[0] & 0x0f) * 4;
    (ihl >= 20).then_some(ihl)
}

fn u16_at(packet: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([packet[at], packet[at + 1]])
}

fn port_at(packet: &[u8], at: usize) -> u16 {
    u16_at(packet, at)
}

fn addr_at(packet: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(packet[at], packet[at + 1], packet[at + 2], packet[at + 3])
}

/// Write `port` at `at` of a UDP datagram whose header starts at `udp`, and
/// make its checksum right for it from the old one (RFC 1624, equation 3): a
/// datagram that was damaged on its way stays damaged, and a checksum of 0,
/// IPv4's word for "none", stays 0.
fn set_port(packet: &mut [u8], udp: usize, at: usize, port: u16) {
    let old = u16_at(packet, at);
    packet[at..at + 2].copy_from_slice(&port.to_be_bytes());
    let was = u16_at(packet, udp + 6);
    if was == 0 {
        return;
    }
    let mut sum = u32::from(!was) + u32::from(!old) + u32::from(port);
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let now = match !(sum as u16) {
        0 => 0xffff,
        c => c,
    };
    packet[udp + 6..udp + 8].copy_from_slice(&now.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Ipv4Addr = Ipv4Addr::new(100, 65, 0, 5);
    const PEER: Ipv4Addr = Ipv4Addr::new(100, 65, 0, 9);
    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);

    /// The 16-bit ones'-complement sum of `bytes` added to `sum`, folded.
    fn ones_sum(bytes: &[u8], mut sum: u32) -> u16 {
        for w in bytes.chunks(2) {
            sum += u32::from(w[0]) << 8 | u32::from(w.get(1).copied().unwrap_or(0));
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        sum as u16
    }

    /// The UDP checksum of a whole datagram, computed from nothing but its
    /// bytes: what the code under test never does.
    fn full_checksum(p: &[u8]) -> u16 {
        let udp = usize::from(p[0] & 0x0f) * 4;
        let mut pseudo = p[12..20].to_vec();
        pseudo.extend_from_slice(&[0, 17]);
        pseudo.extend_from_slice(&((p.len() - udp) as u16).to_be_bytes());
        let mut d = p[udp..].to_vec();
        d[6] = 0;
        d[7] = 0;
        match !ones_sum(&d, u32::from(ones_sum(&pseudo, 0))) {
            0 => 0xffff,
            c => c,
        }
    }

    fn udp4(
        (src, sport): (Ipv4Addr, u16),
        (dst, dport): (Ipv4Addr, u16),
        payload: &[u8],
    ) -> Vec<u8> {
        let len = (8 + payload.len()) as u16;
        let mut p = vec![0x45, 0];
        p.extend_from_slice(&(20 + len).to_be_bytes());
        p.extend_from_slice(&[0x12, 0x34, 0, 0, 64, 17, 0, 0]);
        p.extend_from_slice(&src.octets());
        p.extend_from_slice(&dst.octets());
        p.extend_from_slice(&sport.to_be_bytes());
        p.extend_from_slice(&dport.to_be_bytes());
        p.extend_from_slice(&len.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(payload);
        let sum = full_checksum(&p);
        p[26..28].copy_from_slice(&sum.to_be_bytes());
        p
    }

    fn up() -> (Arc<DnsHandOver>, ResolverUp) {
        let h = DnsHandOver::new(OWN);
        let up = h.resolver_up(true);
        (h, up)
    }

    fn handed(h: &DnsHandOver, p: &[u8]) -> Vec<u8> {
        match h.from_mesh(p) {
            FromMesh::Handed(p) => p,
            other => panic!("not handed over: {other:?}"),
        }
    }

    /// The hand-over needs the packet to enter the utun and to come back out
    /// of it, and one switch turns it off; nothing else does.
    #[test]
    fn the_resolver_stays_on_port_53_where_the_utun_cannot_hand_over() {
        for port in [None, Some("953"), Some(""), Some("5353")] {
            assert_eq!(gate(port, true, Some(true)), Ok(()), "{port:?}");
        }
        for port in ["53", " 53 "] {
            assert!(gate(Some(port), true, Some(true)).is_err(), "{port:?}");
        }
        assert!(gate(None, false, Some(true)).is_err(), "no hand-back");
        let elsewhere = gate(None, true, Some(false));
        assert!(elsewhere.is_err(), "no route into the utun");
        let unread = gate(None, true, None);
        assert!(unread.is_err() && unread != elsewhere, "{unread:?}");
    }

    /// The whole road of a question and its answer, from the Mac and from a
    /// peer: the resolver sees port 954, the asker sees port 53, and each
    /// packet is, byte for byte, the one a sender would have made.
    #[test]
    fn port_53_reaches_the_second_socket_and_the_answer_leaves_from_53() {
        let (h, _up) = up();
        for client in [OWN, PEER, LAN] {
            let asked = udp4((client, 50123), (OWN, 53), b"a question");
            let want = udp4((client, 50123), (OWN, HANDED_PORT), b"a question");
            if client == PEER {
                assert_eq!(handed(&h, &asked), want, "from {client}");
            } else {
                let mut p = asked.clone();
                assert!(h.from_mac(&mut p), "from {client}");
                assert_eq!(p, want, "from {client}");
            }
            let mut answer = udp4((OWN, HANDED_PORT), (client, 50123), b"an answer.");
            assert!(h.from_mac(&mut answer), "to {client}");
            assert_eq!(
                answer,
                udp4((OWN, 53), (client, 50123), b"an answer."),
                "to {client}"
            );
        }
        assert_eq!(h.counts(), (3, 0));
    }

    /// The checksum, for every value the other bytes can give it: computed
    /// from the old one it is the one computed from the whole datagram, never
    /// 0 (which would read as "none"). A checksum of 0 stays 0.
    #[test]
    fn the_checksum_stays_right_and_none_stays_none() {
        let (h, _up) = up();
        for n in 0..=u16::MAX {
            let mut p = udp4((OWN, 50123), (OWN, 53), &n.to_be_bytes());
            assert!(h.from_mac(&mut p));
            assert_eq!(p[26..28], full_checksum(&p).to_be_bytes(), "payload {n}");
            let mut p = udp4((OWN, HANDED_PORT), (PEER, 50123), &n.to_be_bytes());
            assert!(h.from_mac(&mut p));
            assert_eq!(p[26..28], full_checksum(&p).to_be_bytes(), "payload {n}");
        }
        let mut none = udp4((OWN, 50123), (OWN, 53), b"q");
        none[26..28].copy_from_slice(&[0, 0]);
        assert!(h.from_mac(&mut none));
        assert_eq!(none[26..28], [0, 0], "no checksum stays no checksum");
        assert_eq!(none[22..24], HANDED_PORT.to_be_bytes());
    }

    /// An answer longer than the utun's MTU: put together again, its fragments
    /// are the datagram a resolver on port 53 would have sent.
    #[test]
    fn a_long_answer_leaves_from_53_in_its_fragments_too() {
        let (h, _up) = up();
        let long = vec![7u8; 1400];
        let whole = udp4((OWN, HANDED_PORT), (PEER, 50123), &long);
        let mut first = whole[..20 + 1256].to_vec();
        first[2..4].copy_from_slice(&(20 + 1256u16).to_be_bytes());
        first[6] = 0x20;
        let mut last = whole[..20].to_vec();
        last.extend_from_slice(&whole[20 + 1256..]);
        let len = last.len() as u16;
        last[2..4].copy_from_slice(&len.to_be_bytes());
        last[6..8].copy_from_slice(&(1256u16 / 8).to_be_bytes());

        assert!(h.from_mac(&mut first));
        let came = last.clone();
        assert!(!h.from_mac(&mut last));
        assert_eq!(last, came, "the last one has no port");
        let mut together = whole[..20].to_vec();
        together.extend_from_slice(&first[20..]);
        together.extend_from_slice(&last[20..]);
        assert_eq!(together, udp4((OWN, 53), (PEER, 50123), &long));
    }

    /// A datagram that was damaged on its way is still a damaged one, so the
    /// kernel drops it as it would have.
    #[test]
    fn a_damaged_datagram_is_not_repaired() {
        let (h, _up) = up();
        let mut p = udp4((PEER, 50123), (OWN, 53), b"a question");
        *p.last_mut().unwrap() ^= 1;
        let p = handed(&h, &p);
        assert_ne!(p[26..28], full_checksum(&p).to_be_bytes());
    }

    /// Everything that is not one whole UDP datagram over IPv4 to port 53 of
    /// our own address passes unchanged, both ways.
    #[test]
    fn everything_else_passes_as_it_came() {
        let (h, _up) = up();
        let q = udp4((PEER, 50123), (OWN, 53), b"a question");
        let with = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut p = q.clone();
            f(&mut p);
            p
        };
        let mut v6 = vec![0x60, 0, 0, 0, 0, 12, 17, 64];
        v6.extend_from_slice(&crate::overlay::router::derive_overlay_v6(PEER).octets());
        v6.extend_from_slice(&crate::overlay::router::derive_overlay_v6(OWN).octets());
        v6.extend_from_slice(&[0xc3, 0xcb, 0, 53, 0, 12, 0, 0, 1, 2, 3, 4]);
        let mut options = q.clone();
        options[0] = 0x44;
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("TCP", with(&|p| p[9] = 6)),
            ("ICMP", with(&|p| p[9] = 1)),
            ("the first fragment", with(&|p| p[6] = 0x20)),
            ("a later fragment", with(&|p| p[7] = 1)),
            ("the last fragment", with(&|p| p[6] = 0x05)),
            ("an IP length too long", with(&|p| p[3] += 1)),
            ("an IP length too short", with(&|p| p[3] -= 1)),
            ("a UDP length too long", with(&|p| p[25] += 1)),
            ("a UDP length too short", with(&|p| p[25] -= 1)),
            ("a byte more than its lengths say", with(&|p| p.push(0))),
            ("cut inside the UDP header", q[..27].to_vec()),
            ("cut inside the IP header", q[..19].to_vec()),
            ("an IP header of 16 bytes", options),
            ("nothing", Vec::new()),
            ("another port", udp4((PEER, 53), (OWN, 5353), b"q")),
            ("another address", udp4((OWN, 50123), (PEER, 53), b"q")),
            (
                "the resolver's own port's answer",
                udp4((OWN, RESOLVER_PORT), (OWN, 50123), b"a"),
            ),
            (
                "another host's port 954",
                udp4((PEER, HANDED_PORT), (OWN, 50123), b"a"),
            ),
            ("IPv6 to port 53", v6),
        ];
        for (what, came) in cases {
            let mut p = came.clone();
            assert!(!h.from_mac(&mut p), "{what}, from the Mac");
            assert_eq!(p, came, "{what}, from the Mac");
            assert_eq!(
                h.from_mesh(&came),
                FromMesh::AsItCame,
                "{what}, from a peer"
            );
        }
        assert_eq!(h.counts(), (0, 0));
    }

    /// An IPv4 header with options is longer, and the ports are after it.
    #[test]
    fn the_ports_are_found_behind_ip_options() {
        let (h, _up) = up();
        let q = udp4((PEER, 50123), (OWN, 53), b"q");
        let mut p = q[..20].to_vec();
        p[0] = 0x46;
        p[3] += 4;
        p.extend_from_slice(&[1, 1, 1, 1]);
        p.extend_from_slice(&q[20..]);
        let out = handed(&h, &p);
        assert_eq!(out[26..28], HANDED_PORT.to_be_bytes());
        assert_eq!(out[..26], p[..26]);
    }

    /// A client that itself asks from port 53 gets its answer: the answer is
    /// to port 53 of our address, and still no second question.
    #[test]
    fn an_answer_to_a_client_on_port_53_is_no_new_question() {
        let (h, _up) = up();
        let mut answer = udp4((OWN, HANDED_PORT), (OWN, 53), b"an answer.");
        assert!(h.from_mac(&mut answer));
        assert_eq!(answer, udp4((OWN, 53), (OWN, 53), b"an answer."));
    }

    /// The two ports are no second door for a peer, and no port rule of the ACL
    /// would keep it from them: its packet to one is refused, and so is the first
    /// fragment of one. The Mac's own programs keep them, as they had 53.
    #[test]
    fn a_peer_reaches_neither_port_of_the_resolver() {
        let (h, _up) = up();
        for port in [RESOLVER_PORT, HANDED_PORT] {
            let p = udp4((PEER, 50123), (OWN, port), b"a question");
            assert_eq!(h.from_mesh(&p), FromMesh::Refused, "port {port}");
            let mut first = p.clone();
            first[6] = 0x20;
            assert_eq!(
                h.from_mesh(&first),
                FromMesh::Refused,
                "port {port}, a first fragment"
            );
            let mut wrong = p.clone();
            wrong[25] -= 1;
            assert_eq!(
                h.from_mesh(&wrong),
                FromMesh::Refused,
                "port {port}, a wrong length"
            );
            let other = udp4((PEER, 50123), (LAN, port), b"a question");
            assert_eq!(
                h.from_mesh(&other),
                FromMesh::AsItCame,
                "port {port} of another address"
            );
            let mut own = p.clone();
            own[12..16].copy_from_slice(&OWN.octets());
            assert!(!h.from_mac(&mut own), "port {port}, from the Mac");
        }
        assert_eq!(h.counts(), (0, 6));
    }

    /// Port 53 is handed over only while the second socket is there, and the
    /// peers are kept out only while a socket of ours is. With no resolver
    /// (MagicDNS off, its bind refused, a rebind) another program's DNS server
    /// on this Mac keeps its port, as before.
    #[test]
    fn nothing_changes_without_the_resolvers_sockets() {
        let h = DnsHandOver::new(OWN);
        let q = udp4((PEER, 50123), (OWN, 53), b"q");
        let to_953 = udp4((PEER, 50123), (OWN, RESOLVER_PORT), b"q");
        let off = |h: &DnsHandOver| {
            let mut p = q.clone();
            !h.from_mac(&mut p)
                && h.from_mesh(&q) == FromMesh::AsItCame
                && h.from_mesh(&to_953) == FromMesh::AsItCame
        };
        assert!(off(&h), "before the first bind");

        let up = h.resolver_up(true);
        assert!(matches!(h.from_mesh(&q), FromMesh::Handed(_)));
        drop(up);
        assert!(off(&h), "the sockets are gone");

        // The organisation's nameserver is this Mac: port 53 is its server's.
        let _up = h.resolver_up(false);
        let mut p = q.clone();
        assert!(!h.from_mac(&mut p) && p == q);
        assert_eq!(h.from_mesh(&q), FromMesh::AsItCame);
        assert_eq!(h.from_mesh(&to_953), FromMesh::Refused);
    }
}
