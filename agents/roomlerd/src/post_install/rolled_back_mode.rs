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
    Before, ENABLE, INSTALLER_POLL, INSTALLER_QUIET_BUDGET, Patience, RegisterHandle,
    ServiceBefore, answered, in_use, watch_service,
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

/// What a read of that record gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Recorded {
    /// `None`: there is none, or none to trust.
    Is(Option<LastSwitch>),
    /// Another program has it open: what it says is not known now, and may be a
    /// moment later.
    InUse,
}

/// An install that failed, as the watcher found it when it knew.
pub(super) struct FailedInstall {
    /// The service before it, as the updater read it.
    pub(super) before: ServiceBefore,
    /// When the watcher started, moments after the installer.
    pub(super) started_unix: u64,
    /// When it knew, moments after the installer's end.
    pub(super) ended_unix: Option<u64>,
    pub(super) last_switch: Recorded,
}

/// The install `watch` has just written `outcome` for, when its rollback can have
/// turned SystemContext off: a per-Machine one that failed with [`ROLLED_BACK`],
/// with SystemContext on before it. The record of the last switch is read only
/// then, and at once: it is the rollback's word now, and a person's a moment later.
pub(super) fn rolled_back_install(
    per_machine: bool,
    outcome: &InstallOutcome,
    before: Option<ServiceBefore>,
    last_switch: impl FnOnce() -> Recorded,
) -> Option<FailedInstall> {
    let before = before.filter(|before| before.system_context == Some(true))?;
    let rolled_back = outcome.status == InstallStatus::InstallerFailed
        && outcome.installer_exit_code == Some(ROLLED_BACK);
    (per_machine && rolled_back).then(|| FailedInstall {
        before,
        started_unix: outcome.started_unix,
        ended_unix: outcome.finished_unix,
        last_switch: last_switch(),
    })
}

/// What this asks of the host besides [`RegisterHandle`]: `Registrar` on Windows,
/// a scripted host in the tests.
pub(super) trait ModeHandle: RegisterHandle {
    /// The service as it is now, read as the updater read it before the install.
    fn service_now(&mut self) -> ServiceBefore;
    /// The product's record of the last switch.
    fn last_switch(&mut self) -> Recorded;
}

/// Turn SystemContext on again, with the installed product's own verb, when it
/// was on before a failed install and that install's rollback turned it off.
/// `say` gets each thing worth a place in the record, and `None` where that is
/// only to be written again ([`Patience::again`]). What another program has open,
/// the record of the last switch or the binary, is asked for again; before each
/// ask of the binary everything else is looked at again too. The answer is how
/// the service ended, when the verb was asked for.
pub(super) fn put_the_mode_back(
    name: &str,
    host: &mut impl ModeHandle,
    wanted: bool,
    failed: &FailedInstall,
    elapsed: impl Fn() -> Duration,
    pause: impl Fn(Duration),
    mut say: impl FnMut(Option<String>),
) -> Option<ServiceSettle> {
    let before = &failed.before;
    let was_on = before.state == Before::Registered && before.system_context == Some(true);
    let wanted = wanted && !before.turned_off;
    // The common failure, one that never got as far as the service: still on.
    if !was_on || !wanted || host.service_now().system_context == Some(true) {
        return None;
    }
    let mut patience = Patience::new();
    let last = match last_switch_then(failed, host, &mut patience, &elapsed, &pause, &mut say) {
        Recorded::Is(last) => last,
        Recorded::InUse => return leave(&mut say, RECORD_IN_USE),
    };
    // Somebody else's doing, whatever happens next.
    let since = i64::try_from(failed.started_unix).unwrap_or(i64::MAX);
    let until = match (&failed.last_switch, failed.ended_unix) {
        // Read later than the verdict: a switch from after the install is a
        // person's.
        (Recorded::InUse, Some(ended)) => i64::try_from(ended).unwrap_or(i64::MAX),
        _ => i64::MAX,
    };
    let by_the_rollback =
        |last: &LastSwitch| last.turned_off && last.at_unix >= since && last.at_unix <= until;
    if !last.as_ref().is_some_and(by_the_rollback) {
        return leave(
            &mut say,
            "the last switch on record is not this install's rollback",
        );
    }
    let last = Recorded::Is(last);

    let mut quiet = INSTALLER_QUIET_BUDGET;
    let mut said = false;
    loop {
        // Another installer at work may be about to decide the mode itself.
        let (from, had) = (elapsed(), quiet);
        while host.installer_running() {
            quiet = had.saturating_sub(elapsed().saturating_sub(from));
            if quiet.is_zero() {
                let waited = INSTALLER_QUIET_BUDGET.as_secs();
                let why = format!("Windows Installer still ran {waited} s later");
                return leave(&mut say, &why);
            }
            pause(INSTALLER_POLL);
        }

        let now = host.service_now();
        match (now.state, now.system_context) {
            (_, Some(true)) => return None,
            (Before::Registered, Some(false)) => {}
            (Before::Disabled, _) => return leave(&mut say, "the service is disabled now"),
            (Before::Absent, _) => return leave(&mut say, "the service is not registered now"),
            (Before::Registered | Before::Unreadable, _) => {
                return leave(&mut say, "the service could not be read");
            }
        }
        let began = elapsed();
        let read = host.last_switch();
        if read == Recorded::InUse {
            if patience.again(RECORD, RECORD_IN_USE, began, &elapsed, &pause, &mut say) {
                continue;
            }
            return leave(&mut say, RECORD_IN_USE);
        }
        if read != last {
            return leave(&mut say, "it was switched again after the install");
        }
        let Some(exe) = host.installed_exe() else {
            return leave(&mut say, "the installed roomlerd.exe is not there");
        };

        if !said {
            said = true;
            tracing::warn!(
                service = name,
                "post-install: the failed install's rollback turned SystemContext off, turning it on again"
            );
            say(Some(
                "SystemContext was on before the install, and the install's rollback turned it off"
                    .to_string(),
            ));
        }
        let answer = host.enable_system_context(&exe);
        match in_use(&answer) {
            Some(why) if patience.again(ENABLE, why, began, &elapsed, &pause, &mut say) => {}
            Some(_) => break,
            None => {
                say(Some(answered(ENABLE, &answer)));
                break;
            }
        }
    }
    Some(watch_service(name, host, &elapsed, &pause))
}

const RECORD: &str = "the record of the last switch";
const RECORD_IN_USE: &str = "the record of the last switch is in use in another program";

/// The mode stays as it is, and `say` gets why.
fn leave(say: &mut impl FnMut(Option<String>), why: &str) -> Option<ServiceSettle> {
    say(Some(format!(
        "SystemContext was on before the install, and it is left as it is: {why}"
    )));
    None
}

/// What the record of the last switch said when the verdict was known, or, where
/// it was in use then, says as soon as it can be read.
fn last_switch_then(
    failed: &FailedInstall,
    host: &mut impl ModeHandle,
    patience: &mut Patience,
    elapsed: &impl Fn() -> Duration,
    pause: &impl Fn(Duration),
    say: &mut impl FnMut(Option<String>),
) -> Recorded {
    let mut last = failed.last_switch.clone();
    let mut began = elapsed();
    while last == Recorded::InUse
        && patience.again(RECORD, RECORD_IN_USE, began, elapsed, pause, say)
    {
        began = elapsed();
        last = host.last_switch();
    }
    last
}

#[cfg(test)]
#[path = "rolled_back_mode_tests.rs"]
mod tests;
