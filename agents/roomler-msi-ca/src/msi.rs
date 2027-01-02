// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The entry points msiexec calls, and the registry and MSI calls under them.
//! Every path returns success unless installer-smoke forced a failure
//! ([`carry::FAIL_PROPERTY`]): what went wrong is logged, by name, and the
//! install goes on: with nothing carried, as every upgrade did before #3375,
//! or with nothing spared, as every install did before #4196. One of them ends a run on
//! purpose, before it has changed anything ([`StopOverAHeldFile`]).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INSTALL_FAILURE, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
    ERROR_SUCCESS,
};
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLMESSAGE_INFO, INSTALLSTATE, INSTALLSTATE_LOCAL, INSTALLSTATE_UNKNOWN, MSIHANDLE,
    MsiCloseHandle, MsiCreateRecord, MsiDatabaseOpenViewW, MsiGetActiveDatabase,
    MsiGetComponentStateW, MsiGetPropertyW, MsiGetTargetPathW, MsiProcessMessage,
    MsiRecordGetStringW, MsiRecordSetStringW, MsiSetPropertyW, MsiViewClose, MsiViewExecute,
    MsiViewFetch,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_MULTI_SZ, RRF_RT_REG_MULTI_SZ,
    RegCloseKey, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};

use crate::boot_values::{self, Change, Key, Stored, session_manager};
use crate::{carry, pending_ops, service, stop_first};
use roomler_no_wait as no_wait;

// The pure module's component states are msi.h's.
const _: () = assert!(
    INSTALLSTATE_LOCAL == pending_ops::LOCAL && INSTALLSTATE_UNKNOWN == pending_ops::UNKNOWN
);

/// The service whose `Environment` is carried: the one the new product's
/// `RegisterService` creates under the same name.
const SERVICE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\Roomler";
const ENV_VALUE: &str = "Environment";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// One line in the MSI log. The text goes in field 1 under the template
/// `[1]`, so nothing in it is read as a property reference.
fn log(install: MSIHANDLE, line: &str) {
    let template = wide("[1]");
    let text = wide(&format!("roomler_msi_ca: {line}"));
    // SAFETY: plain MSI handle calls on buffers that outlive them; the record
    // is closed on every path.
    unsafe {
        let record = MsiCreateRecord(1);
        if record == 0 {
            return;
        }
        MsiRecordSetStringW(record, 0, template.as_ptr());
        MsiRecordSetStringW(record, 1, text.as_ptr());
        MsiProcessMessage(install, INSTALLMESSAGE_INFO, record);
        MsiCloseHandle(record);
    }
}

/// A string an MSI getter writes, by the double call each of them documents:
/// the first, with a zero-length buffer, answers ERROR_MORE_DATA and the length
/// without its null; the second fills a buffer one longer. `None` when either
/// call answers anything else.
fn msi_string(mut get: impl FnMut(*mut u16, *mut u32) -> u32) -> Option<String> {
    let mut empty = [0u16; 1];
    let mut len: u32 = 0;
    match get(empty.as_mut_ptr(), &mut len) {
        ERROR_SUCCESS => return Some(String::new()),
        ERROR_MORE_DATA => {}
        _ => return None,
    }
    let mut buf = vec![0u16; len as usize + 1];
    let mut cap = len + 1;
    if get(buf.as_mut_ptr(), &mut cap) != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(cap as usize);
    Some(String::from_utf16_lossy(&buf))
}

/// A property's value; empty when it is unset or cannot be read.
fn property(install: MSIHANDLE, name: &str) -> String {
    let name = wide(name);
    // SAFETY: `name` is null-terminated and outlives the calls; `msi_string`
    // hands each one a buffer and its length in characters.
    msi_string(|buf, len| unsafe { MsiGetPropertyW(install, name.as_ptr(), buf, len) })
        .unwrap_or_default()
}

fn set_property(install: MSIHANDLE, name: &str, value: &str) -> u32 {
    let (name, value) = (wide(name), wide(value));
    // SAFETY: both strings are null-terminated and outlive the call.
    unsafe { MsiSetPropertyW(install, name.as_ptr(), value.as_ptr()) }
}

