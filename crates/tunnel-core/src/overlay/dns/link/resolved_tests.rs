// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5363 — the link's DNS settings against a real systemd-resolved.
//!
//! Each cell takes a network and a mount namespace of its own, with a bus, a
//! systemd-resolved and a link named as ours, so nothing of the host it runs on is
//! touched: not its links, not its DNS. Root, systemd-resolved and the
//! `ROOMLER_TUN_KERNEL_TEST=1` opt-in, as CI's step for them has it; anywhere else
//! each says by name that it was SKIPPED, and the step fails on that.
//!
//! The daemon's own functions are used as the overlay's runtime uses them. Only the
//! waits are shorter ([`FAST`]): the limit itself is told by `super::tests`.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use super::super::{
    DNS_IF_NAME, DnsConfig, DnsOsGuard, NameMap, as_they_stand, configure_os, note_stopping,
    purge_exit_dns, steer_default_dns, unsteer_default_dns,
};
use super::tests::THEIRS;
use super::{Host as _, Links, Os, Process, Resolved, Standing, Times};
use crate::start::Step;

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

const FAST: Times = Times {
    look: ms(100),
    settle: ms(50),
    gap: ms(100),
    rest: ms(3000),
    blind: ms(500),
};

const OWN: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 9);
const ZONE: &str = "one.example";
const OTHER_ZONE: &str = "two.example";
const PUBLIC: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);
const RESOLVED: &str = "/usr/lib/systemd/systemd-resolved";

