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

/// `n` counted failures of N+1, each a try of its own.
fn failed_times(n: u64) -> Record {
    (1..=n)
        .fold(None, |before: Option<Record>, i| {
            after_failure(before.as_ref(), &failure(N1, i * 100))
        })
        .expect("at least one")
}

/// The device's own story: N+1 fails twice, is left alone, and N+2 installs.
#[test]
fn a_release_that_failed_twice_is_held_and_the_next_one_is_not() {
    let once = failed_times(1);
    assert!(
        held(&[once], N1, N).is_none(),
        "one failure is a count, not a hold"
    );

    let twice = failed_times(2);
    assert_eq!(twice.tries, 2);
    assert_eq!(twice.since_unix, 100);
    let records = [twice];
    let record = held(&records, N1, N).expect("two failures hold it");
    assert_eq!(record.version, "0.4.256");
    let said = record.sentence();
    assert!(
        said.contains("0.4.256 is held back") && said.contains("failed 2 times"),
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
    assert_eq!(after_failure(Some(&once), &failure(N1, 100)), None);
    assert_eq!(
        after_failure(Some(&once), &failure(N1, 101)).map(|r| r.tries),
        Some(2)
    );
}

/// A rollback's or a downgrade's own installer that fails is no word on the release
/// that is running, nor on an older one.
#[test]
fn only_a_release_newer_than_the_running_one_counts() {
    for version in ["agent-v0.4.255", "agent-v0.4.254", "not-a-version"] {
        assert_eq!(after_failure(None, &failure(version, 100)), None);
    }
    let held_one = failed_times(2);
    assert_eq!(
        after_failure(Some(&held_one), &failure("agent-v0.4.254", 900)),
        None
    );
}

/// The record is about the last release that failed. With the newer one kept, a
/// release that is the newest again because that one was pulled would fail for ever.
#[test]
fn a_failure_of_another_release_replaces_the_record() {
    let held_n1 = failed_times(2);
    let n2 = after_failure(Some(&held_n1), &failure(N2, 900)).expect("counted");
    assert_eq!((n2.version.as_str(), n2.tries), ("0.4.257", 1));
    let back = after_failure(Some(&n2), &failure(N1, 1000)).expect("counted");
    assert_eq!((back.version.as_str(), back.tries), ("0.4.256", 1));
}

/// #3346 — a rollback from N+1 holds it at once, and a failed pin on it changes
/// neither that nor what it says.
#[test]
fn a_rollback_holds_at_once() {
    let record = after_rollback(None, "0.4.256", "3 crashes", 500).expect("recorded");
    assert_eq!((record.cause, record.tries), (Cause::RolledBack, 0));
    let records = [record];
    let record = held(&records, N1, N).expect("held at once");
    assert!(
        record.sentence().contains("crash-looped here"),
        "{}",
        record.sentence()
    );
    let pinned = after_failure(Some(&records[0]), &failure(N1, 900)).expect("counted");
    assert_eq!((pinned.cause, pinned.tries), (Cause::RolledBack, 1));
    assert!(pinned.holds());
    // The failure before it, of another release or of this one, is no obstacle.
    let was_counted = after_rollback(Some(&failed_times(1)), "0.4.256", "x", 500);
    assert_eq!(
        was_counted.map(|r| (r.cause, r.tries)),
        Some((Cause::RolledBack, 1))
    );
}

/// A device that runs the held release, or a newer one, holds nothing back and tells
/// the server nothing.
#[test]
fn a_record_at_or_below_the_running_release_holds_nothing() {
    let records = [failed_times(2)];
    assert!(held(&records, N1, "0.4.256").is_none());
    assert!(held(&records, N2, "0.4.256").is_none());
    assert!(to_tell(&records, "0.4.256").is_none());
    assert!(to_tell(&records, "0.4.257").is_none());
    assert_eq!(to_tell(&records, N), Some(&records[0]));
    assert!(
        to_tell(&[failed_times(1)], N).is_none(),
        "a count is no hold"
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

/// A record that is not a whole one holds nothing.
#[test]
fn a_broken_record_holds_nothing() {
    let whole = serde_json::to_vec(&failed_times(2)).expect("json");
    assert!(Record::parse(&whole).is_some());
    let torn = &whole[..whole.len() / 2];
    for bytes in [
        torn,
        b"",
        b"{}",
        b"null",
        b"\0\0\0\0",
        br#"{"version":"","cause":"rolled_back"}"#,
        br#"{"version":"*","cause":"rolled_back"}"#,
        br#"{"version":"0.4.256","cause":"because"}"#,
        br#"{"version":"0.4.256"}"#,
    ] {
        assert_eq!(
            Record::parse(bytes),
            None,
            "{:?}",
            String::from_utf8_lossy(bytes)
        );
    }
    // A later daemon may add a field.
    let more = br#"{"version":"0.4.256","cause":"rolled_back","tries":0,"new":1}"#;
    assert!(Record::parse(more).is_some_and(|r| r.holds()));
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
/// in. It holds that one, once; a release it put in that is still there is over.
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
    assert_eq!(
        held(&records, N1, N).map(|r| r.cause),
        Some(Cause::RolledBack)
    );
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
        held(&records, N1, N).map(|r| r.cause),
        Some(Cause::RolledBack)
    );
}

/// Whatever is at the record's path, updates go on.
#[test]
fn an_unreadable_record_holds_nothing_and_is_replaced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = own(dir.path());
    let path = dir.path().join(FILE);
    for bytes in [
        b"{\"version\":\"0.4.2".to_vec(),
        vec![b' '; 5000],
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
    store.done_with(N2, "installed");
    assert_eq!(
        own(&machine).records().len(),
        1,
        "the machine's is not theirs"
    );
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
}
