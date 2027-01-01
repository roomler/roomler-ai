// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-108 — is someone using this screen?
//!
//! Display match may switch the host's display only where nobody is using it.
//! "Nobody" means what FR-99's `lock_on_end` means by it: no local input for
//! [`crate::lock_on_end::UNATTENDED_AFTER`]. It is read FR-92's way, with no
//! hook, no raw input and no key polling: the session's idle clock
//! (`GetLastInputInfo`). That clock moves for every input, the person's and the
//! machine's alike (FR-108 P0 measured both), so this module follows it and
//! keeps the last move that the machine does not explain:
//!
//! - the controller's injections (`keep_busy::note_remote_input`, noted by the
//!   input arbiter for every injected event);
//! - keep busy's own pointer moves (`keep_busy::note_own_move`).
//!
//! Somebody who signs in by face or finger moves no idle clock. The end of the
//! session's lock shows them, where no controller sent anything before it
//! (#5512, [`Tracker::observe_session_lock`]).
//!
//! What it answers ([`Presence`]):
//! - **Locked:** the secure desktop is up. The worker cannot switch it anyway
//!   (P0: `ChangeDisplaySettingsExW` returned `-1` there).
//! - **Attended:** unlocked, and a person touched the input within the window.
//! - **Unattended:** unlocked, and nobody has, for at least that long.
//!
//! Before the first reading nothing is known, and an unknown is never read as
//! "nobody": the first reading counts its last input as a person's.
//!
//! **Linux, an X11 session (FR-97 P3e-2).** The same tracker, fed by the X
//! server's idle clock (MIT-SCREEN-SAVER `ms_since_user_input`, which XTest
//! input resets as `GetLastInputInfo` counts injected input) and logind's
//! `LockedHint`, as the session's lock-hint emitter (FR-97 P3b) reads it every
//! two seconds: each read is a `loginctl` run, which a sampler twice a second
//! for the daemon's life would pay forever. The X server reports how long ago,
//! not when, so a reading is turned into a tick on [`os_tick`]'s clock and held
//! steady across the read's own jitter ([`steady`]). It samples only where
//! display match can switch a real X11 display (`display_match::x11_offered`);
//! everywhere else the answer stays `Attended`, as before.
//!
//! **A Mac (FR-97 P2d-2b).** The same tracker again, fed by the HID idle clock
//! (`CGEventSourceSecondsSinceLastEventType` over the HID system state) and the
//! session's lock as keep busy's Mac host reads it. Measured on a tart Mac: the
//! controller's injected events move that clock as a person's input does, so
//! the tracker explains them as it does on Windows; and a smaller display mode,
//! which clamps the pointer to its edge, moves the session's COMBINED clock but
//! not the HID one, so a Mac needs no X11-style "our own switch" exception. It
//! samples only where display match can switch (`display_match::mac_offered`).

#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A move of the idle clock within this of a machine input's tick is that
/// input. Both are the same `GetTickCount` clock; the slack covers the system
/// timer (10–16 ms) and the time between the injector noting an input and the
/// OS recording it.
pub const MACHINE_SLACK_MS: u32 = 250;

/// How often the sampler reads the idle clock.
pub const SAMPLE_EVERY: Duration = Duration::from_millis(500);

/// FR-97 P3e-2 — Linux: two readings of the X idle clock within this of each
/// other name the same input. "Now minus the idle time" moves by the read's
/// own latency from one reading to the next, and the tracker would take every
/// such move for a new input, a person's.
pub const STEADY_MS: u32 = 50;

/// #5512 — an input this soon after the screen was first seen locked still
/// belongs to leaving: the keys of Win+L come up, a hand lets go of the mouse.
/// The lock shows some 60 ms after it was asked for, and a sampler twice a
/// second can see it before the hand is off the keys. Whoever stays touches
/// the computer again after that.
pub const LEAVING_MS: u32 = 3_000;

/// #5512 — a change between two readings of the lock further apart than this
/// is not known to have happened when it was read. The sampler reads twice a
/// second; Linux's hint is read only while a session is connected.
pub const LOCK_READ_WITHIN_MS: u32 = 10_000;

/// #5512 — a controller who signed in sent something this shortly before the
/// lock ended. Long on purpose: a sign-in that Windows takes its time over must
/// not turn the controller into a person.
pub const SIGNING_IN_MS: u32 = 60_000;

/// #5512 — "long ago": nothing is remembered as older. The tick clock is 32
/// bits and starts again every 49.7 days, and a computer that nobody sits at
/// runs for longer. So every reading lets go of what is past a day, or holds
/// it at a day ([`Tracker::let_go`], [`Notes::let_go`]): far beyond every
/// window here, and far before a tick can be taken for one of the next round.
pub const LONG_AGO_MS: u32 = 24 * 3_600_000;

/// #5512 — a tick up to this far AHEAD of the one it is asked at came just
/// then: another thread noted it between two reads.
const AHEAD_MS: u32 = 60_000;

/// Who is at the screen, as display match needs to know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// The secure desktop is up: locked, or the logon screen.
    Locked,
    /// A person touched the input within the window.
    Attended,
    /// Nobody has, for at least the window.
    Unattended,
}

/// The decision. `person_ms_ago` is `None` when no person's input is known,
/// which only happens where the idle clock cannot be read; that is never
/// taken for an empty chair. `away_since_lock` (P1b): the screen locked after
/// the person's last input and they have not touched it since, so whoever
/// unlocked it was the machine (the controller typing the password through
/// the session). A person who locked their screen and walked away a minute ago
/// is not at it, whatever the window says.
pub fn decide(
    locked: bool,
    person_ms_ago: Option<u64>,
    away_since_lock: bool,
    window: Duration,
) -> Presence {
    if locked {
        return Presence::Locked;
    }
    if away_since_lock {
        return Presence::Unattended;
    }
    match person_ms_ago {
        Some(ago) if ago >= window.as_millis() as u64 => Presence::Unattended,
        _ => Presence::Attended,
    }
}

/// `a - b` on the wrapping 32-bit tick clock, signed: for two ticks that are
/// close to each other. How long ago something came is [`ms_since`], for half of
/// the clock (24.8 days) reads as "before" here.
fn tick_delta(a: u32, b: u32) -> i64 {
    i64::from(a.wrapping_sub(b) as i32)
}

/// #5512 — how long before `now` `at` was, right for 49.7 days less a minute
/// ([`AHEAD_MS`]). Beyond that the OS' own clock says no more than "within the
/// round": a daemon whose FIRST reading finds the last touch just past a full
/// round takes it for a fresh one, until that is five minutes old.
pub(crate) fn ms_since(now: u32, at: u32) -> u32 {
    let ms = now.wrapping_sub(at);
    if ms > u32::MAX - AHEAD_MS { 0 } else { ms }
}

/// #5512 — holds `at` at [`LONG_AGO_MS`] once it is older.
fn hold(at: &mut u32, now: u32) {
    if ms_since(now, *at) > LONG_AGO_MS {
        *at = now.wrapping_sub(LONG_AGO_MS);
    }
}

