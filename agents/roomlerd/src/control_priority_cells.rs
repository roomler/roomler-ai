// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-171 step 4 (#3473) — what the control part's priority does to a process.
//!
//! The list of threads and the priority class belong to the whole process, so each
//! Windows cell runs in a copy of this test program, started at the class it names.
//! That is also why no cell takes its own class for granted: a hosted runner starts
//! everything Below Normal, and a child inherits that.

use super::Level;

#[test]
fn three_words_name_a_level_and_every_other_is_normal() {
    for level in Level::ALL {
        assert_eq!(Level::of(Some(level.word())), level);
        assert_eq!(
            Level::of(Some(&format!(" {} ", level.word().to_uppercase()))),
            level
        );
    }
    for other in [None, Some(""), Some("realtime"), Some("1"), Some("on")] {
        assert_eq!(Level::of(other), Level::Normal, "{other:?}");
    }
}

#[cfg(windows)]
mod windows {
    use super::super::*;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED, GetCurrentProcess,
        GetCurrentThread, GetPriorityClass, GetThreadPriority, HIGH_PRIORITY_CLASS,
        NORMAL_PRIORITY_CLASS,
    };

    const COPY: &str = "CONTROL_PRIORITY_COPY";
    const WORKERS: usize = 3;
    /// What `GetThreadPriority` says of a thread at each level.
    const NORMAL: i32 = 0;
    const HIGHEST: i32 = 2;
    const TIME_CRITICAL: i32 = 15;

    /// Runs `body` in a copy of this program, started at `class`.
    fn in_a_copy(test: &str, class: u32, body: impl FnOnce()) {
        if std::env::var_os(COPY).is_some() {
            return body();
        }
        let (_, module) = module_path!().split_once("::").expect("a module path");
        let out = Command::new(std::env::current_exe().unwrap())
            .arg(format!("{module}::{test}"))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(COPY, "1")
            .creation_flags(class)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "the copy: {said}"
        );
    }

    fn own_thread() -> i32 {
        // SAFETY: the pseudo-handle of the calling thread.
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    fn own_class() -> u32 {
        // SAFETY: the pseudo-handle of this process.
        unsafe { GetPriorityClass(GetCurrentProcess()) }
    }

    fn class_of(child: &Child) -> u32 {
        // SAFETY: the child's own handle, open as long as `child` is.
        unsafe { GetPriorityClass(child.as_raw_handle()) }
    }

    /// A program that has not run a step yet, and never will.
    fn suspended() -> Child {
        Command::new(std::env::current_exe().unwrap())
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// The class a child has that the calling thread starts.
    fn class_of_a_child() -> u32 {
        let mut child = suspended();
        let class = class_of(&child);
        child.kill().unwrap();
        child.wait().unwrap();
        class
    }

    /// A runtime as `main` builds it, each of its workers known.
    fn runtime() -> tokio::runtime::Runtime {
        let before = threads_known();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(WORKERS)
            .enable_all()
            .on_thread_park(this_thread)
            .build()
            .unwrap();
        let since = Instant::now();
        while threads_known() < before + WORKERS {
            assert!(since.elapsed() < Duration::from_secs(60), "no idle worker");
            std::thread::sleep(Duration::from_millis(5));
        }
        rt
    }

    /// What stands where: the calling thread, a runtime worker, a thread of the blocking
    /// pool, a thread of nobody's, and a child that a worker starts.
    fn seen(rt: &tokio::runtime::Runtime) -> ([i32; 4], u32) {
        let worker = rt.spawn(async { (own_thread(), class_of_a_child()) });
        let (worker, child) = rt.block_on(worker).unwrap();
        let pool = rt.block_on(rt.spawn_blocking(own_thread)).unwrap();
        let other = std::thread::spawn(own_thread).join().unwrap();
        ([own_thread(), worker, pool, other], child)
    }

    /// Asks often, and calls nothing late that a slow test machine does by itself.
    const PATIENT: Pace = Pace {
        every: Duration::from_millis(50),
        late: Duration::from_secs(5),
        hold: Duration::from_secs(5),
    };
    /// Calls a runtime late soon.
    const QUICK: Pace = Pace {
        every: Duration::from_millis(50),
        late: Duration::from_millis(500),
        hold: Duration::from_secs(5),
    };

    fn until(what: &str, mut seen: impl FnMut() -> bool) {
        let since = Instant::now();
        while !seen() {
            assert!(since.elapsed() < Duration::from_secs(60), "never: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Holds every worker, as a load holds them, until it stands above Normal, and says
    /// where each stood then.
    fn held_until_raised(rt: &tokio::runtime::Runtime) -> Vec<i32> {
        let held: Vec<_> = (0..WORKERS)
            .map(|_| {
                rt.spawn(async {
                    until("a raised worker", || own_thread() != NORMAL);
                    own_thread()
                })
            })
            .collect();
        held.into_iter()
            .map(|worker| rt.block_on(worker).unwrap())
            .collect()
    }

    #[test]
    fn as_shipped_nothing_is_raised_and_nobody_watches() {
        in_a_copy(
            "as_shipped_nothing_is_raised_and_nobody_watches",
            NORMAL_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let _on = rt.enter();
                set(Level::of(None));
                assert!(!starts_raised() && !watched());
                assert_eq!(seen(&rt), ([NORMAL; 4], NORMAL_PRIORITY_CLASS));
                assert_eq!(own_class(), NORMAL_PRIORITY_CLASS);
            },
        );
    }

    #[test]
    fn a_runtime_in_time_is_not_raised_whatever_the_key_says() {
        in_a_copy(
            "a_runtime_in_time_is_not_raised_whatever_the_key_says",
            NORMAL_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let _on = rt.enter();
                for level in [Level::Above, Level::High] {
                    set_at(level, PATIENT);
                    assert!(watched());
                    std::thread::sleep(Duration::from_secs(1));
                    assert_eq!(seen(&rt), ([NORMAL; 4], NORMAL_PRIORITY_CLASS), "{level:?}");
                }
            },
        );
    }

    #[test]
    fn a_late_runtime_is_raised_alone_and_goes_back() {
        in_a_copy(
            "a_late_runtime_is_raised_alone_and_goes_back",
            NORMAL_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let _on = rt.enter();
                for (level, to) in [(Level::Above, HIGHEST), (Level::High, TIME_CRITICAL)] {
                    set_at(level, QUICK);
                    assert_eq!(held_until_raised(&rt), [to; WORKERS], "{level:?}");
                    // Its own threads and no other, and no child.
                    let stand = ([to, to, NORMAL, NORMAL], NORMAL_PRIORITY_CLASS);
                    assert_eq!(seen(&rt), stand, "{level:?}");
                    assert_eq!(own_class(), NORMAL_PRIORITY_CLASS);
                    until("the way back", || own_thread() == NORMAL);
                    assert_eq!(seen(&rt).0, [NORMAL; 4], "{level:?}");
                }
                // The key taken off while they stand raised: back at once.
                held_until_raised(&rt);
                set_at(Level::Normal, QUICK);
                assert_eq!(seen(&rt).0, [NORMAL; 4]);
            },
        );
    }

    #[test]
    fn a_worker_that_ended_is_forgotten_and_a_new_one_is_known() {
        in_a_copy(
            "a_worker_that_ended_is_forgotten_and_a_new_one_is_known",
            NORMAL_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let on = rt.enter();
                set_at(Level::Above, QUICK);
                held_until_raised(&rt);
                let later = runtime();
                assert_eq!(seen(&later).0, [HIGHEST, HIGHEST, NORMAL, NORMAL]);
                assert_eq!(threads_known(), 1 + 2 * WORKERS);
                drop(later);
                drop(on);
                drop(rt);
                // A handle that stayed could be another object's by now.
                assert_eq!(threads_known(), 1, "the main thread alone is left");
            },
        );
    }

    #[test]
    fn a_raised_start_ends_with_the_control_part_alone_raised() {
        in_a_copy(
            "a_raised_start_ends_with_the_control_part_alone_raised",
            ABOVE_NORMAL_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let _on = rt.enter();
                set_at(Level::Above, PATIENT);
                assert!(starts_raised());
                // The class carries every thread there is and will be, and no child.
                assert_eq!(seen(&rt), ([NORMAL; 4], NORMAL_PRIORITY_CLASS));
                assert_eq!(own_class(), ABOVE_NORMAL_PRIORITY_CLASS);
                let connected = Arc::new(AtomicBool::new(false));
                let end = rt.spawn(end_of_the_start(connected.clone(), START_AT_MOST));
                std::thread::sleep(Duration::from_millis(500));
                assert!(starting(), "nobody is connected yet");
                connected.store(true, std::sync::atomic::Ordering::Relaxed);
                rt.block_on(end).unwrap();
                assert!(!starting());
                assert_eq!(own_class(), NORMAL_PRIORITY_CLASS);
                let stand = [HIGHEST, HIGHEST, NORMAL, NORMAL];
                assert_eq!(seen(&rt), (stand, NORMAL_PRIORITY_CLASS));
                until("the way back", || own_thread() == NORMAL);
                assert_eq!(seen(&rt).0, [NORMAL; 4]);
            },
        );
    }

    #[test]
    fn a_server_that_never_answers_ends_the_raised_start_too() {
        in_a_copy(
            "a_server_that_never_answers_ends_the_raised_start_too",
            HIGH_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let _on = rt.enter();
                set_at(Level::High, PATIENT);
                assert!(starts_raised());
                rt.block_on(end_of_the_start(Arc::default(), Duration::from_millis(300)));
                assert!(!starting());
                assert_eq!(own_class(), NORMAL_PRIORITY_CLASS);
                until("the way back", || own_thread() == NORMAL);
            },
        );
    }

    #[test]
    fn the_key_taken_off_ends_a_raised_start_at_once() {
        in_a_copy(
            "the_key_taken_off_ends_a_raised_start_at_once",
            ABOVE_NORMAL_PRIORITY_CLASS,
            || {
                this_thread();
                let rt = runtime();
                let _on = rt.enter();
                set_at(Level::Above, PATIENT);
                assert!(starts_raised());
                set_at(Level::of(None), PATIENT);
                assert!(!starting());
                assert_eq!(own_class(), NORMAL_PRIORITY_CLASS);
                assert_eq!(own_thread(), NORMAL);
            },
        );
    }

    #[test]
    fn without_the_key_a_class_somebody_else_chose_stays() {
        in_a_copy(
            "without_the_key_a_class_somebody_else_chose_stays",
            HIGH_PRIORITY_CLASS,
            || {
                this_thread();
                set(Level::of(None));
                assert!(!starts_raised());
                start_over("nothing to end");
                assert_eq!(own_class(), HIGH_PRIORITY_CLASS);
            },
        );
    }

    #[test]
    fn the_service_starts_a_worker_at_the_levels_class() {
        let raised = [
            (Level::Above, ABOVE_NORMAL_PRIORITY_CLASS),
            (Level::High, HIGH_PRIORITY_CLASS),
        ];
        for level in Level::ALL {
            let mut worker = suspended();
            let as_born = class_of(&worker);
            // SAFETY: the child's own handle, open until `worker` is gone.
            let was_raised = unsafe { of_a_new_worker(worker.as_raw_handle(), level) };
            let class = class_of(&worker);
            // A worker that does not end its start itself.
            // SAFETY: the same handle.
            unsafe { of_a_worker_past_its_start(worker.as_raw_handle()) };
            let after = class_of(&worker);
            worker.kill().unwrap();
            worker.wait().unwrap();
            let to = raised.iter().find(|(l, _)| *l == level);
            assert_eq!(class, to.map_or(as_born, |(_, c)| *c), "{level:?}");
            assert_eq!(was_raised, to.is_some(), "{level:?}");
            let back = to.map_or(as_born, |_| NORMAL_PRIORITY_CLASS);
            assert_eq!(after, back, "{level:?}");
        }
    }
}
