// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D35a (#5551) — `viewer_pace` against the web page on a clock of its own.
//!
//! [`super::viewer_pace_cells`] closes the viewer's window on the pump's clock, so a
//! report there is never old. A page's is: it closes its window when a second has
//! passed there, and the report then travels. Here a whole session runs in virtual
//! time. On one side the pump's pass on the product's own governor; on the other the
//! page's worker (`rc-dc-worker.ts`, `rc-hop-stats.ts`) with its backlog, its wait for
//! a key frame and its window of a second; between them frames and reports under way.
//! The scenes are those of the lab that found this path worse than today (#4958), each
//! at several phases of the two clocks.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;

use super::governor::RateGovernor;
use super::viewer_pace_cells::{paths, rate_now};
use super::viewer_rate::{ViewerFeedback, pack_report};

/// The keepalive of both old pumps (`IDLE_KEEPALIVE`).
const KEEPALIVE: Duration = Duration::from_millis(60);
/// Phases of the two clocks each scene runs at.
const PHASES: u32 = 6;

/// A few draws that are the same in every run.
struct Draw(u32);

impl Draw {
    fn of(phase: u32) -> Self {
        Self(0x9e37_79b9 ^ (phase + 1).wrapping_mul(0x85eb_ca6b))
    }

    /// From 0 to 1.
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        f64::from(self.0) / f64::from(u32::MAX)
    }
}

/// A number that changes over the session's milliseconds.
type Over<'a> = &'a dyn Fn(f64) -> f64;

/// The page's worker. All times are the session's, in milliseconds.
struct Page<'a> {
    /// How long its decoder takes for a frame that comes now.
    decode: Over<'a>,
    /// A message's way to the host, and what a report takes on top.
    way: f64,
    late: f64,
    /// Frames in its decoder: when each came, and when it is done.
    pending: VecDeque<(f64, f64)>,
    free: f64,
    /// It dropped a frame, and waits for a key frame.
    gated: bool,
    asked: f64,
    /// Its window: where it began, frames and what they waited, drops, decoded.
    from: f64,
    frames: u32,
    waited: f64,
    drops: u32,
    decoded: u32,
    bad_in_a_row: u32,
    /// Under way to the host: reports, and asks for a key frame.
    reports: VecDeque<(f64, u32, bool)>,
    keys: VecDeque<f64>,
    /// All it decoded, and each window's close with its word.
    shown: Vec<f64>,
    windows: Vec<(f64, bool)>,
}

impl Page<'_> {
    /// Past this much backlog a frame is dropped (`DEFAULT_MAX_BACKLOG_MS`), and a mean
    /// past the other makes a window bad.
    const BACKLOG_MS: f64 = 67.0;
    const MEAN_MS: f64 = 33.0;

    /// What its decoder has put out by `now`.
    fn run_to(&mut self, now: f64) {
        while let Some(&(_, done)) = self.pending.front().filter(|f| f.1 <= now) {
            self.pending.pop_front();
            self.decoded += 1;
            self.shown.push(done);
            self.close(done);
        }
    }

    /// A window closes at the first frame, in or out, after a second.
    fn close(&mut self, now: f64) {
        let ms = now - self.from;
        if ms < 1000.0 {
            return;
        }
        let mean = self.waited / f64::from(self.frames.max(1));
        let bad = self.drops > 0 || mean > Self::MEAN_MS;
        self.bad_in_a_row = if bad { self.bad_in_a_row + 1 } else { 0 };
        let struggling = self.bad_in_a_row >= 2;
        let fps = (f64::from(self.decoded) * 1000.0 / ms).round() as u32;
        let at = now + self.way + self.late;
        self.reports.push_back((at, fps, struggling));
        self.windows.push((now, struggling));
        (self.from, self.waited) = (now, 0.0);
        (self.frames, self.drops, self.decoded) = (0, 0, 0);
    }

    fn takes(&mut self, now: f64, key: bool) {
        self.run_to(now);
        let behind = self.pending.front().map_or(0.0, |f| now - f.0);
        let dropped = !key && (self.gated || behind > Self::BACKLOG_MS);
        if !(dropped && self.gated) {
            self.frames += 1;
            self.waited += behind;
            self.drops += u32::from(dropped);
        }
        self.gated = dropped;
        if dropped {
            if now - self.asked >= 250.0 {
                self.asked = now;
                self.keys.push_back(now + self.way);
            }
        } else {
            self.free = self.free.max(now) + (self.decode)(now);
            self.pending.push_back((now, self.free));
        }
        self.close(now);
    }
}

