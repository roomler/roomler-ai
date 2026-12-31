// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5466 — what of a direct session's video waits behind the frame that is
//! leaving, how long that one has waited, and the gate that asks both (the media
//! path `queue_time`).
//!
//! The pump's ledger ends where SCTP takes a frame, and SCTP then holds up to
//! 128 KiB of it: 0.9 s of a path of 1.2 Mbit/s that the ledger does not see. So
//! here a frame waits on until SCTP's queue has sent all that was in it when it
//! took the frame's last byte.
//!
//! The path's rate is read from sends that block, and one blocks only on a full
//! queue. A gate that keeps the queue short so takes its own reading away: a path
//! that falls would be held to its old rate for a minute. So what comes through
//! behind a shut gate is a reading too (`Frames::carried`). Both count what the far
//! end acknowledged, of every channel: what leaves SCTP's queue also fills the
//! window, and what a file sends beside the video the path carries too.
//!
//! The gate never waits for the send task: where the two meet, it keeps its
//! last answer, or loses a reading (FR-167 D28, no lock on the encode path).

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use webrtc::peer_connection::RTCPeerConnection;
use webrtc::sctp::association::{delivery::DeliveryClock, gauges::GaugeReader};

use crate::encode::goodput::{BlockedSend, GoodputSink, MIN_WINDOW_BLOCKED};
use crate::encode::rate_profile::{carried_queue_bytes, direct_gate_trips};

/// Where SCTP's queue stands, in bytes since the association began.
pub trait Queue: Send + Sync {
    /// All that was ever written to it.
    fn written(&self) -> u64;
    /// All of that which has left it.
    fn sent(&self) -> u64;
    /// All that the far end has acknowledged, each byte once.
    fn acked(&self) -> u64;
    /// Whether anything waits in it, or is on its way.
    fn out(&self) -> bool;
    /// How long the last chunk that was acknowledged was on its way, there and back.
    fn delay(&self) -> Option<Duration>;
}

/// An association's.
#[derive(Clone)]
pub struct Sctp(pub GaugeReader, pub DeliveryClock);

impl Queue for Sctp {
    fn written(&self) -> u64 {
        // It counts a chunk just after it queued it, so one that leaves at once
        // takes `pending_bytes` below 0 for a moment: the sum stays right.
        let g = self.0.peek();
        g.sent_bytes.wrapping_add(g.pending_bytes)
    }
    fn sent(&self) -> u64 {
        self.0.peek().sent_bytes
    }
    fn acked(&self) -> u64 {
        self.1.read().acked_bytes
    }
    fn out(&self) -> bool {
        let g = self.0.peek();
        g.pending_bytes.wrapping_add(g.inflight_bytes) > 0
    }
    fn delay(&self) -> Option<Duration> {
        self.0.peek().ack_delay
    }
}

/// A frame's bytes, and when the pump handed it over.
#[derive(Debug, Clone, Copy)]
struct Handed {
    len: usize,
    at: Instant,
}

/// A time in which SCTP's queue never ran empty of video, whatever else was in it.
#[derive(Debug, Clone, Copy)]
struct Span {
    from: Instant,
    /// What the far end had acknowledged by then, of every channel, bytes.
    acked: u64,
}

#[derive(Debug, Default)]
struct Frames {
    /// The one the send task is writing.
    writing: Option<Handed>,
    /// Those SCTP took and has not sent whole, each with what will have left
    /// its queue once it has.
    taken: VecDeque<(u64, Handed)>,
    /// From the gate's shutting until the queue runs empty.
    full: bool,
    /// What was acknowledged when the gate last looked, bytes.
    seen: u64,
    span: Option<Span>,
    /// When it did, and since when something is on its way of which nothing was
    /// acknowledged.
    looked: Option<Instant>,
    out: Option<Instant>,
}

impl Frames {
    fn drop_sent(&mut self, sent: u64) {
        while self.taken.pop_front_if(|(mark, _)| *mark <= sent).is_some() {}
        // Empty even for a moment: some of the time since then is the screen's,
        // not the path's.
        if self.taken.is_empty() {
            self.full = false;
            self.span = None;
        }
    }

    /// What waits behind the frame that is leaving, `ledger` being the bytes
    /// handed over that SCTP has not taken.
    fn waits(&self, ledger: usize, now: Instant) -> Waits {
        let all = ledger + self.taken.iter().map(|(_, f)| f.len).sum::<usize>();
        let first = self.taken.front().map(|(_, f)| *f).or(self.writing);
        first.map_or(Waits::default(), |f| Waits {
            bytes: all.saturating_sub(f.len),
            ms: now.saturating_duration_since(f.at).as_secs_f64() * 1e3,
        })
    }

