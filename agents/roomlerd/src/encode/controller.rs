// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 — the session controller: the old pump's decisions, moved off the
//! frame path onto the runtime, deciding from the encode stage's events
//! (`encode::stage`) and publishing the plan the stage reads (FR-70's M3b,
//! built inside R8, FR-167 D25).
//!
//! **The law is not redesigned.** The controller is today's `RateGovernor`,
//! moved, with its inputs unchanged (FR-135 §6.6): each step below is the old
//! pump's call with the old pump's arguments, in the old pump's order, at the
//! event that carries the fact the step read (design §3):
//!
//! | Event | Steps, in the pump's order |
//! |---|---|
//! | `GateSkip` | the opener grace's stuck rule (FR-35 P3b) → FR-148's step → `on_gate_skip` at the pass's own instant → [`RateMove`]'s decrease |
//! | `Encoded` | FR-148's step → `note_window_sender` → the viewer window → the opener grace's end → `note_send_stall` → `pre_encode_tick(…, capacity_at_gate, at_gate)` → [`RateMove`] → the motion clock (rc.446's 4 KB) → `on_send_overflow` for each access unit shed |
//! | `Built`, `Adopted` | `on_encoder_rebuilt`, the live encoder's facts, the swap's end |
//! | a timer | the drain's deadline, the viewer window and the heartbeat; never `pre_encode_tick`, one a frame by definition |
//!
//! **What moves is the application, not the sample's fact.** The AIMD samples
//! the sink's free places at the stage's gate (`Encoded`): the old pump's fact,
//! at an instant earlier by the pace and the take (≤ `TAKE_WAIT`, #5008 m2);
//! the rate lands one frame later (FR-70 M3a.3/M3a.5: `plan_stale_ticks`).
//!
//! ⚠️ [`RateMove`] holds state the M3a shadow never compared: the plan's rate
//! is the rate to RUN at, after any hold, not the AIMD's standing target. So
//! the proofs assert the applied rate per frame, not the target only.

use std::time::{Duration, Instant};

use roomler_ai_remote_control::models::ChromaFormat;

use super::aimd::Ladder;
use super::governor::{AppliedBitrate, RateGovernor, WindowSenderStats};
use super::plan::{Plan, PlanInputs, PlanKnobs, StageFields};
use super::policy::{self, DimsInputs};
use super::stage::{BackendFacts, Built, Encoded, GateSkip, OpenAsked, Replaced};

/// FR-62 — a held rate waits this long after the last frame with motion.
pub(crate) const DEFER_QUIET: Duration = Duration::from_millis(1200);
/// A background rate swap is spawned no sooner than this after the last.
pub(crate) const SWAP_MIN_INTERVAL: Duration = Duration::from_secs(3);
/// FR-35 P3 — the opener grace: its floor, its cap, and the stuck rule.
pub(crate) const OPENER_GRACE: Duration = Duration::from_secs(2);
pub(crate) const OPENER_GRACE_MAX: Duration = Duration::from_secs(3);
pub(crate) const OPENER_GRACE_STUCK: Duration = Duration::from_millis(1200);
/// rc.446 — a real frame of at least this many bytes is motion.
pub(crate) const DEFER_MOTION_MIN_BYTES: usize = 4096;
/// The data channel's keepalive (FR-135 §6.4: not a constant to tidy).
pub(crate) const IDLE_KEEPALIVE: Duration = Duration::from_millis(60);

fn gap_passed(last: Option<Instant>, gap: Duration, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= gap)
}

/// #5004 — [`RateLaw::Vp9`]'s plan: `fresh` (produced with no previous plan)
/// with its byte budget unbounded, so the stage's byte gate never trips
/// (`direct_gate_trips` and the constrained `inflight >= budget` both read
/// `usize::MAX` as no bound), and its epoch decided after that, by
/// `plan::with_epoch`'s rule: kept when no field moved, else one on. Deciding
/// it before would see M3a's bounded triple against the previous plan's
/// unbounded one, and move the epoch at every produce.
fn unbounded_plan(fresh: Plan, prev: Option<&Plan>) -> Plan {
    let fields = Plan {
        queue_budget_bytes: usize::MAX,
        queue_hard_budget_bytes: usize::MAX,
        epoch: 0,
        ..fresh
    };
    let epoch = match prev {
        Some(p) if Plan { epoch: 0, ..*p } == fields => p.epoch,
        Some(p) => p.epoch + 1,
        None => 1,
    };
    Plan { epoch, ..fields }
}

/// The live encoder as [`RateMove`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Live {
    pub dynamic: bool,
    pub forces_idr: bool,
    pub maxrate_bps: u32,
}

impl Live {
    pub(crate) fn of(facts: &BackendFacts) -> Self {
        Live {
            dynamic: facts.rate_move.in_place(),
            forces_idr: facts.rate_move.forces_idr(),
            maxrate_bps: facts.maxrate_bps,
        }
    }
}

/// The road a target takes to the encoder, in one place (design §2.3): in
/// place, a background swap, held until quiet (FR-62, `DEFER_QUIET` and
/// `rebuild_apply_allowed`), or held as a relay increase that would cost an
/// IDR (FR-62 A2's `relay_idr_thrift`).
///
/// **B3, one rule:** every new target clears every held one, whichever road
/// it then takes — at the tick, at the gate's decrease and at the overflow
/// (FR-70 M3a.3). A held target never survives a newer one.
///
/// The stage path always replaces a rebuild-bound encoder off the frame path:
/// `bg_rebuild` and `bg_rebuild_constrained` are on by default, and their `=0`
/// kill switches stay the old pump's.
#[derive(Clone, Debug, Default)]
pub(crate) struct RateMove {
    /// The old pump's `deferred_bps`.
    held: Option<AppliedBitrate>,
    /// The old pump's `swap_wanted`.
    swap_wanted: Option<u32>,
    /// A rate replacement is in flight on the stage's builder.
    swap_pending: bool,
    last_swap_at: Option<Instant>,
    last_deferred_apply_at: Option<Instant>,
    /// The motion clock: the last real frame of [`DEFER_MOTION_MIN_BYTES`].
    last_motion_at: Option<Instant>,
    /// What the stage runs at: the plan's `bitrate_bps`.
    run_bps: u32,
    relay_idr_thrift: bool,
}

impl RateMove {
    pub(crate) fn new(relay_idr_thrift: bool) -> Self {
        RateMove {
            relay_idr_thrift,
            ..Self::default()
        }
    }

