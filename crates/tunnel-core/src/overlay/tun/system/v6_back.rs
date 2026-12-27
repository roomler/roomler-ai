// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5371 — Linux: the overlay's IPv6 address goes with the interface's IPv6, and is
//! put back when that is on again.
//!
//! `disable_ipv6` set to 1 takes every IPv6 address of an interface, and so does an
//! MTU below 1280. The kernel puts none back, also with `keep_addr_on_down`. The
//! daemon wrote the address once, at the bring-up, so it was gone until the next
//! start.
//!
//! The kernel stamps an interface's IPv6 each time it goes or comes
//! ([`Ipv6::stamp`]), and a removal by hand leaves the stamp as it is. So a look
//! that no longer finds the address reads why: under another stamp it went with
//! IPv6 and is written again, once a stamp; under the same one somebody took it
//! away, and it stays away. The looks come with the route guard's waves. None has to
//! fall into the time while IPv6 is off.
//!
//! While IPv6 is off nothing is written, and one line says so.

use std::io::{Error, ErrorKind, Read as _, Result, Write as _};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::SystemTun;
use crate::overlay::ROUTE_GUARD_LOG;

/// What the looks at one device's address know.
pub(super) struct Seen {
    /// The interface of the bring-up. Another one that took its name is not ours.
    index: u32,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    /// The first reading only tells how it stands: the bring-up's own lines say what
    /// became of its write.
    begun: bool,
    /// The stamp under which the address last stood, and the one it was last
    /// written under.
    stood: Option<u32>,
    written: Option<u32>,
    /// Somebody took the address away while IPv6 was on.
    taken: bool,
    /// The line about IPv6 being off is said.
    said: bool,
    /// The line about a kernel that does not tell is said.
    blind: bool,
}

/// What a look asks for.
#[derive(Debug, PartialEq, Eq)]
enum Due {
    Nothing,
    Say,
    Write,
}

impl Known {
    /// `stamp` is `None` while the interface has no IPv6.
    fn next(&mut self, stamp: Option<u32>, there: bool) -> Due {
        if !std::mem::replace(&mut self.begun, true) {
            self.next(stamp, there);
            return Due::Nothing;
        }
        if there {
            (self.taken, self.said) = (false, false);
            self.stood = stamp;
            return Due::Nothing;
        }
        self.taken |= stamp.is_some() && stamp == self.stood;
        if self.taken {
            return Due::Nothing;
        }
        if stamp.is_none() {
            let said = std::mem::replace(&mut self.said, true);
            return if said { Due::Nothing } else { Due::Say };
        }
        self.said = false;
        if self.written == stamp {
            return Due::Nothing;
        }
        self.written = stamp;
        Due::Write
    }
}