/// Runs one command, its words split at the spaces, and answers its output.
fn sh(command: &str) -> String {
    let mut words = command.split_whitespace();
    let out = Command::new(words.next().unwrap())
        .args(words)
        .output()
        .unwrap_or_else(|e| panic!("{command}: {e}"));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{command}: {said}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Waits until `there` is true, for at most `bound`.
fn until(what: &str, bound: Duration, mut there: impl FnMut() -> bool) -> Duration {
    let from = Instant::now();
    while !there() {
        assert!(
            from.elapsed() < bound,
            "not within {bound:?}: {what}\n{}",
            asked_for()
        );
        std::thread::sleep(ms(5));
    }
    from.elapsed()
}

/// A program of the cell's, which ends with it.
struct Runs(Child);

impl Runs {
    fn start(program: &str, args: &[&str], there: &str) -> Self {
        let started = Command::new(program).args(args).spawn();
        let it = Self(started.unwrap_or_else(|e| panic!("{program}: {e}")));
        until(program, Duration::from_secs(10), || {
            std::os::unix::net::UnixStream::connect(there).is_ok()
        });
        it
    }

    fn resolved() -> Self {
        Self::start(RESOLVED, &[], super::SOCKET)
    }
}

impl Drop for Runs {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Every `resolvectl` of the cell, ours and the cell's own, one a line.
fn asked_for() -> String {
    std::fs::read_to_string("/run/said").unwrap_or_default()
}

/// The writes of ours since `from` lines: whatever sets or reverts something.
fn writes_since(from: usize) -> Vec<String> {
    let all = asked_for();
    let ours = all.lines().skip(from).filter(|l| !l.starts_with("cell "));
    let writes = ours.filter(|l| l.split_whitespace().count() > 2 || l.starts_with("revert"));
    writes.map(str::to_string).collect()
}

fn lines() -> usize {
    asked_for().lines().count()
}

/// Another program, or a person: `resolvectl` behind the daemon's back.
fn other(args: &str) {
    sh(&format!("env ROOMLER_CELL=1 resolvectl {args}"));
}

/// What systemd-resolved says stands on `link`: its servers and its domains, sorted,
/// for its versions list them in different orders.
fn on(link: &str) -> String {
    let words = |verb| {
        let said = sh(&format!("env ROOMLER_CELL=1 resolvectl {verb} {link}"));
        let mut words = super::words_after(&said).unwrap();
        words.sort();
        words.join(" ")
    };
    format!("{} | {}", words("dns"), words("domain"))
}

fn stands(want: &str) -> impl FnMut() -> bool {
    move || on(DNS_IF_NAME) == want
}

const ZONE_ALONE: &str = "100.64.0.9 | ~one.example";
const WITH_EXIT: &str = "100.64.0.9 | ~. ~one.example";
const EXIT_ALONE: &str = "192.0.2.53 | ~.";
const NOTHING: &str = " | ";
/// More than a look and what follows it take here.
const SOON: Duration = Duration::from_secs(5);

fn our_link() {
    sh(&format!("ip link add {DNS_IF_NAME} type dummy"));
    sh(&format!("ip addr add {OWN}/22 dev {DNS_IF_NAME}"));
    sh(&format!("ip link set {DNS_IF_NAME} up"));
}

/// Our resolver at [`OWN`], as the runtime runs it.
fn resolver(zone: &str) -> tokio::task::JoinHandle<()> {
    let (bound, _) = tokio::sync::watch::channel(false);
    let cfg = DnsConfig {
        bind: (OWN, 53).into(),
        magic_domain: zone.into(),
        upstream: (PUBLIC, 53).into(),
        names: NameMap::default(),
        answer_aaaa: false,
        hand_over: None,
    };
    tokio::spawn(super::super::run(cfg, bound))
}

/// The zone as the runtime steers it.
async fn steer(zone: &str) -> DnsOsGuard {
    let at = std::net::SocketAddrV4::new(OWN, 53);
    let guard = configure_os(at, zone, Some(DNS_IF_NAME)).await;
    let guard = guard.expect("no purge runs");
    assert!(guard.active(), "{}", asked_for());
    guard
}

/// The exit's steer as the route guard writes it.
async fn exit(zone: Option<&str>) -> Step {
    static RUNTIME: LazyLock<Arc<()>> = LazyLock::new(Arc::default);
    let target = if zone.is_some() { OWN } else { PUBLIC };
    let target = std::net::SocketAddrV4::new(target, 53);
    steer_default_dns(target, zone, &RUNTIME).await
}

/// Why ours is not in effect now, as the status says it.
fn lost() -> Option<&'static str> {
    super::lost(DNS_IF_NAME)
}

/// The thread has looked, and ours does not stand.
fn is_seen() -> bool {
    let held = super::lock(&THEIRS.get().held);
    held[DNS_IF_NAME].standing() != Standing::Ours
}

/// The number of the interface that has our name now.
fn index() -> u32 {
    Os.index(DNS_IF_NAME).expect("our link")
}

/// Runs `cell` in namespaces of its own with these waits, or says by name that it
/// did not. `with_resolved`: with systemd-resolved, and our resolver for [`ZONE`].
fn alone_with(
    name: &str,
    times: Times,
    with_resolved: bool,
    cell: impl AsyncFnOnce() + Send + 'static,
) {
    if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
        eprintln!("SKIPPED resolved_tests::{name}: set ROOMLER_TUN_KERNEL_TEST=1 and run as root");
        return;
    }
    let ran = std::thread::spawn(move || {
        // SAFETY: two flags and no memory. Only the calling thread moves, with
        // whatever it starts.
        let left = unsafe { libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWNS) };
        assert_eq!(left, 0, "unshare: {}", std::io::Error::last_os_error());
        // No mount made here may reach the host's own tree.
        sh("mount --make-rprivate /");
        let up = sh("ip -o link show up");
        assert!(up.is_empty(), "not a new namespace: {up}");
        sh("mount -t tmpfs none /run");
        sh("mkdir -p /run/dbus /run/systemd");
        sh("ip link set lo up");
        // Every call is written down, and one that sets something can be slow.
        let at = sh("which resolvectl").trim().to_string();
        std::fs::copy(&at, "/run/resolvectl").unwrap();
        let script = "#!/bin/sh\n\
                      echo \"${ROOMLER_CELL:+cell }$*\" >> /run/said\n\
                      [ -z \"$ROOMLER_CELL\" ] && [ $# -gt 2 ] && [ -e \"/run/slow-$1\" ] && sleep 3\n\
                      exec /run/resolvectl \"$@\"\n";
        std::fs::write("/run/script", script).unwrap();
        sh("chmod 755 /run/script /run/resolvectl");
        sh(&format!("mount --bind /run/script {at}"));

        let links: &'static Links = Box::leak(Box::new(Links::new(&Os, times, true)));
        let bus = ["--system", "--nofork", "--nopidfile"];
        let _bus = Runs::start("dbus-daemon", &bus, "/run/dbus/system_bus_socket");
        let _resolved = with_resolved.then(Runs::resolved);
        our_link();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(THEIRS.scope(links, async {
                let _resolver = with_resolved.then(|| resolver(ZONE));
                cell().await;
            }));
        assert!(super::lock(&links.held).is_empty(), "nothing is kept");
    });
    if let Err(panic) = ran.join() {
        std::panic::resume_unwind(panic);
    }
}

