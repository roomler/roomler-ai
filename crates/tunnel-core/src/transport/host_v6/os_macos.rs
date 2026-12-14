// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — the macOS reader: `getifaddrs`, and per IPv6 address
//! `SIOCGIFAFLAG_IN6` on one `AF_INET6` datagram socket, as Chrome's
//! `IPAttributesGetterMac` does (`network_interfaces_getifaddrs.cc:53-137`),
//! through [`rules::macos_rules`].

use std::collections::HashMap;
use std::ffi::CStr;
use std::net::Ipv6Addr;

use super::rules::{self, MacEntry, iowr};
use super::{AdapterType, OsRead};

/// `SIOCGIFAFLAG_IN6`: `_IOWR('i', 73, struct in6_ifreq)`, XNU
/// `bsd/netinet6/in6_var.h`. libc has the struct, not the number.
pub(super) const SIOCGIFAFLAG_IN6: u32 = iowr(b'i', 73, size_of::<libc::in6_ifreq>());

/// `SIOCGIFMEDIA`: `_IOWR('i', 56, struct ifmediareq)`, XNU `bsd/sys/sockio.h`.
const SIOCGIFMEDIA: u32 = iowr(b'i', 56, size_of::<IfMediaReq>());

/// `IFM_ETHER`, `IFM_IEEE80211` (XNU `bsd/net/if_media.h`).
const IFM_ETHER: i32 = 0x20;
const IFM_IEEE80211: i32 = 0x80;

/// `struct ifmediareq` (XNU `bsd/net/if.h`). Only `ifm_current` is read.
#[repr(C)]
#[allow(dead_code)]
struct IfMediaReq {
    ifm_name: [libc::c_char; libc::IFNAMSIZ],
    ifm_current: libc::c_int,
    ifm_mask: libc::c_int,
    ifm_status: libc::c_int,
    ifm_active: libc::c_int,
    ifm_count: libc::c_int,
    ifm_ulist: *mut libc::c_int,
}

/// The host's IPv6 addresses through the M rules, in `getifaddrs` order, or
/// `None` where `getifaddrs` fails. With no socket every address is kept with
/// no flags and an unknown type, as Chrome does (M4).
pub(super) fn read() -> Option<OsRead> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `head` on success; freed below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        tracing::debug!("getifaddrs failed: IPv6 host flags unread");
        return None;
    }
    let socket = ioctl_socket();
    let mut kinds: HashMap<String, AdapterType> = HashMap::new();
    let mut read = OsRead::default();
    let mut entry = head;
    // SAFETY: a list `getifaddrs` made, walked before it is freed; each
    // non-null address is a `sockaddr` of its `sa_len`.
    while let Some(e) = unsafe { entry.as_ref() } {
        entry = e.ifa_next;
        let Some(sin6) = (unsafe { sockaddr_in6(e.ifa_addr) }) else {
            continue;
        };
        if e.ifa_name.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(e.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
        let mac_entry = MacEntry {
            name,
            ifa_flags: e.ifa_flags,
            ip,
            netmask: unsafe { netmask(e.ifa_netmask) },
            in6_flags: None,
        };
        // Review F1's N4: asked only for an entry M1-M3 keep
        // (`rules::macos_entry`), as Chrome asks.
        let flags = || {
            (socket >= 0)
                .then(|| address_flags(socket, e.ifa_name, &sin6))
                .flatten()
        };
        let probe = |name: &str| {
            if socket < 0 {
                return AdapterType::Unknown;
            }
            *kinds
                .entry(name.to_string())
                .or_insert_with(|| media_type(socket, e.ifa_name))
        };
        match rules::macos_entry(mac_entry, flags, probe) {
            Ok(listed) => read.listed.push(listed),
            Err(why) => read.dropped.push((ip, why)),
        }
    }
    if socket >= 0 {
        // SAFETY: the socket opened above, closed once.
        unsafe { libc::close(socket) };
    }
    // SAFETY: the list `getifaddrs` returned, freed once.
    unsafe { libc::freeifaddrs(head) };
    Some(read)
}

/// M4's and M7's socket: `AF_INET6`, datagram, as Chrome opens it
/// (`network_interfaces_getifaddrs.cc:67`), and closed on exec (review R6:
/// the daemon starts children); -1 where none opens, or where it cannot be
/// marked closed on exec (review F1's N2: it is closed then, and the reader
/// goes on with no socket, M4's fallback).
///
/// macOS' `socket` takes no `SOCK_CLOEXEC`, so the mark comes from `fcntl`
/// after `socket` returns. A child that another thread forks and execs in
/// that window (a run, an SSH session, the capability probe) inherits the
/// descriptor: an unbound datagram socket, which grants it nothing.
pub(super) fn ioctl_socket() -> libc::c_int {
    // SAFETY: a plain socket; `fcntl` on, and `close` of, the descriptor it
    // returned, closed once; the caller closes a socket returned.
    let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) };
    super::closed_on_exec(
        fd,
        |fd| unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
        |fd| {
            unsafe { libc::close(fd) };
        },
    )
}

