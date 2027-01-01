// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — which record of the last install keeps a worker that has just started
//! from installing again at once, and for how long.

use super::super::{RECORD_FILE, SERVICE_SETTLE_BUDGET, write_outcome_at};
use super::*;
use crate::daemon_error::leaves_for_an_install;
use crate::supervision::Supervision;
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
        // Whoever's install runs now says nothing of one that is over.
        let holds = |written| holds(&outcome, written, NOW, COOLDOWN, || true);
        assert_eq!(holds(NOW - 10), held, "{status:?}");
        assert!(!holds(NOW - 300), "{status:?}");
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
        let held_now = holds(&outcome, written, NOW, COOLDOWN, || true);
        assert_eq!(held_now, held, "{written}");
    }
}

/// The rollback can start the old service while the installer still runs, past
/// the marker's 300 s: an install that is still watched holds as well, from its
/// start, for 25 min whatever runs. Past them, where a watcher can still be at work on
/// a slow one (#5196), it holds only while an install runs: a record whose watcher died
/// does not keep a worker from its first check for hours.
#[test]
fn an_install_still_at_work_holds_by_its_age_and_then_while_one_runs() {
    let by_age = 25 * 60;
    for (started, held, held_while_one_runs) in [
        (NOW - 360, true, true),
        (NOW - (by_age - 1), true, true),
        (NOW - by_age, false, true),
        (NOW - WATCHER_LIFETIME.as_secs(), false, true),
        (NOW + 299, true, true),
        (NOW + 300, false, false),
        (0, false, true),
        (u64::MAX, false, false),
    ] {
        let outcome = record(InstallStatus::InProgress, started, None);
        let holds = |one_runs| holds(&outcome, started, NOW, COOLDOWN, || one_runs);
        assert_eq!(holds(false), held, "{started}");
        assert_eq!(holds(true), held_while_one_runs, "{started}");
    }
    // Its last write, such as a wedge's retry, does not make it start later.
    let outcome = record(InstallStatus::InProgress, NOW - by_age, None);
    assert!(!holds(&outcome, NOW - 1, NOW, COOLDOWN, || false));
    // By its age alone: nothing else is asked.
    let outcome = record(InstallStatus::InProgress, NOW - 360, None);
    let not_asked = || panic!("asked");
    assert!(holds(&outcome, NOW, NOW, COOLDOWN, not_asked));
}

/// The first check of a worker goes by both, over the record on disk.
#[test]
fn the_first_check_asks_whether_an_install_runs() {
    let dir = tempfile::tempdir().unwrap();
    let old = record(InstallStatus::InProgress, NOW - 3_600, None);
    let records = [on_disk(dir.path(), &old, NOW - 3_600)];
    let held = |one_runs| first_check_held_by(false, &records, NOW, COOLDOWN, || one_runs);
    assert!(held(true).is_some());
    assert_eq!(held(false), None, "its watcher died");
}

/// #5379 — an install of ours is at work while its record has no verdict and Windows
/// Installer runs one, however long ago it began: a lid can have been closed meanwhile.
#[test]
fn an_administrator_finds_the_record_of_the_services_install() {
    let local = Path::new("/a person/AppData/Local");
    let logs = local.join("x").join("logs");
    let profile = Path::new("/the service");
    let found = services_record(Some(logs.clone()), Some(local.into()), profile);
    let expected = profile.join("AppData/Local/x/logs").join(RECORD_FILE);
    assert_eq!(found, Some(expected.clone()));
    let own = logs.join(RECORD_FILE);
    let both = with_another(vec![own.clone()], found.clone());
    assert_eq!(both, [own, expected.clone()]);
    // The service's own process has it already.
    assert_eq!(with_another(vec![expected.clone()], found), [expected]);
    // Logs that lie elsewhere name no folder of another account.
    let elsewhere = services_record(Some("/elsewhere".into()), Some(local.into()), profile);
    assert_eq!(elsewhere, None);
    assert_eq!(services_record(None, Some(local.into()), profile), None);
}

