// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5632 — a viewer, and a Windows display that is off.
//!
//! With the display off some of what a Windows computer shows goes on and some
//! stands still: in one picture a program's clock was right to the second, and the
//! taskbar's stood at the minute the display went off. So no change says that a
//! picture is current; Windows' word "on" alone does. Until then a viewer is told.
//!
//! A session's capture on Windows opens here ([`opening`]) and runs behind a
//! [`DisplayGate`]:
//!
//! | the display | the computer | what happens |
//! |---|---|---|
//! | off, at a session's first capture | locked, or at its sign-in screen | turned on, once |
//! | on | locked, or at its sign-in screen | kept on for as long as a session's capture runs |
//! | off | unlocked | the frames go on as they come, and the viewer is told over them that they may be old ([`WaitFor::DisplayOld`]) |
//! | off | locked, at its sign-in screen, or its lock not known | no frame; the viewer is told ([`WaitFor::DisplayWake`]) |
//! | not known | any | nothing here: as before #5632 |
//!
//! - **One function decides what may go out of a dark display** ([`Now::dark`]).
//! - **A wholly black picture of the dark is none** ([`is_black`]): Desktop
//!   Duplication hands one out as the display goes off. With the display on a
//!   black picture goes out as any.
//! - **A computer that is locked in the dark gives no picture** until the display is
//!   on, and the first picture after the "on" is a new one. Every picture carries
//!   the number of locks in the dark from its capture ([`Locks`]), and one whose
//!   number has moved goes out no more: not from WGC's slot, not from a capture
//!   stage's, and not as the picture that a sender keeps, in whose place the lock
//!   frame comes ([`crate::lock_overlay::cover`]).
//! - **An open that finds no capture in the dark tries again**
//!   ([`opens_in_the_dark`]). Where the per-user worker has Desktop Duplication
//!   alone, a dark display can refuse it until it is on, and a capture that was
//!   given up there never came back, not even with the display.
//! - **Who.** Only an open of [`super::open_async`], which the session pumps
//!   alone make, after the consent. A recording's own open, a smoke run, an
//!   exec, an SSH session and a tunnel open nothing here. Only the SYSTEM
//!   worker wakes and holds: a per-user worker shows a padlock while its
//!   computer is locked, so there is nothing a lit screen would show.
//! - **Once.** A capture that opens beside another, or within
//!   [`REOPENED_WITHIN`] of the last one's end, is a reopen or a second viewer,
//!   and wakes nothing. So a display that goes off in the middle of a session,
//!   switched off by a person for example, stays off. The viewer's own mouse
//!   wakes it, as the mouse at the computer does.
//! - **One hold a process** ([`Keep`]), whatever the number of captures. It
//!   follows the lock: lock, unlock, lock is taken, let go, taken. Windows lets
//!   go of it itself when the process dies.
//! - **The lock** is the daemon's own reading (`lock_state::spawn_monitor`,
//!   every 500 ms, FR-164). It has no word for the sign-in screen with nobody
//!   signed in, so the account of the session is asked beside it, only while
//!   input is not on the person's desktop.
//!
//! `ROOMLERD_WIN_DISPLAY_WAKE=0` turns all of it off. Under
//! `ROOMLERD_MEDIA_WAITING=0` nothing would tell the viewer, so the frames go
//! on as before there; the wake and the hold stay.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use bson::oid::ObjectId;
use tokio::time::Instant;

use super::{
    CaptureArm, CaptureUnavailable, Frame, NO_OUTPUT, OPEN_WAITS, OpenWait, PixelFormat,
    ReopenBackoff, ScreenCapture, TryAgain, WaitFor, pointer,
};

/// A capture that opens this soon after the last one ended is a reopen, or a
/// viewer that came back: it wakes nothing. A pump's own reopen waits 10 s at
/// most ([`super::ReopenBackoff`]), and a viewer's page redials within that.
const REOPENED_WITHIN: Duration = Duration::from_secs(15);

/// How often a dark display is looked at again. What a wake costs the viewer.
const DARK_POLL: Duration = Duration::from_millis(50);

/// An open asks so often whether it finds a capture now, right after the first
/// refusal and with the display on.
const ASK_EVERY: Duration = Duration::from_secs(1);

/// The display is on again after a lock in the dark: the capture is asked only so
/// long after that, when the screen is drawn.
const DRAWN_WITHIN: Duration = Duration::from_millis(500);

/// And so long after it the sender goes on with its covered picture, where no
/// frame came.
const COVERED_AFTER: Duration = Duration::from_secs(1);

/// A lock that is read so soon after the display came on fell into the dark: the
/// lock is read every 500 ms, and not at all while the computer sleeps.
const LOCK_READ_WITHIN: Duration = Duration::from_millis(1500);

/// A duplication that opens so soon after the display came on can begin with a black
/// picture all the same.
const BLACK_AFTER_ON: Duration = Duration::from_secs(5);

/// A frame on the card is read back for [`is_black`] this often, once the dark has
/// given a picture.
const READ_BACK_EVERY: Duration = Duration::from_secs(1);

/// How often an open that found no capture in the dark tries again.
const TRY_AGAIN_EVERY: Duration = Duration::from_secs(5);

/// A session's first open tries for so long, and then says what it found, as
/// before: a viewer that had no picture yet is not left without an answer.
const FIRST_OPEN_WAITS: Duration = Duration::from_secs(60);

/// With the display on again an open tries once a second for so long: a monitor
/// that let go of its link is back a moment after Windows' word.
const LIT_TRIES: Duration = Duration::from_secs(5);

/// An open's wait is told to last so long, and is told again at half of it, as a
/// pump's own (`peer::CaptureWait`).
const WAIT_TOLD_FOR: Duration = Duration::from_secs(60 * 60);

/// What Windows says of the display of this process's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    On,
    Off,
    /// Nothing was said yet, or nothing can be heard.
    Unread,
}

impl Screen {
    /// `GUID_SESSION_DISPLAY_STATUS`'s number. A dimmed display (2) still
    /// shows its picture.
    fn said(state: u32) -> Self {
        match state {
            0 => Self::Off,
            1 | 2 => Self::On,
            _ => Self::Unread,
        }
    }
}

/// Whether the computer is locked, or stands at its sign-in screen: the only
/// two states in which a viewer's session wakes its display or keeps it on.
/// `locked`: FR-164's answer, `None` when nothing could give one, which counts
/// as unlocked. A UAC prompt takes input off the person's desktop too, with
/// the person signed in.
fn guarded(
    locked: Option<bool>,
    input_on_the_persons_desktop: bool,
    nobody_signed_in: impl FnOnce() -> bool,
) -> bool {
    locked == Some(true) || (!input_on_the_persons_desktop && nobody_signed_in())
}

/// What a capture is told when it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Began {
    /// No capture runs, and none ran lately: a session's first, which may wake.
    fresh: bool,
    /// Which run of captures it belongs to ([`Keep::read`]).
    run: u64,
}

/// The captures of this process, and the one hold they share. `H` lets go of
/// the display when it is dropped.
struct Keep<H> {
    captures: usize,
    run: u64,
    ended: Option<Instant>,
    hold: Option<H>,
    /// The sessions that had a picture since a capture last began fresh, and
    /// [`Now::shuts`] at the last one. The track pump's opens name no session, and
    /// count as one.
    had: Vec<(Option<ObjectId>, u32)>,
}

impl<H> Keep<H> {
    const fn new() -> Self {
        Self {
            captures: 0,
            run: 0,
            ended: None,
            hold: None,
            had: Vec::new(),
        }
    }

    fn begin(&mut self, now: Instant) -> Began {
        let fresh = self.captures == 0
            && self
                .ended
                .is_none_or(|at| now.saturating_duration_since(at) >= REOPENED_WITHIN);
        if fresh {
            self.had.clear();
            self.run += 1;
        }
        self.captures += 1;
        Began {
            fresh,
            run: self.run,
        }
    }

    /// A capture of `session` gave a picture.
    fn has_a_picture(&mut self, session: Option<ObjectId>, shuts: u32) {
        self.had.retain(|(had, _)| *had != session);
        self.had.push((session, shuts));
    }

    /// Whether an open of `session` is one of a capture that worked before, and
    /// [`Now::shuts`] at its last picture.
    fn had_a_picture(&self, session: Option<ObjectId>) -> Option<u32> {
        let (_, shuts) = self.had.iter().find(|(had, _)| *had == session)?;
        Some(*shuts)
    }

    /// A capture ended: when, if it was the last one.
    fn end(&mut self, now: Instant) -> Option<Instant> {
        self.captures = self.captures.saturating_sub(1);
        if self.captures > 0 {
            return None;
        }
        self.ended = Some(now);
        self.ended
    }

    /// [`REOPENED_WITHIN`] after the last capture ended `at` that moment: whether
    /// none has begun since. Then the run is over, and lets go.
    fn over(&mut self, at: Instant) -> bool {
        let over = self.captures == 0 && self.ended == Some(at);
        if over {
            self.run += 1;
            self.hold = None;
        }
        over
    }

    /// A reading of the lock for `run`'s captures: held exactly while the
    /// computer is [`guarded`]. One that comes after its run is over takes
    /// nothing.
    fn read(&mut self, run: u64, guarded: bool, take: impl FnOnce() -> Option<H>) {
        if run != self.run {
            return;
        }
        if !guarded {
            self.hold = None;
        } else if self.hold.is_none() {
            self.hold = take();
        }
    }
}

/// What the captures of this process share: [`Keep`], and the watch of the lock
/// (`L`), which ends when it is dropped.
struct Shared<H, L> {
    keep: Keep<H>,
    lock: Option<L>,
}

impl<H: Send + 'static, L: Send + 'static> Shared<H, L> {
    const fn new() -> Mutex<Self> {
        Mutex::new(Self {
            keep: Keep::new(),
            lock: None,
        })
    }

    fn of(shared: &'static Mutex<Self>) -> MutexGuard<'static, Self> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A capture is about to open. The first of a run begins the watch of its
    /// lock, which nobody read since the run before it.
    fn begin(&mut self, words: &Words, watch: impl FnOnce(u64) -> L) -> (Began, &L) {
        let began = self.keep.begin(Instant::now());
        if began.fresh {
            self.lock = None;
        }
        let lock = self.lock.get_or_insert_with(|| {
            words.lock_reads(None);
            watch(began.run)
        });
        (began, lock)
    }

    /// A capture ended. The hold and the watch stay for [`REOPENED_WITHIN`]: a
    /// reopen finds the display as it was. After that nobody reads the lock, and no
    /// dark counts ([`Locks`]).
    fn end(
        shared: &'static Mutex<Self>,
        words: &'static Words,
        now: Instant,
        runtime: &tokio::runtime::Handle,
    ) {
        let Some(at) = Self::of(shared).keep.end(now) else {
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(REOPENED_WITHIN).await;
            let mut shared = Self::of(shared);
            if shared.keep.over(at) {
                shared.lock = None;
                words.lock_reads(None);
            }
        });
    }
}

/// Whether the display is turned on for a capture that opens.
fn wakes(fresh: bool, off: bool, guarded: bool) -> bool {
    fresh && off && guarded
}

/// What the lock reads: whether the computer is locked (`None`: no answer), and
/// whether input is on the person's desktop.
type LockRead = (Option<bool>, bool);

/// The lock, as the dark goes by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lock {
    /// Nothing has read it yet.
    Unread,
    /// Unlocked, with input on the person's desktop.
    Open,
    /// Every other reading, one without an answer too.
    Shut,
}

/// What Windows said of the display last, and the lock.
#[derive(Debug, Clone, Copy)]
struct Now {
    said: u32,
    lock: Lock,
    /// How often the computer was locked with its display off. After each a session
    /// waits for a new picture.
    shuts: u32,
    /// When the display came on again.
    lit: Option<Instant>,
}

impl Now {
    const NOTHING: Self = Self {
        said: u32::MAX,
        lock: Lock::Unread,
        shuts: 0,
        lit: None,
    };

    fn screen(self) -> Screen {
        Screen::said(self.said)
    }

    /// The lock of a display that is off. What goes out of it is decided here
    /// alone: the capture's frames while it is [`Lock::Open`], else nothing.
    fn dark(self) -> Option<Lock> {
        (self.screen() == Screen::Off).then_some(self.lock)
    }
}

struct Words(Mutex<Now>);

/// The words of this process.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
static WORDS: Words = Words::new();

impl Words {
    const fn new() -> Self {
        Self(Mutex::new(Now::NOTHING))
    }

