// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 — the session shell: the controller's task on the runtime, the
//! one place a session on `encode_stage` decides anything (FR-135 §6, rule 1).
//!
//! The encode stage (`encode::stage`) runs the frame path on its own thread and
//! reports what happened as [`StageEvent`]s. This task takes them in order,
//! drives the [`SessionController`] in the old pump's order (design §3), reads
//! the session's inputs (the viewers' key-frame asks, the lock edge, the
//! transport, the viewer's decode report, the followers) and publishes the
//! plan the stage reads at its next frame boundary.
//!
//! It is generic over the codec (#5003, W-11's Q-C): what one codec says or
//! keeps beside the law is a [`ShellHooks`], and part 2's libvpx session drives
//! the same loop with its own.
//!
//! ```text
//!   stage thread ──StageEvent──▶ run(): on_event (sync, the pump's order)
//!   50 ms tick ───────────────▶ run(): on_tick (the transport, video-info)
//!   after each wake ──────────▶ produce → PlanCell::publish (epoch moved)
//! ```
//!
//! ⚠️ Every event of a batch is stepped before the next await: the AIMD's
//! samples keep the order the stage took them in, and a stats read or a
//! control-channel send in the tick never splits a frame's steps.
//!
//! ⚠️ The shell's lines carry `FR-135 R8` in their message and the codec in
//! `codec_label`; the heartbeat is the codec's own line ([`ShellHooks::heartbeat`]),
//! so a pair reads both arms with the same fields.

// The switch in `media_pump_ffmpeg_dc` (FFmpeg) and part 2's VP9 session are
// the callers; a build without FFmpeg's has none yet (the module is not built
// with neither, `peer.rs`).
#![cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

use crate::capture::stage::Motion;
use crate::encode::controller::{GraceEnded, Path, SessionController, SessionFacts, Stepped};
use crate::encode::governor::{AppliedBitrate, RateGovernor};
use crate::encode::plan::PlanCell;
use crate::encode::policy::{self, DimsInputs, RungReason};
use crate::encode::stage::{
    BackendFacts, Built, DropWhy, Encoded, ExitWhy, FrameSource, GateSkip, OpenAsked, Replaced,
    StageEvent, StageFault, StageNote, StageWindow, Taken,
};

use super::TargetResolution;

/// The shell's own clock: the transport recheck's and the video-info retry's
/// cadence, and the longest a key-frame ask or a viewer's report waits when no
/// event wakes the task.
pub(crate) const SHELL_TICK: Duration = Duration::from_millis(50);
/// Review m1 — the words a viewer's plan reads when the stage's thread ended
/// with no `Exited` (it unwound).
pub(crate) const STAGE_UNWOUND: &str = "the encode stage's thread ended without a word";
/// #5008 (the hub's ruling on W-15's finding) — the most events one wake
/// handles before the shell's tick and the plan's publish get their turn: the
/// channel's capacity, so a stage that keeps it full never starves them. The
/// channel keeps its order across the cap, so a transition M2 held stays in it.
pub(crate) const EVENT_BATCH: usize = crate::encode::stage::EVENT_DEPTH;

/// What a codec adds to the shell (#5003 Q-C). Every method runs on the
/// shell's task between two events: sync, never awaiting, never blocking.
/// The defaults are a codec with none of FFmpeg's extras.
pub(crate) trait ShellHooks: Send + 'static {
    /// The codec's label in every line, in the ceiling chain and in
    /// `rc:media-plan` ("H.264", "HEVC", "AV1", "VP9-444").
    fn codec_label(&self) -> &'static str;
    /// `rc:video-info`'s codec word.
    fn wire_codec(&self) -> &'static str;
    /// `rc:video-info`'s chroma word for a session that does not run 4:4:4.
    fn wire_chroma(&self) -> &'static str;
    /// FR-148's pump kind, for the first write's line.
    fn delivery_pump(&self) -> crate::media_delivery::Pump;
    /// The frame rate the transport profile runs at (FFmpeg's
    /// `ffmpeg_target_fps`).
    fn profile_fps(&self, constrained: bool) -> u32;
    /// FR-119's grant: the frame rate a replacement is asked at. A codec with
    /// no grant runs at `target_fps`.
    fn want_fps(&self, target_fps: u32) -> u32 {
        target_fps
    }
    /// The frame rate `rc:media-plan` records at an open: `None` where FR-119
    /// records its own answer.
    fn opened_fps(&self, target_fps: u32) -> Option<u32> {
        Some(target_fps)
    }
    /// FR-119's fields for `rc:video-info`.
    fn video_info_fps(&self, refresh_hz: Option<u16>) -> Option<String> {
        let _ = refresh_hz;
        None
    }
    /// The detail `rc:video-info` gives a cap reason ("remembered N kbps").
    fn cap_detail(&self, reason: &str) -> Option<String> {
        let _ = reason;
        None
    }
    /// Idle refine's lift for the dims plan (P7).
    fn refined(&self) -> bool {
        false
    }
    /// #5004 (Q-A) — the codec's rate law, read where the session's facts are
    /// built ([`ShellState::session_facts`]). FFmpeg's by default.
    fn law(&self, st: &ShellState) -> crate::encode::controller::RateLaw {
        let _ = st;
        crate::encode::controller::RateLaw::Ffmpeg
    }
    /// #5004 — the dims plan's soft slot: the governor's encode-bound tier
    /// (`auto_res_cap`) by default; the libvpx loop puts its software cap there
    /// (`sw_res_cap_long_edge`, the old pump's `soft_cap`).
    fn soft_cap(&self, governor_cap: Option<u32>) -> Option<u32> {
        governor_cap
    }
    /// A frame the stage took, before anything else is stepped for it, whether
    /// it was encoded or dropped after the take: the old pump's capture-time
    /// steps (idle refine's area leg, the settle gate's count), which ran
    /// upstream of its skips and drops (P8a). `real` false is a keepalive
    /// re-feed; `motion` is the capture stage's, `damage_pm` the frame's own
    /// damage when the capture stage judged none.
    fn on_captured(
        &mut self,
        real: bool,
        motion: &[Motion],
        damage_pm: Option<u32>,
        st: &mut ShellState,
    ) {
        let _ = (real, motion, damage_pm, st);
    }
    /// After the controller's `Encoded` step: FR-119's verdict, the QP fold,
    /// idle refine's legs, the settle key frame.
    fn on_encoded(&mut self, ev: &Encoded, stepped: &Stepped, st: &mut ShellState) {
        let _ = (ev, stepped, st);
    }
    /// A gate pass: FR-119's trial pauses.
    fn on_gate_skip(&mut self, ev: &GateSkip, st: &mut ShellState) {
        let _ = (ev, st);
    }
    /// A dropped pass: FR-119's trial pauses on the drain and the viewer skip.
    fn on_dropped(&mut self, why: DropWhy, st: &mut ShellState) {
        let _ = (why, st);
    }
    /// An open landed.
    fn on_built(&mut self, b: &Built, st: &mut ShellState) {
        let _ = (b, st);
    }
    /// A replacement adopted: FR-119's pace follows a frame-rate move.
    fn on_adopted(&mut self, kind: Replaced, facts: &BackendFacts, st: &mut ShellState) {
        let _ = (kind, facts, st);
    }
    /// A replacement failed (`refused`: it opened and was not adopted).
    fn on_replacement_failed(&mut self, kind: Replaced, refused: bool, st: &mut ShellState) {
        let _ = (kind, refused, st);
    }
    /// A viewer window closed (the pair memory's step).
    fn on_viewer_window(&mut self, st: &mut ShellState) {
        let _ = st;
    }
    /// The opener grace ended (FR-35 P3): the codec's line and its measure.
    fn on_grace_ended(&mut self, ended: &GraceEnded, maxrate_bps: u32, st: &mut ShellState) {
        let _ = (ended, maxrate_bps, st);
    }
    /// A persisted transport flip moved the profile's frame rate.
    fn on_retarget(&mut self, target_fps: u32, st: &mut ShellState) {
        let _ = (target_fps, st);
    }
    /// The shell's tick: what the codec reads on its own clock.
    fn on_tick(&mut self, st: &mut ShellState) {
        let _ = st;
    }
    /// The stage's 2 s window: the codec's heartbeat line.
    fn heartbeat(&mut self, w: &StageWindow, st: &mut ShellState);
    /// The stage ended.
    fn on_exit(&mut self, why: &ExitWhy, st: &mut ShellState) {
        let _ = (why, st);
    }
}

