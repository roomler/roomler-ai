// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 — the FFmpeg data-channel session's part of the session shell
//! (`peer::encode_stage`): what `media_pump_ffmpeg_dc` keeps beside the rate
//! law, moved as it was, step for step, each at the event that carries its
//! input (#5003 Q-C).
//!
//! | The old pump's step | Here |
//! |---|---|
//! | FR-119's grant: the decision, the capture's pace, the GPU clock pin | `on_encoded` (`fps_step`), every frame with a live encoder |
//! | FR-119's trial verdict and its cache write | `on_encoded`, a real frame |
//! | FR-119's pause on a gate skip, a drain, a viewer skip | `on_gate_skip`, `on_dropped` |
//! | FR-119's pace after an adoption; a refused frame rate | `on_adopted`, `on_replacement_failed` |
//! | FR-119's answer told (`rc:video-info`, `rc:media-plan`) | `on_tick` |
//! | Idle refine's area leg and the settle gate's count, at the capture | `on_captured` |
//! | The settle key frame and idle refine's keepalive tick | `on_captured`, a keepalive |
//! | Idle refine's bytes leg and its quiet tick | `on_encoded`, a real frame |
//! | The QP fold (P8 Phase 5) | `on_encoded` |
//! | The lock overlay | `on_encoded` and `on_tick` store the lock for `LockOverlay`, the stage's source |
//! | FR-35's pair memory step | `on_viewer_window` |
//! | FR-35 P3's opener grace line and its measure | `on_grace_ended` |
//! | The heartbeat: the governor's encode-pressure step (rc.186), the line, FR-148's plan and heartbeat | `heartbeat`, on the stage's 2 s window |
//!
//! ⚠️ Two of these land one step later than on the old pump, because the
//! stage encodes before the shell hears of the frame: the settle key frame
//! (rc.187) rides the keepalive after the first one of a settle, 60 ms on,
//! not the first; and idle refine's lift reaches the stage in the next plan,
//! not in the keepalive frame that decided it. Both re-encode a still screen,
//! so the picture is the same.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::FfmpegDcCodec;
use super::encode_stage::{ShellHooks, ShellState};
use crate::capture::stage::Motion;
use crate::encode::controller::{GraceEnded, Stepped};
use crate::encode::rate_profile::{IdleRefine, SettleKeyframeGate};
use crate::encode::stage::{
    BackendFacts, Built, DropWhy, Encoded, GateSkip, Replaced, StageWindow,
};

/// FR-119 — what the last grant decision was taken on: the ask, the viewer's
/// refresh, the base rate, the transport, the capture backend and its
/// screen's refresh, the encoder and its dims (the old pump's `FpsDecidedOn`).
type FpsDecidedOn = (
    Option<u32>,
    Option<u32>,
    u32,
    bool,
    &'static str,
    Option<u16>,
    &'static str,
    (u32, u32),
);

/// FR-119 — decided again when any input moves, and once a second for the
/// pipe's belief (the old pump's `FPS_DECIDE_EVERY`).
const FPS_DECIDE_EVERY: Duration = Duration::from_secs(1);

/// The heartbeat's clock (the old pump's `HEARTBEAT_INTERVAL`): the stage's
/// window closes on it, and the shared-pipeline seconds count by it.
const HEARTBEAT_SECS: u64 = 2;

/// FFmpeg's hooks. Built by the switch in `media_pump_ffmpeg_dc` from the
/// pump's own setup, so both arms start a session from the same state.
pub(super) struct FfmpegHooks {
    pub(super) codec: FfmpegDcCodec,
    pub(super) session_id: ObjectId,
    pub(super) codec_label: &'static str,
    // FR-119 P2b-2 — the frame-rate grant.
    pub(super) fps_state: Option<crate::encode::frame_rate::RateState>,
    pub(super) fps_cache: Option<(PathBuf, crate::encode::caps_cache::CacheKey)>,
    pub(super) fps_deny: Vec<(String, u32)>,
    pub(super) viewer_hz_cap: bool,
    pub(super) fps_decided_on: Option<FpsDecidedOn>,
    pub(super) fps_decided_at: Instant,
    pub(super) fps_told: Option<(crate::encode::frame_rate::Answer, bool, Option<u16>)>,
    pub(super) high_rate_pin: Option<crate::gpu_clock::HighRateGuard>,
    // P7 / P8a / rc.187 — idle refine and the settle key frame.
    pub(super) idle_refine: IdleRefine,
    pub(super) settle_kf: SettleKeyframeGate,
    pub(super) relay_idr_thrift: bool,
    /// FR-59 P5 — the remembered seed, for the cap's detail.
    pub(super) rate_seed: Option<u32>,
    // FR-35 / FR-148 — the pair memory (written when it drops, at the
    // session's end) and the path probe.
    pub(super) pair_memory: crate::media_pair_memory::PumpMemory,
    pub(super) probe: crate::media_probe::Probe,
    pub(super) seed_age: Option<Duration>,
    pub(super) rate_hi_bps: u32,
    pub(super) opener_bytes: Arc<AtomicU64>,
    pub(super) opener_wait_us_max: Arc<AtomicU64>,
    // The heartbeat's inputs.
    pub(super) stats_now: mpsc::Sender<ObjectId>,
    pub(super) send_errors: Arc<AtomicU64>,
    /// R7's sink, read lock-free (the data channel's `ordered()`).
    pub(super) sink_facts: crate::media_sink::SinkFacts,
    /// Whether the lock holds, for the stage's overlay (`encode_stage::LockOverlay`).
    pub(super) overlay: Arc<AtomicBool>,
    pub(super) pace_capture: bool,
    pub(super) counts: Counts,
}

