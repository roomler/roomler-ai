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
use super::viewer_pace::Pace;
use super::viewer_rate::{ViewerFeedback, ViewerRateController, pack_link, pack_report};
use crate::capture::gate::{SlotFirst, legacy_period, pull_gate};
use crate::capture::pace::PaceGrid;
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
    /// It keeps up. Another viewer of the stream is held to these, a window each, over
    /// and over.
    Follower(Vec<u32>),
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

/// The rate the viewers' caps hold the capture to now: the keepalive waits for two of
/// its frames.
pub(crate) fn rate_now(gov: &RateGovernor, fps: u32) -> u32 {
    let two = gov.viewer_keepalive(Duration::from_millis(1)).as_secs_f64();
    if gov.viewer_paced() {
        (2.0 / two).round() as u32
    } else {
        fps
    }
}

/// One old pump, with no capture stage, over a screen in motion.
struct Rig {
    gov: RateGovernor,
    viewer: ViewerFeedback,
    /// The other viewer's cap ([`Says::Follower`]).
    follower: Option<u32>,
    fps: u32,
    /// How often the screen is drawn: `fps`, unless the cell says faster.
    source: u32,
    own: Own,
    /// Whether the pass calls what the switch added. Off, it is the pass before
    /// it, line for line.
    wired: bool,
    encode: Duration,
    /// A slow encoder's own pace (`FpsPace`, FR-112's), and its grid.
    encoder: Option<u32>,
    slots: PaceGrid,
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
            viewer: ViewerFeedback::new(),
            follower: None,
            fps,
            source: fps,
            own,
            wired: true,
            encode: Duration::from_millis(3),
            encoder: None,
            slots: PaceGrid::default(),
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
        // The pace, before the capture: the encoder's slot and the cap's tick.
        if self.wired {
            let paced = self.gov.grid(self.encoder);
            let slot = self.slots.ahead(paced, self.now);
            self.now = self.gov.ask_at(slot, self.now).unwrap_or(self.now);
            self.slots.took(paced, self.now);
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
        let (viewer, follower) = (&self.viewer, &mut self.follower);
        let mut struggling = false;
        let closed = self.gov.tick_viewer_window(
            now,
            self.fps,
            || {
                let (fps, bad) = match says {
                    Says::Script(s) if s.len() > 1 => s.remove(0),
                    Says::Script(s) => s[0],
                    Says::Limit(d) => d.window(frames, now),
                    Says::Follower(caps) => {
                        *follower = Some(caps[0]);
                        caps.rotate_left(1);
                        (frames.len() as u32, false)
                    }
                };
                struggling = bad;
                viewer.store_report(pack_report(fps, bad));
                viewer.take_report()
            },
            || 0,
            || 0,
            false,
            |own| own,
            0,
        );
        if self.wired {
            let others = |_| self.follower;
            self.gov
                .follow_viewers(&self.viewer, others, self.fps, None);
        }
        if closed.is_some() {
            self.told = self.sent.len();
            self.windows.push(Window {
                at: now,
                struggling,
                cap: rate_now(&self.gov, self.fps),
            });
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
    for (fps, cap) in [(60, 50usize), (120, 96)] {
        for (arm, own) in arms(fps) {
            let says = Says::Follower(vec![cap as u32]);
            let mut rig = Rig::new(fps, own, says, &on);
            rig.run(4);
            // The cap stands from the first window's close on.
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

/// The lowest cap as it ships (`VIEWER_RATE_MIN_FPS`).
const FLOOR: u32 = 12;

/// What a cap sends a second: with `paced`, `viewer_pace`, the viewer's own cap, and
/// without it today's whole-number share of the frames.
struct Loop {
    ctl: ViewerRateController,
    pace: Option<Pace>,
    fps: u32,
}

impl Loop {
    fn new(fps: u32, paced: bool) -> Self {
        Self {
            ctl: ViewerRateController::new(fps),
            pace: paced.then(|| Pace::new(fps, FLOOR)),
            fps,
        }
    }

    fn rate(&mut self) -> u32 {
        match self.pace.as_mut() {
            Some(pace) => pace.at(self.fps, FLOOR),
            None => self.fps / self.ctl.divisor(),
        }
    }

    fn says(&mut self, decoded: u32, struggling: bool) {
        match self.pace.as_mut() {
            Some(pace) => pace.report(decoded, struggling),
            None => {
                self.ctl.observe(decoded, struggling, self.fps);
            }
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
            run.says(decoded, struggling);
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
        run.says(decoded, struggling);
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
/// within forty windows of motion of the last slow one. The bursts are of three
/// seconds: in longer ones the viewer shows at the end of each that it takes the full
/// rate, and no movement opens lower.
#[test]
fn a_rest_at_the_start_ends_with_the_slow_starts() {
    for fps in [60, 120] {
        let mut bad = 0;
        let slow_for_ten: Viewer<'_> = Box::new(|s, frames, _| {
            let n = frames.len() as u32;
            let behind = s < 600 && s % 20 < 2 && n > 25;
            bad = if behind { bad + 1 } else { 0 };
            (if behind { 25 } else { n }, bad >= 2)
        });
        let moved = in_bursts(fps, true, (3, 20), slow_for_ten);
        let opens: Vec<u32> = moved.iter().step_by(3).map(|m| m.0).collect();
        assert!(opens[..30].iter().any(|&at| at < fps), "{opens:?}");
        assert!(opens[43..].iter().all(|&at| at == fps), "{opens:?}");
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
/// drain, and no deeper or longer: with two congested windows now and then the
/// path sends the frames it sends today, window for window.
#[test]
fn a_cut_for_the_link_is_today_s() {
    let mut wrong = Vec::new();
    for fps in [60, 120] {
        for every in [8, 15, 30, 60] {
            let [today, paced] = ["none", "viewer_pace"].map(|canary| {
                let start = Instant::now();
                let mut gov = RateGovernor::new(fps, 6, Default::default(), 0, None, start)
                    .with_viewer_pace(&paths(canary), ObjectId::new());
                let viewer = ViewerFeedback::new();
                let mut rate = fps;
                (1..=600u32)
                    .map(|w| {
                        viewer.store_report(pack_report(rate, false));
                        // A queue that grows in the last two of them, at 400 kbit/s
                        // that arrive of 1 Mbit/s that leave.
                        let queue = if w % every < 2 { 250 } else { -250 };
                        let (report, link) =
                            (|| viewer.take_report(), || pack_link(400_000, queue));
                        let (now, bytes) = (start + SECOND * w, u64::from(w) * 125_000);
                        gov.tick_viewer_window(
                            now,
                            fps,
                            report,
                            || 0,
                            link,
                            true,
                            |own| own,
                            bytes,
                        );
                        gov.follow_viewers(&viewer, |_| None, fps, None);
                        rate = rate_now(&gov, fps) / gov.skip_divisor();
                        rate
                    })
                    .collect::<Vec<_>>()
            });
            println!(
                "{fps} every {every} s: {:.1}, {:.1}",
                mean(&today),
                mean(&paced)
            );
            assert!(today.iter().any(|&r| r < fps), "the cell needs a cut");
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
        let caps = [50, 40, 20, 60, 34, 12].map(|cap| cap * fps / 60);
        let mut rig = Rig::new(fps, own, Says::Follower(caps.to_vec()), &on);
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
    let at = |cap: u32| {
        let says = Says::Follower(vec![cap]);
        let mut rig = Rig::new(60, Own::None, says, &paths("viewer_pace"));
        assert_eq!(rig.gov.viewer_keepalive(BASE), BASE, "no cap yet");
        rig.run(2);
        rig.gov.viewer_keepalive(BASE)
    };
    assert_eq!(at(50), BASE, "a cap of 50: two frames are 40 ms");
    assert_eq!(at(12), SECOND * 2 / 12, "a cap of 12");
}

/// The pump's own pace for a slow encoder (`FpsPace`, FR-112's) keeps its grid
/// while it is the lower of the two, and leaves the clock to the viewer's cap
/// while that is.
#[test]
fn the_lower_of_the_encoder_s_pace_and_the_viewer_s_cap_holds_the_clock() {
    let says = Says::Follower(vec![50]);
    let mut rig = Rig::new(60, Own::None, says, &paths("viewer_pace"));
    assert_eq!(rig.gov.grid(Some(55)), Some(55), "no cap yet");
    rig.run(2);
    assert_eq!(rig.gov.grid(Some(40)), Some(40), "the encoder's, under 50");
    assert_eq!(rig.gov.grid(Some(55)), None, "the viewer's 50 is lower");
    assert_eq!(rig.gov.grid(None), None);
}

/// And the pump runs at the lower of the two, whichever it is: a slot and a tick at
/// once are neither added up nor lost.
#[test]
fn a_pump_with_a_slow_encoder_and_a_slow_viewer_runs_at_the_slower_of_them() {
    for (encoder, cap, want) in [(25, 50, 25), (40, 20, 20)] {
        let says = Says::Follower(vec![cap]);
        let mut rig = Rig::new(60, Own::None, says, &paths("viewer_pace"));
        (rig.encoder, rig.source) = (Some(encoder), 240);
        rig.run(2);
        let from = rig.now;
        rig.run(10);
        let sent = Rig::count(&rig.sent, from, rig.now);
        assert!(sent.abs_diff(want * 10) <= 3, "{encoder}, {cap}: {sent}");
    }
}

/// A cap that starts runs on from the frame before it: the next one comes a whole
/// interval later, and not at once.
#[test]
fn a_cap_that_starts_makes_no_early_frame() {
    let says = Says::Follower(vec![60, 20]);
    let mut rig = Rig::new(60, Own::None, says, &paths("viewer_pace"));
    rig.source = 240;
    rig.run(20);
    let starts = rig.windows.iter().filter(|w| w.cap == 20);
    let gaps = starts.filter_map(|w| Some(*rig.captured.iter().find(|t| **t > w.at)? - w.at));
    let gaps: Vec<_> = gaps.collect();
    assert!(gaps.len() >= 8, "{gaps:?}");
    let whole = |gap: &Duration| *gap + Duration::from_millis(1) >= SECOND / 20;
    assert!(gaps.iter().all(whole), "{gaps:?}");
}

/// The cap after each of these reports, `(decoded, struggling)`, of a capture at 60.
fn caps_after(says: &[(u32, bool)]) -> Vec<u32> {
    let mut pace = Pace::new(60, FLOOR);
    let after = |&(decoded, struggling): &(u32, bool)| {
        pace.report(decoded, struggling);
        pace.at(60, FLOOR)
    };
    says.iter().map(after).collect()
}

/// `n` times these reports.
fn times(n: usize, says: &[(u32, bool)]) -> Vec<(u32, bool)> {
    says.repeat(n)
}

/// Behind, the cap halves; behind at half too, it goes just under what the viewer
/// managed. The report after each of the two says nothing bad. A clean one that did not
/// take the cap ends nothing, and the first that did brings the rate back.
#[test]
fn a_cut_halves_and_ends_with_the_first_report_that_took_it() {
    let says = [
        (33, true),
        (30, true),
        (20, true),
        (19, true),
        (10, false),
        (19, false),
    ];
    assert_eq!(caps_after(&says), [30, 30, 19, 19, 19, 60]);
    // Under it is a sixteenth less, and one frame where that is none.
    assert_eq!(caps_after(&[(33, true), (30, true), (15, true)])[2], 14);
}

/// A still screen ends a cut as well: the next movement does not open at half.
#[test]
fn a_still_screen_ends_a_cut() {
    let says = [(33, true), (15, false), (15, false)];
    assert_eq!(caps_after(&says), [30, 30, 60]);
}

/// Two spells with one report between them: the rate is over a limit. The cap rests at
/// half, and as soon as that has held it tries the whole gap.
const A_LIMIT: [(u32, bool); 7] = [
    (50, true),
    (30, false),
    (50, false),
    (45, true),
    (30, false),
    (30, false),
    (30, false),
];

/// The tries: one that fails doubles the wait and takes a sixteenth off the rest, here
/// 30 to 29 and 44 to 42; one that holds for three reports is the new rest, and the
/// next step is twice as large. What is left at the end is a rest at 42 and a wait of 4.
const TRIES: [(u32, bool); 10] = [
    (50, false),
    (45, true),
    (15, false),
    (28, false),
    (44, false),
    (44, false),
    (44, false),
    (50, false),
    (45, true),
    (22, false),
];

#[test]
fn a_rate_that_fails_at_once_is_a_limit_and_is_tried_from_below() {
    assert_eq!(caps_after(&A_LIMIT), [30, 60, 60, 30, 30, 30, 60]);
    let caps = caps_after(&[&A_LIMIT[..], &TRIES].concat());
    assert_eq!(caps[7..], [60, 15, 29, 44, 44, 44, 60, 60, 22, 42]);
    // The longer the wait, the smaller the step: with one of 4, a fourth of the gap.
    // The rest had held for three reports before the try, so the next is the fourth.
    let more = [&A_LIMIT[..], &TRIES, &times(2, &[(42, false)])].concat();
    assert_eq!(caps_after(&more)[17..], [46, 46]);
}

/// However often the tries fail, the next one comes: after 48 reports that took the
/// rest, and the three it had held for before the last try count.
#[test]
fn the_wait_before_a_try_stops_growing() {
    let mut pace = Pace::new(60, FLOOR);
    for (decoded, struggling) in &A_LIMIT[..4] {
        pace.report(*decoded, *struggling);
    }
    let mut waits = Vec::new();
    for _ in 0..9 {
        let rest = pace.at(60, FLOOR);
        let waited = (1..200).find(|_| {
            pace.report(rest, false);
            pace.at(60, FLOOR) > rest
        });
        waits.push(waited.expect("a try"));
        // The time before it, then the try, which fails, and the way back to the rest.
        pace.report(rest, true);
        pace.report(rest, true);
        pace.report(rest / 2, false);
    }
    assert_eq!(waits, [3, 1, 1, 5, 13, 29, 45, 45, 45]);
}

/// A spell at a rate that had held is a stutter. At the full rate it leaves no limit,
/// however often it comes; at a rest the rest stays, and of the wait a quarter.
#[test]
fn a_rate_that_had_held_keeps_its_place() {
    let stutter = [
        (60, false),
        (60, false),
        (60, false),
        (20, true),
        (30, false),
    ];
    let caps = caps_after(&times(3, &stutter));
    assert_eq!(caps, [60, 60, 60, 30, 60].repeat(3));
    let at_the_rest = [
        (10, true),
        (10, true),
        (21, false),
        (42, false),
        (42, false),
        (42, false),
    ];
    let caps = caps_after(&[&A_LIMIT[..], &TRIES, &at_the_rest].concat());
    assert_eq!(caps[17..], [42, 21, 42, 42, 42, 60]);
}

/// A movement on a still screen that opens with a spell. The first of a session comes
/// at a rate that counts as held, so a row of four ends with the fifth.
const SLOW_OPENING: [(u32, bool); 4] = [(15, false), (15, false), (20, false), (20, true)];

/// Where the next movement opens.
fn opens_after(says: &[(u32, bool)]) -> u32 {
    let still = [(15, false), (15, false)];
    *caps_after(&[says, &still].concat()).last().unwrap()
}

/// Four movements in a row that open with a spell are a limit: the next opens at half.
/// A report between them that the viewer got every frame ends the row, and one of 50
/// frames of 60 does not.
#[test]
fn a_row_of_slow_openings_is_a_limit() {
    for (row, opens) in [(3, 60), (4, 60), (5, 30)] {
        assert_eq!(opens_after(&times(row, &SLOW_OPENING)), opens, "{row}");
    }
    for (decoded, opens) in [(50, 30), (57, 60)] {
        let between = [(15, false), (15, false), (decoded, false)];
        let says = [&times(4, &SLOW_OPENING)[..], &between, &SLOW_OPENING].concat();
        assert_eq!(opens_after(&says), opens, "{decoded} between");
    }
}

/// And where the viewer is slow at half the rate too, it was no limit.
#[test]
fn a_slow_opening_at_the_rest_gives_the_limit_up() {
    let says = [&times(5, &SLOW_OPENING)[..], &SLOW_OPENING].concat();
    assert_eq!(opens_after(&says), 60);
}

/// A viewer that decoded nothing at all in a bad window told no rate, and no row of
/// those is a limit.
#[test]
fn a_row_of_windows_with_no_number_is_no_limit() {
    let none = [(0, false), (0, false), (0, false), (0, true)];
    for row in 1..12 {
        assert_eq!(opens_after(&times(row, &none)), 60, "{row}");
    }
}

/// A second of a still screen, whose keepalives are all the viewer decodes.
const A_STILL_SECOND: (u32, bool) = (15, false);

/// The caps over the next `secs` of motion at a viewer good for `limit` a second. Its
/// second bad window in a row is the one that says so.
fn in_motion(pace: &mut Pace, limit: u32, secs: usize) -> Vec<u32> {
    let mut over = 0;
    let second = |_| {
        let cap = pace.at(60, FLOOR);
        over = if cap > limit { over + 1 } else { 0 };
        pace.report(if over > 0 { limit / 2 } else { cap }, over >= 2);
        pace.at(60, FLOOR)
    };
    (0..secs).map(second).collect()
}

/// A cap over these reports, and what came of it.
fn paced(says: &[(u32, bool)]) -> Pace {
    let mut pace = Pace::new(60, FLOOR);
    says.iter().for_each(|&(fps, bad)| pace.report(fps, bad));
    pace
}

/// A wait counts seconds of motion, so ten still minutes do not shorten it. After 300
/// reports of a still screen the cap tries the full rate at once, and three reports
/// that took it end the limit: the next one is judged as a first.
#[test]
fn a_limit_from_before_a_long_still_screen_is_tried_at_the_full_rate() {
    let still = |n| [&A_LIMIT[..5], &times(n, &[A_STILL_SECOND])].concat();
    assert_eq!(caps_after(&still(299)).last(), Some(&30), "not old yet");
    assert_eq!(caps_after(&still(300)).last(), Some(&60));
    let after = |took| {
        let says = [&still(301)[..], &times(took, &[(60, false)]), &A_LIMIT].concat();
        caps_after(&says)[306 + took..].to_vec()
    };
    assert_eq!(after(3), [30, 60, 60, 30, 30, 30, 60], "no limit is left");
    assert_eq!(after(2)[..2], [15, 30], "two reports do not end it");
}

/// The caps over five minutes of motion at a viewer good for 41, whose limit is sure and
/// whose wait has begun, after `says`.
fn with_a_sure_limit(says: &[(u32, bool)]) -> Vec<u32> {
    let fails = [&times(2, &[(42, false)])[..], &times(2, &[(40, true)])].concat();
    let sure = [&A_LIMIT[..], &TRIES, &fails, &[(21, false)]].concat();
    in_motion(&mut paced(&[&sure[..], says].concat()), 41, 300)
}

/// Where the limit still stands, a trial costs one spell and nothing else: the rest, the
/// wait and what of it had passed are as they were. So after one, and after a second.
#[test]
fn a_limit_that_stands_is_as_it_was_after_its_trial() {
    let spell = [(20, true), (20, false)];
    let moves = with_a_sure_limit(&[]);
    assert!(moves.iter().any(|&cap| cap > 41), "it tries: {moves:?}");
    let one = [&times(301, &[A_STILL_SECOND])[..], &spell].concat();
    assert_eq!(with_a_sure_limit(&one), moves);
    let two = [&one[..], &times(3, &[A_STILL_SECOND]), &spell].concat();
    assert_eq!(with_a_sure_limit(&two), moves, "a second trial");
}

/// And where the next long pause comes before the trial is over: what had passed of the
/// wait is not what the trial put there.
#[test]
fn a_long_pause_within_a_trial_leaves_the_wait_alone() {
    let pause = times(301, &[A_STILL_SECOND]);
    let says = [
        &pause[..],
        &[(60, false)],
        &pause,
        &[(20, true), (20, false)],
    ]
    .concat();
    assert_eq!(with_a_sure_limit(&says), with_a_sure_limit(&[]));
}

/// A trial that fails as a movement opens may have met no more than a slow start. It gets
/// one more with the still screen after that movement, and the limit ends if that one holds,
/// though the three reports that take it come from three movements. Two are all.
#[test]
fn a_slow_start_after_a_long_still_screen_gets_one_more_trial() {
    let slow = [(20, false), (20, true), (15, false)];
    let still = |n| times(n, &[A_STILL_SECOND]);
    let old = [&A_LIMIT[..5], &still(301)].concat();
    let after = |says: &[&[(u32, bool)]]| {
        caps_after(&[&old[..], &says.concat()].concat())[old.len()..].to_vec()
    };
    let rest = after(&[&slow, &[(30, false)], &still(2)]);
    assert_eq!(
        rest,
        [60, 15, 30, 30, 30, 60],
        "the movement goes on at the rest"
    );
    let cut = after(&[&slow[..2], &times(2, &[(7, false)]), &still(1)]);
    assert_eq!(cut, [60, 15, 15, 30, 60], "or ends in the cut");
    let took = [&[(60, false)][..], &still(3)].concat();
    let holds = after(&[&slow, &still(3), &times(3, &took), &A_LIMIT]);
    assert_eq!(
        holds[18..],
        [30, 60, 60, 30, 30, 30, 60],
        "no limit is left"
    );
    let fails = after(&[&slow, &still(3), &slow, &still(200)]);
    assert_eq!(fails[6..9], [60, 15, 30], "{fails:?}");
    assert!(fails[9..].iter().all(|&cap| cap == 30), "two are all");
    let anew = after(&[&slow, &still(303), &slow, &still(3)]);
    assert_eq!(anew.last(), Some(&60), "until the next long still screen");
}

/// Only a spell that opened a movement gets it: not one after a report that had taken the
/// full rate. A still screen between the two opens a movement again.
#[test]
fn a_trial_that_fails_later_in_a_movement_gets_no_second_one() {
    let spell = [(20, false), (20, true), (15, false)];
    let ends = |between| {
        let still = |n| times(n, &[A_STILL_SECOND]);
        let says = [&A_LIMIT[..5], &still(301), &[(60, false)], &still(between)].concat();
        caps_after(&[&says[..], &spell, &still(9)].concat()).pop()
    };
    assert_eq!((ends(0), ends(2)), (Some(30), Some(60)));
}

/// A pause may fall into a try. The trial takes its place, and if that fails the try
/// starts anew with the first report that took the rest.
#[test]
fn a_try_that_a_long_still_screen_met_starts_anew() {
    let trying = [&A_LIMIT[..], &TRIES, &[(42, false)]].concat();
    assert_eq!(caps_after(&trying).last(), Some(&46));
    let back = [(20, true), (20, false), (42, false)];
    let says = [&trying[..], &times(301, &[A_STILL_SECOND]), &back].concat();
    assert_eq!(caps_after(&says)[trying.len() + 300..], [60, 21, 42, 46]);
}

/// With no limit there is nothing to try: a movement that opens with a spell after a
/// long still screen counts as any other.
#[test]
fn a_long_still_screen_says_nothing_where_there_is_no_limit() {
    let row = times(4, &SLOW_OPENING);
    let says = [&row[..], &times(301, &[A_STILL_SECOND]), &SLOW_OPENING].concat();
    assert_eq!(opens_after(&says), 30);
}

/// Forty pauses of five minutes with six seconds of work between them: a spell a pause,
/// those of the tries the work itself comes to, and the rest under a limit that stands
/// does not sink from one pause to the next.
#[test]
fn many_long_pauses_do_not_wear_the_rest_down() {
    let mut pace = paced(&A_LIMIT);
    in_motion(&mut pace, 44, 300);
    let (mut spells, mut rests) = (0, Vec::new());
    for _ in 0..40 {
        (0..301).for_each(|_| pace.report(A_STILL_SECOND.0, A_STILL_SECOND.1));
        let moves = in_motion(&mut pace, 44, 6);
        spells += moves.iter().filter(|&&cap| cap < 30).count();
        rests.push(moves[5]);
    }
    assert!(spells <= 44, "{spells} spells");
    assert!(rests.iter().all(|&rest| rest >= 40), "{rests:?}");
}

/// At the lowest cap there is nothing left to cut, and a viewer behind there makes its
/// limit no surer: the next try comes as soon as without those reports.
#[test]
fn a_viewer_behind_at_the_lowest_cap_makes_its_limit_no_surer() {
    let lowest = [&A_LIMIT[..4], &times(4, &[(5, true)])].concat();
    let then = |behind| {
        let says = [&times(behind, &[(5, true)])[..], &times(9, &[(12, false)])].concat();
        caps_after(&[&lowest[..], &says].concat())[lowest.len() + behind..].to_vec()
    };
    assert_eq!((then(0)[0], then(0)[8]), (12, 24), "{:?}", then(0));
    assert_eq!(then(10), then(0));
}

/// A limit that the tries have left behind leaves no trace, however sure it was: the
/// next one is judged as a first.
#[test]
fn a_limit_that_was_tried_away_leaves_no_trace() {
    let fails = [&times(2, &[(42, false)])[..], &times(2, &[(40, true)])].concat();
    let sure = [&A_LIMIT[..], &TRIES, &fails, &[(21, false)]].concat();
    let back = |pace: &mut Pace| in_motion(pace, 60, 60).last().copied();
    let mut pace = paced(&sure);
    assert_eq!(back(&mut pace), Some(60), "no limit any more");
    let again = A_LIMIT.map(|(decoded, struggling)| {
        pace.report(decoded, struggling);
        pace.at(60, FLOOR)
    });
    assert_eq!(again, [30, 60, 60, 30, 30, 30, 60]);
}

/// The capture's rate moves under the cap: no cap stays no cap, a cut and a rest stand
/// while they are under the new rate, and one over it is no limit any more.
#[test]
fn a_cap_follows_the_capture_s_rate() {
    let after = |says: &[(u32, bool)]| {
        let mut pace = Pace::new(60, FLOOR);
        says.iter().for_each(|&(fps, bad)| pace.report(fps, bad));
        pace
    };
    let mut none = after(&[]);
    assert_eq!(none.at(120, FLOOR), 120, "no cap");
    none.report(55, true);
    assert_eq!(none.at(120, FLOOR), 120, "a report of the time before");
    let mut cut = after(&[(33, true)]);
    assert_eq!(cut.at(120, FLOOR), 30, "a cut");
    cut.report(30, false);
    assert_eq!(cut.at(120, FLOOR), 120, "and its end");
    let mut rest = after(&A_LIMIT[..4]);
    assert_eq!(rest.at(120, FLOOR), 30, "a rest");
    rest.report(30, false);
    assert_eq!(rest.at(120, FLOOR), 30, "which a clean report does not end");
    // A rest over the new rate is no limit there, however sure it was: the next one is
    // tried as soon as a first.
    let mut sure = after(&[&A_LIMIT[..], &TRIES].concat());
    assert_eq!(sure.at(60, FLOOR), 42, "a rest that waits for four reports");
    assert_eq!(sure.at(24, FLOOR), 24, "over the new rate");
    assert_eq!(sure.at(60, FLOOR), 60, "it is forgotten");
    for (decoded, struggling) in [&[(60, false); 3][..], &A_LIMIT].concat() {
        sure.report(decoded, struggling);
    }
    assert_eq!(sure.at(60, FLOOR), 60);
}

/// The pump's line for a window, and the record the heartbeat reads, say the cap the
/// viewer has and that it moved, and no divisor.
#[test]
fn a_window_says_the_cap_and_that_it_moved() {
    let start = Instant::now();
    let mut gov = RateGovernor::new(60, 6, Default::default(), 0, None, start)
        .with_viewer_pace(&paths("viewer_pace"), ObjectId::new());
    let viewer = ViewerFeedback::new();
    gov.follow_viewers(&viewer, |_| None, 60, None);
    let says = [(60, false), (33, true), (30, true), (20, true), (19, false)];
    let windows = (1u32..).zip(says).map(|(s, (fps, bad))| {
        viewer.store_report(pack_report(fps, bad));
        gov.follow_viewers(&viewer, |_| None, 60, None);
        let (now, report) = (start + SECOND * s, || viewer.take_report());
        let closed = gov.tick_viewer_window(now, 60, report, || 0, || 0, false, |own| own, 0);
        let w = closed.expect("a window");
        (w.cap_fps, w.changed, w.skip_divisor)
    });
    let windows: Vec<_> = windows.collect();
    let expected = [
        (60, false, 1),
        (30, true, 1),
        (30, false, 1),
        (19, true, 1),
        (60, true, 1),
    ];
    assert_eq!(windows, expected);
}

/// The lowest cap is what the divisor sends at its lowest: 12 of 60 and of 144, and 10
/// of 30 and of 20, where a divisor of 2 or 3 is the last that `VIEWER_RATE_MIN_FPS`
/// leaves.
#[test]
fn the_lowest_cap_is_the_divisor_s() {
    for (fps, floor, lowest) in [(60, 12, 12), (144, 12, 12), (30, 12, 10), (20, 12, 10)]
        .into_iter()
        .chain([(60, 24, 20), (60, 60, 60), (60, 90, 60), (1, 12, 1)])
    {
        let mut pace = Pace::new(fps, floor);
        (0..9).for_each(|_| pace.report(1, true));
        assert_eq!(pace.at(fps, floor), lowest, "{fps}, {floor}");
        let mut today = ViewerRateController::new(fps);
        if floor == 12 {
            let divisor = (0..9).map(|_| today.observe(1, true, fps)).last();
            assert_eq!(divisor, Some(fps / lowest), "{fps} today");
        }
    }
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
/// its take; and follow the viewers' caps on every pass, since those move as a
/// report arrives, before the skip, which then has none to make. The FFmpeg loop
/// has FR-119's trial, and feeds it no frame the cap spaced.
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
            "pair_memory.window(&governor, constrained); } \
             let viewers = |fps| pipeline.pace_viewers(fps); \
             governor.follow_viewers(&viewer_report, viewers, target_fps, stage.as_ref());",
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
                "bytes_written.load(std::sync::atomic::Ordering::Relaxed), ); \
                 // FR-167 D35a — on `viewer_pace` the lowest cap paces the capture, each pass. \
                 let viewers = |fps| pipeline.pace_viewers(fps); \
                 governor.follow_viewers(&viewer_report, viewers, target_fps, None);",
                "governor.should_skip_frame(",
            ],
        )
        .into_iter()
        .map(|w| format!("VP9-444 DC, {w}")),
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The encode stage's session, which runs FFmpeg's loop and VP9's, hands the cap
/// to its capture stage on every pass that took a frame, and its trial sees no frame
/// the cap spaced. The VP9 session makes a governor of its own.
#[test]
fn the_encode_stage_hands_the_cap_to_its_capture_stage() {
    let mut wrong = in_order(
        &body(
            include_str!("../peer/encode_stage.rs"),
            "fn window_steps(&mut self",
        ),
        &[
            "governor.tick_viewer_window(",
            "let (viewers, stage) = (|fps| pipeline.pace_viewers(fps), Some(&self.capture));",
            "governor.follow_viewers(report, viewers, target_fps, stage);",
            "let Some(vw) = viewer_window else {",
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
