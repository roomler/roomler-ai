// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5512 — who is at the screen, on a stand-in computer: its idle clock, the
//! notes of the machine's inputs and its lock, read as the sampler reads them,
//! twice a second, and through the same code.

use super::*;
use crate::config::DisplayMatchPolicy;
use crate::display_match::{Refusal, hand_back, may_switch};
use crate::lock_state::{LockState, LockedOrSecure, stand_in};

const DAY: u64 = 24 * 3_600_000;
/// How far the readings of [`Seat::rests`] lie apart: less than the five
/// minutes a touch counts for, so no wrong "a person" falls between two.
const SPARSE: u64 = 240_000;
/// When the 32-bit tick clock is back at the start: 49.7 days.
const ROUND: u64 = 1 << 32;

/// The computer.
pub(crate) struct Seat {
    tracker: Tracker,
    controller: Notes,
    keep_busy: Notes,
    /// When its last input came, as the OS says it.
    clock: u32,
    lock: LockedOrSecure,
    now: u32,
    /// The sampler's next reading, and how far the ones after it lie apart.
    next: u32,
    every: u32,
    /// Whether a remote-control session is open.
    pub(crate) in_session: fn() -> bool,
    /// What the log was told.
    said: Vec<Verdict>,
}

impl Seat {
    const EVERY: u32 = SAMPLE_EVERY.as_millis() as u32;

    /// Unlocked, and a person touched it as the daemon started.
    pub(crate) fn with_a_person() -> Self {
        Self::found(stand_in::wts(LockState::Unlocked))
    }

    /// Locked by the person, who has been gone for `ms`.
    pub(crate) fn locked_for(ms: u32) -> Self {
        let mut seat = Self::with_a_person();
        seat.passes(10_000);
        seat.person();
        seat.locks();
        seat.passes(ms);
        seat
    }

    /// As the daemon's first reading finds it, just touched.
    fn found(lock: LockedOrSecure) -> Self {
        Self::found_after(lock, 0)
    }

    /// As the daemon's first reading finds it, last touched `ms` before.
    fn found_after(lock: LockedOrSecure, ms: u64) -> Self {
        let now = 1_000_000u32;
        let mut seat = Self {
            tracker: Tracker::default(),
            controller: Notes::new(),
            keep_busy: Notes::new(),
            clock: now.wrapping_sub(ms as u32),
            lock,
            now,
            next: now,
            every: Self::EVERY,
            in_session: || false,
            said: Vec::new(),
        };
        seat.passes(0);
        seat
    }

    /// Time passes, and the sampler reads twice a second.
    pub(crate) fn passes(&mut self, mut ms: u32) {
        loop {
            let ahead = self.next.wrapping_sub(self.now);
            if ahead > ms {
                break;
            }
            ms -= ahead;
            self.now = self.next;
            self.next = self.now.wrapping_add(self.every);
            self.read();
        }
        self.now = self.now.wrapping_add(ms);
    }

    /// The same for days and weeks, with far fewer readings than the sampler
    /// takes ([`SPARSE`]), and as many again in the last 20 s. After each of the
    /// few, `each` is asked, with the time gone by.
    pub(crate) fn rests(&mut self, ms: u64, mut each: impl FnMut(&mut Self, u64)) {
        let few = ms.saturating_sub(20_000) / SPARSE;
        self.every = SPARSE as u32;
        for n in 1..=few {
            self.passes(SPARSE as u32);
            each(self, n * SPARSE);
        }
        self.every = Self::EVERY;
        self.next = self.now.wrapping_add(self.every);
        self.passes((ms - few * SPARSE) as u32);
    }

    /// It sleeps for `ms`: its clock goes on, and nobody reads anything.
    fn sleeps(&mut self, ms: u32) {
        self.now = self.now.wrapping_add(ms);
        self.next = self.now;
    }

    fn read(&mut self) {
        let notes = (&self.controller, &self.keep_busy);
        let clock = read_clock(self.now, || Some(self.clock), notes, |_| None);
        let in_session = (self.in_session)();
        let said = take(&mut self.tracker, clock, self.lock, self.now, in_session);
        if let Some(verdict) = said {
            verdict.say(self.lock);
            self.said.push(verdict);
        }
    }

    /// Who is there, asked as display match asks: a reading of its own.
    pub(crate) fn presence(&mut self) -> Presence {
        self.read();
        let ago = self.tracker.person_ms_ago(self.now);
        decided(self.lock, ago, self.tracker.away_since_lock())
    }

    /// How long ago a person touched it, asked in the same way.
    pub(crate) fn person_ms_ago(&mut self) -> Option<u64> {
        self.read();
        self.tracker.person_ms_ago(self.now)
    }

    pub(crate) fn lock(&self) -> LockedOrSecure {
        self.lock
    }

