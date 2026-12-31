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

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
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
    way: Arc<Way>,
}

/// #5466 — what the gate saw of the way: the bytes acknowledged while something was on
/// it, of every channel, and in how long, since the governor asked last; and what the
/// last acknowledgement took.
#[derive(Default)]
struct Way {
    bytes: AtomicU64,
    us: AtomicU64,
    delay_ms: AtomicU64,
    /// What the sent key frames had, bytes, since the governor asked last.
    keys: AtomicU64,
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
        if keyframe {
            self.way.keys.fetch_add(bytes, Relaxed);
        }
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

    /// #5466 — `bytes` were acknowledged in `took`.
    pub fn note_acked(&self, bytes: u64, took: Duration) {
        self.way.bytes.fetch_add(bytes, Relaxed);
        self.way.us.fetch_add(took.as_micros() as u64, Relaxed);
    }

    /// #5466 — the bytes of the key frames sent since the last take, blocked or not.
    pub fn take_key_bytes(&self) -> u64 {
        self.way.keys.swap(0, Relaxed)
    }

    /// #5466 — whether something read behind a shut gate waits for its window.
    pub fn holds_shut(&self) -> bool {
        let pending = self.pending.lock();
        pending.is_ok_and(|p| p.iter().any(|s| s.bytes == 0))
    }

    pub fn note_delay_ms(&self, ms: u64) {
        self.way.delay_ms.store(ms, Relaxed);
    }

    pub fn delay_ms(&self) -> u64 {
        self.way.delay_ms.load(Relaxed)
    }

