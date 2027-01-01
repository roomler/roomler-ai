// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 part 2 (FR-167 #5004) — the VP9-444 session on the encode stage.
//!
//! On `encode_stage`, `media_pump_vp9_444_dc` hands its session here once its
//! start has run (the capture opened, the notices sent, the pipeline
//! registered, the transport read): the capture moves onto R4b's stage, the
//! send side onto R7's [`DcSink`], the frame path onto the encode stage with
//! libvpx's backend (`encode::stage_vp9`), and the decisions onto the session
//! shell (`peer::encode_stage`) with this codec's [`ShellHooks`]. Off, the
//! default, the pump runs its own loop as before: the switch read is the only
//! change to it.
//!
//! | The old pump | Here |
//! |---|---|
//! | `Vp9Encoder::new_with_fps_chroma` inline at a dims change (R8's RED) | the stage's make-before-break (`VpxBackend::spec_for` / `build` / `adopt`) |
//! | `Vp9Encoder::new failed — pump exits`, silent | `ExitWhy::NoEncoder` → `rc:media-plan` `no_encoder`, its trail naming `libvpx-vp9` |
//! | `VP9-444 encode error — pump exits`, silent | rc.443's ladder on the stage; past it `ExitWhy::EncoderFault` → `rc:media-plan` `encoder_fault` |
//! | the DC mutex per frame (D26) | R7's sink: no lock on the frame path |
//! | `dc.buffered_amount() > dc_buffered_high` → shed | the sink's watermark ([`DcSink::set_watermark`]), set here by transport, none while FR-148's budget acts |
//! | the lock overlay substituted after the resample, on every frame it encoded, keepalives included | [`LockOverlay`], a `FrameSource` around R4b's reader, which decides the stage's keepalive too (`FrameSource::keepalive`) |
//! | `pace_software` every 30 access units, at the heartbeat | [`Vp9Hooks::on_encoded`], every 30 encoded frames |
//! | the heartbeat every 30 access units (≈1 s) | the stage's window (2 s), [`Vp9Hooks::heartbeat`] |
//! | the scene change and the boost as INFO lines in the loop | counts in `VpxTelemetry`, on the heartbeat (D28) |
//!
//! ⚠️ Every hook runs on the shell's task between two events and never waits
//! (`ShellHooks`' contract): the watermark and the overlay are atomic stores.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

use super::TargetResolution;
use super::encode_stage::{ShellHooks, ShellParts, ShellState};
use crate::capture::ScreenCapture;
use crate::encode::controller::{OpenerGrace, RateLaw, SessionController, Stepped};
use crate::encode::plan::{Plan, PlanCell, PlanKnobs};
use crate::encode::stage::{
    DcSinkPort, DropWhy, EVENT_DEPTH, EncodeStage, Encoded, FrameSource, GateSkip, Parts,
    StageWindow, Taken, WINDOW_EVERY,
};
use crate::encode::stage_vp9::{VpxOpener, VpxSession, VpxTelemetry};
use crate::media_sink::DcSink;

/// The codec's label in the shell's lines and `rc:media-plan`.
const CODEC_LABEL: &str = "VP9-444";

/// rc.166 Change D — the watermark on a constrained (relay) path: shed before
/// the relay's small pipe backs up seconds deep.
const RELAY_WATERMARK: u64 = 256 * 1024;
/// The watermark on a direct path (the old pump's `DC_BUFFERED_HIGH_BYTES`).
const DIRECT_WATERMARK: u64 = 1_048_576;
/// rc.166 — the send queue's depth on a relay: VP9-444 frames are large, so a
/// shallow queue keeps input's head-of-line delay low.
const RELAY_SEND_DEPTH: usize = 2;
/// The send queue's depth on a direct path: a deeper queue absorbs a
/// high-motion burst instead of shedding it (the "movement stutter").
const DIRECT_SEND_DEPTH: usize = 8;
/// FR-112 P2 — the software pace steps once per this many encoded frames, as
/// the old pump stepped it at its heartbeat.
const PACE_EVERY_FRAMES: u64 = 30;

/// What `media_pump_vp9_444_dc` hands over once its start has run.
pub(super) struct Session {
    pub session_id: ObjectId,
    pub video_bytes_dc: crate::media_sink::Stash,
    pub keyframe_requested: Arc<AtomicBool>,
    pub target_resolution: Arc<std::sync::Mutex<TargetResolution>>,
    pub lock_state_rx: tokio::sync::watch::Receiver<crate::lock_state::Observed>,
    pub quality_state: Arc<AtomicU8>,
    /// The chroma the session resolved (`vp9_chroma_is_444`: the session's
    /// pick, else `ROOMLERD_VP9_CHROMA`, else 4:4:4), as the pipeline's key.
    pub chroma_444: bool,
    pub control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pub pc: Arc<RTCPeerConnection>,
    pub capture_native_dims: Arc<AtomicU64>,
    pub encoded_dims: Arc<AtomicU64>,
    pub viewer_report: Arc<crate::encode::viewer_rate::ViewerFeedback>,
    pub priority: Arc<AtomicU8>,
    pub chunk_framing: bool,
    pub stats_now: tokio::sync::mpsc::Sender<ObjectId>,
    pub media_paths: crate::media_paths::MediaPaths,
    pub media_window: Option<crate::media_window::MediaWindow>,
    pub delivery: crate::media_delivery::DeliverySampler,
    pub lanes: crate::media_deadline::Pump,
    pub pipeline: crate::media_share::Pipeline,
    pub capturer: Box<dyn ScreenCapture>,
    pub capture: crate::capture::stage::Stage,
    pub constrained: bool,
    pub target_fps: u32,
    /// FR-112 P2 — `sw_fps_60_enabled`.
    pub sw_tier: bool,
    pub relay_idr_thrift: bool,
    pub pump_started: Instant,
    /// R4a's switch, for the heartbeat's `capture_wait`.
    pub pace_capture: bool,
    /// FR-93 P6c — a capture stopped at the screen ends the session, as the
    /// old pump's capture error did (`encode_stage::after_exit`).
    pub rc_sessions: crate::rc_sessions::RcSessionRegistry,
}

/// Why `encode_stage` is refused for this session before its capture opens, in
/// the words of the FFmpeg pump's switch: no capture stage (R4a holds the host
/// back: a Mac, GPU frames that do not land), `bg_rebuild=0` or
/// `bg_rebuild_constrained=0` (the stage never rebuilds inline, so a device
/// that turned either off keeps the loop). A capture that opens unavailable is
/// refused after the open ([`CAPTURE_UNAVAILABLE`]). Pure, so a cell reads it
/// without the environment. The words are `refused`'s `path:why` after the
/// path, as `media_paths::encode_stage_refusal`'s are.
fn refusal(
    capture_stage: bool,
    bg_rebuild: bool,
    bg_rebuild_constrained: bool,
) -> Option<&'static str> {
    if !capture_stage {
        Some("no_capture_stage")
    } else if !bg_rebuild || !bg_rebuild_constrained {
        Some("requires:bg_rebuild")
    } else {
        None
    }
}

/// The capture opened unavailable: `refused`'s reason, read after the open.
const CAPTURE_UNAVAILABLE: &str = "capture_unavailable";

/// R4b's stage thread did not start: `refused`'s reason.
const STAGE_NOT_STARTED: &str = "capture_stage_not_started";

/// FR-167 R12 for VP9-444 (#5033) — whether this session's capture goes on
/// R4b's stage, read once, before the pump's first open, so that one decision
/// states `staged` at each open (`pace::dc_open`): the first open and the
/// stage's reopen state it, and the pump's own reopen, which runs only with no
/// stage, states `false`. FFmpeg's pump reads its own the same way
/// (`stage::dc_capture_stage`). On `one_clock` (FR-167 D34; `high_refresh`
/// brings it) a staged capture is then paced by the stage's cadence alone,
/// and every other keeps its backend's gate: two clocks cost a staged capture
/// frames (#5033's reading: scrap on DXGI 86-91 % of the target, WGC's legacy
/// gate 96-97 %), and one costs none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Staging {
    /// `encode_stage` is off: the pump's own loop, and nothing more is read.
    Off,
    /// `encode_stage` is on, and refused before the open for this reason of
    /// [`refusal`]'s.
    Refused(&'static str),
    /// The capture opens for the stage's pace and goes on the stage
    /// ([`capture_stage`]).
    Staged,
}

impl Staging {
    /// The decision from the session's paths and R4a's answer: the switch
    /// first, so with `encode_stage` off nothing more is read.
    pub(super) fn decide(media_paths: &crate::media_paths::MediaPaths, pace_capture: bool) -> Self {
        if !media_paths.is_new(crate::media_paths::MediaPath::EncodeStage) {
            return Self::Off;
        }
        Self::of(
            crate::capture::stage::dc_capture_stage(media_paths, pace_capture),
            crate::encode::bg_rebuild_enabled(),
            crate::encode::bg_rebuild_constrained_enabled(),
        )
    }

    /// [`Self::decide`] past the switch, from what it reads.
    fn of(capture_stage: bool, bg_rebuild: bool, bg_rebuild_constrained: bool) -> Self {
        refusal(capture_stage, bg_rebuild, bg_rebuild_constrained)
            .map_or(Self::Staged, Self::Refused)
    }

    /// What the pump states at its first open (`pace::dc_open`'s `staged`).
    pub(super) fn staged(self) -> bool {
        self == Self::Staged
    }
}

/// The pump's opens from its one [`Staging`] (#5033), read before the first.
/// Only the first open is kept. Each reopen reads the capture hold again
/// where its capture opens (FR-167 D32): the stage's by [`Self::restage`],
/// and the pump's own, its capture-error arm's, by `capture::pace::dc_reopen`
/// with its `Open` made there (`staged: false`: it runs only with no stage).
/// So no reopen opens on the answer the hold gave the first capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Opens {
    pub staging: Staging,
    /// The first open, on R4a's answer at the pump's open
    /// (`capture::pace::dc_capture_wait`, D32's walk), which the stage's
    /// reopen opens again ([`Self::restage`]).
    pub first: crate::capture::pace::Open,
}

impl Opens {
    pub(super) fn decide(
        media_paths: &crate::media_paths::MediaPaths,
        pace_capture: bool,
        session_id: ObjectId,
    ) -> Self {
        let staging = Staging::decide(media_paths, pace_capture);
        Self::of(staging, pace_capture, media_paths, session_id)
    }

    /// [`Self::decide`] from its decision.
    fn of(
        staging: Staging,
        pace_capture: bool,
        media_paths: &crate::media_paths::MediaPaths,
        session_id: ObjectId,
    ) -> Self {
        use crate::capture::pace::dc_open;
        Self {
            staging,
            first: dc_open(pace_capture, staging.staged(), media_paths, session_id),
        }
    }

