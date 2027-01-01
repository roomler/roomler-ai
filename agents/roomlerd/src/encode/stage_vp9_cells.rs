// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 part 2 (FR-167 #5004, AC3) — the VP9-444 loop's simulator cells
//! that need no libvpx: its rate law as the controller produces it (the plan
//! read, the pace, the unbounded triple), the stage's hand-off for a
//! discardable frame (#5004 Q-F) with the FFmpeg path pinned byte-identical,
//! and the transport profile told in place (Q-B). The cells that drive
//! libvpx itself (a dims change off the stage, the odd crop, an open that
//! fails with its reason) are `stage_vp9`'s, under `vp9-444`; they share this
//! file's harness.
//!
//! ⚠️ VP9's plan read has no shadow history (FR-70's M3a never ran on the VP9
//! pump, by decision; design §6), so these cells and the field pair are its
//! whole proof. Each one restates the old pump's arithmetic or arm next to the
//! law under test, so a drift in either reads red here.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use roomler_ai_remote_control::models::ChromaFormat;

use super::EncodedPacket;
use super::controller::{RateLaw, SessionController, SessionFacts};
use super::governor::{GovernorFlags, RateGovernor};
use super::kf_policy::KeyframeGate;
use super::plan::{Plan, PlanCell, PlanKnobs, StageFields};
use super::policy::DimsInputs;
use super::stage::{
    Alone, BackendFacts, BackendStats, EncodeStage, FrameSource, OpenAsked, OpenAt, OpenFault,
    PacketSink, Parts, RateApplied, RateMoveCost, StageBackend, StageEvent, StageOpener, Submitted,
    Taken,
};
use crate::capture::{Damage, Frame, PixelFormat};
use crate::media_plan::OpenTrail;
use crate::media_sink::SinkState;
use crate::peer::TargetResolution;

// ─── The harness: a stage on its thread, fed and drained by the test ───────

/// A BGRA frame of `w`×`h`, its pixels moved by `t` so each frame differs.
pub(crate) fn frame(w: u32, h: u32, t: u64) -> Frame {
    let mut data = vec![0u8; (w * h * 4) as usize];
    for (i, px) in data.chunks_exact_mut(4).enumerate() {
        let v = (i as u64).wrapping_mul(31).wrapping_add(t) as u8;
        px[0] = v;
        px[1] = v.wrapping_mul(3);
        px[2] = 128;
        px[3] = 255;
    }
    Frame {
        width: w,
        height: h,
        stride: w * 4,
        pixel_format: PixelFormat::Bgra,
        data: data.into(),
        monotonic_us: t,
        monitor: 0,
        damage: Damage::Unknown,
        source: None,
    }
}

/// A capture of `native` dims, a frame every `every`.
pub(crate) struct TestSource {
    pub native: (u32, u32),
    pub every: Duration,
    next: Instant,
    t: u64,
}

impl TestSource {
    pub(crate) fn new(native: (u32, u32), every: Duration) -> Self {
        TestSource {
            native,
            every,
            next: Instant::now(),
            t: 0,
        }
    }
}

impl FrameSource for TestSource {
    fn take(&mut self, deadline: Instant) -> Taken {
        let now = Instant::now();
        if now < self.next {
            std::thread::sleep(self.next.min(deadline).saturating_duration_since(now));
            if Instant::now() < self.next {
                return Taken::Empty;
            }
        }
        self.next = Instant::now() + self.every;
        self.t += 16_667;
        Taken::Frame(
            frame(self.native.0, self.native.1, self.t),
            Some(Instant::now()),
            Vec::new(),
        )
    }
    fn set_output_cap(&mut self, _: Option<(u32, u32)>) {}
    fn waiting(&self) -> bool {
        false
    }
    fn hold(&self) {}
    fn pace(&self, _: Option<u32>) {}
    fn due(&self, _: Option<Instant>) {}
}

