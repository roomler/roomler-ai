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
//! So this asks one question after each change, and only the answer no binds
//! the sockets anew ([`Left`]): *of the addresses worth a direct socket
//! ([`addresses`]), is there one left that has its socket?*
//!
//! * A rebuild cuts every direct carrier of every organisation for a moment.
//!   Asked this way, it cuts none on a LAN address that is still there. A host
//!   that only gains an address (a cable beside the Wi-Fi, a pod's network
//!   card, a failover address) keeps its sockets, and the new one is bound with
//!   the next control connection (`CarrierPlane::follow_lan`).
//! * An address that only WENT is no reason. Its socket is dead while it is
//!   gone and works again when it is back, because Linux compares a bound
//!   address by its value. A link that flaps costs nothing.
//! * Something that is asked after each change needs no signal of its own: a
//!   change seen half (the address is there, its route is not yet) is asked
//!   about again with the next one.
//!
//! ⚠️ So the filter cuts both ways. An address that wrongly counts as worth a
//! socket is "one left", and keeps a host whose own address changed off its LAN
//! until the control connection comes back.
//!
//! There is a [`Pace`], and what it holds back is looked at again when it is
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
    /// The kernel does not say that its link is dead. One that was given its
    /// address by hand keeps it when the cable is pulled.
    pub(crate) up: bool,
}

/// [`Kind`] of an interface of this host, from sysfs. Where that cannot be
/// read, the route decides ([`addresses`]).
#[cfg(target_os = "linux")]
pub(crate) fn kind(name: &str) -> Kind {
    kind_in(std::path::Path::new("/sys/class/net"), name)
}

/// [`kind`], with the interfaces' files below `net`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn kind_in(net: &std::path::Path, name: &str) -> Kind {
    // ARPHRD_ETHER (Wi-Fi too) and ARPHRD_INFINIBAND.
    const LAN: [&str; 2] = ["1", "32"];
    // "unknown" is what a dummy or a driver without the notion says.
    const DEAD: [&str; 3] = ["down", "lowerlayerdown", "notpresent"];
    let of = net.join(name);
    let is = |what: &str, one_of: &[&str]| {
        let says = std::fs::read_to_string(of.join(what)).ok()?;
        Some(one_of.contains(&says.trim()))
    };
    Kind {
        // A TAP says that it is Ethernet, and is a VPN's or a guest's.
        lan: is("type", &LAN).unwrap_or(true) && !of.join("tun_flags").exists(),
        device: of.join("device").exists(),
        up: !is("operstate", &DEAD).unwrap_or(false),
    }
}

/// The addresses of this host that a bind would read
/// (`direct::lan_interfaces_in`), each list sorted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Lan {
    /// Those worth a direct socket ([`addresses`]).
    pub worth: Vec<Ipv4Addr>,
    /// The others. One of them may be worth a socket after the next change: a
    /// `/32` that is left alone, a bridge that gets the route, a cable that is
    /// plugged in.
    pub other: Vec<Ipv4Addr>,
}

/// Which addresses are worth a direct socket: those of `seen` (interface,
/// index, address, prefix length) that a computer on the LAN can reach this
/// host on. Always some of `direct::lan_interfaces_in`'s, or a rebuild would not
/// bring what it was made for.
///
/// * The interface is no container's, VPN's or other virtual one by its name
///   ([`direct::lan_iface_denied`]) or by its [`Kind`], and its link is not dead.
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
) -> Lan {
    let usable: Vec<(&str, Ipv4Addr, u8)> = seen
        .iter()
        .filter(|(name, _, ip, _)| {
            direct::is_usable_lan_ipv4(*ip) && !direct::lan_iface_denied(name, "")
        })
        .map(|(name, _, ip, prefix)| (device_of(name), *ip, *prefix))
        .collect();
    let (worth, other): (Vec<_>, Vec<_>) = usable.iter().partition(|(name, ip, prefix)| {
        let beside_another = usable.iter().any(|(n, other, _)| n == name && other != ip);
        if *prefix == 32 && beside_another {
            return false;
        }
        let kind = kind(name);
        kind.lan && kind.up && (kind.device || path.iter().any(|p| device_of(p) == *name))
    });
    let sorted = |of: Vec<&(&str, Ipv4Addr, u8)>| {
        let mut ips: Vec<Ipv4Addr> = of.into_iter().map(|(_, ip, _)| *ip).collect();
        ips.sort_unstable();
        ips.dedup();
        ips
    };
    Lan {
        worth: sorted(worth),
        other: sorted(other),
    }
}

