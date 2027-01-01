// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomlerdw.exe` — what the per-user Scheduled Task runs, so the daemon has
//! no window (#3292), and since FR-150 P2 (#3295) its supervisor. The `w` is the
//! one in `pythonw.exe` and `javaw.exe`. Every custom action of both MSIs runs
//! it too (the per-Machine one since FR-169): the updater starts msiexec in the
//! signed-in person's session, and a step started as `roomlerd.exe` got a
//! terminal on that person's screen. Those verbs are waited for once, and the
//! launcher leaves with the step's exit code, which `Return='check'` reads.
//!
//! # Why
//!
//! `roomlerd.exe` is a console program and has to stay one: `enroll`, `service`
//! and every diagnostic answer on the terminal they were run from. But Task
//! Scheduler gives a console program started with an interactive token a new
//! console, so a per-user daemon kept a terminal of raw logs on the person's
//! desktop, and closing that window killed the daemon. This windows-subsystem
//! launcher gets no console, and starts the daemon the way the service's
//! supervisor starts its worker (`win_service::supervisor`).
//!
//! The alternatives, measured on a Win11 guest:
//! * `FreeConsole` first thing in the daemon leaves the terminal opening anyway:
//!   the console already exists when `main` runs.
//! * `conhost.exe --headless` as the task's command is undocumented, and public
//!   EDR rules look for exactly that command line.
//!
//! # Behaviour notes
//!
//! * `CREATE_NO_WINDOW`, not `DETACHED_PROCESS`: the daemon keeps a console
//!   nobody can see, and the console programs it spawns share it. With no console
//!   at all, every spawn without its own `CREATE_NO_WINDOW` would open one.
//! * FR-150 P2: for the daemon's own run, exactly `run --supervisor task`, it
//!   starts the daemon again after a crash or a start that failed, with the
//!   service supervisor's backoff, and leaves with the daemon's code after a
//!   deliberate end or while the session ends ([`ends`]). Task Scheduler's own
//!   `<RestartOnFailure>` restarts no exit at all (#3292). Every other verb it
//!   runs (`--version` for the launcher check, `service start` for the start
//!   task) and the daemon's run with `ROOMLERDW_SUPERVISE=0` are waited for
//!   once, as before P2.
//! * #5330: the per-user MSI's last step, `clean-old-folder`, is waited for no
//!   longer than [`ends::OLD_FOLDER_BOUND`]: our program never waits long for
//!   another program that has a file open.
//! * It stays while the daemon runs and leaves with the daemon's code, because
//!   Task Scheduler watches THIS process: its `Running` state, `IgnoreNew` and
//!   `LastTaskResult` must keep meaning what they meant for the daemon.
//! * The daemon sits in a kill-on-close job, because `schtasks /End` ends this
//!   process and nothing below it, measured: without the job the task reads
//!   `Ready`, `/End` reports success, and the daemon runs on. Task Scheduler's own
//!   job, which holds this process too, is not what `/End` closes. The job lets the
//!   daemon's children out, with or without their asking: `msiexec` and its watcher
//!   must outlive the daemon on an update, and so must the companion and a session's
//!   shell. `/End` stays a hard stop: nothing restarts the daemon once this process
//!   has gone.
//! * At logoff it is shut down after the daemon, which gets its own console
//!   control event first; otherwise this process going would kill the daemon
//!   through the job before that event arrived.
//! * The daemon is the sibling file, never looked up on PATH, so another Roomler
//!   install elsewhere can never be started in its place.
//! * The daemon's stdio is `NUL`. Its stdout carries only what its rolling log
//!   carries too, and a task-supervised daemon points its own stderr at that log
//!   (`logging::send_stderr_to_the_log`). The launcher writes nothing itself: it
//!   must not touch the data tree, so the daemon's own log shows each start.
//! * A start that failed has no daemon to log it, so its exit code carries
//!   Windows' error number (#5098, [`ends::no_daemon`]): 127000005 is error 5.
//! * A damaged `roomlerd.exe` fails the start at once, with no dialog, whoever
//!   started the launcher ([`with_no_error_dialog`]).
//! * It never waits for another program that has `roomlerd.exe` or a library
//!   beside it open: it asks for them for [`ASKS_FOR`], in some of the
//!   installer's steps for [`THEY_ASK_FOR`], and then the start has failed, with
//!   Windows' error 32 ([`keep_the_daemon`]).
#![cfg_attr(
    test,
    allow(
        clippy::unchecked_time_subtraction,
        reason = "tests take times apart and back-date on purpose (#4640)"
    )
)]
#![cfg_attr(windows, windows_subsystem = "windows")]

// FR-150 P2 — pure, and compiled on every OS so its tests run everywhere; only
// the Windows launcher runs it.
#[cfg_attr(not(windows), allow(dead_code))]
mod ends;

#[cfg(windows)]
fn main() -> ! {
    std::process::exit(run())
}

