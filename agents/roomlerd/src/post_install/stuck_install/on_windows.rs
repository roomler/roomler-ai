// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! [`InstallHost`] on Windows, and the two calls [`super::super::watch`] makes.
//!
//! Nothing here asks Windows Installer's service itself, nor WMI: with a service
//! that hangs each such question took two minutes. Who it is comes from the service
//! control manager, which answers for it.

use super::super::{
    WaitOutcome, install_flavour, keep_wedged_log, missing_service, starter, verify_new_binary,
    write_outcome,
};
use super::*;
use crate::updater::WindowsInstallFlavour;
use crate::win_service::companion_procs::{Entry, snapshot};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, GetLastError, HANDLE, LUID, WAIT_ABANDONED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessIoCounters, IO_COUNTERS, MUTEX_MODIFY_STATE,
    OpenMutexW, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE,
    TerminateProcess, WaitForSingleObject,
};

/// Windows Installer's service.
const INSTALLERS_SERVICE: &str = "msiserver";

/// What every process this ends leaves with, as `taskkill /F` has it: Windows
/// Installer reads it as a step that failed.
const ENDED_BY_US: u32 = 1;

/// The package this watches, as far as it is asked: the update's own, or the small
/// one of the test on GitHub's Windows runner.
pub(in super::super) struct Package {
    /// Whether its version is registered.
    pub(in super::super) registered: Box<dyn Fn() -> bool>,
    /// Start it once more. The answer is the client's process number.
    pub(in super::super) start: Box<dyn Fn(Again) -> anyhow::Result<u32>>,
    /// Whether a run of it can be asked for every step of a product that is registered.
    pub(in super::super) repeats: bool,
}

/// An install of ours, by the client that runs it.
pub(in super::super) struct Ours {
    /// The run that is waited for. `Err`: it could not be opened, and why.
    run: Result<Opened, u32>,
    /// When the first client began ([`since`]): an older process is none of this
    /// install's.
    since: u64,
    /// Our own service. `None`: a per-user install, which has none.
    service: Option<&'static str>,
    package: Package,
    limits: Limits,
}

/// A process, open: no other process gets its number while it is.
struct Opened {
    handle: OwnedHandle,
    pid: u32,
    /// 0 where it could not be read.
    created: u64,
}

/// Open the process with this number. `Err`: the Win32 error,
/// `ERROR_INVALID_PARAMETER` where no process has it.
fn open(pid: u32, also: u32) -> Result<Opened, u32> {
    // SAFETY: a plain open; what it gives is owned below.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | also,
            0,
            pid,
        )
    };
    if handle.is_null() {
        // SAFETY: a read of this thread's last error, right after the refusal.
        return Err(unsafe { GetLastError() });
    }
    // SAFETY: a handle just opened, which nobody else has.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let created = starter::times(handle.as_raw_handle()).map_or(0, |(created, _)| created);
    Ok(Opened {
        handle,
        pid,
        created,
    })
}

impl Opened {
    fn run(&self, wait: Duration) -> Run {
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: a live handle opened with SYNCHRONIZE.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), ms) } {
            WAIT_TIMEOUT => Run::AtWork,
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: a live handle with the right to ask, and a valid out-param.
                let ok = unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) };
                Run::Over((ok != 0).then_some(code as i32))
            }
            _ => Run::Over(None),
        }
    }

    fn is_over(&self) -> bool {
        self.run(Duration::ZERO) != Run::AtWork
    }

    fn process(&self, name: &str) -> Process {
        Process {
            pid: self.pid,
            created: self.created,
            name: name.to_string(),
            age: age_of(self.created),
            line: crate::win_service::orphan::command_line_of(self.handle.as_raw_handle()),
            did: self.did().into_iter().collect(),
        }
    }

    /// What it has done so far. The right to query is enough for both numbers.
    fn did(&self) -> Option<Did> {
        let handle = self.handle.as_raw_handle();
        let (created, cpu) = starter::times(handle)?;
        // SAFETY: zeroed is a valid IO_COUNTERS (all integers).
        let mut bytes: IO_COUNTERS = unsafe { std::mem::zeroed() };
        // SAFETY: a live handle with the right to query, and a valid out-param.
        let ok = unsafe { GetProcessIoCounters(handle, &mut bytes) };
        (ok != 0).then(|| Did {
            pid: self.pid,
            created,
            cpu: Duration::from_micros(cpu / 10),
            moved: bytes.ReadTransferCount + bytes.WriteTransferCount + bytes.OtherTransferCount,
        })
    }
}

