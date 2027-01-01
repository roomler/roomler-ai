// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5196 — the live [`Machine`]: the service manager, the processes, and who has a
//! file open.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ptr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Wdk::Storage::FileSystem::{
    FileProcessIdsUsingFileInformation, NtQueryInformationFile,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GetLastError,
    HANDLE, HMODULE, INVALID_HANDLE_VALUE, STATUS_INFO_LENGTH_MISMATCH, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW,
    QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatusEx, SC_HANDLE,
    SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_CHANGE_CONFIG, SERVICE_CONTROL_STOP,
    SERVICE_DISABLED, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_PROCESS,
    SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED, StartServiceW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenEventW, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, SYNCHRONIZATION_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
};

use crate::stop_first::{Machine, State, User};

const SERVICE: &str = "Roomler";
/// The desktop app (`DESKTOP_EXE`, `agents/roomlerd/src/companion.rs`).
const APP: &str = "roomler-desktop.exe";
/// How long the question who has our files open may take, over all of them.
const QUESTION_BOUND: Duration = Duration::from_secs(5);
/// Between two lists of the processes. A list takes 2 ms over 130 of them, 6 over 430
/// and 40 to 65 over 1,600, where the PC has nothing else to do, and the desktop app's
/// shortest run lived for 12 ms.
const GLANCE: Duration = Duration::from_millis(1);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_error() -> u32 {
    // SAFETY: no arguments.
    unsafe { GetLastError() }
}

pub(crate) struct Owned(pub(crate) HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this module opened and nobody else closes.
        unsafe { CloseHandle(self.0) };
    }
}

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: as above, of the service manager's.
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// The service, opened with every right this needs: one that may stop it and not
/// start it would leave it down. Never kept across an install: a handle on the
/// service holds its entry (#5110).
fn open() -> Result<Sc, String> {
    let name = wide(SERVICE);
    // SAFETY: null-terminated names that outlive the calls.
    unsafe {
        let manager = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return Err(format!("no service manager (error {})", last_error()));
        }
        let manager = Sc(manager);
        let rights = SERVICE_QUERY_STATUS
            | SERVICE_QUERY_CONFIG
            | SERVICE_CHANGE_CONFIG
            | SERVICE_STOP
            | SERVICE_START;
        let service = OpenServiceW(manager.0, name.as_ptr(), rights);
        if service.is_null() {
            return Err(match last_error() {
                1060 => "there is no Roomler service (error 1060)".to_string(),
                5 => "this install has no right to stop the service (error 5)".to_string(),
                code => format!("opening the service failed (error {code})"),
            });
        }
        Ok(Sc(service))
    }
}

fn status(service: &Sc) -> Result<SERVICE_STATUS_PROCESS, String> {
    // SAFETY: a plain struct, and its own size.
    unsafe {
        let mut status: SERVICE_STATUS_PROCESS = std::mem::zeroed();
        let mut needed = 0u32;
        let size = std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32;
        if QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            (&raw mut status).cast(),
            size,
            &mut needed,
        ) == 0
        {
            return Err(format!(
                "asking the service failed (error {})",
                last_error()
            ));
        }
        Ok(status)
    }
}

fn is_disabled(service: &Sc) -> Result<bool, String> {
    // 8 KB is the most this call ever answers; u64 for the struct's alignment.
    let mut buf = vec![0u64; 1024];
    let mut needed = 0u32;
    // SAFETY: a buffer of the length passed, aligned for the struct at its start.
    unsafe {
        if QueryServiceConfigW(service.0, buf.as_mut_ptr().cast(), 8192, &mut needed) == 0 {
            return Err(format!(
                "asking the service failed (error {})",
                last_error()
            ));
        }
        Ok((*buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()).dwStartType == SERVICE_DISABLED)
    }
}