#[cfg(not(windows))]
fn main() {
    // The workspace builds on every OS; only the Windows MSIs ship this.
    eprintln!("roomlerdw is the Windows Scheduled Task's launcher: nothing to do here");
    std::process::exit(2);
}

#[cfg(windows)]
fn run() -> i32 {
    let me = match std::env::current_exe() {
        Ok(me) => me,
        // No path to the daemon either: the same end as a start that failed.
        Err(error) => return ends::no_daemon(&error),
    };
    shut_down_after_the_daemon();
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut launcher = Launcher {
        daemon: me.with_file_name("roomlerd.exe"),
        args: args.clone(),
        job: kill_on_close_job(),
        clock: std::time::Instant::now(),
    };
    let switch = std::env::var_os(ends::SUPERVISE_ENV);
    ends::launch(&args, switch.as_deref(), &mut launcher)
}

/// The Windows side of [`ends::Seam`]: the daemon beside this file, started the
/// way the service's supervisor starts its worker, in the kill-on-close job.
#[cfg(windows)]
struct Launcher {
    /// The sibling `roomlerd.exe`.
    daemon: std::path::PathBuf,
    /// This process's own arguments, handed to every daemon it starts.
    args: Vec<std::ffi::OsString>,
    /// [`kill_on_close_job`]'s job, which every daemon joins.
    job: Option<windows_sys::Win32::Foundation::HANDLE>,
    /// Where [`ends::Seam::now`] counts from.
    clock: std::time::Instant,
}

/// How long a start asks for `roomlerd.exe` and its libraries, all together,
/// while another program has one of them open. An installer's step has this one
/// start; the daemon's run has its backoff too.
#[cfg(windows)]
const ASKS_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// Some of the installer's steps ask longer for our own files, because nothing
/// makes up for them later: in the packages' own words, first the per-Machine
/// one's, then the per-user one's. `RollbackSystemContext` runs one of the
/// SystemContext commands, so it asks as long. `docs/installation.md` has a table.
#[cfg(windows)]
const ASK_LONGER: [&str; 9] = [
    "service stop --as-service --for-upgrade",
    "service uninstall --as-service",
    "service install --as-service",
    "restart-service --timeout-secs 60",
    "enable-system-context",
    "disable-system-context",
    "keep-system-context",
    "service install",
    "service stop --for-upgrade",
];

/// How long those ask. Past it a step still gives up, and what it was to do is not
/// done: a service was not stopped, say, or its entry stays in the list until a
/// later install writes it again. What an install can take with it is added up in
/// `an_updates_installer_has_the_time_for_its_steps` (`post_install.rs`).
#[cfg(windows)]
const THEY_ASK_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a start with `args` asks. By equality: nothing else asks longer.
#[cfg(windows)]
fn asks_for(args: &[std::ffi::OsString]) -> std::time::Duration {
    let is = |step: &&str| args.iter().eq(step.split(' '));
    if ASK_LONGER.iter().any(is) {
        THEY_ASK_FOR
    } else {
        ASKS_FOR
    }
}

/// The runtime libraries both packages put beside `roomlerd.exe`: what one from
/// before #5311 asks for, and the one started here can be that old. Not
/// `wintun.dll`: the daemon opens that one itself, before it loads it.
#[cfg(windows)]
const LIBRARIES: [&str; 3] = ["msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"];

/// The daemon's file, kept open for the start that follows, and its libraries,
/// for as long as the daemon runs. One that is held past `limit` is a sharing
/// violation: `ends::no_daemon` has a code for an error with a number.
#[cfg(windows)]
fn keep_the_daemon(
    daemon: &std::path::Path,
    limit: std::time::Duration,
) -> std::io::Result<(roomler_no_wait::Kept, roomler_no_wait::KeptOpen)> {
    use roomler_no_wait::{Deadline, Use, is_held, keep, keep_open};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    let until = Deadline::after(limit);
    let folder = daemon.parent().unwrap_or(daemon);
    keep(daemon, Use::Start, until)
        .and_then(|program| Ok((program, keep_open(folder, &LIBRARIES, until)?)))
        .map_err(|e| {
            if is_held(&e) {
                std::io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION as i32)
            } else {
                e
            }
        })
}

/// A daemon that was started, and its libraries, open in this process until it
/// has ended.
#[cfg(windows)]
struct Started {
    daemon: std::process::Child,
    _libraries: roomler_no_wait::KeptOpen,
}

#[cfg(windows)]
impl ends::Seam for Launcher {
    type Daemon = Started;

    fn spawn(&mut self) -> std::io::Result<Started> {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut command = Command::new(&self.daemon);
        command
            .args(&self.args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (program, libraries) = keep_the_daemon(&self.daemon, asks_for(&self.args))?;
        let daemon = with_no_error_dialog(|| command.spawn());
        drop(program);
        let daemon = daemon?;
        if let Some(job) = self.job {
            // A daemon that is already gone refuses this, and `wait` answers for it.
            // SAFETY: both handles are valid and owned here for the whole call.
            unsafe {
                windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                    job,
                    daemon.as_raw_handle(),
                );
            }
        }
        Ok(Started {
            daemon,
            _libraries: libraries,
        })
    }

