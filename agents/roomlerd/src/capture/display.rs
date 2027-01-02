// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5632 — a viewer, and a Windows display that is off.
//!
//! Windows may draw nothing more for a display that its idle timer switched
//! off. Desktop Duplication is refused or says nothing, and GDI goes on handing
//! out the last picture there was, a whole frame on every ask: a viewer saw a
//! lock screen whose clock stood still, sent as live video.
//!
//! So a session's capture on Windows opens here ([`opening`]) and runs behind a
//! [`DisplayGate`]:
//!
//! | the display | the computer | what happens |
//! |---|---|---|
//! | off, at a session's first capture | locked, or at its sign-in screen | turned on, once |
//! | on | locked, or at its sign-in screen | kept on for as long as a session's capture runs |
//! | off | unlocked, or its lock not known | neither: an unlocked computer is not woken and not held |
//! | off | locked, at its sign-in screen, or its lock not known | no frame; the viewer is told ([`WaitFor::DisplayWake`]) |
//! | off | unlocked | its picture goes out once, and the viewer is told over it that it may be old ([`WaitFor::DisplayOld`]) |
//! | off, and the picture goes on | any | the frames go on: that picture is live |
//! | not known | any | nothing here: as before #5632 |
//!
//! - **"Off" is a hint that the picture may be old; a picture that goes on is
//!   the proof that it is not.** Windows Server goes on drawing an unlocked
//!   desktop in the dark, as GDI reads it, and a host with no monitor may too.
//!   So the dark is looked at once a second ([`LOOK_EVERY`]), and a picture
//!   that changes between two looks ends it: the frames go on, for every
//!   capture that runs beside this one too.
//! - **Unlocked, a still desktop in the dark may be the right picture, and may
//!   be an old one.** Nothing tells them apart without a change. So it goes
//!   out, each different one once ([`Dark::shown`]), and the viewer is told
//!   over it that it may be old: no viewer has less than before, and nothing
//!   old passes for live. Locked, the picture is the one that stood still, so
//!   none goes out.
//! - **The proof belongs to that "off" and to the lock it was made under**
//!   ([`Words`]). Locked in the dark, the same computer may draw nothing more,
//!   and its last picture would go out as live. So another word of Windows, and
//!   another reading of the lock or of the desktop that input is on (a lock, a
//!   UAC prompt, a screen saver with a desktop of its own), ends the proof, and
//!   the dark is looked at anew. While nothing reads the lock, no change is a
//!   proof. Nothing is woken for it: see **Once**.
//! - **A look may take the only new picture** ([`Kept`]). Desktop Duplication
//!   hands out changes: silent in the dark, it can have one as Windows
//!   composes again, before the word "on" is here. The last picture of a look
//!   is kept, and goes out if none follows within [`LIVE_WITHIN`]: then it is
//!   what the screen shows.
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

use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{CaptureArm, CaptureUnavailable, Damage, Frame, ScreenCapture, WaitFor, pointer};
use crate::session_idle::{SurfaceKey, signatures};

/// A capture that opens this soon after the last one ended is a reopen, or a
/// viewer that came back: it wakes nothing. A pump's own reopen waits 10 s at
/// most ([`super::ReopenBackoff`]), and a viewer's page redials within that.
const REOPENED_WITHIN: Duration = Duration::from_secs(15);

/// How often a dark display is looked at again. What a wake costs the viewer.
const DARK_POLL: Duration = Duration::from_millis(50);

/// How often the capture behind a dark display is asked whether it changes.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// The looks of a dark stretch's start prove nothing: they bring what the
/// capture still held from before, and what Windows drew last as the display
/// went off.
const SETTLED_AFTER: Duration = Duration::from_secs(3);

/// After the display is on again, how long the capture's first live frame is
/// waited for before the last look's picture goes out ([`Kept`]), or, without
/// one, the pump may send its own last picture again. By then a capture that
/// has nothing has said that nothing changed.
const LIVE_WITHIN: Duration = Duration::from_secs(3);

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
    /// No capture was running: the lock has to be watched from here.
    first: bool,
    /// No capture ran lately either: a session's first, which may wake.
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
}

impl<H> Keep<H> {
    const fn new() -> Self {
        Self {
            captures: 0,
            run: 0,
            ended: None,
            hold: None,
        }
    }

    fn begin(&mut self, now: Instant) -> Began {
        let first = self.captures == 0;
        let fresh = first
            && self
                .ended
                .is_none_or(|at| now.saturating_duration_since(at) >= REOPENED_WITHIN);
        self.captures += 1;
        if first {
            self.run += 1;
        }
        Began {
            first,
            fresh,
            run: self.run,
        }
    }

    /// A capture ended. `true` for the last one, which lets go.
    fn end(&mut self, now: Instant) -> bool {
        self.captures = self.captures.saturating_sub(1);
        if self.captures > 0 {
            return false;
        }
        self.ended = Some(now);
        self.hold = None;
        true
    }

    /// A reading of the lock for `run`'s captures: held exactly while the
    /// computer is [`guarded`]. One that comes after its captures ended takes
    /// nothing.
    fn read(&mut self, run: u64, guarded: bool, take: impl FnOnce() -> Option<H>) {
        if self.captures == 0 || run != self.run {
            return;
        }
        if !guarded {
            self.hold = None;
        } else if self.hold.is_none() {
            self.hold = take();
        }
    }
}

/// Whether the display is turned on for a capture that opens. `off`: Windows
/// says so, and no picture went on all the same.
fn wakes(fresh: bool, off: bool, guarded: bool) -> bool {
    fresh && off && guarded
}

/// What the lock reads, as far as a proof is bound to it: whether the computer
/// is locked (`None`: no answer), and whether input is on the person's desktop.
type LockRead = (Option<bool>, bool);

/// The lock, as the dark goes by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lock {
    /// Nothing reads it, or nothing yet.
    Unread,
    /// Unlocked, with input on the person's desktop.
    Open,
    /// Every other reading, one without an answer too.
    Shut,
}

/// An "off" that stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Off {
    /// Its number ([`Words`]).
    number: u32,
    lock: Lock,
}

/// What Windows said of the display last, and the "off" under which the picture
/// went on. Each new word has a number, and so has the word that stands when
/// the lock reads otherwise: an "off" that follows an "on" or a lock is another
/// one, and no proof reaches over either.
struct Words {
    /// The word's number, and the word as Windows gave it.
    last: AtomicU64,
    /// The number of the "off" under which the picture went on; 0 is none.
    disproved: AtomicU32,
    /// The [`LockRead`] of now, as a number of its own, or [`Self::UNREAD`].
    lock: AtomicU8,
}

