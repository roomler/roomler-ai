// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5424 — the lossy direct path with the agent's own rate controller in the
//! loop: the pump's order of calls on a direct session (the send channel's
//! gate, the viewer's window, the drain, the divisor, the tick, the encode),
//! the real [`RateGovernor`], and a viewer that reports each second as a
//! browser does. The load is a person's: typing, a scroll of 1 to 3 s that
//! wants several Mbit/s, then a still screen. The encoder spends its target up
//! to what the content wants.
//!
//! It runs on the real clock, which the controller reads by itself.

use super::*;
use crate::encode::controller::{DEFER_MOTION_MIN_BYTES, DEFER_QUIET, OpenerGrace};
use crate::encode::governor::{GateSkip, GovernorFlags, RateGovernor, WindowSenderStats};
use crate::encode::rate_profile;
use crate::encode::viewer_rate::{self, ViewerFeedback};
use crate::media_inflight::{SendWait, SendWaitSince};
use crate::media_queue::{Queue, Sctp, Waiting, Writing};

const FPS: u32 = 30;
const CAPTURE: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
/// The FFmpeg pump's send channel on a direct path (`peer.rs`).
const SEND_DEPTH: usize = 6;
/// The target a direct session's ladder reached in the field.
const CEILING: u32 = 64_000_000;
/// The desktop of #5466's field sessions: its floor on a direct path is 2.46
/// Mbit/s.
const DESKTOP: (u32, u32) = (2560, 1600);
const TICK: Duration = Duration::from_secs(1);

/// What the screen wants of each captured frame, bytes; `None`: nothing moved.
/// `scroll`: a scrolled frame's bytes.
pub(super) fn person(seed: u64, frames: usize, scroll: usize) -> Vec<Option<(usize, bool)>> {
    let mut s = seed ^ 0x5c40_1100;
    let mut out = Vec::with_capacity(frames);
    let fps = FPS as usize;
    while out.len() < frames {
        // 3 to 6 s of typing: a key every 100 to 250 ms repaints a little.
        let typing = fps * 3 + draw(&mut s) as usize % (fps * 3);
        let mut next = 0;
        for k in 0..typing {
            let hit = k >= next;
            if hit {
                next = k + 3 + draw(&mut s) as usize % 5;
            }
            out.push(hit.then(|| (400 + draw(&mut s) as usize % 1_800, false)));
        }
        // 1 to 3 s of scrolling.
        for _ in 0..fps + draw(&mut s) as usize % (fps * 2) {
            let len = scroll / 2 + draw(&mut s) as usize % scroll;
            out.push(Some((len, true)));
        }
        // 2 to 5 s of reading: a clock or a caret now and then.
        for k in 0..fps * 2 + draw(&mut s) as usize % (fps * 3) {
            out.push((k % 15 == 0).then(|| (60 + draw(&mut s) as usize % 240, false)));
        }
    }
    out.truncate(frames);
    out
}

/// What stands between the screen and the path (#5485): the limit by loss is
/// on where it says so, and the pump's byte gate stands before the encoder.
#[derive(Clone, Copy)]
pub(super) struct Paced {
    pub(super) limit: bool,
    /// As on a relayed session: its ceiling, its gate and its controller, and
    /// `Some(true)` lets the limit there all the same.
    pub(super) relay: Option<bool>,
    pub(super) encoder: Encoder,
    pub(super) queue_time: QueueTime,
    /// How long the path is: the browser's report of it.
    pub(super) one_way: Duration,
    /// As a session opens: with a key frame of so many bytes, and while that goes
    /// out no window is a reading (FR-119's opener rule).
    pub(super) opens: Option<usize>,
    /// What the pair remembers, bits a second.
    pub(super) remembered: Option<u32>,
    /// On a relay, the pump's own byte gate ([`pumps_budget`]): 450 ms of what the path
    /// was read to carry. Without it 450 ms of the ceiling, which is more on a slow relay.
    pub(super) pumps_gate: bool,
}

/// The media paths `queue_time` and `relay_queue_time` (#5466): off, on, and with a
/// frame's wait ended where SCTP takes it, as the pump's own ledger ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum QueueTime {
    Off,
    Agent,
    On,
}

impl Paced {
    /// A direct session whose encoder takes any rate.
    pub(super) fn direct(limit: bool) -> Self {
        Self {
            limit,
            relay: None,
            encoder: Encoder::Asked,
            queue_time: QueueTime::On,
            one_way: ONE_WAY,
            opens: None,
            remembered: None,
            pumps_gate: false,
        }
    }
}

/// The bytes the FFmpeg pump lets wait on a relay that was read to carry `pipe_bps`. A
/// copy: the pump has these lines in its loop, and
/// [`the_cell_s_copy_of_the_pump_s_byte_gate`] holds the two together.
fn pumps_budget(pipe_bps: Option<u32>) -> usize {
    let most = crate::encode::relay_max_bps();
    let reference = rate_profile::constrained_queue_reference_bps(most, pipe_bps, true);
    rate_profile::constrained_queue_budget_bytes(reference)
}

#[test]
fn the_cell_s_copy_of_the_pump_s_byte_gate() {
    let bare = |s: &str| s.split_whitespace().collect::<String>();
    let pump = bare(include_str!("../../../peer.rs"));
    for lines in [
        "let constrained_queue_budget =
            crate::encode::rate_profile::constrained_queue_budget_bytes(crate::encode::relay_max_bps());",
        "let measured = governor.pipe_bps(std::time::Instant::now(), constrained);
        let reference = crate::encode::rate_profile::constrained_queue_reference_bps(
            crate::encode::relay_max_bps(),
            measured,
            constrained_queue_measured,
        );
        if reference == crate::encode::relay_max_bps() {
            constrained_queue_budget
        } else {
            crate::encode::rate_profile::constrained_queue_budget_bytes(reference)
        }",
    ] {
        assert_eq!(pump.matches(&bare(lines)).count(), 1, "{lines}");
    }
    let of = [None, Some(9_000_000), Some(1_200_000), Some(100_000)].map(pumps_budget);
    assert_eq!(of, [168_750, 168_750, 67_500, 16_384]);
}

/// What the encoder makes of its rate.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Encoder {
    /// What the screen asks, up to the rate, which it takes as it is.
    Asked,
    /// All of its rate's rung whenever anything moved. `rungs`: the governor
    /// knows the ladder. `rebuilds`: a move is a new encoder, 3 s after the
    /// last at the soonest, whose first picture is a key frame.
    Rung { rungs: bool, rebuilds: bool },
    /// What the screen asks, up to a frame's share of this rate, bits a second: one that
    /// is rebuilt for another, and on a relay only once the screen is still. `grows`: a
    /// picture is larger the longer the last one is ago, as the field's QSV made them at
    /// 4.8 Mbit/s: with the pictures a second to the power -0.4, 30 KB at most.
    Kept { bps: u32, grows: bool },
    /// [`Self::Kept`], opened at the session's first target and really rebuilt, as the
    /// pump does it on a relay: once the screen was still for 1.2 s and the target is
    /// 40 % away, or the last one is 15 s old, a new one opens at the target, takes over
    /// a second later and begins with a key frame.
    Rebuilt { grows: bool },
}

