// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R7 (§6.7; FR-167 lane L2, #4985) — the data-channel sink: the FFmpeg
//! data-channel pump's send side without the `video-bytes` mutex on the encode
//! path.
//!
//! On the old path the send task holds the `video-bytes` mutex through a
//! frame's whole chunked send (its lane's `Routed` keeps the guard), and the
//! pump takes the same mutex after each encode, so an encoded frame waits out
//! the previous frame's send THERE, before it is stamped and handed over. That
//! wait (`dc_lock_ms`, FR-135 R0) is in neither `send_wait` nor the viewer's
//! age. The sink takes the mutex out of the encode path:
//!
//! | | Old path (`rc_media_legacy=dc_sink`) | The sink (the default since FR-167 D38) |
//! |---|---|---|
//! | the encode stage waits | after encode, at the mutex | before capture, while anything is queued ([`DcSink::ready`], pass phase `sink`) |
//! | the stamp and `send_wait`'s start | after the mutex | at encode end, so both contain the wait |
//! | who reads `video-bytes`' state | the pump and its heartbeat, under the mutex | the sink's task, published lock-free ([`SinkFacts`]) |
//! | depth | one on the wire, one at the mutex | one on the wire, one queued |
//! | `send_stall_us`, the opener's wait, goodput | the frame's own send | the frame's own send, from the sink's dequeue |
//!
//! The depth is the same, so lag does not change; what moves is where the wait
//! is measured (FR-135 §6.6: "R7 changes what B1 reads").
//!
//! FR-167 D37 — **`fresh_park`**, beside `dc_sink`, on a relayed path only: the
//! pump also waits, after its gate and before capture, until nothing it handed
//! over is unsent ([`DcSink::wire_empty`]), so no frame waits encoded behind
//! the one on the wire (depth one on the wire, none waiting). On both arms
//! above, that waiting frame starts out one send late; on the old one its stamp
//! hides it. Nothing is dropped and no key frame is asked; the cost is the
//! capture and encode no longer overlapping the send, in frames on a saturated
//! relayed link. The task wakes at each send's end only under it
//! ([`DcSink::wake_at_send_end`]).
//!
//! **LAB ONLY, never to ship: `lab_take_stamp`**, beside `dc_sink`
//! ([`DcSink::stamp_at_take`]). The task writes the header's timestamp again as it
//! takes a frame, so the viewer's `queue_ms` and age leave the queue wait out, as
//! they do on the old path, whose stamp comes after the mutex. It tests one
//! question: does the wait inside the timestamp explain the rate law's fewer link
//! cuts on this path? It hides from the viewer the wait R7 made visible (D27's
//! claim 2), which is why it must not ship. The item's `Instant` stays the encode
//! end's.
//!
//! **LAB ONLY, never to ship: `lab_send_wait`**, beside `dc_sink` and apart from
//! `lab_take_stamp` ([`DcSink::wait_from_free_wire`]). `send_wait` starts at the
//! later of a frame's hand-over and the moment the frame before it left the wire
//! ([`Shared::wait_from`]), which is when the old path's pump gets the mutex and
//! hands over. So it holds what it holds there, the hand-off and the frame's own
//! send, and FR-79's evidence gate reads the old path's figure
//! (`encode::pipe_state`, a longest wait of 100 ms is Overproduced). The head's age
//! and the lane's keep the stamp: no law reads either on a constrained path.
//!
//! ⚠️ **The park counts as pass work (FR-167 D26).** A send that blocks makes
//! the encode stage wait once, at the mutex on the old path and at the park on
//! this one, and either wait overruns the pass: FR-79's `AgentStalled` reads it
//! the same on both arms, which is what keeps 2026-09-08 12:15's cut away. Never
//! time the park as `pace` or `capture`, which the stall verdict subtracts.
//!
//! ⚠️ **The law's blocked-send inputs are the frame's own send**, from the
//! dequeue ([`Measured`]): FR-35's stall law and the opener's probe, which the
//! pair memory keeps across sessions, never see the queue wait. Only `send_wait`,
//! the head stamp and the age move.
//!
//! ⚠️ **No lock on the encode path, and no new one here.** The task polls the
//! stash between frames ([`POLL`]); the pump reads [`SinkFacts`], never the
//! mutex. The VP9-444 pump keeps its per-frame take on its old loop (D26's
//! scope); on `encode_stage` it submits here too (R8 part 2, #5004), its
//! buffered-amount watermark a fact of this sink ([`DcSink::set_watermark`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use bytes::{Bytes, BytesMut};
use tokio::sync::{Mutex, Notify, mpsc};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

use crate::encode::goodput::GoodputSink;
use crate::media_deadline::{Lane, SessionWire};
use crate::media_inflight::{PumpCount, SendWait};

/// One access unit as the pump hands it over, the send channel's item on both
/// arms: the send epoch it was encoded under, the instant it was stamped (on
/// this path, encode end), and the framed record.
pub type Item = (u64, Instant, Bytes);

/// The `video-bytes` stash, as the session keeps it.
pub type Stash = Arc<Mutex<Option<Arc<RTCDataChannel>>>>;

/// How stale the stash's published state may be: the task reads it between
/// frames at least this often (rc.97's keyframe on open waits at most this).
pub const POLL: Duration = Duration::from_millis(5);

/// The 16 KiB SCTP message the browser's reassembler takes (rc.85).
const SCTP_CHUNK_SIZE: usize = 16 * 1024;

/// Where a `video-bytes` record holds its timestamp
/// ([`crate::peer::frame_video_bytes`]): after the u32 size and the flags byte,
/// a u64 of µs on the agent's epoch, little-endian.
const STAMP: std::ops::Range<usize> = 5..13;

/// The sink's state, as the encode stage reads it between frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkState {
    /// Nothing queued: the encode stage may take a frame.
    Ready,
    /// An access unit is queued behind the one on the wire: take no frame.
    Full,
    /// `video-bytes` is not stashed, or not open: the pump forces a key frame
    /// and drops the frame (rc.97), as it does on the old path.
    NotOpen,
    /// The sink's task has gone: the pump ends.
    Closed,
}

/// What [`DcSink::submit`] could not take, handed back.
#[derive(Debug)]
pub enum Rejected {
    Full(Item),
    Closed(Item),
}

/// `video-bytes` as the task last read it, one byte: stashed, open, ordered.
const STASHED: u8 = 1;
const OPEN: u8 = 2;
const ORDERED: u8 = 4;