    /// What the far end acknowledged since the gate last looked, and in what time, all
    /// of which something was on its way: from one acknowledgement to another, and to
    /// the first from the look before there was anything. So it is never more than the
    /// path carries, and may be less.
    fn acked(&mut self, acked: u64, out: bool, now: Instant) -> Option<(u64, Duration)> {
        let bytes = acked - self.seen;
        let looked = self.looked.replace(now).unwrap_or(now);
        let from = self.out.unwrap_or(looked);
        self.out = out.then_some(if bytes > 0 { now } else { from });
        (bytes > 0).then(|| (bytes, now.saturating_duration_since(from)))
    }

    /// What the path carried once the gate has shut, for as long as the queue
    /// has not run empty since: all that was acknowledged, a file's bytes too, and
    /// not what was handed to the window, which grows into a deep queue on the way.
    /// From one acknowledgement to another, since a wireless line lets them go in
    /// lumps, over [`MIN_WINDOW_BLOCKED`] at least.
    fn carried(&mut self, shuts: bool, acked: u64, now: Instant) -> Option<BlockedSend> {
        let moved = acked > std::mem::replace(&mut self.seen, acked);
        self.full |= shuts;
        if !self.full {
            return None;
        }
        let next = Span { from: now, acked };
        let Some(span) = self.span else {
            self.span = moved.then_some(next);
            return None;
        };
        let read = BlockedSend {
            bytes: 0,
            elapsed: now.saturating_duration_since(span.from),
            keyframe: false,
            path: Some(acked - span.acked),
        };
        if !moved || read.elapsed < MIN_WINDOW_BLOCKED {
            return None;
        }
        self.span = Some(next);
        Some(read)
    }
}

/// What waits behind the frame that is leaving, and how long that one has. That
/// frame's own bytes are not in it: however large it is, the next one made
/// smaller, or not made, brings it to the viewer no sooner.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Waits {
    pub bytes: usize,
    pub ms: f64,
}

/// One heartbeat's window of the gate, and its budget now.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Bytes; `None` where no rate was measured lately, so nothing bounds it.
    pub budget: Option<usize>,
    /// How often the gate shut, and the longest wait it read, ms.
    pub shut: u32,
    pub ms: u64,
}

/// `22500B:3x:412ms`, or `none:0x:12ms` with no budget.
impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.budget {
            Some(b) => write!(f, "{b}B")?,
            None => f.write_str("none")?,
        }
        write!(f, ":{}x:{}ms", self.shut, self.ms)
    }
}

type Find = dyn Fn() -> Option<Box<dyn Queue>> + Send + Sync;

/// One session's video on its way out: its send task writes it, its pump's gate
/// and its heartbeat read it.
pub struct Waiting {
    /// SCTP's queue, asked for until there is one. Until then a frame's wait
    /// ends where SCTP takes it.
    find: Box<Find>,
    queue: OnceLock<Box<dyn Queue>>,
    frames: Mutex<Frames>,
    /// Where the path's rate is read from.
    goodput: GoodputSink,
    /// The gate's last answer, and its window for the heartbeat.
    last: AtomicBool,
    budget: AtomicUsize,
    shut: AtomicU32,
    most_ms: AtomicU64,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl fmt::Debug for Waiting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waiting").finish_non_exhaustive()
    }
}

impl Waiting {
    pub fn on(
        find: impl Fn() -> Option<Box<dyn Queue>> + Send + Sync + 'static,
        goodput: GoodputSink,
    ) -> Self {
        Self {
            find: Box::new(find),
            queue: OnceLock::new(),
            frames: Mutex::default(),
            goodput,
            last: AtomicBool::new(false),
            budget: AtomicUsize::new(usize::MAX),
            shut: AtomicU32::new(0),
            most_ms: AtomicU64::new(0),
        }
    }

    /// The video of the session on `pc`.
    pub fn of(pc: &RTCPeerConnection, goodput: GoodputSink) -> Self {
        let sctp = pc.sctp();
        let find = move || Some(Sctp(sctp.gauges()?, sctp.delivery_clock()?));
        Self::on(move || Some(Box::new(find()?)), goodput)
    }