/// The session as the shell keeps it: the controller, the session's inputs
/// and what the shell tracks between events. A hook reads and moves it.
pub(crate) struct ShellState {
    pub session_id: ObjectId,
    pub codec_label: &'static str,
    pub controller: SessionController,
    pub cell: Arc<PlanCell>,
    pub pc: Arc<RTCPeerConnection>,
    pub control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pub keyframe_requested: Arc<AtomicBool>,
    pub target_resolution: Arc<std::sync::Mutex<TargetResolution>>,
    pub priority: Arc<AtomicU8>,
    pub viewer_report: Arc<crate::encode::viewer_rate::ViewerFeedback>,
    pub lock_state_rx: tokio::sync::watch::Receiver<crate::lock_state::Observed>,
    /// The lock edge's own detector (the stage keeps the session's gate).
    pub lock_gate: crate::encode::kf_policy::KeyframeGate,
    pub capture_native_dims: Arc<AtomicU64>,
    pub pipeline: Arc<crate::media_share::Pipeline>,
    pub delivery: crate::media_delivery::DeliverySampler,
    pub lanes: crate::media_deadline::Pump,
    /// The capture's pump end: its arm and refresh rate for `rc:video-info`.
    pub capturer: Box<dyn crate::capture::ScreenCapture>,
    /// R4b's stage, the controller's end of it (pace, reopen, the frame rate).
    pub capture: crate::capture::stage::Stage,
    pub media_window: Option<crate::media_window::MediaWindow>,
    pub constrained: bool,
    pub target_fps: u32,
    /// FR-119 P2b-2 — the rate without a grant; moves with the transport.
    pub base_fps: u32,
    pub flip_tracker: crate::encode::rate_profile::FlipTracker,
    pub rate_profile_rebuild: bool,
    pub shared_split: bool,
    pub slow_link_cap: Option<u32>,
    pub frames_sent: Arc<AtomicU64>,
    pub bytes_written: Arc<AtomicU64>,
    pub inflight: Arc<AtomicUsize>,
    pub send_stall_us: Arc<AtomicU64>,
    pub in_opener_grace: Arc<AtomicBool>,
    pub pump_started: Instant,
    /// Set when the shell ends: the stage's thread leaves at its next pass.
    pub stop: Arc<AtomicBool>,
    pub cell_444: bool,
    pub viewers: usize,
    pub video_info_sent: bool,
    pub last_video_info_attempt: Option<Instant>,
    pub last_transport_check: Instant,
    pub last_dims_plan: Option<(TargetResolution, TargetResolution, RungReason)>,
    pub direct_gate_logged: bool,
    pub first_keyframe_logged: bool,
    pub first_frame_noted: bool,
    pub frames_encoded: u64,
    pub events_lost: u64,
    win_send_wait: crate::media_inflight::SendWaitSince,
    published_epoch: Option<u64>,
}

/// What [`ShellState::new`] is given beside the session's handles.
pub(crate) struct ShellParts {
    pub session_id: ObjectId,
    pub codec_label: &'static str,
    pub controller: SessionController,
    pub cell: Arc<PlanCell>,
    pub pc: Arc<RTCPeerConnection>,
    pub control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pub keyframe_requested: Arc<AtomicBool>,
    pub target_resolution: Arc<std::sync::Mutex<TargetResolution>>,
    pub priority: Arc<AtomicU8>,
    pub viewer_report: Arc<crate::encode::viewer_rate::ViewerFeedback>,
    pub lock_state_rx: tokio::sync::watch::Receiver<crate::lock_state::Observed>,
    pub capture_native_dims: Arc<AtomicU64>,
    pub pipeline: Arc<crate::media_share::Pipeline>,
    pub delivery: crate::media_delivery::DeliverySampler,
    pub lanes: crate::media_deadline::Pump,
    pub capturer: Box<dyn crate::capture::ScreenCapture>,
    pub capture: crate::capture::stage::Stage,
    pub media_window: Option<crate::media_window::MediaWindow>,
    pub constrained: bool,
    pub target_fps: u32,
    pub base_fps: u32,
    pub flip_tracker: crate::encode::rate_profile::FlipTracker,
    pub rate_profile_rebuild: bool,
    pub shared_split: bool,
    pub slow_link_cap: Option<u32>,
    pub frames_sent: Arc<AtomicU64>,
    pub bytes_written: Arc<AtomicU64>,
    pub inflight: Arc<AtomicUsize>,
    pub send_stall_us: Arc<AtomicU64>,
    pub in_opener_grace: Arc<AtomicBool>,
    pub pump_started: Instant,
    pub stop: Arc<AtomicBool>,
    pub cell_444: bool,
}