/// #5512 — when the inputs of one source (the controller, or keep busy) came,
/// on [`os_tick`]'s clock, for the last seconds.
///
/// The latest one alone is not enough. An input is noted before it is injected
/// (#3701), and not every one reaches the OS: a window with more rights
/// refuses it, this host has no such key, a wheel turn is below one step. With
/// such a note behind it, the real input a moment before had no note any more,
/// and was a person's.
///
/// Kept are the first and the last note of each [`Self::SPAN_MS`]. That loses
/// nothing and widens nothing: two notes of one span are less than twice
/// [`MACHINE_SLACK_MS`] apart, so an input is within the slack of one of a
/// span's notes exactly when it is within the slack of its first or its last.
#[derive(Debug, Default)]
pub struct Notes([AtomicU64; Notes::SPANS]);

impl Notes {
    const SPAN_MS: u32 = 2 * MACHINE_SLACK_MS;
    /// More than three seconds of notes: a reading comes every half second
    /// ([`SAMPLE_EVERY`]), and later on a busy computer.
    const SPANS: usize = 8;
    /// How many ticks [`Self::ticks`] gives.
    pub const TICKS: usize = 2 * Self::SPANS;

    pub const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; Self::SPANS])
    }

    /// An input came at `tick`. Takes no lock: the input arbiter calls it for
    /// every event.
    pub fn note(&self, tick: u32) {
        // Two ticks of 0 are a slot with no note.
        let tick = tick.max(1);
        let span = tick / Self::SPAN_MS;
        let slot = &self.0[span as usize % Self::SPANS];
        let _ = slot.fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            let (first, last) = ((held >> 32) as u32, held as u32);
            let (first, last) = if held != 0 && first / Self::SPAN_MS == span {
                (first.min(tick), last.max(tick))
            } else {
                (tick, tick)
            };
            Some((u64::from(first) << 32) | u64::from(last))
        });
    }

    /// #5512 — lets go of what is older than [`LONG_AGO_MS`]. A slot keeps its
    /// note until a later one takes it, and one round of the clock later an old
    /// note would explain a person's input. A note that comes meanwhile stays.
    pub fn let_go(&self, now: u32) {
        for slot in &self.0 {
            let held = slot.load(Ordering::Acquire);
            if held != 0 && ms_since(now, held as u32) > LONG_AGO_MS {
                let _ = slot.compare_exchange(held, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }

    /// The ticks of the notes kept, for [`Tracker::observe`].
    pub fn ticks(&self) -> [Option<u32>; Self::TICKS] {
        let mut out = [None; Self::TICKS];
        for (slot, two) in self.0.iter().zip(out.chunks_exact_mut(2)) {
            let held = slot.load(Ordering::Acquire);
            if held != 0 {
                two[0] = Some((held >> 32) as u32);
                two[1] = Some(held as u32);
            }
        }
        out
    }
}

/// The ticks of the machine's inputs, as [`Tracker::observe`] takes them.
pub type MachineTicks = [Option<u32>; 2 * Notes::TICKS + 1];

/// The controller's notes, keep busy's after them, and last an input that
/// display match's own mode switch explains (`switch`, X11 only).
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    )),
    allow(dead_code)
)]
fn ticks_of(controller: &Notes, keep_busy: &Notes, switch: Option<u32>) -> MachineTicks {
    let mut out = [switch; 2 * Notes::TICKS + 1];
    out[..Notes::TICKS].copy_from_slice(&controller.ticks());
    out[Notes::TICKS..2 * Notes::TICKS].copy_from_slice(&keep_busy.ticks());
    out
}

/// #5512 — a lock, as its readings show it.
#[derive(Debug, Default)]
struct LockReadings {
    /// The last reading, and its tick.
    last: Option<(bool, u32)>,
    /// The latest lock: the tick of the reading that first saw it, and whether
    /// an unlocked one stood right before it ([`LOCK_READ_WITHIN_MS`]), so
    /// that the lock is as young as it looks.
    since: Option<(u32, bool)>,
}

/// What one more reading of a lock says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockChange {
    /// As before.
    None,
    /// Locked; `seen` as in [`LockReadings::since`].
    Began { seen: bool },
    /// Unlocked.
    Ended(Lock),
}

/// A lock that has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lock {
    /// The reading that first saw it, and whether it began right there.
    since: u32,
    began_seen: bool,
    /// The last locked reading stands right before the first unlocked one.
    end_seen: bool,
}

impl Lock {
    /// #5512 — it ended at `now`: did a PERSON end it? Whoever signs in by
    /// face or finger touches nothing, so the idle clock cannot tell. It was a
    /// person when no controller sent anything while the screen was locked in
    /// the last minute ([`SIGNING_IN_MS`]).
    ///
    /// `false` wherever that is not known, which leaves the answer to the
    /// touches as before: an end that nobody watched, a lock seen for a moment
    /// only (two readers can be told of one change in the wrong order), and a
    /// daemon that started less than a minute ago with the screen locked, for
    /// it does not know what the controller sent to the one before it.
    fn ended_by_a_person(self, now: u32, controller: &[Option<u32>]) -> bool {
        let held = ms_since(now, self.since);
        let known = self.began_seen || held >= SIGNING_IN_MS;
        let theirs = |n: u32| ms_since(now, n) <= held.min(SIGNING_IN_MS);
        self.end_seen
            && known
            && held >= LEAVING_MS
            && !controller.iter().flatten().any(|&n| theirs(n))
    }
}

impl LockReadings {
    const fn new() -> Self {
        Self {
            last: None,
            since: None,
        }
    }

    fn read(&mut self, locked: bool, now: u32) -> LockChange {
        let before = self.last.replace((locked, now));
        let was = before.is_some_and(|(locked, _)| locked);
        let seen = before.is_some_and(|(_, at)| ms_since(now, at) <= LOCK_READ_WITHIN_MS);
        match (was, locked) {
            (false, true) => {
                self.since = Some((now, seen));
                LockChange::Began { seen }
            }
            (true, false) => {
                let (since, began_seen) = self.since.unwrap_or((now, false));
                LockChange::Ended(Lock {
                    since,
                    began_seen,
                    end_seen: seen,
                })
            }
            _ => LockChange::None,
        }
    }

    /// #5512 — see [`Tracker::let_go`].
    fn let_go(&mut self, now: u32) {
        if let Some((_, at)) = &mut self.last {
            hold(at, now);
        }
        if let Some((at, _)) = &mut self.since {
            hold(at, now);
        }
    }
}

/// P1b — did the person leave by locking the screen?
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// They did not, or they have touched it since.
    #[default]
    No,
    /// They did, and an input of theirs up to `until` belongs to it.
    Leaving { until: u32 },
    /// They did, and their next input is a return.
    Gone,
}

/// #5512 — what the log says of who is at the screen, and only while a
/// remote-control session is open: once as it starts, then once a change,
/// never once a reading ([`Tracker::changed`]). When something came, and how
/// far from what; never what it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// Somebody is there, or nobody.
    pub person: bool,
    /// What says so. A person: `first_reading`, `input` (a move of the idle
    /// clock that no input of the machine's explains), `sign_in`, or
    /// `unknown` (no person's input known). Nobody: `lock` or `idle`.
    pub by: &'static str,
    /// How long ago it came.
    pub ms_ago: Option<u64>,
    /// How long after the controller's nearest input it came; below zero,
    /// before it.
    pub controller_ms: Option<i64>,
    /// How long after the screen was last seen to lock it came.
    pub lock_ms: Option<i64>,
}

