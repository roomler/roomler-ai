// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5125, #3346 — the held release: its rules, and its record on a disk.

use super::*;

const N: &str = "0.4.255";
const N1: &str = "agent-v0.4.256";
const N2: &str = "agent-v0.4.257";

fn failure(version: &'static str, started_unix: u64) -> Failure<'static> {
    Failure {
        version,
        running: N,
        started_unix,
        why: "installer exited with 1603",
    }
}

/// The records after `n` counted failures of N+1, each a try of its own.
fn failed_times(n: u64) -> Vec<Record> {
    (1..=n).fold(Vec::new(), |before, i| {
        after_failure(&before, &failure(N1, i * 100)).expect("counted")
    })
}

/// The records after this device left `version` in a crash loop at `now`.
fn left(before: &[Record], version: &str, now: u64) -> Vec<Record> {
    after_leaving(before, version, Cause::RolledBack, "3 crashes", now).expect("a version")
}

/// What `records` say of each release: its version and its counted tries.
fn known(records: &[Record]) -> Vec<(&str, u32)> {
    records
        .iter()
        .map(|r| (r.version.as_str(), r.tries))
        .collect()
}

thread_local! {
    /// What happens on this thread at each refusal that [`with_pauses`] tries again after.
    static AT_A_REFUSAL: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// [`with_pauses`] was refused, and will try again.
pub(super) fn refused() {
    AT_A_REFUSAL.with(|there| {
        if let Some(there) = there.borrow_mut().as_mut() {
            there();
        }
    });
}

/// Do `act`, with `each` at every refusal in it: a scanner that lets go, in the test's own
/// time and not by a clock.
fn at_a_refusal<T>(each: impl FnMut() + 'static, act: impl FnOnce() -> T) -> T {
    AT_A_REFUSAL.with(|there| *there.borrow_mut() = Some(Box::new(each)));
    let done = act();
    AT_A_REFUSAL.with(|there| *there.borrow_mut() = None);
    done
}

/// The device's own story: N+1 fails twice, is left alone, and N+2 installs.
#[test]
fn a_release_that_failed_twice_is_held_and_the_next_one_is_not() {
    let once = failed_times(1);
    assert!(
        held(&once, N1, N).is_none(),
        "one failure is a count, not a hold"
    );

    let records = failed_times(2);
    let record = held(&records, N1, N).expect("two failures hold it");
    assert_eq!((record.version.as_str(), record.tries), ("0.4.256", 2));
    assert_eq!((record.since_unix, record.last_try_unix), (100, 200));
    let said = record.sentence();
    assert!(
        said.contains("0.4.256 is held back") && said.contains("failed 2 times"),
        "{said}"
    );
    assert!(
        said.contains("run `roomlerd self-update --retry-held` on this device"),
        "the way out that works here: {said}"
    );
    // It is said on devices that do not update themselves too.
    assert!(
        said.contains("A newer release is not") && !said.contains("by itself"),
        "{said}"
    );
    assert!(held(&records, N2, N).is_none(), "a newer release installs");
    // Its install went through: the record goes. So does it for the held one itself,
    // which a pinned push installed or a person put there.
    assert!(over(&records[0], N2));
    assert!(over(&records[0], "0.4.256"));
    assert!(!over(&records[0], N), "the older release says nothing");
}

/// One try is counted once, whoever reports it again.
#[test]
fn one_try_counts_once() {
    let once = failed_times(1);
    assert_eq!(after_failure(&once, &failure(N1, 100)), None);
    let twice = after_failure(&once, &failure(N1, 101)).expect("another try");
    assert_eq!(known(&twice), [("0.4.256", 2)]);
}

/// A rollback's or a downgrade's own installer that fails is no word on the release
/// that is running, nor on an older one.
#[test]
fn only_a_release_newer_than_the_running_one_counts() {
    for version in ["agent-v0.4.255", "agent-v0.4.254", "not-a-version"] {
        assert_eq!(after_failure(&[], &failure(version, 100)), None);
    }
    let held_one = failed_times(2);
    assert_eq!(
        after_failure(&held_one, &failure("agent-v0.4.254", 900)),
        None
    );
}

/// N+2 is held back, by two failures or by a rollback. An admin names N+1 as a way out
/// and it fails too: that is a count of N+1's own, and N+2 is not tried again.
#[test]
fn a_failure_of_another_release_leaves_the_hold() {
    let twice = [100, 200].iter().fold(Vec::new(), |before, at| {
        after_failure(&before, &failure(N2, *at)).expect("counted")
    });
    for held_n2 in [twice, left(&[], N2, 200)] {
        let after = after_failure(&held_n2, &failure(N1, 300)).expect("counted");
        assert_eq!(held(&after, N2, N), Some(&held_n2[0]), "as it was");
        assert!(held(&after, N1, N).is_none(), "one failure is a count");
        assert_eq!(known(&after)[1], ("0.4.256", 1), "newest first");
        let after = after_failure(&after, &failure(N1, 400)).expect("counted");
        assert!(held(&after, N1, N).is_some() && held(&after, N2, N).is_some());
    }
}

/// N+1 is held back. N+2 comes out, fails here once and is pulled again, so N+1 is the
/// newest once more: it is held still, with none of its tries back.
#[test]
fn a_newer_release_that_failed_once_and_was_pulled_gives_no_try_back() {
    let after = after_failure(&failed_times(2), &failure(N2, 300)).expect("counted");
    assert!(held(&after, N2, N).is_none(), "N+2 has a try left");
    assert!(held(&after, N1, N).is_some(), "N+1 has none");
}

/// A device on N+1 that holds N+2 back crash-loops in its turn. Both are held then, and
/// a rollback whose installer does not start takes back its own entry alone.
#[test]
fn a_rollback_from_another_release_leaves_the_hold() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    store.rolled_back(N2, "3 crashes");
    store.rolled_back("0.4.256", "3 crashes");
    assert!(held(&store.records(), N2, N).is_some());
    assert!(held(&store.records(), N1, N).is_some());

    store.did_not_leave("0.4.256");
    assert_eq!(known(&store.records()), [("0.4.257", 0)]);
    assert!(held(&store.records(), N2, "0.4.256").is_some());
    store.did_not_leave(N2);
    assert!(store.records().is_empty() && !dir.path().join(FILE).exists());
}

/// What is installed or runs ends the records at or below it, and none above it: a pin
/// that puts N+1 in says nothing about N+2.
#[test]
fn an_install_ends_the_records_up_to_its_release() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let fill = || {
        for version in ["agent-v0.4.258", N1, N2] {
            store.rolled_back(version, "3 crashes");
        }
        assert_eq!(
            known(&store.records()),
            [("0.4.258", 0), ("0.4.257", 0), ("0.4.256", 0)]
        );
    };
    fill();
    store.done_with(N2, "installed");
    assert_eq!(known(&store.records()), [("0.4.258", 0)]);
    fill();
    store.done_with("agent-v0.4.259", "installed");
    assert!(store.records().is_empty());
}

