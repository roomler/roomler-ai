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
//! settle key frame for a while, [`HOLD_FIRST`] and longer each time it proves
//! slow again; one that shows a key frame fits lets it go again. A key frame is
//! timed whatever it weighs, and a light one can only say that it was slow.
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
/// Then the next settle key frame goes, and is timed itself. The first word may
/// be one stall's, or a session's opening on a window still small, so it is
/// short. Each one that proves the path slow again after it speaks twice as
/// long, up to [`HOLD_MOST`], and a load that shows a key frame fits starts
/// over: a path that stays thin costs a few held pictures in its first minutes,
/// then one in five.
pub const HOLD_FIRST: Duration = Duration::from_secs(20);
pub const HOLD_MOST: Duration = Duration::from_secs(300);

/// A key frame's weight is the largest of this many, so a lock screen's small
/// one does not pass for the desktop's.
const KEYS: usize = 4;

/// What the pumps' send tasks hand SCTP at a time (`peer.rs`), bytes.
const CHUNK: u64 = 16 * 1024;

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
    /// The latest acknowledgement delay, and the least since the delivery
    /// sampler's last take, as the gauges keep them.
    pub latest: Option<Duration>,
    pub least: Option<Duration>,
    /// What one packet carries, bytes.
    pub packet: u64,
    /// The congestion window, and where slow start ends, bytes.
    pub window: u64,
    pub ssthresh: u64,
    /// The rate the limit by loss holds the session to (#5485), bits a second;
    /// 0 while none does.
    pub limit: u64,
}

impl Look {
    /// The acknowledged count that ends all that is there. The receiver may
    /// hold the SACK of a last lone packet for 200 ms
    /// (`media_delivery::DELAYED_ACK_MS`), a wait no picture has.
    fn end(&self) -> u64 {
        (self.acked + self.out).saturating_sub(2 * self.packet)
    }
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
    /// The largest window the association had when it began.
    had: u64,
    /// Whether the pump's last look missed more of it than one chunk.
    missing: bool,
}

impl Load {
    /// How much of the load a look that found bytes up to `there` missed.
    fn missed(&self, there: u64) -> u64 {
        self.until.saturating_sub(there)
    }

    /// Whether it is heavy enough to say how a key frame of `weight` bytes goes.
    fn heavy(&self, weight: u64) -> bool {
        weight > 0 && self.bytes * 2 >= weight
    }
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
    /// How long they are withheld if nothing says otherwise; 0 when they go.
    pub hold: Duration,
}

/// The least acknowledgement delay over the last one to two [`LEAST_OVER`].
#[derive(Debug, Default)]
struct Least {
    since: Option<Instant>,
    lately: Option<Duration>,
    before: Option<Duration>,
}

impl Least {
    fn note(&mut self, now: Instant, d: Duration) {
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
    /// The gauges' delays at the last look.
    seen: [Option<Duration>; 2],
    /// The largest window this association has had.
    peak: u64,
    /// The limit by loss at the last look, bits a second; 0 for none.
    limit: u64,
    /// The last slow load since a fast one, and how long it speaks.
    slow: Option<(Instant, Duration)>,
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
        self.note(now, &look);
        let load = Load {
            at: now,
            len,
            bytes: look.out.max(len),
            until: look.end(),
            had: self.peak,
            missing: false,
        };
        // Bytes the last look missed are missing here too, without this frame:
        // the load is lost, as in `look`. An encoder rebuilt under it hands its
        // key frame right behind, and that one's bytes would pass for them.
        let before = load.until.saturating_sub(len);
        if self
            .timed
            .is_some_and(|t| t.missing && t.missed(before) > CHUNK)
        {
            self.timed = None;
        }
        self.last = Some(load);
        // One load at a time: a frame handed behind a heavy one is timed with
        // what is left of it.
        if self.timed.is_none() && load.heavy(self.weight()) {
            self.timed = Some(load);
        }
    }

    /// The frame just handed is a key frame: its weight counts, and it is timed
    /// whatever it weighs beside the last ones. An opener of 600 KB is no reason
    /// to let ones of 200 KB go unjudged behind it.
    pub fn key(&mut self) {
        let Some(load) = self.last else { return };
        self.keys.push_back(load.len);
        if self.keys.len() > KEYS {
            self.keys.pop_front();
        }
        self.timed.get_or_insert(load);
    }

    /// What every look says besides the load. The gauges keep a delay until the
    /// next one, and the least until the sampler takes it, so one seen before
    /// says nothing new. After a change of pair it is the other pair's.
    fn note(&mut self, now: Instant, look: &Look) {
        self.peak = self.peak.max(look.window);
        self.limit = look.limit;
        let delays = [look.latest, look.least];
        for (delay, seen) in delays.into_iter().zip(self.seen) {
            if let Some(d) = delay
                && delay != seen
            {
                self.least.note(now, d);
            }
        }
        self.seen = delays;
    }