/// The interface behind the name an address is listed under: an address's
/// label is the interface's name, or that and `:something`.
fn device_of(label: &str) -> &str {
    label.split(':').next().unwrap_or(label)
}

/// What a look at the host's addresses asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// Nothing, and nothing to say.
    Stay,
    /// Nothing: one address is left that has its socket. Said once for these,
    /// which have none.
    StayBeside(Vec<Ipv4Addr>),
    /// Nothing: no address is left that is worth a socket. Said once.
    Gone,
    /// To bind the sockets anew after this wait, if a look then finds the same.
    Bind(Duration),
}

/// Is there an address left that has its socket? What it keeps between two
/// looks is for the wait of [`Left::GAP`] only.
#[derive(Debug, Default)]
pub(crate) struct Left {
    /// All addresses without a socket while one beside them had its own: those
    /// worth one, and the others. `None` before the first such look.
    beside: Option<Lan>,
    /// Since when there are some and none has one.
    since: Option<Instant>,
    /// There are none, and that was said.
    gone: bool,
}

impl Left {
    /// How long an address that stood unbound beside another one is there alone
    /// before it takes over: the other may be back in a moment (a lease that
    /// ran out, `netplan apply`). A bind in that gap would leave it out, and
    /// as it comes back it would be a mere gain. The time in which the host has
    /// no address at all does not count: a router that starts anew takes both.
    pub(crate) const GAP: Duration = Duration::from_secs(10);

    /// The look at `now`: the host has `lan`, and sockets on `has_socket`.
    pub(crate) fn look(&mut self, has_socket: &[Ipv4Addr], lan: &Lan, now: Instant) -> Look {
        if lan.worth.iter().any(|ip| has_socket.contains(ip)) {
            (self.since, self.gone) = (None, false);
            let without = |of: &[Ipv4Addr]| -> Vec<Ipv4Addr> {
                let of = of.iter().filter(|ip| !has_socket.contains(ip));
                of.copied().collect()
            };
            let (worth, other) = (without(&lan.worth), without(&lan.other));
            let beside = Lan {
                worth: worth.clone(),
                other,
            };
            let before = self.beside.replace(beside).unwrap_or_default();
            return if worth.is_empty() || worth == before.worth {
                Look::Stay
            } else {
                Look::StayBeside(worth)
            };
        }
        if lan.worth.is_empty() {
            self.since = None;
            let said = std::mem::replace(&mut self.gone, true);
            return if said || self.beside.is_none() {
                Look::Stay
            } else {
                Look::Gone
            };
        }
        let since = *self.since.get_or_insert(now);
        let stood_beside = |ip| {
            let beside = self.beside.as_ref();
            beside.is_some_and(|b| b.worth.contains(ip) || b.other.contains(ip))
        };
        Look::Bind(if lan.worth.iter().all(stood_beside) {
            Self::GAP.saturating_sub(now.saturating_duration_since(since))
        } else {
            Duration::ZERO // one that is new here, or one that had a socket
        })
    }
}

/// What is left at `now` of a wait of `spacing` that began at `since`.
pub(crate) fn rest(since: Option<Instant>, spacing: Duration, now: Instant) -> Duration {
    since.map_or(Duration::ZERO, |t| {
        spacing.saturating_sub(now.saturating_duration_since(t))
    })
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
    /// The spacing after a quiet spell, and the longest.
    from: Duration,
    to: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self::between(REBUILD_COOLDOWN, Self::SLOWEST)
    }
}

