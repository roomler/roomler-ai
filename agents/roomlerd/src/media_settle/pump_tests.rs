// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5465 — a scroll that ends, and typing after it, over the vendored SCTP on
//! `media_delivery`'s shaped link, in real time; and the watch's wiring to an
//! association and to a live peer connection.
//!
//! The pass is a data-channel pump's, in its order: the delivery sampler's
//! gate, again every 2 ms while the send channel is full; the frame's
//! reading; the settle gate and the pumps' one question of it
//! (`DeliverySampler::holds_settle`); the frame into a channel two deep, and
//! the sampler told of it. The send task writes 16 KiB messages, as the pumps'
//! do. The frames are of fixed sizes, not an encoder's.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::mpsc;
use webrtc::sctp::association::delivery::DeliveryClock;
use webrtc::sctp::association::gauges::GaugeReader;
use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;

use crate::encode::governor::{GovernorFlags, RateGovernor};
use crate::encode::rate_profile::{SETTLE_KF_MIN_BURST, SETTLE_KF_MIN_GAP, SettleKeyframeGate};
use crate::media_delivery::DeliverySampler;
use crate::media_delivery::shaped_link::{OpenPath, ShapedConn, pair_opened, shaped};
use crate::media_paths::MediaPaths;

/// The pumps' send channel and message (`peer.rs`).
const DEPTH: usize = 2;
const SLICE: usize = 16 * 1024;
/// A key frame, a scroll's frame and a typed letter's, bytes.
const KEY: usize = 600_000;
const SCROLLED: usize = 8_000;
const TYPED: usize = 2_000;

/// A key frame on its way, or arrived.
#[derive(Clone, Copy, Debug)]
struct Key {
    at: Instant,
    /// The acknowledged count that ends it: two packets short, as the rule's,
    /// since the viewer may hold the last one's SACK until the next frame.
    until: u64,
    /// The last look that found it under way, and the one that found it there.
    still: Duration,
    took: Duration,
    /// Whether the settle key frames were withheld then.
    holds: bool,
}

struct Pump {
    delivery: DeliverySampler,
    governor: RateGovernor,
    clock: DeliveryClock,
    gauges: GaugeReader,
    settle: SettleKeyframeGate,
    tx: mpsc::Sender<Bytes>,
    /// All the bytes handed so far.
    total: u64,
    /// The settle key frames that went, and those the path held back.
    sent: u32,
    withheld: u32,
    going: Option<Key>,
    keys: Vec<Key>,
}

impl Pump {
    /// The gate's look, and whether the key frame on its way has arrived.
    fn look(&mut self) {
        let began = Instant::now();
        self.delivery
            .gate_with(&mut self.governor, &self.clock, &self.gauges, false, false);
        let Some(mut key) = self.going.take() else {
            return;
        };
        if self.clock.read().acked_bytes < key.until {
            key.still = began.saturating_duration_since(key.at);
            self.going = Some(key);
        } else {
            key.took = key.at.elapsed();
            key.holds = self.delivery.holds_settle(false, true);
            self.keys.push(key);
        }
    }

    /// The screen moves for 45 passes, a frame of [`SCROLLED`] bytes each.
    async fn scroll(&mut self, gap: Duration) {
        for _ in 0..45 {
            self.pass(true, SCROLLED).await;
            tokio::time::sleep(gap).await;
        }
    }

    /// Nothing moves until `end`: a pass each 60 ms, and a look between them.
    async fn still(&mut self, end: Instant) {
        while Instant::now() < end {
            self.pass(false, 200).await;
            for _ in 0..12 {
                tokio::time::sleep(Duration::from_millis(5)).await;
                self.look();
            }
        }
    }