/// `+293`, `-40`, or `-` where there is nothing to measure from.
struct Signed(Option<i64>);

impl std::fmt::Display for Signed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(ms) => write!(f, "{ms:+}"),
            None => f.write_str("-"),
        }
    }
}

impl Verdict {
    /// The line. Said by whoever took the reading, with no lock held, and
    /// never on the input arbiter's thread.
    pub fn say(self, lock: crate::lock_state::LockedOrSecure) {
        let who = if self.person { "a person" } else { "nobody" };
        let ms_ago = self.ms_ago.map_or("-".to_string(), |ms| ms.to_string());
        tracing::info!(by = %self.by, ms_ago = %ms_ago,
            controller_ms = %Signed(self.controller_ms), lock_ms = %Signed(self.lock_ms),
            lock = %lock.state_word(), "presence: {who} at the screen");
    }
}

/// Follows the idle clock and keeps the last move that was a person's, and
/// whether they left by locking the screen.
#[derive(Debug, Default)]
pub struct Tracker {
    last_input: Option<u32>,
    last_person: Option<u32>,
    /// #5512 — for the log: what showed them, and how far from the controller's
    /// nearest input it was.
    shown_by: &'static str,
    controller_ms: Option<i64>,
    /// And what it said last, in the session that is open.
    said: Option<bool>,
    left: Left,
    /// P1b — the screen as display match takes it: locked, or input on a
    /// secure desktop.
    screen: LockReadings,
    /// #5512 — the session's own lock state alone.
    session: LockReadings,
}

impl Tracker {
    pub const fn new() -> Self {
        Self {
            last_input: None,
            last_person: None,
            shown_by: "",
            controller_ms: None,
            said: None,
            left: Left::No,
            screen: LockReadings::new(),
            session: LockReadings::new(),
        }
    }

    /// One reading of the idle clock (`input`), with the ticks of the
    /// machine's inputs of the last seconds ([`Notes`]: the controller's
    /// injections, before keep busy's moves). The first reading is a person's
    /// whatever it is: nothing proves otherwise.
    pub fn observe(&mut self, input: u32, machine: &[Option<u32>]) {
        let first = self.last_input.is_none();
        if self.last_input == Some(input) {
            return;
        }
        self.last_input = Some(input);
        let explained = machine
            .iter()
            .flatten()
            .any(|&m| tick_delta(input, m).abs() <= i64::from(MACHINE_SLACK_MS));
        if first || !explained {
            self.last_person = Some(input);
            self.shown_by = if first { "first_reading" } else { "input" };
            self.controller_ms = nearest(input, &machine[..machine.len().min(Notes::TICKS)]);
            self.left = match self.left {
                // Up to a day before its end is before it, all else is behind.
                Left::Leaving { until } if until.wrapping_sub(input) <= LONG_AGO_MS => self.left,
                _ => Left::No,
            };
        }
    }

    /// How long ago the last person's input was, at `now`. No more than a day
    /// and one reading, however long it is ([`Self::let_go`]).
    pub fn person_ms_ago(&self, now: u32) -> Option<u64> {
        self.last_person.map(|p| u64::from(ms_since(now, p)))
    }

    /// #5512 — at every reading, behind [`Self::observe`]: what is remembered
    /// does not grow older than [`LONG_AGO_MS`]. Unheld, the last touch turned
    /// into "just now" after 24.8 days, on the computer that nobody sits at,
    /// and a lock a round old was a fresh one.
    ///
    /// Who is leaving has left once their time is up. The clock was read before
    /// that, so what comes now is later.
    pub fn let_go(&mut self, now: u32) {
        if let Some(p) = &mut self.last_person {
            hold(p, now);
        }
        if let Left::Leaving { until } = self.left
            && ms_since(now, until) > 0
        {
            self.left = Left::Gone;
        }
        self.screen.let_go(now);
        self.session.let_go(now);
    }

    /// P1b — one reading, at `now`, of whether the screen is locked or on a
    /// secure desktop. An input at the very tick of the reading that first saw
    /// it counts as before it (the press that locked).
    pub fn observe_lock(&mut self, locked: bool, now: u32) {
        self.let_go(now);
        if let LockChange::Began { .. } = self.screen.read(locked, now) {
            self.left = Left::Leaving { until: now };
        }
    }

    /// #5512 — and the session's OWN lock state, at the same `now`, where it
    /// is known: never a secure desktop, which a UAC prompt is too, and nobody
    /// leaves by one.
    ///
    /// An input up to [`LEAVING_MS`] after the lock was first seen is still
    /// part of leaving. Not where the lock may be much older than its first
    /// reading: a daemon that starts, or a Linux session that connects, with
    /// the screen locked. And not where that input is as close to the lock's
    /// END: whoever changes their mind signs straight back in.
    ///
    /// `controller`: the ticks of the controllers' inputs of the last seconds
    /// ([`Notes`]). A lock that ended with none of them was ended by a person,
    /// who counts as here from that moment ([`Lock::ended_by_a_person`]).
    /// `None` where an end that is read is no proof of one.
    pub fn observe_session_lock(
        &mut self,
        locked: bool,
        now: u32,
        controller: Option<&[Option<u32>]>,
    ) {
        match self.session.read(locked, now) {
            LockChange::Began { seen: true } => {
                self.left = Left::Leaving {
                    until: now.wrapping_add(LEAVING_MS),
                };
            }
            LockChange::Ended(lock) => {
                // Nobody is leaving a screen that is unlocked.
                if let Left::Leaving { .. } = self.left {
                    self.left = Left::Gone;
                }
                let back = |p| {
                    ms_since(now, p) <= LEAVING_MS && ms_since(now, p) < ms_since(now, lock.since)
                };
                if self.last_person.is_some_and(back) {
                    self.left = Left::No;
                }
                if let Some(controller) = controller.filter(|c| lock.ended_by_a_person(now, c)) {
                    self.last_person = Some(now);
                    self.left = Left::No;
                    self.shown_by = "sign_in";
                    self.controller_ms = nearest(now, controller);
                }
            }
            LockChange::Began { seen: false } | LockChange::None => {}
        }
    }

    /// P1b — the screen locked after the person's last input: they left, and
    /// whoever unlocked it since did so as the machine. With no person's input
    /// known this is false: never an empty chair.
    pub fn away_since_lock(&self) -> bool {
        self.last_person.is_some() && self.left != Left::No
    }

