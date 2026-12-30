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
use crate::encode::governor::{GateSkip, GovernorFlags, RateGovernor};
use crate::encode::rate_profile;
use crate::encode::viewer_rate::{self, ViewerFeedback};

const FPS: u32 = 30;
const CAPTURE: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
/// The FFmpeg pump's send channel on a direct path (`peer.rs`).
const SEND_DEPTH: usize = 6;
/// The target a direct session's ladder reached in the field.
const CEILING: u32 = 64_000_000;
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
}

impl Paced {
    /// A direct session whose encoder takes any rate.
    pub(super) fn direct(limit: bool) -> Self {
        Self {
            limit,
            relay: None,
            encoder: Encoder::Asked,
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
    let mut governor = RateGovernor::new(
        FPS,
        SEND_DEPTH,
        GovernorFlags::default(),
        0,
        None,
        Instant::now(),
    );
    let (tx, mut rx) = mpsc::channel::<(usize, usize)>(SEND_DEPTH);
    let sender = {
        let (stream, written, sent) = (stream, Arc::clone(&written), Arc::clone(&sent));
        let (inflight, head) = (Arc::clone(&inflight), Arc::clone(&head));
        let sink = governor.goodput_sink();
        tokio::spawn(async move {
            while let Some((k, len)) = rx.recv().await {
                *head.lock().unwrap() = Some(k);
                let began = Instant::now();
                if !write_frame(&stream, k, len).await {
                    return;
                }
                sent.lock().unwrap().push((k, len));
                written.fetch_add(len as u64, Ordering::Relaxed);
                inflight.fetch_sub(len as u64, Ordering::Relaxed);
                *head.lock().unwrap() = None;
                sink.record_frame(len as u64, began.elapsed(), k == 0);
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
                tokio::time::sleep(ONE_WAY).await;
                feedback.store_report(viewer_rate::pack_report(new.len() as u32, false));
                if let Some(&least) = ages.iter().min() {
                    let avg = ms16(ages.iter().sum::<u128>() / ages.len() as u128);
                    let rtt = (ONE_WAY * 2).as_millis() as u16 + 2;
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
    let floor = crate::encode::area_min_bitrate_bps(1920, 1080, true);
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
        let gated = paced.is_some() && {
            let head = *head.lock().unwrap();
            let wait = head.map_or(0.0, |k| captured(k).elapsed().as_secs_f64() * 1e3);
            let waits = inflight.load(Ordering::Relaxed) as usize;
            relayed && waits >= rate_profile::constrained_queue_budget_bytes(ceiling)
                || !relayed
                    && rate_profile::direct_gate_trips(
                        waits,
                        rate_profile::direct_queue_budget_bytes_at(ceiling, 150),
                        rate_profile::direct_queue_hard_budget_bytes_at(ceiling, 100, 150),
                        wait,
                        150,
                    )
        };
        if tx.capacity() == 0 || gated {
            governor.on_gate_skip(GateSkip::Backpressure(Instant::now()));
            r.skipped += usize::from(want.is_some());
            continue;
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
        governor.pre_encode_tick(ceiling, floor, relayed, tx.capacity(), Instant::now());
        let now = Instant::now();
        let span = (now - encoded_at).min(Duration::from_secs(1));
        encoded_at = now;
        let len = match encoder {
            Encoder::Asked => {
                let most = f64::from(governor.applied_bps()) * span.as_secs_f64() / 8.0;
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
        if tx.try_send((k, len)).is_ok() {
            inflight.fetch_add(len as u64, Ordering::Relaxed);
            owed = None;
        }
    }
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(20), sender).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    reporter.abort();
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