    pub(crate) fn run_bps(&self) -> u32 {
        self.run_bps
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> Option<AppliedBitrate> {
        self.held
    }

    #[cfg(test)]
    pub(crate) fn swap_wanted(&self) -> Option<u32> {
        self.swap_wanted
    }

    #[cfg(test)]
    pub(crate) fn swap_pending(&self) -> bool {
        self.swap_pending
    }

    /// An open landed at `bps`: the stage runs at it.
    pub(crate) fn opened(&mut self, bps: u32) {
        self.run_bps = bps;
        self.swap_pending = false;
    }

    /// The motion clock (rc.446), after the frame's encode.
    pub(crate) fn note_frame(&mut self, real: bool, bytes: usize, now: Instant) {
        if real && bytes >= DEFER_MOTION_MIN_BYTES {
            self.last_motion_at = Some(now);
        }
    }

    pub(crate) fn supersede(&mut self) {
        self.held = None;
        self.swap_wanted = None;
    }

    fn allowed(&self, constrained: bool, live: Live, bps: u32, asked: bool, now: Instant) -> bool {
        super::rebuild_apply_allowed(
            constrained,
            self.relay_idr_thrift,
            self.last_deferred_apply_at
                .map(|t| now.saturating_duration_since(t)),
            live.maxrate_bps,
            bps,
            asked,
        )
    }

    /// The tick's roads: the old pump's arms after `pre_encode_tick`, and the
    /// quiet flush of a held target when the tick moved nothing. `asked` is
    /// `RateGovernor::rise_is_asked` of the rate it is `live` at.
    pub(crate) fn on_tick(
        &mut self,
        applied: Option<AppliedBitrate>,
        live: Live,
        constrained: bool,
        asked: bool,
        now: Instant,
    ) {
        let Some(applied) = applied else {
            if let Some(held) = self.held
                && gap_passed(self.last_motion_at, DEFER_QUIET, now)
                && self.allowed(constrained, live, held.bps, asked, now)
            {
                self.held = None;
                self.last_deferred_apply_at = Some(now);
                if live.dynamic {
                    self.run_bps = held.bps;
                } else {
                    self.swap_wanted = Some(held.bps);
                }
            }
            return;
        };
        self.supersede();
        let held_increase = constrained
            && self.relay_idr_thrift
            && live.dynamic
            && live.forces_idr
            && applied.bps > live.maxrate_bps;
        if held_increase {
            self.held = Some(applied);
        } else if live.dynamic {
            if constrained && self.relay_idr_thrift {
                self.last_deferred_apply_at = Some(now);
            }
            self.run_bps = applied.bps;
        } else if !constrained {
            self.swap_wanted = Some(applied.bps);
        } else if gap_passed(self.last_motion_at, DEFER_QUIET, now) {
            if self.allowed(constrained, live, applied.bps, asked, now) {
                self.last_deferred_apply_at = Some(now);
                self.swap_wanted = Some(applied.bps);
            } else {
                self.held = Some(applied);
            }
        } else {
            self.held = Some(applied);
        }
    }

    /// A decrease at the gate (`on_gate_skip`) or at the overflow
    /// (`on_send_overflow`): the old pump's arms there.
    pub(crate) fn on_decrease(&mut self, applied: AppliedBitrate, live: Live, constrained: bool) {
        self.supersede();
        if live.dynamic {
            self.run_bps = applied.bps;
        } else if !constrained {
            self.swap_wanted = Some(applied.bps);
        } else {
            self.held = Some(applied);
        }
    }

    /// The swap road's schedule: the wanted rate becomes the run rate (the
    /// stage then opens its replacement) once none is in flight and
    /// [`SWAP_MIN_INTERVAL`] passed since the last one was taken.
    ///
    /// #5008 review M5: a wanted rate on the ladder's rung the encoder runs at
    /// (`live_bps`) is no swap, and the run rate stays. The old pump's
    /// `rebuild_spec` answered `None` there and started nothing. Scheduled,
    /// the stage would ask for it: at the very rate it runs at, no call and no
    /// `Adopted`, so the swap stayed pending and held every later move for
    /// the session; within the rung, a replacement with no spec, a fault and a
    /// warning every `SWAP_MIN_INTERVAL`.
    pub(crate) fn schedule(&mut self, now: Instant, live_bps: Option<u32>, ladder: Ladder) {
        if !self.swap_pending
            && let Some(bps) = self.swap_wanted
            && gap_passed(self.last_swap_at, SWAP_MIN_INTERVAL, now)
        {
            self.swap_wanted = None;
            if live_bps.is_some_and(|live| ladder.coarsen(live) == ladder.coarsen(bps)) {
                return;
            }
            self.swap_pending = true;
            self.run_bps = bps;
        }
    }

    /// The stage took a finished rate replacement: adopted at `adopted_bps`, or
    /// failed or refused (`None`, the encoder stays at `live_bps`).
    pub(crate) fn swap_done(&mut self, now: Instant, adopted_bps: Option<u32>, live_bps: u32) {
        self.swap_pending = false;
        self.last_swap_at = Some(now);
        self.run_bps = adopted_bps.unwrap_or(live_bps);
    }

    /// FR-62 — a finished rate replacement waits for the quiet on a
    /// constrained path; elsewhere it is adopted at once.
    pub(crate) fn adopt_after(&self, constrained: bool) -> Option<Instant> {
        (constrained && self.swap_pending)
            .then(|| self.last_motion_at.map(|t| t + DEFER_QUIET))
            .flatten()
    }
}

/// FR-35 P3/P3b — the opener grace: the AIMD does not cut on the opening
/// burst's skips until the burst drained, or until it is stuck.
#[derive(Clone, Debug, Default)]
pub(crate) struct OpenerGrace {
    started: Option<Instant>,
    done: bool,
    soft_stalls: u32,
    bp_skips: u32,
    congested_since: Option<Instant>,
}

/// The grace's end, for the shell's line and FR-148's opener measure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GraceEnded {
    pub stuck_ms: Option<u64>,
    pub soft_stalls: u32,
    pub bp_skips: u32,
}

impl OpenerGrace {
    /// #5004 — a grace already over: the VP9-444 loop never had one (its pump
    /// cut on every gate skip from the first frame; FR-35 P3 is the FFmpeg
    /// pump's), so its controller starts with this.
    #[cfg_attr(not(any(test, feature = "vp9-444")), allow(dead_code))]
    pub(crate) fn spent() -> Self {
        OpenerGrace {
            done: true,
            ..OpenerGrace::default()
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.done
    }

    /// The first key-flagged access unit starts it.
    pub(crate) fn on_key(&mut self, now: Instant) {
        if self.started.is_none() {
            self.started = Some(now);
        }
    }

    /// Every pass that read the ledger: the congestion clock resets below
    /// half the budget.
    pub(crate) fn note_ledger(&mut self, inflight: usize, budget: usize) {
        if inflight < budget / 2 {
            self.congested_since = None;
        }
    }

    /// A gate skip: the stuck rule (P3b) on a constrained path. Answers
    /// whether this skip falls in the grace, and the end when it cut it short.
    pub(crate) fn on_skip(&mut self, constrained: bool, at: Instant) -> (bool, Option<GraceEnded>) {
        let mut ended = None;
        if constrained && !self.done {
            match self.congested_since {
                Some(t) if at.saturating_duration_since(t) >= OPENER_GRACE_STUCK => {
                    self.done = true;
                    ended = Some(GraceEnded {
                        stuck_ms: Some(
                            u64::try_from(at.saturating_duration_since(t).as_millis())
                                .unwrap_or(u64::MAX),
                        ),
                        soft_stalls: self.soft_stalls,
                        bp_skips: self.bp_skips,
                    });
                }
                Some(_) => {}
                None => self.congested_since = Some(at),
            }
        }
        let in_grace = constrained && !self.done;
        self.bp_skips += u32::from(in_grace);
        (in_grace, ended)
    }

    /// The end by time (P3): the floor passed with nothing in flight, or the cap.
    pub(crate) fn on_frame(&mut self, inflight: usize, now: Instant) -> Option<GraceEnded> {
        if self.done {
            return None;
        }
        let over = self.started.is_some_and(|t| {
            let elapsed = now.saturating_duration_since(t);
            (elapsed >= OPENER_GRACE && inflight == 0) || elapsed >= OPENER_GRACE_MAX
        });
        over.then(|| {
            self.done = true;
            GraceEnded {
                stuck_ms: None,
                soft_stalls: self.soft_stalls,
                bp_skips: self.bp_skips,
            }
        })
    }

    pub(crate) fn soft_stall(&mut self) {
        self.soft_stalls += 1;
    }
}

/// The session's facts the ceiling chain reads, kept current by the shell.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionFacts {
    pub codec_label: &'static str,
    pub cell_444: bool,
    pub user_pick: bool,
    pub dial_pct: usize,
    /// 1 + the followers.
    pub viewers: u32,
    pub shared_split: bool,
    pub target_fps: u32,
    /// FR-119's grant (`want`), else `target_fps`.
    pub want_fps: u32,
    pub native: (u32, u32),
    /// #5004 — the codec's rate law (design §6: "`produce` takes the codec").
    pub law: RateLaw,
}