/// `sa` as a `sockaddr_in6`, when it is one.
///
/// # Safety
/// `sa` is null or a `sockaddr` of at least its `sa_len` bytes.
unsafe fn sockaddr_in6(sa: *const libc::sockaddr) -> Option<libc::sockaddr_in6> {
    let (len, family) = unsafe { header(sa) }?;
    if i32::from(family) != libc::AF_INET6 || usize::from(len) < size_of::<libc::sockaddr_in6>() {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(sa.cast::<libc::sockaddr_in6>()) })
}

/// `sa`'s `sa_len` and `sa_family`, read through the raw pointer (review F1's
/// N3): a `&sockaddr` would claim 16 bytes, and a routing-socket mask can be
/// shorter. `None` where `sa` is null.
///
/// # Safety
/// `sa` is null or points at a `sockaddr`'s first two bytes.
unsafe fn header(sa: *const libc::sockaddr) -> Option<(u8, libc::sa_family_t)> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: two one-byte fields at the start of the `sockaddr`, read by
    // place, with no reference made to the whole struct.
    Some(unsafe { ((*sa).sa_len, (*sa).sa_family) })
}

/// M6: the netmask's address, its family taken as the address's where it is
/// unset (`:209-219`). The bytes past a short `sa_len` (a routing-socket mask
/// ends at its last non-zero byte) read as zero.
///
/// # Safety
/// `sa` is null or a `sockaddr` of at least its `sa_len` bytes.
unsafe fn netmask(sa: *const libc::sockaddr) -> Option<Ipv6Addr> {
    let (len, family) = unsafe { header(sa) }?;
    let family = i32::from(family);
    if family != 0 && family != libc::AF_INET6 {
        return None;
    }
    let mut bytes = [0u8; size_of::<libc::sockaddr_in6>()];
    let len = usize::from(len).min(bytes.len());
    // SAFETY: `len` bytes of `sa` are readable.
    unsafe { std::ptr::copy_nonoverlapping(sa.cast::<u8>(), bytes.as_mut_ptr(), len) };
    let at = std::mem::offset_of!(libc::sockaddr_in6, sin6_addr);
    let mut addr = [0u8; 16];
    addr.copy_from_slice(&bytes[at..at + 16]);
    Some(Ipv6Addr::from(addr))
}

/// M4: `SIOCGIFAFLAG_IN6`'s flags for one address; `None` where the ioctl
/// fails (Chrome keeps the address with no flags).
fn address_flags(
    socket: libc::c_int,
    name: *const libc::c_char,
    sin6: &libc::sockaddr_in6,
) -> Option<u32> {
    // SAFETY: a zeroed C struct; the name is copied bounded and stays
    // NUL-terminated, and the kernel writes within the struct.
    let mut ifr: libc::in6_ifreq = unsafe { std::mem::zeroed() };
    unsafe { libc::strncpy(ifr.ifr_name.as_mut_ptr(), name, libc::IFNAMSIZ - 1) };
    ifr.ifr_ifru.ifru_addr = *sin6;
    let rv = unsafe { libc::ioctl(socket, libc::c_ulong::from(SIOCGIFAFLAG_IN6), &mut ifr) };
    // SAFETY: the union's flags word: zeroed above, or written by the kernel.
    let flags = unsafe { ifr.ifr_ifru.ifru_flags6 } as u32;
    (rv >= 0).then_some(flags)
}

/// M7: `SIOCGIFMEDIA`'s current media: Wi-Fi, then Ethernet; a failed ioctl
/// is unknown.
fn media_type(socket: libc::c_int, name: *const libc::c_char) -> AdapterType {
    // SAFETY: as in `address_flags`.
    let mut ifmr: IfMediaReq = unsafe { std::mem::zeroed() };
    unsafe { libc::strncpy(ifmr.ifm_name.as_mut_ptr(), name, libc::IFNAMSIZ - 1) };
    if unsafe { libc::ioctl(socket, libc::c_ulong::from(SIOCGIFMEDIA), &mut ifmr) } == -1 {
        return AdapterType::Unknown;
    }
    if ifmr.ifm_current & IFM_IEEE80211 != 0 {
        AdapterType::Wifi
    } else if ifmr.ifm_current & IFM_ETHER != 0 {
        AdapterType::Ethernet
    } else {
        AdapterType::Unknown
    }
}

/// For a cell: of the IPv6 addresses `getifaddrs` gives, how many
/// `SIOCGIFAFLAG_IN6` was asked about and how many it failed; `None` without
/// `getifaddrs` or a socket.
#[cfg(test)]
pub(super) fn flags_asked() -> Option<(usize, usize)> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: as in `read`.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let socket = ioctl_socket();
    let (mut asked, mut failed) = (0, 0);
    let mut entry = head;
    while let Some(e) = unsafe { entry.as_ref() } {
        entry = e.ifa_next;
        if socket < 0 || e.ifa_name.is_null() {
            continue;
        }
        if let Some(sin6) = unsafe { sockaddr_in6(e.ifa_addr) } {
            asked += 1;
            if address_flags(socket, e.ifa_name, &sin6).is_none() {
                failed += 1;
            }
        }
    }
    if socket >= 0 {
        unsafe { libc::close(socket) };
    }
    unsafe { libc::freeifaddrs(head) };
    (socket >= 0).then_some((asked, failed))
}
