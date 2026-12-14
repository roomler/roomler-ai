// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — the IPv6 addresses this device offers host candidates on: exactly
//! the ones Chrome would gather on, on Windows, Linux and macOS.
//!
//! Chrome lists the host's addresses in its browser process (`net::GetNetworkList`,
//! with the OS's flags: [`rules`]), its renderer drops some and groups the rest
//! into networks, and libwebrtc gathers one host candidate per network, on that
//! network's best address, for at most five IPv6 networks ([`select`]). The rule
//! table, with each rule's source line at the pinned revisions, is in
//! `docs/remote-control.md` §4.4. Pinned: Chromium `e8bb4dd3bb25`, WebRTC
//! `67c03390d234`.
//!
//! One selection serves both filters: a remote-desktop session's
//! (`RcOverlay::local_ip_filter` in roomlerd) and a tunnel peer's
//! ([`super::webrtc_dc::host_ip_filter`]). Each reads [`HostV6::now`] once,
//! when the filter is built; the filter then judges each address by a set
//! lookup ([`HostV6::keeps`]). The fork hands the filter every address already
//! in the host's byte order (`crates/vendored/webrtc-ice/src/util/mod.rs`,
//! `host_order` before the filter), so the lookup is right on Windows too.
//!
//! The fork's own list is webrtc-util's snapshot, taken when the ICE agent is
//! made, just after this read: an address that appears between the two is not
//! in the set, and gets no host candidate in that gather.
//!
//! Where the flags cannot be read ([`os_read`] is `None`), the filter is the
//! one #4947 shipped first: every IPv6 address the list holds
//! ([`HostV6::Unread`]).

#![allow(dead_code, unused_imports, unused_variables, unused_mut)]

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub mod rules;

#[cfg(windows)]
mod os_windows;

#[cfg(target_os = "linux")]
mod os_linux;

#[cfg(target_os = "macos")]
mod os_macos;

#[cfg(test)]
mod tests;

/// libwebrtc's `AdapterType`, by value (`rtc_base/network_constants.h:60-78`).
/// Chrome's desktop readers give Ethernet, Wi-Fi or unknown; the renderer's
/// name and MAC rules give loopback and VPN ([`renderer_type`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum AdapterType {
    #[default]
    Unknown = 0,
    Ethernet = 1,
    Wifi = 2,
    Cellular = 4,
    Vpn = 8,
    Loopback = 16,
    Any = 32,
}

/// One IPv6 address as Chrome's browser process lists it, after the OS-side
/// rules ([`rules`]): its interface's name, the on-link prefix length, the two
/// flags the renderer reads, and the adapter type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub ip: Ipv6Addr,
    pub prefix_len: u8,
    pub temporary: bool,
    pub deprecated: bool,
    pub kind: AdapterType,
}

/// Why an IPv6 address gets no host candidate: the rule that left it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// W1, L1, M1: on the loopback interface.
    LoopbackInterface,
    /// W2, L1, M1: the interface is not up (or, on Linux, not running or
    /// without carrier).
    Down,
    /// W3, L7, M3: a VMware host-side interface (`VMnet`, `vmnet`, `vnic`).
    VirtualHostInterface,
    /// W4, L3, M4: duplicate address detection still runs.
    Tentative,
    /// W4, M4: duplicate address detection found it in use.
    Duplicate,
    /// W4: a DAD state of invalid.
    Invalid,
    /// L3: optimistic DAD.
    Optimistic,
    /// L3: DAD failed.
    DadFailed,
    /// M4: an anycast address.
    Anycast,
    /// M4: detached from its link.
    Detached,
    /// L2, M2: `::1` or `::`.
    LoopbackOrUnspecified,
    /// R1: its interface identifier is the MAC (EUI-64).
    MacBased,
    /// R1 (and W4's deprecated DAD state): deprecated.
    Deprecated,
    /// R1: link-local.
    LinkLocal,
    /// R1: loopback.
    Loopback,
    /// B1: another address of its network is that network's best, a
    /// temporary one when `temporary_chosen`.
    NotBest { temporary_chosen: bool },
    /// B4: its network's adapter type is loopback.
    LoopbackNetwork,
    /// B5: its network is past the cap of five IPv6 networks.
    Cap,
}