/// What the test sink saw, shared with the test.
#[derive(Default)]
pub(crate) struct SinkSeen {
    /// While set, every submit is refused `Full` (a watermark or the channel's).
    pub full: AtomicBool,
    /// While set, the channel is not open yet: each frame is dropped before
    /// its hand-off (`DropWhy::NotOpen`).
    pub not_open: AtomicBool,
    pub taken: AtomicU64,
    pub refused: AtomicU64,
    /// Bit 1 of the last record taken or refused (the discardable mark).
    pub last_flags: AtomicUsize,
    /// When each record was taken, while set (`peer::vp9_stage`'s two-clock
    /// measurement, #5033). Off, the cells record nothing.
    pub stamps: std::sync::Mutex<Option<Vec<Instant>>>,
}

#[derive(Clone, Default)]
pub(crate) struct TestSink(pub Arc<SinkSeen>);

impl PacketSink for TestSink {
    fn state(&self) -> SinkState {
        if self.0.not_open.load(Ordering::Relaxed) {
            SinkState::NotOpen
        } else {
            SinkState::Ready
        }
    }
    fn wake_when_ready(&self, _: std::thread::Thread) {}
    fn submit(&self, _: u64, _: Instant, wire: bytes::Bytes) -> Submitted {
        self.0
            .last_flags
            .store(usize::from(wire[4]), Ordering::Relaxed);
        if self.0.full.load(Ordering::Relaxed) {
            self.0.refused.fetch_add(1, Ordering::Relaxed);
            Submitted::Full
        } else {
            self.0.taken.fetch_add(1, Ordering::Relaxed);
            if let Some(stamps) = self.0.stamps.lock().expect("stamps").as_mut() {
                stamps.push(Instant::now());
            }
            Submitted::Taken
        }
    }
    fn capacity(&self) -> usize {
        4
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

/// A plan the stage acts on at `target`, as a controller would publish it
/// before the first open: unbounded (VP9's), 30 fps, direct.
pub(crate) fn plan(target: (u32, u32), epoch: u64) -> Plan {
    Plan {
        bitrate_bps: 2_000_000,
        dims: target,
        fps: 30,
        queue_budget_bytes: usize::MAX,
        queue_hard_budget_bytes: usize::MAX,
        queue_lag_bound_ms: 0,
        stage: StageFields {
            target: TargetResolution::Fixed {
                width: target.0,
                height: target.1,
            },
            keepalive: Duration::from_millis(60),
            chroma: ChromaFormat::Yuv420,
            skip_divisor: 1,
            open_fps: 30,
            swap_fps: 30,
            ..StageFields::neutral()
        },
        epoch,
    }
}

/// A stage on its thread, the test as its controller.
pub(crate) struct Harness {
    pub cell: Arc<PlanCell>,
    pub events: tokio::sync::mpsc::Receiver<StageEvent>,
    pub stop: Arc<AtomicBool>,
    pub sink: Arc<SinkSeen>,
    pub plan: Plan,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    pub(crate) fn start<O: StageOpener, F: FrameSource>(opener: O, source: F, first: Plan) -> Self {
        let cell = Arc::new(PlanCell::new(first));
        let (tx, events) = tokio::sync::mpsc::channel(super::stage::EVENT_DEPTH);
        let stop = Arc::new(AtomicBool::new(false));
        let sink = TestSink::default();
        let seen = Arc::clone(&sink.0);
        let join = EncodeStage::spawn(Parts {
            session: "cells".to_string(),
            cell: Arc::clone(&cell),
            events: tx,
            opener,
            sink,
            source,
            followers: Alone,
            stop: Arc::clone(&stop),
            native_dims: Arc::new(AtomicU64::new(0)),
            encoded_dims: Arc::new(AtomicU64::new(0)),
            send_epoch: Arc::new(AtomicU64::new(0)),
            kf_gate: KeyframeGate::new(false),
            stall_watch: (false, Duration::from_millis(250)),
            capture_backend: "cells",
            frame_share: false,
        });
        Harness {
            cell,
            events,
            stop,
            sink: seen,
            plan: first,
            join,
        }
    }

    /// The next event within `within`, `None` past it.
    pub(crate) fn next(&mut self, within: Duration) -> Option<StageEvent> {
        let until = Instant::now() + within;
        loop {
            match self.events.try_recv() {
                Ok(ev) => return Some(ev),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return None,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    if Instant::now() >= until {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// Publish `f(plan)` with the epoch one on.
    pub(crate) fn publish(&mut self, f: impl FnOnce(&mut Plan)) {
        let mut p = self.plan;
        f(&mut p);
        p.epoch = self.plan.epoch + 1;
        self.plan = p;
        self.cell.publish(&p);
    }

    /// The controller's half of the open protocol (#5003 A8): answer an ask
    /// at `bps`, and follow `Built` and `Adopted` with the encoder count (A7).
    /// Hands back every other event.
    pub(crate) fn drive(&mut self, ev: StageEvent, bps: u32) -> Option<StageEvent> {
        match ev {
            StageEvent::OpenAsked(a) => {
                self.publish(|p| {
                    p.stage.open_ask = a.ask;
                    p.stage.open_for = a.dims;
                    p.stage.open_bps = bps;
                });
                Some(StageEvent::OpenAsked(a))
            }
            StageEvent::Built(b) => {
                let seq = b.encoder_seq;
                self.publish(|p| p.stage.encoder_seq = seq);
                Some(StageEvent::Built(b))
            }
            StageEvent::Adopted {
                at,
                kind,
                facts,
                open_us,
                spawned_epoch,
                encoder_seq,
            } => {
                self.publish(|p| {
                    p.stage.encoder_seq = encoder_seq;
                    p.stage.replace_bps = 0;
                });
                Some(StageEvent::Adopted {
                    at,
                    kind,
                    facts,
                    open_us,
                    spawned_epoch,
                    encoder_seq,
                })
            }
            other => Some(other),
        }
    }

    pub(crate) fn finish(mut self) {
        self.stop.store(true, Ordering::Release);
        while self.next(Duration::from_secs(5)).is_some() {}
        if let Some(j) = self.join.take() {
            j.join().expect("the stage thread panicked");
        }
    }
}

// ─── A backend with no codec: the stage's arms, observed ────────────────────

#[derive(Default)]
struct FakeSeen {
    profiles: std::sync::Mutex<Vec<bool>>,
}

struct FakeBackend {
    dims: (u32, u32),
    discardable: bool,
    coded: u64,
    seen: Arc<FakeSeen>,
}

impl StageBackend for FakeBackend {
    type Replacement = ();
    type Spec = ();
    const HARDWARE: bool = false;

    fn encode(
        &mut self,
        _: &Frame,
        force_idr: bool,
        _: Option<super::charge::Gate>,
    ) -> anyhow::Result<Vec<EncodedPacket>> {
        let key = force_idr || self.coded == 0;
        self.coded += 1;
        Ok(vec![EncodedPacket {
            data: vec![0xAB; 64],
            is_keyframe: key,
            duration_us: 33_333,
            qp: None,
            discardable: self.discardable && !key,
        }])
    }
    fn apply_rate(&mut self, _: u32) -> RateApplied {
        RateApplied::InPlace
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
    fn facts(&self) -> BackendFacts {
        BackendFacts {
            name: "fake",
            hw: false,
            chroma444: false,
            rate_move: RateMoveCost::InPlace { idr: false },
            maxrate_bps: 2_000_000,
            fresh: self.coded == 0,
            dims: self.dims,
            fps: 30,
        }
    }
    fn stats(&mut self) -> BackendStats {
        BackendStats::default()
    }
    fn apply_profile(&mut self, constrained: bool) {
        self.seen.profiles.lock().unwrap().push(constrained);
    }
}

struct FakeOpener {
    discardable: bool,
    seen: Arc<FakeSeen>,
}

impl StageOpener for FakeOpener {
    type Backend = FakeBackend;
    fn open(&mut self, at: &OpenAt, _: &Frame) -> Result<(FakeBackend, OpenTrail), OpenFault> {
        Ok((
            FakeBackend {
                dims: at.dims,
                discardable: self.discardable,
                coded: 0,
                seen: Arc::clone(&self.seen),
            },
            OpenTrail::default(),
        ))
    }
}

/// Run a fake-backend stage until `n` frames are encoded; the encoded events.
fn run_fake(
    discardable: bool,
    sink_full_after: Option<u64>,
    flips: &[bool],
) -> (Vec<super::stage::Encoded>, Arc<FakeSeen>, Arc<SinkSeen>) {
    let seen = Arc::new(FakeSeen::default());
    let opener = FakeOpener {
        discardable,
        seen: Arc::clone(&seen),
    };
    let mut h = Harness::start(
        opener,
        TestSource::new((320, 180), Duration::from_millis(4)),
        plan((320, 180), 1),
    );
    let mut encoded = Vec::new();
    let mut flips = flips.iter().copied().peekable();
    let until = Instant::now() + Duration::from_secs(20);
    while (encoded.len() < 12 || flips.peek().is_some()) && Instant::now() < until {
        let Some(ev) = h.next(Duration::from_millis(500)) else {
            continue;
        };
        if let Some(StageEvent::Encoded(e)) = h.drive(ev, 2_000_000) {
            // The next flip only once the stage has applied the last plan, so
            // no value is published and replaced between two of its passes.
            let applied = e.plan_epoch >= h.plan.epoch;
            encoded.push(*e);
            if sink_full_after == Some(encoded.len() as u64) {
                h.sink.full.store(true, Ordering::Relaxed);
            }
            if applied && let Some(c) = flips.next() {
                h.publish(|p| p.stage.constrained = c);
            }
        }
    }
    // One more frame under the last plan, so its flip was applied.
    while Instant::now() < until {
        let Some(ev) = h.next(Duration::from_millis(500)) else {
            continue;
        };
        if let Some(StageEvent::Encoded(e)) = h.drive(ev, 2_000_000)
            && e.plan_epoch >= h.plan.epoch
        {
            encoded.push(*e);
            break;
        }
    }
    let sink = Arc::clone(&h.sink);
    h.finish();
    assert!(
        encoded.len() >= 12,
        "the stage encoded {} frames",
        encoded.len()
    );
    (encoded, seen, sink)
}

// ─── Q-F: the record and the shed's key frame ───────────────────────────────

/// #5004 Q-F — off libvpx nothing is discardable, so the stage's record is
/// `frame_video_bytes`' byte for byte and every shed asks a key frame, as the
/// FFmpeg pump's did; a discardable access unit carries bit 1 and its shed asks
/// none, as the VP9 pump's `layering::on_shed` did.
#[test]
fn the_record_and_the_shed_ask_are_the_ffmpeg_pumps_off_libvpx() {
    for key in [false, true] {
        let p = EncodedPacket {
            data: b"frame".to_vec(),
            is_keyframe: key,
            duration_us: 0,
            qp: None,
            discardable: false,
        };
        assert_eq!(
            super::layering::record_bytes(&p, 0x0102_0304_0506_0708),
            crate::peer::frame_video_bytes(b"frame", key, 0x0102_0304_0506_0708),
            "a referenced record is frame_video_bytes' (key {key})"
        );
        assert!(super::layering::shed_asks_key_frame([&p]));
    }
    let tl1 = EncodedPacket {
        data: b"frame".to_vec(),
        is_keyframe: false,
        duration_us: 0,
        qp: None,
        discardable: true,
    };
    assert!(!super::layering::shed_asks_key_frame([&tl1]));
}

/// #5004 Q-F, through the stage: a referenced frame shed asks a key frame
/// (`resync_asks`), a discardable one does not, and the record that reached
/// the sink carries bit 1 only for the discardable one.
#[test]
fn a_shed_asks_a_key_frame_only_for_a_referenced_frame() {
    let (encoded, _, sink) = run_fake(false, Some(4), &[]);
    let asked: u32 = encoded.iter().map(|e| e.resync_asks).sum();
    let shed: u32 = encoded.iter().map(|e| e.shed).sum();
    assert!(shed > 0, "the sink refused nothing");
    assert!(asked > 0, "a referenced shed asked no key frame");
    assert_eq!(sink.last_flags.load(Ordering::Relaxed) & 0x02, 0);

    let (encoded, _, sink) = run_fake(true, Some(4), &[]);
    let shed: u32 = encoded.iter().map(|e| e.shed).sum();
    let asked: u32 = encoded
        .iter()
        .filter(|e| !e.key)
        .map(|e| e.resync_asks)
        .sum();
    assert!(shed > 0, "the sink refused nothing");
    assert_eq!(asked, 0, "a discardable shed asked a key frame");
    assert_eq!(sink.last_flags.load(Ordering::Relaxed) & 0x02, 0x02);
}

// ─── Q-B: the transport profile, told in place ──────────────────────────────

/// #5004 Q-B — the stage tells the live encoder a transport profile it was not
/// opened at, once per change, and never reopens for it (no second `Built`):
/// the old VP9 pump's in-place flip.
#[test]
fn a_profile_flip_is_told_once_and_in_place() {
    // The plan opens direct (constrained false); then flips relay, relay,
    // direct, direct, relay.
    let (encoded, seen, _) = run_fake(false, None, &[true, true, false, false, true]);
    assert_eq!(*seen.profiles.lock().unwrap(), vec![true, false, true]);
    let seqs: std::collections::BTreeSet<u64> = encoded.iter().map(|e| e.encoder_seq).collect();
    assert_eq!(seqs.len(), 1, "a flip reopened the encoder: {seqs:?}");
}

// ─── Q-A: VP9's law, as the controller produces it ──────────────────────────

fn controller(constrained: bool) -> SessionController {
    let governor = RateGovernor::new(
        60,
        8,
        GovernorFlags::from_env(),
        0, // the VP9 pump's governor has no learner
        None,
        Instant::now(),
    );
    SessionController::new(governor, PlanKnobs::from_env(), constrained, false, None)
}

fn facts(law: RateLaw, native: (u32, u32)) -> SessionFacts {
    SessionFacts {
        codec_label: "vp9",
        cell_444: matches!(
            law,
            RateLaw::Vp9 {
                chroma444: true,
                ..
            }
        ),
        user_pick: false,
        dial_pct: 100,
        viewers: 1,
        shared_split: true,
        target_fps: 60,
        want_fps: 60,
        native,
        law,
    }
}

fn dims_inputs(native: (u32, u32)) -> DimsInputs {
    DimsInputs {
        native_w: native.0,
        native_h: native.1,
        merged_target: TargetResolution::Native,
        merged_priority_cap: None,
        slow_link_cap: None,
        refined: false,
        refined_cap: None,
        soft_cap: None,
    }
}

fn ask(dims: (u32, u32)) -> OpenAsked {
    OpenAsked {
        at: Instant::now(),
        ask: 1,
        dims,
        native: dims,
        capacity: 8,
        rebuild: false,
        real: true,
        stalled: false,
        stalls_total: 0,
    }
}

/// The old VP9-444 pump's ceiling block ("VP9-444 set_bitrate (AIMD)"),
/// restated: what `RateLaw::Vp9` must produce.
#[allow(clippy::too_many_arguments)]
fn old_pump_ceiling(
    dims: (u32, u32),
    target_fps: u32,
    paced_sw: Option<u32>,
    sw_tier: bool,
    chroma444: bool,
    quality: u8,
    constrained: bool,
    viewers: u32,
) -> u32 {
    let (ew, eh) = dims;
    let base = if sw_tier {
        super::bitrate_base_for_fps(ew, eh, paced_sw.unwrap_or(target_fps))
    } else {
        super::initial_bitrate_for_fps(ew, eh, target_fps)
    };
    let base = if chroma444 {
        base.saturating_mul(3) / 2
    } else {
        base
    };
    let cap = if constrained {
        super::relay_max_bps()
    } else {
        u32::MAX
    };
    let ceiling = crate::peer::quality::target_bitrate(quality, base).min(cap);
    let floor = super::area_min_bitrate_bps(ew, eh, constrained);
    super::shared_split_ceiling_bps(ceiling, viewers, floor, constrained, true)
}

/// AC3, the plan read — VP9's ceiling at the stage's open is the old pump's
/// block, over dims, the quality pick, the chroma, the tier and the transport.
#[test]
fn vp9s_ceiling_is_the_old_pumps_block() {
    for dims in [(1920, 1080), (1280, 720), (3840, 2160), (2880, 1800)] {
        for quality in [0u8, 1, 2] {
            for chroma444 in [false, true] {
                for sw_tier in [false, true] {
                    for constrained in [false, true] {
                        let mut c = controller(constrained);
                        let law = RateLaw::Vp9 {
                            quality,
                            sw_tier,
                            chroma444,
                        };
                        c.on_open_asked(&ask(dims), &facts(law, dims));
                        let want = old_pump_ceiling(
                            dims,
                            60,
                            None,
                            sw_tier,
                            chroma444,
                            quality,
                            constrained,
                            1,
                        );
                        assert_eq!(
                            c.last_ceiling_bps, want,
                            "{dims:?} q{quality} 444 {chroma444} tier {sw_tier} relay {constrained}"
                        );
                    }
                }
            }
        }
    }
}

/// AC3, the pace — with FR-112 P2's tier, VP9's base follows the software
/// pace, and the plan carries it as `fps` with `paced` set; the HW pace
/// (FFmpeg's law, on the same governor) is not engaged by it.
#[test]
fn vp9s_plan_paces_at_the_software_pace() {
    let native = (2560, 1440);
    let law = RateLaw::Vp9 {
        quality: 0,
        sw_tier: true,
        chroma444: true,
    };
    let mut c = controller(false);
    // A host that encodes at ~40 ms a frame cannot hold 60.
    for _ in 0..12 {
        let _ = c.governor.pace_software(40.0, 60);
    }
    let paced = c
        .governor
        .paced_software_fps()
        .expect("40 ms a frame paces a 60 fps target");
    assert!(paced < 60);
    let s = facts(law, native);
    c.on_open_asked(&ask(native), &s);
    assert_eq!(
        c.last_ceiling_bps,
        old_pump_ceiling(native, 60, Some(paced), true, true, 0, false, 1),
        "the base follows the paced rate"
    );
    let p = c.produce(&s, dims_inputs(native), false, Instant::now());
    assert_eq!(p.fps, paced);
    assert!(p.stage.paced);
    // FFmpeg's law on the same governor reads the HW pace, which is not engaged.
    let p = c.produce(
        &facts(RateLaw::Ffmpeg, native),
        dims_inputs(native),
        false,
        Instant::now(),
    );
    assert!(!p.stage.paced);
    assert_eq!(p.fps, 60);
}

/// AC3, the triple — VP9's plan is unbounded on both transports (the old pump
/// gated on the channel's capacity and its followers, never on bytes), so the
/// stage's byte gate never trips; its epoch holds while nothing moves and
/// moves when a field does.
#[test]
fn vp9s_plan_is_unbounded_and_its_epoch_holds() {
    let native = (1920, 1080);
    for constrained in [false, true] {
        let law = RateLaw::Vp9 {
            quality: 0,
            sw_tier: true,
            chroma444: true,
        };
        let mut c = controller(constrained);
        let s = facts(law, native);
        let now = Instant::now();
        let a = c.produce(&s, dims_inputs(native), false, now);
        assert_eq!(a.queue_budget_bytes, usize::MAX);
        assert_eq!(a.queue_hard_budget_bytes, usize::MAX);
        assert!(!super::rate_profile::direct_gate_trips(
            64 << 20,
            a.queue_budget_bytes,
            a.queue_hard_budget_bytes,
            10_000.0,
            a.queue_lag_bound_ms,
        ));
        assert!(64 << 20 < a.queue_budget_bytes, "the constrained gate");
        let b = c.produce(&s, dims_inputs(native), false, now);
        assert_eq!(a.epoch, b.epoch, "nothing moved, and the epoch did");
        c.ask_key_frame();
        let k = c.produce(&s, dims_inputs(native), false, now);
        assert_eq!(
            k.epoch,
            b.epoch + 1,
            "a key frame asked moves the epoch once"
        );
        // FFmpeg's arm is `produce_staged` itself, untouched (a fresh
        // controller with no pipe measurement may read M3a's triple as
        // unbounded too, so no bound is asserted for it here).
    }
}