/// The file remembers the newest releases, and always the one that just failed: with
/// every newer one pulled, it is offered again at the next check. Nothing it can hold
/// makes it too long to be read back.
#[test]
fn the_file_keeps_the_newest_few() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let most: u64 = KEPT as u64;
    let long = "\u{1}".repeat(5000);
    let fails = |release: u64, at: u64| {
        store.failed(&Failure {
            version: &format!("agent-v0.4.{release}"),
            running: N,
            started_unix: at,
            why: &long,
        });
    };
    for release in 1000..1000 + most + 1 {
        fails(release, release);
        fails(release, release + 1);
    }
    let kept =
        |records: &[Record]| -> Vec<String> { records.iter().map(|r| r.version.clone()).collect() };
    let newest: Vec<String> = (1001..1001 + most)
        .rev()
        .map(|r| format!("0.4.{r}"))
        .collect();
    assert_eq!(kept(&store.records()), newest, "the oldest gave way");
    assert!(store.records().iter().all(Record::holds));

    fails(300, 5000);
    fails(300, 5001);
    let records = store.records();
    assert_eq!(records.len(), KEPT);
    assert!(
        held(&records, "agent-v0.4.300", N).is_some(),
        "just written"
    );
    assert!(held(&records, "agent-v0.4.1001", N).is_none());
    assert!(held(&records, "agent-v0.4.1002", N).is_some());
}

/// #3346 — a rollback from N+1 holds it at once, and a failed pin on it changes
/// neither that nor what it says.
#[test]
fn a_rollback_holds_at_once() {
    let records = left(&[], "0.4.256", 500);
    let record = held(&records, N1, N).expect("held at once");
    assert_eq!((&record.cause, record.tries), (&Cause::RolledBack, 0));
    assert_eq!(record.since_unix, 500);
    assert!(
        record.sentence().contains("crash-looped here"),
        "{}",
        record.sentence()
    );
    let pinned = after_failure(&records, &failure(N1, 900)).expect("counted");
    assert_eq!((&pinned[0].cause, pinned[0].tries), (&Cause::RolledBack, 1));
    assert!(held(&pinned, N1, N).is_some());
    // The failure before it is no obstacle.
    let was_counted = left(&failed_times(1), "0.4.256", 500);
    assert_eq!(
        (&was_counted[0].cause, was_counted[0].tries),
        (&Cause::RolledBack, 1)
    );
    assert_eq!(after_leaving(&[], "none", Cause::RolledBack, "x", 1), None);
}

/// A device that runs the held release, or a newer one, holds nothing back and tells
/// the server nothing.
#[test]
fn a_record_at_or_below_the_running_release_holds_nothing() {
    let records = failed_times(2);
    assert!(held(&records, N1, "0.4.256").is_none());
    assert!(held(&records, N2, "0.4.256").is_none());
    assert!(to_tell(&records, "0.4.256").is_none());
    assert!(to_tell(&records, "0.4.257").is_none());
    assert_eq!(to_tell(&records, N), Some(&records[0]));
    assert!(to_tell(&failed_times(1), N).is_none(), "a count is no hold");
}