/// FR-135 R8 part 2 (#5004, Q-A) — the codec's rate law, in the three places
/// the controller's law is the codec's: the ceiling chain, the pace the plan
/// carries, and the plan's queue triple. Everything else (the AIMD, `RateMove`,
/// the open's answer, the drain, the skip) is one law for both loops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RateLaw {
    /// The FFmpeg data-channel loop's, as before part 2: `policy::rate_plan` →
    /// the learner → the area floor → the shared split; the HW pace
    /// (`paced_fps`); M3a's triple.
    Ffmpeg,
    /// The VP9-444 loop's, as `media_pump_vp9_444_dc` computes it before each
    /// tick ("VP9-444 set_bitrate (AIMD)"): the base by the area and the rate
    /// it runs at, ×1.5 at 4:4:4 (rc.185), the quality pick's curve, the relay
    /// cap; the area floor and the shared split as FFmpeg's; no learner and no
    /// deep-rung bias. The pace is FR-112 P2's software pace
    /// (`paced_software_fps`), and the triple is unbounded: the old pump gates
    /// on the send channel's capacity and its followers only (`byte_gate`
    /// false), never on bytes in flight.
    /// Built only by the VP9-444 session (`peer::vp9_stage`, `vp9-444`).
    #[cfg_attr(not(any(test, feature = "vp9-444")), allow(dead_code))]
    Vp9 {
        /// rc.33 — the quality pick, floor-merged across the shared
        /// pipeline's viewers (`Pipeline::min_quality`), kept current by the
        /// shell.
        quality: u8,
        /// FR-112 P2 — `sw_fps_60_enabled`: the base follows the paced rate by
        /// √(fps/30); off, 0.4.141's linear base at the target.
        sw_tier: bool,
        /// The encoder's chroma is 4:4:4 (profile 1).
        chroma444: bool,
    },
}

/// FR-148's sampler as the controller drives it (the shell wraps the
/// `DeliverySampler` and the peer connection; the proofs wrap today's pass).
pub(crate) trait Path {
    /// `DeliverySampler::gate`: the step before the capacity gate.
    fn gate(&mut self, governor: &mut RateGovernor, constrained: bool, byte_gate: bool);
    /// The budget's hold while it acts (lab only, `on`); false otherwise.
    fn holds(&mut self) -> bool;
    fn note_gate(&mut self, full: bool, ledger: bool);
    /// `DeliverySampler::on_skip_at`, calling the governor's gate skip.
    fn on_skip(
        &self,
        grace: bool,
        at: Instant,
        governor: &mut RateGovernor,
    ) -> Option<AppliedBitrate>;
    /// `DeliverySampler::on_frame_rate`: after an open gate.
    fn on_frame(&mut self, governor: &mut RateGovernor, maxrate_bps: Option<u32>);
    /// The hand-off's notes: the first write, the bytes handed, a key frame.
    fn on_handed(&mut self, handed: u64, key: bool);
    fn note_full(&mut self);
    /// `send_wait().max_ms()` and the window's average.
    fn send_wait_ms(&mut self) -> (f64, Option<f64>);
}

/// Today's pass under FR-148 `off`, the whole fleet: the budget acts on
/// nothing and each skip outside the opener grace decreases. The tests' and
/// the simulator's path; a session drives the shell's own, over its sampler.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TodayPath;

#[cfg(test)]
impl Path for TodayPath {
    fn gate(&mut self, _: &mut RateGovernor, _: bool, _: bool) {}
    fn holds(&mut self) -> bool {
        false
    }
    fn note_gate(&mut self, _: bool, _: bool) {}
    fn on_skip(
        &self,
        grace: bool,
        at: Instant,
        governor: &mut RateGovernor,
    ) -> Option<AppliedBitrate> {
        (!grace)
            .then(|| governor.on_gate_skip(super::governor::GateSkip::Backpressure(at)))
            .flatten()
    }
    fn on_frame(&mut self, _: &mut RateGovernor, _: Option<u32>) {}
    fn on_handed(&mut self, _: u64, _: bool) {}
    fn note_full(&mut self) {}
    fn send_wait_ms(&mut self) -> (f64, Option<f64>) {
        (0.0, None)
    }
}

/// What an `Encoded` step reports back to the shell beside the plan.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Stepped {
    pub grace_ended: Option<GraceEnded>,
    /// The tick moved the target: the shell's "set_bitrate (AIMD)" line.
    pub moved: Option<AppliedBitrate>,
    /// The tick's target is held (the old pump's `deferred_bps.is_some()`,
    /// read where its line read it: after the tick's road, before the
    /// overflows), for that line's `deferred` (#5008 review m5).
    pub deferred: bool,
    pub ceiling_bps: u32,
    pub send_stall: bool,
}

/// The controller's sync core: everything the proofs drive.
pub(crate) struct SessionController {
    pub governor: RateGovernor,
    pub knobs: PlanKnobs,
    pub rate: RateMove,
    pub grace: OpenerGrace,
    pub constrained: bool,
    pub send_stall_threshold: Option<Duration>,
    /// The live encoder, as the stage last reported it.
    pub live: Option<BackendFacts>,
    pub idr_epoch: u64,
    pub reopen_epoch: u64,
    pub last_ceiling_bps: u32,
    pub cq_bias: i32,
    /// #5003 A7 — the stage's encoder count, mirrored from `Built` and
    /// `Adopted` (and, as #5008 M2's defence, raised to each `Encoded`'s
    /// count): the plan names it, and the stage applies a plan's rate,
    /// dims and frame-rate moves only for the encoder it was produced for.
    pub encoder_seq: u64,
    /// Counters the heartbeat and `note_window_sender` read.
    pub gate_skips: u64,
    pub shed_total: u64,
    pub send_stalls: u64,
    /// The stage's monotonic stall count (FR-65), the newest an event carried.
    pub stalls_total: u64,
    win_skips_last: u64,
    win_sent_last: u64,
    win_stalls_last: u64,
    /// #5003 A8 — the answer to the stage's latest open ask: (ask, dims, bps).
    open_answer: Option<(u64, (u32, u32), u32)>,
    /// The ask whose open ticked the governor (M3a.4): the first frame of the
    /// encoder it opens skips its own tick, so the governor ticks once a frame,
    /// as the old pump's `ticked_before_open`.
    open_ticked_ask: Option<u64>,
    skip_tick_seq: Option<u64>,
    /// FR-35 — a persisted transport flip: the next open ticks first.
    flip_rebuild_pending: bool,
    /// FR-119 P2b-2 — a replacement at another frame rate did not open: none
    /// is asked again before this (the stage keeps the same clock).
    fps_retry_at: Option<Instant>,
    plan: Option<Plan>,
}