/// The daemon of the cell starts again after its stop.
fn no_stop() {
    THEIRS.get().stopping.store(false, Ordering::SeqCst);
}

fn alone(name: &str, cell: impl AsyncFnOnce() + Send + 'static) {
    alone_with(name, FAST, true, cell);
}

/// The issue's own case, in its three shapes: the zone alone, the zone with an
/// exit, and an exit where MagicDNS is off.
#[test]
fn what_another_program_took_away_stands_again() {
    alone("what_another_program_took_away_stands_again", async || {
        let guard = steer(ZONE).await;
        assert_eq!(on(DNS_IF_NAME), ZONE_ALONE);
        other("revert roomler0");
        assert_eq!(on(DNS_IF_NAME), NOTHING);
        until("the zone's part again", SOON, stands(ZONE_ALONE));

        assert_eq!(exit(Some(ZONE)).await, Step::Done);
        assert_eq!(on(DNS_IF_NAME), WITH_EXIT);
        other("revert roomler0");
        until("both parts again", SOON, stands(WITH_EXIT));
        // One of the two is enough.
        other("domain roomler0 ~one.example");
        until("the exit's part again", SOON, stands(WITH_EXIT));
        other("dns roomler0 192.0.2.99");
        until("the server again", SOON, stands(WITH_EXIT));
        drop(guard);
        assert_eq!(on(DNS_IF_NAME), NOTHING);

        exit(None).await;
        assert_eq!(on(DNS_IF_NAME), EXIT_ALONE);
        other("revert roomler0");
        until("the exit's part again", SOON, stands(EXIT_ALONE));
        assert_eq!(unsteer_default_dns().await, Step::Done);
        assert_eq!(on(DNS_IF_NAME), NOTHING);
    });
}

/// What the daemon's runtime publishes with an exit in use and MagicDNS on.
fn the_status() -> (crate::localapi::ExitNodeStatus, crate::localapi::DnsStatus) {
    let exit = r#"{"selector":"exit-a","active":true,"v6_active":false,"dns_steered":true}"#;
    let zone = format!(
        r#"{{"magic_domain":"{ZONE}","resolver_bound":true,"os_steer_active":true,
             "upstream":"{PUBLIC}:53","answer_aaaa":true}}"#
    );
    (
        serde_json::from_str(exit).unwrap(),
        serde_json::from_str(&zone).unwrap(),
    )
}

