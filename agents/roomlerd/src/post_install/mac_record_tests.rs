// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3808 — the record of an install root makes on a Mac: who writes it, where,
//! and which record each half reads. The Mac's own paths are handed in, so every
//! case runs on every platform.

use super::*;
use crate::post_install::{last_install_status_in, record_paths_in, write_outcome_at};
use std::time::{Duration, SystemTime};
use tunnel_core::localapi::LastInstallStatus;

const DAY: u64 = 86_400;

/// A record an updater of the person's half left: verified, and `age` old.
fn persons_record(path: &Path, release: &str, age: Duration) {
    let started = unix_now() - age.as_secs();
    let mut outcome = by_the_helper(release, started, Ok(()));
    outcome.started_unix = started;
    outcome.finished_unix = Some(started + 5);
    write_outcome_at(path, &outcome).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

/// What the root update helper records of its install of `release`, whose new
/// program answers that release.
fn by_the_helper(release: &str, started_unix: u64, ended: HelperEnd) -> InstallOutcome {
    let package = Path::new("/private/var/root/updates/roomlerd.pkg");
    helper_outcome(release, package, started_unix, ended, |outcome| {
        outcome.status = InstallStatus::SucceededVerified;
        outcome.new_binary_version = Some(release.replace("agent-v", "roomlerd "));
    })
}

/// The two places a person's half reads on a Mac: its own folder, and the
/// machine's record.
struct Mac {
    _dirs: [tempfile::TempDir; 2],
    persons: PathBuf,
    machines: PathBuf,
}

impl Mac {
    fn new() -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        Self {
            persons: dirs[0].path().join(RECORD_FILE),
            machines: dirs[1].path().join(RECORD_FILE),
            _dirs: dirs,
        }
    }

    fn persons_half_reads(&self) -> LastInstallStatus {
        let own = self.persons.parent().map(Path::to_path_buf);
        let paths = beside(record_paths_in(own, None), Some(self.machines.clone()));
        last_install_status_in(&paths)
    }
}

/// The issue's Mac: the person's half installed 0.4.93 itself, 65 days ago, and
/// the root update helper has installed everything since. The person's half
/// answers with the helper's install.
#[test]
fn the_persons_half_reads_the_helpers_install_and_not_its_own_old_one() {
    let mac = Mac::new();
    persons_record(&mac.persons, "agent-v0.4.93", Duration::from_secs(65 * DAY));
    let before = mac.persons_half_reads();
    assert_eq!(before.expected_version.as_deref(), Some("agent-v0.4.93"));

    let helpers = by_the_helper("agent-v0.4.217", unix_now() - 9, Ok(()));
    write_outcome_at(&mac.machines, &helpers).unwrap();

    let read = mac.persons_half_reads();
    assert_eq!(read.status, LastInstallStatus::SUCCEEDED_VERIFIED);
    assert_eq!(read.expected_version.as_deref(), Some("agent-v0.4.217"));
    assert_eq!(read.new_binary_version.as_deref(), Some("roomlerd 0.4.217"));
    assert_eq!(read.path, Some(mac.machines.display().to_string()));
}

/// Root on a Mac writes the machine's record, whichever way it installs. A
/// person's process has none to write (`outcome_path`), and keeps to its own
/// folder; so does everybody off macOS.
#[test]
fn only_root_writes_the_machines_record() {
    let own = PathBuf::from("/Users/p/logs");
    let machines = PathBuf::from("/var/db/roomler/last-install.json");
    assert_eq!(
        record_to_write(Some(own.clone()), Some(machines.clone())),
        Some(machines)
    );
    assert_eq!(
        record_to_write(Some(own.clone()), None),
        Some(own.join(RECORD_FILE))
    );
    assert_eq!(record_to_write(None, None), None);
}

/// The helper's record says how the install ended: an installer that failed,
/// with its code, or that a signal ended, with none. Neither looks at the
/// program, which is still the old one.
#[test]
fn the_helpers_record_says_how_the_install_ended() {
    let refused = by_the_helper(
        "agent-v0.4.260",
        1000,
        Err((Some(1), "installer(8) exited 1".into())),
    );
    assert_eq!(refused.status, InstallStatus::InstallerFailed);
    assert_eq!(refused.installer_exit_code, Some(1));
    assert_eq!(refused.note, "installer(8) exited 1");
    assert_eq!(refused.new_binary_version, None);
    assert_eq!(refused.started_unix, 1000);
    assert!(refused.finished_unix.is_some(), "it is over");

    let ended = by_the_helper(
        "agent-v0.4.260",
        1000,
        Err((None, "installer(8) was ended: signal: 15".into())),
    );
    assert_eq!(ended.status, InstallStatus::InstallerFailed);
    assert_eq!(ended.installer_exit_code, None);

    let went_through = by_the_helper("agent-v0.4.260", 1000, Ok(()));
    assert_eq!(went_through.status, InstallStatus::SucceededVerified);
    assert_eq!(went_through.installer_exit_code, Some(0));
}

/// Every account may read root's record and only its owner may change it,
/// whatever umask the writer has.
#[cfg(unix)]
#[test]
fn every_account_may_read_the_machines_record() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("roomler");
    crate::held_release::write_for_every_account(&folder, RECORD_FILE, b"{}").unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&folder.join(RECORD_FILE)), 0o644);
    assert_eq!(mode(&folder) & 0o055, 0o055);
}
