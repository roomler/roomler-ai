// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5336 — Linux: the direct sockets follow a changed LAN address.
//!
//! The arm that compares the LAN addresses at a network change opens on a
//! signal classed as an address's or an interface's. Linux never classes one:
//! `ip -o monitor route addr link` prints no mark of the class. So a changed
//! address waited for the control connection to come back, about 20 s.
//!
//! **The snapshots are compared, and the lines stay unclassed.** `ip monitor
//! label` would print the class. It is refused by an iproute2 from before the
//! word was added (3.10 has it not), where the monitor would then never run,
//! and it would open that arm for every line. One container that comes and goes
//! prints dozens of them and is a material change each time (its veth's
//! link-local IPv6 address), which the arm answers with a forced revalidation
//! of every direct carrier and a new STUN gather. Container hosts, cluster
//! nodes and VPN clients would pay that all day.
//!
//! So this asks one question after each change, and only the answer yes binds
//! the sockets anew ([`unbound`]): *is there an address worth a direct socket
//! ([`addresses`]) that the last bind did not read?*
//!
//! * An address that only WENT is no reason. Its socket is dead while it is
//!   gone and works again when it is back, because Linux compares a bound
//!   address by its value. A link that flaps costs nothing.
//! * Something that is asked after each change needs no signal of its own: a
//!   change seen half (the address is there, its route is not yet) is asked
//!   about again with the next one.
//!
//! A rebuild cuts every direct carrier of every organisation for a moment, so
//! there is a [`Pace`], and what it holds back is looked at again when it is
//! due (`CarrierPlane::follow_change`).

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::time::Instant;

use super::direct;
use super::runtime::REBUILD_COOLDOWN;

/// What the kernel says an interface is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kind {
    /// It carries Ethernet frames (or InfiniBand's): not a TUN, WireGuard, PPP
    /// or IP-in-IP tunnel, whatever its name, and not the loopback.
    pub(crate) lan: bool,
    /// A device stands behind it: a network card or a hypervisor's. A bridge,
    /// a bond, a VLAN, a veth, a dummy and a VXLAN have none.
    pub(crate) device: bool,
}

/// [`Kind`] of an interface of this host, from sysfs. Where that cannot be
/// read, the route decides ([`addresses`]).
#[cfg(target_os = "linux")]
pub(crate) fn kind(name: &str) -> Kind {
    // ARPHRD_ETHER (Wi-Fi too) and ARPHRD_INFINIBAND.
    const LAN: [&str; 2] = ["1", "32"];
    let of = std::path::Path::new("/sys/class/net").join(name);
    Kind {
        lan: std::fs::read_to_string(of.join("type")).map_or(true, |t| LAN.contains(&t.trim())),
        device: of.join("device").exists(),
    }
}

/// The addresses worth a direct socket, sorted: those of `seen` (interface,
/// index, address, prefix length) that a computer on the LAN can reach this
/// host on. Always some of `direct::gather_lan_ips`'s, or a rebuild would not
/// bring what it was made for.
///
/// * The interface is no container's, VPN's or other virtual one by its name
///   ([`direct::lan_iface_denied`]) or by its [`Kind`].
/// * It has a device behind it, or the host's traffic leaves by it (`path`, the
///   interfaces of the default route, the uplink and the route to the server):
///   the bridge, bond or VLAN a host is connected by, and a container's `eth0`.
///   A bridge the traffic does not leave by is somebody's inside network
///   (`cni0`), and a dummy holds a cluster's service addresses (`kube-ipvs0`):
///   both change with every workload, and no name list knows them all.
/// * It is not a single address (`/32`) beside another one: that is one that
///   moves between hosts (keepalived, kube-vip, an egress address), and a peer
///   that asks for it may reach another host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn addresses(
    seen: &[(String, Option<u32>, Ipv4Addr, u8)],
    path: &[&str],
    kind: impl Fn(&str) -> Kind,
) -> Vec<Ipv4Addr> {
    let usable: Vec<(&str, Ipv4Addr, u8)> = seen
        .iter()
        .filter(|(name, _, ip, _)| {
            direct::is_usable_lan_ipv4(*ip) && !direct::lan_iface_denied(name, "")
        })
        .map(|(name, _, ip, prefix)| (device_of(name), *ip, *prefix))
        .collect();
    let mut worth: Vec<Ipv4Addr> = usable
        .iter()
        .filter(|(name, ip, prefix)| {
            let beside_another = usable.iter().any(|(n, other, _)| n == name && other != ip);
            if *prefix == 32 && beside_another {
                return false;
            }
            let kind = kind(name);
            kind.lan && (kind.device || path.iter().any(|p| device_of(p) == *name))
        })
        .map(|(_, ip, _)| *ip)
        .collect();
    worth.sort_unstable();
    worth.dedup();
    worth
}