/// The encoder of [`Encoder::Rebuilt`].
struct Running {
    bps: u32,
    since: Instant,
    /// The last picture that was motion (`DEFER_MOTION_MIN_BYTES`).
    moved: Instant,
    /// The one that opens: when it takes over, and its rate.
    next: Option<(Instant, u32)>,
}

impl Running {
    /// Whether another encoder took over.
    fn turns(&mut self, target: u32, now: Instant) -> bool {
        if let Some((_, bps)) = self.next.take_if(|n| now >= n.0) {
            (self.bps, self.since) = (bps, now);
            return true;
        }
        let far = target.abs_diff(self.bps) >= self.bps / 10 * 4;
        let old = now - self.since >= Duration::from_secs(15);
        let still = now - self.moved >= DEFER_QUIET;
        if self.next.is_none() && still && target != self.bps && (far || old) {
            self.next = Some((now + Duration::from_secs(1), target));
        }
        false
    }
}

/// A desktop's key frame, bytes.
pub(super) const KEY_FRAME: usize = 300_000;

#[derive(Debug, Default)]
pub(super) struct Looped {
    /// ms from each change's capture to the first frame at the viewer that
    /// shows it, whether or not the change's own frame was sent; and of the
    /// scrolled ones.
    seen: Vec<f64>,
    scrolled: Vec<f64>,
    /// ms from each sent frame's capture to its last byte at the viewer.
    ages: Vec<f64>,
    never: usize,
    skipped: usize,
    /// The target at each second, Mbit/s.
    pub(super) target: Vec<f64>,
    t3: u64,
    pub(super) kbytes: u64,
    /// Of each change, as `seen`; the agent's packets, and those lost.
    pub(super) waits: Vec<Option<f64>>,
    pub(super) packets: u64,
    pub(super) lost: u64,
    pub(super) limit: Option<webrtc::sctp::association::gauges::LossLimit>,
    /// The encoder's moves from one rung to another.
    pub(super) moves: usize,
    /// How often the pump's own gate shut, how often the target fell, and why
    /// it moved.
    trips: usize,
    cuts: usize,
    causes: String,
    /// At each frame's gate, KB: what waits in the agent, in SCTP, and what is
    /// out and not acknowledged.
    waiting: Vec<[f64; 3]>,
    /// Each second, Mbit/s: what the governor takes the path for, and the rate of an
    /// [`Encoder::Rebuilt`]; 0 for none.
    pipe: Vec<f64>,
    encoder: Vec<f64>,
    /// What the session leaves its pair, bits a second.
    left: Option<u32>,
    /// When each frame's last byte was at the viewer, s.
    came: Vec<Option<f64>>,
}

async fn looped(weather: Weather, seed: u64, on: bool, secs: usize, scroll: usize) -> Looped {
    let want = person(seed, secs * FPS as usize, scroll);
    let path = lossy_path(Some(weather), None, seed);
    over(path, want, on, None).await
}

