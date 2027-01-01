// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5367 — the installer's steps leave no thread of their own behind.
//!
//! msiexec loads the DLL for a step, unloads it as soon as the step has returned, and goes
//! on. A thread of the DLL's that is still there then runs in code that is gone. So this is
//! the DLL itself, loaded and unloaded as msiexec does it, and each step that changes a
//! file is called with a session of Windows Installer's own.
#![cfg(windows)]

use std::ffi::CString;
use std::ops::Range;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::{mem, ptr};

use roomler_msi_ca::aside::{self, Aside};
use roomler_msi_ca::sweep::{self, Plan};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationThread, ThreadQuerySetWin32StartAddress,
};
use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, HMODULE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLUILEVEL_NONE, MSIDBOPEN_CREATE, MSIHANDLE, MsiCloseHandle, MsiDatabaseCommit,
    MsiDatabaseOpenViewW, MsiGetSummaryInformationW, MsiOpenDatabaseW, MsiOpenPackageExW,
    MsiSetInternalUI, MsiSetPropertyW, MsiSummaryInfoPersist, MsiSummaryInfoSetPropertyW,
    MsiViewExecute,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenThread, THREAD_QUERY_INFORMATION,
};

const DLL: &str = "roomler_msi_ca.dll";

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// The DLL that cargo built for this very test, beside it.
fn dll() -> PathBuf {
    let here = std::env::current_exe().expect("this program's path");
    let dll = here.with_file_name(DLL);
    assert!(dll.is_file(), "{} was not built", dll.display());
    dll
}

/// A session over a package with nothing in it: what a step is called with.
struct Session(MSIHANDLE);

impl Session {
    fn over(package: &Path) -> Self {
        const LPSTR: u32 = 30;
        const I2: u32 = 2;
        const I4: u32 = 3;
        const IGNORE_THIS_COMPUTER: u32 = 1;
        let path = wide(package);
        let guid = "{6E0A3E5B-7C0D-4C6B-9C55-5D2B8F1A5367}";
        let texts = [
            (7, "x64;1033"),
            (9, "{6E0A3E5B-7C0D-4C6B-9C55-5D2B8F1A5368}"),
        ];
        let ok = |rc: u32, what: &str| assert_eq!(rc, 0, "{what}: error {rc}");
        // SAFETY: MSI calls on null-terminated strings that outlive them, and on handles
        // that this function opened itself.
        unsafe {
            MsiSetInternalUI(INSTALLUILEVEL_NONE, ptr::null_mut());
            let (mut db, mut about, mut session) = (0, 0, 0);
            ok(
                MsiOpenDatabaseW(path.as_ptr(), MSIDBOPEN_CREATE, &mut db),
                "a new package",
            );
            let run = |sql: &str| {
                let mut view = 0;
                ok(MsiDatabaseOpenViewW(db, wide(sql).as_ptr(), &mut view), sql);
                ok(MsiViewExecute(view, 0), sql);
                MsiCloseHandle(view);
            };
            run(
                "CREATE TABLE `Property` (`Property` CHAR(72) NOT NULL, `Value` CHAR(0) \
                 NOT NULL LOCALIZABLE PRIMARY KEY `Property`)",
            );
            for (name, value) in [
                ("ProductCode", guid),
                ("ProductName", "nothing"),
                ("ProductVersion", "1.0.0"),
                ("ProductLanguage", "1033"),
                ("Manufacturer", "nobody"),
            ] {
                run(&format!(
                    "INSERT INTO `Property` (`Property`, `Value`) VALUES ('{name}', '{value}')"
                ));
            }
            ok(
                MsiGetSummaryInformationW(db, ptr::null(), 5, &mut about),
                "its summary",
            );
            let none = ptr::null_mut();
            for (id, text) in texts {
                let text = wide(text);
                let rc = MsiSummaryInfoSetPropertyW(about, id, LPSTR, 0, none, text.as_ptr());
                ok(rc, "its summary");
            }
            // The code page, the schema and the kind of its source.
            for (id, kind, value) in [(1, I2, 1252), (14, I4, 500), (15, I4, 2)] {
                let rc = MsiSummaryInfoSetPropertyW(about, id, kind, value, none, ptr::null());
                ok(rc, "its summary");
            }
            ok(MsiSummaryInfoPersist(about), "its summary");
            MsiCloseHandle(about);
            ok(MsiDatabaseCommit(db), "the package");
            MsiCloseHandle(db);
            ok(
                MsiOpenPackageExW(path.as_ptr(), IGNORE_THIS_COMPUTER, &mut session),
                "a session",
            );
            Self(session)
        }
    }

    fn hand_on(&self, value: &str) {
        self.set("CustomActionData", value);
    }

    fn set(&self, name: &str, value: &str) {
        let (name, value) = (wide(name), wide(value));
        // SAFETY: null-terminated strings that outlive the call, and an open session.
        let rc = unsafe { MsiSetPropertyW(self.0, name.as_ptr(), value.as_ptr()) };
        assert_eq!(rc, 0, "handing it on");
    }

