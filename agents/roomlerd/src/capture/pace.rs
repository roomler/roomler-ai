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
/// [`ScreenCapture::next_frame`]'s contract? Read where its capture opens
/// (FR-70: no per-frame reads): at the pump's first open, and again at each
/// reopen of a session whose `zero_copy_shared` or `cross_adapter` is on
/// ([`dc_reopen`], FR-167 D32). `true` opens the capture paced, arms the pump's
/// [`EmptyGuard`], runs [`EmptyGuard::rest`] where the pump slept on an empty,
/// and lets go of the capture before each reopen. `false` is the pump as it has
/// always run, its own sleep on every empty included.
///
/// The switch is the `capture_wait` media path (`crate::media_paths`): off by
/// default, on from `rc_media_canary` (the device's own, or pushed: FR-167
/// D23), and sent back by `rc_media_legacy`. Two kinds of session keep their sleeps with it on,
/// and say so at each read ([`dc_held_back`]).
///
/// `staged` is what the pump states, never what its paths say: whether it puts
/// a paced capture on a capture stage on its `capture_stage` path. The FFmpeg
/// pump does (`stage::dc_capture_stage`). The VP9-444 pump passes `false`:
/// it reads its stage after this answer (`vp9_stage::Opens`, #5033), so its
/// Mac keeps the hold whatever `high_refresh` says ([`mac_wakes_on_delivery`]).
///
/// [`ScreenCapture::next_frame`]: super::ScreenCapture::next_frame
pub fn dc_capture_wait(paths: &crate::media_paths::MediaPaths, staged: bool) -> bool {
    hold_at_open(
        cfg!(target_os = "macos"),
        paths,
        staged,
        gpu_frames_at_open,
        system_worker,
        crate::encode::caps::shared::current,
        panel_now,
    )
}

/// FR-167 D32 (#5025) — [`dc_capture_wait`] at one capture open, with its
/// reads passed in so a test reads its own: whether the capture opening now
/// delivers GPU frames, whether this worker is the SYSTEM one (R17's gate,
/// [`walk_in`]), the `gpu-shared` proof (R5's gate, [`shares_with`]), and the
/// walk to the panel's adapter ([`Panel`]). `staged` is [`dc_capture_wait`]'s.
/// `macos_build` is the build's platform, as [`held_for`] takes it:
/// [`dc_capture_wait`] passes `cfg!(target_os = "macos")`, and a test names
/// the platform it reads, so its cells read the walk on every lane.
///
/// The walk is made at most ONCE per open and read by both holds: R17's class
/// ([`lands_with`]) and R5's cells ([`shares_with`]). It is the open's own and
/// is never kept past it, so a panel that moved between two opens, of one
/// session or of two, is read as it is at each.
pub(crate) fn hold_at_open(
    macos_build: bool,
    paths: &crate::media_paths::MediaPaths,
    staged: bool,
    gpu_frames: impl FnOnce() -> bool,
    system_worker: impl FnOnce() -> Result<bool, String>,
    proof: impl FnOnce() -> crate::encode::caps::shared::Proof,
    walk: impl Fn() -> Result<Panel, String>,
) -> bool {
    // Off, the default: the hold is not read either, so such a pump starts
    // with no read it did not make before.
    if !paths.is_new(crate::media_paths::MediaPath::CaptureWait) {
        return false;
    }
    // R17 PR 3: the class is read only for a session on GPU frames whose
    // `cross_adapter` is on ([`lands_with`]).
    let gpu_frames = gpu_frames();
    // R12 (FR-167 #4996): on the `high_refresh` path a Mac's capture that a
    // stage paces waits on its stream's delivery, the event wake the hold
    // waits for. FR-167 R5 PR 2: the proof is read only for a session on GPU
    // frames whose `zero_copy_shared` is on ([`shares_with`]). FR-167 D32:
    // each reads the one walk of this open, behind its own gate, and the
    // first to ask makes it.
    let one = OneWalk::new(walk);
    let held = held_for(
        macos_build,
        mac_wakes_on_delivery(paths, staged),
        gpu_frames,
        || lands_with(paths, || walk_in(system_worker(), || one.class())),
        || shares_with(paths, proof, || one.cells()),
    );
    one.said();
    dc_capture_wait_on(paths, held)
}

/// FR-167 D32 (#5025) — the walk of ONE capture open: made at most once, by
/// whichever hold asks first, read by both, and dropped with the open's read.
/// Never kept for the process: a panel read at one open would answer the next,
/// which is what R17's class cache did (it was written at the process's first
/// capture and never cleared).
struct OneWalk<W> {
    walk: W,
    read: std::cell::OnceCell<(Result<Panel, String>, Duration)>,
}

impl<W: Fn() -> Result<Panel, String>> OneWalk<W> {
    fn new(walk: W) -> Self {
        Self {
            walk,
            read: std::cell::OnceCell::new(),
        }
    }

    fn read(&self) -> &Result<Panel, String> {
        &self
            .read
            .get_or_init(|| {
                let t = Instant::now();
                let panel = (self.walk)();
                (panel, t.elapsed())
            })
            .0
    }

    /// R17's question: the route's class ([`Panel::class`]).
    fn class(&self) -> Result<bool, String> {
        self.read().as_ref().map(|p| p.class).map_err(Clone::clone)
    }

    /// R5's question: the panel vendor's proven cells ([`Panel::cells`]).
    fn cells(&self) -> Result<Vec<String>, String> {
        self.read()
            .as_ref()
            .map(|p| p.cells.clone())
            .map_err(Clone::clone)
    }

    /// One line for the open's walk, where one was made: what it read and
    /// what it cost (`walk_us`, #5022's review n3). No walk, no line.
    fn said(&self) {
        let Some((panel, took)) = self.read.get() else {
            return;
        };
        let walk_us = took.as_micros() as u64;
        match panel {
            Ok(p) => tracing::info!(
                walk_us,
                vendor = format_args!("0x{:04x}", p.vendor),
                cells = p.cells.len(),
                class = p.class,
                "FR-167 D32: one walk at this capture open read the panel's adapter for both holds"
            ),
            Err(why) => tracing::info!(
                walk_us,
                why = why.as_str(),
                "FR-167 D32: the walk at this capture open failed, so both holds hold"
            ),
        }
    }
}

/// Whether a reopen reads the hold again: with `zero_copy_shared` or `cross_adapter` on, whose
/// claims are read per capture. With both off, only the hold's GPU-frames half can still move
/// (FR-132's list: `arm_retry`, a deny); its stale side costs at most a missed upgrade or the
/// pump's sleeps, never CPU frames for life, so the OFF arm keeps the pump's first answer.
fn rereads(paths: &crate::media_paths::MediaPaths) -> bool {
    paths.is_new(crate::media_paths::MediaPath::ZeroCopyShared)
        || paths.is_new(crate::media_paths::MediaPath::CrossAdapter)
}

