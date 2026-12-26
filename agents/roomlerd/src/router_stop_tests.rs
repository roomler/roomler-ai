// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5050 — a stop undoes what a Windows router turned on, even one its host
//! cuts short: the WinNAT instance, and IPv4 forwarding on the adapters.
//!
//! On a real host, because only Windows can say it. It changes the host's
//! network for some seconds, so it runs on GitHub's own runners alone, never
//! on a developer's machine.
//!
//! The worker is a child process, as under the service host: it serves a
//! route, hears the stop, lets its runtime go within the budget, and is ended
//! there. The parent then reads the host.

use std::io::{Read as _, Write as _};
use std::time::{Duration, Instant};

use tunnel_core::overlay::host_ledger::HostLedger;
use tunnel_core::overlay::nat;

/// Set in the child: it is the worker, and this says where its host ends it.
const WORKER: &str = "ROOMLERD_TEST_ROUTER_STOP_WORKER";
/// At the end of the runtime's budget.
const AT_THE_BUDGET: &str = "at-the-budget";
/// While the revert's PowerShell is still at work.
const AMID_THE_REVERT: &str = "amid-the-revert";
/// How long that one goes on once it was told to stop: longer than the revert
/// takes to start its PowerShell, and shorter than a PowerShell takes to load.
const REVERT_BEGUN: Duration = Duration::from_millis(500);
/// One of these tests at a time: there is one host.
pub(crate) static HOST: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// How long the overlay's task spends on its MagicDNS revert before it drops
/// its router. Past the runtime's budget, as on the laptop the issue was read
/// on (3.5 s for a device in two orgs).
const DNS_REVERT: Duration = Duration::from_secs(5);
/// How long the parent waits for the host to be as it was. The revert is
/// PowerShell, on a busy runner.
const UNDONE_WITHIN: Duration = Duration::from_secs(45);

/// What a router changes on this host: our WinNAT instances, and the
/// interfaces that forward IPv4 now and after a restart of Windows.
fn host_state() -> String {
    let script = "$n = @(Get-NetNat -ErrorAction SilentlyContinue | \
           Where-Object { $_.Name -like 'roomler-overlay*' } | ForEach-Object { $_.Name } | Sort-Object); \
         $a = @(Get-NetIPInterface -AddressFamily IPv4 -PolicyStore ActiveStore | \
           Where-Object { $_.Forwarding -eq 'Enabled' } | ForEach-Object { $_.ifIndex } | Sort-Object); \
         $p = @(Get-NetIPInterface -AddressFamily IPv4 -PolicyStore PersistentStore \
             -ErrorAction SilentlyContinue | \
           Where-Object { $_.Forwarding -eq 'Enabled' } | ForEach-Object { $_.ifIndex } | Sort-Object); \
         'nat=[' + ($n -join ',') + '] forwarding=[' + ($a -join ',') + \
           '] after a restart=[' + ($p -join ',') + ']'";
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output()
        .expect("powershell runs");
    let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        state.starts_with("nat=["),
        "the host's state reads: {state:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    state
}

/// Past libtest's capture, so a green run's log says what was measured.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "router stop: {line}");
}

struct MagicDnsRevert;
impl Drop for MagicDnsRevert {
    fn drop(&mut self) {
        std::thread::sleep(DNS_REVERT);
    }
}

