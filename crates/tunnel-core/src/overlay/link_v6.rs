// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Linux: the device's IPv6 address on the overlay's interface.
//!
//! **Is it there?** (#5363) The status names an address that is worked out from the IPv4
//! one, so it named one also where the interface had none. [`holds`] reads what is there,
//! when somebody asks for the status.
//!
//! **Written again** (#5371). The kernel throws an interface's IPv6 addresses away when
//! IPv6 is switched off on it, and when its MTU falls below 1280, and puts none back. The
//! address was written once, at the bring-up, so it stayed away until the daemon's next
//! start, while every other device still got it first for this one's name. Now each wave
//! of the route guard looks, and any such change wakes the guard ([`Kept::look`]).
//!
//! **By itself, or by somebody.** The kernel keeps a stamp of when an interface's IPv6
//! last went down or came up. Address gone and another stamp: it went with IPv6, and is
//! written again. Address gone and the same stamp: somebody took that one address away
//! while IPv6 was on, and it is left away (#5318), until the device is brought up anew. So
//! nothing is written against somebody who takes it away, and no limit is needed.
//! Other things move the stamp too, so it counts only where no other address of the link
//! stands there from before (`Known`).
//!
//! **While IPv6 is off** one line says so, and nothing is written.

use std::net::Ipv6Addr;

#[cfg(feature = "overlay-l3")]
pub(crate) use again::Kept;

