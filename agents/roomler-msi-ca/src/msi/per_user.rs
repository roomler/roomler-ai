// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5367, #5355, #5631, #5633 — the per-user package's own steps on this machine: the look
//! before anything changes ([`look`]), and our files out of the way of the copy and of
//! Windows Installer's own look ([`aside`]).
//! All of them run as the person who started the run, with that person's rights.

use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::ERROR_INSTALL_USEREXIT;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLMESSAGE_ERROR, MSIFILEHASHINFO, MsiGetFileHashW, MsiGetFileVersionW, MsiRecordGetInteger,
};

use super::*;
use crate::aside::{self, Aside, Files, HIDDEN_PROPERTY};
use crate::look::{self, Answer, Held, Place};
use crate::stop_first::Machine as _;

/// What each step has for files that another program has open, all of them together.
const MOVE_BOUND: Duration = Duration::from_secs(20);
const SETTLE_BOUND: Duration = Duration::from_secs(5);
const CLEAR_BOUND: Duration = Duration::from_secs(3);
/// How long another program has to let go of a file before Windows Installer looks, and how
/// long the files may then take to be out of its sight.
const LET_GO_BOUND: Duration = Duration::from_secs(5);
const HIDE_BOUND: Duration = Duration::from_secs(1);
/// How long the version or the content of a file that is there may take to read.
const READ_BOUND: Duration = Duration::from_secs(5);

/// The disk, for one step.
struct Disk {
    install: MSIHANDLE,
    until: no_wait::Deadline,
}

impl Files for Disk {
    fn is_there(&self, path: &str) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        no_wait::rename_by_path(Path::new(from), Path::new(to), self.until)
            .map_err(|e| e.to_string())
    }
    fn remove(&self, path: &str) -> Result<(), String> {
        no_wait::remove_by_path(Path::new(path), self.until).map_err(|e| e.to_string())
    }
    fn names(&self, folder: &str) -> Vec<String> {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    }
    fn log(&self, line: &str) {
        log(self.install, line);
    }
}

/// One of the deferred steps: its files from `CustomActionData`, and `act` on them.
fn step(install: MSIHANDLE, bound: Duration, act: impl FnOnce(&Disk, &Aside)) -> u32 {
    let until = no_wait::Deadline::after(bound);
    match Aside::decode(&property(install, "CustomActionData")) {
        Some(run) => act(&Disk { install, until }, &run),
        None => log(install, "aside: no files were handed on; nothing done"),
    }
    ERROR_SUCCESS
}

/// The files of one run, with a mark that is new on this disk.
fn marked(install: MSIHANDLE, files: &[PackageFile]) -> Aside {
    let disk = Disk {
        install,
        until: no_wait::Deadline::one_ask(),
    };
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let mut run = Aside {
        mark: since.map_or(1, |since| since.as_millis() as u32),
        files: files.iter().map(|file| file.path.clone()).collect(),
    };
    let taken = |run: &Aside| {
        let mut files = run.files.iter();
        files.any(|file| disk.is_there(&aside::aside(file, run.mark)))
    };
    while taken(&run) {
        run.mark = run.mark.wrapping_add(2);
    }
    run
}

/// The files of this run for the steps behind it.
fn hand_on(install: MSIHANDLE, files: &[PackageFile]) {
    let value = marked(install, files).encode();
    for action in aside::ACTIONS {
        let rc = set_property(install, action, &value);
        if rc != ERROR_SUCCESS {
            log(
                install,
                &format!("look: handing the files to {action} failed (error {rc})"),
            );
        }
    }
}

/// Who holds the package's files, asked on this machine.
struct Here<'a> {
    install: MSIHANDLE,
    began: Instant,
    files: &'a [PackageFile],
    live: service::Live<'a>,
}

