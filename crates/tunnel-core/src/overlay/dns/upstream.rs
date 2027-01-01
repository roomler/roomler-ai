// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5315 — which nameserver the resolver forwards to, and never itself.
//!
//! An organisation can name one of its own devices as its nameserver, by that
//! device's overlay address. On that device the resolver IS port 53 of the
//! address, so what it forwarded there came back to it as a new query, and was
//! forwarded again, without end: each round with a socket of its own for up to
//! 3 s.
//!
//! The next nameserver of the list is not always the way out. Every other device
//! of the organisation forwards to the FIRST one, so where the next is a device
//! too, its resolver asks this one back, and the query goes round between the
//! two. The first of the list therefore forwards out of the organisation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use roomler_ai_remote_control::signaling::OverlayNetworkInfo;
use tracing::warn;

use super::parse_upstream;
use crate::overlay::dns_hand_over::{DNS_PORT, HANDED_PORT, RESOLVER_PORT};
use crate::overlay::router::Cidr;

/// Asked where the organisation names no nameserver that this device can ask.
const DEFAULT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), DNS_PORT);

/// Every socket of the resolver of the device whose overlay address is `own`,
/// as [`super::resolver_at`] and [`super::run`] bind them. `hands_over`: a Mac
/// whose utun hands port 53 over (#5308), so that port is not the resolver's
/// where the organisation names this very address.
///
/// ⚠️ A socket the resolver gets one day, on IPv6 say, belongs in here:
/// [`choose`] takes an address of the device that is not in here for a server
/// beside the resolver, and asks it.
fn sockets(own: Ipv4Addr, hands_over: bool) -> Vec<SocketAddr> {
    let ports: &[u16] = match hands_over {
        true => &[RESOLVER_PORT, HANDED_PORT],
        false => &[DNS_PORT],
    };
    ports.iter().map(|p| (own, *p).into()).collect()
}

/// Where the resolver of the device whose overlay address is `own` sends the
/// names that are not the overlay's: the organisation's first nameserver, unless
/// that is the resolver itself ([`choose`], [`sockets`]).
pub fn of(network: &OverlayNetworkInfo, own: Ipv4Addr, hands_over: bool) -> SocketAddr {
    let (upstream, left_out) = choose(network, &sockets(own, hands_over), DEFAULT);
    if !left_out.is_empty() {
        warn!(
            ?left_out, instead = %upstream,
            "magicdns: this device is the first nameserver of its organisation, and its own \
             resolver has that port; it asks `instead`, for a query to an address left out \
             would come back to it without end"
        );
    }
    upstream
}

/// The upstream of a resolver with the sockets `ours`, and what was left out for
/// it. Only a first nameserver that is one of `ours` changes anything, and only
/// while MagicDNS is on: with it off there is no resolver of ours, and port 53
/// of the address is that of the device's own DNS server.
///
/// Left out are `ours`, and then every other IPv4 address of the organisation on
/// the same port, where that device's resolver may listen, which asks this one.
/// What else the device has, on another port or on its overlay IPv6, is a server
/// beside the resolver, and is asked like any other.
fn choose(
    network: &OverlayNetworkInfo,
    ours: &[SocketAddr],
    default: SocketAddr,
) -> (SocketAddr, Vec<SocketAddr>) {
    let named = network.nameservers.iter().filter_map(|s| parse_upstream(s));
    let named: Vec<SocketAddr> = named.collect();
    let first = named.first().copied().unwrap_or(default);
    let magic = network.magic_domain.as_deref().unwrap_or_default();
    if magic.trim_end_matches('.').is_empty() || !ours.contains(&first) {
        return (first, Vec::new());
    }
    let blocks = std::iter::once(&network.cidr).chain(&network.cidrs);
    let blocks: Vec<Cidr> = blocks.filter_map(|b| Cidr::parse(b)).collect();
    let comes_back = |a: &SocketAddr| {
        ours.contains(a)
            || ours.iter().any(|o| o.port() == a.port())
                && matches!(a.ip(), IpAddr::V4(v4) if blocks.iter().any(|b| b.contains(v4)))
    };
    let left_out: Vec<SocketAddr> = named.iter().copied().take_while(comes_back).collect();
    let next = named.get(left_out.len()).copied();
    (next.unwrap_or(default), left_out)
}