/// What the heartbeat counts that the stage's window does not carry, and the
/// window's own counts summed (the old pump's line carries session totals).
#[derive(Default)]
pub(super) struct Counts {
    frames_captured: u64,
    frames_empty: u64,
    dims_swaps: u64,
    dc_unopen_drops: u64,
    frames_dropped_backpressure: u64,
    frames_skipped_backpressure: u64,
    settle_kf_suppressed: u64,
    /// Σ qp, max qp, count (P8 Phase 5), this window.
    qp: (u64, i32, u64),
    last_paced_logged: Option<Option<u32>>,
    readback_base: (u64, u64),
    /// The capture-time judge of the frame being stepped: (the area leg
    /// judged it, it was significant), read by the bytes leg and the quiet
    /// tick after its encode.
    judged: (bool, bool),
}

impl FfmpegHooks {
    /// P7 — whether idle refine may lift the cap now: a cap below native is
    /// clamping, the plan left the resolution at Native (an explicit pick is
    /// the user's), every cap-contributing dial allows it (P7b), and no
    /// slow-link profile is in force (FR-59 P8). From the same dims plan the
    /// stage executes (P8b).
    fn refine_eligible(&self, st: &ShellState, has_frame: bool) -> bool {
        let plan = crate::encode::policy::plan_dims(&st.dims_inputs(self.idle_refine.refined()));
        has_frame
            && plan.capped_below_native
            && plan.user_native
            && st
                .pipeline
                .merged_refine_eligible(st.priority.load(Ordering::Relaxed), st.constrained)
            && st.slow_link_cap.is_none()
    }

    /// The lock watch, read on the shell's side for the stage's overlay, at each
    /// encoded frame and each tick, as VP9's hooks read it.
    fn overlay(&self, st: &ShellState) {
        let holds = st.lock_state_rx.borrow().holds();
        self.overlay.store(holds, Ordering::Relaxed);
    }

