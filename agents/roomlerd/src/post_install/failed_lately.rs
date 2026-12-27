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
