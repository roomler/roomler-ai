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
//! Where the flags cannot be read ([`os_read`] is `None`, or its task panics),
//! each OS offers what its agents offered before #4947 ([`HostV6::unread`]):
//! none on Windows, every IPv6 address the list holds elsewhere.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU8, Ordering};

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
/// (B2, then B5's pick), the interface each is on, the same addresses as a
/// set, and each address left out with its rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub order: Vec<Ipv6Addr>,
    /// The name of the interface each address of `order` is on, as its reader
    /// named it, so a peer's own interface-name rule can be told apart in the
    /// log ([`HostV6::describe_after`]).
    pub names: Vec<String>,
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
    let mut left_out = Vec::new();
    let mut networks: Vec<Network> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for listed in list {
        // R1 (`ipc_network_manager.cc:159-166`).
        if let Some(why) = renderer_drop(&listed.ip, listed.deprecated) {
            left_out.push((listed.ip, why));
            continue;
        }
        // R2: the network's key, `name%prefix/len` (`network.cc:262-268`). Its
        // addresses keep the list's order (B1; RULES.md on `MergeNetworkList`).
        let key = network_key(&listed.name, &listed.ip, listed.prefix_len);
        match by_key.get(&key) {
            Some(&at) => networks[at].ips.push(listed),
            None => {
                by_key.insert(key.clone(), networks.len());
                networks.push(Network {
                    key,
                    kind: listed.kind,
                    ips: vec![listed],
                });
            }
        }
    }
    // B1: each network's best address; the others are left out.
    let mut best: Vec<(Ipv6Addr, &Network)> = Vec::new();
    for network in &networks {
        let Some((ip, temporary)) = best_ip(&network.ips) else {
            continue;
        };
        for other in &network.ips {
            if other.ip != ip {
                left_out.push((
                    other.ip,
                    Why::NotBest {
                        temporary_chosen: temporary,
                    },
                ));
            }
        }
        // B4: a loopback-typed network gets no candidate (`network.h:58`,
        // `basic_port_allocator.cc:713-718`).
        if network.kind == AdapterType::Loopback {
            left_out.push((ip, Why::LoopbackNetwork));
            continue;
        }
        best.push((ip, network));
    }
    // B2: adapter type, then the best address's precedence (higher first),
    // then the key (`network.cc:93-115`).
    best.sort_by(|(a_ip, a), (b_ip, b)| {
        (a.kind as u32)
            .cmp(&(b.kind as u32))
            .then(precedence(b_ip).cmp(&precedence(a_ip)))
            .then(a.key.cmp(&b.key))
    });
    // B5 (`basic_port_allocator.cc:759-794`).
    let picked: Vec<(Ipv6Addr, &Network)> = if best.len() <= MAX_IPV6_NETWORKS {
        best
    } else {
        let mut remaining = best;
        let mut picked = Vec::new();
        let mut turn = 0;
        while picked.len() < MAX_IPV6_NETWORKS && turn < CAP_TURNS.len() * MAX_IPV6_NETWORKS {
            let kind = CAP_TURNS[turn % CAP_TURNS.len()];
            if let Some(at) = remaining.iter().position(|(_, n)| n.kind == kind) {
                picked.push(remaining.remove(at));
            }
            turn += 1;
        }
        left_out.extend(remaining.iter().map(|(ip, _)| (*ip, Why::Cap)));
        picked
    };
    Selection {
        order: picked.iter().map(|(ip, _)| *ip).collect(),
        // Every address of a network is on the network's interface (R2's key).
        names: picked.iter().map(|(_, n)| n.ips[0].name.clone()).collect(),
        offered: picked.iter().map(|(ip, _)| *ip).collect(),
        left_out,
    }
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
    let bits = u32::from(prefix_len.min(128));
    let mask = if bits == 0 {
        0
    } else {
        u128::MAX << (128 - bits)
    };
    let prefix = Ipv6Addr::from(u128::from(*ip) & mask);
    format!("{name}%{prefix}/{prefix_len}")
}

/// B3: libwebrtc's precedence (`ip_address.cc:610-633`).
pub fn precedence(ip: &Ipv6Addr) -> u8 {
    let o = ip.octets();
    if is_loopback(ip) {
        60
    } else if is_ula(ip) {
        50
    } else if ip.to_ipv4_mapped().is_some() {
        30
    } else if o[0] == 0x20 && o[1] == 0x02 {
        20
    } else if is_teredo(ip) {
        10
    } else if v4_compatible(ip).is_some()
        || (o[0] == 0xfe && o[1] & 0xc0 == 0xc0)
        || (o[0] == 0x3f && o[1] == 0xfe)
    {
        1
    } else {
        40
    }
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
    let mut kind = os;
    if kind == AdapterType::Unknown {
        kind = type_from_name(name);
    }
    if mac.is_some_and(|mac| VPN_MACS.contains(&mac)) {
        kind = AdapterType::Vpn;
    }
    kind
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
    read_os()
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
    /// The flags could not be read, off Windows: every IPv6 address listed.
    Unread,
    /// Review F1's N5 — the flags could not be read, on Windows: no IPv6 host
    /// candidate, what every Windows agent offered before #4947.
    UnreadNone,
}