/// `want` over `path`, recovering by time where `on`.
pub(super) async fn over(
    path: Path,
    want: Vec<Option<(usize, bool)>>,
    on: bool,
    paced: Option<Paced>,
) -> Looped {
    let n = want.len();
    let came: Arc<StdMutex<Vec<Option<Instant>>>> = Arc::new(StdMutex::new(vec![None; n]));
    let (agent, viewer) = associate(path.agent, path.viewer, Arc::clone(&came), on).await;
    let stream = agent
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let relay = paced.and_then(|p| p.relay);
    let relayed = relay.is_some();
    let top = if relayed {
        crate::encode::relay_max_bps()
    } else {
        CEILING
    };
    let encoder = paced.map_or(Encoder::Asked, |p| p.encoder);
    let one_way = paced.map_or(ONE_WAY, |p| p.one_way);
    if paced.is_some_and(|p| p.limit) {
        agent.limit_by_loss().await;
    }
    let gauges = agent.gauges();
    let start = Instant::now();
    let captured = move |k: usize| start + CAPTURE * k as u32;
    let feedback = Arc::new(ViewerFeedback::new());
    let sent: Arc<StdMutex<Vec<(usize, usize)>>> = Arc::default();
    let written = Arc::new(AtomicU64::new(0));
    // The pump's ledger: bytes handed to the send task and not yet to SCTP, and
    // the frame it writes.
    let inflight = Arc::new(AtomicU64::new(0));
    let head: Arc<StdMutex<Option<usize>>> = Arc::default();
    let (send_wait, mut waited, mut wait_ema_ms) =
        (Arc::<SendWait>::default(), SendWaitSince::default(), 0.0);
    let queue_time = paced.map_or(QueueTime::Off, |p| p.queue_time);
    let mut governor = RateGovernor::new(
        FPS,
        SEND_DEPTH,
        GovernorFlags {
            queue_time: queue_time != QueueTime::Off,
            relay_queue_time: queue_time != QueueTime::Off,
            ..GovernorFlags::default()
        },
        0,
        paced.and_then(|p| p.remembered),
        Instant::now(),
    );
    let waiting = (queue_time != QueueTime::Off).then(|| {
        let sctp = || Sctp(gauges.clone(), agent.delivery_clock());
        let sctp = (queue_time == QueueTime::On).then(sctp);
        let find = move || Some(Box::new(sctp.clone()?) as Box<dyn Queue>);
        Arc::new(Waiting::on(find, governor.goodput_sink()))
    });
    let (tx, mut rx) = mpsc::channel::<(usize, usize)>(SEND_DEPTH);
    let sender = {
        let (stream, written, sent) = (stream, Arc::clone(&written), Arc::clone(&sent));
        let (inflight, head) = (Arc::clone(&inflight), Arc::clone(&head));
        let (send_wait, waiting) = (Arc::clone(&send_wait), waiting.clone());
        let sink = governor.goodput_sink();
        tokio::spawn(async move {
            while let Some((k, len)) = rx.recv().await {
                *head.lock().unwrap() = Some(k);
                let began = Instant::now();
                let writing = waiting.as_ref();
                let writing = writing.map(|w| w.writing(len, captured(k)));
                if !write_frame(&stream, k, len).await {
                    return;
                }
                sent.lock().unwrap().push((k, len));
                send_wait.sent(captured(k), Instant::now());
                written.fetch_add(len as u64, Ordering::Relaxed);
                inflight.fetch_sub(len as u64, Ordering::Relaxed);
                *head.lock().unwrap() = None;
                // With no association to ask, the video's own bytes.
                let own = (queue_time == QueueTime::Agent).then_some(len as u64);
                let carried = writing.as_ref().and_then(Writing::carried).or(own);
                sink.record_on(len as u64, began.elapsed(), k == 0, carried);
                if let Some(w) = writing {
                    w.taken();
                }
            }
        })
    };
    // The browser's stats tick (`rc-hop-stats.ts`), a one-way trip late.
    let reporter = {
        let (came, sent, feedback) = (Arc::clone(&came), Arc::clone(&sent), Arc::clone(&feedback));
        tokio::spawn(async move {
            let mut told = std::collections::HashSet::new();
            let mut last: Option<(Instant, Instant)> = None;
            for t in 1.. {
                let at = start + Duration::from_millis(500) + TICK * t;
                tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
                let sent = sent.lock().unwrap().clone();
                let mut new: Vec<(Instant, Instant, usize)> = {
                    let came = came.lock().unwrap();
                    let new = sent.iter().filter(|(k, _)| !told.contains(k));
                    new.filter_map(|&(k, len)| came[k].map(|at| (captured(k), at, len)))
                        .collect()
                };
                told.extend(
                    sent.iter()
                        .map(|s| s.0)
                        .filter(|&k| came.lock().unwrap()[k].is_some()),
                );
                new.sort_by_key(|f| f.1);
                let ages: Vec<u128> = new.iter().map(|f| (f.1 - f.0).as_millis()).collect();
                let ms16 = |v: u128| u16::try_from(v).unwrap_or(u16::MAX);
                let mut drift: Option<i64> = None;
                for &(cap, at, _) in &new {
                    if let Some((c0, a0)) = last {
                        let wire = cap.saturating_duration_since(c0).as_millis() as i64;
                        let took = at.saturating_duration_since(a0).as_millis() as i64;
                        if wire > 0 && wire <= 5_000 && took <= 5_000 {
                            *drift.get_or_insert(0) += (took - wire).clamp(-1_000, 1_000);
                        }
                    }
                    last = Some((cap, at));
                }
                tokio::time::sleep(one_way).await;
                feedback.store_report(viewer_rate::pack_report(new.len() as u32, false));
                if let Some(&least) = ages.iter().min() {
                    let avg = ms16(ages.iter().sum::<u128>() / ages.len() as u128);
                    let rtt = (one_way * 2).as_millis() as u16 + 2;
                    feedback.store_age(viewer_rate::pack_age_with_arrival(
                        avg,
                        ms16(least),
                        rtt,
                        avg.max(1),
                    ));
                }
                if let Some(q) = drift {
                    let bps = new.iter().map(|f| f.2 as u32 * 8).sum();
                    let q = q.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
                    feedback.store_link(viewer_rate::pack_link(bps, q));
                }
            }
        })
    };
    let floor = crate::encode::area_min_bitrate_bps(DESKTOP.0, DESKTOP.1, relayed);
    let ladder = crate::encode::aimd::Ladder::Legacy;
    if let Encoder::Rung {
        rungs: true,
        rebuilds,
    } = encoder
    {
        governor.note_rungs(Some(crate::encode::send_limit::Rungs {
            ladder,
            key_frame: rebuilds,
        }));
    }
    // The encoder's rung, and when it last moved.
    let mut runs: Option<(u32, Instant)> = None;
    let mut running: Option<Running> = None;
    let mut r = Looped::default();
    let mut encoded_at = start;
    // A change that was skipped is in the next frame, whatever moved since.
    let mut owed: Option<usize> = None;
    let mut shut = false;
    // The pictures the gate skipped since the governor heard last: with none, a window in
    // which no send blocks reads as a stall on the way, and does not count.
    let mut skips = 0;
    let mut key = paced.and_then(|p| p.opens);
    let mut grace = key.map(|_| OpenerGrace::default());
    for (k, want) in want.iter().enumerate() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(captured(k))).await;
        if k % FPS as usize == 0 {
            r.target.push(f64::from(governor.applied_bps()) / 1e6);
            let mbit = |bps: Option<u32>| f64::from(bps.unwrap_or(0)) / 1e6;
            r.pipe
                .push(mbit(governor.pipe_bps(Instant::now(), relayed)));
            r.encoder.push(mbit(running.as_ref().map(|e| e.bps)));
        }
        if let Some((len, _)) = *want {
            owed = Some(owed.map_or(len, |o| o.max(len)));
        }
        let limit = crate::media_delivery::limit_by_loss(&gauges, relay == Some(false));
        governor.note_send_limit(limit, Instant::now());
        let ceiling = governor.effective_ceiling(top, relayed);
        let g = gauges.peek();
        let waits = inflight.load(Ordering::Relaxed) as usize;
        r.waiting
            .push([waits as u64, g.pending_bytes, g.inflight_bytes].map(|b| b as f64 / 1e3));
        let gated = paced.is_some() && {
            let head = *head.lock().unwrap();
            let head_ms = head.map_or(0.0, |k| captured(k).elapsed().as_secs_f64() * 1e3);
            if let Some(avg) = waited.avg_ms(&send_wait) {
                wait_ema_ms = 0.7 * wait_ema_ms + 0.3 * avg;
            }
            let wait = head_ms.max(wait_ema_ms);
            // As the pump: asked on every pass, whatever the byte gate says.
            let now = Instant::now();
            let rebuilds = matches!(
                encoder,
                Encoder::Kept { .. }
                    | Encoder::Rebuilt { .. }
                    | Encoder::Rung { rebuilds: true, .. }
            );
            let carried = governor.queue_bps(now, relayed, Some(rebuilds), ceiling);
            let waiting = waiting.as_ref();
            let in_time = waiting.is_some_and(|w| w.shuts_at(waits, ceiling, carried, 150, now));
            let bytes = if relayed {
                let budget = match paced.is_some_and(|p| p.pumps_gate) {
                    true => pumps_budget(governor.pipe_bps(now, true)),
                    false => rate_profile::constrained_queue_budget_bytes(ceiling),
                };
                waits >= budget
            } else {
                rate_profile::direct_gate_trips(
                    waits,
                    rate_profile::direct_queue_budget_bytes_at(ceiling, 150),
                    rate_profile::direct_queue_hard_budget_bytes_at(ceiling, 100, 150),
                    wait,
                    150,
                )
            };
            bytes || in_time
        };
        r.trips += usize::from(gated && !shut);
        shut = gated;
        if tx.capacity() == 0 || gated {
            governor.on_gate_skip(GateSkip::Backpressure(Instant::now()));
            r.skipped += usize::from(want.is_some());
            skips += u32::from(want.is_some());
            continue;
        }
        if let Some(grace) = grace.as_mut() {
            grace.on_frame(waits, Instant::now());
            governor.note_window_sender(WindowSenderStats {
                inflight_bytes: waits,
                budget_bytes: usize::MAX,
                stalled_passes: 0,
                opening: !grace.done(),
                gate_skips: std::mem::take(&mut skips),
                send_wait_max_ms: 0.0,
                send_wait_avg_ms: None,
                frames_sent: 0,
            });
        }
        let bytes = written.load(Ordering::Relaxed);
        governor.tick_viewer_window(
            Instant::now(),
            FPS,
            || feedback.take_report(),
            || feedback.take_age(),
            || feedback.take_link(),
            relayed,
            |own| own,
            bytes,
        );
        if governor.draining(Instant::now()) || governor.should_skip_delta_frame(false) {
            r.skipped += usize::from(want.is_some());
            continue;
        }
        if let Some(e) = running.as_mut()
            && e.turns(governor.applied_bps(), Instant::now())
        {
            r.moves += 1;
            key = Some(KEY_FRAME);
            owed = owed.or(key);
        }
        let Some(len) = owed else { continue };
        let was = governor.applied_bps();
        governor.pre_encode_tick(ceiling, floor, relayed, tx.capacity(), Instant::now());
        r.cuts += usize::from(governor.applied_bps() < was);
        let now = Instant::now();
        let span = (now - encoded_at).min(Duration::from_secs(1));
        encoded_at = now;
        let len = match encoder {
            Encoder::Asked => {
                let most = f64::from(governor.applied_bps()) * span.as_secs_f64() / 8.0;
                len.min(most as usize).max(16)
            }
            Encoder::Kept { grows, .. } | Encoder::Rebuilt { grows } => {
                let bps = match encoder {
                    Encoder::Kept { bps, .. } => bps,
                    _ => {
                        let first = || Running {
                            bps: governor.applied_bps(),
                            since: now,
                            moved: now,
                            next: None,
                        };
                        running.get_or_insert_with(first).bps
                    }
                };
                let share = f64::from(bps / FPS / 8);
                let frames = (span.as_secs_f64() * f64::from(FPS)).max(1.0);
                let most = match grows {
                    true => (share * frames.powf(0.4)).min(30_000.0),
                    false => share,
                };
                len.min(most as usize).max(16)
            }
            Encoder::Rung { rebuilds, .. } => {
                let rung = ladder.coarsen(governor.applied_bps());
                let (runs_at, since) = *runs.get_or_insert((rung, start));
                let may = !rebuilds || now - since >= Duration::from_secs(3);
                if rung != runs_at && may {
                    runs = Some((rung, now));
                    r.moves += 1;
                }
                if rebuilds && r.moves > 0 && runs == Some((rung, now)) {
                    KEY_FRAME
                } else {
                    let (rung, _) = runs.unwrap();
                    (f64::from(rung) * span.as_secs_f64() / 8.0) as usize
                }
            }
        };
        if let Some(grace) = grace.as_mut() {
            grace.on_key(now);
        }
        let len = key.take().unwrap_or(len);
        if let Some(e) = running.as_mut().filter(|_| len >= DEFER_MOTION_MIN_BYTES) {
            e.moved = now;
        }
        if tx.try_send((k, len)).is_ok() {
            inflight.fetch_add(len as u64, Ordering::Relaxed);
            owed = None;
        }
    }
    r.left = governor.session_evidence_bps(Instant::now(), relayed);
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(20), sender).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    reporter.abort();
    r.causes = governor.take_moves().to_string();
    r.t3 = gauges.peek().t3_expiries;
    r.limit = gauges.peek().limit;
    let _ = agent.close().await;
    let _ = viewer.close().await;
    let up = (path.sent)();
    r.packets = up.iter().filter(|p| !p.data.is_empty()).count() as u64;
    r.lost = up.iter().filter(|p| p.lost && !p.data.is_empty()).count() as u64;
    let came = came.lock().unwrap().clone();
    r.waits = vec![None; n];
    let at = |at: &Option<Instant>| at.map(|at| (at - start).as_secs_f64());
    r.came = came.iter().map(at).collect();
    for &(k, len) in sent.lock().unwrap().iter() {
        r.kbytes += len as u64 / 1_000;
        match came[k] {
            Some(at) => r.ages.push((at - captured(k)).as_secs_f64() * 1e3),
            None => r.never += 1,
        }
    }
    // The first frame at or after each change to be at the viewer.
    let mut shows: Option<Instant> = None;
    for k in (0..n).rev() {
        shows = came[k].map_or(shows, |at| Some(shows.map_or(at, |s| s.min(at))));
        if let (Some((_, scroll)), Some(at)) = (want[k], shows) {
            let ms = at.saturating_duration_since(captured(k)).as_secs_f64() * 1e3;
            r.seen.push(ms);
            r.waits[k] = Some(ms);
            if scroll {
                r.scrolled.push(ms);
            }
        }
    }
    r
}

