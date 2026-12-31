// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5466 — the rules one at a time, and the arcs: a person's screen through the
//! real [`RateGovernor`], a send task and SCTP's queue of 128 KiB onto a path
//! that carries so much and loses nothing, on a clock the test turns.

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::encode::area_min_bitrate_bps;
use crate::encode::controller::{DEFER_MOTION_MIN_BYTES, DEFER_QUIET, OpenerGrace};
use crate::encode::governor::{GateSkip, GovernorFlags, RateGovernor, WindowSenderStats};
use crate::encode::rate_profile as rp;
use crate::encode::viewer_rate::pack_age;

/// SCTP's queue as the test moves it.
#[derive(Default)]
struct Moved {
    written: AtomicU64,
    sent: AtomicU64,
    /// Of what was sent, how much the far end has not acknowledged.
    out: AtomicU64,
    /// What the last acknowledgement took, ms.
    delay: AtomicU64,
}

impl Queue for Arc<Moved> {
    fn written(&self) -> u64 {
        self.written.load(Relaxed)
    }
    fn sent(&self) -> u64 {
        self.sent.load(Relaxed)
    }
    fn acked(&self) -> u64 {
        self.sent.load(Relaxed) - self.out.load(Relaxed)
    }
    fn out(&self) -> bool {
        Queue::written(self) > Queue::acked(self)
    }
    fn delay(&self) -> Option<Duration> {
        Some(ms(self.delay.load(Relaxed)))
    }
}

fn on(queue: &Arc<Moved>, goodput: GoodputSink) -> Waiting {
    let queue = Arc::clone(queue);
    Waiting::on(move || Some(Box::new(Arc::clone(&queue))), goodput)
}