impl Seen {
    /// Behind the bring-up's own write.
    pub(super) fn at_bring_up(name: &str, ip: Ipv4Addr) -> Self {
        let index = index_of(name);
        let mut known = Known::default();
        if let Ok(now) = Ipv6::read(index, ip) {
            known.next(now.stamp, now.there);
        }
        let known = Mutex::new(known);
        Self { index, known }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Off the reactor: the kernel answers behind whoever changes a link just now.
    async fn read(&self, ip: Ipv4Addr) -> Result<Ipv6> {
        let index = self.index;
        let read = tokio::task::spawn_blocking(move || Ipv6::read(index, ip));
        read.await.map_err(Error::other)?
    }
}

impl SystemTun {
    /// One look at the IPv6 address that goes with `ip`, and what is due.
    pub(super) async fn look_at_v6(&self, ip: Ipv4Addr) {
        let (seen, dev) = (&self.v6_seen, &self.if_name);
        if index_of(dev) != seen.index {
            return;
        }
        let due = match seen.read(ip).await {
            Ok(now) => seen.known().next(now.stamp, now.there),
            Err(why) => {
                if !std::mem::replace(&mut seen.known().blind, true) {
                    tracing::info!(
                        target: ROUTE_GUARD_LOG,
                        %dev, %why,
                        "overlay: the kernel does not tell what became of this interface's IPv6 \
                         address, so it is left as it is"
                    );
                }
                return;
            }
        };
        match due {
            Due::Nothing => return,
            Due::Say => {
                tracing::info!(
                    target: ROUTE_GUARD_LOG,
                    %dev,
                    "overlay: IPv6 is off on this interface (switched off, or its MTU is below \
                     1280), and the IPv6 address went with it: IPv4 goes on, and the address \
                     comes back with IPv6"
                );
                return;
            }
            Due::Write => {}
        }
        // An MTU below 1280 took this with it. The bring-up said it where the kernel
        // cannot be told.
        super::super::ask_to_keep_v6((**self.dev).as_raw_fd()).ok();
        let own = crate::overlay::router::derive_overlay_v6(ip);
        let addr = format!("{own}/{}", self.v6_onlink_plen);
        let args = ["-6", "addr", "replace", &addr, "dev", dev].map(str::to_string);
        if let Err(error) = super::run_cmd("ip", args.to_vec()).await {
            tracing::warn!(
                %addr, %error,
                "overlay: derived-IPv6 assign failed; IPv4 goes on, and this is tried again when \
                 IPv6 was off once more"
            );
            return;
        }
        if let Ok(now) = seen.read(ip).await
            && now.there
        {
            seen.known().next(now.stamp, true);
            tracing::info!(
                target: ROUTE_GUARD_LOG,
                %dev,
                "overlay: the IPv6 address is back: it had gone with this interface's IPv6, which \
                 was off or down"
            );
        }
    }
}

/// The index of the interface with this name, 0 for none.
fn index_of(name: &str) -> u32 {
    let name = std::ffi::CString::new(name).unwrap_or_default();
    // SAFETY: a NUL-terminated name that outlives the call.
    unsafe { libc::if_nametoindex(name.as_ptr()) }
}

/// What the kernel holds of an interface's IPv6.
struct Ipv6 {
    /// When IPv6 last went from the interface or came to it, in hundredths of a
    /// second since the boot: what goes and comes inside the hundredth it came in is
    /// not seen. `None`: it has none, or it is switched off.
    stamp: Option<u32>,
    /// Whether the address is on the interface.
    there: bool,
}

impl Ipv6 {
    fn read(index: u32, ip: Ipv4Addr) -> Result<Self> {
        let own = crate::overlay::router::derive_overlay_v6(ip);
        let listed = || Ok(listed(&addresses()?, index, own));
        Self::steady(|| stamp_of(&link(index)?), listed)
    }

    /// One stamp on both sides of the address, or IPv6 went or came between the
    /// two: an address that went with it would read as one somebody took away.
    fn steady(
        mut stamp: impl FnMut() -> Result<Option<u32>>,
        mut listed: impl FnMut() -> Result<bool>,
    ) -> Result<Self> {
        let mut before = stamp()?;
        loop {
            let there = before.is_some() && listed()?;
            let after = stamp()?;
            if after == before {
                return Ok(Self {
                    stamp: before,
                    there,
                });
            }
            before = after;
        }
    }
}

/// The addresses of every interface. By the thread, as a cell has a network
/// namespace on one thread alone.
fn addresses() -> Result<String> {
    std::fs::read_to_string("/proc/thread-self/net/if_inet6")
}

/// `fd726f6f6d6c00000000000064400009 05 76 00 80 roomler0`: the address, then the
/// interface's index, both in hex.
fn listed(addresses: &str, index: u32, own: Ipv6Addr) -> bool {
    let own = format!("{:032x}", u128::from(own));
    addresses.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next() == Some(&own)
            && words.next().and_then(|i| u32::from_str_radix(i, 16).ok()) == Some(index)
    })
}