/// How late a thread of this host wakes from 5 ms of sleep, at worst: a host
/// that stalls makes every picture of that instant late, on both arms.
struct Stalls(Arc<AtomicU64>);

impl Stalls {
    fn watch() -> Self {
        let worst = Arc::new(AtomicU64::new(0));
        let seen = Arc::downgrade(&worst);
        std::thread::spawn(move || {
            while let Some(worst) = seen.upgrade() {
                let slept = Instant::now();
                std::thread::sleep(Duration::from_millis(5));
                let ms = slept.elapsed().as_millis() as u64;
                worst.fetch_max(ms.saturating_sub(5), Ordering::Relaxed);
            }
        });
        Self(worst)
    }

    fn take(&self) -> u64 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// On either weather, and where nothing is lost and 3 % of the packets come
/// late, the pictures come no later with the recovery on than off, under a
/// scroll that wants 6 Mbit/s and one that wants the link's 20. Both arms run
/// at once, so what this host does to one it does to the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "10 min on the real clock: run it alone"]
async fn the_controller_in_the_loop() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let stalls = Stalls::watch();
    for scroll in [25_000, 80_000] {
        for (name, weather) in [
            ("clustered", Weather::CLUSTERED),
            ("spread", Weather::SPREAD),
            (
                "none lost",
                Weather {
                    clean: 0.0,
                    bad: 0.0,
                    ..Weather::SPREAD
                },
            ),
        ] {
            stalls.take();
            let runs: Vec<_> = (1..=12)
                .flat_map(|seed| [(seed, false), (seed, true)])
                .map(|(seed, on)| tokio::spawn(looped(weather, seed, on, 90, scroll)))
                .collect();
            let mut arms = [Vec::new(), Vec::new()];
            for (i, r) in (0..).zip(runs) {
                arms[i % 2].push(r.await.unwrap());
            }
            let stall = stalls.take();
            println!("#5424 loop | {name} | this host's longest stall {stall} ms");
            let mut seen = Vec::new();
            for (on, all) in [false, true].into_iter().zip(arms) {
                let of = |f: fn(&Looped) -> &Vec<f64>| -> Vec<f64> {
                    all.iter().flat_map(|r| f(r).iter().copied()).collect()
                };
                let four = |v: &[f64]| {
                    let q = |q| pct(v, q);
                    format!(
                        "{:.0}/{:.0}/{:.0}/{:.0}",
                        q(50.0),
                        q(90.0),
                        q(99.0),
                        q(100.0)
                    )
                };
                let target = of(|r| &r.target);
                println!(
                    "#5424 loop | {name} scroll {} kB | on {on} | age p50/90/99/max {} | seen after {} | scrolled {} | target Mbit/s p10 {:.1} p50 {:.1} p90 {:.1} | T3 {} | skipped {} never {} | {} kB",
                    scroll / 1_000,
                    four(&of(|r| &r.ages)),
                    four(&of(|r| &r.seen)),
                    four(&of(|r| &r.scrolled)),
                    pct(&target, 10.0),
                    pct(&target, 50.0),
                    pct(&target, 90.0),
                    all.iter().map(|r| r.t3).sum::<u64>(),
                    all.iter().map(|r| r.skipped).sum::<usize>(),
                    all.iter().map(|r| r.never).sum::<usize>(),
                    all.iter().map(|r| r.kbytes).sum::<u64>(),
                );
                let path: Vec<String> = all[0]
                    .target
                    .iter()
                    .step_by(5)
                    .map(|t| format!("{t:.1}"))
                    .collect();
                println!("    target every 5 s, run 1: {}", path.join(" "));
                seen.push(of(|r| &r.seen));
            }
            for q in [50.0, 90.0, 99.0] {
                let (off, on) = (pct(&seen[0], q), pct(&seen[1], q));
                assert!(
                    on <= off * 1.1 + 10.0,
                    "{name}, {scroll} B: p{q} {on:.0} ms for {off:.0}; this host's longest stall was {stall} ms"
                );
            }
        }
    }
}