#[test]
fn an_install_of_ours_is_at_work_while_it_has_no_verdict_and_one_runs() {
    use InstallStatus::*;
    let at = |outcome: &InstallOutcome, one_runs: bool| {
        let dir = tempfile::tempdir().unwrap();
        let records = [on_disk(dir.path(), outcome, NOW - 60)];
        our_install_by(|| one_runs, &records)
    };
    for began_unix in [NOW - 60, NOW - 700, NOW - 30_000] {
        let outcome = record(InProgress, began_unix, None);
        let ours = OurInstall {
            version: "0.4.300".to_string(),
            began_unix,
        };
        assert_eq!(at(&outcome, true), Some(ours), "{began_unix}");
        assert_eq!(at(&outcome, false), None, "its watcher died");
    }
    for status in [
        SucceededVerified,
        SucceededUnverified,
        InstallerFailed,
        Timeout,
        WatcherStopped,
    ] {
        let outcome = record(status, NOW - 700, Some(NOW - 60));
        assert_eq!(at(&outcome, true), None, "another's: {:?}", outcome.status);
    }
    assert_eq!(our_install_by(|| true, &[]), None, "no record");
}

/// Somebody writes the record, and that is the watcher.
#[cfg(windows)]
#[test]
fn a_record_in_use_says_that_an_install_is_at_work() {
    use roomler_node_core::no_wait::test_support::{Holder, Kind, done_beside};
    for kind in Kind::STOP_A_READ {
        let dir = tempfile::tempdir().unwrap();
        let outcome = record(InstallStatus::InProgress, NOW - 700, None);
        let path = on_disk(dir.path(), &outcome, NOW - 60);
        let holder = Holder::of(&path, kind);
        let said = done_beside(Some(&holder), Duration::from_secs(3), move || {
            our_install_by(|| true, &[path])
        });
        let ours = said.unwrap_or_else(|| panic!("{kind:?}: waited for the other program"));
        assert_eq!(ours, Some(OurInstall::default()), "{kind:?}");
    }
}

/// What a person is told: of which release, since when, and why nothing else starts.
#[test]
fn a_person_is_told_what_is_being_installed() {
    let ours = OurInstall {
        version: "0.4.300".to_string(),
        began_unix: STARTED,
    };
    let said = ours.sentence();
    assert!(
        said.starts_with("0.4.300 is being installed on this device, since 2027-01-15T08:00:00Z."),
        "{said}"
    );
    assert!(said.contains("nothing else is started"), "{said}");
    assert!(!said.ends_with('.'), "who shows it ends it: {said}");
    for not_known in [
        OurInstall::default(),
        OurInstall {
            version: "0.4.300".to_string(),
            began_unix: u64::MAX,
        },
    ] {
        let said = not_known.sentence();
        assert!(said.starts_with("an update is being installed"), "{said}");
    }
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
    let held = || first_check_held_by(false, &records, NOW, COOLDOWN, || false);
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
    let over =
        |recent, records: &[PathBuf]| first_check_held_by(recent, records, NOW, COOLDOWN, || false);
    let held = |recent| over(recent, std::slice::from_ref(&path));
    assert_eq!(over(false, &[]), None);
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
            first_check_held_by(false, &[path], NOW, COOLDOWN, || false)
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
    assert!(first_check_held_by(false, &[path], unix_now(), COOLDOWN, || false).is_some());
}

/// #5362 — a record of an update whose watcher began at `started_unix`, with the
/// installer's exit code where the watcher read one.
fn ended(
    status: InstallStatus,
    code: Option<i32>,
    started_unix: u64,
    finished_unix: u64,
) -> InstallOutcome {
    InstallOutcome {
        installer_exit_code: code,
        ..record(status, started_unix, Some(finished_unix))
    }
}

/// #5362 — whether the per-user task's daemon stays that starts at [`NOW`] while
/// Windows Installer runs an install, less than ten minutes after an update was marked
/// at `marked_unix`. The marker and the record are files.
fn stays(marked_unix: u64, outcome: Option<&InstallOutcome>) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("update-attempt");
    std::fs::write(&marker, "now\n").unwrap();
    written_at(&marker, marked_unix);
    let records: Vec<PathBuf> = outcome
        .map(|outcome| on_disk(dir.path(), outcome, NOW - 1))
        .into_iter()
        .collect();
    !leaves_for_an_install(
        Supervision::WindowsTask,
        || true,
        || true,
        || last_update_by(&marker, &records, NOW).failed,
    )
}

