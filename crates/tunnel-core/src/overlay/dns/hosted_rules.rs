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
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use super::ours::{EXIT_DNS_NRPT_TAG, Left};
use crate::start::Step;

const ZONE: &str = "zone-5223.invalid";
/// The resolver a rule of this suite names.
const AT_LOCALHOST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53);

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
const STORED: &str = "@(Get-DnsClientNrptRule | ForEach-Object { $_.Namespace } | \
     Where-Object { $_ -like '*-5223.invalid' } | Sort-Object) -join ' '";

fn stored() -> String {
    powershell(STORED)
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
/// folder its programs leave their marks in.
const START_BEFORE: &str = "ROOMLER_TEST_5236_START_BEFORE";
/// The zone both starts set.
const NEXT: &str = "next-5223.invalid";
/// What the start before still adds with the exit node's comment.
const LATE: &str = "added-5223.invalid";

/// #5236 — not a test of its own: the process of the start before, for the cell
/// below. Two DNS changes run in it, and it is ended while they do. The one clears
/// the zone's rules, as a setup does first, and needs 12 s for it. The other adds a
/// rule with the exit node's comment, after 15 s.
#[tokio::test]
async fn the_start_before() {
    let Ok(marks) = std::env::var(START_BEFORE) else {
        return;
    };
    assert!(on_githubs_runner());
    let clear = format!(
        "Get-DnsClientNrptRule | Where-Object {{ $_.Namespace -eq '.{NEXT}' }} | \
         Remove-DnsClientNrptRule -Force -ErrorAction SilentlyContinue"
    );
    tokio::join!(late(&marks, "clear", 12, &clear), adds_late(&marks));
}

/// A DNS change of the daemon's whose program needs `secs` for it. It leaves a mark
/// as it begins and one as it ends.
async fn late(marks: &str, name: &str, secs: u32, change: &str) {
    let script = format!(
        "$null = New-Item -Path '{marks}\\{name}-begun'; Start-Sleep -Seconds {secs}; \
         {change}; $null = New-Item -Path '{marks}\\{name}-ended'"
    );
    let args = ["powershell", "-NoProfile", "-Command", &script];
    super::run_cmd(args.map(String::from).into()).await;
}

async fn adds_late(marks: &str) {
    let add = format!(
        "Add-DnsClientNrptRule -Namespace '.{LATE}' -NameServers '127.0.0.1' \
         -Comment '{EXIT_DNS_NRPT_TAG}'"
    );
    late(marks, "add", 15, &add).await;
}

/// Set for the process that plays a daemon with no start behind it
/// ([`a_daemon_that_stops`]): [`AMID_ITS_CHANGE`] or [`AMID_ITS_WAIT`].
const STOPS: &str = "ROOMLER_TEST_5236_STOPS";
const AMID_ITS_CHANGE: &str = "amid its change";
const AMID_ITS_WAIT: &str = "amid its wait";

/// #5236 — not a test of its own: a daemon that stops, for the cell below. A DNS
/// change of its own still runs then, or it still waits for those of the start before.
#[tokio::test]
async fn a_daemon_that_stops() {
    let (Ok(amid), Ok(marks)) = (std::env::var(STOPS), std::env::var(START_BEFORE)) else {
        return;
    };
    assert!(on_githubs_runner());
    let there = |mark: &str| std::path::Path::new(&marks).join(mark).exists();
    if amid == AMID_ITS_CHANGE {
        let marks = marks.clone();
        tokio::spawn(async move { adds_late(&marks).await });
        within_60s("its change starts", || there("add-begun")).await;
    } else {
        assert_eq!(super::adopt_handed_over_purges().len(), 2);
        assert!(super::purge_exit_dns_within(Duration::ZERO));
    }
    // What an exit that nothing replaces does for the DNS rules: the stop says so
    // first, and the exit's purge once more.
    super::note_stopping();
    super::note_stopping();
    super::purge_exit_dns();
    std::process::exit(0);
}

async fn within_60s(what: &str, done: impl Fn() -> bool) {
    let from = Instant::now();
    while !done() {
        assert!(from.elapsed() < Duration::from_secs(60), "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the start after a killed one met ([`the_start_after`]).
#[derive(Debug, PartialEq)]
struct Met {
    /// The programs of the start before that are on its record.
    on_record: usize,
    /// Those its DNS changes wait for.
    waits_for: usize,
    /// Those a stop within that wait hands to the start after it.
    still_on_record: usize,
    /// The rules stored as its first DNS change begins.
    first_change_finds: String,
    /// The rules stored once every program of the start before has ended.
    stored: String,
    on_record_at_the_end: usize,
    /// The program that a zone's end runs, while it runs.
    zones_end_on_record: usize,
}

/// This test binary once more, as the daemon that `test` plays.
fn daemon(test: &str, marks: &std::path::Path) -> std::process::Command {
    let mut daemon = std::process::Command::new(std::env::current_exe().expect("this binary"));
    daemon
        .args(["--exact", &format!("overlay::dns::hosted_rules::{test}")])
        .env(START_BEFORE, marks)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    daemon
}

/// The start before ([`the_start_before`]), killed while its programs run.
async fn killed_amid_its_changes(marks: &std::path::Path) {
    let mut before = daemon("the_start_before", marks)
        .spawn()
        .expect("the start before");
    within_60s("the slow programs start", || {
        ["clear-begun", "add-begun"].map(|m| marks.join(m).exists()) == [true, true]
    })
    .await;
    before.kill().expect("their worker is killed");
    let _ = before.wait();
}

/// #5236 — a worker is killed while two of its DNS changes run. The next start
/// looks at the stored rules, finds none of ours, and sets its zone. The program
/// that clears the zone late leaves that rule alone, and the rule that the other
/// one adds late is gone before the first DNS change of this start.
async fn the_start_after() -> Met {
    let marks = std::env::temp_dir().join(format!("roomler-5236-{}", std::process::id()));
    std::fs::create_dir_all(&marks).expect("a folder for the marks");
    let there = |mark: &str| marks.join(mark).exists();

    // In order: nothing on record, and a DNS change waits for nothing.
    let nothing = super::adopt_handed_over_purges();
    assert_eq!((nothing, super::changes_wait()), (vec![], false));

    killed_amid_its_changes(&marks).await;
    let both_ended = || there("clear-ended") && there("add-ended");
    let on_record = super::handoff::live().len();

    // As a start does: the record first, then its own look and purge.
    let from = Instant::now();
    let waits_for = super::adopt_handed_over_purges().len();
    let still_on_record = super::handoff::live().len();
    assert_eq!(super::exit_dns_left(), Left::Nothing, "it looks too early");
    assert!(super::purge_exit_dns_within(Duration::ZERO));
    let went_on = from.elapsed();
    assert!(went_on < Duration::from_secs(2), "{went_on:?}");

    let first = marks.join("first");
    let list = format!(
        "{STORED} | Set-Content -Path '{}'",
        first.to_str().expect("a path in UTF-8")
    );
    let args = ["powershell", "-NoProfile", "-Command", &list].map(String::from);
    let beside = super::run_cmd(args.clone().into()).await;
    assert_eq!(beside, Step::NotStarted, "not beside the slow programs");
    super::changes_go_on().await;
    assert_eq!(super::run_cmd(args.into()).await, Step::Done);
    let waited = from.elapsed();
    let first_change_finds = std::fs::read_to_string(&first).expect("its list");
    let guard = super::configure_os(AT_LOCALHOST, NEXT, None, false).await;
    let guard = guard.expect("nothing is in flight");
    assert!(guard.active(), "the setup took");
    say(&format!(
        "the next start went on after {} us, its first DNS change had run after {} ms, with \
         the slow programs of the start before {}",
        went_on.as_micros(),
        waited.as_millis(),
        if both_ended() { "ended" } else { "running" }
    ));
    within_60s("the slow programs end", both_ended).await;
    // Their last line is the mark, and then they end.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (stored, on_record_at_the_end) = (stored(), super::handoff::live().len());
    let met = Met {
        on_record,
        waits_for,
        still_on_record,
        first_change_finds: first_change_finds.trim().to_string(),
        stored,
        on_record_at_the_end,
        zones_end_on_record: on_record_during(|| drop(guard)),
    };
    say(&format!("the start after a killed one: {met:?}"));
    let _ = std::fs::remove_dir_all(&marks);
    met
}

/// What a stop left that no start follows ([`nothing_follows`]).
#[derive(Debug, PartialEq)]
struct Behind {
    /// Whether the exit waited for the program that adds a rule late.
    exit_waited: bool,
    /// The programs on the record once the daemon has gone.
    on_record: usize,
    /// The rules stored once all of them have ended.
    stored: String,
}

/// #5236 — a daemon stops while the program of a DNS change runs, one of its own or
/// one of the start before, and no start comes to look again. That program adds a
/// rule with the exit node's comment after the exit's own look and purge.
async fn nothing_follows(amid: &str) -> Behind {
    let marks = std::env::temp_dir().join(format!("roomler-5236-stop-{}", std::process::id()));
    std::fs::create_dir_all(&marks).expect("a folder for the marks");
    if amid == AMID_ITS_WAIT {
        killed_amid_its_changes(&marks).await;
    }
    let from = Instant::now();
    let left = daemon("a_daemon_that_stops", &marks)
        .env(STOPS, amid)
        .stderr(std::process::Stdio::inherit())
        .status()
        .expect("the daemon");
    assert!(left.success(), "{amid}: {left}");
    let took = from.elapsed();
    let ended = || marks.join("add-ended").exists();
    let (exit_waited, on_record) = (ended(), super::handoff::live().len());
    within_60s("the slow program ends", ended).await;
    within_60s("every program on record ends", || {
        super::handoff::live().is_empty()
    })
    .await;
    let behind = Behind {
        exit_waited,
        on_record,
        stored: stored(),
    };
    say(&format!(
        "a stop {amid}, its daemon there for {} ms in all: {behind:?}",
        took.as_millis()
    ));
    let _ = std::fs::remove_dir_all(&marks);
    // What this one left is not the next one's: a start with that rule stored purges it.
    powershell(&format!(
        "Get-DnsClientNrptRule | Where-Object {{ $_.Namespace -eq '.{LATE}' }} | \
         Remove-DnsClientNrptRule -Force"
    ));
    behind
}

/// How many programs are on the next start's record while `change` runs. None may
/// be there before it.
fn on_record_during(change: impl FnOnce() + Send) -> usize {
    let recorded = || super::handoff::live().len();
    assert_eq!(recorded(), 0, "every program before this one has ended");
    let mut seen = 0;
    std::thread::scope(|s| {
        let change = s.spawn(change);
        while seen == 0 && !change.is_finished() {
            seen = recorded();
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    assert_eq!(recorded(), 0, "it has ended");
    seen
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
    let guard = super::configure_os(AT_LOCALHOST, ZONE, None, false).await;
    let guard = guard.expect("nothing is in flight");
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

    let with_zone = format!("{theirs} .{ZONE}");
    let met = the_start_after().await;
    assert_eq!(
        met,
        Met {
            on_record: 2,
            waits_for: 2,
            still_on_record: 2,
            first_change_finds: with_zone.clone(),
            stored: format!(".{NEXT} {with_zone}"),
            on_record_at_the_end: 0,
            zones_end_on_record: 1,
        }
    );
    assert_eq!(on_record_after_eight_at_the_same_moment(), 8);
    assert_eq!(stored(), with_zone);

    // On record are the slow programs, and the purge that comes behind them.
    let behind = [
        nothing_follows(AMID_ITS_CHANGE).await,
        nothing_follows(AMID_ITS_WAIT).await,
    ];
    let nothing_of_ours = |on_record| Behind {
        exit_waited: false,
        on_record,
        stored: with_zone.clone(),
    };
    assert_eq!(behind, [2, 3].map(nothing_of_ours));

    // The daemon stops with a zone set. Its setup clears by namespace, so the
    // rule another program had for it is gone.
    let guard = super::configure_os(AT_LOCALHOST, ZONE, None, false).await;
    let guard = guard.expect("nothing is in flight");
    assert!(guard.active(), "the setup took");
    assert_eq!(super::exit_dns_left(), Left::Zones);
    assert_eq!(stored(), with_zone);
    // Never undone in this process. No other test of this binary changes a DNS
    // rule or waits for a purge through the daemon's own statics.
    super::note_stopping();
    let from = Instant::now();
    drop(guard);
    let late = super::configure_os(AT_LOCALHOST, "late-5223.invalid", None, false).await;
    let took = from.elapsed();
    say(&format!(
        "a zone's end and a setup after the stop took {} us",
        took.as_micros()
    ));
    let late = late.expect("refused, not put off");
    assert!(!late.active(), "no setup begins after the stop");
    assert_eq!(super::exit_dns_left(), Left::Zones, "left to the purge");
    assert_eq!(stored(), with_zone, "neither changed a rule");
    assert!(took < Duration::from_millis(500), "no powershell: {took:?}");

    // The exit's purge is on the next start's record for as long as it runs.
    // The record is below HKLM\SOFTWARE, which a runner's administrator, the one
    // who may add a rule at all, can write.
    let seen = on_record_during(super::purge_exit_dns);
    say(&format!("purges on record while one ran: {seen}"));
    assert_eq!(seen, 1, "the running purge is on record");
    assert_eq!(super::exit_dns_left(), Left::Nothing);
    assert_eq!(stored(), theirs, "the zone's rule went, the others stay");
}
