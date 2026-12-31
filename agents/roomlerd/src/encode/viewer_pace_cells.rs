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
#[allow(unused_imports)]
use today::*;

/// What the switch does on the code before it: nothing. These cells were
/// written before the change and read red on this; the change's own methods
/// take their place, and this goes.
pub(crate) mod today {
    use super::*;

    pub(crate) trait Switch: Sized {
        fn with_viewer_pace(self, _paths: &MediaPaths, _session: ObjectId) -> Self {
            self
        }
        fn follow_viewers(
            &mut self,
            _followers: impl FnOnce() -> Option<u32>,
            _capture_fps: u32,
            _stage: Option<&crate::capture::stage::Stage>,
        ) {
        }
        fn ask_at(&self, due: Option<Instant>, _now: Instant) -> Option<Instant> {
            due
        }
        fn took_frame(&mut self, _at: Instant) {}
        fn viewer_paced(&self) -> bool {
            false
        }
        fn viewer_keepalive(&self, base: Duration) -> Duration {
            base
        }
        fn grid(&self, paced: Option<u32>) -> Option<u32> {
            paced
        }
    }
    impl Switch for RateGovernor {}

    pub(crate) trait Cap {
        fn viewer_cap(&self, _fps: Option<u32>) {}
    }
    impl Cap for crate::capture::stage::Stage {}

    pub(crate) trait Followers {
        fn pace_viewers(&self) -> Option<u32> {
            None
        }
    }
    impl Followers for crate::media_share::Pipeline {}
}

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
    free_at: Option<Instant>,
    done: Vec<Instant>,
    streak: u32,
}

impl Decoder {
    fn at(limit: u32) -> Self {
        Self {
            limit: f64::from(limit),
            free_at: None,
            done: Vec::new(),
            streak: 0,
        }
    }

    fn window(&mut self, frames: &[Instant], end: Instant) -> (u32, bool) {
        let (mut drops, mut waited) = (0u32, Duration::ZERO);
        for &t in frames {
            let from = self.free_at.map_or(t, |f| f.max(t));
            let wait = from - t;
            if wait > Duration::from_millis(250) {
                drops += 1;
                self.free_at = Some(t);
                self.done.retain(|d| *d <= t);
                continue;
            }
            waited += wait;
            let done = from + Duration::from_secs_f64(1.0 / self.limit);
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
fn settles_at(fps: u32, limit: u32, paths: &MediaPaths) -> (f64, f64, usize) {
    let own = Own::Period(legacy_period(fps));
    let mut rig = Rig::new(fps, own, Says::Limit(Decoder::at(limit)), paths);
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
    let on = paths("viewer_pace");
    let mut wrong = Vec::new();
    for (fps, limit) in [(60, 50), (120, 96), (60, 35), (120, 70)] {
        let (sent, bad, windows) = settles_at(fps, limit, &on);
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