/// While it is gone the status does not say that it stands, and it is measured
/// again at both turns.
#[test]
fn the_status_says_what_stands() {
    let slow = Times {
        settle: ms(700),
        ..FAST
    };
    alone_with("the_status_says_what_stands", slow, true, async || {
        assert_eq!(lost(), None, "nothing was written yet");
        let guard = steer(ZONE).await;
        exit(Some(ZONE)).await;
        std::thread::sleep(ms(300));
        let _ = guard.moved();
        // The two lines of `roomler status`, as the daemon answers it.
        let steered = || {
            let (exit, zone) = the_status();
            let (exit, zone) = as_they_stand(Some(exit), Some(zone));
            let (exit, zone) = (exit.unwrap(), zone.unwrap());
            assert_eq!(exit.dns_steered, zone.os_steer_lost.is_none());
            exit.dns_steered
        };
        for _ in 0..2 {
            assert!(steered());
            other("revert roomler0");
            assert!(!steered(), "at once");
            until("the loss is seen", SOON, is_seen);
            assert!(!steered());
            assert!(lost().is_some_and(|w| w.contains("took the DNS")));
            assert!(guard.moved() && !guard.moved(), "said once");
            until("it stands again", SOON, || lost().is_none());
            assert_eq!(on(DNS_IF_NAME), WITH_EXIT);
            assert!(guard.moved() && !guard.moved(), "said once");
        }
        drop(guard);
    });
}

/// What is written again is what is wanted at that moment. Each of these happens
/// between the loss and the write.
#[test]
fn what_was_let_go_meanwhile_is_not_written_again() {
    let slow = Times {
        settle: ms(400),
        ..FAST
    };
    let name = "what_was_let_go_meanwhile_is_not_written_again";
    alone_with(name, slow, true, async || {
        let lost = || {
            other("revert roomler0");
            until("the loss is seen", SOON, is_seen);
        };
        // The exit is let go, and the zone stays.
        let guard = steer(ZONE).await;
        exit(Some(ZONE)).await;
        lost();
        let from = lines();
        assert_eq!(unsteer_default_dns().await, Step::Done);
        until("the zone alone", SOON, stands(ZONE_ALONE));
        std::thread::sleep(ms(1000));
        assert_eq!(on(DNS_IF_NAME), ZONE_ALONE);
        let written = writes_since(from);
        assert!(!written.iter().any(|w| w.contains("~.")), "{written:?}");

        // MagicDNS is switched off, or the overlay ends.
        lost();
        let from = lines();
        drop(guard);
        std::thread::sleep(ms(1000));
        assert_eq!(on(DNS_IF_NAME), NOTHING);
        assert_eq!(writes_since(from), ["revert roomler0"]);

        // An exit with MagicDNS off is let go.
        exit(None).await;
        lost();
        let from = lines();
        assert_eq!(unsteer_default_dns().await, Step::Done);
        std::thread::sleep(ms(1000));
        assert_eq!(on(DNS_IF_NAME), NOTHING);
        assert_eq!(writes_since(from), ["revert roomler0"]);

        // The zone is another one, and the guard of the old one goes after the new
        // one was written: it takes nothing of the new one off.
        let old = steer(ZONE).await;
        lost();
        let from = lines();
        let new = steer(OTHER_ZONE).await;
        drop(old);
        std::thread::sleep(ms(1000));
        assert_eq!(on(DNS_IF_NAME), "100.64.0.9 | ~two.example");
        let written = writes_since(from);
        assert!(!written.iter().any(|w| w.contains(ZONE)), "{written:?}");
        drop(new);
        assert_eq!(on(DNS_IF_NAME), NOTHING);
    });
}

/// The interface goes, and somebody else makes one with its name: that one is never
/// written to, and nothing is taken off it. Our own next one is looked after.
#[test]
fn a_link_that_took_our_name_is_not_ours() {
    alone("a_link_that_took_our_name_is_not_ours", async || {
        let guard = steer(ZONE).await;
        exit(Some(ZONE)).await;
        sh("ip link del roomler0");
        until("its loss is seen", SOON, is_seen);
        assert!(lost().is_some_and(|w| w.contains("not there")));
        let from = lines();
        sh("ip link add roomler0 type dummy");
        other("dns roomler0 192.0.2.77");
        other("domain roomler0 ~corp.example");
        std::thread::sleep(ms(600));
        assert_eq!(unsteer_default_dns().await, Step::Done, "it went with ours");
        std::thread::sleep(ms(300));
        drop(guard);
        std::thread::sleep(ms(300));
        assert_eq!(writes_since(from), [""; 0]);
        assert_eq!(on(DNS_IF_NAME), "192.0.2.77 | ~corp.example");

        sh("ip link del roomler0");
        our_link();
        let guard = steer(ZONE).await;
        other("revert roomler0");
        until("ours again", SOON, stands(ZONE_ALONE));
        drop(guard);
    });
}