/// The service's `Environment` entries: `Ok(None)` when the service or the
/// value is not there, `Err` with the Win32 code for anything else (a value of
/// another type among them).
fn read_environment() -> Result<Option<Vec<String>>, u32> {
    let (key, value) = (wide(SERVICE_KEY), wide(ENV_VALUE));
    let flags = RRF_RT_REG_MULTI_SZ;
    let mut bytes: u32 = 0;
    // SAFETY: the sizing call (null buffer), then a buffer of the size it
    // answered; a value that grew in between answers ERROR_MORE_DATA and is
    // asked again.
    unsafe {
        for _ in 0..3 {
            let rc = RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut bytes,
            );
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if rc != ERROR_SUCCESS {
                return Err(rc);
            }
            let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
            let rc = RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            );
            match rc {
                ERROR_SUCCESS => {
                    buf.truncate(bytes as usize / 2);
                    return Ok(Some(carry::split_multi_sz(&buf)));
                }
                ERROR_MORE_DATA => continue,
                ERROR_FILE_NOT_FOUND => return Ok(None),
                other => return Err(other),
            }
        }
    }
    Err(ERROR_MORE_DATA)
}

/// Write the service's `Environment`. The key must exist: a service that
/// `RegisterService` did not register is not created here as a bare key
/// (`RegSetKeyValueW` would create one), which the SCM would then hold
/// against the next `CreateService`.
fn write_environment(entries: &[String]) -> Result<(), u32> {
    let (key, value) = (wide(SERVICE_KEY), wide(ENV_VALUE));
    let data = carry::join_multi_sz(entries);
    let mut open: HKEY = ptr::null_mut();
    // SAFETY: an open of an existing key for KEY_SET_VALUE, closed on every
    // path; `data` is a complete REG_MULTI_SZ, passed with its byte length.
    unsafe {
        let rc = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut open,
        );
        if rc != ERROR_SUCCESS {
            return Err(rc);
        }
        let rc = RegSetValueExW(
            open,
            value.as_ptr(),
            0,
            REG_MULTI_SZ,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        );
        RegCloseKey(open);
        if rc == ERROR_SUCCESS { Ok(()) } else { Err(rc) }
    }
}