    /// rc.187 and P7 on a keepalive re-feed (the old pump's keepalive arm).
    fn on_keepalive(&mut self, st: &mut ShellState) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        let now = Instant::now();
        // rc.187 (burst-gated) — the first keepalive after a real motion
        // burst asks a key frame, so a settled screen lands as an IDR any
        // viewer can decode alone. FR-10 — not on a thrifty constrained
        // session; the gate is still consumed, so the episodes count alike.
        if let Some(burst) = self.settle_kf.should_fire_on_settle(now) {
            if st.constrained && self.relay_idr_thrift {
                self.counts.settle_kf_suppressed += 1;
            } else {
                st.ask_key_frame(crate::media_window::IdrCause::Settle);
                info!(
                    %session_id,
                    codec_label,
                    burst,
                    "idle-settle keyframe (motion burst ended)"
                );
            }
        }
        // P7 — the idle-refine tick, on the same plan's terms as the stage's.
        let (nw, nh) = st.native();
        let eligible = self.refine_eligible(st, nw > 0);
        if let Some(flip) = self.idle_refine.on_keepalive(eligible, st.constrained, now) {
            info!(
                %session_id,
                codec_label,
                ?flip,
                native_w = nw,
                native_h = nh,
                "idle refine: scene settled — lifting resolution cap \
                 (crisp native IDR incoming)"
            );
        }
    }

    /// FR-119 P2b-2 — the grant's decision, the capture's pace and the GPU
    /// clock pin, on every frame with a live encoder (the old pump's step
    /// before its encode). The capture runs at the lower of what the grant
    /// wants and what the live encoder was built for; a move up waits for the
    /// replacement the plan asks (`want_fps`).
    fn fps_step(&mut self, st: &mut ShellState) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        let Some(live) = st.controller.live else {
            return;
        };
        let refined = self.idle_refine.refined();
        let Some(state) = self.fps_state.as_mut() else {
            return;
        };
        let enc_dims = live.dims;
        let asked = st.pipeline.merged_fps_ask(st.viewer_report.fps_ask());
        // FR-135 R2 — `None` with the cap off.
        let viewer_hz = self
            .viewer_hz_cap
            .then(|| st.pipeline.merged_viewer_hz(st.viewer_report.viewer_hz()))
            .flatten();
        let on = (
            asked,
            viewer_hz,
            st.base_fps,
            st.constrained,
            st.capturer.backend(),
            st.capturer.refresh_hz(),
            live.name,
            enc_dims,
        );
        if self.fps_decided_on != Some(on) || self.fps_decided_at.elapsed() >= FPS_DECIDE_EVERY {
            self.fps_decided_on = Some(on);
            self.fps_decided_at = Instant::now();
            let base_fps = st.base_fps;
            let constrained = st.constrained;
            let above = asked.filter(|&a| a > base_fps);
            let (native_w, native_h) = st.native();
            let dims_plan = crate::encode::policy::plan_dims(&st.dims_inputs(refined));
            let user_pick = matches!(
                dims_plan.reason,
                crate::encode::policy::RungReason::UserPick
            );
            let dial_pct = crate::encode::dial_rate_factor_pct(st.priority.load(Ordering::Relaxed));
            let encode_factor = st.controller.governor.encode_factor();
            let cell_444 = st.cell_444;
            // The ceiling at a rate (P2b-18), by the chain the replacement
            // opens at.
            let ceiling_at = |a: u32| {
                crate::encode::policy::rate_plan(
                    enc_dims.0,
                    enc_dims.1,
                    native_w,
                    native_h,
                    a,
                    constrained,
                    codec_label,
                    cell_444,
                    encode_factor,
                    user_pick,
                    dial_pct,
                )
                .ceiling_bps
            };
            let capacity_bps = st.controller.governor.belief_bps(Instant::now()).2;
            let ceiling_at_ask = above.map(ceiling_at);
            let refresh_hz = st.capturer.refresh_hz();
            let class = crate::encode::frame_rate::ClassKey {
                backend: st.capturer.backend().to_string(),
                // P2b-3 — unknown is 0, and decides nothing.
                refresh_hz: refresh_hz.unwrap_or(0),
                encoder: live.name.to_string(),
                long_edge: crate::encode::frame_rate::long_edge_bucket(enc_dims.0, enc_dims.1),
                fps: asked.unwrap_or(base_fps),
            };
            let fps_deny = &self.fps_deny;
            let inputs = crate::encode::frame_rate::GrantInputs {
                asked,
                cap: base_fps,
                constrained,
                refresh_hz,
                viewer_hz,
                rates: crate::encode::frame_rate::rate_facts(
                    asked,
                    base_fps,
                    |r| crate::encode::frame_rate::fps_denied(fps_deny, live.name, r),
                    |r| crate::encode::frame_rate::pipe_covers(capacity_bps, ceiling_at(r)),
                ),
            };
            if state.decide_with_retry(inputs, class, st.viewer_report.take_retrial()) {
                // P2b-12 — the decision's refusal and the two numbers the
                // pipe condition compared.
                info!(
                    %session_id,
                    codec_label,
                    ?asked,
                    base_fps,
                    want = state.want(),
                    refused = ?state.decided_refusal(),
                    ?capacity_bps,
                    ?ceiling_at_ask,
                    backend = st.capturer.backend(),
                    encoder = live.name,
                    "FR-119: frame rate decided"
                );
            }
        }
        let pace = state.want().min(live.fps);
        if pace != st.target_fps {
            st.capturer.set_target_fps(pace);
            st.target_fps = pace;
            state.running_at(pace);
        }
        // P2b-16 — above 60 an NVENC session holds the GPU clock pin from the
        // moment the grant wants the rate.
        crate::gpu_clock::hold_high_rate(
            &mut self.high_rate_pin,
            state.want() > crate::gpu_clock::HIGH_RATE_ABOVE_FPS && live.name.contains("nvenc"),
        );
    }
}

