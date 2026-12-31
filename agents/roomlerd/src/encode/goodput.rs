// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Measured-rate v2 — estimate what the session is ACTUALLY delivering,
//! and (stage 1) derive the bitrate ceiling from it.
//!
//! ## Why
//!
//! Every constrained-path decision keys off a NOMINAL relay clamp
//! (3 Mbps) and a boolean `constrained`, and the DIRECT path had no
//! absolute anchor at all: sessions (re)open at the resolution-derived
//! ceiling (15 Mbps at 2880×1800) while the pipe drains ~10, and the
//! whole mismatch lands as send-queue lag + production skips (field
//! 2026-08-26, neo16↔WINHOST-J — the "sluggish, then chunky" drag).
//! The AIMD only observes send-channel occupancy, so it rediscovers the
//! pipe by congesting it on every burst.
//!
//! ## The one hard problem: a fast sample is not evidence
//!
//! Handing a frame to SCTP is not the same as delivering it. When the
//! socket buffer has headroom a frame serialises in microseconds, which
//! computes to an absurd throughput that says nothing about the pipe —
//! it is a LOWER BOUND ("at least this fast"), not a measurement.
//!
//! Stage 0 answered this with busy-period bracketing (only measure an
//! unbroken ≥300 ms stretch where the queue never dried), which turned
//! out to be structurally unsatisfiable on the sessions that need it:
//! at 40 fps a ~30 KB frame drains in ~24 ms — just under the ~25 ms
//! inter-arrival — so the queue momentarily dries between frames even
//! while the CUMULATIVE deficit grows. Field heartbeats read
//! `goodput_samples: "(0, N)"` all session.
//!
//! v2 keeps the philosophy and fixes the granularity: the send task
//! times each frame's chunked `dc.send()` serialisation. A frame whose
//! serialisation took at least [`MIN_BLOCKED_SEND`] was flow-controlled
//! by SCTP for its whole transit — its bytes-over-time IS the drain
//! rate during that window. Sub-threshold sends are buffer headroom and
//! are DISCARDED at the source, so no amount of idle traffic can bias
//! the estimate upward. The governor then folds one WINDOW at a time
//! (its existing 1 s cadence): the window's samples are aggregated
//! byte-weighted (Σbytes / Σelapsed) and the aggregate must carry at
//! least [`MIN_WINDOW_BLOCKED`] of genuinely-blocked time to count —
//! one lone borderline frame is not a window's worth of evidence.
//!
//! Consequences worth knowing:
//!
//! - On an idle/unbound link nothing qualifies, the estimate stays
//!   `None`, and every derived quantity falls back to the nominal band.
//! - Any sustained overrun (a drag burst, relay congestion) produces a
//!   steady stream of qualifying samples within its first seconds.
//!
//! ## Asymmetric adaptation
//!
//! Down fast, up slow. A VPN throttling mid-session is something to
//! believe immediately; one lucky burst is not evidence the pipe grew.
//! The estimate also decays to `None` after [`CONFIDENCE_TTL`] without a
//! qualifying window, so a stale number can never outlive the conditions
//! that produced it — silence reverts to the nominal band rather than
//! pinning whatever was last true.
//!
//! ## Stage 1 — consumption
//!
//! [`derived_ceiling_bps`] turns the estimate into a bitrate ceiling:
//! `0.85 × G`, floored at 1 Mbps (insurance against a pathological
//! sample bricking video — the EWMA recovers in 2-3 windows anyway).
//! The governor applies `ceiling := min(nominal, derived)` — the
//! measurement may only ever LOWER the clamp, because the nominal clamp
//! also protects the TURN path. Kill switch:
//! `ROOMLERD_MEASURED_CEILING=0` / config `measured_ceiling`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Per-frame source rule: a frame whose chunked serialisation took less
/// than this was absorbed by buffer headroom and measures nothing. At
/// 10 Mbps this is ~12.5 KB of genuinely-paced bytes — any motion frame
/// under congestion qualifies easily.
pub const MIN_BLOCKED_SEND: Duration = Duration::from_millis(10);