impl ShellState {
    pub(crate) fn new(p: ShellParts) -> Self {
        let readings = p.lock_state_rx.borrow().readings();
        ShellState {
            session_id: p.session_id,
            codec_label: p.codec_label,
            controller: p.controller,
            cell: p.cell,
            pc: p.pc,
            control_dc: p.control_dc,
            keyframe_requested: p.keyframe_requested,
            target_resolution: p.target_resolution,
            priority: p.priority,
            viewer_report: p.viewer_report,
            lock_state_rx: p.lock_state_rx,
            lock_gate: crate::encode::kf_policy::KeyframeGate::new(readings),
            capture_native_dims: p.capture_native_dims,
            pipeline: p.pipeline,
            delivery: p.delivery,
            lanes: p.lanes,
            capturer: p.capturer,
            capture: p.capture,
            media_window: p.media_window,
            constrained: p.constrained,
            target_fps: p.target_fps,
            base_fps: p.base_fps,
            flip_tracker: p.flip_tracker,
            rate_profile_rebuild: p.rate_profile_rebuild,
            shared_split: p.shared_split,
            slow_link_cap: p.slow_link_cap,
            frames_sent: p.frames_sent,
            bytes_written: p.bytes_written,
            inflight: p.inflight,
            send_stall_us: p.send_stall_us,
            in_opener_grace: p.in_opener_grace,
            pump_started: p.pump_started,
            stop: p.stop,
            cell_444: p.cell_444,
            viewers: 0,
            video_info_sent: false,
            last_video_info_attempt: None,
            last_transport_check: Instant::now(),
            last_dims_plan: None,
            direct_gate_logged: false,
            first_keyframe_logged: false,
            first_frame_noted: false,
            frames_encoded: 0,
            events_lost: 0,
            win_send_wait: crate::media_inflight::SendWaitSince::default(),
            published_epoch: None,
        }
    }

    pub(crate) fn native(&self) -> (u32, u32) {
        super::unpack_dims(self.capture_native_dims.load(Ordering::Relaxed))
    }

    /// A frame the stage took (see [`ShellHooks::on_captured`]): R0's window
    /// counts it at the take, as the old pump did at its capture.
    fn captured(
        &mut self,
        real: bool,
        motion: &[Motion],
        damage_pm: Option<u32>,
        hooks: &mut impl ShellHooks,
    ) {
        if let Some(w) = self.media_window.as_mut() {
            if real {
                w.on_real_frame();
            } else {
                w.on_keepalive();
            }
        }
        hooks.on_captured(real, motion, damage_pm, self);
    }

    /// The dims plan's inputs now, as the old pump's plan read them (FR-70
    /// M3a: the knobs resolved once, no env read here).
    pub(crate) fn dims_inputs(&self, refined: bool) -> DimsInputs {
        let (native_w, native_h) = self.native();
        let prio = self.priority.load(Ordering::Relaxed);
        let caps = &self.controller.knobs.priority_caps;
        let constrained = self.constrained;
        let own = *self
            .target_resolution
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        DimsInputs {
            native_w,
            native_h,
            merged_target: self.pipeline.merged_target(own),
            merged_priority_cap: self.pipeline.merged_priority_cap_by(
                crate::encode::priority_relay_cap_for(prio, constrained, caps),
                |p| crate::encode::priority_relay_cap_for(p, constrained, caps),
            ),
            slow_link_cap: self.slow_link_cap,
            refined,
            refined_cap: self.controller.knobs.refined_cap,
            soft_cap: self.controller.governor.auto_res_cap(),
        }
    }

    /// The session's facts the ceiling chain reads, built in ONE place (part
    /// 2 adds its rate law here).
    pub(crate) fn session_facts(&self, hooks: &impl ShellHooks, user_pick: bool) -> SessionFacts {
        SessionFacts {
            codec_label: self.codec_label,
            cell_444: self.cell_444,
            user_pick,
            dial_pct: crate::encode::dial_rate_factor_pct(self.priority.load(Ordering::Relaxed)),
            viewers: u32::try_from(1 + self.pipeline.follower_count()).unwrap_or(u32::MAX),
            shared_split: self.shared_split,
            target_fps: self.target_fps,
            want_fps: hooks.want_fps(self.target_fps),
            native: self.native(),
            law: hooks.law(self),
        }
    }

    /// The facts now, with the dims plan they were read beside.
    fn facts_now(&self, hooks: &impl ShellHooks) -> (SessionFacts, DimsInputs, policy::DimsPlan) {
        let mut dims = self.dims_inputs(hooks.refined());
        dims.soft_cap = hooks.soft_cap(dims.soft_cap);
        let plan = policy::plan_dims(&dims);
        let user_pick = matches!(plan.reason, RungReason::UserPick);
        (self.session_facts(hooks, user_pick), dims, plan)
    }

    /// FR-148's sampler as the controller drives it.
    fn path(&mut self) -> (&mut SessionController, DeliveryPath<'_>) {
        (
            &mut self.controller,
            DeliveryPath {
                d: &mut self.delivery,
                pc: &self.pc,
                session_id: self.session_id,
                since: &mut self.win_send_wait,
            },
        )
    }

    /// The controller's first plan, published before the stage's thread
    /// starts: the stage's first pass reads it, never the cell's
    /// [`Plan::placeholder`](crate::encode::plan::Plan::placeholder), whose
    /// budgets shut nothing, so a pass under it could take a frame the
    /// controller's gate holds.
    pub(crate) fn prime(&mut self, hooks: &impl ShellHooks) {
        self.publish(hooks);
    }

    /// Produce the plan, and publish it when its epoch moved.
    fn publish(&mut self, hooks: &impl ShellHooks) {
        let (facts, dims, dims_plan) = self.facts_now(hooks);
        // FR-70 P1 — a new resolution plan re-sends `rc:video-info`, which
        // names the cap in force.
        let now_plan = (
            dims.merged_target,
            dims_plan.effective_target,
            dims_plan.reason,
        );
        if self.last_dims_plan != Some(now_plan) {
            self.last_dims_plan = Some(now_plan);
            self.video_info_sent = false;
        }
        let gate_hold = {
            let (_, mut path) = self.path();
            path.holds()
        };
        let plan = self
            .controller
            .produce(&facts, dims, gate_hold, Instant::now());
        if self.published_epoch != Some(plan.epoch) {
            self.published_epoch = Some(plan.epoch);
            self.cell.publish(&plan);
        }
    }

