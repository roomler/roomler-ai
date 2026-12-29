// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5465 (FR-148) — whether the path carries the settle key frame in a time
//! nobody notices.
//!
//! When a motion burst ends, a data-channel pump asks its encoder for a key
//! frame (`encode::rate_profile::SettleKeyframeGate`), so that a settled
//! screen lands whole and sharp. It weighs 300 to 700 KB. On a path of a few
//! Mbit/s nothing else gets through until it has, and what a person types
//! after a scroll waits about a second. FR-10 withholds it on a relay; a
//! direct path can be as thin, so here the path's own deliveries decide.
//!
//! [`SettleFit`] is the rule: pure, every time passed in. It times one load
//! at a time, from the moment a frame is handed to the send task until the
//! viewer has acknowledged it and all that was ahead of it, by SCTP's own
//! count, over the path's own delay: what a letter typed right behind the
//! frame waits. A load at least half as heavy as a key frame says something
//! about the next one. One that took longer than [`NOTICED`] withholds the
//! settle key frame for [`HOLD`]; one that shows a key frame fits lets it go
//! again.
//!
//! The time from hand-off to acknowledged is one number for every kind of
//! thin path: one whose losses keep SCTP's window small, one with a standing
//! queue, and one whose rate the pump already meets, where the send task's own
//! wait reads zero because SCTP takes 128 KiB in before it pushes back.
//!
//! [`SettleWatch`] feeds it from the association. The delivery sampler owns
//! it (`media_delivery::DeliverySampler::for_paths`) and answers the pumps'
//! one question (`holds_settle`). Off, with `rc_media_legacy=settle_fit` or
//! `ROOMLERD_PATH_MODEL=off`, there is no watch, and every settle key frame on
//! a direct path goes, as before.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use webrtc::sctp::association::delivery::DeliveryClock;
use webrtc::sctp::association::gauges::GaugeReader;

use crate::media_inflight::{PumpBytes, PumpCount};

/// The longest a key frame may hold the picture unnoticed, over the path's
/// own delay: the bound the direct path's gate puts on a frame's wait
/// (`encode::rate_profile::direct_queue_ms`).
pub const NOTICED: Duration = Duration::from_millis(150);

/// How long a slow load speaks for the path when no later one says anything.
/// Then the next settle key frame goes, and is timed itself. Without it a
/// path that got better, on a screen that never moves enough to show it,
/// would keep the rule for the rest of the session. A wrong guess costs one
/// held picture in this long.
pub const HOLD: Duration = Duration::from_secs(300);

/// A key frame's weight is the largest of this many, so a lock screen's small
/// one does not pass for the desktop's.
const KEYS: usize = 4;

/// The least acknowledgement delay is over the last one to two of these, so a
/// path that got longer (a VPN that reroutes) is not read as slow for good.
const LEAST_OVER: Duration = Duration::from_secs(60);

/// One look at the association.
#[derive(Clone, Copy, Debug, Default)]
pub struct Look {
    /// What the viewer has acknowledged so far, bytes.
    pub acked: u64,
    /// What it has not: the pump's own unsent bytes, SCTP's pending queue and
    /// the bytes in flight.
    pub out: u64,
    /// The least acknowledgement delay lately.
    pub delay: Option<Duration>,
    /// What one packet carries, bytes.
    pub packet: u64,
    /// The congestion window, bytes.
    pub window: u64,
}

/// A frame handed to the send task, with all that was ahead of it.
#[derive(Clone, Copy, Debug)]
struct Load {
    at: Instant,
    /// The frame's own bytes, and with what was ahead of it.
    len: u64,
    bytes: u64,
    /// The acknowledged count that ends it.
    until: u64,
    /// The congestion window it began with.
    window: u64,
}

/// The verdict turned: whether settle key frames are withheld from now on,
/// and the load that said so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Turned {
    pub withheld: bool,
    pub load_bytes: u64,
    pub took: Duration,
    /// What a key frame weighs here.
    pub key_bytes: u64,
}