/// `RTM_GETLINK` for one interface: the attributes of the kernel's answer. Anybody
/// may ask.
fn link(index: u32) -> Result<Vec<u8>> {
    // SAFETY: three integers in, a new descriptor or -1 out.
    let socket = unsafe {
        let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC;
        match libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE) {
            -1 => return Err(Error::last_os_error()),
            fd => OwnedFd::from_raw_fd(fd),
        }
    };
    let mut socket = std::fs::File::from(socket);
    // A `nlmsghdr` (length, type, flags, sequence, port) and an `ifinfomsg`
    // (family, type, index, flags, change).
    let mut ask = Vec::with_capacity(32);
    ask.extend(32u32.to_ne_bytes());
    ask.extend(libc::RTM_GETLINK.to_ne_bytes());
    ask.extend((libc::NLM_F_REQUEST as u16).to_ne_bytes());
    ask.extend([0; 12]);
    ask.extend(index.to_ne_bytes());
    ask.extend([0; 8]);
    socket.write_all(&ask)?;
    // The kernel has answered when the write is back, in one message.
    let mut said = vec![0; 64 * 1024];
    let got = socket.read(&mut said)?;
    let long = u32::from_ne_bytes(*said.first_chunk().unwrap_or(&[0; 4])) as usize;
    let link = said[4..6] == libc::RTM_NEWLINK.to_ne_bytes();
    if !link || long < 32 || long > got {
        return Err(ErrorKind::InvalidData.into());
    }
    said.truncate(long);
    Ok(said.split_off(32))
}

/// The attribute `kind` among these: a length and a type of two bytes each, the
/// body, and up to the next multiple of four.
fn attribute(mut among: &[u8], kind: i32) -> Option<&[u8]> {
    const TYPE: u16 = 0x3fff;
    loop {
        let [a, b, c, d] = *among.first_chunk()?;
        let long = usize::from(u16::from_ne_bytes([a, b]));
        let body = among.get(4..long)?;
        if i32::from(u16::from_ne_bytes([c, d]) & TYPE) == kind {
            return Some(body);
        }
        among = among.get(long.next_multiple_of(4)..)?;
    }
}