/// With no association to ask: a frame's wait ends where SCTP takes it.
fn alone() -> Waiting {
    Waiting::on(|| None, GoodputSink::default())
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The gate shuts on what waits behind the frame being written, once that one
/// has waited too.
#[test]
fn what_waits_behind_the_frame_on_the_wire_shuts_the_gate() {
    let t0 = Instant::now();
    let w = alone();
    let frame = w.writing(30_000, t0);
    assert!(
        !w.shuts(50_000, 16_384, 150, t0 + ms(149)),
        "not for 150 ms"
    );
    assert!(w.shuts(50_000, 16_384, 150, t0 + ms(150)));
    assert!(!w.shuts(50_000, 20_001, 150, t0 + ms(150)), "less waits");
    // SCTP took it, or its send task gave it up: no frame waits before those.
    frame.taken();
    assert!(!w.shuts(20_000, 16_384, 150, t0 + ms(900)));
}

/// One picture alone never shuts the gate, however large and however long it
/// takes: FR-74 P1's fault was one text frame of 47 KB that did.
#[test]
fn the_frame_that_is_leaving_never_shuts_the_gate() {
    let t0 = Instant::now();
    let w = alone();
    let _frame = w.writing(300_000, t0);
    assert!(!w.shuts(300_000, 16_384, 150, t0 + ms(2_000)));
    assert_eq!(
        w.take_window().ms,
        2_000,
        "but it is told how long it waited"
    );
}

/// SCTP took `len` bytes of a frame handed over `at`.
fn takes(w: &Waiting, q: &Moved, len: usize, at: Instant) {
    let frame = w.writing(len, at);
    q.written.fetch_add(len as u64, Relaxed);
    frame.taken();
}

/// A frame waits until SCTP has sent it, not until SCTP took it, and the gate
/// shuts on what waits behind it.
#[test]
fn a_frame_waits_until_sctp_has_sent_it() {
    let (q, t0) = (Arc::default(), Instant::now());
    let w = on(&q, GoodputSink::default());
    takes(&w, &q, 30_000, t0);
    takes(&w, &q, 20_000, t0 + ms(40));
    assert!(!w.shuts(0, 16_384, 150, t0 + ms(149)), "not for 150 ms yet");
    assert!(w.shuts(0, 16_384, 150, t0 + ms(150)));
    q.sent.store(29_999, Relaxed);
    assert!(w.shuts(0, 16_384, 150, t0 + ms(150)), "one byte is left");
    // The first is out: the second is the one that leaves, with none behind.
    q.sent.store(30_000, Relaxed);
    assert!(!w.shuts(0, 16_384, 150, t0 + ms(500)));
    // What the agent holds itself is behind it.
    assert!(w.shuts(16_384, 16_384, 150, t0 + ms(500)));
    q.sent.store(50_000, Relaxed);
    assert!(!w.shuts(16_384, 16_384, 150, t0 + ms(500)), "none waits");
    drop(w.writing(9_000, t0));
    assert!(!w.shuts(20_000, 16_384, 150, t0 + ms(900)), "given up");
}

/// The oldest frame is the one that leaves, also while the next is written: the
/// wait is that one's, and the next one's bytes are behind it.
#[test]
fn the_oldest_frame_is_the_one_that_leaves() {
    let (q, t0) = (Arc::default(), Instant::now());
    let w = on(&q, GoodputSink::default());
    takes(&w, &q, 30_000, t0);
    let _next = w.writing(20_000, t0 + ms(100));
    assert!(w.shuts(20_000, 16_384, 150, t0 + ms(150)));
    assert!(!w.shuts(20_000, 20_001, 150, t0 + ms(150)));
}

/// What another stream has in SCTP's queue, a file's bytes, is not counted: no
/// picture left unmade makes it less.
#[test]
fn a_file_on_its_way_does_not_shut_the_gate() {
    let (q, t0) = (Arc::<Moved>::default(), Instant::now());
    let w = on(&q, GoodputSink::default());
    q.written.store(120_000, Relaxed);
    takes(&w, &q, 2_000, t0);
    takes(&w, &q, 2_000, t0 + ms(33));
    assert!(!w.shuts(0, 16_384, 150, t0 + ms(800)));
    assert_eq!(w.take_window().ms, 800, "but it is told how long it waited");
}

/// Four frames of 10 KB in SCTP's queue that leave 50 ms apart, the gate shut
/// by them, and each time `grows` more of it only fills the way: what the gate
/// reads of the path. `before` changes the queue first, and `at` is what happens
/// when the second is out.
fn read(
    budget: usize,
    grows: u64,
    before: impl Fn(&Moved),
    at: impl Fn(&Waiting, &Arc<Moved>, Instant),
) -> Vec<(u64, u128)> {
    let (q, t0, sink) = (
        Arc::<Moved>::default(),
        Instant::now(),
        GoodputSink::default(),
    );
    let w = on(&q, sink.clone());
    before(&q);
    let first = q.written.load(Relaxed);
    for _ in 0..4 {
        takes(&w, &q, 10_000, t0);
    }
    w.shuts(0, budget, 150, t0 + ms(200));
    for n in 1..=4 {
        q.sent.store(first + n * 10_000, Relaxed);
        q.out.fetch_add(grows, Relaxed);
        w.shuts(0, budget, 150, t0 + ms(200 + 50 * n));
        if n == 2 {
            at(&w, &q, t0 + ms(300));
        }
    }
    sink.drain()
        .iter()
        .filter_map(|s| Some((s.whole()?.bytes, s.elapsed.as_millis())))
        .collect()
}

/// Behind a shut gate what leaves is a reading of the path: from one frame's end
/// to another's, over 60 ms at least.
#[test]
fn a_shut_gate_reads_what_the_path_carries() {
    // The second and the third in 100 ms, 1.6 Mbit/s; with the fourth the queue
    // is empty, since when nobody knows.
    assert_eq!(read(16_384, 0, |_| (), |_, _, _| ()), [(20_000, 100)]);
    // What leaves SCTP's queue only to fill a deeper one on the way was not carried.
    assert_eq!(read(16_384, 4_000, |_| (), |_, _, _| ()), [(12_000, 100)]);
    // A file's bytes before them are not in it, and those between them are: the
    // path carried them in that time.
    let file = |q: &Moved| q.written.store(90_000, Relaxed);
    assert_eq!(read(16_384, 0, file, |_, _, _| ()), [(20_000, 100)]);
    let (q, t0, sink) = (
        Arc::<Moved>::default(),
        Instant::now(),
        GoodputSink::default(),
    );
    let w = on(&q, sink.clone());
    for n in 1..=4 {
        takes(&w, &q, 2_000, t0);
        q.written.store(n * 10_000, Relaxed);
    }
    w.shuts(6_000 + 16_384, 16_384, 150, t0 + ms(200));
    for n in 1..=2 {
        q.sent.store(n * 10_000, Relaxed);
        w.shuts(0, 16_384, 150, t0 + ms(200 + 100 * n));
    }
    let read = sink.drain();
    let read: Vec<_> = read.iter().map(|s| (s.bytes, s.path)).collect();
    assert_eq!(read, [(0, Some(10_000))], "whose they were nobody says");
}

/// It counts what came through, not frames, from one time that something did to
/// another: a wireless line lets go in lumps, and a path that stood still carried
/// nothing for so long.
#[test]
fn a_reading_counts_bytes_from_lump_to_lump() {
    let (q, t0) = (Arc::<Moved>::default(), Instant::now());
    let sink = GoodputSink::default();
    let w = on(&q, sink.clone());
    for _ in 0..2 {
        takes(&w, &q, 40_000, t0);
    }
    // At 200 the gate shuts, at 230 the first bytes move; 4 KB each 30 ms, then
    // nothing from 290 to 590, then 3 KB each 30 ms.
    let mut out = 0;
    for (at, moves) in [
        (200, 0),
        (230, 4_000),
        (260, 4_000),
        (290, 4_000),
        (390, 0),
        (490, 0),
        (590, 3_000),
        (620, 3_000),
        (650, 3_000),
    ] {
        out += moves;
        q.sent.store(out, Relaxed);
        assert!(w.shuts(0, 16_384, 150, t0 + ms(at)));
    }
    let read = sink.drain();
    let read: Vec<_> = read
        .iter()
        .filter_map(|s| Some((s.whole()?.bytes, s.elapsed.as_millis())))
        .collect();
    assert_eq!(read, [(8_000, 60), (3_000, 300), (6_000, 60)]);
    // 1.6 Mbit/s in lumps of 100 ms, after 250 with nothing, which are in the first.
    for _ in 0..4 {
        takes(&w, &q, 40_000, t0);
    }
    for at in (900..1_500).step_by(33) {
        q.sent.store(out + (at - 900) / 100 * 20_000, Relaxed);
        w.shuts(0, 16_384, 150, t0 + ms(at));
    }
    let read: Vec<_> = sink.drain().iter().filter_map(|s| s.whole()).collect();
    let bytes: u64 = read.iter().map(|s| s.bytes).sum();
    let took: u128 = read.iter().map(|s| s.elapsed.as_millis()).sum();
    assert_eq!((read.len(), bytes, took), (5, 100_000, 778));
}

/// None where the gate never shut, and over a time in which the queue ran empty.
#[test]
fn only_a_full_queue_is_a_reading() {
    assert_eq!(read(usize::MAX, 0, |_| (), |_, _, _| ()), []);
    // All four are out before the gate looks again, and three more came.
    let empty = |w: &Waiting, q: &Arc<Moved>, at: Instant| {
        q.sent.store(40_000, Relaxed);
        for _ in 0..3 {
            takes(w, q, 10_000, at);
        }
        q.sent.store(50_000, Relaxed);
    };
    assert_eq!(read(usize::MAX - 1, 0, |_| (), empty), []);
    assert_eq!(read(16_384, 0, |_| (), empty), []);
}

/// What a send takes is the path's time for all that came through meanwhile, a
/// file's bytes too, and not for a message of 64 KiB that was let in just then, nor
/// for what left SCTP's queue and is on its way.
#[test]
fn a_send_counts_what_the_path_carried_meanwhile() {
    let (q, t0) = (Arc::<Moved>::default(), Instant::now());
    let w = on(&q, GoodputSink::default());
    q.written.store(131_072, Relaxed);
    q.sent.store(9_000, Relaxed);
    q.out.store(5_000, Relaxed);
    let frame = w.writing(2_000, t0);
    assert_eq!(frame.carried(), Some(0));
    q.written.fetch_add(65_536 + 2_000, Relaxed);
    assert_eq!(frame.carried(), Some(0), "let in is not out");
    q.sent.store(21_000, Relaxed);
    q.out.store(8_000, Relaxed);
    assert_eq!(frame.carried(), Some(9_000), "out is not there yet");
    drop(frame);
    assert_eq!(alone().writing(2_000, t0).carried(), None);
}

/// The pump's gate never waits for the send task: it keeps its last answer.
#[test]
fn the_gate_keeps_its_answer_while_the_send_task_holds_the_frame() {
    let t0 = Instant::now();
    let w = alone();
    let _frame = w.writing(1_000, t0);
    for shut in [true, false] {
        let budget = if shut { 16_384 } else { usize::MAX };
        assert_eq!(w.shuts(21_000, budget, 150, t0 + ms(200)), shut);
        let _held = held(&w.frames);
        assert_eq!(w.shuts(21_000, 16_384, 150, t0 + ms(200)), shut);
    }
}

/// What the heartbeat says: the budget in force, how often the gate shut and
/// the longest wait, and whether the path is on at all.
#[test]
fn the_heartbeat_tells_which_rule_was_in_force() {
    let t0 = Instant::now();
    let w = alone();
    assert_eq!(word(Some(&w)), "none:0x:0ms", "no rate measured");
    let _frame = w.writing(1_000, t0);
    for (ledger, at) in [(31_000, 100), (31_000, 180), (31_000, 412), (1_000, 412)] {
        w.shuts(ledger, 22_500, 150, t0 + ms(at));
    }
    w.shuts(31_000, 22_500, 150, t0 + ms(412));
    assert_eq!(word(Some(&w)), "22500B:2x:412ms");
    assert_eq!(word(Some(&w)), "22500B:0x:0ms", "the window is taken");
    assert_eq!(word(None), "off");
}

/// 150 ms at the lower of the two rates, 16 KiB at least, and no bound without
/// a reading: it can only lower what the plan's budgets let wait.
#[test]
fn the_budget_is_time_at_the_rate_the_path_carries() {
    let of = rp::carried_queue_bytes;
    assert_eq!(of(64_000_000, Some(1_200_000), 150), 22_500);
    assert_eq!(of(64_000_000, Some(4_000_000), 150), 75_000);
    // #5485's limit by loss is in the ceiling: the lower one wins.
    assert_eq!(of(1_700_000, Some(4_000_000), 150), 31_875);
    assert_eq!(of(4_000_000, Some(1_700_000), 150), 31_875);
    assert_eq!(of(64_000_000, Some(200_000), 150), 16_384);
    assert_eq!(of(64_000_000, None, 150), usize::MAX);
    assert_eq!(of(0, Some(1_200_000), 150), usize::MAX);
    assert_eq!(of(64_000_000, Some(1_200_000), 0), usize::MAX);
}

/// The rules an arc runs with: none of `queue_time`; the floor alone; with the
/// agent's own bytes in time; with SCTP's too; all but a relay's
/// (`relay_queue_time`); all but the last of these, with which a relay's gate alone
/// says what it carries (`relay_held_rate`); and all, a shut gate's readings with them,
/// as shipped.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rules {
    Off,
    Floor,
    Agent,
    Unfed,
    Direct,
    Sends,
    On,
}

/// The rate an encoder makes frames at in a second, where it is one that would be
/// rebuilt for another and so keeps it while the screen moves; `None` for one that
/// follows its target in place.
type Encoder<'a> = &'a dyn Fn(u64) -> Option<u32>;

