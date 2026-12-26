// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5216 — the step that takes back a restart nobody needs ([`restart`]).

use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    MSIRUNMODE_REBOOTATEND, MsiGetMode, MsiSetMode,
};

use super::*;
use crate::restart;

/// Both values as they are now, `Err` with the reason where one cannot be read.
fn boot_lists(key: &Key) -> Result<[Vec<u16>; 2], String> {
    let read = |value: &str| match boot_values::read(key, value) {
        Ok(Stored::Units(units)) => Ok(units),
        Ok(Stored::Absent) => Ok(Vec::new()),
        Ok(Stored::Foreign(why)) => Err(format!("{value}: {why}")),
        Err(rc) => Err(format!("reading {value} failed (error {rc})")),
    };
    let [first, second] = pending_ops::VALUES;
    Ok([read(first)?, read(second)?])
}

/// The lists from before this run schedules anything, handed to the step at its end.
/// Where they are not, that step leaves the restart asked for.
pub(super) fn remember(install: MSIHANDLE, key: &Key) {
    let kept = boot_lists(key).and_then(|[first, second]| {
        let marks = restart::remember([&first, &second])
            .ok_or("what waits for the next start cannot be read, or is too long")?;
        match set_property(install, restart::BEFORE_PROPERTY, &marks) {
            ERROR_SUCCESS => Ok(()),
            rc => Err(format!("handing them on failed (error {rc})")),
        }
    });
    if let Err(why) = kept {
        log(
            install,
            &format!("list: the lists from before this run are not kept: {why}"),
        );
    }
}

fn waits_now(install: MSIHANDLE) -> Result<Option<restart::Waiting>, String> {
    let key = session_manager(KEY_QUERY_VALUE)
        .map_err(|rc| format!("opening the Session Manager key failed (error {rc})"))?;
    let [first, second] = boot_lists(&key)?;
    let list = |name: &str| property(install, name);
    Ok(restart::waiting(
        &list(restart::BEFORE_PROPERTY),
        [&first, &second],
        &pending_ops::split_list(&list(pending_ops::SPARE_ACTION)),
        &pending_ops::split_replacements(&list(pending_ops::OLDER_ACTION)),
    ))
}

fn drop_needless(install: MSIHANDLE) -> u32 {
    let waits = waits_now(install).unwrap_or_else(|why| {
        log(install, &format!("restart: {why}"));
        None
    });
    // SAFETY: a plain query on the install session's handle.
    let asked = unsafe { MsiGetMode(install, MSIRUNMODE_REBOOTATEND) } != 0;
    let verdict = restart::verdict(asked, &property(install, "REBOOT"), waits.as_ref());
    let line = if verdict.take_back {
        // SAFETY: as above; FALSE is one of the two states this mode can be set to.
        match unsafe { MsiSetMode(install, MSIRUNMODE_REBOOTATEND, 0) } {
            ERROR_SUCCESS => verdict.line,
            rc => format!(
                "no file waits for the next start, and taking the restart back failed (error {rc}): it stays asked for"
            ),
        }
    } else {
        verdict.line
    };
    log(install, &format!("restart: {line}"));
    ERROR_SUCCESS
}

/// #5216 — immediate, right after `InstallFinalize`, on every run but an uninstall:
/// where no file waits for the next start of Windows, takes back the restart that
/// Windows Installer noted for a file that was open for a moment. msiexec calls it with
/// the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn DropNeedlessRestart(install: MSIHANDLE) -> u32 {
    guarded(install, "restart", "it stays asked for", || {
        drop_needless(install)
    })
}