    /// Bits a second since the last take; `None` where that was too short a time.
    pub fn take_acked_bps(&self) -> Option<u32> {
        let bytes = self.way.bytes.swap(0, Relaxed);
        let us = self.way.us.swap(0, Relaxed);
        let long = us >= MIN_WINDOW_BLOCKED.as_micros() as u64;
        long.then(|| (bytes * 8_000_000 / us).min(u32::MAX.into()) as u32)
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
/// is old it is TRIED: the target asks the path for more than was read
/// ([`Self::asks`]), until the far end has acknowledged more, which is the reading
/// then ([`Self::shown`]), or until a queue stands on the way.
#[derive(Debug, Default)]
pub struct SlowPath {
    /// The window looked at last.
    seen: Option<Instant>,
    /// The last that read under the floor.
    once: Option<Instant>,
    slow: bool,
    /// The least an acknowledgement took since the reading is tried, ms.
    least_ms: Option<u64>,
    /// A try showed more than the floor asks.
    over: bool,
}

impl SlowPath {
    /// How old a reading is tried. A try that fails costs two seconds in which a change
    /// is some 300 ms late, and a path that got faster is as soft until the next one.
    const OLD: Duration = Duration::from_secs(15);
    /// What the target counts on then, times the reading: 0.85 of it is the target.
    const ASKED: f64 = 1.5;
    /// What has to be acknowledged, times the reading, to show that there is more.
    const SHOWN: f64 = 1.1;
    /// The queue on the way that ends a try, ms.
    const LATE_MS: u64 = 150;

    fn tries(&self, path: &GoodputEstimator, now: Instant) -> bool {
        let old = |at| now.saturating_duration_since(at) > Self::OLD;
        self.slow && path.last_sample_at.is_some_and(old)
    }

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
        if self.tries(goodput, now) && !low(bps) {
            // How much more nobody has read.
            goodput.forget();
            *self = Self {
                over: true,
                ..Self::default()
            };
            return false;
        }
        self.slow &= low(bps);
        goodput.held = self.slow;
        self.slow
    }

    /// Whether a try has just shown that the path is not slow any more.
    pub fn take_over(&mut self) -> bool {
        std::mem::take(&mut self.over)
    }

    /// The rate the target may count on, where the last acknowledgement took
    /// `delay_ms`. The one place that asks a path for more than was read, and takes it
    /// back once a queue stands on the way: a router takes a scroll of two seconds
    /// before a send waits for it. The reading then stands for as long again.
    pub fn asks(
        &mut self,
        path: &mut GoodputEstimator,
        delay_ms: u64,
        now: Instant,
    ) -> Option<u32> {
        let bps = path.estimate_bps(now)?;
        if !self.tries(path, now) {
            self.least_ms = None;
            return Some(bps);
        }
        let least = self.least_ms.map_or(delay_ms, |least| least.min(delay_ms));
        self.least_ms = Some(least);
        if delay_ms >= least + Self::LATE_MS {
            path.last_sample_at = Some(now);
            return Some(bps);
        }
        Some((f64::from(bps) * Self::ASKED) as u32)
    }

    /// At the end of a window that read nothing, in which the far end acknowledged
    /// `bps` for as long as anything was on its way. The one place that takes a proof:
    /// a send that did not wait is none.
    pub fn shown(&mut self, path: &mut GoodputEstimator, bps: u32, now: Instant) {
        let more = |read| f64::from(bps) >= read * Self::SHOWN;
        if self.tries(path, now) && path.ewma_bps.is_some_and(more) {
            path.ewma_bps = Some(bps.into());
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

/// #5466 — what a relay carries, read behind a gate that holds what waits
/// (`crate::media_queue`), where hardly a send blocks: the highest of the last
/// [`Self::WINDOWS`] windows in which the far end acknowledged data while the gate
/// was shut.
///
/// ⚠️ The highest, and not [`GoodputEstimator`]'s average. What was acknowledged is
/// not more than the path carried, but in the window in which a path that stood still
/// lets go of all at once, and often less: SCTP's window is still growing after a
/// pause, or a loss has halved it. An average of such windows stands at two
/// thirds of the path, and the pair memory then took relays of 1.2 to 1.4 Mbit/s for
/// slow links, which open with fewer pictures (`rate_profile::slow_link_profile`).
#[derive(Debug, Default)]
pub struct HeldGoodput {
    /// When each window was read, and its rate.
    windows: VecDeque<(Instant, u32)>,
}

impl HeldGoodput {
    const WINDOWS: usize = 5;

    pub fn observe_window(&mut self, samples: &[BlockedSend], now: Instant) {
        let bytes: u64 = samples.iter().map(|s| s.bytes).sum();
        let took: Duration = samples.iter().map(|s| s.elapsed).sum();
        if took < MIN_WINDOW_BLOCKED || bytes == 0 {
            return;
        }
        self.windows
            .retain(|w| now.duration_since(w.0) <= CONFIDENCE_TTL);
        if self.windows.len() == Self::WINDOWS {
            self.windows.pop_front();
        }
        let bps = bytes as f64 * 8.0 / took.as_secs_f64();
        self.windows.push_back((now, bps as u32));
    }

    /// `None` once the last window is [`CONFIDENCE_TTL`] old, as a blocked send's.
    pub fn estimate_bps(&self, now: Instant) -> Option<u32> {
        let live = now.duration_since(self.sampled_at()?) <= CONFIDENCE_TTL;
        self.windows.iter().map(|w| w.1).max().filter(|_| live)
    }

    pub fn sampled_at(&self) -> Option<Instant> {
        self.windows.back().map(|w| w.0)
    }

    /// Whether it has read since the last [`Self::forget`], however long ago: the last
    /// windows stay.
    pub fn has_read(&self) -> bool {
        !self.windows.is_empty()
    }

    /// [`Self::estimate_bps`] at its last window, however long ago that was.
    pub fn last_bps(&self) -> Option<u32> {
        self.estimate_bps(self.sampled_at()?)
    }

    pub fn forget(&mut self) {
        self.windows.clear();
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

    /// #5466 — a relay carries the highest of the last five windows that read, for a
    /// minute from the last: a low one after a pause or a loss does not take it down,
    /// and five do.
    #[test]
    fn a_held_relay_carries_the_highest_of_its_last_windows() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut h = HeldGoodput::default();
        assert_eq!(h.estimate_bps(t0), None);
        let mut read = |s: u64, kbps: u64| {
            h.observe_window(&[sample(kbps * 100 / 8, 100)], at(s));
            h.estimate_bps(at(s)).map(|bps| bps / 1_000)
        };
        assert_eq!(read(0, 400), Some(400));
        assert_eq!(read(2, 1_500), Some(1_500));
        for s in [4, 6, 8, 10] {
            assert_eq!(read(s, 700), Some(1_500), "{s}");
        }
        assert_eq!(read(12, 700), Some(700), "the relay fell");
        // Too short a span, or nothing acknowledged, is no window.
        h.observe_window(&[sample(90_000, 59)], at(14));
        h.observe_window(&[sample(0, 500)], at(14));
        assert_eq!(h.sampled_at(), Some(at(12)));
        // A minute from the last window, and one from before that minute is out.
        assert_eq!(h.estimate_bps(at(72)), Some(700_000));
        assert_eq!(h.estimate_bps(at(73)), None);
        h.observe_window(&[sample(5_000, 100)], at(73));
        assert_eq!(h.estimate_bps(at(73)), Some(400_000));
        h.forget();
        assert_eq!((h.estimate_bps(at(73)), h.sampled_at()), (None, None));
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

    /// #5466 — a slow path's reading that is old is tried: the target asks for more,
    /// until a queue stands on the way, or until more was acknowledged than was read.
    /// That is the reading then, and over the floor there is none any more.
    #[test]
    fn an_old_reading_of_a_slow_path_is_tried() {
        const FLOOR: u32 = 1_500_000;
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let (mut e, mut s) = (GoodputEstimator::new(), SlowPath::default());
        for n in [0, 1] {
            assert!(e.observe_window(&[sample(400 * 100 / 8, 100)], at(n)));
            s.is_slow(&mut e, FLOOR, at(n));
        }
        // Each second: what an acknowledgement takes, ms, and how much came of them,
        // kbit/s; then what was read, and what the target counts on.
        for (n, delay, acked, read, asked) in [
            (16, 20, 900, 400, 400),
            (600, 300, 430, 400, 600),
            (601, 40, 340, 400, 600),
            (602, 189, 439, 400, 600),
            (603, 190, 900, 400, 400),
            (618, 20, 900, 400, 400),
            (619, 20, 500, 500, 600),
            (620, 20, 740, 740, 750),
        ] {
            assert!(s.is_slow(&mut e, FLOOR, at(n)), "at {n}");
            let asks = s.asks(&mut e, delay, at(n));
            s.shown(&mut e, acked * 1_000, at(n));
            let told = (e.estimate_bps(at(n)), asks);
            assert_eq!(told, (Some(read * 1_000), Some(asked * 1_000)), "at {n}");
        }
        assert!(!s.take_over());
        s.shown(&mut e, 1_800_000, at(621));
        assert!(!s.is_slow(&mut e, FLOOR, at(621)));
        assert_eq!(e.estimate_bps(at(621)), None);
        assert!(s.take_over() && !s.take_over());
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
