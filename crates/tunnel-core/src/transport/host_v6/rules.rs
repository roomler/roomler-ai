// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — the OS-side rules of Chrome's `net::GetNetworkList` (Chromium
//! `net/base`, pinned `e8bb4dd3bb25`), as pure functions over the plain data
//! each OS's reader gathers, so every rule has a cell on every OS. The readers
//! (`os_windows`, `os_linux`, `os_macos`) only gather the data and call these.

#![allow(dead_code, unused_imports, unused_variables, unused_mut)]

use std::collections::BTreeMap;
use std::net::Ipv6Addr;

use super::{AdapterType, Listed, OsRead, Why, renderer_type};

/// L7, M3 (and W3's spelling on Windows): a VMware host-side interface
/// (`network_interfaces_posix.cc:21-31`; the P2P socket manager passes
/// `EXCLUDE_HOST_SCOPE_VIRTUAL_INTERFACES`, `socket_manager.cc:332`).
pub fn is_vmware_host_name(name: &str) -> bool {
    // STUB.
    false
}

// ---- Windows (`network_interfaces_win.cc`) ---------------------------------

/// `IF_TYPE_ETHERNET_CSMACD` (ipifcons.h).
pub const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
/// `IF_TYPE_SOFTWARE_LOOPBACK`.
pub const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
/// `IF_TYPE_IEEE80211`.
pub const IF_TYPE_IEEE80211: u32 = 71;
/// `NL_DAD_STATE` (nldef.h): `IpDadStateInvalid` .. `IpDadStatePreferred`.
pub const IP_DAD_STATE_INVALID: i32 = 0;
pub const IP_DAD_STATE_TENTATIVE: i32 = 1;
pub const IP_DAD_STATE_DUPLICATE: i32 = 2;
pub const IP_DAD_STATE_DEPRECATED: i32 = 3;
pub const IP_DAD_STATE_PREFERRED: i32 = 4;
/// `IpPrefixOriginRouterAdvertisement`.
pub const IP_PREFIX_ORIGIN_ROUTER_ADVERTISEMENT: i32 = 4;
/// `IpSuffixOriginRandom`.
pub const IP_SUFFIX_ORIGIN_RANDOM: i32 = 5;

/// One adapter of `GetAdaptersAddresses`, as the rules read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinAdapter {
    /// `AdapterName`: the adapter's GUID, which Chrome names the network by.
    pub name: String,
    pub if_type: u32,
    /// `OperStatus == IfOperStatusUp`.
    pub oper_up: bool,
    /// `PhysicalAddress` when `PhysicalAddressLength` is 6.
    pub mac: Option<[u8; 6]>,
}

/// One IPv6 unicast address of an adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinUnicast {
    /// Read from `sin6_addr.u.Byte`.
    pub ip: Ipv6Addr,
    /// `OnLinkPrefixLength`.
    pub prefix_len: u8,
    pub dad_state: i32,
    pub prefix_origin: i32,
    pub suffix_origin: i32,
    pub preferred_lifetime: u32,
}

/// W1-W8 (`network_interfaces_win.cc:138-213`).
pub fn windows_rules(adapter: &WinAdapter, address: &WinUnicast) -> Result<Listed, Why> {
    // STUB: webrtc-util's list, every address named "" at /128, no flags.
    Ok(Listed {
        name: String::new(),
        ip: address.ip,
        prefix_len: 128,
        temporary: false,
        deprecated: false,
        kind: AdapterType::Unknown,
    })
}

// ---- Linux (`network_interfaces_linux.cc`, `address_tracker_linux.cc`) ------

/// `IFA_F_*` (linux/if_addr.h): the low 8 bits, which `/proc/net/if_inet6`
/// prints and Chrome reads from `ifaddrmsg.ifa_flags`.
pub const IFA_F_TEMPORARY: u8 = 0x01;
pub const IFA_F_OPTIMISTIC: u8 = 0x04;
pub const IFA_F_DADFAILED: u8 = 0x08;
pub const IFA_F_DEPRECATED: u8 = 0x20;
pub const IFA_F_TENTATIVE: u8 = 0x40;
/// `IFF_*` (linux/if.h).
pub const LINUX_IFF_UP: u32 = 0x1;
pub const LINUX_IFF_LOOPBACK: u32 = 0x8;
pub const LINUX_IFF_RUNNING: u32 = 0x40;
pub const LINUX_IFF_LOWER_UP: u32 = 0x10000;

/// One line of `/proc/net/if_inet6`: `"%pi6 %02x %02x %02x %02x %8s\n"`
/// (address, ifindex, prefix length, scope, `(u8) ifp->flags`, name;
/// `net/ipv6/addrconf.c`, `if6_seq_show`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IfInet6 {
    pub ip: Ipv6Addr,
    pub ifindex: u32,
    pub prefix_len: u8,
    pub scope: u8,
    pub flags: u8,
    pub name: String,
}