impl SessionController {
    pub(crate) fn new(
        governor: RateGovernor,
        knobs: PlanKnobs,
        constrained: bool,
        relay_idr_thrift: bool,
        send_stall_threshold: Option<Duration>,
    ) -> Self {
        SessionController {
            governor,
            knobs,
            rate: RateMove::new(relay_idr_thrift),
            grace: OpenerGrace::default(),
            constrained,
            send_stall_threshold,
            live: None,
            idr_epoch: 0,
            reopen_epoch: 0,
            last_ceiling_bps: 0,
            cq_bias: 0,
            encoder_seq: 0,
            gate_skips: 0,
            shed_total: 0,
            send_stalls: 0,
            stalls_total: 0,
            win_skips_last: 0,
            win_sent_last: 0,
            win_stalls_last: 0,
            open_answer: None,
            open_ticked_ask: None,
            skip_tick_seq: None,
            flip_rebuild_pending: false,
            fps_retry_at: None,
            plan: None,
        }
    }

    pub(crate) fn plan(&self) -> Option<&Plan> {
        self.plan.as_ref()
    }

    /// FR-35 — a persisted transport flip waits for its open (FR-148 P3-3's
    /// `pending`, read by the heartbeat).
    pub(crate) fn flip_rebuild_pending(&self) -> bool {
        self.flip_rebuild_pending
    }

    fn live(&self) -> Live {
        self.live.as_ref().map_or(
            Live {
                dynamic: true,
                forces_idr: false,
                maxrate_bps: 0,
            },
            Live::of,
        )
    }

    /// A key frame for the next frame encoded: asked, shared, the lock edge,
    /// the settle, the sink's open (FR-135 §6.6).
    pub(crate) fn ask_key_frame(&mut self) {
        self.idr_epoch += 1;
    }

    /// Drop the encoder and open afresh (a persisted transport flip, FR-35):
    /// the open that follows ticks first (the old pump's `flip_rebuild_pending`).
    pub(crate) fn reopen(&mut self) {
        self.reopen_epoch += 1;
        self.live = None;
        self.flip_rebuild_pending = true;
    }

    /// The stage's monotonic stall count, from any event that carries it.
    pub(crate) fn note_stalls(&mut self, stalls_total: u64) {
        self.stalls_total = self.stalls_total.max(stalls_total);
    }

    /// The ceiling chain at `dims` and `fps` (`rate_plan` → the learner →
    /// the area floor → the shared split), and that rate plan. The B0 replay's
    /// reference arm calls it too (`encode::sim`'s R8 replay).
    pub(crate) fn ceiling_at(
        &mut self,
        s: &SessionFacts,
        dims: (u32, u32),
        fps: u32,
        learned: bool,
    ) -> (u32, u32, policy::RatePlan) {
        if let RateLaw::Vp9 {
            quality,
            sw_tier,
            chroma444,
        } = s.law
        {
            return self.vp9_ceiling_at(s, dims, fps, quality, sw_tier, chroma444);
        }
        let rate = policy::rate_plan(
            dims.0,
            dims.1,
            s.native.0,
            s.native.1,
            fps,
            self.constrained,
            s.codec_label,
            s.cell_444,
            self.governor.encode_factor(),
            s.user_pick,
            s.dial_pct,
        );
        let ceiling = if learned {
            self.governor
                .effective_ceiling(rate.ceiling_bps, self.constrained)
        } else {
            self.governor
                .ceiling_for(rate.ceiling_bps, self.constrained)
        };
        let floor = super::area_min_bitrate_bps(dims.0, dims.1, self.constrained);
        let ceiling = super::shared_split_ceiling_bps(
            ceiling,
            s.viewers,
            floor,
            self.constrained,
            s.shared_split,
        );
        (ceiling, floor, rate)
    }

    /// #5004 — [`RateLaw::Vp9`]'s ceiling chain at `dims` and `fps` (the
    /// session's target; FR-119 never moves VP9's), the old VP9-444 pump's
    /// block before its tick, verbatim in its arithmetic:
    /// - the base: with FR-112 P2's tier, `bitrate_base_for_fps` at the rate
    ///   the encoder runs at (the software pace, else `fps`); without it,
    ///   0.4.141's `initial_bitrate_for_fps` at `fps`;
    /// - ×1.5 at 4:4:4 (rc.185: its full chroma planes need the headroom);
    /// - the quality pick's curve (`quality::target_bitrate`), under the relay
    ///   cap on a constrained path (`relay_max_bps`, else none);
    /// - the area floor and the shared split, as FFmpeg's.
    ///
    /// No learner (the pump's governor has none) and no deep-rung bias.
    fn vp9_ceiling_at(
        &self,
        s: &SessionFacts,
        dims: (u32, u32),
        fps: u32,
        quality: u8,
        sw_tier: bool,
        chroma444: bool,
    ) -> (u32, u32, policy::RatePlan) {
        let (w, h) = dims;
        let base = if sw_tier {
            let runs_at = self.governor.paced_software_fps().unwrap_or(fps);
            super::bitrate_base_for_fps(w, h, runs_at)
        } else {
            super::initial_bitrate_for_fps(w, h, fps)
        };
        let base = if chroma444 {
            base.saturating_mul(3) / 2
        } else {
            base
        };
        let cap = if self.constrained {
            self.knobs.relay_max_bps
        } else {
            u32::MAX
        };
        let ceiling = crate::peer::quality::target_bitrate(quality, base).min(cap);
        let floor = super::area_min_bitrate_bps(w, h, self.constrained);
        let ceiling = super::shared_split_ceiling_bps(
            ceiling,
            s.viewers,
            floor,
            self.constrained,
            s.shared_split,
        );
        (
            ceiling,
            floor,
            policy::RatePlan {
                ceiling_bps: ceiling,
                cq_bias: 0,
            },
        )
    }

    /// #5004 — the pace the plan carries: the HW pace (FR-1 P5) on FFmpeg's
    /// law, FR-112 P2's software pace on VP9's. The shell steps the software
    /// pace itself, once per 30 access units as the old pump did
    /// (`RateGovernor::pace_software`).
    fn law_paced_fps(&self, s: &SessionFacts) -> Option<u32> {
        match s.law {
            RateLaw::Ffmpeg => self.governor.paced_fps(),
            RateLaw::Vp9 { .. } => self.governor.paced_software_fps(),
        }
    }

    /// `GateSkip`: the stuck rule → FR-148 → the decrease at the pass's
    /// instant → [`RateMove`].
    pub(crate) fn on_gate_skip(
        &mut self,
        ev: &GateSkip,
        path: &mut impl Path,
    ) -> Option<GraceEnded> {
        self.gate_skips += 1;
        self.note_stalls(ev.stalls_total);
        let budget = self.plan.map_or(usize::MAX, |p| p.queue_budget_bytes);
        self.grace.note_ledger(ev.inflight, budget);
        path.gate(&mut self.governor, self.constrained, ev.bytes);
        path.note_gate(ev.full, ev.bytes);
        let (in_grace, ended) = self.grace.on_skip(self.constrained, ev.at);
        if let Some(applied) = path.on_skip(in_grace, ev.at, &mut self.governor)
            && self.live.is_some()
        {
            self.rate
                .on_decrease(applied, self.live(), self.constrained);
        }
        ended
    }

    /// The window's sender facts (the old pump's `note_window_sender`).
    pub(crate) fn note_window(&mut self, inflight: usize, frames_sent: u64, path: &mut impl Path) {
        let (max_ms, avg_ms) = path.send_wait_ms();
        let budget = self.plan.map_or(usize::MAX, |p| p.queue_budget_bytes);
        self.governor.note_window_sender(WindowSenderStats {
            inflight_bytes: inflight,
            budget_bytes: budget,
            gate_skips: u32::try_from(self.gate_skips.saturating_sub(self.win_skips_last))
                .unwrap_or(u32::MAX),
            send_wait_max_ms: max_ms,
            send_wait_avg_ms: avg_ms,
            frames_sent: u32::try_from(frames_sent.saturating_sub(self.win_sent_last))
                .unwrap_or(u32::MAX),
            stalled_passes: u32::try_from(self.stalls_total.saturating_sub(self.win_stalls_last))
                .unwrap_or(u32::MAX),
            opening: !self.grace.done(),
        });
        self.win_skips_last = self.gate_skips;
        self.win_sent_last = frames_sent;
        self.win_stalls_last = self.stalls_total;
    }