/// A stop of systemd-resolved is no loss: nothing asks it while it is away, which
/// would start it through the bus, and no try is used. Back with nothing kept, it
/// is told once; back with what it had, it is told nothing.
#[test]
fn a_restart_of_systemd_resolved_is_no_loss() {
    alone_with(
        "a_restart_of_systemd_resolved_is_no_loss",
        FAST,
        false,
        async || {
            let resolved = Runs::resolved();
            let _ours = resolver(ZONE);
            let guard = steer(ZONE).await;
            let settings = Path::new(super::SETTINGS);
            until("its look at ours", SOON, || lines() >= 4);

            drop(resolved);
            let from = lines();
            let resolved = Runs::resolved();
            std::thread::sleep(ms(600));
            assert_eq!(on(DNS_IF_NAME), ZONE_ALONE, "it kept them itself");
            assert_eq!(writes_since(from), [""; 0]);

            drop(resolved);
            std::fs::remove_dir_all(settings).unwrap();
            until("its absence is seen", SOON, is_seen);
            assert!(lost().unwrap().contains("does not answer"));
            let from = lines();
            // Past what five tries would take.
            std::thread::sleep(ms(2500));
            assert_eq!(lines(), from, "{}", asked_for());
            let resolved = Runs::resolved();
            until("ours again", SOON, stands(ZONE_ALONE));
            std::thread::sleep(ms(500));
            let at = index();
            let once = [
                format!("dns {at} 100.64.0.9"),
                format!("domain {at} ~one.example"),
            ];
            assert_eq!(writes_since(from), once);
            assert_eq!(lost(), None);
            drop(guard);
            drop(resolved);
        },
    );
}

/// Where systemd runs it, the kernel's list of the service's processes says whether it
/// does. Its socket is never asked: since systemd 258 a connection there starts it.
#[test]
fn a_service_is_never_asked_at_its_socket() {
    let name = "a_service_is_never_asked_at_its_socket";
    alone_with(name, FAST, false, async || {
        sh("mount -t tmpfs none /sys/fs/cgroup");
        sh(&format!("mkdir -p {} /run/systemd/resolve", super::SYSTEMD));
        let socket = std::os::unix::net::UnixListener::bind(super::SOCKET).unwrap();
        socket.set_nonblocking(true).unwrap();
        assert_eq!(Os.resolved(None), Resolved::NotSeen);

        let mut one = Command::new("sleep").arg("60").spawn().unwrap();
        for root in super::CGROUPS {
            let list = format!("{root}/{}", super::SERVICE);
            let list = Path::new(&list);
            std::fs::create_dir_all(list.parent().unwrap()).unwrap();
            std::fs::write(list, format!("{}\n", one.id())).unwrap();
            let Resolved::Runs(it) = Os.resolved(None) else {
                panic!("{root}: it runs");
            };
            assert_eq!(it.pid, one.id() as i32);
            std::fs::write(list, "").unwrap();
            assert_eq!(Os.resolved(None), Resolved::NotSeen, "{root}");
            // One that is known is asked for by its number alone.
            assert_eq!(Os.resolved(Some(it)), Resolved::Runs(it));
            let other = Process { began: 0, ..it };
            assert_eq!(Os.resolved(Some(other)), Resolved::NotSeen);
        }
        one.kill().unwrap();
        one.wait().unwrap();
        assert!(socket.accept().is_err(), "somebody came");
    });
}