    fn wait(&mut self, mut started: Started) -> i32 {
        match started.daemon.wait() {
            Ok(status) => status.code().unwrap_or(1),
            Err(_) => 1,
        }
    }

    fn wait_within(&mut self, mut started: Started, bound: std::time::Duration) -> Option<i32> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let millis = u32::try_from(bound.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the child's own handle, open until `started` is dropped.
        let ended = unsafe { WaitForSingleObject(started.daemon.as_raw_handle(), millis) };
        if ended == WAIT_OBJECT_0 {
            return Some(self.wait(started));
        }
        // Told to end, and not waited for.
        let _ = started.daemon.kill();
        None
    }

    fn session_ending(&self) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
        // SAFETY: a plain value parameter; the call has no preconditions.
        unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
    }

    fn sleep(&mut self, wait: std::time::Duration) {
        std::thread::sleep(wait);
    }

    fn now(&self) -> std::time::Duration {
        self.clock.elapsed()
    }
}

/// Run `start` with Windows' own error dialogs off on this thread, so a file that
/// is no program fails the start at once. Otherwise Windows can answer it with
/// "Unsupported 16-Bit Application", and the start waits until somebody closes
/// that. msiexec and Task Scheduler start the launcher with the dialogs off for
/// the whole process; Explorer (the Start menu entry) does not.
///
/// The thread's mode, because a child inherits the process's (measured): the
/// daemon, and all it starts, keep the one they had. So a DLL the daemon cannot
/// load is still reported in the daemon's own mode, after the start.
#[cfg(windows)]
fn with_no_error_dialog<T>(start: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SetThreadErrorMode,
    };
    let mut before = 0;
    // SAFETY: a plain value, and a valid pointer for the call. A refusal leaves
    // the mode as it was, and only the dialog can come back.
    let set = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut before) } != 0;
    let started = start();
    if set {
        // SAFETY: the mode this thread had; null asks for no old value.
        unsafe { SetThreadErrorMode(before, std::ptr::null_mut()) };
    }
    started
}

/// A job that kills its member when the last handle to it closes, which is this
/// process going, and whose member's children stay out of it. `None` when Windows
/// refuses: the daemon then runs outside it, and only a hard stop is weaker. The
/// handle stays open for the life of the process, on purpose.
#[cfg(windows)]
fn kill_on_close_job() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    // SAFETY: null attributes and name ask for an unnamed job with default
    // security; `info` is a valid, fully zeroed struct of the size passed.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        // BREAKAWAY_OK as well: `companion_spawn` asks by name, and a job with
        // only the silent flag is not one it has been measured against.
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
            | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        (set != 0).then_some(job)
    }
}

/// The lowest shutdown level an application may take, below the daemon's
/// default, so a logoff reaches the daemon first.
#[cfg(windows)]
fn shut_down_after_the_daemon() {
    use windows_sys::Win32::System::Threading::SetProcessShutdownParameters;
    // Not bound by windows-sys on this line.
    const SHUTDOWN_NORETRY: u32 = 1;
    // SAFETY: plain value parameters; a refusal only leaves the default order.
    unsafe {
        SetProcessShutdownParameters(0x100, SHUTDOWN_NORETRY);
    }
}

#[cfg(test)]
mod tests {
    //! FR-150 P2 — the launcher's loop over a scripted host: the ends, the
    //! backoff and its reset, a failed start, an ending session, and which runs
    //! are supervised at all.

    use super::ends::{self, End, Seam};
    use std::ffi::OsStr;
    use std::io;
    use std::time::Duration;

    const SEC: Duration = Duration::from_secs(1);

    /// One start: a daemon that runs for the given time and ends with the given
    /// code, or a start that fails, with the OS error when there is one.
    type Start = Result<(i32, Duration), Option<i32>>;

    /// A scripted host. Each start takes the next entry of `starts`. The session
    /// is ending once `ending_from` starts have been tried, or once the launcher
    /// has slept `ending_after_sleeps` times.
    struct Script {
        starts: Vec<Start>,
        tried: usize,
        ending_from: Option<usize>,
        ending_after_sleeps: Option<usize>,
        clock: Duration,
        slept: Vec<Duration>,
        /// The bounds it was asked to wait within.
        bounds: Vec<Duration>,
    }

    impl Script {
        fn new(starts: Vec<Start>) -> Self {
            Self {
                starts,
                tried: 0,
                ending_from: None,
                ending_after_sleeps: None,
                clock: Duration::ZERO,
                slept: Vec::new(),
                bounds: Vec::new(),
            }
        }