/// Whether [`super::tun::IF_NAME`] holds `address`. `None`: there is no such interface
/// (a netstack node), or it cannot be read.
pub fn holds(address: Ipv6Addr) -> Option<bool> {
    index_of(super::tun::IF_NAME)?;
    match std::fs::read_to_string("/proc/net/if_inet6") {
        Ok(all) => Some(is_in(&all, super::tun::IF_NAME, address)),
        // A kernel started without IPv6 has no such file, and no address.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn index_of(link: &str) -> Option<u32> {
    let link = std::ffi::CString::new(link).ok()?;
    // SAFETY: a NUL-terminated name that outlives the call.
    match unsafe { libc::if_nametoindex(link.as_ptr()) } {
        0 => None,
        index => Some(index),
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

#[cfg(feature = "overlay-l3")]
mod again {
    use std::io;
    use std::net::Ipv6Addr;
    use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd, RawFd};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use tracing::{debug, info, warn};

    use crate::overlay::{ROUTE_GUARD_LOG, route_pass, tun};

    /// `ip` takes some milliseconds. One that hangs is ended.
    const PROGRAM: Duration = Duration::from_secs(5);
    /// Writes in a row that may fail while IPv6 is on. IPv6 off and on starts anew.
    const TRIES: u8 = 3;

    /// What the kernel says of a link: up or not, its MTU, and its IPv6.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Link {
        pub up: bool,
        pub mtu: u32,
        /// `None`: the link has none. Its MTU is below 1280, or this kernel has none.
        pub ipv6: Option<Ipv6>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Ipv6 {
        /// `disable_ipv6` of the link.
        pub off: bool,
        /// When the link's IPv6 last went down or came up, in hundredths of a second
        /// (`IFLA_INET6_CACHEINFO`). Off, on, an MTU below 1280 and back, and the link
        /// down and up each change it. Taking an address away does not. `Known` says
        /// what else does.
        pub stamp: u32,
    }

    /// An address of the link, and when the kernel made it, in hundredths of a second.
    pub(super) type Made = (Ipv6Addr, u32);

    /// What one look sees.
    #[derive(Clone, Debug)]
    pub(super) struct Seen {
        pub link: Link,
        /// Whether our address is on it.
        pub ours: bool,
        /// The others on it.
        pub beside: Vec<Made>,
    }

    /// Where our address is, as last looked at.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Address {
        /// On the link, whose IPv6 had this stamp then.
        There(u32),
        /// It went with the link's IPv6, which is off since.
        Off,
        /// Somebody took it away while IPv6 was on.
        TakenAway,
        /// It could not be written: under this stamp, so many times.
        Refused(u32, u8),
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Step {
        Nothing,
        SayOff,
        SayTakenAway,
        Write(u32),
    }

    impl Address {
        fn look(&mut self, link: Link, ours: bool) -> Step {
            let on = link.ipv6.filter(|ipv6| !ipv6.off).map(|ipv6| ipv6.stamp);
            if ours {
                *self = on.map_or(*self, Self::There);
                return Step::Nothing;
            }
            match (*self, on) {
                (Self::TakenAway, _) | (Self::Off, None) => Step::Nothing,
                (_, None) => {
                    *self = Self::Off;
                    Step::SayOff
                }
                (Self::There(then), Some(now)) if then == now => {
                    *self = Self::TakenAway;
                    Step::SayTakenAway
                }
                (Self::Refused(then, tries), Some(now)) if then == now && tries >= TRIES => {
                    Step::Nothing
                }
                // Its routes come with the link.
                (_, Some(_)) if !link.up => Step::Nothing,
                (_, Some(now)) => Step::Write(now),
            }
        }

        /// The write under `stamp` failed. Whether that is the first time.
        fn refused(&mut self, stamp: u32) -> bool {
            let before = match *self {
                Self::Refused(then, tries) if then == stamp => tries,
                _ => 0,
            };
            *self = Self::Refused(stamp, before + 1);
            before == 0
        }
    }

    /// What the looks so far leave for the next one.
    struct Known {
        address: Address,
        /// The link's stamp at the last look with IPv6 on.
        stamp: u32,
        /// The one that counts: of the first look since when IPv6 has stayed on.
        since: u32,
        beside: Vec<Made>,
    }

    impl Known {
        const fn nothing() -> Self {
            Self {
                address: Address::Off,
                stamp: 0,
                since: 0,
                beside: Vec::new(),
            }
        }

        /// The stamp moves while IPv6 stays on too, as where somebody writes the link's
        /// neighbour timers (`base_reachable_time_ms`). Whether IPv6 was away then tells
        /// another address of the link, its link-local one as a rule: IPv6 that goes
        /// takes it along, and one that comes makes it anew.
        fn look(&mut self, seen: &Seen) -> Step {
            let mut link = seen.link;
            if let Some(ipv6) = link.ipv6.as_mut().filter(|ipv6| !ipv6.off) {
                let stands = |made| self.beside.contains(made);
                if ipv6.stamp != self.stamp && !seen.beside.iter().any(stands) {
                    self.since = ipv6.stamp;
                }
                self.stamp = ipv6.stamp;
                ipv6.stamp = self.since;
            }
            self.beside.clone_from(&seen.beside);
            self.address.look(link, seen.ours)
        }

        /// What comes of a look. Each of its two writes asks first whether the overlay
        /// whose pass this is has ended (#3471). What is not written then counts as
        /// nothing, and the next look writes both: so the address comes last, as at the
        /// bring-up. A look that finds it is done.
        fn come_of(
            &mut self,
            seen: &Seen,
            keep: impl FnOnce(),
            write: impl FnOnce() -> Result<(), String>,
        ) -> Option<Outcome> {
            let stamp = match self.look(seen) {
                Step::Nothing => return None,
                Step::SayOff => return Some(Outcome::WentOff(seen.link)),
                Step::SayTakenAway => return Some(Outcome::TakenAway),
                Step::Write(stamp) => stamp,
            };
            if !route_pass::may_write() {
                return None;
            }
            keep();
            if !route_pass::may_write() {
                return None;
            }
            Some(match write() {
                Ok(()) => {
                    self.address = Address::There(stamp);
                    Outcome::Again
                }
                Err(why) => Outcome::Refused(why, self.address.refused(stamp)),
            })
        }
    }

    /// What a look came to, where there is something to say.
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        WentOff(Link),
        TakenAway,
        Again,
        /// And whether it is the first refusal since IPv6 is on.
        Refused(String, bool),
    }

    impl Outcome {
        fn say(self, link: &str) {
            match self {
                Self::WentOff(seen) => info!(
                    target: ROUTE_GUARD_LOG,
                    dev = %link,
                    mtu = seen.mtu,
                    "overlay: IPv6 went off on this interface ({}), and its IPv6 address with it: \
                     this device is reached over IPv4 alone. The address is written again once \
                     IPv6 is on",
                    if seen.ipv6.is_some() { "disable_ipv6" } else { "its MTU is below 1280" }
                ),
                Self::TakenAway => info!(
                    target: ROUTE_GUARD_LOG,
                    dev = %link,
                    "overlay: somebody took the IPv6 address off this interface while IPv6 was \
                     on. It stays away until the daemon's next start, and this device is reached \
                     over IPv4 alone"
                ),
                Self::Again => info!(
                    target: ROUTE_GUARD_LOG,
                    dev = %link,
                    "overlay: IPv6 is up on this interface, and its IPv6 address, which went \
                     with it, is written again"
                ),
                Self::Refused(why, true) => warn!(
                    dev = %link,
                    %why,
                    "overlay: IPv6 is up on this interface, and its IPv6 address could not be \
                     written again: this device is reached over IPv4 alone"
                ),
                Self::Refused(why, false) => {
                    debug!(dev = %link, %why, "overlay: the IPv6 address is refused again");
                }
            }
        }
    }

    /// The address of one device of ours, for as long as the device lives.
    pub(crate) struct Kept {
        address: Ipv6Addr,
        prefix: u8,
        now: Mutex<Known>,
    }

    impl Kept {
        /// Behind the bring-up's own write, which has said what came of it. Where the
        /// address is not there, the first wave goes on: IPv6 may have gone and come
        /// since that write.
        pub(crate) fn at_bring_up(link: &str, address: Ipv6Addr, prefix: u8) -> Self {
            let mut now = Known::nothing();
            if let Some(seen) = read(link, address) {
                now.look(&seen);
            }
            Self {
                address,
                prefix,
                now: Mutex::new(now),
            }
        }

        /// One look, from the route guard's wave, and what came of it in the log. `tun` is
        /// the device itself, so no other link of our name is written to.
        pub(crate) async fn look(self: &Arc<Self>, tun: Arc<impl AsRawFd + Send + Sync + 'static>) {
            let kept = self.clone();
            let looked = route_pass::blocking(move || kept.look_now(tun.as_raw_fd())).await;
            match looked {
                Ok(Some((link, came_of_it))) => came_of_it.say(&link),
                Ok(None) => {}
                Err(e) => debug!(%e, "overlay: the look at the IPv6 address did not end"),
            }
        }

        /// It asks the kernel, and starts a program only where the address is to be written.
        fn look_now(&self, own: RawFd) -> Option<(String, Outcome)> {
            // An error: our interface is gone, and what there was to look after with it.
            let (link, _) = tun::own_link(own).ok()?;
            let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
            let seen = read(&link, self.address)?;
            // The MTU's fall takes this along with the address (#5318). The bring-up has said
            // where the kernel cannot be told.
            let keep = || drop(tun::ask_to_keep_v6(own));
            let outcome = now.come_of(&seen, keep, || self.write(&link))?;
            Some((link, outcome))
        }

        fn write(&self, link: &str) -> Result<(), String> {
            let address = format!("{}/{}", self.address, self.prefix);
            let mut ip = crate::start::system_command("ip");
            ip.args(["-6", "addr", "replace", &address, "dev", link]);
            let out = crate::child::output_bounded(&mut ip, PROGRAM).map_err(|e| e.to_string())?;
            if out.status.success() {
                return Ok(());
            }
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn read(link: &str, address: Ipv6Addr) -> Option<Seen> {
        let index = super::index_of(link)?;
        of_one_moment(address, || link_of(index), || addresses_of(index))
    }

    /// The link and the addresses on it, all of one moment: IPv6 going off between two
    /// questions would read as an address that somebody took away. `None`: it did not
    /// stand still, or it cannot be read. The next look tells.
    fn of_one_moment(
        address: Ipv6Addr,
        link_of: impl Fn() -> io::Result<Link>,
        addresses_of: impl Fn() -> io::Result<Vec<Made>>,
    ) -> Option<Seen> {
        let mut before = link_of().ok()?;
        for _ in 0..3 {
            let on_it = addresses_of();
            let after = link_of().ok()?;
            if let (Ok(mut beside), true) = (on_it, before == after) {
                let all = beside.len();
                beside.retain(|(other, _)| *other != address);
                return Some(Seen {
                    link: after,
                    ours: beside.len() < all,
                    beside,
                });
            }
            before = after;
        }
        None
    }

    fn link_of(index: u32) -> io::Result<Link> {
        let socket = ask(libc::RTM_GETLINK, 0, 0, index)?;
        let mut room = vec![0u8; 64 * 1024];
        link_in(answer(&socket, &mut room)?).ok_or_else(not_read)
    }

    /// The IPv6 addresses on one link. The kernel lists those of every link.
    fn addresses_of(index: u32) -> io::Result<Vec<Made>> {
        let every = libc::NLM_F_DUMP as u16;
        let socket = ask(libc::RTM_GETADDR, every, libc::AF_INET6 as u8, 0)?;
        let mut room = vec![0u8; 64 * 1024];
        let mut found = Vec::new();
        while !addresses_in(answer(&socket, &mut room)?, index, &mut found).ok_or_else(not_read)? {}
        Ok(found)
    }

    fn not_read() -> io::Error {
        io::Error::other("the kernel's answer about the link is not read")
    }

    /// One question to the kernel, whose answer then waits on the socket. No right is
    /// needed for it.
    fn ask(kind: u16, flags: u16, family: u8, index: u32) -> io::Result<OwnedFd> {
        // SAFETY: no memory is passed; the descriptor is ours alone.
        let socket = unsafe {
            let fd = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        // `nlmsghdr`: length, type, flags, sequence, port; then `ifinfomsg`, which a
        // question for addresses may have too: only its family is read.
        let mut question = [0u8; 32];
        question[..4].copy_from_slice(&32u32.to_ne_bytes());
        question[4..6].copy_from_slice(&kind.to_ne_bytes());
        question[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16 | flags).to_ne_bytes());
        question[16] = family;
        question[20..24].copy_from_slice(&index.to_ne_bytes());
        // SAFETY: an open socket, and a buffer of the length that is named.
        let sent = unsafe {
            libc::send(
                socket.as_raw_fd(),
                question.as_ptr().cast(),
                question.len(),
                0,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(socket)
    }

    /// The answer, or the next part of it. It waits as `send` returns, and the next part
    /// is made as this one is read, so nothing is waited for.
    fn answer<'r>(socket: &OwnedFd, room: &'r mut [u8]) -> io::Result<&'r [u8]> {
        // MSG_TRUNC: the length of all of it.
        // SAFETY: an open socket, and a buffer of the length that is named.
        let got = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                room.as_mut_ptr().cast(),
                room.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            )
        };
        let got = usize::try_from(got).map_err(|_| io::Error::last_os_error())?;
        room.get(..got)
            .filter(|got| !got.is_empty())
            .ok_or_else(not_read)
    }

    /// Puts the addresses of the link in one part of the kernel's list into `found`, and
    /// answers whether that was the last part. `None`: an error, a part cut short, or the
    /// list changed while it was told, which could leave out an address that is there.
    pub(super) fn addresses_in(mut part: &[u8], index: u32, found: &mut Vec<Made>) -> Option<bool> {
        while !part.is_empty() {
            let length = usize::try_from(number(part, 0)?).ok()?;
            let message = part.get(..length).filter(|all| all.len() >= 16)?;
            let [kind, flags] = [4, 6].map(|at| u16::from_ne_bytes([message[at], message[at + 1]]));
            if flags & libc::NLM_F_DUMP_INTR as u16 != 0 || kind == libc::NLMSG_ERROR as u16 {
                return None;
            }
            if kind == libc::NLMSG_DONE as u16 {
                return Some(true);
            }
            // `ifaddrmsg`: family, prefix length, flags, scope, index.
            if kind == libc::RTM_NEWADDR
                && *message.get(16)? == libc::AF_INET6 as u8
                && number(message, 20)? == index
            {
                let said = message.get(24..)?;
                // The first is the link's own where the second is a peer's.
                let address = find(said, libc::IFA_LOCAL).or_else(|| find(said, libc::IFA_ADDRESS));
                let address: [u8; 16] = address?.try_into().ok()?;
                // `ifa_cacheinfo`: preferred, valid, made, changed.
                let made = number(find(said, libc::IFA_CACHEINFO)?, 8)?;
                found.push((address.into(), made));
            }
            part = part.get(length.next_multiple_of(4)..).unwrap_or(&[]);
        }
        Some(false)
    }

    /// An `RTM_NEWLINK`, or `None`: another message, or one cut short.
    pub(super) fn link_in(message: &[u8]) -> Option<Link> {
        // `linux/ipv6.h` and `linux/if_link.h`, inside `IFLA_AF_SPEC`.
        const CONF: u16 = 2;
        const CACHEINFO: u16 = 5;
        const DISABLE_IPV6: usize = 26;
        let length = usize::try_from(number(message, 0)?).ok()?;
        let message = message.get(..length)?;
        let kind = u16::from_ne_bytes(message.get(4..6)?.try_into().ok()?);
        if kind != libc::RTM_NEWLINK {
            return None;
        }
        let up = number(message, 24)? & libc::IFF_UP as u32 != 0;
        let said = message.get(32..)?;
        let ipv6 = find(said, libc::IFLA_AF_SPEC)
            .and_then(|families| find(families, libc::AF_INET6 as u16))
            .and_then(|ipv6| {
                Some(Ipv6 {
                    off: number(find(ipv6, CONF)?, 4 * DISABLE_IPV6)? != 0,
                    stamp: number(find(ipv6, CACHEINFO)?, 4)?,
                })
            });
        Some(Link {
            up,
            mtu: number(find(said, libc::IFLA_MTU)?, 0)?,
            ipv6,
        })
    }

    fn find(within: &[u8], kind: u16) -> Option<&[u8]> {
        attributes(within).find(|(k, _)| *k == kind).map(|(_, v)| v)
    }

    fn number(bytes: &[u8], at: usize) -> Option<u32> {
        let four = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_ne_bytes(four))
    }

    /// `rtattr` by `rtattr`: length, kind (two bits of it are flags), value, padded to 4.
    fn attributes(mut rest: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
        std::iter::from_fn(move || {
            let head = rest.get(..4)?;
            let length = usize::from(u16::from_ne_bytes([head[0], head[1]]));
            let kind = u16::from_ne_bytes([head[2], head[3]]) & 0x3fff;
            let value = rest.get(4..length)?;
            rest = rest.get(length.next_multiple_of(4)..).unwrap_or(&[]);
            Some((kind, value))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::Cell;
        use std::sync::atomic::Ordering;

        fn link(up: bool, off: bool, stamp: u32) -> Link {
            Link {
                up,
                mtu: 1280,
                ipv6: Some(Ipv6 { off, stamp }),
            }
        }
        const NO_IPV6: Link = Link {
            up: true,
            mtu: 1000,
            ipv6: None,
        };

        /// Off for a long time: one line, and no write until IPv6 is on.
        #[test]
        fn while_ipv6_is_off_it_is_said_once_and_nothing_is_written() {
            for gone in [link(true, true, 20), NO_IPV6] {
                let mut address = Address::There(10);
                assert_eq!(address.look(gone, false), Step::SayOff);
                for _ in 0..1000 {
                    assert_eq!(address.look(gone, false), Step::Nothing);
                }
                assert_eq!(address.look(link(true, false, 30), false), Step::Write(30));
            }
        }

        /// Off and on between two looks, and the link down and up where the kernel does
        /// not keep the address: the stamp alone tells.
        #[test]
        fn an_address_that_went_with_ipv6_is_written_again() {
            let mut address = Address::There(10);
            assert_eq!(address.look(link(true, false, 11), false), Step::Write(11));
            let mut address = Address::There(10);
            assert_eq!(address.look(link(false, false, 20), false), Step::Nothing);
            assert_eq!(address.look(link(true, false, 30), false), Step::Write(30));
        }

        /// A down and up that the address outlives changes the stamp too, and a removal
        /// behind it is somebody's.
        #[test]
        fn an_address_that_somebody_took_away_is_left_away() {
            let mut address = Address::There(10);
            assert_eq!(address.look(link(false, false, 20), true), Step::Nothing);
            assert_eq!(address.look(link(true, false, 30), true), Step::Nothing);
            assert_eq!(
                address.look(link(true, false, 30), false),
                Step::SayTakenAway
            );
            let later = [link(true, false, 30), link(true, true, 40), NO_IPV6];
            for later in later.into_iter().chain([link(true, false, 50)]) {
                assert_eq!(address.look(later, false), Step::Nothing);
            }
            // Somebody wrote it: it is looked after again.
            assert_eq!(address.look(link(true, false, 50), true), Step::Nothing);
            assert_eq!(address.look(link(true, false, 60), false), Step::Write(60));
        }

        /// A write that fails is tried three times and said once; the next time IPv6
        /// comes on it is tried again.
        #[test]
        fn a_write_that_fails_ends_after_three() {
            let mut address = Address::There(10);
            for stamp in [20, 30] {
                let on = link(true, false, stamp);
                for n in 0..TRIES {
                    assert_eq!(address.look(on, false), Step::Write(stamp));
                    assert_eq!(address.refused(stamp), n == 0);
                }
                assert_eq!(address.look(on, false), Step::Nothing);
            }
        }

        fn seen(stamp: u32, ours: bool, beside: &[(u16, u32)]) -> Seen {
            let made = |&(last, made)| (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, last), made);
            Seen {
                link: link(true, false, stamp),
                ours,
                beside: beside.iter().map(made).collect(),
            }
        }
        const OFF: Seen = Seen {
            link: NO_IPV6,
            ours: false,
            beside: Vec::new(),
        };

        /// The stamp moves and IPv6 stays: another address stands there from before. What
        /// is gone was taken, also where that other one goes with it.
        #[test]
        fn a_stamp_that_moves_while_ipv6_stays_on_brings_nothing_back() {
            for gone in [seen(12, false, &[(1, 10)]), seen(11, false, &[])] {
                let mut now = Known::nothing();
                assert_eq!(now.look(&seen(10, true, &[(1, 10)])), Step::Nothing);
                assert_eq!(now.look(&seen(11, true, &[(1, 10)])), Step::Nothing);
                assert_eq!(now.look(&gone), Step::SayTakenAway, "{gone:?}");
                for stamp in 13..30 {
                    let later = seen(stamp, false, &[]);
                    assert_eq!(now.look(&later), Step::Nothing, "{stamp}");
                }
            }
        }

        /// IPv6 off and on makes the others anew, seen while it was off or not, and
        /// behind a stamp that had moved before.
        #[test]
        fn the_other_addresses_made_anew_say_that_ipv6_was_away() {
            for looked in [true, false] {
                let mut now = Known::nothing();
                now.look(&seen(10, true, &[(1, 10), (2, 10)]));
                now.look(&seen(20, true, &[(1, 10), (2, 10)]));
                if looked {
                    assert_eq!(now.look(&OFF), Step::SayOff);
                }
                let again = seen(30, false, &[(1, 30)]);
                assert_eq!(now.look(&again), Step::Write(30), "{looked}");
            }
        }

        /// A write that fails is not tried without end by a stamp that moves.
        #[test]
        fn a_stamp_that_moves_starts_no_new_tries() {
            let mut now = Known::nothing();
            now.look(&seen(10, true, &[(1, 10)]));
            now.look(&OFF);
            let mut tries = 0;
            for stamp in 20..60 {
                if let Step::Write(stamp) = now.look(&seen(stamp, false, &[(1, 20)])) {
                    assert_eq!(now.address.refused(stamp), tries == 0);
                    tries += 1;
                }
            }
            assert_eq!(tries, TRIES);
        }

        /// #3471: the overlay of the pass has ended before the first write, or between the
        /// two. What is not written counts as nothing, a refusal from before stays one, and
        /// the next overlay's first look writes both.
        #[test]
        fn a_pass_whose_overlay_has_ended_writes_nothing_and_counts_nothing() {
            use crate::overlay::route_pass::tests::in_a_pass;
            use std::cell::RefCell;

            for refused_before in [false, true] {
                for ends in ["before", "between"] {
                    let case = format!("{ends}, refused before: {refused_before}");
                    let made = RefCell::new(Vec::new());
                    let keep = || made.borrow_mut().push("keep");
                    let write = || {
                        made.borrow_mut().push("address");
                        Ok(())
                    };
                    let mut now = Known::nothing();
                    now.look(&seen(10, true, &[(1, 10)]));
                    let again = seen(20, false, &[(1, 20)]);
                    if refused_before {
                        let refused = now.come_of(&again, || (), || Err("no".into()));
                        assert_eq!(refused, Some(Outcome::Refused("no".into(), true)));
                    }
                    let before = now.address;
                    for _ in 0..5 {
                        let came = in_a_pass(|over| {
                            over.store(ends == "before", Ordering::Release);
                            let keep = || {
                                keep();
                                over.store(true, Ordering::Release);
                            };
                            now.come_of(&again, keep, write)
                        });
                        assert_eq!(came, None, "{case}");
                        assert_eq!(now.address, before, "{case}");
                    }
                    let kept = if ends == "before" { 0 } else { 5 };
                    assert_eq!(made.take(), vec!["keep"; kept], "{case}");

                    let came = in_a_pass(|_| now.come_of(&again, keep, write));
                    assert_eq!(came, Some(Outcome::Again), "{case}");
                    assert_eq!(made.take(), ["keep", "address"], "{case}");
                    assert_eq!(now.address, Address::There(20), "{case}");
                }
            }
        }

        /// IPv6 is switched exactly between two questions of one look: behind the link, or
        /// behind its addresses. What went with IPv6 then is no removal by hand.
        #[test]
        fn a_switch_in_the_middle_of_a_look_is_no_removal_by_hand() {
            let [ours, local] = [0xfd72, 0xfe80].map(|net| Ipv6Addr::new(net, 0, 0, 0, 0, 0, 0, 1));
            let on = (link(true, false, 10), vec![(ours, 10), (local, 10)]);
            let off = (link(true, true, 20), Vec::new());
            let on_again = (link(true, false, 30), vec![(local, 30)]);
            for (then, step) in [(&off, Step::SayOff), (&on_again, Step::Write(30))] {
                for switched_behind in [1, 2] {
                    let asked = Cell::new(0);
                    let kernel = || {
                        asked.set(asked.get() + 1);
                        if asked.get() > switched_behind {
                            then
                        } else {
                            &on
                        }
                    };
                    let seen = of_one_moment(ours, || Ok(kernel().0), || Ok(kernel().1.clone()));
                    let mut now = Known::nothing();
                    now.look(&Seen {
                        link: on.0,
                        ours: true,
                        beside: vec![(local, 10)],
                    });
                    let came = now.look(&seen.expect("it stands still behind the switch"));
                    assert_eq!(came, step, "behind question {switched_behind}");
                }
            }

            // It never stands still: nothing is told, and the kernel is not asked without end.
            let asked = Cell::new(0);
            let moves = || {
                asked.set(asked.get() + 1);
                Ok(link(true, false, asked.get()))
            };
            assert!(of_one_moment(ours, moves, || Ok(Vec::new())).is_none());
            assert_eq!(asked.get(), 4);
        }

        /// IPv6 goes and comes between the bring-up's write and the first reading.
        #[test]
        fn an_address_that_the_first_reading_does_not_find_is_written() {
            let mut now = Known::nothing();
            now.look(&seen(10, false, &[(1, 10)]));
            assert_eq!(now.look(&seen(10, false, &[(1, 10)])), Step::Write(10));
        }

        fn attribute(kind: u16, value: &[u8]) -> Vec<u8> {
            let mut all = ((value.len() + 4) as u16).to_ne_bytes().to_vec();
            all.extend(kind.to_ne_bytes());
            all.extend(value);
            all.resize(all.len().next_multiple_of(4), 0);
            all
        }

        #[test]
        fn the_kernels_answer_is_read() {
            let mut conf = vec![0u8; 4 * 40];
            conf[4 * 26] = 1;
            let times: Vec<u8> = [1500u32, 777, 1, 2]
                .iter()
                .flat_map(|n| n.to_ne_bytes())
                .collect();
            let nested = 0x8000u16;
            let ipv6 = [attribute(2, &conf), attribute(5, &times)].concat();
            let families = [attribute(2, &[7; 9]), attribute(10 | nested, &ipv6)].concat();
            let said = |families: &[u8]| {
                let mut all = vec![0u8; 32];
                all[4..6].copy_from_slice(&libc::RTM_NEWLINK.to_ne_bytes());
                all[24..28].copy_from_slice(&0x1041u32.to_ne_bytes());
                all.extend(attribute(3, b"roomler0\0"));
                all.extend(attribute(4, &1280u32.to_ne_bytes()));
                all.extend(attribute(26 | nested, families));
                let length = all.len() as u32;
                all[..4].copy_from_slice(&length.to_ne_bytes());
                all
            };
            let whole = said(&families);
            assert_eq!(link_in(&whole), Some(link(true, true, 777)));
            let without = Link {
                mtu: 1280,
                ..NO_IPV6
            };
            assert_eq!(link_in(&said(&attribute(2, &[7; 9]))), Some(without));
            for cut in 0..whole.len() {
                assert_eq!(link_in(&whole[..cut]), None, "cut at {cut}");
            }
        }

        #[test]
        fn the_kernels_list_of_addresses_is_read() {
            let message = |kind: u16, flags: u16, body: &[u8]| {
                let mut all = vec![0u8; 16];
                all[4..6].copy_from_slice(&kind.to_ne_bytes());
                all[6..8].copy_from_slice(&flags.to_ne_bytes());
                all.extend(body);
                let length = all.len() as u32;
                all[..4].copy_from_slice(&length.to_ne_bytes());
                all
            };
            let [ours, peers] = ["fd72:6f6f:6d6c::6440:2", "fd72:6f6f:6d6c::6440:3"]
                .map(|a| a.parse::<Ipv6Addr>().unwrap());
            let address = |family: u8, index: u32, flags: u16, all: &[(u16, Ipv6Addr)]| {
                let mut body = vec![family, 118, 0x80, 0];
                body.extend(index.to_ne_bytes());
                for (kind, address) in all {
                    body.extend(attribute(*kind, &address.octets()));
                }
                let times = [u32::MAX, u32::MAX, 777, 888];
                body.extend(attribute(6, &times.map(u32::to_ne_bytes).concat()));
                message(20, flags, &body)
            };
            let done = message(3, 2, &[0; 4]);
            let list = [
                address(10, 4, 2, &[(1, ours)]),
                address(10, 5, 2, &[(1, peers), (2, ours)]),
                address(2, 5, 2, &[(1, peers)]),
            ]
            .concat();
            let mut found = Vec::new();
            assert_eq!(addresses_in(&list, 5, &mut found), Some(false));
            assert_eq!(
                found,
                [(ours, 777)],
                "of the link asked for, and its own end"
            );
            assert_eq!(addresses_in(&done, 5, &mut found), Some(true));
            let whole = [list, done].concat();
            assert_eq!(addresses_in(&whole, 5, &mut Vec::new()), Some(true));

            let changed = address(10, 5, 2 | 16, &[(1, ours)]);
            assert_eq!(addresses_in(&changed, 5, &mut Vec::new()), None);
            let refused = message(2, 0, &(-13i32).to_ne_bytes());
            assert_eq!(addresses_in(&refused, 5, &mut Vec::new()), None);
            let one = address(10, 5, 2, &[(1, ours)]);
            for cut in 1..one.len() {
                assert_eq!(addresses_in(&one[..cut], 5, &mut Vec::new()), None, "{cut}");
            }
        }

        /// This machine's own loopback, which every kernel has.
        #[test]
        fn a_real_kernel_answers() {
            let index = super::super::index_of("lo").expect("lo");
            let lo = link_of(index).expect("the kernel answers");
            assert!(lo.mtu > 0, "{lo:?}");
            assert_eq!(link_of(index).unwrap(), lo);
            assert!(link_of(0x7fff_fff0).is_err(), "no such link");
            let on_it = addresses_of(index).expect("the kernel lists its addresses");
            let has = on_it.iter().any(|(a, _)| a.is_loopback());
            let ipv6 = lo.up && lo.ipv6.is_some_and(|ipv6| !ipv6.off);
            assert_eq!(has, ipv6, "{lo:?} {on_it:?}");
        }
    }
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