/// What the task publishes and the encode stage waits on.
#[derive(Debug, Default)]
pub struct Shared {
    stash: AtomicU8,
    /// FR-167 L1's I5 — moves from not open to open, so a controller can turn
    /// "the channel opened" into a key frame without reading the mutex.
    opened: AtomicU64,
    /// Woken at each dequeue, and when the task ends.
    woke: Notify,
    /// FR-167 L1's I1 — R8's encode thread, unparked where `woke` is
    /// notified. Locked only to register and to wake, never on a read.
    stage: std::sync::Mutex<Option<std::thread::Thread>>,
    /// FR-135 R8 part 2 (#5004) — the VP9-444 loop's high watermark over
    /// `video-bytes`' `buffered_amount`, bytes; 0 sets none (the FFmpeg loop's,
    /// and the VP9 loop's while FR-148's budget acts).
    watermark: AtomicU64,
    /// #5004 — `buffered_amount` as the task last read it: after each send and
    /// at each poll, and only while a watermark is set.
    buffered: AtomicU64,
    /// #5004 — access units [`DcSink::submit`] refused over the watermark.
    watermark_sheds: AtomicU64,
    /// FR-167 D37 — `fresh_park`: the task also wakes the park when a frame's
    /// send ends ([`Shared::send_ended`]), so [`DcSink::wire_empty`] can wait
    /// for an empty wire. Off, the only wakes are the dequeue's and the exit's,
    /// as before. Set once, before the pump hands over its first frame.
    wake_at_send_end: AtomicBool,
    /// LAB ONLY (`lab_take_stamp`) — the task writes each frame's header
    /// timestamp again as it takes it. Set once, before the first frame.
    stamp_at_take: AtomicBool,
    /// LAB ONLY — how far those stamps moved: the queue wait the header no longer
    /// shows.
    moved: LeftOut,
    /// LAB ONLY (`lab_send_wait`) — `send_wait` starts no earlier than the wire
    /// was free ([`Shared::wait_from`]). Set once, before the first frame.
    wait_from_free_wire: AtomicBool,
    /// LAB ONLY — the queue wait `send_wait` no longer holds.
    unwaited: LeftOut,
}

/// LAB ONLY — a wait a lab path leaves out of a measure, since the last read:
/// frames, their sum and the longest, µs.
#[derive(Debug, Default)]
struct LeftOut {
    frames: AtomicU64,
    us: AtomicU64,
    us_max: AtomicU64,
}

impl LeftOut {
    fn note(&self, us: u64) {
        self.frames.fetch_add(1, Relaxed);
        self.us.fetch_add(us, Relaxed);
        self.us_max.fetch_max(us, Relaxed);
    }

    /// Frames, the mean and the longest, ms; the next read starts over.
    fn take(&self) -> (u64, f64, f64) {
        let n = self.frames.swap(0, Relaxed);
        let us = self.us.swap(0, Relaxed);
        let max = self.us_max.swap(0, Relaxed);
        (n, us as f64 / 1000.0 / n.max(1) as f64, max as f64 / 1000.0)
    }
}

impl Shared {
    /// The stash as read: `None` with nothing stashed, else (open, ordered).
    pub fn publish(&self, read: Option<(bool, bool)>) {
        let bits = read.map_or(0, |(open, ordered)| {
            STASHED | if open { OPEN } else { 0 } | if ordered { ORDERED } else { 0 }
        });
        let was = self.stash.swap(bits, Relaxed);
        let open = |b: u8| b & (STASHED | OPEN) == STASHED | OPEN;
        if open(bits) && !open(was) {
            self.opened.fetch_add(1, Relaxed);
        }
    }

    /// A slot freed, or the task ended: end the park, on either side.
    fn wake(&self) {
        self.woke.notify_one();
        let stage = self
            .stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(t) = stage {
            t.unpark();
        }
    }

    /// FR-167 D37 — a frame's send ended, its bytes out of the ledger: under
    /// `fresh_park`, end the park that waits for an empty wire. Without it,
    /// nothing: `dc_sink`'s park wakes at the dequeue alone, as it did.
    fn send_ended(&self) {
        if self.wake_at_send_end.load(Relaxed) {
            self.wake();
        }
    }

    /// The task takes a frame off the queue: the instant, and the wake for the
    /// encode stage. LAB ONLY, under `lab_take_stamp`: the header's timestamp
    /// becomes `now_us`, the agent's epoch now, and the move is counted. Off, the
    /// record goes out as the pump framed it, byte for byte.
    fn take(&self, wire: Bytes, now_us: impl FnOnce() -> u64) -> (Instant, Bytes) {
        let taken_at = Instant::now();
        let wire = if self.stamp_at_take.load(Relaxed) {
            let now_us = now_us();
            let (wire, was_us) = restamped(wire, now_us);
            self.moved.note(now_us.saturating_sub(was_us));
            wire
        } else {
            wire
        };
        self.wake();
        (taken_at, wire)
    }

    /// Where `send_wait` starts for a frame handed over at `stamped_at`: there.
    /// LAB ONLY, under `lab_send_wait`: at `wire_free_at`, the end of the send
    /// before it, where that is later. On the old path the pump hands a frame over
    /// only once it has had the mutex, which the send before holds to its end, so
    /// this is that path's start; what is left out is counted.
    fn wait_from(&self, stamped_at: Instant, wire_free_at: Option<Instant>) -> Instant {
        if !self.wait_from_free_wire.load(Relaxed) {
            return stamped_at;
        }
        let from = wire_free_at.map_or(stamped_at, |free| free.max(stamped_at));
        self.unwaited
            .note(from.saturating_duration_since(stamped_at).as_micros() as u64);
        from
    }

    fn open(&self) -> bool {
        self.stash.load(Relaxed) & (STASHED | OPEN) == STASHED | OPEN
    }

    fn ordered(&self) -> Option<bool> {
        let bits = self.stash.load(Relaxed);
        (bits & STASHED != 0).then_some(bits & ORDERED != 0)
    }
}

/// FR-167 L1's condition (c): what a controller reads of the sink, from any
/// task, without a lock. The send channel's capacity is its semaphore's
/// permits, an atomic load; every other fact is an atomic cell the task keeps.
#[derive(Clone, Debug)]
pub struct SinkFacts {
    tx: mpsc::Sender<Item>,
    shared: Arc<Shared>,
    inflight_bytes: Arc<AtomicUsize>,
    send_wait: Arc<SendWait>,
    head_stamp_us: Arc<AtomicU64>,
    head_epoch: Instant,
    frames_sent: Arc<AtomicU64>,
    bytes_written: Arc<AtomicU64>,
    send_stall_us: Arc<AtomicU64>,
    opener_wait_us_max: Arc<AtomicU64>,
    opener_bytes: Arc<AtomicU64>,
}

impl SinkFacts {
    /// The send channel's slots: 4 on a relay, 6 direct, as on the old path.
    pub fn depth(&self) -> usize {
        self.tx.max_capacity()
    }

    /// Access units queued behind the one on the wire: the send channel's
    /// depth minus its capacity, the AIMD's occupancy sample.
    pub fn queued(&self) -> usize {
        self.tx.max_capacity().saturating_sub(self.tx.capacity())
    }

    /// The head frame's stamp, µs after [`Self::head_epoch`] plus one, 0 with
    /// nothing on the wire: `send_wait`'s base.
    pub fn head_stamp_us(&self) -> u64 {
        self.head_stamp_us.load(Relaxed)
    }

    /// The instant [`Self::head_stamp_us`] counts from.
    pub fn head_epoch(&self) -> Instant {
        self.head_epoch
    }

    /// Frames whose every chunk SCTP took, and their bytes.
    pub fn sent(&self) -> (u64, u64) {
        (
            self.frames_sent.load(Relaxed),
            self.bytes_written.load(Relaxed),
        )
    }

