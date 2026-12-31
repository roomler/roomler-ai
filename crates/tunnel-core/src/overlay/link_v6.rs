// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5363 — Linux: whether the overlay's interface holds the device's IPv6 address.
//!
//! The status names an address that is worked out from the IPv4 one, so it named one
//! also where the interface had none: IPv6 switched off on the host, the address taken
//! away, or never written. This reads what is there, when somebody asks for the status.

use std::net::Ipv6Addr;

/// Whether [`super::tun::IF_NAME`] holds `address`. `None`: there is no such interface
/// (a netstack node), or it cannot be read.
pub fn holds(address: Ipv6Addr) -> Option<bool> {
    let link = std::ffi::CString::new(super::tun::IF_NAME).ok()?;
    // SAFETY: a NUL-terminated name that outlives the call.
    if unsafe { libc::if_nametoindex(link.as_ptr()) } == 0 {
        return None;
    }
    match std::fs::read_to_string("/proc/net/if_inet6") {
        Ok(all) => Some(is_in(&all, super::tun::IF_NAME, address)),
        // A kernel started without IPv6 has no such file, and no address.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// A line is `fd726f6f6d6c00000000000064400002 05 40 00 80 roomler0`: the address in 32
/// digits, then the index, the prefix length, the scope and the flags, then the name.
fn is_in(all: &str, link: &str, address: Ipv6Addr) -> bool {
    let address = format!("{:032x}", u128::from(address));
    all.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next() == Some(address.as_str()) && words.last() == Some(link)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_counts_on_its_own_interface_alone() {
        let all = "00000000000000000000000000000001 01 80 10 80       lo\n\
                   fd726f6f6d6c00000000000064400002 05 60 00 80 roomler0\n\
                   fe80000000000000d6be7ffa9bd14b45 05 40 20 80 roomler0\n\
                   fd726f6f6d6c00000000000064400003 06 60 00 80 roomler0-0a1b\n";
        let ours: Ipv6Addr = "fd72:6f6f:6d6c::6440:2".parse().unwrap();
        let theirs: Ipv6Addr = "fd72:6f6f:6d6c::6440:3".parse().unwrap();
        assert!(is_in(all, "roomler0", ours));
        assert!(!is_in(all, "roomler0", theirs), "another interface's");
        assert!(is_in(all, "roomler0-0a1b", theirs));
        assert!(!is_in("", "roomler0", ours), "IPv6 is off");
    }
}