/// SCTP's queue of what is not sent (`PENDING_QUEUE_BYTES`).
const SCTP_HOLDS: usize = 128 * 1024;
/// What a file's download and the video's send task write at once.
const FILE_MESSAGE: usize = 64 * 1024;
const VIDEO_MESSAGE: usize = 16 * 1024;
const DESKTOP: (u32, u32) = (2560, 1600);
/// The key frame a session of it opens with, bytes.
const OPENS: usize = 500_000;
const CEILING: u32 = 64_000_000;
const DEPTH: usize = 6;

/// One arc: what the viewer saw of it, and what the controller did.
#[derive(Default, PartialEq, Debug)]
struct Seen {
    /// ms from each change to the first frame with it at the viewer, with the
    /// second it was made in.
    ages: Vec<(u64, u64)>,
    /// The target at each second, and how often it fell.
    target: Vec<u32>,
    cuts: usize,
    /// The estimate at each second, 0 for none.
    reading: Vec<u32>,
    /// Whether what waits was bounded in time, at each second.
    bounded: Vec<bool>,
    /// The gate's edges by [`Waiting`], bytes sent, and the floor at the end.
    shut: u32,
    /// How often another encoder took over ([`Others::rebuilt`]).
    rebuilt: usize,
    /// Readings the estimate took.
    readings: u64,
    bytes: usize,
    floor: Option<u32>,
    /// What the session would leave its pair.
    left: Option<u32>,
}

impl Seen {
    /// The age, ms, that `pct` of the changes from second `from` on had at most.
    fn age(&self, from: u64, pct: usize) -> u64 {
        let of = self.ages.iter().filter(|a| a.0 >= from).map(|a| a.1);
        let mut of: Vec<u64> = of.collect();
        of.sort_unstable();
        of[(of.len() - 1) * pct / 100]
    }

    fn three(&self, from: u64) -> [u64; 3] {
        [50, 90, 99].map(|pct| self.age(from, pct))
    }
}

/// The frame the send task is writing: when it was handed over and when its
/// write began, and what is left of it.
struct Sending<'a> {
    k: u64,
    len: usize,
    at: Instant,
    began: Instant,
    rest: usize,
    guard: Option<Writing<'a>>,
}

/// What a path carries at a millisecond, bits a second, and the rate loss limits
/// SCTP to then (#5485), 0 for none.
type Way = (u64, u64);

fn steady(bps: u64) -> impl FnMut(u64, u64) -> Way {
    move |_, _| (bps, 0)
}

/// `from` until second `at`, then `to`.
fn step(from: u64, at: u64, to: u64) -> impl FnMut(u64, u64) -> Way {
    move |t, _| (if t < at * 1_000 { from } else { to }, 0)
}

/// `screen` says what frame `k` of 30 a second changes, bytes, for `secs` on
/// the path `way` tells; as the pump on a direct session or on a relay.
fn arc(
    way: impl FnMut(u64, u64) -> Way,
    secs: u64,
    rules: Rules,
    relayed: bool,
    screen: impl Fn(u64) -> usize,
) -> Seen {
    arc_beside(&Others::default(), way, secs, rules, relayed, screen)
}

/// What other channels write beside the video.
#[derive(Default, Clone)]
struct Others {
    /// A file, in these seconds: its messages and the video's wait for room in
    /// SCTP's queue one after the other.
    file: Range<u64>,
    /// The pointer: every so many ms a message of so many bytes, of each kind.
    pointer: &'static [(u64, u64)],
    /// Whether the viewer says once a second how old the pictures were that came.
    ages: bool,
    /// An encoder that is rebuilt and that nobody measured
    /// (`rate_profile::relay_counts_queue_behind`).
    unmeasured: bool,
    /// Its key frames, bytes, in place of [`OPENS`], and the second it is rebuilt in.
    keys: Option<(usize, u64)>,
    /// An encoder that opens at the session's first target and is rebuilt as the pump does
    /// it on a relay: once the screen was still and the governor lets it, another takes over
    /// a second later, with such a key frame. Before it stands the pump's own byte gate.
    rebuilt: bool,
}

/// Its position 125 times a second, and an image of it every 2 s.
const POINTER: &[(u64, u64)] = &[(8, 50), (2_000, 22_000)];

/// [`arc`] with `others` in SCTP's queue.
fn arc_beside(
    others: &Others,
    way: impl FnMut(u64, u64) -> Way,
    secs: u64,
    rules: Rules,
    relayed: bool,
    screen: impl Fn(u64) -> usize,
) -> Seen {
    arc_of(&|_| None, others, way, secs, rules, relayed, screen)
}

