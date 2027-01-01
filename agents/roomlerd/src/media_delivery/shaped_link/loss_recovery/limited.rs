// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5485 — a direct path that drops what comes faster than it lets
//! through instead of holding it. On 2026-12-29 such a path, 14 ms long, lost
//! 15 to 30 % of an agent's packets for an hour. Spaced evenly it carried 2.8
//! Mbit/s and lost next to nothing, and of bursts of 16 packets it dropped
//! about half, from the fifth or sixth on.
//!
//! The load is a person's at a busy screen: 17 to 30 frames a second of 5 to
//! 40 KB, a scroll now and then, letters typed all along. The encoder spends
//! what its ceiling allows, and the pump's own gate skips a frame while too
//! much waits.
//!
//! What it does not prove: the path is a model, and a picture made smaller to
//! fit the rate is coarser, which nothing here measures.

use super::*;
use crate::encode::aimd::Ladder;
use crate::encode::rate_profile::{
    direct_gate_trips, direct_queue_budget_bytes_at, direct_queue_hard_budget_bytes_at,
};
use crate::encode::send_limit::{Rungs, SendLimit};
use webrtc::sctp::association::gauges::{LetGo, LossLimit};

mod together;

/// The limit, and how much it takes at once: five packets.
const LIMIT: u64 = 2_500_000;
const DEPTH: u64 = 6_000;
const FREE: u64 = u64::MAX;
/// The target a direct session's ladder reached in the field, and today's
/// queue and wait bounds.
const CEILING: u32 = 48_000_000;
const QUEUE_MS: u64 = 150;

/// A path of 14 ms.
#[derive(Clone)]
struct Way {
    /// The limit from each second on; none at all where empty.
    limit: Vec<(u64, u64)>,
    depth: u64,
    /// What it loses whatever is sent.
    own: Option<Weather>,
}

impl Way {
    fn limited(bps: u64) -> Self {
        Self {
            limit: vec![(0, bps)],
            depth: DEPTH,
            own: None,
        }
    }

    /// Between 1 and 3 Mbit/s, another every 20 to 30 s.
    fn swinging(seed: u64, secs: u64) -> Self {
        let mut s = seed ^ 0x3_7171;
        let (mut at, mut limit) = (0, Vec::new());
        while at < secs {
            limit.push((at, 1_000_000 + draw(&mut s) % 2_000_000));
            at += 20 + draw(&mut s) % 11;
        }
        Self {
            limit,
            depth: DEPTH,
            own: None,
        }
    }

    fn path(&self, seed: u64, tap: &Arc<Tap>) -> Path {
        let noise = Noise {
            seed,
            jitter: JITTER,
            stall: Duration::ZERO,
            stall_every: Duration::ZERO,
        };
        let (a, b) = shaped_noisy(BPS.max(50_000_000), ONE_WAY, DEEP, noise);
        let mut a = a.tapped(Arc::clone(tap));
        if let Some(&(_, bps)) = self.limit.first() {
            let start = link_now();
            let then = self.limit[1..].iter();
            let then = then.map(|&(at, bps)| (start + Duration::from_secs(at), bps));
            a = a.with_policer_then(bps, self.depth, then.collect());
        }
        let a = Air::new(a, self.own, seed);
        Path::air(a, Air::new(b, None, seed ^ 0xbacc))
    }
}