    /// The window steps every pass that took a frame runs (the old pump's
    /// `note_window_sender` and viewer window, before its drain and skip):
    /// on `Encoded`, `OpenAsked` and `Dropped{Drain | ViewerSkip | NoEncoder}`.
    fn window_steps(&mut self, hooks: &mut impl ShellHooks) {
        let inflight = self.inflight.load(Ordering::Relaxed);
        let sent = self.frames_sent.load(Ordering::Relaxed);
        {
            let (controller, mut path) = self.path();
            controller.note_window(inflight, sent, &mut path);
        }
        let target_fps = self.target_fps;
        let constrained = self.constrained;
        let report = &self.viewer_report;
        let pipeline = &self.pipeline;
        let governor = &mut self.controller.governor;
        let viewer_window = governor.tick_viewer_window(
            Instant::now(),
            target_fps,
            || report.take_report(),
            || report.take_age(),
            || report.take_link(),
            constrained,
            |own_div| pipeline.step_viewer_windows(own_div, target_fps),
            self.bytes_written.load(Ordering::Relaxed),
        );
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        if let Some(dropped) = governor.take_seed_abandoned() {
            info!(
                %session_id,
                codec_label,
                abandoned_bps = dropped,
                measured_bps = ?governor.blocked_send_bps(Instant::now()),
                "FR-135 R8: FR-59 P6, the measured pipe contradicts the learned ceiling — abandoning it"
            );
        }
        let Some(vw) = viewer_window else {
            return;
        };
        if let Some(g) = vw.ceiling_grown {
            info!(
                %session_id,
                codec_label,
                from_bps = g.from_bps,
                to_bps = g.to_bps,
                "FR-135 R8: FR-35 ceiling learner, the pair carried the ceiling — stepping it up"
            );
        }
        if vw.changed
            || vw.struggling
            || vw.age_over
            || vw.link_congested
            || vw.drain_for_ms.is_some()
        {
            info!(
                %session_id,
                codec_label,
                reported_fps = vw.reported_fps,
                struggling = vw.struggling,
                age_over = vw.age_over,
                link_congested = vw.link_congested,
                link_ceiling_bps = ?vw.link_ceiling_bps,
                drain_for_ms = ?vw.drain_for_ms,
                age_ms = vw.age_ms.map(|(a, _)| a),
                age_floor_ms = vw.age_ms.and(governor.viewer_age().map(|(_, f)| f)),
                cap_fps = vw.cap_fps,
                skip_divisor = vw.skip_divisor,
                frames_skipped_decode = governor.frames_skipped_decode(),
                "FR-135 R8: viewer-rate fps cap"
            );
        }
        hooks.on_viewer_window(self);
    }

    pub(crate) fn ask_key_frame(&mut self, cause: crate::media_window::IdrCause) {
        self.controller.ask_key_frame();
        if let Some(w) = self.media_window.as_mut() {
            w.on_force(cause);
        }
    }

    /// The key-frame sources (FR-135 §6.6): the lock edge, the viewer's own
    /// ask and a follower's. Read after every wake; the stage codes the key
    /// frame at its next encode (the plan's `idr_epoch`).
    fn key_frame_sources(&mut self) {
        let readings = self.lock_state_rx.borrow().readings();
        if self.lock_gate.lock_edge(readings) {
            self.ask_key_frame(crate::media_window::IdrCause::Lock);
        }
        if self.keyframe_requested.swap(false, Ordering::SeqCst) {
            self.ask_key_frame(crate::media_window::IdrCause::Asked);
        }
        if self.pipeline.take_keyframe_requested() {
            self.ask_key_frame(crate::media_window::IdrCause::Shared);
        }
    }

