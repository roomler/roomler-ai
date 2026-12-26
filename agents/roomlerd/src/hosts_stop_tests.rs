// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5247 — a daemon that ends leaves no block of ours in the hosts file, however it
//! ends.
//!
//! On the real hosts file, through the exit's own functions, so it runs on GitHub's
//! runners alone, never on a developer's machine. The daemon is a child process: the
//! ladders are in a task of its runtime, as the overlay's are, and nobody tells them
//! that the daemon ends.

use std::io::Write as _;
use std::time::Duration;

use tunnel_core::overlay::dns_probe::{Outcome, Reading};
use tunnel_core::overlay::hosts::{Ladder, hosts_path};

/// Set in the child: it is the daemon, and this says how it ends.
const DAEMON: &str = "ROOMLERD_TEST_HOSTS_STOP";
/// No end: a start with the switch off, which takes out what a test found left.
const SWEEP: &str = "sweep";
/// The organisations that it serves.
const DOMAINS: [&str; 2] = ["one.example", "two.example"];
/// How long a process that leaves without its runtime's end is still there. Its
/// ladders have some passes in that time.
const LINGERS: Duration = Duration::from_millis(300);

/// Past the harness, which keeps what a test that passes prints.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "hosts file: {line}");
}

fn blocks(bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let ours = DOMAINS.map(|d| format!(" alpha.{d}"));
    text.lines()
        .filter(|l| ours.iter().any(|name| l.ends_with(name.as_str())))
        .count()
}

/// The overlay's part: a ladder for each organisation, each on the hosts rung, with
/// an address that changes at every tick.
async fn ladders(up: std::sync::mpsc::Sender<bool>) {
    let mut ladders = DOMAINS.map(|d| Ladder::new(d.into(), true));
    let unanswered = Reading {
        seq: 1,
        outcome: Outcome::Unanswered,
        ..Reading::default()
    };
    for n in (1..=200u8).cycle() {
        let names = std::collections::HashMap::from([("alpha".into(), [100, 64, 0, n].into())]);
        let names = std::sync::Arc::new(tokio::sync::RwLock::new(names));
        for ladder in &mut ladders {
            ladder.tick(&unanswered, &names, false);
        }
        let _ = up.send(ladders.iter().all(Ladder::is_active));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn daemon(end: &str) -> ! {
    if end == SWEEP {
        drop(Ladder::new(DOMAINS[0].into(), false));
        std::process::exit(0);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let (up, is_up) = std::sync::mpsc::channel();
    rt.spawn(ladders(up));
    assert!(is_up.recv().expect("a first tick"), "both are on the rung");
    println!(
        "daemon: {} blocks",
        blocks(&std::fs::read(hosts_path()).unwrap())
    );
    match end {
        // As `app::main`: the stop, the runtime let go, the purges.
        "stop" | "restart" => {
            crate::note_stopping();
            crate::runtime_exit::leaves(true, end == "stop");
            crate::runtime_exit::shut_down(rt, crate::runtime_exit::SHUTDOWN_BUDGET);
            crate::purge_exit_routes_after_daemon();
        }
        // As `signaling` does for a device that was removed, and the watchdogs: the
        // runtime still runs.
        "removed" => {
            crate::purge_exit_routes();
            std::thread::sleep(LINGERS);
        }
        "watchdog" => {
            crate::purge_exit_routes_before_restart();
            std::thread::sleep(LINGERS);
        }
        _ => unreachable!("{end}"),
    }
    println!("daemon: ends");
    std::process::exit(0);
}

/// `test` once more as a daemon that ends like this: the hosts file is then as it was.
fn ends_and_leaves_nothing(test: &str, end: &str) {
    if let Ok(end) = std::env::var(DAEMON) {
        daemon(&end);
    }
    if std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted") {
        say("skipped: it writes the machine's hosts file, so only GitHub's runner runs it");
        return;
    }
    #[cfg(windows)]
    let _host = crate::router_stop_tests::HOST
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    #[cfg(not(windows))]
    let _host = {
        static HOST: std::sync::Mutex<()> = std::sync::Mutex::new(());
        HOST.lock().unwrap_or_else(|e| e.into_inner())
    };
    let before = std::fs::read(hosts_path()).unwrap();
    let said = run(test, end);
    let after = std::fs::read(hosts_path()).unwrap();
    let left = blocks(&after);
    say(&format!("{end}: {left} blocks left"));
    if left > 0 {
        run(test, SWEEP);
    }
    assert!(said.contains("daemon: 2 blocks"), "{said}");
    assert!(said.contains("daemon: ends"), "{said}");
    assert_eq!(
        String::from_utf8_lossy(&after),
        String::from_utf8_lossy(&before),
        "{end}: {said}"
    );
}

/// The child, to its end, and what it said. On Linux as root.
fn run(test: &str, end: &str) -> String {
    let (_, module) = module_path!().split_once("::").expect("a module path");
    let program = std::env::current_exe().unwrap();
    let args = [
        &format!("{module}::{test}"),
        "--exact",
        "--nocapture",
        "--test-threads=1",
    ];
    let hosts = std::fs::OpenOptions::new().write(true).open(hosts_path());
    let as_it_is = cfg!(windows) || hosts.is_ok();
    let mut child = if as_it_is {
        std::process::Command::new(&program)
    } else {
        let mut sudo = std::process::Command::new("sudo");
        sudo.args(["-n", "env", &format!("{DAEMON}={end}")])
            .arg(&program);
        sudo
    };
    // To a file: a program that the exit starts may outlive the daemon, and would
    // hold a pipe open.
    let log = tempfile::NamedTempFile::new().unwrap();
    let sink = log.reopen().unwrap();
    let status = child
        .args(args)
        .env(DAEMON, end)
        .stdout(sink.try_clone().unwrap())
        .stderr(sink)
        .status()
        .unwrap();
    let said = std::fs::read_to_string(log.path()).unwrap();
    assert!(status.success(), "{status} {said}");
    said
}

#[test]
fn a_stop_leaves_no_block() {
    ends_and_leaves_nothing("a_stop_leaves_no_block", "stop");
}

#[test]
fn a_requested_restart_leaves_no_block() {
    ends_and_leaves_nothing("a_requested_restart_leaves_no_block", "restart");
}

#[test]
fn a_removed_device_leaves_no_block() {
    ends_and_leaves_nothing("a_removed_device_leaves_no_block", "removed");
}

#[test]
fn a_watchdogs_exit_leaves_no_block() {
    ends_and_leaves_nothing("a_watchdogs_exit_leaves_no_block", "watchdog");
}