impl Place for Here<'_> {
    fn now(&self) -> Duration {
        self.began.elapsed()
    }
    fn sleep(&self, how_long: Duration) {
        std::thread::sleep(how_long);
    }
    fn log(&self, line: &str) {
        log(self.install, line);
    }
    fn launcher(&self) -> bool {
        self.live.launcher().is_some()
    }
    fn can_leave_it(&self) -> bool {
        session_manager(KEY_SET_VALUE).is_ok()
    }
    fn held(&self) -> Vec<Held> {
        let held = self.files.iter().filter(|file| is_held(&file.path));
        held.filter(|file| replaced(self.install, file))
            .map(|file| Held {
                file: pending_ops::long_name(&file.name).to_string(),
                by: self.live.others_at(&file.path),
            })
            .collect()
    }
    fn what(&self) -> &'static str {
        if property(self.install, "REINSTALL").is_empty() {
            look::UPDATED
        } else {
            look::REPAIRED
        }
    }
    fn ask(&self, question: &str) -> Answer {
        const MB_RETRYCANCEL: i32 = 0x5;
        const MB_ICONWARNING: i32 = 0x30;
        const IDRETRY: i32 = 4;
        let template = wide("[1]");
        let text = wide(question);
        // SAFETY: as in `log`. A run without windows answers at once, with no button.
        let said = unsafe {
            let record = Handle(MsiCreateRecord(1));
            if record.0 == 0 {
                return Answer::GiveUp;
            }
            MsiRecordSetStringW(record.0, 0, template.as_ptr());
            MsiRecordSetStringW(record.0, 1, text.as_ptr());
            let kind = INSTALLMESSAGE_ERROR | MB_RETRYCANCEL | MB_ICONWARNING;
            MsiProcessMessage(self.install, kind, record.0)
        };
        if said == IDRETRY {
            Answer::Again
        } else {
            Answer::GiveUp
        }
    }
}

/// Whether another program has the file open and does not share its deletion, so that
/// nobody can rename it. A program that runs from it does. Asked once, without a wait.
fn is_held(path: &str) -> bool {
    let asked = no_wait::open_itself(Path::new(path), DELETE, no_wait::Deadline::one_ask());
    asked.is_err_and(|e| no_wait::is_held(&e))
}

/// Whether the copy replaces `file` where one is at its path ([`look::replaces`]). A
/// file that cannot be read counts as one that it does.
fn replaced(install: MSIHANDLE, file: &PackageFile) -> bool {
    let path = file.path.clone();
    let new = (!file.version.is_empty()).then(|| file.version.clone());
    let packed = if new.is_none() {
        hash_in_package(install, &file.key)
    } else {
        None
    };
    let mode = property(install, "REINSTALLMODE");
    // On a thread of its own: these two open the file as any program does, and wait for
    // one that has it.
    let read = service::within(
        READ_BOUND,
        move || {
            let there = version_of(&path);
            let same = there.is_none() && packed.is_some() && hash_of(&path) == packed;
            Ok(look::replaces(
                &mode,
                there.as_deref(),
                new.as_deref(),
                same,
            ))
        },
        || (),
    );
    read.unwrap_or(true)
}

pub(super) fn version_of(path: &str) -> Option<String> {
    let path = wide(path);
    // SAFETY: a null-terminated path that outlives the calls, and a buffer with its
    // length; no language is asked for.
    let version = msi_string(|buf, len| unsafe {
        MsiGetFileVersionW(path.as_ptr(), buf, len, ptr::null_mut(), ptr::null_mut())
    });
    version.filter(|version| !version.is_empty())
}

fn hash_of(path: &str) -> Option<[u32; 4]> {
    let path = wide(path);
    let mut hash = MSIFILEHASHINFO {
        dwFileHashInfoSize: std::mem::size_of::<MSIFILEHASHINFO>() as u32,
        dwData: [0; 4],
    };
    // SAFETY: a null-terminated path, and a struct that names its own size.
    let rc = unsafe { MsiGetFileHashW(path.as_ptr(), 0, &mut hash) };
    (rc == ERROR_SUCCESS).then_some(hash.dwData)
}