impl Why {
    /// The rule in a few words, for the session's `rc ICE` line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LoopbackInterface => "loopback interface",
            Self::Down => "interface down",
            Self::VirtualHostInterface => "VMware host interface",
            Self::Tentative => "tentative",
            Self::Duplicate => "duplicate",
            Self::Invalid => "invalid",
            Self::Optimistic => "optimistic",
            Self::DadFailed => "DAD failed",
            Self::Anycast => "anycast",
            Self::Detached => "detached",
            Self::LoopbackOrUnspecified => "loopback or unspecified",
            Self::MacBased => "EUI-64",
            Self::Deprecated => "deprecated",
            Self::LinkLocal => "link-local",
            Self::Loopback => "loopback",
            Self::NotBest {
                temporary_chosen: true,
            } => "temporary preferred",
            Self::NotBest {
                temporary_chosen: false,
            } => "one per network",
            Self::LoopbackNetwork => "loopback network",
            Self::Cap => "past the cap of 5 networks",
        }
    }
}

/// What a reader of the OS's list gives: the listed addresses, in Chrome's list
/// order, and the IPv6 addresses the OS-side rules left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsRead {
    pub listed: Vec<Listed>,
    pub dropped: Vec<(Ipv6Addr, Why)>,
}

/// The selection: the addresses offered, in the order libwebrtc gathers them
/// (B2, then B5's pick), the same as a set, and each address left out with its
/// rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub order: Vec<Ipv6Addr>,
    pub offered: BTreeSet<Ipv6Addr>,
    pub left_out: Vec<(Ipv6Addr, Why)>,
}

/// B5: at most this many IPv6 networks (`port_allocator.h:118`,
/// `peer_connection_interface.h:469`).
pub const MAX_IPV6_NETWORKS: usize = 5;

/// B5's adapter types, in the order its turns take them
/// (`basic_port_allocator.cc:767-770`).
const CAP_TURNS: [AdapterType; 7] = [
    AdapterType::Ethernet,
    AdapterType::Loopback,
    AdapterType::Wifi,
    AdapterType::Cellular,
    AdapterType::Vpn,
    AdapterType::Unknown,
    AdapterType::Any,
];

/// The IPv6 host addresses Chrome would gather on, from Chrome's list.
pub fn chrome_v6_hosts(list: &[Listed]) -> BTreeSet<Ipv6Addr> {
    select(list).offered
}

/// One network (R2): its key, its adapter type and its addresses, in list order.
struct Network<'a> {
    key: String,
    kind: AdapterType,
    ips: Vec<&'a Listed>,
}

/// The renderer's and libwebrtc's half, over Chrome's list: R1, R2, B1, B4,
/// then B5 over B2's order.
pub fn select(list: &[Listed]) -> Selection {
    // STUB (cells first): #4947's first filter, every address but the fork's
    // link-local and loopback ones, in list order.
    let mut selection = Selection::default();
    for listed in list {
        if listed.ip.segments()[0] & 0xffc0 == 0xfe80 {
            selection.left_out.push((listed.ip, Why::LinkLocal));
        } else if listed.ip.is_loopback() {
            selection.left_out.push((listed.ip, Why::Loopback));
        } else {
            selection.order.push(listed.ip);
            selection.offered.insert(listed.ip);
        }
    }
    selection
}

/// [`select`] over a reader's list, with the reader's own drops first.
pub fn select_read(read: &OsRead) -> Selection {
    let mut selection = select(&read.listed);
    let mut left_out = read.dropped.clone();
    left_out.append(&mut selection.left_out);
    selection.left_out = left_out;
    selection
}

/// R1: the renderer drops a MAC-based, deprecated, link-local or loopback IPv6
/// address (`ipc_network_manager.cc:159-166`).
fn renderer_drop(ip: &Ipv6Addr, deprecated: bool) -> Option<Why> {
    if is_mac_based(ip) {
        Some(Why::MacBased)
    } else if deprecated {
        Some(Why::Deprecated)
    } else if is_link_local(ip) {
        Some(Why::LinkLocal)
    } else if is_loopback(ip) {
        Some(Why::Loopback)
    } else {
        None
    }
}

/// B1: `Network::GetBestIP` (`network.cc:1207-1252`) over a network's addresses
/// in list order: a deprecated one never; the first temporary non-ULA; else the
/// last non-ULA; else the last ULA (`fc00::/7`). With whether it is temporary.
fn best_ip(ips: &[&Listed]) -> Option<(Ipv6Addr, bool)> {
    let mut selected = None;
    let mut ula = None;
    for listed in ips {
        if listed.deprecated {
            continue;
        }
        if is_ula(&listed.ip) {
            ula = Some((listed.ip, listed.temporary));
            continue;
        }
        selected = Some((listed.ip, listed.temporary));
        if listed.temporary {
            break;
        }
    }
    selected.or(ula)
}