impl Words {
    const NOT_SAID: u32 = u32::MAX;
    const UNREAD: u8 = 0;

    /// A [`LockRead`] as a number, none of them [`Self::UNREAD`].
    const fn lock_number((locked, on_the_desktop): LockRead) -> u8 {
        let locked = match locked {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        };
        1 + on_the_desktop as u8 + 2 * locked
    }

    const fn new() -> Self {
        Self {
            last: AtomicU64::new(Self::NOT_SAID as u64),
            disproved: AtomicU32::new(0),
            lock: AtomicU8::new(Self::UNREAD),
        }
    }

    /// Windows' callback. The same word again is no new one.
    fn say(&self, state: u32) {
        self.next(|last| (last != state).then_some(state));
    }

    /// The lock as it reads now; `None` while nothing reads it. The same
    /// reading again changes nothing.
    fn lock_reads(&self, read: Option<LockRead>) {
        let read = read.map_or(Self::UNREAD, Self::lock_number);
        if self.lock.swap(read, Ordering::AcqRel) != read {
            self.next(Some);
        }
    }

    /// The word that follows the last one, under a number of its own.
    fn next(&self, word: impl Fn(u32) -> Option<u32>) {
        let _ = self
            .last
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| {
                word(last as u32).map(|word| (((last >> 32) + 1) << 32) | u64::from(word))
            });
    }

    fn screen(&self) -> Screen {
        Screen::said(self.last.load(Ordering::Acquire) as u32)
    }

    fn lock(&self) -> Lock {
        const OPEN: u8 = Words::lock_number((Some(false), true));
        match self.lock.load(Ordering::Acquire) {
            Self::UNREAD => Lock::Unread,
            OPEN => Lock::Open,
            _ => Lock::Shut,
        }
    }

    /// The "off" that stands, unless the picture went on under it.
    fn off(&self) -> Option<Off> {
        let last = self.last.load(Ordering::Acquire);
        let number = (last >> 32) as u32;
        (Screen::said(last as u32) == Screen::Off
            && self.disproved.load(Ordering::Acquire) != number)
            .then(|| Off {
                number,
                lock: self.lock(),
            })
    }

    /// The picture went on under that "off". Whether frames may go out now: not
    /// while nothing reads the lock, nor when the lock changed since.
    fn disprove(&self, off: Off) -> bool {
        if self.lock() != Lock::Unread {
            self.disproved.store(off.number, Ordering::Release);
        }
        self.off().is_none()
    }
}

/// What a gate asks of the host and tells it: [`Words`], and what the computer
/// shows of itself.
trait Host: Send {
    /// The "off" for which frames are to stop.
    fn off(&self) -> Option<Off>;
    /// The picture changed under that "off". Whether that ends it.
    fn disprove(&self, off: Off) -> bool;
}

/// The last picture that a look at a dark display took. It is never older than
/// the pump's own last one. Its pixels are in memory of its own, so nothing of
/// the capture is held through the dark, and its damage reads unknown: what
/// changed was said against a frame that the pump never got.
struct Kept {
    look: Look,
    frame: Frame,
}

/// A picture, as far as another one is told from it.
#[derive(Clone, PartialEq, Eq)]
struct Look {
    /// The arm that took it. Another arm says nothing of what this one left
    /// out.
    rung: &'static str,
    key: SurfaceKey,
    /// The picture's sample (`session_idle`'s grid of 9216 points, alpha not
    /// looked at). Empty for one that cannot be read.
    sigs: Vec<u64>,
}

impl Look {
    fn of(rung: &'static str, frame: &Frame) -> Self {
        Self {
            rung,
            key: SurfaceKey::of(frame),
            sigs: signatures(frame).unwrap_or_default(),
        }
    }
}

/// A dark display, as its capture is looked at.
struct Dark {
    /// The "off" it belongs to. Under another one the picture may be another
    /// (locked, a desktop turns black), which is no proof.
    off: Off,
    since: tokio::time::Instant,
    look_at: tokio::time::Instant,
    /// The last look that counts.
    seen: Option<Look>,
    kept: Option<Kept>,
    /// What went out of it. Each different picture goes out once: the last
    /// that Windows drew can come a look after the first, and a capture that
    /// moves between two arms does not send the viewer the same two pictures
    /// for ever.
    shown: Vec<Look>,
}

impl Dark {
    fn new(off: Off, now: tokio::time::Instant) -> Self {
        Self {
            off,
            since: now,
            look_at: now,
            seen: None,
            kept: None,
            shown: Vec::new(),
        }
    }

    /// Whether `look` proves that the display is composing: the same arm took
    /// another picture of the same size than at the look before. Another arm or
    /// another size makes another picture of a screen that stands still.
    fn changes(&mut self, look: &Look, now: tokio::time::Instant) -> bool {
        if now.duration_since(self.since) < SETTLED_AFTER || look.sigs.is_empty() {
            return false;
        }
        let changes = self.seen.as_ref().is_some_and(|seen| {
            seen.rung == look.rung && seen.key == look.key && seen.sigs != look.sigs
        });
        self.seen = Some(look.clone());
        changes
    }

    /// The kept picture, if it has not gone out yet.
    fn show(&mut self) -> Option<Frame> {
        let kept = self.kept.take_if(|kept| !self.shown.contains(&kept.look))?;
        self.shown.push(kept.look);
        Some(kept.frame)
    }
}

/// A display that is on again, until the capture's first live frame.
struct Lit {
    since: tokio::time::Instant,
    /// Of the dark before it, and of no other.
    kept: Option<Kept>,
}

/// A session's capture that hands out no frame while the display is off, and
/// says what it waits for ([`ScreenCapture::waits_for`]): the pump then tells
/// the viewer, and sends its last picture to nobody. An unlocked computer's
/// goes out first, once. The wait ends with the first live frame, not with the
/// display: a last picture sent in between would take the viewer's notice away
/// and stand there as live.
pub(crate) struct DisplayGate {
    inner: Box<dyn ScreenCapture>,
    /// It owns what the gate keeps of this module, so that ends with the
    /// capture.
    host: Box<dyn Host>,
    dark: Option<Dark>,
    /// The dark ended, and no live frame has come yet.
    lit: Option<Lit>,
    /// The viewer has the last picture there is: a live one and then the dark
    /// of an unlocked computer, or that dark's own.
    has: bool,
}