    /// One event, in the old pump's order (`encode::controller`'s table).
    /// `Some` when the stage ended.
    fn on_event(&mut self, ev: StageEvent, hooks: &mut impl ShellHooks) -> Option<ExitWhy> {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        match ev {
            StageEvent::GateSkip(g) => {
                let ended = {
                    let (controller, mut path) = self.path();
                    controller.on_gate_skip(&g, &mut path)
                };
                if let Some(ended) = ended {
                    self.in_opener_grace.store(false, Ordering::Relaxed);
                    info!(
                        %session_id,
                        codec_label,
                        stuck_ms = ?ended.stuck_ms,
                        grace_bp_skips = ended.bp_skips,
                        "FR-135 R8: FR-35 opener grace cut short — the seed does not fit this path; releasing the AIMD to cut"
                    );
                }
                if g.bytes && !self.constrained && !self.direct_gate_logged {
                    self.direct_gate_logged = true;
                    info!(
                        %session_id,
                        codec_label,
                        inflight = g.inflight,
                        measured_wait_ms = format_args!("{:.1}", g.measured_wait_ms),
                        "FR-135 R8: direct byte-budget gate engaged (bounding queue lag; first time this session)"
                    );
                }
                hooks.on_gate_skip(&g, self);
            }
            StageEvent::Encoded(e) => self.on_encoded(&e, hooks),
            StageEvent::Dropped {
                why,
                real,
                motion,
                damage_pm,
                stalls_total,
                ..
            } => {
                self.controller.note_stalls(stalls_total);
                // A frame taken and then dropped still counts at its capture
                // (P8a); the drain takes none, and a sink-full drop comes
                // with its `Encoded`, which counted it.
                if matches!(
                    why,
                    DropWhy::Stale | DropWhy::NoEncoder | DropWhy::ViewerSkip | DropWhy::NotOpen
                ) {
                    self.captured(real, &motion, damage_pm, hooks);
                }
                match why {
                    // rc.97 — the channel is not open: a key frame once it is.
                    DropWhy::NotOpen => self.controller.ask_key_frame(),
                    DropWhy::Drain | DropWhy::ViewerSkip | DropWhy::NoEncoder => {
                        self.window_steps(hooks);
                        if why == DropWhy::ViewerSkip {
                            self.controller.governor.note_delta_skipped();
                        }
                    }
                    DropWhy::Stale | DropWhy::SinkFull => {}
                }
                hooks.on_dropped(why, self);
            }
            StageEvent::OpenAsked(a) => self.on_open_asked(&a, hooks),
            StageEvent::Built(b) => self.on_built(&b, hooks),
            StageEvent::Adopted {
                at,
                kind,
                facts,
                open_us,
                encoder_seq,
                ..
            } => {
                let from = self.controller.live;
                self.controller.on_adopted(facts, kind, encoder_seq, at);
                self.cell_444 = facts.chroma444;
                self.video_info_sent = false;
                match kind {
                    Replaced::Rate => info!(
                        %session_id,
                        codec_label,
                        maxrate_bps = facts.maxrate_bps,
                        open_ms = open_us / 1000,
                        "FR-135 R8: background-rebuilt encoder adopted (bitrate swap, zero stall)"
                    ),
                    Replaced::Dims | Replaced::Fps => info!(
                        %session_id,
                        codec_label,
                        from_w = from.map_or(0, |f| f.dims.0),
                        from_h = from.map_or(0, |f| f.dims.1),
                        to_w = facts.dims.0,
                        to_h = facts.dims.1,
                        from_fps = from.map_or(0, |f| f.fps),
                        to_fps = facts.fps,
                        open_ms = open_us / 1000,
                        "FR-135 R8: FR-70 M2 dims swap adopted — the picture never froze"
                    ),
                }
                hooks.on_adopted(kind, &facts, self);
            }
            StageEvent::Fault { at, what } => self.on_fault(at, what, hooks),
            StageEvent::Note { what, .. } => match what {
                StageNote::BackstopEngaged => info!(
                    %session_id,
                    codec_label,
                    "FR-135 R8: keyframe force retry engaged (unanswered for 4s)"
                ),
                StageNote::Replacing {
                    from,
                    to,
                    from_fps,
                    to_fps,
                    bps,
                    kind,
                } => info!(
                    %session_id,
                    codec_label,
                    from_w = from.0,
                    from_h = from.1,
                    to_w = to.0,
                    to_h = to.1,
                    from_fps,
                    to_fps,
                    bps,
                    ?kind,
                    "FR-135 R8: a replacement opens off the frame path — the live encoder serves meanwhile"
                ),
            },
            StageEvent::Stall(pass) => warn!(
                %session_id,
                codec_label,
                constrained = self.constrained,
                iter_ms = pass.iter_us as f64 / 1000.0,
                capture_ms = pass.capture_us as f64 / 1000.0,
                scale_ms = pass.scale_us as f64 / 1000.0,
                encode_ms = pass.encode_us as f64 / 1000.0,
                send_ms = pass.send_us as f64 / 1000.0,
                apply_ms = pass.apply_us as f64 / 1000.0,
                open_ms = pass.open_us as f64 / 1000.0,
                pace_ms = pass.pace_us as f64 / 1000.0,
                gate_ms = pass.gate_us as f64 / 1000.0,
                sink_ms = pass.sink_us as f64 / 1000.0,
                other_ms = pass.other_us() as f64 / 1000.0,
                work_ms = pass.work_us() as f64 / 1000.0,
                dominant = ?pass.dominant_phase(),
                target_bps = self.controller.governor.applied_bps(),
                "FR-135 R8: encode stage STALL — one pass exceeded the budget"
            ),
            StageEvent::Window(w) => {
                // FR-135 R4b (§6.9) — the capture stage's rungs, into R0's
                // window; a reopen that landed re-sends `rc:video-info` with
                // the new capture's arm (#3918). The old pump's heartbeat did
                // both, just before its line.
                if let Some(mw) = self.media_window.as_mut() {
                    mw.on_capture_rungs(self.capture.take_rungs());
                }
                if self.capture.take_reopens() > 0 {
                    self.video_info_sent = false;
                }
                hooks.heartbeat(&w, self);
            }
            // FR-101 P4b-2 — the idle limit's screen leg, for every codec:
            // the pass sampled a real capture (`EncodeStage::offer_screen`),
            // and the screen's lock and its line are taken here, off the pass.
            StageEvent::Screen(sample) => crate::session_idle::note_sample(sample),
            StageEvent::Exited { why } => return Some(why),
        }
        None
    }