/// #5466 — a direct path that queues what comes faster than it carries, in a
/// router that holds `depth` of it, and loses nothing but what that router drops.
/// It carries `from` bits a second for 30 s, and then `to`.
fn slow_path((from, to): (u64, u64), depth: Duration, seed: u64) -> Path {
    let noise = Noise {
        seed,
        jitter: JITTER,
        stall: Duration::ZERO,
        stall_every: Duration::ZERO,
    };
    let (a, b) = shaped_noisy(from, ONE_WAY, depth, noise);
    let a = a.with_step(Instant::now() + Duration::from_secs(30), to);
    Path::air(Air::new(a, None, seed), Air::new(b, None, seed ^ 0xbacc))
}

/// The key frame a session of [`DESKTOP`] opens with, bytes.
const OPENS: usize = 500_000;

/// Of each time the screen moves for a second or more, from frame `from` on: its pictures
/// that were at the viewer before it stood still, a second of it; how many came after;
/// and the longest time between two of them, ms.
fn motions(want: &[Option<(usize, bool)>], came: &[Option<f64>], from: usize) -> Vec<[f64; 3]> {
    let fps = FPS as usize;
    let moves = |k: &usize| want[*k].is_some_and(|w| w.1);
    let mut all = vec![];
    let mut k = from;
    while k < want.len() {
        let len = (k..want.len()).take_while(moves).count();
        if len >= fps {
            let still = (k + len) as f64 / fps as f64;
            let mut at: Vec<f64> = came[k..k + len].iter().flatten().copied().collect();
            at.sort_by(f64::total_cmp);
            let in_time = at.iter().filter(|at| **at <= still).count();
            let gap = at.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
            let a_second = in_time as f64 * fps as f64 / len as f64;
            all.push([a_second, (at.len() - in_time) as f64, gap * 1e3]);
        }
        k += len.max(1);
    }
    all
}

/// What the runs of one slow path show, before a second of theirs and after.
#[derive(Default)]
struct Slow {
    early: Vec<f64>,
    later: Vec<f64>,
    /// Of `later`, the changes a letter makes.
    letters: Vec<f64>,
    target: Vec<f64>,
    kbytes: u64,
    skipped: usize,
    trips: usize,
    cuts: usize,
    never: usize,
    /// Of each run: the encoder's rate each second, and what it leaves its pair.
    encoder: Vec<Vec<f64>>,
    left: Vec<Option<u32>>,
    /// And how long each of its changes took, as [`Looped::waits`], and its T3 expiries.
    waits: Vec<Vec<Option<f64>>>,
    t3: Vec<u64>,
}

type Screen = fn(u64, usize) -> Vec<Option<(usize, bool)>>;

/// `screen` for `secs` on a path of 14 ms that carries `rate`, with the
/// controller in the loop, in `seeds` runs at once, told apart at second `before`.
async fn slow(
    name: &str,
    (rate, depth): ((u64, u64), Duration),
    screen: Screen,
    queue_time: QueueTime,
    seeds: u64,
    times: (usize, usize),
) -> Slow {
    let paced = Paced {
        queue_time,
        opens: Some(OPENS),
        ..Paced::direct(true)
    };
    let path = |seed| slow_path(rate, depth, seed);
    runs_of(name, path, screen, |_| paced, seeds, times).await
}