    /// #5512 — who is at the screen at `now`, locked or not, for the log:
    /// the answer as it stands at the first reading in a remote-control session
    /// (`in_session`, [`crate::lock_on_end::in_session`]), and then when it has
    /// changed. With no session open nobody asked, and nothing is said.
    pub fn changed(&mut self, now: u32, in_session: bool) -> Option<Verdict> {
        if !in_session {
            self.said = None;
            return None;
        }
        let (ago, away) = (self.person_ms_ago(now), self.away_since_lock());
        let window = crate::lock_on_end::UNATTENDED_AFTER;
        let person = decide(false, ago, away, window) == Presence::Attended;
        if self.said.replace(person) == Some(person) {
            return None;
        }
        let since_lock = |p| {
            let (lock, _) = self.screen.since?;
            Some(i64::from(ms_since(now, lock)) - i64::from(ms_since(now, p)))
        };
        Some(Verdict {
            person,
            by: match (person, away, self.last_person) {
                (true, _, None) => "unknown",
                (true, ..) => self.shown_by,
                (false, true, _) => "lock",
                (false, false, _) => "idle",
            },
            ms_ago: ago,
            controller_ms: self.controller_ms,
            lock_ms: self.last_person.and_then(since_lock),
        })
    }
}

/// How long after the nearest of `notes` it came; below zero, before it.
fn nearest(input: u32, notes: &[Option<u32>]) -> Option<i64> {
    let from = |&n: &u32| tick_delta(input, n);
    notes.iter().flatten().map(from).min_by_key(|ms| ms.abs())
}

/// #3701 — one reading for [`Tracker::observe`]: the idle clock, and the
/// ticks of the machine's inputs, read in THAT order. The input arbiter notes
/// an input before it injects it, so the note of every input the clock shows
/// is there by the time the notes are read. The other way round, the
/// controller's input that landed between the two reads was a person's.
pub fn clock_then_notes<const N: usize>(
    clock: impl FnOnce() -> Option<u32>,
    notes: impl FnOnce(u32) -> [Option<u32>; N],
) -> Option<(u32, [Option<u32>; N])> {
    let input = clock()?;
    Some((input, notes(input)))
}

/// One reading of the idle clock at `now`, with the notes behind it. #5512 —
/// old notes are let go of first, also where no clock answers. `switch`: an
/// input that display match's own mode switch explains ([`ticks_of`]).
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    )),
    allow(dead_code)
)]
fn read_clock(
    now: u32,
    clock: impl FnOnce() -> Option<u32>,
    (controller, keep_busy): (&Notes, &Notes),
    switch: impl FnOnce(u32) -> Option<u32>,
) -> Option<(u32, MachineTicks)> {
    controller.let_go(now);
    keep_busy.let_go(now);
    clock_then_notes(clock, |input| {
        ticks_of(controller, keep_busy, switch(input))
    })
}

/// One reading into the tracker: the idle clock with the notes read behind it
/// ([`clock_then_notes`]), then the lock as it was read. What it gives back is
/// for the log ([`Verdict::say`]) of a remote-control session that is open
/// (`in_session`): nothing while input is on a secure desktop and the session
/// is not locked, for who answers a UAC prompt shows after it.
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "macos", feature = "enigo-input")
    )),
    allow(dead_code)
)]
fn take(
    t: &mut Tracker,
    clock: Option<(u32, MachineTicks)>,
    read: crate::lock_state::LockedOrSecure,
    now: u32,
    in_session: bool,
) -> Option<Verdict> {
    if let Some((input, machine)) = &clock {
        t.observe(*input, machine);
    }
    t.let_go(now);
    // A reading nothing could answer neither locks nor unlocks (FR-164 D3).
    if let Some(held) = read.held() {
        t.observe_lock(held, now);
    }
    if let Some(locked) = session_lock(read) {
        // The lock was read before the notes, so the key that ended it is there.
        let controller = clock.as_ref().map(|(_, m)| &m[..Notes::TICKS]);
        t.observe_session_lock(locked, now, controller);
    }
    // With no session open, `changed` only forgets what it said in the last.
    if read.secure_desktop && in_session {
        return None;
    }
    t.changed(now, in_session)
}

/// This process's own notes: the controller's, and keep busy's.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
static OURS: (&Notes, &Notes) = (
    &crate::keep_busy::REMOTE_INPUTS,
    &crate::keep_busy::OWN_MOVES,
);

#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
static TRACKER: Mutex<Tracker> = Mutex::new(Tracker::new());

/// The OS input clock: Windows' `GetTickCount`, the clock `GetLastInputInfo`
/// reports in. Linux (FR-97 P3e-2) and a Mac (P2d-2b): this process's
/// monotonic clock in milliseconds, plus one so a tick is never the `0` keep
/// busy reads as "none yet"; the X idle clock, or the Mac's HID one, is turned
/// into ticks of it. Elsewhere `0`, which nothing here reads.
pub fn os_tick() -> u32 {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: no arguments, no failure mode.
        unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        static BASE: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        (BASE.elapsed().as_millis() as u32).wrapping_add(1)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

/// FR-97 P3e-2 — Linux: a reading of the X idle clock, as the tick of the last
/// input, held at `prev` while it stays within [`STEADY_MS`] of it. Pure.
pub fn steady(prev: Option<u32>, estimate: u32) -> u32 {
    match prev {
        Some(p) if tick_delta(estimate, p).abs() <= i64::from(STEADY_MS) => p,
        _ => estimate,
    }
}

/// FR-97 P3e-2 — Linux: the X11 session's idle clock, on a connection of its
/// own. `None` until a display answers; tried again at most every
/// [`x11_idle::RETRY`], and never at an Xwayland (#2029).
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
mod x11_idle {
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::screensaver::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    pub const RETRY: Duration = Duration::from_secs(30);

    pub struct Idle {
        conn: RustConnection,
        root: u32,
        last: Option<u32>,
    }

    static IDLE: std::sync::Mutex<Option<Idle>> = std::sync::Mutex::new(None);

    impl Idle {
        fn open() -> Option<Self> {
            let (conn, screen) = x11rb::connect(None)
                .map_err(|e| tracing::info!(%e, "presence: no X connection for the idle clock"))
                .ok()?;
            let root = conn.setup().roots.get(screen)?.root;
            Some(Self {
                conn,
                root,
                last: None,
            })
        }

        fn read(&mut self, now: u32) -> Option<u32> {
            let idle = self
                .conn
                .screensaver_query_info(self.root)
                .ok()?
                .reply()
                .ok()?
                .ms_since_user_input;
            let tick = super::steady(self.last, now.wrapping_sub(idle));
            self.last = Some(tick);
            Some(tick)
        }
    }

    /// Open the clock where there is none, `tried` at most every [`RETRY`].
    /// Not at an Xwayland: one knows at most the input of its own windows (23.2
    /// has no idle clock at all), and the connection could be what starts it
    /// (#2029). That is asked of logind, which can hang: only the sampler's own
    /// thread calls this.
    pub fn follow(tried: &mut Option<Instant>) {
        let is_open = IDLE.lock().unwrap_or_else(|p| p.into_inner()).is_some();
        if is_open || tried.is_some_and(|t| t.elapsed() < RETRY) {
            return;
        }
        *tried = Some(Instant::now());
        if !crate::xwayland::is_xwayland(crate::desktop_brief::kind_now) {
            let opened = Idle::open();
            *IDLE.lock().unwrap_or_else(|p| p.into_inner()) = opened;
        }
    }

    /// The tick of the last input, or `None` when no display answers. A
    /// connection that fails a read is dropped, and [`follow`] opens the next.
    pub fn last_input_tick(now: u32) -> Option<u32> {
        let mut idle = IDLE.lock().unwrap_or_else(|p| p.into_inner());
        let tick = idle.as_mut()?.read(now);
        if tick.is_none() {
            *idle = None;
        }
        tick
    }
}

/// FR-97 P2d-2b — a Mac's "seconds since the last input" as the tick of that
/// input; `None` for what no tick can be made of. #5512 — for any length: held
/// at the clock's 49.7 days, the tick moved on with every reading from there,
/// and each was a person's input. Pure.
#[cfg_attr(
    not(all(target_os = "macos", feature = "enigo-input")),
    allow(dead_code)
)]
fn mac_tick(now: u32, secs: f64) -> Option<u32> {
    (secs.is_finite() && secs >= 0.0).then(|| now.wrapping_sub((secs * 1_000.0) as u64 as u32))
}