    /// FR-167 D32 (#5025, q1 = A) — the stage's reopen ([`capture_stage`]'s
    /// opener): the capture hold read again by this open's walk
    /// (`capture::pace::dc_restage`, with the `false` the pump passed at its
    /// open), then the first open. R4b runs no held session, so where the hold
    /// would hold the session now, its capture stays paced, and that is said
    /// and counted: a reopen on the stage never gates otherwise than the
    /// first open.
    pub(super) fn restage(
        &self,
        media_paths: &crate::media_paths::MediaPaths,
        session_id: ObjectId,
    ) -> crate::capture::pace::Open {
        use crate::capture::pace::{dc_open, dc_restage};
        dc_open(
            dc_restage(self.first.paced, media_paths, false, session_id),
            self.staging.staged(),
            media_paths,
            session_id,
        )
    }
}

/// #5008 review P2-9 — the session its keys put on `encode_stage` keeps the
/// old loop: once at INFO, and in its `rc:media-plan` (`encode_stage` out of
/// `new`, `encode_stage:<why>` into `refused`), so the viewer and a field
/// read see the loop the session runs, as on FFmpeg's switch
/// (`encode_stage::refused`). Called only under `encode_stage`.
fn refused(session_id: ObjectId, why: &'static str) {
    info!(
        %session_id,
        codec_label = CODEC_LABEL,
        why,
        "FR-135 R8: encode_stage refused for this session — the VP9-444 pump keeps its own loop"
    );
    crate::media_plan::path_refused(session_id, crate::media_paths::MediaPath::EncodeStage, why);
}

/// R4b's stage for this session's capture, which `encode_stage` stands on, as
/// the pump decided it before its first open ([`Opens`]). The capture comes
/// back with `None` where the stage does not run, and the pump keeps its own
/// loop: a reason of [`refusal`]'s, a capture that opened unavailable, or a
/// stage thread that did not start, where `stage::start` lets go of a capture
/// opened for its pace and the pump's error arm reopens it stage-less, on the
/// hold it read again, with its gate (`stage::no_stage`).
///
/// R12 for VP9-444 (#5033): the stage's reopen opens the pump's first open,
/// so a reopen on the stage never gates otherwise than the first open: on
/// `one_clock` (FR-167 D34; `high_refresh` brings it) the stage's cadence
/// alone, and otherwise the backend's gate under it, as before R12
/// (`pace::dc_open`). FR-167 D32 (#5025, q1 = A): it reads the capture hold
/// again first ([`Opens::restage`]), as the FFmpeg pump's stage does, by
/// `media_paths`.
pub(super) fn capture_stage(
    capturer: Box<dyn ScreenCapture>,
    decided: Opens,
    target_fps: u32,
    session_id: ObjectId,
    control_dc: &Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pipeline: &crate::media_share::Pipeline,
    media_paths: &crate::media_paths::MediaPaths,
) -> (Box<dyn ScreenCapture>, Option<crate::capture::stage::Stage>) {
    let refused = match decided.staging {
        Staging::Off => return (capturer, None),
        Staging::Refused(why) => Some(why),
        Staging::Staged => capturer
            .unavailable()
            .is_some()
            .then_some(CAPTURE_UNAVAILABLE),
    };
    if let Some(why) = refused {
        self::refused(session_id, why);
        return (capturer, None);
    }
    let (opens, cdc, paths) = (pipeline.opens(), control_dc.clone(), media_paths.clone());
    let (capturer, stage) = pipeline.on_a_stage(crate::capture::stage::start(
        capturer,
        target_fps,
        &session_id.to_hex()[18..],
        Box::new(move |fps| {
            Box::pin(crate::capture::open_async(
                fps,
                crate::capture::DownscalePolicy::Never,
                decided.restage(&paths, session_id),
                super::shared_media_waiting_hook(session_id, cdc.clone(), &opens),
            ))
        }),
        Box::new(move |from, to, why| crate::media_plan::capture_rung(session_id, from, to, why)),
    ));
    if stage.is_none() {
        self::refused(session_id, STAGE_NOT_STARTED);
    }
    (capturer, stage)
}

/// The lock overlay (rc.26) as the stage's frame source: while the host's
/// screen is locked, the viewer gets the overlay in place of what the capture
/// took. The old pump substituted it after its resample; here the stage
/// resamples it like any frame. `holds` is the shell's (an atomic store from
/// the lock watch at every event and tick), so the stage's pass takes no lock.
/// A SystemContext worker's capture IS the Winlogon screen, and
/// `Observed::holds` answers false there, as the old pump's gate did.
///
/// ⚠️ FR-101 P4b-2's screen leg is the stage's, for every codec
/// (`EncodeStage::offer_screen`, FR-167 D28): its pass samples what this
/// source hands it. While the lock holds that is the overlay, the screen the
/// viewer sees, where the old pump's `note_frame` read the capture beneath it.
/// A change behind the lock is not one a watcher is watching
/// (`session_idle`'s rule), so it no longer keeps a locked session from idling.
///
/// ⚠️ #5009 review M1 — the overlay covers what the stage ENCODES, keepalives
/// included, as the old pump's did: it re-fed its last real frame at the
/// keepalive and substituted after it. A lock with no new frame (a still
/// screen, or a user-context capture that cannot see Winlogon and answers
/// empty) shows the overlay at the next keepalive, and an unlock onto a still
/// screen shows the desktop again at the next keepalive ([`Self::keepalive`]).
/// Before it, the overlay followed the last real take: the pre-lock desktop
/// stayed up, re-encoded every keepalive, and "Host is locked" never showed.
///
/// CPY-16 (#5011, folded here by #5009 review m1): the substitution is
/// `lock_overlay::over`, the RTP and old VP9-444 pumps' one gate, at the
/// frame's own dims, clock and monitor. Never `lock_overlay::gate`: the lock
/// edge's key frame is the shell's (`ShellState::key_frame_sources`), so
/// `gate`'s ask would be a second one, and it needs a last reading the pass
/// does not own. `lock_overlay::warm` reads its bench switch before the
/// stage's thread starts, so its first read and its line stay off the pass.
struct LockOverlay<F> {
    inner: F,
    holds: Arc<AtomicBool>,
    /// The capture the overlay stands in for, while the overlay is what this
    /// source last handed: an unlock onto a still screen re-feeds it. `None`
    /// once a capture is handed as it is. Moved here, never copied.
    beneath: Option<Arc<crate::capture::Frame>>,
}

impl<F: FrameSource> FrameSource for LockOverlay<F> {
    fn take(&mut self, deadline: Instant) -> Taken {
        match self.inner.take(deadline) {
            Taken::Frame(frame, at, motion) => {
                let holds = self.holds.load(Relaxed);
                let frame = Arc::new(frame);
                self.beneath = holds.then(|| Arc::clone(&frame));
                // CPY-16 (#5011): the one overlay gate. `over` hands back the
                // same `Arc` when the lock does not hold and a fresh one when
                // it does, this source's only reference either way, so the
                // unwrap never copies.
                let frame = crate::lock_overlay::over(frame, holds);
                let frame = Arc::try_unwrap(frame).unwrap_or_else(|a| (*a).clone());
                Taken::Frame(frame, at, motion)
            }
            other => other,
        }
    }
    /// The lock decides the keepalive too. `kept` is the overlay while
    /// `beneath` holds the capture under it, else the capture itself.
    fn keepalive(&mut self, kept: Arc<crate::capture::Frame>) -> Arc<crate::capture::Frame> {
        let holds = self.holds.load(Relaxed);
        match (holds, self.beneath.take()) {
            // Locked, the overlay already up: the same overlay again.
            (true, Some(beneath)) => {
                self.beneath = Some(beneath);
                kept
            }
            // A lock with no new frame: the overlay, at the kept frame's dims.
            (true, None) => {
                let overlay = crate::lock_overlay::over(Arc::clone(&kept), true);
                self.beneath = Some(kept);
                overlay
            }
            // An unlock onto a still screen: the capture under the overlay.
            (false, Some(beneath)) => beneath,
            (false, None) => kept,
        }
    }
    fn set_output_cap(&mut self, cap: Option<(u32, u32)>) {
        self.inner.set_output_cap(cap);
    }
    fn waiting(&self) -> bool {
        self.inner.waiting()
    }
    fn hold(&self) {
        self.inner.hold();
    }
    fn pace(&self, paced: Option<u32>) {
        self.inner.pace(paced);
    }
    fn due(&self, due: Option<Instant>) {
        self.inner.due(due);
    }
}

/// The telemetry's totals at the last heartbeat: the line carries deltas.
#[derive(Debug, Default)]
struct Seen {
    scene_changes: u64,
    scene_keyframes: u64,
    boosts: u64,
    boost_ends: u64,
    adopted: u64,
    watermark_sheds: u64,
}

/// What the VP9-444 loop adds to the shell.
struct Vp9Hooks {
    target_fps: u32,
    sw_tier: bool,
    /// `sw_res_cap_long_edge`, resolved once where the session starts.
    soft_cap: Option<u32>,
    quality_state: Arc<AtomicU8>,
    /// The watermark's handle (a clone of the stage's sink).
    sink: DcSink,
    tele: Arc<VpxTelemetry>,
    overlay: Arc<AtomicBool>,
    stats_now: tokio::sync::mpsc::Sender<ObjectId>,
    send_errors: Arc<AtomicU64>,
    pace_capture: bool,
    relay_idr_thrift: bool,
    /// rc.187 — the burst-gated settle key frame.
    settle_kf: crate::encode::rate_profile::SettleKeyframeGate,
    settle_kf_suppressed: u64,
    /// FR-112 P2's window.
    pace_frames: u64,
    pace_us: u64,
    pace_ops: u64,
    /// The heartbeat's window.
    win_encode_us: u64,
    win_encode_ops: u64,
    win_qp: (u64, i32, u64),
    /// Totals, as the old pump's heartbeat carried them.
    shed_total: u64,
    /// The gate's skips: the old line's `frames_skipped_backpressure` counted
    /// each one with the sheds (#5009 review m2).
    gate_skips: u64,
    /// The dims swaps summed over the stage's windows, as FFmpeg's stage line
    /// totals them: `fr65-stall-census` differences the field (review m2).
    dims_swaps: u64,
    dc_unopen_drops: u64,
    /// The session's captured and empty takes, summed over the stage's
    /// windows: the old line's counters are totals, which the pair's readers
    /// difference from line to line (`scripts/rc-pair.cjs`).
    frames_captured: u64,
    frames_empty: u64,
    seen: Seen,
    lock_edge: LockEdge,
    kf_asks: KeyframeAsks,
}

