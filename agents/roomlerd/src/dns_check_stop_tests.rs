// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5364 — a stop does not wait for a lookup that the system's resolver does not
//! answer.
//!
//! The daemon's own parts, on a host whose usual DNS server says nothing: the check
//! ([`OsProbe`]) and the lookup of the daemon's own names ([`ctl_dns`]) in a
//! runtime, and the exit that lets the runtime go. Root and the opt-in as for
//! `overlay::tun_kernel_tests`, whose CI step runs these too, by their names: each
//! takes a network and a mount namespace for DNS servers of its own, so nothing of
//! the host it runs on is touched.

mod tun_kernel_tests {
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::time::{Duration, Instant};
    use tokio::runtime::Runtime;
    use tunnel_core::ctl_dns;
    use tunnel_core::overlay::dns_probe::{Cadence, OsProbe};

    const RESOLV_CONF: &str = "/etc/resolv.conf";
    /// A lookup that the resolver answers takes some milliseconds.
    const SOON: Duration = Duration::from_secs(1);

    /// Runs `cell` with a runtime, in namespaces whose usual DNS server is the
    /// silent one, or says by name that it did not.
    fn alone(name: &str, cell: impl FnOnce(Runtime, UdpSocket) + Send + 'static) {
        if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
            eprintln!(
                "SKIPPED dns_check_stop_tests::{name}: set ROOMLER_TUN_KERNEL_TEST=1 and run as root"
            );
            return;
        }
        let ran = std::thread::spawn(move || {
            // SAFETY: two flags and no memory. Only the calling thread moves, with
            // whatever it starts: the runtime below and what that starts.
            let left = unsafe { libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWNS) };
            assert_eq!(left, 0, "unshare: {}", std::io::Error::last_os_error());
            // No mount made here may reach the host's own tree.
            sh("mount --make-rprivate /");
            sh("ip link set lo up");
            lay_over("/etc/nsswitch.conf", "hosts: files dns\n");
            lay_over(RESOLV_CONF, "");
            let silent = usual_server(Ipv4Addr::LOCALHOST, "");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            cell(rt, silent);
        });
        if let Err(panic) = ran.join() {
            std::panic::resume_unwind(panic);
        }
    }

    /// Runs one command, its words split at the spaces.
    fn sh(command: &str) {
        let mut words = command.split_whitespace();
        let out = std::process::Command::new(words.next().unwrap())
            .args(words)
            .output()
            .unwrap_or_else(|e| panic!("{command}: {e}"));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{command}: {said}");
    }

    /// Lays a file with `text` over the one at `path`, for this mount namespace
    /// alone. What is written to `path` from then on goes into that file.
    fn lay_over(path: &str, text: &str) {
        let name = path.replace('/', "-");
        let of = std::env::temp_dir().join(format!("roomler-5364-{}{name}", std::process::id()));
        std::fs::write(&of, text).unwrap();
        sh(&format!("mount --bind {} {path}", of.display()));
        std::fs::remove_file(&of).unwrap();
    }

    /// Makes `at` the host's usual DNS server.
    fn usual_server(at: Ipv4Addr, options: &str) -> UdpSocket {
        let server = UdpSocket::bind((at, 53)).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        std::fs::write(RESOLV_CONF, format!("nameserver {at}\n{options}\n")).unwrap();
        server
    }

    /// Waits for the first question about `name`, and gives no answer.
    fn asked_for(server: &UdpSocket, name: &str) {
        let label = name.split('.').next().unwrap().as_bytes();
        let mut packet = [0u8; 512];
        loop {
            let got = server.recv(&mut packet).expect("a question in time");
            if packet[..got].windows(label.len()).any(|w| w == label) {
                return;
            }
        }
    }

    /// Answers every question for an IPv4 address with `address`, and says of any
    /// other that there is none.
    fn answers(server: UdpSocket, address: Ipv4Addr) {
        std::thread::spawn(move || {
            let mut packet = [0u8; 512];
            while let Ok((got, from)) = server.recv_from(&mut packet) {
                // The name ends at its first zero, and the type follows.
                let end = 12 + packet[12..got].iter().position(|b| *b == 0).unwrap() + 5;
                let v4 = packet[end - 4..end - 2] == [0, 1];
                let mut said = packet[..end].to_vec();
                said[2..12].copy_from_slice(&[0x81, 0x80, 0, 1, 0, v4.into(), 0, 0, 0, 0]);
                if v4 {
                    said.extend([0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                    said.extend(address.octets());
                }
                server.send_to(&said, from).unwrap();
            }
        });
    }

    /// The end of the daemon's runtime, as `app::main` makes it.
    fn stop(name: &str, rt: Runtime, began: Instant) {
        crate::runtime_exit::shut_down(rt, crate::runtime_exit::SHUTDOWN_BUDGET);
        let took = began.elapsed();
        eprintln!("{name}: the stop took {took:?}");
        assert!(took < SOON, "the stop took {took:?}");
    }

    #[test]
    fn a_stop_does_not_wait_for_a_check_that_nobody_answers() {
        const NAME: &str = "a_stop_does_not_wait_for_a_check_that_nobody_answers";
        alone(NAME, |rt, silent| {
            let own = Ipv4Addr::new(100, 64, 0, 9);
            let check =
                rt.block_on(async { OsProbe::spawn("t5364.test".into(), own, Cadence::Status) });
            asked_for(&silent, "_roomler-probe.t5364.test");
            // As the overlay's end does, and then the daemon's.
            let began = Instant::now();
            rt.block_on(check.shutdown());
            stop(NAME, rt, began);
        });
    }

    /// The daemon's own names go the same way: the server's, a relay's.
    #[test]
    fn a_stop_does_not_wait_for_the_daemons_own_name_that_nobody_answers() {
        const NAME: &str = "a_stop_does_not_wait_for_the_daemons_own_name_that_nobody_answers";
        alone(NAME, |rt, silent| {
            rt.spawn(ctl_dns::resolve("server.t5364stop.test:443"));
            asked_for(&silent, "server.t5364stop.test");
            stop(NAME, rt, Instant::now());
        });
    }

    /// The way back to the server after a change of network: a lookup still hangs at
    /// the resolver that is gone, and whatever is asked now is asked at the new one
    /// at once. Only a caller for the very same name and port joins the old lookup,
    /// as before, and its next try is a new one.
    #[test]
    fn an_old_lookup_that_hangs_is_in_nobodys_way() {
        alone(
            "an_old_lookup_that_hangs_is_in_nobodys_way",
            |rt, silent| {
                // The dot at the end: no search domain of the host makes it last longer.
                let old = "server.t5364move.test.:443";
                let silent = {
                    drop(silent);
                    usual_server(Ipv4Addr::LOCALHOST, "options timeout:3 attempts:1")
                };
                let hangs = rt.spawn(ctl_dns::resolve(old));
                asked_for(&silent, old);

                let there = Ipv4Addr::new(192, 0, 2, 7);
                answers(usual_server(Ipv4Addr::new(127, 0, 0, 2), ""), there);
                let in_time = |name: &'static str| {
                    let began = Instant::now();
                    let found = rt.block_on(ctl_dns::resolve(name));
                    (found, began.elapsed())
                };
                for (name, port) in [
                    ("server.t5364move.test.:3478", 3478),
                    ("relay.t5364move.test.:443", 443),
                ] {
                    let (found, took) = in_time(name);
                    assert_eq!(found, [SocketAddr::from((there, port))], "{name}");
                    assert!(took < SOON, "{name} took {took:?}");
                }
                assert!(!hangs.is_finished(), "the old one still hangs");

                assert!(rt.block_on(hangs).unwrap().is_empty());
                let (found, took) = in_time(old);
                assert_eq!(found, [SocketAddr::from((there, 443))]);
                assert!(took < SOON, "the next try took {took:?}");
                rt.shutdown_background();
            },
        );
    }
}
