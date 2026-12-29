// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5465 — a scroll that ends, and typing after it, over the vendored SCTP on
//! `media_delivery`'s shaped link, in real time.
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
use crate::media_delivery::shaped_link::{OpenPath, pair_opened, shaped};

/// The pumps' send channel and message (`peer.rs`).
const DEPTH: usize = 2;
const SLICE: usize = 16 * 1024;
/// A key frame, a scroll's frame and a typed letter's, bytes.
const KEY: usize = 600_000;
const SCROLLED: usize = 8_000;
const TYPED: usize = 2_000;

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
}

impl Pump {
    /// One pass: the screen changed (`real`), or stands still and the last
    /// frame goes again. Returns when it began and what was handed with it.
    async fn pass(&mut self, real: bool, len: usize) -> (Instant, u64) {
        let at = Instant::now();
        loop {
            self.delivery
                .gate_with(&mut self.governor, &self.clock, &self.gauges, false, false);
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

/// Connect; scroll for a second and a half; stop; type. Twice, five seconds
/// and more apart (`SETTLE_KF_MIN_GAP`).
async fn scroll_then_type(bps: u64) -> Seen {
    let queue = Duration::from_millis(300);
    let (a, b) = shaped(bps, Duration::from_millis(10), queue);
    // Under the link's queue, so the link drops nothing.
    let rwnd = u32::try_from(bps / 8 * 300 / 1_000 * 7 / 8).unwrap_or(u32::MAX);
    let taken = Arc::new(AtomicU64::new(0));
    let (agent, viewer) =
        pair_opened(Arc::new(a), Arc::new(b), rwnd, OpenPath::InitAck, taken).await;
    let video = agent
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel::<Bytes>(DEPTH);
    let delivery = DeliverySampler::for_paths(&crate::media_paths::MediaPaths::default());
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
        governor: RateGovernor::new(60, DEPTH, GovernorFlags::default(), 0, None, Instant::now()),
        clock: agent.delivery_clock(),
        gauges: agent.gauges(),
        settle: SettleKeyframeGate::new(SETTLE_KF_MIN_BURST, SETTLE_KF_MIN_GAP),
        tx,
        total: 0,
        sent: 0,
        withheld: 0,
    };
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
        for _ in 0..45 {
            pump.pass(true, SCROLLED).await;
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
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
    let seen = Seen {
        typed,
        sent: pump.sent,
        withheld: pump.withheld,
    };
    drop(pump);
    let _ = sender.await;
    let _ = agent.close().await;
    let _ = viewer.close().await;
    seen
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