impl ShellHooks for FfmpegHooks {
    fn codec_label(&self) -> &'static str {
        self.codec_label
    }
    fn wire_codec(&self) -> &'static str {
        self.codec.wire_codec()
    }
    fn wire_chroma(&self) -> &'static str {
        self.codec.wire_chroma()
    }
    fn delivery_pump(&self) -> crate::media_delivery::Pump {
        crate::media_delivery::Pump::FfmpegDc
    }
    fn profile_fps(&self, constrained: bool) -> u32 {
        super::ffmpeg_target_fps(constrained)
    }
    fn want_fps(&self, target_fps: u32) -> u32 {
        self.fps_state.as_ref().map_or(target_fps, |s| s.want())
    }
    fn opened_fps(&self, target_fps: u32) -> Option<u32> {
        // FR-119 records its own answer (`media_plan::fps_answer`).
        self.fps_state.is_none().then_some(target_fps)
    }
    fn video_info_fps(&self, refresh_hz: Option<u16>) -> Option<String> {
        // FR-119 P1 — what the stream runs at, the viewer's ask if refused,
        // whether a trial runs, and (R2) the screen's refresh.
        self.fps_state
            .as_ref()
            .map(|s| s.video_info_fields() + &crate::encode::frame_rate::refresh_field(refresh_hz))
    }
    fn cap_detail(&self, reason: &str) -> Option<String> {
        match reason {
            "slow-link-cap" => self
                .rate_seed
                .map(|s| format!("remembered {} kbps", s / 1000)),
            _ => None,
        }
    }
    fn refined(&self) -> bool {
        self.idle_refine.refined()
    }

    fn on_captured(
        &mut self,
        real: bool,
        motion: &[Motion],
        damage_pm: Option<u32>,
        st: &mut ShellState,
    ) {
        if !real {
            self.counts.judged = (false, false);
            self.on_keepalive(st);
            return;
        }
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        // Motion continues: the settle gate counts the episode.
        self.settle_kf.note_real_frame();
        // P8a — the area leg, once per capture at the capture (R4b: a staged
        // frame stands for every capture since the last take).
        self.counts.judged = if !motion.is_empty() {
            let area_judged = motion.iter().all(|m| m.area_pm.is_some());
            let significant = crate::capture::stage::replay_motion(
                &mut self.idle_refine,
                motion,
                |flip, area_pm| {
                    info!(
                        %session_id,
                        codec_label,
                        ?flip,
                        area_pm,
                        "idle refine: motion burst (damage area) — restoring resolution cap"
                    );
                },
            );
            (area_judged, significant)
        } else if let Some(area_pm) = damage_pm {
            let mut significant = false;
            if self.idle_refine.area_major(area_pm) {
                significant = true;
                if let Some(flip) = self
                    .idle_refine
                    .note_real_frame_area(Instant::now(), area_pm)
                {
                    info!(
                        %session_id,
                        codec_label,
                        ?flip,
                        area_pm,
                        "idle refine: motion burst (damage area) — restoring resolution cap"
                    );
                }
            }
            (true, significant)
        } else {
            (false, false)
        };
    }

    fn on_encoded(&mut self, ev: &Encoded, stepped: &Stepped, st: &mut ShellState) {
        let _ = stepped;
        self.overlay(st);
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        if ev.shed > 0 {
            self.counts.frames_dropped_backpressure += u64::from(ev.shed);
        }
        self.fps_step(st);
        // FR-119 P2b-2 — a trial judges every real frame that left the
        // encoder, at its capture time and with its encode time.
        if ev.real
            && let Some(state) = self.fps_state.as_mut()
            && let Some((class, verdict)) = state.frame(ev.capture_us, ev.encode_us)
        {
            info!(
                %session_id,
                codec_label,
                ?class,
                ?verdict,
                want = state.want(),
                measured = ?state.concluded(),
                "FR-119: the rate-class trial concluded"
            );
            if let Some((path, key)) = self.fps_cache.clone() {
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = crate::encode::fps_class_cache::record(
                        &path,
                        &key,
                        class,
                        verdict,
                        crate::encode::caps_cache::now_unix(),
                    ) {
                        warn!(%e, "FR-119: the rate-class verdict was not saved; the next session tries the class again");
                    }
                });
            }
        }
        // P8 Phase 5 — the encoder's QP reports, into the window.
        let qp = &mut self.counts.qp;
        qp.0 += ev.qp.0;
        qp.1 = qp.1.max(ev.qp.1);
        qp.2 += ev.qp.2;
        if !ev.real {
            return;
        }
        // P7c — the bytes leg, post-encode, on the frame's wire cost against
        // the rung-scaled floor; a frame the area leg judged never notes twice.
        let (area_judged, mut significant) = self.counts.judged;
        if !area_judged {
            let wire_bytes = ev.bytes;
            let encode_area = u64::from(ev.dims.0) * u64::from(ev.dims.1);
            if self.idle_refine.bytes_significant(wire_bytes, encode_area) {
                significant = true;
                if let Some(flip) =
                    self.idle_refine
                        .note_real_frame(Instant::now(), wire_bytes, encode_area)
                {
                    info!(
                        %session_id,
                        codec_label,
                        ?flip,
                        wire_bytes,
                        encode_area,
                        "idle refine: motion burst — restoring resolution cap"
                    );
                }
            }
        }
        // The QUIET tick — a real frame neither leg counted is stillness.
        if !significant {
            let eligible = self.refine_eligible(st, ev.dims.0 > 0);
            if let Some(flip) =
                self.idle_refine
                    .on_keepalive(eligible, st.constrained, Instant::now())
            {
                let (native_w, native_h) = st.native();
                info!(
                    %session_id,
                    codec_label,
                    ?flip,
                    native_w,
                    native_h,
                    "idle refine: scene quiet (signal) — lifting resolution cap \
                     (crisp native IDR incoming)"
                );
            }
        }
    }

    fn on_gate_skip(&mut self, ev: &GateSkip, st: &mut ShellState) {
        let _ = (ev, st);
        self.counts.frames_skipped_backpressure += 1;
        // FR-119 P2b-2 — a frame not taken for the link is no evidence about
        // this host's rate.
        if let Some(state) = self.fps_state.as_mut() {
            state.pause();
        }
    }

    fn on_dropped(&mut self, why: DropWhy, st: &mut ShellState) {
        let _ = st;
        match why {
            // rc.97 — the controller asked the key frame.
            DropWhy::NotOpen => self.counts.dc_unopen_drops += 1,
            // FR-119 P2b-2 — a drained or a viewer-skipped frame is no
            // evidence about this host's rate either.
            DropWhy::Drain | DropWhy::ViewerSkip => {
                if let Some(state) = self.fps_state.as_mut() {
                    state.pause();
                }
            }
            DropWhy::Stale | DropWhy::NoEncoder | DropWhy::SinkFull => {}
        }
    }

    fn on_built(&mut self, b: &Built, st: &mut ShellState) {
        let _ = b;
        // FR-119 P2b-2 — opened at the capture's pace.
        if let Some(state) = self.fps_state.as_mut() {
            state.running_at(st.target_fps);
        }
    }

    fn on_adopted(&mut self, kind: Replaced, facts: &BackendFacts, st: &mut ShellState) {
        if kind == Replaced::Rate {
            return;
        }
        // FR-119 P2b-2 — going up, the capture's pace follows only now, never
        // above what the grant still wants.
        if let Some(state) = self.fps_state.as_mut() {
            let pace = facts.fps.min(state.want());
            if pace != st.target_fps {
                st.capturer.set_target_fps(pace);
                st.target_fps = pace;
            }
            state.running_at(st.target_fps);
        }
    }

    fn on_replacement_failed(&mut self, kind: Replaced, refused: bool, st: &mut ShellState) {
        // FR-119 P2b-2 — a replacement at another frame rate that did not
        // open: that rate is out for the session, and the grant steps down.
        // A dims replacement carries the wanted rate too (the old pump's
        // `fps_move`).
        if refused || kind == Replaced::Rate {
            return;
        }
        let live_fps = st.controller.live.map(|l| l.fps);
        let Some(state) = self.fps_state.as_mut() else {
            return;
        };
        let opened_fps = state.want();
        let fps_move = kind == Replaced::Fps || live_fps.is_some_and(|f| f != opened_fps);
        if fps_move && state.open_failed() {
            warn!(
                session_id = %self.session_id,
                codec_label = self.codec_label,
                opened_fps,
                "FR-119: the replacement at the granted rate did not open — that rate is out for this session, and the grant steps down"
            );
        }
    }

    fn on_viewer_window(&mut self, st: &mut ShellState) {
        // FR-35 — the pair memory's step, on each viewer window.
        self.pair_memory
            .window(&st.controller.governor, st.constrained);
    }

    fn on_grace_ended(&mut self, ended: &GraceEnded, maxrate_bps: u32, st: &mut ShellState) {
        // FR-35 P3 — what the send task saw of the opening burst, into the
        // pair memory's next step (FR-79 V2/V4: the measurement only).
        let bytes = self.opener_bytes.load(Ordering::Relaxed);
        let wait_us = self.opener_wait_us_max.load(Ordering::Relaxed);
        let measured = st.controller.governor.blocked_send_bps(Instant::now());
        let target = measured.unwrap_or(0).min(self.rate_hi_bps.max(1));
        if st.constrained {
            let skipped =
                crate::media_probe::opener_measured(&self.probe, &self.pair_memory, target);
            info!(
                session_id = %self.session_id,
                codec_label = self.codec_label,
                opener_bytes = bytes,
                opener_wait_max_ms = wait_us / 1000,
                opener_maxrate_bps = maxrate_bps,
                opener_measured_bps = ?measured,
                growth_target_bps = target,
                grace_soft_stalls = ended.soft_stalls,
                grace_bp_skips = ended.bp_skips,
                opener_skipped = skipped.map(tracing::field::display),
                "FR-35 opener grace over — the opening burst sized the pair memory's next step"
            );
        }
    }

    fn on_retarget(&mut self, target_fps: u32, st: &mut ShellState) {
        let _ = st;
        if let Some(state) = self.fps_state.as_mut() {
            state.running_at(target_fps);
        }
    }

    fn on_tick(&mut self, st: &mut ShellState) {
        self.overlay(st);
        // FR-119 P1 — a new answer re-sends `rc:video-info`, which carries it;
        // R2 — asked to granted, for the plan.
        if let Some(state) = self.fps_state.as_ref() {
            let told = Some((
                state.answer(),
                state.trial_running(),
                st.capturer.refresh_hz(),
            ));
            if told != self.fps_told {
                self.fps_told = told;
                st.video_info_sent = false;
                let answer = state.answer();
                crate::media_plan::fps_answer(
                    self.session_id,
                    answer.fps,
                    answer.refused.map(|(asked, why)| (asked, why.wire())),
                );
            }
        }
    }

    fn heartbeat(&mut self, w: &StageWindow, st: &mut ShellState) {
        let (session_id, codec_label) = (self.session_id, self.codec_label);
        let now = Instant::now();
        let c = &mut self.counts;
        c.frames_captured += w.frames_captured;
        c.frames_empty += w.frames_empty;
        c.dims_swaps += u64::from(w.dims_swaps);
        let window_frames = w.frames_encoded.max(1);
        let avg_capture_ms = (w.phases.capture_us / window_frames) as f64 / 1000.0;
        let avg_scale_ms = (w.phases.scale_us / w.scale_ops.max(1)) as f64 / 1000.0;
        let avg_encode_ms = (w.phases.encode_us / window_frames) as f64 / 1000.0;
        let avg_send_ms = (w.phases.send_us / window_frames) as f64 / 1000.0;
        let (send_wait_avg_ms, send_wait_max_ms) = st.delivery.send_wait().take().ms();
        let video_dc_ordered = self.sink_facts.ordered();
        let target_fps = st.target_fps;
        let plan_epoch = st.controller.plan().map_or(0, |p| p.epoch);
        let governor = &mut st.controller.governor;
        // rc.186 — the encode-pressure step off this window's encode time, and
        // the resolution tier; P5 (FR-1): the FFmpeg loop is a hardware pump.
        if let Some(tier) = governor.heartbeat(avg_encode_ms as f32, true, target_fps, now) {
            info!(
                %session_id,
                codec_label,
                cap_long_edge = ?tier.cap_long_edge,
                ewma_encode_ms = tier.ewma_encode_ms,
                encode_factor = governor.encode_factor(),
                "encode-bound auto-downscale tier change"
            );
        }
        let paced_now = governor.paced_fps();
        if c.last_paced_logged != Some(paced_now) {
            c.last_paced_logged = Some(paced_now);
            info!(
                %session_id,
                codec_label,
                paced_fps = ?paced_now,
                target_fps,
                avg_encode_ms,
                "FFmpeg DC pump: cadence pace changed (fps-first HW relief)"
            );
        }
        // P8 Phase 4 — shared / mixed-dial pipeline seconds, on the owner.
        if st.pipeline.follower_count() > 0 {
            let own_target = *st
                .target_resolution
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mixed = st
                .pipeline
                .dials_mixed(st.priority.load(Ordering::Relaxed), own_target);
            crate::session_telemetry::counters(session_id)
                .note_shared_window(HEARTBEAT_SECS, mixed);
        }
        let avg_qp = (c.qp.2 > 0).then(|| (c.qp.0 / c.qp.2) as u32);
        let max_qp = (c.qp.2 > 0).then_some(c.qp.1);
        let backend = &w.backend;
        // R0 — a read with no reason says nothing about the session.
        if backend.input_gpu || !backend.input_reason.is_empty() {
            crate::media_plan::input_form(session_id, backend.input_gpu, backend.input_reason);
        }
        let media = st.media_window.as_mut().map(|m| m.take(now));
        let kf_asks = media
            .as_ref()
            .map(|_| crate::session_telemetry::counters(session_id).keyframe_asks());
        let viewer = media
            .as_ref()
            .and_then(|_| crate::session_telemetry::counters(session_id).take_viewer_window());
        let live = st.controller.live;
        let encoder = live.map_or("", |l| l.name);
        let capture_backend = st.capturer.backend();
        if crate::session_telemetry::counters(session_id).note_video(
            crate::session_telemetry::VideoForm {
                encoder,
                capture: capture_backend,
                input_path: backend.input_path,
                input_reason: backend.input_reason,
                chroma: if live.is_some_and(|l| l.chroma444) {
                    "yuv444"
                } else {
                    "yuv420"
                },
            },
        ) {
            let _ = self.stats_now.try_send(session_id);
        }
        let [avg_convert_ms, avg_upload_ms, avg_submit_ms, avg_drain_ms] = backend.stage_ms;
        let avg_readback_ms = match st.capturer.readback_totals() {
            Some(totals) => {
                let ms = crate::capture::readback_window_ms(totals, c.readback_base);
                c.readback_base = totals;
                ms
            }
            None => 0.0,
        };
        let constrained = st.constrained;
        let (width, height) = w.dims;
        info!(
            %session_id,
            codec_label,
            target_fps,
            constrained,
            target_bps = governor.applied_bps(), target_moves = %governor.take_moves(),
            width,
            height,
            encoder,
            frames_captured = c.frames_captured,
            frames_encoded = st.frames_encoded,
            frames_sent = st.frames_sent.load(Ordering::Relaxed),
            bytes_written = st.bytes_written.load(Ordering::Relaxed),
            send_errors = self.send_errors.load(Ordering::Relaxed),
            dc_unopen_drops = c.dc_unopen_drops,
            frames_dropped_backpressure = c.frames_dropped_backpressure,
            frames_skipped_backpressure = c.frames_skipped_backpressure,
            frames_empty = c.frames_empty,
            settle_kf_suppressed = c.settle_kf_suppressed,
            avg_capture_ms, avg_scale_ms, avg_encode_ms, avg_send_ms,
            avg_convert_ms, avg_upload_ms, avg_submit_ms, avg_drain_ms,
            avg_readback_ms, input_path = backend.input_path, input_reason = backend.input_reason,
            send_wait_avg_ms, send_wait_max_ms,
            learned_ceiling_bps = governor.learned_ceiling_bps(),
            send_stalls = st.controller.send_stalls,
            dc_ordered = ?video_dc_ordered,
            paced_fps = ?governor.paced_fps(),
            encode_factor = governor.encode_factor(),
            avg_qp = ?avg_qp,
            max_qp = ?max_qp,
            bytes_inflight = st.inflight.load(Ordering::Relaxed),
            goodput_bps = ?governor.blocked_send_bps(now),
            goodput_samples = ?governor.goodput_samples(),
            viewer_age_ms = ?governor.viewer_age().map(|(a, _)| a),
            viewer_age_floor_ms = ?governor.viewer_age().map(|(_, f)| f),
            viewer_age_implausible = governor.viewer_age_implausible(),
            age_split = ?governor.viewer_age_split(Some(send_wait_avg_ms)),
            pipe_state = ?governor.pipe_state().map(|s| s.as_str()),
            pipe_states = ?governor.pipe_state_counts(),
            evidence_rejected = ?governor.evidence_rejected(),
            pipe_belief = ?governor.belief_bps(now),
            pipe_belief_n = ?governor.belief_counts(),
            pipe_gap_stalls = governor.pipe_gap_stalls(),
            pipe_measured = ?governor.measured_bps(now, constrained),
            readings_refuted = governor.readings_refuted(),
            link_unoffered = governor.link_unoffered(),
            slow_link_floor_bps = ?governor.relieved_floor_bps(),
            prior_bps = ?governor.prior_bps(),
            link_stats = ?governor.link_stats(),
            inplace_rate = live.is_some_and(|l| l.rate_move.in_place()),
            rate_moves = backend.rate_moves,
            rebuilds = backend.rebuilds,
            swaps = backend.swaps,
            dims_swaps = c.dims_swaps,
            // FR-70 M3a's shadow plan has no second value to diverge from on
            // the stage: the plan IS the decision. Its epoch stays.
            plan_epoch,
            idr_count = backend.idr_count,
            reconfig_forces_idr = live.is_some_and(|l| l.rate_move.forces_idr()),
            apply_ms = w.phases.apply_us as f64 / 1000.0,
            apply_ms_max = w.apply_us_max as f64 / 1000.0,
            open_ms = w.phases.open_us as f64 / 1000.0,
            open_ms_max = w.open_us_max as f64 / 1000.0,
            iter_ms_max = w.iter_us_max as f64 / 1000.0,
            pump_stalls = w.stalled_passes,
            passes = w.passes,
            shadow_target_bps = ?governor.shadow_target_bps(),
            shadow_state = governor.shadow_state(),
            shadow_measured_bps = ?governor.shadow_measured_bps(),
            shadow_disagree_pct = ?governor.shadow_disagree_pct(),
            shadow_pauses = governor.shadow_pauses(),
            shadow_reason = governor.shadow_reason(),
            capture_backend = ?media.as_ref().map(|_| capture_backend),
            window_ms = ?media.as_ref().map(|m| m.window_ms),
            frames_keepalive = ?media.as_ref().map(|m| m.frames_keepalive),
            keepalive_bytes = ?media.as_ref().map(|m| m.keepalive_bytes),
            cap_to_handoff_ms = ?media.as_ref().map(|m| m.cap_to_handoff.counts()),
            cap_to_handoff_p50_ms = ?media.as_ref().and_then(|m| m.cap_to_handoff_p50_ms),
            cap_to_handoff_p95_ms = ?media.as_ref().and_then(|m| m.cap_to_handoff_p95_ms),
            handoff_gap_ms = ?media.as_ref().map(|m| m.handoff_gap.counts()),
            kf_ask_to_queued_ms = ?media.as_ref().map(|m| m.kf_ask_to_queued.counts()),
            kf_asks = ?kf_asks.map(|(asks, _)| asks),
            kf_asks_gapped = ?kf_asks.map(|(_, gapped)| gapped),
            idr_causes = ?media.as_ref().map(|m| m.idr_causes),
            dc_lock_ms = ?media.as_ref().map(|m| m.dc_lock.counts()),
            sink_wait_ms = ?media.as_ref().map(|m| m.sink_wait.counts()),
            maxrate_bps = ?media.as_ref().and(live.map(|l| l.maxrate_bps)),
            viewer_windows = ?viewer.map(|v| v.windows),
            viewer_dec_ms = ?viewer.and_then(|v| v.report.dec),
            viewer_paint_ms = ?viewer.and_then(|v| v.report.paint),
            viewer_fwd_ms = ?viewer.and_then(|v| v.report.fwd),
            viewer_backlog_ms = ?viewer.and_then(|v| v.report.backlog),
            viewer_arr_gap_ms = ?viewer.and_then(|v| v.report.arr_gap),
            viewer_gate_ms = ?viewer.and_then(|v| v.report.gate),
            viewer_chunk_gaps = ?viewer.and_then(|v| v.report.chunk_gaps),
            viewer_freezes = ?viewer.and_then(|v| v.report.freezes),
            viewer_painted = ?viewer.and_then(|v| v.report.painted),
            viewer_decoder_hw = ?viewer.and_then(|v| v.report.decoder_hw),
            chain_withheld = w.chain_withheld,
            capture_wait = self.pace_capture,
            capture_stage = true,
            // FR-135 R8, appended: this line came from the encode stage's
            // window (`encode_stage`), and the events the stage could not
            // hand over this session (a stage fault: zero on a healthy one).
            encode_stage = true,
            stage_events_lost = st.events_lost,
            "FFmpeg DC pump heartbeat (≈2s window)"
        );
        // FR-148 P3-3 / P0 — the plan as the probe reads it, and the
        // sampler's heartbeat.
        let pending =
            st.keyframe_requested.load(Ordering::Relaxed) || st.controller.flip_rebuild_pending();
        st.delivery.note_plan(crate::media_probe::session::Plan::of(
            constrained,
            st.controller.last_ceiling_bps,
            st.slow_link_cap.is_some(),
            pending,
            st.flip_tracker.pending(),
        ));
        st.delivery.heartbeat(
            &st.pc,
            session_id,
            &mut st.controller.governor,
            self.seed_age,
        );
        c.qp = (0, 0, 0);
    }
}

