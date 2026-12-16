// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3272 — the pump's side of [`ScreenCapture::next_frame`]'s contract: an
//! empty comes after a bounded wait, and nothing loops on one at full speed.
//!
//! The RTP pump is the first to run on this. It took the SYSTEM-context backend
//! straight, with no sleep of its own, and on a still screen it asked about
//! 90,000 times a second: most of a core, and a log flood that crowded the
//! heartbeats out of the uploader.
//!
//! FR-135 R4a (FR-98 C7, #3275) moves the two DataChannel pumps here too, behind
//! the `capture_wait` media path ([`dc_capture_wait`]): off by default, on from
//! `rc_media_canary` (the device's own, or pushed: FR-167 D23). With it on a
//! pump opens its capture paced,
//! runs [`EmptyGuard::rest`] where it slept on an empty, and lets go of its
//! capture before it reopens one. The opt-in goes when that path has been read
//! in the field (#3275's delete).
//!
//! [`ScreenCapture::next_frame`]: super::ScreenCapture::next_frame

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// The shortest an empty may take. It is what a backend that returns at once is
/// held to (the scrap arm, whose acquire takes a fixed 0, and a pointer-only
/// update), and the pump-side sleep the FFmpeg DC pump has had since rc.99: about
/// 450 asks a second, against 90,000.
pub const EMPTY_FLOOR: Duration = Duration::from_millis(2);

/// An empty faster than this did no waiting at all. Under a millisecond is a
/// round trip and a return, not a timer.
const INSTANT_BELOW: Duration = Duration::from_millis(1);

/// How many instant empties in a row, with no frame between them, make a spin.
///
/// One alone is not. A pull backend paces each ask from the last one, so after
/// an encode longer than a frame period its next ask is already due and comes
/// straight back if nothing changed (X11's damage tracker, DRM). The ask after
/// that one sleeps.
const SPINNING_AFTER: u32 = 3;

/// How often a still screen logs that it is still, in time. It used to count
/// empties, which made the line as fast as the capture was: 362 lines a second
/// on a spinning host, 96.7 % of what its uploader sent.
pub const IDLE_LINE_EVERY: Duration = Duration::from_secs(5);

/// How soon after the last encode an owed keyframe re-encodes a still screen:
/// at most 4 times a second, however often a browser on a lossy link asks.
pub const OWED_KEYFRAME_MIN_GAP: Duration = Duration::from_millis(250);

/// `ROOMLERD_RTP_CAPTURE_WAIT`, default on. Off, the RTP pump does not opt in
/// and arms no guard: the capture and its open run as they did before #3272.
/// Read once per pump (FR-70: no per-frame reads). Env only, by the operator's
/// decision: it is a kill switch for the first release, not a setting
/// (`docs/encoders.md`).
pub fn rtp_capture_wait_enabled() -> bool {
    tunnel_core::env::flag("RTP_CAPTURE_WAIT", true)
}

/// FR-135 R4a (#3275) — does this session's DataChannel pump take
/// [`ScreenCapture::next_frame`]'s contract? Read once per pump, where its
/// capture opens (FR-70: no per-frame reads). `true` opens the capture paced,
/// arms the pump's [`EmptyGuard`], runs [`EmptyGuard::rest`] where the pump
/// slept on an empty, and lets go of the capture before each reopen. `false` is
/// the pump as it has always run, its own sleep on every empty included.
///
/// The switch is the `capture_wait` media path (`crate::media_paths`): off by
/// default, on from `rc_media_canary` (the device's own, or pushed: FR-167
/// D23), and sent back by `rc_media_legacy`. Two kinds of session keep their sleeps with it on,
/// and say so once ([`dc_held_back`]).
///
/// `staged` is what the pump states, never what its paths say: whether it puts
/// a paced capture on a capture stage on its `capture_stage` path. The FFmpeg
/// pump does (`stage::dc_capture_stage`). The VP9-444 pump passes `false`:
/// it reads its stage after this answer (`vp9_stage::Opens`, #5033), so its
/// Mac keeps the hold whatever `high_refresh` says ([`mac_wakes_on_delivery`]).
///
/// [`ScreenCapture::next_frame`]: super::ScreenCapture::next_frame
pub fn dc_capture_wait(paths: &crate::media_paths::MediaPaths, staged: bool) -> bool {
    // Off, the default: the hold is not read either, so such a pump starts
    // with no read it did not make before.
    if !paths.is_new(crate::media_paths::MediaPath::CaptureWait) {
        return false;
    }
    // R17 PR 3: the class is read only for a session on GPU frames whose
    // `cross_adapter` is on ([`lands`]).
    let gpu_frames = gpu_frames_at_open();
    // R12 (FR-167 #4996): on the `high_refresh` path a Mac's capture that a
    // stage paces waits on its stream's delivery, the event wake the hold
    // waits for. FR-167 R5 PR 2: the proof is read only for a session on GPU
    // frames whose `zero_copy_shared` is on ([`shares`]).
    let held = held_for(
        cfg!(target_os = "macos"),
        mac_wakes_on_delivery(paths, staged),
        gpu_frames,
        || lands(paths),
        || shares(paths),
    );
    dc_capture_wait_on(paths, held)
}

/// [`dc_capture_wait`]'s hold from what it reads, with nothing read here: a
/// Mac build whose capture does not wake on delivery is held for `macos`, and
/// a session on GPU frames that neither land on another adapter (`lands`) nor
/// go out on device B (`shares`) for `gpu_frames`. Neither switch lifts the
/// other's hold: `high_refresh` lifts only the Mac's, through `mac_wakes`, and
/// `cross_adapter` and `zero_copy_shared` only the GPU frames'. `lands` and
/// `shares` are asked only for GPU frames, in that order, as each logs a line
/// when it is asked.
fn held_for(
    macos_build: bool,
    mac_wakes: bool,
    gpu_frames: bool,
    lands: impl FnOnce() -> bool,
    shares: impl FnOnce() -> bool,
) -> Option<&'static str> {
    let gpu_frames = gpu_frames && !lands() && !shares();
    dc_held_back(macos_build && !mac_wakes, gpu_frames)
}

/// FR-167 R5 PR 2 — whether this session's GPU frames go out on device B of
/// the two-device form (`system_context::zero_copy_shared`): its
/// `zero_copy_shared` path is on, and the session's claim will take device B.
/// Such a session is not held back for `gpu_frames` ([`dc_held_back`]), so its
/// pump waits in the capture: the wait holds device A's lock, and the encoder
/// reads its frames on B.
///
/// FR-167 D31 (#5014): the hold and the claim read ONE predicate,
/// `encode::caps::shared::covers`: does the proof cover every proven GPU-input
/// cell of the panel's vendor, and at least one. The claim reads the vendor
/// off its capture's device A; this read comes before any device exists, so
/// it walks to the adapter that owns the primary output, the one device A is
/// made on (`system_context::zero_copy_shared::panel_cells_now`). Before #5014
/// it asked only whether the proof answered every cell it was asked, which
/// lifted the hold of a session the claim then refused (an NVIDIA-driven
/// panel after an Intel session's proof; a cell adopted after the proof), and
/// such a session read every frame back on the CPU for its life.
///
/// A read, never an ask, and the proof first: the proof is asked only by a
/// session's open in the SYSTEM worker's DXGI arm, so a User worker, whose
/// capture is WGC or scrap, reads `not_asked`, and so does a first session,
/// whose open starts the child. A proof that proved no cell covers no list
/// (`Proof::proves_none`), so such a session keeps the hold and walks no
/// adapter. A walk that fails keeps the hold. A wrong answer costs speed (a
/// held session that could have waited, or, should the panel move between
/// this read and the capture's open, a waiting one on CPU frames), never a
/// stall: the capture-hold rule is unchanged for every frame on A.
fn shares(paths: &crate::media_paths::MediaPaths) -> bool {
    shares_with(paths, crate::encode::caps::shared::current, panel_cells)
}

/// [`shares`], with the proof and the walk passed in: `panel_cells` is the
/// panel vendor's proven GPU-input cells now, or why the walk failed.
pub(crate) fn shares_with(
    paths: &crate::media_paths::MediaPaths,
    proof: impl FnOnce() -> crate::encode::caps::shared::Proof,
    panel_cells: impl FnOnce() -> Result<Vec<String>, String>,
) -> bool {
    if !paths.is_new(crate::media_paths::MediaPath::ZeroCopyShared) {
        return false;
    }
    let proof = proof();
    let verdict = match proof.proves_none() {
        Some(why) => Err(why.to_string()),
        None => match panel_cells() {
            Ok(cells) => crate::encode::caps::shared::covers(&cells, &proof),
            Err(why) => Err(format!("walk_failed:{why}")),
        },
    };
    let shares = verdict.is_ok();
    tracing::info!(
        shares,
        why = verdict.as_ref().err().map_or("covered", String::as_str),
        proof = %proof,
        "FR-167 R5: zero_copy_shared is on for this session: its capture hold reads the gpu-shared proof"
    );
    shares
}

/// The panel vendor's proven GPU-input cells now, on a build with the
/// SYSTEM-context DXGI arm (`system_context::zero_copy_shared::panel_cells_now`).
/// No other build claims a session for device B.
fn panel_cells() -> Result<Vec<String>, String> {
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    {
        crate::system_context::zero_copy_shared::panel_cells_now()
    }
    #[cfg(not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )))]
    {
        Err("this build has no SYSTEM-context DXGI arm".into())
    }
}

/// FR-135 R17 PR 3 — whether this session's GPU frames land on another
/// adapter's device (`system_context::cross_adapter`): its `cross_adapter` path
/// is on, and this host is in the route's class. Such a session is not held back
/// for `gpu_frames` ([`dc_held_back`]), so its pump waits in the capture.
///
/// ⚠️ The capture-hold rule stays as it is: a capture that waits hands out no
/// GPU frame from its own device (`let gpu_frames = wait_ms == 0;` in
/// `system_context::dxgi_direct`), because the wait holds that device's lock
/// and an encoder reads a GPU frame on it from another thread. Landed frames
/// are the one exception: they sit on the encoder adapter's device, which the
/// waiting capture never locks. A claimed capture hands out no GPU frame on the
/// panel's device at all, waiting or not. So a wrong answer here costs speed (a
/// held session that could have waited, or a waiting one on CPU frames until
/// its route opens), never a stall.
///
/// The class comes from the class cache that the SYSTEM capture's thread writes
/// at every backend open, from the duplication's own adapter ([`note_class`]).
/// While the cache is empty, as on a worker's first session, whose pump asks
/// before any capture thread has bound to `WinSta0`, the adapters are walked; a
/// walk that fails keeps the hold. One line says which: `cache`, `walk` or
/// `walk_failed`. Only the SYSTEM worker's capture lands a frame, because
/// `capture::open_with` gives the DXGI arm to that worker alone, so in a User
/// worker, whose capture is WGC or scrap, the walk reads no class ([`walk_in`]).
fn lands(paths: &crate::media_paths::MediaPaths) -> bool {
    if !paths.is_new(crate::media_paths::MediaPath::CrossAdapter) {
        return false;
    }
    #[cfg(test)]
    if let Some(class) = CLASS_STAND_IN.with(std::cell::Cell::get) {
        return class;
    }
    let (class, source) = class_from(CLASS.load(Ordering::Acquire), class_walk);
    tracing::info!(
        class,
        source,
        "FR-135 R17: cross_adapter is on for this session: its capture hold reads the route's class"
    );
    class
}