/// Of several, the server hears of the newest that is held: a push that names no release
/// would bring that one. Of two records of it, this account's own, which comes first.
#[test]
fn the_server_hears_of_the_newest_that_is_held() {
    let own = left(&left(&[], N1, 500), N2, 600);
    let own = after_failure(&own, &failure("agent-v0.4.258", 700)).expect("counted");
    assert_eq!(
        to_tell(&own, N).map(|r| r.version.as_str()),
        Some("0.4.257")
    );
    let machines = after_leaving(&[], N2, Cause::PutBack, "", 650).expect("a version");
    let both = [own, machines].concat();
    assert_eq!(
        to_tell(&both, N).map(|r| &r.cause),
        Some(&Cause::RolledBack)
    );
}

/// Which ends of an MSI run count. Everything but a rollback of its own, or two runs
/// that never ended, says nothing about the release.
#[test]
fn which_ends_of_an_msi_run_count() {
    assert!(msi_try_counts(Some(1603), false));
    assert!(
        msi_try_counts(None, true),
        "wedged, tried again, wedged again"
    );
    for code in [
        0, 3010, 1641, // went in, a held file among them
        1618, // another installer runs
        1602, 1223, // cancelled, the prompt declined
        1601, 1619, 1620, 1625, 1638, // nothing ran
        5,
    ] {
        assert!(!msi_try_counts(Some(code), false), "{code}");
    }
    assert!(!msi_try_counts(None, false), "nobody saw its end");
}

/// dpkg says 1 for a package that will not go in, and 2 for its own trouble, a taken
/// lock among it. apt-get's 100 and what pkexec and sudo answer do not say which.
#[test]
fn which_ends_of_a_package_install_count() {
    assert!(dpkg_refused(0, "dpkg", Some(1)));
    for (euid, program, code) in [
        (0, "dpkg", Some(2)),
        (0, "dpkg", None),
        (0, "apt-get", Some(100)),
        (0, "apt-get", Some(1)),
        (1000, "pkexec", Some(127)),
        (1000, "sudo", Some(1)),
    ] {
        assert!(!dpkg_refused(euid, program, code), "{program} {code:?}");
    }
    // The type survives a context, so the caller's wrapping does not lose it.
    let err = anyhow::Error::new(PackageRefused("tried dpkg: exit Some(1)".into()));
    assert!(err.context("installing").is::<PackageRefused>());
}

/// A file that is not a whole one holds nothing.
#[test]
fn a_broken_file_holds_nothing() {
    let written =
        |records: &[Record]| serde_json::to_vec(&Written { releases: records }).expect("json");
    let whole = written(&failed_times(2));
    assert_eq!(parse(&whole), Some(failed_times(2)));
    let torn = &whole[..whole.len() / 2];
    for bytes in [
        torn,
        b"",
        b"{}",
        b"null",
        b"[]",
        b"\0\0\0\0",
        br#"{"releases":null}"#,
        br#"{"releases":{"version":"0.4.256","cause":"rolled_back"}}"#,
        // One record with no list around it.
        br#"{"version":"0.4.256","cause":"rolled_back"}"#,
    ] {
        assert_eq!(parse(bytes), None, "{:?}", String::from_utf8_lossy(bytes));
    }
    // More than are ever kept: the first, which are the newest where we wrote them.
    let many: Vec<Record> = (0..40)
        .map(|n| Record {
            version: format!("0.5.{}", 40 - n),
            ..failed_times(2).remove(0)
        })
        .collect();
    assert_eq!(parse(&written(&many)), Some(many[..KEPT].to_vec()));
}

