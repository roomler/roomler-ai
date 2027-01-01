// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5310 — one PowerShell that undoes something of a Windows router: how long it may
//! take, what ends it, and who waits for it.
//!
//! A start undid what an earlier run's router had left before it went online, and it
//! waited for as long as Windows took. On a busy PC that was 89 s, and a PowerShell
//! that never ended would have kept the device offline for good. So:
//!
//! - **It has a bound** ([`BOUND`]) and ends with the daemon ([`powershell`]): at the
//!   bound, as a stop begins, and by the kernel where the daemon is gone. A late one
//!   would take out what the next router has made: the names are the same.
//! - **A setup waits for it** ([`Way`]), and nobody else does. No route is offered
//!   until the way is clear, and the runtime asks again as soon as it is.
//! - **A try that was ended says nothing.** Its request may still be with Windows'
//!   own service, so the way stays blocked until a later try has ended by itself.

use std::sync::{Mutex, MutexGuard};

/// The longest a PowerShell that undoes something of a router is waited for. Unloaded
/// it takes 2 to 9 s. The longest read of a PowerShell of ours on a PC under full load
/// is 158.68 s, and that one ended with the load (#3291).
#[cfg(windows)]
pub(super) const BOUND: std::time::Duration = std::time::Duration::from_secs(3 * 60);

/// Whether a router may be set up beside what is still to be undone.
pub(super) struct Way {
    now: Mutex<Now>,
    changed: tokio::sync::Notify,
}

#[derive(Clone, Copy, Default)]
struct Now {
    /// One of our PowerShells undoes something at this moment.
    at_work: bool,
    /// What an earlier run's router left is still to be undone, and no try of that has
    /// ended by itself yet. No router of this run is set up before one has.
    an_earlier_runs: bool,
    /// The last try had not ended at its bound.
    unanswered: bool,
}

impl Now {
    fn is_blocked(self) -> bool {
        self.at_work || self.an_earlier_runs || self.unanswered
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Way {
    pub(super) const fn new() -> Self {
        Self {
            now: Mutex::new(Now {
                at_work: false,
                an_earlier_runs: false,
                unanswered: false,
            }),
            changed: tokio::sync::Notify::const_new(),
        }
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A start has found what an earlier run's router left.
    pub(super) fn blocked_by_an_earlier_run(&self) {
        self.now().an_earlier_runs = true;
    }

    /// Whether that is still so: it is the next start's then, and no stop, exit or
    /// router of this run touches it.
    pub(super) fn is_an_earlier_runs(&self) -> bool {
        self.now().an_earlier_runs
    }

    pub(super) fn is_blocked(&self) -> bool {
        self.now().is_blocked()
    }

    /// A try begins, unless one is at work. It is over as the answer is dropped.
    pub(super) fn at_work(&self) -> Option<AtWork<'_>> {
        let was = std::mem::replace(&mut self.now().at_work, true);
        (!was).then(|| AtWork(self))
    }

    /// A try ended by itself, or there was nothing to try: nothing of ours is late now.
    pub(super) fn ended_by_itself(&self) {
        {
            let mut now = self.now();
            now.an_earlier_runs = false;
            now.unanswered = false;
        }
        self.changed.notify_waiters();
    }

    /// A try had not ended at its bound.
    pub(super) fn unanswered(&self) {
        self.now().unanswered = true;
    }

    /// Ends as soon as a router may be set up.
    pub(super) async fn clear(&self) {
        loop {
            // Listening before the look, so a change between the two is heard.
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            if !self.is_blocked() {
                return;
            }
            changed.await;
        }
    }

    #[cfg(all(test, windows))]
    pub(super) fn reset(&self) {
        *self.now() = Now::default();
        self.changed.notify_waiters();
    }
}

/// A try at work ([`Way::at_work`]).
pub(super) struct AtWork<'a>(&'a Way);

impl Drop for AtWork<'_> {
    fn drop(&mut self) {
        self.0.now().at_work = false;
        self.0.changed.notify_waiters();
    }
}

#[cfg(windows)]
pub(super) use run::{Ended, powershell};
#[cfg(all(test, windows))]
pub(super) use run::{bound_of_the_tests, ended_with, job_of};

#[cfg(windows)]
mod run {
    use std::io;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::process::{Child, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// How soon a stop is seen.
    const LOOKS_EVERY: Duration = Duration::from_millis(100);
    /// How long one that was ended is waited for: it is gone in milliseconds, but for
    /// one that hangs in the kernel.
    const GONE_WITHIN: Duration = Duration::from_secs(5);

    /// How a PowerShell of ours ended.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(in super::super) enum Ended {
        /// By itself, with this exit code.
        ByItself(Option<i32>),
        /// It had not ended at its bound, and was ended.
        AtItsBound,
        /// It was ended because the daemon stops.
        WithTheDaemon,
    }

