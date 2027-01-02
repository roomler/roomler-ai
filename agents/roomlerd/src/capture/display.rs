// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5632 — a viewer, and a Windows display that is off.
//!
//! Windows composes nothing for a display its idle timer switched off. Desktop
//! Duplication is refused or says nothing, and GDI goes on handing out the last
//! picture there was, a whole frame on every ask: a viewer saw a lock screen
//! whose clock stood still, sent as live video.
//!
//! So a session's capture on Windows opens here ([`opening`]) and runs behind a
//! [`DisplayGate`]:
//!
//! | the display | the computer | what happens |
//! |---|---|---|
//! | off, at a session's first capture | locked, or at its sign-in screen | turned on, once |
//! | on | locked, or at its sign-in screen | kept on for as long as a session's capture runs |
//! | off | unlocked, or its lock not known | neither: an unlocked computer is not woken and not held |
//! | off, whatever the reason | any | no frame; the viewer is told ([`WaitFor::DisplayWake`]) |
//! | not known | any | nothing here: as before #5632 |
//!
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

use std::time::{Duration, Instant};

use anyhow::Result;

use super::{CaptureArm, CaptureUnavailable, Frame, ScreenCapture, WaitFor, pointer};

/// A capture that opens this soon after the last one ended is a reopen, or a
/// viewer that came back: it wakes nothing. A pump's own reopen waits 10 s at
/// most ([`super::ReopenBackoff`]), and a viewer's page redials within that.
const REOPENED_WITHIN: Duration = Duration::from_secs(15);

/// How often a dark display is looked at again. What a wake costs the viewer.
const DARK_POLL: Duration = Duration::from_millis(50);

/// After the display is on again, how long the capture's first live frame is
/// waited for before the pump may send its last picture again. By then a
/// capture that has nothing has said that nothing changed.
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

/// Whether the display is turned on for a capture that opens.
fn wakes(fresh: bool, screen: Screen, guarded: bool) -> bool {
    fresh && screen == Screen::Off && guarded
}

/// Where a [`DisplayGate`] stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// The capture's frames pass.
    Open,
    /// The display is off: the capture is not asked.
    Dark,
    /// The display is on since then, and no live frame has come yet.
    Lit(tokio::time::Instant),
}

/// A session's capture that hands out no frame while the display is off, and
/// says what it waits for ([`ScreenCapture::waits_for`]): the pump then tells
/// the viewer, and sends its last picture to nobody. The wait ends with the
/// first live frame, not with the display: a last picture sent in between
/// would take the viewer's notice away and stand there as live.
pub(crate) struct DisplayGate {
    inner: Box<dyn ScreenCapture>,
    /// Whether the display is off and frames are to stop. It owns what the
    /// gate keeps of this module, so that ends with the capture.
    dark: Box<dyn Fn() -> bool + Send>,
    gate: Gate,
}

impl DisplayGate {
    fn new(inner: Box<dyn ScreenCapture>, dark: impl Fn() -> bool + Send + 'static) -> Self {
        Self {
            inner,
            dark: Box::new(dark),
            gate: Gate::Open,
        }
    }
}