/// What the screen shows new at a tick.
#[derive(Debug, Clone, Copy, Default)]
struct New {
    /// The bytes it takes; 0: nothing moved.
    len: usize,
    /// A letter typed, and whether within a second of a scroll.
    letter: bool,
    scroll: bool,
    behind: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Screen {
    /// Every tick 5 to 40 KB, small ones the most.
    Busy,
    /// Letters, and nothing between them.
    Light,
    /// More than any rate lets through: an encoder that spends all it may.
    Endless,
}

/// `secs` seconds of a screen at 17 to 30 ticks a second: a letter every 120
/// to 300 ms, and every 6 to 12 s a scroll of 1 to 3 s.
fn desk(screen: Screen, seed: u64, secs: u64) -> Vec<(Duration, New)> {
    let mut s = seed ^ 0x2912_2210;
    let between = |s: &mut u64, a: u64, b: u64| a + draw(s) % (b - a);
    let mut at = Duration::ZERO;
    let mut letter = ms(500);
    let mut scroll = (ms(between(&mut s, 4_000, 8_000)), Duration::ZERO);
    let mut ticks = Vec::new();
    while at < Duration::from_secs(secs) {
        let mut new = New::default();
        if at >= scroll.0 + scroll.1 && scroll.1 > Duration::ZERO {
            scroll.1 = Duration::ZERO;
            scroll.0 = at + ms(between(&mut s, 6_000, 12_000));
        } else if at >= scroll.0 && scroll.1.is_zero() {
            scroll.1 = ms(between(&mut s, 1_000, 3_000));
        }
        new.scroll = !scroll.1.is_zero();
        new.len = match screen {
            Screen::Endless => 1_000_000,
            _ if new.scroll => between(&mut s, 15_000, 40_000) as usize,
            Screen::Busy => (5_000.0 + 35_000.0 * unit(&mut s).powi(4)) as usize,
            Screen::Light => 0,
        };
        if at >= letter {
            letter = at + ms(between(&mut s, 120, 300));
            new.letter = true;
            new.len += between(&mut s, 400, 2_200) as usize;
        }
        ticks.push((at, new));
        at += Duration::from_micros(between(&mut s, 33_000, 59_000));
    }
    // Which letters come within a second after a scroll.
    let mut last: Option<Duration> = None;
    for (at, new) in &mut ticks {
        if new.scroll {
            last = Some(*at);
        }
        new.behind = last.is_some_and(|l| *at <= l + Duration::from_secs(1));
    }
    ticks
}

/// What one run showed.
#[derive(Debug, Default)]
struct Seen {
    /// ms from each letter to the first frame at the viewer that shows it:
    /// those within a second of a scroll, and the others.
    behind: Vec<f64>,
    alone: Vec<f64>,
    never: usize,
    skipped: usize,
    /// Every sent frame's bytes, and when each packet left, and its data.
    bytes: u64,
    out: Vec<(Duration, u64)>,
    packets: u64,
    lost: u64,
    t3: u64,
    /// The encoder's moves from one rung to another ([`OnRungs`]).
    moves: usize,
    /// The limit at each tenth of a second, Mbit/s; 0 for none.
    limit: Vec<f64>,
    end: Option<LossLimit>,
    /// ms from its write to its arrival of each small message on a stream of
    /// its own.
    small: Vec<f64>,
    secs: f64,
}

/// A person at `ticks` over `way`, with the limit by loss `on` or off.
async fn at_the_desk(way: &Way, ticks: Vec<(Duration, New)>, seed: u64, on: bool) -> Seen {
    let tap = Arc::new(Tap::default());
    let path = way.path(seed, &tap);
    on_a_path(path, &tap, ticks, on, false, None).await
}

/// An encoder that runs on a ladder's rungs and spends all of one: the nearest
/// to its ceiling, which is a rung itself where the ceiling's rule knows them
/// (`Rungs`). Where a move is a key frame it moves 3 s after the last at the
/// soonest.
#[derive(Clone, Copy)]
struct OnRungs {
    known: bool,
    key_frame: bool,
}

async fn on_a_path(
    path: Path,
    tap: &Tap,
    ticks: Vec<(Duration, New)>,
    on: bool,
    relayed: bool,
    rungs: Option<OnRungs>,
) -> Seen {
    let n = ticks.len();
    let secs = ticks.last().map_or(0.0, |t| t.0.as_secs_f64());
    // The small messages come behind the frames in one table.
    let smalls = (secs * 4.0) as usize;
    let came = Arc::new(StdMutex::new(vec![None; n + smalls]));
    let (agent, viewer) = associate(path.agent, path.viewer, Arc::clone(&came), true).await;
    if on {
        agent.limit_by_loss().await;
    }
    let (video, other) = (
        agent
            .open_stream(1, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap(),
        agent
            .open_stream(2, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap(),
    );
    let gauges = agent.gauges();
    let limit_now = {
        let gauges = gauges.clone();
        move || {
            let bps = crate::media_delivery::limit_by_loss(&gauges, relayed);
            u32::try_from(bps).unwrap_or(u32::MAX)
        }
    };
    let start = link_now();
    let mut seen = Seen {
        secs,
        ..Seen::default()
    };
    // The send task, six frames deep.
    let (tx, mut rx) = mpsc::channel::<(usize, usize)>(6);
    let head: Arc<StdMutex<Option<Instant>>> = Arc::default();
    let inflight = Arc::new(AtomicU64::new(0));
    let sender = {
        let (video, head) = (Arc::clone(&video), Arc::clone(&head));
        let inflight = Arc::clone(&inflight);
        tokio::spawn(async move {
            while let Some((k, len)) = rx.recv().await {
                *head.lock().unwrap() = Some(link_now());
                if !write_frame(&video, k, len).await {
                    return;
                }
                *head.lock().unwrap() = None;
                inflight.fetch_sub(len as u64, Ordering::Relaxed);
            }
        })
    };
    let small = tokio::spawn(async move {
        let mut at = Vec::new();
        for i in 0..smalls {
            let due = start + ms(250) * i as u32;
            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
            at.push(link_now());
            if !write_frame(&other, n + i, 60).await {
                break;
            }
        }
        at
    });
    let limits: Arc<StdMutex<Vec<f64>>> = Arc::default();
    let watch = {
        let (limit_now, limits) = (limit_now.clone(), Arc::clone(&limits));
        tokio::spawn(async move {
            loop {
                limits.lock().unwrap().push(f64::from(limit_now()) / 1e6);
                tokio::time::sleep(ms(100)).await;
            }
        })
    };
    let mut sent = Vec::new();
    let mut owed = 0_usize;
    let mut encoded = start;
    let ladder = Ladder::Legacy;
    let mut takes = SendLimit::default();
    takes.note_rungs(rungs.filter(|r| r.known).map(|r| Rungs {
        ladder,
        key_frame: r.key_frame,
    }));
    // The encoder's rung, and since when.
    let mut runs = (0, start);
    for (k, &(at, new)) in ticks.iter().enumerate() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(start + at)).await;
        owed = owed.max(new.len);
        if owed == 0 {
            continue;
        }
        takes.note(limit_now().into(), link_now());
        let ceiling = takes.under(CEILING);
        let wait = head.lock().unwrap().map_or(0.0, |h| {
            link_now().saturating_duration_since(h).as_secs_f64() * 1e3
        });
        let skip = direct_gate_trips(
            inflight.load(Ordering::Relaxed) as usize,
            direct_queue_budget_bytes_at(ceiling, QUEUE_MS),
            direct_queue_hard_budget_bytes_at(ceiling, 100, QUEUE_MS),
            wait,
            QUEUE_MS,
        );
        if skip || tx.capacity() == 0 {
            seen.skipped += 1;
            continue;
        }
        let now = link_now();
        let span = (now - encoded).min(Duration::from_secs(1)).max(ms(33));
        encoded = now;
        let mut spends = ceiling;
        let mut moved = false;
        if let Some(r) = rungs {
            let rung = ladder.coarsen(ceiling);
            moved = rung != runs.0 && (!r.key_frame || now - runs.1 >= Duration::from_secs(3));
            if moved {
                runs = (rung, now);
                seen.moves += 1;
            }
            spends = runs.0;
        }
        let most = f64::from(spends) * span.as_secs_f64() / 8.0;
        let mut len = owed.min(most as usize).max(HEAD);
        if moved && rungs.is_some_and(|r| r.key_frame) {
            len = closed_loop::KEY_FRAME;
        }
        if tx.try_send((k, len)).is_ok() {
            inflight.fetch_add(len as u64, Ordering::Relaxed);
            sent.push((k, len));
            owed = 0;
        }
    }
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(20), sender).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let g = gauges.peek();
    seen.end = g.limit;
    seen.t3 = g.t3_expiries;
    watch.abort();
    seen.limit = std::mem::take(&mut limits.lock().unwrap());
    let small_at = small.await.unwrap();
    let _ = agent.close().await;
    let _ = viewer.close().await;
    let came = came.lock().unwrap().clone();
    let flown = (path.sent)();
    seen.packets = flown.iter().filter(|p| !p.data.is_empty()).count() as u64;
    seen.lost = flown
        .iter()
        .filter(|p| p.lost && !p.data.is_empty())
        .count() as u64;
    seen.bytes = sent.iter().map(|s| s.1 as u64).sum();
    let data = |p: &Tapped| p.data.iter().map(|d| u64::from(d.len)).sum::<u64>();
    let out = tap.sent();
    let out = out.iter().filter(|p| !p.data.is_empty());
    seen.out = out
        .map(|p| (p.at.saturating_duration_since(start), data(p)))
        .collect();
    // The first frame at or after each letter to be at the viewer.
    let mut shows: Option<Instant> = None;
    for k in (0..n).rev() {
        shows = came[k].map_or(shows, |at| Some(shows.map_or(at, |s| s.min(at))));
        let (at, new) = ticks[k];
        if !new.letter {
            continue;
        }
        match shows {
            Some(t) => {
                let wait = t.saturating_duration_since(start + at).as_secs_f64() * 1e3;
                if new.behind {
                    seen.behind.push(wait);
                } else {
                    seen.alone.push(wait);
                }
            }
            None => seen.never += 1,
        }
    }
    for (i, at) in small_at.into_iter().enumerate() {
        if let Some(t) = came[n + i] {
            let wait = t.saturating_duration_since(at).as_secs_f64() * 1e3;
            seen.small.push(wait);
        }
    }
    seen
}

