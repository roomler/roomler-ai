// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5385 — the memory of the daemon's own names on the resolvers of Windows and
//! macOS, for one zone that a server of the test's own answers, or does not.
//!
//! There the lookup is another process's work (the DNS Client service, mDNSResponder),
//! which ends it after a time of its own, also when a server takes a question over TCP
//! and never answers it. The cells print that time. Linux's cells are the daemon's
//! `dns_check_stop_tests`: glibc has no such end.
//!
//! They change the machine's resolver for that zone, so they need root or an elevated
//! prompt and the opt-in of `overlay::tun`'s kernel tests: CI's runners alone.

use super::*;
use std::io::Read;
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant as Clock;

/// How the server treats a question.
#[derive(Clone, Copy, PartialEq)]
enum Does {
    Nothing,
    /// Asks for it over TCP, takes it there and says nothing.
    TakesItOverTcp,
    Answers(Ipv4Addr),
}

/// A DNS server on loopback that the machine asks about [`ZONE`]. Gone with the value,
/// its port too: the next cell binds the same one.
struct Server {
    does: Arc<Mutex<Does>>,
    asked: mpsc::Receiver<Vec<u8>>,
    over: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

const ZONE: &str = "t5385.test";
const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;
const NEW: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 7);
/// How often the server's threads look whether it is over.
const LOOKS: Duration = Duration::from_millis(20);
/// Longer than any time these resolvers give a question.
const PATIENCE: Duration = Duration::from_secs(300);

impl Server {
    /// `None` where the opt-in is missing, and the test says so by its name.
    fn start(test: &str, does: Does) -> Option<Self> {
        if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
            eprintln!("SKIPPED {test}: set ROOMLER_TUN_KERNEL_TEST=1 and run elevated");
            return None;
        }
        // Windows' rule for a zone names no port.
        let at = (HERE, if cfg!(windows) { 53 } else { 0 });
        let udp = UdpSocket::bind(at).expect("the server's port");
        let tcp = TcpListener::bind(udp.local_addr().unwrap()).unwrap();
        let port = udp.local_addr().unwrap().port();
        let (says, asked) = mpsc::channel();
        let does = Arc::new(Mutex::new(does));
        let over = Arc::new(AtomicBool::new(false));
        let (now, udp_over, tcp_over) = (does.clone(), over.clone(), over.clone());
        udp.set_read_timeout(Some(LOOKS)).unwrap();
        let asks_us = std::thread::spawn(move || {
            let mut packet = [0u8; 1500];
            while !udp_over.load(Ordering::SeqCst) {
                // Nothing yet, or Windows says that an earlier answer found nobody.
                let Ok((got, from)) = udp.recv_from(&mut packet) else {
                    continue;
                };
                let answer = says_to(&packet[..got], *now.lock().unwrap());
                let _ = says.send(packet[..got].to_vec());
                if let Some(answer) = answer {
                    let _ = udp.send_to(&answer, from);
                }
            }
        });
        tcp.set_nonblocking(true).unwrap();
        let takes = std::thread::spawn(move || {
            let mut taken: Vec<TcpStream> = Vec::new();
            while !tcp_over.load(Ordering::SeqCst) {
                match tcp.accept() {
                    Ok((stream, _)) => taken.push(stream),
                    Err(_) => std::thread::sleep(LOOKS),
                }
                // Each question is taken, and none is answered.
                for stream in &mut taken {
                    let _ = stream.set_nonblocking(true);
                    let _ = stream.read(&mut [0u8; 512]);
                }
            }
        });
        point_the_zone_at(Some(port));
        Some(Self {
            does,
            asked,
            over,
            threads: vec![asks_us, takes],
        })
    }

    fn now(&self, does: Does) {
        *self.does.lock().unwrap() = does;
    }

    /// Waits for a question about a name that begins with `label`.
    fn asked_for(&self, label: &str) {
        let is_it = |q: Vec<u8>| q.windows(label.len()).any(|w| w == label.as_bytes());
        while !is_it(self.asked.recv_timeout(PATIENCE).expect("a question")) {}
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.over.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        point_the_zone_at(None);
    }
}

/// The server's answer to `question`, if it has one.
fn says_to(question: &[u8], does: Does) -> Option<Vec<u8>> {
    // The name ends at its first zero; its type and class follow.
    let end = 12 + question.get(12..)?.iter().position(|b| *b == 0)? + 5;
    let v4 = *question.get(end - 3)? == 1;
    let mut said = question.get(..end)?.to_vec();
    let (cut, found) = match does {
        Does::Nothing => return None,
        Does::TakesItOverTcp => (2, None),
        Does::Answers(address) => (0, Some(address).filter(|_| v4)),
    };
    let count = found.is_some().into();
    said[2..12].copy_from_slice(&[0x81 | cut, 0x80, 0, 1, 0, count, 0, 0, 0, 0]);
    if let Some(address) = found {
        said.extend([0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4]);
        said.extend(address.octets());
    }
    Some(said)
}