    /// The longest own send since the last take, µs, and the cell starts over
    /// (FR-35's stall input). One reader: R7's pump drains this same cell
    /// every pass, so only R8's controller, once it owns the law, calls this.
    pub fn take_send_stall_us(&self) -> u64 {
        self.send_stall_us.swap(0, Relaxed)
    }

    /// FR-35 P3 — the opener's longest own send, µs, and its bytes.
    pub fn opener(&self) -> (u64, u64) {
        (
            self.opener_wait_us_max.load(Relaxed),
            self.opener_bytes.load(Relaxed),
        )
    }

    /// FR-167 L1's I5 — how many times `video-bytes` went from not open to open.
    pub fn opened(&self) -> u64 {
        self.shared.opened.load(Relaxed)
    }

    /// Bytes handed to the sink and not yet off the wire.
    pub fn inflight_bytes(&self) -> usize {
        self.inflight_bytes.load(Relaxed)
    }

    /// Each frame's wait from its stamp to its last chunk taken by SCTP.
    pub fn send_wait(&self) -> &Arc<SendWait> {
        &self.send_wait
    }

    /// How long the frame on the wire has waited since its stamp, `None` with
    /// nothing on the wire.
    pub fn head_age(&self, now: Instant) -> Option<Duration> {
        let head = self.head_stamp_us.load(Relaxed);
        (head != 0).then(|| {
            let at = self.head_epoch + Duration::from_micros(head - 1);
            now.saturating_duration_since(at)
        })
    }

    /// Whether `video-bytes` is stashed and open, as the task last read it.
    pub fn open(&self) -> bool {
        self.shared.open()
    }

    /// `video-bytes`' `ordered()`, `None` with nothing stashed: the heartbeat's
    /// `video_dc_ordered` (FR-17), read without the mutex.
    pub fn ordered(&self) -> Option<bool> {
        self.shared.ordered()
    }

    /// LAB ONLY (`lab_take_stamp`) — how far the header stamps moved since the
    /// last call: frames, and the mean and the longest move, ms. `None` where the
    /// path is off. One reader: the pump, beside its heartbeat.
    pub fn take_stamp_moves(&self) -> Option<(u64, f64, f64)> {
        let s = &self.shared;
        s.stamp_at_take.load(Relaxed).then(|| s.moved.take())
    }

    /// LAB ONLY (`lab_send_wait`) — the queue wait `send_wait` left out since the
    /// last call: frames, and the mean and the longest, ms. `None` where the path
    /// is off. One reader: the pump, beside its heartbeat.
    pub fn take_unwaited(&self) -> Option<(u64, f64, f64)> {
        let s = &self.shared;
        s.wait_from_free_wire
            .load(Relaxed)
            .then(|| s.unwaited.take())
    }

    /// #5004 — access units refused over the watermark, a total: the VP9
    /// loop's controller tells them from the channel's own `Full` by this
    /// (FR-148 D46's `Watermark` and `ChannelFull` bounds).
    pub fn watermark_sheds(&self) -> u64 {
        self.shared.watermark_sheds.load(Relaxed)
    }

    /// #5004 — `video-bytes`' `buffered_amount` as the task last read it (0
    /// with no watermark set), for the watermark shed's line.
    pub fn buffered(&self) -> u64 {
        self.shared.buffered.load(Relaxed)
    }
}

/// FR-135 §6.7's `PacketSink`, as R7 builds it on the FFmpeg data-channel
/// pump. R8's thread stage adds `wake_when_ready(std::thread::Thread)`, woken
/// from the same dequeue as [`DcSink::ready`].
#[derive(Clone, Debug)]
pub struct DcSink {
    facts: SinkFacts,
}

impl DcSink {
    /// Start the sink's task on `rx`, the receiving end of the send channel
    /// whose sender the pump keeps.
    pub fn start(tx: &mpsc::Sender<Item>, rx: mpsc::Receiver<Item>, parts: Parts) -> Self {
        let shared = Arc::new(Shared::default());
        let sink = Self {
            facts: SinkFacts {
                tx: tx.clone(),
                shared: Arc::clone(&shared),
                inflight_bytes: Arc::clone(&parts.inflight_bytes),
                send_wait: Arc::clone(&parts.send_wait),
                head_stamp_us: Arc::clone(&parts.send_head_enqueued_us),
                head_epoch: parts.head_wait_epoch,
                frames_sent: Arc::clone(&parts.frames_sent),
                bytes_written: Arc::clone(&parts.bytes_written),
                send_stall_us: Arc::clone(&parts.send_stall_us),
                opener_wait_us_max: Arc::clone(&parts.opener_wait_us_max),
                opener_bytes: Arc::clone(&parts.opener_bytes),
            },
        };
        tracing::info!(
            session = %parts.session_id,
            depth = tx.max_capacity(),
            "FR-135 R7 — dc_sink: the FFmpeg data-channel pump sends through the sink \
             (no video-bytes mutex on the encode path; the stamp at encode end)"
        );
        tokio::spawn(run(parts, rx, shared));
        sink
    }

    /// From the encode stage between frames. Atomics only.
    pub fn state(&self) -> SinkState {
        let f = &self.facts;
        if f.tx.is_closed() {
            SinkState::Closed
        } else if !f.open() {
            SinkState::NotOpen
        } else if f.queued() > 0 {
            SinkState::Full
        } else {
            SinkState::Ready
        }
    }

    /// The park: resolves once nothing is queued ([`SinkState::Ready`]), or
    /// once the task has gone ([`SinkState::Closed`]). Open or not, it does
    /// not wait for the channel: a frame for a closed channel is dropped by
    /// the task, and the pump asks for the key frame.
    pub async fn ready(&self) -> SinkState {
        let f = &self.facts;
        loop {
            if f.tx.is_closed() {
                return SinkState::Closed;
            }
            if f.queued() == 0 {
                return SinkState::Ready;
            }
            tokio::select! {
                () = f.shared.woke.notified() => {}
                () = f.tx.closed() => return SinkState::Closed,
            }
        }
    }

    /// FR-167 D37 — `fresh_park`: from here on the sink's task wakes the park
    /// at the end of each frame's send too ([`Self::wire_empty`]'s wake). Call
    /// it once, before the pump hands over its first frame; a session without
    /// `fresh_park` never does, and its task wakes as `dc_sink`'s always has.
    pub fn wake_at_send_end(&self) {
        self.facts.shared.wake_at_send_end.store(true, Relaxed);
    }

    /// LAB ONLY (`lab_take_stamp`) — from here on the task writes each frame's
    /// header timestamp again as it takes it ([`Shared::take`]). Call it once,
    /// before the pump hands over its first frame; no other session calls it.
    pub fn stamp_at_take(&self) {
        self.facts.shared.stamp_at_take.store(true, Relaxed);
    }

    /// LAB ONLY (`lab_send_wait`) — from here on `send_wait` leaves the queue wait
    /// out ([`Shared::wait_from`]). Call it once, before the pump hands over its
    /// first frame; no other session calls it.
    pub fn wait_from_free_wire(&self) {
        self.facts.shared.wait_from_free_wire.store(true, Relaxed);
    }