/// A change that changes nothing: refused with 1072 where the entry is marked for
/// deletion (`is_marked`, `win_service/lifecycle.rs`). Such an entry goes when its
/// service stops, and its `Environment` with it, which the carry reads after us.
fn changeable(service: &Sc) -> Result<(), String> {
    // SAFETY: null is "no change" for every string.
    let ok = unsafe {
        ChangeServiceConfigW(
            service.0,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            ptr::null(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
        )
    };
    match ok {
        0 => Err(format!(
            "the service cannot be changed (error {}{})",
            last_error(),
            if last_error() == 1072 {
                ", marked for deletion"
            } else {
                ""
            }
        )),
        _ => Ok(()),
    }
}

/// The processes that have `file` open: a running image, a loaded library and a
/// plain handle alike, whatever it shares. It is the question Restart Manager puts
/// to the file system, without a session, its registry keys and its shutdown. The
/// answer holds this process too: the question opens the file.
fn using_one(file: &str) -> Result<Vec<u32>, String> {
    let path = wide(file);
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // SAFETY: a null-terminated path that outlives the call; the handle is closed by
    // its guard.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_READ_ATTRIBUTES,
            share,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return match last_error() {
            // Not there yet, in an update that brings a file.
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(Vec::new()),
            code => Err(format!(
                "opening {file} to ask about it failed (error {code})"
            )),
        };
    }
    let handle = Owned(handle);
    // A count, then the pids, each as wide as a pointer.
    let mut buf = vec![0usize; 1024];
    loop {
        // SAFETY: the buffer and its length in bytes; both outlive the call.
        let status = unsafe {
            let mut io: IO_STATUS_BLOCK = std::mem::zeroed();
            NtQueryInformationFile(
                handle.0,
                &mut io,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf[..]) as u32,
                FileProcessIdsUsingFileInformation,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH && buf.len() < 1 << 20 {
            buf = vec![0usize; buf.len() * 4];
            continue;
        }
        if status < 0 {
            return Err(format!(
                "asking who has {file} open failed (status {status:#010x})"
            ));
        }
        let count = buf[0] as u32 as usize;
        return Ok(buf[1..].iter().take(count).map(|pid| *pid as u32).collect());
    }
}

/// [`using_one`] of each file, without this process. All at the same time: Windows
/// goes through every process for each, 0.12 s a file with 1400 of them, and the
/// second question is put while the service is down.
fn using(files: &[String]) -> Result<BTreeSet<u32>, String> {
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = files
            .iter()
            .map(|file| scope.spawn(move || using_one(file)))
            .collect();
        asked.into_iter().map(|thread| thread.join()).collect()
    });
    let mut found = BTreeSet::new();
    for answer in answers {
        found.extend(answer.map_err(|_| "the question stopped by a panic".to_string())??);
    }
    // SAFETY: no arguments.
    found.remove(&unsafe { GetCurrentProcessId() });
    Ok(found)
}

/// `ask` on a thread of its own, for at most `bound`, and `meanwhile` on this one, again
/// and again. A thread that has not come back runs this DLL's code, so the DLL then
/// stays loaded until msiexec's process for it ends.
pub(crate) fn within<T: Send + 'static>(
    bound: Duration,
    ask: impl FnOnce() -> Result<T, String> + Send + 'static,
    mut meanwhile: impl FnMut(),
) -> Result<T, String> {
    let began = Instant::now();
    let (tell, told) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .spawn(move || {
            let _ = tell.send(ask());
        })
        .map_err(|e| format!("no thread to ask with: {e}"))?;
    let answer = loop {
        // Not `recv_timeout`: that comes back with the scheduler's tick, 15 ms later.
        std::thread::sleep(GLANCE);
        match told.try_recv() {
            Err(mpsc::TryRecvError::Empty) if began.elapsed() < bound => meanwhile(),
            answer => break answer,
        }
    };
    match answer {
        Ok(answer) => {
            let _ = thread.join();
            answer
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            let _ = thread.join();
            Err("asking who has our files open stopped by a panic".to_string())
        }
        Err(mpsc::TryRecvError::Empty) => {
            let mut module: HMODULE = ptr::null_mut();
            // SAFETY: an address inside this module, taken as an address only.
            unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                    open as *const () as *const u16,
                    &mut module,
                );
            }
            Err(format!(
                "who has our files open was not answered within {} s",
                bound.as_secs()
            ))
        }
    }
}

#[derive(Clone)]
struct Process {
    parent: u32,
    name: String,
}

fn processes() -> Result<HashMap<u32, Process>, String> {
    // SAFETY: a snapshot closed by its guard, and an entry of the size it names.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "listing the processes failed (error {})",
                last_error()
            ));
        }
        let snapshot = Owned(snapshot);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut all = HashMap::new();
        let mut more = Process32FirstW(snapshot.0, &mut entry);
        while more != 0 {
            let end = entry.szExeFile.iter().position(|c| *c == 0);
            let name = &entry.szExeFile[..end.unwrap_or(entry.szExeFile.len())];
            all.insert(
                entry.th32ProcessID,
                Process {
                    parent: entry.th32ParentProcessID,
                    name: String::from_utf16_lossy(name),
                },
            );
            more = Process32NextW(snapshot.0, &mut entry);
        }
        Ok(all)
    }
}

fn image(pid: u32) -> Option<String> {
    // SAFETY: a handle closed by its guard.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    image_of(&Owned(process))
}