    /// A person's input.
    pub(crate) fn person(&mut self) {
        self.clock = self.now;
    }

    /// An input of the controller's: the note, then the clock.
    pub(crate) fn controller(&mut self) {
        self.controller.note(self.now);
        self.clock = self.now;
    }

    /// One that the OS never gets.
    pub(crate) fn controller_in_vain(&mut self) {
        self.controller.note(self.now);
    }

    pub(crate) fn locks(&mut self) {
        self.lock = stand_in::wts(LockState::Locked);
    }

    pub(crate) fn unlocks(&mut self) {
        self.lock = stand_in::wts(LockState::Unlocked);
    }

    /// The controller types a password and Enter, and 200 ms later the screen
    /// is unlocked.
    pub(crate) fn controller_signs_in(&mut self) {
        for _ in 0..8 {
            self.controller();
            self.passes(130);
        }
        self.controller();
        self.passes(200);
        self.unlocks();
        self.passes(700);
    }

    /// A viewer's request to follow its window, under the owner's `auto`.
    fn asks(&mut self) -> Result<(), Refusal> {
        may_switch(DisplayMatchPolicy::Auto, false, || self.presence())
    }
}

/// #5512 — a real input of the controller's, and 300 ms later one that the OS
/// never gets. Every half second one reading can see both at once: 22 to 24 of
/// 60 such keys were a person's on real Windows, before the notes of the last
/// seconds were kept.
#[test]
fn the_controllers_input_is_its_own_whatever_it_sends_next() {
    let mut seat = Seat::with_a_person();
    seat.passes(400_000);
    assert_eq!(seat.asks(), Ok(()));
    let mut taken = 0;
    for _ in 0..60 {
        seat.controller();
        seat.passes(300);
        seat.controller_in_vain();
        seat.passes(1_637);
        taken += u32::from(seat.person_ms_ago().unwrap() < 2_000);
    }
    assert_eq!(taken, 0, "of 60 of the controller's own were a person's");
    assert_eq!(seat.asks(), Ok(()));
    let back = hand_back(true, DisplayMatchPolicy::Auto, || seat.presence());
    assert_eq!(back, None, "the screen stays with the viewer");
}

/// #5512 — the fault as the issue tells it. The controller signs in, and up to
/// half a second behind the Enter sends one more input that the OS never gets.
/// The Enter is still the controller's, and the display follows. Before: a
/// person's, in 7 of 64 such sign-ins on real Windows.
#[test]
fn the_enter_that_signs_in_is_the_controllers() {
    let mut taken = Vec::new();
    for behind in (0..700).step_by(20) {
        let mut seat = Seat::with_a_person();
        seat.person();
        seat.locks();
        seat.passes(60_000);
        assert_eq!(seat.asks(), Err(Refusal::Locked));
        seat.controller();
        for at in (0..1_000).step_by(20) {
            if at == 200 {
                seat.unlocks();
            }
            if at == behind {
                seat.controller_in_vain();
            }
            seat.passes(20);
        }
        if seat.asks() != Ok(()) {
            taken.push(behind);
        }
    }
    assert_eq!(
        taken, [0u32; 0],
        "ms behind the Enter, and it was a person's"
    );
}

/// The same for keep busy's own moves.
#[test]
fn keep_busys_move_is_its_own_whatever_it_moves_next() {
    let mut seat = Seat::with_a_person();
    seat.passes(400_000);
    for _ in 0..60 {
        seat.keep_busy.note(seat.now);
        seat.clock = seat.now;
        seat.passes(300);
        seat.keep_busy.note(seat.now);
        seat.passes(1_637);
        assert_eq!(seat.asks(), Ok(()));
    }
}

/// No wider window: a person's input further than the slack from every input
/// of the controller's is seen, between two of them too, wherever the sampler
/// stands.
#[test]
fn a_person_beside_the_controller_is_still_seen() {
    for phase in (0..Seat::EVERY).step_by(7) {
        for before in [MACHINE_SLACK_MS + 1, 300, 1_000] {
            let mut seat = Seat::with_a_person();
            seat.passes(400_000 + phase);
            seat.controller();
            seat.passes(before);
            seat.person();
            // The next one of the controller's moves nothing, so the person's
            // stays on the clock.
            seat.passes(MACHINE_SLACK_MS + 1);
            seat.controller_in_vain();
            seat.passes(600);
            assert_eq!(seat.asks(), Err(Refusal::Attended), "{phase} {before}");
        }
    }
}