/// R17 PR 3 — the class cache: [`CLASS_UNREAD`] until a SYSTEM capture's backend
/// opens, then what that open read.
static CLASS: AtomicU8 = AtomicU8::new(CLASS_UNREAD);
const CLASS_UNREAD: u8 = 0;
const NOT_IN_CLASS: u8 = 1;
const IN_CLASS: u8 = 2;

fn class_cell(class: bool) -> u8 {
    if class { IN_CLASS } else { NOT_IN_CLASS }
}

/// R17 PR 3 — what a SYSTEM capture's backend open read of the route's class,
/// from the duplication's own adapter: the truth [`lands`] reads first. A
/// re-climb, a `reset` and a display change write it again.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn note_class(class: bool) {
    CLASS.store(class_cell(class), Ordering::Release);
}

/// The class from the cache's `cell`, or from `walk` while the cache is empty:
/// the class, and where it came from. A failed walk reads as not in the class.
fn class_from(cell: u8, walk: impl FnOnce() -> Result<bool, String>) -> (bool, &'static str) {
    match cell {
        IN_CLASS => (true, "cache"),
        NOT_IN_CLASS => (false, "cache"),
        _ => match walk() {
            Ok(class) => (class, "walk"),
            Err(_) => (false, "walk_failed"),
        },
    }
}

/// The adapters walked now, on a build with the SYSTEM-context DXGI arm
/// (`system_context::cross_adapter::class_now`), in the SYSTEM worker alone
/// ([`walk_in`]). No other build lands a frame.
fn class_walk() -> Result<bool, String> {
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    {
        let system_worker = crate::system_context::worker_role::probe_self()
            .map(|role| role.is_system_context())
            .map_err(|e| format!("worker_role:{e:#}"));
        walk_in(
            system_worker,
            crate::system_context::cross_adapter::class_now,
        )
    }
    #[cfg(not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )))]
    {
        Err("this build has no SYSTEM-context DXGI arm".into())
    }
}

/// The walk in this worker. Only the SYSTEM worker's DXGI arm lands a frame:
/// `capture::open_with` gives that arm to `WorkerRole::SystemContext` alone,
/// and a User worker, or one whose role does not read, takes the WGC or scrap
/// cascade, whose GPU frames stay on the device they come from. So a User
/// worker walks no adapter and reads no class, and its session on GPU frames
/// keeps the hold, as before R17. A role that does not read fails the walk,
/// which keeps the hold too.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
fn walk_in(
    system_worker: Result<bool, String>,
    class_now: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    if system_worker? {
        class_now()
    } else {
        Ok(false)
    }
}

#[cfg(test)]
thread_local! {
    /// A test's own class, for its thread only ([`with_class`]).
    static CLASS_STAND_IN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with `class` as the route's class on this thread, as a host in it (or
/// not) would read it: no cache, no walk.
#[cfg(test)]
pub(crate) fn with_class<T>(class: bool, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CLASS_STAND_IN.with(|c| c.set(None));
        }
    }
    CLASS_STAND_IN.with(|c| c.set(Some(class)));
    let _reset = Reset;
    f()
}

/// What a pump's open hands its capture (FR-135 R17 widens R4a's answer here,
/// so a pump's call changes by a line or not at all). A `bool` is R4a's answer
/// alone, with the readback off: the RTP pump's, and every open outside a pump.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Open {
    /// R4a: [`ScreenCapture::next_frame`]'s contract
    /// (`capture::open_async`).
    ///
    /// [`ScreenCapture::next_frame`]: super::ScreenCapture::next_frame
    pub paced: bool,
    /// R17's `copy_readback` on for this session: a SYSTEM-context capture
    /// reads its frames through the COPY queue where `gpu-cross` proved it
    /// (`system_context::copy_readback`). Every other capture ignores it.
    pub copy_readback: bool,
    /// R17 PR 3's `cross_adapter` on for this session: a SYSTEM-context capture
    /// on a host in the route's class lands its GPU frames on NVENC's adapter
    /// where `gpu-cross` proved the route (`system_context::cross_adapter`).
    /// Off, its worker makes nothing of it. Every other capture ignores it.
    pub cross_adapter: bool,
    /// FR-167 R5 PR 2's `zero_copy_shared` on for this session: a
    /// SYSTEM-context capture hands its GPU frames out on device B, made by
    /// its adapter's LUID, where the `gpu-shared` child proved the form
    /// (`system_context::zero_copy_shared`). Off, its worker makes nothing of
    /// it. Every other capture ignores it.
    pub zero_copy_shared: bool,
    /// FR-167 D34 (#5035; R12's handover, #4996): `one_clock` on for a paced
    /// open that a capture stage paces ([`dc_open`]'s `staged`), at every
    /// rate, so the stage's cadence is this capture's one gate
    /// ([`super::gate::Pacer::Stage`]): WGC, scrap and the SYSTEM-context GDI
    /// arm keep no gate of their own, WGC's update interval moves with the
    /// rate at once, and a Mac's capture waits on its stream's delivery (a
    /// Mac opens paced only on `high_refresh`, [`mac_wakes_on_delivery`]).
    /// `high_refresh` stands on `one_clock`, so its sessions hand over as
    /// they did. Every other capture ignores it
    /// ([`super::ScreenCapture::paced_by_stage`]).
    pub paced_by_stage: bool,
    /// The session whose `rc:media-plan` the capture writes its moves to.
    pub session: Option<bson::oid::ObjectId>,
}

impl From<bool> for Open {
    fn from(paced: bool) -> Self {
        Self {
            paced,
            ..Self::default()
        }
    }
}

/// A DataChannel pump's open: R4a's `paced` ([`dc_capture_wait`]), and this
/// session's `copy_readback`, `cross_adapter`, `zero_copy_shared` and
/// `one_clock`. Read once per pump, as `paced` is.
///
/// `one_clock` (FR-167 D34, which `high_refresh` stands on) hands the
/// capture's pace to a stage only on an open that a
/// stage paces: `paced`, and `staged`, which the pump states, since no path
/// can say whether a stage will run. The FFmpeg pump passes its stage's
/// decision at its first open (`stage::dc_capture_stage`), `true` in the
/// stage's own opener, and `false` at its reopens, which run only with no
/// stage. The VP9-444 pump does the same from its one decision
/// (`vp9_stage::Opens`, #5033): its first open and its stage's reopen pass
/// it, and its own reopen `false`. An open with
/// nothing to pace it keeps its backend's own gate whatever its paths say:
/// WGC's period and slot-first gate, scrap's period and bucket, the SYSTEM-context GDI
/// bucket (without which GDI ran 58-61 frames a second at a 30 target, #3272),
/// and a Mac's poll. So does a session R4a holds back, which opens unpaced.
pub fn dc_open(
    paced: bool,
    staged: bool,
    paths: &crate::media_paths::MediaPaths,
    session: bson::oid::ObjectId,
) -> Open {
    Open {
        paced,
        copy_readback: paths.is_new(crate::media_paths::MediaPath::CopyReadback),
        cross_adapter: paths.is_new(crate::media_paths::MediaPath::CrossAdapter),
        zero_copy_shared: paths.is_new(crate::media_paths::MediaPath::ZeroCopyShared),
        paced_by_stage: paced && staged && paths.is_new(crate::media_paths::MediaPath::OneClock),
        session: Some(session),
    }
}

/// [`dc_capture_wait`] for a session that is `held` back, or is not: the switch
/// first, then the hold.
fn dc_capture_wait_on(paths: &crate::media_paths::MediaPaths, held: Option<&'static str>) -> bool {
    let asked = paths.is_new(crate::media_paths::MediaPath::CaptureWait);
    if asked && let Some(why) = held {
        tracing::info!(
            why,
            "FR-135 R4a: capture_wait is on, and this session's pump keeps its own sleeps"
        );
    }
    asked && held.is_none()
}

/// FR-135 R12 (FR-167 #4996) — whether a Mac's capture on this session waits
/// on its display stream's delivery instead of polling for it: the
/// `high_refresh` path in a pump that puts its capture on a stage (`staged`),
/// whose paced open gives the scrap backend the vendored scrap's
/// `frame_within` (`scrap_backend::capture_one_blocking`). A pump with no
/// stage keeps the hold: its capture would open with no gate and nothing to
/// pace it ([`dc_open`]). Read where the pump's `capture_wait` is decided,
/// once per pump. FR-167 D34: it stays on `high_refresh`, not `one_clock`:
/// with `one_clock` alone a Mac keeps R4a's hold, opens unpaced, and hands no
/// pace to its stage, as before D34.
fn mac_wakes_on_delivery(paths: &crate::media_paths::MediaPaths, staged: bool) -> bool {
    staged && paths.is_new(crate::media_paths::MediaPath::HighRefresh)
}

/// Why a session keeps its pump's sleeps whatever the switch says.
///
/// - `macos`: its capture polls for a frame every 2 ms, and nobody has read
///   that arm on this path (FR-135 §7.5). On the `high_refresh` path in a pump
///   with a capture stage the capture waits on the stream's delivery instead
///   (R12, [`mac_wakes_on_delivery`]), and a Mac is not held back there: the
///   R12 canary on a Mac is that arm's first read.
/// - `gpu_frames`: its capture delivers frames on the GPU. A capture that waits
///   keeps its frames off the GPU, because the wait holds the device's lock and
///   the encoder reads a GPU frame on that device (`dxgi_direct.rs`), so
///   waiting would turn zero-copy off behind the session's back. R17 PR 3: a
///   session whose frames land on another adapter's device is not this
///   ([`lands`]), and FR-167 R5 PR 2: nor is one whose frames go out on device
///   B ([`shares`]).
fn dc_held_back(macos: bool, gpu_frames: bool) -> Option<&'static str> {
    if macos {
        Some("macos")
    } else if gpu_frames {
        Some("gpu_frames")
    } else {
        None
    }
}

/// Whether a capture opening now delivers GPU frames, on a build that has the
/// Windows GPU form (`gpu_frame::gpu_frames_at_open`: the `zero_copy` switch and
/// FR-132's list). `false` on every other build. macOS has a GPU form of its
/// own, and [`dc_held_back`] rules macOS out before this is read.
fn gpu_frames_at_open() -> bool {
    #[cfg(all(
        target_os = "windows",
        any(feature = "mf-encoder", feature = "wgc-capture")
    ))]
    {
        super::gpu_frame::gpu_frames_at_open()
    }
    #[cfg(not(all(
        target_os = "windows",
        any(feature = "mf-encoder", feature = "wgc-capture")
    )))]
    {
        false
    }
}

/// How often a line that would otherwise run at a pump's ask rate is written.
pub const FLOOD_LINE_EVERY: Duration = Duration::from_secs(5);

