// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — this computer's own addresses, asked for in one place.
//!
//! ⚠️ Windows asks its DHCP client service for them. With no processor time to spare
//! that takes 4 to 25 s, and a runtime's thread that waited for it held every timer and
//! every socket of the daemon. So nothing on a runtime's thread asks by itself: it
//! awaits [`HERE`], which has one question out at most ([`crate::look`]), and takes its
//! part of the one answer. On Linux and macOS it is a call to the kernel that waits for
//! nobody, and it is made where it is awaited.
//!
//! The network monitor's sample and the route guard's pass read more than this list,
//! on the blocking pool, and ask by themselves.
//!
//! **How old an answer may be:**
//!
//! | who | how old |
//! |---|---|
//! | the loop, after a change of the network | asked after the change |
//! | the sockets, before they are bound | asked after the last change. On Windows the loop's answer is used, if none came since |
//! | what goes with the sockets: the prefixes of their networks, and whether a STUN server is this computer | what they were bound from: as old as they are |
//! | the STUN task, which looks for a public address for hours | asked then |
//! | a relay that is retried beside a VPN | asked then |
//! | the interface a LAN dial is pinned to (`OVERLAY_BIND_BY_ROUTE`) | 5 s, and no change since |
//! | which of the routers' subnets is a network of ours (`runtime/own_lan.rs`) | the same on Windows, and asked then elsewhere |
//!
//! Windows' own callbacks count the changes (`netstate`), before the monitor has slept
//! on them.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use crate::look::Look;

/// This computer's.
pub static HERE: Look<Arc<Adapters>> =
    Look::new("the network adapters", read).on_a_thread(cfg!(windows));

/// The same, asked in place. For a test whose clock is paused: it goes on while a thread
/// is waited for.
#[cfg(test)]
pub(crate) static IN_PLACE: Look<Arc<Adapters>> =
    Look::new("the network adapters", read).on_a_thread(false);

/// How long the start of an overlay waits for the list, and the STUN task. A start then
/// goes on without LAN addresses, and the sockets follow the answer.
pub(crate) const WAITS: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

/// The oldest answer for a loop that cannot wait for one ([`Look::at_hand`]).
pub(crate) const YOUNG: Duration = Duration::from_secs(5);

/// What one reading of the network adapters says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Adapters {
    /// The addresses worth a direct socket, each with the index of its interface
    /// ([`super::direct::lan_interfaces_in`]).
    pub lan: Vec<(Ipv4Addr, Option<u32>)>,
    /// Every IPv4 address with the prefix of its interface.
    pub prefixes: Vec<(Ipv4Addr, u8)>,
    /// The same addresses, each with the name of its interface and whether that one's
    /// link is up.
    pub links: Vec<LinkV4>,
    /// Every address, the loopback ones excepted: a co-hosted STUN server is on one of
    /// the others, and only a test's is on loopback.
    pub own: HashSet<IpAddr>,
}

/// An IPv4 address and the interface that has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkV4 {
    pub name: String,
    pub up: bool,
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

impl Adapters {
    pub fn lan_ips(&self) -> Vec<Ipv4Addr> {
        self.lan.iter().map(|(ip, _)| *ip).collect()
    }
}

/// `None` where they could not be listed: not known, which is not "none".
pub(crate) fn read() -> Option<Arc<Adapters>> {
    let all = if_addrs::get_if_addrs();
    let lan = super::direct::lan_interfaces_in(&all)?;
    let all = all.ok()?;
    let v4 = |a: &if_addrs::Interface| match &a.addr {
        if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.prefixlen)),
        if_addrs::IfAddr::V6(_) => None,
    };
    let link = |a: &if_addrs::Interface| {
        v4(a).map(|(ip, prefix)| LinkV4 {
            name: a.name.clone(),
            up: a.is_oper_up(),
            ip,
            prefix,
        })
    };
    let own = all.iter().map(|a| a.ip()).filter(|ip| !ip.is_loopback());
    Some(Arc::new(Adapters {
        lan,
        prefixes: all.iter().filter_map(v4).collect(),
        links: all.iter().filter_map(link).collect(),
        own: own.collect(),
    }))
}

/// #3473 — every address on a network adapter of Roomler's, whichever process has made
/// it.
pub static OURS: Look<HashSet<IpAddr>> =
    Look::new("Roomler's own network adapters", read_ours).on_a_thread(cfg!(windows));

