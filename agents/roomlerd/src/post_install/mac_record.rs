// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3808 — the record of an install root makes on a Mac: where it is kept, so that both
//! halves can read it, and the root update helper's own. `docs/update-outcome.md` §5.

#[cfg(any(target_os = "macos", test))]
use super::{InstallOutcome, InstallStatus, unix_now};
#[cfg(target_os = "macos")]
use super::{verify_new_binary, write_outcome};
#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;

/// The record's file name, wherever it is kept.
pub(super) const RECORD_FILE: &str = "last-install.json";

/// The machine's record, where this process may write it: as root on a Mac.
pub(super) fn roots_to_write() -> Option<PathBuf> {
    machine_record().filter(|_| runs_as_root())
}

/// The records a process reads: the machine's alone where it is there, else `own`.
/// Every install on a Mac that writes a record writes the machine's, so one of the
/// process's own is older whatever its file time says: a clock that ran ahead once
/// would let it speak for as long as it is ahead.
pub(super) fn beside(mut own: Vec<PathBuf>, machines: Option<PathBuf>) -> Vec<PathBuf> {
    if let Some(machines) = machines {
        if machines.exists() {
            return vec![machines];
        }
        own.push(machines);
    }
    own
}

/// [`super::outcome_path`] from its two places: `own` is a folder, and `roots` the
/// machine's record where this process may write it.
pub(super) fn record_to_write(own: Option<PathBuf>, roots: Option<PathBuf>) -> Option<PathBuf> {
    roots.or_else(|| own.map(|dir| dir.join(RECORD_FILE)))
}

/// #3808 — the record of the installs root makes on a Mac, in root's own
/// folder, where only root can write and every account can read. One package
/// holds the whole Mac, so an install root makes is the install of both halves:
/// the update helper's, which installs every update, and `sudo roomlerd
/// self-update`'s. In root's log folder the person's half could not read it.
/// `None` off macOS: there the daemon that installs is the one that reads.
pub(super) fn machine_record() -> Option<PathBuf> {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        Some(Path::new(crate::held_release::ROOT_FOLDER).join(RECORD_FILE))
    }
    #[cfg(not(all(target_os = "macos", not(test))))]
    {
        None
    }
}

fn runs_as_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// #3808 — how the root update helper's own install ended: `Ok` where
/// `installer(8)` exited 0, else its exit code (`None`: a signal ended it) and
/// the words for it.
#[cfg(any(target_os = "macos", test))]
type HelperEnd = std::result::Result<(), (Option<i32>, String)>;

/// #3808 — write down how the root update helper's install of `release` ended.
/// The helper waits for the installer itself and spawns no watcher, so nothing
/// else records it. It writes once, at the end: a helper that is ended before
/// that leaves the record of the install before, which names its own release.
#[cfg(target_os = "macos")]
pub(crate) fn helper_install_ended(
    release: &str,
    package: &Path,
    started_unix: u64,
    ended: HelperEnd,
) {
    let outcome = helper_outcome(release, package, started_unix, ended, |outcome| {
        // The helper's own path is the installed program's, and the installer has
        // replaced what lies there.
        verify_new_binary(outcome, release, None, true);
    });
    match write_outcome(&outcome) {
        Ok(path) => tracing::info!(
            status = outcome.status.word(),
            expected = release,
            path = %path.display(),
            "update-helper: the install is recorded"
        ),
        Err(e) => tracing::warn!(
            error = %format!("{e:#}"),
            "update-helper: the install could not be recorded; `roomler status` cannot say \
             how it ended"
        ),
    }
}

/// [`helper_install_ended`]'s record, with the look at the new program handed in.
#[cfg(any(target_os = "macos", test))]
fn helper_outcome(
    release: &str,
    package: &Path,
    started_unix: u64,
    ended: HelperEnd,
    verify: impl FnOnce(&mut InstallOutcome),
) -> InstallOutcome {
    let mut outcome = InstallOutcome {
        // The helper waited for it: there is no process left to name.
        installer_pid: 0,
        installer_path: package.display().to_string(),
        expected_version: release.to_string(),
        started_unix,
        finished_unix: None,
        installer_exit_code: Some(0),
        new_binary_path: None,
        new_binary_version: None,
        status: InstallStatus::InProgress,
        note: String::new(),
        daemon: None,
        watcher: None,
        missing_service: None,
    };
    match ended {
        Ok(()) => verify(&mut outcome),
        Err((code, why)) => {
            outcome.installer_exit_code = code;
            outcome.status = InstallStatus::InstallerFailed;
            outcome.note = why;
        }
    }
    outcome.finished_unix = Some(unix_now());
    outcome
}

#[cfg(test)]
#[path = "mac_record_tests.rs"]
mod tests;