    fn on_encoded(&mut self, e: &Encoded, hooks: &mut impl ShellHooks) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        self.frames_encoded += 1;
        self.captured(e.real, &e.motion, e.damage_pm, hooks);
        // FR-148's step before the encode (`delivery.gate` → `on_frame`).
        {
            let constrained = self.constrained;
            let (controller, mut path) = self.path();
            path.gate(&mut controller.governor, constrained, false);
            path.on_frame(&mut controller.governor, Some(e.facts.maxrate_bps));
        }
        self.window_steps(hooks);
        let (facts, _, _) = self.facts_now(&*hooks);
        let stall_us = self.send_stall_us.swap(0, Ordering::Relaxed);
        let stepped = {
            let (controller, mut path) = self.path();
            controller.on_encoded(e, &facts, stall_us, &mut path)
        };
        if let Some(ended) = stepped.grace_ended.as_ref() {
            self.in_opener_grace.store(false, Ordering::Relaxed);
            hooks.on_grace_ended(ended, e.facts.maxrate_bps, self);
        }
        if let Some(moved) = stepped.moved {
            note_moved(session_id, codec_label, moved, &stepped);
        }
        // R0's window: the encode, and the pass's park on the sink's `Full`
        // (R7: the frame's wait on `dc_sink`, where the old path waited on
        // the data channel's mutex).
        if let Some(w) = self.media_window.as_mut() {
            w.on_encoded();
            w.on_sink_wait(e.sink_park);
        }
        // The hand-off's books (R0 N7/N10/N12, FR-148 O10): the stage handed
        // `handed` bytes; a key frame among them answers the viewer's ask.
        if e.handed > 0 {
            let pump = hooks.delivery_pump();
            self.delivery.on_media_write(&self.pc, session_id, pump);
            if let Some(w) = self.media_window.as_mut() {
                w.on_handoff(
                    e.handed_at,
                    e.captured_at.filter(|_| e.real),
                    e.handed as u64,
                );
            }
            if !self.first_frame_noted {
                self.first_frame_noted = true;
                crate::session_telemetry::counters(session_id)
                    .note_first_frame(e.handed_at.saturating_duration_since(self.pump_started));
            }
        }
        if e.key_handed
            && let Some(w) = self.media_window.as_mut()
            && let Some(waited) = crate::session_telemetry::counters(session_id).take_keyframe_ask()
        {
            w.on_key_queued(waited);
        }
        if let Some(w) = self.media_window.as_mut() {
            for _ in 0..e.resync_asks {
                w.on_force(crate::media_window::IdrCause::Resync);
            }
            if e.backstop_ask {
                w.on_force(crate::media_window::IdrCause::Backstop);
            }
        }
        if e.key && !self.first_keyframe_logged {
            self.first_keyframe_logged = true;
            info!(
                %session_id,
                codec_label,
                bytes = e.bytes,
                encoder = e.facts.name,
                "FR-135 R8: first key-flagged packet out of the encoder"
            );
        }
        hooks.on_encoded(e, &stepped, self);
    }

    fn on_open_asked(&mut self, a: &OpenAsked, hooks: &mut impl ShellHooks) {
        self.window_steps(hooks);
        let (facts, _, _) = self.facts_now(&*hooks);
        let open = self.controller.on_open_asked(a, &facts);
        tracing::debug!(
            session_id = %self.session_id,
            codec_label = self.codec_label,
            ask = a.ask,
            w = a.dims.0,
            h = a.dims.1,
            bps = open.bps,
            ticked = open.ticked,
            rebuild = a.rebuild,
            "FR-135 R8: the open's rate answered"
        );
    }

    fn on_built(&mut self, b: &Built, hooks: &mut impl ShellHooks) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        self.controller.on_built(b);
        crate::media_plan::encoder_opened(
            session_id,
            b.facts.name,
            b.facts.chroma444,
            hooks.opened_fps(self.target_fps),
            b.capture_backend,
            b.capture_gpu,
            &b.trail.take(),
        );
        // P7 — the ACTIVE chroma (a 4:4:4 ask may have fallen back).
        self.cell_444 = b.facts.chroma444;
        self.video_info_sent = false;
        info!(
            %session_id,
            codec_label,
            width = b.facts.dims.0,
            height = b.facts.dims.1,
            cq_bias = b.cq_bias,
            chroma444 = b.facts.chroma444,
            encoder = b.facts.name,
            bps = b.bps,
            open_ms = b.open_us / 1000,
            encoder_seq = b.encoder_seq,
            "FR-135 R8: encoder (re)built on the encode stage"
        );
        hooks.on_built(b, self);
    }

    fn on_fault(&mut self, at: Instant, what: StageFault, hooks: &mut impl ShellHooks) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        match what {
            StageFault::Encode {
                error,
                rebuild,
                consecutive,
            } => {
                warn!(
                    %session_id,
                    codec_label,
                    %error,
                    rebuild,
                    consecutive,
                    "FR-135 R8: encode failed (rc.443's ladder)"
                );
                if rebuild {
                    self.controller.on_encoder_dropped();
                }
            }
            StageFault::Replacement { error, kind } => {
                warn!(
                    %session_id,
                    codec_label,
                    %error,
                    ?kind,
                    "FR-135 R8: a replacement did not open — keeping the current encoder"
                );
                self.controller.on_replacement_failed(kind, false, at);
                hooks.on_replacement_failed(kind, false, self);
            }
            StageFault::Refused { kind } => {
                warn!(
                    %session_id,
                    codec_label,
                    ?kind,
                    "FR-135 R8: replacement refused (backend/chroma changed) — keeping the current encoder"
                );
                self.controller.on_replacement_failed(kind, true, at);
                hooks.on_replacement_failed(kind, true, self);
            }
            StageFault::ForceIgnored { pending_ms } => {
                warn!(
                    %session_id,
                    codec_label,
                    pending_ms,
                    "FR-135 R8: encoder ignored forced keyframe — rebuilding to emit a guaranteed IDR (vp9_qsv-class runtime-force bug)"
                );
                self.controller.on_encoder_dropped();
            }
            StageFault::EventsLost { count } => {
                self.events_lost += count;
                warn!(
                    %session_id,
                    codec_label,
                    count,
                    total = self.events_lost,
                    "FR-135 R8: the stage's events did not fit the channel — samples lost (a stage fault)"
                );
            }
        }
    }

    /// The shell's tick: the media window's fold, the transport, the viewers,
    /// and `rc:video-info` until delivered.
    async fn on_tick(&mut self, hooks: &mut impl ShellHooks) {
        let session_id = self.session_id;
        // FR-135 R0 (N16) — the summary folds on its own clock.
        if let Some(w) = self.media_window.as_mut()
            && let Some(f) = w.fold_if_due(Instant::now(), crate::media_window::FOLD_EVERY)
        {
            crate::session_telemetry::counters(session_id).note_media_fold(
                f,
                u32::try_from(self.pipeline.follower_count()).unwrap_or(u32::MAX),
            );
        }
        self.transport_recheck(hooks).await;
        // P5 — a viewer joining or leaving refreshes the badge.
        let viewers = 1 + self.pipeline.follower_count();
        if viewers != self.viewers {
            self.viewers = viewers;
            self.video_info_sent = false;
        }
        hooks.on_tick(self);
        self.send_video_info(hooks).await;
    }

    /// Relay-escape — the selected pair, every recheck interval; a flip that
    /// persists reopens the capture and the encoder at the new profile's
    /// rate (P3), the open ticking first (FR-70 M3a.3).
    async fn transport_recheck(&mut self, hooks: &mut impl ShellHooks) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        if self.last_transport_check.elapsed() >= super::TRANSPORT_RECHECK_INTERVAL {
            self.last_transport_check = Instant::now();
            self.delivery
                .on_pair_check(&self.pc, &mut self.controller.governor)
                .await; // FR-148 D46, P3-1
            self.lanes.read(&self.pc).await; // FR-148 P4b-3
            if !crate::encode::transport_is_constrained()
                && let Some(relay) = super::current_pair_is_relay(
                    &self.pc,
                    session_id,
                    self.constrained,
                    &self.viewer_report,
                )
                .await
            {
                if relay != self.constrained {
                    self.constrained = relay;
                    self.controller.constrained = relay;
                    self.video_info_sent = false;
                }
                if self.rate_profile_rebuild
                    && let Some(nc) = self.flip_tracker.observe(relay, Instant::now())
                {
                    let new_fps = hooks.profile_fps(nc);
                    self.base_fps = new_fps;
                    if new_fps != self.target_fps {
                        info!(
                            %session_id,
                            codec_label,
                            old_fps = self.target_fps,
                            new_fps,
                            constrained = nc,
                            "FR-135 R8: transport flip persisted — reopening capture + rebuilding encoder at the new rate profile"
                        );
                        self.target_fps = new_fps;
                        self.capture.reopen_at(new_fps);
                        self.controller.reopen();
                        hooks.on_retarget(new_fps, self);
                    }
                }
            }
        }
    }

    /// Badge-truth — `rc:video-info`, retried until delivered.
    async fn send_video_info(&mut self, hooks: &impl ShellHooks) {
        if self.video_info_sent
            || self
                .last_video_info_attempt
                .is_some_and(|t| t.elapsed() < super::VIDEO_INFO_RETRY)
        {
            return;
        }
        let Some(live) = self.controller.live else {
            return;
        };
        let (native_w, native_h) = self.native();
        if native_w == 0 {
            return;
        }
        self.last_video_info_attempt = Some(Instant::now());
        let reason = super::lan_capture_reason(&self.pc, self.constrained).await;
        let cap_reason = self
            .last_dims_plan
            .filter(|(user, effective, _)| effective != user)
            .map(|(_, _, r)| r.as_str());
        let cap_detail = cap_reason.and_then(|r| hooks.cap_detail(r));
        let opens_epoch = self.pipeline.opens_epoch();
        let payload = super::video_info_payload(
            hooks.wire_codec(),
            live.name,
            true,
            if self.cell_444 {
                "yuv444"
            } else {
                hooks.wire_chroma()
            },
            self.constrained,
            native_w,
            native_h,
            self.viewers,
            reason,
            cap_reason,
            cap_detail.as_deref(),
            self.capturer.arm(),
            hooks.video_info_fps(self.capturer.refresh_hz()),
        );
        let cdc = self.control_dc.lock().await.clone();
        let delivered = match cdc {
            Some(cdc) => cdc.send_text(payload.clone()).await.is_ok(),
            None => false,
        };
        if delivered {
            self.video_info_sent = true;
            // P5 — followers' badges mirror the owner's; R4b — a staged
            // reopen can land before the publish, so the opens' count goes too.
            self.pipeline
                .publish_staged_video_info(payload, opens_epoch);
        }
    }
}