    /// The pump's look at each pass: how the timed load stands. `Some` when
    /// the verdict turned.
    pub fn look(&mut self, now: Instant, look: Look) -> Option<Turned> {
        self.note(now, &look);
        let load = self.timed.as_mut()?;
        // The send task starts on a frame as it is queued, so at the hand-off a
        // chunk SCTP has taken and the send task has not let go of is counted
        // twice. The load ends where the bytes that are there end.
        let missed = load.missed(look.end());
        if missed <= CHUNK {
            load.until -= missed;
        }
        let missed_before = std::mem::replace(&mut load.missing, missed > CHUNK);
        let load = *load;
        // One delay is the path's own. Each doubling in slow start, a whole one
        // or not, took one more, and only once: the window stays open. So a
        // window the association had before is no growth. It comes back after
        // each loss, by itself or as a cut taken back, and a key frame waits for
        // it each time. Nor is what grows past slow start's end, by a packet a
        // round trip. Before a first delay there is nothing to judge by.
        let least = self.least.get()?;
        let grown = look.window.min(look.ssthresh).div_ceil(load.had.max(1));
        let doubled = grown.next_power_of_two().ilog2();
        let took = now
            .saturating_duration_since(load.at)
            .saturating_sub(least * (1 + doubled));
        let weight = self.weight();
        let withheld = self.held(now);
        if look.acked >= load.until {
            self.timed = None;
            // Not a light one: a tiny key frame's end, two packets short of it,
            // is there at once, and no time at all scales up to none.
            if load.heavy(weight) && scaled(took, weight, load.bytes) <= NOTICED {
                self.slow = None;
            }
        } else if load.missing {
            // Two looks in a row missed more than that: it never arrived, since
            // the send task dropped the frame (an encoder rebuilt under it), and
            // says nothing. One look alone misses bytes that are there: SCTP
            // takes a burst off its pending count chunk by chunk, and adds it to
            // the count in flight when the last one has gone.
            if missed_before {
                self.timed = None;
            }
        } else if scaled(took, weight.min(load.bytes), load.bytes) > NOTICED {
            // Still not there: slow, whatever it comes to. A load lighter than
            // a key frame is not scaled up, so it takes the whole time itself.
            self.timed = None;
            let hold = match self.slow {
                None => HOLD_FIRST,
                Some((_, hold)) if withheld => hold,
                Some((_, hold)) => HOLD_MOST.min(hold * 2),
            };
            self.slow = Some((now, hold));
        }
        (self.held(now) != withheld).then_some(Turned {
            withheld: !withheld,
            load_bytes: load.bytes,
            took,
            key_bytes: weight,
            hold: self.slow.map_or(Duration::ZERO, |(_, hold)| hold),
        })
    }

    /// Whether the last slow load still speaks.
    fn held(&self, now: Instant) -> bool {
        self.slow
            .is_some_and(|(at, hold)| now.saturating_duration_since(at) < hold)
    }

    /// Whether the path does not carry a key frame unnoticed: as far as its
    /// loads have said, or by the rate it is limited to (#5485), which says so
    /// before one goes. Once that limit goes, only the loads speak.
    pub fn withholds(&self, now: Instant) -> bool {
        self.held(now)
            || self.limit > 0
                && u128::from(self.weight()) * 8_000 > u128::from(self.limit) * NOTICED.as_millis()
    }

    /// Another pair carries the session: what was timed on the old one says
    /// nothing. What a key frame weighs stays, and so do the association's
    /// window and the delays seen already, which are the old pair's.
    pub fn moved(&mut self) {
        *self = Self {
            keys: std::mem::take(&mut self.keys),
            seen: self.seen,
            peak: self.peak,
            ..Self::default()
        };
    }

    /// Another association carries it: only the weight stays.
    pub fn restarted(&mut self) {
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
                self.fit.restarted();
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

    /// Not one snapshot. Bytes acknowledged between the first read and the last
    /// are missed, so a load can end a SACK early. A chunk SCTP has taken and
    /// the send task has not let go of yet is counted twice, which
    /// [`SettleFit::look`] corrects at the next one.
    ///
    /// The pump's count is below 0 while the send task has released a frame the
    /// pump has not counted yet, as on the encode stage, so the sum wraps with
    /// it. What is left below 0 is a frame that has arrived too: nothing out.
    fn read(&self) -> Option<Look> {
        let (clock, gauges) = (self.clock.as_ref()?, self.gauges.as_ref()?);
        let acked = clock.read().acked_bytes;
        let unsent = self.pump.now();
        let g = gauges.peek();
        let out = unsent.wrapping_add(g.pending_bytes + g.inflight_bytes);
        Some(Look {
            acked,
            out: out.cast_signed().max(0).cast_unsigned(),
            latest: g.ack_delay,
            least: g.ack_delay_min,
            packet: u64::from(g.max_payload),
            window: u64::from(g.cwnd),
            ssthresh: u64::from(g.ssthresh),
            limit: g.limit.map_or(0, |l| l.bps),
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
