// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — which record of the last install keeps a worker that has just started
//! from installing again at once, and for how long.

use super::super::{SERVICE_SETTLE_BUDGET, write_outcome_at};
use super::*;
use crate::updater::STARTUP_UPDATE_COOLDOWN as COOLDOWN;
use std::time::{SystemTime, UNIX_EPOCH};

/// The watcher starts, in unix seconds.
const STARTED: u64 = 1_800_000_000;
const NOW: u64 = STARTED + 100_000;

/// A record of an install the watcher watched from `started_unix`.
fn record(status: InstallStatus, started_unix: u64, finished_unix: Option<u64>) -> InstallOutcome {
    InstallOutcome {
        installer_pid: 1,
        installer_path: r"C:\staging\roomlerd.msi".to_string(),
        expected_version: "agent-v0.4.300".to_string(),
        started_unix,
        finished_unix,
        installer_exit_code: None,
        new_binary_path: None,
        new_binary_version: None,
        status,
        note: String::new(),
        daemon: None,
        watcher: None,
        missing_service: None,
    }
}

fn failed(finished_unix: u64) -> InstallOutcome {
    record(InstallStatus::InstallerFailed, STARTED, Some(finished_unix))
}

/// `outcome` in `dir`, last written at `written_unix`.
fn on_disk(dir: &Path, outcome: &InstallOutcome, written_unix: u64) -> PathBuf {
    let path = dir.join("last-install.json");
    write_outcome_at(&path, outcome).unwrap();
    written_at(&path, written_unix);
    path
}

fn written_at(path: &Path, unix: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(unix))
        .unwrap();
}

/// An install that did not go through holds the first check for the cooldown
/// after its record was last written; one that did, or that nobody saw the end
/// of, does not.
#[test]
fn only_a_failed_install_holds_the_first_check() {
    use InstallStatus::*;
    for (status, held) in [
        (InstallerFailed, true),
        (Timeout, true),
        (SucceededVerified, false),
        (SucceededUnverified, false),
        (WatcherStopped, false),
    ] {
        let outcome = record(status, NOW - 400, Some(NOW - 30));
        let status = &outcome.status;
        assert_eq!(holds(&outcome, NOW - 10, NOW, COOLDOWN), held, "{status:?}");
        assert!(!holds(&outcome, NOW - 300, NOW, COOLDOWN), "{status:?}");
    }
}

/// The hold ends by itself, and a record from the future (the clock was set
/// back) holds only while it is ahead by less than the cooldown.
#[test]
fn a_failed_install_holds_for_the_cooldown_and_no_longer() {
    let outcome = failed(NOW - 1);
    for (written, held) in [
        (NOW - 299, true),
        (NOW - 300, false),
        (NOW, true),
        (NOW + 299, true),
        (NOW + 300, false),
        (NOW + 1_000_000, false),
        (0, false),
        (u64::MAX, false),
    ] {
        assert_eq!(holds(&outcome, written, NOW, COOLDOWN), held, "{written}");
    }
}

/// The rollback can start the old service while the installer still runs, past
/// the marker's 300 s: an install that is still watched holds as well, from its
/// start, for as long as a watcher can be at work on it.
#[test]
fn an_install_still_at_work_holds_for_the_watchers_lifetime() {
    let life = WATCHER_LIFETIME.as_secs();
    for (started, held) in [
        (NOW - 360, true),
        (NOW - (life - 1), true),
        (NOW - life, false),
        (NOW + 299, true),
        (NOW + 300, false),
        (0, false),
        (u64::MAX, false),
    ] {
        let outcome = record(InstallStatus::InProgress, started, None);
        assert_eq!(holds(&outcome, started, NOW, COOLDOWN), held, "{started}");
    }
    // Its last write, such as a wedge's retry, does not make it start later.
    let outcome = record(InstallStatus::InProgress, NOW - life, None);
    assert!(!holds(&outcome, NOW - 1, NOW, COOLDOWN));
}

/// The record on disk: the one written last speaks, wherever it is. A
/// SystemContext worker logs to `service-logs`, and its watcher writes the record
/// into the account's profile.
#[test]
fn the_record_written_last_decides() {
    let (own, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let went_through = record(InstallStatus::SucceededVerified, STARTED, Some(NOW - 900));
    let records = [
        on_disk(own.path(), &went_through, NOW - 900),
        on_disk(profile.path(), &failed(NOW - 300), NOW - 60),
    ];
    let held = || first_check_held_by(false, &records, NOW, COOLDOWN);
    assert!(held().is_some());

    written_at(&records[0], NOW - 10);
    assert_eq!(held(), None, "a later install went through");
}

/// No record, or one that does not read: the check goes on, as it did before
/// there was a record to ask.
#[test]
fn without_a_record_that_reads_the_check_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-install.json");
    let held = |recent| first_check_held_by(recent, std::slice::from_ref(&path), NOW, COOLDOWN);
    assert_eq!(first_check_held_by(false, &[], NOW, COOLDOWN), None);
    assert_eq!(held(false), None, "missing");

    std::fs::write(&path, "{ \"status\": \"Installer").unwrap();
    written_at(&path, NOW - 1);
    assert_eq!(held(false), None, "unreadable");

    // The marker holds either way, with its own word.
    assert_eq!(held(true), Some("recent-install cooldown"));
    on_disk(dir.path(), &failed(NOW - 2), NOW - 1);
    assert_eq!(held(true), Some("recent-install cooldown"));
    assert!(held(false).is_some_and(|why| why != "recent-install cooldown"));
}

/// A record that another program has open is not waited for. It is not "no
/// record" either: the first check waits as after a failed install.
#[cfg(windows)]
#[test]
fn a_record_in_use_holds_the_first_check() {
    use roomler_node_core::no_wait::test_support::{Holder, Kind, done_beside};
    for kind in Kind::STOP_A_READ {
        let dir = tempfile::tempdir().unwrap();
        let went_through = record(InstallStatus::SucceededVerified, STARTED, Some(NOW - 900));
        let path = on_disk(dir.path(), &went_through, NOW - 900);
        let holder = Holder::of(&path, kind);
        let said = done_beside(Some(&holder), Duration::from_secs(3), move || {
            first_check_held_by(false, &[path], NOW, COOLDOWN)
        });
        let why = said.unwrap_or_else(|| panic!("{kind:?}: waited for the other program"));
        assert!(
            why.is_some_and(|why| why.contains("open")),
            "{kind:?}: {why:?}"
        );
    }
}

/// The real clock and a record this process wrote just now.
#[test]
fn a_record_written_now_reads_as_now() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-install.json");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_outcome_at(&path, &failed(now - 5_000)).unwrap();
    assert!(last_written(&path).unwrap().abs_diff(now) < 60);
    assert!(first_check_held_by(false, &[path], unix_now(), COOLDOWN).is_some());
}

/// The first settle follows the verdict's write, the last one the verb's answer:
/// a service that one of them starts comes up within the cooldown of it. The two
/// children's budgets are held to the same by the compiler, beside them
/// (`missing_service`).
#[test]
fn a_service_settle_is_shorter_than_the_cooldown() {
    assert!(SERVICE_SETTLE_BUDGET < COOLDOWN);
}