/// A log line held to one per `every`, on time, across the process (#3275).
///
/// For a line whose arm runs once per ask. A count of asks is no limit: it runs
/// as fast as the capture does (a `% 150` wrote about 3 lines a second at the
/// floor's 450 asks, where its comment said one per 5 s), and a line with no
/// limit at all wrote 450.
#[derive(Debug)]
pub struct LineEvery {
    every: Duration,
    /// When the line was last due, and how many it has stood in for since.
    state: std::sync::Mutex<(Option<Instant>, u64)>,
}

impl LineEvery {
    pub const fn new(every: Duration) -> Self {
        Self {
            every,
            state: std::sync::Mutex::new((None, 0)),
        }
    }

    /// `Some(skipped)` when the line is due at `now`, with how many it stood in
    /// for since the last one. `None` keeps quiet, and counts.
    pub fn due(&self, now: Instant) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = state.0
            && now.saturating_duration_since(last) < self.every
        {
            state.1 += 1;
            return None;
        }
        let skipped = state.1;
        *state = (Some(now), 0);
        Some(skipped)
    }
}

/// What is left of [`EMPTY_FLOOR`] after an empty that took `took`.
pub fn floor_remaining(took: Duration) -> Duration {
    EMPTY_FLOOR.saturating_sub(took)
}

/// Does a still screen re-encode its last frame now? At the pump's `keepalive`,
/// or sooner for a keyframe that is owed: nothing else answers one on a still
/// screen, and a session whose first frame beat its transport has no picture
/// until one is answered.
pub fn re_encode_due(idle_for: Duration, keepalive: Duration, keyframe_owed: bool) -> bool {
    idle_for >= keepalive || (keyframe_owed && idle_for >= OWED_KEYFRAME_MIN_GAP)
}

/// Is the idle line due, `last` being when it was last written (or when the
/// pump started)?
pub fn idle_line_due(last: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last) >= IDLE_LINE_EVERY
}

/// FR-135 R12 C14 — the cadence grid, once: the RTP, VP9-444 and FFmpeg
/// data-channel pumps each carried a copy, and R8's encode stage a fourth.
///
/// At a paced rate a pump takes its frames on an even grid at that rate
/// instead of a ragged mix of gaps (FR-1 P5, FR-112 P2). The slots run from
/// consumption: the next one is an interval after the take, so a pass longer
/// than the interval degrades to the natural cadence, never a burst. Unpaced,
/// there is no slot. The pump does its own wait (a tokio sleep, or the stage's
/// own), so each one times it as it did; this holds only the arithmetic.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PaceGrid {
    due: Option<Instant>,
}

impl PaceGrid {
    /// One slot's length at `fps`; 0 counts as 1.
    pub fn interval(fps: u32) -> Duration {
        Duration::from_micros(1_000_000 / u64::from(fps.max(1)))
    }

    /// The next take's slot, `None` unpaced: what the capture stage is told
    /// (`stage::Stage::due`).
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    /// The slot this take waits for: only at a paced rate, and only when it
    /// lies after `now`.
    pub fn ahead(&self, paced: Option<u32>, now: Instant) -> Option<Instant> {
        paced.and(self.due).filter(|&due| due > now)
    }

    /// After the wait, at `now`: the next slot is one interval ahead at the
    /// paced rate, or none unpaced.
    pub fn took(&mut self, paced: Option<u32>, now: Instant) {
        self.due = paced.map(|fps| now + Self::interval(fps));
    }
}

/// Watches a pump's empties, so a backend that breaks the contract costs a
/// warning and 2 ms each rather than a core.
///
/// Every backend the fleet runs passes today, the SYSTEM-context one because the
/// RTP pump opted in. This is here for the next one: the last spin went unseen
/// for months, because an empty loop looks like a healthy idle host.
#[derive(Debug, Default)]
pub struct EmptyGuard {
    armed: bool,
    in_a_row: u32,
    warned: bool,
}

impl EmptyGuard {
    /// `armed` false is the kill switch: every call answers nothing.
    pub fn new(armed: bool) -> Self {
        Self {
            armed,
            ..Self::default()
        }
    }

    /// A frame arrived, so whatever came before it was no spin.
    pub fn on_frame(&mut self) {
        self.in_a_row = 0;
    }

    /// An `Ok(None)` that took `took`. Returns the sleep it owes, zero for an
    /// empty that waited, and warns once a run of them shows a spin.
    pub fn on_empty(&mut self, took: Duration, backend: &str) -> Duration {
        if !self.armed {
            return Duration::ZERO;
        }
        if took >= INSTANT_BELOW {
            self.in_a_row = 0;
            return Duration::ZERO;
        }
        self.in_a_row = self.in_a_row.saturating_add(1);
        if self.in_a_row >= SPINNING_AFTER && !self.warned {
            self.warned = true;
            tracing::warn!(
                backend,
                took_us = took.as_micros() as u64,
                "capture backend answers `no frame` at once, breaking next_frame's contract: flooring each one at 2 ms (#3272)"
            );
        }
        EMPTY_FLOOR
    }

    /// FR-135 R4a — a pump's whole rest on an `Ok(None)` that took `took`:
    /// nothing after an empty that waited, [`EMPTY_FLOOR`] after one that came
    /// straight back. It is what a DataChannel pump runs in place of its own
    /// sleep on a session that waits in the capture ([`dc_capture_wait`]).
    pub async fn rest(&mut self, took: Duration, backend: &str) {
        let owed = self.on_empty(took, backend);
        if !owed.is_zero() {
            tokio::time::sleep(owed).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Frame, ScreenCapture};
    use anyhow::Result;

    const INSTANT: Duration = Duration::from_micros(20);

    /// The copy each pump carried before C14, as one pass: the wait it made
    /// (`due - now`, taken before the wait) and the slot it left (`after` is
    /// the `Instant::now()` read after the wait).
    fn the_pumps_copy(
        paced: Option<u32>,
        pace_due: Option<Instant>,
        now: Instant,
        after: Instant,
    ) -> (Option<Duration>, Option<Instant>) {
        if let Some(paced) = paced {
            let interval = Duration::from_micros(1_000_000 / paced.max(1) as u64);
            let mut slept = None;
            if let Some(due) = pace_due
                && due > now
            {
                slept = Some(due - now);
            }
            (slept, Some(after + interval))
        } else {
            (None, None)
        }
    }

    /// FR-135 R12 C14 — the grid is the pumps' copy, pass for pass: the same
    /// wait and the same next slot at every rate from unpaced to 240, from no
    /// slot, a slot ahead, one just past and one long gone.
    #[test]
    fn the_grid_waits_and_slots_as_the_pumps_copy_did() {
        let t0 = Instant::now();
        let rates = std::iter::once(None).chain((0..=240).map(Some));
        for paced in rates {
            for due in [
                None,
                Some(t0 + Duration::from_millis(7)),
                Some(t0),
                Some(t0 + Duration::from_micros(1)),
            ] {
                for (now, after) in [
                    (t0, t0 + Duration::from_millis(7)),
                    (t0 + Duration::from_millis(3), t0 + Duration::from_millis(9)),
                    (t0 + Duration::from_secs(2), t0 + Duration::from_secs(2)),
                ] {
                    let (slept, next) = the_pumps_copy(paced, due, now, after);
                    let mut grid = PaceGrid { due };
                    let waited = grid.ahead(paced, now).map(|d| d - now);
                    grid.took(paced, after);
                    assert_eq!((waited, grid.due()), (slept, next), "{paced:?} {due:?}");
                }
            }
        }
    }

    /// FR-135 R12 C14 — the slot's length: 0 counts as 1 fps, and 120 and 144
    /// keep the microsecond the pumps' integer division gave.
    #[test]
    fn the_grid_s_interval_at_the_rates_above_60() {
        assert_eq!(PaceGrid::interval(0), Duration::from_secs(1));
        assert_eq!(PaceGrid::interval(1), Duration::from_secs(1));
        assert_eq!(PaceGrid::interval(60), Duration::from_micros(16_666));
        assert_eq!(PaceGrid::interval(120), Duration::from_micros(8_333));
        assert_eq!(PaceGrid::interval(144), Duration::from_micros(6_944));
        assert_eq!(PaceGrid::default().due(), None);
    }

    /// A backend that breaks the contract: it answers at once, always.
    struct Spinner;

    #[async_trait::async_trait]
    impl ScreenCapture for Spinner {
        async fn next_frame(&mut self) -> Result<Option<Frame>> {
            Ok(None)
        }
        fn monitor_count(&self) -> u8 {
            1
        }
        fn backend(&self) -> &'static str {
            "spinner"
        }
        // A test double: no display.
        fn refresh_hz(&self) -> Option<u16> {
            None
        }
    }

