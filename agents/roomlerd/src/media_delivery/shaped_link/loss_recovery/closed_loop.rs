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
use crate::encode::controller::OpenerGrace;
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
        }
    }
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
        None,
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
    let mut r = Looped::default();
    let mut encoded_at = start;
    // A change that was skipped is in the next frame, whatever moved since.
    let mut owed: Option<usize> = None;
    let mut shut = false;
    let mut key = paced.and_then(|p| p.opens);
    let mut grace = key.map(|_| OpenerGrace::default());
    for (k, want) in want.iter().enumerate() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(captured(k))).await;
        if k % FPS as usize == 0 {
            r.target.push(f64::from(governor.applied_bps()) / 1e6);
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
                Encoder::Kept { .. } | Encoder::Rung { rebuilds: true, .. }
            );
            let carried = governor.queue_bps(now, relayed, rebuilds, ceiling);
            let waiting = waiting.as_ref();
            let in_time = waiting.is_some_and(|w| w.shuts_at(waits, ceiling, carried, 150, now));
            let bytes = if relayed {
                waits >= rate_profile::constrained_queue_budget_bytes(ceiling)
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
            continue;
        }
        if let Some(grace) = grace.as_mut() {
            grace.on_frame(waits, Instant::now());
            governor.note_window_sender(WindowSenderStats {
                inflight_bytes: waits,
                budget_bytes: usize::MAX,
                stalled_passes: 0,
                opening: !grace.done(),
                gate_skips: 0,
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
            Encoder::Kept { bps, grows } => {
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
        if tx.try_send((k, len)).is_ok() {
            inflight.fetch_add(len as u64, Ordering::Relaxed);
            owed = None;
        }
    }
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
    runs_of(name, path, screen, paced, seeds, times).await
}

/// [`slow`] on any `path`, in a session as `paced` says.
async fn runs_of(
    name: &str,
    path: impl Fn(u64) -> Path,
    screen: Screen,
    paced: Paced,
    seeds: u64,
    (before, secs): (usize, usize),
) -> Slow {
    let from = before * FPS as usize;
    let queue_time = paced.queue_time;
    let runs: Vec<_> = (1..=seeds)
        .map(|seed| {
            let want = screen(seed, secs * FPS as usize);
            let path = path(seed);
            let run = over(path, want.clone(), true, Some(paced));
            (want, tokio::spawn(run))
        })
        .collect();
    let mut all = Slow::default();
    let mut first = None;
    let mut waiting: [Vec<f64>; 3] = Default::default();
    // How long after second 30, where a path may change, each run is at the
    // picture's floor again for three seconds.
    let mut floor = Vec::new();
    for (want, run) in runs {
        let r = run.await.unwrap();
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
        let path: Vec<String> = r
            .target
            .iter()
            .step_by(3)
            .map(|t| format!("{t:.1}"))
            .collect();
        println!("    target every 3 s, run 1: {}", path.join(" "));
        println!("    moved: {} | {:?}", r.causes, r.limit);
    }
    println!("    at the floor so many s after second 30: {floor:?}");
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
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "thirteen minutes on the real clock: run it alone"]
async fn a_relay_with_the_controller_in_the_loop() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let stalls = Stalls::watch();
    let work: Screen = |seed, frames| person(seed, frames, 40_000);
    const M: u64 = 1_000_000;
    let mut wrong = vec![];
    for (name, bps, lost, screen, grows) in [
        ("20, a window dragged", 20 * M, 0.004, drags as Screen, true),
        ("20, a window dragged", 20 * M, 0.004, drags, false),
        ("1.5, a window dragged", 1_500_000, 0.01, drags, true),
        ("1.5, a window dragged", 1_500_000, 0.01, drags, false),
        ("20", 20 * M, 0.004, work, false),
        ("3, a window dragged", 3 * M, 0.01, drags, false),
        ("20, none lost", 20 * M, 0.0, drags, false),
    ] {
        stalls.take();
        let size = ["of one size", "that grow with the pause"][usize::from(grows)];
        let named = format!("a relay of {name}, pictures {size}");
        let weather = Weather {
            clean: lost,
            bad: 0.0,
            bad_for: Duration::ZERO,
            ..Weather::SPREAD
        };
        let one_way = Duration::from_millis(45);
        let path = |seed| noisy_path(bps, one_way, (lost > 0.0).then_some(weather), None, seed);
        let of = |queue_time| Paced {
            relay: Some(false),
            encoder: Encoder::Kept {
                bps: 4_800_000,
                grows,
            },
            queue_time,
            one_way,
            opens: Some(OPENS),
            ..Paced::direct(true)
        };
        let (off, on) = tokio::join!(
            runs_of(&named, path, screen, of(QueueTime::Off), 6, (30, 100)),
            runs_of(&named, path, screen, of(QueueTime::On), 6, (30, 100)),
        );
        println!("    this host's longest stall: {} ms", stalls.take());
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
    assert!(wrong.is_empty(), "{wrong:#?}");
}
