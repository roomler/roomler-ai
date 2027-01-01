//! roomler (#5424): loss recovery that does not wait for T3-rtx, off unless
//! the caller sets `Config::loss_recovery`.
//!
//! Upstream sends a lost chunk again once, at its third miss report. A copy
//! that is lost as well, and a loss that too few packets follow to report it
//! three times, are repaired only by T3-rtx, whose least is 1 s and whose
//! expiry cuts the window to one packet. On a direct path that loses 5 to 8 %
//! of its packets that froze a remote desktop 15 to 19 times a minute. With
//! this on:
//!
//! - **Loss by time** (RFC 8985, RACK). A chunk is lost once one sent later
//!   was delivered and the reordering window has passed. It counts from a
//!   chunk's LAST transmission, so a copy that is lost is found as its first
//!   was. It stands in for the count of three misses.
//! - **A probe** (RFC 8985 §7), for a loss that nothing sent later can show.
//!   It repeats at twice the wait, as QUIC's does (RFC 9002 §6.2), while its
//!   wait is under T3-rtx's least, and is armed only for [`ARMED_FOR`] after a
//!   loss. A path that holds packets and loses none sees no probe.
//! - **The I bit** (RFC 7053) while the window is small and on a burst's last
//!   packets: a SACK the peer holds back up to 200 ms reads as a loss.
//! - **A cut is taken back** where every loss behind it proves false: the peer
//!   reports each copy as a chunk it had already (RFC 3708 §3; Linux does the
//!   same on a D-SACK). A path that only reorders packets would otherwise lose
//!   half its window for a packet that was late.
//! - **T3-rtx** starts again when the first chunk out is sent again (RFC 9260
//!   §7.2.4), an expiry that lost the race with its own stop does nothing, and
//!   the first timeout comes from the handshake's round trip.
//! - As a receiver, a chunk that came twice is reported and acknowledged at
//!   once (RFC 9260 §6.2), which is how a sender learns that it repaired what
//!   was not lost.
//!
//! T3-rtx's least stays 1 s: a lower one resends without cause on every path
//! that holds its packets longer than that, and cuts the window each time.
//!
//! Off, nothing here runs: every byte and every timer is as before.

use std::time::Duration;

use super::*;

/// The reordering window is the least round trip over this (RFC 8985 §6.2).
const WINDOW_PART: u32 = 4;
/// Chunks acknowledged above a hole that close the window (RFC 8985's
/// DupThresh), until the path is seen to reorder.
const MISSES: usize = 3;
/// The recoveries a wider window outlasts (RFC 8985 §6.2).
const KEPT: u32 = 16;
/// The span of each half of the windowed least round trip.
const HALF: Duration = Duration::from_secs(30);
/// How long a loss arms the probe.
const ARMED_FOR: Duration = Duration::from_secs(60);
/// The least a probe waits: under a frame, over a LAN's round trip and most
/// timers' tick.
const PROBE_LEAST: Duration = Duration::from_millis(10);
/// A peer's delayed SACK (RFC 9260 §6.2), which a lone packet that did not
/// ask for one may wait out.
const DELAYED_SACK: Duration = Duration::from_millis(200);
/// Every packet asks for its SACK under a window of this many, as dcSCTP's do.
const SMALL_WINDOW: u32 = 10;
/// The last packets before the queue runs dry ask for theirs.
const NEAR_TAIL: u32 = 4;
/// Reports of a chunk received twice in one SACK, 4 B each.
const MOST_DUPLICATES: usize = 20;
/// The copies a cut may wait for, 4 B each: a recovery with more is no matter
/// of a few late packets.
const MOST_COPIES: usize = 64;
/// The longest handshake round trip that sets the first timeout: at three
/// times it, that timeout is no longer than `RTO_INITIAL`.
const HANDSHAKE_MOST: Duration = Duration::from_millis(RTO_INITIAL / 3);

/// A chunk that a SACK newly acknowledged.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Acked {
    pub(crate) tsn: u32,
    pub(crate) sent_at: Instant,
    pub(crate) nsent: u32,
}