    fn now(&self) -> Now {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Windows' callback.
    fn say(&self, state: u32) {
        self.changes(|now| {
            let was = now.screen();
            now.said = state;
            if was == Screen::Off && now.screen() == Screen::On {
                now.lit = Some(Instant::now());
            }
        });
    }

    /// The lock as it reads now; `None` while nothing has read it.
    fn lock_reads(&self, read: Option<LockRead>) {
        self.changes(|now| {
            now.lock = match read {
                None => Lock::Unread,
                Some((Some(false), true)) => Lock::Open,
                Some(_) => Lock::Shut,
            };
        });
    }

    fn changes(&self, change: impl FnOnce(&mut Now)) {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let before = *now;
        change(&mut now);
        let read_late = (before.lock, now.lock) == (Lock::Open, Lock::Shut)
            && now.lit.is_some_and(|at| at.elapsed() < LOCK_READ_WITHIN);
        let in_the_dark = now.dark() == Some(Lock::Shut) && before.dark() != now.dark();
        if in_the_dark || read_late {
            now.shuts = now.shuts.wrapping_add(1);
            let locks = now.shuts;
            drop(now);
            tracing::info!(
                locks,
                read_late,
                "capture: the computer was locked while its display was off; the first picture after it is on is a new one (#5632)"
            );
        }
    }
}

/// The number of locks in the dark ([`Now::shuts`]), as a picture carries it from its
/// capture. It is read BEFORE the capture is asked, so a lock during the ask counts.
/// While no session listens to the display it never moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Locks(u32);

impl Default for Locks {
    fn default() -> Self {
        Self::now()
    }
}

impl Locks {
    pub(crate) fn now() -> Self {
        Self(words().now().shuts)
    }

    /// Whether the computer was locked in the dark since: a picture that carries this
    /// number goes out no more.
    pub(crate) fn moved(self) -> bool {
        self.differs(Self::now())
    }

    /// Never where nobody is told of a wait: the frames go on as before there.
    pub(crate) fn differs(self, other: Self) -> bool {
        self != other && super::waits_are_told()
    }
}

/// What the cells of a thread say is no other's.
#[cfg(test)]
use tests::words;

#[cfg(not(test))]
fn words() -> &'static Words {
    &WORDS
}

/// What a capture waited for as it was asked last, by the lock of now. A capture
/// stage asks nothing while its gate is shut or its capture opens again, and its
/// reader goes on with the last picture meanwhile, also where the display was on at
/// that ask.
pub(crate) fn by_now(waits: Option<WaitFor>) -> Option<WaitFor> {
    still(waits, words().now().dark(), super::waits_are_told())
}

/// `told`: as a wait that nobody is told of is none (`stage::Facts::moved`).
fn still(waits: Option<WaitFor>, dark: Option<Lock>, told: bool) -> Option<WaitFor> {
    let goes_on = waits.is_none_or(WaitFor::over_a_picture);
    if goes_on && told && dark == Some(Lock::Shut) {
        return Some(WaitFor::DisplayWake);
    }
    waits
}

/// What a gate asks of the host and tells it.
trait Host: Send {
    fn now(&self) -> Now;
    /// The session has a picture of this capture.
    fn has_a_picture(&self, _shuts: u32) {}
}

/// An open's wait in the dark, and the one line at its end, however it ends.
struct Waits {
    since: tokio::time::Instant,
    tries: u32,
    end: &'static str,
}

impl Drop for Waits {
    fn drop(&mut self) {
        tracing::info!(
            after_s = self.since.elapsed().as_secs(),
            tries = self.tries,
            end = self.end,
            "capture: the open no longer waits for the dark display (#5632)"
        );
    }
}

/// One more try of an open, off the runtime's threads. Where nobody waits for it
/// any more, the capture it opens is dropped as it ends.
async fn one_more_try(
    open: impl FnOnce() -> Box<dyn ScreenCapture> + Send + 'static,
) -> Option<Box<dyn ScreenCapture>> {
    let tried = tokio::task::spawn_blocking(move || {
        let _again = TryAgain::begin();
        open()
    });
    tried.await.ok()
}

/// An open that found no capture (`found`) while the display is off. It tries
/// again until one opens, or the display is on and it finds none all the same,
/// which is the answer then. The viewer is told that it waits. It wakes nothing,
/// and it ends with its session: whoever drops it drops the wait.
///
/// - **`had_a_picture`**: the capture of this session worked before, so there is
///   something to wait for, and it waits for as long as the dark lasts. Its viewer
///   has that picture, perhaps with the notice that it may be old. So one more try
///   comes first, and only if that fails too does it hear that there is none.
/// - A session's first open waits [`FIRST_OPEN_WAITS`] at most, and not at all
///   where there is no output ([`NO_OUTPUT`]).
/// - **`again`** opens once more, one at a time: the next try begins when the one
///   before it has answered. `None`: it did not come to its end.
/// - **`late`**: a worker of an open that was given up is still at it. In the dark
///   no try starts another beside it, for that could be one every few seconds all
///   night. With the display on the try is made all the same, as by any open: where
///   WGC hangs, Desktop Duplication has the picture.
async fn opens_in_the_dark<Try>(
    mut found: Box<dyn ScreenCapture>,
    had_a_picture: bool,
    dark: impl Fn() -> bool,
    late: impl Fn() -> bool,
    tell: impl Fn(OpenWait),
    again: impl Fn() -> Try,
) -> Box<dyn ScreenCapture>
where
    Try: Future<Output = Option<Box<dyn ScreenCapture>>>,
{
    let Some(reason) = found.unavailable() else {
        return found;
    };
    if !dark() || (!had_a_picture && reason.detail == NO_OUTPUT) {
        return found;
    }
    tracing::info!(
        detail = %reason.detail,
        had_a_picture,
        "capture: the display is off and no capture opens; the viewer is told, and the open tries again until one does or the display is on (#5632)"
    );
    let now = tokio::time::Instant::now;
    let mut waits = Waits {
        since: now(),
        tries: 0,
        end: "its session ended",
    };
    let mut tried = now();
    let mut told: Option<tokio::time::Instant> = None;
    let mut lit: Option<tokio::time::Instant> = None;
    loop {
        let once_more = had_a_picture && waits.tries == 0;
        if !once_more && told.is_none_or(|at| now() - at >= WAIT_TOLD_FOR / 2) {
            told = Some(now());
            let _ = OPEN_WAITS.try_with(|stage| stage.notify_one());
            let gives_up_in = if had_a_picture {
                WAIT_TOLD_FOR
            } else {
                FIRST_OPEN_WAITS
            };
            tell(OpenWait {
                gives_up_in,
                why: WaitFor::DisplayWake,
            });
        }
        tokio::time::sleep(DARK_POLL).await;
        let was_lit = lit.is_some();
        lit = if dark() { None } else { lit.or(Some(now())) };
        let every = if once_more || lit.is_some() {
            ASK_EVERY
        } else {
            TRY_AGAIN_EVERY
        };
        let just_lit = lit.is_some() && !was_lit;
        if !just_lit && tried.elapsed() < every {
            continue;
        }
        let held_back = lit.is_none() && late();
        if !held_back && let Some(opened) = again().await {
            found = opened;
        }
        tried = now();
        waits.tries += 1;
        if found.unavailable().is_none() {
            waits.end = "a capture opened";
            return found;
        }
        if lit.is_some_and(|at| at.elapsed() >= LIT_TRIES)
            || (!had_a_picture && waits.since.elapsed() >= FIRST_OPEN_WAITS)
        {
            waits.end = "no capture";
            return found;
        }
    }
}

/// Whether no pixel of a picture has a colour. Alpha is left out, and so is what
/// lies behind the width of a row: neither is seen. Each capture that a gate
/// stands before gives BGRA.
fn is_black(frame: &Frame) -> bool {
    let row = frame.width as usize * 4;
    let mut rows = frame.cpu().chunks(frame.stride.max(1) as usize);
    frame.pixel_format == PixelFormat::Bgra
        && rows.all(|line| {
            let mut pixels = line[..line.len().min(row)].chunks_exact(4);
            pixels.all(|pixel| pixel[..3] == [0; 3])
        })
}

/// When the display came on last.
pub(super) fn lit() -> Option<Instant> {
    words().now().lit
}

/// A capture failed while [`lit`] read `was`: `wait` until it is opened again, or
/// until the display comes on, but never less than the ladder's first step, so a
/// display that flickers opens none faster.
pub(super) async fn rest(wait: Duration, was: Option<Instant>) {
    let until = Instant::now() + wait;
    tokio::time::sleep(wait.min(ReopenBackoff::FLOOR)).await;
    while lit() == was && Instant::now() < until {
        tokio::time::sleep(DARK_POLL).await;
    }
}

/// Whether a duplication is not to be trusted with a black picture: the display is
/// off, or came on less than [`BLACK_AFTER_ON`] ago.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn off_lately() -> bool {
    let now = words().now();
    now.screen() == Screen::Off || now.lit.is_some_and(|at| at.elapsed() < BLACK_AFTER_ON)
}

/// Whether a duplication's picture is none: a wholly black one of a display that is
/// off, or its `first` one where the display just came on.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn is_none(frame: &Frame, first: bool) -> bool {
    (first && off_lately() || words().now().screen() == Screen::Off) && is_black(frame)
}

/// A session's capture, and what may go out of it while the display is off
/// ([`Now::dark`]). It says what the viewer is to be told ([`ScreenCapture::waits_for`]).
pub(crate) struct DisplayGate {
    inner: Box<dyn ScreenCapture>,
    /// It owns what the gate keeps of this module, so that ends with the
    /// capture.
    host: Box<dyn Host>,
    /// As it was read last.
    last: Now,
    /// When the capture gave this dark's last picture that was seen to have a
    /// colour.
    drew: Option<Instant>,
    /// Ask the capture once under a lock in the dark, for nobody: a duplication that
    /// died with the lock fails there, so its open waits in the dark and the viewer
    /// hears of it then, not half a second after the "on". What that ask gives goes to
    /// nobody. That the first picture after the "on" is a new one is not its doing
    /// ([`Locks`]).
    holds: bool,
    /// [`Now::shuts`] at the last picture of the session.
    picture: Option<u32>,
    /// Since when the display is on after a lock in the dark, until the first
    /// frame.
    lit: Option<Instant>,
}

impl DisplayGate {
    /// `picture`: [`Keep::had_a_picture`].
    fn new(inner: Box<dyn ScreenCapture>, host: Box<dyn Host>, picture: Option<u32>) -> Self {
        let last = Now {
            shuts: picture.unwrap_or(host.now().shuts),
            ..Now::NOTHING
        };
        let holds = host.now().dark() != Some(Lock::Shut);
        Self {
            inner,
            host,
            last,
            drew: None,
            holds,
            picture,
            lit: None,
        }
    }

    /// Whether the dark was locked at `before`, or any time since: also where
    /// nobody asked while it was.
    fn locked_since(before: Now, now: Now) -> bool {
        now.shuts != before.shuts || before.dark() == Some(Lock::Shut)
    }

    fn reads(&mut self) -> Now {
        let now = self.host.now();
        let before = std::mem::replace(&mut self.last, now);
        let locked = Self::locked_since(before, now);
        if now.dark() != before.dark() || now.shuts != before.shuts {
            let rung = self.inner.rung();
            match now.dark() {
                Some(Lock::Open) => tracing::info!(
                    rung,
                    "capture: the display is off and the computer unlocked; its frames go on, and the viewer is told that they may be old (#5632)"
                ),
                Some(lock) => tracing::info!(
                    rung,
                    ?lock,
                    "capture: the display is off and the computer does not read as unlocked; no frame goes out until it is on, and the viewer is told (#5632)"
                ),
                None => {
                    tracing::info!(rung, "capture: the display is no longer dark (#5632)");
                }
            }
            self.lit = (now.dark().is_none() && locked).then(Instant::now);
            self.drew = None;
        }
        now
    }

    /// Whether this frame of a dark display shows something.
    fn shows(&mut self, frame: &Frame, on_the_card: bool) -> bool {
        let seen = |at: Instant| at.elapsed() < READ_BACK_EVERY;
        if on_the_card && self.drew.is_some_and(seen) {
            return true;
        }
        let shows = !is_black(frame);
        if shows {
            self.drew = Some(Instant::now());
        }
        shows
    }

    async fn next(&mut self) -> Result<Option<Frame>> {
        let before = self.reads();
        let dark = before.dark();
        if dark == Some(Lock::Shut) {
            if std::mem::take(&mut self.holds) {
                self.inner.next_frame().await?;
            }
            return Ok(None);
        }
        self.holds = true;
        // Not read yet: the capture keeps what it has.
        let rests = self.lit.is_some_and(|at| at.elapsed() < DRAWN_WITHIN);
        if dark == Some(Lock::Unread) || rests {
            return Ok(None);
        }
        let Some(frame) = self.inner.next_frame().await? else {
            return Ok(None);
        };
        // Read again: a lock that came meanwhile counts, one that is over too.
        let now = self.reads();
        let goes_out = now.shuts == before.shuts
            && match now.dark() {
                None => true,
                Some(Lock::Open) => self.shows(&frame, frame.is_on_the_card()),
                Some(_) => false,
            };
        if !goes_out {
            return Ok(None);
        }
        self.lit = None;
        if self.picture != Some(now.shuts) {
            self.picture = Some(now.shuts);
            self.host.has_a_picture(now.shuts);
        }
        Ok(Some(frame))
    }
}