    /// The RTP pump's `Ok(None)` arm against a backend that spins: however fast
    /// the backend answers, the loop asks at most once per floor.
    #[tokio::test]
    async fn a_backend_that_answers_at_once_is_floored() {
        let mut capturer = Spinner;
        let mut guard = EmptyGuard::new(true);
        let started = Instant::now();
        const ASKS: u32 = 25;
        for _ in 0..ASKS {
            assert!(capturer.next_frame().await.unwrap().is_none());
            // Not read off the clock: a stall of a millisecond on a busy runner
            // would read as a wait, and that empty rightly owes nothing.
            let floor = guard.on_empty(INSTANT, capturer.backend());
            assert_eq!(floor, EMPTY_FLOOR);
            tokio::time::sleep(floor).await;
        }
        assert!(guard.warned, "a spin is said out loud");
        assert!(
            started.elapsed() >= EMPTY_FLOOR * ASKS,
            "{ASKS} asks in {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn one_instant_empty_is_not_a_spin_and_a_frame_or_a_wait_clears_the_run() {
        // After a slow encode a pull backend's next ask comes straight back.
        // It still owes its floor, but says nothing: this is a healthy X11 host.
        let mut guard = EmptyGuard::new(true);
        for _ in 0..(SPINNING_AFTER - 1) {
            assert_eq!(guard.on_empty(INSTANT, "x"), EMPTY_FLOOR);
        }
        assert!(!guard.warned);

        guard.on_frame();
        for _ in 0..(SPINNING_AFTER - 1) {
            guard.on_empty(INSTANT, "x");
        }
        assert!(!guard.warned, "a frame between them ends the run");

        assert_eq!(
            guard.on_empty(Duration::from_millis(16), "x"),
            Duration::ZERO
        );
        for _ in 0..(SPINNING_AFTER - 1) {
            guard.on_empty(INSTANT, "x");
        }
        assert!(!guard.warned, "an empty that waited ends the run");

        guard.on_empty(INSTANT, "x");
        assert!(guard.warned, "the third in a row is a spin");
    }

    /// The contract's other side: an empty that waited owes nothing, down to
    /// the floor itself, so a backend on its 2 ms floor is not floored twice.
    #[test]
    fn an_empty_that_waited_owes_nothing() {
        let mut guard = EmptyGuard::new(true);
        for took in [
            INSTANT_BELOW,
            EMPTY_FLOOR,
            Duration::from_millis(16),
            Duration::from_millis(100),
        ] {
            assert_eq!(guard.on_empty(took, "x"), Duration::ZERO, "{took:?}");
        }
        assert!(!guard.warned);
    }

    #[test]
    fn the_kill_switch_disarms_the_guard() {
        let mut guard = EmptyGuard::new(false);
        for _ in 0..100 {
            assert_eq!(guard.on_empty(INSTANT, "x"), Duration::ZERO);
        }
        assert!(!guard.warned);
    }

    #[test]
    fn the_floor_is_what_the_empty_has_not_already_spent() {
        assert_eq!(floor_remaining(Duration::ZERO), EMPTY_FLOOR);
        assert_eq!(
            floor_remaining(Duration::from_micros(500)),
            Duration::from_micros(1_500)
        );
        assert_eq!(floor_remaining(EMPTY_FLOOR), Duration::ZERO);
        assert_eq!(floor_remaining(Duration::from_millis(16)), Duration::ZERO);
    }

    /// An owed keyframe does not wait for the keepalive, and however often a
    /// browser asks, a still screen spends at most 4 keyframes a second on it.
    #[test]
    fn an_owed_keyframe_beats_the_keepalive_and_no_more_than_4_times_a_second() {
        const KEEPALIVE: Duration = Duration::from_secs(1);
        const TICK: Duration = Duration::from_millis(16);
        let just_before = |t: Duration| t - Duration::from_millis(1);

        assert!(!re_encode_due(just_before(KEEPALIVE), KEEPALIVE, false));
        assert!(re_encode_due(KEEPALIVE, KEEPALIVE, false));

        assert!(!re_encode_due(
            just_before(OWED_KEYFRAME_MIN_GAP),
            KEEPALIVE,
            true
        ));
        assert!(re_encode_due(OWED_KEYFRAME_MIN_GAP, KEEPALIVE, true));

        // The pump on a still screen, one ask per acquire wait, a keyframe owed
        // on every one of them, for 10 s.
        let (mut idle, mut encodes) = (Duration::ZERO, 0);
        for _ in 0..(10_000 / TICK.as_millis()) {
            idle += TICK;
            if re_encode_due(idle, KEEPALIVE, true) {
                idle = Duration::ZERO;
                encodes += 1;
            }
        }
        assert!((30..=40).contains(&encodes), "{encodes} in 10 s");
    }

    #[test]
    fn the_idle_line_runs_on_time_not_on_empties() {
        let t0 = Instant::now();
        assert!(!idle_line_due(t0, t0));
        assert!(!idle_line_due(
            t0,
            t0 + IDLE_LINE_EVERY - Duration::from_millis(1)
        ));
        assert!(idle_line_due(t0, t0 + IDLE_LINE_EVERY));
        // A clock read before `last` is no line and no panic.
        assert!(!idle_line_due(t0 + IDLE_LINE_EVERY, t0));
    }

    // ----- FR-135 R4a (#3275): the DataChannel pumps on `next_frame`'s contract -----
    //
    // The two pumps are 1,500 and 3,850 lines with a live encoder and a peer
    // connection inside, and each opens its own capture, so no test runs one
    // against a fake capture. The bar is therefore in three parts. A MODEL of a
    // pump's empty arm reads what the pump adds between a frame being ready and
    // the pump picking it up, and how often it asks. Its waiting arm is the
    // helper both pumps call (`EmptyGuard::rest`), its other arm copies their
    // sleeps, and the product's own resolver picks the arm from the two keys.
    // A source test then holds `peer.rs` to that model: the same sleeps, behind
    // the same switch. What the capture itself adds (how fast an acquire
    // returns on a real GPU) is the field A/B's to read, not this file's.

    use crate::media_paths::{self, MediaPath, MediaPaths};

    /// A session's paths as the product resolves them from the two keys' text:
    /// `rc_media_legacy`, then `rc_media_canary`.
    fn paths(legacy: Option<&str>, canary: Option<&str>) -> MediaPaths {
        media_paths::resolve(&media_paths::parse(legacy), &media_paths::parse(canary))
    }

    /// Whether a pump waits in the capture on a session nothing holds back: a
    /// Windows service's, on CPU frames. The switch alone, on every test host.
    fn waits(legacy: Option<&str>, canary: Option<&str>) -> bool {
        dc_capture_wait_on(&paths(legacy, canary), None)
    }

    /// FR-135 R17: a `bool` is R4a's answer alone, with the readback off, so the
    /// RTP pump's open and every open outside a pump keep today's capture. A
    /// DataChannel pump's open carries its session's `copy_readback`, sent back
    /// by `rc_media_legacy` as any path is, and its session.
    #[test]
    fn only_a_dc_pump_s_open_carries_the_readback() {
        for paced in [false, true] {
            assert_eq!(
                Open::from(paced),
                Open {
                    paced,
                    copy_readback: false,
                    cross_adapter: false,
                    zero_copy_shared: false,
                    paced_by_stage: false,
                    session: None
                }
            );
        }
        let session = bson::oid::ObjectId::new();
        let on = dc_open(true, true, &paths(None, Some("copy_readback")), session);
        assert_eq!(
            on,
            Open {
                paced: true,
                copy_readback: true,
                cross_adapter: false,
                zero_copy_shared: false,
                paced_by_stage: false,
                session: Some(session)
            }
        );
        for (legacy, canary) in [
            (None, None),
            (Some("copy_readback"), Some("copy_readback")),
            (None, Some("cross_adapter")),
        ] {
            let open = dc_open(false, true, &paths(legacy, canary), session);
            assert!(!open.copy_readback, "{legacy:?} {canary:?}");
            assert_eq!(open.session, Some(session));
        }
    }

    /// FR-135 R17 PR 3, T10's open: `cross_adapter` reaches a capture only
    /// through a DataChannel pump's open, from the session's own path, and
    /// `rc_media_legacy` sends it back as any path. A `bool` (the RTP pump's,
    /// every open outside a pump) leaves it off, so such a capture's worker
    /// makes nothing of the route.
    #[test]
    fn only_a_dc_pump_s_open_carries_the_route() {
        for paced in [false, true] {
            assert!(!Open::from(paced).cross_adapter);
        }
        assert!(!Open::default().cross_adapter);
        let session = bson::oid::ObjectId::new();
        let on = dc_open(false, true, &paths(None, Some("cross_adapter")), session);
        assert!(on.cross_adapter && !on.copy_readback);
        assert_eq!(on.session, Some(session));
        for (legacy, canary) in [
            (None, None),
            (Some("cross_adapter"), Some("cross_adapter")),
            (None, Some("copy_readback")),
        ] {
            let open = dc_open(true, true, &paths(legacy, canary), session);
            assert!(!open.cross_adapter, "{legacy:?} {canary:?}");
        }
    }

    /// FR-167 D34 (#5035; R12's handover, FR-167 #4996): the stage's pacer
    /// reaches a capture only through a DataChannel pump's PACED open that a
    /// STAGE paces, with `one_clock` on, at every rate: named itself, or
    /// brought by `high_refresh`. Off by default; `rc_media_legacy` sends it
    /// back; an unpaced open (a session R4a holds back, which never reaches
    /// the stage) and an open no stage paces (#5011's review, M1: each pump's
    /// own reopens, and a VP9-444 open its stage does not take, #5033) keep
    /// their backend's gate; a `bool` (the RTP pump's, every open outside a
    /// pump) never carries it.
    #[test]
    fn only_a_paced_dc_open_that_a_stage_paces_hands_the_pace_to_the_stage() {
        for paced in [false, true] {
            assert!(!Open::from(paced).paced_by_stage);
        }
        assert!(!Open::default().paced_by_stage);
        let session = bson::oid::ObjectId::new();
        for canary in [ONE_CLOCK, HIGH_REFRESH] {
            let on = paths(None, Some(canary));
            assert!(on.is_new(MediaPath::OneClock), "{canary}");
            for paced in [false, true] {
                for staged in [false, true] {
                    let open = dc_open(paced, staged, &on, session);
                    assert_eq!(open.paced, paced);
                    assert_eq!(
                        open.paced_by_stage,
                        paced && staged,
                        "{canary}: paced {paced}, staged {staged}"
                    );
                }
            }
        }
        for (legacy, canary) in [
            (None, None),
            (Some("one_clock"), Some(ONE_CLOCK)),
            (Some("one_clock"), Some(HIGH_REFRESH)),
            (Some("high_refresh"), Some(HIGH_REFRESH)),
            (None, Some("capture_wait,capture_stage")),
            (None, Some("capture_wait,capture_stage,dc_sink")),
            (None, Some("high_refresh")),
            (None, Some("one_clock")),
            (None, Some("capture_wait,one_clock")),
        ] {
            for staged in [false, true] {
                let open = dc_open(true, staged, &paths(legacy, canary), session);
                assert!(!open.paced_by_stage, "{legacy:?} {canary:?} {staged}");
            }
        }
    }

    /// The `one_clock` path with the two paths it stands on (FR-167 D34).
    const ONE_CLOCK: &str = "capture_wait,capture_stage,one_clock";

    /// The `high_refresh` path with the three paths it names; it brings
    /// `one_clock` (FR-167 D34).
    const HIGH_REFRESH: &str = "capture_wait,capture_stage,dc_sink,high_refresh";

    /// FR-167 D34 (#5035) — the off arm is the open master made: for every
    /// list that does not name `one_clock`, each paced and staged open hands
    /// the pace over exactly where R12's did (`paced && staged &&
    /// high_refresh`), and every other field reads its own path as before. So
    /// with `one_clock` off the gate of every capture is the one it was; a
    /// list that names `one_clock` without `high_refresh` is the one change.
    #[test]
    fn with_one_clock_unnamed_every_open_hands_over_where_r12_s_did() {
        const NAMES: [&str; 7] = [
            "capture_wait",
            "capture_stage",
            "dc_sink",
            "encode_stage",
            "high_refresh",
            "copy_readback",
            "zero_copy_shared",
        ];
        let session = bson::oid::ObjectId::new();
        for mask in 0u32..(1 << NAMES.len()) {
            let canary: Vec<_> = (0..NAMES.len())
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| NAMES[i])
                .collect();
            let canary = canary.join(",");
            for legacy in [
                None,
                Some("high_refresh"),
                Some("capture_stage"),
                Some("dc_sink"),
            ] {
                let p = paths(legacy, Some(canary.as_str()));
                for paced in [false, true] {
                    for staged in [false, true] {
                        let open = dc_open(paced, staged, &p, session);
                        let r12 = paced && staged && p.is_new(MediaPath::HighRefresh);
                        let case = format!("{legacy:?} {canary:?}: paced {paced}, staged {staged}");
                        assert_eq!(
                            open,
                            Open {
                                paced,
                                copy_readback: p.is_new(MediaPath::CopyReadback),
                                cross_adapter: p.is_new(MediaPath::CrossAdapter),
                                zero_copy_shared: p.is_new(MediaPath::ZeroCopyShared),
                                paced_by_stage: r12,
                                session: Some(session),
                            },
                            "{case}"
                        );
                    }
                }
            }
        }
    }