/// #5362 — another program's install runs, so our update ended at once (1618), and
/// that install runs on. The daemon that is started then stays, also where the
/// installer was gone before anyone could read its code. The updater marks the update
/// right before its installer starts, and the watcher begins after that, in the same
/// second or a later one.
#[test]
fn beside_another_programs_install_the_daemon_stays() {
    use InstallStatus::InstallerFailed;
    for code in [Some(1618), None, Some(1602), Some(1603)] {
        let over = ended(InstallerFailed, code, NOW - 8, NOW - 5);
        for marked in [NOW - 8, NOW - 9, NOW - 30] {
            assert!(stays(marked, Some(&over)), "{code:?} {marked}");
        }
        let at_once = ended(InstallerFailed, code, NOW, NOW);
        assert!(stays(NOW, Some(&at_once)), "{code:?}");
    }
}

/// #5362 — our own install is at work, or nothing says that it is over: a watcher
/// that waits, also for its retry after a wedge, one that gave up on an installer that
/// may still run, one that was stopped. An update that went through leaves too, as
/// before: the new task starts the daemon.
#[test]
fn while_our_own_install_can_run_the_daemon_leaves() {
    use InstallStatus::*;
    let at_work = record(InProgress, NOW - 8, None);
    assert!(!stays(NOW - 9, Some(&at_work)));
    for status in [
        InProgress,
        Timeout,
        WatcherStopped,
        SucceededVerified,
        SucceededUnverified,
    ] {
        for code in [None, Some(0), Some(1603), Some(1618)] {
            let outcome = ended(status.clone(), code, NOW - 8, NOW - 5);
            assert!(!stays(NOW - 9, Some(&outcome)), "{status:?} {code:?}");
        }
    }
}

/// #5362 — two updates within ten minutes. The first one failed and left its record;
/// the second is marked and has no verdict. The marker is not of the update in the
/// record then, whatever its release, and the daemon leaves. So it does once the
/// second one's watcher has begun its own record, until that says how it ended.
#[test]
fn an_update_begun_since_is_not_over_because_the_one_before_failed() {
    use InstallStatus::InstallerFailed;
    for code in [Some(1618), None, Some(1602), Some(1603)] {
        let first = ended(InstallerFailed, code, NOW - 300, NOW - 290);
        assert!(stays(NOW - 301, Some(&first)), "{code:?}");
        for marked in [NOW - 289, NOW - 20, NOW] {
            assert!(!stays(marked, Some(&first)), "{code:?} {marked}");
        }
        let begun = record(InstallStatus::InProgress, NOW - 19, None);
        assert!(!stays(NOW - 20, Some(&begun)));
        let second = ended(InstallerFailed, code, NOW - 19, NOW - 2);
        assert!(stays(NOW - 20, Some(&second)), "{code:?}");
    }
}

/// #5362 — a marker written while the update in the record was at work. At 1603 our
/// package had begun, and its own stop step can have written it. At any other end it did not run, or
/// nobody knows, so an install by hand can have.
#[test]
fn a_marker_newer_than_the_watcher_is_ours_only_if_our_package_ran() {
    use InstallStatus::InstallerFailed;
    let over = |code| ended(InstallerFailed, code, NOW - 60, NOW - 10);
    for marked in [NOW - 59, NOW - 30, NOW - 10] {
        assert!(stays(marked, Some(&over(Some(1603)))), "{marked}");
        for code in [Some(1618), Some(1602), None] {
            assert!(!stays(marked, Some(&over(code))), "{code:?} {marked}");
        }
    }
    assert!(!stays(NOW - 9, Some(&over(Some(1603)))));
}

/// #5362 — no record, or one that does not read, says nothing of our install, and so
/// does a time ahead of the one it should come before.
#[test]
fn a_record_that_says_nothing_lets_the_daemon_leave() {
    use InstallStatus::InstallerFailed;
    assert!(!stays(NOW - 9, None));
    for code in [Some(1618), Some(1603)] {
        let ahead = ended(InstallerFailed, code, NOW - 8, NOW + 1);
        assert!(!stays(NOW - 9, Some(&ahead)), "{code:?}");
        let set_back = ended(InstallerFailed, code, NOW + 50, NOW - 5);
        assert!(!stays(NOW + 49, Some(&set_back)), "{code:?}");
        let over = ended(InstallerFailed, code, NOW - 8, NOW - 5);
        assert!(!stays(NOW + 1, Some(&over)), "{code:?}");
        let no_end = InstallOutcome {
            finished_unix: None,
            ..over
        };
        assert!(!stays(NOW - 9, Some(&no_end)), "{code:?}");
    }

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("update-attempt");
    let over = ended(InstallerFailed, Some(1618), NOW - 8, NOW - 5);
    let records = [on_disk(dir.path(), &over, NOW - 1)];
    let failed = || last_update_by(&marker, &records, NOW).failed;
    assert!(!failed(), "no marker");
    std::fs::write(&marker, "now\n").unwrap();
    written_at(&marker, NOW - 9);
    assert!(failed());
    std::fs::write(&records[0], "{ \"status\": \"InstallerFailed\"").unwrap();
    assert!(!failed(), "half written");
}

