// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — the Windows reader: `GetAdaptersAddresses`, as Chrome calls it
//! (`network_interfaces_win.cc:227-278`), through [`rules::windows_rules`].

use std::ffi::CStr;
use std::net::Ipv6Addr;

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_INFO, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
    IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET6, IpDadStateDeprecated, IpDadStateDuplicate, IpDadStateInvalid, IpDadStatePreferred,
    IpDadStateTentative, IpPrefixOriginRouterAdvertisement, IpSuffixOriginRandom, SOCKADDR_IN6,
};

use super::OsRead;
use super::rules::{self, WinAdapter, WinUnicast};

// The rules' plain constants are the SDK's.
const _: () = {
    assert!(rules::IF_TYPE_ETHERNET_CSMACD == IF_TYPE_ETHERNET_CSMACD);
    assert!(rules::IF_TYPE_SOFTWARE_LOOPBACK == IF_TYPE_SOFTWARE_LOOPBACK);
    assert!(rules::IF_TYPE_IEEE80211 == IF_TYPE_IEEE80211);
    assert!(rules::IP_DAD_STATE_INVALID == IpDadStateInvalid);
    assert!(rules::IP_DAD_STATE_TENTATIVE == IpDadStateTentative);
    assert!(rules::IP_DAD_STATE_DUPLICATE == IpDadStateDuplicate);
    assert!(rules::IP_DAD_STATE_DEPRECATED == IpDadStateDeprecated);
    assert!(rules::IP_DAD_STATE_PREFERRED == IpDadStatePreferred);
    assert!(rules::IP_PREFIX_ORIGIN_ROUTER_ADVERTISEMENT == IpPrefixOriginRouterAdvertisement);
    assert!(rules::IP_SUFFIX_ORIGIN_RANDOM == IpSuffixOriginRandom);
};

/// W9: Chrome's flags (`:240-241`). Anycast addresses are not in the unicast
/// list with them.
pub(super) const GAA_FLAGS: u32 = GAA_FLAG_SKIP_ANYCAST
    | GAA_FLAG_SKIP_MULTICAST
    | GAA_FLAG_SKIP_DNS_SERVER
    | GAA_FLAG_SKIP_DNS_INFO;

/// Chrome's first buffer, 15 KB as MSDN recommends, and its bound on the
/// retries `ERROR_BUFFER_OVERFLOW` asks for (`:231-234`).
const INITIAL_BUFFER: usize = 15_000;
const MAX_TRIES: u32 = 10;

/// The host's IPv6 addresses through the W rules, or `None` where
/// `GetAdaptersAddresses` fails.
pub(super) fn read() -> Option<OsRead> {
    // u64 words: the records need 8-byte alignment.
    let mut buffer: Vec<u64> = vec![0; INITIAL_BUFFER.div_ceil(8)];
    let mut len = (buffer.len() * 8) as u32;
    let mut tries = 0;
    let result = loop {
        tries += 1;
        // Review R10: Chrome asks for `AF_UNSPEC` (`network_interfaces_win.cc:255`,
        // `:265`), this reader for `AF_INET6`. The family only says which
        // addresses come back: `AF_INET6` leaves out an adapter with IPv6 off,
        // which holds no IPv6 address, and each adapter's IPv4 addresses, which
        // no W rule reads; every IPv6 entry and the adapter fields W1-W8 read
        // are the same. The reader cell checks the entries against if-addrs,
        // which asks for `AF_UNSPEC`: the same addresses and prefixes.
        // SAFETY: `buffer` holds `len` writable bytes, 8-byte aligned.
        let result = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET6),
                GAA_FLAGS,
                std::ptr::null(),
                buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut len,
            )
        };
        if result != ERROR_BUFFER_OVERFLOW || tries >= MAX_TRIES {
            break result;
        }
        buffer = vec![0; (len as usize).div_ceil(8)];
    };
    if result == ERROR_NO_DATA {
        return Some(OsRead::default());
    }
    if result != NO_ERROR {
        tracing::debug!(
            result,
            "GetAdaptersAddresses failed: IPv6 host flags unread, so no IPv6 host candidate"
        );
        return None;
    }
    let mut read = OsRead::default();
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: on NO_ERROR the buffer holds a linked list of adapter records,
    // each `Next` null or another record in the same buffer, which outlives
    // the walk; every string and address it points at lives there too.
    while let Some(record) = unsafe { adapter.as_ref() } {
        let name = if record.AdapterName.is_null() {
            String::new()
        } else {
            // SAFETY: `AdapterName` is a NUL-terminated string in the buffer.
            unsafe { CStr::from_ptr(record.AdapterName.cast()) }
                .to_string_lossy()
                .into_owned()
        };
        let mac = (record.PhysicalAddressLength == 6).then(|| {
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&record.PhysicalAddress[..6]);
            mac
        });
        let win = WinAdapter {
            name,
            if_type: record.IfType,
            oper_up: record.OperStatus == IfOperStatusUp,
            mac,
        };
        let mut unicast = record.FirstUnicastAddress;
        // SAFETY: as above, a list inside the same buffer.
        while let Some(address) = unsafe { unicast.as_ref() } {
            unicast = address.Next;
            let sockaddr = address.Address.lpSockaddr;
            if sockaddr.is_null() || !holds_sockaddr_in6(address.Address.iSockaddrLength) {
                continue;
            }
            // SAFETY: non-null, and long enough for a `SOCKADDR_IN6`.
            let sin6 = unsafe { &*sockaddr.cast::<SOCKADDR_IN6>() };
            if sin6.sin6_family != AF_INET6 {
                continue;
            }
            // The bytes as the host holds them: never `u.Word`, which read
            // each group in the host's byte order (#4947).
            // SAFETY: both union members cover the same 16 bytes.
            let ip = Ipv6Addr::from(unsafe { sin6.sin6_addr.u.Byte });
            let unicast_fields = WinUnicast {
                ip,
                prefix_len: address.OnLinkPrefixLength,
                dad_state: address.DadState,
                prefix_origin: address.PrefixOrigin,
                suffix_origin: address.SuffixOrigin,
                preferred_lifetime: address.PreferredLifetime,
            };
            match rules::windows_rules(&win, &unicast_fields) {
                Ok(listed) => read.listed.push(listed),
                Err(why) => read.dropped.push((ip, why)),
            }
        }
        adapter = record.Next;
    }
    Some(read)
}

/// Is a `SOCKET_ADDRESS` of `len` bytes (`iSockaddrLength`, an `INT`) long
/// enough for a `SOCKADDR_IN6`?
pub(super) fn holds_sockaddr_in6(len: i32) -> bool {
    usize::try_from(len).is_ok_and(|len| len >= size_of::<SOCKADDR_IN6>())
}