/// [`Notes`] keeps the first and the last note of each span only. For every
/// tick of the last three seconds that says what all the notes would say.
#[test]
fn the_notes_kept_explain_what_every_note_would() {
    let mut seed = 5_512u32;
    let mut below = |n: u32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) % n
    };
    for round in 0..300 {
        let kept = Notes::new();
        let mut all = Vec::new();
        let mut tick = 10_000 + below(10_000);
        for _ in 0..=below(80) {
            tick += below([3, 40, 400, 900][round % 4]);
            kept.note(tick);
            all.push(tick);
        }
        let near = |n: u32, input: u32| n.abs_diff(input) <= MACHINE_SLACK_MS;
        for input in tick - 3_000..=tick + 2 * MACHINE_SLACK_MS {
            assert_eq!(
                kept.ticks().iter().flatten().any(|&n| near(n, input)),
                all.iter().any(|&n| near(n, input)),
                "round {round}: {input} beside {all:?}"
            );
        }
    }
}

/// #5512 — the person locks the screen and goes. The keys of Win+L come up, or
/// the hand leaves the mouse, after the lock was seen: still leaving, wherever
/// the sampler stands. So the display follows the controller who signs in a
/// minute later.
#[test]
fn an_input_as_the_screen_locks_is_part_of_leaving() {
    let mut taken = Vec::new();
    for phase in (0..Seat::EVERY).step_by(100) {
        for after in (0..=LEAVING_MS).step_by(60) {
            let mut seat = Seat::with_a_person();
            seat.passes(10_000 + phase);
            seat.person();
            seat.locks();
            seat.passes(after);
            seat.person();
            seat.passes(60_000);
            assert_eq!(seat.asks(), Err(Refusal::Locked));
            seat.controller_signs_in();
            if seat.asks() != Ok(()) {
                taken.push(after);
            }
        }
    }
    assert_eq!(taken, [0u32; 0], "ms after the lock, taken for a return");
}

/// Whoever stays touches it again after that, and is there. Their touches are
/// what `lock_on_end` counts from, the leaving ones too.
#[test]
fn a_person_who_stays_at_a_locked_screen_is_there() {
    for after in (LEAVING_MS + Seat::EVERY + 1..12_000).step_by(170) {
        let mut seat = Seat::with_a_person();
        seat.passes(10_000);
        seat.person();
        seat.locks();
        seat.passes(1_000);
        seat.person();
        seat.passes(after - 1_000);
        assert_eq!(seat.person_ms_ago(), Some(u64::from(after) - 1_000));
        seat.person();
        seat.passes(20_000);
        seat.controller_signs_in();
        assert_eq!(seat.asks(), Err(Refusal::Attended), "{after}");
    }
}

/// Somebody locks the screen and signs straight back in, all within the three
/// seconds, while the controller moves the pointer: they are there.
#[test]
fn a_person_who_signs_straight_back_in_is_there() {
    let mut seat = Seat::with_a_person();
    seat.passes(10_000);
    seat.person();
    seat.locks();
    seat.passes(900);
    seat.controller();
    for _ in 0..5 {
        seat.passes(300);
        seat.person();
    }
    seat.passes(260);
    seat.unlocks();
    seat.passes(2_000);
    assert_eq!(seat.asks(), Err(Refusal::Attended));

    // By face, and one touch, which is no more part of leaving.
    let mut seat = Seat::with_a_person();
    seat.passes(10_000);
    seat.person();
    seat.locks();
    seat.passes(1_600);
    seat.unlocks();
    seat.passes(600);
    seat.person();
    seat.passes(60_000);
    assert_eq!(seat.asks(), Err(Refusal::Attended));
}

/// A lock found at the daemon's first reading may be hours old, so whoever
/// touches the computer then is not leaving it.
#[test]
fn a_person_at_a_lock_that_is_found_is_there() {
    let mut seat = Seat::found(stand_in::wts(LockState::Locked));
    seat.passes(700);
    seat.person();
    seat.passes(10_000);
    seat.controller_signs_in();
    assert_eq!(seat.asks(), Err(Refusal::Attended));
}

/// So may one that Linux's hint shows as a session connects: before it nobody
/// asked for an hour.
#[test]
fn a_person_at_a_lock_first_asked_for_after_an_hour_is_there() {
    for (gap, there) in [(2_000, false), (3_600_000, true)] {
        let mut t = Tracker::default();
        let hint = |t: &mut Tracker, locked, now| {
            t.observe_lock(locked, now);
            t.observe_session_lock(locked, now, None);
        };
        t.observe(1_000, &[]);
        hint(&mut t, false, 2_000);
        let seen = 2_000 + gap;
        hint(&mut t, true, seen);
        t.observe(seen + 1_000, &[]);
        for polls in 1..5 {
            hint(&mut t, true, seen + 2_000 * polls);
        }
        hint(&mut t, false, seen + 10_000);
        assert_eq!(t.away_since_lock(), !there, "{gap}");
    }
}

