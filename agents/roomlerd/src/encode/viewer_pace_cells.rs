// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D35a (#5551) — the cells of `viewer_pace`: the viewer's cap paces the
//! capture, with no divisor and no skip after it.
//!
//! [`Rig`] is a data-channel pump's clock in virtual time: the ask, the
//! backend's own gate, the frame, the viewer window, the skip and the encode, in
//! the pump's order, on the product's own governor. What a pump's text wires is
//! pinned on its text (`each_loop_runs_the_cap_*`), as `peer.rs`'s own pins are,
//! and what a capture stage does with the cap is read on the stage itself, in
//! real time (`capture::stage`'s cells).

use std::time::{Duration, Instant};

use bson::oid::ObjectId;

use super::frame_rate::{TrialMeter, Verdict};
use super::governor::RateGovernor;
use super::viewer_rate::{ViewerRateController, pack_report};
use crate::capture::gate::{SlotFirst, legacy_period, pull_gate};
use crate::media_paths::{self, MediaPaths};

const SECOND: Duration = Duration::from_secs(1);

/// What a session with this canary and no legacy entry runs.
pub(crate) fn paths(canary: &str) -> MediaPaths {
    media_paths::resolve(&media_paths::parse(None), &media_paths::parse(Some(canary)))
}

/// The backend's own gate, with no stage.
#[derive(Clone)]
enum Own {
    /// None: SYSTEM's DXGI arm delivers at the display's rate, and the portal's
    /// helper at the rate it opened at. `set_target_fps` moves neither.
    None,
    /// WGC, scrap and DRM at 60 and under: a period since the last ask.
    Period(Duration),
    /// The bucket, above 60.
    Bucket(SlotFirst),
}

/// What the viewer says at each window's close.
enum Says {
    /// These, in order, then clean windows with the last rate.
    Script(Vec<(u32, bool)>),
    /// A decoder that takes this many frames a second and no more.
    Limit(Decoder),
}

/// A viewer whose decoder takes a fixed time a frame. Its rule is the web's:
/// a window is bad when a frame was dropped to the backlog or the mean backlog
/// passed 33 ms, and the second bad one in a row says `struggling`
/// (`rc-hop-stats.ts`, `isBadDecodeWindow` and `StruggleWindow`).
struct Decoder {
    limit: f64,
    /// The backlog past which a frame is dropped.
    shed: Duration,
    /// After a drop every frame is dropped for this long, until a key frame is
    /// there; `None` drops the one and decodes the next.
    key: Option<Duration>,
    key_at: Option<Instant>,
    /// Every so many seconds, for the last two of them, it manages only this many
    /// frames a second.
    stutter: Option<(u64, f64)>,
    first: Option<Instant>,
    free_at: Option<Instant>,
    done: Vec<Instant>,
    streak: u32,
}

impl Decoder {
    fn at(limit: u32) -> Self {
        Self {
            limit: f64::from(limit),
            shed: Duration::from_millis(250),
            key: None,
            key_at: None,
            stutter: None,
            first: None,
            free_at: None,
            done: Vec::new(),
            streak: 0,
        }
    }

    /// One that sheds as the web's does (`DEFAULT_MAX_BACKLOG_MS`). What it
    /// decodes in a bad window is then well under what it can.
    fn web(limit: u32) -> Self {
        Self {
            shed: Duration::from_millis(67),
            key: Some(Duration::from_millis(150)),
            ..Self::at(limit)
        }
    }

    fn stutters(mut self, every: u64, low: u32) -> Self {
        self.stutter = Some((every, f64::from(low)));
        self
    }

    /// Frames a second it can take at `t`.
    fn able(&mut self, t: Instant) -> f64 {
        let first = *self.first.get_or_insert(t);
        match self.stutter {
            Some((every, low)) if (t - first).as_secs() % every >= every - 2 => low,
            _ => self.limit,
        }
    }

    fn window(&mut self, frames: &[Instant], end: Instant) -> (u32, bool) {
        let (mut drops, mut waited) = (0u32, Duration::ZERO);
        for &t in frames {
            let able = self.able(t);
            if self.key_at.is_some_and(|k| t < k) {
                continue;
            }
            let is_key = self.key_at.take().is_some();
            let from = self.free_at.map_or(t, |f| f.max(t));
            let wait = from - t;
            if wait > self.shed && !is_key {
                drops += 1;
                if let Some(key) = self.key {
                    self.key_at = Some(t + key);
                } else {
                    self.free_at = Some(t);
                    self.done.retain(|d| *d <= t);
                }
                continue;
            }
            waited += wait;
            let done = from + Duration::from_secs_f64(1.0 / able);
            self.free_at = Some(done);
            self.done.push(done);
        }
        let decoded = self.done.iter().filter(|d| **d <= end).count();
        self.done.retain(|d| *d > end);
        let mean = waited.checked_div(frames.len() as u32).unwrap_or_default();
        let bad = drops > 0 || mean > Duration::from_millis(33);
        self.streak = if bad { self.streak + 1 } else { 0 };
        (decoded as u32, self.streak >= 2)
    }
}

/// One closed viewer window: when, whether the viewer struggled, and the cap from
/// here on.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Window {
    at: Instant,
    struggling: bool,
    cap: u32,
}