/// A recovery's first cut, kept while every loss since may still prove false.
#[derive(Debug)]
struct Undo {
    /// The windows and the last cut, as they were before it.
    cwnd: u32,
    ssthresh: u32,
    cut_at: Option<Instant>,
    /// The chunks found lost since.
    lost: u64,
    /// The copies sent since, and those of the chunks out before it, each until
    /// the peer reports it had the chunk; and when the last of them left, or
    /// the cut was made.
    copies: Vec<u32>,
    at: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct LossRecovery {
    on: bool,

    /// The smoothed round trip and its variation, ms: from every SACK, where
    /// `RtoManager` keeps whole ones, one a round trip.
    srtt: f64,
    var: f64,
    /// Both come from the handshake: the first DATA sample replaces them.
    from_handshake: bool,
    /// The handshake packet not yet answered: when it went, and whether once.
    handshake: Option<(Instant, bool)>,
    /// The least round trip of this half and of the one before it.
    half: Option<Instant>,
    least: [Option<Duration>; 2],

    /// What the SACK under way acknowledged; its room is kept.
    acked: Vec<Acked>,
    /// RFC 8985's RACK.segment and RACK.rtt: the delivered chunk that was sent
    /// last, when, and its round trip.
    newest: Option<(Instant, u32)>,
    rtt: Duration,
    /// The highest TSN delivered, and whether one below it, sent once, came
    /// after it.
    highest: Option<u32>,
    reordered: bool,
    /// The window's extra parts, the recoveries they last, and the TSN that
    /// ends the round trip that last added one.
    wider: u32,
    kept: u32,
    dup_round: Option<u32>,

    /// The last loss found by time, and the last cut of the window.
    lost_at: Option<Instant>,
    cut_at: Option<Instant>,
    /// When a chunk not yet overdue will be, and when to probe.
    look_at: Option<Instant>,
    probe_at: Option<Instant>,
    /// The cut that may be taken back.
    undo: Option<Undo>,
    /// Copies sent, and chunks the peer reports it received twice.
    copies_sent: u64,
    twice: u64,
    /// Probes since the last chunk was acknowledged.
    probes: u32,
    /// The last chunk sent asked for its SACK.
    asked: bool,
    /// A probe that sent chunks again: one of them, and the highest TSN out.
    probed: Option<(u32, u32)>,
    /// One new chunk, and one packet of chunks sent again, may pass the window.
    one_new: bool,
    one_again: bool,

    /// T3-rtx expired, and what it marked has not been sent yet.
    pub(crate) t3_sends: bool,
    /// This gather sent DATA; it sent the first chunk out again.
    pub(crate) sent: bool,
    first_again: bool,
}

impl LossRecovery {
    pub(crate) fn new(on: bool) -> Self {
        Self {
            on,
            ..Self::default()
        }
    }

    pub(crate) fn on(&self) -> bool {
        self.on
    }

    /// An INIT or a COOKIE ECHO goes out, the first time or again.
    pub(crate) fn on_handshake_sent(&mut self) {
        if self.on {
            self.handshake = Some((Instant::now(), self.handshake.is_none()));
        }
    }

    /// Its answer: the round trip, when the packet went once (Karn) and it is
    /// short enough to bring the first timeout forward.
    pub(crate) fn on_handshake_answered(&mut self) -> Option<Duration> {
        let (at, true) = self.handshake.take()? else {
            return None;
        };
        let rtt = at.elapsed();
        if rtt > HANDSHAKE_MOST {
            return None;
        }
        self.smooth(rtt);
        self.from_handshake = true;
        Some(rtt)
    }

    /// The first DATA sample is here: what the handshake measured goes.
    /// Whether there was any.
    pub(crate) fn forget_handshake(&mut self) -> bool {
        if self.from_handshake {
            (self.srtt, self.var) = (0.0, 0.0);
        }
        std::mem::take(&mut self.from_handshake)
    }

    pub(crate) fn note_acked(&mut self, c: &ChunkPayloadData) {
        if self.on {
            self.acked.push(Acked {
                tsn: c.tsn,
                sent_at: c.sent_at,
                nsent: c.nsent,
            });
        }
    }