/// One session: the screen and the viewer, over the session's milliseconds.
struct Scene<'a> {
    fps: u32,
    secs: u32,
    /// How often a second the picture changes; 0 while it is still.
    moving: Over<'a>,
    decode: Over<'a>,
    /// How old a report is when it reaches the host, on top of its way.
    late: f64,
    phase: u32,
}

/// What came of it: the frames sent, those the viewer decoded, and its windows.
struct Seen {
    sent: Vec<f64>,
    shown: Vec<f64>,
    windows: Vec<(f64, bool)>,
}

impl Seen {
    /// Windows that struggled in a hundred, from `from` on.
    fn struggled(&self, from: f64) -> f64 {
        let late: Vec<_> = self.windows.iter().filter(|w| w.0 >= from).collect();
        100.0 * late.iter().filter(|w| w.1).count() as f64 / late.len() as f64
    }
}

/// The cap on the path: the viewers' caps are read, and the capture follows.
fn follow(gov: &mut RateGovernor, viewer: &ViewerFeedback, fps: u32) {
    gov.follow_viewers(viewer, |_| None, fps, None);
}

/// The old pump's pass with no capture stage, over and over: the ask, the picture or
/// the keepalive, the viewer's window, the skip, the encode and the way to the page.
fn session(scene: &Scene, on: bool) -> Seen {
    let Scene { fps, secs, .. } = *scene;
    let mut draw = Draw::of(scene.phase);
    let start = Instant::now();
    // The host's window opens with the governor; the page's somewhere in it.
    let canary = if on { "viewer_pace" } else { "none" };
    let mut gov = RateGovernor::new(fps, 6, Default::default(), 0, None, start)
        .with_viewer_pace(&paths(canary), ObjectId::new());
    let viewer = ViewerFeedback::new();
    let at = |ms: f64| start + Duration::from_secs_f64(ms / 1000.0);
    let way = 2.0 + 3.0 * draw.unit();
    let mut page = Page {
        decode: scene.decode,
        way,
        late: scene.late,
        pending: VecDeque::new(),
        free: 0.0,
        gated: false,
        asked: -1e9,
        from: 1000.0 * (f64::from(scene.phase) + draw.unit()) / f64::from(PHASES),
        frames: 0,
        waited: 0.0,
        drops: 0,
        decoded: 0,
        bad_in_a_row: 0,
        reports: VecDeque::new(),
        keys: VecDeque::new(),
        shown: Vec::new(),
        windows: Vec::new(),
    };
    let (mut now, mut asked, mut wire) = (0.0f64, -1e9, 0.0f64);
    let (mut drawn, mut sent) = (-1.0f64, Vec::new());
    let (mut wants_key, mut key_at) = (true, -1e9);
    while now < f64::from(secs) * 1000.0 {
        // The pace, and the backend's own gate behind it.
        now = f64::max(now, asked + 1000.0 / f64::from(fps));
        if let Some(due) = gov.ask_at(None, at(now)) {
            now = (due - start).as_secs_f64() * 1000.0;
        }
        asked = now;
        // The newest picture, the next one if it is near, or none.
        let every = 1000.0 / (scene.moving)(now);
        let newest = (now / every).floor() * every;
        let fresh = if every.is_finite() && newest > drawn {
            drawn = newest;
            true
        } else if every.is_finite() && newest + every - now <= 17.0 {
            now = newest + every;
            drawn = now;
            true
        } else {
            now += 16.0;
            false
        };
        if fresh {
            gov.took_frame(at(now));
        } else {
            let last = sent.last().copied().unwrap_or(-1e9);
            let wait = gov.viewer_keepalive(KEEPALIVE).as_secs_f64() * 1000.0;
            if now - last < wait {
                continue;
            }
        }
        page.run_to(now);
        while let Some(&(_, decoded, struggling)) = page.reports.front().filter(|r| r.0 <= now) {
            page.reports.pop_front();
            viewer.store_report(pack_report(decoded, struggling));
        }
        gov.tick_viewer_window(
            at(now),
            fps,
            || viewer.take_report(),
            || 0,
            || 0,
            false,
            |own| own,
            0,
        );
        follow(&mut gov, &viewer, fps);
        while page.keys.front().is_some_and(|k| *k <= now) {
            page.keys.pop_front();
            wants_key = true;
        }
        // The pumps code no two key frames within half a second (`MIN_KF_GAP`).
        let key = wants_key && now - key_at >= 500.0;
        if gov.should_skip_delta_frame(key) {
            continue;
        }
        if key {
            (wants_key, key_at) = (false, now);
        }
        sent.push(now);
        now += 1.0 + 1.5 * draw.unit();
        wire = wire.max(now + way + 2.0 * draw.unit());
        page.takes(wire, key);
    }
    Seen {
        sent,
        shown: page.shown,
        windows: page.windows,
    }
}