/// Two programs that write against each other: ever more rarely, down to once a
/// `rest`. When the other one ends, ours stands within a `rest`, and after one of
/// standing a loss is a first one again.
#[test]
fn a_program_that_takes_it_away_each_time_wins_until_it_ends() {
    let name = "a_program_that_takes_it_away_each_time_wins_until_it_ends";
    alone(name, async || {
        let guard = steer(ZONE).await;
        let from = lines();
        let fights = AtomicBool::new(true);
        let writes = || {
            writes_since(from)
                .iter()
                .filter(|w| w.starts_with("domain"))
                .count()
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while fights.load(Ordering::SeqCst) {
                    if on(DNS_IF_NAME) != NOTHING {
                        other("revert roomler0");
                    }
                    std::thread::sleep(ms(5));
                }
            });
            // 100, 200, 400 and 800 ms between them, then 1.6 s, then a rest each time.
            until("the first five", Duration::from_secs(10), || writes() == 5);
            until("it is said", SOON, || {
                lost().is_some_and(|why| why.contains("each time"))
            });
            until("the sixth", SOON, || writes() == 6);
            std::thread::sleep(ms(2000));
            assert_eq!(writes(), 6, "{}", asked_for());
            until("one a rest later", SOON, || writes() == 7);
            std::thread::sleep(ms(2000));
            assert_eq!(writes(), 7, "{}", asked_for());
            fights.store(false, Ordering::SeqCst);
        });
        until("ours stands", SOON, stands(ZONE_ALONE));
        assert_eq!(writes(), 8);
        // It has not stood for a rest: the next one waits for the end of its own.
        other("revert roomler0");
        std::thread::sleep(ms(1500));
        assert_eq!(on(DNS_IF_NAME), NOTHING);
        until("ours stands", SOON, stands(ZONE_ALONE));
        std::thread::sleep(FAST.rest + ms(500));
        other("revert roomler0");
        let took = until("ours stands", SOON, stands(ZONE_ALONE));
        assert!(took < ms(1000), "a first one again: {took:?}");
        drop(guard);
    });
}

/// Another link is never written to, whatever happens on it, and what somebody adds
/// to ours is left there.
#[test]
fn nothing_that_is_not_ours_is_written() {
    alone("nothing_that_is_not_ours_is_written", async || {
        sh("ip link add nic9 type dummy");
        sh("ip link set nic9 up");
        other("dns nic9 192.0.2.7");
        other("domain nic9 ~corp.example");
        let guard = steer(ZONE).await;
        exit(Some(ZONE)).await;
        other("revert roomler0");
        until("ours again", SOON, stands(WITH_EXIT));
        assert_eq!(on("nic9"), "192.0.2.7 | ~corp.example");
        other("domain nic9 ~corp.example ~.");
        std::thread::sleep(ms(500));
        assert_eq!(on("nic9"), "192.0.2.7 | ~. ~corp.example");
        other("revert nic9");

        let added = "100.64.0.9 192.0.2.8 | ~. ~more.example ~one.example";
        let from = lines();
        other("dns roomler0 100.64.0.9 192.0.2.8");
        other("domain roomler0 ~one.example ~. ~more.example");
        std::thread::sleep(ms(500));
        assert_eq!(on(DNS_IF_NAME), added);
        assert_eq!(writes_since(from), [""; 0]);
        assert_eq!(lost(), None);
        assert_eq!(on("nic9"), NOTHING);
        drop(guard);
        assert!(
            !asked_for()
                .lines()
                .any(|l| !l.starts_with("cell ") && l.contains("nic9"))
        );
    });
}