/// R2: libwebrtc's network key, `name%prefix/len`, the prefix the address
/// truncated to `prefix_len` bits (`network.cc:262-268`; `TruncateIP`).
pub fn network_key(name: &str, ip: &Ipv6Addr, prefix_len: u8) -> String {
    // STUB: no networks.
    name.to_string()
}

/// B3: libwebrtc's precedence (`ip_address.cc:610-633`).
pub fn precedence(ip: &Ipv6Addr) -> u8 {
    // STUB.
    40
}

/// `IPIsMacBased` (`ip_address.cc:565-569`): the U/L bit set and `ff:fe` in
/// bytes 11-12.
pub fn is_mac_based(ip: &Ipv6Addr) -> bool {
    let o = ip.octets();
    o[8] & 0x02 != 0 && o[11] == 0xff && o[12] == 0xfe
}

/// `IPIsULA`: `fc00::/7` (`ip_address.cc:584-591`).
pub fn is_ula(ip: &Ipv6Addr) -> bool {
    ip.octets()[0] & 0xfe == 0xfc
}

/// `IPIsTeredo`: `2001::/32`.
fn is_teredo(ip: &Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0x2001 && s[1] == 0
}

/// `IPIsV4Compatibility`: `::/96` holding an IPv4 address other than 0 and 1.
fn v4_compatible(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let o = ip.octets();
    let v4 = u32::from_be_bytes([o[12], o[13], o[14], o[15]]);
    (o[..12].iter().all(|b| *b == 0) && v4 > 1).then(|| Ipv4Addr::from(v4))
}

/// `NormalizeWithCheckForEmbeddedIPv4Address` (`ip_address.cc:207-234`): the
/// IPv4 address a v4-mapped, v4-compatible, NAT64, Teredo or ISATAP address
/// embeds, which the loopback and link-local tests judge instead.
fn embedded_v4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let o = ip.octets();
    let low = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
    if let Some(v4) = ip.to_ipv4_mapped() {
        Some(v4)
    } else if let Some(v4) = v4_compatible(ip) {
        Some(v4)
    } else if o[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0] {
        Some(low)
    } else if is_teredo(ip) {
        Some(Ipv4Addr::from(!u32::from(low)))
    } else if (o[8] == 0x00 || o[8] == 0x02) && o[9] == 0x00 && o[10] == 0x5e && o[11] == 0xfe {
        Some(low)
    } else {
        None
    }
}

/// `IPIsLinkLocal` (`ip_address.cc:543-560`): `fe80::/10`, or an embedded
/// `169.254/16`.
pub fn is_link_local(ip: &Ipv6Addr) -> bool {
    match embedded_v4(ip) {
        Some(v4) => v4.is_link_local(),
        None => ip.segments()[0] & 0xffc0 == 0xfe80,
    }
}

/// `IPIsLoopback` (`ip_address.cc:369-392`): `::1`, or an embedded `127/8`.
pub fn is_loopback(ip: &Ipv6Addr) -> bool {
    match embedded_v4(ip) {
        Some(v4) => v4.is_loopback(),
        None => ip.is_loopback(),
    }
}

/// R3 and R4: the renderer's adapter type (`ipc_network_manager.cc:128-141`).
/// The OS's type; an unknown one from the name (`network.cc:269-336`, the
/// desktop arms); a VPN wherever the MAC is a known VPN client's
/// (`network.cc:74-81`, `:584-595`).
pub fn renderer_type(os: AdapterType, name: &str, mac: Option<[u8; 6]>) -> AdapterType {
    // STUB: no name or MAC rule.
    os
}

/// R4: Cisco AnyConnect (SSL, IPsec) and GlobalProtect (`network.cc:74-81`).
const VPN_MACS: [[u8; 6]; 3] = [
    [0x00, 0x05, 0x9a, 0x3c, 0x7a, 0x00],
    [0x00, 0x05, 0x9a, 0x3c, 0x78, 0x00],
    [0x02, 0x50, 0x41, 0x00, 0x00, 0x01],
];

