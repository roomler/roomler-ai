// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 — the encode stage: one session's encoder on an OS thread of its
//! own, which reads the controller's [`Plan`] at each frame boundary and
//! decides nothing with it (FR-135 §6, rules 1 and 3).
//!
//! The interface is #5003's (posted before the build, FR-167 D25): the backend
//! seam ([`StageBackend`], [`StageOpener`]) that part 2's libvpx backend also
//! implements, the events ([`StageEvent`]) the controller
//! (`encode::controller`) decides from, and the pass. What runs where is the
//! table in `docs/rc-media-pipeline.md` § R8.
//!
//! ```text
//!   controller task ──publish──▶ PlanCell ──load, once a pass──▶ stage thread
//!   capture stage ──LatestSlot──▶ stage thread ──submit──▶ DcSink (R7)
//!   stage thread ──StageEvent, bounded try_send──▶ controller task
//! ```
//!
//! The pass, in the old pump's order (`peer.rs`, `media_pump_ffmpeg_dc`):
//!
//! 1. load the plan; adopt a finished replacement (FR-70 M2, make-before-break,
//!    and the send epoch moves, I4); a moved `reopen_epoch` drops the encoder;
//! 2. the sink's own `Full`: park on I1 until it is ready (R7, I7), timed as pass
//!    work (D26), with no skip and no sample;
//! 3. the capacity gate over the PLAN's triple, the ledger and the measured
//!    wait, a congested follower (I6) and FR-148's published hold: shut, it
//!    emits one [`StageEvent::GateSkip`] and passes again ~2 ms later;
//! 4. the pace (the plan's `fps` when the governor paces), and the drain;
//! 5. take the newest frame from the capture stage, or re-feed the last one at
//!    the plan's keepalive;
//! 6. `frame_step` (M3a.4): serve, skip as stale, or open; a dims or rate-of-
//!    frames move opens its replacement off the thread;
//! 7. the key frame: the plan's `idr_epoch`, the chain rule's resync and the
//!    backstop; a forced key frame the encoder sat on rebuilds it (rc.217);
//! 8. apply the plan's rate (in place, or a replacement through `spec_for`);
//! 9. the viewer-rate skip under the plan's `skip_divisor` (rc.188), never on a
//!    frame coded as a key frame (#4513);
//! 10. encode, and hand each access unit to the followers and the sink, under
//!     the chain rule (FR-148 P4b-6 6f);
//! 11. report it: [`StageEvent::Encoded`] or [`StageEvent::Dropped`].
//!
//! ⚠️ The capacity gate PASSES every ~2 ms while shut and reports each pass. A
//! park that looks cleaner than the spin is a LAW change: the AIMD's occupancy
//! average moves on every sample, every full sample sets `last_full_at`, and
//! the additive increase waits `AI_SETTLE` from it (`encode/aimd.rs`), so one
//! skip for a long hold would let the rate climb back sooner after every
//! congestion episode (FR-70 M3 acceptance 2). The sink's own `Full` is the
//! other hold, and it IS a park (R7's I7).
//!
//! ⚠️ The event channel is bounded and the stage only `try_send`s. A SAMPLE
//! that does not fit (`Encoded`, `GateSkip`, …) is a lost AIMD sample: counted
//! as a stage fault and reported when room returns, never dropped silently. A
//! TRANSITION (`OpenAsked`, `Built`, `Adopted`, a fault that moves the
//! controller's state) is never dropped while the stage runs: the stage holds
//! it, in order, ahead of anything newer. The one past [`MUST_DEPTH`] held is
//! not held, and the stage ends as a fault at its next pass, so nothing runs
//! on the state it carried (#5008 review M2 and P2-6,
//! [`StageEvent::must_deliver`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use roomler_ai_remote_control::models::ChromaFormat;

use super::kf_policy::{KeyframeGate, RebuildVerdict};
use super::plan::{FrameFacts, FrameStep, Plan, PlanCell, StaleBudget};
use super::resample::Resampler;
use super::stall::{PassWatch, PhaseAccum};
use super::thread::{EncoderCaps, EncoderOps};
use super::{EncodeErrorAction, EncodeErrorLadder, EncodedPacket};
use crate::capture::display::Locks;
use crate::capture::stage::Motion;
use crate::capture::{Frame, PixelFormat};
use crate::media_sink::SinkState;
use crate::peer::TargetResolution;

/// How long the stage waits for the capture stage's next frame before the pass
/// reads as empty: R4b's `TAKE_WAIT`, the pump's own.
pub(crate) const TAKE_WAIT: Duration = crate::capture::stage::TAKE_WAIT;
/// The capacity gate's cadence while shut (the old pump's 2 ms sleep).
pub(crate) const GATE_PASS: Duration = Duration::from_millis(2);
/// The drain's re-check (the old pump's 10 ms sleep, FR-59 P4).
const DRAIN_PASS: Duration = Duration::from_millis(10);
/// The longest a park on the sink waits before the pass looks at the stop flag.
const SINK_PARK_SLICE: Duration = Duration::from_millis(50);
/// The stage's heartbeat window: the old pump's `HEARTBEAT_INTERVAL`.
pub(crate) const WINDOW_EVERY: Duration = Duration::from_secs(2);
/// FR-119 P2b-2 — after a replacement at a new frame rate failed to open, the
/// rate is not asked again before this (the old pump's `FPS_SWAP_RETRY`).
pub(crate) const FPS_SWAP_RETRY: Duration = Duration::from_secs(10);
/// The event channel's bound: two seconds of the fastest pass, a 2 ms gate pass
/// and a 144 fps frame each sending one (design §9 risk 3).
pub(crate) const EVENT_DEPTH: usize = 2048;
/// #5008 review M2 — the transitions the stage holds while the channel is
/// full ([`StageEvent::must_deliver`]). Past it the controller is that many
/// state changes behind a full channel, and the stage ends as a fault
/// ([`MUST_OVERFLOW`]) rather than drop one.
pub(crate) const MUST_DEPTH: usize = 256;
/// The exit's reason when the backlog passed [`MUST_DEPTH`]: it reaches the
/// viewer as `media_plan::encoder_fault`. Its number is `MUST_DEPTH`'s, which
/// a cell asserts (#5008 review P2-6).
pub(crate) const MUST_OVERFLOW: &str =
    "the controller fell 256 transitions behind a full event channel (FR-135 R8, #5008 M2)";

// ─── The backend seam (#5003 §2) ────────────────────────────────────────────

/// One encoder as the stage drives it: FR-135 §6.4's `EncoderBackend`, sync,
/// owned by the stage's thread. Every method runs on that thread except
/// [`StageBackend::build`], which runs on the builder thread.
pub(crate) trait StageBackend: Send + 'static {
    /// A replacement opened off the frame path (FR-70 M2's make-before-break).
    type Replacement: Send + 'static;
    /// What a replacement is built from: pure data, so it crosses threads.
    type Spec: Send + 'static;
    /// The encoder works on the GPU: FR-70 M1's [`EncoderOps::HARDWARE`]. The
    /// stage's thread asks for its clock by it, first thing, as M1's encoder
    /// thread does (FR-112 P1, `encode::clock::ask_for_encoder_thread`).
    const HARDWARE: bool;

    /// One frame in, zero or more access units out. `force_idr`: code this
    /// frame as a key frame.
    fn encode(&mut self, frame: &Frame, force_idr: bool) -> anyhow::Result<Vec<EncodedPacket>>;
    /// Apply a rate. `InPlace`: applied, the same stream. `NeedsReplacement`:
    /// nothing applied; the stage opens a replacement through
    /// [`StageBackend::spec_for`], off the frame path. Never reopens inline.
    fn apply_rate(&mut self, bps: u32) -> RateApplied;
    /// The spec for a replacement at these dims, frame rate and rate. `None`:
    /// this backend has no replacement, and the change opens inline.
    fn spec_for(&self, w: u32, h: u32, fps: u32, bps: u32) -> Option<Self::Spec>;
    /// Build a replacement. On the builder thread, never the stage's.
    fn build(spec: Self::Spec) -> anyhow::Result<Self::Replacement>;
    /// The dims and frame rate a finished replacement was built for.
    fn replacement_shape(replacement: &Self::Replacement) -> ((u32, u32), u32);
    /// At a frame boundary. `false`: refused (the backend or the chroma
    /// changed), `self` untouched.
    fn adopt(&mut self, replacement: Self::Replacement) -> bool;
    /// Read every pass; no driver call.
    fn facts(&self) -> BackendFacts;
    /// The heartbeat's encoder counters for the window since the last call.
    fn stats(&mut self) -> BackendStats;
    /// FR-135 R8 part 2 (#5004) — the transport profile moved
    /// (`plan.stage.constrained`), told once per change. A backend whose
    /// profile is a runtime setting applies it in place, as the old VP9-444
    /// pump does at a flip (libvpx's worst-quality cap, FR-74 P3: no IDR, no
    /// reopen). The default does nothing: the FFmpeg flip stays the
    /// controller's `reopen()` (FR-35), unchanged.
    fn apply_profile(&mut self, constrained: bool) {
        let _ = constrained;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RateApplied {
    InPlace,
    NeedsReplacement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendFacts {
    /// "hevc_nvenc", "av1_qsv", "libvpx-vp9", ...
    pub name: &'static str,
    pub hw: bool,
    /// The ACTIVE chroma: a 4:4:4 ask may have fallen back at the open.
    pub chroma444: bool,
    /// FR-135 §6.6's per-cell cost of a rate move, `RateMove`'s input.
    pub rate_move: RateMoveCost,
    /// What it runs at now.
    pub maxrate_bps: u32,
    /// #4513 — its next frame is a key frame whatever is asked.
    pub fresh: bool,
    pub dims: (u32, u32),
    /// The frame rate it was built for (FR-119 P2b-2).
    pub fps: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RateMoveCost {
    /// `apply_rate` answers `InPlace`; `idr`: the reconfigure ships a key
    /// frame (FR-62 A2).
    InPlace { idr: bool },
    /// `apply_rate` answers `NeedsReplacement` (QSV, AMF, VAAPI in CBR; libvpx).
    Rebuild,
}

impl RateMoveCost {
    pub(crate) fn in_place(self) -> bool {
        matches!(self, RateMoveCost::InPlace { .. })
    }
    pub(crate) fn forces_idr(self) -> bool {
        matches!(self, RateMoveCost::InPlace { idr: true })
    }
}

/// The heartbeat's encoder counters: what the old pump printed from the
/// FFmpeg encoder's `rate_stats`. A backend fills what it has.
#[derive(Clone, Debug, Default)]
pub(crate) struct BackendStats {
    pub rate_moves: u64,
    pub rebuilds: u64,
    pub swaps: u64,
    pub idr_count: u64,
    pub input_gpu: bool,
    pub input_reason: &'static str,
    pub input_path: &'static str,
    /// The window's convert, upload, submit and drain averages, in ms.
    pub stage_ms: [f64; 4],
}

/// The session's opens: the first, one the plan asks for (`reopen_epoch`),
/// and `FrameStep::Open`. On the stage's thread; the session has no encoder
/// during it, as the old pump's inline open (FR-65's stall, unchanged here).
pub(crate) trait StageOpener: Send + 'static {
    type Backend: StageBackend;
    /// The frame is a GPU frame (FR-118): the open is told where it lives.
    fn gpu_frame(&self, frame: &Frame) -> bool {
        let _ = frame;
        false
    }
    fn open(
        &mut self,
        at: &OpenAt,
        frame: &Frame,
    ) -> Result<(Self::Backend, crate::media_plan::OpenTrail), OpenFault>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpenAt {
    pub dims: (u32, u32),
    /// The plan's `open_fps`.
    pub fps: u32,
    /// The plan's rate, already under the open dims' ceiling (design §4).
    pub bps: u32,
    pub chroma: ChromaFormat,
    pub cq_bias: i32,
    /// The transport profile the open is built for.
    pub constrained: bool,
}

/// An open that failed, and its attempts (R2's trail).
#[derive(Debug)]
pub(crate) struct OpenFault {
    pub error: String,
    pub trail: crate::media_plan::OpenTrail,
}

/// The adapter every FR-70 M1 encoder gets the seam through: anything that
/// already implements [`EncoderOps`] (the FFmpeg encoder; libvpx's in part 2)
/// and can open a replacement from its spec.
pub(crate) trait Rebuilds: EncoderOps {
    fn open_rebuilt(spec: Self::RebuildSpec) -> anyhow::Result<Self::Rebuilt>;
    fn rebuilt_shape(rebuilt: &Self::Rebuilt) -> ((u32, u32), u32);
    /// The heartbeat's counters from two [`EncoderOps::rate_stats`] reads: `now`,
    /// and `base`, the read at the window's start.
    fn window_stats(now: &Self::Stats, base: &Self::Stats) -> BackendStats;
}

/// [`StageBackend`] over an [`EncoderOps`] encoder, with the dims and frame
/// rate it was built for (the trait has neither).
pub(crate) struct Ops<E: EncoderOps> {
    encoder: E,
    /// The encoder's caps, read once at the open as M1's thread handle reads
    /// them (`EncoderHandle`; stable for the encoder's life, since an
    /// adoption keeps the backend or is refused). #5008 review M3: FFmpeg's
    /// `caps()` reads `reconfig_forces_idr`, which reads the environment
    /// (`encode::nvenc_assume_reconfig_idr`), and the environment's read takes
    /// the process's lock: read per pass, that was a lock on the pass (D28).
    caps: EncoderCaps,
    dims: (u32, u32),
    fps: u32,
    /// The rate stats at the last window (the old pump's `stage_base`).
    stats_base: E::Stats,
}

impl<E: Rebuilds> Ops<E> {
    pub(crate) fn new(encoder: E, dims: (u32, u32), fps: u32) -> Self {
        Ops {
            caps: encoder.caps(),
            encoder,
            dims,
            fps,
            stats_base: E::Stats::default(),
        }
    }
}

impl<E: Rebuilds> StageBackend for Ops<E> {
    type Replacement = E::Rebuilt;
    type Spec = E::RebuildSpec;
    const HARDWARE: bool = E::HARDWARE;

    fn encode(&mut self, frame: &Frame, force_idr: bool) -> anyhow::Result<Vec<EncodedPacket>> {
        if force_idr {
            self.encoder.request_keyframe();
        }
        self.encoder.encode_sync(frame)
    }

    fn apply_rate(&mut self, bps: u32) -> RateApplied {
        if self.caps.supports_dynamic_bitrate {
            self.encoder.set_bitrate(bps);
            RateApplied::InPlace
        } else {
            RateApplied::NeedsReplacement
        }
    }

    fn spec_for(&self, w: u32, h: u32, fps: u32, bps: u32) -> Option<Self::Spec> {
        if (w, h) == self.dims && fps == self.fps {
            self.encoder.rebuild_spec(bps)
        } else {
            self.encoder.rebuild_spec_at(w, h, fps, bps)
        }
    }

    fn build(spec: Self::Spec) -> anyhow::Result<Self::Replacement> {
        E::open_rebuilt(spec)
    }

    fn replacement_shape(replacement: &Self::Replacement) -> ((u32, u32), u32) {
        E::rebuilt_shape(replacement)
    }

    fn adopt(&mut self, replacement: Self::Replacement) -> bool {
        let (dims, fps) = E::rebuilt_shape(&replacement);
        let adopted = self.encoder.adopt_rebuilt(replacement);
        if adopted {
            self.dims = dims;
            self.fps = fps;
        }
        adopted
    }

    fn facts(&self) -> BackendFacts {
        let caps = self.caps;
        BackendFacts {
            name: caps.name,
            hw: E::HARDWARE,
            chroma444: caps.chroma444,
            rate_move: if caps.supports_dynamic_bitrate {
                RateMoveCost::InPlace {
                    idr: caps.reconfig_forces_idr,
                }
            } else {
                RateMoveCost::Rebuild
            },
            maxrate_bps: self.encoder.current_maxrate_bps(),
            fresh: self.encoder.is_fresh(),
            dims: self.dims,
            fps: self.fps,
        }
    }

    fn stats(&mut self) -> BackendStats {
        let now = self.encoder.rate_stats();
        let window = E::window_stats(&now, &self.stats_base);
        self.stats_base = now;
        window
    }
}

// ─── What the stage stands on ───────────────────────────────────────────────

/// The capture stage's pump end, as the encode stage reads it (R4b).
pub(crate) trait FrameSource: Send + 'static {
    /// The newest frame, waiting until `deadline`.
    fn take(&mut self, deadline: Instant) -> Taken;
    /// The capture's output cap (FR-70 M2's pin); called only when it moves.
    fn set_output_cap(&mut self, cap: Option<(u32, u32)>);
    /// The capture waits for something (a desktop, a grant): no keepalive,
    /// unless the viewer has a picture all the same (#5632,
    /// [`crate::capture::WaitFor::over_a_picture`]).
    fn waits_for(&self) -> Option<crate::capture::WaitFor>;
    /// R4b's gate hold: the capture asks nothing while the gate is shut.
    fn hold(&self);
    /// R4b's release and pace, at the gate's opening.
    fn pace(&self, paced: Option<u32>);
    /// R4b's paced take.
    fn due(&self, due: Option<Instant>);
    /// What a keepalive re-feeds, given the frame the stage kept: the last one
    /// this source handed, or the last keepalive. R4b's reader hands it back
    /// as it is. A source that substitutes what the viewer sees (VP9's lock
    /// overlay) decides it again, so a keepalive follows the lock as the old
    /// VP9 pump's did: it substituted after its keepalive (#5009 review M1).
    fn keepalive(&mut self, kept: Arc<Frame>) -> Arc<Frame> {
        kept
    }
}

pub(crate) enum Taken {
    /// A frame, when the capture stage took it, and the motion it stands for.
    Frame(Frame, Option<Instant>, Vec<Motion>),
    Empty,
    /// The capture stopped. `at_screen`: the person stopped it (FR-93 P6c).
    Stopped(anyhow::Error),
}

/// The sink as the stage reads it (R7's `DcSink`, I1-I3), lock-free.
pub(crate) trait PacketSink: Send + 'static {
    fn state(&self) -> SinkState;
    /// I1: unpark `thread` at the next dequeue, or when the task ends.
    fn wake_when_ready(&self, thread: std::thread::Thread);
    /// `try_send`, and on success the ledger's add (the old pump's
    /// `inflight_bytes.fetch_add`).
    fn submit(&self, epoch: u64, at: Instant, wire: bytes::Bytes) -> Submitted;
    /// Free places in the queue (the old pump's `send_tx.capacity()`).
    fn capacity(&self) -> usize;
    /// I2's ledger.
    fn inflight(&self) -> usize;
    /// The send-wait average since `since` last read it (FR-74 P1).
    fn send_wait_avg_ms(&self, since: &mut crate::media_inflight::SendWaitSince) -> Option<f64>;
    /// The queue head's age, ms (FR-74 P1b), 0 when nothing waits.
    fn head_age_ms(&self, now: Instant) -> f64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Submitted {
    Taken,
    Full,
    Closed,
}

/// The pipeline's followers (P5), as the stage reaches them: a lock-free fact
/// and a hand-off to a task that fans out under the pipeline's lock (I6).
pub(crate) trait Followers: Send + 'static {
    /// A follower's queue is full: one more term of the capacity gate.
    fn congested(&self) -> bool;
    fn fan_out(&self, wire: &bytes::Bytes, key: bool, native: u64, encoded: u64);
    /// The owner's beat (the old pump's `pipeline.beat()`), an atomic store.
    fn beat(&self);
}

/// No followers: the tests' stage, with nothing to fan out to. A session's
/// stage fans out through `media_share::FanOutSink`, followers or none.
#[cfg(test)]
pub(crate) struct Alone;

#[cfg(test)]
impl Followers for Alone {
    fn congested(&self) -> bool {
        false
    }
    fn fan_out(&self, _: &bytes::Bytes, _: bool, _: u64, _: u64) {}
    fn beat(&self) {}
}

// ─── The events (#5003 §3) ──────────────────────────────────────────────────

/// ⚠️ The stage writes no log line inside its pass (FR-167 D28): a log layer
/// can take a lock (the console's, the upload's) and wait on another task's
/// I/O. Every line the old pump wrote from its pass is written by the
/// controller, from the event that carries its facts ([`StageEvent::Note`],
/// [`StageEvent::Stall`], the faults and the exit).
// #5003's record, posted before the build: a field the FFmpeg shell does not
// read yet stays, because part 2's hooks build against the record (the stall
// flag beside `stalls_total`, which the controller reads, among them).
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum StageEvent {
    /// A frame reached the encoder (step 10), and its access units went to the
    /// sinks.
    Encoded(Box<Encoded>),
    /// One ~2 ms pass with the capacity gate shut (step 3).
    GateSkip(GateSkip),
    /// A pass that took a frame and did not encode it, or encoded it and could
    /// not hand it over. The drain's passes too, which take none (step 4).
    Dropped {
        at: Instant,
        why: DropWhy,
        real: bool,
        /// The capture stage's motion and the frame's own damage, for a frame
        /// this pass took and dropped (empty for the drain's passes, which
        /// take none, and for a keepalive). The old pump judged idle refine's
        /// area leg and counted the settle gate at the capture, upstream of
        /// its skips and drops (P8a), so the controller's side reads them
        /// here as it reads them on [`Encoded`].
        motion: Vec<Motion>,
        damage_pm: Option<u32>,
        /// The pass's PassWatch verdict, and the watch's monotonic total
        /// (FR-65: the governor's window reads the total's delta).
        stalled: bool,
        stalls_total: u64,
    },
    /// #5003 A8 — `FrameStep::Open` and no answer yet: the frame is dropped,
    /// and the controller answers in the plan (`open_ask`, `open_for`,
    /// `open_bps`) by `plan::open_rate` under the ceiling at `dims`, ticking
    /// first on a rebuild (M3a.4). The stage opens on the answer to its latest
    /// ask, one pass later.
    OpenAsked(OpenAsked),
    /// An open landed (inline, or the session's first).
    Built(Box<Built>),
    /// A replacement adopted at a frame boundary (step 1). The send epoch moved.
    Adopted {
        at: Instant,
        kind: Replaced,
        facts: BackendFacts,
        open_us: u64,
        spawned_epoch: u64,
        /// The stage's encoder count after this adoption (#5003 A7).
        encoder_seq: u64,
    },
    /// A fault, and what the stage did with it.
    Fault { at: Instant, what: StageFault },
    /// A fact the old pump logged from its pass, for the controller's line.
    Note { at: Instant, what: StageNote },
    /// FR-65 — a pass over the stall bar, when its STALL line is due (one per
    /// `PassWatch::LOG_EVERY`; every stall is counted in `stalls_total`).
    Stall(Box<super::stall::PassTiming>),
    /// The stage ended. The controller ends the session's media with the
    /// reason, so it reaches the viewer (`rc:media-plan`, R2).
    Exited { why: ExitWhy },
    /// Every 2 s: the stage's heartbeat counters.
    Window(Box<StageWindow>),
    /// FR-101 P4b-2 — the idle limit's screen leg: a real capture's sample,
    /// at most one a second and only while a live session has an idle limit
    /// (`session_idle::armed`). The old pump called `session_idle::note_frame`
    /// on each real capture, which takes the screen's lock and can write a
    /// line (D28); the shell notes the sample (`session_idle::note_sample`).
    Screen(crate::session_idle::Sample),
}

impl StageEvent {
    /// #5008 review M2 — a TRANSITION carries state no later event rebuilds,
    /// so it is never dropped while the stage runs (past [`MUST_DEPTH`] held,
    /// the stage ends instead: P2-6): a lost `OpenAsked` never opens (the stage asks
    /// once per dims), a lost `Built` or `Adopted` leaves the plan naming an
    /// encoder that is gone (#5003 A7 refuses every later rate and dims move),
    /// and a lost replacement fault leaves the controller's swap pending or
    /// FR-119's grant where it was. While the channel is full the stage holds
    /// them, in order, ahead of anything newer ([`MUST_DEPTH`]).
    ///
    /// A SAMPLE is superseded by the next one (`Encoded`, `GateSkip`,
    /// `Dropped`, `Window`, `Screen`, `Stall`, `Note`): one that does not fit is
    /// counted and reported as `Fault{EventsLost}`, a bounded and stated cost.
    /// `Exited` is neither: `run` blocks on it.
    pub(crate) fn must_deliver(&self) -> bool {
        match self {
            StageEvent::OpenAsked(_) | StageEvent::Built(_) | StageEvent::Adopted { .. } => true,
            StageEvent::Fault { what, .. } => !matches!(what, StageFault::EventsLost { .. }),
            StageEvent::Encoded(_)
            | StageEvent::GateSkip(_)
            | StageEvent::Dropped { .. }
            | StageEvent::Note { .. }
            | StageEvent::Stall(_)
            | StageEvent::Exited { .. }
            | StageEvent::Window(_)
            | StageEvent::Screen(_) => false,
        }
    }
}

// #5003's record, posted before the build: a field the FFmpeg shell does not
// read yet stays, because part 2's hooks build against the record (the stall
// flag beside `stalls_total`, which the controller reads, among them).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenAsked {
    pub at: Instant,
    /// Monotonic, from 1: the plan's `open_ask` names the ask it answers.
    pub ask: u64,
    /// The frame's dims after the scale: what the encoder opens at.
    pub dims: (u32, u32),
    pub native: (u32, u32),
    /// The sink's free places at the ask: the open's own tick's sample (the old
    /// pump's `send_tx.capacity()` at its inline open).
    pub capacity: usize,
    /// The stage had an encoder before (a rebuild), else the session's first.
    pub rebuild: bool,
    pub real: bool,
    pub stalled: bool,
    pub stalls_total: u64,
}

