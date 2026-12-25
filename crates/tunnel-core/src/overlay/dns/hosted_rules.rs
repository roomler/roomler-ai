// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5223 — the look at Windows' own store, against rules the cmdlets really
//! wrote. Microsoft's description of the store ([MS-GPNRPT]) names its keys and
//! a rule's namespaces, and says nothing of a comment.
//!
//! It changes the host's DNS rules for some seconds, so it runs on GitHub's own
//! runners alone, never on a developer's machine. Its namespaces are of
//! `.invalid`: no name anybody looks up goes to one of its rules, the one with
//! the catch-all's comment included.

use std::io::Write as _;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use super::ours::{EXIT_DNS_NRPT_TAG, Left};

const ZONE: &str = "zone-5223.invalid";

/// Past libtest's capture, so a green run's log says what was measured.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "stored DNS rules: {line}");
}

fn powershell(script: &str) -> String {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output()
        .expect("powershell runs");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && err.is_empty(), "{script}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn add(namespace: &str, comment: &str) {
    powershell(&format!(
        "Add-DnsClientNrptRule -Namespace '{namespace}' -NameServers '127.0.0.1' {comment}"
    ));
}

/// The namespaces of this test's rules, as the cmdlets see them.
fn stored() -> String {
    powershell(
        "@(Get-DnsClientNrptRule | ForEach-Object { $_.Namespace } | \
         Where-Object { $_ -like '*-5223.invalid' } | Sort-Object) -join ' '",
    )
}

/// A rule of the store with a comment no cmdlet writes: a number.
const ODD: &str =
    r"HKLM:\SYSTEM\CurrentControlSet\Services\Dnscache\Parameters\DnsPolicyConfig\roomler-5223";

/// Whatever the test left, also after a failure.
struct Clean;
impl Drop for Clean {
    fn drop(&mut self) {
        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "Remove-Item -Path '{ODD}' -ErrorAction SilentlyContinue; \
                     Get-DnsClientNrptRule | Where-Object {{ $_.Namespace -like '*-5223.invalid' }} | \
                     Remove-DnsClientNrptRule -Force"
                ),
            ])
            .status();
        super::handoff::store_entries(&[]);
    }
}

fn on_githubs_runner() -> bool {
    std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
}

/// Set for the process that plays the start before ([`the_start_before`]): the
/// folder its program leaves its marks in.
const START_BEFORE: &str = "ROOMLER_TEST_5236_START_BEFORE";
/// The zone both starts set.
const NEXT: &str = "next-5223.invalid";

/// #5236 — not a test of its own: the process of the start before, for the cell
/// below. It clears the zone's rules as a setup does first, with a program that
/// needs 12 s for it, and is ended while that runs.
#[tokio::test]
async fn the_start_before() {
    let Ok(marks) = std::env::var(START_BEFORE) else {
        return;
    };
    assert!(on_githubs_runner());
    let script = format!(
        "$null = New-Item -Path '{marks}\\begun'; Start-Sleep -Seconds 12; \
         Get-DnsClientNrptRule | Where-Object {{ $_.Namespace -eq '.{NEXT}' }} | \
         Remove-DnsClientNrptRule -Force -ErrorAction SilentlyContinue; \
         $null = New-Item -Path '{marks}\\ended'"
    );
    let args = ["powershell", "-NoProfile", "-Command", &script];
    super::run_cmd(args.map(String::from).into()).await;
}