/// [`slow`] on any `path`, each run in a session as `paced` says.
async fn runs_of(
    name: &str,
    path: impl Fn(u64) -> Path,
    screen: Screen,
    paced: impl Fn(u64) -> Paced,
    seeds: u64,
    (before, secs): (usize, usize),
) -> Slow {
    let from = before * FPS as usize;
    let queue_time = paced(1).queue_time;
    let runs: Vec<_> = (1..=seeds)
        .map(|seed| {
            let want = screen(seed, secs * FPS as usize);
            let path = path(seed);
            let run = over(path, want.clone(), true, Some(paced(seed)));
            (want, tokio::spawn(run))
        })
        .collect();
    let mut all = Slow::default();
    let mut first = None;
    let mut waiting: [Vec<f64>; 3] = Default::default();
    // How long after second 30, where a path may change, each run is at the
    // picture's floor again for three seconds.
    let mut floor = Vec::new();
    let mut moved = Vec::new();
    for (want, run) in runs {
        let r = run.await.unwrap();
        moved.extend(motions(&want, &r.came, from));
        for (k, wait) in r.waits.iter().enumerate() {
            let (Some(ms), Some((_, scroll))) = (*wait, want[k]) else {
                continue;
            };
            if k < from {
                all.early.push(ms);
                continue;
            }
            all.later.push(ms);
            if !scroll {
                all.letters.push(ms);
            }
        }
        let after = r.target.get(30..).unwrap_or_default();
        let sharp = |w: &[f64]| w.iter().all(|&t| t > 2.4);
        floor.push(after.windows(3).position(sharp));
        all.target.extend(&r.target);
        all.kbytes += r.kbytes;
        all.skipped += r.skipped;
        all.trips += r.trips;
        all.cuts += r.cuts;
        all.never += r.never;
        all.encoder.push(r.encoder.clone());
        all.left.push(r.left);
        all.waits.push(r.waits.clone());
        all.t3.push(r.t3);
        for w in &r.waiting {
            for (all, w) in waiting.iter_mut().zip(w) {
                all.push(*w);
            }
        }
        first.get_or_insert(r);
    }
    let three = |v: &[f64]| [50.0, 90.0, 99.0].map(|q| pct(v, q).round() as i64);
    let ten = |v: &[f64]| [10.0, 50.0, 90.0].map(|q| (pct(v, q) * 100.0).round() / 100.0);
    println!(
        "#5466 {name}, queue_time {queue_time:?} | age ms p50/90/99: first {before} s {:?}, after {:?}, a letter after {:?} | {:.2} Mbit/s | target p10/50/90 {:?} | {} skipped, {} trips, {} cuts, {} never | waits KB p50/90/99: here {:?}, SCTP {:?}, out {:?}",
        three(&all.early),
        three(&all.later),
        three(&all.letters),
        all.kbytes as f64 * 8.0 / 1e3 / (seeds as f64 * secs as f64),
        ten(&all.target),
        all.skipped,
        all.trips,
        all.cuts,
        all.never,
        three(&waiting[0]),
        three(&waiting[1]),
        three(&waiting[2]),
    );
    if let Some(r) = first {
        let every_3 = |v: &[f64]| {
            let path = v.iter().step_by(3).map(|t| format!("{t:.1}"));
            path.collect::<Vec<_>>().join(" ")
        };
        println!("    target every 3 s, run 1: {}", every_3(&r.target));
        if r.encoder.iter().any(|bps| *bps > 0.0) {
            println!("    the path as read, run 1: {}", every_3(&r.pipe));
            println!("    the encoder's own, run 1: {}", every_3(&r.encoder));
        }
        println!("    moved: {} | {:?}", r.causes, r.limit);
    }
    println!("    at the floor so many s after second 30: {floor:?}");
    if !moved.is_empty() {
        let of = |i: usize| moved.iter().map(|m| m[i]).collect::<Vec<_>>();
        let mean = |i| of(i).iter().sum::<f64>() / moved.len() as f64;
        println!(
            "    while the screen moves: {:.1} pictures a second at the viewer, {:.1} more once it is still, ms between two at most, p50/90/99 of {} times: {:?}",
            mean(0),
            mean(1),
            moved.len(),
            three(&of(2)),
        );
    }
    println!("    left the pair, bits a second: {:?}", all.left);
    all
}

/// A scroll of 3 s, then typing, and a page of text of 47 KB every 10 s.
fn pages(seed: u64, frames: usize) -> Vec<Option<(usize, bool)>> {
    let typed = person(seed, frames, 40_000);
    let of = |k: usize| match k {
        0..90 => Some((40_000, true)),
        _ if k % 300 == 299 => Some((47_000, true)),
        _ => typed[k].filter(|w| !w.1),
    };
    (0..frames).map(of).collect()
}

/// 3 s of a window dragged about, 250 KB a frame, and 3 s of typing.
fn drags(seed: u64, frames: usize) -> Vec<Option<(usize, bool)>> {
    let typed = person(seed, frames, 40_000);
    let of = |k: usize| match k % 180 {
        0..90 => Some((250_000, true)),
        _ => typed[k].filter(|w| !w.1),
    };
    (0..frames).map(of).collect()
}

/// `MOVES` s in which all of the screen moves, 3 s in which nothing does, and work.
fn after_motion<const MOVES: usize>(seed: u64, frames: usize) -> Vec<Option<(usize, bool)>> {
    let work = person(seed, frames, 40_000);
    let (moves, still) = (MOVES * FPS as usize, 3 * FPS as usize);
    let of = |k: usize| match k {
        _ if k < moves => Some((120_000, true)),
        _ if k < moves + still => None,
        _ => work[k - moves - still],
    };
    (0..frames).map(of).collect()
}

/// A window dragged with pauses: all of the screen moves for 5 to 60 s, and nothing
/// does for 2 to 5, each run from another point.
fn drags_and_rests(seed: u64, frames: usize) -> Vec<Option<(usize, bool)>> {
    let turns = [(20, 3), (5, 2), (45, 4), (10, 3), (60, 5), (8, 2), (30, 3)];
    let second = turns.iter().flat_map(|&(moves, still)| {
        let moves = std::iter::repeat_n(true, moves);
        moves.chain(std::iter::repeat_n(false, still))
    });
    let second: Vec<bool> = second.collect();
    let of = |k: usize| second[(k / FPS as usize + seed as usize * 31) % second.len()];
    (0..frames)
        .map(|k| of(k).then_some((120_000, true)))
        .collect()
}

/// Of a run on a path that stands still every `every` s: after each standstill, how many
/// seconds until a change was at the viewer within half a second again, from the first
/// that was not. `None`: nothing changed in it.
fn back_after(waits: &[Option<f64>], every: usize) -> Vec<Option<f64>> {
    let fps = FPS as usize;
    let from = |n: usize| (n * every - 2) * fps;
    let one = |n: usize| {
        let late = |k: &usize| waits[*k].is_some_and(|ms| ms > 500.0);
        let mut late = (from(n)..from(n + 1).min(waits.len())).filter(late);
        let first = late.next()?;
        let last = late.next_back().unwrap_or(first);
        Some((last - first) as f64 / fps as f64 + waits[last]? / 1e3)
    };
    (1..waits.len() / (every * fps)).map(one).collect()
}

/// 45 s of a person's work, 40 s in which only letters change, and work again, that
/// begins with a scroll.
fn letters(seed: u64, frames: usize) -> Vec<Option<(usize, bool)>> {
    let fps = FPS as usize;
    let [work, again] = [seed, seed + 100].map(|seed| person(seed, frames, 40_000));
    let scrolls = again.iter().position(|w| w.is_some_and(|w| w.1)).unwrap();
    let of = |k: usize| match k / fps {
        0..45 => work[k],
        45..85 => work[k].filter(|w| !w.1),
        _ => again[scrolls + k - 85 * fps],
    };
    (0..frames).map(of).collect()
}