/// One old pump, with no capture stage, over a screen in motion.
struct Rig {
    gov: RateGovernor,
    fps: u32,
    /// How often the screen is drawn: `fps`, unless the cell says faster.
    source: u32,
    own: Own,
    /// Whether the pass calls what the switch added. Off, it is the pass before
    /// it, line for line.
    wired: bool,
    encode: Duration,
    says: Says,
    start: Instant,
    now: Instant,
    last_ask: Option<Instant>,
    /// The newest frame the pump was handed, by its number.
    drawn: Option<u128>,
    captured: Vec<Instant>,
    sent: Vec<Instant>,
    /// Frames of `sent` the viewer's last window took in.
    told: usize,
    windows: Vec<Window>,
    /// The FR-119 trial as a pump feeds it, and one fed whatever the cap does.
    trial: (TrialMeter, Vec<Verdict>),
    unguarded: (TrialMeter, Vec<Verdict>),
}

impl Rig {
    fn new(fps: u32, own: Own, says: Says, paths: &MediaPaths) -> Self {
        let start = Instant::now();
        let gov = RateGovernor::new(fps, 6, Default::default(), 0, None, start)
            .with_viewer_pace(paths, ObjectId::new());
        Self {
            gov,
            fps,
            source: fps,
            own,
            wired: true,
            encode: Duration::from_millis(3),
            says,
            start,
            now: start,
            last_ask: None,
            drawn: None,
            captured: Vec::new(),
            sent: Vec::new(),
            told: 0,
            windows: Vec::new(),
            trial: (TrialMeter::new(fps), Vec::new()),
            unguarded: (TrialMeter::new(fps), Vec::new()),
        }
    }

    /// `ScreenCapture::next_frame` on a screen drawn `source` times a second,
    /// behind the backend's own gate: whether there was a frame. A backend with
    /// a gate waits for the next one drawn (WGC's slot), one without answers at
    /// once.
    fn next_frame(&mut self) -> bool {
        const NS: u128 = 1_000_000_000;
        let source = u128::from(self.source);
        if let (Own::Period(p), Some(last)) = (&self.own, self.last_ask) {
            self.now = self.now.max(last + *p);
        }
        self.last_ask = Some(self.now);
        let next = self.drawn.map_or(0, |d| d + 1);
        let at = self.start + Duration::from_nanos((next * NS).div_ceil(source) as u64);
        if self.now < at {
            if matches!(self.own, Own::None) {
                return false;
            }
            self.now = at;
        }
        if let Own::Bucket(b) = &mut self.own {
            self.now += b.wait(self.now);
            b.took(self.now);
        }
        self.drawn = Some((self.now - self.start).as_nanos() * source / NS);
        true
    }

    fn pass(&mut self) {
        // The pace, before the capture.
        if self.wired
            && let Some(due) = self.gov.ask_at(None, self.now)
        {
            self.now = due;
        }
        if !self.next_frame() {
            self.now += crate::capture::pace::EMPTY_FLOOR;
            return;
        }
        let taken = self.now;
        self.captured.push(taken);
        if self.wired {
            self.gov.took_frame(taken);
        }
        // The viewer's window, with the frames sent since the last one.
        let (says, frames, now) = (&mut self.says, &self.sent[self.told..], self.now);
        let mut struggling = false;
        let closed = self.gov.tick_viewer_window(
            now,
            self.fps,
            || {
                let (fps, bad) = match says {
                    Says::Script(s) if s.len() > 1 => s.remove(0),
                    Says::Script(s) => s[0],
                    Says::Limit(d) => d.window(frames, now),
                };
                struggling = bad;
                pack_report(fps, bad)
            },
            || 0,
            || 0,
            false,
            |own| own,
            0,
        );
        if let Some(w) = closed {
            self.told = self.sent.len();
            self.windows.push(Window {
                at: now,
                struggling,
                cap: w.cap_fps,
            });
        }
        if self.wired {
            self.gov.follow_viewers(|| None, self.fps, None);
        }
        if self.gov.should_skip_delta_frame(false) {
            self.trial.0.pause();
            self.unguarded.0.pause();
            return;
        }
        self.now += self.encode;
        self.sent.push(self.now);
        let at_us = (taken - self.start).as_micros() as u64;
        let encode_us = self.encode.as_micros() as u64;
        if !(self.wired && self.gov.viewer_paced()) {
            self.trial.1.extend(self.trial.0.frame(at_us, encode_us));
        }
        self.unguarded
            .1
            .extend(self.unguarded.0.frame(at_us, encode_us));
    }

    fn run(&mut self, secs: u64) {
        let end = self.now + SECOND * secs as u32;
        while self.now < end {
            self.pass();
        }
    }

    fn count(frames: &[Instant], from: Instant, to: Instant) -> usize {
        frames.iter().filter(|t| **t > from && **t <= to).count()
    }
}

/// The pumps' backends with no stage, at this capture rate.
fn arms(fps: u32) -> Vec<(&'static str, Own)> {
    let mut arms = vec![("no gate of its own", Own::None)];
    if let Some(bucket) = pull_gate(fps) {
        arms.push(("the bucket", Own::Bucket(bucket)));
    } else {
        arms.push(("the period", Own::Period(legacy_period(fps))));
    }
    arms
}