fn names(entries: &[String]) -> String {
    entries
        .iter()
        .map(|e| carry::name_of(e))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run `body`, and report a panic in it as a logged miss (`missed` says what
/// was not done): no panic may cross into msiexec, and no failure here may
/// fail the install.
///
/// ⚠️ msiexec unloads the DLL after each step and lives on, so no thread of ours may be
/// left: the one that ends a rename or a delete at its limit is ended here, after whatever
/// the step did (`tests/unload.rs`). A thread that cannot be waited for keeps the DLL
/// loaded instead ([`service::within`]).
fn guarded(install: MSIHANDLE, action: &str, missed: &str, body: impl FnOnce() -> u32) -> u32 {
    let rc = match catch_unwind(AssertUnwindSafe(body)) {
        Ok(rc) => rc,
        Err(_) => {
            log(install, &format!("{action}: stopped by a panic; {missed}"));
            ERROR_SUCCESS
        }
    };
    no_wait::end_the_thread();
    rc
}

fn capture(install: MSIHANDLE) -> u32 {
    let forced = property(install, carry::FAIL_PROPERTY);
    if forced.eq_ignore_ascii_case("capture") {
        log(
            install,
            "capture: failing on purpose (ROOMLER_TEST_CA_FAIL=capture)",
        );
        return ERROR_INSTALL_FAILURE;
    }
    if forced.eq_ignore_ascii_case("restore") {
        set_property(
            install,
            carry::CARRY_PROPERTY,
            carry::FORCED_RESTORE_FAILURE,
        );
        log(
            install,
            "capture: the restore will fail on purpose (ROOMLER_TEST_CA_FAIL=restore)",
        );
        return ERROR_SUCCESS;
    }
    let entries = match read_environment() {
        Ok(Some(entries)) => entries,
        Ok(None) => {
            log(
                install,
                "capture: the old service has no Environment; nothing to carry",
            );
            return ERROR_SUCCESS;
        }
        Err(code) => {
            log(
                install,
                &format!(
                    "capture: reading the old service's Environment failed (error {code}); nothing carried"
                ),
            );
            return ERROR_SUCCESS;
        }
    };
    let (entries, left_out) = carry::carriable(entries);
    if !left_out.is_empty() {
        log(
            install,
            &format!(
                "capture: leaving out {} entries with no '=' after the name: {}",
                left_out.len(),
                left_out.join(" ")
            ),
        );
    }
    if entries.is_empty() {
        log(install, "capture: nothing left to carry");
        return ERROR_SUCCESS;
    }
    let value = carry::encode(&entries);
    if value.len() > carry::MAX_CARRIED {
        log(
            install,
            &format!(
                "capture: {} entries are {} bytes carried, over the {}-byte limit; nothing carried",
                entries.len(),
                value.len(),
                carry::MAX_CARRIED
            ),
        );
        return ERROR_SUCCESS;
    }
    let rc = set_property(install, carry::CARRY_PROPERTY, &value);
    if rc != ERROR_SUCCESS {
        log(
            install,
            &format!("capture: setting the carry property failed (error {rc}); nothing carried"),
        );
        return ERROR_SUCCESS;
    }
    log(
        install,
        &format!(
            "capture: carrying {} entries: {}",
            entries.len(),
            names(&entries)
        ),
    );
    ERROR_SUCCESS
}

fn restore(install: MSIHANDLE) -> u32 {
    let value = property(install, "CustomActionData");
    if value == carry::FORCED_RESTORE_FAILURE {
        log(
            install,
            "restore: failing on purpose (ROOMLER_TEST_CA_FAIL=restore)",
        );
        return ERROR_INSTALL_FAILURE;
    }
    let carried = match carry::decode(&value) {
        Ok(carried) => carried,
        Err(why) => {
            log(
                install,
                &format!("restore: the carried value is unreadable ({why}); nothing restored"),
            );
            return ERROR_SUCCESS;
        }
    };
    let current = match read_environment() {
        Ok(current) => current.unwrap_or_default(),
        Err(code) => {
            log(
                install,
                &format!(
                    "restore: reading the new service's Environment failed (error {code}); nothing restored"
                ),
            );
            return ERROR_SUCCESS;
        }
    };
    let (merged, restored) = carry::merge(current, &carried);
    if restored.is_empty() {
        log(
            install,
            "restore: nothing to put back but the installer's own switch",
        );
        return ERROR_SUCCESS;
    }
    match write_environment(&merged) {
        Ok(()) => log(
            install,
            &format!(
                "restore: put back {} entries: {}",
                restored.len(),
                restored.join(" ")
            ),
        ),
        Err(ERROR_FILE_NOT_FOUND) => log(
            install,
            "restore: the new service is not registered (error 2); nothing restored",
        ),
        Err(code) => log(
            install,
            &format!(
                "restore: writing the new service's Environment failed (error {code}); nothing restored"
            ),
        ),
    }
    ERROR_SUCCESS
}

/// #5113 — the verb [`carry::UNDO_PROPERTY`] holds for the rollback.
fn capture_mode(install: MSIHANDLE) -> u32 {
    let entries = match read_environment() {
        Ok(entries) => entries.unwrap_or_default(),
        Err(code) => {
            log(
                install,
                &format!(
                    "mode: reading the service's Environment failed (error {code}); a rollback turns SystemContext off"
                ),
            );
            return ERROR_SUCCESS;
        }
    };
    if !carry::system_context_on(&entries) {
        log(
            install,
            "mode: SystemContext is off before this install; a rollback turns it off again",
        );
        return ERROR_SUCCESS;
    }
    match set_property(install, carry::UNDO_PROPERTY, carry::UNDO_ON) {
        ERROR_SUCCESS => log(
            install,
            "mode: SystemContext is on before this install; a rollback turns it on again",
        ),
        rc => log(
            install,
            &format!(
                "mode: SystemContext is on before this install, and handing that on failed (error {rc}); a rollback turns it off"
            ),
        ),
    }
    ERROR_SUCCESS
}

/// #3375 — immediate, before `InstallInitialize`, on an upgrade: the old
/// service's `Environment` into [`carry::CARRY_PROPERTY`]. msiexec calls it
/// with the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn CaptureServiceEnvironment(install: MSIHANDLE) -> u32 {
    guarded(install, "capture", "nothing carried", || capture(install))
}

/// #3375 — deferred, as LocalSystem, after `RegisterService` and before the
/// SystemContext actions: the carried entries back into the new service's
/// `Environment`, all but the installer's own ([`carry::merge`]). msiexec
/// calls it with the install session's handle; the value arrives as
/// `CustomActionData`, the only property a deferred action can read.
#[unsafe(no_mangle)]
pub extern "system" fn RestoreServiceEnvironment(install: MSIHANDLE) -> u32 {
    guarded(install, "restore", "nothing carried", || restore(install))
}

/// #5113 — immediate, before `InstallInitialize`, on every run that turns
/// SystemContext on: whether it is on already, as the verb the rollback runs
/// ([`carry::UNDO_PROPERTY`]). msiexec calls it with the install session's
/// handle.
#[unsafe(no_mangle)]
pub extern "system" fn CaptureSystemContext(install: MSIHANDLE) -> u32 {
    guarded(
        install,
        "mode",
        "a rollback turns SystemContext off",
        || capture_mode(install),
    )
}

/// #5196 — run `act` on this machine, for this install: its files, and the process
/// that asked for it.
fn on_the_service(install: MSIHANDLE, files: Vec<String>, act: impl FnOnce(&service::Live)) {
    let say = |line: &str| log(install, line);
    let remember = |stopped: bool| {
        let value = if stopped { "1" } else { "" };
        match set_property(install, stop_first::STOPPED_PROPERTY, value) {
            ERROR_SUCCESS => Ok(()),
            rc => Err(format!(
                "handing on that the service is stopped failed (error {rc})"
            )),
        }
    };
    let client = property(install, "CLIENTPROCESSID").parse().ok();
    act(&service::Live::new(files, client, &say, &remember));
}

/// #5196 — immediate, right before `InstallValidate`, on every run that replaces
/// files: the service is down before Windows Installer looks for files in use
/// ([`stop_first::stop_first`]). msiexec calls it with the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn StopServiceFirst(install: MSIHANDLE) -> u32 {
    guarded(install, "stop", "the service's own step stops it", || {
        match installed_files(install) {
            Ok((files, _)) => on_the_service(install, files, |m| stop_first::stop_first(m)),
            Err(why) => log(
                install,
                &format!("stop: {why}. The service's own step stops it later, as before"),
            ),
        }
        ERROR_SUCCESS
    })
}