    /// #5011's review, M1, red without the fix: on the `one_clock` path (named
    /// itself, or brought by `high_refresh`) an open that no stage paces keeps
    /// each backend's own gate, at every rate, and a Mac in a pump with no
    /// stage keeps R4a's hold. Every caller kind that states `staged: false`
    /// reads this: each pump's own reopens (`unstaged`), a VP9-444 open its
    /// stage does not take (#5033), the reopen after a stage that did not
    /// start (`stage::no_stage`), and the reopen after a capture let go at a
    /// pump's own loop (`stage::at_own_loop`, FR-167 D34). The SYSTEM-context
    /// GDI arm runs its bucket on `!open.paced_by_stage`
    /// (`capture_pump::runs_a_gdi_bucket`, its own cell), so `paced_by_stage`
    /// false is its gate kept. A Mac opens paced only on `high_refresh`
    /// (`mac_wakes_on_delivery`): with `one_clock` alone it keeps the hold.
    #[test]
    fn with_one_clock_on_an_open_no_stage_paces_keeps_each_backend_s_gate() {
        use super::super::gate::{Pacer, legacy_period, pull_gates};
        for canary in [ONE_CLOCK, HIGH_REFRESH] {
            let on = paths(None, Some(canary));
            let session = bson::oid::ObjectId::new();
            let own = dc_open(true, false, &on, session);
            assert!(!own.paced_by_stage, "{canary}: GDI keeps its bucket");
            let wgc = Pacer::at_open(own.paced_by_stage);
            assert!(!wgc.is_stage(), "{canary}: WGC keeps its gate");
            for fps in [30, 60, 120, 144] {
                assert!(wgc.gate_at(fps).is_some(), "{canary}: WGC at {fps}");
                let (period, bucket) = pull_gates(own.paced_by_stage, fps);
                assert_eq!(
                    period,
                    legacy_period(fps),
                    "{canary}: scrap's period at {fps}"
                );
                assert_eq!(
                    bucket.is_some(),
                    fps > 60,
                    "{canary}: scrap's bucket at {fps}"
                );
            }
            let mac = |staged| {
                held_for(
                    true,
                    mac_wakes_on_delivery(&on, staged),
                    false,
                    || unreachable!("no GPU frames on a Mac"),
                    || unreachable!("no GPU frames on a Mac"),
                )
            };
            assert_eq!(
                mac(false),
                Some("macos"),
                "{canary}: the Mac keeps the hold"
            );

            // And an open a stage paces hands each over to it, at every rate.
            let staged = dc_open(true, true, &on, session);
            assert!(staged.paced_by_stage, "{canary}");
            assert!(Pacer::at_open(staged.paced_by_stage).is_stage());
            for fps in [30, 60, 120] {
                let (period, bucket) = pull_gates(staged.paced_by_stage, fps);
                assert_eq!(period, Duration::ZERO, "{canary}: at {fps}");
                assert!(bucket.is_none(), "{canary}: at {fps}");
            }
            let wakes = canary == HIGH_REFRESH;
            assert_eq!(
                mac(true),
                (!wakes).then_some("macos"),
                "{canary}: a staged Mac waits on delivery only on high_refresh"
            );
        }
    }

    /// FR-135 R12 (FR-167 #4996): a Mac is held back from `capture_wait`
    /// until its capture waits on the stream's delivery, which is the
    /// `high_refresh` path in a pump that puts the capture on a stage; nothing
    /// else lifts the hold, `one_clock` alone included (FR-167 D34).
    #[test]
    fn a_mac_waits_on_delivery_only_on_the_high_refresh_path_with_a_stage() {
        for staged in [false, true] {
            assert!(!mac_wakes_on_delivery(&paths(None, None), staged));
            assert!(!mac_wakes_on_delivery(
                &paths(None, Some("capture_wait,capture_stage")),
                staged
            ));
            assert!(!mac_wakes_on_delivery(
                &paths(None, Some(ONE_CLOCK)),
                staged
            ));
            assert_eq!(
                mac_wakes_on_delivery(&paths(None, Some(HIGH_REFRESH)), staged),
                staged
            );
            assert!(!mac_wakes_on_delivery(
                &paths(Some("high_refresh"), Some(HIGH_REFRESH)),
                staged
            ));
        }
    }

    /// #5011's review, m4 — the hold over all 32 rows of what it reads: a Mac
    /// build that does not wake on delivery is held for `macos`, GPU frames
    /// that neither land nor go out on device B for `gpu_frames`, and nothing
    /// else is held. `lands` is asked only for GPU frames, and `shares` only
    /// for GPU frames that do not land: each writes a line when asked.
    #[test]
    fn the_hold_over_every_row_of_what_it_reads() {
        for row in 0..32u8 {
            let bit = |i: u8| row & (1 << i) != 0;
            let (macos_build, mac_wakes, gpu_frames, lands, shares) =
                (bit(0), bit(1), bit(2), bit(3), bit(4));
            let asked = std::cell::RefCell::new(Vec::new());
            let held = held_for(
                macos_build,
                mac_wakes,
                gpu_frames,
                || {
                    asked.borrow_mut().push("lands");
                    lands
                },
                || {
                    asked.borrow_mut().push("shares");
                    shares
                },
            );
            let want = match (macos_build, mac_wakes, gpu_frames, lands, shares) {
                (true, false, ..) => Some("macos"),
                (_, _, true, false, false) => Some("gpu_frames"),
                _ => None,
            };
            assert_eq!(held, want, "row {row:05b}");
            let want_asked: &[&str] = match (gpu_frames, lands) {
                (false, _) => &[],
                (true, true) => &["lands"],
                (true, false) => &["lands", "shares"],
            };
            assert_eq!(*asked.borrow(), want_asked, "row {row:05b}");
        }
    }

    /// #5011's review, m4 — the merged hold under its four flag cases
    /// (`high_refresh` and `zero_copy_shared`, each off and on), in a pump
    /// with a stage and one without: on a Mac build, `high_refresh` lifts the
    /// hold only where a stage paces the capture; on a host on GPU frames
    /// that do not land, `zero_copy_shared` lifts it with its proof, and
    /// `high_refresh` never does. Neither lifts the other's hold.
    #[test]
    fn the_merged_hold_under_its_four_flag_cases() {
        let intel = ["h264_qsv"];
        for high_refresh in [false, true] {
            for zero_copy_shared in [false, true] {
                let mut canary = vec!["capture_wait"];
                if high_refresh {
                    canary.extend(["capture_stage", "dc_sink", "high_refresh"]);
                }
                if zero_copy_shared {
                    canary.push("zero_copy_shared");
                }
                let p = paths(None, Some(&canary.join(",")));
                assert_eq!(p.is_new(MediaPath::HighRefresh), high_refresh);
                assert_eq!(p.is_new(MediaPath::ZeroCopyShared), zero_copy_shared);
                for staged in [false, true] {
                    let case = format!(
                        "high_refresh {high_refresh}, zero_copy_shared {zero_copy_shared}, staged {staged}"
                    );
                    let wakes = mac_wakes_on_delivery(&p, staged);
                    let mac = held_for(
                        true,
                        wakes,
                        false,
                        || unreachable!("no GPU frames on a Mac"),
                        || unreachable!("no GPU frames on a Mac"),
                    );
                    let want = !(high_refresh && staged);
                    assert_eq!(mac, want.then_some("macos"), "a Mac: {case}");
                    let gpu = held_for(
                        false,
                        wakes,
                        true,
                        || false,
                        || shares_with(&p, || answered(&intel, &[]), panel(&intel)),
                    );
                    let want = !zero_copy_shared;
                    assert_eq!(gpu, want.then_some("gpu_frames"), "GPU frames: {case}");
                    let cpu = held_for(
                        false,
                        wakes,
                        false,
                        || unreachable!("CPU frames"),
                        || unreachable!("CPU frames"),
                    );
                    assert_eq!(cpu, None, "CPU frames: {case}");
                }
            }
        }
    }

    /// FR-135 R17 PR 3, T14, red first: with the class cache empty (no SYSTEM
    /// capture has opened in this process yet) and the walk failing, the hold
    /// stays: `walk_failed` reads as not in the class. A walk that answers is
    /// taken as it answers.
    #[test]
    fn an_empty_class_cache_and_a_failed_walk_keep_the_hold() {
        assert_eq!(
            class_from(CLASS_UNREAD, || Err("CreateDXGIFactory1".into())),
            (false, "walk_failed")
        );
        assert_eq!(class_from(CLASS_UNREAD, || Ok(true)), (true, "walk"));
        assert_eq!(class_from(CLASS_UNREAD, || Ok(false)), (false, "walk"));
    }

    /// FR-135 R17 PR 3, T15, red first: once a capture's backend open has
    /// written the class, the hold reads the cache and walks nothing.
    #[test]
    fn a_set_class_cache_lifts_the_hold_with_no_walk() {
        let walks = std::cell::Cell::new(0);
        let walk = || {
            walks.set(walks.get() + 1);
            Ok(false)
        };
        assert_eq!(class_from(class_cell(true), walk), (true, "cache"));
        assert_eq!(class_from(class_cell(false), walk), (false, "cache"));
        assert_eq!(walks.get(), 0, "a set cache walks nothing");
    }

    /// FR-135 R17 PR 3, T17, red first: only the SYSTEM worker's capture lands
    /// a frame. A User worker's capture is WGC or scrap, whose GPU frames stay
    /// on their own device, so its walk reads no class and walks no adapter,
    /// whatever the adapters are: its session on GPU frames keeps R4a's hold
    /// and stays off R4b's stage. A role that does not read keeps the hold.
    /// Red: the walk without the role term.
    #[test]
    fn a_user_worker_s_session_keeps_the_hold_whatever_the_adapters() {
        let walks = std::cell::Cell::new(0);
        let in_class = || {
            walks.set(walks.get() + 1);
            Ok(true)
        };
        assert_eq!(walk_in(Ok(false), in_class), Ok(false));
        assert_eq!(walks.get(), 0, "a User worker walks no adapter");
        assert_eq!(
            class_from(CLASS_UNREAD, || walk_in(Ok(false), in_class)),
            (false, "walk")
        );
        assert_eq!(
            class_from(CLASS_UNREAD, || walk_in(
                Err("worker_role:x".into()),
                in_class
            )),
            (false, "walk_failed")
        );
        assert_eq!(walks.get(), 0, "nor does a worker whose role does not read");
        assert_eq!(walk_in(Ok(true), in_class), Ok(true));
        assert_eq!(walks.get(), 1, "the SYSTEM worker walks them");
    }

    /// FR-167 R5 PR 2 (the hub's conditions 5 and 6, D6): `zero_copy_shared`
    /// reaches a capture only through a DataChannel pump's open, from the
    /// session's own path; off by default, and `rc_media_legacy` beats a
    /// canary. A `bool` open leaves it off, so such a worker makes nothing of
    /// it.
    #[test]
    fn only_a_dc_pump_s_open_carries_the_shared_form() {
        for paced in [false, true] {
            assert!(!Open::from(paced).zero_copy_shared);
        }
        assert!(!Open::default().zero_copy_shared);
        let session = bson::oid::ObjectId::new();
        let on = dc_open(
            true,
            true,
            &paths(None, Some("capture_wait,zero_copy_shared")),
            session,
        );
        assert!(on.zero_copy_shared && !on.cross_adapter && !on.copy_readback);
        for (legacy, canary) in [
            (None, None),
            (
                Some("zero_copy_shared"),
                Some("capture_wait,zero_copy_shared"),
            ),
            (None, Some("cross_adapter")),
        ] {
            let open = dc_open(true, true, &paths(legacy, canary), session);
            assert!(!open.zero_copy_shared, "{legacy:?} {canary:?}");
        }
    }