/// The worker: a router up in the overlay's task, then the daemon's stop, up to
/// the end of the runtime's budget. The process ends there, as the service
/// host's terminate ends it: nothing after that point can undo anything. Told
/// `amid`, it ends sooner, as a worker does whose revert outlasts its host's 8 s.
fn worker(amid: bool) -> ! {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let (up, is_up) = std::sync::mpsc::channel();
    rt.spawn(async move {
        // In the overlay task's order: the router is made first and dropped last.
        let (_router, outcome) = nat::enable(
            "Loopback Pseudo-Interface 1",
            &["100.127.250.0/24".to_string()],
            &["0.0.0.0/0".to_string()],
        )
        .await;
        let _dns = MagicDnsRevert;
        let _ = up.send(format!("{:?}", outcome.v4));
        std::future::pending::<()>().await;
    });
    let outcome = is_up.recv().expect("the router's setup ends");
    println!("worker: setup {outcome}");
    println!("worker: serving {}", host_state());
    assert!(!HostLedger::load().is_empty(), "the ledger has the router");
    crate::note_stopping();
    if amid {
        std::thread::sleep(REVERT_BEGUN);
        std::process::exit(0);
    }
    let took = crate::runtime_exit::shut_down(rt, crate::runtime_exit::SHUTDOWN_BUDGET);
    println!("worker: runtime let go in {} ms", took.as_millis());
    std::process::exit(0);
}

#[test]
fn a_stop_cut_at_the_runtimes_budget_still_undoes_the_router() {
    stops_and_leaves_nothing(
        "a_stop_cut_at_the_runtimes_budget_still_undoes_the_router",
        AT_THE_BUDGET,
    );
}

/// The worker was the one that cleared the ledger, so where its host ended it
/// before the revert did, the host was clean and the record was not. The next
/// start then undid a router that was gone, and an administrator who had turned
/// forwarding on since lost it.
#[test]
fn a_stop_cut_amid_the_revert_leaves_no_record_either() {
    stops_and_leaves_nothing(
        "a_stop_cut_amid_the_revert_leaves_no_record_either",
        AMID_THE_REVERT,
    );
}

/// `test` run as a worker that its host ends `where_cut`: the host is then as
/// it was before, and the ledger holds nothing of the router.
fn stops_and_leaves_nothing(test: &str, where_cut: &str) {
    if let Some(cut) = std::env::var_os(WORKER) {
        worker(cut == AMID_THE_REVERT);
    }
    if std::env::var_os("GITHUB_ACTIONS").is_none()
        || std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none()
    {
        eprintln!(
            "skipped: it changes the host's network, so only GitHub's elevated runner runs it"
        );
        return;
    }
    let _host = HOST.lock().unwrap_or_else(|e| e.into_inner());
    let before = host_state();
    let (_, module) = module_path!().split_once("::").expect("a module path");
    // Its output goes to a file: a child of the worker's that outlives it would
    // hold a pipe open, and the wait would be for that child.
    let mut log = tempfile::NamedTempFile::new().unwrap();
    let sink = log.reopen().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("{module}::{test}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(WORKER, where_cut)
        .stdout(sink.try_clone().unwrap())
        .stderr(sink)
        .status()
        .unwrap();
    let ended = Instant::now();
    let mut said = String::new();
    log.read_to_string(&mut said).unwrap();
    assert!(status.success(), "the worker ran: {status} {said}");
    let serving = said
        .lines()
        .find_map(|l| l.split_once("worker: serving "))
        .map(|(_, s)| s.trim().to_string())
        .unwrap_or_else(|| panic!("the worker served: {said}"));
    say(&format!("the worker ends {where_cut}"));
    say(&format!("before  {before}"));
    say(&format!("serving {serving}"));
    assert_ne!(serving, before, "the router changed the host: {said}");
    let mut now = host_state();
    let mut record = HostLedger::load();
    while (now != before || !record.is_empty()) && ended.elapsed() < UNDONE_WITHIN {
        std::thread::sleep(Duration::from_millis(500));
        now = host_state();
        record = HostLedger::load();
    }
    say(&format!(
        "after   {now} nat={:?} forwarding={:?} in the ledger, read {} ms after the worker's end",
        record.nat,
        record.forwarding,
        ended.elapsed().as_millis()
    ));
    assert_eq!(
        now,
        before,
        "{} s after the stop the host still has what the router turned on (it was {serving})\n{said}",
        UNDONE_WITHIN.as_secs()
    );
    assert!(
        record.is_empty(),
        "{} s after the stop the ledger still holds the router: {record:?}\n{said}",
        UNDONE_WITHIN.as_secs()
    );
}