        fn ending_from(mut self, tried: usize) -> Self {
            self.ending_from = Some(tried);
            self
        }

        fn ending_after_sleeps(mut self, sleeps: usize) -> Self {
            self.ending_after_sleeps = Some(sleeps);
            self
        }

        /// Daemons that ran, failed starts not counted.
        fn ran(&self) -> usize {
            self.starts[..self.tried].iter().flatten().count()
        }
    }

    impl Seam for Script {
        type Daemon = (i32, Duration);

        fn spawn(&mut self) -> io::Result<(i32, Duration)> {
            let start = *self
                .starts
                .get(self.tried)
                .unwrap_or_else(|| panic!("start {} was not in the script", self.tried + 1));
            self.tried += 1;
            start.map_err(failed)
        }

        fn wait(&mut self, (code, ran): (i32, Duration)) -> i32 {
            self.clock += ran;
            code
        }

        fn wait_within(&mut self, daemon: (i32, Duration), bound: Duration) -> Option<i32> {
            self.bounds.push(bound);
            if daemon.1 > bound {
                self.clock += bound;
                return None;
            }
            Some(self.wait(daemon))
        }

        fn session_ending(&self) -> bool {
            self.ending_from.is_some_and(|n| self.tried >= n)
                || self
                    .ending_after_sleeps
                    .is_some_and(|n| self.slept.len() >= n)
        }

        fn sleep(&mut self, wait: Duration) {
            self.clock += wait;
            self.slept.push(wait);
        }

        fn now(&self) -> Duration {
            self.clock
        }
    }

    /// The error of a start that failed, with the OS error `number` or without.
    fn failed(number: Option<i32>) -> io::Error {
        number.map_or_else(
            || io::Error::other("no number"),
            io::Error::from_raw_os_error,
        )
    }

    fn crash() -> Start {
        Ok((1, SEC))
    }

    fn stop() -> Start {
        Ok((ends::CLEAN_EXIT, SEC))
    }

    #[test]
    fn every_deliberate_end_leaves_with_its_code() {
        for (code, word) in [
            (0, "clean-exit"),
            (7, "agent-deleted"),
            (8, "already-running"),
            (9, "restart-requested"),
            (78, "no-enrollment"),
            (75, "install-in-flight"),
        ] {
            assert_eq!(ends::end_of(code, false), End::Leave(word));
            let mut host = Script::new(vec![Ok((code, SEC))]);
            assert_eq!(ends::supervise(&mut host), code);
            assert_eq!(host.ran(), 1, "{word}");
            assert!(host.slept.is_empty(), "{word}: {:?}", host.slept);
        }
    }

    #[test]
    fn a_stall_a_panic_and_an_exception_are_crashes() {
        // 1: an error; 2: the watchdog's stall; 101: a panic; an access
        // violation; a console close; the session teardown 0x40010004 while the
        // session is not ending.
        for code in [
            1,
            2,
            101,
            0xC000_0005_u32 as i32,
            0xC000_013A_u32 as i32,
            0x4001_0004,
        ] {
            assert_eq!(ends::end_of(code, false), End::Restart, "{code:#x}");
        }
    }

    #[test]
    fn a_crash_is_started_again_after_the_service_supervisors_backoff() {
        let mut starts = vec![crash(); 7];
        starts.push(stop());
        let mut host = Script::new(starts);
        assert_eq!(ends::supervise(&mut host), 0);
        assert_eq!(host.ran(), 8);
        assert_eq!(host.slept, [2, 4, 8, 16, 32, 60, 60].map(|s| s * SEC));
    }