#[async_trait::async_trait]
impl ScreenCapture for DisplayGate {
    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let got = self.next().await;
        // The sender asks again at once under this wait.
        if matches!(got, Ok(None)) && self.waits_for() == Some(WaitFor::DisplayWake) {
            tokio::time::sleep(DARK_POLL).await;
        }
        got
    }

    fn waits_for(&self) -> Option<WaitFor> {
        let now = self.host.now();
        match now.dark() {
            Some(Lock::Open) if self.picture == Some(now.shuts) => Some(WaitFor::DisplayOld),
            Some(_) => Some(WaitFor::DisplayWake),
            None if Self::locked_since(self.last, now)
                || self.lit.is_some_and(|at| at.elapsed() < COVERED_AFTER) =>
            {
                Some(WaitFor::DisplayWake)
            }
            None => self.inner.waits_for(),
        }
    }

    // The rest is the capture's own, each handed on by name
    // (`the_gate_hands_on_every_question_of_the_trait`).
    fn monitor_count(&self) -> u8 {
        self.inner.monitor_count()
    }
    fn set_output_cap(&mut self, target: Option<(u32, u32)>) {
        self.inner.set_output_cap(target);
    }
    fn set_target_fps(&mut self, fps: u32) {
        self.inner.set_target_fps(fps);
    }
    fn paced_by_stage(&self) -> bool {
        self.inner.paced_by_stage()
    }
    fn backend(&self) -> &'static str {
        self.inner.backend()
    }
    fn rung(&self) -> &'static str {
        self.inner.rung()
    }
    fn refresh_hz(&self) -> Option<u16> {
        self.inner.refresh_hz()
    }
    fn frames_unchanged(&self) -> u64 {
        self.inner.frames_unchanged()
    }
    fn readback_totals(&self) -> Option<(u64, u64)> {
        self.inner.readback_totals()
    }
    fn unavailable(&self) -> Option<&CaptureUnavailable> {
        self.inner.unavailable()
    }
    fn recorded_pointer(&mut self) -> pointer::RecordedPointer {
        self.inner.recorded_pointer()
    }
    fn arm(&self) -> Option<CaptureArm> {
        self.inner.arm()
    }
}

#[cfg(target_os = "windows")]
pub(crate) use win::opening;

#[cfg(target_os = "windows")]
mod win {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use bson::oid::ObjectId;
    use tokio::sync::watch;
    use tokio_util::sync::{CancellationToken, DropGuard};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, POWERBROADCAST_SETTING,
        PowerSettingRegisterNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;
    use windows_sys::core::GUID;

    use super::{
        DisplayGate, Host, Now, Screen, ScreenCapture, Shared, WORDS, guarded, one_more_try,
        opens_in_the_dark, wakes,
    };
    use crate::capture::OnOpenWait;
    use crate::lock_state::{LockState, Observed};
    use crate::power::ScreenHold;

    /// The process's first open waits this long for Windows' first word on the
    /// display, which follows the registration at once.
    const FIRST_WORD_WITHIN: Duration = Duration::from_millis(300);
    /// How long a session's first open waits for the lock's reading, only
    /// while the display is off.
    const LOCK_WITHIN: Duration = Duration::from_secs(1);
    /// How long it then waits for the display it turned on, so that the
    /// capture opens on a lit one: Desktop Duplication is refused on a dark
    /// one, and the capture starts on GDI. Windows said "on" within 66 ms in
    /// the lab; a host where it never does waits this long once.
    const LIT_WITHIN: Duration = Duration::from_millis(500);
    /// The steps of those waits.
    const STEP: Duration = Duration::from_millis(10);
    /// How soon the sign-in screen is asked about again while it is not
    /// answered: no lock reading moves when a person has just signed out.
    const ASK_AGAIN: Duration = Duration::from_secs(2);

    /// `GUID_SESSION_DISPLAY_STATUS`: the display of this process's session. A
    /// worker in the console session hears the console's; one in a Remote
    /// Desktop session hears its own, where the console's may well be off.
    const SESSION_DISPLAY: GUID = GUID::from_u128(0x2b84c20e_ad23_4ddf_93db_05ffbd7efca5);

    /// Windows calls this on a thread of its own, at the registration and at
    /// each change.
    unsafe extern "system" fn on_display(
        _context: *const c_void,
        _kind: u32,
        setting: *const c_void,
    ) -> u32 {
        // SAFETY: for a power setting Windows passes a POWERBROADCAST_SETTING
        // that is valid for the call. `Data` is `DataLength` bytes long and
        // not aligned for a u32.
        unsafe {
            let setting = setting.cast::<POWERBROADCAST_SETTING>();
            if !setting.is_null() && (*setting).DataLength >= 4 {
                let data = std::ptr::addr_of!((*setting).Data).cast::<u32>();
                WORDS.say(data.read_unaligned());
            }
        }
        0
    }

    /// Hear of the display from now on, for the life of the process. On a
    /// thread of its own, as the sleep notice's registration is (#3473): the
    /// power service can take its time to answer one.
    fn listen() {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            let spawned = std::thread::Builder::new()
                .name("display-notice".into())
                .spawn(|| {
                    register();
                    loop {
                        std::thread::park();
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(%e, "capture: no thread to hear of the display with (#5632)");
            }
        });
    }

    fn register() {
        // Both live as long as the registration, the process's life: leaked on
        // purpose.
        let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
            Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(on_display),
                Context: std::ptr::null_mut(),
            }));
        let mut registration: *mut c_void = std::ptr::null_mut();
        // SAFETY: the GUID and `params` outlive the call and the
        // registration, and `registration` is a valid out pointer.
        let rc = unsafe {
            PowerSettingRegisterNotification(
                &SESSION_DISPLAY,
                DEVICE_NOTIFY_CALLBACK,
                std::ptr::from_mut(params) as HANDLE,
                &mut registration,
            )
        };
        if rc != 0 {
            tracing::warn!(
                rc,
                "capture: Windows does not say whether the display is on; a dark one reads as before (#5632)"
            );
        }
    }

    async fn until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + within;
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            tokio::time::sleep(STEP).await;
        }
    }

    /// The lock as it was read last; the guard ends the watch.
    type Lock = (watch::Receiver<Option<Observed>>, DropGuard);

    static SHARED: Mutex<Shared<ScreenHold, Lock>> = Shared::new();

    fn shared() -> MutexGuard<'static, Shared<ScreenHold, Lock>> {
        Shared::of(&SHARED)
    }

    /// One capture of a session, from before its open to its drop.
    pub(crate) struct Opening {
        session: Option<ObjectId>,
        lock: watch::Receiver<Option<Observed>>,
        /// Off only under `ROOMLERD_MEDIA_WAITING=0`.
        tells: bool,
        system: bool,
        /// The one it opened on: a capture can be dropped on a thread of its own.
        runtime: tokio::runtime::Handle,
    }

    impl Drop for Opening {
        fn drop(&mut self) {
            Shared::end(&SHARED, &WORDS, super::Instant::now(), &self.runtime);
        }
    }

    impl Opening {
        /// The capture that was opened, behind its gate. One that captures
        /// nothing (`NoopCapture`) says why itself, and has no gate.
        pub(crate) fn gate(self, capture: Box<dyn ScreenCapture>) -> Box<dyn ScreenCapture> {
            if capture.unavailable().is_some() {
                return capture;
            }
            let had = shared().keep.had_a_picture(self.session);
            Box::new(DisplayGate::new(capture, Box::new(self), had))
        }

        /// [`opens_in_the_dark`], for an open that found no capture. Not in the
        /// SYSTEM worker: it keeps a lit display on while it is here
        /// ([`Keep::read`]), and GDI gives it a picture in the dark.
        pub(crate) async fn or_later(
            &self,
            found: Box<dyn ScreenCapture>,
            on_wait: OnOpenWait,
            open: impl Fn() -> Box<dyn ScreenCapture> + Clone + Send + 'static,
        ) -> Box<dyn ScreenCapture> {
            let had = shared().keep.had_a_picture(self.session).is_some();
            let may_wait = self.tells && !self.system;
            let dark = move || may_wait && WORDS.now().screen() == Screen::Off;
            #[cfg(feature = "wgc-capture")]
            let late = crate::capture::wgc_backend::a_worker_is_late;
            #[cfg(not(feature = "wgc-capture"))]
            let late = || false;
            let again = move || one_more_try(open.clone());
            opens_in_the_dark(found, had, dark, late, on_wait, again).await
        }
    }

    impl Host for Opening {
        fn now(&self) -> Now {
            if self.tells {
                WORDS.now()
            } else {
                Now::NOTHING
            }
        }

        fn has_a_picture(&self, shuts: u32) {
            shared().keep.has_a_picture(self.session, shuts);
        }
    }

    /// A capture of `session` is about to open. `None` under the kill switch.
    pub(crate) async fn opening(session: Option<ObjectId>) -> Option<Opening> {
        if !tunnel_core::env::flag("WIN_DISPLAY_WAKE", true) {
            return None;
        }
        listen();
        let system = is_system_worker();
        let (opening, fresh) = {
            let mut shared = shared();
            let (began, (lock, _)) = shared.begin(&WORDS, |run| {
                let (tell, lock) = watch::channel(None);
                let end = CancellationToken::new();
                tokio::spawn(watch_the_lock(system, run, end.clone(), tell));
                (lock, end.drop_guard())
            });
            let opening = Opening {
                session,
                lock: lock.clone(),
                tells: crate::capture::waits_are_told(),
                system,
                runtime: tokio::runtime::Handle::current(),
            };
            (opening, began.fresh)
        };
        static WAITED: AtomicBool = AtomicBool::new(false);
        if !WAITED.swap(true, Ordering::AcqRel) {
            until(FIRST_WORD_WITHIN, || WORDS.now().screen() != Screen::Unread).await;
        }
        if system && fresh && WORDS.now().screen() == Screen::Off {
            until(LOCK_WITHIN, || opening.lock.borrow().is_some()).await;
            let seen = *opening.lock.borrow();
            let guarded = match seen {
                Some(seen) => is_guarded(seen).await,
                None => false,
            };
            if wakes(fresh, WORDS.now().screen() == Screen::Off, guarded) {
                let asked = Instant::now();
                let taken = crate::power::wake_display();
                let on = until(LIT_WITHIN, || WORDS.now().screen() == Screen::On).await;
                tracing::info!(
                    taken,
                    on,
                    after_ms = asked.elapsed().as_millis() as u64,
                    "capture: the display was off and the computer locked, or at its sign-in screen; turned on for a viewer (#5632)"
                );
            } else {
                tracing::info!(
                    "capture: the display is off and the computer does not read as locked; it is not woken, and the viewer is told (#5632)"
                );
            }
        }
        Some(opening)
    }

    /// This worker is the SYSTEM one in the console session, read as
    /// `open_with` reads it.
    fn is_system_worker() -> bool {
        #[cfg(feature = "system-context")]
        {
            use crate::system_context::worker_role::{WorkerRole, probe_self};
            matches!(probe_self(), Ok(WorkerRole::SystemContext))
        }
        #[cfg(not(feature = "system-context"))]
        {
            false
        }
    }

    /// [`guarded`] on a reading. The account is asked off the runtime's
    /// threads: the session manager can answer slowly.
    async fn is_guarded(seen: Observed) -> bool {
        let locked = seen.console.state().map(|s| s == LockState::Locked);
        let on_desktop = !seen.desktop_locked();
        if locked == Some(true) || on_desktop {
            return guarded(locked, on_desktop, || false);
        }
        let nobody = tokio::task::spawn_blocking(nobody_signed_in)
            .await
            .unwrap_or(false);
        guarded(locked, on_desktop, || nobody)
    }

    /// `false` too when it cannot be told.
    fn nobody_signed_in() -> bool {
        #[cfg(feature = "system-context")]
        {
            crate::system_context::user_profile::nobody_signed_in()
        }
        #[cfg(not(feature = "system-context"))]
        {
            false
        }
    }

    /// Follow the lock while captures run: each reading goes to them, and a
    /// SYSTEM worker's hold follows it.
    async fn watch_the_lock(
        system: bool,
        run: u64,
        end: CancellationToken,
        tell: watch::Sender<Option<Observed>>,
    ) {
        let follow = async {
            let (mut lock, _monitor) = crate::lock_state::spawn_monitor(&end).await;
            loop {
                let seen = *lock.borrow_and_update();
                let locked = seen.console.state().map(|s| s == LockState::Locked);
                WORDS.lock_reads(Some((locked, !seen.desktop_locked())));
                let _ = tell.send(Some(seen));
                let guarded = system && is_guarded(seen).await;
                if system {
                    // Taken on this thread and under the lock: a power request
                    // is the kernel's own object, and no service answers it
                    // (the registration above asks one).
                    shared().keep.read(run, guarded, ScreenHold::take);
                }
                let ask_again = system && !guarded && seen.desktop_locked();
                tokio::select! {
                    biased;
                    moved = lock.changed() => if moved.is_err() { return },
                    _ = tokio::time::sleep(ASK_AGAIN), if ask_again => {}
                }
            }
        };
        tokio::select! {
            biased;
            _ = end.cancelled() => return,
            _ = follow => {}
        }
        // The monitor ended before the captures did: the lock is not known any
        // more. Nothing is held for it, and nothing goes out of a dark display.
        WORDS.lock_reads(Some((None, false)));
        let _ = tell.send(None);
        shared().keep.read(run, false, || None);
    }
}