/// FR-97 P2d-2b — a Mac: the HID idle clock, read from the session the process
/// runs in (the GUI worker's), turned into a tick of [`os_tick`]'s clock and
/// held steady across the read's own jitter, as X11's is.
#[cfg(all(target_os = "macos", feature = "enigo-input"))]
mod mac_idle {
    use std::sync::Mutex;

    /// `kCGEventSourceStateHIDSystemState`: input only, never the pointer
    /// clamp a display-mode switch makes (measured, FR-97 §8).
    const HID_SYSTEM_STATE: i32 = 1;
    /// `kCGAnyInputEventType`.
    const ANY_INPUT_EVENT: u32 = !0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }

    static LAST: Mutex<Option<u32>> = Mutex::new(None);

    /// The tick of the last input at `now`, `None` when the clock gives no
    /// answer a tick can be made of.
    pub fn last_input_tick(now: u32) -> Option<u32> {
        // SAFETY: a plain getter over constants; no preconditions.
        let secs =
            unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT_EVENT) };
        let read = super::mac_tick(now, secs)?;
        let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
        let tick = super::steady(*last, read);
        *last = Some(tick);
        Some(tick)
    }
}

/// FR-97 P2d-2b — the Mac reading: the HID idle clock, and the session's lock
/// as keep busy's Mac host reads it (`None` outside a GUI session reads as
/// unlocked; a switch there fails on its own, as the root half has no display
/// to switch).
#[cfg(all(target_os = "macos", feature = "enigo-input"))]
fn sample() -> crate::lock_state::LockedOrSecure {
    use crate::lock_state::LockedOrSecure;
    let locked = crate::keep_busy::mac_screen_locked();
    let read = locked.map_or(LockedOrSecure::UNREAD, LockedOrSecure::hint);
    let changed = {
        let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
        let now = os_tick();
        let clock = read_clock(now, || mac_idle::last_input_tick(now), OURS, |_| None);
        let in_session = crate::lock_on_end::in_session();
        take(&mut t, clock, read, os_tick(), in_session)
    };
    if let Some(verdict) = changed {
        verdict.say(read);
    }
    LockedOrSecure::hint(locked.unwrap_or(false))
}

#[cfg(target_os = "windows")]
fn last_input_tick() -> Option<u32> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a stack LASTINPUTINFO with cbSize set, as the API requires.
    (unsafe { GetLastInputInfo(&mut lii) } != 0).then_some(lii.dwTime)
}

/// One reading into the tracker: the idle clock and the lock state. Returns
/// the lock as read, so a caller decides on one reading. FR-164 — the lock
/// from the own state of the session this device shows, a secure desktop from
/// the input desktop (`lock_state::console_lock_or_secure_desktop`, as `caller`).
#[cfg(target_os = "windows")]
fn sample(caller: crate::lock_state::Caller) -> crate::lock_state::LockedOrSecure {
    let read = crate::lock_state::console_lock_or_secure_desktop(caller);
    note(read);
    read
}

/// Windows: the idle clock, and a lock already read, into the tracker.
#[cfg(target_os = "windows")]
fn note(read: crate::lock_state::LockedOrSecure) {
    let changed = {
        let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
        let clock = clock_now();
        let in_session = crate::lock_on_end::in_session();
        take(&mut t, clock, read, os_tick(), in_session)
    };
    if let Some(verdict) = changed {
        verdict.say(read);
    }
}

/// Windows: the idle clock as it stands now, with the notes behind it.
#[cfg(target_os = "windows")]
fn clock_now() -> Option<(u32, MachineTicks)> {
    read_clock(os_tick(), last_input_tick, OURS, |_| None)
}

/// #3316 — Windows: how long ago a person last touched the machine, read now.
/// The idle clock alone, with no lock read, so it answers at once: the input
/// arbiter asks on its own thread. The controllers' input and keep busy's
/// moves are not a person's ([`Tracker`]). `None` where no person's input is
/// known, which is never an empty chair.
#[cfg(target_os = "windows")]
pub fn person_idle() -> Option<Duration> {
    let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((input, machine)) = clock_now() {
        t.observe(input, &machine);
    }
    let now = os_tick();
    t.let_go(now);
    t.person_ms_ago(now).map(Duration::from_millis)
}

/// FR-164 P2a — Windows: one reading from a lock read elsewhere, with no
/// read of its own: `lock_on_end`'s `auto` awaits its own kind's read in
/// flight at a session's start, then this puts the idle clock and that lock
/// into the tracker, as a sample does, and reads who is at the screen. The
/// daemon starts the sampler at its own start, before any session.
#[cfg(target_os = "windows")]
pub fn read_with(lock: crate::lock_state::LockedOrSecure) -> Reading {
    note(lock);
    reading_of(lock)
}

/// Pure, #5512: the session's own word about its lock (WTS, a Mac's session
/// dictionary). `None` where nothing answered, and where only the input
/// desktop's name did: that one names a UAC prompt too.
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "macos", feature = "enigo-input")
    )),
    allow(dead_code)
)]
fn session_lock(read: crate::lock_state::LockedOrSecure) -> Option<bool> {
    use crate::lock_state::LockSource;
    match read.lock.source()? {
        LockSource::Wts | LockSource::Hint => Some(read.lock.is_locked()),
        LockSource::Desktop => None,
    }
}

/// FR-97 P3e-2 — Linux: logind's `LockedHint`, as the session's P3b emitter
/// last read it (every `lock_state::HINT_POLL` while a session is
/// connected). Each ask is a `loginctl` run, so the sampler never asks itself.
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
static LINUX_LOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// FR-97 P3e-2 — Linux: a reading of logind's lock hint, from the session's
/// P3b emitter, into the tracker: a lock seen after the person's last input
/// means they left (FR-108 P1b).
pub fn note_linux_lock_hint(locked: bool) {
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    {
        LINUX_LOCKED.store(locked, std::sync::atomic::Ordering::Relaxed);
        let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
        let now = os_tick();
        t.observe_lock(locked, now);
        // Never "a person signed in" from here (#5512): a `loginctl` that fails
        // or a seat that shows another session reads as unlocked too.
        t.observe_session_lock(locked, now, None);
    }
    #[cfg(not(all(target_os = "linux", feature = "enigo-input")))]
    let _ = locked;
}