/// Parse one line, split on whitespace: `%8s` pads a short name and prints a
/// long one whole.
pub fn parse_if_inet6(line: &str) -> Option<IfInet6> {
    let mut fields = line.split_whitespace();
    let hex = fields.next()?;
    if hex.len() != 32 {
        return None;
    }
    let ip = Ipv6Addr::from(u128::from_str_radix(hex, 16).ok()?);
    let ifindex = u32::from_str_radix(fields.next()?, 16).ok()?;
    let prefix_len = u8::from_str_radix(fields.next()?, 16).ok()?;
    let scope = u8::from_str_radix(fields.next()?, 16).ok()?;
    let flags = u8::from_str_radix(fields.next()?, 16).ok()?;
    let name = fields.next()?.to_string();
    Some(IfInet6 {
        ip,
        ifindex,
        prefix_len,
        scope,
        flags,
        name,
    })
}

/// A link as the rules read it: its flags (getifaddrs' `ifa_flags`, the link's
/// `ifi_flags`) and its type (L8: `SIOCGIWNAME`, then `SIOCETHTOOL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxLink {
    pub flags: u32,
    pub kind: AdapterType,
}

/// L1-L8 (`network_interfaces_linux.cc:133-196`). `link` is `None` where the
/// address's interface has no link the reader saw.
pub fn linux_rules(line: &IfInet6, link: Option<&LinuxLink>) -> Result<Listed, Why> {
    // STUB: every address, no flags.
    Ok(Listed {
        name: line.name.clone(),
        ip: line.ip,
        prefix_len: line.prefix_len,
        temporary: false,
        deprecated: false,
        kind: AdapterType::Unknown,
    })
}

/// The whole of `/proc/net/if_inet6` through [`linux_rules`]: one entry per
/// address, the last line for an address winning (L9: Chrome's map is keyed by
/// address, `address_tracker_linux.cc:522`, `:535-547`), in ascending address
/// order (Chrome's list is a `std::map<IPAddress, ifaddrmsg>`,
/// `address_map_linux.h:35`, which B1 walks).
pub fn linux_list(text: &str, mut link: impl FnMut(&str) -> Option<LinuxLink>) -> OsRead {
    // STUB: every line, in file order.
    let mut read = OsRead::default();
    for line in text.lines().filter_map(parse_if_inet6) {
        match linux_rules(&line, link(&line.name).as_ref()) {
            Ok(listed) => read.listed.push(listed),
            Err(why) => read.dropped.push((line.ip, why)),
        }
    }
    read
}

// ---- macOS (`network_interfaces_getifaddrs.cc`) -----------------------------

/// `IFF_*` (BSD net/if.h).
pub const BSD_IFF_UP: u32 = 0x1;
pub const BSD_IFF_LOOPBACK: u32 = 0x8;
pub const BSD_IFF_RUNNING: u32 = 0x40;
/// `IN6_IFF_*`, XNU `bsd/netinet6/in6_var.h` (the KAME values).
pub const IN6_IFF_ANYCAST: u32 = 0x0001;
pub const IN6_IFF_TENTATIVE: u32 = 0x0002;
pub const IN6_IFF_DUPLICATED: u32 = 0x0004;
pub const IN6_IFF_DETACHED: u32 = 0x0008;
pub const IN6_IFF_DEPRECATED: u32 = 0x0010;
pub const IN6_IFF_TEMPORARY: u32 = 0x0080;

/// One IPv6 entry of `getifaddrs`, as the rules read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacEntry {
    pub name: String,
    pub ifa_flags: u32,
    pub ip: Ipv6Addr,
    /// The netmask's address; `None` without one.
    pub netmask: Option<Ipv6Addr>,
    /// `SIOCGIFAFLAG_IN6`'s flags; `None` where the ioctl failed or there was
    /// no socket to ask on (M4's two fallbacks: the address is kept).
    pub in6_flags: Option<u32>,
    /// M7: `SIOCGIFMEDIA`'s type; unknown where it failed.
    pub kind: AdapterType,
}

/// M1-M7 (`network_interfaces_getifaddrs.cc:141-227`).
pub fn macos_rules(entry: &MacEntry) -> Result<Listed, Why> {
    // STUB: webrtc-util's list: the netmask, /128 without one, no flags.
    Ok(Listed {
        name: entry.name.clone(),
        ip: entry.ip,
        prefix_len: entry
            .netmask
            .map_or(128, |m| u128::from(m).leading_ones() as u8),
        temporary: false,
        deprecated: false,
        kind: AdapterType::Unknown,
    })
}

/// BSD's `_IOWR(group, num, len)` (`sys/ioccom.h`): in and out, the length in
/// bits 16-28.
pub const fn iowr(group: u8, num: u8, len: usize) -> u32 {
    // STUB.
    0
}
