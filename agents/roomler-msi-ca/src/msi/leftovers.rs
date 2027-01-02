// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5368, #5356 — the uninstall's sweep on this machine ([`sweep`]).

use std::cell::OnceCell;
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GetLastError, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLSTATE_DEFAULT, MsiEnumRelatedProductsW, MsiGetProductInfoW, MsiQueryProductStateW,
};
use windows_sys::Win32::System::Registry::{
    HKEY_USERS, REG_EXPAND_SZ, REG_SZ, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW,
    RegOpenCurrentUser, RegQueryValueExW,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW, WTSEnumerateSessionsW, WTSFreeMemory,
    WTSQueryUserToken,
};

use super::*;
use crate::service::Owned;
use crate::sweep::{self, Other, Place, Plan};

/// What the whole sweep has for files that another program has open, from the first one on:
/// the desktop app has a time of its own to end in, before that.
const REMOVE_BOUND: Duration = Duration::from_secs(10);
/// How long the firewall may take over its rule.
const RULE_BOUND: Duration = Duration::from_secs(15);
/// How long one question may take that is put as another person.
const ASK_BOUND: Duration = Duration::from_secs(5);
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// `WINDOWS_RUN_VALUE_NAME`, `crates/agent-core/src/companion_autostart.rs`.
const RUN_VALUE: &str = "Roomler Desktop";
const DAEMON: &str = "roomlerd.exe";

/// An open registry key, closed when it goes.
struct Reg(HKEY);

impl Drop for Reg {
    fn drop(&mut self) {
        // SAFETY: a key this module opened and nobody else closes.
        unsafe { RegCloseKey(self.0) };
    }
}

impl Reg {
    fn open(root: HKEY, path: &str, access: u32) -> Option<Self> {
        let path = wide(path);
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: an open of an existing key, closed by its guard.
        let rc = unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, access, &mut key) };
        (rc == ERROR_SUCCESS).then_some(Self(key))
    }

    /// The hive of the person this runs as, whoever the process is.
    fn person() -> Option<Self> {
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: the key is closed by its guard.
        let rc = unsafe { RegOpenCurrentUser(KEY_QUERY_VALUE, &mut key) };
        (rc == ERROR_SUCCESS).then_some(Self(key))
    }

    /// A text value with its type.
    fn text(&self, name: &str) -> Option<(u32, String)> {
        let name = wide(name);
        let (mut kind, mut bytes) = (0, 0);
        // SAFETY: the sizing call, then a buffer of that size. One that grew in between
        // is refused, and is then read as none.
        unsafe {
            let ask = |kind: &mut u32, buf: *mut u8, bytes: &mut u32| {
                RegQueryValueExW(self.0, name.as_ptr(), ptr::null(), kind, buf, bytes)
            };
            if ask(&mut kind, ptr::null_mut(), &mut bytes) != ERROR_SUCCESS {
                return None;
            }
            let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
            bytes = size_of_val(&buf[..]) as u32;
            if ask(&mut kind, buf.as_mut_ptr().cast(), &mut bytes) != ERROR_SUCCESS
                || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
            {
                return None;
            }
            buf.truncate(bytes as usize / 2);
            let end = buf.iter().position(|unit| *unit == 0).unwrap_or(buf.len());
            Some((kind, String::from_utf16_lossy(&buf[..end])))
        }
    }

    fn set(&self, name: &str, kind: u32, value: &str) -> u32 {
        let (name, value) = (wide(name), wide(value));
        let bytes = size_of_val(&value[..]) as u32;
        // SAFETY: a null-terminated value with its length in bytes.
        unsafe { RegSetValueExW(self.0, name.as_ptr(), 0, kind, value.as_ptr().cast(), bytes) }
    }

    fn delete(&self, name: &str) -> u32 {
        let name = wide(name);
        // SAFETY: a null-terminated name that outlives the call.
        unsafe { RegDeleteValueW(self.0, name.as_ptr()) }
    }

    fn keys(&self) -> Vec<String> {
        let mut found = Vec::new();
        for at in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: a buffer with its length; nothing else is asked for.
            let rc = unsafe {
                RegEnumKeyExW(
                    self.0,
                    at,
                    name.as_mut_ptr(),
                    &mut len,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                break;
            }
            found.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        found
    }
}