async fn within_60s(what: &str, done: impl Fn() -> bool) {
    let from = Instant::now();
    while !done() {
        assert!(from.elapsed() < Duration::from_secs(60), "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// #5236 — a worker is killed while its program clears a zone's rules, and the
/// program ends 12 s later. The next start finds it on its record, and the rule
/// it sets for the zone stands after that. Returns how many programs were on
/// record and how many the start waits for, whether the rule stands, and how many
/// are on record at the end.
async fn a_slow_change_of_the_start_before() -> (usize, usize, bool, usize) {
    let marks = std::env::temp_dir().join(format!("roomler-5236-{}", std::process::id()));
    std::fs::create_dir_all(&marks).expect("a folder for the marks");
    let there = |mark: &str| marks.join(mark).exists();

    // In order: nothing on record, and a DNS change waits for nothing.
    let nothing = super::adopt_handed_over_purges();
    assert_eq!(
        (nothing, super::EXIT_DNS_PURGES.wait_idle()),
        (vec![], None)
    );

    let mut before = std::process::Command::new(std::env::current_exe().expect("this binary"))
        .args(["--exact", "overlay::dns::hosted_rules::the_start_before"])
        .env(START_BEFORE, &marks)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("the start before");
    within_60s("the slow program starts", || there("begun")).await;
    before.kill().expect("its worker is killed");
    let _ = before.wait();
    let recorded = super::handoff::live().len();

    let from = Instant::now();
    let adopted = super::adopt_handed_over_purges().len();
    let start_went_on = from.elapsed();
    assert!(start_went_on < Duration::from_secs(2), "{start_went_on:?}");
    let guard = super::configure_os(Ipv4Addr::LOCALHOST, NEXT, None).await;
    assert!(guard.active(), "the setup took");
    say(&format!(
        "the next start went on after {} us, its zone's rule was set after {} ms, with the \
         slow program of the start before {}",
        start_went_on.as_micros(),
        from.elapsed().as_millis(),
        if there("ended") { "ended" } else { "running" }
    ));
    within_60s("the slow program ends", || there("ended")).await;
    // Its last line is the mark, and then it ends.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let stands = stored().contains(NEXT);
    let left = super::handoff::live().len();
    say(&format!(
        "a killed start's change: on record {recorded}, waited for {adopted}, the next \
         start's rule stands: {stands}, on record at the end {left}"
    ));
    let _ = std::fs::remove_dir_all(&marks);
    drop(guard);
    (recorded, adopted, stands, left)
}

/// #5236 — two organisations change their zones at the same moment: neither
/// child takes the other's off the record. Returns how many of eight are on it.
fn on_record_after_eight_at_the_same_moment() -> usize {
    let mut children: Vec<_> = (0..8)
        .map(|_| {
            std::process::Command::new("ping")
                .args(["-n", "60", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("ping starts")
        })
        .collect();
    let at_once = std::sync::Barrier::new(children.len());
    std::thread::scope(|s| {
        for child in &children {
            s.spawn(|| {
                at_once.wait();
                super::handoff::record_change(child)
            });
        }
    });
    let recorded = super::handoff::live().len();
    for child in &mut children {
        let _ = child.kill();
        let _ = child.wait();
    }
    say(&format!(
        "eight children recorded at once: {recorded} on record"
    ));
    assert_eq!(super::handoff::live().len(), 0, "all of them have ended");
    recorded
}

#[tokio::test]
async fn a_rule_of_ours_is_known_and_another_programs_stays() {
    if !on_githubs_runner() {
        say("skipped: this test changes the host's DNS rules, so only GitHub's own runners run it");
        return;
    }
    let from = Instant::now();
    assert_eq!(super::exit_dns_left(), Left::Nothing, "a runner has none");
    say(&format!(
        "a look at none took {} us",
        from.elapsed().as_micros()
    ));
    let _clean = Clean;

    // Another program's: with no comment, with its own, and for our own zone.
    add(".plain-5223.invalid", "");
    add(".vpn-5223.invalid", "-Comment 'vpn'");
    let theirs = ".plain-5223.invalid .vpn-5223.invalid";
    assert_eq!(stored(), theirs);
    assert_eq!(super::exit_dns_left(), Left::Nothing);
    let from = Instant::now();
    super::purge_exit_dns();
    assert!(super::purge_exit_dns_before_exit(Duration::ZERO, true));
    assert!(super::purge_exit_dns_within(Duration::ZERO));
    let took = from.elapsed();
    say(&format!(
        "three purges with none of ours took {} us",
        took.as_micros()
    ));
    assert!(took < Duration::from_millis(500), "no powershell: {took:?}");

    // A zone's, by the daemon's own setup.
    let guard = super::configure_os(Ipv4Addr::LOCALHOST, ZONE, None).await;
    assert!(guard.active(), "the setup took");
    // As in a process that ends with no destructor.
    std::mem::forget(guard);
    add(&format!(".{ZONE}"), "-Comment 'vpn'");
    assert_eq!(super::exit_dns_left(), Left::Zones);
    let from = Instant::now();
    super::purge_exit_dns();
    say(&format!("a purge took {} ms", from.elapsed().as_millis()));
    assert_eq!(super::exit_dns_left(), Left::Nothing);
    assert_eq!(
        stored(),
        format!("{theirs} .{ZONE}"),
        "another program's rules stay, the one for our zone's namespace too"
    );

    // The exit node's comment, on a namespace nobody asks for.
    add(
        ".exit-5223.invalid",
        &format!("-Comment '{EXIT_DNS_NRPT_TAG}'"),
    );
    assert_eq!(super::exit_dns_left(), Left::CatchAll);
    assert!(super::purge_exit_dns_before_exit(
        Duration::from_secs(60),
        false
    ));
    assert_eq!(super::exit_dns_left(), Left::Nothing);
    assert_eq!(stored(), format!("{theirs} .{ZONE}"));

    // A form nobody wrote is a doubt, and a doubt runs the purge.
    powershell(&format!(
        "$null = New-Item -Path '{ODD}'; \
         $null = New-ItemProperty -Path '{ODD}' -Name Comment -PropertyType DWord -Value 1"
    ));
    let left = super::exit_dns_left();
    say(&format!("a comment that is a number: {left:?}"));
    assert!(matches!(left, Left::Unsure(_)), "{left:?}");
    powershell(&format!("Remove-Item -Path '{ODD}'"));

    let slow_change = a_slow_change_of_the_start_before().await;
    let at_once = on_record_after_eight_at_the_same_moment();
    assert_eq!((slow_change, at_once), ((1, 1, true, 0), 8));
    assert_eq!(stored(), format!("{theirs} .{ZONE}"));

    // The daemon stops with a zone set. Its setup clears by namespace, so the
    // rule another program had for it is gone.
    let guard = super::configure_os(Ipv4Addr::LOCALHOST, ZONE, None).await;
    assert!(guard.active(), "the setup took");
    let with_zone = format!("{theirs} .{ZONE}");
    assert_eq!(super::exit_dns_left(), Left::Zones);
    assert_eq!(stored(), with_zone);
    // Never undone in this process. No other test of this binary changes a DNS
    // rule or waits for a purge through the daemon's own statics.
    super::note_stopping();
    let from = Instant::now();
    drop(guard);
    let late = super::configure_os(Ipv4Addr::LOCALHOST, "late-5223.invalid", None).await;
    let took = from.elapsed();
    say(&format!(
        "a zone's end and a setup after the stop took {} us",
        took.as_micros()
    ));
    assert!(!late.active(), "no setup begins after the stop");
    assert_eq!(super::exit_dns_left(), Left::Zones, "left to the purge");
    assert_eq!(stored(), with_zone, "neither changed a rule");
    assert!(took < Duration::from_millis(500), "no powershell: {took:?}");

    // The exit's purge is on the next start's record for as long as it runs.
    // The record is below HKLM\SOFTWARE, which a runner's administrator, the one
    // who may add a rule at all, can write.
    let recorded = || super::handoff::live().len();
    assert_eq!(recorded(), 0, "every purge before this one has ended");
    let purge = std::thread::spawn(super::purge_exit_dns);
    let mut seen = 0;
    while seen == 0 && !purge.is_finished() {
        seen = recorded();
        std::thread::sleep(Duration::from_millis(1));
    }
    purge.join().expect("the purge ends");
    say(&format!("purges on record while one ran: {seen}"));
    assert_eq!(seen, 1, "the running purge is on record");
    assert_eq!(recorded(), 0, "it has ended");
    assert_eq!(super::exit_dns_left(), Left::Nothing);
    assert_eq!(stored(), theirs, "the zone's rule went, the others stay");
}
