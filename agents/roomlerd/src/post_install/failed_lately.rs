// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — a worker that starts soon after a failed update leaves its first
//! update check to the timer.
//!
//! A worker checks for an update as soon as it starts. The `update-attempt`
//! marker keeps one that starts within the cooldown of an install from trying the
//! same release again at once (`updater::STARTUP_UPDATE_COOLDOWN`), but the marker
//! is written BEFORE the installer starts. A step that fails only after minutes,
//! its rollback, and the watcher's work on the service take longer than that, and
//! the watcher ends by restarting the service on the old release. That worker
//! would install the same release again, and so on without end.
//!
//! So it reads the record of the last install as well ([`first_check_held`]).
//!
//! ## Which moment
//!
//! When the record was last written, not its `finished_unix`: that is the end of
//! the installer, and the watcher may restart the service many minutes later. It
//! writes the record right before each step that restarts it, and after it, so the
//! last write is never further back than one step is long, and no step is as long
//! as the cooldown.
//!
//! An install still at `InProgress` counts from its start, for as long as a watcher
//! can be at work on it ([`WATCHER_LIFETIME`]): a rollback can start the old service
//! before the installer has ended and there is a verdict.
//!
//! ## Never for good
//!
//! What is skipped is one check, and the timer goes on. A record holds for the
//! cooldown (or the watcher's lifetime) and no longer, one from the future only
//! while it is ahead by less than the cooldown, and one that is missing or does
//! not read not at all. An operator's push and `self-update` do not ask here.
//!
//! Windows only. On Linux a failed install is an error inside the daemon, which
//! goes on running, and on a Mac the daemon installs nothing: neither starts a
//! worker, and no record there can say that an installer failed.
//!
//! ## Beside an install that is not ours (#5362)
//!
//! A per-user daemon that starts while an install runs asks the same record whether
//! our update is over ([`last_update`]), and stays where it is. Its first check
//! is held as any other's here: the marker and the record are from the update that
//! failed moments ago.

use super::{
    InstallOutcome, InstallStatus, WATCHER_LIFETIME, is_in_use, newest_record_path, outcome_paths,
    read_outcome_at, unix_now,
};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Why a worker that has just started leaves its first update check to the
/// timer, if it does. `recent_attempt` is the `update-attempt` marker's word for
/// the same `cooldown`.
pub(crate) fn first_check_held(recent_attempt: bool, cooldown: Duration) -> Option<&'static str> {
    let records = if cfg!(target_os = "windows") {
        outcome_paths()
    } else {
        Vec::new()
    };
    first_check_held_by(recent_attempt, &records, unix_now(), cooldown)
}

/// [`first_check_held`] over given record files, at a given time.
fn first_check_held_by(
    recent_attempt: bool,
    records: &[PathBuf],
    now_unix: u64,
    cooldown: Duration,
) -> Option<&'static str> {
    if recent_attempt {
        return Some("recent-install cooldown");
    }
    let path = newest_record_path(records)?;
    let held = last_written(&path)
        .and_then(|written| Ok(holds(&read_outcome_at(&path)?, written, now_unix, cooldown)));
    match held {
        Ok(true) => Some("the last install, which failed moments ago or is still at work"),
        Ok(false) => None,
        Err(e) if is_in_use(&e) => {
            Some("the last install's record, which another program has open")
        }
        Err(e) => {
            tracing::warn!(
                error = %format!("{e:#}"),
                "auto-updater: could not read the last install's record; checking as if it had none"
            );
            None
        }
    }
}

/// Whether a record last written at `written_unix` keeps a worker that starts now
/// from trying again at once.
pub(super) fn holds(
    outcome: &InstallOutcome,
    written_unix: u64,
    now_unix: u64,
    cooldown: Duration,
) -> bool {
    let (since, lasts) = match outcome.status {
        InstallStatus::InstallerFailed | InstallStatus::Timeout => (written_unix, cooldown),
        InstallStatus::InProgress => (outcome.started_unix, WATCHER_LIFETIME),
        InstallStatus::SucceededVerified
        | InstallStatus::SucceededUnverified
        | InstallStatus::WatcherStopped => return false,
    };
    match now_unix.checked_sub(since) {
        Some(age) => age < lasts.as_secs(),
        // Ahead of this clock, which was set back since, a little or a lot.
        None => since - now_unix < cooldown.as_secs(),
    }
}

/// What the last update's record says of the update that the `update-attempt` marker
/// speaks of. Both answers are of one read: the watcher can write its verdict into the
/// record in the very second a daemon asks.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug)]
pub(crate) struct LastUpdate {
    /// #5362 — it is over and did not go through, so that an install which runs now is
    /// another one.
    pub(crate) failed: bool,
    /// #5378 — what the record held, for the log.
    pub(crate) held: String,
}