/// #5196 — immediate, as an install ends in an error or is cancelled, where
/// [`StopServiceFirst`] stopped the service ([`stop_first::start_again`]). msiexec
/// calls it with the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn StartServiceAgain(install: MSIHANDLE) -> u32 {
    guarded(
        install,
        "back",
        "the service may not run until the next boot",
        || {
            on_the_service(install, Vec::new(), |m| stop_first::start_again(m));
            ERROR_SUCCESS
        },
    )
}

/// An MSI handle, closed when it goes.
struct Handle(MSIHANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: a handle this module opened and nobody else closes.
            unsafe { MsiCloseHandle(self.0) };
        }
    }
}

/// A file of the package that is on this machine once the install ends.
struct PackageFile {
    path: String,
    /// The File table's `FileName`, `File` and `Version`, which is empty for a file that
    /// has none.
    name: String,
    key: String,
    version: String,
}

/// The full path of each of [`package_files`].
fn installed_files(install: MSIHANDLE) -> Result<(Vec<String>, usize), String> {
    let (files, unread) = package_files(install)?;
    Ok((files.into_iter().map(|file| file.path).collect(), unread))
}

/// Every file whose component is on this machine once the
/// install ends ([`pending_ops::stays_local`]), and how many rows could not be
/// read. Valid from `CostFinalize`, final from `InstallValidate`.
fn package_files(install: MSIHANDLE) -> Result<(Vec<PackageFile>, usize), String> {
    files_of(install, pending_ops::stays_local)
}