fn three(v: &[f64]) -> String {
    format!(
        "{:.0} / {:.0} / {:.0}",
        pct(v, 50.0),
        pct(v, 90.0),
        pct(v, 99.0)
    )
}

/// Runs of one cell, pooled.
struct Cell {
    lost: f64,
    behind: Vec<f64>,
    alone: Vec<f64>,
    small: Vec<f64>,
}

/// `seeds` runs of `secs` of a screen over a way.
async fn cell(
    name: &str,
    way: impl Fn(u64) -> Way,
    screen: Screen,
    on: bool,
    seeds: u64,
    secs: u64,
) -> (Cell, Vec<Seen>) {
    let mut runs = Vec::new();
    for seed in 1..=seeds {
        runs.push(at_the_desk(&way(seed), desk(screen, seed, secs), seed, on).await);
    }
    let pool = |f: fn(&Seen) -> &Vec<f64>| -> Vec<f64> {
        runs.iter().flat_map(|r| f(r).iter().copied()).collect()
    };
    let sum = |f: fn(&Seen) -> u64| runs.iter().map(f).sum::<u64>();
    let c = Cell {
        lost: sum(|r| r.lost) as f64 / sum(|r| r.packets).max(1) as f64,
        behind: pool(|r| &r.behind),
        alone: pool(|r| &r.alone),
        small: pool(|r| &r.small),
    };
    let limit: Vec<f64> = pool(|r| &r.limit);
    let limited: Vec<f64> = limit.iter().copied().filter(|&l| l > 0.0).collect();
    let secs: f64 = runs.iter().map(|r| r.secs).sum();
    println!(
        "V1 {name}, {screen:?}, on {on} | lost {:.1} % of {} | letter behind a scroll {} ms ({}), else {} ({}) | small {} | {:.2} Mbit/s made | skipped {} never {} T3 {} | limited {:.0} %, Mbit/s p10/50/90 {:.1}/{:.1}/{:.1} | starts {} {:?}",
        c.lost * 100.0,
        sum(|r| r.packets),
        three(&c.behind),
        c.behind.len(),
        three(&c.alone),
        c.alone.len(),
        three(&c.small),
        sum(|r| r.bytes) as f64 * 8.0 / 1e6 / secs,
        sum(|r| r.skipped as u64),
        sum(|r| r.never as u64),
        sum(|r| r.t3),
        limited.len() as f64 * 100.0 / limit.len().max(1) as f64,
        pct(&limited, 10.0),
        pct(&limited, 50.0),
        pct(&limited, 90.0),
        sum(|r| r.end.map_or(0, |l| l.starts)),
        runs.iter()
            .map(|r| r.end.and_then(|l| l.let_go))
            .collect::<Vec<Option<LetGo>>>(),
    );
    (c, runs)
}