/// #5466 — nothing waits on a slow path, so nothing reads it, and a rate that was
/// forgotten after a minute left the first scroll after some letters to flood it.
/// And on a path that rises in the first work.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "six minutes on the real clock: run it alone"]
async fn work_after_letters_on_a_slow_path() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let stalls = Stalls::watch();
    for (name, from, to) in [
        ("2", 2_000_000, 2_000_000),
        ("1.2", 1_200_000, 1_200_000),
        ("1.2 to 20", 1_200_000, 20_000_000),
    ] {
        stalls.take();
        let named = format!("{name} after 40 s of letters");
        let way = ((from, to), Duration::from_secs(1));
        let (off, on) = tokio::join!(
            slow(&named, way, letters, QueueTime::Off, 6, (85, 115)),
            slow(&named, way, letters, QueueTime::On, 6, (85, 115)),
        );
        println!("    this host's longest stall: {} ms", stalls.take());
        for q in [50.0, 90.0, 99.0] {
            let [was, is] = [&off, &on].map(|r| pct(&r.later, q));
            assert!(is <= was + 20.0, "{named}: p{q} {is:.0} ms for {was:.0}");
        }
    }
}

/// #5466 — paths that lose nothing on their way: how long a change takes to the
/// viewer's screen on slow ones, under pages of text, on one that falls and one
/// that rises after 30 s, and on 50 Mbit/s, a window dragged over it too. All the
/// arms at once: what this host does to one it does to the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "nineteen minutes on the real clock: run it alone"]
async fn a_slow_path_with_the_controller_in_the_loop() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let stalls = Stalls::watch();
    let work: Screen = |seed, frames| person(seed, frames, 40_000);
    const M: u64 = 1_000_000;
    for (name, from, to, screen, depth) in [
        ("1.2", 1_200_000, 1_200_000, work, 100),
        ("1.2", 1_200_000, 1_200_000, work, 60_000),
        ("2", 2 * M, 2 * M, work, 1_000),
        ("4", 4 * M, 4 * M, work, 100),
        ("4", 4 * M, 4 * M, work, 60_000),
        ("4 to 1.2", 4 * M, 1_200_000, work, 100),
        ("1.2 to 20", 1_200_000, 20 * M, work, 100),
        (
            "2.5, pages of text",
            2_500_000,
            2_500_000,
            pages as Screen,
            100,
        ),
        ("50", 50 * M, 50 * M, work, 100),
        ("50, a window dragged", 50 * M, 50 * M, drags as Screen, 100),
    ] {
        stalls.take();
        let named = format!("{name}, {depth} ms deep");
        let way = ((from, to), Duration::from_millis(depth));
        let (off, _, on) = tokio::join!(
            slow(&named, way, screen, QueueTime::Off, 6, (30, 100)),
            slow(&named, way, screen, QueueTime::Agent, 6, (30, 100)),
            slow(&named, way, screen, QueueTime::On, 6, (30, 100)),
        );
        println!("    this host's longest stall: {} ms", stalls.take());
        for (was, is) in [(&off.early, &on.early), (&off.later, &on.later)] {
            assert!(pct(is, 99.0) <= pct(was, 99.0) * 1.1 + 20.0, "{named}");
        }
    }
}