    /// A `gpu-shared` answer: these cells proven, these refused.
    fn answered(proven: &[&str], refused: &[&str]) -> crate::encode::caps::shared::Proof {
        crate::encode::caps::shared::Proof::Answered(crate::encode::caps::shared::Answer {
            proven: proven.iter().map(|c| c.to_string()).collect(),
            refused: refused
                .iter()
                .map(|c| (c.to_string(), "open: refused".to_string()))
                .collect(),
            setup: None,
        })
    }

    /// A walk that finds a panel whose vendor's proven GPU-input cells are
    /// `cells`.
    fn panel(cells: &[&str]) -> impl FnOnce() -> Result<Vec<String>, String> {
        let cells: Vec<String> = cells.iter().map(|c| c.to_string()).collect();
        move || Ok(cells)
    }

    /// FR-167 R5 PR 2: with `zero_copy_shared` off, neither the proof nor the
    /// adapters are read; on, the hold lifts only where the proof covers every
    /// proven GPU-input cell of the panel's vendor, and one at least (D31,
    /// #5014). Every other proof keeps it.
    #[test]
    fn the_gpu_shared_proof_is_read_only_with_its_path_on() {
        let intel = ["h264_qsv"];
        assert!(!shares_with(
            &paths(None, None),
            || unreachable!("not read"),
            || unreachable!("not walked")
        ));
        assert!(!shares_with(
            &paths(Some("zero_copy_shared"), Some("zero_copy_shared")),
            || unreachable!("not read"),
            || unreachable!("not walked")
        ));
        let on = paths(None, Some("zero_copy_shared"));
        assert!(shares_with(&on, || answered(&intel, &[]), panel(&intel)));
        assert!(
            !shares_with(
                &on,
                || answered(&intel, &["hevc_qsv"]),
                panel(&["h264_qsv", "hevc_qsv"])
            ),
            "a cell of the panel's vendor that the child refused"
        );
        assert!(
            !shares_with(&on, || answered(&intel, &[]), panel(&[])),
            "a panel whose vendor has no proven cell"
        );
    }

    /// FR-167 D31 (#5014), case 1, red first: an Intel session answered the
    /// proof, and the next session's panel is driven by NVIDIA (a hybrid
    /// laptop docked to a screen on the discrete GPU). The claim reads the
    /// NVIDIA vendor's cells, which the QSV-only proof never covers, so it
    /// keeps one device; the hold must stay, or the session waits in its
    /// capture and reads every frame back on the CPU. Red: the hold that read
    /// only whether the proof answered every cell it was asked lifted it.
    #[test]
    fn an_intel_proof_keeps_the_hold_of_a_session_on_an_nvidia_panel() {
        let on = paths(None, Some("capture_wait,zero_copy_shared"));
        let intel_proof = || answered(&["h264_qsv", "hevc_qsv"], &[]);
        assert!(
            !shares_with(&on, intel_proof, panel(&["h264_nvenc", "hevc_nvenc"])),
            "an NVIDIA panel after an Intel session's proof"
        );
        assert!(
            shares_with(&on, intel_proof, panel(&["h264_qsv", "hevc_qsv"])),
            "the same proof, the Intel panel again"
        );
    }

    /// FR-167 D31 (#5014), case 2, red first: a GPU-input cell adopted after
    /// the proof (`caps::arm_retry`'s ladder). The proof is asked once per
    /// process and never covers it, so the claim refuses it
    /// (`not_proven:<cell>`); the hold must stay. Red: the hold that read only
    /// the cells the proof was asked lifted it.
    #[test]
    fn a_cell_adopted_after_the_proof_keeps_the_hold() {
        let on = paths(None, Some("capture_wait,zero_copy_shared"));
        let asked_for_one = || answered(&["h264_qsv"], &[]);
        assert!(
            !shares_with(&on, asked_for_one, panel(&["h264_qsv", "hevc_qsv"])),
            "hevc_qsv adopted after a proof asked for h264_qsv alone"
        );
        assert!(shares_with(&on, asked_for_one, panel(&["h264_qsv"])));
    }

    /// FR-167 D31 (#5014): a proof that proved no cell covers no list, so the
    /// hold stays with no walk at all: a User worker's read (`not_asked`, its
    /// proof is never asked), the first session's (`running`), a child that
    /// failed, an answer with none proven. A walk that fails keeps the hold.
    #[test]
    fn a_proof_that_proved_no_cell_walks_nothing_and_a_failed_walk_keeps_the_hold() {
        use crate::encode::caps::shared::Proof;
        let on = paths(None, Some("zero_copy_shared"));
        for proof in [
            Proof::NotAsked,
            Proof::Running,
            Proof::Failed("fault".into()),
            answered(&[], &["h264_qsv"]),
            Proof::Answered(Default::default()),
        ] {
            let read = proof.clone();
            assert!(
                !shares_with(&on, move || read, || unreachable!("no walk")),
                "{proof}"
            );
        }
        assert!(!shares_with(
            &on,
            || answered(&["h264_qsv"], &[]),
            || Err("CreateDXGIFactory1: 0x80004005".into())
        ));
    }

    /// FR-167 D31 (#5014): where the hold and the claim agreed before the one
    /// predicate, the hold reads as it did. Each row is a session the claim
    /// reads the same way on both sides of #5014.
    #[test]
    fn where_the_hold_and_the_claim_agreed_the_hold_is_unchanged() {
        use crate::encode::caps::shared::Proof;
        let on = paths(None, Some("capture_wait,zero_copy_shared"));
        let both = ["h264_qsv", "hevc_qsv"];
        let rows: [(&str, Proof, &[&str], bool); 6] = [
            (
                "an Intel panel, every cell proven",
                answered(&both, &[]),
                &both,
                true,
            ),
            (
                "an Intel panel, a cell refused",
                answered(&["h264_qsv"], &["hevc_qsv"]),
                &both,
                false,
            ),
            ("the first session", Proof::Running, &both, false),
            ("a User worker", Proof::NotAsked, &both, false),
            (
                "a child that failed",
                Proof::Failed("fault".into()),
                &both,
                false,
            ),
            (
                "an NVIDIA panel, no proof asked",
                Proof::NotAsked,
                &["h264_nvenc"],
                false,
            ),
        ];
        for (row, proof, cells, master) in rows {
            assert_eq!(shares_with(&on, || proof, panel(cells)), master, "{row}");
        }
    }

    /// FR-167 D31 (#5014), the other way: a cell the child refused that the
    /// panel's vendor no longer has. The claim takes device B, so the hold now
    /// lifts with it; the hold that read only whether the proof answered every
    /// cell it was asked kept it, which cost the session its pump's sleeps.
    #[test]
    fn a_refused_cell_the_panel_no_longer_has_lifts_the_hold() {
        let on = paths(None, Some("capture_wait,zero_copy_shared"));
        assert!(shares_with(
            &on,
            || answered(&["h264_qsv"], &["hevc_qsv"]),
            panel(&["h264_qsv"])
        ));
    }

    /// FR-135 R17 PR 3: with `cross_adapter` off, the class is never read: a
    /// stand-in that would lift the hold changes nothing, and no line is
    /// written. On, it decides.
    #[test]
    fn the_route_s_class_is_read_only_with_its_path_on() {
        with_class(true, || {
            assert!(!lands(&paths(None, None)));
            assert!(!lands(&paths(Some("cross_adapter"), Some("cross_adapter"))));
            assert!(lands(&paths(None, Some("cross_adapter"))));
        });
        with_class(false, || {
            assert!(!lands(&paths(None, Some("cross_adapter"))))
        });
    }

    /// The model runs in slow motion, 1000 to 1: the test clock's timers tick in
    /// whole milliseconds, and a frame may land at any microsecond of a 2 ms
    /// sleep. Every reading is divided back.
    const SLOW: u32 = 1_000;

    /// `system_context::capture_pump::ACQUIRE_WAIT_MS`, which only a Windows
    /// build compiles: how long a paced acquire waits for a frame.
    const ACQUIRE_WAIT: Duration = Duration::from_millis(16);

    /// What `media_pump_ffmpeg_dc` sleeps on an empty with the switch off.
    const FFMPEG_SLEEP: Duration = Duration::from_millis(2);

    /// `frame_duration_floor` as `media_pump_vp9_444_dc` computes it. With the
    /// switch off that pump sleeps half of it on an empty, and all of it before
    /// its first frame.
    fn frame_duration_floor(target_fps: u32) -> Duration {
        Duration::from_micros(1_000_000 / u64::from(target_fps))
    }

    /// The SYSTEM-context capture as a pump meets it, in front of a screen that
    /// presents one frame at `ready_at`, or none. Opened unpaced it answers at
    /// once with what is there, as `AcquireNextFrame(0)` does. Opened paced it
    /// waits for a frame for up to the acquire's 16 ms, and a frame ends the
    /// wait the moment it is presented.
    struct ModelCapture {
        paced: bool,
        ready_at: Option<tokio::time::Instant>,
        asks: u64,
    }

    impl ModelCapture {
        async fn next_frame(&mut self) -> Option<()> {
            self.asks += 1;
            let now = tokio::time::Instant::now();
            if !self.paced {
                return self.ready_at.take_if(|at| *at <= now).map(|_| ());
            }
            let timeout = now + ACQUIRE_WAIT * SLOW;
            match self.ready_at {
                Some(at) if at <= timeout => {
                    tokio::time::sleep_until(at).await;
                    self.ready_at = None;
                    Some(())
                }
                _ => {
                    tokio::time::sleep_until(timeout).await;
                    None
                }
            }
        }
    }

    /// A DataChannel pump's capture loop, down to what this phase changes. It
    /// asks, and on an empty it either rests in the helper both pumps call
    /// (`pace_capture`) or sleeps the pump's own sleep. It runs until the frame
    /// is picked up, and says when that was, or until `stop`.
    async fn pump_model(
        pace_capture: bool,
        off_sleep: Duration,
        capture: &mut ModelCapture,
        stop: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        let mut guard = EmptyGuard::new(pace_capture);
        while tokio::time::Instant::now() < stop {
            let started = tokio::time::Instant::now();
            if capture.next_frame().await.is_some() {
                return Some(tokio::time::Instant::now());
            }
            if pace_capture {
                guard.rest(started.elapsed(), "model").await;
            } else {
                tokio::time::sleep(off_sleep * SLOW).await;
            }
        }
        None
    }

    /// Frame ready to picked up, as (mean, max) over 40 arrival instants spread
    /// evenly across one of the pump's sleeps, so the mean is the mean over
    /// where in the sleep a frame lands.
    async fn ready_to_pickup(pace_capture: bool, off_sleep: Duration) -> (Duration, Duration) {
        const PHASES: u32 = 40;
        let (mut sum, mut max) = (Duration::ZERO, Duration::ZERO);
        for i in 0..PHASES {
            let t0 = tokio::time::Instant::now();
            let ready_at = t0 + off_sleep * SLOW * (2 * i + 1) / (2 * PHASES);
            let mut capture = ModelCapture {
                paced: pace_capture,
                ready_at: Some(ready_at),
                asks: 0,
            };
            let stop = t0 + Duration::from_secs(3_600);
            let picked_up = pump_model(pace_capture, off_sleep, &mut capture, stop)
                .await
                .expect("the frame is picked up");
            let late = (picked_up - ready_at) / SLOW;
            sum += late;
            max = max.max(late);
        }
        (sum / PHASES, max)
    }