/// The tick moved the target: the old pump's AIMD line, at its INFO and with
/// its fields, under the stage's name.
fn note_moved(
    session_id: ObjectId,
    codec_label: &'static str,
    applied: AppliedBitrate,
    stepped: &crate::encode::controller::Stepped,
) {
    // #5008 review m5: the old pump's line at its level and with its fields
    // (`peer.rs`, "FFmpeg DC pump set_bitrate (AIMD)"), so FR-148's timeline
    // (`scripts/rc-path-timeline.cjs`, the `target` kind) reads both arms.
    tracing::info!(
        %session_id,
        codec_label,
        ceiling_bps = stepped.ceiling_bps,
        target_bps = applied.bps, why = %applied.why,
        deferred = stepped.deferred,
        "FR-135 R8: set_bitrate (AIMD)"
    );
}

/// FR-148's `DeliverySampler` as the controller's [`Path`].
struct DeliveryPath<'a> {
    d: &'a mut crate::media_delivery::DeliverySampler,
    pc: &'a RTCPeerConnection,
    session_id: ObjectId,
    since: &'a mut crate::media_inflight::SendWaitSince,
}

impl Path for DeliveryPath<'_> {
    fn gate(&mut self, governor: &mut RateGovernor, constrained: bool, byte_gate: bool) {
        self.d
            .gate(self.pc, governor, self.session_id, constrained, byte_gate);
    }
    fn holds(&mut self) -> bool {
        // FR-148 D46 — the budget's own hold, only where the budget acts
        // (`on`, lab only); its byte gate is the plan's triple otherwise.
        self.d.budget_switch() == crate::media_inflight::Mode::On && self.d.shuts()
    }
    fn note_gate(&mut self, full: bool, ledger: bool) {
        self.d.note_gate(full, ledger);
    }
    fn on_skip(
        &self,
        grace: bool,
        at: Instant,
        governor: &mut RateGovernor,
    ) -> Option<AppliedBitrate> {
        self.d.on_skip_at(grace, at, |s| governor.on_gate_skip(s))
    }
    fn on_frame(&mut self, governor: &mut RateGovernor, maxrate_bps: Option<u32>) {
        self.d.on_frame_rate(self.pc, governor, maxrate_bps);
    }
    fn on_handed(&mut self, handed: u64, key: bool) {
        if handed > 0 {
            self.d.on_handed(handed);
        }
        if key {
            self.d.note_key_frame();
        }
    }
    fn note_full(&mut self) {
        self.d.note_full();
    }
    fn send_wait_ms(&mut self) -> (f64, Option<f64>) {
        let wait = self.d.send_wait();
        (wait.max_ms(), self.since.avg_ms(wait))
    }
}

/// The lock overlay as a stage's frame source, for every codec's session: while
/// the lock holds, what the stage encodes is the overlay (`lock_overlay::over`,
/// the pumps' one gate), at a take and at a keepalive alike. `holds` is the
/// shell's: an atomic store from the lock watch at every event and tick, so the
/// stage's pass takes no lock. The key frame at an edge is the shell's ask
/// (`ShellState::key_frame_sources`), never this source's.
pub(super) struct LockOverlay<F> {
    pub(super) inner: F,
    pub(super) holds: Arc<AtomicBool>,
    /// The capture the overlay stands in for, while the overlay is what this
    /// source last handed: an unlock onto a still screen re-feeds it. `None`
    /// once a capture is handed as it is. Moved here, never copied.
    pub(super) beneath: Option<Arc<crate::capture::Frame>>,
}

/// `inner` under the lock overlay, as `lock` reads now, and the store the
/// session's hooks keep. The overlay's bench switch is read here, before the
/// stage's thread starts (`lock_overlay::warm`).
pub(super) fn under_lock<F: FrameSource>(
    inner: F,
    lock: &tokio::sync::watch::Receiver<crate::lock_state::Observed>,
) -> (LockOverlay<F>, Arc<AtomicBool>) {
    crate::lock_overlay::warm();
    let holds = Arc::new(AtomicBool::new(lock.borrow().holds()));
    let source = LockOverlay {
        inner,
        holds: Arc::clone(&holds),
        beneath: None,
    };
    (source, holds)
}