/// One entry that says nothing holds nothing, and takes no other along. Counting a
/// failure then leaves it out.
#[test]
fn a_broken_entry_costs_the_others_nothing() {
    for bad in [
        "{}",
        "null",
        "[]",
        "7",
        r#""0.4.257""#,
        r#"{"version":"","cause":"rolled_back"}"#,
        r#"{"version":"*","cause":"rolled_back"}"#,
        r#"{"version":"0.4.257","cause":""}"#,
        r#"{"version":"0.4.257","cause":"see C:\\x"}"#,
        r#"{"version":"0.4.257","cause":7}"#,
        r#"{"version":"0.4.257"}"#,
        r#"{"version":"0.4.257","cause":"rolled_back","tries":-1}"#,
    ] {
        let good = r#"{"version":"0.4.256","cause":"install_failed","tries":2,"later":1}"#;
        for entries in [format!("{bad},{good}"), format!("{good},{bad}")] {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = own(dir.path());
            // A later daemon may add a field, here and in an entry.
            let file = format!(r#"{{"releases":[{entries}],"later":1}}"#);
            std::fs::write(dir.path().join(FILE), file).expect("write");
            assert_eq!(known(&store.records()), [("0.4.256", 2)], "{bad}");
            assert!(held(&store.records(), N1, N).is_some(), "{bad}");
            assert!(held(&store.records(), N2, N).is_none(), "{bad}");
            store.failed(&failure(N2, 900));
            assert_eq!(known(&store.records()), [("0.4.257", 1), ("0.4.256", 2)]);
        }
    }
}

/// A cause that only a later daemon knows holds the release back all the same: this device
/// can have gone back from that daemon to this one. The word stays in the file when another
/// release's record is written, and the server hears it.
#[test]
fn a_cause_this_daemon_does_not_know_holds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let path = dir.path().join(FILE);
    let later = r#"{"releases":[{"version":"0.4.256","cause":"driver_lost","since_unix":5}]}"#;
    std::fs::write(&path, later).expect("write");
    store.failed(&failure(N2, 900));
    store.failed(&failure(N1, 901));
    let records = store.records();
    assert_eq!(known(&records), [("0.4.257", 1), ("0.4.256", 1)]);
    let record = held(&records, N1, N).expect("held, whatever the word means");
    assert!(record.sentence().contains("0.4.256 is held back"));
    assert_eq!(
        to_tell(&records, N).map(|r| r.cause.code()),
        Some("driver_lost")
    );
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    assert_eq!(file["releases"][1]["cause"], "driver_lost", "{file}");
    // A cause it does know is still written as its own word.
    store.rolled_back(N1, "3 crashes");
    let file = std::fs::read_to_string(&path).expect("read");
    assert!(file.contains(r#""cause": "rolled_back""#), "{file}");
}

/// A store over one folder of a test, as an account's own.
fn own(folder: &std::path::Path) -> Store {
    Store::at(folder)
}

/// A package install that is over when it returns (Linux, the root helper): the package
/// manager's own refusal counts, once a try; an install that did not get that far
/// leaves the count; one that went through clears it.
#[test]
fn a_package_install_counts_its_refusals_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let latest = "agent-v99.0.1";
    let refused = || -> anyhow::Result<u32> { Err(PackageRefused("dpkg: exit 1".into()).into()) };
    let ended = |started, result: anyhow::Result<u32>| {
        package_install_ended(&store, latest, started, &result);
        let records = store.records();
        let holds = held(&records, latest, env!("CARGO_PKG_VERSION")).is_some();
        (records.first().map_or(0, |r| r.tries), holds)
    };
    let lock = || anyhow::anyhow!("dpkg: exit Some(2)");
    assert_eq!(ended(100, Err(lock())), (0, false));
    assert_eq!(ended(200, refused()), (1, false));
    assert_eq!(ended(300, Err(lock())), (1, false));
    assert_eq!(ended(400, refused()), (2, true));
    assert_eq!(ended(500, Ok(7)), (0, false));
}

/// #3346 — on a Linux per-user install the person's daemon rolls back, and root's
/// helper installs: what root knows is that an older release is installed than it put
/// in. It holds that one, once, and claims no crash loop: a person can have put the older
/// one back. A release it put in that is still there is over.
#[test]
fn the_helper_holds_a_release_that_was_taken_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    store.helper_starts(N);
    assert!(store.records().is_empty(), "nothing noted");
    store.helper_installed(N1);
    store.helper_starts("0.4.256");
    assert!(store.records().is_empty(), "it runs");
    store.helper_starts(N);
    let records = store.records();
    let record = held(&records, N1, N).expect("held");
    assert_eq!(record.cause, Cause::PutBack);
    let said = record.sentence();
    assert!(
        said.contains("an older release was put back on this device") && !said.contains("crash"),
        "{said}"
    );
    assert!(record.since_unix > 0, "an ask from before this is no ask");
    // Asked for again and installed: over, and noted anew.
    store.done_with(N1, "installed");
    store.helper_installed(N1);
    store.helper_starts("0.4.256");
    assert!(store.records().is_empty());
    std::fs::write(dir.path().join(HELPER_FILE), b"\xff\xfe no version").expect("write");
    store.helper_starts(N);
    assert!(store.records().is_empty(), "a note that is none");
}

/// The whole round on a disk: counted, held, one try not twice, cleared by the
/// install that went through.
#[test]
fn the_record_is_kept_and_cleared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(&dir.path().join("data"));
    assert!(store.records().is_empty());
    store.failed(&failure(N1, 100));
    store.failed(&failure(N1, 100));
    assert!(held(&store.records(), N1, N).is_none());
    store.failed(&failure(N1, 200));
    assert!(held(&store.records(), N1, N).is_some());

    store.done_with(N, "running");
    assert!(
        held(&store.records(), N1, N).is_some(),
        "N running clears nothing"
    );
    store.done_with("0.4.256", "running");
    assert!(store.records().is_empty());
    let left: Vec<_> = std::fs::read_dir(dir.path().join("data"))
        .expect("the folder")
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// #5125 — the release that runs ends its record, and not while an installer is at work:
/// a failing upgrade starts the new service for a moment before its rollback, and that
/// would give the release its tries back every time. The look at the installed product is
/// only taken where there is a record it could end.
#[test]
fn a_running_release_ends_its_record_once_no_installer_is_at_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    store.found_running_when("0.4.256", || panic!("no record, no look"));
    store.failed(&failure(N1, 100));
    store.rolled_back(N2, "3 crashes");
    store.found_running_when(N, || panic!("neither is over while N runs"));
    store.found_running_when("0.4.256", || false);
    assert_eq!(known(&store.records()), [("0.4.257", 0), ("0.4.256", 1)]);
    store.found_running_when("0.4.256", || true);
    assert_eq!(known(&store.records()), [("0.4.257", 0)], "N+2 stays held");
}