/// Makes the machine ask our server about [`ZONE`], or takes that back.
fn point_the_zone_at(port: Option<u16>) {
    #[cfg(windows)]
    {
        let own = format!(
            "Get-DnsClientNrptRule | ? Comment -eq '{ZONE}' | Remove-DnsClientNrptRule -Force; "
        );
        let rule = port.map(|_| {
            format!("Add-DnsClientNrptRule -Namespace '.{ZONE}' -NameServers '{HERE}' -Comment '{ZONE}'; ")
        });
        let script = own + &rule.unwrap_or_default() + "Clear-DnsClientCache";
        let done = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status();
        assert!(done.unwrap().success(), "the rule for the zone");
    }
    #[cfg(target_os = "macos")]
    {
        let of = std::path::Path::new("/etc/resolver").join(ZONE);
        let _ = std::fs::remove_file(&of);
        if let Some(port) = port {
            std::fs::create_dir_all("/etc/resolver").unwrap();
            std::fs::write(&of, format!("nameserver {HERE}\nport {port}\n")).unwrap();
        }
    }
    // Both take it in within a second or two, and have no way to ask whether.
    std::thread::sleep(Duration::from_secs(3));
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// The OS ends every lookup by itself, so none is left behind for good.
#[test]
fn a_lookup_ends_by_itself() {
    for (label, does) in [
        ("silent", Does::Nothing),
        ("takes-it-over-tcp", Does::TakesItOverTcp),
    ] {
        let Some(_server) = Server::start("a_lookup_ends_by_itself", does) else {
            return;
        };
        let lookup = roomler_os_lookup::lookup(format!("{label}.{ZONE}:443"));
        let began = Clock::now();
        let ended = runtime().block_on(async { tokio::time::timeout(PATIENCE, lookup).await });
        eprintln!("{label}: the lookup ended after {:?}", began.elapsed());
        assert!(ended.expect("it ends").is_err(), "{label}");
    }
}

/// The dial's second step: a stop does not wait for it. The same lookup on the
/// runtime's own pool shows that there is something to wait for.
#[test]
fn a_stop_does_not_wait_for_a_dials_lookup() {
    let Some(server) = Server::start("a_stop_does_not_wait_for_a_dials_lookup", Does::Nothing)
    else {
        return;
    };
    let limit = Duration::from_secs(3);
    let stopped_after = |rt: tokio::runtime::Runtime, label: &str| {
        server.asked_for(label);
        let began = Clock::now();
        rt.shutdown_timeout(limit);
        began.elapsed()
    };
    let rt = runtime();
    rt.spawn(async { ask_to_dial(&format!("dial.{ZONE}:443")).await });
    let took = stopped_after(rt, "dial");
    let pool = runtime();
    pool.spawn(tokio::net::lookup_host(format!("pool.{ZONE}:443")));
    let held = stopped_after(pool, "pool");
    eprintln!("the stop took {took:?}, and {held:?} with the lookup on the pool");
    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    assert!(held >= limit, "nothing was waited for");
}

/// The server has a new address, and the question about it is stuck at a server that
/// took it over TCP. Then the resolver is well. On macOS it is another one, as on a new
/// network: macOS asks nothing more about a name for as long as the server keeps the
/// connection open that the first question went over.
#[test]
fn a_dial_finds_the_new_address_after_a_question_that_was_stuck() {
    const TEST: &str = "a_dial_finds_the_new_address_after_a_question_that_was_stuck";
    let Some(server) = Server::start(TEST, Does::TakesItOverTcp) else {
        return;
    };
    let name = format!("moved.{ZONE}:443");
    let old = SocketAddr::from(([192, 0, 2, 1], 443));
    let new = SocketAddr::from((NEW, 443));
    remember(&name, &[old]);
    let back = runtime().block_on(async {
        distrust(&name);
        server.asked_for("moved");
        tokio::time::sleep(Duration::from_secs(4)).await;
        let _another = if cfg!(target_os = "macos") {
            Server::start(TEST, Does::Answers(NEW))
        } else {
            server.now(Does::Answers(NEW));
            None
        };
        let well = Clock::now();
        // As the dials do: to the address that is known, and on when it fails.
        while resolve_to_dial(&name).await != [new] {
            assert!(well.elapsed() < PATIENCE, "it stays away");
            distrust(&name);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        well.elapsed()
    });
    eprintln!("the new address is known {back:?} after the repair");
}