    fn queue(&self) -> Option<&dyn Queue> {
        if self.queue.get().is_none() {
            let _ = self.queue.set((self.find)()?);
        }
        self.queue.get().map(|q| &**q)
    }

    /// The send task begins to write a frame of `len` that was handed over `at`.
    /// One it gives up waits no more ([`Writing`]'s drop).
    pub fn writing(&self, len: usize, at: Instant) -> Writing<'_> {
        held(&self.frames).writing = Some(Handed { len, at });
        Writing {
            waiting: self,
            acked: self.queue().map(Queue::acked),
        }
    }

    /// The gate at one pass: whether a direct session makes no picture now,
    /// because `budget` bytes or more wait and the frame before them has
    /// waited `bound_ms`. `ledger`: the bytes handed over that SCTP has not
    /// taken. A budget of `usize::MAX` never shuts it.
    pub fn shuts(&self, ledger: usize, budget: usize, bound_ms: u64, now: Instant) -> bool {
        self.budget.store(budget, Relaxed);
        let queue = self.queue();
        let sent = queue.map_or(u64::MAX, Queue::sent);
        let Ok(mut frames) = self.frames.try_lock() else {
            return self.last.load(Relaxed);
        };
        frames.drop_sent(sent);
        let waits = frames.waits(ledger, now);
        let shuts = direct_gate_trips(waits.bytes, budget, usize::MAX, waits.ms, bound_ms);
        let acked = queue.map_or(0, Queue::acked);
        let shown = frames.acked(acked, queue.is_some_and(Queue::out), now);
        let carried = frames.carried(shuts, acked, now);
        drop(frames);
        if let Some((bytes, took)) = shown {
            self.goodput.note_acked(bytes, took);
        }
        // It queues on the way, or here where SCTP's window is what holds it.
        let way_ms = queue.and_then(Queue::delay).map_or(0, |d| d.as_millis());
        self.goodput
            .note_delay_ms((way_ms as u64).max(waits.ms as u64));
        if let Some(read) = carried {
            self.goodput.offer(read);
        }
        self.most_ms.fetch_max(waits.ms as u64, Relaxed);
        let was = self.last.swap(shuts, Relaxed);
        self.shut.fetch_add(u32::from(shuts && !was), Relaxed);
        shuts
    }

    /// [`Self::shuts`] at the budget of a path that carries `carried_bps` under
    /// `ceiling_bps` ([`carried_queue_bytes`]).
    pub fn shuts_at(
        &self,
        ledger: usize,
        ceiling_bps: u32,
        carried_bps: Option<u32>,
        bound_ms: u64,
        now: Instant,
    ) -> bool {
        let budget = carried_queue_bytes(ceiling_bps, carried_bps, bound_ms);
        self.shuts(ledger, budget, bound_ms, now)
    }

    /// The heartbeat's window, taken; the budget stays.
    pub fn take_window(&self) -> Window {
        let budget = self.budget.load(Relaxed);
        Window {
            budget: (budget != usize::MAX).then_some(budget),
            shut: self.shut.swap(0, Relaxed),
            ms: self.most_ms.swap(0, Relaxed),
        }
    }
}

/// The heartbeat's `queue_time`: [`Window`], or `off` with the path off.
pub fn word(waiting: Option<&Waiting>) -> String {
    waiting.map_or_else(|| "off".to_owned(), |w| w.take_window().to_string())
}

/// The frame under the send task's hand.
pub struct Writing<'a> {
    waiting: &'a Waiting,
    /// All that was ever acknowledged when its own write began.
    acked: Option<u64>,
}

impl Writing<'_> {
    /// What the path has carried since its write began, of every channel: what the
    /// far end acknowledged. Neither what was let into SCTP's queue meanwhile, which
    /// is as large as a message, nor what left it, which the window's growing makes
    /// more. `None` where the association is not known.
    pub fn carried(&self) -> Option<u64> {
        let now = self.waiting.queue().map(Queue::acked)?;
        Some(now - self.acked?)
    }

    /// SCTP took its last byte, and the ledger holds it no more.
    pub fn taken(self) {
        let Some(q) = self.waiting.queue() else {
            return;
        };
        let (mark, sent) = (q.written(), q.sent());
        let mut frames = held(&self.waiting.frames);
        frames.drop_sent(sent);
        if let Some(f) = frames.writing.take() {
            frames.taken.push_back((mark, f));
        }
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        held(&self.waiting.frames).writing = None;
    }
}

#[cfg(test)]
mod tests;