impl DisplayGate {
    fn new(inner: Box<dyn ScreenCapture>, host: Box<dyn Host>) -> Self {
        Self {
            inner,
            host,
            dark: None,
            lit: None,
            has: false,
        }
    }

    /// One frame of the capture, for a look at the dark display. An error
    /// proves nothing and goes no further: the pump would open the capture
    /// again, and again, on a display that is off. One that still stands when
    /// the dark ends reaches the pump then.
    async fn look(&mut self) -> Option<Kept> {
        let taken = self.inner.next_frame().await.unwrap_or_else(|e| {
            tracing::debug!(%e, "capture: a look at the dark display failed (#5632)");
            None
        });
        // A black one stands in the place of one that cannot be read back,
        // which is no picture.
        let mut frame = taken?.in_memory()?;
        frame.damage = Damage::Unknown;
        let look = Look::of(self.inner.rung(), &frame);
        Some(Kept { look, frame })
    }

    /// No frame, except the one that proves the picture live, and an unlocked
    /// computer's, once.
    async fn in_the_dark(&mut self, off: Off) -> Result<Option<Frame>> {
        self.lit = None;
        let now = tokio::time::Instant::now();
        if self.dark.as_ref().is_none_or(|dark| dark.off != off) {
            tracing::info!(
                lock = ?off.lock,
                "capture: the display is off; no live frame until it is on again, and the viewer is told (#5632)"
            );
            self.has &= off.lock == Lock::Open;
            let before = self.dark.replace(Dark::new(off, now));
            // The first reading of the lock is no news of the picture: a look
            // that was a moment too early may have taken the only one.
            if let (Some(dark), Some(before)) = (&mut self.dark, before)
                && before.off.lock == Lock::Unread
            {
                dark.kept = before.kept;
            }
        }
        if self.dark.as_ref().is_some_and(|dark| now < dark.look_at) {
            tokio::time::sleep(DARK_POLL).await;
            return Ok(None);
        }
        let taken = self.look().await;
        let Some(dark) = &mut self.dark else {
            return Ok(None);
        };
        dark.look_at = now + LOOK_EVERY;
        if let Some(taken) = taken {
            if dark.changes(&taken.look, now) && self.host.disprove(off) {
                self.dark = None;
                self.has = true;
                tracing::info!(
                    backend = self.inner.backend(),
                    rung = taken.look.rung,
                    "capture: the display is off, but its picture goes on, so it is live; the frames go on until Windows' word or the lock changes (#5632)"
                );
                return Ok(Some(taken.frame));
            }
            dark.kept = Some(taken);
        }
        // Not if the lock has moved since: then the picture may be another's.
        if off.lock != Lock::Open || self.host.off() != Some(off) {
            return Ok(None);
        }
        let shown = dark.show();
        if shown.is_some() {
            self.has = true;
            tracing::info!(
                rung = self.inner.rung(),
                "capture: the computer is unlocked and its display is off; its picture goes out once, and the viewer is told that it may be old (#5632)"
            );
        }
        Ok(shown)
    }
}

