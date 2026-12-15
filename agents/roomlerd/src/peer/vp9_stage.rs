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
//! | the lock overlay substituted after the resample | [`LockOverlay`], a `FrameSource` around R4b's reader |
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
    DcSinkPort, DropWhy, EVENT_DEPTH, EncodeStage, Encoded, FrameSource, Parts, StageWindow, Taken,
    WINDOW_EVERY,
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

/// Why `encode_stage` is refused for this session, in the words of the FFmpeg
/// pump's switch: no capture stage (R4a holds the host back: a Mac, GPU frames
/// that do not land), `bg_rebuild=0` or `bg_rebuild_constrained=0` (the stage
/// never rebuilds inline, so a device that turned either off keeps the loop),
/// or a capture that is unavailable. Pure, so a cell reads it without the
/// environment.
fn refusal(
    capture_stage: bool,
    bg_rebuild: bool,
    bg_rebuild_constrained: bool,
    unavailable: bool,
) -> Option<&'static str> {
    if !capture_stage {
        Some("encode_stage:no_capture_stage")
    } else if !bg_rebuild || !bg_rebuild_constrained {
        Some("encode_stage:requires:bg_rebuild")
    } else if unavailable {
        Some("encode_stage:capture_unavailable")
    } else {
        None
    }
}