/// #5551's first acceptance, with no stage: a capture at 60 with a cap of 50
/// delivers 50, and one at 120 with a cap of 96 delivers 96, on every form a
/// backend's own gate has, none included. Each frame captured is sent.
#[test]
fn with_no_stage_a_capture_delivers_the_viewer_s_cap() {
    let on = paths("viewer_pace");
    let mut wrong = Vec::new();
    for (fps, reported, cap) in [(60, 60, 50usize), (120, 106, 96)] {
        for (arm, own) in arms(fps) {
            let says = Says::Script(vec![(reported, true), (cap as u32, false)]);
            let mut rig = Rig::new(fps, own, says, &on);
            rig.run(4);
            // The cap stands from the first window's close to the climb, three
            // clean windows later: two whole seconds inside that.
            let from = rig.windows[0].at + SECOND / 10;
            let sent = Rig::count(&rig.sent, from, from + SECOND * 2);
            let taken = Rig::count(&rig.captured, from, from + SECOND * 2);
            if sent.abs_diff(cap * 2) > 2 || taken.abs_diff(sent) > 1 {
                wrong.push(format!(
                    "{fps} at a cap of {cap}, {arm}: {} captured, {} sent a second",
                    taken as f64 / 2.0,
                    sent as f64 / 2.0
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The cap's loop against a decoder with a fixed limit, over five minutes of
/// motion: what the last two of them were, as (sent a second, windows that
/// struggled in a hundred, windows).
fn settles_at(fps: u32, viewer: Decoder, paths: &MediaPaths) -> (f64, f64, usize) {
    let own = Own::Period(legacy_period(fps));
    let mut rig = Rig::new(fps, own, Says::Limit(viewer), paths);
    rig.run(300);
    let from = rig.start + SECOND * 180;
    let sent = Rig::count(&rig.sent, from, from + SECOND * 120) as f64 / 120.0;
    let late: Vec<_> = rig.windows.iter().filter(|w| w.at > from).collect();
    let bad = late.iter().filter(|w| w.struggling).count();
    (sent, 100.0 * bad as f64 / late.len() as f64, late.len())
}

/// #5551's risk "the climb and the settle": against a viewer good for 50 of 60,
/// or 96 of 120, the loop settles just under the limit and probes above it
/// rarely, instead of climbing back over it every few seconds.
#[test]
fn the_cap_rests_under_a_fixed_limit_instead_of_hunting() {
    rests_under(Decoder::at);
}

/// The same limits on a decoder that sheds as the web's does. In the window that
/// says so it decodes well under its limit, and that reading is not the limit.
#[test]
fn the_cap_rests_under_the_limit_and_not_under_a_shedding_window() {
    rests_under(Decoder::web);
}

fn rests_under(viewer: fn(u32) -> Decoder) {
    let on = paths("viewer_pace");
    let mut wrong = Vec::new();
    for (fps, limit) in [(60, 50), (120, 96), (60, 35), (120, 70)] {
        let (sent, bad, windows) = settles_at(fps, viewer(limit), &on);
        println!("{fps}, limit {limit}: {sent:.1} a second, {bad:.1} % of {windows} struggled");
        if sent < f64::from(limit) * 0.85 || sent > f64::from(limit) || bad > 6.0 {
            wrong.push(format!(
                "{fps}, limit {limit}: {sent:.1} a second, {bad:.1} % of the windows struggled"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Why the climb could not stay as it is: with each of the cap's steps in the
/// picture, and nothing else changed, the viewer struggles in a fifth of its
/// windows or more, over and over. The reports are the same decoder's.
#[test]
fn the_climb_as_it_was_hunts_once_each_step_reaches_the_picture() {
    for (fps, limit) in [(60u32, 50u32), (120, 96)] {
        let mut ctl = ViewerRateController::new(fps);
        let mut viewer = Decoder::at(limit);
        let start = Instant::now();
        let mut bad = 0;
        for s in 0..300u32 {
            let (from, cap) = (start + SECOND * s, ctl.cap_fps());
            let frames: Vec<_> = (0..cap).map(|i| from + SECOND * i / cap).collect();
            let (decoded, struggling) = viewer.window(&frames, from + SECOND);
            bad += u32::from(struggling);
            ctl.observe(decoded, struggling, fps);
        }
        assert!(bad >= 60, "{fps}, limit {limit}: {bad} of 300 struggled");
    }
}

/// A second in the cells of [`over`]: its number, the frames sent in it, and its
/// end, to what the viewer decoded and whether it struggled.
type Viewer<'a> = Box<dyn FnMut(u32, &[Instant], Instant) -> (u32, bool) + 'a>;

/// What a controller's cap sends a second: with `paced`, `viewer_pace`, the cap
/// itself, and without it today's whole-number share of the frames.
struct Loop {
    ctl: ViewerRateController,
    fps: u32,
    paced: bool,
}

impl Loop {
    fn new(fps: u32, paced: bool) -> Self {
        let mut ctl = ViewerRateController::new(fps);
        if paced {
            ctl.rest_at_the_limit();
        }
        Self { ctl, fps, paced }
    }

    fn rate(&self) -> u32 {
        if self.paced {
            self.ctl.cap_fps()
        } else {
            self.fps / self.ctl.divisor()
        }
    }
}

/// The cap's loop against a viewer, over screens in motion, a window a second and
/// no pump round it: the frames sent in each.
fn over(fps: u32, paced: bool, secs: u32, mut viewer: Viewer<'_>) -> Vec<u32> {
    let mut run = Loop::new(fps, paced);
    let start = Instant::now();
    (0..secs)
        .map(|s| {
            let (from, rate) = (start + SECOND * s, run.rate());
            let frames: Vec<_> = (0..rate).map(|i| from + SECOND * i / rate).collect();
            let (decoded, struggling) = viewer(s, &frames, from + SECOND);
            run.ctl.observe(decoded, struggling, fps);
            rate
        })
        .collect()
}

/// Frames a second over the whole of `sent`.
fn mean(sent: &[u32]) -> f64 {
    f64::from(sent.iter().sum::<u32>()) / sent.len() as f64
}

/// Where the path sends more than a frame a second fewer than today, over ten
/// minutes of the same viewer.
fn under_today<'a>(fps: u32, name: &str, viewer: impl Fn() -> Viewer<'a>) -> Option<String> {
    let [today, paced] = [false, true].map(|on| mean(&over(fps, on, 600, viewer())));
    println!("{fps}, {name}: {today:.1} a second today, {paced:.1} on the path");
    (paced < today - 1.0).then(|| format!("{fps}, {name}: {paced:.1} a second against {today:.1}"))
}

/// A viewer that takes every frame, but for two seconds now and then manages only
/// a few (a garbage collection, another tab, a busy laptop), has no limit the cap
/// could rest at. It gets at least the frames it gets today.
#[test]
fn a_stutter_that_comes_back_is_no_limit() {
    let mut wrong = Vec::new();
    for fps in [60, 120] {
        for low in [20, 35] {
            for every in [12, 20, 30] {
                let name = format!("down to {low} every {every} s");
                wrong.extend(under_today(fps, &name, || {
                    Box::new(move |s, frames, _| {
                        let (n, into) = (frames.len() as u32, s % every);
                        if into >= every - 2 {
                            (n.min(low), into == every - 1 && n > low)
                        } else {
                            (n, false)
                        }
                    })
                }));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A second of motion in the cells of [`in_bursts`]: the frames sent in it, those the
/// viewer decoded, and whether it struggled.
type Moved = (u32, u32, bool);

/// An hour of a screen that moves for `burst` seconds of every `every` and is still
/// in between, a window a second: its seconds of motion. The still screen's last
/// frame is sent again 16 times a second, or at half the cap where that is less
/// (`viewer_keepalive`).
fn in_bursts(
    fps: u32,
    paced: bool,
    (burst, every): (u32, u32),
    mut viewer: Viewer<'_>,
) -> Vec<Moved> {
    let mut run = Loop::new(fps, paced);
    let start = Instant::now();
    let mut moved = Vec::new();
    for s in 0..3600 {
        let (from, moves) = (start + SECOND * s, s % every < burst);
        let sent = if moves {
            run.rate()
        } else {
            (run.rate() / 2).min(16)
        };
        let frames: Vec<_> = (0..sent).map(|i| from + SECOND * i / sent).collect();
        let (decoded, struggling) = viewer(s, &frames, from + SECOND);
        run.ctl.observe(decoded, struggling, fps);
        if moves {
            moved.push((sent, decoded, struggling));
        }
    }
    moved
}

/// Today and on the path, the frames a second of motion that were sent and those
/// the viewer decoded. It manages only `low` for the first `slow` seconds of a
/// burst; `starts` says of which, over and over: `S` is slow, `g` is good.
fn with_slow_starts(
    fps: u32,
    bursts: (u32, u32),
    (slow, low): (u32, u32),
    starts: &str,
) -> [(f64, f64); 2] {
    [false, true].map(|on| {
        let mut bad = 0;
        let viewer: Viewer<'_> = Box::new(|s, frames, _| {
            let (burst, into) = ((s / bursts.1) as usize, s % bursts.1);
            let starts = starts.as_bytes();
            let n = frames.len() as u32;
            let behind = into < slow && starts[burst % starts.len()] == b'S' && n > low;
            bad = if behind { bad + 1 } else { 0 };
            (if behind { low } else { n }, bad >= 2)
        });
        let moved = in_bursts(fps, on, bursts, viewer);
        let sent: Vec<_> = moved.iter().map(|&(sent, ..)| sent).collect();
        let decoded: Vec<_> = moved.iter().map(|&(_, decoded, _)| decoded).collect();
        (mean(&sent), mean(&decoded))
    })
}

/// The bar for ever turning the path on: a mostly still screen, one burst of five
/// seconds a minute, and a viewer that is slow for the first two of each (its
/// decoder wakes, a large key frame comes). It decodes no fewer frames than today,
/// and is sent no fewer.
#[test]
fn a_mostly_still_screen_and_a_slow_start_each_minute_lose_no_frames() {
    let mut wrong = Vec::new();
    for fps in [60, 120] {
        for low in [16, 25, 35] {
            let [today, paced] = with_slow_starts(fps, (5, 60), (2, low), "S");
            let read = format!(
                "{fps}, down to {low}: {:.1} decoded a second of {:.1} sent today, {:.1} of \
                 {:.1} on the path",
                today.1, today.0, paced.1, paced.0
            );
            println!("{read}");
            if paced.1 < today.1 - 1.0 || paced.0 < today.0 - 1.0 {
                wrong.push(read);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The same viewer over shorter and longer bursts, slow for two seconds or three,
/// at each start, at every other, and at most of them. What it decodes is what the
/// person at the screen sees, so that is the measure.
#[test]
fn a_slow_start_is_no_limit_however_often_it_comes() {
    let mut wrong = Vec::new();
    for fps in [60, 120] {
        for bursts in [(3, 20), (4, 20), (5, 60), (10, 60)] {
            for slow in (2..4).filter(|&slow| slow < bursts.0) {
                for low in [16, 25, 35] {
                    for starts in ["S", "Sg", "SSg", "SSSgg"] {
                        let [today, paced] = with_slow_starts(fps, bursts, (slow, low), starts);
                        if paced.1 < today.1 - 1.0 {
                            wrong.push(format!(
                                "{fps}, {} s of {}, {starts}, {slow} s down to {low}: {:.1} \
                                 decoded a second against {:.1}",
                                bursts.0, bursts.1, paced.1, today.1
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A slow second that falls across two windows leaves half a window at any rate, so
/// a burst that opens at a rest reads lower than the one before it. The rest does
/// not sink with it, burst by burst: of three bursts one opens at the full rate.
#[test]
fn a_slow_start_does_not_wear_the_rest_down() {
    for fps in [60, 120] {
        let across: Viewer<'_> = Box::new(|s, frames, _| match (s % 60, frames.len() as u32) {
            (0, n) => (n.min(8), false),
            (1, n) => (n / 2, true),
            (_, n) => (n, false),
        });
        let opens = opens_at(&in_bursts(fps, true, (5, 60), across));
        assert!(opens.windows(3).all(|w| w.contains(&fps)), "{opens:?}");
    }
}

/// The rate each burst of five seconds opened at.
fn opens_at(moved: &[Moved]) -> Vec<u32> {
    moved.iter().step_by(5).map(|&(sent, ..)| sent).collect()
}

/// Once the starts are good again, movement goes back to opening at the full rate:
/// within forty windows of motion of the last slow one, eight bursts here.
#[test]
fn a_rest_at_the_start_ends_with_the_slow_starts() {
    for fps in [60, 120] {
        let mut bad = 0;
        let slow_for_ten: Viewer<'_> = Box::new(|s, frames, _| {
            let n = frames.len() as u32;
            let behind = s < 600 && s % 60 < 2 && n > 25;
            bad = if behind { bad + 1 } else { 0 };
            (if behind { 25 } else { n }, bad >= 2)
        });
        let opens = opens_at(&in_bursts(fps, true, (5, 60), slow_for_ten));
        assert!(opens[..10].iter().any(|&at| at < 25), "{opens:?}");
        assert!(opens[18..].iter().all(|&at| at == fps), "{opens:?}");
    }
}

/// The counterpart: a viewer with a limit meets it at the start of each burst too,
/// and there it is one. The cap comes to rest under it, as in motion without a
/// pause, and tries above it as rarely. The first quarter of the hour is for
/// finding it. A burst leaves the web's viewer no clean window near its limit to
/// read, so the rest may lie lower than the sixteenth.
#[test]
fn a_limit_is_found_in_bursts_too() {
    let mut wrong = Vec::new();
    for web in [false, true] {
        let viewer: fn(u32) -> Decoder = if web { Decoder::web } else { Decoder::at };
        for (fps, limit) in [(60, 50), (120, 96), (60, 35), (120, 70)] {
            for bursts in [(4, 20), (5, 60)] {
                let (sent, bad) = late_in_bursts(fps, bursts, viewer(limit));
                let read = format!(
                    "{fps}, limit {limit}, {} s of {}, the web's {web}: {sent:.1} a second, \
                     {bad:.1} % of the windows struggled",
                    bursts.0, bursts.1
                );
                println!("{read}");
                if sent < f64::from(limit) * 0.75 || sent > f64::from(limit) || bad > 6.0 {
                    wrong.push(read);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A viewer good for 15 or 18 frames a second decodes in full motion what another
/// decodes of a still screen, and is not taken for one: the cap rests. No report is
/// late here; one that is nearly a second old can be (`docs/rc-media-pipeline.md` §12).
#[test]
fn a_weak_viewer_in_motion_is_no_still_screen() {
    let mut wrong = Vec::new();
    for viewer in [Decoder::at, Decoder::web] {
        for limit in [15, 18] {
            let (sent, bad) = late_in_bursts(60, (1, 1), viewer(limit));
            println!("limit {limit}: {sent:.1} a second, {bad:.1} % struggled");
            if sent > f64::from(limit) || bad > 6.0 {
                wrong.push(format!("limit {limit}: {sent:.1} a second, {bad:.1} %"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The last three quarters of an hour in bursts against `decoder`, on the path: the
/// frames sent a second, and the windows of motion that struggled in a hundred.
fn late_in_bursts(fps: u32, bursts: (u32, u32), mut decoder: Decoder) -> (f64, f64) {
    let viewer: Viewer<'_> = Box::new(move |_, frames, end| decoder.window(frames, end));
    let moved = in_bursts(fps, true, bursts, viewer);
    let late = &moved[moved.len() / 4..];
    let sent: Vec<_> = late.iter().map(|&(sent, ..)| sent).collect();
    let bad = late
        .iter()
        .filter(|&&(_, _, struggling)| struggling)
        .count();
    (mean(&sent), 100.0 * bad as f64 / late.len() as f64)
}

/// A viewer that decoded nothing for a second reports no number, and one that
/// never reports a number has no limit to read. Neither rests: the full rate is
/// back before the next bad second.
#[test]
fn a_bad_window_with_no_number_is_no_limit() {
    for counts in [true, false] {
        let sent = over(
            60,
            true,
            200,
            Box::new(move |s, frames, _| match s % 20 {
                19 => (0, true),
                _ => (if counts { frames.len() as u32 } else { 0 }, false),
            }),
        );
        let before: Vec<_> = sent.iter().skip(18).step_by(20).collect();
        assert!(before.iter().all(|&&r| r == 60), "{counts}: {before:?}");
    }
}

/// A viewer with both, a limit and a stutter, rests at its limit and not at its
/// stutter: no fewer frames than today.
#[test]
fn a_viewer_with_a_limit_and_a_stutter_rests_at_the_limit() {
    let mut wrong = Vec::new();
    for web in [false, true] {
        let viewer: fn(u32) -> Decoder = if web { Decoder::web } else { Decoder::at };
        for (fps, limit) in [(60, 50), (120, 96)] {
            for every in [12, 20, 30] {
                let name = format!("limit {limit}, down to 20 every {every} s, the web's {web}");
                wrong.extend(under_today(fps, &name, || {
                    let mut decoder = viewer(limit).stutters(every, 20);
                    Box::new(move |_, frames, end| decoder.window(frames, end))
                }));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A limit that ends is tried within the longest wait: a viewer good for the full
/// rate, for 50 of 60 or 96 of 120 for some minutes, and for the full rate again
/// has it back within 70 seconds of motion, however long the limit stood.
#[test]
fn a_limit_that_ends_gives_the_full_rate_back_within_seventy_windows() {
    let mut wrong = Vec::new();
    for (fps, limit) in [(60, 50), (120, 96)] {
        for stood in (60..=180u32).step_by(10) {
            let mut decoder = Decoder::web(limit);
            let sent = over(
                fps,
                true,
                400,
                Box::new(move |s, frames, end| {
                    let limited = (60..60 + stood).contains(&s);
                    decoder.limit = f64::from(if limited { limit } else { fps * 2 });
                    decoder.window(frames, end)
                }),
            );
            let since = &sent[60 + stood as usize..];
            let back = since.iter().position(|&r| r == fps);
            if back.is_none_or(|b| b > 70) {
                wrong.push(format!("{fps}, {limit} for {stood} s: {back:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A cut for the link goes as deep as today's, since the queue on the path has to
/// drain, and no deeper or longer: with one congested window now and then the
/// path sends no fewer frames than today.
#[test]
fn a_cut_for_the_link_is_today_s() {
    let mut wrong = Vec::new();
    for fps in [60, 120] {
        for every in [8, 15, 30, 60] {
            let [today, paced] = [false, true].map(|on| {
                let mut run = Loop::new(fps, on);
                (0..600)
                    .map(|w| {
                        let rate = run.rate();
                        run.ctl.observe_by(rate, w % every == every - 1, false, fps);
                        rate
                    })
                    .collect::<Vec<_>>()
            });
            println!(
                "{fps} every {every} s: {:.1}, {:.1}",
                mean(&today),
                mean(&paced)
            );
            if today != paced {
                let (today, paced) = (mean(&today), mean(&paced));
                wrong.push(format!(
                    "{fps}, every {every} s: {paced:.1} against {today:.1}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A viewer that dips once gets its rate back as it does today: the rest is for
/// one that struggles again right after the climb.
#[test]
fn a_single_dip_recovers_as_before() {
    let dip = || Says::Script(vec![(60, false), (45, true), (60, false)]);
    let own = || Own::Period(legacy_period(60));
    let back = |paths: &MediaPaths| {
        let mut rig = Rig::new(60, own(), dip(), paths);
        rig.run(20);
        let from = rig.start + SECOND * 8;
        Rig::count(&rig.sent, from, from + SECOND * 10)
    };
    let (today, paced) = (back(&MediaPaths::default()), back(&paths("viewer_pace")));
    assert!(today >= 595, "{today} frames in 10 s, six seconds after");
    assert!(paced.abs_diff(today) <= 1, "{paced} against {today}");
}

/// #5551's risk "a cap that moves often must not restart the capture's clock": on
/// a screen drawn far above the rate, with the cap moving at nearly every window,
/// each window under a cap carries that cap's frames, to one. A bucket filled
/// anew at each move would add its two, and a clock restarted would lose some.
/// Every frame captured is sent.
#[test]
fn a_cap_that_moves_every_window_makes_no_burst_and_loses_no_frame() {
    let on = paths("viewer_pace");
    let mut wrong = Vec::new();
    for (fps, own) in [
        (60, Own::None),
        (60, Own::Period(legacy_period(60))),
        (120, Own::Bucket(pull_gate(120).unwrap())),
    ] {
        // Two windows that struggle, then four clean ones: down twice, and up.
        let script: Vec<_> = (0..60)
            .map(|i| match i % 6 {
                0 => (fps, true),
                1 => (fps * 4 / 5, true),
                _ => (fps, false),
            })
            .collect();
        let mut rig = Rig::new(fps, own, Says::Script(script), &on);
        rig.source = 240;
        rig.run(60);
        for w in rig.windows.windows(2).filter(|w| w[0].cap < fps) {
            let n = Rig::count(&rig.captured, w[0].at, w[1].at) as f64;
            let want = (w[1].at - w[0].at).as_secs_f64() * f64::from(w[0].cap);
            if (n - want).abs() > 1.0 {
                wrong.push(format!("{fps}: {n} captured of {want:.1}"));
            }
        }
        if rig.captured.len() != rig.sent.len() {
            let (taken, sent) = (rig.captured.len(), rig.sent.len());
            wrong.push(format!("{fps}: {taken} captured, {sent} sent"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #5551's risk "the frame-rate trial of FR-119". A cap of 96 under a trial at
/// 120 spaces the frames, and the trial would read the spacing as the host's:
/// `Failed`, cached as a fact about the host. No frame the cap spaced reaches
/// it. The control is the same frames with nothing holding them back.
#[test]
fn a_viewer_s_cap_is_no_evidence_about_the_host_s_rate() {
    let own = Own::Bucket(pull_gate(120).unwrap());
    let says = Says::Limit(Decoder::at(96));
    let mut rig = Rig::new(120, own, says, &paths("viewer_pace"));
    rig.encode = Duration::from_millis(8);
    rig.run(120);
    assert!(
        rig.unguarded.1.contains(&Verdict::Failed),
        "the control: fed, the cap's spacing fails the host: {:?}",
        rig.unguarded.1
    );
    assert!(!rig.trial.1.contains(&Verdict::Failed), "{:?}", rig.trial.1);
}

/// The keepalive re-sends the last frame after 60 ms with nothing captured. At a
/// low cap the capture's own interval is longer than that, so a moving screen
/// would send each frame twice, past the viewer's cap.
#[test]
fn a_keepalive_waits_for_the_paced_capture() {
    const BASE: Duration = Duration::from_millis(60);
    let at = |reported: u32| {
        let says = Says::Script(vec![(reported, true), (60, false)]);
        let mut rig = Rig::new(60, Own::None, says, &paths("viewer_pace"));
        assert_eq!(rig.gov.viewer_keepalive(BASE), BASE, "no cap yet");
        rig.run(2);
        rig.gov.viewer_keepalive(BASE)
    };
    assert_eq!(at(60), BASE, "a cap of 50: two frames are 40 ms");
    assert_eq!(at(22), SECOND * 2 / 12, "a cap of 12");
}

/// The pump's own pace for a slow encoder (`FpsPace`, FR-112's) keeps its grid
/// while it is the lower of the two, and leaves the clock to the viewer's cap
/// while that is.
#[test]
fn the_lower_of_the_encoder_s_pace_and_the_viewer_s_cap_holds_the_clock() {
    let says = Says::Script(vec![(60, true), (60, false)]);
    let mut rig = Rig::new(60, Own::None, says, &paths("viewer_pace"));
    assert_eq!(rig.gov.grid(Some(55)), Some(55), "no cap yet");
    rig.run(2);
    assert_eq!(rig.gov.grid(Some(40)), Some(40), "the encoder's, under 50");
    assert_eq!(rig.gov.grid(Some(55)), None, "the viewer's 50 is lower");
    assert_eq!(rig.gov.grid(None), None);
}

/// The controller as it stood before `viewer_pace`, copied: what the switch
/// off must still be.
struct AsItWas {
    cap: u32,
    capture: u32,
    streak: u32,
    min: u32,
    climbing: bool,
}

impl AsItWas {
    fn new(fps: u32) -> Self {
        Self {
            cap: fps,
            capture: fps,
            streak: 0,
            min: 12.min(fps),
            climbing: false,
        }
    }

    /// The shipped knobs: a step of 10 down and 20 up, three clean windows,
    /// the slow start.
    fn observe(&mut self, reported: u32, struggling: bool, capture: u32) -> (u32, u32) {
        if self.cap >= self.capture {
            self.cap = capture;
        }
        self.capture = capture;
        self.min = self.min.min(capture);
        self.cap = self.cap.clamp(self.min, capture);
        if struggling {
            let managed = if reported > 0 { reported } else { self.cap };
            let target = managed.min(self.cap).saturating_sub(10);
            self.cap = target.clamp(self.min, capture);
            self.streak = 0;
            self.climbing = false;
        } else {
            self.streak += 1;
            let need = if self.climbing { 1 } else { 3 };
            if self.streak >= need {
                self.cap = (self.cap + 20.max((capture - self.cap) / 2)).min(capture);
                self.streak = 0;
                self.climbing = self.cap < capture;
            }
        }
        (self.cap, capture.div_ceil(self.cap).max(1))
    }
}

/// With the switch off nothing changes: the controller answers every report as
/// it did, and the pump's pass, with everything the switch added in place,
/// captures, skips and sends the same frames at the same instants as the pass
/// without it.
#[test]
fn off_every_cap_every_skip_and_every_frame_is_as_before() {
    let mut seed = 0x9e37_79b9_u32;
    let mut next = |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % n
    };
    for _ in 0..200 {
        let first = [30, 60, 120, 144][next(4) as usize];
        let (mut was, mut is) = (AsItWas::new(first), ViewerRateController::new(first));
        let mut fps = first;
        for w in 0..500 {
            if next(40) == 0 {
                fps = [30, 60, 120, 144][next(4) as usize];
            }
            let (reported, bad) = (next(150), next(4) == 0);
            let divisor = is.observe(reported, bad, fps);
            assert_eq!(
                (is.cap_fps(), divisor),
                was.observe(reported, bad, fps),
                "window {w}: {reported} of {fps}, struggling {bad}"
            );
        }
    }
    for off in [
        MediaPaths::default(),
        media_paths::resolve(
            &media_paths::parse(Some("viewer_pace")),
            &media_paths::parse(Some("viewer_pace")),
        ),
        paths("viewer_pac"),
        paths("viewer_pace_v2"),
    ] {
        for (fps, limit) in [(60, 50), (120, 96), (60, 13)] {
            let run = |wired: bool| {
                let own = Own::Period(legacy_period(fps));
                let mut rig = Rig::new(fps, own, Says::Limit(Decoder::at(limit)), &off);
                rig.wired = wired;
                rig.run(60);
                let since =
                    |v: &[Instant]| -> Vec<Duration> { v.iter().map(|t| *t - rig.start).collect() };
                (
                    since(&rig.captured),
                    since(&rig.sent),
                    rig.gov.frames_skipped_decode(),
                    rig.gov.skip_divisor(),
                )
            };
            let (is, was) = (run(true), run(false));
            assert!(was.2 > 0, "the cell needs a skip");
            assert_eq!(is, was, "{fps}, limit {limit}");
        }
    }
}

/// `code` with no white space, and none of a broken call's last commas: what a pin
/// reads does not hang on where a line breaks.
fn compact(code: &str) -> String {
    let code: String = code.split_whitespace().collect();
    code.replace(",)", ")")
}

/// `src` from `head` to the end of that item, [`compact`]ed.
fn body(src: &str, head: &str) -> String {
    let src = src.replace("\r\n", "\n");
    assert_eq!(src.matches(head).count(), 1, "one {head:?}");
    let from = &src[src.find(head).unwrap()..];
    compact(&from[..from.find("\n}\n").unwrap_or(from.len())])
}

/// What is wrong with `needles` in a [`compact`]ed `text`: each is there exactly
/// once, and in this order.
fn in_order(text: &str, needles: &[&str]) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut last = 0;
    for needle in needles {
        let code = compact(needle);
        match text.matches(&code).count() {
            1 => {
                let at = text.find(&code).unwrap();
                if at < last {
                    wrong.push(format!("out of its place: {needle}"));
                }
                last = at;
            }
            n => wrong.push(format!("{n} of: {needle}")),
        }
    }
    wrong
}

/// Both old loops ask at the cap's rate, before the capture; note the frame at
/// its take; and follow the viewers' caps before the skip, which then has none
/// to make. The FFmpeg loop has FR-119's trial, and feeds it no frame the cap
/// spaced.
#[test]
fn each_loop_runs_the_cap_before_its_capture() {
    let src = include_str!("../peer.rs");
    let ffmpeg = body(src, concat!("async fn ", "media_pump_ffmpeg_dc", "("));
    let vp9 = body(src, concat!("async fn ", "media_pump_vp9_444_dc", "("));
    let mut wrong: Vec<String> = in_order(
        &ffmpeg,
        &[
            ".with_viewer_pace(&media_paths, session_id);",
            "let paced = governor.grid(governor.paced_fps());",
            "governor.ask_at(pace_grid.ahead(paced, now), now)",
            "let next = capturer.next_frame().await;",
            "governor.took_frame(last_capture_at);",
            "last_capture_at.elapsed() >= governor.viewer_keepalive(IDLE_KEEPALIVE)",
            "governor.follow_viewers(|| pipeline.pace_viewers(), target_fps, stage.as_ref());",
            "governor.should_skip_frame(",
            "if is_real_frame && !governor.viewer_paced() && let Some(state) = fps_state.as_mut()",
        ],
    )
    .into_iter()
    .map(|w| format!("FFmpeg DC, {w}"))
    .collect();
    wrong.extend(
        in_order(
            &vp9,
            &[
                ".with_viewer_pace(&media_paths, session_id);",
                "let paced = governor.grid(governor.paced_software_fps());",
                "governor.ask_at(pace_grid.ahead(paced, now), now)",
                "let next_frame = capturer.next_frame().await;",
                "governor.took_frame(last_capture_at);",
                "last_capture_at.elapsed() >= governor.viewer_keepalive(IDLE_KEEPALIVE)",
                "governor.follow_viewers(|| pipeline.pace_viewers(), target_fps, None);",
                "governor.should_skip_frame(",
            ],
        )
        .into_iter()
        .map(|w| format!("VP9-444 DC, {w}")),
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The encode stage's session, which runs FFmpeg's loop and VP9's, hands the cap
/// to its capture stage at each viewer window, and its trial sees no frame the
/// cap spaced. The VP9 session makes a governor of its own.
#[test]
fn the_encode_stage_hands_the_cap_to_its_capture_stage() {
    let mut wrong = in_order(
        &body(
            include_str!("../peer/encode_stage.rs"),
            "fn window_steps(&mut self",
        ),
        &[
            "governor.tick_viewer_window(",
            "governor.follow_viewers(|| pipeline.pace_viewers(), target_fps, Some(&self.capture));",
        ],
    );
    wrong.extend(in_order(
        &body(
            include_str!("../peer/encode_stage_ffmpeg.rs"),
            "fn on_encoded(&mut self",
        ),
        &["if ev.real && !st.controller.governor.viewer_paced() && let Some(state)"],
    ));
    wrong.extend(in_order(
        &body(
            include_str!("../peer/vp9_stage.rs"),
            "pub(super) async fn run(s: Session)",
        ),
        &[".with_viewer_pace(&media_paths, session_id);"],
    ));
    assert!(wrong.is_empty(), "{wrong:#?}");
}