#[async_trait::async_trait]
impl ScreenCapture for DisplayGate {
    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        if (self.dark)() {
            if self.gate != Gate::Dark {
                self.gate = Gate::Dark;
                tracing::info!(
                    "capture: the display is off; no frame until it is on again, and the viewer is told (#5632)"
                );
            }
            tokio::time::sleep(DARK_POLL).await;
            return Ok(None);
        }
        if self.gate == Gate::Dark {
            self.gate = Gate::Lit(tokio::time::Instant::now());
            tracing::info!("capture: the display is on again (#5632)");
        }
        let got = self.inner.next_frame().await;
        if let Gate::Lit(since) = self.gate
            && (matches!(got, Ok(Some(_))) || since.elapsed() >= LIVE_WITHIN)
        {
            self.gate = Gate::Open;
        }
        got
    }

    fn waits_for(&self) -> Option<WaitFor> {
        match self.gate {
            Gate::Open => self.inner.waits_for(),
            Gate::Dark | Gate::Lit(_) => Some(WaitFor::DisplayWake),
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
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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

    use super::{DisplayGate, Keep, Screen, ScreenCapture, guarded, wakes};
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
    /// one, and the capture starts on GDI.
    const LIT_WITHIN: Duration = Duration::from_millis(1500);
    /// The steps of those waits.
    const STEP: Duration = Duration::from_millis(10);
    /// How soon the sign-in screen is asked about again while it is not
    /// answered: no lock reading moves when a person has just signed out.
    const ASK_AGAIN: Duration = Duration::from_secs(2);

    /// `GUID_SESSION_DISPLAY_STATUS`: the display of this process's session. A
    /// worker in the console session hears the console's; one in a Remote
    /// Desktop session hears its own, where the console's may well be off.
    const SESSION_DISPLAY: GUID = GUID::from_u128(0x2b84c20e_ad23_4ddf_93db_05ffbd7efca5);

    const NOT_SAID: u32 = u32::MAX;
    static SAID: AtomicU32 = AtomicU32::new(NOT_SAID);

    fn screen() -> Screen {
        Screen::said(SAID.load(Ordering::Acquire))
    }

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
                SAID.store(data.read_unaligned(), Ordering::Release);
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
            Box::new(DisplayGate::new(capture, move || self.dark()))
        }

        /// Whether the display is off and the frames stop. Not while a
        /// per-user worker shows its padlock: that is no old picture, and it
        /// says more.
        fn dark(&self) -> bool {
            self.tells
                && screen() == Screen::Off
                && !self.lock.borrow().is_some_and(Observed::holds)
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
                    let (tell, lock) = watch::channel(None);
                    let end = CancellationToken::new();
                    tokio::spawn(watch_the_lock(system, began.run, end.clone(), tell));
                    shared.lock = Some((lock.clone(), end.drop_guard()));
                    lock
                }
            };
            let tells = tunnel_core::env::flag("MEDIA_WAITING", true);
            (Opening { lock, tells }, began.fresh)
        };
        static WAITED: AtomicBool = AtomicBool::new(false);
        if !WAITED.swap(true, Ordering::AcqRel) {
            until(FIRST_WORD_WITHIN, || screen() != Screen::Unread).await;
        }
        if system && fresh && screen() == Screen::Off {
            until(LOCK_WITHIN, || opening.lock.borrow().is_some()).await;
            let seen = *opening.lock.borrow();
            let guarded = match seen {
                Some(seen) => is_guarded(seen).await,
                None => false,
            };
            if wakes(fresh, screen(), guarded) {
                let asked = Instant::now();
                let taken = crate::power::wake_display();
                let on = until(LIT_WITHIN, || screen() == Screen::On).await;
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
        let _ = tell.send(None);
        shared().keep.read(run, false, || None);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    use super::*;
    use crate::capture::{Damage, PixelFormat};

    /// A capture that hands out what it was given: GDI's, when it always has a
    /// frame.
    struct Fake {
        asked: Arc<AtomicUsize>,
        has_frame: Arc<AtomicU8>,
    }

    #[async_trait::async_trait]
    impl ScreenCapture for Fake {
        async fn next_frame(&mut self) -> Result<Option<Frame>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(16)).await;
            Ok((self.has_frame.load(Ordering::SeqCst) == 1).then(|| Frame {
                width: 2,
                height: 2,
                stride: 8,
                pixel_format: PixelFormat::Bgra,
                data: vec![0; 16].into(),
                monotonic_us: 0,
                monitor: 0,
                damage: Damage::Unknown,
                source: None,
            }))
        }
        fn monitor_count(&self) -> u8 {
            1
        }
        fn refresh_hz(&self) -> Option<u16> {
            Some(60)
        }
    }

    struct Rig {
        gate: DisplayGate,
        asked: Arc<AtomicUsize>,
        has_frame: Arc<AtomicU8>,
        /// The display's number, as Windows says it.
        said: Arc<AtomicU8>,
    }

    fn rig(said: u8) -> Rig {
        let (asked, has_frame, said) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicU8::new(1)),
            Arc::new(AtomicU8::new(said)),
        );
        let fake = Fake {
            asked: asked.clone(),
            has_frame: has_frame.clone(),
        };
        let hears = said.clone();
        let gate = DisplayGate::new(Box::new(fake), move || {
            Screen::said(u32::from(hears.load(Ordering::SeqCst))) == Screen::Off
        });
        Rig {
            gate,
            asked,
            has_frame,
            said,
        }
    }

    /// The fault: GDI hands out the old picture on every ask. While the
    /// display is off the capture is not even asked, the pump is told what it
    /// waits for from the first empty on, and the frames go on by themselves.
    #[tokio::test(start_paused = true)]
    async fn a_dark_display_gives_no_frame_and_says_what_it_waits_for() {
        let mut r = rig(0);
        for _ in 0..40 {
            assert!(r.gate.next_frame().await.expect("no error").is_none());
            assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));
        }
        assert_eq!(r.asked.load(Ordering::SeqCst), 0, "no old picture is taken");

        r.said.store(1, Ordering::SeqCst);
        assert!(r.gate.next_frame().await.expect("no error").is_some());
        assert_eq!(r.gate.waits_for(), None, "a live frame ends the wait");

        // And in the middle of a session, whoever turned it off.
        r.said.store(0, Ordering::SeqCst);
        assert!(r.gate.next_frame().await.expect("no error").is_none());
        assert_eq!(r.gate.waits_for(), Some(WaitFor::DisplayWake));
    }

    /// An empty ask waits, as the trait's contract has it: a pump does not
    /// spin on a dark display.
    #[tokio::test(start_paused = true)]
    async fn an_ask_of_a_dark_display_takes_its_time() {
        let mut r = rig(0);
        let from = tokio::time::Instant::now();
        for _ in 0..20 {
            let _ = r.gate.next_frame().await;
        }
        assert!(from.elapsed() >= DARK_POLL * 20, "{:?}", from.elapsed());
    }

    /// The display is on and the capture has nothing yet: the wait goes on, so
    /// the pump does not send its last picture, which is the old one. It ends
    /// by itself on a screen where nothing changes.
    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_with_the_first_live_frame_not_with_the_display() {
        let mut r = rig(0);
        let _ = r.gate.next_frame().await;
        r.said.store(1, Ordering::SeqCst);
        r.has_frame.store(0, Ordering::SeqCst);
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

    /// Nothing heard of the display, or a dimmed one: as before.
    #[tokio::test(start_paused = true)]
    async fn a_display_that_is_not_known_or_dimmed_changes_nothing() {
        for said in [1, 2, 3, u8::MAX] {
            let mut r = rig(said);
            assert!(r.gate.next_frame().await.expect("no error").is_some());
            assert_eq!(r.gate.waits_for(), None, "said {said}");
        }
        assert_eq!(Screen::said(u32::MAX), Screen::Unread);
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
            for screen in [Screen::On, Screen::Off, Screen::Unread] {
                for guarded in [false, true] {
                    assert_eq!(
                        wakes(fresh, screen, guarded),
                        fresh && guarded && screen == Screen::Off,
                        "fresh {fresh}, {screen:?}, guarded {guarded}"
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