/// Every file of the package whose component's states, before and after, are `wanted`.
fn files_of(
    install: MSIHANDLE,
    wanted: impl Fn(INSTALLSTATE, INSTALLSTATE) -> bool,
) -> Result<(Vec<PackageFile>, usize), String> {
    let query = wide(pending_ops::FILES_QUERY);
    // SAFETY: MSI handle calls on null-terminated strings that outlive them;
    // every handle is closed by its guard, the view's after `MsiViewClose`.
    unsafe {
        let db = Handle(MsiGetActiveDatabase(install));
        if db.0 == 0 {
            return Err("the install has no active database".to_string());
        }
        let mut view: MSIHANDLE = 0;
        let rc = MsiDatabaseOpenViewW(db.0, query.as_ptr(), &mut view);
        if rc != ERROR_SUCCESS {
            return Err(format!("opening the File table failed (error {rc})"));
        }
        let view = Handle(view);
        let rc = MsiViewExecute(view.0, 0);
        if rc != ERROR_SUCCESS {
            return Err(format!("reading the File table failed (error {rc})"));
        }
        let (mut files, mut unread) = (Vec::new(), 0usize);
        let outcome = loop {
            let mut row: MSIHANDLE = 0;
            match MsiViewFetch(view.0, &mut row) {
                ERROR_SUCCESS => {}
                ERROR_NO_MORE_ITEMS => break Ok(()),
                rc => break Err(format!("reading the File table failed (error {rc})")),
            }
            let row = Handle(row);
            let field = |i: u32| msi_string(|buf, len| MsiRecordGetStringW(row.0, i, buf, len));
            let (Some(name), Some(component), Some(directory)) = (field(1), field(2), field(3))
            else {
                unread += 1;
                continue;
            };
            let component = wide(&component);
            let (mut installed, mut action): (INSTALLSTATE, INSTALLSTATE) = (0, 0);
            if MsiGetComponentStateW(install, component.as_ptr(), &mut installed, &mut action)
                != ERROR_SUCCESS
            {
                unread += 1;
                continue;
            }
            if !wanted(installed, action) {
                continue;
            }
            let directory = wide(&directory);
            match msi_string(|buf, len| MsiGetTargetPathW(install, directory.as_ptr(), buf, len)) {
                Some(dir) if !dir.is_empty() => files.push(PackageFile {
                    path: pending_ops::file_path(&dir, pending_ops::long_name(&name)),
                    key: field(4).unwrap_or_default(),
                    version: field(5).unwrap_or_default(),
                    name,
                }),
                _ => unread += 1,
            }
        };
        MsiViewClose(view.0);
        outcome.map(|()| (files, unread))
    }
}

fn list(install: MSIHANDLE) -> u32 {
    let (files, unread) = match installed_files(install) {
        Ok(found) => found,
        Err(why) => {
            log(install, &format!("list: {why}; nothing will be spared"));
            return ERROR_SUCCESS;
        }
    };
    if unread > 0 {
        log(
            install,
            &format!(
                "list: {unread} rows of the File table could not be read; they are not spared"
            ),
        );
    }
    // The deferred action's CustomActionData: the only property it can read.
    let rc = set_property(
        install,
        pending_ops::SPARE_ACTION,
        &pending_ops::join_list(&files),
    );
    if rc != ERROR_SUCCESS {
        log(
            install,
            &format!("list: handing the files on failed (error {rc}); nothing will be spared"),
        );
        return ERROR_SUCCESS;
    }
    log(
        install,
        &format!("list: {} files stay installed", files.len()),
    );
    list_older(install, &files);
    ERROR_SUCCESS
}

/// #5113 — the replacements of `files` that are pending already, so that an
/// EARLIER install left: handed to [`DropOlderReplacements`], and to
/// [`DropFinishedReplacements`] for a run over the installed product. Where there
/// is none, neither property is set, and the MSI schedules neither action.
///
/// #5128 — and to [`SpareInstalledFilesOnRollback`] the files a rollback puts back
/// ([`pending_ops::rollback_files`]); on a first install there is none.
fn list_older(install: MSIHANDLE, files: &[String]) {
    let key = match session_manager(KEY_QUERY_VALUE) {
        Ok(key) => key,
        Err(rc) => {
            log(
                install,
                &format!(
                    "list: opening the Session Manager key failed (error {rc}); a replacement an earlier install left stays, and a rollback spares nothing"
                ),
            );
            return;
        }
    };
    needless_restart::remember(install, &key);
    let [first, second] = pending_ops::VALUES.map(|value| match boot_values::read(&key, value) {
        Ok(Stored::Units(units)) => units,
        Ok(Stored::Absent | Stored::Foreign(_)) => Vec::new(),
        Err(rc) => {
            log(
                install,
                &format!(
                    "list: reading {value} failed (error {rc}); a replacement an earlier install left there stays"
                ),
            );
            Vec::new()
        }
    });
    let values = [&first[..], &second[..]];
    let older = values.map(|units| pending_ops::replacements_of(units, files));
    let older = older.concat();
    for (src, dst) in &older {
        log(
            install,
            &format!("list: pending from before this install: {src} onto {dst}"),
        );
    }
    for path in pending_ops::doomed(values, files) {
        log(
            install,
            &format!(
                "list: a delete of {path} was pending before this install; a rollback leaves it"
            ),
        );
    }
    let put_back = pending_ops::rollback_files(values, files, &older, |file| {
        std::path::Path::new(file).is_file()
    });
    for (action, value) in [
        (
            pending_ops::OLDER_ACTION,
            pending_ops::join_replacements(&older),
        ),
        (
            pending_ops::FINISHED_ACTION,
            pending_ops::join_replacements(&older),
        ),
        (
            pending_ops::SPARE_ROLLBACK_ACTION,
            pending_ops::join_list(&put_back),
        ),
    ] {
        if value.is_empty() {
            continue;
        }
        let rc = set_property(install, action, &value);
        if rc != ERROR_SUCCESS {
            log(
                install,
                &format!("list: handing them to {action} failed (error {rc}); it will not run"),
            );
        }
    }
}