/// Every cell, V1 off and on: what the numbers of the PR come from.
#[tokio::test(start_paused = true)]
#[ignore = "a measurement of ten minutes"]
async fn every_way_with_and_without() {
    const SECS: u64 = 120;
    let lossy = |share: f64, limit: Vec<(u64, u64)>| Way {
        limit,
        depth: DEPTH,
        own: Some(losing(share)),
    };
    type Make = Box<dyn Fn(u64) -> Way>;
    let ways: Vec<(&str, Make)> = vec![
        ("1.0", Box::new(|_| Way::limited(1_000_000))),
        ("1.5", Box::new(|_| Way::limited(1_500_000))),
        ("2.5", Box::new(|_| Way::limited(LIMIT))),
        ("3.2", Box::new(|_| Way::limited(3_200_000))),
        ("swing", Box::new(move |seed| Way::swinging(seed, SECS))),
        (
            "lifted",
            Box::new(|_| Way {
                limit: vec![(0, LIMIT), (30, 20_000_000)],
                depth: DEPTH,
                own: None,
            }),
        ),
        (
            "hiccup",
            Box::new(|_| Way {
                limit: vec![(0, FREE), (20, 1_000_000), (23, FREE)],
                depth: DEPTH,
                own: None,
            }),
        ),
        ("own7", Box::new(move |_| lossy(0.07, vec![]))),
        ("own3", Box::new(move |_| lossy(0.03, vec![]))),
        (
            "own3bad",
            Box::new(move |_| lossy(0.03, vec![(0, FREE), (20, LIMIT), (80, FREE)])),
        ),
        (
            "clustered",
            Box::new(|_| Way {
                limit: vec![],
                depth: DEPTH,
                own: Some(Weather::CLUSTERED),
            }),
        ),
        (
            "clean",
            Box::new(|_| Way {
                limit: vec![],
                depth: DEPTH,
                own: None,
            }),
        ),
    ];
    for (name, way) in &ways {
        for screen in [Screen::Busy, Screen::Light] {
            for on in [false, true] {
                let (_, runs) = cell(name, way, screen, on, 5, SECS).await;
                if on {
                    let line: Vec<String> = runs[0]
                        .limit
                        .iter()
                        .step_by(20)
                        .map(|l| format!("{l:.1}"))
                        .collect();
                    println!("    run 1, every 2 s: {}", line.join(" "));
                }
            }
        }
    }
}

/// No limit at all, and what the path loses by itself.
fn open(own: Option<Weather>) -> Way {
    Way {
        limit: vec![],
        depth: DEPTH,
        own,
    }
}

fn mbit(r: &Seen, from: u64, to: u64) -> f64 {
    let within = |o: &&(Duration, u64)| o.0 >= ms(from * 1_000) && o.0 < ms(to * 1_000);
    let bytes: u64 = r.out.iter().filter(within).map(|o| o.1).sum();
    bytes as f64 * 8.0 / (to - from) as f64 / 1e6
}

/// The red cell of #5485: over a tenth of the packets lost, and a letter typed
/// behind a scroll waits most of a second. With the limit by loss under a
/// twentieth is lost, and the letter waits less than half as long.
#[tokio::test(start_paused = true)]
async fn a_busy_screen_on_a_limited_path_loses_little() {
    let way = |_| Way::limited(LIMIT);
    let (off, _) = cell("2.5", way, Screen::Busy, false, 2, 60).await;
    let (on, _) = cell("2.5", way, Screen::Busy, true, 2, 60).await;
    assert!(off.lost > 0.1, "the red cell: {}", off.lost);
    assert!(on.lost < 0.05, "{}", on.lost);
    for q in [50.0, 90.0] {
        let (was, is) = (pct(&off.behind, q), pct(&on.behind, q));
        assert!(is < was / 2.0, "p{q}: {is} ms, without it {was}");
        assert!(pct(&on.alone, q) <= pct(&off.alone, q));
        assert!(pct(&on.small, q) <= pct(&off.small, q));
    }
}

/// The field session's own numbers, 0.5 to 0.7 Mbit/s and 15 to 31 % lost: a
/// screen of letters and scrolls on a limit of 1.5 Mbit/s. A letter with no
/// scroll near it was never late there, and is not now.
#[tokio::test(start_paused = true)]
async fn the_field_session_s_loss_and_its_cure() {
    let way = |_| Way::limited(1_500_000);
    let (off, runs) = cell("1.5", way, Screen::Light, false, 2, 120).await;
    let (on, _) = cell("1.5", way, Screen::Light, true, 2, 120).await;
    let sent: u64 = runs.iter().map(|r| r.bytes).sum();
    let sent = sent as f64 * 8.0 / 1e6 / runs.iter().map(|r| r.secs).sum::<f64>();
    assert!((0.4..0.8).contains(&sent), "{sent} Mbit/s");
    assert!((0.15..0.35).contains(&off.lost), "{}", off.lost);
    assert!(on.lost < 0.05, "{}", on.lost);
    let (was, is) = (pct(&off.behind, 90.0), pct(&on.behind, 90.0));
    assert!(is < was / 2.0, "p90: {is} ms, without it {was}");
    assert!(pct(&on.alone, 50.0) <= pct(&off.alone, 50.0));
}

/// Other limits, one that moves, and an encoder that spends all it may.
#[tokio::test(start_paused = true)]
async fn it_finds_the_rate_of_any_limit() {
    for (name, way, screen) in [
        ("1.5", Way::limited(1_500_000), Screen::Busy),
        ("3.2", Way::limited(3_200_000), Screen::Busy),
        ("swing", Way::swinging(3, 60), Screen::Busy),
        ("2.5", Way::limited(LIMIT), Screen::Endless),
        ("4.5", Way::limited(4_500_000), Screen::Endless),
    ] {
        let (on, runs) = cell(name, |_| way.clone(), screen, true, 1, 60).await;
        assert!(on.lost < 0.05, "{name}: {}", on.lost);
        if screen == Screen::Endless {
            let sent = mbit(&runs[0], 20, 60);
            let of = sent * 1e6 / way.limit[0].1 as f64;
            assert!((0.72..1.04).contains(&of), "{sent} Mbit/s on {name}");
        }
    }
}