/// How long ago that was, by the clock on the wall. Only for the record's words.
fn age_of(created: u64) -> Duration {
    /// 1970 in the 100 ns units since 1601 that Windows counts in.
    const UNIX_EPOCH: u64 = 116_444_736_000_000_000;
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| (now.as_nanos() / 100) as u64);
    Duration::from_micros((UNIX_EPOCH + unix).saturating_sub(created) / 10)
}

/// End the one process that is meant, through the handle that says it is.
fn end_one(process: &Process) -> End {
    let is_it = |opened: &Opened| opened.created == process.created && !opened.is_over();
    let opened = match open(process.pid, PROCESS_TERMINATE) {
        Ok(opened) => opened,
        Err(ERROR_INVALID_PARAMETER) => return End::WasGone,
        Err(refused) => {
            return match open(process.pid, 0) {
                Ok(opened) if !is_it(&opened) => End::WasGone,
                Err(ERROR_INVALID_PARAMETER) => End::WasGone,
                _ => End::Not(format!("error {refused}")),
            };
        }
    };
    if !is_it(&opened) {
        return End::WasGone;
    }
    // SAFETY: a live handle with PROCESS_TERMINATE, of the process just compared.
    let ok = unsafe { TerminateProcess(opened.handle.as_raw_handle(), ENDED_BY_US) };
    // SAFETY: a read of this thread's last error, right after the call.
    let refused = unsafe { GetLastError() };
    if opened.run(ENDS_WITHIN) != Run::AtWork {
        End::Ended
    } else if ok == 0 {
        End::Not(format!("error {refused}"))
    } else {
        End::Told
    }
}

/// The processes that `of` has started, and those that they have: each began after
/// the one that started it, for the number of one that is gone can be another's.
fn started_by(of: &Process, all: &[Entry]) -> Vec<Process> {
    let mut found: Vec<Process> = Vec::new();
    let mut from = vec![(of.pid, after(of.created))];
    while let Some((parent, since)) = from.pop() {
        for entry in all.iter().filter(|e| e.parent == parent && e.pid != parent) {
            let Ok(opened) = open(entry.pid, 0) else {
                continue;
            };
            let known = found.iter().any(|p| p.pid == entry.pid) || entry.pid == of.pid;
            if opened.created < since || known {
                continue;
            }
            from.push((opened.pid, after(opened.created)));
            found.push(opened.process(&entry.name));
        }
    }
    found
}

/// `process`, and in what it did also what those did that it has started.
fn with_its_own(mut process: Process, all: &[Entry]) -> Process {
    let its_own = started_by(&process, all);
    process
        .did
        .extend(its_own.into_iter().flat_map(|one| one.did));
    process
}

/// From when on a process can be of the install whose client this is: from its start,
/// and from never where that is not known.
fn since(client: &Result<Opened, u32>) -> u64 {
    after(client.as_ref().map_or(0, |client| client.created))
}

/// The process of Windows Installer's service, by the service control manager.
fn installers_process() -> Result<Process, String> {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_sys::Win32::System::Services::{
        QueryServiceStatusEx, SC_HANDLE, SC_STATUS_PROCESS_INFO, SERVICE_STATUS_PROCESS,
    };
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("{e}"))?;
    let service = manager
        .open_service(INSTALLERS_SERVICE, ServiceAccess::QUERY_STATUS)
        .map_err(|e| format!("{e}"))?;
    // SAFETY: zeroed is a valid SERVICE_STATUS_PROCESS (all integers).
    let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
    let mut needed = 0u32;
    // SAFETY: a live service handle opened with QUERY_STATUS, and a buffer of exactly
    // the size passed.
    let ok = unsafe {
        QueryServiceStatusEx(
            service.raw_handle() as SC_HANDLE,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        // SAFETY: a read of this thread's last error, right after the call.
        return Err(format!("error {}", unsafe { GetLastError() }));
    }
    if status.dwProcessId == 0 {
        return Err("its service does not run".to_string());
    }
    let opened = open(status.dwProcessId, 0).map_err(|code| format!("error {code}"))?;
    let all = snapshot().ok_or("the list of processes could not be read")?;
    let name = all.iter().find(|entry| entry.pid == status.dwProcessId);
    // The service has a process of its own. Should a Windows ever run it in one with
    // others, that one is not ours to end.
    match name {
        // Nothing would say then that it is still the same one when it is ended.
        _ if opened.created == 0 => Err("its start could not be read".to_string()),
        Some(entry) if entry.name.eq_ignore_ascii_case(INSTALLERS_FILE) => {
            Ok(opened.process(&entry.name))
        }
        _ => Err("its service runs in a process of another name".to_string()),
    }
}

/// Windows Installer's lock, while it has an install (`daemon_error`).
const INSTALLERS_LOCK: &str = "Global\\_MSIExecute";