/// Where the socket that asks `upstream` is bound. An IPv4 socket sends nothing
/// to an IPv6 address, so the family is the nameserver's. A server on this
/// device's loopback is asked from there.
pub(super) fn asked_from(upstream: SocketAddr) -> SocketAddr {
    let ip: IpAddr = match upstream.ip() {
        IpAddr::V4(ip) if ip.is_loopback() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_loopback() => Ipv6Addr::LOCALHOST.into(),
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    SocketAddr::new(ip, 0)
}

#[cfg(test)]
mod tests {
    use super::super::{DnsConfig, build_response, resolver_at};
    use super::*;
    use crate::overlay::dns_hand_over::DnsHandOver;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::net::UdpSocket;

    const A: Ipv4Addr = Ipv4Addr::new(100, 65, 0, 5);
    const B: Ipv4Addr = Ipv4Addr::new(100, 65, 1, 9);
    /// In the organisation's second block.
    const C: Ipv4Addr = Ipv4Addr::new(100, 70, 0, 2);

    fn port_53(own: Ipv4Addr) -> SocketAddr {
        SocketAddr::from((own, 53))
    }

    fn network(nameservers: &[&str]) -> OverlayNetworkInfo {
        OverlayNetworkInfo {
            cidr: "100.65.0.0/22".into(),
            cidrs: vec!["100.65.0.0/22".into(), "100.70.0.0/24".into()],
            mtu: 1280,
            magic_domain: Some("zone.test".into()),
            nameservers: nameservers.iter().map(|s| s.to_string()).collect(),
            self_name: None,
            stun_urls: vec![],
            takes_derp_unanswered: false,
        }
    }

    fn query(name: &str) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.extend_from_slice(&[0, 0, 1, 0, 1]);
        q
    }

    /// Every field is named, so one more does not compile here. If it brings the
    /// resolver another socket, that one belongs into [`sockets`]:
    /// `what_is_left_out` keeps the device's own overlay IPv6 because the
    /// resolver has none there.
    fn config(at: SocketAddr, upstream: SocketAddr) -> DnsConfig {
        DnsConfig {
            bind: at,
            magic_domain: "zone.test".into(),
            upstream,
            names: Arc::default(),
            answer_aaaa: true,
            hand_over: None,
        }
    }

    /// A device's resolver on `sock`, which counts the queries it gets. It stops
    /// after five: a query that goes round would else take every port of the
    /// host that runs this.
    fn resolver(sock: Arc<UdpSocket>, upstream: SocketAddr) -> Arc<AtomicUsize> {
        let got = Arc::new(AtomicUsize::new(0));
        let count = got.clone();
        let cfg = config(sock.local_addr().unwrap(), upstream);
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while count.load(Ordering::SeqCst) < 5 {
                let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                    continue;
                };
                count.fetch_add(1, Ordering::SeqCst);
                let (query, cfg, sock) = (buf[..n].to_vec(), cfg.clone(), sock.clone());
                tokio::spawn(async move {
                    if let Some(answer) = build_response(&query, &cfg).await {
                        let _ = sock.send_to(&answer, from).await;
                    }
                });
            }
        });
        got
    }

    /// A nameserver outside the organisation: it answers with the query's id and
    /// `an answer`, and counts.
    fn elsewhere(sock: UdpSocket) -> Arc<AtomicUsize> {
        let got = Arc::new(AtomicUsize::new(0));
        let count = got.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((_, from)) = sock.recv_from(&mut buf).await {
                count.fetch_add(1, Ordering::SeqCst);
                let answer = [&buf[..2], b"an answer"].concat();
                let _ = sock.send_to(&answer, from).await;
            }
        });
        got
    }

    /// The issue's proof, and the one of a pair: one query for a name outside the
    /// overlay, at the organisation's first nameserver. One datagram leaves, to
    /// the server outside, and none comes back or goes to the second device,
    /// whose resolver asks the first.
    #[tokio::test]
    async fn one_query_at_the_first_nameserver_leaves_once_and_does_not_come_back() {
        for (pair, named) in [(false, false), (false, true), (true, false), (true, true)] {
            let a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let at = a.local_addr().unwrap();
            let b = match UdpSocket::bind(("127.0.0.2", at.port())).await {
                Ok(b) => Arc::new(b),
                // A Mac has 127.0.0.1 alone.
                Err(e) if cfg!(target_os = "macos") => {
                    eprintln!("no second device: {e}");
                    continue;
                }
                Err(e) => panic!("the second device: {e}"),
            };
            let out = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let (at_b, outside) = (b.local_addr().unwrap(), out.local_addr().unwrap());

            let mut net = network(&[&at.to_string()]);
            net.cidrs.push("127.0.0.0/8".into());
            let mut left_out = vec![at];
            if pair {
                net.nameservers.push(at_b.to_string());
                left_out.push(at_b);
            }
            // The one outside is the next of the list, or the default.
            if named {
                net.nameservers.push(outside.to_string());
            }
            let default = if named { at } else { outside };

            let (upstream, not_asked) = choose(&net, &[at], default);
            let got_a = resolver(a, upstream);
            let second = choose(&net, &[at_b], default);
            assert_eq!(second, (at, vec![]), "the second asks the first");
            let got_b = resolver(b, second.0);
            let got_out = elsewhere(out);

            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client.send_to(&query("example.com"), at).await.unwrap();
            let mut buf = [0u8; 1500];
            let answer = tokio::time::timeout(Duration::from_secs(2), client.recv(&mut buf)).await;
            let count = |c: &AtomicUsize| c.load(Ordering::SeqCst);
            assert_eq!(
                (count(&got_a), count(&got_b), count(&got_out)),
                (1, 0, 1),
                "queries at the first device, at the second and outside; pair {pair}"
            );
            let n = answer.expect("an answer").unwrap();
            assert_eq!(buf[2..n], *b"an answer");
            assert_eq!(not_asked, left_out);
        }
    }

    /// Only the device that is the first nameserver chooses another one.
    #[test]
    fn what_is_left_out() {
        let (a, b, c) = (A.to_string(), B.to_string(), C.to_string());
        let cases: &[(&[&str], &str, &[&str])] = &[
            (&[], "1.1.1.1:53", &[]),
            (&["not a server"], "1.1.1.1:53", &[]),
            (&["192.0.2.53", &a], "192.0.2.53:53", &[]),
            (&[&b, &a], "100.65.1.9:53", &[]),
            // Servers of the device's own, beside the resolver and its one socket.
            (&["100.65.0.5:5353"], "100.65.0.5:5353", &[]),
            (
                &["fd72:6f6f:6d6c::6441:5"],
                "[fd72:6f6f:6d6c::6441:5]:53",
                &[],
            ),
            (&[&a], "1.1.1.1:53", &["100.65.0.5:53"]),
            (&["", "100.65.0.5:53"], "1.1.1.1:53", &["100.65.0.5:53"]),
            (&[&a, "192.0.2.53", &b], "192.0.2.53:53", &["100.65.0.5:53"]),
            (
                &[&a, "100.65.0.5:5353"],
                "100.65.0.5:5353",
                &["100.65.0.5:53"],
            ),
            (
                &[&a, &b, &c],
                "1.1.1.1:53",
                &["100.65.0.5:53", "100.65.1.9:53", "100.70.0.2:53"],
            ),
            (
                &[&a, &b, "100.65.1.9:5353"],
                "100.65.1.9:5353",
                &["100.65.0.5:53", "100.65.1.9:53"],
            ),
        ];
        for (nameservers, upstream, left_out) in cases {
            let net = network(nameservers);
            let (chosen, not_asked) = choose(&net, &sockets(A, false), DEFAULT);
            assert_eq!(chosen.to_string(), *upstream, "{nameservers:?}");
            let not_asked: Vec<String> = not_asked.iter().map(ToString::to_string).collect();
            assert_eq!(not_asked, *left_out, "{nameservers:?}");
            assert_eq!(of(&net, A, false), chosen, "{nameservers:?}");
        }
    }

    /// The nameserver is IPv6: its answer comes back. The resolver asked from an
    /// IPv4 socket, which sends nothing there, so no such server got a query.
    #[tokio::test]
    async fn an_ipv6_nameserver_is_asked() {
        let out = UdpSocket::bind("[::1]:0").await.expect("an IPv6 loopback");
        let outside = out.local_addr().unwrap();
        let got = elsewhere(out);
        let net = network(&[&outside.to_string()]);
        let cfg = config("127.0.0.1:53".parse().unwrap(), of(&net, A, false));
        let answer = build_response(&query("example.com"), &cfg).await;
        assert_eq!(got.load(Ordering::SeqCst), 1, "queries at the nameserver");
        assert_eq!(answer.as_deref(), Some(&b"\x12\x34an answer"[..]));

        for (server, from) in [
            ("192.0.2.53:53", "0.0.0.0:0"),
            ("[2001:db8::53]:53", "[::]:0"),
            ("127.0.0.1:5353", "127.0.0.1:0"),
        ] {
            assert_eq!(asked_from(server.parse().unwrap()).to_string(), from);
        }
    }

    /// With MagicDNS off there is no resolver of ours: port 53 is that of the
    /// device's own DNS server, and an exit points the OS there, as before.
    #[test]
    fn without_magicdns_the_devices_own_server_is_asked() {
        for off in [None, Some(""), Some(".")] {
            let mut net = network(&[&A.to_string(), "192.0.2.53"]);
            net.magic_domain = off.map(Into::into);
            assert_eq!(of(&net, A, false), port_53(A), "{off:?}");
            assert_eq!(of(&net, A, true), port_53(A), "{off:?}, on a Mac");
        }
    }

    /// A Mac whose utun hands port 53 over (#5308), named as the first
    /// nameserver. Its resolver has two ports of its own, so port 53 of the
    /// address is the organisation's DNS server there: that one is asked, and
    /// keeps its clients. A Mac without the hand-over is like any other device.
    /// What the resolver binds is what is compared, and is never asked.
    #[test]
    fn a_macs_own_server_is_asked_and_keeps_port_53() {
        let own_ports = [RESOLVER_PORT, HANDED_PORT].map(|port| format!("{A}:{port}"));
        for (first, hands_over, upstream, keeps_53) in [
            ("100.65.0.5", true, "100.65.0.5:53", true),
            ("100.65.0.5", false, "192.0.2.53:53", false),
            (own_ports[0].as_str(), true, "192.0.2.53:53", false),
            (own_ports[1].as_str(), true, "192.0.2.53:53", false),
        ] {
            let chosen = of(&network(&[first, "192.0.2.53"]), A, hands_over);
            assert_eq!(chosen.to_string(), upstream, "{first}, {hands_over}");
            let utun = hands_over.then(|| DnsHandOver::new(A));
            let (bind, hand_over) = resolver_at(A, chosen, utun);
            assert_eq!(sockets(A, hands_over)[0], bind.into(), "{hands_over}");
            assert_eq!(hand_over.is_some_and(|h| !h.port_53), keeps_53, "{first}");
        }
    }
}