    #[test]
    fn the_backoff_is_the_service_supervisors() {
        assert_eq!(ends::backoff(0), Duration::ZERO);
        let waits: Vec<u64> = (1..=8).map(|n| ends::backoff(n).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(ends::backoff(u32::MAX), ends::BACKOFF_CAP);
        assert_eq!(ends::BACKOFF_INITIAL, 2 * SEC);
        assert_eq!(ends::BACKOFF_CAP, 60 * SEC);
    }

    #[test]
    fn a_run_of_five_minutes_starts_the_backoff_again() {
        // Three quick crashes climb to 8 s; a run of exactly five minutes that
        // then crashes starts again at 2 s.
        let mut host = Script::new(vec![
            crash(),
            crash(),
            crash(),
            Ok((1, ends::HEALTHY_RUN)),
            stop(),
        ]);
        assert_eq!(ends::supervise(&mut host), 0);
        assert_eq!(host.slept, [2, 4, 8, 2].map(|s| s * SEC));

        // A second short of it does not.
        let mut host = Script::new(vec![
            crash(),
            crash(),
            crash(),
            Ok((1, ends::HEALTHY_RUN - SEC)),
            stop(),
        ]);
        assert_eq!(ends::supervise(&mut host), 0);
        assert_eq!(host.slept, [2, 4, 8, 16].map(|s| s * SEC));
    }

    #[test]
    fn a_start_that_fails_is_tried_again() {
        // The file held at sign-in (an EDR's scan): two failed starts, then the
        // daemon runs and is stopped.
        let mut host = Script::new(vec![Err(Some(32)), Err(None), stop()]);
        assert_eq!(ends::supervise(&mut host), 0);
        assert_eq!(host.ran(), 1);
        assert_eq!(host.slept, [2, 4].map(|s| s * SEC));
    }

    /// #5098 — "127, then the number", in the decimal that msiexec's log and
    /// `LastTaskResult` show; the plain 127 without a number that fits. Written
    /// out, because the docs and installer-smoke name the values.
    #[test]
    fn a_start_that_failed_leaves_with_the_os_error_after_127() {
        for (number, code) in [
            (Some(2), 127_000_002),
            (Some(5), 127_000_005),
            (Some(216), 127_000_216),
            // A software restriction policy's refusal.
            (Some(1260), 127_001_260),
            (Some(65_535), 127_065_535),
            (Some(999_999), 127_999_999),
            (Some(1_000_000), 127),
            // An HRESULT, 0x800704EC.
            (Some(0x8007_04EC_u32 as i32), 127),
            (Some(i32::MAX), 127),
            (Some(0), 127),
            (None, 127),
        ] {
            assert_eq!(ends::no_daemon(&failed(number)), code, "{number:?}");
            // Under every exception code, and never a success.
            assert!((1..0x4000_0000).contains(&code), "{code}");
            // A verb is tried once, and leaves with it.
            let mut host = Script::new(vec![Err(number)]);
            assert_eq!(
                ends::launch(&["enable-system-context"], None, &mut host),
                code
            );
            assert_eq!(host.tried, 1);
            assert!(host.slept.is_empty());
        }
    }

    #[test]
    fn an_ending_session_leaves() {
        // A daemon that ends while the session ends: whatever its code, the
        // launcher leaves with it and starts nothing.
        let mut host = Script::new(vec![crash()]).ending_from(1);
        assert_eq!(ends::supervise(&mut host), 1);
        assert_eq!(host.tried, 1);
        assert!(host.slept.is_empty());
        assert_eq!(ends::end_of(1, true), End::Leave("session-ending"));
        assert_eq!(ends::end_of(0, true), End::Leave("session-ending"));

        // A session that ends while the launcher waits to start again after a
        // stall: no start into it, and the last daemon's code.
        let mut host = Script::new(vec![Ok((2, SEC)), crash()]).ending_after_sleeps(1);
        assert_eq!(ends::supervise(&mut host), 2);
        assert_eq!(host.tried, 1);
        assert_eq!(host.slept, [2 * SEC]);

        // The same after a failed start: the launcher's own code for it, with
        // the error of the last start that failed (#5098).
        let mut host = Script::new(vec![crash(), Err(Some(5)), crash()]).ending_after_sleeps(2);
        assert_eq!(ends::supervise(&mut host), 127_000_005);
        assert_eq!(host.tried, 2);
        let mut host =
            Script::new(vec![Err(Some(5)), Err(Some(2)), crash()]).ending_after_sleeps(2);
        assert_eq!(ends::supervise(&mut host), 127_000_002);
        let mut host = Script::new(vec![Err(Some(5)), Err(None), crash()]).ending_after_sleeps(2);
        assert_eq!(ends::supervise(&mut host), ends::NO_DAEMON);

        // Ending before the first start: nothing is started, so no error either.
        let mut host = Script::new(vec![]).ending_from(0);
        assert_eq!(ends::supervise(&mut host), ends::NO_DAEMON);
        assert_eq!(host.tried, 0);
    }

    /// The launcher supervises exactly `run --supervisor task`, compared by
    /// equality: the launcher check's `--version`, the start task's `service
    /// start`, and every near miss are waited for once, as before P2.
    #[test]
    fn only_the_daemons_run_is_supervised() {
        let script = || Script::new(vec![crash(), stop()]);

        let mut host = script();
        assert_eq!(
            ends::launch(&["run", "--supervisor", "task"], None, &mut host),
            0
        );
        assert_eq!(host.ran(), 2);

        let once: [&[&str]; 9] = [
            &["--version"],
            &["service", "start"],
            &["run"],
            &["run", "--supervisor"],
            &["run", "--supervisor", "tasks"],
            &["run", "--supervisor", "scm"],
            &["run", "--supervisor", "task", "--encoder", "software"],
            &["RUN", "--supervisor", "task"],
            &[],
        ];
        for args in once {
            let mut host = script();
            assert_eq!(ends::launch(args, None, &mut host), 1, "{args:?}");
            assert_eq!(host.ran(), 1, "{args:?}");
            assert!(host.slept.is_empty(), "{args:?}");
            assert!(host.bounds.is_empty(), "{args:?} has no bound");
        }

        // A verb whose start fails leaves at once with the launcher's code.
        let mut host = Script::new(vec![Err(None)]);
        assert_eq!(
            ends::launch(&["--version"], None, &mut host),
            ends::NO_DAEMON
        );
        assert_eq!(host.tried, 1);
    }

    /// #5330 — the MSI's last step is waited for no longer than its bound, and then
    /// the answer is 0. Its own answer counts when it gives one, and it is the one
    /// verb with a bound.
    #[test]
    fn the_old_folder_step_is_waited_for_no_longer_than_its_bound() {
        let bound = ends::OLD_FOLDER_BOUND;
        for (code, ran, answer) in [
            (0, SEC, 0),
            (1, SEC, 1),
            (3, bound, 3),
            (1, bound + SEC, 0),
            (0, 24 * 3600 * SEC, 0),
        ] {
            let mut host = Script::new(vec![Ok((code, ran))]);
            assert_eq!(
                ends::launch(&["clean-old-folder"], None, &mut host),
                answer,
                "{code} after {ran:?}"
            );
            assert_eq!((host.tried, &host.bounds), (1, &vec![bound]));
            assert_eq!(host.clock, ran.min(bound));
        }
        let mut host = Script::new(vec![Err(Some(5))]);
        assert_eq!(
            ends::launch(&["clean-old-folder"], None, &mut host),
            127_000_005
        );
        let others: [&[&str]; 5] = [
            &["Clean-Old-Folder"],
            &["clean-old-folder", "--now"],
            &["clean-old-folders"],
            &["cleanup-legacy-install", "--target-flavour", "perUser"],
            &["service", "install"],
        ];
        for args in others {
            let mut host = Script::new(vec![Ok((1, 24 * 3600 * SEC))]);
            assert_eq!(ends::launch(args, None, &mut host), 1, "{args:?}");
            assert!(host.bounds.is_empty(), "{args:?}");
        }
    }

    /// The Windows side: a program that runs on is left at the bound, and ended.
    #[cfg(windows)]
    #[test]
    fn a_program_that_runs_on_is_left_at_the_bound() {
        let system = std::env::var_os("SystemRoot").expect("a Windows folder");
        let mut launcher = super::Launcher {
            daemon: std::path::Path::new(&system).join(r"System32\PING.EXE"),
            args: ["-n", "60", "127.0.0.1"].map(Into::into).into(),
            job: None,
            clock: std::time::Instant::now(),
        };
        let runs_on = launcher.spawn().expect("started");
        let pid = runs_on.daemon.id();
        assert_eq!(launcher.wait_within(runs_on, SEC), None);
        assert!(launcher.now() < 20 * SEC, "{:?}", launcher.now());
        let gone = || {
            let list = std::process::Command::new("tasklist")
                .args(["/NH", "/FI", &format!("PID eq {pid}")])
                .output()
                .expect("asked");
            !String::from_utf8_lossy(&list.stdout).contains("PING.EXE")
        };
        let until = std::time::Instant::now() + 20 * SEC;
        while !gone() {
            assert!(std::time::Instant::now() < until, "{pid} was not ended");
            std::thread::sleep(SEC);
        }

        launcher.args = ["-n", "1", "127.0.0.1"].map(Into::into).into();
        let ends_itself = launcher.spawn().expect("started");
        assert_eq!(launcher.wait_within(ends_itself, 30 * SEC), Some(0));
    }

    /// FR-150 D4 — `ROOMLERDW_SUPERVISE=0` waits once; any other value, and
    /// none, keeps the loop.
    #[test]
    fn the_switch_waits_once() {
        let run = ["run", "--supervisor", "task"];
        let mut host = Script::new(vec![crash(), stop()]);
        assert_eq!(ends::launch(&run, Some(OsStr::new("0")), &mut host), 1);
        assert_eq!(host.ran(), 1);

        for value in [None, Some("1"), Some(""), Some("false"), Some("00")] {
            let mut host = Script::new(vec![crash(), stop()]);
            assert_eq!(
                ends::launch(&run, value.map(OsStr::new), &mut host),
                0,
                "{value:?}"
            );
            assert_eq!(host.ran(), 2, "{value:?}");
        }
        assert_eq!(ends::SUPERVISE_ENV, "ROOMLERDW_SUPERVISE");
    }

    /// Our program never waits for another program that has a file open: a start
    /// asks for the daemon's file, and has failed then with the code of a sharing
    /// violation. One that is let go of in time is started, and its file is
    /// nobody's while it runs. The daemon is a copy of this test program here.
    #[cfg(windows)]
    #[test]
    fn a_daemon_in_use_is_not_waited_for() {
        use roomler_no_wait::test_support::{Holder, Kind, within};

        let dir = std::env::temp_dir().join(format!("roomlerdw-in-use-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = dir.join("daemon.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &daemon).unwrap();
        let launch = |daemon: std::path::PathBuf| {
            within(super::ASKS_FOR + 20 * SEC, move || {
                let args = vec!["--list".into()];
                let mut launcher = super::Launcher {
                    daemon,
                    args: args.clone(),
                    job: None,
                    clock: std::time::Instant::now(),
                };
                ends::launch(&args, None, &mut launcher)
            })
        };
        for kind in Kind::STOP_A_READ {
            let holder = Holder::of(&daemon, kind);
            let code = launch(daemon.clone());
            drop(holder);
            assert_eq!(code, Some(127_000_032), "{kind:?}");
        }
        let gone = Holder::of(&daemon, Kind::Batch).lets_go(SEC);
        assert_eq!(launch(daemon.clone()), Some(0));
        gone.join().unwrap();
        let missing = dir.join("missing.exe");
        assert_eq!(launch(missing), Some(127_000_002));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The daemon of the test below: it runs for as long as there is a file
    /// `wait` beside it, and says with `runs` that it does.
    #[cfg(windows)]
    #[test]
    fn runs_until_it_is_told_to_end() {
        let me = std::env::current_exe().unwrap();
        let wait = me.with_file_name("wait");
        let end = std::time::Instant::now() + 60 * SEC;
        while wait.exists() && std::time::Instant::now() < end {
            std::fs::write(me.with_file_name("runs"), "").unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The libraries beside the daemon are asked for as its own file is, by the
    /// same deadline, and are nobody's for as long as it runs.
    #[cfg(windows)]
    #[test]
    fn a_library_in_use_is_not_waited_for() {
        use roomler_no_wait::test_support::{Holder, Kind, within};

        let dir = std::env::temp_dir().join(format!("roomlerdw-library-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = dir.join("daemon.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &daemon).unwrap();
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        for library in super::LIBRARIES {
            std::fs::copy(system.join("System32").join(library), dir.join(library)).unwrap();
        }
        let launch = |args: &[&str]| {
            let args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            let daemon = daemon.clone();
            within(super::ASKS_FOR + 60 * SEC, move || {
                let mut launcher = super::Launcher {
                    daemon,
                    args: args.clone(),
                    job: None,
                    clock: std::time::Instant::now(),
                };
                let began = std::time::Instant::now();
                (ends::launch(&args, None, &mut launcher), began.elapsed())
            })
        };
        for library in super::LIBRARIES {
            for kind in Kind::STOP_A_READ {
                let holder = Holder::of(&dir.join(library), kind);
                let (code, after) = launch(&["--list"]).expect("it waits");
                drop(holder);
                assert_eq!(code, 127_000_032, "{library} {kind:?}");
                assert!(after < super::ASKS_FOR + 2 * SEC, "{library} {after:?}");
            }
        }
        let gone = Holder::of(&dir.join(super::LIBRARIES[0]), Kind::Batch).lets_go(SEC);
        assert_eq!(launch(&["--list"]).expect("it waits").0, 0);
        gone.join().unwrap();

        std::fs::write(dir.join("wait"), "").unwrap();
        let taken = |library: &str| Holder::with(&dir.join(library), Kind::Batch, 0x80, 7).is_ok();
        std::thread::scope(|scope| {
            let run = scope.spawn(|| launch(&["--exact", "tests::runs_until_it_is_told_to_end"]));
            let end = std::time::Instant::now() + 30 * SEC;
            while !dir.join("runs").exists() && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            let runs = dir.join("runs").exists();
            let theirs = super::LIBRARIES.map(taken);
            std::fs::remove_file(dir.join("wait")).unwrap();
            assert!(runs, "the daemon never ran");
            assert_eq!(theirs, [false; 3], "while it runs");
            assert_eq!(run.join().unwrap().expect("it waits").0, 0);
        });
        for library in super::LIBRARIES {
            drop(Holder::of(&dir.join(library), Kind::Batch));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    fn words(line: &str) -> Vec<std::ffi::OsString> {
        line.split_whitespace().map(Into::into).collect()
    }

    /// Which of the packages' steps ask longer, in the words that each runs the
    /// launcher with. A step that is added is on one of these lists; no other start
    /// asks longer.
    #[cfg(windows)]
    #[test]
    fn some_steps_ask_longer_in_the_packages_words() {
        let steps = |package: &'static str| {
            let value = |of: &'static str, name: &str| of.split(name).nth(1)?.split('\'').next();
            let undo = value(package, "<Property Id='RoomlerSystemContextUndo' Value='");
            let all: Vec<(&str, &str)> = package
                .split("<CustomAction")
                .skip(1)
                .filter_map(|action| action.split("/>").next())
                .filter(|action| value(action, " FileKey='") == Some("roomlerdw_exe"))
                .filter_map(|it| Some((value(it, " Id='")?, value(it, " ExeCommand='")?)))
                .map(|(id, line)| match line {
                    "[RoomlerSystemContextUndo]" => (id, undo.expect("it has a value")),
                    line => (id, line),
                })
                .collect();
            let longer = |step: &&(&str, &str)| super::asks_for(&words(step.1)) != super::ASKS_FOR;
            let (longer, others): (Vec<_>, Vec<_>) = all.iter().partition(longer);
            [longer, others].map(|steps| steps.iter().map(|(id, _)| *id).collect::<Vec<_>>())
        };
        assert_eq!(
            steps(include_str!("../../roomlerd/wix-perMachine/main.wxs")),
            [
                vec![
                    "RegisterService",
                    "UnregisterService",
                    "StopServiceForUpgrade",
                    "RestartServiceOnRollback",
                    "EnableSystemContext",
                    "RollbackSystemContext",
                    "DisableSystemContext",
                    "KeepSystemContext",
                ],
                vec!["CleanupLegacyPerUser"],
            ]
        );
        assert_eq!(
            steps(include_str!("../../roomlerd/wix/main.wxs")),
            [
                vec!["RegisterAutostart", "StopOldDaemon"],
                vec![
                    "UnregisterAutostart",
                    "StopDaemon",
                    "CleanupLegacyPerMachine",
                    "CleanOldFolder"
                ],
            ]
        );

        for line in super::ASK_LONGER {
            assert_eq!(super::asks_for(&words(line)), super::THEY_ASK_FOR, "{line}");
            for near in [format!("{line} --verbose"), line.to_uppercase()] {
                assert_eq!(super::asks_for(&words(&near)), super::ASKS_FOR, "{near}");
            }
        }
        for line in [
            "run --supervisor task",
            "--version",
            "service start",
            "service stop --as-service",
            "service stop --for-upgrade --as-service",
            "restart-service",
            "restart-service --timeout-secs 6",
            "",
        ] {
            assert_eq!(super::asks_for(&words(line)), super::ASKS_FOR, "{line}");
        }
    }

    /// A file that is held longer than any other start asks for it: each of those
    /// steps runs once it is let go of, and every other start has ended before.
    #[cfg(windows)]
    #[test]
    fn those_steps_run_once_the_file_is_let_go() {
        use roomler_no_wait::test_support::{Holder, Kind, within};

        let dir = std::env::temp_dir().join(format!("roomlerdw-longer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = dir.join("daemon.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &daemon).unwrap();
        let gone = Holder::of(&daemon, Kind::Batch).lets_go(super::ASKS_FOR + 2 * SEC);
        let start = |line: &'static str| {
            let daemon = daemon.clone();
            within(super::THEY_ASK_FOR, move || {
                let args = words(line);
                let mut launcher = super::Launcher {
                    daemon,
                    args: args.clone(),
                    job: None,
                    clock: std::time::Instant::now(),
                };
                ends::launch(&args, None, &mut launcher)
            })
        };
        let others = ["service start", "service stop", "run --supervisor scm"];
        std::thread::scope(|scope| {
            for line in super::ASK_LONGER {
                scope.spawn(move || {
                    // The test program's own answers: to words that name no test of
                    // it, and to an option it does not know.
                    let code = start(line);
                    assert!(matches!(code, Some(0 | 101)), "{line}: {code:?}");
                });
            }
            for line in others {
                scope.spawn(move || assert_eq!(start(line), Some(127_000_032), "{line}"));
            }
        });
        gone.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One limit is for the program and its libraries together, however long it is:
    /// here 4 s.
    #[cfg(windows)]
    #[test]
    fn one_limit_is_for_the_program_and_its_libraries() {
        use roomler_no_wait::test_support::{Holder, Kind, within};

        let dir = std::env::temp_dir().join(format!("roomlerdw-once-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = dir.join("daemon.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &daemon).unwrap();
        let library = dir.join(super::LIBRARIES[2]);
        std::fs::write(&library, "").unwrap();
        let held = Holder::of(&library, Kind::Batch);
        let gone = Holder::of(&daemon, Kind::Batch).lets_go(3 * SEC);
        let ended = within(30 * SEC, move || {
            let began = std::time::Instant::now();
            let refused = super::keep_the_daemon(&daemon, 4 * SEC).err();
            (refused.and_then(|e| e.raw_os_error()), began.elapsed())
        });
        gone.join().unwrap();
        drop(held);
        let (refused, after) = ended.expect("it waits");
        assert_eq!(refused, Some(32));
        assert!(after >= 4 * SEC && after < 6 * SEC, "{after:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What is kept is what both packages put there.
    #[cfg(windows)]
    #[test]
    fn the_libraries_are_those_of_both_packages() {
        for package in [
            include_str!("../../roomlerd/wix/main.wxs"),
            include_str!("../../roomlerd/wix-perMachine/main.wxs"),
        ] {
            let packed: Vec<&str> = package
                .split("<File Id='crt_")
                .skip(1)
                .filter_map(|file| file.split("Name='").nth(1)?.split('\'').next())
                .collect();
            assert_eq!(packed, super::LIBRARIES);
        }
    }
}