    /// B1 — what a pump adds between a frame being ready and picking it up.
    /// With the switch off it is the rest of the pump's sleep: half of it on
    /// average. With `rc_media_canary=capture_wait` the capture waits for the
    /// frame, and the pump adds nothing at any phase.
    #[tokio::test(start_paused = true)]
    async fn a_frame_ready_during_an_empty_is_picked_up_without_a_pump_sleep() {
        let off = waits(None, None);
        let on = waits(None, Some("capture_wait"));
        assert!(!off, "with neither key set a pump runs as it always has");

        // The VP9 pump runs at 60 unless a host pins it to 30
        // (`vp9_444_target_fps`).
        let cells = [
            ("FFmpeg DC pump, its 2 ms sleep", FFMPEG_SLEEP),
            (
                "VP9 DC pump at 60 fps, half a frame",
                frame_duration_floor(60) / 2,
            ),
            (
                "VP9 DC pump at 60 fps, a whole frame (no frame yet)",
                frame_duration_floor(60),
            ),
            (
                "VP9 DC pump pinned to 30 fps, half a frame",
                frame_duration_floor(30) / 2,
            ),
        ];
        let mut misses = Vec::new();
        println!("frame ready to picked up, mean / max in µs over 40 phases of one sleep:");
        for (cell, sleep) in cells {
            let (off_mean, off_max) = ready_to_pickup(off, sleep).await;
            let (on_mean, on_max) = ready_to_pickup(on, sleep).await;
            println!(
                "  {cell}: switch off {} / {}, rc_media_canary=capture_wait {} / {}",
                off_mean.as_micros(),
                off_max.as_micros(),
                on_mean.as_micros(),
                on_max.as_micros(),
            );
            // The off arm is master's: half the sleep on average, and never the
            // whole of it. A model that drifts from that is caught here.
            let want = sleep / 2;
            assert!(
                off_mean.abs_diff(want) <= want / 10 && off_max <= sleep,
                "{cell}: the off arm reads {off_mean:?} / {off_max:?}, and a sleep of {sleep:?} is {want:?} on average"
            );
            if on_max >= Duration::from_micros(500) {
                misses.push(format!(
                    "{cell}: a frame waits {on_mean:?} on average and up to {on_max:?} for the pump"
                ));
            }
        }
        assert!(
            misses.is_empty(),
            "with rc_media_canary=capture_wait the bar is under 0.5 ms at every phase:\n{}",
            misses.join("\n")
        );
    }

    /// How often a pump asks its capture while the screen stays still.
    async fn still_screen_asks(pace_capture: bool, off_sleep: Duration, window: Duration) -> u64 {
        let mut capture = ModelCapture {
            paced: pace_capture,
            ready_at: None,
            asks: 0,
        };
        let stop = tokio::time::Instant::now() + window * SLOW;
        let picked_up = pump_model(pace_capture, off_sleep, &mut capture, stop).await;
        assert!(picked_up.is_none(), "a still screen has no frame");
        capture.asks
    }

    /// B3 — asks per 30 s on a still screen. A field read takes it off the
    /// SYSTEM-context capture's own 30 s line (`calls`), or off a pump's
    /// heartbeat (`frames_captured` + `frames_empty`). With the switch off a
    /// pump asks once per sleep: every 2 ms (FFmpeg), every half frame (VP9,
    /// 8.3 ms at its default 60). With it on both ask once per 16 ms acquire
    /// wait. A VP9 pump pinned to 30 already asks about that often, so there
    /// the gain is B1's and not this one.
    #[tokio::test(start_paused = true)]
    async fn a_still_screen_asks_under_2000_times_in_30_s_on_the_waiting_arm() {
        const WINDOW: Duration = Duration::from_secs(30);
        let off = waits(None, None);
        let on = waits(None, Some("capture_wait"));
        // A pump, its sleep on an empty, and its asks in 30 s with the switch off.
        let cells = [
            ("FFmpeg DC pump", FFMPEG_SLEEP, 15_000),
            ("VP9 DC pump at 60 fps", frame_duration_floor(60) / 2, 3_600),
            (
                "VP9 DC pump pinned to 30 fps",
                frame_duration_floor(30) / 2,
                1_800,
            ),
        ];
        println!("asks in 30 s on a still screen, switch off -> rc_media_canary=capture_wait:");
        for (pump, sleep, master) in cells {
            let was = still_screen_asks(off, sleep, WINDOW).await;
            let now = still_screen_asks(on, sleep, WINDOW).await;
            println!("  {pump}: {was} -> {now}");
            assert!(
                was.abs_diff(master) <= master / 100,
                "{pump}: master asks once per sleep of {sleep:?}, {master} in 30 s, and the model reads {was}"
            );
            assert!(
                (1_800..=2_000).contains(&now),
                "{pump} with rc_media_canary=capture_wait: {now} asks in 30 s, and one per 16 ms acquire wait is 1,875"
            );
        }
    }

    /// The same reading as B1 on a real clock, with a real thread standing in
    /// for the capture thread and another for the screen: `late` per frame.
    async fn real_clock_cell(
        pace_capture: bool,
        off_sleep: Duration,
        frames: usize,
    ) -> Vec<Duration> {
        use std::collections::VecDeque;
        use std::sync::mpsc;
        type Ask = tokio::sync::oneshot::Sender<Option<Instant>>;
        let (present_tx, present_rx) = mpsc::channel::<Instant>();
        let (ask_tx, ask_rx) = mpsc::channel::<Ask>();
        // The screen: a frame every 20 to 37 ms, at a phase that walks.
        let screen = std::thread::spawn(move || {
            for i in 0..frames as u64 {
                std::thread::sleep(Duration::from_micros(20_000 + (i * 7_919) % 17_000));
                if present_tx.send(Instant::now()).is_err() {
                    break;
                }
            }
        });
        // The capture thread, as the SYSTEM-context worker answers an ask.
        let capture = std::thread::spawn(move || {
            let mut ready: VecDeque<Instant> = VecDeque::new();
            while let Ok(reply) = ask_rx.recv() {
                ready.extend(present_rx.try_iter());
                if ready.is_empty()
                    && pace_capture
                    && let Ok(at) = present_rx.recv_timeout(ACQUIRE_WAIT)
                {
                    ready.push_back(at);
                }
                let _ = reply.send(ready.pop_front());
            }
        });
        let mut guard = EmptyGuard::new(pace_capture);
        let mut late = Vec::with_capacity(frames);
        while late.len() < frames {
            let started = Instant::now();
            let (tx, rx) = tokio::sync::oneshot::channel();
            ask_tx.send(tx).expect("the capture thread is up");
            match rx.await.expect("the capture thread answers") {
                Some(presented_at) => {
                    late.push(presented_at.elapsed());
                    guard.on_frame();
                }
                None if pace_capture => guard.rest(started.elapsed(), "model").await,
                None => tokio::time::sleep(off_sleep).await,
            }
        }
        drop(ask_tx);
        capture.join().expect("the capture thread ends");
        screen.join().expect("the screen thread ends");
        late
    }

    /// B1's reading on a real clock and real threads, for the numbers a person
    /// reads. It is not a gate, because a wall-clock bound flakes on a loaded
    /// runner: `cargo test -p roomlerd --lib frame_ready_to_pickup_on_a_real_clock
    /// -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "wall-clock numbers for a person to read, not a CI gate"]
    async fn frame_ready_to_pickup_on_a_real_clock() {
        const FRAMES: usize = 200;
        let cells = [
            ("FFmpeg DC pump, its 2 ms sleep", FFMPEG_SLEEP),
            (
                "VP9 DC pump at 60 fps, half a frame",
                frame_duration_floor(60) / 2,
            ),
        ];
        let arms = [
            ("switch off", waits(None, None)),
            (
                "rc_media_canary=capture_wait",
                waits(None, Some("capture_wait")),
            ),
        ];
        for (cell, sleep) in cells {
            for (arm, pace_capture) in arms {
                let mut late = real_clock_cell(pace_capture, sleep, FRAMES).await;
                late.sort();
                let mean = late.iter().sum::<Duration>() / FRAMES as u32;
                println!(
                    "{cell}, {arm}: mean {} µs, p50 {} µs, p95 {} µs, max {} µs over {FRAMES} frames",
                    mean.as_micros(),
                    late[FRAMES / 2].as_micros(),
                    late[FRAMES * 95 / 100].as_micros(),
                    late[FRAMES - 1].as_micros(),
                );
            }
        }
    }

    /// `text` as code: its comment lines dropped and all white space taken out,
    /// so a match holds however rustfmt wraps a line.
    fn code_of(text: &str) -> String {
        text.lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::chars)
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// The body of `async fn <name>(` in `peer.rs` as compiled, to its closing
    /// brace at column 0, with `\n` line ends.
    fn pump_body(name: &str) -> String {
        let src = include_str!("../peer.rs").replace("\r\n", "\n");
        let head = format!("async fn {name}(");
        assert_eq!(src.matches(&head).count(), 1, "one {head:?} in peer.rs");
        let rest = &src[src.find(&head).unwrap()..];
        rest[..rest.find("\n}\n").expect("the fn's end")].to_owned()
    }

    /// The `Ok(None)` arm of a pump's capture match, as code.
    fn empty_arm(body: &str) -> String {
        const ARM: &str = "\n            Ok(None) => {\n";
        assert_eq!(body.matches(ARM).count(), 1, "one empty arm in the pump");
        let rest = &body[body.find(ARM).unwrap()..];
        code_of(
            &rest[..rest
                .find("\n            Err(e) => {\n")
                .expect("the arm after it")],
        )
    }

