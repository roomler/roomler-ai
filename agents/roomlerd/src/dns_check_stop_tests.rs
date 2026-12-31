// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5364, #5385 — a stop does not wait for a lookup that the system's resolver does
//! not answer, and such a lookup does not keep the daemon from finding its server.
//!
//! The daemon's own parts, on a host whose usual DNS server says nothing: the check
//! ([`OsProbe`]), the lookup of the daemon's own names ([`ctl_dns`]) and the dial of
//! its connections ([`ws_connect`]) in a runtime, and the exit that lets the runtime
//! go. Root and the opt-in as for
//! `overlay::tun_kernel_tests`, whose CI step runs these too, by their names: each
//! takes a network and a mount namespace for DNS servers of its own, so nothing of
//! the host it runs on is touched.

mod tun_kernel_tests {
    use crate::ws_connect::{self, Credential, Dial, test_front};
    use std::future::Future;
    use std::io::Read;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
    use std::pin::Pin;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tokio::runtime::Runtime;
    use tunnel_core::ctl_dns;
    use tunnel_core::overlay::dns_probe::{Cadence, OsProbe};

    const RESOLV_CONF: &str = "/etc/resolv.conf";
    /// A lookup that the resolver answers takes some milliseconds.
    const SOON: Duration = Duration::from_secs(1);

    fn runtime() -> Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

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
            cell(runtime(), silent);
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

    /// Answers every question for an address with `address`, and says that there is
    /// none of the other family.
    fn answers(server: UdpSocket, address: Ipv4Addr) {
        answers_from(Instant::now(), server, &[address.into()]);
    }