/// The lock of that name. What cannot be told counts as somebody's: nothing is ended
/// over it.
fn lock_called(name: &str) -> Lock {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND};
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: `name` is NUL-terminated UTF-16 and outlives the call; the handle is
    // closed below and nowhere else.
    unsafe {
        let access = SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE;
        let lock = OpenMutexW(access, 0, name.as_ptr());
        if lock.is_null() {
            return match GetLastError() {
                ERROR_FILE_NOT_FOUND => Lock::Gone,
                _ => Lock::Held,
            };
        }
        // One whose owner was ended is taken at once, and given back at once.
        let held = match WaitForSingleObject(lock, 0) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => {
                ReleaseMutex(lock);
                false
            }
            _ => true,
        };
        CloseHandle(lock);
        if held { Lock::Held } else { Lock::Left }
    }
}

/// How long this computer has been awake since it started.
fn awake() -> Duration {
    let mut ticks = 0u64;
    // SAFETY: a valid out-param. It fails for no other reason.
    unsafe {
        windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime(&mut ticks);
    }
    Duration::from_micros(ticks / 10)
}

/// Switch `SeDebugPrivilege` on where this process has it, as `taskkill` does: an
/// administrator's process may not end one of the system's without it. A process
/// that has none goes on, and each end says what it was refused.
fn allow_to_end_the_systems() {
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };
    let mut token: HANDLE = std::ptr::null_mut();
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: a pseudo-handle of this process and valid out-params; the token is owned
    // right after it was opened.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) == 0 {
            return;
        }
        let token = OwnedHandle::from_raw_handle(token);
        if LookupPrivilegeValueW(std::ptr::null(), SE_DEBUG_NAME, &mut luid) == 0 {
            return;
        }
        let wanted = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &wanted,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
}

impl InstallHost for Ours {
    fn awake(&mut self) -> Duration {
        awake()
    }

    fn pause(&mut self, how_long: Duration) {
        std::thread::sleep(how_long);
    }

    /// Asked with the right to query alone, and the handle is closed at once: an
    /// install that is at work can be about to register the service again.
    fn service_runs(&mut self) -> bool {
        use windows_service::service::{ServiceAccess, ServiceState};
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let Some(name) = self.service else {
            return false;
        };
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .and_then(|manager| manager.open_service(name, ServiceAccess::QUERY_STATUS))
            .and_then(|service| service.query_status())
            .is_ok_and(|status| status.current_state == ServiceState::Running)
    }

    fn run(&mut self, wait: Duration) -> Run {
        match &self.run {
            Ok(run) => run.run(wait),
            Err(_) => Run::Over(None),
        }
    }

    fn lock(&mut self) -> Lock {
        lock_called(INSTALLERS_LOCK)
    }

    fn end_client(&mut self) -> End {
        allow_to_end_the_systems();
        let Ok(run) = &self.run else {
            return End::WasGone;
        };
        let client = run.process(INSTALLERS_FILE);
        self.end(&client, true)
    }

    fn steps(&mut self) -> Result<Vec<Process>, String> {
        let own = installers_process()?;
        let all = snapshot().ok_or("the list of processes could not be read")?;
        let children = all.iter().filter(|entry| entry.parent == own.pid);
        let children = children
            .filter_map(|entry| Some(open(entry.pid, 0).ok()?.process(&entry.name)))
            .filter(|child| child.created >= own.created)
            .collect();
        let steps = of_our_install(children, self.since).into_iter();
        Ok(steps.map(|step| with_its_own(step, &all)).collect())
    }

    fn installers_own(&mut self) -> Result<Process, String> {
        installers_process()
    }

    fn end(&mut self, process: &Process, with_its_own: bool) -> End {
        // Read only where it is used: the service's own process is ended right after the
        // last look at the lock, and a list of the processes takes a while.
        let all = with_its_own.then(snapshot).flatten();
        let its_own = all.map_or_else(Vec::new, |all| started_by(process, &all));
        let ended = end_one(process);
        tracing::warn!(pid = process.pid, name = %process.name, ?ended, "a stuck install: told to end");
        if !matches!(ended, End::Not(_)) {
            for child in &its_own {
                let ended = end_one(child);
                tracing::warn!(pid = child.pid, name = %child.name, ?ended, "a stuck install: and what it had started");
            }
        }
        ended
    }

    fn registered(&mut self) -> bool {
        (self.package.registered)()
    }

    fn start_again(&mut self, how: Again) -> Result<Again, String> {
        let how = if self.package.repeats {
            how
        } else {
            Again::AsBefore
        };
        let pid = (self.package.start)(how).map_err(|e| format!("{e:#}"))?;
        self.run = open(pid, 0);
        Ok(how)
    }

