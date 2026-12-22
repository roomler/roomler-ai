// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — a per-Machine device whose SystemContext a failed update turned off
//! gets it back.
//!
//! `RegisterService` works, `EnableSystemContext` does not (the service did not
//! come up in time), and the MSI rolls back. Up to #5113 its
//! `RollbackSystemContext` always ran `disable-system-context`: the service stays
//! registered, its switch is gone, and the product's record of the last switch
//! says OFF. The device runs on in the wrong mode, and stays there: the next
//! update reads the live switch, finds it off, and keeps it off.
//!
//! Since #5113 the rollback puts back the mode from before the install, so this
//! finds the switch on and does nothing. It stays for an MSI that could not read
//! the mode (its DLL did not load), and for one from before #5113, as a
//! downgrade installs.
//!
//! ## Whose doing it was
//!
//! A person may turn SystemContext off at any time, with the same verb and the
//! same record. So the watcher looks at it only after an install that ended with
//! 1603, which is how msiexec ends when it has rolled back, and reads the record
//! as soon as it knows ([`rolled_back_install`]). It puts the mode back only when
//! a `disable-system-context` made since the watcher started is in there, and the
//! record is still that one when it acts ([`put_the_mode_back`]).
//!
//! No other end is a rollback's: an install that went through, or an msiexec that
//! would not start (1618, another install runs; 1602, 1625). A switch that is off
//! then is somebody else's doing, and stays off. So does one after an install
//! whose exit nobody read, or that the watcher gave up on (`Timeout`): nobody
//! knows how, or when, it ended.
//!
//! What cannot be told: a person who turned it off while an install ran that then
//! ended with 1603. The record has one entry, to the second, and theirs reads as
//! the rollback's, or is written over by it.

use super::missing_service::{
    Before, INSTALLER_POLL, INSTALLER_QUIET_BUDGET, RegisterHandle, ServiceBefore, answered,
    watch_service,
};
use super::{InstallOutcome, InstallStatus, ServiceSettle};
use std::time::Duration;

/// How msiexec ends when the install failed and was rolled back
/// (`ERROR_INSTALL_FAILURE`). Some installs that failed before they changed
/// anything end with it too.
const ROLLED_BACK: i32 = 1603;

/// The product's record of the last SystemContext switch
/// (`win_service::system_context_attempt`), one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LastSwitch {
    /// `disable-system-context` took the switch out of the service's
    /// `Environment`, whether or not the restart after it worked.
    pub(super) turned_off: bool,
    /// When, to the second.
    pub(super) at_unix: i64,
}

/// An install that failed, as the watcher found it when it knew.
pub(super) struct FailedInstall {
    /// The service before it, as the updater read it.
    pub(super) before: ServiceBefore,
    /// When the watcher started, moments after the installer.
    pub(super) started_unix: u64,
    pub(super) last_switch: Option<LastSwitch>,
}

/// The install `watch` has just written `outcome` for, when its rollback can have
/// turned SystemContext off: a per-Machine one that failed with [`ROLLED_BACK`],
/// with SystemContext on before it. The record of the last switch is read only
/// then, and at once: it is the rollback's word now, and a person's a moment later.
pub(super) fn rolled_back_install(
    per_machine: bool,
    outcome: &InstallOutcome,
    before: Option<ServiceBefore>,
    last_switch: impl FnOnce() -> Option<LastSwitch>,
) -> Option<FailedInstall> {
    let before = before.filter(|before| before.system_context == Some(true))?;
    let rolled_back = outcome.status == InstallStatus::InstallerFailed
        && outcome.installer_exit_code == Some(ROLLED_BACK);
    (per_machine && rolled_back).then(|| FailedInstall {
        before,
        started_unix: outcome.started_unix,
        last_switch: last_switch(),
    })
}

/// What this asks of the host besides [`RegisterHandle`]: `Registrar` on Windows,
/// a scripted host in the tests.
pub(super) trait ModeHandle: RegisterHandle {
    /// The service as it is now, read as the updater read it before the install.
    fn service_now(&mut self) -> ServiceBefore;
    /// The product's record of the last switch, if there is one to trust.
    fn last_switch(&mut self) -> Option<LastSwitch>;
}

/// Turn SystemContext on again, with the installed product's own verb, when it
/// was on before a failed install and that install's rollback turned it off.
/// `say` gets each thing worth a place in the record. The answer is how the
/// service ended, when the verb was run.
pub(super) fn put_the_mode_back(
    name: &str,
    host: &mut impl ModeHandle,
    wanted: bool,
    failed: &FailedInstall,
    elapsed: impl Fn() -> Duration,
    pause: impl Fn(Duration),
    mut say: impl FnMut(&str),
) -> Option<ServiceSettle> {
    let before = &failed.before;
    let was_on = before.state == Before::Registered && before.system_context == Some(true);
    let wanted = wanted && !before.turned_off;
    // The common failure, one that never got as far as the service: still on.
    if !was_on || !wanted || host.service_now().system_context == Some(true) {
        return None;
    }
    let mut leave = |why: &str| {
        say(&format!(
            "SystemContext was on before the install, and it is left as it is: {why}"
        ));
        None
    };

    // Somebody else's doing, whatever happens next.
    let since = i64::try_from(failed.started_unix).unwrap_or(i64::MAX);
    let by_the_rollback = failed
        .last_switch
        .as_ref()
        .is_some_and(|last| last.turned_off && last.at_unix >= since);
    if !by_the_rollback {
        return leave("the last switch on record is not this install's rollback");
    }

    // Another installer at work may be about to decide the mode itself.
    let from = elapsed();
    while host.installer_running() {
        let waited = elapsed().saturating_sub(from);
        if waited >= INSTALLER_QUIET_BUDGET {
            return leave(&format!(
                "Windows Installer still ran {} s later",
                waited.as_secs()
            ));
        }
        pause(INSTALLER_POLL);
    }

    let now = host.service_now();
    match (now.state, now.system_context) {
        (_, Some(true)) => return None,
        (Before::Registered, Some(false)) => {}
        (Before::Disabled, _) => return leave("the service is disabled now"),
        (Before::Absent, _) => return leave("the service is not registered now"),
        (Before::Registered | Before::Unreadable, _) => {
            return leave("the service could not be read");
        }
    }
    if host.last_switch() != failed.last_switch {
        return leave("it was switched again after the install");
    }
    let Some(exe) = host.installed_exe() else {
        return leave("the installed roomlerd.exe is not there");
    };

    tracing::warn!(
        service = name,
        "post-install: the failed install's rollback turned SystemContext off, turning it on again"
    );
    say("SystemContext was on before the install, and the install's rollback turned it off");
    let answer = host.enable_system_context(&exe);
    say(&answered("enable-system-context", &answer));
    Some(watch_service(name, host, &elapsed, &pause))
}

#[cfg(test)]
#[path = "rolled_back_mode_tests.rs"]
mod tests;