/// An encoder that spends all of a rung: with the rungs known to the ceiling's
/// rule and not, each as a move costs nothing and as it is a key frame.
#[tokio::test(start_paused = true)]
#[ignore = "six minutes: run it for the numbers"]
async fn every_rung_known_and_not() {
    for key_frame in [false, true] {
        for (name, way) in [
            ("1.5", (|_| Way::limited(1_500_000)) as fn(u64) -> Way),
            ("2.5", |_| Way::limited(LIMIT)),
            ("3.2", |_| Way::limited(3_200_000)),
            ("4.5", |_| Way::limited(4_500_000)),
            ("swing", |seed| Way::swinging(seed, 90)),
        ] {
            for known in [false, true] {
                let mut all = Seen::default();
                for seed in 1..=3 {
                    let tap = Arc::new(Tap::default());
                    let path = way(seed).path(seed, &tap);
                    let rungs = Some(OnRungs { known, key_frame });
                    let ticks = desk(Screen::Endless, seed, 90);
                    let r = on_a_path(path, &tap, ticks, true, false, rungs).await;
                    all.behind.extend(r.behind.into_iter().chain(r.alone));
                    all.packets += r.packets;
                    all.lost += r.lost;
                    all.bytes += r.bytes;
                    all.moves += r.moves;
                }
                println!(
                    "V1 rungs {name}, key frame {key_frame}, known {known} | lost {:.1} % | letter {} ms ({}) | {:.2} Mbit/s | {} moves",
                    all.lost as f64 * 100.0 / all.packets as f64,
                    three(&all.behind),
                    all.behind.len(),
                    all.bytes as f64 * 8.0 / 1e6 / 270.0,
                    all.moves,
                );
            }
        }
    }
}

/// The limit goes from 2.5 to 20 Mbit/s: twice the rate within 15 s.
#[tokio::test(start_paused = true)]
async fn a_limit_that_lifts_gives_the_rate_back() {
    let way = |_| Way {
        limit: vec![(0, LIMIT), (30, 20_000_000)],
        depth: 30_000,
        own: None,
    };
    let (_, runs) = cell("lifted", way, Screen::Endless, true, 1, 60).await;
    let (before, after) = (mbit(&runs[0], 20, 30), mbit(&runs[0], 40, 45));
    assert!(after >= 2.0 * before, "{before} then {after} Mbit/s");
}

/// A loss the rate does not cause costs no rate: 7 % of every packet lost
/// whatever is sent.
#[tokio::test(start_paused = true)]
async fn a_loss_that_is_the_path_s_own_costs_no_rate() {
    let way = |_| open(Some(losing(0.07)));
    let (_, off) = cell("own7", way, Screen::Busy, false, 1, 120).await;
    let (_, on) = cell("own7", way, Screen::Busy, true, 1, 120).await;
    let (was, is) = (mbit(&off[0], 60, 120), mbit(&on[0], 60, 120));
    assert!(is >= 0.85 * was, "{was} without it, {is} Mbit/s");
}

/// The weather #5424 captured, 15 % lost for 3 s and 1 % for 5, over and over:
/// a cut at the end of a bad stretch looks like a cure. It is no rate's loss.
/// Up to a quarter of the rate is what the limit may cost there, and the
/// letters that wait longest wait no longer. The median says nothing here: over
/// three runs it was 67 ms for 53 without it, over five 99 for 110.
#[tokio::test(start_paused = true)]
async fn a_loss_that_comes_and_goes_costs_little() {
    let way = |_| open(Some(Weather::CLUSTERED));
    let (off, was) = cell("clustered", way, Screen::Busy, false, 3, 120).await;
    let (on, is) = cell("clustered", way, Screen::Busy, true, 3, 120).await;
    let sum = |runs: &[Seen]| runs.iter().map(|r| mbit(r, 0, 120)).sum::<f64>() / 3.0;
    let (was, is) = (sum(&was), sum(&is));
    assert!(is >= 0.75 * was, "{was} without it, {is} Mbit/s");
    let (was, is) = (pct(&off.behind, 90.0), pct(&on.behind, 90.0));
    assert!(is <= 1.1 * was, "p90: {is} ms, without it {was}");
}

/// Every 8 to 23 s nothing arrives for 0.2 to 0.6 s, on a path that drops what
/// is over 2.5 Mbit/s for its first 15 s and nothing after: so the limit is on
/// when the outages come.
fn outages() -> Way {
    outages_every(15)
}

fn outages_every(secs: u64) -> Way {
    Way {
        limit: vec![(0, LIMIT), (15, FREE)],
        depth: DEPTH,
        own: Some(Weather {
            clean: 0.0,
            bad: 1.0,
            clean_for: Duration::from_secs(secs),
            bad_for: Duration::from_millis(400),
            reorder: 0.0,
        }),
    }
}

/// An outage loses all that was out, and says nothing of the rate: it counts for
/// nothing. As a loss of the rate's it took half of it, and before that all but
/// the least, at which what waited then left for seconds.
#[tokio::test(start_paused = true)]
async fn an_outage_under_the_limit_costs_no_letter() {
    let way = |_| outages();
    let (off, _) = cell("outages", way, Screen::Busy, false, 3, 100).await;
    let (on, runs) = cell("outages", way, Screen::Busy, true, 3, 100).await;
    let after = |r: &Seen| r.limit[200..].to_vec();
    let limited = runs.iter().flat_map(after).filter(|&l| l > 0.0).count();
    // Not for long: twenty Mbit/s and ten calm seconds let it go.
    assert!(limited > 200, "the limit is on: {limited} tenths");
    let (was, is) = (pct(&off.alone, 99.0), pct(&on.alone, 99.0));
    assert!(is <= was, "p99: {is} ms, without it {was}");
}

/// A relayed session's encoder does not follow the limit, so its path has none.
#[tokio::test(start_paused = true)]
async fn a_relayed_session_is_never_limited() {
    for relayed in [false, true] {
        let path = Way::limited(LIMIT).path(1, &Arc::default());
        let ticks = desk(Screen::Busy, 1, 30);
        let r = on_a_path(path, &Tap::default(), ticks, true, relayed, None).await;
        let starts = r.end.expect("the switch is on").starts;
        assert_eq!(starts == 0, relayed, "{starts} starts, relayed {relayed}");
        let limited = r.limit.iter().any(|&l| l > 0.0);
        assert_eq!(limited, !relayed, "relayed {relayed}");
    }
}