    fn did_nothing(&mut self) {
        crate::held_files::never_began();
    }
}

impl Ours {
    /// The install this watcher watches. `None` where the way from before is asked for
    /// ([`ONLY_OURS_ENV`]).
    pub(in super::super) fn of_this_update(
        installer_pid: u32,
        installer_path: &Path,
        expected_version: &str,
        origin: Option<&Path>,
    ) -> Option<Self> {
        let here = std::env::var(ONLY_OURS_ENV).ok();
        let the_old_way = missing_service::handed_over().is_some_and(|b| b.every_installer);
        if the_old_way || !only_ours_wanted(here.as_deref()) {
            tracing::info!("{ONLY_OURS_ENV}=0: a stuck install is ended the way it was before");
            return None;
        }
        let flavour = install_flavour(origin);
        let per_machine = flavour == WindowsInstallFlavour::PerMachine;
        let (installer, release) = (PathBuf::from(installer_path), expected_version.to_string());
        let version = crate::updater::bare_version(expected_version).to_string();
        let package = Package {
            registered: Box::new(move || crate::held_files::is_installed(&version, per_machine)),
            // #5113 — it reads the live SystemContext switch again, and is not told what
            // it was before the first try: off by now can be a person's doing.
            start: Box::new(move |how| {
                let release = (how == Again::EveryStep).then_some(release.as_str());
                crate::updater::spawn_installer_as_flavour(&installer, flavour, release)
            }),
            // It asks for them with `REINSTALL`, which it passes for this flavour alone.
            repeats: per_machine,
        };
        let service = per_machine.then_some(crate::win_service::NEW_SERVICE_NAME);
        Some(Self::by(
            installer_pid,
            service,
            package,
            Limits::OF_AN_UPDATE,
        ))
    }

    /// An install by the process number of its client.
    pub(in super::super) fn by(
        client: u32,
        service: Option<&'static str>,
        package: Package,
        limits: Limits,
    ) -> Self {
        let run = open(client, 0);
        Self {
            since: since(&run),
            run,
            service,
            package,
            limits,
        }
    }

    /// [`super::wait`], with the record told.
    pub(in super::super) fn wait(&mut self, outcome: &mut InstallOutcome) -> WaitOutcome {
        match self.run {
            Err(ERROR_INVALID_PARAMETER) => return WaitOutcome::AlreadyGone,
            Err(code) => {
                let pid = outcome.installer_pid;
                let e = anyhow::anyhow!("OpenProcess({pid}) failed (err {code})");
                return WaitOutcome::Error(e);
            }
            Ok(_) => {}
        }
        let limits = self.limits;
        let waited = wait(self, &limits, &mut |said| {
            tracing::info!(said, "post-install watch");
            outcome.note = said.to_string();
            let _ = write_outcome(outcome);
        });
        match waited {
            Run::AtWork => WaitOutcome::Timeout,
            Run::Over(Some(code)) => WaitOutcome::Exited(code),
            Run::Over(None) => WaitOutcome::Error(anyhow::anyhow!("its exit could not be read")),
        }
    }

    /// [`super::recover`], with the verdict in the record. The answer is #5125's:
    /// whether the second try was not over in its time either.
    pub(in super::super) fn recover(
        &mut self,
        installer_path: &Path,
        expected_version: &str,
        origin: Option<&Path>,
        outcome: &mut InstallOutcome,
    ) -> bool {
        tracing::error!(
            installer_pid = outcome.installer_pid,
            "the installer was not over in its time: what hangs of it is ended, and nothing else"
        );
        let limits = self.limits;
        let recovered = recover(self, &limits, &mut |so_far| {
            outcome.note = so_far.to_string();
            let _ = write_outcome(outcome);
        });
        if let Ok(run) = &self.run {
            outcome.installer_pid = run.pid;
        }
        verdict(outcome, &recovered, |outcome| {
            verify_new_binary(outcome, expected_version, origin, false);
        });
        // #2107 — the one log that names the action the first try hung in.
        let log = PathBuf::from(format!("{}.log", installer_path.display()));
        let kept = crate::logging::log_dir().and_then(|dir| keep_wedged_log(&log, &dir));
        if let Some(kept) = kept {
            let kept = format!("the first try's MSI log is kept at {}", kept.display());
            outcome.note = with_note(&outcome.note, &kept);
        }
        tracing::warn!(status = ?outcome.status, note = %outcome.note, "a stuck install of ours: how it ended");
        recovered.stuck_twice
    }
}

#[cfg(test)]
#[path = "on_windows_tests.rs"]
mod tests;
