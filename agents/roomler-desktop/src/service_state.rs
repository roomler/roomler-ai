// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5204 — on Windows the app asks for the device service's state itself, and starts
//! nothing for it.
//!
//! Until then `probe_service_state` ran `roomlerd service status --as-service`, and
//! `roomlerd service status` behind it where the service did not run: every 10 s, so
//! also in the middle of an update. Such a run has our files open. The installer had
//! to find a moment between two of them ([`docs/installation.md`], #5196), and while
//! the service was away there were two in a row.
//!
//! The answers are the ones `roomlerd` gives, from the same places: the service manager
//! (`win_service::status`), and Task Scheduler (`service/user_task.rs`, `status`), which
//! `schtasks.exe` asks over the same interface. [`state`] is the rule, on an [`Ask`] the
//! tests play.
//!
//! [`docs/installation.md`]: ../../../docs/installation.md

/// The service, and its name before the rename.
// RETIRED-NAME-ANCHOR(1): a host installed before the rename has its service under this name.
const SERVICES: [&str; 2] = ["Roomler", "RoomlerAgentService"];
/// The per-user task's names before #3801. Any account's task may hold one, so it counts
/// only where it runs as this account.
// RETIRED-NAME-ANCHOR(1): a host may still carry the task from before the rename.
const SHARED_TASKS: [&str; 2] = ["Roomler", "RoomlerAgent"];

const ACCESS_DENIED: u32 = 5;

/// What Windows is asked. An error is its code, and never "not there".
trait Ask {
    /// Whether the service `name` runs; `None` where there is none of that name.
    fn service(&self, name: &str) -> Result<Option<bool>, u32>;
    /// The SID of this process's account.
    fn account(&self) -> Result<String, u32>;
    /// The task `name`: `None` where there is none, else the SID of the account it runs
    /// as, as far as its definition tells one.
    fn task(&self, name: &str) -> Result<Option<Option<String>>, u32>;
}

/// The kind of this device's service, and whether it runs, as `StatusReport` has them.
/// `"unknown"` where Windows did not answer: only a full answer says that none is there.
fn state(ask: &impl Ask) -> (&'static str, bool) {
    let service = service(ask);
    if service == Ok(Some(true)) {
        return ("scmService", true);
    }
    // A per-user task is the device's where the service does not run: a stopped service
    // beside it is left over from another install.
    match (task(ask), service) {
        (Ok(true), _) => ("scheduledTask", false),
        (_, Ok(Some(_))) => ("scmService", false),
        (Ok(false), Ok(None)) => ("none", false),
        _ => ("unknown", false),
    }
}

/// #5214 — the kind for a command that writes the config: whose that is depends on the
/// service alone. So where there is none, it is `"none"` too where only Task Scheduler did
/// not answer: with that one off for good, nobody could enroll in the app otherwise.
fn to_write(ask: &impl Ask) -> &'static str {
    match state(ask).0 {
        "unknown" if service(ask) == Ok(None) => "none",
        kind => kind,
    }
}

fn service(ask: &impl Ask) -> Result<Option<bool>, u32> {
    let [name, retired] = SERVICES;
    match ask.service(name) {
        Ok(Some(runs)) => Ok(Some(runs)),
        other => match ask.service(retired)? {
            Some(runs) => Ok(Some(runs)),
            None => other,
        },
    }
}

/// Whether this account's autostart task is registered.
fn task(ask: &impl Ask) -> Result<bool, u32> {
    let account = ask.account()?;
    if ask
        .task(&format!("{}-{account}", SHARED_TASKS[0]))?
        .is_some()
    {
        return Ok(true);
    }
    for name in SHARED_TASKS {
        match ask.task(name) {
            Ok(Some(Some(of))) if of.eq_ignore_ascii_case(&account) => return Ok(true),
            // Another account's, or one this account may not even see.
            Ok(_) | Err(ACCESS_DENIED) => {}
            Err(code) => return Err(code),
        }
    }
    Ok(false)
}