    fn smooth(&mut self, rtt: Duration) {
        let ms = rtt.as_secs_f64() * 1e3;
        if self.srtt == 0.0 {
            (self.srtt, self.var) = (ms, ms / 2.0);
        } else {
            self.var = 0.75 * self.var + 0.25 * (self.srtt - ms).abs();
            self.srtt = 0.875 * self.srtt + 0.125 * ms;
        }
    }

    fn least_rtt(&self) -> Duration {
        let least = self.least.iter().flatten().min();
        least.copied().unwrap_or_default()
    }

    /// RFC 8985 §6.2, steps 1 to 3, over what this SACK acknowledged.
    fn on_acked(&mut self, now: Instant, acked: &[Acked]) {
        let once = acked.iter().filter(|a| a.nsent == 1);
        if let Some(a) = once.max_by_key(|a| a.sent_at) {
            let rtt = now.saturating_duration_since(a.sent_at);
            self.smooth(rtt);
            if self.half.is_none_or(|h| now - h >= HALF) {
                self.half = Some(now);
                self.least = [None, self.least[0]];
            }
            self.least[0] = Some(self.least[0].map_or(rtt, |l| l.min(rtt)));
        }
        let least = self.least_rtt();
        for a in acked {
            self.reordered |= a.nsent == 1 && self.highest.is_some_and(|h| sna32lt(a.tsn, h));
            if self.highest.is_none_or(|h| sna32gt(a.tsn, h)) {
                self.highest = Some(a.tsn);
            }
            let rtt = now.saturating_duration_since(a.sent_at);
            if a.nsent > 1 && rtt < least {
                continue; // It answers an earlier copy.
            }
            if self
                .newest
                .is_none_or(|n| sent_after((a.sent_at, a.tsn), n))
            {
                self.newest = Some((a.sent_at, a.tsn));
                self.rtt = rtt;
            }
        }
        if !acked.is_empty() {
            self.probes = 0;
        }
    }

    /// RFC 8985 §6.2, step 4: a chunk reported twice was not lost, so the
    /// window widens, once a round trip.
    fn on_duplicates(&mut self, any: bool, cumulative: u32, next: u32) {
        if self.dup_round.is_some_and(|r| sna32gte(cumulative, r)) {
            self.dup_round = None;
        }
        if any && self.dup_round.is_none() {
            self.dup_round = Some(next);
            self.wider += 1;
            self.kept = KEPT;
        }
    }

    /// A chunk goes again: a copy the cut waits for.
    fn note_copy(&mut self, tsn: u32, now: Instant) {
        self.copies_sent += 1;
        if let Some(u) = &mut self.undo {
            u.copies.push(tsn);
            u.at = now;
            if u.copies.len() > MOST_COPIES {
                self.undo = None;
            }
        }
    }

    /// The peer had `tsn` before one of its copies came. One copy each: where
    /// two were sent and one is reported, the other repaired a loss.
    fn strike_copy(&mut self, tsn: u32) {
        if let Some(u) = &mut self.undo {
            if let Some(i) = u.copies.iter().position(|&c| c == tsn) {
                u.copies.swap_remove(i);
            }
        }
    }

    /// Nothing gives the last cut back any more: T3-rtx expired, a probe
    /// repaired a loss, a lost chunk was given up, so that no report will say
    /// whether it came, or the windows were written from outside.
    pub(crate) fn keep_the_cut(&mut self) {
        self.undo = None;
    }

    /// RFC 8985's RACK_update_reo_wnd: how long after its round trip an
    /// overtaken chunk may still be only late. `acked`: the chunks
    /// acknowledged above a hole.
    fn window(&self, recovering: bool, acked: usize) -> Duration {
        if !self.reordered && (recovering || acked >= MISSES) {
            return Duration::ZERO;
        }
        (self.least_rtt() / WINDOW_PART)
            .saturating_mul(self.wider.saturating_add(1))
            .min(Duration::from_secs_f64(self.srtt / 1e3))
    }