/// R3: `GetAdapterTypeFromName` (`network.cc:285-336`): a name that is a type
/// name followed by digits only.
fn type_from_name(name: &str) -> AdapterType {
    let is = |type_name: &str| {
        name.strip_prefix(type_name)
            .is_some_and(|rest| rest.bytes().all(|c| c.is_ascii_digit()))
    };
    if is("lo") {
        AdapterType::Loopback
    } else if is("eth") {
        AdapterType::Ethernet
    } else if is("wlan") || is("v4-wlan") {
        AdapterType::Wifi
    } else if ["ipsec", "tun", "utun", "tap", "tailscale", "Tailscale"]
        .iter()
        .any(|t| is(t))
    {
        AdapterType::Vpn
    } else {
        AdapterType::Unknown
    }
}

/// The OS's list as Chrome reads it, or `None` where the flags cannot be read
/// (`GetAdaptersAddresses` fails on Windows; `/proc/net/if_inet6` or
/// `getifaddrs` fails on Linux; `getifaddrs` fails on macOS; any other target).
pub fn os_read() -> Option<OsRead> {
    // STUB: flags never read.
    None
}

#[cfg(windows)]
use os_windows::read as read_os;

#[cfg(target_os = "linux")]
use os_linux::read as read_os;

#[cfg(target_os = "macos")]
use os_macos::read as read_os;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read_os() -> Option<OsRead> {
    None
}

/// [`os_read`]'s listed addresses.
pub fn os_list() -> Option<Vec<Listed>> {
    os_read().map(|read| read.listed)
}

/// The device's IPv6 host candidates, read once when a filter is built: the
/// switch (`ice_host_ipv6`, [`super::webrtc_dc::ipv6_hosts`]), then the OS's
/// list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostV6 {
    /// The switch is off: no IPv6 host candidate.
    Off,
    /// Exactly the addresses Chrome would gather on.
    AsChrome(Selection),
    /// The flags could not be read: every IPv6 address the list holds.
    Unread,
}

impl HostV6 {
    /// The switch as this process reads it, then the OS's list.
    pub fn now() -> Self {
        Self::from_read(super::webrtc_dc::ipv6_hosts(), os_read)
    }

    /// [`Self::now`] with the switch and the reader passed in. The reader is
    /// not called while the switch is off.
    pub fn from_read(switch_on: bool, read: impl FnOnce() -> Option<OsRead>) -> Self {
        // STUB: #4947's switch alone.
        if switch_on { Self::Unread } else { Self::Off }
    }

    /// May ICE gather a host candidate on `ip`? Every IPv4 address may.
    pub fn keeps(&self, ip: IpAddr) -> bool {
        match (self, ip) {
            (_, IpAddr::V4(_)) => true,
            (Self::Off, IpAddr::V6(_)) => false,
            (Self::AsChrome(selection), IpAddr::V6(v6)) => selection.offered.contains(&v6),
            // The flags were not read: the filter #4947 shipped first, which
            // keeps every IPv6 address; the fork still drops `::1` and
            // link-local ones (`util/mod.rs`, `host_ips`).
            (Self::Unread, IpAddr::V6(_)) => true,
        }
    }

    /// Does this filter drop any address? Not when [`Self::Unread`].
    pub fn filters(&self) -> bool {
        !matches!(self, Self::Unread)
    }

    /// For a log line: which IPv6 addresses get a host candidate, and why
    /// each other one does not, at most [`DESCRIBED_LEFT_OUT`] of them.
    pub fn describe(&self) -> String {
        match self {
            Self::Off => "no IPv6 host candidates (ice_host_ipv6 off)".to_string(),
            Self::Unread => {
                "IPv6 host candidates on every listed address (the flags could not be read)"
                    .to_string()
            }
            Self::AsChrome(selection) => {
                let offered = if selection.order.is_empty() {
                    "none".to_string()
                } else {
                    selection
                        .order
                        .iter()
                        .map(Ipv6Addr::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut left_out: Vec<String> = selection
                    .left_out
                    .iter()
                    .take(DESCRIBED_LEFT_OUT)
                    .map(|(ip, why)| format!("{ip} ({})", why.as_str()))
                    .collect();
                let more = selection.left_out.len().saturating_sub(DESCRIBED_LEFT_OUT);
                if more > 0 {
                    left_out.push(format!("{more} more"));
                }
                if left_out.is_empty() {
                    format!("IPv6 host candidates as Chrome's: {offered}")
                } else {
                    format!(
                        "IPv6 host candidates as Chrome's: {offered}; left out: {}",
                        left_out.join(", ")
                    )
                }
            }
        }
    }
}

/// [`HostV6::describe`] names at most this many left-out addresses.
pub const DESCRIBED_LEFT_OUT: usize = 12;