#[cfg(test)]
pub(crate) use tests::{all_of_it_goes_by, words_are_mine};

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::capture::{Damage, PixelFormat};

    /// What the capture behind the gate answers, set by the cell. It starts as
    /// GDI on a dark display: a frame on every ask, and the same one.
    struct Screenful {
        asked: u32,
        /// What its pixels are made of.
        picture: u8,
        frame: bool,
        /// A frame on the next ask alone, and the number it carries: Desktop
        /// Duplication's when something changed, or the one that WGC keeps for its next
        /// ask, and hands out only while that number stands (`SharedSlot::take`).
        once: Option<Locks>,
        words: Arc<Words>,
        /// What happens while the next ask runs.
        meanwhile: Option<Box<dyn FnOnce() + Send>>,
        fails: bool,
        /// How long an ask takes.
        takes: Duration,
    }

    struct Fake(Arc<Mutex<Screenful>>);

    fn picture(of: u8, number: u32) -> Frame {
        let (width, height) = (128u32, 72u32);
        Frame {
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra,
            data: vec![of; (width * height * 4) as usize].into(),
            monotonic_us: u64::from(number),
            monitor: 0,
            damage: Damage::Tracked(Vec::new()),
            source: None,
        }
    }

    #[async_trait::async_trait]
    impl ScreenCapture for Fake {
        async fn next_frame(&mut self) -> Result<Option<Frame>> {
            let takes = self.0.lock().unwrap().takes;
            tokio::time::sleep(takes).await;
            let mut s = self.0.lock().unwrap();
            s.asked += 1;
            if let Some(meanwhile) = s.meanwhile.take() {
                meanwhile();
            }
            if s.fails {
                anyhow::bail!("the duplication is refused");
            }
            let now = Locks(s.words.now().shuts);
            let once = s.once.take_if(|locks| *locks == now).is_some();
            Ok((s.frame || once).then(|| picture(s.picture, s.asked)))
        }
        fn monitor_count(&self) -> u8 {
            1
        }
        fn refresh_hz(&self) -> Option<u16> {
            Some(60)
        }
    }

    thread_local!(static MINE: Cell<&'static Words> = Cell::new(Box::leak(Box::new(Words::new()))));

    /// What [`by_now`], [`is_none`] and [`Locks`] read on this thread.
    pub(super) fn words() -> &'static Words {
        MINE.get()
    }

    /// [`words`], for other modules' cells, until it is dropped.
    pub(crate) struct Mine;

    pub(crate) fn words_are_mine() -> Mine {
        Mine
    }

    impl Mine {
        #[allow(dead_code)] // The Windows cells' (`system_context::capture_pump`).
        pub(crate) fn display(&self, on: bool) {
            words().say(if on { ON } else { OFF });
        }

        pub(crate) fn locked_in_the_dark(&self) {
            words().lock_reads(LOCKED);
            words().say(OFF);
        }

        /// All of it, and nobody asked for a picture meanwhile.
        pub(crate) fn off_locked_and_on(&self) {
            all_of_it_goes_by();
        }

        /// For another thread, which reads these words from then on: a capture stage's,
        /// by its capture.
        pub(crate) fn elsewhere(&self) -> Box<dyn Fn() + Send + Sync> {
            let mine = words();
            Box::new(move || MINE.set(mine))
        }
    }

    /// [`Mine::off_locked_and_on`], for a fake that does it while it is asked.
    pub(crate) fn all_of_it_goes_by() {
        off_locked_and_on(words());
    }

    fn off_locked_and_on(words: &Words) {
        words.say(OFF);
        words.lock_reads(LOCKED);
        words.say(ON);
    }

    impl Drop for Mine {
        fn drop(&mut self) {
            words().changes(|now| *now = Now::NOTHING);
        }
    }

    impl Host for Arc<Words> {
        fn now(&self) -> Now {
            Words::now(self)
        }
    }

    struct Rig {
        gate: DisplayGate,
        /// What Windows says, as its callback would.
        words: Arc<Words>,
        screen: Arc<Mutex<Screenful>>,
    }

    impl Rig {
        fn new(lock: Option<LockRead>, said: u32) -> Self {
            let words = Arc::new(Words::new());
            words.lock_reads(lock);
            words.say(said);
            Self::beside(words, None)
        }

        /// Another capture of the same process. `picture`: the session had one.
        fn beside(words: Arc<Words>, picture: Option<u32>) -> Self {
            let screen = Arc::new(Mutex::new(Screenful {
                asked: 0,
                picture: 7,
                frame: true,
                once: None,
                words: words.clone(),
                meanwhile: None,
                fails: false,
                takes: Duration::from_millis(16),
            }));
            let host = Box::new(words.clone());
            Self {
                gate: DisplayGate::new(Box::new(Fake(screen.clone())), host, picture),
                words,
                screen,
            }
        }

        /// Desktop Duplication, which the pump has a picture of, and which has
        /// nothing new.
        async fn silent(lock: Option<LockRead>) -> Self {
            let mut r = Self::new(lock, ON);
            assert!(r.gate.next_frame().await.expect("no error").is_some());
            r.screen().frame = false;
            r
        }

        fn screen(&self) -> std::sync::MutexGuard<'_, Screenful> {
            self.screen.lock().unwrap()
        }

        /// It has this picture for the next ask, and for no other.
        fn holds(&self, picture: u8) {
            let locks = Locks(self.words.now().shuts);
            let mut s = self.screen();
            (s.picture, s.once) = (picture, Some(locks));
        }

        /// Ask as a pump does, for `secs` of time: what its frames were made of.
        /// After each answer the gate says `waits`.
        async fn shows(&mut self, secs: f32, waits: Option<WaitFor>) -> Vec<u8> {
            let until = Instant::now() + Duration::from_secs_f32(secs);
            let mut frames = Vec::new();
            while Instant::now() < until {
                let got = self.gate.next_frame().await.expect("no error");
                frames.extend(got.map(|frame| frame.cpu()[0]));
                assert_eq!(self.gate.waits_for(), waits, "after {frames:?}");
            }
            frames
        }

        /// Ask until a frame comes: it, and how long it took. No empty before it
        /// lets the pump send its own last picture.
        async fn next_picture(&mut self) -> (u8, Duration) {
            let from = Instant::now();
            loop {
                if let Some(frame) = self.gate.next_frame().await.expect("no error") {
                    return (frame.cpu()[0], from.elapsed());
                }
                assert_eq!(self.gate.waits_for(), WAKE, "{:?}", from.elapsed());
                assert!(from.elapsed() < Duration::from_secs(60), "no picture");
            }
        }
    }

    const OFF: u32 = 0;
    const ON: u32 = 1;
    const UNLOCKED: Option<LockRead> = Some((Some(false), true));
    const LOCKED: Option<LockRead> = Some((Some(true), false));
    /// Every reading that is not unlocked: locked, a UAC prompt or the sign-in
    /// screen, and no answer.
    const SHUT: [Option<LockRead>; 4] = [
        LOCKED,
        Some((Some(false), false)),
        Some((None, true)),
        Some((None, false)),
    ];
    const OLD: Option<WaitFor> = Some(WaitFor::DisplayOld);
    const WAKE: Option<WaitFor> = Some(WaitFor::DisplayWake);
    const NONE: [u8; 0] = [];

    /// An unlocked computer whose display is off, for five minutes in which a
    /// clock ticks: each frame goes out as the capture gives it, at the capture's
    /// own rate, and the viewer is told over every one that it may be old. No
    /// change ends that, for the taskbar's clock stood still beside one that went
    /// on. Windows' "on" does, with the next frame. At a session's start, and in
    /// the middle of one.
    ///
    /// Red: a look a second, a change taken for a proof, as before this cell.
    #[tokio::test(start_paused = true)]
    async fn an_unlocked_dark_computers_frames_go_on_under_the_word() {
        for lit_before in [false, true] {
            let mut r = Rig::new(UNLOCKED, if lit_before { ON } else { OFF });
            if lit_before {
                assert!(r.shows(1.0, None).await.len() > 50);
                r.words.say(OFF);
            }
            for second in 0..300u32 {
                let tick = 1 + (second % 200) as u8;
                r.screen().picture = tick;
                let frames = r.shows(1.0, OLD).await;
                assert!(
                    (55..=65).contains(&frames.len()),
                    "{} a second",
                    frames.len()
                );
                assert!(frames.iter().all(|f| *f == tick), "as they come");
            }
            let frame = r.gate.next_frame().await.expect("no error").expect("one");
            let asked = r.screen().asked;
            assert_eq!(frame.monotonic_us, u64::from(asked), "none is left out");
            assert!(matches!(frame.damage, Damage::Tracked(_)), "nor changed");
            r.words.say(ON);
            assert!(!r.shows(1.0, None).await.is_empty());
        }
    }

    /// Desktop Duplication gives one picture and then nothing. The word stands
    /// over that one, for as long as the dark lasts, and holds nothing back. One
    /// that the viewer had before the dark is as good. The display comes on, and
    /// nothing moves: the word is over all the same.
    ///
    /// Red: the wait without a picture there, or kept until a frame comes.
    #[tokio::test(start_paused = true)]
    async fn a_silent_capture_leaves_the_viewer_the_picture_it_has() {
        let mut r = Rig::new(UNLOCKED, OFF);
        r.screen().frame = false;
        assert_eq!(r.shows(30.0, WAKE).await, NONE, "none yet, and it says so");
        r.holds(8);
        assert_eq!(r.next_picture().await.0, 8);
        assert_eq!(r.shows(600.0, OLD).await, NONE);
        r.words.say(ON);
        assert_eq!(r.shows(10.0, None).await, NONE);

        let mut r = Rig::silent(UNLOCKED).await;
        r.words.say(OFF);
        assert_eq!(r.shows(600.0, OLD).await, NONE);

        // Opened again in the same dark, and the session had its picture.
        let mut next = Rig::beside(r.words.clone(), r.gate.picture);
        next.screen().frame = false;
        assert_eq!(next.shows(30.0, OLD).await, NONE);
    }

    /// A still dark screen costs all night what a still lit one costs, and what it
    /// cost without the gate: as many asks of the capture, and no frame. So its
    /// sender makes the same keepalives of it.
    ///
    /// Red: a rest or a second ask of the gate under the word.
    #[tokio::test(start_paused = true)]
    async fn a_still_dark_screen_costs_what_it_did_without_the_gate() {
        let mut r = Rig::silent(UNLOCKED).await;
        let mut asks = Vec::new();
        for (said, waits) in [(ON, None), (OFF, OLD)] {
            r.words.say(said);
            let before = r.screen().asked;
            assert_eq!(r.shows(600.0, waits).await, NONE);
            asks.push(r.screen().asked - before);
        }
        let (from, before) = (Instant::now(), r.screen().asked);
        while from.elapsed() < Duration::from_secs(600) {
            assert!(r.gate.inner.next_frame().await.expect("no error").is_none());
        }
        asks.push(r.screen().asked - before);
        assert!(asks[0] > 600, "{asks:?}");
        assert_eq!(asks, [asks[0]; 3]);
    }

    /// Locked, at the sign-in screen, or with no answer on the lock: nothing goes
    /// out of a dark display, whatever changes on it, and the viewer hears what it
    /// waits for. The capture is not even asked, so one that is refused there is
    /// not opened again and again all night. At "on" the frames go on.
    ///
    /// Red: a change that lets the frames go on, as before this cell.
    #[tokio::test(start_paused = true)]
    async fn nothing_goes_out_of_a_dark_display_that_does_not_read_as_unlocked() {
        for lock in SHUT {
            let mut r = Rig::new(lock, OFF);
            for tick in 1..=100 {
                r.screen().picture = tick;
                assert_eq!(r.shows(3.0, WAKE).await, NONE, "{lock:?}");
            }
            assert_eq!(r.screen().asked, 0, "{lock:?}");
            r.words.say(ON);
            assert_eq!(r.next_picture().await.0, 100);
            assert!(!r.shows(1.0, None).await.is_empty());
        }
    }

    /// A capture's first ask can come before the first reading of the lock.
    /// Nothing goes out, and nothing is asked: a duplication on a still desktop
    /// has one picture to give, and it is for the viewer, once the lock reads as
    /// unlocked. Once it reads as locked, it is for nobody.
    ///
    /// Red: the lock that nobody read taken for open, or for shut.
    #[tokio::test(start_paused = true)]
    async fn before_the_lock_is_read_nothing_goes_out_and_nothing_is_lost() {
        let mut r = Rig::new(None, OFF);
        r.screen().frame = false;
        r.holds(8);
        assert_eq!(r.shows(2.0, WAKE).await, NONE);
        assert_eq!(r.screen().asked, 0);
        r.words.lock_reads(UNLOCKED);
        assert_eq!(r.next_picture().await.0, 8);

        let mut r = Rig::new(None, OFF);
        assert_eq!(r.shows(2.0, WAKE).await, NONE);
        r.words.lock_reads(LOCKED);
        assert_eq!(r.shows(60.0, WAKE).await, NONE);
        assert_eq!(r.screen().asked, 1, "what it had is taken from it");
    }

    /// The computer is locked while its display is off. From then on the gate gives no
    /// picture: not the one that the capture had ready, and not one that was on its
    /// way as the lock came. The display comes on and the capture is silent: the wait
    /// goes on for a second, and then the sender has its own, the lock frame (`peer`'s
    /// and the encode stage's own cells).
    ///
    /// Red: the capture not asked as the dark is locked, the lock not read again after
    /// an ask (the 9), the wait ended by the "on".
    #[tokio::test(start_paused = true)]
    async fn a_computer_locked_in_the_dark_gives_no_picture() {
        for lock in SHUT {
            let mut r = Rig::silent(UNLOCKED).await;
            r.words.say(OFF);
            assert_eq!(r.shows(5.0, OLD).await, NONE);
            r.holds(8);
            r.words.lock_reads(lock);
            let asked = r.screen().asked;
            assert_eq!(r.shows(600.0, WAKE).await, NONE, "{lock:?}");
            assert_eq!(r.screen().asked, asked + 1, "asked once, for nobody");
            r.words.say(ON);
            assert_eq!(r.shows(0.9, WAKE).await, NONE);
            assert_eq!(r.shows(0.2, None).await.len() + 1, 1);
            r.holds(10);
            assert_eq!(r.shows(0.1, None).await, [10]);
        }
        // It comes while the capture is asked.
        let mut r = Rig::new(UNLOCKED, OFF);
        let words = r.words.clone();
        r.screen().picture = 9;
        r.screen().meanwhile = Some(Box::new(move || words.lock_reads(LOCKED)));
        assert_eq!(r.shows(60.0, WAKE).await, NONE);

        // And unlocked again in the dark, what it gives from then on goes out.
        r.words.lock_reads(UNLOCKED);
        r.screen().picture = 11;
        assert_eq!(r.next_picture().await.0, 11);
    }

    /// A gate that nobody asked while all of it went by, and a capture that was
    /// opened only after it: the computer was locked in the dark, and the display
    /// is on again. A session that had a picture waits for a new one all the same. One that
    /// had none waits for nothing.
    ///
    /// Red: the gate's own readings compared, and not what it missed.
    #[tokio::test(start_paused = true)]
    async fn a_lock_in_the_dark_that_nobody_asked_through_counts() {
        let mut r = Rig::silent(UNLOCKED).await;
        off_locked_and_on(&r.words);
        assert_eq!(r.gate.waits_for(), WAKE, "before it is asked, too");
        assert_eq!(r.shows(0.9, WAKE).await, NONE);

        let had = r.gate.picture;
        let mut next = Rig::beside(r.words.clone(), had);
        next.screen().frame = false;
        assert_eq!(next.shows(0.9, WAKE).await, NONE);
        next.holds(8);
        assert_eq!(next.shows(0.2, None).await, [8]);
        let mut again = Rig::beside(r.words.clone(), next.gate.picture);
        again.screen().frame = false;
        assert_eq!(again.shows(1.0, None).await, NONE, "the 8 is from after it");

        let mut new = Rig::beside(r.words.clone(), None);
        new.screen().frame = false;
        assert_eq!(new.shows(1.0, None).await, NONE);
    }

    /// Nobody asks for a picture while the computer is locked in the dark, and the
    /// display comes on again. The first picture after the "on" is a new one: a frame
    /// whose number has moved goes to nobody, however long the screen stands still then.
    /// One that came after the lock goes out as the screen is drawn. And what comes after
    /// the "on" goes out where it is the only one, too: of a still, lit lock screen for
    /// example.
    ///
    /// Red: no rest after the "on". (WGC's slot itself: `wgc_backend`'s own cell.)
    #[tokio::test(start_paused = true)]
    async fn the_first_picture_after_the_on_is_a_new_one() {
        for lock in [UNLOCKED, LOCKED] {
            let mut r = Rig::silent(lock).await;
            r.holds(8);
            off_locked_and_on(&r.words);
            assert_eq!(r.shows(0.9, WAKE).await, NONE);
            assert_eq!(r.shows(600.0, None).await, NONE, "{lock:?}");
            r.holds(10);
            assert_eq!(r.shows(600.0, None).await, [10], "the only one");

            let mut r = Rig::silent(lock).await;
            r.holds(8);
            r.words.say(OFF);
            r.words.lock_reads(LOCKED);
            r.holds(9);
            r.words.say(ON);
            let (first, after) = r.next_picture().await;
            assert_eq!(first, 9, "{lock:?}");
            assert!(after >= Duration::from_millis(500), "{after:?}");
            assert_eq!(r.shows(600.0, None).await, NONE);
        }
    }

    /// The same while the capture is asked: the display goes off, the computer is
    /// locked, and by the time the frame comes the display is on again, or the computer
    /// unlocked. That frame goes to nobody, and the next one goes out.
    ///
    /// Red: the number not compared after the ask.
    #[tokio::test(start_paused = true)]
    async fn a_lock_in_the_dark_that_is_over_as_the_ask_ends_counts() {
        for lit in [true, false] {
            let mut r = Rig::new(UNLOCKED, ON);
            assert!(!r.shows(0.1, None).await.is_empty());
            let words = r.words.clone();
            r.screen().picture = 9;
            r.screen().meanwhile = Some(Box::new(move || {
                words.say(OFF);
                words.lock_reads(LOCKED);
                if lit {
                    words.say(ON);
                } else {
                    words.lock_reads(UNLOCKED);
                }
            }));
            assert!(r.gate.next_frame().await.expect("no error").is_none());
            r.screen().picture = 10;
            assert_eq!(r.next_picture().await.0, 10);
        }
    }

    /// After a dark in which the computer was locked the capture is asked once the
    /// display has been on for [`DRAWN_WITHIN`]: the newest that it has by then goes
    /// out.
    ///
    /// Red: no rest after the "on".
    #[tokio::test(start_paused = true)]
    async fn after_a_locked_dark_the_first_frame_is_a_new_one() {
        let mut r = Rig::new(LOCKED, OFF);
        r.screen().frame = false;
        assert_eq!(r.shows(60.0, WAKE).await, NONE);
        r.holds(8);
        r.words.say(ON);
        assert_eq!(r.shows(0.3, WAKE).await, NONE);
        r.holds(9);
        let (first, after) = r.next_picture().await;
        assert_eq!(first, 9);
        assert!(after < Duration::from_millis(300), "{after:?}");
        assert_eq!(r.shows(1.0, None).await, NONE);

        // Unlocked there is nothing to wait for.
        let mut r = Rig::new(UNLOCKED, OFF);
        r.words.say(ON);
        assert!(r.next_picture().await.1 < Duration::from_millis(50));
    }

    /// Desktop Duplication hands out one black picture as the display goes off. It
    /// is none: the viewer keeps the picture it has, or hears that there is none
    /// yet. A black one that comes later does not take a picture's place either.
    /// With the display on a black window is a picture.
    ///
    /// Red: the colour not asked, or asked of a lit display too.
    #[tokio::test(start_paused = true)]
    async fn a_black_picture_of_the_dark_is_none() {
        let mut r = Rig::new(UNLOCKED, OFF);
        r.screen().picture = 0;
        assert_eq!(r.shows(5.0, WAKE).await, NONE);
        r.screen().picture = 8;
        assert_eq!(r.next_picture().await.0, 8);
        r.screen().picture = 0;
        assert_eq!(r.shows(600.0, OLD).await, NONE, "the 8 stays");
        r.words.say(ON);
        assert!(r.shows(1.0, None).await.len() > 50, "a black window");

        let mut r = Rig::silent(UNLOCKED).await;
        r.holds(0);
        r.words.say(OFF);
        assert_eq!(r.shows(5.0, OLD).await, NONE, "the lit one stays");
    }

    /// A frame on the card is read back for that, so not each one: until the dark
    /// has given a picture, and then once a second.
    ///
    /// Red: each one read, or none after the first.
    #[tokio::test(start_paused = true)]
    async fn a_frame_on_the_card_is_looked_at_once_a_second() {
        let mut r = Rig::new(UNLOCKED, OFF);
        let (black, real) = (picture(0, 1), picture(8, 2));
        for _ in 0..3 {
            assert!(!r.gate.shows(&black, true));
        }
        assert!(r.gate.shows(&real, true));
        assert!(r.gate.shows(&black, true), "not read");
        assert!(!r.gate.shows(&black, false), "in memory it costs nothing");
        pass(1.1).await;
        assert!(!r.gate.shows(&black, true));
        assert!(!r.gate.shows(&black, true), "until the next picture");
    }

    /// One colour in one pixel is enough, the last one of an odd row too. Alpha is
    /// not seen, nor what lies behind a row's end.
    ///
    /// Red: a pixel left out, alpha or the padding looked at.
    #[test]
    fn one_coloured_pixel_is_a_picture() {
        for width in [1u32, 2, 5] {
            let (height, stride) = (3u32, width * 4 + 12);
            let mut frame = picture(0, 1);
            (frame.width, frame.height, frame.stride) = (width, height, stride);
            frame.data = vec![0u8; (stride * height) as usize].into();
            assert!(is_black(&frame));
            for at in 0..(stride * height) as usize {
                frame.cpu_mut()[at] = 1;
                let unseen = at as u32 % stride >= width * 4 || at % 4 == 3;
                assert_eq!(is_black(&frame), unseen, "width {width}, byte {at}");
                frame.cpu_mut()[at] = 0;
            }
        }
    }

    /// A capture that fails: its error reaches the pump as with the display on, at
    /// each ask, and the pump's own backoff paces the reopens.
    #[tokio::test(start_paused = true)]
    async fn an_error_in_the_dark_is_the_pumps() {
        let mut r = Rig::silent(UNLOCKED).await;
        r.words.say(OFF);
        r.screen().fails = true;
        for _ in 0..3 {
            assert!(r.gate.next_frame().await.is_err());
        }
        // And one that the lock brought, at the one ask after it.
        r.words.lock_reads(LOCKED);
        assert!(r.gate.next_frame().await.is_err());
        assert_eq!(r.shows(60.0, WAKE).await, NONE);
    }

    /// A pump asks again at once under a wait for the display, so each empty of it
    /// takes its time, also where the capture answers at once, and with a black
    /// picture. Under the word over a picture it does not: there the pump rests as
    /// it does with the display on, and a change is not put off.
    ///
    /// Red: no rest in the gate, or one under every wait.
    #[tokio::test(start_paused = true)]
    async fn a_wait_for_the_display_costs_twenty_asks_a_second() {
        for (lock, picture) in [(LOCKED, 7), (None, 7), (UNLOCKED, 0)] {
            let mut r = Rig::new(lock, OFF);
            {
                let mut s = r.screen();
                (s.takes, s.picture) = (Duration::ZERO, picture);
            }
            let (from, mut asks) = (Instant::now(), 0);
            while from.elapsed() < Duration::from_secs(1) {
                assert!(r.gate.next_frame().await.expect("no error").is_none());
                asks += 1;
            }
            assert!((18..=21).contains(&asks), "{lock:?}: {asks}");
        }
        let mut r = Rig::silent(UNLOCKED).await;
        r.words.say(OFF);
        r.screen().takes = Duration::ZERO;
        let from = Instant::now();
        assert!(r.gate.next_frame().await.expect("no error").is_none());
        assert_eq!(from.elapsed(), Duration::ZERO);
    }

    /// What goes out of a dark display is decided by one function, and a lock in
    /// the dark is counted once, whichever of the two words comes last.
    #[tokio::test(start_paused = true)]
    async fn a_lock_in_the_dark_is_counted_once() {
        let words = Words::new();
        let reads = || (words.now().dark(), words.now().shuts);
        assert_eq!(reads(), (None, 0), "nothing was said");
        words.say(OFF);
        assert_eq!(reads(), (Some(Lock::Unread), 0));
        words.lock_reads(UNLOCKED);
        assert_eq!(reads(), (Some(Lock::Open), 0));
        for (n, lock) in (1..).zip(SHUT) {
            words.lock_reads(lock);
            words.say(OFF);
            words.lock_reads(LOCKED);
            assert_eq!(reads(), (Some(Lock::Shut), n), "{lock:?}");
            words.lock_reads(UNLOCKED);
        }
        words.say(ON);
        pass(LOCK_READ_WITHIN.as_secs_f32()).await;
        words.lock_reads(LOCKED);
        assert_eq!(reads(), (None, 4), "on a lit display it is none");
        words.say(OFF);
        assert_eq!(reads(), (Some(Lock::Shut), 5));
        // A dimmed display shows its picture.
        words.say(2);
        assert_eq!(reads(), (None, 5));
    }

    /// The computer sleeps, or its lock is not read again before the display is on: the
    /// first reading after the "on" says that it is locked. It was locked in the dark,
    /// and that counts as if it had been read there. A lock that somebody sets later,
    /// with the display on, is none, and neither is one of a display that never went off.
    ///
    /// Red: such a reading not counted, or each one counted.
    #[tokio::test(start_paused = true)]
    async fn a_lock_that_is_read_just_after_the_on_fell_into_the_dark() {
        for (after, counts) in [(0.0, true), (1.1, true), (5.0, false)] {
            let mut r = Rig::silent(UNLOCKED).await;
            r.holds(8);
            r.words.say(OFF);
            pass(3600.0).await;
            r.words.say(ON);
            pass(after).await;
            r.words.lock_reads(LOCKED);
            if counts {
                assert_eq!(r.shows(0.9, WAKE).await, NONE, "{after}");
                r.holds(10);
                assert_eq!(r.shows(1.0, None).await, [10], "{after}");
            } else {
                assert_eq!(r.shows(1.0, None).await, [8], "{after}");
            }
        }
        let mut r = Rig::silent(UNLOCKED).await;
        r.holds(8);
        r.words.lock_reads(LOCKED);
        assert_eq!(r.shows(1.0, None).await, [8]);
    }

    /// A capture stage whose gate is shut, or whose capture opens again, has its
    /// last answer. Locked in the dark since, its reader has no picture to go on
    /// with, also where the display was on at that answer. Where nobody is told of a
    /// wait, the answer stays as it is.
    ///
    /// Red: the answer as it was given; the one of a lit display left out; the
    /// switch not asked.
    #[test]
    fn a_word_over_a_picture_ends_with_a_lock_in_the_dark() {
        for dark in [None, Some(Lock::Unread), Some(Lock::Open)] {
            assert_eq!(still(OLD, dark, true), OLD, "{dark:?}");
            assert_eq!(still(None, dark, true), None, "{dark:?}");
        }
        let shut = Some(Lock::Shut);
        for waits in [OLD, None, WAKE] {
            assert_eq!(still(waits, shut, true), WAKE);
            assert_eq!(still(waits, shut, false), waits);
        }
        let away = Some(WaitFor::SessionAway);
        assert_eq!(still(away, shut, true), away);
    }

    // ---- the wait of a capture that failed

    /// The ladder of a pump whose captures fail, at its end: the next wait is 10 s.
    async fn at_its_end() -> ReopenBackoff {
        let mut ladder = ReopenBackoff::new();
        for _ in 0..6 {
            ladder.rest().await;
        }
        ladder
    }

    /// The next wait of `ladder`, in tenths of a second, while Windows says `words`.
    async fn rests(ladder: &mut ReopenBackoff, says: &[(f32, u32)]) -> u128 {
        let from = Instant::now();
        let talks = async {
            for (at, word) in says {
                tokio::time::sleep_until(from + Duration::from_secs_f32(*at)).await;
                words().say(*word);
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = ladder.rest() => {}
            _ = talks => {}
        }
        from.elapsed().as_millis() / 100
    }

    /// A capture failed in the dark so often that the next open is 10 s away, and
    /// the display comes on: it is opened at once, though never within 0.5 s of its
    /// failure. A dimmed screen after "off" has come on too. Nothing else does that:
    /// not no word, nor any word that is said of a lit screen.
    ///
    /// Red: the wait alone; any other word; any word over a lit screen; no 0.5 s.
    #[tokio::test(start_paused = true)]
    async fn a_capture_that_failed_is_opened_again_as_the_display_comes_on() {
        const DIM: u32 = 2;
        const NO_WORD: u32 = u32::MAX;
        for (was, says, tenths) in [
            (OFF, &[][..], 100),
            (OFF, &[(3.0, ON)], 30),
            (OFF, &[(0.1, ON)], 5),
            (OFF, &[(1.0, ON), (1.2, OFF)], 10),
            (OFF, &[(3.0, DIM)], 30),
            (OFF, &[(3.0, NO_WORD), (4.0, ON)], 100),
            (ON, &[(1.0, ON), (2.0, DIM), (3.0, ON)], 100),
            (ON, &[(2.0, OFF)], 100),
            (ON, &[(2.0, OFF), (6.0, ON)], 60),
        ] {
            let _mine = words_are_mine();
            words().say(was);
            let mut ladder = at_its_end().await;
            assert_eq!(rests(&mut ladder, says).await, tenths, "{was}: {says:?}");
        }
    }

    /// A screen that goes from "off" to dimmed has come on: the rule against the
    /// black first picture holds then as it does after "on".
    ///
    /// Red: Windows' "off" and then its "on" alone.
    #[tokio::test(start_paused = true)]
    async fn a_dimmed_screen_after_off_has_come_on() {
        for word in [ON, 2] {
            let _mine = words_are_mine();
            words().say(OFF);
            words().say(word);
            assert!(off_lately(), "{word}");
            tokio::time::advance(BLACK_AFTER_ON).await;
            assert!(!off_lately(), "{word}");
        }
    }

    /// The display came on after the capture had failed and before its wait began,
    /// or at the ask that failed: that counts, and the ladder begins anew.
    ///
    /// Red: the display's state alone, or as the wait begins.
    #[tokio::test(start_paused = true)]
    async fn a_display_that_came_on_before_the_wait_counts() {
        let _mine = words_are_mine();
        words().say(OFF);
        let mut ladder = at_its_end().await;
        words().say(ON);
        assert_eq!(rests(&mut ladder, &[]).await, 5);
    }

    /// Each time the display comes on counts once: a capture that goes on failing
    /// on the lit screen is opened ever more seldom again, as before.
    ///
    /// Red: the moment it came on, not taken anew at each failure.
    #[tokio::test(start_paused = true)]
    async fn a_capture_that_goes_on_failing_climbs_the_ladder_again() {
        let _mine = words_are_mine();
        words().say(OFF);
        let mut ladder = at_its_end().await;
        for _ in 0..2 {
            assert_eq!(rests(&mut ladder, &[(3.0, ON)]).await, 30);
            for tenths in [5, 10, 20, 40, 80, 100, 100] {
                assert_eq!(rests(&mut ladder, &[]).await, tenths);
            }
            words().say(OFF);
        }
    }

    // ---- an open that finds no capture in the dark

    /// The opens of a cell: what each finds, and what they cost.
    #[derive(Default)]
    struct Opens {
        dark: std::sync::atomic::AtomicBool,
        /// A capture opens from now on.
        opens: std::sync::atomic::AtomicBool,
        /// A WGC worker hangs, all the time.
        late: std::sync::atomic::AtomicBool,
        tries: AtomicU32,
        running: AtomicU32,
        told: Mutex<Vec<OpenWait>>,
    }

    const REFUSED: &str = "creating scrap::Capturer: permission denied";

    fn refused(detail: &str) -> Box<dyn ScreenCapture> {
        let code = crate::capture::CaptureUnavailableCode::BackendError;
        Box::new(crate::capture::NoopCapture::unavailable(
            CaptureUnavailable::new(code, detail),
        ))
    }

    impl Opens {
        fn in_the_dark() -> Arc<Self> {
            let opens = Arc::<Self>::default();
            opens.dark.store(true, Ordering::SeqCst);
            opens
        }

        async fn one(&self) -> Option<Box<dyn ScreenCapture>> {
            self.tries.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                self.running.fetch_add(1, Ordering::SeqCst),
                0,
                "one at a time"
            );
            // WGC's ready-ack and scrap's retries.
            tokio::time::sleep(Duration::from_secs(3)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            Some(if self.opens.load(Ordering::SeqCst) {
                Rig::new(UNLOCKED, ON).gate.inner
            } else {
                refused(REFUSED)
            })
        }

        async fn wait(self: Arc<Self>, detail: &str, had: bool) -> Box<dyn ScreenCapture> {
            opens_in_the_dark(
                refused(detail),
                had,
                || self.dark.load(Ordering::SeqCst),
                || self.late.load(Ordering::SeqCst),
                |wait| self.told.lock().unwrap().push(wait),
                || self.one(),
            )
            .await
        }

        fn tries(&self) -> u32 {
            self.tries.load(Ordering::SeqCst)
        }
    }

    /// A day at most, which costs a cell nothing.
    async fn ends<T>(waits: impl Future<Output = T>) -> T {
        let day = Duration::from_secs(24 * 3600);
        tokio::time::timeout(day, waits).await.expect("it ends")
    }

    /// Desktop Duplication alone, and refused for as long as the dark lasts. A
    /// session that had a picture waits the night out: one try at a time, every
    /// few seconds, and its viewer is told for as long. With the display on, a
    /// capture opens; or one opens in the dark already.
    ///
    /// Red: the answer of the first open given, as before this cell.
    #[tokio::test(start_paused = true)]
    async fn an_open_that_is_refused_in_the_dark_opens_with_the_display() {
        for lit in [true, false] {
            let opens = Opens::in_the_dark();
            let waits = tokio::spawn(opens.clone().wait(REFUSED, true));
            let night = Duration::from_secs(8 * 3600);
            tokio::time::sleep(night).await;
            assert!(!waits.is_finished());
            let tries = opens.tries();
            assert!((3000..=3700).contains(&tries), "{tries} tries in a night");
            let told = opens.told.lock().unwrap().clone();
            assert!((16..=17).contains(&told.len()), "told {} times", told.len());
            assert!(told.iter().all(|w| w.why == WaitFor::DisplayWake));
            assert!(told[0].gives_up_in >= Duration::from_secs(3600));

            opens.opens.store(true, Ordering::SeqCst);
            opens.dark.store(!lit, Ordering::SeqCst);
            let from = tokio::time::Instant::now();
            let got = ends(waits).await.expect("no panic");
            assert!(got.unavailable().is_none());
            let most = TRY_AGAIN_EVERY + Duration::from_secs(7);
            assert!(from.elapsed() <= most, "{:?}", from.elapsed());
            let tries = opens.tries();
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(opens.tries(), tries, "and no try after it");
        }
    }

    /// The first try after it finds a capture: the viewer keeps the notice it has,
    /// and hears of no wait in between. Where a session had no picture yet it is
    /// told at once: it has nothing else.
    ///
    /// Red: told before the first further try.
    #[tokio::test(start_paused = true)]
    async fn an_open_that_works_at_the_next_try_is_told_to_nobody() {
        for (had, told) in [(true, 0), (false, 1)] {
            let opens = Opens::in_the_dark();
            opens.opens.store(true, Ordering::SeqCst);
            let got = ends(opens.clone().wait(REFUSED, had)).await;
            assert!(got.unavailable().is_none());
            assert_eq!(opens.tries(), 1);
            assert_eq!(opens.told.lock().unwrap().len(), told);
        }
    }

    /// WGC hangs, and goes on hanging. In the dark that holds every try back, and
    /// the viewer is told all the same. With the display on a try is made, as by
    /// any open, and what it finds is the answer: Desktop Duplication has the
    /// picture then.
    ///
    /// Red: a late worker asked about with the display on as well, or never.
    #[tokio::test(start_paused = true)]
    async fn a_late_worker_holds_a_try_back_in_the_dark_alone() {
        let opens = Opens::in_the_dark();
        opens.late.store(true, Ordering::SeqCst);
        opens.opens.store(true, Ordering::SeqCst);
        let waits = tokio::spawn(opens.clone().wait(REFUSED, true));
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(!waits.is_finished());
        assert_eq!(opens.tries(), 0, "one worker hangs already");
        assert!(!opens.told.lock().unwrap().is_empty());

        opens.dark.store(false, Ordering::SeqCst);
        let from = tokio::time::Instant::now();
        let got = ends(waits).await.expect("no panic");
        assert!(got.unavailable().is_none());
        assert_eq!(opens.tries(), 1);
        assert!(from.elapsed() <= Duration::from_secs(4), "at once");
    }

    /// A pump's own reopen, from its lost capture on: what it does with that one
    /// (`pace::dc_let_go`), the backoff, the open, and the wait in the dark. Desktop
    /// Duplication gives a process an output once, so the open is refused for as long
    /// as the old capture lives: held until the open is back, it keeps its own
    /// successor out for the night, and after it.
    ///
    /// Red: an unpaced capture held on Windows, as before this cell.
    #[tokio::test(start_paused = true)]
    async fn an_open_does_not_wait_for_the_old_capture_of_its_own_pump() {
        struct Old(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Old {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        #[async_trait::async_trait]
        impl ScreenCapture for Old {
            async fn next_frame(&mut self) -> Result<Option<Frame>> {
                anyhow::bail!("the duplication died with the resolution")
            }
            fn monitor_count(&self) -> u8 {
                1
            }
            fn refresh_hz(&self) -> Option<u16> {
                None
            }
        }
        for (windows, opens) in [(true, true), (false, false)] {
            let lives = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let open = || {
                if lives.load(Ordering::SeqCst) {
                    refused("creating scrap::Capturer: invalid parameter")
                } else {
                    Rig::new(UNLOCKED, ON).gate.inner
                }
            };
            let old = Box::new(Old(lives.clone()));
            let mut ladder = ReopenBackoff::new();
            let backoff = Some(&mut ladder);
            let old = crate::capture::pace::let_go_on(windows, false, old, backoff).await;
            let dark = std::sync::atomic::AtomicBool::new(true);
            let waits = opens_in_the_dark(
                open(),
                true,
                || dark.load(Ordering::SeqCst),
                || false,
                |_| {},
                async || Some(open()),
            );
            let (got, ()) = tokio::join!(ends(waits), async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                dark.store(false, Ordering::SeqCst);
            });
            drop(old);
            assert_eq!(got.unavailable().is_none(), opens, "Windows: {windows}");
        }
    }

    /// The same under a capture stage, whose pump sends its last picture again for
    /// as long as the stage's capture waits for nothing: that picture would end the
    /// word which the open told. So the stage says that it waits from then on, and
    /// until the capture that opened has answered.
    ///
    /// Red: in `capture::stage`'s `reopen`, `OPEN_WAITS` not heard, or not told here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn while_an_open_waits_its_stage_waits_too() {
        let opens = Opens::in_the_dark();
        let again: crate::capture::stage::Opener = {
            let opens = opens.clone();
            Box::new(move |_| Box::pin(opens.clone().wait(REFUSED, true)))
        };
        let first = Rig::new(UNLOCKED, ON);
        let screen = first.screen.clone();
        let (capture, stage) = crate::capture::stage::start(
            first.gate.inner,
            30,
            "t5632-open",
            again,
            Box::new(|_, _, _| {}),
        );
        let stage = stage.expect("a stage");
        let waits_within = async |secs: u64, waits: Option<WaitFor>| {
            let from = Instant::now();
            while capture.waits_for() != waits {
                assert!(
                    from.elapsed() < Duration::from_secs(secs),
                    "{waits:?} never"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(capture.waits_for(), None);
        screen.lock().unwrap().fails = true;
        waits_within(15, Some(WaitFor::DisplayWake)).await;
        assert_eq!(opens.told.lock().unwrap().len(), 1);
        assert!(stage.reopening().now(), "and the open goes on");
        opens.opens.store(true, Ordering::SeqCst);
        waits_within(15, None).await;
        drop((capture, stage));
    }

    /// Refused with the display on as well: that is the answer, with its reason,
    /// a moment after Windows' word. A monitor needs that moment to come back.
    ///
    /// Red: no end with the display on, or the end at Windows' word.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_outlasts_the_dark_is_the_answer() {
        let opens = Opens::in_the_dark();
        let waits = tokio::spawn(opens.clone().wait(REFUSED, true));
        tokio::time::sleep(Duration::from_secs(100)).await;
        let before = opens.tries();
        opens.dark.store(false, Ordering::SeqCst);
        let from = tokio::time::Instant::now();
        let got = ends(waits).await.expect("no panic");
        assert_eq!(got.unavailable().expect("none").detail, REFUSED);
        let took = from.elapsed();
        assert!(
            took >= LIT_TRIES && took <= LIT_TRIES + Duration::from_secs(9),
            "{took:?}"
        );
        assert!(opens.tries() >= before + 2, "not at the first refusal");
    }

    /// A session's first open. Where there is no output at all it says so at
    /// once, as before, and so does any open whose display is on. A display that
    /// is there and refuses gets a minute. A session that had a picture had an
    /// output, and waits for it.
    ///
    /// Red: the first open waiting without an end, or for an output that there
    /// is not.
    #[tokio::test(start_paused = true)]
    async fn a_first_open_gives_its_answer_within_a_minute() {
        for (detail, dark, had) in [(NO_OUTPUT, true, false), (REFUSED, false, true)] {
            let opens = Opens::in_the_dark();
            opens.dark.store(dark, Ordering::SeqCst);
            let from = tokio::time::Instant::now();
            let got = ends(opens.clone().wait(detail, had)).await;
            assert_eq!(got.unavailable().expect("none").detail, detail);
            assert_eq!((from.elapsed(), opens.tries()), (Duration::ZERO, 0));
            assert!(opens.told.lock().unwrap().is_empty());
        }

        let opens = Opens::in_the_dark();
        let from = tokio::time::Instant::now();
        let got = ends(opens.clone().wait(REFUSED, false)).await;
        assert_eq!(got.unavailable().expect("none").detail, REFUSED);
        let took = from.elapsed();
        let most = FIRST_OPEN_WAITS + TRY_AGAIN_EVERY + Duration::from_secs(4);
        assert!(took >= FIRST_OPEN_WAITS && took <= most, "{took:?}");
        let told = opens.told.lock().unwrap().clone();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].gives_up_in, FIRST_OPEN_WAITS);

        let opens = Opens::in_the_dark();
        let waits = tokio::spawn(opens.clone().wait(NO_OUTPUT, true));
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(!waits.is_finished(), "its monitor let go of the link");
        waits.abort();
    }

    /// The session ends, in the middle of a try or between two: no try follows.
    /// And a try that was under way ends by itself: what it opens is dropped.
    ///
    /// Red: the tries on a task of their own.
    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_with_its_session() {
        for (at, tries) in [(2.0, 1), (6.0, 1), (11.0, 2)] {
            let opens = Opens::in_the_dark();
            let waits = tokio::spawn(opens.clone().wait(REFUSED, true));
            tokio::time::sleep(Duration::from_secs_f32(at)).await;
            waits.abort();
            assert!(waits.await.is_err_and(|e| e.is_cancelled()));
            assert_eq!(opens.tries(), tries, "after {at} s");
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(opens.tries(), tries, "ended after {at} s");
        }
    }

    #[tokio::test]
    async fn what_a_try_opens_for_nobody_is_dropped() {
        struct Opened(Fake, Arc<AtomicU32>);
        impl Drop for Opened {
            fn drop(&mut self) {
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }
        #[async_trait::async_trait]
        impl ScreenCapture for Opened {
            async fn next_frame(&mut self) -> Result<Option<Frame>> {
                self.0.next_frame().await
            }
            fn monitor_count(&self) -> u8 {
                1
            }
            fn refresh_hz(&self) -> Option<u16> {
                None
            }
        }
        let gone = Arc::new(AtomicU32::new(0));
        let (begun, begins) = std::sync::mpsc::channel();
        let (go, goes) = std::sync::mpsc::channel::<()>();
        let counts = gone.clone();
        let tries = tokio::spawn(one_more_try(move || {
            begun.send(TryAgain::now()).expect("the cell listens");
            let _ = goes.recv_timeout(Duration::from_secs(20));
            let screen = Rig::new(UNLOCKED, ON).screen;
            Box::new(Opened(Fake(screen), counts))
        }));
        while begins.try_recv().map(|quiet| assert!(quiet)).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tries.abort();
        assert!(tries.await.is_err_and(|e| e.is_cancelled()));
        assert_eq!(gone.load(Ordering::SeqCst), 0, "it is still at it");
        go.send(()).expect("it waits");
        let from = Instant::now();
        while gone.load(Ordering::SeqCst) == 0 {
            assert!(from.elapsed() < Duration::from_secs(20), "held for ever");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What tells "no output" from a refusal is scrap's own answer, word for
    /// word, and the kill switch leaves the open as it was.
    #[test]
    fn no_output_is_told_by_scraps_own_words_and_the_switch_ends_it_all() {
        let scraps = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(format!("no primary display: {scraps}"), NO_OUTPUT);
        let opens = include_str!("mod.rs").replace("\r\n", "\n");
        let at = |what: &str| opens.find(what).unwrap_or_else(|| panic!("{what}"));
        let off = at("let Some(display) = display else {\n            return capturer;");
        assert!(off < at("capturer = display.or_later("));
        let src = include_str!("display.rs").replace("\r\n", "\n");
        assert!(src.contains("let may_wait = self.tells && !self.system;\n"));
    }

    /// Nothing heard of the display, or a dimmed one: as before.
    #[tokio::test(start_paused = true)]
    async fn a_display_that_is_not_known_or_dimmed_changes_nothing() {
        for said in [1, 2, 3, u32::MAX] {
            let mut r = Rig::new(LOCKED, said);
            r.screen().picture = 0;
            assert!(r.shows(1.0, None).await.len() > 50, "said {said}");
        }
    }

    /// Each question of the trait is handed on by name, so a method added to
    /// it with a default cannot be answered by the gate in the capture's place.
    #[test]
    fn the_gate_hands_on_every_question_of_the_trait() {
        let names = |src: &str, from: &str| -> Vec<String> {
            let src = src.replace("\r\n", "\n");
            let at = src.find(from).expect("its head") + from.len();
            let body = &src[at..];
            let body = &body[..body.find("\n}\n").expect("its end")];
            body.lines()
                .filter_map(|l| {
                    let l = l.strip_prefix("    ")?;
                    let l = l.strip_prefix("async ").unwrap_or(l);
                    let l = l.strip_prefix("fn ")?;
                    Some(l.split('(').next().unwrap_or("").to_string())
                })
                .collect()
        };
        let asked = names(
            include_str!("mod.rs"),
            "\npub trait ScreenCapture: Send {\n",
        );
        let answered = names(
            include_str!("display.rs"),
            "\nimpl ScreenCapture for DisplayGate {\n",
        );
        assert!(asked.len() >= 14, "{asked:?}");
        for name in &asked {
            assert!(answered.contains(name), "`{name}` is not handed on");
        }
    }

    /// The whole table: who is woken.
    #[test]
    fn only_a_sessions_first_capture_on_a_locked_computer_wakes_a_dark_display() {
        for fresh in [false, true] {
            for off in [false, true] {
                for guarded in [false, true] {
                    assert_eq!(
                        wakes(fresh, off, guarded),
                        fresh && off && guarded,
                        "fresh {fresh}, off {off}, guarded {guarded}"
                    );
                }
            }
        }
    }

    /// Locked, or the sign-in screen. Unlocked, not known, and a UAC prompt in
    /// front of a person who is signed in are not.
    #[test]
    fn guarded_is_locked_or_the_sign_in_screen_and_nothing_else() {
        let nobody = || true;
        let somebody = || false;
        assert!(guarded(Some(true), false, somebody), "locked");
        assert!(guarded(Some(true), true, somebody), "locked, just now");
        for locked in [Some(false), None] {
            assert!(guarded(locked, false, nobody), "sign-in screen, {locked:?}");
            assert!(
                !guarded(locked, false, somebody),
                "a UAC prompt, {locked:?}"
            );
            assert!(!guarded(locked, true, somebody), "at work, {locked:?}");
        }
        // The account is asked about only where the answer can matter.
        let asked = std::cell::Cell::new(0);
        let count = || {
            asked.set(asked.get() + 1);
            true
        };
        assert!(!guarded(Some(false), true, count));
        assert!(guarded(Some(true), false, count));
        assert_eq!(asked.get(), 0);
    }

    /// `(held now, taken ever)`.
    #[derive(Default)]
    struct Count(Mutex<(u32, u32)>);
    impl Count {
        fn get(&self) -> (u32, u32) {
            *self.0.lock().unwrap()
        }
    }

    /// A hold that counts itself.
    struct Counted(Arc<Count>);
    impl Counted {
        fn take(seen: &Arc<Count>) -> Option<Self> {
            let mut count = seen.0.lock().unwrap();
            *count = (count.0 + 1, count.1 + 1);
            Some(Self(seen.clone()))
        }
    }
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.0.lock().unwrap().0 -= 1;
        }
    }

    /// What `win` does with what the captures of a process share, on this clock: a
    /// watch of the lock that counts itself stands for its task.
    struct Process {
        shared: &'static Mutex<Shared<Counted, Counted>>,
        words: &'static Words,
        holds: Arc<Count>,
        watches: Arc<Count>,
    }

    impl Process {
        /// A capture of a session that runs already, on a locked computer whose
        /// display is on: held.
        fn with_a_capture() -> Self {
            let process = Self {
                shared: Box::leak(Box::new(Shared::new())),
                words: Box::leak(Box::new(Words::new())),
                holds: Arc::default(),
                watches: Arc::default(),
            };
            let began = process.opens();
            assert!(began.fresh);
            process.reads(began, LOCKED);
            process.holds_since(1);
            process
        }

        /// `win::opening`, as far as it goes.
        fn opens(&self) -> Began {
            let mut shared = Shared::of(self.shared);
            let watch = |_| Counted::take(&self.watches).expect("one");
            shared.begin(self.words, watch).0
        }

        /// `win::Opening`'s drop.
        fn ends(&self) {
            let runtime = tokio::runtime::Handle::current();
            Shared::end(self.shared, self.words, Instant::now(), &runtime);
        }

        /// `win::watch_the_lock`, of the run that `began`.
        fn reads(&self, began: Began, lock: Option<LockRead>) {
            self.words.lock_reads(lock);
            let locked = lock.is_some_and(|(locked, _)| locked == Some(true));
            let take = || Counted::take(&self.holds);
            Shared::of(self.shared).keep.read(began.run, locked, take);
        }

        /// The one hold is there, taken `ever` times, and the lock is watched.
        fn holds_since(&self, ever: u32) {
            assert_eq!(self.holds.get(), (1, ever), "held");
            assert_eq!(self.watches.get().0, 1, "watched");
        }

        fn holds_nothing(&self) {
            let (holds, watches) = (self.holds.get().0, self.watches.get().0);
            assert_eq!((holds, watches), (0, 0), "nothing is held");
        }
    }

    async fn pass(secs: f32) {
        tokio::time::sleep(Duration::from_secs_f32(secs)).await;
    }

    /// A pump opens its capture again 10 s after it ended, its longest backoff. The
    /// display was held throughout, so it did not go off in between; the lock was
    /// read throughout, so no reopen waits for its first reading, and the session's
    /// picture is still of this dark; and nothing is taken or begun a second time. Over
    /// for good, the display is let go 15 s after the last end, once. Ended on a thread
    /// of its own, it is the same.
    ///
    /// Red: let go with the capture, as before this cell, or never.
    #[tokio::test(start_paused = true)]
    async fn a_reopen_finds_the_hold_and_the_lock_as_they_were() {
        for on_a_thread in [false, true] {
            let process = Process::with_a_capture();
            process.words.say(OFF);
            let reads = || (process.words.now().dark(), process.words.now().shuts);
            for _ in 0..3 {
                if on_a_thread {
                    let (shared, words) = (process.shared, process.words);
                    let runtime = tokio::runtime::Handle::current();
                    let now = Instant::now(); // The paused clock is this thread's.
                    let ends = move || Shared::end(shared, words, now, &runtime);
                    let drops = std::thread::spawn(ends);
                    drops.join().expect("no panic");
                } else {
                    process.ends();
                }
                for _ in 0..20 {
                    pass(0.5).await;
                    process.holds_since(1);
                }
                assert!(!process.opens().fresh, "a reopen wakes nothing");
                assert_eq!(reads(), (Some(Lock::Shut), 1), "the same dark");
                pass(60.0).await;
                process.holds_since(1);
            }
            process.ends();
            pass(14.9).await;
            process.holds_since(1);
            pass(0.2).await;
            process.holds_nothing();
            pass(600.0).await;
            process.holds_nothing();
            assert_eq!((process.holds.get().1, process.watches.get().1), (1, 1));
        }
    }

    /// The last session is over, and the computer was locked as the lock was read last.
    /// The display goes off and on after that, and the number of locks in the dark stays:
    /// a recording that runs alone goes on as if nobody had listened to the display.
    ///
    /// Red: the last reading kept after the run.
    #[tokio::test(start_paused = true)]
    async fn with_no_session_no_dark_counts() {
        let process = Process::with_a_capture();
        process.words.say(ON);
        process.ends();
        pass(15.1).await;
        process.holds_nothing();
        let before = process.words.now().shuts;
        for said in [OFF, ON, OFF, ON] {
            process.words.say(said);
            pass(60.0).await;
        }
        assert_eq!(process.words.now().shuts, before);
    }

    /// Captures that end at 0 and at 10 s, each followed by a reopen: every end has
    /// its own 15 s, and none of them lets go for a capture that came after it.
    ///
    /// Red: the time counted from the first end, whatever ended since.
    #[tokio::test(start_paused = true)]
    async fn each_end_has_its_own_time() {
        let process = Process::with_a_capture();
        process.ends();
        pass(0.5).await;
        assert!(!process.opens().fresh);
        pass(9.5).await;
        process.ends();
        for _ in 0..20 {
            pass(0.5).await;
            process.holds_since(1);
        }
        assert!(!process.opens().fresh, "at 20 s, 10 s after the last end");
        process.holds_since(1);
        // Two captures at once: the last end counts, and there is one.
        assert!(!process.opens().fresh);
        process.ends();
        pass(60.0).await;
        process.holds_since(1);
        process.ends();
        pass(15.1).await;
        process.holds_nothing();
    }

    /// The person unlocks the computer 5 s after the last capture ended: the display
    /// is let go with the reading, not at the end of the 15 s. Locked again within
    /// them it counts as with a capture, and it goes with the run.
    ///
    /// Red: no reading taken once the last capture has ended.
    #[tokio::test(start_paused = true)]
    async fn an_unlock_after_the_last_capture_lets_the_display_go() {
        let process = Process::with_a_capture();
        let began = Began {
            run: 1,
            fresh: true,
        };
        process.ends();
        pass(5.0).await;
        process.reads(began, UNLOCKED);
        assert_eq!(process.holds.get(), (0, 1), "at once");
        pass(3.0).await;
        process.reads(began, LOCKED);
        process.holds_since(2);
        pass(7.1).await;
        process.holds_nothing();
        process.reads(began, LOCKED);
        process.holds_nothing();
    }

    /// The display goes off with the last session, and a new one comes 20 s after
    /// it: that is a session's first capture, which wakes. What counts is when the
    /// capture ended, not when its 15 s were over. A session that comes within them
    /// wakes nothing, and shares what there is.
    ///
    /// Red: the end counted from the timer.
    #[tokio::test(start_paused = true)]
    async fn a_session_20_s_after_the_last_wakes_the_display() {
        for (after, fresh) in [(14.9, false), (15.1, true), (20.0, true)] {
            let process = Process::with_a_capture();
            process.ends();
            pass(after).await;
            process.words.say(OFF);
            let began = process.opens();
            assert_eq!(wakes(began.fresh, true, true), fresh, "after {after} s");
            assert_eq!(process.watches.get(), (1, 1 + u32::from(fresh)));
            process.reads(began, LOCKED);
            process.holds_since(1 + u32::from(fresh));
            pass(60.0).await;
            process.holds_since(1 + u32::from(fresh));
        }
    }

    /// The same where the timer is late: the new run has begun when it fires, and
    /// has perhaps ended already. It takes nothing from that run.
    #[test]
    fn a_timer_of_an_old_run_takes_nothing_from_the_next() {
        let (seen, t0) = (Arc::new(Count::default()), Instant::now());
        let mut keep = Keep::new();
        keep.begin(t0);
        let old = keep.end(t0).expect("the last");
        let next = keep.begin(t0 + REOPENED_WITHIN);
        assert!(next.fresh);
        keep.read(next.run, true, || Counted::take(&seen));
        assert!(!keep.over(old));
        let ended = t0 + REOPENED_WITHIN + Duration::from_secs(1);
        let last = keep.end(ended).expect("the last");
        assert!(!keep.over(old));
        assert_eq!(seen.get(), (1, 1), "the next run's");
        assert!(keep.over(last));
        assert_eq!(seen.get(), (0, 1));
    }

    /// Lock, unlock, lock in the middle of a session: taken, let go, taken. A
    /// reading that says the same again takes nothing more.
    #[test]
    fn the_hold_follows_the_lock_and_there_is_never_a_second_one() {
        let seen = Arc::new(Count::default());
        let mut keep = Keep::new();
        let run = keep.begin(Instant::now()).run;
        let steps = [
            (false, (0, 0)),
            (true, (1, 1)),
            (true, (1, 1)),
            (false, (0, 1)),
            (false, (0, 1)),
            (true, (1, 2)),
        ];
        for (at, (locked, want)) in steps.into_iter().enumerate() {
            keep.read(run, locked, || Counted::take(&seen));
            assert_eq!(seen.get(), want, "step {at}");
        }
        // A second capture of the process shares the hold; the end of the run
        // lets go of it.
        let second = keep.begin(Instant::now());
        assert!(!second.fresh);
        keep.read(second.run, true, || Counted::take(&seen));
        assert_eq!(seen.get(), (1, 2));
        assert_eq!(keep.end(Instant::now()), None);
        let last = keep.end(Instant::now()).expect("the last");
        assert_eq!(seen.get(), (1, 2), "a reopen may come");
        assert!(keep.over(last));
        assert_eq!(seen.get(), (0, 2));
    }

    /// A reading that was on its way when its run was over takes no hold,
    /// neither with none running nor for the run after it.
    #[test]
    fn a_late_reading_holds_nothing() {
        let seen = Arc::new(Count::default());
        let mut keep = Keep::new();
        let old = keep.begin(Instant::now()).run;
        let last = keep.end(Instant::now()).expect("the last");
        assert!(keep.over(last));
        keep.read(old, true, || Counted::take(&seen));
        let new = keep.begin(Instant::now() + REOPENED_WITHIN).run;
        keep.read(old, true, || Counted::take(&seen));
        assert_eq!(seen.get(), (0, 0));
        keep.read(new, true, || Counted::take(&seen));
        assert_eq!(seen.get(), (1, 1));
        // And it lets go of nothing that is not its own.
        keep.read(old, false, || Counted::take(&seen));
        assert_eq!(seen.get(), (1, 1));
    }

    /// A reopen inside a session, a second viewer, and a viewer that comes
    /// back at once are not a session's first capture.
    #[test]
    fn a_reopen_and_a_second_viewer_are_not_a_first_capture() {
        let t0 = Instant::now();
        let mut keep = Keep::<()>::new();
        assert!(keep.begin(t0).fresh);
        assert!(!keep.begin(t0).fresh, "beside another");
        assert_eq!(keep.end(t0), None);
        assert_eq!(keep.end(t0), Some(t0));
        let soon = t0 + ReopenBackoff::CEIL + Duration::from_secs(1);
        assert!(!keep.begin(soon).fresh, "a pump's longest reopen");
        assert_eq!(keep.end(soon), Some(soon));
        assert!(keep.begin(soon + REOPENED_WITHIN).fresh, "a new viewer");
        // A capture that only fails in the dark: asked once, let go, opened again.
        let mut now = soon + REOPENED_WITHIN;
        for round in 0..100 {
            now += Duration::from_secs(1);
            assert_eq!(keep.end(now), Some(now));
            now += ReopenBackoff::CEIL + Duration::from_secs(3);
            assert!(!keep.begin(now).fresh, "round {round}");
        }
    }

    /// Which opens are of a session that had a picture: those after its capture
    /// gave one, through every reopen, and of that session alone. The track pump's
    /// opens name no session, and count as one of their own.
    ///
    /// Red: `had` not filled, or kept past a fresh begin.
    #[test]
    fn a_session_that_had_a_picture_is_known_at_its_next_open() {
        let mut keep = Keep::<()>::new();
        let mut now = Instant::now();
        let (one, other) = (Some(ObjectId::new()), Some(ObjectId::new()));
        assert!(keep.begin(now).fresh);
        assert_eq!(keep.had_a_picture(one), None);
        keep.has_a_picture(one, 1);
        keep.has_a_picture(one, 2);
        for _ in 0..3 {
            now += Duration::from_secs(3600);
            keep.end(now);
            now += ReopenBackoff::CEIL;
            assert!(!keep.begin(now).fresh);
            assert_eq!(keep.had_a_picture(one), Some(2), "as the lock was then");
            assert_eq!(
                (keep.had_a_picture(other), keep.had_a_picture(None)),
                (None, None)
            );
        }
        keep.has_a_picture(None, 3);
        assert_eq!(
            (keep.had_a_picture(other), keep.had_a_picture(None)),
            (None, Some(3))
        );
        keep.end(now);
        assert!(keep.begin(now + REOPENED_WITHIN).fresh);
        assert_eq!(keep.had_a_picture(one), None, "another viewer's first open");
    }

    /// The gate says so at the first picture that it hands out, and at the first one
    /// after each lock in the dark; at no empty.
    ///
    /// Red: said at the open, or never.
    #[tokio::test(start_paused = true)]
    async fn the_first_picture_that_goes_out_is_said_once() {
        struct Hears(Arc<Words>, Arc<Mutex<Vec<u32>>>);
        impl Host for Hears {
            fn now(&self) -> Now {
                self.0.now()
            }
            fn has_a_picture(&self, shuts: u32) {
                self.1.lock().unwrap().push(shuts);
            }
        }
        let mut r = Rig::new(LOCKED, OFF);
        let heard = Arc::<Mutex<Vec<u32>>>::default();
        let host = Box::new(Hears(r.words.clone(), heard.clone()));
        r.gate = DisplayGate::new(Box::new(Fake(r.screen.clone())), host, None);
        assert_eq!(r.shows(5.0, WAKE).await, NONE);
        assert!(heard.lock().unwrap().is_empty());
        r.words.lock_reads(UNLOCKED);
        assert!(!r.shows(5.0, OLD).await.is_empty());
        r.words.say(ON);
        assert!(!r.shows(5.0, None).await.is_empty());
        assert_eq!(*heard.lock().unwrap(), [1]);
        r.words.lock_reads(LOCKED);
        r.words.say(OFF);
        assert_eq!(r.shows(5.0, WAKE).await, NONE);
        r.words.say(ON);
        r.next_picture().await;
        assert_eq!(*heard.lock().unwrap(), [1, 2]);
    }

    /// Nothing but a session's own open wakes or holds: the one call of
    /// [`opening`] stands in `open_async`, the two calls of the power module
    /// stand here, and the recorder's and the smoke run's opens have neither.
    #[test]
    fn only_a_sessions_open_reaches_the_display() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let (mut dirs, mut calls) = (vec![root.clone()], Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("a source folder") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).expect("readable");
                let rel = path.strip_prefix(&root).expect("under src");
                let rel = rel.to_string_lossy().replace('\\', "/");
                let src = src.replace("\r\n", "\n");
                let product = src.split("\n#[cfg(test)]\nmod tests {").next();
                for line in product.unwrap_or("").lines().map(str::trim_start) {
                    if line.starts_with("//") {
                        continue;
                    }
                    for call in [
                        "display::opening(",
                        "power::wake_display(",
                        "ScreenHold::take",
                    ] {
                        if line.contains(call) {
                            calls.push((rel.clone(), call));
                        }
                    }
                }
            }
        }
        calls.sort();
        assert_eq!(
            calls,
            [
                ("capture/display.rs".to_string(), "ScreenHold::take"),
                ("capture/display.rs".to_string(), "power::wake_display("),
                ("capture/mod.rs".to_string(), "display::opening("),
            ]
        );
        let opens = include_str!("mod.rs").replace("\r\n", "\n");
        let at = opens.find("\npub async fn open_async(").expect("the open");
        let body = &opens[at..];
        let body = &body[..body.find("\n}\n").expect("its end")];
        assert!(body.contains("display::opening(open.session)"), "{body}");
        // And what the cells of [`Shared`] do is what its one user does.
        let here = include_str!("display.rs").replace("\r\n", "\n");
        let win = here.find("\nmod win {\n").expect("the Windows half");
        let win = &here[win..here.find("\nmod tests {\n").expect("the cells")];
        for once in [
            "= shared.begin(&WORDS, |run| {",
            "Shared::end(&SHARED, &WORDS, super::Instant::now(), &self.runtime);",
            "runtime: tokio::runtime::Handle::current(),",
        ] {
            assert_eq!(win.matches(once).count(), 1, "{once}");
        }
    }
}