/// R4b's stage for this session's capture, which `encode_stage` stands on.
/// The capture comes back with `None` where the stage cannot run, and the pump
/// keeps its own loop: a reason of [`refusal`]'s, or a stage thread that did
/// not start.
pub(super) fn capture_stage(
    capturer: Box<dyn ScreenCapture>,
    pace_capture: bool,
    target_fps: u32,
    session_id: ObjectId,
    control_dc: &Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pipeline: &crate::media_share::Pipeline,
    media_paths: &crate::media_paths::MediaPaths,
) -> (Box<dyn ScreenCapture>, Option<crate::capture::stage::Stage>) {
    let refused = refusal(
        crate::capture::stage::dc_capture_stage(media_paths, pace_capture),
        crate::encode::bg_rebuild_enabled(),
        crate::encode::bg_rebuild_constrained_enabled(),
        capturer.unavailable().is_some(),
    );
    if let Some(why) = refused {
        info!(
            %session_id,
            codec_label = CODEC_LABEL,
            why,
            "FR-135 R8: encode_stage refused for this session — the VP9-444 pump keeps its own loop"
        );
        return (capturer, None);
    }
    let (opens, cdc, paths) = (pipeline.opens(), control_dc.clone(), media_paths.clone());
    let (capturer, stage) = crate::capture::stage::start(
        capturer,
        target_fps,
        &session_id.to_hex()[18..],
        Box::new(move |fps| {
            Box::pin(crate::capture::open_async(
                fps,
                crate::capture::DownscalePolicy::Never,
                crate::capture::pace::dc_open(pace_capture, &paths, session_id),
                super::shared_media_waiting_hook(session_id, cdc.clone(), &opens),
            ))
        }),
        Box::new(move |from, to, why| crate::media_plan::capture_rung(session_id, from, to, why)),
    );
    if stage.is_none() {
        info!(
            %session_id,
            codec_label = CODEC_LABEL,
            why = "encode_stage:capture_stage_not_started",
            "FR-135 R8: encode_stage refused for this session — the VP9-444 pump keeps its own loop"
        );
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
struct LockOverlay<F> {
    inner: F,
    holds: Arc<AtomicBool>,
    idle: IdleLeg,
}

/// FR-101 P4b-2's screen leg, off the pass (FR-167 D28). The old pump called
/// `session_idle::note_frame` on each real capture, which takes the screen's
/// lock and can write a line. Here the pass takes the sample at most once a
/// second while an idle limit runs (`session_idle::sample`: the grid's reads,
/// no lock) and hands it over with a `try_send`, as R7's sink takes a frame;
/// the shell notes it at its next tick (`Vp9Hooks::on_tick`,
/// `session_idle::note_sample`), at most 50 ms later.
struct IdleLeg {
    tx: tokio::sync::mpsc::Sender<crate::session_idle::Sample>,
    due: Option<Instant>,
}

impl IdleLeg {
    /// One real capture at `now`. `armed` is `session_idle::armed()`, passed
    /// in so a test decides it without the process-wide count. Whether a
    /// sample went to the shell.
    fn offer(&mut self, frame: &crate::capture::Frame, now: Instant, armed: bool) -> bool {
        if !armed || self.due.is_some_and(|due| now < due) {
            return false;
        }
        self.due = Some(now + crate::session_idle::ANALYZE_EVERY);
        crate::session_idle::sample(frame, now).is_some_and(|s| self.tx.try_send(s).is_ok())
    }
}

impl<F: FrameSource> FrameSource for LockOverlay<F> {
    fn take(&mut self, deadline: Instant) -> Taken {
        match self.inner.take(deadline) {
            Taken::Frame(frame, at, motion) => {
                // FR-101 P4b-2 — a real capture: the idle limit's screen leg,
                // sampled here and noted by the shell (`IdleLeg`).
                self.idle
                    .offer(&frame, Instant::now(), crate::session_idle::armed());
                if self.holds.load(Relaxed) {
                    let overlay = crate::lock_overlay::produce(
                        frame.width,
                        frame.height,
                        frame.monotonic_us,
                        frame.monitor,
                    );
                    let overlay = Arc::try_unwrap(overlay).unwrap_or_else(|a| (*a).clone());
                    Taken::Frame(overlay, at, motion)
                } else {
                    Taken::Frame(frame, at, motion)
                }
            }
            other => other,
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
    /// FR-101 P4b-2 — the screen samples the pass took (`IdleLeg`).
    idle_rx: tokio::sync::mpsc::Receiver<crate::session_idle::Sample>,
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
    dc_unopen_drops: u64,
    seen: Seen,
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

    /// The lock watch, read on the shell's side for the stage's overlay.
    fn overlay(&self, st: &ShellState) {
        self.overlay
            .store(st.lock_state_rx.borrow().holds(), Relaxed);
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
            if st.constrained && self.relay_idr_thrift {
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

    fn on_dropped(&mut self, why: DropWhy, _st: &mut ShellState) {
        if why == DropWhy::NotOpen {
            self.dc_unopen_drops += 1;
        }
    }

    fn on_tick(&mut self, st: &mut ShellState) {
        self.overlay(st);
        self.mark(st);
        // FR-101 P4b-2 — the screen leg, noted off the pass (`IdleLeg`): the
        // screen's lock is a short one, and taken here, never by the stage.
        while let Ok(sample) = self.idle_rx.try_recv() {
            crate::session_idle::note_sample(sample);
        }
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
        let now = Instant::now();
        let g = &mut st.controller.governor;
        info!(
            %session_id,
            codec_label = CODEC_LABEL,
            target_fps = self.target_fps,
            cpu_used = t.cpu_used.load(Relaxed),
            max_q = t.max_q.load(Relaxed),
            frames_captured = w.frames_captured,
            frames_encoded = w.frames_encoded,
            frames_empty = w.frames_empty,
            frames_keepalive = w.frames_keepalive,
            frames_sent,
            bytes_written,
            send_errors,
            dc_unopen_drops = self.dc_unopen_drops,
            frames_skipped_backpressure = self.shed_total,
            watermark_sheds,
            scene_changes,
            scene_change_keyframes = scene_keyframes,
            motion_boosts = boosts,
            motion_boost_ends = boost_ends,
            adopted,
            dims_swaps = w.dims_swaps,
            settle_kf_suppressed = self.settle_kf_suppressed,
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
            pipe_state = ?g.pipe_state().map(|s| s.as_str()),
            pipe_measured = ?g.measured_bps(now, constrained),
            slow_link_floor_bps = ?g.relieved_floor_bps(),
            prior_bps = ?g.prior_bps(),
            link_stats = ?g.link_stats(),
            stalled_passes = w.stalled_passes,
            iter_ms_max = w.iter_us_max as f64 / 1000.0,
            open_ms_max = w.open_us_max as f64 / 1000.0,
            events_lost = w.events_lost,
            capture_wait = self.pace_capture,
            "FR-135 R8: VP9-444 heartbeat (encode stage, 2s window)"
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
    // One sample in flight at most: the next is a second away.
    let (idle_tx, idle_rx) = tokio::sync::mpsc::channel(1);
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
        idle_rx,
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
        dc_unopen_drops: 0,
        seen: Seen::default(),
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
    let started = EncodeStage::spawn(Parts {
        session: session_id.to_hex()[18..].to_string(),
        cell,
        events: events_tx,
        opener: VpxOpener::new(VpxSession::from_env(layering), tele),
        sink: DcSinkPort { sink, inflight },
        source: LockOverlay {
            inner: reader,
            holds: overlay,
            idle: IdleLeg {
                tx: idle_tx,
                due: None,
            },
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

    /// An idle leg and the shell's end of it.
    fn idle_leg() -> (
        IdleLeg,
        tokio::sync::mpsc::Receiver<crate::session_idle::Sample>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        (IdleLeg { tx, due: None }, rx)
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
        let (back, stage) =
            capture_stage(opened, true, 30, session_id, &control_dc, &pipeline, &paths);
        assert!(stage.is_none(), "no capture stage: the pump keeps its loop");
        assert_eq!(back.backend(), backend, "the capture it opened comes back");
    }

    /// The hub's R8 checklist — `encode_stage` is refused, with a reason the
    /// log names, without a capture stage, under `bg_rebuild=0` or
    /// `bg_rebuild_constrained=0` (the stage never rebuilds inline), and for a
    /// capture that is unavailable: the FFmpeg switch's words.
    #[test]
    fn refused_without_a_capture_stage_under_either_bg_rebuild_or_unavailable() {
        assert_eq!(refusal(true, true, true, false), None);
        assert_eq!(
            refusal(false, true, true, false),
            Some("encode_stage:no_capture_stage")
        );
        for (bg, bg_constrained) in [(false, true), (true, false), (false, false)] {
            assert_eq!(
                refusal(true, bg, bg_constrained, false),
                Some("encode_stage:requires:bg_rebuild"),
                "bg_rebuild={bg} bg_rebuild_constrained={bg_constrained}"
            );
        }
        assert_eq!(
            refusal(true, true, true, true),
            Some("encode_stage:capture_unavailable")
        );
    }

    /// #5004 (H9) — the lock overlay as the stage's source: the overlay at
    /// the frame's dims while the lock holds, the frame itself otherwise.
    #[test]
    fn the_lock_overlay_replaces_the_frame_only_while_the_lock_holds() {
        let holds = Arc::new(AtomicBool::new(false));
        let mut src = LockOverlay {
            inner: One(Some(ones(64, 48))),
            holds: Arc::clone(&holds),
            idle: idle_leg().0,
        };
        let Taken::Frame(f, ..) = src.take(Instant::now()) else {
            panic!("a frame");
        };
        assert!(matches!(&f.data, FrameData::Cpu(v) if v.iter().all(|b| *b == 1)));

        holds.store(true, Relaxed);
        let mut src = LockOverlay {
            inner: One(Some(ones(64, 48))),
            holds,
            idle: idle_leg().0,
        };
        let Taken::Frame(f, ..) = src.take(Instant::now()) else {
            panic!("a frame");
        };
        assert_eq!((f.width, f.height), (64, 48));
        assert!(matches!(&f.data, FrameData::Cpu(v) if !v.iter().all(|b| *b == 1)));
        assert!(matches!(src.take(Instant::now()), Taken::Empty));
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

    /// FR-101 P4b-2 under FR-167 D28 — the idle limit's screen leg leaves the
    /// pass: nothing while no limit runs, one sample a second while one does,
    /// handed to the shell, which notes it (`Vp9Hooks::on_tick`).
    #[test]
    fn the_idle_limits_screen_leg_is_sampled_on_the_pass_and_noted_off_it() {
        let (mut leg, mut rx) = idle_leg();
        let frame = ones(160, 90);
        let t0 = Instant::now();
        assert!(!leg.offer(&frame, t0, false), "no idle limit: no sample");
        assert!(rx.try_recv().is_err());
        assert!(
            leg.offer(&frame, t0, true),
            "a limit runs: the sample goes over"
        );
        assert!(
            !leg.offer(&frame, t0 + Duration::from_millis(500), true),
            "at most one a second, as `note_frame` claims"
        );
        assert!(rx.try_recv().is_ok(), "the shell's end holds it");
        assert!(rx.try_recv().is_err(), "and only it");
        assert!(leg.offer(&frame, t0 + Duration::from_secs(1), true));
        assert!(
            !leg.offer(&frame, t0 + Duration::from_secs(2), true),
            "a sample the shell has not noted yet: the next is dropped, never waited for"
        );
    }

    /// FR-167 D28 — VP9's own code on the stage's pass (its frame source and
    /// its backend) takes no lock, awaits nothing and writes no line; the
    /// idle limit's screen leg is noted by the shell, never here. The encoder's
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
        // Built, so this cell's own text does not match them.
        let blocks = [
            (
                &here,
                ["impl<F: FrameSource> FrameSource for ", "LockOverlay<F> {"].concat(),
            ),
            (&here, ["impl ", "IdleLeg {"].concat()),
            (
                &backend,
                ["impl StageBackend for ", "VpxBackend {"].concat(),
            ),
            (&backend, ["impl ", "Motion {"].concat()),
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
    }
}