/// What the package says of the content of a file without a version.
fn hash_in_package(install: MSIHANDLE, key: &str) -> Option<[u32; 4]> {
    let query = wide(&format!(
        "SELECT `HashPart1`, `HashPart2`, `HashPart3`, `HashPart4` FROM `MsiFileHash` \
         WHERE `File_`='{key}'"
    ));
    // SAFETY: as in `package_files`.
    unsafe {
        let db = Handle(MsiGetActiveDatabase(install));
        let mut view: MSIHANDLE = 0;
        if MsiDatabaseOpenViewW(db.0, query.as_ptr(), &mut view) != ERROR_SUCCESS {
            return None;
        }
        let view = Handle(view);
        let mut row: MSIHANDLE = 0;
        if MsiViewExecute(view.0, 0) != ERROR_SUCCESS
            || MsiViewFetch(view.0, &mut row) != ERROR_SUCCESS
        {
            return None;
        }
        let row = Handle(row);
        let hash = [1, 2, 3, 4].map(|part| MsiRecordGetInteger(row.0, part) as u32);
        MsiViewClose(view.0);
        Some(hash)
    }
}

fn look_first(install: MSIHANDLE) -> u32 {
    let files = match package_files(install) {
        Ok((files, _)) => files,
        Err(why) => {
            log(install, &format!("look: {why}; the run goes on as before"));
            return ERROR_SUCCESS;
        }
    };
    hand_on(install, &files);
    let daemon = files.iter().find(|file| file.path.ends_with(DAEMON));
    let nothing_registered = ["Installed", "WIX_UPGRADE_DETECTED"]
        .iter()
        .all(|name| property(install, name).is_empty());
    let disk = Disk {
        install,
        until: no_wait::Deadline::one_ask(),
    };
    if nothing_registered && daemon.is_some_and(|file| aside::is_here(&disk, &file.path)) {
        set_property(install, look::UNLISTED_PROPERTY, "1");
        log(
            install,
            "look: Roomler is here and Windows Installer has no record of it: it is treated as an older version",
        );
    }
    let say = |line: &str| log(install, line);
    let remember = |_| Ok(());
    let client = property(install, "CLIENTPROCESSID").parse().ok();
    let paths = files.iter().map(|file| file.path.clone()).collect();
    let here = Here {
        install,
        began: Instant::now(),
        files: &files,
        live: service::Live::new(paths, client, &say, &remember),
    };
    let held = look::look(&here);
    if !held.is_empty() {
        set_property(install, look::HELD_PROPERTY, &look::names(&held));
    }
    ERROR_SUCCESS
}

const DAEMON: &str = "\\roomlerd.exe";

