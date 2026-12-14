// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — the Linux reader: `/proc/net/if_inet6` for the addresses and their
//! flags (the same low 8 bits Chrome reads from netlink's `ifaddrmsg`), and
//! `getifaddrs` for each link's flags, through [`rules::linux_list`]. No
//! netlink socket: the file is readable by every user in every container that
//! mounts `/proc`.

use std::collections::HashMap;
use std::ffi::CStr;

use super::rules;
use super::{AdapterType, OsRead};

/// The host's IPv6 addresses through the L rules, or `None` where the file
/// cannot be read or `getifaddrs` fails.
pub(super) fn read() -> Option<OsRead> {
    let text = match std::fs::read_to_string("/proc/net/if_inet6") {
        Ok(text) => text,
        Err(e) => {
            tracing::debug!(%e, "/proc/net/if_inet6 unreadable: IPv6 host flags unread");
            return None;
        }
    };
    let flags = link_flags()?;
    let socket = IoctlSocket::open();
    let mut kinds: HashMap<String, AdapterType> = HashMap::new();
    Some(rules::linux_list(
        &text,
        |name| flags.get(name).copied(),
        |name| {
            *kinds.entry(name.to_string()).or_insert_with(|| {
                socket
                    .as_ref()
                    .map_or(AdapterType::Unknown, |s| s.kind(name))
            })
        },
    ))
}

/// Each link's flags by name. glibc and musl copy the link's `ifi_flags` into
/// every entry's `ifa_flags`, and every link has an `AF_PACKET` entry.
fn link_flags() -> Option<HashMap<String, u32>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `head` on success; freed below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        tracing::debug!("getifaddrs failed: IPv6 host flags unread");
        return None;
    }
    let mut flags = HashMap::new();
    let mut entry = head;
    // SAFETY: a list `getifaddrs` made, walked before it is freed.
    while let Some(e) = unsafe { entry.as_ref() } {
        if !e.ifa_name.is_null() {
            // SAFETY: a NUL-terminated name in the list.
            let name = unsafe { CStr::from_ptr(e.ifa_name) }
                .to_string_lossy()
                .into_owned();
            flags.insert(name, e.ifa_flags);
        }
        entry = e.ifa_next;
    }
    // SAFETY: the list `getifaddrs` returned, freed once.
    unsafe { libc::freeifaddrs(head) };
    Some(flags)
}

/// L8's socket (`network_interfaces_linux.cc:215-220`): `AF_INET6`, else
/// `AF_INET`; closed on exec (review R6), since the daemon starts children.
pub(super) struct IoctlSocket(pub(super) libc::c_int);

impl IoctlSocket {
    pub(super) fn open() -> Option<Self> {
        // SAFETY: plain socket calls; the fd is owned by the value.
        let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
        let fd = unsafe { libc::socket(libc::AF_INET6, kind, 0) };
        let fd = if fd >= 0 {
            fd
        } else {
            unsafe { libc::socket(libc::AF_INET, kind, 0) }
        };
        (fd >= 0).then_some(Self(fd))
    }

    /// L8 (`:87-114`): wireless extensions answer for Wi-Fi, ethtool for
    /// Ethernet; a failed ioctl is unknown.
    fn kind(&self, name: &str) -> AdapterType {
        let Some(ifr_name) = ifr_name(name) else {
            return AdapterType::Unknown;
        };
        // SAFETY: zeroed C structs; the kernel reads the name and writes
        // within the struct passed.
        let mut iwreq: libc::iwreq = unsafe { std::mem::zeroed() };
        iwreq.ifr_ifrn.ifrn_name = ifr_name;
        if unsafe { libc::ioctl(self.0, libc::SIOCGIWNAME as _, &mut iwreq) } != -1 {
            return AdapterType::Wifi;
        }
        let mut cmd = EthtoolCmd {
            cmd: ETHTOOL_GSET,
            ..Default::default()
        };
        let mut ifreq: libc::ifreq = unsafe { std::mem::zeroed() };
        ifreq.ifr_name = ifr_name;
        ifreq.ifr_ifru.ifru_data = (&mut cmd as *mut EthtoolCmd).cast();
        if unsafe { libc::ioctl(self.0, libc::SIOCETHTOOL as _, &mut ifreq) } != -1 {
            return AdapterType::Ethernet;
        }
        AdapterType::Unknown
    }
}

impl Drop for IoctlSocket {
    fn drop(&mut self) {
        // SAFETY: the fd this value owns, closed once.
        unsafe { libc::close(self.0) };
    }
}

/// A name as `ifr_name` holds it, NUL-terminated; `None` if it does not fit.
fn ifr_name(name: &str) -> Option<[libc::c_char; libc::IFNAMSIZ]> {
    let bytes = name.as_bytes();
    if bytes.len() >= libc::IFNAMSIZ || bytes.contains(&0) {
        return None;
    }
    let mut out = [0 as libc::c_char; libc::IFNAMSIZ];
    for (o, b) in out.iter_mut().zip(bytes) {
        *o = *b as libc::c_char;
    }
    Some(out)
}

/// `ETHTOOL_GSET` (linux/ethtool.h).
const ETHTOOL_GSET: u32 = 0x0000_0001;

/// `struct ethtool_cmd` (linux/ethtool.h): 44 bytes, which `ETHTOOL_GSET`
/// fills. Only whether the ioctl succeeds is read.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)]
struct EthtoolCmd {
    cmd: u32,
    supported: u32,
    advertising: u32,
    speed: u16,
    duplex: u8,
    port: u8,
    phy_address: u8,
    transceiver: u8,
    autoneg: u8,
    mdio_support: u8,
    maxtxpkt: u32,
    maxrxpkt: u32,
    speed_hi: u16,
    eth_tp_mdix: u8,
    eth_tp_mdix_ctrl: u8,
    lp_advertising: u32,
    reserved: [u32; 2],
}

const _: () = assert!(size_of::<EthtoolCmd>() == 44);