    /// `script` in a PowerShell with no window, for `bound` at most, and never longer
    /// than `stopping` says that the daemon goes on. An error where it was not started.
    ///
    /// It is in a job that ends with this process, so none outlives a daemon that is
    /// killed: what it had to undo is in the ledger, for the next start.
    pub(in super::super) fn powershell(
        script: &str,
        bound: Duration,
        stopping: impl Fn() -> bool,
    ) -> io::Result<Ended> {
        #[cfg(test)]
        let bound = tests_bound().unwrap_or(bound);
        if stopping() {
            return Ok(Ended::WithTheDaemon);
        }
        let mut cmd = crate::start::system_command("powershell");
        cmd.args(["-NoProfile", "-Command", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Never this machine's own router from a test.
        #[cfg(test)]
        {
            match crate::start::STAND_IN.try_with(Clone::clone) {
                Ok(stand_in) => stand_ins(stand_in, cmd, bound, stopping),
                Err(_) => Err(io::Error::other("this test has no stand-in for it")),
            }
        }
        #[cfg(not(test))]
        {
            let child = crate::start::spawn_kept(&mut cmd)?;
            Running::new(child).ended(bound, stopping)
        }
    }

    /// A child, and the job that ends it with this process.
    struct Running {
        child: Child,
        job: Option<OwnedHandle>,
    }

    impl Running {
        fn new(child: Child) -> Self {
            let job = a_job_with(&child)
                .inspect_err(|e| {
                    tracing::debug!(%e, "overlay: a PowerShell of ours would outlive the daemon");
                })
                .ok();
            Self { child, job }
        }

        fn ended(mut self, bound: Duration, stopping: impl Fn() -> bool) -> io::Result<Ended> {
            let looks = |wait: Duration| {
                if wait_for(&self.child, wait) {
                    self.child.try_wait()
                } else {
                    Ok(None)
                }
            };
            let how = by_then(bound, stopping, looks)?;
            if !matches!(how, Ended::ByItself(_)) {
                self.end();
            }
            Ok(how)
        }

        fn end(&mut self) {
            // SAFETY: a live job handle of ours.
            let ended = self
                .job
                .as_ref()
                .is_some_and(|job| unsafe { TerminateJobObject(job.as_raw_handle(), 1) } != 0);
            if !ended {
                let _ = self.child.kill();
            }
            wait_for(&self.child, GONE_WITHIN);
        }
    }

    /// `looks` waits for an end for as long as it is told, and says what it saw.
    fn by_then(
        bound: Duration,
        stopping: impl Fn() -> bool,
        mut looks: impl FnMut(Duration) -> io::Result<Option<ExitStatus>>,
    ) -> io::Result<Ended> {
        let from = Instant::now();
        loop {
            let left = bound.saturating_sub(from.elapsed());
            if let Some(status) = looks(left.min(LOOKS_EVERY))? {
                return Ok(Ended::ByItself(status.code()));
            }
            if stopping() {
                return Ok(Ended::WithTheDaemon);
            }
            if from.elapsed() >= bound {
                return Ok(Ended::AtItsBound);
            }
        }
    }

    /// Whether `child` ended within `wait`.
    fn wait_for(child: &Child, wait: Duration) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the child's own handle, live while `child` is.
        unsafe { WaitForSingleObject(child.as_raw_handle(), ms) == WAIT_OBJECT_0 }
    }

    /// A new job with `child` in it, which ends all of it as its last handle closes. No
    /// other process has that handle: it is not inherited.
    fn a_job_with(child: &Child) -> io::Result<OwnedHandle> {
        // SAFETY: an unnamed job with default security; the handle is owned at once.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(job)
        };
        // SAFETY: all-zero is that structure with no limit set.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: two live handles, and a structure of the class that is set, which
        // outlives the call.
        let ok = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
                && AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle() as HANDLE)
                    != 0
        };
        ok.then_some(job).ok_or_else(io::Error::last_os_error)
    }

    /// The tests' [`super::BOUND`], for one test at a time (`owed_tests::alone`).
    #[cfg(test)]
    static TESTS_BOUND: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);

    #[cfg(test)]
    fn tests_bound() -> Option<Duration> {
        *TESTS_BOUND.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(in super::super) fn bound_of_the_tests(bound: Option<Duration>) {
        *TESTS_BOUND.lock().unwrap_or_else(|e| e.into_inner()) = bound;
    }

    /// The test's stand-in in the PowerShell's place, on a thread of its own: it can be
    /// slow, or never answer, and is left behind then as a killed program is.
    #[cfg(test)]
    fn stand_ins(
        stand_in: crate::start::StandIn,
        cmd: std::process::Command,
        bound: Duration,
        stopping: impl Fn() -> bool,
    ) -> io::Result<Ended> {
        use std::sync::mpsc::RecvTimeoutError;
        let (says, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = says.send(stand_in(&cmd));
        });
        by_then(bound, stopping, |wait| match said.recv_timeout(wait) {
            Ok(answer) => answer.map(|out| Some(out.status)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => panic!("the stand-in did not answer"),
        })
    }

    /// The job that `child` is put in.
    #[cfg(test)]
    pub(in super::super) fn job_of(child: &Child) -> OwnedHandle {
        a_job_with(child).expect("a job")
    }

    /// `child`, as [`powershell`] waits for its own.
    #[cfg(test)]
    pub(in super::super) fn ended_with(
        child: Child,
        bound: Duration,
        stopping: impl Fn() -> bool,
    ) -> io::Result<Ended> {
        Running::new(child).ended(bound, stopping)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A setup waits for a try at work, for one that was ended at its bound, and for the
    /// first try that ends by itself of what an earlier run left.
    #[test]
    fn the_way_is_clear_only_where_no_late_powershell_can_come() {
        let way = Way::new();
        assert!(!way.is_blocked());
        way.blocked_by_an_earlier_run();
        assert!(way.is_blocked() && way.is_an_earlier_runs());
        for _ in 0..2 {
            let at_work = way.at_work().expect("none is at work");
            assert!(way.at_work().is_none(), "one at a time");
            way.unanswered();
            drop(at_work);
            assert!(way.is_blocked(), "it may still come");
            assert!(way.is_an_earlier_runs(), "and it is the next start's still");
        }
        let at_work = way.at_work();
        way.ended_by_itself();
        assert!(way.is_blocked(), "not before it is over");
        drop(at_work);
        assert!(!way.is_blocked() && !way.is_an_earlier_runs());

        way.unanswered();
        assert!(way.is_blocked() && !way.is_an_earlier_runs());
        way.ended_by_itself();
        assert!(!way.is_blocked());
    }

    #[tokio::test]
    async fn whoever_waits_for_the_way_hears_that_it_is_clear() {
        static WAY: Way = Way::new();
        WAY.clear().await;
        WAY.blocked_by_an_earlier_run();
        let waits = tokio::spawn(WAY.clear());
        // One that was ended at its bound wakes nobody.
        let at_work = WAY.at_work();
        WAY.unanswered();
        drop(at_work);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waits.is_finished());
        let at_work = WAY.at_work();
        WAY.ended_by_itself();
        drop(at_work);
        let heard = tokio::time::timeout(Duration::from_secs(10), waits).await;
        heard.expect("nobody was told").unwrap();
    }

    #[cfg(windows)]
    mod a_program {
        use super::super::*;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        /// One that takes `s` seconds.
        fn takes(s: u32) -> std::process::Child {
            Command::new(roomler_no_wait::windows_tool("ping.exe"))
                .args(["-n", &(s + 1).to_string(), "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("it starts")
        }

        fn runs(pid: u32) -> bool {
            use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
            use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
            };
            // SAFETY: a plain open; the handle is owned at once and waited on for 0 ms.
            unsafe {
                let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
                !process.is_null() && {
                    let process = OwnedHandle::from_raw_handle(process);
                    WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT
                }
            }
        }

        const LONG: Duration = Duration::from_secs(60);

        #[test]
        fn that_ends_is_waited_for() {
            let how = ended_with(takes(1), LONG, || false).unwrap();
            assert_eq!(how, Ended::ByItself(Some(0)));
        }

        #[test]
        fn that_does_not_end_is_ended_at_its_bound_and_with_the_daemon() {
            let from = Instant::now();
            for (bound, stops, how) in [
                (Duration::from_millis(300), false, Ended::AtItsBound),
                (LONG, true, Ended::WithTheDaemon),
            ] {
                let child = takes(300);
                let pid = child.id();
                assert!(runs(pid), "the control: it is at work");
                assert_eq!(ended_with(child, bound, || stops).unwrap(), how);
                assert!(!runs(pid), "{how:?}, and it is still at work");
            }
            assert!(from.elapsed() < Duration::from_secs(20), "nobody waited");
        }

        /// The daemon is killed: the kernel closes the job's last handle, which is all
        /// that is done here.
        #[test]
        fn ends_with_a_daemon_that_is_killed() {
            let child = takes(300);
            let (pid, job) = (child.id(), job_of(&child));
            drop(child);
            assert!(runs(pid), "the control: it is at work");
            drop(job);
            let from = Instant::now();
            while runs(pid) {
                assert!(from.elapsed() < Duration::from_secs(10), "it lives on");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