/// The file that an open process runs.
fn image_of(process: &Owned) -> Option<String> {
    // SAFETY: a handle that its guard holds open, and a buffer with its length.
    unsafe {
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
            == 0
        {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Ends every program whose file is `is_it`, and waits for each a moment; the ones that
/// stay, in words. By the path of its file: a program of the same name elsewhere is
/// another install's.
pub(crate) fn end_programs(is_it: impl Fn(&str) -> bool) -> Vec<String> {
    const LEAVES: u32 = 5_000;
    let all = match processes() {
        Ok(all) => all,
        Err(why) => return vec![why],
    };
    let ours = |file: Option<String>| file.is_some_and(|file| is_it(&file));
    const RIGHTS: u32 = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
    let mut stay = Vec::new();
    for (pid, process) in &all {
        if !ours(image(*pid)) {
            continue;
        }
        // SAFETY: a handle closed by its guard.
        let ended = unsafe {
            let handle = OpenProcess(RIGHTS, 0, *pid);
            if handle.is_null() {
                Err(last_error())
            } else {
                let handle = Owned(handle);
                // Asked again on the handle that ends it: Windows can have given the number
                // of one that has left to another program.
                if !ours(image_of(&handle)) {
                    continue;
                }
                match TerminateProcess(handle.0, 0) {
                    0 => Err(last_error()),
                    _ => match WaitForSingleObject(handle.0, LEAVES) {
                        WAIT_OBJECT_0 => Ok(()),
                        other => Err(other),
                    },
                }
            }
        };
        if let Err(code) = ended {
            stay.push(format!("{} ({pid}, error {code})", process.name));
        }
    }
    stay
}

fn is_app(process: &Process) -> bool {
    process.name.eq_ignore_ascii_case(APP)
}

/// Whether the desktop app `pid` asks for the service's state itself (#5204), so that no
/// run of ours comes from it: it has an event of this name from its start on
/// (`say_that_it_asks_itself`, `agents/roomler-desktop/src/service_state.rs`). One that
/// may not be opened is there too.
fn asks_itself(pid: u32) -> bool {
    let name = wide(&format!("Global\\RoomlerDesktopAsksItself-{pid}"));
    // SAFETY: a null-terminated name that outlives the call, and a handle its guard closes.
    unsafe {
        let event = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
        if event.is_null() {
            return last_error() == ERROR_ACCESS_DENIED;
        }
        drop(Owned(event));
        true
    }
}

/// Whether one of the desktop apps in `all` runs our program for the service's state.
fn an_app_starts_ours(all: &HashMap<u32, Process>, asks_itself: impl Fn(u32) -> bool) -> bool {
    all.iter().any(|(pid, p)| is_app(p) && !asks_itself(*pid))
}

fn same_path(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Whether `host` started `pid`, itself or through programs of the package alone. The
/// host and its worker start the desktop app too, and a session's shell: what those
/// run is theirs, also where it is a file of the package. The host itself is not
/// asked about: an earlier install can have moved its file aside.
fn descends(
    all: &HashMap<u32, Process>,
    pid: u32,
    host: u32,
    runs_ours: impl Fn(u32, &str) -> bool,
) -> bool {
    let mut at = pid;
    for _ in 0..32 {
        match all.get(&at) {
            Some(p) if !runs_ours(at, &p.name) => return false,
            Some(p) if p.parent == host => return true,
            Some(p) if p.parent != 0 && p.parent != at => at = p.parent,
            _ => return false,
        }
    }
    false
}

/// Whose process `pid` is, by the processes before and after the question.
/// `runs_ours`: whether that process, of that name, runs one of the package's files.
fn user(
    all: &HashMap<u32, Process>,
    pid: u32,
    host: u32,
    runs_ours: impl Fn(u32, &str) -> bool,
) -> User {
    let process = all.get(&pid);
    User {
        pid,
        ours: pid == host || descends(all, pid, host, runs_ours),
        app: process.is_some_and(|p| is_app(p) || all.get(&p.parent).is_some_and(is_app)),
        name: process.map_or_else(|| "a process that is gone".to_string(), |p| p.name.clone()),
        parent: process.and_then(|p| Some(all.get(&p.parent)?.name.clone())),
    }
}

/// This machine, for one custom action.
pub struct Live<'a> {
    began: Instant,
    /// The package's files, by full path.
    files: Vec<String>,
    /// The process that asked for this install (`CLIENTPROCESSID`).
    client: Option<u32>,
    log: &'a dyn Fn(&str),
    remember: &'a dyn Fn(bool) -> Result<(), String>,
    /// The answer of [`Machine::runs`], by pid.
    runs: RefCell<BTreeMap<u32, User>>,
    /// Every process of the lists since the last question, its last list included.
    seen: RefCell<HashMap<u32, Process>>,
}

impl<'a> Live<'a> {
    pub fn new(
        files: Vec<String>,
        client: Option<u32>,
        log: &'a dyn Fn(&str),
        remember: &'a dyn Fn(bool) -> Result<(), String>,
    ) -> Self {
        Self {
            began: Instant::now(),
            files,
            client,
            log,
            remember,
            runs: RefCell::default(),
            seen: RefCell::default(),
        }
    }

    /// The programs that have the file open, by name, without our own: they can be
    /// renamed as they run. Empty where Windows does not tell.
    pub(crate) fn others_at(&self, file: &str) -> Vec<String> {
        let asked = [file.to_string()];
        let using = within(QUESTION_BOUND, move || using(&asked), || ());
        let (Ok(pids), Ok(all)) = (using, processes()) else {
            return Vec::new();
        };
        let mut names = BTreeSet::new();
        for (pid, process) in pids.iter().filter_map(|pid| Some((pid, all.get(pid)?))) {
            if !self.runs_ours(*pid, &process.name) {
                names.insert(process.name.clone());
            }
        }
        names.into_iter().collect()
    }

    fn has_file(&self, name: &str) -> bool {
        let name = format!("\\{}", name.to_lowercase());
        let mut files = self.files.iter();
        files.any(|file| file.to_lowercase().ends_with(&name))
    }

    /// The processes now. Whatever a list is taken for, it keeps the runs of a program of
    /// ours that the desktop app started: most are over before the next question.
    fn list(&self) -> Result<HashMap<u32, Process>, String> {
        let all = processes()?;
        for (pid, p) in &all {
            // By what the list itself says: a moment later Windows may tell nothing more.
            if let Some(app) = all.get(&p.parent).filter(|parent| is_app(parent))
                && self.has_file(&p.name)
            {
                let run = User {
                    pid: *pid,
                    ours: false,
                    app: true,
                    name: p.name.clone(),
                    parent: Some(app.name.clone()),
                };
                self.runs.borrow_mut().insert(*pid, run);
            }
        }
        let mut seen = self.seen.borrow_mut();
        seen.extend(all.iter().map(|(pid, p)| (*pid, p.clone())));
        Ok(all)
    }

    /// Who the answer of `ask` names, and the app's runs. The lists go on meanwhile: a
    /// program can come and go in one question, and then only they know whose it was.
    fn users_by(
        &self,
        host: u32,
        ask: impl FnOnce() -> Result<BTreeSet<u32>, String> + Send + 'static,
    ) -> Result<Vec<User>, String> {
        self.list()?;
        let pids = within(QUESTION_BOUND, ask, || {
            let _ = self.list();
        })?;
        let last = self.list()?;
        let all = self.seen.replace(last);
        let mut users = self.runs();
        for pid in pids {
            if !users.iter().any(|run| run.pid == pid) {
                users.push(user(&all, pid, host, |pid, name| self.runs_ours(pid, name)));
            }
        }
        Ok(users)
    }

    /// By its path, and by its name while Windows does not tell that: of a program that
    /// is just starting or ending, as the service's probes of the encoders do. It counts
    /// only for what the service started, and for what started this install. The worst a
    /// foreign program of the same name can do there: the service stops while that one
    /// has a file of ours open, the question after the stop finds it, and the service
    /// starts again a few seconds later. As a launcher it is waited for (`LAUNCHER_BOUND`).
    fn runs_ours(&self, pid: u32, name: &str) -> bool {
        match image(pid) {
            Some(path) => self.files.iter().any(|file| same_path(file, &path)),
            None => self.has_file(name),
        }
    }
}

impl Machine for Live<'_> {
    fn now(&self) -> Duration {
        self.began.elapsed()
    }
    fn sleep(&self, how_long: Duration) {
        std::thread::sleep(how_long);
    }
    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// The parent of the `msiexec` a person or the updater started. One whose path
    /// Windows does not tell counts by its name: waiting for a stranger costs
    /// seconds, and not waiting for the updater costs the install its watcher.
    fn launcher(&self) -> Option<u32> {
        let all = self.list().ok()?;
        let parent = all.get(&self.client?)?.parent;
        let name = &all.get(&parent)?.name;
        self.runs_ours(parent, name).then_some(parent)
    }

    fn app_runs(&self) -> bool {
        self.list()
            .is_ok_and(|all| an_app_starts_ours(&all, asks_itself))
    }

    fn stoppable(&self) -> Result<u32, String> {
        let service = open()?;
        let status = status(&service)?;
        if status.dwCurrentState != SERVICE_RUNNING || status.dwProcessId == 0 {
            return Err(format!(
                "the service is not running (state {})",
                status.dwCurrentState
            ));
        }
        if is_disabled(&service)? {
            return Err("the service is disabled, so it could not be started again".to_string());
        }
        Ok(status.dwProcessId)
    }

    fn changeable(&self) -> Result<(), String> {
        changeable(&open()?)
    }

    fn state(&self) -> Result<State, String> {
        match status(&open()?)?.dwCurrentState {
            SERVICE_STOPPED => Ok(State::Stopped),
            SERVICE_RUNNING => Ok(State::Running),
            SERVICE_START_PENDING => Ok(State::StartPending),
            SERVICE_STOP_PENDING => Ok(State::StopPending),
            other => Err(format!("the service is in state {other}")),
        }
    }

    fn watch(&self, how_long: Duration) {
        let until = self.now() + how_long;
        // One at least, whatever this thread waited for in between.
        loop {
            let _ = self.list();
            std::thread::sleep(GLANCE);
            if self.now() >= until {
                break;
            }
        }
    }

    fn runs(&self) -> Vec<User> {
        self.runs.take().into_values().collect()
    }

    fn users(&self, host: u32) -> Result<Vec<User>, String> {
        let files = self.files.clone();
        self.users_by(host, move || using(&files))
    }

    fn stop(&self) -> Result<(), String> {
        let service = open()?;
        // SAFETY: a plain struct the call fills.
        let ok = unsafe {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            ControlService(service.0, SERVICE_CONTROL_STOP, &mut status)
        };
        match ok {
            0 => Err(format!(
                "stopping the service failed (error {})",
                last_error()
            )),
            _ => Ok(()),
        }
    }

    fn start(&self) -> Result<(), String> {
        let service = open()?;
        // SAFETY: no arguments for the service.
        match unsafe { StartServiceW(service.0, 0, ptr::null()) } {
            0 => match last_error() {
                1056 => Ok(()),
                code => Err(format!("starting the service failed (error {code})")),
            },
            _ => Ok(()),
        }
    }

    fn remember(&self, stopped: bool) -> Result<(), String> {
        (self.remember)(stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    const HELD: &str = "ROOMLER_TEST_HOLD_FILE";
    const RUNS: &str = "ROOMLER_TEST_HOLD_FILE_RUNS";

    /// Not a test of its own: the other program of the tests below. It opens the
    /// file it is told to, sharing everything or, with a `!` before the path, nothing,
    /// or starts the program it is told to, says so, and stays until its stdin ends.
    #[test]
    fn hold_a_file_for_the_test_that_started_this() {
        let Ok(path) = std::env::var(HELD) else {
            return;
        };
        let share = if path.starts_with('!') { 0 } else { 7 };
        let path = path.trim_start_matches('!');
        let _held = (!path.is_empty()).then(|| {
            use std::os::windows::fs::OpenOptionsExt;
            let mut how = std::fs::OpenOptions::new();
            how.read(true).share_mode(share).open(path).unwrap()
        });
        let _runs = std::env::var_os(RUNS).map(|exe| {
            let exe = PathBuf::from(exe);
            start(&exe, None, exe.parent().unwrap())
        });
        std::fs::write(std::env::var(format!("{HELD}_FLAG")).unwrap(), "open").unwrap();
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    struct Other(Child);
    impl Drop for Other {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// `exe`, a copy of this test program, holding `path` where there is one.
    fn start(exe: &Path, path: Option<&Path>, dir: &Path) -> Other {
        let path = path.map(|p| p.display().to_string());
        start_with(exe, &path.unwrap_or_default(), dir)
    }

    fn start_with(exe: &Path, path: &str, dir: &Path) -> Other {
        start_and(exe, path, None, dir)
    }

    /// The same, and once this returns `runs` runs too, started by that program.
    fn start_and(exe: &Path, path: &str, runs: Option<&Path>, dir: &Path) -> Other {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let flag = dir.join("flag");
        let _ = std::fs::remove_file(&flag);
        let mut command = Command::new(exe);
        match runs {
            Some(runs) => command.env(RUNS, runs),
            None => command.env_remove(RUNS),
        };
        let child = command
            .args([
                "--exact",
                "service::tests::hold_a_file_for_the_test_that_started_this",
            ])
            .env(HELD, path)
            .env(format!("{HELD}_FLAG"), &flag)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let other = Other(child);
        for _ in 0..200 {
            if flag.exists() {
                return other;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the other program did not open the file");
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rmca-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn text(path: &Path) -> String {
        path.display().to_string()
    }

    /// Who has the files open, once that is `want`: a virus scanner opens a new file for
    /// a moment too, and is named like anybody else.
    fn soon(files: &[String], want: &[u32]) {
        let want = Ok(want.iter().copied().collect());
        let mut found = using(files);
        for _ in 0..100 {
            if found == want {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            found = using(files);
        }
        assert_eq!(found, want);
    }

    #[test]
    fn a_plain_handle_and_a_running_image_are_both_found_and_nobody_else() {
        let dir = folder("using");
        let (held, run) = (dir.join("held.bin"), dir.join("run.exe"));
        std::fs::write(&held, "x").unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), &run).unwrap();
        let files = [text(&held), text(&run), text(&dir.join("not-there.dll"))];
        soon(&files, &[]);

        let own = std::fs::File::open(&held).unwrap();
        soon(&files, &[]);
        drop(own);

        // Whatever it shares: with nothing shared nobody else gets to the file at all.
        for share in ["", "!"] {
            let path = format!("{share}{}", text(&held));
            let other = start_with(&std::env::current_exe().unwrap(), &path, &dir);
            assert_eq!(std::fs::File::open(&held).is_err(), share == "!");
            soon(&files, &[other.0.id()]);
            drop(other);
            soon(&files, &[]);
        }

        let runs = start(&run, None, &dir);
        let clock = Instant::now();
        soon(&files, &[runs.0.id()]);
        eprintln!(
            "asked about three files over {} processes in {:?}",
            processes().unwrap().len(),
            clock.elapsed()
        );
        drop(runs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ours is the service's host, and of what it started only what runs from a file
    /// of ours: a shell in a session of the service that has roomlerd.exe open is not.
    #[test]
    fn ours_goes_by_who_started_it_and_its_file() {
        let dir = folder("ours");
        let (held, run) = (dir.join("held.bin"), dir.join("run.exe"));
        std::fs::write(&held, "x").unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), &run).unwrap();
        let quiet = |_: &str| {};
        let remember = |_: bool| Ok(());
        let live = |files: &[&Path], client| {
            let files = files.iter().map(|p| text(p)).collect();
            Live::new(files, client, &quiet, &remember)
        };
        let me = std::process::id();
        let runs = start(&run, None, &dir);
        let user = |m: &Live, host, pid| {
            let mut users = m.users(host).unwrap().into_iter();
            users.find(|user| user.pid == pid).unwrap()
        };
        let run_pid = runs.0.id();

        // This process plays the service's host.
        let m = live(&[&held, &run], None);
        assert!(
            user(&m, me, run_pid).ours,
            "started by the host, from a file of ours"
        );
        assert!(user(&m, run_pid, run_pid).ours, "the host itself");
        assert!(!user(&m, 4, run_pid).ours, "nothing to do with the service");
        assert_eq!(user(&m, me, run_pid).name, "run.exe");
        assert!(user(&m, me, run_pid).parent.is_some(), "this process");
        drop(runs);
        assert!(m.runs_ours(run_pid, "Run.exe"), "one that has just ended");
        assert!(!m.runs_ours(run_pid, "un.exe"));
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::copy(&run, elsewhere.join("run.exe")).unwrap();
        let namesake = start(&elsewhere.join("run.exe"), None, &dir);
        assert!(
            !m.runs_ours(namesake.0.id(), "run.exe"),
            "a program of the same name from another folder"
        );
        drop(namesake);
        let shell = start(&std::env::current_exe().unwrap(), Some(&held), &dir);
        assert!(
            !user(&m, me, shell.0.id()).ours,
            "started by the host, from another file"
        );

        // And of the program that started msiexec: this process started `shell`.
        let client = Some(shell.0.id());
        assert_eq!(live(&[&held], client).launcher(), None);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(live(&[&exe], client).launcher(), Some(me));
        assert_eq!(live(&[&exe], None).launcher(), None);
        drop(shell);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same with a program between, as the desktop app, which the service starts and
    /// which runs `roomlerd service status` every 10 s: that run is the app's.
    #[test]
    fn what_a_program_of_somebody_elses_started_is_not_ours() {
        let dir = folder("between");
        let (between, run) = (dir.join("between.exe"), dir.join("run.exe"));
        for copy in [&between, &run] {
            std::fs::copy(std::env::current_exe().unwrap(), copy).unwrap();
        }
        let (quiet, remember) = (|_: &str| {}, |_: bool| Ok(()));
        // This process plays the service's host again, and starts both or one.
        let started = start_and(&between, "", Some(&run), &dir);
        let ours = |files: &[&Path], name: &str| {
            let files = files.iter().map(|p| text(p)).collect();
            let m = Live::new(files, None, &quiet, &remember);
            let mut users = m.users(std::process::id()).unwrap().into_iter();
            let user = users.find(|user| user.name == name).unwrap();
            assert_ne!(user.pid, std::process::id());
            user.ours
        };
        assert!(!ours(&[&run], "run.exe"), "a stranger is between");
        assert!(ours(&[&run, &between], "run.exe"), "a program of ours is");
        assert!(ours(&[&run, &between], "between.exe"));
        drop(started);
        // The one it started ends with it, a moment later.
        soon(&[text(&run)], &[]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The desktop app's run of our program is in the next answer, also when it is over by
    /// then, and whether it came between two questions or in one.
    #[test]
    fn a_run_of_the_app_that_is_over_is_still_in_the_answer() {
        let dir = folder("app");
        let app = dir.join("Roomler-Desktop.exe");
        // Names of its own: a test beside this one sees the played app too.
        let (run, other) = (dir.join("apps-run.exe"), dir.join("other-run.exe"));
        for copy in [&app, &run, &other] {
            std::fs::copy(std::env::current_exe().unwrap(), copy).unwrap();
        }
        let (quiet, remember) = (|_: &str| {}, |_: bool| Ok(()));
        let m = Live::new(vec![text(&run)], None, &quiet, &remember);
        let names = |users: Vec<User>| -> Vec<(String, bool, bool, Option<String>)> {
            let of = |u: User| (u.name, u.ours, u.app, u.parent);
            users.into_iter().map(of).collect()
        };
        let parent = Some("Roomler-Desktop.exe".to_string());
        let want = [("apps-run.exe".to_string(), false, true, parent)];

        // Between two questions.
        let started = start_and(&app, "", Some(&run), &dir);
        m.watch(Duration::from_millis(1));
        drop(started);
        soon(&[text(&run)], &[]);
        assert_eq!(names(m.users(4).unwrap()), want, "it was there");
        assert_eq!(names(m.users(4).unwrap()), [], "each one is told once");

        // In one: the run begins and ends while the question is out, and that names it or
        // not.
        for named in [true, false] {
            let (its_app, its_run, its_dir) = (app.clone(), run.clone(), dir.clone());
            let users = m.users_by(4, move || {
                let started = start_and(&its_app, "", Some(&its_run), &its_dir);
                std::thread::sleep(Duration::from_millis(300));
                let there = using(&[text(&its_run)])?;
                drop(started);
                soon(&[text(&its_run)], &[]);
                assert_eq!(there.len(), 1);
                Ok(if named { there } else { BTreeSet::new() })
            });
            assert_eq!(names(users.unwrap()), want, "named: {named}");
        }
        // Whoever is in no list stays a stranger.
        let users = m
            .users_by(4, || Ok(BTreeSet::from([u32::MAX - 3])))
            .unwrap();
        let gone = "a process that is gone".to_string();
        assert_eq!(names(users), [(gone, false, false, None)]);
        // Who was in one between two questions, or in the last one of a question, has a
        // name in the next answer too.
        let me = std::process::id();
        for between in [true, false] {
            let started = start(&run, None, &dir);
            let pid = started.0.id();
            if between {
                m.watch(Duration::from_millis(1));
            } else {
                m.users_by(me, || Ok(BTreeSet::new())).unwrap();
            }
            drop(started);
            while processes().unwrap().contains_key(&pid) {
                std::thread::sleep(GLANCE);
            }
            let users = m.users_by(me, move || Ok(BTreeSet::from([pid]))).unwrap();
            assert!(users.len() == 1 && users[0].ours, "{between}: {users:?}");
        }

        // By the list alone: Windows tells no path of one that has just ended.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::copy(&run, elsewhere.join("apps-run.exe")).unwrap();
        let started = start_and(&app, "", Some(&elsewhere.join("apps-run.exe")), &dir);
        m.watch(Duration::from_millis(1));
        assert_eq!(names(m.runs()), want, "whatever Windows tells of its path");
        drop(started);
        soon(&[text(&elsewhere.join("apps-run.exe"))], &[]);

        // Nobody keeps an ended one in the list by a handle to it: that were a visit
        // without an end.
        let started = start_and(&app, "", Some(&run), &dir);
        m.watch(Duration::from_millis(1));
        let runs = m.runs();
        // SAFETY: handles closed by their guard, and only there to be open.
        let kept = [started.0.id(), runs[0].pid]
            .map(|pid| unsafe { Owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)) });
        assert!(kept.iter().all(|handle| !handle.0.is_null()));
        drop(started);
        let clock = Instant::now();
        while !m.runs().is_empty() || processes().unwrap().contains_key(&runs[0].pid) {
            assert!(clock.elapsed() < Duration::from_secs(20), "still listed");
            m.watch(Duration::from_millis(1));
        }
        drop(kept);

        // A program of ours by its name, and the app's by who started it.
        for (exe, by_app) in [(&other, true), (&run, false)] {
            let _ = m.runs();
            let started = if by_app {
                start_and(&app, "", Some(exe), &dir)
            } else {
                start(exe, None, &dir)
            };
            m.watch(Duration::from_millis(1));
            assert_eq!(names(m.runs()), [], "{exe:?}");
            drop(started);
        }
        soon(&[text(&app), text(&run), text(&other)], &[]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An app that starts nothing of ours says so by an event with its pid in its name.
    #[test]
    fn an_app_that_asks_for_the_state_itself_is_told_by_its_event() {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // No process has a pid of this height.
        let pid = 0x7100_0000 + std::process::id();
        assert!(!asks_itself(pid));
        let app = include_str!("../../roomler-desktop/src/service_state.rs");
        let name = "Global\\RoomlerDesktopAsksItself-";
        assert!(app.contains(&format!("\"{}{{}}\"", name.replace('\\', "\\\\"))));
        let name = wide(&format!("{name}{pid}"));
        // SAFETY: a null-terminated name that outlives the call; the guard closes it.
        let event = Owned(unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) });
        assert!(!event.0.is_null());
        assert!(asks_itself(pid));
        assert!(!asks_itself(pid + 1), "each app speaks for itself");
        drop(event);
        assert!(!asks_itself(pid), "it is gone with the app");

        let named = |name: &str| Process {
            parent: 0,
            name: name.to_string(),
        };
        let mut all = HashMap::from([(1, named("roomlerd.exe")), (2, named(APP))]);
        assert!(an_app_starts_ours(&all, |_| false), "an older one");
        assert!(!an_app_starts_ours(&all, |pid| pid == 2), "one of these");
        all.insert(3, named("Roomler-Desktop.exe"));
        assert!(an_app_starts_ours(&all, |pid| pid == 2), "one of each");
    }

    /// One this install may not open is there too: another person's app.
    #[test]
    fn an_event_that_may_not_be_opened_is_there() {
        use windows_sys::Win32::Security::{
            ACL, ACL_REVISION, InitializeAcl, InitializeSecurityDescriptor, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
        };
        use windows_sys::Win32::System::Threading::CreateEventW;
        let pid = 0x7200_0000 + std::process::id();
        let name = wide(&format!("Global\\RoomlerDesktopAsksItself-{pid}"));
        // SAFETY: structs of this frame, each of its own size; a list without an entry
        // gives nobody a right.
        let event = unsafe {
            let mut nobody: ACL = std::mem::zeroed();
            let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let to = (&raw mut sd).cast();
            let size = size_of::<ACL>() as u32;
            assert_ne!(InitializeAcl(&mut nobody, size, ACL_REVISION), 0);
            assert_ne!(InitializeSecurityDescriptor(to, 1), 0);
            assert_ne!(SetSecurityDescriptorDacl(to, 1, &nobody, 0), 0);
            let with = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: to,
                bInheritHandle: 0,
            };
            Owned(CreateEventW(&with, 1, 0, name.as_ptr()))
        };
        assert!(!event.0.is_null());
        assert!(asks_itself(pid));
    }

    #[test]
    fn whose_a_process_is_goes_by_who_started_it() {
        // No process has a pid of this height, so Windows tells no path of any of them,
        // as of one that is just ending, and each is known by its name.
        const HOST: u32 = 0x7000_0010;
        const NOBODY: u32 = HOST + 99;
        let (ours, app, stranger) = ((true, false), (false, true), (false, false));
        let rows = [
            (0, NOBODY, "moved aside.tmp", ours), // the host, by its pid alone
            (1, HOST, "roomlerd.exe", ours),      // its worker
            (2, HOST + 1, "ROOMLERD.EXE", ours),  // a probe of the encoders
            (3, NOBODY, "roomlerd.exe", stranger), // one whose worker is gone
            // The desktop app of the host, of the worker and of a sign-in, with its poll.
            (10, HOST, "roomler-desktop.exe", app),
            (11, HOST + 10, "roomlerd.exe", app),
            (12, HOST + 1, "Roomler-Desktop.exe", app),
            (13, HOST + 12, "roomlerd.exe", app),
            (14, NOBODY, "roomler-desktop.exe", app),
            (15, HOST + 14, "roomlerd.exe", app),
            // A shell in a session of the service, and our programs in it.
            (20, HOST + 1, "cmd.exe", stranger),
            (21, HOST + 20, "roomler.exe", stranger),
            (22, HOST + 20, "roomlerd.exe", stranger),
            (23, HOST + 22, "roomlerd.exe", stranger),
            (30, NOBODY, "scan.exe", stranger),
        ];
        let all: HashMap<u32, Process> = rows
            .iter()
            .map(|(pid, parent, name, _)| {
                let name = name.to_string();
                let parent = *parent;
                (HOST + pid, Process { parent, name })
            })
            .collect();
        // The package's own files. The app is none of them: were it one, its poll would
        // be the service's.
        let wxs = include_str!("../../roomlerd/wix-perMachine/main.wxs");
        let files: Vec<String> = wxs
            .split("<File")
            .skip(1)
            .filter(|file| file.starts_with(char::is_whitespace))
            .map(|file| file.split("Name='").nth(1).unwrap())
            .map(|name| format!(r"C:\Roomler\{}", name.split('\'').next().unwrap()))
            .collect();
        assert!(files.iter().any(|file| file.ends_with(r"\roomlerd.exe")));
        let (quiet, remember) = (|_: &str| {}, |_: bool| Ok(()));
        let live = Live::new(files, None, &quiet, &remember);
        for (pid, _, name, want) in rows {
            let user = user(&all, HOST + pid, HOST, |link, link_name| {
                assert_ne!(link, HOST, "the host is known by its pid");
                assert_eq!(all[&link].name, link_name, "each link with its own pid");
                live.runs_ours(link, link_name)
            });
            assert_eq!((user.ours, user.app), want, "{pid}, {name}");
        }
        let gone = user(&all, NOBODY, HOST, |_, _| true);
        assert!(!gone.ours, "one nobody saw is a stranger");
    }

    #[test]
    fn a_question_that_hangs_is_given_up() {
        assert_eq!(within(S, || Ok(7), || ()), Ok(7));
        const S: Duration = Duration::from_secs(5);
        let clock = Instant::now();
        let mut looks = 0;
        let hung = within(
            Duration::from_millis(200),
            || {
                std::thread::sleep(Duration::from_secs(2));
                Ok(7)
            },
            || looks += 1,
        );
        assert!(
            looks > 20,
            "{looks}: 13 are the scheduler's ticks in 200 ms"
        );
        assert!(hung.unwrap_err().contains("not answered"));
        assert!(clock.elapsed() < Duration::from_secs(1));
        assert!(
            within(S, || -> Result<(), String> { panic!("on purpose") }, || ())
                .unwrap_err()
                .contains("panic")
        );
    }
}