/// The least acknowledgement delay over the last one to two [`LEAST_OVER`].
#[derive(Debug, Default)]
struct Least {
    since: Option<Instant>,
    lately: Option<Duration>,
    before: Option<Duration>,
}

impl Least {
    fn note(&mut self, now: Instant, delay: Option<Duration>) {
        let Some(d) = delay else { return };
        if self
            .since
            .is_none_or(|s| now.saturating_duration_since(s) >= LEAST_OVER)
        {
            self.since = Some(now);
            self.before = self.lately.take();
        }
        self.lately = Some(self.lately.map_or(d, |l| l.min(d)));
    }

    fn get(&self) -> Option<Duration> {
        [self.lately, self.before].into_iter().flatten().min()
    }
}

/// The rule (module doc).
#[derive(Debug, Default)]
pub struct SettleFit {
    /// The last [`KEYS`] key frames' bytes.
    keys: VecDeque<u64>,
    /// The frame handed last.
    last: Option<Load>,
    /// The load being timed.
    timed: Option<Load>,
    least: Least,
    /// The last slow load since a fast one.
    slow_at: Option<Instant>,
}

impl SettleFit {
    /// What a key frame weighs here; 0 before the first.
    fn weight(&self) -> u64 {
        self.keys.iter().copied().max().unwrap_or(0)
    }

    /// A frame of `len` bytes was handed at `now`; `look` was taken after, so
    /// its bytes are among those out. It is timed if nothing else is and it
    /// is heavy enough to say something.
    pub fn handed(&mut self, now: Instant, len: u64, look: Look) {
        self.least.note(now, look.delay);
        let load = Load {
            at: now,
            len,
            bytes: look.out.max(len),
            // The receiver may hold the SACK of a last lone packet for 200 ms
            // (`media_delivery::DELAYED_ACK_MS`), a wait no picture has.
            until: (look.acked + look.out).saturating_sub(2 * look.packet),
            window: look.window,
        };
        self.last = Some(load);
        self.time(load);
    }

    /// The frame just handed is a key frame: its weight counts, and by it the
    /// frame is heavy enough to be timed.
    pub fn key(&mut self) {
        let Some(load) = self.last else { return };
        self.keys.push_back(load.len);
        if self.keys.len() > KEYS {
            self.keys.pop_front();
        }
        self.time(load);
    }

    /// One load at a time: a frame handed behind a heavy one is timed with
    /// what is left of it.
    fn time(&mut self, load: Load) {
        let weight = self.weight();
        if self.timed.is_none() && weight > 0 && load.bytes * 2 >= weight {
            self.timed = Some(load);
        }
    }

    /// The pump's look at each pass: how the timed load stands. `Some` when
    /// the verdict turned.
    pub fn look(&mut self, now: Instant, look: Look) -> Option<Turned> {
        self.least.note(now, look.delay);
        let load = self.timed?;
        // One delay is the path's own. Each doubling of the window since the
        // load began, a whole one or not, took one more: a session's first
        // key frame waits seven for a window that starts at four packets, on
        // any path, and the next one does not. Before a first delay there is
        // nothing to judge by.
        let least = self.least.get()?;
        let grown = look.window.div_ceil(load.window.max(1));
        let doubled = grown.next_power_of_two().ilog2();
        let took = now
            .saturating_duration_since(load.at)
            .saturating_sub(least * (1 + doubled));
        let weight = self.weight();
        let withheld = self.withholds(now);
        // Nothing out is delivered too: a frame the send task dropped never
        // reaches the count.
        if look.acked >= load.until || look.out == 0 {
            self.timed = None;
            if scaled(took, weight, load.bytes) <= NOTICED {
                self.slow_at = None;
            }
        } else if scaled(took, weight.min(load.bytes), load.bytes) > NOTICED {
            // Still not there: slow, whatever it comes to. A load lighter than
            // a key frame is not scaled up, so it takes the whole time itself.
            self.timed = None;
            self.slow_at = Some(now);
        }
        (self.withholds(now) != withheld).then_some(Turned {
            withheld: !withheld,
            load_bytes: load.bytes,
            took,
            key_bytes: weight,
        })
    }

