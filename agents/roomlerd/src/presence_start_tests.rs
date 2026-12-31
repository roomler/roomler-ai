// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — the sampler's start waits for no look at the lock, and it does not
//! matter who reads first: the sampler, or a session that asks in the daemon's
//! first seconds.

use super::*;
use crate::lock_state::{LockState, LockedOrSecure, stand_in};

/// The daemon starts here, on a clock near its end: the wrap lies ahead.
const STARTS: u32 = u32::MAX - 3_000;

/// A computer in the daemon's first seconds. The sampler's start has read the
/// idle clock and nothing else yet.
struct Starting {
    tracker: Tracker,
    /// The idle clock, and the controller's latest input.
    clock: u32,
    controller: Option<u32>,
    lock: LockedOrSecure,
}

impl Starting {
    fn new(idle_ms: u32, lock: LockedOrSecure) -> Self {
        let clock = STARTS.wrapping_sub(idle_ms);
        let mut tracker = Tracker::default();
        tracker.observe(clock, &[None]);
        Self {
            tracker,
            clock,
            controller: None,
            lock,
        }
    }

    /// The controller's input: noted, then on the clock.
    fn controller_sends(&mut self, at: u32) {
        self.controller = Some(at);
        self.clock = at.wrapping_add(1);
    }

    /// One reading, whoever takes it: the sampler and a request do the same.
    fn read(&mut self, now: u32) -> Presence {
        self.tracker.observe(self.clock, &[self.controller]);
        if let Some(held) = self.lock.held() {
            self.tracker.observe_lock(held, now);
        }
        decided(
            self.lock,
            self.tracker.person_ms_ago(now),
            self.tracker.away_since_lock(),
        )
    }
}

/// A request in the first seconds gets the same answer whether the sampler has
/// read before it, reads after it, or does not come at all (its look at the
/// lock is still out); so does the next request. And the controller's own
/// input, sent before anybody has read, is no person's.
#[test]
fn a_request_gets_the_same_answer_whoever_reads_first() {
    const MINUTES: u32 = 10 * 60_000;
    let at = |ms: u32| STARTS.wrapping_add(ms);
    let locked = stand_in::wts(LockState::Locked);
    let unlocked = stand_in::wts(LockState::Unlocked);
    for (idle_ms, lock, want) in [
        (2_000, unlocked, Presence::Attended),
        (MINUTES, unlocked, Presence::Unattended),
        (2_000, locked, Presence::Locked),
        (MINUTES, locked, Presence::Locked),
        (2_000, stand_in::secure_desktop(), Presence::Locked),
        (MINUTES, stand_in::secure_desktop(), Presence::Locked),
        // A lock nothing could read is taken for one (FR-164 D3).
        (MINUTES, stand_in::nothing(false), Presence::Locked),
    ] {
        for sends in [false, true] {
            for sampler in [Some(2_500), Some(3_500), None] {
                let mut pc = Starting::new(idle_ms, lock);
                if sends {
                    pc.controller_sends(at(2_000));
                }
                if sampler == Some(2_500) {
                    pc.read(at(2_500));
                }
                let first = pc.read(at(3_000));
                if sampler == Some(3_500) {
                    pc.read(at(3_500));
                }
                let next = pc.read(at(4_000));
                assert_eq!(
                    (first, next),
                    (want, want),
                    "idle {idle_ms}, {lock:?}, the controller sends: {sends}, the sampler: \
                     {sampler:?}"
                );
            }
        }
    }
}

/// A computer nobody has read yet, or whose idle clock does not answer, is
/// never an empty chair, whatever its lock says and however often it is read.
#[test]
fn a_computer_nobody_has_read_yet_is_never_unattended() {
    for lock in [
        stand_in::wts(LockState::Unlocked),
        stand_in::wts(LockState::Locked),
        stand_in::secure_desktop(),
        stand_in::nothing(true),
        stand_in::nothing(false),
    ] {
        let mut t = Tracker::default();
        for now in [STARTS, STARTS.wrapping_add(500), 600_000] {
            for lock in [lock, stand_in::wts(LockState::Unlocked)] {
                let who = decided(lock, t.person_ms_ago(now), t.away_since_lock());
                assert_ne!(who, Presence::Unattended, "{lock:?}");
                if let Some(held) = lock.held() {
                    t.observe_lock(held, now);
                }
            }
        }
    }
}

/// The real start, with presence's look at the lock in flight and never
/// answered: it returns before that look runs into its bound, and the idle clock
/// has been read by then. In a child of this test binary, where nothing else has
/// started the sampler.
#[cfg(target_os = "windows")]
#[test]
fn the_start_waits_for_no_look_at_the_lock() {
    const CHILD: &str = "ROOMLERD_TEST_PRESENCE_START";
    const CHECKED: &str = "the sampler started in";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").unwrap().1;
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!("{module}::the_start_waits_for_no_look_at_the_lock"))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        assert!(said.contains(CHECKED), "the child ran the cell: {said}");
        return;
    }
    stand_in::presence_never_answers();
    let clock = last_input_tick();
    assert!(clock.is_some(), "this computer has an idle clock");
    let asked = std::time::Instant::now();
    start();
    let took = asked.elapsed();
    let read = TRACKER.lock().unwrap().last_input;
    assert!(
        took < crate::lock_state::READ_BOUND,
        "the start waited {took:?} for the look at the lock"
    );
    assert!(
        read.is_some(),
        "the idle clock is read before the start goes on"
    );
    println!("{CHECKED} {took:?}");
}