/// #5031 (#5009's review, pass 2, N1) — the key-frame asks the old VP9-444
/// pump counted in the session's `keyframe_requests` (`rc:session.stats`)
/// that the stage reports and does not count. The old pump counted four kinds:
/// - the lock edge ([`LockEdge`]);
/// - the settle ([`Vp9Hooks::on_captured`]);
/// - the scene change under rc.234's opt-in;
/// - every shed of a frame a later one predicts from (`layering::on_shed`): the
///   unopened channel's two arms, the watermark and the send queue's `Full`.
///
/// The last two are counted here, so a pair reads `idr_count` against
/// `keyframe_requests` alike on both arms (peer.rs's heartbeat note). FFmpeg's
/// pump never counted a shed's ask, so only VP9's hooks count them; the media
/// window's `IdrCause::Resync` is the shell's and stays as it is.
#[derive(Debug, Default)]
struct KeyframeAsks {
    /// `VpxTelemetry::scene_keyframes` as last counted. The heartbeat's
    /// [`Seen`] keeps its own, for the window's figure.
    scene_keyframes: u64,
}

impl KeyframeAsks {
    /// An encoded frame's own asks (`Encoded::resync_asks`): each shed of a
    /// referenced access unit, the watermark's included, and the chain rule's
    /// ask, which the old pump never made and which asks for the same reason.
    /// Then the scene changes' since the last count.
    fn encoded(&mut self, resync_asks: u32, tele: &VpxTelemetry, session_id: ObjectId) {
        if resync_asks > 0 {
            let counters = crate::session_telemetry::counters(session_id);
            for _ in 0..resync_asks {
                counters.note_keyframe();
            }
        }
        self.scenes(tele, session_id);
    }

    /// A frame dropped because the channel is not open yet asks a key frame
    /// (rc.97), as each of the old pump's unopened-channel drops did. Off
    /// FR-148's layering every frame is referenced, so each drop counts.
    fn dropped(&mut self, why: DropWhy, session_id: ObjectId) {
        if why == DropWhy::NotOpen {
            crate::session_telemetry::counters(session_id).note_keyframe();
        }
    }

    /// The scene-change key frames libvpx's detector asked on the stage since
    /// the last count. `VpxTelemetry` is atomic, so a lost event loses none.
    fn scenes(&mut self, tele: &VpxTelemetry, session_id: ObjectId) {
        let now = tele.scene_keyframes.load(Relaxed);
        if now > self.scene_keyframes {
            let counters = crate::session_telemetry::counters(session_id);
            for _ in self.scene_keyframes..now {
                counters.note_keyframe();
            }
            self.scene_keyframes = now;
        }
    }
}

/// CPY-16 (#5011's review, point 2) — the lock edge as the old VP9-444 pump
/// counted it in the session's telemetry (`lock_overlay::gate`'s `on_edge`):
/// an edge of either reading (FR-164 D1), from a first reading taken at the
/// session's start. The ask is the shell's (`ShellState::key_frame_sources`),
/// which FFmpeg's pump never counted, so VP9's hooks count it here.
struct LockEdge(crate::lock_state::Observed);

impl LockEdge {
    /// This reading's overlay answer; an edge since the last one counts once.
    fn read(&mut self, seen: crate::lock_state::Observed, session_id: ObjectId) -> bool {
        if seen.keyframe_edge(std::mem::replace(&mut self.0, seen)) {
            crate::session_telemetry::counters(session_id).note_keyframe();
        }
        seen.holds()
    }
}

impl Vp9Hooks {
    /// The watermark the transport and FR-148's budget call for now
    /// (`DeliverySampler::sheds`' rule, as the sink's fact).
    fn mark(&self, st: &ShellState) {
        let mark = if st.delivery.budget_acts() {
            0
        } else if st.constrained {
            RELAY_WATERMARK
        } else {
            DIRECT_WATERMARK
        };
        self.sink.set_watermark(mark);
    }

    /// The lock watch, read on the shell's side for the stage's overlay, at
    /// each encoded frame and each tick: the pass that follows reads it, so
    /// the overlay crosses an edge one frame late at most while frames flow.
    fn overlay(&mut self, st: &ShellState) {
        let seen = *st.lock_state_rx.borrow();
        let holds = self.lock_edge.read(seen, st.session_id);
        self.overlay.store(holds, Relaxed);
    }
}

impl ShellHooks for Vp9Hooks {
    fn codec_label(&self) -> &'static str {
        CODEC_LABEL
    }

    fn wire_codec(&self) -> &'static str {
        "vp9"
    }

    fn wire_chroma(&self) -> &'static str {
        "yuv420"
    }

    fn delivery_pump(&self) -> crate::media_delivery::Pump {
        crate::media_delivery::Pump::Vp9444Dc
    }

    /// The VP9-444 loop runs at `ROOMLERD_VP9_FPS` on either transport.
    fn profile_fps(&self, _constrained: bool) -> u32 {
        self.target_fps
    }

    fn law(&self, st: &ShellState) -> RateLaw {
        RateLaw::Vp9 {
            // P5 — the quality floor-merges across the shared pipeline.
            quality: st.pipeline.min_quality(self.quality_state.load(Relaxed)),
            sw_tier: self.sw_tier,
            chroma444: st.cell_444,
        }
    }

    fn soft_cap(&self, _governor_cap: Option<u32>) -> Option<u32> {
        // B2's soft cap: libvpx is always software.
        self.soft_cap
    }

    /// rc.187 — a real frame counts the motion episode; the first keepalive
    /// after a burst asks a key frame (FR-10: not on a thrifty relay). The old
    /// pump stepped the gate where it took the frame, upstream of its drops
    /// (the viewer skip, the unopened channel), so it is stepped here, for a
    /// frame encoded or dropped after the take, never in `on_encoded`. The
    /// stage codes the key frame at its next encode.
    fn on_captured(
        &mut self,
        real: bool,
        _motion: &[crate::capture::stage::Motion],
        _damage_pm: Option<u32>,
        st: &mut ShellState,
    ) {
        if real {
            self.settle_kf.note_real_frame();
        } else if let Some(burst) = self.settle_kf.should_fire_on_settle(Instant::now()) {
            if st
                .delivery
                .holds_settle(st.constrained, self.relay_idr_thrift)
            {
                self.settle_kf_suppressed += 1;
            } else {
                st.controller.ask_key_frame();
                crate::session_telemetry::counters(st.session_id).note_keyframe();
                info!(
                    session_id = %st.session_id,
                    codec_label = CODEC_LABEL,
                    burst,
                    "FR-135 R8: idle-settle keyframe (motion burst ended)"
                );
            }
        }
    }

    fn on_encoded(&mut self, ev: &Encoded, _stepped: &Stepped, st: &mut ShellState) {
        self.overlay(st);
        self.mark(st);
        self.kf_asks
            .encoded(ev.resync_asks, &self.tele, st.session_id);
        self.shed_total += u64::from(ev.shed);
        self.win_encode_us += ev.encode_us;
        self.win_encode_ops += 1;
        let (qp_sum, qp_max, qp_n) = ev.qp;
        self.win_qp.0 += qp_sum;
        self.win_qp.1 = self.win_qp.1.max(qp_max);
        self.win_qp.2 += qp_n;
        // FR-112 P2 — the software tier steps once per 30 encoded frames, on
        // windows that encoded something.
        self.pace_frames += 1;
        self.pace_us += ev.encode_us;
        self.pace_ops += 1;
        if self.pace_frames.is_multiple_of(PACE_EVERY_FRAMES) {
            if self.sw_tier && self.pace_ops > 0 {
                let avg_ms = (self.pace_us / self.pace_ops) as f64 / 1000.0;
                st.controller
                    .governor
                    .pace_software(avg_ms as f32, self.target_fps);
            }
            self.pace_us = 0;
            self.pace_ops = 0;
        }
    }

    /// The old pump counted a gate skip in `frames_skipped_backpressure`.
    fn on_gate_skip(&mut self, _ev: &GateSkip, _st: &mut ShellState) {
        self.gate_skips += 1;
    }

    fn on_dropped(&mut self, why: DropWhy, st: &mut ShellState) {
        if why == DropWhy::NotOpen {
            self.dc_unopen_drops += 1;
        }
        self.kf_asks.dropped(why, st.session_id);
    }

    fn on_tick(&mut self, st: &mut ShellState) {
        self.overlay(st);
        self.mark(st);
        self.kf_asks.scenes(&self.tele, st.session_id);
    }

    fn heartbeat(&mut self, w: &StageWindow, st: &mut ShellState) {
        let session_id = st.session_id;
        let t = &self.tele;
        let delta = |total: &AtomicU64, seen: &mut u64| {
            let now = total.load(Relaxed);
            let d = now.saturating_sub(*seen);
            *seen = now;
            d
        };
        let scene_changes = delta(&t.scene_changes, &mut self.seen.scene_changes);
        let scene_keyframes = delta(&t.scene_keyframes, &mut self.seen.scene_keyframes);
        let boosts = delta(&t.boosts, &mut self.seen.boosts);
        let boost_ends = delta(&t.boost_ends, &mut self.seen.boost_ends);
        let adopted = delta(&t.adopted, &mut self.seen.adopted);
        let watermark_sheds = {
            let now = self.sink.facts().watermark_sheds();
            let d = now.saturating_sub(self.seen.watermark_sheds);
            self.seen.watermark_sheds = now;
            d
        };
        let avg_encode_ms = (self.win_encode_us / self.win_encode_ops.max(1)) as f64 / 1000.0;
        let avg_qp = (self.win_qp.2 > 0).then(|| (self.win_qp.0 / self.win_qp.2) as u32);
        let max_qp = (self.win_qp.2 > 0).then_some(self.win_qp.1);
        self.win_encode_us = 0;
        self.win_encode_ops = 0;
        self.win_qp = (0, 0, 0);
        // P8 Phase 4 — shared / mixed-dial pipeline seconds.
        if st.pipeline.follower_count() > 0 {
            let own_target = *st
                .target_resolution
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mixed = st
                .pipeline
                .dials_mixed(st.priority.load(Relaxed), own_target);
            crate::session_telemetry::counters(session_id)
                .note_shared_window(WINDOW_EVERY.as_secs(), mixed);
        }
        // FR-132 P1d — libvpx has no GPU form: CPU, `no_gpu_cell`.
        let chroma = if st.cell_444 { "yuv444" } else { "yuv420" };
        if st.media_window.is_some()
            && crate::session_telemetry::counters(session_id).note_video(
                crate::session_telemetry::VideoForm {
                    encoder: crate::encode::cells::LIBVPX_VP9,
                    capture: st.capturer.backend(),
                    input_path: "cpu",
                    input_reason: "no_gpu_cell",
                    chroma,
                },
            )
        {
            let _ = self.stats_now.try_send(session_id);
        }
        let frames_sent = st.frames_sent.load(Relaxed);
        let bytes_written = st.bytes_written.load(Relaxed);
        let send_errors = self.send_errors.load(Relaxed);
        let (send_wait_avg_ms, send_wait_max_ms) = st.delivery.send_wait().take().ms();
        let constrained = st.constrained;
        let bitrate_cap = if constrained {
            st.controller.knobs.relay_max_bps
        } else {
            u32::MAX
        };
        // The old line's name and its counters as totals, with part 1's
        // `encode_stage = true`, so a pair reads both arms alike and takes the
        // arm from this field (`scripts/rc-pair.cjs`); the keepalive frames
        // are the window's, as on part 1's line.
        // The governor's fields are the old line's too, as on part 1's; the
        // age split takes no send wait there, so it takes none here.
        self.frames_captured += w.frames_captured;
        self.frames_empty += w.frames_empty;
        self.dims_swaps += u64::from(w.dims_swaps);
        let frames_encoded = st.frames_encoded;
        let avg_scale_ms = (w.phases.scale_us / w.scale_ops.max(1)) as f64 / 1000.0;
        let now = Instant::now();
        let g = &mut st.controller.governor;
        info!(
            %session_id,
            codec_label = CODEC_LABEL,
            target_fps = self.target_fps,
            cpu_used = t.cpu_used.load(Relaxed),
            max_q = t.max_q.load(Relaxed),
            frames_captured = self.frames_captured,
            frames_encoded,
            frames_empty = self.frames_empty,
            frames_keepalive = w.frames_keepalive,
            frames_sent,
            bytes_written,
            send_errors,
            dc_unopen_drops = self.dc_unopen_drops,
            // #5009 review m2: the old line's meanings, as session totals
            // (every gate skip with the sheds; the scene-change key frames),
            // and the stage's own figures beside them under names of their own.
            frames_skipped_backpressure = self.gate_skips + self.shed_total,
            frames_shed = self.shed_total,
            watermark_sheds,
            scene_changes,
            scene_change_keyframes = self.seen.scene_keyframes,
            scene_keyframes,
            motion_boosts = boosts,
            motion_boost_ends = boost_ends,
            adopted,
            dims_swaps = self.dims_swaps,
            dims_swaps_window = w.dims_swaps,
            settle_kf_suppressed = self.settle_kf_suppressed,
            avg_scale_ms,
            avg_encode_ms,
            send_wait_avg_ms,
            send_wait_max_ms,
            paced_fps = ?g.paced_software_fps(),
            target_bps = g.applied_bps(),
            target_moves = %g.take_moves(),
            avg_qp = ?avg_qp,
            max_qp = ?max_qp,
            viewer_age_ms = ?g.viewer_age().map(|(a, _)| a),
            viewer_age_floor_ms = ?g.viewer_age().map(|(_, f)| f),
            viewer_age_implausible = g.viewer_age_implausible(),
            age_split = ?g.viewer_age_split(None),
            pipe_state = ?g.pipe_state().map(|s| s.as_str()),
            pipe_states = ?g.pipe_state_counts(),
            evidence_rejected = ?g.evidence_rejected(),
            pipe_belief = ?g.belief_bps(now),
            pipe_belief_n = ?g.belief_counts(),
            pipe_gap_stalls = g.pipe_gap_stalls(),
            pipe_measured = ?g.measured_bps(now, constrained),
            readings_refuted = g.readings_refuted(),
            link_unoffered = g.link_unoffered(),
            slow_link_floor_bps = ?g.relieved_floor_bps(),
            prior_bps = ?g.prior_bps(),
            link_stats = ?g.link_stats(),
            shadow_target_bps = ?g.shadow_target_bps(),
            shadow_state = g.shadow_state(),
            shadow_measured_bps = ?g.shadow_measured_bps(),
            shadow_disagree_pct = ?g.shadow_disagree_pct(),
            shadow_pauses = g.shadow_pauses(), shadow_reason = g.shadow_reason(),
            viewer_freezes = ?crate::session_telemetry::heartbeat_freezes(session_id, st.media_window.is_some()), // #4958
            pump_stalls = w.stalled_passes,
            iter_ms_max = w.iter_us_max as f64 / 1000.0,
            open_ms_max = w.open_us_max as f64 / 1000.0,
            stage_events_lost = st.events_lost,
            capture_wait = self.pace_capture,
            encode_stage = true,
            "VP9-444 DC pump heartbeat (encode stage, 2s window)"
        );
        let pending = st.keyframe_requested.load(Relaxed);
        st.delivery.note_plan(crate::media_probe::session::Plan::of(
            constrained,
            bitrate_cap,
            false,
            pending,
            false,
        )); // FR-148 P3-3
        st.delivery
            .heartbeat(&st.pc, session_id, &mut st.controller.governor, None); // FR-148 P0
    }
}