/// Per-window aggregate rule: the governor folds one window (~1 s) of
/// samples at a time; the window's summed blocked time must reach this
/// before its byte-weighted rate counts as a measurement.
pub const MIN_WINDOW_BLOCKED: Duration = Duration::from_millis(60);

/// How long an estimate outlives its last qualifying window.
pub const CONFIDENCE_TTL: Duration = Duration::from_secs(60);

/// Stage-1 safety margin: the ceiling derived from a measurement is 85 %
/// of it (same margin the REMB path uses), so the encoder converges just
/// UNDER the pipe instead of riding it.
pub const MEASURED_CEILING_PCT: u64 = 85;

/// EWMA weight for a window BELOW the current estimate — the pipe
/// shrank, believe it quickly.
pub(super) const ALPHA_DOWN: f64 = 0.50;

/// EWMA weight for a window ABOVE it — the pipe may have grown, or we
/// may have caught one good burst. Move slowly.
pub(super) const ALPHA_UP: f64 = 0.10;

/// Most samples the sink will hold before dropping the oldest. Bounds
/// the memory if the folding side ever stops draining; the estimator
/// only needs recent history, so the old ones are the right ones to lose.
const MAX_PENDING: usize = 256;

/// [`MEASURED_CEILING_PCT`] of a measured rate, floored at 1 Mbps.
pub fn derived_ceiling_bps(goodput_bps: u32) -> u32 {
    (((goodput_bps as u64) * MEASURED_CEILING_PCT / 100) as u32).max(1_000_000)
}

/// [`MEASURED_CEILING_PCT`] of a rate that is set and not measured, so with no
/// floor under it (#5485).
pub fn under(bps: u32) -> u32 {
    (u64::from(bps) * MEASURED_CEILING_PCT / 100) as u32
}

/// FR-59 P1 — the bitrate FLOOR a measured pipe justifies.
///
/// `MIN_BITRATE_BPS` (1.5 Mbps) is a legibility floor calibrated for the
/// 2–9 Mbps band every measured relay had sat in. It is also the AIMD's
/// `floor_bps`, so on a slower pipe it is not a floor but a **pin**: the
/// multiplicative decrease bottoms out there and the encoder keeps
/// emitting multiples of what the link carries. Field 2026-09-01
/// (CORPLAP-3 → neo16 over a phone hotspot): a measured 395 kbps pipe met
/// a 1.5 Mbps floor — 3.8× — and the excess became 2.3–7.1 s of viewer
/// paint age queued below every agent counter.
///
/// So the floor descends, but **only on evidence**: `goodput_bps` is a
/// held measurement, and this returns the nominal floor unchanged unless
/// the measurement is actually below it. `hard_min_bps` is the absolute
/// stop — below roughly that, a full-resolution frame is illegible at any
/// QP and the honest lever is fewer pixels, not fewer bits.
///
/// ⚠ Deliberately the same `MEASURED_CEILING_PCT` margin the ceiling
/// uses: the floor is "what the pipe carries", and if it were set AT the
/// measurement the AIMD could not converge below the drain rate it is
/// trying to sit under.
pub fn measured_floor_bps(goodput_bps: u32, nominal_floor_bps: u32, hard_min_bps: u32) -> u32 {
    let derived = ((goodput_bps as u64) * MEASURED_CEILING_PCT / 100) as u32;
    if derived >= nominal_floor_bps {
        return nominal_floor_bps;
    }
    derived.max(hard_min_bps).min(nominal_floor_bps)
}

/// One qualifying blocked send: how many bytes, serialised over how long
/// with SCTP flow control engaged the whole way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockedSend {
    pub bytes: u64,
    pub elapsed: Duration,
    /// FR-119 P2b-13 — the frame was a keyframe. SCTP grows its congestion
    /// window only while data is queued, so on a fast path the deltas leave
    /// it about one frame's size, and a keyframe many times larger spends its
    /// send growing the window again: its drain rate is the ramp, not the
    /// path. The governor reads this to tell the two apart.
    pub keyframe: bool,
    /// #5466 — what the path carried meanwhile, bytes, of every channel: what the far
    /// end acknowledged. `None` where that is not known. What came through behind a
    /// shut gate has no `bytes`: nobody says whose it was.
    pub path: Option<u64>,
}