    /// Whether the path does not carry a key frame unnoticed, as far as its
    /// loads have said.
    pub fn withholds(&self, now: Instant) -> bool {
        self.slow_at
            .is_some_and(|at| now.saturating_duration_since(at) < HOLD)
    }

    /// Another path carries the session: what was timed on the old one says
    /// nothing. What a key frame weighs stays.
    pub fn moved(&mut self) {
        *self = Self {
            keys: std::mem::take(&mut self.keys),
            ..Self::default()
        };
    }
}

/// The time `of` bytes take on a path that took `took` for `bytes`.
fn scaled(took: Duration, of: u64, bytes: u64) -> Duration {
    let us = took.as_micros().saturating_mul(u128::from(of)) / u128::from(bytes.max(1));
    Duration::from_micros(u64::try_from(us).unwrap_or(u64::MAX))
}

/// [`SettleFit`] fed from the pump's association.
#[derive(Debug)]
pub struct SettleWatch {
    fit: SettleFit,
    clock: Option<DeliveryClock>,
    gauges: Option<GaugeReader>,
    pump: Arc<PumpBytes>,
}

impl SettleWatch {
    /// `pump` counts the pump's unsent bytes: the in-flight budget's count
    /// where it runs, else one of its own.
    pub fn new(pump: Arc<PumpBytes>) -> Self {
        Self {
            fit: SettleFit::default(),
            clock: None,
            gauges: None,
            pump,
        }
    }

    /// The send task's handle on the pump's unsent bytes.
    pub fn pump_count(&self) -> PumpCount {
        PumpCount::of(&self.pump)
    }

    /// The pump's pass at `now`, with the association's clock and gauges
    /// asked for as the delivery sampler asks for them. A new clock is a new
    /// association. Never waits, and takes nothing of the gauges.
    pub fn pass(
        &mut self,
        now: Instant,
        clock: impl FnOnce() -> Option<DeliveryClock>,
        gauges: impl FnOnce() -> Option<GaugeReader>,
    ) -> Option<Turned> {
        if let Some(fresh) = clock() {
            if !self.clock.as_ref().is_some_and(|c| c.same(&fresh)) {
                self.fit.moved();
                self.clock = Some(fresh);
                self.gauges = None;
            }
            if self.gauges.is_none() {
                self.gauges = gauges();
            }
        }
        let look = self.read()?;
        self.fit.look(now, look)
    }

    /// The acknowledged count first and the gauges last, so that bytes on
    /// their way between them are counted twice rather than missed.
    fn read(&self) -> Option<Look> {
        let (clock, gauges) = (self.clock.as_ref()?, self.gauges.as_ref()?);
        let acked = clock.read().acked_bytes;
        let unsent = self.pump.now();
        let g = gauges.peek();
        Some(Look {
            acked,
            out: unsent + g.pending_bytes + g.inflight_bytes,
            delay: g.ack_delay_min.or(g.ack_delay),
            packet: u64::from(g.max_payload),
            window: u64::from(g.cwnd),
        })
    }

    /// A frame of `len` bytes was handed to the send task; `count`, unless
    /// the budget counted it already.
    pub fn handed(&mut self, now: Instant, len: u64, count: bool) {
        if count {
            self.pump.take(len);
        }
        match self.read() {
            Some(look) => self.fit.handed(now, len, look),
            None => self.fit.last = None,
        }
    }

    /// The frame just handed is a key frame.
    pub fn key(&mut self) {
        self.fit.key();
    }

    /// Another candidate pair carries the session.
    pub fn moved(&mut self) {
        self.fit.moved();
    }

    pub fn withholds(&self, now: Instant) -> bool {
        self.fit.withholds(now)
    }
}

#[cfg(test)]
mod pump_tests;
#[cfg(test)]
mod tests;