/// Plan one value and write it back, and say so in lines that start with
/// `action`. `nothing` is the line for a value that stays as it is.
fn rewrite_in(
    install: MSIHANDLE,
    key: &Key,
    value: &str,
    action: &str,
    nothing: &str,
    plan: impl Fn(&[u16]) -> Result<Change, pending_ops::Malformed>,
) {
    let say = &mut |_, line: String| log(install, &format!("{action}: {line}"));
    boot_values::rewrite(key, value, nothing, say, plan);
}

/// What [`pending_ops::plan`] or [`pending_ops::plan_rollback`] did with the
/// deletes, a line each.
fn deletes_said(plan: &pending_ops::Plan, value: &str) -> Vec<String> {
    let kept = plan.replaced.iter().map(|kept| {
        format!("kept the delete of {kept} in {value}: a later operation puts a file there")
    });
    let dropped = plan
        .dropped
        .iter()
        .map(|dropped| format!("dropped the delete of {dropped} from {value}"));
    let moved = plan.moved.iter().map(|moved| {
        format!("put the delete of {moved} in {value} in front of the older replacement")
    });
    kept.chain(dropped).chain(moved).collect()
}

/// How a value's deletes are sorted out: [`pending_ops::plan`], or in a
/// rollback [`pending_ops::plan_rollback`].
type SortOut =
    fn(&[u16], &[String], &[String]) -> Result<pending_ops::Plan, pending_ops::Malformed>;

fn spare(install: MSIHANDLE, sort_out: SortOut) -> u32 {
    let listed = pending_ops::split_list(&property(install, "CustomActionData"));
    if listed.is_empty() {
        log(install, "spare: no file was listed; nothing to check");
        return ERROR_SUCCESS;
    }
    let key = match session_manager(KEY_QUERY_VALUE | KEY_SET_VALUE) {
        Ok(key) => key,
        Err(rc) => {
            log(
                install,
                &format!(
                    "spare: opening the Session Manager key failed (error {rc}); nothing spared"
                ),
            );
            return ERROR_SUCCESS;
        }
    };
    log(
        install,
        &format!(
            "spare: checking the boot-time deletes for {} files that stay",
            listed.len()
        ),
    );
    // Which of the two values the session manager runs first is not ours to
    // know, so a rename onto a file in either one keeps a delete in the other.
    let renamed = pending_ops::VALUES.map(|value| match boot_values::read(&key, value) {
        Ok(Stored::Units(units)) => pending_ops::renamed_onto(&units),
        _ => Vec::new(),
    });
    for (at, value) in pending_ops::VALUES.iter().enumerate() {
        rewrite_in(
            install,
            &key,
            value,
            "spare",
            "holds no delete of a file that stays",
            |stored| {
                let plan = sort_out(stored, &listed, &renamed[1 - at])?;
                Ok(Change {
                    said: deletes_said(&plan, value),
                    left: plan.left,
                    rewritten: plan.rewritten,
                })
            },
        );
    }
    ERROR_SUCCESS
}

/// Whether two files are the same, byte for byte. An error where another
/// program has one of them open past `until`, as for any that cannot be read.
fn same_file(one: &str, two: &str, until: no_wait::Deadline) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader};
    let open = |path: &str| -> std::io::Result<(u64, BufReader<no_wait::Twice>)> {
        let file = no_wait::open_to_read(std::path::Path::new(path), until)?;
        Ok((
            file.metadata()?.len(),
            BufReader::with_capacity(1 << 20, file),
        ))
    };
    let ((size, mut one), (other, mut two)) = (open(one)?, open(two)?);
    if size != other {
        return Ok(false);
    }
    loop {
        let (a, b) = (one.fill_buf()?, two.fill_buf()?);
        let n = a.len().min(b.len());
        if n == 0 {
            return Ok(a.len() == b.len());
        }
        if a[..n] != b[..n] {
            return Ok(false);
        }
        one.consume(n);
        two.consume(n);
    }
}