/// #5362 — the record written last speaks here as well. Both places are the account's
/// own (`a_record_is_looked_for_in_the_profile_too_and_each_dir_once`).
#[test]
fn the_record_written_last_says_how_our_update_ended() {
    let (own, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let marker = own.path().join("update-attempt");
    std::fs::write(&marker, "now\n").unwrap();
    written_at(&marker, NOW - 9);
    let over = ended(InstallStatus::InstallerFailed, Some(1618), NOW - 8, NOW - 5);
    let at_work = record(InstallStatus::InProgress, NOW - 8, None);
    let records = [
        on_disk(own.path(), &over, NOW - 5),
        on_disk(profile.path(), &at_work, NOW - 3),
    ];
    assert!(!last_update_by(&marker, &records, NOW).failed);
    written_at(&records[0], NOW - 2);
    assert!(last_update_by(&marker, &records, NOW).failed);
}

/// #5378 — a daemon that leaves says what the record held: it is the one read that
/// decided. Times are the log's, in UTC.
#[test]
fn what_the_record_held_is_said_in_words() {
    use InstallStatus::*;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("update-attempt");
    std::fs::write(&marker, "now\n").unwrap();
    let said = |marked: u64, outcome: &InstallOutcome| {
        written_at(&marker, marked);
        let record = on_disk(dir.path(), outcome, NOW - 1);
        let last = last_update_by(&marker, &[record], NOW);
        (last.failed, last.held)
    };
    // NOW is 2027-01-16T11:46:40Z.
    let begun = "agent-v0.4.300, begun 2027-01-16T11:46:32Z";

    let at_work = record(InProgress, NOW - 8, None);
    let held = format!("InProgress for {begun}");
    assert_eq!(said(NOW - 8, &at_work), (false, held.clone()));
    // Its own package's stop step writes the marker again, so this is no sign of another.
    let marked = "; an update attempt was marked at 2027-01-16T11:46:33Z, after it began: by \
                  its package's own stop step, or by another update";
    assert_eq!(said(NOW - 7, &at_work), (false, format!("{held}{marked}")));

    // Another one's install (1618): the same marker decides, and is named.
    let over = ended(InstallerFailed, Some(1618), NOW - 8, NOW - 5);
    let held =
        format!("InstallerFailed for {begun}, ended 2027-01-16T11:46:35Z with exit code 1618");
    assert_eq!(said(NOW - 8, &over), (true, held.clone()));
    assert_eq!(said(NOW - 7, &over), (false, format!("{held}{marked}")));
    let newer = "; an update attempt of 2027-01-16T11:46:36Z is newer than it";
    assert_eq!(said(NOW - 4, &over), (false, format!("{held}{newer}")));

    // After a 1603 our own package can have written it again, up to the end. Past that
    // it is another update's.
    let rolled_back = ended(InstallerFailed, Some(1603), NOW - 8, NOW - 5);
    let held =
        format!("InstallerFailed for {begun}, ended 2027-01-16T11:46:35Z with exit code 1603");
    assert_eq!(said(NOW - 8, &rolled_back), (true, held.clone()));
    assert_eq!(
        said(NOW - 7, &rolled_back),
        (true, format!("{held}{marked}"))
    );
    assert_eq!(
        said(NOW - 4, &rolled_back),
        (false, format!("{held}{newer}"))
    );

    // A year no calendar has.
    let set_wrong = record(InProgress, u64::MAX, None);
    let held = "InProgress for agent-v0.4.300, begun second 18446744073709551615";
    assert_eq!(said(NOW - 8, &set_wrong), (false, held.to_string()));
}

/// #5378 — no record, and one that does not read, are said as such.
#[test]
fn a_record_that_is_not_there_or_does_not_read_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("update-attempt");
    let path = dir.path().join("last-install.json");
    let last = |records: &[PathBuf]| last_update_by(&marker, records, NOW);
    let none = last(&[]);
    assert!(!none.failed && none.held == "none", "{none:?}");

    std::fs::write(&path, "{ \"status\": \"InstallerFailed\"").unwrap();
    let no_marker = last(std::slice::from_ref(&path));
    assert!(!no_marker.failed, "{no_marker:?}");
    assert!(no_marker.held.starts_with("not read ("), "{no_marker:?}");
    std::fs::write(&marker, "now\n").unwrap();
    let half = last(std::slice::from_ref(&path));
    assert!(!half.failed, "{half:?}");
    assert!(half.held.starts_with("not read ("), "{half:?}");
}