/// FR-97 P3e-2 — the Linux reading: the X idle clock, with the lock as the
/// session's emitter last read it ([`note_linux_lock_hint`]).
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
fn sample() -> crate::lock_state::LockedOrSecure {
    let locked = LINUX_LOCKED.load(std::sync::atomic::Ordering::Relaxed);
    let now = os_tick();
    crate::display_match::let_own_switch_go(now);
    // An input inside display match's own mode switch was the switch's: the X
    // server clamping the pointer into a smaller mode moves the idle clock as a
    // person would (FR-97 §8, 0.4.148's release check).
    let switched =
        |input| crate::display_match::own_switch_explains(input, MACHINE_SLACK_MS).then_some(input);
    let read = read_clock(now, || x11_idle::last_input_tick(now), OURS, switched);
    let changed = {
        let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((input, machine)) = read {
            t.observe(input, &machine);
        } else {
            // No clock, so nobody is known: never an empty chair ([`decide`]).
            (t.last_input, t.last_person) = (None, None);
        }
        // The lock too, which only a connected session tells of (#5512).
        let now = os_tick();
        t.let_go(now);
        t.changed(now, crate::lock_on_end::in_session())
    };
    let read = crate::lock_state::LockedOrSecure::hint(locked);
    if let Some(verdict) = changed {
        verdict.say(read);
    }
    read
}

/// One reading for `caller`: Windows reads the lock as that caller (FR-164's
/// kill switch gives each its own); elsewhere the session's hint, whoever asks.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
fn sample_as(caller: crate::lock_state::Caller) -> crate::lock_state::LockedOrSecure {
    #[cfg(target_os = "windows")]
    {
        sample(caller)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = caller;
        sample()
    }
}

/// The sampler runs on this host: Windows, (FR-97 P3e-2) a Linux X11 session
/// whose real display display match can switch, and (P2d-2b) a Mac process
/// inside a GUI session where it can. Not a supervised Mac's root half, which
/// has no session of its own: its sessions run in the worker.
fn samples() -> bool {
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    {
        crate::display_match::x11_offered()
    }
    #[cfg(all(target_os = "macos", feature = "enigo-input"))]
    {
        crate::display_match::mac_offered() && crate::keep_busy::mac_screen_locked().is_some()
    }
    #[cfg(not(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    )))]
    {
        false
    }
}

/// Start the sampler (once per process, where [`samples`]): from here on every
/// move of the idle clock is classified. Called when the worker starts, so a
/// request mid-session can tell the controller's input from a person's.
pub fn start() {
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    ))]
    {
        if !samples() {
            return;
        }
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            // #3473 — Windows: the idle clock alone, which answers at once.
            // Every later move is judged against it, so it is read before a
            // controller can send anything. The first look at the lock is the
            // sampler's: with no processor to spare it takes 5 s, and the
            // daemon's start waited for it.
            #[cfg(target_os = "windows")]
            person_idle();
            #[cfg(not(target_os = "windows"))]
            sample_as(crate::lock_state::Caller::Presence);
            let spawned = std::thread::Builder::new()
                .name("presence".into())
                .spawn(|| {
                    #[cfg(target_os = "windows")]
                    sample_as(crate::lock_state::Caller::Presence);
                    #[cfg(target_os = "linux")]
                    let mut tried = None;
                    loop {
                        #[cfg(target_os = "linux")]
                        x11_idle::follow(&mut tried);
                        std::thread::sleep(SAMPLE_EVERY);
                        sample_as(crate::lock_state::Caller::Presence);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(%e, "presence: the sampler could not start; display match reads every screen as attended");
            }
        });
    }
}

/// #3473 — the sampler's start, and the order of the first readings.
#[cfg(test)]
#[path = "presence_start_tests.rs"]
mod start_tests;

/// FR-164 — one reading, for a decision and its line: who is at the screen,
/// the lock as read (with its words), and how long ago a person last touched
/// the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub presence: Presence,
    pub lock: crate::lock_state::LockedOrSecure,
    /// `None` where no person's input is known: never an empty chair.
    pub person_ms_ago: Option<u64>,
}

/// Pure: who is at the screen, from one reading. FR-164 D3 — a lock nothing
/// could read is read as locked: display match waits for the unlock.
pub fn decided(
    lock: crate::lock_state::LockedOrSecure,
    person_ms_ago: Option<u64>,
    away_since_lock: bool,
) -> Presence {
    decide(
        lock.held().unwrap_or(true),
        person_ms_ago,
        away_since_lock,
        crate::lock_on_end::UNATTENDED_AFTER,
    )
}

/// One reading where the sampler runs ([`samples`]), the lock read as
/// `caller` reads it; `None` elsewhere.
pub fn read_as(caller: crate::lock_state::Caller) -> Option<Reading> {
    if !samples() {
        return None;
    }
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    ))]
    {
        start();
        Some(reading_of(sample_as(caller)))
    }
    #[cfg(not(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    )))]
    {
        let _ = caller;
        None
    }
}

/// One reading from `lock`, as read, and the tracker as it stands.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
fn reading_of(lock: crate::lock_state::LockedOrSecure) -> Reading {
    let (ago, away) = {
        let t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
        (t.person_ms_ago(os_tick()), t.away_since_lock())
    };
    Reading {
        presence: decided(lock, ago, away),
        lock,
        person_ms_ago: ago,
    }
}

/// [`read_as`] for presence's own callers (display match).
pub fn read() -> Option<Reading> {
    read_as(crate::lock_state::Caller::Presence)
}

/// Who is at the screen now. Where nothing [`samples`], nothing is read as
/// empty: `Attended`.
pub fn now() -> Presence {
    read().map_or(Presence::Attended, |r| r.presence)
}

