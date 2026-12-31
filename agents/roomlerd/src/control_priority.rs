// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-171 step 4 (#3473) — on Windows the daemon's control part runs above Normal
//! priority where the device's config says so (`control_priority`). It ships off.
//!
//! Windows always runs the ready thread of the highest priority, so eight busy
//! programs one step above a daemon can keep it from starting for as long as they
//! last, and leave a running one the few milliseconds Windows gives a starved
//! thread every four seconds. There are two parts, because no single one is enough:
//!
//! | When | What is raised | Why that much and no more |
//! |---|---|---|
//! | the start of a worker, until its control connection stands, 120 s at most | the whole process, by its priority class. The service sets it on the new process, where that runs as SYSTEM: a worker that runs as the signed-in person reads another config | the start waits for threads that do not exist yet (config reads, the name lookup, the probes). A new thread is born at its class's own priority and has to run once before it could raise itself, so raising threads alone left most starts under a load at Above Normal unfinished |
//! | after it, while the runtime is late, and for a minute after | the main thread and the runtime's workers, by thread priority | they hold the control connection and wake everything else. The same threads carry the mesh, and raised all the time they were not shown to leave an ordinary program on two processors alone while a fast copy was sent. Beside programs at Normal the runtime is not late, so nothing is raised there |
//!
//! No child is raised: a child inherits a priority CLASS only where that is Idle or
//! Below Normal, and a thread's own priority never.
//!
//! In a process at Below Normal, as a per-user install's scheduled task starts it,
//! `above` comes out level with ordinary programs, not over them.

/// How far above ordinary programs the control part runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    /// Beside every ordinary program, as before the key: the default.
    #[default]
    Normal,
    /// Level with a program at Above Normal.
    Above,
    /// Level with a program at High during the start, over it afterwards.
    High,
}

impl Level {
    pub const ALL: [Level; 3] = [Level::Normal, Level::Above, Level::High];

    pub fn word(self) -> &'static str {
        match self {
            Level::Normal => "normal",
            Level::Above => "above",
            Level::High => "high",
        }
    }

    /// The device's word as this build reads it. One that names no level is Normal.
    pub fn of(word: Option<&str>) -> Self {
        let word = word.map(str::trim).unwrap_or_default();
        Self::ALL
            .into_iter()
            .find(|l| l.word().eq_ignore_ascii_case(word))
            .unwrap_or_default()
    }
}

/// How long a start may stay raised: a device whose server does not answer is no
/// reason to keep a whole process above the person's programs.
pub const START_AT_MOST: std::time::Duration = std::time::Duration::from_secs(120);