/// #5362 — a daemon that stays does not begin the same update again: its first check is
/// the timer's, by the marker, and past that by the record, which the watcher writes
/// right before it starts a daemon. So is that of a daemon which takes its place, for
/// the cooldown.
#[test]
fn the_daemon_that_stays_leaves_its_first_check_to_the_timer() {
    let dir = tempfile::tempdir().unwrap();
    // An installer that failed only after minutes: its marker holds no check any more.
    let marked = NOW - 401;
    let over = ended(
        InstallStatus::InstallerFailed,
        Some(1603),
        NOW - 400,
        NOW - 1,
    );
    assert!(stays(marked, Some(&over)));
    assert!(NOW - marked > COOLDOWN.as_secs());
    let records = [on_disk(dir.path(), &over, NOW - 1)];
    for later in [0, 30, 90, 150, 298] {
        let held = first_check_held_by(false, &records, NOW + later, COOLDOWN, || false);
        assert!(held.is_some(), "{later} s later");
    }
}

/// The first settle follows the verdict's write, the last one the verb's answer:
/// a service that one of them starts comes up within the cooldown of it. The two
/// children's budgets are held to the same by the compiler, beside them
/// (`missing_service`).
#[test]
fn a_service_settle_is_shorter_than_the_cooldown() {
    assert!(SERVICE_SETTLE_BUDGET < COOLDOWN);
}

/// #5196 — a stop that an install makes long after the update's marker: the record of
/// that install says it can be one, for as long as its watcher can be at work, and for
/// a while after its verdict, when it can restart the service. The marker alone says no
/// by then, and an ephemeral device deletes itself (`updater::should_self_unenroll`).
#[test]
fn a_stop_during_a_long_install_is_not_taken_for_a_persons() {
    let may_beside = |one_runs: bool, outcome: &InstallOutcome, written: u64, now: u64| {
        let dir = tempfile::tempdir().unwrap();
        let paths = [on_disk(dir.path(), outcome, written)];
        an_install_may_stop_by(&paths, now, COOLDOWN, || one_runs)
    };
    let may = |outcome: &InstallOutcome, written, now| may_beside(false, outcome, written, now);
    let window = crate::updater::UPDATE_STOP_WINDOW.as_secs();
    let life = WATCHER_LIFETIME.as_secs();
    let lately = COOLDOWN.as_secs();
    let at_work = record(InstallStatus::InProgress, STARTED, None);
    assert!(may(&at_work, STARTED, STARTED + window + 1));
    assert!(may(&at_work, STARTED, STARTED + life - 1));
    assert!(
        !may(&at_work, STARTED, STARTED + life),
        "nobody is at work on it"
    );
    // A lid was closed in the middle of it, for hours: the watcher did not count them,
    // and it is at work.
    for now in [STARTED + life, STARTED + 9 * life] {
        assert!(may_beside(true, &at_work, STARTED, now), "{now}");
    }
    // A clock that was set back.
    assert!(may(&at_work, STARTED, STARTED - 60));
    for status in [
        InstallStatus::SucceededVerified,
        InstallStatus::SucceededUnverified,
        InstallStatus::InstallerFailed,
        InstallStatus::Timeout,
    ] {
        let over = record(status.clone(), STARTED, Some(NOW));
        assert!(may(&over, NOW + 60, NOW + 60 + lately - 1), "{status:?}");
        assert!(!may(&over, NOW + 60, NOW + 60 + lately), "{status:?}");
        // An install that runs then is another program's.
        let beside = may_beside(true, &over, NOW + 60, NOW + 60 + lately);
        assert!(!beside, "{status:?}");
    }
    let settled = record(InstallStatus::WatcherStopped, STARTED, Some(NOW));
    assert!(!may(&settled, NOW, NOW + 1));
    assert!(!may_beside(true, &settled, NOW, NOW + 1));
    let none = an_install_may_stop_by(&[], NOW, COOLDOWN, || true);
    assert!(!none, "no record");
}