/// [`arc_beside`] with the session's `encoder`.
fn arc_of(
    encoder: Encoder<'_>,
    others: &Others,
    mut way: impl FnMut(u64, u64) -> Way,
    secs: u64,
    rules: Rules,
    relayed: bool,
    screen: impl Fn(u64) -> usize,
) -> Seen {
    let t0 = Instant::now();
    let flags = GovernorFlags {
        queue_time: rules != Rules::Off,
        relay_queue_time: !matches!(rules, Rules::Off | Rules::Direct),
        relay_held_rate: rules == Rules::On,
        ..GovernorFlags::default()
    };
    let mut g = RateGovernor::new(30, DEPTH, flags, 0, None, t0);
    let sink = g.goodput_sink();
    let q = Arc::<Moved>::default();
    let w = match rules {
        Rules::Off | Rules::Floor => None,
        Rules::Agent => Some(alone()),
        Rules::Unfed => Some(on(&q, GoodputSink::default())),
        Rules::Direct | Rules::Sends | Rules::On => Some(on(&q, sink.clone())),
    };
    let floor = area_min_bitrate_bps(DESKTOP.0, DESKTOP.1, relayed);
    // A relay's is what a session of it plans: 3 Mbit/s behind an encoder that keeps
    // its rate, as the field's.
    let plan = match (relayed, encoder(0)) {
        (false, _) => CEILING,
        (true, None) => 12_000_000,
        (true, Some(_)) => 3_000_000,
    };

    // Handed over and not begun, `(frame, len, at)`, and the one being written.
    let mut channel: VecDeque<(u64, usize, Instant)> = VecDeque::new();
    let mut writing: Option<Sending<'_>> = None;
    // In SCTP: each frame's mark; and when each frame was at the viewer.
    let mut marks: VecDeque<(u64, u64)> = VecDeque::new();
    let mut came: Vec<(u64, u64)> = Vec::new();
    let (mut carried, mut ledger, mut wait_ema, mut waits) = (0.0_f64, 0, 0.0_f64, Vec::new());
    let mut changes: Vec<(u64, u64)> = Vec::new();
    let (mut owed, mut encoded_at, mut out) = (0, 0, Seen::default());
    let (mut last, mut files_turn, mut pointer) = (0, false, VecDeque::new());
    let opens = others.keys.map_or(OPENS, |k| k.0);
    let (mut key, mut grace) = (Some(opens), OpenerGrace::default());
    let (mut told, mut age) = (0, 0);
    // The rebuilt encoder: its rate and since when; the one that opens; the last motion.
    let (mut runs, mut next, mut moved) = (None::<(u32, u64)>, None::<(u64, u32)>, 0);
    let mut key_frames = vec![0];
    for t in 0..secs * 1_000 {
        let now = t0 + ms(t);
        // The wire.
        let queued = q.written.load(Relaxed) - q.sent.load(Relaxed);
        let (bps, limit) = way(t, queued);
        let bps = if limit > 0 { bps.min(limit) } else { bps };
        g.note_send_limit(limit, now);
        carried = if queued > 0 {
            carried + bps as f64 / 8e3
        } else {
            0.0
        };
        let left = (carried as u64).min(queued);
        carried -= left as f64;
        let sent = q.sent.fetch_add(left, Relaxed) + left;
        while marks.front().is_some_and(|m| m.0 <= sent) {
            came.push((marks.pop_front().unwrap().1, t + 7));
        }
        if others.ages && t % 1_000 == 500 && came.len() > told {
            let of = came[told..].iter().map(|c| (c.1 - c.0 * 1_000 / 30) as u16);
            let (least, sum) = of.fold((u16::MAX, 0), |a, ms| (a.0.min(ms), a.1 + u64::from(ms)));
            let mean = (sum / (came.len() - told) as u64) as u16;
            (told, age) = (came.len(), pack_age(mean, least, 20));
        }
        let moves = others.pointer.iter().filter(|p| t.is_multiple_of(p.0));
        pointer.extend(moves.map(|p| p.1));
        // The send task.
        loop {
            if let Some(len) = pointer.front().copied() {
                let holds = q.written.load(Relaxed) - sent;
                if holds + len <= SCTP_HOLDS as u64 {
                    q.written.fetch_add(len, Relaxed);
                    pointer.pop_front();
                    continue;
                }
            }
            if writing.is_none() {
                writing = channel.pop_front().map(|(k, len, at)| Sending {
                    k,
                    len,
                    at,
                    began: now,
                    rest: len,
                    guard: w.as_ref().map(|w| w.writing(len, at)),
                });
            }
            let room = SCTP_HOLDS - (q.written.load(Relaxed) - sent) as usize;
            let on_file = others.file.contains(&(t / 1_000));
            if on_file && (files_turn || writing.is_none()) {
                if room < FILE_MESSAGE {
                    break;
                }
                q.written.fetch_add(FILE_MESSAGE as u64, Relaxed);
                files_turn = false;
                continue;
            }
            let Some(mut f) = writing.take() else {
                break;
            };
            let mut part = room.min(f.rest);
            if on_file {
                let whole = f.rest.min(VIDEO_MESSAGE);
                part = if room < whole { 0 } else { whole };
            }
            files_turn = part > 0;
            q.written.fetch_add(part as u64, Relaxed);
            f.rest -= part;
            if f.rest > 0 {
                writing = Some(f);
                break;
            }
            ledger -= f.len;
            out.bytes += f.len;
            marks.push_back((q.written.load(Relaxed), f.k));
            waits.push((now - f.at).as_secs_f64() * 1e3);
            // With no association to ask, the video's own bytes.
            let own = matches!(rules, Rules::Floor | Rules::Agent).then_some(f.len as u64);
            let carried = f.guard.as_ref().and_then(Writing::carried).or(own);
            let key = key_frames.contains(&f.k);
            sink.record_on(f.len as u64, now - f.began, key, carried);
            if let Some(guard) = f.guard {
                guard.taken();
            }
        }
        // The pump.
        let k = t * 30 / 1_000;
        if t > 0 && k == (t - 1) * 30 / 1_000 {
            continue;
        }
        let ceiling = g.effective_ceiling(plan, relayed);
        // Asked on every pass, as the pump does, whatever the byte gate says.
        let held = encoder(t / 1_000);
        let counts = held.is_some() && !others.unmeasured;
        let bound = g.queue_bps(now, relayed, Some(counts), ceiling);
        if t % 1_000 < 34 && out.target.len() as u64 == t / 1_000 {
            out.target.push(g.applied_bps());
            out.bounded.push(bound.is_some());
            let whole = g.carried_bps(now, relayed).or(g.blocked_send_bps(now));
            out.reading.push(whole.unwrap_or(0));
        }
        if others.keys.is_some_and(|(_, s)| k == s * 30) {
            (key, owed) = (Some(opens), owed.max(1));
        }
        let new = screen(k);
        if new > 0 {
            owed = owed.max(new);
            changes.push((k, t));
        }
        if !waits.is_empty() {
            let avg = waits.iter().sum::<f64>() / waits.len() as f64;
            waits.clear();
            wait_ema = 0.7 * wait_ema + 0.3 * avg;
        }
        let head = writing
            .as_ref()
            .map_or(0.0, |f| (now - f.at).as_secs_f64() * 1e3);
        let shuts = |w: &Waiting| w.shuts_at(ledger, ceiling, bound, 150, now);
        let in_time = w.as_ref().is_some_and(shuts);
        let gated = if relayed {
            let most = crate::encode::relay_max_bps();
            let read = || rp::constrained_queue_reference_bps(most, g.pipe_bps(now, true), true);
            let counts = if others.rebuilt { read() } else { ceiling };
            ledger >= rp::constrained_queue_budget_bytes(counts) || in_time
        } else {
            rp::direct_gate_trips(
                ledger,
                rp::direct_queue_budget_bytes_at(ceiling, 150),
                rp::direct_queue_hard_budget_bytes_at(ceiling, 100, 150),
                head.max(wait_ema),
                150,
            ) || in_time
        };
        if channel.len() >= DEPTH || gated {
            g.on_gate_skip(GateSkip::Backpressure(now));
            continue;
        }
        // What the opening reads is no reading (FR-119's opener rule).
        grace.on_frame(ledger, now);
        g.note_window_sender(WindowSenderStats {
            inflight_bytes: ledger,
            budget_bytes: usize::MAX,
            stalled_passes: 0,
            opening: !grace.done(),
            gate_skips: 0,
            send_wait_max_ms: 0.0,
            send_wait_avg_ms: None,
            frames_sent: 0,
        });
        let ages = || std::mem::take(&mut age);
        g.tick_viewer_window(now, 30, || 0, ages, || 0, relayed, |o| o, out.bytes as u64);
        if let Some((_, bps)) = next.take_if(|n| t >= n.0) {
            runs = Some((bps, t));
            (key, owed) = (Some(opens), owed.max(1));
            out.rebuilt += 1;
        }
        if let Some((bps, since)) = runs.filter(|_| next.is_none())
            && ms(t - moved) >= DEFER_QUIET
            && g.applied_bps() != bps
            && g.rebuild_apply_allowed(true, true, Some(ms(t - since)), bps, g.applied_bps())
        {
            next = Some((t + 1_000, g.applied_bps()));
        }
        if owed == 0 {
            continue;
        }
        g.pre_encode_tick(ceiling, floor, relayed, DEPTH - channel.len(), now);
        out.cuts += usize::from(g.applied_bps() < last);
        last = g.applied_bps();
        let span = (t - encoded_at).min(1_000);
        encoded_at = t;
        if others.rebuilt {
            runs.get_or_insert((last, t));
        }
        let rate = runs.map(|r| r.0).or(held).unwrap_or(last);
        let len = owed.min((u64::from(rate) * span / 8_000) as usize).max(16);
        key_frames.extend(key.map(|_| k));
        let len = key.take().unwrap_or(len);
        if len >= DEFER_MOTION_MIN_BYTES {
            moved = t;
        }
        grace.on_key(now);
        channel.push_back((k, len, now));
        ledger += len;
        owed = 0;
    }
    for (k, at) in changes {
        let first = came.iter().filter(|c| c.0 >= k).map(|c| c.1).min();
        out.ages.extend(first.map(|came| (at / 1_000, came - at)));
    }
    out.shut = w.as_ref().map_or(0, |w| w.take_window().shut);
    out.readings = g.goodput_samples().0;
    out.floor = g.relieved_floor_bps();
    out.left = g.session_evidence_bps(t0 + ms(secs * 1_000), relayed);
    out
}

/// 4 s of typing, 2 s of a scroll of 40 KB a frame, 4 s of reading.
fn person(k: u64) -> usize {
    match (k % 300, k % 5) {
        (0..120, 0) => 1_400,
        (120..180, _) => 40_000,
        (180..300, _) if k.is_multiple_of(15) => 200,
        _ => 0,
    }
}

/// 40 KB every other frame.
fn busy(k: u64) -> usize {
    if k.is_multiple_of(2) { 40_000 } else { 0 }
}