    /// How long nothing may be heard before the probe goes; `None` once
    /// T3-rtx comes first.
    fn probe_wait(&self, lone: bool) -> Option<Duration> {
        if self.srtt == 0.0 {
            return None;
        }
        let ms = (2.0 * self.srtt).max(self.srtt + 4.0 * self.var);
        let mut wait = Duration::from_secs_f64(ms / 1e3).max(PROBE_LEAST);
        if lone && !self.asked {
            wait += DELAYED_SACK;
        }
        let wait = wait.saturating_mul(1 << self.probes.min(10));
        (wait < Duration::from_millis(RTO_MIN)).then_some(wait)
    }
}

/// Whether the transmission `a` left after `b`: each its instant and its TSN.
fn sent_after(a: (Instant, u32), b: (Instant, u32)) -> bool {
    a.0 > b.0 || (a.0 == b.0 && sna32gt(a.1, b.1))
}

impl AssociationInternal {
    /// The peer answered this side's INIT or COOKIE ECHO.
    pub(crate) fn on_handshake_answered(&mut self) {
        if let Some(rtt) = self.recovery.on_handshake_answered() {
            self.rto_mgr.set_new_rtt(rtt.as_millis() as u64);
        }
    }

    /// When the write loop must look again; never while this is off, or while
    /// nothing is in flight.
    pub(crate) fn recovery_wake(&self) -> Option<Instant> {
        let r = &self.recovery;
        r.look_at.into_iter().chain(r.probe_at).min()
    }

    /// The end of a SACK's processing, after the windows moved, in the place
    /// of `process_fast_retransmission`.
    pub(crate) fn recover_with_sack(&mut self, d: &ChunkSelectiveAck) {
        let now = Instant::now();
        let twice = &d.duplicate_tsn;
        let cumulative = self.cumulative_tsn_ack_point;
        let r = &mut self.recovery;
        let mut acked = std::mem::take(&mut r.acked);
        r.on_acked(now, &acked);
        for a in &acked {
            self.limit.note(a.sent_at, false); // roomler (#5485)
        }
        acked.clear();
        r.acked = acked;
        r.on_duplicates(!twice.is_empty(), cumulative, self.my_next_tsn);
        r.twice += twice.len() as u64;
        for &tsn in twice {
            r.strike_copy(tsn);
        }
        self.pending_queue
            .gauges()
            .on_reported_twice(twice.len() as u64);
        self.limit.note_twice(twice.len() as u32); // roomler (#5485)

        // RFC 8985 §7.4.2: a probe's copy that no SACK reports twice repaired
        // a loss, which counts and cuts the window as any other does.
        if let Some((copy, end)) = self.recovery.probed {
            if twice.contains(&copy) {
                self.recovery.probed = None;
            } else if sna32gt(cumulative, end) {
                self.recovery.probed = None;
                self.recovery.keep_the_cut();
                self.pending_queue.gauges().on_lost_by_time(1, 0);
                if !self.in_fast_recovery {
                    self.cut(now);
                }
            }
        }
        self.take_back_the_cut();
        self.find_losses(now);
        self.judge_the_rate(now); // roomler (#5485)
        self.arm_probe(now);
        // The write loop's wait was for the timers as they were.
        self.awake_write_loop();
    }

    /// The window's cut for a loss (RFC 9260 §7.2.3), which never raises it.
    /// It answers for the loss a probe is repairing too.
    fn cut(&mut self, now: Instant) {
        self.recovery.cut_at = Some(now);
        self.recovery.probed = None;
        self.ssthresh = std::cmp::max(self.cwnd / 2, 4 * self.mtu);
        self.cwnd = std::cmp::min(self.cwnd, self.ssthresh);
        self.partial_bytes_acked = 0;
    }