/// What the old pump logged from inside its pass, now the controller's line.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StageNote {
    /// The key frame's backstop engaged: a force unanswered for 4 s.
    BackstopEngaged,
    /// FR-70 M2 / FR-119 P2b-2: a replacement opens off the thread, and the
    /// live encoder serves meanwhile.
    Replacing {
        from: (u32, u32),
        to: (u32, u32),
        from_fps: u32,
        to_fps: u32,
        bps: u32,
        kind: Replaced,
    },
}

// #5003's record, posted before the build: a field the FFmpeg shell does not
// read yet stays, because part 2's hooks build against the record (the stall
// flag beside `stalls_total`, which the controller reads, among them).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct Encoded {
    /// The pass's gate read: the governor's `now` for this frame's tick.
    pub at_gate: Instant,
    /// The sink's free places at the gate: the AIMD's sample (the old pump's
    /// `send_tx.capacity()` just before the encode).
    pub capacity_at_gate: usize,
    /// The ledger at the gate (I2).
    pub inflight_at_gate: usize,
    /// The plan this pass applied.
    pub plan_epoch: u64,
    /// A captured frame; false is a keepalive re-feed.
    pub real: bool,
    /// A key-flagged access unit came out.
    pub key: bool,
    /// A key frame was asked for this pass.
    pub forced: bool,
    /// Σ access-unit bytes: the motion clock (rc.446's 4 KB) and idle
    /// refine's bytes leg.
    pub bytes: usize,
    /// Bytes the sink took (R0's handoff).
    pub handed: usize,
    /// When the last access unit was handed over.
    pub handed_at: Instant,
    /// A key-flagged access unit was handed over.
    pub key_handed: bool,
    /// Access units the sink refused `Full`: each one is `on_send_overflow`.
    pub shed: u32,
    /// Access units the chain rule kept back (FR-148 P4b-6 6f).
    pub withheld: u32,
    /// Key frames the stage asked for itself: the chain rule's resync and the
    /// backstop (R0's IDR causes).
    pub resync_asks: u32,
    pub backstop_ask: bool,
    pub encode_us: u64,
    /// Encoded dims.
    pub dims: (u32, u32),
    /// The capture's native dims.
    pub native: (u32, u32),
    /// The capture instant of a real frame.
    pub captured_at: Option<Instant>,
    /// The frame's capture timestamp (FR-119's trial).
    pub capture_us: u64,
    /// The capture stage's motion for a real frame (idle refine's area leg).
    pub motion: Vec<Motion>,
    /// The frame's own damage, permille, when the capture stage judged none.
    pub damage_pm: Option<u32>,
    /// Σ qp, max qp, count (P8 Phase 5).
    pub qp: (u64, i32, u64),
    /// The backend after this pass.
    pub facts: BackendFacts,
    /// The pass's park on the sink's `Full` (D26: pass work).
    pub sink_park: Duration,
    /// The pass's PassWatch verdict (FR-79's `AgentStalled`).
    pub stalled: bool,
    /// The watch's monotonic stall count (FR-65): a pass that emits nothing
    /// can close a stall, so the controller reads deltas of this total.
    pub stalls_total: u64,
    /// The encoder that coded this frame (#5003 A7).
    pub encoder_seq: u64,
}