    /// `Encoded`, from the opener grace's end to the overflow (the window's
    /// sender facts and the viewer window run before it, in the shell, which
    /// owns the viewer report and the pipeline). `send_stall_us` is the
    /// sink's take-max since the last frame (I2).
    pub(crate) fn on_encoded(
        &mut self,
        ev: &Encoded,
        s: &SessionFacts,
        send_stall_us: u64,
        path: &mut impl Path,
    ) -> Stepped {
        let mut out = Stepped::default();
        self.note_stalls(ev.stalls_total);
        self.live = Some(ev.facts);
        // #5008 review M2's defence: the encoder that coded this frame is the
        // live one. The stage never drops its `Built` or `Adopted` (they go
        // ahead of this frame), so this only holds if that ever breaks.
        self.encoder_seq = self.encoder_seq.max(ev.encoder_seq);
        if ev.key {
            self.grace.on_key(ev.at_gate);
        }
        out.grace_ended = self.grace.on_frame(ev.inflight_at_gate, ev.at_gate);
        if let Some(threshold) = self.send_stall_threshold
            && self.constrained
            && send_stall_us >= u64::try_from(threshold.as_micros()).unwrap_or(u64::MAX)
        {
            self.send_stalls += 1;
            out.send_stall = true;
            let hard = send_stall_us
                >= u64::try_from(super::ceiling_learn::HARD_STALL.as_micros()).unwrap_or(u64::MAX);
            if !self.grace.done() && !hard {
                self.grace.soft_stall();
            } else {
                self.governor
                    .note_send_stall(Duration::from_micros(send_stall_us), ev.at_gate);
            }
        }
        let (ceiling, floor, rate) = self.ceiling_at(s, ev.dims, s.target_fps, true);
        self.last_ceiling_bps = ceiling;
        self.cq_bias = rate.cq_bias;
        // FR-70 M3a.3/M3a.4: the first frame of an encoder whose open ticked
        // skips its own tick (the old pump's `ticked_before_open`).
        let skip_tick = self
            .skip_tick_seq
            .take_if(|seq| *seq == ev.encoder_seq)
            .is_some();
        let applied = if skip_tick {
            None
        } else {
            self.governor.pre_encode_tick(
                ceiling,
                floor,
                self.constrained,
                ev.capacity_at_gate,
                ev.at_gate,
            )
        };
        out.moved = applied.filter(|a| a.changed);
        out.ceiling_bps = ceiling;
        let live = Live::of(&ev.facts);
        let asked = self.governor.rise_is_asked(live.maxrate_bps);
        self.rate
            .on_tick(applied, live, self.constrained, asked, ev.at_gate);
        out.deferred = self.rate.held.is_some();
        self.rate.note_frame(ev.real, ev.bytes, ev.handed_at);
        path.on_handed(ev.handed as u64, ev.key_handed);
        for _ in 0..ev.shed {
            self.shed_total += 1;
            path.note_full();
            if let Some(applied) = self.governor.on_send_overflow(ev.handed_at) {
                self.rate.on_decrease(applied, live, self.constrained);
            }
        }
        out
    }

    /// #5003 A8 — the stage asks for an open at `ev.dims`: the old pump's
    /// inline open's rate, at the event that carries its facts. The ceiling
    /// chain at those dims, then `plan::open_rate`: the session's first open
    /// at the ceiling under the remembered seed (FR-59 P8); a rebuild, or the
    /// open after a persisted flip, ticks the governor FIRST with the stage's
    /// sample and opens at what the tick hands out (M3a.4), superseding a
    /// held target. The answer goes out in the next plan.
    pub(crate) fn on_open_asked(
        &mut self,
        ev: &OpenAsked,
        s: &SessionFacts,
    ) -> super::plan::OpenRate {
        self.note_stalls(ev.stalls_total);
        let (ceiling, floor, rate) = self.ceiling_at(s, ev.dims, s.target_fps, true);
        self.last_ceiling_bps = ceiling;
        self.cq_bias = rate.cq_bias;
        let constrained = self.constrained;
        let flip = std::mem::take(&mut self.flip_rebuild_pending);
        let governor = &mut self.governor;
        let open = super::plan::open_rate(
            governor.applied_bps(),
            governor.open_at_bps(),
            ceiling,
            flip,
            || {
                let _ = governor.pre_encode_tick(ceiling, floor, constrained, ev.capacity, ev.at);
                governor.applied_bps()
            },
        );
        if open.ticked {
            self.rate.supersede();
        }
        self.open_ticked_ask = open.ticked.then_some(ev.ask);
        self.open_answer = Some((ev.ask, ev.dims, open.bps));
        open
    }

    /// The plan for the stage now (`produce_staged`), published by the shell
    /// when its epoch moved. `want_dims` is the dims the plan resolves to.
    pub(crate) fn produce(
        &mut self,
        s: &SessionFacts,
        dims: DimsInputs,
        gate_hold: bool,
        now: Instant,
    ) -> Plan {
        let live = self.live();
        let rungs = matches!(s.law, RateLaw::Ffmpeg).then(|| super::send_limit::Rungs {
            ladder: self.knobs.ladder(),
            key_frame: !live.dynamic || live.forces_idr,
        });
        self.governor.note_rungs(rungs); // #5485
        self.rate
            .schedule(now, self.live.map(|l| l.maxrate_bps), self.knobs.ladder());
        let draining = self.governor.draining(now);
        let target = policy::plan_dims(&dims).effective_target;
        let want_dims = super::resample::target_dims(s.native, target);
        let open = s.native != (0, 0);
        // The replacement's rate under the ceiling of the dims and frame rate
        // it opens FOR (FR-70 M3a.2, design §4), as the stage's move will ask
        // it: the wanted rate only when a frame-rate move is due (its retry
        // clock passed), else the live encoder's.
        let replace_bps = match self.live {
            Some(live)
                if open
                    && (live.dims != want_dims
                        || (live.fps != s.want_fps
                            && self.fps_retry_at.is_none_or(|t| now >= t))) =>
            {
                let fps_move = live.fps != s.want_fps && self.fps_retry_at.is_none_or(|t| now >= t);
                let to_fps = if fps_move { s.want_fps } else { live.fps };
                let (ceiling, _, _) = self.ceiling_at(s, want_dims, to_fps, false);
                policy::replacement_open_bps(
                    ceiling,
                    self.governor.applied_bps(),
                    self.governor.open_at_bps(),
                )
            }
            _ => 0,
        };
        let hrd_pct = self.live.map_or(self.knobs.direct_hrd_pct, |l| {
            super::rate_profile::hrd_pct_for(l.name, self.knobs.direct_hrd_pct)
        });
        let inputs = PlanInputs {
            constrained: self.constrained,
            target_fps: s.target_fps,
            paced_fps: self.law_paced_fps(s),
            pipe_bps: self.governor.pipe_bps(now, self.constrained),
            ceiling_reference_bps: self.last_ceiling_bps,
            hrd_pct,
            target_bps: self.governor.applied_bps(),
            dims,
        };
        let stage = StageFields {
            target,
            keepalive: IDLE_KEEPALIVE,
            chroma: if s.cell_444 {
                ChromaFormat::Yuv444
            } else {
                ChromaFormat::Yuv420
            },
            idr_epoch: self.idr_epoch,
            reopen_epoch: self.reopen_epoch,
            skip_divisor: self.governor.skip_divisor(),
            drain_until: draining.then(|| self.governor.drain_until()).flatten(),
            rate_adopt_after: self.rate.adopt_after(self.constrained),
            gate_hold,
            paced: self.law_paced_fps(s).is_some(),
            open_fps: s.target_fps,
            swap_fps: s.want_fps,
            replace_bps,
            cq_bias: self.cq_bias,
            constrained: self.constrained,
            encoder_seq: self.encoder_seq,
            open_ask: self.open_answer.map_or(0, |a| a.0),
            open_for: self.open_answer.map_or((0, 0), |a| a.1),
            open_bps: self.open_answer.map_or(0, |a| a.2),
            // #5466 — VP9's gate has no byte budget of either kind.
            carried_queue_bytes: super::rate_profile::carried_queue_bytes(
                self.last_ceiling_bps,
                self.governor
                    .queue_bps(
                        now,
                        self.constrained,
                        self.live.as_ref().map(BackendFacts::relay_counts_queue),
                        self.last_ceiling_bps,
                    )
                    .filter(|_| matches!(s.law, RateLaw::Ffmpeg)),
                self.knobs.direct_queue_ms,
            ),
            carried_queue_ms: self.knobs.direct_queue_ms,
        };
        let run_bps = if open { self.rate.run_bps() } else { 0 };
        let plan = match s.law {
            RateLaw::Ffmpeg => super::plan::produce_staged(
                &inputs,
                &self.knobs,
                run_bps,
                stage,
                self.plan.as_ref(),
            ),
            RateLaw::Vp9 { .. } => unbounded_plan(
                super::plan::produce_staged(&inputs, &self.knobs, run_bps, stage, None),
                self.plan.as_ref(),
            ),
        };
        self.plan = Some(plan);
        plan
    }