/// The key under which `hive`, one of [`Pc::hives`], has the entries for the sign-in.
fn run_key(hive: &str, access: u32) -> Option<Reg> {
    match hive {
        "HKCU" => Reg::open(Reg::person()?.0, RUN, access),
        "HKLM" => Reg::open(HKEY_LOCAL_MACHINE, RUN, access),
        user => Reg::open(HKEY_USERS, &format!("{user}\\{RUN}"), access),
    }
}

/// Whether `path` is on a fixed disk, by the drive that it begins with.
fn is_fixed(path: &str) -> bool {
    const DRIVE_FIXED: u32 = 3;
    sweep::drive(path).is_some_and(|drive| {
        let drive = wide(drive);
        // SAFETY: a null-terminated text that outlives the call.
        unsafe { GetDriveTypeW(drive.as_ptr()) == DRIVE_FIXED }
    })
}

/// Whose token it is, as the name of that person's hive.
fn sid_of(token: &Owned) -> Option<String> {
    // The struct and the SID behind it, 68 bytes at most; u64 for its alignment.
    let mut buf = [0u64; 32];
    let mut needed = 0;
    // SAFETY: a buffer with its length, aligned for the struct at its start; the text that
    // Windows makes of the SID is read to its null and freed.
    unsafe {
        let (into, size) = (buf.as_mut_ptr().cast(), size_of_val(&buf) as u32);
        if GetTokenInformation(token.0, TokenUser, into, size, &mut needed) == 0 {
            return None;
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut text: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return None;
        }
        let len = (0..).take_while(|at| *text.add(*at) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Some(sid)
    }
}

/// The token of the person with this SID, from the session that person is signed in to.
fn token_of(sid: &str) -> Option<Owned> {
    let mut sessions: *mut WTS_SESSION_INFOW = ptr::null_mut();
    let mut count = 0;
    // SAFETY: the list is read as long as Windows says it is, and freed. Each token is
    // closed by its guard.
    unsafe {
        if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions, &mut count) == 0 {
            return None;
        }
        let list = std::slice::from_raw_parts(sessions, count as usize);
        let ids: Vec<u32> = list.iter().map(|session| session.SessionId).collect();
        WTSFreeMemory(sessions.cast());
        ids.into_iter().find_map(|id| {
            let mut token: HANDLE = ptr::null_mut();
            if WTSQueryUserToken(id, &mut token) == 0 {
                return None;
            }
            let token = Owned(token);
            let it_is = sid_of(&token).is_some_and(|of| of.eq_ignore_ascii_case(sid));
            it_is.then_some(token)
        })
    }
}

/// `ask` with the rights of the person with this SID, and never with the system's.
/// ⚠️ Only on a thread that ends with it: from here on the thread is that person's.
fn as_the_person<T>(sid: &str, ask: impl FnOnce() -> T) -> Result<T, String> {
    let token = token_of(sid).ok_or("that person is not signed in")?;
    // SAFETY: a token that its guard holds open.
    if unsafe { ImpersonateLoggedOnUser(token.0) } == 0 {
        // SAFETY: no arguments.
        return Err(format!("error {}", unsafe { GetLastError() }));
    }
    let answer = ask();
    // SAFETY: no arguments.
    unsafe { RevertToSelf() };
    Ok(answer)
}

struct Pc {
    install: MSIHANDLE,
    whole: bool,
    until: OnceCell<no_wait::Deadline>,
}

impl Pc {
    /// The person's own, or for the per-Machine package the machine's and that of
    /// everybody who is signed in.
    fn hives(&self) -> Vec<String> {
        if self.whole {
            return vec!["HKCU".into()];
        }
        let mut hives = vec!["HKLM".to_string()];
        // SAFETY: no call; the root is always open, and `Reg` would close it.
        let users = std::mem::ManuallyDrop::new(Reg(HKEY_USERS));
        hives.extend(users.keys());
        hives
    }
}