// #5003's record, posted before the build: a field the FFmpeg shell does not
// read yet stays, because part 2's hooks build against the record (the stall
// flag beside `stalls_total`, which the controller reads, among them).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct GateSkip {
    pub at: Instant,
    /// The sink had no free place.
    pub full: bool,
    /// The byte gate tripped (the plan's triple against the ledger and wait).
    pub bytes: bool,
    /// A follower's queue was full (I6).
    pub follower: bool,
    /// The plan's `gate_hold` (FR-148 under `on`, lab only).
    pub hold: bool,
    pub capacity: usize,
    pub inflight: usize,
    /// The larger of the wait EMA and the head's age (FR-74 P1b).
    pub measured_wait_ms: f64,
    pub plan_epoch: u64,
    pub stalled: bool,
    pub stalls_total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DropWhy {
    /// The sink's channel is not open: the controller asks a key frame (rc.97).
    NotOpen,
    /// Every access unit was refused `Full`.
    SinkFull,
    /// `frame_step` answered Skip (M3a.4's stale budget).
    Stale,
    /// The plan's `skip_divisor` took this delta frame (rc.188).
    ViewerSkip,
    /// No encoder, and no open this pass: the controller produces the open's
    /// plan (its first, or after a reopen).
    NoEncoder,
    /// The plan's drain (FR-59 P4).
    Drain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Replaced {
    Rate,
    Dims,
    Fps,
}

// #5003's record, posted before the build: a field the FFmpeg shell does not
// read yet stays, because part 2's hooks build against the record (the stall
// flag beside `stalls_total`, which the controller reads, among them).
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct Built {
    pub at: Instant,
    pub facts: BackendFacts,
    /// The rate it opened at.
    pub bps: u32,
    pub open_us: u64,
    pub trail: crate::media_plan::OpenTrail,
    pub capture_backend: &'static str,
    /// The frame it opened for was a GPU frame (FR-118).
    pub capture_gpu: bool,
    pub cq_bias: i32,
    /// The target it was built for (the M2 pin's `built_target`).
    pub target: TargetResolution,
    /// The stage's encoder count after this open (#5003 A7).
    pub encoder_seq: u64,
    /// The ask the open answered ([`OpenAsked::ask`]).
    pub open_ask: u64,
}

#[derive(Debug)]
pub(crate) enum StageFault {
    /// rc.443's ladder: retried, or the encoder dropped for a fresh open.
    /// `consecutive`: the ladder's count, for the old pump's line.
    Encode {
        error: String,
        rebuild: bool,
        consecutive: u32,
    },
    /// A replacement failed to open, or could not be started (no spec, no
    /// builder thread): the live encoder stays. `kind` says which (an fps one
    /// steps FR-119's grant down; a rate one ends the controller's swap).
    Replacement { error: String, kind: Replaced },
    /// A replacement refused at adoption (backend or chroma changed).
    Refused { kind: Replaced },
    /// The encoder sat on a forced key frame: dropped for a fresh open (rc.217).
    ForceIgnored { pending_ms: u64 },
    /// `count` events did not fit the channel: samples lost.
    EventsLost { count: u64 },
}

#[derive(Debug)]
pub(crate) enum ExitWhy {
    /// rc.443's ladder ran out: `media_plan::encoder_fault`.
    EncoderFault(String),
    /// An open failed: `media_plan::no_encoder`.
    NoEncoder(String, crate::media_plan::OpenTrail),
    /// The sink's task is gone.
    SinkClosed,
    /// The capture stopped: the error the capture stage ended with.
    CaptureStopped(anyhow::Error),
    /// The controller asked, or the channel to it closed.
    Stopped,
}

/// The heartbeat's stage-side half. Grows by appending a field.
// #5003's record, posted before the build: a field the FFmpeg shell does not
// read yet stays, because part 2's hooks build against the record (the stall
// flag beside `stalls_total`, which the controller reads, among them).
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub(crate) struct StageWindow {
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_empty: u64,
    pub frames_keepalive: u64,
    pub dims_swaps: u32,
    pub scale_ops: u64,
    pub phases: PhaseAccum,
    pub apply_us_max: u64,
    pub open_us_max: u64,
    pub iter_us_max: u64,
    pub stalled_passes: u32,
    pub passes: u32,
    pub stalls_total: u64,
    pub backend: BackendStats,
    pub facts: Option<BackendFacts>,
    pub dims: (u32, u32),
    pub chain_withheld: u64,
    pub events_lost: u64,
    pub capture_reopens: u32,
}

// ─── The stage ──────────────────────────────────────────────────────────────

/// What a stage is started with.
pub(crate) struct Parts<O: StageOpener, S, F, L> {
    pub session: String,
    pub cell: Arc<PlanCell>,
    pub events: tokio::sync::mpsc::Sender<StageEvent>,
    pub opener: O,
    pub sink: S,
    pub source: F,
    pub followers: L,
    pub stop: Arc<AtomicBool>,
    /// rc.183 — the capture's native dims for the cursor pump, and the
    /// controller's plan.
    pub native_dims: Arc<AtomicU64>,
    /// rc.190 — the encoded dims for the cursor pump.
    pub encoded_dims: Arc<AtomicU64>,
    /// The send epoch (I4): stale access units are dropped by the sink.
    pub send_epoch: Arc<AtomicU64>,
    pub kf_gate: KeyframeGate,
    pub stall_watch: (bool, Duration),
    pub capture_backend: &'static str,
}

/// A replacement on the builder thread.
struct Pending<R> {
    done: std::sync::mpsc::Receiver<anyhow::Result<R>>,
    kind: Replaced,
    started: Instant,
    spawned_epoch: u64,
    /// A dims move: the target it serves, for the M2 pin.
    target: Option<TargetResolution>,
    /// The builder's answer, held once read: a finished RATE replacement may
    /// wait in it for FR-62's quiet.
    answer: Option<anyhow::Result<R>>,
}

impl<R> Pending<R> {
    /// Whether the builder has answered. A builder that ended with no answer
    /// (it panicked) answers as a failed open, as the old pump's "background
    /// open task panicked" did.
    fn poll(&mut self) -> bool {
        if self.answer.is_none() {
            match self.done.try_recv() {
                Ok(r) => self.answer = Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.answer = Some(Err(anyhow::anyhow!("the builder thread ended")));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.answer.is_some()
    }
}

/// The encode stage. [`EncodeStage::run`] is its thread's body.
pub(crate) struct EncodeStage<O: StageOpener, S, F, L> {
    p: Parts<O, S, F, L>,
    /// The plan the last pass read: what `PlanCell::load_or` keeps when a
    /// publish is under way (#5008 review m3).
    plan: Plan,
    encoder: Option<O::Backend>,
    encoder_dims: Option<(u32, u32)>,
    encoder_fps: u32,
    built_target: Option<TargetResolution>,
    /// #5004 — the transport profile the live encoder was opened at or last
    /// told ([`StageBackend::apply_profile`]); `None` with no encoder.
    profile: Option<bool>,
    /// #5003 A7 — the plan rate the stage last acted on (applied in place,
    /// asked a replacement for, or found already running). The stage acts on a
    /// plan rate once: a replacement that failed is not asked again until the
    /// controller moves the plan.
    asked_bps: Option<u32>,
    /// #5003 A7 — moved at each open and each adoption; a plan's rate, dims and
    /// frame-rate moves apply only when the plan names this count.
    encoder_seq: u64,
    /// #5003 A8 — the open's last ask, and the dims it asked at.
    open_ask: u64,
    asked_dims: Option<(u32, u32)>,
    /// This pass's stall verdict (the previous pass, closed at this one's top).
    stalled: bool,
    dims_open: Option<Pending<<O::Backend as StageBackend>::Replacement>>,
    rate_open: Option<Pending<<O::Backend as StageBackend>::Replacement>>,
    fps_retry_at: Option<Instant>,
    seen_idr_epoch: u64,
    seen_reopen_epoch: u64,
    /// The chain rule or a shed asked for a key frame on the next encode.
    resync: bool,
    stale_budget: StaleBudget,
    last_output_cap: Option<Option<(u32, u32)>>,
    resampler: Resampler,
    last_good: Option<Arc<Frame>>,
    /// #5632 — [`crate::lock_overlay::cover`]'s: `last_good`'s number, and whether it is
    /// covered.
    locks: Locks,
    covered: bool,
    last_capture_at: Instant,
    pace: crate::capture::pace::PaceGrid,
    skip_counter: u32,
    err_ladder: EncodeErrorLadder,
    rebuild_after_error: bool,
    gate_send_wait: crate::media_inflight::SendWaitSince,
    wait_ema_ms: f64,
    watch: PassWatch,
    phases: PhaseAccum,
    window: StageWindow,
    window_at: Instant,
    events_lost: u64,
    lost_unreported: u64,
    /// #5008 review M2 — the transitions a full channel did not take, oldest
    /// first; allocated once at [`MUST_DEPTH`], so a hold never allocates.
    must: std::collections::VecDeque<StageEvent>,
    /// The backlog passed [`MUST_DEPTH`]: `run` ends the stage as a fault.
    must_overflow: bool,
    /// FR-101 P4b-2 — when the idle limit's screen leg takes its next sample
    /// ([`EncodeStage::offer_screen`]).
    screen_due: Option<Instant>,
}

/// How the pass ends.
enum Pass {
    Next,
    Exit(ExitWhy),
}

fn pack_dims(w: u32, h: u32) -> u64 {
    (u64::from(w) << 32) | u64::from(h)
}

fn us_since(t: Instant) -> u64 {
    u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX)
}

impl<O, S, F, L> EncodeStage<O, S, F, L>
where
    O: StageOpener,
    S: PacketSink,
    F: FrameSource,
    L: Followers,
{
    pub(crate) fn new(p: Parts<O, S, F, L>) -> Self {
        let watch = PassWatch::new(p.stall_watch.0, p.stall_watch.1);
        let now = Instant::now();
        // One read rule on the stage's thread, its first read included
        // (#5008 review P2-8): the shell's first publish may be under way.
        let plan = p.cell.load_or(&Plan::placeholder());
        EncodeStage {
            p,
            plan,
            encoder: None,
            encoder_dims: None,
            encoder_fps: 0,
            built_target: None,
            profile: None,
            asked_bps: None,
            encoder_seq: 0,
            open_ask: 0,
            asked_dims: None,
            stalled: false,
            dims_open: None,
            rate_open: None,
            fps_retry_at: None,
            seen_idr_epoch: 0,
            seen_reopen_epoch: 0,
            resync: false,
            stale_budget: StaleBudget::SPENT,
            last_output_cap: None,
            resampler: Resampler::new(),
            last_good: None,
            locks: Locks::now(),
            covered: false,
            last_capture_at: now,
            pace: crate::capture::pace::PaceGrid::default(),
            skip_counter: 0,
            err_ladder: EncodeErrorLadder::default(),
            rebuild_after_error: false,
            gate_send_wait: crate::media_inflight::SendWaitSince::default(),
            wait_ema_ms: 0.0,
            watch,
            phases: PhaseAccum::default(),
            window: StageWindow::default(),
            window_at: now,
            events_lost: 0,
            lost_unreported: 0,
            must: std::collections::VecDeque::with_capacity(MUST_DEPTH),
            must_overflow: false,
            screen_due: None,
        }
    }

    /// Start the stage on a thread named `rc-enc-<session>`. `None` when the
    /// thread cannot be spawned: the caller ends the session's media.
    pub(crate) fn spawn(p: Parts<O, S, F, L>) -> Option<std::thread::JoinHandle<()>> {
        let name = format!("rc-enc-{}", p.session);
        std::thread::Builder::new()
            .name(name)
            .spawn(move || {
                ask_for_the_clock::<O::Backend>();
                EncodeStage::new(p).run()
            })
            .ok()
    }

    /// The thread's body: passes until the stage exits, then says why.
    pub(crate) fn run(mut self) {
        // I1: registered ONCE, so the pass takes no lock to park on the sink.
        // The sink unparks this thread at every dequeue from here on, so a
        // wake between a `state()` read and the park leaves the token set and
        // is never lost; a wake with no park pending costs one early return
        // from a later `park_timeout`, which every wait here re-checks.
        self.p.sink.wake_when_ready(std::thread::current());
        let why = loop {
            if self.p.stop.load(Ordering::Acquire) {
                break ExitWhy::Stopped;
            }
            if self.must_overflow {
                break ExitWhy::EncoderFault(MUST_OVERFLOW.to_string());
            }
            match self.pass() {
                Pass::Next => {}
                Pass::Exit(why) => break why,
            }
        };
        tracing::info!(session = %self.p.session, ?why, "FR-135 R8: the encode stage ended");
        // The held transitions, then the last word, are not try_send's to
        // lose: the controller waits on them, in order (#5008 M2).
        for held in self.must.drain(..) {
            if self.p.events.blocking_send(held).is_err() {
                return;
            }
        }
        let _ = self.p.events.blocking_send(StageEvent::Exited { why });
    }

    /// FR-101 P4b-2 — the idle limit's screen leg, for every codec on the
    /// stage. The old pumps called `session_idle::note_frame` on each real
    /// capture, which takes the screen's lock and can write a line (FR-167
    /// D28). Here the pass samples at most once a second, only while `armed`
    /// (`session_idle::armed`, one atomic load, passed in so a test decides
    /// it), and hands the sample to the shell as [`StageEvent::Screen`], which
    /// notes it (`session_idle::note_sample`). Whether a sample went.
    fn offer_screen(&mut self, frame: &Frame, now: Instant, armed: bool) -> bool {
        if !armed || self.screen_due.is_some_and(|due| now < due) {
            return false;
        }
        self.screen_due = Some(now + crate::session_idle::ANALYZE_EVERY);
        match crate::session_idle::sample(frame, now) {
            Some(sample) => self.emit(StageEvent::Screen(sample)),
            None => false,
        }
    }

    /// Send one event; false when the controller is gone. A transition the
    /// channel has no room for is held, and goes ahead of anything newer; a
    /// sample is counted lost (#5008 M2, [`StageEvent::must_deliver`]).
    fn emit(&mut self, event: StageEvent) -> bool {
        use tokio::sync::mpsc::error::TrySendError;
        while let Some(held) = self.must.pop_front() {
            match self.p.events.try_send(held) {
                Ok(()) => {}
                Err(TrySendError::Full(held)) => {
                    self.must.push_front(held);
                    break;
                }
                Err(TrySendError::Closed(_)) => return false,
            }
        }
        let must = event.must_deliver();
        if !self.must.is_empty() {
            // Still behind: a sample would overtake the held transitions (an
            // `Encoded` ahead of its encoder's `Built`), so it is lost here.
            if must {
                self.hold(event);
            } else {
                self.events_lost += 1;
                self.lost_unreported += 1;
            }
            return true;
        }
        if self.lost_unreported > 0 {
            let lost = StageEvent::Fault {
                at: Instant::now(),
                what: StageFault::EventsLost {
                    count: self.lost_unreported,
                },
            };
            if self.p.events.try_send(lost).is_ok() {
                self.lost_unreported = 0;
            }
        }
        match self.p.events.try_send(event) {
            Ok(()) => true,
            Err(TrySendError::Full(event)) if must => {
                self.hold(event);
                true
            }
            Err(TrySendError::Full(_)) => {
                // Counted, and reported as `Fault{EventsLost}` once room
                // returns: the controller warns then (no log line here, D28).
                self.events_lost += 1;
                self.lost_unreported += 1;
                true
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }

    /// Hold a transition for the next `emit`. Past [`MUST_DEPTH`] it is not
    /// held: the stage ends as a fault at the top of the next pass, so a
    /// controller that far behind ends the session's media with a reason
    /// (`media_plan::encoder_fault`) instead of running it on a wrong state.
    fn hold(&mut self, event: StageEvent) {
        if self.must.len() < MUST_DEPTH {
            self.must.push_back(event);
        } else {
            self.must_overflow = true;
        }
    }

    /// `Dropped`, with this pass's stall facts: a pass that took no frame.
    fn dropped(&mut self, why: DropWhy, real: bool) -> bool {
        let ev = StageEvent::Dropped {
            at: Instant::now(),
            why,
            real,
            motion: Vec::new(),
            damage_pm: None,
            stalled: self.stalled,
            stalls_total: self.watch.stalls_total(),
        };
        self.emit(ev)
    }

    /// `Dropped` for a frame this pass took: its motion and damage go with
    /// it (see [`StageEvent::Dropped`]).
    fn dropped_taken(
        &mut self,
        why: DropWhy,
        real: bool,
        frame: &Frame,
        motion: &mut Vec<Motion>,
    ) -> bool {
        let damage_pm = damage_pm_of(real, motion, frame);
        let ev = StageEvent::Dropped {
            at: Instant::now(),
            why,
            real,
            motion: std::mem::take(motion),
            damage_pm,
            stalled: self.stalled,
            stalls_total: self.watch.stalls_total(),
        };
        self.emit(ev)
    }

    /// Park until `until`, a sink wake or a stop; never past it.
    fn park_until(&self, until: Instant) {
        let now = Instant::now();
        if until > now && !self.p.stop.load(Ordering::Acquire) {
            std::thread::park_timeout(until - now);
        }
    }

    /// Sleep until `until` whatever wakes the thread (a sink's unpark, a
    /// spurious one), short of a stop: the old pump's `tokio::time::sleep`,
    /// so the gate's cadence, the pace and the drain keep their length.
    fn sleep_until(&self, until: Instant) {
        loop {
            let now = Instant::now();
            if now >= until || self.p.stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::park_timeout(until - now);
        }
    }

    /// One pass (module docs, steps 1-11).
    fn pass(&mut self) -> Pass {
        let pass_from = Instant::now();
        self.stalled = self.turn();
        let stalled = self.stalled;
        self.p.followers.beat();
        self.window.passes += 1;
        if std::mem::take(&mut self.rebuild_after_error) {
            self.drop_encoder();
        }

        // 1. The plan, and the replacements that finished. Bounded: a publish
        // under way leaves this pass on the last plan (#5008 m3).
        let plan = self.p.cell.load_or(&self.plan);
        self.plan = plan;
        if plan.stage.reopen_epoch > self.seen_reopen_epoch {
            self.seen_reopen_epoch = plan.stage.reopen_epoch;
            if self.encoder.is_some() {
                self.drop_encoder();
            }
        }
        self.adopt_finished(&plan);

        // 2. The sink's own Full: park on I1 (R7, I7), timed as pass work.
        let mut sink_park = Duration::ZERO;
        loop {
            match self.p.sink.state() {
                SinkState::Closed => return Pass::Exit(ExitWhy::SinkClosed),
                SinkState::Full => {
                    let from = Instant::now();
                    self.park_until(from + SINK_PARK_SLICE);
                    sink_park += from.elapsed();
                    if self.p.stop.load(Ordering::Acquire) {
                        return Pass::Exit(ExitWhy::Stopped);
                    }
                }
                SinkState::Ready | SinkState::NotOpen => break,
            }
        }
        self.phases.sink_us += u64::try_from(sink_park.as_micros()).unwrap_or(u64::MAX);

        // 3. The capacity gate, over the plan's triple.
        let gate_from = Instant::now();
        let gate = self.gate(&plan, gate_from, stalled);
        self.phases.gate_us += us_since(gate_from);
        if let Some(skip) = gate {
            self.p.source.hold();
            // #5008 review M5: the plan's rate applies on a shut pass too. The
            // old loop started a wanted swap at its loop top, before its gate,
            // and applied an in-place decrease in its gate arm; at step 8 only,
            // a rebuild-bound encoder's replacement for a decrease taken while
            // the gate is shut would wait for the gate to open, and the frames
            // after the congestion would leave at the old rate for the open.
            self.apply_rate(&plan);
            if !self.emit(StageEvent::GateSkip(skip)) {
                return Pass::Exit(ExitWhy::Stopped);
            }
            let t = Instant::now();
            self.sleep_until(gate_from + GATE_PASS);
            self.phases.gate_us += us_since(t);
            return Pass::Next;
        }
        let capacity_at_gate = self.p.sink.capacity();
        let inflight_at_gate = self.p.sink.inflight();

        // 4. The pace (the governor's, published), and the drain.
        let paced = plan.stage.paced.then_some(plan.fps);
        self.p.source.pace(paced);
        // FR-135 R12 C14: the pumps' grid, `pace::PaceGrid`.
        if let Some(due) = self.pace.ahead(paced, Instant::now()) {
            let t = Instant::now();
            self.sleep_until(due);
            self.phases.pace_us += us_since(t);
        }
        self.pace.took(paced, Instant::now());
        self.p.source.due(self.pace.due());
        if let Some(until) = plan.stage.drain_until
            && Instant::now() < until
        {
            // FR-59 P4. The old pump took a frame and then slept; the stage
            // drains BEFORE its take, so the slot (which keeps only the newest)
            // hands the freshest frame once the drain ends.
            if !self.dropped(DropWhy::Drain, false) {
                return Pass::Exit(ExitWhy::Stopped);
            }
            self.sleep_until((Instant::now() + DRAIN_PASS).min(until));
            return Pass::Next;
        }

        // 5. The newest frame, or the last one again at the keepalive.
        let take_from = Instant::now();
        let locks = Locks::now();
        let taken = self.p.source.take(take_from + TAKE_WAIT);
        self.phases.capture_us += us_since(take_from);
        let (frame, real, captured_at, mut motion) = match taken {
            Taken::Frame(frame, captured_at, motion) => {
                let frame = Arc::new(frame);
                if locks.differs(std::mem::replace(&mut self.locks, locks))
                    && self.encoder.is_some()
                {
                    self.drop_encoder(); // #5632 — some keep a picture back.
                }
                (self.last_good, self.covered) = (Some(frame.clone()), false);
                self.last_capture_at = Instant::now();
                self.window.frames_captured += 1;
                // FR-101 P4b-2 — a real capture, never a keepalive: the idle
                // limit's screen leg, sampled here and noted by the shell.
                self.offer_screen(&frame, self.last_capture_at, crate::session_idle::armed());
                (frame, true, captured_at, motion)
            }
            Taken::Empty => {
                self.window.frames_empty += 1;
                let waits = self.p.source.waits_for();
                crate::lock_overlay::cover(
                    &mut self.last_good,
                    &mut self.locks,
                    &mut self.covered,
                    waits,
                );
                if self.covered && self.encoder.is_some() {
                    self.drop_encoder(); // A fresh one comes with the display.
                }
                if waits.is_some_and(|why| !why.over_a_picture()) {
                    return Pass::Next;
                }
                match self.last_good.clone() {
                    Some(f) if self.last_capture_at.elapsed() >= plan.stage.keepalive => {
                        self.last_capture_at = Instant::now();
                        self.window.frames_keepalive += 1;
                        // The source's say on what a keepalive shows (the
                        // lock overlay's, #5009 review M1); kept, so the next
                        // keepalive starts from what this one encoded.
                        let f = self.p.source.keepalive(f);
                        self.last_good = Some(f.clone());
                        (f, false, None, Vec::new())
                    }
                    _ => return Pass::Next,
                }
            }
            Taken::Stopped(e) => return Pass::Exit(ExitWhy::CaptureStopped(e)),
        };
        let native = frame.native_dims();
        let native_packed = pack_dims(native.0, native.1);
        self.p.native_dims.store(native_packed, Ordering::Relaxed);

        // 6. Serve, skip or open; a dims or rate-of-frames move.
        let target = plan.stage.target;
        self.move_dims(&plan, native);
        let pinned = self.dims_open.as_ref().and(self.built_target);
        let effective = pinned.unwrap_or(target);
        let cap = match effective {
            TargetResolution::Native => None,
            TargetResolution::Fixed { width, height } => Some((width, height)),
        };
        if self.last_output_cap != Some(cap) {
            self.last_output_cap = Some(cap);
            self.p.source.set_output_cap(cap);
            self.stale_budget = StaleBudget::FULL;
        }
        let step = super::plan::frame_step(
            &FrameFacts {
                dims: (frame.width, frame.height),
                native,
                scalable: frame.pixel_format == PixelFormat::Bgra,
                keepalive: !real,
                plan_target: target,
                pinned,
                encoder: self.encoder_dims,
            },
            &mut self.stale_budget,
        );
        let Some(frame_target) = step.target() else {
            self.dropped_taken(DropWhy::Stale, real, &frame, &mut motion);
            return Pass::Next;
        };
        let pre_scale = (frame.width, frame.height);
        let scale_from = Instant::now();
        let frame =
            super::resample::apply_target_resolution(&mut self.resampler, frame, frame_target);
        self.phases.scale_us += us_since(scale_from);
        if (frame.width, frame.height) != pre_scale {
            self.window.scale_ops += 1;
        }
        let dims = (frame.width, frame.height);
        let encoded_packed = pack_dims(dims.0, dims.1);
        self.p.encoded_dims.store(encoded_packed, Ordering::Relaxed);
        if matches!(step, FrameStep::Open(_)) {
            // #5003 A8: the open's rate is the controller's (`plan::open_rate`
            // under the ceiling at THESE dims, after the open's own tick on a
            // rebuild). Asked once per dims; the frame is dropped, and the
            // stage opens on the answer to its latest ask, one pass later
            // (A15: about one frame interval of time to first frame, at most
            // the keepalive on a still screen).
            let answered = self.open_ask != 0
                && plan.stage.open_ask == self.open_ask
                && plan.stage.open_for == dims
                && plan.stage.open_bps > 0;
            if !answered {
                let sent = if self.asked_dims == Some(dims) {
                    self.dropped_taken(DropWhy::NoEncoder, real, &frame, &mut motion)
                } else {
                    self.open_ask += 1;
                    self.asked_dims = Some(dims);
                    let ask = OpenAsked {
                        at: Instant::now(),
                        ask: self.open_ask,
                        dims,
                        native,
                        capacity: self.p.sink.capacity(),
                        rebuild: self.encoder_seq > 0,
                        real,
                        stalled,
                        stalls_total: self.watch.stalls_total(),
                    };
                    self.emit(StageEvent::OpenAsked(ask))
                };
                if !sent {
                    return Pass::Exit(ExitWhy::Stopped);
                }
                return Pass::Next;
            }
            if let Err(why) = self.open(&plan, &frame, frame_target) {
                return Pass::Exit(why);
            }
        }

        // 7. The key frame: the plan's ask and the backstop are this pass's
        // forces (the old pump's `force_keyframe_this_iter`); the chain
        // rule's resync was asked of the encoder in an earlier pass, so, as
        // there, it rides the next frame encoded and exempts none from the skip.
        let now = Instant::now();
        let asked = plan.stage.idr_epoch > self.seen_idr_epoch;
        let backstop = self.encoder.is_some() && self.p.kf_gate.backstop_due(now);
        if backstop && self.p.kf_gate.take_backstop_log() {
            self.emit(StageEvent::Note {
                at: now,
                what: StageNote::BackstopEngaged,
            });
        }
        let forced = self.encoder.is_some() && (asked || backstop);
        self.p.kf_gate.arm_if_forced(forced, now);
        if let RebuildVerdict::Rebuild { pending_ms } = self.p.kf_gate.rebuild_fallback(now) {
            // rc.217: the encoder sat on a forced key frame. Dropped for a
            // fresh open, which guarantees one; the controller logs it.
            self.drop_encoder();
            self.emit(StageEvent::Fault {
                at: now,
                what: StageFault::ForceIgnored { pending_ms },
            });
        }

        // 9. The viewer-rate skip (rc.188), never on a key frame (#4513).
        let fresh = self.encoder.as_ref().is_some_and(|e| e.facts().fresh);
        if self.skip(plan.stage.skip_divisor, forced || fresh) {
            self.dropped_taken(DropWhy::ViewerSkip, real, &frame, &mut motion);
            return Pass::Next;
        }
        if self.encoder.is_none() {
            self.dropped_taken(DropWhy::NoEncoder, real, &frame, &mut motion);
            return Pass::Next;
        }

        // 8. The plan's transport profile (#5004), then its rate: in place, or
        // a replacement off the thread.
        self.apply_profile(&plan);
        self.apply_rate(&plan);

        // 10. Encode.
        if forced && asked {
            self.seen_idr_epoch = plan.stage.idr_epoch;
        }
        let force_idr = forced || std::mem::take(&mut self.resync);
        let Some(enc) = self.encoder.as_mut() else {
            return Pass::Next;
        };
        let encode_from = Instant::now();
        let packets = match enc.encode(&frame, force_idr) {
            Ok(p) => {
                self.err_ladder.on_success();
                p
            }
            Err(e) => {
                // rc.443's ladder; the controller writes its line.
                let action = self.err_ladder.on_error(&e);
                return match action {
                    EncodeErrorAction::ExitPump => Pass::Exit(ExitWhy::EncoderFault(e.to_string())),
                    EncodeErrorAction::Rebuild | EncodeErrorAction::Retry => {
                        let rebuild = action == EncodeErrorAction::Rebuild;
                        self.rebuild_after_error = rebuild;
                        self.emit(StageEvent::Fault {
                            at: Instant::now(),
                            what: StageFault::Encode {
                                error: e.to_string(),
                                rebuild,
                                consecutive: self.err_ladder.consecutive(),
                            },
                        });
                        Pass::Next
                    }
                };
            }
        };
        let encode_us = us_since(encode_from);
        self.phases.encode_us += encode_us;
        self.window.frames_encoded += 1;
        let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
        let mut qp = (0u64, 0i32, 0u64);
        for q in packets.iter().filter_map(|p| p.qp) {
            qp.0 += u64::try_from(q.max(0)).unwrap_or(0);
            qp.1 = qp.1.max(q);
            qp.2 += 1;
        }
        let key = packets.iter().any(|p| p.is_keyframe);

        // The sink's channel not open: drop it, and the controller asks a key
        // frame (rc.97), as the old pump does. ⚠️ The stage's own resync too,
        // as a shed sets it: `Dropped` is a sample, lost on a full channel,
        // and the old loop's ask was an atomic nothing loses. Without it the
        // first frame handed after the open can be a delta, which the viewer's
        // decoder refuses until its own probe asks (#5008 review P2-5).
        if self.p.sink.state() == SinkState::NotOpen {
            self.resync = true;
            self.dropped_taken(DropWhy::NotOpen, real, &frame, &mut motion);
            return Pass::Next;
        }

        // The hand-off: followers first, then the chain rule and the sink.
        let send_from = Instant::now();
        let (mut handed, mut shed, mut withheld, mut resync_asks) = (0usize, 0u32, 0u32, 0u32);
        let mut key_handed = false;
        let mut handed_at = send_from;
        for pkt in packets {
            // #5004 — the record carries bit 1 on a discardable frame (FR-148
            // P4b-6 6d, libvpx's TL1). Every other encoder marks none
            // discardable, so its record is `frame_video_bytes`' byte for byte.
            let wire = bytes::Bytes::from(super::layering::record_bytes(
                &pkt,
                crate::peer::agent_epoch_us(),
            ));
            self.p
                .followers
                .fan_out(&wire, pkt.is_keyframe, native_packed, encoded_packed);
            let chain = self.p.kf_gate.chain_rule(pkt.is_keyframe, Instant::now());
            if chain.ask {
                self.resync = true;
                resync_asks += 1;
            }
            if !chain.hand_off {
                withheld += 1;
                continue;
            }
            let len = wire.len();
            let epoch = self.p.send_epoch.load(Ordering::Relaxed);
            match self.p.sink.submit(epoch, Instant::now(), wire) {
                Submitted::Taken => {
                    handed += len;
                    handed_at = Instant::now();
                    if pkt.is_keyframe {
                        self.p.kf_gate.on_key_frame_queued();
                        key_handed = true;
                    }
                }
                Submitted::Full => {
                    shed += 1;
                    // #5004 — a shed breaks the chain only when a later frame
                    // predicts from the frame shed: a discardable one asks no
                    // key frame (the VP9 pump's `layering::on_shed`). Always
                    // true off libvpx, so every FFmpeg shed asks one, as today.
                    if super::layering::shed_asks_key_frame([&pkt])
                        && self.p.kf_gate.on_shed(Instant::now())
                    {
                        self.resync = true;
                        resync_asks += 1;
                    }
                }
                Submitted::Closed => return Pass::Exit(ExitWhy::SinkClosed),
            }
        }
        self.phases.send_us += us_since(send_from);
        self.window.chain_withheld = self.p.kf_gate.chain_withheld();

        // 11. Report it.
        let damage_pm = damage_pm_of(real, &motion, &frame);
        let facts = match self.encoder.as_ref() {
            Some(e) => e.facts(),
            None => return Pass::Next,
        };
        let encoded = Encoded {
            at_gate: gate_from,
            capacity_at_gate,
            inflight_at_gate,
            plan_epoch: plan.epoch,
            real,
            key,
            forced: force_idr,
            bytes,
            handed,
            handed_at,
            key_handed,
            shed,
            withheld,
            resync_asks,
            backstop_ask: backstop && forced,
            encode_us,
            dims,
            native,
            captured_at,
            capture_us: frame.monotonic_us,
            motion,
            damage_pm,
            qp,
            facts,
            sink_park,
            stalled,
            stalls_total: self.watch.stalls_total(),
            encoder_seq: self.encoder_seq,
        };
        if handed == 0 && shed > 0 {
            self.dropped(DropWhy::SinkFull, real);
        }
        if !self.emit(StageEvent::Encoded(Box::new(encoded))) {
            return Pass::Exit(ExitWhy::Stopped);
        }
        self.maybe_window(pass_from);
        Pass::Next
    }

    /// The pass's stall verdict (FR-79): the previous pass, closed at this
    /// one's top. Every stall counts; the watch hands a pass back only when
    /// its STALL line is due (`PassWatch::LOG_EVERY`), and that goes to the
    /// controller, which writes the line (D28: no log in the pass).
    fn turn(&mut self) -> bool {
        let phases = self.phases;
        let before = self.watch.stalls_total();
        let due = self.watch.turn_with(|| phases);
        if let Some(pass) = due {
            self.emit(StageEvent::Stall(Box::new(pass)));
        }
        self.watch.stalls_total() > before
    }

    /// Every [`WINDOW_EVERY`]: the stage's half of the heartbeat.
    fn maybe_window(&mut self, now: Instant) {
        if now.duration_since(self.window_at) < WINDOW_EVERY {
            return;
        }
        self.window_at = now;
        let mut w = std::mem::take(&mut self.window);
        // FR-65: the open pass was marked against these accumulators; without
        // the rebase it would lose its phases to `other` (stall.rs `rebase`).
        let before = self.phases;
        w.phases = std::mem::take(&mut self.phases);
        self.watch.rebase(before, self.phases);
        w.iter_us_max = self.watch.window_iter_us_max();
        w.stalled_passes = self.watch.window_stalls();
        w.stalls_total = self.watch.stalls_total();
        w.events_lost = self.events_lost;
        w.chain_withheld = self.p.kf_gate.chain_withheld();
        if let Some(e) = self.encoder.as_mut() {
            w.backend = e.stats();
            w.facts = Some(e.facts());
        }
        w.dims = self.encoder_dims.unwrap_or((0, 0));
        self.watch.reset_window();
        self.window.dims_swaps = 0;
        self.emit(StageEvent::Window(Box::new(w)));
    }

    fn drop_encoder(&mut self) {
        let t = Instant::now();
        self.encoder = None;
        self.phases.close_us += us_since(t);
        self.encoder_dims = None;
        self.profile = None;
        self.dims_open = None;
        self.rate_open = None;
        self.asked_bps = None;
    }

    /// Step 8's first half (#5004): a transport profile the live encoder was
    /// not opened at or told, told once ([`StageBackend::apply_profile`]).
    fn apply_profile(&mut self, plan: &Plan) {
        let want = plan.stage.constrained;
        if self.profile == Some(want) {
            return;
        }
        let Some(enc) = self.encoder.as_mut() else {
            return;
        };
        let t = Instant::now();
        enc.apply_profile(want);
        let us = us_since(t);
        self.phases.apply_us += us;
        self.window.apply_us_max = self.window.apply_us_max.max(us);
        self.profile = Some(want);
    }

    /// The capacity gate (step 3): `Some` when shut, with what shut it.
    fn gate(&mut self, plan: &Plan, at: Instant, stalled: bool) -> Option<GateSkip> {
        let inflight = self.p.sink.inflight();
        let (bytes, measured_wait_ms) = if plan.stage.constrained {
            (inflight >= plan.queue_budget_bytes, 0.0)
        } else {
            if let Some(avg) = self.p.sink.send_wait_avg_ms(&mut self.gate_send_wait) {
                self.wait_ema_ms = 0.7 * self.wait_ema_ms + 0.3 * avg;
            }
            let wait = self.wait_ema_ms.max(self.p.sink.head_age_ms(at));
            (
                super::rate_profile::direct_gate_trips(
                    inflight,
                    plan.queue_budget_bytes,
                    plan.queue_hard_budget_bytes,
                    wait,
                    plan.queue_lag_bound_ms,
                ),
                wait,
            )
        };
        let capacity = self.p.sink.capacity();
        let full = capacity == 0;
        let follower = self.p.followers.congested();
        let hold = plan.stage.gate_hold;
        (full || bytes || follower || hold).then_some(GateSkip {
            at,
            full,
            bytes,
            follower,
            hold,
            capacity,
            inflight,
            measured_wait_ms,
            plan_epoch: plan.epoch,
            stalled,
            stalls_total: self.watch.stalls_total(),
        })
    }

    /// rc.188's divisor, the counter moved here from the governor
    /// (`RateGovernor::should_skip_delta_frame`): a frame coded as a key frame
    /// is never skipped and does not count.
    fn skip(&mut self, divisor: u32, key: bool) -> bool {
        if divisor > 1 && !key {
            if self.skip_counter + 1 < divisor {
                self.skip_counter += 1;
                return true;
            }
            self.skip_counter = 0;
        }
        false
    }

    /// An open at the plan's answer (`open_bps`) and the frame's dims
    /// (`FrameStep::Open`, #5003 A8).
    fn open(
        &mut self,
        plan: &Plan,
        frame: &Arc<Frame>,
        frame_target: TargetResolution,
    ) -> Result<(), ExitWhy> {
        let dims = (frame.width, frame.height);
        let at = OpenAt {
            dims,
            fps: plan.stage.open_fps,
            bps: plan.stage.open_bps,
            chroma: plan.stage.chroma,
            cq_bias: plan.stage.cq_bias,
            constrained: plan.stage.constrained,
        };
        let capture_gpu = self.p.opener.gpu_frame(frame);
        let from = Instant::now();
        let opened = self.p.opener.open(&at, frame);
        let open_us = us_since(from);
        self.phases.open_us += open_us;
        self.window.open_us_max = self.window.open_us_max.max(open_us);
        match opened {
            Ok((backend, trail)) => {
                let facts = backend.facts();
                self.p.send_epoch.fetch_add(1, Ordering::Relaxed);
                self.encoder = Some(backend);
                self.encoder_dims = Some(dims);
                self.profile = Some(at.constrained);
                self.encoder_fps = at.fps;
                self.built_target = Some(frame_target);
                // An inline open supersedes any replacement still opening:
                // its result is never adopted (the old pump's).
                self.dims_open = None;
                self.rate_open = None;
                self.encoder_seq += 1;
                self.asked_bps = Some(at.bps);
                self.asked_dims = None;
                self.emit(StageEvent::Built(Box::new(Built {
                    at: Instant::now(),
                    facts,
                    bps: at.bps,
                    open_us,
                    trail,
                    capture_backend: self.p.capture_backend,
                    capture_gpu,
                    cq_bias: at.cq_bias,
                    target: frame_target,
                    encoder_seq: self.encoder_seq,
                    open_ask: self.open_ask,
                })));
                Ok(())
            }
            Err(fault) => Err(ExitWhy::NoEncoder(fault.error, fault.trail)),
        }
    }

    /// FR-70 M2: a dims move, or FR-119 P2b-2's frame-rate move, opens its
    /// replacement off the thread at the plan's rate.
    fn move_dims(&mut self, plan: &Plan, native: (u32, u32)) {
        // #5003 A7: a plan produced before the controller heard of this
        // encoder carries a `replace_bps` rated for the one before it.
        if plan.stage.encoder_seq != self.encoder_seq {
            return;
        }
        let (Some(built), None, Some(enc_dims), Some(enc)) = (
            self.built_target,
            self.dims_open.as_ref(),
            self.encoder_dims,
            self.encoder.as_ref(),
        ) else {
            return;
        };
        let dims_move = super::plan::dims_move(native, plan.stage.target, built, enc_dims);
        let want_fps = plan.stage.swap_fps;
        let fps_move =
            want_fps != self.encoder_fps && self.fps_retry_at.is_none_or(|t| Instant::now() >= t);
        if dims_move.is_none() && !fps_move {
            return;
        }
        let (to_dims, to_target) = dims_move.unwrap_or((enc_dims, built));
        let to_fps = if fps_move { want_fps } else { self.encoder_fps };
        let t = Instant::now();
        if plan.stage.replace_bps == 0 {
            // The controller has not rated this move yet (design §4): it
            // does on the next event, and the move waits for it.
            return;
        }
        let spec = enc.spec_for(to_dims.0, to_dims.1, to_fps, plan.stage.replace_bps);
        self.phases.enc_cmd_us += us_since(t);
        // No spec: this backend has no replacement for the move. The old pump
        // did nothing then either; the frame takes `FrameStep::Open` once the
        // capture's cap moves.
        let Some(spec) = spec else {
            return;
        };
        let kind = if dims_move.is_some() {
            Replaced::Dims
        } else {
            Replaced::Fps
        };
        match self.spawn_build(spec, kind, plan.epoch, Some(to_target)) {
            Ok(pending) => {
                self.dims_open = Some(pending);
                self.emit(StageEvent::Note {
                    at: Instant::now(),
                    what: StageNote::Replacing {
                        from: enc_dims,
                        to: to_dims,
                        from_fps: self.encoder_fps,
                        to_fps,
                        bps: plan.stage.replace_bps,
                        kind,
                    },
                });
            }
            Err(error) => self.replacement_failed(kind, error),
        }
    }

    /// Step 8: the plan's rate, once per plan rate (#5003 A7).
    fn apply_rate(&mut self, plan: &Plan) {
        let bps = plan.bitrate_bps;
        if bps == 0
            || plan.stage.encoder_seq != self.encoder_seq
            || self.asked_bps == Some(bps)
            || self.rate_open.is_some()
        {
            return;
        }
        let Some(enc) = self.encoder.as_mut() else {
            return;
        };
        // Already running at it (an open or an adoption landed there): no
        // call, so no reconfigure and no IDR.
        if enc.facts().maxrate_bps == bps {
            self.asked_bps = Some(bps);
            return;
        }
        let t = Instant::now();
        let applied = enc.apply_rate(bps);
        let us = us_since(t);
        self.phases.apply_us += us;
        self.window.apply_us_max = self.window.apply_us_max.max(us);
        self.asked_bps = Some(bps);
        if applied == RateApplied::InPlace {
            return;
        }
        let (dims, fps) = (self.encoder_dims.unwrap_or((0, 0)), self.encoder_fps);
        let spawned = match enc.spec_for(dims.0, dims.1, fps, bps) {
            Some(spec) => self.spawn_build(spec, Replaced::Rate, plan.epoch, None),
            None => Err("the encoder has no replacement for a rate move".to_string()),
        };
        match spawned {
            Ok(pending) => self.rate_open = Some(pending),
            Err(error) => self.replacement_failed(Replaced::Rate, error),
        }
    }

    /// A replacement that could not be started or did not open: the live
    /// encoder stays. A frame-rate one is not asked again for a while
    /// (FR-119 P2b-2's `FPS_SWAP_RETRY`).
    fn replacement_failed(&mut self, kind: Replaced, error: String) {
        if kind == Replaced::Fps {
            self.fps_retry_at = Some(Instant::now() + FPS_SWAP_RETRY);
        }
        self.emit(StageEvent::Fault {
            at: Instant::now(),
            what: StageFault::Replacement { error, kind },
        });
    }

    fn spawn_build(
        &self,
        spec: <O::Backend as StageBackend>::Spec,
        kind: Replaced,
        spawned_epoch: u64,
        target: Option<TargetResolution>,
    ) -> Result<Pending<<O::Backend as StageBackend>::Replacement>, String> {
        let (tx, done) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name(format!("rc-build-{}", self.p.session))
            .spawn(move || {
                let _ = tx.send(<O::Backend as StageBackend>::build(spec));
            })
            .map(|_| Pending {
                done,
                kind,
                started: Instant::now(),
                spawned_epoch,
                target,
                answer: None,
            })
            .map_err(|e| format!("no builder thread: {e}"))
    }

    /// Step 1's adoption of finished replacements, at a frame boundary.
    fn adopt_finished(&mut self, plan: &Plan) {
        let swap_from = Instant::now();
        if let Some(mut pending) = self.dims_open.take_if(|p| p.poll()) {
            let done = pending.answer.take().expect("poll held an answer");
            self.land(pending, done);
        }
        let quiet = plan
            .stage
            .rate_adopt_after
            .is_none_or(|t| Instant::now() >= t);
        if quiet && let Some(mut pending) = self.rate_open.take_if(|p| p.poll()) {
            let done = pending.answer.take().expect("poll held an answer");
            self.land(pending, done);
        }
        self.phases.swap_us += us_since(swap_from);
    }

    fn land(
        &mut self,
        pending: Pending<<O::Backend as StageBackend>::Replacement>,
        done: anyhow::Result<<O::Backend as StageBackend>::Replacement>,
    ) {
        let kind = pending.kind;
        let open_us = us_since(pending.started);
        match done {
            Ok(replacement) => {
                let (dims, fps) = <O::Backend as StageBackend>::replacement_shape(&replacement);
                // A rate replacement built for dims or a frame rate the
                // encoder has since left is stale: discarded, as the old pump
                // does.
                let stale = kind == Replaced::Rate
                    && (self.encoder_dims.is_some_and(|d| d != dims) || fps != self.encoder_fps);
                let Some(enc) = self.encoder.as_mut() else {
                    return;
                };
                let t = Instant::now();
                let adopted = !stale && enc.adopt(replacement);
                let us = us_since(t);
                self.phases.apply_us += us;
                self.window.apply_us_max = self.window.apply_us_max.max(us);
                if !adopted {
                    // The plan's rate is not asked again until the controller
                    // moves it (#5003 A7): its swap ends on this fault.
                    self.emit(StageEvent::Fault {
                        at: Instant::now(),
                        what: StageFault::Refused { kind },
                    });
                    return;
                }
                self.encoder_seq += 1;
                self.p.send_epoch.fetch_add(1, Ordering::Relaxed);
                if kind != Replaced::Rate {
                    self.encoder_dims = Some(dims);
                    if fps != self.encoder_fps {
                        self.fps_retry_at = None;
                    }
                    self.encoder_fps = fps;
                    if let Some(target) = pending.target {
                        self.built_target = Some(target);
                    }
                    self.window.dims_swaps += 1;
                }
                let facts = enc.facts();
                // Running at what it was built at; the plan for the new count
                // moves it from there (A7).
                self.asked_bps = Some(facts.maxrate_bps);
                self.emit(StageEvent::Adopted {
                    at: Instant::now(),
                    kind,
                    facts,
                    open_us,
                    spawned_epoch: pending.spawned_epoch,
                    encoder_seq: self.encoder_seq,
                });
            }
            Err(e) => self.replacement_failed(kind, e.to_string()),
        }
    }
}

/// FR-112 P1 — the stage's thread is the session's encoder thread: it asks
/// for its clock first thing, before it opens an encoder or starts a thread
/// of its own, by what encodes on it, as FR-70 M1's encoder thread does
/// (`encode::thread`). On Linux the threads it starts later inherit the
/// clamp: libvpx's workers at the first encode, an FFmpeg open's own, and the
/// builder's. Outside the pass: the ask reads its switch and says its line
/// once per process.
fn ask_for_the_clock<B: StageBackend>() -> super::clock::Outcome {
    super::clock::ask_for_encoder_thread(B::HARDWARE)
}

// ─── The production ends: R4b's reader and R7's sink ────────────────────────

impl FrameSource for crate::capture::stage::StageReader {
    fn take(&mut self, deadline: Instant) -> Taken {
        match self.take_blocking(deadline) {
            Ok(Some((frame, took))) => Taken::Frame(frame, Some(took.captured_at), took.motion),
            Ok(None) => Taken::Empty,
            Err(e) => Taken::Stopped(e),
        }
    }
    fn set_output_cap(&mut self, cap: Option<(u32, u32)>) {
        crate::capture::stage::StageReader::set_output_cap(self, cap);
    }
    fn waits_for(&self) -> Option<crate::capture::WaitFor> {
        crate::capture::stage::StageReader::waits_for(self)
    }
    fn hold(&self) {
        crate::capture::stage::StageReader::hold(self);
    }
    fn pace(&self, paced: Option<u32>) {
        crate::capture::stage::StageReader::pace(self, paced);
    }
    fn due(&self, due: Option<Instant>) {
        crate::capture::stage::StageReader::due(self, due);
    }
}

/// A real frame's own damage, permille, when the capture stage judged none
/// (the old pump's area leg on a frame with no staged motion). The resample
/// scales the damage with the frame, so the permille reads alike on either
/// side of it.
fn damage_pm_of(real: bool, motion: &[Motion], frame: &Frame) -> Option<u32> {
    if real && motion.is_empty() {
        frame
            .damage
            .area_permille(u64::from(frame.width) * u64::from(frame.height))
    } else {
        None
    }
}

/// R7's sink as the stage submits to it, with the ledger the session shares
/// with the sink's task (the old pump's `inflight_bytes`).
pub(crate) struct DcSinkPort {
    pub sink: crate::media_sink::DcSink,
    pub inflight: Arc<std::sync::atomic::AtomicUsize>,
}

impl PacketSink for DcSinkPort {
    fn state(&self) -> SinkState {
        self.sink.state()
    }
    fn wake_when_ready(&self, thread: std::thread::Thread) {
        self.sink.wake_when_ready(thread);
    }
    fn submit(&self, epoch: u64, at: Instant, wire: bytes::Bytes) -> Submitted {
        let len = wire.len();
        match self.sink.submit((epoch, at, wire)) {
            Ok(()) => {
                self.inflight.fetch_add(len, Ordering::Relaxed);
                Submitted::Taken
            }
            Err(crate::media_sink::Rejected::Full(_)) => Submitted::Full,
            Err(crate::media_sink::Rejected::Closed(_)) => Submitted::Closed,
        }
    }
    fn capacity(&self) -> usize {
        let f = self.sink.facts();
        f.depth().saturating_sub(f.queued())
    }
    fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Relaxed)
    }
    fn send_wait_avg_ms(&self, since: &mut crate::media_inflight::SendWaitSince) -> Option<f64> {
        since.avg_ms(self.sink.facts().send_wait())
    }
    fn head_age_ms(&self, now: Instant) -> f64 {
        self.sink
            .facts()
            .head_age(now)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
    }
}

#[cfg(test)]
mod tests {
    //! The stage's own proofs (#4984 c.7720865596 §8, #5003 AC3), driven pass
    //! by pass with fakes and no thread of the stage's own, so each cell reads
    //! what one pass did.

    use super::*;
    use crate::capture::{Damage, FrameData};
    use crate::encode::plan::StageFields;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    /// A rate whose replacement the fake builder refuses to open.
    const FAIL_BPS: u32 = 1_234_567;
    const FHD: (u32, u32) = (1920, 1080);

    type Shape = ((u32, u32), u32, u32);

    #[derive(Default)]
    struct Log {
        /// `force_idr` of each encode.
        encodes: Vec<bool>,
        applies: Vec<u32>,
        opens: Vec<OpenAt>,
        specs: Vec<Shape>,
        adopted: Vec<Shape>,
    }

    type SharedLog = Arc<Mutex<Log>>;

    struct FakeBackend {
        log: SharedLog,
        dynamic: bool,
        maxrate: u32,
        dims: (u32, u32),
        fps: u32,
        fresh: bool,
    }

    impl StageBackend for FakeBackend {
        type Replacement = Shape;
        type Spec = Shape;
        const HARDWARE: bool = false;

        fn encode(&mut self, _: &Frame, force_idr: bool) -> anyhow::Result<Vec<EncodedPacket>> {
            self.log.lock().unwrap().encodes.push(force_idr);
            let key = force_idr || self.fresh;
            self.fresh = false;
            Ok(vec![EncodedPacket {
                data: vec![0; 64],
                is_keyframe: key,
                duration_us: 0,
                qp: None,
                discardable: false,
            }])
        }
        fn apply_rate(&mut self, bps: u32) -> RateApplied {
            self.log.lock().unwrap().applies.push(bps);
            if self.dynamic {
                self.maxrate = bps;
                RateApplied::InPlace
            } else {
                RateApplied::NeedsReplacement
            }
        }
        fn spec_for(&self, w: u32, h: u32, fps: u32, bps: u32) -> Option<Shape> {
            let spec = ((w, h), fps, bps);
            self.log.lock().unwrap().specs.push(spec);
            Some(spec)
        }
        fn build(spec: Shape) -> anyhow::Result<Shape> {
            if spec.2 == FAIL_BPS {
                anyhow::bail!("the fake refuses this rate");
            }
            Ok(spec)
        }
        fn replacement_shape(r: &Shape) -> ((u32, u32), u32) {
            (r.0, r.1)
        }
        fn adopt(&mut self, r: Shape) -> bool {
            self.log.lock().unwrap().adopted.push(r);
            (self.dims, self.fps, self.maxrate) = r;
            self.fresh = true;
            true
        }
        fn facts(&self) -> BackendFacts {
            BackendFacts {
                name: "fake",
                hw: false,
                chroma444: false,
                rate_move: if self.dynamic {
                    RateMoveCost::InPlace { idr: false }
                } else {
                    RateMoveCost::Rebuild
                },
                maxrate_bps: self.maxrate,
                fresh: self.fresh,
                dims: self.dims,
                fps: self.fps,
            }
        }
        fn stats(&mut self) -> BackendStats {
            BackendStats::default()
        }
    }

    struct FakeOpener {
        log: SharedLog,
        dynamic: bool,
    }

    impl StageOpener for FakeOpener {
        type Backend = FakeBackend;
        fn open(
            &mut self,
            at: &OpenAt,
            _: &Frame,
        ) -> Result<(FakeBackend, crate::media_plan::OpenTrail), OpenFault> {
            self.log.lock().unwrap().opens.push(*at);
            Ok((
                FakeBackend {
                    log: self.log.clone(),
                    dynamic: self.dynamic,
                    maxrate: at.bps,
                    dims: at.dims,
                    fps: at.fps,
                    fresh: true,
                },
                crate::media_plan::OpenTrail::default(),
            ))
        }
    }

    #[derive(Clone, Default)]
    struct FakeSink {
        capacity: Arc<AtomicUsize>,
        not_open: Arc<AtomicBool>,
        taken: Arc<AtomicUsize>,
    }

    impl PacketSink for FakeSink {
        fn state(&self) -> SinkState {
            if self.not_open.load(Ordering::Relaxed) {
                SinkState::NotOpen
            } else {
                SinkState::Ready
            }
        }
        fn wake_when_ready(&self, _: std::thread::Thread) {}
        fn submit(&self, _: u64, _: Instant, _: bytes::Bytes) -> Submitted {
            if self.capacity.load(Ordering::Relaxed) == 0 {
                Submitted::Full
            } else {
                self.taken.fetch_add(1, Ordering::Relaxed);
                Submitted::Taken
            }
        }
        fn capacity(&self) -> usize {
            self.capacity.load(Ordering::Relaxed)
        }
        fn inflight(&self) -> usize {
            0
        }
        fn send_wait_avg_ms(&self, _: &mut crate::media_inflight::SendWaitSince) -> Option<f64> {
            None
        }
        fn head_age_ms(&self, _: Instant) -> f64 {
            0.0
        }
    }

    type GoesBy = fn();

    #[derive(Clone, Default)]
    struct FakeSource {
        dims: Arc<AtomicU64>,
        takes: Arc<AtomicUsize>,
        holds: Arc<AtomicUsize>,
        /// Nothing new, until it is unset.
        empty: Arc<AtomicBool>,
        /// What goes by during the next take.
        meanwhile: Arc<std::sync::Mutex<Option<GoesBy>>>,
        waits: Arc<std::sync::Mutex<Option<crate::capture::WaitFor>>>,
    }

    fn frame_of(w: u32, h: u32) -> Frame {
        Frame {
            width: w,
            height: h,
            stride: w * 4,
            pixel_format: PixelFormat::Bgra,
            data: FrameData::Cpu(Vec::new()),
            monotonic_us: 0,
            monitor: 0,
            damage: Damage::Unknown,
            source: None,
        }
    }

    impl FrameSource for FakeSource {
        fn take(&mut self, _: Instant) -> Taken {
            self.takes.fetch_add(1, Ordering::Relaxed);
            if let Some(goes_by) = self.meanwhile.lock().unwrap().take() {
                goes_by();
            }
            if self.empty.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
                return Taken::Empty;
            }
            let d = self.dims.load(Ordering::Relaxed);
            let w = u32::try_from(d >> 32).unwrap();
            let h = u32::try_from(d & 0xffff_ffff).unwrap();
            Taken::Frame(frame_of(w, h), Some(Instant::now()), Vec::new())
        }
        fn set_output_cap(&mut self, _: Option<(u32, u32)>) {}
        fn waits_for(&self) -> Option<crate::capture::WaitFor> {
            *self.waits.lock().unwrap()
        }
        fn hold(&self) {
            self.holds.fetch_add(1, Ordering::Relaxed);
        }
        fn pace(&self, _: Option<u32>) {}
        fn due(&self, _: Option<Instant>) {}
    }

    /// A plan with the gate open and nothing asked: constrained, so the byte
    /// gate reads the ledger alone, against a budget nothing reaches.
    fn plan0() -> Plan {
        let mut stage = StageFields::neutral();
        stage.constrained = true;
        stage.keepalive = Duration::from_secs(3600);
        stage.open_fps = 30;
        stage.swap_fps = 30;
        Plan {
            bitrate_bps: 0,
            dims: (0, 0),
            fps: 30,
            queue_budget_bytes: usize::MAX,
            queue_hard_budget_bytes: usize::MAX,
            queue_lag_bound_ms: 0,
            stage,
            epoch: 1,
        }
    }

    struct Rig {
        stage: EncodeStage<FakeOpener, FakeSink, FakeSource, Alone>,
        cell: Arc<PlanCell>,
        rx: tokio::sync::mpsc::Receiver<StageEvent>,
        log: SharedLog,
        sink: FakeSink,
        source: FakeSource,
        plan: Plan,
    }

    impl Rig {
        fn new(dynamic: bool) -> Rig {
            Rig::with_depth(dynamic, EVENT_DEPTH)
        }

        /// A rig whose event channel holds `depth` events (#5008 M2's cells).
        fn with_depth(dynamic: bool, depth: usize) -> Rig {
            let log = SharedLog::default();
            let plan = plan0();
            let cell = Arc::new(PlanCell::new(plan));
            let (events, rx) = tokio::sync::mpsc::channel(depth);
            let sink = FakeSink::default();
            sink.capacity.store(8, Ordering::Relaxed);
            let source = FakeSource::default();
            source
                .dims
                .store(pack_dims(FHD.0, FHD.1), Ordering::Relaxed);
            let stage = EncodeStage::new(Parts {
                session: "t".into(),
                cell: cell.clone(),
                events,
                opener: FakeOpener {
                    log: log.clone(),
                    dynamic,
                },
                sink: sink.clone(),
                source: source.clone(),
                followers: Alone,
                stop: Arc::new(AtomicBool::new(false)),
                native_dims: Arc::new(AtomicU64::new(0)),
                encoded_dims: Arc::new(AtomicU64::new(0)),
                send_epoch: Arc::new(AtomicU64::new(0)),
                kf_gate: KeyframeGate::new(false),
                stall_watch: (false, Duration::from_secs(1)),
                capture_backend: "fake",
            });
            Rig {
                stage,
                cell,
                rx,
                log,
                sink,
                source,
                plan,
            }
        }

        fn publish(&mut self, f: impl FnOnce(&mut Plan)) {
            f(&mut self.plan);
            self.plan.epoch += 1;
            self.cell.publish(&self.plan);
        }

        fn pass(&mut self) {
            assert!(matches!(self.stage.pass(), Pass::Next));
        }

        fn events(&mut self) -> Vec<StageEvent> {
            let mut v = Vec::new();
            while let Ok(e) = self.rx.try_recv() {
                v.push(e);
            }
            v
        }

        /// Ask, answer at `bps`, open: the session's first encoder. Answers
        /// the `Built` and drains the events.
        fn open_at(&mut self, bps: u32) -> Built {
            self.pass();
            let ev = self.events();
            let [StageEvent::OpenAsked(ask)] = ev.as_slice() else {
                panic!("no ask: {ev:?}");
            };
            let (n, dims) = (ask.ask, ask.dims);
            self.publish(|p| {
                p.stage.open_ask = n;
                p.stage.open_for = dims;
                p.stage.open_bps = bps;
            });
            self.pass();
            let built = self.events().into_iter().find_map(|e| match e {
                StageEvent::Built(b) => Some(*b),
                _ => None,
            });
            built.expect("the answered ask opens")
        }

        /// Passes until an event matches, or two seconds: a replacement's
        /// answer comes from the builder thread.
        fn pass_until(&mut self, mut hit: impl FnMut(&StageEvent) -> bool) -> Vec<StageEvent> {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut seen = Vec::new();
            while Instant::now() < deadline {
                self.pass();
                let ev = self.events();
                let found = ev.iter().any(&mut hit);
                seen.extend(ev);
                if found {
                    return seen;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("no matching event in 2 s: {seen:?}");
        }

        fn encoded(ev: &[StageEvent]) -> Vec<&Encoded> {
            ev.iter()
                .filter_map(|e| match e {
                    StageEvent::Encoded(e) => Some(&**e),
                    _ => None,
                })
                .collect()
        }
    }

    #[test]
    fn the_open_is_asked_once_per_dims_and_opens_on_its_answer() {
        let mut r = Rig::new(true);
        r.pass();
        let ev = r.events();
        let [StageEvent::OpenAsked(ask)] = ev.as_slice() else {
            panic!("{ev:?}");
        };
        assert_eq!((ask.ask, ask.dims, ask.native), (1, FHD, FHD));
        assert!(ask.real && !ask.rebuild);
        assert_eq!(ask.capacity, 8, "the open's own tick samples the sink");

        // Unanswered: the frame is dropped and nothing is asked again.
        r.pass();
        r.pass();
        let ev = r.events();
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert!(ev.iter().all(|e| matches!(
            e,
            StageEvent::Dropped {
                why: DropWhy::NoEncoder,
                ..
            }
        )));

        // An answer for other dims opens nothing.
        r.publish(|p| {
            p.stage.open_ask = 1;
            p.stage.open_for = (1280, 720);
            p.stage.open_bps = 2_000_000;
        });
        r.pass();
        assert!(r.log.lock().unwrap().opens.is_empty());
        r.events();

        // The answer to this ask: it opens at the answer's rate, and the same
        // pass encodes.
        r.publish(|p| p.stage.open_for = FHD);
        r.pass();
        let opens = r.log.lock().unwrap().opens.clone();
        assert_eq!(opens.len(), 1);
        assert_eq!(
            (opens[0].dims, opens[0].fps, opens[0].bps),
            (FHD, 30, 2_000_000)
        );
        let ev = r.events();
        let built = ev
            .iter()
            .find_map(|e| match e {
                StageEvent::Built(b) => Some(b),
                _ => None,
            })
            .expect("built");
        assert_eq!(
            (built.encoder_seq, built.open_ask, built.bps),
            (1, 1, 2_000_000)
        );
        let enc = Rig::encoded(&ev);
        assert_eq!(enc.len(), 1);
        assert_eq!(enc[0].encoder_seq, 1);
        assert!(enc[0].key, "a fresh encoder's first frame is a key frame");
    }

    #[test]
    fn a_plan_for_another_encoder_moves_neither_its_rate_nor_its_dims() {
        let mut r = Rig::new(true);
        r.open_at(2_000_000);

        // A plan produced before the controller heard of encoder 1.
        r.publish(|p| p.bitrate_bps = 3_000_000);
        r.pass();
        assert!(r.log.lock().unwrap().applies.is_empty());

        // Its own plan: applied once, however many passes read it.
        r.publish(|p| p.stage.encoder_seq = 1);
        r.pass();
        r.pass();
        r.pass();
        assert_eq!(r.log.lock().unwrap().applies, vec![3_000_000]);

        // A dims move rated for another encoder opens no replacement.
        r.publish(|p| {
            p.stage.encoder_seq = 0;
            p.stage.target = TargetResolution::Fixed {
                width: 1280,
                height: 720,
            };
            p.stage.replace_bps = 1_000_000;
        });
        r.pass();
        assert!(r.log.lock().unwrap().specs.is_empty());
        r.publish(|p| p.stage.encoder_seq = 1);
        r.pass();
        assert_eq!(
            r.log.lock().unwrap().specs,
            vec![((1280, 720), 30, 1_000_000)],
            "the move opens at the plan's rate for the NEW dims (design §4)"
        );
        let ev = r.events();
        assert!(ev.iter().any(|e| matches!(
            e,
            StageEvent::Note {
                what: StageNote::Replacing {
                    kind: Replaced::Dims,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn a_plan_rate_at_the_open_rate_makes_no_call() {
        let mut r = Rig::new(true);
        r.open_at(2_000_000);
        r.publish(|p| {
            p.stage.encoder_seq = 1;
            p.bitrate_bps = 2_000_000;
        });
        r.pass();
        r.pass();
        assert!(
            r.log.lock().unwrap().applies.is_empty(),
            "no reconfigure, so no IDR, for the rate it runs at"
        );
    }

    #[test]
    fn a_failed_rate_replacement_is_not_asked_again_until_the_plan_moves() {
        let mut r = Rig::new(false);
        r.open_at(2_000_000);
        r.publish(|p| {
            p.stage.encoder_seq = 1;
            p.bitrate_bps = FAIL_BPS;
        });
        let ev = r.pass_until(|e| {
            matches!(
                e,
                StageEvent::Fault {
                    what: StageFault::Replacement {
                        kind: Replaced::Rate,
                        ..
                    },
                    ..
                }
            )
        });
        assert!(!ev.iter().any(|e| matches!(e, StageEvent::Adopted { .. })));
        for _ in 0..5 {
            r.pass();
        }
        assert_eq!(r.log.lock().unwrap().applies, vec![FAIL_BPS], "#5003 A7");
        assert_eq!(r.log.lock().unwrap().specs.len(), 1);

        r.publish(|p| p.bitrate_bps = 3_000_000);
        r.pass();
        assert_eq!(r.log.lock().unwrap().applies, vec![FAIL_BPS, 3_000_000]);
    }

    #[test]
    fn a_rate_replacement_held_for_the_quiet_is_kept_and_adopted_after() {
        let mut r = Rig::new(false);
        r.open_at(2_000_000);
        let quiet = Instant::now() + Duration::from_secs(3600);
        r.publish(|p| {
            p.stage.encoder_seq = 1;
            p.bitrate_bps = 3_000_000;
            p.stage.rate_adopt_after = Some(quiet);
        });
        r.pass();
        // The builder answers within this; the quiet holds the answer.
        std::thread::sleep(Duration::from_millis(100));
        for _ in 0..3 {
            r.pass();
        }
        let ev = r.events();
        assert!(!ev.iter().any(|e| matches!(e, StageEvent::Adopted { .. })));
        assert!(
            Rig::encoded(&ev)
                .iter()
                .all(|e| e.facts.maxrate_bps == 2_000_000)
        );

        r.publish(|p| p.stage.rate_adopt_after = None);
        let ev = r.pass_until(|e| matches!(e, StageEvent::Adopted { .. }));
        let adopted = ev
            .iter()
            .find_map(|e| match e {
                StageEvent::Adopted {
                    kind,
                    facts,
                    encoder_seq,
                    ..
                } => Some((*kind, facts.maxrate_bps, *encoder_seq)),
                _ => None,
            })
            .unwrap();
        assert_eq!(adopted, (Replaced::Rate, 3_000_000, 2));
        let enc = Rig::encoded(&ev);
        assert_eq!(enc.last().unwrap().encoder_seq, 2);
        assert_eq!(r.log.lock().unwrap().applies, vec![3_000_000], "asked once");
    }

    #[test]
    fn the_drain_reports_each_pass_and_takes_no_frame() {
        let mut r = Rig::new(true);
        r.open_at(2_000_000);
        let takes = r.source.takes.load(Ordering::Relaxed);
        r.publish(|p| p.stage.drain_until = Some(Instant::now() + Duration::from_secs(3600)));
        for _ in 0..3 {
            r.pass();
        }
        let ev = r.events();
        assert_eq!(ev.len(), 3, "{ev:?}");
        assert!(ev.iter().all(|e| matches!(
            e,
            StageEvent::Dropped {
                why: DropWhy::Drain,
                real: false,
                ..
            }
        )));
        assert_eq!(r.source.takes.load(Ordering::Relaxed), takes);
    }

    #[test]
    fn the_viewer_skip_takes_delta_frames_and_never_a_key_frame() {
        let mut r = Rig::new(true);
        r.open_at(2_000_000); // its pass encoded the fresh key frame
        r.publish(|p| p.stage.skip_divisor = 2);
        let mut seq = Vec::new();
        for _ in 0..4 {
            r.pass();
            for e in r.events() {
                match e {
                    StageEvent::Encoded(_) => seq.push('E'),
                    StageEvent::Dropped {
                        why: DropWhy::ViewerSkip,
                        ..
                    } => seq.push('S'),
                    other => panic!("{other:?}"),
                }
            }
        }
        assert_eq!(
            seq,
            ['S', 'E', 'S', 'E'],
            "rc.188's counter, the governor's"
        );
        // A key frame asked mid-run is coded, never skipped.
        r.publish(|p| p.stage.idr_epoch = 1);
        r.pass();
        let ev = r.events();
        let enc = Rig::encoded(&ev);
        assert_eq!(enc.len(), 1, "{ev:?}");
        assert!(enc[0].forced && enc[0].key);
    }

    /// FR-70 M3 acceptance 2 (design §3): the gate PASSES every ~2 ms while
    /// shut, one `GateSkip` a pass, each at its own instant, never coalesced:
    /// the AIMD's occupancy average and `last_full_at` move per sample, as on
    /// the old pump. The lower bound on the count is the host's timer, as the
    /// old pump's `tokio::time::sleep(2 ms)` was; the stage never runs faster.
    #[test]
    fn the_gate_passes_every_two_ms_while_shut_one_skip_a_pass() {
        let mut r = Rig::new(true);
        r.open_at(2_000_000);
        let takes = r.source.takes.load(Ordering::Relaxed);
        r.sink.capacity.store(0, Ordering::Relaxed);
        let from = Instant::now();
        const PASSES: usize = 20;
        for _ in 0..PASSES {
            r.pass();
        }
        let held = from.elapsed();
        let ev = r.events();
        let skips: Vec<GateSkip> = ev
            .iter()
            .map(|e| match e {
                StageEvent::GateSkip(s) => *s,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(skips.len(), PASSES, "one skip a pass");
        assert!(skips.iter().all(|s| s.full && s.capacity == 0 && !s.bytes));
        for w in skips.windows(2) {
            assert!(
                w[1].at.duration_since(w[0].at) >= GATE_PASS,
                "never faster than the old pump's 2 ms"
            );
        }
        let ceiling = held.as_millis() / GATE_PASS.as_millis() + 1;
        assert!(u128::try_from(PASSES).unwrap() <= ceiling);
        assert_eq!(r.source.holds.load(Ordering::Relaxed), PASSES);
        assert_eq!(
            r.source.takes.load(Ordering::Relaxed),
            takes,
            "no take while shut"
        );
    }

    #[test]
    fn a_full_channel_counts_its_losses_and_reports_them_when_room_returns() {
        let mut r = Rig::new(true);
        r.open_at(2_000_000);
        r.sink.capacity.store(0, Ordering::Relaxed);
        // Fill the channel, then two more skips are lost.
        for _ in 0..EVENT_DEPTH + 2 {
            r.stage.emit(StageEvent::GateSkip(GateSkip {
                at: Instant::now(),
                full: true,
                bytes: false,
                follower: false,
                hold: false,
                capacity: 0,
                inflight: 0,
                measured_wait_ms: 0.0,
                plan_epoch: 0,
                stalled: false,
                stalls_total: 0,
            }));
        }
        assert_eq!(r.stage.events_lost, 2);
        let drained = r.events();
        assert_eq!(drained.len(), EVENT_DEPTH);
        r.pass();
        let ev = r.events();
        assert!(
            matches!(
                ev.first(),
                Some(StageEvent::Fault {
                    what: StageFault::EventsLost { count: 2 },
                    ..
                })
            ),
            "{ev:?}"
        );
    }

    fn a_skip() -> StageEvent {
        StageEvent::GateSkip(GateSkip {
            at: Instant::now(),
            full: true,
            bytes: false,
            follower: false,
            hold: false,
            capacity: 0,
            inflight: 0,
            measured_wait_ms: 0.0,
            plan_epoch: 0,
            stalled: false,
            stalls_total: 0,
        })
    }

    /// #5008 review M2 — a transition is never lost to a full channel. The
    /// session's first `OpenAsked` and its `Built` each meet a full channel:
    /// each is held, goes ahead of everything newer once the controller
    /// drains, and the session opens and its rate moves (#5003 A7 accepts the
    /// plan that names the encoder). The samples meanwhile are counted lost.
    #[test]
    fn a_full_channel_holds_the_transitions_and_the_session_opens_and_moves() {
        const DEPTH: usize = 4;
        let mut r = Rig::with_depth(true, DEPTH);
        for _ in 0..DEPTH {
            r.stage.emit(a_skip());
        }
        // The ask meets a full channel: held, not lost.
        r.pass();
        assert_eq!(r.stage.must.len(), 1);
        assert_eq!(r.stage.events_lost, 0);
        // Unanswered, the next pass drops its frame: a sample behind the held
        // ask, so it is lost rather than overtake it.
        r.pass();
        assert_eq!((r.stage.must.len(), r.stage.events_lost), (1, 1));
        assert_eq!(r.events().len(), DEPTH, "the controller drains the skips");

        // Room: the held ask goes first, then the loss report, then the pass.
        r.pass();
        let ev = r.events();
        let Some(StageEvent::OpenAsked(ask)) = ev.first() else {
            panic!("the held ask goes first: {ev:?}");
        };
        assert_eq!((ask.ask, ask.dims), (1, FHD));
        assert!(
            matches!(
                ev.get(1),
                Some(StageEvent::Fault {
                    what: StageFault::EventsLost { count: 1 },
                    ..
                })
            ),
            "{ev:?}"
        );
        assert!(r.stage.must.is_empty());

        // The answer; the `Built` meets a full channel too, and the frame it
        // coded is a sample behind it.
        let (n, dims) = (ask.ask, ask.dims);
        r.publish(|p| {
            p.stage.open_ask = n;
            p.stage.open_for = dims;
            p.stage.open_bps = 2_000_000;
        });
        for _ in 0..DEPTH {
            r.stage.emit(a_skip());
        }
        r.pass();
        assert_eq!(r.log.lock().unwrap().opens.len(), 1, "it opened");
        assert!(matches!(r.stage.must.front(), Some(StageEvent::Built(_))));
        assert_eq!(r.stage.events_lost, 2, "the encoded frame, counted");
        assert_eq!(r.events().len(), DEPTH);

        // Drained: the `Built` arrives before any later frame's `Encoded`.
        r.pass();
        let ev = r.events();
        let built = ev
            .iter()
            .position(|e| matches!(e, StageEvent::Built(_)))
            .expect("the held Built arrives");
        let first_encoded = ev
            .iter()
            .position(|e| matches!(e, StageEvent::Encoded(_)))
            .expect("the next frame is coded");
        assert!(built < first_encoded, "{ev:?}");
        let StageEvent::Built(b) = &ev[built] else {
            unreachable!()
        };
        assert_eq!(b.encoder_seq, 1);

        // The controller's plan names the encoder the `Built` reported: its
        // rate applies (#5003 A7).
        r.publish(|p| {
            p.stage.encoder_seq = 1;
            p.bitrate_bps = 3_000_000;
        });
        r.pass();
        assert_eq!(r.log.lock().unwrap().applies, vec![3_000_000]);
    }

    /// #5008 review M2 — past `MUST_DEPTH` held transitions the stage ends as
    /// a fault with its reason, after handing every held one over in order:
    /// never a dropped transition and a session run on a wrong state.
    #[test]
    fn a_backlog_past_its_depth_ends_the_stage_with_a_reason_after_the_held_ones() {
        const DEPTH: usize = 2;
        let mut r = Rig::with_depth(true, DEPTH);
        for _ in 0..DEPTH {
            r.stage.emit(a_skip());
        }
        for i in 0..=MUST_DEPTH {
            r.stage.emit(StageEvent::Fault {
                at: Instant::now(),
                what: StageFault::Replacement {
                    error: i.to_string(),
                    kind: Replaced::Dims,
                },
            });
        }
        assert_eq!(r.stage.must.len(), MUST_DEPTH);
        assert!(r.stage.must_overflow);

        // The controller drains on a thread of its own; the stage runs here.
        let Rig { stage, mut rx, .. } = r;
        let drainer = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(e) = rx.blocking_recv() {
                seen.push(e);
            }
            seen
        });
        stage.run();
        let seen = drainer.join().unwrap();
        assert_eq!(seen.len(), DEPTH + MUST_DEPTH + 1, "nothing else was sent");
        for (i, e) in seen[DEPTH..DEPTH + MUST_DEPTH].iter().enumerate() {
            let StageEvent::Fault {
                what: StageFault::Replacement { error, .. },
                ..
            } = e
            else {
                panic!("held faults, in order: {e:?}");
            };
            assert_eq!(error, &i.to_string());
        }
        let Some(StageEvent::Exited {
            why: ExitWhy::EncoderFault(why),
        }) = seen.last()
        else {
            panic!("{:?}", seen.last());
        };
        assert_eq!(why, MUST_OVERFLOW);
        // The reason's number is the depth's (#5008 review P2-6).
        assert!(
            MUST_OVERFLOW.contains(&format!(" {MUST_DEPTH} ")),
            "{MUST_OVERFLOW}"
        );
    }

    /// #5008 review P2-5 — rc.97's key frame does not hang on a sample. The
    /// encoder's first frame is a key frame, but the sink's channel is not
    /// open yet, so it is dropped; the `Dropped{NotOpen}` that asks the
    /// controller for a key frame is a SAMPLE, lost while the shell is starved
    /// and the event channel full. The stage's own resync, set at each
    /// `NotOpen` drop as a shed sets it, makes the first frame handed over
    /// after the channel opens a key frame anyway, as the old loop's atomic
    /// `keyframe_requested` did. Seen red with that line removed: the first
    /// unit handed was a delta, with no key frame asked in the plan.
    #[test]
    fn a_full_channel_across_the_channels_open_still_hands_a_key_frame_first() {
        const DEPTH: usize = 4;
        let mut r = Rig::with_depth(true, DEPTH);
        r.sink.not_open.store(true, Ordering::Relaxed);
        r.open_at(2_000_000); // its pass encoded the fresh key frame, and dropped it
        // The shell takes nothing: the channel fills with the asks, and the
        // ones past it are lost.
        for _ in 0..DEPTH + 3 {
            r.pass();
        }
        assert!(r.stage.events_lost > 0, "the asks were lost");
        assert_eq!(
            r.sink.taken.load(Ordering::Relaxed),
            0,
            "nothing is handed while the channel is not open"
        );
        // Room returns and the channel opens, with no key frame asked in the
        // plan: the controller never heard the lost asks.
        let _ = r.events();
        r.sink.not_open.store(false, Ordering::Relaxed);
        r.pass();
        let ev = r.events();
        let enc = Rig::encoded(&ev);
        assert_eq!(enc.len(), 1, "{ev:?}");
        assert!(enc[0].key, "the first unit handed is a key frame: {ev:?}");
        assert_eq!(r.sink.taken.load(Ordering::Relaxed), 1);
    }

    /// The split the backlog keeps: what a later event cannot rebuild is a
    /// transition; what the next one supersedes is a sample.
    #[test]
    fn transitions_must_deliver_and_samples_may_be_lost() {
        let at = Instant::now();
        let fault = |what| StageEvent::Fault { at, what };
        assert!(
            fault(StageFault::Refused {
                kind: Replaced::Rate
            })
            .must_deliver()
        );
        assert!(fault(StageFault::ForceIgnored { pending_ms: 1 }).must_deliver());
        assert!(!fault(StageFault::EventsLost { count: 1 }).must_deliver());
        assert!(!a_skip().must_deliver());
        assert!(
            !StageEvent::Note {
                at,
                what: StageNote::BackstopEngaged
            }
            .must_deliver()
        );
    }

    /// #5008 review M5 — a rate replacement starts on a pass the gate shuts,
    /// as the old loop's loop top started a wanted swap before its gate: a
    /// rebuild-bound encoder's decrease taken in congestion is opened, and
    /// adopted, while the gate stays shut.
    #[test]
    fn a_rate_replacement_starts_and_lands_while_the_gate_is_shut() {
        let mut r = Rig::new(false);
        r.open_at(2_000_000);
        r.sink.capacity.store(0, Ordering::Relaxed);
        r.publish(|p| {
            p.stage.encoder_seq = 1;
            p.bitrate_bps = 1_500_000;
        });
        r.pass();
        let ev = r.events();
        assert!(matches!(ev.as_slice(), [StageEvent::GateSkip(_)]), "{ev:?}");
        assert_eq!(
            r.log.lock().unwrap().specs.last(),
            Some(&(FHD, 30, 1_500_000)),
            "the replacement is asked on the shut pass"
        );
        let ev = r.pass_until(|e| matches!(e, StageEvent::Adopted { .. }));
        assert!(
            ev.iter()
                .all(|e| matches!(e, StageEvent::GateSkip(_) | StageEvent::Adopted { .. })),
            "adopted with the gate still shut: {ev:?}"
        );
        assert_eq!(r.log.lock().unwrap().adopted, vec![(FHD, 30, 1_500_000)]);
        assert!(
            r.log.lock().unwrap().encodes.len() == 1,
            "no frame coded meanwhile"
        );
    }

    // ─── The source test (design §8 row 1, FR-167 D28) ─────────────────────

    /// The body of `fn <name>(` found after `anchor`, comments stripped.
    fn body_of(src: &str, anchor: &str, name: &str) -> String {
        let from = src.find(anchor).unwrap_or_else(|| panic!("no {anchor}"));
        let sig = format!("fn {name}(");
        let at = from + src[from..].find(&sig).unwrap_or_else(|| panic!("no {sig}"));
        let open = at + src[at..].find('{').unwrap();
        let mut depth = 0usize;
        let mut end = open;
        for (i, c) in src[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        src[open..=end]
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The source before this module: the stage itself.
    fn stage_src() -> String {
        let src = include_str!("stage.rs").replace("\r\n", "\n");
        let cut = src.find("#[cfg(test)]\nmod tests {").unwrap();
        src[..cut].to_string()
    }

    /// The stage's loop decides nothing (FR-135 rule 3) and takes no lock
    /// (FR-167 D28): no governor, no budget or target computed, no lock, no
    /// await, no log line, no blocking send in any function the pass runs.
    #[test]
    fn the_stage_loop_decides_nothing_and_takes_no_lock() {
        let src = stage_src();
        let anchor = "impl<O, S, F, L> EncodeStage<O, S, F, L>";
        let pass_fns = [
            "pass",
            "gate",
            "skip",
            "open",
            "move_dims",
            "apply_rate",
            "spawn_build",
            "adopt_finished",
            "land",
            "turn",
            "maybe_window",
            "emit",
            "hold",
            "dropped",
            "dropped_taken",
            "damage_pm_of",
            "drop_encoder",
            "replacement_failed",
            "park_until",
            "sleep_until",
            "offer_screen",
        ];
        let banned = [
            "governor",
            "_budget_bytes(",
            "merged_target",
            "rate_plan",
            ".lock()",
            "lock(&",
            "Mutex",
            "RwLock",
            ".await",
            "tracing::",
            // #5008 review M3: the bare macros too.
            "info!(",
            "warn!(",
            "debug!(",
            "error!(",
            "blocking_send",
            "std::env",
            // FR-101 P4b-2: the screen's lock and its line are the shell's.
            "note_frame(",
            "note_sample(",
        ];
        for name in pass_fns {
            let body = body_of(&src, anchor, name);
            for word in banned {
                assert!(
                    !body.contains(word),
                    "`{word}` in the stage's `fn {name}`: the pass decides nothing and \
                     takes no lock (FR-135 rule 3, FR-167 D28)"
                );
            }
        }
        // The thread's body may log its end and block on its last word, outside
        // the pass; nothing else in it.
        let run = body_of(&src, anchor, "run");
        assert!(!run.contains(".lock()") && !run.contains("governor"));
    }

    /// Passes for `time`: how many frames were encoded.
    fn encodes_in(r: &mut Rig, time: Duration) -> usize {
        let (from, before) = (Instant::now(), r.log.lock().unwrap().encodes.len());
        while from.elapsed() < time {
            r.pass();
            r.events();
        }
        r.log.lock().unwrap().encodes.len() - before
    }

    /// #5632 — the stage is held up while the display goes off, the computer is locked and
    /// the display comes on again; its capture waits for nothing as it comes back. Its own
    /// last picture goes out no more, and its encoder is let go, as some keep a picture
    /// back. Where a frame is there, that one is the first to go out, and no lock frame
    /// does. Where none is, the lock frame goes out, until the next frame comes. Either
    /// way one fresh encoder does it.
    ///
    /// Red: in `pass`, the number not read before the take, not compared at a frame, or
    /// not handed to `cover`; in `cover`, the number not asked, or left as it was.
    #[test]
    fn a_stage_held_up_through_a_lock_in_the_dark_goes_on_with_a_new_picture() {
        let lock_frame = |r: &Rig| {
            let kept = r.stage.last_good.as_ref().expect("a picture");
            !kept.cpu().is_empty() // The rig's own frames have no pixels.
        };
        let opens = |r: &Rig| r.log.lock().unwrap().opens.len();
        let spell = Duration::from_millis(200);
        for waits_there in [false, true] {
            let words = crate::capture::display::words_are_mine();
            let mut r = Rig::new(true);
            r.publish(|p| p.stage.keepalive = Duration::from_millis(20));
            r.open_at(3_000_000);
            r.source.empty.store(true, Ordering::Relaxed);
            assert!(encodes_in(&mut r, spell) >= 2, "the keepalives go on");
            let before = opens(&r);

            words.off_locked_and_on();
            r.source.empty.store(!waits_there, Ordering::Relaxed);
            r.pass();
            assert_eq!(lock_frame(&r), !waits_there);
            r.source.empty.store(true, Ordering::Relaxed);
            assert!(encodes_in(&mut r, spell) >= 2);
            assert_eq!(lock_frame(&r), !waits_there, "until the next frame");
            assert_eq!(opens(&r), before + 1, "a fresh encoder");

            r.source.empty.store(false, Ordering::Relaxed);
            r.pass();
            assert!(!lock_frame(&r));
            assert_eq!(opens(&r), before + 1, "and not a second one");

            // It goes by while the stage takes a frame: that one counts as its own old one.
            let goes_by = crate::capture::display::all_of_it_goes_by;
            *r.source.meanwhile.lock().unwrap() = Some(goes_by as GoesBy);
            r.pass();
            r.source.empty.store(true, Ordering::Relaxed);
            r.pass();
            assert!(lock_frame(&r));
        }
    }

    /// #5632 — a wait over a picture (an unlocked computer whose display is off) is
    /// a word beside it, and the stage goes on as with any: with the picture that
    /// opens its encoder, with its keepalives all along, and with a key frame for a
    /// viewer that asks. Then the computer is locked in the dark. From then on
    /// nothing goes out, also for a key frame that is asked for: the stage's own
    /// picture is the lock frame, and its encoder is let go. The display comes on and the
    /// capture is silent: the lock frame goes out, as a key frame.
    ///
    /// Red: in `pass`, every wait silent, or none; `cover` left out; the encoder
    /// kept.
    #[test]
    fn a_wait_over_a_picture_sends_on_and_a_lock_in_the_dark_sends_nothing() {
        use crate::capture::WaitFor;
        let waits = |r: &Rig, why| *r.source.waits.lock().unwrap() = why;
        let spell = Duration::from_millis(500);
        let mut r = Rig::new(true);
        r.publish(|p| p.stage.keepalive = Duration::from_millis(20));
        waits(&r, Some(WaitFor::DisplayOld));
        r.open_at(3_000_000);
        r.source.empty.store(true, Ordering::Relaxed);
        for _ in 0..6 {
            assert!(encodes_in(&mut r, spell) >= 5, "the keepalives go on");
        }
        let before = r.log.lock().unwrap().encodes.len();
        r.publish(|p| p.stage.idr_epoch += 1);
        assert!(encodes_in(&mut r, spell) >= 5);
        assert!(r.log.lock().unwrap().encodes[before], "a key frame first");
        let picture = r.stage.last_good.clone().expect("the picture");

        waits(&r, Some(WaitFor::DisplayWake));
        r.publish(|p| p.stage.idr_epoch += 1);
        assert_eq!(encodes_in(&mut r, spell), 0);
        assert!(r.stage.encoder.is_none());
        let covered = r.stage.last_good.clone().expect("a size to go on with");
        assert!(!Arc::ptr_eq(&covered, &picture) && !covered.cpu().is_empty());
        assert_eq!((covered.width, covered.height), FHD);

        waits(&r, None);
        let (opens, before) = {
            let log = r.log.lock().unwrap();
            (log.opens.len(), log.encodes.len())
        };
        r.publish(|p| p.stage.open_ask += 1);
        assert!(encodes_in(&mut r, spell) >= 5);
        let log = r.log.lock().unwrap();
        assert_eq!(log.opens.len(), opens + 1, "a fresh encoder");
        assert!(log.encodes[before], "asked for, and not given before");
        drop(log);
        let sent = r.stage.last_good.clone().expect("the lock frame");
        assert!(Arc::ptr_eq(&covered, &sent));
    }

    /// #5632 — a capture that waits on its host gets no keepalive, because the
    /// viewer clears its notice at the first decoded frame. Under
    /// `ROOMLERD_MEDIA_WAITING=0` there is no notice, and the keepalives go on,
    /// as in the pumps' own loops: a viewer with neither would make its
    /// session anew every ~10 s. On the real capture stage: here as the switch
    /// stands, and with it off in a child of this test program.
    ///
    /// No clock decides it: the stage passes only once the wait stands in the
    /// capture's facts, so a thread that stalls between the frame and the wait
    /// makes no keepalive.
    ///
    /// Red: in `capture::stage::Facts::moved`, the switch not asked (`0`
    /// sends nothing), or every wait left out (`1` sends keepalives).
    #[test]
    fn a_wait_that_nobody_is_told_of_keeps_the_keepalives() {
        /// One frame, and then a session in the background. It counts its asks.
        struct Dark(Option<Frame>, bool, Arc<AtomicU64>);
        #[async_trait::async_trait]
        impl crate::capture::ScreenCapture for Dark {
            async fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
                self.2.fetch_add(1, Ordering::Release);
                tokio::time::sleep(Duration::from_millis(2)).await;
                let frame = self.0.take();
                self.1 = frame.is_none();
                Ok(frame)
            }
            fn monitor_count(&self) -> u8 {
                1
            }
            fn refresh_hz(&self) -> Option<u16> {
                None
            }
            fn waits_for(&self) -> Option<crate::capture::WaitFor> {
                self.1.then_some(crate::capture::WaitFor::SessionAway)
            }
        }

        const KEPT: &str = "keepalives in the wait:";
        let told = crate::capture::waits_are_told();
        // Nor does a lock in the dark hold back a picture then.
        {
            let (locks, words) = (Locks::now(), crate::capture::display::words_are_mine());
            words.off_locked_and_on();
            assert_eq!(locks.moved(), told);
        }
        // The child's switch is off, so it starts none of its own.
        if told {
            let module = module_path!().split_once("::").unwrap().1;
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .arg(format!(
                    "{module}::a_wait_that_nobody_is_told_of_keeps_the_keepalives"
                ))
                .args(["--exact", "--nocapture", "--test-threads=1"])
                .env("ROOMLERD_MEDIA_WAITING", "0")
                .output()
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{said}");
            assert!(said.contains(&format!("{KEPT} true")), "{said}");
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _in = rt.enter();
        let asks = Arc::new(AtomicU64::new(0));
        let (_pump, capture) = crate::capture::stage::start(
            Box::new(Dark(Some(frame_of(FHD.0, FHD.1)), false, Arc::clone(&asks))),
            30,
            "waits",
            Box::new(|_| {
                Box::pin(async {
                    Box::new(crate::capture::NoopCapture::new())
                        as Box<dyn crate::capture::ScreenCapture>
                })
            }),
            Box::new(|_, _, _| {}),
        );
        // Held to the end: dropped, it ends the capture.
        let capture = capture.expect("a capture stage");
        let mut plan = plan0();
        plan.stage.keepalive = Duration::from_millis(300);
        let (events, _rx) = tokio::sync::mpsc::channel(EVENT_DEPTH);
        let sink = FakeSink::default();
        sink.capacity.store(8, Ordering::Relaxed);
        let mut stage = EncodeStage::new(Parts {
            session: "t".into(),
            cell: Arc::new(PlanCell::new(plan)),
            events,
            opener: FakeOpener {
                log: SharedLog::default(),
                dynamic: true,
            },
            sink,
            source: capture.reader(),
            followers: Alone,
            stop: Arc::new(AtomicBool::new(false)),
            native_dims: Arc::new(AtomicU64::new(0)),
            encoded_dims: Arc::new(AtomicU64::new(0)),
            send_epoch: Arc::new(AtomicU64::new(0)),
            kf_gate: KeyframeGate::new(false),
            stall_watch: (false, Duration::from_secs(1)),
            capture_backend: "fake",
        });
        // The third ask: what the second one waits for is published.
        let from = Instant::now();
        while asks.load(Ordering::Acquire) < 3 {
            assert!(from.elapsed() < Duration::from_secs(60), "no third ask");
            std::thread::sleep(Duration::from_millis(2));
        }
        // Where none may come, five keepalives' time; else until the first.
        let within = Duration::from_millis(if told { 1500 } else { 60_000 });
        let from = Instant::now();
        while from.elapsed() < within && stage.window.frames_keepalive == 0 {
            assert!(matches!(stage.pass(), Pass::Next));
        }
        assert_eq!(stage.window.frames_captured, 1, "the one frame");
        let kept = stage.window.frames_keepalive > 0;
        println!("{KEPT} {kept}");
        assert_eq!(kept, !told, "told of the wait: {told}");
    }

    /// FR-167 D28 — the capture stage's reader, as the pass calls it, takes
    /// only R4b's named short locks, none held across a wait (each holder is
    /// listed in `docs/rc-media-pipeline.md` § R8): `value` (the slot),
    /// `commands`, `facts`, `due`, and `stopped` at the capture's end. Any
    /// other lock in these bodies fails here.
    #[test]
    fn the_capture_reader_takes_only_the_named_short_locks() {
        let src = include_str!("../capture/stage.rs").replace("\r\n", "\n");
        let allowed = ["value", "commands", "facts", "due", "stopped"];
        let bodies = [
            ("impl StageReader {", "take_blocking"),
            ("impl StageReader {", "stopped"),
            ("impl StageReader {", "set_output_cap"),
            ("impl StageReader {", "waits_for"),
            ("impl StageReader {", "hold"),
            ("impl StageReader {", "pace"),
            ("impl StageReader {", "due"),
            ("impl Shared {", "command"),
            ("impl Shared {", "facts"),
            ("impl Shared {", "waits_for"),
            ("impl<T> LatestSlot<T> {", "take_blocking"),
            ("impl<T> LatestSlot<T> {", "withhold"),
            ("impl<T> LatestSlot<T> {", "is_closed"),
        ];
        for (anchor, name) in bodies {
            let body = body_of(&src, anchor, name);
            assert!(!body.contains(".lock()"), "a bare lock in `{name}`");
            assert!(!body.contains(".await"), "an await in `{name}`");
            for (i, _) in body.match_indices("lock(&") {
                let rest = &body[i + "lock(&".len()..];
                let field = rest.split(')').next().unwrap().rsplit('.').next().unwrap();
                assert!(
                    allowed.contains(&field),
                    "`{name}` takes `{field}`, which is not one of D28's named locks"
                );
            }
        }
    }

    /// FR-167 D28, FR-135 R12 (#4996) — the Mac's capture slot (the vendored
    /// scrap's `FrameSlot`), which the scrap capture's worker thread waits on
    /// under `high_refresh` while the stage's ask awaits it: each of its
    /// methods takes only its `value` lock, for a swap or a look, and the one
    /// wait in it is the condvar's `wait_timeout`, which releases that lock
    /// while it waits. No I/O and no log line under it. Any other lock or wait
    /// there fails here.
    ///
    /// #5011's review, m3: every method of every `FrameSlot` impl is read,
    /// signature included, not a list of three. A method that hands out the
    /// guard (a borrowed frame) or runs a caller's closure under the lock
    /// fails, and so does a `value` made public, the field whose privacy keeps
    /// every caller off the lock.
    #[test]
    fn the_mac_s_frame_slot_holds_its_lock_for_a_swap_only() {
        let src = include_str!("../../../../crates/vendored/scrap/src/common/slot.rs")
            .replace("\r\n", "\n");
        let src = &src[..src.find("#[cfg(test)]").expect("the slot's tests")];
        // Code only: the comments name what the code must not do.
        let code = src
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            code.contains(
                "pub struct FrameSlot<T> {\n    value: Mutex<Option<T>>,\n    ready: Condvar,\n}"
            ),
            "the slot's lock is its own: `value` stays private"
        );
        let banned = [
            "print",
            "log::",
            "tracing",
            "std::fs",
            "std::io::Write",
            "sleep",
            "park",
            "RwLock",
            ".wait(",
            // Nothing borrowed out from under the lock, and no caller's code
            // run under it.
            "Guard",
            "Deref",
            "-> &",
            "-> impl",
            "FnOnce",
            "FnMut",
            "Fn(",
        ];
        let mut methods = Vec::new();
        let mut rest = code.as_str();
        while let Some(at) = rest.find("\nimpl") {
            let block = &rest[at + 1..];
            let end = block.find("\n}\n").map_or(block.len(), |e| e + 3);
            let (block, after) = block.split_at(end);
            rest = after;
            let head = block.lines().next().unwrap_or_default();
            if !head.ends_with("FrameSlot<T> {") {
                continue;
            }
            // Each method from its signature to the next one's, or to the
            // block's end.
            let starts: Vec<usize> = block
                .match_indices("\n    pub fn ")
                .chain(block.match_indices("\n    fn "))
                .map(|(i, _)| i + 1)
                .collect();
            for &from in &starts {
                let to = starts
                    .iter()
                    .copied()
                    .filter(|&s| s > from)
                    .min()
                    .unwrap_or(block.len());
                let method = &block[from..to];
                let name = method
                    .split("fn ")
                    .nth(1)
                    .and_then(|s| s.split(['(', '<']).next())
                    .unwrap_or("?")
                    .to_string();
                for word in banned {
                    assert!(!method.contains(word), "`{word}` in `FrameSlot::{name}`");
                }
                for (i, _) in method.match_indices("lock()") {
                    let before = &method[..i];
                    assert!(
                        before.ends_with("self.value.") || before.ends_with("self.value.try_"),
                        "`FrameSlot::{name}` takes a lock other than its `value`"
                    );
                }
                methods.push((name, method.to_string()));
            }
        }
        let names: Vec<&str> = methods.iter().map(|(n, _)| n.as_str()).collect();
        for name in ["new", "put", "try_take", "wait_within"] {
            assert!(names.contains(&name), "`FrameSlot::{name}` read: {names:?}");
        }
        let waits: Vec<&str> = methods
            .iter()
            .filter(|(_, m)| m.contains("wait_timeout("))
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(
            waits,
            ["wait_within"],
            "one wait, the condvar's, which releases the lock while it waits"
        );
        let wait = &methods.iter().find(|(n, _)| n == "wait_within").unwrap().1;
        assert_eq!(wait.matches("wait_timeout(").count(), 1);
        assert!(wait.contains("self.ready.wait_timeout(held,"));
    }

    // ─── On-arm parity with the old pumps (#5008) ───────────────────────────

    /// The block that starts at `head` and ends at the next `}` in column 0.
    fn block<'a>(src: &'a str, head: &str) -> &'a str {
        assert_eq!(src.matches(head).count(), 1, "one {head:?}");
        let rest = &src[src.find(head).unwrap()..];
        &rest[..rest.find("\n}\n").expect("the block's end")]
    }

    /// FR-101 P4b-2 under FR-167 D28 — the idle limit's screen leg on the
    /// stage, for every codec: no sample while no limit runs, one a second
    /// while one does, handed to the shell as `Screen`, and nothing for a
    /// frame it cannot sample. `note_frame` claims a screen once a second the
    /// same way.
    #[test]
    fn the_screen_leg_is_sampled_on_the_pass_once_a_second_while_a_limit_runs() {
        let mut r = Rig::new(true);
        let frame = Frame {
            data: FrameData::Cpu(vec![1u8; 160 * 90 * 4]),
            ..frame_of(160, 90)
        };
        let t0 = Instant::now();
        assert!(
            !r.stage.offer_screen(&frame, t0, false),
            "no idle limit: no sample"
        );
        assert!(r.events().is_empty());
        assert!(
            r.stage.offer_screen(&frame, t0, true),
            "a limit runs: the sample goes to the shell"
        );
        assert!(
            !r.stage
                .offer_screen(&frame, t0 + Duration::from_millis(500), true),
            "at most one a second"
        );
        let ev = r.events();
        assert!(matches!(ev.as_slice(), [StageEvent::Screen(_)]), "{ev:?}");
        assert!(
            r.stage
                .offer_screen(&frame, t0 + Duration::from_secs(1), true)
        );
        assert!(
            !r.stage
                .offer_screen(&frame_of(160, 90), t0 + Duration::from_secs(2), true),
            "a frame with no pixels to sample sends nothing"
        );
    }

    /// FR-101 P4b-2 — the pass offers every REAL capture, never a keepalive,
    /// with the process's own `armed`, and the shell notes what it hands over
    /// for every codec (`peer::encode_stage`, `on_event`): the FFmpeg loop's
    /// on arm keeps the old pump's screen leg, whose `note_frame` stays on
    /// the off arm. Its hooks note nothing themselves: one copy, the shell's.
    #[test]
    fn every_codec_on_the_stage_notes_the_screen_leg_through_the_shell() {
        let src = stage_src();
        let pass = body_of(&src, "impl<O, S, F, L> EncodeStage<O, S, F, L>", "pass");
        let offer = pass
            .find("self.offer_screen(")
            .expect("the pass offers the screen leg");
        assert_eq!(pass.matches("offer_screen(").count(), 1);
        assert!(
            offer > pass.find("Taken::Frame(").unwrap(),
            "a real capture"
        );
        assert!(
            offer < pass.find("Taken::Empty").unwrap(),
            "never a keepalive"
        );
        assert!(pass[offer..].starts_with(
            "self.offer_screen(&frame, self.last_capture_at, crate::session_idle::armed())"
        ));
        let shell = include_str!("../peer/encode_stage.rs").replace("\r\n", "\n");
        assert!(
            shell.contains(
                "StageEvent::Screen(sample) => crate::session_idle::note_sample(sample),"
            )
        );
        let hooks = include_str!("../peer/encode_stage_ffmpeg.rs");
        assert!(!hooks.contains("note_frame(") && !hooks.contains("note_sample("));
    }

    /// FR-112 P1 — the stage's thread asks for its clock first thing, by what
    /// encodes on it, as FR-70 M1's encoder thread does (`encode::thread`):
    /// the FFmpeg loop's as a hardware encoder, the same answer M1's thread
    /// gave it (`EncoderOps::HARDWARE`).
    #[test]
    fn the_stage_thread_asks_for_its_clock_first_as_m1s_encoder_thread_does() {
        let src = stage_src();
        let spawn = body_of(&src, "impl<O, S, F, L> EncodeStage<O, S, F, L>", "spawn");
        let ask = spawn
            .find("ask_for_the_clock::<O::Backend>();")
            .expect("the stage's thread asks for its clock");
        assert!(
            ask < spawn.find("EncodeStage::new(p).run()").unwrap(),
            "first thing, before any open"
        );
        let asks = block(&src, "fn ask_for_the_clock<B: StageBackend>()");
        assert!(asks.contains("super::clock::ask_for_encoder_thread(B::HARDWARE)"));
        let m1 = include_str!("thread.rs");
        assert!(m1.contains("crate::encode::clock::ask_for_encoder_thread(E::HARDWARE);"));
        #[cfg(feature = "ffmpeg-encoder")]
        const _: () = assert!(
            <Ops<super::super::ffmpeg::FfmpegEncoder> as StageBackend>::HARDWARE
                == <super::super::ffmpeg::FfmpegEncoder as EncoderOps>::HARDWARE
        );
        // It runs on a thread that asks nothing else (the OS may refuse).
        let asked = std::thread::spawn(ask_for_the_clock::<FakeBackend>)
            .join()
            .expect("the ask returns");
        let _ = asked;
    }

    /// FR-167 D28 — the FFmpeg loop's own code on the stage's pass (its
    /// backend over FR-70 M1's encoder, and R4b's reader as its frame source)
    /// takes no lock, awaits nothing and writes no line, and leaves the
    /// screen leg to the shell. FFmpeg's own lines below the encoder call are
    /// FFmpeg's, as an open's are (D28's "below the crate" row).
    #[test]
    fn ffmpegs_code_on_the_pass_takes_no_lock_and_writes_no_line() {
        let src = stage_src();
        let ffmpeg = include_str!("stage_ffmpeg.rs").replace("\r\n", "\n");
        let blocks = [
            (&src, "impl<E: Rebuilds> StageBackend for Ops<E> {"),
            (
                &src,
                "impl FrameSource for crate::capture::stage::StageReader {",
            ),
            (&ffmpeg, "impl Rebuilds for FfmpegEncoder {"),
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
            "error!(",
            "note_frame(",
            "note_sample(",
            "blocking_send",
            "std::env",
            // No paren: it bans `node_env_os` too, and it is not a call the
            // FR-135 ratchet's `agent_env_reads` would count.
            "node_env",
        ];
        for (src, head) in blocks {
            let body = block(src, head);
            for word in banned {
                assert!(!body.contains(word), "`{word}` in {head:?}: D28");
            }
        }
    }

    /// The words no code on the stage's pass may hold (FR-167 D28): a lock,
    /// an await, a log line of this crate's, the screen's lock, a blocking
    /// send, an environment read (it takes the process's lock).
    const D28_BANNED: [&str; 16] = [
        ".lock()",
        "lock(&",
        "Mutex",
        "RwLock",
        ".await",
        "tracing::",
        "info!(",
        "warn!(",
        "debug!(",
        "error!(",
        "note_frame(",
        "note_sample(",
        "blocking_send",
        "std::env",
        // No paren: it bans `node_env_os` too, and it is not a call the
        // FR-135 ratchet's `agent_env_reads` would count.
        "node_env",
        "caps()",
    ];

    /// Comments are not code: they are cut before the scan, as `body_of` cuts
    /// them.
    fn d28_clean(body: &str, what: &str) {
        let body = body
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        for word in D28_BANNED {
            assert!(!body.contains(word), "`{word}` in {what}: FR-167 D28");
        }
    }

    /// #5008 review M3 — the pass's callees, one level down, as the pass
    /// reaches them: R7's sink and its port, the followers' fan-out (I6), the
    /// plan's read, the key-frame gate, the FFmpeg opener's wrapper, the idle
    /// limit's sample, and FR-70 M1's FFmpeg encoder under `Ops<E>`. Each
    /// exception is named here and in `docs/rc-media-pipeline.md` § R8's D28
    /// table; anything else these bodies gain fails.
    #[test]
    fn the_passs_callees_take_no_lock_and_write_no_line() {
        let norm = |s: &str| s.replace("\r\n", "\n");
        let stage = stage_src();
        let sink = norm(include_str!("../media_sink.rs"));
        let share = norm(include_str!("../media_share.rs"));
        let inflight = norm(include_str!("../media_inflight.rs"));
        let plan = norm(include_str!("plan.rs"));
        let kf = norm(include_str!("kf_policy.rs"));
        let opener = norm(include_str!("stage_ffmpeg.rs"));
        let idle = norm(include_str!("../session_idle.rs"));
        let handle = norm(include_str!("ffmpeg/handle.rs"));
        let enc = norm(include_str!("ffmpeg/encoder.rs"));

        let blocks = [
            (&stage, "impl PacketSink for DcSinkPort {"),
            (&sink, "impl SinkFacts {"),
            (&inflight, "impl SendWaitSince {"),
            (
                &share,
                "impl crate::encode::stage::Followers for FanOutSink {",
            ),
            (&kf, "impl KeyframeGate {"),
            (&opener, "impl StageOpener for FfmpegOpener {"),
            (&idle, "pub fn sample(frame: &Frame, at: Instant)"),
            (&idle, "pub fn signatures(frame: &Frame)"),
        ];
        for (src, head) in blocks {
            d28_clean(block(src, head), head);
        }
        let bodies = [
            (&sink, "impl DcSink {", "state"),
            (&sink, "impl DcSink {", "submit"),
            (&sink, "impl DcSink {", "facts"),
            (&plan, "impl PlanCell {", "load_or"),
            (&plan, "impl PlanCell {", "try_load"),
            (&plan, "impl PlanCell {", "decode"),
        ];
        for (src, anchor, name) in bodies {
            d28_clean(&body_of(src, anchor, name), name);
        }

        // FR-70 M1's FFmpeg encoder, as `Ops<E>` drives it on the pass. Its
        // `caps()` reads the environment (`reconfig_forces_idr`), so `Ops`
        // reads it once, at the open (`Ops::new`), and never on the pass.
        let ops = block(&stage, "impl<E: Rebuilds> StageBackend for Ops<E> {");
        d28_clean(ops, "Ops<E>");
        assert!(
            squeeze(&body_of(&stage, "impl<E: Rebuilds> Ops<E> {", "new"))
                .contains("caps:encoder.caps(),")
        );
        let delegates = block(&handle, "impl EncoderOps for FfmpegEncoder {");
        for name in [
            "encode_sync",
            "set_bitrate",
            "request_keyframe",
            "adopt_rebuilt",
            "rebuild_spec",
            "rebuild_spec_at",
            "current_maxrate_bps",
            "rate_stats",
            "is_fresh",
        ] {
            d28_clean(&body_of(delegates, "", name), name);
        }
        for name in [
            "encode_sync",
            "request_keyframe",
            "adopt_rebuilt",
            "rebuild_spec_at",
            "current_maxrate_bps",
            "rate_stats",
            "is_fresh",
            "take_frame",
            "give_back",
            "convert_into",
            "stamp_frame",
            "drain_packets",
            "encode_through_gpu_input",
            "encode_through_vt",
        ] {
            d28_clean(&body_of(&enc, "impl FfmpegEncoder {", name), name);
        }
        // `set_bitrate`: D28's named exception. Its two in-place arms each
        // write one `tracing::debug!` per rate move, off at the default INFO
        // filter; the encoder is the OFF arm's too, which keeps them. Its
        // rebuild arm logs, and the stage never reaches it: `Ops` calls
        // `set_bitrate` only for an in-place encoder, and a rebuild-bound one
        // is exactly `RateReconfig::Rebuild`.
        let set = body_of(&enc, "impl FfmpegEncoder {", "set_bitrate");
        let (in_place, rebuild) = set
            .split_once("RateReconfig::Rebuild =>")
            .expect("set_bitrate's rebuild arm");
        assert_eq!(in_place.matches("tracing::debug!(").count(), 2);
        d28_clean(&in_place.replace("tracing::debug!(", ""), "set_bitrate");
        assert!(rebuild.contains("self.reopen("), "the rebuild arm");
        assert!(
            squeeze(&body_of(
                &enc,
                "impl FfmpegEncoder {",
                "supports_dynamic_bitrate"
            ))
            .contains("!matches!(self.rate_mode,RateReconfig::Rebuild)")
        );
        assert!(
            squeeze(&body_of(ops, "", "apply_rate"))
                .contains("ifself.caps.supports_dynamic_bitrate{self.encoder.set_bitrate(bps);")
        );
    }

    /// A body with its whitespace gone, for a form that rustfmt may wrap.
    fn squeeze(s: &str) -> String {
        s.split_whitespace().collect()
    }
}