/// The interface behind the name an address is listed under: an address's
/// label is the interface's name, or that and `:something`.
fn device_of(label: &str) -> &str {
    label.split(':').next().unwrap_or(label)
}

/// Those of `lan` ([`addresses`]) that the last bind did not read.
pub(crate) fn unbound(bound_to: &[Ipv4Addr], lan: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    lan.iter()
        .filter(|ip| !bound_to.contains(ip))
        .copied()
        .collect()
}

/// How often a changed address may bind the sockets anew: at once, then not
/// within [`REBUILD_COOLDOWN`] of any rebuild, and each one that comes right
/// behind the last (within twice its spacing) doubles the spacing, up to
/// [`Pace::SLOWEST`]. A quiet spell takes it back to the start.
///
/// What it costs: at the slowest, an address waits for the control connection
/// to come back, which binds the sockets at once and asks no pace
/// (`CarrierPlane::follow_lan`). That was every change before #5336.
#[derive(Debug)]
pub(crate) struct Pace {
    last: Option<Instant>,
    spacing: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            last: None,
            spacing: REBUILD_COOLDOWN,
        }
    }
}

impl Pace {
    /// The longest a host whose addresses never rest is made to wait.
    pub(crate) const SLOWEST: Duration = Duration::from_secs(300);

    /// How long a rebuild for a changed address still has to wait at `now`.
    /// `any` is when the last rebuild for whatever reason ended.
    pub(crate) fn wait(&self, any: Option<Instant>, now: Instant) -> Duration {
        let left = |since: Option<Instant>, spacing: Duration| {
            since.map_or(Duration::ZERO, |t| {
                spacing.saturating_sub(now.saturating_duration_since(t))
            })
        };
        left(self.last, self.spacing).max(left(any, REBUILD_COOLDOWN))
    }