impl Place for Pc {
    fn names(&self, folder: &str) -> Vec<String> {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
    fn is_there(&self, path: &str) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }
    fn is_fixed(&self, drive: &str) -> bool {
        is_fixed(drive)
    }
    fn are_gone(&self, hive: &str, paths: [String; 2]) -> bool {
        let sid = hive.to_string();
        let gone = move || {
            let mut paths = paths.iter();
            paths.all(|path| is_fixed(path) && pending_ops::is_gone(path))
        };
        let asked = service::within(ASK_BOUND, move || Ok(as_the_person(&sid, gone)), || ());
        let why = match asked {
            Ok(Ok(gone)) => return gone,
            Ok(Err(why)) => why,
            Err(_) => "Windows gave no answer".to_string(),
        };
        self.log(&format!(
            "sweep: the sign-in entry in {hive} names another folder and stays: {why}"
        ));
        false
    }
    fn end_the_app(&self, folder: &str) -> Vec<String> {
        let folder = folder.to_lowercase();
        service::end_programs(|file| {
            let file = file.to_lowercase();
            let of = file.rsplit_once('\\');
            of.is_some_and(|(at, name)| at == folder && sweep::is_the_apps(name))
        })
    }
    fn remove(&self, path: &str) -> Result<(), String> {
        let until = self
            .until
            .get_or_init(|| no_wait::Deadline::after(REMOVE_BOUND));
        no_wait::remove_by_path(Path::new(path), *until).map_err(|e| e.to_string())
    }
    fn remove_folder(&self, folder: &str) -> Result<(), String> {
        std::fs::remove_dir(folder).map_err(|e| e.to_string())
    }
    fn clear_the_account(&self, plan: &Plan) {
        let said = |what: &str, rc: u32| match rc {
            ERROR_SUCCESS => self.log(&format!("sweep: {what} is gone")),
            ERROR_FILE_NOT_FOUND => {}
            rc => self.log(&format!("sweep: {what} stays (error {rc})")),
        };
        let person = Reg::person();
        if let Some(person) = &person {
            let access = KEY_QUERY_VALUE | KEY_SET_VALUE;
            if let Some(key) = Reg::open(person.0, "Environment", access)
                && let Some((kind, path)) = key.text("Path")
                && let Some(rest) = sweep::without(&path, &plan.folder)
            {
                said("the PATH entry", key.set("Path", kind, &rest));
            }
            let values = wide(r"Software\Roomler\Agent");
            // SAFETY: an open key and a null-terminated path below it.
            let rc = unsafe { RegDeleteTreeW(person.0, values.as_ptr()) };
            said("the key of the package's values", rc);
        }
        if let Some(shortcut) = &plan.shortcut
            && self.is_there(shortcut)
        {
            match self.remove(shortcut) {
                Ok(()) => self.log("sweep: the shortcut is gone"),
                Err(why) => self.log(&format!("sweep: the shortcut stays: {why}")),
            }
            if let Some(folder) = Path::new(shortcut).parent() {
                // Only an empty one goes.
                let _ = std::fs::remove_dir(folder);
            }
        }
    }
    fn entries(&self) -> Vec<(String, String)> {
        let entry = |hive: &String| Some(run_key(hive, KEY_QUERY_VALUE)?.text(RUN_VALUE)?.1);
        let hives = self.hives().into_iter();
        hives
            .filter_map(|hive| entry(&hive).map(|entry| (hive, entry)))
            .collect()
    }
    fn remove_entry(&self, hive: &str) -> Result<(), String> {
        match run_key(hive, KEY_SET_VALUE).map(|key| key.delete(RUN_VALUE)) {
            Some(ERROR_SUCCESS) => Ok(()),
            Some(rc) => Err(format!("error {rc}")),
            None => Err("Windows refuses it".into()),
        }
    }
    fn remove_the_rule(&self, folder: &str) {
        // The daemon could make it only with the rights to take it out.
        if session_manager(KEY_SET_VALUE).is_err() {
            return;
        }
        let mut netsh = std::process::Command::new(no_wait::windows_tool("netsh.exe"));
        const NO_WINDOW: u32 = 0x0800_0000;
        netsh
            .args(["advfirewall", "firewall", "delete", "rule"])
            .arg("name=Roomler UDP-In (roomlerd)")
            .arg(format!("program={folder}\\{DAEMON}"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(NO_WINDOW);
        let began = Instant::now();
        let mut child = match no_wait::spawn_kept(&mut netsh, no_wait::Deadline::for_a_start()) {
            Ok(child) => child,
            Err(e) => return self.log(&format!("sweep: the firewall was not asked: {e}")),
        };
        loop {
            match child.try_wait() {
                Ok(Some(end)) if end.success() => {
                    return self.log("sweep: the firewall rule is gone");
                }
                Ok(Some(_)) => return self.log("sweep: the firewall has no rule for this folder"),
                Ok(None) if began.elapsed() < RULE_BOUND => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    return self.log("sweep: the firewall did not answer; its rule may stay");
                }
            }
        }
    }
    fn log(&self, line: &str) {
        log(self.install, line);
    }
}

/// The other products with this package's upgrade code that Windows knows.
fn others(install: MSIHANDLE) -> Vec<Other> {
    let (this, code) = (
        property(install, "ProductCode"),
        wide(&property(install, "UpgradeCode")),
    );
    let mut found = Vec::new();
    for at in 0.. {
        let mut product = [0u16; 39];
        // SAFETY: a null-terminated code, and a buffer of the 39 characters it writes.
        let rc = unsafe { MsiEnumRelatedProductsW(code.as_ptr(), 0, at, product.as_mut_ptr()) };
        if rc != ERROR_SUCCESS {
            break;
        }
        if String::from_utf16_lossy(&product[..38]).eq_ignore_ascii_case(&this) {
            continue;
        }
        let info = |name: &str| {
            let name = wide(name);
            // SAFETY: null-terminated strings, and a buffer with its length.
            msi_string(|buf, len| unsafe {
                MsiGetProductInfoW(product.as_ptr(), name.as_ptr(), buf, len)
            })
            .unwrap_or_default()
        };
        let package = info("LocalPackage");
        found.push(Other {
            version: info("VersionString"),
            // SAFETY: a null-terminated product code.
            installed: unsafe { MsiQueryProductStateW(product.as_ptr()) } == INSTALLSTATE_DEFAULT,
            package: !package.is_empty() && Path::new(&package).is_file(),
        });
    }
    found
}

fn plan(install: MSIHANDLE, whole: bool) -> u32 {
    let leave = |why: &str| {
        log(install, &format!("sweep: nothing more is taken: {why}"));
        ERROR_SUCCESS
    };
    let files = match files_of(install, |_, _| true) {
        Ok((files, _)) => files,
        Err(why) => return leave(&why),
    };
    let name = |file: &PackageFile| pending_ops::long_name(&file.name).to_string();
    let Some(daemon) = files.iter().find(|file| name(file) == DAEMON) else {
        return leave("the package has no daemon");
    };
    let Some((folder, _)) = daemon.path.rsplit_once('\\') else {
        return leave("its folder is not known");
    };
    let version = property(install, "ProductVersion");
    let there = per_user::version_of(&daemon.path);
    let packed = Some(daemon.version.as_str()).filter(|version| !version.is_empty());
    if let Some(why) = sweep::leave_it(&version, &others(install), there.as_deref(), packed) {
        return leave(&why);
    }
    let menu = wide("ProgramMenuSubfolder");
    // SAFETY: a null-terminated name, and a buffer with its length.
    let menu =
        msi_string(|buf, len| unsafe { MsiGetTargetPathW(install, menu.as_ptr(), buf, len) });
    let menu = menu.filter(|menu| whole && !menu.is_empty());
    let plan = Plan {
        whole,
        folder: folder.to_string(),
        shortcut: menu.map(|menu| pending_ops::file_path(&menu, "Roomler.lnk")),
        files: files.iter().map(name).collect(),
    };
    set_property(install, sweep::SWEEP_ACTION, &plan.encode())
}

/// #5368, #5356 — immediate, on an uninstall that is no part of an upgrade: what is left
/// to take once Windows Installer is done ([`sweep::leave_it`]). Without `ALLUSERS` it is
/// the per-User package, whose own files can stay too.
#[unsafe(no_mangle)]
pub extern "system" fn PlanSweep(install: MSIHANDLE) -> u32 {
    guarded(install, "sweep", "nothing more is taken", || {
        plan(install, property(install, "ALLUSERS").is_empty())
    })
}

/// #5368, #5356 — commit ([`sweep::sweep`]): with the rights of the person in the per-User
/// package, as LocalSystem in the per-Machine one.
#[unsafe(no_mangle)]
pub extern "system" fn SweepLeftovers(install: MSIHANDLE) -> u32 {
    guarded(install, "sweep", "something may still be there", || {
        match Plan::decode(&property(install, "CustomActionData")) {
            Some(plan) => {
                let pc = Pc {
                    install,
                    whole: plan.whole,
                    until: OnceCell::new(),
                };
                sweep::sweep(&pc, &plan);
            }
            None => log(install, "sweep: no plan was handed on; nothing done"),
        }
        ERROR_SUCCESS
    })
}