/// #5466 — a relay of 90 ms there and back, behind an encoder that keeps the rate it
/// was opened at while the screen moves, three times what the relay is let carry: a
/// change is at the viewer in half the time or less with `relay_queue_time`, and the
/// relay carries nearly as much. On a relay that loses nothing it is no later.
///
/// First with an encoder that is really rebuilt, in the pause after a long motion: it
/// is not rebuilt at a rate far under the relay, and the session leaves its pair what
/// the relay carried, from which the next one opens.
///
/// Three rows of 1.5 Mbit/s are there twice. The cell's byte gate counts 450 ms at the
/// ceiling and the pump's at the rate it read, so on a slow relay the cell lets more wait
/// than the pump, and its "before" is too old there. The rows with the pump's gate were
/// added after the first run of the others had failed a limit; those stay as they were,
/// and the limits are the same.
///
/// `RC_CELL_ROWS` runs only the rows it names, each by a part of its name, with a `;`
/// between two: to do a row again that this host disturbed. Unset, all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "twenty-three minutes on the real clock: run it alone"]
async fn a_relay_with_the_controller_in_the_loop() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let stalls = Stalls::watch();
    let began = Instant::now();
    let work: Screen = |seed, frames| person(seed, frames, 40_000);
    const M: u64 = 1_000_000;
    let mut wrong = vec![];
    let only = std::env::var("RC_CELL_ROWS").unwrap_or_default();
    let only: Vec<&str> = only.split(';').filter(|row| !row.is_empty()).collect();
    let mut ran = 0;
    let mut runs = |named: &str| {
        let asked = only.is_empty() || only.iter().any(|row| named.contains(row));
        ran += usize::from(asked);
        if !asked {
            println!("#5466 not asked for: {named}");
        }
        asked
    };
    let one_way = Duration::from_millis(45);
    let relay = |bps, lost: f64, holds: Duration| {
        let weather = Weather {
            clean: lost,
            bad: 0.0,
            bad_for: Duration::ZERO,
            ..Weather::SPREAD
        };
        let weather = (lost > 0.0).then_some(weather);
        move |seed| noisy_path_holding(bps, one_way, holds, weather, None, seed)
    };
    // What a relay carries in a long motion: SCTP answers 1 % of loss.
    let long = [
        ("2, none lost", 2 * M, 0.0, 2.0, 130, 1, false),
        ("1.5", 1_500_000, 0.01, 1.14, 100, 2, false),
        ("1.5 (the pump's gate)", 1_500_000, 0.01, 1.14, 100, 2, true),
    ];
    for (name, bps, lost, carries, moves, sessions, pumps_gate) in long {
        if !runs(&format!("a relay of {name}, {moves} s of motion")) {
            continue;
        }
        let screen = match moves {
            130 => after_motion::<130> as Screen,
            _ => after_motion::<100>,
        };
        // As the field's sessions opened, and then each run from its own first one.
        let mut opens = [[Some(4_830_416); 6]; 2];
        // 200 KB, as the model has it that the limits are from.
        let holds = Duration::from_micros(200_000 * 8_000_000 / bps);
        for session in 1..=sessions {
            let named = format!("a relay of {name}, {moves} s of motion, session {session}");
            stalls.take();
            let of = |queue_time, from: [Option<u32>; 6]| {
                move |seed: u64| Paced {
                    relay: Some(false),
                    encoder: Encoder::Rebuilt { grows: true },
                    queue_time,
                    one_way,
                    opens: Some(OPENS),
                    remembered: from[seed as usize - 1],
                    pumps_gate,
                    ..Paced::direct(true)
                }
            };
            let times = (30, moves + 30);
            let [was, is] = opens;
            let (off, on) = tokio::join!(
                runs_of(
                    &named,
                    relay(bps, lost, holds),
                    screen,
                    of(QueueTime::Off, was),
                    6,
                    times
                ),
                runs_of(
                    &named,
                    relay(bps, lost, holds),
                    screen,
                    of(QueueTime::On, is),
                    6,
                    times
                ),
            );
            println!(
                "    this host's longest stall: {} ms, to second {} of the test",
                stalls.take(),
                began.elapsed().as_secs()
            );
            opens = [&off, &on].map(|r| std::array::from_fn(|i| r.left[i]));
            // The rate of the encoder that took over in the pause.
            let after = |r: &Slow| r.encoder.iter().map(|e| e[moves + 4]).collect::<Vec<_>>();
            let (was, is) = (after(&off), after(&on));
            println!("    the encoder after the motion, Mbit/s: {is:?} for {was:?}");
            if is.iter().filter(|bps| **bps < 0.5).count() > 1 {
                wrong.push(format!("{named}: rebuilt at {is:?} for {was:?}"));
            }
            let left = on.left.iter().map(|bps| f64::from(bps.unwrap_or(0)) / 1e6);
            let left = pct(&left.collect::<Vec<_>>(), 50.0);
            if !(carries / 2.0..carries * 2.0).contains(&left) {
                wrong.push(format!("{named}: left {left:.2} of {carries}"));
            }
            for q in [50.0, 90.0, 99.0] {
                let [was, is] = [&off, &on].map(|r| pct(&r.later, q));
                if is > was * 1.1 + 20.0 {
                    wrong.push(format!("{named}: p{q} {is:.0} ms for {was:.0}"));
                }
            }
        }
    }
    let pumps = "1.5 (the pump's gate), a window dragged";
    for (name, bps, lost, screen, grows) in [
        ("20, a window dragged", 20 * M, 0.004, drags as Screen, true),
        ("20, a window dragged", 20 * M, 0.004, drags, false),
        ("1.5, a window dragged", 1_500_000, 0.01, drags, false),
        ("20", 20 * M, 0.004, work, false),
        ("20, none lost", 20 * M, 0.0, drags, false),
        (pumps, 1_500_000, 0.01, drags, false),
    ] {
        let size = ["of one size", "that grow with the pause"][usize::from(grows)];
        let named = format!("a relay of {name}, pictures {size}");
        if !runs(&named) {
            continue;
        }
        stalls.take();
        let path = relay(bps, lost, DEEP);
        let of = |queue_time| Paced {
            relay: Some(false),
            encoder: Encoder::Kept {
                bps: 4_800_000,
                grows,
            },
            queue_time,
            one_way,
            opens: Some(OPENS),
            pumps_gate: name == pumps,
            ..Paced::direct(true)
        };
        let (off, on) = tokio::join!(
            runs_of(&named, path, screen, |_| of(QueueTime::Off), 6, (30, 100)),
            runs_of(&named, path, screen, |_| of(QueueTime::On), 6, (30, 100)),
        );
        println!(
            "    this host's longest stall: {} ms, to second {} of the test",
            stalls.take(),
            began.elapsed().as_secs()
        );
        // Every row is run before one that is wrong ends the test.
        for q in [50.0, 90.0, 99.0] {
            let [was, is] = [&off, &on].map(|r| pct(&r.later, q));
            let most = match q {
                90.0 if lost > 0.0 => was / 2.0,
                _ => was * 1.1 + 20.0,
            };
            if is > most {
                wrong.push(format!("{named}: p{q} {is:.0} ms for {was:.0}"));
            }
        }
        if on.kbytes * 100 < off.kbytes * 75 {
            wrong.push(format!("{named}: {} KB for {}", on.kbytes, off.kbytes));
        }
    }
    assert!(ran > 0, "no row is named {only:?}");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #5466 — a relay of 20 Mbit/s that loses nothing and stands still for a second now and
/// then, over a window dragged with pauses: how long until a change is at the viewer
/// within half a second again, after each standstill. For reading, with no limit to
/// hold: in the model some sessions freeze for 6 s and more where the relay drops what
/// comes meanwhile, and more of them with `relay_queue_time`, whose sessions keep their
/// rate; and none where it keeps all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "three minutes on the real clock: run it alone"]
async fn a_relay_that_stands_still_with_the_controller_in_the_loop() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let stalls = Stalls::watch();
    let one_way = Duration::from_millis(45);
    const EVERY: u64 = 25;
    let still = (Duration::from_secs(EVERY), Duration::from_secs(1));
    let standing = |holds: u64, queue_time, runs: u64| {
        let holding = match holds {
            u64::MAX => "all".to_string(),
            _ => format!("{} KB", holds / 1_000),
        };
        let named =
            format!("a relay of 20 that stands still 1 s every {EVERY} s, holding {holding}");
        async move {
            let paced = move |_| Paced {
                relay: Some(false),
                encoder: Encoder::Rebuilt { grows: false },
                queue_time,
                one_way,
                opens: Some(OPENS),
                remembered: Some(4_830_416),
                ..Paced::direct(true)
            };
            let path = move |_| standing_path(20_000_000, one_way, still, holds);
            let screen = drags_and_rests as Screen;
            let r = runs_of(&named, path, screen, paced, runs, (20, 150)).await;
            let back = r.waits.iter().map(|w| back_after(w, EVERY as usize));
            (named, queue_time, back.collect::<Vec<_>>(), r.t3)
        }
    };
    stalls.take();
    let all = tokio::join!(
        standing(200_000, QueueTime::Off, 6),
        standing(200_000, QueueTime::On, 6),
        standing(u64::MAX, QueueTime::Off, 3),
        standing(u64::MAX, QueueTime::On, 3),
    );
    println!("    this host's longest stall: {} ms", stalls.take());
    for (named, queue_time, back, t3) in [all.0, all.1, all.2, all.3] {
        println!("#5466 back after a standstill, {named}, queue_time {queue_time:?}");
        for (back, t3) in back.iter().zip(&t3) {
            let one = |s: &Option<f64>| s.map_or("-".to_string(), |s| format!("{s:.1}"));
            let back: Vec<String> = back.iter().map(one).collect();
            println!("    {} s | T3 {t3}", back.join(" "));
        }
    }
}
