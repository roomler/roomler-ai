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
        super::handoff::keep(&[]);
    }
}

#[tokio::test]
async fn a_rule_of_ours_is_known_and_another_programs_stays() {
    if std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted") {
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