/// [`LastUpdate`], asked by a per-user daemon (`daemon_error::leaves_for_an_install`),
/// whose log folder is its account's own: no other account's record is read.
#[cfg(target_os = "windows")]
pub(crate) fn last_update() -> LastUpdate {
    match crate::updater::update_attempt_marker_path() {
        Some(marker) => last_update_by(&marker, &outcome_paths(), unix_now()),
        None => LastUpdate {
            failed: false,
            held: "not looked for, there is no log folder".into(),
        },
    }
}

/// [`last_update`] over a given marker and given record files, at a given time.
/// No record, or one that does not read, says nothing: it did not fail.
#[cfg(any(target_os = "windows", test))]
fn last_update_by(marker: &Path, records: &[PathBuf], now_unix: u64) -> LastUpdate {
    let Some(record) = newest_record_path(records) else {
        return LastUpdate {
            failed: false,
            held: "none".into(),
        };
    };
    let read = last_written(marker).and_then(|marked| Ok((read_outcome_at(&record)?, marked)));
    match read {
        Ok((outcome, marked)) => LastUpdate {
            failed: marked_and_failed(&outcome, marked, now_unix),
            held: held(&outcome, marked),
        },
        Err(e) => {
            tracing::warn!(
                error = %format!("{e:#}"),
                "could not read how the last update ended; taking it as still at work"
            );
            LastUpdate {
                failed: false,
                held: format!("not read ({e:#})"),
            }
        }
    }
}

/// #5378 — `outcome` in words, with its times: of which release, how it stands, and
/// whether an update was attempted (`marked_unix`) that it does not know of. That is
/// certain only past the installer's end. Before it the package's own stop step can
/// have written the marker again (`updater::record_update_attempt`), as it does in
/// each per-user update that gets to that step, and the words say so.
#[cfg(any(target_os = "windows", test))]
fn held(outcome: &InstallOutcome, marked_unix: u64) -> String {
    let at = |unix: u64| {
        i64::try_from(unix)
            .ok()
            .and_then(|unix| chrono::DateTime::from_timestamp(unix, 0))
            .map_or_else(|| format!("second {unix}"), crate::daemon_error::log_time)
    };
    let mut said = format!(
        "{:?} for {}, begun {}",
        outcome.status,
        outcome.expected_version,
        at(outcome.started_unix)
    );
    if let Some(finished) = outcome.finished_unix {
        said += &format!(", ended {}", at(finished));
    }
    if let Some(code) = outcome.installer_exit_code {
        said += &format!(" with exit code {code}");
    }
    let marked = at(marked_unix);
    if outcome.finished_unix.is_some_and(|end| marked_unix > end) {
        said += &format!("; an update attempt of {marked} is newer than it");
    } else if marked_unix > outcome.started_unix {
        said += &format!(
            "; an update attempt was marked at {marked}, after it began: by its package's own \
             stop step, or by another update"
        );
    }
    said
}

/// Whether `outcome` is of the update marked at `marked_unix` and says that it ended
/// without going through.
///
/// The marker holds a time and no release. The updater writes it right before it
/// starts the installer, and the watcher, which starts right after, writes its own
/// start into the record. So a marker that is not newer than that start is this
/// update's, and a newer one is of an update the record does not know of. One end says
/// more: at 1603 Windows Installer had begun our package, whose stop step may have
/// written the marker again (not where it failed before that step), and it runs one
/// package at a time. So up to that end no other package's stop step wrote a newer
/// marker. An updater writes one before its installer starts: a `self-update` begun
/// meanwhile. Its watcher's own record speaks a moment later, and until then this
/// one counts.
///
/// The verdict is written once the watcher starts no installer any more, its retry
/// after a wedge included. All times are whole seconds, rounded down, so a marker of
/// the second in which the watcher began counts as this update's. A time that is ahead
/// of the next one, or of the clock, says nothing.
#[cfg(any(target_os = "windows", test))]
fn marked_and_failed(outcome: &InstallOutcome, marked_unix: u64, now_unix: u64) -> bool {
    let Some(finished_unix) = outcome.finished_unix else {
        return false;
    };
    outcome.status == InstallStatus::InstallerFailed
        && [marked_unix, last_mark(outcome), finished_unix, now_unix].is_sorted()
}

/// The last second in which the marker can have been written for the update in
/// `outcome` ([`marked_and_failed`]).
#[cfg(any(target_os = "windows", test))]
fn last_mark(outcome: &InstallOutcome) -> u64 {
    match (outcome.installer_exit_code, outcome.finished_unix) {
        (Some(crate::held_release::MSI_ROLLED_BACK), Some(finished_unix)) => finished_unix,
        _ => outcome.started_unix,
    }
}

/// When `path` was last written, in unix seconds.
fn last_written(path: &Path) -> Result<u64> {
    let written = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .with_context(|| format!("reading the time of {}", path.display()))?;
    Ok(written
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs()))
}

#[cfg(test)]
#[path = "failed_lately_tests.rs"]
mod tests;