    /// A rebuild for a changed address starts at `now`.
    pub(crate) fn began(&mut self, now: Instant) {
        let right_behind = self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) <= self.spacing * 2);
        self.spacing = if right_behind {
            (self.spacing * 2).min(Self::SLOWEST)
        } else {
            REBUILD_COOLDOWN
        };
        self.last = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: Kind = Kind {
        lan: true,
        device: true,
    };
    /// A bridge, a bond, a VLAN, a veth, a dummy, a VXLAN.
    const VIRTUAL: Kind = Kind {
        lan: true,
        device: false,
    };
    /// A TUN, WireGuard, PPP, the loopback.
    const TUNNEL: Kind = Kind {
        lan: false,
        device: false,
    };

    /// An interface of a host: its name, its kind, its addresses.
    type Nic<'a> = (&'a str, Kind, &'a [&'a str]);

    fn nic<'a>(name: &'a str, kind: Kind, addresses: &'a [&'a str]) -> Nic<'a> {
        (name, kind, addresses)
    }

    /// A host: what it is, its interfaces, those its traffic leaves by, and
    /// the addresses worth a socket.
    type Host<'a> = (&'a str, Vec<Nic<'a>>, Vec<&'a str>, Vec<&'a str>);

    /// [`addresses`] on a host with `nics` whose traffic leaves by `path`.
    fn worth(nics: &[Nic], path: &[&str]) -> Vec<String> {
        let mut seen = Vec::new();
        for (name, _, addrs) in nics {
            for a in *addrs {
                let (ip, prefix) = a.split_once('/').unwrap();
                let (ip, prefix) = (ip.parse().unwrap(), prefix.parse().unwrap());
                seen.push((name.to_string(), None, ip, prefix));
            }
        }
        let kind = |name: &str| {
            let nic = nics.iter().find(|(n, ..)| *n == name);
            nic.unwrap_or_else(|| panic!("{name} is asked about, and it is no interface"))
                .1
        };
        let found = addresses(&seen, path, kind);
        found.iter().map(|ip| ip.to_string()).collect()
    }

    /// #5336 — which addresses move the sockets, over the hosts whose
    /// addresses change all day. The names, kinds and prefixes are what each
    /// of these programs makes; the kinds were read off a Linux 6 kernel.
    #[test]
    fn only_an_address_a_lan_computer_can_reach_is_worth_a_socket() {
        let home = nic("eth0", CARD, &["192.0.2.5/24"]);
        let cases: Vec<Host> = vec![
            ("a desktop", vec![home], vec!["eth0"], vec!["192.0.2.5"]),
            (
                "a second card with no default route",
                vec![home, nic("wlan0", CARD, &["198.51.100.4/24"])],
                vec!["eth0"],
                vec!["192.0.2.5", "198.51.100.4"],
            ),
            (
                "Docker: its bridges, a container's end, the overlay's own TUN",
                vec![
                    home,
                    nic("docker0", VIRTUAL, &["172.17.0.1/16"]),
                    nic("br-4f5e6d7c8b9a", VIRTUAL, &["172.18.0.1/16"]),
                    nic("veth1a2b3c", VIRTUAL, &["169.254.7.7/16"]),
                    nic("roomler0", TUNNEL, &["100.64.0.7/32"]),
                ],
                vec!["eth0", "roomler0"],
                vec!["192.0.2.5"],
            ),
            (
                "a cluster node: the pod bridge, VXLAN, service addresses, the DNS cache",
                vec![
                    home,
                    nic("cni0", VIRTUAL, &["10.42.3.1/24"]),
                    nic("flannel.1", VIRTUAL, &["10.42.3.0/32"]),
                    nic("kube-ipvs0", VIRTUAL, &["10.96.0.1/32", "10.96.0.10/32"]),
                    nic("nodelocaldns", VIRTUAL, &["169.254.20.10/32"]),
                    nic("cilium_host", VIRTUAL, &["10.0.1.17/32"]),
                ],
                vec!["eth0"],
                vec!["192.0.2.5"],
            ),
            (
                "an address that moves between hosts beside the host's own",
                vec![nic(
                    "eth0",
                    CARD,
                    &["192.0.2.5/24", "192.0.2.100/32", "203.0.113.9/32"],
                )],
                vec!["eth0"],
                vec!["192.0.2.5"],
            ),
            (
                "the same one under a label",
                vec![home, nic("eth0:vip", CARD, &["192.0.2.100/32"])],
                vec!["eth0"],
                vec!["192.0.2.5"],
            ),
            (
                "a cloud machine whose only address is a /32",
                vec![nic("ens4", CARD, &["10.128.0.2/32"])],
                vec!["ens4"],
                vec!["10.128.0.2"],
            ),
            (
                "a full-tunnel VPN no list knows, with the default route",
                vec![home, nic("cscotun0", TUNNEL, &["10.20.30.40/32"])],
                vec!["cscotun0"],
                vec!["192.0.2.5"],
            ),
            (
                "a hypervisor connected by a bridge, and its inside one",
                vec![
                    nic("vmbr0", VIRTUAL, &["192.0.2.5/24"]),
                    nic("vmbr1", VIRTUAL, &["10.10.10.1/24"]),
                    nic("lxdbr0", VIRTUAL, &["10.11.12.1/24"]),
                ],
                vec!["vmbr0"],
                vec!["192.0.2.5"],
            ),
            (
                "that hypervisor as an exit's client: the uplink beneath our own TUN",
                vec![
                    nic("vmbr0", VIRTUAL, &["192.0.2.5/24"]),
                    nic("roomler0", TUNNEL, &["100.64.0.7/32"]),
                ],
                vec!["roomler0", "vmbr0"],
                vec!["192.0.2.5"],
            ),
            (
                "inside a container",
                vec![nic("eth0", VIRTUAL, &["172.17.0.2/16"])],
                vec!["eth0"],
                vec!["172.17.0.2"],
            ),
            (
                "an address on the loopback, and no network",
                vec![nic("lo", TUNNEL, &["127.0.0.1/8", "203.0.113.1/32"])],
                vec![],
                vec![],
            ),
            (
                "no address yet but the link-local one",
                vec![nic("eth0", CARD, &["169.254.3.4/16"])],
                vec![],
                vec![],
            ),
        ];
        let mut wrong = Vec::new();
        for (host, nics, path, want) in &cases {
            let got = worth(nics, path);
            if got != *want {
                wrong.push(format!("{host}: {got:?}, not {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// #5336 — an address that came is asked for, one that went is not, nor
    /// one that is back.
    #[test]
    fn only_an_address_the_last_bind_did_not_read_is_asked_for() {
        let [a, b] = [[192, 0, 2, 5], [192, 0, 2, 6]].map(Ipv4Addr::from);
        for (what, bound_to, lan, asked) in [
            ("nothing changed", vec![a], vec![a], vec![]),
            ("another one", vec![a], vec![b], vec![b]),
            ("one more", vec![a], vec![a, b], vec![b]),
            ("one went", vec![a, b], vec![a], vec![]),
            ("all went", vec![a], vec![], vec![]),
            ("it is back", vec![a], vec![a], vec![]),
            ("the first one", vec![], vec![a], vec![a]),
        ] {
            assert_eq!(unbound(&bound_to, &lan), asked, "{what}");
        }
    }

    /// The rebuilds of `hours` on a host that gets a new address every
    /// `every` seconds, each one looked at again when it is due.
    fn rebuilds(every: u64, hours: u64) -> Vec<u64> {
        let start = Instant::now();
        let mut pace = Pace::default();
        let mut at = Vec::new();
        for s in 0..hours * 3600 {
            let now = start + Duration::from_secs(s);
            let newest = s / every * every;
            let unbound = at.last().is_none_or(|last| newest > *last);
            if unbound && pace.wait(None, now).is_zero() {
                pace.began(now);
                at.push(s);
            }
        }
        at
    }

    /// #5336 — the pace on hosts whose own address changes without end.
    #[test]
    fn a_host_whose_addresses_never_rest_is_bound_anew_every_five_minutes_at_most() {
        let storm = rebuilds(4, 1);
        assert_eq!(storm[..6], [0, 30, 90, 210, 450, 750], "the first ones");
        assert!(storm.len() <= 15, "{} in an hour: {storm:?}", storm.len());
        assert!(
            storm.windows(2).skip(4).all(|w| w[1] - w[0] >= 300),
            "{storm:?}"
        );

        // Somebody who walks between two networks waits for nothing.
        let walk = rebuilds(125, 1);
        assert!(
            walk.iter().all(|s| s % 125 == 0) && walk.len() == 29,
            "{walk:?}"
        );
    }

    /// #5336 — a quiet spell takes the spacing back to the start.
    #[test]
    fn a_quiet_spell_ends_the_slow_pace() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut pace = Pace::default();
        for s in [0, 30, 90, 210] {
            assert_eq!(pace.wait(None, at(s)), Duration::ZERO, "due at {s}");
            pace.began(at(s));
        }
        assert_eq!(pace.wait(None, at(211)), Duration::from_secs(239));
        pace.began(at(1000));
        assert_eq!(pace.wait(None, at(1001)), Duration::from_secs(29));
        // Another reason's rebuild counts too.
        assert_eq!(pace.wait(Some(at(1040)), at(1041)), Duration::from_secs(29));
    }
}