/// [`Ipv6::stamp`] out of a link's attributes. An error: they do not say.
fn stamp_of(link: &[u8]) -> Result<Option<u32>> {
    // <linux/if_link.h> and <linux/ipv6.h>.
    const IFLA_AF_SPEC: i32 = 26;
    const IFLA_INET6_CONF: i32 = 2;
    const IFLA_INET6_CACHEINFO: i32 = 5;
    const DEVCONF_DISABLE_IPV6: usize = 26;
    let unsaid = || Error::from(ErrorKind::InvalidData);
    let families = attribute(link, IFLA_AF_SPEC).ok_or_else(unsaid)?;
    // An interface without IPv6 has no part for it.
    let Some(ipv6) = attribute(families, libc::AF_INET6) else {
        return Ok(None);
    };
    let number = |kind, at: usize| {
        let four = attribute(ipv6, kind)?.get(at * 4..)?.first_chunk()?;
        Some(u32::from_ne_bytes(*four))
    };
    let off = number(IFLA_INET6_CONF, DEVCONF_DISABLE_IPV6).ok_or_else(unsaid)?;
    let stamp = number(IFLA_INET6_CACHEINFO, 1).ok_or_else(unsaid)?;
    Ok((off == 0).then_some(stamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the looks ask for, one after the other.
    fn dues(known: &mut Known, looks: &[(Option<u32>, bool)]) -> Vec<Due> {
        let next = |(stamp, there): &(Option<u32>, bool)| known.next(*stamp, *there);
        looks.iter().map(next).collect()
    }

    fn begun(stamp: Option<u32>, there: bool) -> Known {
        let mut known = Known::default();
        assert_eq!(known.next(stamp, there), Due::Nothing);
        known
    }

    #[test]
    fn an_address_that_went_with_ipv6_is_written_once() {
        let (on, off, again) = (Some(7), None, Some(9));
        let mut known = begun(on, true);
        // Seen while it was off: one line, then one write, whatever comes of it.
        let looks = [
            (on, true),
            (off, false),
            (off, false),
            (again, false),
            (again, false),
        ];
        let due = [
            Due::Nothing,
            Due::Say,
            Due::Nothing,
            Due::Write,
            Due::Nothing,
        ];
        assert_eq!(dues(&mut known, &looks), due);
        // Refused there, tried again the next time, and then it stands.
        let looks = [(Some(11), false), (Some(11), true), (Some(12), false)];
        let due = [Due::Write, Due::Nothing, Due::Write];
        assert_eq!(dues(&mut known, &looks), due);
        // Off once more: said once more.
        let looks = [(Some(12), true), (off, false), (off, false)];
        let due = [Due::Nothing, Due::Say, Due::Nothing];
        assert_eq!(dues(&mut known, &looks), due);
    }

    #[test]
    fn an_address_somebody_took_away_stays_away_until_it_stands_again() {
        let mut known = begun(Some(7), true);
        let looks = [
            (Some(7), true),
            (Some(7), false),
            (None, false),
            (Some(9), false),
            (Some(10), false),
        ];
        assert_eq!(dues(&mut known, &looks), [const { Due::Nothing }; 5]);
        let looks = [(Some(10), true), (Some(12), false)];
        assert_eq!(dues(&mut known, &looks), [Due::Nothing, Due::Write]);
    }

    /// A daemon that starts while IPv6 is off, and one whose own write was refused.
    #[test]
    fn an_address_that_never_was_there_comes_with_ipv6() {
        for first in [None, Some(2)] {
            let mut known = begun(first, false);
            let looks = [(first, false), (Some(3), false)];
            assert_eq!(dues(&mut known, &looks), [Due::Nothing, Due::Write]);
        }
    }

    /// What one look sees when IPv6 is switched while it reads.
    #[test]
    fn a_switch_in_the_middle_of_a_look_is_no_removal_by_hand() {
        let look = |stamps: &[Option<u32>], listed: &[bool]| {
            let (mut stamps, mut listed) = (stamps.iter(), listed.iter());
            let stamp = || Ok(*stamps.next().expect("no more questions"));
            let now = Ipv6::steady(stamp, || Ok(*listed.next().expect("nor here"))).unwrap();
            assert_eq!((stamps.next(), listed.next()), (None, None));
            (now.stamp, now.there)
        };
        let on = Some(7);
        assert_eq!(look(&[on, on], &[true]), (on, true));
        assert_eq!(look(&[on, on], &[false]), (on, false), "by hand");
        assert_eq!(look(&[None, None], &[]), (None, false));
        // Off, then off and on, then on.
        assert_eq!(look(&[on, None, None], &[false]), (None, false));
        let again = Some(9);
        assert_eq!(look(&[on, again, again], &[false, false]), (again, false));
        assert_eq!(look(&[None, again, again], &[true]), (again, true));
    }

    #[test]
    fn an_address_is_this_ones_on_this_interface_alone() {
        let own = "fd72:6f6f:6d6c::6440:9".parse().unwrap();
        let line = "fd726f6f6d6c00000000000064400009 1f 76 00 80 roomler0\n";
        let other = "fd726f6f6d6c0000000000006440000a 1f 76 00 80 roomler0\n";
        assert!(listed(&format!("{other}{line}"), 31, own));
        assert!(!listed(line, 5, own), "on another interface");
        assert!(!listed(other, 31, own), "another address");
        assert!(!listed("", 31, own));
    }

    /// One attribute, padded as the kernel does.
    fn packed(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u16 + 4).to_ne_bytes().to_vec();
        out.extend(kind.to_ne_bytes());
        out.extend(body);
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    #[test]
    fn the_stamp_is_read_out_of_a_links_attributes() {
        let ipv6 = |off: u32| {
            let mut conf = vec![0u8; 26 * 4];
            conf.extend(off.to_ne_bytes());
            let ages: Vec<u8> = [1u32, 4711, 3, 4].map(u32::to_ne_bytes).concat();
            // With the flag a nested attribute may carry, behind one of no use.
            let mut all = packed(1, &[9; 3]);
            all.extend(packed(2, &conf));
            all.extend(packed(5, &ages));
            packed(10 | 0x8000, &all)
        };
        let link = |families: &[u8]| [packed(3, b"roomler0\0"), packed(26, families)].concat();
        assert_eq!(stamp_of(&link(&ipv6(0))).unwrap(), Some(4711));
        assert_eq!(stamp_of(&link(&ipv6(1))).unwrap(), None, "switched off");
        let ipv4 = packed(2, &[0; 8]);
        assert_eq!(stamp_of(&link(&ipv4)).unwrap(), None, "no IPv6 at all");
        // What does not say it is no answer, never "off".
        assert!(stamp_of(&packed(3, b"roomler0\0")).is_err());
        assert!(stamp_of(&link(&packed(10, &packed(2, &[0; 8])))).is_err());
        assert!(stamp_of(&[]).is_err());
    }
}