/// And 3 % of every packet, a minute of a limit at 2.5 Mbit/s, and the limit
/// lifted: the rate comes back over the 3 %.
#[tokio::test(start_paused = true)]
async fn the_rate_comes_back_over_the_path_s_own_loss() {
    let way = |_| Way {
        limit: vec![(0, FREE), (20, LIMIT), (80, FREE)],
        depth: DEPTH,
        own: Some(losing(0.03)),
    };
    let (_, off) = cell("own3bad", way, Screen::Endless, false, 1, 140).await;
    let (_, on) = cell("own3bad", way, Screen::Endless, true, 1, 140).await;
    let during = mbit(&on[0], 50, 80);
    assert!(during > 1.5, "{during} Mbit/s under the limit");
    let (was, is) = (mbit(&off[0], 110, 140), mbit(&on[0], 110, 140));
    assert!(is >= 0.85 * was, "{was} without it, {is} Mbit/s after");
}

/// Where nothing is lost, and where only a little is, the limit changes
/// nothing: every packet leaves when it did, with what it held.
#[tokio::test(start_paused = true)]
async fn a_clean_path_sees_no_difference() {
    for own in [None, Some(losing(0.01))] {
        let way = |_| open(own);
        let (_, off) = cell("clean", way, Screen::Busy, false, 1, 60).await;
        let (_, on) = cell("clean", way, Screen::Busy, true, 1, 60).await;
        assert_eq!(on[0].end.map(|l| l.starts), Some(0));
        assert!(off[0].out.len() > 10_000);
        assert!(off[0].out == on[0].out, "the packets differ");
    }
}

/// A relay over TCP drops what waited too long there. On one that reads as a
/// direct path, a screen that sends more than it carries turns the limit on, and
/// is no worse for it.
#[tokio::test(start_paused = true)]
async fn a_relay_over_tcp_is_no_worse_for_it() {
    let mut arms = Vec::new();
    for on in [false, true] {
        let path = relay_path(Some(ms(400)), true);
        let r = on_a_path(
            path,
            &Tap::default(),
            desk(Screen::Busy, 1, 60),
            on,
            false,
            None,
        )
        .await;
        let bits = r.bytes as f64 * 8.0 / 1e6 / r.secs;
        println!(
            "V1 relay, on {on} | lost {} of {} | letter behind a scroll {} ms, else {} | {bits:.2} Mbit/s made | {:?}",
            r.lost,
            r.packets,
            three(&r.behind),
            three(&r.alone),
            r.end
        );
        arms.push((r.lost, pct(&r.behind, 90.0), pct(&r.alone, 90.0)));
    }
    let [off, on] = arms[..] else { unreachable!() };
    assert!(on.0 <= off.0, "{off:?} {on:?}");
    assert!(
        on.1 <= 1.05 * off.1 && on.2 <= 1.05 * off.2,
        "{off:?} {on:?}"
    );
}

/// A letter's own small picture behind a picture of 38 KB at 2.5 Mbit/s: they
/// share a stream and stay in order, so it waits for all of it, 120 ms. A small
/// message of another stream passes it, however much waits.
#[tokio::test(start_paused = true)]
async fn a_small_message_passes_a_large_picture() {
    const PICTURES: usize = 30;
    let desk = |big: usize| -> Vec<(Duration, New)> {
        // The screen that turns the limit on, then a picture of `big` every
        // second with a letter right after it.
        let mut ticks = desk(Screen::Endless, 1, 20);
        for i in 0..PICTURES as u64 {
            let at = ms(22_000 + 1_000 * i);
            let len = big;
            ticks.push((
                at,
                New {
                    len,
                    ..New::default()
                },
            ));
            ticks.push((
                at + ms(17),
                New {
                    len: 1_000,
                    letter: true,
                    ..New::default()
                },
            ));
        }
        ticks
    };
    let way = Way::limited(LIMIT);
    let mut waits = Vec::new();
    for big in [1_000, 38_000] {
        let r = at_the_desk(&way, desk(big), 1, true).await;
        assert!(r.end.is_some_and(|l| l.bps > 0), "{:?}", r.end);
        // The last come first. The first picture is what the endless screen
        // still owed.
        let alone = &r.alone[..PICTURES - 2];
        let small = &r.small[r.small.len() - 4 * PICTURES..];
        println!(
            "V1 behind a picture of {big} B | letter {} ms | small, all along {} ms | limit {:?}",
            three(alone),
            three(small),
            r.end
        );
        // At most the rest of one message of 16 KB is before it.
        assert!(pct(small, 100.0) < 80.0, "{}", pct(small, 100.0));
        waits.push(pct(alone, 50.0));
    }
    assert!(waits[0] < 20.0, "{waits:?}");
    assert!((80.0..170.0).contains(&waits[1]), "{waits:?}");
}

/// What the runs of one arm add up to: the letters' waits behind a scroll and
/// else, and the encoder's targets.
#[derive(Default)]
struct Arm {
    behind: Vec<f64>,
    alone: Vec<f64>,
    target: Vec<f64>,
    packets: u64,
    lost: u64,
    kbytes: u64,
    moves: usize,
}