/// The session on the stage, until the stage ends. `media_pump_vp9_444_dc`
/// returns when this does.
pub(super) async fn run(s: Session) {
    let Session {
        session_id,
        video_bytes_dc,
        keyframe_requested,
        target_resolution,
        lock_state_rx,
        quality_state,
        chroma_444,
        control_dc,
        pc,
        capture_native_dims,
        encoded_dims,
        viewer_report,
        priority,
        chunk_framing,
        stats_now,
        media_paths,
        media_window,
        delivery,
        lanes,
        pipeline,
        capturer,
        capture,
        constrained,
        target_fps,
        sw_tier,
        relay_idr_thrift,
        pump_started,
        pace_capture,
        rc_sessions,
    } = s;
    let pipeline = Arc::new(pipeline);
    // rc.166 — the send queue at the old pump's depths.
    let send_depth = if constrained {
        RELAY_SEND_DEPTH
    } else {
        DIRECT_SEND_DEPTH
    };
    let (send_tx, send_rx) = tokio::sync::mpsc::channel::<crate::media_sink::Item>(send_depth);
    // P8c — the old pump's governor: no ceiling learner (FR-35 is the FFmpeg
    // pump's), driven off the send channel's occupancy.
    let governor = crate::encode::governor::RateGovernor::new(
        target_fps,
        send_depth,
        crate::encode::governor::GovernorFlags::from_env(),
        0,
        None,
        Instant::now(),
    );
    let frames_sent = Arc::new(AtomicU64::new(0));
    let bytes_written = Arc::new(AtomicU64::new(0));
    let send_errors = Arc::new(AtomicU64::new(0));
    let inflight = Arc::new(AtomicUsize::new(0));
    let send_epoch = Arc::new(AtomicU64::new(0));
    let send_stall_us = Arc::new(AtomicU64::new(0));
    // The old pump had no opener grace: nothing to measure the opener by.
    let in_opener_grace = Arc::new(AtomicBool::new(false));
    // FR-135 R7 — the sink's task is the send task: the same lane and
    // framing, no mutex on the frame path.
    let sink = DcSink::start(
        &send_tx,
        send_rx,
        crate::media_sink::Parts {
            session_id,
            lane: lanes.lane(&video_bytes_dc, &pc, chunk_framing), // FR-148 P4b-3
            stash: video_bytes_dc.clone(),
            chunk_framing,
            frames_sent: Arc::clone(&frames_sent),
            bytes_written: Arc::clone(&bytes_written),
            send_errors: Arc::clone(&send_errors),
            inflight_bytes: Arc::clone(&inflight),
            send_epoch: Arc::clone(&send_epoch),
            send_wait: Arc::clone(delivery.send_wait()), // FR-148
            send_stall_us: Arc::clone(&send_stall_us),
            send_head_enqueued_us: Arc::new(AtomicU64::new(0)),
            head_wait_epoch: Instant::now(),
            opener_wait_us_max: Arc::new(AtomicU64::new(0)),
            opener_bytes: Arc::new(AtomicU64::new(0)),
            in_opener_grace: Arc::clone(&in_opener_grace),
            goodput: governor.goodput_sink(),
            budget_bytes: delivery.pump_count(), // FR-148 D46
        },
    );
    // The sink's facts keep the channel's sender; the session holds none.
    drop(send_tx);
    sink.set_watermark(if constrained {
        RELAY_WATERMARK
    } else {
        DIRECT_WATERMARK
    });
    let mut controller = SessionController::new(
        governor,
        PlanKnobs::for_session(&media_paths),
        constrained,
        relay_idr_thrift,
        // The old pump had no send-stall decrease (FR-74 is the FFmpeg pump's).
        None,
    );
    controller.grace = OpenerGrace::spent();
    // P5 — the followers, fanned out on a task of their own (I6), aborted
    // when the session ends (`FanOutTask`'s drop).
    let (fan_out, fan_task) = crate::media_share::FanOutSink::start(Arc::clone(&pipeline));
    let fan_task = super::encode_stage::FanOutTask(tokio::spawn(fan_task));
    let tele = Arc::new(VpxTelemetry::default());
    let overlay = Arc::new(AtomicBool::new(lock_state_rx.borrow().holds()));
    let stop = Arc::new(AtomicBool::new(false));
    let reader = capture.reader();
    let capture_backend = capturer.backend();
    let layering = lanes.layering();
    let hooks = Vp9Hooks {
        target_fps,
        sw_tier,
        soft_cap: crate::encode::sw_res_cap_long_edge(),
        quality_state,
        sink: sink.clone(),
        tele: Arc::clone(&tele),
        overlay: Arc::clone(&overlay),
        stats_now,
        send_errors,
        pace_capture,
        relay_idr_thrift,
        settle_kf: crate::encode::rate_profile::SettleKeyframeGate::from_env(),
        settle_kf_suppressed: 0,
        pace_frames: 0,
        pace_us: 0,
        pace_ops: 0,
        win_encode_us: 0,
        win_encode_ops: 0,
        win_qp: (0, 0, 0),
        shed_total: 0,
        gate_skips: 0,
        dims_swaps: 0,
        dc_unopen_drops: 0,
        frames_captured: 0,
        frames_empty: 0,
        seen: Seen::default(),
        lock_edge: LockEdge(*lock_state_rx.borrow()),
        kf_asks: KeyframeAsks::default(),
    };
    // A placeholder the first plan replaces before the stage starts (`prime`).
    let cell = Arc::new(PlanCell::new(Plan::placeholder()));
    // `after_exit`'s, past the shell's end.
    let (exit_dc, exit_pipeline) = (Arc::clone(&control_dc), Arc::clone(&pipeline));
    let mut st = ShellState::new(ShellParts {
        session_id,
        codec_label: CODEC_LABEL,
        controller,
        cell: Arc::clone(&cell),
        pc,
        control_dc,
        keyframe_requested,
        target_resolution,
        priority,
        viewer_report,
        lock_state_rx,
        capture_native_dims: Arc::clone(&capture_native_dims),
        pipeline,
        delivery,
        lanes,
        capturer,
        capture,
        media_window,
        constrained,
        target_fps,
        base_fps: target_fps,
        flip_tracker: crate::encode::rate_profile::FlipTracker::new(constrained),
        // The VP9-444 loop's rate does not follow the transport: a flip moves
        // its cap and its worst quality in place, never a reopen.
        rate_profile_rebuild: false,
        shared_split: crate::encode::shared_rate_split_enabled(),
        // The VP9-444 pump has no slow-link profile (FR-59 P5 is FFmpeg's).
        slow_link_cap: None,
        frames_sent,
        bytes_written,
        inflight: Arc::clone(&inflight),
        send_stall_us,
        in_opener_grace,
        pump_started,
        stop: Arc::clone(&stop),
        cell_444: chroma_444,
    });
    // The stage's first pass reads the controller's first plan, never the
    // placeholder (`ShellState::prime`).
    st.prime(&hooks);
    let (events_tx, events_rx) = tokio::sync::mpsc::channel(EVENT_DEPTH);
    // #5009 review m1: `lock_overlay`'s bench switch, read here, never first
    // on the pass.
    crate::lock_overlay::warm();
    let started = EncodeStage::spawn(Parts {
        session: session_id.to_hex()[18..].to_string(),
        cell,
        events: events_tx,
        // FR-167 D33 row 5 (R10b) — with `cell_table` on, the session's libvpx row.
        opener: VpxOpener::new(VpxSession::from_env(layering), tele).bound(
            crate::encode::cell_table::bound::rows(
                session_id,
                crate::encode::cell_table::Family::Libvpx,
            ),
        ),
        sink: DcSinkPort { sink, inflight },
        source: LockOverlay {
            inner: reader,
            holds: overlay,
            beneath: None,
        },
        followers: fan_out,
        stop: Arc::clone(&stop),
        native_dims: capture_native_dims,
        encoded_dims,
        send_epoch,
        // rc.97's resync and rc.217's fallback; the lock edge is the shell's.
        kf_gate: crate::encode::kf_policy::KeyframeGate::new(false),
        stall_watch: (
            crate::encode::pump_stall_watch_enabled(),
            Duration::from_millis(crate::encode::pump_stall_warn_ms()),
        ),
        capture_backend,
        // libvpx grants by its pts; the backend reads no gate.
        frame_share: false,
    });
    if started.is_none() {
        warn!(
            %session_id,
            codec_label = CODEC_LABEL,
            "FR-135 R8: the encode stage's thread did not start — ending the session's media"
        );
        crate::media_plan::encoder_fault(session_id, "the encode stage's thread did not start");
        return;
    }
    info!(
        %session_id,
        codec_label = CODEC_LABEL,
        target_fps,
        constrained,
        chroma444 = chroma_444,
        "FR-135 R8: the VP9-444 session runs on the encode stage"
    );
    // The stage leaves at its next pass once the shell sets its stop flag,
    // however the shell ends; its thread is not joined here.
    let why = super::encode_stage::run(st, hooks, events_rx).await;
    drop(fan_task);
    // FR-93 P6c — a capture stopped at the screen ends the session, as the old
    // pump's capture error did; a capture the stage could not reopen tells the
    // viewers why (the old pump reopened its own, without end).
    super::encode_stage::after_exit(&why, session_id, &exit_dc, &exit_pipeline, &rc_sessions).await;
}