/// FR-167 D32 (#5025) — the hold at a DataChannel pump's capture REOPEN (its
/// error arm, and the FFmpeg pump's transport flip): `paced` is the answer the
/// capture before it opened with.
///
/// Each reopen makes a new capture, whose claims are read anew at its first
/// open: R5's (`system_context::zero_copy_shared::home_for`, one home per
/// capture) and R17's route (`system_context::cross_adapter`). A hold read once
/// per pump could then lift where the new capture's claim refuses (a laptop
/// docked mid-session to a screen on another vendor's adapter), and that
/// capture waits on the panel's device, which reads every frame back on the
/// CPU for its life. So with `zero_copy_shared` or `cross_adapter` on, the hold
/// is read again here by the same walk and predicate as at the first open.
/// With both off, nothing new is read: `paced` stands, as it did. `staged` is
/// what the pump passed [`dc_capture_wait`] at its open.
pub fn dc_reopen(paced: bool, paths: &crate::media_paths::MediaPaths, staged: bool) -> bool {
    reopen_with(paced, paths, || dc_capture_wait(paths, staged))
}

/// [`dc_reopen`], with the hold passed in.
pub(crate) fn reopen_with(
    paced: bool,
    paths: &crate::media_paths::MediaPaths,
    hold: impl FnOnce() -> bool,
) -> bool {
    if !rereads(paths) {
        return paced;
    }
    let now = hold();
    if now != paced {
        tracing::info!(
            was = paced,
            now,
            "FR-167 D32: the capture hold moved at this reopen: the new capture's claims read the panel as it is now"
        );
    }
    now
}

/// #5632 — what a DataChannel pump does before it opens its capture again itself,
/// in its error arm (`backoff`, its ladder) and at the FFmpeg pump's transport flip,
/// which has none: the old capture is let go of (`None`), or held until the new one is open,
/// and then the pump waits.
///
/// - Where the capture waits (`paced`) it goes first: a paced open waits for a
///   seat, and it would wait on the one held here (FR-135 R4a).
/// - On Windows it always does. Desktop Duplication gives a process an output
///   once, so an open beside the old capture is refused (0x80070057, #3272). One
///   in the dark tries again for as long as it is ([`super::display`]): all
///   night, if the old capture is here all night. The flip waits [`LET_GO_WITHIN`].
/// - Elsewhere it is held, and the flip waits for nothing, as before: no open there
///   waits for a dark display, and the desktop's portal has its own rules.
///
/// Nothing reads the old capture while the new one opens, so a viewer loses no
/// picture by it. The track pump lets go first everywhere.
pub async fn dc_let_go(
    paced: bool,
    old: Box<dyn super::ScreenCapture>,
    backoff: Option<&mut super::ReopenBackoff>,
) -> Option<Box<dyn super::ScreenCapture>> {
    let_go_on(cfg!(target_os = "windows"), paced, old, backoff).await
}

/// The thread behind a Windows capture lets go a moment after its drop, which does
/// not wait for it: WGC's looks whether it is to end every 100 ms
/// (`wgc_backend::worker_main`), and scrap's ends a grab that is under way within
/// 100 ms (`scrap_backend::capture_one_blocking`). That, and as much again.
pub(super) const LET_GO_WITHIN: Duration = Duration::from_millis(200);

/// [`dc_let_go`], with the platform passed in.
pub(crate) async fn let_go_on(
    windows: bool,
    paced: bool,
    old: Box<dyn super::ScreenCapture>,
    backoff: Option<&mut super::ReopenBackoff>,
) -> Option<Box<dyn super::ScreenCapture>> {
    let held = (!windows && !paced).then_some(old);
    match backoff {
        Some(ladder) => ladder.rest().await,
        None if windows => tokio::time::sleep(LET_GO_WITHIN).await,
        None => {}
    }
    held
}

/// FR-167 D32 (#5025, the hub's q1 = A) — the hold at the capture stage's
/// reopen (`capture::stage`, FR-135 R4b): a lost capture, or the transport
/// flip's `reopen_at`. Either DataChannel pump's stage: the FFmpeg pump's,
/// and the VP9-444 pump's on `encode_stage` (FR-135 R8 part 2, #5009).
/// `paced` is `true` there, because a session R4a holds back never enters
/// the stage.
///
/// The hold is read by the same walk as at the pump's open (with
/// `zero_copy_shared` or `cross_adapter` on). Where it would now hold the
/// session, the stage's capture still opens paced: R4b runs no held session (a
/// held capture's GPU frames are its panel device's, and no stage has carried
/// them), and with `encode_stage` on the stage is the session's only frame
/// source. So such a capture reads its frames on the CPU until a later reopen
/// the hold lifts. That residual is said at every reopen as a line, and as one
/// `rc:media-plan` ladder entry, [`HELD_AT_STAGE_REOPEN`], up to four a session
/// on a cap of their own, so R8's canary can count it; where it ends is a row in
/// `docs/plans/rc-media-debt.tsv`. `staged` is what the pump passed
/// [`dc_capture_wait`] at its open, so the hold is read as it was there:
/// `true` for the FFmpeg pump's stage, `false` for the VP9-444 pump's, which
/// reads its stage after R4a's answer (#5033, `vp9_stage::Opens::restage`).
pub fn dc_restage(
    paced: bool,
    paths: &crate::media_paths::MediaPaths,
    staged: bool,
    session: bson::oid::ObjectId,
) -> bool {
    restage_with(
        paced,
        paths,
        || dc_capture_wait(paths, staged),
        |why| held_at_stage_reopen(session, why),
    )
}

/// The ladder's reason for a stage reopen the hold would hold ([`dc_restage`]):
/// one string, so the field counts it.
pub(crate) const HELD_AT_STAGE_REOPEN: &str = "d32:held_at_stage_reopen";

/// [`dc_restage`], with the hold and the ladder passed in: `said` is told the
/// reason when the hold would hold the session.
pub(crate) fn restage_with(
    paced: bool,
    paths: &crate::media_paths::MediaPaths,
    hold: impl FnOnce() -> bool,
    said: impl FnOnce(&'static str),
) -> bool {
    if paced && rereads(paths) && !hold() {
        tracing::info!(
            why = HELD_AT_STAGE_REOPEN,
            "FR-167 D32: the hold would hold this session at its capture stage's reopen; the stage keeps its capture paced (R4b), so its frames are read on the CPU until a reopen the hold lifts"
        );
        said(HELD_AT_STAGE_REOPEN);
    }
    paced
}

/// The ladder entry of [`dc_restage`]'s residual, on a build whose capture can
/// be claimed (the SYSTEM-context DXGI arm). No other build reads a hold that
/// moves.
fn held_at_stage_reopen(session: bson::oid::ObjectId, why: &'static str) {
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    crate::media_plan::stage_held(session, why);
    #[cfg(not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )))]
    let _ = (session, why);
}

/// FR-167 D32 (#5025) — the panel as ONE walk at a capture's open reads it:
/// the adapter that owns the primary output, found by the rule the capture's
/// own open binds device A by (`dxgi_direct::find_primary_output`), in one
/// enumeration (`system_context::gpu_cross::panel_now`). It answers both
/// holds' questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Panel {
    /// The panel adapter's PCI vendor id.
    pub(crate) vendor: u32,
    /// The panel vendor's proven GPU-input cells: R5's question
    /// ([`shares_with`]).
    pub(crate) cells: Vec<String>,
    /// The host is in R17's class with this panel: the panel's vendor has no
    /// proven GPU-input cell, NVENC has one, on a hardware NVIDIA adapter that
    /// is not the panel's (`system_context::cross_adapter::class_in`): R17's
    /// question ([`lands_with`]).
    pub(crate) class: bool,
}

