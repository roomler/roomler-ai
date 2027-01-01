// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5362 — the process that started this watcher, and the wait for its end.
//!
//! The updater starts the installer, then the watcher, and only then does its own
//! process leave. An installer that ends at once (another install runs, a person
//! declined it) is over while that process still runs. A per-user daemon holds its
//! stop event until its process ends, so the relaunch found the daemon that was
//! about to leave, took it for the one that stays, and the device was offline until
//! the next sign-in. A start made then is lost as well: the task drops it while the
//! old daemon runs (`IgnoreNew`). So after a per-user install that did not go
//! through, the relaunch looks for a daemon only once the starter has ended.
//!
//! | Who starts the watcher | What it does then |
//! |---|---|
//! | the daemon, for an update | leaves |
//! | the daemon, for the crash-loop rollback | leaves, and may never have had its stop event |
//! | the `self-update` command | leaves; a daemon beside it stays, and is found |
//!
//! The starter is a process number and the time that process was created. Windows
//! gives the number of a process that has ended to a new one, which can be the next
//! daemon, and that one is never waited for.

#[cfg(any(target_os = "windows", test))]
use std::time::Duration;

/// What a daemon may take to leave, by the bounds of its own steps: a viewer that
/// does not answer (5 s), a control socket that takes no write (15 s), the other
/// organisations' loops (2 s, `runtime_exit::OTHER_LOOPS_BUDGET`), the clean-stop
/// mark (2 s), the runtime (3 s, `runtime_exit::SHUTDOWN_BUDGET`), the DNS purge (5 s).
/// Several viewers that do not answer can take it past that, 5 s each, and so can the
/// renewal after a refused token: up to 20 s, in which it does not hear the order. A
/// connection attempt hears it (#5369).
#[cfg(any(target_os = "windows", test))]
pub(super) const ENDS_WITHIN: Duration = Duration::from_secs(32);

/// How long the watcher waits for it in all. A daemon that hangs as it leaves is
/// ended by its own watchdogs before that: about 100 s for its loop, and as long for
/// its runtime behind it (`watchdog`). Under `updater::STARTUP_UPDATE_COOLDOWN`, so
/// that a daemon which its launcher starts again meanwhile finds a record written
/// lately, and does not begin the same update at once (`super::failed_lately`).
#[cfg(any(target_os = "windows", test))]
pub(super) const WAITED_FOR: Duration = Duration::from_secs(240);
#[cfg(any(target_os = "windows", test))]
const _: () = assert!(WAITED_FOR.as_secs() < crate::updater::STARTUP_UPDATE_COOLDOWN.as_secs());

/// The process that starts a watcher, as it hands itself over (`--starter-pid`,
/// `--starter-created`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Starter {
    pub pid: u32,
    /// In 100 ns units since 1601, as `GetProcessTimes` gives it.
    pub created: u64,
}

#[cfg(target_os = "windows")]
pub(super) use on_windows::Held;
#[cfg(target_os = "windows")]
pub(crate) use on_windows::hand_over;
#[cfg(target_os = "windows")]
pub(super) use on_windows::times;

#[cfg(target_os = "windows")]
mod on_windows {
    use super::Starter;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    /// Tell the watcher that `cmd` starts which process this is.
    pub(crate) fn hand_over(cmd: &mut std::process::Command) {
        let Some(me) = Starter::this_process() else {
            tracing::warn!("this process has no start time to give the post-install watcher");
            return;
        };
        cmd.arg("--starter-pid")
            .arg(me.pid.to_string())
            .arg("--starter-created")
            .arg(me.created.to_string());
    }

    impl Starter {
        pub(super) fn this_process() -> Option<Self> {
            // SAFETY: a pseudo-handle of this process, which nothing closes.
            let created = created(unsafe { GetCurrentProcess() })?;
            let pid = std::process::id();
            Some(Self { pid, created })
        }

        /// The process itself, while it can be told from another one with its number.
        /// `None` where it has ended: no process has the number, or one that was
        /// created at another time. One that cannot be opened counts as ended too.
        pub(in super::super) fn open(self) -> Option<Held> {
            const READ: u32 = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
            // SAFETY: a plain open; what it gives is owned below.
            let handle = unsafe { OpenProcess(READ, 0, self.pid) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: a handle just opened, which nobody else has.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            (created(handle.as_raw_handle()) == Some(self.created)).then_some(Held(handle))
        }
    }

    /// The starter, open: no other process gets its number while it is.
    #[derive(Debug)]
    pub(in super::super) struct Held(OwnedHandle);

    impl Held {
        /// Whether it has ended, now or within `budget`.
        pub(in super::super) fn ended(&self, budget: Duration) -> bool {
            let ms = u32::try_from(budget.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: a live handle opened with SYNCHRONIZE.
            unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) != WAIT_TIMEOUT }
        }
    }

    /// When the process behind `handle` was created.
    fn created(handle: HANDLE) -> Option<u64> {
        times(handle).map(|(created, _)| created)
    }

    /// That, and the processor time it has had since, with the kernel's for it: both in
    /// 100 ns units.
    pub(in super::super) fn times(handle: HANDLE) -> Option<(u64, u64)> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: a live handle with query rights; four valid out-params.
        let ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
        let of =
            |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        (ok != 0).then(|| (of(created), of(kernel) + of(user)))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A process that runs until its stdin is closed.
        fn a_process() -> (std::process::Child, Starter) {
            let child = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
                .args(["/d", "/q", "/k"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start cmd");
            let created = created(child.as_raw_handle()).expect("its start time");
            let pid = child.id();
            (child, Starter { pid, created })
        }

        /// The wait goes to the end of the process and not past it, and one that has
        /// ended before the watcher looks has ended.
        #[test]
        fn a_starter_is_waited_for_until_it_ends() {
            let (mut child, starter) = a_process();
            let held = starter.open().expect("it runs");
            assert!(!held.ended(Duration::ZERO));
            assert!(!held.ended(Duration::from_millis(200)));
            drop(child.stdin.take());
            assert!(held.ended(Duration::from_secs(60)));
            // `child` has a handle of its own, so the number is still its.
            let again = starter.open().expect("still there to open");
            assert!(again.ended(Duration::ZERO));
            child.wait().expect("its end");
        }

        /// The number alone is not the starter: a process that has it now and was
        /// created at another time, the next daemon say, is not waited for.
        #[test]
        fn another_process_with_the_starters_number_is_not_waited_for() {
            let (mut child, now) = a_process();
            let before = Starter {
                created: now.created - 1,
                ..now
            };
            assert!(before.open().is_none(), "took {now:?} for {before:?}");
            assert!(now.open().is_some());
            drop(child.stdin.take());
            child.wait().expect("its end");
            // A number no process can have.
            let nobody = Starter {
                pid: 0x7FFF_FFFC,
                ..now
            };
            assert!(nobody.open().is_none());
        }

        /// What is handed over names this process, by both.
        #[test]
        fn a_process_hands_itself_over() {
            let mut cmd = std::process::Command::new("roomlerd-watch.exe");
            hand_over(&mut cmd);
            let me = Starter::this_process().expect("this process");
            let (pid, created) = (me.pid.to_string(), me.created.to_string());
            let args: Vec<_> = cmd.get_args().collect();
            assert_eq!(args, ["--starter-pid", &pid, "--starter-created", &created]);
            assert!(me.open().is_some_and(|me| !me.ended(Duration::ZERO)));
        }
    }
}