    /// An open landed (`Built`): the stage runs at its rate, and an encoder
    /// whose open ticked skips its first frame's tick.
    pub(crate) fn on_built(&mut self, b: &Built) {
        self.live = Some(b.facts);
        self.encoder_seq = b.encoder_seq;
        self.rate.opened(b.bps);
        self.governor.on_encoder_rebuilt();
        self.skip_tick_seq = (self.open_ticked_ask == Some(b.open_ask)).then_some(b.encoder_seq);
        self.open_ticked_ask = None;
        self.open_answer = None;
    }

    /// A replacement adopted (`Adopted`): a dims or frame-rate move runs at
    /// the rate it opened at until the next tick, at the new dims' ceiling;
    /// a rate one ends the swap.
    pub(crate) fn on_adopted(
        &mut self,
        facts: BackendFacts,
        kind: Replaced,
        encoder_seq: u64,
        now: Instant,
    ) {
        let from_fps = self.live.map(|l| l.fps);
        self.live = Some(facts);
        self.encoder_seq = encoder_seq;
        if kind == Replaced::Rate {
            self.rate
                .swap_done(now, Some(facts.maxrate_bps), facts.maxrate_bps);
        } else {
            if from_fps != Some(facts.fps) {
                self.fps_retry_at = None;
            }
            self.rate.opened(facts.maxrate_bps);
            self.governor.on_encoder_rebuilt();
        }
    }

    /// A replacement failed, could not start, or was refused: the encoder
    /// stays. A rate one ends the swap; a frame-rate one that did not OPEN
    /// (`refused` false) waits out FR-119 P2b-2's retry clock, as the stage does.
    pub(crate) fn on_replacement_failed(&mut self, kind: Replaced, refused: bool, now: Instant) {
        match kind {
            Replaced::Rate => {
                let live_bps = self.live.map_or(0, |l| l.maxrate_bps);
                self.rate.swap_done(now, None, live_bps);
            }
            Replaced::Fps if !refused => {
                self.fps_retry_at = Some(now + super::stage::FPS_SWAP_RETRY);
            }
            Replaced::Fps | Replaced::Dims => {}
        }
    }

    /// The stage dropped its encoder (rc.443's rebuild, rc.217's fallback).
    pub(crate) fn on_encoder_dropped(&mut self) {
        self.live = None;
    }
}

#[cfg(test)]
mod tests {
    //! The controller's cells (#4984 c.7720865596 §2.3, §4 and §8).

    use super::*;
    use crate::encode::governor::{GovernorFlags, Why};
    use crate::encode::stage::RateMoveCost;
    use crate::peer::TargetResolution;

    const FHD: (u32, u32) = (1920, 1080);
    const HD: (u32, u32) = (1280, 720);
    const FRAME: Duration = Duration::from_millis(33);

    fn applied(bps: u32) -> AppliedBitrate {
        AppliedBitrate {
            bps,
            changed: true,
            why: Why::default(),
        }
    }

    fn rebuild_bound(maxrate_bps: u32) -> Live {
        Live {
            dynamic: false,
            forces_idr: false,
            maxrate_bps,
        }
    }

    /// B3 as one rule (design §2.3): a relay start with motion holds the
    /// tick's target on a rebuild-bound cell; every newer target, at the tick
    /// or at a decrease, clears the held one; and the quiet's escape flushes
    /// only the newest.
    #[test]
    fn a_held_target_never_survives_a_newer_one() {
        let t0 = Instant::now();
        let mut m = RateMove::new(true);
        m.opened(2_000_000);
        let live = rebuild_bound(2_000_000);
        m.note_frame(true, 8 * 1024, t0);

        m.on_tick(Some(applied(3_000_000)), live, true, true, t0);
        assert_eq!(
            m.held().map(|a| a.bps),
            Some(3_000_000),
            "held for the quiet"
        );
        assert_eq!(m.run_bps(), 2_000_000);

        // A newer target at the gate's decrease: the 3 M never survives it.
        m.on_decrease(applied(1_500_000), live, true);
        assert_eq!(m.held().map(|a| a.bps), Some(1_500_000));

        // And at the tick.
        m.on_tick(Some(applied(4_500_000)), live, true, true, t0 + FRAME);
        assert_eq!(m.held().map(|a| a.bps), Some(4_500_000));
        assert_eq!(m.swap_wanted(), None);

        // The escape: the quiet passed with no motion, and a tick that moved
        // nothing flushes the held target, the newest, to the swap road.
        let quiet = t0 + DEFER_QUIET + FRAME;
        m.on_tick(None, live, true, true, quiet);
        assert_eq!(m.held(), None);
        assert_eq!(m.swap_wanted(), Some(4_500_000));
        m.schedule(quiet, Some(live.maxrate_bps), Ladder::Legacy);
        assert!(m.swap_pending());
        assert_eq!(m.run_bps(), 4_500_000);

        // #5008 review M5: a wanted rate on the rung the encoder runs at is no
        // swap (the old pump's `rebuild_spec` answered `None`), and the run
        // rate stays; the next rung is one.
        m.swap_done(quiet, Some(3_000_000), 3_000_000);
        let at3 = rebuild_bound(3_000_000);
        let later = quiet + SWAP_MIN_INTERVAL;
        for bps in [3_000_000, 3_100_000] {
            m.on_tick(Some(applied(bps)), at3, false, true, later);
            assert_eq!(m.swap_wanted(), Some(bps));
            m.schedule(later, Some(3_000_000), Ladder::Legacy);
            assert!(!m.swap_pending(), "{bps} is 3 M's rung");
            assert_eq!((m.swap_wanted(), m.run_bps()), (None, 3_000_000));
        }
        m.on_tick(Some(applied(4_400_000)), at3, false, true, later);
        m.schedule(later, Some(3_000_000), Ladder::Legacy);
        assert!(m.swap_pending());
        assert_eq!(m.run_bps(), 4_400_000);

        // A held relay increase that would cost an IDR (FR-62 A2) is cleared by
        // the next decrease too, which runs at once on an in-place cell.
        let mut m = RateMove::new(true);
        m.opened(2_000_000);
        let idr = Live {
            dynamic: true,
            forces_idr: true,
            maxrate_bps: 2_000_000,
        };
        m.on_tick(Some(applied(4_000_000)), idr, true, true, t0);
        assert_eq!(m.held().map(|a| a.bps), Some(4_000_000));
        m.on_decrease(applied(1_000_000), idr, true);
        assert_eq!(m.held(), None);
        assert_eq!(m.run_bps(), 1_000_000);
    }