/// A UAC prompt is a secure desktop, and nobody leaves by one: answered at
/// once, or touched once and left to close by itself, the person is there.
#[test]
fn a_uac_prompt_is_no_leaving() {
    for closes in [400, 9_000] {
        let mut seat = Seat::with_a_person();
        seat.passes(600_000);
        seat.person();
        seat.lock = stand_in::secure_desktop();
        seat.passes(1_500);
        seat.person();
        seat.passes(closes);
        assert_eq!(seat.asks(), Err(Refusal::Locked));
        seat.unlocks();
        seat.passes(700);
        assert_eq!(seat.asks(), Err(Refusal::Attended), "{closes}");
    }
}

/// Ctrl+Alt+Del, and after some seconds "Lock": the secure desktop was up long
/// before the session locked. That click is leaving too.
#[test]
fn a_lock_from_the_ctrl_alt_del_screen_is_leaving() {
    let mut seat = Seat::with_a_person();
    seat.passes(10_000);
    seat.person();
    seat.lock = stand_in::secure_desktop();
    seat.passes(6_000);
    seat.person();
    seat.passes(200);
    seat.locks();
    seat.passes(60_000);
    seat.controller_signs_in();
    assert_eq!(seat.asks(), Ok(()));
}

/// A lock of a month ago says nothing about a person who has been back since:
/// the tick clock is 32 bits, and past half of them "after" reads as "before".
#[test]
fn an_old_lock_does_not_make_a_person_absent() {
    let mut t = Tracker::default();
    t.observe(1_000, &[]);
    t.observe_lock(true, 2_000);
    t.observe(60_000, &[]);
    t.observe_lock(false, 60_500);
    let month = 30 * 24 * 3_600_000u32;
    t.observe(month, &[]);
    t.observe_lock(false, month + 400);
    assert!(!t.away_since_lock());
    // Locked over a month's holiday, the return is still a return.
    t.observe_lock(true, month + 1_000);
    t.observe_lock(true, month + 1_500);
    t.observe(month.wrapping_mul(2), &[]);
    assert!(!t.away_since_lock());
}

/// #5512 — somebody signs in by face or finger and touches nothing, while a
/// viewer's request waits for the unlock. They are there, and the display does
/// not switch in front of them; a mode the viewer had goes back.
#[test]
fn a_person_who_signs_in_and_touches_nothing_is_there() {
    let mut seat = Seat::locked_for(3_600_000);
    assert_eq!(seat.asks(), Err(Refusal::Locked));
    seat.unlocks();
    seat.passes(300);
    assert_eq!(seat.asks(), Err(Refusal::Attended));
    let back = hand_back(true, DisplayMatchPolicy::Auto, || seat.presence());
    assert_eq!(back, Some(Refusal::Attended));
    assert!(seat.person_ms_ago().unwrap() <= 300);
    // As if they had touched it then, and no longer.
    seat.passes(299_000);
    assert_eq!(seat.asks(), Err(Refusal::Attended));
    seat.passes(2_000);
    assert_eq!(seat.asks(), Ok(()));
}

/// The controller signs in, and the computer takes its time: still theirs, for
/// a minute. After that it was somebody else.
#[test]
fn a_slow_sign_in_is_still_the_controllers() {
    for (slow, refused) in [
        (0, None),
        (290, None),
        (5_000, None),
        (30_000, None),
        (59_000, None),
        (61_500, Some(Refusal::Attended)),
    ] {
        let mut seat = Seat::locked_for(600_000);
        seat.controller();
        seat.passes(slow);
        seat.unlocks();
        seat.passes(300);
        assert_eq!(seat.asks().err(), refused, "{slow}");
    }
}

/// Two controllers one after the other: the first types the password and is
/// gone, the second has sent nothing yet. The notes are the device's, so it
/// was still a controller.
#[test]
fn the_first_of_two_controllers_signed_in() {
    let mut seat = Seat::locked_for(600_000);
    for _ in 0..9 {
        seat.controller();
        seat.passes(130);
    }
    seat.passes(20_000);
    seat.unlocks();
    seat.passes(300);
    assert_eq!(seat.asks(), Ok(()));
}

/// What the controller sent before the lock did not end it. Here it locked the
/// screen itself, and a person signs in half a minute later.
#[test]
fn an_input_before_the_lock_signed_nobody_in() {
    let mut seat = Seat::with_a_person();
    seat.passes(400_000);
    seat.controller();
    seat.locks();
    seat.passes(30_000);
    seat.unlocks();
    seat.passes(300);
    assert_eq!(seat.asks(), Err(Refusal::Attended));
}