/// What is a settled install: on Windows no Windows Installer at work and the installed
/// product the one that runs; elsewhere no watcher that can still say how one ended.
#[test]
fn an_install_under_way_is_not_settled() {
    assert!(product_settled(false, || true));
    assert!(!product_settled(false, || false), "another product is in");
    assert!(!product_settled(true, || panic!(
        "not asked while one runs"
    )));

    use tunnel_core::localapi::LastInstallStatus as Last;
    let now = 1_795_000_000;
    let last = |status: &str, started: Option<u64>| Last {
        status: status.into(),
        expected_version: None,
        new_binary_version: None,
        started_unix: started,
        finished_unix: None,
        installer_exit_code: None,
        note: None,
        path: None,
        daemon: None,
    };
    let settled = |status, started| watcher_settled(&last(status, started), now);
    assert!(!settled(Last::IN_PROGRESS, Some(now - 60)));
    // Its watcher is gone: nobody will say more.
    assert!(settled(
        Last::IN_PROGRESS,
        Some(now - Last::STALE_AFTER_SECS)
    ));
    assert!(settled(Last::ABSENT, None));
    assert!(settled(Last::SUCCEEDED_VERIFIED, Some(now - 60)));
}

/// #3346 — the clean-run promotion resets what the config knows of the crash loop.
/// The held release is not in the config, so it stays.
#[test]
fn the_record_outlives_the_clean_run_promotion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let mut cfg = crate::config::test_fixture();
    cfg.crash_count = 3;
    crate::config::mark_rollback_attempted(&mut cfg);
    store.rolled_back("0.4.256", "3 crashes");

    crate::config::record_clean_run_at(&mut cfg, N);
    assert!(!cfg.rollback_attempted, "the promotion ran");
    store.done_with(N, "a clean run");
    let records = store.records();
    assert_eq!(
        held(&records, N1, N).map(|r| &r.cause),
        Some(&Cause::RolledBack)
    );
}

/// Whatever is at the record's path, updates go on.
#[test]
fn an_unreadable_record_holds_nothing_and_is_replaced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let path = dir.path().join(FILE);
    for bytes in [
        b"{\"releases\":[{\"version\":\"0.4.2".to_vec(),
        vec![b' '; 40_000],
        vec![0; 64],
    ] {
        std::fs::write(&path, &bytes).expect("write");
        assert!(store.records().is_empty());
        store.failed(&failure(N1, 100));
        assert_eq!(store.records().len(), 1, "a counted try writes a whole one");
    }
    std::fs::remove_file(&path).expect("remove");
    std::fs::create_dir(&path).expect("a folder in its place");
    assert!(store.records().is_empty());
    store.failed(&failure(N1, 100));
    assert!(store.records().is_empty());
}

/// A scanner that has the file open for a moment refuses its rename or its removal, and a
/// file that is just being replaced refuses a reader: each is tried again after the
/// pauses of `last-install.json`, and no longer.
#[test]
fn a_refused_file_is_tried_again() {
    let tries = crate::post_install::RECORD_RENAME_PAUSES.len();
    for refused in 0..=tries {
        let mut calls = 0;
        let done = with_pauses(|| {
            calls += 1;
            if calls > refused {
                Ok(calls)
            } else {
                Err("held")
            }
        });
        if refused < tries {
            assert_eq!(done, Ok(refused + 1));
        } else {
            assert_eq!((done, calls), (Err("held"), tries));
        }
    }
}

/// The read, the write and the removal of the record each use those pauses: what refuses
/// them once (a folder in the file's place, which every system refuses) is gone at the
/// second try.
#[test]
fn a_read_a_write_and_a_removal_are_tried_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let place = Place::Own(dir.path().to_path_buf());
    let path = dir.path().join(FILE);
    let whole = serde_json::to_vec(&Written {
        releases: &failed_times(2),
    })
    .expect("json");
    let refused_once = |then: Option<Vec<u8>>| {
        let path = path.clone();
        std::fs::create_dir(&path).expect("in its place");
        move || {
            if std::fs::remove_dir(&path).is_ok()
                && let Some(bytes) = &then
            {
                std::fs::write(&path, bytes).expect("the file");
            }
        }
    };
    let read = at_a_refusal(refused_once(Some(whole.clone())), || place.records());
    assert_eq!(read, failed_times(2), "the read");

    std::fs::remove_file(&path).expect("remove");
    let written = at_a_refusal(refused_once(None), || place.write(&failed_times(2)));
    assert!(written.is_ok(), "the write: {written:?}");
    assert_eq!(place.records(), failed_times(2));

    std::fs::remove_file(&path).expect("remove");
    let removed = at_a_refusal(refused_once(Some(whole)), || place.write(&[]));
    assert!(
        removed.is_ok() && !path.exists(),
        "the removal: {removed:?}"
    );
}