    fn knobs() -> PlanKnobs {
        PlanKnobs {
            relay_max_bps: 2_000_000,
            constrained_queue_ms: 450,
            constrained_queue_measured: true,
            direct_queue_ms: 150,
            direct_hrd_pct: 100,
            refined_cap: None,
            priority_caps: super::super::PriorityCaps::default(),
            high_refresh: false,
        }
    }

    fn session() -> SessionFacts {
        SessionFacts {
            codec_label: "h264",
            cell_444: false,
            user_pick: false,
            dial_pct: 100,
            viewers: 1,
            shared_split: false,
            target_fps: 30,
            want_fps: 30,
            native: FHD,
            law: RateLaw::Ffmpeg,
        }
    }

    fn dims(target: TargetResolution) -> DimsInputs {
        DimsInputs {
            native_w: FHD.0,
            native_h: FHD.1,
            merged_target: target,
            merged_priority_cap: None,
            slow_link_cap: None,
            refined: false,
            refined_cap: None,
            soft_cap: None,
        }
    }

    fn facts(dims: (u32, u32), maxrate_bps: u32) -> BackendFacts {
        BackendFacts {
            name: "h264_nvenc",
            hw: true,
            chroma444: false,
            rate_move: RateMoveCost::InPlace { idr: false },
            maxrate_bps,
            fresh: false,
            dims,
            fps: 30,
        }
    }

    fn encoded(at: Instant, f: BackendFacts, encoder_seq: u64) -> Encoded {
        Encoded {
            at_gate: at,
            capacity_at_gate: 6,
            inflight_at_gate: 0,
            plan_epoch: 0,
            real: true,
            key: false,
            forced: false,
            bytes: 10_000,
            handed: 10_000,
            handed_at: at,
            key_handed: false,
            shed: 0,
            withheld: 0,
            resync_asks: 0,
            backstop_ask: false,
            encode_us: 1_000,
            dims: f.dims,
            native: FHD,
            captured_at: None,
            capture_us: 0,
            motion: Vec::new(),
            damage_pm: None,
            qp: (0, 0, 0),
            facts: f,
            sink_park: Duration::ZERO,
            stalled: false,
            stalls_total: 0,
            encoder_seq,
        }
    }

    fn ask(at: Instant, n: u64, dims: (u32, u32), rebuild: bool) -> OpenAsked {
        OpenAsked {
            at,
            ask: n,
            dims,
            native: FHD,
            capacity: 6,
            rebuild,
            real: true,
            stalled: false,
            stalls_total: 0,
        }
    }

    fn built(at: Instant, f: BackendFacts, encoder_seq: u64, open_ask: u64) -> Built {
        Built {
            at,
            facts: f,
            bps: f.maxrate_bps,
            open_us: 0,
            trail: crate::media_plan::OpenTrail::default(),
            capture_backend: "fake",
            capture_gpu: false,
            cq_bias: 0,
            target: TargetResolution::Native,
            encoder_seq,
            open_ask,
        }
    }

    /// #5466 — a relay's plan bounds what waits in time for as long as the encoder of
    /// the session is QSV, rebuilt for a new rate: from the first plan after the session
    /// changed its encoder, both ways. VP9's gate has no such budget.
    #[test]
    fn a_relay_s_plan_counts_the_queue_for_the_encoder_it_has() {
        use RateMoveCost::{InPlace, Rebuild};
        let vp9 = RateLaw::Vp9 {
            quality: 0,
            sw_tier: false,
            chroma444: true,
        };
        for (law, counts) in [(RateLaw::Ffmpeg, true), (vp9, false)] {
            let t0 = Instant::now();
            let gov = RateGovernor::new(30, 6, GovernorFlags::default(), 0, None, t0);
            let mut c = SessionController::new(gov, knobs(), true, true, None);
            let s = SessionFacts { law, ..session() };
            let native = dims(TargetResolution::Native);
            let encoders = [
                ("av1_nvenc", InPlace { idr: false }, false),
                ("av1_qsv", Rebuild, true),
                ("av1_qsv", InPlace { idr: true }, false),
                ("hevc_qsv", Rebuild, true),
                ("hevc_amf", Rebuild, false),
                ("vp9_qsv", Rebuild, true),
            ];
            for (n, (name, rate_move, qsv)) in (1..).zip(encoders) {
                let at = t0 + FRAME * n as u32;
                let open = c.on_open_asked(&ask(at, n, FHD, n > 1), &s);
                let of = BackendFacts {
                    name,
                    rate_move,
                    ..facts(FHD, open.bps)
                };
                c.on_built(&built(at, of, n, n));
                let stage = c.produce(&s, native, false, at).stage;
                let bounded = stage.carried_queue_bytes != usize::MAX;
                assert_eq!(bounded, counts && qsv, "{law:?} {name} {rate_move:?}");
                assert_eq!(stage.carried_queue_ms, 150);
            }
        }
    }

    /// #5466 — a QSV encoder at a slow relay's rate, with a target far over it: over a still
    /// screen the target stays held once the gate has read, and is a new encoder's before,
    /// behind the switch, and once the pictures took half of the encoder's rate.
    #[test]
    fn a_rise_that_no_picture_asked_for_stays_held() {
        for (read, relay_held_rate, bytes, waits) in [
            (true, true, 1_000, true),
            (true, true, 60_000, false),
            (true, false, 1_000, false),
            (false, true, 1_000, false),
        ] {
            let t0 = Instant::now();
            let flags = GovernorFlags {
                relay_held_rate,
                ..GovernorFlags::default()
            };
            let gov = RateGovernor::new(30, 6, flags, 0, None, t0);
            let mut c = SessionController::new(gov, knobs(), true, true, None);
            let s = session();
            let open = c.on_open_asked(&ask(t0, 1, FHD, false), &s);
            let qsv = BackendFacts {
                name: "hevc_qsv",
                rate_move: RateMoveCost::Rebuild,
                ..facts(FHD, open.bps.min(400_000))
            };
            c.on_built(&built(t0, qsv, 1, 1));
            if read {
                (0..12).for_each(|_| c.governor.goodput_sink().offer(shut_gate(2_500)));
            }
            let at = t0 + Duration::from_secs(2);
            c.governor.queue_bps(at, true, Some(true), 2_000_000);
            c.governor
                .tick_viewer_window(at, 30, || 0, || 0, || 0, true, |o| o, bytes);
            c.on_encoded(&encoded(at, qsv, 1), &s, 0, &mut TodayPath);
            let held = c.rate.held().is_some();
            assert_eq!(held, waits, "{read} {relay_held_rate} {bytes}");
            assert_eq!(c.rate.swap_wanted().is_none(), waits);
        }
    }