impl BlockedSend {
    /// #5466 — the path's, not the video's share of it, where that is known.
    pub fn whole(self) -> Option<Self> {
        let bytes = self.path?;
        Some(Self { bytes, ..self })
    }
}

/// The hand-off between the send task (which times each frame's
/// serialisation) and the pump (which folds one window at its existing
/// 1 s cadence).
///
/// A plain `std::sync::Mutex` on purpose: the send task holds it for a
/// push with no `.await` inside, at most once per frame, so an async
/// mutex would buy nothing and cost a yield on the video path.
#[derive(Clone, Default)]
pub struct GoodputSink {
    pending: Arc<Mutex<Vec<BlockedSend>>>,
}

fn push(pending: &mut Vec<BlockedSend>, read: BlockedSend) {
    if pending.len() >= MAX_PENDING {
        pending.remove(0);
    }
    pending.push(read);
}

impl GoodputSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called by the send task after each frame that reached the wire.
    /// The [`MIN_BLOCKED_SEND`] source rule is enforced HERE so callers
    /// report every frame unconditionally — a sub-threshold send is
    /// headroom, not evidence, and never enters the window. Cheap and
    /// infallible — a poisoned lock is ignored rather than propagated,
    /// because losing a telemetry sample must never take down the video
    /// path.
    pub fn record(&self, bytes: u64, elapsed: Duration) {
        self.record_frame(bytes, elapsed, false);
    }

    /// FR-119 P2b-13 — [`Self::record`], saying whether the frame was a
    /// keyframe (the send tasks read it from the frame's own header).
    pub fn record_frame(&self, bytes: u64, elapsed: Duration, keyframe: bool) {
        self.record_on(bytes, elapsed, keyframe, None);
    }

    /// [`Self::record_frame`], and what the path carried meanwhile
    /// ([`BlockedSend::path`]).
    pub fn record_on(&self, bytes: u64, elapsed: Duration, keyframe: bool, path: Option<u64>) {
        if elapsed < MIN_BLOCKED_SEND || bytes == 0 {
            return;
        }
        if let Ok(mut pending) = self.pending.lock() {
            push(
                &mut pending,
                BlockedSend {
                    bytes,
                    elapsed,
                    keyframe,
                    path,
                },
            );
        }
    }

    /// #5466 — what left behind a shut gate (`crate::media_queue`), in place of
    /// the sends that block no more. It comes from the encode path, which waits
    /// for no lock: a reading that meets another there is lost.
    pub fn offer(&self, read: BlockedSend) {
        if let Ok(mut pending) = self.pending.try_lock() {
            push(&mut pending, read);
        }
    }

    /// Called by the pump to take everything observed since last time.
    pub fn drain(&self) -> Vec<BlockedSend> {
        let Ok(mut pending) = self.pending.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *pending)
    }
}

/// Rolling estimate of the session's delivered rate.
#[derive(Debug, Default)]
pub struct GoodputEstimator {
    ewma_bps: Option<f64>,
    last_sample_at: Option<Instant>,
    /// What the last accepted window read by itself, bits a second.
    last_window_bps: u32,
    /// Windows that qualified. Reported in the heartbeat so a field
    /// reader can tell "no confidence because the link is unbound" from
    /// "no confidence because nothing is wired up".
    accepted: u64,
    /// Non-empty windows whose blocked time was too thin to count. An
    /// unbound link now shows `(0, 0)` — nothing blocked, nothing to
    /// reject (the v1 signature was `(0, N)`).
    rejected: u64,
    /// #5466 — a slow path's estimate does not grow old ([`SlowPath`]).
    held: bool,
}