/// The same on a disk: another program has the record open and does not share its
/// removal. The failure in that moment is counted. Held for longer, the file is as it
/// was, whole, and nothing is left beside it.
#[cfg(windows)]
#[test]
fn a_failure_is_counted_although_a_scanner_has_the_record_open() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    store.failed(&failure(N1, 100));
    let scans = || {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.path().join(FILE))
            .expect("open")
    };
    let mut scanner = Some(scans());
    at_a_refusal(
        move || drop(scanner.take()),
        || store.failed(&failure(N1, 200)),
    );
    assert_eq!(known(&store.records()), [("0.4.256", 2)]);

    let scanner = scans();
    store.failed(&failure(N1, 300));
    drop(scanner);
    assert_eq!(known(&store.records()), [("0.4.256", 2)]);
    assert_eq!(
        std::fs::read_dir(dir.path()).expect("the folder").count(),
        1
    );
    store.failed(&failure(N1, 300));
    assert_eq!(known(&store.records()), [("0.4.256", 3)]);
}

/// The share mode of a program that lets nobody else open the file, and of one that lets
/// others read it and not replace it.
#[cfg(windows)]
const SHARES_NOTHING: u32 = 0;
#[cfg(windows)]
const SHARES_READING: u32 = 1;

/// Another program has `path` open while `act` runs: until the refusal of that number, two
/// of which are one round of [`with_pauses`], or to the end. How many refusals there were.
#[cfg(windows)]
fn while_open(path: &Path, shares: u32, until: Option<u32>, act: impl FnOnce()) -> u32 {
    use std::os::windows::fs::OpenOptionsExt;
    let mut holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(shares)
        .open(path)
        .ok();
    assert!(holder.is_some(), "open");
    let refusals = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = refusals.clone();
    let lets_go = move || {
        count.set(count.get() + 1);
        if Some(count.get()) == until {
            drop(holder.take());
        }
    };
    at_a_refusal(lets_go, act);
    refusals.get()
}

/// N+2 is held back, N+1 has a try behind it, and the record is in use when something is
/// to be written: nothing is known of what it says, so nothing is written over it, and the
/// log says what was left out. A second later the same is counted as ever.
#[cfg(windows)]
#[test]
fn a_record_in_use_is_left_as_it_is() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let path = dir.path().join(FILE);
    store.rolled_back(N2, "3 crashes");
    store.failed(&failure(N1, 100));
    let before = std::fs::read_to_string(&path).expect("read");

    let log = crate::peer::files_log_tests::Logged::start(tracing::Level::WARN);
    let to_the_end = |act: &dyn Fn()| while_open(&path, SHARES_NOTHING, None, act);
    to_the_end(&|| store.failed(&failure(N1, 200)));
    to_the_end(&|| store.rolled_back("0.4.258", "3 crashes"));
    // Free again after the read, when a write would get through.
    while_open(&path, SHARES_NOTHING, Some(3), || {
        store.done_with("0.4.259", "installed")
    });
    assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
    let said = log.text();
    for left_out in [
        "the failed install of agent-v0.4.256 is not counted",
        "that this device left 0.4.258 is not kept",
        "no record is cleared",
    ] {
        assert!(said.contains(left_out), "{left_out}: {said}");
    }

    store.failed(&failure(N1, 200));
    assert_eq!(known(&store.records()), [("0.4.257", 0), ("0.4.256", 2)]);
}

/// The machine's record is open in another program for a moment: that is no record this
/// account may not read, and a person is not sent to an administrator for it.
#[cfg(windows)]
#[test]
fn a_record_in_use_is_not_a_closed_one() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = dir.path().join("machine");
    own(&machine).rolled_back("0.4.256", "3 crashes");
    let store = Store {
        keeps: Some(Place::Own(dir.path().join("own"))),
        also: Some(Place::Own(machine.clone())),
    };
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(machine.join(FILE));
    let closed = store.machines_is_closed();
    drop(holder.expect("open"));
    assert!(!closed);
}