    /// 20 ms behind the shut gate, in which the path carried so many bytes.
    fn shut_gate(path: u64) -> super::super::goodput::BlockedSend {
        super::super::goodput::BlockedSend {
            bytes: 0,
            elapsed: Duration::from_millis(20),
            keyframe: false,
            path: Some(path),
        }
    }

    /// #5485 — the governor hears how this session's encoder takes a rate: its
    /// ceiling under the limit is a rung, and a higher one waits where a move
    /// is a key frame. VP9 takes any rate.
    #[test]
    fn the_ceiling_under_the_limit_is_as_the_encoder_takes_a_rate() {
        use RateMoveCost::{InPlace, Rebuild};
        let vp9 = RateLaw::Vp9 {
            quality: 0,
            sw_tier: false,
            chroma444: true,
        };
        for (law, rate_move, is) in [
            (
                RateLaw::Ffmpeg,
                InPlace { idr: false },
                [2_000_000, 6_000_000],
            ),
            (RateLaw::Ffmpeg, InPlace { idr: true }, [2_000_000; 2]),
            (RateLaw::Ffmpeg, Rebuild, [2_000_000; 2]),
            (vp9, InPlace { idr: false }, [2_499_000, 6_800_000]),
        ] {
            let (mut c, at, live) = running(1);
            let moves = BackendFacts {
                rate_move,
                ..facts(FHD, live)
            };
            c.on_built(&built(at, moves, 2, 2));
            let s = SessionFacts { law, ..session() };
            c.produce(&s, dims(TargetResolution::Native), false, at);
            let ceilings = [2_940_000, 8_000_000].map(|limit| {
                c.governor.note_send_limit(limit, at);
                c.governor.ceiling_for(20_000_000, false)
            });
            assert_eq!(ceilings, is, "{law:?} {rate_move:?}");
        }
    }

    /// A direct session at its first open, then `frames` frames on an empty
    /// sink, the stage applying each plan's rate on the next frame (an
    /// in-place cell). Returns the controller, the clock and the live rate.
    fn running(frames: u32) -> (SessionController, Instant, u32) {
        let t0 = Instant::now();
        let gov = RateGovernor::new(30, 6, GovernorFlags::default(), 20_000_000, None, t0);
        let mut c = SessionController::new(gov, knobs(), false, true, None);
        let s = session();
        let open = c.on_open_asked(&ask(t0, 1, FHD, false), &s);
        assert!(!open.ticked, "the session's first open has no tick");
        c.on_built(&built(t0, facts(FHD, open.bps), 1, 1));
        let mut at = t0;
        let mut live = open.bps;
        for _ in 0..frames {
            at += FRAME;
            c.on_encoded(&encoded(at, facts(FHD, live), 1), &s, 0, &mut TodayPath);
            let plan = c.produce(&s, dims(TargetResolution::Native), false, at);
            assert_eq!(plan.stage.encoder_seq, 1);
            if plan.bitrate_bps > 0 {
                live = plan.bitrate_bps;
            }
        }
        (c, at, live)
    }

    /// Design §4 (FR-70 M3a.2's half left to M3b): a dims replacement the plan
    /// asks for opens at the rate under the NEW dims' ceiling, and once it is
    /// adopted no tick re-rates it to the old dims' rate.
    #[test]
    fn a_dims_replacement_from_the_plan_is_not_re_rated_by_the_next_tick() {
        let (mut c, mut at, fhd_rate) = running(90);
        let s = session();
        let to_hd = dims(TargetResolution::Fixed {
            width: HD.0,
            height: HD.1,
        });
        let plan = c.produce(&s, to_hd, false, at);
        let replace = plan.stage.replace_bps;
        assert!(replace > 0, "the move is rated in the plan that asks it");
        assert!(
            replace < fhd_rate,
            "the cell needs the 1080p rate ({fhd_rate}) above the 720p one ({replace})"
        );
        assert_eq!(plan.stage.encoder_seq, 1, "rated for the live encoder");

        // The stage adopts it: encoder 2, at the rate it was built at.
        // The plan published before the controller heard of encoder 2 still
        // names encoder 1, so the stage never applies its 1080p rate to it
        // (the stage's `a_plan_for_another_encoder_moves_neither_its_rate_nor_its_dims`).
        c.on_adopted(facts(HD, replace), Replaced::Dims, 2, at);
        let mut live = replace;
        for _ in 0..30 {
            at += FRAME;
            c.on_encoded(&encoded(at, facts(HD, live), 2), &s, 0, &mut TodayPath);
            let plan = c.produce(&s, to_hd, false, at);
            assert_eq!(plan.stage.encoder_seq, 2);
            assert_eq!(plan.stage.replace_bps, 0, "no move left to make");
            assert!(
                plan.bitrate_bps <= c.last_ceiling_bps && plan.bitrate_bps < fhd_rate,
                "re-rated to {} (720p ceiling {}, 1080p rate {fhd_rate})",
                plan.bitrate_bps,
                c.last_ceiling_bps
            );
            live = plan.bitrate_bps;
        }
    }

    /// FR-70 M3a.4: a rebuild's open ticks the governor first, and the first
    /// frame of the encoder it opens skips its own tick, one tick a frame (the
    /// old pump's `ticked_before_open`). An open that did not tick skips none.
    #[test]
    fn a_ticked_open_skips_the_tick_of_its_first_frame_only() {
        let (mut c, mut at, _) = running(10);
        let s = session();
        c.on_encoder_dropped();
        at += FRAME;
        let open = c.on_open_asked(&ask(at, 2, FHD, true), &s);
        assert!(open.ticked, "a rebuild ticks before it opens");
        let plan = c.produce(&s, dims(TargetResolution::Native), false, at);
        assert_eq!(
            (
                plan.stage.open_ask,
                plan.stage.open_for,
                plan.stage.open_bps
            ),
            (2, FHD, open.bps)
        );
        c.on_built(&built(at, facts(FHD, open.bps), 2, 2));
        assert_eq!(c.skip_tick_seq, Some(2));
        // A frame of the OLD encoder, late, does not spend it.
        c.on_encoded(&encoded(at, facts(FHD, open.bps), 1), &s, 0, &mut TodayPath);
        assert_eq!(c.skip_tick_seq, Some(2));
        at += FRAME;
        c.on_encoded(&encoded(at, facts(FHD, open.bps), 2), &s, 0, &mut TodayPath);
        assert_eq!(c.skip_tick_seq, None, "spent on encoder 2's first frame");

        // The answer is cleared by the open it answered.
        let plan = c.produce(&s, dims(TargetResolution::Native), false, at);
        assert_eq!(plan.stage.open_ask, 0);

        // An answer the stage never used (its ask moved on) skips nothing.
        let open = c.on_open_asked(&ask(at, 3, FHD, true), &s);
        assert!(open.ticked);
        c.on_built(&built(at, facts(FHD, open.bps), 3, 4));
        assert_eq!(c.skip_tick_seq, None);
    }

    /// The stall count each event carries is monotonic, and the window reads
    /// its delta (FR-65): an event that arrives late never moves it back.
    #[test]
    fn the_window_reads_the_delta_of_the_stage_stall_total() {
        let (mut c, at, _) = running(1);
        c.note_stalls(5);
        c.note_stalls(3);
        assert_eq!(c.stalls_total, 5);
        c.note_window(0, 1, &mut TodayPath);
        assert_eq!(c.win_stalls_last, 5);
        let mut ev = encoded(at, facts(FHD, 2_000_000), 1);
        ev.stalls_total = 7;
        c.on_encoded(&ev, &session(), 0, &mut TodayPath);
        assert_eq!(c.stalls_total - c.win_stalls_last, 2);
    }
}