/// #5466 — whether a direct path is SLOW, or stood still once. A fast path that
/// stands still for 300 ms in a scroll is read as slow too, one window of it, and
/// the estimate then stands for a minute. A slow path reads so again and again:
/// so its floor is relieved from the second window on, of two within a minute, that
/// read under it by itself, while the estimate is under it too.
///
/// What is sent on a slow path stays under what it carries, so nothing waits and
/// nothing is read: its reading would die in the middle of the work, or in a pause
/// after it, and the next scroll flood the path. So it does not die there. Once it
/// is old it is TRIED ([`Self::unread`]): a path that got faster is found out, and
/// one that did not has 150 ms at the rate that was read in its queue.
#[derive(Debug, Default)]
pub struct SlowPath {
    /// The window looked at last.
    seen: Option<Instant>,
    /// The last that read under the floor.
    once: Option<Instant>,
    slow: bool,
    /// How many windows in a row tried it.
    tries: usize,
}

impl SlowPath {
    /// What the target may count on after so many tries, times the reading. After
    /// one more nothing is left of that. With a first step of 1.25 a path that did
    /// not get faster shows it one window later, and is two thirds over by then.
    const STEPS: [f64; 5] = [1.0, 1.5, 3.0, 6.0, 12.0];

    /// At each tick. `floor_bps` is the picture's floor.
    pub fn is_slow(
        &mut self,
        goodput: &mut GoodputEstimator,
        floor_bps: u32,
        now: Instant,
    ) -> bool {
        let (Some(at), Some(bps)) = (goodput.sampled_at(), goodput.estimate_bps(now)) else {
            *self = Self::default();
            return false;
        };
        let low = |bps| under(bps) < floor_bps;
        if self.seen != Some(at) {
            self.seen = Some(at);
            if low(goodput.last_window_bps) {
                let lately = |once| at.saturating_duration_since(once) <= CONFIDENCE_TTL;
                self.slow |= self.once.replace(at).is_some_and(lately);
            }
        }
        self.slow &= low(self.hoped(bps));
        goodput.held = self.slow || self.tries > 0;
        self.slow
    }

    /// The rate the target may count on, where `bps` was read.
    pub fn hoped(&self, bps: u32) -> u32 {
        (f64::from(bps) * Self::STEPS[self.tries]) as u32
    }

    /// At the end of a window that read the path. One that ends a try is the second:
    /// the path was slow before it.
    pub fn read(&mut self, at: Instant) {
        if self.tries > 0 {
            (self.tries, self.once) = (0, Some(at));
        }
    }

    /// At the end of one in which nothing waited for it, though it sent half of what
    /// it may: the path carries that, and perhaps more than it read. A reading more
    /// than a minute old is hoped to be too low, by more with each such window.
    pub fn unread(&mut self, path: &mut GoodputEstimator, now: Instant) {
        let old = |at| now.saturating_duration_since(at) > CONFIDENCE_TTL;
        if self.tries == 0 && !(self.slow && path.last_sample_at.is_some_and(old)) {
            return;
        }
        self.tries += 1;
        if self.tries == Self::STEPS.len() {
            path.forget();
            *self = Self::default();
        }
    }
}