/// The daemon starts again behind the controller's Enter, and finds the screen
/// locked for a moment more. It knows nothing of the Enter, and says no more
/// than before. A minute later it would have known of one.
#[test]
fn a_daemon_that_starts_at_a_locked_screen_waits_a_minute_to_say() {
    for (locked_for, refused) in [
        (400, None),
        (30_000, None),
        (61_000, Some(Refusal::Attended)),
    ] {
        let mut seat = Seat::found(stand_in::wts(LockState::Locked));
        seat.passes(locked_for);
        seat.unlocks();
        seat.passes(600);
        assert_eq!(seat.asks().err(), refused, "{locked_for}");
    }
}

/// A UAC prompt that closes by itself is nobody's sign-in, and neither is a
/// lock that only the input desktop's name tells of (the kill switch), nor an
/// unlock that nobody watched: the computer slept.
#[test]
fn what_is_no_sign_in_brings_nobody_back() {
    let mut seat = Seat::with_a_person();
    seat.passes(600_000);
    seat.lock = stand_in::secure_desktop();
    seat.passes(120_000);
    seat.unlocks();
    seat.passes(300);
    assert_eq!(seat.asks(), Ok(()));

    let mut seat = Seat::with_a_person();
    seat.lock = stand_in::desktop_name(LockState::Locked);
    seat.passes(120_000);
    seat.lock = stand_in::desktop_name(LockState::Unlocked);
    seat.passes(300);
    assert_eq!(seat.asks(), Ok(()));

    let mut seat = Seat::locked_for(120_000);
    seat.now += 3_600_000;
    seat.next = seat.now;
    seat.unlocks();
    seat.passes(300);
    assert_eq!(seat.asks(), Ok(()));
}

/// Readings that nothing answered, in the middle of the lock and at its end,
/// change neither answer. Nor does a reader who is told "locked" late, just
/// after another one has seen the controller's sign-in.
#[test]
fn an_answer_that_is_missing_or_late_changes_nothing() {
    for controller in [false, true] {
        let mut seat = Seat::locked_for(60_000);
        seat.lock = stand_in::nothing(false);
        seat.passes(3_000);
        seat.locks();
        seat.passes(60_000);
        if controller {
            seat.controller();
        }
        seat.lock = stand_in::nothing(false);
        seat.passes(1_000);
        seat.unlocks();
        seat.passes(600);
        let want = if controller {
            Ok(())
        } else {
            Err(Refusal::Attended)
        };
        assert_eq!(seat.asks(), want);
        if controller {
            seat.locks();
            seat.passes(500);
            seat.unlocks();
            seat.passes(600);
            assert_eq!(seat.asks(), want, "a late answer");
        }
    }
}

/// Linux's hint: an end of the lock is no proof that anybody signed in, so
/// there only a touch shows a person, as before.
#[test]
fn an_unlock_that_only_a_hint_tells_of_brings_nobody_back() {
    let mut t = Tracker::default();
    t.observe(1_000, &[]);
    for (locked, now) in [(false, 2_000), (true, 4_000), (true, 6_000), (false, 8_000)] {
        t.observe_lock(locked, now);
        t.observe_session_lock(locked, now, None);
    }
    assert!(t.away_since_lock());
    t.observe(9_000, &[]);
    assert!(!t.away_since_lock());
}

/// #5512 — nobody has touched it since the daemon's start, and it runs: the
/// ordinary state of a computer that nobody sits at. For 110 days, over two
/// rounds of the tick clock, the answer stays that nobody is there.
/// Before, after 24.8 days it was "a person, this very moment", for as long
/// again.
#[test]
fn nobody_is_there_however_long_ago_the_last_touch_was() {
    let mut seat = Seat::with_a_person();
    seat.in_session = || true;
    let mut wrong = Vec::new();
    seat.rests(110 * DAY, |seat, gone| {
        let there = gone < 300_000;
        let unattended = seat.person_ms_ago().is_some_and(|ago| ago >= 300_000);
        if (seat.asks() == Ok(())) == there || unattended == there {
            wrong.push(gone / DAY);
        }
    });
    wrong.dedup();
    assert_eq!(wrong, [0u64; 0], "days since the last touch");
    // The log said it once, and nothing since.
    let said: Vec<_> = seat.said.iter().map(|v| (v.person, v.by)).collect();
    assert_eq!(said, [(true, "first_reading"), (false, "idle")]);
    // And who comes back is seen.
    seat.person();
    seat.passes(600);
    assert_eq!(seat.asks(), Err(Refusal::Attended));
}

/// #5512 — an update restarts the daemon on such a computer. Its first reading
/// is of a touch weeks ago, and nobody is there, from then on too.
#[test]
fn a_daemon_that_starts_weeks_after_the_last_touch_finds_nobody() {
    let mut wrong = Vec::new();
    for gone in [
        DAY,
        24 * DAY,
        25 * DAY,
        40 * DAY,
        ROUND - 120_000,
        ROUND + 300_000,
        ROUND + 25 * DAY,
        2 * ROUND + 300_000,
    ] {
        let unlocked = stand_in::wts(LockState::Unlocked);
        let mut seat = Seat::found_after(unlocked, gone);
        let first = seat.asks();
        let mut later = Ok(());
        seat.rests(30 * DAY, |seat, _| later = later.and(seat.asks()));
        if (first, later) != (Ok(()), Ok(())) {
            wrong.push((gone / DAY, first, later));
        }
    }
    assert!(
        wrong.is_empty(),
        "days, the first answer, a later one: {wrong:?}"
    );
}