impl Pace {
    /// The longest a host whose addresses never rest is made to wait.
    pub(crate) const SLOWEST: Duration = Duration::from_secs(300);
    /// The wait where the pace has no reason: behind the last rebuild on a host
    /// without any socket, for the pace is there for the carriers, and this
    /// rebuild cuts none. Only the first try has it: one that got no socket
    /// either goes by the pace. Also until the next look while a rebuild runs.
    pub(crate) const SOON: Duration = Duration::from_secs(5);

    /// #5346 — where the system says that an address changed: Windows says it in two, the
    /// old one gone and the new one there a moment later. The second is not to wait for
    /// 30 s, and a host whose addresses never rest is back at that spacing soon. Where
    /// every rebuild closes every socket (`ROOMLERD_OVERLAY_KEEP_SOCKETS=0`) it does wait
    /// them: the two would cut each pair twice within seconds.
    pub(crate) fn told_by_the_system() -> Self {
        let from = match super::direct::keep_sockets_enabled() {
            true => Self::SOON,
            false => REBUILD_COOLDOWN,
        };
        Self::between(from, REBUILD_COOLDOWN)
    }

    fn between(from: Duration, to: Duration) -> Self {
        Self {
            last: None,
            spacing: from,
            from,
            to,
        }
    }

    /// How long a rebuild for a changed address still has to wait at `now`.
    /// `any` is when the last rebuild for whatever reason ended.
    pub(crate) fn wait(&self, any: Option<Instant>, now: Instant) -> Duration {
        rest(self.last, self.spacing, now).max(rest(any, self.from, now))
    }