/// A failed install and a rollback are told once, so both go on trying while the record is
/// in use, whether the read is refused or the write alone. What is looked at again anyway
/// (what is held, whether a record is over) takes one round and no more.
#[cfg(windows)]
#[test]
fn what_is_told_once_waits_for_a_record_in_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let path = dir.path().join(FILE);
    store.failed(&failure(N1, 100));
    let mut started = 100;
    for shares in [SHARES_NOTHING, SHARES_READING] {
        started += 100;
        while_open(&path, shares, Some(5), || {
            store.failed(&failure(N1, started))
        });
        let tries = store.records()[0].tries;
        assert_eq!(u64::from(tries), started / 100, "shares {shares}: a try");
    }
    for (shares, left) in [(SHARES_NOTHING, "0.4.258"), (SHARES_READING, "0.4.259")] {
        while_open(&path, shares, Some(5), || {
            store.rolled_back(left, "3 crashes")
        });
        let held = held(&store.records(), left, N).is_some();
        assert!(held, "shares {shares}: a rollback");
    }

    let one_round = |act: &dyn Fn()| {
        assert_eq!(while_open(&path, SHARES_NOTHING, None, act), 2);
    };
    one_round(&|| drop(store.records()));
    one_round(&|| store.found_running_when("0.4.259", || true));
    one_round(&|| store.done_with("0.4.259", "installed"));
    one_round(&|| store.did_not_leave("0.4.259"));
}

/// The daemon's release runs, and no product of it is installed: what a failing upgrade
/// looks like while its rollback is on the way. The look at the installed products keeps
/// the record.
#[cfg(windows)]
#[test]
fn a_running_release_that_is_not_installed_ends_no_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    store.failed(&failure("agent-v99.0.1", 100));
    store.found_running("99.0.1");
    assert_eq!(known(&store.records()), [("99.0.1", 1)]);
}

/// A person's updater goes by its own record and the machine's; it changes its own.
#[test]
fn a_persons_updater_also_reads_the_machines_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let machine = dir.path().join("machine");
    own(&machine).rolled_back("0.4.256", "3 crashes");
    let store = Store {
        keeps: Some(Place::Own(dir.path().join("own"))),
        also: Some(Place::Own(machine.clone())),
    };
    assert!(held(&store.records(), N1, N).is_some());
    assert!(!store.machines_is_closed());
    store.done_with(N2, "installed");
    assert_eq!(
        own(&machine).records().len(),
        1,
        "the machine's is not theirs"
    );
}

/// A per-Machine Windows host that Setup enrolled: BOTH folders above the machine's
/// record are closed to the person. The walk gets through one closed folder, not two. So
/// what the service holds back cannot be read, and the store says that it cannot, where
/// "nothing is held" would be a guess.
#[cfg(windows)]
#[test]
fn a_person_knows_that_the_machines_record_is_closed_to_them() {
    use roomler_node_core::machine_tree::test_support as acl;
    let dir = tempfile::tempdir().expect("tempdir");
    let program_data = dir.path().join("ProgramData");
    let outer = program_data.join("roomler");
    let inner = outer.join("roomler");
    let folder = inner.join("updates");
    std::fs::create_dir_all(&folder).expect("folders");
    std::fs::write(folder.join(FILE), "{}").expect("a record");
    let store = Store {
        keeps: Some(Place::Own(dir.path().join("own"))),
        also: Some(Place::Machine {
            program_data,
            folder: folder.clone(),
        }),
    };
    // SYSTEM's alone: closed to a person, and to the administrator CI runs this as.
    let close = |folder: &Path| {
        let only = ["/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F"];
        assert!(acl::icacls(folder, &only), "{}", folder.display());
    };
    let open = |folder: &Path| assert!(acl::icacls(folder, &["/reset"]), "{}", folder.display());
    close(&inner);
    close(&outer);
    let closed = store.machines_is_closed();
    let records = store.records();
    open(&outer);
    open(&inner);
    assert!(closed, "two closed folders");
    assert!(records.is_empty());

    // The record's own folder is closed wherever there is one, whoever enrolled the host.
    close(&folder);
    let closed = store.machines_is_closed();
    open(&folder);
    assert!(closed, "its own folder, and none above it");

    // With the record gone and one folder closed, "nothing there" is a sure answer.
    std::fs::remove_dir_all(&inner).expect("remove");
    close(&outer);
    let closed = store.machines_is_closed();
    open(&outer);
    assert!(!closed, "one closed folder, and nothing below it");
}

/// Who may change the whole machine reads the machine's record alone: a person's file
/// never reaches it.
#[cfg(any(windows, unix))]
#[test]
fn a_process_that_may_change_the_machine_reads_no_persons_record() {
    let machine = Place::Own("machine".into());
    let store = Store::by_right(true, machine.clone(), || panic!("not asked for"));
    assert!(store.also.is_none());
    let person = Store::by_right(false, machine, || Some(Place::Own("own".into())));
    assert!(person.also.is_some());
    assert!(matches!(person.keeps, Some(Place::Own(p)) if p.ends_with("own")));
}

