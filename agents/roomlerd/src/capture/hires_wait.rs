// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R12, FR-167 #4996 — the capture stage's last wait before its tick, on
//! a high-resolution timer.
//!
//! The stage asks its capture at each tick of [`super::stage::FrameCadence`].
//! Its wait for the tick is a tokio sleep, and a tokio timer has a millisecond
//! wheel: a deadline is rounded up to the next millisecond, and the thread that
//! drives the wheel wakes from a park whose own grain on Windows is the
//! process's `timeBeginPeriod(1)`, which the daemon asks for once at its start
//! (rc.92, `win_timer.rs`; this module asks for none). That is up to about 2 ms
//! late, which is 29 % of a 144 fps period (6.94 ms) and a quarter of a 120 fps
//! one (FR-135 §6.11, "High-resolution timer on the capture stage").
//!
//! So where the stage paces the capture (the `one_clock` path, FR-167 D34,
//! which `high_refresh` stands on) the stage splits its wait in two:
//!
//! 1. The async wait, as today, with the stop and the pump's commands beside
//!    it, until [`FINE`] before the tick ([`split`]).
//! 2. This wait, for the rest, on the stage's own thread. It blocks only that
//!    thread (the stage runs its loop on a thread of its own with
//!    `Handle::block_on`), never a runtime worker, and for at most [`FINE`]
//!    plus the timer's own slack. A stop or a command that lands meanwhile is
//!    read at the top of the next pass, at most that much later.
//!
//! The timer, best first ([`Kind`]):
//!
//! | Kind | Where | What it is |
//! |---|---|---|
//! | `high_resolution` | Windows 10 1803 and later | a waitable timer made with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`, whose expiry does not wait for the system timer's tick |
//! | `standard` | an older Windows, or a refusal of the flag | a plain waitable timer, at the `timeBeginPeriod(1)` the process holds |
//! | `sleep` | off Windows, or no timer at all | `std::thread::sleep`: `nanosleep` on Linux and `mach_wait_until` on macOS already wake within tens of microseconds |
//!
//! Off `one_clock` the stage's wait is today's `sleep_until(tick)`, and
//! nothing here runs.

use std::time::{Duration, Instant};

/// How long before the tick the stage's async wait hands over to this one: the
/// tokio timer's grain and its driver's park, with room to spare.
pub const FINE: Duration = Duration::from_millis(2);

/// Which timer the stage's last wait runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    HighResolution,
    Standard,
    Sleep,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HighResolution => "high_resolution",
            Self::Standard => "standard",
            Self::Sleep => "sleep",
        }
    }
}

/// The two halves of a wait for `tick` that starts at `now`: until when the
/// async wait sleeps (`None`: not at all, the tick is within [`FINE`] or
/// past), and whether a fine wait follows it (`false`: the tick is now or
/// past).
pub fn split(tick: Instant, now: Instant) -> (Option<Instant>, bool) {
    if tick <= now {
        return (None, false);
    }
    let coarse = tick.checked_sub(FINE).filter(|&at| at > now);
    (coarse, true)
}

/// The stage's fine wait. Made on the stage's thread and kept for the stage's
/// life: one timer object, set again for each tick.
pub struct HiResWait {
    #[cfg(target_os = "windows")]
    timer: Option<win::Timer>,
    kind: Kind,
}

impl Default for HiResWait {
    fn default() -> Self {
        Self::new()
    }
}

impl HiResWait {
    /// The best timer this host gives ([`Kind`]).
    pub fn new() -> Self {
        let wait = Self::best();
        #[cfg(test)]
        ledger::note(|e| e.made += 1);
        wait
    }

    fn best() -> Self {
        #[cfg(target_os = "windows")]
        {
            if let Some(timer) = win::Timer::new(true) {
                return Self {
                    timer: Some(timer),
                    kind: Kind::HighResolution,
                };
            }
            if let Some(timer) = win::Timer::new(false) {
                return Self {
                    timer: Some(timer),
                    kind: Kind::Standard,
                };
            }
            Self {
                timer: None,
                kind: Kind::Sleep,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self { kind: Kind::Sleep }
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Wait on this thread until `deadline`, or return at once if it has
    /// passed. A timer that refuses to be set or waited on falls to a sleep for
    /// this wait and every one after it.
    pub fn wait_until(&mut self, deadline: Instant) {
        #[cfg(test)]
        let began = Instant::now();
        self.wait(deadline);
        #[cfg(test)]
        ledger::note(|e| {
            e.waits += 1;
            e.waited += began.elapsed();
        });
    }

    fn wait(&mut self, deadline: Instant) {
        let now = Instant::now();
        if deadline <= now {
            return;
        }
        let rest = deadline - now;
        #[cfg(target_os = "windows")]
        if let Some(timer) = self.timer.as_ref() {
            if timer.wait(rest) {
                // A waitable timer runs on the interrupt clock and `Instant` on
                // QPC: the two can disagree by microseconds. A wake that reads
                // a hair early on `Instant` would ask before the cadence's tick,
                // whose frame the cadence does not admit, so it yields out the
                // rest.
                while Instant::now() < deadline {
                    std::thread::yield_now();
                }
                return;
            }
            tracing::warn!(
                kind = self.kind.as_str(),
                "FR-135 R12: the capture stage's timer failed; its last wait sleeps from now on"
            );
            self.timer = None;
            self.kind = Kind::Sleep;
            // The rest of this wait, from where the failed one left it.
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep(deadline - now);
            }
            return;
        }
        std::thread::sleep(rest);
    }
}

/// FR-167 D34 (#5035's risk 2; #5040's review, m2) — what each thread's
/// timers did, for the cells: how many were made and dropped, the fine waits
/// and the time in them, and the thread's CPU time when its last timer
/// dropped. Keyed by the thread's name, so a cell reads its own stage
/// (`rc-cap-<label>`) while other cells run.
#[cfg(test)]
pub(crate) mod ledger {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Clone, Debug, Default)]
    pub(crate) struct Entry {
        pub(crate) made: u32,
        pub(crate) dropped: u32,
        pub(crate) waits: u32,
        pub(crate) waited: Duration,
        pub(crate) cpu_at_drop: Option<Duration>,
    }