    /// B2 — the model above is the pumps, read from `peer.rs` as compiled.
    ///
    /// In each DataChannel pump's `Ok(None)` arm every sleep stands behind the
    /// switch's early exit, which rests in [`EmptyGuard::rest`] and loops, so
    /// with the switch on no sleep of the pump's own is reachable. Behind it
    /// each sleep is the one master has. `pace_capture` is read once, from
    /// [`dc_capture_wait`], and it arms the guard, opens every capture and lets
    /// go of the old one before each reopen: a paced open waits for a seat, and
    /// it would be waiting on the seat this pump holds. In the FFmpeg pump that
    /// let-go sits inside the reopen timer, where the assignment dropped the
    /// old capture, so `recapture` times the same work on both arms. Both
    /// heartbeats end with the arm a line came from.
    #[test]
    fn with_the_switch_on_no_dc_pump_sleeps_on_an_empty() {
        // #5011 M1, #5033: each pump opens first on its stage decision, read
        // before the open, and reopens unstaged (its own reopen runs only
        // with no stage).
        const OPEN_VP9: &str = "capture::open_async(target_fps, downscale, opens.first,";
        const REOPEN_VP9: &str = "capture::open_async(target_fps, downscale, opens.unstaged,";
        const OPEN_FFMPEG: &str = "capture::open_async(target_fps, downscale, \
            capture::pace::dc_open(pace_capture, staged, &media_paths, session_id),";
        const REOPEN_FFMPEG: &str = "capture::open_async(target_fps, downscale, unstaged,";
        const LET_GO: &str = "if pace_capture { drop(capturer); }";
        const BACKOFF: &str = "tokio::time::sleep(reopen_backoff.delay()).await;";
        const REST_VP9: &str = "if pace_capture { \
            empty_guard.rest(capture_started.elapsed(), capturer.backend()).await; \
            continue; }";
        const REST_FFMPEG: &str = "if pace_capture { \
            let t = watch.start(); \
            empty_guard.rest(capture_start.elapsed(), capturer.backend()).await; \
            PassWatch::stop(t, &mut poll_us); \
            continue; }";
        const SLEEP_FFMPEG: &str = "let t = watch.start(); \
            tokio::time::sleep(Duration::from_millis(2)).await; \
            PassWatch::stop(t, &mut poll_us); \
            continue;";

        let mut misses = Vec::new();
        let mut want = |pump: &str, hay: &str, n: usize, what: &str| {
            let found = hay.matches(&code_of(what)).count();
            if found != n {
                misses.push(format!("{pump}: {found} of `{what}`, want {n}"));
            }
        };

        let body = pump_body("media_pump_vp9_444_dc");
        let (code, arm) = (code_of(&body), empty_arm(&body));
        let pump = "media_pump_vp9_444_dc";
        want(pump, &arm, 2, "tokio::time::sleep(");
        for sleep in [
            "tokio::time::sleep(frame_duration_floor).await; continue;",
            "tokio::time::sleep(frame_duration_floor / 2).await; continue;",
        ] {
            want(pump, &arm, 1, &format!("{REST_VP9} {sleep}"));
        }
        want(
            pump,
            &code,
            1,
            "let capture_started = std::time::Instant::now(); let next_frame = capturer.next_frame().await;",
        );
        want(pump, &code, 1, &format!("let mut capturer = {OPEN_VP9}"));
        want(
            pump,
            &code,
            1,
            &format!("{LET_GO} {BACKOFF} capturer = {REOPEN_VP9}"),
        );
        // The stage's reopen opens `opens.first` too (`vp9_stage`'s cell).
        want(pump, &code, 2, "capture::open_async(");
        want(pump, &code, 0, "capture::pace::dc_open(");
        want(
            pump,
            &code,
            1,
            "let opens = vp9_stage::Opens::decide(&media_paths, pace_capture, session_id);",
        );
        want(pump, &code, 1, "opens.first,");
        want(pump, &code, 1, "opens.unstaged,");
        want(pump, &code, 1, "frames_empty += 1;");
        want(
            pump,
            &code,
            1,
            "frames_empty, capture_wait = pace_capture, \"VP9-444 DC pump heartbeat (≈1s window)\"",
        );
        let vp9 = code;

        let body = pump_body("media_pump_ffmpeg_dc");
        let (code, arm) = (code_of(&body), empty_arm(&body));
        let pump = "media_pump_ffmpeg_dc";
        want(pump, &arm, 1, "tokio::time::sleep(");
        want(pump, &arm, 1, &format!("{REST_FFMPEG} {SLEEP_FFMPEG}"));
        want(pump, &code, 1, &format!("let mut capturer = {OPEN_FFMPEG}"));
        // FR-135 R4b — the flip's reopen is the stage's on a staged session,
        // and this pump's own on every other (`capture::stage`).
        want(
            pump,
            &code,
            1,
            &format!(
                "let t = watch.start(); \
                 if let Some(s) = stage.as_ref() {{ s.reopen_at(target_fps); }} else {{ \
                 {LET_GO} capturer = {REOPEN_FFMPEG}"
            ),
        );
        want(
            pump,
            &code,
            1,
            &format!("let t = watch.start(); {LET_GO} {BACKOFF} capturer = {REOPEN_FFMPEG}"),
        );
        // The fourth is the capture stage's reopen, the same paced open, which
        // carries the session's `copy_readback` as the other three do. The
        // three `dc_open`s: the stage-less reopens' (`unstaged`, read once),
        // the first open's on the stage decision, and the stage's own.
        want(pump, &code, 4, "capture::open_async(");
        want(pump, &code, 3, "capture::pace::dc_open(");
        want(
            pump,
            &code,
            1,
            "let staged = capture::stage::dc_capture_stage(&media_paths, pace_capture); \
             let unstaged = capture::pace::dc_open(pace_capture, false, &media_paths, session_id);",
        );
        want(pump, &code, 2, "unstaged,");
        want(
            pump,
            &code,
            1,
            "capture_wait = pace_capture, capture_stage = stage.is_some(), \
             \"FFmpeg DC pump heartbeat (≈2s window)\"",
        );

        for (pump, code, staged) in [
            ("media_pump_vp9_444_dc", &vp9, false),
            ("media_pump_ffmpeg_dc", &code, true),
        ] {
            want(
                pump,
                code,
                1,
                &format!(
                    "let pace_capture = capture::pace::dc_capture_wait(&media_paths, {staged});"
                ),
            );
            want(
                pump,
                code,
                1,
                "let mut empty_guard = capture::pace::EmptyGuard::new(pace_capture);",
            );
            want(pump, code, 1, "empty_guard.on_frame();");
            want(pump, code, 0, "open_default_async(");
        }

        // And the open the off arm runs is the one it ran: `open_default_async`
        // was `open_async` unpaced, which is what `pace_capture` false asks for.
        let capture_rs = code_of(&include_str!("mod.rs").replace("\r\n", "\n"));
        want(
            "capture/mod.rs",
            &capture_rs,
            1,
            "open_async(target_fps, downscale, false, on_wait).await",
        );

        assert!(
            misses.is_empty(),
            "peer.rs is not the model this file measures:\n{}",
            misses.join("\n")
        );
    }

    /// FR-167 D34 (#5035; #5034's review, m2), red without the call: each
    /// data-channel pump hands its own loop what `stage::at_own_loop` gives
    /// back, on the line right before that loop, the one loop at the pump's
    /// top level. So a capture opened for a stage's pace that reached the
    /// loop by any road is let go there, and the loop's error arm reopens it
    /// with its own gate (`unstaged`), whatever the code between the open and
    /// the loop becomes.
    #[test]
    fn each_dc_pump_lets_a_capture_opened_for_a_stage_s_pace_go_at_its_own_loop() {
        for (pump, label) in [
            ("media_pump_vp9_444_dc", "VP9-444 DC"),
            ("media_pump_ffmpeg_dc", "FFmpeg DC"),
        ] {
            let body = pump_body(pump);
            const LOOP: &str = "\n    loop {\n";
            assert_eq!(body.matches(LOOP).count(), 1, "{pump}: one loop of its own");
            let call =
                format!("\n    capturer = capture::stage::at_own_loop(capturer, \"{label}\");");
            assert_eq!(
                body.matches(&format!("{call}{LOOP}")).count(),
                1,
                "{pump}: `{}` on the line before its own loop",
                call.trim()
            );
            assert_eq!(
                code_of(&body).matches("at_own_loop(").count(),
                1,
                "{pump}: and nowhere else"
            );
        }
    }

    /// `rest` is `on_empty` and the sleep it owes, in one call: nothing after an
    /// empty that waited, the floor after one that came straight back, and
    /// nothing at all from a guard that is not armed.
    #[tokio::test(start_paused = true)]
    async fn rest_sleeps_the_floor_after_an_instant_empty_and_nothing_after_a_wait() {
        let t0 = tokio::time::Instant::now();
        let mut guard = EmptyGuard::new(true);
        guard.rest(ACQUIRE_WAIT, "x").await;
        assert_eq!(t0.elapsed(), Duration::ZERO, "an empty that waited");
        guard.rest(INSTANT, "x").await;
        assert_eq!(
            t0.elapsed(),
            EMPTY_FLOOR,
            "an empty that came straight back"
        );
        EmptyGuard::new(false).rest(INSTANT, "x").await;
        assert_eq!(t0.elapsed(), EMPTY_FLOOR, "a guard that is not armed");
    }

    /// The switch: off with neither key, on from the device's own canary key,
    /// and a pushed legacy entry sends the session back and wins. No other
    /// path's name turns it on.
    #[test]
    fn the_dc_pumps_wait_only_where_the_device_s_canary_asks() {
        assert!(!waits(None, None));
        assert!(waits(None, Some("capture_wait")));
        assert!(waits(None, Some(" media_plan, capture_wait ")));
        assert!(!waits(Some("capture_wait"), Some("capture_wait")));
        assert!(!waits(None, Some("capture_stage,capture_waits,none")));
        // And on this host as it is, the hold counts too.
        let held = dc_held_back(cfg!(target_os = "macos"), gpu_frames_at_open());
        for staged in [false, true] {
            assert_eq!(
                dc_capture_wait(&paths(None, Some("capture_wait")), staged),
                held.is_none()
            );
            assert!(!dc_capture_wait(&MediaPaths::default(), staged));
        }
        assert!(!MediaPaths::default().is_new(MediaPath::CaptureWait));
    }

    /// The two sessions that keep their pump's sleeps whatever the switch says:
    /// a Mac's, and one whose capture hands out GPU frames.
    #[test]
    fn a_mac_and_a_gpu_form_session_keep_the_pump_s_sleeps() {
        assert_eq!(dc_held_back(false, false), None);
        assert_eq!(dc_held_back(false, true), Some("gpu_frames"));
        assert_eq!(dc_held_back(true, false), Some("macos"));
        assert_eq!(dc_held_back(true, true), Some("macos"));
        let asked = paths(None, Some("capture_wait"));
        assert!(dc_capture_wait_on(&asked, None));
        assert!(!dc_capture_wait_on(&asked, Some("gpu_frames")));
        assert!(!dc_capture_wait_on(&asked, Some("macos")));
        assert!(!dc_capture_wait_on(&paths(None, None), None));
    }

    /// #3275 — a line whose arm runs once per ask is written once per interval,
    /// on time, and says how many it stood in for.
    #[test]
    fn a_line_at_the_ask_rate_is_written_once_per_interval() {
        let line = LineEvery::new(FLOOD_LINE_EVERY);
        let t0 = Instant::now();
        assert_eq!(line.due(t0), Some(0), "the first one is written");
        // The floor's rate, an ask every 2 ms, for the rest of the interval.
        let asks = (FLOOD_LINE_EVERY.as_millis() / EMPTY_FLOOR.as_millis()) as u32;
        let written = (1..asks)
            .filter(|i| line.due(t0 + EMPTY_FLOOR * *i).is_some())
            .count();
        assert_eq!(written, 0, "{asks} asks in the interval");
        assert_eq!(line.due(t0 + FLOOD_LINE_EVERY), Some(u64::from(asks) - 1));
        assert_eq!(line.due(t0 + FLOOD_LINE_EVERY * 2), Some(0));
        // A clock read before the last line is no line and no panic.
        assert_eq!(line.due(t0), None);
    }
}