#[async_trait::async_trait]
impl ScreenCapture for DisplayGate {
    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        if let Some(off) = self.host.off() {
            return self.in_the_dark(off).await;
        }
        if let Some(dark) = self.dark.take() {
            self.lit = Some(Lit {
                since: tokio::time::Instant::now(),
                kept: dark.kept,
            });
            tracing::info!(
                rung = self.inner.rung(),
                "capture: the display is no longer dark (#5632)"
            );
        }
        let mut got = self.inner.next_frame().await;
        let Some(lit) = &mut self.lit else {
            self.has |= matches!(got, Ok(Some(_)));
            return got;
        };
        let (rung, after) = (self.inner.rung(), lit.since.elapsed());
        match &mut got {
            Ok(Some(live)) => {
                // What it says has changed since may be since a look's frame.
                live.damage = Damage::Unknown;
                self.has = true;
                tracing::info!(
                    rung,
                    after_ms = after.as_millis() as u64,
                    "capture: the first live frame after the dark (#5632)"
                );
            }
            _ if after < LIVE_WITHIN => return got,
            Ok(None) => {
                if let Some(kept) = lit.kept.take().filter(|kept| kept.look.rung == rung) {
                    tracing::info!(
                        rung,
                        "capture: nothing has changed since the last look at the dark display; its picture goes out (#5632)"
                    );
                    self.has = true;
                    got = Ok(Some(kept.frame));
                }
            }
            Err(_) => {}
        }
        self.lit = None;
        got
    }

    fn waits_for(&self) -> Option<WaitFor> {
        if self.dark.is_some() || self.lit.is_some() {
            Some(if self.has {
                WaitFor::DisplayOld
            } else {
                WaitFor::DisplayWake
            })
        } else {
            self.inner.waits_for()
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
    use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    use tokio::sync::watch;
    use tokio_util::sync::{CancellationToken, DropGuard};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, POWERBROADCAST_SETTING,
        PowerSettingRegisterNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;
    use windows_sys::core::GUID;

    use super::{DisplayGate, Host, Keep, Off, Screen, ScreenCapture, Words, guarded, wakes};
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

    static WORDS: Words = Words::new();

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

    /// What the captures of this process share.
    struct Shared {
        keep: Keep<ScreenHold>,
        /// The lock as it was read last, from the first capture on; the guard
        /// ends the watch with the last.
        lock: Option<(watch::Receiver<Option<Observed>>, DropGuard)>,
    }

    static SHARED: Mutex<Shared> = Mutex::new(Shared {
        keep: Keep::new(),
        lock: None,
    });

    fn shared() -> MutexGuard<'static, Shared> {
        SHARED.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One capture of a session, from before its open to its drop.
    pub(crate) struct Opening {
        lock: watch::Receiver<Option<Observed>>,
        /// Off only under `ROOMLERD_MEDIA_WAITING=0`.
        tells: bool,
    }

    impl Drop for Opening {
        fn drop(&mut self) {
            let mut shared = shared();
            if shared.keep.end(Instant::now()) {
                shared.lock = None;
            }
        }
    }

    impl Opening {
        /// The capture that was opened, behind its gate. One that captures
        /// nothing (`NoopCapture`) says why itself, and has no gate.
        pub(crate) fn gate(self, capture: Box<dyn ScreenCapture>) -> Box<dyn ScreenCapture> {
            if capture.unavailable().is_some() {
                return capture;
            }
            Box::new(DisplayGate::new(capture, Box::new(self)))
        }
    }

    impl Host for Opening {
        /// Not while a per-user worker shows its padlock: that is no old
        /// picture, and it says more.
        fn off(&self) -> Option<Off> {
            if !self.tells || self.lock.borrow().is_some_and(Observed::holds) {
                return None;
            }
            WORDS.off()
        }

        fn disprove(&self, off: Off) -> bool {
            WORDS.disprove(off)
        }
    }

    /// A session's capture is about to open. `None` under the kill switch.
    pub(crate) async fn opening() -> Option<Opening> {
        if !tunnel_core::env::flag("WIN_DISPLAY_WAKE", true) {
            return None;
        }
        listen();
        let system = is_system_worker();
        let (opening, fresh) = {
            let mut shared = shared();
            let began = shared.keep.begin(Instant::now());
            let lock = match &shared.lock {
                Some((lock, _)) if !began.first => lock.clone(),
                _ => {
                    // Nobody read it between the last capture and this one.
                    WORDS.lock_reads(None);
                    let (tell, lock) = watch::channel(None);
                    let end = CancellationToken::new();
                    tokio::spawn(watch_the_lock(system, began.run, end.clone(), tell));
                    shared.lock = Some((lock.clone(), end.drop_guard()));
                    lock
                }
            };
            let tells = crate::capture::waits_are_told();
            (Opening { lock, tells }, began.fresh)
        };
        static WAITED: AtomicBool = AtomicBool::new(false);
        if !WAITED.swap(true, Ordering::AcqRel) {
            until(FIRST_WORD_WITHIN, || WORDS.screen() != Screen::Unread).await;
        }
        if system && fresh && WORDS.off().is_some() {
            until(LOCK_WITHIN, || opening.lock.borrow().is_some()).await;
            let seen = *opening.lock.borrow();
            let guarded = match seen {
                Some(seen) => is_guarded(seen).await,
                None => false,
            };
            if wakes(fresh, WORDS.off().is_some(), guarded) {
                let asked = Instant::now();
                let taken = crate::power::wake_display();
                let on = until(LIT_WITHIN, || WORDS.screen() == Screen::On).await;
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
        // more, which counts as unlocked.
        WORDS.lock_reads(None);
        let _ = tell.send(None);
        shared().keep.read(run, false, || None);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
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
        /// A frame on the next ask alone, as Desktop Duplication has one when
        /// something changed.
        once: bool,
        /// What happens while the next ask runs.
        meanwhile: Option<Box<dyn FnOnce() + Send>>,
        fails: bool,
        rung: &'static str,
        size: (u32, u32),
    }

    struct Fake(Arc<Mutex<Screenful>>);

    #[async_trait::async_trait]
    impl ScreenCapture for Fake {
        async fn next_frame(&mut self) -> Result<Option<Frame>> {
            tokio::time::sleep(Duration::from_millis(16)).await;
            let mut s = self.0.lock().unwrap();
            s.asked += 1;
            if let Some(meanwhile) = s.meanwhile.take() {
                meanwhile();
            }
            if s.fails {
                anyhow::bail!("the duplication is refused");
            }
            let (width, height) = s.size;
            let once = std::mem::take(&mut s.once);
            Ok((s.frame || once).then(|| Frame {
                width,
                height,
                stride: width * 4,
                pixel_format: PixelFormat::Bgra,
                data: vec![s.picture; (width * height * 4) as usize].into(),
                monotonic_us: u64::from(s.asked),
                monitor: 0,
                // "Nothing changed", against the frame before it.
                damage: Damage::Tracked(Vec::new()),
                source: None,
            }))
        }
        fn monitor_count(&self) -> u8 {
            1
        }
        fn rung(&self) -> &'static str {
            self.0.lock().unwrap().rung
        }
        fn refresh_hz(&self) -> Option<u16> {
            Some(60)
        }
    }

    impl Host for Arc<Words> {
        fn off(&self) -> Option<Off> {
            Words::off(self)
        }
        fn disprove(&self, off: Off) -> bool {
            Words::disprove(self, off)
        }
    }

    struct Rig {
        gate: DisplayGate,
        /// What Windows says, as its callback would.
        words: Arc<Words>,
        screen: Arc<Mutex<Screenful>>,
    }

    impl Rig {
        /// On a locked computer, whose dark picture is never sent.
        fn new(said: u32) -> Self {
            Self::with(LOCKED, said)
        }

        fn with(lock: Option<LockRead>, said: u32) -> Self {
            let words = Arc::new(Words::new());
            words.lock_reads(lock);
            words.say(said);
            Self::beside(words)
        }

        /// Another capture of the same process.
        fn beside(words: Arc<Words>) -> Self {
            let screen = Arc::new(Mutex::new(Screenful {
                asked: 0,
                picture: 7,
                frame: true,
                once: false,
                meanwhile: None,
                fails: false,
                rung: "gdi",
                size: (128, 72),
            }));
            let gate = DisplayGate::new(Box::new(Fake(screen.clone())), Box::new(words.clone()));
            Self {
                gate,
                words,
                screen,
            }
        }

        fn screen(&self) -> std::sync::MutexGuard<'_, Screenful> {
            self.screen.lock().unwrap()
        }

        /// Ask as a pump does, for `secs` of time: how many frames came.
        /// Every empty of a dark display says what it waits for, and only an
        /// unlocked one that the viewer has a picture.
        async fn frames_in(&mut self, secs: f32) -> u32 {
            let until = tokio::time::Instant::now() + Duration::from_secs_f32(secs);
            let mut frames = 0;
            while tokio::time::Instant::now() < until {
                if self.gate.next_frame().await.expect("no error").is_some() {
                    frames += 1;
                } else if let Some(off) = self.words.off() {
                    let waits = self.gate.waits_for();
                    assert!(
                        waits == Some(WaitFor::DisplayWake)
                            || waits == Some(WaitFor::DisplayOld) && off.lock == Lock::Open,
                        "{waits:?} under {off:?}"
                    );
                }
            }
            frames
        }

        /// A dark display under Desktop Duplication: the pump has the picture
        /// from before, and the capture is silent.
        async fn silent_dark() -> Self {
            Self::silent_dark_with(LOCKED).await
        }

        async fn silent_dark_with(lock: Option<LockRead>) -> Self {
            let mut r = Self::with(lock, ON);
            r.screen().rung = "dxgi-direct";
            assert!(r.gate.next_frame().await.expect("no error").is_some());
            r.screen().frame = false;
            r.words.say(OFF);
            assert_eq!(r.frames_in(0.5).await, 0);
            r
        }

        /// A look takes the one new picture there is.
        async fn a_look_takes(&mut self, picture: u8) {
            {
                let mut s = self.screen();
                (s.picture, s.once) = (picture, true);
            }
            assert_eq!(self.frames_in(1.2).await, 0);
            assert!(!self.screen().once, "a look took it");
        }

        /// The next frame, and how long it took, as a pump meets it: no empty
        /// before it may let the pump send its own last picture again.
        async fn next_picture(&mut self) -> (Frame, Duration) {
            let from = tokio::time::Instant::now();
            while from.elapsed() < Duration::from_secs(60) {
                if let Some(frame) = self.gate.next_frame().await.expect("no error") {
                    return (frame, from.elapsed());
                }
                assert!(self.gate.waits_for().is_some());
            }
            panic!("no picture in a minute");
        }
    }

    const OFF: u32 = 0;
    const ON: u32 = 1;
    const UNLOCKED: Option<LockRead> = Some((Some(false), true));
    const LOCKED: Option<LockRead> = Some((Some(true), false));

    /// The fault: GDI hands out the old picture on every ask. While the
    /// display is off no frame goes out, however long it takes, the pump is
    /// told what it waits for from the first empty on, and the capture is
    /// looked at once a second, no more. The frames go on by themselves.
    #[tokio::test(start_paused = true)]
    async fn a_dark_display_gives_no_frame_and_says_what_it_waits_for() {
        let mut r = Rig::new(OFF);
        assert_eq!(r.frames_in(600.0).await, 0, "the old picture is no proof");
        let asked = r.screen().asked;
        assert!((550..=601).contains(&asked), "looked at {asked} times");

        r.words.say(ON);
        assert!(r.gate.next_frame().await.expect("no error").is_some());
        assert_eq!(r.gate.waits_for(), None, "a live frame ends the wait");

        // And in the middle of a session, whoever turned it off.
        r.words.say(OFF);
        assert!(r.gate.next_frame().await.expect("no error").is_none());
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));
    }

    /// Windows says "off" on a host that goes on drawing (Windows Server with
    /// nobody locked, no monitor, a virtual display): the picture changes, so it
    /// is live and the frames go on, for this capture and for one beside it.
    #[tokio::test(start_paused = true)]
    async fn a_picture_that_goes_on_in_the_dark_is_live() {
        for (lock, shown) in [(LOCKED, 0), (UNLOCKED, 1)] {
            let mut r = Rig::with(lock, OFF);
            assert_eq!(r.frames_in(6.0).await, shown);
            r.screen().picture = 8;
            assert!(r.frames_in(1.2).await > 1, "the frames go on");
            assert_eq!(r.gate.waits_for(), None, "and the notice goes");
            // And they go on over a screen that stands still.
            assert!(r.frames_in(60.0).await > 1000);
            let mut next = Rig::beside(r.words.clone());
            assert!(next.gate.next_frame().await.expect("no error").is_some());
        }
    }

    /// An unlocked computer, its display off and its desktop still: nothing
    /// says whether Windows still draws it. So the viewer gets its picture,
    /// whole and once, as it would without this module, and is told over it
    /// that it may be old for as long as the dark lasts. At a session's start,
    /// and in the middle of one.
    ///
    /// Red: no picture, one on every look, or the wait without a picture.
    #[tokio::test(start_paused = true)]
    async fn an_unlocked_computers_picture_goes_out_once_and_the_notice_stays() {
        for live_before in [false, true] {
            let mut r = Rig::with(UNLOCKED, if live_before { ON } else { OFF });
            if live_before {
                assert!(r.frames_in(1.0).await > 1);
                r.words.say(OFF);
            }
            let (frame, after) = r.next_picture().await;
            assert!(after < Duration::from_millis(100), "at once: {after:?}");
            assert_eq!(frame.cpu()[0], 7);
            assert!(matches!(frame.damage, Damage::Unknown), "whole");
            assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld));
            assert_eq!(r.frames_in(600.0).await, 0, "once");
            assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld));
        }
    }

    /// Desktop Duplication, silent in the dark: what the viewer saw live is the
    /// last picture, so the notice lies over it. A capture that opened in the
    /// dark and never had one has nothing to show, and says so.
    #[tokio::test(start_paused = true)]
    async fn a_silent_capture_leaves_the_viewer_the_picture_it_has() {
        let mut r = Rig::silent_dark_with(UNLOCKED).await;
        assert_eq!(r.frames_in(60.0).await, 0);
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld));

        let mut r = Rig::with(UNLOCKED, OFF);
        r.screen().frame = false;
        assert_eq!(r.frames_in(60.0).await, 0);
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));
        // It falls back to GDI, which has one.
        {
            let mut s = r.screen();
            (s.rung, s.frame) = ("gdi", true);
        }
        assert_eq!(r.frames_in(60.0).await, 1);
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld));
    }

    /// Each different picture goes out once: the last that Windows drew can
    /// come a look after the first, and the viewer must not be left with the
    /// one before it. A capture that moves between two arms and back does not
    /// take the notice away for ever.
    ///
    /// Red: the first look's alone, or whatever differs from the last one.
    #[tokio::test(start_paused = true)]
    async fn each_different_picture_of_the_dark_goes_out_once() {
        let mut r = Rig::with(UNLOCKED, OFF);
        assert_eq!(r.frames_in(0.5).await, 1);
        r.screen().picture = 8;
        let (frame, _) = r.next_picture().await;
        assert_eq!(frame.cpu()[0], 8, "what was drawn last");
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld), "no proof");
        assert_eq!(r.frames_in(10.0).await, 0);
        let mut frames = 0;
        for round in 0..20 {
            {
                let mut s = r.screen();
                (s.rung, s.picture) = if round % 2 == 0 {
                    ("dxgi-direct", 9)
                } else {
                    ("gdi", 8)
                };
            }
            frames += r.frames_in(5.0).await;
        }
        assert_eq!(frames, 1, "the other arm's, once");
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld));
    }

    /// Locked, at the sign-in screen, or with the lock not known, no picture of
    /// the dark goes out and the notice says nothing of one, also after one
    /// went out unlocked. A lock that comes while a look is under way counts:
    /// the picture may be the lock's.
    ///
    /// Red: the lock not asked, or not asked again after the look.
    #[tokio::test(start_paused = true)]
    async fn only_an_unlocked_computers_dark_picture_goes_out() {
        for then in [LOCKED, Some((Some(false), false)), Some((None, true)), None] {
            let mut r = Rig::with(then, OFF);
            assert_eq!(r.frames_in(30.0).await, 0, "{then:?}");
            assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));

            let mut r = Rig::with(UNLOCKED, OFF);
            assert_eq!(r.frames_in(30.0).await, 1);
            r.words.lock_reads(then);
            assert_eq!(r.frames_in(30.0).await, 0, "{then:?}");
            assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));
        }
        let mut r = Rig::with(UNLOCKED, OFF);
        let words = r.words.clone();
        r.screen().meanwhile = Some(Box::new(move || words.lock_reads(LOCKED)));
        assert_eq!(r.frames_in(30.0).await, 0, "locked during the look");
    }

    /// A reopen looks before its run has read the lock, and Desktop Duplication
    /// hands the one picture it has to that look. Read as unlocked a moment
    /// later, the picture goes out; read as locked, it does not.
    ///
    /// Red: the look from before the first reading dropped.
    #[tokio::test(start_paused = true)]
    async fn the_only_picture_is_not_lost_to_a_look_before_the_lock_was_read() {
        for (lock, shown) in [(UNLOCKED, 1), (LOCKED, 0)] {
            let mut r = Rig::with(None, OFF);
            {
                let mut s = r.screen();
                (s.rung, s.frame) = ("dxgi-direct", false);
            }
            r.a_look_takes(8).await;
            r.words.lock_reads(lock);
            assert_eq!(r.frames_in(30.0).await, shown, "{lock:?}");
        }
    }

    /// The notice goes by itself once the screen is live, and nobody has to
    /// touch anything for it. With "on", and a screen on which nothing moves
    /// afterwards: the wait ends within [`LIVE_WITHIN`], and the newest picture
    /// goes out if a look had taken it. And with no "on" at all, where GDI's
    /// picture goes on: at the look that sees it.
    ///
    /// Red: the wait not ended on a still screen, or not at the proof.
    #[tokio::test(start_paused = true)]
    async fn the_notice_goes_by_itself_once_the_screen_is_live() {
        // "On", and nothing moves: the look had taken the newest picture.
        let mut r = Rig::silent_dark_with(UNLOCKED).await;
        {
            let mut s = r.screen();
            (s.picture, s.once) = (8, true);
        }
        let (frame, _) = r.next_picture().await;
        assert_eq!(frame.cpu()[0], 8, "shown in the dark already");
        r.words.say(ON);
        let lit = tokio::time::Instant::now();
        let _ = r.gate.next_frame().await;
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayOld), "still dark");
        while r.gate.waits_for().is_some() {
            let _ = r.gate.next_frame().await;
            assert!(lit.elapsed() < LIVE_WITHIN + Duration::from_millis(100));
        }

        // "On", with GDI: its next picture is live.
        let mut r = Rig::with(UNLOCKED, OFF);
        assert_eq!(r.frames_in(30.0).await, 1);
        r.words.say(ON);
        assert!(r.gate.next_frame().await.expect("no error").is_some());
        assert_eq!(r.gate.waits_for(), None);

        // No "on": a change on the screen.
        let mut r = Rig::with(UNLOCKED, OFF);
        assert_eq!(r.frames_in(30.0).await, 1);
        r.screen().picture = 8;
        let (frame, after) = r.next_picture().await;
        assert_eq!(frame.cpu()[0], 8);
        assert!(
            after <= LOOK_EVERY + Duration::from_millis(100),
            "{after:?}"
        );
        assert_eq!(r.gate.waits_for(), None);
    }

    /// That "off" alone: once Windows has said "on", its next "off" counts.
    #[tokio::test(start_paused = true)]
    async fn the_off_after_the_next_on_counts_again() {
        let mut r = Rig::new(OFF);
        r.frames_in(6.0).await;
        r.screen().picture = 8;
        assert!(r.frames_in(1.2).await > 1);
        // The same word again is the same "off".
        r.words.say(OFF);
        assert!(r.frames_in(1.0).await > 1);
        r.words.say(ON);
        assert!(r.frames_in(1.0).await > 1);
        r.words.say(OFF);
        assert_eq!(r.frames_in(60.0).await, 0);
    }

    /// The proof was made on an unlocked desktop. Locked under the same "off",
    /// the computer draws nothing more, and the picture that GDI goes on giving
    /// is the old one: not a frame of it goes out, and the viewer is told. So
    /// with a UAC prompt, with no answer on the lock, and with nobody reading
    /// it. Unlocked again, the dark is looked at anew.
    ///
    /// Red: the proof bound to the "off" alone, as before this cell.
    #[tokio::test(start_paused = true)]
    async fn a_proof_ends_with_the_lock_it_was_made_under() {
        let uac = Some((Some(false), false));
        for then in [LOCKED, uac, Some((None, false)), Some((None, true)), None] {
            let mut r = Rig::with(UNLOCKED, OFF);
            r.frames_in(6.0).await;
            r.screen().picture = 8;
            assert!(r.frames_in(1.2).await > 1);
            r.words.lock_reads(UNLOCKED);
            assert!(r.frames_in(1.0).await > 1, "the same reading again");

            r.words.lock_reads(then);
            assert_eq!(r.frames_in(60.0).await, 0, "{then:?}");
            r.words.lock_reads(UNLOCKED);
            let again = r.frames_in(60.0).await;
            assert_eq!(again, 1, "unlocked again after {then:?}: shown, not live");
            r.screen().picture = 9;
            assert!(r.frames_in(1.2).await > 1, "and proved anew");
        }
    }

    /// A lock turns the picture into another one, once: black, or the lock
    /// screen as it was drawn last. That is no picture that goes on.
    ///
    /// Red: the look from before the lock compared with the one after it.
    #[tokio::test(start_paused = true)]
    async fn the_picture_that_a_lock_leaves_proves_nothing() {
        let mut r = Rig::with(UNLOCKED, OFF);
        assert_eq!(r.frames_in(30.0).await, 1);
        r.words.lock_reads(LOCKED);
        r.screen().picture = 0;
        assert_eq!(r.frames_in(60.0).await, 0);
        r.screen().picture = 1;
        assert!(
            r.frames_in(1.2).await > 1,
            "a lock screen that goes on is live"
        );
    }

    /// While nothing reads the lock, a lock would be missed, so no change is a
    /// proof. And a lock that came while a look was under way is not missed.
    #[tokio::test(start_paused = true)]
    async fn with_nobody_reading_the_lock_no_change_is_a_proof() {
        let mut r = Rig::with(None, OFF);
        for picture in 0..30 {
            r.screen().picture = picture;
            assert_eq!(r.frames_in(1.0).await, 0);
        }
        r.words.lock_reads(UNLOCKED);
        assert_eq!(r.frames_in(6.0).await, 1, "shown, and no proof");
        r.screen().picture = 40;
        assert!(r.frames_in(1.2).await > 1);

        let words = Words::new();
        words.lock_reads(UNLOCKED);
        words.say(OFF);
        let off = words.off().expect("dark");
        words.lock_reads(LOCKED);
        assert!(!words.disprove(off));
        assert!(words.off().is_some_and(|now| now != off));
    }

    /// A capture that fails on a dark display, as Desktop Duplication does: no
    /// error reaches the pump, which would open the capture again and again,
    /// and none is a change of the picture. One that still stands once the
    /// display is on is the pump's.
    #[tokio::test(start_paused = true)]
    async fn a_look_that_fails_proves_nothing_and_opens_nothing_again() {
        let mut r = Rig::new(OFF);
        r.frames_in(6.0).await;
        r.screen().fails = true;
        assert_eq!(r.frames_in(30.0).await, 0);
        assert!(r.screen().asked <= 37, "no more often than a look");
        r.screen().fails = false;
        assert_eq!(r.frames_in(30.0).await, 0, "the same picture after them");
        r.screen().fails = true;
        r.words.say(ON);
        assert!(
            r.gate.next_frame().await.is_err(),
            "the pump opens it again"
        );
    }

    /// Another arm's picture of a screen that stands still, and a picture of
    /// another size, differ from the one before and prove nothing. Nor does
    /// what the first seconds bring: the capture's last frame from before, and
    /// what Windows drew last.
    #[tokio::test(start_paused = true)]
    async fn another_arm_another_size_and_the_first_seconds_prove_nothing() {
        let mut r = Rig::new(OFF);
        for picture in 1..=4 {
            r.screen().picture = picture;
            assert_eq!(r.frames_in(0.6).await, 0, "the first seconds");
        }
        assert_eq!(r.frames_in(6.0).await, 0);
        {
            let mut s = r.screen();
            (s.rung, s.picture) = ("dxgi-direct", 9);
        }
        assert_eq!(r.frames_in(6.0).await, 0, "another arm");
        {
            let mut s = r.screen();
            (s.size, s.picture) = ((256, 72), 10);
        }
        assert_eq!(r.frames_in(6.0).await, 0, "another size");
        r.screen().picture = 11;
        assert!(r.frames_in(1.2).await > 0, "and then a change counts");
    }

    /// An empty ask waits, as the trait's contract has it: a pump does not
    /// spin on a dark display.
    #[tokio::test(start_paused = true)]
    async fn an_ask_of_a_dark_display_takes_its_time() {
        let mut r = Rig::new(OFF);
        let from = tokio::time::Instant::now();
        for _ in 0..40 {
            let _ = r.gate.next_frame().await;
        }
        assert!(from.elapsed() >= DARK_POLL * 36, "{:?}", from.elapsed());
    }

    /// The display is on and the capture has nothing yet: the wait goes on, so
    /// the pump does not send its last picture, which is the old one. It ends
    /// by itself on a screen where nothing changes.
    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_with_the_first_live_frame_not_with_the_display() {
        let mut r = Rig::new(OFF);
        let _ = r.gate.next_frame().await;
        r.words.say(ON);
        r.screen().frame = false;
        let lit = tokio::time::Instant::now();
        while lit.elapsed() < LIVE_WITHIN - Duration::from_millis(50) {
            assert!(r.gate.next_frame().await.expect("no error").is_none());
            assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));
        }
        for _ in 0..8 {
            let _ = r.gate.next_frame().await;
        }
        assert_eq!(r.gate.waits_for(), None, "a still screen is not a dark one");
    }

    /// Desktop Duplication is silent in the dark and has one picture as Windows
    /// composes again. A look takes it before the word "on" is here, and the
    /// screen then stands still. That picture goes out, whole, and the pump's
    /// own last one, from before the dark, is not what the viewer is left with.
    /// So in the dark's first seconds, which prove nothing, as later.
    ///
    /// Red: the last look's frame not kept, as before this cell.
    #[tokio::test(start_paused = true)]
    async fn a_new_picture_that_only_a_look_took_goes_out() {
        for dark_for in [0.0, 6.0] {
            let mut r = Rig::silent_dark().await;
            assert_eq!(r.frames_in(dark_for).await, 0);
            r.a_look_takes(8).await;
            let took = u64::from(r.screen().asked);
            r.words.say(ON);
            let (frame, after) = r.next_picture().await;
            assert_eq!(frame.cpu()[0], 8, "the new one, dark for {dark_for} s");
            assert!(frame.monotonic_us <= took, "with its own time");
            assert!(
                matches!(frame.damage, Damage::Unknown),
                "no partial change of a picture that the pump never got"
            );
            assert!(after >= LIVE_WITHIN && after < LIVE_WITHIN + Duration::from_millis(100));
            assert_eq!(r.gate.waits_for(), None);
            assert_eq!(r.frames_in(60.0).await, 0, "once");
        }
    }

    /// A live frame is newer than what a look took: that one never goes out.
    /// And what the live one says has changed since may be since the look's.
    #[tokio::test(start_paused = true)]
    async fn a_live_frame_comes_before_what_a_look_took() {
        for after in [0.0, 1.0] {
            let mut r = Rig::silent_dark().await;
            r.a_look_takes(8).await;
            r.words.say(ON);
            let _ = r.gate.next_frame().await;
            assert_eq!(r.frames_in(after).await, 0);
            {
                let mut s = r.screen();
                (s.picture, s.once) = (9, true);
            }
            let (frame, _) = r.next_picture().await;
            assert_eq!(frame.cpu()[0], 9);
            assert!(matches!(frame.damage, Damage::Unknown));
            assert_eq!(r.gate.waits_for(), None);
            assert_eq!(r.frames_in(60.0).await, 0, "the look's never comes");
            r.screen().once = true;
            let (frame, _) = r.next_picture().await;
            assert!(
                matches!(frame.damage, Damage::Tracked(_)),
                "the frames after it are the capture's own"
            );
        }
    }

    /// What a look took belongs to its own dark: the next one begins with
    /// nothing, whether a live frame came between them or not.
    #[tokio::test(start_paused = true)]
    async fn a_second_dark_begins_with_nothing_kept() {
        for live_between in [false, true] {
            let mut r = Rig::silent_dark().await;
            r.a_look_takes(8).await;
            r.words.say(ON);
            r.screen().once = live_between;
            assert_eq!(r.frames_in(1.0).await, u32::from(live_between));
            r.words.say(OFF);
            assert_eq!(r.frames_in(6.0).await, 0);
            r.words.say(ON);
            assert_eq!(r.frames_in(60.0).await, 0, "live between: {live_between}");
            assert_eq!(r.gate.waits_for(), None);
        }
    }

    /// A picture from before the lock moved is another picture's: an unlocked
    /// desktop's goes to nobody once the computer is locked, and the lock
    /// screen's does not stand for the desktop.
    ///
    /// Red: every dark taking over what the one before it kept.
    #[tokio::test(start_paused = true)]
    async fn what_a_look_took_before_the_lock_moved_never_goes_out() {
        for (before, after) in [(UNLOCKED, LOCKED), (LOCKED, UNLOCKED)] {
            let mut r = Rig::silent_dark_with(before).await;
            {
                let mut s = r.screen();
                (s.picture, s.once) = (8, true);
            }
            let shown = r.frames_in(1.2).await;
            assert_eq!(shown, u32::from(before == UNLOCKED));
            assert!(!r.screen().once, "a look took it");
            r.words.lock_reads(after);
            assert_eq!(r.frames_in(0.2).await, 0);
            r.words.say(ON);
            assert_eq!(r.frames_in(60.0).await, 0, "{before:?} to {after:?}");
        }
    }

    /// The newest look's picture is the one, whatever its size. Another arm
    /// than the one that took it gives none: what that arm has not said is not
    /// known.
    #[tokio::test(start_paused = true)]
    async fn what_goes_out_is_the_newest_look_s_and_of_the_same_arm() {
        let mut r = Rig::silent_dark().await;
        r.a_look_takes(8).await;
        r.screen().size = (256, 72);
        r.a_look_takes(9).await;
        // A look that fails takes nothing away.
        r.screen().fails = true;
        assert_eq!(r.frames_in(1.2).await, 0);
        r.screen().fails = false;
        r.words.say(ON);
        let (frame, _) = r.next_picture().await;
        assert_eq!((frame.width, frame.cpu()[0]), (256, 9));

        let mut r = Rig::silent_dark().await;
        r.a_look_takes(8).await;
        r.words.say(ON);
        r.screen().rung = "gdi";
        assert_eq!(r.frames_in(60.0).await, 0, "another arm");
        assert_eq!(r.gate.waits_for(), None);
    }

    /// An "off" that a changing picture proved wrong leaves nothing kept: the
    /// frame that proved it goes out, whole, and the rest is the capture's.
    #[tokio::test(start_paused = true)]
    async fn a_proof_leaves_nothing_kept() {
        let mut r = Rig::silent_dark().await;
        assert_eq!(r.frames_in(4.0).await, 0);
        r.a_look_takes(8).await;
        {
            let mut s = r.screen();
            (s.picture, s.once) = (9, true);
        }
        let (frame, _) = r.next_picture().await;
        assert_eq!(frame.cpu()[0], 9);
        assert!(matches!(frame.damage, Damage::Unknown));
        assert_eq!(r.frames_in(60.0).await, 0);
        r.words.say(ON);
        assert_eq!(r.frames_in(60.0).await, 0);
    }

    /// Nothing heard of the display, or a dimmed one: as before.
    #[tokio::test(start_paused = true)]
    async fn a_display_that_is_not_known_or_dimmed_changes_nothing() {
        for said in [1, 2, 3, u32::MAX] {
            let mut r = Rig::new(said);
            assert!(r.gate.next_frame().await.expect("no error").is_some());
            assert_eq!(r.gate.waits_for(), None, "said {said}");
        }
        assert_eq!(Words::new().screen(), Screen::Unread);
        assert_eq!(Words::new().off(), None);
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
        let asked = Cell::new(0);
        let count = || {
            asked.set(asked.get() + 1);
            true
        };
        assert!(!guarded(Some(false), true, count));
        assert!(guarded(Some(true), false, count));
        assert_eq!(asked.get(), 0);
    }

    /// A hold that counts itself.
    struct Counted(Rc<Cell<(u32, u32)>>);
    impl Counted {
        /// `(held now, taken ever)`.
        fn take(seen: &Rc<Cell<(u32, u32)>>) -> Option<Self> {
            let (now, ever) = seen.get();
            seen.set((now + 1, ever + 1));
            Some(Self(seen.clone()))
        }
    }
    impl Drop for Counted {
        fn drop(&mut self) {
            let (now, ever) = self.0.get();
            self.0.set((now - 1, ever));
        }
    }

    /// Lock, unlock, lock in the middle of a session: taken, let go, taken. A
    /// reading that says the same again takes nothing more.
    #[test]
    fn the_hold_follows_the_lock_and_there_is_never_a_second_one() {
        let seen = Rc::new(Cell::new((0, 0)));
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
        // A second capture of the process shares the hold; the last one's end
        // lets go of it.
        let second = keep.begin(Instant::now());
        assert!(!second.first);
        keep.read(second.run, true, || Counted::take(&seen));
        assert_eq!(seen.get(), (1, 2));
        assert!(!keep.end(Instant::now()));
        assert_eq!(seen.get(), (1, 2), "one capture still runs");
        assert!(keep.end(Instant::now()));
        assert_eq!(seen.get(), (0, 2));
    }

    /// A reading that was on its way when its captures ended takes no hold,
    /// neither with none running nor for the run after it.
    #[test]
    fn a_late_reading_holds_nothing() {
        let seen = Rc::new(Cell::new((0, 0)));
        let mut keep = Keep::new();
        let old = keep.begin(Instant::now()).run;
        keep.end(Instant::now());
        keep.read(old, true, || Counted::take(&seen));
        let new = keep.begin(Instant::now()).run;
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
        assert!(!keep.end(t0));
        assert!(keep.end(t0));
        let soon = t0 + super::super::ReopenBackoff::CEIL + Duration::from_secs(1);
        assert!(!keep.begin(soon).fresh, "a pump's longest reopen");
        assert!(keep.end(soon));
        assert!(keep.begin(soon + REOPENED_WITHIN).fresh, "a new viewer");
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
        assert!(body.contains("display::opening()"), "{body}");
    }
}