/// Root's record is believed only while root alone can change it, and it can be read
/// by the person's daemon that tells the server about it.
#[cfg(unix)]
#[test]
fn a_root_record_others_can_change_holds_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let folder = dir.path().join("lib");
    // SAFETY: geteuid takes no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    let store = Store {
        keeps: Some(Place::Root {
            folder: folder.clone(),
            uid: me,
        }),
        also: None,
    };
    store.rolled_back("0.4.256", "3 crashes");
    let path = folder.join(FILE);
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o644);
    assert_eq!(store.records().len(), 1);

    let set = |p: &std::path::Path, m| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
    };
    set(&path, 0o666);
    assert!(store.records().is_empty(), "a file others can write");
    assert!(store.keeps.as_ref().is_some_and(|p| p.read().is_err()));
    set(&path, 0o644);
    set(&folder, 0o777);
    assert!(store.records().is_empty(), "a folder others can write");
    set(&folder, 0o755);
    let elsewhere = dir.path().join("elsewhere");
    std::fs::rename(&path, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    assert!(store.records().is_empty(), "a link");

    let another = Store {
        keeps: Some(Place::Root {
            folder,
            uid: me + 1,
        }),
        also: None,
    };
    assert!(another.records().is_empty(), "another account's");
}

/// The machine's record on Windows: written into a sealed folder below the machine's,
/// read back, and not believed once a person may write it.
#[cfg(windows)]
#[test]
fn a_machine_record_a_person_can_change_holds_nothing() {
    use roomler_node_core::machine_tree::test_support as acl;
    if !acl::elevated_or_skip("the held release's record in the machine folder") {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let program_data = acl::program_data(dir.path());
    let folder = program_data.join("roomler").join("roomler").join("updates");
    let store = Store {
        keeps: Some(Place::Machine {
            program_data,
            folder: folder.clone(),
        }),
        also: None,
    };
    assert!(store.records().is_empty());
    store.rolled_back("0.4.256", "3 crashes");
    assert_eq!(store.records().len(), 1);
    let path = folder.join(FILE);
    assert!(acl::icacls(&path, &["/grant", "*S-1-5-32-545:(M)"]));
    assert!(store.records().is_empty(), "a file Users can change");
    // The next counted try writes a sealed one again.
    store.failed(&failure(N1, 100));
    assert_eq!(store.records().len(), 1);
    store.done_with(N1, "installed");
    assert!(store.records().is_empty() && !path.exists());

    // In use: left as it is, as an account's own.
    store.rolled_back(N2, "3 crashes");
    while_open(&path, SHARES_NOTHING, None, || {
        store.failed(&failure(N1, 300))
    });
    assert_eq!(known(&store.records()), [("0.4.257", 0)]);
    store.failed(&failure(N1, 300));
    assert_eq!(known(&store.records()), [("0.4.257", 0), ("0.4.256", 1)]);
}

/// SYSTEM and administrators alone can open the machine's record and its folder, one that
/// an earlier build made for everybody to read included. The two folders above it, which
/// hold the service's logs too, stay as they are.
#[cfg(windows)]
#[test]
fn the_machines_record_is_for_administrators_to_read() {
    use roomler_node_core::machine_tree::{HeldPath, Seal, test_support as acl};
    if !acl::elevated_or_skip("who can read the held release's record") {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let program_data = acl::program_data(dir.path());
    let above = program_data.join("roomler").join("roomler");
    let folder = above.join("updates");
    let users_can = |path: &Path| acl::names(&acl::sddl(path), acl::USERS);
    drop(HeldPath::machine_owned(&program_data, &folder, Seal::Readable).expect("the folder"));
    assert!(users_can(&folder) && users_can(&above), "as it was made");

    let place = Place::Machine {
        program_data,
        folder: folder.clone(),
    };
    place.write(&failed_times(2)).expect("the record");
    assert!(!users_can(&folder), "the folder");
    assert!(!users_can(&folder.join(FILE)), "the record");
    assert!(users_can(&above), "what is above stays");
    assert_eq!(place.records(), failed_times(2));
}

/// Another program has the record open and does not let go of it when it is asked to: the
/// record is in use, every hold in it stays, and what is to be written ends too.
#[cfg(windows)]
#[test]
fn a_record_that_nobody_lets_go_of_keeps_every_hold_in_it() {
    use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let path = dir.path().join(FILE);
    store.rolled_back(N2, "3 crashes");
    store.failed(&failure(N1, 100));
    let before = std::fs::read_to_string(&path).expect("read");
    let limit = Duration::from_secs(30);
    for kind in Kind::STOP_A_READ {
        let holder = Holder::of(&path, kind);
        let of = store.clone();
        let in_use = within(limit, move || (of.is_in_use(), of.machines_is_closed()));
        assert_eq!(in_use, Some((true, false)), "{kind:?}");
        let of = store.clone();
        let ended = within(limit, move || {
            of.failed(&failure(N1, 200));
            of.rolled_back("0.4.258", "3 crashes");
            of.done_with("0.4.257", "installed");
            of.found_running("0.4.257");
        });
        assert_eq!(ended, Some(()), "{kind:?}: it waits");
        drop(holder);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
        assert!(!store.is_in_use(), "control");
    }
    assert_eq!(known(&store.records()), [("0.4.257", 0), ("0.4.256", 1)]);
}