/// How long a run of the loop is.
const LOOPED: u64 = 90;
type Ways<'a> = &'a [(&'a str, fn(u64) -> Way)];

/// A letter's wait with the agent's own rate controller in the loop
/// ([`closed_loop`]) on each of `ways`, from the second `from` on: V1 off and
/// on, every run at once, on the real clock.
async fn looped(
    ways: Ways<'_>,
    screen: Screen,
    from: u64,
    paced: impl Fn(bool) -> closed_loop::Paced,
) -> Vec<[Arm; 2]> {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let tick = |at: Duration| (at.as_secs_f64() * 30.0) as usize;
    let mut runs = Vec::new();
    for (i, (_, way)) in ways.iter().enumerate() {
        for seed in 1..=6 {
            let ticks = desk(screen, seed, LOOPED);
            let mut want = vec![None; LOOPED as usize * 30];
            for &(at, new) in ticks.iter().filter(|t| t.1.len > 0) {
                want[tick(at)] = Some((new.len, new.scroll));
            }
            for on in [false, true] {
                let path = way(seed).path(seed, &Arc::default());
                let paced = Some(paced(on));
                let run = closed_loop::over(path, want.clone(), true, paced);
                runs.push((i, ticks.clone(), on, tokio::spawn(run)));
            }
        }
    }
    // How late this host wakes a sleeper: a run on a busy one measures the host.
    let host = tokio::spawn(async {
        let (start, mut late) = (Instant::now(), Vec::new());
        while start.elapsed() < Duration::from_secs(LOOPED) {
            let at = Instant::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            late.push(at.elapsed().as_secs_f64() * 1e3 - 5.0);
        }
        late
    });
    let mut all: Vec<[Arm; 2]> = ways.iter().map(|_| Default::default()).collect();
    for (i, ticks, on, run) in runs {
        let r = run.await.unwrap();
        let arm = &mut all[i][usize::from(on)];
        let late = |t: &(Duration, New)| t.1.letter && t.0 >= Duration::from_secs(from);
        for (at, new) in ticks.into_iter().filter(late) {
            if let Some(wait) = r.waits[tick(at)] {
                let of = if new.behind {
                    &mut arm.behind
                } else {
                    &mut arm.alone
                };
                of.push(wait);
            }
        }
        arm.target.extend(r.target);
        arm.packets += r.packets;
        arm.lost += r.lost;
        arm.kbytes += r.kbytes;
        arm.moves += r.moves;
    }
    let host = host.await.unwrap();
    println!("V1 loop: the host wakes {} ms late", three(&host));
    for ((name, _), arms) in ways.iter().zip(&all) {
        for (on, arm) in [false, true].into_iter().zip(arms) {
            println!(
                "V1 loop {name}, {screen:?}, on {on} | lost {:.1} % of {} | letter behind a scroll {} ms ({}), else {} ({}) | {:.2} Mbit/s | target Mbit/s p10/50/90 {:.1}/{:.1}/{:.1} | {} moves",
                arm.lost as f64 * 100.0 / arm.packets.max(1) as f64,
                arm.packets,
                three(&arm.behind),
                arm.behind.len(),
                three(&arm.alone),
                arm.alone.len(),
                arm.kbytes as f64 * 8.0 / 1e3 / (6.0 * LOOPED as f64),
                pct(&arm.target, 10.0),
                pct(&arm.target, 50.0),
                pct(&arm.target, 90.0),
                arm.moves,
            );
        }
    }
    all
}

#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "four minutes on the real clock: run it alone"]
async fn the_letter_with_the_controller_in_the_loop() {
    for screen in [Screen::Busy, Screen::Light] {
        let ways: Ways = &[
            ("1.5", |_| Way::limited(1_500_000)),
            ("2.5", |_| Way::limited(LIMIT)),
            ("3.2", |_| Way::limited(3_200_000)),
            ("swing", |seed| Way::swinging(seed, LOOPED)),
            ("clean", |_| open(None)),
        ];
        looped(ways, screen, 0, closed_loop::Paced::direct).await;
    }
}

/// An encoder that spends all of its rate on a ladder's rungs, one that moves
/// in place and one that rebuilds: with the rungs known to the governor and
/// not.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "seven minutes on the real clock: run it alone"]
async fn an_encoder_that_spends_all_of_its_rung_in_the_loop() {
    let ways: Ways = &[
        ("1.5", |_| Way::limited(1_500_000)),
        ("2.5", |_| Way::limited(LIMIT)),
        ("4.5", |_| Way::limited(4_500_000)),
    ];
    for rebuilds in [false, true] {
        for rungs in [false, true] {
            println!("V1 rungs {rungs}, rebuilds {rebuilds}");
            let encoder = closed_loop::Encoder::Rung { rungs, rebuilds };
            let paced = |limit| closed_loop::Paced {
                encoder,
                ..closed_loop::Paced::direct(limit)
            };
            looped(ways, Screen::Busy, 0, paced).await;
        }
    }
}

/// A relayed session, with the relay's own ceiling, gate and controller: the
/// limit as it is there, off, beside one that is let all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "two minutes on the real clock: run it alone"]
async fn a_relayed_session_with_the_controller_in_the_loop() {
    let ways: Ways = &[
        ("1.5", |_| Way::limited(1_500_000)),
        ("2.5", |_| Way::limited(LIMIT)),
        ("outages", |_| outages_every(8)),
        ("clean", |_| open(None)),
    ];
    let paced = |let_it| closed_loop::Paced {
        relay: Some(let_it),
        ..closed_loop::Paced::direct(true)
    };
    looped(ways, Screen::Busy, 0, paced).await;
}

/// [`an_outage_under_the_limit_costs_no_letter`] with the controller in
/// the loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "two minutes on the real clock: run it alone"]
async fn an_outage_under_the_limit_with_the_controller_in_the_loop() {
    let ways: Ways = &[
        ("outages", |_| outages()),
        ("every 8 s", |_| Way {
            limit: vec![(0, FREE)],
            ..outages_every(8)
        }),
    ];
    let arms = looped(ways, Screen::Busy, 20, closed_loop::Paced::direct).await;
    let [off, on] = &arms[0];
    let (was, is) = (pct(&off.alone, 99.0), pct(&on.alone, 99.0));
    assert!(is <= 1.5 * was, "p99: {is} ms, without it {was}");
}

/// How evenly the packets leave on THIS host's own clock: an encoder that
/// spends all it may, on the limited path. The daemon asks Windows for a timer
/// of 1 ms at its start, and so does this.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement on the real clock: run it alone"]
async fn the_spacing_on_this_host() {
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let r = at_the_desk(&Way::limited(LIMIT), desk(Screen::Endless, 1, 60), 1, true).await;
    // From 20 s on: the limit has started and settled.
    let out: Vec<f64> = r.out.iter().map(|o| o.0.as_secs_f64() * 1e3).collect();
    let out: Vec<f64> = out.into_iter().filter(|&t| t > 20_000.0).collect();
    let gaps: Vec<f64> = out.windows(2).map(|w| w[1] - w[0]).collect();
    // How many packets leave within 2 ms of the first of them.
    let mut bursts = [0_usize; 9];
    let mut i = 0;
    while i < out.len() {
        let n = out[i..].iter().take_while(|&&t| t < out[i] + 2.0).count();
        bursts[n.min(8)] += n;
        i += n;
    }
    let bytes: u64 = r.out.iter().filter(|o| o.0 > ms(20_000)).map(|o| o.1).sum();
    println!(
        "V1 spacing | {} packets, {:.2} Mbit/s, the limit p50 {:.2} | gap ms p5/50/90/99/max {:.1}/{:.1}/{:.1}/{:.1}/{:.1} | packets in groups of 1..8+ {:?} | lost {:.1} %",
        out.len(),
        bytes as f64 * 8.0 / (r.secs - 20.0) / 1e6,
        pct(&r.limit[200..], 50.0),
        pct(&gaps, 5.0),
        pct(&gaps, 50.0),
        pct(&gaps, 90.0),
        pct(&gaps, 99.0),
        pct(&gaps, 100.0),
        &bursts[1..],
        r.lost as f64 * 100.0 / r.packets as f64,
    );
}

/// What a pump with settle key frames of 600 KB did at a light desk: how many
/// went after the opening one, how many were withheld, and the letters that
/// waited over 500 ms for the picture that shows them.
#[derive(Debug, Clone, Copy)]
struct Settled {
    went: u32,
    withheld: u32,
    late: usize,
}

/// `secs` at a light desk on `way` with the limit by loss, and with
/// `media_settle`'s rule or without it: the pump's order of calls, frames of a
/// 30 Hz encoder that keeps to 85 % of the limit, and a key frame each time a
/// motion burst ends.
async fn settled(way: &Way, seed: u64, secs: u64, rule: bool) -> Settled {
    use crate::encode::rate_profile::SettleKeyframeGate;
    use crate::media_settle::SettleWatch;
    const KEY: usize = 600_000;
    let ticks = desk(Screen::Light, seed, secs);
    let tap = Arc::new(Tap::default());
    let path = way.path(seed, &tap);
    let came = Arc::new(StdMutex::new(vec![None; ticks.len()]));
    let (agent, viewer) = associate(path.agent, path.viewer, Arc::clone(&came), true).await;
    agent.limit_by_loss().await;
    let video = agent
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let (clock, gauges) = (agent.delivery_clock(), agent.gauges());
    let mut watch = SettleWatch::new(Arc::default());
    let count = watch.pump_count();
    let (tx, mut rx) = mpsc::channel::<(usize, usize)>(2);
    let sender = tokio::spawn(async move {
        while let Some((k, len)) = rx.recv().await {
            let unsent = count.unsent(len);
            if !write_frame(&video, k, len).await {
                return;
            }
            drop(unsent);
        }
    });
    let mut gate = SettleKeyframeGate::new(10, Duration::from_secs(5));
    let start = link_now();
    let (mut went, mut withheld) = (0, 0);
    let (mut owed, mut encoded) = (0_usize, start);
    for (k, &(at, new)) in ticks.iter().enumerate() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(start + at)).await;
        let limit = crate::media_delivery::limit_by_loss(&gauges, false);
        watch.pass(link_now(), || Some(clock.clone()), || Some(gauges.clone()));
        owed = owed.max(new.len);
        if tx.capacity() == 0 {
            continue;
        }
        let mut key = k == 0;
        if new.len > 0 {
            gate.note_real_frame();
        } else if gate.should_fire_on_settle(link_now()).is_some() {
            if rule && watch.withholds(link_now()) {
                withheld += 1;
            } else {
                went += 1;
                key = true;
            }
        }
        let now = link_now();
        let span = (now - encoded).min(Duration::from_secs(1)).max(ms(33));
        encoded = now;
        let ceiling = if limit == 0 {
            8_000_000
        } else {
            8_000_000.min(limit * 85 / 100)
        };
        let most = (ceiling as f64 * span.as_secs_f64() / 8.0) as usize;
        let len = if key { KEY } else { owed.min(most).max(200) };
        if tx.try_send((k, len)).is_ok() {
            owed = 0;
            watch.handed(link_now(), len as u64, true);
            if key {
                watch.key();
            }
        }
    }
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(20), sender).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let _ = agent.close().await;
    let _ = viewer.close().await;
    // A letter is shown by its own frame or the first one after it.
    let came = came.lock().unwrap();
    let (mut shows, mut late): (Option<Instant>, _) = (None, 0);
    for (k, &(at, new)) in ticks.iter().enumerate().rev() {
        shows = came[k].map_or(shows, |at| Some(shows.map_or(at, |s| s.min(at))));
        let waited = shows.map(|t| t.saturating_duration_since(start + at));
        late += usize::from(new.letter && waited.is_some_and(|w| w > ms(500)));
    }
    Settled {
        went,
        withheld,
        late,
    }
}

/// #5465 beside #5485: while the limit runs, its rate says what a settle key
/// frame costs, so none is sent into it to find out. Where the limit lifts they
/// go again once it has let go.
#[tokio::test(start_paused = true)]
async fn a_settle_key_frame_does_not_go_into_a_limit() {
    let lifts = Way {
        limit: vec![(0, LIMIT), (90, FREE)],
        depth: DEPTH,
        own: None,
    };
    for (name, way, ends) in [
        ("limited throughout", Way::limited(LIMIT), false),
        ("free after 90 s", lifts, true),
    ] {
        // One seed: a second one takes as long again and says the same.
        let all = settled(&way, 1, 240, false).await;
        let some = settled(&way, 1, 240, true).await;
        println!("{name}: every one {all:?}, the rule {some:?}");
        assert!(some.withheld > 0 && some.late * 4 < all.late, "{name}");
        assert_eq!(some.went > 1, ends, "{name}: {some:?}");
    }
}