/// #5466 — on a direct path that carries less than the floor and loses nothing, a
/// change is at the viewer in a time a person can work with from the first
/// reading on; without `queue_time` it waits behind a full queue. One that
/// carries more is no worse for it.
#[test]
fn a_slow_direct_path_keeps_its_queue_short() {
    let both = |bps| [Rules::Off, Rules::On].map(|r| arc(steady(bps), 60, r, false, person));
    let [off, on] = both(1_200_000);
    println!("1.2: {:?} for {:?}", on.three(10), off.three(10));
    assert!(on.age(10, 99) <= 300, "{:?}", on.three(10));
    assert!(off.age(10, 50) >= 600, "{:?}", off.three(10));
    assert!(on.shut > 0 && off.shut == 0);
    let [off, on] = both(4_000_000);
    println!("4: {:?} for {:?}", on.three(0), off.three(0));
    assert!(on.age(0, 90) <= off.age(0, 90) && on.age(10, 99) <= off.age(10, 99));
}

/// A path that falls under the floor is read again, and the target follows. With
/// SCTP's queue counted no send blocks, so without the shut gate's readings the
/// path keeps its old rate for up to a minute, and a change waits longer than with
/// the agent's own bytes alone.
#[test]
fn a_direct_path_that_falls_is_followed() {
    let falls = |rules| arc(step(4_000_000, 30, 1_200_000), 100, rules, false, person);
    let [off, floor, agent, unfed, on] = [
        Rules::Off,
        Rules::Floor,
        Rules::Agent,
        Rules::Unfed,
        Rules::On,
    ]
    .map(falls);
    let told = [&off, &floor, &agent, &unfed, &on].map(|r| r.three(30));
    println!("4 to 1.2: off, floor, agent, unfed, on {told:?}");
    assert!(on.target[45] < 1_500_000, "{:?}", on.target);
    assert!(unfed.target[45] > 2_000_000, "{:?}", unfed.target);
    for other in [&off, &floor, &agent, &unfed] {
        assert!(on.age(30, 50) < other.age(30, 50), "{told:?}");
        assert!(on.age(30, 99) < other.age(30, 99), "{told:?}");
    }
    assert!(on.age(40, 90) <= 700, "{:?}", on.three(40));
}

/// The floor goes under what a slow direct path carries, as on a relay, and is
/// never raised by it.
#[test]
fn the_floor_of_a_large_desktop_goes_under_a_slow_direct_path() {
    let floor = area_min_bitrate_bps(DESKTOP.0, DESKTOP.1, false);
    assert_eq!(floor, 2_457_600);
    let on = arc(steady(1_200_000), 20, Rules::On, false, person);
    assert!(on.floor.is_some_and(|f| f < 1_200_000), "{:?}", on.floor);
    assert!(on.target.iter().skip(10).all(|&t| t < 1_300_000));
    let off = arc(steady(1_200_000), 20, Rules::Off, false, person);
    assert_eq!(off.floor, None);
    assert!(off.target.iter().skip(10).all(|&t| t >= floor));
    // 4 Mbit/s is over the floor: 85 % of it is no lower.
    assert_eq!(
        arc(steady(4_000_000), 20, Rules::On, false, person).floor,
        None
    );
}

/// What SCTP took of a send is more than the path carried, so on a slow path the
/// ceiling is the path's as well. The mean of a fall at 16 places in the scrolls.
#[test]
fn a_slow_path_bounds_the_ceiling_too() {
    let late = |i: u64| {
        let at = 40_000 + i * 375;
        let way = move |t: u64, _: u64| (if t < at { 4_000_000 } else { 1_200_000 }, 0);
        arc(way, 110, Rules::On, false, drags).age(41, 90)
    };
    let mean = (0..16).map(late).sum::<u64>() / 16;
    println!("scrolls, 4 to 1.2: p90 {mean}");
    // The base: 4345. With the share alone to bound the ceiling: 1130.
    assert!(mean < 1_000, "{mean}");
}

/// FR-74 P1's fault: at 2.5 Mbit/s one text frame of 47 KB cut the target six
/// times. A page of text now and then, typing after it, on a path whose rate is
/// known: at most one cut each.
#[test]
fn one_text_frame_makes_at_most_one_cut() {
    let text = |k: u64| match k {
        0..90 => 40_000,
        _ if k % 300 == 299 => 47_000,
        _ if k.is_multiple_of(4) => 1_400,
        _ => 0,
    };
    let with = |pages: bool| {
        let screen = move |k| {
            if pages || k < 90 {
                text(k)
            } else {
                text(k).min(1_400)
            }
        };
        arc(steady(2_500_000), 50, Rules::On, false, screen)
    };
    let (pages, typing) = (with(true), with(false));
    assert!(pages.target[45] > 1_500_000, "{:?}", pages.target);
    let cuts = pages.cuts.saturating_sub(typing.cuts);
    assert!(cuts <= 4, "{cuts} cuts for 4 pages, {:?}", pages.target);
}

/// A fast path sees nothing of it: no reading, no bound, the same bytes, ages
/// and target.
#[test]
fn a_fast_direct_path_is_as_before() {
    let [off, on] = [Rules::Off, Rules::On].map(|r| arc(steady(50_000_000), 40, r, false, person));
    assert_eq!(on, off);
    assert!(on.target.iter().skip(5).all(|&t| t > 9_000_000), "{on:?}");
}

/// 3 s of a dragged window, 250 KB a frame, and 3 s of typing.
fn drags(k: u64) -> usize {
    match k % 180 {
        0..90 => 250_000,
        n if n.is_multiple_of(5) => 1_400,
        _ => 0,
    }
}

/// The path's rate also sets the ceiling, so on a fast path it may not come from the
/// gate's own doing: under a window dragged at more than it carries, and over a stall
/// that loses nothing, the target, the bytes and the ages are those without it. And
/// one stall, which a blocked send reads as a path of 1 Mbit/s, does not take the
/// floor with it: they are those without `queue_time`, too.
#[test]
fn a_fast_path_and_its_stalls_read_nothing_new() {
    let mut shut = 0;
    for (bps, stall) in [
        (50, 0),
        (80, 0),
        (50, 200),
        (50, 300),
        (50, 400),
        (100, 400),
    ] {
        for from in [18_500, 24_100] {
            let way = |t: u64, _: u64| {
                let stalled = (from..from + stall).contains(&t);
                (if stalled { 0 } else { bps * 1_000_000 }, 0)
            };
            for screen in [drags, person] {
                let of = |rules| arc(way, 80, rules, false, screen);
                let [off, agent, on] = [Rules::Off, Rules::Agent, Rules::On].map(of);
                let named = format!("{bps} Mbit/s, {stall} ms at {from}");
                assert!(on.readings <= agent.readings + 1, "{named}");
                for (is, was) in [(&agent, &off), (&on, &off), (&on, &agent)] {
                    for (is, was) in is.target.iter().zip(&was.target) {
                        assert!(*is >= was / 100 * 95, "{named}: {is} for {was}");
                    }
                    assert!(is.age(0, 99) <= was.age(0, 99) + 10, "{named}");
                    assert!(is.bytes >= was.bytes / 100 * 98, "{named}");
                }
                shut += on.shut;
            }
        }
    }
    println!("fast paths: shut {shut} times");
    assert!(shut > 0, "the stalls shut the gate, or this shows nothing");
}

/// A file on its way takes most of SCTP's queue, and the video's bytes alone read its
/// share of the path. That bounds the target as without `queue_time`, to the desktop's
/// floor: under it a lower target would make the share smaller again. Only the path's
/// own rate goes under it, and that counts what left for the file too. So a change is
/// no later than before, on a good path and on a slow one.
#[test]
fn a_file_beside_the_video_is_as_before_on_a_good_path_and_no_later_on_a_slow_one() {
    for bps in [3_000_000, 8_000_000, 20_000_000, 50_000_000] {
        for screen in [person as fn(u64) -> usize, busy] {
            let others = Others {
                file: 20..60,
                pointer: &[],
                ..Others::default()
            };
            let beside = |r| arc_beside(&others, steady(bps), 110, r, false, screen);
            let [off, agent, on] = [Rules::Off, Rules::Agent, Rules::On].map(beside);
            let told = |r: &Seen| (r.target[59], r.target[109], r.three(20));
            let all = [&off, &agent, &on].map(told);
            println!("a file at {bps}: target at 59 and 109, ages: {all:?}");
            assert!(on.target.iter().skip(20).all(|&t| t >= 2_457_600));
            // The base's own target, a second more or less.
            for (s, was) in off.target.iter().enumerate().skip(21) {
                let near = &off.target[s - 1..(s + 2).min(110)];
                let (least, most) = (near.iter().min().unwrap(), near.iter().max().unwrap());
                let is = on.target[s];
                assert!(
                    is >= least / 100 * 95 && is <= most / 100 * 105,
                    "{bps}, {s}: {is} for {was}"
                );
            }
            for of in [50, 90] {
                assert!(on.age(20, of) <= off.age(20, of) + 5, "{all:?}");
                assert!(agent.age(20, of) <= off.age(20, of) + 20, "{all:?}");
            }
        }
    }
}

