// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2718 — how the daemon lets its tokio runtime go: with a budget.
//!
//! Dropping a runtime waits for every `spawn_blocking` task to RETURN, and
//! nothing a shutdown does can make some of them return. On Windows, tokio
//! reads a child's stdout and stderr through its blocking pool
//! (`tokio::process`'s `ChildStdio` is a `Blocking` file), so a Fleet RPC
//! command that leaves a process holding its output pipe keeps a `ReadFile`
//! in flight until that process exits. The worker's drop then waited on it:
//!
//! - under a service stop (every exec-driven update), until the service host
//!   terminated it at the end of its 8 s budget (NEO16, 0.4.177 → 0.4.178:
//!   teardown done in 6 ms, then 8 s of silence);
//! - under its own restart, with no host budget behind it, until the
//!   watchdog's shutdown-stall guard forced `exit(2)` (NEO16, 0.4.178: 71.6 s
//!   offline, and a supervisor backoff for the "failure").
//!
//! [`shut_down`] waits for at most a budget and then leaves what is still
//! blocked behind; the process exit that follows ends it. By then the
//! graceful teardown has run (the clean-stop mark is on disk), and the drops
//! that still have work to do run on the runtime's own threads inside the budget.
//! On Windows the MagicDNS revert is none of them since #5223: a `powershell` a
//! zone took 3.7 to 4.7 s on two PCs in use, and was what stayed blocked there.
//!
//! #5223 — an exit says in one line how long its slow steps took ([`say`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long the daemon waits for its runtime's tasks and blocking work after
/// the teardown. Inside the service host's 8 s stop budget, with room for the
/// teardown before it, and long enough for the drops that revert host state.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(3);

/// #5369 — how long the other organisations' loops have to end by themselves
/// once the primary's has, all of them together. Without it they were cut off
/// right there, and a connected one with a session open said no goodbye.
///
/// Only at a stop from inside: an update, a requested restart, a rollback. A
/// stop by the system waits for no loop, as before, because the system ends the
/// process soon after it asks: the service host after 8 s, a Windows session's
/// end after 5 s, launchd after 5 s on macOS 15. What follows the loops can
/// take that long already: the clean stop's mark, [`SHUTDOWN_BUDGET`] and the
/// purges of the routes.
///
/// ⚠️ An update's installer stops the service too, and that stop can come while
/// this waits. It ends the wait: what follows is then on the system's clock. On a
/// Mac with a viewer open and a second organisation that did not answer, the whole
/// 2 s took a daemon to 4.97 s of launchd's 5.
///
/// ⚠️ A loop's own end may need longer: up to 5 s for a session that does not
/// close (`signaling::PEER_CLOSE_BUDGET`), and 2 s for a goodbye nobody answers.
/// Such a loop is cut off, as every loop was before.
pub const OTHER_LOOPS_BUDGET: Duration = Duration::from_secs(2);

/// Waits until each of `loops` has ended: [`OTHER_LOOPS_BUDGET`] at most for all
/// of them, and no longer than until `stop`, a stop from outside, is there. The
/// caller aborts what is left. Returns how many that is.
///
/// ⚠️ `stop` has to listen since before this wait. A listener made for it would
/// miss a SIGTERM that came a moment earlier.
pub async fn other_loops_end<T>(
    loops: &mut [tokio::task::JoinHandle<T>],
    stop: impl Future<Output = ()>,
) -> usize {
    let begun = tokio::time::Instant::now();
    let ended = futures::future::join_all(loops.iter_mut());
    let cut_by = tokio::select! {
        biased;
        _ = ended => return 0,
        _ = stop => "a stop from outside",
        _ = tokio::time::sleep(OTHER_LOOPS_BUDGET) => "the time is over",
    };
    let left = loops.iter().filter(|l| !l.is_finished()).count();
    if left > 0 {
        tracing::warn!(
            left,
            cut_by,
            waited_ms = begun.elapsed().as_millis() as u64,
            "shutdown: an organization's loop has not ended in time and is cut off (#5369)"
        );
    }
    left
}

/// Shut `rt` down, waiting at most `budget` for its tasks and blocking work.
/// Returns how long it took; a result at the budget means something blocked
/// was left behind.
///
/// ⚠️ #5050 — a drop that MUST end is not safe here: the runtime's own threads
/// count as blocking work, so the budget cuts a drop off too. A device in two
/// orgs took 3.5 s for its DNS reverts alone, and the Windows router's revert
/// behind them came too late. That one starts with the stop now
/// (`tunnel_core::overlay::nat::note_stopping`).
///
/// #5457 — first the end of what the open SSH sessions run, while their tasks are here
/// to collect it. Outside the budget, and with one of its own (`session_stop`).
pub fn shut_down(rt: tokio::runtime::Runtime, budget: Duration) -> Duration {
    #[cfg(unix)]
    {
        crate::session_stop::finish();
        ended("the SSH sessions' programs");
    }
    let started = Instant::now();
    rt.shutdown_timeout(budget);
    ended("the runtime");
    started.elapsed()
}