    /// Every loss since a recovery's first cut was false: what the cut took is
    /// given back, never lower than it stands, and the recovery is over. A
    /// chunk still to be sent again is a loss nothing has judged yet. And with
    /// more reports than copies the path itself sends packets twice, so a
    /// report proves nothing (RFC 3708 §3, A.4). Asked at a SACK, since nothing
    /// else clears a copy, and before the losses that SACK shows: they are no
    /// part of a cut it takes back, and have one of their own.
    fn take_back_the_cut(&mut self) {
        let r = &mut self.recovery;
        if self.inflight_queue.n_marked_bytes() > 0 || r.twice > r.copies_sent {
            return;
        }
        let Some(u) = r.undo.take_if(|u| u.copies.is_empty()) else {
            return;
        };
        r.cut_at = u.cut_at;
        self.cwnd = self.cwnd.max(u.cwnd);
        self.ssthresh = self.ssthresh.max(u.ssthresh);
        self.in_fast_recovery = false;
        self.pending_queue.gauges().on_cut_taken_back(u.lost);
    }

    /// RFC 8985's RACK_detect_loss: marks each chunk that a delivered one
    /// overtook by more than the window, and says when to look again.
    fn find_losses(&mut self, now: Instant) {
        self.recovery.look_at = None;
        let Some(newest) = self.recovery.newest else {
            return;
        };
        let r = &self.recovery;
        let wait = r.rtt + r.window(self.in_fast_recovery, self.inflight_queue.n_acked());
        let cut_at = r.cut_at;
        let (mut lost, mut again, mut cut) = (0, 0, false);
        let mut look: Option<Instant> = None;
        let mut next = self.cumulative_tsn_ack_point.wrapping_add(1);
        while let Some(c) = self.inflight_queue.get(next) {
            let tsn = next;
            next = next.wrapping_add(1);
            if !sent_after(newest, (c.sent_at, tsn)) {
                if c.nsent == 1 {
                    break; // And so was every chunk after it.
                }
                continue;
            }
            if c.acked || c.retransmit || c.abandoned() || self.never_sent_again(c) {
                continue;
            }
            let due = c.sent_at + wait;
            if due > now {
                look = Some(look.map_or(due, |l| l.min(due)));
                continue;
            }
            // One cut for all that left before it, so at most one a round
            // trip; a copy that left after it and is lost too is a new sign of
            // congestion (RFC 5681 §4.3, RFC 9002 §7.3.1).
            cut |= cut_at.is_none_or(|at| c.sent_at >= at);
            again += u64::from(c.nsent > 1);
            lost += 1;
            self.limit.note(c.sent_at, true); // roomler (#5485)
            self.inflight_queue.mark_to_retransmit(tsn);
            self.stats.inc_fast_retrans();
        }
        self.recovery.look_at = look;
        if lost == 0 {
            return;
        }
        self.pending_queue.gauges().on_lost_by_time(lost, again);
        self.recovery.lost_at = Some(now);
        // The first packet sent again does not wait for the window (RFC 9260
        // §7.2.4).
        self.recovery.one_again = true;
        if cut {
            if !self.in_fast_recovery {
                self.keep_what_a_cut_takes(now);
                let r = &mut self.recovery;
                r.kept = r.kept.saturating_sub(1);
                if r.kept == 0 {
                    r.wider = 0;
                }
            }
            self.in_fast_recovery = true;
            self.fast_recover_exit_point = self.my_next_tsn.wrapping_sub(1);
            self.cut(now);
        }
        if let Some(u) = &mut self.recovery.undo {
            u.lost += lost;
        }
    }

    /// Before a recovery's first cut: what it takes, to be given back if the
    /// loss proves false. Where the reports of an earlier recovery's copies
    /// may still come, a round trip and what reordering adds to it, both are
    /// one, and what that one kept stands.
    ///
    /// A chunk still out may have gone again before the cut, and be lost once
    /// more after it: each such copy waits for its report too. One whose report
    /// came before the cut waits in vain, and the cut stands.
    fn keep_what_a_cut_takes(&mut self, now: Instant) {
        let r = &mut self.recovery;
        let due = Duration::from_secs_f64(2.0 * r.srtt / 1e3);
        if r.undo.as_ref().is_some_and(|u| now - u.at <= due) {
            return;
        }
        // The cut is for the loss a probe repairs too. Of a probe not judged yet
        // whose chunk the cumulative point passed, the queue holds no copy.
        let queue = &self.inflight_queue;
        let passed = r.probed.is_some_and(|p| queue.get(p.0).is_none());
        let copies = queue.copies(MOST_COPIES + 1);
        r.undo = (!passed && copies.len() <= MOST_COPIES).then_some(Undo {
            cwnd: self.cwnd,
            ssthresh: self.ssthresh,
            cut_at: r.cut_at,
            lost: 0,
            copies,
            at: now,
        });
    }