/// A path that falls beside a file, or under a moving pointer, is read as what it
/// carries, not as what was let into the queue, and the target follows it as fast.
#[test]
fn a_path_that_falls_beside_other_channels_is_followed() {
    let file = Others {
        file: 20..60,
        pointer: &[],
        ..Others::default()
    };
    let pointer = Others {
        file: 0..0,
        pointer: POINTER,
        ..Others::default()
    };
    let none = Others::default();
    for (named, others, from, to, lump) in [
        ("a file, 4 to 1.2", &file, 4_000_000, 1_200_000, 60),
        ("a file, 4 to 1.2", &file, 4_000_000, 1_200_000, 100),
        ("a pointer, 8 to 0.6", &pointer, 8_000_000, 600_000, 60),
        ("a pointer, 8 to 1.2", &pointer, 8_000_000, 1_200_000, 60),
        ("nothing, 4 to 1.2", &none, 4_000_000, 1_200_000, 60),
        ("nothing, 4 to 1.2", &none, 4_000_000, 1_200_000, 100),
    ] {
        for screen in [person as fn(u64) -> usize, busy] {
            // It lets go in lumps, as a radio does.
            let way = |t: u64, _: u64| {
                let bps = if t < 30_000 { from } else { to };
                (
                    if t.is_multiple_of(lump) {
                        bps * lump
                    } else {
                        0
                    },
                    0,
                )
            };
            let on = arc_beside(others, way, 60, Rules::On, false, screen);
            let off = arc_beside(others, way, 60, Rules::Off, false, screen);
            // The estimate halves the way to a lower rate with each window: by
            // second 50 it is there, and it is the path's, no more and no less.
            let (most, least) = (
                on.reading.iter().skip(50).max().unwrap(),
                on.reading.iter().skip(50).min().unwrap(),
            );
            let told = (on.three(30), off.three(30));
            println!("{named}, {lump} ms: read {least} to {most} from 50 on, ages {told:?}");
            assert!(
                u64::from(*most) <= to * 11 / 10,
                "{named}: {:?}",
                on.reading
            );
            assert!(
                u64::from(*least) >= to * 9 / 10,
                "{named}: {:?}",
                on.reading
            );
            let most = on.target.iter().skip(50).max().unwrap();
            // Once in 15 s it is tried, at 1.3 times what it read.
            assert!(
                u64::from(*most) <= (to * 13 / 10).max(1_000_000),
                "{named}: {:?}",
                on.target
            );
            assert!(on.age(30, 50) < off.age(30, 50), "{named}: {told:?}");
            assert!(on.age(30, 90) < off.age(30, 90), "{named}: {told:?}");
        }
    }
}

/// A path that gets faster in the middle of work is used no later than without
/// `queue_time`.
#[test]
fn a_path_that_rises_is_used_as_soon() {
    for screen in [person as fn(u64) -> usize, busy] {
        let rises = |rules| {
            let r = arc(step(1_200_000, 30, 20_000_000), 120, rules, false, screen);
            let over = r.target.iter().skip(30).position(|&t| t > 6_000_000);
            over.unwrap_or(usize::MAX)
        };
        let [off, on] = [Rules::Off, Rules::On].map(rises);
        println!("1.2 to 20: over 6 Mbit/s after {off} s off, {on} on");
        assert!(on + 10 <= off, "{off} {on}");
    }
}

/// A path that rises beside a file, or shortly after one: the video's share goes on
/// reading low, and it does not keep the target under the desktop's floor. Once the
/// path reads over that for a few seconds the floor is back.
#[test]
fn a_path_that_rises_beside_a_file_gives_the_floor_back() {
    for (from, to, file) in [
        (1_200_000, 8_000_000, 30..90),
        (1_200_000, 3_000_000, 30..90),
        (2_000_000, 20_000_000, 30..90),
        (1_200_000, 8_000_000, 10..38),
    ] {
        for screen in [person as fn(u64) -> usize, busy] {
            let named = format!("{from} to {to}, a file {file:?}");
            let others = Others {
                file: file.clone(),
                pointer: &[],
                ..Others::default()
            };
            let way = step(from, 40, to);
            let on = arc_beside(&others, way, 120, Rules::On, false, screen);
            let held = |s: &usize| on.reading[s - 4..=*s].iter().all(|&r| r > 2_900_000);
            let low = |s: &usize| on.target[*s] < 2_400_000;
            let low: Vec<_> = (45..120).filter(held).filter(low).collect();
            println!("{named}: low at {low:?}, ages {:?}", on.three(40));
            assert!(low.is_empty(), "{named}, {low:?}: {:?}", on.target);
        }
    }
}

/// A limit by loss (#5485) that climbs past what a fallen path carries does not
/// hide it: the path is read behind it, and the target goes under it.
#[test]
fn a_path_slower_than_its_limit_is_read() {
    let way = |t: u64, _: u64| match t {
        0..30_000 => (4_000_000, 0),
        _ => (1_200_000, 2_400_000),
    };
    let falls = |rules| arc(way, 60, rules, false, person);
    let [off, agent, on] = [Rules::Off, Rules::Agent, Rules::On].map(falls);
    let told = [&off, &agent, &on].map(|r| r.three(30));
    println!("4 to 1.2 under a limit of 2.4: off, agent, on {told:?}");
    // Under what the path carries, 20 s after it fell.
    assert!(on.target[50] < 1_200_000, "{:?}", on.target);
    assert!(on.age(30, 50) <= agent.age(30, 50), "{told:?}");
    assert!(on.age(30, 99) <= agent.age(30, 99), "{told:?}");
}

/// A slow path that loses packets too: a limit by loss under what it carries comes
/// for 20 s and lets go for 10, again and again. When it lets go the path is as
/// slow as before, and so is the target.
#[test]
fn a_limit_that_lets_go_leaves_a_slow_path_slow() {
    for (bps, limit) in [(1_200_000, 900_000), (800_000, 600_000)] {
        let way = |t: u64, _: u64| {
            let acts = t >= 20_000 && t / 1_000 % 30 >= 10;
            (bps, if acts { limit } else { 0 })
        };
        for screen in [person as fn(u64) -> usize, busy] {
            let of = |rules| arc(way, 130, rules, false, screen);
            let [off, on] = [Rules::Off, Rules::On].map(of);
            let most = |r: &Seen, from: usize| *r.target[from..from + 10].iter().max().unwrap();
            let after = |r: &Seen| [30, 60, 90, 120].map(|from| most(r, from));
            let told = (after(&on), after(&off), on.three(30), off.three(30));
            println!("{bps}, a limit of {limit} lets go: {told:?}");
            // Between two readings the path is tried, at 1.3 times what it read.
            assert!(
                after(&on).iter().all(|&t| u64::from(t) < bps * 15 / 10),
                "{told:?}"
            );
            assert!(on.age(30, 90) <= off.age(30, 90) + 30, "{told:?}");
        }
    }
}