/// Ends the raised start once `connected` says that the server is reached, or after
/// `at_most`.
pub async fn end_of_the_start(
    connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    at_most: std::time::Duration,
) {
    let reached = async {
        while !connected.load(std::sync::atomic::Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    };
    start_over(match tokio::time::timeout(at_most, reached).await {
        Ok(()) => "the server is reached",
        Err(_) => "the server is not reached in time",
    });
}

pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::Level;
    use std::cell::OnceCell;
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};
    use std::sync::{Mutex, MutexGuard};
    use std::thread::Thread;
    use std::time::{Duration, Instant};
    use tokio::runtime::Handle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentThread, GetCurrentThreadId,
        GetPriorityClass, HIGH_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, OpenThread, SetPriorityClass,
        SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
        THREAD_PRIORITY_TIME_CRITICAL, THREAD_SET_LIMITED_INFORMATION,
    };

    /// In a process at Normal: 8, 10 and 15. A program at Above Normal has 10, one at
    /// High 13, and there is no 13 for a thread of a Normal process.
    fn of_thread(level: Level) -> i32 {
        match level {
            Level::Normal => THREAD_PRIORITY_NORMAL,
            Level::Above => THREAD_PRIORITY_HIGHEST,
            Level::High => THREAD_PRIORITY_TIME_CRITICAL,
        }
    }

    fn of_class(level: Level) -> u32 {
        match level {
            Level::Normal => NORMAL_PRIORITY_CLASS,
            Level::Above => ABOVE_NORMAL_PRIORITY_CLASS,
            Level::High => HIGH_PRIORITY_CLASS,
        }
    }

    /// When the watch asks, and what it calls late.
    #[derive(Clone, Copy)]
    pub(super) struct Pace {
        /// From one answer to the next question.
        pub every: Duration,
        /// A question with no answer for this long: the runtime is late. Beside eight
        /// busy programs at Normal on four processors the longest was 0.34 s, beside
        /// eight at Above Normal 4.6 s. The nearest limit it guards is the 15 s that
        /// one send on the control connection may take.
        pub late: Duration,
        /// How long the runtime has to be in time before its threads go back.
        pub hold: Duration,
    }

    const PACE: Pace = Pace {
        every: Duration::from_secs(1),
        late: Duration::from_secs(2),
        hold: Duration::from_secs(60),
    };

    struct ControlPart {
        /// The main thread and each runtime worker that lives.
        threads: Vec<isize>,
        level: Level,
        /// The service started this process at a raised class, and it still is.
        starting: bool,
        /// The runtime was late at this moment, or the start ended there: the threads
        /// stand at `level`.
        raised: Option<Instant>,
        /// The thread that asks the runtime. There is none before a level is set.
        watch: Option<Thread>,
    }

    impl ControlPart {
        fn put(&self) {
            // At the start the class does it, for these threads as for all.
            let to = of_thread(if self.starting || self.raised.is_none() {
                Level::Normal
            } else {
                self.level
            });
            for thread in &self.threads {
                // SAFETY: each handle is open until its thread takes it out of the list,
                // and that needs the lock this value is behind.
                unsafe { SetThreadPriority(*thread as HANDLE, to) };
            }
        }

        fn end_the_start(&mut self) {
            self.starting = false;
            // The hello and what follows it are still to come.
            self.raised = (self.level != Level::Normal).then(Instant::now);
            self.put();
            // SAFETY: the pseudo-handle of this process.
            unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) };
        }
    }

    static PART: Mutex<ControlPart> = Mutex::new(ControlPart {
        threads: Vec::new(),
        level: Level::Normal,
        starting: false,
        raised: None,
        watch: None,
    });

    fn part() -> MutexGuard<'static, ControlPart> {
        PART.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One thread's place in the list, given up as the thread ends.
    struct Here(isize);

    impl Drop for Here {
        fn drop(&mut self) {
            part().threads.retain(|h| *h != self.0);
            // SAFETY: opened by `this_thread`, and nobody else has it any more.
            unsafe { CloseHandle(self.0 as HANDLE) };
        }
    }

    thread_local! { static HERE: OnceCell<Option<Here>> = const { OnceCell::new() }; }

    /// The calling thread is one of the control part. The main thread says so as the
    /// process begins, a runtime worker each time it goes idle (only the first counts):
    /// the runtime's blocking pool never comes by there.
    pub fn this_thread() {
        let _ = HERE.try_with(|here| {
            here.get_or_init(|| {
                // SAFETY: the calling thread's own id; `Here` closes the handle.
                let thread =
                    unsafe { OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, GetCurrentThreadId()) };
                if thread.is_null() {
                    return None;
                }
                let mut part = part();
                part.threads.push(thread as isize);
                if !part.starting && part.raised.is_some() {
                    // SAFETY: the handle just opened.
                    unsafe { SetThreadPriority(thread, of_thread(part.level)) };
                }
                Some(Here(thread as isize))
            });
        });
    }

    /// Whether the service started this process above Normal, asked once after the first
    /// [`set`]. With no level set the class is somebody else's doing, and stays.
    pub fn starts_raised() -> bool {
        let mut part = part();
        // SAFETY: the pseudo-handle of this process.
        let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
        part.starting = part.level != Level::Normal
            && matches!(class, ABOVE_NORMAL_PRIORITY_CLASS | HIGH_PRIORITY_CLASS);
        part.starting
    }

    /// The device's word, read at the start and at each change of its config, on the
    /// runtime. The first one above Normal starts the watch over that runtime.
    pub fn set(level: Level) {
        set_at(level, PACE);
    }

    pub(super) fn set_at(level: Level, pace: Pace) {
        let mut part = part();
        let was = std::mem::replace(&mut part.level, level);
        if level == was {
            return;
        }
        if level == Level::Normal {
            part.raised = None;
        }
        if part.starting && level == Level::Normal {
            part.end_the_start();
        } else {
            part.put();
        }
        if let Some(watch) = &part.watch {
            watch.unpark();
        } else if level != Level::Normal
            && let Ok(runtime) = Handle::try_current()
        {
            let watch = std::thread::Builder::new()
                .name("roomlerd-control-watch".into())
                .spawn(move || watch(&runtime, pace));
            match watch {
                Ok(watch) => part.watch = Some(watch.thread().clone()),
                Err(e) => tracing::warn!(error = %e, "control priority (FR-171): no watch"),
            }
        }
        tracing::info!(
            level = level.word(),
            was = was.word(),
            starting = part.starting,
            "control priority (FR-171)"
        );
    }

    /// Asks the runtime again and again, and raises its threads while the answer is late.
    /// It stands at the level itself: it has to see the time that the runtime does not get.
    fn watch(runtime: &Handle, pace: Pace) {
        let mut own = Level::Normal;
        loop {
            let level = part().level;
            if level != own {
                own = level;
                // SAFETY: the pseudo-handle of the calling thread.
                unsafe { SetThreadPriority(GetCurrentThread(), of_thread(level)) };
            }
            if level == Level::Normal {
                std::thread::park();
                continue;
            }
            let asked = Instant::now();
            let (answer, answered) = sync_channel(1);
            runtime.spawn(async move {
                let _ = answer.send(());
            });
            let mut late = false;
            loop {
                match answered.recv_timeout(pace.late) {
                    Ok(()) => break,
                    // The runtime is shut down.
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {
                        late = true;
                        let mut part = part();
                        let news = part.raised.replace(Instant::now()).is_none();
                        if part.level == Level::Normal {
                            part.raised = None;
                        } else if news {
                            part.put();
                        }
                    }
                }
            }
            let mut part = part();
            if late {
                tracing::info!(
                    late_ms = asked.elapsed().as_millis() as u64,
                    level = part.level.word(),
                    "control priority (FR-171): the runtime was late, its threads are raised"
                );
            } else if part.raised.is_some_and(|at| at.elapsed() >= pace.hold) {
                part.raised = None;
                part.put();
                tracing::info!("control priority (FR-171): in time again, the threads go back");
            }
            drop(part);
            std::thread::park_timeout(pace.every);
        }
    }

    /// The control connection stands, or took too long: the process goes back to Normal,
    /// and its control part follows once it is in time there.
    pub fn start_over(why: &str) {
        let mut part = part();
        if part.starting {
            part.end_the_start();
            tracing::info!(
                why,
                level = part.level.word(),
                "control priority (FR-171): the start is over, the process is back at Normal"
            );
        }
    }

    /// The service's own supervisor thread, which starts the workers.
    pub fn of_the_service(level: Level) {
        // SAFETY: the pseudo-handle of the calling thread.
        unsafe { SetThreadPriority(GetCurrentThread(), of_thread(level)) };
    }

    /// A worker the service just started: its whole process, until it calls
    /// [`start_over`]. Answers whether it was raised.
    ///
    /// # Safety
    /// `process` is an open handle of that process, with the right to set its class.
    pub unsafe fn of_a_new_worker(process: HANDLE, level: Level) -> bool {
        if level == Level::Normal {
            return false;
        }
        // SAFETY: the caller's promise.
        let raised = unsafe { SetPriorityClass(process, of_class(level)) } != 0;
        tracing::info!(
            level = level.word(),
            raised,
            "supervisor: the new worker starts above Normal (FR-171)"
        );
        raised
    }

    /// A worker that [`of_a_new_worker`] raised and that should be back at Normal by
    /// itself: one that hangs in its start is not, nor is one of a version that does
    /// not know the key, as after a rollback.
    ///
    /// # Safety
    /// As for [`of_a_new_worker`].
    pub unsafe fn of_a_worker_past_its_start(process: HANDLE) {
        // SAFETY: the caller's promise.
        let class = unsafe { GetPriorityClass(process) };
        if matches!(class, ABOVE_NORMAL_PRIORITY_CLASS | HIGH_PRIORITY_CLASS) {
            // SAFETY: the same.
            unsafe { SetPriorityClass(process, NORMAL_PRIORITY_CLASS) };
            tracing::warn!(
                "supervisor: the worker did not end its raised start; it is back at Normal (FR-171)"
            );
        }
    }

    #[cfg(test)]
    pub(super) fn threads_known() -> usize {
        part().threads.len()
    }

    #[cfg(test)]
    pub(super) fn starting() -> bool {
        part().starting
    }

    #[cfg(test)]
    pub(super) fn watched() -> bool {
        part().watch.is_some()
    }
}

/// The scheduler of Linux and of macOS gives every ready thread its share, so there is
/// nothing to raise: the key is stored there and does nothing.
#[cfg(not(windows))]
mod imp {
    use super::Level;
    pub fn this_thread() {}
    pub fn starts_raised() -> bool {
        false
    }
    pub fn set(_: Level) {}
    pub fn start_over(_: &str) {}
}

#[cfg(test)]
#[path = "control_priority_cells.rs"]
mod cells;
