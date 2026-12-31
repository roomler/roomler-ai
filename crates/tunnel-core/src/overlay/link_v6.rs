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
//!
//! **While IPv6 is off** one line says so, and nothing is written.

use std::net::Ipv6Addr;

#[cfg(feature = "overlay-l3")]
pub(crate) use again::Kept;

/// Whether [`super::tun::IF_NAME`] holds `address`. `None`: there is no such interface
/// (a netstack node), or it cannot be read.
pub fn holds(address: Ipv6Addr) -> Option<bool> {
    index_of(super::tun::IF_NAME)?;
    is_on(super::tun::IF_NAME, address)
}

fn index_of(link: &str) -> Option<u32> {
    let link = std::ffi::CString::new(link).ok()?;
    // SAFETY: a NUL-terminated name that outlives the call.
    match unsafe { libc::if_nametoindex(link.as_ptr()) } {
        0 => None,
        index => Some(index),
    }
}

fn is_on(link: &str, address: Ipv6Addr) -> Option<bool> {
    match std::fs::read_to_string("/proc/thread-self/net/if_inet6") {
        Ok(all) => Some(is_in(&all, link, address)),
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

#[cfg(feature = "overlay-l3")]
mod again {
    use std::io;
    use std::net::Ipv6Addr;
    use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd, RawFd};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use tracing::{debug, info, warn};

    use crate::overlay::{ROUTE_GUARD_LOG, tun};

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
        /// down and up each change it. Taking an address away does not.
        pub stamp: u32,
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

    /// What a look came to, where there is something to say.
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
                    "overlay: IPv6 went down on this interface and is up again: its IPv6 \
                     address, which went with it, is written again"
                ),
                Self::Refused(why, true) => warn!(
                    dev = %link,
                    %why,
                    "overlay: IPv6 is up again on this interface, and its IPv6 address could \
                     not be written again: this device is reached over IPv4 alone"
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
        now: Mutex<Address>,
    }

    impl Kept {
        /// Behind the bring-up's own write, which has said what came of it.
        pub(crate) fn at_bring_up(link: &str, address: Ipv6Addr, prefix: u8) -> Self {
            let now = match read(link, address) {
                Some((Link { ipv6: Some(on), .. }, ours)) if !on.off => match ours {
                    true => Address::There(on.stamp),
                    false => Address::Refused(on.stamp, TRIES),
                },
                _ => Address::Off,
            };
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
            let looked = tokio::task::spawn_blocking(move || kept.look_now(tun.as_raw_fd())).await;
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
            let mut address = self.now.lock().unwrap_or_else(PoisonError::into_inner);
            let (seen, ours) = read(&link, self.address)?;
            let outcome = match address.look(seen, ours) {
                Step::Nothing => return None,
                Step::SayOff => Outcome::WentOff(seen),
                Step::SayTakenAway => Outcome::TakenAway,
                Step::Write(stamp) => match self.write(&link) {
                    Ok(()) => {
                        *address = Address::There(stamp);
                        // The MTU's fall takes this along with the address (#5318). The
                        // bring-up has said where the kernel cannot be told.
                        let _ = tun::ask_to_keep_v6(own);
                        Outcome::Again
                    }
                    Err(why) => Outcome::Refused(why, address.refused(stamp)),
                },
            };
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

    /// The link, and whether `address` is on it, both of one moment: IPv6 going off
    /// between two questions would read as an address that somebody took away. `None`: it
    /// did not stand still, or it cannot be read. The next look tells.
    fn read(link: &str, address: Ipv6Addr) -> Option<(Link, bool)> {
        let index = super::index_of(link)?;
        let mut before = ask(index).ok()?;
        for _ in 0..3 {
            let ours = super::is_on(link, address)?;
            let after = ask(index).ok()?;
            if before == after {
                return Some((after, ours));
            }
            before = after;
        }
        None
    }

    /// `RTM_GETLINK` for one link. No right is needed for it.
    fn ask(index: u32) -> io::Result<Link> {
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
        // `nlmsghdr`: length, type, flags, sequence, port; then `ifinfomsg`.
        let mut question = [0u8; 32];
        question[..4].copy_from_slice(&32u32.to_ne_bytes());
        question[4..6].copy_from_slice(&libc::RTM_GETLINK.to_ne_bytes());
        question[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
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
        let mut answer = vec![0u8; 64 * 1024];
        // The answer waits as `send` returns. MSG_TRUNC: the length of all of it.
        // SAFETY: an open socket, and a buffer of the length that is named.
        let got = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                answer.as_mut_ptr().cast(),
                answer.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            )
        };
        let got = usize::try_from(got).map_err(|_| io::Error::last_os_error())?;
        let whole = answer.get(..got).and_then(link_in);
        whole.ok_or_else(|| io::Error::other("the kernel's answer about the link is not read"))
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

        /// This machine's own loopback, which every kernel has.
        #[test]
        fn a_real_kernel_answers() {
            let index = super::super::index_of("lo").expect("lo");
            let lo = ask(index).expect("the kernel answers");
            assert!(lo.mtu > 0, "{lo:?}");
            assert_eq!(ask(index).unwrap(), lo);
            assert!(ask(0x7fff_fff0).is_err(), "no such link");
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