/// 45 s of work, `quiet` seconds of letters alone, and work again, that begins with a
/// scroll. Then the path carries `to`.
fn after_letters(bps: u64, quiet: u64, to: u64, rules: Rules, work: fn(u64) -> usize) -> Seen {
    let back = 45 + quiet;
    let screen = move |k: u64| match k {
        k if k < 45 * 30 => work(k),
        k if k < back * 30 => usize::from(k.is_multiple_of(5)) * 1_400,
        k => work(k - back * 30 + 120),
    };
    let way = move |t: u64, _: u64| (if t < 46_000 { bps } else { to }, 0);
    arc(way, back + 30, rules, false, screen)
}

/// Nothing waits on a slow path, so nothing is read, and a reading that died after a
/// minute left the next scroll to flood it: after 35 s of letters that was worse than
/// without `queue_time`, whose blocked sends read it up to the last. So it does not die.
#[test]
fn a_scroll_after_letters_does_not_flood_a_slow_path() {
    for bps in [1_200_000, 2_000_000] {
        for quiet in [10, 20, 35, 50, 65, 80, 120, 300] {
            let of = |rules| after_letters(bps, quiet, bps, rules, person);
            let [off, on] = [Rules::Off, Rules::On].map(of);
            let back = 45 + quiet;
            let told = (bps, quiet, on.three(back), off.three(back));
            println!("letters: {told:?}");
            assert!(on.age(back, 90) < 350, "{told:?}");
            assert!(on.age(back, 99) < 600.min(off.age(back, 99)), "{told:?}");
            assert!(on.target[back as usize] < bps as u32 / 10 * 13, "{told:?}");
        }
    }
}

/// And in the middle of work it is not flooded each time it is tried: a try that fails
/// costs two seconds in which a change is some 300 ms late.
#[test]
fn work_on_a_slow_path_goes_on_without_a_flood() {
    for screen in [person as fn(u64) -> usize, busy, drags] {
        for bps in [800_000, 1_200_000, 2_000_000] {
            let on = arc(steady(bps), 300, Rules::On, false, screen);
            println!("{bps}: {:?}", on.three(20));
            assert!(on.age(20, 90) < 350, "{bps}: {:?}", on.three(20));
            assert!(on.age(20, 99) < 450, "{bps}: {:?}", on.three(20));
        }
    }
}

/// What is acknowledged counts over the time in which something was on its way, and
/// that from one acknowledgement to another: neither a still screen nor a wireless
/// line's lumps make it more or less. Whatever channel it was of.
#[test]
fn what_is_acknowledged_is_a_rate_while_anything_is_on_its_way() {
    let (q, t0, sink) = (
        Arc::<Moved>::default(),
        Instant::now(),
        GoodputSink::default(),
    );
    let w = on(&q, sink.clone());
    // Each look: when, and what was written and what acknowledged by then, bytes.
    let look = |rows: &[(u64, u64, u64)]| {
        for &(at, written, acked) in rows {
            q.written.store(written, Relaxed);
            q.sent.store(acked, Relaxed);
            assert!(!w.shuts(0, usize::MAX, 150, t0 + ms(at)));
        }
        sink.take_acked_bps()
    };
    // Nothing for a second, 30 KB at 1.6 Mbit/s, and nothing again.
    let still = [(0, 0, 0), (1_000, 0, 0), (1_030, 30_000, 0)];
    assert_eq!(look(&still), None);
    let burst = [(1_090, 30_000, 12_000), (1_150, 30_000, 24_000)];
    let ends = [(1_180, 30_000, 30_000), (2_000, 30_000, 30_000)];
    assert_eq!(
        look(&[burst, ends].concat()),
        Some(1_333_333),
        "30 KB in 180 ms"
    );
    // 1.6 Mbit/s in lumps of 150 ms: whatever window they come in.
    let begins = [(2_030, 200_000, 30_000), (2_180, 200_000, 60_000)];
    assert_eq!(
        look(&begins),
        Some(1_333_333),
        "from the look before it began"
    );
    for at in (2_330..3_100).step_by(150) {
        let rows = [(at - 50, 0, 0), (at, 0, 30_000)];
        let had = q.sent.load(Relaxed);
        let rows = rows.map(|(at, _, more)| (at, 300_000, had + more));
        assert_eq!(look(&rows), Some(1_600_000), "at {at}");
    }
}

/// How late the path is: what the last acknowledgement took, or how long the frame
/// that leaves has waited for SCTP's window.
#[test]
fn the_path_is_as_late_as_its_queue_or_ours() {
    let (q, t0, sink) = (
        Arc::<Moved>::default(),
        Instant::now(),
        GoodputSink::default(),
    );
    let w = on(&q, sink.clone());
    takes(&w, &q, 30_000, t0);
    for (took, at, late) in [(20, 10, 20), (20, 90, 90), (400, 90, 400)] {
        q.delay.store(took, Relaxed);
        w.shuts(0, usize::MAX, 150, t0 + ms(at));
        assert_eq!(sink.delay_ms(), late);
    }
}

/// A path that got faster is found out under a limit by loss as well, where nothing
/// ever waits for the path; and by a file beside the letters, which has shown it before
/// the next scroll.
#[test]
fn a_path_that_got_faster_is_found_out_under_a_limit_and_by_a_file() {
    let way = |t: u64, _: u64| match t {
        0..46_000 => (1_200_000, 0),
        46_000..50_000 => (8_000_000, 0),
        _ => (8_000_000, 3_500_000),
    };
    for (screen, from) in [(person as fn(u64) -> usize, 70), (busy, 65)] {
        let on = arc(way, 120, Rules::On, false, screen);
        println!("limited to 3.5: {:?}", on.target);
        // The floor comes back at once, whatever the video's own share read before.
        assert!(on.target[from..].iter().all(|&t| t >= 2_457_600));
    }
    let letters = |k: u64| match k {
        k if !(1_350..3_000).contains(&k) => person(k),
        k => usize::from(k.is_multiple_of(5)) * 1_400,
    };
    let after = |file: Range<u64>| {
        let others = Others {
            file,
            ..Others::default()
        };
        let way = step(1_200_000, 46, 8_000_000);
        arc_beside(&others, way, 110, Rules::On, false, letters).target[100]
    };
    let [with, without] = [after(70..80), after(0..0)];
    println!("after a file {with}, after none {without}");
    assert!(with >= 2_457_600 && without < 1_600_000, "{with} {without}");
}

/// A path that got faster while only letters went out is as sharp as the picture's
/// floor after three seconds of a scroll.
#[test]
fn a_path_that_got_faster_in_a_pause_is_found_out() {
    for to in [8_000_000, 20_000_000] {
        for screen in [busy as fn(u64) -> usize, person] {
            let on = after_letters(1_200_000, 120, to, Rules::On, screen);
            let told = &on.target[165..172];
            println!("1.2 to {to}: {told:?}");
            assert!(told[0] < 1_600_000, "it begins at the old rate: {told:?}");
            assert!(told[3..].iter().all(|&t| t >= 2_457_600), "{told:?}");
        }
    }
}

/// While what leaves is the limit's rate it is no reading of the path: the limit
/// climbs and lets go as without the shut gate's readings, and the target with it.
#[test]
fn a_limit_by_loss_is_not_held_down() {
    for screen in [person as fn(u64) -> usize, busy] {
        let limited = |rules| {
            // From second 20 on, half a second at a time, 5 % more while something
            // waits for it; gone at 50.
            let (mut limit, mut held) = (0, false);
            let way = |t: u64, queued: u64| {
                held |= queued > 12_000;
                match t {
                    20_000 => limit = 2_000_000,
                    50_000 => limit = 0,
                    _ if t.is_multiple_of(500) => {
                        limit += if held { limit / 20 } else { 0 };
                        held = false;
                    }
                    _ => {}
                }
                (8_000_000, limit)
            };
            arc(way, 90, rules, false, screen)
        };
        let [agent, on] = [Rules::Agent, Rules::On].map(limited);
        println!("limited: {:?} for {:?}", on.three(20), agent.three(20));
        // To the first reading after it, whose cuts are the path's own, and at
        // the end.
        for (s, (on, agent)) in on.target.iter().zip(&agent.target).enumerate() {
            let held = (20..75).contains(&s) || s >= 88;
            assert!(!held || *on >= agent / 100 * 95, "{s}: {on} for {agent}");
        }
        assert!(on.age(20, 99) <= agent.age(20, 99) + 10);
    }
}