/// What the copy of a pending replacement is now ([`pending_ops::CopyNow`]).
/// One of the two that cannot be read is another file: the replacement stays.
fn copy_now(
    (src, dst): &pending_ops::Replacement,
    until: no_wait::Deadline,
) -> pending_ops::CopyNow {
    let (src, dst) = (pending_ops::normalize(src), pending_ops::normalize(dst));
    match same_file(&src, &dst, until) {
        Ok(true) => pending_ops::CopyNow::Same,
        _ if pending_ops::is_gone(&src) => pending_ops::CopyNow::Gone,
        _ => pending_ops::CopyNow::Other,
    }
}

/// #5133 — the replacements that have nothing left to do once a run over the
/// installed product is through, out of both values.
fn drop_finished(install: MSIHANDLE) -> u32 {
    let older = pending_ops::split_replacements(&property(install, "CustomActionData"));
    let until = no_wait::Deadline::for_a_start();
    let finished = pending_ops::finished(&older, |pair| copy_now(pair, until));
    for (src, dst) in older.iter().filter(|r| !finished.contains(r)) {
        log(
            install,
            &format!("finished: {dst} is another file than {src}, which stays for the boot"),
        );
    }
    drop_replacements(install, "finished", &finished)
}

/// #5113 — the replacements an earlier install left, out of both values.
fn drop_older(install: MSIHANDLE) -> u32 {
    let older = pending_ops::split_replacements(&property(install, "CustomActionData"));
    drop_replacements(install, "older", &older)
}

fn drop_replacements(install: MSIHANDLE, action: &str, older: &[pending_ops::Replacement]) -> u32 {
    if older.is_empty() {
        log(
            install,
            &format!("{action}: no replacement was listed; nothing to do"),
        );
        return ERROR_SUCCESS;
    }
    let key = match session_manager(KEY_QUERY_VALUE | KEY_SET_VALUE) {
        Ok(key) => key,
        Err(rc) => {
            log(
                install,
                &format!(
                    "{action}: opening the Session Manager key failed (error {rc}); the older replacements stay"
                ),
            );
            return ERROR_SUCCESS;
        }
    };
    for (at, value) in pending_ops::VALUES.iter().enumerate() {
        // Read here and not before the loop: the first round has changed it.
        let other = match boot_values::read(&key, pending_ops::VALUES[1 - at]) {
            Ok(Stored::Units(units)) => units,
            _ => Vec::new(),
        };
        rewrite_in(
            install,
            &key,
            value,
            action,
            "holds nothing an earlier install left for these files",
            |stored| {
                let found = pending_ops::drop_older(stored, &other, older)?;
                let mut said: Vec<String> = found
                    .renames
                    .iter()
                    .map(|((src, dst), discard)| {
                        let copy = if *discard {
                            "the next boot deletes that copy"
                        } else {
                            "the file it names stays where it is"
                        };
                        format!("dropped the rename of {src} onto {dst} from {value}; {copy}")
                    })
                    .collect();
                said.extend(deletes_said(&found.plan, value));
                Ok(Change {
                    said,
                    left: found.plan.left,
                    rewritten: found.plan.rewritten,
                })
            },
        );
    }
    ERROR_SUCCESS
}

/// #4196 — immediate, after `InstallValidate`, on every run but an uninstall:
/// the full path of every file that stays installed when this run ends, handed
/// to [`SpareInstalledFiles`] as its `CustomActionData`. msiexec calls it with
/// the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn ListInstalledFiles(install: MSIHANDLE) -> u32 {
    guarded(install, "list", "nothing will be spared", || list(install))
}

/// #4196 — deferred, as LocalSystem, after `InstallFiles`, on every run but an
/// uninstall (#5494: in the per-user package with the rights of the person who started
/// the run): takes the boot-time deletes of the listed files out of the
/// session manager's pending operations ([`pending_ops::plan`]), whoever held
/// the file when Windows Installer scheduled them. msiexec calls it with the
/// install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn SpareInstalledFiles(install: MSIHANDLE) -> u32 {
    guarded(install, "spare", "nothing spared", || {
        spare(install, pending_ops::plan)
    })
}