/// #5512 — the screen has been locked for weeks. Who signs in then is told as
/// after an hour, also where the clock is back at the start: a lock's 60 s and
/// 3 s are never counted from a lock of the round before.
#[test]
fn a_lock_of_weeks_ends_as_one_of_an_hour_does() {
    let mut wrong = Vec::new();
    for held in [
        3_600_000,
        25 * DAY,
        40 * DAY,
        ROUND + 1_000,
        ROUND + 30_000,
        2 * ROUND + 30_000,
    ] {
        let lock = || {
            let mut seat = Seat::locked_for(10_000);
            seat.rests(held - 10_000, |_, _| {});
            seat
        };
        // By face.
        let mut seat = lock();
        seat.unlocks();
        seat.passes(600);
        let person = seat.asks();
        // The controller, whose sign-in Windows takes 40 s over.
        let mut seat = Seat::locked_for(10_000);
        seat.rests(held - 50_000, |_, _| {});
        seat.controller();
        seat.passes(40_000);
        seat.unlocks();
        seat.passes(600);
        let controller = seat.asks();
        if (person, controller) != (Err(Refusal::Attended), Ok(())) {
            wrong.push((held, person, controller));
        }
    }
    assert!(
        wrong.is_empty(),
        "ms locked, by face, by the controller: {wrong:?}"
    );
}

/// #5512 — Win+L, and the lid is closed within the three seconds of leaving.
/// Whoever opens it a month later is back, and has not just left: also where a
/// controller is there too, so that the sign-in alone does not show them.
#[test]
fn a_person_back_from_a_months_sleep_is_there() {
    let mut wrong = Vec::new();
    for days in [1, 20, 25, 30, 45] {
        for a_controller_too in [false, true] {
            let mut seat = Seat::with_a_person();
            seat.passes(10_000);
            seat.person();
            seat.locks();
            seat.passes(1_200);
            seat.sleeps((days * DAY) as u32);
            seat.person();
            seat.passes(20_000);
            if a_controller_too {
                seat.controller();
                seat.passes(5_000);
            }
            seat.person();
            seat.unlocks();
            seat.passes(600);
            if seat.asks() != Err(Refusal::Attended) {
                wrong.push((days, a_controller_too));
            }
        }
    }
    assert!(wrong.is_empty(), "days asleep, a controller too: {wrong:?}");
}

/// #5512 — Linux reads the lock only while a session is connected. The session
/// ends right behind the lock, and whoever comes back weeks later is back.
#[test]
fn a_lock_told_of_once_is_no_leaving_weeks_later() {
    for gone in [DAY, 25 * DAY, 40 * DAY, ROUND + 1_000] {
        let mut t = Tracker::default();
        t.observe(1_000, &[]);
        for (locked, now) in [(false, 9_000), (true, 10_000)] {
            t.observe_lock(locked, now);
            t.observe_session_lock(locked, now, None);
        }
        // The sampler goes on, with the idle clock alone.
        let back = 10_000 + gone;
        for now in (10_500..back).step_by(SPARSE as usize) {
            t.observe(1_000, &[]);
            t.let_go(now as u32);
        }
        assert!(t.away_since_lock(), "{gone} ms: nobody has been back");
        t.observe(back as u32, &[]);
        t.let_go(back as u32);
        assert!(!t.away_since_lock(), "{gone} ms: they are back");
    }
}

/// #5512 — a controller's input, or keep busy's move, of the round before
/// explains nothing: neither a person's touch within its 250 ms, nor a sign-in
/// without a touch within its minute.
#[test]
fn a_note_of_the_round_before_explains_nothing() {
    for round in [ROUND, 2 * ROUND] {
        for keep_busy in [false, true] {
            let mut seat = Seat::with_a_person();
            seat.passes(400_000);
            let notes = if keep_busy {
                &seat.keep_busy
            } else {
                &seat.controller
            };
            notes.note(seat.now);
            seat.rests(round + 100, |_, _| {});
            seat.person();
            seat.passes(600);
            assert_eq!(seat.asks(), Err(Refusal::Attended), "a touch");
        }
        let mut seat = Seat::with_a_person();
        seat.passes(400_000);
        seat.controller();
        seat.rests(round - 600_000, |_, _| {});
        seat.locks();
        seat.rests(630_000, |_, _| {});
        seat.unlocks();
        seat.passes(600);
        assert_eq!(seat.asks(), Err(Refusal::Attended), "by face");
    }
}