    /// A rebuild for a changed address starts at `now`.
    pub(crate) fn began(&mut self, now: Instant) {
        let right_behind = self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) <= self.spacing * 2);
        self.spacing = if right_behind {
            (self.spacing * 2).min(self.to)
        } else {
            self.from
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
        up: true,
    };
    /// A card whose cable is pulled, or that is switched off.
    const DEAD: Kind = Kind { up: false, ..CARD };
    /// A bridge, a bond, a VLAN, a veth, a dummy, a VXLAN.
    const VIRTUAL: Kind = Kind {
        device: false,
        ..CARD
    };
    /// A TUN, a TAP, WireGuard, PPP, the loopback.
    const TUNNEL: Kind = Kind {
        lan: false,
        ..VIRTUAL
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
    fn seen_on(nics: &[Nic], path: &[&str]) -> Lan {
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
        addresses(&seen, path, kind)
    }

    /// Those worth a socket.
    fn worth(nics: &[Nic], path: &[&str]) -> Vec<String> {
        let found = seen_on(nics, path).worth;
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
                "a router's bridge, which the bind leaves out by its name",
                vec![nic("br-lan", VIRTUAL, &["192.0.2.5/24"])],
                vec!["br-lan"],
                vec![],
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

    /// #5336 — the other way round: whatever stays on a host whose own address
    /// changes does not count as an address that is left, with its socket or
    /// without. Each of these would keep the host off its LAN until the control
    /// connection is back.
    #[test]
    fn nothing_but_a_lan_address_keeps_the_sockets_where_they_are() {
        let stays: Vec<(&str, Nic)> = vec![
            ("a pod bridge", nic("cni0", VIRTUAL, &["10.42.3.1/24"])),
            ("Docker's", nic("docker0", VIRTUAL, &["172.17.0.1/16"])),
            ("LXD's", nic("lxdbr0", VIRTUAL, &["10.11.12.1/24"])),
            (
                "services",
                nic("kube-ipvs0", VIRTUAL, &["10.96.0.1/32", "10.96.0.10/32"]),
            ),
            ("a VXLAN", nic("flannel.1", VIRTUAL, &["10.42.3.0/32"])),
            ("our own TUN", nic("roomler0", TUNNEL, &["100.64.0.7/32"])),
            ("a VPN", nic("cscotun0", TUNNEL, &["10.20.30.40/32"])),
            (
                "a VPN on a TAP",
                nic("vpn_corp", TUNNEL, &["10.20.30.41/24"]),
            ),
            (
                "a pulled cable's, given by hand",
                nic("eth1", DEAD, &["198.51.100.4/24"]),
            ),
            ("the loopback's", nic("lo", TUNNEL, &["203.0.113.1/32"])),
        ];
        let now = Instant::now();
        let mut wrong = Vec::new();
        for (what, inside) in stays {
            // The traffic leaves by the card, and by that one too: a VPN has
            // the default route, a dead link keeps its own. (A bridge that has
            // it is what the host is connected by.)
            let mut paths = vec![vec!["eth0"]];
            if inside.1 != VIRTUAL {
                paths.push(vec![inside.0, "eth0"]);
            }
            for path in paths {
                let own = |last: &'static [&'static str]| nic("eth0", CARD, last);
                let theirs = inside.2.iter().map(|a| a.split('/').next().unwrap());
                let mut has_socket: Vec<Ipv4Addr> = theirs.map(|a| a.parse().unwrap()).collect();
                has_socket.push([192, 0, 2, 5].into());
                let mut left = Left::default();
                let mut look = |nics: &[Nic]| left.look(&has_socket, &seen_on(nics, &path), now);
                let found = [
                    look(&[own(&["192.0.2.5/24"]), inside]),
                    look(&[inside]),
                    look(&[own(&["192.0.2.6/24"]), inside]),
                ];
                if found != [Look::Stay, Look::Gone, Look::Bind(Duration::ZERO)] {
                    wrong.push(format!("{what}, traffic by {path:?}: {found:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// #5336 — what the log is told, and when: once for each address without a
    /// socket, and once as the last one goes.
    #[test]
    fn what_keeps_the_sockets_is_said_once() {
        let [a, b, c] = [5, 6, 7].map(|n| Ipv4Addr::new(192, 0, 2, n));
        let now = Instant::now();
        let mut left = Left::default();
        for (step, (lan, says)) in [
            (vec![], Look::Stay), // a computer that never had one, or no Linux
            (vec![a], Look::Stay),
            (vec![a, b], Look::StayBeside(vec![b])),
            (vec![a, b], Look::Stay),
            (vec![], Look::Gone),
            (vec![], Look::Stay),
            (vec![b], Look::Bind(Left::GAP)),
            (vec![], Look::Stay),
            (vec![a, b], Look::Stay),
            (vec![], Look::Gone),
            (vec![a, b], Look::Stay),
            (vec![a, b, c], Look::StayBeside(vec![b, c])),
            (vec![a], Look::Stay),
        ]
        .into_iter()
        .enumerate()
        {
            let lan = Lan {
                worth: lan,
                ..Lan::default()
            };
            assert_eq!(left.look(&[a], &lan, now), says, "step {step}: {lan:?}");
        }
    }

    /// #5336 — an address that stood there and was not worth a socket is no new
    /// one when it is all that is left: a failover `/32` beside the host's own,
    /// which is gone for a moment.
    #[test]
    fn an_address_that_only_fills_the_gap_waits() {
        let own = nic("eth0", CARD, &["192.0.2.5/24", "192.0.2.100/32"]);
        let gap = nic("eth0", CARD, &["192.0.2.100/32"]);
        let (path, socket) = (["eth0"], [Ipv4Addr::new(192, 0, 2, 5)]);
        let now = Instant::now();
        let later = now + Duration::from_secs(4);
        let mut left = Left::default();
        assert_eq!(left.look(&socket, &seen_on(&[own], &path), now), Look::Stay);
        let gap = seen_on(&[gap], &path);
        assert_eq!(gap.worth, [Ipv4Addr::new(192, 0, 2, 100)]);
        assert_eq!(left.look(&socket, &gap, now), Look::Bind(Left::GAP));
        let rest = Duration::from_secs(6);
        assert_eq!(left.look(&socket, &gap, later), Look::Bind(rest));
        assert_eq!(
            left.look(&socket, &seen_on(&[own], &path), later),
            Look::Stay
        );
    }

    /// #5336 — what the kernel's files of an interface say. The words are those
    /// of a Linux 6 kernel; the kernel test (`runtime.rs`) reads real ones. One
    /// that cannot be read is left to the route.
    #[test]
    fn the_kind_of_an_interface_is_read_from_the_kernels_files() {
        let net = std::env::temp_dir().join(format!("lan-follow-{}", std::process::id()));
        for (name, kind, state, holds) in [
            ("card", "1", "up", "device"),
            ("silent", "1", "unknown", "device"),
            ("bridge", "1", "up", "bridge"),
            ("ib", "32", "up", "device"),
            ("tap", "1", "up", "tun_flags"),
            ("tun", "65534", "unknown", "tun_flags"),
            ("lo", "772", "unknown", "queues"),
            ("pulled", "1", "down", "device"),
            ("peerless", "1", "lowerlayerdown", "queues"),
        ] {
            let of = net.join(name);
            std::fs::create_dir_all(of.join(holds)).unwrap();
            std::fs::write(of.join("type"), format!("{kind}\n")).unwrap();
            std::fs::write(of.join("operstate"), format!("{state}\n")).unwrap();
        }
        let found = |name: &str| kind_in(&net, name);
        for card in ["card", "silent", "ib"] {
            assert_eq!(found(card), CARD, "{card}");
        }
        for tunnel in ["tap", "tun", "lo"] {
            assert_eq!(found(tunnel), TUNNEL, "{tunnel}");
        }
        assert_eq!(found("bridge"), VIRTUAL);
        assert_eq!(found("pulled"), DEAD);
        assert!(!found("peerless").up);
        assert_eq!(found("not there"), VIRTUAL);
        let _ = std::fs::remove_dir_all(&net);
    }

    /// The rebuilds of `hours` on a host that gets a new address every
    /// `every` seconds, each one looked at again when it is due.
    fn rebuilds(mut pace: Pace, every: u64, hours: u64) -> Vec<u64> {
        let start = Instant::now();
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
        let storm = rebuilds(Pace::default(), 4, 1);
        assert_eq!(storm[..6], [0, 30, 90, 210, 450, 750], "the first ones");
        assert!(storm.len() <= 15, "{} in an hour: {storm:?}", storm.len());
        assert!(
            storm.windows(2).skip(4).all(|w| w[1] - w[0] >= 300),
            "{storm:?}"
        );

        // Somebody who walks between two networks waits for nothing.
        let walk = rebuilds(Pace::default(), 125, 1);
        assert!(
            walk.iter().all(|s| s % 125 == 0) && walk.len() == 29,
            "{walk:?}"
        );
    }

    /// #5346 — where the system tells of an address, the next change waits 5 s, and a
    /// host whose addresses never rest is bound anew every 30 s, as before.
    #[test]
    fn the_second_half_of_a_change_waits_five_seconds_and_a_storm_thirty() {
        let storm = rebuilds(Pace::told_by_the_system(), 1, 1);
        assert_eq!(storm[..6], [0, 5, 15, 35, 65, 95], "the first ones");
        assert!(storm.len() <= 123, "{} in an hour", storm.len());
        let pace = Pace::told_by_the_system();
        let resumed = Instant::now();
        let soon = pace.wait(Some(resumed), resumed + Duration::from_secs(1));
        assert_eq!(
            soon,
            Duration::from_secs(4),
            "behind another reason's rebuild"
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