    /// One pass: the screen changed (`real`), or stands still and the last
    /// frame goes again. Returns when it began and what was handed with it.
    async fn pass(&mut self, real: bool, len: usize) -> (Instant, u64) {
        let at = Instant::now();
        loop {
            self.look();
            if self.tx.capacity() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.delivery
            .on_frame_with(&mut self.governor, &self.clock, &self.gauges);
        // The session's first frame is a key frame.
        let mut key = self.total == 0;
        if real {
            self.settle.note_real_frame();
        } else if self.settle.should_fire_on_settle(Instant::now()).is_some() {
            if self.delivery.holds_settle(false, true) {
                self.withheld += 1;
            } else {
                self.sent += 1;
                key = true;
            }
        }
        let len = if key { KEY } else { len };
        self.tx.try_send(Bytes::from(vec![0x5a; len])).unwrap();
        self.total += len as u64;
        self.delivery.on_handed(len as u64);
        if key {
            self.delivery.note_key_frame();
            self.going = Some(Key {
                at,
                until: self.total - 2 * u64::from(self.gauges.peek().max_payload),
                still: Duration::ZERO,
                took: Duration::ZERO,
                holds: false,
            });
        }
        (at, self.total)
    }

    /// Waits, a pass each 60 ms, until all that was handed is acknowledged.
    async fn rest(&mut self) {
        let from = Instant::now();
        let all = self.total;
        while self.clock.read().acked_bytes < all {
            assert!(from.elapsed() < Duration::from_secs(20), "never delivered");
            self.pass(false, 200).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }
}

/// What a person saw: how long each typed letter took to be acknowledged,
/// the longest, and what became of the settle key frames.
#[derive(Debug)]
struct Seen {
    typed: Duration,
    sent: u32,
    withheld: u32,
}

/// Connects over `link`, whose peer reads through a window of `rwnd` bytes,
/// runs `session` on the pump, and closes.
async fn on_link<T>(
    link: (ShapedConn, ShapedConn),
    rwnd: u32,
    open: OpenPath,
    session: impl AsyncFnOnce(&mut Pump) -> T,
) -> T {
    let taken = Arc::new(AtomicU64::new(0));
    let (agent, viewer) = pair_opened(Arc::new(link.0), Arc::new(link.1), rwnd, open, taken).await;
    let video = agent
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel::<Bytes>(DEPTH);
    let delivery = DeliverySampler::for_paths(&MediaPaths::default());
    let count = delivery.pump_count();
    let sender = tokio::spawn(async move {
        while let Some(wire) = rx.recv().await {
            let mut unsent = count.unsent(wire.len());
            for from in (0..wire.len()).step_by(SLICE) {
                let to = (from + SLICE).min(wire.len());
                if video.write(&wire.slice(from..to)).await.is_err() {
                    return;
                }
                unsent.sent(to - from);
            }
        }
    });
    let mut pump = Pump {
        delivery,
        governor: governor(),
        clock: agent.delivery_clock(),
        gauges: agent.gauges(),
        settle: SettleKeyframeGate::new(SETTLE_KF_MIN_BURST, SETTLE_KF_MIN_GAP),
        tx,
        total: 0,
        sent: 0,
        withheld: 0,
        going: None,
        keys: Vec::new(),
    };
    // What never comes fails the test, and does not hang it.
    let seen = tokio::time::timeout(Duration::from_secs(60), session(&mut pump));
    let seen = seen.await.expect("the session waits for what never comes");
    drop(pump);
    let _ = sender.await;
    let _ = agent.close().await;
    let _ = viewer.close().await;
    seen
}

fn governor() -> RateGovernor {
    RateGovernor::new(60, DEPTH, GovernorFlags::default(), 0, None, Instant::now())
}

/// Connect; scroll for a second and a half; stop; type. Twice, five seconds
/// and more apart (`SETTLE_KF_MIN_GAP`).
async fn scroll_then_type(bps: u64) -> Seen {
    let queue = Duration::from_millis(300);
    let link = shaped(bps, Duration::from_millis(10), queue);
    // Under the link's queue, so the link drops nothing.
    let rwnd = u32::try_from(bps / 8 * 300 / 1_000 * 7 / 8).unwrap_or(u32::MAX);
    on_link(link, rwnd, OpenPath::InitAck, async |pump| {
        let mut typed = Duration::ZERO;
        for _ in 0..2 {
            // The opening key frame, or a screen nothing moves on.
            let began = Instant::now();
            pump.pass(false, 200).await;
            pump.rest().await;
            tokio::time::sleep(
                (SETTLE_KF_MIN_GAP + Duration::from_millis(100)).saturating_sub(began.elapsed()),
            )
            .await;
            pump.scroll(Duration::from_millis(33)).await;
            for _ in 0..3 {
                pump.pass(false, 200).await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            for _ in 0..5 {
                let (at, all) = pump.pass(true, TYPED).await;
                while pump.clock.read().acked_bytes < all {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                typed = typed.max(at.elapsed());
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }
        Seen {
            typed,
            sent: pump.sent,
            withheld: pump.withheld,
        }
    })
    .await
}

/// The reported fault: a direct path of 4 Mbit/s. The opening key frame took
/// 1.2 s to arrive, so the path is known not to carry one unnoticed before
/// the first scroll ends. What is typed after it arrives as typing does, and
/// neither scroll's settle key frame goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_after_a_scroll_does_not_wait_for_a_settle_key_frame() {
    let seen = scroll_then_type(4_000_000).await;
    println!("4 Mbit/s direct: {seen:?}");
    assert!(
        seen.typed < Duration::from_millis(400),
        "a typed letter waited behind a key frame: {seen:?}"
    );
    assert_eq!((seen.sent, seen.withheld), (0, 2), "{seen:?}");
}

/// Connects on 100 Mbit/s and 20 ms, and scrolls three times: two that end
/// inside the first hold of the opening key frame's word, and one after it.
/// Each key frame, and the settle key frames that went and that did not.
async fn three_scrolls(open: OpenPath) -> (Vec<Key>, u32, u32) {
    let ms = Duration::from_millis;
    let link = shaped(100_000_000, ms(10), ms(300));
    // A browser's own window.
    on_link(link, 4_700_000, open, async |pump| {
        let began = Instant::now();
        for end in [5_200, 11_500, 26_000] {
            pump.still(began + ms(end)).await;
            pump.scroll(ms(16)).await;
        }
        pump.still(Instant::now() + ms(2_000)).await;
        (std::mem::take(&mut pump.keys), pump.sent, pump.withheld)
    })
    .await
}

/// A fast direct path keeps its settle key frames where it carries one in the
/// bound, and how it was opened decides that (100 Mbit/s, 20 ms). Opened by the
/// peer's INIT ACK, SCTP starts slow: the first key frame waits for the window,
/// which is no word against the path, and each later one takes about 90 ms.
/// Every one goes. Opened by the peer's COOKIE ECHO there is no slow start, so
/// the window creeps: the first takes over a second, and the next, once the
/// hold is up, about 350 ms still. A letter would wait for it, so it is
/// withheld again. The times are a runner's, so each key frame is held to what
/// it really took.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fast_path_keeps_them_where_its_window_carries_one() {
    /// The path's delay, and what a runner's timers add to it.
    const PATH: Duration = Duration::from_millis(50);
    /// The opening key frame cannot read as slow before this: the bound, the
    /// path's 20 ms, and as much for each of the seven doublings by which the
    /// window opens. A loaded runner takes longer, and then it may.
    const OPENED: Duration = super::NOTICED.saturating_add(Duration::from_millis(8 * 20));
    let (slow_start, creeping) = tokio::join!(
        three_scrolls(OpenPath::InitAck),
        three_scrolls(OpenPath::CookieEcho)
    );
    println!("INIT ACK: {slow_start:?}");
    println!("COOKIE ECHO: {creeping:?}");
    let (keys, sent, withheld) = slow_start;
    if keys[0].took < OPENED {
        assert!(
            !keys[0].holds,
            "the window's opening is not the path's doing: {keys:?}"
        );
    }
    // An opening that did read as slow holds the first two for its 20 s.
    if !keys[0].holds && keys.iter().skip(1).all(|k| k.took < super::NOTICED) {
        assert_eq!((sent, withheld), (3, 0), "{keys:?}");
    }
    let (keys, sent, withheld) = creeping;
    assert!(keys[0].still > Duration::from_millis(600), "{keys:?}");
    // The scrolls' times are for an opening that is over before the first ends.
    if keys[0].took < Duration::from_secs(5) {
        assert_eq!((sent, withheld), (1, 2), "{keys:?}");
    }
    for key in &keys {
        // Slow where a look found it under way past the bound, fast where it was
        // there before it. Between the two either is right.
        if key.still > super::NOTICED + PATH {
            assert!(key.holds, "{keys:?}");
        }
        if key.took < super::NOTICED {
            assert!(!key.holds, "{keys:?}");
        }
    }
}

/// A new association carries the session: the pump's next pass finds its
/// clock, and the old one's verdict goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_association_lets_go() {
    let link = || {
        shaped(
            100_000_000,
            Duration::from_millis(1),
            Duration::from_millis(300),
        )
    };
    on_link(link(), 0, OpenPath::InitAck, async |old| {
        old.look();
        old.delivery.settle.as_mut().unwrap().fit.slow = Some((Instant::now(), super::HOLD_MOST));
        old.look();
        assert!(old.delivery.holds_settle(false, true));
        on_link(link(), 0, OpenPath::InitAck, async |new| {
            old.clock = new.clock.clone();
            old.gauges = new.gauges.clone();
            old.look();
            assert!(!old.delivery.holds_settle(false, true));
            let watch = old.delivery.settle.as_ref().unwrap();
            assert!(watch.gauges.as_ref().unwrap().same(&new.gauges));
        })
        .await;
    })
    .await;
}

/// The encode stage's order: its send task has given a frame to SCTP before the
/// pump hears of it, so the pump's count is short by that frame, below 0 here.
/// The sum with SCTP's own bytes wraps back to what is ahead of it. Where the
/// frame has arrived already, the sum is below 0 too, and nothing is out: a
/// load of the frame's own bytes, not of 2^64.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_sent_before_the_pump_counts_it_is_no_load_yet() {
    const AHEAD: usize = 60_000;
    const FRAME: usize = 20_000;
    let short = 0_u64.wrapping_sub(FRAME as u64);
    let link = shaped(
        4_000_000,
        Duration::from_millis(10),
        Duration::from_millis(300),
    );
    on_link(link, 0, OpenPath::InitAck, async |pump| {
        fn watch(pump: &Pump) -> &super::SettleWatch {
            pump.delivery.settle.as_ref().unwrap()
        }
        pump.look();
        pump.tx.try_send(Bytes::from(vec![0; AHEAD])).unwrap();
        pump.delivery.on_handed(AHEAD as u64);
        pump.tx.try_send(Bytes::from(vec![0; FRAME])).unwrap();
        while watch(pump).pump.now() != short {
            tokio::task::yield_now().await;
        }
        let out = watch(pump).read().unwrap().out;
        assert!((1..=AHEAD as u64).contains(&out), "{out}");
        pump.look();
        pump.delivery.on_handed(FRAME as u64);
        let load = watch(pump).fit.last.unwrap();
        assert!((FRAME..=AHEAD + FRAME).contains(&(load.bytes as usize)));

        pump.tx.try_send(Bytes::from(vec![0; FRAME])).unwrap();
        while pump.clock.read().acked_bytes < (AHEAD + 2 * FRAME) as u64 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(watch(pump).pump.now(), short);
        assert_eq!(watch(pump).read().unwrap().out, 0);
        pump.look();
        pump.delivery.on_handed(FRAME as u64);
        let load = watch(pump).fit.last.unwrap();
        assert_eq!(load.bytes, FRAME as u64);
    })
    .await;
}

/// The pumps' own calls on a live peer connection: `gate` at each pass is what
/// feeds the rule. A key frame is handed and never arrives, so the next passes
/// find it slow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pumps_gate_feeds_the_rule() {
    let (viewer, device, _opened) = crate::media_probe::tests::connected().await;
    // One acknowledgement on the device's association, for a first delay.
    let dc = device
        .create_data_channel("video-bytes", None)
        .await
        .unwrap();
    let mut delivery = DeliverySampler::for_paths(&MediaPaths::default());
    let mut governor = governor();
    let session = bson::oid::ObjectId::new();
    let mut pass = |delivery: &mut DeliverySampler| {
        delivery.gate(&device, &mut governor, session, false, false);
        delivery.holds_settle(false, true)
    };
    assert!(!pass(&mut delivery));
    delivery.on_handed(KEY as u64);
    delivery.note_key_frame();
    let by = Instant::now() + Duration::from_secs(20);
    while !pass(&mut delivery) {
        assert!(Instant::now() < by, "the pump's gate never said so");
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
    drop(dc);
    let _ = viewer.close().await;
    let _ = device.close().await;
}