/// A relayed session is what it was, to the last number, on a slow path and beside a
/// file too: behind an encoder that follows its target in place, and behind any with
/// `relay_queue_time` off.
#[test]
fn a_relayed_session_is_as_before() {
    let field = |_| Some(FIELD);
    let kinds: [(Encoder<'_>, _, _); 3] = [
        (&|_| None, Rules::On, false),
        (&field, Rules::Direct, false),
        (&field, Rules::On, true),
    ];
    for (encoder, rules, unmeasured) in kinds {
        for bps in [1_200_000, 4_000_000] {
            for file in [0..0, 10..30] {
                let pointer = POINTER;
                let others = Others {
                    file,
                    pointer,
                    unmeasured,
                    ..Others::default()
                };
                let of = |r| arc_of(encoder, &others, steady(bps), 40, r, true, person);
                let [off, on] = [Rules::Off, rules].map(of);
                assert_eq!(on, off);
            }
        }
    }
}

/// What the field's encoder made on a relay that carried a third of it.
const FIELD: u32 = 4_800_000;

/// #5466 — on a relay, behind an encoder that keeps its rate while the screen moves, a
/// change waits behind SCTP's queue of 128 KiB and the relay's own budget. With what
/// waits held to 150 ms of what the relay carried, it is there in a third of the time:
/// one picture leaves, and one waits. The relay carries as much. On one that carries
/// all of it nothing changes.
#[test]
fn a_relay_s_queue_is_short_behind_an_encoder_that_keeps_its_rate() {
    for (bps, was, is) in [(1_500_000, 1_800, 600), (3_000_000, 850, 400)] {
        let of = |r| {
            arc_of(
                &|_| Some(FIELD),
                &Others::default(),
                steady(bps),
                60,
                r,
                true,
                busy,
            )
        };
        let [off, on] = [Rules::Direct, Rules::On].map(of);
        println!(
            "relay {bps}: {:?} for {:?}, {} of {} bytes",
            on.three(10),
            off.three(10),
            on.bytes,
            off.bytes
        );
        assert!(off.age(10, 50) >= was, "{bps}: {:?}", off.three(10));
        assert!(on.age(10, 90) <= is, "{bps}: {:?}", on.three(10));
        assert!(
            on.bytes >= off.bytes / 100 * 95,
            "{bps}: {} of {}",
            on.bytes,
            off.bytes
        );
    }
    let of = |r| {
        arc_of(
            &|_| Some(FIELD),
            &Others::default(),
            steady(20_000_000),
            60,
            r,
            true,
            busy,
        )
    };
    let [off, on] = [Rules::Direct, Rules::On].map(of);
    assert_eq!((on.ages, on.bytes), (off.ages, off.bytes));
}

/// #5466 — a long motion behind that short queue, then 3 s of a still screen, in which
/// the encoder is rebuilt at the target. Hardly a send blocks there, so the target had
/// no reading to stand on and walked down with no end; and the pair was left what the
/// few blocked sends said. The target stays at what the relay carries, and that is
/// what the session leaves.
#[test]
fn a_relay_s_rate_stands_through_a_long_motion() {
    let screen = |k: u64| if k < 3_000 { busy(k) } else { 0 };
    let told = Others {
        ages: true,
        ..Others::default()
    };
    for bps in [1_500_000, 2_000_000, 3_000_000] {
        let of = |r| arc_of(&|_| Some(FIELD), &told, steady(bps), 103, r, true, screen);
        let [off, on] = [Rules::Direct, Rules::On].map(of);
        println!(
            "relay {bps}: {:?} left {:?} for {:?} left {:?}",
            &on.target[95..],
            on.left,
            &off.target[95..],
            off.left
        );
        let bps = u32::try_from(bps).unwrap();
        for (s, target) in on.target.iter().enumerate().skip(10) {
            let was = off.target[s];
            assert!(*target >= was / 100 * 95, "{bps}, {s}: {target} for {was}");
        }
        let left = on.left.expect("the relay was read");
        assert!((bps / 100 * 80..bps / 100 * 120).contains(&left), "{left}");
    }
}

/// #5466 — a window dragged for ten seconds, a still screen in which the encoder is
/// rebuilt, then letters for over a minute. The key frame's one blocked send counts what
/// SCTP took into an empty queue, and nothing waits after it, so a minute later it was the
/// only reading left. The pair keeps what the gate read last.
#[test]
fn a_key_frame_in_a_pause_is_not_what_a_relay_carries() {
    let screen = |k: u64| match k {
        0..300 => busy(k),
        390.. if k.is_multiple_of(5) => 1_400,
        _ => 0,
    };
    let told = Others {
        ages: true,
        keys: Some((150_000, 12)),
        ..Others::default()
    };
    for bps in [1_500_000, 2_000_000] {
        let of = |r| arc_of(&|_| Some(FIELD), &told, steady(bps), 90, r, true, screen);
        let [was, on] = [Rules::Sends, Rules::On].map(of);
        println!("relay {bps}: left {:?} for {:?}", on.left, was.left);
        let bps = u32::try_from(bps).unwrap();
        assert!(was.left.is_some_and(|left| left > 2 * bps), "{was:?}");
        let left = on.left.expect("the relay was read");
        assert!((bps / 100 * 80..bps / 100 * 120).contains(&left), "{left}");
        assert_eq!((on.ages, on.bytes), (was.ages, was.bytes), "{bps}");
    }
}

/// #5466 — a window dragged for ten seconds on a slow relay, and then letters for minutes.
/// The encoder is rebuilt at the relay's own rate and stays there: a letter needs no more,
/// and each step of the target up to its ceiling and down again was a new encoder, whose
/// key frame the next letters waited behind.
#[test]
fn letters_after_a_drag_do_not_wait_behind_new_encoders() {
    let screen = |k: u64| match k {
        0..300 => busy(k),
        390.. if k.is_multiple_of(5) => 1_400,
        _ => 0,
    };
    let told = Others {
        ages: true,
        keys: Some((150_000, u64::MAX / 30)),
        rebuilt: true,
        ..Others::default()
    };
    for bps in [400_000, 600_000, 1_000_000] {
        let of = |r| arc_of(&|_| Some(FIELD), &told, steady(bps), 300, r, true, screen);
        let [off, was, on] = [Rules::Off, Rules::Sends, Rules::On].map(of);
        let mean = |r: &Seen| {
            let of: Vec<u64> = r.ages.iter().filter(|a| a.0 >= 60).map(|a| a.1).collect();
            of.iter().sum::<u64>() / of.len() as u64
        };
        let seen = [&off, &was, &on].map(|r| (mean(r), r.rebuilt));
        println!("relay {bps}: before, without relay_held_rate, now {seen:?}");
        let bar = mean(&off) * 11 / 10 + 20;
        assert!(mean(&on) <= bar, "{bps}: {seen:?}");
        assert!(on.rebuilt * 4 < was.rebuilt, "{bps}: {seen:?}");
        assert_eq!(
            mean(&was) > bar,
            bps < 1_000_000,
            "the fault, {bps}: {seen:?}"
        );
    }
}

/// #5466 — the session's encoder changes under it, in place to rebuilt and back: what
/// waits is bounded from the next pass on, or no more.
#[test]
fn a_relay_s_bound_follows_the_encoder_of_the_moment() {
    let encoder = |s: u64| (20..40).contains(&s).then_some(FIELD);
    let of = |r| {
        arc_of(
            &encoder,
            &Others::default(),
            steady(1_500_000),
            60,
            r,
            true,
            busy,
        )
    };
    let on = of(Rules::On);
    for (s, bounded) in on.bounded.iter().enumerate() {
        assert_eq!(*bounded, (20..40).contains(&s), "{s}");
    }
    assert!(of(Rules::Direct).bounded.iter().all(|b| !b));
}