    static BOOK: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

    /// This thread's entry, changed by `f`.
    pub(super) fn note(f: impl FnOnce(&mut Entry)) {
        let name = std::thread::current().name().unwrap_or("").to_string();
        let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        f(book
            .get_or_insert_with(HashMap::new)
            .entry(name)
            .or_default());
    }

    /// The entry of the thread named `thread`.
    pub(crate) fn of(thread: &str) -> Entry {
        let book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        book.as_ref()
            .and_then(|b| b.get(thread).cloned())
            .unwrap_or_default()
    }

    /// The CPU time this thread has used.
    pub(super) fn thread_cpu() -> Option<Duration> {
        #[cfg(unix)]
        {
            // SAFETY: a timespec is plain data, and all zeroes is a valid one.
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: a valid clock id and a timespec on the stack.
            let ok = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0;
            ok.then(|| Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::FILETIME;
            use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
            let zero = || FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut created, mut exited, mut kernel, mut user) = (zero(), zero(), zero(), zero());
            // SAFETY: the pseudo-handle of this thread and four FILETIMEs on the
            // stack.
            let ok = unsafe {
                GetThreadTimes(
                    GetCurrentThread(),
                    &mut created,
                    &mut exited,
                    &mut kernel,
                    &mut user,
                )
            } != 0;
            let units =
                |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
            ok.then(|| Duration::from_nanos((units(kernel) + units(user)) * 100))
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }
}

#[cfg(test)]
impl Drop for HiResWait {
    fn drop(&mut self) {
        let cpu = ledger::thread_cpu();
        ledger::note(|e| {
            e.dropped += 1;
            e.cpu_at_drop = cpu;
        });
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
        TIMER_ALL_ACCESS, WaitForSingleObject,
    };

    /// A waitable timer the stage's thread owns.
    pub struct Timer(HANDLE);

    // SAFETY: a waitable timer's handle may be used from any thread; the stage
    // makes, sets, waits on and closes it from its own thread only.
    unsafe impl Send for Timer {}

    impl Timer {
        /// `high_resolution`: ask for `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`,
        /// which a Windows older than 10 1803 refuses. `None` when the timer
        /// could not be made.
        pub fn new(high_resolution: bool) -> Option<Self> {
            let flags = if high_resolution {
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
            } else {
                0
            };
            // SAFETY: no attributes and no name (both may be null); the handle
            // is checked before use and closed on drop.
            let handle = unsafe {
                CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), flags, TIMER_ALL_ACCESS)
            };
            (!handle.is_null()).then_some(Self(handle))
        }

        /// Set the timer `rest` from now and wait for it. `false` when either
        /// call failed, and the caller then sleeps instead.
        pub fn wait(&self, rest: Duration) -> bool {
            // Relative due times are negative, in 100 ns units; at least one.
            let units = i64::try_from(rest.as_nanos() / 100)
                .unwrap_or(i64::MAX)
                .max(1);
            let due = -units;
            // SAFETY: a live handle we own, a due time on the stack, no period
            // and no completion routine.
            let set = unsafe { SetWaitableTimer(self.0, &due, 0, None, std::ptr::null(), 0) };
            if set == 0 {
                return false;
            }
            // SAFETY: the same live handle; the timer was set above, so the
            // wait ends at its due time.
            unsafe { WaitForSingleObject(self.0, INFINITE) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateWaitableTimerExW and is
            // closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_tick_more_than_fine_away_waits_in_two_halves() {
        let now = Instant::now();
        let tick = now + 7 * MS;
        assert_eq!(split(tick, now), (Some(tick - FINE), true));
    }

    #[test]
    fn a_tick_within_fine_waits_only_on_the_timer() {
        let now = Instant::now();
        assert_eq!(split(now + MS, now), (None, true));
        assert_eq!(split(now + FINE, now), (None, true));
    }

    #[test]
    fn a_tick_that_passed_waits_for_nothing() {
        let now = Instant::now();
        assert_eq!(split(now, now), (None, false));
        assert_eq!(split(now, now + MS), (None, false));
    }

    #[test]
    fn a_deadline_that_passed_returns_at_once() {
        let mut wait = HiResWait::new();
        let before = Instant::now();
        wait.wait_until(before - MS);
        assert!(before.elapsed() < 50 * MS);
    }

    /// The wait never ends before its deadline, and on a quiet host not long
    /// after it. The upper bound is loose: a CI runner is not a quiet host.
    #[test]
    fn the_wait_ends_at_its_deadline_not_before() {
        let mut wait = HiResWait::new();
        for _ in 0..5 {
            let deadline = Instant::now() + FINE;
            wait.wait_until(deadline);
            let now = Instant::now();
            assert!(now >= deadline, "{:?} early", deadline - now);
            assert!(now - deadline < 100 * MS, "{:?} late", now - deadline);
        }
    }

    #[test]
    fn windows_gives_a_timer_and_every_other_os_sleeps() {
        let kind = HiResWait::new().kind();
        if cfg!(target_os = "windows") {
            assert_ne!(
                kind,
                Kind::Sleep,
                "a waitable timer on every supported Windows"
            );
        } else {
            assert_eq!(kind, Kind::Sleep);
        }
        assert_eq!(Kind::HighResolution.as_str(), "high_resolution");
    }
}