    /// One step as msiexec runs it: the DLL comes, the step is called, the DLL goes.
    fn run(&self, step: &str) {
        let (path, name) = (wide(dll()), wide(DLL));
        let entry = CString::new(step).expect("a name");
        // SAFETY: a library of our own, whose entry points take a session and answer a
        // number; it is not used any more once it is freed.
        unsafe {
            let dll = LoadLibraryW(path.as_ptr());
            assert!(!dll.is_null(), "{step}: the DLL does not load");
            let entry = GetProcAddress(dll, entry.as_ptr().cast())
                .unwrap_or_else(|| panic!("the DLL has no {step}"));
            let entry = mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(MSIHANDLE) -> u32,
            >(entry);
            assert_eq!(entry(self.0), 0, "{step}");
            let left = threads_of(dll);
            assert!(
                left.is_empty(),
                "{step} left threads of the DLL's behind: {left:?}"
            );
            FreeLibrary(dll);
            let still = GetModuleHandleW(name.as_ptr());
            assert!(still.is_null(), "{step}: the DLL is still loaded");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the session this opened.
        unsafe { MsiCloseHandle(self.0) };
    }
}

/// The threads of this process that began in the code of `module`.
fn threads_of(module: HMODULE) -> Vec<u32> {
    let code = code_of(module);
    let mut found = Vec::new();
    // SAFETY: a snapshot and threads that are closed here, an entry of the size it names,
    // and an answer as large as the class writes.
    unsafe {
        let all = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        assert_ne!(all, INVALID_HANDLE_VALUE, "listing the threads");
        let mut entry: THREADENTRY32 = mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(all, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == GetCurrentProcessId() {
                let thread = OpenThread(THREAD_QUERY_INFORMATION, 0, entry.th32ThreadID);
                let mut began = 0usize;
                // One that has ended since has no answer.
                if !thread.is_null() {
                    NtQueryInformationThread(
                        thread,
                        ThreadQuerySetWin32StartAddress,
                        (&raw mut began).cast(),
                        size_of::<usize>() as u32,
                        ptr::null_mut(),
                    );
                    CloseHandle(thread);
                }
                if code.contains(&began) {
                    found.push(entry.th32ThreadID);
                }
            }
            more = Thread32Next(all, &mut entry);
        }
        CloseHandle(all);
    }
    found
}

fn code_of(module: HMODULE) -> Range<usize> {
    // SAFETY: a module that is loaded, and a struct with its own size.
    unsafe {
        let mut at: MODULEINFO = mem::zeroed();
        let size = size_of::<MODULEINFO>() as u32;
        let ok = K32GetModuleInformation(GetCurrentProcess(), module, &mut at, size);
        assert_ne!(ok, 0, "where the module is");
        let from = at.lpBaseOfDll as usize;
        from..from + at.SizeOfImage as usize
    }
}

#[test]
fn a_step_leaves_no_thread_behind_and_the_dll_goes() {
    // The control: this test's own thread began in this program.
    // SAFETY: no name asks for the program itself.
    let own = threads_of(unsafe { GetModuleHandleW(ptr::null()) });
    assert!(!own.is_empty(), "the look finds no thread at all");

    let dir = std::env::temp_dir().join(format!("roomler-unload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a folder");
    let file = dir.join("roomlerd.exe");
    std::fs::write(&file, "old").expect("our file");
    let run = Aside {
        mark: 7,
        files: vec![file.to_str().expect("a plain path").to_string()],
    };
    let away = PathBuf::from(aside::aside(&run.files[0], run.mark));
    let session = Session::over(&dir.join("nothing.msi"));
    session.hand_on(&run.encode());
    // At its path, and aside. Without that the step did nothing, and proves nothing.
    let is = |step: &str, at: bool, aside: bool| {
        session.run(step);
        assert_eq!((file.exists(), away.exists()), (at, aside), "{step}");
    };
    is(aside::MOVE_ACTION, false, true);
    is(aside::BACK_ACTION, true, false);
    is(aside::MOVE_ACTION, false, true);
    is(aside::SETTLE_ACTION, true, false);
    is(aside::MOVE_ACTION, false, true);
    std::fs::write(&file, "new").expect("the new one");
    is(aside::CLEAR_ACTION, true, false);

    // #5633: what was hidden from Windows Installer's look is back, and only once.
    std::fs::rename(&file, &away).expect("it is hidden");
    session.set(aside::HIDDEN_PROPERTY, &run.encode());
    is("ShowFilesAfterLook", true, false);
    std::fs::rename(&file, &away).expect("not hidden by the installer");
    is("ShowFilesAfterLook", false, true);
    std::fs::rename(&away, &file).expect("as it was");

    // #5356: the uninstall's sweep, over a folder with nothing but the desktop app.
    let own = dir.join("own");
    std::fs::create_dir(&own).expect("a folder");
    std::fs::write(own.join(sweep::APP), "app").expect("the app");
    let plan = Plan {
        whole: false,
        folder: own.to_str().expect("a plain path").to_string(),
        shortcut: None,
        files: Vec::new(),
    };
    session.hand_on(&plan.encode());
    session.run(sweep::SWEEP_ACTION);
    assert!(!own.exists(), "the sweep took nothing");
    drop(session);
    std::fs::remove_dir_all(&dir).expect("the folder goes");
}