    /// [`answers`] with more than one address, and silent until `at`.
    fn answers_from(at: Instant, server: UdpSocket, addresses: &[IpAddr]) {
        let addresses = addresses.to_vec();
        std::thread::spawn(move || {
            let mut packet = [0u8; 512];
            while let Ok((got, from)) = server.recv_from(&mut packet) {
                if Instant::now() < at {
                    continue;
                }
                // The name ends at its first zero, and the type follows.
                let end = 12 + packet[12..got].iter().position(|b| *b == 0).unwrap() + 5;
                let kind = packet[end - 3];
                let mut said = packet[..end].to_vec();
                let mut count = 0;
                for address in &addresses {
                    let (its, bytes) = match address {
                        IpAddr::V4(v4) => (1, v4.octets().to_vec()),
                        IpAddr::V6(v6) => (28, v6.octets().to_vec()),
                    };
                    if kind == its {
                        count += 1;
                        said.extend([0xC0, 0x0C, 0, kind, 0, 1, 0, 0, 0, 60]);
                        said.extend([0, bytes.len() as u8]);
                        said.extend(bytes);
                    }
                }
                said[2..12].copy_from_slice(&[0x81, 0x80, 0, 1, 0, count, 0, 0, 0, 0]);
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

    fn dial_of(url: String) -> Dial {
        Dial {
            url,
            credential: Credential::token("t5385"),
        }
    }

    /// #5385 — a control or DERP connection whose name nothing has resolved yet. Its
    /// dial has given up on the first lookup and has asked anew.
    #[test]
    fn a_stop_does_not_wait_for_a_dial_by_a_name_that_nobody_answers() {
        const NAME: &str = "a_stop_does_not_wait_for_a_dial_by_a_name_that_nobody_answers";
        alone(NAME, |rt, silent| {
            rt.spawn(async {
                let dial = dial_of("ws://server.t5385stop.test/ws".into());
                let _ = ws_connect::dial(&dial, Duration::from_secs(30)).await;
            });
            asked_for(&silent, "server.t5385stop.test");
            std::thread::sleep(ctl_dns::FIRST_LOOKUP_BOUND + Duration::from_secs(1));
            stop(NAME, rt, Instant::now());
        });
    }

    /// #5385 — and none of the names that the daemon looks up elsewhere holds one.
    /// WebRTC's own lookups of its STUN and TURN names do still.
    #[test]
    fn a_stop_does_not_wait_for_any_other_name_that_nobody_answers() {
        const NAME: &str = "a_stop_does_not_wait_for_any_other_name_that_nobody_answers";
        const LIMIT: Duration = Duration::from_secs(30);
        type Asks = fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>>;
        async fn gets(client: reqwest::ClientBuilder, name: String) {
            let client = client.build().unwrap();
            let _ = client.get(format!("http://{name}/health")).send().await;
        }
        async fn allocates(url: String, tls_only: bool) {
            use tunnel_core::transport::relay::allocate_relay_from_ice_tiered;
            let _ = allocate_relay_from_ice_tiered(&[url], "u", "p", tls_only).await;
        }
        let places: [(&str, Asks); 9] = [
            ("a request of the daemon's own", |name| {
                Box::pin(gets(crate::http_client::builder(), name))
            }),
            ("a batch of the log upload", |name| {
                use roomler_node_core::http::{Bound, builder};
                Box::pin(gets(builder(Bound::new(LIMIT, LIMIT)), name))
            }),
            ("a relay over UDP", |name| {
                Box::pin(allocates(format!("turn:{name}:3478?transport=udp"), false))
            }),
            ("a relay over TLS", |name| {
                Box::pin(allocates(format!("turns:{name}:5349?transport=tcp"), true))
            }),
            ("the probe of a region", |name| {
                let region = roomler_ai_remote_control::signaling::RelayRegionInfo {
                    id: "a".into(),
                    stun: format!("{name}:3478"),
                    derp_url: None,
                    relay_band: None,
                };
                Box::pin(async move {
                    crate::relay_probe::probe_regions(&[region]).await;
                })
            }),
            ("the check before the first dial", |name| {
                Box::pin(async move {
                    crate::preflight::run_checks(&format!("http://{name}")).await;
                })
            }),
            ("a forward over TCP", |name| {
                Box::pin(async move {
                    let _ = crate::tunnel::dialer::dial_dst(&name, 80, LIMIT).await;
                })
            }),
            ("a forward over UDP", |name| {
                Box::pin(async move {
                    let _ = crate::tunnel::dialer::dial_udp(&name, 53, LIMIT).await;
                })
            }),
            ("a browser's .local name", |name| {
                let candidate = format!("candidate:1 1 udp 1 {name}.local 54321 typ host");
                Box::pin(async move {
                    crate::mdns_resolve::resolve_mdns_candidate(&candidate).await;
                })
            }),
        ];
        alone(NAME, move |rt, silent| {
            rt.shutdown_background();
            let mut held = Vec::new();
            for (n, (place, asks)) in places.into_iter().enumerate() {
                let rt = runtime();
                rt.spawn(asks(format!("place{n}.t5385stop.test")));
                asked_for(&silent, &format!("place{n}"));
                let began = Instant::now();
                crate::runtime_exit::shut_down(rt, crate::runtime_exit::SHUTDOWN_BUDGET);
                let took = began.elapsed();
                eprintln!("{NAME}: {place}: the stop took {took:?}");
                if took >= SOON {
                    held.push(place);
                }
            }
            assert!(held.is_empty(), "a stop has waited for {held:?}");
        });
    }

    /// #5369, #5385 — the order to stop, given while the signalling loop's dial waits
    /// for a name that nobody answers: the loop ends at once, and so does the runtime
    /// after it.
    #[test]
    fn the_loop_ends_at_once_while_its_servers_name_has_no_answer() {
        const NAME: &str = "the_loop_ends_at_once_while_its_servers_name_has_no_answer";
        alone(NAME, |rt, silent| {
            let _probe = crate::encode::caps::loop_fixture();
            let device = {
                let _in = rt.enter();
                crate::session_setup_cells::Device::toward("loop.t5385stop.test")
            };
            asked_for(&silent, "loop.t5385stop.test");
            // The dial has given up on the first lookup and has asked anew.
            std::thread::sleep(ctl_dns::FIRST_LOOKUP_BOUND + Duration::from_secs(1));
            let began = Instant::now();
            rt.block_on(device.stop());
            eprintln!("{NAME}: the loop ended after {:?}", began.elapsed());
            assert!(began.elapsed() < SOON, "the loop has waited");
            stop(NAME, rt, began);
        });
    }

    /// #5385 — the device that stayed away. A resolver takes the question for the
    /// server's name over TCP and never answers it. Then the resolver is another one
    /// and well, and the server has a new address. The old question still hangs.
    #[test]
    fn a_lookup_that_never_ends_does_not_keep_the_daemon_from_its_server() {
        const NAME: &str = "a_lookup_that_never_ends_does_not_keep_the_daemon_from_its_server";
        alone(NAME, |rt, silent| {
            drop(silent);
            let _udp = usual_server(Ipv4Addr::LOCALHOST, "options use-vc");
            let takes = TcpListener::bind((Ipv4Addr::LOCALHOST, 53)).unwrap();
            let (base, _log) = rt.block_on(test_front::start(|_| test_front::Verdict::Accept));
            let port = base.rsplit_once(':').unwrap().1;
            let server = format!("server.t5385moved.test:{port}");
            // Nothing listens there: the server was at this address.
            let was = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 3), port.parse().unwrap()));
            ctl_dns::remember(&server, &[was]);
            let dial = dial_of(format!("ws://{server}/ws"));
            let connects = || {
                let dialled = rt.block_on(ws_connect::dial(&dial, Duration::from_secs(10)));
                matches!(dialled, Ok(Ok(_)))
            };
            assert!(!connects(), "the server is not there any more");
            let (mut question, _) = takes.accept().unwrap();
            let mut taken = [0u8; 64];
            assert!(
                question.read(&mut taken).unwrap() > 0,
                "it was asked over TCP"
            );

            answers(
                usual_server(Ipv4Addr::new(127, 0, 0, 2), ""),
                Ipv4Addr::LOCALHOST,
            );
            let well = Instant::now();
            while !connects() {
                assert!(well.elapsed() < Duration::from_secs(20), "it stays away");
                std::thread::sleep(Duration::from_millis(500));
            }
            eprintln!("{NAME}: back after {:?}", well.elapsed());
            question.set_nonblocking(true).unwrap();
            let end = loop {
                match question.read(&mut taken) {
                    Ok(0) => break None,
                    Ok(_) => continue,
                    Err(e) => break Some(e.kind()),
                }
            };
            let hangs = Some(std::io::ErrorKind::WouldBlock);
            assert_eq!(end, hangs, "the old question still waits for its answer");
            stop(NAME, rt, Instant::now());
        });
    }

    /// #5385 — a dial by a name that nothing has resolved goes where a connect by that
    /// name goes: to the same address first, on to the next one when that one refuses,
    /// also to one of the other family, and with the name in the TLS handshake.
    #[test]
    fn a_dial_by_an_unknown_name_goes_where_a_connect_by_name_goes() {
        /// Says which address was reached first, and with what name.
        fn front(at: SocketAddr, reached: mpsc::Sender<(SocketAddr, bool)>) {
            let listener = TcpListener::bind(at).unwrap();
            std::thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let mut hello = [0u8; 4096];
                    let got = stream.read(&mut hello).unwrap_or(0);
                    let name = b"server.t5385tls.test";
                    let named = hello[..got].windows(name.len()).any(|w| w == name);
                    let _ = reached.send((at, named));
                }
            });
        }

        const NAME: &str = "a_dial_by_an_unknown_name_goes_where_a_connect_by_name_goes";
        alone(NAME, |rt, silent| {
            drop(silent);
            let (one, two) = (Ipv4Addr::new(127, 0, 0, 5), Ipv4Addr::new(127, 0, 0, 4));
            let (one, two, v6) = (one.into(), two.into(), Ipv6Addr::LOCALHOST.into());
            // Silent for longer than a dial waits for the first lookup, which is not
            // asked twice: so the dial takes its second step.
            let first_step = ctl_dns::FIRST_LOOKUP_BOUND - Duration::from_secs(1);
            let server = usual_server(Ipv4Addr::LOCALHOST, "options timeout:30 attempts:1");
            answers_from(Instant::now() + first_step, server, &[one, two, v6]);
            let (reached, seen) = mpsc::channel();
            let next = || seen.recv_timeout(Duration::from_secs(20)).unwrap();

            // At both IPv4 addresses, at the second one only, at the IPv6 one only.
            let fronts = [
                (8441, &[one, two][..]),
                (8442, &[two][..]),
                (8443, &[v6][..]),
            ];
            for (port, at) in fronts {
                for at in at {
                    front((*at, port).into(), reached.clone());
                }
                let url = format!("wss://server.t5385tls.test:{port}/ws");
                let dialled = rt.block_on(ws_connect::dial(
                    &dial_of(url.clone()),
                    Duration::from_secs(20),
                ));
                assert!(matches!(dialled, Ok(Err(_))), "nobody speaks TLS there");
                let ours = next();
                assert!(rt.block_on(tokio_tungstenite::connect_async(url)).is_err());
                assert_eq!(ours, next(), "port {port}");
                assert_eq!(ours, ((at[0], port).into(), true), "port {port}");
            }

            // A server that was at an IPv4 address and is at the IPv6 one now: the
            // dial that fails there has the next ones look, and they find it.
            let was = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 3), 8443));
            ctl_dns::remember("server.t5385tls.test:8443", &[was]);
            let moved = dial_of("wss://server.t5385tls.test:8443/ws".into());
            let since = Instant::now();
            let now_at = loop {
                let dialled = rt.block_on(ws_connect::dial(&moved, Duration::from_secs(20)));
                assert!(matches!(dialled, Ok(Err(_))), "nobody speaks TLS there");
                match seen.recv_timeout(Duration::from_millis(200)) {
                    Ok(reached) => break reached,
                    Err(_) => assert!(since.elapsed() < SOON * 10, "it stays away"),
                }
            };
            assert_eq!(now_at, ((v6, 8443).into(), true));
            rt.shutdown_background();
        });
    }

    /// The way back to the server after a change of network: a lookup still hangs at
    /// the resolver that is gone, and whatever is asked now is asked at the new one
    /// at once. Only a caller for the very same name and port joins the old lookup, for
    /// [`ctl_dns::FIRST_LOOKUP_BOUND`] at most, and its next try is a new one.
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