/// The walk to the panel's adapter now, on a build with the SYSTEM-context
/// DXGI arm. No other build claims a session for device B or lands a frame.
fn panel_now() -> Result<Panel, String> {
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    {
        crate::system_context::gpu_cross::panel_now()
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

/// Whether this worker is the SYSTEM one, whose DXGI arm alone lands a frame
/// ([`walk_in`]), on a build with that arm.
fn system_worker() -> Result<bool, String> {
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    {
        crate::system_context::worker_role::probe_self()
            .map(|role| role.is_system_context())
            .map_err(|e| format!("worker_role:{e:#}"))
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
/// made on (`system_context::gpu_cross::panel_now`, FR-167 D32). Before #5014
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
///
/// The proof and the walk are passed in: `panel_cells` is the panel vendor's
/// proven GPU-input cells now ([`Panel::cells`], FR-167 D32's one walk), or
/// why the walk failed.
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
/// `class` is the class this open reads: the walk in this worker ([`walk_in`],
/// over [`Panel::class`], FR-167 D32's one walk at each open), or why it
/// failed, which holds. There is no cache: R17 PR 3 kept the class the
/// process's first capture read and never cleared it, so after that no hold
/// walked again, and a panel that moved between two sessions read stale
/// (#5025). Only the SYSTEM worker's capture lands a frame, because
/// `capture::open_with` gives the DXGI arm to that worker alone, so in a User
/// worker, whose capture is WGC or scrap, the walk reads no class. One line
/// says which: `walk` or `walk_failed`.
fn lands_with(
    paths: &crate::media_paths::MediaPaths,
    class: impl FnOnce() -> Result<bool, String>,
) -> bool {
    if !paths.is_new(crate::media_paths::MediaPath::CrossAdapter) {
        return false;
    }
    #[cfg(test)]
    if let Some(class) = CLASS_STAND_IN.with(std::cell::Cell::get) {
        return class;
    }
    let (class, source) = match class() {
        Ok(class) => (class, "walk"),
        Err(_) => (false, "walk_failed"),
    };
    tracing::info!(
        class,
        source,
        "FR-135 R17: cross_adapter is on for this session: its capture hold reads the route's class"
    );
    class
}

/// The walk in this worker. Only the SYSTEM worker's DXGI arm lands a frame:
/// `capture::open_with` gives that arm to `WorkerRole::SystemContext` alone,
/// and a User worker, or one whose role does not read, takes the WGC or scrap
/// cascade, whose GPU frames stay on the device they come from. So a User
/// worker walks no adapter and reads no class, and its session on GPU frames
/// keeps the hold, as before R17. A role that does not read fails the walk,
/// which keeps the hold too.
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
///   ([`lands_with`]), and FR-167 R5 PR 2: nor is one whose frames go out on device
///   B ([`shares_with`]).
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

    /// FR-167 D32 (#5025) — armed again at a reopen whose hold moved
    /// ([`dc_reopen`]): a guard whose arming changes starts as a new one, and
    /// one that keeps it is untouched, so a reopen with the claims' switches
    /// off changes nothing.
    pub fn arm(&mut self, armed: bool) {
        if self.armed != armed {
            *self = Self::new(armed);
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
    /// reads this: each pump's own reopens (on the hold it read again, FR-167
    /// D32), a VP9-444 open its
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

    /// FR-135 R17 PR 3, T14: a walk that fails keeps the hold (`walk_failed`
    /// reads as not in the class), and a walk that answers is taken as it
    /// answers. FR-167 D32: there is no cache in front of it any more (T15,
    /// "a set cache walks nothing", went with the cache, #5025).
    #[test]
    fn a_failed_walk_keeps_the_hold() {
        let on = paths(None, Some("cross_adapter"));
        assert!(!lands_with(&on, || Err("CreateDXGIFactory1".into())));
        assert!(lands_with(&on, || Ok(true)));
        assert!(!lands_with(&on, || Ok(false)));
    }

    /// FR-135 R17 PR 3, T17, red first: only the SYSTEM worker's capture lands
    /// a frame. A User worker's capture is WGC or scrap, whose GPU frames stay
    /// on their own device, so its walk reads no class and walks no adapter,
    /// whatever the adapters are: its session on GPU frames keeps R4a's hold
    /// and stays off R4b's stage. A role that does not read keeps the hold.
    /// Red: the walk without the role term.
    #[test]
    fn a_user_worker_s_session_keeps_the_hold_whatever_the_adapters() {
        let on = paths(None, Some("cross_adapter"));
        let walks = std::cell::Cell::new(0);
        let in_class = || {
            walks.set(walks.get() + 1);
            Ok(true)
        };
        assert_eq!(walk_in(Ok(false), in_class), Ok(false));
        assert_eq!(walks.get(), 0, "a User worker walks no adapter");
        assert!(!lands_with(&on, || walk_in(Ok(false), in_class)));
        assert!(!lands_with(&on, || walk_in(
            Err("worker_role:x".into()),
            in_class
        )));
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
        let unread = || -> Result<bool, String> { unreachable!("a stand-in reads no class") };
        with_class(true, || {
            assert!(!lands_with(&paths(None, None), unread));
            assert!(!lands_with(
                &paths(Some("cross_adapter"), Some("cross_adapter")),
                unread
            ));
            assert!(lands_with(&paths(None, Some("cross_adapter")), unread));
        });
        with_class(false, || {
            assert!(!lands_with(&paths(None, Some("cross_adapter")), unread))
        });
    }

    // ── FR-167 D32 (#5025): one walk at every capture (re)open ─────────────

    /// An Intel panel whose QSV cells are proven: out of R17's class.
    fn intel() -> Result<Panel, String> {
        Ok(Panel {
            vendor: 0x8086,
            cells: vec!["h264_qsv".into(), "hevc_qsv".into()],
            class: false,
        })
    }

    /// A screen on the NVIDIA adapter (a hybrid laptop docked to it): NVENC's
    /// cells, which a QSV proof never covers, and out of R17's class, whose
    /// NVIDIA adapter must not be the panel's.
    fn nvidia() -> Result<Panel, String> {
        Ok(Panel {
            vendor: 0x10de,
            cells: vec!["h264_nvenc".into(), "hevc_nvenc".into()],
            class: false,
        })
    }

    /// A panel whose vendor has no proven cell, beside a proven NVENC: in
    /// R17's class.
    fn in_class() -> Result<Panel, String> {
        Ok(Panel {
            vendor: 0x8086,
            cells: Vec::new(),
            class: true,
        })
    }

    /// A walk that finds `panel`, counted in `walks`.
    fn counted<'a>(
        walks: &'a std::cell::Cell<u32>,
        panel: &'a Result<Panel, String>,
    ) -> impl Fn() -> Result<Panel, String> + 'a {
        move || {
            walks.set(walks.get() + 1);
            panel.clone()
        }
    }

    /// The SYSTEM worker's open of a capture on GPU frames, with `proof` and
    /// the panel `panel`, in a build that is not a Mac's.
    fn opens(
        paths: &MediaPaths,
        proof: crate::encode::caps::shared::Proof,
        panel: &Result<Panel, String>,
        walks: &std::cell::Cell<u32>,
    ) -> bool {
        opens_in(false, paths, proof, panel, walks)
    }

    /// The same open in a Mac's build (`macos_build`), whose hold is
    /// [`held_for`]'s Mac arm: R4a's, lifted only where a stage paces the
    /// capture on `high_refresh` (R12, [`mac_wakes_on_delivery`]), never by a
    /// walk. Each of D32's cells reads both builds, on every lane: the macOS
    /// lane runs them too (#5011).
    fn opens_in(
        macos_build: bool,
        paths: &MediaPaths,
        proof: crate::encode::caps::shared::Proof,
        panel: &Result<Panel, String>,
        walks: &std::cell::Cell<u32>,
    ) -> bool {
        hold_at_open(
            macos_build,
            paths,
            false,
            || true,
            || Ok(true),
            move || proof,
            counted(walks, panel),
        )
    }

    /// FR-167 D32 (#5025, #5022's review m1), red first: R5's claim is read per
    /// capture, so a reopen's capture reads the panel as it is then. A laptop
    /// docked mid-session to a screen on the NVIDIA adapter, and the capture
    /// reopened (its error arm, a transport flip): the new claim keeps one
    /// device, so the hold must hold, or the capture waits on the panel's
    /// device and reads every frame back on the CPU for its life. Red: the
    /// hold was read once per pump.
    #[test]
    fn a_reopen_after_the_panel_moved_reads_the_hold_again() {
        let on = paths(None, Some("capture_wait,zero_copy_shared"));
        let proof = || answered(&["h264_qsv", "hevc_qsv"], &[]);
        let walks = std::cell::Cell::new(0);
        let paced = opens(&on, proof(), &intel(), &walks);
        assert!(paced, "an Intel panel the proof covers: the claim takes B");
        let docked = reopen_with(paced, &on, || opens(&on, proof(), &nvidia(), &walks));
        assert!(!docked, "docked to an NVIDIA screen: the reopen is held");
        assert!(
            reopen_with(docked, &on, || opens(&on, proof(), &intel(), &walks)),
            "undocked again: the next reopen lifts it"
        );
        for panel in [intel(), nvidia()] {
            assert!(
                !opens_in(true, &on, proof(), &panel, &walks),
                "a Mac's build keeps the hold whatever the walk reads"
            );
        }
    }

    /// FR-167 D32 (#5025), red first: the same for R17's route, whose claim is
    /// read per capture too. In the class at the first open; out of it at the
    /// reopen (the panel moved onto the NVIDIA adapter). Red: read once per
    /// pump.
    #[test]
    fn a_reopen_after_the_route_s_class_went_reads_the_hold_again() {
        use crate::encode::caps::shared::Proof;
        let on = paths(None, Some("capture_wait,cross_adapter"));
        let walks = std::cell::Cell::new(0);
        let paced = opens(&on, Proof::NotAsked, &in_class(), &walks);
        assert!(paced, "in the route's class: the hold lifts");
        assert!(
            !reopen_with(paced, &on, || opens(
                &on,
                Proof::NotAsked,
                &nvidia(),
                &walks
            )),
            "out of the class at the reopen: held"
        );
        for panel in [in_class(), nvidia()] {
            assert!(
                !opens_in(true, &on, Proof::NotAsked, &panel, &walks),
                "a Mac's build keeps the hold whatever the walk reads"
            );
        }
    }

    /// FR-167 D32 (#5025), red first: ONE walk at an open answers R17's class
    /// and R5's cells, and the next open walks again, keeping nothing of the
    /// last (the hub's condition 3: never a cache for the process). Red: each
    /// hold walked on its own.
    #[test]
    fn one_walk_at_an_open_answers_both_holds_and_the_next_open_walks_again() {
        let on = paths(None, Some("capture_wait,cross_adapter,zero_copy_shared"));
        let proof = || answered(&["h264_qsv", "hevc_qsv"], &[]);
        let walks = std::cell::Cell::new(0);
        assert!(
            opens(&on, proof(), &intel(), &walks),
            "out of R17's class, and R5's claim covers the panel"
        );
        assert_eq!(walks.get(), 1, "one walk answered both holds");
        assert!(
            !opens(&on, proof(), &nvidia(), &walks),
            "the next open reads the panel as it is now"
        );
        assert_eq!(walks.get(), 2, "and walked once more for it");
        for panel in [intel(), nvidia()] {
            assert!(
                !opens_in(true, &on, proof(), &panel, &walks),
                "a Mac's build keeps the hold whatever the walk reads"
            );
        }
    }

    /// FR-167 D32 (#5025): both gates stand in front of the one walk. A User
    /// worker reads no class (R17's role gate, [`walk_in`]), and a proof that
    /// proved no cell covers nothing (R5's proof gate), so neither walks; a
    /// role that does not read holds, and a walk that fails holds both.
    #[test]
    fn both_gates_stand_in_front_of_the_one_walk() {
        use crate::encode::caps::shared::Proof;
        let both = paths(None, Some("capture_wait,cross_adapter,zero_copy_shared"));
        let walks = std::cell::Cell::new(0);
        let panel = in_class();
        for role in [Ok(false), Err("worker_role:x".to_string())] {
            let held = !hold_at_open(
                false,
                &both,
                false,
                || true,
                move || role,
                || Proof::NotAsked,
                counted(&walks, &panel),
            );
            assert!(held, "a User worker, or one whose role does not read");
        }
        assert_eq!(walks.get(), 0, "neither gate let a walk through");
        let failed = Err("CreateDXGIFactory1: 0x80004005".to_string());
        assert!(!opens(&both, answered(&["h264_qsv"], &[]), &failed, &walks));
        assert!(walks.get() >= 1, "a walk that fails holds");
    }

    /// FR-167 D32 (#5025, the hub's q1 = A), red first: a capture stage's
    /// reopen that the hold would now hold keeps its capture paced (R4b runs
    /// no held session) and says so with its own reason, which R8's canary
    /// counts. One the hold still lifts says nothing. Red: the stage's opener
    /// read nothing.
    #[test]
    fn a_stage_reopen_the_hold_would_hold_stays_paced_and_says_so() {
        let on = paths(None, Some("capture_wait,capture_stage,zero_copy_shared"));
        let said = std::cell::RefCell::new(Vec::new());
        assert!(restage_with(
            true,
            &on,
            || false,
            |why| said.borrow_mut().push(why)
        ));
        assert_eq!(*said.borrow(), [HELD_AT_STAGE_REOPEN]);
        said.borrow_mut().clear();
        assert!(restage_with(
            true,
            &on,
            || true,
            |why| said.borrow_mut().push(why)
        ));
        assert!(said.borrow().is_empty(), "a hold that lifts says nothing");
    }

    /// FR-167 D32 (#5025): with `zero_copy_shared` and `cross_adapter` both
    /// off, or sent back by `rc_media_legacy`, a reopen reads nothing new and
    /// says nothing: the pump's first answer stands, as before D32. Green on
    /// both sides of the fix.
    #[test]
    fn with_both_claims_off_a_reopen_reads_nothing_new() {
        for (legacy, canary) in [
            (None, None),
            (None, Some("capture_wait")),
            (None, Some("capture_wait,capture_stage,copy_readback")),
            (
                Some("zero_copy_shared,cross_adapter"),
                Some("capture_wait,capture_stage,zero_copy_shared,cross_adapter"),
            ),
        ] {
            let off = paths(legacy, canary);
            for paced in [false, true] {
                assert_eq!(
                    reopen_with(paced, &off, || unreachable!("no read")),
                    paced,
                    "{legacy:?} {canary:?}"
                );
                assert_eq!(
                    restage_with(
                        paced,
                        &off,
                        || unreachable!("no read"),
                        |_| unreachable!("nothing said")
                    ),
                    paced,
                    "{legacy:?} {canary:?}"
                );
            }
        }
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
        // with no stage), on the hold it read again (FR-167 D32), so no
        // `unstaged` open is kept from the first read.
        const OPEN_VP9: &str = "capture::open_async(target_fps, downscale, opens.first,";
        const REOPEN_VP9: &str = "capture::open_async(target_fps, downscale, \
            capture::pace::dc_open(pace_capture, false, &media_paths, session_id),";
        const OPEN_FFMPEG: &str = "capture::open_async(target_fps, downscale, \
            capture::pace::dc_open(pace_capture, staged, &media_paths, session_id),";
        // FR-167 D32 (#5025): a reopen opens on the hold it read again, so its
        // `Open` is made there, never kept from the pump's first read. It ends
        // before the call's `),`: rustfmt splits the transport flip's over lines,
        // with a comma after `session_id`.
        const REOPEN_FFMPEG: &str = "capture::open_async(target_fps, downscale, \
            capture::pace::dc_open(pace_capture, false, &media_paths, session_id";
        // FR-167 D32 (#5025): the old capture is held aside, let go of first
        // where the capture waits, and the hold read again before the open.
        // #5632: in one call with the backoff, which the flip does not have.
        const LET_GO: &str = "let backoff = Some(&mut reopen_backoff); \
            let mut old = capture::pace::dc_let_go(pace_capture, capturer, backoff).await;";
        const LET_GO_AT_THE_FLIP: &str =
            "let mut old = capture::pace::dc_let_go(pace_capture, capturer, None).await;";
        const REREAD_VP9: &str = "pace_capture = capture::pace::dc_reopen(pace_capture, &media_paths, false); \
            if pace_capture { drop(old.take()); } empty_guard.arm(pace_capture);";
        const REREAD_FFMPEG: &str = "pace_capture = capture::pace::dc_reopen(pace_capture, &media_paths, true); \
            if pace_capture { drop(old.take()); } empty_guard.arm(pace_capture);";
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
            &format!("{LET_GO} {REREAD_VP9} capturer = {REOPEN_VP9}"),
        );
        // The stage's reopen opens the first open again, on the hold it read
        // again (`vp9_stage::Opens::restage`, its cell and D32's below).
        want(pump, &code, 2, "capture::open_async(");
        want(pump, &code, 1, "capture::pace::dc_open(");
        want(
            pump,
            &code,
            1,
            "capture::pace::dc_open(pace_capture, false,",
        );
        want(
            pump,
            &code,
            1,
            "let opens = vp9_stage::Opens::decide(&media_paths, pace_capture, session_id);",
        );
        want(pump, &code, 1, "opens.first,");
        want(pump, &code, 0, "opens.unstaged");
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
                 {LET_GO_AT_THE_FLIP} {REREAD_FFMPEG} capturer = {REOPEN_FFMPEG}"
            ),
        );
        want(
            pump,
            &code,
            1,
            &format!("let t = watch.start(); {LET_GO} {REREAD_FFMPEG} capturer = {REOPEN_FFMPEG}"),
        );
        // The fourth is the capture stage's reopen, the same paced open, which
        // carries the session's `copy_readback` as the other three do. The
        // four `dc_open`s: the two stage-less reopens' (each on the hold read
        // again, FR-167 D32), the first open's on the stage decision, and the
        // stage's own.
        want(pump, &code, 4, "capture::open_async(");
        want(pump, &code, 4, "capture::pace::dc_open(");
        want(
            pump,
            &code,
            1,
            "let staged = capture::stage::dc_capture_stage(&media_paths, pace_capture);",
        );
        want(pump, &code, 0, "unstaged");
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
                    "let mut pace_capture = capture::pace::dc_capture_wait(&media_paths, {staged});"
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
    /// stage-less, on the hold it read again (FR-167 D32), with its own gate,
    /// whatever the code between the open and the loop becomes.
    #[test]
    fn each_dc_pump_lets_a_capture_opened_for_a_stage_s_pace_go_at_its_own_loop() {
        for (pump, label) in [
            ("media_pump_vp9_444_dc", "VP9-444 DC"),
            ("media_pump_ffmpeg_dc", "FFmpeg DC"),
        ] {
            let body = pump_body(pump);
            const LOOP: &str = "\n    loop {\n";
            assert_eq!(body.matches(LOOP).count(), 1, "{pump}: one loop of its own");
            let call = format!(
                "\n    capturer = capture::stage::at_own_loop(capturer, \"{label}\", session_id);"
            );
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

    /// FR-167 D34 (#5040's review, m4), red when one override goes: the
    /// let-go at a pump's own loop (`stage::at_own_loop`) and `stage::no_stage`
    /// trust each capture's own `paced_by_stage()`. A capture that drops its
    /// gate on `Open::paced_by_stage` and keeps the trait's `false` would pass
    /// both, and run with no clock (#5011's M1). So, read from the source
    /// (every `.rs` file under `src`, each without its test modules):
    /// - every `impl ScreenCapture for` is in one of the two lists below, and a
    ///   new one fails until it is;
    /// - each capture that drops its gate for a stage overrides
    ///   `paced_by_stage`;
    /// - a capture that takes its frames from another hands the question on;
    /// - the reads of an `Open`'s `paced_by_stage` are the ones named here, so
    ///   a new reader names the capture it builds.
    ///
    /// An impl is found at any indent, so one in an inline module counts too
    /// (#5040's review pass 2, n6 (a)). What it does not see (n6 (b)-(e)): an
    /// impl a macro makes; a backend put in KEEPS that drops its gate on a read
    /// not spelled `open.paced_by_stage` (a destructured `Open`); an override
    /// that answers a constant instead of its `Open`; and a product module
    /// whose `#[cfg(..)]` line holds "test" for another reason. The wrapper
    /// rule (`.next_frame(`) holds one impl, #5632's `DisplayGate`.
    #[test]
    fn every_capture_that_drops_its_gate_for_a_stage_answers_paced_by_stage_itself() {
        // Built from `Open::paced_by_stage` to drop the backend's own gate.
        const DROPS: &[(&str, &str)] = &[
            ("capture/scrap_backend.rs", "ScrapCapture"),
            ("capture/wgc_backend.rs", "WgcCapture"),
            ("system_context/capture_pump.rs", "SystemContextCapture"),
        ];
        // The trait's `false`, each for its reason.
        const KEEPS: &[(&str, &str)] = &[
            // Read no `Open`: a clock of their own, or none.
            ("capture/drm_backend.rs", "DrmCapture"),
            ("capture/portal/backend.rs", "PortalCapture"),
            ("capture/synthetic_backend.rs", "SyntheticCapture"),
            ("capture/mod.rs", "NoopCapture"),
            // The stage itself, which a pump's loop reads as it is.
            ("capture/stage.rs", "StagedCapture"),
            // Holds nothing of the capture it stands for.
            ("capture/stage.rs", "Unstaged"),
            // #5632 — takes its frames from another, and hands the question
            // on to it (the wrapper rule below).
            ("capture/display.rs", "DisplayGate"),
        ];
        // The product's reads of an `Open`'s `paced_by_stage`, by file: the
        // opener's two (WGC's `primary_paced`, `scrap_open`), and the
        // SYSTEM-context worker's two (its GDI bucket rule, its capture).
        const READS: &[(&str, usize)] =
            &[("capture/mod.rs", 2), ("system_context/capture_pump.rs", 2)];
        // A file that is a test module of its own.
        const TEST_FILES: &[(&str, &str, &str)] = &[
            (
                "peer/vp9_stage/two_clocks.rs",
                "peer/vp9_stage.rs",
                "mod two_clocks;",
            ),
            (
                "media_share/notice_tests.rs",
                "media_share.rs",
                "mod notice_tests;",
            ),
            (
                "peer/encode_stage/m6_tests.rs",
                "peer/encode_stage.rs",
                "mod m6_tests;",
            ),
        ];
        // The override, at whatever indent its impl stands.
        const OVERRIDE: &str = "fn paced_by_stage(&self) -> bool {";

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("a source folder") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let rel = path.strip_prefix(&root).expect("under src");
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    files.push((rel, std::fs::read_to_string(&path).expect("readable")));
                }
            }
        }
        assert!(files.len() > 100, "the walk found the sources");
        for (test_file, parent, decl) in TEST_FILES {
            let (_, src) = files.iter().find(|(f, _)| f == parent).expect("its parent");
            let lines: Vec<&str> = src.lines().collect();
            let at = lines
                .iter()
                .position(|l| l == decl)
                .expect("its declaration");
            assert_eq!(lines[at - 1], "#[cfg(test)]", "{test_file} is tests only");
        }
        // A file without its test modules: a `mod … {` at the top level under
        // a `#[cfg(…test…)]`, to its closing brace at the top level.
        let product = |src: &str| {
            let (mut out, mut armed, mut skip) = (String::new(), false, false);
            for line in src.lines() {
                if skip {
                    skip = line != "}";
                    continue;
                }
                if armed && line.starts_with("mod ") && line.ends_with('{') {
                    (armed, skip) = (false, true);
                    continue;
                }
                let gate = line.starts_with("#[cfg(") && line.contains("test");
                armed = (gate && !line.contains("not(test")) || (armed && line.starts_with("#["));
                out.push_str(line);
                out.push('\n');
            }
            out
        };
        // Each `impl … ScreenCapture for <ty>` at any indent, with its block
        // to the brace that closes it at the impl's own indent.
        let impls = |code: &str| {
            let mut out = Vec::new();
            let mut lines = code.lines();
            while let Some(line) = lines.next() {
                let head = line.trim_start();
                if !(head.starts_with("impl") && head.contains("ScreenCapture for ")) {
                    continue;
                }
                let close = format!("{}}}", &line[..line.len() - head.len()]);
                let ty = head.split("ScreenCapture for ").nth(1).unwrap_or("");
                let ty = ty.split([' ', '<']).next().unwrap_or("").to_string();
                let block: Vec<&str> = lines.by_ref().take_while(|l| *l != close).collect();
                out.push((ty, block.join("\n")));
            }
            out
        };
        let inline = impls(
            "#[cfg(target_os = \"macos\")]\nmod imp {\n    impl ScreenCapture for Inline {\n        \
             fn paced_by_stage(&self) -> bool {\n            self.paced\n        }\n    }\n}\n",
        );
        assert_eq!(inline.len(), 1, "an impl in an inline module is found");
        assert_eq!(inline[0].0, "Inline");
        assert!(inline[0].1.contains(OVERRIDE), "{}", inline[0].1);
        let mut found = Vec::new();
        let mut reads = Vec::new();
        for (rel, src) in &files {
            if TEST_FILES.iter().any(|(f, _, _)| f == rel) {
                continue;
            }
            let code = product(src);
            let n = code.matches("open.paced_by_stage").count();
            if n > 0 {
                reads.push((rel.clone(), n));
            }
            for (ty, block) in impls(&code) {
                found.push((rel.clone(), ty, block));
            }
        }
        let listed = DROPS.iter().chain(KEEPS);
        for (rel, ty, _) in &found {
            assert!(
                listed.clone().any(|(f, t)| f == rel && t == ty),
                "{rel}: `impl ScreenCapture for {ty}` is in neither list. If it drops its \
                 gate on `Open::paced_by_stage`, it overrides `paced_by_stage`, in DROPS"
            );
        }
        for (rel, ty) in listed {
            assert!(
                found.iter().any(|(f, t, _)| f == rel && t == ty),
                "{rel}: no `impl ScreenCapture for {ty}`: the list is stale"
            );
        }
        for (rel, ty) in DROPS {
            let (_, _, block) = found
                .iter()
                .find(|(f, t, _)| f == rel && t == ty)
                .expect(ty);
            assert!(
                block.contains(OVERRIDE),
                "{rel}: {ty} drops its gate for a stage, so it says so: override `paced_by_stage`"
            );
        }
        for (rel, ty, block) in &found {
            if block.contains(".next_frame(") {
                assert!(
                    block.contains(OVERRIDE) && block.contains(".paced_by_stage()"),
                    "{rel}: {ty} takes its frames from another capture: it delegates `paced_by_stage`"
                );
            }
        }
        reads.sort();
        let mut want: Vec<_> = READS.iter().map(|(f, n)| (f.to_string(), *n)).collect();
        want.sort();
        assert_eq!(
            reads, want,
            "the reads of an `Open`'s `paced_by_stage`: a new one names the capture it builds"
        );
    }

    /// #5632 — which reopen of a pump's own lets its old capture go first, and how
    /// long it waits after that: the error arm its backoff, and the flip nothing,
    /// except on Windows, where the thread behind the old one needs a moment. The
    /// old one goes before the wait. That each reopen asks is read above, in
    /// `with_the_switch_on_no_dc_pump_sleeps_on_an_empty`.
    ///
    /// Red: an unpaced one held on Windows; no wait at its flip; one elsewhere; or
    /// the old one dropped after the wait.
    #[tokio::test(start_paused = true)]
    async fn the_old_capture_goes_first_on_windows_and_where_the_new_one_waits() {
        type WentAt = std::sync::Arc<std::sync::Mutex<Option<tokio::time::Instant>>>;
        struct Old(WentAt);
        impl Drop for Old {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = Some(tokio::time::Instant::now());
            }
        }
        #[async_trait::async_trait]
        impl ScreenCapture for Old {
            async fn next_frame(&mut self) -> anyhow::Result<Option<crate::capture::Frame>> {
                Ok(None)
            }
            fn monitor_count(&self) -> u8 {
                1
            }
            fn refresh_hz(&self) -> Option<u16> {
                None
            }
        }
        for (windows, paced, held) in [
            (true, false, false),
            (true, true, false),
            (false, true, false),
            (false, false, true),
        ] {
            for (fails, waits) in [(true, 500), (false, if windows { 200 } else { 0 })] {
                let mut ladder = crate::capture::ReopenBackoff::new();
                let (went, from) = (WentAt::default(), tokio::time::Instant::now());
                let old = Box::new(Old(went.clone()));
                let given = fails.then_some(&mut ladder);
                let kept = let_go_on(windows, paced, old, given).await;
                let case = format!("Windows {windows}, paced {paced}, it fails: {fails}");
                assert_eq!(kept.is_some(), held, "{case}");
                assert_eq!(*went.lock().unwrap(), (!held).then_some(from), "{case}");
                assert_eq!(from.elapsed(), Duration::from_millis(waits), "{case}");
            }
        }
        let (went, from) = (WentAt::default(), tokio::time::Instant::now());
        let here = dc_let_go(false, Box::new(Old(went)), None).await.is_some();
        assert_eq!(here, !cfg!(target_os = "windows"));
        assert_eq!(!from.elapsed().is_zero(), cfg!(target_os = "windows"));
    }

    /// #5632 — who opens a failed capture again, the track pump, the two DataChannel
    /// pumps and the capture stage, waits by [`super::super::ReopenBackoff::rest`],
    /// which a display that comes on ends. The stage ends at its stop first,
    /// whatever the display does.
    ///
    /// Red: a plain sleep in one of them, or the stage's stop behind the wait.
    #[test]
    fn who_opens_a_failed_capture_again_waits_by_the_one_rest() {
        let squeezed = |src: &str| {
            let product = src.split("\nmod tests {").next().expect("the product");
            product.split_whitespace().collect::<String>()
        };
        let pumps = squeezed(include_str!("../peer.rs"));
        let stage = squeezed(include_str!("stage.rs"));
        let here = squeezed(include_str!("pace.rs"));
        for (src, rest, times) in [
            (&pumps, "drop(capturer);reopen_backoff.rest().await;", 1),
            (&pumps, "letbackoff=Some(&mutreopen_backoff);", 2),
            (&pumps, "reopen_backoff", 3 + 3),
            (&here, "Some(ladder)=>ladder.rest().await,", 1),
            (
                &stage,
                "biased;_=stop.cancelled()=>returnNone,_=super::pace::dc_let_go(true,old,backoff)=>{}",
                1,
            ),
        ] {
            assert_eq!(src.matches(rest).count(), times, "{rest}");
        }
    }

    /// #5632 — [`LET_GO_WITHIN`] is longer than either thread needs, as their own
    /// sources have it, and a viewer does not notice it.
    ///
    /// Red: a worker that looks less often, or grabs for longer, than it allows.
    #[test]
    fn the_flip_waits_for_longer_than_a_capture_thread_needs() {
        for (src, its) in [
            (
                include_str!("scrap_backend.rs"),
                "let deadline = Instant::now() + Duration::from_millis(100);",
            ),
            (
                include_str!("wgc_backend.rs"),
                "Some(wake) => wait_for_a_move(wake, Duration::from_millis(100)), \
                 None => thread::sleep(Duration::from_millis(100)), }",
            ),
        ] {
            assert!(code_of(src).contains(&code_of(its)), "{its}");
        }
        assert!(LET_GO_WITHIN >= Duration::from_millis(100) * 2);
        assert!(LET_GO_WITHIN <= Duration::from_millis(500));
    }

    /// FR-167 D32 (#5025), red first — the pumps, read from `peer.rs` as
    /// compiled: every capture a DataChannel pump opens after its first reads
    /// the hold again. Each inline reopen (the VP9 pump's error arm; the FFmpeg
    /// pump's error arm and transport flip) reads [`dc_reopen`] after its
    /// backoff and before its open, lets go of the old capture first when the
    /// new one waits too, and re-arms the guard; the capture stage's reopen
    /// reads [`dc_restage`]. Red: the hold was read once per pump.
    #[test]
    fn every_dc_pump_reopen_reads_the_hold_again() {
        // `{staged}` is what the pump passed `dc_capture_wait` at its open; a
        // reopen opens stage-less (#5011).
        const REREAD: &str = "pace_capture = capture::pace::dc_reopen(pace_capture, &media_paths, {staged}); \
            if pace_capture { drop(old.take()); } \
            empty_guard.arm(pace_capture); \
            capturer = capture::open_async(target_fps, downscale, \
            capture::pace::dc_open(pace_capture, false, &media_paths, session_id";
        const RESTAGE: &str = "capture::pace::dc_open(\
            capture::pace::dc_restage(pace_capture, &paths, true, session_id), true, &paths, session_id,),";
        let mut misses = Vec::new();
        for (pump, reopens, stages, staged) in [
            ("media_pump_vp9_444_dc", 1, 0, false),
            ("media_pump_ffmpeg_dc", 2, 1, true),
        ] {
            let code = code_of(&pump_body(pump));
            let reread = REREAD.replace("{staged}", &staged.to_string());
            let first = format!(
                "let mut pace_capture = capture::pace::dc_capture_wait(&media_paths, {staged});"
            );
            for (what, want) in [
                (reread.as_str(), reopens),
                (
                    "let mut old = capture::pace::dc_let_go(pace_capture, capturer,",
                    reopens,
                ),
                ("drop(old);", reopens),
                (RESTAGE, stages),
                (first.as_str(), 1),
            ] {
                let found = code.matches(&code_of(what)).count();
                if found != want {
                    misses.push(format!("{pump}: {found} of `{what}`, want {want}"));
                }
            }
            // Every open but the first reads the hold again.
            let opens = code.matches("capture::open_async(").count();
            let reads = code.matches("capture::pace::dc_reopen(").count()
                + code.matches("capture::pace::dc_restage(").count();
            if reads + 1 != opens {
                misses.push(format!(
                    "{pump}: {opens} opens, {reads} reads of the hold after the first"
                ));
            }
        }
        assert!(
            misses.is_empty(),
            "a pump's reopen does not read the hold again:\n{}",
            misses.join("\n")
        );
    }

    /// FR-167 D32 after #5009 (R8 part 2), red first: the VP9-444 pump's
    /// capture stage (`peer/vp9_stage.rs`, on `encode_stage`) reopens its
    /// capture on its own thread, as the FFmpeg pump's stage does. So its
    /// opener reads the hold again too ([`dc_restage`], by `Opens::restage`
    /// since #5033), with the `staged` that pump passed [`dc_capture_wait`]
    /// at its open: `false`. Red: the opener opened on the pump's first
    /// answer (#5009's, and #5033's `first`).
    #[test]
    fn the_vp9_stage_s_reopen_reads_the_hold_again() {
        let src = include_str!("../peer/vp9_stage.rs").replace("\r\n", "\n");
        let head = "pub(super) fn capture_stage(";
        assert_eq!(src.matches(head).count(), 1, "one {head:?} in vp9_stage.rs");
        let rest = &src[src.find(head).unwrap()..];
        let body = code_of(&rest[..rest.find("\n}\n").expect("the fn's end")]);
        let restage = code_of(
            "crate::capture::open_async(fps, crate::capture::DownscalePolicy::Never, \
             decided.restage(&paths, session_id),",
        );
        assert_eq!(body.matches(&restage).count(), 1, "{restage}");
        assert_eq!(
            body.matches("crate::capture::open_async(").count(),
            body.matches("decided.restage(").count(),
            "every open the VP9-444 stage makes reads the hold again"
        );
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

    /// FR-167 D32 (W-19's review of #5027, n4): a stage reopen the hold would
    /// hold writes ONE ladder entry of its own, `capture_stage ->
    /// capture_stage` marked `capture`, with the reason R8's canary counts.
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    #[test]
    fn a_stage_held_reopen_writes_its_own_ladder_entry() {
        let session = bson::oid::ObjectId::new();
        let ladder = crate::media_plan::test_ladder(session, || {
            held_at_stage_reopen(session, HELD_AT_STAGE_REOPEN)
        });
        assert_eq!(ladder.len(), 1, "{ladder:?}");
        assert_eq!(
            (ladder[0].from.as_str(), ladder[0].to.as_str()),
            ("capture_stage", "capture_stage")
        );
        assert_eq!(ladder[0].why, HELD_AT_STAGE_REOPEN);
        assert_eq!(ladder[0].kind, Some("capture"));
    }

    /// FR-167 D32 after #5033 (R12 for VP9-444), red first on the merge with
    /// it: the VP9-444 pump's opens come from one decision read before its
    /// first (`vp9_stage::Opens`), and EACH reads D32's walk where its capture
    /// opens, so none opens on an answer the hold gave another capture:
    ///
    /// - the first open (`opens.first`), on [`dc_capture_wait`]'s answer at
    ///   the pump's open: read, then decided, then opened;
    /// - the pump's own reopen (its capture-error arm), on [`dc_reopen`]'s
    ///   answer after the backoff, its `Open` made there;
    /// - the stage's reopen (`capture_stage`'s opener), on `Opens::restage`,
    ///   which reads [`dc_restage`] with the pump's `false`.
    ///
    /// `Opens` keeps the first open only, so a reopen's `Open` kept beside it
    /// fails here, as does an opener that opens the first read's answer. Red
    /// on the merge's text: the error arm opened `opens.unstaged`, and the
    /// stage's opener `first`.
    #[test]
    fn each_vp9_444_open_from_one_decision_reads_the_walk() {
        let src = include_str!("../peer/vp9_stage.rs").replace("\r\n", "\n");
        let item = |head: &str| -> String {
            assert_eq!(src.matches(head).count(), 1, "one {head:?} in vp9_stage.rs");
            let rest = &src[src.find(head).unwrap()..];
            code_of(&rest[..rest.find("\n}\n").expect("its end")])
        };
        let (made, stage) = (item("impl Opens {"), item("pub(super) fn capture_stage("));
        let pump = code_of(&pump_body("media_pump_vp9_444_dc"));
        let mut misses = Vec::new();

        // `Opens` keeps the decision and the first open, nothing else.
        let opens = item("pub(super) struct Opens {");
        let kept = code_of(
            "pub(super) struct Opens { pub staging: Staging, pub first: crate::capture::pace::Open,",
        );
        if opens != kept {
            misses.push(format!("Opens: `{opens}`, want `{kept}`"));
        }
        // 1. The first open: the walk's answer, then the decision, then the open.
        let at = |what: &str| pump.find(&code_of(what));
        let order = [
            at("let mut pace_capture = capture::pace::dc_capture_wait(&media_paths, false);"),
            at("let opens = vp9_stage::Opens::decide(&media_paths, pace_capture, session_id);"),
            at("let mut capturer = capture::open_async(target_fps, downscale, opens.first,"),
        ];
        if !matches!(order, [Some(r), Some(d), Some(o)] if r < d && d < o) {
            misses.push(format!(
                "the first open: the read, the decision and the open at {order:?}, want them in that order"
            ));
        }

        let mut want = |site: &str, hay: &str, n: usize, what: &str| {
            let found = hay.matches(&code_of(what)).count();
            if found != n {
                misses.push(format!("{site}: {found} of `{what}`, want {n}"));
            }
        };
        want(
            "Opens::of",
            &made,
            1,
            "first: dc_open(pace_capture, staging.staged(), media_paths, session_id),",
        );
        want(
            "Opens::restage",
            &made,
            1,
            "dc_open(dc_restage(self.first.paced, media_paths, false, session_id), \
             self.staging.staged(), media_paths, session_id",
        );
        want("impl Opens", &made, 2, "dc_open(");
        want("impl Opens", &made, 1, "dc_restage(");

        // 2. The pump's own reopen: the hold read again, an open made there.
        want(
            "the pump's reopen",
            &pump,
            1,
            "pace_capture = capture::pace::dc_reopen(pace_capture, &media_paths, false); \
             if pace_capture { drop(old.take()); } empty_guard.arm(pace_capture); \
             capturer = capture::open_async(target_fps, downscale, \
             capture::pace::dc_open(pace_capture, false, &media_paths, session_id),",
        );
        // Of the decision, the pump reads its switch and its first open, once
        // each, and hands the stage the paths its reopen reads the hold by.
        want("the pump", &pump, 1, "opens.staging");
        want("the pump", &pump, 1, "opens.first");
        want("the pump", &pump, 2, "opens.");
        want("the pump", &pump, 2, "capture::open_async(");
        want(
            "the pump",
            &pump,
            1,
            "vp9_stage::capture_stage(capturer, opens, target_fps, session_id, \
             &control_dc, &pipeline, &media_paths",
        );

        // 3. The stage's reopen: `restage`, nothing kept from the first read.
        want(
            "the stage's reopen",
            &stage,
            1,
            "crate::capture::open_async(fps, crate::capture::DownscalePolicy::Never, \
             decided.restage(&paths, session_id),",
        );
        want(
            "the stage's reopen",
            &stage,
            1,
            "crate::capture::open_async(",
        );
        want("the stage's reopen", &stage, 0, "first");

        assert!(
            misses.is_empty(),
            "a VP9-444 open does not read D32's walk where its capture opens:\n{}",
            misses.join("\n")
        );
    }
}