/// FR-167 #5033 — what two clocks cost a staged capture (ignored: it measures).
#[cfg(test)]
mod two_clocks;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Frame, FrameData};

    /// A source that hands one frame, then nothing.
    struct One(Option<Frame>);

    impl FrameSource for One {
        fn take(&mut self, _deadline: Instant) -> Taken {
            match self.0.take() {
                Some(f) => Taken::Frame(f, None, Vec::new()),
                None => Taken::Empty,
            }
        }
        fn set_output_cap(&mut self, _cap: Option<(u32, u32)>) {}
        fn waiting(&self) -> bool {
            false
        }
        fn hold(&self) {}
        fn pace(&self, _paced: Option<u32>) {}
        fn due(&self, _due: Option<Instant>) {}
    }

    fn ones(w: u32, h: u32) -> Frame {
        let mut f = (*crate::lock_overlay::produce(w, h, 7, 0)).clone();
        f.data = FrameData::Cpu(vec![1u8; (w * h * 4) as usize]);
        f
    }

    /// #5004 AC2 — the switch's off arm: `encode_stage` is off by default, and
    /// a session whose capture stage cannot run (here: no `capture_stage`)
    /// gets its capture back and no stage, so `media_pump_vp9_444_dc` runs
    /// its own loop with the capture it opened.
    #[test]
    fn off_by_default_and_refused_without_the_capture_stage() {
        let paths = crate::media_paths::MediaPaths::default();
        assert!(!paths.is_new(crate::media_paths::MediaPath::EncodeStage));
        let session_id = ObjectId::new();
        let pipeline = crate::media_share::Pipeline::register(
            crate::media_share::PipelineKey::Vp9Dc { chroma_444: true },
            session_id,
        );
        let control_dc = Arc::new(tokio::sync::Mutex::new(None));
        let opened: Box<dyn ScreenCapture> = Box::new(crate::capture::NoopCapture::new());
        let backend = opened.backend();
        let opens = Opens::decide(&paths, true, session_id);
        assert_eq!(opens.staging, Staging::Off, "off: nothing more is read");
        let (back, stage) = capture_stage(
            opened,
            opens,
            30,
            session_id,
            &control_dc,
            &pipeline,
            &paths,
        );
        assert!(stage.is_none(), "no capture stage: the pump keeps its loop");
        assert_eq!(back.backend(), backend, "the capture it opened comes back");
    }

    /// The paths of a device whose canary names `capture_wait`,
    /// `capture_stage` and `dc_sink`, and `encode_stage`, `one_clock` and
    /// `high_refresh` as asked (`high_refresh` brings `one_clock`, FR-167
    /// D34).
    fn r12_paths(
        encode_stage: bool,
        one_clock: bool,
        high_refresh: bool,
    ) -> crate::media_paths::MediaPaths {
        use crate::media_paths::{MediaPath, parse, resolve};
        let mut canary = String::from("capture_wait,capture_stage,dc_sink");
        for (on, path) in [
            (encode_stage, "encode_stage"),
            (one_clock, "one_clock"),
            (high_refresh, "high_refresh"),
        ] {
            if on {
                canary.push(',');
                canary.push_str(path);
            }
        }
        let paths = resolve(&parse(None), &parse(Some(&canary)));
        assert_eq!(
            paths.is_new(MediaPath::EncodeStage),
            encode_stage,
            "{canary}"
        );
        assert_eq!(
            paths.is_new(MediaPath::OneClock),
            one_clock || high_refresh,
            "{canary}"
        );
        assert_eq!(
            paths.is_new(MediaPath::HighRefresh),
            high_refresh,
            "{canary}"
        );
        paths
    }

    /// FR-167 R12 for VP9-444 (#5033), red on master's semantics — the pump's
    /// three open kinds state `staged` from one decision, read before the
    /// first: its first open and its stage's reopen (`Opens::first`, which
    /// `capture_stage`'s opener opens by `Opens::restage`: its form cell
    /// below) and its own reopen, which runs only with no stage
    /// (`dc_open(<the hold read again>, false, ..)`, FR-167 D32). With
    /// `encode_stage` and `one_clock` on (named, or brought by `high_refresh`:
    /// FR-167 D34), an open the stage paces hands the pace to it
    /// (`Pacer::Stage`, no period, no bucket, no GDI bucket), and every open
    /// no stage paces keeps its backend's gate at 30 and 60, the only rates
    /// VP9-444 runs. With either off, all three opens are master's
    /// (`dc_open(paced, false, ..)`): the OFF arm is identical.
    #[test]
    fn each_open_states_staged_from_one_decision_read_before_the_first() {
        use crate::capture::gate::{Pacer, legacy_period, pull_gates};
        use crate::capture::pace::{Open, dc_open};
        let session = ObjectId::new();
        // A stage-less open keeps every backend's gate: WGC's, scrap's period
        // (no bucket at 60 or under), SYSTEM GDI's bucket (`!paced_by_stage`).
        let gated = |open: Open, what: &str| {
            assert!(!open.paced_by_stage, "{what}: GDI keeps its bucket");
            assert!(
                !Pacer::at_open(open.paced_by_stage).is_stage(),
                "{what}: WGC"
            );
            for fps in [30, 60] {
                let (period, bucket) = pull_gates(open.paced_by_stage, fps);
                assert_eq!(period, legacy_period(fps), "{what}: scrap at {fps}");
                assert!(bucket.is_none(), "{what}: no bucket at {fps}");
            }
        };
        for encode_stage in [false, true] {
            for (one_clock, high_refresh) in [(false, false), (true, false), (false, true)] {
                let paths = r12_paths(encode_stage, one_clock, high_refresh);
                for paced in [false, true] {
                    let case = format!(
                        "encode_stage {encode_stage}, one_clock {one_clock}, \
                         high_refresh {high_refresh}, paced {paced}"
                    );
                    let master = dc_open(paced, false, &paths, session);
                    // `decide` past the switch reads the environment's
                    // `bg_rebuild` knobs, so each decision it can reach is
                    // checked from `of` as well.
                    let decided = Opens::decide(&paths, paced, session);
                    let reachable: &[Staging] = if !encode_stage {
                        assert_eq!(decided.staging, Staging::Off, "{case}");
                        &[Staging::Off]
                    } else if !paced {
                        assert_eq!(
                            decided.staging,
                            Staging::Refused("no_capture_stage"),
                            "{case}: R4a holds it back (a Mac), so it never stages"
                        );
                        &[Staging::Refused("no_capture_stage")]
                    } else {
                        &[Staging::Refused("requires:bg_rebuild"), Staging::Staged]
                    };
                    assert!(reachable.contains(&decided.staging), "{case}");
                    for &staging in reachable {
                        let opens = Opens::of(staging, paced, &paths, session);
                        let case = format!("{case}, {staging:?}");
                        // The pump's own reopen is made on the hold it read
                        // again (FR-167 D32), stage-less (`master` for the
                        // same answer): its backend's gate for either answer.
                        for now in [false, true] {
                            let reopen = dc_open(now, false, &paths, session);
                            gated(reopen, &format!("{case}: the pump's reopen, held {}", !now));
                        }
                        // The stage's reopen reads the hold again, then opens
                        // the first open (FR-167 D32, `Opens::restage`).
                        assert_eq!(
                            opens.restage(&paths, session),
                            opens.first,
                            "{case}: the stage's reopen"
                        );
                        // FR-167 D34: the handover follows `one_clock`, named
                        // or brought by `high_refresh`.
                        let to_stage = staging == Staging::Staged && (one_clock || high_refresh);
                        assert_eq!(opens.first.paced_by_stage, to_stage, "{case}: the first");
                        if to_stage {
                            assert!(Pacer::at_open(true).is_stage(), "{case}");
                            for fps in [30, 60] {
                                let (period, bucket) = pull_gates(true, fps);
                                assert_eq!(period, Duration::ZERO, "{case}: no period at {fps}");
                                assert!(bucket.is_none(), "{case}: no bucket at {fps}");
                            }
                            assert_eq!(
                                Open {
                                    paced_by_stage: false,
                                    ..opens.first
                                },
                                master,
                                "{case}: only the pace moves"
                            );
                        } else {
                            assert_eq!(opens.first, master, "{case}: the OFF arm is master's");
                            gated(opens.first, &format!("{case}: the first"));
                        }
                    }
                }
            }
        }
    }

    /// #5033 — the opens as the pump and its stage run them, read as
    /// compiled: one decision before the first open, which the first open and
    /// the stage's opener open (the opener by `Opens::restage`, FR-167 D32),
    /// and the pump's own reopen on the hold it read again; no `dc_open` of
    /// the opener's own (`pace.rs`'s pump cell counts the pump's opens, and
    /// `each_vp9_444_open_from_one_decision_reads_the_walk` each one's read).
    #[test]
    fn the_stage_s_reopen_opens_the_first_open() {
        let here = include_str!("vp9_stage.rs").replace("\r\n", "\n");
        let code = |s: &str| s.split_whitespace().collect::<String>();
        // Built, so this cell's own text does not match it.
        let head = ["pub(super) fn ", "capture_stage("].concat();
        let f = &here[here.find(&head).expect("capture_stage")..];
        let f = code(&f[..f.find("\n}\n").expect("its end")]);
        for want in [
            "letrefused=matchdecided.staging{",
            "crate::capture::open_async(fps,crate::capture::DownscalePolicy::Never,decided.restage(&paths,session_id),",
        ] {
            assert_eq!(f.matches(want).count(), 1, "{want}");
        }
        assert_eq!(f.matches("open_async(").count(), 1);
        assert_eq!(f.matches("dc_open(").count(), 0);
        let peer = include_str!("../peer.rs").replace("\r\n", "\n");
        let pump = &peer[peer
            .find("\nasync fn media_pump_vp9_444_dc(")
            .expect("the VP9-444 pump")..];
        let pump = code(&pump[..pump.find("\n}\n").expect("the pump's end")]);
        let decide = pump
            .find("letopens=vp9_stage::Opens::decide(&media_paths,pace_capture,session_id);")
            .expect("one decision");
        let first = pump.find("capture::open_async(").expect("the first open");
        assert!(decide < first, "the decision comes before the first open");
        assert_eq!(
            pump.matches("ifopens.staging!=vp9_stage::Staging::Off{")
                .count(),
            1,
            "the switch reads the decision"
        );
        assert_eq!(
            pump.matches("vp9_stage::capture_stage(capturer,opens,")
                .count(),
            1
        );
    }

    /// FR-167 D32 with #5033 — the stage's reopen reads the capture hold again
    /// where a claim is read per capture (`zero_copy_shared`, `cross_adapter`:
    /// `pace::dc_restage`), and opens the first open whatever it reads: R4b
    /// runs no held session, so a reopen on the stage never gates otherwise
    /// than the first open, at either pace.
    #[test]
    fn the_stage_s_reopen_reads_the_hold_again_and_opens_the_first_open() {
        use crate::media_paths::{MediaPath, parse, resolve};
        let session = ObjectId::new();
        for claims in [
            "",
            ",zero_copy_shared",
            ",cross_adapter",
            ",zero_copy_shared,cross_adapter",
        ] {
            for high_refresh in ["", ",high_refresh"] {
                let canary = format!(
                    "capture_wait,capture_stage,dc_sink,encode_stage{high_refresh}{claims}"
                );
                let paths = resolve(&parse(None), &parse(Some(&canary)));
                for (path, name) in [
                    (MediaPath::ZeroCopyShared, "zero_copy_shared"),
                    (MediaPath::CrossAdapter, "cross_adapter"),
                ] {
                    assert_eq!(paths.is_new(path), claims.contains(name), "{canary}");
                }
                let opens = Opens::of(Staging::Staged, true, &paths, session);
                assert!(opens.first.paced, "{canary}: a staged capture opens paced");
                assert_eq!(opens.restage(&paths, session), opens.first, "{canary}");
            }
        }
    }

    /// The hub's R8 checklist — `encode_stage` is refused, with a reason the
    /// log names, without a capture stage, under `bg_rebuild=0` or
    /// `bg_rebuild_constrained=0` (the stage never rebuilds inline), and for a
    /// capture that is unavailable: the FFmpeg switch's words. The first three
    /// are read before the open (#5033, [`Staging`]), the last after it.
    #[test]
    fn refused_without_a_capture_stage_under_either_bg_rebuild_or_unavailable() {
        assert_eq!(refusal(true, true, true), None);
        assert_eq!(refusal(false, true, true), Some("no_capture_stage"));
        for (bg, bg_constrained) in [(false, true), (true, false), (false, false)] {
            assert_eq!(
                refusal(true, bg, bg_constrained),
                Some("requires:bg_rebuild"),
                "bg_rebuild={bg} bg_rebuild_constrained={bg_constrained}"
            );
            assert_eq!(
                Staging::of(true, bg, bg_constrained),
                Staging::Refused("requires:bg_rebuild")
            );
        }
        assert_eq!(Staging::of(true, true, true), Staging::Staged);

        let session_id = ObjectId::new();
        let pipeline = crate::media_share::Pipeline::register(
            crate::media_share::PipelineKey::Vp9Dc { chroma_444: true },
            session_id,
        );
        let control_dc = Arc::new(tokio::sync::Mutex::new(None));
        let paths = crate::media_paths::MediaPaths::default();
        let opens = Opens::of(Staging::Staged, true, &paths, session_id);
        let opened: Box<dyn ScreenCapture> = Box::new(crate::capture::NoopCapture::unavailable(
            crate::capture::CaptureUnavailable::new(
                crate::capture::CaptureUnavailableCode::NoDisplay,
                "a cell's",
            ),
        ));
        let (back, stage) = capture_stage(
            opened,
            opens,
            30,
            session_id,
            &control_dc,
            &pipeline,
            &paths,
        );
        assert!(
            stage.is_none(),
            "{CAPTURE_UNAVAILABLE}: the pump keeps its loop"
        );
        assert!(back.unavailable().is_some(), "with the capture it opened");
    }

    /// #5008 review P2-9 — a session its keys put on `encode_stage` that the
    /// stage does not run (here R4a holds the host back, so no capture stage)
    /// says so in its `rc:media-plan`: `encode_stage` leaves `new` and
    /// `encode_stage:no_capture_stage` joins `refused`, the words FFmpeg's
    /// switch uses. Before it, the refused arm only logged, and the plan named
    /// a stage the session never ran.
    #[tokio::test]
    async fn a_refused_session_takes_encode_stage_out_of_its_plan() {
        use crate::media_paths::{MediaPath, parse, resolve};
        let paths = resolve(
            &parse(None),
            &parse(Some("capture_wait,capture_stage,dc_sink,encode_stage")),
        );
        assert!(paths.is_new(MediaPath::EncodeStage), "this build has it");
        let session_id = ObjectId::new();
        let end = tokio_util::sync::CancellationToken::new();
        let control_dc = Arc::new(tokio::sync::Mutex::new(None));
        crate::media_plan::start(
            session_id,
            Some("data-channel-vp9-444"),
            "vp9",
            control_dc.clone(),
            end.clone(),
            &paths,
        );
        let plan = crate::media_plan::m6_probe::read(session_id).expect("a plan");
        assert!(plan.new.contains(&"encode_stage"), "{:?}", plan.new);

        let pipeline = crate::media_share::Pipeline::register(
            crate::media_share::PipelineKey::Vp9Dc { chroma_444: true },
            session_id,
        );
        let opened: Box<dyn ScreenCapture> = Box::new(crate::capture::NoopCapture::new());
        // R4a holds the host back (`pace_capture` false): refused before the
        // open (#5033), and said at `capture_stage`, as before.
        let opens = Opens::decide(&paths, false, session_id);
        assert_eq!(opens.staging, Staging::Refused("no_capture_stage"));
        let (_back, stage) = capture_stage(
            opened,
            opens,
            30,
            session_id,
            &control_dc,
            &pipeline,
            &paths,
        );
        assert!(stage.is_none(), "no capture stage: the pump keeps its loop");

        let plan = crate::media_plan::m6_probe::take(session_id).expect("a plan");
        assert!(!plan.new.contains(&"encode_stage"), "{:?}", plan.new);
        assert!(plan.new.contains(&"dc_sink"), "only encode_stage leaves");
        assert_eq!(plan.refused, ["encode_stage:no_capture_stage"]);
        end.cancel();
    }

    /// #5004 (H9) — the lock overlay as the stage's source: the overlay at
    /// the frame's dims while the lock holds, the frame itself otherwise.
    #[test]
    fn the_lock_overlay_replaces_the_frame_only_while_the_lock_holds() {
        let holds = Arc::new(AtomicBool::new(false));
        let mut src = LockOverlay {
            inner: One(Some(ones(64, 48))),
            holds: Arc::clone(&holds),
            beneath: None,
        };
        let Taken::Frame(f, ..) = src.take(Instant::now()) else {
            panic!("a frame");
        };
        assert!(matches!(&f.data, FrameData::Cpu(v) if v.iter().all(|b| *b == 1)));

        holds.store(true, Relaxed);
        let mut src = LockOverlay {
            inner: One(Some(ones(64, 48))),
            holds,
            beneath: None,
        };
        let Taken::Frame(f, ..) = src.take(Instant::now()) else {
            panic!("a frame");
        };
        assert_eq!((f.width, f.height), (64, 48));
        assert!(matches!(&f.data, FrameData::Cpu(v) if !v.iter().all(|b| *b == 1)));
        assert!(matches!(src.take(Instant::now()), Taken::Empty));
    }

    /// The desktop (every byte 1, [`ones`]), as against the overlay.
    fn desktop(f: &Frame) -> bool {
        matches!(&f.data, FrameData::Cpu(v) if v.iter().all(|b| *b == 1))
    }

    /// #5009 review M1 — the source decides the keepalive as it decides a
    /// take: the overlay on a lock with no new frame, the same overlay while
    /// the lock holds, and the capture under it again on an unlock.
    #[test]
    fn the_lock_overlay_decides_the_keepalive_too() {
        let holds = Arc::new(AtomicBool::new(false));
        let mut src = LockOverlay {
            inner: One(None),
            holds: Arc::clone(&holds),
            beneath: None,
        };
        let shown = Arc::new(ones(64, 48));
        let same = src.keepalive(Arc::clone(&shown));
        assert!(
            Arc::ptr_eq(&same, &shown),
            "unlocked: the kept frame as it is"
        );

        holds.store(true, Relaxed);
        let locked = src.keepalive(Arc::clone(&shown));
        assert_eq!((locked.width, locked.height), (64, 48));
        assert!(!desktop(&locked), "a lock with no new frame: the overlay");
        let again = src.keepalive(Arc::clone(&locked));
        assert!(
            Arc::ptr_eq(&again, &locked),
            "still locked: the same overlay"
        );

        holds.store(false, Relaxed);
        let back = src.keepalive(again);
        assert!(
            Arc::ptr_eq(&back, &shown),
            "an unlock: the capture under it"
        );
        let after = src.keepalive(Arc::clone(&back));
        assert!(Arc::ptr_eq(&after, &shown));
    }

    /// One frame, then a still screen: every later take waits out its
    /// deadline (5 ms at most) and hands nothing.
    struct Still(Option<Frame>);

    impl FrameSource for Still {
        fn take(&mut self, deadline: Instant) -> Taken {
            match self.0.take() {
                Some(f) => Taken::Frame(f, Some(Instant::now()), Vec::new()),
                None => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(left.min(Duration::from_millis(5)));
                    Taken::Empty
                }
            }
        }
        fn set_output_cap(&mut self, _cap: Option<(u32, u32)>) {}
        fn waiting(&self) -> bool {
            false
        }
        fn hold(&self) {}
        fn pace(&self, _paced: Option<u32>) {}
        fn due(&self, _due: Option<Instant>) {}
    }

    /// What each encode was handed: the desktop (`true`) or the overlay.
    type Coded = Arc<std::sync::Mutex<Vec<bool>>>;

    /// A backend that codes nothing and records what it was handed.
    struct Recorder {
        dims: (u32, u32),
        coded: Coded,
    }

    impl crate::encode::stage::StageBackend for Recorder {
        type Replacement = ();
        type Spec = ();
        const HARDWARE: bool = false;

        fn encode(
            &mut self,
            frame: &Frame,
            force_idr: bool,
            _: Option<crate::encode::charge::Gate>,
        ) -> anyhow::Result<Vec<crate::encode::EncodedPacket>> {
            let mut coded = self.coded.lock().unwrap();
            let key = force_idr || coded.is_empty();
            coded.push(desktop(frame));
            Ok(vec![crate::encode::EncodedPacket {
                data: vec![0xAB; 64],
                is_keyframe: key,
                duration_us: 33_333,
                qp: None,
                discardable: false,
            }])
        }
        fn apply_rate(&mut self, _: u32) -> crate::encode::stage::RateApplied {
            crate::encode::stage::RateApplied::InPlace
        }
        fn spec_for(&self, _: u32, _: u32, _: u32, _: u32) -> Option<()> {
            None
        }
        fn build(_: ()) -> anyhow::Result<()> {
            Ok(())
        }
        fn replacement_shape(_: &()) -> ((u32, u32), u32) {
            ((0, 0), 0)
        }
        fn adopt(&mut self, _: ()) -> bool {
            false
        }
        fn facts(&self) -> crate::encode::stage::BackendFacts {
            crate::encode::stage::BackendFacts {
                name: "recorder",
                hw: false,
                chroma444: false,
                rate_move: crate::encode::stage::RateMoveCost::InPlace { idr: false },
                maxrate_bps: 2_000_000,
                fresh: self.coded.lock().unwrap().is_empty(),
                dims: self.dims,
                fps: 30,
            }
        }
        fn stats(&mut self) -> crate::encode::stage::BackendStats {
            crate::encode::stage::BackendStats::default()
        }
    }

    struct RecorderOpener(Coded);

    impl crate::encode::stage::StageOpener for RecorderOpener {
        type Backend = Recorder;
        fn open(
            &mut self,
            at: &crate::encode::stage::OpenAt,
            _: &Frame,
        ) -> Result<(Recorder, crate::media_plan::OpenTrail), crate::encode::stage::OpenFault>
        {
            Ok((
                Recorder {
                    dims: at.dims,
                    coded: Arc::clone(&self.0),
                },
                crate::media_plan::OpenTrail::default(),
            ))
        }
    }

    /// The stage on its thread over the lock overlay and a still screen, the
    /// lock at `locked`: once three frames are coded the lock flips, as the
    /// shell's store would. Hands back what was coded before the flip and the
    /// three after the first one past it (that one may have been taken before
    /// the store). Every frame after the first is the stage's keepalive.
    fn a_still_screen_across_a_lock_flip(locked: bool) -> (Vec<bool>, Vec<bool>) {
        use crate::encode::stage_vp9_cells::{Harness, plan};
        let holds = Arc::new(AtomicBool::new(locked));
        let coded = Coded::default();
        let mut h = Harness::start(
            RecorderOpener(Arc::clone(&coded)),
            LockOverlay {
                inner: Still(Some(ones(320, 180))),
                holds: Arc::clone(&holds),
                beneath: None,
            },
            plan((320, 180), 1),
        );
        let until = Instant::now() + Duration::from_secs(10);
        let mut flipped_at = None;
        while Instant::now() < until {
            let n = coded.lock().unwrap().len();
            if flipped_at.is_none() && n >= 3 {
                holds.store(!locked, Relaxed);
                flipped_at = Some(n);
            }
            if flipped_at.is_some_and(|f| n >= f + 4) {
                break;
            }
            if let Some(ev) = h.next(Duration::from_millis(20)) {
                let _ = h.drive(ev, 2_000_000);
            }
        }
        h.finish();
        let coded = coded.lock().unwrap().clone();
        let f = flipped_at.expect("three frames coded before the flip");
        assert!(coded.len() >= f + 4, "the keepalive stopped: {coded:?}");
        (coded[..f].to_vec(), coded[f + 1..f + 4].to_vec())
    }

    /// #5009 review M1, the lock's edge — the host locks and the capture hands
    /// no frame after it (a still screen; a user-context capture that cannot
    /// see Winlogon and answers empty). The stage's keepalive is the overlay,
    /// as the old pump's was, never the pre-lock desktop again.
    #[test]
    fn a_lock_with_no_new_frame_shows_the_overlay_at_the_keepalive() {
        let (before, after) = a_still_screen_across_a_lock_flip(false);
        assert!(
            before.iter().all(|d| *d),
            "unlocked: the desktop {before:?}"
        );
        assert!(
            after.iter().all(|d| !*d),
            "locked with no new frame: the overlay {after:?}"
        );
    }

    /// #5009 review M1, the unlock's edge — the host unlocks onto a still
    /// screen after the overlay was coded: the stage's keepalive is the desktop
    /// the overlay stood in for, never the overlay again.
    #[test]
    fn an_unlock_onto_a_still_screen_shows_the_desktop_at_the_keepalive() {
        let (before, after) = a_still_screen_across_a_lock_flip(true);
        assert!(before.iter().all(|d| !*d), "locked: the overlay {before:?}");
        assert!(
            after.iter().all(|d| *d),
            "unlocked onto a still screen: the desktop {after:?}"
        );
    }

    /// #5004 — the old pump's law, not FFmpeg's: the libvpx pump never stepped
    /// the governor's encode pressure (rc.186, `governor.heartbeat`; libvpx
    /// has its own levers), and its 30-frame block stepped only the software
    /// pace and FR-148's `note_plan` and `heartbeat`. `Vp9Hooks` calls the
    /// same and no more, so the stage adds no encode-pressure step to VP9.
    #[test]
    fn vp9_takes_no_encode_pressure_step_on_either_arm() {
        let peer = include_str!("../peer.rs").replace("\r\n", "\n");
        let head = "async fn media_pump_vp9_444_dc(";
        assert_eq!(peer.matches(head).count(), 1, "one {head:?} in peer.rs");
        let rest = &peer[peer.find(head).unwrap()..];
        let old = &rest[..rest.find("\n}\n").expect("the pump's end")];
        let here = include_str!("vp9_stage.rs").replace("\r\n", "\n");
        // Built, so this cell's own text does not match it.
        let head = ["impl ShellHooks for ", "Vp9Hooks {"].concat();
        assert_eq!(here.matches(&head).count(), 1, "one {head:?}");
        let rest = &here[here.find(&head).unwrap()..];
        let hooks = &rest[..rest.find("\n}\n").expect("the impl's end")];
        for (arm, body) in [("the old pump", old), ("Vp9Hooks", hooks)] {
            assert!(
                !body.contains("governor.heartbeat("),
                "{arm}: no encode pressure"
            );
            assert!(body.contains(".pace_software("), "{arm}: the software pace");
            assert!(body.contains(".note_plan("), "{arm}: FR-148 P3-3");
            assert!(body.contains(".heartbeat(&"), "{arm}: FR-148 P0");
        }
    }

    /// #4958 — both arms' heartbeats print the viewer's freeze count, as the
    /// FFmpeg pump's two do, so a read of a VP9 session is held to the same
    /// bar. Neither line has a format test, so this reads each line's fields
    /// as compiled, and the FFmpeg pump's name for the count.
    #[test]
    fn the_heartbeat_prints_the_viewer_s_freezes_on_either_arm() {
        let peer = include_str!("../peer.rs").replace("\r\n", "\n");
        let here = include_str!("vp9_stage.rs").replace("\r\n", "\n");
        let ffmpeg = include_str!("encode_stage_ffmpeg.rs").replace("\r\n", "\n");
        // Built, so this cell's own text does not match them.
        let line = |pump: &str, rest: &str| format!("\"{pump} DC pump heartbeat ({rest}\"");
        let missing: Vec<&str> = [
            ("the FFmpeg loop", &peer, line("FFmpeg", "≈2s window)")),
            ("the FFmpeg stage", &ffmpeg, line("FFmpeg", "≈2s window)")),
            ("the VP9 loop", &peer, line("VP9-444", "≈1s window)")),
            (
                "the VP9 stage",
                &here,
                line("VP9-444", "encode stage, 2s window)"),
            ),
        ]
        .into_iter()
        .filter(|(arm, src, line)| {
            assert_eq!(src.matches(line.as_str()).count(), 1, "{arm}: {line}");
            let end = src.find(line.as_str()).unwrap();
            let start = src[..end].rfind("info!(").expect("the line's info!");
            src[start..end].matches("viewer_freezes = ?").count() != 1
        })
        .map(|(arm, ..)| arm)
        .collect();
        assert!(missing.is_empty(), "no viewer_freezes on: {missing:?}");
    }

    /// CPY-16 (#5011's review, point 2): the lock edge's key frame counts in
    /// the session's telemetry once an edge, as the old pump's `gate` counted
    /// it, and the overlay's answer is `holds`.
    #[test]
    fn a_lock_edge_counts_its_key_frame_once() {
        use crate::lock_state::{LockState, Observed};
        let id = ObjectId::new();
        let asked = || {
            crate::session_telemetry::counters(id)
                .keyframe_requests
                .load(Relaxed)
        };
        let unlocked = Observed::user_desktop(LockState::Unlocked);
        let locked = Observed::user_desktop(LockState::Locked);
        let mut edge = LockEdge(unlocked);
        assert!(!edge.read(unlocked, id), "no lock, no overlay");
        assert_eq!(asked(), 0, "no edge, no count");
        assert!(edge.read(locked, id), "the lock holds");
        assert_eq!(asked(), 1, "the lock's edge");
        assert!(edge.read(locked, id));
        assert_eq!(asked(), 1, "a held lock is not an edge");
        assert!(!edge.read(unlocked, id), "the unlock");
        assert_eq!(asked(), 2, "the unlock's edge");
        crate::session_telemetry::forget(id);
    }

    /// A screen of one grey, a frame every 15 ms, until `noise` is set: the
    /// next frame is noise (a scene change), and the grey comes back after it.
    struct Scene {
        dims: (u32, u32),
        noise: Arc<AtomicBool>,
        t: u64,
    }

    impl FrameSource for Scene {
        fn take(&mut self, _deadline: Instant) -> Taken {
            std::thread::sleep(Duration::from_millis(15));
            self.t += 33_333;
            let (w, h) = self.dims;
            let mut px = vec![0x80u8; (w * h * 4) as usize];
            if self.noise.swap(false, Relaxed) {
                let mut x = 0x9E37_79B9_7F4A_7C15u64;
                for p in px.chunks_exact_mut(4) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    p[..3].copy_from_slice(&x.to_le_bytes()[..3]);
                }
            }
            let mut f = crate::encode::stage_vp9_cells::frame(w, h, self.t);
            f.data = FrameData::Cpu(px);
            Taken::Frame(f, Some(Instant::now()), Vec::new())
        }
        fn set_output_cap(&mut self, _cap: Option<(u32, u32)>) {}
        fn waiting(&self) -> bool {
            false
        }
        fn hold(&self) {}
        fn pace(&self, _paced: Option<u32>) {}
        fn due(&self, _due: Option<Instant>) {}
    }

    /// #5031 (#5009's review, pass 2, N1) — on the stage, the session's
    /// `keyframe_requests` counts what the old VP9-444 pump counted
    /// (`layering::on_shed` at each of its shed arms, and the scene change's
    /// `note_keyframe` under rc.234's opt-in), so a pair reads `idr_count`
    /// against it alike on both arms.
    ///
    /// Driven through the stage on libvpx:
    /// - frames dropped while the channel is not open yet;
    /// - a referenced frame shed on a full send queue;
    /// - a scene change (a frame of noise on a grey screen) with `scene_kf` on.
    ///
    /// Each event goes to [`KeyframeAsks`] as `Vp9Hooks` hands it on
    /// (`on_dropped`, `on_encoded`, and `on_tick` at the end), and the count is
    /// the old pump's arithmetic: one per unopened drop and per referenced
    /// shed (every frame is referenced off FR-148's layering), one per scene
    /// key frame. Red with `KeyframeAsks`' three bodies emptied, which is
    /// master's count: 0.
    #[test]
    fn a_shed_and_a_scene_change_count_their_key_frames_as_the_old_pump_did() {
        use crate::encode::stage::StageEvent;
        use crate::encode::stage_vp9_cells::{Harness, plan};
        const DIMS: (u32, u32) = (960, 540);
        let id = ObjectId::new();
        let tele = Arc::new(VpxTelemetry::default());
        let noise = Arc::new(AtomicBool::new(false));
        let session = VpxSession {
            layering: crate::encode::layering::Layering::default(),
            base_cpu_used: 6,
            // A low worst quality, so the frame of noise codes far past the
            // detector's 150 KB floor.
            direct_max_q: 4,
            scene_kf: true,
        };
        let mut h = Harness::start(
            VpxOpener::new(session, Arc::clone(&tele)),
            Scene {
                dims: DIMS,
                noise: Arc::clone(&noise),
                t: 0,
            },
            plan(DIMS, 1),
        );
        h.sink.not_open.store(true, Relaxed);
        let mut asks = KeyframeAsks::default();
        let (mut unopened, mut shed, mut resyncs) = (0u64, 0u64, 0u64);
        // Handed frames since the last step, and the step: 0 the channel
        // opens, 1 a shed, 2 the key frame after it, 3 the scene change, 4 its
        // key frame.
        let (mut handed, mut step) = (0u32, 0u8);
        let until = Instant::now() + Duration::from_secs(60);
        while step < 5 && Instant::now() < until {
            let Some(ev) = h.next(Duration::from_millis(500)) else {
                continue;
            };
            match h.drive(ev, 2_000_000) {
                Some(StageEvent::Dropped { why, .. }) => {
                    asks.dropped(why, id);
                    if why == DropWhy::NotOpen {
                        unopened += 1;
                        if unopened == 3 {
                            h.sink.not_open.store(false, Relaxed);
                        }
                    }
                }
                Some(StageEvent::Encoded(e)) => {
                    asks.encoded(e.resync_asks, &tele, id);
                    shed += u64::from(e.shed);
                    resyncs += u64::from(e.resync_asks);
                    if e.handed > 0 {
                        handed += 1;
                    }
                    match step {
                        0 if unopened >= 3 && handed >= 3 => {
                            h.sink.full.store(true, Relaxed);
                            step = 1;
                        }
                        1 if e.shed > 0 => {
                            h.sink.full.store(false, Relaxed);
                            step = 2;
                        }
                        2 if e.key_handed => {
                            handed = 0;
                            step = 3;
                        }
                        // Two deltas after the key frame, so the detector has
                        // an average to measure the noise by.
                        3 if handed == 2 => noise.store(true, Relaxed),
                        3 if tele.scene_keyframes.load(Relaxed) > 0 => step = 4,
                        4 if e.key_handed => step = 5,
                        _ => {}
                    }
                }
                Some(StageEvent::Fault { what, .. }) => panic!("a fault: {what:?}"),
                Some(StageEvent::Exited { why }) => panic!("the stage ended: {why:?}"),
                _ => {}
            }
        }
        h.finish();
        // The shell's tick after the last event.
        asks.scenes(&tele, id);
        assert_eq!(step, 5, "the run stopped at step {step}");
        assert!(unopened >= 3, "{unopened} frames dropped before the open");
        assert!(shed > 0, "the full queue shed nothing");
        assert_eq!(
            resyncs, shed,
            "each referenced shed asks one key frame, as `layering::on_shed` counted it"
        );
        assert_eq!(
            tele.scene_keyframes.load(Relaxed),
            1,
            "one scene change, its key frame asked"
        );
        let counted = crate::session_telemetry::counters(id)
            .keyframe_requests
            .load(Relaxed);
        eprintln!(
            "keyframe_requests {counted}: {unopened} unopened drops, {shed} sheds, {} scene key frame",
            tele.scene_keyframes.load(Relaxed)
        );
        assert_eq!(
            u64::from(counted),
            unopened + shed + 1,
            "keyframe_requests: {unopened} unopened drops, {shed} sheds, 1 scene key frame"
        );
        crate::session_telemetry::forget(id);
    }

    /// #5031 — the hooks hand each event that carries an ask to
    /// [`KeyframeAsks`]: an encoded frame's asks, a drop's, and the scene
    /// changes' at each tick too, so one whose frame's event was lost still
    /// counts. Red on master, whose hooks count neither.
    #[test]
    fn vp9s_hooks_count_the_stages_own_key_frame_asks() {
        let here = include_str!("vp9_stage.rs").replace("\r\n", "\n");
        // Built, so this cell's own text does not match it.
        let head = ["impl ShellHooks for ", "Vp9Hooks {"].concat();
        let hooks = &here[here.find(&head).expect("Vp9Hooks' impl")..];
        let hooks = &hooks[..hooks.find("\n}\n").expect("the impl's end")];
        // A method's body with its whitespace taken out: rustfmt may wrap a call.
        let body = |f: &str| {
            let at = hooks.find(f).unwrap_or_else(|| panic!("{f}"));
            let rest = &hooks[at..];
            let body = &rest[..rest.find("\n    }\n").expect("its end")];
            body.split_whitespace().collect::<String>()
        };
        for (hook, call) in [
            (
                "fn on_encoded(",
                "self.kf_asks.encoded(ev.resync_asks, &self.tele, st.session_id);",
            ),
            (
                "fn on_dropped(",
                "self.kf_asks.dropped(why, st.session_id);",
            ),
            (
                "fn on_tick(",
                "self.kf_asks.scenes(&self.tele, st.session_id);",
            ),
        ] {
            let call: String = call.split_whitespace().collect();
            assert!(body(hook).contains(&call), "{hook} … {call}");
        }
    }

    /// FR-167 D28 — VP9's own code on the stage's pass (its frame source and
    /// its backend) takes no lock, awaits nothing and writes no line; the
    /// idle limit's screen leg is the stage's (`EncodeStage::offer_screen`,
    /// every codec's) and is noted by the shell, never here. The encoder's
    /// own lines below the backend (a failed control, the worst-quality cap at
    /// a flip) are libvpx's, as an FFmpeg open's are FFmpeg's.
    #[test]
    fn vp9s_code_on_the_pass_takes_no_lock_and_writes_no_line() {
        fn block<'a>(src: &'a str, head: &str) -> &'a str {
            assert_eq!(src.matches(head).count(), 1, "one {head:?}");
            let rest = &src[src.find(head).unwrap()..];
            &rest[..rest.find("\n}\n").expect("the block's end")]
        }
        let here = include_str!("vp9_stage.rs").replace("\r\n", "\n");
        let backend = include_str!("../encode/stage_vp9.rs").replace("\r\n", "\n");
        // #5009 review m1 (CPY-16): `LockOverlay` runs `lock_overlay::over`
        // and `produce_with` on the pass. The padlock's painter is pixels;
        // its name holds `lock(&`, so it is renamed before the scan.
        let overlay = include_str!("../lock_overlay.rs")
            .replace("\r\n", "\n")
            .replace(["paint_pad", "lock("].concat().as_str(), "paint_shape(");
        // Built, so this cell's own text does not match them.
        let blocks = [
            (
                &here,
                ["impl<F: FrameSource> FrameSource for ", "LockOverlay<F> {"].concat(),
            ),
            (
                &backend,
                ["impl StageBackend for ", "VpxBackend {"].concat(),
            ),
            (&backend, ["impl ", "Motion {"].concat()),
            (&overlay, ["pub fn ", "over("].concat()),
            (&overlay, ["fn ", "produce_with("].concat()),
        ];
        let banned = [
            ".lock()",
            "lock(&",
            "Mutex",
            "RwLock",
            ".await",
            "tracing::",
            "info!(",
            "warn!(",
            "debug!(",
            "note_frame(",
            "note_sample(",
            "blocking_send",
            "std::env",
            "node_env(",
        ];
        for (src, head) in blocks {
            let body = block(src, &head);
            for word in banned {
                assert!(!body.contains(word), "`{word}` in {head:?}: D28");
            }
        }
        // `produce`'s bench switch is a `OnceLock` whose first read takes the
        // environment and may write a line: `run` reads it before the stage's
        // thread starts.
        let warm = here.find(["lock_overlay::", "warm();"].concat().as_str());
        let spawn = here.find(["EncodeStage::", "spawn(Parts {"].concat().as_str());
        assert!(
            matches!((warm, spawn), (Some(w), Some(s)) if w < s),
            "#5009 review m1: lock_overlay::warm before the stage's spawn"
        );
        // FR-112 P1 — one ask, the stage thread's (`EncodeStage::spawn`, by
        // `VpxBackend`'s `HARDWARE`): libvpx's opener asks none of its own.
        assert!(
            !backend.contains("clock::ask_"),
            "FR-112 P1: the stage's thread asks, the opener does not"
        );
    }
}