/// The files out of Windows Installer's sight, all of them or none ([`aside::hide`]).
fn hide_files(install: MSIHANDLE) -> u32 {
    let stay = |why: &str| {
        log(
            install,
            &format!("hide: Windows Installer looks at our files where they are: {why}"),
        );
        ERROR_SUCCESS
    };
    let files = match files_of(install, |_, _| true) {
        Ok((files, _)) => files,
        Err(why) => return stay(&why),
    };
    let run = marked(install, &files);
    let disk = Disk {
        install,
        until: no_wait::Deadline::after(HIDE_BOUND),
    };
    aside::mend(&disk, &run);
    // A silent run is asked nothing, so nothing has to be hidden in it.
    if property(install, "UILevel") == "2" {
        return ERROR_SUCCESS;
    }
    let began = Instant::now();
    while let Some(held) = files.iter().find(|file| is_held(&file.path)) {
        if began.elapsed() >= LET_GO_BOUND {
            let say = |line: &str| log(install, line);
            let remember = |_| Ok(());
            let live = service::Live::new(run.files.clone(), None, &say, &remember);
            let name = pending_ops::long_name(&held.name).to_string();
            let by = live.others_at(&held.path);
            return stay(&look::words(&[Held { file: name, by }]));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // Before the first file moves: what runs as the install ends goes by it.
    let rc = set_property(install, HIDDEN_PROPERTY, &run.encode());
    if rc != ERROR_SUCCESS {
        return stay(&format!("handing them on failed (error {rc})"));
    }
    let disk = Disk {
        install,
        until: no_wait::Deadline::after(HIDE_BOUND),
    };
    match aside::hide(&disk, &run) {
        Ok(hidden) => log(
            install,
            &format!(
                "hide: {hidden} files are out of Windows Installer's look, and our programs run on"
            ),
        ),
        Err(why) => {
            show_files(install);
            return stay(&why);
        }
    }
    ERROR_SUCCESS
}

/// What [`hide_files`] has hidden is back under its own names.
fn show_files(install: MSIHANDLE) -> u32 {
    let Some(run) = Aside::decode(&property(install, HIDDEN_PROPERTY)) else {
        return ERROR_SUCCESS;
    };
    let disk = Disk {
        install,
        until: no_wait::Deadline::after(MOVE_BOUND),
    };
    aside::put_back(&disk, &run);
    // Otherwise the property stays, and a run that ends here tries it once more.
    if aside::all_back(&disk, &run) {
        set_property(install, HIDDEN_PROPERTY, "");
    }
    ERROR_SUCCESS
}

/// #5633 — immediate, right before `InstallValidate`, on an uninstall and a repair: what a
/// run that was cut off left aside goes back, for the steps behind it run our program.
/// Then, with windows: Windows Installer finds no file of ours in use, so it asks nobody to
/// close our own programs, and none of them is stopped for it. msiexec calls it with the
/// install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn HideFilesFromLook(install: MSIHANDLE) -> u32 {
    guarded(install, "hide", "files may still be aside", || {
        hide_files(install)
    })
}

/// #5633 — immediate, right behind `InstallValidate`, and as an install ends in an error or
/// is cancelled while the files are hidden. msiexec calls it with the install session's
/// handle.
#[unsafe(no_mangle)]
pub extern "system" fn ShowFilesAfterLook(install: MSIHANDLE) -> u32 {
    guarded(install, "hide", "files may still be aside", || {
        show_files(install)
    })
}

/// #5367 — immediate, before `InstallValidate`, on every run but an uninstall (a repair
/// since #5631): whether another program is in the way of the copy ([`look::look`]), and the
/// files for the steps behind it. It fails nothing: a run that it ends,
/// [`StopOverAHeldFile`] ends. msiexec calls it with the install session's handle.
#[unsafe(no_mangle)]
pub extern "system" fn LookFirst(install: MSIHANDLE) -> u32 {
    guarded(install, "look", "the run goes on as before", || {
        look_first(install)
    })
}

/// #5367 — immediate, behind [`LookFirst`] and only where that one found a held file:
/// ends the run as cancelled, before anything is changed. It is the one step of this DLL
/// that ends a run, and it is not run where the DLL does not load.
#[unsafe(no_mangle)]
pub extern "system" fn StopOverAHeldFile(install: MSIHANDLE) -> u32 {
    let held = property(install, look::HELD_PROPERTY);
    if held.is_empty() {
        return ERROR_SUCCESS;
    }
    log(
        install,
        &format!("look: the run ends here, because another program has {held} open"),
    );
    ERROR_INSTALL_USEREXIT
}

/// #5367 — deferred, right before `InstallFiles` ([`aside::move_aside`]).
#[unsafe(no_mangle)]
pub extern "system" fn MoveFilesAside(install: MSIHANDLE) -> u32 {
    guarded(install, "aside", "the files stay where they are", || {
        step(install, MOVE_BOUND, aside::move_aside)
    })
}

/// #5367 — the rollback of [`MoveFilesAside`] ([`aside::put_back`]).
#[unsafe(no_mangle)]
pub extern "system" fn PutFilesBackOnRollback(install: MSIHANDLE) -> u32 {
    guarded(install, "aside", "files may still be aside", || {
        step(install, MOVE_BOUND, aside::put_back)
    })
}

/// #5367 — deferred, right after `InstallFiles` ([`aside::settle`]).
#[unsafe(no_mangle)]
pub extern "system" fn SettleFilesAside(install: MSIHANDLE) -> u32 {
    guarded(install, "aside", "files may still be aside", || {
        step(install, SETTLE_BOUND, aside::settle)
    })
}

/// #5367 — commit ([`aside::clear`]).
#[unsafe(no_mangle)]
pub extern "system" fn ClearFilesAside(install: MSIHANDLE) -> u32 {
    guarded(install, "aside", "files aside stay", || {
        step(install, CLEAR_BOUND, aside::clear)
    })
}