/// The OS is not pointed at a resolver of ours that does not answer, and it is once
/// it does.
#[test]
fn a_resolver_that_does_not_answer_is_not_written() {
    let name = "a_resolver_that_does_not_answer_is_not_written";
    alone_with(name, FAST, false, async || {
        let _resolved = Runs::resolved();
        let guard = steer(ZONE).await;
        exit(Some(ZONE)).await;
        let from = lines();
        other("revert roomler0");
        std::thread::sleep(ms(1500));
        assert_eq!(on(DNS_IF_NAME), NOTHING);
        assert_eq!(writes_since(from), [""; 0]);
        assert!(is_seen());
        let _ours = resolver(ZONE);
        until("both parts again", SOON, stands(WITH_EXIT));
        drop(guard);
    });
}

/// A stop in the wait before a write, and one in the middle of a slow write: nothing
/// comes behind what the stop takes off.
#[test]
fn nothing_is_written_once_a_stop_has_begun() {
    let slow = Times {
        settle: ms(400),
        ..FAST
    };
    alone_with(
        "nothing_is_written_once_a_stop_has_begun",
        slow,
        true,
        async || {
            let guard = steer(ZONE).await;
            exit(Some(ZONE)).await;
            other("revert roomler0");
            until("the loss is seen", SOON, is_seen);
            let from = lines();
            note_stopping();
            std::thread::sleep(ms(1000));
            assert_eq!(writes_since(from), [""; 0]);
            // Nor by the runtime itself.
            assert_eq!(exit(Some(ZONE)).await, Step::Refused);
            assert_eq!(writes_since(from), [""; 0]);
            drop(guard);
            no_stop();

            for program in ["dns", "domain"] {
                let guard = steer(ZONE).await;
                exit(Some(ZONE)).await;
                other("revert roomler0");
                std::fs::write(format!("/run/slow-{program}"), "").unwrap();
                let from = lines();
                until("the slow program", SOON, || {
                    writes_since(from).iter().any(|w| w.starts_with(program))
                });
                let began = Instant::now();
                note_stopping();
                purge_exit_dns();
                drop(guard);
                let took = began.elapsed();
                assert!(took < ms(1000), "the stop took {took:?}");
                // Past the slow program's own end.
                std::thread::sleep(ms(3500));
                assert_eq!(on(DNS_IF_NAME), NOTHING, "{program}: {}", asked_for());
                std::fs::remove_file(format!("/run/slow-{program}")).unwrap();
                no_stop();
            }
        },
    );
}

/// `ROOMLERD_DNS_LINK_KEEP=0`: written once, as before, and the status says what stands.
#[test]
fn the_switch_leaves_it_at_the_first_write() {
    alone("the_switch_leaves_it_at_the_first_write", async || {
        let _restore = crate::env::test_env::Saved::cleared("DNS_LINK_KEEP");
        // SAFETY: the step runs one test at a time, and no other thread of this
        // one reads the environment now.
        unsafe { crate::env::test_env::set("DNS_LINK_KEEP", "0") };
        let guard = steer(ZONE).await;
        let from = lines();
        other("revert roomler0");
        std::thread::sleep(ms(1500));
        assert_eq!(on(DNS_IF_NAME), NOTHING);
        assert_eq!(writes_since(from), [""; 0]);
        assert!(lost().is_some_and(|w| w.contains("KEEP=0")));
        drop(guard); // and the thread that looks ends with it
    });
}

/// No systemd-resolved: the first write fails as before, and nothing is looked after.
#[test]
fn without_systemd_resolved_nothing_is_looked_after() {
    let name = "without_systemd_resolved_nothing_is_looked_after";
    alone_with(name, FAST, false, async || {
        let at = std::net::SocketAddrV4::new(OWN, 53);
        let guard = configure_os(at, ZONE, Some(DNS_IF_NAME)).await;
        let guard = guard.expect("no purge runs");
        assert!(!guard.active());
        assert_eq!(exit(Some(ZONE)).await, Step::Refused);
        let from = lines();
        std::thread::sleep(ms(500));
        assert_eq!(lines(), from);
        assert!(super::lock(&THEIRS.get().held).is_empty());
        drop(guard);
        assert_eq!(lines(), from);
    });
}