/// #5223 — whether something starts a daemon again behind this process, set by
/// [`leaves`].
static REPLACED: AtomicBool = AtomicBool::new(false);

/// #5223 — the daemon's own stop is done, and the process leaves next. Returns
/// whether a replacement follows, which takes over what this exit leaves running
/// (`purge_exit_routes_after_daemon`): after a graceful shutdown of the daemon's
/// own, which only an update, a rollback and a requested restart begin. An OS stop
/// asks it to stay down, and an exit with an error is nobody's plan.
pub fn leaves(graceful: bool, os_initiated_stop: bool) -> bool {
    ended("the clean stop");
    let replaced = replacement_follows(graceful, os_initiated_stop);
    REPLACED.store(replaced, Ordering::SeqCst);
    replaced
}

fn replacement_follows(graceful: bool, os_initiated_stop: bool) -> bool {
    graceful && !os_initiated_stop
}

/// #5223 — what [`leaves`] said. `false` for a process that never got there.
pub(crate) fn is_replaced() -> bool {
    REPLACED.load(Ordering::SeqCst)
}

/// #5223 — a step of an exit that took longer than this is named in its line.
const SLOW: Duration = Duration::from_secs(1);

/// #5223 — an exit's steps, one after another.
struct Clock {
    /// When the last step ended, or the exit began.
    last: Option<Instant>,
    steps: Vec<(&'static str, Duration)>,
}

static CLOCK: Mutex<Clock> = Mutex::new(Clock {
    last: None,
    steps: Vec::new(),
});

fn clock() -> MutexGuard<'static, Clock> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// #5223 — the exit begins, and its first step with it. Only the first call counts.
pub fn begin() {
    clock().last.get_or_insert_with(Instant::now);
}

/// #5223 — `step` has ended: it ran since the step before it. In a process whose
/// exit never began it is where the next one starts.
pub fn ended(step: &'static str) {
    clock().ended(step, Instant::now());
}

/// #5223 — the exit's line: how long it took, and each step over a second.
pub fn say() {
    let (total, slow) = clock().told();
    // The clock is let go: a line can wait for whatever reads stdout, and a
    // watchdog's exit asks the clock too.
    tracing::info!(
        elapsed_ms = total.as_millis() as u64,
        "exit: every step has ended, {slow} (#5223)"
    );
}

impl Clock {
    fn ended(&mut self, step: &'static str, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            self.steps.push((step, now - last));
        }
    }