/// #5512 — what is let go of is older than a day. A note of today stays, one
/// that another thread makes meanwhile too, and so does one at the very tick
/// the clock starts again with.
#[test]
fn notes_are_let_go_of_after_a_day_and_not_before() {
    let kept = |note: u32, now: u32| {
        let notes = Notes::new();
        notes.note(note);
        notes.let_go(now);
        notes.ticks().iter().flatten().count() > 0
    };
    for start in [5_000u32, u32::MAX - 700, 0] {
        assert!(kept(start, start.wrapping_add(LONG_AGO_MS)), "{start}");
        assert!(!kept(start, start.wrapping_add(LONG_AGO_MS + 2)), "{start}");
        assert!(kept(start.wrapping_add(40), start), "{start}: noted since");
    }
}

/// #5512 — the clocks that say how long ago the last input was (X11's in 32
/// bits, a Mac's in seconds) stay on that input for months. Before, a Mac's
/// stopped at 49.7 days, and every reading from there was a new input.
#[test]
fn a_clock_that_says_how_long_ago_stays_on_its_input() {
    let touched = 1_000_000u32;
    let (mut x11, mut mac) = (None, None);
    for hour in 0..110 * 24u64 {
        let gone = hour * 3_600_000 + 7;
        let now = touched.wrapping_add(gone as u32);
        x11 = Some(steady(x11, now.wrapping_sub(gone as u32)));
        mac = mac_tick(now, gone as f64 / 1_000.0).map(|tick| steady(mac, tick));
        assert_eq!(x11, Some(touched), "X11 after {hour} h");
        let off = mac.map(|tick| tick_delta(tick, touched).abs());
        assert!(
            off.is_some_and(|ms| ms <= 1),
            "a Mac after {hour} h: {off:?}"
        );
    }
    assert_eq!(mac_tick(9_000, f64::NAN), None);
    assert_eq!(mac_tick(9_000, -1.0), None);
}