impl<F: FrameSource> FrameSource for LockOverlay<F> {
    fn take(&mut self, deadline: Instant) -> Taken {
        match self.inner.take(deadline) {
            Taken::Frame(frame, at, motion) => {
                let holds = self.holds.load(Ordering::Relaxed);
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
        let holds = self.holds.load(Ordering::Relaxed);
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

/// Sets the stage's stop flag when the shell ends, however it ends (a
/// session's teardown aborts the task).
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The followers' fan-out task (`media_share::FanOutSink`), aborted when the
/// session's media ends however it ends: a session's teardown aborts the
/// caller's task mid-`run`, and the pipeline's drop (which detaches the
/// followers so they re-dispatch) must not wait for the stage's thread to let
/// go of its end of the queue.
pub(crate) struct FanOutTask(pub tokio::task::JoinHandle<()>);

impl Drop for FanOutTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// FR-135 R8 (#5003, review M1) — whether a session its paths put on
/// `encode_stage` stays on the FFmpeg data-channel pump's own loop. The one
/// point that decides it also says so, once at INFO and in the session's
/// `rc:media-plan` (`encode_stage` out of `new`, `encode_stage:<why>` into
/// `refused`), so the viewer and a field read see the arm the session runs;
/// a pair reads the heartbeat's own `encode_stage` (`scripts/rc-pair.cjs`).
/// `stands`: the capture stage, both `bg_rebuild` knobs, R7's sink.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn refused(
    session_id: ObjectId,
    codec_label: &'static str,
    stands: (bool, bool, bool),
) -> bool {
    let (capture_stage, bg_rebuild, dc_sink) = stands;
    let Some(why) = crate::media_paths::encode_stage_refusal(capture_stage, bg_rebuild, dc_sink)
    else {
        return false;
    };
    info!(%session_id, codec_label, why, "FR-135 R8: encode_stage refused — the FFmpeg DC pump's own loop runs");
    crate::media_plan::path_refused(session_id, crate::media_paths::MediaPath::EncodeStage, why);
    true
}

/// What the old pump did as it ended on a stopped capture, for the caller to
/// run once [`run`] has returned and the stage's thread is told to stop. Every
/// other end, `run` has already said in full (its line, `rc:media-plan`).
///
/// - FR-93 P6c — the person at the screen stopped the share: the session ends
///   as their Disconnect does, the followers' first, and the capture is never
///   reopened. Never returns: the session's teardown aborts the caller.
/// - FR-135 R4b (§6.9) — the capture stage's `Stopped`: the viewers are told
///   why (FR-80), every follower too, and the plan says so.
pub(crate) async fn after_exit(
    why: &ExitWhy,
    session_id: ObjectId,
    control_dc: &Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pipeline: &crate::media_share::Pipeline,
    rc_sessions: &crate::rc_sessions::RcSessionRegistry,
) {
    let ExitWhy::CaptureStopped(e) = why else {
        return;
    };
    if crate::capture::stopped_at_screen(e) {
        match super::end_stopped_at_screen(session_id, rc_sessions, Some(pipeline)).await {}
    }
    let reason = crate::capture::stage::stopped_reason(e);
    super::spawn_capture_unavailable_notice(session_id, Arc::clone(control_dc), reason.clone());
    pipeline.tell_unavailable(&reason);
    crate::media_plan::capture_stopped(session_id, &reason);
}

/// The shell's task: events in the stage's order, the tick, and the plan after
/// each wake. Returns why the stage ended, after `rc:media-plan` has it.
pub(crate) async fn run<H: ShellHooks>(
    mut st: ShellState,
    mut hooks: H,
    mut events: tokio::sync::mpsc::Receiver<StageEvent>,
) -> ExitWhy {
    let _stop = StopOnDrop(Arc::clone(&st.stop));
    debug_assert_eq!(
        st.codec_label,
        hooks.codec_label(),
        "the shell and its hooks name one codec"
    );
    let mut tick = tokio::time::interval(SHELL_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ticked = Instant::now();
    // The stage reads a plan from its first pass on.
    st.publish(&hooks);
    // Review m1: the stage's last word is `Exited`, sent blocking. A channel
    // that closes without it is a stage thread that unwound (a panic in the
    // pass or in FFI under it): a fault the viewer is told, never a stop.
    let mut unwound = false;
    let why = 'run: loop {
        let due = tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else {
                    unwound = true;
                    break 'run ExitWhy::EncoderFault(STAGE_UNWOUND.to_string());
                };
                if let Some(why) = st.on_event(ev, &mut hooks) {
                    break 'run why;
                }
                // The rest of the batch, before any await, at most
                // `EVENT_BATCH` in all: then the plan, and the tick's turn.
                for _ in 1..EVENT_BATCH {
                    let Ok(ev) = events.try_recv() else {
                        break;
                    };
                    if let Some(why) = st.on_event(ev, &mut hooks) {
                        break 'run why;
                    }
                }
                // #5377 — by the clock: `select!` draws which branch it polls
                // first, and an interval not polled since its last tick is not
                // armed, so a full channel took two due turns in three.
                let due = ticked.elapsed() >= SHELL_TICK;
                if due {
                    tick.reset();
                }
                due
            }
            _ = tick.tick() => true,
        };
        if due {
            ticked = Instant::now();
            st.on_tick(&mut hooks).await;
        }
        st.key_frame_sources();
        st.publish(&hooks);
    };
    let (session_id, codec_label) = (st.session_id, st.codec_label);
    match &why {
        ExitWhy::EncoderFault(e) if unwound => {
            tracing::error!(%session_id, codec_label, error = %e, "FR-135 R8: the encode stage's thread ended without a word — ending the session's media");
            crate::media_plan::encoder_fault(session_id, e);
        }
        ExitWhy::EncoderFault(e) => {
            warn!(%session_id, codec_label, error = %e, "FR-135 R8: the encoder failed past its rebuilds — ending the session's media");
            crate::media_plan::encoder_fault(session_id, e);
        }
        ExitWhy::NoEncoder(e, trail) => {
            warn!(%session_id, codec_label, error = %e, "FR-135 R8: no encoder opened — ending the session's media");
            crate::media_plan::no_encoder(session_id, e, &trail.take());
        }
        ExitWhy::SinkClosed => {
            warn!(%session_id, codec_label, "FR-135 R8: the sink's task gone — ending the session's media");
        }
        ExitWhy::CaptureStopped(e) => {
            warn!(%session_id, codec_label, error = %e, "FR-135 R8: the capture stopped — ending the session's media");
        }
        ExitWhy::Stopped => {
            info!(%session_id, codec_label, "FR-135 R8: the encode stage stopped");
        }
    }
    hooks.on_exit(&why, &mut st);
    why
}

/// FR-167 R8 part 1 (#5008, M6) — the shell's own proofs.
#[cfg(test)]
mod m6_tests;