/// FR-167 D33 row 5 (R10b) — the stage's open for this session. With
/// `cell_table` on, the session's binding holds its FFmpeg rows
/// (`cell_table::bound`), and each open walks them in the cascades' order
/// (`bound::ffmpeg_order`), one named open a row; off, or for a session that
/// holds none, `codec`'s cascade as before. Built where the pump builds the
/// stage's opener, so the pump reads one call either way.
pub(super) fn open_fn(
    session_id: ObjectId,
    codec: FfmpegDcCodec,
) -> crate::encode::stage_ffmpeg::OpenFn {
    use crate::encode::cell_table::{self, Attempt, Family};
    let Some(rows) = cell_table::bound::rows(session_id, Family::Ffmpeg) else {
        return Box::new(move |w, h, fps, bps, cq, c444, constr, pref| {
            codec.open(w, h, fps, bps, cq, c444, constr, pref)
        });
    };
    info!(
        %session_id,
        rows = ?rows.iter().map(|r| r.id.wire()).collect::<Vec<_>>(),
        "FR-167 D33: the encode stage opens the session's binding, by rows"
    );
    Box::new(move |w, h, fps, bps, cq, c444, constr, pref| {
        let order = cell_table::bound::ffmpeg_order(&rows, c444, pref);
        cell_table::bound::open_rows(&order, |row| {
            let Some(name) = row.ffmpeg_name else {
                return Err(Attempt::Refused {
                    error: format!("{} names no FFmpeg encoder", row.id.wire()),
                });
            };
            let chroma444 = row.chroma == roomler_ai_remote_control::models::ChromaFormat::Yuv444;
            crate::encode::ffmpeg::FfmpegEncoder::open_row(
                name, w, h, fps, bps, cq, chroma444, constr,
            )
            .map_err(|e| Attempt::Refused {
                error: format!("{e:#}"),
            })
        })
        .map(|opened| opened.encoder)
        .map_err(anyhow::Error::msg)
    })
}

/// FR-167 R8 part 1 (#5008, M6) — the heartbeat's steps against the old loop's.
#[cfg(test)]
mod m6_tests;