    /// FR-167 D37 — the fresh park: resolves once nothing handed to the sink
    /// is unsent, none queued and none on the wire ([`SinkState::Ready`]), or
    /// once the task has gone ([`SinkState::Closed`]). It reads the byte
    /// ledger, which the pump adds to at the hand-over and the task takes from
    /// when a frame's send ends, sent or not; the pump's own add is behind it
    /// by the time it waits, so 0 is an empty wire. Needs
    /// [`Self::wake_at_send_end`], or nothing wakes it at a send's end.
    pub async fn wire_empty(&self) -> SinkState {
        let f = &self.facts;
        loop {
            if f.tx.is_closed() {
                return SinkState::Closed;
            }
            if f.inflight_bytes() == 0 {
                return SinkState::Ready;
            }
            tokio::select! {
                () = f.shared.woke.notified() => {}
                () = f.tx.closed() => return SinkState::Closed,
            }
        }
    }

    /// FR-135 §6.7's thread form (FR-167 L1's I1), for R8's encode thread,
    /// which cannot await [`Self::ready`]: the sink unparks `stage` at every
    /// dequeue and when its task ends. Register, read [`Self::state`] again,
    /// then `park_timeout`: a wake between the read and the park leaves the
    /// thread's token set, so none is lost.
    pub fn wake_when_ready(&self, stage: std::thread::Thread) {
        *self
            .facts
            .shared
            .stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stage);
    }

    /// FR-135 R8 part 2 (#5004) — the VP9-444 loop's high watermark, a fact of
    /// the sink like the channel's own `Full` (design §6): over it,
    /// [`Self::submit`] refuses `Full`, which is the old pump's watermark arm
    /// (`delivery.sheds(buffered > dc_buffered_high)`: the frame shed, the
    /// AIMD's decrease, a key frame for a referenced frame). Bytes; 0 sets
    /// none. The VP9 shell sets 256 KiB on a relay and 1 MiB direct, and 0
    /// while FR-148's budget acts (`DeliverySampler::sheds`' rule).
    pub fn set_watermark(&self, bytes: u64) {
        self.facts.shared.watermark.store(bytes, Relaxed);
    }

    /// Hand over one access unit, stamped. Never waits. R7's pump hands over
    /// through the same channel's `try_send`, which this is, at encode end.
    /// Over a watermark ([`Self::set_watermark`]) it refuses `Full` without
    /// queueing, and counts it ([`SinkFacts::watermark_sheds`]).
    pub fn submit(&self, item: Item) -> Result<(), Rejected> {
        let shared = &self.facts.shared;
        let mark = shared.watermark.load(Relaxed);
        if mark > 0 && shared.buffered.load(Relaxed) > mark {
            shared.watermark_sheds.fetch_add(1, Relaxed);
            return Err(Rejected::Full(item));
        }
        self.facts.tx.try_send(item).map_err(|e| match e {
            mpsc::error::TrySendError::Full(item) => Rejected::Full(item),
            mpsc::error::TrySendError::Closed(item) => Rejected::Closed(item),
        })
    }

    /// What a controller reads, lock-free.
    pub fn facts(&self) -> &SinkFacts {
        &self.facts
    }
}

/// What the sink's task takes over from the pump: the old send task's cells,
/// the same ones, so every reader of them reads on either arm.
pub struct Parts {
    pub session_id: ObjectId,
    /// FR-148 P4b-3 — the lane: `video-bytes` and `video-deadline`, and the
    /// frame numbers.
    pub lane: Lane<SessionWire>,
    /// The `video-bytes` stash the lane writes on, for the state poll.
    pub stash: Stash,
    pub chunk_framing: bool,
    pub frames_sent: Arc<AtomicU64>,
    pub bytes_written: Arc<AtomicU64>,
    pub send_errors: Arc<AtomicU64>,
    pub inflight_bytes: Arc<AtomicUsize>,
    pub send_epoch: Arc<AtomicU64>,
    pub send_wait: Arc<SendWait>,
    pub send_stall_us: Arc<AtomicU64>,
    pub send_head_enqueued_us: Arc<AtomicU64>,
    pub head_wait_epoch: Instant,
    pub opener_wait_us_max: Arc<AtomicU64>,
    pub opener_bytes: Arc<AtomicU64>,
    pub in_opener_grace: Arc<AtomicBool>,
    pub goodput: GoodputSink,
    pub budget_bytes: PumpCount,
}

/// One frame's measures, and the instant each starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measured {
    /// `send_wait`'s, µs: from the stamp, so it contains the queue wait.
    pub wait_us: u64,
    /// The frame's own send, µs: from the dequeue. `send_stall_us` and the
    /// opener's wait take this one, as they took the old path's
    /// near-empty-channel wait.
    pub own_us: u64,
}

impl Measured {
    pub fn of(stamped_at: Instant, taken_at: Instant, done: Instant) -> Self {
        Self {
            wait_us: done.saturating_duration_since(stamped_at).as_micros() as u64,
            own_us: done.saturating_duration_since(taken_at).as_micros() as u64,
        }
    }
}

/// Ends the encode stage's park when the task ends, however it ends.
struct WakeOnExit(Arc<Shared>);

impl Drop for WakeOnExit {
    fn drop(&mut self) {
        self.0.publish(None);
        self.0.wake();
    }
}

/// `video-bytes` as stashed now: `None` with nothing stashed.
async fn read_stash(stash: &Stash) -> Option<(bool, bool)> {
    let dc = stash.lock().await.clone()?;
    Some((dc.ready_state() == RTCDataChannelState::Open, dc.ordered()))
}

/// #5004 — `video-bytes`' `buffered_amount` now, 0 with nothing stashed: the
/// watermark's input, read on the task, only while a watermark is set (the
/// VP9-444 pump read it under the same stash, once a frame).
async fn read_buffered(stash: &Stash) -> u64 {
    let dc = stash.lock().await.clone();
    match dc {
        Some(dc) => dc.buffered_amount().await as u64,
        None => 0,
    }
}

/// #5004 — publish `buffered_amount` while a watermark is set.
async fn note_buffered(shared: &Shared, stash: &Stash) {
    if shared.watermark.load(Relaxed) > 0 {
        shared.buffered.store(read_buffered(stash).await, Relaxed);
    }
}

/// The sink's task: the old send task's body, one frame at a time, with the
/// stash polled between frames and each dequeue waking the encode stage.
async fn run(mut p: Parts, mut rx: mpsc::Receiver<Item>, shared: Arc<Shared>) {
    let _wake = WakeOnExit(Arc::clone(&shared));
    let mut polled: Option<Instant> = None;
    // LAB ONLY (`lab_send_wait`) — the end of the last send.
    let mut wire_free_at: Option<Instant> = None;
    loop {
        if polled.is_none_or(|at| at.elapsed() >= POLL) {
            shared.publish(read_stash(&p.stash).await);
            note_buffered(&shared, &p.stash).await;
            polled = Some(Instant::now());
        }
        let (epoch, stamped_at, wire) = match tokio::time::timeout(POLL, rx.recv()).await {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(_) => continue,
        };
        let (taken_at, wire) = shared.take(wire, crate::peer::agent_epoch_us);
        let wait_from = shared.wait_from(stamped_at, wire_free_at);
        send_one(&mut p, epoch, stamped_at, taken_at, wait_from, wire).await;
        wire_free_at = Some(Instant::now());
        // FR-167 D37 — after `send_one`'s ledger release, never before it.
        shared.send_ended();
        note_buffered(&shared, &p.stash).await;
    }
    tracing::debug!(session = %p.session_id, "FFmpeg DC sink task exiting (channel closed)");
}