impl GoodputEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one window's samples, byte-weighted. Returns whether the
    /// window qualified. An EMPTY window is not evidence of anything and
    /// counts as neither accepted nor rejected.
    pub fn observe_window(&mut self, samples: &[BlockedSend], now: Instant) -> bool {
        if samples.is_empty() {
            return false;
        }
        let bytes: u64 = samples.iter().map(|s| s.bytes).sum();
        let elapsed: Duration = samples.iter().map(|s| s.elapsed).sum();
        if elapsed < MIN_WINDOW_BLOCKED || bytes == 0 {
            self.rejected += 1;
            return false;
        }
        let secs = elapsed.as_secs_f64();
        if secs <= 0.0 {
            self.rejected += 1;
            return false;
        }
        let sample = (bytes as f64 * 8.0) / secs;
        self.ewma_bps = Some(match self.ewma_bps {
            // First qualifying window: adopt it outright. Seeding from a
            // nominal guess would bias every later reading toward a
            // number we are specifically trying to stop trusting.
            None => sample,
            Some(prev) => {
                let alpha = if sample < prev { ALPHA_DOWN } else { ALPHA_UP };
                prev + alpha * (sample - prev)
            }
        });
        self.last_sample_at = Some(now);
        self.last_window_bps = sample as u32;
        self.accepted += 1;
        true
    }

    /// The current estimate, or `None` when there is no confidence —
    /// either nothing has qualified yet, or the last window aged out.
    /// Callers treat `None` as "fall back to the nominal band".
    pub fn estimate_bps(&self, now: Instant) -> Option<u32> {
        let last = self.last_sample_at?;
        if !self.held && now.duration_since(last) > CONFIDENCE_TTL {
            return None;
        }
        let bps = self.ewma_bps?;
        // Saturating rather than wrapping: an absurd sample should read
        // as "very fast", never as "almost nothing".
        Some(bps.clamp(0.0, u32::MAX as f64) as u32)
    }

    /// FR-79 V5b — the path delivered at least twice this estimate after it was
    /// taken, so it is wrong. Dropped outright, because the EWMA's slow way up
    /// would carry the wrong number into the next reading: a 3 Mbps window
    /// folded over 224 kbps reads 501 kbps, which nothing measured. The next
    /// qualifying window is adopted as if it were the first. The counters stay;
    /// they count windows.
    pub fn forget(&mut self) {
        self.ewma_bps = None;
        self.last_sample_at = None;
    }

    pub fn accepted(&self) -> u64 {
        self.accepted
    }

    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// FR-148 P0 — when the last qualifying window was folded: the age of the
    /// freshest evidence in [`Self::estimate_bps`]. Read by the `path model`
    /// line only.
    pub fn sampled_at(&self) -> Option<Instant> {
        self.last_sample_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(bytes: u64, ms: u64) -> BlockedSend {
        BlockedSend {
            bytes,
            elapsed: Duration::from_millis(ms),
            keyframe: false,
            path: None,
        }
    }

    /// #5466 — one low window is a stall and not yet a slow path; the second is,
    /// until the estimate is over the floor again, however old it is.
    #[test]
    fn a_path_is_slow_from_the_second_low_window_on() {
        const FLOOR: u32 = 1_500_000;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Each (ms, kbit/s) is one window of 100 ms; what is said after each.
        let run = |windows: &[(u64, u64)]| {
            let (mut e, mut s) = (GoodputEstimator::new(), SlowPath::default());
            assert!(!s.is_slow(&mut e, FLOOR, t0), "no reading");
            let told = windows.iter().map(|&(ms, kbps)| {
                assert!(e.observe_window(&[sample(kbps * 100 / 8, 100)], at(ms)));
                let told = s.is_slow(&mut e, FLOOR, at(ms));
                assert_eq!(
                    s.is_slow(&mut e, FLOOR, at(ms + 5)),
                    told,
                    "no window between"
                );
                told
            });
            let told: Vec<bool> = told.collect();
            (told, e, s)
        };
        assert_eq!(run(&[(0, 400), (1_000, 400)]).0, [false, true]);
        // Over the floor by itself, though the estimate is not yet.
        let after = [(0, 400), (1_000, 1_900), (2_000, 400)];
        assert_eq!(run(&after).0, [false, false, true]);
        // Two stalls more than a minute apart are two stalls, whatever is read between.
        assert_eq!(run(&[(0, 400), (61_000, 400)]).0, [false, false]);
        let apart = [(0, 400), (30_000, 40_000), (59_000, 40_000), (61_000, 400)];
        assert!(!run(&apart).0.contains(&true));
        // One reading grows old, and a slow path's does not.
        let (_, mut e, mut s) = run(&[(0, 400)]);
        assert!(!s.is_slow(&mut e, FLOOR, at(60_001)));
        assert_eq!(e.estimate_bps(at(60_001)), None);
        let (_, mut e, mut s) = run(&[(0, 400), (1_000, 400)]);
        assert!(s.is_slow(&mut e, FLOOR, at(600_000)));
        assert_eq!(e.estimate_bps(at(600_000)), Some(400_000));
        let up = [(0, 400), (1_000, 400), (2_000, 40_000)];
        assert_eq!(run(&up).0, [false, true, false]);
    }

    /// #5466 — a slow path's reading that is over a minute old is tried by each window
    /// in which nothing waits, and given up after five.
    #[test]
    fn an_old_reading_of_a_slow_path_is_tried() {
        const FLOOR: u32 = 1_500_000;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let slow = || {
            let (mut e, mut s) = (GoodputEstimator::new(), SlowPath::default());
            for ms in [0, 1_000] {
                assert!(e.observe_window(&[sample(400 * 100 / 8, 100)], at(ms)));
                s.is_slow(&mut e, FLOOR, at(ms));
            }
            (e, s)
        };
        let (mut e, mut s) = slow();
        s.unread(&mut e, at(61_000));
        assert_eq!(s.hoped(400), 400, "a minute old and no more");
        let tried = [600_000, 601_000, 602_000, 603_000, 604_000].map(|ms| {
            s.unread(&mut e, at(ms));
            let slow = s.is_slow(&mut e, FLOOR, at(ms));
            (e.estimate_bps(at(ms)).map(|bps| s.hoped(bps)), slow)
        });
        let hoped = [
            (600_000, true),
            (1_200_000, true),
            (2_400_000, false),
            (4_800_000, false),
        ];
        assert_eq!(tried[..4], hoped.map(|(bps, slow)| (Some(bps), slow)));
        assert_eq!(tried[4], (None, false));
        // The fourth window reads it again: it counts as it was read, and as slow still.
        let (mut e, mut s) = slow();
        for ms in [69_000, 70_000, 71_000] {
            s.unread(&mut e, at(ms));
        }
        assert!(!s.is_slow(&mut e, FLOOR, at(71_000)), "three times that");
        assert!(e.observe_window(&[sample(400 * 100 / 8, 100)], at(72_000)));
        s.read(at(72_000));
        assert!(s.is_slow(&mut e, FLOOR, at(72_000)));
        assert_eq!(s.hoped(400_000), 400_000);
    }

    /// #5466 — what a file got meanwhile the path carried too, and the video did not.
    #[test]
    fn other_channels_bytes_are_the_path_s_and_not_the_video_s() {
        let t0 = Instant::now();
        let sent = BlockedSend {
            path: Some(75_000),
            ..sample(10_000, 200)
        };
        assert_eq!(sample(10_000, 200).whole(), None, "nobody said");
        for (read, bps) in [(sent, 400_000), (sent.whole().unwrap(), 3_000_000)] {
            let mut e = GoodputEstimator::new();
            assert!(e.observe_window(&[read], t0));
            assert_eq!(e.estimate_bps(t0), Some(bps));
        }
    }

    /// FR-79 V5b — a forgotten estimate is gone, and the next window starts over
    /// instead of folding into it. The counters keep counting windows.
    #[test]
    fn a_forgotten_estimate_does_not_bias_the_next_one() {
        let now = Instant::now();
        let mut e = GoodputEstimator::new();
        assert!(e.observe_window(&[sample(2_854, 102)], now));
        assert_eq!(e.accepted(), 1);
        e.forget();
        assert_eq!(e.estimate_bps(now), None);
        assert_eq!(e.accepted(), 1);
        assert!(e.observe_window(&[sample(37_500, 100)], now));
        assert_eq!(e.estimate_bps(now), Some(3_000_000), "adopted outright");
        assert_eq!(e.accepted(), 2);
    }

    /// FR-119 P2b-13 — the flag reaches the window as recorded.
    #[test]
    fn a_keyframe_send_is_recorded_as_one() {
        let sink = GoodputSink::new();
        sink.record_frame(625_000, Duration::from_millis(72), true);
        sink.record(30_000, Duration::from_millis(24));
        let drained = sink.drain();
        assert_eq!(drained.len(), 2);
        assert!(drained[0].keyframe);
        assert!(!drained[1].keyframe);
    }

    /// The whole design rests on this: a frame that serialised instantly
    /// is buffer headroom, not capacity, and must not reach the window
    /// at all. Not down-weighted — discarded, at the source.
    #[test]
    fn a_fast_send_is_discarded_at_the_source() {
        let sink = GoodputSink::new();
        // 250 KB in 1 ms computes to 2 Gbps. Believing it once would
        // poison the EWMA for minutes.
        sink.record(250_000, Duration::from_millis(1));
        sink.record(0, Duration::from_millis(50));
        assert!(sink.drain().is_empty());
        // A genuinely blocked send is kept.
        sink.record(30_000, Duration::from_millis(24));
        assert_eq!(sink.drain().len(), 1);
    }

    /// A congested drag second: ~40 frames of ~30 KB each taking ~24 ms
    /// to serialise = a clean ~10 Mbps measurement.
    #[test]
    fn a_congested_window_measures_the_drain_rate() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        let window: Vec<BlockedSend> = (0..40).map(|_| sample(30_000, 24)).collect();
        assert!(est.observe_window(&window, t0));
        let got = est.estimate_bps(t0).unwrap();
        assert_eq!(got, 10_000_000, "40×30KB over 40×24ms = 10 Mbps");
        assert_eq!(est.accepted(), 1);
    }

    /// A window with too little blocked time is rejected — one lone
    /// borderline frame is not a window's worth of evidence.
    #[test]
    fn a_thin_window_is_rejected_not_believed() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        assert!(!est.observe_window(&[sample(30_000, 24)], t0));
        assert_eq!(est.estimate_bps(t0), None);
        assert_eq!(est.rejected(), 1);
        assert_eq!(est.accepted(), 0);
    }

    /// An EMPTY window (idle link) is neither accepted nor rejected —
    /// the unbound-link heartbeat signature is now `(0, 0)`.
    #[test]
    fn an_empty_window_counts_as_nothing() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        assert!(!est.observe_window(&[], t0));
        assert_eq!((est.accepted(), est.rejected()), (0, 0));
        assert_eq!(est.estimate_bps(t0), None);
    }

    /// Down fast: a VPN throttling mid-session is worth believing at
    /// once. One window must move the estimate most of the way.
    #[test]
    fn the_estimate_falls_fast() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        est.observe_window(&[sample(250_000, 1000)], t0); // 2 Mbps
        est.observe_window(&[sample(125_000, 1000)], t0); // 1 Mbps
        let got = est.estimate_bps(t0).unwrap();
        assert_eq!(got, 1_500_000, "ALPHA_DOWN=0.5 halves the gap in one step");
    }

    /// Up slow: one lucky burst is not proof the pipe grew.
    #[test]
    fn the_estimate_rises_slowly() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        est.observe_window(&[sample(125_000, 1000)], t0); // 1 Mbps
        est.observe_window(&[sample(250_000, 1000)], t0); // 2 Mbps
        let got = est.estimate_bps(t0).unwrap();
        assert_eq!(got, 1_100_000, "ALPHA_UP=0.1 moves a tenth of the gap");
        assert!(
            got < 1_500_000,
            "rising must be slower than falling, or a burst sets the ceiling"
        );
    }

    /// A stale estimate is worse than none: conditions change, and a
    /// number that outlives its evidence would pin the session to a pipe
    /// that no longer exists.
    #[test]
    fn confidence_expires_without_fresh_windows() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        est.observe_window(&[sample(250_000, 1000)], t0);
        assert!(
            est.estimate_bps(t0 + CONFIDENCE_TTL).is_some(),
            "still fresh at the boundary"
        );
        assert_eq!(
            est.estimate_bps(t0 + CONFIDENCE_TTL + Duration::from_secs(1)),
            None,
            "past the TTL it must read as no-confidence, not as the old value"
        );
    }

    /// ...and comes back when evidence does.
    #[test]
    fn a_fresh_window_restores_confidence() {
        let mut est = GoodputEstimator::new();
        let t0 = Instant::now();
        est.observe_window(&[sample(250_000, 1000)], t0);
        let stale = t0 + CONFIDENCE_TTL + Duration::from_secs(1);
        assert_eq!(est.estimate_bps(stale), None);
        est.observe_window(&[sample(250_000, 1000)], stale);
        assert_eq!(est.estimate_bps(stale), Some(2_000_000));
    }

    /// Stage 1's derivation: 85 % of the measurement, floored at 1 Mbps
    /// so a pathological low can't brick video outright.
    #[test]
    fn derived_ceiling_is_85_pct_with_a_floor() {
        assert_eq!(derived_ceiling_bps(10_000_000), 8_500_000);
        assert_eq!(derived_ceiling_bps(2_000_000), 1_700_000);
        assert_eq!(derived_ceiling_bps(300_000), 1_000_000, "floored at 1M");
    }

    /// FR-59 P1 — the floor descends ONLY on evidence, and never past the
    /// hard minimum. The three cases that matter: a pipe wider than the
    /// nominal floor leaves it alone (no behaviour change on a healthy
    /// relay), a slow pipe lowers it to 85 % of the measurement, and a
    /// pathological pipe stops at the hard minimum instead of reaching 0.
    #[test]
    fn measured_floor_descends_only_on_evidence() {
        const NOMINAL: u32 = 1_500_000;
        const HARD: u32 = 200_000;
        // A healthy relay: measurement is above the floor ⇒ untouched.
        assert_eq!(measured_floor_bps(9_000_000, NOMINAL, HARD), NOMINAL);
        // Exactly at the boundary (85 % of 1.765 M ≈ the floor) ⇒ untouched.
        assert_eq!(measured_floor_bps(1_800_000, NOMINAL, HARD), NOMINAL);
        // The field case: 395 kbps measured ⇒ 335,853, well under the floor.
        assert_eq!(measured_floor_bps(395_122, NOMINAL, HARD), 335_853);
        // The worst field window: 64,850 ⇒ 55,122, clamped up to the hard min.
        assert_eq!(measured_floor_bps(64_850, NOMINAL, HARD), HARD);
        // A zero measurement can never drive the floor to zero.
        assert_eq!(measured_floor_bps(0, NOMINAL, HARD), HARD);
        // A hard minimum above the nominal floor can never RAISE it — the
        // relief is one-directional by construction.
        assert_eq!(measured_floor_bps(100_000, NOMINAL, 9_000_000), NOMINAL);
    }

    #[test]
    fn sink_round_trips_and_drains_once() {
        let sink = GoodputSink::new();
        sink.record(30_000, Duration::from_millis(20));
        sink.record(40_000, Duration::from_millis(30));
        let drained = sink.drain();
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0], sample(30_000, 20));
        assert!(sink.drain().is_empty(), "drain must consume");
    }

    /// If the folding side ever stops draining, the sink must not grow
    /// without bound — and it should keep the RECENT samples, since the
    /// estimator only cares about those.
    #[test]
    fn sink_is_bounded_and_drops_the_oldest() {
        let sink = GoodputSink::new();
        for i in 0..(MAX_PENDING as u64 + 10) {
            sink.record(10_000 + i, Duration::from_millis(20));
        }
        let drained = sink.drain();
        assert_eq!(drained.len(), MAX_PENDING);
        assert_eq!(drained[0].bytes, 10_010, "oldest dropped");
        assert_eq!(
            drained[MAX_PENDING - 1].bytes,
            10_000 + MAX_PENDING as u64 + 9
        );
    }

    /// The sink is shared across tasks; a clone must be the same sink,
    /// not a fresh one (a copy would silently swallow every sample).
    #[test]
    fn a_cloned_sink_shares_storage() {
        let sink = GoodputSink::new();
        let writer = sink.clone();
        writer.record(30_000, Duration::from_millis(20));
        assert_eq!(sink.drain().len(), 1);
    }
}