impl HostV6 {
    /// The switch this process follows ([`switch_on`]), then the OS's list,
    /// read on tokio's blocking pool ([`Self::read_off_the_workers`]).
    pub async fn now() -> Self {
        Self::read_off_the_workers(switch_on(), os_read).await
    }

    /// [`Self::now`] with the switch and the reader passed in. The reader runs
    /// on tokio's blocking pool, never on an async worker: `GetAdaptersAddresses`,
    /// `/proc/net/if_inet6`, `getifaddrs` and the type ioctls are blocking calls,
    /// which Chrome too runs off its I/O thread (`ScopedBlockingCall`,
    /// `network_interfaces_win.cc:249-252`). It is not called while the switch
    /// is off. A read whose task fails (a panic) is a failed read ([`Self::unread`]).
    pub async fn read_off_the_workers(
        switch_on: bool,
        read: impl FnOnce() -> Option<OsRead> + Send + 'static,
    ) -> Self {
        if !switch_on {
            return Self::Off;
        }
        match tokio::task::spawn_blocking(read).await {
            Ok(read) => Self::from_read(true, || read),
            Err(e) => {
                tracing::warn!(error = %e, "the IPv6 host read failed: IPv6 host flags unread");
                Self::unread()
            }
        }
    }

    /// [`Self::now`]'s decision over a read already made, or made here: the
    /// reader is not called while the switch is off.
    pub fn from_read(switch_on: bool, read: impl FnOnce() -> Option<OsRead>) -> Self {
        if !switch_on {
            return Self::Off;
        }
        match read() {
            Some(read) => Self::AsChrome(select_read(&read)),
            None => Self::unread(),
        }
    }