    /// How long the exit took so far, and its slow steps in words.
    fn told(&self) -> (Duration, String) {
        let total = self.steps.iter().map(|(_, took)| *took).sum();
        let slow = self.steps.iter().filter(|(_, took)| *took > SLOW);
        let slow: Vec<String> = slow
            .map(|(step, took)| format!("{step} {:.1} s", took.as_secs_f32()))
            .collect();
        let words = if slow.is_empty() {
            "none over 1 s".to_string()
        } else {
            format!("over 1 s: {}", slow.join(", "))
        };
        (total, words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #5369 — one limit for all the loops, not one for each, and none of it is
    /// spent where every loop has ended.
    #[tokio::test(start_paused = true)]
    async fn loops_that_do_not_end_are_cut_at_one_limit() {
        let logs = crate::session_setup_cells::Logged::start();
        let no_stop = std::future::pending::<()>;
        let stuck = || tokio::spawn(std::future::pending::<()>());
        let mut loops = [tokio::spawn(async {}), stuck(), stuck()];
        let asked = tokio::time::Instant::now();
        let left = other_loops_end(&mut loops, no_stop()).await;
        assert_eq!(left, 2, "how many are left");
        assert_eq!(asked.elapsed().as_secs(), OTHER_LOOPS_BUDGET.as_secs());
        assert_eq!(logs.lines_with("the time is over").len(), 1);
        for left in &loops {
            left.abort();
        }
        let [_, one, two] = loops;
        assert!(one.await.unwrap_err().is_cancelled());
        assert!(two.await.unwrap_err().is_cancelled());

        let asked = tokio::time::Instant::now();
        let mut ended = [tokio::spawn(async {}), tokio::spawn(async {})];
        assert_eq!(other_loops_end(&mut ended, no_stop()).await, 0);
        assert_eq!(asked.elapsed(), Duration::ZERO, "nothing to wait for");
    }

    /// #5369 — a stop from outside ends the wait when it comes, and the line in
    /// the log says that it did. Loops that have all ended are not called cut off.
    #[tokio::test(start_paused = true)]
    async fn a_stop_from_outside_ends_the_wait_for_the_loops() {
        let logs = crate::session_setup_cells::Logged::start();
        let stuck = || tokio::spawn(std::future::pending::<()>());
        for comes in [Duration::from_millis(300), Duration::ZERO] {
            let mut loops = [tokio::spawn(async {}), stuck(), stuck()];
            tokio::task::yield_now().await;
            let asked = tokio::time::Instant::now();
            let left = other_loops_end(&mut loops, tokio::time::sleep(comes)).await;
            assert_eq!(left, 2, "how many are left");
            assert!(asked.elapsed() <= comes + Duration::from_millis(1));
            for left in &loops {
                left.abort();
            }
        }
        assert_eq!(logs.lines_with("a stop from outside").len(), 2);
        assert_eq!(logs.lines_with("the time is over").len(), 0);

        let mut ended = [tokio::spawn(async {})];
        tokio::task::yield_now().await;
        assert_eq!(other_loops_end(&mut ended, async {}).await, 0);
        assert_eq!(logs.lines_with("is cut off").len(), 2, "none of these");
    }

    /// A DNS purge is handed over only where the next start waits for it.
    #[test]
    fn only_the_daemons_own_graceful_exit_has_a_replacement_behind_it() {
        assert!(replacement_follows(true, false), "an update, a restart");
        assert!(!replacement_follows(true, true), "an OS stop");
        assert!(!replacement_follows(false, false), "an error");
        assert!(!replacement_follows(false, true));
    }

    /// One PC's exit, as its log had to be read line by line for the issue.
    #[test]
    fn an_exits_line_names_the_steps_over_a_second() {
        let mut clock = Clock {
            last: None,
            steps: Vec::new(),
        };
        let begins = Instant::now();
        clock.ended("before the exit", begins);
        let nothing = (Duration::ZERO, "none over 1 s".to_string());
        assert_eq!(clock.told(), nothing, "it only says where the next starts");
        let mut now = begins;
        for (step, ms) in [
            ("the clean stop", 90),
            ("the runtime", 3_010),
            ("the routes", 30),
            ("the DNS rules", 1_900),
            ("the router and the pins", 1_000),
        ] {
            now += Duration::from_millis(ms);
            clock.ended(step, now);
        }
        let words = "over 1 s: the runtime 3.0 s, the DNS rules 1.9 s";
        assert_eq!(clock.told(), (now - begins, words.to_string()));
    }

    /// A runtime with one blocking task that will not return for 3 s, as an
    /// exec's read on a pipe something else holds.
    fn runtime_with_a_stuck_blocking_task() -> tokio::runtime::Runtime {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (started, running) = std::sync::mpsc::channel();
        rt.spawn_blocking(move || {
            let _ = started.send(());
            std::thread::sleep(Duration::from_secs(3));
        });
        running.recv().expect("the blocking task runs");
        rt
    }

    #[test]
    fn a_stuck_blocking_task_holds_a_dropped_runtime_but_not_a_budgeted_shutdown() {
        // The control first: a plain drop waits for the blocking task, so this
        // test can tell the budget from a task that ended anyway.
        let rt = runtime_with_a_stuck_blocking_task();
        let started = Instant::now();
        drop(rt);
        assert!(
            started.elapsed() >= Duration::from_millis(2_500),
            "the control: a drop waits for the blocking task ({:?})",
            started.elapsed()
        );

        let took = shut_down(
            runtime_with_a_stuck_blocking_task(),
            Duration::from_millis(300),
        );
        assert!(
            took < Duration::from_millis(1_500),
            "a budgeted shutdown leaves the blocking task behind ({took:?})"
        );
    }

    #[test]
    fn the_budget_fits_inside_the_service_hosts_stop_budget() {
        // The SCM host gives a worker 8 s from the stop to exit, and the
        // teardown before the runtime takes its share of that.
        assert!(SHUTDOWN_BUDGET <= Duration::from_secs(4));
    }

    /// #5457 — launchd kills a job 5 s after it asked it to stop (macOS 15), and its
    /// sessions' programs get their time out of those.
    #[cfg(unix)]
    #[test]
    fn the_budget_and_the_sessions_time_fit_inside_launchds() {
        use crate::session_stop::{GRACE, KILLED_WITHIN};
        assert!(GRACE + KILLED_WITHIN + SHUTDOWN_BUDGET < Duration::from_millis(4_500));
    }
}