/// #5512 — who is at the screen, on a stand-in computer.
#[cfg(test)]
#[path = "presence_tests.rs"]
pub(crate) mod cells;

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(300);

    /// #3701 — the controller moves the pointer, after two quiet minutes, just
    /// as a reading is made: the arbiter's note, then the input on the clock.
    /// Read in the other order, that input was a person's, display match
    /// handed the screen back, and the click behind the move missed.
    #[test]
    fn an_input_that_lands_during_a_reading_is_still_the_machines() {
        let note = std::cell::Cell::new(None);
        let mut t = Tracker::default();
        t.observe(1_000, &[]);
        let (input, machine) = clock_then_notes(
            || {
                note.set(Some(400_000));
                Some(400_001)
            },
            |_| [note.get(), None],
        )
        .unwrap();
        t.observe(input, &machine);
        assert_eq!(t.person_ms_ago(401_000), Some(400_000));
        assert!(clock_then_notes(|| None, |_| [None]).is_none());
    }

    /// FR-97 P3e-2 — the X server says how long ago, so "now minus that"
    /// moves by each read's latency. Unheld, every reading would be a new
    /// input, a person's, and nobody would ever read as away.
    #[test]
    fn the_x_idle_clock_holds_across_its_own_jitter() {
        assert_eq!(steady(None, 777), 777);
        assert_eq!(steady(Some(10_000), 10_003), 10_000);
        assert_eq!(steady(Some(10_000), 9_990), 10_000);
        assert_eq!(steady(Some(10_000), 10_000 + STEADY_MS), 10_000);
        assert_eq!(steady(Some(10_000), 12_500), 12_500, "a new input");
        assert_eq!(
            steady(Some(u32::MAX - 5), 10),
            u32::MAX - 5,
            "across the wrap"
        );
        // The tracker, fed held readings, sees one input and keeps it.
        let mut t = Tracker::default();
        let mut last = None;
        for jitter in [0u32, 3, 1, 4, 2] {
            let tick = steady(last, 50_000 + jitter);
            last = Some(tick);
            t.observe(tick, &[]);
        }
        assert_eq!(t.person_ms_ago(50_000 + 400_000), Some(400_000));
        assert_eq!(
            decide(false, t.person_ms_ago(450_000), false, WINDOW),
            Presence::Unattended
        );
    }

    /// FR-97 P3e-2 — Linux's tick is a real clock now, and never the `0` that
    /// keep busy reads as "none yet".
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_tick_moves_and_is_never_zero() {
        let a = os_tick();
        std::thread::sleep(Duration::from_millis(20));
        let b = os_tick();
        assert_ne!(a, 0);
        assert!(tick_delta(b, a) >= 15, "{a} → {b}");
    }

    /// #2029 — the X idle clock's sampler starts no X server where the desktop is
    /// a Wayland one, whatever the daemon's environment still says. The person
    /// was last seen a while ago, on the clock of an X server that is gone: with
    /// no clock since, they are not known to be away.
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    #[test]
    fn the_sampler_starts_no_x_server_and_reads_nobody_as_away() {
        let long_ago = 2 * crate::lock_on_end::UNATTENDED_AFTER.as_millis() as u32;
        crate::xwayland::stand_in::sessions(
            "presence::tests::the_sampler_starts_no_x_server_and_reads_nobody_as_away",
            || {
                assert!(samples());
                let seen = os_tick().wrapping_sub(long_ago);
                TRACKER.lock().unwrap().observe(seen, &[]);
                // Two samples: the second waits for its turn.
                let mut tried = None;
                x11_idle::follow(&mut tried);
                x11_idle::follow(&mut tried);
                println!("presence: {:?}.", reading_of(sample()).presence);
            },
            |session| {
                // With a `WAYLAND_DISPLAY` the sampler does not run at all.
                let runs = session.env.iter().all(|(var, _)| *var != "WAYLAND_DISPLAY");
                let connects = usize::from(!session.wayland());
                runs.then_some((connects, "presence: Attended."))
            },
        );
    }

    /// #2029 — on a real X server the sampler's thread opens the clock and reads
    /// it: a person's input is known, as the first reading always is.
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    #[test]
    fn the_sampler_reads_a_real_x_servers_clock() {
        if std::env::var_os("ROOMLERD_TEST_X11").is_none() {
            eprintln!("skipped: ROOMLERD_TEST_X11 is not set");
            return;
        }
        assert!(samples());
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while read().is_none_or(|r| r.person_ms_ago.is_none()) {
            assert!(std::time::Instant::now() < until, "no reading in 20 s");
            std::thread::sleep(SAMPLE_EVERY);
        }
        println!("x11-real: the presence sampler read the X server's idle clock");
    }

    #[test]
    fn locked_wins_over_everything() {
        assert_eq!(decide(true, Some(0), false, WINDOW), Presence::Locked);
        assert_eq!(
            decide(true, Some(10_000_000), false, WINDOW),
            Presence::Locked
        );
        assert_eq!(decide(true, None, false, WINDOW), Presence::Locked);
    }

    #[test]
    fn a_person_inside_the_window_is_attended_and_outside_it_is_not() {
        assert_eq!(decide(false, Some(0), false, WINDOW), Presence::Attended);
        assert_eq!(
            decide(false, Some(299_999), false, WINDOW),
            Presence::Attended
        );
        assert_eq!(
            decide(false, Some(300_000), false, WINDOW),
            Presence::Unattended
        );
        assert_eq!(
            decide(false, Some(3_600_000), false, WINDOW),
            Presence::Unattended
        );
    }

    #[test]
    fn an_unknown_is_never_an_empty_chair() {
        assert_eq!(decide(false, None, false, WINDOW), Presence::Attended);
    }

    /// FR-164 D3, D5 — who is at the screen, from one reading of the lock:
    /// the session's lock, input on a secure desktop, and a lock nothing
    /// could read are each `Locked` (display match waits for the unlock); an
    /// unlocked console leaves it to the person's input.
    #[test]
    fn a_lock_a_secure_desktop_or_no_answer_reads_locked() {
        use crate::lock_state::{LockState, stand_in};
        for lock in [
            stand_in::wts(LockState::Locked),
            stand_in::secure_desktop(),
            stand_in::nothing(false),
            stand_in::nothing(true),
        ] {
            assert_eq!(decided(lock, Some(0), false), Presence::Locked, "{lock:?}");
        }
        let open = stand_in::wts(LockState::Unlocked);
        assert_eq!(decided(open, Some(0), false), Presence::Attended);
        assert_eq!(decided(open, None, false), Presence::Attended);
        assert_eq!(decided(open, Some(3_600_000), false), Presence::Unattended);
        assert_eq!(decided(open, Some(0), true), Presence::Unattended);
    }

    /// FR-164 D3 — the tracker records the session's lock and a secure
    /// desktop as the screen locked (P1b), and never a reading nothing could
    /// answer: that is no lock the person left behind, and no end of one.
    #[test]
    fn a_reading_nothing_answers_is_no_lock_left_behind() {
        use crate::lock_state::{LockState, stand_in};
        let away_after = |reads: &[crate::lock_state::LockedOrSecure]| {
            let mut t = Tracker::default();
            t.observe(1_000, &[]);
            for (n, read) in (1..).zip(reads) {
                take(&mut t, None, *read, 1_000 + 500 * n, false);
            }
            t.away_since_lock()
        };
        let locked = stand_in::wts(LockState::Locked);
        let unlocked = stand_in::wts(LockState::Unlocked);
        assert!(away_after(&[locked]));
        assert!(away_after(&[stand_in::secure_desktop()]));
        assert!(!away_after(&[unlocked]));
        for nothing in [stand_in::nothing(false), stand_in::nothing(true)] {
            assert!(!away_after(&[nothing]));
            assert!(!away_after(&[unlocked, nothing, unlocked]));
            assert!(away_after(&[locked, nothing, unlocked]));
        }
        // #5512 — whose word it is: a UAC prompt is no lock of the session's.
        assert_eq!(session_lock(locked), Some(true));
        assert_eq!(session_lock(unlocked), Some(false));
        assert_eq!(session_lock(stand_in::secure_desktop()), Some(false));
        assert_eq!(session_lock(stand_in::nothing(false)), None);
        assert_eq!(
            session_lock(stand_in::desktop_name(LockState::Locked)),
            None
        );
    }

    #[test]
    fn the_first_reading_is_a_persons() {
        let mut t = Tracker::default();
        // Even if it sits right on a controller injection: nothing proves it
        // was the machine's before the tracker existed.
        t.observe(1_000, &[Some(1_000), None]);
        assert_eq!(t.person_ms_ago(301_000), Some(300_000));
    }

    /// FR-97 P3e-2 — the Linux sampler passes an input inside display match's
    /// own switch as a machine tick: the X server's pointer clamp, not a person.
    #[test]
    fn our_own_display_switch_does_not_move_the_person() {
        let mut t = Tracker::default();
        t.observe(100_000, &[None, None, None]);
        t.observe(400_000, &[None, None, Some(400_000)]);
        assert_eq!(t.person_ms_ago(700_000), Some(600_000));
        // The same move with no switch to explain it is a person's.
        let mut u = Tracker::default();
        u.observe(100_000, &[None, None, None]);
        u.observe(400_000, &[None, None, None]);
        assert_eq!(u.person_ms_ago(700_000), Some(300_000));
    }

    #[test]
    fn machine_input_does_not_move_the_person() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        // The controller injects at 500_000, keep busy moves at 600_000.
        t.observe(500_010, &[Some(500_000), None]);
        t.observe(600_100, &[Some(500_000), Some(600_000)]);
        assert_eq!(
            t.person_ms_ago(700_000),
            Some(699_000),
            "the person's input is still the one at 1_000"
        );
        assert_eq!(
            decide(false, t.person_ms_ago(700_000), false, WINDOW),
            Presence::Unattended
        );
    }

    #[test]
    fn a_person_after_the_machine_is_seen() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        t.observe(500_010, &[Some(500_000), None]);
        // Well past the controller's last injection: a person.
        t.observe(500_600, &[Some(500_000), None]);
        assert_eq!(t.person_ms_ago(501_000), Some(400));
        assert_eq!(
            decide(false, t.person_ms_ago(501_000), false, WINDOW),
            Presence::Attended
        );
    }

    #[test]
    fn the_slack_is_inclusive_and_symmetric() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        // The OS may record the input a little before or after the note.
        t.observe(400_000 - MACHINE_SLACK_MS, &[Some(400_000), None]);
        t.observe(400_000 + MACHINE_SLACK_MS, &[Some(400_000), None]);
        assert_eq!(t.person_ms_ago(400_250), Some(399_250));
        t.observe(400_000 + MACHINE_SLACK_MS + 1, &[Some(400_000), None]);
        assert_eq!(t.person_ms_ago(400_251), Some(0));
    }

    #[test]
    fn the_tick_clock_wraps() {
        let mut t = Tracker::default();
        let before_wrap = u32::MAX - 1_000;
        t.observe(before_wrap, &[None, None]);
        // 2_000 ms later the clock has wrapped past zero.
        let now = before_wrap.wrapping_add(2_000);
        assert_eq!(t.person_ms_ago(now), Some(2_000));
        // A controller injection across the wrap still explains its input.
        let inj = before_wrap.wrapping_add(1_500);
        t.observe(inj.wrapping_add(20), &[Some(inj), None]);
        assert_eq!(t.person_ms_ago(now), Some(2_000));
    }

    /// P1b — the person locks the screen and walks away; the controller
    /// unlocks it by typing the password through the session. The person's
    /// last input came before the lock, so they are away, whatever the window.
    #[test]
    fn a_lock_after_the_persons_last_input_means_away() {
        let mut t = Tracker::default();
        t.observe(10_000, &[None, None]); // the press that locked (Win+L)
        t.observe_lock(true, 10_400); // the sampler sees the lock
        t.observe_lock(true, 10_900);
        // The controller types the password: machine input, not a person's.
        t.observe(60_000, &[Some(60_010), None]);
        t.observe_lock(false, 60_500);
        assert!(t.away_since_lock());
        assert_eq!(
            decide(false, t.person_ms_ago(61_000), t.away_since_lock(), WINDOW),
            Presence::Unattended,
            "the person's last input is 51 s old, inside the window, but before the lock"
        );
    }

    /// P1b — the person unlocks it themselves: their input after the lock
    /// makes them present again.
    #[test]
    fn the_persons_own_unlock_is_the_person() {
        let mut t = Tracker::default();
        t.observe(10_000, &[None, None]);
        t.observe_lock(true, 10_400);
        t.observe(60_000, &[None, None]); // the person types the password
        t.observe_lock(false, 60_500);
        assert!(!t.away_since_lock());
        assert_eq!(
            decide(false, t.person_ms_ago(61_000), t.away_since_lock(), WINDOW),
            Presence::Attended
        );
    }

    /// P1b — a screen already locked when the tracker first looks: its last
    /// input came before that reading, so the person is away once unlocked.
    #[test]
    fn a_lock_seen_at_the_first_reading_counts() {
        let mut t = Tracker::default();
        t.observe_lock(true, 5_000);
        t.observe(4_000, &[None, None]);
        assert!(t.away_since_lock());
    }

    #[test]
    fn no_lock_means_nothing_changes() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        t.observe_lock(false, 2_000);
        assert!(!t.away_since_lock());
        // And with no person's input known, a lock alone is no empty chair.
        let mut u = Tracker::default();
        u.observe_lock(true, 2_000);
        assert!(!u.away_since_lock());
    }

    #[test]
    fn locked_still_wins_over_away() {
        assert_eq!(decide(true, Some(0), true, WINDOW), Presence::Locked);
    }

    #[test]
    fn a_repeated_reading_changes_nothing() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        t.observe(1_000, &[Some(1_000), None]);
        assert_eq!(t.person_ms_ago(2_000), Some(1_000));
    }

    fn code_of(line: &str) -> &str {
        line.split("//").next().unwrap_or("")
    }

    /// FR-108 AC6 — display match tells a person from the controller WITHOUT a
    /// hook, raw input or a keyboard poll, FR-92's rule: each is what a
    /// keylogger looks like to EDR, and a GPO-locked desktop running EDR is in
    /// the acceptance bar. The banned names are assembled at run time, so this
    /// file cannot trip its own scan.
    #[test]
    fn no_keylogger_shaped_api_in_display_match() {
        let sources = [
            ("presence.rs", include_str!("presence.rs")),
            ("display_match.rs", include_str!("display_match.rs")),
        ];
        let banned: Vec<String> = [
            ["SetWindows", "HookEx"],
            ["RegisterRaw", "InputDevices"],
            ["GetRaw", "InputData"],
            ["GetKeyboard", "State"],
            ["GetAsync", "KeyState"],
            // FR-97 P3e-2 — the Linux port reads the X idle clock only: never
            // XRecord, XInput2's event stream or an input device node.
            ["record_enable", "_context"],
            ["xi_select", "_events"],
            ["/dev/input", "/event"],
        ]
        .iter()
        .map(|p| p.concat())
        .collect();
        for (name, src) in sources {
            for (i, line) in src.lines().enumerate() {
                let code = code_of(line);
                for b in &banned {
                    assert!(!code.contains(b.as_str()), "{name}:{}: uses {b}", i + 1);
                }
            }
        }
    }
}
