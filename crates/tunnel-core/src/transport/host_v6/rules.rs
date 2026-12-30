// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — the OS-side rules of Chrome's `net::GetNetworkList` (Chromium
//! `net/base`, pinned `e8bb4dd3bb25`), as pure functions over the plain data
//! each OS's reader gathers, so every rule has a cell on every OS. The readers
//! (`os_windows`, `os_linux`, `os_macos`) only gather the data and call these.

use std::collections::BTreeMap;
use std::net::Ipv6Addr;

use super::{AdapterType, Listed, OsRead, Why, renderer_type};

/// L7, M3 (and W3's spelling on Windows): a VMware host-side interface
/// (`network_interfaces_posix.cc:21-31`; the P2P socket manager passes
/// `EXCLUDE_HOST_SCOPE_VIRTUAL_INTERFACES`, `socket_manager.cc:332`).
pub fn is_vmware_host_name(name: &str) -> bool {
    name.contains("vmnet") || name.contains("vnic")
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
    // W1 (`:143-146`).
    if adapter.if_type == IF_TYPE_SOFTWARE_LOOPBACK {
        return Err(Why::LoopbackInterface);
    }
    // W2 (`:148-150`).
    if !adapter.oper_up {
        return Err(Why::Down);
    }
    // W3 (`:152-160`): Chrome reads `AdapterName`, a GUID, so this never
    // matches in practice; kept as Chrome has it.
    if adapter.name.contains("VMnet") {
        return Err(Why::VirtualHostInterface);
    }
    // W4 (`:180-184`).
    match address.dad_state {
        IP_DAD_STATE_PREFERRED => {}
        IP_DAD_STATE_TENTATIVE => return Err(Why::Tentative),
        IP_DAD_STATE_DUPLICATE => return Err(Why::Duplicate),
        IP_DAD_STATE_DEPRECATED => return Err(Why::Deprecated),
        _ => return Err(Why::Invalid),
    }
    // W8 (`:33-43`), then the renderer's R3 and R4.
    let os = match adapter.if_type {
        IF_TYPE_ETHERNET_CSMACD => AdapterType::Ethernet,
        IF_TYPE_IEEE80211 => AdapterType::Wifi,
        _ => AdapterType::Unknown,
    };
    Ok(Listed {
        // W7 (`:178`, `:203-207`).
        name: adapter.name.clone(),
        ip: address.ip,
        prefix_len: address.prefix_len,
        // W5 (`:189-198`).
        temporary: address.prefix_origin == IP_PREFIX_ORIGIN_ROUTER_ADVERTISEMENT
            && address.suffix_origin == IP_SUFFIX_ORIGIN_RANDOM,
        // W6 (`:199-201`).
        deprecated: address.preferred_lifetime == 0,
        kind: renderer_type(os, &adapter.name, adapter.mac),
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

/// L1-L8 (`network_interfaces_linux.cc:133-196`). `flags` are the link's
/// (getifaddrs' `ifa_flags`, the link's `ifi_flags`), `None` where the
/// address's interface has no link the reader saw. `probe` is L8's type of the
/// named interface (`SIOCGIWNAME`, then `SIOCETHTOOL`).
pub fn linux_rules(
    line: &IfInet6,
    flags: Option<u32>,
    probe: impl FnOnce(&str) -> AdapterType,
) -> Result<Listed, Why> {
    // L1 (`:142-144`; online: `address_tracker_linux.cc:585-586`).
    let Some(flags) = flags else {
        return Err(Why::Down);
    };
    if flags & LINUX_IFF_LOOPBACK != 0 {
        return Err(Why::LoopbackInterface);
    }
    let online = LINUX_IFF_UP | LINUX_IFF_LOWER_UP | LINUX_IFF_RUNNING;
    if flags & online != online {
        return Err(Why::Down);
    }
    // L2 (`:155-157`).
    if line.ip.is_loopback() || line.ip.is_unspecified() {
        return Err(Why::LoopbackOrUnspecified);
    }
    // L3 (`:62-68`). A failed DAD keeps the tentative flag, and an optimistic
    // address holds it too: the more telling word first.
    if line.flags & IFA_F_DADFAILED != 0 {
        return Err(Why::DadFailed);
    }
    if line.flags & IFA_F_OPTIMISTIC != 0 {
        return Err(Why::Optimistic);
    }
    if line.flags & IFA_F_TENTATIVE != 0 {
        return Err(Why::Tentative);
    }
    // L6 (`:174-177`) is moot: the file names the interface. L7 (`:183-186`).
    if is_vmware_host_name(&line.name) {
        return Err(Why::VirtualHostInterface);
    }
    // L4 (`:70-72`), L5 (`:74-76`).
    let temporary = line.flags & IFA_F_TEMPORARY != 0;
    let deprecated = line.flags & IFA_F_DEPRECATED != 0;
    Ok(Listed {
        name: line.name.clone(),
        ip: line.ip,
        prefix_len: line.prefix_len,
        temporary,
        deprecated,
        // L8 (`:87-114`), then R3.
        kind: renderer_type(
            probed_if_kept(line.ip, deprecated, &line.name, probe),
            &line.name,
            None,
        ),
    })
}

/// Review R6 — L8's and M7's probe, made only for an address the OS's rules
/// and R1 keep: a type matters only to a network (B2, B4, B5), and an address
/// R1 drops is in none. So a k8s node's veths, which hold link-local
/// addresses only, are never probed. Chrome probes each address its OS rules
/// keep (`network_interfaces_linux.cc:188-189`,
/// `network_interfaces_getifaddrs.cc:195-196`); the selection is the same.
fn probed_if_kept(
    ip: Ipv6Addr,
    deprecated: bool,
    name: &str,
    probe: impl FnOnce(&str) -> AdapterType,
) -> AdapterType {
    if super::renderer_drop(&ip, deprecated).is_some() {
        AdapterType::Unknown
    } else {
        probe(name)
    }
}

/// The whole of `/proc/net/if_inet6` through [`linux_rules`]: one entry per
/// address (L9: Chrome's map is keyed by address, `address_tracker_linux.cc:522`,
/// `:535-547`), in ascending address order (Chrome's list is a
/// `std::map<IPAddress, ifaddrmsg>`, `address_map_linux.h:35`, which B1 walks).
/// `flags` gives a link's flags by name, `probe` its type.
pub fn linux_list(
    text: &str,
    mut flags: impl FnMut(&str) -> Option<u32>,
    mut probe: impl FnMut(&str) -> AdapterType,
) -> OsRead {
    let mut by_address: BTreeMap<Ipv6Addr, IfInet6> = BTreeMap::new();
    for line in text.lines().filter_map(parse_if_inet6) {
        // L9, review R10: one address on two links is the higher ifindex's.
        // Chrome keeps the last netlink message for an address, and the dump
        // it reads walks the links by ascending ifindex (Linux v6.12,
        // `inet6_dump_addr`, `for_each_netdev_dump`). v5.15 walks the 256
        // buckets of `dev_index_head` (ifindex mod 256) and each bucket newest
        // link first, which is the same order for ifindexes below 256 only.
        // This file lists an address in the order of its hash bucket instead,
        // which says nothing of the link.
        if by_address
            .get(&line.ip)
            .is_none_or(|held| held.ifindex <= line.ifindex)
        {
            by_address.insert(line.ip, line);
        }
    }
    let mut read = OsRead::default();
    for line in by_address.values() {
        match linux_rules(line, flags(&line.name), &mut probe) {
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
}

/// M1-M3 (`network_interfaces_getifaddrs.cc:148-170`): the rules Chrome
/// applies to an entry before it asks `SIOCGIFAFLAG_IN6` about its address
/// (`:179-182`).
pub fn macos_link_rules(entry: &MacEntry) -> Result<(), Why> {
    // M1 (`:148-155`).
    if entry.ifa_flags & BSD_IFF_UP == 0 || entry.ifa_flags & BSD_IFF_RUNNING == 0 {
        return Err(Why::Down);
    }
    if entry.ifa_flags & BSD_IFF_LOOPBACK != 0 {
        return Err(Why::LoopbackInterface);
    }
    // M2 (`:156-164`).
    if entry.ip.is_loopback() || entry.ip.is_unspecified() {
        return Err(Why::LoopbackOrUnspecified);
    }
    // M3 (`:166-170`).
    if is_vmware_host_name(&entry.name) {
        return Err(Why::VirtualHostInterface);
    }
    Ok(())
}

/// M1-M7 (`network_interfaces_getifaddrs.cc:141-227`) over an entry whose
/// flags were asked. `probe` is M7's type of the named interface
/// (`SIOCGIFMEDIA`; unknown where it fails).
pub fn macos_rules(
    entry: &MacEntry,
    probe: impl FnOnce(&str) -> AdapterType,
) -> Result<Listed, Why> {
    macos_link_rules(entry)?;
    // M4 (`:179-193`).
    let flags = entry.in6_flags.unwrap_or(0);
    if flags & IN6_IFF_ANYCAST != 0 {
        return Err(Why::Anycast);
    }
    if flags & IN6_IFF_DUPLICATED != 0 {
        return Err(Why::Duplicate);
    }
    if flags & IN6_IFF_TENTATIVE != 0 {
        return Err(Why::Tentative);
    }
    if flags & IN6_IFF_DETACHED != 0 {
        return Err(Why::Detached);
    }
    // M5 (`:81-88`).
    let temporary = flags & IN6_IFF_TEMPORARY != 0;
    let deprecated = flags & IN6_IFF_DEPRECATED != 0;
    Ok(Listed {
        name: entry.name.clone(),
        ip: entry.ip,
        // M6 (`:209-219`): the netmask's leading ones; 0 without one.
        prefix_len: entry
            .netmask
            .map_or(0, |mask| u128::from(mask).leading_ones() as u8),
        temporary,
        deprecated,
        // M7 (`:118-137`), then R3.
        kind: renderer_type(
            probed_if_kept(entry.ip, deprecated, &entry.name, probe),
            &entry.name,
            None,
        ),
    })
}

/// Review F1's N4 — one IPv6 entry of `getifaddrs` in Chrome's order: M1-M3
/// first, then `flags` (`SIOCGIFAFLAG_IN6`, `None` where the ioctl fails or no
/// socket opened), asked only for an entry M1-M3 keep, as Chrome asks only
/// then (`:179-182`), then M4-M7 ([`macos_rules`]).
pub fn macos_entry(
    mut entry: MacEntry,
    flags: impl FnOnce() -> Option<u32>,
    probe: impl FnOnce(&str) -> AdapterType,
) -> Result<Listed, Why> {
    macos_link_rules(&entry)?;
    entry.in6_flags = flags();
    macos_rules(&entry, probe)
}

/// BSD's `_IOWR(group, num, len)` (`sys/ioccom.h`): in and out, the length in
/// bits 16-28.
pub const fn iowr(group: u8, num: u8, len: usize) -> u32 {
    0xc000_0000 | (((len as u32) & 0x1fff) << 16) | ((group as u32) << 8) | num as u32
}
