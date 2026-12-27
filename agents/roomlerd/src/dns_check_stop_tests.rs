// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5364 — a stop does not wait for a lookup that the system's resolver does not
//! answer.
//!
//! The daemon's own parts, on a host whose usual DNS server says nothing: the check
//! ([`OsProbe`]) in a runtime, and the exit that lets the runtime go. Root and the opt-in as for
//! `overlay::tun_kernel_tests`, whose CI step runs these too, by their names: each
//! takes a network and a mount namespace for DNS servers of its own, so nothing of
//! the host it runs on is touched.

mod tun_kernel_tests {
    use std::net::{Ipv4Addr, UdpSocket};
    use std::time::{Duration, Instant};
    use tokio::runtime::Runtime;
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
}