#[cfg(windows)]
pub use live::{here, here_to_write, say_that_it_asks_itself};

#[cfg(windows)]
mod live {
    use super::*;
    use std::ptr;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{BSTR, HRESULT};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SERVICE_DOES_NOT_EXIST,
        GetLastError, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetTokenInformation, LookupAccountNameW, PSID, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
        SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, OpenProcessToken,
    };

    /// This device's service, read only.
    pub fn here() -> (String, bool) {
        let (kind, runs) = state(&Windows);
        (kind.to_string(), runs)
    }

    /// The kind of this device's service for a command that writes the config ([`to_write`]).
    pub fn here_to_write() -> String {
        to_write(&Windows).to_string()
    }

    /// From the app's start on, asked or not, for as long as this process lives, an event
    /// with its pid in its name: the installer waits for the runs of `roomlerd` of an app
    /// without one (`asks_itself`, `agents/roomler-msi-ca/src/service.rs`). Called once, where
    /// Tauri sets the app up: a start that leaves again at once, or hands over to the app that
    /// runs, has ended before.
    pub fn say_that_it_asks_itself() {
        let name = wide(&format!(
            "Global\\RoomlerDesktopAsksItself-{}",
            std::process::id()
        ));
        // SAFETY: a null-terminated name that outlives the call. The handle is this
        // process's to keep: the event is there as long as it is.
        if unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) }.is_null() {
            tracing::info!(error = last_error(), "an update waits longer for this app");
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn last_error() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetLastError() }
    }

    /// A Win32 code out of its HRESULT, and any other as it is.
    fn code_of(e: windows::core::Error) -> u32 {
        let code = e.code().0 as u32;
        if code & 0xFFFF_0000 == 0x8007_0000 {
            code & 0xFFFF
        } else {
            code
        }
    }

    pub(super) struct Windows;

    struct Sc(SC_HANDLE);
    impl Drop for Sc {
        fn drop(&mut self) {
            // SAFETY: a handle of the service manager's that this module opened.
            unsafe { CloseServiceHandle(self.0) };
        }
    }

    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a handle this module opened.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// COM on this thread, for one question.
    struct Com(bool);
    impl Com {
        fn start() -> Self {
            // SAFETY: undone by the guard where it took. A thread that has COM in another
            // way refuses this, and serves as it is.
            Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
        }
    }
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: the end of what `start` began on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    impl Ask for Windows {
        /// The right to read the status and no other, and both handles are closed as this
        /// returns: a service that is being removed stays while anybody holds one.
        fn service(&self, name: &str) -> Result<Option<bool>, u32> {
            let name = wide(name);
            // SAFETY: a null-terminated name that outlives the calls, a plain struct, and
            // handles their guards close.
            unsafe {
                let manager = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
                if manager.is_null() {
                    return Err(last_error());
                }
                let manager = Sc(manager);
                let service = OpenServiceW(manager.0, name.as_ptr(), SERVICE_QUERY_STATUS);
                if service.is_null() {
                    return match last_error() {
                        ERROR_SERVICE_DOES_NOT_EXIST => Ok(None),
                        code => Err(code),
                    };
                }
                let service = Sc(service);
                let mut status: SERVICE_STATUS = std::mem::zeroed();
                if QueryServiceStatus(service.0, &mut status) == 0 {
                    return Err(last_error());
                }
                Ok(Some(status.dwCurrentState == SERVICE_RUNNING))
            }
        }

        fn account(&self) -> Result<String, u32> {
            // u64 for the struct's alignment; a TOKEN_USER is at most 84 bytes.
            let mut user = [0u64; 32];
            let mut len = 0u32;
            // SAFETY: the pseudo-handle of this process, a token its guard closes, and a
            // buffer of the length passed that starts with a TOKEN_USER.
            unsafe {
                let mut token: HANDLE = ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                    return Err(last_error());
                }
                let token = Owned(token);
                let size = size_of_val(&user) as u32;
                let into = user.as_mut_ptr().cast();
                if GetTokenInformation(token.0, TokenUser, into, size, &mut len) == 0 {
                    return Err(last_error());
                }
                sid_text((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid)
            }
        }

        fn task(&self, name: &str) -> Result<Option<Option<String>>, u32> {
            let _com = Com::start();
            let nobody = VARIANT::default();
            // SAFETY: calls on interfaces that live to the end of this block, on the
            // thread that made them.
            let definition = unsafe {
                CoCreateInstance::<_, ITaskService>(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
                    .and_then(|tasks| {
                        tasks.Connect(&nobody, &nobody, &nobody, &nobody)?;
                        tasks.GetFolder(&BSTR::from("\\"))
                    })
                    .map_err(code_of)
                    .map(|folder| folder.GetTask(&BSTR::from(name)).and_then(|t| t.Xml()))
            }?;
            match definition {
                Ok(xml) => Ok(Some(principal(&xml.to_string()).and_then(sid_of))),
                Err(e)
                    if [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND]
                        .map(HRESULT::from_win32)
                        .contains(&e.code()) =>
                {
                    Ok(None)
                }
                Err(e) => Err(code_of(e)),
            }
        }
    }

    /// # Safety
    /// `sid` is a valid SID.
    unsafe fn sid_text(sid: PSID) -> Result<String, u32> {
        let mut text = ptr::null_mut();
        // SAFETY: the caller's SID; the text is null-terminated, and freed once read.
        unsafe {
            if ConvertSidToStringSidW(sid, &mut text) == 0 {
                return Err(last_error());
            }
            let len = (0..).take_while(|at| *text.add(*at) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            Ok(sid)
        }
    }

    /// The SID of the account a definition names: as a SID, or as a name Windows knows.
    fn sid_of(account: String) -> Option<String> {
        if account.starts_with("S-1-") {
            return Some(account);
        }
        let name = wide(&account);
        // The longest SID there is has 68 bytes, the longest domain 255 letters.
        let (mut sid, mut domain) = ([0u32; 17], [0u16; 256]);
        let (mut sid_len, mut domain_len) = (size_of_val(&sid) as u32, domain.len() as u32);
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: a null-terminated name, and buffers with their lengths.
        unsafe {
            let ok = LookupAccountNameW(
                ptr::null(),
                name.as_ptr(),
                sid.as_mut_ptr().cast(),
                &mut sid_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            );
            (ok != 0).then(|| sid_text(sid.as_mut_ptr().cast()).ok())?
        }
    }
}

/// The account in a task's definition, as `principal_user_id` of `service/user_task.rs`
/// reads it: its principal's, never a trigger's.
fn principal(xml: &str) -> Option<String> {
    let principals = xml.split_once("<Principals")?.1;
    let principals = principals.split_once("</Principals>")?.0;
    let user = principals.split_once("<UserId>")?.1.split_once("</UserId>");
    let user = user?.0.trim().replace("&apos;", "'").replace("&amp;", "&");
    (!user.is_empty()).then_some(user)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const OTHER: &str = "S-1-5-21-1-2-3-1002";
    const RPC_FAILED: u32 = 1726;

    /// A device by what it answers. What is not there is not there.
    #[derive(Default)]
    struct Played {
        services: HashMap<&'static str, Result<bool, u32>>,
        tasks: HashMap<String, Result<Option<&'static str>, u32>>,
        no_account: bool,
        asked: RefCell<Vec<String>>,
    }

    impl Ask for Played {
        fn service(&self, name: &str) -> Result<Option<bool>, u32> {
            self.asked.borrow_mut().push(format!("service {name}"));
            self.services.get(name).copied().transpose()
        }
        fn account(&self) -> Result<String, u32> {
            if self.no_account {
                return Err(ACCESS_DENIED);
            }
            Ok(ME.to_string())
        }
        fn task(&self, name: &str) -> Result<Option<Option<String>>, u32> {
            self.asked.borrow_mut().push(format!("task {name}"));
            let there = self.tasks.get(name).copied().transpose()?;
            Ok(there.map(|of| of.map(str::to_string)))
        }
    }

    fn own_task() -> String {
        format!("Roomler-{ME}")
    }

    fn device(
        service: Option<Result<bool, u32>>,
        task: Option<Result<Option<&'static str>, u32>>,
    ) -> Played {
        Played {
            services: service.map(|s| ("Roomler", s)).into_iter().collect(),
            tasks: task.map(|t| (own_task(), t)).into_iter().collect(),
            ..Played::default()
        }
    }

    #[test]
    fn a_running_service_is_the_answer_and_nothing_else_is_asked() {
        let d = device(Some(Ok(true)), Some(Ok(Some(ME))));
        assert_eq!(state(&d), ("scmService", true));
        assert_eq!(*d.asked.borrow(), ["service Roomler"]);
    }

    /// The four answers, and what an error leaves of them, as `roomlerd service status`
    /// had them, but for the last column's `unknown`: that was `none`.
    #[test]
    fn every_answer_of_the_service_with_every_answer_of_the_task() {
        let (there, denied, lost) = (Some(Ok(Some(ME))), Err(ACCESS_DENIED), Err(RPC_FAILED));
        for (service, with_task, without, task_fails) in [
            (Some(Ok(true)), "scmService", "scmService", "scmService"),
            (Some(Ok(false)), "scheduledTask", "scmService", "scmService"),
            (None, "scheduledTask", "none", "unknown"),
            (Some(denied), "scheduledTask", "unknown", "unknown"),
            (Some(lost), "scheduledTask", "unknown", "unknown"),
        ] {
            let runs = service == Some(Ok(true));
            for (task, want) in [
                (there, with_task),
                (None, without),
                (Some(Err(RPC_FAILED)), task_fails),
                (Some(Err(ACCESS_DENIED)), task_fails),
            ] {
                let got = state(&device(service, task));
                assert_eq!(got, (want, runs), "{service:?}, {task:?}");
            }
            let d = Played {
                no_account: true,
                ..device(service, there)
            };
            assert_eq!(state(&d), (task_fails, runs), "{service:?}, no account");
        }
    }

    /// #5214 — the config of a command that writes: where there is no service it is the
    /// person's, whatever Task Scheduler says. Refused only where the service manager gave
    /// no answer and no task told whose device it is.
    #[test]
    fn a_writer_is_refused_only_where_the_service_itself_is_not_known() {
        let (there, denied, lost) = (Some(Ok(Some(ME))), Err(ACCESS_DENIED), Err(RPC_FAILED));
        let (services, persons) = (Ok(true), Ok(false));
        let refused = crate::commands::is_the_services(None, true);
        assert!(refused.is_err());
        for (service, with_task, without, task_fails) in [
            (Some(Ok(true)), &services, &services, &services),
            (Some(Ok(false)), &persons, &services, &services),
            (None, &persons, &persons, &persons),
            (Some(denied), &persons, &refused, &refused),
            (Some(lost), &persons, &refused, &refused),
        ] {
            let got = |d: &Played| crate::commands::is_the_services(Some(to_write(d)), true);
            for (task, want) in [
                (there, with_task),
                (None, without),
                (Some(Err(RPC_FAILED)), task_fails),
                (Some(Err(ACCESS_DENIED)), task_fails),
            ] {
                let d = device(service, task);
                assert_eq!(&got(&d), want, "{service:?}, {task:?}");
            }
            let d = Played {
                no_account: true,
                ..device(service, there)
            };
            assert_eq!(&got(&d), task_fails, "{service:?}, no account");
        }
    }

    #[test]
    fn a_service_from_before_the_rename_counts_where_the_new_one_is_not_there() {
        let retired = |new: Option<Result<bool, u32>>, old| {
            let mut d = device(new, None);
            d.services.insert(SERVICES[1], old);
            state(&d)
        };
        assert_eq!(retired(None, Ok(true)), ("scmService", true));
        assert_eq!(retired(None, Ok(false)), ("scmService", false));
        assert_eq!(retired(Some(Ok(false)), Ok(true)), ("scmService", false));
        assert_eq!(retired(None, Err(ACCESS_DENIED)), ("unknown", false));
        assert_eq!(
            retired(Some(Err(RPC_FAILED)), Ok(true)),
            ("scmService", true)
        );
    }

    #[test]
    fn a_task_under_a_shared_name_is_ours_only_where_it_runs_as_us() {
        for name in SHARED_TASKS {
            for (answer, want) in [
                (Ok(Some(ME)), "scheduledTask"),
                (Ok(Some(OTHER)), "none"),
                (Ok(None), "none"),
                (Err(ACCESS_DENIED), "none"),
                (Err(RPC_FAILED), "unknown"),
            ] {
                let mut d = device(None, None);
                d.tasks.insert(name.to_string(), answer);
                assert_eq!(state(&d), (want, false), "{name}: {answer:?}");
            }
        }
    }

    #[test]
    fn the_account_of_a_definition_is_its_principals() {
        let xml = |user: &str| {
            format!(
                "<Task><Triggers><LogonTrigger><UserId>{OTHER}</UserId></LogonTrigger></Triggers>\
                 <Principals><Principal id=\"Author\">{user}</Principal></Principals></Task>"
            )
        };
        let of = |user: &str| principal(&xml(user));
        assert_eq!(of(&format!("<UserId>{ME}</UserId>")).as_deref(), Some(ME));
        let named = of("<UserId>A&amp;B\\o&apos;neil</UserId>");
        assert_eq!(named.as_deref(), Some("A&B\\o'neil"));
        assert_eq!(of("<GroupId>S-1-5-32-545</GroupId>"), None);
        assert_eq!(principal("<Task/>"), None);
    }

    /// The names are `roomlerd`'s, which registers what this looks for.
    #[test]
    fn the_names_are_the_ones_roomlerd_registers() {
        let service = include_str!("../../roomlerd/src/win_service/mod.rs");
        let task = include_str!("../../roomlerd/src/service/user_task.rs");
        for (source, name, value) in [
            (service, "NEW_SERVICE_NAME", SERVICES[0]),
            (service, "LEGACY_SERVICE_NAME", SERVICES[1]),
            (task, "SHARED", SHARED_TASKS[0]),
            (task, "RETIRED", SHARED_TASKS[1]),
        ] {
            let want = format!("const {name}: &str = \"{value}\";");
            assert!(source.contains(&want), "{want}");
        }
        assert!(task.contains("format!(\"{SHARED}-{sid}\")"));
    }

    /// #5204 — no way to the service's state starts a program: neither this module, nor
    /// what the app's poll and its pages call on Windows.
    #[test]
    fn asking_for_the_state_starts_nothing() {
        let commands = include_str!("commands.rs").replace("\r\n", "\n");
        let bodies: Vec<&str> = commands
            .split("\nfn probe_service_state()")
            .skip(1)
            .map(|rest| rest.split_once("\n}\n").unwrap().0)
            .collect();
        let windows = bodies.iter().find(|b| b.contains("service_state::here()"));
        let windows = windows.expect("on Windows the app asks for itself");
        let this = include_str!("service_state.rs");
        let this = this.split("#[cfg(test)]").next().unwrap();
        for start in ["Command", "agent_exe_path", "CreateProcess", "ShellExecute"] {
            assert!(!windows.contains(start), "{start}: {windows}");
            assert!(!this.contains(start), "{start}");
        }
    }

    /// The real service manager and the real Task Scheduler, by names that are nobody's:
    /// what they answer for what is not there, and for a service of Windows' own.
    #[cfg(windows)]
    #[test]
    fn windows_answers_for_what_is_there_and_what_is_not() {
        let windows = live::Windows;
        assert_eq!(windows.service("EventLog"), Ok(Some(true)));
        assert_eq!(windows.service("Roomler no such service"), Ok(None));
        assert_eq!(windows.task("Roomler no such task"), Ok(None));
        let me = windows.account().unwrap();
        assert!(me.starts_with("S-1-5-"), "{me}");
    }

    /// The installer looks for this event (`asks_itself`, `roomler-msi-ca`).
    #[cfg(windows)]
    #[test]
    fn the_app_says_that_it_asks_itself() {
        use windows_sys::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
        say_that_it_asks_itself();
        let name = format!("Global\\RoomlerDesktopAsksItself-{}\0", std::process::id());
        let name: Vec<u16> = name.encode_utf16().collect();
        // SAFETY: a null-terminated name that outlives the call.
        let event = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        assert!(!event.is_null(), "it lives as long as the app");
    }

    /// It says so at its start, not at its first question: an app that never asks would
    /// cost an update 22 s. The first thing in Tauri's setup, which only the process that
    /// stays as the app comes to.
    #[test]
    fn the_app_says_so_at_its_start() {
        let main = include_str!("main.rs");
        let (_, setup) = main.split_once(".setup(move |app| {").unwrap();
        let code = setup.lines().map(|line| line.split("//").next().unwrap());
        let mut code = code.map(str::trim).filter(|line| !line.is_empty());
        assert_eq!(code.next(), Some("#[cfg(windows)]"));
        let says = "service_state::say_that_it_asks_itself();";
        assert_eq!(code.next(), Some(says));
        assert_eq!(main.matches(says).count(), 1);
    }

    /// The same for a service and tasks of this test's own, on a runner alone: a stopped
    /// one, one this account may not ask about, and one that is gone.
    #[cfg(windows)]
    #[test]
    fn windows_answers_for_a_service_and_a_task_of_this_tests_own() {
        if std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none() {
            return;
        }
        let system32 = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let system32 = system32.join("System32");
        let run = |tool: &str, args: &[&str]| {
            let out = std::process::Command::new(system32.join(tool))
                .args(args)
                .output();
            let out = out.unwrap();
            assert!(out.status.success(), "{tool} {args:?}: {out:?}");
        };
        let windows = live::Windows;
        let name = format!("smoke-5204-{}", std::process::id());

        run(
            "sc.exe",
            &["create", &name, "binPath=", "C:\\smoke-5204.exe"],
        );
        assert_eq!(windows.service(&name), Ok(Some(false)));
        // Everything to SYSTEM, and to the administrators all but the question.
        let sd = "D:(A;;GA;;;SY)(A;;SDRCWDWO;;;BA)";
        run("sc.exe", &["sdset", &name, sd]);
        assert_eq!(windows.service(&name), Err(ACCESS_DENIED));
        run("sc.exe", &["delete", &name]);
        // Gone once nobody has a handle on it: none of this process's was left.
        let gone = || windows.service(&name) == Ok(None);
        let mut left = 100;
        while !gone() && left > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            left -= 1;
        }
        assert!(gone(), "{:?}", windows.service(&name));

        let me = windows.account().unwrap();
        for (account, want) in [(None, me.as_str()), (Some("SYSTEM"), "S-1-5-18")] {
            let mut args = vec!["/Create", "/TN", &name, "/TR", "cmd.exe", "/F"];
            args.extend(["/SC", "ONCE", "/ST", "00:00"]);
            args.extend(account.into_iter().flat_map(|a| ["/RU", a]));
            run("schtasks.exe", &args);
            assert_eq!(windows.task(&name), Ok(Some(Some(want.to_string()))));
        }
        run("schtasks.exe", &["/Delete", "/TN", &name, "/F"]);
        assert_eq!(windows.task(&name), Ok(None));
    }
}