/// The lab's part 6, and its readings with the reports held back: a viewer good for 20
/// of 60. The cap rests at that limit however old the reports are, so few windows
/// struggle, and the viewer sees more frames than today. Stepped once a second on the
/// host's own clock, the cap answered each bad second twice and climbed between: 22 and
/// 28 windows of a hundred struggled at 500 and 900 ms.
#[test]
fn a_weak_viewer_rests_at_its_limit_however_old_its_reports_are() {
    let mut wrong = Vec::new();
    for late in [0.0, 500.0, 900.0] {
        for phase in 0..PHASES {
            let from = 45_000.0;
            let [today, paced] = [false, true].map(|on| {
                let seen = session(
                    &Scene {
                        fps: 60,
                        secs: 630,
                        moving: &|_| 240.0,
                        decode: &|_| 50.0,
                        late,
                        phase,
                    },
                    on,
                );
                let shown = seen.shown.iter().filter(|t| **t >= from).count();
                (shown as f64 / 585.0, seen.struggled(from))
            });
            let read = format!(
                "{late} ms, phase {phase}: today {:.1} seen a second, {:.1} % struggled; on the \
                 path {:.1}, {:.1} %",
                today.0, today.1, paced.0, paced.1
            );
            println!("{read}");
            if paced.1 > 10.0 || paced.0 < today.0 {
                wrong.push(read);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Frames a second of movement that the viewer sees, today and on the path, over ten
/// movements of five seconds, one a minute, whose first two seconds it is slow in
/// (40 ms a frame). Between them the picture changes `corner` times a second.
fn in_movement(fps: u32, corner: f64, phase: u32) -> [f64; 2] {
    let into = |ms: f64| (ms + 40_000.0) % 60_000.0;
    let moves = |ms: f64| ms > 15_000.0 && into(ms) < 5000.0;
    [false, true].map(|on| {
        let seen = session(
            &Scene {
                fps,
                secs: 600,
                moving: &|ms| if moves(ms) { 240.0 } else { corner },
                decode: &|ms| {
                    if moves(ms) && into(ms) < 2000.0 {
                        40.0
                    } else {
                        0.5
                    }
                },
                late: 0.0,
                phase,
            },
            on,
        );
        seen.shown.iter().filter(|t| moves(**t)).count() as f64 / 50.0
    })
}

/// At each phase, and for each rate: no fewer frames of a movement than today.
fn no_fewer_in_movement(corner: f64) {
    let mut wrong = Vec::new();
    for fps in [60, 120] {
        for phase in 0..PHASES {
            let [today, paced] = in_movement(fps, corner, phase);
            let read = format!("{fps}, phase {phase}: {paced:.1} seen a second, {today:.1} today");
            println!("{read}");
            if paced < today {
                wrong.push(read);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The lab's part 4: a still screen, and a movement a minute that the viewer is slow to
/// take up. What it decodes while it drops frames is no measure of what it can take.
#[test]
fn a_movement_on_a_still_screen_loses_no_frame_to_its_slow_start() {
    no_fewer_in_movement(0.0);
}

/// The lab's part 5: the same movements on a screen that is never still, with a small
/// picture changing 27 times a second in a corner.
#[test]
fn a_movement_on_a_screen_that_is_never_still_loses_none_either() {
    no_fewer_in_movement(27.0);
}

/// A viewer good for `limit` for `slow` seconds of motion; then ten minutes of a still
/// screen; then nothing is slow any more but the first 1.5 s, in which it is good for
/// `wakes`, and the work is two seconds of scrolling in every ten. What is wrong: where the
/// path sends over a twentieth less than today in the first movement or in one of three
/// minutes, the first `skip` of these four left out.
fn after_a_long_pause(cases: &[(u32, f64, f64, f64)], skip: usize) -> Vec<String> {
    let mut wrong = Vec::new();
    for &(fps, limit, slow, wakes) in cases {
        let (ends, work) = (20_000.0 + slow * 1000.0, 620_000.0 + slow * 1000.0);
        let scrolls = |ms: f64| ms >= work && (ms - work) % 10_000.0 < 2000.0;
        for phase in 0..PHASES {
            let [today, paced] = [false, true].map(|on| {
                let seen = session(
                    &Scene {
                        fps,
                        secs: (work / 1000.0) as u32 + 180,
                        moving: &|ms| if ms < ends || scrolls(ms) { 240.0 } else { 0.0 },
                        decode: &|ms| {
                            if (20_000.0..ends).contains(&ms) {
                                1000.0 / limit
                            } else if (work..work + 1500.0).contains(&ms) {
                                1000.0 / wakes
                            } else {
                                0.5
                            }
                        },
                        late: 0.0,
                        phase,
                    },
                    on,
                );
                // Frames a second of scrolling: the first movement, and each minute.
                let sent = |from: f64, to: f64, secs: f64| {
                    let (from, to) = (work + from, work + to);
                    let in_it = |t: &&f64| scrolls(**t) && (from..to).contains(*t);
                    seen.sent.iter().filter(in_it).count() as f64 / secs
                };
                let minute = |n: f64| sent(n * 60_000.0, (n + 1.0) * 60_000.0, 12.0);
                [
                    sent(0.0, 2000.0, 2.0),
                    minute(0.0),
                    minute(1.0),
                    minute(2.0),
                ]
            });
            let read = format!(
                "{fps}, {limit} a second for {slow} s, wakes at {wakes}, phase {phase}: today \
                 {today:.1?}, on the path {paced:.1?}"
            );
            println!("{read}");
            if (skip..4).any(|i| paced[i] < 0.95 * today[i]) {
                wrong.push(read);
            }
        }
    }
    wrong
}

/// Today is at the full rate from the first frame after the pause, and so is the path: a
/// limit does not outlive it.
#[test]
fn a_limit_from_before_a_long_pause_does_not_hold_the_work_after_it() {
    let cases = [(60, 20.0), (60, 40.0), (120, 50.0)].map(|(fps, limit)| (fps, limit, 60.0, 2e3));
    let wrong = after_a_long_pause(&cases, 0);
    assert!(wrong.is_empty(), "{wrong:#?}");
    let wrong = after_a_long_pause(&[(60, 20.0, 20.0, 2e3), (60, 20.0, 34.0, 2e3)], 0);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Nor does it where the first movement begins slowly: the decoder wakes, or a large key
/// frame comes. From the second minute on the path is where today is.
#[test]
fn a_slow_start_after_a_long_pause_does_not_bring_the_old_limit_back() {
    let cases = [
        (60, 20.0, 60.0, 20.0),
        (60, 40.0, 60.0, 20.0),
        (120, 50.0, 60.0, 30.0),
    ];
    let wrong = after_a_long_pause(&cases, 2);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A governor on the path at 60, and the viewer's reports one by one: each is there when
/// its second of the host's closes, `None` where none came. The rate after each.
fn caps(says: &[Option<(u32, bool)>]) -> Vec<u32> {
    let start = Instant::now();
    let mut gov = RateGovernor::new(60, 6, Default::default(), 0, None, start)
        .with_viewer_pace(&paths("viewer_pace"), ObjectId::new());
    let viewer = ViewerFeedback::new();
    let second = |s: usize| start + Duration::from_secs(s as u64 + 1);
    // The pump's first pass, a second before the first report.
    follow(&mut gov, &viewer, 60);
    says.iter()
        .enumerate()
        .map(|(s, say)| {
            if let Some((fps, struggling)) = *say {
                viewer.store_report(pack_report(fps, struggling));
            }
            let report = || viewer.take_report();
            gov.tick_viewer_window(second(s), 60, report, || 0, || 0, false, |own| own, 0);
            follow(&mut gov, &viewer, 60);
            rate_now(&gov, 60)
        })
        .collect()
}

/// The report after a change of the cap speaks of the time before it, and the word
/// `struggling` of two windows at once. It cuts nothing a second time.
#[test]
fn a_report_of_the_time_before_the_cut_cuts_nothing_again() {
    let caps = caps(&[Some((33, true)), Some((30, true))]);
    assert!(caps[0] < 60, "{caps:?}");
    assert_eq!(caps[0], caps[1], "{caps:?}");
}

/// A window in which no report came is no clean window: the cap climbs on the viewer's
/// word, and never on its silence.
#[test]
fn a_silent_viewer_has_not_said_that_it_keeps_up() {
    let mut says = vec![Some((33, true))];
    says.extend([None; 20]);
    let caps = caps(&says);
    assert!(caps[0] < 60, "{caps:?}");
    assert!(caps.iter().all(|&c| c == caps[0]), "{caps:?}");
}