    /// May ICE gather a host candidate on `ip`? Every IPv4 address may.
    pub fn keeps(&self, ip: IpAddr) -> bool {
        match (self, ip) {
            (_, IpAddr::V4(_)) => true,
            (Self::Off | Self::UnreadNone, IpAddr::V6(_)) => false,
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

    /// [`Self::describe`] for a peer that applies rules of its own after the
    /// selection: `later` names the rule that leaves out an address the
    /// selection offers, given the name of the interface it is on, or `None`
    /// where the peer keeps it. The line then offers what the peer offers.
    pub fn describe_after(&self, later: impl Fn(&str, Ipv6Addr) -> Option<&'static str>) -> String {
        let selection = match self {
            Self::Off => return "no IPv6 host candidates (ice_host_ipv6 off)".to_string(),
            // Review F1's N1: a session's own rules still leave out theirs.
            Self::Unread => {
                return "IPv6 host candidates on every listed address, less what this session's \
                        own rules leave out (the flags could not be read)"
                    .to_string();
            }
            Self::UnreadNone => {
                return "no IPv6 host candidates (the flags could not be read; Windows then \
                        offers none, as before #4947)"
                    .to_string();
            }
            Self::AsChrome(selection) => selection,
        };
        let mut offered: Vec<String> = Vec::new();
        let mut dropped_later: Vec<(Ipv6Addr, &'static str)> = Vec::new();
        for (at, ip) in selection.order.iter().enumerate() {
            let name = selection.names.get(at).map_or("", String::as_str);
            match later(name, *ip) {
                Some(rule) => dropped_later.push((*ip, rule)),
                None => offered.push(ip.to_string()),
            }
        }
        // Review R5: the selection's own decisions first (B1, B4, B5), then the
        // peer's rules, then the OS's and R1's. A link-local, loopback or
        // MAC-based address is counted, never named: a host holds many
        // link-local ones, and an EUI-64 address carries the MAC.
        let mut named: Vec<String> = Vec::new();
        let mut counted = [0usize; 3];
        let mut note = |ip: &Ipv6Addr, rule: &str| match unnamed(ip) {
            Some(kind) => counted[kind] += 1,
            None => named.push(format!("{ip} ({rule})")),
        };
        let selections =
            |why: &Why| matches!(why, Why::NotBest { .. } | Why::LoopbackNetwork | Why::Cap);
        for (ip, why) in selection.left_out.iter().filter(|(_, w)| selections(w)) {
            note(ip, why.as_str());
        }
        for (ip, rule) in &dropped_later {
            note(ip, rule);
        }
        for (ip, why) in selection.left_out.iter().filter(|(_, w)| !selections(w)) {
            note(ip, why.as_str());
        }
        let more = named.len().saturating_sub(DESCRIBED_LEFT_OUT);
        named.truncate(DESCRIBED_LEFT_OUT);
        if more > 0 {
            named.push(format!("{more} more"));
        }
        for (count, kind) in counted.iter().zip(UNNAMED) {
            if *count > 0 {
                named.push(format!("{count} {kind}"));
            }
        }
        let offered = if offered.is_empty() {
            "none".to_string()
        } else {
            offered.join(", ")
        };
        if named.is_empty() {
            format!("IPv6 host candidates as Chrome's: {offered}")
        } else {
            format!(
                "IPv6 host candidates as Chrome's: {offered}; left out: {}",
                named.join(", ")
            )
        }
    }

    /// For a log line: which IPv6 addresses get a host candidate, and why
    /// each other one does not, at most [`DESCRIBED_LEFT_OUT`] of them named.
    pub fn describe(&self) -> String {
        self.describe_after(|_, _| None)
    }

    /// Where the flags could not be read, this OS's agents' offer before
    /// #4947 (review F1's N5): [`Self::UnreadNone`] on Windows, so a failed
    /// read never offers a set no released Windows agent offered;
    /// [`Self::Unread`] elsewhere.
    fn unread() -> Self {
        Self::unread_on(cfg!(windows))
    }

    /// [`Self::unread`] for Windows or not, so every OS's cells hold both.
    fn unread_on(windows: bool) -> Self {
        if windows {
            Self::UnreadNone
        } else {
            Self::Unread
        }
    }
}

/// [`HostV6::describe`] names at most this many left-out addresses.
pub const DESCRIBED_LEFT_OUT: usize = 12;

/// The kinds of address [`HostV6::describe`] counts and never names, in the
/// order it counts them.
const UNNAMED: [&str; 3] = ["link-local", "loopback", "EUI-64"];

/// Which of [`UNNAMED`] `ip` is, judged as R1 judges it: loopback, then
/// link-local, then MAC-based.
fn unnamed(ip: &Ipv6Addr) -> Option<usize> {
    if is_loopback(ip) {
        Some(1)
    } else if is_link_local(ip) {
        Some(0)
    } else if is_mac_based(ip) {
        Some(2)
    } else {
        None
    }
}

/// #4947 (review R2) — the machine's IPv6 host switch, as this process last
/// heard it from its root half's status ([`note_machine_switch`]): 0 not said,
/// 1 off, 2 on.
static MACHINE_SWITCH: AtomicU8 = AtomicU8::new(0);

/// Record what a root half's status said of its IPv6 host switch
/// (`NodeStatus::ice_host_ipv6`): `None` from a root half older than the
/// field. A two-row Mac's per-user half runs its own row's sessions from its
/// own file, while the key is the machine's (`config_surface::Owner::Machine`):
/// its feed of the root half's status (roomlerd's `person_socket`) notes the
/// root half's switch here, as it records the machine's overlay blocks
/// (#4591), and [`switch_on`] takes an off from it.
pub fn note_machine_switch(said: Option<bool>) {
    let noted = match said {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    MACHINE_SWITCH.store(noted, Ordering::Relaxed);
}

/// The machine's IPv6 host switch as last noted, or `None` where no root half
/// said it: off a two-row Mac's per-user half, before its first answer, or
/// from a root half older than the field.
pub fn machine_switch() -> Option<bool> {
    match MACHINE_SWITCH.load(Ordering::Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// The IPv6 host switch this process's sessions and tunnel peers follow: on
/// only while this process's own read (`ice_host_ipv6`,
/// [`super::webrtc_dc::ipv6_hosts`]) is on and the machine's word, where its
/// root half said one ([`machine_switch`]), is on too. Review F1-1: an off wins
/// from either side, so the root half's off reaches a per-user half's
/// sessions, and that half's own off (its file, its environment, a push to its
/// own row) stands under a root half that says on; a per-user half can only
/// take its own candidates away. What a daemon's status says it follows
/// (`NodeStatus::ice_host_ipv6`).
pub fn switch_on() -> bool {
    machine_switch() != Some(false) && super::webrtc_dc::ipv6_hosts()
}

/// Review F1's N2 — `fd` once `set` marks it closed on exec (macOS:
/// `fcntl(F_SETFD, FD_CLOEXEC)`); where `set` fails, `fd` is closed and the
/// result is -1, as where no socket opened (`fd` < 0), so the reader goes on
/// with no socket (M4's fallback) and never with one a child can inherit.
#[cfg(any(target_os = "macos", test))]
fn closed_on_exec(
    fd: std::ffi::c_int,
    set: impl FnOnce(std::ffi::c_int) -> std::ffi::c_int,
    close: impl FnOnce(std::ffi::c_int),
) -> std::ffi::c_int {
    if fd < 0 {
        return -1;
    }
    if set(fd) == -1 {
        close(fd);
        return -1;
    }
    fd
}