/// #5113 — rollback, as LocalSystem, right before Windows Installer undoes the
/// old product's removal: puts this install's own deletes in front of an older
/// replacement ([`pending_ops::plan_rollback`]). That undo takes the first delete
/// of the path back, which would be the older replacement's.
///
/// #5128 — and takes them out where there is none. By then the new files' own
/// removal is through, so the delete of one that was held in just that moment is
/// there to be found, and the old file comes to its path right after. msiexec calls
/// it with the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn SpareInstalledFilesOnRollback(install: MSIHANDLE) -> u32 {
    guarded(install, "spare", "nothing spared", || {
        spare(install, pending_ops::plan_rollback)
    })
}

/// #5113 — commit, as LocalSystem, so only once the install has succeeded, on
/// a first install or an upgrade: takes out the replacements that were pending
/// for its files before it started ([`pending_ops::drop_older`]). Each would put
/// an older file over a new one at the next boot. msiexec calls it with the
/// install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn DropOlderReplacements(install: MSIHANDLE) -> u32 {
    guarded(install, "older", "the older replacements stay", || {
        drop_older(install)
    })
}

/// #5133 — commit, as LocalSystem, after a run over the installed product: takes
/// out what waited for the boot where the file at the path is that copy already, as
/// after the run that finishes a held update ([`pending_ops::finished`]). msiexec
/// calls it with the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn DropFinishedReplacements(install: MSIHANDLE) -> u32 {
    guarded(install, "finished", "what waits for the boot stays", || {
        drop_finished(install)
    })
}

mod leftovers;
mod needless_restart;
mod per_user;
pub use leftovers::{PlanSweep, SweepLeftovers};
pub use per_user::{
    ClearFilesAside, HideFilesFromLook, LookFirst, MoveFilesAside, PutFilesBackOnRollback,
    SettleFilesAside, ShowFilesAfterLook, StopOverAHeldFile,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pending_ops::CopyNow;

    /// The file at the path against the copy that waits, as `MoveFileEx` names
    /// both: the same bytes, another file of that size, and no copy at all.
    #[test]
    fn a_copy_is_the_file_at_the_path_only_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("roomler-copy-now-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let named = |name: &str| format!(r"*1\??\{}\{name}", dir.display());
        let (exe, copy) = (dir.join("roomlerd.exe"), dir.join("TBM1.tmp"));
        let pair = (named("TBM1.tmp"), named("roomlerd.exe"));
        let copy_now = |pair: &_| super::copy_now(pair, no_wait::Deadline::for_a_start());
        // Over more than one buffer of the comparison.
        let mut bytes: Vec<u8> = (0..(3 << 20) + 7).map(|n: u32| (n % 251) as u8).collect();
        std::fs::write(&exe, &bytes).unwrap();
        assert_eq!(copy_now(&pair), CopyNow::Gone);
        std::fs::write(&copy, &bytes).unwrap();
        assert_eq!(copy_now(&pair), CopyNow::Same);
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&copy, &bytes).unwrap();
        assert_eq!(copy_now(&pair), CopyNow::Other);
        std::fs::write(&copy, &bytes[..7]).unwrap();
        assert_eq!(copy_now(&pair), CopyNow::Other);
        // Nothing at the path, and a copy that is: it is what puts a file there.
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(copy_now(&pair), CopyNow::Other);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Our program never waits for another program that has a file open: with
    /// either of the two in use, the replacement stays, and the commit goes on.
    #[test]
    fn a_copy_in_use_is_not_waited_for_and_its_replacement_stays() {
        use roomler_no_wait::test_support::{Holder, Kind, within};
        let dir = std::env::temp_dir().join(format!("roomler-copy-in-use-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let named = |name: &str| format!(r"*1\??\{}\{name}", dir.display());
        for name in ["TBM1.tmp", "roomlerd.exe"] {
            std::fs::write(dir.join(name), "the same").unwrap();
        }
        let pair = (named("TBM1.tmp"), named("roomlerd.exe"));
        for name in ["TBM1.tmp", "roomlerd.exe"] {
            for kind in Kind::STOP_A_READ {
                let holder = Holder::of(&dir.join(name), kind);
                let of = pair.clone();
                let now = within(std::time::Duration::from_secs(5), move || {
                    copy_now(&of, no_wait::Deadline::for_a_start())
                });
                drop(holder);
                assert_eq!(now, Some(CopyNow::Other), "{name}, {kind:?}");
            }
        }
        let now = copy_now(&pair, no_wait::Deadline::for_a_start());
        assert_eq!(now, CopyNow::Same);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