/// LAB ONLY (`lab_take_stamp`) — `wire` with `now_us` as its header's timestamp,
/// and the timestamp it had. In place where the pump's was the only handle; a
/// record a shared pipeline's followers hold too is copied, so theirs keeps its
/// own. A record too short for a header is left as it is.
fn restamped(wire: Bytes, now_us: u64) -> (Bytes, u64) {
    let Some(was) = wire.get(STAMP) else {
        return (wire, now_us);
    };
    let was_us = u64::from_le_bytes(was.try_into().expect("eight bytes"));
    let mut own = wire
        .try_into_mut()
        .unwrap_or_else(|held| BytesMut::from(&held[..]));
    own[STAMP].copy_from_slice(&now_us.to_le_bytes());
    (own.freeze(), was_us)
}

/// One frame, as the old send task writes it (`peer.rs`, the FFmpeg pump's
/// send task): the epoch discard, the lane's road, the 16 KiB chunks and their
/// FR-17 framing, the ledgers. Only the measures' starts differ ([`Measured`]).
/// `wait_from` is `send_wait`'s start: the stamp, but for the lab
/// ([`Shared::wait_from`]).
async fn send_one(
    p: &mut Parts,
    epoch: u64,
    stamped_at: Instant,
    taken_at: Instant,
    wait_from: Instant,
    wire: Bytes,
) {
    let total = wire.len();
    let mut unsent = p.budget_bytes.unsent(total); // FR-148 D46
    // rc.445 — a frame from a previous encoder epoch is stale.
    let stale = epoch < p.send_epoch.load(Relaxed);
    if !stale && let Some(out) = p.lane.route(&wire, stamped_at).await {
        let ser_start = Instant::now();
        // FR-74 P1b — the head frame's stamp, aged by the direct gate.
        p.send_head_enqueued_us.store(
            stamped_at
                .saturating_duration_since(p.head_wait_epoch)
                .as_micros() as u64
                + 1,
            Relaxed,
        );
        let mut off = 0usize;
        let mut ok = true;
        let chunk_count = total.div_ceil(SCTP_CHUNK_SIZE).max(1) as u16;
        let mut chunk_idx: u16 = 0;
        while off < total {
            let end = (off + SCTP_CHUNK_SIZE).min(total);
            let res = if p.chunk_framing {
                let framed = crate::peer::chunk_framed(
                    out.frame_seq,
                    chunk_idx,
                    chunk_count,
                    &wire.slice(off..end),
                );
                out.dc.send(&Bytes::from(framed)).await
            } else {
                out.dc.send(&wire.slice(off..end)).await
            };
            chunk_idx = chunk_idx.saturating_add(1);
            if let Err(e) = res {
                let n = p.send_errors.fetch_add(1, Relaxed) + 1;
                tracing::warn!(
                    session = %p.session_id, %e, send_errors = n,
                    "FFmpeg DC sink: DC send failed"
                );
                ok = false;
                break;
            }
            unsent.sent(end - off); // FR-148 D46
            off = end;
        }
        if p.lane.written(&out, ok) {
            p.frames_sent.fetch_add(1, Relaxed);
            p.bytes_written.fetch_add(total as u64, Relaxed);
            p.goodput.record_frame(
                total as u64,
                ser_start.elapsed(),
                crate::peer::video_bytes_is_keyframe(&wire),
            );
            let done = Instant::now();
            let m = Measured::of(stamped_at, taken_at, done);
            p.send_wait.sent(wait_from, done);
            p.send_stall_us.fetch_max(m.own_us, Relaxed);
            // FR-35 P3 — the opening burst as a probe.
            if p.in_opener_grace.load(Relaxed) {
                p.opener_wait_us_max.fetch_max(m.own_us, Relaxed);
                p.opener_bytes.fetch_add(total as u64, Relaxed);
            }
        }
    }
    p.send_head_enqueued_us.store(0, Relaxed);
    p.inflight_bytes.fetch_sub(total, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(depth: usize) -> (SinkFacts, mpsc::Receiver<Item>) {
        let (tx, rx) = mpsc::channel(depth);
        let f = SinkFacts {
            tx,
            shared: Arc::new(Shared::default()),
            inflight_bytes: Arc::new(AtomicUsize::new(0)),
            send_wait: Arc::new(SendWait::default()),
            head_stamp_us: Arc::new(AtomicU64::new(0)),
            head_epoch: Instant::now(),
            frames_sent: Arc::new(AtomicU64::new(0)),
            bytes_written: Arc::new(AtomicU64::new(0)),
            send_stall_us: Arc::new(AtomicU64::new(0)),
            opener_wait_us_max: Arc::new(AtomicU64::new(0)),
            opener_bytes: Arc::new(AtomicU64::new(0)),
        };
        (f, rx)
    }

    /// FR-167 L1's I1 and I3 — R8's encode thread: `state` and `submit` from a
    /// plain OS thread, with no runtime, and the thread form of the park,
    /// unparked at the dequeue that empties the queue.
    #[test]
    fn a_thread_reads_submits_and_parks_without_a_runtime() {
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        let stage = std::thread::spawn({
            let s = s.clone();
            move || {
                assert_eq!(s.state(), SinkState::Ready);
                s.submit(item(0)).unwrap();
                s.wake_when_ready(std::thread::current());
                let deadline = Instant::now() + Duration::from_secs(5);
                while s.state() == SinkState::Full && Instant::now() < deadline {
                    std::thread::park_timeout(Duration::from_millis(50));
                }
                s.state()
            }
        });
        // The task's side: take the AU once it is there, then wake.
        let deadline = Instant::now() + Duration::from_secs(5);
        while rx.try_recv().is_err() {
            assert!(Instant::now() < deadline, "the stage never submitted");
            std::thread::yield_now();
        }
        s.facts.shared.wake();
        assert_eq!(stage.join().unwrap(), SinkState::Ready);
    }

    /// FR-167 L1's I5 — each move to open counts once; staying open, or a
    /// close, counts nothing.
    #[test]
    fn each_move_to_open_counts_once() {
        let (f, _rx) = facts(4);
        assert_eq!(f.opened(), 0);
        f.shared.publish(Some((false, true)));
        f.shared.publish(Some((true, true)));
        f.shared.publish(Some((true, true)));
        assert_eq!(f.opened(), 1);
        f.shared.publish(None);
        f.shared.publish(Some((true, false)));
        assert_eq!(f.opened(), 2);
    }

    fn sink(depth: usize) -> (DcSink, mpsc::Receiver<Item>) {
        let (facts, rx) = facts(depth);
        (DcSink { facts }, rx)
    }

    fn item(epoch: u64) -> Item {
        (epoch, Instant::now(), Bytes::from_static(b"au"))
    }

    /// One queued is `Full`; taking it is `Ready`. The channel keeps today's
    /// slots, so the second packet of one access unit still fits.
    #[test]
    fn one_queued_is_full_and_a_second_packet_still_fits() {
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        assert_eq!(s.state(), SinkState::Ready);
        s.submit(item(0)).unwrap();
        assert_eq!(s.state(), SinkState::Full);
        assert_eq!(s.facts().queued(), 1);
        s.submit(item(0)).expect("the AU's second packet fits");
        assert_eq!(s.facts().queued(), 2);
        rx.try_recv().unwrap();
        assert_eq!(s.state(), SinkState::Full, "one still queued");
        rx.try_recv().unwrap();
        assert_eq!(s.state(), SinkState::Ready);
    }

    /// A full channel hands the item back, as the old `try_send` did.
    #[test]
    fn a_full_channel_hands_the_item_back() {
        let (s, _rx) = sink(1);
        s.facts.shared.publish(Some((true, true)));
        s.submit(item(1)).unwrap();
        assert!(matches!(s.submit(item(2)), Err(Rejected::Full((2, _, _)))));
    }

    /// Nothing stashed, or stashed and not open, is `NotOpen` (rc.97).
    #[test]
    fn the_stash_reads_not_open_until_it_is_open() {
        let (s, _rx) = sink(4);
        assert_eq!(s.state(), SinkState::NotOpen, "nothing read yet");
        assert_eq!(s.facts().ordered(), None);
        s.facts.shared.publish(Some((false, true)));
        assert_eq!(s.state(), SinkState::NotOpen);
        assert_eq!(
            s.facts().ordered(),
            Some(true),
            "stashed, so the heartbeat names it"
        );
        s.facts.shared.publish(Some((true, false)));
        assert_eq!(s.state(), SinkState::Ready);
        assert_eq!(s.facts().ordered(), Some(false));
        s.facts.shared.publish(None);
        assert_eq!(s.state(), SinkState::NotOpen);
        assert_eq!(s.facts().ordered(), None);
    }

    /// The task gone is `Closed`, before anything else.
    #[test]
    fn a_gone_task_is_closed() {
        let (s, rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        drop(rx);
        assert_eq!(s.state(), SinkState::Closed);
        assert!(matches!(s.submit(item(3)), Err(Rejected::Closed(_))));
    }

    /// The park ends at the dequeue that leaves nothing queued, not before.
    #[tokio::test]
    async fn the_park_ends_when_nothing_is_queued() {
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        s.submit(item(0)).unwrap();
        s.submit(item(0)).unwrap();
        let parked = tokio::spawn({
            let s = s.clone();
            async move { s.ready().await }
        });
        tokio::task::yield_now().await;
        rx.recv().await.unwrap();
        s.facts.shared.wake();
        tokio::task::yield_now().await;
        assert!(!parked.is_finished(), "one is still queued");
        rx.recv().await.unwrap();
        s.facts.shared.wake();
        assert_eq!(parked.await.unwrap(), SinkState::Ready);
    }

    /// A wake that came before the park is kept, so none is lost.
    #[tokio::test]
    async fn a_wake_before_the_park_is_not_lost() {
        let (s, mut rx) = sink(4);
        s.submit(item(0)).unwrap();
        rx.recv().await.unwrap();
        s.facts.shared.wake();
        assert_eq!(s.ready().await, SinkState::Ready);
    }

    /// The park ends when the task goes, with nothing to wake it.
    #[tokio::test]
    async fn the_park_ends_when_the_task_goes() {
        let (s, rx) = sink(4);
        s.submit(item(0)).unwrap();
        let parked = tokio::spawn({
            let s = s.clone();
            async move { s.ready().await }
        });
        tokio::task::yield_now().await;
        drop(rx);
        assert_eq!(parked.await.unwrap(), SinkState::Closed);
    }

    /// The task's exit wakes the park and says the stash is gone.
    #[tokio::test]
    async fn the_task_s_exit_wakes_the_park() {
        let shared = Arc::new(Shared::default());
        shared.publish(Some((true, true)));
        drop(WakeOnExit(Arc::clone(&shared)));
        assert!(!shared.open());
        tokio::time::timeout(Duration::from_secs(1), shared.woke.notified())
            .await
            .expect("the exit left a wake");
    }

    /// FR-167 D37 — a send's end wakes the park only under `fresh_park`:
    /// `dc_sink` alone keeps its wakes as they were, the dequeue's and the
    /// exit's.
    #[tokio::test]
    async fn a_send_s_end_wakes_the_park_only_under_fresh_park() {
        let (s, _rx) = sink(4);
        let shared = &s.facts.shared;
        shared.send_ended();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), shared.woke.notified())
                .await
                .is_err(),
            "dc_sink alone: no wake at a send's end"
        );
        s.wake_at_send_end();
        shared.send_ended();
        tokio::time::timeout(Duration::from_secs(1), shared.woke.notified())
            .await
            .expect("fresh_park: the send's end wakes the park");
    }

    /// LAB ONLY (`lab_take_stamp`) — the frame the task takes carries the take's
    /// timestamp in its header, and nothing else of it moves: the size, the flags
    /// and the payload are the pump's, a handle a follower holds keeps its own
    /// stamp, and the encode stage is woken as before. The move is counted, and
    /// the read starts the count over.
    #[test]
    fn under_the_lab_path_the_header_is_stamped_again_at_the_take() {
        let framed = |us| Bytes::from(crate::peer::frame_video_bytes(b"payload", true, us));
        let (s, _rx) = sink(4);
        s.stamp_at_take();
        let (_, sent) = s.facts.shared.take(framed(1_000), || 251_000);
        assert_eq!(
            sent,
            framed(251_000),
            "the take's stamp, all else as framed"
        );
        assert!(crate::peer::video_bytes_is_keyframe(&sent));

        let followers = framed(300_000);
        let (_, sent) = s.facts.shared.take(followers.clone(), || 350_000);
        assert_eq!(sent, framed(350_000));
        assert_eq!(followers, framed(300_000), "a follower's record is its own");

        assert_eq!(s.facts().take_stamp_moves(), Some((2, 150.0, 250.0)));
        assert_eq!(s.facts().take_stamp_moves(), Some((0, 0.0, 0.0)));
        // Too short for a header, or a clock behind the stamp: no panic, no wrap.
        let (_, sent) = s.facts.shared.take(Bytes::from_static(b"au"), || 7);
        assert_eq!(&sent[..], b"au");
        s.facts.shared.take(framed(9), || 5);
        assert_eq!(s.facts().take_stamp_moves(), Some((2, 0.0, 0.0)));
    }

    /// `dc_sink` alone sends the record as the pump framed it, byte for byte:
    /// the stamp stays the encode end's, the clock is not read, and there is no
    /// move to report. Either way the take wakes the encode stage.
    #[tokio::test]
    async fn dc_sink_alone_sends_the_encode_end_s_stamp() {
        for lab in [false, true] {
            let (s, _rx) = sink(4);
            if lab {
                s.stamp_at_take();
            }
            let framed = Bytes::from(crate::peer::frame_video_bytes(b"p", false, 1_000));
            let (_, sent) = s.facts.shared.take(framed.clone(), || {
                assert!(lab, "dc_sink alone reads no clock at the take");
                2_000
            });
            assert_eq!(sent == framed, !lab);
            assert_eq!(s.facts().take_stamp_moves().is_some(), lab);
            tokio::time::timeout(Duration::from_secs(1), s.facts.shared.woke.notified())
                .await
                .expect("the take wakes the encode stage");
        }
    }

    /// One session's frames on the old path, or on the sink with `lab_send_wait`
    /// on or off: each frame encodes for `ENCODE`, then goes out in the time given,
    /// on a paused clock. The old path in `peer.rs`'s order: the pump waits at the
    /// mutex, stamps and hands over; the task holds the mutex through the send. The
    /// sink in [`run`]'s: the pump parks, encodes, stamps and hands over; the task
    /// takes, reads [`Shared::wait_from`], sends and keeps the end. Returns the
    /// heartbeat's window of `send_wait` and what the lab left out.
    async fn send_waits(
        lab: Option<bool>,
        sends: &'static [u64],
    ) -> (
        crate::media_inflight::SendWaitWindow,
        Option<(u64, f64, f64)>,
    ) {
        const ENCODE: Duration = Duration::from_millis(5);
        let now = || tokio::time::Instant::now().into_std();
        let wait = Arc::new(SendWait::default());
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        let mutex = Arc::new(Mutex::new(()));
        if lab == Some(true) {
            s.wait_from_free_wire();
        }
        let task = tokio::spawn({
            let (shared, wait, mutex) = (Arc::clone(&s.facts.shared), wait.clone(), mutex.clone());
            async move {
                let mut wire_free_at = None;
                for ms in sends {
                    let (_, stamped_at, _) = rx.recv().await.unwrap();
                    let held = match lab {
                        None => Some(mutex.lock().await),
                        Some(_) => {
                            shared.wake();
                            None
                        }
                    };
                    let wait_from = shared.wait_from(stamped_at, wire_free_at);
                    tokio::time::sleep(Duration::from_millis(*ms)).await;
                    wait.sent(wait_from, now());
                    drop(held);
                    wire_free_at = Some(now());
                }
            }
        });
        for _ in sends {
            if lab.is_some() {
                assert_eq!(s.ready().await, SinkState::Ready);
            }
            tokio::time::sleep(ENCODE).await;
            if lab.is_none() {
                drop(mutex.lock().await);
            }
            s.submit((0, now(), Bytes::from_static(b"au"))).unwrap();
        }
        task.await.unwrap();
        (wait.take(), s.facts().take_unwaited())
    }

    /// LAB ONLY (`lab_send_wait`) — on the same frames `send_wait` reads what the
    /// old path's does, frame count, sum and longest, where `dc_sink` alone holds
    /// each frame's wait behind the send before it: 60 ms sends that never reach the
    /// classifier's 100 ms on the old path do on the sink, and do not under the lab.
    #[tokio::test(start_paused = true)]
    async fn under_the_lab_path_send_wait_reads_what_the_old_path_s_does() {
        use crate::encode::pipe_state::SENDER_WAIT_MS;
        const SENDS: &[u64] = &[60, 60, 1, 70, 0, 60, 60, 60, 2, 2];
        let (old, none) = send_waits(None, SENDS).await;
        let (sink, off) = send_waits(Some(false), SENDS).await;
        let (lab, left_out) = send_waits(Some(true), SENDS).await;
        assert_eq!((none, off), (None, None), "off: nothing left out, no line");
        assert_eq!(lab, old, "the lab reads the old path's window");
        assert_eq!(old.sum_us, SENDS.iter().sum::<u64>() * 1000);
        assert!(old.ms().1 < SENDER_WAIT_MS && sink.ms().1 >= SENDER_WAIT_MS);
        // What the lab leaves out is the whole of the difference.
        let (n, avg_ms, max_ms) = left_out.expect("the lab says what it left out");
        assert_eq!(n, SENDS.len() as u64);
        let left_us = (avg_ms * n as f64 * 1000.0).round() as u64;
        assert_eq!(left_us, sink.sum_us - old.sum_us);
        assert_eq!(max_ms, 65.0, "a 70 ms send, less the 5 ms encode beside it");
    }

    /// LAB ONLY (`lab_send_wait`) — a frame that finds the wire free, and a
    /// session's first, start at their hand-over as on both paths; and the task
    /// gives [`send_one`] that start, the wire's end read once the send is over.
    #[test]
    fn a_frame_on_a_free_wire_starts_at_its_hand_over_and_the_task_uses_the_start() {
        let (s, _rx) = sink(4);
        let (shared, t0) = (&s.facts.shared, Instant::now());
        let t = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(shared.wait_from(t(1), Some(t(9))), t(1), "dc_sink alone");
        s.wait_from_free_wire();
        assert_eq!(shared.wait_from(t(1), None), t(1), "the first frame");
        assert_eq!(shared.wait_from(t(9), Some(t(4))), t(9), "a free wire");
        assert_eq!(shared.wait_from(t(1), Some(t(9))), t(9), "a busy one");
        assert_eq!(s.facts().take_unwaited(), Some((3, 8.0 / 3.0, 8.0)));

        let src = include_str!("media_sink.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        for line in [
            "        let wait_from = shared.wait_from(stamped_at, wire_free_at);\n        \
             send_one(&mut p, epoch, stamped_at, taken_at, wait_from, wire).await;\n        \
             wire_free_at = Some(Instant::now());\n",
            "            p.send_wait.sent(wait_from, done);\n",
        ] {
            assert_eq!(code.matches(line).count(), 1, "{line}");
        }
        assert_eq!(code.matches("p.send_wait.sent(").count(), 1);
    }

    /// FR-167 D37 — the fresh park ends at the send's end, not at the dequeue
    /// that ends `dc_sink`'s park; with nothing handed it does not wait.
    #[tokio::test]
    async fn the_fresh_park_waits_for_the_send_s_end_not_the_dequeue() {
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        s.wake_at_send_end();
        assert_eq!(s.wire_empty().await, SinkState::Ready, "nothing handed");
        // The pump's hand-over: the channel, then the ledger's add.
        s.submit(item(0)).unwrap();
        s.facts.inflight_bytes.fetch_add(2, Relaxed);
        let parked = tokio::spawn({
            let s = s.clone();
            async move { s.wire_empty().await }
        });
        tokio::task::yield_now().await;
        // The task's dequeue, and its wake.
        rx.recv().await.unwrap();
        s.facts.shared.wake();
        tokio::task::yield_now().await;
        assert_eq!(
            s.state(),
            SinkState::Ready,
            "nothing queued: dc_sink's park would end here"
        );
        assert!(!parked.is_finished(), "the frame is still on the wire");
        // The send's end: the ledger's release, then the wake.
        s.facts.inflight_bytes.fetch_sub(2, Relaxed);
        s.facts.shared.send_ended();
        assert_eq!(parked.await.unwrap(), SinkState::Ready);
    }

    /// FR-167 D37 — the fresh park ends when the task goes, a frame unsent.
    #[tokio::test]
    async fn the_fresh_park_ends_when_the_task_goes() {
        let (s, rx) = sink(4);
        s.wake_at_send_end();
        s.facts.inflight_bytes.fetch_add(2, Relaxed);
        let parked = tokio::spawn({
            let s = s.clone();
            async move { s.wire_empty().await }
        });
        tokio::task::yield_now().await;
        drop(rx);
        assert_eq!(parked.await.unwrap(), SinkState::Closed);
    }

    /// The sink's task in `run`'s order, with the wire a sleep of `send`: the
    /// dequeue, its wake, the send, the ledger's release (`send_one`'s last
    /// step), then [`Shared::send_ended`].
    async fn task_with_a_wire(
        shared: Arc<Shared>,
        inflight: Arc<AtomicUsize>,
        mut rx: mpsc::Receiver<Item>,
        send: Duration,
    ) {
        while let Some((_, _, wire)) = rx.recv().await {
            shared.wake();
            tokio::time::sleep(send).await;
            inflight.fetch_sub(wire.len(), Relaxed);
            shared.send_ended();
        }
    }

    /// R7's pump's order for `frames` frames: the park, then, under
    /// `fresh_park`, the wait for an empty wire, then the take, then the
    /// hand-over (`try_send`, then the ledger's add, as `peer.rs` hands over).
    /// Returns the bytes still unsent at each take, and each take's instant.
    async fn takes(s: &DcSink, fresh: bool, frames: usize) -> Vec<(usize, tokio::time::Instant)> {
        let mut out = Vec::new();
        for _ in 0..frames {
            assert_eq!(s.ready().await, SinkState::Ready);
            if fresh {
                assert_eq!(s.wire_empty().await, SinkState::Ready);
            }
            out.push((s.facts().inflight_bytes(), tokio::time::Instant::now()));
            let au = item(0);
            let len = au.2.len();
            s.submit(au).unwrap();
            s.facts.inflight_bytes.fetch_add(len, Relaxed);
        }
        out
    }

    /// FR-167 D37 — under `fresh_park` the next frame is taken only once the
    /// wire is empty, one whole send after the last; with `dc_sink` alone it is
    /// taken at the dequeue, the previous frame still on the wire, as before.
    #[tokio::test(start_paused = true)]
    async fn the_next_frame_is_taken_only_once_the_wire_is_empty() {
        const SEND: Duration = Duration::from_millis(400);
        for fresh in [false, true] {
            let (s, rx) = sink(4);
            s.facts.shared.publish(Some((true, true)));
            if fresh {
                s.wake_at_send_end();
            }
            let task = tokio::spawn(task_with_a_wire(
                Arc::clone(&s.facts.shared),
                Arc::clone(&s.facts.inflight_bytes),
                rx,
                SEND,
            ));
            let at = takes(&s, fresh, 5).await;
            if fresh {
                for (i, (unsent, _)) in at.iter().enumerate() {
                    assert_eq!(*unsent, 0, "frame {i} taken over an unsent frame");
                }
                for w in at.windows(2) {
                    assert!(w[1].1 - w[0].1 >= SEND, "a take inside a send");
                }
            } else {
                assert_eq!(at[0].0, 0, "the first frame finds an empty wire");
                for (i, (unsent, _)) in at.iter().enumerate().skip(1) {
                    assert_eq!(*unsent, 2, "frame {i}: dc_sink's park ends at the dequeue");
                }
                assert!(
                    at[1].1 - at[0].1 < SEND,
                    "the second take overlaps the first send"
                );
            }
            drop(s);
            task.await.unwrap();
        }
    }

    /// `send_wait` runs from the stamp and contains the queue wait; the
    /// frame's own send runs from the dequeue (FR-35's inputs, D26's table).
    #[test]
    fn the_wait_runs_from_the_stamp_and_the_own_send_from_the_dequeue() {
        let stamped = Instant::now();
        let taken = stamped + Duration::from_millis(40);
        let done = taken + Duration::from_millis(25);
        let m = Measured::of(stamped, taken, done);
        assert_eq!(m.wait_us, 65_000);
        assert_eq!(m.own_us, 25_000);
        // A clock that moved under us reads 0, never wraps.
        assert_eq!(Measured::of(done, done, taken).own_us, 0);
    }

    /// The head's age runs from its stamp, and nothing on the wire is `None`.
    #[test]
    fn the_head_age_runs_from_the_stamp() {
        let (f, _rx) = facts(4);
        assert_eq!(f.head_age(Instant::now()), None);
        let stamped = f.head_epoch + Duration::from_millis(10);
        let us = stamped.saturating_duration_since(f.head_epoch).as_micros() as u64 + 1;
        f.head_stamp_us.store(us, Relaxed);
        let age = f.head_age(stamped + Duration::from_millis(30)).unwrap();
        assert_eq!(age, Duration::from_millis(30));
    }

    /// FR-135 R8 part 2 (#5004) — the VP9-444 loop's watermark is the sink's
    /// fact: over it `submit` refuses `Full` without queueing and counts it
    /// apart from the channel's own `Full`; at or under it, or with none set
    /// (the FFmpeg loop's 0), the access unit is taken as before.
    #[test]
    fn the_watermark_refuses_full_over_it_and_counts_apart() {
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        // None set: whatever the buffer holds, taken.
        s.facts.shared.buffered.store(8 << 20, Relaxed);
        s.submit(item(0)).unwrap();
        assert!(rx.try_recv().is_ok());
        assert_eq!(s.facts().watermark_sheds(), 0);
        // Set: over it is Full, queued nothing, counted.
        s.set_watermark(256 * 1024);
        s.facts.shared.buffered.store(256 * 1024 + 1, Relaxed);
        assert!(matches!(s.submit(item(0)), Err(Rejected::Full(_))));
        assert!(rx.try_recv().is_err(), "a watermark shed queues nothing");
        assert_eq!(s.facts().watermark_sheds(), 1);
        assert_eq!(s.state(), SinkState::Ready, "the watermark is no park");
        // At the mark (the old pump's `buffered > dc_buffered_high`): taken.
        s.facts.shared.buffered.store(256 * 1024, Relaxed);
        s.submit(item(0)).unwrap();
        assert!(rx.try_recv().is_ok());
        // The channel's own Full is not a watermark shed.
        let (s, _rx) = sink(1);
        s.facts.shared.publish(Some((true, true)));
        s.submit(item(0)).unwrap();
        assert!(matches!(s.submit(item(0)), Err(Rejected::Full(_))));
        assert_eq!(s.facts().watermark_sheds(), 0);
        // Cleared (the budget acts): over the old mark, taken.
        let (s, mut rx) = sink(4);
        s.facts.shared.publish(Some((true, true)));
        s.set_watermark(1024);
        s.facts.shared.buffered.store(4096, Relaxed);
        assert!(s.submit(item(0)).is_err());
        s.set_watermark(0);
        s.submit(item(0)).unwrap();
        assert!(rx.try_recv().is_ok());
    }
}