    /// A deadline stream's chunk is abandoned on loss, never sent again.
    fn never_sent_again(&self, c: &ChunkPayloadData) -> bool {
        self.deadline_marked && abandons_on_loss(&self.streams, self.use_forward_tsn, c)
    }

    /// The probe's timer, from the newest send or SACK.
    fn arm_probe(&mut self, now: Instant) {
        let out = self.inflight_queue.get_num_bytes();
        let r = &mut self.recovery;
        let armed =
            out > 0 && r.look_at.is_none() && r.lost_at.is_some_and(|at| now - at <= ARMED_FOR);
        let lone = out <= self.max_payload_size as usize;
        r.probe_at = armed
            .then(|| r.probe_wait(lone))
            .flatten()
            .map(|wait| now + wait);
    }

    /// At the start of a send: the timers that came due. Each is spent or set
    /// to a later instant, so the write loop never spins on one.
    pub(crate) fn recovery_due(&mut self) {
        let now = Instant::now();
        if self.recovery.look_at.is_some_and(|at| at <= now) {
            self.find_losses(now);
            self.arm_probe(now);
            self.store_gauges();
        }
        if self.recovery.probe_at.is_some_and(|at| at <= now) {
            self.recovery.probe_at = None;
            // With nothing to send, the next probe waits for a send or a SACK.
            if self.probe() {
                self.arm_probe(now);
            }
        }
    }

    /// One probe: something for the peer to acknowledge. Whether there was.
    fn probe(&mut self) -> bool {
        // What is marked already waits only for room.
        if self.inflight_queue.n_marked_bytes() > 0 {
            self.recovery.one_again = true;
        } else if self
            .pending_queue
            .peek()
            .is_some_and(|c| c.user_data.len() as u32 <= self.rwnd)
        {
            // New data, and nothing goes twice.
            self.recovery.one_new = true;
        } else if !self.probe_with_old_data() {
            return false;
        }
        self.recovery.probes += 1;
        self.pending_queue.gauges().on_probe();
        true
    }

    /// Marks one packet's worth of what is out: the highest TSNs, whose SACK
    /// shows every hole below them; where a SACK shows a hole already, the
    /// lowest, which the stream waits for.
    fn probe_with_old_data(&mut self) -> bool {
        let holes = self.inflight_queue.n_acked() > 0;
        let first = self.cumulative_tsn_ack_point.wrapping_add(1);
        let out = self.my_next_tsn.wrapping_sub(first);
        let mut room = self.mtu - COMMON_HEADER_SIZE;
        let mut copy = None;
        for i in 0..out {
            let tsn = first.wrapping_add(if holes { i } else { out - 1 - i });
            let Some(c) = self.inflight_queue.get(tsn) else {
                continue;
            };
            if c.acked || c.abandoned() || self.never_sent_again(c) {
                continue;
            }
            let size = data_chunk_wire_size(c.user_data.len());
            if size > room {
                break;
            }
            room -= size;
            copy.get_or_insert(tsn);
            self.inflight_queue.mark_to_retransmit(tsn);
        }
        let Some(copy) = copy else {
            return false;
        };
        self.recovery.one_again = true;
        self.recovery.probed = Some((copy, self.my_next_tsn.wrapping_sub(1)));
        true
    }

    /// Whether a new chunk may pass the window: a probe's one.
    pub(crate) fn may_pass_the_window(&self) -> bool {
        self.recovery.one_new
    }