/// The lines that say who is at the screen, at any level, in the log of what
/// `cell` does.
pub(crate) fn log_of(cell: impl FnOnce()) -> Vec<String> {
    let log = roomler_log_capture::Captured::default();
    let subscriber = roomler_log_capture::fmt(log.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_target(false)
        .without_time()
        .finish();
    roomler_log_capture::with_default(subscriber, || {
        tracing::info!("this log is read");
        cell();
    });
    let text = log.saw("this log is read");
    let who = text.lines().filter(|line| line.contains("at the screen"));
    who.map(|line| line.trim_start().to_string()).collect()
}

/// One reading by the daemon's own sampler, with the lock put in where it can
/// be.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
pub(crate) fn the_sampler_reads() {
    #[cfg(target_os = "windows")]
    note(stand_in::wts(LockState::Unlocked));
    #[cfg(not(target_os = "windows"))]
    sample();
}

/// #5512 — a day at a computer that nobody controls: its person sits still for
/// ten minutes, comes back, locks it, and signs in by face an hour later,
/// twenty times. The log says nothing of it, at any level. The session after it
/// is told once, and how long ago they came.
#[test]
fn a_day_without_a_session_says_nothing() {
    let lines = log_of(|| {
        let mut seat = Seat::with_a_person();
        for _ in 0..20 {
            seat.passes(600_000);
            seat.person();
            seat.passes(60_000);
            seat.locks();
            seat.passes(3_600_000);
            seat.unlocks();
            seat.passes(60_000);
        }
        seat.in_session = || true;
        seat.passes(60_000);
    });
    assert_eq!(
        lines,
        [
            "INFO presence: a person at the screen by=sign_in ms_ago=60000 \
          controller_ms=- lock_ms=+3600000 lock=unlocked"
        ]
    );
}

/// #5512 — a session's start says who is there, however long that has stood,
/// and then each change does. After its end nothing does, and the next one is
/// told anew, also where the answer is the one the last was told.
#[test]
fn a_session_is_told_at_its_start_and_then_each_change() {
    let lines = log_of(|| {
        let mut seat = Seat::with_a_person();
        seat.passes(1_800_000);
        seat.in_session = || true;
        seat.passes(60_000);
        seat.person();
        seat.passes(60_000);
        seat.in_session = || false;
        seat.passes(600_000);
        seat.person();
        seat.passes(1_000);
        seat.in_session = || true;
        seat.passes(60_000);
    });
    assert_eq!(
        lines,
        [
            "INFO presence: nobody at the screen by=idle ms_ago=1800500 \
             controller_ms=- lock_ms=- lock=unlocked",
            "INFO presence: a person at the screen by=input ms_ago=500 \
             controller_ms=- lock_ms=- lock=unlocked",
            "INFO presence: a person at the screen by=input ms_ago=1500 \
             controller_ms=- lock_ms=- lock=unlocked",
        ]
    );
}

/// #5512 — one session ends and another starts behind the same UAC prompt, which
/// the person at the screen answers: the new one is told once the prompt is
/// gone, though the answer is the one the last was told.
#[test]
fn a_session_that_starts_behind_a_uac_prompt_is_told_after_it() {
    let mut seat = Seat::with_a_person();
    seat.in_session = || true;
    seat.passes(1_000);
    seat.lock = stand_in::secure_desktop();
    seat.passes(2_000);
    seat.in_session = || false;
    seat.passes(1_000);
    seat.in_session = || true;
    seat.passes(2_000);
    seat.person();
    assert_eq!(seat.said.len(), 1, "behind the prompt");
    seat.unlocks();
    seat.passes(10_000);
    let said: Vec<_> = seat.said.iter().map(|v| (v.person, v.by)).collect();
    assert_eq!(said, [(true, "first_reading"), (true, "input")]);
}

/// #5512 — the log says who is at the screen once a change, with what shows
/// it: how long ago it came, and how far from the controller's nearest input
/// and from the lock.
#[test]
fn the_log_says_a_change_once_and_what_shows_it() {
    let mut seat = Seat::with_a_person();
    seat.in_session = || true;
    seat.passes(1_000);
    let says = |seat: &mut Seat| {
        let said = std::mem::take(&mut seat.said);
        said.into_iter()
            .map(|v| (v.person, v.by, v.controller_ms, v.lock_ms))
            .collect::<Vec<_>>()
    };
    assert_eq!(says(&mut seat), [(true, "first_reading", None, None)]);
    // They work for ten minutes, and then lock it: Win+L, up after 700 ms.
    for _ in 0..600 {
        seat.passes(1_000);
        seat.person();
    }
    assert_eq!(says(&mut seat), []);
    seat.locks();
    seat.passes(700);
    seat.person();
    seat.passes(60_000);
    assert_eq!(says(&mut seat), [(false, "lock", None, Some(-500))]);
    // The controller signs in, and nobody has come: nothing to say.
    seat.controller_signs_in();
    seat.passes(30_000);
    assert_eq!(says(&mut seat), []);
    // Then somebody does, 293 ms behind the controller's own input.
    seat.controller();
    seat.passes(293);
    seat.person();
    seat.passes(20_000);
    let [(true, "input", Some(293), Some(after_lock))] = says(&mut seat)[..] else {
        panic!("one line, and which move it was");
    };
    assert!(after_lock > 90_000, "{after_lock}");
    // Five minutes later they have been still for too long.
    seat.passes(300_000);
    let nobody = says(&mut seat);
    assert_eq!(nobody, [(false, "idle", Some(293), Some(after_lock))]);
    // And a face at the lock screen.
    seat.locks();
    seat.passes(90_000);
    assert_eq!(says(&mut seat), []);
    seat.unlocks();
    seat.passes(1_000);
    let [(true, "sign_in", Some(_), Some(90_000))] = says(&mut seat)[..] else {
        panic!("one line, and that somebody signed in");
    };
}

/// A UAC prompt that is answered changes nobody, and says nothing.
#[test]
fn a_uac_prompt_says_nothing() {
    let mut seat = Seat::with_a_person();
    seat.in_session = || true;
    seat.passes(1_000);
    seat.said.clear();
    seat.passes(10_000);
    seat.person();
    seat.lock = stand_in::secure_desktop();
    seat.passes(4_000);
    seat.person();
    seat.passes(200);
    seat.unlocks();
    seat.passes(10_000);
    assert_eq!(seat.said, []);
}

/// The line itself: the numbers, and no word of what the input was.
#[test]
fn the_line_holds_the_distances() {
    let line = |verdict: Verdict| {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .without_time()
            .finish();
        let lock = stand_in::wts(LockState::Unlocked);
        roomler_log_capture::with_default(subscriber, || verdict.say(lock));
        log.text().trim().to_string()
    };
    let person = Verdict {
        person: true,
        by: "input",
        ms_ago: Some(180),
        controller_ms: Some(293),
        lock_ms: Some(-40),
    };
    let nobody = Verdict {
        person: false,
        by: "idle",
        ms_ago: None,
        controller_ms: None,
        lock_ms: None,
    };
    assert_eq!(
        line(person),
        "INFO presence: a person at the screen by=input ms_ago=180 \
         controller_ms=+293 lock_ms=-40 lock=unlocked"
    );
    assert_eq!(
        line(nobody),
        "INFO presence: nobody at the screen by=idle ms_ago=- \
         controller_ms=- lock_ms=- lock=unlocked"
    );
}