fn read_ours() -> Option<HashSet<IpAddr>> {
    let all = if_addrs::get_if_addrs().ok()?;
    let ours = all.iter().filter(|a| is_ours(&a.name));
    Some(ours.map(|a| a.ip()).collect())
}

/// `roomler`, or `roomler-<organisation>` for one of several.
fn is_ours(name: &str) -> bool {
    let rest = name.trim().strip_prefix(super::tun::IF_NAME);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// The CURRENT index of the interface that holds `ip`, one of our LAN addresses, for a
/// caller that cannot wait: a VPN's connect can renumber the interfaces. `None` if the
/// address is gone, if it has no index, and while Windows has not answered: the socket
/// then keeps the interface it is pinned to.
pub(crate) fn index_at_hand(here: &'static Look<Arc<Adapters>>, ip: Ipv4Addr) -> Option<u32> {
    let adapters = here.at_hand(YOUNG)?;
    let of_ip = adapters.lan.iter().find(|(own, _)| *own == ip);
    of_ip.and_then(|(_, index)| *index)
}

/// The first LAN address, with the index of its interface: the physical uplink of a
/// TURN client's socket on a host whose default route a corporate VPN has taken.
///
/// An UNSPECIFIED-bound socket source-selects the captured default route and
/// its UDP dies inside the tunnel; binding this IP (+ the `IP_UNICAST_IF` pin
/// when the index is known) escapes the capture exactly like the direct socks
/// do. In the field (2026-08-15) a STUN server answered the bound direct sock
/// while every unbound TURN allocate to the SAME host failed. `None` when there is
/// no such address (enumeration failure or a WSL-mirrored guest) or no answer `within`
/// that time: callers then keep the unbound behaviour.
pub async fn first_non_vpn_uplink(
    here: &'static Look<Arc<Adapters>>,
    within: Duration,
) -> Option<(Ipv4Addr, Option<u32>)> {
    let adapters = tokio::time::timeout(within, here.settled()).await;
    adapters.ok().flatten()?.lan.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

    #[test]
    fn one_reading_holds_the_addresses_with_their_prefixes() {
        let here = read().expect("a list");
        assert!(here.prefixes.contains(&(Ipv4Addr::LOCALHOST, 8)));
        assert!(!here.own.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let of_links: Vec<_> = here.links.iter().map(|l| (l.ip, l.prefix)).collect();
        assert_eq!(of_links, here.prefixes);
        for ip in here.lan_ips() {
            assert!(here.own.contains(&IpAddr::V4(ip)));
            assert!(here.prefixes.iter().any(|(own, _)| *own == ip));
        }
    }

    #[test]
    fn only_roomlers_own_adapters_are_ours() {
        let own = super::super::tun::IF_NAME;
        for name in [own.to_string(), format!("{own}-6a712a5")] {
            assert!(is_ours(&name), "{name:?}");
        }
        for name in [
            "",
            "Ethernet",
            "-1",
            &format!("{own}x"),
            &format!("my {own}"),
        ] {
            assert!(!is_ours(name), "{name:?}");
        }
    }

    /// The two that cannot do without an answer for long, on a computer that says its
    /// addresses, and on one that does not.
    #[tokio::test]
    async fn a_dial_does_not_wait_for_the_list() {
        static SAYS: Look<Arc<Adapters>> = Look::new("the network adapters", || {
            Some(Arc::new(Adapters {
                lan: vec![(ME, Some(7))],
                ..Default::default()
            }))
        });
        static HANGS: Look<Arc<Adapters>> = Look::new("the network adapters", || {
            loop {
                std::thread::park();
            }
        });
        let soon = Duration::from_millis(200);
        let uplink = first_non_vpn_uplink(&SAYS, Duration::from_secs(5)).await;
        assert_eq!(uplink, Some((ME, Some(7))));
        assert_eq!(index_at_hand(&SAYS, ME), Some(7));
        assert_eq!(index_at_hand(&SAYS, Ipv4Addr::LOCALHOST), None);

        let began = std::time::Instant::now();
        assert_eq!(first_non_vpn_uplink(&HANGS, soon).await, None);
        assert_eq!(index_at_hand(&HANGS, ME), None);
        assert!(began.elapsed() < Duration::from_secs(5));
    }
}