    /// It passed: the next waits.
    pub(crate) fn passed_the_window(&mut self) {
        self.recovery.one_new = false;
    }

    /// Asks the peer to acknowledge these new chunks at once, where no packet
    /// after them would bring their SACK.
    pub(crate) fn ask_for_sacks(&mut self, chunks: &mut [ChunkPayloadData]) {
        if !self.recovery.on {
            return;
        }
        let small = self.cwnd < SMALL_WINDOW * self.mtu;
        let mut behind = self.pending_queue.get_num_bytes();
        for c in chunks.iter_mut().rev() {
            if !small && behind >= (NEAR_TAIL * self.mtu) as usize {
                break;
            }
            c.immediate_sack = true;
            // A writer queues first and counts then, so for a moment the count
            // can be under what was taken, and wraps.
            behind = behind.saturating_add(c.user_data.len());
        }
        if let Some(c) = chunks.last() {
            self.recovery.asked = c.immediate_sack;
            self.recovery.sent = true;
        }
    }

    /// The bytes that may be sent again now: what the window leaves beside the
    /// chunks still on their way (RFC 6675's pipe), and one packet past it
    /// where a loss was just found, a probe is due or T3-rtx expired. Counted
    /// in user data, as the window is, so of small chunks it is a packet or two.
    pub(crate) fn room_to_send_again(&mut self) -> u32 {
        if !self.recovery.on {
            return std::cmp::min(self.cwnd, self.rwnd);
        }
        if self.inflight_queue.n_marked_bytes() == 0 {
            return 0;
        }
        let pipe = self.inflight_queue.n_bytes_on_their_way();
        let mut room = self.cwnd.saturating_sub(pipe as u32);
        if std::mem::take(&mut self.recovery.one_again) {
            room = room.max(self.max_payload_size);
        }
        room.min(self.rwnd.max(self.max_payload_size))
    }

    /// `c`, the first chunk out where `first`, is sent again now.
    pub(crate) fn on_sent_again(
        recovery: &mut LossRecovery,
        c: &mut ChunkPayloadData,
        first: bool,
    ) {
        c.sent_at = Instant::now();
        if recovery.on {
            recovery.note_copy(c.tsn, c.sent_at);
            c.immediate_sack = true;
            recovery.asked = true;
            recovery.sent = true;
            recovery.first_again |= first && !recovery.t3_sends;
        }
    }

    /// At the end of a send.
    pub(crate) async fn recovery_after_send(&mut self) {
        let r = &mut self.recovery;
        if !r.on {
            return;
        }
        // The next send's, where the rate held it (#5485).
        r.one_new &= self.limit.wake().is_some();
        r.t3_sends = false;
        // RFC 9260 §7.2.4, rule 4: T3-rtx starts again with the first chunk
        // out, or it would expire before that copy's answer. Not at its own
        // expiry, whose doubled wait already runs.
        if std::mem::take(&mut r.first_again) {
            if let Some(t3rtx) = &self.t3rtx {
                t3rtx.stop().await;
                t3rtx.start(self.rto_mgr.get_rto()).await;
            }
        }
        if std::mem::take(&mut self.recovery.sent) {
            self.arm_probe(Instant::now());
        }
    }

    /// T3-rtx expired and cut the window. One packet goes whatever is out (RFC
    /// 9260 §6.3.3, E3).
    pub(crate) fn recovery_on_t3(&mut self) {
        self.recovery.t3_sends = true;
        self.recovery.one_again = true;
        self.recovery.probed = None;
        self.recovery.keep_the_cut();
    }

    /// As a receiver: a chunk that came before, for the next SACK's report,
    /// which goes at once (RFC 9260 §6.2). Upstream reports none.
    pub(crate) fn on_received_twice(&mut self, tsn: u32) -> bool {
        if !self.recovery.on {
            return false;
        }
        if self.payload_queue.dup_tsn.len() < MOST_DUPLICATES {
            self.payload_queue.dup_tsn.push(tsn);
        }
        true
    }
}

#[cfg(test)]
#[path = "recovery_test.rs"]
pub(crate) mod recovery_test;
